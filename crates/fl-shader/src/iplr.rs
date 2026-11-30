// Derived in part from Flutter's impeller/runtime_stage/runtime_stage.fbs and
// runtime_stage_types.fbs (the IPLR schema) and
// impeller/compiler/runtime_stage_data.cc, Copyright 2013 The Flutter Authors.
// Used under the BSD-3-Clause license in crates/fl-shader/LICENSE-flutter.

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

enum F {
    U8(u8),
    U32(u32),
    U64(u64),
    Str(String),
    Bytes(Vec<u8>),
    Table(T),
    Tables(Vec<T>),
}

/// A table's fields, by index; defaults are left out by whoever makes it.
struct T(Vec<(u16, F)>);

fn pad_to(b: &mut Vec<u8>, align: usize) {
    while !b.len().is_multiple_of(align) {
        b.push(0);
    }
}

/// Points the offset at `slot` forward to `target`.
fn patch(b: &mut [u8], slot: usize, target: usize) {
    b[slot..slot + 4].copy_from_slice(&((target - slot) as u32).to_le_bytes());
}

/// Writes `t`'s vtable, then the table, then what it refers to, and
/// returns where the table starts.
fn write_table(b: &mut Vec<u8>, t: &T) -> usize {
    // 8-byte fields first, so each is aligned in an 8-aligned table.
    let mut fields: Vec<&(u16, F)> = t.0.iter().collect();
    fields.sort_by_key(|(_, f)| !matches!(f, F::U64(_)));
    let mut offsets = Vec::with_capacity(fields.len());
    let mut size = 4usize; // the vtable offset
    for (_, f) in &fields {
        let width = match f {
            F::U8(_) => 1,
            F::U64(_) => 8,
            _ => 4,
        };
        size = size.next_multiple_of(width);
        offsets.push(size);
        size += width;
    }
    let slots = t.0.iter().map(|(i, _)| *i as usize + 1).max().unwrap_or(0);
    pad_to(b, 2);
    let vtable = b.len();
    b.extend_from_slice(&((4 + 2 * slots) as u16).to_le_bytes());
    b.extend_from_slice(&(size as u16).to_le_bytes());
    let mut entries = vec![0u16; slots];
    for ((i, _), off) in fields.iter().zip(&offsets) {
        entries[*i as usize] = *off as u16;
    }
    for e in entries {
        b.extend_from_slice(&e.to_le_bytes());
    }
    pad_to(b, 8);
    let table = b.len();
    b.resize(table + size, 0);
    b[table..table + 4].copy_from_slice(&((table - vtable) as i32).to_le_bytes());
    let mut refs = Vec::new();
    for ((_, f), off) in fields.iter().zip(&offsets) {
        let at = table + off;
        match f {
            F::U8(v) => b[at] = *v,
            F::U32(v) => b[at..at + 4].copy_from_slice(&v.to_le_bytes()),
            F::U64(v) => b[at..at + 8].copy_from_slice(&v.to_le_bytes()),
            other => refs.push((at, other)),
        }
    }
    for (slot, f) in refs {
        let target = match f {
            F::Str(s) => {
                pad_to(b, 4);
                let at = b.len();
                b.extend_from_slice(&(s.len() as u32).to_le_bytes());
                b.extend_from_slice(s.as_bytes());
                b.push(0);
                at
            }
            F::Bytes(v) => {
                pad_to(b, 4);
                let at = b.len();
                b.extend_from_slice(&(v.len() as u32).to_le_bytes());
                b.extend_from_slice(v);
                at
            }
            F::Table(t) => write_table(b, t),
            F::Tables(ts) => {
                pad_to(b, 4);
                let at = b.len();
                b.extend_from_slice(&(ts.len() as u32).to_le_bytes());
                let base = b.len();
                b.resize(base + 4 * ts.len(), 0);
                for (k, t) in ts.iter().enumerate() {
                    let child = write_table(b, t);
                    patch(b, base + 4 * k, child);
                }
                at
            }
            F::U8(_) | F::U32(_) | F::U64(_) => continue,
        };
        patch(b, slot, target);
    }
    table
}

fn u16_at(b: &[u8], at: usize) -> Option<u16> {
    Some(u16::from_le_bytes(b.get(at..at + 2)?.try_into().ok()?))
}
fn u32_at(b: &[u8], at: usize) -> Option<u32> {
    Some(u32::from_le_bytes(b.get(at..at + 4)?.try_into().ok()?))
}
fn u64_at(b: &[u8], at: usize) -> Option<u64> {
    Some(u64::from_le_bytes(b.get(at..at + 8)?.try_into().ok()?))
}

/// A table in a buffer, every read bounds checked.
#[derive(Clone, Copy)]
struct Table<'a> {
    buf: &'a [u8],
    pos: usize,
}

impl<'a> Table<'a> {
    fn field(&self, i: usize) -> Option<usize> {
        let soffset = u32_at(self.buf, self.pos)? as i32;
        let vtable = usize::try_from(self.pos as i64 - i64::from(soffset)).ok()?;
        let slot = 4 + 2 * i;
        if slot >= usize::from(u16_at(self.buf, vtable)?) {
            return None;
        }
        match u16_at(self.buf, vtable + slot)? {
            0 => None,
            off => Some(self.pos + usize::from(off)),
        }
    }
    fn u32(&self, i: usize) -> u32 {
        self.field(i).and_then(|p| u32_at(self.buf, p)).unwrap_or(0)
    }
    fn u64(&self, i: usize) -> u64 {
        self.field(i).and_then(|p| u64_at(self.buf, p)).unwrap_or(0)
    }
    fn indirect(&self, i: usize) -> Option<usize> {
        let p = self.field(i)?;
        p.checked_add(u32_at(self.buf, p)? as usize)
    }
    fn table(&self, i: usize) -> Option<Table<'a>> {
        Some(Table {
            buf: self.buf,
            pos: self.indirect(i)?,
        })
    }
    fn bytes(&self, i: usize) -> Option<&'a [u8]> {
        let p = self.indirect(i)?;
        let n = u32_at(self.buf, p)? as usize;
        self.buf.get(p + 4..p + 4 + n)
    }
    fn string(&self, i: usize) -> String {
        self.bytes(i)
            .map(|b| String::from_utf8_lossy(b).into_owned())
            .unwrap_or_default()
    }
    fn tables(&self, i: usize) -> Vec<Table<'a>> {
        let Some(p) = self.indirect(i) else {
            return Vec::new();
        };
        let n = u32_at(self.buf, p).unwrap_or(0) as usize;
        (0..n)
            .filter_map(|k| {
                let e = p + 4 + 4 * k;
                Some(Table {
                    buf: self.buf,
                    pos: e.checked_add(u32_at(self.buf, e)? as usize)?,
                })
            })
            .collect()
    }
}
