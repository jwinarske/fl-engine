// Each readback printed, then nothing to draw: the lines are the output.
import 'package:flutter/widgets.dart';

import 'to_byte_data.dart';

Future<void> main() async {
  WidgetsFlutterBinding.ensureInitialized();
  for (final line in await readBacks()) {
    // ignore: avoid_print
    print(line);
  }
  runApp(const SizedBox.shrink());
}
