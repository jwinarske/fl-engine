// `package:flutter_gpu`'s textures: made, written, and refused where they
// should be. Nothing samples or draws into them here; what is printed is
// what each call answered, for fl-engine's own check.
import 'dart:typed_data';

import 'package:flutter/widgets.dart';
import 'package:flutter_gpu/gpu.dart' as gpu;

ByteData bytes(int length) => ByteData.sublistView(Uint8List(length));

String outcome(Object? Function() body) {
  try {
    final Object? result = body();
    return result is gpu.Texture ? 'made' : '$result';
  } catch (e) {
    // The library's own checks say more than fl-engine's test needs.
    final String text = '$e';
    return text.length > 60 ? '${text.substring(0, 60)}...' : text;
  }
}

String wrote(void Function() body) => outcome(() {
  body();
  return 'written';
});

void main() {
  WidgetsFlutterBinding.ensureInitialized();
  final gpu.GpuContext context = gpu.gpuContext;
  const gpu.StorageMode private = gpu.StorageMode.devicePrivate;
  const gpu.StorageMode transient = gpu.StorageMode.deviceTransient;

  // The default: a private 2D render target a shader samples.
  final gpu.Texture plain = context.createTexture(private, 64, 32);
  print('default: ${plain.isValid} ${plain.width}x${plain.height} ${plain.format.name}');
  print('write: ${wrote(() => plain.overwrite(bytes(64 * 32 * 4)))}');
  print('write short: ${wrote(() => plain.overwrite(bytes(64 * 32 * 4 - 1)))}');
  print('write level 1 of 1: ${wrote(() => plain.overwrite(bytes(32 * 16 * 4), mipLevel: 1))}');

  // One the host is to see, which is how most that are written are made.
  final gpu.Texture mapped = context.createTexture(
    gpu.StorageMode.hostVisible,
    64,
    32,
    enableRenderTargetUsage: false,
  );
  print('hostVisible: ${mapped.isValid} ${wrote(() => mapped.overwrite(bytes(64 * 32 * 4)))}');

  // A chain, each level its own size; and a cube, each face.
  final gpu.Texture chain = context.createTexture(
    private,
    64,
    32,
    enableRenderTargetUsage: false,
    mipLevelCount: 5,
  );
  print('chain: ${chain.isValid} ${chain.mipLevelCount} levels');
  print('write level 4: ${wrote(() => chain.overwrite(bytes(4 * 2 * 4), mipLevel: 4))}');
  final gpu.Texture cube = context.createTexture(
    private,
    16,
    16,
    textureType: gpu.TextureType.textureCube,
    enableRenderTargetUsage: false,
  );
  print('cube: ${cube.isValid} ${cube.sliceCount} faces');
  print('write face 5: ${wrote(() => cube.overwrite(bytes(16 * 16 * 4), slice: 5))}');
  print('write face 6: ${wrote(() => cube.overwrite(bytes(16 * 16 * 4), slice: 6))}');

  // Attachments: four samples, and depth with stencil; transient ones,
  // which nothing writes.
  final bool msaa = context.doesSupportOffscreenMSAA;
  print(
    'four samples: ${msaa ? outcome(() => context.createTexture(transient, 64, 32, sampleCount: 4, enableShaderReadUsage: false)) : 'made'}',
  );
  final gpu.Texture depth = context.createTexture(
    transient,
    64,
    32,
    format: context.defaultDepthStencilFormat,
    enableShaderReadUsage: false,
  );
  print('depth and stencil: ${depth.isValid}');
  // One a shader reads keeps its contents, whatever storage was asked.
  print('transient and sampled: ${outcome(() => context.createTexture(transient, 64, 32))}');
  print('transient, no target: ${outcome(() => context.createTexture(transient, 64, 32, enableRenderTargetUsage: false, enableShaderReadUsage: false))}');

  // Refused: no size, past the device's, a shader writing one, and four
  // samples of what is not a target.
  print('0 wide: ${outcome(() => context.createTexture(private, 0, 32))}');
  print('65536 wide: ${outcome(() => context.createTexture(private, 65536, 32))}');
  print('shader write: ${outcome(() => context.createTexture(private, 64, 32, enableShaderWriteUsage: true))}');
  print('four samples, no target: ${outcome(() => context.createTexture(private, 64, 32, sampleCount: 4, enableRenderTargetUsage: false))}');
  print('unknown format: ${outcome(() => context.createTexture(private, 64, 32, format: gpu.PixelFormat.unknown))}');

  // Textures are made until what they may hold together is reached.
  final held = <gpu.Texture>[];
  final String stopped = outcome(() {
    while (held.length < 64) {
      held.add(context.createTexture(private, 4096, 4096, enableRenderTargetUsage: false));
    }
    return 'never';
  });
  print('64 MiB textures before one is refused: ${held.length} ($stopped)');
  runApp(const ColoredBox(color: Color(0xFF2196F3)));
}
