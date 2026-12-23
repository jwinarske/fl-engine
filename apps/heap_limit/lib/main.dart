// An app that holds 96 MiB of the Dart heap, a megabyte at a time, and
// says how far it got (#343). With no limit on the heap it holds it all;
// with the old generation limited to less, an allocation fails with an
// `OutOfMemoryError`, which it catches, lets go of what it held, and goes
// on to draw its frame.
import 'dart:typed_data';

import 'package:flutter/widgets.dart';

void main() {
  const want = 96;
  var held = <Uint8List>[];
  try {
    for (var i = 0; i < want; i++) {
      held.add(Uint8List(1 << 20));
    }
    // ignore: avoid_print
    print('held ${held.length} MiB');
  } on OutOfMemoryError {
    final got = held.length;
    held = <Uint8List>[];
    // ignore: avoid_print
    print('out of memory before $want MiB: ${got < want}');
  }
  runApp(const ColoredBox(color: Color(0xFF2E7D32)));
}
