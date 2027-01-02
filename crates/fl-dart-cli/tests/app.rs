//! Flutter framework apps through dart:ui (brief M2 §8), via the real binary.
//!
//! Each app under `apps/` is built with the pinned Flutter release's own
//! compilers (`tools/flutter-app/build.sh`): AOT as `libapp.so`, JIT as
//! kernel. So these need `FLUTTER_ROOT` and are `#[ignore]`d; the app lane
//! in ci.yml runs them in both modes:
//!
//!     FLUTTER_ROOT=/path/to/flutter cargo test -p fl-dart-cli --test app -- --ignored

#![allow(clippy::unwrap_used, clippy::panic)]

mod common;

use std::path::{Path, PathBuf};

use common::{build_app, repo};

#[test]
#[ignore = "app lane: needs FLUTTER_ROOT"]
fn colored_box_renders_its_first_frame() {
    let app = build_app("colored_box");
    let o = common::fl_dart(&["run-app".as_ref(), app.as_os_str(), "800x600@2".as_ref()]);
    assert!(o.status.success(), "{o:?}");
    // The warm-up frame: the root transform layer (the DPR scale), one
    // picture, one drawRect (docs/m2-dart-ui.md §3). Then the one frame the
    // framework schedules while attaching the root widget, at the first
    // vsync, the same; then nothing is asked for and the run ends. One
    // vsync frame, so no `vsync:` line.
    assert_eq!(
        String::from_utf8_lossy(&o.stdout),
        "frame 1: view 0 800x600 layers=1 pictures=1 draws=1\n\
         frame 2: view 0 800x600 layers=1 pictures=1 draws=1\n"
    );
}

/// The same frame drawn by emblema offscreen (Vulkan; lavapipe in CI). A
/// flat fill has no edge to anti-alias, so every pixel is exactly the color.
#[test]
#[ignore = "app lane: needs FLUTTER_ROOT and a Vulkan driver"]
fn colored_box_draws_its_color_in_every_pixel() {
    let app = build_app("colored_box");
    let png = common::out_dir().join("apps/colored_box.png");
    let _ = std::fs::remove_file(&png);
    let o = common::fl_dart(&[
        "run-app".as_ref(),
        app.as_os_str(),
        "800x600@2".as_ref(),
        "--png".as_ref(),
        png.as_os_str(),
    ]);
    assert!(o.status.success(), "{o:?}");
    let pixels = read_png(&png, (800, 600));
    let wrong = pixels
        .chunks_exact(4)
        .filter(|p| *p != [0x21, 0x96, 0xF3, 0xFF])
        .count();
    assert_eq!(wrong, 0, "pixels other than Color(0xFF2196F3)");
}

/// A build that fails says what it was at, its exit code and what the tool
/// said, whichever stream that went to.
#[test]
#[ignore = "app lane: needs FLUTTER_ROOT"]
fn an_app_that_does_not_compile_says_why_its_build_stopped() {
    let from = repo().join("apps/colored_box");
    let app = common::out_dir().join("does_not_compile");
    std::fs::create_dir_all(app.join("lib")).unwrap();
    for file in ["pubspec.yaml", "pubspec.lock"] {
        std::fs::copy(from.join(file), app.join(file)).unwrap();
    }
    std::fs::write(app.join("lib/main.dart"), "void main() => notThere();\n").unwrap();
    let o = common::build_sh(&app, &common::out_dir().join("does_not_compile.out"));
    assert!(!o.status.success(), "{o:?}");
    let said = String::from_utf8_lossy(&o.stderr) + String::from_utf8_lossy(&o.stdout);
    assert!(said.contains("notThere"), "{said}");
    // The bundle build compiles the app first, for its build hooks.
    assert!(
        said.contains("build.sh: stopped with exit code ")
            && said.contains(" while building the app's assets"),
        "{said}"
    );
}

/// A Dart-only plugin is bound before `main` by the registrant build.sh
/// compiles in, as `flutter build` does, and `compute` runs its callback in
/// a spawned isolate. dart:ui there is refused by name, as the engine
/// refuses UI calls off the root isolate.
#[test]
#[ignore = "app lane: needs FLUTTER_ROOT"]
fn a_dart_plugin_is_registered_before_main_and_compute_runs() {
    let app = build_app("plugins");
    let o = common::fl_dart(&["run-app".as_ref(), app.as_os_str(), "800x600@2".as_ref()]);
    assert!(o.status.success(), "{o:?}");
    let out = String::from_utf8_lossy(&o.stdout);
    assert!(
        out.starts_with(
            "registered=true\n\
             compute=144\n\
             dart:ui in compute: Couldn't resolve native function 'PictureRecorder::Create'"
        ),
        "{out}"
    );
    assert!(out.contains("\nframe 1: "), "{out}");
}

/// A package's code asset, built by its hook and staged by the bundle
/// build, is bound by `@Native` through the bundle's
/// `NativeAssetsManifest.json`, as the engine binds it: from the root
/// isolate and from one `compute` spawns in its group. A symbol the library
/// lacks is an error that says so, and an asset id the manifest does not map
/// still resolves in the process. From the program with its assets beside
/// it, from the bundle, and with fl-dart copied into the bundle, where its
/// RUNPATH, `$ORIGIN/lib`, finds the library by a bare name as a stock
/// bundle's engine does; run from elsewhere, nothing does.
#[test]
#[ignore = "app lane: needs FLUTTER_ROOT and a C compiler"]
fn a_code_asset_is_bound_through_the_bundles_manifest() {
    let app = build_app("native_assets");
    let bundle = app.with_extension("");
    // On macOS the flutter tool wraps it in a framework.
    let library = if cfg!(target_os = "macos") {
        "lib/native_add.framework/native_add"
    } else {
        "lib/libnative_add.so"
    };
    assert!(bundle.join(library).is_file(), "{library}");
    // For Apple silicon alone. The flutter tool writes a universal file
    // whatever is in it, whose header is big-endian: the magic, how many
    // architectures it holds, and the first one's CPU type.
    if cfg!(target_os = "macos") {
        let bytes = std::fs::read(bundle.join(library)).unwrap();
        assert_eq!(
            bytes.get(..12),
            Some(&[0xca, 0xfe, 0xba, 0xbe, 0, 0, 0, 1, 1, 0, 0, 0x0c][..]),
            "{library} is not for arm64 alone"
        );
    }
    // A copy, not a symlink: $ORIGIN is the directory of the file run.
    // On macOS not a hard link either: the kernel gives dyld one of a hard
    // linked file's names as the executable's path, either one, so the
    // build's fl-dart could take the bundle's @executable_path.
    let runner = bundle.join("fl-dart");
    let _ = std::fs::remove_file(&runner);
    if cfg!(target_os = "macos")
        || std::fs::hard_link(env!("CARGO_BIN_EXE_fl-dart"), &runner).is_err()
    {
        std::fs::copy(env!("CARGO_BIN_EXE_fl-dart"), &runner).unwrap();
    }
    let fl_dart = std::path::PathBuf::from(env!("CARGO_BIN_EXE_fl-dart"));
    for (exe, path, bare) in [
        (&fl_dart, &app, "not found"),
        (&fl_dart, &bundle, "not found"),
        (&runner, &bundle, "found"),
    ] {
        let o = std::process::Command::new(exe)
            .env("FL_MEMORY_PRESSURE", "off")
            .arg("run-app")
            .arg(path)
            .arg("800x600@2")
            .env_remove("LD_LIBRARY_PATH")
            .output()
            .unwrap();
        common::assert_natives_resolved(&o);
        assert!(o.status.success(), "{o:?}");
        let out = String::from_utf8_lossy(&o.stdout);
        let want = format!(
            "bare name: {bare}\n\
             native_add: 42\n\
             native_add in compute: 7\n\
             missing symbol: true\n\
             unmapped id from the process: true\n"
        );
        assert!(
            out.starts_with(&want),
            "{} {}: {out}",
            exe.display(),
            path.display()
        );
        assert!(out.contains("\nframe 1: "), "{out}");
    }
}

/// An app bundle `cargo xtask bundle-macos` makes runs with nothing in the
/// environment naming a Vulkan SDK: the app, its code asset, the loader and
/// the driver are the bundle's, and the picture is the one drawn outside it.
#[cfg(all(target_os = "macos", feature = "aot", feature = "window"))]
#[test]
#[ignore = "app lane: needs FLUTTER_ROOT, VULKAN_SDK and a Vulkan driver"]
fn a_macos_app_bundle_runs_without_the_sdk() {
    let Some(sdk) = std::env::var_os("VULKAN_SDK") else {
        eprintln!("skipping: VULKAN_SDK does not name an SDK to bundle from");
        return;
    };
    let app = build_app("native_assets").with_extension("");
    let dir = common::out_dir().join("bundles");
    let out = dir.join("Native Assets.app");
    let made = std::process::Command::new(env!("CARGO"))
        .args(["xtask", "bundle-macos"])
        .args([app.as_os_str(), out.as_os_str()])
        .args(["--program", env!("CARGO_BIN_EXE_fl-dart")])
        .arg("--sdk")
        .arg(sdk)
        .current_dir(repo())
        .output()
        .unwrap();
    assert!(made.status.success(), "{made:?}");
    let runner = out.join("Contents/MacOS/Native Assets");
    let draw = |exe: &Path, app: &Path, png: &Path, bare: bool| {
        common::remove_stale(png);
        let mut run = std::process::Command::new(exe);
        run.env("FL_MEMORY_PRESSURE", "off");
        run.arg("run-app").arg(app).args(["800x600@2", "--png"]);
        run.arg(png);
        if bare {
            for name in ["DYLD_LIBRARY_PATH", "DYLD_FALLBACK_LIBRARY_PATH"] {
                run.env_remove(name);
            }
            for name in ["VK_DRIVER_FILES", "VK_ICD_FILENAMES", "VULKAN_SDK"] {
                run.env_remove(name);
            }
            run.env("DYLD_PRINT_LIBRARIES", "1");
        }
        let o = run.output().unwrap();
        assert!(o.status.success(), "{o:?}");
        o
    };
    let (inside, outside) = (dir.join("inside.png"), dir.join("outside.png"));
    let o = draw(&runner, &out, &inside, true);
    let said = String::from_utf8_lossy(&o.stdout);
    assert!(
        said.starts_with("bare name: found\nnative_add: 42\n"),
        "{said}"
    );
    // What dyld loaded, by path, each from the bundle.
    let loaded = String::from_utf8_lossy(&o.stderr);
    for library in [
        "App.framework/Versions/A/App",
        "native_add.framework/Versions/A/native_add",
        "libvulkan.1.dylib",
        "libvulkan_kosmickrisp.dylib",
    ] {
        let path = format!("Native Assets.app/Contents/Frameworks/{library}");
        assert!(
            loaded.contains(&path),
            "{library} was not the bundle's: {loaded}"
        );
    }
    draw(
        Path::new(env!("CARGO_BIN_EXE_fl-dart")),
        &app,
        &outside,
        false,
    );
    assert!(
        std::fs::read(&inside).unwrap() == std::fs::read(&outside).unwrap(),
        "the bundle drew another picture"
    );
}

/// The framework's calls on `flutter/platform` and `flutter/navigation`
/// are answered as the Linux embedder answers them: those it has no
/// method or handler for with an empty reply, which an optional channel
/// reads as null and a plugin's as no handler, not left to wait forever.
/// A cancelable exit is put to the app, which refuses the first and lets
/// the second through; the loop then returns.
#[test]
#[ignore = "app lane: needs FLUTTER_ROOT"]
fn platform_calls_are_answered_and_the_app_can_leave() {
    let app = build_app("platform_calls");
    let o = common::fl_dart(&["run-app".as_ref(), app.as_os_str(), "800x600@2".as_ref()]);
    assert!(o.status.success(), "{o:?}");
    let out = String::from_utf8_lossy(&o.stdout);
    assert!(
        out.starts_with(
            "haptic: answered\n\
             orientations: answered\n\
             overlay: answered\n\
             sound: answered\n\
             single entry: answered\n\
             route: answered\n\
             plugin: no handler\n\
             url can launch: [false]\n\
             url can launch a custom scheme: [false]\n\
             url launch: [no application here opens URLs]\n\
             url launch that fails: [no application here opens URLs]\n\
             channel can launch: false\n\
             channel can launch a custom scheme: false\n\
             channel launch: Launch Error: Failed to launch URL: no application here opens URLs\n\
             channel launch that fails: Launch Error: Failed to launch URL: no application here opens URLs\n\
             frame 1: "
        ),
        "{out}"
    );
    let mut at = 0;
    for line in [
        "asked to exit: 1\n",
        "exit 1: cancel\n",
        "asked to exit: 2\n",
        "exited: the app asked to leave\n",
    ] {
        at += out[at..]
            .find(line)
            .unwrap_or_else(|| panic!("{line:?} in order: {out}"));
    }
    assert!(!out.contains("still here"), "{out}");
}

/// `NetworkImage` over HTTPS, as Wonderous loads its photos: dart:io's
/// client and TLS, the bytes decoded and drawn. The app serves a JPEG from
/// loopback with a certificate made here for localhost: a client trusting
/// the system's roots refuses it, one trusting it alone loads the photo,
/// and a missing file is a 404. The frame shows the photo filling its box.
#[test]
#[ignore = "app lane: needs FLUTTER_ROOT"]
fn network_images_load_over_https() {
    let app = build_app("network_images");
    let dir = common::out_dir().join("network_images_tls");
    std::fs::create_dir_all(&dir).unwrap();
    let made = std::process::Command::new("openssl")
        .args([
            "req",
            "-x509",
            "-newkey",
            "rsa:2048",
            "-nodes",
            "-days",
            "1",
            "-subj",
            "/CN=localhost",
            "-addext",
            "subjectAltName=DNS:localhost",
            // What Apple's trust evaluation, which dart:io uses on macOS,
            // requires of a TLS server's certificate beside its name.
            "-addext",
            "extendedKeyUsage=serverAuth",
            "-keyout",
        ])
        .arg(dir.join("key.pem"))
        .arg("-out")
        .arg(dir.join("cert.pem"))
        .output()
        .expect("openssl makes the test's certificate");
    assert!(made.status.success(), "{made:?}");
    let png = common::out_dir().join("network_images.png");
    let o = common::fl_dart_cmd()
        .env("FL_TLS_DIR", &dir)
        .args(["run-app".as_ref(), app.as_os_str(), "400x400@1".as_ref()])
        .args(["--frames", "1", "--png"])
        .arg(&png)
        .output()
        .unwrap();
    common::assert_natives_resolved(&o);
    assert!(o.status.success(), "{o:?}");
    let out = String::from_utf8_lossy(&o.stdout);
    assert!(
        out.starts_with(
            "system roots: refused, CERTIFICATE_VERIFY_FAILED\n\
             photo: 64x64\n\
             missing: status 404\n\
             frame 1: view 0 400x400 layers=1 pictures=1 draws=1\n"
        ),
        "{out}"
    );
    // The photo, 200 square in the middle: its top left corner deep blue,
    // its middle the cream disc; outside it, nothing drawn.
    let pixels = read_png(&png, (400, 400));
    let at = |x: usize, y: usize| &pixels[(y * 400 + x) * 4..][..4];
    let corner = at(106, 106);
    assert!(
        corner[2] > 100 && corner[0] < 60 && corner[1] < 60,
        "{corner:?}"
    );
    let middle = at(200, 200);
    assert!(
        middle[0] > 200 && middle[1] > 200 && middle[2] > 160,
        "{middle:?}"
    );
    assert_eq!(at(50, 50)[3], 0, "outside the photo");
}

/// `run-app --open-urls`: `url_launcher_linux`'s calls, pigeon's and the
/// method channel's before 3.2.0, answered through `xdg-open`, here a
/// stand-in on the `PATH` that records what it is asked to open and fails a
/// URL naming `fail` with status 3. `canLaunchUrl` says
/// yes to the six schemes and no to a custom one; `launchUrl` answers when
/// the opener has exited, with its status where it failed.
#[test]
#[cfg(unix)]
#[ignore = "app lane: needs FLUTTER_ROOT"]
fn urls_are_opened_by_xdg_open_when_asked() {
    use std::os::unix::fs::PermissionsExt;
    let app = build_app("platform_calls");
    let bin = common::out_dir().join("fake_xdg_open");
    std::fs::create_dir_all(&bin).unwrap();
    let log = bin.join("opened.log");
    let _ = std::fs::remove_file(&log);
    let script = bin.join("xdg-open");
    std::fs::write(
        &script,
        "#!/bin/sh\nprintf '%s\\n' \"$1\" >> \"$FL_XDG_LOG\"\ncase \"$1\" in *fail*) exit 3 ;; esac\n",
    )
    .unwrap();
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
    let path = std::env::join_paths(
        std::iter::once(bin.clone())
            .chain(std::env::split_paths(&std::env::var_os("PATH").unwrap())),
    )
    .unwrap();
    let o = common::fl_dart_cmd()
        .env("PATH", path)
        .env("FL_XDG_LOG", &log)
        .args(["run-app".as_ref(), app.as_os_str(), "800x600@2".as_ref()])
        .arg("--open-urls")
        .output()
        .unwrap();
    common::assert_natives_resolved(&o);
    assert!(o.status.success(), "{o:?}");
    let out = String::from_utf8_lossy(&o.stdout);
    assert!(
        out.contains(
            "url can launch: [true]\n\
             url can launch a custom scheme: [false]\n\
             url launch: [null]\n\
             url launch that fails: [xdg-open exited with status 3]\n\
             channel can launch: true\n\
             channel can launch a custom scheme: false\n\
             channel launch: true\n\
             channel launch that fails: Launch Error: Failed to launch URL: xdg-open exited with status 3\n"
        ),
        "{out}"
    );
    assert_eq!(
        std::fs::read_to_string(&log).unwrap(),
        "https://www.wonderous.info/\nhttps://fail.example/\n\
         https://www.wonderous.info/\nhttps://fail.example/\n"
    );
}

/// An app run from its bundle, as `flutter build linux` lays one out and
/// build.sh makes it, with fl-dart copied into the bundle: the app reads the
/// `version.json` beside its runner, where `package_info_plus` looks on
/// Linux, and it is the app's own, from its pubspec's `version: 1.2.3+4`.
/// The same app run from its `.so` finds none, fl-dart's directory having
/// no app's files.
#[test]
#[ignore = "app lane: needs FLUTTER_ROOT"]
fn an_app_run_from_its_bundle_finds_its_own_version_beside_the_runner() {
    let so = build_app("plugins");
    let bundle = so.with_extension("");
    assert!(bundle.join("data/flutter_assets/version.json").is_file());
    // A copy, not a symlink: Dart resolves the running executable through
    // /proc/self/exe, which names the link's target. On macOS not a hard
    // link either, whose names the kernel gives the executable either of.
    let runner = bundle.join("fl-dart");
    let _ = std::fs::remove_file(&runner);
    if cfg!(target_os = "macos")
        || std::fs::hard_link(env!("CARGO_BIN_EXE_fl-dart"), &runner).is_err()
    {
        std::fs::copy(env!("CARGO_BIN_EXE_fl-dart"), &runner).unwrap();
    }
    let o = std::process::Command::new(&runner)
        .env("FL_MEMORY_PRESSURE", "off")
        .arg("run-app")
        .arg(&bundle)
        .arg("800x600@2")
        .output()
        .unwrap();
    common::assert_natives_resolved(&o);
    assert!(o.status.success(), "{o:?}");
    let out = String::from_utf8_lossy(&o.stdout);
    assert!(
        out.contains(
            "\nversion.json beside the runner: \
             {\"app_name\":\"plugins\",\"version\":\"1.2.3\",\
             \"build_number\":\"4\",\"package_name\":\"plugins\"}\n"
        ),
        "{out}"
    );
    assert!(out.contains("\nframe 1: "), "{out}");

    let o = common::fl_dart(&["run-app".as_ref(), so.as_os_str(), "800x600@2".as_ref()]);
    assert!(o.status.success(), "{o:?}");
    let out = String::from_utf8_lossy(&o.stdout);
    assert!(
        out.contains("\nversion.json beside the runner: none\n"),
        "{out}"
    );
}

/// Writes RGBA8 `pixels` of `size` as a PNG.
fn write_png(path: &Path, size: (u32, u32), pixels: &[u8]) {
    let file = std::fs::File::create(path).unwrap_or_else(|e| panic!("{}: {e}", path.display()));
    let mut enc = png::Encoder::new(std::io::BufWriter::new(file), size.0, size.1);
    enc.set_color(png::ColorType::Rgba);
    enc.set_depth(png::BitDepth::Eight);
    let mut w = enc.write_header().unwrap();
    w.write_image_data(pixels).unwrap();
}

/// The RGBA8 pixels of a PNG of `size`.
fn read_png(path: &Path, size: (u32, u32)) -> Vec<u8> {
    let file = std::fs::File::open(path).unwrap_or_else(|e| panic!("{}: {e}", path.display()));
    let mut reader = png::Decoder::new(std::io::BufReader::new(file))
        .read_info()
        .unwrap();
    let mut buf = vec![0; reader.output_buffer_size().unwrap()];
    let info = reader.next_frame(&mut buf).unwrap();
    assert_eq!((info.width, info.height), size, "{}", path.display());
    assert_eq!(info.color_type, png::ColorType::Rgba, "{}", path.display());
    assert_eq!(info.bit_depth, png::BitDepth::Eight, "{}", path.display());
    buf.truncate(info.buffer_size());
    buf
}

/// The structure of shapes' first frame, as `run-app --ops` prints it: one
/// cell per drawing path (apps/shapes/lib/shapes.dart). Canvas transforms
/// and clips are in the picture; the clip over an opacity is two layers,
/// because an opacity layer composites, and the line's cell its own picture
/// after them.
const SHAPES_OPS: &str = "\
frame 1: view 0 800x600 layers=3 pictures=3 draws=22
  PushTransform
    AddPicture
      Rect
      Rect
      RRect
      Save
      Translate
      Path
      Restore
      Circle
      Save
      ClipRRect
      Rect
      Restore
      Rect
      Save
      Transform
      Rect
      Restore
    PushClipRect
      PushOpacity
        AddPicture
          Rect
      Pop
    Pop
    AddPicture
      Save
      Translate
      Line
      Restore
  Pop
";

#[test]
#[ignore = "app lane: needs FLUTTER_ROOT"]
fn shapes_records_the_expected_scene() {
    let app = build_app("shapes");
    let o = common::fl_dart(&[
        "run-app".as_ref(),
        app.as_os_str(),
        "800x600@2".as_ref(),
        "--ops".as_ref(),
        "--frames".as_ref(),
        "1".as_ref(),
    ]);
    assert!(o.status.success(), "{o:?}");
    assert_eq!(String::from_utf8_lossy(&o.stdout), SHAPES_OPS);
}

/// Against the stock engine's frame, within the tolerance recorded beside
/// the golden (docs/m2-dart-ui.md §9). A frame that needs more fails.
#[test]
#[ignore = "app lane: needs FLUTTER_ROOT and a Vulkan driver"]
fn shapes_matches_its_golden() {
    matches_golden("shapes");
}

/// MaterialApp's first frame, after flutter/restoration is answered: the
/// app has a restoration scope, so without the answer it renders nothing.
#[test]
#[ignore = "app lane: needs FLUTTER_ROOT and a Vulkan driver"]
fn material_matches_its_golden() {
    matches_golden("material");
}

/// The asset bundle (M3 stage 1): `flutter/assets` and each
/// `ImmutableBuffer` source reach it, and nothing outside it: a key with
/// `..` is a miss, a missing file and a device are refused. `FontLoader`
/// completes.
#[test]
#[ignore = "app lane: needs FLUTTER_ROOT"]
fn assets_reach_the_bundle_and_nothing_else() {
    let app = build_app("assets");
    let o = common::fl_dart(&["run-app".as_ref(), app.as_os_str(), "200x100".as_ref()]);
    assert!(o.status.success(), "{o:?}");
    assert_eq!(
        String::from_utf8_lossy(&o.stdout),
        "\
load: hello from the bundle
fromAsset: 22 bytes
fromUint8List: 3 bytes
load assets/none.txt: not found
fromAsset assets/none.txt: not found
load ../escape.txt: not found
fromAsset ../escape.txt: not found
fromFilePath /nonexistent/file: refused
fromFilePath /dev/zero: refused
FontLoader: done
frame 1: view 0 200x100 layers=1 pictures=1 draws=1
frame 2: view 0 200x100 layers=1 pictures=1 draws=1
"
    );
}

/// M3 stage 4's bar: every paragraph's measures and query answers match
/// the stock engine's (test/metrics.txt, from flutter_tester with
/// Impeller), numbers within half a pixel, everything else exactly. The
/// layout time line is the run's own and left out.
#[test]
#[ignore = "app lane: needs FLUTTER_ROOT"]
fn metrics_match_the_stock_engine() {
    let app = build_app("metrics");
    let o = common::fl_dart(&[
        "run-app".as_ref(),
        app.as_os_str(),
        "200x100".as_ref(),
        "--frames".as_ref(),
        "1".as_ref(),
    ]);
    assert!(o.status.success(), "{o:?}");
    let out = String::from_utf8_lossy(&o.stdout);
    let ours: Vec<&str> = out
        .lines()
        .filter(|l| !l.starts_with("time: ") && !l.starts_with("frame "))
        .collect();
    let expected = std::fs::read_to_string(repo().join("apps/metrics/test/metrics.txt")).unwrap();
    let theirs: Vec<&str> = expected.lines().collect();
    let mut bad = Vec::new();
    for (i, (a, b)) in ours.iter().zip(&theirs).enumerate() {
        if !metrics_line_matches(a, b) {
            bad.push(format!("line {}:\n  ours:   {a}\n  theirs: {b}", i + 1));
        }
    }
    assert!(
        bad.is_empty() && ours.len() == theirs.len(),
        "{} of {} lines differ ({} ours, {} theirs):\n{}",
        bad.len(),
        theirs.len(),
        ours.len(),
        theirs.len(),
        bad.join("\n")
    );
    assert!(
        out.lines().any(|l| l.starts_with("time: ")),
        "no layout time reported"
    );
}

/// The cases whose dictionary words fl-text's dictionaries (icu_segmenter)
/// find otherwise than Flutter's ICU: Khmer, one boundary of four, where
/// ICU's Khmer engine is Chromium-patched and each release's dictionary
/// differs. Their lines are allowed to differ, and must, so that closing
/// the gap updates this list.
const BREAKS_BY_DICTIONARY: &[&str] = &["khmer"];

/// Word boundaries and line breaks as the stock engine's ICU gives them,
/// with Chromium's tailorings (test/breaks.txt, from flutter_tester with
/// Impeller): every line equal, but for the Khmer case.
#[test]
#[ignore = "app lane: needs FLUTTER_ROOT"]
fn breaks_match_the_stock_engine() {
    let app = build_app("breaks");
    let o = common::fl_dart(&[
        "run-app".as_ref(),
        app.as_os_str(),
        "200x100".as_ref(),
        "--frames".as_ref(),
        "1".as_ref(),
    ]);
    assert!(o.status.success(), "{o:?}");
    let out = String::from_utf8_lossy(&o.stdout);
    let ours: Vec<&str> = out.lines().filter(|l| !l.starts_with("frame ")).collect();
    let expected = std::fs::read_to_string(repo().join("apps/breaks/test/breaks.txt")).unwrap();
    let theirs: Vec<&str> = expected.lines().collect();
    assert_eq!(ours.len(), theirs.len(), "{out}");
    let mut bad = Vec::new();
    let mut dictionary_same = Vec::new();
    for (a, b) in ours.iter().zip(&theirs) {
        let case = b.split(' ').next().unwrap_or("");
        if BREAKS_BY_DICTIONARY.contains(&case) {
            if a == b && b.contains(" words: ") {
                dictionary_same.push(case);
            }
        } else if a != b {
            bad.push(format!("  ours:   {a}\n  theirs: {b}"));
        }
    }
    assert!(
        bad.is_empty(),
        "{} lines differ:\n{}",
        bad.len(),
        bad.join("\n")
    );
    assert!(
        dictionary_same.is_empty(),
        "now matching, take out of BREAKS_BY_DICTIONARY: {dictionary_same:?}"
    );
}

/// Format drift (brief M3 §15): a paragraph style and text styles with
/// every field set, as fl-text decoded them (`--styles`), against
/// test/styles.txt. A Flutter release that moves a field of
/// `_encodeTextStyle` or `_encodeParagraphStyle` fails here.
#[test]
#[ignore = "app lane: needs FLUTTER_ROOT"]
fn metrics_decodes_every_style_field() {
    let app = build_app("metrics");
    let o = common::fl_dart(&[
        "run-app".as_ref(),
        app.as_os_str(),
        "200x100".as_ref(),
        "--frames".as_ref(),
        "1".as_ref(),
        "--styles".as_ref(),
    ]);
    assert!(o.status.success(), "{o:?}");
    let out = String::from_utf8_lossy(&o.stdout);
    let styles: Vec<&str> = out
        .lines()
        .filter(|l| l.starts_with("paragraph style: ") || l.starts_with("text style"))
        .collect();
    // The last paragraph's: the every-field one.
    let last = styles
        .iter()
        .rposition(|l| l.starts_with("paragraph style: "))
        .expect("no paragraph style reported");
    let expected = std::fs::read_to_string(repo().join("apps/metrics/test/styles.txt")).unwrap();
    assert_eq!(styles[last..].join("\n") + "\n", expected);
}

/// Whether two `metrics` lines agree: the same text around the numbers,
/// and each number within half a pixel.
fn metrics_line_matches(a: &str, b: &str) -> bool {
    fn split(s: &str) -> Vec<(bool, String)> {
        let mut out: Vec<(bool, String)> = Vec::new();
        let mut cur = String::new();
        let mut num = false;
        let chars: Vec<char> = s.chars().collect();
        for (i, &c) in chars.iter().enumerate() {
            let starts_number = c.is_ascii_digit()
                || (c == '-' && chars.get(i + 1).is_some_and(|d| d.is_ascii_digit()) && !num);
            let is_num = if num {
                c.is_ascii_digit() || c == '.'
            } else {
                starts_number
            };
            if is_num != num && !cur.is_empty() {
                out.push((num, std::mem::take(&mut cur)));
            }
            num = is_num;
            cur.push(c);
        }
        if !cur.is_empty() {
            out.push((num, cur));
        }
        out
    }
    let (x, y) = (split(a), split(b));
    x.len() == y.len()
        && x.iter().zip(&y).all(|((n1, s1), (n2, s2))| match (n1, n2) {
            (true, true) => match (s1.parse::<f64>(), s2.parse::<f64>()) {
                (Ok(p), Ok(q)) => (p - q).abs() <= 0.5,
                _ => s1 == s2,
            },
            _ => s1 == s2,
        })
}

/// M3 stage 1's bar: `flutter create`'s counter app, unmodified, renders
/// with no Dart error. The scene: the background and the app bar with its
/// title, the body's clip with the label and the count, and the button's
/// shadow (stage 3), shape and icon (a MaterialIcons glyph, stage 5).
#[test]
#[ignore = "app lane: needs FLUTTER_ROOT"]
fn counter_renders_without_a_dart_error() {
    let app = build_app("counter");
    let o = common::fl_dart(&[
        "run-app".as_ref(),
        app.as_os_str(),
        "800x600@2".as_ref(),
        "--ops".as_ref(),
        "--frames".as_ref(),
        "1".as_ref(),
    ]);
    assert!(o.status.success(), "{o:?}");
    let (out, err) = (
        String::from_utf8_lossy(&o.stdout),
        String::from_utf8_lossy(&o.stderr),
    );
    for bad in ["Exception", "Couldn't resolve", "Error"] {
        assert!(
            !out.contains(bad) && !err.contains(bad),
            "{bad}:\n{out}\n{err}"
        );
    }
    // Not a `\` continuation: that would drop the first line's indent.
    let want = "frame 1: view 0 800x600 layers=3 pictures=3 draws=17
  PushTransform
    PushOffset
      PushOffset
        AddPicture
          RRect
          Glyphs
          Glyphs
        AddPicture
          RRect
          Save
          ClipRect
          Glyphs
          Restore
        AddPicture
          Save
          Transform
          Shadow
          Path
          Glyphs
          Save
          Translate
          Restore
          Restore
      Pop
    Pop
  Pop
";
    assert_eq!(out, with_page_shadow(want));
}

/// A scene as macOS draws it: Material's routes there take the Cupertino
/// page transition, whose edge shadow is painted before the page, in one
/// picture of 20 one-pixel bands (`_CupertinoEdgeShadowPainter`), in every
/// frame. Elsewhere the scene as it is.
fn with_page_shadow(scene: &str) -> String {
    if !cfg!(target_os = "macos") {
        return scene.to_owned();
    }
    let shadow = format!("      AddPicture\n{}", "        Rect\n".repeat(20));
    let mut out = String::new();
    for line in scene.split_inclusive('\n') {
        if let Some(rest) = line.strip_prefix("frame ") {
            // One picture and its 20 draws more.
            let mut words: Vec<String> = rest.split(' ').map(str::to_owned).collect();
            for w in &mut words {
                for (key, more) in [("pictures=", 1), ("draws=", 20)] {
                    if let Some(n) = w
                        .strip_prefix(key)
                        .and_then(|n| n.trim().parse::<u32>().ok())
                    {
                        *w = format!(
                            "{key}{}{}",
                            n + more,
                            if w.ends_with('\n') { "\n" } else { "" }
                        );
                    }
                }
            }
            out.push_str("frame ");
            out.push_str(&words.join(" "));
            continue;
        }
        out.push_str(line);
        if line == "    PushOffset\n" {
            out.push_str(&shadow);
        }
    }
    out
}

/// Exit criterion 1: each image source and draw, against the golden.
#[test]
#[ignore = "app lane: needs FLUTTER_ROOT and a Vulkan driver"]
fn images_matches_its_golden() {
    matches_golden_at("images", (800, 800), 2);
}

/// What the images app prints: each source decoded to its size, a resize
/// at decode, raw pixels, and the refusals of brief M3 §15 with their
/// reasons: data no decoder reads, a header over the pixel limit, a file
/// cut short. Then the rest of the image natives, toByteData read from the
/// decoded pixels, this run having no raster thread.
#[test]
#[ignore = "app lane: needs FLUTTER_ROOT"]
fn images_decode_and_refuse_what_they_should() {
    let app = build_app("images");
    let o = common::fl_dart(&["run-app".as_ref(), app.as_os_str(), "800x800@2".as_ref()]);
    assert!(o.status.success(), "{o:?}");
    let out = String::from_utf8_lossy(&o.stdout);
    let (log, frames) = out.split_once("frame 1:").unwrap_or((&out, ""));
    assert_eq!(
        log,
        "\
checker.png: 8x8 frames=1
photo.jpg: 64x64 frames=1
nine.png: 24x24 frames=1
atlas.png: 32x16 frames=1
quads.gif: 16x16 frames=1
stripes.webp: 16x16 frames=1
photo.jpg@16: 16x16 frames=1
raw: 4x4
garbage: Exception: Invalid image data
bomb: Exception: a 65535x65535 image is over the 67108864-pixel limit
truncated: Exception: Invalid image data: png: unexpected end of file
descriptor: 8x8 bpp=4 repeat=0 ColorSpace.sRGB
toByteData: done
badge.png: cached
"
    );
    // The asset image is in the first frame; the second is the warm-up's
    // follow-up, and there is no third.
    assert!(
        frames.contains("frame 2:") && !frames.contains("frame 3:"),
        "{out}"
    );
}

/// `package:flutter_gpu`'s natives resolve, though the library is not
/// `dart:ui`, and its context answers for the raster thread's device: the
/// default formats Impeller's Vulkan backend would name, and each format
/// for what the device does with it. Checked for what holds on any Vulkan
/// device, lavapipe in CI among them, not for one device's list.
#[test]
#[ignore = "app lane: needs FLUTTER_ROOT and a Vulkan driver"]
fn flutter_gpu_s_context_answers_for_the_device() {
    let app = build_app("gpu_context");
    let png = common::out_dir().join("apps/gpu_context.png");
    let o = common::fl_dart(&[
        "run-app".as_ref(),
        app.as_os_str(),
        "64x64".as_ref(),
        "--png".as_ref(),
        png.as_os_str(),
    ]);
    assert!(o.status.success(), "{o:?}");
    let out = String::from_utf8_lossy(&o.stdout);
    let answer = |key: &str| -> &str {
        out.lines()
            .find_map(|l| l.strip_prefix(key)?.strip_prefix(": "))
            .unwrap_or_else(|| panic!("no `{key}` line in:\n{out}"))
    };
    assert_eq!(answer("color"), "r8g8b8a8UNormInt");
    let depth_stencil = answer("depthStencil");
    assert!(
        ["d24UnormS8Uint", "d32FloatS8UInt"].contains(&depth_stencil),
        "{depth_stencil}"
    );
    let stencil = answer("stencil");
    assert!(stencil == "s8UInt" || stencil == depth_stencil, "{stencil}");
    let alignment: u32 = answer("uniformAlignment").parse().unwrap();
    assert!(alignment.is_power_of_two(), "{alignment}");
    assert_eq!(answer("offscreenMSAA"), "true");
    assert_eq!(answer("renderMipmap"), "true");
    assert_eq!(answer("manualMips"), "true");
    // The device's limit, 1 where it has no anisotropic filtering (#121).
    let anisotropy: u32 = answer("anisotropy").parse().unwrap();
    assert!((1..=64).contains(&anisotropy), "{anisotropy}");
    // Every Vulkan device makes and samples arrays, as the stock engine
    // answers (#121).
    assert_eq!(answer("textureArrays"), "true");
    // Every device samples and draws into eight-bit RGBA; none draws color
    // into a depth format, or anything into a compressed one; and `unknown`
    // is no format.
    let sampled: Vec<&str> = answer("sampled").split(' ').collect();
    let targets: Vec<&str> = answer("targets").split(' ').collect();
    for format in ["r8g8b8a8UNormInt", "r8UNormInt"] {
        assert!(sampled.contains(&format), "{format} not in {sampled:?}");
    }
    assert!(targets.contains(&"r8g8b8a8UNormInt"), "{targets:?}");
    assert!(targets.contains(&depth_stencil), "{targets:?}");
    assert!(
        !targets
            .iter()
            .any(|t| t.starts_with("bc") || t.starts_with("etc2") || t.starts_with("astc")),
        "{targets:?}"
    );
    assert!(!sampled.contains(&"unknown") && !targets.contains(&"unknown"));
    // A family is supported when every format of it is sampled, and not
    // when only some are.
    let families: [(&str, &[&str]); 4] = [
        (
            "bc",
            &[
                "bc1RGBAUNormInt",
                "bc1RGBAUNormIntSRGB",
                "bc3RGBAUNormInt",
                "bc3RGBAUNormIntSRGB",
                "bc5RGUNormInt",
                "bc7RGBAUNormInt",
                "bc7RGBAUNormIntSRGB",
            ],
        ),
        (
            "etc2",
            &[
                "etc2RGB8UNormInt",
                "etc2RGB8UNormIntSRGB",
                "etc2RGBA8UNormInt",
                "etc2RGBA8UNormIntSRGB",
            ],
        ),
        (
            "astc",
            &[
                "astc4x4LDR",
                "astc4x4LDRSRGB",
                "astc8x8LDR",
                "astc8x8LDRSRGB",
            ],
        ),
        ("astcHdr", &["astc4x4HDR", "astc8x8HDR"]),
    ];
    for (family, formats) in families {
        let all = formats.iter().all(|f| sampled.contains(f));
        assert_eq!(answer(family) == "true", all, "{family}: {sampled:?}");
    }
    assert_eq!(answer("written"), "0");
}

/// Flutter GPU's device buffers, each call's answer: made in both storage
/// modes and from bytes; written inside the buffer and refused, whole, past
/// its end; no buffer of no bytes, of more than one may be, or past what
/// they may hold together; the library's own host buffer over them; and no
/// context in an isolate `compute` spawns, where these natives are found
/// and dart:ui's are not.
#[test]
#[ignore = "app lane: needs FLUTTER_ROOT and a Vulkan driver"]
fn flutter_gpu_makes_writes_and_refuses_buffers() {
    let app = build_app("gpu_buffers");
    let png = common::out_dir().join("apps/gpu_buffers.png");
    // A budget of 64 MiB, whatever the device has, for the app to reach.
    let o = common::fl_dart_cmd()
        .env("FL_GPU_BUFFER_MIB", "64")
        .args([
            "run-app".as_ref(),
            app.as_os_str(),
            "64x64".as_ref(),
            "--png".as_ref(),
            png.as_os_str(),
        ])
        .output()
        .unwrap();
    assert!(o.status.success(), "{o:?}");
    let out = String::from_utf8_lossy(&o.stdout);
    let (log, _frames) = out.split_once("frame 1:").unwrap_or((&out, ""));
    assert_eq!(
        log,
        "\
hostVisible: true 64
withCopy: true 16 hostVisible
devicePrivate: true 32
write at 0: true
write to the end: true
write past the end: false
write of nothing: true
write to devicePrivate: Exception: DeviceBuffer.overwrite can only be used with DeviceBuffers \
         that are host visible
flush: done
0 bytes: Exception: DeviceBuffer creation failed
257 MiB: Exception: DeviceBuffer creation failed
16 MiB buffers before one is refused: 3 (Exception: DeviceBuffer creation failed)
200 writes of a megabyte: 200 sent
hostBuffer: 24 bytes at 0
another isolate: Exception: Flutter GPU is used from the root isolate, and this is another: \
         what it made would reach the device out of order with what the root isolate makes.
"
    );
    // Nothing the device was asked for was refused by it: the UI thread
    // refused what it should have first.
    let err = String::from_utf8_lossy(&o.stderr);
    assert!(!err.contains("fl-raster: Flutter GPU"), "{err}");
}

/// What an app's buffers held is given back with the app: run and ended
/// three times in one process, with one raster thread, nothing of Flutter
/// GPU's is left on the device or counted against its budget, 48 MiB of
/// buffers a run among it.
#[test]
#[ignore = "app lane: needs FLUTTER_ROOT and a Vulkan driver"]
fn flutter_gpu_s_buffers_go_with_the_app() {
    let app = build_app("gpu_buffers");
    // A budget of 64 MiB, whatever the device has, for each run to reach.
    let o = common::fl_dart_cmd()
        .env("FL_GPU_BUFFER_MIB", "64")
        .args([
            "app-cycle".as_ref(),
            app.as_os_str(),
            "3".as_ref(),
            "64x64".as_ref(),
            "--png".as_ref(),
            common::NULL_DEVICE.as_ref(),
        ])
        .output()
        .unwrap();
    assert!(o.status.success(), "{o:?}");
    let out = String::from_utf8_lossy(&o.stdout);
    let line = out
        .lines()
        .find(|l| l.starts_with("cycles=3 "))
        .unwrap_or_else(|| panic!("no report in:\n{out}"));
    assert!(line.contains(" gpu_buffers=0 "), "{line}");
    assert!(line.contains(" gpu_buffer_kb=0 "), "{line}");
    // Nothing still waits to be carried out, and nothing is still counted
    // as someone's: 200 MiB went through the queue each run.
    assert!(line.contains(" gpu_queued_kb=0 "), "{line}");
    assert!(line.contains(" gpu_live=0 "), "{line}");
    // Each run was refused its fourth 16 MiB buffer and none its third: the
    // budget one run took was there for the next.
    let err = String::from_utf8_lossy(&o.stderr);
    assert_eq!(
        err.matches("a 16777216-byte buffer is past what Flutter GPU's buffers may hold")
            .count(),
        3,
        "{err}"
    );
}

/// Flutter GPU's textures, each call's answer: the default, a chain and a
/// cube, each written a level and a face at a time and refused a level or a
/// face it has not got; attachments of four samples and of depth and
/// stencil; one asked to be transient and sampled, which is made and keeps
/// its contents; and no texture of no size, past the device's, written by a
/// shader, of four samples that is not a target, of no format, or past what
/// they may hold together. The library refuses some of these itself, and
/// what it says is cut to its first sixty characters.
///
/// The arguments are thirteen, so most arrive on the stack: each is Dart's
/// `Int`, C's `int`, and read as 64 bits they were whatever the stack held.
#[test]
#[ignore = "app lane: needs FLUTTER_ROOT and a Vulkan driver"]
fn flutter_gpu_makes_writes_and_refuses_textures() {
    let app = build_app("gpu_textures");
    let png = common::out_dir().join("apps/gpu_textures.png");
    // A budget of 512 MiB, whatever the device has, for the app to reach.
    let o = common::fl_dart_cmd()
        .env("FL_GPU_TEXTURE_MIB", "512")
        .args([
            "run-app".as_ref(),
            app.as_os_str(),
            "64x64".as_ref(),
            "--png".as_ref(),
            png.as_os_str(),
        ])
        .output()
        .unwrap();
    assert!(o.status.success(), "{o:?}");
    let out = String::from_utf8_lossy(&o.stdout);
    let (log, _frames) = out.split_once("frame 1:").unwrap_or((&out, ""));
    assert_eq!(
        log,
        "\
default: true 64x32 r8g8b8a8UNormInt
write: written
write short: Exception: The length of sourceBytes (bytes: 8191) must exac...
write level 1 of 1: Exception: mipLevel (1) must be in the range [0, 0] for this...
hostVisible: true written
chain: true 5 levels
write level 4: written
cube: true 6 faces
write face 5: written
write face 6: Exception: slice (6) must be in the range [0, 5] for texture...
four samples: made
depth and stencil: true
transient and sampled: made
transient, no target: Exception: Texture creation failed
0 wide: Exception: Texture creation failed
65536 wide: Exception: Texture creation failed
shader write: Exception: Texture creation failed
four samples, no target: Exception: Texture creation failed
unknown format: Exception: Texture creation failed
64 MiB textures before one is refused: 7 (Exception: Texture creation failed)
"
    );
    // The device was asked for nothing it refused.
    let err = String::from_utf8_lossy(&o.stderr);
    assert!(!err.contains("fl-raster: Flutter GPU"), "{err}");
}

/// What an app's textures held is given back with the app, as its buffers
/// are: run and ended three times in one process, nothing of Flutter GPU's
/// is left on the device or against the budget, and each run is refused
/// its eighth 64 MiB texture and none before it.
#[test]
#[ignore = "app lane: needs FLUTTER_ROOT and a Vulkan driver"]
fn flutter_gpu_s_textures_go_with_the_app() {
    let app = build_app("gpu_textures");
    // A budget of 512 MiB, whatever the device has, for each run to reach.
    let o = common::fl_dart_cmd()
        .env("FL_GPU_TEXTURE_MIB", "512")
        .args([
            "app-cycle".as_ref(),
            app.as_os_str(),
            "3".as_ref(),
            "64x64".as_ref(),
            "--png".as_ref(),
            common::NULL_DEVICE.as_ref(),
        ])
        .output()
        .unwrap();
    assert!(o.status.success(), "{o:?}");
    let out = String::from_utf8_lossy(&o.stdout);
    let line = out
        .lines()
        .find(|l| l.starts_with("cycles=3 "))
        .unwrap_or_else(|| panic!("no report in:\n{out}"));
    assert!(line.contains(" gpu_textures=0 "), "{line}");
    assert!(line.contains(" gpu_texture_kb=0 "), "{line}");
    let err = String::from_utf8_lossy(&o.stderr);
    assert_eq!(
        err.matches("is past what Flutter GPU's textures may hold")
            .count(),
        3,
        "{err}"
    );
    assert!(!err.contains("fl-raster: Flutter GPU"), "{err}");
}

/// A Flutter GPU shader bundle, impellerc's of seven shaders: what its
/// shaders say of their uniforms is what the stock engine says of the same
/// bundle, line for line (`apps/gpu_shaders/test/reflection.txt`): each
/// block's size and its members' offsets, null for a uniform or a member
/// that is not there, a shader found once and the same object after, and
/// dirty until a pipeline is made of it; then another bundle read into the
/// same library, whose shader objects and slots held from before answer
/// for the new shaders. Then fl-engine's own: the bundle from an asset, and
/// what is not a bundle refused with the engine's words and why, the
/// library left with every shader it had.
///
/// Nothing here makes a shader clean, since nothing makes a pipeline: that
/// one stays clean when its bundle is read again unchanged is fl-ui's unit
/// test alone to show.
#[test]
#[ignore = "app lane: needs FLUTTER_ROOT and a Vulkan driver"]
fn flutter_gpu_reads_a_shader_bundle_as_the_stock_engine_does() {
    let app = build_app("gpu_shaders");
    let png = common::out_dir().join("apps/gpu_shaders.png");
    let o = common::fl_dart(&[
        "run-app".as_ref(),
        app.as_os_str(),
        "64x64".as_ref(),
        "--png".as_ref(),
        png.as_os_str(),
    ]);
    assert!(o.status.success(), "{o:?}");
    let out = String::from_utf8_lossy(&o.stdout);
    let (log, _frames) = out.split_once("frame 1:").unwrap_or((&out, ""));
    let (shared, own) = log
        .split_once("--\n")
        .unwrap_or_else(|| panic!("no `--` in:\n{log}"));
    let stock =
        std::fs::read_to_string(repo().join("apps/gpu_shaders/test/reflection.txt")).unwrap();
    assert_eq!(shared, stock, "against the stock engine");
    assert_eq!(
        own,
        "\
from the asset FragInfo: 64 bytes lights@32
the same library twice: true
no asset: Exception: Failed to initialize ShaderLibrary: Asset 'assets/none.shaderbundle' not \
         found.
not a bundle: Exception: Failed to initialize ShaderLibrary: Failed to parse the shader bundle \
         bytes. The bytes must be a shader bundle compiled by a compatible impellerc. (it is not \
         a shader bundle)
cut short: Exception: Failed to initialize ShaderLibrary: Failed to parse the shader bundle \
         bytes. The bytes must be a shader bundle compiled by a compatible impellerc. (it is \
         malformed)
reread with what is not one: Shader bundle could not be parsed. (it is not a shader bundle)
after FragInfo: 64 bytes
after, a shader not asked for before: true
"
    );
}

/// Pipelines are made, passes recorded and a command buffer submitted as
/// the stock engine's `flutter_tester` answers each call, line for line
/// (`apps/gpu_passes/test/passes.txt`): shaders of the wrong stages and
/// layouts that are none are refused in the engine's words, a shader is
/// clean once a pipeline is made of it, uniforms, textures, indices and a
/// binding set are bound and drawn with, a buffer read once an instance is
/// drawn twice, a depth attachment is taken at its texture's second level
/// and refused at a level it has not, stencil is written through a mask
/// and with a back face's own mask (#193), and a command buffer is
/// submitted once.
///
/// Then what the stock engine is not asked. Its test runner does not survive
/// a completion callback, so that the callback is told the device finished
/// is shown here alone; and fl-engine refuses, when a draw is made, what the
/// engine leaves to the driver: an input nothing feeds, a draw with no
/// vertex buffer or uniform, of more vertices than its buffer has, sampling
/// what its pass draws into, or a texture given to a sampler of the other
/// kind, a 2D texture for a `samplerCube` or a cube for a `sampler2D`. A
/// cube is sampled through a `samplerCube`, as the stock engine answers. A
/// pass may sample what another command buffer draws before that one is
/// submitted, and reads that texture's zeros if its own goes first (#160);
/// loading a multisampled texture nothing drew, which is not made holding
/// zeros, is refused at the submit. Two color attachments of one pass are
/// blended each its own way (#144), a shader with one output is not
/// drawn into a pass of two (#172), and one whose output is three
/// components is drawn into a format of red alone and not into one with
/// alpha (#178). One pipeline is drawn with 1,024
/// states, as many as the device keeps pipelines for it, and the draw that
/// needs one more is refused when it is made (#145). An indexed draw whose
/// index data was not written, or holds an index past its vertex buffer, has
/// its command buffer refused at the submit, with the check a device that
/// does not bound those reads gets asked for here (#132). Copies are made in their place among the
/// passes, as the stock engine answers them; a copy from a buffer offset
/// that is no texel's, or of a texture onto itself, is refused when it is
/// made, and one that reads a texture nothing has written reads its zeros.
/// What the passes drew and the copies moved is read back in fl-raster's
/// own tests, which have the device.
///
/// Then textures as `dart:ui` images and the surfaces that hand them out
/// (lib/images.dart): what each call answers and what each image holds
/// and is drawn as, texel for texel what the stock engine says. An image
/// is its texture and no copy, so it is what the texture is written or
/// drawn to next. fl-engine's own: an image of a texture with nothing in
/// it is drawn as nothing until there is; a surface of a format that is
/// not drawn as an image, an image of a one-channel texture, and the
/// texture of an image Flutter GPU did not make are refused; a texture
/// of sixteen-bit floats is drawn, and read back as thirty-two. The frame
/// shows a texture as an image in a widget.
#[test]
#[ignore = "app lane: needs FLUTTER_ROOT and a Vulkan driver"]
fn flutter_gpu_records_and_submits_passes_as_the_stock_engine_does() {
    let app = build_app("gpu_passes");
    let png = common::out_dir().join("apps/gpu_passes.png");
    // With each indexed draw's largest index checked, as on a device that
    // does not bound what such a draw reads.
    let o = common::fl_dart_cmd()
        .env("FL_GPU_CHECK_INDICES", "1")
        .args([
            "run-app".as_ref(),
            app.as_os_str(),
            "64x64".as_ref(),
            "--png".as_ref(),
            png.as_os_str(),
        ])
        .output()
        .unwrap();
    assert!(o.status.success(), "{o:?}");
    let out = String::from_utf8_lossy(&o.stdout);
    let (log, _frames) = out.split_once("frame 1:").unwrap_or((&out, ""));
    let (shared, own) = log
        .split_once("--\n")
        .unwrap_or_else(|| panic!("no `--` in:\n{log}"));
    let stock = std::fs::read_to_string(repo().join("apps/gpu_passes/test/passes.txt")).unwrap();
    assert_eq!(shared, stock, "against the stock engine");
    // Then the images and surfaces, the stock engine's answers and its
    // pixels among them, and fl-engine's own about those.
    let (own, images) = own
        .split_once("==\n")
        .unwrap_or_else(|| panic!("no `==` in:\n{own}"));
    let (shared_images, own_images) = images
        .split_once("--\n")
        .unwrap_or_else(|| panic!("no second `--` in:\n{images}"));
    let stock = std::fs::read_to_string(repo().join("apps/gpu_passes/test/images.txt")).unwrap();
    assert_eq!(shared_images, stock, "against the stock engine");
    assert_eq!(
        own_images,
        "\
a format no surface has: Exception: Unsupported GpuSurface pixel format.
an image of one channel: Texture.asImage: only a single-sampled 2D texture a shader reads, of an RGBA...
the texture of a picture: Exception: Texture.fromImage could not wrap the image because it is not back...
nothing in it yet: 0 0 0 0
once a pass has drawn it: 255 128 0 255
sixteen-bit floats: 0.0 1.0 0.5 1.0, drawn 0 255 128 255
"
    );
    // The frame: a texture a pass cleared to red, as an image in a widget
    // over the upper left quarter, and the app's blue around it.
    let frame = read_png(&png, (64, 64));
    let at = |x: usize, y: usize| &frame[(y * 64 + x) * 4..][..4];
    assert_eq!(at(16, 16), [255, 0, 0, 255], "the texture, in the widget");
    assert_eq!(at(48, 16), [0x21, 0x96, 0xf3, 255]);
    assert_eq!(at(16, 48), [0x21, 0x96, 0xf3, 255]);
    assert_eq!(
        own,
        "\
an input left out: Exception: Vertex shader input 'color' has no VertexAttribute in the VertexL...
no vertex buffer: Exception: Failed to append draw
no uniform: done
seven vertices of six: Exception: Failed to append draw
a uniform off the alignment: Exception: Failed to bind uniform
a texture the pass draws into: Exception: Failed to append draw
six of six: done
a 2D texture for a cube: Exception: Failed to bind texture
a cube for a 2D texture: Exception: Failed to bind texture
with depth: done
four samples: done
more color attachments than any device takes: Exception: A render pass has more color attachments than this device takes: ...
two attachments blended differently: done
one output for two attachments: Exception: Failed to append draw
three components for four channels: Exception: Failed to append draw
three components for one channel: done
sampling what another command buffer draws: done
submitted before it: done
the one it waits for: done
more anisotropy than any device has: done
submitted: done
anisotropy with a nearest filter: Exception: When SamplerOptions.maxAnisotropy is greater than 1, minFilter, m...
states one pipeline is drawn with: 1024, and then: Exception: Failed to append draw
with one of them again: done
indices nothing wrote: Exception: Failed to submit CommandBuffer: one of its indexed draws reads an...
a seventh vertex of six: Exception: Failed to submit CommandBuffer: one of its indexed draws reads an...
the sixth: done
loading four samples nothing drew: Exception: Failed to submit CommandBuffer: one of its passes loads or sample...
bytes from no texel: Exception: Failed to append copyBufferToTexture: a buffer offset that is not...
a texture onto itself: Exception: Failed to append copyTextureToTexture: a texture copied to itself...
from a texture nothing wrote: done
submitted so: done
a copy after the submit: Exception: The CommandBuffer has already been submitted.
submit: done
finished: true
a draw after the submit: Exception: Failed to append draw
nothing submitted: true
"
    );
    // The device was asked for nothing it refused.
    let err = String::from_utf8_lossy(&o.stderr);
    assert!(!err.contains("fl-raster: Flutter GPU"), "{err}");
}

/// A Flutter GPU app in a pub workspace (`apps/gpu_hooked`, laid out as
/// flutter_scene's examples are), whose shader bundle a build hook makes
/// with `flutter_gpu_shaders`: `build.sh` finds the workspace's package
/// config, the flutter tool runs the hook, and the hook runs the release's
/// impellerc, which is fl-shader. The bundle holds the Vulkan stage alone,
/// no GLSL the stock impellerc would write for GLES; its shaders say what
/// their blocks hold; and a pass draws with them, the texture shown in a
/// widget over the upper left quarter.
#[test]
#[ignore = "app lane: needs FLUTTER_ROOT and a Vulkan driver"]
fn a_bundle_a_build_hook_makes_is_fl_shader_s_and_draws() {
    let app = build_app("gpu_hooked/gpu_hooked");
    let bundle = app
        .with_extension("assets")
        .join("build/shaderbundles/hooked.shaderbundle");
    let bytes = std::fs::read(&bundle).unwrap();
    assert_eq!(&bytes[4..8], b"IPSB", "a shader bundle");
    assert!(
        !bytes.windows(8).any(|w| w == b"#version"),
        "no GLES stage: fl-shader compiled it"
    );
    let png = common::out_dir().join("apps/gpu_hooked.png");
    let o = common::fl_dart(&[
        "run-app".as_ref(),
        app.as_os_str(),
        "64x64".as_ref(),
        "--png".as_ref(),
        png.as_os_str(),
    ]);
    assert!(o.status.success(), "{o:?}");
    let out = String::from_utf8_lossy(&o.stdout);
    let (log, _frames) = out.split_once("frame 1:").unwrap_or((&out, ""));
    assert_eq!(
        log, "FrameInfo: 64 bytes mvp@0\nTintInfo: 16 bytes color@0\ndrawn: true\n",
        "what the hook's bundle says, and the pass drawn before the frame"
    );
    let frame = read_png(&png, (64, 64));
    let at = |x: usize, y: usize| &frame[(y * 64 + x) * 4..][..4];
    assert_eq!(
        at(16, 16),
        [255, 0, 0, 255],
        "drawn with the hook's shaders"
    );
    assert_eq!(at(48, 16), [0x21, 0x96, 0xf3, 255]);
    assert_eq!(at(16, 48), [0x21, 0x96, 0xf3, 255]);
}

/// What an app's passes made is given back with the app: run and ended
/// three times in one process, no pipeline, buffer or texture of Flutter
/// GPU's is left on the device, and nothing of it is still someone's.
#[test]
#[ignore = "app lane: needs FLUTTER_ROOT and a Vulkan driver"]
fn flutter_gpu_s_pipelines_go_with_the_app() {
    let app = build_app("gpu_passes");
    let o = common::fl_dart(&[
        "app-cycle".as_ref(),
        app.as_os_str(),
        "3".as_ref(),
        "64x64".as_ref(),
        "--png".as_ref(),
        common::NULL_DEVICE.as_ref(),
    ]);
    assert!(o.status.success(), "{o:?}");
    let out = String::from_utf8_lossy(&o.stdout);
    let line = out
        .lines()
        .find(|l| l.starts_with("cycles=3 "))
        .unwrap_or_else(|| panic!("no report in:\n{out}"));
    for nothing in [
        " gpu_pipelines=0 ",
        " gpu_unsubmitted=0 ",
        " gpu_buffers=0 ",
        " gpu_textures=0 ",
        " gpu_texture_kb=0 ",
        " gpu_buffer_kb=0 ",
        " gpu_live=0 ",
    ] {
        assert!(line.contains(nothing), "{nothing}: {line}");
    }
    let err = String::from_utf8_lossy(&o.stderr);
    assert!(!err.contains("fl-raster: Flutter GPU"), "{err}");
}

/// A run that draws nothing has no device, and the context says so in the
/// exception `gpu.gpuContext` throws, as the engine does where Flutter GPU
/// is not enabled. The app goes on without it.
#[test]
#[ignore = "app lane: needs FLUTTER_ROOT"]
fn flutter_gpu_has_no_context_without_a_device() {
    let app = build_app("gpu_context");
    let o = common::fl_dart(&["run-app".as_ref(), app.as_os_str(), "64x64".as_ref()]);
    assert!(o.status.success(), "{o:?}");
    let out = String::from_utf8_lossy(&o.stdout);
    assert!(
        out.starts_with(
            "context: Exception: Flutter GPU needs a Vulkan device, and this run has none to \
             draw with.\nframe 1:"
        ),
        "{out}"
    );
}

/// Stage 3: drawShadow as Impeller draws it, against flutter_tester with
/// Impeller, both at DPR 3.
#[test]
#[ignore = "app lane: needs FLUTTER_ROOT and a Vulkan driver"]
fn shadows_matches_its_golden() {
    matches_golden_at("shadows", (1200, 900), 3);
}

/// build.sh compiles an app's shaders with fl-shader, put in the Flutter
/// release's cache as its impellerc: each holds the Vulkan stage alone,
/// where the stock impellerc writes SkSL and GLES stages beside it. The
/// golden tests that follow draw what fl-shader wrote.
#[test]
#[ignore = "app lane: needs FLUTTER_ROOT"]
fn an_app_s_shaders_are_compiled_by_fl_shader() {
    let app = build_app("fragment_shader");
    let shaders = app.with_extension("assets").join("shaders");
    let mut found = 0;
    for entry in std::fs::read_dir(&shaders).unwrap() {
        let path = entry.unwrap().path();
        let bytes = std::fs::read(&path).unwrap();
        assert_eq!(
            fl_shader::iplr::backends(&bytes),
            ["vulkan"],
            "{}",
            path.display()
        );
        found += 1;
    }
    // cells, and Material's ink_sparkle and stretch_effect.
    assert_eq!(found, 3, "{}", shaders.display());
}

/// The FragmentProgram plan's step 4: one fragment shader drawn eight ways,
/// against flutter_tester's golden with Impeller. Its uniforms pad as std140
/// does, and it colors by `FlutterFragCoord()`, so a cell drawn under a
/// transform, a clip, a layer, a tessellated shape or perspective says
/// whether the program was handed the draw's own position.
#[test]
#[ignore = "app lane: needs FLUTTER_ROOT and a Vulkan driver"]
fn fragment_shader_matches_its_golden() {
    matches_golden_at("fragment_shader", (1600, 1200), 2);
}

/// The FragmentProgram plan's step 6: a fragment shader sampling two
/// images, against flutter_tester's golden with Impeller. Each filter
/// quality is in it: nearest and linear magnified, the base level and the
/// mip chain minified, the edge clamp, and nearest under a rotation.
#[test]
#[ignore = "app lane: needs FLUTTER_ROOT and a Vulkan driver"]
fn fragment_images_matches_its_golden() {
    matches_golden_at("fragment_images", (1600, 1200), 2);
}

/// A fragment shader with 72 floats of uniforms, past the 52 a draw's
/// material block holds, and an image, against flutter_tester's golden with
/// Impeller. Its floats come from emblema's effect block, three draws packed
/// one after another, so a float that does not arrive, or a draw that reads
/// another's, is a band that is wrong.
#[test]
#[ignore = "app lane: needs FLUTTER_ROOT and a Vulkan driver"]
fn fragment_wide_matches_its_golden() {
    matches_golden_at("fragment_wide", (1600, 1200), 2);
}

/// The FragmentProgram plan's step 6, its second half: `ImageFilter.shader`
/// on a layer, tinted, on a save layer's paint, on a circle's paint, on a
/// clipped backdrop and under a transform, against flutter_tester's golden
/// with Impeller. Its wave's period is a fraction of the input's height, so
/// a frame says how large each input was.
#[test]
#[ignore = "app lane: needs FLUTTER_ROOT and a Vulkan driver"]
fn shader_filters_matches_its_golden() {
    matches_golden_at("shader_filters", (1600, 1200), 2);
}

/// `ImageFilter.matrix` on a layer, magnified, on a save layer's paint, on a
/// draw's paint, under a transform and on a backdrop, against
/// flutter_tester's golden with Impeller. The matrix turns and nudges what
/// it is handed in the cell's own space, so a frame says which space each
/// was moved in.
#[test]
#[ignore = "app lane: needs FLUTTER_ROOT and a Vulkan driver"]
fn matrix_filters_matches_its_golden() {
    matches_golden_at("matrix_filters", (1600, 1200), 2);
}

/// The FragmentProgram plan's step 5: `fl-dart prepare --assets` finds a
/// bundle's compiled shaders and builds the pipelines their first draws
/// would, keeping them in the pipelines file. fragment_shader's bundle holds
/// its own program and the two Material ships, one of which samples an
/// image. The cache is the test's, not the user's.
#[test]
#[ignore = "app lane: needs FLUTTER_ROOT and a Vulkan driver"]
fn prepare_builds_a_bundle_s_fragment_programs() {
    let app = build_app("fragment_shader");
    let cache = common::out_dir().join("prepare-cache");
    let _ = std::fs::remove_dir_all(&cache);
    std::fs::create_dir_all(&cache).unwrap();
    let o = common::fl_dart_cmd()
        .env("XDG_CACHE_HOME", &cache)
        .arg("prepare")
        .arg("--assets")
        .arg(app.with_extension("assets"))
        .output()
        .unwrap();
    common::assert_natives_resolved(&o);
    assert!(o.status.success(), "{o:?}");
    let out = String::from_utf8_lossy(&o.stdout);
    assert!(out.contains(", 3 fragment program(s)"), "{out}");
    assert!(
        cache.join("fl-engine/pipelines").is_file(),
        "no pipelines kept under {}",
        cache.display()
    );
}

/// The Flutter GPU pipelines a run draws with are written to the file
/// `--record-gpu-pipelines` names, added to what it has, and `prepare`
/// builds every one of them from that file and the app's bundle. A file
/// that is something else stops the run before the app does anything, and
/// is left as it was.
#[test]
#[ignore = "app lane: needs FLUTTER_ROOT and a Vulkan driver"]
fn prepare_builds_the_gpu_pipelines_a_run_recorded() {
    let app = build_app("scenes");
    let cache = common::out_dir().join("prepare-gpu-cache");
    let _ = std::fs::remove_dir_all(&cache);
    std::fs::create_dir_all(&cache).unwrap();
    let file = cache.join("pipelines.txt");
    let run = || {
        common::fl_dart_cmd()
            .env("XDG_CACHE_HOME", &cache)
            .arg("run-app")
            .arg(&app)
            .arg("--record-gpu-pipelines")
            .arg(&file)
            .output()
            .unwrap()
    };
    std::fs::write(&file, "something else\n").unwrap();
    let o = run();
    assert!(!o.status.success(), "{o:?}");
    assert_eq!(std::fs::read(&file).unwrap(), b"something else\n");
    std::fs::remove_file(&file).unwrap();

    let o = run();
    common::assert_natives_resolved(&o);
    assert!(o.status.success(), "{o:?}");
    let first = std::fs::read_to_string(&file).unwrap();
    let count = first.lines().count() - 1;
    assert!(count > 10, "{first}");
    // Again, with nothing new to add: each is there once.
    let o = run();
    assert!(o.status.success(), "{o:?}");
    assert_eq!(std::fs::read_to_string(&file).unwrap(), first);

    let o = common::fl_dart_cmd()
        .env("XDG_CACHE_HOME", &cache)
        .arg("prepare")
        .arg("--assets")
        .arg(app.with_extension("assets"))
        .arg("--gpu-pipelines")
        .arg(&file)
        .output()
        .unwrap();
    assert!(o.status.success(), "{o:?}");
    let out = String::from_utf8_lossy(&o.stdout);
    let all = format!(", {count} of {count} Flutter GPU pipeline(s)");
    assert!(out.contains(&all), "{o:?}");

    // Another app's bundle has none of the shaders: each is said, and
    // nothing built is a failure.
    let o = common::fl_dart_cmd()
        .env("XDG_CACHE_HOME", &cache)
        .arg("prepare")
        .arg("--assets")
        .arg(build_app("fragment_shader").with_extension("assets"))
        .arg("--gpu-pipelines")
        .arg(&file)
        .output()
        .unwrap();
    assert!(!o.status.success(), "{o:?}");
    let err = String::from_utf8_lossy(&o.stderr);
    let unfound = err.matches("its shaders are not in the bundle").count();
    assert_eq!(unfound, count, "{err}");
}

/// The natives no other app reaches, one cell each, against their golden.
#[test]
#[ignore = "app lane: needs FLUTTER_ROOT and a Vulkan driver"]
fn natives_matches_its_golden() {
    matches_golden("natives");
}

/// M3's headline (exit criterion 3): `flutter create`'s counter app,
/// unmodified, against flutter_tester's golden with Impeller. The app ships
/// no Roboto; both engines are given it and MaterialIcons from the Flutter
/// cache, the golden test by `FontLoader`, fl-engine by `--font`. DPR 3,
/// flutter_tester's engine DPR, for the button's shadow.
#[test]
#[ignore = "app lane: needs FLUTTER_ROOT and a Vulkan driver"]
fn counter_matches_its_golden() {
    require_macos_goldens("counter", &["counter", "counter_tapped"]);
    let fonts = counter_fonts();
    let args: Vec<&std::ffi::OsStr> = fonts.iter().map(AsRef::as_ref).collect();
    matches_golden_with("counter", (1200, 900), 3, &args);
}

/// On macOS, `apps/<app>`'s goldens `names` made with macOS's conventions,
/// which a frame drawn with them is compared against: not the shared ones,
/// which a missing macOS golden would otherwise fall back to and fail on.
fn require_macos_goldens(app: &str, names: &[&str]) {
    if !cfg!(target_os = "macos") {
        return;
    }
    let dir = repo().join(format!("apps/{app}/test/goldens/macos"));
    for name in names {
        for ext in ["png", "tolerance"] {
            let file = dir.join(format!("{name}.{ext}"));
            assert!(
                file.is_file(),
                "no {}: on Linux, in apps/{app}, run `FL_GOLDEN_PLATFORM=macos flutter test \
                 --enable-impeller --update-goldens test/golden_test.dart`, then give each a tolerance",
                file.display()
            );
        }
    }
}

/// The counter's `--font` arguments: Roboto and MaterialIcons from the
/// Flutter cache, as its golden test loads them. On macOS, Material's text
/// asks for `.AppleSystemUIFont`, which the golden test there is given as
/// the same Roboto, and so is this. On Windows it asks for `Segoe UI`,
/// given the same Roboto, which the shared golden was drawn with.
fn counter_fonts() -> Vec<String> {
    let root = std::env::var("FLUTTER_ROOT").unwrap();
    let fonts = format!("{root}/bin/cache/artifacts/material_fonts");
    let mut args = vec![
        "--font".to_owned(),
        format!("Roboto={fonts}/Roboto-Regular.ttf"),
        "--font".to_owned(),
        format!("MaterialIcons={fonts}/MaterialIcons-Regular.otf"),
    ];
    if cfg!(target_os = "macos") {
        args.push("--font".to_owned());
        args.push(format!(".AppleSystemUIFont={fonts}/Roboto-Regular.ttf"));
    }
    if cfg!(windows) {
        args.push("--font".to_owned());
        args.push(format!("Segoe UI={fonts}/Roboto-Regular.ttf"));
    }
    args
}

/// Memory said to be short, once six frames are drawn (`--low-memory`):
/// the framework is told on `flutter/system` and calls the app's
/// `didHaveMemoryPressure`, the VM is told with an isolate entered, and the
/// raster thread lets go of what it can make again, once. The glyph cache
/// then holds the last frame's line and not the four sizes of pangram the
/// first frames drew; the frames after are the ones a run not told draws.
#[test]
#[ignore = "app lane: needs FLUTTER_ROOT and a Vulkan driver"]
fn an_app_is_told_when_memory_is_short() {
    let app = build_app("low_memory");
    let run = |name: &str, more: &[&str]| {
        let png = common::out_dir().join(format!("apps/low_memory_{name}.png"));
        let mut args: Vec<&std::ffi::OsStr> = vec![
            "run-app".as_ref(),
            app.as_os_str(),
            "800x600".as_ref(),
            "--frames".as_ref(),
            "12".as_ref(),
            "--times".as_ref(),
            "--png".as_ref(),
            png.as_os_str(),
        ];
        args.extend(more.iter().map(std::ffi::OsStr::new));
        let o = common::fl_dart(&args);
        assert!(o.status.success(), "{o:?}");
        let out = String::from_utf8_lossy(&o.stdout).into_owned();
        (out, std::fs::read(&png).unwrap())
    };
    let memory = |out: &str| -> String {
        out.lines()
            .find(|l| l.starts_with("memory: "))
            .unwrap_or_else(|| panic!("no memory line in {out}"))
            .to_owned()
    };
    let (quiet, untold) = run("untold", &[]);
    assert!(!quiet.contains("pressure"), "{quiet}");
    assert!(memory(&quiet).ends_with(" trims=0"), "{quiet}");

    let (out, told) = run("told", &["--low-memory", "6"]);
    assert_eq!(out.matches("pressure 1").count(), 1, "{out}");
    assert!(!out.contains("pressure 2"), "{out}");
    assert!(memory(&out).ends_with(" trims=1"), "{out}");
    assert!(told == untold, "the last frame differs once told");
}

/// `SchedulerBinding.addTimingsCallback`: the app is told of every frame it
/// drew, in order, its times in the order they came; in batches; the last
/// of them with nothing more drawn; and of none once it stops listening.
#[test]
#[ignore = "app lane: needs FLUTTER_ROOT and a Vulkan driver"]
fn an_app_is_told_its_frames_timings() {
    let app = build_app("frame_timings");
    let o = common::fl_dart(&[
        "run-app".as_ref(),
        app.as_os_str(),
        "200x100".as_ref(),
        "--png".as_ref(),
        common::NULL_DEVICE.as_ref(),
    ]);
    assert!(o.status.success(), "{o:?}");
    let out = String::from_utf8_lossy(&o.stdout);
    let told = out
        .lines()
        .find(|l| l.starts_with("timings: "))
        .unwrap_or_else(|| panic!("no timings in {out}"));
    assert!(
        told.ends_with("batched=true ordered=true numbered=true slow=true drawn=true wall=true"),
        "{told}"
    );
    assert!(out.lines().any(|l| l == "after: 0"), "{out}");
}

/// `--old-gen-mib` holds the Dart heap's old generation to that much: an
/// app that takes 256 MiB, 32 at a time, is refused part way with an
/// `OutOfMemoryError`, catches it, and draws its frame. Without the
/// option it takes them all. Nothing and zero are no limit to ask for.
///
/// The pieces are large so that the one refused leaves the heap room.
/// Taken a megabyte at a time against 32 MiB, the heap was full when the
/// error came, and on CI the VM then ended the run itself (`Out of
/// memory`, fatal) when its collector had nowhere to move an object to.
#[test]
#[ignore = "app lane: needs FLUTTER_ROOT and a Vulkan driver"]
fn the_dart_heap_is_held_to_its_limit() {
    let app = build_app("heap_limit");
    let png = common::out_dir().join("apps/heap_limit.png");
    let run = |more: &[&str]| {
        let mut args: Vec<&std::ffi::OsStr> = vec![
            "run-app".as_ref(),
            app.as_os_str(),
            "200x100".as_ref(),
            "--png".as_ref(),
            png.as_os_str(),
        ];
        args.extend(more.iter().map(std::ffi::OsStr::new));
        common::fl_dart(&args)
    };
    let o = run(&[]);
    assert!(o.status.success(), "{o:?}");
    assert!(
        String::from_utf8_lossy(&o.stdout).contains("held 256 MiB"),
        "{o:?}"
    );
    let o = run(&["--old-gen-mib", "128"]);
    assert!(o.status.success(), "{o:?}");
    assert!(
        String::from_utf8_lossy(&o.stdout).contains("out of memory before 256 MiB: true"),
        "{o:?}"
    );
    // The frame after it: the app's green, corner to corner.
    let px = read_png(&png, (200, 100));
    assert!(px.chunks_exact(4).all(|p| p == [0x2e, 0x7d, 0x32, 0xff]));
    for bad in [
        &["--old-gen-mib", "0"][..],
        &["--old-gen-mib"],
        &["--old-gen-mib", "x"],
    ] {
        assert_eq!(run(bad).status.code(), Some(64), "{bad:?}");
    }
}

/// `--times`: after the frames, the UI thread's builds, the raster
/// thread's stages and its memory, a line each. Offscreen nothing is waited
/// for, so that stage is 0; a frame is recorded, drawn and read back. The
/// warm-up frame is drawn and is no build: it is begun by no vsync. An
/// offscreen run keeps no record of what it needed, and its block is the one
/// every device takes.
#[test]
#[ignore = "app lane: needs FLUTTER_ROOT and a Vulkan driver"]
fn times_are_reported_when_asked_for() {
    let app = build_app("colored_box");
    let png = common::out_dir().join("apps/colored_box_times.png");
    let o = common::fl_dart(&[
        "run-app".as_ref(),
        app.as_os_str(),
        "800x600@2".as_ref(),
        "--times".as_ref(),
        "--png".as_ref(),
        png.as_os_str(),
    ]);
    assert!(o.status.success(), "{o:?}");
    let out = String::from_utf8_lossy(&o.stdout);
    let lines: Vec<&str> = out.lines().filter(|l| !l.starts_with("frame ")).collect();
    assert_eq!(lines.len(), 4, "{out}");
    // A box is no path worth keeping: nothing looked for, nothing kept.
    assert_eq!(
        lines[3], "fills: hits=0 misses=0 evictions=0 kept_kib=0",
        "{out}"
    );
    assert!(lines[0].starts_with("build: frames=1 median_us="), "{out}");
    assert!(lines[1].starts_with("raster: frames=2 record_us="), "{out}");
    assert!(lines[1].contains(" wait_us=0/0 draw_us="), "{out}");
    // No frame held for the raster thread, which had none to take, and
    // each scene's wait for it timed. Unless it was still drawing the
    // warm-up frame at the tick, as a slow machine building its first
    // pipelines is: 633 ms on a Windows Arm64 runner, on lavapipe. Then
    // the one frame is held, and rightly.
    let longest_draw: u64 = lines[1]
        .split_once(" draw_us=")
        .and_then(|(_, rest)| rest.split_once('/'))
        .and_then(|(_, rest)| rest.split(' ').next())
        .and_then(|max| max.parse().ok())
        .unwrap_or_else(|| panic!("{out}"));
    let a_period_us = 1_000_000 / 60;
    if longest_draw < a_period_us {
        assert!(lines[0].ends_with(" held=0"), "{out}");
    } else {
        assert!(
            lines[0].ends_with(" held=0") || lines[0].ends_with(" held=1"),
            "{out}"
        );
    }
    assert!(lines[1].contains(" queue_us="), "{out}");
    assert!(lines[2].starts_with("memory: block_mib=16 "), "{out}");
    // No run before, so no figure, and nothing made ahead of a frame.
    assert!(
        lines[2].contains(" need=new ahead_ms=- reserved_mib="),
        "{out}"
    );
    // Something was taken from the driver to draw the frame with. What
    // was given back while idle is said last, whatever it was.
    let reserved: u64 = lines[2]
        .rsplit_once(" reserved_mib=")
        .and_then(|(_, v)| v.split(' ').next()?.parse().ok())
        .unwrap_or_else(|| panic!("reserved_mib in {out}"));
    assert!(reserved > 0, "{out}");
    assert!(
        lines[2]
            .rsplit_once(" uploads_released_mib=")
            .and_then(|(_, v)| v.split(' ').next())
            .is_some_and(|v| v.parse::<u64>().is_ok()),
        "{out}"
    );
    // Memory was not said to be short: the tests' runs do not listen.
    assert!(lines[2].ends_with(" trims=0"), "{out}");
    // Without it, and without a raster thread, neither.
    let o = common::fl_dart(&["run-app".as_ref(), app.as_os_str(), "800x600@2".as_ref()]);
    assert!(
        !String::from_utf8_lossy(&o.stdout).contains("build:"),
        "{o:?}"
    );
}

/// M4 stage 2's bar (exit criterion 1): the counter app, unmodified, counts
/// three taps given as a script of input events, and its frame once the
/// last tap's ripple has run out matches flutter_tester's after the same
/// three taps. Every frame on the way is drawn; the last is compared.
#[test]
#[ignore = "app lane: needs FLUTTER_ROOT and a Vulkan driver"]
fn counter_counts_three_scripted_taps() {
    require_macos_goldens("counter", &["counter", "counter_tapped"]);
    let fonts = counter_fonts();
    let app = build_app("counter");
    let taps = repo().join("apps/counter/test/taps.txt");
    let png = common::out_dir().join("apps/counter_tapped.png");
    let _ = std::fs::remove_file(&png);
    let mut args: Vec<&std::ffi::OsStr> =
        vec!["run-app".as_ref(), app.as_os_str(), "1200x900@3".as_ref()];
    args.extend(fonts.iter().map(AsRef::<std::ffi::OsStr>::as_ref));
    args.extend::<[&std::ffi::OsStr; 4]>([
        "--input".as_ref(),
        taps.as_os_str(),
        "--png".as_ref(),
        png.as_os_str(),
    ]);
    let o = common::fl_dart(&args);
    assert!(o.status.success(), "{o:?}");
    // The first frame, and each tap's: the count laid out anew, then the
    // ripple's frames.
    let out = String::from_utf8_lossy(&o.stdout);
    let frames = out.lines().filter(|l| l.starts_with("frame ")).count();
    assert!(frames > 3, "{frames} frames: {out}");
    // Each tap asked for a frame, and none of its events was dropped.
    let input = out.lines().find_map(|l| l.strip_prefix("input: "));
    let input = input.unwrap_or_else(|| panic!("no input line: {out}"));
    assert!(input.starts_with("frames=3 latency_us_max="), "{input}");
    assert!(input.ends_with(" dropped=0"), "{input}");
    compare_with_golden_named("counter", "counter_tapped", &png, (1200, 900));
}

/// M3 stage 5's bar (exit criterion 2): text drawn every way a paragraph
/// paints, against flutter_tester's golden with Impeller. Roboto and
/// MaterialIcons from the Flutter cache in both engines.
#[test]
#[ignore = "app lane: needs FLUTTER_ROOT and a Vulkan driver"]
fn text_matches_its_golden() {
    matches_golden_at("text", (1600, 1200), 2);
}

/// A golden compares only fonts it names (brief M3 §15): no glyph of the
/// text program comes from a system fallback face.
#[test]
#[ignore = "app lane: needs FLUTTER_ROOT"]
fn text_draws_no_fallback_glyph() {
    let app = build_app("text");
    let o = common::fl_dart(&[
        "run-app".as_ref(),
        app.as_os_str(),
        "1600x1200@2".as_ref(),
        "--frames".as_ref(),
        "1".as_ref(),
    ]);
    assert!(o.status.success(), "{o:?}");
    let err = String::from_utf8_lossy(&o.stderr);
    assert!(!err.contains("fallback font"), "{err}");
}

/// Natives no app reaches yet, and the M3 stage whose programs will.
const NOT_YET: &[(&str, &str)] = &[
    // Called only by an assert in Paint.shader's setter, and the apps here
    // are built for release.
    (
        "ReusableFragmentShader::ValidateSamplers",
        "a debug build of an app with a fragment shader",
    ),
];

/// Exit criterion 5: every native fl-ui implements is called by one of the
/// apps here. `--natives` lists what a run resolved, and the VM resolves a
/// native the first time Dart calls it. A native added to the table that no
/// app reaches fails this until an app does.
#[test]
#[ignore = "app lane: needs FLUTTER_ROOT"]
fn every_native_is_called_by_an_app() {
    let runs: [(&str, &[&str]); 27] = [
        ("colored_box", &[]),
        ("shapes", &["--frames", "1"]),
        ("material", &[]),
        ("natives", &["--frames", "1"]),
        ("frame_order", &[]),
        ("messages", &["--message", "fl/echo=x"]),
        ("ticker", &["--frames", "5"]),
        ("assets", &[]),
        ("counter", &["--frames", "1"]),
        ("images", &[]),
        ("shadows", &["--frames", "1"]),
        ("metrics", &["--frames", "1"]),
        ("text", &["--frames", "1"]),
        ("gif", &["--frames", "1"]),
        ("gradients", &["1600x1200@2", "--frames", "1"]),
        ("color_filters", &["1600x1200@2", "--frames", "1"]),
        ("image_filters", &["1600x1200@2", "--frames", "1"]),
        ("masks_and_meshes", &["1600x1200@2", "--frames", "1"]),
        ("path_ops", &["1600x1200@2", "--frames", "1"]),
        ("textures", &["1600x1200@2", "--frames", "1"]),
        ("fragment_shader", &["1600x1200@2", "--frames", "1"]),
        ("fragment_images", &["1600x1200@2", "--frames", "1"]),
        ("fragment_wide", &["1600x1200@2", "--frames", "1"]),
        ("to_image", &["1600x1200@2", "--frames", "1"]),
        (
            "to_byte_data",
            &["64x64", "--frames", "1", "--png", common::NULL_DEVICE],
        ),
        ("shader_filters", &["1600x1200@2", "--frames", "1"]),
        ("matrix_filters", &["1600x1200@2", "--frames", "1"]),
    ];
    let mut called = std::collections::BTreeSet::new();
    for (name, opts) in runs {
        let app = build_app(name);
        let mut args: Vec<&std::ffi::OsStr> = vec!["run-app".as_ref(), app.as_os_str()];
        args.extend(opts.iter().map(std::ffi::OsStr::new));
        args.push("--natives".as_ref());
        let o = common::fl_dart(&args);
        assert!(o.status.success(), "{name}: {o:?}");
        let out = String::from_utf8_lossy(&o.stdout);
        let line = out
            .lines()
            .find_map(|l| l.strip_prefix("natives: "))
            .unwrap_or_else(|| panic!("{name}: no natives line"));
        called.extend(line.split(',').map(str::to_owned));
    }
    let missing: Vec<&str> = fl_ui::NATIVES
        .iter()
        .map(|s| s.name)
        .filter(|n| !called.contains(*n))
        .collect();
    // Exactly the stubs no app reaches yet, each with the stage whose apps
    // will. Both ways: a stage that starts reaching one takes it off.
    let not_yet: Vec<&str> = NOT_YET.iter().map(|(n, _)| *n).collect();
    assert_eq!(missing, not_yet, "natives no app calls, against NOT_YET");
}

/// Its scene: the root transform, Scaffold's two offsets, the background
/// and the card in one picture. Then the frame the framework schedules after
/// the first, the same layers reused through `addRetained`.
#[test]
#[ignore = "app lane: needs FLUTTER_ROOT"]
fn material_records_the_expected_scene() {
    let app = build_app("material");
    let o = common::fl_dart(&[
        "run-app".as_ref(),
        app.as_os_str(),
        "800x600@2".as_ref(),
        "--ops".as_ref(),
    ]);
    assert!(o.status.success(), "{o:?}");
    // Not a `\` continuation: that would drop the first line's indent.
    let frame = "  PushTransform
    PushOffset
      PushOffset
        AddPicture
          RRect
          Path
          Save
          Translate
          Restore
      Pop
    Pop
  Pop
";
    assert_eq!(
        String::from_utf8_lossy(&o.stdout),
        with_page_shadow(&format!(
            "frame 1: view 0 800x600 layers=3 pictures=1 draws=5\n{frame}\
             frame 2: view 0 800x600 layers=3 pictures=1 draws=5\n{frame}"
        ))
    );
}

/// `apps/<name>`'s first frame at 800x600, DPR 2, against
/// `apps/<name>/test/goldens/<name>.png` and the tolerance beside it.
fn matches_golden(name: &str) {
    matches_golden_at(name, (800, 600), 2);
}

/// As [`matches_golden`], at another size and DPR: an app that draws
/// shadows renders at DPR 3, flutter_tester's engine DPR, so the shadow and
/// the view agree in both engines.
fn matches_golden_at(name: &str, size: (u32, u32), dpr: u32) {
    matches_golden_with(name, size, dpr, &[]);
}

/// As [`matches_golden_at`], with more `run-app` options.
fn matches_golden_with(name: &str, (w, h): (u32, u32), dpr: u32, extra: &[&std::ffi::OsStr]) {
    let app = build_app(name);
    let view = format!("{w}x{h}@{dpr}");
    let png = common::out_dir().join(format!("apps/{name}.png"));
    let _ = std::fs::remove_file(&png);
    let mut args: Vec<&std::ffi::OsStr> = vec![
        "run-app".as_ref(),
        app.as_os_str(),
        view.as_ref(),
        "--png".as_ref(),
        png.as_os_str(),
        "--frames".as_ref(),
        "1".as_ref(),
    ];
    args.extend_from_slice(extra);
    let o = common::fl_dart(&args);
    assert!(o.status.success(), "{o:?}");
    compare_with_golden(name, &png, (w, h));
}

/// `png`, a `w`x`h` frame of `apps/<name>`, against its golden and the
/// tolerance beside it; the diff written beside `png`.
fn compare_with_golden(name: &str, png: &std::path::Path, size: (u32, u32)) {
    compare_with_golden_named(name, name, png, size);
}

/// `apps/<app>`'s golden file `name.ext`. On macOS, `goldens/macos/`'s
/// where it has one: a golden with macOS's conventions (the app's golden
/// test with FL_GOLDEN_PLATFORM=macos), or a tolerance for KosmicKrisp
/// against the shared golden.
fn golden_file(app: &str, name: &str, ext: &str) -> PathBuf {
    let shared = repo().join(format!("apps/{app}/test/goldens"));
    let mac = shared.join("macos").join(format!("{name}.{ext}"));
    if cfg!(target_os = "macos") && mac.is_file() {
        mac
    } else {
        shared.join(format!("{name}.{ext}"))
    }
}

/// The limit `key` in a golden's tolerance file, `text`, named `name`.
fn tolerance_limit(text: &str, name: &str, key: &str) -> f64 {
    text.lines()
        .filter(|l| !l.starts_with('#'))
        .find_map(|l| l.strip_prefix(key)?.strip_prefix(' ')?.trim().parse().ok())
        .unwrap_or_else(|| panic!("{name}.tolerance: no {key}"))
}

/// As [`compare_with_golden`], against `apps/<app>`'s golden `name`: an
/// app with more than one.
fn compare_with_golden_named(app: &str, name: &str, png: &std::path::Path, (w, h): (u32, u32)) {
    let ours = read_png(png, (w, h));
    let theirs = read_png(&golden_file(app, name, "png"), (w, h));
    let tolerance = std::fs::read_to_string(golden_file(app, name, "tolerance")).unwrap();
    let limit = |key: &str| tolerance_limit(&tolerance, name, key);
    let (mut differ, mut over_32) = (0usize, 0usize);
    // Beside the frame, for the artifact: the golden faded to a tenth, and
    // in red, as bright as the difference, every pixel that differs.
    let mut diff = Vec::with_capacity(ours.len());
    for (a, b) in ours.chunks_exact(4).zip(theirs.chunks_exact(4)) {
        let d = a
            .iter()
            .zip(b)
            .map(|(x, y)| x.abs_diff(*y))
            .max()
            .unwrap_or(0);
        differ += usize::from(d > 0);
        over_32 += usize::from(d > 32);
        if d > 0 {
            let fade = 255 - d.saturating_mul(2);
            diff.extend([255, fade, fade, 255]);
        } else {
            diff.extend(b[..3].iter().map(|c| 230 + c / 10));
            diff.push(255);
        }
    }
    let diff_png = png.with_file_name(format!("{name}-diff.png"));
    write_png(&diff_png, (w, h), &diff);
    let pct = |n: usize| 100.0 * n as f64 / (f64::from(w * h));
    let report = format!(
        "{:.3}% differ (limit {}), {:.3}% by more than 32 (limit {}); frame at {}, diff at {}",
        pct(differ),
        limit("differ"),
        pct(over_32),
        limit("differ_over_32"),
        png.display(),
        diff_png.display()
    );
    assert!(pct(differ) <= limit("differ"), "{name}: {report}");
    assert!(pct(over_32) <= limit("differ_over_32"), "{name}: {report}");
    println!("{name}: {report}");
}

/// flutter_scene's scenes, drawn through Flutter GPU, against flutter_tester's
/// golden with Impeller and Flutter GPU: physically based materials under
/// the default image-based light, fully prefiltered, a directional and a
/// spot light's shadows, fog, point and spot lights, a roughness ramp,
/// instancing with a color each, bloom, and a fence of thin bars under
/// MSAA, FXAA and SMAA. flutter_scene comes from pub.dev at a pinned
/// version. The app asks for one frame; fl-engine draws it again once the
/// device has finished the scenes' commands, which a frame drawn before
/// then shows as they were (#133), so the last frame is the one compared:
/// cell by cell, so a wrong draw in one cell is not lost in the others and
/// a cell that drew nothing on both engines does not pass, then as a whole.
#[test]
#[ignore = "app lane: needs FLUTTER_ROOT and a Vulkan driver"]
fn flutter_scene_scenes_match_their_golden() {
    // apps/scenes' grid: 4x3 cells of 300x300, on a ground of 0x202428.
    const CELL: usize = 300;
    const COLUMNS: usize = 4;
    const ROWS: usize = 3;
    const GROUND: [u8; 4] = [0x20, 0x24, 0x28, 0xff];
    let (w, h) = (CELL * COLUMNS, CELL * ROWS);
    let size = (w as u32, h as u32);
    let app = build_app("scenes");
    let png = common::out_dir().join("apps/scenes.png");
    let _ = std::fs::remove_file(&png);
    let view = format!("{w}x{h}@1");
    let o = common::fl_dart(&[
        "run-app".as_ref(),
        app.as_os_str(),
        view.as_ref(),
        "--png".as_ref(),
        png.as_os_str(),
    ]);
    assert!(o.status.success(), "{o:?}");

    // Each cell against its group's limits, `<group>_differ`, `_differ_over_8`
    // and `_differ_over_32`, and as much of it drawn on both engines as
    // `<group>_drawn` asks: `bloom_cell` for the bloom cell, `fence_cell`
    // for the three anti-aliased fences, `cell` for the rest. Every cell is
    // reported, and the whole frame compared, before any fails.
    let tolerance = std::fs::read_to_string(golden_file("scenes", "scenes", "tolerance")).unwrap();
    let limit = |key: &str| tolerance_limit(&tolerance, "scenes", key);
    let ours = read_png(&png, size);
    let theirs = read_png(&golden_file("scenes", "scenes", "png"), size);
    let pct = |n: usize| 100.0 * n as f64 / (CELL * CELL) as f64;
    let mut failed = Vec::new();
    for cell in 0..COLUMNS * ROWS {
        let (x0, y0) = ((cell % COLUMNS) * CELL, (cell / COLUMNS) * CELL);
        let (mut differ, mut over_8, mut over_32) = (0usize, 0usize, 0usize);
        let (mut drawn_ours, mut drawn_theirs) = (0usize, 0usize);
        for y in y0..y0 + CELL {
            for x in x0..x0 + CELL {
                let i = (y * w + x) * 4;
                let (a, b) = (&ours[i..i + 4], &theirs[i..i + 4]);
                let d = a
                    .iter()
                    .zip(b)
                    .map(|(p, q)| p.abs_diff(*q))
                    .max()
                    .unwrap_or(0);
                differ += usize::from(d > 0);
                over_8 += usize::from(d > 8);
                over_32 += usize::from(d > 32);
                drawn_ours += usize::from(a != GROUND);
                drawn_theirs += usize::from(b != GROUND);
            }
        }
        let group = match cell {
            8 => "bloom_cell",
            9..=11 => "fence_cell",
            _ => "cell",
        };
        let checks = [
            ("differ", pct(differ), true),
            ("differ_over_8", pct(over_8), true),
            ("differ_over_32", pct(over_32), true),
            ("drawn", pct(drawn_ours.min(drawn_theirs)), false),
        ];
        let report = format!(
            "cell {cell}: {:.3}% differ, {:.3}% by more than 8, {:.3}% by more than 32, {:.1}% drawn",
            pct(differ),
            pct(over_8),
            pct(over_32),
            pct(drawn_ours.min(drawn_theirs))
        );
        println!("scenes {report}");
        for (key, value, at_most) in checks {
            let key = format!("{group}_{key}");
            let l = limit(&key);
            if (at_most && value > l) || (!at_most && value < l) {
                failed.push(format!("{report}: {key} {value:.3} against {l}"));
            }
        }
    }
    compare_with_golden("scenes", &png, size);
    assert!(failed.is_empty(), "scenes:\n{}", failed.join("\n"));
}

/// dart:ui's gradients, every kind, tile mode and matrix, and image
/// shaders by their matrix, against the stock engine's.
#[test]
#[ignore = "app lane: needs FLUTTER_ROOT and a Vulkan driver"]
fn gradients_matches_its_golden() {
    matches_golden_at("gradients", (1600, 1200), 2);
}

/// dart:ui's color filters, each kind on a paint, an image, text and
/// saveLayer, and as a layer, against the stock engine's.
#[test]
#[ignore = "app lane: needs FLUTTER_ROOT and a Vulkan driver"]
fn color_filters_matches_its_golden() {
    matches_golden_at("color_filters", (1600, 1200), 2);
}

/// dart:ui's image filters, each on a paint, through saveLayer, as a layer
/// and on a backdrop, against the stock engine's.
#[test]
#[ignore = "app lane: needs FLUTTER_ROOT and a Vulkan driver"]
fn image_filters_matches_its_golden() {
    matches_golden_at("image_filters", (1600, 1200), 2);
}

/// Glyphs and sprites of one call that overlap, in four advanced blend modes,
/// against the stock engine's: they lost parts where a later one was
/// transparent (emblema #504).
#[test]
#[ignore = "app lane: needs FLUTTER_ROOT and a Vulkan driver"]
fn advanced_pieces_matches_its_golden() {
    matches_golden_at("advanced_pieces", (1600, 800), 2);
}

/// dart:ui's shader masks and drawVertices, against the stock engine's.
#[test]
#[ignore = "app lane: needs FLUTTER_ROOT and a Vulkan driver"]
fn masks_and_meshes_matches_its_golden() {
    matches_golden_at("masks_and_meshes", (1600, 1200), 2);
}

/// `Path.combine`'s five operations on curves, lines and a self-crossing
/// even-odd star, filled; and Wonderous's cutout as a clip. Against the
/// stock engine's frame, whose operations are Skia's exact PathOps; here
/// the paths are flattened first.
#[test]
#[ignore = "app lane: needs FLUTTER_ROOT"]
fn path_ops_matches_its_golden() {
    matches_golden_at("path_ops", (1600, 1200), 2);
}

/// A `Texture` widget over a pixel-buffer texture registered through
/// Flutter's desktop C API, looked up in the process as a plugin's library
/// resolves it: nearest sampling scaled up, and linear sampling turned,
/// faded and clipped. Against the stock engine's frame with the producer's
/// pattern as an image in its place.
#[test]
#[ignore = "app lane: needs FLUTTER_ROOT"]
fn textures_matches_its_golden() {
    matches_golden_at("textures", (1600, 1200), 2);
}

/// The same texture as a dma-buf (`FL_TEXTURE=dmabuf`): a GPU surface of
/// fl-engine's type 4, which a Vulkan device of the producer's own draws
/// and exports, with a margin past the visible 64 by 64 that must not be
/// drawn. Against the same golden: the pixels are the same.
#[test]
#[ignore = "app lane: needs FLUTTER_ROOT"]
fn a_dma_buf_texture_matches_the_textures_golden() {
    let app = build_app("textures");
    let png = common::out_dir().join("apps/textures-dmabuf.png");
    let _ = std::fs::remove_file(&png);
    let o = common::fl_dart_cmd()
        .env("FL_TEXTURE", "dmabuf")
        .args([
            "run-app".as_ref(),
            app.as_os_str(),
            "1600x1200@2".as_ref(),
            "--png".as_ref(),
            png.as_os_str(),
            "--frames".as_ref(),
            "1".as_ref(),
        ])
        .output()
        .unwrap();
    common::assert_natives_resolved(&o);
    assert!(o.status.success(), "{o:?}");
    if no_dma_buf_producer(&o) {
        return;
    }
    compare_with_golden_named("textures", "textures", &png, (1600, 1200));
}

/// The producer marks a new frame available once the app is idle: the raster
/// thread draws the last scene again with it, a frame the app never built.
/// The square's first cell goes from the pattern's first color to the one
/// its next phase puts there. As a pixel buffer, and as a dma-buf handed
/// over in the producer's other buffer.
#[test]
#[ignore = "app lane: needs FLUTTER_ROOT"]
fn a_texture_frame_marked_available_is_drawn() {
    a_texture_frame_is_drawn_from(None);
}

#[test]
#[ignore = "app lane: needs FLUTTER_ROOT"]
fn a_dma_buf_frame_marked_available_is_drawn() {
    a_texture_frame_is_drawn_from(Some("dmabuf"));
}

/// Whether the textures app ran without its dma-buf producer, said as a
/// skip: a device that exports no dma-buf has none to make. CI's lavapipe
/// (Mesa 25.2) is one, as the scanout tests' note in ci.yml says; 26.2
/// exports, and a developer's driver does.
fn no_dma_buf_producer(o: &std::process::Output) -> bool {
    let out = String::from_utf8_lossy(&o.stdout);
    if out.contains("producer true") {
        return false;
    }
    assert!(out.contains("producer false"), "{out}");
    let why = String::from_utf8_lossy(&o.stderr);
    let why = why
        .lines()
        .find(|l| l.contains("no dma-buf test producer"))
        .unwrap_or("no reason given");
    eprintln!("skipping: {why}");
    true
}

fn a_texture_frame_is_drawn_from(kind: Option<&str>) {
    let app = build_app("textures");
    let dir = common::out_dir().join(format!(
        "apps/textures-frames{}",
        kind.map_or(String::new(), |k| format!("-{k}"))
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let mut c = common::fl_dart_cmd();
    if let Some(k) = kind {
        c.env("FL_TEXTURE", k);
    }
    let o = c
        .args([
            "run-app".as_ref(),
            app.as_os_str(),
            "1600x1200@2".as_ref(),
            "--frames-dir".as_ref(),
            dir.as_os_str(),
        ])
        .output()
        .unwrap();
    common::assert_natives_resolved(&o);
    assert!(o.status.success(), "{o:?}");
    if kind.is_some() && no_dma_buf_producer(&o) {
        return;
    }
    let out = String::from_utf8_lossy(&o.stdout);
    assert!(out.contains("next true"), "{out}");
    let mut frames: Vec<_> = std::fs::read_dir(&dir)
        .unwrap()
        .map(|e| e.unwrap().path())
        .collect();
    frames.sort();
    let (first, last) = (frames.first().unwrap(), frames.last().unwrap());
    // The square's first cell: logical (40..104, 40..104), physical twice.
    let at = |png: &std::path::Path| {
        let px = read_png(png, (1600, 1200));
        let i = (140 * 1600 + 140) * 4;
        [px[i], px[i + 1], px[i + 2], px[i + 3]]
    };
    assert_eq!(at(first), [229, 57, 53, 255], "phase 0's first color");
    assert_eq!(
        at(last),
        [0, 172, 193, 255],
        "phase 1's, in {}",
        last.display()
    );
}

/// The fifteen advanced blend modes, each on a solid paint, a gradient's
/// rounded rectangle and a layer, over a destination partly translucent.
/// No device here blends them in its blend unit (lavapipe's is left unused
/// since emblema 0.4.2), so this is the in-shader path every board draws.
#[test]
#[ignore = "app lane: needs FLUTTER_ROOT"]
fn blend_modes_matches_its_golden() {
    matches_golden_at("blend_modes", (1600, 1200), 2);
}

/// Animated GIF and WebP (exit criterion 4): each animation's frame and
/// repetition counts and every frame's size and duration, the first again
/// after the last, as the stock engine gives them (test/report.txt, from
/// flutter_tester).
#[test]
#[ignore = "app lane: needs FLUTTER_ROOT"]
fn gif_frames_match_the_stock_engine() {
    let app = build_app("gif");
    let o = common::fl_dart(&[
        "run-app".as_ref(),
        app.as_os_str(),
        "400x300".as_ref(),
        "--frames".as_ref(),
        "1".as_ref(),
    ]);
    assert!(o.status.success(), "{o:?}");
    let out = String::from_utf8_lossy(&o.stdout);
    let report: String = out
        .lines()
        .take_while(|l| !l.starts_with("frame "))
        .map(|l| format!("{l}\n"))
        .collect();
    let expected = std::fs::read_to_string(repo().join("apps/gif/test/report.txt")).unwrap();
    assert_eq!(report, expected);
}

/// Every frame of each animation, each disposal applied, against the
/// stock engine's, in the first frame the steps animation shows in: when
/// `Image.asset` finishes loading depends on the machine, and its first
/// frame, red for 100 ms, is the one both engines are held to.
#[test]
#[ignore = "app lane: needs FLUTTER_ROOT and a Vulkan driver"]
fn gif_matches_its_golden() {
    let app = build_app("gif");
    let dir = common::out_dir().join("apps/gif-first");
    let _ = std::fs::remove_dir_all(&dir);
    let o = common::fl_dart(&[
        "run-app".as_ref(),
        app.as_os_str(),
        "400x300".as_ref(),
        "--frames".as_ref(),
        "8".as_ref(),
        "--frames-dir".as_ref(),
        dir.as_os_str(),
    ]);
    assert!(o.status.success(), "{o:?}");
    let first = (1..=8)
        .map(|i| dir.join(format!("frame-{i:04}.png")))
        .find(|f| {
            let px = read_png(f, (400, 300));
            let at = (30 * 400 + 360) * 4;
            px[at..at + 4] != [128, 128, 128, 255]
        })
        .unwrap_or_else(|| panic!("the steps never showed in 8 frames"));
    let png = common::out_dir().join("apps/gif.png");
    std::fs::copy(&first, &png).unwrap();
    compare_with_golden("gif", &png, (400, 300));
}

/// The steps animation, red 100 ms, green 200, blue 150, as `Image.asset`
/// shows it: loaded after the first frame, then the framework asks for a
/// frame when the next is due, so the color changes in order, each after
/// its frame's duration, to within a few vsync periods.
///
/// The steps are timed from the animation's second loop on. lavapipe
/// compiles a shader at its first draw, and two are first drawn in the
/// first loop: the sheet's images are read plainly and the steps from
/// their mip chain, each by a shader of its own. On the Windows Arm64
/// runner those are 1.0 s and 0.4 s of frames, in every run: its Mesa
/// keeps no compiled shader from one run to the next. Where Mesa does, a
/// run before the timed one fills its cache (m3-status.md, first-use
/// compiles).
#[test]
#[ignore = "app lane: needs FLUTTER_ROOT and a Vulkan driver"]
fn gif_advances_at_its_durations() {
    let app = build_app("gif");
    let dir = common::out_dir().join("apps/gif-frames");
    let run = || {
        let _ = std::fs::remove_dir_all(&dir);
        let o = common::fl_dart(&[
            "run-app".as_ref(),
            app.as_os_str(),
            "400x300".as_ref(),
            "--frames".as_ref(),
            "16".as_ref(),
            "--frames-dir".as_ref(),
            dir.as_os_str(),
        ]);
        assert!(o.status.success(), "{o:?}");
        o
    };
    run();
    let o = run();
    let out = String::from_utf8_lossy(&o.stdout);
    let (_, vsync) = out.rsplit_once("vsync: ").unwrap_or((&out, ""));
    let (n, gaps) = vsync
        .trim()
        .strip_prefix("frames=")
        .and_then(|r| r.split_once(" interval_us="))
        .unwrap_or_else(|| panic!("not a vsync line: {vsync:?}"));
    // The warm-up frame, then 15 at vsync.
    assert_eq!(n, "15", "{vsync}");
    let gaps: Vec<i64> = gaps.split(',').map(|g| g.parse().unwrap()).collect();
    // Each vsync frame's time from the first, and the steps' color in it.
    let mut t = 0;
    let mut seen: Vec<(i64, usize)> = Vec::new();
    for i in 1..16 {
        if i > 1 {
            t += gaps[i - 2];
        }
        let px = read_png(&dir.join(format!("frame-{:04}.png", i + 1)), (400, 300));
        let at = (30 * 400 + 360) * 4;
        let step = match px[at..at + 4] {
            // Not loaded yet: the first frame, and the next few.
            [128, 128, 128, 255] if seen.is_empty() => continue,
            [255, 0, 0, 255] => 0,
            [0, 255, 0, 255] => 1,
            [0, 0, 255, 255] => 2,
            ref p => panic!("frame {}: the steps are {p:?}", i + 1),
        };
        if seen.last().is_none_or(|(_, s)| *s != step) {
            seen.push((t, step));
        }
    }
    let durations_us = [100_000, 200_000, 150_000];
    // One loop, its first draws in it, and each step timed once after it.
    assert!(
        seen.len() > 2 * durations_us.len(),
        "too few steps in 16 frames: {seen:?} ({vsync})"
    );
    for (i, pair) in seen.windows(2).enumerate() {
        let ((t0, a), (t1, b)) = (pair[0], pair[1]);
        assert_eq!(b, (a + 1) % 3, "out of order: {seen:?}");
        if i < durations_us.len() {
            continue;
        }
        let (shown, due) = (t1 - t0, durations_us[a]);
        // Never early; late by the vsync it waits for, and a little.
        assert!(
            shown >= due - 2_000 && shown <= due + 3 * PERIOD_US as i64 + 10_000,
            "step {a} shown {shown} us, due {due}: {seen:?} ({vsync})"
        );
    }
}

/// The engine's frame sequence, from dart:ui with no framework: each frame
/// asked for by `scheduleFrame`, begun at vsync, its begin microtasks run
/// before `onDrawFrame`, its draw microtasks before the next vsync
/// (`Animator::BeginFrame`, `Window::BeginFrame`).
///
/// A frame asked for during the one before begins on the very next tick.
/// The ticks are a real clock's: on a machine too busy to reach
/// `scheduleFrame` within a period of the frame's tick, the next frame
/// begins a tick late, and that is not the engine's delay (#185). The run
/// is tried up to three times and one with no tick missed is enough; a
/// late run is said on standard error. An engine that held every frame a
/// tick would miss in all three. The order, and that each gap is a whole
/// number of periods, are checked on every run.
#[test]
#[ignore = "app lane: needs FLUTTER_ROOT"]
fn frame_order_follows_the_engines_sequence() {
    let app = build_app("frame_order");
    let mut want = String::new();
    for n in 1..=3 {
        want += &format!(
            "begin {n}\nmicrotask after begin {n}\ndraw {n}\n\
             frame {n}: view 0 200x100 layers=0 pictures=0 draws=0\n\
             microtask after draw {n}\n"
        );
    }
    let mut late = Vec::new();
    for _ in 0..3 {
        let o = common::fl_dart(&["run-app".as_ref(), app.as_os_str(), "200x100".as_ref()]);
        assert!(o.status.success(), "{o:?}");
        let out = String::from_utf8_lossy(&o.stdout);
        let (frames, vsync) = out.rsplit_once("vsync: ").unwrap_or((&out, ""));
        assert_eq!(frames, want);
        // Whole periods on every run, whatever the load.
        let ticks: Vec<u64> = intervals(vsync, 3).into_iter().map(periods).collect();
        if ticks.iter().all(|n| *n == 1) {
            return;
        }
        eprintln!("frame_order: a tick missed, {}", vsync.trim());
        late.push(vsync.trim().to_owned());
    }
    panic!("a tick missed in each of three runs: {late:?}");
}

/// Messages the engine sends the framework (brief M4 §3, stage 1): each is
/// dispatched in the order sent, after `main`, and answered once: with the
/// framework's bytes, with none, with null; when a listener is set later
/// for a message its channel kept; with null as `ChannelBuffers` drops one
/// for a newer one; and with null when the loop ends first.
/// As on the stock engine: each is the app's `PlatformDispatcher.onError`'s,
/// said if that leaves it, and the app goes on. A run with no display, which
/// is a test's, fails at its end.
#[test]
#[ignore = "app lane: needs FLUTTER_ROOT"]
fn an_exception_left_uncaught_does_not_end_the_app() {
    let app = build_app("uncaught");
    let o = common::fl_dart(&[
        "run-app".as_ref(),
        app.as_os_str(),
        "64x64".as_ref(),
        "--frames".as_ref(),
        "20".as_ref(),
        "--message".as_ref(),
        "fl/throws=x".as_ref(),
    ]);
    let (out, err) = (
        String::from_utf8_lossy(&o.stdout),
        String::from_utf8_lossy(&o.stderr),
    );
    assert!(out.contains("\nframe 20: "), "{out}\n{err}");
    for said in [
        "in a plugin",
        "in main",
        "in a message",
        "in a frame",
        "in a microtask of a frame",
        "in a timer",
        "in a reply",
        "not handled",
        "twice",
    ] {
        let said = format!("fl-shell: unhandled exception: Bad state: {said}\n#0 ");
        assert_eq!(err.matches(&said).count(), 1, "{said}: {err}");
    }
    assert!(!err.contains("Bad state: handled"), "{err}");
    assert!(
        err.contains("PlatformDispatcher.onError: unhandled exception: onError itself"),
        "{err}"
    );
    assert!(
        out.contains("onError: Bad state: handled StateError true\n"),
        "{out}"
    );
    assert!(out.contains("onError: Bad state: not handled StateError true\n"));
    // What was queued after one that threw is run, when it would have been.
    for said in [
        "microtask after it, drawn: 1\n",
        "microtask after the timer's, frame 3\n",
    ] {
        assert_eq!(out.matches(said).count(), 1, "{said}: {out}");
    }
    assert_eq!(out.matches("microtask of onError\n").count(), 2, "{out}");
    assert_eq!(o.status.code(), Some(255), "{o:?}");
    assert!(err.contains(": 9 exception(s) left uncaught"), "{err}");

    // One that throws in every frame and renders none is not run for ever.
    let o = common::fl_dart(&[
        "run-app".as_ref(),
        app.as_os_str(),
        "32x32".as_ref(),
        "--frames".as_ref(),
        "3".as_ref(),
    ]);
    let err = String::from_utf8_lossy(&o.stderr);
    assert_eq!(o.status.code(), Some(255), "{o:?}");
    assert_eq!(
        err.matches("Bad state: in every frame").count(),
        99,
        "{err}"
    );
}

/// Cleaning the VM up waits for its worker threads: for what one is writing,
/// but not for long, as one looking up a name with no network, or here opening
/// a pipe no one writes to, would hold the exit.
#[cfg(unix)]
#[test]
#[ignore = "app lane: needs FLUTTER_ROOT"]
fn an_app_s_end_waits_for_a_write_and_not_for_a_thread_that_does_not_return() {
    let app = build_app("blocked_worker");
    let dir = std::env::temp_dir().join(format!("fl-dart-blocked-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir(&dir).unwrap();
    let pipe = |name: &str| {
        let path = dir.join(name);
        let name = std::ffi::CString::new(path.to_str().unwrap()).unwrap();
        // SAFETY: a C string, live for the call.
        assert_eq!(unsafe { libc::mkfifo(name.as_ptr(), 0o600) }, 0);
        path
    };
    let run = |name: &str, file: &Path| {
        let mut run = common::fl_dart_cmd()
            .arg("run-app")
            .arg(&app)
            .args(["64x64", "--frames", "10"])
            .env(name, file)
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        let until = std::time::Instant::now() + std::time::Duration::from_secs(60);
        let ended = loop {
            match run.try_wait().unwrap() {
                Some(status) => break Some(status),
                None if std::time::Instant::now() > until => break None,
                None => std::thread::sleep(std::time::Duration::from_millis(20)),
            }
        };
        let _ = run.kill();
        let o = run.wait_with_output().unwrap();
        let said = String::from_utf8_lossy(&o.stderr).into_owned();
        (ended.and_then(|s| s.code()), said)
    };

    let (blocked, said) = run("BLOCKED_WORKER", &pipe("blocked"));
    // Read slowly, so that the app is past its last frame before the end of
    // it: 4 MiB in half a second at the least.
    let writing = pipe("writing");
    let reader = std::thread::spawn({
        let writing = writing.clone();
        move || {
            use std::io::Read;
            let mut from = std::fs::File::open(writing).unwrap();
            let (mut part, mut length, mut slept) = (vec![0; 1 << 16], 0, 0);
            loop {
                match from.read(&mut part).unwrap() {
                    0 => break length,
                    n => length += n,
                }
                // By how much came, not by the read: a pipe holds 8 KiB and
                // not 64 where the user has many open.
                if length - slept >= 1 << 16 {
                    slept = length;
                    std::thread::sleep(std::time::Duration::from_millis(8));
                }
            }
        }
    });
    let (wrote, nothing) = run("WRITING_WORKER", &writing);
    let length = reader.join().unwrap();
    let _ = std::fs::remove_dir_all(&dir);
    assert_eq!(blocked, Some(0), "{said}");
    assert!(said.contains("did not return in 2 s"), "{said}");
    assert_eq!((wrote, length), (Some(0), 4 << 20), "{nothing}");
    assert!(!nothing.contains("did not return"), "{nothing}");
}

#[test]
#[ignore = "app lane: needs FLUTTER_ROOT"]
fn messages_are_answered_every_way() {
    let app = build_app("messages");
    let mut args: Vec<&std::ffi::OsStr> =
        vec!["run-app".as_ref(), app.as_os_str(), "200x100".as_ref()];
    for m in [
        "fl/echo=h\u{e9}llo \u{1f600}",
        "fl/echo",
        "fl/echo=",
        "fl/empty=x",
        "fl/null=x",
        "fl/twice=x",
        "fl/late=a",
        "fl/never=n",
        "fl/nobody=1",
        "fl/nobody=2",
        "fl/echo=last",
    ] {
        args.push("--message".as_ref());
        args.push(m.as_ref());
    }
    let o = common::fl_dart(&args);
    assert!(o.status.success(), "{o:?}");
    let out = String::from_utf8_lossy(&o.stdout);
    // Without ChannelBuffers' own report of the message it dropped, which
    // only a build with asserts prints.
    let lines: Vec<&str> = out
        .lines()
        .filter(|l| l.starts_with("fl/") || l.starts_with("response ") || l.starts_with("frame "))
        .collect();
    let want = [
        "fl/echo: \"h\u{e9}llo \u{1f600}\"",
        "response fl/echo: \"h\u{e9}llo \u{1f600}\"",
        "fl/echo: null",
        "response fl/echo: null",
        "fl/echo: \"\"",
        "response fl/echo: \"\"",
        "fl/empty: \"x\"",
        "response fl/empty: \"\"",
        "fl/null: \"x\"",
        "response fl/null: null",
        // The second response to one message is ignored.
        "fl/twice: \"x\"",
        "response fl/twice: \"first\"",
        "fl/never: \"n\"",
        // The first of two for a channel nobody listens to, dropped as
        // the second arrives.
        "response fl/nobody: null",
        "fl/echo: \"last\"",
        "response fl/echo: \"last\"",
        "frame 1: view 0 200x100 layers=0 pictures=0 draws=0",
        // Kept by its channel until the frame set a listener.
        "fl/late: \"a\"",
        "response fl/late: \"late\"",
        // Never answered: null as the loop ends, the dispatched first.
        "response fl/never: null",
        "response fl/nobody: null",
    ];
    assert_eq!(lines, want, "{out}");
}

/// Keys (brief M4 stage 3, exit criterion 3): a script's keys, resolved
/// against an XKB keymap and sent as the Linux embedder sends them, reach
/// both of the framework's keyboards as flutter_tester's reach them
/// (apps/keys/test/*_events.txt, from `flutter test`), line for line: every
/// `KeyEvent` and `RawKeyEvent`, the keys and locks held after each, and
/// the engine's answer to `getKeyboardState`.
#[cfg(feature = "kms")]
#[test]
#[ignore = "app lane: needs FLUTTER_ROOT and libxkbcommon with its layouts"]
fn keys_match_the_stock_framework() {
    let app = build_app("keys");
    let run = |script: &std::path::Path, keymap: &str| {
        let o = common::fl_dart(&[
            "run-app".as_ref(),
            app.as_os_str(),
            "200x100".as_ref(),
            "--input".as_ref(),
            script.as_os_str(),
            "--keymap".as_ref(),
            keymap.as_ref(),
        ]);
        assert!(o.status.success(), "{o:?}");
        String::from_utf8_lossy(&o.stdout).into_owned()
    };
    let dir = repo().join("apps/keys/test");
    let mut outs = Vec::new();
    for (name, keymap) in [("typing", "us"), ("french", "fr")] {
        let out = run(&dir.join(format!("{name}.txt")), keymap);
        let seen: Vec<&str> = out
            .lines()
            .filter(|l| ["key ", "raw ", "state "].iter().any(|p| l.starts_with(p)))
            .collect();
        let expected = std::fs::read_to_string(dir.join(format!("{name}_events.txt"))).unwrap();
        let expected: Vec<&str> = expected.lines().collect();
        assert_eq!(seen.len(), expected.len(), "{name}:\n{out}");
        for (i, (a, b)) in seen.iter().zip(&expected).enumerate() {
            assert!(
                a == b || differs_by_the_simulator_s_raw_logical_key(a, b),
                "{name} line {}:\n  fl-dart        {a}\n  flutter_tester {b}",
                i + 1
            );
        }
        outs.push(out);
    }
    let typing = &outs[0];
    // The app handles key A: two taps, a down and an up each.
    assert!(
        typing.contains("\nkeys: events=40 handled=4 unhandled=36 text=0\n"),
        "{typing}"
    );
    // The engine's own message, which flutter_tester does not send: GTK's
    // shape, the keysym, the XKB keycode, the layout's logical key.
    let data: Vec<&str> = typing.lines().filter(|l| l.starts_with("data ")).collect();
    assert_eq!(data.len(), 40);
    assert_eq!(
        data[0],
        "data toolkit=GtkKeyHelper keyCode=0x61 scanCode=0x26 modifiers=0x0 \
         unicodeScalarValues=0x61 specifiedLogicalKey=0x61"
    );
    // Shift held over key A: its state bit, and the keysym it gives.
    assert_eq!(
        data[3],
        "data toolkit=GtkKeyHelper keyCode=0x41 scanCode=0x26 modifiers=0x1 \
         unicodeScalarValues=0x41 specifiedLogicalKey=0x61"
    );
    assert!(typing.contains("\nstate {0x7003a: 0x100000801, 0x700e5: 0x200000103}\n"));

    // A dead key (us, intl): no character, and the logical key the key has
    // on a US layout, since neither of its levels is Latin-1. Composing
    // is text input's (stage 4).
    let script = common::out_dir().join("apps/keys-dead.txt");
    std::fs::write(&script, "key quote\nkey keyE\n").unwrap();
    let out = run(&script, "us:intl");
    let keys: Vec<&str> = out.lines().filter(|l| l.starts_with("key down")).collect();
    assert_eq!(
        keys,
        [
            "key down physical=0x70034 logical=0x22 character=- synthesized=false pressed=[0x22] locks=[]",
            "key down physical=0x70008 logical=0x65 character=\"e\" synthesized=false pressed=[0x65] locks=[]",
        ]
    );
    assert!(out.contains("data toolkit=GtkKeyHelper keyCode=0xfe51 scanCode=0x30 modifiers=0x0 unicodeScalarValues=0x0 specifiedLogicalKey=0x22"));
}

/// Pointers (brief M4 stage 5, exit criterion 3): a script's mouse, wheel,
/// fingers and touchpad, sent as the Linux embedder's managers send them
/// and through the engine's packet converter, reach the framework as the
/// events flutter_tester is sent for the same (apps/pointer/test/
/// pointers_events.txt, from `flutter test`), line for line: the adds,
/// hovers and removes the converter synthesizes among them.
#[test]
#[ignore = "app lane: needs FLUTTER_ROOT"]
fn pointers_match_the_stock_framework() {
    let app = build_app("pointer");
    let dir = repo().join("apps/pointer/test");
    let script = dir.join("pointers.txt");
    let o = common::fl_dart(&[
        "run-app".as_ref(),
        app.as_os_str(),
        "400x300".as_ref(),
        "--input".as_ref(),
        script.as_os_str(),
    ]);
    assert!(o.status.success(), "{o:?}");
    let out = String::from_utf8_lossy(&o.stdout);
    let seen: Vec<&str> = out.lines().filter(|l| l.starts_with("Pointer")).collect();
    let expected = std::fs::read_to_string(dir.join("pointers_events.txt")).unwrap();
    let expected: Vec<&str> = expected.lines().collect();
    assert_eq!(seen, expected, "{out}");
    assert!(out.contains(" dropped=0\n"), "{out}");
}

/// The mouse cursor (brief M4 stage 6, exit criterion 5's last channel):
/// `apps/cursors` has a cell for each of the framework's system cursors,
/// and a script's mouse goes into each in turn. The framework asks for
/// every one as the mouse enters its cell, by the kind the cell names, and
/// the engine answers with the cursor theme's name the Linux embedder has
/// for that kind (apps/cursors/test/cursors.txt), `none` for no cursor.
#[test]
#[ignore = "app lane: needs FLUTTER_ROOT"]
fn every_system_cursor_is_asked_for_by_its_theme_name() {
    let app = build_app("cursors");
    let dir = repo().join("apps/cursors/test");
    let script = dir.join("cursors_script.txt");
    let o = common::fl_dart(&[
        "run-app".as_ref(),
        app.as_os_str(),
        "1000x700".as_ref(),
        "--input".as_ref(),
        script.as_os_str(),
    ]);
    assert!(o.status.success(), "{o:?}");
    let out = String::from_utf8_lossy(&o.stdout);
    let expected = std::fs::read_to_string(dir.join("cursors.txt")).unwrap();
    let expected: Vec<&str> = expected.lines().collect();
    assert_eq!(expected.len(), 35);
    // What the engine was asked to show, in the cells' order.
    let asked: Vec<&str> = out
        .lines()
        .filter_map(|l| l.strip_prefix("mouse cursor: "))
        .collect();
    assert_eq!(asked, expected, "{out}");
    // And the cell the app saw the mouse in each time: its own name for
    // the theme's cursor is the engine's.
    let entered: Vec<&str> = out
        .lines()
        .filter_map(|l| l.strip_prefix("cursor ")?.split(' ').nth(1))
        .collect();
    assert_eq!(entered, expected, "{out}");
    assert!(out.contains(" dropped=0\n"), "{out}");
}

/// Scrolling (brief M4 stage 5, exit criterion 4): a list scrolled by the
/// wheel, dragged and flung by a finger, and panned on a touchpad comes to
/// rest where flutter_tester's does for the same events at the same times
/// (apps/scroll/test/scroll_settled.txt), each within a logical pixel.
#[test]
#[ignore = "app lane: needs FLUTTER_ROOT"]
fn scroll_settles_where_the_stock_framework_does() {
    let app = build_app("scroll");
    let dir = repo().join("apps/scroll/test");
    let script = dir.join("scroll.txt");
    let o = common::fl_dart(&[
        "run-app".as_ref(),
        app.as_os_str(),
        "1200x900@3".as_ref(),
        "--input".as_ref(),
        script.as_os_str(),
    ]);
    assert!(o.status.success(), "{o:?}");
    let out = String::from_utf8_lossy(&o.stdout);
    let settled = |text: &str| -> Vec<f64> {
        text.lines()
            .filter_map(|l| l.strip_prefix("settled ")?.parse().ok())
            .collect()
    };
    let ours = settled(&out);
    // macOS's scroll physics are its own: its reference is the stock
    // framework's with the platform macOS, made on a Mac.
    let reference = if cfg!(target_os = "macos") {
        dir.join("macos/scroll_settled.txt")
    } else {
        dir.join("scroll_settled.txt")
    };
    let theirs = settled(&std::fs::read_to_string(reference).unwrap());
    // The wheel, the drag, the fling, the pan, the wheel back.
    assert_eq!(theirs.len(), 5);
    assert_eq!(ours.len(), theirs.len(), "{ours:?}\n{out}");
    for (i, (a, b)) in ours.iter().zip(&theirs).enumerate() {
        assert!(
            (a - b).abs() <= 1.0,
            "scroll {}: {a}, the stock framework {b}",
            i + 1
        );
    }
    // The fling went on after the finger lifted, in frames of its own.
    assert!(theirs[2] - theirs[1] > 300.0, "{theirs:?}");
    let moved = out.lines().filter(|l| l.starts_with("offset ")).count();
    assert!(moved > 30, "{moved} offsets: {out}");
}

/// Text input (brief M4 stage 4, exit criterion 2): a `TextField` typed
/// into from a script's keys, a dead key's character composed in it, a
/// word selected with the mouse, copied and pasted, and Return. Its frame
/// after the typing, after the selection and after the paste matches
/// flutter_tester's, and every editing value the field goes through is
/// the one flutter_tester logs for the same edits (apps/text_field/test).
#[cfg(feature = "kms")]
#[test]
#[ignore = "app lane: needs FLUTTER_ROOT, a Vulkan driver, libxkbcommon with its layouts and libX11's compose tables"]
fn text_field_edits_match_the_stock_framework() {
    let root = std::env::var("FLUTTER_ROOT").unwrap();
    let fonts = format!("{root}/bin/cache/artifacts/material_fonts");
    let roboto = format!("Roboto={fonts}/Roboto-Regular.ttf");
    let icons = format!("MaterialIcons={fonts}/MaterialIcons-Regular.otf");
    let app = build_app("text_field");
    let dir = repo().join("apps/text_field/test");
    let run = |script: &std::path::Path, more: &[&std::ffi::OsStr]| {
        let mut args: Vec<&std::ffi::OsStr> = vec![
            "run-app".as_ref(),
            app.as_os_str(),
            "1200x900@3".as_ref(),
            "--font".as_ref(),
            roboto.as_ref(),
            "--font".as_ref(),
            icons.as_ref(),
            "--input".as_ref(),
            script.as_os_str(),
            // The dead acute is the international US layout's, and what it
            // composes with is the locale's.
            "--keymap".as_ref(),
            "us:intl".as_ref(),
            "--compose".as_ref(),
            "en_US.UTF-8".as_ref(),
        ];
        args.extend(more);
        let o = common::fl_dart(&args);
        assert!(o.status.success(), "{o:?}");
        String::from_utf8_lossy(&o.stdout).into_owned()
    };
    let logged = |out: &str| -> Vec<String> {
        out.lines()
            .filter(|l| l.starts_with("value ") || l.starts_with("submitted "))
            .map(str::to_owned)
            .collect()
    };
    let expected = |name: &str| -> Vec<String> {
        let text = std::fs::read_to_string(dir.join(format!("{name}_events.txt"))).unwrap();
        text.lines().map(str::to_owned).collect()
    };

    // Each part of the edit after the parts before it, for its frame.
    let mut script = String::new();
    let mut last = String::new();
    for part in ["typed", "selected", "pasted", "submitted"] {
        script.push_str(&std::fs::read_to_string(dir.join(format!("{part}.txt"))).unwrap());
        let path = common::out_dir().join(format!("apps/text_field-{part}.txt"));
        std::fs::write(&path, &script).unwrap();
        if part == "submitted" {
            last = run(&path, &[]);
            break;
        }
        let name = format!("text_field_{part}");
        let png = common::out_dir().join(format!("apps/{name}.png"));
        let _ = std::fs::remove_file(&png);
        run(&path, &["--png".as_ref(), png.as_os_str()]);
        compare_with_golden_named("text_field", &name, &png, (1200, 900));
    }
    assert_eq!(logged(&last), expected("edit"), "{last}");
    // The nine keys that typed, the dead key among them, were text
    // input's. The framework handled the four it has shortcuts for, as
    // they went down: the copy, End, the paste and Backspace. Return was
    // offered to text input, which made it the field's action and left
    // the key.
    assert!(
        last.contains("\nkeys: events=32 handled=4 unhandled=28 text=9\n"),
        "{last}"
    );

    // A field that starts with a character outside the BMP: the offsets
    // the framework and the engine tell each other count its two units.
    let out = run(
        &dir.join("emoji.txt"),
        &["--message".as_ref(), "fl/seed=😄 ".as_ref()],
    );
    assert_eq!(logged(&out), expected("emoji"), "{out}");
}

/// Whether two `raw down` lines differ only as flutter_tester's simulated
/// event differs from a Linux embedder's: the simulator sends GLFW's
/// message, whose logical key is the character typed (`A`, `&`), where
/// GTK's carries the layout's (`a`, `1`), which is also what both give the
/// `KeyEvent` beside it and the `raw up` after.
#[cfg(feature = "kms")]
fn differs_by_the_simulator_s_raw_logical_key(ours: &str, theirs: &str) -> bool {
    if !ours.starts_with("raw down ") {
        return false;
    }
    let (a, b): (Vec<&str>, Vec<&str>) = (ours.split(' ').collect(), theirs.split(' ').collect());
    if a.len() != b.len() {
        return false;
    }
    let character = a
        .iter()
        .find_map(|f| f.strip_prefix("character=\""))
        .and_then(|c| c.chars().next());
    a.iter().zip(&b).all(|(x, y)| {
        x == y
            || (x.starts_with("logical=")
                && character.is_some_and(|c| *y == format!("logical={:#x}", c as u32)))
    })
}

/// Without the KMS platform there is no keymap, and a script with keys is
/// refused before the app starts, where the default build says why.
#[cfg(not(feature = "kms"))]
#[test]
#[ignore = "app lane: needs FLUTTER_ROOT"]
fn keys_need_the_kms_feature() {
    let app = build_app("keys");
    let script = repo().join("apps/keys/test/typing.txt");
    let o = common::fl_dart(&[
        "run-app".as_ref(),
        app.as_os_str(),
        "200x100".as_ref(),
        "--input".as_ref(),
        script.as_os_str(),
    ]);
    assert!(!o.status.success());
    let err = String::from_utf8_lossy(&o.stderr);
    assert!(
        err.contains("need a keymap: build fl-dart with `--features kms`"),
        "{err}"
    );
    assert!(o.stdout.is_empty(), "{o:?}");
}

/// A page pushed with the default route, whose Linux transition snapshots
/// both pages through `OffsetLayer.toImageSync`, as an app's first push
/// does: no native it calls is missing, and every frame of the transition
/// draws, where before `Scene::toImageSync` it threw and drew nothing. Up
/// to 40 frames at 100 Hz are 400 ms, past the transition's 300.
#[test]
#[ignore = "app lane: needs FLUTTER_ROOT and a Vulkan driver"]
fn a_pushed_page_draws_every_frame_of_its_transition() {
    let app = build_app("navigation");
    let o = common::fl_dart(&[
        "run-app".as_ref(),
        app.as_os_str(),
        "400x300".as_ref(),
        "--frames".as_ref(),
        "40".as_ref(),
        "--hz".as_ref(),
        "100".as_ref(),
    ]);
    assert!(o.status.success(), "{o:?}");
    let out = String::from_utf8_lossy(&o.stdout);
    assert!(out.contains("pushed\n"), "{out}");
    assert!(out.contains("second page built\n"), "{out}");
    assert!(common::unresolved(&o).is_empty(), "{o:?}");
    assert!(!out.contains("Another exception"), "{out}");
    let draws: Vec<u32> = out
        .lines()
        .filter_map(|l| l.strip_prefix("frame "))
        .filter_map(|l| {
            l.split_whitespace()
                .find_map(|kv| kv.strip_prefix("draws="))
        })
        .map(|n| n.parse().unwrap())
        .collect();
    // The transition runs on the clock, so how many frames it takes is the
    // build's speed: 28 under JIT in CI where AOT drew 40. Several is what
    // says the transition was drawn frame by frame rather than skipped.
    assert!(draws.len() >= 10, "{out}");
    assert!(
        draws.iter().all(|&n| n > 0),
        "a frame drew nothing: {draws:?}"
    );
}

/// Snapshots, against flutter_tester's golden with Impeller: a picture's and
/// a scene's, each made with `toImageSync` and with an awaited `toImage`, and
/// a snapshot of a snapshot drawn turned (the toImage plan's step 2).
#[test]
#[ignore = "app lane: needs FLUTTER_ROOT and a Vulkan driver"]
fn to_image_matches_its_golden() {
    matches_golden_at("to_image", (1600, 1200), 2);
}

/// An app told it is hidden, as one whose window is minimized is, builds
/// no frame but its first: the framework's ticker asks for none, where
/// shown it asks for each (#333).
#[test]
#[ignore = "app lane: needs FLUTTER_ROOT"]
fn an_app_told_it_is_hidden_builds_no_frames() {
    let app = build_app("ticker");
    let built = |more: &[&str]| -> u32 {
        let mut command = common::fl_dart_cmd();
        command.args(["run-app".as_ref(), app.as_os_str()]);
        command.args(["100x100", "--frames", "20", "--times"]);
        command.args(more);
        let o = command.output().unwrap();
        assert!(o.status.success(), "{o:?}");
        let out = String::from_utf8_lossy(&o.stdout);
        out.lines()
            .find_map(|l| l.strip_prefix("build: frames="))
            .and_then(|l| l.split(' ').next())
            .and_then(|n| n.parse().ok())
            .unwrap_or_else(|| panic!("no build line: {out}"))
    };
    assert!(built(&[]) >= 19);
    let hidden = built(&["--message", "flutter/lifecycle=AppLifecycleState.hidden"]);
    // The warm-up frame, begun before the message is handled.
    assert!(hidden <= 2, "{hidden}");
    // Told it is back after, it goes on.
    let back = built(&[
        "--message",
        "flutter/lifecycle=AppLifecycleState.hidden",
        "--message",
        "flutter/lifecycle=AppLifecycleState.resumed",
    ]);
    assert!(back >= 19, "{back}");
}

/// SIGTERM ends a run as its own end does: the ticker, which animates
/// until stopped, exits with success and prints its `--times` report, where
/// the signal used to end the process with nothing printed. On a board this
/// is how a run on the display is stopped and timed.
#[test]
#[ignore = "app lane: needs FLUTTER_ROOT and a Vulkan driver"]
fn a_signal_ends_a_run_with_its_report() {
    let app = build_app("ticker");
    let png = common::out_dir().join("apps/ticker-signaled.png");
    let mut command = common::fl_dart_cmd();
    command
        .args([
            "run-app".as_ref(),
            app.as_os_str(),
            "200x100".as_ref(),
            "--png".as_ref(),
            png.as_os_str(),
            "--times".as_ref(),
        ])
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped());
    // On Windows a console's Ctrl+Break is the signal, sent to a process
    // group: the child is given its own, so this one is not sent it too.
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NEW_PROCESS_GROUP: u32 = 0x200;
        command.creation_flags(CREATE_NEW_PROCESS_GROUP);
    }
    // Ctrl+Break reaches the child through a console this process shares:
    // one is made where there is none, as under a runner with no terminal.
    #[cfg(windows)]
    {
        #[link(name = "kernel32")]
        extern "system" {
            fn GetConsoleWindow() -> *mut std::ffi::c_void;
            fn AllocConsole() -> i32;
        }
        // SAFETY: plain calls; a console made is this process's until it ends.
        unsafe {
            if GetConsoleWindow().is_null() {
                AllocConsole();
            }
        }
    }
    let mut child = command.spawn().unwrap();
    // Both pipes are read throughout, so a run that says much is never held
    // up writing; whatever their bytes.
    let drain = |pipe: Box<dyn std::io::Read + Send>,
                 first: Option<std::sync::mpsc::Sender<()>>| {
        std::thread::spawn(move || {
            use std::io::BufRead;
            let mut pipe = std::io::BufReader::new(pipe);
            let mut out = String::new();
            let mut line = Vec::new();
            loop {
                line.clear();
                match pipe.read_until(b'\n', &mut line) {
                    Ok(0) | Err(_) => break,
                    Ok(_) => {}
                }
                let text = String::from_utf8_lossy(&line);
                if text.starts_with("frame ") {
                    if let Some(first) = &first {
                        let _ = first.send(());
                    }
                }
                out.push_str(&text);
            }
            out
        })
    };
    // Signaled once it draws, by which time its handler is in: before it,
    // the system's would end it with no report.
    let (first, drawn) = std::sync::mpsc::channel();
    let stdout = drain(Box::new(child.stdout.take().unwrap()), Some(first));
    let stderr = drain(Box::new(child.stderr.take().unwrap()), None);
    // A run that never draws, or is never ended by the signal, is ended
    // here, with what it said: the test fails rather than waiting forever.
    type Drain = std::thread::JoinHandle<String>;
    let fail = |mut child: std::process::Child, stdout: Drain, stderr: Drain, why: &str| -> ! {
        let _ = child.kill();
        let status = child.wait().unwrap();
        let out = stdout.join().unwrap_or_default();
        let err = stderr.join().unwrap_or_default();
        panic!("{why}: {status:?}\n{out}\n{err}");
    };
    if drawn
        .recv_timeout(std::time::Duration::from_secs(120))
        .is_err()
    {
        fail(child, stdout, stderr, "no frame drawn");
    }
    if let Err(e) = signal(child.id()) {
        fail(child, stdout, stderr, &format!("not signaled: {e}"));
    }
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(60);
    while child.try_wait().unwrap().is_none() {
        if std::time::Instant::now() > deadline {
            fail(child, stdout, stderr, "the signal did not end the run");
        }
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
    let status = child.wait().unwrap();
    let out = stdout.join().unwrap();
    let err = stderr.join().unwrap();
    assert!(status.success(), "{status:?} {out} {err}");
    assert!(err.contains("fl-dart: signaled; ending the run"), "{err}");
    assert!(out.contains("\nbuild: frames="), "{out}");
    assert!(out.contains("\nraster: frames="), "{out}");
}

/// Ends the run `pid` is as a terminal would: SIGTERM, or on Windows
/// Ctrl+Break to its process group, which is its id. That reaches it only
/// through a console this process shares, as a terminal's test run has.
fn signal(pid: u32) -> Result<(), String> {
    #[cfg(unix)]
    {
        let killed = std::process::Command::new("kill")
            .args(["-TERM", &pid.to_string()])
            .status()
            .map_err(|e| e.to_string())?;
        if killed.success() {
            Ok(())
        } else {
            Err(format!("kill: {killed}"))
        }
    }
    #[cfg(windows)]
    {
        const CTRL_BREAK_EVENT: u32 = 1;
        #[link(name = "kernel32")]
        extern "system" {
            fn GenerateConsoleCtrlEvent(event: u32, group: u32) -> i32;
        }
        // SAFETY: a plain call; with no such group, or no console, it fails
        // and says why.
        if unsafe { GenerateConsoleCtrlEvent(CTRL_BREAK_EVENT, pid) } != 0 {
            Ok(())
        } else {
            Err(std::io::Error::last_os_error().to_string())
        }
    }
}

/// `--window` on a Mac (#192), where the main thread is AppKit's and the
/// app's is another: the frames asked for are shown and the run ends, a run
/// with no end of its own is ended by a signal, and one that fails before
/// there is a window ends too.
#[cfg(all(feature = "window", target_os = "macos", target_arch = "aarch64"))]
#[test]
#[ignore = "app lane: needs FLUTTER_ROOT and a Vulkan driver"]
fn an_app_is_shown_in_a_window_until_it_ends() {
    let app = build_app("ticker");
    let window: [&std::ffi::OsStr; 4] = [
        "run-app".as_ref(),
        app.as_os_str(),
        "320x200".as_ref(),
        "--window".as_ref(),
    ];
    let o = common::fl_dart_cmd()
        .args(window)
        .args(["--frames", "30", "--times", "--frame-lines"])
        .output()
        .unwrap();
    let out = String::from_utf8_lossy(&o.stdout);
    assert!(o.status.success(), "{o:?}");
    assert!(out.contains("\nframe 30: view 0 320x200 "), "{out}");
    assert!(out.contains("\nwindow: 320x200@"), "{out}");
    assert!(out.contains("\nraster: frames=30 "), "{out}");

    let child = common::fl_dart_cmd()
        .args(window)
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    std::thread::sleep(std::time::Duration::from_secs(3));
    let killed = std::process::Command::new("kill")
        .args(["-TERM", &child.id().to_string()])
        .status()
        .unwrap();
    assert!(killed.success());
    let o = child.wait_with_output().unwrap();
    assert!(o.status.success(), "{o:?}");
    assert!(String::from_utf8_lossy(&o.stdout)
        .lines()
        .any(|l| l.starts_with("window: 320x200@")));

    let o = common::fl_dart(&[
        "run-app".as_ref(),
        "no-such-app".as_ref(),
        "--window".as_ref(),
    ]);
    assert_eq!(o.status.code(), Some(255), "{o:?}");
}

/// A headless Weston of a test's own, stopped when it is dropped.
#[cfg(all(feature = "window", target_os = "linux"))]
struct Weston {
    child: std::process::Child,
    runtime: std::path::PathBuf,
}

#[cfg(all(feature = "window", target_os = "linux"))]
impl Weston {
    /// `None` where there is no Weston, but in CI, where there is to be.
    fn start(name: &str, args: &[&str]) -> Option<Weston> {
        use std::os::unix::fs::PermissionsExt;
        // `FL_WESTON` is for one that is elsewhere.
        let program = std::env::var("FL_WESTON").unwrap_or("/usr/bin/weston".into());
        if !std::path::Path::new(&program).exists() {
            assert!(std::env::var_os("CI").is_none(), "no {program}");
            eprintln!("skipping: no {program}");
            return None;
        }
        // Short, as a socket's path is at most 108 bytes.
        let runtime = std::env::temp_dir().join(format!("fl-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&runtime);
        std::fs::create_dir(&runtime).unwrap();
        std::fs::set_permissions(&runtime, std::fs::Permissions::from_mode(0o700)).unwrap();
        let log = std::fs::File::create(runtime.join("log")).unwrap();
        let child = std::process::Command::new(&program)
            .args(["--backend=headless", "--renderer=pixman", "--no-config"])
            .args(["--socket=fl", "--width=640", "--height=480"])
            .args(args)
            .env("XDG_RUNTIME_DIR", &runtime)
            .env_remove("WAYLAND_DISPLAY")
            .stdout(log.try_clone().unwrap())
            .stderr(log)
            .spawn()
            .unwrap();
        let mut weston = Weston { child, runtime };
        let began = std::time::Instant::now();
        while !weston.runtime.join("fl").exists() {
            let ended = weston.child.try_wait().unwrap();
            assert!(
                ended.is_none() && began.elapsed() < std::time::Duration::from_secs(20),
                "Weston did not start: {ended:?}\n{}",
                std::fs::read_to_string(weston.runtime.join("log")).unwrap_or_default()
            );
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        Some(weston)
    }

    /// `run-app app 320x200 --window`, with `args` after it.
    fn run(&self, app: &Path, args: &[&str]) -> std::process::Command {
        let mut run = common::fl_dart_cmd();
        run.env("XDG_RUNTIME_DIR", &self.runtime)
            .env("WAYLAND_DISPLAY", "fl")
            .arg("run-app")
            .arg(app)
            .args(["320x200", "--window"])
            .args(args);
        run
    }
}

#[cfg(all(feature = "window", target_os = "linux"))]
impl Drop for Weston {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        let _ = std::fs::remove_dir_all(&self.runtime);
    }
}

/// `--window` on Linux (#200), in a compositor: the app is shown at the size
/// asked, at the output's on a shell that has every window fill it, and
/// under ivi-shell by its ID; a shell the compositor has not is said; and a
/// compositor that goes ends the run, failed.
#[cfg(all(feature = "window", target_os = "linux"))]
#[test]
#[ignore = "app lane: needs FLUTTER_ROOT and a Vulkan driver"]
fn an_app_is_shown_in_a_wayland_window() {
    let app = build_app("ticker");
    let shown = |weston: &Weston, args: &[&str], size: &str| {
        let o = weston
            .run(&app, args)
            .args(["--frames", "30", "--times", "--frame-lines"])
            .output()
            .unwrap();
        let out = String::from_utf8_lossy(&o.stdout);
        assert!(o.status.success(), "{o:?}");
        assert!(
            out.contains(&format!("\nframe 30: view 0 {size} ")),
            "{out}"
        );
        assert!(out.contains("\nraster: frames=30 "), "{out}");
    };

    let Some(mut desktop) = Weston::start("desktop", &["--shell=desktop-shell.so"]) else {
        return;
    };
    shown(&desktop, &[], "320x200");
    shown(&desktop, &["--fullscreen"], "640x480");
    // Unless asked for, no frame is a line: nobody reads them there.
    let o = desktop
        .run(&app, &["--frames", "30", "--times"])
        .output()
        .unwrap();
    let out = String::from_utf8_lossy(&o.stdout);
    assert!(o.status.success(), "{o:?}");
    assert!(out.contains("raster: frames=30 "), "{out}");
    assert!(!out.contains("frame 1:"), "{out}");
    let o = desktop.run(&app, &["--shell", "agl"]).output().unwrap();
    assert!(!o.status.success(), "{o:?}");
    let err = String::from_utf8_lossy(&o.stderr);
    assert!(err.contains("does not offer agl_shell"), "{err}");

    let kiosk = Weston::start("kiosk", &["--shell=kiosk-shell.so"]).unwrap();
    shown(&kiosk, &[], "640x480");

    let ivi = Weston::start("ivi", &["--shell=ivi-shell.so"]).unwrap();
    shown(&ivi, &["--ivi-surface", "7"], "320x200");

    let mut child = desktop
        .run(&app, &["--frame-lines"])
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    // Once it is shown: its output is read to the end, so that it is not
    // held up by a full pipe.
    let mut lines = std::io::BufRead::lines(std::io::BufReader::new(child.stdout.take().unwrap()));
    let shown = lines.any(|line| line.unwrap().starts_with("frame 10:"));
    let reads = std::thread::spawn(move || lines.count());
    desktop.child.kill().unwrap();
    let o = child.wait_with_output().unwrap();
    reads.join().unwrap();
    let err = String::from_utf8_lossy(&o.stderr);
    assert!(shown && !o.status.success(), "{o:?}");
    assert!(err.contains("the Wayland compositor is gone"), "{err}");
}

/// A Wayland window's frame has only what changed drawn, over what its image
/// holds (#335), and is as the frame drawn whole; with `FL_RASTER_REPAINT=0`
/// each is drawn whole.
#[cfg(all(feature = "window", target_os = "linux"))]
#[test]
#[ignore = "app lane: needs FLUTTER_ROOT and a Vulkan driver"]
fn a_window_s_frames_have_only_what_changed_drawn() {
    let app = build_app("small_change");
    let Some(desktop) = Weston::start("repaint", &["--shell=desktop-shell.so"]) else {
        return;
    };
    let repainted = |asked: Option<&str>| -> (u32, u32, String) {
        let mut run = desktop.run(&app, &["--frames", "60", "--times"]);
        run.env("FL_RASTER_CHECK_DAMAGE", "1")
            .env_remove("FL_RASTER_REPAINT");
        if let Some(asked) = asked {
            run.env("FL_RASTER_REPAINT", asked);
        }
        let o = run.output().unwrap();
        let out = String::from_utf8_lossy(&o.stdout);
        assert!(o.status.success(), "{o:?}");
        let count = |name: &str| {
            let (_, rest) = out.split_once(name).unwrap_or_else(|| panic!("{out}"));
            let digits = rest.split(|c: char| !c.is_ascii_digit()).next();
            digits.unwrap().parse().unwrap()
        };
        // Which pixels were not as in the whole frame, and how far off.
        let said = String::from_utf8_lossy(&o.stderr).into_owned();
        (count(" repainted="), count(" repainted_wrong="), said)
    };
    let (in_part, wrong, said) = repainted(Some("0"));
    assert_eq!((in_part, wrong), (0, 0), "{said}");
    // Not the first of each image, nor each once in five seconds.
    let (in_part, wrong, said) = repainted(None);
    assert!(in_part >= 30, "{in_part} of 60: {said}");
    assert_eq!(wrong, 0, "{said}");
}

/// A GPU device that is lost ends the run (#133): the ticker, which
/// animates until stopped, is told after its fifth frame that the device
/// is lost (`FL_RASTER_LOSE_DEVICE`), and exits by itself, failed and saying
/// why, where it would have gone on with the display as it was. Whoever
/// started it can start it again.
#[test]
#[ignore = "app lane: needs FLUTTER_ROOT and a Vulkan driver"]
fn a_lost_device_ends_the_run() {
    lost_after_five_frames("ticker");
}

/// The run a lost device ends waits for the pictures read back before it
/// that are still being made into PNGs: each export is answered (#340).
#[test]
#[ignore = "app lane: needs FLUTTER_ROOT and a Vulkan driver"]
fn a_lost_device_leaves_no_export_unanswered() {
    let out = lost_after_five_frames("export_lost");
    for n in 1..=5 {
        assert!(out.contains(&format!("asked {n}\n")), "{out}");
        assert!(
            out.contains(&format!("answered {n}: a picture\n")),
            "export {n}: {out}"
        );
    }
}

/// Runs `app` until its device is said to be lost after its fifth frame,
/// which is to end the run, failed and saying why. What it printed.
fn lost_after_five_frames(app: &str) -> String {
    let png = common::out_dir().join(format!("apps/{app}-lost.png"));
    let app = build_app(app);
    // With `--png`, so that there is a device to lose.
    let mut child = common::fl_dart_cmd()
        .env("FL_RASTER_LOSE_DEVICE", "5")
        .args([
            "run-app".as_ref(),
            app.as_os_str(),
            "200x100".as_ref(),
            "--png".as_ref(),
            png.as_os_str(),
        ])
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    // It ends by itself, and soon: a minute is far past that.
    let began = std::time::Instant::now();
    while child.try_wait().unwrap().is_none() {
        if began.elapsed() > std::time::Duration::from_secs(60) {
            let _ = child.kill();
            panic!("the run went on after its device was lost");
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    let o = child.wait_with_output().unwrap();
    let err = String::from_utf8_lossy(&o.stderr);
    assert!(!o.status.success(), "{o:?}");
    assert!(
        err.contains("fl-raster: the GPU device is lost"),
        "said when it is found: {err}"
    );
    assert!(
        err.contains("fl-dart: the GPU device is lost"),
        "the run's failure: {err}"
    );
    String::from_utf8_lossy(&o.stdout).into_owned()
}

/// `Image.toByteData` in each `ImageByteFormat` (the toImage plan's step
/// 3), of a decoded image, a snapshot from `toImageSync` and one from
/// `toImage`, a float snapshot, and float pixels decoded as each
/// `TargetPixelFormat` asks, against what the stock engine's
/// flutter_tester reads from the same images (test/to_byte_data.txt). Each
/// byte within one level and each float within 0.01: the snapshot's
/// translucent texels are rounded by two rasterizers. A PNG is compared by
/// what it decodes to, encoders differing in their bytes.
#[test]
#[ignore = "app lane: needs FLUTTER_ROOT and a Vulkan driver"]
fn to_byte_data_matches_the_stock_engine() {
    let app = build_app("to_byte_data");
    let png = common::out_dir().join("apps/to_byte_data.png");
    let o = common::fl_dart(&[
        "run-app".as_ref(),
        app.as_os_str(),
        "64x64".as_ref(),
        "--frames".as_ref(),
        "1".as_ref(),
        "--png".as_ref(),
        png.as_os_str(),
    ]);
    assert!(o.status.success(), "{o:?}");
    let out = String::from_utf8_lossy(&o.stdout);
    let ours: Vec<&str> = out
        .lines()
        .filter(|l| !l.starts_with("frame ") && !l.starts_with("time: "))
        .collect();
    let expected =
        std::fs::read_to_string(repo().join("apps/to_byte_data/test/to_byte_data.txt")).unwrap();
    let theirs: Vec<&str> = expected.lines().collect();
    assert_eq!(ours.len(), theirs.len(), "ours:\n{out}");
    for (a, b) in ours.iter().zip(&theirs) {
        let (name_a, values_a) = a.split_once(": ").unwrap_or((a, ""));
        let (name_b, values_b) = b.split_once(": ").unwrap_or((b, ""));
        assert_eq!(name_a, name_b);
        // A size, or an error the stock engine gives, is the same text.
        if name_a.ends_with("size") || name_a.ends_with("error") {
            assert_eq!(values_a, values_b, "{name_a}");
            continue;
        }
        let parse = |s: &str| -> Vec<f64> { s.split(' ').map(|v| v.parse().unwrap()).collect() };
        let (va, vb) = (parse(values_a), parse(values_b));
        assert_eq!(va.len(), vb.len(), "{name_a}");
        let within = if name_a.contains("Extended") {
            0.01
        } else {
            1.0
        };
        for (i, (x, y)) in va.iter().zip(&vb).enumerate() {
            assert!(
                (x - y).abs() <= within,
                "{name_a}, value {i}: ours {x}, theirs {y}\n  ours:   {values_a}\n  theirs: {values_b}"
            );
        }
    }
}

/// Frames after the first (exit criterion 3): the ticker asks for each,
/// each is begun at a vsync tick, and the animation runs on those ticks'
/// times. 30 frames: the warm-up frame, then 29 at vsync.
#[test]
#[ignore = "app lane: needs FLUTTER_ROOT and a Vulkan driver"]
fn ticker_animates_at_vsync() {
    let app = build_app("ticker");
    let png = common::out_dir().join("apps/ticker.png");
    let _ = std::fs::remove_file(&png);
    let o = common::fl_dart(&[
        "run-app".as_ref(),
        app.as_os_str(),
        "200x100".as_ref(),
        "--frames".as_ref(),
        "30".as_ref(),
        "--png".as_ref(),
        png.as_os_str(),
    ]);
    assert!(o.status.success(), "{o:?}");
    let out = String::from_utf8_lossy(&o.stdout);
    let (frames, vsync) = out.rsplit_once("vsync: ").unwrap_or((&out, ""));
    let lines: Vec<&str> = frames.lines().collect();
    assert_eq!(lines.len(), 30, "{out}");
    for (i, l) in lines.iter().enumerate() {
        assert_eq!(
            *l,
            format!(
                "frame {}: view 0 200x100 layers=1 pictures=1 draws=1",
                i + 1
            )
        );
    }
    let gaps = intervals(vsync, 29);
    // Never faster than vsync. A frame late enough to miss a tick waits for
    // the next one, so the ticks it missed are gaps, not extra frames.
    let missed = |gaps: &[i64]| gaps.iter().map(|g| periods(*g) - 1).sum::<u64>();
    // The first frame's draw builds its pipelines, and the app, let run two
    // frames ahead of the raster thread, waits for that in one of the first
    // gaps: 0.1 s with lavapipe on a fast machine, 0.5 s on an Arm64
    // Windows runner. A cost of starting, held to two seconds.
    let (starting, running) = gaps.split_at(3);
    assert!(
        missed(starting) <= 120,
        "the first frame held the app up for over two seconds: {vsync}"
    );
    assert!(
        missed(running) <= running.len() as u64 / 2,
        "more than one tick missed in two frames on average: {vsync}"
    );
    // The ticker starts on the first vsync frame, so the last frame's value
    // is the time from it, over the one-second duration.
    let elapsed_us: i64 = gaps.iter().sum();
    let t = (elapsed_us as f64 / 1e6).fract();
    let px = read_png(&png, (200, 100));
    let center = &px[(50 * 200 + 100) * 4..][..4];
    let want = [255.0 * (1.0 - t), 0.0, 255.0 * t, 255.0];
    for (got, want) in center.iter().zip(want) {
        assert!(
            (f64::from(*got) - want).abs() <= 2.0,
            "center {center:?}, want {want:?} at t={t:.4} ({vsync})"
        );
    }
}

/// One period of the default view's 60 Hz, in microseconds.
const PERIOD_US: f64 = 1e6 / 60.0;

/// The intervals of a `vsync: frames=N interval_us=a,b,…` line, checking N.
fn intervals(vsync: &str, frames: usize) -> Vec<i64> {
    let vsync = vsync.trim();
    let (n, gaps) = vsync
        .strip_prefix("frames=")
        .and_then(|r| r.split_once(" interval_us="))
        .unwrap_or_else(|| panic!("not a vsync line: {vsync:?}"));
    assert_eq!(n.parse::<usize>().unwrap(), frames, "{vsync}");
    gaps.split(',').map(|g| g.parse().unwrap()).collect()
}

/// How many vsync periods `gap_us` is. Frame times are ticks, so a gap is
/// a whole number of periods to within the clock's microsecond rounding.
fn periods(gap_us: i64) -> u64 {
    let n = (gap_us as f64 / PERIOD_US).round();
    assert!(
        n >= 1.0 && (gap_us as f64 - n * PERIOD_US).abs() <= 2.0,
        "{gap_us} us is not a whole number of vsync periods"
    );
    n as u64
}

/// Every native fl-ui implements is declared by the pinned release's
/// dart:ui with the argument count fl-ui registers it under. A wrong count
/// fails only when the framework first calls that native, which a test
/// program may never do.
#[test]
#[ignore = "app lane: needs FLUTTER_ROOT"]
fn every_native_matches_its_dart_declaration() {
    let flutter = PathBuf::from(std::env::var_os("FLUTTER_ROOT").expect("FLUTTER_ROOT"));
    let ui = flutter.join("bin/cache/pkg/sky_engine/lib/ui");
    let mut declared = std::collections::HashMap::new();
    for entry in std::fs::read_dir(&ui).unwrap() {
        let path = entry.unwrap().path();
        if path.extension().is_some_and(|e| e == "dart") {
            let src = std::fs::read_to_string(&path).unwrap();
            for (name, args) in natives_declared(&src) {
                declared.insert(name, args);
            }
        }
    }
    assert!(
        declared.len() > 100,
        "found only {} in {}",
        declared.len(),
        ui.display()
    );
    for s in fl_ui::NATIVES {
        match declared.get(s.name) {
            Some(n) => assert_eq!(*n, s.args, "{}: dart:ui declares {n} arguments", s.name),
            None => panic!("{}: not declared by this dart:ui", s.name),
        }
    }
}

/// The same for `package:flutter_gpu`, whose natives the VM finds in the
/// process by name alone: a count that differs from the Dart declaration's
/// is a call with the wrong arguments, with nothing to refuse it. Checked
/// against the pinned release's library, which these apps are built with
/// and whose natives fl-ui implements.
#[test]
#[ignore = "app lane: needs FLUTTER_ROOT"]
fn every_flutter_gpu_native_matches_its_dart_declaration() {
    let flutter = PathBuf::from(std::env::var_os("FLUTTER_ROOT").expect("FLUTTER_ROOT"));
    let lib = flutter.join("bin/cache/pkg/flutter_gpu/lib/src");
    let mut declared = std::collections::HashMap::new();
    for entry in std::fs::read_dir(&lib).unwrap() {
        let path = entry.unwrap().path();
        if path.extension().is_some_and(|e| e == "dart") {
            let src = std::fs::read_to_string(&path).unwrap();
            declared.extend(natives_declared(&src));
        }
    }
    assert!(
        declared.len() > 60,
        "found only {} in {}",
        declared.len(),
        lib.display()
    );
    for s in fl_ui::gpu::NATIVES {
        match declared.get(s.name) {
            Some(n) => assert_eq!(*n, s.args, "{}: Dart declares {n} arguments", s.name),
            None => panic!("{}: not declared by this flutter_gpu", s.name),
        }
    }
}

/// `(symbol, parameter count)` of each `@Native<R Function(...)>(symbol: '...')`.
fn natives_declared(src: &str) -> Vec<(String, usize)> {
    let mut out = Vec::new();
    let mut rest = src;
    while let Some(i) = rest.find("@Native<") {
        rest = &rest[i + "@Native<".len()..];
        let Some(f) = rest.find("Function(") else {
            break;
        };
        let params = &rest[f + "Function(".len()..];
        let (mut depth, mut commas, mut end) = (0i32, 0, 0);
        let mut any = false;
        for (j, c) in params.char_indices() {
            match c {
                '(' | '<' => depth += 1,
                ')' if depth == 0 => {
                    end = j;
                    break;
                }
                ')' | '>' => depth -= 1,
                ',' if depth == 0 => commas += 1,
                c if !c.is_whitespace() => any = true,
                _ => {}
            }
        }
        // A trailing comma before the `)` adds no parameter.
        let trailing = params[..end].trim_end().ends_with(',');
        let n = if any {
            commas + 1 - usize::from(trailing)
        } else {
            0
        };
        let Some(sym) = params[end..].find("symbol: '") else {
            continue;
        };
        let name = &params[end + sym + "symbol: '".len()..];
        if let Some(q) = name.find('\'') {
            out.push((name[..q].to_owned(), n));
        }
    }
    out
}
