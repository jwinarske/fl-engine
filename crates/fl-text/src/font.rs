// Derived in part from Flutter's txt/src/txt/font_collection.cc, Copyright 2013
// The Flutter Authors. Used under the BSD-3-Clause license in
// LICENSES/LICENSE-flutter.
// Derived in part from Skia's SkFontStyleSet::matchStyleCSS3, Copyright Google
// Inc. Used under the BSD-3-Clause license in LICENSES/LICENSE-skia.

//! The font collection, as txt's `FontCollection` orders its managers
//! (font_collection.cc `GetFontManagerOrder`): fonts loaded at run time
//! (`loadFontFromList`), then the bundle's (`FontManifest.json`), then the
//! system's (D4, through fontdb). A family is matched by name, ignoring
//! case, and a face within it by SkFontStyleSet's CSS3 rules.
//!
//! Bundle fonts are registered by name and read on first use; the system
//! is scanned on the first miss, once (brief M3 §15). System font files
//! are read into memory, never mapped.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, OnceLock};

use harfrust::Font;

use crate::style::FontStyle;

/// One face of a font file: its bytes and what it is.
pub struct Face {
    /// Unique in the process.
    pub id: u64,
    pub family: String,
    pub style: FontStyle,
    /// The face at its default location.
    pub(crate) font: Font,
    pub(crate) data: Arc<Vec<u8>>,
    pub(crate) index: u32,
    reach: f32,
}

/// Faces alive in the process, for the soak's report.
static LIVE_FACES: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

/// How many faces are alive in the process: each holds its font's bytes,
/// so a face kept past its collection keeps a whole font resident.
pub fn live_faces() -> usize {
    LIVE_FACES.load(std::sync::atomic::Ordering::Relaxed)
}

impl Drop for Face {
    fn drop(&mut self) {
        LIVE_FACES.fetch_sub(1, std::sync::atomic::Ordering::Relaxed);
    }
}

impl std::fmt::Debug for Face {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Face({} #{} {:?})", self.family, self.id, self.style)
    }
}

impl Face {
    /// The face at `index` in `data`, named `family`, or its own name if
    /// that is empty. `None` if the data is no font.
    /// Parsed under `catch_unwind`: a font that panics the parser is no
    /// font (brief M3 §15).
    pub fn new(data: Arc<Vec<u8>>, index: u32, family: &str) -> Option<Arc<Face>> {
        std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            Face::parse(data, index, family)
        }))
        .ok()
        .flatten()
    }

    fn parse(data: Arc<Vec<u8>>, index: u32, family: &str) -> Option<Arc<Face>> {
        static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
        // The tables every face needs, as FreeType needs them before Skia
        // has a typeface: a table directory alone is no font.
        let reach = {
            use skrifa::raw::TableProvider;
            let f = skrifa::FontRef::from_index(data.as_slice(), index).ok()?;
            if f.maxp().is_err() || f.cmap().is_err() {
                return None;
            }
            let head = f.head().ok()?;
            let sides = [head.x_min(), head.y_min(), head.x_max(), head.y_max()];
            let most = sides
                .map(|s| f32::from(s).abs())
                .into_iter()
                .fold(0.0, f32::max);
            // Twice an em at the least, for the glyphs the table leaves
            // out: a bitmap's, a variation's, one made bold.
            (1.25 * most / f32::from(head.units_per_em().max(1))).max(2.0)
        };
        let blob: Arc<dyn AsRef<[u8]> + Send + Sync> = data.clone();
        let font = Font::new(blob, index)?;
        let attrs = font.default_attributes();
        let style = FontStyle {
            weight: attrs.weight.value().round().clamp(1.0, 1000.0) as u16,
            italic: !matches!(attrs.style, read_style_normal!()),
        };
        let family = if family.is_empty() {
            family_name(&font).unwrap_or_default()
        } else {
            family.to_owned()
        };
        // Counted as made, here where nothing after can fail, and uncounted
        // in Drop.
        LIVE_FACES.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        Some(Arc::new(Face {
            id: NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed),
            family,
            style,
            font,
            data,
            index,
            reach,
        }))
    }

    /// The glyph for `c`, if the face has one.
    pub(crate) fn has_char(&self, c: char) -> bool {
        self.font.charmap().map_unicode(c as u32).is_some()
    }

    /// How far from its origin a glyph may be drawn, any way, in ems: by the
    /// font's own box around all of its glyphs, with room to spare.
    pub fn reach(&self) -> f32 {
        self.reach
    }

    /// The bytes and the index within them, for a rasterizer.
    pub fn data(&self) -> (&Arc<Vec<u8>>, u32) {
        (&self.data, self.index)
    }
}

/// `Style::Normal`'s pattern, whichever path it is exported at.
macro_rules! read_style_normal {
    () => {
        harfrust::font::attribute::Style::Normal
    };
}
use read_style_normal;

/// The face's family name from its `name` table: the typographic family if
/// it has one, else the legacy family.
fn family_name(font: &Font) -> Option<String> {
    use skrifa::raw::types::NameId;
    let names = font.names();
    [NameId::TYPOGRAPHIC_FAMILY_NAME, NameId::FAMILY_NAME]
        .into_iter()
        .find_map(|id| names.get(id))
        .and_then(|n| n.english_or_first())
        .map(|l| l.name().chars().collect())
}

/// A face at a location in its design space: what a run is shaped and
/// drawn with.
#[derive(Clone)]
pub struct Typeface {
    pub face: Arc<Face>,
    /// `(tag, value)`, the user-space coordinates set.
    pub variations: Arc<Vec<([u8; 4], f32)>>,
    pub(crate) font: Font,
}

impl std::fmt::Debug for Typeface {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Typeface({:?} {:?})", self.face, self.variations)
    }
}

impl PartialEq for Typeface {
    fn eq(&self, other: &Self) -> bool {
        self.face.id == other.face.id && self.variations == other.variations
    }
}

impl Typeface {
    /// `face` at `variations`; axes it lacks are ignored.
    pub(crate) fn new(face: &Arc<Face>, variations: &[([u8; 4], f32)]) -> Typeface {
        let has_axes = !face.font.axes().is_empty();
        let font = if has_axes && !variations.is_empty() {
            face.font
                .instance_builder()
                .variations(variations.iter().map(|(t, v)| (harfrust::Tag::new(t), *v)))
                .build()
        } else {
            face.font.clone()
        };
        Typeface {
            face: Arc::clone(face),
            variations: Arc::new(if has_axes {
                variations.to_vec()
            } else {
                Vec::new()
            }),
            font,
        }
    }
}

/// SkFontStyleSet::matchStyleCSS3, width always normal: the asked slant if
/// any face has it, then the weight by CSS's rule. Asked 400 to 500: that
/// weight, heavier up to 500, lighter, then heavier past 500. Asked below
/// 400: lighter, then heavier. Above 500: heavier, then lighter. The index
/// of the face.
pub(crate) fn match_style_index(styles: &[FontStyle], want: FontStyle) -> Option<usize> {
    let slant_ok = styles.iter().any(|s| s.italic == want.italic);
    let w = i32::from(want.weight);
    let key = |s: &FontStyle| -> (i32, i32, i32) {
        let slant = i32::from(slant_ok && s.italic != want.italic);
        let fw = i32::from(s.weight);
        let (group, distance) = if fw == w {
            (0, 0)
        } else if (400..=500).contains(&w) {
            if fw > w && fw <= 500 {
                (1, fw - w)
            } else if fw < w {
                (2, w - fw)
            } else {
                (3, fw - w)
            }
        } else if w < 400 {
            if fw < w {
                (1, w - fw)
            } else {
                (2, fw - w)
            }
        } else if fw > w {
            (1, fw - w)
        } else {
            (2, w - fw)
        };
        (slant, group, distance)
    };
    (0..styles.len()).min_by_key(|i| key(&styles[*i]))
}

/// The face of `faces` [`match_style_index`] picks.
pub(crate) fn match_style(faces: &[Arc<Face>], want: FontStyle) -> Option<&Arc<Face>> {
    let styles: Vec<FontStyle> = faces.iter().map(|f| f.style).collect();
    match_style_index(&styles, want).map(|i| &faces[i])
}

/// A family whose faces load on first use: a bundle's.
struct LazyFamily {
    name: String,
    keys: Vec<String>,
    faces: OnceLock<Vec<Arc<Face>>>,
}

/// Reads a bundle asset's bytes by key.
pub type AssetLoader = Arc<dyn Fn(&str) -> Option<Vec<u8>> + Send + Sync>;

/// Fallback faces by code point and style (brief M3 §15).
type FallbackCache = HashMap<(char, FontStyle), Option<Arc<Face>>>;

/// Matched faces by families and style.
type FaceCache = HashMap<(Vec<String>, FontStyle), Vec<Arc<Face>>>;

/// The system's fonts, scanned once a process and shared by every
/// collection, as Skia's font manager is: a new collection, an engine's
/// fonts loaded afresh, neither rescans them nor reads its faces again.
static SYSTEM: OnceLock<System> = OnceLock::new();

/// The system's fonts.
struct System {
    db: fontdb::Database,
    /// Faces loaded from the database, by its id.
    loaded: Mutex<HashMap<fontdb::ID, Option<Arc<Face>>>>,
    /// Fallback answers by code point and style.
    fallback: Mutex<FallbackCache>,
    /// Android's names for its families, and its fallback order.
    #[cfg(target_os = "android")]
    android: AndroidFamilies,
}

impl System {
    /// The system's fonts, found the first time they are asked for: by
    /// whichever thread asks first, and any other waits for it.
    fn get() -> &'static System {
        SYSTEM.get_or_init(|| {
            let db = crate::scan::system_fonts();
            System {
                #[cfg(target_os = "android")]
                android: AndroidFamilies::read(&db),
                db,
                loaded: Mutex::new(HashMap::new()),
                fallback: Mutex::new(HashMap::new()),
            }
        })
    }
}

/// Finds the system's fonts on a thread of its own, from now: for an app's
/// launch, so that its first text in a font it does not carry waits for
/// what is left of the search and not for all of it (#330). Asked again, or
/// with them found, it does nothing.
pub fn find_system_fonts_ahead() {
    static ASKED: std::sync::Once = std::sync::Once::new();
    ASKED.call_once(|| {
        if SYSTEM.get().is_some() {
            return;
        }
        // No thread to be had: found when first asked for, as before.
        let _ = std::thread::Builder::new()
            .name("fl-fonts".into())
            .spawn(|| {
                System::get();
            });
    });
}

/// The system's fonts are found when this returns, by this thread if no
/// other was finding them: for a reading of what a process holds, which
/// the search's open files and its thread would otherwise be part of or
/// not as it happened to have got on.
pub fn find_system_fonts() {
    System::get();
}

/// Where Android keeps its fonts, and the file that names and orders them.
#[cfg(target_os = "android")]
pub(crate) const ANDROID_FONTS: &str = "/system/fonts";
#[cfg(target_os = "android")]
const ANDROID_FONTS_XML: &str = "/system/etc/fonts.xml";

/// A font `fonts.xml` names: a file in the fonts' directory, and which face
/// of it when the file is a collection.
#[cfg(any(target_os = "android", test))]
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct AndroidFont {
    file: String,
    index: u32,
}

/// What `fonts.xml` says of the system's families: a font for each name an
/// app can ask for, and one for each family asked, in order, for a
/// character the others lack. Names are lowercase.
#[cfg(any(target_os = "android", test))]
#[derive(Debug, Default, PartialEq)]
struct AndroidFontsXml {
    /// A family's name, or an alias of one, a font of the family's, and
    /// the one weight an alias narrows it to (`sans-serif-medium`, 500).
    named: Vec<(String, AndroidFont, Option<u16>)>,
    /// A font of each unnamed family, in the file's order.
    fallback: Vec<AndroidFont>,
    /// Those of them that are emoji's (`lang` names the script `Zsye`).
    emoji: Vec<AndroidFont>,
}

/// Reads `fonts.xml`. A family is known here by one of its fonts, the
/// regular upright one if it lists one: the font's own name table then
/// says what the family is called among the fonts read. A font listed as a
/// fallback for another family (`fallbackFor`) is not taken for its own. An
/// unnamed family of the `elegant` variant is left out, as it is asked only
/// by text that asks for that variant, which nothing here does: its
/// `compact` twin, which follows it, is the one taken. Anything not
/// understood is left out; a file that is not XML is one with nothing in it.
#[cfg(any(target_os = "android", test))]
fn parse_android_fonts_xml(xml: &str) -> AndroidFontsXml {
    let mut out = AndroidFontsXml::default();
    let Ok(doc) = roxmltree::Document::parse(xml) else {
        return out;
    };
    let font_of = |family: roxmltree::Node<'_, '_>| -> Option<AndroidFont> {
        let fonts: Vec<(bool, AndroidFont)> = family
            .children()
            .filter(|n| n.has_tag_name("font") && n.attribute("fallbackFor").is_none())
            .filter_map(|font| {
                // The file's name is the element's own text; an <axis>
                // child may follow it.
                let file = font
                    .children()
                    .filter(|n| n.is_text())
                    .filter_map(|n| n.text())
                    .map(str::trim)
                    .find(|t| !t.is_empty())?;
                let regular = font.attribute("weight").is_none_or(|w| w == "400")
                    && font.attribute("style").is_none_or(|s| s == "normal");
                let index = font
                    .attribute("index")
                    .and_then(|i| i.parse().ok())
                    .unwrap_or(0);
                Some((
                    regular,
                    AndroidFont {
                        file: file.to_owned(),
                        index,
                    },
                ))
            })
            .collect();
        fonts
            .iter()
            .find(|(regular, _)| *regular)
            .or(fonts.first())
            .map(|(_, font)| font.clone())
    };
    for node in doc.root_element().children() {
        if node.has_tag_name("family") {
            let Some(font) = font_of(node) else {
                continue;
            };
            match node.attribute("name") {
                Some(name) => out.named.push((lower(name), font, None)),
                None if node.attribute("variant") == Some("elegant") => {}
                None => {
                    if node
                        .attribute("lang")
                        .is_some_and(|l| l.split([',', ' ']).any(|l| l.ends_with("Zsye")))
                    {
                        out.emoji.push(font.clone());
                    }
                    out.fallback.push(font);
                }
            }
        } else if node.has_tag_name("alias") {
            let (Some(name), Some(to)) = (node.attribute("name"), node.attribute("to")) else {
                continue;
            };
            let to = lower(to);
            let weight = node.attribute("weight").and_then(|w| w.parse().ok());
            // An alias of an alias for one weight is of that weight too.
            if let Some((font, of)) = out
                .named
                .iter()
                .find(|(n, _, _)| *n == to)
                .map(|(_, f, w)| (f.clone(), *w))
            {
                out.named.push((lower(name), font, weight.or(of)));
            }
        }
    }
    out
}

/// `fonts.xml`'s names and order, as the names the fonts read go by.
#[cfg(target_os = "android")]
#[derive(Default)]
struct AndroidFamilies {
    /// A name an app asks for, the family it is among the fonts read, and
    /// the one weight of it the name stands for, if it does.
    named: HashMap<String, (String, Option<u16>)>,
    /// The families asked for a character the others lack, in order.
    fallback: Vec<String>,
    /// The emoji families among them, asked first for an emoji.
    emoji: Vec<String>,
}

#[cfg(target_os = "android")]
impl AndroidFamilies {
    fn read(db: &fontdb::Database) -> AndroidFamilies {
        let Ok(xml) = std::fs::read_to_string(ANDROID_FONTS_XML) else {
            return AndroidFamilies::default();
        };
        let parsed = parse_android_fonts_xml(&xml);
        // The family each face's own name table gives, by its file and its
        // place in it: a collection's faces are families of their own.
        let mut by_font: HashMap<AndroidFont, String> = HashMap::new();
        for face in db.faces() {
            // Fonts read from a directory are files; nothing else is here.
            let fontdb::Source::File(path) = &face.source else {
                continue;
            };
            let (Some(file), Some((family, _))) = (
                path.file_name().and_then(|f| f.to_str()),
                face.families.first(),
            ) else {
                continue;
            };
            by_font
                .entry(AndroidFont {
                    file: file.to_owned(),
                    index: face.index,
                })
                .or_insert_with(|| lower(family));
        }
        let mut out = AndroidFamilies::default();
        for (name, font, weight) in parsed.named {
            if let Some(family) = by_font.get(&font) {
                out.named
                    .entry(name)
                    .or_insert_with(|| (family.clone(), weight));
            }
        }
        for font in parsed.fallback {
            if let Some(family) = by_font.get(&font) {
                if !out.fallback.contains(family) {
                    out.fallback.push(family.clone());
                }
            }
        }
        for font in parsed.emoji {
            if let Some(family) = by_font.get(&font) {
                if !out.emoji.contains(family) {
                    out.emoji.push(family.clone());
                }
            }
        }
        out
    }
}

/// Whether `c` is in the blocks that hold little but emoji. Android asks
/// its emoji family for these by the text's own marking; here it is asked
/// first, which spares reading the hundred families `fonts.xml` lists
/// before it to find that none has the character.
#[cfg(any(target_os = "android", test))]
fn emoji_block(c: char) -> bool {
    ('\u{1F000}'..='\u{1FAFF}').contains(&c)
}

/// The default families on Windows, in order (platform_windows.cc).
#[cfg(windows)]
pub const DEFAULT_FAMILIES: &[&str] = &["Segoe UI", "Arial"];

/// The families Windows itself falls back to for `c`, after the default
/// ones, when none of the text's fonts has it. The engine asks DirectWrite,
/// which answers by script and by the text's locale from a table of the
/// system's; these are that table's families for the scripts named here,
/// with no locale to go by. So a Han character is set in the Simplified
/// Chinese font, whatever language it was written in.
///
/// Without them the first family that has `c`, in the order the files are
/// listed, would answer: for Han and kana that is Malgun Gothic, the Korean
/// font. A family is read whole to be asked, and the Chinese, Japanese and
/// Korean ones are tens of megabytes each: so each script names its own, and
/// a script with none here is left to that order as before, symbols and the
/// emoji below U+1F000 among them.
#[cfg(windows)]
fn script_families(c: char) -> &'static [&'static str] {
    match u32::from(c) {
        // Kana, which the Chinese fonts have too, drawn to match their Han.
        0x3040..=0x30FF | 0x31F0..=0x31FF | 0xFF66..=0xFF9F => {
            &["Yu Gothic UI", "Meiryo UI", "Microsoft YaHei UI"]
        }
        // Hangul.
        0x1100..=0x11FF | 0x3130..=0x318F | 0xA960..=0xA97F | 0xAC00..=0xD7FF => &["Malgun Gothic"],
        // Han, and the punctuation and full-width forms set with it.
        0x2E80..=0x303F
        | 0x3100..=0x312F
        | 0x3190..=0x31EF
        | 0x3200..=0x9FFF
        | 0xF900..=0xFAFF
        | 0xFE30..=0xFE4F
        | 0xFF00..=0xFF65
        | 0xFFA0..=0xFFEF
        | 0x20000..=0x3FFFF => &[
            "Microsoft YaHei UI",
            "Microsoft JhengHei UI",
            "Yu Gothic UI",
            "Malgun Gothic",
        ],
        // Devanagari to Sinhala.
        0x0900..=0x0DFF => &["Nirmala UI"],
        // Thai, Lao and Khmer.
        0x0E00..=0x0EFF | 0x1780..=0x17FF | 0x19E0..=0x19FF => &["Leelawadee UI"],
        // Ethiopic.
        0x1200..=0x139F | 0x2D80..=0x2DDF => &["Ebrima"],
        // Cherokee and the Canadian syllabics.
        0x13A0..=0x167F | 0x18B0..=0x18FF => &["Gadugi"],
        // The planes that are emoji, in color.
        0x1F000..=0x1FAFF => &["Segoe UI Emoji"],
        _ => &[],
    }
}

/// The families asked for `c` before every other, in order.
#[cfg(windows)]
fn fallback_order(c: char) -> Vec<&'static str> {
    let mut order = DEFAULT_FAMILIES.to_vec();
    order.extend(script_families(c));
    order
}

/// The default family on macOS (platform_mac.mm): the system font's name,
/// `[NSFont systemFontOfSize:].familyName`, which Material's typography
/// asks for too.
#[cfg(target_os = "macos")]
pub const DEFAULT_FAMILIES: &[&str] = &[".AppleSystemUIFont"];

/// The family a name asked for is looked up as among the system's. Core
/// Text answers `.AppleSystemUIFont` with SF, whose files name it "System
/// Font", and the engine registers SF as `CupertinoSystemDisplay`. Core
/// Text knows no `CupertinoSystemText`, so the engine falls back to the
/// default family for it: SF again.
#[cfg(target_os = "macos")]
fn system_name(key: &str) -> &str {
    match key {
        ".applesystemuifont" | "cupertinosystemtext" | "cupertinosystemdisplay" => "system font",
        _ => key,
    }
}

#[cfg(not(target_os = "macos"))]
fn system_name(key: &str) -> &str {
    key
}

/// The families macOS itself falls back to for `c`, after the default one:
/// those of the system font's cascade list for the scripts named here, as
/// Core Text gives it with no locale to go by. PingFang is left out, as it
/// is not among the fonts the system's folders hold.
///
/// Apple Color Emoji is left out too: its glyphs are bitmaps alone, and
/// glyphs are drawn here as outlines, so it would draw nothing for its 192
/// MB read.
#[cfg(target_os = "macos")]
fn script_families(c: char) -> &'static [&'static str] {
    match u32::from(c) {
        // Kana, which the Chinese fonts have too, drawn to match their Han.
        0x3040..=0x30FF | 0x31F0..=0x31FF | 0xFF66..=0xFF9F => &["Hiragino Sans"],
        // Hangul.
        0x1100..=0x11FF | 0x3130..=0x318F | 0xA960..=0xA97F | 0xAC00..=0xD7FF => {
            &["Apple SD Gothic Neo"]
        }
        // Han, and the punctuation and full-width forms set with it.
        0x2E80..=0x303F
        | 0x3100..=0x312F
        | 0x3190..=0x31EF
        | 0x3200..=0x9FFF
        | 0xF900..=0xFAFF
        | 0xFE30..=0xFE4F
        | 0xFF00..=0xFF65
        | 0xFFA0..=0xFFEF
        | 0x20000..=0x3FFFF => &["Hiragino Sans GB", "Hiragino Sans"],
        0x0530..=0x058F => &[".SF Armenian", "Mshtakan"],
        0x0590..=0x05FF | 0xFB1D..=0xFB4F => &[".SF Hebrew"],
        0x0600..=0x06FF | 0x0750..=0x077F | 0x08A0..=0x08FF | 0xFB50..=0xFDFF | 0xFE70..=0xFEFF => {
            &[".SF Arabic", "Geeza Pro"]
        }
        0x0900..=0x097F => &[".SF Devanagari", "Kohinoor Devanagari"],
        0x0980..=0x09FF => &[".SF Bangla", "Kohinoor Bangla"],
        0x0A00..=0x0A7F => &[".SF Gurmukhi"],
        0x0A80..=0x0AFF => &[".SF Gujarati", "Kohinoor Gujarati"],
        0x0B00..=0x0B7F => &[".SF Odia"],
        0x0B80..=0x0BFF => &[".SF Tamil"],
        0x0C00..=0x0C7F => &[".SF Telugu", "Kohinoor Telugu"],
        0x0C80..=0x0CFF => &[".SF Kannada"],
        0x0D00..=0x0D7F => &[".SF Malayalam"],
        0x0D80..=0x0DFF => &["Sinhala Sangam MN"],
        0x0E00..=0x0E7F => &["Thonburi"],
        0x0E80..=0x0EFF => &["Lao Sangam MN"],
        0x0F00..=0x0FFF => &["Kailasa"],
        0x1000..=0x109F => &["Noto Sans Myanmar"],
        0x10A0..=0x10FF | 0x2D00..=0x2D2F => &[".SF Georgian"],
        0x13A0..=0x13FF => &["Plantagenet Cherokee"],
        0x1400..=0x167F | 0x18B0..=0x18FF => &["Euphemia UCAS"],
        0x1780..=0x17FF | 0x19E0..=0x19FF => &["Khmer Sangam MN"],
        0x1800..=0x18AF => &["Noto Sans Mongolian"],
        _ => &[],
    }
}

/// The families asked for `c` on macOS, in order: the default one, the
/// script's, then the wide ones the cascade list ends with. The last is
/// Last Resort, which has a glyph for every code point, so the walk over
/// every family never starts: on a Mac it would read hundreds of
/// megabytes of fonts for one character no font has.
#[cfg(target_os = "macos")]
fn fallback_order(c: char) -> Vec<&'static str> {
    let mut order = DEFAULT_FAMILIES.to_vec();
    order.extend(script_families(c));
    order.extend(["Arial Unicode MS", "Apple Symbols", ".LastResort"]);
    order
}

/// The families asked for `c` before every other, in order: the default
/// ones, as fontconfig's configuration would put them.
#[cfg(not(any(windows, target_os = "macos")))]
fn fallback_order(_c: char) -> Vec<&'static str> {
    DEFAULT_FAMILIES.to_vec()
}

/// The default family on Android (platform_android.cc): `fonts.xml` says
/// which of the system's it is, Roboto as Android ships it. Roboto by its
/// own name follows, for a system whose `fonts.xml` cannot be read.
#[cfg(target_os = "android")]
pub const DEFAULT_FAMILIES: &[&str] = &["sans-serif", "Roboto"];

/// The default families on Linux, in order (platform_linux.cc).
#[cfg(not(any(windows, target_os = "macos", target_os = "android")))]
pub const DEFAULT_FAMILIES: &[&str] = &[
    "Ubuntu",
    "Adwaita Sans",
    "Cantarell",
    "DejaVu Sans",
    "Liberation Sans",
    "Arial",
];

/// Every font text can be set in.
#[derive(Default)]
pub struct FontCollection {
    dynamic: Mutex<Vec<Arc<Face>>>,
    assets: Mutex<Vec<Arc<LazyFamily>>>,
    loader: Mutex<Option<AssetLoader>>,
    /// Whether to look in the system's fonts at all.
    use_system: bool,
    /// Matched faces by families and style: SkParagraph's face cache.
    cache: Mutex<FaceCache>,
}

impl std::fmt::Debug for FontCollection {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "FontCollection")
    }
}

fn lower(s: &str) -> String {
    s.to_lowercase()
}

impl FontCollection {
    /// A collection that falls back to the system's fonts.
    pub fn new() -> FontCollection {
        FontCollection {
            use_system: true,
            ..FontCollection::default()
        }
    }

    /// One that never reads the system's fonts: for tests, and for goldens,
    /// which name every font they draw.
    pub fn without_system_fonts() -> FontCollection {
        FontCollection::default()
    }

    /// `FontCollection.loadFontFromList`: `data` as `family`, or as its own
    /// family name if that is empty. False if it is not a font.
    pub fn add_font(&self, data: Vec<u8>, family: &str) -> bool {
        let data = Arc::new(data);
        let Some(face) = Face::new(data, 0, family) else {
            return false;
        };
        self.dynamic
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(face);
        self.cache.lock().unwrap_or_else(|e| e.into_inner()).clear();
        true
    }

    /// The bundle's families, `FontManifest.json`'s, read through `loader`
    /// when first matched.
    pub fn set_assets(&self, families: Vec<(String, Vec<String>)>, loader: AssetLoader) {
        *self.assets.lock().unwrap_or_else(|e| e.into_inner()) = families
            .into_iter()
            .map(|(name, keys)| {
                Arc::new(LazyFamily {
                    name,
                    keys,
                    faces: OnceLock::new(),
                })
            })
            .collect();
        *self.loader.lock().unwrap_or_else(|e| e.into_inner()) = Some(loader);
        self.cache.lock().unwrap_or_else(|e| e.into_inner()).clear();
    }

    /// The faces of the family named `name`, from the first manager that
    /// has it.
    fn family(&self, name: &str) -> Vec<Arc<Face>> {
        let key = lower(name);
        let dynamic: Vec<Arc<Face>> = self
            .dynamic
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .filter(|f| lower(&f.family) == key)
            .cloned()
            .collect();
        if !dynamic.is_empty() {
            return dynamic;
        }
        let assets: Vec<Arc<LazyFamily>> = self
            .assets
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .filter(|f| lower(&f.name) == key)
            .cloned()
            .collect();
        for fam in assets {
            let faces = fam.faces.get_or_init(|| {
                let loader = self
                    .loader
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .clone();
                fam.keys
                    .iter()
                    .filter_map(|k| loader.as_ref().and_then(|l| l(k)))
                    // A malformed font is that font missing.
                    .filter_map(|d| Face::new(Arc::new(d), 0, &fam.name))
                    .collect()
            });
            if !faces.is_empty() {
                return faces.clone();
            }
        }
        self.system_family(&key)
    }

    fn system(&self) -> Option<&'static System> {
        if !self.use_system {
            return None;
        }
        Some(System::get())
    }

    /// A system face, read into memory on first use.
    fn system_face(sys: &System, id: fontdb::ID) -> Option<Arc<Face>> {
        if let Some(f) = sys
            .loaded
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(&id)
        {
            return f.clone();
        }
        let info = sys.db.face(id)?;
        let family = info
            .families
            .first()
            .map(|(n, _)| n.clone())
            .unwrap_or_default();
        let face = sys
            .db
            .with_face_data(id, |data, index| (data.to_vec(), index))
            .and_then(|(v, index)| Face::new(Arc::new(v), index, &family));
        sys.loaded
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(id, face.clone());
        face
    }

    fn system_family(&self, key: &str) -> Vec<Arc<Face>> {
        let Some(sys) = self.system() else {
            return Vec::new();
        };
        let key = system_name(key);
        // A name of fonts.xml's (sans-serif, monospace, arial) is the family
        // that file gives it; any other is a family's own.
        #[cfg(target_os = "android")]
        let (key, weight) = match sys.android.named.get(key) {
            Some((family, weight)) => (family.as_str(), *weight),
            None => (key, None),
        };
        let ids: Vec<fontdb::ID> = sys
            .db
            .faces()
            .filter(|f| f.families.iter().any(|(n, _)| lower(n) == key))
            .map(|f| f.id)
            .collect();
        // A name for one weight of a family is that weight's faces, where
        // the family has them.
        #[cfg(target_os = "android")]
        let ids = match weight {
            Some(w) => {
                let of_weight: Vec<fontdb::ID> = ids
                    .iter()
                    .copied()
                    .filter(|id| sys.db.face(*id).is_some_and(|f| f.weight.0 == w))
                    .collect();
                if of_weight.is_empty() {
                    ids
                } else {
                    of_weight
                }
            }
            None => ids,
        };
        ids.into_iter()
            .filter_map(|id| Self::system_face(sys, id))
            .collect()
    }

    /// `findTypefaces`: a face for each family that has one, in order; if
    /// none does, the first default family's, or the system's default.
    pub fn find(&self, families: &[String], style: FontStyle) -> Vec<Arc<Face>> {
        let key = (families.to_vec(), style);
        if let Some(found) = self
            .cache
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(&key)
        {
            return found.clone();
        }
        let mut out: Vec<Arc<Face>> = families
            .iter()
            .filter(|f| !f.is_empty())
            .filter_map(|f| match_style(&self.family(f), style).cloned())
            .collect();
        if out.is_empty() {
            let default = DEFAULT_FAMILIES
                .iter()
                .find_map(|f| match_style(&self.family(f), style).cloned())
                .or_else(|| self.system_default(style));
            out.extend(default);
        }
        self.cache
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(key, out.clone());
        out
    }

    /// `legacyMakeTypeface(nullptr, style)`: any sans face.
    fn system_default(&self, style: FontStyle) -> Option<Arc<Face>> {
        let sys = self.system()?;
        let query = fontdb::Query {
            families: &[fontdb::Family::SansSerif],
            weight: fontdb::Weight(style.weight),
            stretch: fontdb::Stretch::Normal,
            style: if style.italic {
                fontdb::Style::Italic
            } else {
                fontdb::Style::Normal
            },
        };
        let id = sys
            .db
            .query(&query)
            .or_else(|| sys.db.faces().next().map(|f| f.id))?;
        Self::system_face(sys, id)
    }

    /// `defaultFallback`: a system face with a glyph for `c`, the closest
    /// to `style`. The bundle's and loaded fonts are never fallbacks, as
    /// the engine's asset managers match no characters.
    pub fn fallback(&self, c: char, style: FontStyle) -> Option<Arc<Face>> {
        let sys = self.system()?;
        if let Some(f) = sys
            .fallback
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(&(c, style))
        {
            return f.clone();
        }
        // The families the system would ask first, then every family in
        // database order.
        let mut names: Vec<String> = Vec::new();
        for n in fallback_order(c) {
            let n = lower(n);
            if !names.contains(&n) {
                names.push(n);
            }
        }
        // On Android, the families fonts.xml lists without a name, in its
        // order; its emoji families before every other for an emoji.
        #[cfg(target_os = "android")]
        {
            if emoji_block(c) {
                names.splice(0..0, sys.android.emoji.iter().cloned());
            }
            for n in &sys.android.fallback {
                if !names.contains(n) {
                    names.push(n.clone());
                }
            }
        }
        for info in sys.db.faces() {
            if let Some((n, _)) = info.families.first() {
                let n = lower(n);
                if !names.contains(&n) {
                    names.push(n);
                }
            }
        }
        let found = names.iter().find_map(|n| {
            let faces: Vec<Arc<Face>> = self
                .system_family(n)
                .into_iter()
                .filter(|f| f.has_char(c))
                .collect();
            match_style(&faces, style).cloned()
        });
        sys.fallback
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert((c, style), found.clone());
        found
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn android_fonts_xml_names_families_by_a_font() {
        let xml = r#"<?xml version="1.0" encoding="utf-8"?>
<familyset version="23">
    <family name="sans-serif">
        <font weight="100" style="normal">Roboto-Thin.ttf</font>
        <font weight="400" style="normal">Roboto-Regular.ttf
            <axis tag="wdth" stylevalue="100" />
        </font>
        <font weight="400" style="italic">Roboto-Italic.ttf</font>
    </family>
    <alias name="sans-serif-medium" to="sans-serif" weight="500" />
    <alias name="Medium" to="sans-serif-medium" />
    <alias name="Arial" to="sans-serif" />
    <alias name="nowhere" to="missing" />
    <family name="monospace">
        <font weight="700" style="normal">DroidSansMono.ttf</font>
    </family>
    <family name="empty"></family>
    <family lang="und-Arab" variant="elegant">
        <font weight="400" style="normal">NotoNaskhArabic-Regular.ttf</font>
    </family>
    <family lang="und-Arab" variant="compact">
        <font weight="400" style="normal">NotoNaskhArabicUI-Regular.ttf</font>
        <font weight="700" style="normal">NotoNaskhArabicUI-Bold.ttf</font>
    </family>
    <family lang="zh-Hans">
        <font weight="400" style="normal" index="2" fallbackFor="serif">NotoSerifCJK-Regular.ttc</font>
        <font weight="400" style="normal" index="2">NotoSansCJK-Regular.ttc</font>
    </family>
    <family lang="ja">
        <font weight="400" style="normal" index="0">NotoSansCJK-Regular.ttc</font>
    </family>
    <family lang="und-Zsye">
        <font weight="400" style="normal">NotoColorEmoji.ttf</font>
    </family>
</familyset>"#;
        let font = |file: &str, index| AndroidFont {
            file: file.to_owned(),
            index,
        };
        let got = parse_android_fonts_xml(xml);
        let roboto = font("Roboto-Regular.ttf", 0);
        assert_eq!(
            got.named,
            [
                ("sans-serif".to_owned(), roboto.clone(), None),
                ("sans-serif-medium".to_owned(), roboto.clone(), Some(500)),
                ("medium".to_owned(), roboto.clone(), Some(500)),
                ("arial".to_owned(), roboto, None),
                ("monospace".to_owned(), font("DroidSansMono.ttf", 0), None),
            ]
        );
        // The elegant family is left out; a collection's faces stay apart,
        // in the file's order; a font that is another family's fallback is
        // not its family's own.
        assert_eq!(
            got.fallback,
            [
                font("NotoNaskhArabicUI-Regular.ttf", 0),
                font("NotoSansCJK-Regular.ttc", 2),
                font("NotoSansCJK-Regular.ttc", 0),
                font("NotoColorEmoji.ttf", 0),
            ]
        );
        assert_eq!(got.emoji, [font("NotoColorEmoji.ttf", 0)]);
        assert_eq!(
            parse_android_fonts_xml("not xml"),
            AndroidFontsXml::default()
        );
        assert!(emoji_block('\u{1F600}') && !emoji_block('\u{2605}') && !emoji_block('a'));
    }

    fn styles(ws: &[(u16, bool)]) -> Vec<FontStyle> {
        ws.iter()
            .map(|(weight, italic)| FontStyle {
                weight: *weight,
                italic: *italic,
            })
            .collect()
    }

    #[cfg(windows)]
    #[test]
    fn windows_asks_each_script_s_own_font_first() {
        let after_defaults = |c: char| fallback_order(c)[DEFAULT_FAMILIES.len()..].to_vec();
        let first = |c: char| after_defaults(c).first().copied();
        // Han: the Chinese font, not the Korean one the files' order gives.
        assert_eq!(first('\u{4E2D}'), Some("Microsoft YaHei UI"));
        assert_eq!(first('\u{3001}'), Some("Microsoft YaHei UI"));
        assert_eq!(first('\u{20000}'), Some("Microsoft YaHei UI"));
        // Kana and Hangul, which the Chinese fonts have too.
        assert_eq!(first('\u{3042}'), Some("Yu Gothic UI"));
        assert_eq!(first('\u{30A2}'), Some("Yu Gothic UI"));
        assert_eq!(first('\u{D55C}'), Some("Malgun Gothic"));
        assert_eq!(first('\u{0E01}'), Some("Leelawadee UI"));
        assert_eq!(first('\u{0915}'), Some("Nirmala UI"));
        assert_eq!(first('\u{1F600}'), Some("Segoe UI Emoji"));
        // No script is asked of another's fonts: each is read whole to be
        // asked, and the Chinese, Japanese and Korean ones are large.
        let cjk = [
            "Microsoft YaHei UI",
            "Microsoft JhengHei UI",
            "Yu Gothic UI",
            "Malgun Gothic",
        ];
        for c in [
            '\u{0E01}',
            '\u{0915}',
            '\u{1200}',
            '\u{13A0}',
            '\u{1F600}',
            '\u{0416}',
        ] {
            assert!(after_defaults(c).iter().all(|f| !cjk.contains(f)), "{c:?}");
        }
        // Symbols, and the emoji among them, are left to the files' order,
        // which reaches the emoji font before the symbol one.
        for c in [
            'a', '\u{2192}', '\u{25B6}', '\u{2705}', '\u{2764}', '\u{E700}',
        ] {
            assert!(after_defaults(c).is_empty(), "{c:?}");
        }
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn macos_asks_each_script_s_own_font_then_last_resort() {
        let after_defaults = |c: char| fallback_order(c)[DEFAULT_FAMILIES.len()..].to_vec();
        let first = |c: char| after_defaults(c).first().copied();
        assert_eq!(first('\u{4E2D}'), Some("Hiragino Sans GB"));
        assert_eq!(first('\u{20000}'), Some("Hiragino Sans GB"));
        assert_eq!(first('\u{3042}'), Some("Hiragino Sans"));
        assert_eq!(first('\u{D55C}'), Some("Apple SD Gothic Neo"));
        assert_eq!(first('\u{0E01}'), Some("Thonburi"));
        assert_eq!(first('\u{0915}'), Some(".SF Devanagari"));
        assert_eq!(first('\u{05D0}'), Some(".SF Hebrew"));
        assert_eq!(first('\u{0627}'), Some(".SF Arabic"));
        // Emoji and symbols go to the wide fonts alone, never to Apple
        // Color Emoji, which has no outlines.
        for c in ['a', '\u{2192}', '\u{2705}', '\u{1F600}', '\u{E700}'] {
            assert_eq!(
                after_defaults(c),
                ["Arial Unicode MS", "Apple Symbols", ".LastResort"],
                "{c:?}"
            );
        }
        for c in ['a', '\u{4E2D}', '\u{1F600}', '\u{10FFFD}'] {
            assert_eq!(fallback_order(c).last(), Some(&".LastResort"), "{c:?}");
        }
    }

    /// On a Mac's own fonts: the names Flutter asks for find SF, and a
    /// character no other font has ends at Last Resort.
    #[cfg(target_os = "macos")]
    #[test]
    fn macos_finds_sf_and_falls_back_to_last_resort() {
        let c = FontCollection::new();
        let style = FontStyle {
            weight: 400,
            italic: false,
        };
        for name in [
            ".AppleSystemUIFont",
            "CupertinoSystemText",
            "CupertinoSystemDisplay",
        ] {
            let found = c.find(&[name.to_owned()], style);
            assert_eq!(found.len(), 1, "{name}");
            assert_eq!(found[0].family, "System Font", "{name}");
        }
        // No family named: the default one.
        assert_eq!(c.find(&[], style)[0].family, "System Font");
        let family = |ch| c.fallback(ch, style).map(|f| f.family.clone());
        assert_eq!(family('\u{4E2D}').as_deref(), Some("Hiragino Sans GB"));
        assert_eq!(family('\u{1F600}').as_deref(), Some(".LastResort"));
        assert_eq!(family('\u{10FFFD}').as_deref(), Some(".LastResort"));
    }

    #[test]
    fn the_default_families_are_asked_first_for_any_character() {
        for c in ['a', '\u{4E2D}', '\u{1F600}'] {
            let order = fallback_order(c);
            assert_eq!(&order[..DEFAULT_FAMILIES.len()], DEFAULT_FAMILIES, "{c:?}");
        }
    }

    #[test]
    fn data_that_is_no_font_is_none() {
        for data in [
            vec![],
            vec![0u8; 12],
            b"OTTO\0\x01\0\0garbage".to_vec(),
            vec![0xFF; 4096],
        ] {
            assert!(Face::new(Arc::new(data), 0, "x").is_none());
        }
        let c = FontCollection::without_system_fonts();
        assert!(!c.add_font(vec![1, 2, 3], "x"));
    }

    #[test]
    fn css_weight_matching() {
        let s = styles(&[(300, false), (500, false), (700, false)]);
        let w = |weight| {
            match_style_index(
                &s,
                FontStyle {
                    weight,
                    italic: false,
                },
            )
            .map(|i| s[i].weight)
        };
        assert_eq!(w(400), Some(500), "400 looks up to 500 first");
        assert_eq!(w(350), Some(300), "below 400 looks lighter first");
        assert_eq!(w(600), Some(700), "above 500 looks heavier first");
        assert_eq!(w(800), Some(700));
        assert_eq!(w(700), Some(700));
        let s = styles(&[(300, false), (700, false)]);
        let w = |weight| {
            match_style_index(
                &s,
                FontStyle {
                    weight,
                    italic: false,
                },
            )
            .map(|i| s[i].weight)
        };
        assert_eq!(w(400), Some(300), "then lighter, before heavier past 500");
    }

    #[test]
    fn slant_before_weight() {
        let s = styles(&[(400, false), (700, true)]);
        let i = match_style_index(
            &s,
            FontStyle {
                weight: 400,
                italic: true,
            },
        );
        assert_eq!(i, Some(1));
        // No italic face: the weight decides among the upright ones.
        let s = styles(&[(300, false), (400, false)]);
        assert_eq!(
            match_style_index(
                &s,
                FontStyle {
                    weight: 400,
                    italic: true
                }
            ),
            Some(1)
        );
    }
}
