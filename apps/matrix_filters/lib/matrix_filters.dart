// The matrix_filters program's scene, shared by main.dart and
// test/golden_test.dart so both engines draw the same tree.
import 'dart:math' as math;
import 'dart:typed_data';
import 'dart:ui' as ui;

import 'package:flutter/widgets.dart';

/// A turn of a forty-eighth about the cell's center, and a nudge: what each
/// cell's filter does to what it was handed. Stated in the cell's own space,
/// as ImageFilter.matrix is.
Float64List _turn({double scale = 1}) {
  final m = Matrix4.identity()
    ..translateByDouble(90.0, 90.0, 0, 1)
    ..rotateZ(math.pi / 24)
    ..scaleByDouble(scale, scale, 1, 1)
    ..translateByDouble(-90.0, -90.0, 0, 1)
    ..translateByDouble(6.0, 4.0, 0, 1);
  return m.storage;
}

ui.ImageFilter _matrix({double scale = 1, FilterQuality quality = FilterQuality.medium}) =>
    ui.ImageFilter.matrix(_turn(scale: scale), filterQuality: quality);

/// Cells 180x180 logical, four across, each the filter used another way.
class MatrixFilterCells extends StatelessWidget {
  const MatrixFilterCells({super.key});

  @override
  Widget build(BuildContext context) {
    const pattern = CustomPaint(size: Size(180, 180), painter: _Pattern());
    final cells = <Widget>[
      // A layer: SceneBuilder.pushImageFilter.
      ImageFiltered(imageFilter: _matrix(), child: pattern),
      // Magnified, the layer's own pixels enlarged.
      ImageFiltered(imageFilter: _matrix(scale: 1.2, quality: FilterQuality.low), child: pattern),
      // A save layer with the filter on its paint.
      CustomPaint(size: const Size(180, 180), painter: _Layered(_matrix())),
      // A paint's own filter, on one rounded rectangle.
      CustomPaint(size: const Size(180, 180), painter: _Filtered(_matrix())),
      // Under a scale and a translation: the matrix is in the cell's space.
      Transform(
        transform: Matrix4.identity()
          ..translateByDouble(30.0, 20.0, 0, 1)
          ..scaleByDouble(0.7, 0.8, 1, 1),
        child: ImageFiltered(imageFilter: _matrix(), child: pattern),
      ),
      // A backdrop: the stripes under it, moved, inside a clip.
      ClipRect(
        child: Stack(fit: StackFit.expand, children: [
          pattern,
          BackdropFilter(filter: _matrix(), child: const SizedBox.expand()),
        ]),
      ),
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

/// Vertical stripes, a circle, and a bar that shows which way is up.
class _Pattern extends CustomPainter {
  const _Pattern();

  @override
  void paint(Canvas canvas, Size size) {
    const colors = [Color(0xFF1E88E5), Color(0xFFFDD835), Color(0xFFE53935), Color(0xFF43A047)];
    for (var i = 0; i < 12; i++) {
      canvas.drawRect(Rect.fromLTWH(i * 15.0, 0, 15, size.height), Paint()..color = colors[i % 4]);
    }
    canvas.drawCircle(size.center(Offset.zero), 50, Paint()..color = const Color(0xFF5E35B1));
    canvas.drawRect(const Rect.fromLTWH(80, 20, 20, 60), Paint()..color = const Color(0xFF212121));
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
    canvas.drawRRect(
      RRect.fromRectAndRadius(const Rect.fromLTWH(40, 60, 100, 60), const Radius.circular(12)),
      Paint()
        ..color = const Color(0xFFFFFFFF)
        ..imageFilter = filter,
    );
  }

  @override
  bool shouldRepaint(_Filtered old) => false;
}
