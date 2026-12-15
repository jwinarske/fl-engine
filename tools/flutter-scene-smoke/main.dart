// flutter_scene's smoke test as an app: what `flutter drive` runs, with
// nothing driving it. run.sh puts this in place of the example's main.dart.
//
// Writes to the directory SMOKE_OUT names: each scene's frame, which the
// test keeps for the driver to fetch, and `summary`, its first line
// `passed N` or `failed N`, N the tests run, then each failure and why.
import 'dart:async';
import 'dart:convert';
import 'dart:io';

import 'package:flutter/services.dart';
import 'package:flutter_test/flutter_test.dart';
import 'package:integration_test/integration_test.dart';

import 'smoke_test.dart' as smoke;

void main() {
  final out = Directory(Platform.environment['SMOKE_OUT']!);
  final binding =
      IntegrationTestWidgetsFlutterBinding.ensureInitialized()
          as IntegrationTestWidgetsFlutterBinding;
  // The binding keeps each failure as its details' text, which is empty in
  // a release build: kept here as the exception's own.
  final failures = StringBuffer();
  final report = reportTestException;
  reportTestException = (details, test) {
    failures.write('\n$test\n${details.exception}\n${details.stack}\n');
    report(details, test);
  };
  unawaited(
    binding.allTestsPassed.future.then((passed) {
      try {
        binding.reportData?.forEach((name, png) {
          if (png is String && name.endsWith('.png')) {
            File('${out.path}/$name').writeAsBytesSync(base64Decode(png));
          }
        });
        File('${out.path}/summary').writeAsStringSync(
          '${passed ? 'passed' : 'failed'} ${binding.results.length}\n$failures',
        );
      } finally {
        // The test binding asks for frames for as long as it is there.
        SystemNavigator.pop();
      }
    }),
  );
  smoke.main();
}
