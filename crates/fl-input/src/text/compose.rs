//! Dead keys and compose sequences, in the place GTK's `GtkIMContextSimple`
//! has under the Linux embedder: what a key is to a sequence is a compose
//! table's to say ([`Sequences`]), which a platform gives.
//!
//! The signals are GTK's, in GTK's order: a sequence begun shows what has
//! been typed of it as the text being composed (a dead key as its accent,
//! the compose key as a middle dot), and one finished takes that away and
//! commits the character. A key outside any sequence types its character,
//! and so does one after dead keys that do not go with it, after their
//! accents: the apostrophe of `us(intl)`, a dead acute, then t.
//! Not ported: GTK's Ctrl+Shift+U hex input.

use super::{typed_character, ImEvent, InputMethod};
use crate::xkb::{state, XkbKey};

/// Keysyms a sequence is shown by.
const MULTI_KEY: u32 = 0xff20;
const DEAD_FIRST: u32 = 0xfe50;
const DEAD_LAST: u32 = 0xfe93;

fn dead(key: &XkbKey) -> bool {
    (DEAD_FIRST..=DEAD_LAST).contains(&key.keyval)
}

/// What the compose key is shown as.
const COMPOSE_KEY: &str = "·";

/// The longest sequence shown: the tables' longest are well under it, and
/// a table read from a file is not trusted to stop.
const MAX_SEQUENCE: usize = 32;

/// What a key was to the sequence in hand.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Fed {
    /// None of its concern, a modifier's: a sequence goes on across it.
    Ignored,
    /// No part of a sequence, with none in hand.
    Nothing,
    /// It began one or went on with it.
    Composing,
    /// It finished one, which types this.
    Composed(Option<String>),
    /// There is no such sequence.
    Canceled,
}

/// A compose table, and where in it the keys so far have come.
pub trait Sequences: Send {
    /// The next key down, by its keysym.
    fn feed(&mut self, keyval: u32) -> Fed;

    /// The sequence in hand is abandoned.
    fn reset(&mut self);
}

/// An input method that composes by a compose table.
#[derive(Debug)]
pub struct Composer<S> {
    table: S,
    /// The sequence in hand as it is shown while composing, and its keys'
    /// count, not all of which show.
    shown: String,
    keys: usize,
    /// They are all dead keys.
    dead: bool,
}

/// The locale the environment names for character handling, which a compose
/// table is of, as libxkbcommon says to find it: `LC_ALL`, `LC_CTYPE`,
/// `LANG`, the first that is set and not empty, or `C`.
pub fn compose_locale() -> String {
    ["LC_ALL", "LC_CTYPE", "LANG"]
        .iter()
        .filter_map(|name| std::env::var(name).ok())
        .find(|v| !v.is_empty())
        .unwrap_or_else(|| "C".to_owned())
}

impl<S: Sequences> Composer<S> {
    pub fn new(table: S) -> Composer<S> {
        Composer {
            table,
            shown: String::new(),
            keys: 0,
            dead: true,
        }
    }

    /// Ends the sequence in hand: nothing is being composed, and the
    /// framework is told so if it was shown anything.
    fn end(&mut self, events: &mut Vec<ImEvent>) {
        let composing = self.keys > 0;
        self.reset();
        if composing {
            events.push(ImEvent::PreeditChanged {
                text: String::new(),
                cursor: 0,
            });
            events.push(ImEvent::PreeditEnd);
        }
    }
}

/// What a dead key is shown as: its accent standing alone, which is
/// Unicode's spacing character for it, by the accent's name, or where there
/// is none its combining mark on a space.
fn accent(keyval: u32) -> Option<&'static str> {
    Some(match keyval.checked_sub(DEAD_FIRST)? {
        0x00 => "`",        // dead_grave
        0x01 => "\u{b4}",   // dead_acute
        0x02 => "^",        // dead_circumflex
        0x03 => "~",        // dead_tilde
        0x04 => "\u{af}",   // dead_macron
        0x05 => "\u{2d8}",  // dead_breve
        0x06 => "\u{2d9}",  // dead_abovedot
        0x07 => "\u{a8}",   // dead_diaeresis
        0x08 => "\u{2da}",  // dead_abovering
        0x09 => "\u{2dd}",  // dead_doubleacute
        0x0a => "\u{2c7}",  // dead_caron
        0x0b => "\u{b8}",   // dead_cedilla
        0x0c => "\u{2db}",  // dead_ogonek
        0x0d => "\u{37a}",  // dead_iota
        0x0e => "\u{309b}", // dead_voiced_sound
        0x0f => "\u{309c}", // dead_semivoiced_sound
        0x10 => " \u{323}", // dead_belowdot
        0x11 => "\u{2c0}",  // dead_hook
        0x12 => " \u{31b}", // dead_horn
        0x13 => " \u{335}", // dead_stroke
        0x14 => "\u{2bc}",  // dead_abovecomma
        0x15 => "\u{2bd}",  // dead_abovereversedcomma
        0x16 => " \u{30f}", // dead_doublegrave
        0x17 => "\u{2f3}",  // dead_belowring
        0x18 => "\u{2cd}",  // dead_belowmacron
        0x19 => " \u{32d}", // dead_belowcircumflex
        0x1a => " \u{330}", // dead_belowtilde
        0x1b => " \u{32e}", // dead_belowbreve
        0x1c => " \u{324}", // dead_belowdiaeresis
        0x1d => " \u{311}", // dead_invertedbreve
        0x1e => " \u{326}", // dead_belowcomma
        0x1f => "\u{a4}",   // dead_currency
        0x3c => "\u{b5}",   // dead_greek
        0x3d => " \u{654}", // dead_hamza
        0x40 => "_",        // dead_lowline
        0x41 => "\u{2c8}",  // dead_aboveverticalline
        0x42 => "\u{2cc}",  // dead_belowverticalline
        0x43 => " \u{338}", // dead_longsolidusoverlay
        _ => return None,
    })
}

/// Puts what a key of a sequence is shown as on `text`, much as GTK does
/// (`gtk_im_context_simple_get_preedit_string`): the compose key as a middle
/// dot, a dead key as its accent, anything else as its character.
fn show(text: &mut String, keyval: u32, unicode: u32) {
    if keyval == MULTI_KEY {
        text.push_str(COMPOSE_KEY);
    } else if let Some(accent) = accent(keyval) {
        text.push_str(accent);
    } else {
        text.extend(char::from_u32(unicode).filter(|c| *c != '\0'));
    }
}

impl<S: Sequences> InputMethod for Composer<S> {
    fn filter_key(&mut self, key: &XkbKey, events: &mut Vec<ImEvent>) -> bool {
        // A release is no part of a sequence, and neither is a shortcut's
        // key: Control and Alt are GTK's modifiers that type no text.
        if !key.pressed || key.state & (state::CONTROL | state::MOD1) != 0 {
            return false;
        }
        match self.table.feed(key.keyval) {
            Fed::Ignored => false,
            Fed::Composing => {
                if self.keys >= MAX_SEQUENCE {
                    self.end(events);
                    return true;
                }
                if self.keys == 0 {
                    events.push(ImEvent::PreeditStart);
                }
                // The compose key shows until there is another.
                if self.keys == 1 && self.shown == COMPOSE_KEY {
                    self.shown.clear();
                }
                self.keys += 1;
                self.dead &= dead(key);
                show(&mut self.shown, key.keyval, key.unicode);
                events.push(ImEvent::PreeditChanged {
                    text: self.shown.clone(),
                    cursor: self.shown.encode_utf16().count(),
                });
                true
            }
            Fed::Composed(text) => {
                self.end(events);
                events.extend(text.map(ImEvent::Commit));
                true
            }
            Fed::Canceled => {
                // Accents are typed as they are, if a character or another
                // accent ended them, which then is as with none in hand.
                // Anything else is dropped, and the key with it.
                let accents = std::mem::take(&mut self.shown);
                let typed = self.keys > 0 && self.dead;
                self.end(events);
                if typed && (dead(key) || typed_character(key).is_some()) {
                    if !accents.is_empty() {
                        events.push(ImEvent::Commit(accents));
                    }
                    self.filter_key(key, events);
                }
                true
            }
            Fed::Nothing => match typed_character(key) {
                Some(c) => {
                    events.push(ImEvent::Commit(c.to_string()));
                    true
                }
                None => false,
            },
        }
    }

    fn reset(&mut self) {
        self.table.reset();
        self.shown.clear();
        self.keys = 0;
        self.dead = true;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A table that never stops: what a file's may be.
    struct Endless;

    impl Sequences for Endless {
        fn feed(&mut self, _: u32) -> Fed {
            Fed::Composing
        }
        fn reset(&mut self) {}
    }

    #[test]
    fn a_sequence_is_shown_by_its_keys() {
        let shown = |keyval, unicode| {
            let mut text = String::new();
            show(&mut text, keyval, unicode);
            text
        };
        assert_eq!(shown(MULTI_KEY, 0), "·");
        assert_eq!(shown(0xfe50, 0), "`");
        assert_eq!(shown(0xfe57, 0), "¨");
        assert_eq!(shown(0xfe60, 0), " \u{323}", "dead_belowdot");
        assert_eq!(shown(0x61, 0x61), "a");
        assert_eq!(shown(0xffe1, 0), "", "Shift_L has no character");
    }

    #[test]
    fn a_sequence_with_no_end_is_given_up() {
        let mut im = Composer::new(Endless);
        let key = XkbKey {
            pressed: true,
            keyval: 0x61,
            unicode: 0x61,
            ..XkbKey::default()
        };
        let mut events = Vec::new();
        for _ in 0..=MAX_SEQUENCE {
            events.clear();
            assert!(im.filter_key(&key, &mut events));
        }
        assert_eq!(events.last(), Some(&ImEvent::PreeditEnd));
        assert!(im.shown.is_empty());
    }
}
