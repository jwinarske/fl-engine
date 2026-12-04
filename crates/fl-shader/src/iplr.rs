// Derived in part from Flutter's impeller/runtime_stage/runtime_stage.fbs and
// runtime_stage_types.fbs (the IPLR schema) and
// impeller/compiler/runtime_stage_data.cc, Copyright 2013 The Flutter Authors.
// Used under the BSD-3-Clause license in LICENSES/LICENSE-flutter.

//! IPLR, impellerc's runtime stages flatbuffer (`runtime_stage.fbs`,
//! format version 2): a writer for the Vulkan stage fl-shader makes, and a
//! reader for the uniforms of any stage, which the parity tests compare.
//!
//! The writer lays the buffer out front to back, every offset pointing
//! forward as flatbuffers requires; impellerc's builder writes back to
//! front, so the bytes differ while what they decode to does not.

/// `UniformDataType`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum UniformType {
    #[default]
    Float,
    SampledImage,
    Struct,
}

/// `UniformDescription`, as the IPLR holds it. impellerc never writes its
/// `binding`, so neither does this.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Uniform {
    pub name: String,
    pub location: u64,
    pub kind: UniformType,
    pub bit_width: u64,
    pub rows: u64,
    pub columns: u64,
    pub array_elements: u64,
    /// One entry per 4 bytes: true for a float, false for padding.
    pub padding_layout: Vec<bool>,
    /// Name and size in bytes.
    pub struct_fields: Vec<(String, u64)>,
    pub struct_float_count: u64,
}

/// A runtime stage, as the IPLR holds it.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Stage {
    pub entrypoint: String,
    pub uniforms: Vec<Uniform>,
    pub shader: Vec<u8>,
}

use crate::fb::{u32_at, write_table, Table, F, T};

const IDENTIFIER: &[u8; 4] = b"IPLR";
const FORMAT_VERSION: u32 = 2;
const STAGE_FRAGMENT: u8 = 1;
/// `RuntimeStages.vulkan`.
const VULKAN: u16 = 4;

/// A file holding `stage` as its Vulkan stage, a fragment stage.
pub fn write(stage: &Stage) -> Vec<u8> {
    let uniforms = stage
        .uniforms
        .iter()
        .map(|u| {
            let mut t = vec![(0, F::Str(u.name.clone()))];
            let scalars = [
                (1, u.location),
                (4, u.bit_width),
                (5, u.rows),
                (6, u.columns),
                (7, u.array_elements),
                (10, u.struct_float_count),
            ];
            t.extend(
                scalars
                    .iter()
                    .filter(|(_, v)| *v != 0)
                    .map(|&(i, v)| (i, F::U64(v))),
            );
            let kind = match u.kind {
                UniformType::Float => 0,
                UniformType::SampledImage => 1,
                UniformType::Struct => 2,
            };
            if kind != 0 {
                t.push((3, F::U32(kind)));
            }
            if !u.padding_layout.is_empty() {
                t.push((
                    8,
                    F::Bytes(u.padding_layout.iter().map(|&f| u8::from(f)).collect()),
                ));
            }
            if !u.struct_fields.is_empty() {
                let fields = u
                    .struct_fields
                    .iter()
                    .map(|(name, size)| T(vec![(0, F::Str(name.clone())), (1, F::U64(*size))]))
                    .collect();
                t.push((9, F::Tables(fields)));
            }
            T(t)
        })
        .collect();
    let runtime_stage = T(vec![
        (0, F::U8(STAGE_FRAGMENT)),
        (1, F::Str(stage.entrypoint.clone())),
        (3, F::Tables(uniforms)),
        (4, F::Bytes(stage.shader.clone())),
    ]);
    let root = T(vec![
        (VULKAN, F::Table(runtime_stage)),
        (5, F::U32(FORMAT_VERSION)),
    ]);
    let mut buf = vec![0u8; 8];
    buf[4..8].copy_from_slice(IDENTIFIER);
    let at = write_table(&mut buf, &root);
    buf[0..4].copy_from_slice(&(at as u32).to_le_bytes());
    buf
}

/// The Vulkan stage of an IPLR file, or `None` if it has none or is not one.
pub fn read_vulkan(bytes: &[u8]) -> Option<Stage> {
    if bytes.get(4..8)? != IDENTIFIER {
        return None;
    }
    let root = Table {
        buf: bytes,
        pos: u32_at(bytes, 0)? as usize,
    };
    let v = root.table(VULKAN as usize)?;
    let uniforms = v
        .tables(3)
        .iter()
        .map(|u| Uniform {
            name: u.string(0),
            location: u.u64(1),
            kind: match u.u32(3) {
                1 => UniformType::SampledImage,
                2 => UniformType::Struct,
                _ => UniformType::Float,
            },
            bit_width: u.u64(4),
            rows: u.u64(5),
            columns: u.u64(6),
            array_elements: u.u64(7),
            padding_layout: u.bytes(8).unwrap_or(&[]).iter().map(|&b| b == 1).collect(),
            struct_fields: u
                .tables(9)
                .iter()
                .map(|f| (f.string(0), f.u64(1)))
                .collect(),
            struct_float_count: u.u64(10),
        })
        .collect();
    Some(Stage {
        entrypoint: v.string(1),
        uniforms,
        shader: v.bytes(4).unwrap_or(&[]).to_vec(),
    })
}

/// The backends an IPLR file holds a stage for, in the schema's order:
/// impellerc writes one for each target it is asked for, fl-shader the
/// Vulkan one alone. Empty if the bytes are not an IPLR file.
pub fn backends(bytes: &[u8]) -> Vec<&'static str> {
    const NAMES: [&str; 5] = ["sksl", "metal", "opengles", "opengles3", "vulkan"];
    if bytes.get(4..8) != Some(IDENTIFIER) {
        return Vec::new();
    }
    let Some(pos) = u32_at(bytes, 0) else {
        return Vec::new();
    };
    let root = Table {
        buf: bytes,
        pos: pos as usize,
    };
    NAMES
        .iter()
        .enumerate()
        .filter(|(i, _)| root.table(*i).is_some())
        .map(|(_, n)| *n)
        .collect()
}
