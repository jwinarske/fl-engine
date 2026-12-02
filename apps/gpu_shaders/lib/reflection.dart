// What a shader bundle's shaders say of themselves, shared by main.dart and
// test/reflection_test.dart so both engines are asked the same questions.
import 'dart:typed_data';

import 'package:flutter_gpu/gpu.dart' as gpu;

String slot(gpu.Shader shader, String name, [List<String> members = const []]) {
  final gpu.UniformSlot slot = shader.getUniformSlot(name);
  final offsets = members.map((m) => '$m@${slot.getMemberOffsetInBytes(m)}').join(' ');
  return '$name: ${slot.sizeInBytes} bytes${offsets.isEmpty ? '' : ' $offsets'}';
}

/// The bundle's shaders, found by name, and each one's uniforms; the bundle
/// read again with what it already holds; and then with [reloaded], whose
/// fragment shader has another block and one texture fewer, which has lost
/// `UnlitFragment` and gained `ExtraFragment`.
Future<List<String>> reflect(ByteData bundle, ByteData reloaded) async {
  final gpu.ShaderLibrary library = (await gpu.ShaderLibrary.fromBytes(bundle))!;
  final gpu.Shader vertex = library['TexturedVertex']!;
  final gpu.Shader fragment = library['TexturedFragment']!;
  final gpu.UniformSlot lights = fragment.getUniformSlot('FragInfo');
  return <String>[
    'vertex ${slot(vertex, 'FrameInfo', ['mvp', 'color'])}',
    'fragment ${slot(fragment, 'FragInfo', ['tint', 'exposure', 'lights'])}',
    // A uniform the shader has not got, a member the block has not got, and
    // a texture, which is no block.
    'fragment ${slot(fragment, 'FrameInfo')}',
    'fragment ${slot(fragment, 'FragInfo', ['mvp'])}',
    'fragment ${slot(fragment, 'base_color')}',
    'unlit: ${library['UnlitFragment'] != null}',
    'a shader it has not got: ${library['Missing']}',
    'the same shader twice: ${identical(library['TexturedVertex'], vertex)}',
    // No pipeline has been made of it.
    'dirty before a pipeline: ${fragment.debugIsDirty}',
    'reread: ${library.reinitializeFromBytes(bundle)}',
    'dirty after: ${fragment.debugIsDirty}',
    'after ${slot(fragment, 'FragInfo')}',
    // Another bundle under the same library: the shader object held from
    // before is the new shader, and a slot taken before answers for it.
    'reload: ${library.reinitializeFromBytes(reloaded)}',
    'reloaded fragment ${slot(fragment, 'FragInfo', ['tint', 'warp', 'exposure', 'lights'])}',
    'reloaded, the slot held: ${lights.sizeInBytes} bytes exposure@${lights.getMemberOffsetInBytes('exposure')}',
    'reloaded vertex ${slot(vertex, 'FrameInfo', ['mvp', 'color'])}',
    'reloaded, the same shader: ${identical(library['TexturedFragment'], fragment)}',
    'reloaded, a new shader: ${library['ExtraFragment'] != null}',
    'reloaded, dirty: ${fragment.debugIsDirty} ${vertex.debugIsDirty}',
  ];
}
