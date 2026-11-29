// The reference frame: the stock engine's flutter_tester, with Impeller,
// renders the cells at the size and DPR fl-engine's app lane uses.
//
//     flutter test --enable-impeller --update-goldens
import 'package:flutter/widgets.dart';
import 'package:flutter_test/flutter_test.dart';
import 'package:matrix_filters/matrix_filters.dart';

void main() {
  testWidgets('matrix_filters at 800x600, DPR 2', (tester) async {
    tester.view.physicalSize = const Size(1600, 1200);
    tester.view.devicePixelRatio = 2;
    addTearDown(tester.view.reset);
    await tester.pumpWidget(const MatrixFilterCells());
    await expectLater(find.byType(MatrixFilterCells), matchesGoldenFile('goldens/matrix_filters.png'));
  });
}
