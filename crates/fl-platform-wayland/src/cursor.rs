//! The mouse's cursor over the window: asked of the compositor by name
//! where it takes one (`wp_cursor_shape_v1`), and otherwise an image of the
//! system's cursor theme, which is the client's to draw.

use std::fs::File;
use std::io::Write;
use std::os::fd::AsFd;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use rustix::event::{eventfd, EventfdFlags};
use rustix::fd::OwnedFd;
use rustix::fs::{memfd_create, MemfdFlags};
use wayland_client::protocol::{wl_buffer::WlBuffer, wl_shm, wl_shm::WlShm};
use wayland_client::QueueHandle;
use wayland_protocols::wp::cursor_shape::v1::client::wp_cursor_shape_device_v1::Shape;
use xcursor::parser::{parse_xcursor, Image as Picture};

use crate::ime::Field;
use crate::window::App;

/// What other threads ask of the window's, and how they wake it.
pub(crate) struct Asks {
    /// The cursor's name in a theme, or `none`.
    cursor: Mutex<String>,
    field: Mutex<Field>,
    drawn: AtomicBool,
    ended: AtomicBool,
    wake: OwnedFd,
}

impl Asks {
    pub(crate) fn new() -> std::io::Result<Asks> {
        Ok(Asks {
            cursor: Mutex::new(fl_input::FALLBACK_CURSOR.into()),
            field: Mutex::default(),
            drawn: AtomicBool::new(false),
            ended: AtomicBool::new(false),
            wake: eventfd(0, EventfdFlags::CLOEXEC | EventfdFlags::NONBLOCK)?,
        })
    }

    /// Readable once something is asked.
    pub(crate) fn fd(&self) -> &OwnedFd {
        &self.wake
    }

    /// The thread is to look at what is asked.
    fn wake(&self) {
        // It cannot fail but by a count at its most, which is as good.
        let _ = rustix::io::write(&self.wake, &1u64.to_ne_bytes());
    }

    /// The window has a frame.
    pub(crate) fn draw(&self) {
        self.drawn.store(true, Ordering::Release);
        self.wake();
    }

    pub(crate) fn drawn(&self) -> bool {
        self.drawn.load(Ordering::Acquire)
    }

    /// The window's thread is to end.
    pub(crate) fn end(&self) {
        self.ended.store(true, Ordering::Release);
        self.wake();
    }

    /// What is asked now: the cursor to show, or `None` to end; whether the
    /// window has a frame is [`Asks::drawn`]'s. The thread is woken again by
    /// what is asked after this.
    pub(crate) fn take(&self) -> Option<String> {
        let mut count = [0; 8];
        let _ = rustix::io::read(&self.wake, &mut count);
        if self.ended.load(Ordering::Acquire) {
            return None;
        }
        Some(self.name().clone())
    }

    /// The app's text input has this to say of its field.
    pub(crate) fn field(&self, says: impl FnOnce(&mut Field)) {
        let mut field = self.field.lock().unwrap_or_else(PoisonError::into_inner);
        let before = field.clone();
        says(&mut field);
        let changed = *field != before;
        drop(field);
        if changed {
            self.wake();
        }
    }

    /// The field as it is now.
    pub(crate) fn now(&self) -> Field {
        let field = self.field.lock();
        field.unwrap_or_else(PoisonError::into_inner).clone()
    }

    fn name(&self) -> std::sync::MutexGuard<'_, String> {
        self.cursor.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// The window's mouse cursor, for the engine to choose. It may outlive the
/// window, and then shows nothing.
#[derive(Clone)]
pub struct Cursor(pub(crate) Arc<Asks>);

impl fl_input::MouseCursor for Cursor {
    fn activate(&mut self, name: &str) {
        let mut now = self.0.name();
        if *now != name {
            name.clone_into(&mut now);
            drop(now);
            self.0.wake();
        }
    }
}

/// The protocol's shape of a theme's name, which are CSS's both.
pub(crate) fn shape(name: &str) -> Option<Shape> {
    Some(match name {
        "default" => Shape::Default,
        "context-menu" => Shape::ContextMenu,
        "help" => Shape::Help,
        "pointer" => Shape::Pointer,
        "progress" => Shape::Progress,
        "wait" => Shape::Wait,
        "cell" => Shape::Cell,
        "crosshair" => Shape::Crosshair,
        "text" => Shape::Text,
        "vertical-text" => Shape::VerticalText,
        "alias" => Shape::Alias,
        "copy" => Shape::Copy,
        "move" => Shape::Move,
        "no-drop" => Shape::NoDrop,
        "not-allowed" => Shape::NotAllowed,
        "grab" => Shape::Grab,
        "grabbing" => Shape::Grabbing,
        "e-resize" => Shape::EResize,
        "n-resize" => Shape::NResize,
        "ne-resize" => Shape::NeResize,
        "nw-resize" => Shape::NwResize,
        "s-resize" => Shape::SResize,
        "se-resize" => Shape::SeResize,
        "sw-resize" => Shape::SwResize,
        "w-resize" => Shape::WResize,
        "ew-resize" => Shape::EwResize,
        "ns-resize" => Shape::NsResize,
        "nesw-resize" => Shape::NeswResize,
        "nwse-resize" => Shape::NwseResize,
        "col-resize" => Shape::ColResize,
        "row-resize" => Shape::RowResize,
        "all-scroll" => Shape::AllScroll,
        "zoom-in" => Shape::ZoomIn,
        "zoom-out" => Shape::ZoomOut,
        _ => return None,
    })
}

/// What a theme from before CSS's names has for one.
fn older(name: &str) -> &'static [&'static str] {
    match name {
        "pointer" => &["hand2", "hand1"],
        "text" => &["xterm"],
        "crosshair" => &["cross"],
        "wait" => &["watch"],
        "progress" => &["left_ptr_watch", "watch"],
        "help" => &["question_arrow"],
        "move" | "all-scroll" => &["fleur"],
        "grab" => &["openhand", "hand1"],
        "grabbing" => &["closedhand", "fleur"],
        "not-allowed" | "no-drop" => &["crossed_circle"],
        "ew-resize" | "col-resize" => &["sb_h_double_arrow"],
        "ns-resize" | "row-resize" => &["sb_v_double_arrow"],
        "e-resize" => &["right_side"],
        "w-resize" => &["left_side"],
        "n-resize" => &["top_side"],
        "s-resize" => &["bottom_side"],
        "ne-resize" => &["top_right_corner"],
        "nw-resize" => &["top_left_corner"],
        "se-resize" => &["bottom_right_corner"],
        "sw-resize" => &["bottom_left_corner"],
        "default" => &["left_ptr"],
        _ => &[],
    }
}

/// A cursor's image, or one of an animated one's.
pub(crate) struct Image {
    pub(crate) buffer: WlBuffer,
    /// In logical pixels: how large it is shown, and the point of it that is
    /// the mouse's.
    pub(crate) size: (i32, i32),
    pub(crate) hot: (i32, i32),
    /// How long it is shown before the next.
    pub(crate) delay: Duration,
}

/// The logical size of a cursor, where the environment says none.
const SIZE: u32 = 24;
/// The largest side and the most images a cursor file is believed to have.
const MAX_PICTURE: u32 = 1024;
const MAX_PICTURES: usize = 256;

/// The system's cursor theme (`XCURSOR_THEME`, `XCURSOR_SIZE`,
/// `XCURSOR_PATH`), read as its cursors are asked for.
pub(crate) struct Theme {
    shm: WlShm,
    /// The theme, and those looked in after it.
    names: Vec<String>,
    size: u32,
    /// What has been read, by name and scale: none, for one there is none
    /// of.
    read: Vec<((String, u32), Vec<Image>)>,
}

impl Theme {
    pub(crate) fn new(shm: WlShm) -> Theme {
        let named = std::env::var("XCURSOR_THEME")
            .ok()
            .filter(|n| !n.is_empty());
        let size = std::env::var("XCURSOR_SIZE")
            .ok()
            .and_then(|size| size.parse().ok())
            .filter(|size| (1..=512).contains(size));
        Theme {
            shm,
            names: named
                .into_iter()
                .chain(["default".to_owned(), "Adwaita".to_owned()])
                .collect(),
            size: size.unwrap_or(SIZE),
            read: Vec::new(),
        }
    }

    /// The images of the cursor `name` for a window `scale` 120ths of a
    /// pixel to a logical one: empty if the theme has not even an arrow.
    pub(crate) fn images(&mut self, name: &str, scale: u32, handle: &QueueHandle<App>) -> &[Image] {
        let at = match self
            .read
            .iter()
            .position(|((n, s), _)| n == name && *s == scale)
        {
            Some(at) => at,
            None => {
                let images = self.pictures(name).and_then(|pictures| {
                    self.images_of(&pictures, f64::from(scale) / 120.0, handle)
                        .map_err(|e| eprintln!("fl-platform-wayland: the cursor {name}: {e}"))
                        .ok()
                });
                self.read
                    .push(((name.to_owned(), scale), images.unwrap_or_default()));
                self.read.len() - 1
            }
        };
        &self.read[at].1
    }

    fn pictures(&self, name: &str) -> Option<Vec<Picture>> {
        search(&self.names, name, |theme, name| {
            let path = xcursor::CursorTheme::load(theme).load_icon(name)?;
            let file = std::fs::read(path).ok()?;
            let pictures = holds(&file).then(|| parse_xcursor(&file))??;
            (!pictures.is_empty()).then_some(pictures)
        })
    }

    /// The pictures of the size nearest what is wanted at `scale`, in memory
    /// the compositor reads.
    fn images_of(
        &self,
        pictures: &[Picture],
        scale: f64,
        handle: &QueueHandle<App>,
    ) -> std::io::Result<Vec<Image>> {
        let pictures = nearest(pictures, (f64::from(self.size) * scale).round() as u32);
        let bytes: usize = pictures.iter().map(|p| p.pixels_rgba.len()).sum();
        let Ok(length) = i32::try_from(bytes) else {
            return Err(std::io::Error::other("its images are too large"));
        };
        if length == 0 {
            return Ok(Vec::new());
        }
        let mut file = File::from(memfd_create("fl-cursor", MemfdFlags::CLOEXEC)?);
        for picture in &pictures {
            file.write_all(&picture.pixels_rgba)?;
        }
        let pool = self.shm.create_pool(file.as_fd(), length, handle, ());
        let mut offset = 0;
        let images = pictures
            .iter()
            .map(|picture| {
                let (width, height) = (picture.width as i32, picture.height as i32);
                // Its pixels are in the file's order, ARGB words with the
                // least byte first, which is this format's.
                let buffer = pool.create_buffer(
                    offset,
                    width,
                    height,
                    width * 4,
                    wl_shm::Format::Argb8888,
                    handle,
                    (),
                );
                offset += picture.pixels_rgba.len() as i32;
                // Shown smaller by as much as it was found larger for the
                // scale: a theme with no larger one is shown as it is.
                let ratio =
                    (f64::from(picture.size) / f64::from(self.size)).clamp(1.0, scale.max(1.0));
                let shown = |pixels: u32| (f64::from(pixels) / ratio).round() as i32;
                Image {
                    buffer,
                    size: (shown(picture.width).max(1), shown(picture.height).max(1)),
                    hot: (shown(picture.xhot), shown(picture.yhot)),
                    delay: Duration::from_millis(picture.delay.into()),
                }
            })
            .collect();
        // The buffers keep the memory.
        pool.destroy();
        Ok(images)
    }
}

/// What `find` has of the cursor `name`: by any of its names in the theme
/// chosen before one after it, and the arrow if no theme has it.
fn search<T>(themes: &[String], name: &str, find: impl Fn(&str, &str) -> Option<T>) -> Option<T> {
    let own = |theme: &String| {
        std::iter::once(&name)
            .chain(older(name))
            .find_map(|name| find(theme, name))
    };
    let arrow = |theme: &String| ["default", "left_ptr"].iter().find_map(|n| find(theme, n));
    themes
        .iter()
        .find_map(own)
        .or_else(|| themes.iter().find_map(arrow))
}

/// Whether a cursor file is as large as the images it lists, which are copied
/// as it is read: one image listed over and over is a small file and a great
/// deal of memory.
fn holds(file: &[u8]) -> bool {
    const IMAGE: u32 = 0xfffd_0002;
    let word = |at: usize| {
        let bytes = file.get(at..at.checked_add(4)?)?;
        Some(u32::from_le_bytes(bytes.try_into().ok()?))
    };
    let listed = || {
        let (header, entries) = (word(4)? as usize, word(12)? as usize);
        let mut bytes = 0_u64;
        for entry in 0..entries {
            let at = header.checked_add(entry.checked_mul(12)?)?;
            if word(at)? == IMAGE {
                let image = word(at + 8)? as usize;
                let side = |from: usize| Some(u64::from(word(image.checked_add(from)?)?));
                bytes = bytes.checked_add(side(16)?.checked_mul(side(20)?)?.checked_mul(4)?)?;
            }
        }
        Some(bytes)
    };
    listed().is_some_and(|bytes| bytes <= file.len() as u64)
}

/// The pictures of the nominal size nearest `size`, of those that are whole:
/// a file is not trusted to be.
fn nearest(pictures: &[Picture], size: u32) -> Vec<&Picture> {
    let whole = |p: &&Picture| {
        (1..=MAX_PICTURE).contains(&p.width)
            && (1..=MAX_PICTURE).contains(&p.height)
            && p.pixels_rgba.len() as u64 == u64::from(p.width) * u64::from(p.height) * 4
            && p.xhot <= p.width
            && p.yhot <= p.height
    };
    let nearest = pictures
        .iter()
        .filter(whole)
        .min_by_key(|p| p.size.abs_diff(size))
        .map(|p| p.size);
    pictures
        .iter()
        .filter(whole)
        .filter(|p| Some(p.size) == nearest)
        .take(MAX_PICTURES)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Every name the framework's cursors have is one the protocol has.
    #[test]
    fn each_cursor_flutter_has_is_a_shape() {
        for kind in [
            "alias",
            "allScroll",
            "basic",
            "cell",
            "click",
            "contextMenu",
            "copy",
            "forbidden",
            "grab",
            "grabbing",
            "help",
            "move",
            "noDrop",
            "precise",
            "progress",
            "text",
            "resizeColumn",
            "resizeDown",
            "resizeDownLeft",
            "resizeDownRight",
            "resizeLeft",
            "resizeLeftRight",
            "resizeRight",
            "resizeRow",
            "resizeUp",
            "resizeUpDown",
            "resizeUpLeft",
            "resizeUpRight",
            "resizeUpLeftDownRight",
            "resizeUpRightDownLeft",
            "verticalText",
            "wait",
            "zoomIn",
            "zoomOut",
        ] {
            let name = fl_input::cursor_name(kind);
            assert!(shape(name).is_some(), "{kind}: {name}");
            assert!(kind == "basic" || name != "default", "{kind}");
        }
        assert_eq!(shape("none"), None);
    }

    #[test]
    fn the_theme_chosen_comes_before_a_newer_name() {
        let themes = ["Old".to_owned(), "New".to_owned()];
        let found = |name| {
            search(&themes, name, |theme, name| {
                let there = match theme {
                    "Old" => ["left_ptr", "hand2"].contains(&name),
                    _ => ["default", "pointer", "wait"].contains(&name),
                };
                there.then(|| format!("{theme} {name}"))
            })
            .unwrap()
        };
        assert_eq!(found("default"), "Old left_ptr");
        assert_eq!(found("pointer"), "Old hand2");
        assert_eq!(found("wait"), "New wait");
        assert_eq!(found("zoom-in"), "Old left_ptr");
    }

    #[test]
    fn a_file_smaller_than_the_images_it_lists_is_not_read() {
        let words =
            |words: &[u32]| -> Vec<u8> { words.iter().flat_map(|w| w.to_le_bytes()).collect() };
        // A header, so many entries for the one image after them, and it.
        let file = |entries: u32| {
            let at = 16 + entries * 12;
            let mut file = words(&[0x7275_6358, 16, 0x1_0000, entries]);
            for _ in 0..entries {
                file.extend(words(&[0xfffd_0002, 24, at]));
            }
            file.extend(words(&[36, 0xfffd_0002, 24, 1, 8, 8, 0, 0, 0]));
            file.extend([0; 8 * 8 * 4]);
            file
        };
        assert!(holds(&file(1)));
        assert_eq!(parse_xcursor(&file(1)).unwrap().len(), 1);
        assert!(!holds(&file(50)));
        assert!(!holds(&file(1)[..40]) && !holds(b""));
    }

    #[test]
    fn the_size_nearest_is_taken_and_what_is_not_whole_is_not() {
        let picture = |size: u32, width: u32, bytes: usize| Picture {
            size,
            width,
            height: 2,
            xhot: 0,
            yhot: 0,
            delay: 0,
            pixels_rgba: vec![0; bytes],
            pixels_argb: Vec::new(),
        };
        let all = [
            picture(24, 2, 16),
            picture(48, 4, 32),
            // An animation's second.
            picture(48, 4, 32),
            // Cut short, no size at all, and one past any there is.
            picture(36, 4, 31),
            picture(36, 0, 0),
            picture(36, 1 << 30, 8),
        ];
        let sizes = |size| {
            nearest(&all, size)
                .iter()
                .map(|p| p.size)
                .collect::<Vec<_>>()
        };
        assert_eq!(sizes(24), [24]);
        assert_eq!(sizes(40), [48, 48]);
        assert_eq!(sizes(1000), [48, 48]);
        assert!(nearest(&[], 24).is_empty());
    }
}
