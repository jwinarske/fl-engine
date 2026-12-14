// The reference frame: the stock engine's flutter_tester, with Impeller and
// Flutter GPU, renders the scenes at the size and DPR fl-engine's app lane
// uses.
//
//     flutter test --enable-impeller --enable-flutter-gpu --update-goldens
import 'package:flutter/foundation.dart';
import 'package:flutter/widgets.dart';
import 'package:flutter_test/flutter_test.dart';
import 'package:scenes/scenes.dart';

void main() {
  testWidgets('scenes at 1200x900, DPR 1', (tester) async {
    tester.view.physicalSize = const Size(1200, 900);
    tester.view.devicePixelRatio = 1;
    addTearDown(tester.view.reset);
    // flutter_tester reports Android; fl-engine's app lane is Linux, and
    // flutter_scene lays out its image-based light by platform.
    debugDefaultTargetPlatformOverride = TargetPlatform.linux;
    addTearDown(() => debugDefaultTargetPlatformOverride = null);
    await tester.runAsync(prepare);
    await tester.pumpWidget(Scenes(cells: cells()));
    await expectLater(find.byType(Scenes), matchesGoldenFile('goldens/scenes.png'));
  });
}
