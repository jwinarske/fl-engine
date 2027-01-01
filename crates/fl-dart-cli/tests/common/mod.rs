//! Harness shared by the L2 and soak suites. See `run.rs` for the
//! environment both read.

// Each suite uses part of this; the rest would warn as dead in that crate.
#![allow(dead_code, clippy::unwrap_used, clippy::panic)]

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::Mutex;

pub fn dart() -> PathBuf {
    let p = std::env::var_os("FL_DART_SDK_BIN")
        .expect("FL_DART_SDK_BIN must name the pinned SDK's `dart` executable");
    PathBuf::from(p)
}

pub fn out_dir() -> PathBuf {
    let d = Path::new(env!("CARGO_TARGET_TMPDIR")).join("dart");
    std::fs::create_dir_all(&d).unwrap();
    d
}

/// `dart compile --target-arch` for the architecture under test. Kernel is
/// architecture-independent; only AOT snapshots need it.
pub const DART_TARGET_ARCH: Option<&str> = if cfg!(target_arch = "aarch64") {
    Some("arm64")
} else if cfg!(target_arch = "riscv64") {
    Some("riscv64")
} else {
    None
};

/// `dart compile --target-os` for the OS under test, beside the architecture
/// above. On macOS the SDK writes a Mach-O dylib, which dyld opens; for Linux
/// an ELF shared object. Naming Linux on a Mac asked for ELF, which dyld
/// refuses ("slice is not valid mach-o file"). On Windows it writes ELF,
/// which fl-dart maps with the SDK's ELF loader.
pub const DART_TARGET_OS: &str = if cfg!(target_os = "macos") {
    "macos"
} else if cfg!(windows) {
    "windows"
} else {
    "linux"
};

/// Compiled programs, by name and kind. Tests run in parallel and several
/// compile the same program: without this they raced to write one output file,
/// and a test could read it half written.
static COMPILED: Mutex<Option<HashMap<(String, String), PathBuf>>> = Mutex::new(None);

pub fn compile(name: &str, kind: &str) -> PathBuf {
    let mut cache = COMPILED.lock().unwrap_or_else(|e| e.into_inner());
    let key = (name.to_owned(), kind.to_owned());
    if let Some(p) = cache.get_or_insert_with(HashMap::new).get(&key) {
        return p.clone();
    }
    let src = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/dart")
        .join(format!("{name}.dart"));
    let ext = if kind == "kernel" { "dill" } else { "aot" };
    let out = out_dir().join(format!("{name}.{ext}"));
    // A new file, not one written over: macOS keeps a signed Mach-O's
    // signature with its file, and one rewritten in place can be killed
    // when it is next mapped, re-signed or not.
    remove_stale(&out);
    let mut cmd = Command::new(dart());
    cmd.args(["compile", kind]);
    if let (Some(arch), "aot-snapshot") = (DART_TARGET_ARCH, kind) {
        cmd.args(["--target-os", DART_TARGET_OS, "--target-arch", arch]);
    }
    let st = cmd.arg(&src).arg("-o").arg(&out).output().unwrap();
    assert!(
        st.status.success(),
        "dart compile {kind} {name}: {}\nstdout: {}\nstderr: {}",
        st.status,
        String::from_utf8_lossy(&st.stdout),
        String::from_utf8_lossy(&st.stderr)
    );
    cache
        .get_or_insert_with(HashMap::new)
        .insert(key, out.clone());
    out
}

/// `fl-dart`, wrapped in `FL_DART_TEST_RUNNER` when a cross lane sets it.
pub fn fl_dart_cmd() -> Command {
    let mut c = fl_dart_bare();
    // What a run does when the machine is short of memory is not what a
    // test is of: a trimmed glyph cache is written whole again, and a
    // collection comes when no test asked. `--low-memory` says it for a test.
    c.env("FL_MEMORY_PRESSURE", "off");
    c
}

fn fl_dart_bare() -> Command {
    let bin = env!("CARGO_BIN_EXE_fl-dart");
    match std::env::var("FL_DART_TEST_RUNNER") {
        Ok(r) if !r.trim().is_empty() => {
            let mut parts = r.split_whitespace();
            let mut c = Command::new(parts.next().unwrap());
            c.args(parts).arg(bin);
            c
        }
        _ => Command::new(bin),
    }
}

/// Runs `fl-dart`. Under a cross runner, one rerun when qemu-user itself
/// crashed: "QEMU internal SIGSEGV" is a fault in the emulator's own code
/// (seen once in the racing-posts test on aarch64, addr=0x20, with the same
/// commit green before and after), which qemu-user is prone to when a guest
/// starts and ends many threads at once. A fault in fl-dart is a guest signal
/// and never carries that text, and a second emulator crash fails the test.
pub fn fl_dart(args: &[&std::ffi::OsStr]) -> Output {
    fl_dart_in(None, args)
}

/// [`fl_dart`] run in `dir`, for a program named relative to it; the
/// test's own directory with none. The rerun is the same.
pub fn fl_dart_in(dir: Option<&std::path::Path>, args: &[&std::ffi::OsStr]) -> Output {
    let run = || {
        let mut c = fl_dart_cmd();
        if let Some(dir) = dir {
            c.current_dir(dir);
        }
        c.args(args).output().unwrap()
    };
    let o = run();
    let emulator_crashed = std::env::var_os("FL_DART_TEST_RUNNER").is_some()
        && String::from_utf8_lossy(&o.stderr).contains("QEMU internal SIGSEGV");
    let o = if emulator_crashed {
        eprintln!(
            "qemu crashed in its own code, running once more: {}",
            String::from_utf8_lossy(&o.stderr).trim()
        );
        run()
    } else {
        o
    };
    assert_natives_resolved(&o);
    o
}

/// dart:ui natives an app in these lanes is known to call that fl-engine
/// does not have yet, each with what adds it. Any other a run reports fails
/// it: an app that reaches a native fl-engine lacks gets an exception the
/// framework reports and then carries on past, so the run would otherwise
/// pass with part of its frame missing.
pub const KNOWN_UNRESOLVED: &[(&str, &str)] = &[];

/// The dart:ui natives `fl-dart` reported that a run called and fl-engine
/// does not have: its `fl-dart: unresolved dart:ui natives:` line.
pub fn unresolved(o: &Output) -> Vec<String> {
    String::from_utf8_lossy(&o.stderr)
        .lines()
        .find_map(|l| l.strip_prefix("fl-dart: unresolved dart:ui natives: "))
        .map(|l| l.split(',').map(str::to_owned).collect())
        .unwrap_or_default()
}

/// Fails on a native in [`unresolved`] that [`KNOWN_UNRESOLVED`] does not
/// list.
pub fn assert_natives_resolved(o: &Output) {
    let unknown: Vec<String> = unresolved(o)
        .into_iter()
        .filter(|n| !KNOWN_UNRESOLVED.iter().any(|(k, _)| k == n))
        .collect();
    assert!(
        unknown.is_empty(),
        "the app called dart:ui natives fl-engine does not have: {}\n{}",
        unknown.join(", "),
        String::from_utf8_lossy(&o.stderr)
    );
}

#[cfg(feature = "aot")]
pub const MODE: (&str, &str) = ("aot-snapshot", "run-aot");
#[cfg(feature = "jit")]
pub const MODE: (&str, &str) = ("kernel", "run");

/// The repository root.
pub fn repo() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../..")
}

/// Where output nobody reads goes: `--png` to it is drawn and dropped.
pub const NULL_DEVICE: &str = if cfg!(windows) { "NUL" } else { "/dev/null" };

/// Builds `apps/<name>` once per test process, as this build of fl-dart
/// runs it (AOT `libapp.so`, JIT kernel): tests run in parallel, and two
/// builds of one app would write the same file at once.
pub fn build_app(name: &str) -> PathBuf {
    static BUILT: Mutex<Vec<(String, PathBuf)>> = Mutex::new(Vec::new());
    let mut built = BUILT.lock().unwrap_or_else(|e| e.into_inner());
    if let Some((_, so)) = built.iter().find(|(n, _)| n == name) {
        return so.clone();
    }
    // build.sh names its output for the app's last directory: two apps of
    // one such name would write the same files.
    let stem = |n: &str| Path::new(n).file_name().map(ToOwned::to_owned);
    if let Some((other, _)) = built.iter().find(|(n, _)| stem(n) == stem(name)) {
        panic!("apps {other} and {name} build to the same files");
    }
    let so = build_app_now(name);
    built.push((name.to_owned(), so.clone()));
    so
}

/// Git for Windows's bash, which build.sh is written for: `FL_BASH`, or the
/// one beside the git on PATH (`<git>/<mingw64 or clangarm64>/libexec/
/// git-core`, its bash in `<git>/bin`). Not a bare `bash`, which Windows
/// finds in System32 first, WSL's.
fn git_bash() -> PathBuf {
    if let Some(bash) = std::env::var_os("FL_BASH") {
        return PathBuf::from(bash);
    }
    let exec = Command::new("git")
        .arg("--exec-path")
        .output()
        .expect("git, for the Git Bash build.sh runs in");
    let exec = PathBuf::from(String::from_utf8_lossy(&exec.stdout).trim());
    let bash = exec
        .ancestors()
        .nth(3)
        .map(|git| git.join("bin").join("bash.exe"))
        .filter(|bash| bash.is_file());
    bash.unwrap_or_else(|| {
        panic!(
            "no Git Bash beside git ({}): set FL_BASH to its bash.exe",
            exec.display()
        )
    })
}

fn build_app_now(name: &str) -> PathBuf {
    // build.sh names it for the app's directory: an app in a pub workspace
    // (`gpu_hooked/gpu_hooked`) for its last part.
    let stem = Path::new(name)
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or(name);
    let file = if cfg!(feature = "jit") {
        format!("{stem}.dill")
    } else {
        format!("{stem}.so")
    };
    let out = out_dir().join("apps");
    let st = build_sh(&repo().join("apps").join(name), &out);
    assert!(
        st.status.success(),
        "building {name}: {}\nstdout: {}\nstderr: {}",
        st.status,
        String::from_utf8_lossy(&st.stdout),
        String::from_utf8_lossy(&st.stderr)
    );
    out.join(file)
}

/// `tools/flutter-app/build.sh` run on the app at `app`, for what this build
/// of fl-dart runs: AOT, libapp.so; JIT, kernel. One at a time in a test
/// process: the builds share the SDK copy and pub's cache.
pub fn build_sh(app: &Path, out: &Path) -> Output {
    static BUILDING: Mutex<()> = Mutex::new(());
    let _one = BUILDING.lock().unwrap_or_else(|e| e.into_inner());
    let flutter = std::env::var_os("FLUTTER_ROOT")
        .expect("FLUTTER_ROOT must name the pinned Flutter release");
    let script = repo().join("tools/flutter-app/build.sh");
    // On Windows through Git Bash, for this fl-dart's architecture, which
    // may not be the machine's.
    let mut command = if cfg!(windows) {
        let mut bash = Command::new(git_bash());
        bash.arg(script);
        bash.env(
            "FL_APP_ARCH",
            if cfg!(target_arch = "aarch64") {
                "arm64"
            } else {
                "x64"
            },
        );
        bash
    } else {
        Command::new(script)
    };
    command.arg(&flutter).arg(app).arg(out);
    if cfg!(feature = "jit") {
        command.arg("kernel");
    }
    command.output().unwrap()
}

/// Removes a file a test is about to write, so that the write makes a new
/// one. A file that is not there is what is wanted.
pub fn remove_stale(path: &Path) {
    match std::fs::remove_file(path) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => panic!("remove {}: {e}", path.display()),
    }
}
