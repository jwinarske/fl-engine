//! fl-shader's shader bundles against impellerc's: fl-engine's own fixture
//! bundles, and a corpus of flutter_scene's shaders (`tests/bundles`), each
//! compiled here and its reflection compared, field for field, with what
//! the stock impellerc wrote. Blocks and textures are compared in binding
//! order: impellerc lists them in the order glslang numbers their ids,
//! which nothing reads.

#![allow(clippy::unwrap_used)]

use std::fmt::Write as _;
use std::path::{Path, PathBuf};

use fl_shader::bundle::{self, Stage};

fn dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/bundles")
}

/// A bundle's stages as text, each shader by name: what a bundle says of
/// it but its SPIR-V.
fn describe(stages: &[(String, Stage)]) -> String {
    let mut stages: Vec<&(String, Stage)> = stages.iter().collect();
    stages.sort_by(|a, b| a.0.cmp(&b.0));
    let mut out = String::new();
    for (name, s) in stages {
        let stage = if s.vertex { "vertex" } else { "fragment" };
        writeln!(out, "{name} {stage} {}", s.entrypoint).unwrap();
        // impellerc lists them in no order that means anything.
        let mut inputs: Vec<_> = s.inputs.iter().collect();
        inputs.sort_by_key(|i| i.location);
        for i in inputs {
            writeln!(
                out,
                "  in {} location={} type={} bits={} vec={} columns={} offset={}",
                i.name, i.location, i.ty, i.bit_width, i.vec_size, i.columns, i.offset
            )
            .unwrap();
        }
        let mut blocks: Vec<_> = s.blocks.iter().collect();
        blocks.sort_by_key(|b| b.binding);
        for b in blocks {
            writeln!(
                out,
                "  block {} set={} binding={} size={}",
                b.name, b.set, b.binding, b.size
            )
            .unwrap();
            for f in &b.fields {
                writeln!(
                    out,
                    "    {} type={} offset={} element={} total={} array={} vec={} columns={}",
                    f.name,
                    f.ty,
                    f.offset,
                    f.element_size,
                    f.total_size,
                    f.array_elements,
                    f.vec_size,
                    f.columns
                )
                .unwrap();
            }
        }
        let mut textures: Vec<_> = s.textures.iter().collect();
        textures.sort_by_key(|t| t.binding);
        for t in textures {
            writeln!(
                out,
                "  texture {} set={} binding={}",
                t.name, t.set, t.binding
            )
            .unwrap();
        }
    }
    out
}

/// `path` as a manifest's JSON can hold it: with `/` between its parts. A
/// Windows path's `\` would begin an escape in a JSON string, and Windows
/// takes `/` as well.
fn in_json(path: &Path) -> String {
    path.display().to_string().replace('\\', "/")
}

/// `manifest` with each file made absolute, under `root`.
fn rooted(manifest: &str, root: &Path) -> String {
    manifest.replace("\"file\": \"", &format!("\"file\": \"{}/", in_json(root)))
}

/// A manifest's JSON, as a build hook passes it: on one line.
fn manifest(path: &Path) -> String {
    std::fs::read_to_string(path).unwrap().replace('\n', " ")
}

/// fl-engine's fixture bundles, which impellerc wrote: every shader of
/// theirs, compiled here, says what impellerc's says.
#[test]
fn the_fixture_bundles_are_read_as_impellerc_wrote_them() {
    let fixtures = Path::new(env!("CARGO_MANIFEST_DIR")).join("../fl-ui/tests/gpu_shaders");
    for name in ["fixture", "reloaded"] {
        let json = rooted(
            &manifest(&fixtures.join(format!("{name}.shaderbundle.json"))),
            &fixtures,
        );
        let ours = fl_shader::compile_bundle(&json, std::slice::from_ref(&fixtures)).unwrap();
        let stock =
            bundle::read(&std::fs::read(fixtures.join(format!("{name}.shaderbundle"))).unwrap())
                .unwrap();
        let ours = bundle::read(&ours.bundle).unwrap();
        assert_eq!(describe(&ours), describe(&stock), "{name}");
        assert_eq!(invalid(&ours), Vec::<String>::new(), "{name}");
    }
}

/// What spirv-val says of each stage's SPIR-V it refuses, against Vulkan
/// 1.1, which impellerc compiles a bundle's Vulkan stage for. Nothing where
/// the host has no spirv-val.
fn invalid(stages: &[(String, Stage)]) -> Vec<String> {
    let has = std::process::Command::new("spirv-val")
        .arg("--version")
        .output()
        .is_ok();
    if !has {
        return Vec::new();
    }
    // Tests run at once and bundles share names: each check a file of its own.
    static NEXT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
    let mut refused = Vec::new();
    for (name, stage) in stages {
        let n = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "fl-shader-bundle-{}-{n}-{name}.spv",
            std::process::id()
        ));
        std::fs::write(&path, &stage.shader).unwrap();
        let out = std::process::Command::new("spirv-val")
            .args(["--target-env", "vulkan1.1"])
            .arg(&path)
            .output()
            .unwrap();
        let _ = std::fs::remove_file(&path);
        if !out.status.success() {
            refused.push(format!(
                "{name}: {}",
                String::from_utf8_lossy(&out.stderr).trim()
            ));
        }
    }
    refused
}

fn corpus_includes() -> Vec<PathBuf> {
    vec![
        dir().join("flutter_scene/shaders"),
        dir().join("shader_lib"),
    ]
}

/// flutter_scene's shaders: vertex stages with instanced inputs, skinning
/// and morphing, uniform blocks laid out with impellerc's padding, cube
/// samplers, Impeller's half-float shader library, textures only fetched
/// from, and bindings that unused declarations still take.
#[test]
fn flutter_scene_s_shaders_are_compiled_as_impellerc_compiles_them() {
    let json = rooted(
        &manifest(&dir().join("flutter_scene.shaderbundle.json")),
        &dir(),
    );
    let ours = fl_shader::compile_bundle(&json, &corpus_includes()).unwrap();
    let stages = bundle::read(&ours.bundle).unwrap();
    assert_eq!(invalid(&stages), Vec::<String>::new());
    let ours = describe(&stages);
    let stock = std::fs::read_to_string(dir().join("flutter_scene.reflection.txt")).unwrap();
    if let Ok(path) = std::env::var("FL_SHADER_OURS") {
        std::fs::write(path, &ours).unwrap();
    }
    for (a, b) in ours.lines().zip(stock.lines()) {
        assert_eq!(a, b, "the first line that differs");
    }
    assert_eq!(ours, stock);
    // What a depfile lists: each entry, and what it includes.
    let out = fl_shader::compile_bundle(&json, &corpus_includes()).unwrap();
    assert!(out
        .included
        .iter()
        .any(|f| f.ends_with("flutter_scene_skinned.vert")));
}

/// The stock reflection, from impellerc's bundle of the corpus, `$S` the
/// stock impellerc as tests/bundles/README.md finds it:
///
/// ```sh
/// cd crates/fl-shader/tests/bundles
/// $S --sl=/tmp/corpus.shaderbundle \
///   --shader-bundle="$(tr -d '\n' < flutter_scene.shaderbundle.json)" \
///   --include=flutter_scene/shaders --include=shader_lib --gles-language-version=300
/// FL_STOCK_BUNDLE=/tmp/corpus.shaderbundle cargo test -p fl-shader \
///   --test bundles -- --ignored write_the_stock_reflection
/// ```
#[test]
#[ignore = "writes tests/bundles/flutter_scene.reflection.txt from a stock bundle"]
fn write_the_stock_reflection() {
    let path = std::env::var("FL_STOCK_BUNDLE").unwrap();
    let stock = bundle::read(&std::fs::read(path).unwrap()).unwrap();
    std::fs::write(dir().join("flutter_scene.reflection.txt"), describe(&stock)).unwrap();
}

/// Sources written into a directory of their own, gone when this is.
struct Sources(PathBuf);

impl Sources {
    fn new(test: &str, files: &[(&str, &str)]) -> Self {
        let dir =
            std::env::temp_dir().join(format!("fl-shader-bundle-{}-{test}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        for (name, text) in files {
            std::fs::write(dir.join(name), text).unwrap();
        }
        Self(dir)
    }

    /// A manifest of `(name, type, file)`, its files here.
    fn manifest(&self, entries: &[(&str, &str, &str)]) -> String {
        let body: Vec<String> = entries
            .iter()
            .map(|(name, ty, file)| {
                format!(
                    "\"{name}\": {{\"type\": \"{ty}\", \"file\": \"{}/{file}\"}}",
                    in_json(&self.0)
                )
            })
            .collect();
        format!("{{{}}}", body.join(", "))
    }

    fn compile(&self, entries: &[(&str, &str, &str)]) -> Result<Vec<(String, Stage)>, String> {
        fl_shader::compile_bundle(&self.manifest(entries), std::slice::from_ref(&self.0))
            .map(|out| bundle::read(&out.bundle).unwrap())
            .map_err(|e| e.0)
    }
}

impl Drop for Sources {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn one(stages: &[(String, Stage)], name: &str) -> Stage {
    stages.iter().find(|(n, _)| n == name).unwrap().1.clone()
}

const VERTEX: &str = "
uniform FrameInfo { mat4 mvp; } frame_info;
uniform Unused { vec4 nothing; } unused;
uniform Tint { vec4 color; } tint;
in vec3 position;
out vec4 v_color;
void main() {
  v_color = tint.color;
  gl_Position = frame_info.mvp * vec4(position, 1.0);
}
";

const FRAGMENT: &str = "
uniform sampler2D unused_texture;
uniform FragInfo { vec4 tint; } frag_info;
uniform sampler2D base;
uniform samplerCube environment;
in vec4 v_color;
out vec4 frag_color;
vec4 Around(samplerCube cube, vec3 at) { return texture(cube, at); }
void main() {
  frag_color = texture(base, v_color.xy) * frag_info.tint + Around(environment, v_color.xyz);
}
";

/// Bindings are given in declaration order, blocks and samplers alike, from
/// 0 in a vertex stage and from 64 in a fragment stage; a declaration
/// nothing uses takes its number and is not listed.
#[test]
fn a_stage_s_bindings_follow_its_declarations() {
    let src = Sources::new("bindings", &[("a.vert", VERTEX), ("a.frag", FRAGMENT)]);
    let stages = src
        .compile(&[("V", "vertex", "a.vert"), ("F", "fragment", "a.frag")])
        .unwrap();
    let v = one(&stages, "V");
    let blocks: Vec<(&str, u64)> = v
        .blocks
        .iter()
        .map(|b| (b.name.as_str(), b.binding))
        .collect();
    assert_eq!(blocks, [("FrameInfo", 0), ("Tint", 2)]);
    assert_eq!(v.entrypoint, "a_vertex_main");
    assert_eq!(v.inputs.len(), 1);
    let f = one(&stages, "F");
    let blocks: Vec<(&str, u64)> = f
        .blocks
        .iter()
        .map(|b| (b.name.as_str(), b.binding))
        .collect();
    assert_eq!(blocks, [("FragInfo", 65)]);
    let textures: Vec<(&str, u64)> = f
        .textures
        .iter()
        .map(|t| (t.name.as_str(), t.binding))
        .collect();
    assert_eq!(
        textures,
        [("base", 66), ("environment", 67)],
        "a samplerCube too"
    );
    assert_eq!(f.entrypoint, "a_fragment_main");
}

/// A Flutter GPU shader's uniforms are in blocks: a loose one is refused,
/// where a runtime effect gathers them.
#[test]
fn a_loose_uniform_is_refused_in_a_bundle() {
    let src = Sources::new(
        "loose",
        &[(
            "a.frag",
            "uniform float x;\nout vec4 c;\nvoid main() { c = vec4(x); }\n",
        )],
    );
    let e = src.compile(&[("F", "fragment", "a.frag")]).err().unwrap();
    assert!(e.contains("'x' is outside a block"), "{e}");
}

/// What glslang takes and naga does not, each compiled as glslang compiles
/// it: a half-float literal of Impeller's shader library, the vertex index
/// as an `int`, `texture()` in a vertex stage, and a constant shifted past
/// its sign.
#[test]
fn what_glslang_takes_and_naga_does_not_compiles() {
    let vertex = "
#define float16_t float
const float16_t kHalf = 0.5hf;
const int kPrime = 1136930381;
uniform sampler2D heights;
in vec2 position;
out float v_height;
float Row(int index) { return float(index); }
void main() {
  int wrapped = kPrime << 1;
  v_height = texture(heights, position).r * kHalf + Row(gl_VertexIndex) + float(wrapped);
  gl_Position = vec4(position, 0.0, 1.0);
}
";
    let src = Sources::new("glslang", &[("a.vert", vertex)]);
    let stages = src.compile(&[("V", "vertex", "a.vert")]).unwrap();
    let v = one(&stages, "V");
    assert_eq!(v.textures.len(), 1, "a vertex stage samples");
}

/// A call's arguments are evaluated once: one that changes a variable
/// changes it once, wherever the call is. flutter_scene's noise steps its
/// seed so.
#[test]
fn a_call_s_arguments_are_evaluated_once() {
    let fragment = "
uniform FragInfo { int seed; } info;
out vec4 frag_color;
int Same(int s) { return s; }
int Step(inout int s) { s += 7; return s; }
void main() {
  int seed = info.seed;
  int a = Same(seed++);
  int b = abs(Same(Same(Step(seed))));
  frag_color = vec4(float(a), float(b), float(seed), 1.0);
}
";
    let src = Sources::new("once", &[("a.frag", fragment)]);
    let stages = src.compile(&[("F", "fragment", "a.frag")]).unwrap();
    assert_eq!(invalid(&stages), Vec::<String>::new());
    let shader = one(&stages, "F").shader;
    let words: Vec<u32> = shader
        .chunks_exact(4)
        .map(|b| u32::from_le_bytes([b[0], b[1], b[2], b[3]]))
        .collect();
    let mut counts = std::collections::HashMap::new();
    let mut i = 5;
    while i < words.len() {
        *counts.entry(words[i] & 0xffff).or_insert(0) += 1;
        i += (words[i] >> 16) as usize;
    }
    // OpIAdd: `seed++` and Step's own. OpFunctionCall: main's by the entry
    // point, Same's three and Step's one.
    assert_eq!((counts[&128], counts[&57]), (2, 5));
}

/// `gl_SampleMask[0]`, written, read back and added to as flutter_scene's
/// alpha to coverage does, is Vulkan's `SampleMask`: an array, which
/// spirv-val holds it to. Any other use is refused, and a vertex stage has
/// none.
#[test]
fn a_fragment_stage_writes_its_sample_mask() {
    let fragment = "
in vec4 v_color;
out vec4 frag_color;
void Cover(float alpha) {
  int mask = 1 << int(alpha * 3.0);
  if (alpha <= 0.0) discard;
  gl_SampleMask[0] = mask;
  if (alpha > 0.5) gl_SampleMask[0] |= 1;
  int back = gl_SampleMask[0];
  if (back == 3) gl_SampleMask[0] = 15;
}
void main() {
  Cover(v_color.a);
  frag_color = v_color;
}
";
    let src = Sources::new("mask", &[("a.frag", fragment)]);
    let stages = src.compile(&[("F", "fragment", "a.frag")]).unwrap();
    assert_eq!(invalid(&stages), Vec::<String>::new());
    let words: Vec<u32> = one(&stages, "F")
        .shader
        .chunks_exact(4)
        .map(|b| u32::from_le_bytes([b[0], b[1], b[2], b[3]]))
        .collect();
    // OpDecorate, 4 words: BuiltIn (11) SampleMask (20).
    assert!(
        words
            .windows(4)
            .any(|w| w[0] == (4 << 16 | 71) && w[2..] == [11, 20]),
        "no SampleMask built-in"
    );
    // OpConstant -1: every sample, where the shader does not say.
    assert!(
        words
            .windows(4)
            .any(|w| w[0] == (4 << 16 | 43) && w[3] == u32::MAX),
        "the mask does not start as every sample"
    );

    for (file, stage, source, says) in [
        (
            "b.frag",
            "fragment",
            "out vec4 c;\nvoid main() { gl_SampleMask[1] = 1; c = vec4(1.0); }\n",
            "only as gl_SampleMask[0]",
        ),
        (
            "c.vert",
            "vertex",
            "in vec4 p;\nvoid main() { gl_SampleMask[0] = 1; gl_Position = p; }\n",
            "'gl_SampleMask' : undeclared identifier",
        ),
    ] {
        let src = Sources::new("mask_refused", &[(file, source)]);
        let e = src.compile(&[("S", stage, file)]).err().unwrap();
        assert!(e.contains(says), "{file}: {e}");
    }
}

/// A texture only fetched from has no sampler left in naga's output, and
/// is bound all the same.
#[test]
fn a_texture_only_fetched_from_is_listed() {
    let fragment = "
uniform sampler2D depth;
out vec4 c;
void main() { c = texelFetch(depth, ivec2(gl_FragCoord.xy), 0); }
";
    let src = Sources::new("fetch", &[("a.frag", fragment)]);
    let f = one(&src.compile(&[("F", "fragment", "a.frag")]).unwrap(), "F");
    let textures: Vec<(&str, u64)> = f
        .textures
        .iter()
        .map(|t| (t.name.as_str(), t.binding))
        .collect();
    assert_eq!(textures, [("depth", 64)]);
}

/// `IMPELLER_TARGET_VULKAN` is defined, as impellerc defines it for a
/// bundle's Vulkan stage; and an include may be followed by a comment.
#[test]
fn a_bundle_is_compiled_for_vulkan() {
    let fragment = "
#include <b.glsl>  // the block, for Vulkan
out vec4 c;
void main() { c = info.color; }
";
    let header = "
#ifdef IMPELLER_TARGET_VULKAN
uniform Info { vec4 color; } info;
#endif
";
    let src = Sources::new("vulkan", &[("a.frag", fragment), ("b.glsl", header)]);
    let f = one(&src.compile(&[("F", "fragment", "a.frag")]).unwrap(), "F");
    assert_eq!(f.blocks[0].name, "Info");
}

/// A compute shader is left out: fl-engine reads no compute stage.
#[test]
fn a_compute_shader_is_left_out() {
    let src = Sources::new(
        "compute",
        &[("a.frag", "out vec4 c;\nvoid main() { c = vec4(1.0); }\n")],
    );
    let stages = src
        .compile(&[("F", "fragment", "a.frag"), ("C", "compute", "none.comp")])
        .unwrap();
    let names: Vec<&str> = stages.iter().map(|(n, _)| n.as_str()).collect();
    assert_eq!(names, ["F"]);
}

/// A manifest fl-shader cannot read is refused, saying why.
#[test]
fn a_manifest_that_is_not_one_is_refused() {
    let refused = |json: &str| fl_shader::compile_bundle(json, &[]).err().unwrap().0;
    assert!(refused("{\"A\": {\"type\": \"geometry\", \"file\": \"a\"}}").contains("`geometry`"));
    assert!(refused("{\"A\": {\"type\": \"vertex\"}}").contains("has no file"));
    assert!(refused("{\"A\": [1, 2]}").contains("not JSON"));
    assert!(
        fl_shader::compile_bundle("{}", &[]).is_ok(),
        "an empty bundle"
    );
}

/// The command line, as a build hook runs it: a bundle and a depfile
/// written; a flag a bundle does not take named; and `--help`, which
/// `flutter_gpu_shaders` reads for `--depfile=`, saying both forms.
#[test]
fn the_command_line_writes_a_bundle_and_its_depfile() {
    let src = Sources::new(
        "cli",
        &[
            (
                "a.frag",
                "#include <b.glsl>\nout vec4 c;\nvoid main() { c = vec4(K); }\n",
            ),
            ("b.glsl", "const float K = 1.0;\n"),
        ],
    );
    let out = src.0.join("a.shaderbundle");
    let dep = src.0.join("a.d");
    // The file as a build hook's JSON encoder writes a Windows path, each
    // `\` escaped, where the other tests write `/`: the same path elsewhere.
    let file = src.0.join("a.frag").display().to_string();
    let manifest = format!(
        "--shader-bundle={{\"F\": {{\"type\": \"fragment\", \"file\": \"{}\"}}}}",
        file.replace('\\', "\\\\")
    );
    let run = std::process::Command::new(env!("CARGO_BIN_EXE_fl-shader"))
        .arg(format!("--sl={}", out.display()))
        .arg(&manifest)
        .arg(format!("--include={}", src.0.display()))
        .arg(format!("--depfile={}", dep.display()))
        .arg("--gles-language-version=300")
        .output()
        .unwrap();
    assert!(run.status.success(), "{run:?}");
    assert!(run.stderr.is_empty());
    let stages = bundle::read(&std::fs::read(&out).unwrap()).unwrap();
    assert_eq!(stages[0].0, "F");
    let deps = std::fs::read_to_string(&dep).unwrap();
    assert!(deps.starts_with(&format!("{}: ", out.display())), "{deps}");
    assert!(deps.contains("a.frag") && deps.contains("b.glsl"), "{deps}");

    let run = std::process::Command::new(env!("CARGO_BIN_EXE_fl-shader"))
        .arg(format!("--sl={}", out.display()))
        .arg(&manifest)
        .arg("--metal-ios")
        .output()
        .unwrap();
    assert!(!run.status.success());
    assert!(String::from_utf8_lossy(&run.stderr).contains("--metal-ios"));

    let help = std::process::Command::new(env!("CARGO_BIN_EXE_fl-shader"))
        .arg(&manifest)
        .arg("--help")
        .output()
        .unwrap();
    assert!(help.status.success(), "--help beside a bundle's flags");
    let help = String::from_utf8(help.stdout).unwrap();
    assert!(
        help.contains("--shader-bundle=") && help.contains("--depfile="),
        "{help}"
    );
}

/// A constant's shift is rewritten only where `K << N` is the whole shift,
/// so a value is never changed: anywhere else it is left to naga, which
/// refuses the overflow. A declaration that shadows the constant keeps it
/// from being rewritten at all.
#[test]
fn a_constant_shift_is_rewritten_only_where_it_is_the_whole_shift() {
    let shader = |body: &str| {
        format!(
            "const int K = 1136930381;\nout vec4 c;\n{body}\nvoid main() {{ c = vec4(f()); }}\n"
        )
    };
    let compiles = |test: &str, body: &str| {
        let src = Sources::new(test, &[("a.frag", &shader(body))]);
        src.compile(&[("F", "fragment", "a.frag")]).map(|_| ())
    };
    assert!(compiles(
        "shift-whole",
        "float f() { int a = (K << 1) & 7; return float(a); }"
    )
    .is_ok());
    // `K << 1 + 1` is `K << 2`; `2 + K << 1` is `(2 + K) << 1`.
    assert!(compiles(
        "shift-right",
        "float f() { int a = K << 1 + 1; return float(a); }"
    )
    .is_err());
    assert!(compiles(
        "shift-left",
        "float f() { int a = 2 + K << 1; return float(a); }"
    )
    .is_err());
    // A parameter of its name, a uint, is not made an int.
    assert!(compiles(
        "shift-shadow",
        "float f() { return 1.0; }\nuint g(uint K) { return K << 1; }"
    )
    .is_ok());
}

/// A block's set and binding are the rewrite's: one that says its own is
/// refused, as is a struct inside a block, which impellerc refuses too.
#[test]
fn a_block_s_own_binding_or_a_struct_in_it_is_refused() {
    let own = "layout(binding = 3) uniform Info { vec4 a; } info;\nout vec4 c;\nvoid main() { c = info.a; }\n";
    let src = Sources::new("own-binding", &[("a.frag", own)]);
    let e = src.compile(&[("F", "fragment", "a.frag")]).err().unwrap();
    assert!(e.contains("layout(binding)"), "{e}");

    let nested = "struct Light { vec4 color; };\nuniform Info { Light light; } info;\nout vec4 c;\nvoid main() { c = info.light.color; }\n";
    let src = Sources::new("struct-member", &[("a.frag", nested)]);
    let e = src.compile(&[("F", "fragment", "a.frag")]).err().unwrap();
    assert!(e.contains("is a struct"), "{e}");

    let std140 =
        "layout(std140) uniform Info { vec4 a; } info;\nout vec4 c;\nvoid main() { c = info.a; }\n";
    let src = Sources::new("std140", &[("a.frag", std140)]);
    assert!(
        src.compile(&[("F", "fragment", "a.frag")]).is_ok(),
        "std140 is what it is anyway"
    );
}

/// A manifest's other keys are passed over whatever their values, and
/// anything after its object is refused.
#[test]
fn a_manifest_s_other_keys_are_passed_over() {
    let src = Sources::new(
        "manifest-keys",
        &[("a.frag", "out vec4 c;\nvoid main() { c = vec4(1.0); }\n")],
    );
    let json = format!(
        "{{\"F\": {{\"priority\": 2, \"tags\": [\"a\", {{\"b\": null}}], \"type\": \"fragment\", \
         \"file\": \"{}/a.frag\", \"debug\": true}}}}",
        in_json(&src.0)
    );
    assert!(fl_shader::compile_bundle(&json, &[]).is_ok());
    assert!(fl_shader::compile_bundle(&format!("{json} trailing"), &[]).is_err());
}

/// A quoted include's path is the path's, `//` and all; a comment starts
/// after it.
#[test]
fn a_quoted_include_may_hold_two_slashes() {
    let src = Sources::new(
        "include-slashes",
        &[(
            "a.frag",
            "#include \"sub//b.glsl\" // b\nout vec4 c;\nvoid main() { c = vec4(K); }\n",
        )],
    );
    std::fs::create_dir_all(src.0.join("sub")).unwrap();
    std::fs::write(src.0.join("sub/b.glsl"), "const float K = 1.0;\n").unwrap();
    assert!(src.compile(&[("F", "fragment", "a.frag")]).is_ok());
}

fn defines(values: &[&str]) -> fl_shader::Defines {
    let values: Vec<String> = values.iter().map(|v| (*v).to_owned()).collect();
    fl_shader::Defines::parse(&values).unwrap()
}

/// `--define` reaches every shader of a bundle: a name alone defined
/// empty, a name and a value as the value. impellerc's own macros may be
/// named again only as they are, and a shader's own `#define` of a name
/// must agree with it.
#[test]
fn a_define_reaches_every_shader_of_a_bundle() {
    let src = Sources::new(
        "define",
        &[
            (
                "a.vert",
                "#ifndef ON\n#error ON is not defined\n#endif\n\
                 layout(location = LOC) in vec3 position;\n\
                 void main() { gl_Position = vec4(position, 1.0); }\n",
            ),
            (
                "a.frag",
                "#ifndef ON\n#error ON is not defined\n#endif\n\
                 out vec4 c;\nvoid main() { c = vec4(SCALE); }\n",
            ),
            (
                "b.frag",
                "#define SCALE 0.5\nout vec4 c;\nvoid main() { c = vec4(SCALE); }\n",
            ),
        ],
    );
    let includes = [src.0.clone()];
    let compile = |entries: &[(&str, &str, &str)], d: &[&str]| {
        fl_shader::compile_bundle_with(&src.manifest(entries), &includes, &defines(d))
            .map(|out| bundle::read(&out.bundle).unwrap())
            .map_err(|e| e.0)
    };
    let both = [("V", "vertex", "a.vert"), ("F", "fragment", "a.frag")];
    let given = ["ON", "LOC 3", "SCALE 0.5"];

    let stages = compile(&both, &given).unwrap();
    assert_eq!(one(&stages, "V").inputs[0].location, 3);
    assert!(compile(&both, &["LOC 3", "SCALE 0.5"]).is_err());
    assert!(compile(&both, &["ON", "SCALE 0.5"]).is_err());

    let mine = [&given[..], &["IMPELLER_DEVICE", "IMPELLER_TARGET_VULKAN"]].concat();
    assert!(compile(&both, &mine).is_ok());
    assert!(compile(&both, &[&given[..], &["IMPELLER_TARGET_METAL"]].concat()).is_ok());
    for again in [
        "IMPELLER_DEVICE 1",
        "IMPELLER_TARGET_VULKAN 1",
        "IMPELLER_TARGET_METAL 1",
        "IMPELLER_TARGET_OPENGLES 1",
    ] {
        let e = compile(&both, &[&given[..], &[again]].concat()).unwrap_err();
        assert!(e.contains("Macro redefined"), "{again}: {e}");
    }

    let own = [("F", "fragment", "b.frag")];
    assert!(compile(&own, &["SCALE 0.5"]).is_ok());
    assert!(compile(&own, &["SCALE 1.0"]).is_err());
}

/// A bundle's stage is not a runtime stage: `IMPELLER_GRAPHICS_BACKEND` is
/// not defined, so Flutter's runtime-effect header refuses it, as it does
/// in impellerc.
#[test]
fn a_bundle_is_no_runtime_effect() {
    let src = Sources::new(
        "runtime-effect",
        &[
            (
                "a.frag",
                "#include <flutter/runtime_effect.glsl>\nout vec4 c;\n\
                 void main() { c = vec4(FlutterFragCoord(), 0.0, 1.0); }\n",
            ),
            (
                "b.frag",
                "#ifdef IMPELLER_GRAPHICS_BACKEND\n#error a runtime stage's\n#endif\n\
                 #if !defined(IMPELLER_DEVICE) || !defined(IMPELLER_TARGET_VULKAN)\n\
                 #error not impellerc's\n#endif\nout vec4 c;\nvoid main() { c = vec4(1.0); }\n",
            ),
        ],
    );
    let includes = [
        src.0.clone(),
        Path::new(env!("CARGO_MANIFEST_DIR")).join("shader_lib"),
    ];
    let compile = |file: &str| {
        fl_shader::compile_bundle(&src.manifest(&[("F", "fragment", file)]), &includes)
    };
    assert!(compile("a.frag").is_err());
    let b = compile("b.frag");
    assert!(b.is_ok(), "{b:?}");
}

/// The command line hands `--define` on, and refuses one impellerc would
/// read as defining nothing.
#[test]
fn the_command_line_takes_define() {
    let src = Sources::new(
        "cli-define",
        &[("a.frag", "out vec4 c;\nvoid main() { c = vec4(SCALE); }\n")],
    );
    let out = src.0.join("a.shaderbundle");
    let run = |define: &str| {
        std::process::Command::new(env!("CARGO_BIN_EXE_fl-shader"))
            .arg(format!("--sl={}", out.display()))
            .arg(format!(
                "--shader-bundle={}",
                src.manifest(&[("F", "fragment", "a.frag")])
            ))
            .arg(define)
            .output()
            .unwrap()
    };
    let ok = run("--define=SCALE 0.5");
    assert!(ok.status.success(), "{ok:?}");
    assert!(ok.stderr.is_empty());
    let refused = run("--define=SCALE=0.5");
    assert!(!refused.status.success());
    let e = String::from_utf8_lossy(&refused.stderr);
    assert!(e.contains("--define=SCALE 0.5"), "{e}");
}
