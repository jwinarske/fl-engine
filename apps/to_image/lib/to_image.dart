// The to_image program's scene, shared by main.dart and
// test/golden_test.dart so both engines draw the same tree.
import 'dart:ui' as ui;

import 'package:flutter/widgets.dart';

/// A 40x40 picture: a quartered square, a disc and a bar, so a flip, a
/// scale or a crop of it shows.
ui.Picture motif() {
  final recorder = ui.PictureRecorder();
  final canvas = Canvas(recorder);
  canvas.drawRect(const Rect.fromLTWH(0, 0, 20, 20), Paint()..color = const Color(0xFFE53935));
  canvas.drawRect(const Rect.fromLTWH(20, 0, 20, 20), Paint()..color = const Color(0xFF43A047));
  canvas.drawRect(const Rect.fromLTWH(0, 20, 20, 20), Paint()..color = const Color(0xFF1E88E5));
  canvas.drawCircle(const Offset(30, 30), 8, Paint()..color = const Color(0xFFFDD835));
  canvas.drawRect(const Rect.fromLTWH(4, 16, 32, 8), Paint()..color = const Color(0x80000000));
  return recorder.endRecording();
}

/// `motif` as a scene, offset within a 60x60 frame.
ui.Scene motifScene() {
  final builder = ui.SceneBuilder();
  builder.pushOffset(10, 10);
  builder.addPicture(Offset.zero, motif());
  builder.pop();
  return builder.build();
}

/// What the cells draw: the four ways to make a snapshot, and one of one.
class Inputs {
  Inputs({
    required this.pictureSync,
    required this.sceneSync,
    required this.pictureAsync,
    required this.sceneAsync,
    required this.ofSnapshot,
  });

  final ui.Image pictureSync;
  final ui.Image sceneSync;
  final ui.Image pictureAsync;
  final ui.Image sceneAsync;
  final ui.Image ofSnapshot;
}

Future<Inputs> loadInputs() async {
  final pictureSync = motif().toImageSync(40, 40);
  final sceneSync = motifScene().toImageSync(60, 60);
  final pictureAsync = await motif().toImage(40, 40);
  final sceneAsync = await motifScene().toImage(60, 60);
  // The first snapshot drawn turned and halved into another.
  final recorder = ui.PictureRecorder();
  final canvas = Canvas(recorder);
  canvas.translate(20, 20);
  canvas.rotate(0.5);
  canvas.drawImageRect(
    pictureSync,
    const Rect.fromLTWH(0, 0, 40, 40),
    const Rect.fromLTWH(-10, -10, 20, 20),
    Paint(),
  );
  final ofSnapshot = recorder.endRecording().toImageSync(40, 40);
  return Inputs(
    pictureSync: pictureSync,
    sceneSync: sceneSync,
    pictureAsync: pictureAsync,
    sceneAsync: sceneAsync,
    ofSnapshot: ofSnapshot,
  );
}

/// Five cells 140x140 logical in an 800x600 view, each a snapshot drawn
/// three times its size, at nearest so its texels show.
class SnapshotCells extends StatelessWidget {
  const SnapshotCells({super.key, required this.inputs});

  final Inputs inputs;

  @override
  Widget build(BuildContext context) {
    return CustomPaint(size: const Size(800, 600), painter: _Cells(inputs));
  }
}

class _Cells extends CustomPainter {
  _Cells(this.inputs);

  final Inputs inputs;

  @override
  void paint(Canvas canvas, Size size) {
    canvas.drawColor(const Color(0xFFFFFFFF), BlendMode.src);
    final images = [
      inputs.pictureSync,
      inputs.sceneSync,
      inputs.pictureAsync,
      inputs.sceneAsync,
      inputs.ofSnapshot,
    ];
    for (var i = 0; i < images.length; i++) {
      final image = images[i];
      final x = 20.0 + (i % 4) * 190;
      final y = 60.0 + (i ~/ 4) * 260;
      canvas.drawImageRect(
        image,
        Rect.fromLTWH(0, 0, image.width.toDouble(), image.height.toDouble()),
        Rect.fromLTWH(x, y, image.width * 3.0, image.height * 3.0),
        Paint()..filterQuality = FilterQuality.none,
      );
    }
  }

  @override
  bool shouldRepaint(_Cells old) => false;
}
