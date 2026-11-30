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
