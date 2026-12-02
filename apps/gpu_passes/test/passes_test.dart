// The reference: the stock engine's flutter_tester, with Impeller and
// Flutter GPU, asked to do what lib/passes.dart does with the same bundle.
//
//     flutter test --enable-impeller --enable-flutter-gpu --update-goldens
import 'dart:io';
import 'dart:typed_data';

import 'package:flutter_test/flutter_test.dart';
import 'package:gpu_passes/passes.dart';

void main() {
  test('passes', () async {
    final Uint8List bundle = File('assets/fixture.shaderbundle').readAsBytesSync();
    final List<String> lines = await record(ByteData.sublistView(bundle));
    final String out = '${lines.join('\n')}\n';
    final File expected = File('test/passes.txt');
    if (autoUpdateGoldenFiles) {
      expected.writeAsStringSync(out);
    } else {
      expect(out, expected.readAsStringSync());
    }
  });
}
