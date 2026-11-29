// The fragment_shader program's scene, shared by main.dart and
// test/golden_test.dart so both engines draw the same tree.
import 'dart:math' as math;
import 'dart:typed_data';
import 'dart:ui' as ui;

import 'package:flutter/widgets.dart';

/// The program, loaded as an app loads one.
Future<ui.FragmentProgram> loadCells() => ui.FragmentProgram.fromAsset('shaders/cells.frag');

/// Cells 180x180 logical, four across and two down, each drawn with the one
/// shader in a different setting.
class FragmentShaderCells extends StatelessWidget {
  const FragmentShaderCells({super.key, required this.program});

  final ui.FragmentProgram program;

  @override
  Widget build(BuildContext context) {
    return CustomPaint(size: const Size(800, 600), painter: _Cells(program.fragmentShader()));
  }
}

class _Cells extends CustomPainter {
  _Cells(this.shader);

  final ui.FragmentShader shader;

  static const double _side = 180;

  /// The shader's floats in Dart order: uSize, uPhase, uTint, uBands[2],
  /// uWarp by column.
  void _set({double phase = 0, List<double> tint = const [1, 1, 1], double turn = 0}) {
    final c = math.cos(turn), s = math.sin(turn);
    final floats = <double>[
      _side, _side, //
      phase,
      ...tint,
      0.9, 0.2, 0.1, // uBands[0]
      0.1, 0.8, 0.3, // uBands[1]
      c, s, 0, -s, c, 0, 0, 0, 1, // uWarp
    ];
    for (var i = 0; i < floats.length; i++) {
      shader.setFloat(i, floats[i]);
    }
  }

  @override
  void paint(Canvas canvas, Size size) {
    canvas.drawColor(const Color(0xFFFFFFFF), BlendMode.src);
    final square = Offset.zero & const Size(_side, _side);
    final paint = Paint()..shader = shader;
    var i = 0;
    // Each cell's own origin, so FlutterFragCoord() runs over the shape's
    // own 0..180 whatever placed it.
    void cell(void Function() draw) {
      canvas.save();
      canvas.translate((i % 4) * 200.0 + 10, (i ~/ 4) * 200.0 + 110);
      draw();
      canvas.restore();
      i++;
    }

    // Plain.
    _set();
    cell(() => canvas.drawRect(square, paint));
    // Two draws of one shader, a setFloat between them: each keeps the
    // floats it was drawn with.
    cell(() {
      _set(phase: 1.5, tint: [1, 0.6, 0.6]);
      canvas.drawRect(Offset.zero & const Size(_side, _side / 2), paint);
      _set(phase: 3, tint: [0.6, 0.6, 1], turn: 0.6);
      canvas.drawRect(const Offset(0, _side / 2) & const Size(_side, _side / 2), paint);
    });
    // Rotated and scaled about the cell's center: the pattern turns with it.
    _set(turn: 0.3);
    cell(() {
      canvas.translate(_side / 2, _side / 2);
      canvas.rotate(0.5);
      canvas.scale(0.7, 0.85);
      canvas.translate(-_side / 2, -_side / 2);
      canvas.drawRect(square, paint);
    });
    // Clipped by a rounded rectangle.
    cell(() {
      canvas.clipRRect(RRect.fromRectAndRadius(square.deflate(12), const Radius.circular(40)));
      canvas.drawRect(square, paint);
    });
    // In an opacity layer.
    _set(phase: 0.8);
    cell(() {
      canvas.saveLayer(square, Paint()..color = const Color(0x80000000));
      canvas.drawRect(square, paint);
      canvas.restore();
    });
    // A circle: tessellated, not a rectangle.
    cell(() => canvas.drawCircle(const Offset(_side / 2, _side / 2), _side / 2 - 6, paint));
    // The paint's alpha at a half, which the stock engine does not apply to
    // a runtime effect.
    cell(() => canvas.drawRect(square, Paint()
      ..shader = shader
      ..color = const Color(0x80000000)));
    // In perspective.
    cell(() {
      final m = Float64List(16)
        ..[0] = 1
        ..[5] = 1
        ..[10] = 1
        ..[15] = 1
        ..[3] = 0.0015
        ..[7] = 0.0008;
      canvas.transform(m);
      canvas.drawRect(square, paint);
    });
  }

  @override
  bool shouldRepaint(_Cells old) => false;
}
