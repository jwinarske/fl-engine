//! The clipboard: the system's, its Unicode text alone (`CF_UNICODETEXT`),
//! as the stock Windows embedder has it (`platform_handler.cc`).

use std::sync::OnceLock;
use std::time::Duration;

use crate::window::Msg;

/// The system's clipboard, which other applications copy to and paste
/// from, reached from any thread. What is put there is owned by a hidden
/// window of the process's own, as the stock embedder's is: no app's
/// window, so it is had with none open, or after one is gone.
#[derive(Clone, Copy, Debug, Default)]
pub struct Clipboard;

/// How often, and how long apart, the clipboard is asked for while another
/// application has it open: it holds it a moment.
const TRIES: u32 = 10;
const APART: Duration = Duration::from_millis(10);

/// The hidden window that owns what is put on the clipboard: a message-only
/// window, of the system's `STATIC` class, so no class of this crate's is
/// registered for it. Made at first use, on a thread of its own that reads
/// its messages for as long as the process runs: the system sends the
/// owner a message when another application empties the clipboard, and
/// that application waits for it to be read. `None` if it could not be
/// made.
fn owner() -> Option<isize> {
    static OWNER: OnceLock<Option<isize>> = OnceLock::new();
    *OWNER.get_or_init(|| {
        let (made, owner) = std::sync::mpsc::channel();
        std::thread::Builder::new()
            .name("fl-clipboard".into())
            .spawn(move || {
                let class: Vec<u16> = "STATIC\0".encode_utf16().collect();
                // SAFETY: a predefined class, a message-only window of this
                // thread's, and the thread's own loop over its messages.
                unsafe {
                    let hwnd = CreateWindowExW(
                        0,
                        class.as_ptr(),
                        std::ptr::null(),
                        0,
                        0,
                        0,
                        0,
                        0,
                        HWND_MESSAGE,
                        0,
                        0,
                        std::ptr::null_mut(),
                    );
                    let _ = made.send((hwnd != 0).then_some(hwnd));
                    if hwnd == 0 {
                        return;
                    }
                    let mut msg = Msg::default();
                    while GetMessageW(&mut msg, 0, 0, 0) > 0 {
                        DispatchMessageW(&msg);
                    }
                }
            })
            .ok()?;
        owner.recv().ok().flatten()
    })
}

impl Clipboard {
    /// The system's clipboard.
    pub fn new() -> Clipboard {
        Clipboard
    }

    /// Opens the clipboard, the hidden window owning it, for the length of
    /// `f`, which is told whether it has an owner; `None` if another
    /// application kept it open.
    fn open<T>(self, f: impl FnOnce(bool) -> T) -> Option<T> {
        let owner = owner();
        for _ in 0..TRIES {
            // SAFETY: a plain call; the window, if any, lives as long as
            // the process.
            if unsafe { OpenClipboard(owner.unwrap_or(0)) } != 0 {
                let out = f(owner.is_some());
                // SAFETY: opened here.
                unsafe { CloseClipboard() };
                return Some(out);
            }
            std::thread::sleep(APART);
        }
        None
    }
}

/// `text` as the clipboard has text: UTF-16, ending at a zero. One within
/// it would end it early for the applications that paste it, and is the
/// replacement character instead, as the stock embedder has it.
fn wide(text: &str) -> Vec<u16> {
    text.encode_utf16()
        .map(|u| if u == 0 { 0xfffd } else { u })
        .chain([0])
        .collect()
}

impl fl_input::text::Clipboard for Clipboard {
    fn set_text(&mut self, text: &str) {
        let wide = wide(text);
        // The text's block, made before the clipboard is touched: if it
        // cannot be, what the user had there stays.
        // SAFETY: a movable block of the text's size, written while locked.
        let block = unsafe {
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
            block
        };
        let given = self.open(|owned| {
            // With no owner the system would refuse the text, emptied.
            // SAFETY: the clipboard is open, the hidden window owning it;
            // the block is the system's once it takes it.
            owned
                && unsafe { EmptyClipboard() != 0 && SetClipboardData(CF_UNICODETEXT, block) != 0 }
        });
        if given != Some(true) {
            // SAFETY: the block is still this process's, the system not
            // having taken it.
            unsafe { GlobalFree(block) };
        }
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

    /// Without opening it: Unicode text, or the system's code page's, which
    /// it reads as Unicode.
    fn has_text(&mut self) -> bool {
        // SAFETY: plain calls.
        unsafe {
            IsClipboardFormatAvailable(CF_UNICODETEXT) != 0
                || IsClipboardFormatAvailable(CF_TEXT) != 0
        }
    }
}

const CF_TEXT: u32 = 1;
const CF_UNICODETEXT: u32 = 13;
/// The parent of a message-only window.
const HWND_MESSAGE: isize = -3;
const GMEM_MOVEABLE: u32 = 0x0002;

#[link(name = "user32")]
extern "system" {
    fn OpenClipboard(owner: isize) -> i32;
    fn CloseClipboard() -> i32;
    fn EmptyClipboard() -> i32;
    fn GetClipboardData(format: u32) -> isize;
    fn SetClipboardData(format: u32, data: isize) -> isize;
    fn IsClipboardFormatAvailable(format: u32) -> i32;
    fn CreateWindowExW(
        ex_style: u32,
        class: *const u16,
        title: *const u16,
        style: u32,
        x: i32,
        y: i32,
        width: i32,
        height: i32,
        parent: isize,
        menu: isize,
        instance: isize,
        param: *mut std::ffi::c_void,
    ) -> isize;
    fn GetMessageW(msg: *mut Msg, hwnd: isize, first: u32, last: u32) -> i32;
    fn DispatchMessageW(msg: *const Msg) -> isize;
    #[cfg(test)]
    fn SendMessageW(hwnd: isize, msg: u32, wparam: usize, lparam: isize) -> isize;
}

#[cfg(test)]
const WM_GETTEXTLENGTH: u32 = 0x000e;

#[link(name = "kernel32")]
extern "system" {
    fn GlobalAlloc(flags: u32, bytes: usize) -> isize;
    fn GlobalFree(block: isize) -> isize;
    fn GlobalLock(block: isize) -> *mut std::ffi::c_void;
    fn GlobalUnlock(block: isize) -> i32;
    fn GlobalSize(block: isize) -> usize;
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A zero within the text is the replacement character, so that other
    /// applications paste all of it; the text ends at one.
    #[test]
    fn a_zero_within_is_replaced_and_one_ends_it() {
        assert_eq!(wide("a\0b"), [0x61, 0xfffd, 0x62, 0]);
        assert_eq!(wide("😄"), [0xd83d, 0xde04, 0]);
        assert_eq!(wide(""), [0]);
    }

    /// The hidden owner is made once, a message-only window, and its thread
    /// reads its messages: one sent to it is answered.
    #[test]
    fn the_owner_is_one_hidden_window_that_answers() {
        let hwnd = owner().expect("the clipboard's owner was not made");
        assert_eq!(owner(), Some(hwnd));
        // SAFETY: a live window of this process's; a message any window
        // answers, sent across threads and so answered on its own.
        let length = unsafe { SendMessageW(hwnd, WM_GETTEXTLENGTH, 0, 0) };
        assert_eq!(length, 0);
    }
}
