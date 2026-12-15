//! naga's SPIR-V given impellerc's interface, on the words:
//!
//! - Each texture and sampler pair the rewrite split a `sampler2D` or a
//!   `samplerCube` into is one combined image-sampler variable again, at the
//!   texture's binding, loaded where it is sampled; fl-ui's `spirv_images`
//!   reads that shape. A texture only fetched from has no sampler left in
//!   naga's output, and is made one all the same.
//! - naga wraps a uniform block's struct in another struct decorated
//!   `Block`. The inner struct becomes the block, so its members are the
//!   block's, as impellerc writes it and fl-ui reads it.
//! - The output the rewrite writes `gl_SampleMask[0]` to is the built-in,
//!   an array of one, as Vulkan has it ([`sample_mask`]).
//! - A `sampler2D` nothing samples, which naga leaves out, gets its
//!   variable back, so the images are numbered as the program declares them.

use std::collections::{HashMap, HashSet};

use crate::rewrite::{SAMPLER_OFFSET, SAMPLE_MASK_LOCATION};
use crate::Error;

const OP_TYPE_FLOAT: u32 = 22;
const OP_TYPE_IMAGE: u32 = 25;
const OP_TYPE_SAMPLER: u32 = 26;
const OP_TYPE_SAMPLED_IMAGE: u32 = 27;
const OP_TYPE_ARRAY: u32 = 28;
const OP_TYPE_STRUCT: u32 = 30;
const OP_TYPE_POINTER: u32 = 32;
const OP_CONSTANT: u32 = 43;
const OP_FUNCTION: u32 = 54;
const OP_VARIABLE: u32 = 59;
const OP_LOAD: u32 = 61;
const OP_STORE: u32 = 62;
const OP_ACCESS_CHAIN: u32 = 65;
const OP_DECORATE: u32 = 71;
const OP_MEMBER_DECORATE: u32 = 72;
const OP_SAMPLED_IMAGE: u32 = 86;
const OP_IMAGE: u32 = 100;

const DECORATION_BLOCK: u32 = 2;
const DECORATION_BUILT_IN: u32 = 11;
const DECORATION_LOCATION: u32 = 30;
const DECORATION_BINDING: u32 = 33;
const DECORATION_DESCRIPTOR_SET: u32 = 34;

const STORAGE_UNIFORM_CONSTANT: u32 = 0;
const STORAGE_UNIFORM: u32 = 2;
const STORAGE_OUTPUT: u32 = 3;

const BUILT_IN_SAMPLE_MASK: u32 = 20;

struct Inst {
    op: u32,
    a: Vec<u32>,
}

fn malformed() -> Error {
    Error("naga wrote SPIR-V this pass cannot read".to_owned())
}

/// `words` as their header and instructions.
fn read(words: &[u32]) -> Result<(Vec<u32>, Vec<Inst>), Error> {
    let header = words.get(..5).ok_or_else(malformed)?.to_vec();
    let mut insts = Vec::new();
    let mut i = 5;
    while i < words.len() {
        let count = (words[i] >> 16) as usize;
        if count == 0 || i + count > words.len() {
            return Err(malformed());
        }
        insts.push(Inst {
            op: words[i] & 0xffff,
            a: words[i + 1..i + count].to_vec(),
        });
        i += count;
    }
    Ok((header, insts))
}

/// The words of `header` and `insts`.
fn write(header: Vec<u32>, insts: Vec<Inst>) -> Vec<u32> {
    let mut w = header;
    for inst in insts {
        w.push(((inst.a.len() as u32 + 1) << 16) | inst.op);
        w.extend(inst.a);
    }
    w
}

/// `words` with the output at [`SAMPLE_MASK_LOCATION`], if there is one,
/// the `SampleMask` built-in: an array of one `int`, its element what naga
/// stores to.
pub(crate) fn sample_mask(words: Vec<u32>) -> Result<Vec<u32>, Error> {
    let (mut header, insts) = read(&words)?;
    let at_location = [DECORATION_LOCATION, SAMPLE_MASK_LOCATION];
    // The output, and its pointer type.
    let Some((var, ptr)) = insts
        .iter()
        .filter(|i| i.op == OP_VARIABLE && i.a[2] == STORAGE_OUTPUT)
        .map(|i| (i.a[1], i.a[0]))
        .find(|(var, _)| {
            insts
                .iter()
                .any(|i| i.op == OP_DECORATE && i.a[0] == *var && i.a[1..] == at_location)
        })
    else {
        return Ok(words);
    };
    // The `int` it points to.
    let int = insts
        .iter()
        .find(|i| i.op == OP_TYPE_POINTER && i.a[0] == ptr)
        .map(|i| i.a[2])
        .ok_or_else(malformed)?;
    let mut fresh = || {
        header[3] += 1;
        header[3] - 1
    };
    let (zero, one, array, array_ptr) = (fresh(), fresh(), fresh(), fresh());
    let mut out = Vec::with_capacity(insts.len() + 8);
    for mut inst in insts {
        match inst.op {
            OP_DECORATE if inst.a[0] == var && inst.a[1..] == at_location => {
                inst.a = vec![var, DECORATION_BUILT_IN, BUILT_IN_SAMPLE_MASK];
            }
            OP_VARIABLE if inst.a[1] == var => {
                for (op, a) in [
                    (OP_CONSTANT, vec![int, zero, 0]),
                    (OP_CONSTANT, vec![int, one, 1]),
                    (OP_TYPE_ARRAY, vec![array, int, one]),
                    (OP_TYPE_POINTER, vec![array_ptr, STORAGE_OUTPUT, array]),
                ] {
                    out.push(Inst { op, a });
                }
                inst.a = vec![array_ptr, var, STORAGE_OUTPUT];
            }
            OP_STORE if inst.a[0] == var => {
                let element = fresh();
                out.push(Inst {
                    op: OP_ACCESS_CHAIN,
                    a: vec![ptr, element, var, zero],
                });
                inst.a[0] = element;
            }
            _ => {}
        }
        out.push(inst);
    }
    Ok(write(header, out))
}

/// `words` with impellerc's interface; `wanted` is every sampler's binding,
/// sampled or not.
pub(crate) fn interface(words: &[u32], wanted: &[u32]) -> Result<Vec<u32>, Error> {
    let (mut header, insts) = read(words)?;
    let mut bound = header[3];
    let mut fresh = || {
        bound += 1;
        bound - 1
    };

    let mut binding: HashMap<u32, u32> = HashMap::new();
    let mut pointee: HashMap<u32, u32> = HashMap::new();
    let mut images: HashMap<u32, Vec<u32>> = HashMap::new(); // type -> operands
    let mut samplers: HashSet<u32> = HashSet::new();
    let mut sampled_of: HashMap<u32, u32> = HashMap::new(); // image type -> sampled image type
    let mut handles: Vec<(u32, u32)> = Vec::new(); // (variable, pointer type)
    let mut structs: HashMap<u32, Vec<u32>> = HashMap::new();
    let mut blocks: HashSet<u32> = HashSet::new();
    let mut float32 = None;
    let mut uniform_var = None; // (variable, pointer type)
    for inst in &insts {
        let a = &inst.a;
        match inst.op {
            OP_TYPE_FLOAT if a.get(1) == Some(&32) => float32 = Some(a[0]),
            OP_TYPE_IMAGE => {
                images.insert(a[0], a[1..].to_vec());
            }
            OP_TYPE_SAMPLER => {
                samplers.insert(a[0]);
            }
            OP_TYPE_SAMPLED_IMAGE => {
                sampled_of.insert(a[1], a[0]);
            }
            OP_TYPE_STRUCT => {
                structs.insert(a[0], a[1..].to_vec());
            }
            OP_TYPE_POINTER => {
                pointee.insert(a[0], a[2]);
            }
            OP_DECORATE if a.get(1) == Some(&DECORATION_BINDING) => {
                binding.insert(a[0], a[2]);
            }
            OP_DECORATE if a.get(1) == Some(&DECORATION_BLOCK) => {
                blocks.insert(a[0]);
            }
            OP_VARIABLE if a[2] == STORAGE_UNIFORM_CONSTANT => handles.push((a[1], a[0])),
            OP_VARIABLE if a[2] == STORAGE_UNIFORM => uniform_var = Some((a[1], a[0])),
            _ => {}
        }
    }

    // Texture variable -> its image type.
    let mut pairs: HashMap<u32, u32> = HashMap::new();
    let mut sampler_vars: HashSet<u32> = HashSet::new();
    for &(var, ptr) in &handles {
        let ty = *pointee.get(&ptr).ok_or_else(malformed)?;
        if !images.contains_key(&ty) {
            continue;
        }
        let b = *binding.get(&var).ok_or_else(malformed)?;
        // None for a texture only fetched from (`texelFetch`): naga leaves
        // out a sampler nothing samples with, and the texture is still made
        // one combined variable.
        let sampler = handles
            .iter()
            .find(|&&(v, p)| {
                pointee.get(&p).is_some_and(|t| samplers.contains(t))
                    && binding.get(&v) == Some(&(b + SAMPLER_OFFSET))
            })
            .map(|&(v, _)| v);
        pairs.insert(var, ty);
        sampler_vars.extend(sampler);
    }

    // The block naga wrapped: { inner } decorated Block.
    let mut unwrap = None; // (variable, wrapper, inner, new pointer type)
    if let Some((var, ptr)) = uniform_var {
        let wrapper = *pointee.get(&ptr).ok_or_else(malformed)?;
        if blocks.contains(&wrapper) {
            if let Some([inner]) = structs.get(&wrapper).map(Vec::as_slice) {
                if structs.contains_key(inner) {
                    unwrap = Some((var, wrapper, *inner, fresh()));
                }
            }
        }
    }

    let present: HashSet<u32> = pairs
        .keys()
        .filter_map(|v| binding.get(v))
        .copied()
        .collect();
    let missing: Vec<u32> = wanted
        .iter()
        .copied()
        .filter(|b| !present.contains(b))
        .collect();
    if pairs.is_empty() && unwrap.is_none() && missing.is_empty() {
        return Ok(words.to_vec());
    }

    // Every image type a combined variable needs: the pairs', and a 2D
    // float one for the missing.
    let mut new_types: Vec<Inst> = Vec::new();
    let mut image_types: Vec<u32> = Vec::new();
    for &ty in pairs.values() {
        if !image_types.contains(&ty) {
            image_types.push(ty);
        }
    }
    let mut missing_image = None;
    if !missing.is_empty() {
        let float = float32.ok_or_else(malformed)?;
        let operands = [float, 1, 0, 0, 0, 1, 0]; // 2D, not depth, arrayed or MS; sampled
        let found = images
            .iter()
            .find(|(_, o)| o.get(..6) == Some(&operands[..6]))
            .map(|(t, _)| *t);
        let ty = match found {
            Some(t) => t,
            None => {
                let t = fresh();
                let mut a = vec![t];
                a.extend_from_slice(&operands);
                new_types.push(Inst {
                    op: OP_TYPE_IMAGE,
                    a,
                });
                t
            }
        };
        if !image_types.contains(&ty) {
            image_types.push(ty);
        }
        missing_image = Some(ty);
    }
    // naga declares a sampled-image type where it first samples, after the
    // variables; each moves up beside its pointer.
    let mut combined_ptr: HashMap<u32, u32> = HashMap::new();
    image_types.sort_unstable();
    for ty in image_types {
        let sampled = match sampled_of.get(&ty) {
            Some(&s) => s,
            None => {
                let s = fresh();
                sampled_of.insert(ty, s);
                s
            }
        };
        new_types.push(Inst {
            op: OP_TYPE_SAMPLED_IMAGE,
            a: vec![sampled, ty],
        });
        let ptr = fresh();
        new_types.push(Inst {
            op: OP_TYPE_POINTER,
            a: vec![ptr, STORAGE_UNIFORM_CONSTANT, sampled],
        });
        combined_ptr.insert(ty, ptr);
    }
    let mut missing_vars: Vec<Inst> = Vec::new();
    let mut missing_annotations: Vec<Inst> = Vec::new();
    if let Some(ty) = missing_image {
        for b in &missing {
            let var = fresh();
            missing_vars.push(Inst {
                op: OP_VARIABLE,
                a: vec![combined_ptr[&ty], var, STORAGE_UNIFORM_CONSTANT],
            });
            missing_annotations.push(Inst {
                op: OP_DECORATE,
                a: vec![var, DECORATION_DESCRIPTOR_SET, 0],
            });
            missing_annotations.push(Inst {
                op: OP_DECORATE,
                a: vec![var, DECORATION_BINDING, *b],
            });
        }
    }

    let moved_sampled: HashSet<u32> = combined_ptr
        .keys()
        .filter_map(|ty| sampled_of.get(ty))
        .copied()
        .collect();
    let first_variable = insts.iter().position(|i| i.op == OP_VARIABLE);
    let first_function = insts
        .iter()
        .position(|i| i.op == OP_FUNCTION)
        .unwrap_or(insts.len());
    let first_decorate = insts.iter().position(|i| i.op == OP_DECORATE);

    let mut out: Vec<Inst> = Vec::new();
    let mut texture_load: HashMap<u32, u32> = HashMap::new(); // image value -> texture variable
    let mut alias: HashMap<u32, u32> = HashMap::new(); // pointer to the inner struct -> variable
    for (index, mut inst) in insts.into_iter().enumerate() {
        if Some(index) == first_decorate {
            out.append(&mut missing_annotations);
        }
        if Some(index) == first_variable {
            out.append(&mut new_types);
            out.append(&mut missing_vars);
        }
        // A chain through the pointer naga took to the inner struct is a
        // chain into the block itself.
        if matches!(inst.op, OP_ACCESS_CHAIN | OP_LOAD) {
            if let Some(&var) = inst.a.get(2).and_then(|p| alias.get(p)) {
                inst.a[2] = var;
                out.push(inst);
                continue;
            }
        }
        if let Some((var, wrapper, inner, ptr)) = unwrap {
            match inst.op {
                OP_DECORATE if inst.a[0] == wrapper && inst.a[1] == DECORATION_BLOCK => {
                    out.push(Inst {
                        op: OP_DECORATE,
                        a: vec![inner, DECORATION_BLOCK],
                    });
                    continue;
                }
                OP_MEMBER_DECORATE if inst.a[0] == wrapper => continue,
                OP_VARIABLE if inst.a[1] == var => {
                    out.push(Inst {
                        op: OP_TYPE_POINTER,
                        a: vec![ptr, STORAGE_UNIFORM, inner],
                    });
                    out.push(Inst {
                        op: OP_VARIABLE,
                        a: vec![ptr, var, STORAGE_UNIFORM],
                    });
                    continue;
                }
                OP_ACCESS_CHAIN if index > first_function && inst.a[2] == var => {
                    if inst.a.len() == 4 {
                        alias.insert(inst.a[1], var);
                    } else {
                        let mut a = inst.a;
                        a.remove(3);
                        out.push(Inst {
                            op: OP_ACCESS_CHAIN,
                            a,
                        });
                    }
                    continue;
                }
                _ => {}
            }
        }
        match inst.op {
            OP_DECORATE if sampler_vars.contains(&inst.a[0]) => {}
            OP_VARIABLE if sampler_vars.contains(&inst.a[1]) => {}
            OP_TYPE_SAMPLED_IMAGE if moved_sampled.contains(&inst.a[0]) => {}
            // The sampler variables' pointer type, now unused.
            OP_TYPE_POINTER
                if inst.a[1] == STORAGE_UNIFORM_CONSTANT && samplers.contains(&inst.a[2]) => {}
            OP_VARIABLE if pairs.contains_key(&inst.a[1]) => {
                let ty = pairs[&inst.a[1]];
                out.push(Inst {
                    op: OP_VARIABLE,
                    a: vec![combined_ptr[&ty], inst.a[1], STORAGE_UNIFORM_CONSTANT],
                });
            }
            OP_LOAD if sampler_vars.contains(&inst.a[2]) => {}
            OP_LOAD if pairs.contains_key(&inst.a[2]) => {
                // The image, out of a load of the combined variable.
                let var = inst.a[2];
                let ty = pairs[&var];
                let combined = fresh();
                out.push(Inst {
                    op: OP_LOAD,
                    a: vec![sampled_of[&ty], combined, var],
                });
                out.push(Inst {
                    op: OP_IMAGE,
                    a: vec![ty, inst.a[1], combined],
                });
                texture_load.insert(inst.a[1], var);
            }
            OP_SAMPLED_IMAGE => {
                let var = *texture_load.get(&inst.a[2]).ok_or_else(malformed)?;
                out.push(Inst {
                    op: OP_LOAD,
                    a: vec![inst.a[0], inst.a[1], var],
                });
            }
            _ => out.push(inst),
        }
    }
    header[3] = bound;
    Ok(write(header, out))
}
