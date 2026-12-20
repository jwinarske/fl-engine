// The reference frame: the stock engine's flutter_tester, with Impeller,
// renders the rows at the size and DPR fl-engine's app lane uses.
//
//     flutter test --enable-impeller --update-goldens
import 'package:advanced_pieces/advanced_pieces.dart';
import 'package:flutter/widgets.dart';
import 'package:flutter_test/flutter_test.dart';

void main() {
  testWidgets('advanced pieces at 800x400, DPR 2', (tester) async {
    await tester.runAsync(loadFonts);
    tester.view.physicalSize = const Size(1600, 800);
    tester.view.devicePixelRatio = 2;
    addTearDown(tester.view.reset);
    final sprite = (await tester.runAsync(halfSprite))!;
    await tester.pumpWidget(AdvancedPieces(sprite: sprite));
    await expectLater(find.byType(AdvancedPieces), matchesGoldenFile('goldens/advanced_pieces.png'));
  });
}
