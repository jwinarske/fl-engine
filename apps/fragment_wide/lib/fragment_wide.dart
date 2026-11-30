// The fragment_wide program's scene, shared by main.dart and
// test/golden_test.dart so both engines draw the same tree.
import 'dart:async';
import 'dart:typed_data';
import 'dart:ui' as ui;

import 'package:flutter/widgets.dart';

/// The program, loaded as an app loads one.
Future<ui.FragmentProgram> loadWide() => ui.FragmentProgram.fromAsset('shaders/wide.frag');

/// 8x8 texels, each its own color: red across, green down, blue on the
/// checkerboard.
Future<ui.Image> blocks() {
  final px = Uint8List(8 * 8 * 4);
  for (var y = 0; y < 8; y++) {
    for (var x = 0; x < 8; x++) {
      px.setAll((y * 8 + x) * 4, [x * 36, y * 36, (x + y).isEven ? 255 : 40, 255]);
    }
  }
  final done = Completer<ui.Image>();
  ui.decodeImageFromPixels(px, 8, 8, ui.PixelFormat.rgba8888, done.complete);
  return done.future;
}

/// What the scene draws with.
class Inputs {
  const Inputs(this.program, this.blocks);

  final ui.FragmentProgram program;
  final ui.Image blocks;
}

Future<Inputs> loadInputs() async => Inputs(await loadWide(), await blocks());

/// Three rows 760x160 logical, each the one shader with its own 70 floats,
/// so the draws' blocks are packed one after another.
class FragmentWideCells extends StatelessWidget {
  const FragmentWideCells({super.key, required this.inputs});

  final Inputs inputs;

  @override
  Widget build(BuildContext context) {
    return CustomPaint(size: const Size(800, 600), painter: _Cells(inputs));
  }
}

class _Cells extends CustomPainter {
  _Cells(this.inputs);

  final Inputs inputs;

  static const Size _cell = Size(760, 160);

  /// The row's shader: band `i` a hue around the wheel, turned by `turn`,
  /// with the image blended in by `blend` times how far along the band is.
  ui.FragmentShader _shader(double turn, double blend) {
    final shader = inputs.program.fragmentShader();
    var f = 0;
    shader.setFloat(f++, _cell.width);
    shader.setFloat(f++, _cell.height);
    for (var i = 0; i < 17; i++) {
      final c = HSVColor.fromAHSV(1, (i * 360 / 17 + turn) % 360, 0.8, 0.9).toColor();
      shader.setFloat(f++, c.r);
      shader.setFloat(f++, c.g);
      shader.setFloat(f++, c.b);
      shader.setFloat(f++, blend * i / 16);
    }
    shader.setImageSampler(0, inputs.blocks);
    return shader;
  }

  @override
  void paint(Canvas canvas, Size size) {
    canvas.drawColor(const Color(0xFFFFFFFF), BlendMode.src);
    final rows = [(0.0, 0.0), (120.0, 0.5), (240.0, 1.0)];
    for (var i = 0; i < rows.length; i++) {
      final (turn, blend) = rows[i];
      canvas.save();
      canvas.translate(20, 30 + i * 190.0);
      canvas.drawRect(Offset.zero & _cell, Paint()..shader = _shader(turn, blend));
      canvas.restore();
    }
  }

  @override
  bool shouldRepaint(_Cells old) => false;
}
