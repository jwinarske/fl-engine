// The app's classic plugins with a Windows library to build, as
// `<name>=<root>` lines, from the .flutter-plugins-dependencies `pub get`
// writes: tools/flutter-app/build.sh builds them with CMakeLists.txt beside
// this. A plugin with no `native_build` (a Dart one, or a library its build
// hook makes) has none.
import 'dart:convert';
import 'dart:io';

void main(List<String> args) {
  final file = File(args.single);
  if (!file.existsSync()) return;
  final deps = jsonDecode(file.readAsStringSync()) as Map<String, dynamic>;
  final plugins = (deps['plugins'] as Map<String, dynamic>?)?['windows'] as List<dynamic>? ?? [];
  for (final plugin in plugins.cast<Map<String, dynamic>>()) {
    if (plugin['native_build'] != true) continue;
    // The tool writes Windows's separators doubled: any run of either is one.
    final root = (plugin['path'] as String).replaceAll(RegExp(r'[\\/]+'), '/');
    final trimmed = root.endsWith('/') ? root.substring(0, root.length - 1) : root;
    if (!File('$trimmed/windows/CMakeLists.txt').existsSync()) continue;
    stdout.writeln('${plugin['name']}=$trimmed');
  }
}
