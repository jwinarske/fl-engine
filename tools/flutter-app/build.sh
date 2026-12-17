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
#           | aarch64-apple-darwin (default on a Mac, and built on one)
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

flutter_root="$(cd "$1" && pwd)"
app="$(cd "$2" && pwd)"
out="$(mkdir -p "$3" && cd "$3" && pwd)"
# What the host's flutter tool precaches, and the target built by default.
if [[ "$(uname -s)" == Darwin ]]; then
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
  aarch64-apple-darwin)
    [[ "$precache" == --macos ]] || { echo "build.sh: $target is built on a Mac" >&2; exit 1; }
    engine=darwin-x64-release; platform=darwin; apple=1 ;;
  # The kernel's code assets are the host's: it is run there.
  kernel) engine=; if [[ "$precache" == --macos ]]; then platform=darwin; else platform=linux-x64; fi ;;
  *) echo "build.sh: unsupported target $target" >&2; exit 1 ;;
esac

cache="$flutter_root/bin/cache"
repo="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"

# fl-shader, as the host's impellerc. A host tool: built without the
# caller's target, flags or toolchain (this runs under `cargo test`, and
# under a cross or sanitizer build), in a target directory of its own.
install_fl_shader() {
  local host shader dir
  # A Mac's host artifacts are in darwin-x64 on either architecture.
  case "$(uname -s)/$(uname -m)" in
    Linux/x86_64) host=linux-x64 ;;
    Linux/aarch64) host=linux-arm64 ;;
    Darwin/*) host=darwin-x64 ;;
    *) echo "build.sh: no Flutter host artifacts for $(uname -s) $(uname -m)" >&2; exit 1 ;;
  esac
  shader="${FL_SHADER:-}"
  if [[ -z "$shader" ]]; then
    (cd "$repo" && env -u RUSTFLAGS -u CARGO_ENCODED_RUSTFLAGS -u RUSTUP_TOOLCHAIN \
      -u CARGO_BUILD_TARGET -u CARGO_TARGET_DIR \
      cargo build --quiet --release -p fl-shader --target-dir "$repo/target/fl-shader")
    shader="$repo/target/fl-shader/release/fl-shader"
  fi
  [[ -x "$shader" ]] || { echo "build.sh: no fl-shader at $shader" >&2; exit 1; }
  dir="$cache/artifacts/engine/$host"
  [[ -d "$dir" ]] || { echo "build.sh: $dir missing; run 'flutter precache $precache' at $flutter_root" >&2; exit 1; }
  # The stock impellerc kept beside it, from whichever stock one is in place:
  # the first install's, or one a Flutter upgrade or `flutter precache` has
  # since unpacked over fl-shader, whose engine the kept one may not be. It
  # is what fl-shader's references are made with, and what the stock
  # engine's runs need back. The copy is what is checked, and is not run:
  # a check of the file in place could see fl-shader another build has just
  # put there, or one that fails to run, and keep it as the stock one. By
  # rename, as below.
  if [[ -f "$dir/impellerc" ]] && ! cmp -s "$shader" "$dir/impellerc"; then
    cp -p "$dir/impellerc" "$dir/impellerc.stock.part.$$"
    if grep -qa fl-shader "$dir/impellerc.stock.part.$$"; then
      rm -f "$dir/impellerc.stock.part.$$"
    else
      mv -f "$dir/impellerc.stock.part.$$" "$dir/impellerc.stock"
    fi
  fi
  # In place by rename, so a build running the old one keeps it whole.
  if ! cmp -s "$shader" "$dir/impellerc"; then
    cp "$shader" "$dir/impellerc.part.$$"
    chmod 0755 "$dir/impellerc.part.$$"
    mv -f "$dir/impellerc.part.$$" "$dir/impellerc"
  fi
  local lib="$repo/crates/fl-shader/shader_lib/flutter/runtime_effect.glsl"
  if ! cmp -s "$lib" "$dir/shader_lib/flutter/runtime_effect.glsl"; then
    mkdir -p "$dir/shader_lib/flutter"
    cp "$lib" "$dir/shader_lib/flutter/runtime_effect.glsl.part.$$"
    mv -f "$dir/shader_lib/flutter/runtime_effect.glsl.part.$$" "$dir/shader_lib/flutter/runtime_effect.glsl"
  fi
}
install_fl_shader

dart="$cache/dart-sdk/bin/dartaotruntime"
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
  packages="$(cd "$app/.dart_tool/pub/$workspace_root" && pwd)/.dart_tool/package_config.json"
fi
[[ -f "$packages" ]] || { echo "build.sh: no package config at $packages after pub get" >&2; exit 1; }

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
    "$cache/dart-sdk/bin/dart" --packages="$tools" --snapshot="$snapshot.part.$$" \
      --snapshot-kind=kernel "$source" || { rm -f "$snapshot.part.$$"; return 1; }
    mv -f "$snapshot.part.$$" "$snapshot"
  fi
  FLUTTER_ROOT="$flutter_root" "$cache/dart-sdk/bin/dart" --packages="$tools" "$snapshot" \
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
  for asset in "$out/$name.assets/native_assets/linux/"*; do
    [[ -f "$asset" ]] || continue
    ln -f "$asset" "$out/$name/lib/" 2>/dev/null || cp -f "$asset" "$out/$name/lib/"
  done
}

# The Dart plugin registrant `flutter build bundle` generated, compiled in as
# flutter_tools' compile.dart does, for the engine to run before `main`:
# it binds a plugin's Dart implementation for Linux (path_provider_linux,
# shared_preferences_linux) to its platform interface. None for an app
# with no plugins.
registrant="$app/.dart_tool/flutter_build/dart_plugin_registrant.dart"
plugins=()
if [[ -f "$registrant" ]]; then
  plugins=(--source "file://$registrant"
    --source package:flutter/src/dart_plugin_registrant.dart
    "-Dflutter.dart_plugin_registrant=file://$registrant")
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

work="$(mktemp -d)"
trap 'rm -rf "$work"' EXIT

sdk_root="$cache/artifacts/engine/common/flutter_patched_sdk_product"
gen_snapshot="$cache/artifacts/engine/$engine/gen_snapshot"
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
for f in "$dart" "$fes" "$sdk_root/platform_strong.dill" "$gen_snapshot"; do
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
