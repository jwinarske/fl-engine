// A `package:flutter_gpu` shader bundle: loaded from an asset and from
// bytes, its shaders found by name, and what each says of its uniforms.
// Nothing is drawn with them here; what is printed is fl-engine's own check.
//
// assets/fixture.shaderbundle is impellerc's bundle of the shaders in
// crates/fl-ui/tests/gpu_shaders, where how it is made is written down. The
// first lines are lib/reflection.dart's, which the stock engine answers in
// test/reflection.txt.
import 'dart:typed_data';

import 'package:flutter/services.dart';
import 'package:flutter/widgets.dart';
import 'package:flutter_gpu/gpu.dart' as gpu;

import 'reflection.dart';

Future<String> outcome(Future<Object?> Function() body) async {
  try {
    return '${await body()}';
  } catch (e) {
    return '$e';
  }
}

Future<void> main() async {
  WidgetsFlutterBinding.ensureInitialized();
  const String asset = 'assets/fixture.shaderbundle';
  final ByteData bytes = await rootBundle.load(asset);
  final ByteData reloaded = await rootBundle.load('assets/reloaded.shaderbundle');
  (await reflect(bytes, reloaded)).forEach(print);
  print('--');

  // From the asset, which the library remembers by its name.
  final gpu.ShaderLibrary library = (await gpu.ShaderLibrary.fromAsset(asset))!;
  final gpu.Shader fragment = library['TexturedFragment']!;
  print('from the asset ${slot(fragment, 'FragInfo', ['lights'])}');
  print('the same library twice: ${identical(await gpu.ShaderLibrary.fromAsset(asset), library)}');

  // What is not a bundle, each said.
  print('no asset: ${await outcome(() => gpu.ShaderLibrary.fromAsset('assets/none.shaderbundle'))}');
  final ByteData zeros = ByteData.sublistView(Uint8List(64));
  print('not a bundle: ${await outcome(() => gpu.ShaderLibrary.fromBytes(zeros))}');
  final Uint8List cut = bytes.buffer.asUint8List(bytes.offsetInBytes, bytes.lengthInBytes ~/ 2);
  print('cut short: ${await outcome(() => gpu.ShaderLibrary.fromBytes(ByteData.sublistView(cut)))}');
  print('reread with what is not one: ${library.reinitializeFromBytes(zeros)}');
  // And it is what it was: the shader held, and one not asked for until
  // now, which the library must still have to give.
  print('after ${slot(fragment, 'FragInfo')}');
  print('after, a shader not asked for before: ${library['UnlitFragment'] != null}');
  runApp(const ColoredBox(color: Color(0xFF2196F3)));
}
