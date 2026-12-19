//! `GpuImageSurface`: textures an application draws frames into, one at a
//! time, and the newest presented of them as a `dart:ui` image.
//!
//! A surface keeps the textures it has made and hands one out again once
//! nothing else has it, as the engine's does (`lib/gpu/surface.cc`): not
//! the one being shown, not one a frame still has, not one whose
//! submission is still on its way, and not one an image or a `Texture` an
//! application kept still names.

// The natives are named as the engine exports them.
#![allow(non_snake_case)]

use std::ffi::{c_int, c_void};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use fl_dart_ffi::{args, guard, peer, sys};

use super::texture::{self, Texture};
use super::GpuDevice;
use crate::ImageData;

/// The most textures a surface keeps. One being shown, one being drawn and
/// one on its way are what an application presenting a frame at a time
/// has; this is for one that holds on to frames, and what its textures may
/// hold in all is bounded besides, as every texture's is.
const MAX_RECORDS: usize = 64;

/// What may hold a record's texture and still leave it the surface's own:
/// the record, its image, and the `Texture` of the frame that last had it,
/// until the collector takes that. The engine's
/// `kMaxInternalTextureReferences`.
const OWN_REFERENCES: usize = 3;

/// A surface's frame presented with a command buffer, held by the
/// submission until the thread that carries commands out has taken it or
/// passed it over: from then the order of what draws the frame's texture
/// is settled, and the surface may hand the texture out again.
///
/// The engine holds a frame until the device has finished the submission.
/// Here nothing waits on the device for that: what is drawn into a texture
/// next is carried out after what was submitted before, on one thread and
/// one queue.
#[derive(Debug, Clone)]
pub struct Presented(Arc<Waits>);

#[derive(Debug)]
struct Waits(Arc<AtomicBool>);

impl Drop for Waits {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Release);
    }
}

impl PartialEq for Presented {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }
}

struct Record {
    texture: Arc<Texture>,
    image: Arc<ImageData>,
    size: (u32, u32),
    /// A frame has it, neither presented nor discarded.
    acquired: bool,
    /// Presented with a submission not yet taken.
    pending: Arc<AtomicBool>,
}

impl Record {
    /// Whether an image or a `Texture` an application kept names it.
    fn held_elsewhere(&self) -> bool {
        Arc::strong_count(&self.image) > 1 || Arc::strong_count(&self.texture) > OWN_REFERENCES
    }

    fn pending(&self) -> bool {
        self.pending.load(Ordering::Acquire)
    }
}

struct Surface {
    device: Arc<GpuDevice>,
    size: (u32, u32),
    /// `flutter_gpu`'s index for the pixel format.
    format: i64,
    records: Vec<Option<Record>>,
    current: Option<usize>,
}

/// What a surface asks of a texture: the engine's `CreateTextureRecord`.
fn asked(format: i64, (width, height): (u32, u32)) -> texture::Asked {
    texture::Asked {
        storage_mode: 1,
        format,
        width: i64::from(width),
        height: i64::from(height),
        sample_count: 1,
        texture_type: 0,
        render_target: true,
        shader_read: true,
        shader_write: false,
        mip_level_count: 1,
        layer_count: 1,
    }
}

impl Surface {
    /// A surface of `format`, or `None` for a format no texture of a
    /// surface's could have here: one the device does not draw into and
    /// sample, or that is not drawn as an image.
    fn new(device: Arc<GpuDevice>, size: (u32, u32), format: i64) -> Option<Surface> {
        // Whether the size is one the device has is found when a frame is
        // asked for, as the engine finds it.
        let (spec, _) = texture::describe(&device, &asked(format, (1, 1)))?;
        texture::drawn_as_an_image(&spec).then_some(Surface {
            device,
            size,
            format,
            records: Vec::new(),
            current: None,
        })
    }

    fn reusable(&self, index: usize, record: &Record) -> bool {
        self.current != Some(index)
            && record.size == self.size
            && !record.acquired
            && !record.pending()
            && !record.held_elsewhere()
            // One the device refused to make is not handed out again, and
            // goes at the next chance.
            && !super::has_failed(record.texture.id)
    }

    /// Lets go of the textures that are not the surface's size, or that
    /// the device refused to make, and that nothing has.
    fn prune(&mut self) {
        for (index, slot) in self.records.iter_mut().enumerate() {
            let goes = slot.as_ref().is_some_and(|record| {
                self.current != Some(index)
                    && (record.size != self.size || super::has_failed(record.texture.id))
                    && !record.acquired
                    && !record.pending()
                    && !record.held_elsewhere()
            });
            if goes {
                *slot = None;
            }
        }
        while self.records.last().is_some_and(Option::is_none) {
            self.records.pop();
        }
    }

    /// The texture of the next frame and its index: one nothing has, or a
    /// new one. `None` where there is none to be had.
    fn acquire(&mut self) -> Option<(usize, Arc<Texture>)> {
        // What the device refused since the last frame makes room first.
        self.prune();
        let mut free = None;
        for (index, slot) in self.records.iter().enumerate() {
            match slot {
                None => free = free.or(Some(index)),
                Some(record) if self.reusable(index, record) => {
                    let texture = Arc::clone(&record.texture);
                    if let Some(record) = self.records[index].as_mut() {
                        record.acquired = true;
                    }
                    return Some((index, texture));
                }
                Some(_) => {}
            }
        }
        if free.is_none() && self.records.len() == MAX_RECORDS {
            eprintln!(
                "fl-ui: a GpuImageSurface here keeps at most {MAX_RECORDS} textures, and \
                 something has every one of them"
            );
            return None;
        }
        let asked = asked(self.format, self.size);
        let Some((spec, layout)) = texture::describe(&self.device, &asked) else {
            texture::say_past_the_device(&self.device, &asked);
            return None;
        };
        let texture = texture::make(&self.device, spec, layout)?;
        let image = texture::as_image(&texture)?;
        let record = Record {
            texture: Arc::clone(&texture),
            image,
            size: self.size,
            acquired: true,
            pending: Arc::new(AtomicBool::new(false)),
        };
        let index = match free {
            Some(index) => {
                self.records[index] = Some(record);
                index
            }
            None => {
                self.records.push(Some(record));
                self.records.len() - 1
            }
        };
        Some((index, texture))
    }

    /// Presents frame `index` with what `with` takes it for: the command
    /// buffer, which says whether it could.
    fn present(
        &mut self,
        index: i64,
        with: impl FnOnce(Presented) -> bool,
    ) -> Result<(), &'static str> {
        let index = usize::try_from(index).map_err(|_| "Invalid SurfaceFrame texture index.")?;
        if index >= self.records.len() {
            return Err("SurfaceFrame does not belong to this GpuSurface.");
        }
        let record = self.records[index]
            .as_mut()
            .filter(|record| record.acquired)
            .ok_or("SurfaceFrame has already been presented or discarded.")?;
        record.pending.store(true, Ordering::Release);
        // Dropped where it is not taken, which is what says it no longer
        // waits.
        if !with(Presented(Arc::new(Waits(Arc::clone(&record.pending))))) {
            return Err(
                "SurfaceFrame.present must be called before submitting the command buffer.",
            );
        }
        record.acquired = false;
        self.current = Some(index);
        self.prune();
        Ok(())
    }

    fn discard(&mut self, index: i64) {
        let record = usize::try_from(index)
            .ok()
            .and_then(|index| self.records.get_mut(index))
            .and_then(Option::as_mut);
        if let Some(record) = record {
            record.acquired = false;
        }
    }

    fn current_image(&self) -> Option<Arc<ImageData>> {
        let record = self.records.get(self.current?)?.as_ref()?;
        Some(Arc::clone(&record.image))
    }

    fn resize(&mut self, size: (u32, u32)) -> Result<(), &'static str> {
        if self.records.iter().flatten().any(|record| record.acquired) {
            return Err("GpuSurface.resize cannot be called while a SurfaceFrame is acquired.");
        }
        self.size = size;
        self.prune();
        Ok(())
    }

    fn textures(&self) -> usize {
        self.records.iter().flatten().count()
    }
}

/// A side asked for, if it is more than nothing.
fn side(asked: c_int) -> Option<u32> {
    u32::try_from(asked).ok().filter(|side| *side > 0)
}

/// # Safety
/// The isolate is current with an API scope open.
unsafe fn string(msg: &str) -> sys::Dart_Handle {
    // SAFETY: per this function's contract; the bytes are valid UTF-8 of
    // that length.
    unsafe { sys::Dart_NewStringFromUTF8(msg.as_ptr(), msg.len() as isize) }
}

/// `Handle Function(Handle, Pointer<Void>, Int, Int, Int)`: null, or why
/// there is no surface.
#[no_mangle]
pub extern "C" fn InternalFlutterGpu_Surface_Initialize(
    wrapper: sys::Dart_Handle,
    context: *mut c_void,
    width: c_int,
    height: c_int,
    format: c_int,
) -> sys::Dart_Handle {
    // SAFETY: a Handle-parameter native: isolate current, scope open.
    guard(unsafe { args::null() }, || unsafe {
        let (Some(width), Some(height)) = (side(width), side(height)) else {
            return string("GpuSurface dimensions must be greater than zero.");
        };
        // `context` is the VM's pointer for the `GpuContext`.
        let Some(device) = super::context::device_of(context) else {
            return string("GpuSurface requires a Flutter GPU context.");
        };
        let Some(surface) = Surface::new(device, (width, height), i64::from(format)) else {
            return string("Unsupported GpuSurface pixel format.");
        };
        match peer::attach(wrapper, surface, 0) {
            Ok(()) => args::null(),
            Err(e) => string(&format!("GpuSurface: {e}")),
        }
    })
}

/// `Int Function(Pointer<Void>, Handle)`: makes `texture_wrapper` the
/// texture of the next frame and answers its index, or -1.
#[no_mangle]
pub extern "C" fn InternalFlutterGpu_Surface_AcquireNextFrame(
    surface: *mut c_void,
    texture_wrapper: sys::Dart_Handle,
) -> c_int {
    guard(-1, || {
        // SAFETY: `surface` is the VM's pointer for the receiver.
        let acquired = unsafe { peer::with::<Surface, _>(surface, Surface::acquire) };
        let Some(Some((index, texture))) = acquired else {
            return -1;
        };
        // The record keeps the texture, and this is the frame's name for
        // it. The collector is told of the texture's bytes with each: a
        // texture is not handed out again while a frame's `Texture` that
        // is no longer used still names it, so that one going matters.
        let held = usize::try_from(texture.held()).unwrap_or(usize::MAX);
        // SAFETY: a Handle-parameter native; a live handle.
        let attached = unsafe { peer::attach(texture_wrapper, texture, held) };
        match (attached, c_int::try_from(index)) {
            (Ok(()), Ok(index)) => index,
            (attached, _) => {
                if let Err(e) = attached {
                    eprintln!("fl-ui: GpuImageSurface: {e}");
                }
                // No frame has it after all.
                // SAFETY: as above.
                unsafe {
                    peer::with::<Surface, _>(surface, |s| s.discard(index as i64));
                }
                -1
            }
        }
    })
}

/// `Handle Function(Pointer<Void>, Int, Pointer<Void>)`: null, or why the
/// frame was not presented.
#[no_mangle]
pub extern "C" fn InternalFlutterGpu_Surface_PresentFrame(
    surface: *mut c_void,
    texture_index: c_int,
    command_buffer: *mut c_void,
) -> sys::Dart_Handle {
    // SAFETY: called from Dart: isolate current, scope open.
    guard(unsafe { args::null() }, || unsafe {
        // `surface` and `command_buffer` are the VM's pointers for the
        // receiver and the argument.
        let presented = peer::with::<Surface, _>(surface, |s| {
            s.present(i64::from(texture_index), |frame| {
                super::command_buffer::present(command_buffer, frame)
            })
        });
        match presented {
            Some(Ok(())) => args::null(),
            Some(Err(why)) => string(why),
            None => string("SurfaceFrame does not belong to this GpuSurface."),
        }
    })
}

/// `Void Function(Pointer<Void>, Int)`.
#[no_mangle]
pub extern "C" fn InternalFlutterGpu_Surface_DiscardFrame(
    surface: *mut c_void,
    texture_index: c_int,
) {
    guard((), || {
        // SAFETY: `surface` is the VM's pointer for the receiver.
        unsafe {
            peer::with::<Surface, _>(surface, |s| s.discard(i64::from(texture_index)));
        }
    });
}

/// `Handle Function(Pointer<Void>)`: the frame presented last as an image,
/// or null before there is one.
#[no_mangle]
pub extern "C" fn InternalFlutterGpu_Surface_GetCurrentImage(
    surface: *mut c_void,
) -> sys::Dart_Handle {
    // SAFETY: called from Dart: isolate current, scope open.
    guard(unsafe { args::null() }, || unsafe {
        // `surface` is the VM's pointer for the receiver.
        let Some(Some(image)) = peer::with::<Surface, _>(surface, |s| s.current_image()) else {
            return args::null();
        };
        match crate::image::new_wrapped_image(&image) {
            Ok(handle) => handle,
            Err(e) => {
                eprintln!("fl-ui: GpuImageSurface.currentImage: {e}");
                args::null()
            }
        }
    })
}

/// `Handle Function(Pointer<Void>, Int, Int)`: null, or why the surface is
/// the size it was.
#[no_mangle]
pub extern "C" fn InternalFlutterGpu_Surface_Resize(
    surface: *mut c_void,
    width: c_int,
    height: c_int,
) -> sys::Dart_Handle {
    // SAFETY: called from Dart: isolate current, scope open.
    guard(unsafe { args::null() }, || unsafe {
        let (Some(width), Some(height)) = (side(width), side(height)) else {
            return string("GpuSurface dimensions must be greater than zero.");
        };
        // `surface` is the VM's pointer for the receiver.
        match peer::with::<Surface, _>(surface, |s| s.resize((width, height))) {
            Some(Ok(())) => args::null(),
            Some(Err(why)) => string(why),
            None => string("GpuSurface.resize: not a surface"),
        }
    })
}

/// `Int Function(Pointer<Void>)`: the textures the surface keeps.
#[no_mangle]
pub extern "C" fn InternalFlutterGpu_Surface_GetBackingTextureCount(surface: *mut c_void) -> c_int {
    guard(0, || {
        // SAFETY: `surface` is the VM's pointer for the receiver.
        unsafe { peer::with::<Surface, _>(surface, |s| s.textures()) }
            .and_then(|n| c_int::try_from(n).ok())
            .unwrap_or(0)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const RGBA: i64 = 4;
    const D32S8: i64 = 13;

    fn surface() -> Surface {
        Surface::new(Arc::new(texture::tests::device()), (64, 32), RGBA).expect("a surface")
    }

    /// Presents `index` with a submission, which the test holds until it
    /// lets it go.
    fn present(surface: &mut Surface, index: usize) -> Presented {
        let mut taken = None;
        surface
            .present(index as i64, |frame| {
                taken = Some(frame);
                true
            })
            .expect("presented");
        taken.expect("taken")
    }

    /// A surface is of a format its textures are drawn into, sampled and
    /// drawn as an image in.
    #[test]
    fn a_surface_is_of_a_format_an_image_is_drawn_in() {
        let device = Arc::new(texture::tests::device());
        assert!(Surface::new(Arc::clone(&device), (8, 8), RGBA).is_some());
        // Depth and stencil; no format at all; one past the last.
        for format in [D32S8, 0, 999, -1] {
            assert!(
                Surface::new(Arc::clone(&device), (8, 8), format).is_none(),
                "format {format}"
            );
        }
    }

    /// A frame's texture is not handed out again while the frame has it,
    /// while it is the one shown, or while its submission waits; then it
    /// is.
    #[test]
    fn a_texture_is_handed_out_again_once_nothing_has_it() {
        let mut s = surface();
        let (first, texture) = s.acquire().expect("a frame");
        assert_eq!(first, 0);
        // The frame's `Texture`, as the wrapper holds it.
        let wrapper = texture;
        let (second, _) = s.acquire().expect("another");
        assert_eq!(second, 1, "the first is a frame's still");
        s.discard(second as i64);

        let waits = present(&mut s, first);
        assert_eq!(s.current, Some(first));
        // Shown: the discarded one is what comes next.
        assert_eq!(s.acquire().expect("a frame").0, second);
        let waits_second = present(&mut s, second);
        // The first is shown no longer, and its submission still waits.
        assert_eq!(s.acquire().expect("a frame").0, 2);
        s.discard(2);
        drop(waits);
        assert_eq!(s.acquire().expect("a frame").0, first, "taken, so free");
        s.discard(first as i64);
        drop(waits_second);
        drop(wrapper);
        assert_eq!(s.textures(), 3);
    }

    /// A submission that is cloned on its way waits until every copy of it
    /// is gone, and one never taken does not wait.
    #[test]
    fn a_presented_frame_waits_for_its_submission() {
        let mut s = surface();
        let (index, _) = s.acquire().expect("a frame");
        let waits = present(&mut s, index);
        let pending = || s.records[index].as_ref().expect("a record").pending();
        assert!(pending());
        let copy = waits.clone();
        assert_eq!(copy, waits);
        drop(waits);
        assert!(pending(), "a copy of the submission is still on its way");
        drop(copy);
        assert!(!pending());

        // A command buffer already submitted takes nothing.
        let (other, _) = s.acquire().expect("a frame");
        assert_eq!(
            s.present(other as i64, |_| false),
            Err("SurfaceFrame.present must be called before submitting the command buffer.")
        );
        let record = s.records[other].as_ref().expect("a record");
        assert!(!record.pending(), "nothing took it");
        assert!(record.acquired, "the frame has it still, to present again");
        assert_eq!(s.current, Some(index), "what is shown is what was");
    }

    /// A texture an image or an application's `Texture` still names is not
    /// handed out again, and is the surface's once they are gone.
    #[test]
    fn a_texture_something_else_names_is_not_handed_out() {
        let mut s = surface();
        let (first, _) = s.acquire().expect("a frame");
        drop(present(&mut s, first));
        let (second, _) = s.acquire().expect("a frame");
        // The first is shown; its image is kept past its being shown.
        let image = s.current_image().expect("an image");
        assert!(image.texture().is_some());
        drop(present(&mut s, second));
        assert_eq!(
            s.acquire().expect("a frame").0,
            2,
            "an image names the first"
        );
        s.discard(2);
        drop(image);
        assert_eq!(s.acquire().expect("a frame").0, first);
    }

    /// A frame is presented once, and only one of this surface's.
    #[test]
    fn a_frame_is_presented_once() {
        let mut s = surface();
        let (index, _) = s.acquire().expect("a frame");
        assert_eq!(
            s.present(-1, |_| true),
            Err("Invalid SurfaceFrame texture index.")
        );
        for outside in [1, i64::from(c_int::MAX)] {
            assert_eq!(
                s.present(outside, |_| true),
                Err("SurfaceFrame does not belong to this GpuSurface.")
            );
        }
        drop(present(&mut s, index));
        assert_eq!(
            s.present(index as i64, |_| true),
            Err("SurfaceFrame has already been presented or discarded.")
        );
        let (other, _) = s.acquire().expect("a frame");
        s.discard(other as i64);
        assert_eq!(
            s.present(other as i64, |_| true),
            Err("SurfaceFrame has already been presented or discarded.")
        );
        // Discarding what is not a frame does nothing.
        s.discard(-1);
        s.discard(99);
        assert_eq!(s.current, Some(index));
    }

    /// A resize waits for no frame to be out, keeps what is shown, and
    /// lets go of the textures of the old size that nothing has.
    #[test]
    fn a_resize_lets_go_of_what_nothing_has() {
        let mut s = surface();
        let (first, _) = s.acquire().expect("a frame");
        assert_eq!(
            s.resize((8, 8)),
            Err("GpuSurface.resize cannot be called while a SurfaceFrame is acquired.")
        );
        assert_eq!(s.size, (64, 32));
        drop(present(&mut s, first));
        let (second, _) = s.acquire().expect("a frame");
        s.discard(second as i64);
        assert_eq!(s.textures(), 2);

        s.resize((8, 8)).expect("resized");
        assert_eq!(s.textures(), 1, "the one shown stays");
        assert!(s.current_image().is_some());
        // The old size is not handed out, and the new takes the freed
        // place.
        let (third, texture) = s.acquire().expect("a frame");
        assert_eq!(third, 1);
        assert_eq!((texture.spec.width, texture.spec.height), (8, 8));
        drop(present(&mut s, third));
        // Shown no longer, the first goes at the next chance.
        s.resize((8, 8)).expect("resized");
        assert_eq!(s.textures(), 1);
        assert_eq!(s.current, Some(third));
    }

    /// A texture the device refused to make is not handed out again, and
    /// gives its place up once no frame has it: a device that refuses does
    /// not fill the surface.
    #[test]
    fn a_texture_the_device_refused_gives_up_its_place() {
        let mut s = surface();
        let (first, texture) = s.acquire().expect("a frame");
        crate::gpu::new_failed_for_test(texture.id);
        drop(texture);
        // The frame has it still.
        assert_eq!(s.acquire().expect("a frame").0, 1);
        assert_eq!(s.textures(), 2);
        s.discard(first as i64);
        s.discard(1);
        // Its place is taken by a new one, and not by it.
        let (again, texture) = s.acquire().expect("a frame");
        assert_eq!(again, 1, "the one that was made is handed out");
        assert!(!crate::gpu::has_failed(texture.id));
        assert_eq!(s.textures(), 1, "the refused one is gone");
    }

    /// A texture a fourth thing names, as the `Texture` of an image of it
    /// is, is not handed out until that is gone.
    #[test]
    fn a_texture_a_fourth_names_is_not_handed_out() {
        let mut s = surface();
        let (first, wrapper) = s.acquire().expect("a frame");
        drop(present(&mut s, first));
        let (second, _) = s.acquire().expect("a frame");
        drop(present(&mut s, second));
        // The record, its image and the frame's `Texture`: the surface's
        // own, and handed out.
        assert_eq!(s.acquire().expect("a frame").0, first);
        s.discard(first as i64);
        let fourth = Arc::clone(&wrapper);
        assert_eq!(s.acquire().expect("a frame").0, 2, "four name the first");
        s.discard(2);
        drop(fourth);
        assert_eq!(s.acquire().expect("a frame").0, first);
    }

    /// A surface keeps a bounded number of textures, and a size the device
    /// has none of gives no frame.
    #[test]
    fn a_surface_is_bounded() {
        let mut s = surface();
        // 8 by 8 of four bytes: far inside the test device's megabyte.
        s.resize((8, 8)).expect("resized");
        for index in 0..MAX_RECORDS {
            assert_eq!(s.acquire().expect("a frame").0, index);
        }
        assert!(s.acquire().is_none(), "every one is a frame's");
        s.discard(5);
        assert_eq!(s.acquire().expect("a frame").0, 5);

        let mut large = surface();
        large.resize((8192, 8192)).expect("resized");
        assert!(large.acquire().is_none(), "past the device's largest");
        assert_eq!(large.textures(), 0);
    }
}
