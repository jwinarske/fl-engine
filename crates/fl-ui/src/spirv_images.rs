//! A program's images, made readable by naga and sampled as Flutter samples
//! them (the FragmentProgram plan's step 6).
//!
//! impellerc declares each `sampler2D` as one combined image-sampler
//! variable, which naga's SPIR-V reader does not take, and emblema binds an
//! effect's images beside one shared sampler: linear, clamped to the edge.
//! This pass works on the SPIR-V words, before naga reads them:
//!
//! - Each combined variable becomes an image variable, keeping its id and
//!   its decorations, and one sampler variable is added for them all. A load
//!   of a combined variable becomes a load of each and an `OpSampledImage`,
//!   so everything downstream of the load reads as it did.
//! - Each sample is made to filter as `setImageSampler`'s filter quality
//!   asks, which emblema's one sampler cannot be told. The block gains a
//!   `vec4`, one float per image, that the draw fills with the quality. At
//!   `FilterQuality.none` the coordinate is snapped to a texel's center,
//!   where a linear filter has all its weight on one texel. Imagination's
//!   BXE-4-32 mixes in up to a level of the neighbor there, which emblema's
//!   own images avoid with a nearest sampler. At `low` it is read from the base level,
//!   and at `medium` and `high` from the mip chain, as Impeller's samplers do
//!   (`skia_conversions::ToSamplerDescriptor`): an implicit-LOD sample
//!   becomes one with explicit gradients, scaled to zero below `medium`.
//!
//! What impellerc writes is narrow: everything inlined into one function,
//! each image loaded where it is sampled. A program outside that shape is
//! refused by name rather than half rewritten.

use std::collections::HashMap;

const MAGIC: u32 = 0x0723_0203;

// Opcodes.
const OP_EXT_INST_IMPORT: u16 = 11;
const OP_EXT_INST: u16 = 12;
const OP_MEMORY_MODEL: u16 = 14;
const OP_ENTRY_POINT: u16 = 15;
const OP_CAPABILITY: u16 = 17;
const OP_TYPE_INT: u16 = 21;
const OP_TYPE_FLOAT: u16 = 22;
const OP_TYPE_VECTOR: u16 = 23;
const OP_TYPE_IMAGE: u16 = 25;
const OP_TYPE_SAMPLER: u16 = 26;
const OP_TYPE_SAMPLED_IMAGE: u16 = 27;
const OP_TYPE_STRUCT: u16 = 30;
const OP_TYPE_POINTER: u16 = 32;
const OP_CONSTANT: u16 = 43;
const OP_CONSTANT_COMPOSITE: u16 = 44;
const OP_FUNCTION: u16 = 54;
const OP_VARIABLE: u16 = 59;
const OP_LOAD: u16 = 61;
const OP_STORE: u16 = 62;
const OP_ACCESS_CHAIN: u16 = 65;
const OP_DECORATE: u16 = 71;
const OP_MEMBER_DECORATE: u16 = 72;
const OP_VECTOR_SHUFFLE: u16 = 79;
const OP_COMPOSITE_CONSTRUCT: u16 = 80;
const OP_COMPOSITE_EXTRACT: u16 = 81;
const OP_COMPOSITE_INSERT: u16 = 82;
const OP_SAMPLED_IMAGE: u16 = 86;
const OP_IMAGE_SAMPLE_IMPLICIT_LOD: u16 = 87;
const OP_IMAGE_SAMPLE_EXPLICIT_LOD: u16 = 88;
const OP_IMAGE: u16 = 100;
const OP_IMAGE_QUERY_SIZE_LOD: u16 = 103;
const OP_CONVERT_S_TO_F: u16 = 111;
const OP_F_ADD: u16 = 129;
const OP_F_MUL: u16 = 133;
const OP_F_DIV: u16 = 136;
const OP_VECTOR_TIMES_SCALAR: u16 = 142;
const OP_DPDX: u16 = 207;
const OP_DPDY: u16 = 208;
const OP_LOOP_MERGE: u16 = 246;
const OP_SELECTION_MERGE: u16 = 247;
const OP_SWITCH: u16 = 251;

const CAPABILITY_IMAGE_QUERY: u32 = 50;
const STORAGE_UNIFORM_CONSTANT: u32 = 0;
const STORAGE_UNIFORM: u32 = 2;
const DECORATION_BLOCK: u32 = 2;
const DECORATION_BINDING: u32 = 33;
const DECORATION_DESCRIPTOR_SET: u32 = 34;
const DECORATION_OFFSET: u32 = 35;
const DIM_2D: u32 = 1;

// Image operands.
const BIAS: u32 = 0x1;
const LOD: u32 = 0x2;
const GRAD: u32 = 0x4;
const CONST_OFFSET: u32 = 0x8;
const OFFSET: u32 = 0x10;

// GLSL.std.450.
const FLOOR: u32 = 8;
const F_MIX: u32 = 46;
const STEP: u32 = 48;

/// Where impellerc puts a runtime stage's uniform block, and so where one
/// made here for a program that has none goes. impellerc's own is at 64
/// unless a sampler is declared before the first float uniform, so it is
/// found by its set alone.
const BLOCK_SET: u32 = 0;
const BLOCK_BINDING: u32 = 64;

/// The binding the shared sampler is given here; effect.rs moves every
/// binding to emblema's numbering afterward.
const SAMPLER_BINDING: u32 = 1;

/// The rewritten module, and where in the block its images' filter
/// qualities go.
#[derive(Debug)]
pub(crate) struct Split {
    pub words: Vec<u32>,
    /// How many images the program samples.
    pub images: usize,
    /// The float the first image's quality is at, the next three after it;
    /// `None` for a program that samples nothing.
    pub sampling: Option<usize>,
}

#[derive(Clone, Debug)]
struct Inst {
    op: u16,
    /// The operands: every word after the first.
    args: Vec<u32>,
}

impl Inst {
    fn new(op: u16, args: Vec<u32>) -> Inst {
        Inst { op, args }
    }
}

fn parse(bytes: &[u8]) -> Result<(Vec<u32>, Vec<Inst>), String> {
    if !bytes.len().is_multiple_of(4) || bytes.len() < 20 {
        return Err("its SPIR-V is not a whole number of words".to_owned());
    }
    let words: Vec<u32> = bytes
        .chunks_exact(4)
        .map(|c| u32::from_le_bytes([c[0], c[1], c[2], c[3]]))
        .collect();
    if words[0] != MAGIC {
        return Err("its SPIR-V does not start with the magic number".to_owned());
    }
    let mut insts = Vec::new();
    let mut at = 5;
    while at < words.len() {
        let count = (words[at] >> 16) as usize;
        let op = (words[at] & 0xffff) as u16;
        if count == 0 || at + count > words.len() {
            return Err(format!(
                "its SPIR-V has a malformed instruction at word {at}"
            ));
        }
        let args = &words[at + 1..at + count];
        // What follows reads an instruction's operands by place, up to the
        // fewest its opcode has: one with fewer is no instruction, and is
        // refused here rather than read past (#164).
        if args.len() < fewest_operands(op) {
            return Err(format!(
                "its SPIR-V has an instruction short of its operands at word {at}"
            ));
        }
        insts.push(Inst::new(op, args.to_vec()));
        at += count;
    }
    Ok((words[..5].to_vec(), insts))
}

/// The fewest operands, after the opcode's word, SPIR-V gives each opcode
/// this module names: those it reads by place, and those it only writes or
/// scans, held to the same. 0 for the rest, which are copied unread.
/// `OpImageSampleExplicitLod` has six, its image operands among them, but
/// only its first four are read by place.
const fn fewest_operands(op: u16) -> usize {
    match op {
        OP_CAPABILITY | OP_TYPE_SAMPLER | OP_TYPE_STRUCT => 1,
        OP_EXT_INST_IMPORT
        | OP_MEMORY_MODEL
        | OP_TYPE_FLOAT
        | OP_TYPE_SAMPLED_IMAGE
        | OP_CONSTANT_COMPOSITE
        | OP_STORE
        | OP_DECORATE
        | OP_COMPOSITE_CONSTRUCT
        | OP_SELECTION_MERGE
        | OP_SWITCH => 2,
        OP_ENTRY_POINT | OP_TYPE_INT | OP_TYPE_VECTOR | OP_TYPE_POINTER | OP_CONSTANT
        | OP_VARIABLE | OP_LOAD | OP_ACCESS_CHAIN | OP_MEMBER_DECORATE | OP_COMPOSITE_EXTRACT
        | OP_IMAGE | OP_CONVERT_S_TO_F | OP_DPDX | OP_DPDY | OP_LOOP_MERGE => 3,
        OP_EXT_INST
        | OP_FUNCTION
        | OP_VECTOR_SHUFFLE
        | OP_COMPOSITE_INSERT
        | OP_SAMPLED_IMAGE
        | OP_IMAGE_SAMPLE_IMPLICIT_LOD
        | OP_IMAGE_SAMPLE_EXPLICIT_LOD
        | OP_IMAGE_QUERY_SIZE_LOD
        | OP_F_ADD
        | OP_F_MUL
        | OP_F_DIV
        | OP_VECTOR_TIMES_SCALAR => 4,
        OP_TYPE_IMAGE => 8,
        _ => 0,
    }
}

fn literal_string(words: &[u32]) -> String {
    let bytes: Vec<u8> = words.iter().flat_map(|w| w.to_le_bytes()).collect();
    let end = bytes.iter().position(|b| *b == 0).unwrap_or(bytes.len());
    String::from_utf8_lossy(&bytes[..end]).into_owned()
}

/// Ids handed out past the module's bound. The bound is the module's own,
/// so it may leave no room: then the count stays at the last id there is,
/// and the module is refused before it is written (#164).
struct Ids(u32);

impl Ids {
    fn next(&mut self) -> u32 {
        let id = self.0;
        self.0 = self.0.saturating_add(1);
        id
    }

    /// Whether every id handed out was one of its own.
    fn fit(&self) -> bool {
        self.0 < u32::MAX
    }
}

/// A combined image-sampler variable impellerc declared.
struct Combined {
    var: u32,
    image_type: u32,
    binding: u32,
}

/// The words of an instruction inside a function that can be ids: all but
/// those its opcode defines as literals. A literal is a number, not a
/// reference, so one that equals a sampled image's id is no use of it; an
/// extended instruction's number (`Step` is 48) does so by chance.
fn operand_ids(op: u16, a: &[u32]) -> Vec<u32> {
    let (keep, from) = match op {
        // Result type, result, set; then the instruction's number.
        OP_EXT_INST => (3, 4),
        // Result type, result, composite; then indices.
        OP_COMPOSITE_EXTRACT => (3, a.len()),
        // Result type, result, object, composite; then indices.
        OP_COMPOSITE_INSERT => (4, a.len()),
        // Result type, result, two vectors; then components.
        OP_VECTOR_SHUFFLE => (4, a.len()),
        // Merge block (and continue target); then control masks.
        OP_SELECTION_MERGE => (1, a.len()),
        OP_LOOP_MERGE => (2, a.len()),
        // Result type, result, pointer; then memory operands.
        OP_LOAD => (3, a.len()),
        // Pointer, object; then memory operands.
        OP_STORE => (2, a.len()),
        _ => (a.len(), a.len()),
    };
    let mut ids: Vec<u32> = a[..keep.min(a.len())].to_vec();
    ids.extend_from_slice(a.get(from..).unwrap_or(&[]));
    if op == OP_SWITCH {
        // Selector, default; then (literal, label) pairs.
        ids = a
            .iter()
            .enumerate()
            .filter(|(k, _)| *k < 2 || k % 2 == 1)
            .map(|(_, w)| *w)
            .collect();
    }
    ids
}

/// `spirv` with its images split from their samplers and sampled at the
/// filter quality the draw gives; unchanged if it samples nothing.
/// `block_floats` is how many floats its uniform block holds, which the
/// qualities go after.
///
/// With `filter`, the program is built to run as `ImageFilter.shader`:
/// Impeller writes the input's size, in pixels, over the first uniform, a
/// `vec2`, when it runs the filter (`RuntimeEffectFilterContents`), so each
/// read of that uniform here reads the size of the first image, which is the
/// input. emblema's filter pass is the size of its input, texel for pixel.
pub(crate) fn split(spirv: &[u8], block_floats: usize, filter: bool) -> Result<Split, String> {
    let (mut header, insts) = parse(spirv)?;
    let mut ids = Ids(header[3]);

    // What each id is, as far as this pass cares.
    let mut sampled_image_of: HashMap<u32, u32> = HashMap::new(); // sampled-image type -> image type
    let mut image_types: HashMap<u32, (u32, u32, u32, u32, u32, u32)> = HashMap::new(); // id -> (sampled type, dim, depth, arrayed, ms, sampled)
    let mut pointers: HashMap<u32, (u32, u32)> = HashMap::new(); // pointer type -> (storage, pointee)
    let mut bindings: HashMap<u32, (Option<u32>, Option<u32>)> = HashMap::new(); // id -> (set, binding)
    let mut blocks: Vec<u32> = Vec::new(); // struct types decorated Block
    let mut variables: Vec<(u32, u32, u32)> = Vec::new(); // (var, pointer type, storage)
    let mut structs: HashMap<u32, Vec<u32>> = HashMap::new(); // struct -> member types
    let mut int_types: Vec<u32> = Vec::new();
    let mut int_constants: HashMap<u32, u32> = HashMap::new(); // id -> value
    let mut float32 = None;
    let mut int32 = None;
    let mut sampler_type = None;
    let mut vectors: HashMap<(u32, u32), u32> = HashMap::new(); // (component, count) -> id
    let mut glsl = None;
    let mut first_function = insts.len();
    for (i, inst) in insts.iter().enumerate() {
        let a = &inst.args;
        match inst.op {
            OP_EXT_INST_IMPORT if literal_string(&a[1..]) == "GLSL.std.450" => glsl = Some(a[0]),
            OP_TYPE_FLOAT if a.get(1) == Some(&32) => float32 = Some(a[0]),
            OP_TYPE_INT => {
                int_types.push(a[0]);
                if a.get(1..3) == Some(&[32, 1]) {
                    int32 = Some(a[0]);
                }
            }
            OP_CONSTANT if int_types.contains(&a[0]) => {
                int_constants.insert(a[1], a[2]);
            }
            OP_TYPE_VECTOR => {
                vectors.insert((a[1], a[2]), a[0]);
            }
            OP_TYPE_SAMPLER => sampler_type = Some(a[0]),
            OP_TYPE_IMAGE => {
                image_types.insert(a[0], (a[1], a[2], a[3], a[4], a[5], a[6]));
            }
            OP_TYPE_SAMPLED_IMAGE => {
                sampled_image_of.insert(a[0], a[1]);
            }
            OP_TYPE_STRUCT => {
                structs.insert(a[0], a[1..].to_vec());
            }
            OP_TYPE_POINTER => {
                pointers.insert(a[0], (a[1], a[2]));
            }
            OP_DECORATE => match a.get(1) {
                Some(&DECORATION_BLOCK) => blocks.push(a[0]),
                Some(&DECORATION_DESCRIPTOR_SET) => {
                    bindings.entry(a[0]).or_default().0 = a.get(2).copied()
                }
                Some(&DECORATION_BINDING) => {
                    bindings.entry(a[0]).or_default().1 = a.get(2).copied()
                }
                _ => {}
            },
            OP_VARIABLE if i < first_function => variables.push((a[1], a[0], a[2])),
            OP_FUNCTION if first_function == insts.len() => first_function = i,
            _ => {}
        }
    }

    let mut combined: Vec<Combined> = Vec::new();
    for &(var, ty, storage) in &variables {
        if storage != STORAGE_UNIFORM_CONSTANT {
            continue;
        }
        let Some(&(_, pointee)) = pointers.get(&ty) else {
            continue;
        };
        if let Some(&image_type) = sampled_image_of.get(&pointee) {
            let &(texel, dim, depth, arrayed, ms, sampled) = image_types
                .get(&image_type)
                .ok_or("its SPIR-V samples an image of no declared type")?;
            // Sampled 2 is a storage image, which nothing samples.
            if (dim, depth, arrayed, ms) != (DIM_2D, 0, 0, 0) || sampled == 2 {
                return Err("it samples an image that is not a plain 2D one".to_owned());
            }
            // What it is given is an image of floats: an integer sampler
            // would read it as nothing defined (#161).
            if Some(texel) != float32 {
                return Err("it samples an image that is not of floats".to_owned());
            }
            let binding = match bindings.get(&var) {
                Some(&(Some(0), Some(b))) => b,
                _ => return Err("it samples an image outside descriptor set 0".to_owned()),
            };
            combined.push(Combined {
                var,
                image_type,
                binding,
            });
        } else if image_types.contains_key(&pointee) || Some(pointee) == sampler_type {
            return Err("it declares an image or sampler apart from a sampler2D".to_owned());
        }
    }
    if filter && combined.is_empty() {
        return Err("it samples no image, so has no input to filter".to_owned());
    }
    if combined.is_empty() {
        return Ok(Split {
            words: spirv
                .chunks_exact(4)
                .map(|c| u32::from_le_bytes([c[0], c[1], c[2], c[3]]))
                .collect(),
            images: 0,
            sampling: None,
        });
    }
    if combined.len() > 4 {
        return Err(format!(
            "it samples {} images, more than four",
            combined.len()
        ));
    }
    // The image's index is its order among the bindings, which is the
    // order the program declares them and `setImageSampler` numbers them.
    combined.sort_by_key(|c| c.binding);
    let index_of: HashMap<u32, usize> = combined
        .iter()
        .enumerate()
        .map(|(i, c)| (c.var, i))
        .collect();

    let float32 = float32.ok_or("its SPIR-V samples an image but declares no float")?;
    let v4float = *vectors
        .get(&(float32, 4))
        .ok_or("its SPIR-V samples an image but declares no vec4")?;

    // The block the qualities go in: impellerc's, or one made here.
    let block_var = variables.iter().find(|&&(var, _, storage)| {
        storage == STORAGE_UNIFORM
            && bindings
                .get(&var)
                .is_some_and(|&(set, binding)| set == Some(BLOCK_SET) && binding.is_some())
    });
    // A vec4's std140 alignment.
    let quality_offset = block_floats.div_ceil(4) * 4;
    if quality_offset + 4 > crate::fragment::RUNTIME_FLOATS {
        return Err(format!(
            "its uniforms leave no room for its images' filter qualities ({block_floats} \
             floats of {})",
            crate::fragment::RUNTIME_FLOATS
        ));
    }

    // New declarations, by where they go: before an existing instruction,
    // or at the end of the declarations.
    let mut before: HashMap<usize, Vec<Inst>> = HashMap::new();
    let mut tail: Vec<Inst> = Vec::new();
    let mut annotations: Vec<Inst> = Vec::new();

    // The sampler, its pointer, image pointers, and the shared variable: all
    // before the first combined variable, which the image pointers must
    // precede and whose types they depend on.
    let first_combined = insts
        .iter()
        .position(|i| i.op == OP_VARIABLE && index_of.contains_key(&i.args[1]))
        .ok_or("its SPIR-V's sampler2D is not declared")?;
    let mut decls = Vec::new();
    let sampler_type = match sampler_type {
        Some(t) => t,
        None => {
            let t = ids.next();
            decls.push(Inst::new(OP_TYPE_SAMPLER, vec![t]));
            t
        }
    };
    let find_pointer = |storage: u32, pointee: u32| {
        pointers
            .iter()
            .find(|(_, &(s, p))| s == storage && p == pointee)
            .map(|(&id, _)| id)
    };
    let sampler_pointer = match find_pointer(STORAGE_UNIFORM_CONSTANT, sampler_type) {
        Some(p) => p,
        None => {
            let p = ids.next();
            decls.push(Inst::new(
                OP_TYPE_POINTER,
                vec![p, STORAGE_UNIFORM_CONSTANT, sampler_type],
            ));
            p
        }
    };
    let mut image_pointer: HashMap<u32, u32> = HashMap::new();
    for c in &combined {
        if image_pointer.contains_key(&c.image_type) {
            continue;
        }
        let p = match find_pointer(STORAGE_UNIFORM_CONSTANT, c.image_type) {
            Some(p) => p,
            None => {
                let p = ids.next();
                decls.push(Inst::new(
                    OP_TYPE_POINTER,
                    vec![p, STORAGE_UNIFORM_CONSTANT, c.image_type],
                ));
                p
            }
        };
        image_pointer.insert(c.image_type, p);
    }
    let sampler_var = ids.next();
    decls.push(Inst::new(
        OP_VARIABLE,
        vec![sampler_pointer, sampler_var, STORAGE_UNIFORM_CONSTANT],
    ));
    annotations.push(Inst::new(
        OP_DECORATE,
        vec![sampler_var, DECORATION_DESCRIPTOR_SET, 0],
    ));
    annotations.push(Inst::new(
        OP_DECORATE,
        vec![sampler_var, DECORATION_BINDING, SAMPLER_BINDING],
    ));
    before.entry(first_combined).or_default().extend(decls);

    // Scalars and vectors the rewritten samples use. A type declared twice
    // is invalid, so each is the module's own where it has one; new ones
    // depend only on the float and on each other, and go at the end.
    let int32 = match int32 {
        Some(t) => t,
        None => {
            let t = ids.next();
            tail.push(Inst::new(OP_TYPE_INT, vec![t, 32, 1]));
            t
        }
    };
    let mut vector =
        |component: u32, count: u32, tail: &mut Vec<Inst>| match vectors.get(&(component, count)) {
            Some(&v) => v,
            None => {
                let v = ids.next();
                tail.push(Inst::new(OP_TYPE_VECTOR, vec![v, component, count]));
                vectors.insert((component, count), v);
                v
            }
        };
    let v2float = vector(float32, 2, &mut tail);
    let v2int = vector(int32, 2, &mut tail);
    let constant = |ty: u32, bits: u32, ids: &mut Ids, tail: &mut Vec<Inst>| {
        let c = ids.next();
        tail.push(Inst::new(OP_CONSTANT, vec![ty, c, bits]));
        c
    };
    let zero_int = constant(int32, 0, &mut ids, &mut tail);
    let half = constant(float32, 0.5f32.to_bits(), &mut ids, &mut tail);
    let one_and_half = constant(float32, 1.5f32.to_bits(), &mut ids, &mut tail);
    let half2 = ids.next();
    tail.push(Inst::new(
        OP_CONSTANT_COMPOSITE,
        vec![v2float, half2, half, half],
    ));

    // The block's new member, or a block of the one member.
    let (block_var, member) = match block_var {
        Some(&(var, ty, _)) => {
            let &(_, block) = pointers
                .get(&ty)
                .ok_or("its uniform block has no pointer type")?;
            let members = structs
                .get(&block)
                .ok_or("its uniform block is not a struct")?;
            let count = members.len();
            if filter && members.first() != vectors.get(&(float32, 2)) {
                return Err(
                    "its first uniform is not a vec2, which an image filter's size is".to_owned(),
                );
            }
            if !blocks.contains(&block) {
                return Err("its uniform block is not decorated Block".to_owned());
            }
            annotations.push(Inst::new(
                OP_MEMBER_DECORATE,
                vec![
                    block,
                    count as u32,
                    DECORATION_OFFSET,
                    (quality_offset * 4) as u32,
                ],
            ));
            (var, (block, count))
        }
        None if filter => {
            return Err("it has no uniforms, so no vec2 for an image filter's size".to_owned());
        }
        None => {
            let (block, pointer, var) = (ids.next(), ids.next(), ids.next());
            tail.push(Inst::new(OP_TYPE_STRUCT, vec![block, v4float]));
            tail.push(Inst::new(
                OP_TYPE_POINTER,
                vec![pointer, STORAGE_UNIFORM, block],
            ));
            tail.push(Inst::new(OP_VARIABLE, vec![pointer, var, STORAGE_UNIFORM]));
            annotations.push(Inst::new(OP_DECORATE, vec![block, DECORATION_BLOCK]));
            annotations.push(Inst::new(
                OP_MEMBER_DECORATE,
                vec![block, 0, DECORATION_OFFSET, (quality_offset * 4) as u32],
            ));
            annotations.push(Inst::new(
                OP_DECORATE,
                vec![var, DECORATION_DESCRIPTOR_SET, BLOCK_SET],
            ));
            annotations.push(Inst::new(
                OP_DECORATE,
                vec![var, DECORATION_BINDING, BLOCK_BINDING],
            ));
            (var, (block, usize::MAX))
        }
    };
    let quality_pointer_type = match find_pointer(STORAGE_UNIFORM, v4float) {
        Some(p) => p,
        None => {
            let p = ids.next();
            tail.push(Inst::new(
                OP_TYPE_POINTER,
                vec![p, STORAGE_UNIFORM, v4float],
            ));
            p
        }
    };
    let member_index = constant(
        int32,
        if member.1 == usize::MAX {
            0
        } else {
            member.1 as u32
        },
        &mut ids,
        &mut tail,
    );

    let mut capabilities_have_query = false;
    let mut out: Vec<Inst> = Vec::with_capacity(insts.len() + 64);
    let glsl = match glsl {
        Some(g) => g,
        None => ids.next(),
    };
    let glsl_missing = !insts
        .iter()
        .any(|i| i.op == OP_EXT_INST_IMPORT && i.args[0] == glsl);
    let version = header[1];

    // Which loaded sampled image comes from which loaded image, and of
    // which of the program's images.
    let mut sampled: HashMap<u32, (u32, usize)> = HashMap::new();
    // With `filter`, the pointers into the first uniform, and the indices
    // after it: none for the vec2, one for a component.
    let mut size_pointers: HashMap<u32, Vec<u32>> = HashMap::new();
    // The decorations go just before the first declaration, after every
    // other decoration.
    let first_declaration = insts
        .iter()
        .position(|i| matches!(i.op, 19..=39 | 41..=52 | OP_VARIABLE))
        .ok_or("its SPIR-V declares nothing")?;
    let mut annotated = std::mem::take(&mut annotations);
    annotated.extend(before.remove(&first_declaration).unwrap_or_default());
    before.insert(first_declaration, annotated);
    // The vec4 the block's new member is, moved to just after the float it
    // is made of: the block may be declared before it, and the member must
    // not refer forward.
    let float_at = insts
        .iter()
        .position(|i| i.op == OP_TYPE_FLOAT && i.args[0] == float32);
    let vec4_at = insts
        .iter()
        .position(|i| i.op == OP_TYPE_VECTOR && i.args[0] == v4float);
    for (i, inst) in insts.iter().enumerate() {
        if let Some(decls) = before.remove(&i) {
            out.extend(decls);
        }
        if Some(i) == vec4_at {
            continue;
        }
        if Some(i) == float_at {
            out.push(inst.clone());
            if let Some(v) = vec4_at {
                out.push(insts[v].clone());
            }
            continue;
        }
        if i == first_function {
            out.append(&mut tail);
        }
        let a = &inst.args;
        match inst.op {
            OP_CAPABILITY => {
                capabilities_have_query |= a[0] == CAPABILITY_IMAGE_QUERY;
                out.push(inst.clone());
            }
            OP_MEMORY_MODEL => {
                if glsl_missing {
                    let mut name: Vec<u32> = b"GLSL.std.450\0\0\0\0"
                        .chunks_exact(4)
                        .map(|c| u32::from_le_bytes([c[0], c[1], c[2], c[3]]))
                        .collect();
                    name.insert(0, glsl);
                    out.push(Inst::new(OP_EXT_INST_IMPORT, name));
                }
                out.push(inst.clone());
            }
            OP_ENTRY_POINT if version >= 0x0001_0400 => {
                // From SPIR-V 1.4 an entry point lists every global it uses.
                let mut e = inst.clone();
                e.args.push(sampler_var);
                if member.1 == usize::MAX {
                    e.args.push(block_var);
                }
                out.push(e);
            }
            OP_TYPE_STRUCT if a[0] == member.0 && member.1 != usize::MAX => {
                let mut s = inst.clone();
                s.args.push(v4float);
                out.push(s);
            }
            OP_VARIABLE if index_of.contains_key(&a[1]) => {
                let c = &combined[index_of[&a[1]]];
                out.push(Inst::new(
                    OP_VARIABLE,
                    vec![image_pointer[&c.image_type], a[1], a[2]],
                ));
            }
            OP_ACCESS_CHAIN
                if filter
                    && a[2] == block_var
                    && a.get(3).and_then(|c| int_constants.get(c)) == Some(&0) =>
            {
                let rest = a[4..]
                    .iter()
                    .map(|c| int_constants.get(c).copied())
                    .collect::<Option<Vec<u32>>>()
                    .ok_or("it indexes its first uniform by a value not constant")?;
                if rest.len() > 1 {
                    return Err("it reads into its first uniform past a component".to_owned());
                }
                size_pointers.insert(a[1], rest);
                out.push(inst.clone());
            }
            OP_LOAD if size_pointers.contains_key(&a[2]) => {
                // The input's size, where the uniform was read.
                let first = &combined[0];
                let (image, size) = (ids.next(), ids.next());
                out.push(Inst::new(OP_LOAD, vec![first.image_type, image, first.var]));
                out.push(Inst::new(
                    OP_IMAGE_QUERY_SIZE_LOD,
                    vec![v2int, size, image, zero_int],
                ));
                match size_pointers[&a[2]].as_slice() {
                    [] => out.push(Inst::new(OP_CONVERT_S_TO_F, vec![a[0], a[1], size])),
                    [component] => {
                        let sizef = ids.next();
                        out.push(Inst::new(OP_CONVERT_S_TO_F, vec![v2float, sizef, size]));
                        out.push(Inst::new(
                            OP_COMPOSITE_EXTRACT,
                            vec![a[0], a[1], sizef, *component],
                        ));
                    }
                    _ => unreachable!("refused at the access chain"),
                }
            }
            OP_LOAD if index_of.contains_key(&a[2]) => {
                let c = &combined[index_of[&a[2]]];
                let (image, sampler) = (ids.next(), ids.next());
                out.push(Inst::new(OP_LOAD, vec![c.image_type, image, a[2]]));
                out.push(Inst::new(OP_LOAD, vec![sampler_type, sampler, sampler_var]));
                out.push(Inst::new(
                    OP_SAMPLED_IMAGE,
                    vec![a[0], a[1], image, sampler],
                ));
                sampled.insert(a[1], (image, index_of[&a[2]]));
            }
            OP_IMAGE_SAMPLE_IMPLICIT_LOD | OP_IMAGE_SAMPLE_EXPLICIT_LOD
                if sampled.contains_key(&a[2]) =>
            {
                let (image, index) = sampled[&a[2]];
                let (result_type, result, sampled_image, coordinate) = (a[0], a[1], a[2], a[3]);
                let mask = a.get(4).copied().unwrap_or(0);
                let rest = a.get(5..).unwrap_or(&[]).to_vec();
                let implicit = inst.op == OP_IMAGE_SAMPLE_IMPLICIT_LOD;
                if mask & !(LOD | GRAD | CONST_OFFSET | OFFSET) != 0
                    || (implicit && mask & BIAS != 0)
                {
                    return Err(
                        "it samples an image with a bias or operand fl-engine does not filter"
                            .to_owned(),
                    );
                }
                let mut n = || ids.next();
                // The quality.
                let (pointer, qualities, quality) = (n(), n(), n());
                out.push(Inst::new(
                    OP_ACCESS_CHAIN,
                    vec![quality_pointer_type, pointer, block_var, member_index],
                ));
                out.push(Inst::new(OP_LOAD, vec![v4float, qualities, pointer]));
                out.push(Inst::new(
                    OP_COMPOSITE_EXTRACT,
                    vec![float32, quality, qualities, index as u32],
                ));
                // The coordinate at the center of its texel.
                let (size, sizef, scaled, floored, centered, snapped) =
                    (n(), n(), n(), n(), n(), n());
                out.push(Inst::new(
                    OP_IMAGE_QUERY_SIZE_LOD,
                    vec![v2int, size, image, zero_int],
                ));
                out.push(Inst::new(OP_CONVERT_S_TO_F, vec![v2float, sizef, size]));
                out.push(Inst::new(
                    OP_F_MUL,
                    vec![v2float, scaled, coordinate, sizef],
                ));
                out.push(Inst::new(
                    OP_EXT_INST,
                    vec![v2float, floored, glsl, FLOOR, scaled],
                ));
                out.push(Inst::new(OP_F_ADD, vec![v2float, centered, floored, half2]));
                out.push(Inst::new(OP_F_DIV, vec![v2float, snapped, centered, sizef]));
                // Snapped at none (quality 0), as it was otherwise.
                let (nearest, nearest2, at) = (n(), n(), n());
                out.push(Inst::new(
                    OP_EXT_INST,
                    vec![float32, nearest, glsl, STEP, quality, half],
                ));
                out.push(Inst::new(
                    OP_COMPOSITE_CONSTRUCT,
                    vec![v2float, nearest2, nearest, nearest],
                ));
                out.push(Inst::new(
                    OP_EXT_INST,
                    vec![v2float, at, glsl, F_MIX, coordinate, snapped, nearest2],
                ));
                if implicit {
                    // The chain at medium and high (2 and 3), the base
                    // level below.
                    let (mip, dx, dy, gx, gy) = (n(), n(), n(), n(), n());
                    out.push(Inst::new(
                        OP_EXT_INST,
                        vec![float32, mip, glsl, STEP, one_and_half, quality],
                    ));
                    out.push(Inst::new(OP_DPDX, vec![v2float, dx, coordinate]));
                    out.push(Inst::new(OP_DPDY, vec![v2float, dy, coordinate]));
                    out.push(Inst::new(
                        OP_VECTOR_TIMES_SCALAR,
                        vec![v2float, gx, dx, mip],
                    ));
                    out.push(Inst::new(
                        OP_VECTOR_TIMES_SCALAR,
                        vec![v2float, gy, dy, mip],
                    ));
                    let mut args =
                        vec![result_type, result, sampled_image, at, mask | GRAD, gx, gy];
                    args.extend(rest);
                    out.push(Inst::new(OP_IMAGE_SAMPLE_EXPLICIT_LOD, args));
                } else {
                    let mut args = vec![result_type, result, sampled_image, at, mask];
                    args.extend(rest);
                    out.push(Inst::new(OP_IMAGE_SAMPLE_EXPLICIT_LOD, args));
                }
            }
            OP_IMAGE if sampled.contains_key(&a[2]) => out.push(inst.clone()),
            _ => {
                // Any other use of a combined variable or of a sampled
                // image loaded from one is a shape this pass does not know.
                // A result id is never one of these, so every word that
                // can be an id is checked; one an unknown opcode holds as a
                // literal is checked too, which errs on the side of saying
                // so.
                if i > first_function
                    && operand_ids(inst.op, a).iter().any(|w| {
                        index_of.contains_key(w)
                            || sampled.contains_key(w)
                            || size_pointers.contains_key(w)
                    })
                {
                    return Err(format!(
                        "it uses a sampler2D in a way fl-engine does not adapt (opcode {})",
                        inst.op
                    ));
                }
                out.push(inst.clone());
            }
        }
    }
    if !capabilities_have_query {
        out.insert(0, Inst::new(OP_CAPABILITY, vec![CAPABILITY_IMAGE_QUERY]));
    }

    if !ids.fit() {
        return Err("its SPIR-V's id bound leaves no room for the ids its images need".to_owned());
    }
    header[3] = ids.0;
    let mut words = header;
    for inst in out {
        // An instruction's word count is sixteen bits; one the rewrite has
        // grown past that is no instruction.
        let count = u32::try_from(inst.args.len() + 1)
            .ok()
            .filter(|count| *count <= 0xffff)
            .ok_or("its SPIR-V has an instruction too long to rewrite")?;
        words.push((count << 16) | u32::from(inst.op));
        words.extend(inst.args);
    }
    Ok(Split {
        words,
        images: combined.len(),
        sampling: Some(quality_offset),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A module of `insts`, each an opcode and its operands, behind a
    /// header whose bound is past every id here.
    fn module(insts: &[&[u32]]) -> Vec<u8> {
        let mut words = vec![MAGIC, 0x0001_0000, 0, 100, 0];
        for inst in insts {
            let (op, args) = inst.split_first().unwrap();
            words.push(((args.len() as u32 + 1) << 16) | op);
            words.extend_from_slice(args);
        }
        words.iter().flat_map(|w| w.to_le_bytes()).collect()
    }

    /// An image an effect samples is given an image of floats, so a
    /// sampler that reads integers is refused, and one of floats is not
    /// for that (#161).
    #[test]
    fn an_effect_s_image_is_read_as_floats() {
        // float 8, uint 9, image 1 of `texel`, sampled image 2, pointer 3,
        // variable 4 at set 0 binding 0, then a function.
        let of = |texel: u32| {
            split(
                &module(&[
                    &[u32::from(OP_DECORATE), 4, DECORATION_DESCRIPTOR_SET, 0],
                    &[u32::from(OP_DECORATE), 4, DECORATION_BINDING, 0],
                    &[u32::from(OP_TYPE_FLOAT), 8, 32],
                    &[u32::from(OP_TYPE_INT), 9, 32, 0],
                    &[u32::from(OP_TYPE_IMAGE), 1, texel, DIM_2D, 0, 0, 0, 1, 0],
                    &[u32::from(OP_TYPE_SAMPLED_IMAGE), 2, 1],
                    &[u32::from(OP_TYPE_POINTER), 3, STORAGE_UNIFORM_CONSTANT, 2],
                    &[u32::from(OP_VARIABLE), 3, 4, STORAGE_UNIFORM_CONSTANT],
                    &[u32::from(OP_FUNCTION), 8, 10, 0, 11],
                ]),
                0,
                false,
            )
            .err()
        };
        assert_eq!(
            of(9).as_deref(),
            Some("it samples an image that is not of floats"),
            "a usampler2D"
        );
        // Of floats, it is past that, to what this module lacks next.
        assert_eq!(
            of(8).as_deref(),
            Some("its SPIR-V samples an image but declares no vec4"),
            "a sampler2D"
        );
    }

    /// Every opcode this module names has its fewest operands: one added
    /// later without them would have its operands read unchecked.
    #[test]
    fn every_opcode_named_has_its_fewest_operands() {
        let named: Vec<(&str, u16)> = include_str!("spirv_images.rs")
            .lines()
            .filter_map(|line| line.strip_prefix("const OP_"))
            .filter_map(|rest| {
                let (name, value) = rest.split_once(": u16 = ")?;
                Some((name, value.strip_suffix(';')?.parse().ok()?))
            })
            .collect();
        assert!(named.len() >= 41, "{} opcodes found", named.len());
        for (name, op) in named {
            assert!(fewest_operands(op) > 0, "OP_{name} has none");
        }
    }

    /// Ids past a module's bound stop at the last there is, and a rewrite
    /// that reached it is refused rather than wrapped to ids the module has
    /// (#164).
    #[test]
    fn ids_past_the_bound_do_not_wrap() {
        let mut ids = Ids(u32::MAX - 2);
        assert_eq!((ids.next(), ids.next()), (u32::MAX - 2, u32::MAX - 1));
        assert!(!ids.fit(), "the bound is the last id");
        assert_eq!(ids.next(), u32::MAX, "and stays there");
        assert!(Ids(7).fit());
    }

    /// Each opcode this module names, given one operand fewer than SPIR-V
    /// gives it, is refused as a malformed module: no operand is read past
    /// its instruction (#164).
    #[test]
    fn a_short_instruction_is_refused_not_read_past() {
        const READ: [u16; 41] = [
            OP_EXT_INST_IMPORT,
            OP_EXT_INST,
            OP_MEMORY_MODEL,
            OP_ENTRY_POINT,
            OP_CAPABILITY,
            OP_TYPE_INT,
            OP_TYPE_FLOAT,
            OP_TYPE_VECTOR,
            OP_TYPE_IMAGE,
            OP_TYPE_SAMPLER,
            OP_TYPE_SAMPLED_IMAGE,
            OP_TYPE_STRUCT,
            OP_TYPE_POINTER,
            OP_CONSTANT,
            OP_CONSTANT_COMPOSITE,
            OP_FUNCTION,
            OP_VARIABLE,
            OP_LOAD,
            OP_STORE,
            OP_ACCESS_CHAIN,
            OP_DECORATE,
            OP_MEMBER_DECORATE,
            OP_VECTOR_SHUFFLE,
            OP_COMPOSITE_CONSTRUCT,
            OP_COMPOSITE_EXTRACT,
            OP_COMPOSITE_INSERT,
            OP_SAMPLED_IMAGE,
            OP_IMAGE_SAMPLE_IMPLICIT_LOD,
            OP_IMAGE_SAMPLE_EXPLICIT_LOD,
            OP_IMAGE,
            OP_IMAGE_QUERY_SIZE_LOD,
            OP_CONVERT_S_TO_F,
            OP_F_ADD,
            OP_F_MUL,
            OP_F_DIV,
            OP_VECTOR_TIMES_SCALAR,
            OP_DPDX,
            OP_DPDY,
            OP_LOOP_MERGE,
            OP_SELECTION_MERGE,
            OP_SWITCH,
        ];
        for op in READ {
            let fewest = fewest_operands(op);
            assert!(fewest > 0, "opcode {op} has its fewest operands");
            let mut words = vec![MAGIC, 0x0001_0000, 0, 100, 0];
            // One operand short, each an id within the bound.
            words.push(((fewest as u32) << 16) | u32::from(op));
            words.extend(std::iter::repeat_n(1, fewest - 1));
            let bytes: Vec<u8> = words.iter().flat_map(|w| w.to_le_bytes()).collect();
            let refused = split(&bytes, 0, false).err().unwrap_or_default();
            assert!(
                refused.starts_with("its SPIR-V has an instruction short of its operands"),
                "opcode {op}: {refused:?}"
            );
            // With all of them, it is read as an instruction.
            let mut whole = vec![MAGIC, 0x0001_0000, 0, 100, 0];
            whole.push((((fewest + 1) as u32) << 16) | u32::from(op));
            whole.extend(std::iter::repeat_n(1, fewest));
            let bytes: Vec<u8> = whole.iter().flat_map(|w| w.to_le_bytes()).collect();
            assert!(parse(&bytes).is_ok(), "opcode {op} whole");
        }
    }

    /// The words a check for uses of a sampled image looks at: never a
    /// literal an opcode defines, which is a number that can equal an id.
    #[test]
    fn literal_operands_are_not_read_as_ids() {
        // %r = OpExtInst %float %glsl Step %a %b: 48 is Step, not an id.
        assert_eq!(
            operand_ids(OP_EXT_INST, &[1, 2, 3, STEP, 5, 6]),
            [1, 2, 3, 5, 6]
        );
        // %r = OpCompositeExtract %float %v 48
        assert_eq!(operand_ids(OP_COMPOSITE_EXTRACT, &[1, 2, 3, 48]), [1, 2, 3]);
        // %r = OpCompositeInsert %v4 %x %v 48
        assert_eq!(
            operand_ids(OP_COMPOSITE_INSERT, &[1, 2, 3, 4, 48]),
            [1, 2, 3, 4]
        );
        // %r = OpVectorShuffle %v2 %a %b 0 48
        assert_eq!(
            operand_ids(OP_VECTOR_SHUFFLE, &[1, 2, 3, 4, 0, 48]),
            [1, 2, 3, 4]
        );
        // OpLoopMerge %merge %continue 48; OpSelectionMerge %merge 48
        assert_eq!(operand_ids(OP_LOOP_MERGE, &[1, 2, 48]), [1, 2]);
        assert_eq!(operand_ids(OP_SELECTION_MERGE, &[1, 48]), [1]);
        // %r = OpLoad %t %p Aligned 48; OpStore %p %o Aligned 48
        assert_eq!(operand_ids(OP_LOAD, &[1, 2, 3, 2, 48]), [1, 2, 3]);
        assert_eq!(operand_ids(OP_STORE, &[1, 2, 2, 48]), [1, 2]);
        // OpSwitch %sel %default 48 %l1 7 %l2
        assert_eq!(operand_ids(OP_SWITCH, &[1, 2, 48, 3, 7, 4]), [1, 2, 3, 4]);
        // Anything else: every word.
        assert_eq!(operand_ids(OP_F_ADD, &[1, 2, 48, 4]), [1, 2, 48, 4]);
    }
}
