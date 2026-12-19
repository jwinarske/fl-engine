//! Dead keys and compose sequences (brief M4 D6): xkbcommon's compose
//! tables, in the place GTK's `GtkIMContextSimple` has under the Linux
//! embedder. No system input method: IBus and Fcitx need a session.
//!
//! What a sequence shows and types is fl-input's ([`Composer`]).
//!
//! The tables are the locale's `Compose` file, which libxkbcommon finds
//! under `/usr/share/X11/locale` (libX11's data, what every Wayland
//! toolkit reads).

use std::ffi::OsStr;
use std::fmt;

use fl_input::text::{Composer, Fed, ImEvent, InputMethod, Sequences};
use fl_input::xkb::XkbKey;
use xkbcommon::xkb;
use xkbcommon::xkb::compose;

/// A compose table that could not be had: no `Compose` file for the
/// locale, or libX11's data not installed.
#[derive(Debug)]
pub struct ComposeError {
    locale: String,
}

impl fmt::Display for ComposeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "no compose table for the locale {:?}", self.locale)
    }
}

impl std::error::Error for ComposeError {}

/// An input method that composes by the locale's compose table.
pub struct Compose(Composer<Table>);

/// A locale's compose table, and the sequence in hand.
struct Table {
    state: compose::State,
    // After `state`, which holds the table, which holds the context: both
    // are kept so every reference to them is this value's.
    _table: compose::Table,
    _context: xkb::Context,
}

// SAFETY: a compose state, its table and their context are plain heap
// objects with no thread of their own; libxkbcommon's rule is that one is
// not used from two threads at once. Their reference counts are not
// atomic, and every reference to these three is held by this value (the
// context is made here and given to nothing else), so moving the value
// moves them all, and `&mut self` keeps the use to one thread at a time.
unsafe impl Send for Table {}

impl Compose {
    /// The compose table of a locale: `en_US.UTF-8`, `C`.
    pub fn from_locale(locale: &str) -> Result<Compose, ComposeError> {
        let error = || ComposeError {
            locale: locale.to_owned(),
        };
        // The binding makes a C string of it.
        if locale.is_empty() || locale.contains('\0') {
            return Err(error());
        }
        let context = xkb::Context::new(xkb::CONTEXT_NO_FLAGS);
        let table = compose::Table::new_from_locale(
            &context,
            OsStr::new(locale),
            compose::COMPILE_NO_FLAGS,
        )
        .map_err(|()| error())?;
        let state = compose::State::new(&table, compose::STATE_NO_FLAGS);
        if state.get_raw_ptr().is_null() {
            return Err(error());
        }
        Ok(Compose(Composer::new(Table {
            state,
            _table: table,
            _context: context,
        })))
    }

    /// The locale the environment names ([`fl_input::text::compose_locale`]).
    pub fn locale_from_env() -> String {
        fl_input::text::compose_locale()
    }
}

impl Sequences for Table {
    fn feed(&mut self, keyval: u32) -> Fed {
        if self.state.feed(xkb::Keysym::new(keyval)) == compose::FeedResult::Ignored {
            return Fed::Ignored;
        }
        match self.state.status() {
            compose::Status::Nothing => Fed::Nothing,
            compose::Status::Composing => Fed::Composing,
            compose::Status::Composed => Fed::Composed(self.state.utf8()),
            compose::Status::Cancelled => Fed::Canceled,
        }
    }

    fn reset(&mut self) {
        self.state.reset();
    }
}

impl InputMethod for Compose {
    fn filter_key(&mut self, key: &XkbKey, events: &mut Vec<ImEvent>) -> bool {
        self.0.filter_key(key, events)
    }

    fn reset(&mut self) {
        self.0.reset();
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use fl_input::xkb::{keycode_named, Keymap};

    use super::*;
    use crate::XkbKeymap;

    #[allow(clippy::expect_used)]
    fn compose() -> Compose {
        Compose::from_locale("en_US.UTF-8")
            .expect("the locale's Compose file is installed (libX11's data)")
    }

    #[allow(clippy::expect_used)]
    fn intl() -> XkbKeymap {
        XkbKeymap::from_layout("us", "intl").expect("the layout is installed (xkeyboard-config)")
    }

    /// A key tapped: what the input method made of the press, and that
    /// the release is not its.
    #[allow(clippy::expect_used)]
    fn tap(im: &mut Compose, map: &mut XkbKeymap, name: &str) -> (bool, Vec<ImEvent>) {
        let code = keycode_named(name).expect("a key Flutter names");
        let mut events = Vec::new();
        let taken = im.filter_key(&map.key(Duration::ZERO, code, true), &mut events);
        let mut none = Vec::new();
        assert!(!im.filter_key(&map.key(Duration::ZERO, code, false), &mut none));
        assert!(none.is_empty());
        (taken, events)
    }

    fn preedit(text: &str) -> ImEvent {
        ImEvent::PreeditChanged {
            text: text.to_owned(),
            cursor: text.encode_utf16().count(),
        }
    }

    fn commit(text: &str) -> ImEvent {
        ImEvent::Commit(text.to_owned())
    }

    #[test]
    fn a_key_outside_a_sequence_types_its_character() {
        let (mut im, mut map) = (compose(), intl());
        assert_eq!(tap(&mut im, &mut map, "keyA"), (true, vec![commit("a")]));
        // Keys with no character are not text input's.
        assert_eq!(tap(&mut im, &mut map, "enter"), (false, vec![]));
        assert_eq!(tap(&mut im, &mut map, "arrowLeft"), (false, vec![]));
        assert_eq!(tap(&mut im, &mut map, "backspace"), (false, vec![]));
    }

    /// The dead acute of `us(intl)`, then e: GTK's signals for it.
    #[test]
    fn a_dead_key_composes_with_the_key_after_it() {
        let (mut im, mut map) = (compose(), intl());
        assert_eq!(
            tap(&mut im, &mut map, "quote"),
            (true, vec![ImEvent::PreeditStart, preedit("´")])
        );
        assert_eq!(
            tap(&mut im, &mut map, "keyE"),
            (true, vec![preedit(""), ImEvent::PreeditEnd, commit("é")])
        );
        // And the state is clear for the next.
        assert_eq!(tap(&mut im, &mut map, "keyE"), (true, vec![commit("e")]));
    }

    #[test]
    fn shift_held_within_a_sequence_does_not_end_it() {
        let (mut im, mut map) = (compose(), intl());
        tap(&mut im, &mut map, "quote");
        let shift = keycode_named("shiftLeft").unwrap_or_default();
        let mut events = Vec::new();
        assert!(!im.filter_key(&map.key(Duration::ZERO, shift, true), &mut events));
        assert_eq!(
            tap(&mut im, &mut map, "keyE"),
            (true, vec![preedit(""), ImEvent::PreeditEnd, commit("É")])
        );
        assert!(events.is_empty());
    }

    #[test]
    fn a_dead_key_that_does_not_go_with_the_next_is_typed() {
        let (mut im, mut map) = (compose(), intl());
        tap(&mut im, &mut map, "quote");
        assert_eq!(
            tap(&mut im, &mut map, "keyQ"),
            (
                true,
                vec![preedit(""), ImEvent::PreeditEnd, commit("´"), commit("q")]
            )
        );
        assert_eq!(tap(&mut im, &mut map, "keyQ"), (true, vec![commit("q")]));
    }

    #[test]
    fn a_shortcut_s_key_is_no_text() {
        let (mut im, mut map) = (compose(), intl());
        let control = keycode_named("controlLeft").unwrap_or_default();
        let mut events = Vec::new();
        im.filter_key(&map.key(Duration::ZERO, control, true), &mut events);
        assert_eq!(tap(&mut im, &mut map, "keyV"), (false, vec![]));
        assert!(events.is_empty());
    }

    #[test]
    fn reset_abandons_a_sequence() {
        let (mut im, mut map) = (compose(), intl());
        tap(&mut im, &mut map, "quote");
        im.reset();
        assert_eq!(tap(&mut im, &mut map, "keyE"), (true, vec![commit("e")]));
    }

    #[test]
    fn a_locale_with_no_table_is_an_error() {
        assert!(Compose::from_locale("").is_err());
        assert!(Compose::from_locale("en\0US").is_err());
        let e = Compose::from_locale("xx_NOWHERE.nothing")
            .map(|_| ())
            .unwrap_err();
        assert_eq!(
            e.to_string(),
            "no compose table for the locale \"xx_NOWHERE.nothing\""
        );
    }

    /// It crosses to the UI thread, which is what `InputMethod` asks.
    #[test]
    fn it_moves_to_another_thread() {
        let mut im = compose();
        let mut map = intl();
        tap(&mut im, &mut map, "quote");
        let key = map.key(
            Duration::ZERO,
            keycode_named("keyE").unwrap_or_default(),
            true,
        );
        let events = std::thread::spawn(move || {
            let mut events = Vec::new();
            im.filter_key(&key, &mut events);
            events
        })
        .join()
        .unwrap_or_default();
        assert_eq!(events.last(), Some(&commit("é")));
    }
}
