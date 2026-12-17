// Derived in part from Flutter's impeller/compiler/compiler.cc (the uniform
// buffer limit, CheckHasMultipleReturnsInMain and its warning, word for word),
// types.cc and utilities.cc (EntryPointFunctionNameFromSourceName,
// ConvertToEntrypointName), Copyright 2013 The Flutter Authors. Used under the
// BSD-3-Clause license in LICENSES/LICENSE-flutter.

//! fl-shader: Flutter's shaders compiled as impellerc compiles them, in
//! Rust, for what fl-engine loads: a fragment shader to the IPLR runtime
//! stage a `FragmentProgram` reads ([`compile`]), and a Flutter GPU shader
//! bundle ([`compile_bundle`], [`bundle`]).
//!
//! fl-engine replaces the Flutter engine, and `flutter build` runs the
//! engine's `impellerc` for every `.frag` an app lists. This writes what
//! fl-engine reads of impellerc's output: the Vulkan stage, with the same
//! uniform table and padding, impellerc's interface (one default uniform
//! block at set 0, combined image-samplers bound in declaration order from
//! 64) and SPIR-V that draws the same. The SkSL and GLES stages, which
//! fl-engine does not read, are left out.
//!
//! naga does the compiling. Flutter's shader dialect is rewritten first
//! into GLSL naga's front end reads (`rewrite`), and naga's SPIR-V is
//! given impellerc's interface after (`spirv`); the uniform table is
//! impellerc's reflection, ported (`reflect`).
//!
//! Parts are derived from Flutter's impellerc, which is Copyright 2013 The
//! Flutter Authors under the BSD-3-Clause license; each such file says so,
//! and the license is `LICENSES/LICENSE-flutter` at the repository's root.
//! So are the shaders of the FragmentProgram corpus (`tests/corpus`) and
//! `shader_lib/`. The bundle corpus (`tests/bundles`) is flutter_scene's
//! shaders, under the MIT license in `LICENSES/LICENSE-flutter_scene`.

pub mod bundle;
mod define;
mod diagnostic;
mod fb;
mod include;
pub mod iplr;
mod reflect;
mod rewrite;
mod spirv;

use std::path::{Path, PathBuf};

pub use define::Defines;

/// Why a shader did not compile, as a message for the person who wrote it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Error(pub String);

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for Error {}

/// A compiled shader.
#[derive(Debug, Clone)]
pub struct Compiled {
    /// The IPLR file, holding the Vulkan stage.
    pub iplr: Vec<u8>,
    /// The Vulkan stage's SPIR-V.
    pub spirv: Vec<u8>,
    /// Each file included, as a depfile names it: `<directory>/<name>`.
    pub included: Vec<String>,
    /// What impellerc would warn of, one message each.
    pub warnings: Vec<String>,
}

/// impellerc's limit on a runtime stage's uniform block, in bytes.
const MAX_UNIFORM_BUFFER_SIZE: u32 = 6208;

/// The entry point's name in a stage's SPIR-V, whatever its file is called.
const SPIRV_ENTRY_POINT: &str = "main";

/// The entry point impellerc names for a fragment shader at `input`:
/// `<stem>_fragment_main`, the stem kept to letters, digits and `_`, with
/// `i_` before it if it does not start with a letter.
pub fn entry_point_name(input: &Path) -> String {
    entry_point_name_for(input, "fragment")
}

/// The entry point impellerc names for a `stage` (`vertex`, `fragment`)
/// shader at `input`, as [`entry_point_name`] names a fragment shader's.
pub(crate) fn entry_point_name_for(input: &Path, stage: &str) -> String {
    let stem = input
        .file_stem()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_default();
    let mut name = String::new();
    if !stem.starts_with(|c: char| c.is_ascii_alphabetic()) {
        name.push_str("i_");
    }
    name.extend(
        stem.chars()
            .filter(|c| c.is_ascii_alphanumeric() || *c == '_'),
    );
    name.push('_');
    name.push_str(stage);
    name.push_str("_main");
    name
}

/// Compiles the fragment shader at `input`, resolving `#include` against
/// the working directory and then `includes`, as impellerc does.
pub fn compile(input: &Path, includes: &[PathBuf]) -> Result<Compiled, Error> {
    compile_with(input, includes, &Defines::default())
}

/// [`compile`], with the macros `defines` gives (`--define`).
pub fn compile_with(
    input: &Path,
    includes: &[PathBuf],
    defines: &Defines,
) -> Result<Compiled, Error> {
    let (src, rw, mut module) = front(input, includes, rewrite::Mode::Program, defines)?;

    let size = reflect::block_size(&module);
    if size > MAX_UNIFORM_BUFFER_SIZE {
        return Err(Error(diagnostic::failed(
            input,
            &format!("Uniform buffer size exceeds max ({MAX_UNIFORM_BUFFER_SIZE}): {size}"),
        )));
    }

    let entry = entry_point_name(input);
    one_entry_point(input, &mut module, naga::ShaderStage::Fragment)?;
    let info = validate(input, &src, &rw, &module)?;
    let spirv = write_spirv(input, &module, &info, naga::ShaderStage::Fragment, &rw)?;

    // impellerc's reflector logs why, then says it has no stage to write.
    let uniforms = reflect::uniforms(&module, &rw)
        .map_err(|e| Error(format!("{}\nRuntime stage information was nil.", e.0)))?;

    let mut warnings = Vec::new();
    let original = std::fs::read_to_string(input).unwrap_or_default();
    if !rw.samplers.is_empty() && returns_in_main(&original) {
        warnings.push(format!(
            "[WARNING] {}: Fragment shader uses texture samplers alongside multiple 'return' \
             statements in `main()`. To avoid crashes on Windows, consider removing multiple \
             'return;' statements in `main()`.See https://github.com/flutter/flutter/issues/190809 \
             for details.",
            input.display()
        ));
    }

    let iplr = iplr::write(&iplr::Stage {
        entrypoint: entry,
        uniforms,
        shader: spirv.clone(),
    });
    Ok(Compiled {
        iplr,
        spirv,
        included: src.included,
        warnings,
    })
}

/// A Flutter GPU shader bundle, compiled.
#[derive(Debug, Clone)]
pub struct CompiledBundle {
    /// The bundle (`shader_bundle.fbs`), each shader's Vulkan stage.
    pub bundle: Vec<u8>,
    /// Each file read, as a depfile names it: the shaders' and what they
    /// include.
    pub included: Vec<String>,
}

/// Compiles the shader bundle `manifest` describes, impellerc's
/// `--shader-bundle` JSON: `{"Name": {"type": "vertex", "file": "a.vert"}}`.
/// Files and `#include` are resolved as [`compile`] resolves them. A
/// compute shader is left out: fl-engine reads no compute stage.
///
/// On a Mac each stage is written twice, as the shader's Vulkan stage and as
/// its Metal desktop one. A package may trim a bundle to the stages its
/// target is known to use (flutter_scene does), which for macOS is Metal's
/// alone, and fl-engine draws with the Vulkan one there too.
pub fn compile_bundle(manifest: &str, includes: &[PathBuf]) -> Result<CompiledBundle, Error> {
    compile_bundle_with(manifest, includes, &Defines::default())
}

/// [`compile_bundle`], with the macros `defines` gives (`--define`) in
/// every shader.
pub fn compile_bundle_with(
    manifest: &str,
    includes: &[PathBuf],
    defines: &Defines,
) -> Result<CompiledBundle, Error> {
    let entries = bundle::manifest(manifest)?;
    let mut stages = Vec::new();
    let mut included = Vec::new();
    for entry in entries {
        let vertex = match entry.kind {
            bundle::Kind::Vertex => true,
            bundle::Kind::Fragment => false,
            bundle::Kind::Compute => continue,
        };
        let input = Path::new(&entry.file);
        let (src, rw, mut module) =
            front(input, includes, rewrite::Mode::Bundle { vertex }, defines)?;
        let stage = if vertex {
            naga::ShaderStage::Vertex
        } else {
            naga::ShaderStage::Fragment
        };
        one_entry_point(input, &mut module, stage)?;
        let info = validate(input, &src, &rw, &module)?;
        let spirv = write_spirv(input, &module, &info, stage, &rw)?;
        let reflected = bundle::reflect(input, &module, &info, vertex, spirv)?;
        included.extend(src.included);
        included.push(entry.file.clone());
        stages.push((entry.name, reflected));
    }
    included.sort();
    included.dedup();
    Ok(CompiledBundle {
        bundle: bundle::write(&stages, cfg!(target_os = "macos")),
        included,
    })
}

/// The source at `input` resolved, rewritten for `mode` and parsed by
/// naga, each mistake reported as impellerc reports it.
fn front(
    input: &Path,
    includes: &[PathBuf],
    mode: rewrite::Mode,
    defines: &Defines,
) -> Result<(include::Resolved, rewrite::Rewritten, naga::Module), Error> {
    // impellerc reports each mistake in the GLSL under one header, as
    // glslang counts them; what it refuses after, under another.
    let glsl = |lines: &[&str]| Error(diagnostic::compile_failed(input, lines));
    let framed = |e: Error| glsl(&e.0.lines().collect::<Vec<_>>());
    let bundle = matches!(mode, rewrite::Mode::Bundle { .. });
    let taken = |text: &str, is_marker: &dyn Fn(usize, usize) -> bool| {
        rewrite::first_include(text, bundle, defines, is_marker)
    };
    let src = include::resolve(input, includes, taken).map_err(|e| {
        if e.0 == diagnostic::OPEN_FAILED {
            e
        } else {
            framed(e)
        }
    })?;
    let rw = rewrite::rewrite_as(&src, mode, defines).map_err(framed)?;

    let stage = match mode {
        rewrite::Mode::Bundle { vertex: true } => naga::ShaderStage::Vertex,
        _ => naga::ShaderStage::Fragment,
    };
    let options = naga::front::glsl::Options::from(stage);
    let module = naga::front::glsl::Frontend::default()
        .parse(&options, &rw.source)
        .map_err(|e| {
            let lines: Vec<String> = e
                .errors
                .iter()
                .map(|err| {
                    let message = diagnostic::front(&err.kind);
                    // A link error, which glslang gives no line.
                    if message == diagnostic::MISSING_ENTRY_POINT {
                        return format!("{}: error: {message}", input.display());
                    }
                    let line = err.meta.location(&rw.source).line_number as usize;
                    let at = src.locate(line.saturating_sub(rewrite::LINE_OFFSET));
                    format!("{at}: error: {message}")
                })
                .collect();
            glsl(&lines.iter().map(String::as_str).collect::<Vec<_>>())
        })?;
    Ok((src, rw, module))
}

/// The module's one entry point, of `stage`, named `main`.
///
/// The stage's entry point is named for its file in the IPLR or bundle and
/// is `main` in the SPIR-V, as glslang wrote it and impellerc leaves it.
/// The module's was named for the file here too, which the engine of
/// Flutter 3.47 drew with and that of 3.50 draws with and then crashes on
/// as it ends: `flutter_tester`, on lavapipe.
fn one_entry_point(
    input: &Path,
    module: &mut naga::Module,
    stage: naga::ShaderStage,
) -> Result<(), Error> {
    let of_stage = module
        .entry_points
        .iter()
        .filter(|e| e.stage == stage)
        .count();
    if of_stage != 1 || module.entry_points.len() != 1 {
        return Err(Error(diagnostic::compile_failed(
            input,
            &[&format!(
                "{}: error: {}",
                input.display(),
                diagnostic::MISSING_ENTRY_POINT
            )],
        )));
    }
    module.entry_points[0].name = SPIRV_ENTRY_POINT.to_owned();
    Ok(())
}

/// naga's validation of the module, a failure reported at its line.
fn validate(
    input: &Path,
    src: &include::Resolved,
    rw: &rewrite::Rewritten,
    module: &naga::Module,
) -> Result<naga::valid::ModuleInfo, Error> {
    naga::valid::Validator::new(
        naga::valid::ValidationFlags::all(),
        naga::valid::Capabilities::all(),
    )
    .validate(module)
    .map_err(|e| {
        let (line, message) = diagnostic::validation(module, &e, &rw.source);
        let at = line.map_or_else(
            || input.display().to_string(),
            |line| src.locate(line.saturating_sub(rewrite::LINE_OFFSET)),
        );
        Error(diagnostic::compile_failed(
            input,
            &[&format!("{at}: error: {message}")],
        ))
    })
}

/// The module's SPIR-V, given impellerc's interface ([`spirv`]).
fn write_spirv(
    input: &Path,
    module: &naga::Module,
    info: &naga::valid::ModuleInfo,
    stage: naga::ShaderStage,
    rw: &rewrite::Rewritten,
) -> Result<Vec<u8>, Error> {
    let spv_options = naga::back::spv::Options {
        lang_version: (1, 3),
        flags: naga::back::spv::WriterFlags::empty(),
        ..Default::default()
    };
    let pipeline = naga::back::spv::PipelineOptions {
        shader_stage: stage,
        entry_point: SPIRV_ENTRY_POINT.to_owned(),
    };
    let words = naga::back::spv::write_vec(module, info, &spv_options, Some(&pipeline))
        .map_err(|e| Error(diagnostic::failed(input, &format!("writing SPIR-V: {e}"))))?;
    let wanted: Vec<u32> = rw.samplers.iter().map(|s| s.binding).collect();
    let words = spirv::interface(&words, &wanted)
        .and_then(spirv::sample_mask)
        .map_err(|e| Error(diagnostic::failed(input, &e.0)))?;
    Ok(words.iter().flat_map(|w| w.to_le_bytes()).collect())
}

/// Whether `main()`'s body says `return`, comments aside, as impellerc's
/// `CheckHasMultipleReturnsInMain` reads it.
fn returns_in_main(source: &str) -> bool {
    let clean = strip_comments(source);
    let b = clean.as_bytes();
    let word = |at: usize, w: &str| {
        clean[at..].starts_with(w)
            && (at == 0 || !(b[at - 1].is_ascii_alphanumeric() || b[at - 1] == b'_'))
            && b.get(at + w.len())
                .is_none_or(|c| !(c.is_ascii_alphanumeric() || *c == b'_'))
    };
    // `main` `(` ... `)` `{`
    let open = (0..b.len()).find_map(|at| {
        if !word(at, "main") {
            return None;
        }
        let mut i = at + 4;
        while b.get(i).is_some_and(u8::is_ascii_whitespace) {
            i += 1;
        }
        if b.get(i) != Some(&b'(') {
            return None;
        }
        i += clean[i..].find(')')? + 1;
        while b.get(i).is_some_and(u8::is_ascii_whitespace) {
            i += 1;
        }
        (b.get(i) == Some(&b'{')).then_some(i)
    });
    let Some(open) = open else {
        return false;
    };
    let mut depth = 0;
    for (i, &c) in b.iter().enumerate().skip(open) {
        match c {
            b'{' => depth += 1,
            b'}' => {
                depth -= 1;
                if depth == 0 {
                    return (open + 1..i).any(|at| word(at, "return"));
                }
            }
            _ => {}
        }
    }
    (open + 1..b.len()).any(|at| word(at, "return"))
}

fn strip_comments(source: &str) -> String {
    let mut out = String::with_capacity(source.len());
    let mut rest = source;
    while !rest.is_empty() {
        if let Some(after) = rest.strip_prefix("//") {
            rest = after.find('\n').map_or("", |n| &after[n..]);
        } else if let Some(after) = rest.strip_prefix("/*") {
            rest = after.find("*/").map_or("", |n| &after[n + 2..]);
        } else {
            let mut chars = rest.chars();
            if let Some(c) = chars.next() {
                out.push(c);
            }
            rest = chars.as_str();
        }
    }
    out
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use super::*;

    #[test]
    fn the_entry_point_is_named_as_impellerc_names_it() {
        assert_eq!(
            entry_point_name(Path::new("shaders/ripple.frag")),
            "ripple_fragment_main"
        );
        assert_eq!(
            entry_point_name(Path::new("2-pass.blur.frag")),
            "i_2passblur_fragment_main"
        );
    }

    #[test]
    fn a_return_in_main_is_found_outside_comments_only() {
        assert!(returns_in_main(
            "void main() {\n  if (x) { return; }\n  y = 1;\n}"
        ));
        assert!(!returns_in_main(
            "float f() { return 1.0; }\nvoid main() {\n  // return early\n  y = f();\n}"
        ));
        assert!(!returns_in_main("void main() { /* return */ }"));
    }
}
