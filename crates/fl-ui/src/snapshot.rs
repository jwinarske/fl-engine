//! `Picture.toImage`, `Picture.toImageSync`, `Scene.toImage` and
//! `Scene.toImageSync`: an image whose texels are a picture or a scene,
//! drawn by the raster thread (the toImage plan's step 2).
//!
//! As upstream's deferred image: the image is made at once, with the size it
//! was asked for, and its scene drawn the first time the raster thread meets
//! it, on the image sink or in a frame that draws it. A picture is a scene of
//! one picture at the origin. `toImage` answers its callback with the same
//! image on the next loop step rather than after the draw: the picture is the
//! same either way, and an app run with no raster thread still gets its
//! answer.
//!
//! A size past the pixel limit every decode is held to is refused before
//! anything is made: by an error string where the native returns one, which
//! dart:ui throws, and as a failed snapshot, which draws as nothing, from
//! `Picture.toImageSync`, whose native returns nothing.

use std::ffi::c_void;
use std::sync::Arc;

use fl_dart_ffi::{args, guard, peer, sys};

use crate::compositing::{LayerOp, Scene};
use crate::image::{check_size, sink, ImageData, Snapshot, TexelFormat};
use crate::painting::Picture;
use crate::platform::{queue_reply, ReplyArg};

/// A Dart String, which dart:ui throws where a native returns one.
///
/// # Safety
/// The isolate is current with an API scope open.
unsafe fn error(msg: &str) -> sys::Dart_Handle {
    let msg = std::ffi::CString::new(msg).unwrap_or_default();
    // SAFETY: per this function's contract.
    unsafe { sys::Dart_NewStringFromCString(msg.as_ptr()) }
}

/// `picture` as a scene: the picture at the origin, the snapshot's top left.
fn scene_of(picture: Arc<Picture>) -> Arc<Scene> {
    Arc::new(Scene {
        ops: vec![LayerOp::AddPicture {
            dx: 0.0,
            dy: 0.0,
            picture,
        }],
    })
}

/// `Picture.toImageSync`'s `targetFormat`, by index: `dontCare`,
/// `rgbaFloat32`, `rFloat32`. An index dart:ui does not have is `dontCare`,
/// as the engine's `Picture::toImageSync` reads it.
fn format_of(index: i32) -> TexelFormat {
    match index {
        1 => TexelFormat::Rgba32Float,
        2 => TexelFormat::R32Float,
        _ => TexelFormat::Rgba8,
    }
}

/// A snapshot of `scene`, or a failed one where the size is refused, told to
/// the raster thread.
fn snapshot(width: u32, height: u32, format: TexelFormat, scene: Arc<Scene>) -> Arc<ImageData> {
    let what = match check_size(width, height) {
        Ok(()) => Snapshot::Scene(scene),
        Err(e) => Snapshot::Failed(e),
    };
    let image = Arc::new(ImageData::snapshot(width, height, format, what));
    sink(&image);
    image
}

/// Attaches `image` to the `_Image` dart:ui made for it.
///
/// # Safety
/// The isolate is current with an API scope open; `out` is a live handle.
unsafe fn attach(out: sys::Dart_Handle, image: Arc<ImageData>) -> Result<(), String> {
    let size = image.size();
    // SAFETY: per this function's contract.
    unsafe { peer::attach(out, image, size) }
}

/// `Void Function(Pointer<Void> this, Uint32 width, Uint32 height, Int32
/// targetFormat, Handle outImage)`.
pub(crate) extern "C" fn picture_to_image_sync(
    picture: *mut c_void,
    width: u32,
    height: u32,
    target_format: i32,
    out: sys::Dart_Handle,
) {
    guard((), || {
        // SAFETY: picture is the receiver's native field.
        let picture = unsafe { peer::with::<Arc<Picture>, _>(picture, |p| Arc::clone(p)) };
        let format = format_of(target_format);
        let image = match picture {
            Some(p) => snapshot(width, height, format, scene_of(p)),
            None => Arc::new(ImageData::snapshot(
                width,
                height,
                format,
                Snapshot::Failed("the picture is disposed".into()),
            )),
        };
        // SAFETY: a Handle-parameter native.
        if let Err(e) = unsafe { attach(out, image) } {
            eprintln!("fl-ui: Picture::toImageSync: {e}");
        }
    });
}

/// `Handle Function(Pointer<Void> this, Uint32 width, Uint32 height, Handle
/// callback)`: null, or why it was refused.
pub(crate) extern "C" fn picture_to_image(
    picture: *mut c_void,
    width: u32,
    height: u32,
    callback: sys::Dart_Handle,
) -> sys::Dart_Handle {
    // SAFETY: a Handle-result native: isolate current, scope open.
    let null = unsafe { args::null() };
    guard(null, || {
        // SAFETY: picture is the receiver's native field; the handles are
        // live.
        unsafe {
            let Some(picture) = peer::with::<Arc<Picture>, _>(picture, |p| Arc::clone(p)) else {
                return error("Picture is null");
            };
            if let Err(e) = check_size(width, height) {
                return error(&e);
            }
            let image = snapshot(width, height, TexelFormat::Rgba8, scene_of(picture));
            queue_reply(callback, ReplyArg::Image(image));
            null
        }
    })
}

/// `Handle Function(Pointer<Void> this, Uint32 width, Uint32 height, Handle
/// outImage)`: null, or why it was refused, which dart:ui throws as a
/// `PictureRasterizationException`.
pub(crate) extern "C" fn scene_to_image_sync(
    scene: *mut c_void,
    width: u32,
    height: u32,
    out: sys::Dart_Handle,
) -> sys::Dart_Handle {
    // SAFETY: a Handle-result native: isolate current, scope open.
    let null = unsafe { args::null() };
    guard(null, || {
        // SAFETY: scene is the receiver's native field; out is live.
        unsafe {
            let Some(scene) = peer::with::<Arc<Scene>, _>(scene, |s| Arc::clone(s)) else {
                return error("Scene is null");
            };
            if let Err(e) = check_size(width, height) {
                return error(&e);
            }
            let image = snapshot(width, height, TexelFormat::Rgba8, scene);
            match attach(out, image) {
                Ok(()) => null,
                Err(e) => error(&format!("Scene::toImageSync: {e}")),
            }
        }
    })
}

/// `Handle Function(Pointer<Void> this, Uint32 width, Uint32 height, Handle
/// callback)`: null, or why it was refused.
pub(crate) extern "C" fn scene_to_image(
    scene: *mut c_void,
    width: u32,
    height: u32,
    callback: sys::Dart_Handle,
) -> sys::Dart_Handle {
    // SAFETY: a Handle-result native: isolate current, scope open.
    let null = unsafe { args::null() };
    guard(null, || {
        // SAFETY: scene is the receiver's native field; the handles are live.
        unsafe {
            let Some(scene) = peer::with::<Arc<Scene>, _>(scene, |s| Arc::clone(s)) else {
                return error("Scene is null");
            };
            if let Err(e) = check_size(width, height) {
                return error(&e);
            }
            let image = snapshot(width, height, TexelFormat::Rgba8, scene);
            queue_reply(callback, ReplyArg::Image(image));
            null
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_target_format_is_read_as_the_engine_reads_it() {
        assert_eq!(format_of(0), TexelFormat::Rgba8);
        assert_eq!(format_of(1), TexelFormat::Rgba32Float);
        assert_eq!(format_of(2), TexelFormat::R32Float);
        assert_eq!(format_of(7), TexelFormat::Rgba8);
    }

    #[test]
    fn a_snapshot_past_the_pixel_limit_is_failed_and_holds_no_scene() {
        let image = snapshot(
            u32::MAX,
            u32::MAX,
            TexelFormat::Rgba8,
            Arc::new(Scene::default()),
        );
        assert!(image.is_snapshot());
        assert!(matches!(image.take_snapshot(), Some(Snapshot::Failed(_))));
        let image = snapshot(8, 8, TexelFormat::R32Float, Arc::new(Scene::default()));
        assert!(matches!(image.take_snapshot(), Some(Snapshot::Scene(_))));
        assert!(image.take_snapshot().is_none(), "the scene is given once");
        assert_eq!(image.size(), 8 * 8 * 4);
    }
}
