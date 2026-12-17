// Derived in part from Flutter's impeller/shader_bundle/shader_bundle.fbs
// (the schema) and impeller/compiler/shader_bundle.cc and reflector.cc (what
// a bundle's stage holds), Copyright 2013 The Flutter Authors. Used under
// the BSD-3-Clause license in LICENSES/LICENSE-flutter.

//! impellerc's shader bundles (`shader_bundle.fbs`, format version 2), the
//! form Flutter GPU loads shaders in: a manifest read, each stage's
//! reflection, a writer for the Vulkan stages fl-shader makes, and a reader
//! the parity tests compare with.
//!
//! The reflection is what fl-engine's `gpu::bundle` and the engine read of
//! a stage: its vertex inputs by location, laid out one after another; its
//! uniform blocks, with each member's std140 offset; its textures; each at
//! the set and binding the rewrite gave it, and only those the entry point
//! uses, as impellerc's reflector lists them. A block's size is impellerc's:
//! the end of its last member, rounded up to a multiple of the largest
//! member's width times its columns and vector size, so a block whose
//! `mat4` is followed by a `vec3` is 128 bytes, where std140 makes it 80.
//!
//! impellerc lists a stage's blocks and textures in the order glslang
//! numbers their ids; here they are in binding order. fl-engine and Flutter
//! find each by its name, so the order changes nothing drawn.

use std::path::Path;

use crate::fb::{u32_at, write_table, Table, F, T};
use crate::Error;

const IDENTIFIER: &[u8; 4] = b"IPSB";
/// `ShaderBundleFormatVersion.kVersion`.
const FORMAT_VERSION: u32 = 2;
/// `Shader.metal_desktop`.
const METAL_DESKTOP: u16 = 2;
/// `Shader.vulkan`.
const VULKAN: u16 = 5;
/// `ShaderStage.kFragment`.
const STAGE_FRAGMENT: u8 = 1;

/// `InputDataType`.
pub mod input_type {
    pub const BOOLEAN: u32 = 0;
    pub const SIGNED_INT: u32 = 5;
    pub const UNSIGNED_INT: u32 = 6;
    pub const FLOAT: u32 = 9;
}

/// `UniformDataType`.
pub mod uniform_type {
    pub const BOOLEAN: u32 = 0;
    pub const SIGNED_INT: u32 = 5;
    pub const UNSIGNED_INT: u32 = 6;
    pub const HALF_FLOAT: u32 = 9;
    pub const FLOAT: u32 = 10;
}

/// What a manifest entry is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Vertex,
    Fragment,
    Compute,
}

/// One entry of a bundle manifest.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Entry {
    /// What the bundle names the shader, and Flutter asks for it by.
    pub name: String,
    pub kind: Kind,
    /// Its source, relative to the working directory.
    pub file: String,
}

/// `ShaderInput`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Input {
    pub name: String,
    pub location: u64,
    /// [`input_type`].
    pub ty: u32,
    pub bit_width: u64,
    pub vec_size: u64,
    pub columns: u64,
    /// Bytes from the start of a vertex laid out as the stage declares its
    /// inputs.
    pub offset: u64,
}

/// `ShaderUniformStructField`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Field {
    pub name: String,
    /// [`uniform_type`].
    pub ty: u32,
    pub offset: u64,
    /// An array's element's own size, as impellerc gives it (a `vec3`'s
    /// 12, where std140 strides it 16), or the whole member's size.
    pub element_size: u64,
    /// The whole member, every element of an array.
    pub total_size: u64,
    /// 0 for a member that is not an array.
    pub array_elements: u64,
    pub vec_size: u64,
    pub columns: u64,
}

/// `ShaderUniformStruct`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Block {
    pub name: String,
    pub set: u64,
    pub binding: u64,
    /// With impellerc's padding.
    pub size: u64,
    pub fields: Vec<Field>,
}

/// `ShaderUniformTexture`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Texture {
    pub name: String,
    pub set: u64,
    pub binding: u64,
}

/// `BackendShader`: one shader's Vulkan stage.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Stage {
    /// A vertex stage; a fragment stage otherwise.
    pub vertex: bool,
    pub entrypoint: String,
    pub inputs: Vec<Input>,
    pub blocks: Vec<Block>,
    pub textures: Vec<Texture>,
    pub shader: Vec<u8>,
}

/// The entries of `json`, impellerc's `--shader-bundle` manifest, in its
/// order. An entry's keys besides `type` and `file` are left alone.
pub(crate) fn manifest(json: &str) -> Result<Vec<Entry>, Error> {
    let mut p = Json {
        b: json.as_bytes(),
        at: 0,
    };
    let mut out = Vec::new();
    p.expect(b'{')?;
    if p.peek() == Some(b'}') {
        return Ok(out);
    }
    loop {
        let name = p.string()?;
        p.expect(b':')?;
        p.expect(b'{')?;
        let (mut kind, mut file) = (None, None);
        loop {
            let key = p.string()?;
            p.expect(b':')?;
            match key.as_str() {
                "type" => kind = Some(p.string()?),
                "file" => file = Some(p.string()?),
                // Another key, of any value, is not fl-shader's to read.
                _ => p.skip()?,
            }
            if !p.more()? {
                break;
            }
        }
        let kind = match kind.as_deref() {
            Some("vertex") => Kind::Vertex,
            Some("fragment") => Kind::Fragment,
            Some("compute") => Kind::Compute,
            Some(other) => {
                return Err(Error(format!(
                    "the shader bundle's `{name}` is of type `{other}`: vertex, fragment or \
                     compute"
                )))
            }
            None => return Err(Error(format!("the shader bundle's `{name}` has no type"))),
        };
        let file =
            file.ok_or_else(|| Error(format!("the shader bundle's `{name}` has no file")))?;
        out.push(Entry { name, kind, file });
        if !p.more()? {
            break;
        }
    }
    if p.peek().is_some() {
        return Err(p.malformed());
    }
    Ok(out)
}

/// Just enough JSON for a manifest: objects of strings.
struct Json<'a> {
    b: &'a [u8],
    at: usize,
}

impl Json<'_> {
    fn space(&mut self) {
        while self.b.get(self.at).is_some_and(u8::is_ascii_whitespace) {
            self.at += 1;
        }
    }

    fn peek(&mut self) -> Option<u8> {
        self.space();
        self.b.get(self.at).copied()
    }

    fn malformed(&self) -> Error {
        Error(format!(
            "the shader bundle's manifest is not JSON fl-shader reads, at byte {}",
            self.at
        ))
    }

    fn expect(&mut self, c: u8) -> Result<(), Error> {
        if self.peek() != Some(c) {
            return Err(self.malformed());
        }
        self.at += 1;
        Ok(())
    }

    /// After a member: whether another follows, the object's `}` read if
    /// not.
    fn more(&mut self) -> Result<bool, Error> {
        match self.peek() {
            Some(b',') => {
                self.at += 1;
                Ok(true)
            }
            Some(b'}') => {
                self.at += 1;
                Ok(false)
            }
            _ => Err(self.malformed()),
        }
    }

    /// Any value, read past: a string, a number, `true`, `false`, `null`,
    /// an object or an array.
    fn skip(&mut self) -> Result<(), Error> {
        match self.peek().ok_or_else(|| self.malformed())? {
            b'"' => self.string().map(|_| ()),
            open @ (b'{' | b'[') => {
                let close = if open == b'{' { b'}' } else { b']' };
                self.at += 1;
                if self.peek() == Some(close) {
                    self.at += 1;
                    return Ok(());
                }
                loop {
                    if open == b'{' {
                        self.string()?;
                        self.expect(b':')?;
                    }
                    self.skip()?;
                    match self.peek() {
                        Some(b',') => self.at += 1,
                        Some(c) if c == close => {
                            self.at += 1;
                            return Ok(());
                        }
                        _ => return Err(self.malformed()),
                    }
                }
            }
            _ => {
                let start = self.at;
                while self
                    .b
                    .get(self.at)
                    .is_some_and(|c| c.is_ascii_alphanumeric() || b"+-.".contains(c))
                {
                    self.at += 1;
                }
                if self.at == start {
                    return Err(self.malformed());
                }
                Ok(())
            }
        }
    }

    fn string(&mut self) -> Result<String, Error> {
        self.expect(b'"')?;
        let mut out = Vec::new();
        loop {
            match *self.b.get(self.at).ok_or_else(|| self.malformed())? {
                b'"' => break,
                b'\\' => {
                    self.at += 1;
                    let c = *self.b.get(self.at).ok_or_else(|| self.malformed())?;
                    match c {
                        b'"' | b'\\' | b'/' => out.push(c),
                        b'n' => out.push(b'\n'),
                        b't' => out.push(b'\t'),
                        b'r' => out.push(b'\r'),
                        b'b' => out.push(0x08),
                        b'f' => out.push(0x0c),
                        b'u' => {
                            let hex = self
                                .b
                                .get(self.at + 1..self.at + 5)
                                .and_then(|h| std::str::from_utf8(h).ok())
                                .and_then(|h| u32::from_str_radix(h, 16).ok())
                                .and_then(char::from_u32)
                                .ok_or_else(|| self.malformed())?;
                            let mut utf8 = [0; 4];
                            out.extend_from_slice(hex.encode_utf8(&mut utf8).as_bytes());
                            self.at += 4;
                        }
                        _ => return Err(self.malformed()),
                    }
                }
                c => out.push(c),
            }
            self.at += 1;
        }
        self.at += 1;
        String::from_utf8(out).map_err(|_| self.malformed())
    }
}

/// The stage `module` compiled, as a bundle holds it: what its entry point
/// uses, and `shader`, its SPIR-V.
pub(crate) fn reflect(
    input: &Path,
    module: &naga::Module,
    info: &naga::valid::ModuleInfo,
    vertex: bool,
    shader: Vec<u8>,
) -> Result<Stage, Error> {
    use naga::{AddressSpace, Binding, ScalarKind, TypeInner};
    let gctx = module.to_ctx();
    let used = info.get_entry_point(0);
    let mut stage = Stage {
        vertex,
        entrypoint: crate::entry_point_name_for(input, if vertex { "vertex" } else { "fragment" }),
        shader,
        ..Stage::default()
    };

    if vertex {
        for arg in &module.entry_points[0].function.arguments {
            let Some(Binding::Location { location, .. }) = arg.binding else {
                continue;
            };
            // A matrix input takes a location per column, which naga does
            // not lay out as glslang does; flutter_scene declares its
            // instance transforms as four vec4s.
            let (scalar, vec_size, columns) = match module.types[arg.ty].inner {
                TypeInner::Scalar(s) => (s, 1, 1),
                TypeInner::Vector { size, scalar } => (scalar, size as u64, 1),
                _ => {
                    return Err(Error(crate::diagnostic::failed(
                        input,
                        &format!(
                            "the vertex input `{}` is not a scalar or a vector; declare a \
                             matrix as its columns",
                            arg.name.as_deref().unwrap_or("")
                        ),
                    )))
                }
            };
            stage.inputs.push(Input {
                name: arg.name.clone().unwrap_or_default(),
                location: u64::from(location),
                ty: match scalar.kind {
                    ScalarKind::Sint => input_type::SIGNED_INT,
                    ScalarKind::Uint => input_type::UNSIGNED_INT,
                    ScalarKind::Bool => input_type::BOOLEAN,
                    _ => input_type::FLOAT,
                },
                bit_width: u64::from(scalar.width) * 8,
                vec_size,
                columns,
                offset: 0,
            });
        }
        stage.inputs.sort_by_key(|i| i.location);
        let mut offset = 0;
        for i in &mut stage.inputs {
            i.offset = offset;
            offset += i.bit_width / 8 * i.vec_size * i.columns;
        }
    }

    for (handle, var) in module.global_variables.iter() {
        if used[handle].is_empty() {
            continue;
        }
        let Some(rb) = &var.binding else { continue };
        match (var.space, &module.types[var.ty].inner) {
            (AddressSpace::Uniform, TypeInner::Struct { members, .. }) => {
                // impellerc's reflector has no uniform type for a struct
                // member, and refuses the bundle.
                if let Some(m) = members
                    .iter()
                    .find(|m| matches!(element(module, m.ty).1, TypeInner::Struct { .. }))
                {
                    return Err(Error(crate::diagnostic::failed(
                        input,
                        &format!(
                            "the uniform block `{}`'s member `{}` is a struct, which a shader \
                             bundle cannot describe",
                            module.types[var.ty].name.as_deref().unwrap_or(""),
                            m.name.as_deref().unwrap_or("")
                        ),
                    )));
                }
                stage.blocks.push(block(module, &gctx, var.ty, members, rb));
            }
            (AddressSpace::Handle, TypeInner::Image { .. }) => {
                let name = var.name.as_deref().unwrap_or_default();
                stage.textures.push(Texture {
                    // The rewrite's half of a split sampler.
                    name: name.strip_suffix("_flTex").unwrap_or(name).to_owned(),
                    set: u64::from(rb.group),
                    binding: u64::from(rb.binding),
                });
            }
            _ => {}
        }
    }
    stage.blocks.sort_by_key(|b| b.binding);
    stage.textures.sort_by_key(|t| t.binding);
    Ok(stage)
}

/// A uniform block's description, as impellerc's `ReadStructMembers`
/// describes its members and its padding sizes it.
fn block(
    module: &naga::Module,
    gctx: &naga::proc::GlobalCtx,
    ty: naga::Handle<naga::Type>,
    members: &[naga::StructMember],
    rb: &naga::ResourceBinding,
) -> Block {
    let fields: Vec<Field> = members.iter().map(|m| field(module, gctx, m)).collect();
    // impellerc's size: the end of the last member, up to a multiple of the
    // largest member's width x columns x vector size.
    let align = members
        .iter()
        .map(|m| {
            let (_, inner) = element(module, m.ty);
            match *inner {
                naga::TypeInner::Scalar(s) => u64::from(s.width),
                naga::TypeInner::Vector { size, scalar } => u64::from(scalar.width) * size as u64,
                naga::TypeInner::Matrix {
                    columns,
                    rows,
                    scalar,
                } => u64::from(scalar.width) * columns as u64 * rows as u64,
                _ => 16,
            }
        })
        .max()
        .unwrap_or(1)
        .max(1);
    let end = fields.last().map_or(0, |f| f.offset + f.total_size);
    Block {
        name: module.types[ty].name.clone().unwrap_or_default(),
        set: u64::from(rb.group),
        binding: u64::from(rb.binding),
        size: end.div_ceil(align) * align,
        fields,
    }
}

/// A member's array length (`None` if it is not one) and element type.
fn element(
    module: &naga::Module,
    ty: naga::Handle<naga::Type>,
) -> (Option<(u64, u64)>, &naga::TypeInner) {
    match module.types[ty].inner {
        naga::TypeInner::Array {
            base,
            size: naga::ArraySize::Constant(n),
            stride,
        } => (
            Some((u64::from(n.get()), u64::from(stride))),
            &module.types[base].inner,
        ),
        ref inner => (None, inner),
    }
}

/// A member as impellerc's `ReadStructMembers` describes it. Its cases are
/// kept, as they decide every number: a `mat2` or `mat3` is an array of
/// its columns, 8 or 12 bytes each in 16; a `mat4`, a float vector, an
/// `ivec2` or `uvec2`, a half vector and a scalar are what they are; and
/// anything else falls to its catch-all, which gives no vector size or
/// columns. A stride is `GetArrayStride`'s: the array's own for an array of
/// more than one, the element's size otherwise.
fn field(module: &naga::Module, gctx: &naga::proc::GlobalCtx, m: &naga::StructMember) -> Field {
    use naga::{ScalarKind, TypeInner};
    let (array, inner) = element(module, m.ty);
    let elements = array.map_or(1, |a| a.0);
    let stride_of = |size: u64| match array {
        Some((n, stride)) if n > 1 => stride,
        _ => size,
    };
    let (scalar, vec_size, columns) = match *inner {
        TypeInner::Scalar(s) => (Some(s), 1, 1),
        TypeInner::Vector { size, scalar } => (Some(scalar), size as u64, 1),
        TypeInner::Matrix {
            columns,
            rows,
            scalar,
        } => (Some(scalar), rows as u64, columns as u64),
        _ => (None, 0, 0),
    };
    let ty = match scalar.map(|s| (s.kind, s.width)) {
        Some((ScalarKind::Float, 2)) => uniform_type::HALF_FLOAT,
        Some((ScalarKind::Sint, _)) => uniform_type::SIGNED_INT,
        Some((ScalarKind::Uint, _)) => uniform_type::UNSIGNED_INT,
        Some((ScalarKind::Bool, _)) => uniform_type::BOOLEAN,
        _ => uniform_type::FLOAT,
    };
    let base = Field {
        name: m.name.clone().unwrap_or_default(),
        ty,
        offset: u64::from(m.offset),
        array_elements: array.map_or(0, |a| a.0),
        ..Field::default()
    };
    let width = scalar.map_or(0, |s| u64::from(s.width));
    let kind = scalar.map(|s| s.kind);
    let float32 = kind == Some(ScalarKind::Float) && width == 4;
    let half = kind == Some(ScalarKind::Float) && width == 2;
    let int32 = matches!(kind, Some(ScalarKind::Sint | ScalarKind::Uint)) && width == 4;
    match (vec_size, columns) {
        // A matrix of two or three columns: an array of them.
        (2, 2) | (3, 3) if float32 => {
            let count = elements * columns;
            Field {
                element_size: if columns == 2 { 8 } else { 12 },
                total_size: 16 * count,
                array_elements: count,
                vec_size,
                columns,
                ..base
            }
        }
        (4, 4) if float32 => Field {
            element_size: 64,
            total_size: stride_of(64) * elements,
            vec_size,
            columns,
            ..base
        },
        (2..=4, 1) if float32 || half || (int32 && vec_size == 2) => {
            let size = width * vec_size;
            Field {
                element_size: size,
                total_size: stride_of(size) * elements,
                vec_size,
                columns,
                ..base
            }
        }
        (1, 1) if scalar.is_some() && width <= 4 => Field {
            element_size: width,
            total_size: stride_of(width) * elements,
            vec_size,
            columns,
            ..base
        },
        // The catch-all: its size, and no vector size or columns.
        _ => {
            let size = match scalar {
                Some(_) => width * vec_size * columns,
                None => u64::from(inner.size(*gctx)),
            };
            Field {
                element_size: size,
                total_size: stride_of(size) * elements,
                ..base
            }
        }
    }
}

/// A bundle of `stages`, each its name's Vulkan stage, and with `macos` its
/// Metal desktop one as well: the same SPIR-V, for a bundle trimmed to what
/// macOS is known to use.
pub(crate) fn write(stages: &[(String, Stage)], macos: bool) -> Vec<u8> {
    let shaders = stages
        .iter()
        .map(|(name, s)| {
            let mut shader = vec![(0, F::Str(name.clone()))];
            if macos {
                shader.push((METAL_DESKTOP, F::Table(backend(s))));
            }
            shader.push((VULKAN, F::Table(backend(s))));
            T(shader)
        })
        .collect();
    let root = T(vec![(0, F::Tables(shaders)), (1, F::U32(FORMAT_VERSION))]);
    let mut buf = vec![0u8; 8];
    buf[4..8].copy_from_slice(IDENTIFIER);
    let at = write_table(&mut buf, &root);
    buf[0..4].copy_from_slice(&(at as u32).to_le_bytes());
    buf
}

/// `BackendShader`, of `s`.
fn backend(s: &Stage) -> T {
    // Defaults left out, as a flatbuffer builder leaves them.
    let u64s = |fields: &[(u16, u64)]| -> Vec<(u16, F)> {
        fields
            .iter()
            .filter(|(_, v)| *v != 0)
            .map(|&(i, v)| (i, F::U64(v)))
            .collect()
    };
    let inputs = s
        .inputs
        .iter()
        .map(|i| {
            let mut t = vec![(0, F::Str(i.name.clone()))];
            t.extend(u64s(&[
                (1, i.location),
                (5, i.bit_width),
                (6, i.vec_size),
                (7, i.columns),
                (8, i.offset),
            ]));
            if i.ty != 0 {
                t.push((4, F::U32(i.ty)));
            }
            T(t)
        })
        .collect();
    let blocks = s
        .blocks
        .iter()
        .map(|b| {
            let fields = b
                .fields
                .iter()
                .map(|f| {
                    let mut t = vec![(0, F::Str(f.name.clone()))];
                    if f.ty != 0 {
                        t.push((1, F::U32(f.ty)));
                    }
                    t.extend(u64s(&[
                        (2, f.offset),
                        (3, f.element_size),
                        (4, f.total_size),
                        (5, f.array_elements),
                        (6, f.vec_size),
                        (7, f.columns),
                    ]));
                    T(t)
                })
                .collect();
            let mut t = vec![(0, F::Str(b.name.clone()))];
            t.extend(u64s(&[(2, b.set), (3, b.binding), (4, b.size)]));
            t.push((5, F::Tables(fields)));
            T(t)
        })
        .collect();
    let textures = s
        .textures
        .iter()
        .map(|x| {
            let mut t = vec![(0, F::Str(x.name.clone()))];
            t.extend(u64s(&[(2, x.set), (3, x.binding)]));
            T(t)
        })
        .collect();
    let mut backend = vec![(1, F::Str(s.entrypoint.clone()))];
    if !s.vertex {
        backend.push((0, F::U8(STAGE_FRAGMENT)));
    }
    backend.push((2, F::Tables(inputs)));
    backend.push((3, F::Tables(blocks)));
    backend.push((4, F::Tables(textures)));
    backend.push((5, F::Bytes(s.shader.clone())));
    T(backend)
}

/// Each shader of a bundle that has a Vulkan stage, by name, or `None` if
/// the bytes are not a bundle of this format version.
pub fn read(bytes: &[u8]) -> Option<Vec<(String, Stage)>> {
    if bytes.get(4..8)? != IDENTIFIER {
        return None;
    }
    let root = Table {
        buf: bytes,
        pos: u32_at(bytes, 0)? as usize,
    };
    if root.u32(1) != FORMAT_VERSION {
        return None;
    }
    let shaders = root
        .tables(0)
        .iter()
        .filter_map(|s| {
            let v = s.table(VULKAN as usize)?;
            let stage = Stage {
                vertex: v.u8(0) != STAGE_FRAGMENT,
                entrypoint: v.string(1),
                inputs: v
                    .tables(2)
                    .iter()
                    .map(|i| Input {
                        name: i.string(0),
                        location: i.u64(1),
                        ty: i.u32(4),
                        bit_width: i.u64(5),
                        vec_size: i.u64(6),
                        columns: i.u64(7),
                        offset: i.u64(8),
                    })
                    .collect(),
                blocks: v
                    .tables(3)
                    .iter()
                    .map(|b| Block {
                        name: b.string(0),
                        set: b.u64(2),
                        binding: b.u64(3),
                        size: b.u64(4),
                        fields: b
                            .tables(5)
                            .iter()
                            .map(|f| Field {
                                name: f.string(0),
                                ty: f.u32(1),
                                offset: f.u64(2),
                                element_size: f.u64(3),
                                total_size: f.u64(4),
                                array_elements: f.u64(5),
                                vec_size: f.u64(6),
                                columns: f.u64(7),
                            })
                            .collect(),
                    })
                    .collect(),
                textures: v
                    .tables(4)
                    .iter()
                    .map(|t| Texture {
                        name: t.string(0),
                        set: t.u64(2),
                        binding: t.u64(3),
                    })
                    .collect(),
                shader: v.bytes(5).unwrap_or_default().to_vec(),
            };
            Some((s.string(0), stage))
        })
        .collect();
    Some(shaders)
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use super::*;

    /// For macOS each stage is in the Metal place as well, the same one, so
    /// a bundle trimmed to Metal has it; elsewhere that place is empty.
    #[test]
    fn a_macos_bundle_holds_the_stage_in_the_metal_place_too() {
        let stage = Stage {
            vertex: false,
            entrypoint: "main".into(),
            inputs: Vec::new(),
            blocks: Vec::new(),
            textures: Vec::new(),
            shader: vec![3, 2, 35, 7],
        };
        let of = |macos: bool, slot: u16| {
            let bytes = write(&[("S".into(), stage.clone())], macos);
            let root = Table {
                buf: &bytes,
                pos: u32_at(&bytes, 0).unwrap() as usize,
            };
            let shader = root.tables(0).remove(0);
            shader
                .table(slot as usize)
                .map(|t| (t.u8(0), t.string(1), t.bytes(5).unwrap().to_vec()))
        };
        let vulkan = of(false, VULKAN).unwrap();
        assert_eq!(vulkan.1, "main");
        assert!(of(false, METAL_DESKTOP).is_none());
        assert_eq!(of(true, VULKAN).unwrap(), vulkan);
        assert_eq!(of(true, METAL_DESKTOP).unwrap(), vulkan);
    }
}
