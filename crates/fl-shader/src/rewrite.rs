//! Flutter's shader dialect rewritten into GLSL naga's front end reads,
//! doing what glslang and impellerc do that naga does not.
//!
//! The source is preprocessed first, with impellerc's macros, so the
//! rewrite sees tokens: macros expanded, inactive branches gone. Then:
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
//!
//! Every token is written back on the line it came from, one line down for
//! the `#version` written first, so naga's errors name the right line.

use pp_rs::pp::Preprocessor;
use pp_rs::token::{Punct, TokenValue};

use crate::include::Resolved;
use crate::Error;

/// The default block's name, which impellerc's IPLR gives it.
pub(crate) const BLOCK: &str = "_RESERVED_IDENTIFIER_FIXUP_gl_DefaultUniformBlock";

/// impellerc's binding base for every resource kind.
pub(crate) const BINDING_BASE: u32 = 64;

/// A split sampler's sampler binds this far above its texture, out of the
/// way of every real binding; [`crate::spirv`] removes it.
pub(crate) const SAMPLER_OFFSET: u32 = 1000;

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
/// defines a macro given without a value.
const DEFINES: [&str; 2] = ["IMPELLER_GRAPHICS_BACKEND", "IMPELLER_DEVICE"];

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

fn preprocess(src: &Resolved) -> Result<Vec<Tok>, Error> {
    let mut starts = vec![0usize];
    starts.extend(src.text.match_indices('\n').map(|(i, _)| i + 1));
    let mut pp = Preprocessor::new(&src.text);
    for name in DEFINES {
        pp.add_define(name, "")
            .map_err(|(e, _)| Error(format!("defining {name}: {e:?}")))?;
    }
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
    let mut depth = 0i32;
    let mut start = 0;
    let mut function = false;
    for (i, tok) in t.iter().enumerate() {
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
                depth += 1;
            }
            "}" | ")" | "]" => {
                depth -= 1;
                if depth < 0 {
                    return Err(Error(format!(
                        "{}: error: unbalanced '{}'",
                        src.locate(tok.line),
                        tok.text
                    )));
                }
                if depth == 0 && tok.is("}") && function {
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
            "{}: error: the source ends inside a declaration",
            src.locate(t[start].line)
        )));
    }
    Ok(out)
}

/// A global declaration's parts.
struct Decl {
    /// `layout(...)` entries: name and value.
    layout: Vec<(String, Option<String>)>,
    qualifiers: Vec<String>,
    ty: String,
    /// Each declarator: name, `[...]`, has an initializer.
    names: Vec<(String, Option<Vec<Tok>>, bool)>,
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
        let mut init = false;
        if t.get(i)?.is("=") {
            init = true;
            // Past the initializer, to the next top-level comma.
            while i < end - 1 && !t[i].is(",") {
                if t[i].is("(") || t[i].is("[") || t[i].is("{") {
                    i = group(t, i, end)?;
                }
                i += 1;
            }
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

pub(crate) fn rewrite(src: &Resolved) -> Result<Rewritten, Error> {
    let mut t = preprocess(src)?;
    // Precision qualifiers mean nothing to 4.60 core, and naga refuses them
    // on parameters; a precision statement goes with them.
    t.retain(|x| !PRECISION.contains(&x.text.as_str()) || x.kind != Kind::Ident);
    let stmts = statements(&t, src)?;

    let at = |i: usize| src.locate(t[i].line);
    let mut uniforms: Vec<Uniform> = Vec::new();
    let mut dropped: Vec<(usize, usize)> = Vec::new();
    let mut locations: Vec<(usize, String)> = Vec::new(); // (stmt start, layout text)
    let mut used_locations = (Vec::new(), Vec::new()); // (in, out)
    let mut pending_locations: Vec<(usize, bool)> = Vec::new(); // (stmt start, is in)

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
                if init {
                    return Err(Error(format!(
                        "{}: error: uniform '{name}' has an initializer",
                        at(start)
                    )));
                }
                if decl.ty == "sampler2D" {
                    if array.is_some() {
                        return Err(Error(format!(
                            "{}: error: sampler2D arrays are not supported ('{name}')",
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
    let binding_of = |name: Option<&String>| {
        BINDING_BASE + order.iter().position(|o| o.as_ref() == name).unwrap_or(0) as u32
    };
    let block_binding = binding_of(None);

    // Uses: everything outside the uniform statements.
    let in_dropped = |i: usize| dropped.iter().any(|&(s, e)| i >= s && i < e);
    let sampler_names: Vec<&str> = sampler_decls.iter().map(|s| s.0.as_str()).collect();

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

    // First use of each sampler, for the IPLR's order.
    let first_use = |name: &str| {
        (0..t.len())
            .find(|&i| !in_dropped(i) && t[i].ident() == Some(name) && !(i > 0 && t[i - 1].is(".")))
            .unwrap_or(usize::MAX)
    };
    // A sampler2D written anywhere but in a uniform's declaration is a
    // parameter or local of that type, which naga has none of.
    for i in 0..t.len() {
        if !in_dropped(i) && t[i].is("sampler2D") && !t.get(i + 1).is_some_and(|x| x.is("(")) {
            return Err(Error(format!(
                "{}: error: a sampler2D can only be a uniform, not a parameter or variable",
                at(i)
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
    let mut samplers = Vec::new();
    for (name, location) in &sampler_decls {
        let binding = binding_of(Some(name));
        decl.push_str(&format!(
            "layout(set = 0, binding = {binding}) uniform texture2D {name}_flTex; \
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
    let insert_at = match (uniforms.first(), uniforms.last()) {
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
        if in_dropped(i) {
            i += 1;
            continue;
        }
        i = write_use(&t, i, &mut w, &sampler_names, &mat2s, &members, src)?;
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
    samplers: &[&str],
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
        if samplers.contains(&name) {
            w.text(&format!("sampler2D({name}_flTex, {name}_flSmp)"));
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
