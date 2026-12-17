//! L2: real programs through the real binary.
//!
//! Each test compiles a program from `tests/dart` with the pinned SDK's own
//! `dart` tool and runs `fl-dart` on it. The SDK is found through
//! `FL_DART_SDK_BIN` (the `dart` executable). It is required, not optional: a
//! lane where it is missing fails here, rather than reporting a pass for
//! tests that never ran.
//!
//! Cross lanes run this suite for another architecture under qemu. Cargo's
//! `CARGO_TARGET_<TRIPLE>_RUNNER` runs the test binary there, and
//! `FL_DART_TEST_RUNNER` (the same command, e.g. `qemu-aarch64 -L
//! /usr/aarch64-linux-gnu`) runs `fl-dart`, which cargo does not wrap. AOT
//! programs are compiled for the architecture this binary was built for;
//! `dart` itself still runs on the host.

// Test support, not library code: a failed setup step should stop the test.
#![allow(clippy::unwrap_used, clippy::panic)]

mod common;

use common::{compile, fl_dart, out_dir, remove_stale, MODE};
use std::process::Output;

fn run(name: &str, extra: &[&str]) -> Output {
    let prog = compile(name, MODE.0);
    let mut args: Vec<&std::ffi::OsStr> = vec![MODE.1.as_ref(), prog.as_os_str()];
    args.extend(extra.iter().map(|s| std::ffi::OsStr::new(*s)));
    fl_dart(&args)
}

fn stdout(o: &Output) -> String {
    String::from_utf8_lossy(&o.stdout).into_owned()
}

#[test]
fn hello_world_reaches_the_rust_sink_and_exits_zero() {
    let o = run("hello", &[]);
    assert!(o.status.success(), "{o:?}");
    assert_eq!(stdout(&o), "Hello World\n");
}

#[test]
fn run_loop_drains_microtasks_timers_and_futures() {
    let o = run("loop", &["a", "b"]);
    assert!(o.status.success(), "{o:?}");
    assert_eq!(stdout(&o), "main\nmicrotask\nfuture\nargs=a,b\ntimer\n");
}

/// The SDK's `gen_snapshot` compiles `Timeline` for a VM with a timeline.
/// Linux's release VM has none, and its stream reads as off (#227);
/// elsewhere nothing records.
#[test]
fn timeline_calls_do_nothing() {
    let o = run("timeline", &[]);
    assert!(o.status.success(), "{o:?}");
    assert_eq!(stdout(&o), "timeline=42\n");
}

/// `Isolate.run` and `Isolate.spawn` make isolates in the program's group,
/// set up as its root is; `Uri.base` is the working directory, given to
/// dart:core as the engine gives it. A new group (`spawnUri`) is refused.
#[test]
fn spawned_isolates_run_and_uri_base_is_the_working_directory() {
    let o = run("isolates", &[]);
    assert!(o.status.success(), "{o:?}");
    assert_eq!(
        stdout(&o),
        "base=true\n\
         run=42\n\
         printed from a spawned isolate\n\
         spawn=spawned\n\
         error=thrown in a spawned isolate\n\
         spawnUri refused\n"
    );
}

#[test]
fn unhandled_exception_carries_the_dart_stack_trace() {
    let o = run("throws", &[]);
    assert_eq!(o.status.code(), Some(255), "{o:?}");
    let err = String::from_utf8_lossy(&o.stderr);
    assert!(
        err.contains("unhandled exception: Bad state: thrown on purpose"),
        "{err}"
    );
    assert!(
        err.contains("inner"),
        "stack trace names the throwing function: {err}"
    );
}

#[test]
fn ffi_crossings_both_directions() {
    let o = run("ffi", &[]);
    assert!(o.status.success(), "{o:?}");
    assert_eq!(stdout(&o), "add=42\nlen=11\nport=from rust,7\n");
}

#[test]
fn snapshot_from_another_sdk_is_named_as_a_version_mismatch() {
    // A copy of a good program with its producer's hash overwritten: the
    // same bytes another SDK would have written, minus the need for one.
    let good = compile("hello", MODE.0);
    let mut bytes = std::fs::read(&good).unwrap();
    let hash = if cfg!(feature = "jit") {
        fl_dart_vm::sys::DART_SDK_REVISION.as_bytes()[..10].to_vec()
    } else {
        fl_dart_vm::sys::DART_SNAPSHOT_HASH.as_bytes().to_vec()
    };
    let at = bytes
        .windows(hash.len())
        .position(|w| w == hash.as_slice())
        .expect("producer hash in header");
    bytes[at..at + hash.len()].fill(b'f');
    let bad = out_dir().join(format!(
        "mismatch.{}",
        if cfg!(feature = "jit") { "dill" } else { "aot" }
    ));
    remove_stale(&bad);
    std::fs::write(&bad, &bytes).unwrap();
    // On macOS the snapshot is a code-signed Mach-O dylib, and the kernel
    // kills a process that maps a page whose signature no longer matches:
    // SIGKILL, with nothing said. A snapshot another SDK wrote is signed as
    // its own, so the edited copy is signed again, ad hoc as the SDK signs.
    if cfg!(target_os = "macos") {
        let st = std::process::Command::new("codesign")
            .args(["--force", "--sign", "-"])
            .arg(&bad)
            .status()
            .unwrap();
        assert!(st.success(), "codesign {}", bad.display());
    }

    let o = fl_dart(&[MODE.1.as_ref(), bad.as_os_str()]);
    assert_eq!(o.status.code(), Some(254), "{o:?}");
    let err = String::from_utf8_lossy(&o.stderr);
    assert!(err.contains("snapshot version mismatch"), "{err}");
    assert!(err.contains("ffffffffff"), "names what it found: {err}");
}

#[test]
fn program_named_relative_to_the_working_directory() {
    // `fl-dart run-aot hello.aot`, as the README has it: a bare file name,
    // resolved against the current directory. dlopen alone searches the
    // loader path for such a name and does not find it.
    let prog = compile("hello", MODE.0);
    let dir = prog.parent().unwrap();
    let name = prog.file_name().unwrap();
    let o = common::fl_dart_in(Some(dir), &[MODE.1.as_ref(), name]);
    assert!(o.status.success(), "{o:?}");
    assert_eq!(stdout(&o), "Hello World\n");
}

#[test]
fn missing_program_is_named() {
    let o = fl_dart(&[MODE.1.as_ref(), "no-such-program".as_ref()]);
    assert_eq!(o.status.code(), Some(255), "{o:?}");
    let err = String::from_utf8_lossy(&o.stderr);
    assert!(err.contains("no-such-program"), "{err}");
}

#[test]
fn main_taking_args_runs_with_none() {
    // `main(List<String> args)` with no arguments gets an empty list, not
    // null, which its parameter type would refuse.
    let o = run("loop", &[]);
    assert!(o.status.success(), "{o:?}");
    assert!(stdout(&o).contains("args=\n"), "{}", stdout(&o));
}

#[test]
fn racing_posts_all_arrive_in_order() {
    let o = run("burst", &[]);
    assert!(o.status.success(), "{o:?}");
    assert_eq!(stdout(&o), "burst=8000 ok\n");
}

/// `DynamicLibrary.open` by a bare name on Windows: the loader looks beside
/// the executable first, which is where a stock Windows bundle keeps its
/// plugins' and its code assets' libraries, beside the runner. So fl-dart
/// copied into a directory opens a library there by its name alone, as
/// Linux's RUNPATH finds one in a bundle's `lib` (build.rs), and the
/// build's own fl-dart, run from elsewhere, does not. The library is a
/// system one under a name nothing else has, so no compiler is needed and
/// only its place can have found it.
#[cfg(windows)]
#[test]
fn a_library_beside_the_executable_is_opened_by_a_bare_name() {
    /// The directory, gone when the test ends, however it ends.
    struct Gone(std::path::PathBuf);
    impl Drop for Gone {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }
    let prog = compile("open", MODE.0);
    // Under the build's own directory, not the system's for temporary
    // files: a machine may refuse to run a program from there.
    let dir = common::out_dir().join(format!("open-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let _gone = Gone(dir.clone());
    let name = format!("fl_dart_open_{}.dll", std::process::id());
    let system = std::path::PathBuf::from(std::env::var_os("SystemRoot").unwrap())
        .join("System32")
        .join("version.dll");
    std::fs::copy(&system, dir.join(&name)).unwrap();
    let runner = dir.join("fl-dart.exe");
    std::fs::copy(env!("CARGO_BIN_EXE_fl-dart"), &runner).unwrap();
    let symbol = "GetFileVersionInfoSizeW";
    let open = |exe: &std::path::Path, library: &std::ffi::OsStr| {
        let o = std::process::Command::new(exe)
            .arg(MODE.1)
            .arg(&prog)
            .arg(library)
            .arg(symbol)
            .output()
            .unwrap();
        assert!(o.status.success(), "{o:?}");
        stdout(&o)
    };
    let found = format!("found, {symbol}: true\n");
    let built = std::path::Path::new(env!("CARGO_BIN_EXE_fl-dart"));
    // Not beside the build's fl-dart, nor where the tests run.
    assert_eq!(open(built, name.as_ref()), "not found\n");
    // By its path it is opened from anywhere.
    assert_eq!(open(built, dir.join(&name).as_os_str()), found);
    // And by its name from beside it.
    assert_eq!(open(&runner, name.as_ref()), found);
}

#[cfg(feature = "aot")]
#[test]
fn run_app_refuses_a_program_without_dart_ui() {
    let prog = compile("hello", MODE.0);
    let o = fl_dart(&["run-app".as_ref(), prog.as_os_str()]);
    assert_eq!(o.status.code(), Some(255), "{o:?}");
    let err = String::from_utf8_lossy(&o.stderr);
    assert!(err.contains("dart:ui"), "names what is missing: {err}");
}

/// A TLS connection on the VM without secure sockets is refused, and the
/// plain socket it had opened is closed: the program's own server sees that,
/// and the program ends. With the SDK's stubs as they come the socket stayed
/// open and this never returned (tools/dart-prebuilt/patches).
#[cfg(feature = "no-secure-sockets")]
#[test]
fn a_refused_tls_connection_closes_its_socket() {
    let o = run("notls", &[]);
    assert!(o.status.success(), "{o:?}");
    let no = "Secure Sockets unsupported on this platform";
    assert_eq!(
        stdout(&o),
        format!("socket: {no}\nsocket: closed\nhttps: {no}\nhttps: closed\ncontext: {no}\ndone\n")
    );
}
