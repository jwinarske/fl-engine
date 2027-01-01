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
# stands in for the engine's impellerc. The build runs in a copy of the
# Flutter SDK given, target/sdk/<key>, its files hard links to the given
# one's, and fl-shader is put where the flutter tool runs impellerc from in
# the copy, bin/cache/artifacts/engine/<host>/impellerc, the stock one kept
# beside it as impellerc.stock. The given SDK is not changed, past its tool
# brought up to date as any of its commands would: a stock
# `flutter build` from it compiles with the stock impellerc. Each run checks
# the file in place is the one built. FL_SHADER=<path> takes a fl-shader
# built some other way.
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

repo="$(native_path "$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)")"

# fl-engine's own copy of the Flutter SDK given, its files hard links to
# the given one's where the file system allows, and the given SDK left as
# it is, for stock builds from it (#375). fl-shader goes in the copy, as
# its impellerc. The build hooks that compile Flutter GPU shader bundles
# find impellerc beside the Dart they run on, and are given no environment
# that could say otherwise, so it is the SDK the build runs in that must
# have fl-shader. One copy for each state of the given SDK: its place, its
# revision, its engine's, its tool's, and the engine artifacts it has, so
# that a later `flutter precache` there makes a new one. Old ones are left,
# a few MB each where linked: removing target/sdk removes them all. Every
# file this script changes in a copy is replaced by rename, which leaves
# the given SDK's link alone.
given_root="$flutter_root"
sdk_part=
sdk_making=
sdk_toucher=
sdk_own=
building=
work=
# What the build is at, and a file of what its tool says on stdout, shown
# only where the build stops there: some tools say there what failed.
step="starting"
said=
at() {
  step="$1"
  : 2>/dev/null >"$said" || true
}
# However the build ends. One that fails tells its exit code and what it was
# at, since a tool that crashes says nothing itself; one ended by a signal
# does not. Its scratch directory and its part of an SDK copy go. A build in
# a copy of its own leaves the app's package config naming the given SDK, not
# the copy it removes.
leave() {
  # Each step best effort, and the build's own status kept: one file held
  # open, on Windows, does not fail a build that succeeded.
  local status=$?
  set +e
  # Nobody reading what it tells does not stop the cleaning up.
  trap '' PIPE
  if ((status != 0)); then
    if [[ -n "$said" && -s "$said" ]]; then cat "$said" >&2; fi
    echo "build.sh: stopped with exit code $status while $step" >&2
  fi
  if [[ -n "$said" ]]; then rm -f "$said" 2>/dev/null; fi
  if [[ -n "$work" ]]; then rm -rf "$work" 2>/dev/null; fi
  if declare -F making_stop >/dev/null; then making_stop; fi
  if [[ -n "$building" ]]; then rm -f "$building" 2>/dev/null; fi
  if [[ -n "$sdk_part" ]]; then
    if [[ -n "$sdk_own" && -f "${app:-}/pubspec.yaml" ]]; then
      (cd "$app" && "$given_root/bin/flutter" pub get >/dev/null 2>&1)
    fi
    rm -rf "$sdk_part" 2>/dev/null
  fi
  exit "$status"
}
trap leave EXIT
said="$(mktemp)"
# Written to from the app's directory too.
[[ "$said" == /* ]] || said="$PWD/$said"
# The key of the given SDK's state: its place, its revision and any local
# changes to it, its engine's, its cache's stamps but the update check's,
# which changes on its own, and its artifacts' files, their sizes and times
# (not their links, which a copy adds to), so that a precache that mends
# one in place makes a new copy.
# Each file under $1, through symbolic links: its path, size and time, in
# a form no locale or age changes (GNU stat, else a Mac's).
files_state() {
  # One unreadable, or gone meanwhile (a precache replacing it), is left
  # out rather than ending the build.
  if stat -c %s / >/dev/null 2>&1; then
    find -L "$1" -type f -exec stat -c '%n %s %Y' {} + 2>/dev/null || true
  else
    find -L "$1" -type f -exec stat -f '%N %z %m' {} + 2>/dev/null || true
  fi | LC_ALL=C sort
}
sdk_key() {
  { printf '%s\n' "$given_root"
    # Its own repository's, not one it is unpacked inside.
    if [[ -e "$given_root/.git" ]]; then
      GIT_OPTIONAL_LOCKS=0 git -C "$given_root" rev-parse HEAD 2>/dev/null || true
      GIT_OPTIONAL_LOCKS=0 git -C "$given_root" status --porcelain 2>/dev/null || true
      # And what they are, not their names alone.
      GIT_OPTIONAL_LOCKS=0 git -C "$given_root" diff HEAD 2>/dev/null | cksum || true
      GIT_OPTIONAL_LOCKS=0 git -C "$given_root" ls-files -o --exclude-standard 2>/dev/null \
        | while IFS= read -r f; do cksum "$given_root/$f" 2>/dev/null || true; done
    fi
    # What the tool is rebuilt with, when it is.
    printf '%s\n' "${FLUTTER_TOOL_ARGS:-}"
    cat "$given_root/bin/internal/engine.version" 2>/dev/null || true
    (cd "$given_root/bin/cache" && for f in *.stamp; do
      [[ -f "$f" && "$f" != flutter_version_check.stamp ]] && { printf '%s ' "$f"; cat "$f"; echo; }
    done; true)
    files_state "$given_root/bin/cache/artifacts"
    # Its Dart, which runs the build hooks: one fetched again for another
    # architecture under the same engine's stamps is another copy's.
    cksum "$given_root/bin/cache/dart-sdk/bin/dart$exe" 2>/dev/null || true
  } | cksum | tr ' ' -
}
# Whether the build $1 has ended: a pid that names no process. One that is
# not ours to signal is taken to be running.
build_ended() {
  local err
  [[ -n "$1" ]] || return 1
  err="$(kill -0 "$1" 2>&1)" && return 1
  [[ "$err" != *ermitted* ]]
}
# Renames the directory $1 to $2, failing where $2 is there: rename(2), by
# perl, there on Linux, a Mac and Git for Windows, or GNU mv's -T; a plain
# mv moves a directory into one there.
rename_dir() {
  if command -v perl >/dev/null 2>&1; then
    perl -e 'rename($ARGV[0], $ARGV[1]) or exit 1' "$1" "$2"
  else
    mv -T "$1" "$2" 2>/dev/null
  fi
}
# The copy of the given SDK for its state, at target/sdk/<key>/sdk. A build
# that finds none waits up to half an hour for one another build is making,
# and otherwise makes one of its own and offers it there by one rename,
# which fails where another build's is there first; one that loses keeps
# to the one there. A copy offered is never removed: it may be in use.
# Whether a build with a lower pid than this one's is making the copy
# <base> $1: says so in a file touched in the last two minutes.
lower_making() {
  local f pid
  for f in "$1".making.*; do
    pid="${f##*.}"
    if [[ -e "$f" && "$pid" =~ ^[0-9]+$ ]] && ((pid < $$)) && ! build_ended "$pid" \
      && [[ -n "$(find "$f" -maxdepth 0 -mmin -2 2>/dev/null)" ]]; then
      return 0
    fi
  done
  return 1
}
# Whether the copy $1 is there whole: its marker, written last, and its
# tool, Dart and artifacts, which a removal of it, stopped part way, may
# have taken.
copy_whole() {
  [[ -f "$1/.fl-engine-copy" && -f "$1/bin/flutter" && -d "$1/bin/cache/dart-sdk" \
    && -d "$1/bin/cache/artifacts/engine" ]]
}
# This build's <key>.making.<pid> for the copy <base> $1, and the job
# touching it while the build runs; and their end. The job touches it only
# while it is there, so that it never brings one back.
making_start() {
  [[ -z "$sdk_making" ]] || return 0
  sdk_making="$1.making.$$"
  : >"$sdk_making"
  (while kill -0 $$ 2>/dev/null && [[ -e "$sdk_making" ]]; do touch -c "$sdk_making" 2>/dev/null; sleep 30; done) \
    </dev/null >/dev/null 2>&1 &
  sdk_toucher=$!
}
making_stop() {
  if [[ -n "$sdk_making" ]]; then rm -f "$sdk_making" 2>/dev/null; fi
  if [[ -n "$sdk_toucher" ]]; then kill "$sdk_toucher" 2>/dev/null; wait "$sdk_toucher" 2>/dev/null || true; fi
  sdk_making=
  sdk_toucher=
  return 0
}
check_stamps() {
  # Its artifacts for this build, those of the engine it names: not
  # fetched here, where a copy's files could be rewritten through their
  # links while a build runs from one.
  # The host's release artifacts only for a target built with their
  # gen_snapshot: a kernel, a cross build from x64 (dartdev's) and a
  # Windows one given FL_GEN_SNAPSHOT need what flutter_sdk holds.
  local engine_stamp stamp have
  engine_stamp="$(cat "$given_root/bin/cache/engine.stamp" 2>/dev/null || true)"
  local stamps=(flutter_sdk font-subset)
  if [[ "${target_precache:-}" == *--android* ]]; then
    stamps+=(android-sdk)
  elif [[ -n "$engine" ]] && ! [[ -n "$windows" && -n "${FL_GEN_SNAPSHOT:-}" ]] \
    && ! [[ -n "${cross:-}" && "$(uname -m)" == x86_64 ]]; then
    stamps+=("${precache#--}-sdk")
  fi
  for stamp in "${stamps[@]}"; do
    have="$(cat "$given_root/bin/cache/$stamp.stamp" 2>/dev/null || true)"
    if [[ -z "$have" ]]; then
      echo "build.sh: $given_root has no $stamp artifacts; run 'flutter precache $precache ${target_precache:-}' there" >&2
      exit 1
    elif [[ "$have" != "$engine_stamp" ]]; then
      echo "build.sh: $given_root's $stamp artifacts are not its engine's; run 'flutter precache $precache ${target_precache:-}' there" >&2
      exit 1
    fi
  done
}
private_sdk() {
  local key base dir f part pid age making waited=0 d target gitdir
  # One of these copies, given: used as it is.
  if [[ -f "$given_root/.fl-engine-copy" ]]; then
    return 0
  fi
  [[ -d "$given_root/bin/cache/artifacts/engine" ]] \
    || { echo "build.sh: no engine artifacts in $given_root/bin/cache; run 'flutter precache $precache' there" >&2; exit 1; }
  key="$(sdk_key)"
  # Short: the SDK's own paths are long, and Windows's limit is 260.
  base="$repo/target/sdk/$key"
  dir="$base/sdk"
  # A build making a copy says so in <key>.making.<pid>, from before it
  # copies until its copy is offered or kept to itself; its part is
  # <key>.part.<pid>. Parts of builds that ended without removing them go,
  # a day after they were begun or made: a pid from another container or
  # runtime looks ended here.
  for part in "$repo"/target/sdk/*.part.*; do
    [[ -e "$part" ]] || continue
    pid="${part##*.}"
    age="${part%.part.*}.making.$pid"
    [[ -e "$age" ]] || age="$part/.fl-engine-copy"
    [[ -e "$age" ]] || age="$part"
    if build_ended "$pid" && [[ -n "$(find "$age" -maxdepth 0 -mmin +1440 2>/dev/null)" ]]; then
      rm -rf "$part" 2>/dev/null || true
      rm -f "${part%.part.*}.making.$pid" 2>/dev/null || true
    fi
  done
  for f in "$repo"/target/sdk/*.making.*; do
    if [[ -e "$f" ]] && build_ended "${f##*.}" && [[ ! -e "${f%.making.*}.part.${f##*.}" ]]; then
      rm -f "$f" 2>/dev/null || true
    fi
  done
  # One another build is making: waited for, rather than each copying.
  # Each build that finds none says so first, in a file it touches while
  # it runs (one untouched for two minutes is a build's that ended, its
  # pid perhaps another program's by now); of those that do at once, the
  # one with the lowest pid copies and the others wait for it, so that no
  # two wait on each other.
  if ! copy_whole "$dir"; then
    mkdir -p "$repo/target/sdk"
    making_start "$base"
  fi
  # Checked again after this build brings the given SDK up to date, which
  # takes a while: a build that said so meanwhile, with a lower pid,
  # copies instead.
  while :; do
    while ! copy_whole "$dir" && ((waited < 1800)) && lower_making "$base"; do
      sleep 1
      waited=$((waited + 1))
    done
    if copy_whole "$dir"; then
      making_stop
      check_stamps
      break
    fi
    # The given SDK brought up to date by its own tool before it is
    # copied, as any of its commands would: its Dart, its tool and the
    # stamps naming them. A copy of one that is not would update them
    # itself, and some of those files are written in place, through the
    # links, into the given SDK. Which may change its key.
    "$given_root/bin/flutter" --version >"$said" 2>&1 \
      || { echo "build.sh: the Flutter tool at $given_root does not run; run 'flutter --version' there" >&2; exit 1; }
    at "$step"
    check_stamps
    # Its key again, which bringing it up to date may have changed: the
    # copy made again under that one.
    if [[ "$(sdk_key)" != "$key" ]]; then
      making_stop
      sdk_again=1
      return 0
    fi
    ((waited < 1800)) && lower_making "$base" || break
  done
  if ! copy_whole "$dir"; then
    sdk_part="$base.part.$$"
    making_start "$base"
    # On a Mac, clones (APFS's copy on write: its cp makes no hard links);
    # elsewhere hard links, where cp can make one from here to the given
    # SDK; else the whole of it. A link copy that fails (a file the flutter
    # tool makes and renames away meanwhile, its stamp's .tmp, or one it
    # may not link) is tried once more, then made whole.
    local flags=-a whole=-a probe="$repo/target/sdk/.probe.$$" try
    if [[ "$(uname -s)" == Darwin ]]; then
      cp -c "$given_root/bin/flutter" "$probe" 2>/dev/null && flags=-ac
    else
      cp -l "$given_root/bin/flutter" "$probe" 2>/dev/null && flags=-al
    fi
    rm -f "$probe"
    # On Windows a symbolic link in the given SDK (a Flutter checkout has
    # two, where git makes them) is followed, and what it names copied or
    # linked in its place: Git Bash's cp cannot make one there, and fails.
    if [[ -n "$windows" ]]; then
      whole=-aL
      [[ "$flags" == -a ]] || flags="${flags}L"
    fi
    if [[ "$flags" != -a ]]; then
      for try in 1 2; do
        cp "$flags" "$given_root/." "$sdk_part" 2>/dev/null && break
        rm -rf "$sdk_part" 2>/dev/null || true
        ((try == 1)) || flags=-a
      done
    fi
    if [[ "$flags" == -a ]]; then
      echo "build.sh: note: $given_root cannot be linked from $repo/target, so it is copied whole;" \
        "old copies in $repo/target/sdk can be removed" >&2
      if ! cp "$whole" "$given_root/." "$sdk_part" 2>/dev/null; then
        rm -rf "$sdk_part" 2>/dev/null || true
        cp "$whole" "$given_root/." "$sdk_part"
      fi
    fi
    # A directory of the cache the given SDK has by a symbolic link (on a
    # volume of its own, say) is the same directory in the copy: copied
    # there too, so that the copy's changes stay in it.
    for d in "$sdk_part/bin" "$sdk_part/bin/cache" "$sdk_part/bin/cache/artifacts" \
      "$sdk_part/bin/cache/artifacts/engine" "$sdk_part"/bin/cache/artifacts/engine/*; do
      [[ -L "$d" ]] || continue
      # From the given SDK's own place, a relative link's included.
      target="$(cd "$given_root/${d#"$sdk_part"/}" && pwd -P)" \
        || { echo "build.sh: cannot follow $given_root/${d#"$sdk_part"/}" >&2; exit 1; }
      rm -f "$d"
      cp -al "$target/." "$d" 2>/dev/null || { rm -rf "$d" 2>/dev/null || true; cp -a "$target/." "$d"; }
    done
    # What the tool writes in place, which a link would carry back to the
    # given SDK: its cache's stamps, records, realm and locks, its
    # snapshot, and what rebuilding it writes, its packages' lock and
    # .dart_tool; and the artifacts it fetches by stamps not the engine's
    # (the Material fonts, Gradle's wrapper), small. Copies of their own.
    while IFS= read -r f; do
      [[ -f "$f" ]] || continue
      # Windows refuses to replace a link to a file a program has open
      # from the given SDK: said, and the build goes on.
      if ! { cp -p "$f" "$f.own" && mv -f "$f.own" "$f"; } 2>/dev/null; then
        rm -f "$f.own" 2>/dev/null || true
        echo "build.sh: warning: $f could not be made the copy's own; close what runs from $given_root" >&2
      fi
    done < <(
      for f in "$sdk_part"/bin/cache/*.stamp "$sdk_part"/bin/cache/*.json "$sdk_part"/bin/cache/*.realm \
        "$sdk_part"/bin/cache/*.lock "$sdk_part"/bin/cache/lockfile "$sdk_part"/bin/cache/flutter_tools.snapshot \
        "$sdk_part"/packages/flutter_tools/pubspec.lock; do
        printf '%s\n' "$f"
      done
      for d in packages/flutter_tools/.dart_tool bin/cache/artifacts/material_fonts bin/cache/artifacts/gradle_wrapper; do
        [[ ! -d "$sdk_part/$d" ]] || find "$sdk_part/$d" -type f
      done
    )
    # A submodule's .git, a file naming its repository by a relative path,
    # names it from the copy too.
    if [[ -f "$sdk_part/.git" ]]; then
      gitdir="$(git -C "$given_root" rev-parse --absolute-git-dir 2>/dev/null || true)"
      [[ -z "$gitdir" ]] || { rm -f "$sdk_part/.git"; printf 'gitdir: %s\n' "$gitdir" >"$sdk_part/.git"; }
    fi
    printf '%s\n' "$given_root" >"$sdk_part/.fl-engine-copy"
    mkdir -p "$base"
    # One there without its marker, or without its tool, was never offered
    # or is not whole: what a removal of it left.
    # Moved aside first, which one build can do, so that none removes a
    # copy another has just offered there.
    # What was moved is looked at again: a whole copy, offered by another
    # build meanwhile, goes back, or stays where it was moved if it cannot,
    # and is never removed.
    if [[ -d "$dir" ]] && ! copy_whole "$dir" && rename_dir "$dir" "$base/gone.$$" 2>/dev/null; then
      if copy_whole "$base/gone.$$"; then
        rename_dir "$base/gone.$$" "$dir" 2>/dev/null || true
      else
        rm -rf "$base/gone.$$" 2>/dev/null || true
      fi
    fi
    # The given SDK changed while it was copied (a precache, say): the copy
    # may be of neither state, so it goes, and the copy is made again.
    if [[ "$(sdk_key)" != "$key" ]]; then
      rm -rf "$sdk_part" 2>/dev/null || true
      sdk_part=
      making_stop
      sdk_again=1
      return 0
    fi
    if rename_dir "$sdk_part" "$dir" 2>/dev/null; then
      sdk_part=
    elif ! copy_whole "$dir"; then
      # Not offered, and none there: this build's own, removed at its end.
      # Nothing waits for it.
      echo "build.sh: warning: could not keep the SDK copy at $dir, so this build makes its own" >&2
      making_stop
      flutter_root="$sdk_part"
      sdk_own=1
      return 0
    fi
    making_stop
  fi
  copy_whole "$dir" || { echo "build.sh: could not make $dir" >&2; exit 1; }
  # One offered meanwhile, by another build: this one's part goes.
  if [[ -n "$sdk_part" ]]; then
    rm -rf "$sdk_part" 2>/dev/null || true
    sdk_part=
  fi
  flutter_root="$dir"
}
# Made again, up to three times, while the given SDK changes as it is
# copied.
at "making its copy of the Flutter SDK"
for sdk_try in 1 2 3; do
  sdk_again=
  private_sdk
  [[ -n "$sdk_again" ]] || break
  if ((sdk_try == 3)); then
    echo "build.sh: $given_root kept changing while it was copied; run the build again once it is done" >&2
    exit 1
  fi
done
cache="$flutter_root/bin/cache"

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
    [[ ${#hosts[@]} -gt 0 ]] || { echo "build.sh: no impellerc.exe in $cache/artifacts/engine; run 'flutter precache $precache' at $given_root" >&2; exit 1; }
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
  [[ -d "$dir" ]] || { echo "build.sh: $dir missing; run 'flutter precache $precache' at $given_root" >&2; exit 1; }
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
    fi
  fi
  # This script once put fl-shader in the given SDK itself, keeping the
  # stock one there as impellerc.stock, and its runtime_effect.glsl in
  # shader_lib: its own `flutter build` still compiles with them until that
  # is undone (#375).
  # Not of a copy given as the SDK, whose impellerc is this script's.
  local given="$given_root/bin/cache/artifacts/engine/${dir##*/}"
  if [[ ! -f "$given_root/.fl-engine-copy" ]] && { grep -qa fl-shader "$given/impellerc$exe" 2>/dev/null \
    || cmp -s "$repo/crates/fl-shader/shader_lib/flutter/runtime_effect.glsl" "$given/shader_lib/flutter/runtime_effect.glsl"; }; then
    echo "build.sh: note: an earlier build.sh left fl-shader's impellerc or runtime_effect.glsl in $given; a stock" \
      "'flutter build' from $given_root compiles shaders with it until 'flutter precache $precache --force'" \
      "is run there, with no build running: it rewrites files that the copies under target/sdk share" >&2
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
at "building fl-shader and putting it in the SDK copy"
install_fl_shader
at "clearing the app's old build caches"

dart="$cache/dart-sdk/bin/dartaotruntime$exe"
fes="$cache/dart-sdk/bin/snapshots/frontend_server_aot.dart.snapshot"
# The package config pub writes: for a member of a pub workspace
# (flutter_scene's examples), the workspace's, at the root its
# .dart_tool/pub/workspace_ref.json names relative to that directory, ahead
# of any of the app's own left from before it joined one; otherwise the
# app's own. Empty for a workspace root not there.
app_packages() {
  local workspace_ref="$app/.dart_tool/pub/workspace_ref.json" workspace_root
  if [[ -f "$workspace_ref" ]]; then
    workspace_root="$(sed -n 's/.*"workspaceRoot"[[:space:]]*:[[:space:]]*"\([^"]*\)".*/\1/p' "$workspace_ref")"
    # Pub writes it with Windows's separators there, escaped for JSON.
    workspace_root="${workspace_root//\\\\//}"
    workspace_root="${workspace_root//\\//}"
    (cd "$app/.dart_tool/pub/$workspace_root" 2>/dev/null && printf '%s/.dart_tool/package_config.json\n' "$(native_path "$(pwd)")") || true
  else
    printf '%s\n' "$app/.dart_tool/package_config.json"
  fi
}
# The Flutter SDK the package config $1 was written by: every flutter
# command that gets packages, a stock build's too, writes its own there.
packages_sdk() {
  local root
  root="$(sed -n 's/.*"flutterRoot"[[:space:]]*:[[:space:]]*"file:\/\/\([^"]*\)".*/\1/p' "$1" 2>/dev/null || true)"
  # Its percent escapes, and file:///C:/... on Windows.
  root="$(printf '%b' "${root//%/\\x}")"
  [[ "$root" =~ ^/[A-Za-z]: ]] && root="${root#/}"
  printf '%s\n' "$root"
}
# The directory $1 by its physical path, as the flutter tool names its own
# (pwd -P): the same SDK by a link is not another.
physical() {
  (cd "$1" 2>/dev/null && native_path "$(pwd -P)") || printf '%s\n' "$1"
}
# The app's build caches, its build hooks' outputs among them (shader
# bundles that fl-shader or a stock impellerc compiled), made by another
# SDK than this build's: a stock build's from the given SDK, or one in
# another copy. They are made again. The package config says which SDK
# last got packages for it, a stock build's too; in a pub workspace it is
# the workspace's, shared, so the app's own mark says which SDK this
# script last built it in. One naming another SDK goes with the
# workspace's hook outputs and every member's mark, whose caches a stock
# build of it may have made too; a mark alone, with the app's own caches.
packages="$(app_packages)"
sdk_mark="$app/.dart_tool/fl-engine-sdk"
# Each build says so in the package config's directory while it runs: the
# shared hook outputs are not removed from under another's.
if [[ -n "$packages" ]]; then
  packages_dir="$(dirname "$packages")"
  mkdir -p "$packages_dir"
  for f in "$packages_dir"/fl-engine-building.*; do
    if [[ -e "$f" ]] && build_ended "${f##*.}"; then rm -f "$f" 2>/dev/null || true; fi
  done
  building="$packages_dir/fl-engine-building.$$"
  : >"$building"
fi
# Another running: nothing is removed from under it.
others=
if [[ -n "$packages" ]]; then
  for f in "$packages_dir"/fl-engine-building.*; do
    [[ -e "$f" && "$f" != "$building" ]] && others=1
  done
fi
if [[ -n "$others" ]]; then
  echo "build.sh: note: another build of $app's packages is running, so their build caches are kept;" \
    "build again once it is done if its shaders are stale" >&2
else
  if [[ -n "$packages" && -f "$packages" && "$(physical "$(packages_sdk "$packages")")" != "$(physical "$flutter_root")" ]]; then
    rm -rf "$packages_dir/hooks_runner"
    find "$(dirname "$packages_dir")" -maxdepth 6 -path '*/.dart_tool/fl-engine-sdk' -type f -delete 2>/dev/null || true
  fi
  if [[ "$(cat "$sdk_mark" 2>/dev/null || true)" != "$(physical "$flutter_root")" ]]; then
    rm -rf "$app/.dart_tool/flutter_build" "$app/.dart_tool/hooks_runner" "$app/build/shaderbundles"
  fi
fi
at "running flutter pub get"
(cd "$app" && "$flutter_root/bin/flutter" pub get >"$said")
at "reading the app's packages"
# Marked only where its caches were looked at: kept ones, the next build
# looks at again.
[[ -n "$others" ]] || physical "$flutter_root" >"$sdk_mark"
packages="$(app_packages)"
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
      echo "build.sh: warning: $given_root's Dart is $tool_arch and the target $platform: the build hooks of" \
        "${hooked[*]} run under it, and one that compiles C gets $tool_arch's compiler, whose objects" \
        "${platform#windows-}'s linker refuses (LNK1112). An SDK whose Dart is ${platform#windows-} builds them." >&2
      # The Flutter tool fetches its Dart for PROCESSOR_ARCHITECTURE, which
      # a shell emulating x64 on an Arm64 machine says is AMD64: the
      # machine's own, which emulation does not change, said with the fix.
      # Read whole before it is matched: grep -q, done at the first match,
      # could fail reg on a broken pipe, and pipefail the test.
      host_machine="$(reg query 'HKLM\SYSTEM\CurrentControlSet\Control\Session Manager\Environment' \
        //v PROCESSOR_ARCHITECTURE 2>/dev/null || true)"
      if [[ "${platform#windows-}" == arm64 && "$tool_arch" == x64 && "$host_machine" == *ARM64* ]]; then
        echo "build.sh: this machine is Arm64; its Dart was fetched for x64, as by a shell emulating x64." \
          "To fetch Arm64's: remove $given_root/bin/cache/dart-sdk," \
          "$given_root/bin/cache/engine-dart-sdk.stamp and $given_root/bin/cache/flutter_tools.stamp," \
          "then run 'FLUTTER_HOST_ARCH=arm64 $given_root/bin/flutter precache --windows'." >&2
      fi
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
    || { echo "build.sh: the Flutter tool at $given_root is not built; run 'flutter --version' there" >&2; return 1; }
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
at "building the app's assets"
rm -rf "$out/$name.assets"
(cd "$app" && flutter_bundle --release --no-pub \
  --target-platform "$platform" --asset-dir "$out/$name.assets" >"$said")
at "building the app's plugins and version.json"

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
      "${listed[*]%%=*} are left out; run 'flutter precache --windows' at $given_root" >&2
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
    [[ -e "$f" ]] || { echo "build.sh: $f missing; run 'flutter precache $precache' at $given_root" >&2; exit 1; }
  done
  at "compiling the app's Dart code"
  "$dart" "$fes" \
    --sdk-root "$sdk_root/" --target=flutter --no-print-incremental-dependencies \
    -Ddart.vm.profile=false -Ddart.vm.product=false \
    --link-platform \
    --packages "$packages" \
    ${plugins[@]+"${plugins[@]}"} \
    --output-dill "$out/$name.dill" \
    "$app/lib/main.dart" >"$said"
  at "putting the bundle together"
  bundle "$out/$name.dill" app.dill
  echo "wrote $out/$name.dill and the bundle $out/$name"
  exit 0
fi

at "getting gen_snapshot"
work="$(native_path "$(mktemp -d)")"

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
      "$work/stub.dart" -o "$work/stub.aot" >"$said"
  fi
  [[ -x "$gen_snapshot" ]] || { echo "build.sh: dartdev left no cross gen_snapshot at $gen_snapshot" >&2; exit 1; }
fi
[[ -e "$gen_snapshot" ]] \
  || { echo "build.sh: $gen_snapshot missing; run 'flutter precache ${target_precache:-$precache}' at $given_root" >&2; exit 1; }
for f in "$dart" "$fes" "$sdk_root/platform_strong.dill"; do
  [[ -e "$f" ]] || { echo "build.sh: $f missing; run 'flutter precache $precache' at $given_root" >&2; exit 1; }
done

at "compiling the app's Dart code"
"$dart" "$fes" \
  --sdk-root "$sdk_root/" --target=flutter --no-print-incremental-dependencies \
  -Ddart.vm.profile=false -Ddart.vm.product=true \
  --aot --tfa \
  --packages "$packages" \
  ${plugins[@]+"${plugins[@]}"} \
  --output-dill "$work/app.dill" \
  "$app/lib/main.dart"
at "making the snapshot"
if [[ -n "$apple" ]]; then
  # A Mach-O dylib, which dyld opens, written as a new file: macOS keeps a
  # signed binary's signature with its file, and one rewritten in place can
  # be killed when it is next mapped.
  rm -f "$out/$name.so"
  "$gen_snapshot" --deterministic --snapshot_kind=app-aot-macho-dylib --macho="$out/$name.so" --strip "$work/app.dill"
else
  "$gen_snapshot" --deterministic --snapshot_kind=app-aot-elf --elf="$out/$name.so" --strip "$work/app.dill"
fi
at "putting the bundle together"
bundle "$out/$name.so" libapp.so
echo "wrote $out/$name.so and the bundle $out/$name"
