//! A Flutter app's asset bundle (brief M3 §2): the directory a Linux bundle
//! keeps as `data/flutter_assets`, read the way the engine reads it.
//!
//! Every read goes through the rules of the M3 review (§15): a key is a
//! relative path that stays inside the bundle after symlinks are resolved;
//! only regular files are read, and only up to a size limit. A key can come
//! from data the app received, so none of this assumes it was written by the
//! app's author.
//!
//! No VM, no dart:ui: the natives that serve `flutter/assets` and
//! `ImmutableBuffer` are fl-ui's, over this.

use std::fs::File;
use std::io::Read;
use std::path::{Component, Path, PathBuf};

/// The default largest file read: 256 MiB.
pub const DEFAULT_LIMIT: u64 = 256 << 20;

/// Why a read failed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AssetError {
    /// The key is not a relative path inside the bundle: empty, absolute,
    /// with a `..` or a NUL, or resolving outside it through a symlink.
    BadKey(String),
    /// Nothing is there.
    NotFound(String),
    /// Something is there, but not a regular file: a directory, a device,
    /// a FIFO.
    NotRegular(String),
    TooLarge {
        what: String,
        size: u64,
        limit: u64,
    },
    Io(String),
    /// `FontManifest.json` is not the shape the tool writes.
    Manifest(String),
    /// `NativeAssetsManifest.json` is not the shape the tool writes.
    NativeAssetsManifest(String),
}

impl std::fmt::Display for AssetError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            AssetError::BadKey(k) => write!(f, "not an asset key: {k:?}"),
            AssetError::NotFound(k) => write!(f, "no asset {k:?}"),
            AssetError::NotRegular(k) => write!(f, "{k:?} is not a regular file"),
            AssetError::TooLarge { what, size, limit } => {
                write!(f, "{what:?} is {size} bytes, over the {limit}-byte limit")
            }
            AssetError::Io(e) => write!(f, "{e}"),
            AssetError::Manifest(e) => write!(f, "FontManifest.json: {e}"),
            AssetError::NativeAssetsManifest(e) => write!(f, "NativeAssetsManifest.json: {e}"),
        }
    }
}

impl std::error::Error for AssetError {}

/// An asset bundle on disk.
#[derive(Debug, Clone)]
pub struct Bundle {
    /// Canonical: symlinks resolved, so a containment check compares like
    /// with like.
    root: PathBuf,
    limit: u64,
}

impl Bundle {
    /// The bundle at `dir`, read up to [`DEFAULT_LIMIT`] a file.
    pub fn open(dir: &Path) -> Result<Bundle, AssetError> {
        let root = dir
            .canonicalize()
            .map_err(|e| AssetError::Io(format!("{}: {e}", dir.display())))?;
        if !root.is_dir() {
            return Err(AssetError::Io(format!(
                "{}: not a directory",
                dir.display()
            )));
        }
        Ok(Bundle {
            root,
            limit: DEFAULT_LIMIT,
        })
    }

    /// The same bundle with another per-file limit.
    pub fn with_limit(self, limit: u64) -> Bundle {
        Bundle { limit, ..self }
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    /// The asset at `key`, as `flutter/assets` and `ImmutableBuffer.fromAsset`
    /// ask for it: the key exactly as dart:ui sends it, already URI-encoded,
    /// so not decoded here (the engine's `DirectoryAssetBundle` does not
    /// decode either).
    pub fn load(&self, key: &str) -> Result<Vec<u8>, AssetError> {
        let path = self.resolve(key)?;
        read_limited(&path, key, self.limit)
    }

    /// The path `key` names, checked: relative, no `..`, and inside the
    /// bundle once resolved.
    fn resolve(&self, key: &str) -> Result<PathBuf, AssetError> {
        let bad = || AssetError::BadKey(key.to_owned());
        if key.is_empty() || key.contains('\0') {
            return Err(bad());
        }
        let rel = Path::new(key);
        if !rel
            .components()
            .all(|c| matches!(c, Component::Normal(_) | Component::CurDir))
        {
            return Err(bad());
        }
        let joined = self.root.join(rel);
        let real = match joined.canonicalize() {
            Ok(p) => p,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                return Err(AssetError::NotFound(key.to_owned()))
            }
            Err(e) => return Err(AssetError::Io(format!("{key:?}: {e}"))),
        };
        // A symlink inside the bundle may point anywhere; its target must
        // still be in the bundle.
        if !real.starts_with(&self.root) {
            return Err(bad());
        }
        Ok(real)
    }

    /// The keys of the bundle's compiled shaders, sorted: every `.frag` file
    /// whose first eight bytes carry impellerc's `IPLR` identifier, which is
    /// what `flutter build` writes a `shaders:` entry as, under its own key.
    ///
    /// Found by walking the bundle rather than by `AssetManifest.bin`, which
    /// lists a shader as it lists any asset; the identifier is what marks one
    /// either way. Only the eight bytes are read. Symlinks are not followed,
    /// so the walk stays inside the bundle, and a bundle deeper than 32
    /// directories or larger than 100,000 entries is walked no further.
    pub fn runtime_stages(&self) -> Vec<String> {
        self.files(|path| {
            path.extension().is_some_and(|e| e == "frag") && identified(path, b"IPLR")
        })
    }

    /// The keys of the bundle's Flutter GPU shader bundles, sorted, found as
    /// [`Bundle::runtime_stages`] are: every `.shaderbundle` file with
    /// impellerc's `IPSB` identifier. One an application keeps under another
    /// name is not found.
    pub fn shader_bundles(&self) -> Vec<String> {
        self.files(|path| {
            path.extension().is_some_and(|e| e == "shaderbundle") && identified(path, b"IPSB")
        })
    }

    /// The keys of the bundle's regular files that `wanted` takes, sorted.
    fn files(&self, wanted: impl Fn(&Path) -> bool) -> Vec<String> {
        const MAX_DEPTH: usize = 32;
        const MAX_ENTRIES: usize = 100_000;
        let mut found = Vec::new();
        let mut entries = 0usize;
        let mut dirs = vec![(self.root.clone(), 0usize)];
        while let Some((dir, depth)) = dirs.pop() {
            let Ok(read) = std::fs::read_dir(&dir) else {
                continue;
            };
            for entry in read.flatten() {
                entries += 1;
                if entries > MAX_ENTRIES {
                    found.sort();
                    return found;
                }
                let path = entry.path();
                let Ok(meta) = entry.file_type() else {
                    continue;
                };
                if meta.is_dir() {
                    if depth < MAX_DEPTH {
                        dirs.push((path, depth + 1));
                    }
                } else if meta.is_file() && wanted(&path) {
                    if let Some(key) = path.strip_prefix(&self.root).ok().and_then(|k| k.to_str()) {
                        found.push(key.replace(std::path::MAIN_SEPARATOR, "/"));
                    }
                }
            }
        }
        found.sort();
        found
    }

    /// The font families `FontManifest.json` declares, in order. No manifest
    /// is no fonts. Only names and asset keys: the bytes are read when a
    /// family is first used, not before `main`.
    pub fn fonts(&self) -> Result<Vec<FontFamily>, AssetError> {
        match self.load("FontManifest.json") {
            Ok(bytes) => parse_font_manifest(&bytes),
            Err(AssetError::NotFound(_)) => Ok(Vec::new()),
            Err(e) => Err(e),
        }
    }

    /// The code assets `NativeAssetsManifest.json` maps for `target`, as the
    /// engine's `NativeAssetsManager` reads them at start-up. No manifest is
    /// no assets.
    pub fn native_assets(&self, target: &str) -> Result<NativeAssetMap, AssetError> {
        match self.load("NativeAssetsManifest.json") {
            Ok(bytes) => parse_native_assets_manifest(&bytes, target),
            Err(AssetError::NotFound(_)) => Ok(NativeAssetMap::new()),
            Err(e) => Err(e),
        }
    }
}

/// A regular file at `path`, up to `limit` bytes: what
/// `ImmutableBuffer.fromFilePath` reads. Any path, as `dart:io` already
/// allows the app; the regular-file and size rules still hold, so a device
/// or a FIFO is refused rather than read forever.
pub fn read_file(path: &Path, limit: u64) -> Result<Vec<u8>, AssetError> {
    let shown = path.display().to_string();
    match std::fs::metadata(path) {
        Ok(_) => read_limited(path, &shown, limit),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Err(AssetError::NotFound(shown)),
        Err(e) => Err(AssetError::Io(format!("{shown}: {e}"))),
    }
}

/// Reads a regular file of at most `limit` bytes. The type is checked
/// before opening, so a FIFO is refused rather than blocking the open, and
/// again on the open file, with the size, so a file swapped in between is
/// not read unchecked. The size is enforced while reading too, so a file
/// that grows is still cut off at the limit.
fn read_limited(path: &Path, what: &str, limit: u64) -> Result<Vec<u8>, AssetError> {
    let io = |e: std::io::Error| AssetError::Io(format!("{what:?}: {e}"));
    let not_regular = || AssetError::NotRegular(what.to_owned());
    if !std::fs::metadata(path).map_err(io)?.is_file() {
        return Err(not_regular());
    }
    let file = File::open(path).map_err(io)?;
    let meta = file.metadata().map_err(io)?;
    if !meta.is_file() {
        return Err(not_regular());
    }
    let too_large = |size| AssetError::TooLarge {
        what: what.to_owned(),
        size,
        limit,
    };
    if meta.len() > limit {
        return Err(too_large(meta.len()));
    }
    let mut bytes = Vec::new();
    bytes
        .try_reserve(usize::try_from(meta.len()).unwrap_or(usize::MAX))
        .map_err(|e| AssetError::Io(format!("{what:?}: {e}")))?;
    file.take(limit.saturating_add(1))
        .read_to_end(&mut bytes)
        .map_err(io)?;
    if bytes.len() as u64 > limit {
        return Err(too_large(bytes.len() as u64));
    }
    Ok(bytes)
}

/// An asset id (`package:foo/foo.dart`) and where its library is, as the
/// manifest gives it: a kind (`absolute`, `relative`, `system`, `process`,
/// `executable`), then a path for the first three.
pub type NativeAssetMap = std::collections::HashMap<String, Vec<String>>;

/// The manifest's name for the platform this is built for, `linux_x64` and
/// the like (the engine's `kTarget`, `assets/native_assets.cc`); on macOS
/// `macos_arm64` or `macos_x64`.
pub const NATIVE_ASSETS_TARGET: &str = if cfg!(target_os = "macos") {
    if cfg!(target_arch = "aarch64") {
        "macos_arm64"
    } else {
        "macos_x64"
    }
} else if cfg!(target_arch = "x86_64") {
    "linux_x64"
} else if cfg!(target_arch = "aarch64") {
    "linux_arm64"
} else if cfg!(target_arch = "riscv64") {
    "linux_riscv64"
} else if cfg!(target_arch = "arm") {
    "linux_arm"
} else if cfg!(target_arch = "x86") {
    "linux_ia32"
} else {
    "linux_unknown"
};

/// `{"format-version": [1,0,0], "native-assets": {"<target>": {"<id>":
/// ["absolute", "libfoo.so"]}}}`, as the flutter tool writes it beside the
/// fonts, `target`'s entries. A manifest with nothing for `target` maps
/// nothing: the tool writes an empty `native-assets` for an app with no code
/// assets.
pub fn parse_native_assets_manifest(
    bytes: &[u8],
    target: &str,
) -> Result<NativeAssetMap, AssetError> {
    use serde_json::Value;
    let bad = |what: &str| AssetError::NativeAssetsManifest(what.to_owned());
    let v: Value = serde_json::from_slice(bytes)
        .map_err(|e| AssetError::NativeAssetsManifest(e.to_string()))?;
    let all = v
        .get("native-assets")
        .and_then(Value::as_object)
        .ok_or_else(|| bad("no native-assets object"))?;
    let Some(mapping) = all.get(target) else {
        return Ok(NativeAssetMap::new());
    };
    let mapping = mapping
        .as_object()
        .ok_or_else(|| bad("a target that is not an object"))?;
    mapping
        .iter()
        .map(|(id, path)| {
            let path = path
                .as_array()
                .and_then(|p| {
                    p.iter()
                        .map(|e| e.as_str().map(str::to_owned))
                        .collect::<Option<Vec<_>>>()
                })
                .ok_or_else(|| bad(&format!("{id}: not a list of strings")))?;
            Ok((id.clone(), path))
        })
        .collect()
}

/// One family of `FontManifest.json`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FontFamily {
    pub family: String,
    pub fonts: Vec<FontAsset>,
}

/// One face of a family: its asset key and what the manifest says of it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FontAsset {
    pub asset: String,
    /// 100 to 900, as `pubspec.yaml` gives it.
    pub weight: Option<u16>,
    /// `"italic"`, or absent for normal.
    pub style: Option<String>,
}

/// `[{"family": …, "fonts": [{"asset": …, "weight": …, "style": …}]}]`, as
/// the flutter tool writes it.
pub fn parse_font_manifest(bytes: &[u8]) -> Result<Vec<FontFamily>, AssetError> {
    use serde_json::Value;
    let bad = |what: &str| AssetError::Manifest(what.to_owned());
    let v: Value =
        serde_json::from_slice(bytes).map_err(|e| AssetError::Manifest(e.to_string()))?;
    let families = v.as_array().ok_or_else(|| bad("not a list"))?;
    families
        .iter()
        .map(|f| {
            let family = f
                .get("family")
                .and_then(Value::as_str)
                .ok_or_else(|| bad("a family without a name"))?
                .to_owned();
            let fonts = f
                .get("fonts")
                .and_then(Value::as_array)
                .ok_or_else(|| bad("a family without fonts"))?
                .iter()
                .map(|font| {
                    Ok(FontAsset {
                        asset: font
                            .get("asset")
                            .and_then(Value::as_str)
                            .ok_or_else(|| bad("a font without an asset"))?
                            .to_owned(),
                        weight: font
                            .get("weight")
                            .and_then(Value::as_u64)
                            .and_then(|w| u16::try_from(w).ok()),
                        style: font.get("style").and_then(Value::as_str).map(str::to_owned),
                    })
                })
                .collect::<Result<_, AssetError>>()?;
            Ok(FontFamily { family, fonts })
        })
        .collect()
}

/// Whether the file at `path` starts as an impellerc flatbuffer does: a
/// root offset, then `identifier`.
fn identified(path: &Path, identifier: &[u8; 4]) -> bool {
    use std::io::Read;
    let mut head = [0u8; 8];
    std::fs::File::open(path)
        .and_then(|mut f| f.read_exact(&mut head))
        .is_ok()
        && &head[4..] == identifier
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use super::*;

    /// A bundle in a fresh directory under the system temp dir.
    fn bundle(name: &str) -> (PathBuf, Bundle) {
        let dir = std::env::temp_dir().join(format!("fl-assets-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("fonts")).unwrap();
        std::fs::write(dir.join("fonts/a.ttf"), b"font").unwrap();
        std::fs::write(dir.join("with space.txt"), b"spaced").unwrap();
        let b = Bundle::open(&dir).unwrap();
        (dir, b)
    }

    #[test]
    fn loads_keys_inside_the_bundle() {
        let (_d, b) = bundle("load");
        assert_eq!(b.load("fonts/a.ttf").unwrap(), b"font");
        assert_eq!(b.load("./fonts/a.ttf").unwrap(), b"font");
        assert_eq!(b.load("with space.txt").unwrap(), b"spaced");
        assert!(matches!(
            b.load("fonts/none.ttf"),
            Err(AssetError::NotFound(_))
        ));
    }

    /// Only a `.frag` that is a compiled shader is one: not another file
    /// with the identifier, and not a `.frag` that is still source.
    #[test]
    fn runtime_stages_are_the_compiled_shaders() {
        let (dir, b) = bundle("stages");
        let iplr = b"\x0c\0\0\0IPLR rest";
        std::fs::create_dir_all(dir.join("shaders/deep")).unwrap();
        std::fs::write(dir.join("shaders/a.frag"), iplr).unwrap();
        std::fs::write(dir.join("shaders/deep/b.frag"), iplr).unwrap();
        std::fs::write(dir.join("shaders/source.frag"), b"#version 460 core").unwrap();
        std::fs::write(dir.join("shaders/short.frag"), b"IPLR").unwrap();
        std::fs::write(dir.join("shaders/c.bin"), iplr).unwrap();
        assert_eq!(
            b.runtime_stages(),
            ["shaders/a.frag", "shaders/deep/b.frag"]
        );
    }

    #[test]
    fn keys_cannot_leave_the_bundle() {
        let (d, b) = bundle("escape");
        for key in [
            "",
            "/etc/passwd",
            "../outside",
            "fonts/../../outside",
            "fonts/a.ttf\0",
        ] {
            assert!(matches!(b.load(key), Err(AssetError::BadKey(_))), "{key:?}");
        }
        // A symlink inside that points outside. On Unix: Windows makes one
        // only for a user with the privilege to, which a test cannot count on.
        #[cfg(unix)]
        {
            let outside = d.with_extension("outside");
            std::fs::write(&outside, b"secret").unwrap();
            std::os::unix::fs::symlink(&outside, d.join("link")).unwrap();
            assert!(matches!(b.load("link"), Err(AssetError::BadKey(_))));
            let _ = std::fs::remove_file(outside);
        }
        #[cfg(not(unix))]
        let _ = d;
    }

    #[test]
    fn only_regular_files_within_the_limit() {
        let (d, b) = bundle("limits");
        assert!(matches!(b.load("fonts"), Err(AssetError::NotRegular(_))));
        std::fs::write(d.join("big"), vec![0u8; 100]).unwrap();
        let small = b.clone().with_limit(99);
        assert!(matches!(
            small.load("big"),
            Err(AssetError::TooLarge {
                size: 100,
                limit: 99,
                ..
            })
        ));
        assert_eq!(b.load("big").unwrap().len(), 100);
        // A device is not read, however small its claimed size.
        #[cfg(unix)]
        assert!(matches!(
            read_file(Path::new("/dev/zero"), 1 << 20),
            Err(AssetError::NotRegular(_))
        ));
    }

    #[test]
    fn reads_the_manifest_the_tool_writes() {
        let m =
            br#"[{"family":"MaterialIcons","fonts":[{"asset":"fonts/MaterialIcons-Regular.otf"}]},
            {"family":"Roboto","fonts":[{"asset":"fonts/Roboto-Bold.ttf","weight":700},
            {"asset":"fonts/Roboto-Italic.ttf","style":"italic"}]}]"#;
        let f = parse_font_manifest(m).unwrap();
        assert_eq!(f.len(), 2);
        assert_eq!(f[0].family, "MaterialIcons");
        assert_eq!(f[1].fonts[0].weight, Some(700));
        assert_eq!(f[1].fonts[1].style.as_deref(), Some("italic"));
        assert!(parse_font_manifest(b"{}").is_err());
        assert!(parse_font_manifest(br#"[{"fonts":[]}]"#).is_err());
    }

    #[test]
    fn no_manifest_is_no_fonts() {
        let (_d, b) = bundle("nofonts");
        assert_eq!(b.fonts().unwrap(), Vec::new());
    }

    #[test]
    fn reads_the_native_assets_manifest_the_tool_writes() {
        let m = br#"{"format-version":[1,0,0],"native-assets":{"linux_x64":
            {"package:firebase_ffi/src/ffi/firebase_ffi_asset.dart":["absolute","libfirebase_ffi.so"],
             "package:p/q.dart":["process"]}}}"#;
        let a = parse_native_assets_manifest(m, "linux_x64").unwrap();
        assert_eq!(
            a["package:firebase_ffi/src/ffi/firebase_ffi_asset.dart"],
            ["absolute", "libfirebase_ffi.so"]
        );
        assert_eq!(a["package:p/q.dart"], ["process"]);
        // Another target's entries are not this one's.
        assert!(parse_native_assets_manifest(m, "linux_arm64")
            .unwrap()
            .is_empty());
        let none = br#"{"format-version":[1,0,0],"native-assets":{}}"#;
        assert!(parse_native_assets_manifest(none, "linux_x64")
            .unwrap()
            .is_empty());
        assert!(parse_native_assets_manifest(b"[]", "linux_x64").is_err());
        let bad = br#"{"native-assets":{"linux_x64":{"package:p/q.dart":["absolute",1]}}}"#;
        assert!(parse_native_assets_manifest(bad, "linux_x64").is_err());
    }

    #[test]
    fn no_native_assets_manifest_is_no_assets() {
        let (_d, b) = bundle("noassets");
        assert!(b.native_assets(NATIVE_ASSETS_TARGET).unwrap().is_empty());
    }
}
