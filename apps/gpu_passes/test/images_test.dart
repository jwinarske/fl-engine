// The reference: the stock engine's flutter_tester, with Impeller and
// Flutter GPU, asked to do what lib/images.dart does.
//
//     flutter test --enable-impeller --enable-flutter-gpu --update-goldens
import 'dart:io';

import 'package:flutter_test/flutter_test.dart';
import 'package:gpu_passes/images.dart';

void main() {
  test('images', () async {
    final List<String> lines = await images();
    final String out = '${lines.join('\n')}\n';
    final File expected = File('test/images.txt');
    if (autoUpdateGoldenFiles) {
      expected.writeAsStringSync(out);
    } else {
      expect(out, expected.readAsStringSync());
    }
  });
}
