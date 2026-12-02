//! `BindingSet`: uniforms and textures gathered once and bound to a pass
//! together.

// The natives are named as the engine exports them.
#![allow(non_snake_case)]

use std::ffi::{c_int, c_void};
use std::sync::{Arc, Mutex};

use fl_dart_ffi::{guard, peer, sys};

use super::pass::Bindings;

/// The most a set holds of uniforms, and of textures. The Dart side fills
/// one from two maps, an entry a slot; a shader has a handful of slots.
const MAX_ENTRIES: usize = 256;

/// The set's peer: its contents, which a pass it is bound to has too, and
/// reads when it draws.
struct Set(Arc<Mutex<Bindings>>);

/// The contents of the set whose peer `raw` is.
///
/// # Safety
/// `raw` is the VM's pointer for a `BindingSet`.
pub(super) unsafe fn of(raw: *mut c_void) -> Option<Arc<Mutex<Bindings>>> {
    // SAFETY: per this function's contract.
    unsafe { peer::with::<Set, _>(raw, |set| Arc::clone(&set.0)) }
}

/// # Safety
/// As [`of`].
unsafe fn with<R>(raw: *mut c_void, f: impl FnOnce(&mut Bindings) -> R) -> Option<R> {
    // SAFETY: per this function's contract.
    let bindings = unsafe { of(raw) }?;
    let mut bindings = bindings.lock().unwrap_or_else(|e| e.into_inner());
    Some(f(&mut bindings))
}

/// `Void Function(Handle)`.
#[no_mangle]
pub extern "C" fn InternalFlutterGpu_BindingSet_Initialize(wrapper: sys::Dart_Handle) {
    guard((), || {
        // Without a device on this thread nothing is made, and the other
        // natives find no set.
        if super::device().is_err() {
            return;
        }
        let set = Set(Arc::new(Mutex::new(Bindings::default())));
        // SAFETY: a Handle-parameter native: isolate current, scope open.
        if let Err(e) = unsafe { peer::attach(wrapper, set, 0) } {
            eprintln!("fl-ui: BindingSet: {e}");
        }
    });
}

/// `Bool Function(Pointer<Void>, Pointer<Void>, Int, Pointer<Void>, Int,
/// Int)`.
#[no_mangle]
pub extern "C" fn InternalFlutterGpu_BindingSet_AddUniform(
    set: *mut c_void,
    shader: *mut c_void,
    uniform_struct_index: c_int,
    buffer: *mut c_void,
    offset_in_bytes: c_int,
    length_in_bytes: c_int,
) -> bool {
    guard(false, || {
        let Ok(device) = super::device() else {
            return false;
        };
        // SAFETY: the VM's pointers for the receiver, shader and buffer.
        unsafe {
            let Some(bound) = super::pass::uniform(
                &device,
                shader,
                uniform_struct_index,
                buffer,
                offset_in_bytes,
                length_in_bytes,
            ) else {
                return false;
            };
            with(set, |bindings| {
                let room = bindings.uniforms.len() < MAX_ENTRIES;
                if room {
                    bindings.uniforms.push(bound);
                }
                room
            })
            .unwrap_or(false)
        }
    })
}

/// `Bool Function(Pointer<Void>, Pointer<Void>, Pointer<Void>, Int,
/// Pointer<Void>, Int, Int, Int, Int, Int, Int)`.
#[no_mangle]
#[allow(clippy::too_many_arguments)]
pub extern "C" fn InternalFlutterGpu_BindingSet_AddTexture(
    set: *mut c_void,
    _context: *mut c_void,
    shader: *mut c_void,
    uniform_texture_index: c_int,
    texture: *mut c_void,
    min_filter: c_int,
    mag_filter: c_int,
    mip_filter: c_int,
    width_address_mode: c_int,
    height_address_mode: c_int,
    max_anisotropy: c_int,
) -> bool {
    guard(false, || {
        let Ok(device) = super::device() else {
            return false;
        };
        // SAFETY: the VM's pointers for the receiver, shader and texture.
        unsafe {
            let Some(bound) = super::pass::texture(
                &device,
                shader,
                uniform_texture_index,
                texture,
                min_filter,
                mag_filter,
                mip_filter,
                width_address_mode,
                height_address_mode,
                max_anisotropy,
            ) else {
                return false;
            };
            with(set, |bindings| {
                let room = bindings.textures.len() < MAX_ENTRIES;
                if room {
                    bindings.textures.push(bound);
                }
                room
            })
            .unwrap_or(false)
        }
    })
}

/// `Void Function(Pointer<Void>)`.
#[no_mangle]
pub extern "C" fn InternalFlutterGpu_BindingSet_Clear(set: *mut c_void) {
    guard((), || {
        // SAFETY: the VM's pointer for the receiver.
        unsafe {
            with(set, |bindings| {
                bindings.uniforms.clear();
                bindings.textures.clear();
            });
        }
    });
}
