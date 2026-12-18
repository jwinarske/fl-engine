// KEYS is derived from Flutter's
// shell/platform/darwin/macos/framework/Source/KeyCodeMap.g.mm, Copyright 2013
// The Flutter Authors. Used under the BSD-3-Clause license in
// LICENSES/LICENSE-flutter.

//! Keys as the framework's key path takes them (`fl_input::xkb`): a key's
//! XKB keycode from the code a Mac gives its place, and what the keyboard
//! layout makes of it, as an XKB keymap would. That path is the Linux
//! embedder's, which fl-input has ported whole, and reads only a keysym, a
//! character and GDK's modifier bits.
//!
//! A key's keysym is the layout's with Shift and Caps Lock and without
//! Option, which types a character of its own on a Mac, so that a shortcut
//! names the same key with it held. Command is the logo key, Option Alt.

use std::ffi::c_void;
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use fl_input::xkb::{physical_key, state, XkbKey};

/// A Mac's key codes and the USB HID usage of the key there.
const KEYS: &[(u16, u64)] = &[
    (0x00, 0x00070004), // keyA
    (0x01, 0x00070016), // keyS
    (0x02, 0x00070007), // keyD
    (0x03, 0x00070009), // keyF
    (0x04, 0x0007000b), // keyH
    (0x05, 0x0007000a), // keyG
    (0x06, 0x0007001d), // keyZ
    (0x07, 0x0007001b), // keyX
    (0x08, 0x00070006), // keyC
    (0x09, 0x00070019), // keyV
    (0x0a, 0x00070064), // intlBackslash
    (0x0b, 0x00070005), // keyB
    (0x0c, 0x00070014), // keyQ
    (0x0d, 0x0007001a), // keyW
    (0x0e, 0x00070008), // keyE
    (0x0f, 0x00070015), // keyR
    (0x10, 0x0007001c), // keyY
    (0x11, 0x00070017), // keyT
    (0x12, 0x0007001e), // digit1
    (0x13, 0x0007001f), // digit2
    (0x14, 0x00070020), // digit3
    (0x15, 0x00070021), // digit4
    (0x16, 0x00070023), // digit6
    (0x17, 0x00070022), // digit5
    (0x18, 0x0007002e), // equal
    (0x19, 0x00070026), // digit9
    (0x1a, 0x00070024), // digit7
    (0x1b, 0x0007002d), // minus
    (0x1c, 0x00070025), // digit8
    (0x1d, 0x00070027), // digit0
    (0x1e, 0x00070030), // bracketRight
    (0x1f, 0x00070012), // keyO
    (0x20, 0x00070018), // keyU
    (0x21, 0x0007002f), // bracketLeft
    (0x22, 0x0007000c), // keyI
    (0x23, 0x00070013), // keyP
    (0x24, 0x00070028), // enter
    (0x25, 0x0007000f), // keyL
    (0x26, 0x0007000d), // keyJ
    (0x27, 0x00070034), // quote
    (0x28, 0x0007000e), // keyK
    (0x29, 0x00070033), // semicolon
    (0x2a, 0x00070031), // backslash
    (0x2b, 0x00070036), // comma
    (0x2c, 0x00070038), // slash
    (0x2d, 0x00070011), // keyN
    (0x2e, 0x00070010), // keyM
    (0x2f, 0x00070037), // period
    (0x30, 0x0007002b), // tab
    (0x31, 0x0007002c), // space
    (0x32, 0x00070035), // backquote
    (0x33, 0x0007002a), // backspace
    (0x35, 0x00070029), // escape
    (0x36, 0x000700e7), // metaRight
    (0x37, 0x000700e3), // metaLeft
    (0x38, 0x000700e1), // shiftLeft
    (0x39, 0x00070039), // capsLock
    (0x3a, 0x000700e2), // altLeft
    (0x3b, 0x000700e0), // controlLeft
    (0x3c, 0x000700e5), // shiftRight
    (0x3d, 0x000700e6), // altRight
    (0x3e, 0x000700e4), // controlRight
    (0x40, 0x0007006c), // f17
    (0x41, 0x00070063), // numpadDecimal
    (0x43, 0x00070055), // numpadMultiply
    (0x45, 0x00070057), // numpadAdd
    (0x47, 0x00070053), // numLock
    (0x48, 0x00070080), // audioVolumeUp
    (0x49, 0x00070081), // audioVolumeDown
    (0x4a, 0x0007007f), // audioVolumeMute
    (0x4b, 0x00070054), // numpadDivide
    (0x4c, 0x00070058), // numpadEnter
    (0x4e, 0x00070056), // numpadSubtract
    (0x4f, 0x0007006d), // f18
    (0x50, 0x0007006e), // f19
    (0x51, 0x00070067), // numpadEqual
    (0x52, 0x00070062), // numpad0
    (0x53, 0x00070059), // numpad1
    (0x54, 0x0007005a), // numpad2
    (0x55, 0x0007005b), // numpad3
    (0x56, 0x0007005c), // numpad4
    (0x57, 0x0007005d), // numpad5
    (0x58, 0x0007005e), // numpad6
    (0x59, 0x0007005f), // numpad7
    (0x5a, 0x0007006f), // f20
    (0x5b, 0x00070060), // numpad8
    (0x5c, 0x00070061), // numpad9
    (0x5d, 0x00070089), // intlYen
    (0x5e, 0x00070087), // intlRo
    (0x5f, 0x00070085), // numpadComma
    (0x60, 0x0007003e), // f5
    (0x61, 0x0007003f), // f6
    (0x62, 0x00070040), // f7
    (0x63, 0x0007003c), // f3
    (0x64, 0x00070041), // f8
    (0x65, 0x00070042), // f9
    (0x66, 0x00070091), // lang2
    (0x67, 0x00070044), // f11
    (0x68, 0x00070090), // lang1
    (0x69, 0x00070068), // f13
    (0x6a, 0x0007006b), // f16
    (0x6b, 0x00070069), // f14
    (0x6d, 0x00070043), // f10
    (0x6e, 0x00070065), // contextMenu
    (0x6f, 0x00070045), // f12
    (0x71, 0x0007006a), // f15
    (0x72, 0x00070049), // insert
    (0x73, 0x0007004a), // home
    (0x74, 0x0007004b), // pageUp
    (0x75, 0x0007004c), // delete
    (0x76, 0x0007003d), // f4
    (0x77, 0x0007004d), // end
    (0x78, 0x0007003b), // f2
    (0x79, 0x0007004e), // pageDown
    (0x7a, 0x0007003a), // f1
    (0x7b, 0x00070050), // arrowLeft
    (0x7c, 0x0007004f), // arrowRight
    (0x7d, 0x00070051), // arrowDown
    (0x7e, 0x00070052), // arrowUp
];

/// `NSEventModifierFlags`, and below them the bits that tell Left from Right
/// (`<IOKit/hidsystem/IOLLEvent.h>`).
pub mod flags {
    pub const CAPS_LOCK: u64 = 1 << 16;
    pub const SHIFT: u64 = 1 << 17;
    pub const CONTROL: u64 = 1 << 18;
    pub const OPTION: u64 = 1 << 19;
    pub const COMMAND: u64 = 1 << 20;
    pub const NUMERIC_PAD: u64 = 1 << 21;
    pub const FUNCTION: u64 = 1 << 23;
}

/// Caps Lock's key code.
pub const CAPS_LOCK_KEY: u16 = 0x39;

/// The modifier keys: their codes, the bit that says each is down, and the
/// flag that says one of its kind is.
const MODIFIERS: [(u16, u64, u64); 8] = [
    (0x38, 0x0002, flags::SHIFT),
    (0x3c, 0x0004, flags::SHIFT),
    (0x3b, 0x0001, flags::CONTROL),
    (0x3e, 0x2000, flags::CONTROL),
    (0x3a, 0x0020, flags::OPTION),
    (0x3d, 0x0040, flags::OPTION),
    (0x37, 0x0008, flags::COMMAND),
    (0x36, 0x0010, flags::COMMAND),
];

/// Whether the modifier key `code` is down by `now`, the flags of the event
/// that says it moved; `None` for a key that is none. Flags with no bit for
/// Left or Right, as a program that makes events may give, are gone by.
pub fn modifier_down(code: u16, now: u64) -> Option<bool> {
    let (_, bit, flag) = MODIFIERS.iter().find(|(c, _, _)| *c == code)?;
    let sides = MODIFIERS
        .iter()
        .filter(|(_, _, f)| f == flag)
        .fold(0, |bits, (_, b, _)| bits | b);
    Some(if now & sides == 0 {
        now & flag != 0
    } else {
        now & bit != 0
    })
}

/// The modifiers and locks `now` says, as GDK reports an event's state.
pub fn gdk_state(now: u64) -> u32 {
    [
        (flags::SHIFT, state::SHIFT),
        (flags::CAPS_LOCK, state::LOCK),
        (flags::CONTROL, state::CONTROL),
        (flags::OPTION, state::MOD1),
        (flags::COMMAND, state::MOD4 | state::SUPER | state::META),
    ]
    .iter()
    .filter(|(flag, _)| now & flag != 0)
    .fold(0, |s, (_, bits)| s | bits)
}

/// The XKB keycode of the key a Mac calls `code`; `None` for one that has
/// none, as Fn.
pub fn keycode(code: u16) -> Option<u16> {
    static TABLE: OnceLock<Vec<(u16, u16)>> = OnceLock::new();
    TABLE
        .get_or_init(|| {
            KEYS.iter()
                .filter_map(|(code, usage)| {
                    let xkb = (9..=255).find(|k| physical_key(*k) == *usage)?;
                    Some((*code, xkb))
                })
                .collect()
        })
        .iter()
        .find(|(c, _)| *c == code)
        .map(|(_, xkb)| *xkb)
}

/// What [`keycode`] makes `keycode` of.
fn code(keycode: u16) -> Option<u16> {
    let usage = physical_key(keycode);
    KEYS.iter().find(|(_, u)| *u == usage).map(|(c, _)| *c)
}

/// The keysym and character of a key that is no layout's, by its code; a
/// character of 0 is none.
fn special(code: u16) -> Option<(u32, u32)> {
    Some(match code {
        0x24 => (0xff0d, 0x0d), // Return
        0x30 => (0xff09, 0x09), // Tab
        0x33 => (0xff08, 0x08), // Backspace
        0x35 => (0xff1b, 0x1b), // Escape
        0x75 => (0xffff, 0x7f), // Delete
        0x73 => (0xff50, 0),    // Home
        0x7b => (0xff51, 0),    // Left
        0x7e => (0xff52, 0),    // Up
        0x7c => (0xff53, 0),    // Right
        0x7d => (0xff54, 0),    // Down
        0x74 => (0xff55, 0),    // Page Up
        0x79 => (0xff56, 0),    // Page Down
        0x77 => (0xff57, 0),    // End
        0x72 => (0xff63, 0),    // Help, where Insert is
        0x6e => (0xff67, 0),    // Menu
        0x47 => (0xff0b, 0),    // Clear
        0x38 => (0xffe1, 0),
        0x3c => (0xffe2, 0),
        0x3b => (0xffe3, 0),
        0x3e => (0xffe4, 0),
        0x39 => (0xffe5, 0),
        0x3a => (0xffe9, 0),
        0x3d => (0xffea, 0),
        0x37 => (0xffeb, 0),
        0x36 => (0xffec, 0),
        0x4c => (0xff8d, 0x0d), // Keypad Enter
        0x43 => (0xffaa, u32::from(b'*')),
        0x45 => (0xffab, u32::from(b'+')),
        0x4e => (0xffad, u32::from(b'-')),
        0x4b => (0xffaf, u32::from(b'/')),
        0x51 => (0xffbd, u32::from(b'=')),
        0x52..=0x59 => (
            0xffb0 + u32::from(code - 0x52),
            u32::from(b'0') + u32::from(code - 0x52),
        ),
        0x5b | 0x5c => (
            0xffb8 + u32::from(code - 0x5b),
            u32::from(b'8') + u32::from(code - 0x5b),
        ),
        _ => {
            const F: [u16; 20] = [
                0x7a, 0x78, 0x63, 0x76, 0x60, 0x61, 0x62, 0x64, 0x65, 0x6d, 0x67, 0x6f, 0x69, 0x6b,
                0x71, 0x6a, 0x40, 0x4f, 0x50, 0x5a,
            ];
            let n = F.iter().position(|f| *f == code)?;
            (0xffbe + n as u32, 0)
        }
    })
}

/// XKB's keysym of a character.
fn keysym(c: u32) -> u32 {
    if (0x20..=0x7e).contains(&c) || (0xa0..=0xff).contains(&c) {
        c
    } else {
        0x0100_0000 | c
    }
}

/// XKB's keysym of a dead key whose accent is `c`, or the accent's own.
fn dead_keysym(c: u32) -> u32 {
    match c {
        0x60 => 0xfe50,         // dead_grave
        0xb4 | 0x27 => 0xfe51,  // dead_acute
        0x5e | 0x2c6 => 0xfe52, // dead_circumflex
        0x7e | 0x2dc => 0xfe53, // dead_tilde
        0xa8 => 0xfe57,         // dead_diaeresis
        _ => keysym(c),
    }
}

/// A keyboard layout: the system's data of one (`uchr`), kept so that a key
/// is looked up on any thread.
#[derive(Clone)]
pub struct Layout(Arc<LayoutData>);

struct LayoutData {
    /// In words, as the data is read by halves and words of it.
    uchr: Vec<u32>,
    keyboard: u32,
}

impl std::fmt::Debug for Layout {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Layout({} bytes)", self.0.uchr.len() * 4)
    }
}

/// The same data, not only the same copy of it.
impl PartialEq for Layout {
    fn eq(&self, other: &Layout) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
            || (self.0.keyboard == other.0.keyboard && self.0.uchr == other.0.uchr)
    }
}

impl Layout {
    /// The layout in use: the keyboard's, or under an input method that has
    /// none the one its keys are read by. Empty if the system gives none, in
    /// which every key is the one its place names on a US keyboard.
    ///
    /// On the main thread, as the system asks.
    pub(crate) fn current() -> Layout {
        // SAFETY: each source is copied, so released here; its data is owned
        // by it and copied before that. The data's length is CFData's own.
        unsafe {
            for copy in [
                TISCopyCurrentKeyboardLayoutInputSource as unsafe extern "C" fn() -> *const c_void,
                TISCopyCurrentASCIICapableKeyboardLayoutInputSource,
            ] {
                let source = copy();
                if source.is_null() {
                    continue;
                }
                let data = TISGetInputSourceProperty(source, kTISPropertyUnicodeKeyLayoutData);
                let uchr = if data.is_null() {
                    Vec::new()
                } else {
                    let len = usize::try_from(CFDataGetLength(data)).unwrap_or(0);
                    let mut words = vec![0u32; len.div_ceil(4)];
                    std::ptr::copy_nonoverlapping(
                        CFDataGetBytePtr(data),
                        words.as_mut_ptr().cast::<u8>(),
                        len,
                    );
                    words
                };
                CFRelease(source);
                if !uchr.is_empty() {
                    return Layout(Arc::new(LayoutData {
                        uchr,
                        keyboard: u32::from(LMGetKbdType()),
                    }));
                }
            }
        }
        Layout(Arc::new(LayoutData {
            uchr: Vec::new(),
            keyboard: 0,
        }))
    }

    /// The character `code` types with Shift if `shift` and Caps Lock if
    /// `caps`, and whether it is a dead key's accent; `None` for none.
    fn translate(&self, code: u16, shift: bool, caps: bool) -> Option<(u32, bool)> {
        if self.0.uchr.is_empty() {
            return None;
        }
        // Carbon's modifiers, shifted down a byte.
        let modifiers = u32::from(shift) << 1 | u32::from(caps) << 2;
        let call = |options: u32, dead: &mut u32| {
            let mut out = [0u16; 4];
            let mut len = 0usize;
            // SAFETY: the layout's data is whole, as the system gave it, and
            // aligned for it; `out` is of the length said, and the rest are
            // writable.
            let status = unsafe {
                UCKeyTranslate(
                    self.0.uchr.as_ptr().cast(),
                    code,
                    KEY_DOWN,
                    modifiers,
                    self.0.keyboard,
                    options,
                    dead,
                    out.len(),
                    &raw mut len,
                    out.as_mut_ptr(),
                )
            };
            let units = out.get(..len).filter(|_| status == 0)?;
            let c = char::decode_utf16(units.iter().copied()).next()?.ok()?;
            (!c.is_control()).then_some(u32::from(c))
        };
        let mut dead = 0;
        if let Some(c) = call(0, &mut dead) {
            return Some((c, false));
        }
        (dead != 0)
            .then(|| call(NO_DEAD_KEYS, &mut 0))
            .flatten()
            .map(|c| (c, true))
    }

    /// A key's keysym at a shift level, or 0: `fl_input::xkb::Keymap`'s
    /// `lookup`.
    pub fn lookup(&self, keycode: u16, group: u8, level: u8) -> u32 {
        let (0, 0 | 1, Some(code)) = (group, level, code(keycode)) else {
            return 0;
        };
        if let Some((sym, _)) = special(code) {
            return if level == 0 { sym } else { 0 };
        }
        self.translate(code, level == 1, false)
            .map_or(0, |(c, dead)| if dead { dead_keysym(c) } else { keysym(c) })
    }

    /// The key `code` moving with the flags `before` in effect; `typed` is
    /// the character the system says it types with them, if it says one.
    /// `None` for a key the framework has no name for.
    pub(crate) fn key(
        &self,
        code: u16,
        pressed: bool,
        before: u64,
        typed: Option<char>,
    ) -> Option<XkbKey> {
        let keycode = keycode(code)?;
        let has = |flag| before & flag != 0;
        let (keyval, unicode) = special(code).unwrap_or_else(|| {
            match self.translate(code, has(flags::SHIFT), has(flags::CAPS_LOCK)) {
                Some((c, true)) => (dead_keysym(c), 0),
                Some((c, false)) => {
                    // Option's own character is what is typed; with Control
                    // or Command nothing is, and the key is the letter.
                    let typed = typed.filter(|_| !has(flags::CONTROL) && !has(flags::COMMAND));
                    (keysym(c), typed.map_or(c, u32::from))
                }
                None => (0, 0),
            }
        });
        Some(XkbKey {
            time: Duration::ZERO,
            pressed,
            keycode,
            keyval,
            unicode,
            state: gdk_state(before),
            group: 0,
        })
    }
}

/// `kUCKeyActionDown`, and `kUCKeyTranslateNoDeadKeysMask`.
const KEY_DOWN: u16 = 0;
const NO_DEAD_KEYS: u32 = 1;

#[link(name = "Carbon", kind = "framework")]
extern "C" {
    static kTISPropertyUnicodeKeyLayoutData: *const c_void;
    fn TISCopyCurrentKeyboardLayoutInputSource() -> *const c_void;
    fn TISCopyCurrentASCIICapableKeyboardLayoutInputSource() -> *const c_void;
    fn TISGetInputSourceProperty(source: *const c_void, key: *const c_void) -> *const c_void;
    fn LMGetKbdType() -> u8;
    fn UCKeyTranslate(
        layout: *const c_void,
        code: u16,
        action: u16,
        modifiers: u32,
        keyboard: u32,
        options: u32,
        dead: *mut u32,
        max: usize,
        len: *mut usize,
        out: *mut u16,
    ) -> i32;
}

#[link(name = "CoreFoundation", kind = "framework")]
extern "C" {
    fn CFDataGetLength(data: *const c_void) -> isize;
    fn CFDataGetBytePtr(data: *const c_void) -> *const u8;
    fn CFRelease(object: *const c_void);
}

#[cfg(test)]
mod tests {
    use fl_input::xkb::keycode_named;

    use super::*;

    #[test]
    fn a_key_is_the_one_in_its_place() {
        for (code, name) in [
            (0x00, "keyA"),
            (0x24, "enter"),
            (0x38, "shiftLeft"),
            (0x36, "metaRight"),
            (0x7b, "arrowLeft"),
            (0x52, "numpad0"),
            (0x0a, "intlBackslash"),
        ] {
            assert_eq!(keycode(code), keycode_named(name), "{name}");
            assert_eq!(keycode(code).and_then(super::code), Some(code), "{name}");
        }
        assert_eq!(keycode(0x3f), None, "Fn");
        // All but what XKB has no key for.
        let missing: Vec<_> = KEYS.iter().filter(|(c, _)| keycode(*c).is_none()).collect();
        assert!(missing.is_empty(), "{missing:x?}");
    }

    #[test]
    fn a_modifier_is_down_by_its_own_side() {
        let both = flags::SHIFT | 0x2 | 0x4;
        assert_eq!(modifier_down(0x38, both), Some(true));
        assert_eq!(
            modifier_down(0x38, flags::SHIFT | 0x4),
            Some(false),
            "Right still is"
        );
        assert_eq!(modifier_down(0x3c, flags::SHIFT | 0x4), Some(true));
        assert_eq!(modifier_down(0x38, 0), Some(false));
        assert_eq!(
            modifier_down(0x37, flags::COMMAND),
            Some(true),
            "no side said"
        );
        assert_eq!(modifier_down(0x00, both), None);
        assert_eq!(
            gdk_state(flags::COMMAND | flags::CAPS_LOCK),
            state::MOD4 | state::SUPER | state::META | state::LOCK
        );
    }

    /// With no layout a key still has its place and, if it is no
    /// character's, its meaning.
    #[test]
    fn an_empty_layout_has_the_keys_that_are_no_layout_s() {
        let layout = Layout(Arc::new(LayoutData {
            uchr: Vec::new(),
            keyboard: 0,
        }));
        assert_eq!(layout.lookup(keycode(0x00).unwrap_or(0), 0, 0), 0);
        let key = layout.key(0x33, true, 0, None).unwrap_or_default();
        assert_eq!((key.keyval, key.unicode), (0xff08, 8));
        assert!(layout.key(0x3f, true, 0, None).is_none());
        let keypad = layout.key(0x5c, true, 0, None).unwrap_or_default();
        assert_eq!((keypad.keyval, keypad.unicode), (0xffb9, u32::from(b'9')));
    }
}
