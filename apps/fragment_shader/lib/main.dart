// dart:ui's FragmentProgram and FragmentShader (the FragmentProgram plan's
// step 4). The scene is in fragment_shader.dart so test/golden_test.dart
// renders the same tree.
import 'package:flutter/widgets.dart';

import 'fragment_shader.dart';

Future<void> main() async {
  WidgetsFlutterBinding.ensureInitialized();
  final program = await loadCells();
  // One shader made and let go, as an app lets go of one it is done with:
  // the native that frees it is otherwise reached by no app here.
  program.fragmentShader().dispose();
  runApp(FragmentShaderCells(program: program));
}
