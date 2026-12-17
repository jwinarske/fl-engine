// Derived in part from Flutter's lib/gpu/shader_library.cc and
// impeller/shader_bundle/shader_bundle.fbs, Copyright 2013 The Flutter
// Authors. Used under the BSD-3-Clause license in LICENSES/LICENSE-flutter.

//! impellerc's shader bundles: the `IPSB` flatbuffer `ShaderLibrary` is
//! made from, read as `lib/gpu/shader_library.cc` reads it.
//!
//! The schema is `shader_bundle.fbs`, format version 2. A bundle is bytes
//! an application supplies, an asset or a `ByteData`, so every offset is
//! bounds checked and every count is held to a limit: a malformed one is
//! refused, never read past its end.
//!
//! Nor is it made larger than it is. A flatbuffer's offsets may all point
//! at one thing, so a vector of four thousand shaders can be one shader
//! four thousand times, each with a thousand blocks that are one block: a
//! few kilobytes that read as gigabytes. What is read is held to what the
//! file could honestly hold (`Budget`): no more tables than its bytes
//! have room for, and no more bytes copied out of it than twice its own.
//!
//! Only the Vulkan stage of each shader is read. It is the one drawn with.
//! On macOS a package may have trimmed the bundle to its Metal stages,
//! knowing no engine that draws with another there; fl-shader writes the
//! Vulkan stage in the Metal one's place as well on a Mac, so of a shader
//! with no Vulkan stage, a Metal desktop one that holds SPIR-V is read.

use std::cell::Cell;

use crate::flatbuffer::{Buf, Table};

const IDENTIFIER: &[u8; 4] = b"IPSB";
/// `ShaderBundleFormatVersion.kVersion`.
const FORMAT_VERSION: u32 = 2;
/// `Shader.metal_desktop`.
const METAL_DESKTOP: usize = 2;
/// `Shader.vulkan`.
const VULKAN: usize = 5;
/// `kOptimizedOutBinding`: a uniform the compiler dropped from the stage,
/// which has no slot.
const OPTIMIZED_OUT: u64 = u32::MAX as u64;

/// The most shaders a bundle may hold, and the most inputs, blocks,
/// members and textures a shader may: far past any real one.
const MAX_SHADERS: usize = 4096;
const MAX_ENTRIES: usize = 1024;

/// What a bundle of some size may cost to read.
///
/// The limits above are each of one vector, and offsets that all point at
/// one table multiply them. This is of the whole bundle: every table that
/// is looked at and every byte that is copied out is counted, and a file
/// that asks for more than it could hold if nothing in it were shared is
/// malformed.
struct Budget {
    tables: Cell<usize>,
    bytes: Cell<usize>,
}

impl Budget {
    fn of(len: usize) -> Self {
        Self {
            // A table is four bytes at least: the offset to its vtable.
            tables: Cell::new(len / 4),
            // Twice, since a compiler may write a name once and point at it
            // from each place it is used.
            bytes: Cell::new(len.saturating_mul(2)),
        }
    }

    fn spend(left: &Cell<usize>, n: usize) -> Option<()> {
        left.set(left.get().checked_sub(n)?);
        Some(())
    }

    /// One more table looked at.
    fn table(&self) -> Option<()> {
        Self::spend(&self.tables, 1)
    }

    /// `bytes` copied out, as they are.
    fn copy(&self, bytes: &[u8]) -> Option<Vec<u8>> {
        Self::spend(&self.bytes, bytes.len())?;
        Some(bytes.to_vec())
    }

    /// A string copied out.
    fn string(&self, table: Table<'_>, field: usize) -> Option<Option<String>> {
        match table.bytes(field)? {
            Some(bytes) => Some(Some(String::from_utf8(self.copy(bytes)?).ok()?)),
            None => Some(None),
        }
    }
}
/// A SPIR-V module's first word.
const SPIRV_MAGIC: u32 = 0x0723_0203;

/// `ShaderStage`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Stage {
    Vertex,
    Fragment,
}

/// A vertex input (`ShaderInput`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Input {
    pub name: String,
    pub location: u32,
    /// The bytes one component takes (`SizeOfInputType`).
    pub component_bytes: u32,
    /// Whether its components are floats, and not integers.
    pub float: bool,
    /// Whether its components have a sign: a float's, and a signed
    /// integer's.
    pub signed: bool,
    pub vec_size: u32,
    pub columns: u32,
    /// Its offset in a vertex laid out as the stage declares its inputs.
    pub offset: u32,
}

impl Input {
    /// The bytes it takes in a vertex.
    pub fn bytes(&self) -> u32 {
        self.component_bytes * self.vec_size * self.columns
    }
}

/// A member of a uniform block (`ShaderUniformStructField`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Member {
    pub name: String,
    pub offset: u32,
    /// The bytes of the whole member, every element of an array.
    pub bytes: u32,
}

/// A uniform block (`ShaderUniformStruct`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Block {
    pub name: String,
    pub set: u32,
    pub binding: u32,
    /// Its size with all its padding.
    pub bytes: u32,
    pub members: Vec<Member>,
}

impl Block {
    /// The bytes a shader reads of it: as far as its last member ends, or
    /// all of it where its members are not known. A range bound to it must
    /// hold that much.
    pub fn reads(&self) -> u32 {
        self.members
            .iter()
            .filter_map(|m| m.offset.checked_add(m.bytes))
            .max()
            .unwrap_or(self.bytes)
    }
}

/// A sampled texture (`ShaderUniformTexture`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Sampled {
    pub name: String,
    pub set: u32,
    pub binding: u32,
    /// What the shader reads it as, from the module: the bundle says only
    /// that it is a texture.
    pub view: View,
}

/// What a shader samples a texture as: the image type of the variable at
/// its set and binding (#161).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum View {
    /// A `sampler2D`: floats, which every format but `s8UInt` reads as (a
    /// depth and stencil texture is sampled through its depth).
    Texture2D,
    /// A `samplerCube`, of floats.
    Cube,
    /// A `sampler2DArray`, of floats: an array texture's layers (#121).
    Texture2DArray,
    /// A `usampler2D`: unsigned integers, which only an `s8UInt` texture's
    /// stencil reads as.
    Stencil2D,
    /// Anything else, or no such variable: an array, a 3D or a multisampled
    /// image, a signed integer one, and a shadow sampler, which compares and
    /// which no Flutter GPU sampler does. No texture here is bound to it.
    Other,
}

// SPIR-V opcodes, decorations, dimensions and the like that `views` and
// `writes` read.
const OP_ENTRY_POINT: u32 = 15;
const OP_TYPE_INT: u32 = 21;
const OP_TYPE_FLOAT: u32 = 22;
const OP_TYPE_VECTOR: u32 = 23;
const OP_TYPE_IMAGE: u32 = 25;
const OP_TYPE_SAMPLED_IMAGE: u32 = 27;
const OP_TYPE_ARRAY: u32 = 28;
const OP_TYPE_POINTER: u32 = 32;
const OP_CONSTANT: u32 = 43;
const OP_FUNCTION_CALL: u32 = 57;
const OP_VARIABLE: u32 = 59;
const OP_STORE: u32 = 62;
const OP_COPY_MEMORY: u32 = 63;
const OP_ACCESS_CHAIN: u32 = 65;
const OP_IN_BOUNDS_ACCESS_CHAIN: u32 = 66;
const OP_DECORATE: u32 = 71;
const DECORATION_LOCATION: u32 = 30;
const DECORATION_COMPONENT: u32 = 31;
const DECORATION_INDEX: u32 = 32;
const DECORATION_BINDING: u32 = 33;
const DECORATION_DESCRIPTOR_SET: u32 = 34;
const STORAGE_OUTPUT: u32 = 3;
const EXECUTION_FRAGMENT: u32 = 4;
const DIM_2D: u32 = 1;
const DIM_CUBE: u32 = 3;

/// What each of a module's image variables is sampled as, by its set and
/// binding; `None` if the module's instructions run past its end. The
/// module is whole words with the magic first.
///
/// impellerc declares each texture as one variable of a combined image and
/// sampler, or of an image alone; either way its image type says the
/// dimension, whether it is an array or multisampled, what it reads as and
/// whether it compares (a shadow sampler).
fn views(spirv: &[u8]) -> Option<std::collections::HashMap<(u32, u32), View>> {
    use std::collections::{HashMap, HashSet};
    let words: Vec<u32> = spirv
        .chunks_exact(4)
        .map(|w| u32::from_le_bytes([w[0], w[1], w[2], w[3]]))
        .collect();
    // An image type's view; a sampled image's, through its image; a
    // pointer's, through what it points at. A variable's, through its type,
    // is kept with it.
    let mut views: HashMap<u32, View> = HashMap::new();
    // What an image's texels read as: 32-bit floats, or 32-bit unsigned
    // integers, the only ones a texture here is read as.
    let mut floats: HashSet<u32> = HashSet::new();
    let mut unsigned: HashSet<u32> = HashSet::new();
    let mut sets: HashMap<u32, u32> = HashMap::new();
    let mut bindings: HashMap<u32, u32> = HashMap::new();
    let mut variables: Vec<(u32, View)> = Vec::new();
    let mut at = 5;
    while at < words.len() {
        let count = (words[at] >> 16) as usize;
        let op = words[at] & 0xffff;
        if count == 0 {
            return None;
        }
        let args = words.get(at + 1..at.checked_add(count)?)?;
        match (op, args) {
            // Result, width.
            (OP_TYPE_FLOAT, [id, 32, ..]) => {
                floats.insert(*id);
            }
            // Result, width, signedness.
            (OP_TYPE_INT, [id, 32, 0]) => {
                unsigned.insert(*id);
            }
            // Result, sampled type, dim, depth (1 compares), arrayed,
            // multisampled, sampled (2 is a storage image, never one).
            (OP_TYPE_IMAGE, [id, texel, dim, depth, arrayed, ms, sampled, ..]) => {
                let float = floats.contains(texel) && *sampled != 2;
                let unsigned = unsigned.contains(texel) && *sampled != 2;
                let view = match (*dim, *arrayed, *ms, *depth == 1) {
                    (DIM_2D, 0, 0, false) if float => View::Texture2D,
                    (DIM_CUBE, 0, 0, false) if float => View::Cube,
                    (DIM_2D, 1, 0, false) if float => View::Texture2DArray,
                    (DIM_2D, 0, 0, false) if unsigned => View::Stencil2D,
                    _ => View::Other,
                };
                views.insert(*id, view);
            }
            (OP_TYPE_SAMPLED_IMAGE, [id, image]) | (OP_TYPE_POINTER, [id, _, image]) => {
                if let Some(view) = views.get(image).copied() {
                    views.insert(*id, view);
                }
            }
            (OP_VARIABLE, [ty, id, ..]) => {
                if let Some(view) = views.get(ty).copied() {
                    variables.push((*id, view));
                }
            }
            (OP_DECORATE, [id, DECORATION_DESCRIPTOR_SET, set]) => {
                sets.insert(*id, *set);
            }
            (OP_DECORATE, [id, DECORATION_BINDING, binding]) => {
                bindings.insert(*id, *binding);
            }
            _ => {}
        }
        at += count;
    }
    Some(
        variables
            .into_iter()
            .filter_map(|(id, view)| Some(((*sets.get(&id)?, *bindings.get(&id)?), view)))
            .collect(),
    )
}

/// The locations a fragment stage's outputs are read at: more than any pass
/// has color attachments.
pub const LOCATIONS: usize = 32;

/// Every component a location has.
pub const ALL_COMPONENTS: u8 = 0b1111;

/// The components a fragment module writes of each color attachment: at
/// each location below 32, a bit for each of the four components an output
/// there has, and nothing where there is none. `None` if the module's
/// instructions run past its end. The module is whole words with the magic
/// first.
///
/// A fragment stage's output at a location is what it writes to the color
/// attachment of that number. Counted is an output that is the fragment
/// entry point's, is of floats, as every color format here is read, and is
/// stored to somewhere in the module: one declared and never written leaves
/// its attachment as undefined as none at all. It writes as many components
/// as its vector has, or one, from the component it is decorated with, or
/// the first: `out vec3` leaves an attachment's alpha to the device (#178).
/// An output that is an array is at as many locations as it has elements,
/// from its own. One with no location, the depth a shader writes among
/// them, is no attachment's, and neither is the second color of a blend
/// with two sources (`index = 1`).
///
/// Not told apart: an output stored on some paths and not others, one of
/// which some components alone are ever stored, and one a part of which is
/// named and only read.
pub(crate) fn writes(spirv: &[u8]) -> Option<[u8; LOCATIONS]> {
    use std::collections::{HashMap, HashSet};
    let words: Vec<u32> = spirv
        .chunks_exact(4)
        .map(|w| u32::from_le_bytes([w[0], w[1], w[2], w[3]]))
        .collect();
    // A 32-bit constant's value; the float types, scalars and the vectors
    // and arrays of them; how many components one has, where more than
    // one; how many locations a type takes, where more than one; a pointer
    // type's pointee; and each output variable's pointer type, location,
    // first component and index.
    let mut constants: HashMap<u32, u32> = HashMap::new();
    let mut floats: HashSet<u32> = HashSet::new();
    let mut widths: HashMap<u32, u32> = HashMap::new();
    let mut lengths: HashMap<u32, u32> = HashMap::new();
    let mut pointees: HashMap<u32, u32> = HashMap::new();
    let mut outputs: Vec<(u32, u32)> = Vec::new();
    let mut locations: HashMap<u32, u32> = HashMap::new();
    let mut components: HashMap<u32, u32> = HashMap::new();
    let mut second: HashSet<u32> = HashSet::new();
    // What the fragment entry points list as theirs, if there are any, and
    // what something is stored to, through whatever names it.
    let mut fragment: Option<HashSet<u32>> = None;
    let mut stored: HashSet<u32> = HashSet::new();
    let mut at = 5;
    while at < words.len() {
        let count = (words[at] >> 16) as usize;
        let op = words[at] & 0xffff;
        if count == 0 {
            return None;
        }
        let args = words.get(at + 1..at.checked_add(count)?)?;
        match (op, args) {
            // Execution model, function, a name ending in a zero byte, and
            // the variables it reads and writes.
            (OP_ENTRY_POINT, [EXECUTION_FRAGMENT, _, named @ ..]) => {
                let name = named
                    .iter()
                    .position(|word| word.to_le_bytes().contains(&0))
                    .map_or(named.len(), |last| last + 1);
                fragment
                    .get_or_insert_with(HashSet::new)
                    .extend(&named[name..]);
            }
            // Type, result, value: one word of it, which a length is.
            (OP_CONSTANT, [_, id, value]) => {
                constants.insert(*id, *value);
            }
            (OP_TYPE_FLOAT, [id, ..]) => {
                floats.insert(*id);
            }
            // Result, component type, components.
            (OP_TYPE_VECTOR, [id, of, width]) => {
                if floats.contains(of) {
                    floats.insert(*id);
                    widths.insert(*id, *width);
                }
            }
            // Result, element type, length (a constant's id): as many
            // locations as it has elements, each as many as an element.
            (OP_TYPE_ARRAY, [id, of, length]) => {
                let elements = constants.get(length).copied().unwrap_or(1);
                let each = lengths.get(of).copied().unwrap_or(1);
                lengths.insert(*id, elements.saturating_mul(each));
                if floats.contains(of) {
                    floats.insert(*id);
                    widths.insert(*id, widths.get(of).copied().unwrap_or(1));
                }
            }
            // Result, storage class, pointee.
            (OP_TYPE_POINTER, [id, _, pointee]) => {
                pointees.insert(*id, *pointee);
            }
            // Type, result, storage class.
            (OP_VARIABLE, [ty, id, STORAGE_OUTPUT, ..]) => outputs.push((*id, *ty)),
            (OP_DECORATE, [id, DECORATION_LOCATION, location]) => {
                locations.insert(*id, *location);
            }
            (OP_DECORATE, [id, DECORATION_COMPONENT, component]) => {
                components.insert(*id, *component);
            }
            (OP_DECORATE, [id, DECORATION_INDEX, index]) if *index != 0 => {
                second.insert(*id);
            }
            // Stored to itself, or copied into; a part of it named, to be
            // stored to; or handed to a function, which may.
            (OP_STORE | OP_COPY_MEMORY, [to, ..]) => {
                stored.insert(*to);
            }
            (OP_ACCESS_CHAIN | OP_IN_BOUNDS_ACCESS_CHAIN, [_, _, base, ..]) => {
                stored.insert(*base);
            }
            (OP_FUNCTION_CALL, [_, _, _, given @ ..]) => stored.extend(given),
            _ => {}
        }
        at += count;
    }
    let mut written = [0u8; LOCATIONS];
    for (id, ty) in outputs {
        let Some(first) = locations.get(&id).copied() else {
            continue;
        };
        let Some(pointee) = pointees.get(&ty) else {
            continue;
        };
        let its_own = fragment.as_ref().is_none_or(|own| own.contains(&id));
        if !its_own || !floats.contains(pointee) || !stored.contains(&id) || second.contains(&id) {
            continue;
        }
        // As many components as it has, from its first: none past the
        // fourth, which no location has.
        let width = widths.get(pointee).copied().unwrap_or(1).min(4);
        let from = components.get(&id).copied().unwrap_or(0).min(4);
        let wrote = (((1u32 << width) - 1) << from) as u8 & ALL_COMPONENTS;
        let elements = lengths.get(pointee).copied().unwrap_or(1);
        let last = first.saturating_add(elements).min(LOCATIONS as u32);
        for location in first..last {
            written[location as usize] |= wrote;
        }
    }
    Some(written)
}

/// One shader of a bundle: its Vulkan stage.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Shader {
    pub stage: Stage,
    pub entrypoint: String,
    /// A vertex stage's inputs, by location.
    pub inputs: Vec<Input>,
    /// Its uniform blocks, in the bundle's order: a block's index here is
    /// what the Dart side names it by.
    pub blocks: Vec<Block>,
    /// Its textures, likewise.
    pub textures: Vec<Sampled>,
    /// What a fragment stage writes of each color attachment: at each
    /// location, a bit for each component its output there has. What it
    /// does not write of a pass's attachment is left holding what the
    /// device likes (#172, #178). Nothing for a vertex stage.
    pub writes: [u8; LOCATIONS],
    /// The module, whole words with SPIR-V's magic first. Nothing more is
    /// known of it here: the device's side checks it before a driver does.
    pub spirv: Vec<u8>,
}

impl Shader {
    pub fn block(&self, name: &str) -> Option<(usize, &Block)> {
        self.blocks.iter().enumerate().find(|(_, b)| b.name == name)
    }

    pub fn texture(&self, name: &str) -> Option<(usize, &Sampled)> {
        self.textures
            .iter()
            .enumerate()
            .find(|(_, t)| t.name == name)
    }
}

/// The shaders of a bundle by name, in the bundle's order.
///
/// An error is why the bundle as a whole is not one. A shader in it with no
/// Vulkan stage is left out, as the engine leaves it, and so is one whose
/// stage is a compute stage, which nothing here runs; one whose stage is
/// malformed makes the bundle malformed.
pub fn parse(bytes: &[u8]) -> Result<Vec<(String, Shader)>, String> {
    if bytes.get(4..8) != Some(IDENTIFIER) {
        return Err("it is not a shader bundle".into());
    }
    let malformed = || "it is malformed".to_owned();
    let budget = Budget::of(bytes.len());
    let root = Buf(bytes).root().ok_or_else(malformed)?;
    let version = root.u32(1).ok_or_else(malformed)?;
    if version != FORMAT_VERSION {
        return Err(format!(
            "its format version is {version}, and {FORMAT_VERSION} is read: it was compiled by \
             another release's impellerc"
        ));
    }
    let mut shaders = Vec::new();
    if let Some(tables) = root.tables(0).ok_or_else(malformed)? {
        for (i, table) in tables.enumerate() {
            // Of the bundle's entries, whichever of them have a stage here.
            if i >= MAX_SHADERS {
                return Err(format!("it has more than {MAX_SHADERS} shaders"));
            }
            let table = table.ok_or_else(malformed)?;
            budget.table().ok_or_else(malformed)?;
            let name = budget
                .string(table, 0)
                .ok_or_else(malformed)?
                .unwrap_or_default();
            let backend = match table.table(VULKAN).ok_or_else(malformed)? {
                Some(vulkan) => vulkan,
                // Metal's own, MSL or a library, is another engine's.
                None => match table.table(METAL_DESKTOP).ok_or_else(malformed)? {
                    Some(metal) if holds_spirv(metal).ok_or_else(malformed)? => metal,
                    _ => continue,
                },
            };
            match shader(backend, &budget) {
                Some(Some(shader)) => shaders.push((name, shader)),
                Some(None) => {}
                None => return Err(format!("its shader `{name}` is malformed")),
            }
        }
    }
    if shaders.is_empty() {
        return Err("it has no shader for Vulkan".into());
    }
    Ok(shaders)
}

fn small(v: u64) -> Option<u32> {
    u32::try_from(v).ok()
}

/// Up to [`MAX_ENTRIES`] tables of a vector, each read by `f`; `None` if
/// there are more, one is malformed, or the bundle has no more to spend.
fn entries<'a, T>(
    table: Table<'a>,
    field: usize,
    budget: &Budget,
    f: impl Fn(Table<'a>) -> Option<Option<T>>,
) -> Option<Vec<T>> {
    let mut out = Vec::new();
    if let Some(tables) = table.tables(field)? {
        for (i, t) in tables.enumerate() {
            if i >= MAX_ENTRIES {
                return None;
            }
            budget.table()?;
            if let Some(v) = f(t?)? {
                out.push(v);
            }
        }
    }
    Some(out)
}

/// Whether no two of `names` are the same. A compiler names each input,
/// block and texture of a stage once; the engine keeps them by name, so of
/// two with one name it would keep whichever came last, and which that is
/// is not something to guess at.
fn distinct<'a>(names: impl Iterator<Item = &'a str>) -> bool {
    let mut seen = std::collections::HashSet::new();
    names.into_iter().all(|name| seen.insert(name))
}

/// Whether `t`'s module starts as SPIR-V does; `None` if it is malformed.
fn holds_spirv(t: Table<'_>) -> Option<bool> {
    Some(
        t.bytes(5)?
            .is_some_and(|m| m.starts_with(&SPIRV_MAGIC.to_le_bytes())),
    )
}

/// The stage `t` holds; `Some(None)` for a compute stage, which is left
/// out; `None` if it is malformed.
fn shader(t: Table<'_>, budget: &Budget) -> Option<Option<Shader>> {
    budget.table()?;
    let stage = match t.u8(0)? {
        0 => Stage::Vertex,
        1 => Stage::Fragment,
        2 => return Some(None),
        _ => return None,
    };
    let spirv = t.bytes(5)??;
    let magic = spirv
        .get(..4)
        .map(|w| u32::from_le_bytes([w[0], w[1], w[2], w[3]]));
    // The header is five words.
    if spirv.len() < 20 || spirv.len() % 4 != 0 || magic != Some(SPIRV_MAGIC) {
        return None;
    }
    let mut inputs = if stage == Stage::Vertex {
        entries(t, 2, budget, |i| Some(Some(input(i, budget)?)))?
    } else {
        Vec::new()
    };
    // The bundle lists them in no order that means anything.
    inputs.sort_by_key(|i| i.location);
    let blocks = entries(t, 3, budget, |b| block(b, budget))?;
    let views = views(spirv)?;
    let writes = match stage {
        Stage::Fragment => writes(spirv)?,
        _ => [0; LOCATIONS],
    };
    let textures = entries(t, 4, budget, |u| {
        if u.u64(1)? == OPTIMIZED_OUT {
            return Some(None);
        }
        let (set, binding) = (small(u.u64(2)?)?, small(u.u64(3)?)?);
        Some(Some(Sampled {
            name: budget.string(u, 0)??,
            set,
            binding,
            view: views.get(&(set, binding)).copied().unwrap_or(View::Other),
        }))
    })?;
    if !distinct(inputs.iter().map(|i| i.name.as_str()))
        || !distinct(
            blocks
                .iter()
                .map(|b| b.name.as_str())
                .chain(textures.iter().map(|t| t.name.as_str())),
        )
    {
        return None;
    }
    Some(Some(Shader {
        stage,
        entrypoint: budget.string(t, 1)?.unwrap_or_default(),
        inputs,
        blocks,
        textures,
        writes,
        spirv: budget.copy(spirv)?,
    }))
}

fn input(t: Table<'_>, budget: &Budget) -> Option<Input> {
    // `InputDataType`, by its size in bytes and whether it is a float. Of
    // the integers the odd ones are signed; a boolean is neither.
    let ty = t.u32(4)?;
    let (component_bytes, float) = match ty {
        0..=2 => (1, false),
        3 | 4 => (2, false),
        5 | 6 => (4, false),
        7 | 8 => (8, false),
        9 => (4, true),
        10 => (8, true),
        _ => return None,
    };
    let signed = float || ty % 2 == 1;
    let dimension = |v: u64| small(v).filter(|v| (1..=4).contains(v));
    Some(Input {
        name: budget.string(t, 0)??,
        location: small(t.u64(1)?)?,
        component_bytes,
        float,
        signed,
        vec_size: dimension(t.u64(6)?)?,
        columns: dimension(t.u64(7)?)?,
        offset: small(t.u64(8)?)?,
    })
}

fn block(t: Table<'_>, budget: &Budget) -> Option<Option<Block>> {
    if t.u64(1)? == OPTIMIZED_OUT {
        return Some(None);
    }
    let bytes = small(t.u64(4)?)?;
    let members = entries(t, 5, budget, |m| {
        let member = Member {
            name: budget.string(m, 0)??,
            offset: small(m.u64(2)?)?,
            bytes: small(m.u64(4)?)?,
        };
        // A member lies inside its block.
        (member.offset.checked_add(member.bytes)? <= bytes).then_some(Some(member))
    })?;
    if !distinct(members.iter().map(|m| m.name.as_str())) {
        return None;
    }
    Some(Some(Block {
        name: budget.string(t, 0)??,
        set: small(t.u64(2)?)?,
        binding: small(t.u64(3)?)?,
        bytes,
        members,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    pub(crate) fn fixture() -> Vec<u8> {
        std::fs::read(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/tests/gpu_shaders/fixture.shaderbundle"
        ))
        .unwrap()
    }

    fn named<'a>(shaders: &'a [(String, Shader)], name: &str) -> &'a Shader {
        &shaders
            .iter()
            .find(|(n, _)| n == name)
            .unwrap_or_else(|| panic!("no {name}"))
            .1
    }

    /// impellerc's bundle of the six fixture shaders, as the engine would
    /// read it: each stage, its inputs and where they lie in a vertex, its
    /// blocks with their std140 offsets, and its textures.
    #[test]
    fn a_bundle_is_read_as_impellerc_wrote_it() {
        let shaders = parse(&fixture()).unwrap();
        let names: Vec<&str> = shaders.iter().map(|(n, _)| n.as_str()).collect();
        assert_eq!(names.len(), 7, "{names:?}");

        let vertex = named(&shaders, "TexturedVertex");
        assert_eq!(vertex.stage, Stage::Vertex);
        let inputs: Vec<(&str, u32, u32, u32)> = vertex
            .inputs
            .iter()
            .map(|i| (i.name.as_str(), i.location, i.offset, i.bytes()))
            .collect();
        assert_eq!(
            inputs,
            [
                ("position", 0, 0, 12),
                ("texture_coords", 1, 12, 8),
                ("color", 2, 20, 16)
            ]
        );
        assert!(vertex.inputs.iter().all(|i| i.float));
        let (index, frame) = vertex.block("FrameInfo").unwrap();
        // impellerc's size for it, which is what `UniformSlot.sizeInBytes`
        // answers with in the engine: more than the 80 bytes its members
        // end at.
        assert_eq!((index, frame.bytes), (0, 128));
        // A vertex stage's bindings count from 0 and a fragment stage's
        // from 64, so a pipeline's two stages never share one.
        assert_eq!((frame.set, frame.binding), (0, 0));
        let members: Vec<(&str, u32, u32)> = frame
            .members
            .iter()
            .map(|m| (m.name.as_str(), m.offset, m.bytes))
            .collect();
        assert_eq!(members, [("mvp", 0, 64), ("color", 64, 16)]);
        assert!(vertex.textures.is_empty());

        let fragment = named(&shaders, "TexturedFragment");
        assert_eq!(fragment.stage, Stage::Fragment);
        assert!(
            fragment.inputs.is_empty(),
            "a fragment stage's are not kept"
        );
        let (_, info) = fragment.block("FragInfo").unwrap();
        let members: Vec<(&str, u32, u32)> = info
            .members
            .iter()
            .map(|m| (m.name.as_str(), m.offset, m.bytes))
            .collect();
        // std140: the float after the vec4, then each vec3 of the array on
        // a 16-byte boundary.
        assert_eq!(
            members,
            [("tint", 0, 16), ("exposure", 16, 4), ("lights", 32, 32)]
        );
        assert_eq!((info.bytes, info.binding), (64, 64));
        let textures: Vec<&str> = fragment.textures.iter().map(|t| t.name.as_str()).collect();
        assert_eq!(textures, ["base_color", "detail"]);
        assert_eq!(fragment.texture("detail").unwrap().0, 1);
        assert!(fragment.block("FrameInfo").is_none());
        // Each block and texture has a binding of its own in its stage.
        let mut bindings: Vec<u32> = fragment
            .blocks
            .iter()
            .map(|b| b.binding)
            .chain(fragment.textures.iter().map(|t| t.binding))
            .collect();
        bindings.sort_unstable();
        bindings.dedup();
        assert_eq!(bindings, [64, 65, 66]);
        // The stage is named for its file in the bundle, as a runtime
        // stage is in its IPLR; the module's own entry point is `main`.
        assert_eq!(vertex.entrypoint, "textured_vertex_main");
        assert_eq!(fragment.entrypoint, "textured_fragment_main");

        let unlit = named(&shaders, "UnlitFragment");
        assert!(unlit.blocks.is_empty() && unlit.textures.is_empty());
        for (name, shader) in &shaders {
            assert_eq!(shader.spirv.len() % 4, 0, "{name}");
            assert!(!shader.entrypoint.is_empty(), "{name}");
        }
    }

    /// A flatbuffer written by hand, so that a test decides what every
    /// field holds and what every offset points at.
    #[derive(Default)]
    struct Built {
        bytes: Vec<u8>,
        /// Where each thing was put, by the label it was given.
        at: std::collections::HashMap<&'static str, usize>,
        /// An offset to fill in: where it is, and what it points at.
        refs: Vec<(usize, &'static str)>,
    }

    enum Slot {
        Absent,
        Ref(&'static str),
        U8(u8),
        U32(u32),
        U64(u64),
    }
    use Slot::{Absent, Ref, U32, U64, U8};

    impl Built {
        fn new() -> Self {
            let mut b = Self::default();
            b.refs.push((0, "root"));
            b.bytes.extend_from_slice(&[0; 4]);
            b.bytes.extend_from_slice(IDENTIFIER);
            b
        }

        fn table(&mut self, label: &'static str, slots: &[Slot]) {
            let size = |s: &Slot| match s {
                Absent => 0,
                Ref(_) | U32(_) => 4,
                U8(_) => 1,
                U64(_) => 8,
            };
            let vtable = self.bytes.len();
            let table_len: usize = 4 + slots.iter().map(size).sum::<usize>();
            self.bytes
                .extend_from_slice(&((4 + 2 * slots.len()) as u16).to_le_bytes());
            self.bytes
                .extend_from_slice(&(table_len as u16).to_le_bytes());
            let mut offset = 4u16;
            for slot in slots {
                let here = if matches!(slot, Absent) { 0 } else { offset };
                self.bytes.extend_from_slice(&here.to_le_bytes());
                offset += size(slot) as u16;
            }
            let at = self.bytes.len();
            self.at.insert(label, at);
            self.bytes
                .extend_from_slice(&((at - vtable) as i32).to_le_bytes());
            for slot in slots {
                match slot {
                    Absent => {}
                    Ref(to) => {
                        self.refs.push((self.bytes.len(), to));
                        self.bytes.extend_from_slice(&[0; 4]);
                    }
                    U8(v) => self.bytes.push(*v),
                    U32(v) => self.bytes.extend_from_slice(&v.to_le_bytes()),
                    U64(v) => self.bytes.extend_from_slice(&v.to_le_bytes()),
                }
            }
        }

        /// A vector of offsets, each to what `to` names.
        fn vector(&mut self, label: &'static str, to: &[&'static str]) {
            self.at.insert(label, self.bytes.len());
            self.bytes
                .extend_from_slice(&(to.len() as u32).to_le_bytes());
            for to in to {
                self.refs.push((self.bytes.len(), to));
                self.bytes.extend_from_slice(&[0; 4]);
            }
        }

        fn blob(&mut self, label: &'static str, bytes: &[u8]) {
            self.at.insert(label, self.bytes.len());
            self.bytes
                .extend_from_slice(&(bytes.len() as u32).to_le_bytes());
            self.bytes.extend_from_slice(bytes);
            self.bytes.push(0);
        }

        /// A module that is one: the magic and four more words.
        fn module(&mut self, label: &'static str) {
            let mut words = SPIRV_MAGIC.to_le_bytes().to_vec();
            words.extend_from_slice(&[0; 16]);
            self.blob(label, &words);
        }

        fn finish(mut self) -> Vec<u8> {
            for (at, to) in std::mem::take(&mut self.refs) {
                let offset = (self.at[to] - at) as u32;
                self.bytes[at..at + 4].copy_from_slice(&offset.to_le_bytes());
            }
            self.bytes
        }
    }

    /// Every field is read from its own place and at its own width: each
    /// holds a value no other does, and an input's rows and columns, and a
    /// block's set and binding, are not each other's.
    #[test]
    fn each_field_is_read_from_its_own_place() {
        let mut b = Built::new();
        b.table("root", &[Ref("shaders"), U32(FORMAT_VERSION)]);
        b.vector("shaders", &["shader"]);
        b.table(
            "shader",
            &[Ref("name"), Absent, Absent, Absent, Absent, Ref("stage")],
        );
        b.blob("name", b"Named");
        b.table(
            "stage",
            &[
                U8(0),
                Ref("entry"),
                Ref("inputs"),
                Ref("blocks"),
                Ref("textures"),
                Ref("module"),
            ],
        );
        b.blob("entry", b"entry_main");
        // The second by location, listed first.
        b.vector("inputs", &["late", "early"]);
        for (label, name, location) in [("late", "late_name", 9), ("early", "early_name", 2)] {
            b.table(
                label,
                &[
                    Ref(name),
                    U64(location),
                    U64(101),
                    U64(102),
                    // kFloat
                    U32(9),
                    U64(32),
                    U64(3),
                    U64(2),
                    U64(40 + location),
                ],
            );
        }
        b.blob("late_name", b"late");
        b.blob("early_name", b"early");
        b.vector("blocks", &["block", "dropped"]);
        b.table(
            "block",
            &[
                Ref("block_name"),
                U64(5),
                U64(11),
                U64(12),
                U64(96),
                Ref("members"),
            ],
        );
        b.blob("block_name", b"Block");
        // One the compiler dropped from the stage: no slot, and not kept.
        b.table(
            "dropped",
            &[
                Ref("dropped_name"),
                U64(OPTIMIZED_OUT),
                U64(0),
                U64(0),
                U64(0),
            ],
        );
        b.blob("dropped_name", b"Dropped");
        b.vector("members", &["member"]);
        b.table(
            "member",
            &[
                Ref("member_name"),
                U32(10),
                U64(48),
                U64(4),
                U64(24),
                U64(6),
                U64(1),
                U64(1),
            ],
        );
        b.blob("member_name", b"member");
        b.vector("textures", &["texture"]);
        b.table("texture", &[Ref("texture_name"), U64(1), U64(21), U64(22)]);
        b.blob("texture_name", b"texture");
        b.module("module");

        let shaders = parse(&b.finish()).unwrap();
        assert_eq!(shaders.len(), 1);
        let (name, shader) = &shaders[0];
        assert_eq!((name.as_str(), shader.stage), ("Named", Stage::Vertex));
        assert_eq!(shader.entrypoint, "entry_main");
        assert_eq!(
            shader.inputs,
            [
                Input {
                    name: "early".into(),
                    location: 2,
                    component_bytes: 4,
                    float: true,
                    signed: true,
                    vec_size: 3,
                    columns: 2,
                    offset: 42,
                },
                Input {
                    name: "late".into(),
                    location: 9,
                    component_bytes: 4,
                    float: true,
                    signed: true,
                    vec_size: 3,
                    columns: 2,
                    offset: 49,
                },
            ]
        );
        assert_eq!(shader.inputs[0].bytes(), 24);
        assert_eq!(
            shader.blocks,
            [Block {
                name: "Block".into(),
                set: 11,
                binding: 12,
                bytes: 96,
                members: vec![Member {
                    name: "member".into(),
                    offset: 48,
                    bytes: 24,
                }],
            }]
        );
        assert_eq!(
            shader.textures,
            [Sampled {
                name: "texture".into(),
                set: 21,
                binding: 22,
                // The module declares nothing at that set and binding.
                view: View::Other,
            }]
        );
    }

    /// Each texture is sampled as its module declares it: the fixture's
    /// `sampler2D`s as 2D images, `CubeFragment`'s `samplerCube` as a cube.
    #[test]
    fn a_texture_s_view_is_read_from_its_module() {
        let shaders = parse(&fixture()).unwrap();
        let textured = named(&shaders, "TexturedFragment");
        assert!(textured.textures.iter().all(|t| t.view == View::Texture2D));
        let cube = named(&shaders, "CubeFragment");
        let views: Vec<(&str, View)> = cube
            .textures
            .iter()
            .map(|t| (t.name.as_str(), t.view))
            .collect();
        assert_eq!(views, [("environment", View::Cube)]);
        assert!(cube.block("CubeInfo").is_some());
    }

    /// A module of a few instructions, words after the header.
    fn module(instructions: &[&[u32]]) -> Vec<u8> {
        let mut words = vec![SPIRV_MAGIC, 0x0001_0000, 0, 100, 0];
        for (op, args) in instructions.iter().map(|i| (i[0], &i[1..])) {
            words.push(((args.len() as u32 + 1) << 16) | op);
            words.extend_from_slice(args);
        }
        words.iter().flat_map(|w| w.to_le_bytes()).collect()
    }

    /// What a 2D image reads as, and whether it compares, is part of its
    /// view: floats are a `sampler2D`, unsigned integers a `usampler2D`,
    /// and signed integers and a shadow sampler nothing a texture here is
    /// bound to (#161).
    #[test]
    fn a_view_is_what_the_image_reads_as() {
        // float 8, int 9 of `signed`, image 1 of `texel` and `depth`.
        let of = |texel: u32, signed: u32, depth: u32| {
            views(&module(&[
                &[OP_DECORATE, 4, DECORATION_DESCRIPTOR_SET, 0],
                &[OP_DECORATE, 4, DECORATION_BINDING, 7],
                &[OP_TYPE_FLOAT, 8, 32],
                &[OP_TYPE_INT, 9, 32, signed],
                &[OP_TYPE_IMAGE, 1, texel, DIM_2D, depth, 0, 0, 1, 0],
                &[OP_TYPE_SAMPLED_IMAGE, 2, 1],
                &[OP_TYPE_POINTER, 3, 0, 2],
                &[OP_VARIABLE, 3, 4, 0],
            ]))
            .unwrap()
            .get(&(0, 7))
            .copied()
        };
        assert_eq!(of(8, 0, 0), Some(View::Texture2D), "sampler2D");
        assert_eq!(of(8, 0, 2), Some(View::Texture2D), "depth not said");
        assert_eq!(of(9, 0, 0), Some(View::Stencil2D), "usampler2D");
        assert_eq!(of(9, 1, 0), Some(View::Other), "isampler2D");
        assert_eq!(of(8, 0, 1), Some(View::Other), "sampler2DShadow");
        assert_eq!(of(9, 0, 1), Some(View::Other), "a shadow of integers");
        assert_eq!(of(7, 0, 0), Some(View::Other), "a type it does not know");
    }

    /// Only 32-bit texels are read as a texture here; a cube compares or
    /// reads integers as nothing a texture here is; and a storage image is
    /// none to sample.
    #[test]
    fn a_view_is_of_32_bit_texels_and_sampled_images() {
        // Types 8 and 9 as given, image 1 of `texel`, `dim`, `depth` and
        // `sampled`.
        let of = |types: [&[u32]; 2], texel: u32, dim: u32, depth: u32, sampled: u32| {
            views(&module(&[
                &[OP_DECORATE, 4, DECORATION_DESCRIPTOR_SET, 0],
                &[OP_DECORATE, 4, DECORATION_BINDING, 7],
                types[0],
                types[1],
                &[OP_TYPE_IMAGE, 1, texel, dim, depth, 0, 0, sampled, 0],
                &[OP_TYPE_SAMPLED_IMAGE, 2, 1],
                &[OP_TYPE_POINTER, 3, 0, 2],
                &[OP_VARIABLE, 3, 4, 0],
            ]))
            .unwrap()
            .get(&(0, 7))
            .copied()
        };
        let thirty_two: [&[u32]; 2] = [&[OP_TYPE_FLOAT, 8, 32], &[OP_TYPE_INT, 9, 32, 0]];
        let sixty_four: [&[u32]; 2] = [&[OP_TYPE_FLOAT, 8, 64], &[OP_TYPE_INT, 9, 64, 0]];
        assert_eq!(of(thirty_two, 8, DIM_2D, 0, 1), Some(View::Texture2D));
        assert_eq!(
            of(sixty_four, 8, DIM_2D, 0, 1),
            Some(View::Other),
            "64-bit floats"
        );
        assert_eq!(
            of(sixty_four, 9, DIM_2D, 0, 1),
            Some(View::Other),
            "64-bit integers"
        );
        assert_eq!(
            of(thirty_two, 8, DIM_CUBE, 1, 1),
            Some(View::Other),
            "a shadow cube"
        );
        assert_eq!(
            of(thirty_two, 9, DIM_CUBE, 0, 1),
            Some(View::Other),
            "a cube of integers"
        );
        assert_eq!(
            of(thirty_two, 8, DIM_2D, 0, 2),
            Some(View::Other),
            "a storage image"
        );
        assert_eq!(
            of(thirty_two, 9, DIM_2D, 0, 2),
            Some(View::Other),
            "a storage image"
        );
    }

    /// An image's view is its dimension, unless it is an array or
    /// multisampled; found through a sampled image and a pointer to the
    /// variable, at the set and binding it is decorated with.
    #[test]
    fn a_view_is_the_variable_s_image_type() {
        // float 9, image (dim, arrayed, ms) 1, sampled image 2, pointer 3,
        // variable 4 at set 0 binding 7.
        let of = |dim: u32, arrayed: u32, ms: u32| {
            views(&module(&[
                &[OP_DECORATE, 4, DECORATION_DESCRIPTOR_SET, 0],
                &[OP_DECORATE, 4, DECORATION_BINDING, 7],
                &[OP_TYPE_FLOAT, 9, 32],
                &[OP_TYPE_IMAGE, 1, 9, dim, 0, arrayed, ms, 1, 0],
                &[OP_TYPE_SAMPLED_IMAGE, 2, 1],
                &[OP_TYPE_POINTER, 3, 0, 2],
                &[OP_VARIABLE, 3, 4, 0],
            ]))
            .unwrap()
            .get(&(0, 7))
            .copied()
        };
        assert_eq!(of(DIM_2D, 0, 0), Some(View::Texture2D));
        assert_eq!(of(DIM_CUBE, 0, 0), Some(View::Cube));
        assert_eq!(of(DIM_2D, 1, 0), Some(View::Texture2DArray), "an array");
        assert_eq!(of(DIM_2D, 0, 1), Some(View::Other), "multisampled");
        assert_eq!(of(DIM_CUBE, 1, 0), Some(View::Other), "an array of cubes");
        assert_eq!(of(2, 0, 0), Some(View::Other), "3D");
        // Not decorated: nothing to bind it at.
        let bare = views(&module(&[
            &[OP_TYPE_IMAGE, 1, 9, DIM_2D, 0, 0, 0, 1, 0],
            &[OP_TYPE_POINTER, 3, 0, 1],
            &[OP_VARIABLE, 3, 4, 0],
        ]))
        .unwrap();
        assert!(bare.is_empty());
    }

    /// Instructions that run past the module's end, or one of no words,
    /// are a malformed module.
    #[test]
    fn a_module_whose_instructions_overrun_it_is_refused() {
        let mut overrun = module(&[&[OP_VARIABLE, 3, 4, 0]]);
        // The instruction says four words and has three.
        overrun.truncate(overrun.len() - 4);
        assert!(views(&overrun).is_none());
        let mut empty = module(&[]);
        empty.extend_from_slice(&0u32.to_le_bytes());
        assert!(views(&empty).is_none(), "an instruction of no words");
        assert!(views(&module(&[])).unwrap().is_empty());
    }

    /// What `components` are written of the first locations, and nothing
    /// of the rest.
    fn written(components: &[u8]) -> Option<[u8; LOCATIONS]> {
        let mut all = [0; LOCATIONS];
        all[..components.len()].copy_from_slice(components);
        Some(all)
    }

    /// A fragment stage writes the color attachments it has outputs at
    /// locations for, as many components of each as the output has: the
    /// fixture's, and a module's whose outputs are an array of two from
    /// location 1, one with no location, and a variable that is no output.
    #[test]
    fn a_fragment_stage_writes_where_its_outputs_are() {
        const ALL: u8 = ALL_COMPONENTS;
        let shaders = parse(&fixture()).unwrap();
        assert_eq!(
            Some(named(&shaders, "UnlitFragment").writes),
            written(&[ALL])
        );
        assert_eq!(
            Some(named(&shaders, "TexturedFragment").writes),
            written(&[ALL])
        );
        assert_eq!(
            Some(named(&shaders, "TwoFragment").writes),
            written(&[ALL, ALL])
        );
        assert_eq!(
            Some(named(&shaders, "OpaqueFragment").writes),
            written(&[0b0111]),
            "three components, and no alpha"
        );
        assert_eq!(
            Some(named(&shaders, "TexturedVertex").writes),
            written(&[]),
            "no stage of colors"
        );

        const INPUT: u32 = 1;
        // Types and what is common to the modules below: floats, a vector
        // of four, an unsigned integer, a constant 2, arrays of two and of
        // two of those, and pointers to each.
        let types: [&[u32]; 17] = [
            &[OP_TYPE_FLOAT, 8, 32],
            &[OP_TYPE_VECTOR, 7, 8, 4],
            &[OP_TYPE_INT, 9, 32, 0],
            &[OP_TYPE_VECTOR, 6, 9, 4],
            &[OP_CONSTANT, 9, 10, 2],
            &[OP_TYPE_ARRAY, 11, 7, 10],
            &[OP_TYPE_ARRAY, 15, 11, 10],
            &[OP_TYPE_POINTER, 12, STORAGE_OUTPUT, 11],
            &[OP_TYPE_POINTER, 13, STORAGE_OUTPUT, 7],
            &[OP_TYPE_POINTER, 14, INPUT, 7],
            &[OP_TYPE_POINTER, 16, STORAGE_OUTPUT, 15],
            &[OP_TYPE_POINTER, 17, STORAGE_OUTPUT, 6],
            &[OP_TYPE_POINTER, 18, STORAGE_OUTPUT, 8],
            // Vectors of three and of two, and pointers to them.
            &[OP_TYPE_VECTOR, 50, 8, 3],
            &[OP_TYPE_VECTOR, 51, 8, 2],
            &[OP_TYPE_POINTER, 52, STORAGE_OUTPUT, 50],
            &[OP_TYPE_POINTER, 53, STORAGE_OUTPUT, 51],
        ];
        let with = |more: &[&[u32]]| {
            let all: Vec<&[u32]> = types.iter().copied().chain(more.iter().copied()).collect();
            writes(&module(&all))
        };
        let made = with(&[
            &[OP_DECORATE, 20, DECORATION_LOCATION, 1],
            &[OP_DECORATE, 22, DECORATION_LOCATION, 5],
            &[OP_DECORATE, 23, DECORATION_LOCATION, 0],
            &[OP_VARIABLE, 12, 20, STORAGE_OUTPUT],
            // No location: the depth a shader writes.
            &[OP_VARIABLE, 18, 21, STORAGE_OUTPUT],
            // With an initializer, and a float alone.
            &[OP_VARIABLE, 18, 22, STORAGE_OUTPUT, 10],
            // An input at location 0 is no output.
            &[OP_VARIABLE, 14, 23, INPUT],
            &[OP_ACCESS_CHAIN, 13, 30, 20, 10],
            &[OP_STORE, 21, 10],
            &[OP_STORE, 22, 10],
            &[OP_STORE, 23, 10],
        ])
        .unwrap();
        assert_eq!(
            Some(made),
            written(&[0, ALL, ALL, 0, 0, 1]),
            "an array of two from 1, and a float at 5"
        );
        // An array of arrays is at as many locations as it has vectors.
        let nested = with(&[
            &[OP_DECORATE, 20, DECORATION_LOCATION, 2],
            &[OP_VARIABLE, 16, 20, STORAGE_OUTPUT],
            &[OP_IN_BOUNDS_ACCESS_CHAIN, 13, 30, 20, 10, 10],
        ]);
        assert_eq!(nested, written(&[0, 0, ALL, ALL, ALL, ALL]));
        // Not counted: declared and never stored to; of integers; and not
        // the fragment entry point's, where the module names one. Handed
        // to a function, or copied into, it may be stored to.
        let located: [&[u32]; 2] = [
            &[OP_DECORATE, 20, DECORATION_LOCATION, 0],
            &[OP_DECORATE, 21, DECORATION_LOCATION, 1],
        ];
        let two: [&[u32]; 2] = [
            &[OP_VARIABLE, 13, 20, STORAGE_OUTPUT],
            &[OP_VARIABLE, 13, 21, STORAGE_OUTPUT],
        ];
        let of = |more: &[&[u32]]| {
            let all: Vec<&[u32]> = located
                .iter()
                .chain(&two)
                .copied()
                .chain(more.iter().copied())
                .collect();
            with(&all)
        };
        assert_eq!(of(&[]), written(&[]), "declared, and never stored to");
        assert_eq!(of(&[&[OP_STORE, 21, 10]]), written(&[0, ALL]));
        assert_eq!(
            of(&[&[OP_FUNCTION_CALL, 8, 30, 31, 20, 21]]),
            written(&[ALL, ALL])
        );
        assert_eq!(of(&[&[OP_COPY_MEMORY, 20, 21]]), written(&[ALL]));
        let integers = with(&[
            &[OP_DECORATE, 20, DECORATION_LOCATION, 0],
            &[OP_VARIABLE, 17, 20, STORAGE_OUTPUT],
            &[OP_STORE, 20, 10],
        ]);
        assert_eq!(
            integers,
            written(&[]),
            "no color format here is of integers"
        );
        // A vector of three writes three; two of two, the second from the
        // third component, write four between them, and from the fourth it
        // writes that alone. The second color of a blend with two sources
        // is no attachment's.
        let three = with(&[
            &[OP_DECORATE, 20, DECORATION_LOCATION, 0],
            &[OP_VARIABLE, 52, 20, STORAGE_OUTPUT],
            &[OP_STORE, 20, 10],
        ]);
        assert_eq!(three, written(&[0b0111]));
        // An array of two such, from its second component: three of each,
        // of which the last is past the fourth.
        let shifted = with(&[
            &[OP_TYPE_ARRAY, 54, 50, 10],
            &[OP_TYPE_POINTER, 55, STORAGE_OUTPUT, 54],
            &[OP_DECORATE, 20, DECORATION_LOCATION, 1],
            &[OP_DECORATE, 20, DECORATION_COMPONENT, 1],
            &[OP_VARIABLE, 55, 20, STORAGE_OUTPUT],
            &[OP_STORE, 20, 10],
        ]);
        assert_eq!(shifted, written(&[0, 0b1110, 0b1110]));
        let halves = |component: u32| {
            with(&[
                &[OP_DECORATE, 20, DECORATION_LOCATION, 0],
                &[OP_DECORATE, 21, DECORATION_LOCATION, 0],
                &[OP_DECORATE, 21, DECORATION_COMPONENT, component],
                &[OP_VARIABLE, 53, 20, STORAGE_OUTPUT],
                &[OP_VARIABLE, 53, 21, STORAGE_OUTPUT],
                &[OP_STORE, 20, 10],
                &[OP_STORE, 21, 10],
            ])
        };
        assert_eq!(halves(2), written(&[ALL]));
        assert_eq!(halves(3), written(&[0b1011]));
        assert_eq!(halves(9), written(&[0b0011]), "no such component");
        let dual = |index: u32| {
            with(&[
                &[OP_DECORATE, 20, DECORATION_LOCATION, 0],
                &[OP_DECORATE, 20, DECORATION_INDEX, index],
                &[OP_VARIABLE, 13, 20, STORAGE_OUTPUT],
                &[OP_STORE, 20, 10],
            ])
        };
        assert_eq!(dual(0), written(&[ALL]));
        assert_eq!(dual(1), written(&[]));
        // "main" and its zero, then what is the entry point's: 21 alone.
        let main = u32::from_le_bytes(*b"main");
        const VERTEX: u32 = 0;
        let stores: [&[u32]; 2] = [&[OP_STORE, 20, 10], &[OP_STORE, 21, 10]];
        assert_eq!(
            of(&[
                &[OP_ENTRY_POINT, EXECUTION_FRAGMENT, 40, main, 0, 21],
                stores[0],
                stores[1],
            ]),
            written(&[0, ALL])
        );
        assert_eq!(
            of(&[
                &[OP_ENTRY_POINT, VERTEX, 40, main, 0, 20],
                &[OP_ENTRY_POINT, EXECUTION_FRAGMENT, 41, main, 0, 21],
                stores[0],
                stores[1],
            ]),
            written(&[0, ALL]),
            "another stage's output is none of the fragment stage's"
        );
        // A location past any attachment is none.
        let far = with(&[
            &[OP_DECORATE, 20, DECORATION_LOCATION, 40],
            &[OP_VARIABLE, 13, 20, STORAGE_OUTPUT],
            &[OP_STORE, 20, 10],
        ]);
        assert_eq!(far, written(&[]));
        assert_eq!(writes(&module(&[])), written(&[]));
        let mut overrun = module(&[&[OP_VARIABLE, 3, 4, STORAGE_OUTPUT]]);
        let cut = overrun.len() - 4;
        overrun.truncate(cut);
        assert!(writes(&overrun).is_none());
    }

    /// One shader with one block of one member, and a vector of 64 offsets
    /// to that shader, 1024 to that block and 1024 to that member: nine
    /// kilobytes that read as sixty-four shaders of a million members each.
    /// It is refused, and soon, for asking more than its bytes could hold.
    /// Read with each vector's own limit alone, 32 such shaders took a
    /// gigabyte and four thousand would have taken the process.
    #[test]
    fn a_bundle_whose_offsets_all_point_at_one_thing_is_refused() {
        let mut b = Built::new();
        b.table("root", &[Ref("shaders"), U32(FORMAT_VERSION)]);
        b.vector("shaders", &["shader"; 64]);
        b.table(
            "shader",
            &[Ref("name"), Absent, Absent, Absent, Absent, Ref("stage")],
        );
        b.table(
            "stage",
            &[U8(1), Absent, Absent, Ref("blocks"), Absent, Ref("module")],
        );
        b.vector("blocks", &["block"; 1024]);
        b.table(
            "block",
            &[Ref("name"), U64(0), U64(0), U64(0), U64(16), Ref("members")],
        );
        b.vector("members", &["member"; 1024]);
        b.table("member", &[Ref("name"), U32(10), U64(0), U64(4), U64(4)]);
        b.blob("name", b"n");
        b.module("module");
        let bytes = b.finish();
        assert!(bytes.len() < 10_000, "{}", bytes.len());
        let started = std::time::Instant::now();
        let why = parse(&bytes).unwrap_err();
        assert!(why.contains("malformed"), "{why}");
        assert!(
            started.elapsed() < std::time::Duration::from_secs(1),
            "{:?}",
            started.elapsed()
        );
    }

    /// The same shader named by many entries is one module copied for each,
    /// and that too is held to what the file could hold.
    #[test]
    fn one_module_is_not_copied_for_every_entry_that_names_it() {
        let mut b = Built::new();
        b.table("root", &[Ref("shaders"), U32(FORMAT_VERSION)]);
        b.vector("shaders", &["shader"; 4096]);
        b.table(
            "shader",
            &[Ref("name"), Absent, Absent, Absent, Absent, Ref("stage")],
        );
        b.table(
            "stage",
            &[U8(1), Absent, Absent, Absent, Absent, Ref("module")],
        );
        b.blob("name", b"n");
        // A megabyte of module.
        // The header, then OpNop to a megabyte: a module whose
        // instructions are whole, so it is the budget that refuses it.
        let mut words = SPIRV_MAGIC.to_le_bytes().to_vec();
        words.extend_from_slice(&[0; 16]);
        while words.len() < 1 << 20 {
            words.extend_from_slice(&0x0001_0000u32.to_le_bytes());
        }
        b.blob("module", &words);
        let bytes = b.finish();
        let why = parse(&bytes).unwrap_err();
        assert!(why.contains("malformed"), "{why}");
    }

    /// More entries than a bundle may have is said, and it is the entries
    /// that are counted: ones with no stage to read count too, where
    /// counting the shaders read would have let a bundle past its limit
    /// with whatever followed dropped unsaid.
    #[test]
    fn more_shaders_than_a_bundle_may_have_is_refused() {
        let mut b = Built::new();
        b.table("root", &[Ref("shaders"), U32(FORMAT_VERSION)]);
        b.vector("shaders", &["shader"; MAX_SHADERS + 1]);
        b.table("shader", &[Absent]);
        let why = parse(&b.finish()).unwrap_err();
        assert!(why.contains("more than 4096 shaders"), "{why}");

        // At the limit, with nothing for Vulkan in any of them.
        let mut b = Built::new();
        b.table("root", &[Ref("shaders"), U32(FORMAT_VERSION)]);
        b.vector("shaders", &["shader"; MAX_SHADERS]);
        b.table("shader", &[Absent]);
        assert_eq!(
            parse(&b.finish()).unwrap_err(),
            "it has no shader for Vulkan"
        );
    }

    /// A bundle trimmed to what macOS is known to use keeps fl-shader's
    /// stage where the Metal one goes. Metal's own there is not drawn with,
    /// and where there is a Vulkan stage it is the one read.
    #[test]
    fn spirv_in_the_metal_stage_is_read_where_there_is_no_vulkan_one() {
        let mut spirv = SPIRV_MAGIC.to_le_bytes().to_vec();
        spirv.extend_from_slice(&[0; 16]);
        let bundle = |metal: &[u8], vulkan: bool| {
            let mut b = Built::new();
            b.table("root", &[Ref("shaders"), U32(FORMAT_VERSION)]);
            b.vector("shaders", &["shader"]);
            let last = if vulkan { Ref("vulkan") } else { Absent };
            b.table(
                "shader",
                &[Ref("name"), Absent, Ref("metal"), Absent, Absent, last],
            );
            b.blob("name", b"Shader");
            let stage = |name, module| [U8(1), Ref(name), Absent, Absent, Absent, Ref(module)];
            b.table("metal", &stage("metal_entry", "metal_module"));
            b.blob("metal_entry", b"metal");
            b.blob("metal_module", metal);
            b.table("vulkan", &stage("vulkan_entry", "vulkan_module"));
            b.blob("vulkan_entry", b"vulkan");
            b.blob("vulkan_module", &spirv);
            parse(&b.finish())
        };
        let entrypoint =
            |r: Result<Vec<(String, Shader)>, String>| r.unwrap().remove(0).1.entrypoint;
        assert_eq!(entrypoint(bundle(&spirv, false)), "metal");
        assert_eq!(entrypoint(bundle(&spirv, true)), "vulkan");
        let msl = b"#include <metal_stdlib>\n";
        assert_eq!(entrypoint(bundle(msl, true)), "vulkan");
        let why = bundle(msl, false).unwrap_err();
        assert!(why.contains("no shader for Vulkan"), "{why}");
        // SPIR-V cut short is malformed, as in the Vulkan stage.
        assert!(bundle(&spirv[..16], false).is_err());
    }

    /// A compute stage is left out and the bundle read without it; a stage
    /// that is none of the three, a module that is no SPIR-V, and two
    /// blocks of one name each make their shader, and the bundle,
    /// malformed.
    #[test]
    fn a_stage_that_is_not_drawn_with_is_left_out_and_a_bad_one_refused() {
        let bundle = |stage: u8, module: &[u8], blocks: &[&'static str]| {
            let mut b = Built::new();
            b.table("root", &[Ref("shaders"), U32(FORMAT_VERSION)]);
            b.vector("shaders", &["good", "other"]);
            b.table(
                "good",
                &[
                    Ref("good_name"),
                    Absent,
                    Absent,
                    Absent,
                    Absent,
                    Ref("good_stage"),
                ],
            );
            b.blob("good_name", b"Good");
            b.table(
                "good_stage",
                &[U8(1), Absent, Absent, Absent, Absent, Ref("good_module")],
            );
            b.module("good_module");
            b.table(
                "other",
                &[
                    Ref("other_name"),
                    Absent,
                    Absent,
                    Absent,
                    Absent,
                    Ref("other_stage"),
                ],
            );
            b.blob("other_name", b"Other");
            b.table(
                "other_stage",
                &[
                    U8(stage),
                    Absent,
                    Absent,
                    Ref("blocks"),
                    Absent,
                    Ref("module"),
                ],
            );
            b.vector("blocks", blocks);
            for label in ["a", "b"] {
                b.table(label, &[Ref("block_name"), U64(0), U64(0), U64(0), U64(16)]);
            }
            b.blob("block_name", b"Block");
            b.blob("module", module);
            parse(&b.finish())
        };
        let mut spirv = SPIRV_MAGIC.to_le_bytes().to_vec();
        spirv.extend_from_slice(&[0; 16]);

        let both = bundle(1, &spirv, &["a"]).unwrap();
        assert_eq!(both.len(), 2);
        let without = bundle(2, &spirv, &["a"]).unwrap();
        let names: Vec<&str> = without.iter().map(|(n, _)| n.as_str()).collect();
        assert_eq!(names, ["Good"], "the compute stage is left out");

        for (what, bad) in [
            ("a stage that is none", bundle(3, &spirv, &["a"])),
            ("a module that is no SPIR-V", bundle(1, &[0; 20], &["a"])),
            ("a module cut short", bundle(1, &spirv[..16], &["a"])),
            ("two blocks of one name", bundle(1, &spirv, &["a", "b"])),
        ] {
            let why = bad.unwrap_err();
            assert!(why.contains("`Other` is malformed"), "{what}: {why}");
        }
    }

    #[test]
    fn what_is_not_a_bundle_says_why() {
        assert_eq!(parse(b"").unwrap_err(), "it is not a shader bundle");
        assert_eq!(
            parse(b"\x10\0\0\0IPLR\0\0\0\0").unwrap_err(),
            "it is not a shader bundle"
        );
        let mut other = fixture();
        // The version is the root table's second field; find it by value.
        let root = u32::from_le_bytes(other[..4].try_into().unwrap()) as usize;
        let at = (root..other.len() - 4)
            .find(|&i| other[i..i + 4] == FORMAT_VERSION.to_le_bytes())
            .unwrap();
        other[at] = 3;
        let why = parse(&other).unwrap_err();
        assert!(why.contains("format version is 3"), "{why}");
    }

    /// A bundle cut short anywhere, or with any one bit flipped, is read or
    /// refused, and neither panics nor reads past its end: the bytes are
    /// an application's. What this can show is a panic, and nothing else.
    #[test]
    fn every_truncation_and_bit_flip_fails_cleanly() {
        let bytes = fixture();
        for len in 0..bytes.len() {
            let _ = parse(&bytes[..len]);
        }
        let mut flipped = bytes.clone();
        for i in 0..bytes.len() {
            for bit in 0..8 {
                flipped[i] ^= 1 << bit;
                let _ = parse(&flipped);
                flipped[i] ^= 1 << bit;
            }
        }
    }
}
