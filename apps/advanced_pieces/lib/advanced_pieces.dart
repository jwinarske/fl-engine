// The advanced pieces program's scene, shared by main.dart and
// test/golden_test.dart so both engines draw the same tree.
//
// Glyphs and sprites of one call that overlap, in advanced blend modes. One
// call is one draw, and in an advanced mode each piece of it blends against
// what was under the whole draw: where a later piece was transparent it wrote
// that back over an earlier one, and letters and sprites lost parts
// (emblema #504).
import 'dart:async';
import 'dart:io';
import 'dart:typed_data';
import 'dart:ui' as ui;

import 'package:flutter/widgets.dart';

/// Roboto's italic, from the cache.
Future<void> loadFonts() async {
  final String root = Platform.environment['FLUTTER_ROOT'] ?? '';
  final String dir = '$root/bin/cache/artifacts/material_fonts';
  await ui.loadFontFromList(File('$dir/Roboto-Italic.ttf').readAsBytesSync(), fontFamily: 'Roboto');
}

/// A 16x16 sprite, white in its right half and transparent in its left.
Future<ui.Image> halfSprite() {
  final px = Uint8List(16 * 16 * 4);
  for (var y = 0; y < 16; y++) {
    for (var x = 8; x < 16; x++) {
      px.setAll((y * 16 + x) * 4, const [255, 255, 255, 255]);
    }
  }
  final done = Completer<ui.Image>();
  ui.decodeImageFromPixels(px, 16, 16, ui.PixelFormat.rgba8888, done.complete);
  return done.future;
}

const List<BlendMode> modes = <BlendMode>[
  BlendMode.multiply,
  BlendMode.screen,
  BlendMode.difference,
  BlendMode.overlay,
];

/// A row a mode, 800x100 logical: kerned italic text, then six sprites, each
/// over the one before by half its width.
class AdvancedPieces extends StatelessWidget {
  const AdvancedPieces({super.key, required this.sprite});

  final ui.Image sprite;

  @override
  Widget build(BuildContext context) => Directionality(
    textDirection: TextDirection.ltr,
    child: CustomPaint(painter: _Painter(sprite), size: const Size(800, 400)),
  );
}

class _Painter extends CustomPainter {
  _Painter(this.sprite);

  final ui.Image sprite;

  @override
  void paint(Canvas canvas, Size size) {
    canvas.drawRect(Offset.zero & size, Paint()..color = const Color(0xFFFFFFFF));
    for (var i = 0; i < modes.length; i++) {
      final top = i * 100.0;
      // Flat gray on the left; a gradient on the right, where the modes
      // differ from one another.
      canvas.drawRect(Rect.fromLTWH(0, top, 400, 100), Paint()..color = const Color(0xFFCCCCCC));
      final right = Rect.fromLTWH(400, top, 400, 100);
      canvas.drawRect(
        right,
        Paint()
          ..shader = ui.Gradient.linear(right.topLeft, right.topRight, <Color>[
            const Color(0xFF1E88E5),
            const Color(0xFFFDD835),
          ]),
      );
      for (final left in <double>[0, 400]) {
        final paint = Paint()
          ..color = const Color(0xFF8E24AA)
          ..blendMode = modes[i];
        final text = ui.ParagraphBuilder(ui.ParagraphStyle(fontFamily: 'Roboto', fontSize: 36))
          ..pushStyle(ui.TextStyle(foreground: paint, fontStyle: FontStyle.italic, letterSpacing: -4))
          ..addText('fjord Wavy AVA');
        final p = text.build()..layout(const ui.ParagraphConstraints(width: 380));
        canvas.drawParagraph(p, Offset(left + 8, top + 4));
        canvas.drawAtlas(
          sprite,
          <RSTransform>[for (var k = 0; k < 6; k++) RSTransform(2, 0, left + 24 + k * 16, top + 58)],
          <Rect>[for (var k = 0; k < 6; k++) const Rect.fromLTWH(0, 0, 16, 16)],
          <Color>[for (var k = 0; k < 6; k++) const Color(0xFF00897B)],
          BlendMode.dstIn,
          null,
          Paint()..blendMode = modes[i],
        );
      }
    }
  }

  @override
  bool shouldRepaint(_Painter oldDelegate) => false;
}
