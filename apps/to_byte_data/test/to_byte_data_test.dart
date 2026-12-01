// The reference readbacks: the stock engine's flutter_tester, with Impeller,
// reads the same images.
//
//     flutter test --enable-impeller --update-goldens
import 'dart:io';

import 'package:flutter_test/flutter_test.dart';
import 'package:to_byte_data/to_byte_data.dart';

void main() {
  testWidgets('to_byte_data', (tester) async {
    final lines = (await tester.runAsync(readBacks))!;
    final out = '${lines.join('\n')}\n';
    final expected = File('test/to_byte_data.txt');
    if (autoUpdateGoldenFiles) {
      expected.writeAsStringSync(out);
    } else {
      expect(out, expected.readAsStringSync());
    }
  });
}
