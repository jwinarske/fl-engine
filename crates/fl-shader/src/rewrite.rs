//! Flutter's shader dialect rewritten into GLSL naga's front end reads,
//! doing what glslang and impellerc do that naga does not.
//!
//! The source is preprocessed first, with impellerc's macros and those
//! `--define` gives, so the rewrite sees tokens: macros expanded, inactive
//! branches gone. Then:
//!
//! - `#version` becomes 460 core, which impellerc forces whatever the file
//!   says. Precision qualifiers go: 4.60 core gives them no meaning.
//! - Loose uniforms are gathered into one std140 block, the default block
//!   glslang's relaxed Vulkan rules make, at set 0.
//! - Bindings go in declaration order from 64, the block taking the place
//!   of its first member, as glslang auto-binds with impellerc's base.
//! - A `sampler2D`, which naga has no type for, becomes a `texture2D` and a
//!   `sampler`, each use `sampler2D(texture, sampler)`; [`crate::spirv`]
//!   makes them one combined image-sampler again.
//! - A `mat2`, which naga refuses in a std140 block, becomes two `vec4`
//!   columns, which is its std140 layout, each use rebuilding the matrix.
//! - An array declared without a size takes one more than the highest
//!   constant index used, as glslang sizes it.
//! - An input or output without a location gets the next free one, as
//!   glslang's automatic mapping gives it.
//! - A function taking a `sampler2D` is copied for each uniform its calls
//!   pass, the uniform in the parameter's place, so each image is loaded
//!   where it is sampled, as inlining leaves impellerc's output.
//! - `const` goes from parameters (`const in float x`), which naga does not
//!   parse.
//! - A global whose initializer reads a uniform is declared bare and
//!   assigned at the start of `main()`, where glslang runs it; naga takes
//!   constant initializers only.
//! - A uniform array's `length()` is its declared size, a constant.
//! - A half-float literal's suffix (`0.5hf`) is blanked before lexing:
//!   Impeller's shader library writes them for `float16_t`, which its
//!   `types.glsl` makes `float` on every target but Metal for iOS, and
//!   pp-rs refuses the suffix.
//!
//! A Flutter GPU bundle's stage ([`Mode::Bundle`]) differs, as impellerc's
//! shader bundles do from its runtime stages:
//!
//! - `IMPELLER_TARGET_VULKAN` is defined, as `shader_bundle.cc` defines it
//!   for the Vulkan stage, and `IMPELLER_GRAPHICS_BACKEND`, a runtime
//!   stage's, is not.
//! - Uniforms are declared in blocks, which are kept, each std140 at set
//!   0. A loose uniform is refused.
//! - Bindings go in declaration order, blocks and samplers alike, from 0 in
//!   a vertex stage and from 64 in a fragment stage. A declaration nothing
//!   uses still takes its number.
//! - A `samplerCube` is split and recombined as a `sampler2D` is, as a
//!   uniform and as a function's parameter.
//! - The samplers are declared first: a shader's helpers, in the files it
//!   includes, come before the samplers they are copied for.
//! - What glslang takes and naga does not: `gl_VertexIndex` and
//!   `gl_InstanceIndex` are `int` (naga's are `uint`); a `const int`
//!   shifted left past its sign is shifted as a `uint`, wrapping as glslang
//!   wraps it where naga's constant folding refuses; and `texture()` in a
//!   vertex stage is `textureLod(.., 0.0)`, the level it reads there, where
//!   naga takes it for a sample that needs derivatives.
//! - `gl_SampleMask[0]`, which naga does not know, is an `int` output of a
//!   fragment stage at [`SAMPLE_MASK_LOCATION`], which [`crate::spirv`]
//!   makes the built-in.
//!
//! Every token is written back on the line it came from, one line down for
//! the `#version` written first, so naga's errors name the right line.

use pp_rs::pp::Preprocessor;
use pp_rs::token::{Punct, TokenValue};

use crate::include::{self, Resolved};
use crate::{Defines, Error};

/// The default block's name, which impellerc's IPLR gives it.
pub(crate) const BLOCK: &str = "_RESERVED_IDENTIFIER_FIXUP_gl_DefaultUniformBlock";

/// impellerc's binding base for every resource kind.
pub(crate) const BINDING_BASE: u32 = 64;

/// A split sampler's sampler binds this far above its texture, out of the
/// way of every real binding; [`crate::spirv`] removes it.
pub(crate) const SAMPLER_OFFSET: u32 = 1000;

/// Where the output `gl_SampleMask[0]` is written to is declared: past any
/// location a device has, so past any the shader gives.
pub(crate) const SAMPLE_MASK_LOCATION: u32 = 1 << 16;
/// That output's name.
const SAMPLE_MASK: &str = "sampleMask_flOut";

/// Lines written before the source's first.
pub(crate) const LINE_OFFSET: usize = 1;

/// A uniform in the default block, as declared.
#[derive(Debug, Clone)]
pub(crate) struct Member {
    /// Its GLSL type: `float`, `vec3`, `mat4`, ...
    pub(crate) ty: String,
    pub(crate) name: String,
    /// Declared as an array.
    pub(crate) array: bool,
}

/// A `sampler2D`.
#[derive(Debug, Clone)]
pub(crate) struct Sampler {
    pub(crate) name: String,
    pub(crate) binding: u32,
    /// A `layout(location = N)` it was declared with.
    pub(crate) location: Option<u32>,
}

pub(crate) struct Rewritten {
    /// What naga reads.
    pub(crate) source: String,
    pub(crate) members: Vec<Member>,
    pub(crate) block_binding: u32,
    /// In the order impellerc's IPLR lists them: by location where one was
    /// given, then by first use, which is the order glslang numbers their
    /// ids in, the unused last.
    pub(crate) samplers: Vec<Sampler>,
}

#[derive(Debug, Clone, PartialEq)]
enum Kind {
    Ident,
    Number,
    Punct(Punct),
    /// A whole directive, written on its own line.
    Directive,
}

#[derive(Debug, Clone)]
struct Tok {
    kind: Kind,
    text: String,
    /// The line of the resolved source it came from, from one.
    line: usize,
}

impl Tok {
    fn is(&self, s: &str) -> bool {
        self.text == s && self.kind != Kind::Directive
    }
    fn ident(&self) -> Option<&str> {
        (self.kind == Kind::Ident).then_some(self.text.as_str())
    }
}

/// impellerc's macros for a Vulkan runtime stage, defined empty as shaderc
/// defines a macro given without a value (`compiler.cc`).
const PROGRAM_DEFINES: [&str; 2] = ["IMPELLER_GRAPHICS_BACKEND", "IMPELLER_DEVICE"];

/// impellerc's macros for a bundle's Vulkan stage: `IMPELLER_DEVICE`, which
/// it defines for every stage, and what `shader_bundle.cc` adds for
/// Vulkan. Not `IMPELLER_GRAPHICS_BACKEND`, which is a runtime stage's: a
/// bundled shader that includes `flutter/runtime_effect.glsl` meets its
/// `#error`, as it does in impellerc.
const BUNDLE_DEFINES: [&str; 2] = ["IMPELLER_DEVICE", "IMPELLER_TARGET_VULKAN"];

/// What impellerc defines for the stages it compiles beside the Vulkan one,
/// which fl-shader does not write: `--define` may name them only empty, as
/// impellerc refuses another definition while compiling those. The SkSL
/// and GLES runtime stages', which `flutter build` always asks for.
const PROGRAM_OTHERS: [&str; 3] = [
    "SKIA_GRAPHICS_BACKEND",
    "IMPELLER_TARGET_OPENGLES",
    "IMPELLER_OPENGLES_UNFLIPPED_DEPRECATED",
];

/// A bundle's Metal and OpenGL stages', which impellerc compiles before
/// its Vulkan stage (`shader_bundle.cc`).
const BUNDLE_OTHERS: [&str; 5] = [
    "IMPELLER_TARGET_METAL",
    "IMPELLER_TARGET_METAL_IOS",
    "IMPELLER_TARGET_METAL_DESKTOP",
    "IMPELLER_TARGET_OPENGLES",
    "IMPELLER_TARGET_OPENGL",
];

const PRECISION: [&str; 3] = ["highp", "mediump", "lowp"];

const QUALIFIERS: [&str; 10] = [
    "uniform",
    "in",
    "out",
    "flat",
    "smooth",
    "noperspective",
    "centroid",
    "invariant",
    "const",
    "buffer",
];

fn punct(p: Punct) -> &'static str {
    use Punct::*;
    match p {
        AddAssign => "+=",
        SubAssign => "-=",
        MulAssign => "*=",
        DivAssign => "/=",
        ModAssign => "%=",
        LeftShiftAssign => "<<=",
        RightShiftAssign => ">>=",
        AndAssign => "&=",
        XorAssign => "^=",
        OrAssign => "|=",
        Increment => "++",
        Decrement => "--",
        LogicalAnd => "&&",
        LogicalOr => "||",
        LogicalXor => "^^",
        LessEqual => "<=",
        GreaterEqual => ">=",
        EqualEqual => "==",
        NotEqual => "!=",
        LeftShift => "<<",
        RightShift => ">>",
        LeftBrace => "{",
        RightBrace => "}",
        LeftParen => "(",
        RightParen => ")",
        LeftBracket => "[",
        RightBracket => "]",
        LeftAngle => "<",
        RightAngle => ">",
        Semicolon => ";",
        Comma => ",",
        Colon => ":",
        Dot => ".",
        Equal => "=",
        Bang => "!",
        Minus => "-",
        Tilde => "~",
        Plus => "+",
        Star => "*",
        Slash => "/",
        Percent => "%",
        Pipe => "|",
        Caret => "^",
        Ampersand => "&",
        Question => "?",
    }
}

fn line_of(starts: &[usize], offset: usize) -> usize {
    match starts.binary_search(&offset) {
        Ok(i) => i + 1,
        Err(i) => i,
    }
}

/// `text` with each float literal's `hf` or `h` suffix blanked. Impeller's
/// shader library writes half literals for `float16_t`, which its
/// `types.glsl` makes `float` everywhere but Metal on iOS, and pp-rs
/// refuses the suffix. Spaces keep every offset and line where it was.
fn without_half_suffixes(text: &str) -> String {
    let b = text.as_bytes();
    let mut out = b.to_vec();
    let ident = |c: u8| c.is_ascii_alphanumeric() || c == b'_';
    let mut i = 0;
    while i < b.len() {
        let starts = (b[i].is_ascii_digit()
            || (b[i] == b'.' && b.get(i + 1).is_some_and(u8::is_ascii_digit)))
            && (i == 0 || !(ident(b[i - 1]) || b[i - 1] == b'.'));
        if !starts {
            i += 1;
            continue;
        }
        let hex = b[i] == b'0' && matches!(b.get(i + 1), Some(b'x' | b'X'));
        let mut j = i;
        while j < b.len()
            && (ident(b[j])
                || b[j] == b'.'
                || (!hex && matches!(b[j], b'+' | b'-') && matches!(b[j - 1], b'e' | b'E')))
        {
            j += 1;
        }
        let literal = &b[i..j];
        if !hex {
            if literal.ends_with(b"hf") || literal.ends_with(b"HF") {
                out[j - 2] = b' ';
                out[j - 1] = b' ';
            } else if literal.ends_with(b"h") || literal.ends_with(b"H") {
                out[j - 1] = b' ';
            }
        }
        i = j;
    }
    String::from_utf8(out).unwrap_or_else(|_| text.to_owned())
}

/// A preprocessor over `text`, with impellerc's macros for the stage and
/// those `defines` gives.
fn preprocessor<'a>(
    text: &'a str,
    bundle: bool,
    defines: &Defines,
) -> Result<Preprocessor<'a>, Error> {
    let mut pp = Preprocessor::new(text);
    let (own, others): (&[&str], &[&str]) = if bundle {
        (&BUNDLE_DEFINES, &BUNDLE_OTHERS)
    } else {
        (&PROGRAM_DEFINES, &PROGRAM_OTHERS)
    };
    for name in own {
        pp.add_define(name, "")
            .map_err(|(e, _)| Error(format!("defining {name}: {e:?}")))?;
    }
    // `--define`s, after impellerc's own; naming one of those, or one of
    // its other stages', is allowed only as impellerc defines it, empty.
    for (name, body) in defines.iter() {
        if (own.contains(&name) || others.contains(&name)) && !body.is_empty() {
            return Err(Error(format!(
                "<command line>: error: '#define' : Macro redefined; different substitutions: \
                 {name}"
            )));
        }
        pp.add_define(name, body).map_err(|(e, _)| {
            Error(format!(
                "<command line>: error: --define={name} {body}: {e:?}"
            ))
        })?;
    }
    Ok(pp)
}

/// The line, counted from 0, of the first include marker
/// ([`crate::include`]) that `text`, preprocessed as it will be compiled,
/// passes on and `is_marker` takes for one: the next include taken. `None`
/// where it passes on none, or stops at a mistake first, which compiling it
/// reports.
pub(crate) fn first_include(
    text: &str,
    bundle: bool,
    defines: &Defines,
    is_marker: &dyn Fn(usize, usize) -> bool,
) -> Option<usize> {
    let mut starts = vec![0usize];
    starts.extend(text.match_indices('\n').map(|(i, _)| i + 1));
    let text = without_half_suffixes(text);
    let pp = preprocessor(&text, bundle, defines).ok()?;
    for item in pp {
        let token = item.ok()?;
        if let TokenValue::Ident(name) = &token.value {
            if let Some(n) = include::marker_index(name) {
                let line = line_of(&starts, token.location.start as usize).saturating_sub(1);
                if is_marker(line, n) {
                    return Some(line);
                }
            }
        }
    }
    None
}

fn preprocess(src: &Resolved, bundle: bool, defines: &Defines) -> Result<Vec<Tok>, Error> {
    let mut starts = vec![0usize];
    starts.extend(src.text.match_indices('\n').map(|(i, _)| i + 1));
    let text = without_half_suffixes(&src.text);
    let pp = preprocessor(&text, bundle, defines)?;
    let mut out = Vec::new();
    for item in pp {
        let token = item.map_err(|(e, at)| {
            let line = line_of(&starts, at.start as usize);
            Error(format!("{}: error: {e:?}", src.locate(line)))
        })?;
        let line = line_of(&starts, token.location.start as usize);
        let (kind, text) = match token.value {
            TokenValue::Ident(s) => (Kind::Ident, s),
            TokenValue::Integer(i) => {
                if i.width != 32 {
                    return Err(Error(format!(
                        "{}: error: {}-bit integer literals are not supported",
                        src.locate(line),
                        i.width
                    )));
                }
                let suffix = if i.signed { "" } else { "u" };
                (Kind::Number, format!("{}{suffix}", i.value))
            }
            TokenValue::Float(f) => {
                if f.width != 32 || !f.value.is_finite() {
                    return Err(Error(format!(
                        "{}: error: the float literal does not fit in 32 bits",
                        src.locate(line)
                    )));
                }
                // The shortest text that reads back as the same value.
                let mut s = format!("{:?}", f.value);
                if !s.contains(['.', 'e']) {
                    s.push_str(".0");
                }
                (Kind::Number, s)
            }
            TokenValue::Punct(p) => (Kind::Punct(p), punct(p).to_owned()),
            // Written fresh as 460 core.
            TokenValue::Version(_) => continue,
            TokenValue::Pragma(_) => continue,
            TokenValue::Extension(e) => {
                let words: Vec<String> = e
                    .tokens
                    .iter()
                    .map(|t| match &t.value {
                        TokenValue::Ident(s) => s.clone(),
                        TokenValue::Punct(p) => punct(*p).to_owned(),
                        _ => String::new(),
                    })
                    .collect();
                (Kind::Directive, format!("#extension {}", words.join(" ")))
            }
        };
        out.push(Tok { kind, text, line });
    }
    Ok(out)
}

/// A top-level statement: `start..end` of the tokens.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Stmt {
    /// Ends with `;`.
    Decl(usize, usize),
    /// A function definition, ending with its body's `}`.
    Function(usize, usize),
    Directive(usize),
}

fn statements(t: &[Tok], src: &Resolved) -> Result<Vec<Stmt>, Error> {
    let mut out = Vec::new();
    // The brackets open, innermost last: a closing one must match it.
    let mut open: Vec<&str> = Vec::new();
    let mut start = 0;
    let mut function = false;
    for (i, tok) in t.iter().enumerate() {
        let depth = open.len();
        if tok.kind == Kind::Directive {
            if depth == 0 && i == start {
                out.push(Stmt::Directive(i));
                start = i + 1;
            }
            continue;
        }
        match tok.text.as_str() {
            "{" | "(" | "[" => {
                if depth == 0 && tok.is("{") {
                    function = i > start && t[i - 1].is(")");
                }
                open.push(tok.text.as_str());
            }
            "}" | ")" | "]" => {
                let opener = match tok.text.as_str() {
                    "}" => "{",
                    ")" => "(",
                    _ => "[",
                };
                if open.pop() != Some(opener) {
                    return Err(Error(format!(
                        "{}: error: {}",
                        src.locate(tok.line),
                        crate::diagnostic::unexpected(&tok.text)
                    )));
                }
                if open.is_empty() && tok.is("}") && function {
                    out.push(Stmt::Function(start, i + 1));
                    start = i + 1;
                    function = false;
                }
            }
            ";" if depth == 0 => {
                out.push(Stmt::Decl(start, i + 1));
                start = i + 1;
            }
            _ => {}
        }
    }
    if start < t.len() {
        return Err(Error(format!(
            "{}: error: {}",
            src.end(),
            crate::diagnostic::UNEXPECTED_END
        )));
    }
    Ok(out)
}

/// A declarator: its name, the tokens of its `[...]`, and the range of its
/// initializer's tokens.
type Declarator = (String, Option<Vec<Tok>>, Option<(usize, usize)>);

/// A global declaration's parts.
struct Decl {
    /// `layout(...)` entries: name and value.
    layout: Vec<(String, Option<String>)>,
    qualifiers: Vec<String>,
    ty: String,
    names: Vec<Declarator>,
    /// A `{` follows the type: a block or struct.
    block: bool,
}

/// The tokens up to the matching closer of the opener at `t[at]`.
fn group(t: &[Tok], at: usize, end: usize) -> Option<usize> {
    let mut depth = 0;
    for (i, tok) in t.iter().enumerate().take(end).skip(at) {
        if tok.is("(") || tok.is("[") || tok.is("{") {
            depth += 1;
        } else if tok.is(")") || tok.is("]") || tok.is("}") {
            depth -= 1;
            if depth == 0 {
                return Some(i);
            }
        }
    }
    None
}

fn parse_decl(t: &[Tok], start: usize, end: usize) -> Option<Decl> {
    let mut i = start;
    let mut layout = Vec::new();
    let mut qualifiers = Vec::new();
    loop {
        let tok = t.get(i)?;
        if tok.is("layout") && t.get(i + 1)?.is("(") {
            let close = group(t, i + 1, end)?;
            for entry in t[i + 2..close].split(|x| x.is(",")) {
                if let Some(name) = entry.first().and_then(Tok::ident) {
                    let value = entry.get(2).map(|v| v.text.clone());
                    layout.push((name.to_owned(), value));
                }
            }
            i = close + 1;
        } else if QUALIFIERS.contains(&tok.text.as_str()) {
            qualifiers.push(tok.text.clone());
            i += 1;
        } else {
            break;
        }
    }
    let ty = t.get(i)?.ident()?.to_owned();
    i += 1;
    let mut ty_array = None;
    if t.get(i)?.is("[") {
        let close = group(t, i, end)?;
        ty_array = Some(t[i + 1..close].to_vec());
        i = close + 1;
    }
    if t.get(i)?.is("{") {
        return Some(Decl {
            layout,
            qualifiers,
            ty,
            names: Vec::new(),
            block: true,
        });
    }
    let mut names = Vec::new();
    while i < end - 1 {
        let name = t.get(i)?.ident()?.to_owned();
        i += 1;
        let mut array = ty_array.clone();
        if t.get(i)?.is("[") {
            let close = group(t, i, end)?;
            array = Some(t[i + 1..close].to_vec());
            i = close + 1;
        }
        let mut init = None;
        if t.get(i)?.is("=") {
            let from = i + 1;
            // Past the initializer, to the next top-level comma.
            while i < end - 1 && !t[i].is(",") {
                if t[i].is("(") || t[i].is("[") || t[i].is("{") {
                    i = group(t, i, end)?;
                }
                i += 1;
            }
            init = Some((from, i));
        }
        names.push((name, array, init));
        if t.get(i)?.is(",") {
            i += 1;
        } else {
            break;
        }
    }
    Some(Decl {
        layout,
        qualifiers,
        ty,
        names,
        block: false,
    })
}

/// The types a uniform in the default block may have; anything else is
/// refused by impellerc's reflection or by fl-engine.
fn plain_type(ty: &str) -> bool {
    matches!(
        ty,
        "float"
            | "vec2"
            | "vec3"
            | "vec4"
            | "mat2"
            | "mat3"
            | "mat4"
            | "mat2x2"
            | "mat3x3"
            | "mat4x4"
            | "int"
            | "ivec2"
            | "ivec3"
            | "ivec4"
            | "uint"
            | "uvec2"
            | "uvec3"
            | "uvec4"
            | "bool"
            | "bvec2"
            | "bvec3"
            | "bvec4"
    )
}

fn opaque_type(ty: &str) -> bool {
    ty.contains("sampler") || ty.contains("image") || ty.starts_with("texture")
}

struct Uniform {
    stmt: usize,
    /// Members it declares, or its samplers.
    members: Vec<(Member, Option<Vec<Tok>>)>,
    samplers: Vec<(String, Option<u32>)>,
}

/// The `(` and matching `)` of the parameter list of the function a
/// statement defines or declares, and the function's name; `None` for a
/// statement that is not one.
fn signature(t: &[Tok], start: usize, end: usize) -> Option<(String, usize, usize)> {
    let open = (start..end).find(|&i| t[i].is("("))?;
    let name = t.get(open.checked_sub(1)?)?.ident()?.to_owned();
    // A type before the name: a declaration, not a call or constructor.
    t.get(open.checked_sub(2)?)?.ident()?;
    let close = group(t, open, end)?;
    Some((name, open, close))
}

/// `start..end` split at its top-level commas.
fn split_args(t: &[Tok], start: usize, end: usize) -> Vec<(usize, usize)> {
    let mut out = Vec::new();
    let mut depth = 0;
    let mut from = start;
    for (i, tok) in t.iter().enumerate().take(end).skip(start) {
        if tok.is("(") || tok.is("[") || tok.is("{") {
            depth += 1;
        } else if tok.is(")") || tok.is("]") || tok.is("}") {
            depth -= 1;
        } else if tok.is(",") && depth == 0 {
            out.push((from, i));
            from = i + 1;
        }
    }
    if from < end {
        out.push((from, end));
    }
    out
}

/// A function with `sampler2D` parameters.
struct SamplerFn {
    /// Its statement.
    start: usize,
    end: usize,
    open: usize,
    close: usize,
    /// Each parameter's tokens, and its name if it is a `sampler2D`.
    params: Vec<((usize, usize), Option<String>)>,
}

/// What the rewrite works from: the tokens, with what naga cannot read of
/// functions dealt with, and where each `sampler2D` is first used in the
/// source as written.
struct Normalized {
    t: Vec<Tok>,
    first_use: std::collections::HashMap<String, usize>,
}

/// Before the rewrite proper:
///
/// - `const` goes from parameters (`const in float x`), which naga does not
///   parse and which changes no code.
/// - A function taking a `sampler2D` is copied for each uniform passed to
///   it, the parameter gone and the uniform used in its place, as calls
///   through it are; naga has no `sampler2D` to pass, and fl-ui's loader
///   wants each image loaded where it is sampled, which inlining gives
///   impellerc's output.
fn normalize(mut t: Vec<Tok>, src: &Resolved) -> Result<Normalized, Error> {
    let stmts = statements(&t, src)?;
    let mut sampler_uniforms: Vec<String> = Vec::new();
    let mut uniform_stmts: Vec<(usize, usize)> = Vec::new();
    for stmt in &stmts {
        if let Stmt::Decl(start, end) = *stmt {
            if let Some(d) = parse_decl(&t, start, end) {
                if d.qualifiers.iter().any(|q| q == "uniform") {
                    uniform_stmts.push((start, end));
                    if d.ty == "sampler2D" || d.ty == "samplerCube" {
                        sampler_uniforms.extend(d.names.into_iter().map(|n| n.0));
                    }
                }
            }
        }
    }
    // First use, by token order in the source: glslang numbers a global's
    // id where it is first referred to, and impellerc lists the samplers
    // in that order.
    let mut first_use = std::collections::HashMap::new();
    for (i, tok) in t.iter().enumerate() {
        if let Some(name) = tok.ident() {
            if sampler_uniforms.iter().any(|s| s == name)
                && !(i > 0 && t[i - 1].is("."))
                && !uniform_stmts.iter().any(|&(s, e)| i >= s && i < e)
            {
                first_use.entry(name.to_owned()).or_insert(i);
            }
        }
    }

    // `const` out of every parameter list.
    let mut drop = vec![false; t.len()];
    for stmt in &stmts {
        let (Stmt::Function(start, end) | Stmt::Decl(start, end)) = *stmt else {
            continue;
        };
        if let Some((_, open, close)) = signature(&t, start, end) {
            if matches!(stmt, Stmt::Function(..)) || t[end - 2].is(")") {
                for (i, d) in drop.iter_mut().enumerate().take(close).skip(open + 1) {
                    if t[i].is("const") {
                        *d = true;
                    }
                }
            }
        }
    }
    let mut i = 0;
    t.retain(|_| {
        i += 1;
        !drop[i - 1]
    });
    normalize_samplers(t, src, first_use, &sampler_uniforms)
}

/// The copies of each function taking a `sampler2D`, one per tuple of
/// uniforms its calls pass, in its place; calls made to the copies.
fn normalize_samplers(
    t: Vec<Tok>,
    src: &Resolved,
    first_use: std::collections::HashMap<String, usize>,
    sampler_uniforms: &[String],
) -> Result<Normalized, Error> {
    let stmts = statements(&t, src)?;
    let mut fns: Vec<(String, SamplerFn)> = Vec::new();
    for stmt in &stmts {
        let Stmt::Function(start, end) = *stmt else {
            continue;
        };
        let Some((name, open, close)) = signature(&t, start, end) else {
            continue;
        };
        let params: Vec<_> = split_args(&t, open + 1, close)
            .into_iter()
            .map(|(a, b)| {
                let sampler = t[a..b]
                    .iter()
                    .any(|x| x.is("sampler2D") || x.is("samplerCube"));
                let name = sampler
                    .then(|| t[a..b].iter().rev().find_map(Tok::ident).map(str::to_owned))
                    .flatten();
                ((a, b), name)
            })
            .collect();
        if params.iter().any(|(_, n)| n.is_some()) {
            fns.push((
                name,
                SamplerFn {
                    start,
                    end,
                    open,
                    close,
                    params,
                },
            ));
        }
    }
    if fns.is_empty() {
        return Ok(Normalized { t, first_use });
    }
    let find = |name: &str| fns.iter().find(|(n, _)| n == name).map(|(_, f)| f);

    // Each call to one of them in `body`: (function, the uniforms passed for
    // its sampler parameters).
    let calls = |body: &[Tok]| -> Result<Vec<(String, Vec<String>)>, Error> {
        let mut out = Vec::new();
        for i in 0..body.len() {
            let Some(f) = body[i].ident().and_then(|n| find(n).map(|f| (n, f))) else {
                continue;
            };
            if (i > 0 && body[i - 1].is(".")) || !body.get(i + 1).is_some_and(|x| x.is("(")) {
                continue;
            }
            let close = group(body, i + 1, body.len()).ok_or_else(|| {
                Error(format!(
                    "{}: error: unbalanced call",
                    src.locate(body[i].line)
                ))
            })?;
            let args = split_args(body, i + 2, close);
            let mut bound = Vec::new();
            for (k, (_, sampler)) in f.1.params.iter().enumerate() {
                if sampler.is_none() {
                    continue;
                }
                let arg = args.get(k).map(|&(a, b)| &body[a..b]);
                match arg {
                    Some([x])
                        if x.ident()
                            .is_some_and(|n| sampler_uniforms.iter().any(|s| s == n)) =>
                    {
                        bound.push(x.text.clone())
                    }
                    _ => {
                        return Err(Error(format!(
                            "{}: error: '{}' takes a sampler2D, which must be passed a \
                             sampler2D uniform by name",
                            src.locate(body[i].line),
                            f.0
                        )))
                    }
                }
            }
            out.push((f.0.to_owned(), bound));
        }
        Ok(out)
    };
    let specialized = |f: &SamplerFn, bound: &[String]| -> Vec<Tok> {
        // The body, each sampler parameter replaced by its uniform.
        let names: Vec<&String> = f.params.iter().filter_map(|(_, n)| n.as_ref()).collect();
        t[f.close + 1..f.end]
            .iter()
            .enumerate()
            .map(|(k, x)| {
                let field = k > 0 && t[f.close + k].is(".");
                match x.ident().and_then(|n| names.iter().position(|p| *p == n)) {
                    Some(p) if !field => Tok {
                        text: bound[p].clone(),
                        ..x.clone()
                    },
                    _ => x.clone(),
                }
            })
            .collect()
    };
    let spec_name = |name: &str, bound: &[String]| format!("{name}_fl_{}", bound.join("_"));

    // Every copy wanted, followed through the copies' own calls.
    let mut wanted: Vec<(String, Vec<String>)> = Vec::new();
    let mut queue: Vec<(String, Vec<String>)> = Vec::new();
    for stmt in &stmts {
        let (Stmt::Function(start, end) | Stmt::Decl(start, end)) = *stmt else {
            continue;
        };
        if fns.iter().any(|(_, f)| f.start == start) {
            continue;
        }
        queue.extend(calls(&t[start..end])?);
    }
    while let Some(call) = queue.pop() {
        if wanted.contains(&call) {
            continue;
        }
        if let Some(f) = find(&call.0) {
            queue.extend(calls(&specialized(f, &call.1))?);
        }
        wanted.push(call);
    }

    // Calls in `body` made to their copies, the sampler arguments gone.
    fn redirect(
        body: &[Tok],
        fns: &[(String, SamplerFn)],
        spec_name: &dyn Fn(&str, &[String]) -> String,
    ) -> Vec<Tok> {
        let mut out = Vec::new();
        let mut i = 0;
        while i < body.len() {
            let f = body[i]
                .ident()
                .and_then(|n| fns.iter().find(|(m, _)| m == n));
            let call = f.is_some()
                && !(i > 0 && body[i - 1].is("."))
                && body.get(i + 1).is_some_and(|x| x.is("("));
            let close = if call {
                group(body, i + 1, body.len())
            } else {
                None
            };
            let (Some((name, f)), Some(close)) = (f, close) else {
                out.push(body[i].clone());
                i += 1;
                continue;
            };
            let args = split_args(body, i + 2, close);
            let bound: Vec<String> = f
                .params
                .iter()
                .zip(&args)
                .filter(|((_, n), _)| n.is_some())
                .map(|(_, &(a, _))| body[a].text.clone())
                .collect();
            out.push(Tok {
                text: spec_name(name, &bound),
                ..body[i].clone()
            });
            out.push(body[i + 1].clone());
            let mut first = true;
            for ((_, n), &(a, b)) in f.params.iter().zip(&args) {
                if n.is_some() {
                    continue;
                }
                if !first {
                    out.push(Tok {
                        kind: Kind::Punct(Punct::Comma),
                        text: ",".to_owned(),
                        line: body[a].line,
                    });
                }
                first = false;
                out.extend(redirect(&body[a..b], fns, spec_name));
            }
            out.push(body[close].clone());
            i = close + 1;
        }
        out
    }

    let mut out: Vec<Tok> = Vec::new();
    let mut at = 0;
    for stmt in &stmts {
        let (start, end) = match *stmt {
            Stmt::Function(s, e) | Stmt::Decl(s, e) => (s, e),
            Stmt::Directive(i) => (i, i + 1),
        };
        out.extend_from_slice(&t[at..start]);
        at = end;
        let original = fns.iter().find(|(_, f)| f.start == start);
        // A prototype of one goes; its copies are defined where it is.
        let prototype = matches!(stmt, Stmt::Decl(..))
            && signature(&t, start, end).is_some_and(|(n, _, _)| find(&n).is_some())
            && t[end - 2].is(")");
        if prototype {
            continue;
        }
        let Some((name, f)) = original else {
            out.extend(redirect(&t[start..end], &fns, &spec_name));
            continue;
        };
        for (_, bound) in wanted.iter().filter(|(n, _)| n == name) {
            // The header, its sampler parameters gone.
            for (k, x) in t[f.start..f.open].iter().enumerate() {
                if f.start + k == f.open - 1 {
                    out.push(Tok {
                        text: spec_name(name, bound),
                        ..x.clone()
                    });
                } else {
                    out.push(x.clone());
                }
            }
            out.push(t[f.open].clone());
            let mut first = true;
            for ((a, b), n) in &f.params {
                if n.is_some() {
                    continue;
                }
                if !first {
                    out.push(Tok {
                        kind: Kind::Punct(Punct::Comma),
                        text: ",".to_owned(),
                        line: t[*a].line,
                    });
                }
                first = false;
                out.extend_from_slice(&t[*a..*b]);
            }
            out.push(t[f.close].clone());
            out.extend(redirect(&specialized(f, bound), &fns, &spec_name));
        }
    }
    out.extend_from_slice(&t[at..]);
    Ok(Normalized { t: out, first_use })
}

/// Expressions glslang takes and naga does not, in a bundle's stage:
///
/// - A `const int` shifted left past its sign: glslang wraps it, naga's
///   constant folding refuses it. Shifted as a `uint`, it wraps the same.
///   Only where precedence makes `K << N` the whole shift, and only a
///   constant no other declaration shadows; anything else is left to naga,
///   which refuses it rather than computing something else.
/// - `texture()` in a vertex stage, which reads the base level there and
///   which naga takes for an implicit-level sample, needing derivatives a
///   vertex stage has none of: `textureLod(.., 0.0)`.
fn bundle_expressions(t: Vec<Tok>, vertex: bool) -> Vec<Tok> {
    let consts = shiftable_consts(&t);
    expressions(&t, vertex, &consts)
}

/// Each `gl_SampleMask[0]` made the output it is written to; whether there
/// was one. The array has one element for a device's up to 32 samples, so
/// anything else done with it is refused.
fn sample_mask(t: &mut Vec<Tok>, src: &Resolved) -> Result<bool, Error> {
    let mut found = false;
    let mut i = 0;
    while i < t.len() {
        if t[i].ident() != Some("gl_SampleMask") {
            i += 1;
            continue;
        }
        let first = ["[", "0", "]"]
            .iter()
            .enumerate()
            .all(|(k, want)| t.get(i + 1 + k).is_some_and(|x| x.text == *want));
        if !first {
            return Err(Error(format!(
                "{}: error: 'gl_SampleMask' is read and written only as gl_SampleMask[0]",
                src.locate(t[i].line)
            )));
        }
        t[i].text = SAMPLE_MASK.to_owned();
        t.drain(i + 1..i + 4);
        found = true;
        i += 1;
    }
    Ok(found)
}

/// GLSL's scalar and vector types, which a shadowing declaration names.
fn builtin_type(s: &str) -> bool {
    matches!(s, "int" | "uint" | "float" | "double" | "bool")
        || ["vec", "ivec", "uvec", "bvec", "dvec"].iter().any(|p| {
            s.strip_prefix(p)
                .is_some_and(|n| matches!(n, "2" | "3" | "4"))
        })
}

/// The `const int`s declared once and nowhere else, which a shift may be
/// rewritten for.
fn shiftable_consts(t: &[Tok]) -> Vec<String> {
    let declared = |i: usize| {
        builtin_type(&t[i].text)
            && t.get(i + 1).is_some_and(|x| x.kind == Kind::Ident)
            && t.get(i + 2)
                .is_some_and(|x| ["=", ";", ",", ")", "["].contains(&x.text.as_str()))
    };
    let mut names: Vec<(String, usize)> = Vec::new();
    for i in 0..t.len() {
        if declared(i) {
            let name = t[i + 1].text.clone();
            match names.iter_mut().find(|(n, _)| *n == name) {
                Some((_, count)) => *count += 1,
                None => names.push((name, 1)),
            }
        }
    }
    t.windows(3)
        .filter(|w| w[0].is("const") && w[1].is("int"))
        .filter_map(|w| w[2].ident().map(str::to_owned))
        .filter(|name| names.iter().any(|(n, count)| n == name && *count == 1))
        .collect()
}

/// Tokens that bind no tighter than `<<` on its left: what may come before
/// a shift's left operand for `K << N` to be the whole shift.
const BEFORE_SHIFT: [&str; 30] = [
    "(", ",", "=", "+=", "-=", "*=", "/=", "%=", "<<=", ">>=", "&=", "^=", "|=", "return", "?",
    ":", "[", "{", ";", "&", "^", "|", "&&", "||", "<", ">", "<=", ">=", "==", "!=",
];
/// And on its right, after `N`: `<<` and `>>` too, being left associative.
const AFTER_SHIFT: [&str; 20] = [
    ")", ",", ";", "]", "}", "?", ":", "&", "^", "|", "&&", "||", "<", ">", "<=", ">=", "==", "!=",
    "<<", ">>",
];

fn expressions(t: &[Tok], vertex: bool, consts: &[String]) -> Vec<Tok> {
    let tok = |kind: Kind, text: &str, line: usize| Tok {
        kind,
        text: text.to_owned(),
        line,
    };
    let open = |line| tok(Kind::Punct(Punct::LeftParen), "(", line);
    let close = |line| tok(Kind::Punct(Punct::RightParen), ")", line);
    let mut out: Vec<Tok> = Vec::with_capacity(t.len());
    let mut i = 0;
    while i < t.len() {
        let line = t[i].line;
        let before = i.checked_sub(1).map(|k| t[k].text.as_str());
        let after = t.get(i + 3).map(|x| x.text.as_str());
        let shifted = t[i].ident().is_some_and(|n| consts.iter().any(|c| c == n))
            && t.get(i + 1).is_some_and(|x| x.is("<<"))
            && t.get(i + 2).is_some_and(|x| x.kind == Kind::Number)
            && before.is_none_or(|b| BEFORE_SHIFT.contains(&b))
            && after.is_none_or(|a| AFTER_SHIFT.contains(&a));
        if shifted {
            out.push(tok(Kind::Ident, "int", line));
            out.push(open(line));
            out.push(tok(Kind::Ident, "uint", line));
            out.push(open(line));
            out.push(t[i].clone());
            out.push(close(line));
            out.push(t[i + 1].clone());
            out.push(t[i + 2].clone());
            out.push(close(line));
            i += 3;
            continue;
        }
        let sample = vertex
            && t[i].is("texture")
            && !(i > 0 && t[i - 1].is("."))
            && t.get(i + 1).is_some_and(|x| x.is("("));
        if sample {
            if let Some(end) = group(t, i + 1, t.len()) {
                let args = split_args(t, i + 2, end);
                // A vertex stage's texture() takes no bias: the sampler and
                // the coordinate, then the level.
                if args.len() == 2 {
                    out.push(tok(Kind::Ident, "textureLod", line));
                    out.push(t[i + 1].clone());
                    let (a, b) = (args[0].0, args[1].1);
                    out.extend(expressions(&t[a..b], vertex, consts));
                    out.push(tok(Kind::Punct(Punct::Comma), ",", line));
                    out.push(tok(Kind::Number, "0.0", line));
                    out.push(t[end].clone());
                    i = end + 1;
                    continue;
                }
            }
        }
        out.push(t[i].clone());
        i += 1;
    }
    out
}

/// What the source is compiled for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Mode {
    /// A `FragmentProgram`: loose uniforms gathered into impellerc's block.
    Program,
    /// A Flutter GPU bundle's stage: declared blocks kept, bindings from 0
    /// for a vertex stage and from 64 for a fragment stage.
    Bundle { vertex: bool },
}

/// `src` rewritten for `mode`, with the macros `defines` gives.
pub(crate) fn rewrite_as(
    src: &Resolved,
    mode: Mode,
    defines: &Defines,
) -> Result<Rewritten, Error> {
    let bundle = matches!(mode, Mode::Bundle { .. });
    // Bundle: each block's statement start, and the order of blocks and
    // samplers as declared, for bindings.
    let mut blocks: Vec<usize> = Vec::new();
    let mut declared: Vec<Option<String>> = Vec::new();
    let mut cubes: Vec<String> = Vec::new();
    let mut t = preprocess(src, bundle, defines)?;
    // Precision qualifiers mean nothing to 4.60 core, and naga refuses them
    // on parameters; a precision statement goes with them.
    t.retain(|x| !PRECISION.contains(&x.text.as_str()) || x.kind != Kind::Ident);
    let Normalized { mut t, first_use } = normalize(t, src)?;
    if bundle {
        // naga's vertex and instance indices are `uint`; GLSL's, and
        // glslang's, are `int`.
        for tok in t.iter_mut() {
            if tok.kind == Kind::Ident
                && (tok.text == "gl_VertexIndex" || tok.text == "gl_InstanceIndex")
            {
                tok.text = format!("int({})", tok.text);
            }
        }
        t = bundle_expressions(t, matches!(mode, Mode::Bundle { vertex: true }));
    }
    let masked = mode == Mode::Bundle { vertex: false } && sample_mask(&mut t, src)?;
    let stmts = statements(&t, src)?;

    let at = |i: usize| src.locate(t[i].line);
    let mut uniforms: Vec<Uniform> = Vec::new();
    let mut dropped: Vec<(usize, usize)> = Vec::new();
    let mut locations: Vec<(usize, String)> = Vec::new(); // (stmt start, layout text)
    let mut used_locations = (Vec::new(), Vec::new()); // (in, out)
    let mut pending_locations: Vec<(usize, bool)> = Vec::new(); // (stmt start, is in)
                                                                // Plain globals with initializers: (start, end, type, declarators).
    let mut globals: Vec<(usize, usize, Decl)> = Vec::new();

    for (index, stmt) in stmts.iter().enumerate() {
        let Stmt::Decl(start, end) = *stmt else {
            continue;
        };
        if t[start].is("precision") {
            dropped.push((start, end));
            continue;
        }
        let Some(decl) = parse_decl(&t, start, end) else {
            continue;
        };
        let has = |q: &str| decl.qualifiers.iter().any(|x| x == q);
        if has("uniform") && bundle && decl.block {
            // Its binding is the rewrite's, as glslang's automatic mapping
            // gives impellerc's: a block that says its own is refused.
            if let Some((key, _)) = decl.layout.iter().find(|(k, _)| k != "std140") {
                return Err(Error(format!(
                    "{}: error: the uniform block '{}' declares layout({key}); a Flutter GPU \
                     shader's blocks are given their set and binding",
                    at(start),
                    decl.ty
                )));
            }
            blocks.push(start);
            declared.push(None);
            continue;
        }
        if has("uniform") {
            if decl.block {
                return Err(Error(format!(
                    "{}: error: a uniform block is not supported; declare uniforms one by one",
                    at(start)
                )));
            }
            let mut u = Uniform {
                stmt: index,
                members: Vec::new(),
                samplers: Vec::new(),
            };
            for (name, array, init) in decl.names {
                if init.is_some() {
                    return Err(Error(format!(
                        "{}: error: uniform '{name}' has an initializer",
                        at(start)
                    )));
                }
                if decl.ty == "sampler2D" || (bundle && decl.ty == "samplerCube") {
                    if decl.ty == "samplerCube" {
                        cubes.push(name.clone());
                    }
                    declared.push(Some(name.clone()));
                    if array.is_some() {
                        return Err(Error(format!(
                            "{}: error: '{name}' is an array of sampler2D; Flutter binds one \
                             image per sampler2D uniform, so declare each on its own",
                            at(start)
                        )));
                    }
                    let location = decl
                        .layout
                        .iter()
                        .find(|(k, _)| k == "location")
                        .and_then(|(_, v)| v.as_deref()?.parse().ok());
                    u.samplers.push((name, location));
                } else if opaque_type(&decl.ty) {
                    return Err(Error(format!(
                        "{}: error: uniform '{name}' is a {}; fl-engine samples sampler2D only",
                        at(start),
                        decl.ty
                    )));
                } else if bundle {
                    return Err(Error(format!(
                        "{}: error: uniform '{name}' is outside a block; a Flutter GPU shader's \
                         uniforms are in blocks",
                        at(start)
                    )));
                } else if !plain_type(&decl.ty) {
                    return Err(Error(format!(
                        "{}: error: uniform '{name}' is a {}, which a runtime effect cannot take",
                        at(start),
                        decl.ty
                    )));
                } else {
                    let member = Member {
                        ty: decl.ty.clone(),
                        name,
                        array: array.is_some(),
                    };
                    u.members.push((member, array));
                }
            }
            dropped.push((start, end));
            uniforms.push(u);
        } else if decl.qualifiers.is_empty()
            && !decl.block
            && decl.names.iter().any(|n| n.2.is_some())
        {
            globals.push((start, end, decl));
        } else if (has("in") || has("out")) && !decl.block {
            let is_in = has("in");
            let given = decl
                .layout
                .iter()
                .find(|(k, _)| k == "location")
                .and_then(|(_, v)| v.as_deref()?.parse::<u32>().ok());
            match given {
                Some(l) => {
                    if is_in {
                        used_locations.0.push(l)
                    } else {
                        used_locations.1.push(l)
                    }
                }
                None => {
                    if decl.names.len() != 1 {
                        return Err(Error(format!(
                            "{}: error: declare one {} per statement",
                            at(start),
                            if is_in { "input" } else { "output" }
                        )));
                    }
                    pending_locations.push((start, is_in));
                }
            }
        }
    }
    for (start, is_in) in pending_locations {
        let used = if is_in {
            &mut used_locations.0
        } else {
            &mut used_locations.1
        };
        let mut l = 0;
        while used.contains(&l) {
            l += 1;
        }
        used.push(l);
        locations.push((start, format!("layout(location = {l})")));
    }

    // Declaration order, for bindings: None is the block's first member.
    let mut order: Vec<Option<String>> = Vec::new();
    let mut members: Vec<(Member, Option<Vec<Tok>>)> = Vec::new();
    let mut sampler_decls: Vec<(String, Option<u32>)> = Vec::new();
    for u in &uniforms {
        for (m, a) in &u.members {
            if members.is_empty() {
                order.push(None);
            }
            members.push((m.clone(), a.clone()));
        }
        for s in &u.samplers {
            order.push(Some(s.0.clone()));
            sampler_decls.push(s.clone());
        }
    }
    let base = match mode {
        Mode::Bundle { vertex: true } => 0,
        _ => BINDING_BASE,
    };
    let binding_of = |name: Option<&String>| {
        if bundle {
            return base
                + declared
                    .iter()
                    .position(|o| o.as_ref() == name)
                    .unwrap_or(0) as u32;
        }
        BINDING_BASE + order.iter().position(|o| o.as_ref() == name).unwrap_or(0) as u32
    };
    let block_binding = binding_of(None);
    // A bundle's blocks, each at its place in the order.
    let mut nth_block = 0;
    for (k, d) in declared.iter().enumerate() {
        if d.is_none() {
            locations.push((
                blocks[nth_block],
                format!("layout(std140, set = 0, binding = {})", base + k as u32),
            ));
            nth_block += 1;
        }
    }

    // A global whose initializer reads a uniform: glslang runs such an
    // initializer at the start of main(), and naga takes only constant
    // ones, so it is declared bare and assigned there.
    let uniform_names: Vec<&str> = members
        .iter()
        .map(|(m, _)| m.name.as_str())
        .chain(sampler_decls.iter().map(|s| s.0.as_str()))
        .collect();
    let mut replaced: Vec<(usize, String)> = Vec::new();
    let mut assigned: Vec<(String, usize, usize)> = Vec::new();
    for (start, end, decl) in &globals {
        let reads_uniform = decl.names.iter().any(|(_, _, init)| {
            init.is_some_and(|(a, b)| {
                t[a..b].iter().enumerate().any(|(k, x)| {
                    x.ident().is_some_and(|n| uniform_names.contains(&n))
                        && !(k > 0 && t[a + k - 1].is("."))
                })
            })
        });
        if !reads_uniform {
            continue;
        }
        dropped.push((*start, *end));
        let mut bare = String::new();
        for (name, array, init) in &decl.names {
            let size = array.as_ref().map(|a| {
                a.iter()
                    .map(|x| x.text.as_str())
                    .collect::<Vec<_>>()
                    .join(" ")
            });
            match size {
                Some(n) => bare.push_str(&format!("{} {name}[{n}]; ", decl.ty)),
                None => bare.push_str(&format!("{} {name}; ", decl.ty)),
            }
            if let Some((a, b)) = init {
                assigned.push((name.clone(), *a, *b));
            }
        }
        replaced.push((*start, bare));
    }
    let main_body = stmts.iter().find_map(|s| match *s {
        Stmt::Function(start, end) => signature(&t, start, end)
            .filter(|(n, _, _)| n == "main")
            .and_then(|(_, _, close)| (close..end).find(|&i| t[i].is("{"))),
        _ => None,
    });
    if !assigned.is_empty() && main_body.is_none() {
        return Err(Error(format!(
            "{}: error: a global reads a uniform, and there is no main() to set it in",
            src.locate(1)
        )));
    }

    // Uses: everything outside the uniform statements.
    let in_dropped = |i: usize| dropped.iter().any(|&(s, e)| i >= s && i < e);
    let sampler_names: Vec<(&str, &str)> = sampler_decls
        .iter()
        .map(|s| {
            let ctor = if cubes.contains(&s.0) {
                "samplerCube"
            } else {
                "sampler2D"
            };
            (s.0.as_str(), ctor)
        })
        .collect();

    // Unsized arrays: one more than the highest constant index used.
    for (m, array) in members.iter_mut() {
        if array.as_ref().is_some_and(|a| a.is_empty()) {
            let mut max = 0usize;
            for i in 0..t.len() {
                if in_dropped(i) || t[i].ident() != Some(m.name.as_str()) {
                    continue;
                }
                if i > 0 && t[i - 1].is(".") {
                    continue;
                }
                if t.get(i + 1).is_some_and(|x| x.is("["))
                    && t.get(i + 3).is_some_and(|x| x.is("]"))
                {
                    if let Some(n) = t.get(i + 2).and_then(|x| x.text.parse::<usize>().ok()) {
                        max = max.max(n + 1);
                        continue;
                    }
                }
                return Err(Error(format!(
                    "{}: error: '{}' is declared without a size and indexed by a value not constant",
                    at(i),
                    m.name
                )));
            }
            let size = max.max(1).to_string();
            *array = Some(vec![Tok {
                kind: Kind::Number,
                text: size,
                line: 0,
            }]);
        }
    }

    let mat2s: Vec<&str> = members
        .iter()
        .filter(|(m, _)| m.ty == "mat2" || m.ty == "mat2x2")
        .map(|(m, _)| m.name.as_str())
        .collect();

    // First use of each sampler in the source, for the IPLR's order.
    let first_use = |name: &str| first_use.get(name).copied().unwrap_or(usize::MAX);
    // A sampler2D written anywhere but in a uniform's declaration is a
    // parameter or local of that type, which naga has none of.
    for i in 0..t.len() {
        if !in_dropped(i)
            && (t[i].is("sampler2D") || (bundle && t[i].is("samplerCube")))
            && !t.get(i + 1).is_some_and(|x| x.is("("))
        {
            return Err(Error(format!(
                "{}: error: a {} can only be a uniform, not a parameter or variable",
                at(i),
                t[i].text
            )));
        }
    }

    let mut decl = String::new();
    if !members.is_empty() {
        decl.push_str(&format!(
            "layout(std140, set = 0, binding = {block_binding}) uniform {BLOCK} {{ "
        ));
        for (m, array) in &members {
            let size = array.as_ref().map(|a| {
                a.iter()
                    .map(|x| x.text.as_str())
                    .collect::<Vec<_>>()
                    .join(" ")
            });
            let is_mat2 = m.ty == "mat2" || m.ty == "mat2x2";
            match (is_mat2, size) {
                (true, None) => decl.push_str(&format!("vec4 {}_flCols[2]; ", m.name)),
                (true, Some(n)) => decl.push_str(&format!("vec4 {}_flCols[2 * ({n})]; ", m.name)),
                (false, None) => decl.push_str(&format!("{} {}; ", m.ty, m.name)),
                (false, Some(n)) => decl.push_str(&format!("{} {}[{n}]; ", m.ty, m.name)),
            }
        }
        decl.push_str("}; ");
    }
    if masked {
        decl.push_str(&format!(
            "layout(location = {SAMPLE_MASK_LOCATION}) out int {SAMPLE_MASK}; "
        ));
    }
    let mut samplers = Vec::new();
    for (name, location) in &sampler_decls {
        let binding = binding_of(Some(name));
        let image = if cubes.contains(name) {
            "textureCube"
        } else {
            "texture2D"
        };
        decl.push_str(&format!(
            "layout(set = 0, binding = {binding}) uniform {image} {name}_flTex; \
             layout(set = 0, binding = {}) uniform sampler {name}_flSmp; ",
            binding + SAMPLER_OFFSET
        ));
        samplers.push(Sampler {
            name: name.clone(),
            binding,
            location: *location,
        });
    }
    // By location where given, then by first use; stable, as impellerc's
    // sort leaves the rest in the order glslang numbered them.
    samplers.sort_by_key(|s| (s.location.is_none(), s.location, first_use(&s.name)));

    // Where the declarations go: after the last uniform, unless a function
    // between the first and the last could use one; then before the first.
    // A bundle's go first, after any directives before the first
    // declaration: its helpers, in included files, are written before the
    // shader declares the samplers they are copied for.
    let insert_at = match (uniforms.first(), uniforms.last()) {
        (first, _) if bundle && (first.is_some() || masked) => {
            t.iter().position(|x| x.kind != Kind::Directive)
        }
        (Some(first), Some(last)) => {
            let function_between = stmts[first.stmt..=last.stmt]
                .iter()
                .any(|s| matches!(s, Stmt::Function(..)));
            let (s, e) = match (stmts[first.stmt], stmts[last.stmt]) {
                (Stmt::Decl(s, _), Stmt::Decl(_, e)) => (s, e),
                _ => unreachable!("uniforms are declarations"),
            };
            Some(if function_between { s } else { e })
        }
        _ => None,
    };

    // Write it out.
    let mut w = Writer::new();
    w.text("#version 460 core");
    let mut i = 0;
    while i <= t.len() {
        if Some(i) == insert_at {
            let line = t.get(i).or(t.last()).map_or(1, |x| x.line);
            w.at(line);
            w.text(&decl);
        }
        let Some(tok) = t.get(i) else { break };
        if let Some((_, layout)) = locations.iter().find(|(s, _)| *s == i) {
            w.at(tok.line);
            w.text(layout);
        }
        if let Some((_, bare)) = replaced.iter().find(|(s, _)| *s == i) {
            w.at(tok.line);
            w.text(bare);
        }
        if in_dropped(i) {
            i += 1;
            continue;
        }
        i = write_use(&t, i, &mut w, &sampler_names, &mat2s, &members, src)?;
        if Some(i - 1) == main_body {
            if masked {
                // Every sample, until the shader says: GLSL leaves a mask
                // not written undefined, and naga's starts as none.
                w.text(&format!("{SAMPLE_MASK} = -1;"));
            }
            for (name, a, b) in &assigned {
                w.text(name);
                w.text("=");
                let mut k = *a;
                while k < *b {
                    k = write_use(&t, k, &mut w, &sampler_names, &mat2s, &members, src)?;
                }
                w.text(";");
            }
        }
    }
    Ok(Rewritten {
        source: w.out,
        members: members.into_iter().map(|(m, _)| m).collect(),
        block_binding,
        samplers,
    })
}

/// Writes the token at `i`, or the use of a uniform starting there, and
/// returns the index after what it wrote.
fn write_use(
    t: &[Tok],
    i: usize,
    w: &mut Writer,
    samplers: &[(&str, &str)],
    mat2s: &[&str],
    members: &[(Member, Option<Vec<Tok>>)],
    src: &Resolved,
) -> Result<usize, Error> {
    let tok = &t[i];
    w.at(tok.line);
    if tok.kind == Kind::Directive {
        w.directive(&tok.text);
        return Ok(i + 1);
    }
    let field = i > 0 && t[i - 1].is(".");
    if let (Some(name), false) = (tok.ident(), field) {
        // A uniform array's `.length()`: its declared size, a constant,
        // which naga does not take the length of a block member to be.
        let length = [".", "length", "(", ")"]
            .iter()
            .enumerate()
            .all(|(k, s)| t.get(i + 1 + k).is_some_and(|x| x.is(s)));
        if length {
            let size = members
                .iter()
                .find(|(m, _)| m.name == name)
                .and_then(|(_, a)| a.as_ref());
            if let Some(size) = size {
                let n = size
                    .iter()
                    .map(|x| x.text.as_str())
                    .collect::<Vec<_>>()
                    .join(" ");
                w.text(&format!("({n})"));
                return Ok(i + 5);
            }
        }
        if let Some((_, ctor)) = samplers.iter().find(|(n, _)| *n == name) {
            w.text(&format!("{ctor}({name}_flTex, {name}_flSmp)"));
            return Ok(i + 1);
        }
        if mat2s.contains(&name) {
            let array = members.iter().any(|(m, a)| m.name == name && a.is_some());
            if !array {
                w.text(&format!("mat2({name}_flCols[0].xy, {name}_flCols[1].xy)"));
                return Ok(i + 1);
            }
            let close = t
                .get(i + 1)
                .filter(|x| x.is("["))
                .and_then(|_| group(t, i + 1, t.len()))
                .ok_or_else(|| {
                    Error(format!(
                        "{}: error: the mat2 array '{name}' can only be used one element at a time",
                        src.locate(tok.line)
                    ))
                })?;
            // The index, itself rewritten.
            let mut inner = Writer::new();
            let mut k = i + 2;
            while k < close {
                k = write_use(t, k, &mut inner, samplers, mat2s, members, src)?;
            }
            let index = inner.out.split_whitespace().collect::<Vec<_>>().join(" ");
            w.text(&format!(
                "mat2({name}_flCols[2 * ({index})].xy, {name}_flCols[2 * ({index}) + 1].xy)"
            ));
            return Ok(close + 1);
        }
    }
    w.text(&tok.text);
    Ok(i + 1)
}

/// GLSL text, each token on its source line.
struct Writer {
    out: String,
    /// The line being written, counting the source's from one after the
    /// lines written before it.
    line: usize,
}

impl Writer {
    fn new() -> Self {
        Writer {
            out: String::new(),
            line: 1,
        }
    }

    /// Moves to source line `line`, if it is further on.
    fn at(&mut self, line: usize) {
        while self.line < line + LINE_OFFSET {
            self.out.push('\n');
            self.line += 1;
        }
    }

    fn text(&mut self, s: &str) {
        if !self.out.is_empty() && !self.out.ends_with('\n') {
            self.out.push(' ');
        }
        self.out.push_str(s);
    }

    fn directive(&mut self, s: &str) {
        if !self.out.is_empty() && !self.out.ends_with('\n') {
            self.out.push('\n');
            self.line += 1;
        }
        self.out.push_str(s);
        self.out.push('\n');
        self.line += 1;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A half-float literal's suffix is blanked, nothing else, every
    /// offset kept.
    #[test]
    fn a_half_float_suffix_is_blanked_in_place() {
        let text = "float16_t a = 0.5hf, b = 1.0H, c = 2e-3hf; int h = 0x1h; v.h; x1h;";
        let out = without_half_suffixes(text);
        assert_eq!(out.len(), text.len());
        assert_eq!(
            out,
            "float16_t a = 0.5  , b = 1.0 , c = 2e-3  ; int h = 0x1h; v.h; x1h;"
        );
    }
}
