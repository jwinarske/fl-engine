//! `fl-shader`, installed as `impellerc` where the flutter tool runs it:
//!
//! ```text
//! impellerc --sksl --runtime-stage-gles --runtime-stage-gles3 --runtime-stage-vulkan \
//!   --iplr --sl=<out> --spirv=<out>.spirv --input=<shader.frag> --input-type=frag \
//!   --include=<shader dir> --include=<impellerc dir>/shader_lib [--depfile=<d>]
//! ```
//!
//! And for a Flutter GPU shader bundle, as a build hook runs it
//! (`flutter_gpu_shaders`, flutter_scene's):
//!
//! ```text
//! impellerc --sl=<out.shaderbundle> --shader-bundle=<manifest JSON> \
//!   [--include=<dir>]... [--depfile=<d>] [--gles-language-version=<n>]
//! ```
//!
//! Either takes `--define=<name>` or `--define=<name> <value>`, any number,
//! as impellerc takes them ([`fl_shader::Defines`]). No caller seen passes
//! one.
//!
//! Only the Vulkan stage is written. The other targets are accepted and left
//! out, since fl-engine reads the Vulkan stage on every backend. A build for
//! macOS asks for `--runtime-stage-metal` alone: fl-engine draws with Vulkan
//! there too, so it is given the Vulkan stage, and a bundle made on a Mac
//! has it as its Metal stage as well ([`fl_shader::compile_bundle`]). A flag it
//! does not know is an error naming it, so a flutter tool that starts
//! passing another fails here rather than compiling something different.
//! stderr stays empty unless there is a warning: the flutter tool shows
//! anything there in a "Shader Warning" box.

use std::path::{Path, PathBuf};
use std::process::ExitCode;

#[derive(Default)]
struct Args {
    vulkan: bool,
    iplr: bool,
    sl: Option<PathBuf>,
    spirv: Option<PathBuf>,
    input: Option<PathBuf>,
    input_type: Option<String>,
    includes: Vec<PathBuf>,
    depfile: Option<PathBuf>,
    defines: Vec<String>,
}

const USAGE: &str = "usage: fl-shader --runtime-stage-vulkan --iplr --sl=<out.iplr> \
--spirv=<out.spirv> --input=<shader.frag> --input-type=frag [--include=<dir>]... \
[--depfile=<out.d>] [--define=<name>[ <value>]]... [--sksl] [--runtime-stage-gles] \
[--runtime-stage-gles3]";

fn parse(args: impl Iterator<Item = String>) -> Result<Args, String> {
    let mut a = Args::default();
    for arg in args {
        let (flag, value) = match arg.split_once('=') {
            Some((f, v)) => (f, Some(v)),
            None => (arg.as_str(), None),
        };
        let path = || {
            value
                .filter(|v| !v.is_empty())
                .map(PathBuf::from)
                .ok_or_else(|| format!("{flag} needs a value: {flag}=<path>"))
        };
        match flag {
            // Metal is what a build for macOS asks for, where fl-engine draws
            // with Vulkan as everywhere.
            "--runtime-stage-vulkan" | "--runtime-stage-metal" => a.vulkan = true,
            // Stages fl-engine does not read.
            "--sksl" | "--runtime-stage-gles" | "--runtime-stage-gles3" => {}
            "--iplr" => a.iplr = true,
            "--sl" => a.sl = Some(path()?),
            "--spirv" => a.spirv = Some(path()?),
            "--input" => a.input = Some(path()?),
            "--input-type" => a.input_type = value.map(str::to_owned),
            "--include" => a.includes.push(path()?),
            "--depfile" => a.depfile = Some(path()?),
            "--define" => a.defines.push(value.unwrap_or_default().to_owned()),
            _ => {
                return Err(format!(
                    "unknown flag {flag}; fl-shader takes the flags `flutter build` passes \
                     impellerc for Linux and macOS"
                ))
            }
        }
    }
    if !a.vulkan {
        return Err("fl-shader writes only the Vulkan runtime stage: pass \
                    --runtime-stage-vulkan"
            .to_owned());
    }
    if !a.iplr {
        return Err("fl-shader writes only IPLR: pass --iplr".to_owned());
    }
    if a.input_type.as_deref() != Some("frag") {
        return Err("fl-shader compiles fragment shaders only: pass --input-type=frag".to_owned());
    }
    for (name, v) in [
        ("--sl", &a.sl),
        ("--spirv", &a.spirv),
        ("--input", &a.input),
    ] {
        if v.is_none() {
            return Err(format!("{name} is missing"));
        }
    }
    Ok(a)
}

/// Writes `bytes` to `path` through a file beside it, so a reader never
/// sees half of it, readable by all as impellerc leaves its output.
fn write(path: &Path, bytes: &[u8]) -> Result<(), String> {
    let mut part = path.as_os_str().to_owned();
    part.push(format!(".part{}", std::process::id()));
    let part = PathBuf::from(part);
    let fail = |e: std::io::Error| format!("could not write {}: {e}", path.display());
    std::fs::write(&part, bytes).map_err(fail)?;
    // impellerc leaves its output readable by all; match that where the platform
    // has Unix permission bits. Windows has no equivalent and leaves the file
    // readable by default.
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&part, std::fs::Permissions::from_mode(0o644)).map_err(fail)?;
    }
    std::fs::rename(&part, path).map_err(fail)
}

fn run(a: &Args) -> Result<Vec<String>, String> {
    let (Some(input), Some(sl), Some(spirv)) = (&a.input, &a.sl, &a.spirv) else {
        return Err(USAGE.to_owned());
    };
    let defines = fl_shader::Defines::parse(&a.defines).map_err(|e| e.0)?;
    let out = fl_shader::compile_with(input, &a.includes, &defines).map_err(|e| e.0)?;
    write(sl, &out.iplr)?;
    write(spirv, &out.spirv)?;
    if let Some(depfile) = &a.depfile {
        // impellerc's: the output, then each include and the input.
        let mut deps = out.included.clone();
        deps.push(input.display().to_string());
        let line = format!("{}: {}\n", sl.display(), deps.join(" "));
        write(depfile, line.as_bytes())?;
    }
    Ok(out.warnings)
}

/// A shader bundle's run.
#[derive(Default)]
struct BundleArgs {
    sl: Option<PathBuf>,
    manifest: Option<String>,
    includes: Vec<PathBuf>,
    depfile: Option<PathBuf>,
    defines: Vec<String>,
}

/// Whether this is a shader bundle's run.
fn is_bundle_run(args: &[String]) -> bool {
    args.iter()
        .any(|a| a == "--shader-bundle" || a.starts_with("--shader-bundle="))
}

fn parse_bundle(args: impl Iterator<Item = String>) -> Result<BundleArgs, String> {
    let mut a = BundleArgs::default();
    for arg in args {
        let (flag, value) = match arg.split_once('=') {
            Some((f, v)) => (f, Some(v)),
            None => (arg.as_str(), None),
        };
        let path = || {
            value
                .filter(|v| !v.is_empty())
                .map(PathBuf::from)
                .ok_or_else(|| format!("{flag} needs a value: {flag}=<path>"))
        };
        match flag {
            "--sl" => a.sl = Some(path()?),
            "--shader-bundle" => {
                a.manifest = Some(
                    value
                        .ok_or("--shader-bundle needs the manifest: --shader-bundle=<JSON>")?
                        .to_owned(),
                )
            }
            "--include" => a.includes.push(path()?),
            "--depfile" => a.depfile = Some(path()?),
            "--define" => a.defines.push(value.unwrap_or_default().to_owned()),
            // The GLES stage's, which is not written; and impellerc's own
            // help says it ignores --spirv for a bundle.
            "--gles-language-version" | "--spirv" => {}
            _ => {
                return Err(format!(
                    "unknown flag {flag} for a shader bundle; fl-shader takes the flags a \
                     build hook passes impellerc"
                ))
            }
        }
    }
    if a.sl.is_none() {
        return Err("--sl is missing".to_owned());
    }
    Ok(a)
}

fn run_bundle(a: &BundleArgs) -> Result<(), String> {
    let (Some(sl), Some(manifest)) = (&a.sl, &a.manifest) else {
        return Err(BUNDLE_USAGE.to_owned());
    };
    let defines = fl_shader::Defines::parse(&a.defines).map_err(|e| e.0)?;
    let out = fl_shader::compile_bundle_with(manifest, &a.includes, &defines).map_err(|e| e.0)?;
    write(sl, &out.bundle)?;
    if let Some(depfile) = &a.depfile {
        let line = format!("{}: {}\n", sl.display(), out.included.join(" "));
        write(depfile, line.as_bytes())?;
    }
    Ok(())
}

const BUNDLE_USAGE: &str = "usage: fl-shader --sl=<out.shaderbundle> --shader-bundle=<JSON> \
[--include=<dir>]... [--depfile=<out.d>] [--define=<name>[ <value>]]... \
[--gles-language-version=<n>]";

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if is_bundle_run(&args) && !args.iter().any(|a| a == "--help") {
        let result = parse_bundle(args.into_iter()).and_then(|a| run_bundle(&a));
        return match result {
            Ok(()) => ExitCode::SUCCESS,
            Err(e) => {
                eprintln!("fl-shader: {e}");
                ExitCode::FAILURE
            }
        };
    }
    if args.iter().any(|a| a == "--help") {
        println!("{USAGE}\n{BUNDLE_USAGE}");
        return ExitCode::SUCCESS;
    }
    let parsed = match parse(args.into_iter()) {
        Ok(a) => a,
        Err(e) => {
            eprintln!("fl-shader: {e}\n{USAGE}");
            return ExitCode::FAILURE;
        }
    };
    match run(&parsed) {
        Ok(warnings) => {
            for w in warnings {
                eprintln!("{w}");
            }
            ExitCode::SUCCESS
        }
        Err(e) => {
            eprintln!("{e}");
            ExitCode::FAILURE
        }
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use super::*;

    fn args(s: &str) -> Result<Args, String> {
        parse(s.split_whitespace().map(str::to_owned))
    }

    #[test]
    fn the_flags_flutter_build_passes_are_taken() {
        let a = args(
            "--sksl --runtime-stage-gles --runtime-stage-gles3 --runtime-stage-vulkan --iplr \
             --sl=out/a.frag --spirv=out/a.frag.spirv --input=shaders/a.frag --input-type=frag \
             --include=shaders --include=lib/shader_lib --depfile=out/a.d",
        )
        .unwrap();
        assert_eq!(a.includes.len(), 2);
        assert_eq!(a.depfile.as_deref(), Some(Path::new("out/a.d")));
    }

    /// As `flutter build` runs it for macOS, which names no Vulkan stage.
    #[test]
    fn a_build_for_macos_is_given_the_vulkan_stage() {
        let a = args(
            "--sksl --runtime-stage-metal --iplr --sl=out/a.frag --spirv=out/a.frag.spirv \
             --input=shaders/a.frag --input-type=frag --include=shaders",
        )
        .unwrap();
        assert!(a.vulkan);
    }

    #[test]
    fn define_is_taken_by_both_kinds_of_run() {
        let a = parse(
            [
                "--runtime-stage-vulkan",
                "--iplr",
                "--sl=a",
                "--spirv=b",
                "--input=c",
                "--input-type=frag",
                "--define=A",
                "--define=B 2",
            ]
            .map(str::to_owned)
            .into_iter(),
        )
        .unwrap();
        assert_eq!(a.defines, ["A", "B 2"]);
        let b = parse_bundle(
            ["--sl=a", "--shader-bundle={}", "--define=C=1", "--define"]
                .map(str::to_owned)
                .into_iter(),
        )
        .unwrap();
        // Read as given; `Defines::parse` refuses both.
        assert_eq!(b.defines, ["C=1", ""]);
    }

    #[test]
    fn an_unknown_flag_is_named() {
        let e = args("--runtime-stage-vulkan --iplr --json").err().unwrap();
        assert!(e.contains("--json"), "{e}");
    }

    #[test]
    fn a_build_without_the_vulkan_stage_is_refused() {
        let e = args("--sksl --iplr --sl=a --spirv=b --input=c --input-type=frag")
            .err()
            .unwrap();
        assert!(e.contains("--runtime-stage-vulkan"), "{e}");
    }
}
