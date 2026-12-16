//! `#include` as glslang reaches it: only in a branch taken, after what the
//! includes before it define, and never in a comment (#196). Checked in a
//! `FragmentProgram`'s run and in a bundle's, which define different
//! macros.

#![allow(clippy::unwrap_used)]

use std::path::{Path, PathBuf};

/// Files written into a directory of their own, gone when this is.
struct Dir(PathBuf);

impl Dir {
    fn new(test: &str, files: &[(&str, &str)]) -> Self {
        let dir =
            std::env::temp_dir().join(format!("fl-shader-includes-{}-{test}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        for (name, text) in files {
            std::fs::write(dir.join(name), text).unwrap();
        }
        Self(dir)
    }

    /// `file` compiled as a `FragmentProgram`'s shader and as a bundle's
    /// fragment stage, each with `defines`: the files each included, as a
    /// depfile lists them, or the error.
    fn both(&self, file: &str, defines: &[&str]) -> [Result<Vec<String>, String>; 2] {
        let values: Vec<String> = defines.iter().map(|d| (*d).to_owned()).collect();
        let defines = fl_shader::Defines::parse(&values).unwrap();
        let includes = [self.0.clone()];
        let names = |included: Vec<String>| -> Vec<String> {
            included
                .iter()
                .map(|f| {
                    Path::new(f)
                        .file_name()
                        .unwrap()
                        .to_string_lossy()
                        .into_owned()
                })
                .filter(|f| f != file)
                .collect()
        };
        let program = fl_shader::compile_with(&self.0.join(file), &includes, &defines)
            .map(|c| names(c.included))
            .map_err(|e| e.0);
        let manifest = format!(
            "{{\"F\": {{\"type\": \"fragment\", \"file\": \"{}\"}}}}",
            // With `/` between its parts: a Windows path's `\` would begin
            // an escape in a JSON string, and Windows takes `/` as well.
            self.0.join(file).display().to_string().replace('\\', "/")
        );
        let bundle = fl_shader::compile_bundle_with(&manifest, &includes, &defines)
            .map(|c| names(c.included))
            .map_err(|e| e.0);
        [program, bundle]
    }
}

impl Drop for Dir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

const MAIN: &str = "layout(location = 0) out vec4 c;\nvoid main() { c = vec4(1.0); }\n";

fn shader(head: &str) -> String {
    format!("#version 460 core\n{head}{MAIN}")
}

/// What both runs included: the program's in the order read, each time,
/// as impellerc's depfile lists them; the bundle's sorted and once each, as
/// impellerc's bundle depfile has them.
fn included(results: [Result<Vec<String>, String>; 2]) -> Vec<String> {
    let [program, bundle] = results;
    let program = program.unwrap();
    let mut once = program.clone();
    once.sort();
    once.dedup();
    assert_eq!(Ok(&once), bundle.as_ref(), "the bundle's run differs");
    program
}

fn not_found(results: [Result<Vec<String>, String>; 2], name: &str) {
    for r in results {
        let e = r.unwrap_err();
        assert!(
            e.contains("Included file not found") && e.contains(name),
            "{e}"
        );
    }
}

/// An include in a branch not taken is not looked for, nor listed.
#[test]
fn an_include_in_a_branch_not_taken_is_not_looked_for() {
    let dir = Dir::new(
        "untaken",
        &[
            (
                "a.frag",
                &shader(
                    "#ifdef NOPE\n#include \"missing.glsl\"\n#endif\n\
                     #if 0\n#include \"present.glsl\"\n#elif 1\n#include \"taken.glsl\"\n#endif\n",
                ),
            ),
            ("present.glsl", "float present_k = 1.0;\n"),
            ("taken.glsl", "float taken_k = 1.0;\n"),
        ],
    );
    assert_eq!(included(dir.both("a.frag", &[])), ["taken.glsl"]);
}

/// `--define` decides an include as it decides any branch.
#[test]
fn define_decides_an_include() {
    let dir = Dir::new(
        "define",
        &[(
            "a.frag",
            &shader("#ifdef USE_EXTRA\n#include \"missing.glsl\"\n#endif\n"),
        )],
    );
    assert_eq!(included(dir.both("a.frag", &[])), Vec::<String>::new());
    not_found(dir.both("a.frag", &["USE_EXTRA"]), "missing.glsl");
}

/// What an include defines decides the includes after it, either way.
#[test]
fn an_include_decides_the_includes_after_it() {
    let dir = Dir::new(
        "after",
        &[
            (
                "on.frag",
                &shader("#include \"config.glsl\"\n#ifdef USE_X\n#include \"x.glsl\"\n#endif\n"),
            ),
            (
                "off.frag",
                &shader(
                    "#include \"config.glsl\"\n#ifndef USE_X\n#include \"missing.glsl\"\n#endif\n",
                ),
            ),
            ("config.glsl", "#define USE_X\n"),
            ("x.glsl", "float x_k = 1.0;\n"),
        ],
    );
    assert_eq!(
        included(dir.both("on.frag", &[])),
        ["config.glsl", "x.glsl"]
    );
    assert_eq!(included(dir.both("off.frag", &[])), ["config.glsl"]);
}

/// A file named twice is read twice, its guard keeping the second out, and
/// its own includes are reached as the file's lines are.
#[test]
fn a_guarded_file_and_nested_includes_are_read_in_order() {
    let dir = Dir::new(
        "nested",
        &[
            (
                "a.frag",
                &shader("#include \"b.glsl\"\n#include \"b.glsl\"\n#include \"d.glsl\"\n"),
            ),
            (
                "b.glsl",
                "#ifndef B_GLSL\n#define B_GLSL\n#include \"c.glsl\"\nfloat b_k = c_k;\n#endif\n",
            ),
            ("c.glsl", "float c_k = 1.0;\n"),
            ("d.glsl", "float d_k = b_k;\n"),
        ],
    );
    assert_eq!(
        included(dir.both("a.frag", &[])),
        ["b.glsl", "c.glsl", "b.glsl", "d.glsl"]
    );
}

/// An include in a block comment is comment.
#[test]
fn an_include_in_a_comment_is_not_looked_for() {
    let dir = Dir::new(
        "comment",
        &[("a.frag", &shader("/*\n#include \"missing.glsl\"\n*/\n"))],
    );
    assert_eq!(included(dir.both("a.frag", &[])), Vec::<String>::new());
}

/// A malformed include is told only where it is taken, at its line.
#[test]
fn a_malformed_include_is_told_where_it_is_taken() {
    let dir = Dir::new(
        "malformed",
        &[
            (
                "untaken.frag",
                &shader("#ifdef NOPE\n#include missing.glsl\n#endif\n"),
            ),
            ("taken.frag", &shader("\n#include missing.glsl\n")),
        ],
    );
    assert_eq!(
        included(dir.both("untaken.frag", &[])),
        Vec::<String>::new()
    );
    for r in dir.both("taken.frag", &[]) {
        let e = r.unwrap_err();
        assert!(
            e.contains("taken.frag:3") && e.contains("must be followed by a header name"),
            "{e}"
        );
    }
}

/// A missing include that is taken is reported at its own file and line,
/// inside another include.
#[test]
fn a_missing_include_is_reported_where_it_is() {
    let dir = Dir::new(
        "where",
        &[
            ("a.frag", &shader("#include \"b.glsl\"\n")),
            ("b.glsl", "float b_k = 1.0;\n\n#include \"missing.glsl\"\n"),
        ],
    );
    for r in dir.both("a.frag", &[]) {
        let e = r.unwrap_err();
        assert!(e.contains("b.glsl:3"), "{e}");
    }
}

/// What follows an include's name stays where it was: a block comment it
/// opens goes on past the included file, and one it closes is closed.
#[test]
fn a_comment_after_an_include_s_name_is_kept() {
    let dir = Dir::new(
        "tail",
        &[
            (
                "opens.frag",
                &shader("#include \"a.glsl\" /* note\n more */\n"),
            ),
            (
                "untaken.frag",
                &shader("#if 0\n#include \"a.glsl\" /* note\n#endif\n */\n#endif\n"),
            ),
            (
                "closes.frag",
                &shader("/* start\n#include \"missing.glsl\" */\n"),
            ),
            ("a.glsl", "float a_k = 1.0;\n"),
        ],
    );
    assert_eq!(included(dir.both("opens.frag", &[])), ["a.glsl"]);
    assert_eq!(
        included(dir.both("untaken.frag", &[])),
        Vec::<String>::new()
    );
    assert_eq!(included(dir.both("closes.frag", &[])), Vec::<String>::new());
}

/// A shader's own identifier spelled as a marker is not taken for one.
#[test]
fn an_identifier_spelled_as_a_marker_is_the_shader_s() {
    let dir = Dir::new(
        "spelled",
        &[
            (
                "before.frag",
                &shader("float __fl_shader_include_0__ = 1.0;\n#include \"a.glsl\"\n"),
            ),
            ("alone.frag", &shader("__fl_shader_include_7__\n")),
            ("a.glsl", "float a_k = 1.0;\n"),
        ],
    );
    assert_eq!(included(dir.both("before.frag", &[])), ["a.glsl"]);
    // A stray identifier, which glslang refuses too.
    for r in dir.both("alone.frag", &[]) {
        assert!(r.is_err());
    }
}
