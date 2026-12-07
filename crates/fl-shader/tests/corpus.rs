//! fl-shader against impellerc, over `tests/corpus`: Flutter's own
//! FragmentProgram fixtures, Impeller's runtime-stage fixtures and
//! fl-engine's shaders, each beside the IPLR impellerc wrote for it.

#![allow(clippy::unwrap_used)]

use std::path::{Path, PathBuf};

fn corpus() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/corpus")
}

fn includes() -> Vec<PathBuf> {
    vec![
        corpus(),
        Path::new(env!("CARGO_MANIFEST_DIR")).join("shader_lib"),
    ]
}

fn shaders() -> Vec<PathBuf> {
    let mut v: Vec<PathBuf> = std::fs::read_dir(corpus())
        .unwrap()
        .filter_map(|e| e.ok().map(|e| e.path()))
        .filter(|p| p.extension().is_some_and(|x| x == "frag"))
        .collect();
    v.sort();
    v
}

/// The name of a module's first entry point, as `OpEntryPoint` holds it.
fn spirv_entry_point(spirv: &[u8]) -> Option<String> {
    let words: Vec<u32> = spirv
        .chunks_exact(4)
        .map(|c| u32::from_le_bytes([c[0], c[1], c[2], c[3]]))
        .collect();
    let mut i = 5;
    while i < words.len() {
        let (count, op) = ((words[i] >> 16) as usize, words[i] & 0xffff);
        if count == 0 {
            return None;
        }
        // OpEntryPoint: execution model, function, then the name.
        if op == 15 {
            let bytes: Vec<u8> = words
                .get(i + 3..i + count)?
                .iter()
                .flat_map(|w| w.to_le_bytes())
                .take_while(|b| *b != 0)
                .collect();
            return String::from_utf8(bytes).ok();
        }
        i += count;
    }
    None
}

/// Every shader compiles, to the uniform table and entry point impellerc
/// gives it, and to SPIR-V spirv-val passes where the host has it.
#[test]
fn every_shader_reflects_as_impellerc_reflects_it() {
    let all = shaders();
    assert!(all.len() >= 124, "the corpus has {} shaders", all.len());
    let validator = std::process::Command::new("spirv-val")
        .arg("--version")
        .output()
        .is_ok();
    let mut failures = Vec::new();
    for frag in &all {
        let name = frag.file_stem().unwrap().to_string_lossy().into_owned();
        let ours = match fl_shader::compile(frag, &includes()) {
            Ok(c) => c,
            Err(e) => {
                failures.push(format!("{name}: {e}"));
                continue;
            }
        };
        let theirs = std::fs::read(frag.with_extension("iplr")).unwrap();
        let theirs = fl_shader::iplr::read_vulkan(&theirs).unwrap();
        let read = fl_shader::iplr::read_vulkan(&ours.iplr).unwrap();
        if read.uniforms != theirs.uniforms {
            failures.push(format!(
                "{name}: uniforms\n  ours:   {:?}\n  theirs: {:?}",
                read.uniforms, theirs.uniforms
            ));
        }
        if read.entrypoint != theirs.entrypoint {
            failures.push(format!(
                "{name}: entry point {} not {}",
                read.entrypoint, theirs.entrypoint
            ));
        }
        assert_eq!(
            read.shader, ours.spirv,
            "{name}: the stage holds the SPIR-V"
        );
        // The module's entry point is named as impellerc's is, which is
        // not the stage's name: the engine makes its pipeline with the
        // module's, and Flutter 3.50's ends in a crash given another.
        let (ours_entry, theirs_entry) = (
            spirv_entry_point(&read.shader),
            spirv_entry_point(&theirs.shader),
        );
        if ours_entry != theirs_entry {
            failures.push(format!(
                "{name}: SPIR-V entry point {ours_entry:?} not {theirs_entry:?}"
            ));
        }
        if validator {
            let path =
                std::env::temp_dir().join(format!("fl-shader-{}-{name}.spv", std::process::id()));
            std::fs::write(&path, &ours.spirv).unwrap();
            let out = std::process::Command::new("spirv-val")
                .args(["--target-env", "vulkan1.1"])
                .arg(&path)
                .output()
                .unwrap();
            let _ = std::fs::remove_file(&path);
            if !out.status.success() {
                failures.push(format!(
                    "{name}: spirv-val: {}",
                    String::from_utf8_lossy(&out.stderr)
                ));
            }
        }
    }
    assert!(
        failures.is_empty(),
        "{} of {}:\n{}",
        failures.len(),
        all.len(),
        failures.join("\n")
    );
}

fn compile_source(name: &str, source: &str) -> Result<fl_shader::Compiled, fl_shader::Error> {
    let dir = std::env::temp_dir().join(format!("fl-shader-{}-src", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join(name);
    std::fs::write(&path, source).unwrap();
    let out = fl_shader::compile(&path, &includes());
    let _ = std::fs::remove_file(&path);
    out
}

/// `--define` reaches a `FragmentProgram`'s shader. impellerc's own macros,
/// for this stage and the SkSL and GLES stages it compiles beside it, may
/// be named again only as they are; a bundle's `IMPELLER_TARGET_VULKAN` is
/// not one of them.
#[test]
fn a_define_reaches_a_fragment_program() {
    let dir = std::env::temp_dir().join(format!("fl-shader-{}-define", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("defined.frag");
    std::fs::write(
        &path,
        "#version 460 core\n#include <flutter/runtime_effect.glsl>\nout vec4 c;\n\
         void main() {\n#ifndef ON\n#error ON is not defined\n#endif\n  c = vec4(SCALE);\n}\n",
    )
    .unwrap();
    let compile = |values: &[&str]| {
        let values: Vec<String> = values.iter().map(|v| (*v).to_owned()).collect();
        let defines = fl_shader::Defines::parse(&values).unwrap();
        fl_shader::compile_with(&path, &includes(), &defines).map_err(|e| e.0)
    };
    assert!(compile(&["ON", "SCALE 0.5"]).is_ok());
    assert!(compile(&["SCALE 0.5"]).is_err());
    assert!(compile(&["ON", "SCALE 0.5", "IMPELLER_GRAPHICS_BACKEND"]).is_ok());
    assert!(compile(&["ON", "SCALE 0.5", "IMPELLER_TARGET_VULKAN 1"]).is_ok());
    for again in [
        "IMPELLER_DEVICE 1",
        "IMPELLER_TARGET_OPENGLES 1",
        "SKIA_GRAPHICS_BACKEND 1",
    ] {
        let e = compile(&["ON", "SCALE 0.5", again]).unwrap_err();
        assert!(e.contains("Macro redefined"), "{again}: {e}");
    }
    let _ = std::fs::remove_dir_all(&dir);
}

/// A mistake is reported at its file and line, past an include.
#[test]
fn an_error_names_its_file_and_line() {
    let e = compile_source(
        "broken.frag",
        "#version 460 core\n#include <flutter/runtime_effect.glsl>\nout vec4 c;\nvoid main() {\n  c = vec4(nope);\n}\n",
    )
    .err()
    .unwrap();
    assert!(e.0.contains("broken.frag:5:"), "{e}");
}

#[test]
fn a_missing_include_is_named() {
    let e = compile_source("inc.frag", "#include \"nowhere.glsl\"\nvoid main() {}\n")
        .err()
        .unwrap();
    assert!(
        e.0.contains("inc.frag:1:") && e.0.contains("nowhere.glsl"),
        "{e}"
    );
}

/// impellerc's reflection refuses a uniform that is not floats.
#[test]
fn an_integer_uniform_is_refused_as_impellerc_refuses_it() {
    let e = compile_source(
        "int.frag",
        "#version 460 core\nuniform int n;\nout vec4 c;\nvoid main() { c = vec4(float(n)); }\n",
    )
    .err()
    .unwrap();
    assert!(e.0.contains("Non-floating-type struct member n"), "{e}");
}

/// A shader that samples beside a `return` in `main()` gets 3.50.1's
/// warning; one that does not sample, none.
#[test]
fn a_return_beside_samplers_is_warned_of() {
    let src = "#version 460 core\nuniform sampler2D t;\nuniform float k;\nout vec4 c;\n\
               void main() { if (k > 0.5) { c = vec4(0); return; } c = texture(t, vec2(k)); }\n";
    let out = compile_source("ret.frag", src).unwrap();
    assert_eq!(out.warnings.len(), 1, "{:?}", out.warnings);
    assert!(out.warnings[0].contains("flutter/issues/190809"));
    let src = "#version 460 core\nuniform float k;\nout vec4 c;\n\
               void main() { if (k > 0.5) { c = vec4(0); return; } c = vec4(k); }\n";
    assert!(compile_source("ret2.frag", src)
        .unwrap()
        .warnings
        .is_empty());
}

/// fl-shader's file holds the Vulkan stage alone; impellerc's, built as
/// `flutter build` asks for Linux, the others beside it.
#[test]
fn backends_names_the_stages_a_file_holds() {
    let ours = fl_shader::compile(&corpus().join("fixture__time.frag"), &includes()).unwrap();
    assert_eq!(fl_shader::iplr::backends(&ours.iplr), ["vulkan"]);
    let stock = Path::new(env!("CARGO_MANIFEST_DIR")).join("../fl-ui/tests/shaders/time.iplr");
    assert_eq!(
        fl_shader::iplr::backends(&std::fs::read(stock).unwrap()),
        ["sksl", "opengles", "opengles3", "vulkan"]
    );
    assert!(fl_shader::iplr::backends(b"not a shader").is_empty());
}

/// A function taking a sampler2D is compiled once per uniform passed to
/// it; anything else passed is named as the mistake it is.
#[test]
fn a_sampler_parameter_takes_a_uniform_by_name() {
    let e = compile_source(
        "param.frag",
        "#version 460 core\nuniform vec2 uSize;\nuniform sampler2D uTex;\nout vec4 c;\n\
         vec4 at(sampler2D t, vec2 p) { return texture(t, p); }\n\
         void main() { c = at(uSize, vec2(0)) + at(uTex, vec2(1)); }\n",
    )
    .err()
    .unwrap();
    assert!(
        e.0.contains("param.frag:6:") && e.0.contains("'at' takes a sampler2D"),
        "{e}"
    );
}

/// An array of sampler2D is refused with why: Flutter binds one image per
/// sampler2D uniform.
#[test]
fn a_sampler_array_is_refused_with_why() {
    let e = compile_source(
        "array.frag",
        "#version 460 core\nuniform sampler2D uTex[2];\nout vec4 c;\n\
         void main() { c = texture(uTex[0], vec2(0)); }\n",
    )
    .err()
    .unwrap();
    assert!(e.0.contains("one image per sampler2D uniform"), "{e}");
}

/// A mistake in the GLSL is reported as impellerc reports it: the target,
/// the input and the count of errors, then each in glslang's words.
#[test]
fn an_error_is_reported_in_impellerc_s_form() {
    let e = compile_source(
        "undeclared.frag",
        "#version 460 core\nout vec4 c;\nvoid main() { c = vec4(uMissing); }\n",
    )
    .err()
    .unwrap();
    let lines: Vec<&str> = e.0.lines().collect();
    assert_eq!(
        lines[0], "Compilation failed for target: RuntimeStageVulkan",
        "{e}"
    );
    assert!(
        lines[1].ends_with(
            "undeclared.frag\": GLSL to SPIRV failed; Compilation error. 1 error(s) and 0 \
             warning(s)."
        ),
        "{e}"
    );
    assert!(
        lines[2].ends_with("undeclared.frag:3: error: 'uMissing' : undeclared identifier"),
        "{e}"
    );
}

/// What naga's validator refuses is reported at the statement's line, with
/// the types glslang would name, not as naga's dump of its own arenas.
#[test]
fn a_type_mismatch_names_its_line_and_types() {
    let e = compile_source(
        "mismatch.frag",
        "#version 460 core\nout vec4 c;\nvoid main() {\n  c = vec3(1.0);\n}\n",
    )
    .err()
    .unwrap();
    assert!(
        e.0.contains(
            "mismatch.frag:4: error: 'assign' :  cannot convert from '3-component vector of \
             float' to '4-component vector of float'"
        ),
        "{e}"
    );
    assert!(!e.0.contains("naga::"), "{e}");
    let e = compile_source(
        "operands.frag",
        "#version 460 core\nout vec4 c;\nvoid main() { c = vec4(1.0) * mat3(1.0); }\n",
    )
    .err()
    .unwrap();
    assert!(
        e.0.contains(
            "operands.frag:3: error: '*' :  wrong operand types: no operation '*' exists that \
             takes a left-hand operand of type '4-component vector of float' and a right \
             operand of type '3X3 matrix of float'"
        ),
        "{e}"
    );
}

/// glslang's syntax errors: the token it did not expect, a closing bracket
/// that closes nothing among them, and a source that ends too soon, at the
/// line after its last.
#[test]
fn a_syntax_error_names_the_token() {
    let e = compile_source(
        "semi.frag",
        "#version 460 core\nout vec4 c;\nvoid main() { c = vec4(1.0) foo; }\n",
    )
    .err()
    .unwrap();
    assert!(
        e.0.contains("semi.frag:3: error: '' :  syntax error, unexpected IDENTIFIER, expecting"),
        "{e}"
    );
    let e = compile_source(
        "paren.frag",
        "#version 460 core\nout vec4 c;\nvoid main() { c = vec4(1.0)); }\n",
    )
    .err()
    .unwrap();
    assert!(
        e.0.contains("paren.frag:3: error: '' :  syntax error, unexpected RIGHT_PAREN"),
        "{e}"
    );
    let e = compile_source(
        "end.frag",
        "#version 460 core\nout vec4 c;\nvoid main() { c = vec4(1.0);\n",
    )
    .err()
    .unwrap();
    assert!(
        e.0.contains("end.frag:4: error: '' :  syntax error, unexpected end of file"),
        "{e}"
    );
}

/// impellerc's words for an input it cannot read and a shader with no
/// `main()`, which glslang finds at link and so gives no line.
#[test]
fn an_unreadable_input_and_a_missing_main_are_impellerc_s() {
    let e = fl_shader::compile(Path::new("no/such/shader.frag"), &includes())
        .err()
        .unwrap();
    assert_eq!(e.0, "Could not open input file.");
    let e = compile_source(
        "nomain.frag",
        "#version 460 core\nout vec4 c;\nvoid other() { c = vec4(1.0); }\n",
    )
    .err()
    .unwrap();
    assert!(
        e.0.contains(
            "nomain.frag: error: Linking fragment stage: Missing entry point: Each stage \
             requires one entry point"
        ),
        "{e}"
    );
}
