// Textures as dart:ui images, and the surfaces that hand them out, shared
// by main.dart and test/images_test.dart so both engines are asked to do
// the same things. What each call answered and what each image holds is
// what is compared.
import 'dart:typed_data';
import 'dart:ui' as ui;

import 'package:flutter_gpu/gpu.dart' as gpu;
import 'package:vector_math/vector_math.dart' as vm;

import 'passes.dart' show said;

/// The texel of [image] at ([x], [y]), as its four bytes.
Future<String> texel(ui.Image image, int x, int y) async {
  final ByteData bytes = (await image.toByteData())!;
  final int at = (y * image.width + x) * 4;
  return <int>[for (int i = 0; i < 4; i++) bytes.getUint8(at + i)].join(' ');
}

/// [image] drawn by a canvas over a square of [side], and the picture's
/// texel at ([x], [y]): what the renderer draws of it, not what it holds.
Future<String> drawn(ui.Image image, int side, int x, int y) async {
  final ui.PictureRecorder recorder = ui.PictureRecorder();
  final ui.Rect whole = ui.Rect.fromLTWH(0, 0, side.toDouble(), side.toDouble());
  ui.Canvas(recorder).drawImageRect(
    image,
    ui.Rect.fromLTWH(0, 0, image.width.toDouble(), image.height.toDouble()),
    whole,
    ui.Paint()..filterQuality = ui.FilterQuality.none,
  );
  final ui.Image picture = await recorder.endRecording().toImage(side, side);
  final String at = await texel(picture, x, y);
  picture.dispose();
  return at;
}

/// A pass in [commands] that clears [texture] to a color and draws nothing.
void clear(gpu.CommandBuffer commands, gpu.Texture texture, List<double> color) {
  commands.createRenderPass(
    gpu.RenderTarget.singleColor(
      gpu.ColorAttachment(texture: texture, clearValue: vm.Vector4.array(color)),
    ),
  );
}

Future<List<String>> images() async {
  final List<String> lines = <String>[];
  final gpu.GpuContext context = gpu.gpuContext;
  const gpu.StorageMode private = gpu.StorageMode.devicePrivate;

  // A texture written from bytes, as an image: its left half red and its
  // right half blue.
  final gpu.Texture written = context.createTexture(private, 4, 4, enableRenderTargetUsage: false);
  written.overwrite(
    ByteData.sublistView(
      Uint8List.fromList(<int>[
        for (int i = 0; i < 16; i++) ...(i % 4 < 2 ? <int>[255, 0, 0, 255] : <int>[0, 0, 255, 255]),
      ]),
    ),
  );
  final ui.Image image = written.asImage();
  lines.add('an image of a texture: ${image.width} by ${image.height}');
  lines.add('its left: ${await texel(image, 0, 2)}');
  lines.add('its right: ${await texel(image, 3, 2)}');
  lines.add('drawn, its left: ${await drawn(image, 16, 3, 8)}');
  lines.add('drawn, its right: ${await drawn(image, 16, 12, 8)}');

  // The image is the texture: written again, it is what the texture now
  // holds, with no image made anew.
  written.overwrite(
    ByteData.sublistView(Uint8List.fromList(<int>[for (int i = 0; i < 16; i++) ...<int>[0, 255, 0, 255]])),
  );
  lines.add('written again: ${await texel(image, 0, 2)}');
  lines.add('and drawn: ${await drawn(image, 16, 3, 8)}');

  // A texture a pass drew, as an image; and the texture of that image,
  // which is the one it was made of.
  final gpu.Texture target = context.createTexture(private, 8, 8);
  final gpu.CommandBuffer commands = context.createCommandBuffer();
  clear(commands, target, <double>[1, 1, 0, 1]);
  commands.submit();
  final ui.Image passed = target.asImage();
  lines.add('what a pass drew: ${await texel(passed, 4, 4)}');
  lines.add('and drawn: ${await drawn(passed, 16, 8, 8)}');
  final gpu.Texture again = gpu.Texture.fromImage(context, passed);
  lines.add(
    'the texture of an image: ${again.width} by ${again.height}, ${again.format.name}, '
    '${again.storageMode.name}, ${again.textureType.name}, ${again.sampleCount} sample, '
    '${again.mipLevelCount} level, drawn into ${again.enableRenderTargetUsage}, '
    'read ${again.enableShaderReadUsage}',
  );
  final gpu.CommandBuffer more = context.createCommandBuffer();
  clear(more, again, <double>[0, 1, 1, 1]);
  more.submit();
  lines.add('drawn into through it: ${await texel(passed, 4, 4)}');
  lines.add(
    'an image of a texture no shader reads: ${said(() => context.createTexture(private, 4, 4, enableShaderReadUsage: false).asImage())}',
  );

  // A surface: no image until a frame is presented, and then the frame.
  final gpu.GpuImageSurface surface = context.createImageSurface(8, 8);
  lines.add('a surface: ${surface.width} by ${surface.height}, ${surface.debugBackingTextureCount} textures');
  lines.add('before a frame: ${surface.currentImage}');
  final gpu.GpuSurfaceFrame frame = surface.acquireNextFrame();
  final gpu.Texture color = frame.colorTexture;
  lines.add('a frame: ${color.width} by ${color.height}, ${surface.debugBackingTextureCount} texture');
  lines.add('resized with a frame out: ${said(() => surface.resize(4, 4))}');
  final gpu.CommandBuffer presenting = context.createCommandBuffer();
  clear(presenting, color, <double>[1, 0, 1, 1]);
  lines.add('presented: ${said(() => frame.present(presenting).name)}');
  lines.add('presented again: ${said(() => frame.present(presenting).name)}');
  lines.add('a frame before the submit: ${said(() => surface.acquireNextFrame())}');
  presenting.submit();
  final ui.Image shown = surface.currentImage!;
  lines.add('the frame: ${await texel(shown, 4, 4)}');
  lines.add('and drawn: ${await drawn(shown, 16, 8, 8)}');

  // The next frame is another texture, since the first is being shown;
  // discarded, it changes nothing; and presented with a command buffer
  // already submitted, it is refused.
  final gpu.GpuSurfaceFrame second = surface.acquireNextFrame();
  lines.add('a second frame: ${surface.debugBackingTextureCount} textures');
  second.discard();
  lines.add('discarded: ${await texel(surface.currentImage!, 4, 4)}');
  lines.add('presented after it was discarded: ${said(() => second.present(context.createCommandBuffer()).name)}');
  final gpu.GpuSurfaceFrame third = surface.acquireNextFrame();
  lines.add('with a submitted command buffer: ${said(() => third.present(presenting).name)}');
  final gpu.CommandBuffer next = context.createCommandBuffer();
  clear(next, third.colorTexture, <double>[0, 0, 1, 1]);
  third.present(next);
  next.submit();
  lines.add('the next frame: ${await texel(surface.currentImage!, 4, 4)}');
  lines.add('the image of the one before: ${await texel(shown, 4, 4)}');

  // Resized: what is shown stays until a frame of the new size is.
  lines.add('nothing wide: ${said(() => surface.resize(0, 4))}');
  surface.resize(4, 2);
  lines.add('resized: ${surface.width} by ${surface.height}, shown ${surface.currentImage!.width} by ${surface.currentImage!.height}');
  final gpu.GpuSurfaceFrame small = surface.acquireNextFrame();
  final gpu.CommandBuffer last = context.createCommandBuffer();
  clear(last, small.colorTexture, <double>[1, 1, 1, 1]);
  small.present(last);
  last.submit();
  final ui.Image smaller = surface.currentImage!;
  lines.add('a frame of the new size: ${smaller.width} by ${smaller.height}, ${await texel(smaller, 3, 1)}');
  return lines;
}
