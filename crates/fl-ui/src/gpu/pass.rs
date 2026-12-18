//! `RenderPass`: what a pass draws into, the state its draws are made
//! with, and the draws.
//!
//! The engine records each draw into a device command buffer as it is
//! made. Here a draw is made whole on this thread, everything it names
//! checked against what this thread knows of it, and kept; the command
//! buffer sends its passes to the device when it is submitted
//! ([`super::command_buffer`]). What a draw names is kept with it, so a
//! buffer whose Dart object is collected before the submit is still there
//! to draw from.

// The natives are named as the engine exports them.
#![allow(non_snake_case)]

use std::any::Any;
use std::collections::HashMap;
use std::ffi::{c_int, c_void};
use std::sync::atomic::{AtomicU32, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use fl_dart_ffi::{args, guard, peer, sys};

use super::buffer::{Buffer, Largest};
use super::bundle::Stage as Kind;
use super::bundle::View as SamplerView;
use super::pipeline::{Pipeline, VERTEX_BUFFER_SLOTS};
use super::texture::{Storage, Texture};
use super::GpuDevice;

/// How many values each of `flutter_gpu`'s enums has: an index under it is
/// one of them. The device's side has the same lists, and a test there
/// holds these to them.
pub mod counts {
    pub const BLEND_FACTOR: u32 = 15;
    pub const BLEND_OPERATION: u32 = 3;
    pub const LOAD_ACTION: u32 = 3;
    pub const STORE_ACTION: u32 = 4;
    pub const MIN_MAG_FILTER: u32 = 2;
    pub const MIP_FILTER: u32 = 2;
    pub const SAMPLER_ADDRESS_MODE: u32 = 3;
    pub const INDEX_TYPE: u32 = 2;
    pub const PRIMITIVE_TYPE: u32 = 5;
    pub const CULL_MODE: u32 = 3;
    pub const WINDING_ORDER: u32 = 2;
    pub const POLYGON_MODE: u32 = 2;
    pub const COMPARE_FUNCTION: u32 = 8;
    pub const STENCIL_OPERATION: u32 = 8;
}

/// `LoadAction.load`, and `StoreAction`'s four.
const LOAD: u32 = 1;
const DONT_CARE: u32 = 0;
const STORE: u32 = 1;
const MULTISAMPLE_RESOLVE: u32 = 2;
const STORE_AND_MULTISAMPLE_RESOLVE: u32 = 3;
/// `CompareFunction.always`, `BlendFactor.sourceAlpha` and
/// `oneMinusSourceAlpha`, `MinMagFilter.linear`, `PolygonMode.line`.
const ALWAYS: u32 = 1;
const SOURCE_ALPHA: u32 = 4;
const ONE_MINUS_SOURCE_ALPHA: u32 = 5;
const NEAREST: u32 = 0;
const LINEAR: u32 = 1;
const LINE: u32 = 1;

/// The binding sets a pass has slots for (`RenderPass.maxBindingSets`).
const BINDING_SET_SLOTS: usize = 4;

/// The most draws one command buffer's passes may hold between them. Each
/// is kept here until the submit, in memory the collector does not see; a
/// scene is hundreds, and a loop that never submits stops here.
pub(super) const MAX_DRAWS: usize = 1 << 16;

/// One color attachment of a pass. Every index is one of its enum's.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ColorTarget {
    pub texture: u64,
    /// Where its samples are resolved to, with a `store` that resolves.
    pub resolve: Option<u64>,
    pub level: u32,
    pub slice: u32,
    /// `LoadAction`'s index.
    pub load: u32,
    /// `StoreAction`'s index.
    pub store: u32,
    pub clear: [f32; 4],
}

/// The depth and stencil attachment of a pass.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct DepthTarget {
    pub texture: u64,
    /// The texture's mip level and slice the pass draws into.
    pub level: u32,
    pub slice: u32,
    pub depth_load: u32,
    pub depth_store: u32,
    /// From zero to one.
    pub depth_clear: f32,
    pub stencil_load: u32,
    pub stencil_store: u32,
    pub stencil_clear: u32,
}

/// How a draw's color is combined with one attachment's. Impeller's
/// defaults, which are what a pass has until it is told otherwise.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Blend {
    pub enabled: bool,
    pub color_operation: u32,
    pub source_color: u32,
    pub destination_color: u32,
    pub alpha_operation: u32,
    pub source_alpha: u32,
    pub destination_alpha: u32,
}

impl Default for Blend {
    fn default() -> Self {
        Self {
            enabled: false,
            color_operation: 0,
            source_color: SOURCE_ALPHA,
            destination_color: ONE_MINUS_SOURCE_ALPHA,
            alpha_operation: 0,
            source_alpha: SOURCE_ALPHA,
            destination_alpha: ONE_MINUS_SOURCE_ALPHA,
        }
    }
}

/// The stencil test of one face.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct StencilFace {
    pub compare: u32,
    pub stencil_failure: u32,
    pub depth_failure: u32,
    pub depth_stencil_pass: u32,
    pub read_mask: u32,
    pub write_mask: u32,
}

impl Default for StencilFace {
    fn default() -> Self {
        Self {
            compare: ALWAYS,
            stencil_failure: 0,
            depth_failure: 0,
            depth_stencil_pass: 0,
            read_mask: u32::MAX,
            write_mask: u32::MAX,
        }
    }
}

impl StencilFace {
    /// Whether any outcome of the test changes the stencil value:
    /// `StencilOperation.keep` is index 0.
    fn writes(&self) -> bool {
        [
            self.stencil_failure,
            self.depth_failure,
            self.depth_stencil_pass,
        ]
        .iter()
        .any(|op| *op != 0)
    }
}

/// What a draw is made with besides its pipeline. Every index is one of
/// its enum's.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct DrawState {
    pub primitive: u32,
    pub polygon_mode: u32,
    pub cull_mode: u32,
    pub winding: u32,
    /// By color attachment; one past its end has the default.
    pub blend: Vec<Blend>,
    pub depth_write: bool,
    pub depth_compare: u32,
    pub stencil_front: StencilFace,
    pub stencil_back: StencilFace,
}

impl DrawState {
    /// Why a device with `device`'s stencil write masks would draw this
    /// wrong, if it would. Of a mask's bits only the low eight are a
    /// stencil value's, as emblema reads them.
    ///
    /// Only a draw that writes through a mask asks the device, and may wait
    /// for its masks to be measured.
    fn stencil_mask_refusal(&self, device: &GpuDevice) -> Option<&'static str> {
        let (front, back) = (&self.stencil_front, &self.stencil_back);
        let held_back = |f: &StencilFace| f.writes() && f.write_mask & 0xff != 0xff;
        let through_a_mask = held_back(front) || held_back(back);
        let back_own = back.writes() && back.write_mask & 0xff != front.write_mask & 0xff;
        if !through_a_mask && !back_own {
            return None;
        }
        let masks = device.stencil_masks.wait();
        if !masks.held_back && through_a_mask {
            return Some(
                "a mask that holds bits back; this device writes every bit whatever the mask",
            );
        }
        if !masks.per_face && back_own {
            return Some(
                "a back face mask other than the front's; this device uses the front's for both",
            );
        }
        None
    }
}

impl Default for DrawState {
    fn default() -> Self {
        Self {
            primitive: 0,
            polygon_mode: 0,
            cull_mode: 0,
            winding: 0,
            blend: Vec::new(),
            depth_write: false,
            depth_compare: ALWAYS,
            stencil_front: StencilFace::default(),
            stencil_back: StencilFace::default(),
        }
    }
}

/// How a texture nothing is bound to is sampled: nearest, clamped to its
/// edge, every index the first of its enum.
const ZERO_SAMPLER: Sampler = Sampler {
    min_filter: 0,
    mag_filter: 0,
    mip_filter: 0,
    width_address_mode: 0,
    height_address_mode: 0,
    max_anisotropy: 1,
};

/// How a texture is sampled. Every index is one of its enum's.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Sampler {
    pub min_filter: u32,
    pub mag_filter: u32,
    pub mip_filter: u32,
    pub width_address_mode: u32,
    pub height_address_mode: u32,
    /// The most anisotropy it filters with, 1 for none: no more than the
    /// device has, and more than 1 only with every filter linear.
    pub max_anisotropy: u32,
}

/// A vertex buffer of a draw: the bytes of `buffer` from `offset`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VertexBinding {
    pub slot: u32,
    pub buffer: u64,
    pub offset: u64,
}

/// The indices of a draw.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct IndexBinding {
    pub buffer: u64,
    pub offset: u64,
    /// 32 bits an index, and not 16.
    pub wide: bool,
}

/// A uniform block of a draw: `length` bytes of `buffer` from `offset`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct UniformBinding {
    pub binding: u32,
    pub buffer: u64,
    pub offset: u64,
    pub length: u64,
}

/// A texture of a draw.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TextureBinding {
    pub binding: u32,
    pub texture: u64,
    pub sampler: Sampler,
}

/// Where in the target a draw lands, as Vulkan has it: `height` is below
/// zero and `y` the lower edge, which is how Impeller turns clip space the
/// way up the rest of Flutter has it.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Viewport {
    pub x: f32,
    pub y: f32,
    pub width: f32,
    pub height: f32,
    pub min_depth: f32,
    pub max_depth: f32,
}

/// The rectangle of the target a draw may touch.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Scissor {
    pub x: u32,
    pub y: u32,
    pub width: u32,
    pub height: u32,
}

/// One draw, whole.
#[derive(Debug, Clone, PartialEq)]
pub struct Draw {
    pub pipeline: u64,
    pub state: Arc<DrawState>,
    /// One for each buffer the pipeline's layout has.
    pub vertex_buffers: Vec<VertexBinding>,
    pub indices: Option<IndexBinding>,
    /// One for each uniform block the pipeline has.
    pub uniforms: Vec<UniformBinding>,
    /// One for each texture the pipeline has.
    pub textures: Vec<TextureBinding>,
    pub viewport: Viewport,
    pub scissor: Option<Scissor>,
    pub stencil_reference: u32,
    /// Vertices, or indices with `indices`: more than none.
    pub count: u32,
    /// More than none.
    pub instances: u32,
}

/// One thing a command buffer does, in the order it was asked to.
#[derive(Debug, Clone, PartialEq)]
pub enum Step {
    Pass(Pass),
    Copy(super::copy::GpuCopy),
}

impl Step {
    /// The memory it takes while it waits to be carried out, near enough.
    pub(super) fn size(&self) -> usize {
        match self {
            Self::Pass(pass) => pass.size(),
            Self::Copy(_) => std::mem::size_of::<Step>(),
        }
    }
}

/// A pass: what it draws into, and its draws in order.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct Pass {
    pub colors: Vec<ColorTarget>,
    pub depth_stencil: Option<DepthTarget>,
    pub draws: Vec<Draw>,
}

/// A range of a buffer as it was bound: checked when a draw uses it, since
/// the natives that bind have no answer to give.
#[derive(Clone)]
struct View {
    buffer: Arc<Buffer>,
    offset: i64,
    length: i64,
}

impl View {
    /// Its offset and length, if it lies inside its buffer.
    fn range(&self) -> Option<(u64, u64)> {
        let offset = u64::try_from(self.offset).ok()?;
        let length = u64::try_from(self.length).ok()?;
        (offset.checked_add(length)? <= self.buffer.size).then_some((offset, length))
    }
}

/// What a uniform slot of either shader is bound to: `fragment` and the
/// binding's number name the slot.
pub(super) type Slot = (bool, u32);

#[derive(Clone)]
pub(super) struct BoundUniform {
    buffer: Arc<Buffer>,
    offset: u64,
    length: u64,
}

#[derive(Clone)]
pub(super) struct BoundTexture {
    texture: Arc<Texture>,
    sampler: Sampler,
}

/// A binding set's contents (`BindingSet`): what a pass that has it bound
/// draws with, as it is when the draw is made.
#[derive(Default)]
pub(super) struct Bindings {
    pub(super) uniforms: Vec<(Slot, BoundUniform)>,
    pub(super) textures: Vec<(Slot, BoundTexture)>,
}

/// A uniform block bound to `shader`'s `index`th, if the shader has one
/// there and the range is one a draw can read.
///
/// # Safety
/// `shader` and `buffer` are the VM's pointers for a `Shader` and a
/// `DeviceBuffer`.
pub(super) unsafe fn uniform(
    device: &GpuDevice,
    shader: *mut c_void,
    index: c_int,
    buffer: *mut c_void,
    offset: c_int,
    length: c_int,
) -> Option<(Slot, BoundUniform)> {
    // SAFETY: per this function's contract.
    let (stage, buffer) = unsafe { (super::shader::stage_of(shader)?, super::buffer::of(buffer)?) };
    let block = stage.blocks.get(usize::try_from(index).ok()?)?;
    let view = View {
        buffer,
        offset: i64::from(offset),
        length: i64::from(length),
    };
    let (offset, length) = view.range()?;
    let alignment = u64::from(device.minimum_uniform_byte_alignment.max(1));
    if length == 0 || offset % alignment != 0 || super::has_failed(view.buffer.id) {
        return None;
    }
    let length = block_range(block, length, device.max_uniform_range)?;
    Some((
        (stage.stage == Kind::Fragment, block.binding),
        BoundUniform {
            buffer: view.buffer,
            offset,
            length,
        },
    ))
}

/// How much of `length` bytes bound to `block` is kept for a draw, or
/// `None` if they are too few.
///
/// The shader reads the block's members, wherever its compiler put the
/// last: a range that ends before one does would have it read past what
/// was bound. The device binds no more than `longest`, so that is kept at
/// most. What is past the block is trimmed at the draw, to the larger of
/// the two shaders' blocks where both read it (`Binding::bytes`), and a
/// draw needs what either reads (`Binding::reads`).
fn block_range(block: &super::bundle::Block, length: u64, longest: u32) -> Option<u64> {
    let kept = length.min(u64::from(longest));
    (u64::from(block.reads()) <= kept).then_some(kept)
}

/// The kind of pass a pipeline is built for, as bytes: the format and
/// sample count of each color attachment and of the one it resolves to,
/// and of the depth and stencil attachment. `None` if `texture` has not
/// got one of them.
///
/// What the device tells its pipelines apart by, or finer: two passes it
/// builds one pipeline for may be two here, and never the other way.
fn class<'a>(
    colors: &[ColorTarget],
    depth: Option<&DepthTarget>,
    texture: impl Fn(u64) -> Option<&'a Texture>,
) -> Option<Vec<u8>> {
    let mut class = Vec::with_capacity(1 + 3 * 4 * colors.len() + 9);
    let of = |class: &mut Vec<u8>, id: u64| {
        let spec = &texture(id)?.spec;
        class.extend(spec.format.to_le_bytes());
        class.extend(spec.samples.to_le_bytes());
        Some(())
    };
    // The length of what follows is the count of colors' alone.
    class.extend((colors.len() as u32).to_le_bytes());
    for color in colors {
        of(&mut class, color.texture)?;
        match color.resolve {
            Some(resolve) => {
                class.push(1);
                of(&mut class, resolve)?;
            }
            None => class.push(0),
        }
    }
    if let Some(depth) = depth {
        class.push(1);
        of(&mut class, depth.texture)?;
    }
    Some(class)
}

/// What a fragment shader is to write of each of `colors`, a bit for each
/// channel its format has: red alone of a format of one, all four of one
/// with alpha. `None` if `texture` has not got one of them, or it is of no
/// format.
fn needs<'a>(
    colors: &[ColorTarget],
    texture: impl Fn(u64) -> Option<&'a Texture>,
) -> Option<Vec<u8>> {
    colors
        .iter()
        .map(|color| {
            let format = texture(color.texture)?.spec.format;
            let channels = super::format::layout(format as usize)?.channels.min(4);
            Some(((1u32 << channels) - 1) as u8)
        })
        .collect()
}

/// What a pipeline is drawn with, as bytes: a kind of pass ([`class`]) and
/// the state of a draw that the device builds a pipeline for. Not the
/// stencil masks, which it sets for each draw. A blend for each color
/// attachment, as many as the class says there are.
fn variant(class: &[u8], state: &DrawState) -> Vec<u8> {
    let face = |face: &StencilFace| {
        [
            face.compare,
            face.stencil_failure,
            face.depth_failure,
            face.depth_stencil_pass,
        ]
    };
    let blends = state.blend.iter().flat_map(|blend| {
        [
            u32::from(blend.enabled),
            blend.color_operation,
            blend.source_color,
            blend.destination_color,
            blend.alpha_operation,
            blend.source_alpha,
            blend.destination_alpha,
        ]
    });
    let words = [
        state.primitive,
        state.polygon_mode,
        state.cull_mode,
        state.winding,
        u32::from(state.depth_write),
        state.depth_compare,
    ]
    .into_iter()
    .chain(face(&state.stencil_front))
    .chain(face(&state.stencil_back))
    .chain(blends);
    let mut variant = Vec::with_capacity(class.len() + 14 + 7 * state.blend.len());
    variant.extend_from_slice(class);
    // Every index is one of its enum's, each a few values.
    variant.extend(words.map(|word| {
        debug_assert!(word < 256, "an index of an enum");
        word.min(255) as u8
    }));
    variant
}

/// The sampler five indices and an anisotropy make, if each is one.
fn sampler(
    min_filter: c_int,
    mag_filter: c_int,
    mip_filter: c_int,
    width_address_mode: c_int,
    height_address_mode: c_int,
    max_anisotropy: c_int,
) -> Option<Sampler> {
    // Below one is none to ask for. Past what the device has it is held
    // to that where it is bound, as the engine holds it.
    let max_anisotropy = u32::try_from(max_anisotropy).ok().filter(|n| *n >= 1)?;
    let sampler = Sampler {
        min_filter: one_of(min_filter, counts::MIN_MAG_FILTER)?,
        mag_filter: one_of(mag_filter, counts::MIN_MAG_FILTER)?,
        mip_filter: one_of(mip_filter, counts::MIP_FILTER)?,
        width_address_mode: one_of(width_address_mode, counts::SAMPLER_ADDRESS_MODE)?,
        height_address_mode: one_of(height_address_mode, counts::SAMPLER_ADDRESS_MODE)?,
        max_anisotropy,
    };
    // Anisotropic filtering is of linear filters, every one of them:
    // `SamplerOptions` says so before it gets here.
    let linear = [sampler.min_filter, sampler.mag_filter, sampler.mip_filter] == [LINEAR; 3];
    (max_anisotropy == 1 || linear).then_some(sampler)
}

/// `asked` as `device` can filter a texture of `format` with it.
///
/// A format the device does not filter linearly is read by the nearest
/// texel. The stock engine asks the driver for the linear filter all the
/// same, which Vulkan leaves undefined, and an application has no way to
/// know: V3D filters no 32-bit float format, and flutter_scene 0.24.6's
/// depth of field asks for it (#229). Said once for each format.
///
/// Anisotropy is no more than the device has, as the engine holds it, where
/// a draw asking for more would be refused on the raster thread; and 1,
/// which is none, on a device with none (#121) or without a linear filter.
fn held(device: &GpuDevice, format: u32, asked: Sampler) -> Sampler {
    let linear = device
        .formats
        .get(format as usize)
        .is_some_and(|uses| uses.linear);
    if !linear {
        if [asked.min_filter, asked.mag_filter, asked.mip_filter].contains(&LINEAR) {
            say_unfiltered(format);
        }
        return Sampler {
            min_filter: NEAREST,
            mag_filter: NEAREST,
            mip_filter: NEAREST,
            max_anisotropy: 1,
            ..asked
        };
    }
    Sampler {
        max_anisotropy: asked
            .max_anisotropy
            .min(device.max_sampler_anisotropy.max(1)),
        ..asked
    }
}

/// Says that a linear filter was asked of a format the device does not
/// filter: once for each, as a bind is made every frame.
fn say_unfiltered(format: u32) {
    static SAID: AtomicU32 = AtomicU32::new(0);
    const _: () = assert!(super::PIXEL_FORMATS <= 32, "a bit for each format");
    let bit = 1u32.checked_shl(format).unwrap_or(0);
    if bit == 0 || SAID.fetch_or(bit, Ordering::Relaxed) & bit != 0 {
        return;
    }
    let name = match format {
        8 => "r32g32b32a32Float",
        10 => "r32Float",
        11 => "s8UInt",
        12 => "d24UnormS8Uint",
        13 => "d32FloatS8UInt",
        _ => "",
    };
    eprintln!(
        "fl-ui: Flutter GPU: this device does not filter pixel format {format} {name} \
         linearly: its nearest texel is read"
    );
}

/// `texture` bound with the sampler `asked`, held to what `device` has, if
/// the texture is one a shader reads as `view`.
fn bound(
    device: &GpuDevice,
    view: SamplerView,
    texture: Arc<Texture>,
    asked: Sampler,
) -> Option<BoundTexture> {
    let sampler = held(device, texture.spec.format, asked);
    samples(&texture, view).then_some(BoundTexture { texture, sampler })
}

/// A texture bound to `shader`'s `index`th, if the shader has one there
/// and the texture is one a shader samples that way.
///
/// # Safety
/// `shader` and `texture` are the VM's pointers for a `Shader` and a
/// `Texture`.
#[allow(clippy::too_many_arguments)]
pub(super) unsafe fn texture(
    device: &GpuDevice,
    shader: *mut c_void,
    index: c_int,
    texture: *mut c_void,
    min_filter: c_int,
    mag_filter: c_int,
    mip_filter: c_int,
    width_address_mode: c_int,
    height_address_mode: c_int,
    max_anisotropy: c_int,
) -> Option<(Slot, BoundTexture)> {
    // SAFETY: per this function's contract.
    let (stage, texture) = unsafe {
        (
            super::shader::stage_of(shader)?,
            super::texture::of(texture)?,
        )
    };
    let sampled = stage.textures.get(usize::try_from(index).ok()?)?;
    let sampler = sampler(
        min_filter,
        mag_filter,
        mip_filter,
        width_address_mode,
        height_address_mode,
        max_anisotropy,
    )?;
    let bound = bound(device, sampled.view, texture, sampler)?;
    Some(((stage.stage == Kind::Fragment, sampled.binding), bound))
}

/// Whether `texture` is one a shader reads as `view`: a 2D texture as a
/// `sampler2D`, a cube as a `samplerCube`, each of floats, and a stencil
/// texture (`s8UInt`, read as unsigned integers) as a `usampler2D`. A cube
/// read as a 2D image, or the reverse, is a view the device may not make;
/// integers read as floats, or the reverse, are undefined (#161).
fn samples(texture: &Texture, view: SamplerView) -> bool {
    use super::texture::Kind as TextureKind;
    let spec = &texture.spec;
    let stencil = spec.format as usize == super::context::S8_UINT;
    let kind = match (spec.kind, view) {
        (TextureKind::Texture2D, SamplerView::Texture2D)
        | (TextureKind::Cube, SamplerView::Cube) => !stencil,
        (TextureKind::Texture2D, SamplerView::Stencil2D) => stencil,
        (TextureKind::Texture2DArray(_), SamplerView::Texture2DArray) => !stencil,
        _ => false,
    };
    spec.shader_read && spec.samples == 1 && kind && !super::has_failed(texture.id)
}

fn one_of(index: c_int, count: u32) -> Option<u32> {
    u32::try_from(index).ok().filter(|i| *i < count)
}

/// What an attachment's store action is for a texture in `storage`: a
/// transient one's contents end with the pass whatever is asked, and the
/// engine's default asks that they be stored.
fn store_for(storage: Storage, store: u32) -> u32 {
    match (storage, store) {
        (Storage::DeviceTransient, STORE) => DONT_CARE,
        (Storage::DeviceTransient, STORE_AND_MULTISAMPLE_RESOLVE) => MULTISAMPLE_RESOLVE,
        (_, store) => store,
    }
}

impl Pass {
    /// The memory the pass takes while it waits to be drawn, near enough.
    pub(super) fn size(&self) -> usize {
        use std::mem::size_of;
        let draws: usize = self
            .draws
            .iter()
            .map(|draw| {
                size_of::<Draw>()
                    + draw.vertex_buffers.len() * size_of::<VertexBinding>()
                    + draw.uniforms.len() * size_of::<UniformBinding>()
                    + draw.textures.len() * size_of::<TextureBinding>()
            })
            .sum();
        // Each state once: draws that follow one another with the same
        // state share it.
        let mut last: Option<&Arc<DrawState>> = None;
        let mut states = 0;
        for draw in &self.draws {
            if !last.is_some_and(|last| Arc::ptr_eq(last, &draw.state)) {
                states += size_of::<DrawState>() + draw.state.blend.len() * size_of::<Blend>();
                last = Some(&draw.state);
            }
        }
        size_of::<Pass>() + self.colors.len() * size_of::<ColorTarget>() + draws + states
    }
}

/// The most draws that may be recorded and not submitted, in every command
/// buffer together: four full ones.
const MAX_UNSUBMITTED: usize = 4 * MAX_DRAWS;

static UNSUBMITTED: AtomicUsize = AtomicUsize::new(0);

/// What a command buffer's passes share.
pub(super) struct Commands {
    /// The draws its passes may still record between them.
    draws: AtomicUsize,
    /// How many of its passes have begun and copies been made: the next
    /// one's place in it.
    passes: AtomicUsize,
    /// What its passes that have begun store and its copies write, by
    /// texture, level and slice, each with the place of the first that
    /// does: to a pass or a copy after that one, it holds something.
    drawn: Mutex<HashMap<Subresource, usize>>,
    /// Each texture its passes draw into, however they store, and its
    /// copies write, with the place of the first: to a later pass it
    /// holds something to sample.
    touched: Mutex<HashMap<u64, usize>>,
    /// The draws recorded and not submitted, in every command buffer, and
    /// the most there may be. The process's own, but for a test's.
    unsubmitted: &'static AtomicUsize,
    most_unsubmitted: usize,
}

impl Commands {
    pub(super) fn new() -> Arc<Commands> {
        Commands::counting(MAX_DRAWS, &UNSUBMITTED, MAX_UNSUBMITTED)
    }

    fn counting(
        draws: usize,
        unsubmitted: &'static AtomicUsize,
        most_unsubmitted: usize,
    ) -> Arc<Commands> {
        Arc::new(Commands {
            draws: AtomicUsize::new(draws),
            passes: AtomicUsize::new(0),
            drawn: Mutex::new(HashMap::new()),
            touched: Mutex::new(HashMap::new()),
            unsubmitted,
            most_unsubmitted,
        })
    }

    #[cfg(test)]
    fn with_room_for(draws: usize) -> Arc<Commands> {
        Commands::counting(draws, &UNSUBMITTED, MAX_UNSUBMITTED)
    }

    /// The next place among the command buffer's passes and copies.
    pub(super) fn next_place(&self) -> usize {
        self.passes.fetch_add(1, Ordering::Relaxed)
    }

    /// Whether a pass or a copy before `place` writes `what`.
    pub(super) fn written_before(&self, what: Subresource, place: usize) -> bool {
        self.drawn
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(&what)
            .is_some_and(|by| *by < place)
    }

    /// Whether a pass before `place` draws into the texture `id`, or a
    /// copy writes it: what sampling it needs.
    fn touched_before(&self, id: u64, place: usize) -> bool {
        self.touched
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(&id)
            .is_some_and(|by| *by < place)
    }

    /// The copy at `place` writes `what`.
    pub(super) fn writes(&self, what: Subresource, place: usize) {
        self.drawn
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .entry(what)
            .or_insert(place);
        self.touched
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .entry(what.0)
            .or_insert(place);
    }

    /// Counts one more draw or copy that waits to be submitted, in every
    /// command buffer together, if there may be one more.
    pub(super) fn take(&self) -> bool {
        let most = self.most_unsubmitted;
        self.unsubmitted
            .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |held| {
                (held < most).then_some(held + 1)
            })
            .is_ok()
    }

    /// `n` draws or copies wait no longer. Never below none, whatever is
    /// asked.
    pub(super) fn give_back(&self, n: usize) {
        let _ = self
            .unsubmitted
            .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |held| {
                Some(held.saturating_sub(n))
            });
    }
}

/// A pass as it is recorded.
#[derive(Default)]
pub(super) struct Recording {
    colors: Vec<ColorTarget>,
    depth: Option<DepthTarget>,
    /// The size and sample count of what it draws into, once begun.
    shape: Option<((u32, u32), u32)>,
    /// Submitted: nothing more is recorded.
    closed: bool,
    /// Its command buffer, once begun, and its place among that command
    /// buffer's passes.
    commands: Option<Arc<Commands>>,
    place: usize,
    /// Textures it loads or samples that were not seen to hold anything
    /// when it did: each must by the time it is submitted.
    unshown: HashMap<Read, Arc<Texture>>,
    /// What its indexed draws read of their index buffers, on a device
    /// that does not bound a draw's vertex reads: asked of when the
    /// command buffer is submitted ([`Self::reads_past_its_vertices`]).
    indexed: HashMap<IndexedRead, u64>,
    state: Arc<DrawState>,
    /// The kind of pass it is to a pipeline, once begun ([`class`]).
    class: Vec<u8>,
    /// What a draw's fragment shader is to write of each color attachment,
    /// once begun ([`needs`]).
    needs: Vec<u8>,
    /// The pipeline and state of its last draw, which the pipeline has
    /// counted: draws that follow one another mostly share both.
    counted: Option<(u64, Arc<DrawState>)>,
    pipeline: Option<Arc<Pipeline>>,
    vertex: [Option<View>; VERTEX_BUFFER_SLOTS],
    index: Option<(View, bool)>,
    uniforms: HashMap<Slot, BoundUniform>,
    textures: HashMap<Slot, BoundTexture>,
    sets: [Option<Arc<Mutex<Bindings>>>; BINDING_SET_SLOTS],
    viewport: Option<(Viewport, bool)>,
    scissor: Option<Option<Scissor>>,
    stencil_reference: u32,
    draws: Vec<Draw>,
    /// Everything the pass names, by id, alive until the pass is.
    kept: HashMap<u64, Arc<dyn Any + Send + Sync>>,
}

impl Recording {
    fn keep<T: Any + Send + Sync>(&mut self, id: u64, what: &Arc<T>) {
        self.kept
            .entry(id)
            .or_insert_with(|| Arc::clone(what) as Arc<dyn Any + Send + Sync>);
    }

    fn attached(&self, id: u64) -> bool {
        self.colors
            .iter()
            .any(|c| c.texture == id || c.resolve == Some(id))
            || self.depth.is_some_and(|d| d.texture == id)
    }

    /// Takes a color attachment, or says why it is none.
    #[allow(clippy::too_many_arguments)]
    fn set_color(
        &mut self,
        device: &GpuDevice,
        index: i64,
        load: i64,
        store: i64,
        clear: [f32; 4],
        texture: &Arc<Texture>,
        resolve: Option<&Arc<Texture>>,
        level: i64,
        slice: i64,
    ) -> Result<(), String> {
        if self.shape.is_some() {
            return Err("ColorAttachment: the render pass has begun.".to_owned());
        }
        // The Dart side sets them in order, from the first.
        if usize::try_from(index).ok() != Some(self.colors.len()) {
            return Err(format!(
                "ColorAttachment index {index} does not follow the {} already set.",
                self.colors.len()
            ));
        }
        let most = device.max_color_attachments as usize;
        if self.colors.len() >= most {
            return Err(format!(
                "A render pass has more color attachments than this device takes: it was \
                 given a color attachment {}, and the device takes {most}.",
                self.colors.len() + 1
            ));
        }
        let spec = &texture.spec;
        if super::has_failed(texture.id) {
            return Err("ColorAttachment texture could not be made on the device.".to_owned());
        }
        if !spec.render_target || texture.layout.depth_stencil {
            return Err(
                "ColorAttachment texture was not made as a color render target.".to_owned(),
            );
        }
        let (Some(level), Some(slice)) = (
            u32::try_from(level).ok().filter(|l| *l < spec.mip_levels),
            u32::try_from(slice).ok().filter(|s| *s < spec.slices()),
        ) else {
            return Err("ColorAttachment mipLevel or slice is not one its texture has.".to_owned());
        };
        let (Some(load), Some(store)) = (
            u32::try_from(load)
                .ok()
                .filter(|l| *l < counts::LOAD_ACTION),
            u32::try_from(store)
                .ok()
                .filter(|s| *s < counts::STORE_ACTION),
        ) else {
            return Err("ColorAttachment load or store action is not one.".to_owned());
        };
        if load == LOAD && spec.storage == Storage::DeviceTransient {
            return Err(
                "ColorAttachment loadAction must not be load when the texture has a storage \
                 mode of deviceTransient"
                    .to_owned(),
            );
        }
        if load == LOAD && (level, slice) != (0, 0) && !device.subresource_load {
            return Err(
                "ColorAttachment loadAction must not be load for a mipLevel or slice other \
                 than 0 on this device, whose driver loads the texture's base instead."
                    .to_owned(),
            );
        }
        let store = store_for(spec.storage, store);
        let resolves = matches!(store, MULTISAMPLE_RESOLVE | STORE_AND_MULTISAMPLE_RESOLVE);
        match (resolve, resolves) {
            (Some(to), true) => {
                if super::has_failed(to.id) {
                    return Err(
                        "ColorAttachment resolve texture could not be made on the device."
                            .to_owned(),
                    );
                }
                if spec.samples == 1
                    || to.spec.samples != 1
                    || !to.spec.render_target
                    || to.spec.format != spec.format
                    || (to.spec.width, to.spec.height) != (spec.width, spec.height)
                    || to.spec.storage == Storage::DeviceTransient
                {
                    return Err(
                        "ColorAttachment MSAA resolve must be from a multisampled texture to a \
                         single-sampled render target of the same format and size that is not \
                         deviceTransient"
                            .to_owned(),
                    );
                }
            }
            (None, false) => {}
            (Some(_), false) => {
                return Err("ColorAttachment StoreAction must be multisampleResolve or \
                     storeAndMultisampleResolve when a resolve texture is set"
                    .to_owned());
            }
            (None, true) => {
                return Err(
                    "ColorAttachment StoreAction resolves, and no resolve texture is set"
                        .to_owned(),
                );
            }
        }
        let ids = [Some(texture.id), resolve.map(|r| r.id)];
        if ids.iter().flatten().any(|id| self.attached(*id)) || ids[0] == ids[1] {
            return Err("A texture is attached to the render pass twice.".to_owned());
        }
        self.keep(texture.id, texture);
        if let Some(resolve) = resolve {
            self.keep(resolve.id, resolve);
        }
        self.colors.push(ColorTarget {
            texture: texture.id,
            resolve: resolve.map(|r| r.id),
            level,
            slice,
            load,
            store,
            clear,
        });
        Ok(())
    }

    /// Takes the depth and stencil attachment, or says why it is none.
    #[allow(clippy::too_many_arguments)]
    fn set_depth_stencil(
        &mut self,
        device: &GpuDevice,
        depth_load: i64,
        depth_store: i64,
        depth_clear: f32,
        stencil_load: i64,
        stencil_store: i64,
        stencil_clear: i64,
        texture: &Arc<Texture>,
        level: i64,
        slice: i64,
    ) -> Result<(), String> {
        if self.shape.is_some() || self.depth.is_some() {
            return Err(
                "DepthStencilAttachment: the render pass has one, or has begun.".to_owned(),
            );
        }
        let spec = &texture.spec;
        if super::has_failed(texture.id) {
            return Err(
                "DepthStencilAttachment texture could not be made on the device.".to_owned(),
            );
        }
        if !spec.render_target || !texture.layout.depth_stencil {
            return Err(
                "DepthStencilAttachment texture was not made as a depth and stencil render \
                 target."
                    .to_owned(),
            );
        }
        let (Some(level), Some(slice)) = (
            u32::try_from(level).ok().filter(|l| *l < spec.mip_levels),
            u32::try_from(slice).ok().filter(|s| *s < spec.slices()),
        ) else {
            return Err(
                "DepthStencilAttachment mipLevel or slice is not one its texture has.".to_owned(),
            );
        };
        let action = |index: i64, count: u32| u32::try_from(index).ok().filter(|i| *i < count);
        let (Some(depth_load), Some(stencil_load), Some(depth_store), Some(stencil_store)) = (
            action(depth_load, counts::LOAD_ACTION),
            action(stencil_load, counts::LOAD_ACTION),
            action(depth_store, counts::STORE_ACTION),
            action(stencil_store, counts::STORE_ACTION),
        ) else {
            return Err("DepthStencilAttachment load or store action is not one.".to_owned());
        };
        let transient = spec.storage == Storage::DeviceTransient;
        let loads = depth_load == LOAD || stencil_load == LOAD;
        if transient && loads {
            return Err(
                "DepthStencilAttachment load actions must not be load when the texture has a \
                 storage mode of deviceTransient"
                    .to_owned(),
            );
        }
        if loads && (level, slice) != (0, 0) && !device.subresource_load {
            return Err(
                "DepthStencilAttachment load actions must not be load for a mipLevel or slice \
                 other than 0 on this device, whose driver loads the texture's base instead."
                    .to_owned(),
            );
        }
        let (depth_store, stencil_store) = (
            store_for(spec.storage, depth_store),
            store_for(spec.storage, stencil_store),
        );
        if depth_store >= MULTISAMPLE_RESOLVE || stencil_store >= MULTISAMPLE_RESOLVE {
            return Err("DepthStencilAttachment is not resolved.".to_owned());
        }
        if self.attached(texture.id) {
            return Err("A texture is attached to the render pass twice.".to_owned());
        }
        // A depth is cleared to a value in the range depth has; the engine
        // leaves one outside it to the driver.
        if depth_clear.is_nan() {
            return Err("DepthStencilAttachment depthClearValue is not a number.".to_owned());
        }
        self.keep(texture.id, texture);
        self.depth = Some(DepthTarget {
            texture: texture.id,
            level,
            slice,
            depth_load,
            depth_store,
            depth_clear: depth_clear.clamp(0.0, 1.0),
            stencil_load,
            stencil_store,
            // A stencil value is its low bits, as Vulkan takes it.
            stencil_clear: stencil_clear as u32,
        });
        Ok(())
    }

    /// Begins the pass, if its attachments make one: at least one, and all
    /// of one size and sample count.
    ///
    /// An attachment that is loaded must hold something by the time the
    /// pass is drawn: written, drawn into by a command buffer submitted
    /// before this one is, or by an earlier pass of this one. One not yet
    /// seen to is remembered, and asked of again when the command buffer
    /// is submitted ([`Self::unshown`]): passes may be recorded in one
    /// command buffer before another that they depend on is submitted.
    fn begin(&mut self, commands: Arc<Commands>) -> Result<(), String> {
        if self.shape.is_some() {
            return Err("The render pass has already begun.".to_owned());
        }
        let texture = |id: u64| {
            self.kept
                .get(&id)
                .and_then(|kept| kept.downcast_ref::<Texture>())
        };
        let mut shape: Option<((u32, u32), u32)> = None;
        let colors = self.colors.iter().map(|c| (c.texture, c.level));
        let depth = self.depth.iter().map(|d| (d.texture, d.level));
        for (id, level) in colors.chain(depth) {
            let Some(texture) = texture(id) else {
                return Err("Failed to begin RenderPass".to_owned());
            };
            let spec = &texture.spec;
            let extent = (
                spec.width.checked_shr(level).unwrap_or(0).max(1),
                spec.height.checked_shr(level).unwrap_or(0).max(1),
            );
            match shape {
                None => shape = Some((extent, spec.samples)),
                Some(first) if first == (extent, spec.samples) => {}
                Some(_) => {
                    return Err(
                        "All render target attachments must render into the same size, with \
                         the same sample count."
                            .to_owned(),
                    );
                }
            }
        }
        let Some(shape) = shape else {
            return Err("A render pass needs an attachment to draw into.".to_owned());
        };
        let Some(class) = class(&self.colors, self.depth.as_ref(), texture) else {
            return Err("Failed to begin RenderPass".to_owned());
        };
        let Some(needs) = needs(&self.colors, texture) else {
            return Err("Failed to begin RenderPass".to_owned());
        };
        let place = commands.passes.fetch_add(1, Ordering::Relaxed);
        let mut drawn = commands.drawn.lock().unwrap_or_else(|e| e.into_inner());
        // Every attachment that is loaded, each asked of.
        let loaded = self
            .colors
            .iter()
            .filter(|c| c.load == LOAD)
            .map(|c| (c.texture, c.level, c.slice))
            .chain(
                self.depth
                    .iter()
                    .filter(|d| d.depth_load == LOAD || d.stencil_load == LOAD)
                    .map(|d| (d.texture, d.level, d.slice)),
            );
        // Each that no earlier pass or copy of this command buffer stores
        // is asked of when it is submitted, whatever it holds now: what it
        // is taken to hold may be a submission's that the device has yet
        // to take, and does not (#147).
        let mut unshown = Vec::new();
        for (id, level, slice) in loaded {
            if !drawn.contains_key(&(id, level, slice)) {
                unshown.extend(
                    self.kept
                        .get(&id)
                        .and_then(as_texture)
                        .map(|texture| ((id, Some((level, slice))), texture)),
                );
            }
        }
        // From here what it stores holds something, to a later pass of
        // the same command buffer. To everything else it does when the
        // command buffer is submitted ([`now_drawn`]), and not before: one
        // that is never submitted draws nothing.
        for what in stored(&self.colors, self.depth.as_ref()) {
            drawn.entry(what).or_insert(place);
        }
        drop(drawn);
        let mut touched = commands.touched.lock().unwrap_or_else(|e| e.into_inner());
        for id in attachments(&self.colors, self.depth.as_ref()) {
            touched.entry(id).or_insert(place);
        }
        drop(touched);
        self.unshown.extend(unshown);
        // An entry for each color attachment, from here on: the device is
        // sent every one, and fills in none of its own.
        let colors = self.colors.len();
        self.state().blend.resize(colors, Blend::default());
        self.place = place;
        self.shape = Some(shape);
        self.class = class;
        self.needs = needs;
        self.commands = Some(commands);
        Ok(())
    }

    /// Whether draws are still recorded.
    fn open(&self) -> bool {
        self.shape.is_some() && !self.closed
    }

    fn state(&mut self) -> &mut DrawState {
        Arc::make_mut(&mut self.state)
    }

    /// The blending of one of the pass's color attachments. There is an
    /// entry for each the pass has and for no other: what is set for an
    /// attachment it has not got is not kept.
    fn blend(&mut self, attachment: c_int) -> Option<&mut Blend> {
        let colors = self.colors.len();
        let index = usize::try_from(attachment).ok().filter(|i| *i < colors)?;
        let blend = &mut self.state().blend;
        blend.resize(colors, Blend::default());
        blend.get_mut(index)
    }

    /// Takes a viewport as the Dart side gives it, from the top left with
    /// `y` down. One that is no rectangle, or whose depth is outside zero
    /// to one, refuses the draws made with it; an empty one draws nothing.
    fn set_viewport(&mut self, x: i64, y: i64, width: i64, height: i64, near: f32, far: f32) {
        let good =
            width >= 0 && height >= 0 && (0.0..=1.0).contains(&near) && (0.0..=1.0).contains(&far);
        let (x, y, width, height) = (x as f32, y as f32, width as f32, height as f32);
        // Turned over, as the engine turns it for Vulkan: clip space's `y`
        // goes up, and the target's goes down.
        let viewport = Viewport {
            x,
            y: y + height,
            width,
            height: -height,
            min_depth: near,
            max_depth: far,
        };
        self.viewport = Some((viewport, good));
    }

    /// Takes a scissor. One with a side below zero refuses the draws made
    /// with it.
    fn set_scissor(&mut self, x: i64, y: i64, width: i64, height: i64) {
        let side = |v: i64| u32::try_from(v).ok();
        self.scissor = Some((|| {
            Some(Scissor {
                x: side(x)?,
                y: side(y)?,
                width: side(width)?,
                height: side(height)?,
            })
        })());
    }

    /// What `slot` is bound to: by the pass itself, or else by the last of
    /// its binding sets to bind it, as the engine applies the sets first
    /// and in order.
    fn bound<T>(&self, own: Option<T>, of_set: impl Fn(&Bindings) -> Option<T>) -> Option<T> {
        own.or_else(|| {
            self.sets
                .iter()
                .rev()
                .flatten()
                .find_map(|set| of_set(&set.lock().unwrap_or_else(|e| e.into_inner())))
        })
    }

    /// Records a draw of `count` vertices or indices, `instances` times,
    /// with everything the pass now has bound and set. False, with nothing
    /// recorded, if the pass is not open, or anything the draw needs is
    /// missing or is not what the pipeline reads.
    fn draw(&mut self, device: &GpuDevice, count: i64, instances: i64, indexed: bool) -> bool {
        if !self.open() || count < 0 || instances < 0 {
            return false;
        }
        // Nothing drawn is a draw (`RenderPass::Draw`).
        if count == 0 || instances == 0 {
            return true;
        }
        let (Ok(count), Ok(instances)) = (u32::try_from(count), u32::try_from(instances)) else {
            return false;
        };
        let Some(pipeline) = self.pipeline.clone() else {
            return false;
        };
        if super::has_failed(pipeline.id) {
            return false;
        }
        let spec = &pipeline.spec;
        if self.state.polygon_mode == LINE && !device.polygon_lines {
            return false;
        }
        // The fragment shader writes every channel of every color
        // attachment the pass has: what it has no output for, and the alpha
        // an output of three components leaves, hold what the device likes,
        // which whatever samples or shows the texture then reads (#172,
        // #178). What it writes besides is dropped, as in a pass of depth
        // alone.
        debug_assert_eq!(self.needs.len(), self.colors.len());
        let writes = &spec.fragment.writes;
        let unwritten = |(at, need): (usize, &u8)| writes.get(at).is_none_or(|w| w & need != *need);
        if let Some((at, need)) = self.needs.iter().enumerate().find(|n| unwritten(*n)) {
            let wrote = writes.get(at).copied().unwrap_or(0);
            eprintln!(
                "fl-ui: Flutter GPU: a draw's fragment shader writes {} of the {} components \
                 color attachment {at} has: give it an output there of as many",
                (wrote & need).count_ones(),
                need.count_ones()
            );
            return false;
        }
        // Each color attachment blends its own way where the device has
        // `independentBlend` (#144). Where it has not, every one blends as
        // the first does, and a driver does as it likes with one that
        // differs.
        debug_assert_eq!(self.state.blend.len(), self.colors.len());
        let alike = self.state.blend.windows(2).all(|pair| pair[0] == pair[1]);
        if !alike && !device.independent_blend {
            return false;
        }
        // Stencil written through a mask the device does not honor: every
        // bit written whatever the mask, or both faces through the front's
        // (#193). Refused here, as emblema would refuse the command buffer
        // at the submit.
        if self.depth.is_some() {
            if let Some(why) = self.state.stencil_mask_refusal(device) {
                eprintln!("fl-ui: Flutter GPU: a draw writes stencil through {why}");
                return false;
            }
        }

        let mut kept: Vec<(u64, Arc<dyn Any + Send + Sync>)> = Vec::new();
        let mut vertex_buffers = Vec::with_capacity(spec.strides.len());
        // The fewest vertices any buffer read once a vertex holds.
        let mut vertices: Option<u64> = None;
        // A step for each slot, or the slots past the shorter go unchecked.
        if spec.strides.len() != spec.instanced.len() {
            return false;
        }
        for (slot, (stride, instanced)) in spec.strides.iter().zip(&spec.instanced).enumerate() {
            let Some(view) = &self.vertex[slot] else {
                return false;
            };
            let Some((offset, length)) = view.range() else {
                return false;
            };
            // A buffer read once an instance holds `instances` elements,
            // indices or not. One read once a vertex: without indices the
            // draw reads `count` vertices from the first; with them, which
            // it reads is in the index data (#132).
            let needed = if *instanced {
                u64::from(instances) * u64::from(*stride)
            } else if indexed {
                0
            } else {
                u64::from(count) * u64::from(*stride)
            };
            if needed > length || super::has_failed(view.buffer.id) {
                return false;
            }
            if !*instanced {
                if let Some(held) = length.checked_div(u64::from(*stride)) {
                    vertices = Some(vertices.map_or(held, |fewest| fewest.min(held)));
                }
            }
            vertex_buffers.push(VertexBinding {
                slot: slot as u32,
                buffer: view.buffer.id,
                offset,
            });
            kept.push((view.buffer.id, view.buffer.clone()));
        }
        let mut read: Option<(IndexedRead, u64)> = None;
        let indices = if indexed {
            let Some((view, wide)) = &self.index else {
                return false;
            };
            let Some((offset, length)) = view.range() else {
                return false;
            };
            let size = if *wide { 4 } else { 2 };
            if offset % size != 0
                || u64::from(count) * size > length
                || super::has_failed(view.buffer.id)
            {
                return false;
            }
            // Which vertices it reads is in the index data, and that may
            // be written again before the command buffer is submitted: the
            // largest index is asked of then, on a device that does not
            // bound the reads itself (#132).
            if let (Some(vertices), true) = (vertices, view.buffer.keeps_indices()) {
                read = Some((
                    IndexedRead {
                        buffer: Arc::clone(&view.buffer),
                        offset,
                        length: u64::from(count) * size,
                        wide: *wide,
                    },
                    vertices,
                ));
            }
            kept.push((view.buffer.id, view.buffer.clone()));
            Some(IndexBinding {
                buffer: view.buffer.id,
                offset,
                wide: *wide,
            })
        } else {
            None
        };

        let (mut uniforms, mut textures) = (Vec::new(), Vec::new());
        let mut unshown: Vec<Arc<Texture>> = Vec::new();
        for binding in &spec.bindings {
            // A binding both shaders read is bound through either.
            let slots = [
                binding.vertex.then_some((false, binding.binding)),
                binding.fragment.then_some((true, binding.binding)),
            ];
            let mut slots = slots.into_iter().flatten();
            if binding.texture {
                let own = slots
                    .clone()
                    .find_map(|slot| self.textures.get(&slot).cloned());
                let Some(bound) = own.or_else(|| {
                    slots.find_map(|slot| self.bound(None, |set| last(&set.textures, slot)))
                }) else {
                    // Nothing bound: zeros of the kind the shader samples,
                    // which the raster thread keeps (#158).
                    let zeros = match binding.view {
                        SamplerView::Texture2D => super::ZERO_TEXTURE,
                        SamplerView::Cube => super::ZERO_CUBE,
                        // No zeros of integers, which only a stencil
                        // texture is read as: refused (#161), where they
                        // were given float zeros, read as nothing defined.
                        // Nor of an array, which a sampler2DArray must be
                        // given: refused as it was (#121).
                        SamplerView::Stencil2D
                        | SamplerView::Texture2DArray
                        | SamplerView::Other => return false,
                    };
                    textures.push(TextureBinding {
                        binding: binding.binding,
                        texture: zeros,
                        sampler: ZERO_SAMPLER,
                    });
                    continue;
                };
                // Checked when it was bound, but for what only a draw
                // knows: a pass does not sample what it draws into, nor a
                // texture that holds nothing yet.
                if self.attached(bound.texture.id) || super::has_failed(bound.texture.id) {
                    return false;
                }
                // It must hold something by the time this is drawn: an
                // earlier pass of this command buffer draws into it
                // however it stores, or it is asked of at the submit,
                // whatever it holds now (#147). Sampled, emblema asks no
                // more of it than that.
                let drawn_before = self
                    .commands
                    .as_ref()
                    .is_some_and(|commands| commands.touched_before(bound.texture.id, self.place));
                if !drawn_before {
                    unshown.push(Arc::clone(&bound.texture));
                }
                textures.push(TextureBinding {
                    binding: binding.binding,
                    texture: bound.texture.id,
                    sampler: bound.sampler,
                });
                kept.push((bound.texture.id, bound.texture));
            } else {
                let own = slots
                    .clone()
                    .find_map(|slot| self.uniforms.get(&slot).cloned());
                let Some(bound) = own.or_else(|| {
                    slots.find_map(|slot| self.bound(None, |set| last(&set.uniforms, slot)))
                }) else {
                    // Nothing bound: the block reads zeros (#158).
                    if binding.bytes == 0 || binding.bytes > super::ZERO_UNIFORM_BYTES {
                        return false;
                    }
                    uniforms.push(UniformBinding {
                        binding: binding.binding,
                        buffer: super::ZERO_UNIFORMS,
                        offset: 0,
                        length: u64::from(binding.bytes),
                    });
                    continue;
                };
                if super::has_failed(bound.buffer.id) {
                    return false;
                }
                // What either shader reads must be bound: a block both
                // read was checked at the bind against the one it was
                // bound through. Past the block, nothing is given.
                // An empty block, which only a bundle that says so has, is
                // no range a device may be given.
                if bound.length < u64::from(binding.reads) || binding.bytes == 0 {
                    return false;
                }
                uniforms.push(UniformBinding {
                    binding: binding.binding,
                    buffer: bound.buffer.id,
                    offset: bound.offset,
                    length: bound.length.min(u64::from(binding.bytes)),
                });
                kept.push((bound.buffer.id, bound.buffer));
            }
        }

        let Some(((width, height), _)) = self.shape else {
            return false;
        };
        let viewport = match self.viewport {
            Some((_, false)) => return false,
            // Empty: nothing it draws lands anywhere.
            Some((viewport, true)) if viewport.width == 0.0 || viewport.height == 0.0 => {
                return true;
            }
            Some((viewport, true)) => viewport,
            None => Viewport {
                x: 0.0,
                y: height as f32,
                width: width as f32,
                height: -(height as f32),
                min_depth: 0.0,
                max_depth: 1.0,
            },
        };
        // As large and as far out as the device takes, and no more: what
        // it would refuse when the pass is drawn, with every other pass of
        // the command buffer, is refused here. The whole target too, where
        // none is set: a pass may draw into a texture larger than a
        // viewport is.
        let [widest, tallest] = device.max_viewport;
        let [least, greatest] = device.viewport_bounds;
        let (top, bottom) = (viewport.y + viewport.height, viewport.y);
        let edges = [viewport.x, viewport.x + viewport.width, top, bottom];
        if viewport.width > widest as f32
            || -viewport.height > tallest as f32
            || !edges.iter().all(|edge| (least..=greatest).contains(edge))
        {
            return false;
        }
        let scissor = match self.scissor {
            Some(None) => return false,
            Some(Some(scissor)) => Some(scissor),
            None => None,
        };

        let Some(commands) = &self.commands else {
            return false;
        };
        // One more state or kind of pass for the pipeline, unless it is the
        // last draw's: the device keeps a pipeline of its own for each, and
        // would refuse the one too many when the command buffer is drawn
        // (#145).
        let known = self.counted.as_ref().is_some_and(|(id, state)| {
            // The same state set again is a copy of it.
            *id == pipeline.id && (Arc::ptr_eq(state, &self.state) || *state == self.state)
        });
        let fresh = if known {
            None
        } else {
            let variant = variant(&self.class, &self.state);
            let most = device.max_pipeline_states as usize;
            match pipeline.count(&variant, most) {
                Some(fresh) => fresh.then_some(variant),
                None => {
                    eprintln!(
                        "fl-ui: Flutter GPU: a RenderPipeline has been drawn with {most} states \
                         and kinds of render pass, the most it may be"
                    );
                    return false;
                }
            }
        };
        let uncount = || {
            if let Some(variant) = &fresh {
                pipeline.uncount(variant);
            }
        };
        let taken = commands
            .draws
            .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |left| {
                left.checked_sub(1)
            });
        if taken.is_err() {
            uncount();
            eprintln!(
                "fl-ui: Flutter GPU: a command buffer holds {MAX_DRAWS} draws, the most it may; \
                 submit it"
            );
            return false;
        }
        // And of every command buffer's together: one dropped unsubmitted
        // is freed when the collector gets to it, which does not know how
        // much it holds.
        let most = commands.most_unsubmitted;
        let room =
            commands
                .unsubmitted
                .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |held| {
                    (held < most).then_some(held + 1)
                });
        if room.is_err() {
            uncount();
            commands.draws.fetch_add(1, Ordering::Relaxed);
            eprintln!(
                "fl-ui: Flutter GPU: {most} draws are recorded and not submitted, the most \
                 there may be; submit a command buffer, or let go of one"
            );
            return false;
        }
        for one in unshown {
            self.unshown.entry((one.id, None)).or_insert(one);
        }
        if let Some((read, vertices)) = read {
            // Each read once, with the fewest vertices any draw of it has:
            // a mesh drawn in every pass and frame is one read.
            self.indexed
                .entry(read)
                .and_modify(|fewest| *fewest = (*fewest).min(vertices))
                .or_insert(vertices);
        }
        self.kept
            .entry(pipeline.id)
            .or_insert_with(|| pipeline.clone() as Arc<dyn Any + Send + Sync>);
        for (id, what) in kept {
            self.kept.entry(id).or_insert(what);
        }
        self.draws.push(Draw {
            pipeline: pipeline.id,
            state: Arc::clone(&self.state),
            vertex_buffers,
            indices,
            uniforms,
            textures,
            viewport,
            scissor,
            stencil_reference: self.stencil_reference,
            count,
            instances,
        });
        self.counted = Some((pipeline.id, Arc::clone(&self.state)));
        true
    }

    /// Ends the recording and gives what was recorded, with what it names:
    /// the caller holds that until the pass has been sent.
    pub(super) fn close(&mut self) -> (Pass, Vec<Arc<dyn Any + Send + Sync>>) {
        self.closed = true;
        let pass = Pass {
            colors: std::mem::take(&mut self.colors),
            depth_stencil: self.depth.take(),
            draws: std::mem::take(&mut self.draws),
        };
        // No longer waiting to be submitted, whatever becomes of them.
        if let Some(commands) = &self.commands {
            commands.give_back(pass.draws.len());
        }
        self.unshown.clear();
        self.indexed.clear();
        self.pipeline = None;
        self.vertex = Default::default();
        self.index = None;
        self.uniforms.clear();
        self.textures.clear();
        self.sets = Default::default();
        (pass, self.kept.drain().map(|(_, what)| what).collect())
    }

    /// Whether the pass loads or samples a texture that holds nothing, or
    /// that the device has refused since: asked when its command buffer is
    /// submitted, by when whatever was to draw into it has been submitted
    /// or will not be in time, and of every texture no earlier pass of the
    /// command buffer draws into, since one that held something when the
    /// pass was recorded may hold it no longer (#147).
    pub(super) fn unshown(&self) -> bool {
        self.unshown.iter().any(|((id, at), texture)| {
            super::has_failed(*id)
                || match at {
                    Some((level, slice)) => !texture.holds(*level, *slice),
                    None => !texture.holds_something(),
                }
        })
    }

    /// Whether one of the pass's indexed draws may read a vertex its
    /// vertex buffers have not got: its largest index is past them, or is
    /// not known, where some of its index data was never written or is the
    /// device's to write, as it is in a buffer from an offset in `filled`
    /// on, which a copy earlier in the command buffer fills.
    ///
    /// Asked when the command buffer is submitted, and not when the draw is
    /// made: the pass draws with what the buffer holds at the submit, and
    /// an application may write its indices after it records the draw.
    /// Always false on a device that bounds the reads itself.
    pub(super) fn reads_past_its_vertices(&self, filled: &[(u64, u64)]) -> bool {
        self.indexed.iter().any(|(read, vertices)| {
            let end = read.offset + read.length;
            let device_s = filled
                .iter()
                .any(|(buffer, from)| *buffer == read.buffer.id && *from < end);
            let largest = read
                .buffer
                .largest_index(read.offset, read.length, read.wide);
            // A buffer the device refused, or a write to it: it does not
            // hold what is known of it.
            device_s
                || super::has_failed(read.buffer.id)
                || match largest {
                    Largest::Bounded => false,
                    Largest::Known(largest) => u64::from(largest) >= *vertices,
                    Largest::Unknown => true,
                }
        })
    }

    /// A pass for a test, with one indexed draw's read and nothing else.
    #[cfg(test)]
    pub(super) fn reading(buffer: &Arc<Buffer>, offset: u64, length: u64, vertices: u64) -> Self {
        let mut pass = Recording::default();
        pass.indexed.insert(
            IndexedRead {
                buffer: Arc::clone(buffer),
                offset,
                length,
                wide: false,
            },
            vertices,
        );
        pass
    }

    /// Whether the pass was begun, and so is one to send.
    pub(super) fn begun(&self) -> bool {
        self.shape.is_some()
    }
}

impl Drop for Recording {
    /// Let go of without being submitted: its draws wait no longer.
    fn drop(&mut self) {
        if let Some(commands) = &self.commands {
            commands.give_back(self.draws.len());
        }
    }
}

/// What is kept, as the texture it is, if it is one.
fn as_texture(kept: &Arc<dyn Any + Send + Sync>) -> Option<Arc<Texture>> {
    Arc::clone(kept).downcast::<Texture>().ok()
}

/// A texture's level and slice: what is written, and what a load or a
/// copy needs to have been.
pub(super) type Subresource = (u64, u32, u32);

/// The index data an indexed draw reads. Kept with how many vertices the
/// smallest of its vertex buffers holds: no index may be that or more.
struct IndexedRead {
    buffer: Arc<Buffer>,
    offset: u64,
    length: u64,
    wide: bool,
}

impl IndexedRead {
    fn key(&self) -> (u64, u64, u64, bool) {
        (self.buffer.id, self.offset, self.length, self.wide)
    }
}

impl PartialEq for IndexedRead {
    fn eq(&self, other: &Self) -> bool {
        self.key() == other.key()
    }
}

impl Eq for IndexedRead {}

impl std::hash::Hash for IndexedRead {
    fn hash<H: std::hash::Hasher>(&self, hasher: &mut H) {
        self.key().hash(hasher);
    }
}

/// A texture a pass loads or samples, by its id: at a level and slice for a
/// load, at any for sampling.
type Read = (u64, Option<(u32, u32)>);

/// What a pass leaves something in, as emblema counts it: an attachment
/// that is stored, at its level and slice; a resolve texture, at its base,
/// where its attachment resolves; and the depth and stencil attachment, if
/// either is stored. One stored as don't-care holds nothing after.
fn stored<'a>(
    colors: &'a [ColorTarget],
    depth: Option<&'a DepthTarget>,
) -> impl Iterator<Item = Subresource> + 'a {
    colors
        .iter()
        .flat_map(|c| {
            let stores = matches!(c.store, STORE | STORE_AND_MULTISAMPLE_RESOLVE);
            let resolves = matches!(c.store, MULTISAMPLE_RESOLVE | STORE_AND_MULTISAMPLE_RESOLVE);
            [
                stores.then_some((c.texture, c.level, c.slice)),
                c.resolve.filter(|_| resolves).map(|r| (r, 0, 0)),
            ]
        })
        .flatten()
        .chain(depth.and_then(|d| {
            (d.depth_store == STORE || d.stencil_store == STORE)
                .then_some((d.texture, d.level, d.slice))
        }))
}

/// What a pass draws into, resolve textures among them, however it
/// stores.
fn attachments<'a>(
    colors: &'a [ColorTarget],
    depth: Option<&'a DepthTarget>,
) -> impl Iterator<Item = u64> + 'a {
    colors
        .iter()
        .flat_map(|c| [Some(c.texture), c.resolve])
        .flatten()
        .chain(depth.map(|d| d.texture))
}

/// What steps leave something in: each level and slice they store or copy
/// into, and each texture they draw or copy into at all.
#[derive(Debug, Default)]
pub(super) struct Drawn {
    stored: std::collections::HashSet<Subresource>,
    touched: std::collections::HashSet<u64>,
}

/// What `steps` store into, draw into and copy into.
pub(super) fn drawn_by(steps: &[Step]) -> Drawn {
    let mut drawn = Drawn::default();
    for step in steps {
        match step {
            Step::Pass(pass) => {
                let depth = pass.depth_stencil.as_ref();
                drawn.stored.extend(stored(&pass.colors, depth));
                drawn.touched.extend(attachments(&pass.colors, depth));
            }
            Step::Copy(copy) => {
                drawn.stored.extend(copy.writes());
                drawn.touched.extend(copy.writes().map(|w| w.0));
            }
        }
    }
    drawn
}

/// A submission that was sent and that the device has not yet taken or
/// refused: what it is to leave something in, and the textures that is of,
/// for as long as each is anyone's.
struct Sent {
    drawn: Drawn,
    textures: HashMap<u64, std::sync::Weak<Texture>>,
}

/// Every such submission, by its token: no more than may be unfinished.
static SENT: Mutex<Option<HashMap<u64, Sent>>> = Mutex::new(None);
static NEXT_SENT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);

/// Says what `drawn` names is taken to hold something from now: for passes
/// and copies about to be sent to be carried out. `kept` is what they
/// name. The token is the submission's, for [`taken`] to be told what
/// became of it.
///
/// It is taken to hold it, and not known to: the device may yet refuse the
/// submission, whole, and then what it was to store holds what it held
/// (#147).
pub(super) fn now_drawn(drawn: Drawn, kept: &[Arc<dyn Any + Send + Sync>]) -> u64 {
    // `kept` names a texture once for each pass and copy: each once here.
    let textures: HashMap<u64, Arc<Texture>> = kept
        .iter()
        .filter_map(|k| Arc::clone(k).downcast::<Texture>().ok())
        .filter(|texture| drawn.touched.contains(&texture.id))
        .map(|texture| (texture.id, texture))
        .collect();
    let token = NEXT_SENT.fetch_add(1, Ordering::Relaxed);
    // Under the lock that what is taken back is: a submission refused
    // meanwhile takes back nothing this one is to store.
    let mut sent = SENT.lock().unwrap_or_else(|e| e.into_inner());
    for texture in textures.values() {
        texture.now_touched();
    }
    // What was stored, each once: not every level and slice a texture has,
    // which an array has thousands of.
    for &(id, level, slice) in &drawn.stored {
        if let Some(texture) = textures.get(&id) {
            texture.sent_to_hold(level, slice);
        }
    }
    let textures = textures
        .iter()
        .map(|(id, texture)| (*id, Arc::downgrade(texture)))
        .collect();
    sent.get_or_insert_with(HashMap::new)
        .insert(token, Sent { drawn, textures });
    token
}

/// Says what became of the submission `token` names: the device took it,
/// and what it stores is there or will be; or it did not, whole, and what
/// it was to store holds what it held. From the thread that carries
/// commands out, or from here for one that was not sent. A token that
/// names none, one already told of among them, is nothing.
pub(super) fn taken(token: u64, taken: bool) {
    let mut sent = SENT.lock().unwrap_or_else(|e| e.into_inner());
    let Some(all) = sent.as_mut() else {
        return;
    };
    let Some(Sent { drawn, textures }) = all.remove(&token) else {
        return;
    };
    // Each once, and let go of after the lock is: the last holder of one
    // lets it go on the device, which is not for under here.
    let textures: HashMap<u64, Arc<Texture>> = textures
        .iter()
        .filter_map(|(id, texture)| Some((*id, texture.upgrade()?)))
        .collect();
    let texture = |id: &u64| textures.get(id);
    if taken {
        for id in &drawn.touched {
            if let Some(texture) = texture(id) {
                texture.surely_touched();
            }
        }
        for (id, level, slice) in &drawn.stored {
            if let Some(texture) = texture(id) {
                texture.now_holds(*level, *slice);
            }
        }
        drop(sent);
        return;
    }
    // Not what another, sent and not yet told of, is to store or draw
    // into: that one's is still to come.
    for what in &drawn.stored {
        if all.values().any(|other| other.drawn.stored.contains(what)) {
            continue;
        }
        if let Some(texture) = texture(&what.0) {
            texture.not_stored(what.1, what.2);
        }
    }
    for id in &drawn.touched {
        if all.values().any(|other| other.drawn.touched.contains(id)) {
            continue;
        }
        if let Some(texture) = texture(id) {
            texture.not_touched();
        }
    }
    drop(sent);
}

/// Forgets every submission sent and not told of: nothing more is heard of
/// them, and their textures are an isolate's that is gone.
pub(super) fn forget_sent() {
    *SENT.lock().unwrap_or_else(|e| e.into_inner()) = None;
}

/// How many draws are recorded in passes not yet submitted, for a run to
/// report: none, once every command buffer is submitted or gone.
pub fn unsubmitted_draws() -> usize {
    UNSUBMITTED.load(Ordering::Relaxed)
}

/// The last thing a set bound to `slot`.
fn last<T: Clone>(bound: &[(Slot, T)], slot: Slot) -> Option<T> {
    bound
        .iter()
        .rev()
        .find(|(s, _)| *s == slot)
        .map(|(_, what)| what.clone())
}

/// The pass's peer: its recording, which its command buffer has too.
struct PassPeer(Arc<Mutex<Recording>>);

/// What `f` makes of the recording whose peer `raw` is.
///
/// # Safety
/// `raw` is the VM's pointer for a `RenderPass`.
unsafe fn with<R>(raw: *mut c_void, f: impl FnOnce(&mut Recording) -> R) -> Option<R> {
    // SAFETY: per this function's contract.
    let recording = unsafe { peer::with::<PassPeer, _>(raw, |pass| Arc::clone(&pass.0)) }?;
    let mut recording = recording.lock().unwrap_or_else(|e| e.into_inner());
    Some(f(&mut recording))
}

/// # Safety
/// The isolate is current with an API scope open.
unsafe fn answer(result: Option<Result<(), String>>) -> sys::Dart_Handle {
    // SAFETY: per this function's contract.
    unsafe {
        match result {
            Some(Ok(())) => args::null(),
            Some(Err(why)) => sys::Dart_NewStringFromUTF8(why.as_ptr(), why.len() as isize),
            None => {
                let why = "RenderPass: not a render pass, or not one of this isolate's.";
                sys::Dart_NewStringFromUTF8(why.as_ptr(), why.len() as isize)
            }
        }
    }
}

/// `Void Function(Handle)`.
#[no_mangle]
pub extern "C" fn InternalFlutterGpu_RenderPass_Initialize(wrapper: sys::Dart_Handle) {
    guard((), || {
        // Without a device on this thread nothing is made, and every other
        // native finds no pass.
        if super::device().is_err() {
            return;
        }
        let pass = PassPeer(Arc::new(Mutex::new(Recording::default())));
        // SAFETY: a Handle-parameter native: isolate current, scope open.
        if let Err(e) = unsafe { peer::attach(wrapper, pass, 0) } {
            eprintln!("fl-ui: RenderPass: {e}");
        }
    });
}

/// `Handle Function(Pointer<Void>, Pointer<Void>, Int, Int, Int, Float,
/// Float, Float, Float, Pointer<Void>, Handle, Int, Int)`: null, or why the
/// texture is no color attachment.
#[no_mangle]
#[allow(clippy::too_many_arguments)]
pub extern "C" fn InternalFlutterGpu_RenderPass_SetColorAttachment(
    pass: *mut c_void,
    _context: *mut c_void,
    color_attachment_index: c_int,
    load_action: c_int,
    store_action: c_int,
    clear_color_r: f32,
    clear_color_g: f32,
    clear_color_b: f32,
    clear_color_a: f32,
    texture: *mut c_void,
    resolve_texture: sys::Dart_Handle,
    mip_level: c_int,
    slice: c_int,
) -> sys::Dart_Handle {
    // SAFETY: a Handle-parameter native: isolate current, scope open, with
    // the VM's pointers for the receiver and the texture.
    guard(unsafe { args::null() }, || unsafe {
        let Some(texture) = super::texture::of(texture) else {
            return answer(Some(Err("ColorAttachment: not a texture.".to_owned())));
        };
        let resolve = if sys::Dart_IsNull(resolve_texture) {
            None
        } else {
            let Some(resolve) =
                peer::field(resolve_texture).and_then(|raw| super::texture::of(raw))
            else {
                return answer(Some(Err(
                    "ColorAttachment: the resolve texture is not a texture.".to_owned(),
                )));
            };
            Some(resolve)
        };
        let Ok(device) = super::device() else {
            return answer(None);
        };
        answer(with(pass, |recording| {
            recording.set_color(
                &device,
                i64::from(color_attachment_index),
                i64::from(load_action),
                i64::from(store_action),
                [clear_color_r, clear_color_g, clear_color_b, clear_color_a],
                &texture,
                resolve.as_ref(),
                i64::from(mip_level),
                i64::from(slice),
            )
        }))
    })
}

/// `Handle Function(Pointer<Void>, Int, Int, Float, Int, Int, Int,
/// Pointer<Void>, Int, Int)`.
#[no_mangle]
#[allow(clippy::too_many_arguments)]
pub extern "C" fn InternalFlutterGpu_RenderPass_SetDepthStencilAttachment(
    pass: *mut c_void,
    depth_load_action: c_int,
    depth_store_action: c_int,
    depth_clear_value: f32,
    stencil_load_action: c_int,
    stencil_store_action: c_int,
    stencil_clear_value: c_int,
    texture: *mut c_void,
    mip_level: c_int,
    slice: c_int,
) -> sys::Dart_Handle {
    // SAFETY: as `InternalFlutterGpu_RenderPass_SetColorAttachment`.
    guard(unsafe { args::null() }, || unsafe {
        let Some(texture) = super::texture::of(texture) else {
            return answer(Some(Err(
                "DepthStencilAttachment: not a texture.".to_owned()
            )));
        };
        let Ok(device) = super::device() else {
            return answer(None);
        };
        answer(with(pass, |recording| {
            recording.set_depth_stencil(
                &device,
                i64::from(depth_load_action),
                i64::from(depth_store_action),
                depth_clear_value,
                i64::from(stencil_load_action),
                i64::from(stencil_store_action),
                i64::from(stencil_clear_value),
                &texture,
                i64::from(mip_level),
                i64::from(slice),
            )
        }))
    })
}

/// `Handle Function(Pointer<Void>, Pointer<Void>)`: null, or why the pass
/// did not begin.
#[no_mangle]
pub extern "C" fn InternalFlutterGpu_RenderPass_Begin(
    pass: *mut c_void,
    command_buffer: *mut c_void,
) -> sys::Dart_Handle {
    // SAFETY: a Handle-result native: isolate current, scope open, with the
    // VM's pointers for the receiver and the command buffer.
    guard(unsafe { args::null() }, || unsafe {
        let Some(recording) = peer::with::<PassPeer, _>(pass, |pass| Arc::clone(&pass.0)) else {
            return answer(None);
        };
        answer(Some(super::command_buffer::begin(
            command_buffer,
            recording,
        )))
    })
}

/// Begins `recording` as a pass of a command buffer whose draws are counted
/// against `commands`.
pub(super) fn begin_recording(
    recording: &Mutex<Recording>,
    commands: Arc<Commands>,
) -> Result<(), String> {
    recording
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .begin(commands)
}

/// `Void Function(Pointer<Void>, Pointer<Void>)`.
#[no_mangle]
pub extern "C" fn InternalFlutterGpu_RenderPass_BindPipeline(
    pass: *mut c_void,
    pipeline: *mut c_void,
) {
    guard((), || {
        // SAFETY: the VM's pointers for the receiver and the pipeline.
        unsafe {
            let pipeline = super::pipeline::of(pipeline);
            with(pass, |recording| recording.pipeline = pipeline);
        }
    });
}

/// `Void Function(Pointer<Void>, Pointer<Void>, Int, Int, Int)`. A slot the
/// pass does not have is not bound, and a range that is not in the buffer
/// refuses the draw that would read it.
#[no_mangle]
pub extern "C" fn InternalFlutterGpu_RenderPass_BindVertexBufferDevice(
    pass: *mut c_void,
    buffer: *mut c_void,
    offset_in_bytes: c_int,
    length_in_bytes: c_int,
    slot: c_int,
) {
    guard((), || {
        let Some(slot) = usize::try_from(slot)
            .ok()
            .filter(|s| *s < VERTEX_BUFFER_SLOTS)
        else {
            return;
        };
        // SAFETY: the VM's pointers for the receiver and the buffer.
        unsafe {
            let view = super::buffer::of(buffer).map(|buffer| View {
                buffer,
                offset: i64::from(offset_in_bytes),
                length: i64::from(length_in_bytes),
            });
            with(pass, |recording| recording.vertex[slot] = view);
        }
    });
}

/// `Void Function(Pointer<Void>, Pointer<Void>, Int, Int, Int)`.
#[no_mangle]
pub extern "C" fn InternalFlutterGpu_RenderPass_BindIndexBufferDevice(
    pass: *mut c_void,
    buffer: *mut c_void,
    offset_in_bytes: c_int,
    length_in_bytes: c_int,
    index_type: c_int,
) {
    guard((), || {
        // SAFETY: the VM's pointers for the receiver and the buffer.
        unsafe {
            let bound = one_of(index_type, counts::INDEX_TYPE).and_then(|ty| {
                let view = View {
                    buffer: super::buffer::of(buffer)?,
                    offset: i64::from(offset_in_bytes),
                    length: i64::from(length_in_bytes),
                };
                Some((view, ty == 1))
            });
            with(pass, |recording| recording.index = bound);
        }
    });
}

/// `Bool Function(Pointer<Void>, Pointer<Void>, Int, Pointer<Void>, Int,
/// Int)`.
#[no_mangle]
pub extern "C" fn InternalFlutterGpu_RenderPass_BindUniformDeviceIndexed(
    pass: *mut c_void,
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
            let Some((slot, bound)) = uniform(
                &device,
                shader,
                uniform_struct_index,
                buffer,
                offset_in_bytes,
                length_in_bytes,
            ) else {
                return false;
            };
            with(pass, |recording| {
                recording.uniforms.insert(slot, bound);
            })
            .is_some()
        }
    })
}

/// `Bool Function(Pointer<Void>, Pointer<Void>, Int, Pointer<Void>, Int,
/// Int, Int, Int, Int, Int)`.
#[no_mangle]
#[allow(clippy::too_many_arguments)]
pub extern "C" fn InternalFlutterGpu_RenderPass_BindTextureIndexed(
    pass: *mut c_void,
    shader: *mut c_void,
    uniform_texture_index: c_int,
    texture_ptr: *mut c_void,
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
            let Some((slot, bound)) = texture(
                &device,
                shader,
                uniform_texture_index,
                texture_ptr,
                min_filter,
                mag_filter,
                mip_filter,
                width_address_mode,
                height_address_mode,
                max_anisotropy,
            ) else {
                return false;
            };
            with(pass, |recording| {
                recording.textures.insert(slot, bound);
            })
            .is_some()
        }
    })
}

/// `Void Function(Pointer<Void>, Pointer<Void>, Int)`.
#[no_mangle]
pub extern "C" fn InternalFlutterGpu_RenderPass_BindSet(
    pass: *mut c_void,
    binding_set: *mut c_void,
    slot: c_int,
) {
    guard((), || {
        let Some(slot) = usize::try_from(slot)
            .ok()
            .filter(|s| *s < BINDING_SET_SLOTS)
        else {
            return;
        };
        // SAFETY: the VM's pointers for the receiver and the set.
        unsafe {
            let set = super::binding_set::of(binding_set);
            with(pass, |recording| recording.sets[slot] = set);
        }
    });
}

/// `Void Function(Pointer<Void>)`.
#[no_mangle]
pub extern "C" fn InternalFlutterGpu_RenderPass_ClearBindings(pass: *mut c_void) {
    guard((), || {
        // SAFETY: the VM's pointer for the receiver.
        unsafe {
            with(pass, |recording| {
                recording.vertex = Default::default();
                recording.index = None;
                recording.uniforms.clear();
                recording.textures.clear();
                recording.sets = Default::default();
            });
        }
    });
}

/// `Void Function(Pointer<Void>, Int, Bool)`.
#[no_mangle]
pub extern "C" fn InternalFlutterGpu_RenderPass_SetColorBlendEnable(
    pass: *mut c_void,
    color_attachment_index: c_int,
    enable: bool,
) {
    guard((), || {
        // SAFETY: the VM's pointer for the receiver.
        unsafe {
            with(pass, |recording| {
                if let Some(blend) = recording.blend(color_attachment_index) {
                    blend.enabled = enable;
                }
            });
        }
    });
}

/// `Void Function(Pointer<Void>, Int, Int, Int, Int, Int, Int, Int)`. An
/// equation with a part that is none is not taken.
#[no_mangle]
#[allow(clippy::too_many_arguments)]
pub extern "C" fn InternalFlutterGpu_RenderPass_SetColorBlendEquation(
    pass: *mut c_void,
    color_attachment_index: c_int,
    color_blend_operation: c_int,
    source_color_blend_factor: c_int,
    destination_color_blend_factor: c_int,
    alpha_blend_operation: c_int,
    source_alpha_blend_factor: c_int,
    destination_alpha_blend_factor: c_int,
) {
    guard((), || {
        let (Some(color_operation), Some(alpha_operation)) = (
            one_of(color_blend_operation, counts::BLEND_OPERATION),
            one_of(alpha_blend_operation, counts::BLEND_OPERATION),
        ) else {
            return;
        };
        let factor = |index| one_of(index, counts::BLEND_FACTOR);
        let (
            Some(source_color),
            Some(destination_color),
            Some(source_alpha),
            Some(destination_alpha),
        ) = (
            factor(source_color_blend_factor),
            factor(destination_color_blend_factor),
            factor(source_alpha_blend_factor),
            factor(destination_alpha_blend_factor),
        )
        else {
            return;
        };
        // SAFETY: the VM's pointer for the receiver.
        unsafe {
            with(pass, |recording| {
                if let Some(blend) = recording.blend(color_attachment_index) {
                    *blend = Blend {
                        enabled: blend.enabled,
                        color_operation,
                        source_color,
                        destination_color,
                        alpha_operation,
                        source_alpha,
                        destination_alpha,
                    };
                }
            });
        }
    });
}

/// `Void Function(Pointer<Void>, Bool)`.
#[no_mangle]
pub extern "C" fn InternalFlutterGpu_RenderPass_SetDepthWriteEnable(
    pass: *mut c_void,
    enable: bool,
) {
    guard((), || {
        // SAFETY: the VM's pointer for the receiver.
        unsafe {
            with(pass, |recording| recording.state().depth_write = enable);
        }
    });
}

/// Sets one index of the pass's state, if it is one of `count`.
fn set_index(pass: *mut c_void, index: c_int, count: u32, set: impl FnOnce(&mut DrawState, u32)) {
    guard((), || {
        let Some(index) = one_of(index, count) else {
            return;
        };
        // SAFETY: `pass` is the VM's pointer for the receiver, as every
        // caller's is.
        unsafe {
            with(pass, |recording| set(recording.state(), index));
        }
    });
}

/// `Void Function(Pointer<Void>, Int)`.
#[no_mangle]
pub extern "C" fn InternalFlutterGpu_RenderPass_SetDepthCompareOperation(
    pass: *mut c_void,
    compare_operation: c_int,
) {
    set_index(pass, compare_operation, counts::COMPARE_FUNCTION, |s, i| {
        s.depth_compare = i;
    });
}

/// `Void Function(Pointer<Void>, Int)`.
#[no_mangle]
pub extern "C" fn InternalFlutterGpu_RenderPass_SetStencilReference(
    pass: *mut c_void,
    stencil_reference: c_int,
) {
    guard((), || {
        // SAFETY: the VM's pointer for the receiver.
        unsafe {
            // Its bits, as the engine takes them.
            with(pass, |recording| {
                recording.stencil_reference = stencil_reference as u32;
            });
        }
    });
}

/// `Void Function(Pointer<Void>, Int, Int, Int, Int, Int, Int, Int)`: for
/// both faces, the front or the back, at `StencilFace`'s index. A
/// configuration with a part that is none is not taken.
#[no_mangle]
#[allow(clippy::too_many_arguments)]
pub extern "C" fn InternalFlutterGpu_RenderPass_SetStencilConfig(
    pass: *mut c_void,
    stencil_compare_operation: c_int,
    stencil_fail_operation: c_int,
    depth_fail_operation: c_int,
    depth_stencil_pass_operation: c_int,
    read_mask: c_int,
    write_mask: c_int,
    target_face: c_int,
) {
    guard((), || {
        let operation = |index| one_of(index, counts::STENCIL_OPERATION);
        let (Some(compare), Some(stencil_failure), Some(depth_failure), Some(depth_stencil_pass)) = (
            one_of(stencil_compare_operation, counts::COMPARE_FUNCTION),
            operation(stencil_fail_operation),
            operation(depth_fail_operation),
            operation(depth_stencil_pass_operation),
        ) else {
            return;
        };
        let face = StencilFace {
            compare,
            stencil_failure,
            depth_failure,
            depth_stencil_pass,
            read_mask: read_mask as u32,
            write_mask: write_mask as u32,
        };
        // SAFETY: the VM's pointer for the receiver.
        unsafe {
            with(pass, |recording| {
                let state = recording.state();
                // 0 both, 1 front, 2 back; no other is a face.
                if matches!(target_face, 0 | 1) {
                    state.stencil_front = face;
                }
                if matches!(target_face, 0 | 2) {
                    state.stencil_back = face;
                }
            });
        }
    });
}

/// `Void Function(Pointer<Void>, Int, Int, Int, Int)`.
#[no_mangle]
pub extern "C" fn InternalFlutterGpu_RenderPass_SetScissor(
    pass: *mut c_void,
    x: c_int,
    y: c_int,
    width: c_int,
    height: c_int,
) {
    guard((), || {
        // SAFETY: the VM's pointer for the receiver.
        unsafe {
            with(pass, |recording| {
                recording.set_scissor(
                    i64::from(x),
                    i64::from(y),
                    i64::from(width),
                    i64::from(height),
                );
            });
        }
    });
}

/// `Void Function(Pointer<Void>, Int, Int, Int, Int, Float, Float)`.
#[no_mangle]
pub extern "C" fn InternalFlutterGpu_RenderPass_SetViewport(
    pass: *mut c_void,
    x: c_int,
    y: c_int,
    width: c_int,
    height: c_int,
    z_near: f32,
    z_far: f32,
) {
    guard((), || {
        // SAFETY: the VM's pointer for the receiver.
        unsafe {
            with(pass, |recording| {
                recording.set_viewport(
                    i64::from(x),
                    i64::from(y),
                    i64::from(width),
                    i64::from(height),
                    z_near,
                    z_far,
                );
            });
        }
    });
}

/// `Void Function(Pointer<Void>, Int)`.
#[no_mangle]
pub extern "C" fn InternalFlutterGpu_RenderPass_SetCullMode(pass: *mut c_void, cull_mode: c_int) {
    set_index(pass, cull_mode, counts::CULL_MODE, |s, i| s.cull_mode = i);
}

/// `Void Function(Pointer<Void>, Int)`.
#[no_mangle]
pub extern "C" fn InternalFlutterGpu_RenderPass_SetPrimitiveType(
    pass: *mut c_void,
    primitive_type: c_int,
) {
    set_index(pass, primitive_type, counts::PRIMITIVE_TYPE, |s, i| {
        s.primitive = i;
    });
}

/// `Void Function(Pointer<Void>, Int)`.
#[no_mangle]
pub extern "C" fn InternalFlutterGpu_RenderPass_SetWindingOrder(
    pass: *mut c_void,
    winding_order: c_int,
) {
    set_index(pass, winding_order, counts::WINDING_ORDER, |s, i| {
        s.winding = i;
    });
}

/// `Void Function(Pointer<Void>, Int)`.
#[no_mangle]
pub extern "C" fn InternalFlutterGpu_RenderPass_SetPolygonMode(
    pass: *mut c_void,
    polygon_mode: c_int,
) {
    set_index(pass, polygon_mode, counts::POLYGON_MODE, |s, i| {
        s.polygon_mode = i;
    });
}

fn draw(pass: *mut c_void, count: c_int, instances: c_int, indexed: bool) -> bool {
    guard(false, || {
        let Ok(device) = super::device() else {
            return false;
        };
        // SAFETY: `pass` is the VM's pointer for the receiver, as both
        // callers' is.
        unsafe {
            with(pass, |recording| {
                recording.draw(&device, i64::from(count), i64::from(instances), indexed)
            })
        }
        .unwrap_or(false)
    })
}

/// `Bool Function(Pointer<Void>, Int, Int)`.
#[no_mangle]
pub extern "C" fn InternalFlutterGpu_RenderPass_Draw(
    pass: *mut c_void,
    vertex_count: c_int,
    instance_count: c_int,
) -> bool {
    draw(pass, vertex_count, instance_count, false)
}

/// `Bool Function(Pointer<Void>, Int, Int)`.
#[no_mangle]
pub extern "C" fn InternalFlutterGpu_RenderPass_DrawIndexed(
    pass: *mut c_void,
    index_count: c_int,
    instance_count: c_int,
) -> bool {
    draw(pass, index_count, instance_count, true)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gpu::pipeline::tests::spec;
    use crate::gpu::texture::{Kind as TextureKind, TextureSpec};
    use crate::gpu::{Masks, StencilMasks};

    const T: u64 = crate::gpu::TEST_IDS;
    const RGBA: u32 = 4;
    const D32S8: u32 = 13;

    fn device() -> GpuDevice {
        crate::gpu::texture::tests::device()
    }

    fn texture_spec(format: u32) -> TextureSpec {
        TextureSpec {
            storage: Storage::DevicePrivate,
            format,
            width: 64,
            height: 32,
            samples: 1,
            kind: TextureKind::Texture2D,
            render_target: true,
            shader_read: format == RGBA,
            mip_levels: 1,
            zeroed: false,
        }
    }

    fn color(id: u64) -> Arc<Texture> {
        Texture::of_spec(id, texture_spec(RGBA))
    }

    fn depth(id: u64) -> Arc<Texture> {
        Texture::of_spec(id, texture_spec(D32S8))
    }

    /// A pass over one color attachment, begun, with the test pipeline
    /// bound and everything it reads: twenty bytes a vertex in slot 0, a
    /// block for each shader and the fragment shader's texture.
    fn ready() -> Recording {
        let mut pass = Recording::default();
        pass.set_color(&device(), 0, 2, 1, [0.0; 4], &color(1), None, 0, 0)
            .unwrap();
        pass.begin(Commands::with_room_for(MAX_DRAWS)).unwrap();
        pass.pipeline = Some(Pipeline::of_spec(spec()));
        pass.vertex[0] = Some(View {
            buffer: Buffer::of_size(10, 60),
            offset: 0,
            length: 60,
        });
        let block = BoundUniform {
            buffer: Buffer::of_size(11, 256),
            offset: 0,
            length: 64,
        };
        pass.uniforms.insert((false, 0), block.clone());
        pass.uniforms.insert((true, 64), block);
        let written = color(2);
        written.now_holds_something();
        pass.textures.insert(
            (true, 65),
            BoundTexture {
                texture: written,
                sampler: sampler(0, 0, 0, 0, 0, 1).unwrap(),
            },
        );
        pass
    }

    /// A block is bound with at least what its members take, and kept as
    /// bound up to the device's longest range; the draw gives no more of it
    /// than the block (`a_shared_block_is_bound_with_what_either_reads`). A
    /// shader reads neither past what is bound nor past its block.
    #[test]
    fn a_block_is_given_what_it_reads() {
        use crate::gpu::bundle::{Block, Member};
        let member = |offset, bytes| Member {
            name: String::new(),
            offset,
            bytes,
        };
        // As impellerc lays `FrameInfo` out: a matrix and a color, 80
        // bytes, in a block of 128.
        let block = Block {
            name: "FrameInfo".to_owned(),
            set: 0,
            binding: 0,
            bytes: 128,
            members: vec![member(0, 64), member(64, 16)],
        };
        assert_eq!(block_range(&block, 79, u32::MAX), None);
        assert_eq!(block_range(&block, 80, u32::MAX), Some(80));
        assert_eq!(block_range(&block, 128, u32::MAX), Some(128));
        assert_eq!(
            block_range(&block, 1 << 20, u32::MAX),
            Some(1 << 20),
            "kept whole, and trimmed to the block at the draw"
        );
        // A member said to end past the block, or past any number: the
        // block is what its members take, and never less.
        let long = Block {
            members: vec![member(120, 16), member(u32::MAX, 8)],
            ..block.clone()
        };
        assert_eq!(block_range(&long, 128, u32::MAX), None);
        assert_eq!(block_range(&long, 136, u32::MAX), Some(136));
        // The device binds no more than its longest range. Past a block's
        // members that trims its padding; a block whose members are longer
        // than that is one the device cannot be given.
        assert_eq!(block_range(&block, 128, 128), Some(128));
        assert_eq!(block_range(&block, 128, 127), Some(127));
        assert_eq!(block_range(&block, 1 << 20, 100), Some(100));
        assert_eq!(block_range(&block, 80, 100), Some(80));
        assert_eq!(block_range(&block, 128, 80), Some(80));
        assert_eq!(block_range(&block, 128, 79), None);
        assert_eq!(block_range(&block, 1 << 20, 0), None);
        let bare = Block {
            members: Vec::new(),
            ..block
        };
        assert_eq!(block_range(&bare, 127, u32::MAX), None);
        assert_eq!(block_range(&bare, 128, u32::MAX), Some(128));
    }

    /// A buffer read once an instance bounds a draw by its instances, not
    /// its vertices, indexed or not: the test pipeline's slot holds three
    /// elements of twenty bytes.
    #[test]
    fn a_buffer_read_once_an_instance_bounds_the_instances() {
        let instanced = || {
            let mut pass = ready();
            pass.pipeline = Some(Pipeline::of_spec(crate::gpu::PipelineSpec {
                instanced: vec![true],
                ..spec()
            }));
            pass
        };
        let mut pass = instanced();
        assert!(
            pass.draw(&device(), 600, 3, false),
            "vertices past its three"
        );
        assert_eq!((pass.draws[0].count, pass.draws[0].instances), (600, 3));
        assert!(!pass.draw(&device(), 3, 4, false), "a fourth instance");

        let mut pass = instanced();
        pass.index = Some((
            View {
                buffer: Buffer::of_size(12, 64),
                offset: 0,
                length: 64,
            },
            false,
        ));
        assert!(pass.draw(&device(), 6, 3, true));
        assert!(
            !pass.draw(&device(), 6, 4, true),
            "indexed, a fourth instance"
        );

        // A spec without a step for each slot is refused, not drawn with
        // its extra slots unchecked.
        let mut pass = ready();
        pass.pipeline = Some(Pipeline::of_spec(crate::gpu::PipelineSpec {
            instanced: Vec::new(),
            ..spec()
        }));
        assert!(!pass.draw(&device(), 3, 1, false));

        // Read once a vertex, the same buffer bounds the vertices.
        let mut pass = ready();
        assert!(pass.draw(&device(), 3, 100, false));
        assert!(!pass.draw(&device(), 4, 1, false));
    }

    /// A draw is everything the pass had when it was made: the pipeline's
    /// buffers and bindings by id, the state, and a viewport over the whole
    /// target turned the way up Vulkan needs.
    #[test]
    fn a_draw_is_recorded_whole() {
        let mut pass = ready();
        assert!(pass.draw(&device(), 3, 1, false));
        let draw = &pass.draws[0];
        assert_eq!(
            draw.vertex_buffers,
            [VertexBinding {
                slot: 0,
                buffer: T + 10,
                offset: 0
            }]
        );
        assert_eq!(draw.indices, None);
        assert_eq!(
            draw.uniforms.iter().map(|u| u.binding).collect::<Vec<_>>(),
            [0, 64]
        );
        assert_eq!(
            (draw.textures[0].binding, draw.textures[0].texture),
            (65, T + 2)
        );
        assert_eq!(
            draw.viewport,
            Viewport {
                x: 0.0,
                y: 32.0,
                width: 64.0,
                height: -32.0,
                min_depth: 0.0,
                max_depth: 1.0
            }
        );
        assert_eq!((draw.count, draw.instances), (3, 1));
        // One blend entry for the pass's one color attachment, as it starts.
        assert_eq!(
            *draw.state,
            DrawState {
                blend: vec![Blend::default()],
                ..DrawState::default()
            }
        );

        // State set afterwards is the next draw's, and not this one's.
        pass.state().cull_mode = 2;
        pass.set_viewport(8, 4, 16, 8, 0.25, 0.75);
        pass.set_scissor(1, 2, 3, 4);
        pass.stencil_reference = 7;
        assert!(pass.draw(&device(), 3, 2, false));
        assert_eq!(pass.draws[0].state.cull_mode, 0);
        let draw = &pass.draws[1];
        assert_eq!(draw.state.cull_mode, 2);
        assert_eq!(
            draw.viewport,
            Viewport {
                x: 8.0,
                y: 12.0,
                width: 16.0,
                height: -8.0,
                min_depth: 0.25,
                max_depth: 0.75
            }
        );
        assert_eq!(
            draw.scissor,
            Some(Scissor {
                x: 1,
                y: 2,
                width: 3,
                height: 4
            })
        );
        assert_eq!((draw.stencil_reference, draw.instances), (7, 2));

        // Everything it names is kept until the pass is closed: the
        // attachment, the pipeline, two buffers and the texture.
        let (closed, kept) = pass.close();
        assert_eq!(closed.draws.len(), 2);
        assert_eq!(kept.len(), 5);
        assert!(!pass.draw(&device(), 3, 1, false), "closed");
    }

    /// With no viewport set a draw lands on the whole target, which is held
    /// to what the device takes of a viewport as one that is set is.
    #[test]
    fn the_whole_target_is_a_viewport_the_device_takes() {
        let small = GpuDevice {
            max_viewport: [32, 32],
            ..device()
        };
        // The test target is 64 by 32.
        let mut pass = ready();
        assert!(!pass.draw(&small, 3, 1, false), "64 wide, of 32");
        pass.set_viewport(0, 0, 32, 32, 0.0, 1.0);
        assert!(pass.draw(&small, 3, 1, false));
        assert!(ready().draw(&device(), 3, 1, false));
    }

    /// A draw of nothing is one and records nothing; so is one into an
    /// empty viewport.
    #[test]
    fn a_draw_of_nothing_records_nothing() {
        let mut pass = ready();
        assert!(pass.draw(&device(), 0, 1, false));
        assert!(pass.draw(&device(), 3, 0, false));
        pass.set_viewport(0, 0, 0, 8, 0.0, 1.0);
        assert!(pass.draw(&device(), 3, 1, false));
        assert!(pass.draws.is_empty());
    }

    /// A draw that needs what the pass has not got, or reads past what it
    /// was given, is refused and nothing is recorded.
    #[test]
    fn a_draw_that_cannot_be_made_is_refused() {
        let refused = |what: &str, change: &dyn Fn(&mut Recording), count: i64, indexed: bool| {
            let mut pass = ready();
            change(&mut pass);
            assert!(!pass.draw(&device(), count, 1, indexed), "{what}");
            assert!(pass.draws.is_empty(), "{what}");
        };
        refused("a count below zero", &|_| {}, -3, false);
        refused("no pipeline", &|p| p.pipeline = None, 3, false);
        refused("no vertex buffer", &|p| p.vertex[0] = None, 3, false);
        refused("four vertices of three", &|_| {}, 4, false);
        refused(
            "a count past any buffer",
            &|_| {},
            i64::from(i32::MAX),
            false,
        );
        refused(
            "a view past its buffer",
            &|p| p.vertex[0].as_mut().unwrap().length = 61,
            3,
            false,
        );
        refused(
            "a view from below zero",
            &|p| p.vertex[0].as_mut().unwrap().offset = -20,
            1,
            false,
        );
        refused("no index buffer", &|_| {}, 3, true);
        let indices = |offset, length, wide| {
            move |p: &mut Recording| {
                p.index = Some((
                    View {
                        buffer: Buffer::of_size(12, 12),
                        offset,
                        length,
                    },
                    wide,
                ));
            }
        };
        refused("seven indices of six", &indices(0, 12, false), 7, true);
        refused("four wide indices of three", &indices(0, 12, true), 4, true);
        refused("indices from an odd byte", &indices(1, 6, false), 3, true);
        refused(
            "a texture the pass draws into",
            &|p| {
                p.textures.insert(
                    (true, 65),
                    BoundTexture {
                        texture: color(1),
                        sampler: sampler(0, 0, 0, 0, 0, 1).unwrap(),
                    },
                );
            },
            3,
            false,
        );
        // The test device places a viewport's edges from -8192 to 8191
        // and takes one 4096 on a side.
        refused(
            "a viewport placed further out than the device places one",
            &|p| p.set_viewport(8184, 0, 8, 8, 0.0, 1.0),
            3,
            false,
        );
        refused(
            "a viewport wider than the device takes",
            &|p| p.set_viewport(0, 0, 4097, 8, 0.0, 1.0),
            3,
            false,
        );
        refused(
            "a viewport taller than the device takes",
            &|p| p.set_viewport(0, 0, 8, 4097, 0.0, 1.0),
            3,
            false,
        );
        refused(
            "a viewport from further left than the device places one",
            &|p| p.set_viewport(-8193, 0, 8, 8, 0.0, 1.0),
            3,
            false,
        );
        refused(
            "a viewport from further up than the device places one",
            &|p| p.set_viewport(0, -8193, 8, 8, 0.0, 1.0),
            3,
            false,
        );
        // And at each of those, it is one.
        for (x, y, width, height) in [
            (8183, 0, 8, 8),
            (0, 0, 4096, 8),
            (0, 4095, 8, 4096),
            (-8192, -8192, 8, 8),
        ] {
            let mut pass = ready();
            pass.set_viewport(x, y, width, height, 0.0, 1.0);
            assert!(
                pass.draw(&device(), 3, 1, false),
                "{x} {y} {width} {height}"
            );
        }
        refused(
            "a viewport of negative width",
            &|p| p.set_viewport(0, 0, -8, 8, 0.0, 1.0),
            3,
            false,
        );
        refused(
            "a depth range past one",
            &|p| p.set_viewport(0, 0, 8, 8, 0.0, 1.5),
            3,
            false,
        );
        refused(
            "a depth range that is not a number",
            &|p| p.set_viewport(0, 0, 8, 8, f32::NAN, 1.0),
            3,
            false,
        );
        refused(
            "a scissor from below zero",
            &|p| p.set_scissor(-1, 0, 8, 8),
            3,
            false,
        );

        // Lines, on a device that fills only.
        let mut pass = ready();
        pass.state().polygon_mode = LINE;
        assert!(pass.draw(&device(), 3, 1, false));
        let fills = GpuDevice {
            polygon_lines: false,
            ..device()
        };
        assert!(!pass.draw(&fills, 3, 1, false));
    }

    /// Indices bound, an indexed draw reads them and as many vertices as
    /// they say, so the vertex count is not held to the buffer here.
    #[test]
    fn an_indexed_draw_reads_its_indices() {
        let mut pass = ready();
        pass.index = Some((
            View {
                buffer: Buffer::of_size(12, 64),
                offset: 4,
                length: 12,
            },
            false,
        ));
        assert!(pass.draw(&device(), 6, 1, true));
        assert_eq!(
            pass.draws[0].indices,
            Some(IndexBinding {
                buffer: T + 12,
                offset: 4,
                wide: false
            })
        );
    }

    /// A uniform block or a texture nothing is bound to reads zeros the
    /// raster thread keeps, as the stock engine draws with it unbound:
    /// a block of its own size, a 1x1 texture of the kind the shader
    /// samples. What is neither a 2D texture nor a cube, and a block larger
    /// than the zeros, is still refused (#158).
    #[test]
    fn what_is_left_unbound_reads_zeros() {
        use crate::gpu::bundle::View as Sampled;
        use crate::gpu::pipeline::tests::{fragment, vertex};
        use crate::gpu::{ZERO_CUBE, ZERO_TEXTURE, ZERO_UNIFORMS, ZERO_UNIFORM_BYTES};

        let mut pass = ready();
        pass.uniforms.clear();
        pass.textures.clear();
        assert!(pass.draw(&device(), 3, 1, false));
        let draw = &pass.draws[0];
        let mut uniforms: Vec<_> = draw
            .uniforms
            .iter()
            .map(|u| (u.binding, u.buffer, u.offset, u.length))
            .collect();
        uniforms.sort_unstable();
        assert_eq!(
            uniforms,
            [(0, ZERO_UNIFORMS, 0, 64), (64, ZERO_UNIFORMS, 0, 16)],
            "each block its own size"
        );
        assert_eq!(draw.textures.len(), 1);
        assert_eq!(
            (draw.textures[0].binding, draw.textures[0].texture),
            (65, ZERO_TEXTURE)
        );

        let with = |view: Sampled, bytes: u32| {
            let mut shader = fragment();
            shader.textures[0].view = view;
            shader.blocks[0].bytes = bytes;
            let spec = crate::gpu::pipeline::tests::describe_for_test(vertex(), shader);
            let mut pass = ready();
            pass.pipeline = Some(Pipeline::of_spec(spec));
            pass.uniforms.remove(&(true, 64));
            pass.textures.clear();
            let drawn = pass.draw(&device(), 3, 1, false);
            (drawn, pass)
        };
        let (drawn, pass) = with(Sampled::Cube, 16);
        assert!(drawn);
        assert_eq!(pass.draws[0].textures[0].texture, ZERO_CUBE);
        assert!(!with(Sampled::Other, 16).0, "a kind with no zeros");
        assert!(!with(Sampled::Stencil2D, 16).0, "no zeros of integers");
        assert!(!with(Sampled::Texture2DArray, 16).0, "no zeros of an array");
        assert!(with(Sampled::Texture2D, ZERO_UNIFORM_BYTES).0);
        assert!(
            !with(Sampled::Texture2D, ZERO_UNIFORM_BYTES + 16).0,
            "a block larger than the zeros"
        );
    }

    /// A block both shaders read is drawn with what either reads bound, and
    /// is given no more than the larger of the two blocks: bound through
    /// either shader, padded or not (#158).
    #[test]
    fn a_shared_block_is_bound_with_what_either_reads() {
        use crate::gpu::bundle::Member;
        use crate::gpu::pipeline::tests::{describe_for_test, fragment, vertex};

        // As impellerc lays `FrameInfo` out in the vertex shader, 80 bytes
        // of members in a block of 128; the fragment's block at the same
        // binding, 16.
        let mut big = vertex();
        big.blocks[0].bytes = 128;
        big.blocks[0].members = vec![
            Member {
                name: "mvp".to_owned(),
                offset: 0,
                bytes: 64,
            },
            Member {
                name: "color".to_owned(),
                offset: 64,
                bytes: 16,
            },
        ];
        let mut small = fragment();
        small.blocks[0].binding = 0;
        let spec = describe_for_test(big, small);
        let shared = spec.bindings.iter().find(|b| b.binding == 0).unwrap();
        assert_eq!((shared.reads, shared.bytes), (80, 128));
        let drawn = |fragment_slot: bool, length| {
            let mut pass = ready();
            pass.pipeline = Some(Pipeline::of_spec(spec.clone()));
            pass.uniforms.clear();
            pass.uniforms.insert(
                (fragment_slot, 0),
                BoundUniform {
                    buffer: Buffer::of_size(40, 1 << 20),
                    offset: 0,
                    length,
                },
            );
            pass.draw(&device(), 3, 1, false).then(|| {
                pass.draws[0]
                    .uniforms
                    .iter()
                    .find(|u| u.binding == 0)
                    .unwrap()
                    .length
            })
        };
        // The members, and not the padding, must be bound.
        assert_eq!(drawn(false, 80), Some(80));
        assert_eq!(drawn(false, 79), None);
        // Through the smaller shader's slot: what the larger reads.
        assert_eq!(drawn(true, 16), None, "the fragment's 16 of 80 read");
        assert_eq!(drawn(true, 80), Some(80));
        // More than either block is given as the larger block.
        assert_eq!(drawn(true, 1 << 20), Some(128));
        assert_eq!(drawn(false, 1 << 20), Some(128));
    }

    /// A binding set gives a pass what the pass itself has not bound, the
    /// later set over the earlier, and the pass's own binding over both.
    #[test]
    fn a_binding_set_binds_what_the_pass_has_not() {
        let block = |id| BoundUniform {
            buffer: Buffer::of_size(id, 64),
            offset: 0,
            length: 64,
        };
        let set = |id| {
            Arc::new(Mutex::new(Bindings {
                uniforms: vec![((false, 0), block(id))],
                textures: Vec::new(),
            }))
        };
        let mut pass = ready();
        pass.uniforms.remove(&(false, 0));
        // Nothing bound reads zeros (#158).
        assert!(pass.draw(&device(), 3, 1, false));
        pass.sets[0] = Some(set(20));
        assert!(pass.draw(&device(), 3, 1, false));
        pass.sets[2] = Some(set(22));
        assert!(pass.draw(&device(), 3, 1, false));
        pass.uniforms.insert((false, 0), block(30));
        assert!(pass.draw(&device(), 3, 1, false));
        let vertex_block = |draw: &Draw| {
            draw.uniforms
                .iter()
                .find(|u| u.binding == 0)
                .unwrap()
                .buffer
        };
        assert_eq!(
            pass.draws.iter().map(vertex_block).collect::<Vec<_>>(),
            [crate::gpu::ZERO_UNIFORMS, T + 20, T + 22, T + 30]
        );
    }

    /// A counter of this test's own, so that what other tests record is
    /// not in it.
    fn counted(most: usize) -> (Arc<Commands>, &'static AtomicUsize) {
        let counter: &'static AtomicUsize = Box::leak(Box::new(AtomicUsize::new(0)));
        (Commands::counting(MAX_DRAWS, counter, most), counter)
    }

    /// Draws recorded and not submitted are counted, in every command
    /// buffer together, and are no longer once their pass is submitted or
    /// let go of; and past the most there may be, a draw is refused and
    /// takes nothing of its command buffer's own count.
    #[test]
    fn draws_wait_until_their_pass_is_submitted_or_gone() {
        let (commands, waiting) = counted(7);
        let on = |commands: &Arc<Commands>| {
            let mut pass = ready();
            pass.commands = Some(Arc::clone(commands));
            pass
        };
        let (mut submitted, mut dropped) = (on(&commands), on(&commands));
        for _ in 0..3 {
            assert!(submitted.draw(&device(), 3, 1, false));
            assert!(dropped.draw(&device(), 3, 1, false));
        }
        assert_eq!(waiting.load(Ordering::Relaxed), 6);
        assert!(submitted.draw(&device(), 3, 1, false));
        let left = commands.draws.load(Ordering::Relaxed);
        assert!(!dropped.draw(&device(), 3, 1, false), "an eighth");
        assert_eq!(waiting.load(Ordering::Relaxed), 7);
        assert_eq!(commands.draws.load(Ordering::Relaxed), left);

        let (pass, _kept) = submitted.close();
        assert_eq!(pass.draws.len(), 4);
        assert_eq!(waiting.load(Ordering::Relaxed), 3);
        drop(submitted);
        assert_eq!(waiting.load(Ordering::Relaxed), 3, "given back once");
        drop(dropped);
        assert_eq!(waiting.load(Ordering::Relaxed), 0);
        // And never below none, whatever is given back.
        commands.give_back(5);
        assert_eq!(waiting.load(Ordering::Relaxed), 0);
    }

    /// What a pass loads or samples must hold something by the time it is
    /// drawn. An earlier pass of its own command buffer that draws into it
    /// is enough at once; anything else is asked of again at the submit,
    /// so that a pass may be recorded before the command buffer it waits
    /// on is submitted.
    #[test]
    fn what_a_pass_reads_must_hold_something_by_the_submit() {
        let target = |id| {
            let mut pass = Recording::default();
            pass.set_color(&device(), 0, 2, 1, [0.0; 4], &color(id), None, 0, 0)
                .unwrap();
            pass
        };
        let loading = |texture: &Arc<Texture>, second: Option<&Arc<Texture>>| {
            let mut pass = Recording::default();
            pass.set_color(&device(), 0, LOAD as i64, 1, [0.0; 4], texture, None, 0, 0)
                .unwrap();
            if let Some(second) = second {
                pass.set_color(&device(), 1, LOAD as i64, 1, [0.0; 4], second, None, 0, 0)
                    .unwrap();
            }
            pass
        };
        let sampling = |pass: &mut Recording, texture: &Arc<Texture>| {
            pass.pipeline = Some(Pipeline::of_spec(spec()));
            pass.vertex[0] = Some(View {
                buffer: Buffer::of_size(10, 60),
                offset: 0,
                length: 60,
            });
            let block = BoundUniform {
                buffer: Buffer::of_size(11, 256),
                offset: 0,
                length: 64,
            };
            pass.uniforms.insert((false, 0), block.clone());
            pass.uniforms.insert((true, 64), block);
            pass.textures.insert(
                (true, 65),
                BoundTexture {
                    texture: Arc::clone(texture),
                    sampler: sampler(0, 0, 0, 0, 0, 1).unwrap(),
                },
            );
            assert!(pass.draw(&device(), 3, 1, false));
        };

        // Loaded with nothing in it: taken, and not shown by the submit.
        let empty = color(20);
        let mut pass = loading(&empty, None);
        pass.begin(Commands::with_room_for(8)).unwrap();
        assert!(pass.unshown());
        // Every attachment that is loaded is asked of, not the first alone.
        let written = color(21);
        written.now_holds_something();
        let mut pass = loading(&written, Some(&empty));
        pass.begin(Commands::with_room_for(8)).unwrap();
        assert!(pass.unshown(), "the second holds nothing");
        let mut pass = loading(&written, None);
        pass.begin(Commands::with_room_for(8)).unwrap();
        assert!(!pass.unshown());

        // An earlier pass of the same command buffer draws into it.
        let commands = Commands::with_room_for(8);
        let drawn = color(22);
        let mut first = Recording::default();
        first
            .set_color(&device(), 0, 2, 1, [0.0; 4], &drawn, None, 0, 0)
            .unwrap();
        first.begin(Arc::clone(&commands)).unwrap();
        let mut later = loading(&drawn, None);
        later.begin(Arc::clone(&commands)).unwrap();
        assert!(!later.unshown());
        let mut sampler_pass = target(23);
        sampler_pass.begin(Arc::clone(&commands)).unwrap();
        sampling(&mut sampler_pass, &drawn);
        assert!(!sampler_pass.unshown());

        // A later pass of it does not: the draw comes first.
        let commands = Commands::with_room_for(8);
        let late = color(24);
        let mut early = target(25);
        early.begin(Arc::clone(&commands)).unwrap();
        let mut after = Recording::default();
        after
            .set_color(&device(), 0, 2, 1, [0.0; 4], &late, None, 0, 0)
            .unwrap();
        after.begin(Arc::clone(&commands)).unwrap();
        sampling(&mut early, &late);
        assert!(early.unshown(), "drawn into only after it is sampled");

        // Another command buffer draws into it: not shown until that one
        // is submitted, and shown from then.
        let other = Commands::with_room_for(8);
        let mut reader = target(26);
        reader.begin(other).unwrap();
        sampling(&mut reader, &drawn);
        let mut loader = loading(&drawn, None);
        loader.begin(Commands::with_room_for(8)).unwrap();
        assert!(reader.unshown() && loader.unshown());
        assert!(!drawn.holds_something());
        let (pass, kept) = first.close();
        let token = now_drawn(drawn_by(&[Step::Pass(pass)]), &kept);
        assert!(drawn.holds_something(), "submitted");
        assert!(!reader.unshown() && !loader.unshown());
        // And not shown again if the device then refuses that one: a pass
        // recorded while it was taken to hold something is asked of it
        // when its own command buffer is submitted (#147).
        let mut meanwhile = target(27);
        meanwhile.begin(Commands::with_room_for(8)).unwrap();
        sampling(&mut meanwhile, &drawn);
        let mut loading_meanwhile = loading(&drawn, None);
        loading_meanwhile.begin(Commands::with_room_for(8)).unwrap();
        assert!(!meanwhile.unshown() && !loading_meanwhile.unshown());
        taken(token, false);
        assert!(reader.unshown() && loader.unshown());
        assert!(meanwhile.unshown() && loading_meanwhile.unshown());
    }

    /// A command buffer's draws are counted, and one past the most it may
    /// hold is refused.
    #[test]
    fn draws_are_counted_against_their_command_buffer() {
        let mut pass = ready();
        pass.commands = Some(Commands::with_room_for(2));
        assert!(pass.draw(&device(), 3, 1, false));
        assert!(pass.draw(&device(), 3, 1, false));
        assert!(!pass.draw(&device(), 3, 1, false));
        assert_eq!(pass.draws.len(), 2);
    }

    /// What a pass leaves something in, as emblema counts it: a color
    /// attachment it stores, at its level and slice; a resolve texture at
    /// its base where its attachment resolves, the multisampled one not
    /// unless it is stored too; a depth and stencil attachment if either
    /// is stored; nothing stored as don't-care.
    #[test]
    fn what_a_pass_stores_is_what_it_leaves() {
        let target = |store, resolve| ColorTarget {
            texture: 1,
            resolve,
            level: 2,
            slice: 3,
            load: 0,
            store,
            clear: [0.0; 4],
        };
        let depth = |depth_store, stencil_store| DepthTarget {
            texture: 9,
            level: 1,
            slice: 0,
            depth_load: 0,
            depth_store,
            depth_clear: 1.0,
            stencil_load: 0,
            stencil_store,
            stencil_clear: 0,
        };
        let of = |colors: &[ColorTarget], d: Option<DepthTarget>| -> Vec<Subresource> {
            stored(colors, d.as_ref()).collect()
        };
        assert_eq!(of(&[target(STORE, None)], None), [(1, 2, 3)]);
        assert_eq!(of(&[target(DONT_CARE, None)], None), []);
        assert_eq!(
            of(&[target(MULTISAMPLE_RESOLVE, Some(5))], None),
            [(5, 0, 0)]
        );
        assert_eq!(
            of(&[target(STORE_AND_MULTISAMPLE_RESOLVE, Some(5))], None),
            [(1, 2, 3), (5, 0, 0)]
        );
        assert_eq!(
            of(&[], Some(depth(DONT_CARE, STORE))),
            [(9, 1, 0)],
            "stencil alone"
        );
        assert_eq!(of(&[], Some(depth(DONT_CARE, DONT_CARE))), []);

        // Sent to be drawn: each stored level and slice holds something,
        // and everything drawn into may be sampled, however it was stored.
        let leveled = Texture::of_spec(
            20,
            TextureSpec {
                mip_levels: 2,
                ..texture_spec(RGBA)
            },
        );
        let dropped = color(26);
        let pass = |colors: Vec<ColorTarget>| {
            Step::Pass(Pass {
                colors,
                depth_stencil: None,
                draws: Vec::new(),
            })
        };
        let drawn = drawn_by(&[
            pass(vec![ColorTarget {
                texture: leveled.id,
                level: 1,
                slice: 0,
                ..target(STORE, None)
            }]),
            pass(vec![ColorTarget {
                texture: dropped.id,
                level: 0,
                slice: 0,
                ..target(DONT_CARE, None)
            }]),
        ]);
        let kept: Vec<Arc<dyn Any + Send + Sync>> = vec![leveled.clone(), dropped.clone()];
        let token = now_drawn(drawn, &kept);
        assert!(
            leveled.holds(1, 0) && !leveled.holds(0, 0),
            "its level 1 alone"
        );
        assert!(leveled.holds_something());
        assert!(!dropped.holds(0, 0), "stored as don't-care");
        assert!(dropped.holds_something(), "but drawn into, so sampled");
        // Refused by the device, neither is: the one stored, and the one
        // only drawn into.
        taken(token, false);
        assert!(!leveled.holds(1, 0) && !leveled.holds_something());
        assert!(!dropped.holds_something());
    }

    /// What a submission the device did not take was to store is taken
    /// back: the texture holds what it is known to, and what another
    /// submission still on its way is to store (#147).
    #[test]
    fn what_a_refused_submission_stored_is_taken_back() {
        let sending = |texture: &Arc<Texture>| {
            let drawn = drawn_by(&[Step::Pass(Pass {
                colors: vec![ColorTarget {
                    texture: texture.id,
                    resolve: None,
                    level: 0,
                    slice: 0,
                    load: 1,
                    store: STORE,
                    clear: [0.0; 4],
                }],
                depth_stencil: None,
                draws: Vec::new(),
            })]);
            let kept: Vec<Arc<dyn Any + Send + Sync>> = vec![texture.clone()];
            now_drawn(drawn, &kept)
        };
        let holds = |texture: &Texture| (texture.holds(0, 0), texture.holds_something());

        // Sent, it is taken to hold something; refused, it holds nothing.
        let fresh = color(40);
        let token = sending(&fresh);
        assert_eq!(holds(&fresh), (true, true));
        taken(token, false);
        assert_eq!(holds(&fresh), (false, false));
        // Told of twice, or of one never sent: nothing.
        taken(token, true);
        taken(u64::MAX, true);
        assert_eq!(holds(&fresh), (false, false));

        // Taken, it holds it whatever is refused afterwards.
        let token = sending(&fresh);
        taken(token, true);
        let later = sending(&fresh);
        taken(later, false);
        assert_eq!(holds(&fresh), (true, true));

        // Written to before: a refused submission leaves that.
        let written = color(41);
        written.now_holds(0, 0);
        let token = sending(&written);
        taken(token, false);
        assert_eq!(holds(&written), (true, true));

        // Two on their way store the same: it is taken to hold something
        // until both are refused.
        let twice = color(42);
        let (first, second) = (sending(&twice), sending(&twice));
        taken(first, false);
        assert_eq!(holds(&twice), (true, true), "the second is still to come");
        taken(second, false);
        assert_eq!(holds(&twice), (false, false));

        // Another level of it is its own to hold or not.
        let leveled = Texture::of_spec(
            43,
            TextureSpec {
                mip_levels: 2,
                ..texture_spec(RGBA)
            },
        );
        leveled.now_holds(1, 0);
        let token = sending(&leveled);
        taken(token, false);
        assert!(!leveled.holds(0, 0) && leveled.holds(1, 0));
        assert!(leveled.holds_something(), "its other level was written");

        // A texture gone before its submission is told of is no one's.
        let gone = color(44);
        let token = sending(&gone);
        drop(gone);
        taken(token, false);
    }

    /// What a pass leaves something in, to a later pass of its command
    /// buffer: an attachment it stores, and not one stored as don't-care.
    #[test]
    fn a_pass_leaves_something_only_where_it_stores() {
        let commands = Commands::with_room_for(4);
        let target = color(8);
        let pass_into = |store: u32| {
            let mut pass = Recording::default();
            pass.set_color(&device(), 0, 2, store as i64, [0.0; 4], &target, None, 0, 0)
                .unwrap();
            pass.begin(Arc::clone(&commands)).unwrap();
            pass
        };
        // Loads, and stores nothing itself: what it finds is the earlier
        // passes'.
        let loads = || {
            let mut pass = Recording::default();
            pass.set_color(
                &device(),
                0,
                LOAD as i64,
                DONT_CARE as i64,
                [0.0; 4],
                &target,
                None,
                0,
                0,
            )
            .unwrap();
            pass.begin(Arc::clone(&commands)).unwrap();
            pass
        };
        let _dropped = pass_into(DONT_CARE);
        assert!(loads().unshown(), "stored as don't-care");
        let _kept = pass_into(STORE);
        assert!(!loads().unshown(), "stored");
    }

    /// A texture a pass of the same command buffer drew into before may be
    /// sampled, however that pass stored: emblema asks no more of it.
    #[test]
    fn what_an_earlier_pass_drew_into_may_be_sampled() {
        let commands = Commands::with_room_for(4);
        let mut drawing = Recording::default();
        drawing
            .set_color(
                &device(),
                0,
                2,
                DONT_CARE as i64,
                [0.0; 4],
                &color(30),
                None,
                0,
                0,
            )
            .unwrap();
        drawing.begin(Arc::clone(&commands)).unwrap();
        assert!(commands.touched_before(T + 30, drawing.place + 1));
        assert!(!commands.written_before((T + 30, 0, 0), drawing.place + 1));
    }

    /// A depth and stencil attachment at a mip level or slice its texture
    /// has: the pass is that level's size; one it has not is refused, and
    /// a load there where the device loads the texture's base instead.
    #[test]
    fn a_depth_attachment_is_at_a_level_and_slice() {
        let leveled = Texture::of_spec(
            5,
            TextureSpec {
                mip_levels: 2,
                ..texture_spec(D32S8)
            },
        );
        // Level 0 written, and not level 1.
        leveled.now_holds(0, 0);
        let small = Texture::of_spec(
            6,
            TextureSpec {
                width: 32,
                height: 16,
                ..texture_spec(RGBA)
            },
        );
        let mut pass = Recording::default();
        pass.set_color(&device(), 0, 2, 1, [0.0; 4], &small, None, 0, 0)
            .unwrap();
        pass.set_depth_stencil(&device(), 2, 0, 1.0, 2, 0, 0, &leveled, 1, 0)
            .unwrap();
        pass.begin(Commands::with_room_for(1)).unwrap();
        assert_eq!(pass.shape, Some(((32, 16), 1)), "level 1 of 64 by 32");
        assert_eq!(pass.depth.map(|d| (d.level, d.slice)), Some((1, 0)));

        // A level it has not, and a slice.
        let mut pass = Recording::default();
        assert!(pass
            .set_depth_stencil(&device(), 2, 0, 1.0, 2, 0, 0, &leveled, 2, 0)
            .is_err());
        assert!(pass
            .set_depth_stencil(&device(), 2, 0, 1.0, 2, 0, 0, &leveled, 0, 1)
            .is_err());

        // Loaded at level 1: on a device that loads its base instead, no.
        let firsts_only = GpuDevice {
            subresource_load: false,
            ..device()
        };
        let mut pass = Recording::default();
        assert!(pass
            .set_depth_stencil(&firsts_only, LOAD as i64, 0, 1.0, 2, 0, 0, &leveled, 1, 0)
            .is_err());
        // Taken, and asked of again at the submit: level 1 holds nothing
        // though level 0 does.
        pass.set_color(&device(), 0, 2, 1, [0.0; 4], &small, None, 0, 0)
            .unwrap();
        pass.set_depth_stencil(&device(), LOAD as i64, 0, 1.0, 2, 0, 0, &leveled, 1, 0)
            .unwrap();
        pass.begin(Commands::with_room_for(1)).unwrap();
        assert!(pass.unshown(), "level 1 holds nothing yet");
        leveled.now_holds(1, 0);
        assert!(!pass.unshown(), "once it does");

        // Level 1 beside a color attachment of level 0's size: two sizes.
        let mut pass = Recording::default();
        pass.set_color(&device(), 0, 2, 1, [0.0; 4], &color(7), None, 0, 0)
            .unwrap();
        pass.set_depth_stencil(&device(), 2, 0, 1.0, 2, 0, 0, &leveled, 1, 0)
            .unwrap();
        assert!(pass.begin(Commands::with_room_for(1)).is_err());
    }

    /// Attachments that make a pass, and each way they do not.
    #[test]
    fn a_pass_is_its_attachments() {
        let budget = || Commands::with_room_for(1);
        let mut pass = Recording::default();
        assert!(pass.begin(budget()).is_err(), "nothing to draw into");
        pass.set_color(
            &device(),
            0,
            2,
            1,
            [0.1, 0.2, 0.3, 1.0],
            &color(1),
            None,
            0,
            0,
        )
        .unwrap();
        pass.set_depth_stencil(&device(), 2, 0, 4.0, 2, 0, 0x1ff, &depth(2), 0, 0)
            .unwrap();
        pass.begin(budget()).unwrap();
        assert_eq!(pass.shape, Some(((64, 32), 1)));
        let target = pass.depth.unwrap();
        assert_eq!(target.depth_clear, 1.0, "held to depth's range");
        assert_eq!(target.stencil_clear, 0x1ff);
        assert!(pass.begin(budget()).is_err(), "begun twice");
        assert!(
            pass.set_color(&device(), 1, 2, 1, [0.0; 4], &color(3), None, 0, 0)
                .is_err(),
            "after it began"
        );

        let refused_color = |what: &str, f: &dyn Fn(&mut Recording) -> Result<(), String>| {
            let mut pass = Recording::default();
            pass.set_color(&device(), 0, 2, 1, [0.0; 4], &color(1), None, 0, 0)
                .unwrap();
            assert!(f(&mut pass).is_err(), "{what}");
        };
        refused_color("out of order", &|p| {
            p.set_color(&device(), 2, 2, 1, [0.0; 4], &color(3), None, 0, 0)
        });
        refused_color("a depth texture as color", &|p| {
            p.set_color(&device(), 1, 2, 1, [0.0; 4], &depth(3), None, 0, 0)
        });
        refused_color("a level it has not", &|p| {
            p.set_color(&device(), 1, 2, 1, [0.0; 4], &color(3), None, 1, 0)
        });
        refused_color("a slice it has not", &|p| {
            p.set_color(&device(), 1, 2, 1, [0.0; 4], &color(3), None, 0, 1)
        });
        refused_color("a load action that is none", &|p| {
            p.set_color(&device(), 1, 3, 1, [0.0; 4], &color(3), None, 0, 0)
        });
        refused_color("a store action that is none", &|p| {
            p.set_color(&device(), 1, 2, 4, [0.0; 4], &color(3), None, 0, 0)
        });
        refused_color("one texture twice", &|p| {
            p.set_color(&device(), 1, 2, 1, [0.0; 4], &color(1), None, 0, 0)
        });
        refused_color("a resolve with a store that does not", &|p| {
            p.set_color(
                &device(),
                1,
                2,
                1,
                [0.0; 4],
                &color(3),
                Some(&color(4)),
                0,
                0,
            )
        });
        refused_color("a store that resolves into nothing", &|p| {
            p.set_color(&device(), 1, 2, 2, [0.0; 4], &color(3), None, 0, 0)
        });
        refused_color("a resolve from one sample", &|p| {
            p.set_color(
                &device(),
                1,
                2,
                2,
                [0.0; 4],
                &color(3),
                Some(&color(4)),
                0,
                0,
            )
        });
        // A level past the first is loaded only where the driver loads
        // it.
        let mut pass = Recording::default();
        let held = Texture::of_spec(
            5,
            TextureSpec {
                mip_levels: 2,
                ..texture_spec(RGBA)
            },
        );
        held.now_holds_something();
        let firsts_only = GpuDevice {
            subresource_load: false,
            ..device()
        };
        assert!(pass
            .set_color(&firsts_only, 0, LOAD as i64, 1, [0.0; 4], &held, None, 1, 0)
            .is_err());
        pass.set_color(&device(), 0, LOAD as i64, 1, [0.0; 4], &held, None, 1, 0)
            .unwrap();
        refused_color("a color texture as depth", &|p| {
            p.set_depth_stencil(&device(), 2, 0, 1.0, 2, 0, 0, &color(3), 0, 0)
        });
        refused_color("a depth level its texture has not", &|p| {
            p.set_depth_stencil(&device(), 2, 0, 1.0, 2, 0, 0, &depth(3), 1, 0)
        });
        refused_color("a depth clear that is not a number", &|p| {
            p.set_depth_stencil(&device(), 2, 0, f32::NAN, 2, 0, 0, &depth(3), 0, 0)
        });
        refused_color("depth resolved", &|p| {
            p.set_depth_stencil(&device(), 2, 2, 1.0, 2, 0, 0, &depth(3), 0, 0)
        });
        refused_color("two sizes", &|p| {
            let small = Texture::of_spec(
                3,
                TextureSpec {
                    width: 32,
                    ..texture_spec(RGBA)
                },
            );
            p.set_color(&device(), 1, 2, 1, [0.0; 4], &small, None, 0, 0)?;
            p.begin(Commands::with_room_for(1))
        });
        // As many color attachments as the device takes, and no more: the
        // test device takes four, and one that takes eight takes a fifth.
        let eight = GpuDevice {
            max_color_attachments: 8,
            ..device()
        };
        let mut pass = Recording::default();
        for index in 0..8 {
            pass.set_color(
                &eight,
                index,
                2,
                1,
                [0.0; 4],
                &color(30 + index as u64),
                None,
                0,
                0,
            )
            .unwrap();
        }
        assert!(pass
            .set_color(&eight, 8, 2, 1, [0.0; 4], &color(40), None, 0, 0)
            .is_err());
        let none = GpuDevice {
            max_color_attachments: 0,
            ..device()
        };
        assert!(Recording::default()
            .set_color(&none, 0, 2, 1, [0.0; 4], &color(41), None, 0, 0)
            .is_err());
        refused_color("five color attachments", &|p| {
            for index in 1..=4 {
                p.set_color(
                    &device(),
                    index,
                    2,
                    1,
                    [0.0; 4],
                    &color(10 + index as u64),
                    None,
                    0,
                    0,
                )?;
            }
            Ok(())
        });
    }

    /// Four samples resolve into one, and a transient attachment is never
    /// asked to keep what it cannot: the engine's default store action for
    /// a color attachment is to store.
    #[test]
    fn a_multisampled_attachment_resolves_and_a_transient_one_is_not_stored() {
        let msaa = Texture::of_spec(
            1,
            TextureSpec {
                storage: Storage::DeviceTransient,
                samples: 4,
                kind: TextureKind::Texture2DMultisample,
                shader_read: false,
                ..texture_spec(RGBA)
            },
        );
        let mut pass = Recording::default();
        pass.set_color(&device(), 0, 2, 3, [0.0; 4], &msaa, Some(&color(2)), 0, 0)
            .unwrap();
        assert_eq!(pass.colors[0].store, MULTISAMPLE_RESOLVE);
        assert_eq!(pass.colors[0].resolve, Some(T + 2));
        let transient_depth = Texture::of_spec(
            3,
            TextureSpec {
                storage: Storage::DeviceTransient,
                samples: 4,
                kind: TextureKind::Texture2DMultisample,
                ..texture_spec(D32S8)
            },
        );
        pass.set_depth_stencil(&device(), 2, 1, 1.0, 2, 1, 0, &transient_depth, 0, 0)
            .unwrap();
        let target = pass.depth.unwrap();
        assert_eq!(
            (target.depth_store, target.stencil_store),
            (DONT_CARE, DONT_CARE)
        );
        pass.begin(Commands::with_room_for(1)).unwrap();
        assert_eq!(pass.shape, Some(((64, 32), 4)));

        let mut pass = Recording::default();
        assert!(
            pass.set_color(
                &device(),
                0,
                LOAD as i64,
                2,
                [0.0; 4],
                &msaa,
                Some(&color(2)),
                0,
                0
            )
            .is_err(),
            "a transient attachment holds nothing to load"
        );
        // One sample count for the whole pass.
        pass.set_color(&device(), 0, 2, 2, [0.0; 4], &msaa, Some(&color(2)), 0, 0)
            .unwrap();
        pass.set_depth_stencil(&device(), 2, 0, 1.0, 2, 0, 0, &depth(4), 0, 0)
            .unwrap();
        assert!(pass.begin(Commands::with_room_for(1)).is_err());
    }

    /// A texture is sampled if it was made to be, with one sample, by a
    /// sampler of its kind.
    #[test]
    fn a_texture_is_sampled_as_it_was_made_to_be() {
        let flat = SamplerView::Texture2D;
        assert!(samples(&color(1), flat));
        assert!(!samples(&depth(2), flat), "not shader read");
        let cube = Texture::of_spec(
            4,
            TextureSpec {
                width: 32,
                kind: TextureKind::Cube,
                ..texture_spec(RGBA)
            },
        );
        assert!(samples(&cube, SamplerView::Cube));
        assert!(!samples(&cube, flat), "a cube as a 2D image");
        assert!(
            !samples(&color(1), SamplerView::Cube),
            "a 2D image as a cube"
        );
        assert!(!samples(&color(1), SamplerView::Other), "an array");
        // A stencil texture reads as unsigned integers: through a
        // usampler2D, and nothing else through one (#161).
        let stencil = Texture::of_spec(
            5,
            TextureSpec {
                format: super::super::context::S8_UINT as u32,
                shader_read: true,
                ..texture_spec(RGBA)
            },
        );
        let integers = SamplerView::Stencil2D;
        assert!(samples(&stencil, integers));
        assert!(!samples(&stencil, flat), "integers read as floats");
        assert!(!samples(&color(1), integers), "floats read as integers");
        // A depth and stencil texture is sampled through its depth: floats.
        let depth_read = Texture::of_spec(
            6,
            TextureSpec {
                format: D32S8,
                shader_read: true,
                ..texture_spec(RGBA)
            },
        );
        assert!(samples(&depth_read, flat));
        assert!(
            !samples(&depth_read, integers),
            "its stencil is no view here"
        );
        // An array through a sampler2DArray, and only so (#121).
        let array = Texture::of_spec(
            7,
            TextureSpec {
                kind: TextureKind::Texture2DArray(3),
                shader_read: true,
                ..texture_spec(RGBA)
            },
        );
        let layers = SamplerView::Texture2DArray;
        assert!(samples(&array, layers));
        assert!(!samples(&array, flat), "an array as 2D");
        assert!(!samples(&color(1), layers), "a 2D texture as an array");
        assert!(!samples(&cube, layers), "a cube as an array");
        assert_eq!(sampler(2, 0, 0, 0, 0, 1), None);
        assert_eq!(sampler(0, 0, 2, 0, 0, 1), None);
        assert_eq!(sampler(0, 0, 0, 3, 0, 1), None);
        assert_eq!(sampler(0, 0, 0, 0, -1, 1), None);
        assert_eq!(sampler(0, 0, 0, 0, 0, 0), None, "no anisotropy below one");
        // Anisotropy is carried, with every filter linear (#121).
        assert_eq!(sampler(1, 1, 1, 0, 0, 16).unwrap().max_anisotropy, 16);
        assert_eq!(sampler(1, 1, 1, 0, 0, 1).unwrap().max_anisotropy, 1);
        assert_eq!(sampler(0, 1, 1, 0, 0, 2), None, "a nearest filter");
        assert_eq!(sampler(1, 1, 0, 0, 0, 2), None, "a nearest mip filter");
        assert_eq!(sampler(1, 1, 1, 0, 0, -1), None);
    }

    /// A sampler is held to what the device has: its anisotropy (#121), and
    /// the nearest texel of a format it does not filter (#229).
    #[test]
    fn a_sampler_is_held_to_what_the_device_filters() {
        const R32_FLOAT: u32 = 10;
        const S8_UINT: u32 = super::super::context::S8_UINT as u32;
        let mut device = device();
        let nearest = sampler(0, 0, 0, 0, 0, 1).unwrap();
        let linear = sampler(1, 1, 1, 1, 2, 16).unwrap();
        for (has, held_to) in [(0, 1), (1, 1), (8, 8), (64, 16)] {
            device.max_sampler_anisotropy = has;
            let want = Sampler {
                max_anisotropy: held_to,
                ..linear
            };
            assert_eq!(held(&device, RGBA, linear), want);
            assert_eq!(held(&device, RGBA, nearest), nearest);
            // Every filter, and not how it addresses the texture.
            let want = Sampler {
                width_address_mode: 1,
                height_address_mode: 2,
                ..nearest
            };
            for format in [R32_FLOAT, S8_UINT, D32S8, u32::MAX] {
                assert_eq!(held(&device, format, linear), want);
            }
            let one = sampler(0, 1, 0, 1, 2, 1).unwrap();
            assert_eq!(held(&device, RGBA, one), one);
            assert_eq!(held(&device, R32_FLOAT, one), want);
        }

        // As a bind makes it, by the texture's own format.
        let bind = |format, view| {
            let spec = TextureSpec {
                format,
                ..texture_spec(RGBA)
            };
            let texture = Texture::of_spec(8, spec);
            bound(&device, view, texture, linear).map(|b| b.sampler.min_filter)
        };
        let flat = SamplerView::Texture2D;
        assert_eq!(bind(RGBA, flat), Some(LINEAR));
        assert_eq!(bind(R32_FLOAT, flat), Some(NEAREST));
        assert_eq!(bind(S8_UINT, SamplerView::Stencil2D), Some(NEAREST));
        assert!(bind(S8_UINT, flat).is_none(), "integers read as floats");
    }

    /// On a device that does not bound an indexed draw's vertex reads, the
    /// largest index the draw reads must be a vertex its buffers hold, as
    /// the index buffer is when the command buffer is submitted (#132).
    #[test]
    fn an_indexed_draw_reads_no_vertex_its_buffers_have_not() {
        let shorts =
            |indices: &[u16]| -> Vec<u8> { indices.iter().flat_map(|i| i.to_le_bytes()).collect() };
        // The test pipeline's vertices are twenty bytes, and `ready` binds
        // sixty: three of them.
        let mut pass = ready();
        let indices = Buffer::of_indices(12, 64, 4, &shorts(&[0, 1, 2, 2, 1, 0]));
        let bind = |pass: &mut Recording, offset, length, wide| {
            pass.index = Some((
                View {
                    buffer: Arc::clone(&indices),
                    offset,
                    length,
                },
                wide,
            ));
        };
        bind(&mut pass, 4, 12, false);
        assert!(pass.draw(&device(), 6, 1, true));
        assert!(pass.draw(&device(), 6, 1, true));
        assert_eq!(pass.indexed.len(), 1, "the same read, kept once");
        // And with the fewest vertices any draw of it has.
        let smaller = pass.vertex[0]
            .clone()
            .map(|view| View { length: 40, ..view });
        let whole = std::mem::replace(&mut pass.vertex[0], smaller);
        assert!(pass.draw(&device(), 6, 1, true));
        assert_eq!(pass.indexed.len(), 1);
        assert!(pass.reads_past_its_vertices(&[]), "index 2 of two vertices");
        pass.indexed.clear();
        pass.vertex[0] = whole;
        assert!(pass.draw(&device(), 6, 1, true));
        assert!(!pass.reads_past_its_vertices(&[]));
        // Written again before the submit, with an index of a fourth
        // vertex: the draw recorded before it reads that.
        indices.overwrite(8, &shorts(&[3]));
        assert!(pass.reads_past_its_vertices(&[]));
        indices.overwrite(8, &shorts(&[2]));
        assert!(!pass.reads_past_its_vertices(&[]));
        // The restart value is an index, and far past them.
        indices.overwrite(4, &shorts(&[0xffff]));
        assert!(pass.reads_past_its_vertices(&[]));
        indices.overwrite(4, &shorts(&[0]));

        // What a copy earlier in the command buffer fills is the device's:
        // from an offset before the read's end, in that buffer.
        assert!(pass.reads_past_its_vertices(&[(indices.id, 0)]));
        assert!(pass.reads_past_its_vertices(&[(indices.id, 15)]));
        assert!(!pass.reads_past_its_vertices(&[(indices.id, 16)]));
        assert!(!pass.reads_past_its_vertices(&[(indices.id + 1, 0)]));

        // Index data nothing has written holds no index that is known: the
        // draw is recorded, as its data may be written before the submit.
        let mut early = ready();
        early.index = pass.index.clone();
        bind(&mut early, 16, 12, false);
        assert!(early.draw(&device(), 6, 1, true));
        assert!(early.reads_past_its_vertices(&[]));
        indices.overwrite(16, &shorts(&[2; 6]));
        assert!(!early.reads_past_its_vertices(&[]));
        // The same bytes as 32-bit indices are far larger ones.
        let mut wide = ready();
        bind(&mut wide, 16, 12, true);
        assert!(wide.draw(&device(), 3, 1, true));
        assert!(wide.reads_past_its_vertices(&[]));
        indices.overwrite(16, &[2, 0, 0, 0, 1, 0, 0, 0, 0, 0, 0, 0]);
        assert!(!wide.reads_past_its_vertices(&[]));

        // Closed, the pass asks nothing more.
        let (_, _kept) = pass.close();
        assert!(pass.indexed.is_empty());

        // On a device that bounds the reads, nothing is kept or asked.
        let mut bounded = ready();
        bounded.index = Some((
            View {
                buffer: Buffer::of_size(13, 64),
                offset: 0,
                length: 12,
            },
            false,
        ));
        assert!(bounded.draw(&device(), 6, 1, true));
        assert!(bounded.indexed.is_empty());
        assert!(!bounded.reads_past_its_vertices(&[]));
        // And a draw that is not indexed reads none.
        let mut plain = ready();
        bind(&mut plain, 4, 12, false);
        assert!(plain.draw(&device(), 3, 1, false));
        assert!(plain.indexed.is_empty());
    }

    /// A pipeline is drawn with as many states and kinds of pass as the
    /// device keeps pipelines for one program, and the draw that would
    /// need one more is refused at the call (#145). A state it has been
    /// drawn with is drawn with again, whatever the stencil masks, which
    /// are no part of a pipeline.
    #[test]
    fn a_pipeline_is_drawn_with_as_many_states_as_the_device_keeps() {
        let few = GpuDevice {
            max_pipeline_states: 3,
            ..device()
        };
        let mut pass = ready();
        let pipeline = pass.pipeline.clone().unwrap();
        let draw = |pass: &mut Recording| pass.draw(&few, 3, 1, false);
        assert!(draw(&mut pass));
        assert!(draw(&mut pass), "the same state");
        pass.state().cull_mode = 1;
        assert!(draw(&mut pass));
        pass.state().depth_write = true;
        assert!(draw(&mut pass));
        // A fourth, by each thing the device builds a pipeline for.
        let changes: [&dyn Fn(&mut DrawState); 8] = [
            &|s| s.primitive = 1,
            &|s| s.polygon_mode = 1,
            &|s| s.cull_mode = 2,
            &|s| s.winding = 1,
            &|s| s.depth_compare = 0,
            &|s| s.stencil_front.compare = 0,
            &|s| s.stencil_back.depth_stencil_pass = 1,
            &|s| s.blend[0].enabled = true,
        ];
        let third = Arc::clone(&pass.state);
        for (index, change) in changes.iter().enumerate() {
            pass.state = Arc::clone(&third);
            change(pass.state());
            let before = pass.draws.len();
            assert!(!draw(&mut pass), "change {index}");
            assert_eq!(pass.draws.len(), before, "nothing recorded");
        }
        // The three it has are still drawn with, masks and all.
        pass.state = Arc::clone(&third);
        pass.state().stencil_front.write_mask = 0x0f;
        pass.state().stencil_back.read_mask = 0xf0;
        assert!(draw(&mut pass));
        pass.state().depth_write = false;
        assert!(draw(&mut pass), "the second state");
        pass.stencil_reference = 7;
        assert!(draw(&mut pass));

        // The same state set again is known, and bound to another pipeline
        // it is that pipeline's first.
        pass.state().cull_mode = 1;
        assert!(draw(&mut pass));
        pass.pipeline = Some(Pipeline::of_spec(spec()));
        assert!(draw(&mut pass));
        pass.state().cull_mode = 2;
        pass.state().depth_write = true;
        assert!(draw(&mut pass));
        assert!(draw(&mut pass));
        pass.state().winding = 1;
        assert!(draw(&mut pass), "its third");
        pass.state().primitive = 1;
        assert!(!draw(&mut pass), "and no fourth");
        pass.pipeline = Some(Arc::clone(&pipeline));

        // Another kind of pass is another pipeline: the same state into a
        // pass with a depth attachment is a fourth.
        let mut other = ready();
        other.pipeline = Some(Arc::clone(&pipeline));
        other.state().cull_mode = 1;
        assert!(draw(&mut other), "the same kind of pass");
        let mut deep = Recording::default();
        deep.set_color(&few, 0, 2, 1, [0.0; 4], &color(1), None, 0, 0)
            .unwrap();
        deep.set_depth_stencil(&few, 2, 1, 1.0, 2, 1, 0, &depth(3), 0, 0)
            .unwrap();
        deep.begin(Commands::with_room_for(MAX_DRAWS)).unwrap();
        deep.pipeline = Some(pipeline);
        deep.vertex = other.vertex.clone();
        deep.uniforms = other.uniforms.clone();
        deep.textures = other.textures.clone();
        assert!(!draw(&mut deep));
        // And another pipeline counts its own.
        deep.pipeline = Some(Pipeline::of_spec(spec()));
        assert!(draw(&mut deep));
    }

    /// A draw that writes stencil through a mask the device does not honor
    /// is refused at the call: one holding bits back where every bit is
    /// written, and a back face's own where the front's is used for both
    /// (#193). A mask that writes nothing, or has no stencil to write, is
    /// drawn.
    #[test]
    fn a_stencil_mask_the_device_does_not_honor_is_refused() {
        let ready_deep = || {
            let flat = ready();
            let mut deep = Recording::default();
            deep.set_color(&device(), 0, 2, 1, [0.0; 4], &color(1), None, 0, 0)
                .unwrap();
            deep.set_depth_stencil(&device(), 2, 1, 1.0, 2, 1, 0, &depth(3), 0, 0)
                .unwrap();
            deep.begin(Commands::with_room_for(MAX_DRAWS)).unwrap();
            deep.pipeline = flat.pipeline.clone();
            deep.vertex = flat.vertex.clone();
            deep.uniforms = flat.uniforms.clone();
            deep.textures = flat.textures.clone();
            deep
        };
        let with = |held_back, per_face| GpuDevice {
            stencil_masks: StencilMasks::known(Masks {
                held_back,
                per_face,
            }),
            ..device()
        };
        let every_bit = with(false, true);
        let front_for_both = with(true, false);
        // Written on a pass: `StencilOperation.setToReferenceValue` is 2.
        let mut pass = ready_deep();
        pass.state().stencil_front.depth_stencil_pass = 2;
        pass.state().stencil_back.depth_stencil_pass = 2;
        assert!(pass.draw(&every_bit, 3, 1, false), "every bit, as it asks");
        assert!(pass.draw(&front_for_both, 3, 1, false), "the same mask");
        // Bits above the eighth are no stencil value's.
        pass.state().stencil_front.write_mask = 0x1ff;
        pass.state().stencil_back.write_mask = 0x0ff;
        assert!(pass.draw(&every_bit, 3, 1, false), "eight bits each");
        assert!(pass.draw(&front_for_both, 3, 1, false), "eight bits each");

        pass.state().stencil_front.write_mask = 0x0f;
        pass.state().stencil_back.write_mask = 0x0f;
        let before = pass.draws.len();
        assert!(!pass.draw(&every_bit, 3, 1, false), "bits held back");
        assert_eq!(pass.draws.len(), before, "nothing recorded");
        assert!(pass.draw(&front_for_both, 3, 1, false), "the front's mask");
        assert!(pass.draw(&device(), 3, 1, false));

        pass.state().stencil_back.write_mask = 0xf0;
        assert!(!pass.draw(&front_for_both, 3, 1, false), "the back's own");
        assert!(pass.draw(&device(), 3, 1, false));
        // A back face that keeps the value writes nothing.
        pass.state().stencil_back.depth_stencil_pass = 0;
        assert!(pass.draw(&front_for_both, 3, 1, false), "nothing written");
        pass.state().stencil_front.depth_stencil_pass = 0;
        assert!(pass.draw(&every_bit, 3, 1, false), "nothing written");
        // The back face alone writes, through a mask that holds bits back
        // and is not the front's.
        pass.state().stencil_back.depth_stencil_pass = 2;
        assert!(
            !pass.draw(&every_bit, 3, 1, false),
            "the back's bits held back"
        );
        assert!(!pass.draw(&front_for_both, 3, 1, false), "the back's own");
        pass.state().stencil_back.write_mask = 0x0f;
        assert!(pass.draw(&front_for_both, 3, 1, false), "the front's mask");
        assert!(
            !pass.draw(&every_bit, 3, 1, false),
            "the back's bits held back"
        );
        // Every bit, through a back mask that is not the front's.
        pass.state().stencil_back.write_mask = 0xff;
        assert!(pass.draw(&every_bit, 3, 1, false), "every bit");
        assert!(!pass.draw(&front_for_both, 3, 1, false), "the back's own");

        // Without a stencil attachment there is nothing to write.
        let mut flat = ready();
        flat.state().stencil_front.depth_stencil_pass = 2;
        flat.state().stencil_front.write_mask = 0x0f;
        flat.state().stencil_back.write_mask = 0xf0;
        assert!(flat.draw(&every_bit, 3, 1, false));
        assert!(flat.draw(&front_for_both, 3, 1, false));
    }

    /// A draw refused for want of room in its command buffer leaves its
    /// pipeline's count as it was.
    #[test]
    fn a_draw_that_is_refused_counts_no_state() {
        let one = GpuDevice {
            max_pipeline_states: 1,
            ..device()
        };
        let mut full = ready();
        full.commands = Some(Commands::with_room_for(0));
        full.state().cull_mode = 1;
        assert!(!full.draw(&one, 3, 1, false));
        let mut pass = ready();
        pass.pipeline = full.pipeline.clone();
        assert!(pass.draw(&one, 3, 1, false), "the first it is drawn with");
    }

    /// The kind of pass is the formats and sample counts of what it draws
    /// into, and which attachments there are: not which textures, nor how
    /// they are loaded and stored.
    #[test]
    fn a_kind_of_pass_is_its_attachments_formats_and_samples() {
        let textures = [
            Texture::of_spec(1, texture_spec(RGBA)),
            Texture::of_spec(2, texture_spec(RGBA)),
            Texture::of_spec(3, texture_spec(D32S8)),
            Texture::of_spec(
                4,
                TextureSpec {
                    samples: 4,
                    kind: TextureKind::Texture2DMultisample,
                    ..texture_spec(RGBA)
                },
            ),
        ];
        let texture = |id: u64| {
            textures
                .iter()
                .find(|t| t.id == crate::gpu::TEST_IDS + id)
                .map(|t| &**t)
        };
        let target = |texture: u64, resolve: Option<u64>, load: u32| ColorTarget {
            texture,
            resolve,
            level: 0,
            slice: 0,
            load,
            store: 1,
            clear: [0.0; 4],
        };
        let deep = DepthTarget {
            texture: 3,
            level: 0,
            slice: 0,
            depth_load: 2,
            depth_store: 1,
            depth_clear: 1.0,
            stencil_load: 2,
            stencil_store: 1,
            stencil_clear: 0,
        };
        let of = |colors: &[ColorTarget], depth: Option<&DepthTarget>| {
            class(colors, depth, texture).unwrap()
        };
        let plain = of(&[target(1, None, 2)], None);
        assert_eq!(plain, of(&[target(2, None, 1)], None));
        let kinds = [
            plain,
            of(&[target(1, None, 2)], Some(&deep)),
            of(&[target(1, None, 2), target(2, None, 2)], None),
            of(&[target(4, None, 2)], None),
            of(&[target(4, Some(1), 2)], None),
            of(&[], Some(&deep)),
        ];
        for (index, kind) in kinds.iter().enumerate() {
            assert!(!kinds[..index].contains(kind), "kind {index}");
        }
        assert!(class(&[target(9, None, 2)], None, texture).is_none());
    }

    /// A draw's fragment shader writes every color attachment its pass
    /// has: with an output for the first alone, it draws into a pass of one
    /// and of none, and not into a pass of two (#172). And every channel of
    /// each: three components do not write a format with alpha, and do one
    /// of red alone (#178).
    #[test]
    fn a_fragment_shader_writes_every_attachment_of_its_pass() {
        use crate::gpu::bundle::{ALL_COMPONENTS as ALL, LOCATIONS};
        use crate::gpu::pipeline::tests::{fragment, vertex};
        // A pipeline whose fragment shader writes these components of the
        // first locations, and nothing of the rest.
        let writing = |components: &[u8]| {
            let mut writes = [0; LOCATIONS];
            writes[..components.len()].copy_from_slice(components);
            Pipeline::of_spec(crate::gpu::pipeline::tests::describe_for_test(
                vertex(),
                crate::gpu::bundle::Shader {
                    writes,
                    ..fragment()
                },
            ))
        };
        let one = || writing(&[ALL]);
        let both = writing(&[ALL, ALL]);
        // Nothing for the second, though it has one for a third.
        let gapped = writing(&[ALL, 0, ALL]);
        let mut single = ready();
        single.pipeline = Some(one());
        assert!(single.draw(&device(), 3, 1, false));

        let mut two = Recording::default();
        for index in 0..2 {
            two.set_color(
                &device(),
                index,
                2,
                1,
                [0.0; 4],
                &color(60 + index as u64),
                None,
                0,
                0,
            )
            .unwrap();
        }
        two.begin(Commands::with_room_for(8)).unwrap();
        two.vertex = single.vertex.clone();
        two.uniforms = single.uniforms.clone();
        two.textures = single.textures.clone();
        two.pipeline = Some(one());
        assert!(
            !two.draw(&device(), 3, 1, false),
            "the second is not written"
        );
        two.pipeline = Some(gapped);
        assert!(!two.draw(&device(), 3, 1, false));
        two.pipeline = Some(both);
        assert!(two.draw(&device(), 3, 1, false));

        // Depth alone: what the shader writes is dropped.
        let mut deep = Recording::default();
        deep.set_depth_stencil(&device(), 2, 1, 1.0, 2, 1, 0, &depth(62), 0, 0)
            .unwrap();
        deep.begin(Commands::with_room_for(8)).unwrap();
        deep.vertex = single.vertex.clone();
        deep.uniforms = single.uniforms.clone();
        deep.textures = single.textures.clone();
        deep.pipeline = Some(one());
        assert!(deep.draw(&device(), 3, 1, false));

        // Three components leave alpha unwritten, and so do two halves
        // that miss a component; two that make four write it.
        single.pipeline = Some(writing(&[0b0111]));
        assert!(!single.draw(&device(), 3, 1, false), "no alpha");
        two.pipeline = Some(writing(&[ALL, 0b0111]));
        assert!(!two.draw(&device(), 3, 1, false), "none in the second");
        single.pipeline = Some(writing(&[0b1011]));
        assert!(!single.draw(&device(), 3, 1, false), "no blue");
        // A format of red alone asks for red alone, and one of red and
        // green for both.
        let of = |format: u32, id: u64, components: u8| {
            let mut pass = Recording::default();
            let texture = Texture::of_spec(id, texture_spec(format));
            pass.set_color(&device(), 0, 2, 1, [0.0; 4], &texture, None, 0, 0)
                .unwrap();
            pass.begin(Commands::with_room_for(8)).unwrap();
            pass.vertex = single.vertex.clone();
            pass.uniforms = single.uniforms.clone();
            pass.textures = single.textures.clone();
            pass.pipeline = Some(writing(&[components]));
            pass.draw(&device(), 3, 1, false)
        };
        const R8: u32 = 2;
        const RG8: u32 = 3;
        assert!(of(R8, 70, 0b0001));
        assert!(of(R8, 71, 0b0111), "more than it has is dropped");
        assert!(!of(R8, 72, 0b0110), "green and blue, and no red");
        assert!(of(RG8, 73, 0b0011));
        assert!(!of(RG8, 74, 0b0001));
    }

    /// A pass's blending is an entry for each of its color attachments,
    /// each as Impeller starts it, and what is set for one it has not got
    /// is not kept. Attachments blended differently are drawn where the
    /// device blends each its own way, and refused where it does not; a
    /// pipeline counts each such blending as a state of its own.
    #[test]
    fn blending_is_each_attachment_s_and_starts_as_impeller_s_does() {
        let eight = GpuDevice {
            max_color_attachments: 8,
            ..device()
        };
        let mut pass = ready();
        assert_eq!(pass.state.blend, [Blend::default()]);
        assert!(pass.blend(1).is_none(), "the pass has one");
        assert!(pass.blend(-1).is_none());
        assert!(pass.blend(c_int::MAX).is_none());
        pass.blend(0).unwrap().enabled = true;
        assert_eq!(
            (
                pass.state.blend[0].source_color,
                pass.state.blend[0].destination_alpha
            ),
            (SOURCE_ALPHA, ONE_MINUS_SOURCE_ALPHA)
        );
        assert!(pass.draw(&device(), 3, 1, false));

        let mut two = Recording::default();
        for index in 0..2 {
            two.set_color(
                &eight,
                index,
                2,
                1,
                [0.0; 4],
                &color(50 + index as u64),
                None,
                0,
                0,
            )
            .unwrap();
        }
        two.begin(Commands::with_room_for(8)).unwrap();
        assert_eq!(two.state.blend.len(), 2, "one for each, sent whole");
        two.pipeline = Some(Pipeline::of_spec(spec()));
        two.vertex[0] = Some(View {
            buffer: Buffer::of_size(10, 60),
            offset: 0,
            length: 60,
        });
        let block = BoundUniform {
            buffer: Buffer::of_size(11, 256),
            offset: 0,
            length: 64,
        };
        two.uniforms.insert((false, 0), block.clone());
        two.uniforms.insert((true, 64), block);
        let written = color(52);
        written.now_holds_something();
        two.textures.insert(
            (true, 65),
            BoundTexture {
                texture: written,
                sampler: sampler(0, 0, 0, 0, 0, 1).unwrap(),
            },
        );
        let alike = GpuDevice {
            independent_blend: false,
            ..eight.clone()
        };
        assert!(two.draw(&alike, 3, 1, false), "both as they start");
        two.blend(1).unwrap().enabled = true;
        assert!(!two.draw(&alike, 3, 1, false), "one blended, one not");
        assert!(two.draw(&eight, 3, 1, false), "each its own way");
        two.blend(0).unwrap().enabled = true;
        assert!(two.draw(&alike, 3, 1, false), "both alike again");
        // Three states so far, told apart by the second attachment's
        // blending as by the first's: a fourth is one too many, and was
        // not counted when it was refused for its blending.
        two.blend(1).unwrap().source_color = 0;
        assert!(!two.draw(&alike, 3, 1, false), "blended differently");
        let before = two.draws.len();
        let few = GpuDevice {
            max_pipeline_states: 3,
            ..eight.clone()
        };
        assert!(!two.draw(&few, 3, 1, false), "a fourth state");
        assert_eq!(two.draws.len(), before);
        two.blend(1).unwrap().source_color = SOURCE_ALPHA;
        two.blend(0).unwrap().enabled = false;
        assert!(two.draw(&few, 3, 1, false), "the second again");
        // The states are counted in what a pass takes while it waits.
        let (pass, _kept) = two.close();
        let draws_alone = pass.draws.len() * std::mem::size_of::<Draw>();
        assert!(pass.size() > draws_alone + 2 * std::mem::size_of::<DrawState>());
    }
}
