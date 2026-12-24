// An app that holds 256 MiB of the Dart heap, 32 MiB at a time, and says
// how far it got (#343). With no limit on the heap it holds it all; with
// the old generation limited to less, an allocation fails with an
// `OutOfMemoryError`, which it catches, lets go of what it held, and goes
// on to draw its frame.
//
// In pieces much larger than anything else it allocates, so that the one
// refused leaves room: a heap with none left for the handler itself, or
// for the collector to move a young object into, is the VM's end
// (`Out of memory`, fatal), not an error to catch.
import 'dart:typed_data';

import 'package:flutter/widgets.dart';

void main() {
  const piece = 32;
  const want = 256;
  var held = <Uint8List>[];
  try {
    for (var i = 0; i < want ~/ piece; i++) {
      held.add(Uint8List(piece << 20));
    }
    // ignore: avoid_print
    print('held ${held.length * piece} MiB');
  } on OutOfMemoryError {
    final got = held.length * piece;
    held = <Uint8List>[];
    // ignore: avoid_print
    print('out of memory before $want MiB: ${got < want}');
  }
  runApp(const ColoredBox(color: Color(0xFF2E7D32)));
}
