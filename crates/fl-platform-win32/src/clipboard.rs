//! The clipboard: the system's, its Unicode text alone (`CF_UNICODETEXT`).

use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::Duration;

use crate::window::Shared;

/// The system's clipboard, which other applications copy to and paste
/// from, reached from any thread ([`crate::Window::clipboard`]). The
/// window owns what is put on it, and once it is gone what is put there is
/// lost: Windows would not have it otherwise.
#[derive(Clone)]
pub struct Clipboard {
    pub(crate) hwnd: isize,
    pub(crate) shared: Arc<Shared>,
}

/// How often, and how long apart, the clipboard is asked for while another
/// application has it open: it holds it a moment.
const TRIES: u32 = 10;
const APART: Duration = Duration::from_millis(10);

impl Clipboard {
    /// Opens the clipboard, the window owning it while it is live, for the
    /// length of `f`; `None` if another application kept it.
    fn open<T>(&self, f: impl FnOnce(bool) -> T) -> Option<T> {
        let live = !self.shared.destroyed.load(Ordering::Acquire);
        let owner = if live { self.hwnd } else { 0 };
        for _ in 0..TRIES {
            // SAFETY: a plain call; the window is live or none is named.
            if unsafe { OpenClipboard(owner) } != 0 {
                let out = f(live);
                // SAFETY: opened here.
                unsafe { CloseClipboard() };
                return Some(out);
            }
            std::thread::sleep(APART);
        }
        None
    }
}

impl fl_input::text::Clipboard for Clipboard {
    fn set_text(&mut self, text: &str) {
        let wide: Vec<u16> = text.encode_utf16().chain([0]).collect();
        self.open(|live| {
            // With no owner the system would refuse the text, emptied.
            if !live {
                return;
            }
            // SAFETY: the clipboard is open, the window owning it; a
            // movable block of the text's size, written while locked and
            // then the system's, or freed if the system refused it.
            unsafe {
                EmptyClipboard();
                let block = GlobalAlloc(GMEM_MOVEABLE, wide.len() * 2);
                if block == 0 {
                    return;
                }
                let to = GlobalLock(block).cast::<u16>();
                if to.is_null() {
                    GlobalFree(block);
                    return;
                }
                std::ptr::copy_nonoverlapping(wide.as_ptr(), to, wide.len());
                GlobalUnlock(block);
                if SetClipboardData(CF_UNICODETEXT, block) == 0 {
                    GlobalFree(block);
                }
            }
        });
    }

    fn text(&mut self) -> Option<String> {
        self.open(|_| {
            // SAFETY: the clipboard is open. The block is the system's,
            // read while locked, to its terminating zero or its end.
            unsafe {
                let block = GetClipboardData(CF_UNICODETEXT);
                if block == 0 {
                    return None;
                }
                let from = GlobalLock(block).cast::<u16>().cast_const();
                if from.is_null() {
                    return None;
                }
                let units = std::slice::from_raw_parts(from, GlobalSize(block) / 2);
                let len = units.iter().position(|&u| u == 0).unwrap_or(units.len());
                let text = String::from_utf16_lossy(&units[..len]);
                GlobalUnlock(block);
                Some(text)
            }
        })
        .flatten()
    }

    /// Without opening it.
    fn has_text(&mut self) -> bool {
        // SAFETY: a plain call.
        unsafe { IsClipboardFormatAvailable(CF_UNICODETEXT) != 0 }
    }
}

const CF_UNICODETEXT: u32 = 13;
const GMEM_MOVEABLE: u32 = 0x0002;

#[link(name = "user32")]
extern "system" {
    fn OpenClipboard(owner: isize) -> i32;
    fn CloseClipboard() -> i32;
    fn EmptyClipboard() -> i32;
    fn GetClipboardData(format: u32) -> isize;
    fn SetClipboardData(format: u32, data: isize) -> isize;
    fn IsClipboardFormatAvailable(format: u32) -> i32;
}

#[link(name = "kernel32")]
extern "system" {
    fn GlobalAlloc(flags: u32, bytes: usize) -> isize;
    fn GlobalFree(block: isize) -> isize;
    fn GlobalLock(block: isize) -> *mut std::ffi::c_void;
    fn GlobalUnlock(block: isize) -> i32;
    fn GlobalSize(block: isize) -> usize;
}
