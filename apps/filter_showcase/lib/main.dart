// fl-engine example: four animated ImageFilter.shader effects, each over the
// same scene. A FragmentShader samples what its child drew as its last
// sampler, and the engine writes that input's size over the first vec2.
//
//   tools/flutter-app/build.sh .flutter apps/filter_showcase out
//   fl-dart run-app out/filter_showcase.so --assets out/filter_showcase.assets \
//       --font Roboto=Roboto-Regular.ttf --kms
//
// or a frame to a file: `1280x1440 --frames 30 --png showcase.png` in place
// of `--kms`. On a board, build with aarch64-unknown-linux-gnu as the fourth
// argument.
import 'dart:math' as math;
import 'dart:ui' as ui;

import 'package:flutter/widgets.dart';

Future<void> main() async {
  WidgetsFlutterBinding.ensureInitialized();
  final programs = await Future.wait([
    for (final name in ['ripple', 'chroma', 'pixelate', 'crt'])
      ui.FragmentProgram.fromAsset('shaders/$name.frag'),
  ]);
  runApp(Showcase(programs: programs));
}

class Showcase extends StatefulWidget {
  const Showcase({super.key, required this.programs});

  final List<ui.FragmentProgram> programs;

  @override
  State<Showcase> createState() => _ShowcaseState();
}

class _ShowcaseState extends State<Showcase> with SingleTickerProviderStateMixin {
  late final AnimationController _clock = AnimationController(
    vsync: this,
    duration: const Duration(seconds: 8),
  )..repeat();

  @override
  void dispose() {
    _clock.dispose();
    super.dispose();
  }

  /// A new filter each frame: its floats are read when it is first used.
  ui.ImageFilter _filter(int program, double value) {
    final shader = widget.programs[program].fragmentShader()
      ..setFloat(0, 0)
      ..setFloat(1, 0)
      ..setFloat(2, value);
    return ui.ImageFilter.shader(shader);
  }

  @override
  Widget build(BuildContext context) {
    return Directionality(
      textDirection: TextDirection.ltr,
      child: DefaultTextStyle(
        style: const TextStyle(fontFamily: 'Roboto', color: Color(0xFFE8ECF4)),
        child: ColoredBox(
          color: const Color(0xFF10131A),
          child: Padding(
            padding: const EdgeInsets.all(24),
            child: AnimatedBuilder(
              animation: _clock,
              builder: (context, _) {
                final t = _clock.value * 8; // seconds into the loop
                final block = 4 + 14 * (0.5 + 0.5 * math.sin(t * math.pi / 2));
                final panels = [
                  ('Ripple', 'rings spreading from the middle', _filter(0, t)),
                  ('Chromatic split', 'red and blue pulled apart', _filter(1, t * math.pi / 2)),
                  ('Pixelate', '${block.round()} px blocks', _filter(2, block)),
                  ('CRT', 'bulge, scanlines, a rolling band', _filter(3, t)),
                ];
                return Column(
                  crossAxisAlignment: CrossAxisAlignment.start,
                  children: [
                    const Text(
                      'ImageFilter.shader',
                      style: TextStyle(fontSize: 40, fontWeight: FontWeight.w300),
                    ),
                    const SizedBox(height: 4),
                    const Text(
                      'Four fragment shaders filtering one scene, drawn by fl-engine',
                      style: TextStyle(fontSize: 18, color: Color(0xFF8A93A6)),
                    ),
                    const SizedBox(height: 20),
                    Expanded(child: _Grid(panels: panels)),
                  ],
                );
              },
            ),
          ),
        ),
      ),
    );
  }
}

class _Grid extends StatelessWidget {
  const _Grid({required this.panels});

  final List<(String, String, ui.ImageFilter)> panels;

  @override
  Widget build(BuildContext context) {
    Widget cell((String, String, ui.ImageFilter) p) => Expanded(
      child: Padding(
        padding: const EdgeInsets.all(10),
        child: Column(
          crossAxisAlignment: CrossAxisAlignment.start,
          children: [
            Expanded(
              child: ClipRRect(
                borderRadius: BorderRadius.circular(14),
                child: ImageFiltered(imageFilter: p.$3, child: const _Postcard()),
              ),
            ),
            const SizedBox(height: 10),
            Text(p.$1, style: const TextStyle(fontSize: 22)),
            Text(p.$2, style: const TextStyle(fontSize: 15, color: Color(0xFF8A93A6))),
          ],
        ),
      ),
    );
    return Column(
      children: [
        Expanded(child: Row(children: [cell(panels[0]), cell(panels[1])])),
        Expanded(child: Row(children: [cell(panels[2]), cell(panels[3])])),
      ],
    );
  }
}

/// The scene each filter takes as its input: a sky, a sun, hills, a lake
/// with stripes of light on it, and a word.
class _Postcard extends StatelessWidget {
  const _Postcard();

  @override
  Widget build(BuildContext context) {
    return Stack(
      fit: StackFit.expand,
      children: [
        const CustomPaint(painter: _Scene()),
        Align(
          alignment: const Alignment(0, -0.55),
          child: Text(
            'fl-engine',
            style: TextStyle(
              fontSize: 44,
              fontWeight: FontWeight.w700,
              color: const Color(0xFFFFFFFF),
              shadows: [
                Shadow(color: const Color(0x99000000), blurRadius: 8, offset: const Offset(0, 2)),
              ],
            ),
          ),
        ),
      ],
    );
  }
}

class _Scene extends CustomPainter {
  const _Scene();

  @override
  void paint(Canvas canvas, Size size) {
    final w = size.width, h = size.height;
    final horizon = h * 0.62;
    canvas.drawRect(
      Offset.zero & size,
      Paint()
        ..shader = ui.Gradient.linear(
          Offset.zero,
          Offset(0, horizon),
          const [Color(0xFF2B1B5A), Color(0xFFE0507A), Color(0xFFFFB066)],
          const [0, 0.65, 1],
        ),
    );
    final sun = Offset(w * 0.5, horizon - h * 0.04);
    canvas.drawCircle(
      sun,
      h * 0.2,
      Paint()
        ..shader = ui.Gradient.radial(sun, h * 0.2, const [Color(0xFFFFF3B0), Color(0xFFFFC14D)]),
    );
    for (final (dy, amp, color) in [
      (0.0, 0.07, const Color(0xFF5B2A6E)),
      (0.04, 0.05, const Color(0xFF3A1D52)),
    ]) {
      final hills = Path()..moveTo(0, horizon);
      for (var x = 0.0; x <= w; x += w / 40) {
        hills.lineTo(x, horizon - h * (dy + amp * (0.5 + 0.5 * math.sin(x / w * 9 + dy * 40))));
      }
      hills
        ..lineTo(w, horizon)
        ..close();
      canvas.drawPath(hills, Paint()..color = color);
    }
    canvas.drawRect(
      Rect.fromLTRB(0, horizon, w, h),
      Paint()
        ..shader = ui.Gradient.linear(Offset(0, horizon), Offset(0, h), const [
          Color(0xFF3B2468),
          Color(0xFF0E1530),
        ]),
    );
    final glint = Paint()..color = const Color(0xCCFFD27A);
    for (var i = 0; i < 9; i++) {
      final y = horizon + (h - horizon) * (0.08 + i * 0.1);
      final half = w * (0.18 - i * 0.015);
      canvas.drawRRect(
        RRect.fromRectAndRadius(
          Rect.fromCenter(center: Offset(w * 0.5, y), width: half * 2, height: 4),
          const Radius.circular(2),
        ),
        glint,
      );
    }
  }

  @override
  bool shouldRepaint(_Scene oldDelegate) => false;
}
