//! `package:flutter_gpu`'s natives: the `InternalFlutterGpu_*` functions its
//! Dart classes call, resolved through [`resolve`].
//!
//! Flutter GPU is called on the UI thread and the device belongs to the
//! raster thread, so nothing here touches a device. What an application asks
//! of the context before it draws is answered from a [`GpuDevice`], a
//! description of the device the raster thread took when it made it
//! ([`set_device`]).
//!
//! The natives are those of Flutter 3.50.1. The library is not `dart:ui`, and
//! a library of a compiled program cannot be given a resolver: the VM looks
//! the library up by name to find one, and a precompiled program has no such
//! table. So the VM finds each symbol in the process, as it does in the
//! engine, which exports them from its library: the functions are
//! `#[no_mangle]`, and the executable exports `InternalFlutterGpu_*`.
//! [`NATIVES`] lists them with their parameter counts, to be checked against
//! what the Dart side declares.

use std::sync::{Arc, Mutex};

use fl_dart_ffi::Symbol;

mod context;

pub use context::{FormatUses, GpuDevice, COMPRESSION_FAMILIES, PIXEL_FORMATS};

/// Every `package:flutter_gpu` native this crate implements.
pub static NATIVES: &[Symbol] = &[
    fl_dart_ffi::symbol!(
        "InternalFlutterGpu_Context_InitializeDefault",
        1,
        context::InternalFlutterGpu_Context_InitializeDefault
    ),
    fl_dart_ffi::symbol!(
        "InternalFlutterGpu_Context_GetDefaultColorFormat",
        1,
        context::InternalFlutterGpu_Context_GetDefaultColorFormat
    ),
    fl_dart_ffi::symbol!(
        "InternalFlutterGpu_Context_GetDefaultStencilFormat",
        1,
        context::InternalFlutterGpu_Context_GetDefaultStencilFormat
    ),
    fl_dart_ffi::symbol!(
        "InternalFlutterGpu_Context_GetDefaultDepthStencilFormat",
        1,
        context::InternalFlutterGpu_Context_GetDefaultDepthStencilFormat
    ),
    fl_dart_ffi::symbol!(
        "InternalFlutterGpu_Context_GetMinimumUniformByteAlignment",
        1,
        context::InternalFlutterGpu_Context_GetMinimumUniformByteAlignment
    ),
    fl_dart_ffi::symbol!(
        "InternalFlutterGpu_Context_GetSupportsOffscreenMSAA",
        1,
        context::InternalFlutterGpu_Context_GetSupportsOffscreenMSAA
    ),
    fl_dart_ffi::symbol!(
        "InternalFlutterGpu_Context_GetSupportsFramebufferRenderMipmap",
        1,
        context::InternalFlutterGpu_Context_GetSupportsFramebufferRenderMipmap
    ),
    fl_dart_ffi::symbol!(
        "InternalFlutterGpu_Context_GetSupportsManuallyMippedTextures",
        1,
        context::InternalFlutterGpu_Context_GetSupportsManuallyMippedTextures
    ),
    fl_dart_ffi::symbol!(
        "InternalFlutterGpu_Context_GetSupportsTextureArrays",
        1,
        context::InternalFlutterGpu_Context_GetSupportsTextureArrays
    ),
    fl_dart_ffi::symbol!(
        "InternalFlutterGpu_Context_GetMaxSamplerAnisotropy",
        1,
        context::InternalFlutterGpu_Context_GetMaxSamplerAnisotropy
    ),
    fl_dart_ffi::symbol!(
        "InternalFlutterGpu_Context_SupportsTextureCompression",
        2,
        context::InternalFlutterGpu_Context_SupportsTextureCompression
    ),
    fl_dart_ffi::symbol!(
        "InternalFlutterGpu_Context_SupportsTextureFormat",
        5,
        context::InternalFlutterGpu_Context_SupportsTextureFormat
    ),
];

static DEVICE: Mutex<Option<Arc<GpuDevice>>> = Mutex::new(None);

/// Says what device Flutter GPU has, or with `None` that it has none: the
/// raster thread's, described when it was made. Until this is called with a
/// device, `gpu.gpuContext` throws.
pub fn set_device(device: Option<GpuDevice>) {
    *DEVICE.lock().unwrap_or_else(|e| e.into_inner()) = device.map(Arc::new);
}

pub(crate) fn device() -> Option<Arc<GpuDevice>> {
    DEVICE.lock().unwrap_or_else(|e| e.into_inner()).clone()
}
