//! Finds the system's fonts, reading of each file only what names it.
//!
//! fontdb's own scan reads every font file whole to learn its families,
//! its weight and its style, which are a few kilobytes of it: hundreds of
//! megabytes from storage at an app's first system font, where a desktop
//! has hundreds of fonts (#330). This one reads a file's table directory
//! and the three tables fontdb looks at (`name`, `OS/2`, `post`), hands
//! fontdb those alone as a font of that much, and keeps what it made of
//! them under the file's path. A file that cannot be read that way is read
//! whole by fontdb, as before, so what is found is what fontdb finds, with
//! two differences: a file reached by two names is read once, and a
//! collection that states more faces than [`FACES_LIMIT`] is not read.
//!
//! The directories are fontdb's (`Database::load_system_fonts`), which it
//! gives no way to walk without reading: those of fontconfig's
//! configuration on Linux, and the fixed ones of Windows, macOS and
//! Android.

use std::collections::HashSet;
use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};

use fontdb::{Database, Source};

/// A `name` table longer than this and the file is read whole instead: one
/// is a few kilobytes, and no size a file states is believed.
const NAME_LIMIT: u32 = 1 << 20;

/// The tables fontdb's `parse_face_info` reads, in the order a table
/// directory lists them, by tag, and the most of each that is read: all of
/// `name`, and of the others what fontdb looks at, which is the whole of an
/// `OS/2` of the latest version and the two fields of `post`.
const TABLES: [([u8; 4], u32); 3] = [(*b"OS/2", 100), (*b"name", NAME_LIMIT), (*b"post", 16)];

/// More of a file's tables than this, all its faces together, and it is
/// read whole instead; as it is past its own length, which faces that
/// share their tables can state many times over.
const READ_LIMIT: u64 = 8 << 20;

/// More faces in a collection than this and it is not read; more tables in
/// a face and the file is read whole instead.
const FACES_LIMIT: u32 = 1024;
const TABLE_COUNT_LIMIT: u16 = 1024;

/// The system's fonts: each face's names and style, and where it is.
pub(crate) fn system_fonts() -> Database {
    let mut db = Database::new();
    let mut seen = HashSet::new();
    system_dirs(&mut db, &mut seen);
    db
}

#[cfg(target_os = "android")]
fn system_dirs(db: &mut Database, seen: &mut HashSet<PathBuf>) {
    load_dir(db, Path::new(crate::font::ANDROID_FONTS), seen);
}

#[cfg(target_os = "windows")]
fn system_dirs(db: &mut Database, seen: &mut HashSet<PathBuf>) {
    match std::env::var_os("SYSTEMROOT") {
        Some(root) => load_dir(db, &Path::new(&root).join("Fonts"), seen),
        None => load_dir(db, Path::new("C:\\Windows\\Fonts\\"), seen),
    }
    if let Some(home) = std::env::var_os("USERPROFILE") {
        let home = Path::new(&home);
        load_dir(
            db,
            &home.join("AppData\\Local\\Microsoft\\Windows\\Fonts"),
            seen,
        );
        load_dir(
            db,
            &home.join("AppData\\Roaming\\Microsoft\\Windows\\Fonts"),
            seen,
        );
    }
}

#[cfg(any(target_os = "macos", target_os = "ios"))]
fn system_dirs(db: &mut Database, seen: &mut HashSet<PathBuf>) {
    load_dir(db, Path::new("/Library/Fonts"), seen);
    load_dir(db, Path::new("/System/Library/Fonts"), seen);
    // Downloadable fonts, whose place varies by release.
    if let Ok(dir) = std::fs::read_dir("/System/Library/AssetsV2") {
        for entry in dir.flatten() {
            let name = entry.file_name();
            if name
                .to_string_lossy()
                .starts_with("com_apple_MobileAsset_Font")
            {
                load_dir(db, &entry.path(), seen);
            }
        }
    }
    load_dir(db, Path::new("/Network/Library/Fonts"), seen);
    if let Some(home) = std::env::var_os("HOME") {
        load_dir(db, &Path::new(&home).join("Library/Fonts"), seen);
    }
}

#[cfg(all(
    unix,
    not(any(target_os = "macos", target_os = "ios", target_os = "android"))
))]
fn system_dirs(db: &mut Database, seen: &mut HashSet<PathBuf>) {
    if fontconfig_dirs(db, seen) {
        return;
    }
    // No configuration to be read: where fonts usually are.
    load_dir(db, Path::new("/usr/share/fonts/"), seen);
    load_dir(db, Path::new("/usr/local/share/fonts/"), seen);
    if let Some(home) = std::env::var_os("HOME") {
        let home = Path::new(&home);
        load_dir(db, &home.join(".fonts"), seen);
        load_dir(db, &home.join(".local/share/fonts"), seen);
    }
}

#[cfg(not(any(
    unix,
    target_os = "windows",
    target_os = "macos",
    target_os = "ios",
    target_os = "android"
)))]
fn system_dirs(_db: &mut Database, _seen: &mut HashSet<PathBuf>) {}

/// The directories fontconfig's configuration names, and the families it
/// prefers for the generic names; false if it names none.
#[cfg(all(
    unix,
    not(any(target_os = "macos", target_os = "ios", target_os = "android"))
))]
fn fontconfig_dirs(db: &mut Database, seen: &mut HashSet<PathBuf>) -> bool {
    let mut config = fontconfig_parser::FontConfig::default();
    let home = std::env::var_os("HOME");
    if let Some(file) = std::env::var_os("FONTCONFIG_FILE") {
        let _ = config.merge_config(Path::new(&file));
    } else {
        // `$XDG_CONFIG_HOME`, which is `$HOME/.config` when unset.
        let user = std::env::var_os("XDG_CONFIG_HOME")
            .map(PathBuf::from)
            .or_else(|| home.as_ref().map(|h| Path::new(h).join(".config")));
        let read_global = match user {
            Some(p) => config
                .merge_config(&p.join("fontconfig/fonts.conf"))
                .is_err(),
            None => true,
        };
        if read_global {
            let _ = config.merge_config(Path::new("/etc/fonts/local.conf"));
        }
        let _ = config.merge_config(Path::new("/etc/fonts/fonts.conf"));
    }
    for alias in config.aliases {
        let name = alias
            .prefer
            .first()
            .or_else(|| alias.accept.first())
            .or_else(|| alias.default.first());
        let Some(name) = name else {
            continue;
        };
        match alias.alias.to_lowercase().as_str() {
            "serif" => db.set_serif_family(name),
            "sans-serif" | "sans serif" => db.set_sans_serif_family(name),
            "monospace" => db.set_monospace_family(name),
            "cursive" => db.set_cursive_family(name),
            "fantasy" => db.set_fantasy_family(name),
            _ => {}
        }
    }
    if config.dirs.is_empty() {
        return false;
    }
    for dir in config.dirs {
        let path = match (dir.path.strip_prefix("~"), &home) {
            (Ok(rest), Some(home)) => Path::new(home).join(rest),
            (Ok(_), None) => continue,
            (Err(_), _) => dir.path,
        };
        load_dir(db, &path, seen);
    }
    true
}

/// The fonts in `dir` and the directories under it, each file once however
/// many names reach it: `seen` is the real paths of those read so far.
pub(crate) fn load_dir(db: &mut Database, dir: &Path, seen: &mut HashSet<PathBuf>) {
    // The real path, once for the directory: an entry of it that is no
    // link has its own from that.
    if let Ok(dir) = std::fs::canonicalize(dir) {
        if seen.insert(dir.clone()) {
            load_real_dir(db, &dir, seen);
        }
    }
}

/// [`load_dir`], of a directory by its real path, not seen before.
fn load_real_dir(db: &mut Database, dir: &Path, seen: &mut HashSet<PathBuf>) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let Ok(kind) = entry.file_type() else {
            continue;
        };
        let (path, is_dir, is_file) = if kind.is_symlink() {
            // Followed: a loop of links is a directory seen before, and a
            // link to nothing is no entry.
            let Ok(path) = std::fs::canonicalize(entry.path()) else {
                continue;
            };
            let Ok(kind) = std::fs::metadata(&path) else {
                continue;
            };
            (path, kind.is_dir(), kind.is_file())
        } else {
            (dir.join(entry.file_name()), kind.is_dir(), kind.is_file())
        };
        if is_dir {
            if seen.insert(path.clone()) {
                load_real_dir(db, &path, seen);
            }
        } else if is_file && is_font(&path) && seen.insert(path.clone()) {
            load_file(db, &path);
        }
    }
}

/// fontdb's test of a file's name.
fn is_font(path: &Path) -> bool {
    matches!(
        path.extension().and_then(|e| e.to_str()),
        Some("ttf" | "ttc" | "TTF" | "TTC" | "otf" | "otc" | "OTF" | "OTC")
    )
}

/// The faces of the font file at `path`, from its naming tables alone
/// where they can be read apart, and from the whole of it where not.
pub(crate) fn load_file(db: &mut Database, path: &Path) {
    match faces(path) {
        Found::Faces(faces) => {
            for info in faces {
                db.push_face_info(info);
            }
        }
        // Not a file this reads: fontdb's answer, whatever it is.
        Found::ReadWhole => {
            let _ = db.load_font_file(path);
        }
        Found::Refused => {}
    }
}

/// What [`faces`] makes of a file.
enum Found {
    /// Its faces, as fontdb knows them from the whole file.
    Faces(Vec<fontdb::FaceInfo>),
    /// Not read as a font is laid out, or more to read than this reads:
    /// fontdb is to read it whole.
    ReadWhole,
    /// A collection of more faces than any has: not read at all, where
    /// fontdb would try each face it states, four thousand million of
    /// them if it says so.
    Refused,
}

/// The faces of the file at `path`, each parsed by fontdb from a font of
/// its naming tables and no others.
fn faces(path: &Path) -> Found {
    read_faces(path).unwrap_or(Found::ReadWhole)
}

fn read_faces(path: &Path) -> Option<Found> {
    let mut file = File::open(path).ok()?;
    let length = file.metadata().ok()?.len();
    // What may be read of it in all: a file whose faces share their
    // tables states many times its size, and is read whole instead, which
    // is its size.
    let mut left = length.min(READ_LIMIT);
    let mut head = [0u8; 12];
    read_at(&mut file, 0, &mut head)?;
    let mut found = Vec::new();
    let mut parse = |index: u32, tables: Vec<u8>| {
        // As a font of one face in memory; kept as the face it is of the
        // file. No name fontdb can read is no face, as it has none of the
        // whole file either.
        let mut one = Database::new();
        one.load_font_data(tables);
        let info = one.faces().next().cloned();
        if let Some(mut info) = info {
            info.source = Source::File(path.to_path_buf());
            info.index = index;
            found.push(info);
        }
    };
    if &head[..4] != b"ttcf" {
        let tables = face_tables(&mut file, 0, length, &mut left)?;
        parse(0, tables);
        return Some(Found::Faces(found));
    }
    let faces = u32::from_be_bytes([head[8], head[9], head[10], head[11]]);
    if faces > FACES_LIMIT {
        return Some(Found::Refused);
    }
    let mut offsets = vec![0u8; 4 * faces as usize];
    file.read_exact(&mut offsets).ok()?;
    // Where the header ends: a face said to begin within it is none.
    let header = 12 + 4 * u64::from(faces);
    for (at, index) in offsets.chunks_exact(4).zip(0u32..) {
        let at = u64::from(u32::from_be_bytes([at[0], at[1], at[2], at[3]]));
        if at < header {
            continue;
        }
        let mut magic = [0u8; 4];
        // A face the file ends before, or that is a collection itself, is
        // none to fontdb, and the rest of them still are.
        if read_at(&mut file, at, &mut magic).is_none() || &magic == b"ttcf" {
            continue;
        }
        let tables = face_tables(&mut file, at, length, &mut left)?;
        parse(index, tables);
    }
    Some(Found::Faces(found))
}

/// A font of the naming tables of the face whose table directory is at
/// `at` in `file`, which is `length` long: of each as much as fontdb
/// reads. `left` is how much more may be read of the file's tables, and
/// `None` is that this was not read: for more than that, or a table past
/// a limit, or a file that is not as it says.
fn face_tables(file: &mut File, at: u64, length: u64, left: &mut u64) -> Option<Vec<u8>> {
    let mut head = [0u8; 12];
    read_at(file, at, &mut head)?;
    let count = u16::from_be_bytes([head[4], head[5]]);
    if count > TABLE_COUNT_LIMIT {
        return None;
    }
    let mut records = vec![0u8; 16 * usize::from(count)];
    file.read_exact(&mut records).ok()?;
    let mut found: Vec<([u8; 4], Vec<u8>)> = Vec::with_capacity(TABLES.len());
    for (tag, most) in TABLES {
        let Some(record) = record_of(&records, tag) else {
            continue;
        };
        let offset = u32::from_be_bytes([record[8], record[9], record[10], record[11]]);
        let stated = u32::from_be_bytes([record[12], record[13], record[14], record[15]]);
        // Past the file's end: no table to fontdb, which slices the file.
        if u64::from(offset) + u64::from(stated) > length {
            continue;
        }
        let read = stated.min(most);
        if stated > most && most == NAME_LIMIT {
            return None;
        }
        *left = left.checked_sub(u64::from(read))?;
        let mut table = vec![0u8; read as usize];
        read_at(file, u64::from(offset), &mut table)?;
        found.push((tag, table));
    }
    // The header and directory of a font of these tables, and the tables.
    let count = u16::try_from(found.len()).ok()?;
    let mut font = Vec::with_capacity(
        12 + 16 * found.len() + found.iter().map(|(_, t)| t.len()).sum::<usize>(),
    );
    font.extend_from_slice(&head[..4]);
    font.extend_from_slice(&count.to_be_bytes());
    // The search hints: unread by fontdb, which counts for itself.
    font.extend_from_slice(&[0; 6]);
    let mut at = 12 + 16 * found.len();
    for (tag, table) in &found {
        font.extend_from_slice(tag);
        // The checksum: unchecked.
        font.extend_from_slice(&[0; 4]);
        font.extend_from_slice(&u32::try_from(at).ok()?.to_be_bytes());
        font.extend_from_slice(&u32::try_from(table.len()).ok()?.to_be_bytes());
        at += table.len();
    }
    for (_, table) in &found {
        font.extend_from_slice(table);
    }
    Some(font)
}

/// The record of the table `tag` among a directory's `records`, of 16
/// bytes each: found as fontdb finds it, by its own binary search, so that
/// a directory out of order, or with a tag twice, gives the record fontdb
/// would read or none where it would find none.
fn record_of(records: &[u8], tag: [u8; 4]) -> Option<&[u8]> {
    let record = |i: usize| records.get(16 * i..16 * i + 16);
    let mut size = records.len() / 16;
    if size == 0 {
        return None;
    }
    let mut base = 0;
    while size > 1 {
        let half = size / 2;
        let mid = base + half;
        if record(mid)?[..4] <= tag[..] {
            base = mid;
        }
        size -= half;
    }
    record(base).filter(|r| r[..4] == tag)
}

/// Fills `into` from `at` in `file`, or `None` if it has not that much.
fn read_at(file: &mut File, at: u64, into: &mut [u8]) -> Option<()> {
    file.seek(SeekFrom::Start(at)).ok()?;
    file.read_exact(into).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// What is known of a face, by its file and its index in it.
    fn known(db: &Database) -> Vec<String> {
        let mut seen = HashSet::new();
        db.faces()
            .filter_map(|f| {
                let Source::File(path) = &f.source else {
                    return None;
                };
                let path = std::fs::canonicalize(path).ok()?;
                // fontdb reads a file again by each name that reaches it.
                seen.insert((path.clone(), f.index)).then(|| {
                    format!(
                        "{} {} {:?} {} {:?} {:?} {:?} {}",
                        path.display(),
                        f.index,
                        f.families,
                        f.post_script_name,
                        f.style,
                        f.weight,
                        f.stretch,
                        f.monospaced
                    )
                })
            })
            .collect()
    }

    /// Reading a file's naming tables alone finds of this system's fonts
    /// what fontdb finds reading each whole: the same faces, in the same
    /// order, with the same names, and the same generic families. On a
    /// system with no fonts there is nothing to compare, and it passes.
    #[test]
    fn the_scan_finds_what_fontdb_finds() {
        let ours = system_fonts();
        let mut theirs = Database::new();
        theirs.load_system_fonts();
        let (ours_known, theirs_known) = (known(&ours), known(&theirs));
        assert_eq!(ours_known.len(), theirs_known.len());
        for (a, b) in ours_known.iter().zip(&theirs_known) {
            assert_eq!(a, b);
        }
        // Each of ours once.
        assert_eq!(ours.faces().count(), ours_known.len());
        for family in [
            fontdb::Family::Serif,
            fontdb::Family::SansSerif,
            fontdb::Family::Monospace,
            fontdb::Family::Cursive,
            fontdb::Family::Fantasy,
        ] {
            assert_eq!(ours.family_name(&family), theirs.family_name(&family));
        }
    }

    /// One line a face: what fontdb knows of it.
    fn faces_of(db: &Database) -> Vec<String> {
        db.faces()
            .map(|f| {
                format!(
                    "{} {:?} {} {:?} {:?} {:?} {}",
                    f.index,
                    f.families,
                    f.post_script_name,
                    f.style,
                    f.weight,
                    f.stretch,
                    f.monospaced
                )
            })
            .collect()
    }

    /// A directory of this test's own, gone when it is dropped.
    struct Dir(PathBuf);

    impl Dir {
        fn new(name: &str) -> Dir {
            let dir = std::env::temp_dir().join(format!("fl-text-{name}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).unwrap();
            Dir(dir)
        }

        fn file(&self, name: &str, bytes: &[u8]) -> PathBuf {
            let path = self.0.join(name);
            std::fs::write(&path, bytes).unwrap();
            path
        }
    }

    impl Drop for Dir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    /// A `name` table of a family and a PostScript name.
    fn name_table(family: &str, post_script: &str) -> Vec<u8> {
        let utf16 = |s: &str| -> Vec<u8> { s.encode_utf16().flat_map(u16::to_be_bytes).collect() };
        let (family, post_script) = (utf16(family), utf16(post_script));
        let mut t = Vec::new();
        for v in [0u16, 2, 6 + 2 * 12] {
            t.extend_from_slice(&v.to_be_bytes());
        }
        let mut at = 0;
        for (id, s) in [(1u16, &family), (6, &post_script)] {
            // Windows, Unicode BMP, English of the United States.
            for v in [3u16, 1, 0x0409, id, s.len() as u16, at] {
                t.extend_from_slice(&v.to_be_bytes());
            }
            at += s.len() as u16;
        }
        t.extend_from_slice(&family);
        t.extend_from_slice(&post_script);
        t
    }

    /// An `OS/2` table of the first version, of a weight.
    fn os2_table(weight: u16) -> Vec<u8> {
        let mut t = vec![0u8; 78];
        t[4..6].copy_from_slice(&weight.to_be_bytes());
        t[6..8].copy_from_slice(&5u16.to_be_bytes());
        t
    }

    /// A `post` table, of a fixed pitch or not.
    fn post_table(fixed: bool) -> Vec<u8> {
        let mut t = vec![0u8; 32];
        t[..4].copy_from_slice(&0x0003_0000u32.to_be_bytes());
        t[15] = u8::from(fixed);
        t
    }

    /// A face's directory and tables, to lie `base` into a file; the
    /// tables in the order given, which a font has by tag.
    fn face(tables: &[(&[u8; 4], Vec<u8>)], base: usize) -> Vec<u8> {
        let mut f = vec![0, 1, 0, 0];
        f.extend_from_slice(&(tables.len() as u16).to_be_bytes());
        f.extend_from_slice(&[0; 6]);
        let mut at = base + 12 + 16 * tables.len();
        for (tag, table) in tables {
            f.extend_from_slice(*tag);
            f.extend_from_slice(&[0; 4]);
            f.extend_from_slice(&(at as u32).to_be_bytes());
            f.extend_from_slice(&(table.len() as u32).to_be_bytes());
            at += table.len();
        }
        for (_, table) in tables {
            f.extend_from_slice(table);
        }
        f
    }

    /// The tables of a font of a megabyte of outlines, in order.
    fn font_tables(family: &str, weight: u16, fixed: bool) -> Vec<(&'static [u8; 4], Vec<u8>)> {
        vec![
            (b"OS/2", os2_table(weight)),
            (b"glyf", vec![0x5a; 1 << 20]),
            (b"name", name_table(family, &family.replace(' ', ""))),
            (b"post", post_table(fixed)),
        ]
    }

    /// A collection of `faces`, each a whole face, one after another.
    fn collection(faces: &[Vec<(&[u8; 4], Vec<u8>)>]) -> Vec<u8> {
        let mut f = b"ttcf".to_vec();
        f.extend_from_slice(&[0, 1, 0, 0]);
        f.extend_from_slice(&(faces.len() as u32).to_be_bytes());
        let mut at = 12 + 4 * faces.len();
        let mut bodies = Vec::new();
        for tables in faces {
            let body = face(tables, at);
            f.extend_from_slice(&(at as u32).to_be_bytes());
            at += body.len();
            bodies.push(body);
        }
        f.extend(bodies.into_iter().flatten());
        f
    }

    /// What this scan and fontdb's whole read each make of the file.
    fn both(path: &Path) -> (Vec<String>, Vec<String>) {
        let mut ours = Database::new();
        load_file(&mut ours, path);
        for f in ours.faces() {
            assert!(matches!(&f.source, Source::File(p) if p == path));
        }
        let mut theirs = Database::new();
        let _ = theirs.load_font_file(path);
        (faces_of(&ours), faces_of(&theirs))
    }

    /// A font's faces are found from its naming tables as fontdb finds
    /// them from the whole of it: a font, and a collection of two, each
    /// face under its index.
    #[test]
    fn a_font_is_known_by_its_naming_tables() {
        let dir = Dir::new("scan-fonts");
        let one = dir.file("one.ttf", &face(&font_tables("Fixture One", 700, true), 0));
        let (ours, theirs) = both(&one);
        assert_eq!(ours, theirs);
        assert_eq!(ours.len(), 1);
        assert!(ours[0].contains("Fixture One"), "{ours:?}");
        assert!(ours[0].contains("Weight(700)"), "{ours:?}");
        assert!(ours[0].ends_with("true"), "{ours:?}");
        assert!(matches!(faces(&one), Found::Faces(f) if f.len() == 1));

        let two = dir.file(
            "two.ttc",
            &collection(&[
                font_tables("Fixture Two", 400, false),
                font_tables("Fixture Three", 300, false),
            ]),
        );
        let (ours, theirs) = both(&two);
        assert_eq!(ours, theirs);
        assert_eq!(ours.len(), 2);
        assert!(ours[0].starts_with("0 ") && ours[0].contains("Fixture Two"));
        assert!(ours[1].starts_with("1 ") && ours[1].contains("Fixture Three"));
        assert!(matches!(faces(&two), Found::Faces(f) if f.len() == 2));

        // Of a megabyte of font, the few hundred bytes that name it.
        let mut file = File::open(&one).unwrap();
        let mut left = READ_LIMIT;
        let tables = face_tables(&mut file, 0, 2 << 20, &mut left).unwrap();
        assert!(tables.len() < 512, "{}", tables.len());
        assert_eq!(READ_LIMIT - left, (tables.len() - 12 - 3 * 16) as u64);
    }

    /// Fonts that are not as a font should be give what fontdb gives of
    /// them, whatever that is.
    #[test]
    fn a_font_out_of_order_is_what_fontdb_makes_of_it() {
        let dir = Dir::new("scan-odd");
        let tables = font_tables("Fixture Odd", 500, false);
        let reordered = |order: [usize; 4]| -> Vec<(&[u8; 4], Vec<u8>)> {
            order.iter().map(|&i| tables[i].clone()).collect()
        };
        let mut cases: Vec<(&str, Vec<u8>)> = vec![
            // A directory out of order: a binary search misses tables.
            ("backwards.ttf", face(&reordered([3, 2, 1, 0]), 0)),
            ("shuffled.ttf", face(&reordered([2, 0, 3, 1]), 0)),
            // A tag twice.
            ("twice.ttf", {
                let mut t = tables.clone();
                t.insert(2, (b"name", name_table("Fixture Other", "FixtureOther")));
                face(&t, 0)
            }),
            // No `OS/2`, and no `post`.
            ("bare.ttf", face(&[tables[2].clone()], 0)),
            // No name at all.
            (
                "unnamed.ttf",
                face(&[tables[0].clone(), tables[3].clone()], 0),
            ),
        ];
        // A `post` of no length, said to be past the file's end: no table.
        let mut past = face(
            &[tables[0].clone(), tables[2].clone(), (b"post", Vec::new())],
            0,
        );
        let at = 12 + 2 * 16 + 8;
        let end = past.len() as u32 + 64;
        past[at..at + 4].copy_from_slice(&end.to_be_bytes());
        cases.push(("past.ttf", past));
        // And one of no length within it: a table, and an empty one.
        cases.push((
            "empty-post.ttf",
            face(
                &[tables[0].clone(), tables[2].clone(), (b"post", Vec::new())],
                0,
            ),
        ));
        // A collection whose first face is said to begin inside its header,
        // and whose second is a collection.
        let mut inside = collection(&[tables.clone(), tables.clone(), tables.clone()]);
        inside[12..16].copy_from_slice(&4u32.to_be_bytes());
        let second = u32::from_be_bytes(inside[16..20].try_into().unwrap()) as usize;
        inside[second..second + 4].copy_from_slice(b"ttcf");
        cases.push(("inside.ttc", inside));
        for (name, bytes) in &cases {
            let (ours, theirs) = both(&dir.file(name, bytes));
            assert_eq!(ours, theirs, "{name}");
        }
        // Not vacuously: these have faces, and that one has its last.
        for (name, faces) in [("bare.ttf", 1), ("empty-post.ttf", 1), ("inside.ttc", 1)] {
            assert_eq!(both(&dir.0.join(name)).0.len(), faces, "{name}");
        }
        assert_eq!(both(&dir.0.join("unnamed.ttf")).0.len(), 0);
    }

    /// A collection whose faces all state the same tables says it is many
    /// times its size: read whole, which is its size, and never the sum of
    /// what it states. One that states more faces than any has is not read.
    #[test]
    fn a_collection_is_not_read_past_its_size() {
        let dir = Dir::new("scan-large");
        let mut tables = font_tables("Fixture Shared", 400, false);
        // A name table of 256 KiB, mostly unused storage.
        tables[2].1.resize(256 << 10, 0);
        tables[1].1.truncate(16);
        let faces_stated = 1000u32;
        let mut shared = b"ttcf".to_vec();
        shared.extend_from_slice(&[0, 1, 0, 0]);
        shared.extend_from_slice(&faces_stated.to_be_bytes());
        let at = 12 + 4 * faces_stated as usize;
        for _ in 0..faces_stated {
            shared.extend_from_slice(&(at as u32).to_be_bytes());
        }
        shared.extend(face(&tables, at));
        let path = dir.file("shared.ttc", &shared);
        // A thousand times 256 KiB stated, of a file of little more than
        // that.
        assert!(matches!(faces(&path), Found::ReadWhole));
        let (ours, theirs) = both(&path);
        assert_eq!(ours.len(), faces_stated as usize);
        assert_eq!(ours, theirs);

        // A name table alone past the limit on one.
        let mut long = font_tables("Fixture Long", 400, false);
        long[2].1.resize(NAME_LIMIT as usize + 1, 0);
        let path = dir.file("long.ttf", &face(&long, 0));
        assert!(matches!(faces(&path), Found::ReadWhole));
        let (ours, theirs) = both(&path);
        assert_eq!((ours.len(), &ours), (1, &theirs));

        let mut many = b"ttcf".to_vec();
        many.extend_from_slice(&[0, 1, 0, 0]);
        many.extend_from_slice(&(FACES_LIMIT + 1).to_be_bytes());
        let path = dir.file("many.ttc", &many);
        assert!(matches!(faces(&path), Found::Refused));
        let mut db = Database::new();
        load_file(&mut db, &path);
        assert_eq!(db.faces().count(), 0);
    }

    /// A file that is no font, one cut short, and one whose directory
    /// states what it has not have no face, and none is made up; and a
    /// directory is walked once, by whatever names.
    #[test]
    fn a_file_that_is_no_font_has_no_face() {
        let dir = Dir::new("scan-none");
        let cases: [(&str, Vec<u8>); 5] = [
            ("empty.ttf", Vec::new()),
            ("short.ttf", vec![0, 1, 0, 0, 0]),
            (
                "text.otf",
                b"this is not a font at all, only some text".to_vec(),
            ),
            // Tables it is said to have, and a file that ends first.
            ("cut.ttf", {
                let mut f = face(&font_tables("Fixture Cut", 400, false), 0);
                f.truncate(12 + 2 * 16);
                f
            }),
            // A collection of more faces than it has offsets for.
            ("few.ttc", {
                let mut f = b"ttcf".to_vec();
                f.extend_from_slice(&[0, 1, 0, 0]);
                f.extend_from_slice(&500u32.to_be_bytes());
                f
            }),
        ];
        for (name, bytes) in &cases {
            dir.file(name, bytes);
        }
        // Not a font by its name, though it is one: not looked at.
        dir.file(
            "font.bin",
            &face(&font_tables("Fixture Bin", 400, false), 0),
        );
        std::fs::create_dir(dir.0.join("under")).unwrap();
        std::fs::write(
            dir.0.join("under/real.ttf"),
            face(&font_tables("Fixture Under", 400, false), 0),
        )
        .unwrap();
        let mut db = Database::new();
        let mut seen = HashSet::new();
        load_dir(&mut db, &dir.0, &mut seen);
        // The two directories, and each font file by name, once.
        assert_eq!(seen.len(), 2 + cases.len() + 1);
        assert_eq!(faces_of(&db).len(), 1);
        assert!(faces_of(&db)[0].contains("Fixture Under"));
        // Again, and by another name for it: nothing new.
        load_dir(&mut db, &dir.0, &mut seen);
        load_dir(&mut db, &dir.0.join("under/.."), &mut seen);
        assert_eq!(db.faces().count(), 1);
    }
}
