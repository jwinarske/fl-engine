// `package:flutter_gpu`'s device buffers: made, written, and refused where
// they should be. Nothing draws from them here; what is printed is what
// each call answered, for fl-engine's own check.
import 'dart:typed_data';

import 'package:flutter/foundation.dart';
import 'package:flutter/widgets.dart';
import 'package:flutter_gpu/gpu.dart' as gpu;

ByteData bytes(int length) => ByteData.sublistView(Uint8List(length));

String outcome(Object? Function() body) {
  try {
    return '${body()}';
  } catch (e) {
    return '$e';
  }
}

// In an isolate `compute` spawns: no context, and so nothing to make with.
String inAnotherIsolate(int _) => outcome(() {
  gpu.gpuContext;
  return 'a context';
});

Future<void> main() async {
  WidgetsFlutterBinding.ensureInitialized();
  final gpu.GpuContext context = gpu.gpuContext;

  final gpu.DeviceBuffer mapped = context.createDeviceBuffer(gpu.StorageMode.hostVisible, 64);
  print('hostVisible: ${mapped.isValid} ${mapped.sizeInBytes}');
  final gpu.DeviceBuffer copied = context.createDeviceBufferWithCopy(bytes(16));
  print('withCopy: ${copied.isValid} ${copied.sizeInBytes} ${copied.storageMode.name}');
  final gpu.DeviceBuffer private = context.createDeviceBuffer(gpu.StorageMode.devicePrivate, 32);
  print('devicePrivate: ${private.isValid} ${private.sizeInBytes}');

  // A write is inside its buffer or it is refused, whole.
  print('write at 0: ${mapped.overwrite(bytes(16))}');
  print('write to the end: ${mapped.overwrite(bytes(16), destinationOffsetInBytes: 48)}');
  print('write past the end: ${mapped.overwrite(bytes(16), destinationOffsetInBytes: 49)}');
  print('write of nothing: ${mapped.overwrite(bytes(0), destinationOffsetInBytes: 64)}');
  print('write to devicePrivate: ${outcome(() => private.overwrite(bytes(16)))}');
  mapped.flush();
  print('flush: done');

  // No buffer of no bytes, and none past what one buffer may be.
  print('0 bytes: ${outcome(() => context.createDeviceBuffer(gpu.StorageMode.hostVisible, 0))}');
  print(
    '257 MiB: ${outcome(() => context.createDeviceBuffer(gpu.StorageMode.hostVisible, 257 << 20))}',
  );
  // Buffers are made until what they may hold together is reached, and the
  // next is refused; let go of, they can be made again.
  final held = <gpu.DeviceBuffer>[];
  final String stopped = outcome(() {
    while (held.length < 64) {
      held.add(context.createDeviceBuffer(gpu.StorageMode.devicePrivate, 16 << 20));
    }
    return 'never';
  });
  print('16 MiB buffers before one is refused: ${held.length} ($stopped)');

  held.clear();
  // Written faster than the device takes: each megabyte waits for room
  // behind the ones before it, and none is dropped.
  final gpu.DeviceBuffer big = context.createDeviceBuffer(gpu.StorageMode.hostVisible, 1 << 20);
  final ByteData megabyte = bytes(1 << 20);
  var sent = 0;
  for (var i = 0; i < 200; i++) {
    if (big.overwrite(megabyte)) {
      sent++;
    }
  }
  print('200 writes of a megabyte: $sent sent');

  // Flutter GPU's own host buffer, which is device buffers underneath.
  final gpu.HostBuffer host = context.createHostBuffer(blockLengthInBytes: 4096);
  final gpu.BufferView view = host.emplace(bytes(24));
  print('hostBuffer: ${view.lengthInBytes} bytes at ${view.offsetInBytes}');

  print('another isolate: ${await compute(inAnotherIsolate, 0)}');
  runApp(const ColoredBox(color: Color(0xFF2196F3)));
}
