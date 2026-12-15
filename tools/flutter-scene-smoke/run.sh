#!/usr/bin/env bash
# Runs flutter_scene's own smoke test on fl-engine: each of the example
# smoke_render's scenes drawn, and its frame held to the checks flutter_scene
# makes of it (the corners clear, something drawn in the center, not black
# and not flat, and some scenes' own).
#
#   tools/flutter-scene-smoke/run.sh <flutter-root> <fl-dart> <out-dir>
#
# The example is in flutter_scene's repository and not on pub.dev, so it is
# fetched, at the release apps/scenes uses. Its test is run with two lines
# changed (`put`, below); main.dart starts it in place of `flutter drive`.
# pubspec.lock is its packages as they were when the commit was pinned:
# flutter_scene keeps none, and each run would take the newest. With a new
# commit, take the one `flutter pub get` writes there.
#
# Leaves in <out-dir> the checkout (flutter_scene/), the app (app/), the run's
# log (smoke.log), and each scene's frame and the verdict (frames/).
set -euo pipefail

# flutter_scene-0.24.6, and the tests its smoke test has there: the scenes'
# and five of its own. A count, so that tests that do not run are seen.
commit=2c5bddcd61b033e01e8b8739b3ece238b798641b
tests=54
url=https://github.com/bdero/flutter_scene.git

[[ $# == 3 ]] || { echo "usage: run.sh <flutter-root> <fl-dart> <out-dir>" >&2; exit 2; }
here="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
flutter="$(cd "$1" && pwd)"
fl_dart="$(cd "$(dirname "$2")" && pwd)/$(basename "$2")"
out="$(mkdir -p "$3" && cd "$3" && pwd)"

src="$out/flutter_scene"
if [[ "$(git -C "$src" rev-parse HEAD 2>/dev/null)" != "$commit" ]]; then
  rm -rf "$src"
  git init -q "$src"
  git -C "$src" fetch -q --depth 1 "$url" "$commit"
  git -C "$src" -c advice.detachedHead=false checkout -q FETCH_HEAD
fi
# As committed, whatever a run before left changed; what it built is kept.
git -C "$src" reset -q --hard "$commit"
cp "$here/pubspec.lock" "$src/"
(cd "$src" && "$flutter/bin/flutter" pub get --enforce-lockfile >/dev/null)
app="$src/examples/smoke_render"
cp "$here/main.dart" "$here/no_semantics.dart" "$app/lib/"
cp "$app"/integration_test/capture_store*.dart "$app/lib/"
test="$app/lib/smoke_test.dart"
cp "$app/integration_test/smoke_test.dart" "$test"
# Puts $2 for the one line of the test that is $1.
put() {
  [[ "$(grep -cxF -- "$1" "$test")" == 1 ]] \
    || { echo "flutter-scene-smoke: smoke_test.dart does not have one line '$1'" >&2; exit 1; }
  local line
  line="$(grep -nxF -- "$1" "$test" | cut -d: -f1)"
  { head -n "$((line - 1))" "$test"; printf '%s\n' "$2"; tail -n "+$((line + 1))" "$test"; } > "$test.part"
  mv "$test.part" "$test"
}
put "import 'package:flutter_test/flutter_test.dart';" \
  "import 'package:flutter_test/flutter_test.dart' hide testWidgets; import 'no_semantics.dart';"
# That a surface hands a discarded texture out again: it does, as the stock
# engine's does, once the collector has taken the last frame's `Texture`.
# Where it has not yet, there is one texture more.
put "      texturesBefore," "      anyOf(texturesBefore, texturesBefore + 1),"

"$here/../flutter-app/build.sh" "$flutter" "$app" "$out/app"

rm -rf "$out/frames"
mkdir "$out/frames"
# --png, so that there is a device to draw with; the frame is the last
# test's. The app asks to leave once the verdict is written.
rc=0
SMOKE_OUT="$out/frames" timeout --foreground -k 30 -s INT 1500 \
  "$fl_dart" run-app "$out/app/smoke_render.so" 800x600@1 --png "$out/last.png" \
  > "$out/smoke.log" 2>&1 || rc=$?
grep -E '^SMOKE ' "$out/smoke.log" || true

verdict="$(head -n 1 "$out/frames/summary" 2>/dev/null || echo "no verdict")"
fail() {
  # The log's own lines, without the frames' and the 45 KB of vsync times.
  grep -vE '^(frame |vsync:)' "$out/smoke.log" | tail -n 60 || true
  cat "$out/frames/summary" 2>/dev/null || true
  echo "flutter-scene-smoke: FAILED: $1" >&2
  exit 1
}
[[ "$rc" == 0 && "$verdict" == "passed $tests" ]] \
  || fail "fl-dart exited $rc, the test says '$verdict', not 'passed $tests'"
# A failure outside a test's body, which the verdict leaves out.
! grep -qE '\[E\]$' "$out/smoke.log" || fail "a test failed outside its body"
# What the device lacks passes without drawing. lavapipe has no ETC2.
missing="$(grep -E '^SMOKE .*(not sampled on this device|msaaSupported=false)' "$out/smoke.log" \
  | grep -v ' etc2' || true)"
[[ -z "$missing" ]] || fail "not tested on this device: $missing"
echo "flutter-scene-smoke: $verdict"
