# fl-shader's corpus

Each `.frag` here is a fragment shader `impellerc` compiles, beside the IPLR
it wrote for it: the reference `tests/corpus.rs` compares fl-shader's uniform
tables with, and fl-ui's `fl_shader_s_programs_load_wherever_impellerc_s_do`
loads both through.

Names are `<origin>__<name>.frag`:

- `general_shaders__`, `supported_glsl_op_shaders__`, `supported_op_shaders__`
  and `uniforms__`: Flutter 3.50.1's FragmentProgram fixtures,
  `engine/src/flutter/lib/ui/fixtures/shaders/<origin>/<name>.frag`.
- `impeller__`: Impeller's runtime-stage fixtures,
  `engine/src/flutter/impeller/fixtures/<name>.frag`, those that include
  `flutter/runtime_effect.glsl`.
- `fixture__`: fl-ui's `tests/shaders`, Material's `ink_sparkle` and
  `stretch_effect` among them.
- `<app>__`: the shaders of fl-engine's apps in `apps/<app>/shaders`.

Flutter's files are under its BSD-3-Clause license,
[LICENSE-flutter](../../LICENSE-flutter).

Each `.iplr` is the pinned SDK's impellerc (3.47.8) with the one stage
fl-shader writes:

```sh
I=.flutter/bin/cache/artifacts/engine/linux-x64
C=crates/fl-shader/tests/corpus
for f in $C/*.frag; do
  $I/impellerc --runtime-stage-vulkan --iplr --sl=${f%.frag}.iplr \
    --spirv=/tmp/x.spirv --input=$f --input-type=frag \
    --include=$C --include=$I/shader_lib
done
```
