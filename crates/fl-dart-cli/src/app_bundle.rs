//! A macOS app bundle, `Name.app`, as `cargo xtask bundle-macos` lays one
//! out (#192): fl-dart is its program, and the app is where `flutter build
//! macos` puts it, in `Contents/Frameworks/App.framework`, its code assets'
//! frameworks beside that.
//!
//! The system opens a bundle with no arguments, so fl-dart given none from
//! inside one runs the bundle's app in a window. Given any it is the command
//! it always is, and `run-app` takes a bundle's directory too.

use std::path::{Path, PathBuf};
use std::sync::OnceLock;

/// A bundle's frameworks, if `path` is one with an app in it.
pub(crate) fn frameworks(path: &Path) -> Option<PathBuf> {
    let frameworks = path.join("Contents/Frameworks");
    frameworks
        .join("App.framework/App")
        .is_file()
        .then_some(frameworks)
}

/// The bundle's app, compiled.
pub(crate) fn program(path: &Path) -> Option<PathBuf> {
    Some(frameworks(path)?.join("App.framework/App"))
}

/// The app's asset bundle.
pub(crate) fn assets(path: &Path) -> Option<PathBuf> {
    let assets = frameworks(path)?.join("App.framework/Resources/flutter_assets");
    assets.is_dir().then_some(assets)
}

/// The bundle this process was opened as: the one its program is in, if it
/// was given no arguments.
pub(crate) fn opened() -> Option<&'static str> {
    static OPENED: OnceLock<Option<String>> = OnceLock::new();
    OPENED
        .get_or_init(|| {
            if std::env::args_os().len() > 1 {
                return None;
            }
            let program = std::env::current_exe().ok()?.canonicalize().ok()?;
            Some(around(&program)?.to_str()?.to_owned())
        })
        .as_deref()
}

/// The bundle `program` is the program of.
fn around(program: &Path) -> Option<&Path> {
    let macos = program.parent().filter(|d| d.ends_with("Contents/MacOS"))?;
    let bundle = macos.parent()?.parent()?;
    frameworks(bundle).map(|_| bundle)
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn a_bundle_is_known_by_its_layout() {
        let dir = std::env::temp_dir().join(format!("fl-app-bundle-{}", std::process::id()));
        let app = dir.join("A.app");
        let program_path = app.join("Contents/MacOS/A");
        let framework = app.join("Contents/Frameworks/App.framework");
        std::fs::create_dir_all(framework.join("Resources/flutter_assets")).unwrap();
        // No app in it yet.
        assert_eq!(around(&program_path), None);
        assert_eq!(program(&app), None);
        std::fs::write(framework.join("App"), "").unwrap();
        assert_eq!(around(&program_path), Some(app.as_path()));
        assert_eq!(program(&app), Some(framework.join("App")));
        assert_eq!(
            assets(&app),
            Some(framework.join("Resources/flutter_assets"))
        );
        assert_eq!(around(&app.join("Contents/bin/A")), None);
        assert_eq!(around(&dir.join("MacOS/A")), None);
        std::fs::remove_dir_all(&dir).unwrap();
        // This test is in no bundle.
        assert_eq!(opened(), None);
    }
}
