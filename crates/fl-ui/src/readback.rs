//! `Image.toByteData` (the toImage plan's step 3): an image's texels read
//! back, in the byte format dart:ui asks for.
//!
//! An image's texels are on the device once a frame has drawn it, its
//! decoded pixels released here when they went up, and a snapshot's only
//! ever there. So a readback is a [`Readback`] the raster thread answers
//! ([`set_readback_sink`]): it puts the image on the device if it is not
//! yet, and has the device begin to read it. Waiting for that, taking the
//! bytes and converting them are done on a thread of its own
//! ([`Readback::answer_with`]), as the engine's are on its IO thread: a PNG of a
//! screen's size takes longer than several frames. The reply goes through
//! the queue a decode's does, under the isolate it was asked in, and keeps
//! the loop running until it comes.
//!
//! With no raster thread there is no device: a decoded image whose pixels
//! are still here is converted all the same, and anything else is answered
//! with why.

use std::ffi::c_void;
use std::sync::mpsc::{channel, Sender};
use std::sync::{Arc, Condvar, Mutex, OnceLock};

use fl_dart_ffi::{args, guard, sys};

use crate::image::{image_of, ImageData, TexelFormat};
use crate::platform::{
    generation, queue_persistent_in, wake_for_replies, OffThread, Persistent, ReplyArg,
};

/// dart:ui's `ImageByteFormat`, by index.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ByteFormat {
    /// Premultiplied RGBA, 8 bits a channel.
    RawRgba,
    /// Straight RGBA, 8 bits a channel.
    RawStraightRgba,
    /// The image's texels as it holds them.
    RawUnmodified,
    /// Straight RGBA, a 32-bit float a channel.
    RawExtendedRgba128,
    /// A PNG of the straight RGBA.
    Png,
}

impl ByteFormat {
    fn of(index: i32) -> Option<ByteFormat> {
        Some(match index {
            0 => ByteFormat::RawRgba,
            1 => ByteFormat::RawStraightRgba,
            2 => ByteFormat::RawUnmodified,
            3 => ByteFormat::RawExtendedRgba128,
            4 => ByteFormat::Png,
            _ => return None,
        })
    }
}

/// How the texels read back are laid out: what the image is stored as on
/// the device.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Texels {
    /// Premultiplied 8-bit RGBA.
    Rgba8,
    /// Premultiplied 8-bit BGRA: a snapshot drawn for a display.
    Bgra8,
    /// Premultiplied RGBA, four 32-bit floats.
    Rgba32Float,
    /// One 32-bit float.
    R32Float,
}

/// A readback asked for and not answered yet. Answered once, by
/// [`Readback::answer`]; dropped unanswered, it answers with why, so the
/// app is not left waiting on a thread that went away.
pub struct Readback {
    pub image: Arc<ImageData>,
    pub format: ByteFormat,
    reply: Reply,
}

impl Readback {
    /// Answers with `texels`, the image's laid out as `layout`, converted to
    /// the format asked for; or with why they could not be read. From any
    /// thread, which lets go of the image here and does not wait for the
    /// conversion, unless many bytes are in line to be converted already.
    /// Answers come in the order this is called in.
    pub fn answer(self, read: Result<(Vec<u8>, Texels), String>) {
        let bytes = read.as_ref().map_or(0, |(texels, _)| texels.len());
        self.answer_with(bytes, move || read);
    }

    /// [`Self::answer`] with what `read` returns, called on the thread that
    /// converts: for texels still on their way from the device, `bytes` of
    /// them, which it waits for there.
    pub fn answer_with(
        self,
        bytes: usize,
        read: impl FnOnce() -> Result<(Vec<u8>, Texels), String> + Send + 'static,
    ) {
        let Readback {
            image,
            format,
            reply,
        } = self;
        let (w, h) = (image.width, image.height);
        // Not kept for the conversion: the last hold on a texture of Flutter
        // GPU's lets go of it on the device.
        drop(image);
        later(
            bytes,
            Box::new(move || {
                reply.send(
                    read().and_then(|(texels, layout)| converted(texels, layout, w, h, format)),
                )
            }),
        );
    }
}

/// Calls `then` once every readback answered before this has its reply
/// queued for the app: for whoever ends the run after them.
pub fn after_readbacks(then: impl FnOnce() + Send + 'static) {
    later(0, Box::new(then));
}

/// Who waits for a readback. Dropped unsent, it says why there is none.
struct Reply(Option<(u64, Persistent, OffThread)>);

impl Reply {
    fn send(mut self, result: Result<Vec<u8>, String>) {
        self.give(result);
    }

    fn give(&mut self, result: Result<Vec<u8>, String>) {
        if let Some((generation, callback, off_thread)) = self.0.take() {
            queue_persistent_in(generation, callback, ReplyArg::BytesOrError(result));
            drop(off_thread);
            wake_for_replies();
        }
    }
}

impl Drop for Reply {
    fn drop(&mut self) {
        self.give(Err(
            "the image was not read back: what reads it ended".into()
        ));
    }
}

type Job = Box<dyn FnOnce() + Send>;

/// The most bytes of texels in line for the thread that converts them, two
/// screens of 3840x2160. Whoever has more waits for room; a picture larger
/// than this goes in when the line is empty, and what holds none at once.
const IN_LINE_BYTES: usize = 2 * 3840 * 2160 * 4;

/// The bytes in line, and what is told as they leave it.
static IN_LINE: (Mutex<usize>, Condvar) = (Mutex::new(0), Condvar::new());

/// `bytes` of the line, given back when dropped, a conversion that panicked
/// among them.
struct Place(usize);

impl Place {
    fn wait_for(bytes: usize) -> Place {
        let mut held = IN_LINE.0.lock().unwrap_or_else(|e| e.into_inner());
        while bytes > 0 && *held > 0 && held.saturating_add(bytes) > IN_LINE_BYTES {
            held = IN_LINE.1.wait(held).unwrap_or_else(|e| e.into_inner());
        }
        *held = held.saturating_add(bytes);
        Place(bytes)
    }
}

impl Drop for Place {
    fn drop(&mut self) {
        *IN_LINE.0.lock().unwrap_or_else(|e| e.into_inner()) -= self.0;
        IN_LINE.1.notify_all();
    }
}

/// Does `job`, which holds `bytes`, on the thread that converts what is read
/// back, after those before it; here if there is no such thread.
fn later(bytes: usize, job: Job) {
    static THREAD: OnceLock<Option<Sender<(Place, Job)>>> = OnceLock::new();
    let thread = THREAD.get_or_init(|| {
        let (jobs, line) = channel::<(Place, Job)>();
        std::thread::Builder::new()
            .name("fl-readback".into())
            .spawn(move || {
                for (_place, job) in line {
                    // A panic is one picture's, whose reply says it was not
                    // read as it is dropped; those after it are converted.
                    let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(job));
                }
            })
            .map_err(|e| eprintln!("fl-ui: the readback thread: {e}"))
            .ok()
            .map(|_| jobs)
    });
    let place = Place::wait_for(bytes);
    let refused = match thread {
        Some(jobs) => jobs.send((place, job)).err().map(|e| e.0),
        None => Some((place, job)),
    };
    if let Some((_place, job)) = refused {
        job();
    }
}

/// What [`set_readback_sink`] sets.
type ReadbackSink = Box<dyn Fn(Readback) + Send>;

static SINK: Mutex<Option<ReadbackSink>> = Mutex::new(None);

/// Sets what is handed each readback: the raster thread's, which answers it.
pub fn set_readback_sink(sink: impl Fn(Readback) + Send + 'static) {
    *SINK.lock().unwrap_or_else(|e| e.into_inner()) = Some(Box::new(sink));
}

/// Clears the sink [`set_readback_sink`] set.
pub fn clear_readback_sink() {
    *SINK.lock().unwrap_or_else(|e| e.into_inner()) = None;
}

/// Whether `texels` are `width` by `height` laid out as `layout`.
fn sized(texels: &[u8], layout: Texels, width: u32, height: u32) -> Result<(), String> {
    let per = match layout {
        Texels::Rgba8 | Texels::Bgra8 | Texels::R32Float => 4,
        Texels::Rgba32Float => 16,
    };
    let needed = width as usize * height as usize * per;
    if texels.len() == needed {
        return Ok(());
    }
    Err(format!(
        "the image read back is {} bytes where {width}x{height} is {needed}",
        texels.len(),
    ))
}

/// [`convert`], for texels no one else needs: those asked for as they are
/// are not copied, and those whose red and blue change places have it done
/// where they are.
fn converted(
    mut texels: Vec<u8>,
    layout: Texels,
    width: u32,
    height: u32,
    format: ByteFormat,
) -> Result<Vec<u8>, String> {
    let as_they_are = match (format, layout) {
        (_, Texels::R32Float) => false,
        (ByteFormat::RawUnmodified, _) => true,
        (ByteFormat::RawRgba, Texels::Rgba8 | Texels::Bgra8) => true,
        _ => false,
    };
    if as_they_are {
        sized(&texels, layout, width, height)?;
        if format == ByteFormat::RawRgba && layout == Texels::Bgra8 {
            for texel in texels.chunks_exact_mut(4) {
                texel.swap(0, 2);
            }
        }
        return Ok(texels);
    }
    convert(&texels, layout, width, height, format)
}

/// `texels`, `width` by `height` laid out as `layout`, as `format`.
pub fn convert(
    texels: &[u8],
    layout: Texels,
    width: u32,
    height: u32,
    format: ByteFormat,
) -> Result<Vec<u8>, String> {
    sized(texels, layout, width, height)?;
    // Impeller's encoder has no color type for one float channel, and says
    // so for every format; an app reads the same here.
    if layout == Texels::R32Float {
        return Err("Failed to get color type from pixel format.".into());
    }
    Ok(match format {
        ByteFormat::RawUnmodified => texels.to_vec(),
        ByteFormat::RawRgba => match layout {
            Texels::Rgba8 => texels.to_vec(),
            Texels::Bgra8 => each(texels, |[b, g, r, a]: [u8; 4]| [r, g, b, a]),
            _ => each(texels, |t| floats(t).map(byte)),
        },
        ByteFormat::RawStraightRgba => straight_bytes(texels, layout),
        ByteFormat::RawExtendedRgba128 => {
            let mut out = Vec::with_capacity(width as usize * height as usize * 16);
            let mut push = |t: [f32; 4]| {
                for channel in straight(t) {
                    out.extend_from_slice(&channel.to_le_bytes());
                }
            };
            match layout {
                Texels::Rgba32Float => texels
                    .chunks_exact(16)
                    .for_each(|t| push(floats(t.try_into().unwrap_or([0; 16])))),
                _ => texels.chunks_exact(4).for_each(|t| {
                    let swap = layout == Texels::Bgra8;
                    let (r, b) = if swap { (t[2], t[0]) } else { (t[0], t[2]) };
                    push([r, t[1], b, t[3]].map(|c| f32::from(c) / 255.0));
                }),
            }
            out
        }
        ByteFormat::Png => png_of(&straight_bytes(texels, layout), width, height)?,
    })
}

/// Each `N` bytes of `texels` as the four `to` makes of them.
fn each<const N: usize>(texels: &[u8], to: impl Fn([u8; N]) -> [u8; 4]) -> Vec<u8> {
    let mut out = vec![0; texels.len() / N * 4];
    for (texel, out) in texels.chunks_exact(N).zip(out.chunks_exact_mut(4)) {
        if let Ok(texel) = texel.try_into() {
            out.copy_from_slice(&to(texel));
        }
    }
    out
}

/// Four 32-bit floats.
fn floats(t: [u8; 16]) -> [f32; 4] {
    std::array::from_fn(|i| {
        f32::from_le_bytes([t[i * 4], t[i * 4 + 1], t[i * 4 + 2], t[i * 4 + 3]])
    })
}

/// 0 to 1 as 0 to 255.
fn byte(v: f32) -> u8 {
    (v.clamp(0.0, 1.0) * 255.0).round() as u8
}

/// A premultiplied color without its alpha in it.
fn straight([r, g, b, a]: [f32; 4]) -> [f32; 4] {
    if a > 0.0 {
        [r / a, g / a, b / a, a]
    } else {
        [0.0; 4]
    }
}

/// `texels`, not of one channel, as straight 8-bit RGBA.
fn straight_bytes(texels: &[u8], layout: Texels) -> Vec<u8> {
    let of = |[r, g, b, a]: [u8; 4]| match a {
        // Most of most pictures: nothing to divide by.
        255 => [r, g, b, a],
        0 => [0; 4],
        _ => straight([r, g, b, a].map(|c| f32::from(c) / 255.0)).map(byte),
    };
    match layout {
        Texels::Rgba32Float => each(texels, |t| straight(floats(t)).map(byte)),
        Texels::Bgra8 => each(texels, |[b, g, r, a]| of([r, g, b, a])),
        _ => each(texels, of),
    }
}

/// `rgba`, straight 8-bit RGBA, as a PNG.
fn png_of(rgba: &[u8], width: u32, height: u32) -> Result<Vec<u8>, String> {
    let mut out = Vec::new();
    let mut enc = png::Encoder::new(&mut out, width, height);
    enc.set_color(png::ColorType::Rgba);
    enc.set_depth(png::BitDepth::Eight);
    let mut w = enc.write_header().map_err(|e| format!("PNG: {e}"))?;
    w.write_image_data(rgba).map_err(|e| format!("PNG: {e}"))?;
    w.finish().map_err(|e| format!("PNG: {e}"))?;
    // The app is given it and may keep it: without the room it grew into,
    // as much again.
    out.shrink_to_fit();
    Ok(out)
}

/// A native's error result: a Dart String, which dart:ui returns as the
/// future's error.
///
/// # Safety
/// The isolate is current with an API scope open.
unsafe fn error(msg: &str) -> sys::Dart_Handle {
    let msg = std::ffi::CString::new(msg).unwrap_or_default();
    // SAFETY: per this function's contract.
    unsafe { sys::Dart_NewStringFromCString(msg.as_ptr()) }
}

/// `Handle Function(Pointer<Void> this, Int32 format, Handle callback)`:
/// null, or why it cannot be read, which dart:ui returns as the error.
pub(crate) extern "C" fn image_to_byte_data(
    i: *mut c_void,
    format: i32,
    callback: sys::Dart_Handle,
) -> sys::Dart_Handle {
    // SAFETY: a Handle-result native: isolate current, scope open.
    let null = unsafe { args::null() };
    guard(null, || {
        // SAFETY: i is the receiver's native field; callback is live.
        unsafe {
            let Some(image) = image_of(i) else {
                return error("Image.toByteData: the image is disposed");
            };
            let Some(format) = ByteFormat::of(format) else {
                return error(&format!("Image.toByteData: no byte format {format}"));
            };
            if !sys::Dart_IsClosure(callback) {
                return error("Callback must be a function");
            }
            let readback = Readback {
                image,
                format,
                reply: Reply(Some((
                    generation(),
                    Persistent::new(callback),
                    OffThread::begin(),
                ))),
            };
            let sink = SINK.lock().unwrap_or_else(|e| e.into_inner());
            match sink.as_ref() {
                Some(sink) => sink(readback),
                None => {
                    drop(sink);
                    let read = readback
                        .image
                        .pixels()
                        .map(|p| {
                            let layout = match readback.image.format {
                                TexelFormat::Rgba8 => Texels::Rgba8,
                                TexelFormat::Rgba32Float => Texels::Rgba32Float,
                                TexelFormat::R32Float => Texels::R32Float,
                            };
                            (p, layout)
                        })
                        .ok_or_else(|| {
                            "fl-engine draws no frames in this run, so this image cannot be \
                             read back"
                                .to_owned()
                        });
                    readback.answer(read);
                }
            }
            null
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// One premultiplied texel, half-transparent red, in each layout, comes
    /// back as each format says.
    #[test]
    fn a_texel_converts_to_each_format() {
        let rgba8 = [128u8, 0, 0, 128];
        let bgra8 = [0u8, 0, 128, 128];
        let float: Vec<u8> = [0.5f32, 0.0, 0.0, 0.5]
            .iter()
            .flat_map(|v| v.to_le_bytes())
            .collect();
        for (texels, layout) in [
            (&rgba8[..], Texels::Rgba8),
            (&bgra8[..], Texels::Bgra8),
            (&float[..], Texels::Rgba32Float),
        ] {
            let premultiplied = convert(texels, layout, 1, 1, ByteFormat::RawRgba).unwrap();
            assert_eq!(premultiplied, [128, 0, 0, 128], "{layout:?}");
            let straight = convert(texels, layout, 1, 1, ByteFormat::RawStraightRgba).unwrap();
            assert_eq!(straight, [255, 0, 0, 128], "{layout:?}");
            let extended = convert(texels, layout, 1, 1, ByteFormat::RawExtendedRgba128).unwrap();
            let f: Vec<f32> = extended
                .chunks_exact(4)
                .map(|b| f32::from_le_bytes([b[0], b[1], b[2], b[3]]))
                .collect();
            assert!((f[0] - 1.0).abs() < 0.01 && f[1] == 0.0 && (f[3] - 0.5).abs() < 0.01);
            let unmodified = convert(texels, layout, 1, 1, ByteFormat::RawUnmodified).unwrap();
            assert_eq!(unmodified, texels, "{layout:?}");
            // Given the texels to keep, the same.
            for format in [
                ByteFormat::RawUnmodified,
                ByteFormat::RawRgba,
                ByteFormat::RawStraightRgba,
            ] {
                assert_eq!(
                    converted(texels.to_vec(), layout, 1, 1, format),
                    convert(texels, layout, 1, 1, format),
                    "{layout:?} as {format:?}"
                );
            }
        }
    }

    /// Every 8-bit channel under every alpha converts as it does through
    /// floats, which is what is meant.
    #[test]
    fn bytes_convert_as_they_do_through_floats() {
        let texels: Vec<u8> = (0..=255u8)
            .flat_map(|a| (0..=255u8).flat_map(move |c| [c, c / 2, 255 - c, a]))
            .collect();
        let meant = |divide: bool| -> Vec<u8> {
            let through = |t: &[u8]| {
                let t = [t[0], t[1], t[2], t[3]].map(|c| f32::from(c) / 255.0);
                let t = match (divide, t[3] > 0.0) {
                    (false, _) => t,
                    (true, true) => [t[0] / t[3], t[1] / t[3], t[2] / t[3], t[3]],
                    (true, false) => [0.0; 4],
                };
                t.map(|v| (v.clamp(0.0, 1.0) * 255.0).round() as u8)
            };
            texels.chunks_exact(4).flat_map(through).collect()
        };
        let swapped: Vec<u8> = texels
            .chunks_exact(4)
            .flat_map(|t| [t[2], t[1], t[0], t[3]])
            .collect();
        for (texels, layout) in [(&texels, Texels::Rgba8), (&swapped, Texels::Bgra8)] {
            for (format, divide) in [
                (ByteFormat::RawRgba, false),
                (ByteFormat::RawStraightRgba, true),
            ] {
                let got = convert(texels, layout, 256, 256, format).unwrap();
                assert!(got == meant(divide), "{layout:?} as {format:?}");
            }
        }
    }

    /// What is converted later is, in order, by one thread that is not the
    /// caller's; one that panics does not end it, and more bytes than may be
    /// in line wait for room.
    #[test]
    fn conversions_are_done_in_order_on_another_thread() {
        let (done, answers) = channel();
        let (go, gate) = channel::<()>();
        later(
            IN_LINE_BYTES + 1,
            Box::new(move || {
                let _ = gate.recv();
                panic!("a conversion that fails");
            }),
        );
        let send = &|i: usize, bytes: usize| {
            let done = done.clone();
            later(
                bytes,
                Box::new(move || done.send((i, std::thread::current().id())).unwrap()),
            );
        };
        // Of no bytes, so in line at once, however full it is.
        send(0, 0);
        assert!(answers.try_recv().is_err());
        std::thread::scope(|scope| {
            let (about_to, begins) = channel();
            let waits = scope.spawn(move || {
                about_to.send(()).unwrap();
                (1..20).for_each(|i| send(i, IN_LINE_BYTES + 1));
            });
            begins.recv().unwrap();
            std::thread::sleep(std::time::Duration::from_millis(50));
            assert!(!waits.is_finished(), "went in with no room");
            go.send(()).unwrap();
        });
        let answers: Vec<_> = answers.iter().take(20).collect();
        assert!(answers.iter().enumerate().all(|(i, a)| a.0 == i));
        assert!(answers.iter().all(|a| a.1 == answers[0].1));
        assert_ne!(answers[0].1, std::thread::current().id());
    }

    /// What is still to be read is read on the thread that converts, and the
    /// caller, who may be drawing, does not wait for it.
    #[test]
    fn what_is_still_to_be_read_is_read_on_another_thread() {
        let (go, gate) = channel::<()>();
        let (done, read_on) = channel();
        let readback = Readback {
            image: Arc::new(ImageData::new(1, 1, vec![0; 4])),
            format: ByteFormat::RawRgba,
            reply: Reply(None),
        };
        readback.answer_with(4, move || {
            // An end to it, for a caller that does wait.
            let _ = gate.recv_timeout(std::time::Duration::from_secs(10));
            done.send(std::thread::current().id()).unwrap();
            Ok((vec![0; 4], Texels::Rgba8))
        });
        assert!(read_on.try_recv().is_err(), "waited for");
        go.send(()).unwrap();
        assert_ne!(read_on.recv().unwrap(), std::thread::current().id());
    }

    /// A single-channel float image is refused as Impeller's encoder
    /// refuses it, whatever the format.
    #[test]
    fn a_single_channel_float_is_refused_as_impeller_refuses_it() {
        let texels = 2.5f32.to_le_bytes();
        for format in [
            ByteFormat::RawRgba,
            ByteFormat::RawUnmodified,
            ByteFormat::Png,
        ] {
            let e = convert(&texels, Texels::R32Float, 1, 1, format).unwrap_err();
            assert_eq!(e, "Failed to get color type from pixel format.");
            let kept = converted(texels.to_vec(), Texels::R32Float, 1, 1, format).unwrap_err();
            assert_eq!(kept, e);
        }
    }

    /// A PNG decodes back to the straight pixels it was made from.
    #[test]
    fn a_png_decodes_to_the_straight_pixels() {
        let texels = [128u8, 0, 0, 128, 0, 255, 0, 255];
        let png = convert(&texels, Texels::Rgba8, 2, 1, ByteFormat::Png).unwrap();
        let decoder = png::Decoder::new(std::io::Cursor::new(png));
        let mut reader = decoder.read_info().unwrap();
        let mut out = vec![0; reader.output_buffer_size().unwrap()];
        reader.next_frame(&mut out).unwrap();
        assert_eq!(out, [255, 0, 0, 128, 0, 255, 0, 255]);
    }

    /// Texels of the wrong length are refused with why, not misread.
    #[test]
    fn texels_of_the_wrong_length_are_refused() {
        let e = convert(&[0; 8], Texels::Rgba8, 1, 1, ByteFormat::RawRgba).unwrap_err();
        assert!(e.contains("8 bytes"), "{e}");
        let kept = converted(vec![0; 8], Texels::Rgba8, 1, 1, ByteFormat::RawUnmodified);
        assert_eq!(kept.unwrap_err(), e);
        let swapped = converted(vec![0; 8], Texels::Bgra8, 1, 1, ByteFormat::RawRgba);
        assert_eq!(swapped.unwrap_err(), e);
    }

    /// 8-bit texels asked for as RGBA stay where they are, those that are
    /// BGRA too.
    #[test]
    fn rgba_is_made_where_the_texels_are() {
        let rgba: Vec<u8> = (0..24).collect();
        let bgra: Vec<u8> = rgba
            .chunks_exact(4)
            .flat_map(|t| [t[2], t[1], t[0], t[3]])
            .collect();
        for (texels, layout) in [(rgba.clone(), Texels::Rgba8), (bgra, Texels::Bgra8)] {
            let at = texels.as_ptr();
            let got = converted(texels, layout, 3, 2, ByteFormat::RawRgba).unwrap();
            assert_eq!(got, rgba, "{layout:?}");
            assert_eq!(got.as_ptr(), at, "{layout:?}: copied");
        }
    }

    /// A PNG has no spare room, which would be held as long as the app keeps
    /// it.
    #[test]
    fn a_png_holds_no_more_than_it_is() {
        let noise: Vec<u8> = (0..64 * 64 * 4u32)
            .map(|i| (i.wrapping_mul(2_654_435_761) >> 24) as u8)
            .collect();
        let png = png_of(&noise, 64, 64).unwrap();
        assert!(
            png.capacity() < png.len() + png.len() / 4,
            "{}",
            png.capacity()
        );
    }
}
