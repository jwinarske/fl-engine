// The reference frame: the stock engine's flutter_tester, with Impeller,
// renders the cells at the size and DPR fl-engine's app lane uses.
//
//     flutter test --enable-impeller --update-goldens
import 'package:flutter/widgets.dart';
import 'package:flutter_test/flutter_test.dart';
import 'package:shader_filters/shader_filters.dart';

void main() {
  testWidgets('shader_filters at 800x600, DPR 2', (tester) async {
    tester.view.physicalSize = const Size(1600, 1200);
    tester.view.devicePixelRatio = 2;
    addTearDown(tester.view.reset);
    final program = (await tester.runAsync(loadRipple))!;
    await tester.pumpWidget(ShaderFilterCells(program: program));
    await expectLater(find.byType(ShaderFilterCells), matchesGoldenFile('goldens/shader_filters.png'));
  });
}
