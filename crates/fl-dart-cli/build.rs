//! `DynamicLibrary.process()` resolves symbols with `dlsym` against the
//! running executable, which only sees the executable's own symbols if they
//! are in its dynamic symbol table. Executables do not export by default.
//! Exported are the `fl_dart_*` FFI functions, the `FlutterDesktop*`
//! C API a plugin's library calls (fl-ui's texture registrar) and
//! `package:flutter_gpu`'s `InternalFlutterGpu_*` natives, which the VM
//! finds in the process as it does in the engine (fl-ui's `gpu`), alone
//! (`--export-dynamic-symbol`, GNU ld 2.35 and lld), not every global
//! symbol as `-rdynamic` exports them: an exported symbol is a root the
//! linker's gc-sections keeps, so `-rdynamic` kept every library's public
//! functions and the data they reach: 6.8 MB of the 17.9 MB stripped
//! release binary on x86_64 (brief §9, and the §15 visibility item).
//!
//! On riscv64, linker relaxation is off. The VM's objects call through
//! `auipc`+`jalr` pairs (`R_RISCV_CALL_PLT`), which GNU ld relaxes to a
//! `jal` (±1 MiB) when the target looks near. libc++'s `operator new` sits
//! in its own `__lcxx_override` section, placed after `.text`, and GNU ld
//! 2.42 (Ubuntu 24.04) relaxed calls to it that the final layout put out of
//! `jal`'s reach: "relocation truncated to fit: R_RISCV_JAL against symbol
//! `operator new`" linking the debug test binary once fl-text took ICU4X's
//! segmenter. Unrelaxed, a call costs one instruction more; it always links.
//!
//! `RUNPATH $ORIGIN/lib`: the VM is linked into this executable, so a
//! `dlopen` it makes searches the executable's RUNPATH. In a stock Linux
//! bundle the VM is in `lib/libflutter_linux_gtk.so`, whose `RUNPATH
//! $ORIGIN` is what finds a library of the bundle's `lib/` by a bare name
//! (`DynamicLibrary.open('libfoo.so')`); fl-dart copied into a bundle's root
//! finds the same ones. RUNPATH, not RPATH: `LD_LIBRARY_PATH` still comes
//! first, and the libraries fl-dart opens do not inherit it.
//!
//! Apple's linker takes neither GNU flag, and says so (#192). There the same
//! three patterns are `-exported_symbol`s, spelled with the underscore Mach-O
//! symbols carry, and they likewise export those alone and keep them from
//! `-dead_strip`; a pattern that matches nothing is not an error. The rpath
//! is `@executable_path/lib`, dyld's `$ORIGIN`. Checked with a debug and a
//! fat-LTO stripped release build on macOS: the patterns' symbols resolve
//! through `dlsym(RTLD_DEFAULT)`, and other `#[no_mangle]` functions do not.
//!
//! MSVC's linker takes no patterns: each export is an `/EXPORT:<name>`. The
//! names are read from the sources that define them, fl-dart-cli's and
//! fl-ui's, as each `#[no_mangle]` `extern "C" fn` whose name matches a
//! pattern, so a new one is exported without a list to keep. So such a
//! function must be defined in every Windows build, not only under a feature
//! or `cfg(test)`: a name that is not defined fails the link, and a scan that
//! finds none fails the build. On Windows `DynamicLibrary.process()` looks
//! names up with `GetProcAddress` in each module's export table, which these
//! are then in.
//!
//! Windows has no RUNPATH and needs none: its loader looks for a library
//! named without a path beside the executable before anywhere else, and a
//! stock Windows bundle keeps its libraries there, beside the runner and
//! not in a `lib`. So fl-dart copied into a bundle's root finds them by a
//! bare name (`DynamicLibrary.open('foo.dll')`) with nothing set here
//! (tests/run.rs). After that it looks in the system's directories, the
//! directory the process was started in and `PATH`, as it does for the
//! stock runner. `fl-dart run-app` given a bundle also loads each of its
//! plugins' libraries, in `lib/plugins/`, by its whole path first
//! (`load_libraries_in`), and a bare name is found among those loaded.

// A build script is not a library: a failed scan should stop the build, and
// does, with the message the panic carries.
#![allow(clippy::panic)]

use std::path::{Path, PathBuf};

fn main() {
    const EXPORTS: [&str; 3] = ["fl_dart_*", "FlutterDesktop*", "InternalFlutterGpu_*"];
    if std::env::var("CARGO_CFG_TARGET_ENV").as_deref() == Ok("msvc") {
        let crates =
            PathBuf::from(std::env::var("CARGO_MANIFEST_DIR").expect("set by cargo")).join("..");
        let prefixes: Vec<&str> = EXPORTS.iter().map(|p| p.trim_end_matches('*')).collect();
        let mut names = Vec::new();
        for dir in ["fl-dart-cli/src", "fl-ui/src"] {
            let dir = crates.join(dir);
            println!("cargo:rerun-if-changed={}", dir.display());
            exported_fns(&dir, &prefixes, &mut names);
        }
        names.sort();
        names.dedup();
        assert!(
            !names.is_empty(),
            "fl-dart-cli build.rs: no extern \"C\" fn named {EXPORTS:?} under fl-dart-cli/src or fl-ui/src"
        );
        for name in names {
            println!("cargo:rustc-link-arg-bins=/EXPORT:{name}");
        }
        return;
    }
    if std::env::var("CARGO_CFG_TARGET_VENDOR").as_deref() == Ok("apple") {
        println!("cargo:rustc-link-arg-bins=-Wl,-rpath,@executable_path/lib");
        for pattern in EXPORTS {
            println!("cargo:rustc-link-arg-bins=-Wl,-exported_symbol,_{pattern}");
        }
        return;
    }
    println!("cargo:rustc-link-arg-bins=-Wl,--enable-new-dtags,-rpath,$ORIGIN/lib");
    for pattern in EXPORTS {
        println!("cargo:rustc-link-arg-bins=-Wl,--export-dynamic-symbol={pattern}");
    }
    if std::env::var("CARGO_CFG_TARGET_ARCH").as_deref() == Ok("riscv64") {
        println!("cargo:rustc-link-arg-bins=-Wl,--no-relax");
    }
}

/// Every `#[no_mangle]` `extern "C" fn <name>` under `dir` whose name starts
/// with one of `prefixes`, appended to `names`. The attribute is looked for
/// among the lines of attributes and comments just above the `fn`, which
/// also leaves out a match inside a comment.
fn exported_fns(dir: &Path, prefixes: &[&str], names: &mut Vec<String>) {
    let entries = std::fs::read_dir(dir)
        .unwrap_or_else(|e| panic!("fl-dart-cli build.rs: {}: {e}", dir.display()));
    for entry in entries {
        let path = entry
            .unwrap_or_else(|e| panic!("fl-dart-cli build.rs: {}: {e}", dir.display()))
            .path();
        if path.is_dir() {
            exported_fns(&path, prefixes, names);
            continue;
        }
        if path.extension().is_none_or(|e| e != "rs") {
            continue;
        }
        let src = std::fs::read_to_string(&path)
            .unwrap_or_else(|e| panic!("fl-dart-cli build.rs: {}: {e}", path.display()));
        let lines: Vec<&str> = src.lines().map(str::trim_start).collect();
        for (i, line) in lines.iter().enumerate() {
            if line.starts_with("//") {
                continue;
            }
            let Some((_, rest)) = line.split_once("extern \"C\" fn ") else {
                continue;
            };
            let name: String = rest
                .chars()
                .take_while(|c| c.is_ascii_alphanumeric() || *c == '_')
                .collect();
            if !prefixes.iter().any(|p| name.starts_with(p)) {
                continue;
            }
            let no_mangle = lines[..i]
                .iter()
                .rev()
                .take_while(|l| l.starts_with("#[") || l.starts_with("//"))
                .any(|l| l.starts_with("#[") && l.contains("no_mangle"));
            if no_mangle {
                names.push(name);
            }
        }
    }
}
