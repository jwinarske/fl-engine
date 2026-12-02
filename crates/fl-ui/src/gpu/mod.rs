//! `package:flutter_gpu`'s natives: the `InternalFlutterGpu_*` functions its
//! Dart classes call.
//!
//! Flutter GPU is called on the UI thread and the device belongs to the
//! raster thread, so nothing here touches a device. What an application asks
//! of the context before it draws is answered from a [`GpuDevice`], a
//! description of the device the raster thread took when it made it
//! ([`set_device`]).
//!
//! What an application makes and writes becomes a [`Command`], sent in the
//! order the natives are called to whoever [`set_sink`] names: the raster
//! thread, which carries each out on the device. A buffer is an id here and
//! memory there. Everything a command says is checked before it is sent, on
//! this thread, where a refusal is the native's answer; what the device
//! itself refuses afterwards comes back by [`failed`], and is the answer
//! the next time that resource is used.
//!
//! The natives are those of Flutter 3.50.1. The library is not `dart:ui`, and
//! a library of a compiled program cannot be given a resolver: the VM looks
//! the library up by name to find one, and a precompiled program has no such
//! table. So the VM finds each symbol in the process, as it does in the
//! engine, which exports them from its library: the functions are
//! `#[no_mangle]`, and the executable exports `InternalFlutterGpu_*`.
//! [`NATIVES`] lists them with their parameter counts, to be checked against
//! what the Dart side declares.

use std::collections::HashSet;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::ThreadId;

use fl_dart_ffi::Symbol;

mod buffer;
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
    fl_dart_ffi::symbol!(
        "InternalFlutterGpu_DeviceBuffer_Initialize",
        4,
        buffer::InternalFlutterGpu_DeviceBuffer_Initialize
    ),
    fl_dart_ffi::symbol!(
        "InternalFlutterGpu_DeviceBuffer_InitializeWithHostData",
        3,
        buffer::InternalFlutterGpu_DeviceBuffer_InitializeWithHostData
    ),
    fl_dart_ffi::symbol!(
        "InternalFlutterGpu_DeviceBuffer_Overwrite",
        3,
        buffer::InternalFlutterGpu_DeviceBuffer_Overwrite
    ),
    fl_dart_ffi::symbol!(
        "InternalFlutterGpu_DeviceBuffer_Flush",
        3,
        buffer::InternalFlutterGpu_DeviceBuffer_Flush
    ),
];

/// The device, and the thread it was named on: the UI thread's.
static DEVICE: Mutex<Option<(Arc<GpuDevice>, ThreadId)>> = Mutex::new(None);

/// Says what device Flutter GPU has, or with `None` that it has none: the
/// raster thread's, described when it was made. Until this is called with a
/// device, `gpu.gpuContext` throws.
///
/// Called on the UI thread, which is remembered: a context is made there
/// and nowhere else.
pub fn set_device(device: Option<GpuDevice>) {
    *DEVICE.lock().unwrap_or_else(|e| e.into_inner()) =
        device.map(|d| (Arc::new(d), std::thread::current().id()));
}

/// Why this thread has no context, if it has none.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum NoDevice {
    /// The run draws nothing.
    None,
    /// An isolate other than the root one asked.
    OffTheUiThread,
}

/// The device, for the UI thread.
///
/// These natives are found in the process by name, so an isolate `compute`
/// spawns finds them too, where it finds none of `dart:ui`'s. Its calls
/// would reach the raster thread out of order with the UI thread's, so it
/// gets no context, and with no context it can make nothing: every other
/// native takes one, or something made with one.
pub(crate) fn device() -> Result<Arc<GpuDevice>, NoDevice> {
    match &*DEVICE.lock().unwrap_or_else(|e| e.into_inner()) {
        None => Err(NoDevice::None),
        Some((_, ui)) if *ui != std::thread::current().id() => Err(NoDevice::OffTheUiThread),
        Some((device, _)) => Ok(Arc::clone(device)),
    }
}

/// One thing for the device to do, in the order they are sent.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Command {
    /// Make a buffer of `size` bytes, holding `bytes` if there are any:
    /// they are no longer than `size`.
    CreateBuffer {
        id: u64,
        size: u64,
        /// Mapped for the host to write, where a device-private one is
        /// written by a copy.
        host_visible: bool,
        bytes: Option<Vec<u8>>,
    },
    /// Write `bytes` at `offset`, which with their length is inside the
    /// buffer.
    WriteBuffer {
        id: u64,
        offset: u64,
        bytes: Vec<u8>,
    },
    /// The buffer's object is gone. Whatever still draws from it keeps its
    /// memory until it has.
    DestroyBuffer { id: u64 },
}

/// Takes each command; false if there is no longer anyone to carry it out.
pub type Sink = Box<dyn Fn(Command) -> bool + Send + Sync>;

static SINK: Mutex<Option<Sink>> = Mutex::new(None);

/// Names who carries the commands out, or with `None` that no one does:
/// whatever is made then fails to be made.
pub fn set_sink(sink: Option<Sink>) {
    *SINK.lock().unwrap_or_else(|e| e.into_inner()) = sink;
}

/// Sends `command`. False if there is no sink, or it has no one behind it.
pub(crate) fn send(command: Command) -> bool {
    match &*SINK.lock().unwrap_or_else(|e| e.into_inner()) {
        Some(sink) => sink(command),
        None => false,
    }
}

static NEXT_ID: AtomicU64 = AtomicU64::new(1);

/// An id no resource has had.
pub(crate) fn new_id() -> u64 {
    NEXT_ID.fetch_add(1, Ordering::Relaxed)
}

static FAILED: Mutex<Option<HashSet<u64>>> = Mutex::new(None);

/// Says the device could not make, or could not write, the resource `id`:
/// from the thread that carries the commands out. Using it again is refused.
pub fn failed(id: u64) {
    FAILED
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get_or_insert_with(HashSet::new)
        .insert(id);
}

/// Whether [`failed`] was said of `id`.
pub(crate) fn has_failed(id: u64) -> bool {
    FAILED
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .as_ref()
        .is_some_and(|f| f.contains(&id))
}

/// A resource is gone, and what was said of it with it.
pub(crate) fn forget(id: u64) {
    if let Some(f) = FAILED.lock().unwrap_or_else(|e| e.into_inner()).as_mut() {
        f.remove(&id);
    }
}

/// The bytes the application's buffers hold now, live objects' alone.
static HELD: AtomicU64 = AtomicU64::new(0);

/// Takes `bytes` of the budget if they fit under `limit`.
pub(crate) fn hold(bytes: u64, limit: u64) -> bool {
    HELD.fetch_update(Ordering::Relaxed, Ordering::Relaxed, |held| {
        held.checked_add(bytes).filter(|total| *total <= limit)
    })
    .is_ok()
}

/// Gives `bytes` back.
pub(crate) fn release(bytes: u64) {
    let _ = HELD.fetch_update(Ordering::Relaxed, Ordering::Relaxed, |held| {
        Some(held.saturating_sub(bytes))
    });
}

/// The bytes the application's buffers hold, for a run to report: back to
/// what it was once the objects are collected.
pub fn held_bytes() -> u64 {
    HELD.load(Ordering::Relaxed)
}
