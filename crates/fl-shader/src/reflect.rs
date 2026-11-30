// Derived in part from Flutter's impeller/compiler/reflector.cc
// (GenerateRuntimeStageData, ReadStructMembers, GetArrayStride) and
// uniform_sorter.cc, Copyright 2013 The Flutter Authors. Used under the
// BSD-3-Clause license in crates/fl-shader/LICENSE-flutter.

//! A runtime stage's uniforms as impellerc reflects them for Vulkan
//! (`reflector.cc`: `GenerateRuntimeStageData` and `ReadStructMembers`),
//! from the declared uniforms and the offsets naga laid the block out at.
//!
//! Its quirks are kept, since fl-engine and Impeller read the result:
//! `GetArrayStride` gives an array of one the element's size, not the
//! stride; the struct is padded at its end to `max_member_alignment`,
//! computed as width × columns × vecsize (36 bytes for a `mat3`); matrices
//! are listed as arrays of columns; and arrays are left out of the float
//! count.

use naga::{AddressSpace, ArraySize, Module, TypeInner};

use crate::iplr::{Uniform, UniformType};
use crate::rewrite::{Rewritten, BLOCK};
use crate::Error;

#[derive(PartialEq)]
enum Kind {
    Padding,
    Float,
    Other,
}

/// `StructMember`, the fields the runtime stage reads.
struct StructMember {
    kind: Kind,
    name: String,
    size: usize,
    byte_length: usize,
    array_elements: Option<usize>,
    element_padding: usize,
}

/// (vecsize, columns, float) of a GLSL type the block can hold.
fn shape(ty: &str) -> Option<(usize, usize, bool)> {
    Some(match ty {
        "float" => (1, 1, true),
        "vec2" => (2, 1, true),
        "vec3" => (3, 1, true),
        "vec4" => (4, 1, true),
        "mat2" | "mat2x2" => (2, 2, true),
        "mat3" | "mat3x3" => (3, 3, true),
        "mat4" | "mat4x4" => (4, 4, true),
        "int" | "uint" | "bool" => (1, 1, false),
        "ivec2" | "uvec2" | "bvec2" => (2, 1, false),
        "ivec3" | "uvec3" | "bvec3" => (3, 1, false),
        "ivec4" | "uvec4" | "bvec4" => (4, 1, false),
        _ => return None,
    })
}

/// The uniforms in the order the IPLR lists them: the samplers, then the
/// block.
pub(crate) fn uniforms(module: &Module, rw: &Rewritten) -> Result<Vec<Uniform>, Error> {
    let mut out: Vec<Uniform> = rw
        .samplers
        .iter()
        .map(|s| Uniform {
            name: s.name.clone(),
            location: u64::from(s.location.unwrap_or(0)),
            kind: UniformType::SampledImage,
            rows: 1,
            columns: 1,
            ..Uniform::default()
        })
        .collect();

    let Some((_, block)) = module
        .global_variables
        .iter()
        .find(|(_, g)| g.space == AddressSpace::Uniform)
    else {
        return Ok(out);
    };
    let TypeInner::Struct { members, .. } = &module.types[block.ty].inner else {
        return Err(Error("the uniform block is not a struct".to_owned()));
    };
    if members.len() != rw.members.len() {
        return Err(Error(
            "the uniform block does not have the members declared".to_owned(),
        ));
    }

    let mut result: Vec<StructMember> = Vec::new();
    let mut current = 0usize;
    let mut max_alignment = 0usize;
    for (declared, laid) in rw.members.iter().zip(members) {
        let offset = laid.offset as usize;
        let (count, stride) = match &module.types[laid.ty].inner {
            TypeInner::Array {
                size: ArraySize::Constant(n),
                stride,
                ..
            } => (n.get() as usize, *stride as usize),
            _ => (1, 0),
        };
        if offset > current {
            let pad = offset - current;
            result.push(StructMember {
                kind: Kind::Padding,
                name: format!("_PADDING_{}_", declared.name),
                size: pad,
                byte_length: pad,
                array_elements: None,
                element_padding: 0,
            });
            current += pad;
        }
        let (vecsize, columns, float) = shape(&declared.ty).ok_or_else(|| {
            Error(format!(
                "uniform '{}' is a {}, which a runtime effect cannot take",
                declared.name, declared.ty
            ))
        })?;
        max_alignment = max_alignment.max(4 * columns * vecsize);
        let is_mat2 = columns == 2;
        // A mat2 is two vec4 columns in the block naga laid out.
        let array_elements = declared
            .array
            .then_some(if is_mat2 { count / 2 } else { count });
        // GetArrayStride<Size>: Size unless there is more than one element.
        let stride_or = |size: usize| {
            if array_elements.unwrap_or(1) <= 1 {
                size
            } else {
                stride
            }
        };
        let kind = if float { Kind::Float } else { Kind::Other };
        let (size, byte_length, array_elements, element_padding) = match (columns, vecsize) {
            (2, _) => {
                let count = array_elements.unwrap_or(1) * 2;
                (8, 16 * count, Some(count), 8)
            }
            (3, _) => {
                let count = array_elements.unwrap_or(1) * 3;
                (12, 16 * count, Some(count), 4)
            }
            (4, _) => {
                let stride = stride_or(64);
                (
                    64,
                    stride * array_elements.unwrap_or(1),
                    array_elements,
                    stride - 64,
                )
            }
            (_, 1) => {
                // A scalar's stride falls back to its size.
                let stride = match stride_or(0) {
                    0 => 4,
                    s => s,
                };
                (
                    4,
                    stride * array_elements.unwrap_or(1),
                    array_elements,
                    stride - 4,
                )
            }
            (_, v) => {
                let size = 4 * v;
                let stride = stride_or(size);
                (
                    size,
                    stride * array_elements.unwrap_or(1),
                    array_elements,
                    stride - size,
                )
            }
        };
        result.push(StructMember {
            kind,
            name: declared.name.clone(),
            size,
            byte_length,
            array_elements,
            element_padding,
        });
        current += byte_length;
    }
    if max_alignment > 0 && !current.is_multiple_of(max_alignment) {
        let pad = max_alignment - current % max_alignment;
        result.push(StructMember {
            kind: Kind::Padding,
            name: "_PADDING_".to_owned(),
            size: pad,
            byte_length: pad,
            array_elements: None,
            element_padding: 0,
        });
    }

    let mut padding_layout = Vec::new();
    let mut struct_fields = Vec::new();
    let mut float_count = 0usize;
    for m in &result {
        match m.kind {
            Kind::Padding => padding_layout.extend(std::iter::repeat_n(false, m.size.div_ceil(4))),
            Kind::Float => {
                struct_fields.push((
                    m.name.clone(),
                    (m.size * m.array_elements.unwrap_or(1)) as u64,
                ));
                match m.array_elements {
                    Some(n) if n > 1 => {
                        for _ in 0..n {
                            padding_layout.extend(std::iter::repeat_n(true, m.size / 4));
                            padding_layout
                                .extend(std::iter::repeat_n(false, m.element_padding / 4));
                        }
                    }
                    _ => {
                        let n = m.byte_length / 4;
                        float_count += n;
                        padding_layout.extend(std::iter::repeat_n(true, n));
                    }
                }
            }
            Kind::Other => {
                return Err(Error(format!(
                    "Non-floating-type struct member {} is not supported.",
                    m.name
                )))
            }
        }
    }
    out.push(Uniform {
        name: BLOCK.to_owned(),
        location: u64::from(rw.block_binding),
        kind: UniformType::Struct,
        padding_layout,
        struct_fields,
        struct_float_count: float_count as u64,
        ..Uniform::default()
    });
    Ok(out)
}

/// The block's size in bytes, as spirv-cross's `get_declared_struct_size`
/// gives it: the end of its last member.
pub(crate) fn block_size(module: &Module) -> u32 {
    module
        .global_variables
        .iter()
        .find(|(_, g)| g.space == AddressSpace::Uniform)
        .map_or(0, |(_, g)| match &module.types[g.ty].inner {
            TypeInner::Struct { members, .. } => members.last().map_or(0, |m| {
                m.offset + module.types[m.ty].inner.size(module.to_ctx())
            }),
            _ => 0,
        })
}
