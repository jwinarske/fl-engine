# A shader bundle fixture

`fixture.shaderbundle` is impellerc's bundle of seven of the shaders here, as
`fixture.shaderbundle.json` lists them: what `gpu::bundle`'s tests read.
`CubeFragment` (`cube.frag`) samples a `samplerCube`, `InstancedVertex`
(`instanced.vert`) reads an offset and a color once an instance,
`TwoFragment` (`two.frag`) writes two color attachments, and
`OpaqueFragment` (`opaque.frag`) writes three components of one.
`reloaded.shaderbundle` is the same bundle after an edit, as
`reloaded.shaderbundle.json` lists it: `TexturedFragment` is
`textured_reloaded.frag`, with another block and one texture fewer,
`UnlitFragment` is gone and `ExtraFragment` is new; it was made before
`CubeFragment`, `InstancedVertex`, `TwoFragment` and `OpaqueFragment`, which
it does not have.
`apps/gpu_shaders/assets` has a copy of each, which that app loads, the
second into the library made of the first, and `apps/gpu_passes/assets` and
`apps/gpu_churn/assets` a copy of the first.

It is the pinned SDK's impellerc (3.50.2). `tools/flutter-app/build.sh`
leaves the SDK given as it is, putting fl-shader in a copy of its own, so
the SDK's `impellerc` is the stock one to run; in an SDK an earlier build.sh
changed, it is `impellerc.stock`. Here:

```sh
I=$FLUTTER_ROOT/bin/cache/artifacts/engine/linux-x64
S=$I/impellerc; grep -qa fl-shader $S && S=$I/impellerc.stock
for b in fixture reloaded; do
  $S --sl=$b.shaderbundle \
    --shader-bundle="$(tr -d '\n' < $b.shaderbundle.json)" \
    --include=. --include=$I/shader_lib
  cp $b.shaderbundle ../../../../apps/gpu_shaders/assets/
done
cp fixture.shaderbundle ../../../../apps/gpu_passes/assets/
cp fixture.shaderbundle ../../../../apps/gpu_churn/assets/
```

Then `apps/gpu_shaders/test/reflection.txt` and
`apps/gpu_passes/test/passes.txt`, the stock engine's answers of them, in
each app's directory:

```sh
flutter test --enable-impeller --enable-flutter-gpu --update-goldens
```
