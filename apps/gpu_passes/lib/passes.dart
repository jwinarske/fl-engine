// Pipelines made, passes recorded and a command buffer submitted, shared by
// main.dart and test/passes_test.dart so both engines are asked to do the
// same things. What each call answered is what is compared: the pixels are
// fl-engine's own tests' to check.
import 'dart:typed_data';

import 'package:flutter_gpu/gpu.dart' as gpu;

/// What `body` answered, or the start of what it threw.
String said(Object? Function() body) {
  try {
    final Object? result = body();
    return result == null ? 'done' : '$result';
  } catch (e) {
    final String text = '$e';
    return text.length > 76 ? '${text.substring(0, 76)}...' : text;
  }
}

ByteData floats(List<double> values) => ByteData.sublistView(Float32List.fromList(values));

/// Position, texture coordinates and color for two triangles over clip
/// space from [bottom] up to its top, the coordinates' origin at the top
/// left.
ByteData quad(double bottom) {
  List<double> vertex(double x, double y) => <double>[x, y, 0, (x + 1) / 2, (1 - y) / 2, 1, 1, 1, 1];
  return floats(<double>[
    ...vertex(-1, bottom),
    ...vertex(1, bottom),
    ...vertex(1, 1),
    ...vertex(-1, bottom),
    ...vertex(1, 1),
    ...vertex(-1, 1),
  ]);
}

/// `FrameInfo`: the identity for its matrix, and a color at byte 64, in
/// the 128 bytes its compiler gives it.
ByteData frameInfo(List<double> color) {
  final Float32List block = Float32List(32);
  for (final int diagonal in <int>[0, 5, 10, 15]) {
    block[diagonal] = 1;
  }
  block.setRange(16, 20, color);
  return ByteData.sublistView(block);
}

/// `FragInfo`: a tint, an exposure at byte 16, and two lights from byte 32.
ByteData fragInfo() {
  final Float32List block = Float32List(16);
  block.setRange(0, 4, <double>[1, 1, 1, 1]);
  block[4] = 1;
  block.setRange(8, 11, <double>[1, 1, 1]);
  return ByteData.sublistView(block);
}

gpu.BufferView whole(gpu.DeviceBuffer buffer) =>
    gpu.BufferView(buffer, offsetInBytes: 0, lengthInBytes: buffer.sizeInBytes);

/// The shader's own layout, written out: nine floats a vertex.
List<gpu.VertexAttribute> attributes({
  String second = 'texture_coords',
  gpu.VertexFormat first = gpu.VertexFormat.float32x3,
  int secondOffset = 12,
}) => <gpu.VertexAttribute>[
  gpu.VertexAttribute(name: 'position', format: first),
  gpu.VertexAttribute(name: second, format: gpu.VertexFormat.float32x2, offsetInBytes: secondOffset),
  const gpu.VertexAttribute(name: 'color', format: gpu.VertexFormat.float32x4, offsetInBytes: 20),
];

gpu.VertexLayout layout(List<gpu.VertexAttribute> attributes, {int stride = 36}) => gpu.VertexLayout(
  buffers: <gpu.VertexBuffer>[gpu.VertexBuffer(strideInBytes: stride, attributes: attributes)],
);

Future<List<String>> record(ByteData bundle) async {
  final List<String> lines = <String>[];
  final gpu.GpuContext context = gpu.gpuContext;
  final gpu.ShaderLibrary library = (await gpu.ShaderLibrary.fromBytes(bundle))!;
  final gpu.Shader vertex = library['TexturedVertex']!;
  final gpu.Shader unlit = library['UnlitFragment']!;
  final gpu.Shader textured = library['TexturedFragment']!;

  // Pipelines: of the wrong stages, of the shader's own layout, and of
  // layouts that are given.
  lines.add('fragment for vertex: ${said(() => context.createRenderPipeline(unlit, unlit))}');
  lines.add('vertex for fragment: ${said(() => context.createRenderPipeline(vertex, vertex))}');
  final gpu.RenderPipeline flat = context.createRenderPipeline(vertex, unlit);
  lines.add('dirty after a pipeline: ${vertex.debugIsDirty} ${unlit.debugIsDirty} ${textured.debugIsDirty}');
  String given(gpu.VertexLayout layout) => said(() {
    context.createRenderPipeline(vertex, unlit, vertexLayout: layout);
    return null;
  });
  lines.add('a layout: ${given(layout(attributes()))}');
  lines.add('no stride: ${given(layout(attributes(), stride: 0))}');
  lines.add('past the stride: ${given(layout(attributes(), stride: 32))}');
  lines.add('overlapping: ${given(layout(attributes(secondOffset: 8)))}');
  lines.add('no such input: ${given(layout(attributes(second: 'normal')))}');
  lines.add('integers for floats: ${given(layout(attributes(first: gpu.VertexFormat.uint32x3)))}');

  // A pass over one texture: bound, set and drawn.
  final gpu.Texture first = context.createTexture(gpu.StorageMode.devicePrivate, 16, 16);
  final gpu.Texture second = context.createTexture(gpu.StorageMode.devicePrivate, 16, 16);
  final gpu.CommandBuffer commands = context.createCommandBuffer();
  final gpu.RenderPass pass = commands.createRenderPass(
    gpu.RenderTarget.singleColor(gpu.ColorAttachment(texture: first)),
  );
  final gpu.DeviceBuffer upper = context.createDeviceBufferWithCopy(quad(0));
  final gpu.DeviceBuffer all = context.createDeviceBufferWithCopy(quad(-1));
  final gpu.DeviceBuffer red = context.createDeviceBufferWithCopy(frameInfo(<double>[1, 0, 0, 1]));
  final gpu.DeviceBuffer white = context.createDeviceBufferWithCopy(frameInfo(<double>[1, 1, 1, 1]));
  final gpu.UniformSlot frame = vertex.getUniformSlot('FrameInfo');
  pass.bindPipeline(flat);
  pass.bindVertexBuffer(whole(upper));
  lines.add(
    'a uniform past its buffer: ${said(() => pass.bindUniform(frame, gpu.BufferView(red, offsetInBytes: 64, lengthInBytes: 128)))}',
  );
  lines.add('a uniform: ${said(() => pass.bindUniform(frame, whole(red)))}');
  lines.add('draw: ${said(() => pass.draw(6))}');
  lines.add('draw nothing: ${said(() => pass.draw(0))}');
  lines.add('indexed, no indices: ${said(() => pass.drawIndexed(6))}');
  final gpu.DeviceBuffer indices = context.createDeviceBufferWithCopy(
    ByteData.sublistView(Uint16List.fromList(<int>[0, 1, 2, 3, 4, 5])),
  );
  pass.bindIndexBuffer(whole(indices), gpu.IndexType.int16);
  lines.add('indexed: ${said(() => pass.drawIndexed(6))}');
  lines.add(
    'state: ${said(() {
      pass.setCullMode(gpu.CullMode.backFace);
      pass.setWindingOrder(gpu.WindingOrder.counterClockwise);
      pass.setPrimitiveType(gpu.PrimitiveType.triangleStrip);
      pass.setPolygonMode(gpu.PolygonMode.fill);
      pass.setColorBlendEnable(true);
      pass.setColorBlendEquation(gpu.ColorBlendEquation());
      pass.setDepthWriteEnable(false);
      pass.setDepthCompareOperation(gpu.CompareFunction.always);
      pass.setStencilReference(1);
      pass.setStencilConfig(gpu.StencilConfig(), targetFace: gpu.StencilFace.front);
      pass.setViewport(gpu.Viewport(x: 0, y: 0, width: 8, height: 8));
      pass.setScissor(gpu.Scissor(x: 0, y: 0, width: 4, height: 4));
      return null;
    })}',
  );
  lines.add('draw with it: ${said(() => pass.draw(6))}');

  // A second pass in the same command buffer samples what the first drew,
  // its bindings in a set, and then bound one at a time.
  final gpu.RenderPipeline sampling = context.createRenderPipeline(vertex, textured);
  final gpu.Texture detail = context.createTexture(
    gpu.StorageMode.devicePrivate,
    1,
    1,
    enableRenderTargetUsage: false,
  );
  detail.overwrite(ByteData.sublistView(Uint8List.fromList(<int>[255, 255, 255, 255])));
  final gpu.DeviceBuffer frag = context.createDeviceBufferWithCopy(fragInfo());
  final gpu.UniformSlot fragSlot = textured.getUniformSlot('FragInfo');
  final gpu.UniformSlot base = textured.getUniformSlot('base_color');
  final gpu.UniformSlot fine = textured.getUniformSlot('detail');
  final gpu.RenderPass next = commands.createRenderPass(
    gpu.RenderTarget.singleColor(gpu.ColorAttachment(texture: second)),
  );
  next.bindPipeline(sampling);
  next.bindVertexBuffer(whole(all));
  final gpu.BindingSet set = context.createBindingSet(
    uniforms: <gpu.UniformSlot, gpu.BufferView>{frame: whole(white), fragSlot: whole(frag)},
    textures: <gpu.UniformSlot, gpu.TextureBinding>{
      base: gpu.TextureBinding(first),
      fine: gpu.TextureBinding(detail),
    },
  );
  lines.add('a set: ${said(() => next.bindSet(set))}');
  lines.add('draw with the set: ${said(() => next.draw(6))}');
  next.clearBindings();
  next.bindVertexBuffer(whole(all));
  next.bindUniform(frame, whole(white));
  next.bindUniform(fragSlot, whole(frag));
  lines.add('a texture: ${said(() => next.bindTexture(base, first))}');
  lines.add(
    'a texture, filtered: ${said(() => next.bindTexture(fine, detail, sampler: gpu.SamplerOptions(minFilter: gpu.MinMagFilter.linear, magFilter: gpu.MinMagFilter.linear, mipFilter: gpu.MipFilter.linear, widthAddressMode: gpu.SamplerAddressMode.repeat, heightAddressMode: gpu.SamplerAddressMode.mirror)))}',
  );
  lines.add('a texture for a block: ${said(() => next.bindTexture(fragSlot, detail))}');
  lines.add('draw again: ${said(() => next.draw(6))}');

  // A cube, sampled along a direction through a samplerCube.
  final gpu.Shader cubic = library['CubeFragment']!;
  final gpu.Texture cube = context.createTexture(
    gpu.StorageMode.devicePrivate,
    1,
    1,
    textureType: gpu.TextureType.textureCube,
    enableRenderTargetUsage: false,
  );
  for (int face = 0; face < 6; face++) {
    cube.overwrite(ByteData.sublistView(Uint8List.fromList(<int>[255, 255, 255, 255])), slice: face);
  }
  final gpu.DeviceBuffer direction = context.createDeviceBufferWithCopy(
    ByteData.sublistView(Float32List.fromList(<double>[1, 0, 0, 0])),
  );
  final gpu.UniformSlot environment = cubic.getUniformSlot('environment');
  final gpu.RenderPass around = commands.createRenderPass(
    gpu.RenderTarget.singleColor(gpu.ColorAttachment(texture: second)),
  );
  around.bindPipeline(context.createRenderPipeline(vertex, cubic));
  around.bindVertexBuffer(whole(all));
  around.bindUniform(frame, whole(white));
  around.bindUniform(cubic.getUniformSlot('CubeInfo'), whole(direction));
  lines.add('a cube: ${said(() => around.bindTexture(environment, cube))}');
  lines.add('draw with a cube: ${said(() => around.draw(6))}');

  // A buffer read once an instance: one quad drawn twice, each instance
  // with its own offset and color.
  final gpu.Shader instancedVertex = library['InstancedVertex']!;
  final gpu.RenderPipeline instanced = context.createRenderPipeline(
    instancedVertex,
    unlit,
    vertexLayout: gpu.VertexLayout(
      buffers: <gpu.VertexBuffer>[
        gpu.VertexBuffer(
          strideInBytes: 8,
          attributes: <gpu.VertexAttribute>[
            gpu.VertexAttribute(name: 'position', format: gpu.VertexFormat.float32x2),
          ],
        ),
        gpu.VertexBuffer(
          strideInBytes: 24,
          stepMode: gpu.VertexStepMode.instance,
          attributes: <gpu.VertexAttribute>[
            gpu.VertexAttribute(name: 'offset', format: gpu.VertexFormat.float32x2),
            const gpu.VertexAttribute(name: 'color', format: gpu.VertexFormat.float32x4, offsetInBytes: 8),
          ],
        ),
      ],
    ),
  );
  final gpu.DeviceBuffer half = context.createDeviceBufferWithCopy(
    floats(<double>[-1, -1, 0, -1, 0, 1, -1, -1, 0, 1, -1, 1]),
  );
  final gpu.DeviceBuffer each = context.createDeviceBufferWithCopy(
    floats(<double>[0, 0, 1, 0, 0, 1, 1, 0, 0, 0, 1, 1]),
  );
  final gpu.RenderPass twice = commands.createRenderPass(
    gpu.RenderTarget.singleColor(gpu.ColorAttachment(texture: second)),
  );
  twice.bindPipeline(instanced);
  twice.bindVertexBuffer(whole(half));
  twice.bindVertexBuffer(whole(each), slot: 1);
  twice.bindUniform(instancedVertex.getUniformSlot('FrameInfo'), whole(white));
  lines.add('drawn twice: ${said(() => twice.draw(6, instanceCount: 2))}');

  // Depth at a texture's second level, the size of the color beside it;
  // and at a level the texture has not.
  final gpu.Texture levels = context.createTexture(
    gpu.StorageMode.devicePrivate,
    32,
    32,
    format: context.defaultDepthStencilFormat,
    enableShaderReadUsage: false,
    mipLevelCount: 2,
  );
  String atLevel(int level) => said(() {
    final gpu.RenderPass pass = commands.createRenderPass(
      gpu.RenderTarget.singleColor(
        gpu.ColorAttachment(texture: second),
        depthStencilAttachment: gpu.DepthStencilAttachment(texture: levels, mipLevel: level, depthClearValue: 1),
      ),
    );
    pass.bindPipeline(context.createRenderPipeline(vertex, unlit));
    pass.bindVertexBuffer(whole(all));
    pass.bindUniform(frame, whole(white));
    pass.setDepthWriteEnable(true);
    pass.setDepthCompareOperation(gpu.CompareFunction.less);
    pass.draw(6);
    return null;
  });
  lines.add('depth at level 1: ${atLevel(1)}');
  lines.add('depth at level 2 of 2: ${atLevel(2)}');

  // Stencil written through a write mask of four bits on both faces, and
  // through a back face's mask that is not the front's (#193). Both are
  // drawn on lavapipe, as by the stock engine; a device that does not
  // honor the mask refuses them.
  String stencil(int front, int back) => said(() {
    final gpu.RenderPass pass = commands.createRenderPass(
      gpu.RenderTarget.singleColor(
        gpu.ColorAttachment(texture: second),
        depthStencilAttachment: gpu.DepthStencilAttachment(texture: levels, mipLevel: 1, depthClearValue: 1),
      ),
    );
    pass.bindPipeline(context.createRenderPipeline(vertex, unlit));
    pass.bindVertexBuffer(whole(all));
    pass.bindUniform(frame, whole(white));
    gpu.StencilConfig writing(int mask) =>
        gpu.StencilConfig(depthStencilPassOperation: gpu.StencilOperation.incrementClamp, writeMask: mask);
    pass.setStencilConfig(writing(front), targetFace: gpu.StencilFace.front);
    pass.setStencilConfig(writing(back), targetFace: gpu.StencilFace.back);
    pass.draw(6);
    return null;
  });
  lines.add('stencil through a mask: ${stencil(0x0f, 0x0f)}');
  lines.add('a back face with its own mask: ${stencil(0xff, 0x0f)}');

  // Copies, in their place among the passes: bytes into a texture, part
  // of what the first pass drew into that texture, and the texture into a
  // buffer.
  final gpu.Texture copied = context.createTexture(
    gpu.StorageMode.devicePrivate,
    4,
    4,
    enableRenderTargetUsage: false,
  );
  final gpu.DeviceBuffer texels = context.createDeviceBufferWithCopy(
    ByteData.sublistView(Uint8List.fromList(List<int>.generate(64, (int i) => i))),
  );
  final gpu.DeviceBuffer filled = context.createDeviceBuffer(gpu.StorageMode.hostVisible, 64);
  lines.add(
    'bytes into a texture: ${said(() => commands.copyBufferToTexture(whole(texels), gpu.TextureRegion(copied)))}',
  );
  lines.add(
    'too few bytes: ${said(() => commands.copyBufferToTexture(gpu.BufferView(texels, offsetInBytes: 0, lengthInBytes: 60), gpu.TextureRegion(copied)))}',
  );
  lines.add(
    'past the texture: ${said(() => commands.copyBufferToTexture(whole(texels), gpu.TextureRegion(copied, x: 2)))}',
  );
  lines.add(
    'a texture into a texture: ${said(() => commands.copyTextureToTexture(gpu.TextureRegion(first, x: 4, y: 4, width: 2, height: 2), gpu.TextureDestinationRegion(copied, x: 2, y: 2)))}',
  );
  lines.add(
    'past where it goes: ${said(() => commands.copyTextureToTexture(gpu.TextureRegion(first, width: 8, height: 8), gpu.TextureDestinationRegion(copied)))}',
  );
  lines.add(
    'a texture into a buffer: ${said(() => commands.copyTextureToBuffer(gpu.TextureRegion(copied), whole(filled)))}',
  );
  lines.add(
    'into too small a view: ${said(() => commands.copyTextureToBuffer(gpu.TextureRegion(copied), gpu.BufferView(filled, offsetInBytes: 0, lengthInBytes: 32)))}',
  );

  // Submitted, once, and not waited for. Whether the device finished it is
  // main.dart's to ask: the stock engine's test runner does not last long
  // enough to say. In 3.50.1, on Vulkan, a Flutter GPU pass is begun when
  // it is made and ended at the submit, so the passes above, several to
  // this one command buffer, are begun one inside another, and
  // flutter_tester's device ends with a segmentation fault when it carries
  // them out (flutter/flutter#191829). The test is over before it does.
  // Anything that waits here, a completion callback or a delay, waits into
  // that (#142).
  lines.add('submit: ${said(() => commands.submit())}');
  lines.add('submitted: ${commands.submitted}');
  lines.add('submit again: ${said(() => commands.submit())}');
  return lines;
}
