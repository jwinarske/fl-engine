// The reference frame: the stock engine's flutter_tester, with Impeller,
// renders the cells at the size and DPR fl-engine's app lane uses.
//
//     flutter test --enable-impeller --update-goldens
import 'package:flutter/widgets.dart';
import 'package:flutter_test/flutter_test.dart';
import 'package:fragment_images/fragment_images.dart';

void main() {
  testWidgets('fragment_images at 800x600, DPR 2', (tester) async {
    tester.view.physicalSize = const Size(1600, 1200);
    tester.view.devicePixelRatio = 2;
    addTearDown(tester.view.reset);
    final inputs = (await tester.runAsync(loadInputs))!;
    await tester.pumpWidget(FragmentImageCells(inputs: inputs));
    await expectLater(find.byType(FragmentImageCells), matchesGoldenFile('goldens/fragment_images.png'));
  });
}
