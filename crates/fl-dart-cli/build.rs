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
fn main() {
    const EXPORTS: [&str; 3] = ["fl_dart_*", "FlutterDesktop*", "InternalFlutterGpu_*"];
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
