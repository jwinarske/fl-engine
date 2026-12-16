//! `GpuContext`: what the device can do, asked before anything is drawn.

// The natives are named as the engine exports them.
#![allow(non_snake_case)]

use std::ffi::{c_int, c_void};
use std::sync::{Arc, Condvar, Mutex};
use std::time::Duration;

use fl_dart_ffi::{args, guard, peer, sys};

/// How many values `flutter_gpu`'s `PixelFormat` has, `unknown` included: a
/// format is its index there, and 0 is `unknown`.
pub const PIXEL_FORMATS: usize = 31;

/// How many values `flutter_gpu`'s `TextureCompressionFamily` has: BC, ETC2,
/// ASTC and HDR ASTC, in that order.
pub const COMPRESSION_FAMILIES: usize = 4;

// `PixelFormat`'s indices that are named here.
const R8G8B8A8_UNORM: usize = 4;
pub(super) const S8_UINT: usize = 11;
const D24_UNORM_S8_UINT: usize = 12;
const D32_FLOAT_S8_UINT: usize = 13;
const FIRST_COMPRESSED: usize = 14;

/// What a device can do with one pixel format.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct FormatUses {
    /// A shader can sample it.
    pub sampled: bool,
    /// A pass can draw into it: as color, or as depth and stencil for a
    /// format that is one.
    pub render_target: bool,
    /// A sampler can filter it linearly, and not only take the nearest
    /// texel.
    pub linear: bool,
    /// A texture of it can be made holding zeros: the device copies into
    /// it, and it is not compressed (#160).
    pub zeroable: bool,
}

/// A device, as `flutter_gpu`'s context describes one. Taken on the raster
/// thread from the device it made, and read on the UI thread.
#[derive(Debug, Clone, PartialEq)]
pub struct GpuDevice {
    /// Each format's uses, at `flutter_gpu`'s index for it. Index 0,
    /// `unknown`, has none.
    pub formats: [FormatUses; PIXEL_FORMATS],
    /// Whether every format of a compression family can be sampled, at
    /// `TextureCompressionFamily`'s index.
    pub compression: [bool; COMPRESSION_FAMILIES],
    /// The alignment a uniform's offset in its buffer needs, in bytes.
    pub minimum_uniform_byte_alignment: u32,
    /// Whether a pass can draw into a four-sample attachment and resolve it.
    pub offscreen_msaa: bool,
    /// Whether a shader can sample a texture as an array of layers.
    pub texture_arrays: bool,
    /// The most anisotropy a sampler can ask for; 1 is none.
    pub max_sampler_anisotropy: u32,
    /// The most bytes an application's buffers may hold at once. A buffer
    /// that would take them past it is refused when it is made, where the
    /// device would be asked for memory it may not have.
    pub buffer_budget: u64,
    /// The same for its textures, each counted at what it takes on the
    /// device: every level, slice and sample.
    pub texture_budget: u64,
    /// The longest side a texture may have.
    pub max_texture_size: u32,
    /// Whether triangles can be drawn as their edges (`PolygonMode.line`).
    pub polygon_lines: bool,
    /// Whether a pass can load what an attachment held when the attachment
    /// is not its texture's first level and slice: one driver loads the
    /// first into it instead.
    pub subresource_load: bool,
    /// The most color attachments a pass may have.
    pub max_color_attachments: u32,
    /// Whether the device bounds what an indexed draw reads of its vertex
    /// buffers (`VK_EXT_pipeline_robustness`). Where not, a draw's largest
    /// index is checked before it is sent (#132).
    pub pipeline_robustness: bool,
    /// Whether the color attachments of one pass may each blend their own
    /// way (`independentBlend`); where not, they all blend alike.
    pub independent_blend: bool,
    /// What the device does with a stencil write mask, measured on the
    /// raster thread after the device is described (#193).
    pub stencil_masks: StencilMasks,
    /// The most states and kinds of pass one pipeline may be drawn with:
    /// the device keeps a pipeline of its own for each.
    pub max_pipeline_states: u32,
    /// The widest and the tallest a viewport may be.
    pub max_viewport: [u32; 2],
    /// The least and the greatest any edge of a viewport may be at.
    pub viewport_bounds: [f32; 2],
    /// The longest range of a buffer a uniform block may be bound to.
    pub max_uniform_range: u32,
}

/// The depth and stencil format a device that draws into what `target`
/// says gives an application that names none, or 0.
pub fn default_depth_stencil(target: impl Fn(usize) -> bool) -> usize {
    [D24_UNORM_S8_UINT, D32_FLOAT_S8_UINT]
        .into_iter()
        .find(|&f| target(f))
        .unwrap_or(0)
}

impl GpuDevice {
    /// The format an offscreen color target is given unless one is named:
    /// eight-bit RGBA, as Impeller's Vulkan backend answers, or `unknown`
    /// on a device that cannot draw into it.
    fn default_color_format(&self) -> usize {
        if self.formats[R8G8B8A8_UNORM].render_target {
            R8G8B8A8_UNORM
        } else {
            0
        }
    }

    /// Impeller's order: 24-bit depth with stencil where the device draws
    /// into it, 32-bit float depth with stencil otherwise.
    fn default_depth_stencil_format(&self) -> usize {
        default_depth_stencil(|f| self.formats[f].render_target)
    }

    /// Stencil alone where the device draws into it, and the depth and
    /// stencil format otherwise.
    fn default_stencil_format(&self) -> usize {
        if self.formats[S8_UINT].render_target {
            S8_UINT
        } else {
            self.default_depth_stencil_format()
        }
    }

    /// Whether a texture of `format` can be made with these uses.
    ///
    /// Impeller answers yes for every format that is not compressed,
    /// whatever the device says of it; this answers what the device says.
    /// Nothing here lets a shader write a texture, so that use is refused.
    fn supports_texture_format(
        &self,
        format: usize,
        render_target: bool,
        shader_read: bool,
        shader_write: bool,
    ) -> bool {
        let Some(uses) = self.formats.get(format).filter(|_| format != 0) else {
            return false;
        };
        if shader_write {
            return false;
        }
        if format >= FIRST_COMPRESSED && (render_target || !shader_read) {
            return false;
        }
        (!shader_read || uses.sampled) && (!render_target || uses.render_target)
    }
}

/// What a device does with a stencil write mask.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Masks {
    /// Whether a mask keeps bits from being written. Where not, a draw that
    /// writes stencil through a mask of fewer than all eight bits is
    /// refused: the device would write them all.
    pub held_back: bool,
    /// Whether each face's mask is its own. Where not, a draw whose back
    /// face writes stencil through a mask other than the front's is
    /// refused: the device would use the front's for both.
    pub per_face: bool,
}

/// How long a draw that needs [`Masks`] waits for them to be measured
/// before it goes by what the device's name says: 5 s, once.
const MEASURE_WAIT: Duration = Duration::from_secs(5);

/// [`Masks`] as the device's name says they are, until the raster thread
/// has measured them ([`StencilMasks::measured`]), where it is asked to.
/// It measures them after it has described the device, while the
/// application starts: a submission for each depth and stencil format,
/// waited for, which takes 76 ms on a Raspberry Pi 5.
///
/// Read only by a draw that writes stencil through a mask, which waits for
/// the measurement if it has not been made.
#[derive(Clone)]
pub struct StencilMasks(Arc<(Mutex<(Masks, bool)>, Condvar)>);

impl StencilMasks {
    /// What the device's name says, to be measured.
    pub fn named(masks: Masks) -> StencilMasks {
        StencilMasks(Arc::new((Mutex::new((masks, false)), Condvar::new())))
    }

    /// Known already, with nothing to wait for.
    pub fn known(masks: Masks) -> StencilMasks {
        StencilMasks(Arc::new((Mutex::new((masks, true)), Condvar::new())))
    }

    /// What was measured: from the raster thread, once.
    pub fn measured(&self, masks: Masks) {
        let (cell, ready) = &*self.0;
        *cell.lock().unwrap_or_else(|e| e.into_inner()) = (masks, true);
        ready.notify_all();
    }

    /// Whether the answer is settled: measured, known without measuring,
    /// or given up waiting for.
    pub fn is_measured(&self) -> bool {
        self.now().1
    }

    /// The answer, once measured. If that takes longer than 5 s, what the
    /// name says, without waiting again until a measurement arrives: a
    /// raster thread that never measures keeps one draw waiting, not every
    /// one.
    pub fn wait(&self) -> Masks {
        self.wait_at_most(MEASURE_WAIT)
    }

    fn wait_at_most(&self, longest: Duration) -> Masks {
        let (cell, ready) = &*self.0;
        let held = cell.lock().unwrap_or_else(|e| e.into_inner());
        let (mut held, _) = ready
            .wait_timeout_while(held, longest, |(_, known)| !*known)
            .unwrap_or_else(|e| e.into_inner());
        held.1 = true;
        held.0
    }

    fn now(&self) -> (Masks, bool) {
        *self.0 .0.lock().unwrap_or_else(|e| e.into_inner())
    }
}

impl std::fmt::Debug for StencilMasks {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let (masks, known) = self.now();
        f.debug_struct("StencilMasks")
            .field("masks", &masks)
            .field("measured", &known)
            .finish()
    }
}

impl PartialEq for StencilMasks {
    fn eq(&self, other: &StencilMasks) -> bool {
        Arc::ptr_eq(&self.0, &other.0) || self.now() == other.now()
    }
}

/// The context's peer: the device it was made for.
struct Context(Arc<GpuDevice>);

/// The device of the context whose peer `raw` is, for a native that is
/// handed the context to make something with.
///
/// # Safety
/// `raw` is the `Pointer<Void>` the VM passed for a `GpuContext`.
pub(super) unsafe fn device_of(raw: *mut c_void) -> Option<Arc<GpuDevice>> {
    // SAFETY: per this function's contract.
    unsafe { peer::with::<Context, _>(raw, |c| Arc::clone(&c.0)) }
}

/// # Safety
/// `raw` is the `Pointer<Void>` the VM passed for a `GpuContext`.
unsafe fn with<R>(raw: *mut c_void, default: R, f: impl FnOnce(&GpuDevice) -> R) -> R {
    // SAFETY: per this function's contract.
    unsafe { peer::with::<Context, R>(raw, |c| f(&c.0)) }.unwrap_or(default)
}

/// A format's index as the native returns it. Dart's `Int` is C's `int`,
/// in a native's result as in its parameters: 32 bits, whose upper half of
/// a register or a stack slot is whatever was there.
fn index(format: usize) -> c_int {
    c_int::try_from(format).unwrap_or(0)
}

/// A count as the native returns it, held to what an `int` has.
fn count(n: u32) -> c_int {
    c_int::try_from(n).unwrap_or(c_int::MAX)
}

/// `Handle Function(Handle)`: null, or why there is no context.
#[no_mangle]
pub extern "C" fn InternalFlutterGpu_Context_InitializeDefault(
    wrapper: sys::Dart_Handle,
) -> sys::Dart_Handle {
    // SAFETY: a Handle-parameter native: isolate current, scope open.
    guard(unsafe { args::null() }, || unsafe {
        let device = match super::device() {
            Ok(device) => device,
            Err(super::NoDevice::None) => {
                return string(
                    "Flutter GPU needs a Vulkan device, and this run has none to draw with.",
                );
            }
            Err(super::NoDevice::OffTheUiThread) => {
                return string(
                    "Flutter GPU is used from the root isolate, and this is another: what it \
                     made would reach the device out of order with what the root isolate makes.",
                );
            }
        };
        match peer::attach(wrapper, Context(device), 0) {
            Ok(()) => args::null(),
            Err(e) => string(&format!("Flutter GPU context: {e}")),
        }
    })
}

/// # Safety
/// The isolate is current with an API scope open.
unsafe fn string(msg: &str) -> sys::Dart_Handle {
    // SAFETY: per this function's contract.
    unsafe { sys::Dart_NewStringFromUTF8(msg.as_ptr(), msg.len() as isize) }
}

/// `Int Function(Pointer<Void>)`.
#[no_mangle]
pub extern "C" fn InternalFlutterGpu_Context_GetDefaultColorFormat(raw: *mut c_void) -> c_int {
    // SAFETY: `raw` is the VM's pointer for the `GpuContext` argument.
    guard(0, || unsafe {
        with(raw, 0, |d| index(d.default_color_format()))
    })
}

/// `Int Function(Pointer<Void>)`.
#[no_mangle]
pub extern "C" fn InternalFlutterGpu_Context_GetDefaultStencilFormat(raw: *mut c_void) -> c_int {
    // SAFETY: as `InternalFlutterGpu_Context_GetDefaultColorFormat`.
    guard(0, || unsafe {
        with(raw, 0, |d| index(d.default_stencil_format()))
    })
}

/// `Int Function(Pointer<Void>)`.
#[no_mangle]
pub extern "C" fn InternalFlutterGpu_Context_GetDefaultDepthStencilFormat(
    raw: *mut c_void,
) -> c_int {
    // SAFETY: as `InternalFlutterGpu_Context_GetDefaultColorFormat`.
    guard(0, || unsafe {
        with(raw, 0, |d| index(d.default_depth_stencil_format()))
    })
}

/// `Int Function(Pointer<Void>)`.
#[no_mangle]
pub extern "C" fn InternalFlutterGpu_Context_GetMinimumUniformByteAlignment(
    raw: *mut c_void,
) -> c_int {
    // SAFETY: as `InternalFlutterGpu_Context_GetDefaultColorFormat`.
    guard(1, || unsafe {
        with(raw, 1, |d| count(d.minimum_uniform_byte_alignment))
    })
}

/// `Bool Function(Pointer<Void>)`.
#[no_mangle]
pub extern "C" fn InternalFlutterGpu_Context_GetSupportsOffscreenMSAA(raw: *mut c_void) -> bool {
    // SAFETY: as `InternalFlutterGpu_Context_GetDefaultColorFormat`.
    guard(false, || unsafe { with(raw, false, |d| d.offscreen_msaa) })
}

/// `Bool Function(Pointer<Void>)`. A pass draws into any level of a texture.
#[no_mangle]
pub extern "C" fn InternalFlutterGpu_Context_GetSupportsFramebufferRenderMipmap(
    raw: *mut c_void,
) -> bool {
    // SAFETY: as `InternalFlutterGpu_Context_GetDefaultColorFormat`.
    guard(false, || unsafe { with(raw, false, |_| true) })
}

/// `Bool Function(Pointer<Void>)`. Each level of a texture is written on
/// its own.
#[no_mangle]
pub extern "C" fn InternalFlutterGpu_Context_GetSupportsManuallyMippedTextures(
    raw: *mut c_void,
) -> bool {
    // SAFETY: as `InternalFlutterGpu_Context_GetDefaultColorFormat`.
    guard(false, || unsafe { with(raw, false, |_| true) })
}

/// `Bool Function(Pointer<Void>)`.
#[no_mangle]
pub extern "C" fn InternalFlutterGpu_Context_GetSupportsTextureArrays(raw: *mut c_void) -> bool {
    // SAFETY: as `InternalFlutterGpu_Context_GetDefaultColorFormat`.
    guard(false, || unsafe { with(raw, false, |d| d.texture_arrays) })
}

/// `Int Function(Pointer<Void>)`.
#[no_mangle]
pub extern "C" fn InternalFlutterGpu_Context_GetMaxSamplerAnisotropy(raw: *mut c_void) -> c_int {
    // SAFETY: as `InternalFlutterGpu_Context_GetDefaultColorFormat`.
    guard(1, || unsafe {
        with(raw, 1, |d| count(d.max_sampler_anisotropy.max(1)))
    })
}

/// `Bool Function(Pointer<Void>, Int)`.
#[no_mangle]
pub extern "C" fn InternalFlutterGpu_Context_SupportsTextureCompression(
    raw: *mut c_void,
    family: c_int,
) -> bool {
    // SAFETY: as `InternalFlutterGpu_Context_GetDefaultColorFormat`.
    guard(false, || unsafe {
        with(raw, false, |d| {
            usize::try_from(family)
                .ok()
                .and_then(|f| d.compression.get(f).copied())
                .unwrap_or(false)
        })
    })
}

/// `Bool Function(Pointer<Void>, Int, Bool, Bool, Bool)`.
#[no_mangle]
pub extern "C" fn InternalFlutterGpu_Context_SupportsTextureFormat(
    raw: *mut c_void,
    format: c_int,
    render_target: bool,
    shader_read: bool,
    shader_write: bool,
) -> bool {
    // SAFETY: as `InternalFlutterGpu_Context_GetDefaultColorFormat`.
    guard(false, || unsafe {
        with(raw, false, |d| {
            usize::try_from(format).is_ok_and(|f| {
                d.supports_texture_format(f, render_target, shader_read, shader_write)
            })
        })
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn device(render: &[usize], sample: &[usize]) -> GpuDevice {
        let mut formats = [FormatUses::default(); PIXEL_FORMATS];
        for &f in render {
            formats[f].render_target = true;
        }
        for &f in sample {
            formats[f].sampled = true;
        }
        GpuDevice {
            formats,
            compression: [false, true, false, false],
            minimum_uniform_byte_alignment: 64,
            offscreen_msaa: true,
            texture_arrays: false,
            max_sampler_anisotropy: 1,
            buffer_budget: 1 << 20,
            texture_budget: 1 << 20,
            max_texture_size: 4096,
            polygon_lines: true,
            subresource_load: true,
            max_color_attachments: 4,
            pipeline_robustness: true,
            independent_blend: true,
            stencil_masks: StencilMasks::known(Masks {
                held_back: true,
                per_face: true,
            }),
            max_pipeline_states: 1024,
            max_viewport: [4096, 4096],
            viewport_bounds: [-8192.0, 8191.0],
            max_uniform_range: 16384,
        }
    }

    /// A draw that needs the masks waits for the raster thread to measure
    /// them, and is answered with what it measured (#193).
    #[test]
    fn stencil_masks_are_waited_for_until_measured() {
        let named = Masks {
            held_back: true,
            per_face: true,
        };
        let found = Masks {
            held_back: false,
            per_face: true,
        };
        let masks = StencilMasks::named(named);
        assert!(!masks.is_measured());
        let raster = masks.clone();
        let measuring = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(50));
            raster.measured(found);
        });
        assert_eq!(masks.wait(), found);
        assert!(masks.is_measured());
        measuring.join().unwrap();
        // Never measured: one wait, and then the name's answer at once,
        // until a measurement arrives.
        let never = StencilMasks::named(named);
        assert_eq!(never.wait_at_most(Duration::from_millis(20)), named);
        assert!(never.is_measured());
        assert_eq!(never.wait_at_most(Duration::from_secs(60)), named);
        never.measured(found);
        assert_eq!(never.wait(), found);
        // Known from the start: nothing waited for.
        assert!(StencilMasks::known(named).is_measured());
        assert_eq!(StencilMasks::known(named).wait(), named);
    }

    /// Impeller's choices, in its order, and `unknown` where the device has
    /// none of them: the Dart side indexes `PixelFormat.values` with the
    /// answer, so it is always an index there.
    #[test]
    fn the_default_formats_are_impellers_where_the_device_has_them() {
        let all = device(&[4, 11, 12, 13], &[4]);
        assert_eq!(all.default_color_format(), 4);
        assert_eq!(all.default_depth_stencil_format(), 12);
        assert_eq!(all.default_stencil_format(), 11);

        // No stencil alone, and no 24-bit depth with it, as on AMD's.
        let no_d24 = device(&[4, 13], &[4]);
        assert_eq!(no_d24.default_depth_stencil_format(), 13);
        assert_eq!(no_d24.default_stencil_format(), 13);

        let none = device(&[], &[]);
        assert_eq!(none.default_color_format(), 0);
        assert_eq!(none.default_depth_stencil_format(), 0);
        assert_eq!(none.default_stencil_format(), 0);
    }

    /// A format is supported for the uses the device has for it, and never
    /// for a shader to write; a compressed one only to be sampled; and an
    /// index that is no format, 0 among them, never.
    #[test]
    fn a_format_is_supported_for_what_the_device_does_with_it() {
        let d = device(&[4, 13], &[4, 5, 22]);
        assert!(d.supports_texture_format(4, true, true, false));
        assert!(d.supports_texture_format(5, false, true, false));
        assert!(
            !d.supports_texture_format(5, true, true, false),
            "no target"
        );
        assert!(d.supports_texture_format(13, true, false, false));
        assert!(
            !d.supports_texture_format(13, true, true, false),
            "no sample"
        );
        assert!(!d.supports_texture_format(4, true, true, true), "write");
        assert!(d.supports_texture_format(22, false, true, false));
        assert!(!d.supports_texture_format(22, false, false, false));
        assert!(!d.supports_texture_format(22, true, true, false));
        assert!(!d.supports_texture_format(14, false, true, false));
        assert!(!d.supports_texture_format(0, false, true, false));
        assert!(!d.supports_texture_format(PIXEL_FORMATS, false, true, false));
    }
}
