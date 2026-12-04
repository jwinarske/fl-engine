// A Flutter GPU shader bundle built by a build hook, which the flutter tool
// runs and which runs the release's impellerc: fl-shader. What its shaders
// say of their uniforms is printed, and a pass draws with them into a
// texture, shown in a widget over the upper left quarter once the device
// has finished it.
import 'dart:async';
import 'dart:typed_data';

import 'package:flutter/widgets.dart';
import 'package:flutter_gpu/gpu.dart' as gpu;
import 'package:vector_math/vector_math.dart' as vm;

const String asset = 'build/shaderbundles/hooked.shaderbundle';

String slot(gpu.Shader shader, String name, List<String> members) {
  final gpu.UniformSlot slot = shader.getUniformSlot(name);
  final String offsets = members.map((m) => '$m@${slot.getMemberOffsetInBytes(m)}').join(' ');
  return '$name: ${slot.sizeInBytes} bytes $offsets';
}

Future<void> main() async {
  WidgetsFlutterBinding.ensureInitialized();
  final gpu.ShaderLibrary library = (await gpu.ShaderLibrary.fromAsset(asset))!;
  final gpu.Shader vertex = library['TintVertex']!;
  final gpu.Shader fragment = library['TintFragment']!;
  print(slot(vertex, 'FrameInfo', <String>['mvp']));
  print(slot(fragment, 'TintInfo', <String>['color']));

  final gpu.GpuContext context = gpu.gpuContext;
  final gpu.Texture target = context.createTexture(gpu.StorageMode.devicePrivate, 8, 8);
  // Two triangles over clip space, and the identity.
  final gpu.DeviceBuffer quad = context.createDeviceBufferWithCopy(
    ByteData.sublistView(Float32List.fromList(<double>[-1, -1, 1, -1, 1, 1, -1, -1, 1, 1, -1, 1])),
  );
  final gpu.DeviceBuffer frame = context.createDeviceBufferWithCopy(
    ByteData.sublistView(vm.Matrix4.identity().storage),
  );
  final gpu.DeviceBuffer tint = context.createDeviceBufferWithCopy(
    ByteData.sublistView(Float32List.fromList(<double>[1, 0, 0, 1])),
  );
  gpu.BufferView whole(gpu.DeviceBuffer b) =>
      gpu.BufferView(b, offsetInBytes: 0, lengthInBytes: b.sizeInBytes);

  final gpu.CommandBuffer commands = context.createCommandBuffer();
  final gpu.RenderPass pass = commands.createRenderPass(
    gpu.RenderTarget.singleColor(
      gpu.ColorAttachment(texture: target, clearValue: vm.Vector4(0, 0, 1, 1)),
    ),
  );
  pass.bindPipeline(context.createRenderPipeline(vertex, fragment));
  pass.bindVertexBuffer(whole(quad));
  pass.bindUniform(vertex.getUniformSlot('FrameInfo'), whole(frame));
  pass.bindUniform(fragment.getUniformSlot('TintInfo'), whole(tint));
  pass.draw(6);
  final Completer<bool> finished = Completer<bool>();
  commands.submit(completionCallback: finished.complete);
  print('drawn: ${await finished.future}');

  runApp(
    ColoredBox(
      color: const Color(0xFF2196F3),
      child: Align(
        alignment: Alignment.topLeft,
        child: FractionallySizedBox(
          widthFactor: 0.5,
          heightFactor: 0.5,
          child: RawImage(image: target.asImage(), fit: BoxFit.fill, filterQuality: FilterQuality.none),
        ),
      ),
    ),
  );
}
