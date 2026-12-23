#!/usr/bin/env bash
# Builds a Flutter app's libapp.so the way `flutter build linux --release`
# does, without the desktop embedding around it: frontend_server over the
# product platform (--aot --tfa), then the release gen_snapshot to an ELF.
#
#   build.sh <flutter-root> <app-dir> <out-dir> [target | kernel]
#
#   target: x86_64-unknown-linux-gnu (default on Linux)
#           | aarch64-unknown-linux-gnu | riscv64gc-unknown-linux-gnu
#           (the other two cross-compiled on an x64 host: Flutter's
#           linux-arm64 gen_snapshot is itself an arm64 binary and it has
#           none for riscv64, so the Dart SDK's x64-to-target one, the same
#           VM revision, is used instead)
#           | aarch64-linux-android (on an x64 Linux host, with Flutter's
#           android-arm64-release gen_snapshot)
#           | aarch64-apple-darwin (default on a Mac, and built on one)
#           | x86_64-pc-windows-msvc | aarch64-pc-windows-msvc (the host's
#           the default on Windows, built there under Git Bash)
#
# On Windows the snapshot is an ELF as on Linux, which fl-dart loads
# itself (Dart_LoadELF_Memory), from the release gen_snapshot of the
# target's architecture: Flutter's windows-<arch>-release one, where the
# cache has it, or FL_GEN_SNAPSHOT=<path>, the stock Dart SDK's
# bin/utils/gen_snapshot.exe of the target's architecture and the pinned
# version, which is the same VM. Its asset platform is windows-<arch>, and
# its code assets go to native_assets/windows/.
#
# For macOS the snapshot is a Mach-O dylib, from the release gen_snapshot
# `flutter build macos` uses, which dyld opens; Flutter's own macOS build
# wraps the same code in an App.framework. It keeps the Linux names below
# (<app>.so, lib/libapp.so): they are what fl-dart looks for, and dyld goes
# by a file's contents, not its name. Its asset platform is darwin, and its
# code assets go to native_assets/macos/.
#   kernel: <out-dir>/<app>.dill instead, for fl-dart's JIT build: the
#           non-product platform, linked in, as `flutter run` compiles in
#           debug mode but in one file. Architecture-independent.
#
# Either way the app's asset bundle goes to <out-dir>/<app>.assets: what a
# Linux bundle keeps in data/flutter_assets (FontManifest.json, fonts, the
# app's own assets, the code assets its packages' build hooks make), from
# `flutter build bundle`, run by bundle.dart. fl-dart run-app finds it
# beside the program.
#
# And <out-dir>/<app>/ is the two laid out as `flutter build linux` lays out
# a bundle, hard links where the file system allows: lib/libapp.so (or
# lib/app.dill) and the code assets beside it, data/flutter_assets, and in
# it the version.json that build writes from the pubspec's name and version. fl-dart run-app takes the
# directory. A plugin reading beside the running executable
# (package_info_plus) finds the app's own files when fl-dart is copied into
# the directory and run from there.
#
# The app's shaders are compiled by fl-shader (crates/fl-shader), which
# stands in for the engine's impellerc: it is built for the host and put
# where the flutter tool runs impellerc from, <flutter-root>/bin/cache/
# artifacts/engine/linux-<host>/impellerc, the stock one kept beside it as
# impellerc.stock. Each run checks the file in place is the one built, so a
# `flutter precache` that put the stock one back is caught, not used.
# FL_SHADER=<path> takes a fl-shader built some other way.
#
# The Flutter release must be the one that pins the VM (its DEPS
# dart_revision equals third_party/dart-prebuilt/*/VERSION's revision);
# anything else makes a snapshot fl-dart refuses by hash. Writes
# <out-dir>/<app>.so.
set -euo pipefail

# Windows, under Git Bash: paths are given to Windows programs as C:/...,
# which bash takes too, and programs are .exe.
windows=
exe=
case "$(uname -s)" in
  MINGW* | MSYS* | CYGWIN*) windows=1; exe=.exe ;;
esac
# A path as a Windows program takes it, and bash too. An empty one, from a
# cd or a mkdir that failed in the argument, fails here, so that the
# assignment it is in stops the script.
native_path() {
  [[ -n "$1" ]] || return 1
  if [[ -n "$windows" ]]; then cygpath -m "$1"; else printf '%s' "$1"; fi
}
flutter_root="$(native_path "$(cd "$1" && pwd)")"
app="$(native_path "$(cd "$2" && pwd)")"
out="$(native_path "$(mkdir -p "$3" && cd "$3" && pwd)")"
# What the host's flutter tool precaches, and the target built by default.
if [[ -n "$windows" ]]; then
  precache=--windows
  # The machine's, not the shell's, which may be x64 emulated on an Arm64
  # machine and told AMD64: the processor's own name says. FL_APP_ARCH
  # (arm64 or x64) names another: an x64 fl-dart's on an Arm64 machine, for
  # the snapshot and code assets it loads.
  case "${FL_APP_ARCH:-${PROCESSOR_IDENTIFIER:-}}" in
    arm64 | ARM*) machine=arm64 ;;
    *) machine=x64 ;;
  esac
  if [[ "$machine" == arm64 ]]; then
    target="${4:-aarch64-pc-windows-msvc}"
  else
    target="${4:-x86_64-pc-windows-msvc}"
  fi
elif [[ "$(uname -s)" == Darwin ]]; then
  # Apple silicon alone: fl-dart has no VM for an Intel Mac, whose
  # KosmicKrisp does not run there either.
  [[ "$(uname -m)" == arm64 ]] \
    || { echo "build.sh: no macOS target for an Intel Mac; fl-dart runs on Apple silicon" >&2; exit 1; }
  precache=--macos
  target="${4:-aarch64-apple-darwin}"
else
  precache=--linux
  target="${4:-x86_64-unknown-linux-gnu}"
fi
name="$(basename "$app")"

apple=
case "$target" in
  x86_64-unknown-linux-gnu) engine=linux-x64-release; platform=linux-x64 ;;
  aarch64-unknown-linux-gnu) engine=linux-arm64-release; cross=arm64; platform=linux-arm64 ;;
  riscv64gc-unknown-linux-gnu) engine=; cross=riscv64; platform=linux-riscv64 ;;
  # Flutter's own gen_snapshot for Android, which runs on the x64 host:
  # `flutter precache --android --no-android_maven` puts it in the cache.
  aarch64-linux-android)
    [[ "$precache" == --linux && "$(uname -m)" == x86_64 ]] \
      || { echo "build.sh: $target is built on an x64 Linux host" >&2; exit 1; }
    target_precache="--android --no-android_maven"
    engine=android-arm64-release/linux-x64; platform=android-arm64 ;;
  aarch64-apple-darwin)
    [[ "$precache" == --macos ]] || { echo "build.sh: $target is built on a Mac" >&2; exit 1; }
    engine=darwin-x64-release; platform=darwin; apple=1 ;;
  x86_64-pc-windows-msvc | aarch64-pc-windows-msvc)
    [[ -n "$windows" ]] || { echo "build.sh: $target is built on Windows" >&2; exit 1; }
    arch="${target%%-*}"
    [[ "$arch" == x86_64 ]] && arch=x64 || arch=arm64
    engine="windows-$arch-release"; platform="windows-$arch" ;;
  # The kernel's code assets are the host's: it is run there.
  kernel)
    engine=
    case "$precache" in
      --macos) platform=darwin ;;
      --windows) platform="windows-$machine" ;;
      *) platform=linux-x64 ;;
    esac ;;
  *) echo "build.sh: unsupported target $target" >&2; exit 1 ;;
esac

cache="$flutter_root/bin/cache"
repo="$(native_path "$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)")"

# fl-shader, as the host's impellerc. A host tool: built without the
# caller's target, flags or toolchain (this runs under `cargo test`, and
# under a cross or sanitizer build), in a target directory of its own.
install_fl_shader() {
  local hosts=() shader dir
  # A Mac's host artifacts are in darwin-x64 on either architecture.
  # Windows's are the architecture of the Dart the flutter tool runs on,
  # which may be x64 on an Arm64 machine: each the cache has is given it.
  if [[ -n "$windows" ]]; then
    # Where the tool has an impellerc, or had one this script moved aside
    # and kept the stock copy of.
    for dir in windows-arm64 windows-x64; do
      [[ -f "$cache/artifacts/engine/$dir/impellerc.exe" || -f "$cache/artifacts/engine/$dir/impellerc.stock.exe" ]] \
        && hosts+=("$dir")
    done
    [[ ${#hosts[@]} -gt 0 ]] || { echo "build.sh: no impellerc.exe in $cache/artifacts/engine; run 'flutter precache $precache' at $flutter_root" >&2; exit 1; }
  else
    case "$(uname -s)/$(uname -m)" in
      Linux/x86_64) hosts=(linux-x64) ;;
      Linux/aarch64) hosts=(linux-arm64) ;;
      Darwin/*) hosts=(darwin-x64) ;;
      *) echo "build.sh: no Flutter host artifacts for $(uname -s) $(uname -m)" >&2; exit 1 ;;
    esac
  fi
  shader="${FL_SHADER:-}"
  if [[ -z "$shader" ]]; then
    (cd "$repo" && env -u RUSTFLAGS -u CARGO_ENCODED_RUSTFLAGS -u RUSTUP_TOOLCHAIN \
      -u CARGO_BUILD_TARGET -u CARGO_TARGET_DIR \
      cargo build --quiet --release -p fl-shader --target-dir "$repo/target/fl-shader")
    shader="$repo/target/fl-shader/release/fl-shader$exe"
  fi
  [[ -x "$shader" ]] || { echo "build.sh: no fl-shader at $shader" >&2; exit 1; }
  for dir in "${hosts[@]}"; do
    install_fl_shader_in "$shader" "$cache/artifacts/engine/$dir"
  done
}

# `install_fl_shader`'s fl-shader as the impellerc in one host's artifacts.
install_fl_shader_in() {
  local shader="$1" dir="$2"
  [[ -d "$dir" ]] || { echo "build.sh: $dir missing; run 'flutter precache $precache' at $flutter_root" >&2; exit 1; }
  # The stock impellerc kept beside it, from whichever stock one is in place:
  # the first install's, or one a Flutter upgrade or `flutter precache` has
  # since unpacked over fl-shader, whose engine the kept one may not be. It
  # is what fl-shader's references are made with, and what the stock
  # engine's runs need back. The copy is what is checked, and is not run:
  # a check of the file in place could see fl-shader another build has just
  # put there, or one that fails to run, and keep it as the stock one. By
  # rename, as below. Windows's are .exe, the stock one impellerc.stock.exe.
  local impellerc="$dir/impellerc$exe" stock="$dir/impellerc.stock$exe"
  if [[ -f "$impellerc" ]] && ! cmp -s "$shader" "$impellerc"; then
    cp -p "$impellerc" "$stock.part.$$"
    if grep -qa fl-shader "$stock.part.$$"; then
      rm -f "$stock.part.$$"
    else
      mv -f "$stock.part.$$" "$stock"
      # The SDK given is changed for every build from it after this one,
      # its own `flutter build` too: said, as nothing else does (#375).
      echo "build.sh: note: $dir's impellerc is now fl-shader, and shader_lib's runtime_effect.glsl" \
        "fl-shader's; a stock 'flutter build' from $flutter_root compiles shaders with them until" \
        "'flutter precache $precache --force' is run there" >&2
    fi
  fi
  # In place by rename, so a build running the old one keeps it whole.
  # Windows refuses to replace a program that is running, but renames it:
  # one another build runs is moved aside first, and left for a later
  # build to remove.
  if ! cmp -s "$shader" "$impellerc"; then
    cp "$shader" "$impellerc.part.$$"
    chmod 0755 "$impellerc.part.$$"
    if ! mv -f "$impellerc.part.$$" "$impellerc" 2>/dev/null; then
      [[ -n "$windows" ]] || { echo "build.sh: could not put fl-shader at $impellerc" >&2; exit 1; }
      mv -f "$impellerc" "$impellerc.old.$$"
      if ! mv -f "$impellerc.part.$$" "$impellerc" 2>/dev/null; then
        rm -f "$impellerc.part.$$"
        # Another build's fl-shader, put there meanwhile, is this one. With
        # none there, the old is put back, so the directory has one.
        if ! cmp -s "$shader" "$impellerc"; then
          [[ -e "$impellerc" ]] || mv -f "$impellerc.old.$$" "$impellerc" || true
          echo "build.sh: could not put fl-shader at $impellerc" >&2
          exit 1
        fi
      fi
    fi
  fi
  # What was moved aside before, once one is in place again.
  if [[ -n "$windows" && -f "$impellerc" ]]; then
    rm -f "$impellerc".old.* 2>/dev/null || true
  fi
  local lib="$repo/crates/fl-shader/shader_lib/flutter/runtime_effect.glsl"
  if ! cmp -s "$lib" "$dir/shader_lib/flutter/runtime_effect.glsl"; then
    mkdir -p "$dir/shader_lib/flutter"
    cp "$lib" "$dir/shader_lib/flutter/runtime_effect.glsl.part.$$"
    mv -f "$dir/shader_lib/flutter/runtime_effect.glsl.part.$$" "$dir/shader_lib/flutter/runtime_effect.glsl"
  fi
}
install_fl_shader

dart="$cache/dart-sdk/bin/dartaotruntime$exe"
fes="$cache/dart-sdk/bin/snapshots/frontend_server_aot.dart.snapshot"
(cd "$app" && "$flutter_root/bin/flutter" pub get >/dev/null)
# The package config pub wrote: for a member of a pub workspace
# (flutter_scene's examples), the workspace's, at the root its
# .dart_tool/pub/workspace_ref.json names relative to that directory, ahead
# of any of the app's own left from before it joined one; otherwise the
# app's own.
packages="$app/.dart_tool/package_config.json"
workspace_ref="$app/.dart_tool/pub/workspace_ref.json"
if [[ -f "$workspace_ref" ]]; then
  workspace_root="$(sed -n 's/.*"workspaceRoot"[[:space:]]*:[[:space:]]*"\([^"]*\)".*/\1/p' "$workspace_ref")"
  # Pub writes it with Windows's separators there, escaped for JSON.
  workspace_root="${workspace_root//\\\\//}"
  workspace_root="${workspace_root//\\//}"
  packages="$(native_path "$(cd "$app/.dart_tool/pub/$workspace_root" && pwd)")/.dart_tool/package_config.json"
fi
[[ -f "$packages" ]] || { echo "build.sh: no package config at $packages after pub get" >&2; exit 1; }

# The architecture a Windows program is built for, from its PE header:
# arm64, x64, or nothing for anything else.
pe_arch() {
  local at machine
  at="$(od -An -tu4 -j60 -N4 "$1" 2>/dev/null | tr -d ' ')"
  [[ -n "$at" ]] || return 0
  machine="$(od -An -tx2 -j$((at + 4)) -N2 "$1" 2>/dev/null | tr -d ' ')"
  case "$machine" in
    aa64) echo arm64 ;;
    8664) echo x64 ;;
  esac
}

# The build hooks are run by the flutter tool's Dart. One for another
# architecture than the target's (an x64 Dart, emulated on an Arm64
# machine) hands a hook that compiles C that Dart's compiler, whose objects
# the target's linker refuses (LNK1112, #375). Said before the build, with
# the packages that have hooks, as the failure names neither. A kernel's
# hooks are run for the host's platform, and the same.
if [[ -n "$windows" && "$platform" == windows-* ]]; then
  tool_arch="$(pe_arch "$cache/dart-sdk/bin/dart$exe")"
  if [[ -n "$tool_arch" && "$tool_arch" != "${platform#windows-}" ]]; then
    hooked=()
    while IFS= read -r root; do
      # A URI's escapes, a space in a user's name as %20, as the path's
      # own characters.
      root="$(printf '%b' "${root//%/\\x}")"
      case "$root" in
        file:///*) root="${root#file:///}" ;;
        # A share: file://server/share/... is //server/share/...
        file://*) root="${root#file:}" ;;
        /* | [A-Za-z]:*) ;;
        *) root="$(dirname "$packages")/$root" ;;
      esac
      [[ -f "$root/hook/build.dart" ]] && hooked+=("$(basename "$root")")
    done < <(sed -n 's/.*"rootUri"[[:space:]]*:[[:space:]]*"\([^"]*\)".*/\1/p' "$packages")
    if [[ ${#hooked[@]} -gt 0 ]]; then
      echo "build.sh: warning: $flutter_root's Dart is $tool_arch and the target $platform: the build hooks of" \
        "${hooked[*]} run under it, and one that compiles C gets $tool_arch's compiler, whose objects" \
        "${platform#windows-}'s linker refuses (LNK1112). An SDK whose Dart is ${platform#windows-} builds them." >&2
    fi
  fi
fi

# `flutter build bundle`, through bundle.dart beside this: the stock one
# picks the assets a pubspec lists for some platforms alone as for Android,
# whatever the target, which leaves a Mac without flutter_scene's shaders.
# Compiled once for this Flutter and kept, put in place by rename as
# fl-shader is, since builds run side by side.
flutter_bundle() {
  local tools="$flutter_root/packages/flutter_tools/.dart_tool/package_config.json"
  local source="$repo/tools/flutter-app/bundle.dart" key snapshot
  # The revision the tool itself was last built at, which names its Dart too.
  [[ -f "$tools" && -f "$cache/flutter_tools.stamp" ]] \
    || { echo "build.sh: the Flutter tool at $flutter_root is not built; run 'flutter --version' there" >&2; return 1; }
  key="$(cat "$cache/flutter_tools.stamp" "$source" | cksum | tr ' ' -)"
  snapshot="$repo/target/flutter-app/bundle-$key.dill"
  if [[ ! -f "$snapshot" ]]; then
    mkdir -p "$repo/target/flutter-app"
    "$cache/dart-sdk/bin/dart$exe" --packages="$tools" --snapshot="$snapshot.part.$$" \
      --snapshot-kind=kernel "$source" || { rm -f "$snapshot.part.$$"; return 1; }
    # One another build compiled meanwhile is the same, its key being the
    # same, and Windows will not replace it while that build runs it.
    if ! mv -f "$snapshot.part.$$" "$snapshot" 2>/dev/null; then
      [[ -f "$snapshot" ]] || { echo "build.sh: could not keep $snapshot" >&2; rm -f "$snapshot.part.$$"; return 1; }
      rm -f "$snapshot.part.$$"
    fi
  fi
  FLUTTER_ROOT="$flutter_root" "$cache/dart-sdk/bin/dart$exe" --packages="$tools" "$snapshot" \
    build bundle "$@"
}

# The asset bundle, both modes. Release, so no kernel_blob.bin rides along.
# For the target's platform: the build hooks make its code assets, which go
# to native_assets/linux/ under the target's key in NativeAssetsManifest.json
# (the kernel is run on the host). For a Mac the tool wraps each in a
# framework, native_assets/<name>.framework, which the manifest names by
# @rpath, and bundle.dart has them made for Apple silicon alone.
rm -rf "$out/$name.assets"
(cd "$app" && flutter_bundle --release --no-pub \
  --target-platform "$platform" --asset-dir "$out/$name.assets" >/dev/null)

# The libraries of the app's classic Windows plugins, the ones a stock
# `flutter build windows` builds from each plugin's windows/CMakeLists.txt
# and puts beside the runner (rive_common_plugin.dll), into
# <out>/<app>.plugins, for the bundle's lib/ (#374). Built with
# windows-plugins/CMakeLists.txt, which gives a plugin the engine's headers
# and not its library: one that calls the engine's C API does not link, and
# is left out, said, with the others built (#289). cmake as on the PATH, its
# generator CMAKE_GENERATOR's or its own default, a Visual Studio one.
windows_plugins() {
  local listed=() failed=() engine_dir="" dir build="$out/$name.plugins-build" plugin file names
  if ! names="$("$cache/dart-sdk/bin/dart$exe" "$repo/tools/flutter-app/windows-plugins/list.dart" \
    "$app/.flutter-plugins-dependencies")"; then
    echo "build.sh: warning: the app's Windows plugins could not be listed from" \
      "$app/.flutter-plugins-dependencies, so none are built" >&2
    return 0
  fi
  mapfile -t listed < <(printf '%s' "$names" | tr -d '\r')
  [[ ${#listed[@]} -gt 0 ]] || return 0
  # The headers and the C++ wrapper are in the engine's debug artifacts,
  # the same for either architecture.
  for dir in "$platform" windows-x64 windows-arm64; do
    if [[ -f "$cache/artifacts/engine/$dir/flutter_windows.h" ]]; then
      engine_dir="$cache/artifacts/engine/$dir"
      break
    fi
  done
  if [[ -z "$engine_dir" ]]; then
    echo "build.sh: warning: no flutter_windows.h in $cache/artifacts/engine, so the Windows plugins" \
      "${listed[*]%%=*} are left out; run 'flutter precache --windows' at $flutter_root" >&2
    return 0
  fi
  # The Visual Studio the flutter tool builds with: the newest with the
  # desktop C++ workload, else Build Tools with the C++ one. A plugin may
  # need a part of it (rive_common's ClangCL) another installed beside it
  # lacks. And its own CMake, as the tool runs, which knows its generator
  # where one on the PATH may be older. CMAKE_GENERATOR, if set, is used
  # instead, with the PATH's cmake.
  # vswhere is where the Visual Studio installer always puts it.
  local generator=() cmake=cmake vswhere="C:/Program Files (x86)/Microsoft Visual Studio/Installer/vswhere.exe"
  if [[ -z "${CMAKE_GENERATOR:-}" && -x "$vswhere" ]]; then
    local workload version vs=""
    for workload in Microsoft.VisualStudio.Workload.NativeDesktop Microsoft.VisualStudio.Workload.VCTools; do
      vs="$("$vswhere" -latest -products '*' -requires "$workload" -format value -property installationPath | tr -d '\r')"
      [[ -n "$vs" ]] && break
    done
    if [[ -n "$vs" ]]; then
      version="$("$vswhere" -path "$vs" -format value -property installationVersion | tr -d '\r')"
      case "${version%%.*}" in
        16) generator=(-G "Visual Studio 16 2019") ;;
        17) generator=(-G "Visual Studio 17 2022") ;;
        18) generator=(-G "Visual Studio 18 2026") ;;
      esac
      [[ ${#generator[@]} -gt 0 ]] && generator+=("-DCMAKE_GENERATOR_INSTANCE=$(native_path "$vs")")
      local bundled
      bundled="$(native_path "$vs")/Common7/IDE/CommonExtensions/Microsoft/CMake/CMake/bin/cmake.exe"
      if [[ -x "$bundled" ]]; then cmake="$bundled"; fi
    fi
  fi
  if ! command -v "$cmake" >/dev/null; then
    echo "build.sh: warning: no cmake on the PATH or with Visual Studio, so the Windows plugins" \
      "${listed[*]%%=*} are left out" >&2
    return 0
  fi
  local arch=()
  case "${CMAKE_GENERATOR:-Visual Studio}" in
    Visual\ Studio*) [[ "$platform" == windows-arm64 ]] && arch=(-A ARM64) || arch=(-A x64) ;;
  esac
  rm -rf "$build" "$build.log"
  mkdir -p "$out/$name.plugins"
  for plugin in "${listed[@]}"; do
    if "$cmake" -S "$repo/tools/flutter-app/windows-plugins" -B "$build/${plugin%%=*}" \
        ${generator[@]+"${generator[@]}"} "${arch[@]}" \
        "-DFLUTTER_ENGINE_DIR=$engine_dir" "-DFLUTTER_TARGET_PLATFORM=$platform" \
        "-DFL_PLUGIN=$plugin" >>"$build.log" 2>&1 \
      && "$cmake" --build "$build/${plugin%%=*}" --config Release --target fl_plugin >>"$build.log" 2>&1; then
      # A plugin may ship nothing here: jni, with no Java to build for. One
      # that names a file it did not make is left out whole, as is one that
      # did not build.
      local staged="$build/${plugin%%=*}/staged" whole=1
      mkdir -p "$staged"
      while IFS= read -r file; do
        file="${file%$'\r'}"
        if [[ -n "$file" ]] && ! cp -f "$file" "$staged/" >>"$build.log" 2>&1; then whole=; fi
      done <"$build/${plugin%%=*}/plugin.files"
      if [[ -z "$whole" ]]; then
        failed+=("${plugin%%=*}")
        continue
      fi
      for file in "$staged"/*; do
        if [[ -f "$file" ]]; then cp -f "$file" "$out/$name.plugins/"; fi
      done
    else
      failed+=("${plugin%%=*}")
    fi
  done
  if [[ ${#failed[@]} -gt 0 ]]; then
    echo "build.sh: warning: the Windows plugins ${failed[*]} did not build and are left out (see" \
      "$build.log); fl-dart does not host one that calls the engine's C API (#289)" >&2
  fi
}
rm -rf "$out/$name.plugins" "$out/$name.plugins-build" "$out/$name.plugins-build.log"
if [[ "$platform" == windows-* ]]; then windows_plugins; fi
# For Android the tool puts code assets in native_assets/jniLibs, under the
# manifest key android_arm64, where neither bundle below nor fl-assets
# looks: an app with any is refused rather than built without them (#319).
if [[ "$platform" == android-* ]]; then
  if [[ -d "$out/$name.assets/native_assets/jniLibs" ]] \
    || ! grep -q '"native-assets":{}' "$out/$name.assets/NativeAssetsManifest.json" 2>/dev/null; then
    echo "build.sh: $name has code assets, which fl-dart does not load on Android yet" >&2
    exit 1
  fi
fi
# version.json, as flutter_tools' getVersionInfo writes it for a Linux
# build: the app's name, and its version and build number where the
# pubspec states them (`version: 1.2.3+4`). `build bundle` writes none.
app_name="$(sed -n 's/^name:[[:space:]]*\([A-Za-z0-9_]*\).*/\1/p' "$app/pubspec.yaml" | head -n 1)"
app_version="$(sed -n 's/^version:[[:space:]]*\([0-9A-Za-z.+-]*\).*/\1/p' "$app/pubspec.yaml" | head -n 1)"
version_json="{\"app_name\":\"$app_name\""
if [[ -n "$app_version" ]]; then
  version_json+=",\"version\":\"${app_version%%+*}\""
  [[ "$app_version" == *+* ]] && version_json+=",\"build_number\":\"${app_version#*+}\""
fi
version_json+=",\"package_name\":\"$app_name\"}"
printf '%s' "$version_json" > "$out/$name.assets/version.json"
# The bundle: <out>/<app>/lib/<program> and data/flutter_assets, linked to
# the two above rather than copied where the file system allows.
bundle() {
  rm -rf "${out:?}/$name"
  mkdir -p "$out/$name/lib" "$out/$name/data"
  cp -al "$out/$name.assets" "$out/$name/data/flutter_assets" 2>/dev/null ||
    cp -a "$out/$name.assets" "$out/$name/data/flutter_assets"
  ln -f "$1" "$out/$name/lib/$2" 2>/dev/null || cp -f "$1" "$out/$name/lib/$2"
  # The code assets in lib/ too, where `flutter build linux` puts them: a
  # bare name given to DynamicLibrary.open is found there through fl-dart's
  # RUNPATH, $ORIGIN/lib, as through the engine library's in a stock bundle.
  # On a Mac each is a framework, which dyld finds by @rpath in fl-dart's
  # rpath, @executable_path/lib, as Linux's is found by its RUNPATH.
  local asset
  if [[ "$platform" == darwin ]]; then
    for asset in "$out/$name.assets/native_assets/"*.framework; do
      [[ -d "$asset" ]] || continue
      cp -R "$asset" "$out/$name/lib/"
    done
    return
  fi
  # Windows finds a bare name beside the program, not in lib/: there they
  # are for a fl-dart copied into lib/ or found by a full path.
  local kind=linux
  [[ "$platform" == windows-* ]] && kind=windows
  for asset in "$out/$name.assets/native_assets/$kind/"*; do
    [[ -f "$asset" ]] || continue
    ln -f "$asset" "$out/$name/lib/" 2>/dev/null || cp -f "$asset" "$out/$name/lib/"
  done
  # The Windows plugins' libraries, which a stock runner keeps in its own
  # directory, in lib/plugins/: fl-dart loads each there by its whole path
  # when it opens the app, and a bare name is then found among those loaded.
  # Apart, so that nothing else of the bundle's is loaded that way.
  for asset in "$out/$name.plugins/"*; do
    [[ -f "$asset" ]] || continue
    mkdir -p "$out/$name/lib/plugins"
    ln -f "$asset" "$out/$name/lib/plugins/" 2>/dev/null || cp -f "$asset" "$out/$name/lib/plugins/"
  done
}

# The Dart plugin registrant `flutter build bundle` generated, compiled in as
# flutter_tools' compile.dart does, for the engine to run before `main`:
# it binds a plugin's Dart implementation for Linux (path_provider_linux,
# shared_preferences_linux) to its platform interface. None for an app
# with no plugins. For Android it binds the plugin's Android implementation,
# which expects Flutter's Java embedding: fl-dart has none, so its calls go
# unanswered (#319).
registrant="$app/.dart_tool/flutter_build/dart_plugin_registrant.dart"
plugins=()
if [[ -f "$registrant" ]]; then
  # file:///C:/... on Windows.
  url="file://$registrant"
  [[ -z "$windows" ]] || url="file:///$registrant"
  plugins=(--source "$url"
    --source package:flutter/src/dart_plugin_registrant.dart
    "-Dflutter.dart_plugin_registrant=$url")
fi

if [[ "$target" == kernel ]]; then
  sdk_root="$cache/artifacts/engine/common/flutter_patched_sdk"
  for f in "$dart" "$fes" "$sdk_root/platform_strong.dill"; do
    [[ -e "$f" ]] || { echo "build.sh: $f missing; run 'flutter precache $precache' at $flutter_root" >&2; exit 1; }
  done
  "$dart" "$fes" \
    --sdk-root "$sdk_root/" --target=flutter --no-print-incremental-dependencies \
    -Ddart.vm.profile=false -Ddart.vm.product=false \
    --link-platform \
    --packages "$packages" \
    ${plugins[@]+"${plugins[@]}"} \
    --output-dill "$out/$name.dill" \
    "$app/lib/main.dart" >/dev/null
  bundle "$out/$name.dill" app.dill
  echo "wrote $out/$name.dill and the bundle $out/$name"
  exit 0
fi

work="$(native_path "$(mktemp -d)")"
trap 'rm -rf "$work"' EXIT

sdk_root="$cache/artifacts/engine/common/flutter_patched_sdk_product"
gen_snapshot="$cache/artifacts/engine/$engine/gen_snapshot$exe"
# Windows's for the target's architecture, which the cache has only for the
# host's: the stock Dart SDK's, named, where it is not.
if [[ -n "$windows" && -n "${FL_GEN_SNAPSHOT:-}" ]]; then
  gen_snapshot="$(native_path "$FL_GEN_SNAPSHOT")"
fi
if [[ -n "$windows" && ! -e "$gen_snapshot" ]]; then
  echo "build.sh: no $gen_snapshot; run 'flutter precache --windows' on an $arch machine, or set FL_GEN_SNAPSHOT to the pinned Dart SDK's bin/utils/gen_snapshot.exe for $arch" >&2
  exit 1
fi
# A Mac's is named for the architecture it compiles for, as flutter_tools
# runs it; the binary itself is universal.
[[ -z "$apple" ]] || gen_snapshot="$cache/artifacts/engine/$engine/gen_snapshot_arm64"
if [[ -n "${cross:-}" && ( "$(uname -m)" == x86_64 || -z "$engine" ) ]]; then
  [[ "$(uname -m)" == x86_64 ]] || { echo "build.sh: $target is cross-compiled on an x64 host only" >&2; exit 1; }
  # dartdev fetches its cross gen_snapshot on the first cross compile.
  sdk="$cache/dart-sdk"
  version="$(cat "$sdk/version")"
  gen_snapshot="$HOME/.dart/dartdev/sdk_cache/$version/gen_snapshot_linux_x64_linux_$cross"
  if [[ ! -x "$gen_snapshot" ]]; then
    echo 'void main() {}' > "$work/stub.dart"
    "$sdk/bin/dart" compile aot-snapshot --target-os linux --target-arch "$cross" \
      "$work/stub.dart" -o "$work/stub.aot" >/dev/null
  fi
  [[ -x "$gen_snapshot" ]] || { echo "build.sh: dartdev left no cross gen_snapshot at $gen_snapshot" >&2; exit 1; }
fi
[[ -e "$gen_snapshot" ]] \
  || { echo "build.sh: $gen_snapshot missing; run 'flutter precache ${target_precache:-$precache}' at $flutter_root" >&2; exit 1; }
for f in "$dart" "$fes" "$sdk_root/platform_strong.dill"; do
  [[ -e "$f" ]] || { echo "build.sh: $f missing; run 'flutter precache $precache' at $flutter_root" >&2; exit 1; }
done

"$dart" "$fes" \
  --sdk-root "$sdk_root/" --target=flutter --no-print-incremental-dependencies \
  -Ddart.vm.profile=false -Ddart.vm.product=true \
  --aot --tfa \
  --packages "$packages" \
  ${plugins[@]+"${plugins[@]}"} \
  --output-dill "$work/app.dill" \
  "$app/lib/main.dart"
if [[ -n "$apple" ]]; then
  # A Mach-O dylib, which dyld opens, written as a new file: macOS keeps a
  # signed binary's signature with its file, and one rewritten in place can
  # be killed when it is next mapped.
  rm -f "$out/$name.so"
  "$gen_snapshot" --deterministic --snapshot_kind=app-aot-macho-dylib --macho="$out/$name.so" --strip "$work/app.dill"
else
  "$gen_snapshot" --deterministic --snapshot_kind=app-aot-elf --elf="$out/$name.so" --strip "$work/app.dill"
fi
bundle "$out/$name.so" libapp.so
echo "wrote $out/$name.so and the bundle $out/$name"
