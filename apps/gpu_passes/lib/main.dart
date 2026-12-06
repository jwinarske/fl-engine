// `package:flutter_gpu`'s pipelines, render passes, binding sets and command
// buffers: made, recorded and submitted. What is printed is what each call
// answered, for fl-engine's own check; what the passes drew is checked where
// it can be read, in fl-raster's tests.
//
// assets/fixture.shaderbundle is impellerc's bundle of the shaders in
// crates/fl-ui/tests/gpu_shaders. The first lines are lib/passes.dart's,
// which the stock engine answers in test/passes.txt. After `==` come
// lib/images.dart's, answered in test/images.txt, and then fl-engine's own
// about images; the frame shows a texture as an image in a widget.
import 'dart:async';
import 'dart:typed_data';
import 'dart:ui' as ui;

import 'package:flutter/services.dart';
import 'package:flutter/widgets.dart';
import 'package:flutter_gpu/gpu.dart' as gpu;

import 'images.dart';
import 'passes.dart';

Future<void> main() async {
  WidgetsFlutterBinding.ensureInitialized();
  final ByteData bundle = await rootBundle.load('assets/fixture.shaderbundle');
  (await record(bundle)).forEach(print);
  print('--');

  final gpu.GpuContext context = gpu.gpuContext;
  final gpu.ShaderLibrary library = (await gpu.ShaderLibrary.fromBytes(bundle))!;
  final gpu.Shader vertex = library['TexturedVertex']!;
  final gpu.Shader unlit = library['UnlitFragment']!;
  final gpu.Shader textured = library['TexturedFragment']!;
  const gpu.StorageMode private = gpu.StorageMode.devicePrivate;
  const gpu.StorageMode transient = gpu.StorageMode.deviceTransient;

  // Layouts the engine takes and fl-engine does not: a buffer read once an
  // instance, and an input that nothing feeds.
  String given(gpu.VertexLayout layout) => said(() {
    context.createRenderPipeline(vertex, unlit, vertexLayout: layout);
    return null;
  });
  print('an input left out: ${given(layout(attributes().sublist(0, 2), stride: 20))}');

  // Draws that cannot be made are refused when they are made.
  final gpu.RenderPipeline flat = context.createRenderPipeline(vertex, unlit);
  final gpu.RenderPipeline sampling = context.createRenderPipeline(vertex, textured);
  final gpu.Texture color = context.createTexture(private, 16, 16);
  final gpu.DeviceBuffer all = context.createDeviceBufferWithCopy(quad(-1));
  final gpu.DeviceBuffer info = context.createDeviceBufferWithCopy(frameInfo(<double>[1, 1, 1, 1]));
  final gpu.DeviceBuffer frag = context.createDeviceBufferWithCopy(fragInfo());
  final gpu.UniformSlot frame = vertex.getUniformSlot('FrameInfo');
  final gpu.CommandBuffer commands = context.createCommandBuffer();
  final gpu.RenderPass pass = commands.createRenderPass(
    gpu.RenderTarget.singleColor(gpu.ColorAttachment(texture: color)),
  );
  pass.bindPipeline(flat);
  print('no vertex buffer: ${said(() => pass.draw(6))}');
  pass.bindVertexBuffer(whole(all));
  print('no uniform: ${said(() => pass.draw(6))}');
  pass.bindUniform(frame, whole(info));
  print('seven vertices of six: ${said(() => pass.draw(7))}');
  print(
    'a uniform off the alignment: ${said(() => pass.bindUniform(frame, gpu.BufferView(info, offsetInBytes: 1, lengthInBytes: 64)))}',
  );
  pass.bindPipeline(sampling);
  pass.bindUniform(textured.getUniformSlot('FragInfo'), whole(frag));
  pass.bindTexture(textured.getUniformSlot('base_color'), color);
  pass.bindTexture(textured.getUniformSlot('detail'), color);
  print('a texture the pass draws into: ${said(() => pass.draw(6))}');
  pass.bindPipeline(flat);
  print('six of six: ${said(() => pass.draw(6))}');
  // A texture of one kind for a sampler of the other: a view the device
  // may not make, which the engine leaves to the driver.
  final gpu.Shader cubic = library['CubeFragment']!;
  final gpu.Texture cube = context.createTexture(
    private,
    1,
    1,
    textureType: gpu.TextureType.textureCube,
    enableRenderTargetUsage: false,
  );
  pass.bindPipeline(context.createRenderPipeline(vertex, cubic));
  print('a 2D texture for a cube: ${said(() => pass.bindTexture(cubic.getUniformSlot('environment'), color))}');
  pass.bindPipeline(sampling);
  print('a cube for a 2D texture: ${said(() => pass.bindTexture(textured.getUniformSlot('detail'), cube))}');
  pass.bindPipeline(flat);

  // Depth and stencil beside the color, and four samples resolved.
  final gpu.Texture depth = context.createTexture(
    transient,
    16,
    16,
    format: context.defaultDepthStencilFormat,
    enableShaderReadUsage: false,
  );
  final gpu.RenderPass deep = commands.createRenderPass(
    gpu.RenderTarget.singleColor(
      gpu.ColorAttachment(texture: context.createTexture(private, 16, 16)),
      depthStencilAttachment: gpu.DepthStencilAttachment(texture: depth, depthClearValue: 1),
    ),
  );
  deep.bindPipeline(flat);
  deep.bindVertexBuffer(whole(all));
  deep.bindUniform(frame, whole(info));
  deep.setDepthWriteEnable(true);
  deep.setDepthCompareOperation(gpu.CompareFunction.less);
  print('with depth: ${said(() => deep.draw(6))}');
  if (context.doesSupportOffscreenMSAA) {
    final gpu.RenderPass smooth = commands.createRenderPass(
      gpu.RenderTarget.singleColor(
        gpu.ColorAttachment(
          texture: context.createTexture(transient, 16, 16, sampleCount: 4, enableShaderReadUsage: false),
          resolveTexture: context.createTexture(private, 16, 16),
          storeAction: gpu.StoreAction.multisampleResolve,
        ),
      ),
    );
    smooth.bindPipeline(flat);
    smooth.bindVertexBuffer(whole(all));
    smooth.bindUniform(frame, whole(info));
    print('four samples: ${said(() => smooth.draw(6))}');
  } else {
    print('four samples: done');
  }
  print(
    'more color attachments than any device takes: ${said(() {
      commands.createRenderPass(
        gpu.RenderTarget(
          colorAttachments: <gpu.ColorAttachment>[
            for (int i = 0; i < 33; i++) gpu.ColorAttachment(texture: context.createTexture(private, 16, 16)),
          ],
        ),
      );
      return null;
    })}',
  );

  // Two color attachments blended each its own way, as the stock engine
  // draws them: the first not blended, the second added to. Refused where
  // the device blends every attachment alike, which no device here does.
  final gpu.RenderPass twice = commands.createRenderPass(
    gpu.RenderTarget(
      colorAttachments: <gpu.ColorAttachment>[
        for (int i = 0; i < 2; i++) gpu.ColorAttachment(texture: context.createTexture(private, 16, 16)),
      ],
    ),
  );
  twice.bindPipeline(context.createRenderPipeline(vertex, library['TwoFragment']!));
  twice.bindVertexBuffer(whole(all));
  twice.bindUniform(frame, whole(info));
  twice.setColorBlendEnable(true, colorAttachmentIndex: 1);
  twice.setColorBlendEquation(
    gpu.ColorBlendEquation(
      destinationColorBlendFactor: gpu.BlendFactor.one,
      destinationAlphaBlendFactor: gpu.BlendFactor.one,
    ),
    colorAttachmentIndex: 1,
  );
  print('two attachments blended differently: ${said(() => twice.draw(6))}');
  // A shader with one output writes one attachment: into a pass of two the
  // second would hold what the device likes, so the draw is refused, where
  // the stock engine draws it.
  final gpu.RenderPass half = context.createCommandBuffer().createRenderPass(
    gpu.RenderTarget(
      colorAttachments: <gpu.ColorAttachment>[
        for (int i = 0; i < 2; i++) gpu.ColorAttachment(texture: context.createTexture(private, 16, 16)),
      ],
    ),
  );
  half.bindPipeline(flat);
  half.bindVertexBuffer(whole(all));
  half.bindUniform(frame, whole(info));
  print('one output for two attachments: ${said(() => half.draw(6))}');
  // An output of three components writes no alpha: into a format that has
  // one the alpha would hold what the device likes, so the draw is refused,
  // where the stock engine draws it. Into a format of red alone it is
  // drawn, the green and blue dropped.
  String opaque(gpu.PixelFormat format) {
    final gpu.RenderPass pass = context.createCommandBuffer().createRenderPass(
      gpu.RenderTarget.singleColor(
        gpu.ColorAttachment(texture: context.createTexture(private, 16, 16, format: format)),
      ),
    );
    pass.bindPipeline(context.createRenderPipeline(vertex, library['OpaqueFragment']!));
    pass.bindVertexBuffer(whole(all));
    pass.bindUniform(frame, whole(info));
    return said(() => pass.draw(6));
  }

  print('three components for four channels: ${opaque(gpu.PixelFormat.r8g8b8a8UNormInt)}');
  print('three components for one channel: ${opaque(gpu.PixelFormat.r8UNormInt)}');

  // Two command buffers recorded before either is submitted, one sampling
  // what the other draws. Submitted first, the one that reads reads the
  // texture's zeros, as the stock engine reads what it holds: a texture
  // the device can clear is made holding zeros (#160).
  final gpu.Texture shadow = context.createTexture(private, 16, 16);
  final gpu.CommandBuffer drawing = context.createCommandBuffer();
  final gpu.RenderPass shadowPass = drawing.createRenderPass(
    gpu.RenderTarget.singleColor(gpu.ColorAttachment(texture: shadow)),
  );
  shadowPass.bindPipeline(flat);
  shadowPass.bindVertexBuffer(whole(all));
  shadowPass.bindUniform(frame, whole(info));
  shadowPass.draw(6);
  final gpu.CommandBuffer readingCommands = context.createCommandBuffer();
  final gpu.RenderPass reading = readingCommands.createRenderPass(
    gpu.RenderTarget.singleColor(gpu.ColorAttachment(texture: context.createTexture(private, 16, 16))),
  );
  reading.bindPipeline(sampling);
  reading.bindVertexBuffer(whole(all));
  reading.bindUniform(frame, whole(info));
  reading.bindUniform(textured.getUniformSlot('FragInfo'), whole(frag));
  reading.bindTexture(textured.getUniformSlot('base_color'), shadow);
  reading.bindTexture(textured.getUniformSlot('detail'), shadow);
  print('sampling what another command buffer draws: ${said(() => reading.draw(6))}');
  print('submitted before it: ${said(() => readingCommands.submit())}');
  print('the one it waits for: ${said(() => drawing.submit())}');
  // A sampler asking for more anisotropy than any device has is held to
  // what this one has, and draws; with a nearest filter it is none the
  // library lets be bound.
  final gpu.CommandBuffer filtering = context.createCommandBuffer();
  final gpu.RenderPass filtered = filtering.createRenderPass(
    gpu.RenderTarget.singleColor(gpu.ColorAttachment(texture: context.createTexture(private, 16, 16))),
  );
  filtered.bindPipeline(sampling);
  filtered.bindVertexBuffer(whole(all));
  filtered.bindUniform(frame, whole(info));
  filtered.bindUniform(textured.getUniformSlot('FragInfo'), whole(frag));
  final gpu.SamplerOptions most = gpu.SamplerOptions(
    minFilter: gpu.MinMagFilter.linear,
    magFilter: gpu.MinMagFilter.linear,
    mipFilter: gpu.MipFilter.linear,
    maxAnisotropy: 1000,
  );
  filtered.bindTexture(textured.getUniformSlot('base_color'), shadow, sampler: most);
  filtered.bindTexture(textured.getUniformSlot('detail'), shadow, sampler: most);
  print('more anisotropy than any device has: ${said(() => filtered.draw(6))}');
  print('submitted: ${said(() => filtering.submit())}');
  print(
    'anisotropy with a nearest filter: ${said(() => filtered.bindTexture(textured.getUniformSlot('detail'), shadow, sampler: gpu.SamplerOptions(maxAnisotropy: 2)))}',
  );
  // A pipeline is drawn with as many states as the device keeps pipelines
  // for it, and the draw that needs one more is refused when it is made.
  // Nothing of it is submitted, so no device compiles a thousand pipelines.
  final gpu.CommandBuffer varying = context.createCommandBuffer();
  final gpu.RenderPass varied = varying.createRenderPass(
    gpu.RenderTarget.singleColor(gpu.ColorAttachment(texture: context.createTexture(private, 16, 16))),
  );
  varied.bindPipeline(context.createRenderPipeline(vertex, unlit));
  varied.bindVertexBuffer(whole(all));
  varied.bindUniform(frame, whole(info));
  varied.setColorBlendEnable(true);
  gpu.ColorBlendEquation blend(int state) {
    const List<gpu.BlendFactor> factors = gpu.BlendFactor.values;
    return gpu.ColorBlendEquation(
      sourceColorBlendFactor: factors[state % factors.length],
      destinationColorBlendFactor: factors[state ~/ factors.length % factors.length],
      sourceAlphaBlendFactor: factors[state ~/ (factors.length * factors.length) % factors.length],
    );
  }

  int states = 0;
  String answer = 'done';
  while (answer == 'done' && states < 2000) {
    varied.setColorBlendEquation(blend(states));
    answer = said(() => varied.draw(6));
    if (answer == 'done') {
      states++;
    }
  }
  print('states one pipeline is drawn with: $states, and then: $answer');
  varied.setColorBlendEquation(blend(0));
  print('with one of them again: ${said(() => varied.draw(6))}');
  // An indexed draw reads no vertex its buffer has not got. Which it reads
  // is in the index data as it is at the submit, so that is where it is
  // refused, on a device that does not bound the reads itself; the app
  // lane asks for the check on any device (FL_GPU_CHECK_INDICES).
  final gpu.DeviceBuffer six = context.createDeviceBuffer(gpu.StorageMode.hostVisible, 12);
  ByteData shorts(List<int> values) => ByteData.sublistView(Uint16List.fromList(values));
  String indexed() {
    final gpu.CommandBuffer indexing = context.createCommandBuffer();
    final gpu.RenderPass drawn = indexing.createRenderPass(
      gpu.RenderTarget.singleColor(gpu.ColorAttachment(texture: context.createTexture(private, 16, 16))),
    );
    drawn.bindPipeline(flat);
    drawn.bindVertexBuffer(whole(all));
    drawn.bindUniform(frame, whole(info));
    drawn.bindIndexBuffer(whole(six), gpu.IndexType.int16);
    drawn.drawIndexed(6);
    return said(() => indexing.submit());
  }

  print('indices nothing wrote: ${indexed()}');
  six.overwrite(shorts(<int>[0, 1, 2, 3, 4, 6]));
  print('a seventh vertex of six: ${indexed()}');
  six.overwrite(shorts(<int>[0, 1, 2, 3, 4, 5]));
  print('the sixth: ${indexed()}');
  // A multisampled texture is not made holding zeros: loading one nothing
  // has drawn is refused at the submit, as before.
  if (context.doesSupportOffscreenMSAA) {
    final gpu.CommandBuffer loading = context.createCommandBuffer();
    final gpu.RenderPass undrawn = loading.createRenderPass(
      gpu.RenderTarget.singleColor(
        gpu.ColorAttachment(
          texture: context.createTexture(private, 16, 16, sampleCount: 4, enableShaderReadUsage: false),
          loadAction: gpu.LoadAction.load,
          storeAction: gpu.StoreAction.store,
        ),
      ),
    );
    undrawn.bindPipeline(flat);
    undrawn.bindVertexBuffer(whole(all));
    undrawn.bindUniform(frame, whole(info));
    undrawn.draw(6);
    print('loading four samples nothing drew: ${said(() => loading.submit())}');
  } else {
    print(
      'loading four samples nothing drew: Exception: Failed to submit CommandBuffer: one of its passes loads or sample...',
    );
  }

  // Copies the engine leaves to the driver, refused when they are made: a
  // buffer offset that is no texel's, and a texture onto itself. And one
  // that reads a texture nothing has written, which reads its zeros.
  final gpu.Texture small = context.createTexture(private, 4, 4, enableRenderTargetUsage: false);
  final gpu.Texture unwritten = context.createTexture(private, 4, 4, enableRenderTargetUsage: false);
  final gpu.DeviceBuffer bytes = context.createDeviceBuffer(gpu.StorageMode.hostVisible, 128);
  final gpu.CommandBuffer copying = context.createCommandBuffer();
  print(
    'bytes from no texel: ${said(() => copying.copyBufferToTexture(gpu.BufferView(bytes, offsetInBytes: 2, lengthInBytes: 64), gpu.TextureRegion(small)))}',
  );
  print(
    'a texture onto itself: ${said(() => copying.copyTextureToTexture(gpu.TextureRegion(small, width: 2, height: 2), gpu.TextureDestinationRegion(small, x: 2, y: 2)))}',
  );
  print(
    'from a texture nothing wrote: ${said(() => copying.copyTextureToBuffer(gpu.TextureRegion(unwritten), gpu.BufferView(bytes, offsetInBytes: 0, lengthInBytes: 64)))}',
  );
  print('submitted so: ${said(() => copying.submit())}');
  print(
    'a copy after the submit: ${said(() => copying.copyBufferToTexture(gpu.BufferView(bytes, offsetInBytes: 0, lengthInBytes: 64), gpu.TextureRegion(small)))}',
  );

  // The callback is told when the device has finished, and a pass records
  // nothing once its command buffer is submitted.
  final Completer<bool> finished = Completer<bool>();
  print('submit: ${said(() => commands.submit(completionCallback: finished.complete))}');
  print('finished: ${await finished.future}');
  print('a draw after the submit: ${said(() => pass.draw(6))}');
  final Completer<bool> nothing = Completer<bool>();
  context.createCommandBuffer().submit(completionCallback: nothing.complete);
  print('nothing submitted: ${await nothing.future}');
  print('==');
  (await images()).forEach(print);
  print('--');

  // What the engine takes and fl-engine does not: a surface of a format
  // that is not drawn as an image, which the engine makes and gives no
  // frame of; an image of a texture the 2D renderer has no image of; and
  // the texture of an image that Flutter GPU did not make, which here is
  // the 2D renderer's own and no texture of Flutter GPU's.
  print(
    'a format no surface has: ${said(() => context.createImageSurface(4, 4, format: gpu.PixelFormat.d32FloatS8UInt))}',
  );
  print(
    'an image of one channel: ${said(() => context.createTexture(private, 4, 4, format: gpu.PixelFormat.r8UNormInt, enableRenderTargetUsage: false).asImage())}',
  );
  final ui.PictureRecorder recorder = ui.PictureRecorder();
  ui.Canvas(recorder).drawPaint(ui.Paint()..color = const Color(0xFFFF0000));
  final ui.Image picture = await recorder.endRecording().toImage(4, 4);
  print('the texture of a picture: ${said(() => gpu.Texture.fromImage(context, picture))}');

  // An image of a texture with nothing in it yet is drawn as nothing, and
  // then as what the texture comes to hold.
  final gpu.Texture later = context.createTexture(private, 4, 4);
  final ui.Image early = later.asImage();
  print('nothing in it yet: ${await drawn(early, 4, 2, 2)}');
  final gpu.CommandBuffer filling = context.createCommandBuffer();
  clear(filling, later, <double>[1, 0.5, 0, 1]);
  filling.submit();
  print('once a pass has drawn it: ${await drawn(early, 4, 2, 2)}');

  // A texture of sixteen-bit floats, as an image: drawn, and read back.
  final gpu.Texture halves = context.createTexture(private, 4, 4, format: gpu.PixelFormat.r16g16b16a16Float);
  final gpu.CommandBuffer halving = context.createCommandBuffer();
  clear(halving, halves, <double>[0, 1, 0.5, 1]);
  halving.submit();
  final ByteData floats = (await halves.asImage().toByteData(format: ui.ImageByteFormat.rawExtendedRgba128))!;
  print(
    'sixteen-bit floats: ${<double>[for (int i = 0; i < 4; i++) floats.getFloat32(i * 4, Endian.host)].join(' ')}, '
    'drawn ${await drawn(halves.asImage(), 4, 2, 2)}',
  );

  // In a widget: a texture a pass cleared, over the upper left quarter.
  final gpu.Texture shown = context.createTexture(private, 8, 8);
  final gpu.CommandBuffer showing = context.createCommandBuffer();
  clear(showing, shown, <double>[1, 0, 0, 1]);
  showing.submit();
  runApp(
    ColoredBox(
      color: const Color(0xFF2196F3),
      child: Align(
        alignment: Alignment.topLeft,
        child: FractionallySizedBox(
          widthFactor: 0.5,
          heightFactor: 0.5,
          child: RawImage(image: shown.asImage(), fit: BoxFit.fill, filterQuality: FilterQuality.none),
        ),
      ),
    ),
  );
}
