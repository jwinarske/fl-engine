// Snapshots drawn as images. The scene is in to_image.dart so
// test/golden_test.dart renders the same tree.
import 'package:flutter/widgets.dart';

import 'to_image.dart';

Future<void> main() async {
  WidgetsFlutterBinding.ensureInitialized();
  runApp(SnapshotCells(inputs: await loadInputs()));
}
