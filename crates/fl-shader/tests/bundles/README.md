# fl-shader's bundle corpus

`flutter_scene.shaderbundle.json` is a Flutter GPU shader bundle of 14 of
flutter_scene's shaders. `tests/bundles.rs` compiles it and compares the
reflection, field for field, with `flutter_scene.reflection.txt`, which is
what the stock impellerc wrote for the same bundle.

The shaders are flutter_scene's, at upstream `b2654822` (2026-12-03):

- `flutter_scene/entries/`: the entry files flutter_scene's build hook
  generates for its `base` bundle, from
  `.dart_tool/hooks_runner/shared/scene_world_3d/.../engine_entries_base/`.
  Each defines a variant and includes the shader.
- `flutter_scene/shaders/`: every file those entries include, from
  `packages/scene_world_3d/shaders/`, and the example app's own shaders, from
  `examples/flutter_app/shaders/`.

They were picked for what they exercise:

- vertex stages with instanced inputs, skinning and morphing;
- uniform blocks laid out with impellerc's padding;
- cube samplers;
- Impeller's half-float shader library;
- textures only fetched from;
- bindings that unused declarations still take.

A constant shifted past its sign, which none of these shaders has, is
`tests/bundles.rs`'s own.

flutter_scene is under the MIT license, [LICENSE-flutter_scene](../../../../LICENSES/LICENSE-flutter_scene).

`shader_lib/impeller/` holds the two files of Impeller's shader library the
shaders include, from the pinned SDK (3.50.2). Flutter's files are under its
BSD-3-Clause license, [LICENSE-flutter](../../../../LICENSES/LICENSE-flutter).

The reference is the pinned SDK's impellerc (3.50.2).
`tools/flutter-app/build.sh` leaves the SDK given as it is, putting
fl-shader in a copy of its own, so the SDK's `impellerc` is the stock one;
in an SDK an earlier build.sh changed, it is `impellerc.stock`. It needs
`--gles-language-version=300`, as flutter_scene's hook passes it, or it
aborts compiling the GLES stages:

```sh
I=$FLUTTER_ROOT/bin/cache/artifacts/engine/linux-x64
S=$I/impellerc; grep -qa fl-shader $S && S=$I/impellerc.stock
cd crates/fl-shader/tests/bundles
$S --sl=/tmp/corpus.shaderbundle \
  --shader-bundle="$(tr -d '\n' < flutter_scene.shaderbundle.json)" \
  --include=flutter_scene/shaders --include=shader_lib --gles-language-version=300
cd -
FL_STOCK_BUNDLE=/tmp/corpus.shaderbundle cargo test -p fl-shader \
  --test bundles -- --ignored write_the_stock_reflection
```
