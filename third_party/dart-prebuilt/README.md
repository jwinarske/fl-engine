# dart-prebuilt

The Dart VM, as `fl-dart-sys` consumes it: one directory per pinned version,
holding what cargo needs to link the VM and nothing cargo would have to build.

```
<version>/
  VERSION                     version=, revision= (sdk git hash), snapshot_hash=
  include/                    the embedding headers, checked in
  lib/<target-triple>/<mode>/ fetched, never committed (mode: jit | aot | aot-nossl,
                              and jit-asan | jit-tsan for the sanitizer lanes)
    link.txt                  what to link, in order -- see below
    NOTICES                   the licenses of what the archive carries -- see below
    *.a                       (Unix) or *.lib (Windows MSVC)
  snapshots/                  fetched: platform dill and any VM snapshot blobs
  bin/host/gen_snapshot       fetched
```

The headers are the Dart SDK's, Copyright 2012, the Dart project authors;
the LICENSE file they name is [LICENSES/LICENSE-dart](../../LICENSES/LICENSE-dart).
The headers are checked in so the bindings in `fl-dart-sys` can be regenerated
and reviewed without fetching anything (`cargo xtask bindgen`). The libraries
are not: they are per target and per mode, and the pipeline that produces them
(`tools/dart-prebuilt/build.sh`, run by `.github/workflows/dart-prebuilt.yml`)
is the source of record. `SHA256SUMS`, checked in beside `VERSION` once a
release is published and reviewed, is what `cargo xtask fetch-prebuilt` trusts.

## `NOTICES`

The archive is the Dart VM with what it links: ICU, zlib, BoringSSL,
double-conversion and the rest, and libc++ and libc++abi. `aot-nossl` lists
BoringSSL as well, since its archive holds BoringSSL's objects, though a link
of `fl-dart` leaves them out. Their
licenses ask that a binary built with them reproduce their notices, so a
product that ships `fl-dart` ships this file with it. The pipeline writes it
from the dependencies GN lists for the target it built, one license per
`third_party` directory after the Dart SDK's own, and fails when one has no
license file.

## `link.txt`

The pipeline writes it, so that the link line is decided where the archives
are built rather than guessed at where they are consumed. One directive per
line, blank lines and `#` comments ignored:

```
static=fl_dart_aot   # lib<name>.a here: VM + dart:io + ICU + zlib + BoringSSL + shim + libc++
system=dl            # a system library
system=pthread
```

`aot-nossl` is `aot` with dart:io built without secure sockets (the SDK's
`dart_disable_secure_socket`). Nothing in it refers to BoringSSL, so the
linker leaves BoringSSL out: `fl-dart` on x86_64 is 8.75 MB with it, 10.37 MB
with `aot`. `SecureSocket` and HTTPS from dart:io throw `ArgumentError`,
"Secure Sockets unsupported on this platform", as does putting a key or a
certificate into a `SecurityContext`; plain sockets are as they were.
`SecureSocket.connect` has connected its plain socket by then. The SDK's
stubs throw before dart:io's own error path, which is what closes that
socket, so with them a program that tried was left with it open, and one
that would otherwise end did not.
`tools/dart-prebuilt/patches/secure-socket-unsupported.patch` moves the throw
to `SecureSocket_Connect`, inside that path: the socket is closed, and
a `SecurityContext` can be made, though nothing can be put in it.
fl-dart-sys links this build for the feature `no-secure-sockets`.

Linux's `aot` and `aot-nossl` have no timeline, as a product build of the SDK
there does not: `dart:developer`'s `Timeline` records nothing. Programs
compiled by the Dart SDK's `gen_snapshot` still ask the VM whether it is on;
`timeline-stream-off.patch` gives them a stream that is off, where upstream
has null and they crash.

`cxx` names a C++ runtime to link dynamically. The pipeline never writes it:
its archives carry the toolchain's static libc++, the way every SDK binary
does, so a board needs no C++ runtime installed. That holds on macOS too,
where the SDK's binaries link the toolchain's libc++, not the system's, and
the archive could not use the system's: its C++ is compiled against the
toolchain's headers, whose `std::__2` the system's `std::__1` does not have.
The directive exists for an artifact built some other way (a distro's shared
libstdc++, say), and it is a line in this file rather than a `cfg` in the
build script because it depends on which toolchain built the archives, not on
which target they are for.

`framework` names an Apple framework to link, as `-framework`: on macOS,
dart:io's CoreFoundation, CoreServices, Foundation and Security. The pipeline
writes these, and the `system` libraries beside them, from what GN says the
target links, so a pin that adds one adds its line.

```
static=fl_dart_aot   # aarch64-apple-darwin
framework=CoreFoundation
framework=CoreServices
framework=Foundation
framework=Security
system=dl
system=objc
system=pthread
```

An Android archive (`aarch64-linux-android`) is cross-built on Linux with the
NDK that the SDK's checkout brings when its `.gclient` sets
`download_android_deps` in `custom_vars`. The SDK's Android build compiles its
own libc++ into what it builds, so that archive carries the SDK's and none
is merged from the toolchain; `build.sh` refuses one that lacks it. Bionic
has threads in its libc and no libpthread, so `link.txt` names none:

```
static=fl_dart_aot   # aarch64-linux-android
system=dl
system=m
system=log
system=android
```

The archive leaves the unwinder (`_Unwind_*`) and the compiler's builtins
(the `__aarch64_*` outline atomics, `__emutls_get_address` and the 128-bit
arithmetic helpers) to the link: the NDK's clang supplies both when it
drives the link, and a bare `ld.lld` does not. rustc's link, driven by that
clang, brings Rust's own builtins in place of clang's, and those lack
`__isOSVersionAtLeast`, which the VM calls to ask which Android it runs on.
`build.sh` takes the one object that defines it from the NDK's
`libclang_rt.builtins` into the archive, so either link works.

The SDK compiles Android code as `-fPIE`, for an executable. The archive
links into one as it is. Into a shared library, which is what an APK loads,
it links only with `-Wl,-Bsymbolic`: its code refers to its own symbols
directly, which a shared library allows only when they cannot be replaced
from outside. Both links were tried with the NDK's clang (r28c, API 30).

fl-dart-sys links it with the bindings Linux uses: bindgen writes the same
text for `aarch64-linux-android` as for 64-bit Linux. The NDK's clang is
named as the linker, for an API level of 24 or more, which is what the SDK
builds for:

```
NDK=<the NDK>/toolchains/llvm/prebuilt/linux-x86_64
CARGO_TARGET_AARCH64_LINUX_ANDROID_LINKER=$NDK/bin/aarch64-linux-android30-clang \
  cargo build --release -p fl-dart-cli --target aarch64-linux-android
```

The Android VM is built with compressed pointers (the SDK's `arm64c`), as
Flutter builds its 64-bit Android engines: the VM takes a snapshot only from
a `gen_snapshot` built the same way. Flutter's `android-arm64-release`
`gen_snapshot` is built that way, and
`tools/flutter-app/build.sh <flutter> <app> <out> aarch64-linux-android`
uses it. The Dart SDK's `dart compile` has no Android target; for a plain
Dart program, the SDK's `ProductAndroidARM64C` build has
`clang_x64/gen_snapshot_product`. With compressed pointers the Dart heap of
an isolate group is at most 4 GB, as it is under stock Flutter on Android;
memory outside it (the GPU's, decoded images) is not counted.

The macOS archives are built on a Mac with Xcode; the SDK's build looks up the
macOS SDK through `xcodebuild`, which the command-line tools alone lack.

On Windows the archive is `fl_dart_<mode>.lib`, not `lib<name>.a`. It is
built with the static C runtime (`/MT`), as the SDK builds everything on
Windows, so a Rust build that links it needs `-C target-feature=+crt-static`.
This workspace sets that in `.cargo/config.toml`, and fl-dart-sys's build
script refuses a Windows build without it. The runtime comes from the MSVC
toolchain at link time: nothing is merged into the archive and `link.txt`
writes no `cxx=` line. That toolchain must be at least as new as the one that
built the archive: Visual Studio 2022 for `x86_64-pc-windows-msvc`, Visual
Studio 18 for `aarch64-pc-windows-msvc` (the Arm64 runner has only 18). The
version each was built with is in its `link.txt`. `system=` names the Windows import libraries
GN reports for the target (`ws2_32`, `iphlpapi` and the rest dart:io uses),
each without its `.lib` suffix. The Windows archives are built on a Windows
runner (`x86_64-pc-windows-msvc` on `windows-2022`, `aarch64-pc-windows-msvc`
on `windows-11-arm`), under Git Bash. They also carry the SDK's ELF loader
(`Dart_LoadELF`, `Dart_UnloadELF`): a Windows AOT snapshot is an ELF file,
which `LoadLibrary` cannot open, and the Flutter engine loads it the same way.
Their header, `runtime/bin/elf_loader.h`, is not in `include/`: a caller
declares the two functions itself.

```
static=fl_dart_aot   # aarch64-pc-windows-msvc: fl_dart_aot.lib
system=advapi32
system=ws2_32
system=iphlpapi
```
