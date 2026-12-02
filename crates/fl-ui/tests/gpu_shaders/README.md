# A shader bundle fixture

`fixture.shaderbundle` is impellerc's bundle of three of the shaders here, as
`fixture.shaderbundle.json` lists them: what `gpu::bundle`'s tests read.
`reloaded.shaderbundle` is the same bundle after an edit, as
`reloaded.shaderbundle.json` lists it: `TexturedFragment` is
`textured_reloaded.frag`, with another block and one texture fewer,
`UnlitFragment` is gone and `ExtraFragment` is new. `apps/gpu_shaders/assets`
has a copy of each, which that app loads, the second into the library made
of the first.

It is the pinned SDK's impellerc (3.50.1). `tools/flutter-app/build.sh` puts
fl-shader in the release's cache as `impellerc`, keeping the stock one as
`impellerc.stock`, which is the one to run, here:

```sh
I=$FLUTTER_ROOT/bin/cache/artifacts/engine/linux-x64
for b in fixture reloaded; do
  $I/impellerc.stock --sl=$b.shaderbundle \
    --shader-bundle="$(tr -d '\n' < $b.shaderbundle.json)" \
    --include=. --include=$I/shader_lib
  cp $b.shaderbundle ../../../../apps/gpu_shaders/assets/
done
```

Then `apps/gpu_shaders/test/reflection.txt`, the stock engine's answers of
them, in that app's directory:

```sh
flutter test --enable-impeller --enable-flutter-gpu --update-goldens
```
