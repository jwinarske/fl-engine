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
//! The natives are those of Flutter 3.50.2. The library is not `dart:ui`, and
//! a library of a compiled program cannot be given a resolver: the VM looks
//! the library up by name to find one, and a precompiled program has no such
//! table. So the VM finds each symbol in the process, as it does in the
//! engine, which exports them from its library: the functions are
//! `#[no_mangle]`, and the executable exports `InternalFlutterGpu_*`.
//! [`NATIVES`] lists them with their parameter counts, to be checked against
//! what the Dart side declares.

use std::cell::RefCell;
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::ThreadId;
use std::time::{Duration, Instant};

use fl_dart_ffi::Symbol;

mod binding_set;
mod buffer;
pub mod bundle;
mod command_buffer;
mod context;
mod copy;
mod format;
mod indices;
mod pass;
mod pipeline;
pub mod recipe;
mod shader;
mod surface;
mod texture;

pub use command_buffer::submitted;
pub(crate) use command_buffer::{awaited as awaited_submissions, end_generation};
pub use context::{
    default_depth_stencil, FormatUses, GpuDevice, Masks, StencilMasks, COMPRESSION_FAMILIES,
    PIXEL_FORMATS,
};
pub use copy::{GpuCopy, Region};
pub use pass::unsubmitted_draws;
pub use pass::{
    counts, Blend, ColorTarget, DepthTarget, Draw, DrawState, IndexBinding, Pass, Sampler, Scissor,
    StencilFace, Step, TextureBinding, UniformBinding, VertexBinding, Viewport,
};
pub use pipeline::{Attribute, Binding, PipelineSpec, Scalar};
pub use surface::Presented;
pub use texture::{Kind as TextureKind, Storage as TextureStorage, TextureRef, TextureSpec};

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
        "InternalFlutterGpu_Texture_AsImage",
        1,
        texture::InternalFlutterGpu_Texture_AsImage
    ),
    fl_dart_ffi::symbol!(
        "InternalFlutterGpu_Texture_ImageTextureInfo",
        2,
        texture::InternalFlutterGpu_Texture_ImageTextureInfo
    ),
    fl_dart_ffi::symbol!(
        "InternalFlutterGpu_Texture_InitializeFromImage",
        3,
        texture::InternalFlutterGpu_Texture_InitializeFromImage
    ),
    fl_dart_ffi::symbol!(
        "InternalFlutterGpu_Surface_Initialize",
        5,
        surface::InternalFlutterGpu_Surface_Initialize
    ),
    fl_dart_ffi::symbol!(
        "InternalFlutterGpu_Surface_AcquireNextFrame",
        2,
        surface::InternalFlutterGpu_Surface_AcquireNextFrame
    ),
    fl_dart_ffi::symbol!(
        "InternalFlutterGpu_Surface_PresentFrame",
        3,
        surface::InternalFlutterGpu_Surface_PresentFrame
    ),
    fl_dart_ffi::symbol!(
        "InternalFlutterGpu_Surface_DiscardFrame",
        2,
        surface::InternalFlutterGpu_Surface_DiscardFrame
    ),
    fl_dart_ffi::symbol!(
        "InternalFlutterGpu_Surface_GetCurrentImage",
        1,
        surface::InternalFlutterGpu_Surface_GetCurrentImage
    ),
    fl_dart_ffi::symbol!(
        "InternalFlutterGpu_Surface_Resize",
        3,
        surface::InternalFlutterGpu_Surface_Resize
    ),
    fl_dart_ffi::symbol!(
        "InternalFlutterGpu_Surface_GetBackingTextureCount",
        1,
        surface::InternalFlutterGpu_Surface_GetBackingTextureCount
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
    fl_dart_ffi::symbol!(
        "InternalFlutterGpu_RenderPipeline_Initialize",
        7,
        pipeline::InternalFlutterGpu_RenderPipeline_Initialize
    ),
    fl_dart_ffi::symbol!(
        "InternalFlutterGpu_CommandBuffer_Initialize",
        2,
        command_buffer::InternalFlutterGpu_CommandBuffer_Initialize
    ),
    fl_dart_ffi::symbol!(
        "InternalFlutterGpu_CommandBuffer_CopyBufferToTexture",
        11,
        command_buffer::InternalFlutterGpu_CommandBuffer_CopyBufferToTexture
    ),
    fl_dart_ffi::symbol!(
        "InternalFlutterGpu_CommandBuffer_CopyTextureToBuffer",
        8,
        command_buffer::InternalFlutterGpu_CommandBuffer_CopyTextureToBuffer
    ),
    fl_dart_ffi::symbol!(
        "InternalFlutterGpu_CommandBuffer_CopyTextureToTexture",
        9,
        command_buffer::InternalFlutterGpu_CommandBuffer_CopyTextureToTexture
    ),
    fl_dart_ffi::symbol!(
        "InternalFlutterGpu_CommandBuffer_Submit",
        2,
        command_buffer::InternalFlutterGpu_CommandBuffer_Submit
    ),
    fl_dart_ffi::symbol!(
        "InternalFlutterGpu_BindingSet_Initialize",
        1,
        binding_set::InternalFlutterGpu_BindingSet_Initialize
    ),
    fl_dart_ffi::symbol!(
        "InternalFlutterGpu_BindingSet_AddUniform",
        6,
        binding_set::InternalFlutterGpu_BindingSet_AddUniform
    ),
    fl_dart_ffi::symbol!(
        "InternalFlutterGpu_BindingSet_AddTexture",
        11,
        binding_set::InternalFlutterGpu_BindingSet_AddTexture
    ),
    fl_dart_ffi::symbol!(
        "InternalFlutterGpu_BindingSet_Clear",
        1,
        binding_set::InternalFlutterGpu_BindingSet_Clear
    ),
    fl_dart_ffi::symbol!(
        "InternalFlutterGpu_RenderPass_Initialize",
        1,
        pass::InternalFlutterGpu_RenderPass_Initialize
    ),
    fl_dart_ffi::symbol!(
        "InternalFlutterGpu_RenderPass_SetColorAttachment",
        13,
        pass::InternalFlutterGpu_RenderPass_SetColorAttachment
    ),
    fl_dart_ffi::symbol!(
        "InternalFlutterGpu_RenderPass_SetDepthStencilAttachment",
        10,
        pass::InternalFlutterGpu_RenderPass_SetDepthStencilAttachment
    ),
    fl_dart_ffi::symbol!(
        "InternalFlutterGpu_RenderPass_Begin",
        2,
        pass::InternalFlutterGpu_RenderPass_Begin
    ),
    fl_dart_ffi::symbol!(
        "InternalFlutterGpu_RenderPass_BindPipeline",
        2,
        pass::InternalFlutterGpu_RenderPass_BindPipeline
    ),
    fl_dart_ffi::symbol!(
        "InternalFlutterGpu_RenderPass_BindVertexBufferDevice",
        5,
        pass::InternalFlutterGpu_RenderPass_BindVertexBufferDevice
    ),
    fl_dart_ffi::symbol!(
        "InternalFlutterGpu_RenderPass_BindIndexBufferDevice",
        5,
        pass::InternalFlutterGpu_RenderPass_BindIndexBufferDevice
    ),
    fl_dart_ffi::symbol!(
        "InternalFlutterGpu_RenderPass_BindUniformDeviceIndexed",
        6,
        pass::InternalFlutterGpu_RenderPass_BindUniformDeviceIndexed
    ),
    fl_dart_ffi::symbol!(
        "InternalFlutterGpu_RenderPass_BindTextureIndexed",
        10,
        pass::InternalFlutterGpu_RenderPass_BindTextureIndexed
    ),
    fl_dart_ffi::symbol!(
        "InternalFlutterGpu_RenderPass_BindSet",
        3,
        pass::InternalFlutterGpu_RenderPass_BindSet
    ),
    fl_dart_ffi::symbol!(
        "InternalFlutterGpu_RenderPass_ClearBindings",
        1,
        pass::InternalFlutterGpu_RenderPass_ClearBindings
    ),
    fl_dart_ffi::symbol!(
        "InternalFlutterGpu_RenderPass_SetColorBlendEnable",
        3,
        pass::InternalFlutterGpu_RenderPass_SetColorBlendEnable
    ),
    fl_dart_ffi::symbol!(
        "InternalFlutterGpu_RenderPass_SetColorBlendEquation",
        8,
        pass::InternalFlutterGpu_RenderPass_SetColorBlendEquation
    ),
    fl_dart_ffi::symbol!(
        "InternalFlutterGpu_RenderPass_SetDepthWriteEnable",
        2,
        pass::InternalFlutterGpu_RenderPass_SetDepthWriteEnable
    ),
    fl_dart_ffi::symbol!(
        "InternalFlutterGpu_RenderPass_SetDepthCompareOperation",
        2,
        pass::InternalFlutterGpu_RenderPass_SetDepthCompareOperation
    ),
    fl_dart_ffi::symbol!(
        "InternalFlutterGpu_RenderPass_SetStencilReference",
        2,
        pass::InternalFlutterGpu_RenderPass_SetStencilReference
    ),
    fl_dart_ffi::symbol!(
        "InternalFlutterGpu_RenderPass_SetStencilConfig",
        8,
        pass::InternalFlutterGpu_RenderPass_SetStencilConfig
    ),
    fl_dart_ffi::symbol!(
        "InternalFlutterGpu_RenderPass_SetScissor",
        5,
        pass::InternalFlutterGpu_RenderPass_SetScissor
    ),
    fl_dart_ffi::symbol!(
        "InternalFlutterGpu_RenderPass_SetViewport",
        7,
        pass::InternalFlutterGpu_RenderPass_SetViewport
    ),
    fl_dart_ffi::symbol!(
        "InternalFlutterGpu_RenderPass_SetCullMode",
        2,
        pass::InternalFlutterGpu_RenderPass_SetCullMode
    ),
    fl_dart_ffi::symbol!(
        "InternalFlutterGpu_RenderPass_SetPrimitiveType",
        2,
        pass::InternalFlutterGpu_RenderPass_SetPrimitiveType
    ),
    fl_dart_ffi::symbol!(
        "InternalFlutterGpu_RenderPass_SetWindingOrder",
        2,
        pass::InternalFlutterGpu_RenderPass_SetWindingOrder
    ),
    fl_dart_ffi::symbol!(
        "InternalFlutterGpu_RenderPass_SetPolygonMode",
        2,
        pass::InternalFlutterGpu_RenderPass_SetPolygonMode
    ),
    fl_dart_ffi::symbol!(
        "InternalFlutterGpu_RenderPass_Draw",
        3,
        pass::InternalFlutterGpu_RenderPass_Draw
    ),
    fl_dart_ffi::symbol!(
        "InternalFlutterGpu_RenderPass_DrawIndexed",
        3,
        pass::InternalFlutterGpu_RenderPass_DrawIndexed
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
    // Another device, or none: the one that was lost is no longer the one
    // spoken of.
    LOST.store(false, Ordering::Release);
    let mut named = DEVICE.lock().unwrap_or_else(|e| e.into_inner());
    *named = device.map(|d| (Arc::new(d), std::thread::current().id()));
    // While the lock is held, so whoever reads the count after it reads
    // this device or a later one.
    DEVICE_NAMED.fetch_add(1, Ordering::Release);
}

/// Changed each time [`set_device`] is called: what a thread's copy of
/// the device ([`device`]) is good for. Never 0, which is a thread that
/// has found nothing yet.
static DEVICE_NAMED: AtomicU64 = AtomicU64::new(1);

thread_local! {
    /// What [`device`] last found for this thread, and the
    /// [`DEVICE_NAMED`] it found it at; 0 for nothing found yet.
    static DEVICE_HERE: RefCell<(u64, Result<Arc<GpuDevice>, NoDevice>)> =
        const { RefCell::new((0, Err(NoDevice::None))) };
}

/// Whether the device was lost ([`lost`]).
static LOST: AtomicBool = AtomicBool::new(false);

/// Says the device is lost, as a GPU reset loses it: from the thread that
/// carries commands out, once. Nothing more is sent to it, so everything
/// Flutter GPU is asked to make, write or submit from here fails with a
/// Dart error, and every completion callback still waiting is told false
/// (#133). It stays so until another device is named ([`set_device`]).
pub fn lost() {
    LOST.store(true, Ordering::Release);
    command_buffer::answer_all(false);
}

/// Whether the device was lost, and nothing can be made or drawn.
pub fn is_lost() -> bool {
    LOST.load(Ordering::Acquire)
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
    // Asked for by nearly every native, several times a draw: the answer
    // is kept by the thread until another device is named, so the lock is
    // taken once a device and not once a call.
    let named = DEVICE_NAMED.load(Ordering::Acquire);
    DEVICE_HERE
        .try_with(|here| {
            let mut here = here.borrow_mut();
            if here.0 != named {
                // Named again between the count and this: kept under the
                // older count, and found again by the next call.
                *here = (named, device_named());
            }
            here.1.clone()
        })
        // A thread on its way out, with nothing left to keep it in.
        .unwrap_or_else(|_| device_named())
}

/// [`device`], asked of the device itself.
fn device_named() -> Result<Arc<GpuDevice>, NoDevice> {
    match &*DEVICE.lock().unwrap_or_else(|e| e.into_inner()) {
        None => Err(NoDevice::None),
        Some((_, ui)) if *ui != std::thread::current().id() => Err(NoDevice::OffTheUiThread),
        Some((device, _)) => Ok(Arc::clone(device)),
    }
}

/// One thing for the device to do, in the order they are sent.
#[derive(Debug, Clone, PartialEq)]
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
    /// Make a pipeline of two shaders and a vertex layout.
    CreatePipeline { id: u64, spec: Arc<PipelineSpec> },
    /// The pipeline's object is gone, and no pass that is still to be
    /// submitted draws with it.
    DestroyPipeline { id: u64 },
    /// Draw these passes and make these copies, in order, with what every
    /// buffer and texture they name holds now. All of them or none: one
    /// the device refuses leaves the others undone. `done` names a
    /// callback to tell ([`submitted`]). `presents` are the surface frames
    /// presented with it, which wait for as long as this does.
    ///
    /// `sent` names it to [`taken`], which is told whether the device took
    /// it: what it was to store is taken back if not (#147). Never 0,
    /// which names none.
    Submit {
        steps: Vec<Step>,
        sent: u64,
        done: Option<u64>,
        presents: Vec<Presented>,
    },
}

impl Command {
    /// Whether this lets go of something, which is done whatever state the
    /// device is in.
    pub fn destroys(&self) -> bool {
        matches!(
            self,
            Self::DestroyBuffer { .. } | Self::DestroyTexture { .. } | Self::DestroyPipeline { .. }
        )
    }

    /// Whether it changes what a texture `shown` is true of holds.
    pub fn writes_texture(&self, shown: impl Fn(u64) -> bool) -> bool {
        match self {
            Self::WriteTexture { id, .. } => shown(*id),
            Self::Submit { steps, .. } => steps.iter().any(|step| match step {
                Step::Pass(pass) => {
                    let drawn = |c: &ColorTarget| shown(c.texture) || c.resolve.is_some_and(&shown);
                    pass.colors.iter().any(drawn)
                        || pass.depth_stencil.is_some_and(|d| shown(d.texture))
                }
                Step::Copy(copy) => copy.writes().is_some_and(|(id, ..)| shown(id)),
            }),
            _ => false,
        }
    }

    /// The resource it is about, if it is about one.
    pub fn id(&self) -> Option<u64> {
        match self {
            Self::CreateBuffer { id, .. }
            | Self::WriteBuffer { id, .. }
            | Self::DestroyBuffer { id }
            | Self::CreateTexture { id, .. }
            | Self::WriteTexture { id, .. }
            | Self::DestroyTexture { id }
            | Self::CreatePipeline { id, .. }
            | Self::DestroyPipeline { id } => Some(*id),
            Self::Submit { .. } => None,
        }
    }

    /// Says the command was not carried out, to whoever its answer is for:
    /// of a resource, that using it is refused ([`failed`]), and of a
    /// submission, to its callback. From the thread that carries commands
    /// out, for one it passes over or the device refuses.
    pub fn refused(&self) {
        match self {
            Self::Submit { sent, done, .. } => {
                taken(*sent, false);
                finished();
                if let Some(token) = done {
                    submitted(*token, false);
                }
            }
            other => {
                if let Some(id) = other.id() {
                    failed(id);
                }
            }
        }
    }

    /// The bytes it carries, which wait with it: for [`carried_out`], once
    /// it no longer does.
    pub fn bytes(&self) -> u64 {
        // A command that makes something waits as itself, bytes or none:
        // commands are held while the device is behind (#133), and one
        // that counted as nothing could be sent without end. A destroy
        // counts as nothing, since it is never to be refused or kept
        // waiting; there is one for each thing made, and no more.
        let itself = std::mem::size_of::<Self>() as u64;
        let bytes = match self {
            Self::CreateBuffer { bytes, .. } => {
                return itself + bytes.as_ref().map_or(0, |b| b.len() as u64);
            }
            Self::CreateTexture { .. } | Self::CreatePipeline { .. } => return itself,
            Self::WriteBuffer { bytes, .. } | Self::WriteTexture { bytes, .. } => Some(&bytes[..]),
            Self::DestroyBuffer { .. }
            | Self::DestroyTexture { .. }
            | Self::DestroyPipeline { .. } => None,
            // Not bytes of the application's, but memory that waits all
            // the same, and the most of it there is: counted, so that an
            // application submitting faster than the device draws is held
            // to its pace as one writing faster is.
            Self::Submit { steps, .. } => {
                return itself + steps.iter().map(Step::size).sum::<usize>() as u64;
            }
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
///
/// A sink named is first given the destroys sent while there was none: an
/// object the application let go of after its app ended, its last holder
/// a scene the raster thread kept to draw again. One raster thread can
/// serve the apps that follow, and holds the object on the device until it
/// is told; ids are never given twice, so a thread that never made it
/// ignores it.
pub fn set_sink(sink: Option<Sink>) {
    let mut slot = SINK.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(sink) = &sink {
        let unheard = std::mem::take(&mut *UNHEARD.lock().unwrap_or_else(|e| e.into_inner()));
        for command in unheard {
            sink(command);
        }
    }
    *slot = sink;
}

/// Destroys sent while no sink was named, for the next one ([`set_sink`]).
static UNHEARD: Mutex<Vec<Command>> = Mutex::new(Vec::new());

/// The most bytes that wait to be carried out at once. A command's bytes
/// are a copy the application no longer holds, so nothing else counts them;
/// a frame's worth of uniforms and vertices is a megabyte or two.
const QUEUE_LIMIT: u64 = 64 << 20;

/// How long the device may finish nothing before it is taken to have
/// stopped: what waits for it, on whichever thread, gives up then, and not
/// while it is only slow. One pass of flutter_scene's Particles keeps a
/// Pi 5 for 19 s (#243).
pub const STOPPED_AFTER: Duration = Duration::from_secs(30);

/// How often a wait looks whether the run is to end.
const ENDING_LOOK: Duration = Duration::from_millis(100);

static ENDING: AtomicBool = AtomicBool::new(false);

/// Says the run is to end, or no longer is: nothing waits for a slow device
/// any more than for one that has stopped. From any thread, for an
/// interrupt, which the UI thread does not see while it waits.
pub fn end_soon(ending: bool) {
    ENDING.store(ending, Ordering::Relaxed);
}

/// Whether the run is to end ([`end_soon`]).
pub fn ending() -> bool {
    ENDING.load(Ordering::Relaxed)
}

/// The pipelines being built, or waiting to be.
static BUILDING: AtomicU64 = AtomicU64::new(0);

/// One pipeline being built on a thread of its own, or waiting to be, from
/// when it is asked for until nothing of it is left.
#[derive(Debug)]
pub struct Building(());

impl Building {
    pub fn begin() -> Self {
        BUILDING.fetch_add(1, Ordering::SeqCst);
        Self(())
    }
}

impl Drop for Building {
    fn drop(&mut self) {
        BUILDING.fetch_sub(1, Ordering::SeqCst);
    }
}

/// How many pipelines are being built or waiting to be. A driver takes
/// minutes over a large one (#243) and cannot be interrupted: what waits
/// behind it waits for a device that goes on, and a process that ends while
/// there is one must not run the driver's exit handlers under it.
pub fn building() -> u64 {
    BUILDING.load(Ordering::SeqCst)
}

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

    /// Counts `n` more, waiting for there to be room under `limit`: up to
    /// `wait` since any was last given, or a pipeline was last being built.
    /// Something larger than the limit
    /// goes when nothing is ahead of it. False if there was no room in
    /// time, or there is none and the run is to end; nothing is counted.
    fn take(&self, n: u64, limit: u64, wait: Duration) -> bool {
        self.take_within(n, || limit, wait)
    }

    /// [`Self::take`], the limit asked for again as it waits.
    fn take_within(&self, n: u64, limit: impl Fn() -> u64, wait: Duration) -> bool {
        if n == 0 {
            return true;
        }
        let mut since = Instant::now();
        let mut bytes = self.bytes.lock().unwrap_or_else(|e| e.into_inner());
        let mut seen = *bytes;
        while *bytes != 0 && bytes.saturating_add(n) > limit() {
            if *bytes < seen || building() > 0 {
                since = Instant::now();
            }
            seen = *bytes;
            let left = wait.saturating_sub(since.elapsed());
            if left.is_zero() || ending() {
                return false;
            }
            bytes = self
                .less
                .wait_timeout(bytes, left.min(ENDING_LOOK))
                .unwrap_or_else(|e| e.into_inner())
                .0;
        }
        *bytes = bytes.saturating_add(n);
        true
    }

    /// Counts `n` more whatever there is room for.
    fn count(&self, n: u64) {
        let mut bytes = self.bytes.lock().unwrap_or_else(|e| e.into_inner());
        *bytes = bytes.saturating_add(n);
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

/// The most submissions sent and not yet finished by the device. A frame
/// is a few; an application that submits faster than the device draws is
/// held here, on its own thread, and the raster thread is not (#133).
const SUBMISSION_LIMIT: u64 = 64;

/// The most while a pipeline is being built: most of them then wait for it,
/// and not on the device. flutter_scene fills an environment's light in a
/// few hundred small ones over as many frames, and an application held
/// here draws no frame of its 2D either, for as long as a build takes. What
/// they carry is counted with the rest ([`QUEUE_LIMIT`]).
const BUILDING_SUBMISSION_LIMIT: u64 = 1 << 10;

/// The submissions sent and not yet finished.
static UNFINISHED: Queued = Queued::new();

/// Counts one more submission about to be sent, waiting as long as a
/// write waits for the device to finish one where as many as may be are
/// unfinished. False if none was in time: the device has stopped. A run
/// that is to end does not wait, and it is not a failure here: what it
/// submits then is let go of with the run.
pub(crate) fn submits() -> bool {
    let limit = || {
        if building() > 0 {
            BUILDING_SUBMISSION_LIMIT
        } else {
            SUBMISSION_LIMIT
        }
    };
    if UNFINISHED.take_within(1, limit, STOPPED_AFTER) {
        return true;
    }
    if ending() {
        UNFINISHED.count(1);
        return true;
    }
    false
}

/// Says a submission is over: the device finished it, or it was not given
/// to the device. From the thread that carries commands out, once for each
/// `Submit` it takes; and from here for one that was not sent.
pub fn finished() {
    UNFINISHED.give(1);
}

/// Says whether the device took the submission `sent` names: it is the
/// device's to carry out, or it was refused, whole, and nothing in it is
/// carried out. From the thread that carries commands out, once for each
/// `Submit` it takes and before [`finished`]. What a refused submission was
/// to store is taken back: a texture holds it no longer, to what loads it,
/// samples it or copies from it afterwards (#147).
pub fn taken(sent: u64, taken: bool) {
    pass::taken(sent, taken);
}

/// The submissions sent and not yet finished, for a run to report.
pub fn unfinished_submissions() -> u64 {
    UNFINISHED.now()
}

/// Sends `command`. False if there is no sink, or it has no one behind it,
/// or the bytes ahead of this command's were not carried out in time: an
/// application that writes faster than the device takes is held to its
/// pace, and one whose device has stopped is told so.
pub(crate) fn send(command: Command) -> bool {
    send_or_say(command) == Sent::Yes
}

/// What became of a command given to [`send_or_say`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Sent {
    Yes,
    /// Not in time: what was sent before it still waits for the device,
    /// and whoever carries commands out is there.
    Behind,
    /// There is no one to carry it out.
    NoOne,
}

/// [`send`], saying why not.
pub(crate) fn send_or_say(command: Command) -> Sent {
    // A lost device takes nothing more, but what lets go of something: a
    // destroy is still carried out, as the device's end would carry it.
    if is_lost() && !command.destroys() {
        return Sent::NoOne;
    }
    let bytes = command.bytes();
    // Before the sink is looked at: a command with no bytes, a destroy
    // among them, from whatever thread, is not kept waiting behind this.
    if !QUEUED.take(bytes, QUEUE_LIMIT, STOPPED_AFTER) {
        eprintln!(
            "fl-ui: Flutter GPU: {bytes} bytes were not sent; {} sent before them are still \
             waiting for the device",
            QUEUED.now()
        );
        return Sent::Behind;
    }
    let sent = match &*SINK.lock().unwrap_or_else(|e| e.into_inner()) {
        Some(sink) => sink(command),
        None if command.destroys() => {
            UNHEARD
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .push(command);
            false
        }
        None => false,
    };
    if !sent {
        QUEUED.give(bytes);
        return Sent::NoOne;
    }
    Sent::Yes
}

static NEXT_ID: AtomicU64 = AtomicU64::new(1);

/// What a draw binds to a uniform block nothing is bound to: zeros the
/// raster thread keeps, of [`ZERO_UNIFORM_BYTES`]. The stock engine draws
/// with such a block left unbound, and flutter_scene's shaders have blocks
/// it binds only sometimes; leaving a Vulkan descriptor unwritten is
/// undefined, so zeros are bound instead. None of the ids `new_id` gives.
pub const ZERO_UNIFORMS: u64 = u64::MAX;
/// As [`ZERO_UNIFORMS`], for a `sampler2D`: a 1x1 texture of zeros.
pub const ZERO_TEXTURE: u64 = u64::MAX - 1;
/// As [`ZERO_UNIFORMS`], for a `samplerCube`: a 1x1 cube of zeros.
pub const ZERO_CUBE: u64 = u64::MAX - 2;
/// How many bytes of zeros [`ZERO_UNIFORMS`] is: the least
/// `maxUniformBufferRange` Vulkan allows a device, so every device binds
/// all of it. A larger block left unbound is refused, as it was.
pub const ZERO_UNIFORM_BYTES: u32 = 16 << 10;

/// Where the ids of buffers and textures a unit test makes by hand begin,
/// out of the way of [`new_id`]'s: tests run together, and what one says
/// of an id another must not hear.
#[cfg(test)]
pub(crate) const TEST_IDS: u64 = 1 << 41;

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

/// How many of [`LIVE`] the device refused. Changed with the lock held;
/// read without it by [`has_failed`], which a draw asks of everything it
/// names: while it is 0, as it is in an application nothing was refused
/// to, there is nothing to look up.
static REFUSED: AtomicUsize = AtomicUsize::new(0);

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
            if !*failed {
                REFUSED.fetch_add(1, Ordering::Release);
            }
            *failed = true;
        }
    });
    // A pipeline's shaders are clean on the strength of it: not of one the
    // device did not make.
    pipeline::not_made(id);
}

/// Whether [`failed`] was said of `id`.
pub(crate) fn has_failed(id: u64) -> bool {
    if REFUSED.load(Ordering::Acquire) == 0 {
        return false;
    }
    live(|l| l.get(&id).copied().unwrap_or(false))
}

/// For a test: `id` is someone's, and the device refused it.
#[cfg(test)]
pub(crate) fn new_failed_for_test(id: u64) {
    live(|l| {
        if l.insert(id, true) != Some(true) {
            REFUSED.fetch_add(1, Ordering::Release);
        }
    });
}

/// A resource is gone, and what was said of it with it.
pub(crate) fn forget(id: u64) {
    live(|l| {
        if l.remove(&id) == Some(true) {
            REFUSED.fetch_sub(1, Ordering::Release);
        }
    });
}

/// Whether the resource `id` is still someone's. One that is not, and is
/// still on the device, was let go of with no one to say so to: the last
/// to name a texture can be a scene the thread that draws is done with,
/// once the application has ended.
pub fn is_live(id: u64) -> bool {
    live(|l| l.contains_key(&id))
}

/// How many resources are someone's, for a run to report: none, once the
/// application's objects are collected.
pub fn live_resources() -> usize {
    live(|l| l.len())
}

/// A count any thread may change, as a budget's is.
pub(crate) trait Count<N> {
    /// Changes it to what `to` makes of it, or leaves it where that is
    /// none: whether it was changed. `to` may be asked more than once, so
    /// it must have no side effects.
    fn change(&self, to: impl FnMut(N) -> Option<N>) -> bool;
}

// `fetch_update` is deprecated from Rust 1.99 for `try_update`, which is
// stable only from 1.95, and `rust-version` is older. Once that is 1.95 or
// later, call `try_update` here and drop the `allow`s.
#[allow(deprecated)]
impl Count<u64> for AtomicU64 {
    fn change(&self, to: impl FnMut(u64) -> Option<u64>) -> bool {
        self.fetch_update(Ordering::Relaxed, Ordering::Relaxed, to)
            .is_ok()
    }
}

#[allow(deprecated)]
impl Count<usize> for AtomicUsize {
    fn change(&self, to: impl FnMut(usize) -> Option<usize>) -> bool {
        self.fetch_update(Ordering::Relaxed, Ordering::Relaxed, to)
            .is_ok()
    }
}

/// The bytes the application's buffers hold now, live objects' alone.
static HELD: AtomicU64 = AtomicU64::new(0);

/// Takes `bytes` of the budget if they fit under `limit`.
pub(crate) fn hold(bytes: u64, limit: u64) -> bool {
    HELD.change(|held| held.checked_add(bytes).filter(|total| *total <= limit))
}

/// Gives `bytes` back.
pub(crate) fn release(bytes: u64) {
    HELD.change(|held| Some(held.saturating_sub(bytes)));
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
    HELD_BY_TEXTURES.change(|held| held.checked_add(bytes).filter(|total| *total <= limit))
}

/// Gives `bytes` back.
pub(crate) fn release_texture(bytes: u64) {
    HELD_BY_TEXTURES.change(|held| Some(held.saturating_sub(bytes)));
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

    /// One that waits behind a slow device is not refused while some room
    /// is given, however long it takes to be enough.
    #[test]
    fn a_slow_device_is_waited_for_while_it_gives_room() {
        let q = Arc::new(Queued::new());
        assert!(q.take(100, 100, Duration::ZERO));
        let started = Instant::now();
        let giver = Arc::clone(&q);
        let t = std::thread::spawn(move || {
            for _ in 0..5 {
                std::thread::sleep(Duration::from_millis(400));
                giver.give(20);
            }
        });
        assert!(q.take(100, 100, Duration::from_millis(1800)));
        assert!(started.elapsed() >= Duration::from_millis(1900));
        t.join().unwrap();
    }

    /// The limit is the one there is now: more is let go at once when it
    /// rises, with nothing given back.
    #[test]
    fn a_limit_that_rises_lets_what_waits_go() {
        let q = Arc::new(Queued::new());
        assert!(q.take(64, 64, Duration::ZERO));
        let raised = Arc::new(AtomicBool::new(false));
        let waiting = {
            let (q, raised) = (Arc::clone(&q), Arc::clone(&raised));
            std::thread::spawn(move || {
                let limit = || {
                    if raised.load(Ordering::SeqCst) {
                        100
                    } else {
                        64
                    }
                };
                q.take_within(1, limit, Duration::from_secs(20))
            })
        };
        std::thread::sleep(Duration::from_millis(50));
        assert!(!waiting.is_finished());
        raised.store(true, Ordering::SeqCst);
        assert!(waiting.join().unwrap());
        assert_eq!(q.now(), 65);
        // Counted past it, for what is not to wait.
        q.count(100);
        assert_eq!(q.now(), 165);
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
        // Counted once however often it is said, so one that goes does not
        // take another's with it.
        let (twice, other) = (new_id(), new_id());
        failed(twice);
        failed(twice);
        failed(other);
        forget(twice);
        assert!(has_failed(other));
        forget(other);
        assert!(!has_failed(other));
    }

    /// A thread keeps the device it found, and no longer than it is the
    /// one named: another named, or none, is what it finds next.
    #[test]
    fn a_thread_finds_the_device_that_is_named_now() {
        // On a thread of its own, which is the UI thread of this test: the
        // one test that names a device, so none is named when it starts.
        std::thread::spawn(|| {
            assert_eq!(device().err(), Some(NoDevice::None));
            set_device(Some(texture::tests::device()));
            assert!(device().is_ok());
            assert!(device().is_ok(), "the kept one");
            let elsewhere = std::thread::spawn(|| device().err()).join().unwrap();
            assert_eq!(elsewhere, Some(NoDevice::OffTheUiThread));
            set_device(None);
            assert_eq!(device().err(), Some(NoDevice::None));
        })
        .join()
        .unwrap();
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
            (Some(3), 24, false)
        );
        let made = Command::CreateBuffer {
            id: 4,
            size: 64,
            host_visible: true,
            bytes: None,
        };
        // Itself, which waits while it is held: never nothing.
        let itself = std::mem::size_of::<Command>() as u64;
        assert_eq!((made.id(), made.bytes()), (Some(4), itself));
        let nothing = Command::Submit {
            steps: Vec::new(),
            sent: 0,
            done: None,
            presents: Vec::new(),
        };
        assert_eq!(nothing.bytes(), itself);
        let gone = Command::DestroyTexture { id: 5 };
        assert_eq!(
            (gone.id(), gone.bytes(), gone.destroys()),
            (Some(5), 0, true)
        );
    }

    /// A destroy sent while no sink is named reaches the next one, before
    /// anything that sink is sent; what makes something is not kept.
    #[test]
    fn a_destroy_with_no_one_to_hear_it_goes_to_the_next_sink() {
        let (texture, buffer) = (TEST_IDS + 900, TEST_IDS + 901);
        set_sink(None);
        assert!(!send(Command::DestroyTexture { id: texture }));
        assert!(!send(Command::CreateBuffer {
            id: buffer,
            size: 64,
            host_visible: true,
            bytes: None,
        }));
        let heard = Arc::new(Mutex::new(Vec::new()));
        let into = Arc::clone(&heard);
        // Other tests' commands are not taken, as with no sink: they are
        // told no one carried them out.
        set_sink(Some(Box::new(move |command: Command| {
            let ours = command.id().is_some_and(|id| id == texture || id == buffer);
            if ours {
                into.lock()
                    .unwrap()
                    .push((command.id(), command.destroys()));
            }
            ours
        })));
        assert!(send(Command::DestroyBuffer { id: buffer }));
        set_sink(None);
        assert_eq!(
            *heard.lock().unwrap(),
            [(Some(texture), true), (Some(buffer), true)],
            "the texture's destroy first, and no buffer made"
        );
    }
}
