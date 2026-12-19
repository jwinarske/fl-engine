//! Dead keys and compose sequences for the window's keys: the locale's
//! compose table (`Compose` under `/usr/share/X11/locale`, libX11's data),
//! read by the system's libxkbcommon, loaded as the keymap's is. A
//! compositor gives a keymap and no compose table. A user's own
//! (`~/.XCompose`) is read in its place, whatever the locale.
//!
//! What a sequence shows and types is fl-input's ([`Composer`]).

use std::ffi::{c_char, CString};
use std::fmt;
use std::ptr::NonNull;

use fl_input::text::{Composer, Fed, ImEvent, InputMethod, Sequences};
use fl_input::xkb::XkbKey;
use xkbcommon_dl as ffi;
use xkbcommon_dl::XkbCommonCompose;

/// The longest text a sequence types that is read: the tables' longest are a
/// few characters.
const MAX_TEXT: usize = 1 << 12;

/// Why there is no compose table: for the locale, or at all.
#[derive(Debug)]
pub struct ComposeError(String);

impl fmt::Display for ComposeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for ComposeError {}

/// An input method that composes by the locale's compose table.
pub struct Compose(Composer<Table>);

impl fmt::Debug for Compose {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Compose")
    }
}

/// A locale's compose table, and the sequence in hand.
struct Table {
    xkb: &'static XkbCommonCompose,
    state: NonNull<ffi::xkb_compose_state>,
}

// SAFETY: a plain heap object of libxkbcommon's with no thread of its own,
// which no two threads may use at once: this value holds the only reference
// to it, which holds the only one to its table, and gives none out.
unsafe impl Send for Table {}

impl Drop for Table {
    fn drop(&mut self) {
        // SAFETY: the reference is this value's, and is given up once.
        unsafe { (self.xkb.xkb_compose_state_unref)(self.state.as_ptr()) }
    }
}

impl Compose {
    /// The compose table of a locale: `en_US.UTF-8`, `C`.
    pub fn from_locale(locale: &str) -> Result<Compose, ComposeError> {
        let none = || ComposeError(format!("no compose table for the locale {locale:?}"));
        let missing =
            || ComposeError("libxkbcommon is not there to be loaded (libxkbcommon.so.0)".into());
        let name = CString::new(locale)
            .ok()
            .filter(|name| !name.is_empty())
            .ok_or_else(none)?;
        let keys = ffi::xkbcommon_option().ok_or_else(missing)?;
        let xkb = ffi::xkbcommon_compose_option().ok_or_else(missing)?;
        // SAFETY: the context and the table are this function's, released
        // here; the table keeps what it needs of the one, and the state of
        // the other. The name ends with a zero. What is returned is checked
        // before it is used.
        let state = unsafe {
            let context =
                (keys.xkb_context_new)(ffi::xkb_context_flags::XKB_CONTEXT_NO_DEFAULT_INCLUDES);
            if context.is_null() {
                return Err(ComposeError("libxkbcommon gave no context".into()));
            }
            let table = (xkb.xkb_compose_table_new_from_locale)(
                context,
                name.as_ptr(),
                ffi::xkb_compose_compile_flags::XKB_COMPOSE_COMPILE_NO_FLAGS,
            );
            (keys.xkb_context_unref)(context);
            if table.is_null() {
                return Err(none());
            }
            let state = (xkb.xkb_compose_state_new)(
                table,
                ffi::xkb_compose_state_flags::XKB_COMPOSE_STATE_NO_FLAGS,
            );
            (xkb.xkb_compose_table_unref)(table);
            state
        };
        let state = NonNull::new(state).ok_or_else(none)?;
        Ok(Compose(Composer::new(Table { xkb, state })))
    }
}

impl Table {
    /// What the finished sequence types.
    fn text(&self) -> Option<String> {
        let get = &self.xkb.xkb_compose_state_get_utf8;
        // SAFETY: the state is good. With no room given, it says how much
        // there is to write.
        let length = unsafe { get(self.state.as_ptr(), std::ptr::null_mut(), 0) };
        let length = usize::try_from(length)
            .ok()
            .filter(|length| (1..=MAX_TEXT).contains(length))?;
        // And the zero that ends it.
        let mut text = vec![0u8; length + 1];
        // SAFETY: as above, and no more than the text's room is written.
        unsafe {
            get(
                self.state.as_ptr(),
                text.as_mut_ptr().cast::<c_char>(),
                text.len(),
            )
        };
        text.truncate(length);
        String::from_utf8(text).ok()
    }
}

impl Sequences for Table {
    fn feed(&mut self, keyval: u32) -> Fed {
        use ffi::xkb_compose_feed_result::XKB_COMPOSE_FEED_IGNORED;
        use ffi::xkb_compose_status as Status;
        // SAFETY: the state is good, here and below, and a keysym there is
        // not is no sequence's.
        let status = unsafe {
            let fed = (self.xkb.xkb_compose_state_feed)(self.state.as_ptr(), keyval);
            if fed == XKB_COMPOSE_FEED_IGNORED {
                return Fed::Ignored;
            }
            (self.xkb.xkb_compose_state_get_status)(self.state.as_ptr())
        };
        match status {
            Status::XKB_COMPOSE_NOTHING => Fed::Nothing,
            Status::XKB_COMPOSE_COMPOSING => Fed::Composing,
            Status::XKB_COMPOSE_COMPOSED => Fed::Composed(self.text()),
            Status::XKB_COMPOSE_CANCELLED => Fed::Canceled,
        }
    }

    fn reset(&mut self) {
        // SAFETY: the state is good.
        unsafe { (self.xkb.xkb_compose_state_reset)(self.state.as_ptr()) }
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
    use fl_input::xkb::{keycode_named, state};

    use super::*;
    use crate::keymap::{tests::text, Keymap};

    /// The tables and a layout with dead keys. `None` where they are not
    /// installed, but in CI, where they are to be, and for a user with a
    /// table of their own, which is read in place of any locale's.
    fn intl() -> Option<(Compose, Keymap)> {
        if own_table() {
            return None;
        }
        let map = Keymap::new(&text("us", "intl")?).unwrap();
        match Compose::from_locale("en_US.UTF-8") {
            Ok(compose) => Some((compose, map)),
            Err(e) => {
                assert!(std::env::var_os("CI").is_none(), "{e}");
                None
            }
        }
    }

    fn own_table() -> bool {
        let home = std::env::var_os("HOME").map(std::path::PathBuf::from);
        let config = std::env::var_os("XDG_CONFIG_HOME")
            .map(std::path::PathBuf::from)
            .filter(|config| config.is_absolute())
            .or_else(|| home.as_ref().map(|home| home.join(".config")));
        std::env::var_os("XCOMPOSEFILE").is_some()
            || config.is_some_and(|config| config.join("XCompose").exists())
            || home.is_some_and(|home| home.join(".XCompose").exists())
    }

    /// What is made of the keys named, one after another.
    fn typed(im: &mut Compose, map: &Keymap, keys: &[&str]) -> Vec<ImEvent> {
        let mut events = Vec::new();
        for key in keys {
            let code = keycode_named(key).unwrap();
            assert!(im.filter_key(&map.key(code, true), &mut events));
            assert!(!im.filter_key(&map.key(code, false), &mut events));
        }
        events
    }

    fn preedit(text: &str) -> ImEvent {
        ImEvent::PreeditChanged {
            text: text.into(),
            cursor: text.encode_utf16().count(),
        }
    }

    #[test]
    fn a_dead_key_composes_with_the_key_after_it() {
        let Some((mut im, map)) = intl() else { return };
        assert_eq!(
            typed(&mut im, &map, &["quote", "keyE", "keyE"]),
            [
                ImEvent::PreeditStart,
                preedit("´"),
                preedit(""),
                ImEvent::PreeditEnd,
                ImEvent::Commit("é".into()),
                ImEvent::Commit("e".into()),
            ]
        );
        // Across Shift, which is none of it.
        typed(&mut im, &map, &["quote"]);
        let mut events = Vec::new();
        let shift = map.key(keycode_named("shiftLeft").unwrap(), true);
        assert!(!im.filter_key(&shift, &mut events));
        // There is none with t: "don't".
        assert_eq!(
            typed(&mut im, &map, &["keyT"]),
            [
                preedit(""),
                ImEvent::PreeditEnd,
                ImEvent::Commit("´".into()),
                ImEvent::Commit("t".into()),
            ]
        );
        // Nor with Backspace, which takes the accent back.
        assert_eq!(
            typed(&mut im, &map, &["quote", "backspace"])[2..],
            [preedit(""), ImEvent::PreeditEnd]
        );
        typed(&mut im, &map, &["quote"]);
        im.reset();
        assert_eq!(
            typed(&mut im, &map, &["keyE"]),
            [ImEvent::Commit("e".into())]
        );
    }

    #[test]
    fn the_compose_key_begins_a_sequence() {
        let Some((mut im, _)) = intl() else { return };
        let mut events = Vec::new();
        for (keyval, unicode) in [(0xff20, 0), (0x6f, 0x6f), (0x63, 0x63)] {
            let key = XkbKey {
                pressed: true,
                keyval,
                unicode,
                ..XkbKey::default()
            };
            assert!(im.filter_key(&key, &mut events));
        }
        assert_eq!(events[1..3], [preedit("·"), preedit("o")]);
        assert_eq!(events.last(), Some(&ImEvent::Commit("©".into())));
        // One there is not is dropped, with its last key.
        events.clear();
        for (keyval, unicode) in [(0xff20, 0), (0x71, 0x71)] {
            let key = XkbKey {
                pressed: true,
                keyval,
                unicode,
                ..XkbKey::default()
            };
            im.filter_key(&key, &mut events);
        }
        assert!(!events.iter().any(|e| matches!(e, ImEvent::Commit(_))));
        // A shortcut's key is no text.
        let key = XkbKey {
            pressed: true,
            keyval: 0x63,
            unicode: 0x63,
            state: state::CONTROL,
            ..XkbKey::default()
        };
        assert!(!im.filter_key(&key, &mut events));
    }

    /// Whatever the accent, it is seen while it waits, and is not lost with a
    /// character or an accent it does not go with.
    #[test]
    fn no_accent_is_lost() {
        let Some((mut im, _)) = intl() else { return };
        let key = |keyval, unicode| XkbKey {
            pressed: true,
            keyval,
            unicode,
            ..XkbKey::default()
        };
        let mut began = 0;
        for accent in 0xfe50..=0xfe93 {
            let mut events = Vec::new();
            im.filter_key(&key(accent, 0), &mut events);
            let Some(ImEvent::PreeditChanged { text, .. }) = events.get(1) else {
                continue;
            };
            assert!(!text.is_empty(), "{accent:#x}");
            began += 1;
            let shown = ImEvent::Commit(text.clone());
            im.filter_key(&key(0x26, 0x26), &mut events);
            assert_eq!(
                events[4..],
                [shown, ImEvent::Commit("&".into())],
                "{accent:#x}"
            );
        }
        assert!(began > 20, "{began}");
        // An acute, a grave, and 7.
        let mut events = Vec::new();
        for key in [key(0xfe51, 0), key(0xfe50, 0), key(0x37, 0x37)] {
            assert!(im.filter_key(&key, &mut events));
        }
        let typed: Vec<_> = events
            .iter()
            .filter_map(|e| match e {
                ImEvent::Commit(text) => Some(text.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(typed, ["´", "`", "7"]);
    }

    #[test]
    fn a_locale_with_no_table_is_an_error() {
        if own_table() || ffi::xkbcommon_option().is_none() {
            return;
        }
        for locale in ["", "en\0US", "xx_NOWHERE.nothing"] {
            let e = Compose::from_locale(locale).unwrap_err();
            assert!(e.to_string().contains("no compose table"), "{e}");
        }
    }
}
