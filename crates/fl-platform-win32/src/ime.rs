//! An input method's composing, as the stock Windows embedder has it
//! (`text_input_manager.cc`, `flutter_window.cc`): the IMM32 messages a
//! window is sent while the user composes, told as fl-input's
//! [`ImEvent`]s, which the text handler takes as it does GTK's.
//!
//! The composing text is the app's to show, in its field: the system's own
//! composition window is not shown. Its candidate window is put below the
//! caret, or the composing text, that the field says it has.

use std::cell::{Cell, RefCell};
use std::sync::atomic::Ordering;
use std::sync::{Arc, PoisonError};

use fl_input::text::{Direct, ImEvent, InputMethod};
use fl_input::xkb::XkbKey;

use crate::window::{Event, Point, Rect, Shared};

/// The text input of a window's app: what an app's engine has for its
/// input method ([`crate::Window::typing`]). Keys type their characters,
/// as with no input method; what an IME composes comes as
/// [`Event::Text`]. One kept after its window is gone does nothing.
#[derive(Clone)]
pub struct Typing {
    pub(crate) hwnd: isize,
    pub(crate) shared: Arc<Shared>,
    /// The app's scale, if it is not the display's.
    pub(crate) scale: Option<f64>,
}

impl Typing {
    /// The same, for an app laid out at `scale` physical pixels to its
    /// logical one, not at the display's: where its caret is, in physical
    /// pixels, is had by it.
    #[must_use]
    pub fn at_scale(mut self, scale: f64) -> Typing {
        self.scale = (scale.is_finite() && scale > 0.0).then_some(scale);
        self
    }

    fn post(&self, msg: u32) {
        self.post_with(msg, 0);
    }

    fn post_with(&self, msg: u32, wparam: usize) {
        // The window's thread sets `destroyed` before the handle is freed,
        // as for `Cursor`.
        if self.shared.destroyed.load(Ordering::Acquire) {
            return;
        }
        // SAFETY: a message posted to a window that may have gone is
        // refused, not undefined.
        unsafe { PostMessageW(self.hwnd, msg, wparam, 0) };
    }
}

impl InputMethod for Typing {
    fn filter_key(&mut self, key: &XkbKey, events: &mut Vec<ImEvent>) -> bool {
        // A key an IME takes is not told (`VK_PROCESSKEY`): one told is
        // the layout's.
        Direct.filter_key(key, events)
    }

    fn focus_out(&mut self) {
        self.post(WM_FL_IME_CANCEL);
    }

    fn reset(&mut self) {
        self.post(WM_FL_IME_CANCEL);
    }

    fn set_caret_rect(&mut self, rect: [f64; 4]) {
        *self
            .shared
            .caret
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = (rect, self.scale);
        self.post(WM_FL_IME_CARET);
    }

    /// The framework set the field with no composing range while it was
    /// composing (`controller.clear()`, a value set in place of what was
    /// composed, or an input mask's `controller.text = ...`): whatever the
    /// IME is composing is given up, as macOS's `set_surrounding` does.
    /// Left, it would come back with the next letter typed, in place of
    /// what the field holds. The window's thread knows
    /// whether the IME is composing, and does nothing if not. The stock
    /// embedder tells the IME nothing here.
    ///
    /// The cancel is posted: IME text the window had already sent before
    /// it may still reach the field. And one set from an older state as
    /// the user begins composing cancels what was begun.
    ///
    /// The composition there is now is the one cancelled, not one the IME
    /// begins before the window takes the cancel.
    fn framework_ended_composing(&mut self) {
        let composition = self.shared.compositions.load(Ordering::Acquire);
        self.post_with(WM_FL_IME_CANCEL, cancel_for(composition));
    }

    /// No field has the keyboard (`clearClient`): whatever the IME has is
    /// given up, as the stock embedder does, not left to land in the next
    /// field. A field's own state is not looked at: one set while an IME is
    /// beginning would be older than what it began.
    fn client_cleared(&mut self) {
        self.post(WM_FL_IME_CANCEL);
    }
}

/// `WM_FL_IME_CANCEL`'s wparam for the composition `n` counts to: never 0,
/// which is a cancel of whatever composition there is.
fn cancel_for(n: u32) -> usize {
    n as usize % (usize::MAX - 1) + 1
}

/// What the window's thread knows of composing.
#[derive(Default)]
pub(crate) struct State {
    /// Between the IME's start and end, as the holder was told.
    composing: Cell<bool>,
    /// The compositions begun, counted: [`Shared::compositions`], which is
    /// set from it as events are sent.
    begun: Cell<u32>,
    /// The holder was told composing text, not yet taken back or committed.
    preedit: Cell<bool>,
    /// A character's first half (`WM_CHAR`), until its second comes.
    high: Cell<Option<u16>>,
    /// The last key down was one an IME took (`VK_PROCESSKEY`), which is
    /// not told going down: its scan code and whether it is extended.
    processed: Cell<Option<(u16, bool)>>,
    /// The keycode told going down for a key an IME gave back, until it
    /// comes up: told then, if its release has no scan code to tell it by.
    told: Cell<Option<u16>>,
    /// The IME is being told to give up what it composed: the commit some
    /// IMEs make of it as they are, in place of a cancel, is not told.
    cancelling: Cell<bool>,
    /// The system caret was made, for IMEs that put their windows by it.
    caret: Cell<bool>,
    /// Events being made, sent together.
    made: RefCell<Vec<ImEvent>>,
}

impl State {
    fn start(&self) {
        if !self.composing.replace(true) {
            self.begun.set(self.begun.get().wrapping_add(1));
            self.made.borrow_mut().push(ImEvent::PreeditStart);
        }
    }

    fn preedit(&self, text: String, cursor: usize) {
        if text.is_empty() && !self.preedit.get() {
            return;
        }
        self.start();
        self.preedit.set(!text.is_empty());
        self.made
            .borrow_mut()
            .push(ImEvent::PreeditChanged { text, cursor });
    }

    fn commit(&self, text: String) {
        if text.is_empty() {
            return;
        }
        // Whatever was being composed is what the text takes the place of.
        self.preedit.set(false);
        self.made.borrow_mut().push(ImEvent::Commit(text));
    }

    fn end(&self) {
        if !self.composing.get() {
            return;
        }
        // Composing ended with its text not committed: taken back.
        if self.preedit.get() {
            self.preedit(String::new(), 0);
        }
        self.composing.set(false);
        self.made.borrow_mut().push(ImEvent::PreeditEnd);
    }

    fn send(&self, shared: &Shared, events: &std::sync::mpsc::Sender<Event>) {
        // The compositions begun, where the app's text input reads them,
        // before it is told of one: a cancel it sends is for that one.
        shared
            .compositions
            .store(self.begun.get(), Ordering::Release);
        let made = std::mem::take(&mut *self.made.borrow_mut());
        if !made.is_empty() {
            let _ = events.send(Event::Text(made));
        }
    }
}

/// Whether a key message is one the system's translation is wanted for: a
/// key an IME took, going down or coming up, which it composes from there,
/// or a character an input source gave as such (`VK_PACKET`), the touch
/// keyboard's or the emoji panel's. No other key is translated: its
/// character is the layout's.
pub(crate) fn translated(msg: u32, wparam: usize) -> bool {
    match msg {
        WM_KEYDOWN | WM_SYSKEYDOWN => matches!(wparam, VK_PROCESSKEY | VK_PACKET),
        WM_KEYUP | WM_SYSKEYUP => wparam == VK_PROCESSKEY,
        _ => false,
    }
}

/// Answers one of the input method's messages, or a character's, if `msg`
/// is one: `None` to have the system's default.
///
/// # Safety
///
/// On the window's thread, with the message it is handling.
pub(crate) unsafe fn message(
    state: &State,
    shared: &Shared,
    events: &std::sync::mpsc::Sender<Event>,
    hwnd: isize,
    msg: u32,
    wparam: usize,
    lparam: isize,
) -> Option<isize> {
    let scan_of = |lparam: isize| (((lparam >> 16) & 0xff) as u16, (lparam >> 24) & 1 != 0);
    match msg {
        WM_KEYDOWN | WM_SYSKEYDOWN => {
            state
                .processed
                .set((wparam == VK_PROCESSKEY).then_some(scan_of(lparam)));
            return None;
        }
        WM_KEYUP | WM_SYSKEYUP => {
            state.processed.set(None);
            let (scan, extended) = scan_of(lparam);
            // Its scan code, or the one of the key a character is.
            let scan = match (scan, wparam) {
                (0, VK_RETURN) => 0x1c,
                (0, VK_BACK) => 0x0e,
                (0, VK_TAB) => 0x0f,
                (0, VK_ESCAPE) => 0x01,
                (scan, _) => scan,
            };
            let told = state.told.get();
            // The told key coming up as itself: the window's own key
            // handling tells it.
            if told.is_some() && told == crate::keycode(scan, extended) {
                state.told.set(None);
            }
            // The told key coming up as the IME's, with no scan code: the
            // window's own key handling has nothing to tell it by. Another
            // key's release, Shift's of Shift and Enter, is not the told
            // key's.
            let told = (wparam == VK_PROCESSKEY && scan == 0)
                .then(|| state.told.take())
                .flatten();
            if let Some(keycode) = told {
                let _ = events.send(Event::Key {
                    keycode,
                    pressed: false,
                    modifiers: crate::Modifiers::now(),
                    // SAFETY: on the window's thread.
                    locks: unsafe { crate::window::locks_now() },
                });
            }
            return None;
        }
        // Every key down is let go with the keyboard, as the window's own
        // key handling has it.
        WM_KILLFOCUS => {
            state.told.set(None);
            state.processed.set(None);
            return None;
        }
        _ => {}
    }
    let answer = match msg {
        // The system's composition window is not shown: the app shows the
        // composing text in its field. A hidden caret is made for IMEs that
        // put their windows by the system's caret, not where they are told.
        WM_IME_SETCONTEXT => {
            if wparam != 0 {
                // SAFETY: the window is this thread's.
                if !state.caret.get() && unsafe { CreateCaret(hwnd, 0, 1, 1) } != 0 {
                    state.caret.set(true);
                }
                // SAFETY: on the window's thread.
                unsafe { place(hwnd, shared, state) };
            } else if state.caret.replace(false) {
                // SAFETY: the caret this thread made.
                unsafe { DestroyCaret() };
            }
            // Its flags are a `DWORD`'s.
            let lparam = (lparam as u32 & !ISC_SHOWUICOMPOSITIONWINDOW) as isize;
            // SAFETY: the system's own arguments, less one flag.
            return Some(unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) });
        }
        // Not passed on, which would show the system's composition window.
        WM_IME_STARTCOMPOSITION => {
            state.start();
            // SAFETY: on the window's thread.
            unsafe { place(hwnd, shared, state) };
            1
        }
        WM_IME_COMPOSITION => {
            // SAFETY: on the window's thread.
            let context = (unsafe { Context::of(hwnd) })?;
            let flags = lparam as u32;
            // Sent as the IME is told to give up: its commit is of what
            // was given up.
            let muted = state.cancelling.get();
            // Korean's IME commits a syllable and composes the next in one
            // message: the committed first.
            if flags & GCS_RESULTSTR != 0 && !muted {
                state.commit(context.string(GCS_RESULTSTR));
            }
            if flags & GCS_COMPSTR != 0 {
                let text = context.string(GCS_COMPSTR);
                let cursor = if flags & GCS_CURSORPOS != 0 {
                    context.cursor()
                } else {
                    text.encode_utf16().count()
                };
                state.preedit(text, cursor);
            } else if flags == 0 {
                // Nothing: the composing text was taken back.
                state.preedit(String::new(), 0);
            } else if flags & GCS_RESULTSTR == 0 && state.composing.get() {
                // Its caret, or how it is marked, changed: the text as it
                // now is, with the caret where it now is.
                let text = context.string(GCS_COMPSTR);
                state.preedit(text, context.cursor());
            }
            // Not passed on, which would send the result again as
            // characters.
            0
        }
        WM_IME_ENDCOMPOSITION => {
            state.end();
            0
        }
        // The app's field gave up on what was being composed.
        WM_FL_IME_CANCEL => {
            // One meant for a composition before this one is not taken.
            let now = cancel_for(state.begun.get());
            if state.composing.get() && (wparam == 0 || wparam == now) {
                // Taken back from the field, if it is still the one: as
                // the IME's answer to the cancel would, which is not told.
                state.end();
                // SAFETY: on the window's thread.
                if let Some(context) = unsafe { Context::of(hwnd) } {
                    // The stock embedder's: an empty string, with its
                    // terminator's length, which an IME may need in place of
                    // none.
                    let empty = [0u16];
                    state.cancelling.set(true);
                    // As the stock embedder's `AbortComposing`: the
                    // candidates closed and the IME's own text emptied,
                    // which some IMEs keep past a cancel.
                    // SAFETY: a context of this thread's window; the strings
                    // are a terminator each, of the length given in bytes.
                    unsafe {
                        ImmNotifyIME(context.himc, NI_COMPOSITIONSTR, CPS_CANCEL, 0);
                        ImmNotifyIME(context.himc, NI_CLOSECANDIDATE, 0, 0);
                        ImmSetCompositionStringW(
                            context.himc,
                            SCS_SETSTR,
                            empty.as_ptr().cast(),
                            2,
                            empty.as_ptr().cast(),
                            2,
                        );
                    }
                    state.cancelling.set(false);
                }
            }
            0
        }
        WM_FL_IME_CARET => {
            // SAFETY: on the window's thread.
            unsafe { place(hwnd, shared, state) };
            0
        }
        // A translated `VK_PACKET`, or a key an IME took and gave back: a
        // character, in halves if it has two. With Alt held it comes as
        // `WM_SYSCHAR`, which is not let go on to the system's menu.
        WM_CHAR | WM_SYSCHAR => {
            let unit = wparam as u16;
            // The key just gone down, for this character alone.
            let processed = state.processed.take();
            match (state.high.take(), unit) {
                (_, 0xd800..=0xdbff) => state.high.set(Some(unit)),
                (Some(high), 0xdc00..=0xdfff) => {
                    state.commit(String::from_utf16_lossy(&[high, unit]));
                }
                (_, 0xdc00..=0xdfff) => {}
                // Control characters are keys', not text. One of a key an
                // IME took and gave back (Enter, Backspace, Control and a
                // letter) is that key, whose going down was not told: told
                // now. Its coming up is told as any key's.
                (_, unit) if (unit < 0x20 || unit == 0x7f) && processed.is_some() => {
                    // The key's, as it went down; or as this message has it;
                    // or, with neither, the key the character is.
                    let went_down = processed.filter(|(scan, _)| *scan != 0);
                    let here = scan_of(lparam);
                    let (scan, extended) =
                        went_down
                            .or((here.0 != 0).then_some(here))
                            .unwrap_or(match unit {
                                0x08 => (0x0e, false),
                                0x09 => (0x0f, false),
                                0x0d => (0x1c, false),
                                0x1b => (0x01, false),
                                _ => (0, false),
                            });
                    if let Some(keycode) = crate::keycode(scan, extended) {
                        state.send(shared, events);
                        // One told before, still down as far as is known: let
                        // go now, as there is no telling which of two comes
                        // up with no scan code.
                        if let Some(earlier) = state.told.replace(Some(keycode)) {
                            let _ = events.send(Event::Key {
                                keycode: earlier,
                                pressed: false,
                                modifiers: crate::Modifiers::now(),
                                // SAFETY: on the window's thread.
                                locks: unsafe { crate::window::locks_now() },
                            });
                        }
                        let _ = events.send(Event::Key {
                            keycode,
                            pressed: true,
                            modifiers: crate::Modifiers::now(),
                            // SAFETY: on the window's thread.
                            locks: unsafe { crate::window::locks_now() },
                        });
                    }
                }
                (_, unit) if unit < 0x20 || unit == 0x7f => {}
                (_, unit) => state.commit(String::from_utf16_lossy(&[unit])),
            }
            0
        }
        _ => return None,
    };
    state.send(shared, events);
    Some(answer)
}

/// Puts the IME's windows by the caret the app's field last said, in
/// physical pixels of the client area: composing at its bottom left, the
/// candidates below it, not over it.
///
/// # Safety
///
/// On the window's thread.
unsafe fn place(hwnd: isize, shared: &Shared, state: &State) {
    let ([x, y, width, height], scale) =
        *shared.caret.lock().unwrap_or_else(PoisonError::into_inner);
    let scale = scale.unwrap_or_else(|| f64::from(shared.dpi.load(Ordering::Acquire)) / 96.0);
    // Saturating casts, for a field far off the view.
    let px = |v: f64| (v * scale).round() as i32;
    let (left, top, right, bottom) = (px(x), px(y), px(x + width), px(y + height));
    if state.caret.get() {
        // SAFETY: the caret this thread made.
        unsafe { SetCaretPos(left, bottom) };
    }
    // SAFETY: the caller's.
    let Some(context) = (unsafe { Context::of(hwnd) }) else {
        return;
    };
    let at = Point { x: left, y: bottom };
    let composition = CompositionForm {
        style: CFS_POINT,
        at,
        area: Rect::default(),
    };
    let candidates = CandidateForm {
        index: 0,
        style: CFS_EXCLUDE,
        at,
        area: Rect {
            left,
            top,
            right,
            bottom,
        },
    };
    // SAFETY: a context of this thread's window, and forms of the system's
    // layout.
    unsafe {
        ImmSetCompositionWindow(context.himc, &composition);
        ImmSetCandidateWindow(context.himc, &candidates);
    }
}

/// A window's input context, released when dropped.
struct Context {
    hwnd: isize,
    himc: isize,
}

impl Context {
    /// # Safety
    ///
    /// On the window's thread.
    unsafe fn of(hwnd: isize) -> Option<Context> {
        // SAFETY: the caller's.
        let himc = unsafe { ImmGetContext(hwnd) };
        (himc != 0).then_some(Context { hwnd, himc })
    }

    /// The composing text or the result, by its flag.
    fn string(&self, which: u32) -> String {
        // SAFETY: a live context; a null buffer asks for the length, in
        // bytes.
        let bytes = unsafe { ImmGetCompositionStringW(self.himc, which, std::ptr::null_mut(), 0) };
        let Ok(bytes) = usize::try_from(bytes) else {
            return String::new();
        };
        let mut units = vec![0u16; bytes / 2];
        // SAFETY: a buffer of the length asked, in bytes.
        let got = unsafe {
            ImmGetCompositionStringW(
                self.himc,
                which,
                units.as_mut_ptr().cast(),
                u32::try_from(units.len() * 2).unwrap_or(0),
            )
        };
        let got = usize::try_from(got).map_or(0, |b| b / 2).min(units.len());
        String::from_utf16_lossy(&units[..got])
    }

    /// The caret in the composing text, in UTF-16 code units.
    fn cursor(&self) -> usize {
        // SAFETY: a live context; the caret is the call's answer.
        let at =
            unsafe { ImmGetCompositionStringW(self.himc, GCS_CURSORPOS, std::ptr::null_mut(), 0) };
        usize::try_from(at).unwrap_or(0) & 0xffff
    }
}

impl Drop for Context {
    fn drop(&mut self) {
        // SAFETY: the context had of this window.
        unsafe { ImmReleaseContext(self.hwnd, self.himc) };
    }
}

/// `COMPOSITIONFORM`.
#[repr(C)]
struct CompositionForm {
    style: u32,
    at: Point,
    area: Rect,
}

/// `CANDIDATEFORM`.
#[repr(C)]
struct CandidateForm {
    index: u32,
    style: u32,
    at: Point,
    area: Rect,
}

const WM_KEYDOWN: u32 = 0x0100;
const WM_KEYUP: u32 = 0x0101;
const WM_CHAR: u32 = 0x0102;
const WM_SYSCHAR: u32 = 0x0106;
const WM_SYSKEYDOWN: u32 = 0x0104;
const WM_SYSKEYUP: u32 = 0x0105;
const WM_KILLFOCUS: u32 = 0x0008;
const WM_IME_STARTCOMPOSITION: u32 = 0x010d;
const WM_IME_ENDCOMPOSITION: u32 = 0x010e;
const WM_IME_COMPOSITION: u32 = 0x010f;
const WM_IME_SETCONTEXT: u32 = 0x0281;
/// The window's own: the app's field gave up on what is being composed.
pub(crate) const WM_FL_IME_CANCEL: u32 = 0x8000 + 4;
/// The window's own: the app's field has its caret somewhere new.
pub(crate) const WM_FL_IME_CARET: u32 = 0x8000 + 5;
const VK_PACKET: usize = 0xe7;
const VK_PROCESSKEY: usize = 0xe5;
const VK_BACK: usize = 0x08;
const VK_TAB: usize = 0x09;
const VK_RETURN: usize = 0x0d;
const VK_ESCAPE: usize = 0x1b;
const ISC_SHOWUICOMPOSITIONWINDOW: u32 = 0x8000_0000;
const GCS_COMPSTR: u32 = 0x0008;
const GCS_CURSORPOS: u32 = 0x0080;
const GCS_RESULTSTR: u32 = 0x0800;
const NI_COMPOSITIONSTR: u32 = 0x0015;
const CPS_CANCEL: u32 = 0x0004;
const NI_CLOSECANDIDATE: u32 = 0x0011;
/// `SCS_SETSTR`: the composing text and its reading, set.
const SCS_SETSTR: u32 = 0x0009;
const CFS_POINT: u32 = 0x0002;
const CFS_EXCLUDE: u32 = 0x0080;

#[link(name = "imm32")]
extern "system" {
    fn ImmGetContext(hwnd: isize) -> isize;
    fn ImmReleaseContext(hwnd: isize, himc: isize) -> i32;
    fn ImmGetCompositionStringW(
        himc: isize,
        index: u32,
        buf: *mut std::ffi::c_void,
        len: u32,
    ) -> i32;
    fn ImmSetCompositionWindow(himc: isize, form: *const CompositionForm) -> i32;
    fn ImmSetCandidateWindow(himc: isize, form: *const CandidateForm) -> i32;
    fn ImmNotifyIME(himc: isize, action: u32, index: u32, value: u32) -> i32;
    fn ImmSetCompositionStringW(
        himc: isize,
        index: u32,
        comp: *const std::ffi::c_void,
        comp_len: u32,
        read: *const std::ffi::c_void,
        read_len: u32,
    ) -> i32;
}

#[link(name = "user32")]
extern "system" {
    fn DefWindowProcW(hwnd: isize, msg: u32, wparam: usize, lparam: isize) -> isize;
    fn PostMessageW(hwnd: isize, msg: u32, wparam: usize, lparam: isize) -> i32;
    fn CreateCaret(hwnd: isize, bitmap: isize, width: i32, height: i32) -> i32;
    fn DestroyCaret() -> i32;
    fn SetCaretPos(x: i32, y: i32) -> i32;
}

#[cfg(test)]
mod tests {
    use super::*;

    fn told(state: &State) -> Vec<ImEvent> {
        std::mem::take(&mut *state.made.borrow_mut())
    }

    fn preedit(text: &str, cursor: usize) -> ImEvent {
        ImEvent::PreeditChanged {
            text: text.into(),
            cursor,
        }
    }

    #[test]
    fn the_forms_are_the_systems() {
        assert_eq!(std::mem::size_of::<CompositionForm>(), 28);
        assert_eq!(std::mem::size_of::<CandidateForm>(), 32);
    }

    #[test]
    fn a_composition_committed_is_told_so() {
        let state = State::default();
        state.start();
        state.preedit("に".into(), 1);
        state.preedit("日本".into(), 2);
        state.commit("日本".into());
        state.end();
        assert_eq!(
            told(&state),
            [
                ImEvent::PreeditStart,
                preedit("に", 1),
                preedit("日本", 2),
                ImEvent::Commit("日本".into()),
                ImEvent::PreeditEnd,
            ]
        );
    }

    #[test]
    fn a_composition_given_up_is_taken_back() {
        let state = State::default();
        state.start();
        state.preedit("に".into(), 1);
        state.end();
        assert_eq!(
            told(&state),
            [
                ImEvent::PreeditStart,
                preedit("に", 1),
                preedit("", 0),
                ImEvent::PreeditEnd,
            ]
        );
        // An end already told is not told again.
        state.end();
        assert_eq!(told(&state), []);
    }

    #[test]
    fn a_syllable_committed_and_the_next_begun_are_both_told() {
        let state = State::default();
        state.start();
        state.preedit("한".into(), 1);
        state.commit("한".into());
        state.preedit("ㄱ".into(), 1);
        assert_eq!(
            told(&state),
            [
                ImEvent::PreeditStart,
                preedit("한", 1),
                ImEvent::Commit("한".into()),
                preedit("ㄱ", 1),
            ]
        );
    }

    #[test]
    fn composing_told_without_a_start_starts_it() {
        let state = State::default();
        state.preedit("a".into(), 1);
        assert_eq!(told(&state), [ImEvent::PreeditStart, preedit("a", 1)]);
        // Empty text with none shown is nothing.
        let state = State::default();
        state.preedit(String::new(), 0);
        assert_eq!(told(&state), []);
    }

    /// Key and character messages through [`message`], as the window's
    /// thread has them, and the events it sent.
    fn through(messages: &[(u32, usize, isize)]) -> Vec<Event> {
        let (state, shared) = (State::default(), Shared::for_tests());
        let (tx, rx) = std::sync::mpsc::channel();
        for &(msg, wparam, lparam) in messages {
            // SAFETY: key and character messages, which no window is asked
            // anything for.
            unsafe { message(&state, &shared, &tx, 0, msg, wparam, lparam) };
        }
        drop(tx);
        rx.into_iter().collect()
    }

    /// A key message's `lparam` with a scan code.
    fn scan(code: isize) -> isize {
        1 | code << 16
    }

    fn key(events: &[Event]) -> Vec<(u16, bool)> {
        events
            .iter()
            .filter_map(|e| match e {
                Event::Key {
                    keycode, pressed, ..
                } => Some((*keycode, *pressed)),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn a_key_an_ime_gives_back_is_that_key() {
        let enter = crate::keycode(0x1c, false).unwrap();
        // By the scan code it went down with; its release is the window's
        // own key handling's.
        let events = through(&[
            (WM_KEYDOWN, VK_PROCESSKEY, scan(0x1c)),
            (WM_CHAR, 0x0d, scan(0x1c)),
            (WM_KEYUP, VK_PROCESSKEY, scan(0x1c) | 3 << 30),
        ]);
        assert_eq!(key(&events), [(enter, true)]);
        // With no scan code anywhere: by the character, and its release is
        // told here.
        let events = through(&[
            (WM_KEYDOWN, VK_PROCESSKEY, 1),
            (WM_CHAR, 0x0d, 1),
            (WM_KEYUP, VK_PROCESSKEY, 1 | 3 << 30),
        ]);
        assert_eq!(key(&events), [(enter, true), (enter, false)]);
    }

    #[test]
    fn a_key_given_back_is_let_go_after_another_key() {
        let enter = crate::keycode(0x1c, false).unwrap();
        let events = through(&[
            (WM_KEYDOWN, VK_PROCESSKEY, 1),
            (WM_CHAR, 0x0d, 1),
            // Shift's release first.
            (WM_KEYUP, 0x10, scan(0x2a) | 3 << 30),
            (WM_KEYUP, VK_PROCESSKEY, 1 | 3 << 30),
        ]);
        assert_eq!(key(&events), [(enter, true), (enter, false)]);
        // Coming up as itself, it is the window's to tell; a later key the
        // IME took, with no scan code, is not it.
        let events = through(&[
            (WM_KEYDOWN, VK_PROCESSKEY, 1),
            (WM_CHAR, 0x0d, 1),
            (WM_KEYUP, VK_RETURN, 1 | 3 << 30),
            (WM_KEYDOWN, VK_PROCESSKEY, 1),
            (WM_KEYUP, VK_PROCESSKEY, 1 | 3 << 30),
        ]);
        assert_eq!(key(&events), [(enter, true)]);
        // Two given back at once: the first let go as the second goes down,
        // and the second as a key comes up with no scan code.
        let backspace = crate::keycode(0x0e, false).unwrap();
        let events = through(&[
            (WM_KEYDOWN, VK_PROCESSKEY, 1),
            (WM_CHAR, 0x0d, 1),
            (WM_KEYDOWN, VK_PROCESSKEY, 1),
            (WM_CHAR, 0x08, 1),
            (WM_KEYUP, VK_PROCESSKEY, 1 | 3 << 30),
            (WM_KEYUP, VK_PROCESSKEY, 1 | 3 << 30),
        ]);
        assert_eq!(
            key(&events),
            [
                (enter, true),
                (enter, false),
                (backspace, true),
                (backspace, false)
            ]
        );
        // With the keyboard gone between, the window lets it go.
        let events = through(&[
            (WM_KEYDOWN, VK_PROCESSKEY, 1),
            (WM_CHAR, 0x0d, 1),
            (WM_KILLFOCUS, 0, 0),
            (WM_KEYUP, VK_PROCESSKEY, 1 | 3 << 30),
        ]);
        assert_eq!(key(&events), [(enter, true)]);
    }

    #[test]
    fn a_cancel_meant_for_an_earlier_composition_is_not_taken() {
        let events = through(&[
            (WM_IME_STARTCOMPOSITION, 0, 0),
            // Meant for before the first: not taken.
            (WM_FL_IME_CANCEL, cancel_for(0), 0),
            // Meant for this one: taken back from the field.
            (WM_FL_IME_CANCEL, cancel_for(1), 0),
        ]);
        assert_eq!(
            events,
            [
                Event::Text(vec![ImEvent::PreeditStart]),
                Event::Text(vec![ImEvent::PreeditEnd]),
            ]
        );
        assert_ne!(cancel_for(u32::MAX), 0);
    }

    #[test]
    fn what_an_ime_lets_go_of_once_given_up_is_not_told() {
        let events = through(&[
            (WM_IME_STARTCOMPOSITION, 0, 0),
            (WM_FL_IME_CANCEL, 0, 0),
            // The IME's commit or end as it lets go.
            (WM_IME_COMPOSITION, 0, GCS_RESULTSTR as isize),
            (WM_IME_ENDCOMPOSITION, 0, 0),
            // Composing anew is told.
            (WM_IME_STARTCOMPOSITION, 0, 0),
        ]);
        assert_eq!(
            events,
            [
                Event::Text(vec![ImEvent::PreeditStart]),
                Event::Text(vec![ImEvent::PreeditEnd]),
                Event::Text(vec![ImEvent::PreeditStart]),
            ]
        );
    }

    #[test]
    fn only_the_key_just_down_is_given_back() {
        // A key composed and released, then a control character from
        // nowhere: no key.
        let events = through(&[
            (WM_KEYDOWN, VK_PROCESSKEY, scan(0x25)),
            (WM_KEYUP, VK_PROCESSKEY, scan(0x25) | 3 << 30),
            (WM_CHAR, 0x0d, 1),
        ]);
        assert_eq!(key(&events), []);
        // The key's character came, then another: the second is not it.
        let events = through(&[
            (WM_KEYDOWN, VK_PROCESSKEY, scan(0x1e)),
            (WM_CHAR, 0x61, scan(0x1e)),
            (WM_CHAR, 0x0d, 1),
        ]);
        assert_eq!(key(&events), []);
        assert_eq!(events, [Event::Text(vec![ImEvent::Commit("a".into())])]);
    }

    #[test]
    fn characters_are_text_whole() {
        let events = through(&[
            (WM_CHAR, 0xd83d, 1),
            (WM_CHAR, 0xde00, 1),
            (WM_SYSCHAR, 0xe9, 1),
            // A control character of no IME's key is nothing.
            (WM_CHAR, 0x0d, 1),
        ]);
        assert_eq!(
            events,
            [
                Event::Text(vec![ImEvent::Commit("😀".into())]),
                Event::Text(vec![ImEvent::Commit("é".into())]),
            ]
        );
    }

    #[test]
    fn only_an_imes_keys_and_packets_are_translated() {
        assert!(translated(WM_KEYDOWN, VK_PROCESSKEY));
        assert!(translated(WM_KEYDOWN, VK_PACKET));
        assert!(translated(WM_SYSKEYDOWN, VK_PACKET));
        assert!(translated(WM_KEYUP, VK_PROCESSKEY));
        assert!(translated(WM_SYSKEYUP, VK_PROCESSKEY));
        assert!(!translated(WM_KEYUP, VK_PACKET));
        assert!(!translated(WM_KEYDOWN, 0x41));
        assert!(!translated(WM_KEYUP, 0x41));
    }
}
