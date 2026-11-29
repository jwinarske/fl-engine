// The fragment_images program's scene, shared by main.dart and
// test/golden_test.dart so both engines draw the same tree.
import 'dart:async';
import 'dart:typed_data';
import 'dart:ui' as ui;

import 'package:flutter/widgets.dart';

/// The program, loaded as an app loads one.
Future<ui.FragmentProgram> loadSamples() => ui.FragmentProgram.fromAsset('shaders/samples.frag');

Future<ui.Image> _image(Uint8List px, int side) {
  final done = Completer<ui.Image>();
  ui.decodeImageFromPixels(px, side, side, ui.PixelFormat.rgba8888, done.complete);
  return done.future;
}

/// 8x8 texels, each its own color: red across, green down, blue on the
/// checkerboard, so a magnified texel's edges show how it was filtered.
Future<ui.Image> blocks() {
  final px = Uint8List(8 * 8 * 4);
  for (var y = 0; y < 8; y++) {
    for (var x = 0; x < 8; x++) {
      px.setAll((y * 8 + x) * 4, [x * 36, y * 36, (x + y).isEven ? 255 : 40, 255]);
    }
  }
  return _image(px, 8);
}

/// 1024x1024 texels of one-texel stripes, black and a color that ramps
/// down the image: minified into a cell of 360 pixels, its base level
/// aliases and its mip chain averages.
Future<ui.Image> stripes() {
  const side = 1024;
  final px = Uint8List(side * side * 4);
  for (var y = 0; y < side; y++) {
    final ramp = y ~/ 4;
    for (var x = 0; x < side; x++) {
      if ((x + (y ~/ 2)).isEven) {
        px.setAll((y * side + x) * 4, [255, ramp, 255 - ramp, 255]);
      } else {
        px[(y * side + x) * 4 + 3] = 255;
      }
    }
  }
  return _image(px, side);
}

/// What the scene draws with.
class Inputs {
  const Inputs(this.program, this.blocks, this.stripes);

  final ui.FragmentProgram program;
  final ui.Image blocks;
  final ui.Image stripes;
}

Future<Inputs> loadInputs() async => Inputs(await loadSamples(), await blocks(), await stripes());

/// Cells 180x180 logical, four across and two down, each a setting of the
/// one shader.
class FragmentImageCells extends StatelessWidget {
  const FragmentImageCells({super.key, required this.inputs});

  final Inputs inputs;

  @override
  Widget build(BuildContext context) {
    return CustomPaint(size: const Size(800, 600), painter: _Cells(inputs));
  }
}

class _Cells extends CustomPainter {
  _Cells(this.inputs) : shader = inputs.program.fragmentShader();

  final Inputs inputs;
  final ui.FragmentShader shader;

  static const double _side = 180;

  void _set({
    required ui.Image first,
    required FilterQuality firstQuality,
    required FilterQuality secondQuality,
    ui.Image? second,
    double scale = 1,
    double offset = 0,
    double blend = 0,
  }) {
    final floats = <double>[_side, _side, scale, scale, offset, offset, blend];
    for (var i = 0; i < floats.length; i++) {
      shader.setFloat(i, floats[i]);
    }
    shader.setImageSampler(0, first, filterQuality: firstQuality);
    shader.setImageSampler(1, second ?? inputs.stripes, filterQuality: secondQuality);
  }

  @override
  void paint(Canvas canvas, Size size) {
    canvas.drawColor(const Color(0xFFFFFFFF), BlendMode.src);
    final square = Offset.zero & const Size(_side, _side);
    var i = 0;
    void cell(void Function() draw) {
      canvas.save();
      canvas.translate((i % 4) * 200.0 + 10, (i ~/ 4) * 200.0 + 110);
      draw();
      canvas.restore();
      i++;
    }

    final b = inputs.blocks, s = inputs.stripes;
    // Magnified, nearest: FilterQuality.none, setImageSampler's default.
    // Set before the paint takes the shader, which asserts every sampler is.
    _set(first: b, firstQuality: FilterQuality.none, secondQuality: FilterQuality.none);
    final paint = Paint()..shader = shader;
    cell(() => canvas.drawRect(square, paint));
    // Magnified, linear.
    _set(first: b, firstQuality: FilterQuality.low, secondQuality: FilterQuality.none);
    cell(() => canvas.drawRect(square, paint));
    // Outside the unit square: clamped to the edge texels.
    _set(first: b, firstQuality: FilterQuality.none, secondQuality: FilterQuality.none, scale: 2.5, offset: -0.75);
    cell(() => canvas.drawRect(square, paint));
    // Minified from the base level, then from the mip chain.
    _set(first: b, firstQuality: FilterQuality.none, secondQuality: FilterQuality.low, blend: 1);
    cell(() => canvas.drawRect(square, paint));
    _set(first: b, firstQuality: FilterQuality.none, secondQuality: FilterQuality.medium, blend: 1);
    cell(() => canvas.drawRect(square, paint));
    // Both images at once, the second at high.
    _set(first: b, firstQuality: FilterQuality.none, secondQuality: FilterQuality.high, blend: 0.5);
    cell(() => canvas.drawRect(square, paint));
    // Turned and scaled: nearest follows the texels, not the screen.
    _set(first: b, firstQuality: FilterQuality.none, secondQuality: FilterQuality.none);
    cell(() {
      canvas.translate(_side / 2, _side / 2);
      canvas.rotate(0.4);
      canvas.scale(0.8, 0.9);
      canvas.translate(-_side / 2, -_side / 2);
      canvas.drawCircle(const Offset(_side / 2, _side / 2), _side / 2, paint);
    });
    // The images swapped, the stripes magnified at nearest.
    _set(first: s, firstQuality: FilterQuality.none, second: b, secondQuality: FilterQuality.low, scale: 0.06, offset: 0.4, blend: 0.3);
    cell(() => canvas.drawRect(square, paint));
  }

  @override
  bool shouldRepaint(_Cells old) => false;
}
