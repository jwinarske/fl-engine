// The text client is derived in part from Flutter's
// shell/platform/darwin/macos/framework/Source/FlutterTextInputPlugin.mm, and
// the trackpad's phases from its FlutterViewController.mm, Copyright 2013 The
// Flutter Authors. Used under the BSD-3-Clause license in
// LICENSES/LICENSE-flutter.

//! The window's content view: what the user does with the mouse, the
//! trackpad and the keyboard there, told as [`Event`]s, and the text client
//! macOS's input methods type into.
//!
//! A key goes to the framework first. One it does not handle comes back
//! ([`Typing`], the engine's input method), and is given to the system's
//! text input with the event AppKit brought it in: an input method, a dead
//! key or a key binding makes text or an editing command of it, which is
//! the key's answer. What comes with no key, an accent or an emoji picked
//! with the mouse, is an [`Event::Text`].

use std::cell::{Cell, RefCell};
use std::collections::VecDeque;
use std::ffi::{c_void, CStr};
use std::sync::atomic::{AtomicPtr, Ordering};
use std::sync::mpsc::{self, Sender};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, PoisonError};
use std::time::Duration;

use fl_input::pointer::{Gesture, Step};
use fl_input::text::{ImEvent, InputMethod, Surrounding};
use fl_input::xkb::XkbKey;

use crate::keymap::{flags, gdk_state, modifier_down, Layout, CAPS_LOCK_KEY};
use crate::objc::{
    class, conform, ivar_offset, make_class, msg, objc_release, objc_retain, string_from,
    string_of, CGPoint, CGRect, CGSize, Id, NSRange, Sel,
};
use crate::window::{Button, Event, Shared};

/// `NSNotFound`, as a range's location.
const NOT_FOUND: usize = isize::MAX as usize;
const NO_RANGE: NSRange = NSRange {
    location: NOT_FOUND,
    length: 0,
};

const IVAR: &CStr = c"fl_view";

/// Keys waiting for the framework's answer; one past this is let go, and
/// types nothing. The framework answers each within a frame or so.
const MOST_PENDING: usize = 64;

/// How long the engine waits for the main thread to make text of a key: it
/// answers at once unless something holds it.
const ANSWER_WITHIN: Duration = Duration::from_secs(1);

/// The text field that has the keyboard, as the engine last said and as the
/// text client has changed it since, in UTF-16 code units.
#[derive(Clone, Debug, Default)]
struct Field {
    text: Vec<u16>,
    selection: (usize, usize),
    marked: Option<(usize, usize)>,
}

impl Field {
    fn new(of: Surrounding) -> Field {
        Field {
            text: of.text.encode_utf16().collect(),
            selection: of.selection,
            marked: of.composing,
        }
    }

    /// `range` held inside the text, its start no later than its end.
    fn held(&self, (start, end): (usize, usize)) -> (usize, usize) {
        let end = end.min(self.text.len());
        (start.min(end), end)
    }

    /// Puts `text` in place of what is marked, or of the selection; where
    /// it now is.
    fn put(&mut self, text: &str) -> (usize, usize) {
        let (start, end) = self.held(self.marked.unwrap_or(self.selection));
        let units: Vec<u16> = text.encode_utf16().collect();
        let put = (start, start + units.len());
        self.text.splice(start..end, units);
        put
    }
}

/// What the engine's thread and the main thread both have.
#[derive(Default)]
struct Typed {
    field: Mutex<Option<Field>>,
    /// Where the caret is, in points from the view's top left.
    caret: Mutex<[f64; 4]>,
    /// The view, or null once it is gone: read on the main thread alone,
    /// where it is also cleared.
    view: AtomicPtr<c_void>,
}

impl Typed {
    fn field(&self) -> MutexGuard<'_, Option<Field>> {
        self.field.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// What the view reaches through its one instance variable.
pub(crate) struct View {
    window: Id,
    view: Id,
    shared: Arc<Shared>,
    tx: Sender<Event>,
    typed: Arc<Typed>,
    layout: RefCell<Layout>,
    /// The flags as of the last key event: what is in effect as one moves.
    flags: Cell<u64>,
    /// Keys down, by a Mac's codes, as told.
    held: RefCell<Vec<u16>>,
    /// Keys told and not yet answered, with their events, retained.
    pending: RefCell<VecDeque<(XkbKey, Id)>>,
    /// What the key being answered makes; `None` between keys.
    making: RefCell<Option<Made>>,
    /// The mouse's buttons down, and whether it left meanwhile.
    buttons: Cell<u32>,
    left: Cell<bool>,
    /// The mouse is over the content, and the cursor the app's.
    over: Cell<bool>,
    /// What the app last asked to be shown, a cursor theme's name.
    cursor: RefCell<String>,
    /// The cursor is hidden, which is the system's and is undone once.
    hidden: Cell<bool>,
}

#[derive(Default)]
struct Made {
    events: Vec<ImEvent>,
    /// Anything came of it: text or a command.
    output: bool,
    /// It is Return, which is the engine's to act on.
    newline: bool,
}

/// The macOS text input, as the engine's input method: give it to the
/// engine of the app the window shows ([`crate::Window::typing`]).
pub struct Typing {
    typed: Arc<Typed>,
    /// A text field wants input.
    focused: bool,
}

/// The mouse's cursor over a window's content, for the engine of the app it
/// shows ([`crate::Window::cursor`]).
#[derive(Clone)]
pub struct Cursor {
    typed: Arc<Typed>,
}

impl fl_input::MouseCursor for Cursor {
    fn activate(&mut self, name: &str) {
        on_main(
            |(typed, name): (Arc<Typed>, String)| {
                if let Some(view) = view_of(&typed) {
                    *view.cursor.borrow_mut() = name;
                    if view.over.get() {
                        crate::objc::autoreleased(|| view.show_cursor());
                    }
                }
            },
            (Arc::clone(&self.typed), name.to_owned()),
        );
    }
}

/// The `NSCursor` for a cursor theme's name: the stock macOS embedder's
/// table (`FlutterMouseCursorPlugin.mm`), by fl-input's names for the
/// framework's kinds. The arrow for one macOS has no cursor for.
fn cursor_for(name: &str) -> &'static CStr {
    match name {
        "alias" => c"dragLinkCursor",
        "pointer" => c"pointingHandCursor",
        "context-menu" => c"contextualMenuCursor",
        "copy" => c"dragCopyCursor",
        "not-allowed" | "no-drop" => c"operationNotAllowedCursor",
        "grab" => c"openHandCursor",
        "grabbing" => c"closedHandCursor",
        "crosshair" => c"crosshairCursor",
        "text" => c"IBeamCursor",
        "vertical-text" => c"IBeamCursorForVerticalLayout",
        "col-resize" | "ew-resize" => c"resizeLeftRightCursor",
        "row-resize" | "ns-resize" => c"resizeUpDownCursor",
        "s-resize" => c"resizeDownCursor",
        "n-resize" => c"resizeUpCursor",
        "w-resize" => c"resizeLeftCursor",
        "e-resize" => c"resizeRightCursor",
        _ => c"arrowCursor",
    }
}

/// A key the framework did not handle, on its way to the main thread.
struct Offer {
    typed: Arc<Typed>,
    key: XkbKey,
    answer: Sender<(bool, Vec<ImEvent>)>,
}

impl InputMethod for Typing {
    fn filter_key(&mut self, key: &XkbKey, events: &mut Vec<ImEvent>) -> bool {
        // A release makes no text.
        if !key.pressed || !self.focused {
            return false;
        }
        let (answer, answered) = mpsc::channel();
        on_main(
            offer,
            Offer {
                typed: Arc::clone(&self.typed),
                key: *key,
                answer,
            },
        );
        match answered.recv_timeout(ANSWER_WITHIN) {
            Ok((taken, made)) => {
                events.extend(made);
                taken
            }
            Err(_) => false,
        }
    }

    fn focus_in(&mut self) {
        self.focused = true;
    }

    fn focus_out(&mut self) {
        self.focused = false;
    }

    fn reset(&mut self) {
        on_main(abandon, Arc::clone(&self.typed));
    }

    fn set_caret_rect(&mut self, rect: [f64; 4]) {
        *self
            .typed
            .caret
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = rect;
    }

    fn reads_surrounding(&self) -> bool {
        true
    }

    fn set_surrounding(&mut self, field: Option<Surrounding>, framework: bool) {
        let field = field.map(Field::new);
        let composing = field.as_ref().is_some_and(|f| f.marked.is_some());
        let was = std::mem::replace(&mut *self.typed.field(), field);
        // The framework ended what an input method is in the middle of.
        if framework && !composing && was.is_some_and(|f| f.marked.is_some()) {
            on_main(abandon, Arc::clone(&self.typed));
        }
    }
}

/// Runs `f` with `with` on the main thread, when its run loop next turns.
pub(crate) fn on_main<T: Send + 'static>(f: fn(T), with: T) {
    struct Call<T>(fn(T), T);
    extern "C" fn run<T>(call: *mut c_void) {
        // SAFETY: the box made below, run once.
        let Call(f, with) = *unsafe { Box::from_raw(call.cast::<Call<T>>()) };
        f(with);
    }
    #[repr(C)]
    struct Queue([u8; 0]);
    extern "C" {
        static _dispatch_main_q: Queue;
        fn dispatch_async_f(queue: *const Queue, with: *mut c_void, f: extern "C" fn(*mut c_void));
    }
    let call = Box::into_raw(Box::new(Call(f, with)));
    // SAFETY: the main queue is the system's, and takes the call with what
    // it is to be given, which may cross threads.
    unsafe { dispatch_async_f(&raw const _dispatch_main_q, call.cast(), run::<T>) };
}

/// The view `typed` is of, if it is still there. On the main thread.
fn view_of<'a>(typed: &Typed) -> Option<&'a View> {
    let view = typed.view.load(Ordering::Acquire);
    (!view.is_null()).then(|| state(view)).flatten()
}

fn offer(offer: Offer) {
    let made = view_of(&offer.typed).map_or((false, Vec::new()), |view| {
        crate::objc::autoreleased(|| view.make_text(&offer.key))
    });
    // None, if it waited no longer.
    let _ = offer.answer.send(made);
}

fn abandon(typed: Arc<Typed>) {
    if let Some(view) = view_of(&typed) {
        crate::objc::autoreleased(|| {
            // SAFETY: the view is live, on the main thread; a message to no
            // context does nothing.
            unsafe {
                let context: Id = msg!(view.view, c"inputContext" => Id);
                msg!(context, c"discardMarkedText" => ());
            }
        });
    }
}

impl View {
    /// The content view of `window`, of `frame`'s size; null if it could not
    /// be made. Retained for the caller, who ends it with [`View::end`].
    ///
    /// # Safety
    ///
    /// On the main thread, with `window` live until the view is ended.
    pub(crate) unsafe fn make(
        window: Id,
        frame: CGRect,
        shared: Arc<Shared>,
        tx: Sender<Event>,
    ) -> Id {
        let Some((ours, offset)) =
            view_class().and_then(|class| Some((class, ivar_offset(class, IVAR)?)))
        else {
            return std::ptr::null_mut();
        };
        // SAFETY: AppKit's messages, on the main thread as the caller says,
        // and the instance variable the class was made with.
        unsafe {
            let view: Id = msg!(ours, c"alloc" => Id);
            let view: Id = msg!(view, c"initWithFrame:", frame; CGRect => Id);
            if view.is_null() {
                return view;
            }
            let typed = Arc::new(Typed::default());
            typed.view.store(view, Ordering::Release);
            let state = Box::into_raw(Box::new(View {
                window,
                view,
                shared,
                tx,
                typed,
                layout: RefCell::new(Layout::current()),
                flags: Cell::new(0),
                held: RefCell::default(),
                pending: RefCell::default(),
                making: RefCell::default(),
                buttons: Cell::new(0),
                left: Cell::new(false),
                over: Cell::new(false),
                cursor: RefCell::new(fl_input::FALLBACK_CURSOR.to_owned()),
                hidden: Cell::new(false),
            }));
            *view.cast::<u8>().offset(offset).cast::<*mut View>() = state;
            // Follows the view's size by itself.
            let area: Id = msg!(class(c"NSTrackingArea"), c"alloc" => Id);
            let area: Id = msg!(
                area,
                c"initWithRect:options:owner:userInfo:",
                CGRect::default(); CGRect,
                TRACKING; u64,
                view; Id,
                std::ptr::null_mut(); Id
                => Id
            );
            if !area.is_null() {
                msg!(view, c"addTrackingArea:", area; Id => ());
                objc_release(area);
            }
            view
        }
    }

    /// Lets go of what `view` has: it is told of nothing from now on.
    ///
    /// # Safety
    ///
    /// On the main thread, once, with `view` from [`View::make`].
    pub(crate) unsafe fn end(view: Id) {
        let Some(offset) = view_class().and_then(|class| ivar_offset(class, IVAR)) else {
            return;
        };
        // SAFETY: the variable is the box made above, or null if it was
        // taken already.
        let state = unsafe {
            std::ptr::replace(
                view.cast::<u8>().offset(offset).cast::<*mut View>(),
                std::ptr::null_mut(),
            )
        };
        if state.is_null() {
            return;
        }
        // SAFETY: as above; nothing else reaches it, its variable cleared.
        let state = unsafe { Box::from_raw(state) };
        state.cursor_elsewhere();
        state
            .typed
            .view
            .store(std::ptr::null_mut(), Ordering::Release);
        for (_, event) in state.pending.borrow_mut().drain(..) {
            // SAFETY: retained as it was put there.
            unsafe { objc_release(event) };
        }
    }

    /// The engine's input method for what `view` shows.
    pub(crate) fn typing(view: Id) -> Option<Typing> {
        state(view).map(|state| Typing {
            typed: Arc::clone(&state.typed),
            focused: false,
        })
    }

    /// The mouse's cursor over what `view` shows.
    pub(crate) fn cursor(view: Id) -> Option<Cursor> {
        state(view).map(|state| Cursor {
            typed: Arc::clone(&state.typed),
        })
    }

    /// Shows the cursor the app asked for, the mouse being over it.
    fn show_cursor(&self) {
        let name = self.cursor.borrow();
        let hide = *name == "none";
        // SAFETY: NSCursor's own messages, on the main thread; hiding and
        // showing are told in pairs, as the system counts them.
        unsafe {
            let cursors = class(c"NSCursor");
            if hide != self.hidden.replace(hide) {
                if hide {
                    msg!(cursors, c"hide" => ());
                } else {
                    msg!(cursors, c"unhide" => ());
                }
            }
            if !hide {
                let cursor: Id = msg!(cursors, cursor_for(&name) => Id);
                msg!(cursor, c"set" => ());
            }
        }
    }

    /// The mouse is over the content.
    fn cursor_here(&self) {
        if !self.over.replace(true) {
            self.show_cursor();
        }
    }

    /// It is not, or the window is another's to be behind: the cursor is the
    /// system's again.
    fn cursor_elsewhere(&self) {
        if !self.over.replace(false) {
            return;
        }
        // SAFETY: as in `show_cursor`.
        unsafe {
            let cursors = class(c"NSCursor");
            if self.hidden.replace(false) {
                msg!(cursors, c"unhide" => ());
            }
            let arrow: Id = msg!(cursors, c"arrowCursor" => Id);
            msg!(arrow, c"set" => ());
        }
    }

    fn tell(&self, event: Event) {
        // None to hear it: the holder let its receiver go.
        let _ = self.tx.send(event);
    }

    /// Where `event` is in the content, in physical pixels from its top left.
    fn at(&self, event: Id) -> (f64, f64) {
        // SAFETY: an event AppKit handed the view, on the main thread; a
        // point and a rectangle come back in registers.
        let (point, bounds) = unsafe {
            let point: CGPoint = msg!(event, c"locationInWindow" => CGPoint);
            (
                msg!(
                    self.view,
                    c"convertPoint:fromView:",
                    point; CGPoint,
                    std::ptr::null_mut(); Id
                    => CGPoint
                ),
                msg!(self.view, c"bounds" => CGRect),
            )
        };
        let scale = self.shared.scale();
        (point.x * scale, (bounds.size.height - point.y) * scale)
    }

    fn button(&self, event: Id, pressed: bool) {
        // SAFETY: a mouse event AppKit handed the view.
        let number = unsafe { msg!(event, c"buttonNumber" => isize) };
        let button = match number {
            0 => Button::Left,
            1 => Button::Right,
            2 => Button::Middle,
            3 => Button::Back,
            4 => Button::Forward,
            _ => return,
        };
        let bit = 1 << number;
        let was = self.buttons.get();
        self.buttons
            .set(if pressed { was | bit } else { was & !bit });
        let (x, y) = self.at(event);
        self.tell(Event::MouseButton {
            button,
            pressed,
            x,
            y,
        });
        // It left during the drag that this ends.
        if self.buttons.get() == 0 && self.left.take() {
            self.cursor_elsewhere();
            self.tell(Event::MouseLeft);
        }
    }

    /// A wheel's turn, or two fingers on a trackpad.
    fn scroll(&self, event: Id) {
        // SAFETY: a scroll event AppKit handed the view; its methods return
        // doubles, flags and a truth value.
        let (phase, momentum, precise, dx, dy, modifiers) = unsafe {
            (
                msg!(event, c"phase" => u64),
                msg!(event, c"momentumPhase" => u64),
                msg!(event, c"hasPreciseScrollingDeltas" => bool),
                msg!(event, c"scrollingDeltaX" => f64),
                msg!(event, c"scrollingDeltaY" => f64),
                msg!(event, c"modifierFlags" => u64),
            )
        };
        let (x, y) = self.at(event);
        if phase != 0 {
            let scale = self.shared.scale();
            return self.gesture(Gesture::Pan, phase, (x, y), (dx * scale, dy * scale));
        }
        // The framework makes a fling's momentum of its own.
        if momentum != 0 {
            return;
        }
        // Chromium's and Flutter's line, in points.
        let line = if precise { 1.0 } else { 40.0 };
        let (mut dx, mut dy) = (-dx * line, -dy * line);
        // With Shift macOS turns a wheel sideways, and no other system does:
        // the framework is told it as they tell it, and turns it itself.
        if modifiers & flags::SHIFT != 0 {
            std::mem::swap(&mut dx, &mut dy);
        }
        self.tell(Event::Scroll { x, y, dx, dy });
    }

    fn gesture(&self, gesture: Gesture, phase: u64, (x, y): (f64, f64), by: (f64, f64)) {
        /// `NSEventPhase`.
        mod phases {
            pub const BEGAN: u64 = 1;
            pub const CHANGED: u64 = 4;
            pub const ENDED: u64 = 8;
            pub const CANCELLED: u64 = 16;
            pub const MAY_BEGIN: u64 = 32;
        }
        let step = match phase {
            phases::BEGAN | phases::MAY_BEGIN => Step::Began,
            phases::CHANGED => Step::Changed(by.0, by.1),
            phases::ENDED | phases::CANCELLED => Step::Ended,
            _ => return,
        };
        self.tell(Event::Gesture {
            gesture,
            step,
            x,
            y,
        });
    }

    /// A key that types or acts, down or up.
    fn key(&self, event: Id, pressed: bool) {
        // SAFETY: a key event AppKit handed the view.
        let (code, now) = unsafe {
            (
                msg!(event, c"keyCode" => u16),
                msg!(event, c"modifierFlags" => u64),
            )
        };
        self.flags.set(now);
        // A release of what was not told down: a key held as the window got
        // the keyboard.
        if !pressed && !self.held.borrow().contains(&code) {
            return;
        }
        let typed = pressed.then(|| typed_by(event)).flatten();
        let Some(key) = self.layout.borrow().key(code, pressed, now, typed) else {
            return;
        };
        let mut held = self.held.borrow_mut();
        held.retain(|k| *k != code);
        if pressed {
            held.push(code);
            let mut pending = self.pending.borrow_mut();
            if pending.len() == MOST_PENDING {
                if let Some((_, old)) = pending.pop_front() {
                    // SAFETY: retained as it was put there.
                    unsafe { objc_release(old) };
                }
            }
            // SAFETY: the event outlives its handling so, to be given to the
            // text input once the framework has answered.
            pending.push_back((key, unsafe { objc_retain(event) }));
        }
        drop(held);
        self.tell(Event::Key(key));
    }

    /// A modifier key, or Caps Lock, which is told as it is turned on or off
    /// and not as it is let go.
    fn flags_changed(&self, code: u16, now: u64) {
        let before = self.flags.replace(now);
        let tell = |pressed, state| {
            if let Some(key) = self.layout.borrow().key(code, pressed, state, None) {
                self.tell(Event::Key(key));
            }
        };
        if code == CAPS_LOCK_KEY {
            // As XKB has it: on from its press, and off from its release.
            if (before ^ now) & flags::CAPS_LOCK != 0 {
                tell(true, before);
                tell(false, before | flags::CAPS_LOCK);
            }
            return;
        }
        let Some(pressed) = modifier_down(code, now) else {
            return;
        };
        let mut held = self.held.borrow_mut();
        if held.contains(&code) == pressed {
            return;
        }
        held.retain(|k| *k != code);
        if pressed {
            held.push(code);
        }
        drop(held);
        tell(pressed, before);
    }

    /// The window has the keyboard, with `now` the modifiers in effect.
    pub(crate) fn focused(view: Id, now: u64) {
        if let Some(state) = state(view) {
            state.flags.set(now);
            state.layout_changed();
            state.tell(Event::Focused {
                state: gdk_state(now),
            });
        }
    }

    /// The window has lost the keyboard: what is down is told up, as its
    /// release will go to another.
    pub(crate) fn unfocused(view: Id) {
        let Some(state) = state(view) else { return };
        state.cursor_elsewhere();
        for code in state.held.take().into_iter().rev() {
            let key = state
                .layout
                .borrow()
                .key(code, false, state.flags.get(), None);
            if let Some(key) = key {
                state.tell(Event::Key(key));
            }
        }
        state.flags.set(state.flags.get() & flags::CAPS_LOCK);
        state.tell(Event::FocusLost);
    }

    /// The keyboard's layout may be another: told if it is.
    fn layout_changed(&self) {
        let now = Layout::current();
        if *self.layout.borrow() != now {
            *self.layout.borrow_mut() = now.clone();
            self.tell(Event::LayoutChanged(now));
        }
    }

    /// The layout as the view last saw it.
    pub(crate) fn layout(view: Id) -> Option<Layout> {
        state(view).map(|state| state.layout.borrow().clone())
    }

    /// Has the system's text input make what it does of `key`, which the
    /// framework did not handle: whether that took it, and what it made.
    fn make_text(&self, key: &XkbKey) -> (bool, Vec<ImEvent>) {
        // Those before it the framework handled, and said nothing of.
        let event = loop {
            let Some((of, event)) = self.pending.borrow_mut().pop_front() else {
                return (false, Vec::new());
            };
            let told = XkbKey {
                time: of.time,
                ..*key
            };
            if of == told {
                break event;
            }
            // SAFETY: retained as it was put there.
            unsafe { objc_release(event) };
        };
        *self.making.borrow_mut() = Some(Made::default());
        // SAFETY: the event is retained until it is released here, and the
        // context the view's own, on the main thread.
        let (handled, modifiers) = unsafe {
            let context: Id = msg!(self.view, c"inputContext" => Id);
            let handled = msg!(context, c"handleEvent:", event; Id => bool);
            let modifiers = msg!(event, c"modifierFlags" => u64);
            objc_release(event);
            (handled, modifiers)
        };
        let made = self.making.take().unwrap_or_default();
        // A shortcut nothing came of is not taken, though the system says it
        // was; an arrow an input method moves among its choices with is.
        let arrow = modifiers & flags::FUNCTION != 0 && modifiers & flags::NUMERIC_PAD != 0;
        let choosing = arrow && self.marked().is_some();
        let shortcut = modifiers & flags::COMMAND != 0;
        let taken = if made.newline || (shortcut && !choosing && !made.output) {
            false
        } else {
            handled
        };
        (taken, made.events)
    }

    /// What the text input did: part of the key being answered, or told.
    fn made(&self, events: Vec<ImEvent>) {
        let mut making = self.making.borrow_mut();
        if let Some(made) = making.as_mut() {
            made.output = true;
            made.events.extend(events);
        } else {
            drop(making);
            self.tell(Event::Text(events));
        }
    }

    fn marked(&self) -> Option<(usize, usize)> {
        self.typed.field().as_ref().and_then(|f| f.marked)
    }

    /// `insertText:replacementRange:`.
    fn insert(&self, text: String, replace: NSRange) {
        let mut events = Vec::new();
        {
            let mut field = self.typed.field();
            let Some(field) = field.as_mut() else { return };
            let composing = field.marked.is_some();
            if !composing && replace.location != NOT_FOUND {
                let range = field.held((
                    replace.location,
                    replace.location.saturating_add(replace.length),
                ));
                field.selection = range;
                events.push(ImEvent::Select {
                    start: range.0,
                    end: range.1,
                });
            }
            let (_, end) = field.put(&text);
            field.marked = None;
            field.selection = (end, end);
            events.push(ImEvent::Commit(text));
            if composing {
                events.push(ImEvent::PreeditEnd);
            }
        }
        self.made(events);
    }

    /// `setMarkedText:selectedRange:replacementRange:`.
    fn mark(&self, text: String, selected: NSRange, replace: NSRange) {
        let mut events = Vec::new();
        {
            let mut field = self.typed.field();
            let Some(field) = field.as_mut() else { return };
            if field.marked.is_none() {
                if text.is_empty() {
                    return;
                }
                if replace.location != NOT_FOUND {
                    let range = field.held((
                        replace.location,
                        replace.location.saturating_add(replace.length),
                    ));
                    field.selection = range;
                    events.push(ImEvent::Select {
                        start: range.0,
                        end: range.1,
                    });
                }
                events.push(ImEvent::PreeditStart);
            }
            let (start, end) = field.put(&text);
            let cursor = if selected.location == NOT_FOUND {
                end - start
            } else {
                selected
                    .location
                    .saturating_add(selected.length)
                    .min(end - start)
            };
            field.selection = (start + cursor, start + cursor);
            field.marked = (end > start).then_some((start, end));
            let ended = field.marked.is_none();
            events.push(ImEvent::PreeditChanged { text, cursor });
            if ended {
                events.push(ImEvent::PreeditEnd);
            }
        }
        self.made(events);
    }

    /// `unmarkText`: what was being composed is the text's own.
    fn unmark(&self) {
        let was = self.typed.field().as_mut().and_then(|f| f.marked.take());
        if was.is_some() {
            self.made(vec![ImEvent::PreeditEnd]);
        }
    }

    /// `doCommandBySelector:`.
    fn command(&self, name: &CStr) {
        if self.typed.field().is_none() || name == c"noop:" {
            return;
        }
        if name == c"insertNewline:" {
            if let Some(made) = self.making.borrow_mut().as_mut() {
                (made.output, made.newline) = (true, true);
            }
            return;
        }
        self.made(vec![ImEvent::Perform(name.to_string_lossy().into_owned())]);
    }

    /// Where the caret is on the screen, for a window put beside it.
    fn caret(&self) -> CGRect {
        let [x, y, width, height] = *self
            .typed
            .caret
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        // SAFETY: the view and its window are live, on the main thread.
        unsafe {
            let bounds: CGRect = msg!(self.view, c"bounds" => CGRect);
            let rect = CGRect {
                origin: CGPoint {
                    x,
                    y: bounds.size.height - y - height,
                },
                size: CGSize { width, height },
            };
            let rect: CGRect = msg!(
                self.view,
                c"convertRect:toView:",
                rect; CGRect,
                std::ptr::null_mut(); Id
                => CGRect
            );
            msg!(self.window, c"convertRectToScreen:", rect; CGRect => CGRect)
        }
    }
}

/// The first character `event` types, if it types one: not a control
/// character, nor one of those AppKit has for its function keys.
fn typed_by(event: Id) -> Option<char> {
    // SAFETY: a key event AppKit handed the view.
    let text = string_of(unsafe { msg!(event, c"characters" => Id) });
    text.chars()
        .next()
        .filter(|c| !c.is_control() && !('\u{F700}'..='\u{F8FF}').contains(c))
}

/// `NSTrackingMouseEnteredAndExited | MouseMoved | CursorUpdate |
/// ActiveInKeyWindow | InVisibleRect`.
const TRACKING: u64 = 0x01 | 0x02 | 0x04 | 0x20 | 0x200;

/// The view's class, made the first time it is asked for.
fn view_class() -> Option<Id> {
    static CLASS: OnceLock<usize> = OnceLock::new();
    let class = *CLASS.get_or_init(|| {
        type Told = extern "C" fn(Id, Sel, Id);
        type Asked = extern "C" fn(Id, Sel) -> bool;
        let told = |f: Told| f as *const c_void;
        let v = c"v@:@";
        let methods: &[(&CStr, *const c_void, &CStr)] = &[
            (
                c"acceptsFirstResponder",
                yes as Asked as *const c_void,
                c"B@:",
            ),
            (
                c"acceptsFirstMouse:",
                first_mouse as extern "C" fn(Id, Sel, Id) -> bool as *const c_void,
                c"B@:@",
            ),
            (c"mouseMoved:", told(moved), v),
            (c"mouseDragged:", told(moved), v),
            (c"rightMouseDragged:", told(moved), v),
            (c"otherMouseDragged:", told(moved), v),
            (c"mouseDown:", told(pressed), v),
            (c"rightMouseDown:", told(pressed), v),
            (c"otherMouseDown:", told(pressed), v),
            (c"mouseUp:", told(released), v),
            (c"rightMouseUp:", told(released), v),
            (c"otherMouseUp:", told(released), v),
            (c"mouseEntered:", told(entered), v),
            (c"mouseExited:", told(exited), v),
            (c"cursorUpdate:", told(cursor_update), v),
            (c"scrollWheel:", told(scrolled), v),
            (c"magnifyWithEvent:", told(magnified), v),
            (c"rotateWithEvent:", told(rotated), v),
            (c"keyDown:", told(key_down), v),
            (c"keyUp:", told(key_up), v),
            (c"flagsChanged:", told(flags_changed), v),
            (
                c"insertText:replacementRange:",
                insert_text as extern "C" fn(Id, Sel, Id, NSRange) as *const c_void,
                c"v@:@{_NSRange=QQ}",
            ),
            (
                c"setMarkedText:selectedRange:replacementRange:",
                set_marked_text as extern "C" fn(Id, Sel, Id, NSRange, NSRange) as *const c_void,
                c"v@:@{_NSRange=QQ}{_NSRange=QQ}",
            ),
            (
                c"unmarkText",
                unmark_text as extern "C" fn(Id, Sel) as *const c_void,
                c"v@:",
            ),
            (
                c"doCommandBySelector:",
                do_command as extern "C" fn(Id, Sel, Sel) as *const c_void,
                c"v@::",
            ),
            (
                c"hasMarkedText",
                has_marked_text as Asked as *const c_void,
                c"B@:",
            ),
            (
                c"markedRange",
                marked_range as extern "C" fn(Id, Sel) -> NSRange as *const c_void,
                c"{_NSRange=QQ}@:",
            ),
            (
                c"selectedRange",
                selected_range as extern "C" fn(Id, Sel) -> NSRange as *const c_void,
                c"{_NSRange=QQ}@:",
            ),
            (
                c"attributedSubstringForProposedRange:actualRange:",
                substring as extern "C" fn(Id, Sel, NSRange, *mut NSRange) -> Id as *const c_void,
                c"@@:{_NSRange=QQ}^{_NSRange=QQ}",
            ),
            (
                c"validAttributesForMarkedText",
                attributes as extern "C" fn(Id, Sel) -> Id as *const c_void,
                c"@@:",
            ),
            (
                c"firstRectForCharacterRange:actualRange:",
                first_rect as extern "C" fn(Id, Sel, NSRange, *mut NSRange) -> CGRect
                    as *const c_void,
                c"{CGRect={CGPoint=dd}{CGSize=dd}}@:{_NSRange=QQ}^{_NSRange=QQ}",
            ),
            (
                c"characterIndexForPoint:",
                index_at as extern "C" fn(Id, Sel, CGPoint) -> usize as *const c_void,
                c"Q@:{CGPoint=dd}",
            ),
        ];
        // SAFETY: each function takes what its encoding names, with the C
        // calling convention.
        unsafe {
            let class = make_class(c"FlPlatformView", c"NSView", IVAR, methods);
            conform(class, c"NSTextInputClient");
            class as usize
        }
    });
    (class != 0).then_some(class as Id)
}

/// What the view `this` has; `None` once it has been ended.
fn state<'a>(this: Id) -> Option<&'a View> {
    let offset = ivar_offset(view_class()?, IVAR)?;
    // SAFETY: `this` is an instance of the view's class, whose variable is
    // null or a live View; it is ended on this, the main thread, and never
    // from inside one of its own messages.
    unsafe {
        this.cast::<u8>()
            .offset(offset)
            .cast::<*const View>()
            .read()
            .as_ref()
    }
}

extern "C" fn yes(_: Id, _: Sel) -> bool {
    true
}

/// A click that brings the window forward is the app's too.
extern "C" fn first_mouse(_: Id, _: Sel, _: Id) -> bool {
    true
}

extern "C" fn moved(this: Id, _: Sel, event: Id) {
    if let Some(view) = state(this) {
        // A drag that has left is still the app's, and the cursor with it.
        view.cursor_here();
        let (x, y) = view.at(event);
        view.tell(Event::MouseMoved { x, y });
    }
}

extern "C" fn pressed(this: Id, _: Sel, event: Id) {
    if let Some(view) = state(this) {
        view.button(event, true);
    }
}

extern "C" fn released(this: Id, _: Sel, event: Id) {
    if let Some(view) = state(this) {
        view.button(event, false);
    }
}

extern "C" fn entered(this: Id, sel: Sel, event: Id) {
    if let Some(view) = state(this) {
        view.left.set(false);
    }
    moved(this, sel, event);
}

extern "C" fn exited(this: Id, _: Sel, _: Id) {
    if let Some(view) = state(this) {
        // A drag goes on outside, and the mouse has left once it ends.
        if view.buttons.get() == 0 {
            view.cursor_elsewhere();
            view.tell(Event::MouseLeft);
        } else {
            view.left.set(true);
        }
    }
}

/// AppKit asks which cursor is to be shown here, where it would show its own.
extern "C" fn cursor_update(this: Id, _: Sel, _: Id) {
    if let Some(view) = state(this) {
        view.over.set(true);
        view.show_cursor();
    }
}

extern "C" fn scrolled(this: Id, _: Sel, event: Id) {
    if let Some(view) = state(this) {
        view.scroll(event);
    }
}

extern "C" fn magnified(this: Id, _: Sel, event: Id) {
    if let Some(view) = state(this) {
        // SAFETY: a pinch AppKit handed the view.
        let (phase, by) = unsafe {
            (
                msg!(event, c"phase" => u64),
                msg!(event, c"magnification" => f64),
            )
        };
        view.gesture(Gesture::Zoom, phase, view.at(event), (by, 0.0));
    }
}

extern "C" fn rotated(this: Id, _: Sel, event: Id) {
    if let Some(view) = state(this) {
        // SAFETY: a rotation AppKit handed the view, in degrees, the other
        // way from the framework's.
        let (phase, by) = unsafe {
            (
                msg!(event, c"phase" => u64),
                msg!(event, c"rotation" => f32),
            )
        };
        let by = -f64::from(by).to_radians();
        view.gesture(Gesture::Rotate, phase, view.at(event), (by, 0.0));
    }
}

extern "C" fn key_down(this: Id, _: Sel, event: Id) {
    if let Some(view) = state(this) {
        view.layout_changed();
        view.key(event, true);
    }
}

extern "C" fn key_up(this: Id, _: Sel, event: Id) {
    if let Some(view) = state(this) {
        view.key(event, false);
    }
}

extern "C" fn flags_changed(this: Id, _: Sel, event: Id) {
    if let Some(view) = state(this) {
        // SAFETY: a key event AppKit handed the view.
        let (code, now) = unsafe {
            (
                msg!(event, c"keyCode" => u16),
                msg!(event, c"modifierFlags" => u64),
            )
        };
        view.flags_changed(code, now);
    }
}

extern "C" fn insert_text(this: Id, _: Sel, text: Id, replace: NSRange) {
    if let Some(view) = state(this) {
        view.insert(string_of(text), replace);
    }
}

extern "C" fn set_marked_text(this: Id, _: Sel, text: Id, selected: NSRange, replace: NSRange) {
    if let Some(view) = state(this) {
        view.mark(string_of(text), selected, replace);
    }
}

extern "C" fn unmark_text(this: Id, _: Sel) {
    if let Some(view) = state(this) {
        view.unmark();
    }
}

extern "C" fn do_command(this: Id, _: Sel, command: Sel) {
    if let Some(view) = state(this) {
        view.command(crate::objc::name_of(command));
    }
}

extern "C" fn has_marked_text(this: Id, _: Sel) -> bool {
    state(this).is_some_and(|view| view.marked().is_some())
}

extern "C" fn marked_range(this: Id, _: Sel) -> NSRange {
    state(this)
        .and_then(View::marked)
        .map_or(NO_RANGE, |(start, end)| NSRange {
            location: start,
            length: end - start,
        })
}

extern "C" fn selected_range(this: Id, _: Sel) -> NSRange {
    state(this)
        .and_then(|view| view.typed.field().as_ref().map(|f| f.held(f.selection)))
        .map_or(NO_RANGE, |(start, end)| NSRange {
            location: start,
            length: end - start,
        })
}

extern "C" fn substring(this: Id, _: Sel, range: NSRange, actual: *mut NSRange) -> Id {
    let Some(view) = state(this) else {
        return std::ptr::null_mut();
    };
    let (units, (start, end)) = {
        let field = view.typed.field();
        let Some(field) = field.as_ref() else {
            return std::ptr::null_mut();
        };
        let held = field.held((range.location, range.location.saturating_add(range.length)));
        (field.text[held.0..held.1].to_vec(), held)
    };
    if units.is_empty() {
        return std::ptr::null_mut();
    }
    // SAFETY: the attributed string keeps the autoreleased one it is made of
    // and is autoreleased itself, as the method's result is. `actual` is
    // null or room for a range.
    unsafe {
        if !actual.is_null() {
            *actual = NSRange {
                location: start,
                length: end - start,
            };
        }
        let out: Id = msg!(class(c"NSAttributedString"), c"alloc" => Id);
        let out: Id = msg!(out, c"initWithString:", string_from(&units); Id => Id);
        msg!(out, c"autorelease" => Id)
    }
}

extern "C" fn attributes(_: Id, _: Sel) -> Id {
    // SAFETY: an autoreleased empty array.
    unsafe { msg!(class(c"NSArray"), c"array" => Id) }
}

extern "C" fn first_rect(this: Id, _: Sel, range: NSRange, actual: *mut NSRange) -> CGRect {
    if !actual.is_null() {
        // SAFETY: room for a range, as the method says.
        unsafe { *actual = range };
    }
    state(this).map_or_else(CGRect::default, View::caret)
}

extern "C" fn index_at(_: Id, _: Sel, _: CGPoint) -> usize {
    NOT_FOUND
}

#[cfg(test)]
mod tests {
    use super::*;

    /// What the text client keeps is what the engine will have made of the
    /// same events.
    #[test]
    fn a_field_is_typed_into_as_the_engine_types_into_it() {
        let mut field = Field::new(Surrounding {
            text: "a😄b".into(),
            selection: (3, 3),
            composing: None,
        });
        // The caret before the b; composed, then settled on.
        let put = field.put("に");
        assert_eq!(put, (3, 4));
        field.marked = Some(put);
        assert_eq!(field.put("日本"), (3, 5));
        assert_eq!(String::from_utf16_lossy(&field.text), "a😄日本b");
        // Ranges no text has.
        assert_eq!(field.held((99, 100)), (6, 6));
        assert_eq!(field.held((4, usize::MAX)), (4, 6));
        field.marked = None;
        field.selection = (usize::MAX, 2);
        assert_eq!(field.put("x"), (2, 3));
    }
}
