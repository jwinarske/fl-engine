// Builds shaders/hooked.shaderbundle.json into build/shaderbundles, as
// flutter_gpu_shaders' README has it: the flutter tool runs this, and it runs
// the release's impellerc, which is fl-shader.
import 'package:flutter_gpu_shaders/build.dart';
import 'package:hooks/hooks.dart';

void main(List<String> args) async {
  await build(args, (input, output) async {
    await buildShaderBundleJson(
      buildInput: input,
      buildOutput: output,
      manifestFileName: 'hooked.shaderbundle.json',
    );
  });
}
