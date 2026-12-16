//! `RenderPipeline`: a vertex and a fragment shader, and where the vertex
//! shader's inputs are read from.

// The natives are named as the engine exports them.
#![allow(non_snake_case)]

use std::collections::{HashMap, HashSet};
use std::ffi::c_void;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, Weak};

use fl_dart_ffi::{args, guard, peer, sys};

use super::bundle::{Input, Shader as Stage, Stage as Kind, View};
use super::shader::{Handle, Shared};
use super::Command;

/// What a vertex attribute's components are.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Scalar {
    Float,
    Uint,
    Sint,
}

/// One input of the vertex shader: 32-bit components, read from a buffer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Attribute {
    /// The shader's `location` for it.
    pub location: u32,
    /// Which vertex buffer slot it is read from.
    pub buffer: u32,
    pub scalar: Scalar,
    /// One to four.
    pub components: u32,
    /// Bytes from the start of a vertex.
    pub offset: u32,
}

/// Something either shader reads besides its vertices.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Binding {
    pub binding: u32,
    /// A sampled texture, and not a uniform block.
    pub texture: bool,
    pub vertex: bool,
    pub fragment: bool,
    /// A uniform block's size with its padding, or as far as its members
    /// go where that is further, the larger where both shaders read it: as
    /// much of what is bound as a draw is given. 0 for a texture.
    pub bytes: u32,
    /// What of a uniform block a shader reads, the more where both do: as
    /// much as must be bound to draw. 0 for a texture.
    pub reads: u32,
    /// What a texture is sampled as; [`View::Other`] for a block.
    pub view: View,
}

/// A pipeline as the device is to make it, every part of it checked.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PipelineSpec {
    pub vertex: Arc<Stage>,
    pub fragment: Arc<Stage>,
    /// The bytes from one vertex to the next in each vertex buffer slot,
    /// from slot 0.
    pub strides: Vec<u32>,
    /// Which of those slots are read once an instance
    /// (`VertexStepMode.instance`) rather than once a vertex.
    pub instanced: Vec<bool>,
    pub attributes: Vec<Attribute>,
    pub bindings: Vec<Binding>,
}

impl PipelineSpec {
    /// The pipeline two shaders make with the vertex shader's own layout,
    /// or why they make none.
    pub fn of(vertex: Arc<Stage>, fragment: Arc<Stage>) -> Result<PipelineSpec, String> {
        describe(vertex, fragment, None)
    }
}

/// A pipeline's vertex input: each slot's stride and whether it is read once
/// an instance, and the attributes.
type Layout = (Vec<u32>, Vec<bool>, Vec<Attribute>);

/// The slots a pass has for vertex buffers (`RenderPass::kMaxVertexBufferSlots`).
pub(super) const VERTEX_BUFFER_SLOTS: usize = 16;

/// The longest stride, and so the furthest attribute, every Vulkan device
/// takes (`maxVertexInputBindingStride`'s least value).
const MAX_STRIDE: u32 = 2048;

/// The most attributes a layout may have: what every Vulkan device takes
/// (`maxVertexInputAttributes`'s least value).
const MAX_ATTRIBUTES: usize = 16;

/// The most pipelines an application may have at once. A scene has one for
/// each pair of shaders it draws with; one made in a loop by mistake stops
/// here, and not at whatever a driver does with its ten-thousandth.
const MAX_PIPELINES: usize = 1024;

static PIPELINES: AtomicUsize = AtomicUsize::new(0);

/// A pipeline, shared by its Dart object and every pass that draws with it
/// and has not been submitted.
pub(super) struct Pipeline {
    pub(super) id: u64,
    pub(super) spec: Arc<PipelineSpec>,
    /// What it has been drawn with: one entry for each state and kind of
    /// pass, as [`Pipeline::count`] has them.
    drawn: Mutex<HashSet<Box<[u8]>>>,
}

impl Drop for Pipeline {
    fn drop(&mut self) {
        // First: what is said of the pipeline after this is not of its
        // shaders.
        shaders(|s| s.remove(&self.id));
        super::send(Command::DestroyPipeline { id: self.id });
        super::forget(self.id);
        PIPELINES.fetch_sub(1, Ordering::Relaxed);
    }
}

/// The shaders each live pipeline was made of, by its id, until the device
/// refuses it: weakly, since a pipeline does not keep its library's
/// shaders alive, and each with which module of its the pipeline is of.
static SHADERS: Mutex<Option<MadeOf>> = Mutex::new(None);

/// A pipeline's shaders, by its id.
type MadeOf = HashMap<u64, Vec<(Weak<Mutex<Shared>>, u64)>>;

fn shaders<R>(f: impl FnOnce(&mut MadeOf) -> R) -> R {
    f(SHADERS
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get_or_insert_with(HashMap::new))
}

/// Remembers which shaders the pipeline `id` was made of.
fn made_of(id: u64, of: Vec<(Handle, u64)>) {
    let of = of
        .iter()
        .map(|(shader, module)| (Arc::downgrade(shader), *module))
        .collect();
    shaders(|s| s.insert(id, of));
}

/// The device refused to make the pipeline `id`: one fewer pipeline is
/// made of each of its shaders, which is dirty again if that was the last
/// (`Shader::IsDirty`), and stays clean if another pipeline of it was made
/// (#135). Nothing for an id that is no pipeline's, or of one said twice.
pub(super) fn not_made(id: u64) {
    // Taken out under the lock, so that it is said once, and counted
    // outside it: a shader's own lock is never taken under this one.
    let of = shaders(|s| s.remove(&id)).unwrap_or_default();
    for (shader, module) in of {
        if let Some(shader) = shader.upgrade() {
            super::shader::not_made_into_a_pipeline(&shader, module);
        }
    }
}

impl Pipeline {
    /// Counts one more pipeline, if there may be one more.
    fn new(spec: PipelineSpec) -> Option<Arc<Pipeline>> {
        PIPELINES
            .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |n| {
                (n < MAX_PIPELINES).then_some(n + 1)
            })
            .ok()?;
        Some(Arc::new(Pipeline {
            id: super::new_id(),
            spec: Arc::new(spec),
            drawn: Mutex::default(),
        }))
    }

    /// Counts a draw with `variant`, the bytes of a state and a kind of
    /// pass: whether it is one the pipeline had not been drawn with, or
    /// `None`, with nothing counted, when it would be one more than `most`.
    ///
    /// The device builds a pipeline of its own for each, and keeps `most`
    /// for one program; the draw that needs the next is refused there when
    /// its command buffer is drawn, long after the call that recorded it
    /// answered. So they are counted here, where the call can answer.
    ///
    /// One counted stays counted while the pipeline lives, drawn in the end
    /// or not: a command buffer dropped unsubmitted leaves the count higher
    /// than the device's, and never lower.
    pub(super) fn count(&self, variant: &[u8], most: usize) -> Option<bool> {
        let mut drawn = self.drawn.lock().unwrap_or_else(|e| e.into_inner());
        if drawn.contains(variant) {
            return Some(false);
        }
        if drawn.len() >= most {
            return None;
        }
        drawn.insert(variant.into());
        Some(true)
    }

    /// Takes back a [`Self::count`] that said the variant was new, for a
    /// draw that was refused after it. Between the two no other draw has
    /// seen it counted: draws are recorded on the UI thread alone.
    pub(super) fn uncount(&self, variant: &[u8]) {
        self.drawn
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(variant);
    }

    /// One for a test, with an id no test gives a buffer or a texture.
    #[cfg(test)]
    pub(super) fn of_spec(spec: PipelineSpec) -> Arc<Pipeline> {
        static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1 << 40);
        PIPELINES.fetch_add(1, Ordering::Relaxed);
        Arc::new(Pipeline {
            id: NEXT.fetch_add(1, Ordering::Relaxed),
            spec: Arc::new(spec),
            drawn: Mutex::default(),
        })
    }
}

/// The pipeline whose peer `raw` is.
///
/// # Safety
/// `raw` is the VM's pointer for a `RenderPipeline`.
pub(super) unsafe fn of(raw: *mut c_void) -> Option<Arc<Pipeline>> {
    // SAFETY: per this function's contract.
    unsafe { peer::with::<Arc<Pipeline>, _>(raw, |p| Arc::clone(p)) }
}

/// `VertexFormat`'s values, in its order: floats, unsigned and signed
/// integers, one to four of each.
fn format(index: i32) -> Option<(Scalar, u32)> {
    let index = u32::try_from(index).ok()?;
    let scalar = match index / 4 {
        0 => Scalar::Float,
        1 => Scalar::Uint,
        2 => Scalar::Sint,
        _ => return None,
    };
    Some((scalar, index % 4 + 1))
}

/// What an input's components are, if they are what an attribute can be.
fn scalar_of(input: &Input) -> Option<Scalar> {
    if input.component_bytes != 4 || input.columns != 1 {
        return None;
    }
    Some(match (input.float, input.signed) {
        (true, _) => Scalar::Float,
        (false, true) => Scalar::Sint,
        (false, false) => Scalar::Uint,
    })
}

fn not_an_attribute(input: &Input) -> String {
    format!(
        "Vertex shader input '{}' is of a type no vertex attribute here has: one to four \
         32-bit floats or integers.",
        input.name
    )
}

/// The layout a vertex shader has when the application gives none
/// (`Shader::CreateVertexDescriptor`): one buffer, every input in it at the
/// offset the shader's compiler gave it.
fn default_layout(vertex: &Stage) -> Result<(Vec<u32>, Vec<Attribute>), String> {
    if vertex.inputs.is_empty() {
        return Ok((Vec::new(), Vec::new()));
    }
    if vertex.inputs.len() > MAX_ATTRIBUTES {
        return Err(format!(
            "The vertex shader has {} inputs, and a pipeline takes {MAX_ATTRIBUTES}.",
            vertex.inputs.len()
        ));
    }
    let mut stride = 0u32;
    let mut attributes = Vec::with_capacity(vertex.inputs.len());
    for input in &vertex.inputs {
        let scalar = scalar_of(input).ok_or_else(|| not_an_attribute(input))?;
        stride = stride
            .checked_add(input.bytes())
            .filter(|s| *s <= MAX_STRIDE)
            .ok_or_else(|| {
                format!("The vertex shader's inputs take more than {MAX_STRIDE} bytes a vertex.")
            })?;
        attributes.push(Attribute {
            location: input.location,
            buffer: 0,
            scalar,
            components: input.vec_size,
            offset: input.offset,
        });
    }
    // The offsets are the compiler's, and a bundle is an application's
    // bytes: each input lies inside a vertex, or the layout is none.
    for (attribute, input) in attributes.iter().zip(&vertex.inputs) {
        let inside = attribute
            .offset
            .checked_add(input.bytes())
            .is_some_and(|end| end <= stride);
        if !inside {
            return Err(format!(
                "Vertex shader input '{}' lies outside the {stride} bytes its inputs take.",
                input.name
            ));
        }
    }
    distinct_locations(&attributes)?;
    Ok((vec![stride], attributes))
}

/// Whether `vertex` can be read through this layout, of a file's numbers
/// and not an application's calls: what [`custom_layout`] holds one to.
pub(super) fn check_layout(
    vertex: &Stage,
    strides: &[u32],
    attributes: &[Attribute],
) -> Result<(), String> {
    if strides.len() > VERTEX_BUFFER_SLOTS || attributes.len() > MAX_ATTRIBUTES {
        return Err("more vertex buffers or attributes than a pipeline takes".to_owned());
    }
    if strides.iter().any(|s| !(1..=MAX_STRIDE).contains(s)) {
        return Err(format!("a vertex stride not of 1 to {MAX_STRIDE} bytes"));
    }
    let end = |a: &Attribute| a.offset.checked_add(4 * a.components);
    for (index, a) in attributes.iter().enumerate() {
        let stride = strides.get(a.buffer as usize);
        let fits = (1..=4).contains(&a.components)
            && end(a).is_some_and(|end| stride.is_some_and(|stride| end <= *stride));
        if !fits {
            return Err(format!("attribute {} is outside its buffer", a.location));
        }
        let overlaps = attributes[..index]
            .iter()
            .any(|b| b.buffer == a.buffer && Some(a.offset) < end(b) && Some(b.offset) < end(a));
        if overlaps {
            return Err(format!("attribute {} overlaps another", a.location));
        }
        let input = vertex.inputs.iter().find(|i| i.location == a.location);
        if input.and_then(scalar_of) != Some(a.scalar) {
            return Err(format!(
                "attribute {} is not an input of the vertex shader",
                a.location
            ));
        }
    }
    distinct_locations(attributes)?;
    if attributes.len() != vertex.inputs.len() {
        return Err("a vertex shader input with no attribute".to_owned());
    }
    Ok(())
}

fn distinct_locations(attributes: &[Attribute]) -> Result<(), String> {
    for (index, attribute) in attributes.iter().enumerate() {
        if attributes[..index]
            .iter()
            .any(|a| a.location == attribute.location)
        {
            return Err(format!(
                "Two vertex shader inputs are at location {}.",
                attribute.location
            ));
        }
    }
    Ok(())
}

/// The layout an application gives (`BuildCustomVertexDescriptor`, whose
/// words these are where it has them): `buffers` is three numbers a buffer,
/// its stride, how many attributes it has and its step mode; `attributes`
/// three an attribute, its offset, its format and the length of its name;
/// and `names` the names, end to end.
fn custom_layout(
    vertex: &Stage,
    buffers: &[i32],
    attributes: &[i32],
    names: &[u8],
) -> Result<Layout, String> {
    if buffers.len() / 3 > VERTEX_BUFFER_SLOTS {
        return Err(format!(
            "VertexLayout has {} buffers, and a render pass has {VERTEX_BUFFER_SLOTS} slots \
             for them.",
            buffers.len() / 3
        ));
    }
    if attributes.len() / 3 > MAX_ATTRIBUTES {
        return Err(format!(
            "VertexLayout has {} attributes, and a pipeline takes {MAX_ATTRIBUTES}.",
            attributes.len() / 3
        ));
    }
    let mut strides = Vec::with_capacity(buffers.len() / 3);
    let mut instanced = Vec::with_capacity(buffers.len() / 3);
    let mut made: Vec<Attribute> = Vec::with_capacity(attributes.len() / 3);
    let mut rows = attributes.chunks_exact(3);
    let mut name_cursor = 0usize;
    for (buffer_index, buffer) in buffers.chunks_exact(3).enumerate() {
        let (stride, count, step_mode) = (buffer[0], buffer[1], buffer[2]);
        if stride <= 0 {
            return Err(format!(
                "VertexBuffer.strideInBytes must be positive (got {stride}) on buffer at index \
                 {buffer_index}."
            ));
        }
        let stride = u32::try_from(stride)
            .ok()
            .filter(|s| *s <= MAX_STRIDE)
            .ok_or_else(|| {
                format!(
                    "VertexBuffer.strideInBytes must be at most {MAX_STRIDE} (got {stride}) on \
                     buffer at index {buffer_index}."
                )
            })?;
        let instance = match step_mode {
            0 => false,
            1 => true,
            _ => {
                return Err(format!(
                    "VertexBuffer.stepMode is out of range (got {step_mode}) on buffer at index \
                     {buffer_index}."
                ));
            }
        };
        if count < 0 {
            return Err(
                "Internal error: attribute count overruns the packed attributes blob.".to_owned(),
            );
        }
        // The byte ranges of this buffer's attributes, which may not overlap.
        let mut ranges: Vec<(&str, u32, u32)> = Vec::new();
        for _ in 0..count {
            let Some(row) = rows.next() else {
                return Err(
                    "Internal error: attribute count overruns the packed attributes blob."
                        .to_owned(),
                );
            };
            let (offset, format_index, name_length) = (row[0], row[1], row[2]);
            let name = usize::try_from(name_length)
                .ok()
                .filter(|n| *n > 0)
                .and_then(|n| name_cursor.checked_add(n))
                .and_then(|end| names.get(name_cursor..end))
                .ok_or("Internal error: attribute name overruns the packed names blob.")?;
            name_cursor += name.len();
            let name = std::str::from_utf8(name)
                .map_err(|_| "Internal error: an attribute name is not text.".to_owned())?;
            let Ok(offset) = u32::try_from(offset) else {
                return Err(format!(
                    "VertexAttribute '{name}' offsetInBytes must be non-negative (got {offset})."
                ));
            };
            let Some((scalar, components)) = format(format_index) else {
                return Err(format!(
                    "VertexAttribute '{name}' format index {format_index} is out of range."
                ));
            };
            let bytes = 4 * components;
            let end = offset.checked_add(bytes).filter(|end| *end <= stride);
            let Some(end) = end else {
                return Err(format!(
                    "VertexAttribute '{name}' (offset {offset} + {bytes} bytes) overruns stride \
                     of {stride} on buffer at index {buffer_index}."
                ));
            };
            if let Some((other, begin, other_end)) =
                ranges.iter().find(|(_, b, e)| offset < *e && *b < end)
            {
                return Err(format!(
                    "VertexAttribute '{name}' (bytes [{offset}, {end})) overlaps VertexAttribute \
                     '{other}' (bytes [{begin}, {other_end})) on buffer at index {buffer_index}."
                ));
            }
            ranges.push((name, offset, end));
            let Some(input) = vertex.inputs.iter().find(|i| i.name == name) else {
                return Err(format!(
                    "VertexAttribute name '{name}' does not match any input declared by the \
                     bound vertex shader."
                ));
            };
            if scalar_of(input) != Some(scalar) {
                return Err(format!(
                    "VertexAttribute '{name}' format does not match the vertex shader's \
                     declared input type."
                ));
            }
            made.push(Attribute {
                location: input.location,
                // Under sixteen: checked above.
                buffer: buffer_index as u32,
                scalar,
                components,
                offset,
            });
        }
        strides.push(stride);
        instanced.push(instance);
    }
    if rows.next().is_some() {
        return Err(
            "Internal error: attributes blob has trailing rows not consumed by any buffer."
                .to_owned(),
        );
    }
    if name_cursor != names.len() {
        return Err("Internal error: attribute names blob has trailing bytes.".to_owned());
    }
    distinct_locations(&made)?;
    // The engine leaves an input no attribute feeds to the driver, which
    // reads it from wherever it likes. Here it is named.
    if let Some(unfed) = vertex
        .inputs
        .iter()
        .find(|input| !made.iter().any(|a| a.location == input.location))
    {
        return Err(format!(
            "Vertex shader input '{}' has no VertexAttribute in the VertexLayout.",
            unfed.name
        ));
    }
    Ok((strides, instanced, made))
}

/// What the two shaders read besides vertices, as one list: the device has
/// one set of bindings for both.
fn bindings(vertex: &Stage, fragment: &Stage) -> Result<Vec<Binding>, String> {
    let mut all: Vec<Binding> = Vec::new();
    for (stage, is_fragment) in [(vertex, false), (fragment, true)] {
        let blocks = stage.blocks.iter().map(|b| {
            let reads = b.reads();
            (
                &b.name,
                b.set,
                b.binding,
                false,
                b.bytes.max(reads),
                reads,
                View::Other,
            )
        });
        let textures = stage
            .textures
            .iter()
            .map(|t| (&t.name, t.set, t.binding, true, 0, 0, t.view));
        let mut own: Vec<u32> = Vec::new();
        for (name, set, binding, texture, bytes, reads, view) in blocks.chain(textures) {
            if set != 0 {
                return Err(format!(
                    "Uniform '{name}' is in descriptor set {set}; a pipeline here has set 0 \
                     alone."
                ));
            }
            if own.contains(&binding) {
                return Err(format!(
                    "Two uniforms of one shader are at binding {binding}, '{name}' among them."
                ));
            }
            own.push(binding);
            match all.iter_mut().find(|b| b.binding == binding) {
                // Both shaders read it: one thing, if they agree what it is.
                // A texture both read must be sampled alike: one view of
                // it is bound for both.
                Some(shared) if shared.texture && texture && shared.view != view => {
                    return Err(format!(
                        "Binding {binding} is sampled as one kind of texture by one shader and \
                         as another by the other ('{name}')."
                    ));
                }
                Some(shared) if shared.texture == texture => {
                    shared.fragment = true;
                    shared.bytes = shared.bytes.max(bytes);
                    shared.reads = shared.reads.max(reads);
                }
                Some(_) => {
                    return Err(format!(
                        "Binding {binding} is a uniform block to one shader and a texture to \
                         the other ('{name}')."
                    ));
                }
                None => all.push(Binding {
                    binding,
                    texture,
                    vertex: !is_fragment,
                    fragment: is_fragment,
                    bytes,
                    reads,
                    view,
                }),
            }
        }
    }
    Ok(all)
}

/// The pipeline two shaders and a layout make, or why they make none.
/// `layout` is the application's three blobs, if it gave a layout.
fn describe(
    vertex: Arc<Stage>,
    fragment: Arc<Stage>,
    layout: Option<(&[i32], &[i32], &[u8])>,
) -> Result<PipelineSpec, String> {
    // `ValidateRenderPipelineShaderStages`'s words.
    if vertex.stage != Kind::Vertex {
        return Err("The shader given for the vertex stage is not a vertex shader.".to_owned());
    }
    if fragment.stage != Kind::Fragment {
        return Err("The shader given for the fragment stage is not a fragment shader.".to_owned());
    }
    let (strides, instanced, attributes) = match layout {
        Some((buffers, attributes, names)) => custom_layout(&vertex, buffers, attributes, names)?,
        None => {
            // The shader's own: every slot read once a vertex.
            let (strides, attributes) = default_layout(&vertex)?;
            let instanced = vec![false; strides.len()];
            (strides, instanced, attributes)
        }
    };
    let bindings = bindings(&vertex, &fragment)?;
    Ok(PipelineSpec {
        vertex,
        fragment,
        strides,
        instanced,
        attributes,
        bindings,
    })
}

/// A `ByteData`'s bytes as 32-bit numbers, three to a row.
fn rows(bytes: &[u8]) -> Option<Vec<i32>> {
    if !bytes.len().is_multiple_of(12) {
        return None;
    }
    Some(
        bytes
            .chunks_exact(4)
            .map(|b| i32::from_ne_bytes([b[0], b[1], b[2], b[3]]))
            .collect(),
    )
}

/// # Safety
/// The isolate is current with an API scope open.
unsafe fn string(msg: &str) -> sys::Dart_Handle {
    // SAFETY: per this function's contract.
    unsafe { sys::Dart_NewStringFromUTF8(msg.as_ptr(), msg.len() as isize) }
}

/// `Handle Function(Handle, Pointer<Void>, Pointer<Void>, Pointer<Void>,
/// Handle, Handle, Handle)`: null, or why there is no pipeline.
///
/// The engine gives each shader to the device here and builds the pipeline
/// itself at the first draw that uses it. This checks everything the two
/// shaders' reflection can say and sends the rest to the device, which
/// compiles them; what it then refuses is the answer of the first draw
/// with the pipeline. It draws with the shaders as they are now: a bundle
/// read again changes the next pipeline made, and not this one.
#[no_mangle]
pub extern "C" fn InternalFlutterGpu_RenderPipeline_Initialize(
    wrapper: sys::Dart_Handle,
    context: *mut c_void,
    vertex_shader: *mut c_void,
    fragment_shader: *mut c_void,
    buffer_layouts: sys::Dart_Handle,
    attributes: sys::Dart_Handle,
    attribute_names: sys::Dart_Handle,
) -> sys::Dart_Handle {
    // SAFETY: a Handle-parameter native: isolate current, scope open, with
    // the VM's pointers for the context and the two shaders.
    guard(unsafe { args::null() }, || unsafe {
        if super::context::device_of(context).is_none() {
            return string("RenderPipeline: no GpuContext.");
        }
        let (Some(vertex), Some(fragment)) = (
            super::shader::stage_of(vertex_shader),
            super::shader::stage_of(fragment_shader),
        ) else {
            return string("RenderPipeline: a shader that is not one.");
        };
        let given = [buffer_layouts, attributes, attribute_names].map(|h| !sys::Dart_IsNull(h));
        if given.iter().any(|g| *g != given[0]) {
            return string(
                "VertexLayout requires buffer layouts, attributes, and attribute names to be \
                 provided together.",
            );
        }
        let blobs = if given[0] {
            let (Some(buffers), Some(attributes), Some(names)) = (
                args::bytes(buffer_layouts),
                args::bytes(attributes),
                args::bytes(attribute_names),
            ) else {
                return string("VertexLayout: the layout is not ByteData.");
            };
            let Some(buffers) = rows(&buffers) else {
                return string("Internal error: buffer layouts ByteData has invalid length.");
            };
            let Some(attributes) = rows(&attributes) else {
                return string("Internal error: attributes ByteData has invalid length.");
            };
            Some((buffers, attributes, names))
        } else {
            None
        };
        let layout = blobs.as_ref().map(|(b, a, n)| (&b[..], &a[..], &n[..]));
        let spec = match describe(vertex, fragment, layout) {
            Ok(spec) => spec,
            Err(why) => return string(&why),
        };
        let Some(pipeline) = Pipeline::new(spec) else {
            return string(&format!(
                "RenderPipeline: there are {MAX_PIPELINES} already, the most there may be."
            ));
        };
        let (id, spec) = (pipeline.id, Arc::clone(&pipeline.spec));
        if let Err(e) = peer::attach(wrapper, pipeline, 0) {
            return string(&format!("RenderPipeline: {e}"));
        }
        // Clean, as the engine has them once they are registered; and
        // remembered, since the device has yet to make the pipeline and
        // what it refuses makes them dirty again ([`not_made`]). Before the
        // command is sent: the device may refuse it before this returns.
        let made: Vec<(Handle, u64)> = [vertex_shader, fragment_shader]
            .into_iter()
            .filter_map(|raw| super::shader::made_into_a_pipeline(raw))
            .collect();
        made_of(id, made);
        // After the peer: from here the object's end is what destroys it.
        if !super::send(Command::CreatePipeline { id, spec }) {
            // Never sent, so no pipeline was made of them.
            not_made(id);
            return string("RenderPipeline: there is no device to make it.");
        }
        args::null()
    })
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;
    use crate::gpu::bundle::{Block, Sampled, View};

    fn input(name: &str, location: u32, vec_size: u32, offset: u32) -> Input {
        Input {
            name: name.to_owned(),
            location,
            component_bytes: 4,
            float: true,
            signed: true,
            vec_size,
            columns: 1,
            offset,
        }
    }

    /// A vertex shader reading a position, three floats, and a coordinate,
    /// two, with a block at binding 0.
    pub(crate) fn vertex() -> Stage {
        Stage {
            stage: Kind::Vertex,
            entrypoint: "v".to_owned(),
            inputs: vec![input("position", 0, 3, 0), input("uv", 1, 2, 12)],
            blocks: vec![Block {
                name: "FrameInfo".to_owned(),
                set: 0,
                binding: 0,
                bytes: 64,
                members: Vec::new(),
            }],
            textures: Vec::new(),
            writes: [0; crate::gpu::bundle::LOCATIONS],
            spirv: vec![1, 2, 3, 4],
        }
    }

    /// A fragment shader with a block at binding 64 and a texture at 65.
    pub(crate) fn fragment() -> Stage {
        Stage {
            stage: Kind::Fragment,
            entrypoint: "f".to_owned(),
            inputs: Vec::new(),
            blocks: vec![Block {
                name: "FragInfo".to_owned(),
                set: 0,
                binding: 64,
                bytes: 16,
                members: Vec::new(),
            }],
            textures: vec![Sampled {
                name: "tex".to_owned(),
                set: 0,
                binding: 65,
                view: View::Texture2D,
            }],
            // Every attachment a pass may have.
            writes: [crate::gpu::bundle::ALL_COMPONENTS; crate::gpu::bundle::LOCATIONS],
            spirv: vec![5, 6, 7, 8],
        }
    }

    /// The pipeline of `vertex` and `fragment` with the shaders' own layout.
    pub(crate) fn describe_for_test(vertex: Stage, fragment: Stage) -> PipelineSpec {
        describe(Arc::new(vertex), Arc::new(fragment), None).expect("a pipeline")
    }

    pub(crate) fn spec() -> PipelineSpec {
        describe(Arc::new(vertex()), Arc::new(fragment()), None).expect("a pipeline")
    }

    /// A buffer of a layout: its stride, its step mode, and each
    /// attribute's name, offset and format.
    type Buffer<'a> = (i32, i32, &'a [(&'a str, i32, i32)]);

    /// The three blobs `RenderPipeline._packVertexLayout` makes.
    fn packed(buffers: &[Buffer<'_>]) -> (Vec<i32>, Vec<i32>, Vec<u8>) {
        let (mut b, mut a, mut n) = (Vec::new(), Vec::new(), Vec::new());
        for (stride, step, attributes) in buffers {
            b.extend([*stride, attributes.len() as i32, *step]);
            for (name, offset, format) in *attributes {
                a.extend([*offset, *format, name.len() as i32]);
                n.extend(name.bytes());
            }
        }
        (b, a, n)
    }

    fn custom(buffers: &[Buffer<'_>]) -> Result<PipelineSpec, String> {
        let (b, a, n) = packed(buffers);
        describe(Arc::new(vertex()), Arc::new(fragment()), Some((&b, &a, &n)))
    }

    /// With no layout given, the shader's own: one buffer, each input where
    /// its compiler put it, and the two shaders' uniforms as one list.
    #[test]
    fn a_pipeline_has_its_shader_s_layout_unless_given_one() {
        let spec = spec();
        assert_eq!(spec.strides, [20]);
        assert_eq!(
            spec.attributes,
            [
                Attribute {
                    location: 0,
                    buffer: 0,
                    scalar: Scalar::Float,
                    components: 3,
                    offset: 0
                },
                Attribute {
                    location: 1,
                    buffer: 0,
                    scalar: Scalar::Float,
                    components: 2,
                    offset: 12
                },
            ]
        );
        let binding = |binding, texture, fragment: bool, bytes, view| Binding {
            binding,
            texture,
            vertex: !fragment,
            fragment,
            bytes,
            // The fixtures' blocks say nothing of their members.
            reads: bytes,
            view,
        };
        assert_eq!(
            spec.bindings,
            [
                binding(0, false, false, 64, View::Other),
                binding(64, false, true, 16, View::Other),
                binding(65, true, true, 0, View::Texture2D)
            ]
        );
        // A shader with no inputs has no buffer.
        let mut bare = vertex();
        bare.inputs.clear();
        let spec = describe(Arc::new(bare), Arc::new(fragment()), None).unwrap();
        assert!(spec.strides.is_empty() && spec.attributes.is_empty());
    }

    /// A layout that is given names each input, in whichever buffer and at
    /// whatever offset, and is the engine's refusal where it has one.
    #[test]
    fn a_given_layout_is_checked_as_the_engine_checks_it() {
        // float32x3 is format 2 and float32x2 format 1.
        let spec = custom(&[(12, 0, &[("position", 0, 2)]), (16, 0, &[("uv", 8, 1)])]).unwrap();
        assert_eq!(spec.strides, [12, 16]);
        assert_eq!(spec.instanced, [false, false]);
        // A buffer read once an instance (`VertexStepMode.instance`, 1).
        let spec = custom(&[(12, 0, &[("position", 0, 2)]), (16, 1, &[("uv", 8, 1)])]).unwrap();
        assert_eq!(spec.instanced, [false, true]);
        assert_eq!(
            spec.attributes[1],
            Attribute {
                location: 1,
                buffer: 1,
                scalar: Scalar::Float,
                components: 2,
                offset: 8
            }
        );

        let refused = |buffers: &[Buffer<'_>], with: &str| {
            let why = custom(buffers).expect_err(with);
            assert!(why.contains(with), "{why:?} does not say {with:?}");
        };
        let both: &[(&str, i32, i32)] = &[("position", 0, 2), ("uv", 12, 1)];
        refused(&[(0, 0, both)], "strideInBytes must be positive");
        refused(&[(4096, 0, both)], "strideInBytes must be at most 2048");
        refused(&[(20, 2, both)], "stepMode is out of range");
        refused(&[(16, 0, both)], "overruns stride of 16");
        refused(
            &[(20, 0, &[("position", 0, 2), ("uv", 8, 1)])],
            "overlaps VertexAttribute 'position'",
        );
        refused(
            &[(20, 0, &[("position", -4, 2), ("uv", 12, 1)])],
            "offsetInBytes must be non-negative",
        );
        refused(
            &[(20, 0, &[("position", 0, 12), ("uv", 12, 1)])],
            "format index 12 is out of range",
        );
        refused(
            &[(20, 0, &[("position", 0, 2), ("color", 12, 1)])],
            "does not match any input",
        );
        // uint32x3 for three floats.
        refused(
            &[(20, 0, &[("position", 0, 6), ("uv", 12, 1)])],
            "format does not match",
        );
        refused(
            &[(20, 0, &[("position", 0, 2), ("position", 12, 1)])],
            "Two vertex shader inputs are at location 0",
        );
        refused(
            &[(20, 0, &[("position", 0, 2)])],
            "'uv' has no VertexAttribute",
        );
    }

    /// Blobs that are not what the Dart side packs are refused, whatever
    /// their numbers: nothing is read past their ends.
    #[test]
    fn blobs_that_are_not_a_layout_are_refused() {
        let v = || Arc::new(vertex());
        let f = || Arc::new(fragment());
        let refused = |b: &[i32], a: &[i32], n: &[u8]| {
            assert!(describe(v(), f(), Some((b, a, n))).is_err(), "{b:?} {a:?}");
        };
        // More attributes than rows, a name longer than the names, a name
        // of no length, a count below zero, rows no buffer takes, and names
        // left over.
        refused(&[20, 2, 0], &[0, 2, 8], b"position");
        refused(&[20, 1, 0], &[0, 2, 9], b"position");
        refused(&[20, 1, 0], &[0, 2, 0], b"");
        refused(&[20, -1, 0], &[], b"");
        refused(&[20, i32::MAX, 0], &[0, 2, 8], b"position");
        refused(&[20, 0, 0], &[0, 2, 8], b"position");
        refused(&[20, 1, 0], &[0, 2, 8], b"positionuv");
        refused(&[20, 1, 0], &[0, 2, i32::MAX], b"position");
        refused(&[20, 1, 0], &[0, 2, 2], &[0xff, 0xfe]);
        // More buffers than a pass has slots, and more attributes than a
        // device takes.
        refused(&[20, 0, 0].repeat(17), &[], b"");
        refused(&[20, 17, 0], &[0, 0, 1].repeat(17), &[b'a'; 17]);
        assert_eq!(rows(&[0; 12]), Some(vec![0, 0, 0]));
        assert_eq!(rows(&[0; 8]), None);
        assert_eq!(rows(&[]), Some(Vec::new()));
    }

    /// Shaders that do not make a pipeline are refused in words: the wrong
    /// stages, an input no attribute can be, and uniforms that collide.
    #[test]
    fn shaders_that_make_no_pipeline_are_refused() {
        let refused = |vertex: Stage, fragment: Stage, with: &str| {
            let why = describe(Arc::new(vertex), Arc::new(fragment), None).expect_err(with);
            assert!(why.contains(with), "{why:?} does not say {with:?}");
        };
        refused(fragment(), fragment(), "not a vertex shader");
        refused(vertex(), vertex(), "not a fragment shader");

        let mut matrix = vertex();
        matrix.inputs[0].columns = 4;
        refused(matrix, fragment(), "'position' is of a type");
        let mut double = vertex();
        double.inputs[1].component_bytes = 8;
        refused(double, fragment(), "'uv' is of a type");
        let mut outside = vertex();
        outside.inputs[1].offset = 16;
        refused(outside, fragment(), "'uv' lies outside");
        let mut wraps = vertex();
        wraps.inputs[1].offset = u32::MAX;
        refused(wraps, fragment(), "'uv' lies outside");
        let mut twice = vertex();
        twice.inputs[1].location = 0;
        refused(twice, fragment(), "at location 0");

        let mut set = fragment();
        set.textures[0].set = 1;
        refused(vertex(), set, "descriptor set 1");
        let mut same = fragment();
        same.textures[0].binding = 64;
        refused(vertex(), same, "at binding 64");
        let mut clash = fragment();
        clash.textures[0].binding = 0;
        refused(vertex(), clash, "Binding 0 is a uniform block to one");

        // A texture both read must be sampled as the same kind by both.
        let mut seen = vertex();
        seen.textures = fragment().textures;
        let mut cube = fragment();
        cube.textures[0].view = View::Cube;
        refused(seen, cube, "Binding 65 is sampled as one kind of texture");

        // A block both shaders read is one binding.
        let mut shared = fragment();
        shared.blocks[0].binding = 0;
        let spec = describe(Arc::new(vertex()), Arc::new(shared), None).unwrap();
        assert_eq!(
            spec.bindings[0],
            Binding {
                binding: 0,
                texture: false,
                vertex: true,
                fragment: true,
                // The larger of the two shaders' blocks.
                bytes: 64,
                reads: 64,
                view: View::Other,
            }
        );
        assert_eq!(spec.bindings.len(), 2);
    }

    /// A shader is clean once a pipeline is made of it, and dirty again if
    /// the device then refuses that pipeline; a refusal of anything else,
    /// or of a pipeline that is gone, changes nothing. One that two
    /// pipelines are made of stays clean when the device refuses either,
    /// and is dirty when it has refused both (#135).
    #[test]
    fn a_pipeline_the_device_refuses_leaves_its_shaders_dirty() {
        use crate::gpu::shader::{change_for_test, handle_for_test, is_dirty, made};
        let (vertex, fragment) = (handle_for_test(), handle_for_test());
        assert!(is_dirty(&vertex) && is_dirty(&fragment), "from the start");
        let pipeline = Pipeline::of_spec(spec());
        made_of(pipeline.id, vec![made(&vertex), made(&fragment)]);
        assert!(!is_dirty(&vertex) && !is_dirty(&fragment));
        not_made(pipeline.id + 1);
        assert!(!is_dirty(&vertex) && !is_dirty(&fragment));
        crate::gpu::failed(pipeline.id + 1);
        assert!(!is_dirty(&vertex));
        not_made(pipeline.id);
        assert!(is_dirty(&vertex) && is_dirty(&fragment));

        // Two pipelines share the vertex shader: refused one, it is clean
        // on the strength of the other; said twice, that one is counted
        // once; refused both, it is dirty.
        let (shared, one, other) = (handle_for_test(), handle_for_test(), handle_for_test());
        let (first, second) = (Pipeline::of_spec(spec()), Pipeline::of_spec(spec()));
        made_of(first.id, vec![made(&shared), made(&one)]);
        made_of(second.id, vec![made(&shared), made(&other)]);
        not_made(first.id);
        not_made(first.id);
        assert!(!is_dirty(&shared), "the second was made of it");
        assert!(is_dirty(&one) && !is_dirty(&other));
        not_made(second.id);
        assert!(is_dirty(&shared) && is_dirty(&other));

        // A pipeline that is gone was still made: its shaders stay clean.
        let kept = handle_for_test();
        let id = {
            let pipeline = Pipeline::of_spec(spec());
            made_of(pipeline.id, vec![made(&kept), made(&handle_for_test())]);
            pipeline.id
        };
        assert!(shaders(|s| !s.contains_key(&id)));
        not_made(id);
        assert!(!is_dirty(&kept), "a pipeline that is gone is not heard of");

        // A pipeline of the module a shader had before its bundle gave it
        // another, refused late, is none of the new one's: one made of
        // that since still counts.
        let reloaded = handle_for_test();
        let old = Pipeline::of_spec(spec());
        made_of(old.id, vec![made(&reloaded)]);
        change_for_test(&reloaded);
        assert!(is_dirty(&reloaded), "no pipeline of its new module");
        let new = Pipeline::of_spec(spec());
        made_of(new.id, vec![made(&reloaded)]);
        not_made(old.id);
        assert!(!is_dirty(&reloaded));
        not_made(new.id);
        assert!(is_dirty(&reloaded));
    }

    #[test]
    fn a_vertex_format_is_a_scalar_and_a_count() {
        assert_eq!(format(0), Some((Scalar::Float, 1)));
        assert_eq!(format(3), Some((Scalar::Float, 4)));
        assert_eq!(format(4), Some((Scalar::Uint, 1)));
        assert_eq!(format(11), Some((Scalar::Sint, 4)));
        assert_eq!(format(12), None);
        assert_eq!(format(-1), None);
    }
}
