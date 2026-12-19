//! `bundle-macos`: an app `tools/flutter-app/build.sh` built, fl-dart, the
//! Vulkan loader and KosmicKrisp in an app bundle that a Mac with no SDK
//! installed opens from the Finder (#192).
//!
//! ```text
//! Name.app/Contents/
//!   Info.plist
//!   MacOS/Name                      fl-dart, + rpath @executable_path/../Frameworks
//!   Frameworks/App.framework        libapp.so and flutter_assets, as Flutter's own
//!   Frameworks/<asset>.framework    the app's code assets
//!   Frameworks/libvulkan.1.dylib    the loader
//!   Frameworks/libvulkan.dylib      -> libvulkan.1.dylib, the name ash opens
//!   Frameworks/libvulkan_kosmickrisp.dylib
//!   Resources/vulkan/icd.d/libkosmickrisp_icd.json
//!   Resources/licenses/
//! ```
//!
//! The app is where `flutter build macos` puts it, so a package that looks
//! for its files there finds them. fl-dart started with no arguments from
//! such a bundle runs the bundle's app in a window. dyld finds the loader by
//! the rpath, and the loader the driver by the manifest in the bundle's
//! `Resources/vulkan/icd.d`: that half is emblema's `bundle-macos`.

use std::path::{Path, PathBuf};
use std::process::Command;

/// What a bundle is made from.
#[derive(Debug, PartialEq)]
pub struct Options {
    /// The app as build.sh lays it out: `lib/` and `data/flutter_assets`.
    pub app: PathBuf,
    pub out: PathBuf,
    /// The fl-dart to put in it; the release build's when not given.
    pub program: Option<PathBuf>,
    pub identifier: Option<String>,
    /// An `.icns` file.
    pub icon: Option<PathBuf>,
    /// A signing identity, or `-` for an ad hoc signature.
    pub sign: String,
    pub entitlements: Option<PathBuf>,
    /// The Vulkan SDK's `macOS` directory; `$VULKAN_SDK` when not given.
    pub sdk: Option<PathBuf>,
}

pub const USAGE: &str = "cargo xtask bundle-macos <app-dir> <Name.app> [--program fl-dart] [--id ID] [--icon FILE.icns] [--sign IDENTITY] [--entitlements FILE] [--sdk DIR]";

pub fn parse(args: &[String]) -> Result<Options, String> {
    let mut positional = Vec::new();
    let (mut program, mut identifier, mut icon) = (None, None, None);
    let (mut sign, mut entitlements, mut sdk) = ("-".to_owned(), None, None);
    let mut it = args.iter();
    while let Some(arg) = it.next() {
        let mut value = || it.next().ok_or_else(|| format!("{arg} needs a value"));
        match arg.as_str() {
            "--program" => program = Some(PathBuf::from(value()?)),
            "--id" => identifier = Some(value()?.clone()),
            "--icon" => icon = Some(PathBuf::from(value()?)),
            "--sign" => sign = value()?.clone(),
            "--entitlements" => entitlements = Some(PathBuf::from(value()?)),
            "--sdk" => sdk = Some(PathBuf::from(value()?)),
            flag if flag.starts_with("--") => return Err(format!("no such option: {flag}")),
            path => positional.push(PathBuf::from(path)),
        }
    }
    let [app, out] = <[PathBuf; 2]>::try_from(positional).map_err(|_| format!("usage: {USAGE}"))?;
    if out.extension().is_none_or(|e| e != "app") {
        return Err(format!("{} does not end in .app", out.display()));
    }
    if let Some(id) = &identifier {
        let part =
            |p: &str| !p.is_empty() && p.chars().all(|c| c.is_ascii_alphanumeric() || c == '-');
        if !id.split('.').all(part) {
            return Err(format!(
                "--id {id}: letters, digits and hyphens, in parts separated by periods"
            ));
        }
    }
    Ok(Options {
        app,
        out,
        program,
        identifier,
        icon,
        sign,
        entitlements,
        sdk,
    })
}

/// The text of a string field of a flat JSON object, without a parser (this
/// crate has no dependencies): the files read are build.sh's version.json
/// and the SDK's driver manifest, whose values have nothing escaped.
fn json_string<'a>(json: &'a str, key: &str) -> Option<&'a str> {
    let quoted = format!("\"{key}\"");
    let after = &json[json.find(&quoted)? + quoted.len()..];
    let value = after.trim_start().strip_prefix(':')?.trim_start();
    value.strip_prefix('"')?.split('"').next()
}

/// The bundle's two versions, from the pubspec's `1.2.3-beta+4`: the one
/// shown, `1.2.3`, and the build's, `4`, or the first again. Each is up to
/// three numbers, which is all the system reads.
fn versions(version_json: &str) -> (String, String) {
    let numbers = |v: &str| {
        let v = v.split(['-', '+']).next().unwrap_or_default();
        let number = |p: &str| !p.is_empty() && p.chars().all(|c| c.is_ascii_digit());
        (v.split('.').count() <= 3 && v.split('.').all(number)).then(|| v.to_owned())
    };
    let shown = json_string(version_json, "version")
        .and_then(numbers)
        .unwrap_or_else(|| "1.0.0".into());
    let build = json_string(version_json, "build_number")
        .and_then(numbers)
        .unwrap_or_else(|| shown.clone());
    (shown, build)
}

fn escaped(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

/// A property list of string keys and values, and `extra` as it is.
fn plist(entries: &[(&str, &str)], extra: &str) -> String {
    let entries: String = entries
        .iter()
        .map(|(k, v)| format!("  <key>{k}</key><string>{}</string>\n", escaped(v)))
        .collect();
    format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n\
         <!DOCTYPE plist PUBLIC \"-//Apple//DTD PLIST 1.0//EN\" \"http://www.apple.com/DTDs/PropertyList-1.0.dtd\">\n\
         <plist version=\"1.0\">\n<dict>\n{entries}{extra}</dict>\n</plist>\n"
    )
}

/// The bundle's `Info.plist`. KosmicKrisp is for macOS 26 on.
fn info_plist(name: &str, identifier: &str, versions: &(String, String), icon: bool) -> String {
    let mut entries = vec![
        ("CFBundleExecutable", name),
        ("CFBundleIdentifier", identifier),
        ("CFBundleName", name),
        ("CFBundlePackageType", "APPL"),
        ("CFBundleInfoDictionaryVersion", "6.0"),
        ("CFBundleShortVersionString", &versions.0),
        ("CFBundleVersion", &versions.1),
        ("LSMinimumSystemVersion", "26.0"),
        ("NSPrincipalClass", "NSApplication"),
    ];
    if icon {
        entries.push(("CFBundleIconFile", "AppIcon"));
    }
    plist(&entries, "  <key>NSHighResolutionCapable</key><true/>\n")
}

/// KosmicKrisp's driver manifest, from `Resources/vulkan/icd.d` to the
/// driver in `Frameworks`, at the API version the SDK's own gives.
fn icd_manifest(api_version: &str) -> String {
    format!(
        r#"{{
    "ICD": {{
        "api_version": "{api_version}",
        "library_path": "../../../Frameworks/libvulkan_kosmickrisp.dylib"
    }},
    "file_format_version": "1.0.0"
}}
"#
    )
}

/// The license texts every bundle carries beside the app's own `NOTICES.Z`,
/// which has its packages': fl-engine's and those of what is built into
/// fl-dart, and the two libraries' (`xtask/assets/macos-bundle`).
const LICENSES: [(&str, &str); 8] = [
    ("fl-engine-LICENSE.txt", include_str!("../../LICENSE")),
    (
        "dart-LICENSE.txt",
        include_str!("../../LICENSES/LICENSE-dart"),
    ),
    (
        "flutter-LICENSE.txt",
        include_str!("../../LICENSES/LICENSE-flutter"),
    ),
    (
        "flutter_scene-LICENSE.txt",
        include_str!("../../LICENSES/LICENSE-flutter_scene"),
    ),
    (
        "glslang-LICENSE.txt",
        include_str!("../../LICENSES/LICENSE-glslang"),
    ),
    (
        "skia-LICENSE.txt",
        include_str!("../../LICENSES/LICENSE-skia"),
    ),
    (
        "vulkan-loader-LICENSE.txt",
        include_str!("../assets/macos-bundle/vulkan-loader-LICENSE.txt"),
    ),
    (
        "kosmickrisp-LICENSE.txt",
        include_str!("../assets/macos-bundle/kosmickrisp-LICENSE.txt"),
    ),
];

/// Makes the bundle, and says what was made.
pub fn run(args: &[String], root: &Path) -> Result<(), String> {
    let options = parse(args)?;
    if !cfg!(target_os = "macos") {
        return Err("bundle-macos runs on a Mac: it uses install_name_tool and codesign".into());
    }
    let sdk = match &options.sdk {
        Some(dir) => dir.clone(),
        None => std::env::var_os("VULKAN_SDK")
            .map(PathBuf::from)
            .ok_or("no Vulkan SDK: set VULKAN_SDK, as its setup-env.sh does, or pass --sdk")?,
    };
    let program = options
        .program
        .clone()
        .unwrap_or_else(|| root.join("target/release/fl-dart"));
    // A Finder-opened app with no window says so to no one: said here.
    if !output("otool", &["-L".as_ref(), program.as_os_str()])?.contains("/AppKit.framework/") {
        return Err(format!(
            "{} cannot open a window: build it with `cargo build --release -p fl-dart-cli --features window`",
            program.display()
        ));
    }
    make(&options, &program, &sdk)?;
    println!(
        "wrote {}, signed {}",
        options.out.display(),
        if options.sign == "-" {
            "ad hoc: for this Mac, not for others to download"
        } else {
            &options.sign
        }
    );
    Ok(())
}

fn make(options: &Options, program: &Path, sdk: &Path) -> Result<(), String> {
    let library = options.app.join("lib/libapp.so");
    let assets = options.app.join("data/flutter_assets");
    let loader = sdk.join("lib/libvulkan.1.dylib");
    let driver = sdk.join("lib/libvulkan_kosmickrisp.dylib");
    let manifest = sdk.join("share/vulkan/icd.d/libkosmickrisp_icd.json");
    let files = [program, &library, &loader, &driver, &manifest];
    for needed in files
        .into_iter()
        .chain(options.icon.as_deref())
        .chain(options.entitlements.as_deref())
    {
        if !needed.is_file() {
            return Err(format!("{} is missing", needed.display()));
        }
    }
    if !assets.is_dir() {
        return Err(format!("{} is missing", assets.display()));
    }
    let name = options
        .out
        .file_stem()
        .and_then(|n| n.to_str())
        .ok_or("the bundle's name is not text")?;
    // Made beside what it replaces and put in its place whole, so that a
    // failure leaves the one that was there. Only a bundle is replaced, so
    // that a mistyped path removes nothing else.
    if options.out.symlink_metadata().is_ok() && !options.out.join("Contents/Info.plist").is_file()
    {
        return Err(format!(
            "{} exists and is not an app bundle: not replaced",
            options.out.display()
        ));
    }
    let parent = match options.out.parent() {
        Some(p) if !p.as_os_str().is_empty() => p,
        _ => Path::new("."),
    };
    std::fs::create_dir_all(parent).map_err(|e| io("creating", parent, e))?;
    let parent = std::fs::canonicalize(parent).map_err(|e| io("finding", parent, e))?;
    let work = Work(parent.join(format!(".{name}.part.{}", std::process::id())));
    std::fs::create_dir(&work.0).map_err(|e| io("creating", &work.0, e))?;
    let bundle = work.0.join(format!("{name}.app"));

    fill(options, name, &bundle, &files, &assets)?;
    sign(options, &bundle)?;

    let out = parent.join(format!("{name}.app"));
    if out.exists() {
        let old = work.0.join("old.app");
        std::fs::rename(&out, &old).map_err(|e| io("replacing", &out, e))?;
        if let Err(e) = std::fs::rename(&bundle, &out) {
            let _ = std::fs::rename(&old, &out);
            return Err(io("writing", &out, e));
        }
        return Ok(());
    }
    std::fs::rename(&bundle, &out).map_err(|e| io("writing", &out, e))
}

/// The directory a bundle is made in, removed with what is left in it.
struct Work(PathBuf);

impl Drop for Work {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// Everything in the bundle but its signatures.
fn fill(
    options: &Options,
    name: &str,
    bundle: &Path,
    files: &[&Path; 5],
    assets: &Path,
) -> Result<(), String> {
    let [program, library, loader, driver, manifest] = *files;
    let manifest_text = read(manifest)?;
    let api_version = json_string(&manifest_text, "api_version")
        .ok_or_else(|| format!("{} gives no api_version", manifest.display()))?;
    let versions =
        versions(&std::fs::read_to_string(assets.join("version.json")).unwrap_or_default());
    let identifier = options.identifier.clone().unwrap_or_else(|| {
        let tail: String = name
            .chars()
            .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
            .collect();
        format!("com.example.{}", tail.to_lowercase())
    });

    let contents = bundle.join("Contents");
    let (macos, frameworks) = (contents.join("MacOS"), contents.join("Frameworks"));
    let resources = contents.join("Resources");
    let (icd, licenses) = (resources.join("vulkan/icd.d"), resources.join("licenses"));
    let app = frameworks.join("App.framework");
    let version = app.join("Versions/A");
    for dir in [&macos, &icd, &licenses, &version.join("Resources")] {
        std::fs::create_dir_all(dir).map_err(|e| io("creating", dir, e))?;
    }

    let runner = macos.join(name);
    copy(program, &runner)?;
    tool(
        "install_name_tool",
        &[
            "-add_rpath".as_ref(),
            "@executable_path/../Frameworks".as_ref(),
            runner.as_os_str(),
        ],
    )?;

    copy(library, &version.join("App"))?;
    // The code assets are in Frameworks, and code among resources is refused
    // by notarization.
    copy_tree(assets, &version.join("Resources/flutter_assets"), &|n| {
        n != "native_assets" && n != ".last_build_id"
    })?;
    write(
        &version.join("Resources/Info.plist"),
        &plist(
            &[
                ("CFBundleExecutable", "App"),
                ("CFBundleIdentifier", &format!("{identifier}.App")),
                ("CFBundleName", "App"),
                ("CFBundlePackageType", "FMWK"),
                ("CFBundleInfoDictionaryVersion", "6.0"),
                ("CFBundleShortVersionString", &versions.0),
                ("CFBundleVersion", &versions.1),
            ],
            "",
        ),
    )?;
    link("A", &app.join("Versions/Current"))?;
    link("Versions/Current/App", &app.join("App"))?;
    link("Versions/Current/Resources", &app.join("Resources"))?;
    // `lib/` has the code assets beside libapp.so.
    let lib = library.parent().ok_or("libapp.so has no directory")?;
    for (entry, file) in entries(lib)? {
        if Path::new(&file)
            .extension()
            .is_some_and(|e| e == "framework")
        {
            copy_tree(&entry, &frameworks.join(&file), &|_| true)?;
        }
    }

    // The SDK's libvulkan.1.dylib is a link; `copy` follows it to the file.
    copy(loader, &frameworks.join("libvulkan.1.dylib"))?;
    link("libvulkan.1.dylib", &frameworks.join("libvulkan.dylib"))?;
    copy(driver, &frameworks.join("libvulkan_kosmickrisp.dylib"))?;
    write(
        &icd.join("libkosmickrisp_icd.json"),
        &icd_manifest(api_version),
    )?;
    for (file, text) in LICENSES {
        write(&licenses.join(file), text)?;
    }
    if let Some(icon) = &options.icon {
        copy(icon, &resources.join("AppIcon.icns"))?;
    }
    write(
        &contents.join("Info.plist"),
        &info_plist(name, &identifier, &versions, options.icon.is_some()),
    )
}

/// Signs the bundle from the inside out, and checks it.
///
/// Ad hoc, the loader and KosmicKrisp keep LunarG's signatures. With an
/// identity everything is signed with it, for the hardened runtime, which
/// notarization requires and which refuses a library of another team's.
fn sign(options: &Options, bundle: &Path) -> Result<(), String> {
    let identity = options.sign != "-";
    let frameworks = bundle.join("Contents/Frameworks");
    let one = |path: &Path, entitlements: Option<&Path>| {
        let mut args: Vec<&std::ffi::OsStr> =
            vec!["--force".as_ref(), "--sign".as_ref(), options.sign.as_ref()];
        if identity {
            args.extend(["--options", "runtime", "--timestamp"].map(std::ffi::OsStr::new));
        }
        if let Some(file) = entitlements {
            args.extend(["--entitlements".as_ref(), file.as_os_str()]);
        }
        args.push(path.as_os_str());
        tool("codesign", &args)
    };
    // What a download or the Finder left on a file, which codesign refuses.
    tool("xattr", &["-cr".as_ref(), bundle.as_os_str()])?;
    for (path, name) in entries(&frameworks)? {
        let name = Path::new(&name);
        let framework = name.extension().is_some_and(|e| e == "framework");
        if framework || (identity && !path.is_symlink()) {
            one(&path, None)?;
        }
    }
    one(bundle, options.entitlements.as_deref())?;
    tool(
        "codesign",
        &[
            "--verify".as_ref(),
            "--strict".as_ref(),
            "--deep".as_ref(),
            bundle.as_os_str(),
        ],
    )
}

fn io(what: &str, path: &Path, e: std::io::Error) -> String {
    format!("{what} {}: {e}", path.display())
}

fn read(path: &Path) -> Result<String, String> {
    std::fs::read_to_string(path).map_err(|e| io("reading", path, e))
}

fn write(path: &Path, text: &str) -> Result<(), String> {
    std::fs::write(path, text).map_err(|e| io("writing", path, e))
}

fn copy(from: &Path, to: &Path) -> Result<(), String> {
    std::fs::copy(from, to)
        .map(|_| ())
        .map_err(|e| io("copying", from, e))
}

/// What a directory holds, by name, in order.
fn entries(dir: &Path) -> Result<Vec<(PathBuf, std::ffi::OsString)>, String> {
    let mut all = Vec::new();
    for entry in std::fs::read_dir(dir).map_err(|e| io("reading", dir, e))? {
        let entry = entry.map_err(|e| io("reading", dir, e))?;
        all.push((entry.path(), entry.file_name()));
    }
    all.sort();
    Ok(all)
}

/// Copies a directory, its links as links, without the entries of its own
/// that `keep` refuses by name.
fn copy_tree(
    from: &Path,
    to: &Path,
    keep: &dyn Fn(&std::ffi::OsStr) -> bool,
) -> Result<(), String> {
    std::fs::create_dir_all(to).map_err(|e| io("creating", to, e))?;
    for (path, name) in entries(from)? {
        if !keep(&name) {
            continue;
        }
        let at = to.join(&name);
        if path.is_symlink() {
            let target = std::fs::read_link(&path).map_err(|e| io("reading", &path, e))?;
            link(&target, &at)?;
        } else if path.is_dir() {
            copy_tree(&path, &at, &|_| true)?;
        } else {
            copy(&path, &at)?;
        }
    }
    Ok(())
}

#[cfg(unix)]
fn link(target: impl AsRef<Path>, at: &Path) -> Result<(), String> {
    std::os::unix::fs::symlink(target, at).map_err(|e| io("linking", at, e))
}

/// Only a Mac gets this far; xtask is built on Windows too.
#[cfg(not(unix))]
fn link(_: impl AsRef<Path>, at: &Path) -> Result<(), String> {
    Err(format!("cannot link {} off Unix", at.display()))
}

fn tool(program: &str, args: &[&std::ffi::OsStr]) -> Result<(), String> {
    output(program, args).map(|_| ())
}

/// Runs one of the system's tools, quietly unless it fails: its stdout.
fn output(program: &str, args: &[&std::ffi::OsStr]) -> Result<String, String> {
    let output = Command::new(program)
        .args(args)
        .output()
        .map_err(|e| format!("running {program}: {e}"))?;
    if output.status.success() {
        Ok(String::from_utf8_lossy(&output.stdout).into_owned())
    } else {
        Err(format!(
            "{program} failed ({}): {}",
            output.status,
            String::from_utf8_lossy(&output.stderr).trim()
        ))
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    fn parsed(list: &[&str]) -> Result<Options, String> {
        parse(&list.iter().map(|s| (*s).to_owned()).collect::<Vec<_>>())
    }

    #[test]
    fn the_app_and_a_bundle_are_both_needed() {
        assert!(parsed(&["out/app"]).is_err());
        assert!(parsed(&["out/app", "App"]).is_err());
        assert!(parsed(&["a", "b.app", "c"]).is_err());
        assert!(parsed(&["a", "b.app", "--sign"]).is_err());
        assert!(parsed(&["a", "b.app", "--quiet"]).is_err());
        let o = parsed(&["out/app", "out/App.app"]).unwrap();
        assert_eq!((o.sign.as_str(), o.program), ("-", None));
        let o = parsed(&["a", "b.app", "--sign", "Developer ID Application: A B"]).unwrap();
        assert_eq!(o.sign, "Developer ID Application: A B");
    }

    #[test]
    fn an_identifier_is_checked() {
        assert!(parsed(&["a", "b.app", "--id", "org.some-one.app"]).is_ok());
        for bad in ["", "org..app", "org.a_b", "org/app", "a b"] {
            assert!(parsed(&["a", "b.app", "--id", bad]).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn versions_are_the_pubspecs_numbers() {
        let of = |json| {
            let (shown, build) = versions(json);
            format!("{shown} {build}")
        };
        assert_eq!(
            of(r#"{"app_name":"a","version":"1.2.3","build_number":"4","package_name":"a"}"#),
            "1.2.3 4"
        );
        assert_eq!(of(r#"{"version":"2.0.0-beta.1"}"#), "2.0.0 2.0.0");
        assert_eq!(
            of(r#"{"version":"1.0.1","build_number":"abc"}"#),
            "1.0.1 1.0.1"
        );
        assert_eq!(of(""), "1.0.0 1.0.0");
    }

    #[test]
    fn the_plist_escapes_what_it_is_given() {
        let text = info_plist("A & <B>", "org.a", &("1.0.0".into(), "1".into()), true);
        assert!(text.contains("<key>CFBundleName</key><string>A &amp; &lt;B&gt;</string>"));
        assert!(text.contains("<key>CFBundleIconFile</key>"));
    }

    #[test]
    fn the_drivers_manifest_is_read_and_written() {
        let text = icd_manifest("1.4.0");
        assert_eq!(json_string(&text, "api_version"), Some("1.4.0"));
        assert_eq!(
            json_string(&text, "library_path"),
            Some("../../../Frameworks/libvulkan_kosmickrisp.dylib")
        );
        assert_eq!(json_string("{}", "api_version"), None);
    }

    /// A whole bundle, made and signed, of this test's own program standing
    /// in for each of the binaries: what is checked is the layout, the
    /// signature and what is replaced.
    #[cfg(target_os = "macos")]
    #[test]
    fn a_bundle_is_laid_out_signed_and_replaced_whole() {
        let dir = std::env::temp_dir().join(format!("fl-bundle-test-{}", std::process::id()));
        let work = Work(dir.clone());
        let me = std::env::current_exe().unwrap();
        let (app, sdk) = (dir.join("app"), dir.join("sdk"));
        let assets = app.join("data/flutter_assets");
        for d in [
            app.join("lib/add.framework/Versions/A/Resources"),
            assets.join("native_assets/add.framework"),
            assets.join("fonts"),
            sdk.join("lib"),
            sdk.join("share/vulkan/icd.d"),
        ] {
            std::fs::create_dir_all(d).unwrap();
        }
        let framework = app.join("lib/add.framework");
        for binary in [
            app.join("lib/libapp.so"),
            framework.join("Versions/A/add"),
            sdk.join("lib/libvulkan.1.dylib"),
            sdk.join("lib/libvulkan_kosmickrisp.dylib"),
        ] {
            copy(&me, &binary).unwrap();
        }
        link("A", &framework.join("Versions/Current")).unwrap();
        link("Versions/Current/add", &framework.join("add")).unwrap();
        link("Versions/Current/Resources", &framework.join("Resources")).unwrap();
        for (file, text) in [
            (
                framework.join("Versions/A/Resources/Info.plist"),
                plist(
                    &[
                        ("CFBundleExecutable", "add"),
                        ("CFBundleIdentifier", "a.add"),
                    ],
                    "",
                ),
            ),
            (
                assets.join("version.json"),
                r#"{"version":"1.2.3","build_number":"4"}"#.into(),
            ),
            (assets.join("fonts/a.ttf"), "font".into()),
            (
                sdk.join("share/vulkan/icd.d/libkosmickrisp_icd.json"),
                icd_manifest("1.4.0"),
            ),
        ] {
            write(&file, &text).unwrap();
        }

        let out = dir.join("out/My App.app");
        let options = parsed(&[app.to_str().unwrap(), out.to_str().unwrap()]).unwrap();
        make(&options, &me, &sdk).unwrap();
        let contents = out.join("Contents");
        for file in [
            "MacOS/My App",
            "Frameworks/App.framework/App",
            "Frameworks/App.framework/Resources/flutter_assets/fonts/a.ttf",
            "Frameworks/add.framework/add",
            "Frameworks/libvulkan.dylib",
            "Resources/vulkan/icd.d/../../../Frameworks/libvulkan_kosmickrisp.dylib",
            "Resources/licenses/dart-LICENSE.txt",
        ] {
            assert!(contents.join(file).is_file(), "{file}");
        }
        assert!(!contents
            .join("Frameworks/App.framework/Resources/flutter_assets/native_assets")
            .exists());
        let info = read(&contents.join("Info.plist")).unwrap();
        assert!(
            info.contains("<string>com.example.my-app</string>"),
            "{info}"
        );
        assert!(info.contains("<key>CFBundleVersion</key><string>4</string>"));

        // Again over it: the old one is replaced, and nothing is left beside.
        write(&contents.join("stray"), "").unwrap();
        make(&options, &me, &sdk).unwrap();
        assert!(!contents.join("stray").exists());
        assert_eq!(entries(&dir.join("out")).unwrap().len(), 1);

        // One that fails leaves the one there as it was.
        let broken = Options {
            sign: "no such identity".into(),
            ..parsed(&[app.to_str().unwrap(), out.to_str().unwrap()]).unwrap()
        };
        assert!(make(&broken, &me, &sdk).is_err());
        assert!(contents.join("MacOS/My App").is_file());
        assert_eq!(entries(&dir.join("out")).unwrap().len(), 1);

        // What is not a bundle is not replaced.
        let other = dir.join("out/Other.app");
        std::fs::create_dir(&other).unwrap();
        let options = parsed(&[app.to_str().unwrap(), other.to_str().unwrap()]).unwrap();
        assert!(make(&options, &me, &sdk).is_err());
        assert!(other.is_dir());
        drop(work);
    }
}
