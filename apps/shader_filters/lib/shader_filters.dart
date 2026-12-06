// The shader_filters program's scene, shared by main.dart and
// test/golden_test.dart so both engines draw the same tree.
import 'dart:ui' as ui;

import 'package:flutter/widgets.dart';

/// The program, loaded as an app loads one.
Future<ui.FragmentProgram> loadRipple() => ui.FragmentProgram.fromAsset('shaders/ripple.frag');

/// Cells 180x180 logical, four across, each the filter used another way.
class ShaderFilterCells extends StatelessWidget {
  const ShaderFilterCells({super.key, required this.program});

  final ui.FragmentProgram program;

  /// A filter of its own shader: the floats are read when the filter is
  /// first used, so two filters never share one.
  ///
  /// [quality] is how the filter's input, the layer, is sampled: at the
  /// nearest texel unless it says otherwise.
  ui.ImageFilter _ripple({
    double wave = 0.03,
    List<double> tint = const [1, 1, 1],
    FilterQuality quality = FilterQuality.none,
  }) {
    final shader = program.fragmentShader();
    // uSize first, which the engine writes over.
    final floats = <double>[0, 0, wave, ...tint];
    for (var i = 0; i < floats.length; i++) {
      shader.setFloat(i, floats[i]);
    }
    return ui.ImageFilter.shader(shader, filterQuality: quality);
  }

  @override
  Widget build(BuildContext context) {
    const pattern = CustomPaint(size: Size(180, 180), painter: _Pattern());
    final cells = <Widget>[
      // A layer: SceneBuilder.pushImageFilter.
      ImageFiltered(imageFilter: _ripple(), child: pattern),
      // Tinted, the wave flat.
      ImageFiltered(imageFilter: _ripple(wave: 0, tint: [1, 0.6, 0.3]), child: pattern),
      // A save layer with the filter on its paint.
      CustomPaint(size: const Size(180, 180), painter: _Layered(_ripple(wave: 0.05))),
      // A paint's own filter, on one circle.
      CustomPaint(size: const Size(180, 180), painter: _Filtered(_ripple(wave: 0.08))),
      // A backdrop: the stripes under it, filtered, inside a clip. The
      // program is handed the whole frame behind it, as Impeller hands it,
      // so its ripple's period is a fraction of the frame's height.
      ClipRect(
        child: Stack(fit: StackFit.expand, children: [
          pattern,
          BackdropFilter(filter: _ripple(wave: 0.03), child: const SizedBox.expand()),
        ]),
      ),
      // Under a scale and a translation.
      Transform(
        transform: Matrix4.identity()
          ..translate(30.0, 20.0)
          ..scale(0.7, 0.8),
        child: ImageFiltered(imageFilter: _ripple(wave: 0.04), child: pattern),
      ),
      // The layer sampled between its texels: linearly, and as `high` asks,
      // which Impeller samples as `medium`, linearly between mip levels a
      // layer has one of. The first cell is the same ripple at the nearest
      // texel; here a stripe's edge is blended where the ripple bends it.
      ImageFiltered(imageFilter: _ripple(quality: FilterQuality.low), child: pattern),
      ImageFiltered(imageFilter: _ripple(quality: FilterQuality.high), child: pattern),
    ];
    return Directionality(
      textDirection: TextDirection.ltr,
      child: Container(
        color: const Color(0xFFFFFFFF),
        width: 800,
        height: 600,
        padding: const EdgeInsets.fromLTRB(10, 110, 10, 0),
        alignment: Alignment.topLeft,
        child: Wrap(
          spacing: 20,
          runSpacing: 20,
          children: [for (final c in cells) SizedBox(width: 180, height: 180, child: c)],
        ),
      ),
    );
  }
}

/// Vertical stripes and a circle across them: a ripple bends the stripes,
/// a tint recolors both.
class _Pattern extends CustomPainter {
  const _Pattern();

  @override
  void paint(Canvas canvas, Size size) {
    const colors = [Color(0xFF1E88E5), Color(0xFFFDD835), Color(0xFFE53935), Color(0xFF43A047)];
    for (var i = 0; i < 12; i++) {
      canvas.drawRect(Rect.fromLTWH(i * 15.0, 0, 15, size.height), Paint()..color = colors[i % 4]);
    }
    canvas.drawCircle(size.center(Offset.zero), 50, Paint()..color = const Color(0xFF5E35B1));
  }

  @override
  bool shouldRepaint(_Pattern old) => false;
}

class _Layered extends CustomPainter {
  _Layered(this.filter);

  final ui.ImageFilter filter;

  @override
  void paint(Canvas canvas, Size size) {
    canvas.saveLayer(Offset.zero & size, Paint()..imageFilter = filter);
    const _Pattern().paint(canvas, size);
    canvas.restore();
  }

  @override
  bool shouldRepaint(_Layered old) => false;
}

class _Filtered extends CustomPainter {
  _Filtered(this.filter);

  final ui.ImageFilter filter;

  @override
  void paint(Canvas canvas, Size size) {
    const _Pattern().paint(canvas, size);
    canvas.drawCircle(
      size.center(Offset.zero),
      40,
      Paint()
        ..color = const Color(0xFFFFFFFF)
        ..imageFilter = filter,
    );
  }

  @override
  bool shouldRepaint(_Filtered old) => false;
}
