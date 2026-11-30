// A FragmentShader with more floats than a material block holds. The scene
// is in fragment_wide.dart so test/golden_test.dart renders the same tree.
import 'package:flutter/widgets.dart';

import 'fragment_wide.dart';

Future<void> main() async {
  WidgetsFlutterBinding.ensureInitialized();
  runApp(FragmentWideCells(inputs: await loadInputs()));
}
