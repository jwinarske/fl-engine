// The reference: the stock engine's flutter_tester, with Impeller and
// Flutter GPU, asked what lib/reflection.dart asks of the same bundle.
//
//     flutter test --enable-impeller --enable-flutter-gpu --update-goldens
import 'dart:io';
import 'dart:typed_data';

import 'package:flutter_test/flutter_test.dart';
import 'package:gpu_shaders/reflection.dart';

void main() {
  test('reflection', () async {
    final Uint8List bundle = File('assets/fixture.shaderbundle').readAsBytesSync();
    final Uint8List reloaded = File('assets/reloaded.shaderbundle').readAsBytesSync();
    final List<String> lines = await reflect(
      ByteData.sublistView(bundle),
      ByteData.sublistView(reloaded),
    );
    final String out = '${lines.join('\n')}\n';
    final File expected = File('test/reflection.txt');
    if (autoUpdateGoldenFiles) {
      expected.writeAsStringSync(out);
    } else {
      expect(out, expected.readAsStringSync());
    }
  });
}
