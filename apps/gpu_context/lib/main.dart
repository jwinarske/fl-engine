// What `package:flutter_gpu`'s context says of the device: the questions an
// application asks before it makes a texture or a pipeline. Printed, for
// fl-engine's own check; nothing is drawn with the context here.
import 'package:flutter/widgets.dart';
import 'package:flutter_gpu/gpu.dart' as gpu;

void main() {
  WidgetsFlutterBinding.ensureInitialized();
  try {
    final gpu.GpuContext context = gpu.gpuContext;
    print('color: ${context.defaultColorFormat.name}');
    print('stencil: ${context.defaultStencilFormat.name}');
    print('depthStencil: ${context.defaultDepthStencilFormat.name}');
    print('uniformAlignment: ${context.minimumUniformByteAlignment}');
    print('offscreenMSAA: ${context.doesSupportOffscreenMSAA}');
    print('renderMipmap: ${context.doesSupportFramebufferRenderMipmap}');
    print('manualMips: ${context.doesSupportManuallyMippedTextures}');
    print('anisotropy: ${context.maxSamplerAnisotropy}');
    print('textureArrays: ${context.doesSupportTextureArrays}');
    for (final family in gpu.TextureCompressionFamily.values) {
      print('${family.name}: ${context.supportsTextureCompression(family)}');
    }
    // Each format, for a texture a shader samples and for one a pass draws
    // into, and never for one a shader writes.
    final sampled = <String>[];
    final targets = <String>[];
    var written = 0;
    for (final format in gpu.PixelFormat.values) {
      if (context.supportsTextureFormat(format)) {
        sampled.add(format.name);
      }
      if (context.supportsTextureFormat(format, renderTarget: true, shaderRead: false)) {
        targets.add(format.name);
      }
      if (context.supportsTextureFormat(format, shaderWrite: true)) {
        written++;
      }
    }
    print('sampled: ${sampled.join(' ')}');
    print('targets: ${targets.join(' ')}');
    print('written: $written');
  } catch (e) {
    print('context: $e');
  }
  runApp(const ColoredBox(color: Color(0xFF2196F3)));
}
