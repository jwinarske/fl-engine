//! The clipboard: the system's general pasteboard, its text alone.

use std::ffi::c_void;
use std::sync::mpsc;
use std::time::Duration;

use crate::objc::{autoreleased, class, msg, string, string_of, Id};
use crate::view::on_main;

/// How long an answer is waited for. Reading may have macOS ask the user
/// first, if another application put the text there.
const ANSWER_WITHIN: Duration = Duration::from_secs(60);

/// The system's clipboard, which other applications copy to and paste
/// from. Reached on the main thread, from any other: that is to be in
/// [`crate::pump_events`], or the answer is none after a minute.
#[derive(Debug, Clone, Copy, Default)]
pub struct Clipboard;

impl fl_input::text::Clipboard for Clipboard {
    fn set_text(&mut self, text: &str) {
        let text = text.to_owned();
        on_main(
            |text: String| autoreleased(|| write(general(), &text)),
            text,
        );
    }

    fn clear(&mut self) {
        on_main(|()| autoreleased(|| clear(general())), ());
    }

    fn text(&mut self) -> Option<String> {
        ask(|| read(general())).flatten()
    }

    /// Without reading it, which the user would be asked about.
    fn has_text(&mut self) -> bool {
        ask(|| has(general())).unwrap_or(false)
    }
}

/// What `f` answers on the main thread; `None` if it does not in time.
fn ask<T: Send + 'static>(f: fn() -> T) -> Option<T> {
    let (tx, rx) = mpsc::channel();
    on_main(
        |(f, tx): (fn() -> T, mpsc::Sender<T>)| {
            // None to hear it, if it waited no longer.
            let _ = tx.send(autoreleased(f));
        },
        (f, tx),
    );
    rx.recv_timeout(ANSWER_WITHIN).ok()
}

#[link(name = "AppKit", kind = "framework")]
extern "C" {
    static NSPasteboardTypeString: *mut c_void;
}

fn general() -> Id {
    // SAFETY: a class's own message, with no argument.
    unsafe { msg!(class(c"NSPasteboard"), c"generalPasteboard" => Id) }
}

fn clear(board: Id) {
    // SAFETY: a live pasteboard.
    unsafe { msg!(board, c"clearContents" => isize) };
}

fn write(board: Id, text: &str) {
    clear(board);
    // SAFETY: a live pasteboard, and a string that lives to the end of the
    // pool this is run in.
    unsafe {
        msg!(
            board,
            c"setString:forType:",
            string(text); Id,
            NSPasteboardTypeString; Id
            => bool
        );
    }
}

fn read(board: Id) -> Option<String> {
    // SAFETY: a live pasteboard; its string, if it has one, is autoreleased.
    let text = unsafe { msg!(board, c"stringForType:", NSPasteboardTypeString; Id => Id) };
    (!text.is_null()).then(|| string_of(text))
}

fn has(board: Id) -> bool {
    // SAFETY: a live pasteboard, asked what kinds it has of an autoreleased
    // array of one.
    unsafe {
        let kinds: Id = msg!(
            class(c"NSArray"),
            c"arrayWithObject:",
            NSPasteboardTypeString; Id
            => Id
        );
        let kind: Id = msg!(board, c"availableTypeFromArray:", kinds; Id => Id);
        !kind.is_null()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// On a pasteboard of the test's own: the user's is theirs.
    #[test]
    fn text_is_written_and_read_back() {
        autoreleased(|| {
            // SAFETY: a class's own message; the pasteboard is autoreleased,
            // and its contents let go below.
            let board = unsafe { msg!(class(c"NSPasteboard"), c"pasteboardWithUniqueName" => Id) };
            assert!(!has(board));
            assert_eq!(read(board), None);
            // A NUL is a character like another, as in the framework's text.
            for text in ["a😄\n日本", "b\0c"] {
                write(board, text);
                assert!(has(board));
                assert_eq!(read(board).as_deref(), Some(text));
            }
            clear(board);
            assert!(!has(board));
            assert_eq!(read(board), None);
            // SAFETY: the pasteboard made above.
            unsafe { msg!(board, c"releaseGlobally" => ()) };
        });
    }
}
