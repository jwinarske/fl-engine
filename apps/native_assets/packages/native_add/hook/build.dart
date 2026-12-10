// Compiles src/native_add.c into libnative_add.so (libnative_add.dylib on
// macOS), the code asset lib/src/native_add.dart's @Native declarations are
// bound to. With the host's `cc`: the test lane builds for the machine it
// runs on, and one file needs no toolchain package.
import 'dart:io';

import 'package:code_assets/code_assets.dart';
import 'package:hooks/hooks.dart';

void main(List<String> args) async {
  await build(args, (input, output) async {
    if (!input.config.buildCodeAssets) return;
    final OS os = input.config.code.targetOS;
    if (os != OS.linux && os != OS.macOS) {
      throw UnsupportedError('native_add builds for Linux and macOS only');
    }
    final Uri source = input.packageRoot.resolve('src/native_add.c');
    final Uri library = input.outputDirectory.resolve(os.dylibFileName('native_add'));
    // A Mac's bundle is built once for each of its architectures (x64 and
    // arm64 by default), and Apple's cc builds for the one it is asked for.
    final List<String> arch = os == OS.macOS
        ? <String>[
            '-arch',
            switch (input.config.code.targetArchitecture) {
              Architecture.arm64 => 'arm64',
              Architecture.x64 => 'x86_64',
              final Architecture a => throw UnsupportedError('native_add has no macOS $a'),
            },
          ]
        : <String>[];
    final ProcessResult r = await Process.run('cc', <String>[
      ...arch,
      '-shared',
      '-fPIC',
      '-O2',
      '-o',
      library.toFilePath(),
      source.toFilePath(),
    ]);
    if (r.exitCode != 0) {
      throw Exception('cc failed: ${r.stderr}');
    }
    output.assets.code.add(
      CodeAsset(
        package: input.packageName,
        name: 'src/native_add.dart',
        linkMode: DynamicLoadingBundled(),
        file: library,
      ),
    );
    output.dependencies.add(source);
  });
}
