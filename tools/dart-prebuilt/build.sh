#!/usr/bin/env bash
# Builds the prebuilt Dart VM artifacts fl-dart-sys links, from a gclient
# checkout of dart-lang/sdk at the pinned revision.
#
#   build.sh <sdk-checkout> <target> <mode> <out-dir>
#
#   target: x86_64-unknown-linux-gnu | aarch64-unknown-linux-gnu | riscv64gc-unknown-linux-gnu
#           | aarch64-linux-android (on Linux, from a checkout with download_android_deps)
#           | aarch64-apple-darwin (on a Mac)
#           | x86_64-pc-windows-msvc | aarch64-pc-windows-msvc (on Windows)
#   mode:   jit (x86_64 only) | aot | aot-nossl | jit-asan | jit-tsan (x86_64 only)
#
# aot-nossl is aot with dart:io built without secure sockets (the SDK's
# dart_disable_secure_socket): nothing in it refers to BoringSSL, so a link
# leaves BoringSSL out, 1.6 MB of fl-dart on x86_64, and SecureSocket, and so
# HTTPS from dart:io, throws ArgumentError. It is built with
# patches/secure-socket-unsupported.patch, so that the socket a refused
# connection had opened is closed.
#
# Every mode is built with patches/timeline-stream-off.patch, which changes
# only a VM without Dart's timeline: Linux's aot and aot-nossl.
#
# Writes <out-dir>/fl-dart-prebuilt-<version>-<target>-<mode>.tar.xz and a
# .sha256 beside it. The tarball unpacks over third_party/dart-prebuilt/, in
# the layout third_party/dart-prebuilt/README.md describes, NOTICES (the
# licenses of what the archive carries) beside the library.
#
# This is the one place C++ is compiled for fl-engine (brief §4.1). It needs
# what a Dart SDK build needs -- depot_tools on PATH and a synced checkout --
# and nothing cargo knows about.
#
# On a Mac it runs under the system's bash 3.2, so it has no `mapfile` and
# expands an array that may be empty as ${a[@]+"${a[@]}"}. The tarball needs
# GNU tar (`gtar`, Homebrew's gnu-tar) for its fixed order and times. The
# SDK's macOS build needs Xcode itself, not only the command-line tools.
set -euo pipefail

here="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
repo="$(cd "$here/../.." && pwd)"
sdk="$(cd "$1" && pwd)"
target="$2"
mode="$3"
out="$(mkdir -p "$4" && cd "$4" && pwd)"

die() {
  echo "build.sh: $*" >&2
  # On Actions, a die becomes an annotation the API serves; the raw logs are
  # only reachable through a blob host some environments cannot see.
  [[ -n "${GITHUB_ACTIONS:-}" ]] && echo "::error::build.sh: $*"
  exit 1
}

# Applies patches/$1.patch to the checkout, unless an earlier mode's build
# has. A pin the patch no longer fits fails here, not at run time.
apply_patch() {
  local patch="$here/patches/$1.patch"
  if ! git -C "$sdk" apply --reverse --check "$patch" 2>/dev/null; then
    git -C "$sdk" apply "$patch" || die "$patch does not apply to this SDK, or an older version of it is applied"
  fi
}

# The pin is read from the checked-in VERSION, never restated here.
pinned_dir="$(ls -d "$repo"/third_party/dart-prebuilt/*/ | head -n1)"
version="$(basename "$pinned_dir")"
field() { sed -n "s/^$1=//p" "$pinned_dir/VERSION"; }
revision="$(field revision)"
snapshot_hash="$(field snapshot_hash)"

head="$(git -C "$sdk" rev-parse HEAD)"
[[ "$head" == "$revision" ]] || die "checkout is at $head, the pin is $revision"
actual_hash="$(cd "$sdk" && python3 -c 'import sys; sys.path.insert(0, "tools"); import make_version; print(make_version.MakeSnapshotHashString())')"
[[ "$actual_hash" == "$snapshot_hash" ]] || die "snapshot hash is $actual_hash, VERSION says $snapshot_hash"

case "$target" in
  x86_64-unknown-linux-gnu) arch=x64 ;;
  aarch64-unknown-linux-gnu) arch=arm64 ;;
  riscv64gc-unknown-linux-gnu) arch=riscv64 ;;
  # With compressed pointers, as Flutter builds its 64-bit Android engines:
  # a VM without them refuses a snapshot from Flutter's android-arm64
  # gen_snapshot. The SDK names that build an architecture, arm64c.
  aarch64-linux-android) arch=arm64c ;;
  aarch64-apple-darwin) arch=arm64 ;;
  x86_64-pc-windows-msvc) arch=x64 ;;
  aarch64-pc-windows-msvc) arch=arm64 ;;
  *) die "unsupported target $target" ;;
esac
# The SDK builds for the host's OS: a Darwin target is built on a Mac, a
# Linux one on Linux, a Windows one on Windows; an Android one is cross-built
# on Linux. A Unix archive carries the toolchain's libc++ (an Android one the
# SDK's own, which its build compiles in); an Apple target's link.txt also
# names the frameworks dart:io uses. A Windows archive instead links the static MSVC C runtime
# (/MT), which the consumer's link supplies with +crt-static, so none is
# merged and link.txt names the system libraries gn reports.
apple=""
windows=""
# An Android target is cross-built on Linux with the NDK the checkout brings
# when its .gclient sets download_android_deps. The SDK names the build's
# directory and its toolchain by the OS, which is passed where it is asked.
android=""
target_os=None
build_os=()
case "$target" in
  *-linux-android)
    [[ "$(uname -s)" == Linux ]] || die "$target is built on Linux"
    [[ -d "$sdk/third_party/android_tools/ndk" ]] \
      || die "$target needs the NDK: sync the checkout with download_android_deps in .gclient's custom_vars"
    android=1
    target_os="'android'"
    build_os=(--os android)
    ;;
esac
case "$target" in
  *-apple-darwin)
    [[ "$(uname -s)" == Darwin ]] || die "$target is built on a Mac"
    apple=1
    ;;
  *-pc-windows-msvc)
    case "$(uname -s)" in
      MINGW* | MSYS* | CYGWIN*) : ;;
      *) die "$target is built on Windows (under Git Bash or MSYS2)" ;;
    esac
    windows=1
    ;;
  *) [[ "$(uname -s)" == Linux ]] || die "$target is built on Linux" ;;
esac
# Sanitizer variants are JIT only. A sanitized VM's snapshot feature string
# names the sanitizer, so AOT would need a gen_snapshot of its own; kernel
# carries no feature string, so the stock SDK's .dill runs on any JIT build.
sanitizer=none
gn_args=()
case "$mode" in
  jit-asan) sanitizer=asan ;;
  jit-tsan) sanitizer=tsan ;;
  aot-nossl)
    # The switch is the SDK's own; a pin without it would build with secure
    # sockets and say nothing.
    grep -q dart_disable_secure_socket "$sdk/runtime/runtime_args.gni" \
      || die "this SDK has no dart_disable_secure_socket GN argument"
    gn_args=(--gn-args dart_disable_secure_socket=true)
    # The SDK's stubs throw before dart:io's own error path, the one that
    # closes the socket SecureSocket.connect has connected by then; the patch
    # says which are quiet instead. The file is compiled for this switch
    # alone, so the other modes of the same checkout build as before.
    apply_patch secure-socket-unsupported
    ;;
esac
base="${mode%%-*}"
case "$base" in
  # Release, not debug: the non-product JIT. Product is the configuration the
  # stock SDK's AOT snapshots declare in their feature string, and the VM
  # refuses a snapshot whose features differ from its own.
  jit) [[ "$arch" == x64 && -z "$android" ]] || die "$mode is an x86_64 dev-host mode (brief §3)"; build_mode=release ;;
  aot) [[ "$mode" == aot || "$mode" == aot-nossl ]] || die "mode must be jit, aot, aot-nossl, jit-asan or jit-tsan"; build_mode=product ;;
  *) die "mode must be jit, aot, aot-nossl, jit-asan or jit-tsan" ;;
esac
# A product VM on Linux has no timeline, and the SDK's gen_snapshot compiles
# Timeline's calls for one that does: they read a null stream (#227). The
# patch changes only a VM built without the timeline.
apply_patch timeline-stream-off

# Graft the shim into the checkout and make it reachable from the root, since
# gn only evaluates files the default graph references.
rm -rf "$sdk/fl_dart"
cp -R "$here/fl_dart" "$sdk/fl_dart"
grep -q '"//fl_dart:all"' "$sdk/BUILD.gn" || cat >> "$sdk/BUILD.gn" <<'GN'

# Added by fl-engine's tools/dart-prebuilt/build.sh.
group("fl_dart") {
  deps = [ "//fl_dart:all" ]
}
GN

# The SDK's mac toolchain also looks up an iOS SDK, which a macOS build never
# uses and an Xcode without its iOS platform lacks. Given a path, it does not
# look: the macOS SDK's stands in.
if [[ -n "$apple" ]]; then
  mac_sdk="$(xcrun --sdk macosx --show-sdk-path)" || die "no macOS SDK from xcrun"
  gn_args+=(--gn-args "ios_sdk_path=\"$mac_sdk\"")
fi
(cd "$sdk" && python3 tools/build.py --no-rbe --mode "$build_mode" --arch "$arch" \
  ${build_os[@]+"${build_os[@]}"} --sanitizer "$sanitizer" ${gn_args[@]+"${gn_args[@]}"} "fl_dart_$base")

conf="$(cd "$sdk" && python3 -c "import sys; sys.path.insert(0, 'tools'); import utils; print(utils.GetBuildConf('$build_mode', '$arch', $target_os, '$sanitizer'))")"
# out/ on Linux, xcodebuild/ on a Mac, out\ on Windows: the SDK's own answer,
# not restated. Windows gives it with backslashes, which Git Bash does not
# walk, so they are turned to forward slashes.
build_root="$(cd "$sdk" && python3 -c "import sys; sys.path.insert(0, 'tools'); import utils; print(utils.GetBuildRoot(utils.GuessOS(), '$build_mode', '$arch', $target_os, '$sanitizer'))")"
build_root="${build_root//\\//}"
# MSVC names the static library `fl_dart_<base>.lib`; every Unix toolchain
# names it `libfl_dart_<base>.a`.
if [[ -n "$windows" ]]; then
  archive="$(find "$sdk/$build_root" -name "fl_dart_$base.lib" -print -quit)"
  [[ -n "$archive" ]] || die "no fl_dart_$base.lib under $build_root"
else
  archive="$(find "$sdk/$build_root" -name "libfl_dart_$base.a" -print -quit)"
  [[ -n "$archive" ]] || die "no libfl_dart_$base.a under $build_root"
fi

# Windows: the self-contained archive links the static MSVC C runtime (/MT),
# which a +crt-static Rust link supplies, so nothing is merged into it and
# none of the libc++ machinery below runs. It is copied as it is, with a
# link.txt naming the system libraries gn reports and a NOTICES of what it
# carries. This branch is kept self-contained rather than sharing the Unix
# path's helpers, so that path stays byte-identical for targets this host
# cannot build; it is first validated by the dart-prebuilt workflow on a
# Windows runner.
#
# gn.exe writes CRLF, which every parse of its output here strips.
if [[ -n "$windows" ]]; then
  # The SDK's tools/gn.py runs buildtools/win/gn.exe on Windows.
  gn="$sdk/buildtools/win/gn.exe"
  [[ -x "$gn" ]] || gn="$sdk/buildtools/gn.exe"
  [[ -x "$gn" ]] || gn="$(command -v gn)" || die "no gn in buildtools or on PATH"
  # MSYS turns an argument starting `//` into `/`, so gn would be given
  # `/fl_dart:...`; MSYS_NO_PATHCONV passes the label as written. gn reports
  # its errors on stdout, so a failure's output is shown with it.
  gn_desc() {
    (cd "$sdk" && MSYS_NO_PATHCONV=1 MSYS2_ARG_CONV_EXCL='*' \
      "$gn" desc "$build_root" "//fl_dart:fl_dart_$base" "$@") | tr -d '\r'
  }
  # gn's output is many lines; an Actions annotation keeps only the first
  # unless the newlines are encoded, so they are, for the annotation only.
  die_gn() {
    echo "build.sh: $*" >&2
    if [[ -n "${GITHUB_ACTIONS:-}" ]]; then
      local m="build.sh: $*"
      m="${m//%/%25}"; m="${m//$'\r'/%0D}"; m="${m//$'\n'/%0A}"
      echo "::error::$m"
    fi
    exit 1
  }

  # The shim's C entry points and the secure-socket switch are checked in the
  # objects, as on Unix, with the toolchain's llvm-nm. A Windows toolchain is
  # buildtools/win-<cpu>/clang/bin; a find is the fallback if that moves.
  nm=""
  for d in "$sdk"/buildtools/win-*/clang/bin; do
    for cand in "$d/llvm-nm.exe" "$d/llvm-nm"; do
      [[ -x "$cand" ]] && { nm="$cand"; break 2; }
    done
  done
  [[ -n "$nm" ]] || nm="$(find "$sdk/buildtools" -name 'llvm-nm*' -path '*/bin/*' -print -quit)"
  [[ -n "$nm" && -x "$nm" ]] || die "no llvm-nm under buildtools to check $archive"
  defined="$(mktemp)"
  "$nm" --defined-only "$archive" | tr -d '\r' > "$defined" || die "llvm-nm failed on $archive"
  # Undecorated on x64 and arm64 COFF; the leading-underscore form is tolerated.
  # Dart_LoadELF and Dart_UnloadELF are the ELF loader BUILD.gn adds to the
  # aot archive on Windows, which loads a snapshot there in place of dlopen.
  syms="fl_dart_io_bootstrap fl_dart_io_cleanup fl_dart_io_setup_isolate"
  syms+=" fl_dart_io_set_max_concurrency fl_dart_io_max_concurrency"
  [[ "$base" == aot ]] && syms+=" Dart_LoadELF Dart_UnloadELF"
  for sym in $syms; do
    grep -E " [Tt] _?${sym}\$" "$defined" >/dev/null || die "$archive does not define $sym"
  done
  # dart::bin::SSLFilter::Init is MSVC-mangled as `?Init@SSLFilter@bin@dart@@`;
  # only the real (secure-socket) build defines it, not the nossl stub.
  if grep 'Init@SSLFilter@bin@dart' "$defined" >/dev/null; then
    [[ "$mode" != aot-nossl ]] || die "$archive defines dart::bin::SSLFilter::Init: built with secure sockets"
  else
    [[ "$mode" == aot-nossl ]] || die "$archive defines no dart::bin::SSLFilter::Init: built without secure sockets"
  fi
  rm -f "$defined"

  # The C runtime, as the objects ask the linker for it: link.txt and
  # fl-dart-sys tell consumers to link the static one (+crt-static), so the
  # archive is held to it. /MT writes /DEFAULTLIB:libcmt into every object;
  # the dynamic (msvcrt) and debug (libcmtd, msvcrtd) ones must not appear.
  readobj="$(dirname "$nm")/llvm-readobj.exe"
  [[ -x "$readobj" ]] || readobj="$(dirname "$nm")/llvm-readobj"
  [[ -x "$readobj" ]] || die "no llvm-readobj beside $nm to check $archive's C runtime"
  directives="$("$readobj" --coff-directives "$archive" | tr -d '\r' | tr '[:upper:]' '[:lower:]')" \
    || die "llvm-readobj failed on $archive"
  grep -E '/defaultlib:"?libcmt(\.lib)?"?( |$)' <<<"$directives" >/dev/null \
    || die "$archive asks for no libcmt: not built with the static C runtime (/MT)"
  if grep -E '/defaultlib:"?(msvcrt|msvcrtd|libcmtd)(\.lib)?"?( |$)' <<<"$directives" >/dev/null; then
    die "$archive asks for the dynamic or debug C runtime, not only the static one (/MT)"
  fi

  stage="$(mktemp -d)"
  trap 'rm -rf "$stage"' EXIT
  dest="$stage/$version"
  lib="$dest/lib/$target/$mode"
  mkdir -p "$lib" "$dest/include"
  cp "$archive" "$lib/fl_dart_$base.lib"
  cp "$sdk"/runtime/include/{dart_api.h,dart_native_api.h,dart_tools_api.h,dart_version.h} "$dest/include/"
  cp "$here/fl_dart/fl_dart_io.h" "$dest/include/"
  cp "$pinned_dir/VERSION" "$dest/VERSION"

  # The system libraries this target links, as gn reports them: dart:io's on
  # Windows (ws2_32, iphlpapi, and the rest). gn lists each as `name.lib`;
  # fl-dart-sys's link.txt wants the bare stem, as `system=`.
  gn_libs="$(gn_desc libs)" || die_gn "gn desc libs failed for //fl_dart:fl_dart_$base: $gn_libs"
  libs=""
  while IFS= read -r line; do
    line="$(echo "$line" | tr -d '[:space:]')"
    [[ -n "$line" ]] || continue
    line="${line%.lib}"
    [[ "$line" =~ ^[A-Za-z0-9_.+-]+$ ]] \
      || die "gn lists a library link.txt cannot name as system=: '$line'"
    libs+="system=$line"$'\n'
  done <<<"$gn_libs"
  libs="$(printf '%s' "$libs" | LC_ALL=C sort -u)"
  # As the Apple path requires CoreFoundation, a Windows build must link
  # Winsock: an empty or ws2_32-less list is gn not propagating dart:io's
  # libraries to the static_library, which would link short downstream.
  [[ -n "$libs" ]] || die "gn lists no system libraries for //fl_dart:fl_dart_$base"
  grep -qx 'system=ws2_32' <<<"$libs" \
    || die "gn's libraries for //fl_dart:fl_dart_$base, as read, have no ws2_32: $libs"
  sanitizer_line=""
  [[ "$mode" == aot-nossl ]] && sanitizer_line=$'# dart:io without secure sockets: no BoringSSL is referred to.\n'
  cat > "$lib/link.txt" <<LINK
# Written by tools/dart-prebuilt/build.sh from $conf at $revision.
static=fl_dart_$base
${sanitizer_line}# No cxx= line: the archive links the static MSVC C runtime (/MT); link with +crt-static.
# Built with Visual Studio ${FL_DART_MSVC:-(not recorded)}; link with that toolset or a newer one.
$libs
LINK

  # NOTICES: the license of everything the archive carries, as on Unix. The
  # list is gn's, of what this target links; no libc++ is merged on Windows,
  # so none is added.
  # Read into a variable first, so that gn's failure stops the build: inside
  # a process substitution it would end only the subshell.
  gn_deps="$(gn_desc deps --all)" || die_gn "gn desc deps failed for //fl_dart:fl_dart_$base: $gn_deps"
  deps=()
  while IFS= read -r d; do deps+=("$d"); done < <(printf '%s\n' "$gn_deps" \
    | sed -n 's#^ *//\(\([^:]*/\)\{0,1\}third_party/[^/:]*\).*#\1#p' | LC_ALL=C sort -u)
  [[ ${#deps[@]} -gt 0 ]] || die "gn lists no third_party dependencies of //fl_dart:fl_dart_$base"
  license_of() {
    local d
    for d in "$sdk/$1" "$sdk/$1/src"; do
      for f in LICENSE LICENSE.TXT LICENSE.txt LICENSE.md COPYING; do
        [[ -f "$d/$f" ]] && { echo "$d/$f"; return; }
      done
    done
    return 0
  }
  {
    echo "The licenses of what lib/$target/$mode/fl_dart_$base.lib carries,"
    echo "built from dart-lang/sdk at $revision."
    for dep in . "${deps[@]}"; do
      file="$(license_of "$dep")"
      [[ -n "$file" ]] || die "no license file in $dep or $dep/src"
      name="Dart SDK"
      [[ "$dep" == . ]] || name="$dep"
      printf '\n================================================================\n'
      file_in_sdk="${file#"$sdk"/}"
      printf '%s (%s)\n\n' "$name" "${file_in_sdk#./}"
      cat "$file"
    done
  } > "$lib/NOTICES"
  grep -qx 'third_party/icu' < <(printf '%s\n' "${deps[@]}") \
    || die "gn's dependencies of //fl_dart:fl_dart_$base, as read, have no ICU: ${deps[*]}"
  echo "build.sh: NOTICES for: Dart SDK ${deps[*]}"

  name="fl-dart-prebuilt-$version-$target-$mode"
  # Deterministic tarball, as on Unix. Git Bash's tar is MSYS2's GNU tar; make
  # sure of it, since Windows' own System32\tar.exe is bsdtar and has none of
  # these flags, and that xz is there for the .xz.
  command -v tar >/dev/null || die "no tar on PATH"
  tar --version 2>/dev/null | grep -qi 'GNU tar' \
    || die "tar on PATH is not GNU tar; Git Bash's /usr/bin/tar is needed for --sort/--mtime"
  command -v xz >/dev/null || die "no xz on PATH, needed for the .tar.xz"
  tar --sort=name --mtime='@0' --owner=0 --group=0 --numeric-owner \
    -C "$stage" -cJf "$out/$name.tar.xz" "$version"
  # Written as `<hash>  <name>`, as on Unix: MSYS's sha256sum writes
  # `<hash> *<name>`, which the publish job's match on " <name>" misses.
  sum="$(sha256sum < "$out/$name.tar.xz")" || die "sha256sum failed on $name.tar.xz"
  printf '%s  %s\n' "${sum%% *}" "$name.tar.xz" > "$out/$name.tar.xz.sha256"
  echo "wrote $out/$name.tar.xz"
  exit 0
fi

# The SDK's toolchain is clang with libc++, linked statically into every SDK
# binary (`-static-libstdc++` in build/config/linux/BUILD.gn): dartaotruntime
# has no C++ runtime among its NEEDED entries. A consumer of our archive gets
# the same by merging the toolchain's libc++ and libc++abi into it here, so
# the archive carries its own C++ runtime and link.txt names none. Unwinding
# stays with the consumer's libgcc_s, which is what Rust links anyway; the
# toolchain's libunwind is deliberately left out so there is one unwinder.
# The toolchain's triple for riscv64 drops the ISA suffix Rust's keeps, and
# clang answers --print-file-name misses with the bare name, so the triple it
# is asked with has to be the one it knows.
case "$target" in
  riscv64gc-*) clang_triple="riscv64-unknown-linux-gnu" ;;
  *-apple-darwin) clang_triple="$target" ;;
  *-linux-android) clang_triple="$target" ;;
  *) clang_triple="${target%%-*}-unknown-linux-gnu" ;;
esac
# The toolchain is a busybox-style LLVM package: `clang` is a symlink to
# clang-NN and `llvm-ar` a symlink to one `llvm` multi-tool, so any
# `find -type f` is structurally blind to both -- which is what runs 3, 5
# and 6 failed on, one tool per annotation. The layout is known
# (buildtools/<host>-<cpu>/clang/bin); a symlink-tolerant find is the
# fallback for the day it moves.
case "$(uname -s)-$(uname -m)" in
  Darwin-arm64) host_tools=mac-arm64 ;;
  Darwin-x86_64) host_tools=mac-x64 ;;
  *) host_tools=linux-x64 ;;
esac
bin="$sdk/buildtools/$host_tools/clang/bin"
if [[ ! -x "$bin/clang" ]]; then
  bin="$(dirname "$(find "$sdk/buildtools" -name clang -path '*/bin/*' -print -quit)")"
fi
[[ -n "$bin" && -x "$bin/clang" ]] \
  || die "no clang bin dir under buildtools; top level: $(ls "$sdk/buildtools" 2>/dev/null | tr '\n' ' ')"
clang="$bin/clang"
llvm_ar="$bin/llvm-ar"
[[ -x "$llvm_ar" ]] || die "no llvm-ar beside clang in $bin: $(ls "$bin" | head -10 | tr '\n' ' ')"
# The sanitizer must be in the objects, not just in the name: a sanitized
# build calls into its runtime from every instrumented function.
case "$sanitizer" in
  asan) want_sym=__asan_report_load8 ;;
  tsan) want_sym=__tsan_read8 ;;
  *) want_sym="" ;;
esac
if [[ -n "$want_sym" ]]; then
  [[ -x "$bin/llvm-nm" ]] || die "no llvm-nm beside clang in $bin"
  # Not grep -q: it stops at the first match, llvm-nm dies of SIGPIPE, and
  # pipefail reports the pipeline failed.
  "$bin/llvm-nm" -u "$archive" | grep -w "$want_sym" >/dev/null \
    || die "$archive has no references to $want_sym: not a $sanitizer build"
fi
# The toolchain knows where its own runtime libraries are; asking it is the
# answer that survives a package relayout. The find is a fallback for a clang
# that answers with a bare name (what --print-file-name does for a miss).
#
# On macOS this is what the SDK's own binaries link too (build/config/mac's
# `-nostdlib++` and the toolchain's libc++.a), not the system's libc++,
# whose `std::__1` the archive's `std::__2` would not find. There it is one
# universal archive with libc++abi inside, so it is thinned to the target's
# architecture before it is merged.
# An Android build compiles the SDK's own libc++ into the archive, as a TSan
# one does, so none is looked for: the host toolchain has none for Android,
# and both lookups below would answer with another platform's (the host's
# own, or Fuchsia's). It is checked below that the archive carries it.
cxx_a=""
[[ -n "$android" ]] || cxx_a="$("$clang" --target="$clang_triple" --print-file-name=libc++.a)"
if [[ -z "$android" && ! -f "$cxx_a" ]]; then
  # A Linux target's is in a directory named for its triple. A Mac's is the
  # one universal archive at the top of the host toolchain's lib, whose path
  # names neither aarch64 nor the target.
  if [[ -n "$apple" ]]; then
    cxx_a="$(find "$sdk/buildtools/$host_tools" -type f -path '*/clang/lib/libc++.a' -print -quit)"
  else
    cxx_a="$(find "$sdk/buildtools" -type f -name libc++.a -path "*${clang_triple%%-*}*" -print -quit)"
  fi
fi
if [[ -z "$android" && ! -f "$cxx_a" ]]; then
  echo "build.sh: libc++ candidates under buildtools:" >&2
  find "$sdk/buildtools" -name 'libc++*' >&2 || true
  die "no static libc++ for $clang_triple"
fi
cxx_lib=""
[[ -z "$cxx_a" ]] || cxx_lib="$(dirname "$cxx_a")"
# A TSan build carries the SDK's own instrumented libc++ and libc++abi
# (BUILD.gn, use_flutter_cxx). Merging the toolchain's on top would define
# every __cxa_* twice, so the toolchain's goes in only when the archive
# defines no __cxa_* of its own. llvm-nm's errors are not hidden: an
# unreadable archive must not read as one with no C++ runtime.
defined="$(mktemp)"
"$bin/llvm-nm" --defined-only "$archive" > "$defined" || die "llvm-nm failed on $archive"
# The switch must be in the objects, not just in the name. dart:io without
# secure sockets still has an SSLFilter, a stub that answers "unsupported";
# its Init is the real one's alone, and the real one is what refers to
# BoringSSL.
if grep 'N4dart3bin9SSLFilter4InitE' "$defined" >/dev/null; then
  [[ "$mode" != aot-nossl ]] || die "$archive defines dart::bin::SSLFilter::Init: built with secure sockets"
else
  [[ "$mode" == aot-nossl ]] || die "$archive defines no dart::bin::SSLFilter::Init: built without secure sockets"
fi
# The shim's C entry points, which fl-dart-sys binds by hand: an archive
# without one fails here rather than at a downstream link.
for sym in fl_dart_io_bootstrap fl_dart_io_cleanup fl_dart_io_setup_isolate \
  fl_dart_io_set_max_concurrency fl_dart_io_max_concurrency; do
  # Mach-O names carry a leading underscore.
  grep -E " T _?${sym}\$" "$defined" >/dev/null || die "$archive does not define $sym"
done
own_cxx=""
grep -E ' [TWV] _?__cxa_' "$defined" >/dev/null && own_cxx=1
sdk_cxx_a=""
has_sdk_cxx() { [[ -n "$own_cxx" ]] && grep -w _ZNSt2_d5mutex4lockEv "$defined" >/dev/null; }
if [[ -n "$android" ]] && ! has_sdk_cxx; then
  die "$archive does not define the SDK's own libc++ (std::_d::mutex::lock), and the toolchain has none for $target"
fi
if [[ "$sanitizer" == tsan ]] && ! has_sdk_cxx; then
  # The objects GN compiled for //third_party/libcxx and libcxxabi, when the
  # static library did not take them in: archived here and merged below.
  cxx_objs=()
  while IFS= read -r o; do cxx_objs+=("$o"); done < <(find "$sdk/$build_root/obj/third_party/libcxx" \
    "$sdk/$build_root/obj/third_party/libcxxabi" -name '*.o' 2>/dev/null | sort)
  echo "build.sh: archive lacks the SDK's libc++; ${#cxx_objs[@]} libcxx/libcxxabi objects in $build_root" >&2
  if [[ ${#cxx_objs[@]} -gt 0 ]]; then
    sdk_cxx_a="$(mktemp -d)/libsdk_cxx.a"
    "$llvm_ar" rcs "$sdk_cxx_a" "${cxx_objs[@]}"
    "$bin/llvm-nm" --defined-only "$sdk_cxx_a" >> "$defined" || die "llvm-nm failed on $sdk_cxx_a"
    grep -E ' [TWV] __cxa_' "$defined" >/dev/null && own_cxx=1
  fi
fi
if [[ "$sanitizer" == tsan ]]; then
  # What the run 9 link was missing: libc++'s out-of-line std::_d symbols.
  if ! has_sdk_cxx; then
    echo "build.sh: defined std::_d symbols: $(grep -c 'St2_d' "$defined" || true)," \
      "std::__2: $(grep -c 'St3__2' "$defined" || true)," \
      "__cxa_*: $(grep -cE ' [TWV] __cxa_' "$defined" || true)" >&2
    grep -E '__cxa_|mutex4lock' "$defined" | head -10 >&2 || true
    die "$archive does not define the SDK's instrumented libc++ (std::_d::mutex::lock); a TSan build needs it"
  fi
fi
rm -f "$defined"
# Some clang packages merge libc++abi into libc++.a; its absence is a shape,
# not an error, so the merge below adds it only when it exists on its own.
cxx_abi=""
[[ -n "$cxx_lib" && -f "$cxx_lib/libc++abi.a" ]] && cxx_abi="$cxx_lib/libc++abi.a"
if [[ -n "$own_cxx" ]]; then
  echo "build.sh: archive carries the SDK's own libc++; toolchain's not merged"
else
  echo "build.sh: using libc++ from $cxx_lib${cxx_abi:+ (with libc++abi)}"
fi

stage="$(mktemp -d)"
trap 'rm -rf "$stage"' EXIT
dest="$stage/$version"
lib="$dest/lib/$target/$mode"
mkdir -p "$lib" "$dest/include"
# An MRI script merges whole archives without extracting members whose names
# collide across them. llvm-ar was located above, beside clang.
# A Mac toolchain's runtime archives are universal, and an archive merged
# into ours has to be of the target's architecture alone. Each one merged is
# thinned to it here, when it holds more than one; one of the target's
# architecture alone is merged as it is, and one without it is refused.
for_target() {
  local a="$1" archs
  [[ -n "$apple" ]] || { echo "$a"; return; }
  [[ -x "$bin/llvm-lipo" ]] || die "no llvm-lipo beside clang in $bin"
  archs="$("$bin/llvm-lipo" -archs "$a")" || die "llvm-lipo cannot read $a"
  if [[ "$archs" == "$arch" ]]; then
    echo "$a"
  elif [[ " $archs " == *" $arch "* ]]; then
    "$bin/llvm-lipo" "$a" -thin "$arch" -output "$stage/$arch-$(basename "$a")" \
      || die "cannot thin $a to $arch"
    echo "$stage/$arch-$(basename "$a")"
  else
    die "$a holds $archs, not $arch"
  fi
}
if [[ -z "$own_cxx" ]]; then
  cxx_a="$(for_target "$cxx_a")"
  [[ -z "$cxx_abi" ]] || cxx_abi="$(for_target "$cxx_abi")"
fi
# The VM asks which Android it runs on (`__builtin_available`), which clang
# compiles to a call of __isOSVersionAtLeast, in its runtime's builtins. A
# link driven by clang gets that library; rustc's has Rust's own builtins in
# its place, which have no such function. The one object that defines it is
# taken from the NDK that compiled the archive, so that either link works.
# It is LLVM's compiler-rt, under the license libc++ has: NOTICES names it.
os_version=""
if [[ -n "$android" ]]; then
  rt="$(find "$sdk/third_party/android_tools/ndk/toolchains/llvm/prebuilt" \
    -name "libclang_rt.builtins-aarch64-android.a" -print -quit 2>/dev/null)" || rt=""
  [[ -f "$rt" ]] || die "no libclang_rt.builtins-aarch64-android.a in the checkout's NDK"
  (cd "$stage" && "$llvm_ar" x "$rt" os_version_check.c.o) \
    || die "cannot take os_version_check.c.o from $rt"
  os_version="$stage/os_version_check.c.o"
  "$bin/llvm-nm" --defined-only "$os_version" | grep ' T __isOSVersionAtLeast$' >/dev/null \
    || die "$rt's os_version_check.c.o does not define __isOSVersionAtLeast"
fi
mri="$stage/merge.mri"
{
  echo "CREATE $lib/libfl_dart_$base.a"
  echo "ADDLIB $archive"
  [[ -n "$os_version" ]] && echo "ADDMOD $os_version"
  [[ -n "$sdk_cxx_a" ]] && echo "ADDLIB $sdk_cxx_a"
  if [[ -z "$own_cxx" ]]; then
    echo "ADDLIB $cxx_a"
    [[ -n "$cxx_abi" ]] && echo "ADDLIB $cxx_abi"
  fi
  echo "SAVE"
  echo "END"
} > "$mri"
"$llvm_ar" -M < "$mri"
cp "$sdk"/runtime/include/{dart_api.h,dart_native_api.h,dart_tools_api.h,dart_version.h} "$dest/include/"
cp "$here/fl_dart/fl_dart_io.h" "$dest/include/"
cp "$pinned_dir/VERSION" "$dest/VERSION"
# fl-dart-sys checks this against the build's -Zsanitizer. The runtime is not
# in the archive: rustc links its own, and a process holds one.
sanitizer_line=""
[[ "$mode" == aot-nossl ]] && sanitizer_line=$'# dart:io without secure sockets: no BoringSSL is referred to.\n'
case "$sanitizer" in
  asan) sanitizer_line=$'sanitizer=address\n' ;;
  tsan) sanitizer_line=$'sanitizer=thread\n' ;;
esac
gn="$sdk/buildtools/gn"
[[ -x "$gn" ]] || gn="$(command -v gn)" || die "no gn in buildtools or on PATH"
if [[ -n "$apple" ]]; then
  # The frameworks and system libraries are GN's, of what this target links,
  # as NOTICES' list is below: a pin that adds one adds its line.
  # Every line gn gives is written or refused: one this cannot write as a
  # directive (a library given by path, say) stops the build here, rather
  # than leave the link it would have needed short.
  gn_lines() {
    local field="$1" line
    (cd "$sdk" && "$gn" desc "$build_root" "//fl_dart:fl_dart_$base" "$field") \
      || die "gn desc $field failed for //fl_dart:fl_dart_$base"
  }
  # Read into variables first, so that gn's failure stops the build: inside a
  # process substitution it would end only the subshell.
  gn_frameworks="$(gn_lines frameworks)"
  gn_libs="$(gn_lines libs)"
  frameworks=""
  while IFS= read -r line; do
    line="$(echo "$line" | tr -d '[:space:]')"
    [[ -n "$line" ]] || continue
    [[ "$line" =~ ^([A-Za-z0-9_+-]+)\.framework$ ]] \
      || die "gn lists a framework link.txt cannot name: '$line'"
    frameworks+="framework=${BASH_REMATCH[1]}"$'\n'
  done <<<"$gn_frameworks"
  libs=""
  while IFS= read -r line; do
    line="$(echo "$line" | tr -d '[:space:]')"
    [[ -n "$line" ]] || continue
    [[ "$line" =~ ^[A-Za-z0-9_.+-]+$ ]] \
      || die "gn lists a library link.txt cannot name as system=: '$line'"
    libs+="system=$line"$'\n'
  done <<<"$gn_libs"
  frameworks="$(printf '%s' "$frameworks" | sort -u)"
  libs="$(printf '%s' "$libs" | sort -u)"
  [[ -n "$frameworks" ]] || die "gn lists no frameworks for //fl_dart:fl_dart_$base"
  grep -qx 'framework=CoreFoundation' <<<"$frameworks" \
    || die "gn's frameworks for //fl_dart:fl_dart_$base, as read, have no CoreFoundation: $frameworks"
  cat > "$lib/link.txt" <<LINK
# Written by tools/dart-prebuilt/build.sh from $conf at $revision.
static=fl_dart_$base
${sanitizer_line}# No cxx= line: the archive carries the toolchain's libc++ and libc++abi,
# merged in by build.sh, as the SDK's own macOS binaries link them.
$frameworks
$libs
LINK
elif [[ -n "$android" ]]; then
  # Bionic has threads in libc and no libpthread to name. The rest is what GN
  # lists for the target, checked so that a pin that adds one stops here.
  # gn writes its errors to stdout, so what it said goes into the message.
  gn_out="$(cd "$sdk" && "$gn" desc "$build_root" "//fl_dart:fl_dart_$base" libs)" \
    || die "gn desc libs failed for //fl_dart:fl_dart_$base: $gn_out"
  gn_libs="$(printf '%s\n' "$gn_out" | tr -d '[:blank:]' | sort -u | tr '\n' ' ')"
  [[ "$gn_libs" == "android c dl log m " ]] \
    || die "gn lists libraries link.txt does not name for $target: $gn_libs"
  cat > "$lib/link.txt" <<LINK
# Written by tools/dart-prebuilt/build.sh from $conf at $revision.
static=fl_dart_$base
${sanitizer_line}# No cxx= line: the archive carries the SDK's own libc++ and libc++abi,
# compiled into it by the SDK's Android build.
system=dl
system=m
system=log
system=android
LINK
else
  cat > "$lib/link.txt" <<LINK
# Written by tools/dart-prebuilt/build.sh from $conf at $revision.
static=fl_dart_$base
${sanitizer_line}# No cxx= line: the archive carries its own libc++ and libc++abi, merged in by
# build.sh, the way every SDK binary links its C++ runtime statically.
system=dl
system=pthread
system=m
LINK
fi

# NOTICES: the license of everything the archive carries, which a binary
# linking it has to reproduce. The list is GN's, of what this target links,
# so a mode without secure sockets names no BoringSSL and a pin that adds a
# dependency adds its license. Each third_party directory is one entry, its
# license at its top or in its src/; one with neither fails the build.
deps=()
while IFS= read -r d; do deps+=("$d"); done < <(cd "$sdk" && "$gn" desc "$build_root" "//fl_dart:fl_dart_$base" deps --all \
  | sed -n 's#^ *//\(\([^:]*/\)\{0,1\}third_party/[^/:]*\).*#\1#p' | sort -u)
[[ ${#deps[@]} -gt 0 ]] || die "gn lists no third_party dependencies of //fl_dart:fl_dart_$base"
# The toolchain's libc++ and libc++abi, when merged above, are LLVM's, under
# the license of the checkout's copies of them.
if [[ -z "$own_cxx" ]]; then
  deps+=(third_party/libcxx third_party/libcxxabi)
fi
sorted=()
while IFS= read -r d; do sorted+=("$d"); done < <(printf '%s\n' "${deps[@]}" | sort -u)
deps=("${sorted[@]}")
license_of() {
  local d
  for d in "$sdk/$1" "$sdk/$1/src"; do
    for f in LICENSE LICENSE.TXT LICENSE.txt LICENSE.md COPYING; do
      [[ -f "$d/$f" ]] && { echo "$d/$f"; return; }
    done
  done
  return 0
}
{
  echo "The licenses of what lib/$target/$mode/libfl_dart_$base.a carries,"
  echo "built from dart-lang/sdk at $revision."
  for dep in . "${deps[@]}"; do
    file="$(license_of "$dep")"
    [[ -n "$file" ]] || die "no license file in $dep or $dep/src"
    name="Dart SDK"
    [[ "$dep" == . ]] || name="$dep"
    printf '\n================================================================\n'
    file_in_sdk="${file#"$sdk"/}"
    printf '%s (%s)\n\n' "$name" "${file_in_sdk#./}"
    cat "$file"
  done
  if [[ -n "$os_version" ]]; then
    printf '\n================================================================\n'
    printf '%s\n\n' "compiler-rt's os_version_check (the Android NDK's libclang_rt.builtins)"
    echo "Part of the LLVM Project, as libc++ is, and under the same license: the"
    echo "Apache License v2.0 with LLVM Exceptions, whose text is given above for"
    echo "third_party/libcxx."
  fi
} > "$lib/NOTICES"
[[ -z "$os_version" ]] || grep -qx 'third_party/libcxx' < <(printf '%s\n' "${deps[@]}") \
  || die "NOTICES refers to third_party/libcxx's license, which gn's dependencies do not list: ${deps[*]}"
# ICU is the shim's own dependency, in every mode: a list without it is a
# gn output this parse no longer reads. BoringSSL is listed in aot-nossl too,
# rightly: the archive holds its objects, which a link of fl-dart leaves out.
grep -qx 'third_party/icu' < <(printf '%s\n' "${deps[@]}") \
  || die "gn's dependencies of //fl_dart:fl_dart_$base, as read, have no ICU: ${deps[*]}"
echo "build.sh: NOTICES for: Dart SDK ${deps[*]}"

name="fl-dart-prebuilt-$version-$target-$mode"
# Deterministic tarball: the checksum names the content, not the build time.
# GNU tar's flags; a Mac's tar is bsdtar, which has none of --sort and
# --mtime, so there it is Homebrew's gtar.
tar=tar
[[ "$(uname -s)" == Darwin ]] && tar=gtar
command -v "$tar" >/dev/null || die "no $tar: install GNU tar (brew install gnu-tar)"
"$tar" --sort=name --mtime='@0' --owner=0 --group=0 --numeric-owner \
  -C "$stage" -cJf "$out/$name.tar.xz" "$version"
if command -v sha256sum >/dev/null; then
  (cd "$out" && sha256sum "$name.tar.xz" > "$name.tar.xz.sha256")
else
  (cd "$out" && shasum -a 256 "$name.tar.xz" > "$name.tar.xz.sha256")
fi
echo "wrote $out/$name.tar.xz"
