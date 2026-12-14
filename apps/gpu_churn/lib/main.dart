// Flutter GPU's resources made and dropped every frame, for the soak: each
// frame a color target of a new size, from 64 to 1024 texels a side, a
// transient multisampled one where the device has them and a transient
// depth one, a vertex buffer of a new size and a uniform buffer. A quad is
// drawn into them, submitted, and shown as an image, which the next frame
// replaces; nothing else holds any of them, and they go when Dart collects
// them. The shaders and the pipeline are made once.
//
// assets/fixture.shaderbundle is apps/gpu_passes' bundle of the shaders in
// crates/fl-ui/tests/gpu_shaders.
import 'dart:typed_data';
import 'dart:ui' as ui;

import 'package:flutter/scheduler.dart';
import 'package:flutter/services.dart';
import 'package:flutter/widgets.dart';
import 'package:flutter_gpu/gpu.dart' as gpu;

/// Whether a frame has failed: a resource refused, or a draw. The error is
/// said, and no frame is asked for after it, so the soak's count of frames
/// comes up short.
bool failed = false;

Future<void> main() async {
  WidgetsFlutterBinding.ensureInitialized();
  FlutterError.onError = (FlutterErrorDetails details) {
    failed = true;
    FlutterError.presentError(details);
  };
  final ByteData bundle = await rootBundle.load('assets/fixture.shaderbundle');
  final gpu.ShaderLibrary library = (await gpu.ShaderLibrary.fromBytes(bundle))!;
  final gpu.Shader vertex = library['TexturedVertex']!;
  runApp(
    Churn(
      pipeline: gpu.gpuContext.createRenderPipeline(vertex, library['UnlitFragment']!),
      frameInfo: vertex.getUniformSlot('FrameInfo'),
    ),
  );
}

class Churn extends StatefulWidget {
  const Churn({super.key, required this.pipeline, required this.frameInfo});

  final gpu.RenderPipeline pipeline;
  final gpu.UniformSlot frameInfo;

  @override
  State<Churn> createState() => _ChurnState();
}

class _ChurnState extends State<Churn> with SingleTickerProviderStateMixin {
  late final Ticker _ticker;
  int _frame = 0;

  @override
  void initState() {
    super.initState();
    _ticker = createTicker((_) {
      if (failed) {
        _ticker.stop();
      } else {
        setState(() => _frame++);
      }
    })..start();
  }

  @override
  void dispose() {
    _ticker.dispose();
    super.dispose();
  }

  @override
  Widget build(BuildContext context) =>
      RawImage(image: _draw(_frame), fit: BoxFit.fill, filterQuality: FilterQuality.none);

  /// Frame [n]'s target, drawn into, as an image.
  ui.Image _draw(int n) {
    final gpu.GpuContext context = gpu.gpuContext;
    final int side = 64 << (n % 5);
    final gpu.Texture color = context.createTexture(gpu.StorageMode.devicePrivate, side, side);
    final bool msaa = context.doesSupportOffscreenMSAA;
    final gpu.Texture? multisampled = msaa
        ? context.createTexture(
            gpu.StorageMode.deviceTransient,
            side,
            side,
            sampleCount: 4,
            enableShaderReadUsage: false,
          )
        : null;
    final gpu.Texture depth = context.createTexture(
      gpu.StorageMode.deviceTransient,
      side,
      side,
      format: context.defaultDepthStencilFormat,
      sampleCount: msaa ? 4 : 1,
      enableShaderReadUsage: false,
    );

    // A quad whose height and color change each frame, in a buffer padded
    // to a new size each frame, up to a mebibyte.
    final double top = 1 - (n % 7) / 7;
    final Float32List vertices = Float32List((9 * 6) + (n % 64) * 4096);
    List<double> at(double x, double y) => <double>[x, y, 0, 0, 0, 1, 1, 1, 1];
    vertices.setAll(0, <double>[
      ...at(-1, -1), ...at(1, -1), ...at(1, top), //
      ...at(-1, -1), ...at(1, top), ...at(-1, top),
    ]);
    final Float32List info = Float32List(32);
    for (final int diagonal in <int>[0, 5, 10, 15]) {
      info[diagonal] = 1;
    }
    info.setRange(16, 20, <double>[(n % 3) / 2, (n % 5) / 4, (n % 11) / 10, 1]);
    final gpu.DeviceBuffer quad = context.createDeviceBufferWithCopy(ByteData.sublistView(vertices));
    final gpu.DeviceBuffer uniforms = context.createDeviceBufferWithCopy(ByteData.sublistView(info));

    final gpu.CommandBuffer commands = context.createCommandBuffer();
    final gpu.RenderPass pass = commands.createRenderPass(
      gpu.RenderTarget.singleColor(
        msaa
            ? gpu.ColorAttachment(
                texture: multisampled!,
                resolveTexture: color,
                storeAction: gpu.StoreAction.multisampleResolve,
              )
            : gpu.ColorAttachment(texture: color),
        depthStencilAttachment: gpu.DepthStencilAttachment(texture: depth),
      ),
    );
    pass.bindPipeline(widget.pipeline);
    pass.bindVertexBuffer(gpu.BufferView(quad, offsetInBytes: 0, lengthInBytes: 9 * 6 * 4));
    pass.bindUniform(widget.frameInfo, gpu.BufferView(uniforms, offsetInBytes: 0, lengthInBytes: 128));
    pass.draw(6);
    commands.submit();
    return color.asImage();
  }
}
