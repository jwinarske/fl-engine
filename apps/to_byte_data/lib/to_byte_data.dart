// Readbacks, as lines: shared by main.dart, which prints them under
// fl-engine, and test/to_byte_data_test.dart, which writes the stock
// engine's to test/to_byte_data.txt.
import 'dart:async';
import 'dart:typed_data';
import 'dart:ui' as ui;

/// Four by two opaque texels, each its own color.
Future<ui.Image> decoded() {
  final px = Uint8List.fromList(<int>[
    255, 0, 0, 255, 0, 255, 0, 255, 0, 0, 255, 255, 255, 255, 255, 255, //
    10, 20, 30, 255, 40, 50, 60, 255, 70, 80, 90, 255, 0, 0, 0, 255,
  ]);
  final done = Completer<ui.Image>();
  ui.decodeImageFromPixels(px, 4, 2, ui.PixelFormat.rgba8888, done.complete);
  return done.future;
}

/// A 4x2 picture: opaque red, half-transparent green, clear, quarter blue,
/// over the top row; the bottom row clear.
ui.Picture picture() {
  final recorder = ui.PictureRecorder();
  final canvas = ui.Canvas(recorder);
  void cell(int i, ui.Color c) => canvas.drawRect(
    ui.Rect.fromLTWH(i.toDouble(), 0, 1, 1),
    ui.Paint()
      ..color = c
      ..isAntiAlias = false,
  );
  cell(0, const ui.Color(0xFFFF0000));
  cell(1, const ui.Color(0x8000FF00));
  cell(3, const ui.Color(0x400000FF));
  return recorder.endRecording();
}

String bytes(ByteData d) => d.buffer.asUint8List(d.offsetInBytes, d.lengthInBytes).join(' ');

String floats(ByteData d) => d.buffer
    .asFloat32List(d.offsetInBytes, d.lengthInBytes ~/ 4)
    .map((v) => v.toStringAsFixed(3))
    .join(' ');

/// `image`'s PNG, decoded again and read as RGBA: encoders differ in their
/// bytes, not in what they decode to.
Future<String> pngRoundTrip(ui.Image image) async {
  final png = (await image.toByteData(format: ui.ImageByteFormat.png))!;
  final codec = await ui.instantiateImageCodec(png.buffer.asUint8List(png.offsetInBytes, png.lengthInBytes));
  final frame = await codec.getNextFrame();
  return bytes((await frame.image.toByteData(format: ui.ImageByteFormat.rawStraightRgba))!);
}

Future<List<String>> readBacks() async {
  final lines = <String>[];
  Future<void> each(String name, ui.Image image) async {
    lines.add('$name size: ${image.width}x${image.height}');
    lines.add('$name rawRgba: ${bytes((await image.toByteData())!)}');
    lines.add(
      '$name rawStraightRgba: ${bytes((await image.toByteData(format: ui.ImageByteFormat.rawStraightRgba))!)}',
    );
    lines.add(
      '$name rawExtendedRgba128: ${floats((await image.toByteData(format: ui.ImageByteFormat.rawExtendedRgba128))!)}',
    );
    lines.add('$name png: ${await pngRoundTrip(image)}');
  }

  await each('decoded', await decoded());
  await each('snapshot', picture().toImageSync(4, 2));
  await each('toImage', await picture().toImage(4, 2));
  final float = picture().toImageSync(4, 2, targetFormat: ui.TargetPixelFormat.rgbaFloat32);
  lines.add(
    'float rawExtendedRgba128: ${floats((await float.toByteData(format: ui.ImageByteFormat.rawExtendedRgba128))!)}',
  );
  return lines;
}
