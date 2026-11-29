// A FragmentShader sampling images (the FragmentProgram plan's step 6). The
// scene is in fragment_images.dart so test/golden_test.dart renders the
// same tree.
import 'package:flutter/widgets.dart';

import 'fragment_images.dart';

Future<void> main() async {
  WidgetsFlutterBinding.ensureInitialized();
  runApp(FragmentImageCells(inputs: await loadInputs()));
}
