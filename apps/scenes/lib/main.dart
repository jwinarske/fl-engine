// flutter_scene's scenes, drawn once. The scenes are in scenes.dart so
// test/golden_test.dart renders the same tree.
import 'package:flutter/widgets.dart';

import 'scenes.dart';

Future<void> main() async {
  WidgetsFlutterBinding.ensureInitialized();
  await prepare();
  runApp(Scenes(cells: cells()));
}
