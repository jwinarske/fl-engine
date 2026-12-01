//! `Image.toByteData` (the toImage plan's step 3): an image's texels read
//! back, in the byte format dart:ui asks for.
//!
//! An image's texels are on the device once a frame has drawn it, its
//! decoded pixels released here when they went up, and a snapshot's only
//! ever there. So a readback is a [`Readback`] the raster thread answers
//! ([`set_readback_sink`]): it puts the image on the device if it is not
//! yet, reads it, and converts what it read ([`Readback::answer`]). The
//! reply goes through the queue a decode's does, under the isolate it was
//! asked in, and keeps the loop running until it comes.
//!
//! With no raster thread there is no device: a decoded image whose pixels
//! are still here is converted where it is asked for, and anything else is
//! answered with why.

use std::ffi::c_void;
use std::sync::{Arc, Mutex};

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
    reply: Option<(u64, Persistent, OffThread)>,
}

impl Readback {
    /// Answers with `texels`, `width` by `height` laid out as `layout`,
    /// converted to the format asked for; or with why they could not be
    /// read. From any thread.
    pub fn answer(mut self, read: Result<(Vec<u8>, Texels), String>) {
        let (w, h) = (self.image.width, self.image.height);
        let result = read.and_then(|(texels, layout)| convert(&texels, layout, w, h, self.format));
        self.reply_with(result);
    }

    fn reply_with(&mut self, result: Result<Vec<u8>, String>) {
        if let Some((generation, callback, off_thread)) = self.reply.take() {
            queue_persistent_in(generation, callback, ReplyArg::BytesOrError(result));
            drop(off_thread);
            wake_for_replies();
        }
    }
}

impl Drop for Readback {
    fn drop(&mut self) {
        self.reply_with(Err(
            "the image was not read back: the raster thread ended".into()
        ));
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

/// `texels`, `width` by `height` laid out as `layout`, as `format`.
pub fn convert(
    texels: &[u8],
    layout: Texels,
    width: u32,
    height: u32,
    format: ByteFormat,
) -> Result<Vec<u8>, String> {
    let n = width as usize * height as usize;
    let per = match layout {
        Texels::Rgba8 | Texels::Bgra8 | Texels::R32Float => 4,
        Texels::Rgba32Float => 16,
    };
    if texels.len() != n * per {
        return Err(format!(
            "the image read back is {} bytes where {width}x{height} is {}",
            texels.len(),
            n * per
        ));
    }
    // Impeller's encoder has no color type for one float channel, and says
    // so for every format; an app reads the same here.
    if layout == Texels::R32Float {
        return Err("Failed to get color type from pixel format.".into());
    }
    if format == ByteFormat::RawUnmodified {
        return Ok(texels.to_vec());
    }
    // Every texel as premultiplied RGBA floats, 0 to 1 for the 8-bit ones.
    let float = |b: &[u8]| f32::from_le_bytes([b[0], b[1], b[2], b[3]]);
    let premultiplied: Vec<[f32; 4]> = match layout {
        Texels::Rgba8 => texels
            .chunks_exact(4)
            .map(|t| [t[0], t[1], t[2], t[3]].map(|c| f32::from(c) / 255.0))
            .collect(),
        Texels::Bgra8 => texels
            .chunks_exact(4)
            .map(|t| [t[2], t[1], t[0], t[3]].map(|c| f32::from(c) / 255.0))
            .collect(),
        Texels::Rgba32Float => texels
            .chunks_exact(16)
            .map(|t| {
                [
                    float(&t[0..4]),
                    float(&t[4..8]),
                    float(&t[8..12]),
                    float(&t[12..16]),
                ]
            })
            .collect(),
        Texels::R32Float => texels
            .chunks_exact(4)
            .map(|t| [float(t), 0.0, 0.0, 1.0])
            .collect(),
    };
    let straight = |[r, g, b, a]: [f32; 4]| {
        if a > 0.0 {
            [r / a, g / a, b / a, a]
        } else {
            [0.0; 4]
        }
    };
    let byte = |v: f32| (v.clamp(0.0, 1.0) * 255.0).round() as u8;
    Ok(match format {
        ByteFormat::RawRgba => premultiplied.iter().flat_map(|t| t.map(byte)).collect(),
        ByteFormat::RawStraightRgba => premultiplied
            .iter()
            .flat_map(|t| straight(*t).map(byte))
            .collect(),
        ByteFormat::RawExtendedRgba128 => premultiplied
            .iter()
            .flat_map(|t| straight(*t))
            .flat_map(f32::to_le_bytes)
            .collect(),
        ByteFormat::Png => {
            let rgba: Vec<u8> = premultiplied
                .iter()
                .flat_map(|t| straight(*t).map(byte))
                .collect();
            png_of(&rgba, width, height)?
        }
        ByteFormat::RawUnmodified => unreachable!("returned above"),
    })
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
                reply: Some((generation(), Persistent::new(callback), OffThread::begin())),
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
        }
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
    }
}
