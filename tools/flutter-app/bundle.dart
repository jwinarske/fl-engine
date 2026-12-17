// Derived in part from Flutter's packages/flutter_tools
// (build_system/targets/common.dart, executable.dart), Copyright 2014 The
// Flutter Authors. Used under the BSD-3-Clause license in
// LICENSES/LICENSE-flutter.

/// `flutter build bundle`, with the assets of the platform it is asked for.
///
/// A pubspec may list an asset for some platforms alone (`platforms:
/// [macos]`). The stock command gives its build hooks the target platform,
/// then picks the assets as for Android whatever that is, so an asset for
/// macOS alone is left out of a Mac's bundle, and one for Linux alone out of
/// a Linux one. This is the same tool and the same command, with that step
/// given the platform. Release only, which is what build.sh asks for.
///
/// For a Mac it also makes the code assets for Apple silicon alone, where the
/// stock command makes them for an Intel Mac too.
///
/// Run by build.sh, with the Flutter tool's own package config.
library;

import 'package:flutter_tools/runner.dart' as runner;
import 'package:flutter_tools/src/base/context.dart';
import 'package:flutter_tools/src/base/platform.dart';
import 'package:flutter_tools/src/base/template.dart';
import 'package:flutter_tools/src/base/user_messages.dart';
import 'package:flutter_tools/src/build_info.dart';
import 'package:flutter_tools/src/build_system/build_system.dart';
import 'package:flutter_tools/src/build_system/build_targets.dart';
import 'package:flutter_tools/src/build_system/depfile.dart';
import 'package:flutter_tools/src/build_system/exceptions.dart';
import 'package:flutter_tools/src/build_system/targets/assets.dart';
import 'package:flutter_tools/src/build_system/targets/common.dart';
import 'package:flutter_tools/src/build_system/targets/hook_runner_native.dart';
import 'package:flutter_tools/src/build_system/targets/native_assets.dart';
import 'package:flutter_tools/src/cache.dart';
import 'package:flutter_tools/src/commands/build.dart';
import 'package:flutter_tools/src/devfs.dart';
import 'package:flutter_tools/src/globals.dart' as globals;
import 'package:flutter_tools/src/hook_runner.dart';
import 'package:flutter_tools/src/isolated/build_targets.dart';
import 'package:flutter_tools/src/isolated/mustache_template.dart';
import 'package:flutter_tools/src/runner/flutter_command.dart';

Future<void> main(List<String> args) async {
  // As the tool's own main does, ahead of all else: FLUTTER_ROOT.
  Cache.flutterRoot = Cache.defaultFlutterRoot(
    platform: const LocalPlatform(),
    fileSystem: globals.localFileSystem,
    userMessages: UserMessages(),
  );
  await runner.run(
    args,
    (tool) => <FlutterCommand>[
      BuildCommand(
        androidContext: tool.androidContext,
        appleContext: tool.appleContext,
        buildSystem: _AppleSilicon(tool.buildSystem),
        featureFlags: tool.featureFlags,
        templateRenderer: const MustacheTemplateRenderer(),
        toolContext: tool.toolContext,
      ),
    ],
    overrides: <Type, Generator>{
      BuildTargets: () => const _Targets(),
      FlutterHookRunner: () => FlutterHookRunnerNative(),
      TemplateRenderer: () => const MustacheTemplateRenderer(),
    },
    // A failure is build.sh's to show, not Flutter's to be told of.
    reportCrashes: false,
    shutdownHooks: globals.shutdownHooks,
  );
}

class _Targets extends BuildTargetsImpl {
  const _Targets();

  @override
  Target get releaseCopyFlutterBundle => const _PlatformBundle();
}

/// [ReleaseCopyFlutterBundle], its assets those of the target platform.
class _PlatformBundle extends ReleaseCopyFlutterBundle {
  const _PlatformBundle();

  @override
  String get name => 'release_flutter_bundle_of_platform';

  @override
  Future<void> build(Environment environment) async {
    final String? mode = environment.defines[kBuildMode];
    final String? platform = environment.defines[kTargetPlatform];
    if (mode == null || platform == null) {
      throw MissingDefineException(mode == null ? kBuildMode : kTargetPlatform, name);
    }
    environment.outputDir.createSync(recursive: true);
    final Depfile assets = await copyAssets(
      environment,
      environment.outputDir,
      dartHookResult: await LinkHooks.loadHookResult(environment),
      targetPlatform: TargetPlatform.fromName(platform),
      buildMode: BuildMode.fromCliName(mode),
      flavor: environment.defines[kFlavor],
      additionalContent: <String, DevFSContent>{
        'NativeAssetsManifest.json': DevFSFileContent(
          environment.buildDir.childFile('native_assets.json'),
        ),
      },
    );
    environment.depFileService.writeToFile(
      assets,
      environment.buildDir.childFile('flutter_assets.d'),
    );
  }
}

/// The tool's build system, a Mac's code assets made for Apple silicon alone.
///
/// fl-dart runs on no Intel Mac, and the stock command, which takes no
/// architecture for this, runs each package's build hook for one as well: a
/// package with no Intel binary to fetch then compiles one, which needs a
/// toolchain for that target, or fails.
class _AppleSilicon extends BuildSystem {
  const _AppleSilicon(this._inner);

  final BuildSystem _inner;

  @override
  Future<BuildResult> build(
    Target target,
    Environment environment, {
    BuildSystemConfig buildSystemConfig = const BuildSystemConfig(),
  }) => _inner.build(target, _forArm64(environment), buildSystemConfig: buildSystemConfig);

  @override
  Future<BuildResult> buildIncremental(
    Target target,
    Environment environment,
    BuildResult? previousBuild,
  ) => _inner.buildIncremental(target, _forArm64(environment), previousBuild);

  /// [environment] with the architecture set, made anew rather than changed:
  /// its build directory is named by a hash of its defines, and one shared
  /// with a build for both architectures would hand on that build's results.
  static Environment _forArm64(Environment environment) {
    if (environment.defines[kTargetPlatform] != TargetPlatform.darwin.getName()) {
      return environment;
    }
    return Environment(
      projectDir: environment.projectDir,
      packageConfigPath: environment.packageConfigPath,
      outputDir: environment.outputDir,
      buildDir: environment.rootBuildDir,
      cacheDir: environment.cacheDir,
      flutterRootDir: environment.flutterRootDir,
      engineVersion: environment.engineVersion,
      defines: <String, String>{...environment.defines, kDarwinArchs: 'arm64'},
      inputs: environment.inputs,
      artifacts: environment.artifacts,
      fileSystem: environment.fileSystem,
      logger: environment.logger,
      processManager: environment.processManager,
      analytics: environment.analytics,
      platform: environment.platform,
      generateDartPluginRegistry: environment.generateDartPluginRegistry,
    );
  }
}
