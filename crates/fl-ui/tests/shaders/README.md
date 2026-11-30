# Runtime stage fixtures

Each `.iplr` is the stock impellerc's output for the `.frag` beside it,
compiled with the stages `flutter build` asks for on Linux.
`tools/flutter-app/build.sh` puts fl-shader in the release's cache as
`impellerc` and keeps the stock one as `impellerc.stock`, which is the one
to run:

```sh
I=.flutter/bin/cache/artifacts/engine/linux-x64
$I/impellerc.stock --sksl --runtime-stage-gles --runtime-stage-gles3 \
  --runtime-stage-vulkan --iplr --sl=<name>.iplr --spirv=/tmp/<name>.spirv \
  --input=<name>.frag --input-type=frag --include=. --include=$I/shader_lib
```

- `time.frag`: a vec2 and a float, the usual background shader.
- `layout.frag`: uniforms whose std140 layout pads (a vec3, a vec3 array, a
  mat3) and two samplers between them.
- `samplers_first.frag`: a sampler declared before any float uniform, which
  puts impellerc's uniform block at binding 65 rather than 64.
- `ink_sparkle.frag`, `stretch_effect.frag`: Flutter's Material shaders,
  copied from the pinned SDK (`packages/flutter/lib/src/material/shaders/`),
  which every app bundle carries.
