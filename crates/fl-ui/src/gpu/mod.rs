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

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::ThreadId;
use std::time::{Duration, Instant};

use fl_dart_ffi::Symbol;

mod buffer;
pub mod bundle;
mod context;
mod format;
mod shader;
mod texture;

pub use context::{FormatUses, GpuDevice, COMPRESSION_FAMILIES, PIXEL_FORMATS};
pub use texture::{Kind as TextureKind, Storage as TextureStorage, TextureSpec};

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
    fl_dart_ffi::symbol!(
        "InternalFlutterGpu_Texture_Initialize",
        13,
        texture::InternalFlutterGpu_Texture_Initialize
    ),
    fl_dart_ffi::symbol!(
        "InternalFlutterGpu_Texture_Overwrite",
        5,
        texture::InternalFlutterGpu_Texture_Overwrite
    ),
    fl_dart_ffi::symbol!(
        "InternalFlutterGpu_ShaderLibrary_InitializeWithAsset",
        2,
        shader::InternalFlutterGpu_ShaderLibrary_InitializeWithAsset
    ),
    fl_dart_ffi::symbol!(
        "InternalFlutterGpu_ShaderLibrary_InitializeWithBytes",
        2,
        shader::InternalFlutterGpu_ShaderLibrary_InitializeWithBytes
    ),
    fl_dart_ffi::symbol!(
        "InternalFlutterGpu_ShaderLibrary_ReinitializeWithAsset",
        2,
        shader::InternalFlutterGpu_ShaderLibrary_ReinitializeWithAsset
    ),
    fl_dart_ffi::symbol!(
        "InternalFlutterGpu_ShaderLibrary_ReinitializeWithBytes",
        2,
        shader::InternalFlutterGpu_ShaderLibrary_ReinitializeWithBytes
    ),
    fl_dart_ffi::symbol!(
        "InternalFlutterGpu_ShaderLibrary_GetShader",
        3,
        shader::InternalFlutterGpu_ShaderLibrary_GetShader
    ),
    fl_dart_ffi::symbol!(
        "InternalFlutterGpu_Shader_GetUniformStructSize",
        2,
        shader::InternalFlutterGpu_Shader_GetUniformStructSize
    ),
    fl_dart_ffi::symbol!(
        "InternalFlutterGpu_Shader_GetUniformMemberOffset",
        3,
        shader::InternalFlutterGpu_Shader_GetUniformMemberOffset
    ),
    fl_dart_ffi::symbol!(
        "InternalFlutterGpu_Shader_GetUniformStructIndex",
        2,
        shader::InternalFlutterGpu_Shader_GetUniformStructIndex
    ),
    fl_dart_ffi::symbol!(
        "InternalFlutterGpu_Shader_GetUniformTextureIndex",
        2,
        shader::InternalFlutterGpu_Shader_GetUniformTextureIndex
    ),
    fl_dart_ffi::symbol!(
        "InternalFlutterGpu_Shader_DebugIsDirty",
        1,
        shader::InternalFlutterGpu_Shader_DebugIsDirty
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
    /// Make a texture as `spec` describes it.
    CreateTexture { id: u64, spec: TextureSpec },
    /// Write one level of one slice, which the texture has, with `bytes`,
    /// which are exactly that level's.
    WriteTexture {
        id: u64,
        level: u32,
        slice: u32,
        bytes: Vec<u8>,
    },
    /// The texture's object is gone.
    DestroyTexture { id: u64 },
}

impl Command {
    /// Whether this lets go of something, which is done whatever state the
    /// device is in.
    pub fn destroys(&self) -> bool {
        matches!(
            self,
            Self::DestroyBuffer { .. } | Self::DestroyTexture { .. }
        )
    }

    /// The resource it is about.
    pub fn id(&self) -> u64 {
        match self {
            Self::CreateBuffer { id, .. }
            | Self::WriteBuffer { id, .. }
            | Self::DestroyBuffer { id }
            | Self::CreateTexture { id, .. }
            | Self::WriteTexture { id, .. }
            | Self::DestroyTexture { id } => *id,
        }
    }

    /// The bytes it carries, which wait with it: for [`carried_out`], once
    /// it no longer does.
    pub fn bytes(&self) -> u64 {
        let bytes = match self {
            Self::CreateBuffer { bytes, .. } => bytes.as_deref(),
            Self::WriteBuffer { bytes, .. } | Self::WriteTexture { bytes, .. } => Some(&bytes[..]),
            Self::DestroyBuffer { .. }
            | Self::CreateTexture { .. }
            | Self::DestroyTexture { .. } => None,
        };
        bytes.map_or(0, |b| b.len() as u64)
    }
}

/// Takes each command; false if there is no longer anyone to carry it out.
pub type Sink = Box<dyn Fn(Command) -> bool + Send + Sync>;

static SINK: Mutex<Option<Sink>> = Mutex::new(None);

/// Names who carries the commands out, or with `None` that no one does:
/// whatever is made then fails to be made.
///
/// What was sent before is still counted as waiting until whoever took it
/// says it is carried out ([`carried_out`]): one raster thread outlives the
/// app it was named for, and takes what that app sent after this.
pub fn set_sink(sink: Option<Sink>) {
    *SINK.lock().unwrap_or_else(|e| e.into_inner()) = sink;
}

/// The most bytes that wait to be carried out at once. A command's bytes
/// are a copy the application no longer holds, so nothing else counts them;
/// a frame's worth of uniforms and vertices is a megabyte or two.
const QUEUE_LIMIT: u64 = 64 << 20;

/// How long a native waits for the bytes ahead of its own to be carried
/// out before it is refused. The thread that carries them out waits for a
/// display's flip at most, sixteen milliseconds; past this it is not coming
/// back.
const QUEUE_WAIT: Duration = Duration::from_secs(2);

/// The bytes sent and not yet carried out.
struct Queued {
    bytes: Mutex<u64>,
    less: Condvar,
}

impl Queued {
    const fn new() -> Self {
        Self {
            bytes: Mutex::new(0),
            less: Condvar::new(),
        }
    }

    /// Counts `n` more, waiting up to `wait` for there to be room under
    /// `limit`. Something larger than the limit goes when nothing is ahead
    /// of it. False if there was no room in time, and nothing is counted.
    fn take(&self, n: u64, limit: u64, wait: Duration) -> bool {
        if n == 0 {
            return true;
        }
        let deadline = Instant::now() + wait;
        let mut bytes = self.bytes.lock().unwrap_or_else(|e| e.into_inner());
        while *bytes != 0 && bytes.saturating_add(n) > limit {
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return false;
            }
            bytes = self
                .less
                .wait_timeout(bytes, left)
                .unwrap_or_else(|e| e.into_inner())
                .0;
        }
        *bytes = bytes.saturating_add(n);
        true
    }

    fn give(&self, n: u64) {
        if n == 0 {
            return;
        }
        let mut bytes = self.bytes.lock().unwrap_or_else(|e| e.into_inner());
        *bytes = bytes.saturating_sub(n);
        self.less.notify_all();
    }

    fn now(&self) -> u64 {
        *self.bytes.lock().unwrap_or_else(|e| e.into_inner())
    }
}

static QUEUED: Queued = Queued::new();

/// Says a command of `bytes` ([`Command::bytes`]) is no longer waiting:
/// carried out, or passed over. From the thread that carries them out, for
/// every command it takes.
pub fn carried_out(bytes: u64) {
    QUEUED.give(bytes);
}

/// The bytes sent and not yet carried out, for a run to report.
pub fn queued_bytes() -> u64 {
    QUEUED.now()
}

/// Sends `command`. False if there is no sink, or it has no one behind it,
/// or the bytes ahead of this command's were not carried out in time: an
/// application that writes faster than the device takes is held to its
/// pace, and one whose device has stopped is told so.
pub(crate) fn send(command: Command) -> bool {
    let bytes = command.bytes();
    // Before the sink is looked at: a command with no bytes, a destroy
    // among them, from whatever thread, is not kept waiting behind this.
    if !QUEUED.take(bytes, QUEUE_LIMIT, QUEUE_WAIT) {
        eprintln!(
            "fl-ui: Flutter GPU: {bytes} bytes were not sent; {} sent before them are still \
             waiting for the device",
            QUEUED.now()
        );
        return false;
    }
    let sent = match &*SINK.lock().unwrap_or_else(|e| e.into_inner()) {
        Some(sink) => sink(command),
        None => false,
    };
    if !sent {
        QUEUED.give(bytes);
    }
    sent
}

static NEXT_ID: AtomicU64 = AtomicU64::new(1);

/// An id no resource has had, for one that is now someone's until
/// [`forget`] says it is not.
pub(crate) fn new_id() -> u64 {
    let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
    live(|l| {
        l.insert(id, false);
    });
    id
}

/// The resources that are still someone's, and of each whether the device
/// refused it.
static LIVE: Mutex<Option<HashMap<u64, bool>>> = Mutex::new(None);

fn live<R>(f: impl FnOnce(&mut HashMap<u64, bool>) -> R) -> R {
    f(LIVE
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get_or_insert_with(HashMap::new))
}

/// Says the device could not make, or could not write, the resource `id`:
/// from the thread that carries the commands out. Using it again is refused.
///
/// Of a resource already gone, nothing is kept: what the device refuses of
/// one whose object was collected first has no one left to tell.
pub fn failed(id: u64) {
    live(|l| {
        if let Some(failed) = l.get_mut(&id) {
            *failed = true;
        }
    });
}

/// Whether [`failed`] was said of `id`.
pub(crate) fn has_failed(id: u64) -> bool {
    live(|l| l.get(&id).copied().unwrap_or(false))
}

/// A resource is gone, and what was said of it with it.
pub(crate) fn forget(id: u64) {
    live(|l| {
        l.remove(&id);
    });
}

/// How many resources are someone's, for a run to report: none, once the
/// application's objects are collected.
pub fn live_resources() -> usize {
    live(|l| l.len())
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

/// The bytes the application's textures hold now, counted as the buffers'
/// are and against a limit of their own.
static HELD_BY_TEXTURES: AtomicU64 = AtomicU64::new(0);

/// Takes `bytes` of the textures' budget if they fit under `limit`.
pub(crate) fn hold_texture(bytes: u64, limit: u64) -> bool {
    HELD_BY_TEXTURES
        .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |held| {
            held.checked_add(bytes).filter(|total| *total <= limit)
        })
        .is_ok()
}

/// Gives `bytes` back.
pub(crate) fn release_texture(bytes: u64) {
    let _ = HELD_BY_TEXTURES.fetch_update(Ordering::Relaxed, Ordering::Relaxed, |held| {
        Some(held.saturating_sub(bytes))
    });
}

/// The bytes the application's textures hold, for a run to report.
pub fn held_texture_bytes() -> u64 {
    HELD_BY_TEXTURES.load(Ordering::Relaxed)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Bytes are counted as they are sent and given back as they are
    /// carried out; what does not fit waits for room and is refused when
    /// none comes; and something larger than the limit goes alone.
    #[test]
    fn what_is_sent_waits_for_room() {
        let q = Queued::new();
        let soon = Duration::from_millis(20);
        assert!(q.take(60, 100, soon));
        assert!(q.take(40, 100, soon));
        let started = Instant::now();
        assert!(!q.take(1, 100, soon), "no room, and none came");
        assert!(started.elapsed() >= soon);
        assert_eq!(q.now(), 100, "what was refused was not counted");
        // Nothing waits for no bytes, however full it is.
        assert!(q.take(0, 100, Duration::ZERO));
        q.give(60);
        assert!(q.take(60, 100, soon));
        q.give(100);
        // Larger than the limit: when nothing is ahead of it, and not before.
        assert!(q.take(500, 100, soon));
        assert!(!q.take(500, 100, soon));
        q.give(500);
        assert_eq!(q.now(), 0);
    }

    /// A native that finds no room is let through as soon as there is some.
    #[test]
    fn room_is_taken_as_soon_as_it_is_given() {
        let q = Arc::new(Queued::new());
        assert!(q.take(100, 100, Duration::ZERO));
        let giver = Arc::clone(&q);
        let t = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(30));
            giver.give(100);
        });
        let started = Instant::now();
        assert!(q.take(50, 100, Duration::from_secs(10)));
        assert!(started.elapsed() < Duration::from_secs(5));
        t.join().unwrap();
        assert_eq!(q.now(), 50);
    }

    /// What the device refuses is kept for a resource that is still
    /// someone's, and for no other: one whose object went first has no one
    /// to tell, and nothing of it stays.
    #[test]
    fn a_refusal_is_kept_while_the_resource_is_someone_s() {
        let id = new_id();
        assert!(!has_failed(id));
        failed(id);
        assert!(has_failed(id));
        forget(id);
        assert!(!has_failed(id));
        failed(id);
        failed(u64::MAX);
        assert!(!has_failed(id), "nothing kept of one that is gone");
        assert!(!has_failed(u64::MAX));
    }

    #[test]
    fn a_command_says_what_it_is_about_and_what_it_carries() {
        let write = Command::WriteBuffer {
            id: 3,
            offset: 0,
            bytes: vec![0; 24],
        };
        assert_eq!(
            (write.id(), write.bytes(), write.destroys()),
            (3, 24, false)
        );
        let made = Command::CreateBuffer {
            id: 4,
            size: 64,
            host_visible: true,
            bytes: None,
        };
        assert_eq!((made.id(), made.bytes()), (4, 0));
        let gone = Command::DestroyTexture { id: 5 };
        assert_eq!((gone.id(), gone.bytes(), gone.destroys()), (5, 0, true));
    }
}
