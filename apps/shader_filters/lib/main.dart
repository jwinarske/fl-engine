// ImageFilter.shader (the FragmentProgram plan's step 6). The scene is in
// shader_filters.dart so test/golden_test.dart renders the same tree.
import 'package:flutter/widgets.dart';

import 'shader_filters.dart';

Future<void> main() async {
  WidgetsFlutterBinding.ensureInitialized();
  runApp(ShaderFilterCells(program: await loadRipple()));
}
