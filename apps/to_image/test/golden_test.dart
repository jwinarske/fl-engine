// The reference frame: the stock engine's flutter_tester, with Impeller,
// renders the snapshots at the size and DPR fl-engine's app lane uses.
//
//     flutter test --enable-impeller --update-goldens
import 'package:flutter/widgets.dart';
import 'package:flutter_test/flutter_test.dart';
import 'package:to_image/to_image.dart';

void main() {
  testWidgets('to_image at 800x600, DPR 2', (tester) async {
    tester.view.physicalSize = const Size(1600, 1200);
    tester.view.devicePixelRatio = 2;
    addTearDown(tester.view.reset);
    final inputs = (await tester.runAsync(loadInputs))!;
    await tester.pumpWidget(SnapshotCells(inputs: inputs));
    await expectLater(find.byType(SnapshotCells), matchesGoldenFile('goldens/to_image.png'));
  });
}
