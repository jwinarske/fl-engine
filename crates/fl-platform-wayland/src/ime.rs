//! Input methods and on-screen keyboards, by the compositor's text input
//! protocol: `zwp_text_input_v3`, or `zwp_text_input_v1` where there is only
//! that, as on Weston and the vehicles' compositors made of it.
//!
//! The app's text input says what its field is on the UI thread
//! ([`Typing`]), and the window's thread tells each seat's input method.
//! What that composes and types comes as [`Event::Text`], in turn with the
//! keys. A key it does not take comes as any other, and types through the
//! input method [`Typing`] was given: dead keys and compose sequences.
//!
//! An input method answers when it will. What it says by a state before the
//! field the keyboard is now in is dropped, and so is what the app comes to
//! only once it has gone to another: one field's text is not another's.
//!
//! A password's text is told as asterisks, for an on-screen keyboard to know
//! there is something for its Backspace.

use std::sync::mpsc::Sender;
use std::sync::Arc;

use fl_input::text::{Capitals, Content, EditedBy, ImEvent, InputMethod, Purpose, Surrounding};
use fl_input::xkb::{state, XkbKey};
use wayland_client::globals::GlobalList;
use wayland_client::protocol::{wl_seat::WlSeat, wl_surface::WlSurface};
use wayland_client::{delegate_noop, Connection, Dispatch, QueueHandle};
use wayland_protocols::wp::text_input::zv1::client::{
    zwp_text_input_manager_v1::ZwpTextInputManagerV1,
    zwp_text_input_v1::{self as v1, ZwpTextInputV1},
};
use wayland_protocols::wp::text_input::zv3::client::{
    zwp_text_input_manager_v3::ZwpTextInputManagerV3,
    zwp_text_input_v3::{self as v3, ZwpTextInputV3},
};

use crate::cursor::Asks;
use crate::window::{App, Event};

/// How much of a field's text is told on, in bytes: v3's most.
const MOST: usize = 4000;

/// A field's text about its caret, in UTF-8, without what is being composed,
/// and its selection, in bytes.
#[derive(Clone, Debug, Default, PartialEq)]
struct Around {
    text: String,
    cursor: usize,
    anchor: usize,
}

impl Around {
    fn of(field: &Surrounding) -> Around {
        // The byte of a UTF-16 offset, at a character's start.
        let byte = |offset: usize| {
            let mut units = 0;
            field
                .text
                .char_indices()
                .find(|(_, c)| {
                    let here = units >= offset;
                    units += c.len_utf16();
                    here
                })
                .map_or(field.text.len(), |(at, _)| at)
        };
        // A request's string cannot have a zero in it.
        let mut text = field.text.replace('\0', " ");
        let (mut anchor, mut cursor) = (byte(field.selection.0), byte(field.selection.1));
        if let Some((start, end)) = field.composing {
            let (start, end) = (byte(start), byte(end));
            if start < end {
                text.replace_range(start..end, "");
                (anchor, cursor) = (start, start);
            }
        }
        // Half before the caret and half after, and more of one where there
        // is less of the other.
        let before = cursor.min(MOST / 2);
        let after = (text.len() - cursor).min(MOST - before);
        let mut start = cursor - cursor.min(MOST - after);
        let mut end = cursor + after;
        while !text.is_char_boundary(start) {
            start += 1;
        }
        while !text.is_char_boundary(end) {
            end -= 1;
        }
        Around {
            text: text[start..end].to_owned(),
            cursor: cursor - start,
            anchor: anchor.clamp(start, end) - start,
        }
    }

    /// The same with nothing of the text but its length.
    fn masked(&self) -> Around {
        let stars = |text: &str| "*".repeat(text.chars().count());
        Around {
            text: stars(&self.text),
            cursor: stars(&self.text[..self.cursor]).len(),
            anchor: stars(&self.text[..self.anchor]).len(),
        }
    }

    /// `before` bytes before the caret and `after` after it are deleted: as
    /// characters, which is what a field's are counted in.
    fn delete(&mut self, before: usize, after: usize) -> Vec<ImEvent> {
        // By whole characters, the one a count ends inside among them.
        let mut start = self.cursor.saturating_sub(before);
        while !self.text.is_char_boundary(start) {
            start -= 1;
        }
        let mut end = self.cursor.saturating_add(after).min(self.text.len());
        while !self.text.is_char_boundary(end) {
            end += 1;
        }
        let mut events = Vec::new();
        // The text's model deletes characters of one width at a time.
        let runs = |chars: &mut dyn Iterator<Item = char>| {
            let mut runs: Vec<(usize, i32)> = Vec::new();
            for c in chars {
                match runs.last_mut() {
                    Some((width, count)) if *width == c.len_utf16() => *count += 1,
                    _ => runs.push((c.len_utf16(), 1)),
                }
            }
            runs.into_iter().map(|(_, count)| count)
        };
        for count in runs(&mut self.text[start..self.cursor].chars().rev()) {
            let offset = -count;
            events.push(ImEvent::DeleteSurrounding { offset, count });
        }
        for count in runs(&mut self.text[self.cursor..end].chars()) {
            events.push(ImEvent::DeleteSurrounding { offset: 0, count });
        }
        self.text.replace_range(start..end, "");
        (self.cursor, self.anchor) = (start, start);
        events
    }

    fn commit(&mut self, text: &str) {
        let (start, end) = (self.cursor.min(self.anchor), self.cursor.max(self.anchor));
        self.text.replace_range(start..end, text);
        self.cursor = start + text.len();
        self.anchor = self.cursor;
    }
}

/// What the app's text input says its field is.
#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) struct Field {
    /// A field wants input.
    shown: bool,
    /// Counts the fields there have been, the times one was asked to be
    /// typed into, and those its text was changed but by its input method.
    clients: u64,
    shows: u64,
    changes: u64,
    /// Counts the times what is composed was given up.
    resets: u64,
    content: Content,
    /// It is a password's, or has been: one shown for a while is one still.
    secret: bool,
    /// The caret's rectangle in the view, in its logical pixels, and the
    /// view's scale, if it is not the window's.
    caret: [f64; 4],
    scale: Option<f64>,
    /// `None` until it is known.
    around: Option<Around>,
}

/// The text input of a window's app: what an app's engine has for its input
/// method ([`crate::Window::typing`]). One kept after its window is gone
/// types keys.
pub struct Typing {
    asks: Arc<Asks>,
    /// What keys no input method took type through.
    keys: Box<dyn InputMethod>,
}

impl Typing {
    pub(crate) fn new(asks: Arc<Asks>, keys: Box<dyn InputMethod>) -> Typing {
        Typing { asks, keys }
    }

    /// The same, for an app laid out at `scale` physical pixels to its
    /// logical one, not at the window's: where its caret is, is had by it.
    #[must_use]
    pub fn at_scale(self, scale: f64) -> Typing {
        let scale = (scale.is_finite() && scale > 0.0).then_some(scale);
        self.asks.field(|field| field.scale = scale);
        self
    }
}

impl InputMethod for Typing {
    fn filter_key(&mut self, key: &XkbKey, events: &mut Vec<ImEvent>) -> bool {
        self.keys.filter_key(key, events)
    }

    fn focus_in(&mut self) {
        self.keys.focus_in();
        self.asks.field(|field| {
            field.shown = true;
            field.shows += 1;
        });
    }

    fn focus_out(&mut self) {
        self.keys.focus_out();
        self.asks.field(|field| field.shown = false);
    }

    fn reset(&mut self) {
        self.keys.reset();
        self.asks.field(|field| field.resets += 1);
    }

    /// Nothing is told of the field until it is shown, which it is once all
    /// there is to tell of it has been.
    fn client_set(&mut self) {
        self.keys.reset();
        self.asks.field(|field| {
            field.shown = false;
            field.clients += 1;
            field.secret = false;
            field.around = None;
        });
    }

    fn client_cleared(&mut self) {
        self.keys.reset();
        self.asks.field(|field| {
            field.shown = false;
            field.around = None;
        });
    }

    fn set_content(&mut self, content: Content) {
        self.asks.field(|field| {
            field.content = content;
            if content.obscured && !field.secret {
                field.secret = true;
                field.around = field.around.as_ref().map(Around::masked);
            }
        });
    }

    fn set_caret_rect(&mut self, rect: [f64; 4]) {
        self.asks.field(|field| field.caret = rect);
    }

    fn edited(&mut self, by: EditedBy, field: &dyn Fn() -> Option<Surrounding>) {
        if by == EditedBy::InputMethod {
            // It has the keys now: a sequence begun by them is over.
            self.keys.reset();
        }
        self.asks.field(|now| {
            let mut around = field().as_ref().map(Around::of);
            if now.secret {
                around = around.as_ref().map(Around::masked);
            }
            // The app's is one though the text is the same: what is being
            // composed, which is none of it, may be what it changed.
            let changed = by == EditedBy::Framework || now.around != around;
            now.changes += u64::from(changed && by != EditedBy::InputMethod);
            now.around = around;
        });
    }

    fn holds(&self, field: u64) -> bool {
        self.asks.now().clients == field
    }
}

enum Manager {
    V3(ZwpTextInputManagerV3),
    V1(ZwpTextInputManagerV1),
}

enum Text {
    V3(ZwpTextInputV3),
    V1(ZwpTextInputV1),
}

/// What an input method is saying, until it has said it all.
#[derive(Default)]
struct Coming {
    /// The composing text and the caret in it, in bytes: at its end if not
    /// said, or hidden.
    preedit: Option<(String, Option<usize>)>,
    cursor: Option<usize>,
    commit: Option<String>,
    left: Option<String>,
    /// Bytes before the caret and after it.
    delete: (usize, usize),
}

/// A seat's text input.
struct Input {
    seat: u32,
    wl_seat: WlSeat,
    text: Text,
    /// The window has it: v3's compositor says so. For v1 it is as the
    /// seat's user is at the window, which is the client's to know.
    here: bool,
    /// What its input method was told, while a field is, and which field it
    /// was told of last.
    told: Option<Field>,
    of: u64,
    /// And where its caret is.
    caret: [i32; 4],
    /// The field's text with what its input method has done since.
    near: Around,
    /// Counts the states told, and the first of this field's.
    states: u32,
    since: u32,
    /// It composes, as the app was told, and what is to be left of it if the
    /// input method goes: v1's says.
    composing: bool,
    left: Option<String>,
    coming: Coming,
    /// v1's modifiers by their places, and the keys it holds.
    modifiers: Vec<u32>,
    held: Vec<XkbKey>,
}

/// Every seat's text input.
pub(crate) struct Inputs {
    manager: Option<Manager>,
    handle: QueueHandle<App>,
    surface: WlSurface,
    events: Sender<Event>,
    inputs: Vec<Input>,
    field: Field,
    /// The window's, in 120ths.
    scale: u32,
}

impl Inputs {
    pub(crate) fn new(
        globals: &GlobalList,
        handle: &QueueHandle<App>,
        surface: WlSurface,
        events: Sender<Event>,
    ) -> Inputs {
        let manager = match globals.bind(handle, 1..=1, ()) {
            Ok(v3) => Some(Manager::V3(v3)),
            Err(_) => globals.bind(handle, 1..=1, ()).ok().map(Manager::V1),
        };
        Inputs {
            manager,
            handle: handle.clone(),
            surface,
            events,
            inputs: Vec::new(),
            field: Field::default(),
            scale: 120,
        }
    }

    pub(crate) fn add(&mut self, seat: u32, wl_seat: &WlSeat) {
        let text = match &self.manager {
            Some(Manager::V3(m)) => Text::V3(m.get_text_input(wl_seat, &self.handle, seat)),
            Some(Manager::V1(m)) => Text::V1(m.create_text_input(&self.handle, seat)),
            None => return,
        };
        self.inputs.push(Input {
            seat,
            wl_seat: wl_seat.clone(),
            text,
            here: false,
            told: None,
            of: 0,
            caret: [0; 4],
            near: Around::default(),
            states: 0,
            since: 0,
            composing: false,
            left: None,
            coming: Coming::default(),
            modifiers: Vec::new(),
            held: Vec::new(),
        });
    }

    pub(crate) fn remove(&mut self, seat: u32) {
        let Some(at) = self.inputs.iter().position(|i| i.seat == seat) else {
            return;
        };
        let mut gone = self.inputs.swap_remove(at);
        gone.off(&self.events, self.field.clients);
        // v1 has no request to end it.
        if let Text::V3(text) = gone.text {
            text.destroy();
        }
    }

    /// The window is closing, its seats gone.
    pub(crate) fn close(&mut self) {
        if let Some(Manager::V3(manager)) = self.manager.take() {
            manager.destroy();
        }
    }

    /// The field is now this.
    pub(crate) fn set_field(&mut self, field: Field) {
        if self.field != field {
            self.field = field;
            self.sync_all();
        }
    }

    pub(crate) fn set_scale(&mut self, scale: u32) {
        if self.scale != scale {
            self.scale = scale;
            self.sync_all();
        }
    }

    /// The seat's user is at the window, having pressed something on it or
    /// been given its keyboard, or no longer.
    pub(crate) fn at_window(&mut self, seat: u32, here: bool) {
        let Some(input) = self.inputs.iter_mut().find(|i| i.seat == seat) else {
            return;
        };
        if matches!(input.text, Text::V1(_)) && input.here != here {
            input.here = here;
            self.sync(seat, true);
        }
    }

    fn sync_all(&mut self) {
        let seats: Vec<u32> = self.inputs.iter().map(|i| i.seat).collect();
        for seat in seats {
            self.sync(seat, true);
        }
    }

    /// Tells a seat's input method what it was not yet told of the field:
    /// with `ask` unset, one that has begun by itself.
    fn sync(&mut self, seat: u32, ask: bool) {
        let caret = self.caret();
        let (field, surface, events) = (&self.field, &self.surface, &self.events);
        let Some(input) = self.inputs.iter_mut().find(|i| i.seat == seat) else {
            return;
        };
        if !field.shown || !input.here {
            input.off(events, field.clients);
            return;
        }
        let told = input.told.replace(field.clone());
        let same = told.as_ref().filter(|t| t.clients == field.clients);
        let is = |is: fn(&Field, &Field) -> bool| same.is_some_and(|t| is(t, field));
        let changed = is(|t, f| t.changes != f.changes);
        // Changed as it composed in it, what it composed is as the app left
        // it: it begins again after that. So it does in another field, and
        // in one whose text it is no more to know.
        let afresh = changed && input.composing;
        let anew = told.is_some() && (same.is_none() || afresh || is(|t, f| t.secret != f.secret));
        // Asked for again, by a tap on it, its keyboard is shown again: not
        // while composing, which would be given up by it.
        let again = is(|t, f| t.shows != f.shows) && !input.composing;
        let reset = is(|t, f| t.resets != f.resets);
        let begin = same.is_none() || anew || again || reset;
        let content = begin || is(|t, f| t.content != f.content);
        let moved = begin || input.caret != caret;
        let edited = begin || is(|t, f| t.around != f.around);
        if begin {
            // Nothing is done by it to a field the app ended that in.
            input.finish(events, same.is_some() && !changed && !reset);
        }
        if edited || changed {
            // With what the input method did since undone, it may be again
            // what was told.
            input.near = field.around.clone().unwrap_or_default();
        }
        input.of = field.clients;
        input.caret = caret;
        if !(content || moved || edited) {
            return;
        }
        let around = field.around.as_ref().filter(|_| edited);
        let [x, y, width, height] = caret;
        match &input.text {
            Text::V3(text) => {
                if anew || reset {
                    // Its input method is to give up what it had.
                    text.disable();
                    text.commit();
                    input.states = input.states.wrapping_add(1);
                }
                if begin {
                    text.enable();
                }
                if content {
                    let (hint, purpose) = content_v3(field);
                    text.set_content_type(hint, purpose);
                }
                if moved {
                    text.set_cursor_rectangle(x, y, width, height);
                }
                if let Some(around) = around {
                    text.set_surrounding_text(
                        around.text.clone(),
                        bytes(around.cursor),
                        bytes(around.anchor),
                    );
                    if changed && !begin {
                        text.set_text_change_cause(v3::ChangeCause::Other);
                    }
                }
                text.commit();
            }
            Text::V1(text) => {
                if (same.is_none() || again) && ask {
                    text.activate(&input.wl_seat, surface);
                    text.show_input_panel();
                }
                if anew || reset {
                    text.reset();
                }
                if content {
                    let (hint, purpose) = content_v1(field);
                    text.set_content_type(hint, purpose);
                }
                if moved {
                    text.set_cursor_rectangle(x, y, width, height);
                }
                if let Some(around) = around {
                    text.set_surrounding_text(
                        around.text.clone(),
                        bytes(around.cursor).unsigned_abs(),
                        bytes(around.anchor).unsigned_abs(),
                    );
                }
                text.commit_state(input.states.wrapping_add(1));
            }
        }
        input.states = input.states.wrapping_add(1);
        if begin {
            input.since = input.states;
        }
    }

    /// The caret's rectangle on the surface.
    fn caret(&self) -> [i32; 4] {
        let window = f64::from(self.scale) / 120.0;
        let by = self.field.scale.map_or(1.0, |scale| scale / window);
        let [x, y, width, height] = self.field.caret.map(|side| side * by);
        // One with no size is none.
        [
            x.floor() as i32,
            y.floor() as i32,
            (width.ceil() as i32).max(1),
            (height.ceil() as i32).max(1),
        ]
    }

    fn input(&mut self, seat: u32) -> Option<&mut Input> {
        self.inputs.iter_mut().find(|i| i.seat == seat)
    }

    /// What a seat's input method has said is done, by the state `serial`.
    fn done(&mut self, seat: u32, serial: u32) {
        let events = self.events.clone();
        let Some(input) = self.input(seat) else {
            return;
        };
        let coming = std::mem::take(&mut input.coming);
        if !input.current(serial) {
            return;
        }
        let preedit = coming.preedit.filter(|(text, _)| !text.is_empty());
        let commit = coming.commit.filter(|text| !text.is_empty());
        let mut made = Vec::new();
        // What was composed goes, and what is asked to is deleted, the text
        // is put there, and what is now composed after it.
        let deletes = coming.delete != (0, 0);
        if deletes || (commit.is_none() && preedit.is_none()) {
            made.extend(input.ended(false));
        }
        if deletes {
            let (before, after) = coming.delete;
            made.extend(input.delete(before, after));
        }
        if let Some(text) = commit {
            input.near.commit(&text);
            made.push(ImEvent::Commit(text));
            if preedit.is_none() {
                input.left = None;
                if std::mem::take(&mut input.composing) {
                    made.push(ImEvent::PreeditEnd);
                }
            }
        }
        if let Some((text, cursor)) = preedit {
            if !std::mem::replace(&mut input.composing, true) {
                made.push(ImEvent::PreeditStart);
            }
            input.left = coming.left;
            let cursor = cursor
                .and_then(|at| text.get(..at))
                .unwrap_or(&text)
                .encode_utf16()
                .count();
            made.push(ImEvent::PreeditChanged { text, cursor });
        }
        input.tell(&events, made);
    }
}

impl Input {
    /// Whether what is said by the state `serial` is of the field there is.
    fn current(&self, serial: u32) -> bool {
        // The counts come round.
        self.told.is_some() && serial.wrapping_sub(self.since) <= u32::MAX / 2
    }

    /// What was composed goes from the field, or with `keep` what its input
    /// method said is to be left of it stays.
    fn ended(&mut self, keep: bool) -> Vec<ImEvent> {
        let left = self.left.take().filter(|left| keep && !left.is_empty());
        if !std::mem::take(&mut self.composing) {
            return Vec::new();
        }
        if let Some(left) = left {
            self.near.commit(&left);
            return vec![ImEvent::PreeditSettled(left)];
        }
        let nothing = ImEvent::PreeditChanged {
            text: String::new(),
            cursor: 0,
        };
        vec![nothing, ImEvent::PreeditEnd]
    }

    /// Tells the app what was done to the field it is in.
    fn tell(&self, events: &Sender<Event>, mut made: Vec<ImEvent>) {
        if !made.is_empty() {
            made.insert(0, ImEvent::For(self.of));
            let _ = events.send(Event::Text(made));
        }
    }

    fn delete(&mut self, before: usize, after: usize) -> Vec<ImEvent> {
        if self.told.as_ref().is_some_and(|t| t.around.is_none()) {
            // It was not told the text, and can but guess: a character.
            let count = i32::from(before > 0) + i32::from(after > 0);
            let offset = -i32::from(before > 0);
            return vec![ImEvent::DeleteSurrounding { offset, count }];
        }
        let deletes = self.near.delete(before, after);
        if !self.told.as_ref().is_some_and(|t| t.secret) {
            return deletes;
        }
        // One by one: how wide each is, is not known of it.
        let each = |event| {
            let ImEvent::DeleteSurrounding { offset, count } = event else {
                return Vec::new();
            };
            let one = ImEvent::DeleteSurrounding {
                offset: offset.signum(),
                count: 1,
            };
            vec![one; usize::try_from(count).unwrap_or(0)]
        };
        deletes.into_iter().flat_map(each).collect()
    }

    /// What it was saying, composing and holding is given up, but for what
    /// is to be left of it with `keep`.
    fn finish(&mut self, events: &Sender<Event>, keep: bool) {
        self.coming = Coming::default();
        let made = self.ended(keep);
        self.tell(events, made);
        for key in std::mem::take(&mut self.held) {
            let _ = events.send(Event::Key(XkbKey {
                pressed: false,
                ..key
            }));
        }
    }

    /// No field of the window's wants its input method, or it is another
    /// window's. `field` is the one there is now, or was last.
    fn off(&mut self, events: &Sender<Event>, field: u64) {
        if self.told.take().is_none() {
            return;
        }
        // Elsewhere, v3's hears nothing it is told, and v1's takes it for
        // the one it is with by now.
        if self.here {
            match &self.text {
                Text::V3(text) => {
                    text.disable();
                    text.commit();
                    self.states = self.states.wrapping_add(1);
                }
                Text::V1(text) => {
                    text.hide_input_panel();
                    text.deactivate(&self.wl_seat);
                }
            }
        }
        self.finish(events, self.of == field);
    }
}

/// A length or an offset in a text of [`MOST`] bytes at most.
fn bytes(count: usize) -> i32 {
    i32::try_from(count).unwrap_or(i32::MAX)
}

fn content_v3(field: &Field) -> (v3::ContentHint, v3::ContentPurpose) {
    use v3::{ContentHint as Hint, ContentPurpose as To};
    let content = &field.content;
    let mut hint = Hint::None;
    if field.secret {
        hint |= Hint::SensitiveData;
        if content.obscured {
            hint |= Hint::HiddenText;
        }
    } else {
        if content.suggestions {
            hint |= Hint::Completion;
        }
        if content.autocorrect {
            hint |= Hint::Spellcheck;
        }
    }
    hint |= match content.capitals {
        Capitals::None => Hint::None,
        Capitals::Sentences => Hint::AutoCapitalization,
        Capitals::Words => Hint::Titlecase,
        Capitals::All => Hint::Uppercase,
    };
    if content.multiline {
        hint |= Hint::Multiline;
    }
    let purpose = match content.purpose {
        Purpose::Digits | Purpose::Number if field.secret => To::Pin,
        _ if field.secret => To::Password,
        Purpose::Text => To::Normal,
        Purpose::Digits => To::Digits,
        Purpose::Number => To::Number,
        Purpose::Phone => To::Phone,
        Purpose::Url => To::Url,
        Purpose::Email => To::Email,
        Purpose::Name => To::Name,
        Purpose::DateTime => To::Datetime,
    };
    (hint, purpose)
}

/// v1's, which are not v3's numbers.
fn content_v1(field: &Field) -> (v1::ContentHint, v1::ContentPurpose) {
    use v1::{ContentHint as Hint, ContentPurpose as To};
    let content = &field.content;
    let mut hint = Hint::None;
    if field.secret {
        hint |= Hint::SensitiveData;
        if content.obscured {
            hint |= Hint::HiddenText;
        }
    } else {
        if content.suggestions {
            hint |= Hint::AutoCompletion;
        }
        if content.autocorrect {
            hint |= Hint::AutoCorrection;
        }
    }
    hint |= match content.capitals {
        Capitals::None => Hint::None,
        Capitals::Sentences => Hint::AutoCapitalization,
        Capitals::Words => Hint::Titlecase,
        Capitals::All => Hint::Uppercase,
    };
    if content.multiline {
        hint |= Hint::Multiline;
    }
    let purpose = match content.purpose {
        // With its digits: it has none for a PIN.
        Purpose::Digits | Purpose::Number if field.secret => To::Digits,
        _ if field.secret => To::Password,
        Purpose::Text => To::Normal,
        Purpose::Digits => To::Digits,
        Purpose::Number => To::Number,
        Purpose::Phone => To::Phone,
        Purpose::Url => To::Url,
        Purpose::Email => To::Email,
        Purpose::Name => To::Name,
        Purpose::DateTime => To::Datetime,
    };
    (hint, purpose)
}

impl Dispatch<ZwpTextInputV3, u32> for App {
    fn event(
        app: &mut App,
        _: &ZwpTextInputV3,
        event: v3::Event,
        seat: &u32,
        _: &Connection,
        _: &QueueHandle<App>,
    ) {
        use v3::Event as E;
        let inputs = &mut app.seats.inputs;
        let (surface, events) = (inputs.surface.clone(), inputs.events.clone());
        let field = inputs.field.clients;
        let Some(input) = inputs.input(*seat) else {
            return;
        };
        let length = |n: u32| usize::try_from(n).unwrap_or(usize::MAX);
        match event {
            E::Enter { surface: of } if of == surface => {
                input.here = true;
                inputs.sync(*seat, true);
            }
            E::Leave { .. } => {
                input.here = false;
                input.off(&events, field);
            }
            E::PreeditString {
                text, cursor_begin, ..
            } => {
                let cursor = usize::try_from(cursor_begin).ok();
                input.coming.preedit = text.map(|text| (text, cursor));
            }
            E::CommitString { text } => input.coming.commit = text,
            E::DeleteSurroundingText {
                before_length,
                after_length,
            } => input.coming.delete = (length(before_length), length(after_length)),
            E::Done { serial } => inputs.done(*seat, serial),
            _ => {}
        }
    }
}

impl Dispatch<ZwpTextInputV1, u32> for App {
    fn event(
        app: &mut App,
        _: &ZwpTextInputV1,
        event: v1::Event,
        seat: &u32,
        _: &Connection,
        _: &QueueHandle<App>,
    ) {
        use v1::Event as E;
        let inputs = &mut app.seats.inputs;
        let (events, field) = (inputs.events.clone(), inputs.field.clients);
        let Some(input) = inputs.input(*seat) else {
            return;
        };
        match event {
            // After a leave that was of the time before: it is told all.
            E::Enter { .. } if !input.here => {
                input.here = true;
                inputs.sync(*seat, false);
            }
            // Taken from it by the compositor, for another window's: it is
            // not asked for until the user is at this one again. Or given up
            // by the window, which then knows.
            E::Leave if input.told.is_some() => {
                input.here = false;
                input.off(&events, field);
            }
            E::PreeditCursor { index } => input.coming.cursor = usize::try_from(index).ok(),
            E::PreeditString {
                serial,
                text,
                commit,
            } => {
                input.coming.left = Some(commit);
                let cursor = input.coming.cursor.take();
                input.coming.preedit = Some((text, cursor));
                inputs.done(*seat, serial);
            }
            E::DeleteSurroundingText { index, length } => {
                // From `index` bytes of the caret, which it is to reach.
                let (start, end) = (i64::from(index), i64::from(index) + i64::from(length));
                let count = |n: i64| usize::try_from(n).unwrap_or(0);
                let near = input.near.text.get(..input.near.cursor).unwrap_or("");
                let last = near.chars().next_back().map_or(0, char::len_utf8);
                if start >= 0 && last > 0 && count(end) == near.len() && count(end - start) == last
                {
                    // Weston's keyboard, some of its versions, counts from
                    // the text's start for its Backspace.
                    input.coming.delete = (last, 0);
                } else if start <= 0 && end >= 0 {
                    input.coming.delete = (count(-start), count(end));
                }
            }
            E::CommitString { serial, text } => {
                input.coming.commit = Some(text);
                inputs.done(*seat, serial);
            }
            E::ModifiersMap { map } => {
                input.modifiers = map
                    .split(|b| *b == 0)
                    .map(|name| match name {
                        b"Shift" => state::SHIFT,
                        b"Lock" => state::LOCK,
                        b"Control" => state::CONTROL,
                        b"Mod1" => state::MOD1,
                        b"Mod4" => state::MOD4 | state::SUPER | state::META,
                        _ => 0,
                    })
                    .collect();
            }
            // By whatever serial: Weston's keyboard gives its display's.
            E::Keysym {
                sym,
                state,
                modifiers,
                ..
            } if input.told.is_some() => {
                use wayland_client::protocol::wl_keyboard::KeyState;
                let pressed = state == u32::from(KeyState::Pressed);
                let held = input
                    .modifiers
                    .iter()
                    .take(32)
                    .enumerate()
                    .filter(|(i, _)| modifiers & (1 << i) != 0)
                    .fold(0, |state, (_, bits)| state | bits);
                app.seats.typed(*seat, sym, pressed, held);
            }
            _ => {}
        }
    }
}

impl Inputs {
    /// A key an on-screen keyboard has is down or up, resolved: told, and
    /// remembered for as long as it is down.
    pub(crate) fn key(&mut self, seat: u32, key: XkbKey) {
        let events = self.events.clone();
        let Some(input) = self.input(seat) else {
            return;
        };
        let held = input.held.iter().position(|k| k.keycode == key.keycode);
        match (key.pressed, held) {
            (true, None) => input.held.push(key),
            (false, Some(at)) => {
                input.held.swap_remove(at);
            }
            // Not one it had down here.
            (false, None) => return,
            _ => {}
        }
        let _ = events.send(Event::Key(key));
    }

    /// A character it has no key for.
    pub(crate) fn character(&mut self, seat: u32, c: char) {
        let events = self.events.clone();
        if let Some(input) = self.input(seat) {
            let mut made = input.ended(true);
            input.near.commit(c.encode_utf8(&mut [0; 4]));
            made.push(ImEvent::Commit(c.to_string()));
            input.tell(&events, made);
        }
    }
}

delegate_noop!(App: ignore ZwpTextInputManagerV3);
delegate_noop!(App: ignore ZwpTextInputManagerV1);

#[cfg(test)]
mod tests {
    use super::*;

    fn around(text: &str, selection: (usize, usize), composing: Option<(usize, usize)>) -> Around {
        Around::of(&Surrounding {
            text: text.into(),
            selection,
            composing,
        })
    }

    #[test]
    fn a_text_is_told_in_bytes_without_what_is_composed() {
        let all = around("a😄ß", (1, 3), None);
        assert_eq!((all.cursor, all.anchor), (5, 1));
        let composing = around("aかんb", (2, 2), Some((1, 3)));
        assert_eq!((composing.text.as_str(), composing.cursor), ("ab", 1));
        // Past its end, and between a pair's halves.
        assert_eq!(around("ab", (9, 9), None).cursor, 2);
        assert_eq!(around("😄", (1, 1), None).cursor, 4);
    }

    #[test]
    fn a_long_text_is_told_about_its_caret() {
        let long = "ß".repeat(5000);
        for at in [0, 1, 999, 2500, 4999, 5000] {
            let told = around(&long, (0, at), None);
            assert!(
                told.text.len() <= MOST && told.text.len() >= MOST - 2,
                "{at}"
            );
            assert!(told.cursor <= told.text.len() && told.anchor <= told.text.len());
            assert!(told.text.is_char_boundary(told.cursor));
            assert!(told.text.is_char_boundary(told.anchor));
        }
    }

    #[test]
    fn bytes_are_deleted_as_characters() {
        let delete = |offset, count| ImEvent::DeleteSurrounding { offset, count };
        let mut text = around("xa😄ßc", (4, 4), None);
        // Half the emoji's bytes are all of it.
        assert_eq!(text.delete(3, 3), [delete(-1, 1), delete(0, 2)]);
        assert_eq!((text.text.as_str(), text.cursor), ("xa", 2));
        text.commit("ß");
        assert_eq!(text.delete(usize::MAX, usize::MAX), [delete(-3, 3)]);
        assert_eq!(text, Around::default());
    }

    #[test]
    fn a_text_no_request_holds_is_told_with_its_offsets() {
        let zero = around("a\0b", (3, 3), None);
        assert_eq!((zero.text.as_str(), zero.cursor), ("a b", 3));
        let masked = around("aß😄c", (4, 1), None).masked();
        assert_eq!(masked.text, "****");
        assert_eq!((masked.cursor, masked.anchor), (1, 3));
    }
}
