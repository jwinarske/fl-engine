// A picture exported as a PNG at each of the first five frames of an
// animation, asked for before the frame is drawn. The device is said to be
// lost after the fifth (FL_RASTER_LOSE_DEVICE), with most of the PNGs still
// being made: each export is answered before the run ends.
import 'dart:ui' as ui;

import 'package:flutter/widgets.dart';

const int exports = 5;

void main() => runApp(const Exports());

class Exports extends StatefulWidget {
  const Exports({super.key});

  @override
  State<Exports> createState() => _ExportsState();
}

class _ExportsState extends State<Exports> with SingleTickerProviderStateMixin {
  late final AnimationController _controller = AnimationController(
    vsync: this,
    duration: const Duration(seconds: 1),
  )..repeat();

  late final ui.Image _image = _picture();
  int _asked = 0;

  /// Many colors, so that making a PNG of it takes a while.
  static ui.Image _picture() {
    final recorder = ui.PictureRecorder();
    final canvas = Canvas(recorder);
    for (var i = 0; i < 4096; i++) {
      canvas.drawRect(
        Rect.fromLTWH(i % 64 * 16.0, i ~/ 64 * 16.0, 16, 16),
        Paint()..color = Color(0xFF000000 | i * 40503 & 0xFFFFFF),
      );
    }
    return recorder.endRecording().toImageSync(1024, 1024);
  }

  Future<void> _export() async {
    final n = ++_asked;
    // ignore: avoid_print
    print('asked $n');
    String answer;
    try {
      final bytes = await _image.toByteData(format: ui.ImageByteFormat.png);
      answer = bytes == null ? 'nothing' : 'a picture';
    } catch (e) {
      answer = '$e';
    }
    // ignore: avoid_print
    print('answered $n: $answer');
  }

  @override
  void dispose() {
    _controller.dispose();
    super.dispose();
  }

  @override
  Widget build(BuildContext context) {
    return AnimatedBuilder(
      animation: _controller,
      builder: (context, _) {
        if (_asked < exports) {
          _export();
        }
        return ColoredBox(
          color: Color.lerp(
            const Color(0xFFFF0000),
            const Color(0xFF0000FF),
            _controller.value,
          )!,
        );
      },
    );
  }
}
