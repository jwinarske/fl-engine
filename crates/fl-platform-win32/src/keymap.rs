//! Keys as the framework's key path takes them (`fl_input::xkb`): a key's
//! XKB keycode, the evdev code plus 8, from the scan code Windows gives
//! it, and what the Windows layout makes of it, as an XKB keymap would.
//!
//! The framework is told keys as the Linux embedder tells them, which
//! `fl_input` has ported whole: that path reads only a keysym, a character
//! and GDK's modifier bits, which a Windows layout answers as well. So a
//! shortcut names the same logical key here as on Linux, and text input,
//! which is offered the keys the framework did not handle, is the same.
//!
//! A key's character is the layout's (`ToUnicodeEx`), with Control and Alt
//! left out, as an XKB keymap leaves them out of a keysym; AltGr, which a
//! Windows layout sees as Control and Alt, is a level of its own, as XKB's
//! `ISO_Level3_Shift` is, and no Control or Alt. A dead key gives its
//! keysym and types nothing: what it would combine with is typed alone.

use std::time::Duration;

use fl_input::xkb::{state, Keymap, XkbKey};

/// The evdev code of a key, and its set-1 scan code, extended or not
/// (with the `0xE0` prefix), for the keys whose evdev code is not their
/// scan code: the extended keys, and those past where the two part.
const SCAN_TO_EVDEV: &[(u16, bool, u16)] = &[
    // Not extended.
    (0x54, false, 99),  // SysRq: Alt and Print Screen.
    (0x56, false, 86),  // The key between Left Shift and Z (102ND).
    (0x57, false, 87),  // F11.
    (0x58, false, 88),  // F12.
    (0x64, false, 183), // F13 ...
    (0x65, false, 184),
    (0x66, false, 185),
    (0x67, false, 186),
    (0x68, false, 187),
    (0x69, false, 188),
    (0x6a, false, 189),
    (0x6b, false, 190),
    (0x6c, false, 191),
    (0x6d, false, 192),
    (0x6e, false, 193),
    (0x76, false, 194), // ... F24.
    (0x70, false, 93),  // Katakana/Hiragana.
    (0x73, false, 89),  // Ro.
    (0x79, false, 92),  // Henkan.
    (0x7b, false, 94),  // Muhenkan.
    (0x7d, false, 124), // Yen.
    (0x7e, false, 121), // Keypad comma.
    // Pause, which Windows gives as 0x45 without the prefix it gives Num
    // Lock, the other way round from the scan codes.
    (0x45, false, 119),
    // Extended.
    (0x1c, true, 96),  // Keypad Enter.
    (0x1d, true, 97),  // Right Control.
    (0x35, true, 98),  // Keypad /.
    (0x37, true, 99),  // Print Screen.
    (0x38, true, 100), // Right Alt.
    (0x45, true, 69),  // Num Lock.
    (0x46, true, 119), // Control and Pause: Break.
    (0x47, true, 102), // Home.
    (0x48, true, 103), // Up.
    (0x49, true, 104), // Page Up.
    (0x4b, true, 105), // Left.
    (0x4d, true, 106), // Right.
    (0x4f, true, 107), // End.
    (0x50, true, 108), // Down.
    (0x51, true, 109), // Page Down.
    (0x52, true, 110), // Insert.
    (0x53, true, 111), // Delete.
    (0x5b, true, 125), // Left Windows.
    (0x5c, true, 126), // Right Windows.
    (0x5d, true, 127), // Menu.
];

/// What evdev codes are past, as an XKB keycode is: `KEY_A` is 30, its
/// keycode 38.
const EVDEV_OFFSET: u16 = 8;

/// The XKB keycode of the key Windows gave `scan`, `extended` or not, or
/// `None` for one no evdev code is had for.
pub fn keycode(scan: u16, extended: bool) -> Option<u16> {
    let evdev = SCAN_TO_EVDEV
        .iter()
        .find(|(s, e, _)| *s == scan && *e == extended)
        .map(|(_, _, evdev)| *evdev)
        // Below where they part, and not extended, a set-1 scan code is
        // the key's evdev code: Escape 1, A 30, Keypad . 83.
        .or_else(|| (!extended && (1..=0x53).contains(&scan)).then_some(scan))?;
    Some(evdev + EVDEV_OFFSET)
}

/// The scan code of an XKB keycode, and whether it is extended: what
/// [`keycode`] makes it of. Pause is said by its own scan code.
fn scan(keycode: u16) -> Option<(u16, bool)> {
    let evdev = keycode.checked_sub(EVDEV_OFFSET)?;
    SCAN_TO_EVDEV
        .iter()
        .find(|(_, _, e)| *e == evdev)
        .map(|(scan, extended, _)| (*scan, *extended))
        .or_else(|| (1..=0x53).contains(&evdev).then_some((evdev, false)))
}

/// The modifier keys, Left and Right, by their scan codes, and their
/// virtual keys: what [`Modifiers`] says of.
const MODIFIERS: [(u16, bool, u8); 8] = [
    (0x2a, false, vk::LSHIFT),
    (0x36, false, vk::RSHIFT),
    (0x1d, false, vk::LCONTROL),
    (0x1d, true, vk::RCONTROL),
    (0x38, false, vk::LMENU),
    (0x38, true, vk::RMENU),
    (0x5b, true, vk::LWIN),
    (0x5c, true, vk::RWIN),
];

/// Which modifier keys Windows has down as a key message is handled, as
/// its own state says: Shift, Control, Alt and Windows, Left and Right.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Modifiers(u8);

impl Modifiers {
    /// What the window's thread's key state says now
    /// (`GetKeyState`). On the window's thread.
    pub(crate) fn now() -> Modifiers {
        let mut bits = 0;
        for (i, (_, _, vk)) in MODIFIERS.iter().enumerate() {
            // SAFETY: a plain call.
            if unsafe { GetKeyState(i32::from(*vk)) } < 0 {
                bits |= 1 << i;
            }
        }
        Modifiers(bits)
    }

    /// Whether the modifier `keycode` is is down; `None` for a key that is
    /// none.
    pub fn down(self, keycode: u16) -> Option<bool> {
        MODIFIERS
            .iter()
            .position(|(scan, extended, _)| self::keycode(*scan, *extended) == Some(keycode))
            .map(|i| self.0 & (1 << i) != 0)
    }
}

/// Locks a keyboard has on or off: Caps, Num and Scroll Lock.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Locks {
    pub caps: bool,
    pub num: bool,
    pub scroll: bool,
}

/// A Windows keyboard layout as an XKB keymap ([`Keymap`]): the keys down
/// and the locks on, which it keeps from the keys it is given, and what
/// the layout makes of a key in them.
///
/// Its layout is a window's, which says when it changes
/// ([`crate::Event::Focused`], [`crate::Event::LayoutChanged`]).
#[derive(Debug)]
pub struct Win32Keymap {
    layout: isize,
    altgr: bool,
    locks: Locks,
    /// XKB keycodes of the keys down, in the order they went down.
    held: Vec<u16>,
}

/// Virtual keys the layout's state is said in.
mod vk {
    pub const BACK: u8 = 0x08;
    pub const TAB: u8 = 0x09;
    pub const CLEAR: u8 = 0x0c;
    pub const RETURN: u8 = 0x0d;
    pub const SHIFT: u8 = 0x10;
    pub const CONTROL: u8 = 0x11;
    pub const MENU: u8 = 0x12;
    pub const PAUSE: u8 = 0x13;
    pub const CAPITAL: u8 = 0x14;
    pub const ESCAPE: u8 = 0x1b;
    pub const PRIOR: u8 = 0x21;
    pub const NEXT: u8 = 0x22;
    pub const END: u8 = 0x23;
    pub const HOME: u8 = 0x24;
    pub const LEFT: u8 = 0x25;
    pub const UP: u8 = 0x26;
    pub const RIGHT: u8 = 0x27;
    pub const DOWN: u8 = 0x28;
    pub const SNAPSHOT: u8 = 0x2c;
    pub const INSERT: u8 = 0x2d;
    pub const DELETE: u8 = 0x2e;
    pub const LWIN: u8 = 0x5b;
    pub const RWIN: u8 = 0x5c;
    pub const APPS: u8 = 0x5d;
    pub const NUMPAD0: u8 = 0x60;
    pub const DECIMAL: u8 = 0x6e;
    pub const F1: u8 = 0x70;
    pub const F24: u8 = 0x87;
    pub const NUMLOCK: u8 = 0x90;
    pub const SCROLL: u8 = 0x91;
    pub const LSHIFT: u8 = 0xa0;
    pub const RSHIFT: u8 = 0xa1;
    pub const LCONTROL: u8 = 0xa2;
    pub const RCONTROL: u8 = 0xa3;
    pub const LMENU: u8 = 0xa4;
    pub const RMENU: u8 = 0xa5;
}

/// The keypad's keys, by evdev code: the keysym with Num Lock on, and off.
const KEYPAD: &[(u16, u32, u32)] = &[
    (71, 0xffb7, 0xff95), // 7, Home.
    (72, 0xffb8, 0xff97), // 8, Up.
    (73, 0xffb9, 0xff9a), // 9, Page Up.
    (75, 0xffb4, 0xff96), // 4, Left.
    (76, 0xffb5, 0xff9d), // 5, Begin.
    (77, 0xffb6, 0xff98), // 6, Right.
    (79, 0xffb1, 0xff9c), // 1, End.
    (80, 0xffb2, 0xff99), // 2, Down.
    (81, 0xffb3, 0xff9b), // 3, Page Down.
    (82, 0xffb0, 0xff9e), // 0, Insert.
    (83, 0xffae, 0xff9f), // ., Delete.
];

/// The keypad's operators, by evdev code, and what they type.
const KEYPAD_OPERATORS: &[(u16, u32, u32)] = &[
    (55, 0xffaa, '*' as u32),
    (74, 0xffad, '-' as u32),
    (78, 0xffab, '+' as u32),
    (96, 0xff8d, '\r' as u32),
    (98, 0xffaf, '/' as u32),
];

/// GDK's Mod5, which XKB's `ISO_Level3_Shift` sets: AltGr held.
const MOD5: u32 = 1 << 7;
/// `ISO_Level3_Shift`.
const LEVEL3_SHIFT: u32 = 0xfe03;
/// `ISO_Left_Tab`: what Tab is with Shift, on XKB.
const LEFT_TAB: u32 = 0xfe20;

impl Win32Keymap {
    /// The keymap of `layout`, an `HKL`, with no key down and `locks` on.
    pub fn new(layout: isize, locks: Locks) -> Win32Keymap {
        Win32Keymap {
            layout,
            altgr: has_altgr(layout),
            locks,
            held: Vec::new(),
        }
    }

    /// Whether its layout has AltGr: Right Alt is AltGr, and the Left
    /// Control Windows sends with it is not a key.
    pub fn has_altgr(&self) -> bool {
        self.altgr
    }

    /// The layout is now `layout`.
    pub fn set_layout(&mut self, layout: isize) {
        if layout != self.layout {
            self.layout = layout;
            self.altgr = has_altgr(layout);
        }
    }

    /// The window has the keyboard again: whatever was down when it lost it
    /// is not known to be, and the locks are `locks`.
    pub fn focused(&mut self, locks: Locks) {
        self.held.clear();
        self.locks = locks;
    }

    /// The XKB keycodes of the keys down: what a window that loses the
    /// keyboard is to be told came up.
    pub fn held(&self) -> Vec<u16> {
        self.held.clone()
    }

    /// The modifier keys held here that `modifiers`, Windows' state as
    /// `keycode` moved, says are up: their releases went to something else,
    /// a menu's loop or another desktop, and are to be told.
    ///
    /// Not `keycode` itself, nor Shift while a keypad key moves: with Num
    /// Lock on, Windows lifts Shift in its state for one, which is still
    /// held.
    pub fn released(&self, modifiers: Modifiers, keycode: u16) -> Vec<u16> {
        let keypad = KEYPAD
            .iter()
            .any(|(evdev, _, _)| keycode == evdev + EVDEV_OFFSET);
        let shift = |k: u16| {
            [(0x2a, false), (0x36, false)]
                .iter()
                .any(|(s, e)| self::keycode(*s, *e) == Some(k))
        };
        self.held
            .iter()
            .copied()
            .filter(|k| *k != keycode && !(keypad && shift(*k)))
            .filter(|k| modifiers.down(*k) == Some(false))
            .collect()
    }

    /// The locks are `locks`, as Windows has them: what a lock key's press
    /// did, or what changed them without one.
    pub fn set_locks(&mut self, locks: Locks) {
        self.locks = locks;
    }

    /// The modifiers and locks in effect, as GDK reports an event's state:
    /// the logo key as Mod4, Super and Meta, as an XKB keymap's.
    pub fn state(&self) -> u32 {
        let mut s = 0;
        if self.down(vk::LSHIFT) || self.down(vk::RSHIFT) {
            s |= state::SHIFT;
        }
        if self.down(vk::LCONTROL) || self.down(vk::RCONTROL) {
            s |= state::CONTROL;
        }
        if self.down(vk::LMENU) || (self.down(vk::RMENU) && !self.altgr) {
            s |= state::MOD1;
        }
        if self.altgr_held() {
            s |= MOD5;
        }
        if self.down(vk::LWIN) || self.down(vk::RWIN) {
            s |= state::MOD4 | state::SUPER | state::META;
        }
        if self.locks.caps {
            s |= state::LOCK;
        }
        if self.locks.num {
            s |= state::MOD2;
        }
        s
    }

    fn altgr_held(&self) -> bool {
        self.altgr && self.down(vk::RMENU)
    }

    /// Whether the key `vk` names is down.
    fn down(&self, vk: u8) -> bool {
        self.held.iter().any(|k| self.vk(*k) == Some(vk))
    }

    /// The virtual key of `keycode` on the layout, Left and Right told
    /// apart, and the keypad's as its keys are, not as Num Lock makes them.
    fn vk(&self, keycode: u16) -> Option<u8> {
        match keycode.checked_sub(EVDEV_OFFSET)? {
            69 => return Some(vk::NUMLOCK),
            119 => return Some(vk::PAUSE),
            _ => {}
        }
        let (scan, extended) = scan(keycode)?;
        let code = u32::from(scan) | if extended { 0xe000 } else { 0 };
        // SAFETY: plain values; a layout Windows does not have gives 0.
        let vk = unsafe { MapVirtualKeyExW(code, MAPVK_VSC_TO_VK_EX, self.layout) };
        u8::try_from(vk).ok().filter(|vk| *vk != 0)
    }

    /// What `keycode` is with Shift if `shift`, with AltGr if `altgr`,
    /// and with the locks on: its keysym, and its character or 0.
    fn resolve(&self, keycode: u16, shift: bool, altgr: bool) -> (u32, u32) {
        let evdev = keycode.saturating_sub(EVDEV_OFFSET);
        if let Some((_, on, off)) = KEYPAD.iter().find(|(e, _, _)| *e == evdev) {
            // With Num Lock on and Shift held the keys are the others, as
            // Windows makes them.
            if self.locks.num && !shift {
                let vk = if *on == 0xffae {
                    vk::DECIMAL
                } else {
                    vk::NUMPAD0 + (*on - 0xffb0) as u8
                };
                let c = self.translate(vk, keycode, false, false);
                return (*on, c.map_or(0, |(c, _)| c));
            }
            return (*off, 0);
        }
        if let Some((_, sym, c)) = KEYPAD_OPERATORS.iter().find(|(e, _, _)| *e == evdev) {
            return (*sym, *c);
        }
        let Some(vk) = self.vk(keycode) else {
            return (0, 0);
        };
        if let Some(sym) = special(vk) {
            let sym = match vk {
                vk::TAB if shift => LEFT_TAB,
                vk::RMENU if self.altgr => LEVEL3_SHIFT,
                _ => sym,
            };
            // What XKB's `keysym_to_utf32` gives these.
            let c = match vk {
                vk::BACK => 0x08,
                vk::TAB => 0x09,
                vk::RETURN => 0x0d,
                vk::ESCAPE => 0x1b,
                vk::DELETE => 0x7f,
                _ => 0,
            };
            return (sym, c);
        }
        match self.translate(vk, keycode, shift, altgr) {
            Some((c, false)) => (keysym(c), c),
            // A dead key: its keysym, XKB's, and nothing typed.
            Some((c, true)) => (dead_keysym(c), 0),
            None => (0, 0),
        }
    }

    /// The character the layout gives `vk` with Shift if `shift`, AltGr if
    /// `altgr`, and Caps Lock as it is, and whether the key is dead; `None`
    /// for none. Windows' own state of a dead key is not touched.
    fn translate(&self, vk: u8, keycode: u16, shift: bool, altgr: bool) -> Option<(u32, bool)> {
        let mut keys = [0u8; 256];
        if shift {
            keys[usize::from(vk::SHIFT)] = 0x80;
            keys[usize::from(vk::LSHIFT)] = 0x80;
        }
        if altgr {
            for k in [vk::CONTROL, vk::LCONTROL, vk::MENU, vk::RMENU] {
                keys[usize::from(k)] = 0x80;
            }
        }
        if self.locks.caps {
            keys[usize::from(vk::CAPITAL)] = 0x01;
        }
        if self.locks.num {
            keys[usize::from(vk::NUMLOCK)] = 0x01;
        }
        let scan = scan(keycode).map_or(0, |(s, _)| u32::from(s));
        let mut out = [0u16; 8];
        // SAFETY: `keys` is the 256 bytes the call reads and `out` the
        // length said; flag 4 leaves the kernel's dead-key state as it is
        // (Windows 10, 1607 and after).
        let n = unsafe {
            ToUnicodeEx(
                u32::from(vk),
                scan,
                keys.as_ptr(),
                out.as_mut_ptr(),
                out.len() as i32,
                4,
                self.layout,
            )
        };
        let dead = n < 0;
        let units = &out[..usize::try_from(n.unsigned_abs())
            .unwrap_or(0)
            .min(out.len())];
        let c = char::decode_utf16(units.iter().copied())
            .next()?
            .ok()
            .filter(|c| !c.is_control())?;
        Some((u32::from(c), dead))
    }
}

impl Keymap for Win32Keymap {
    fn key(&mut self, time: Duration, keycode: u16, pressed: bool) -> XkbKey {
        // GDK's state is the one the key was moved in: read first.
        let state = self.state();
        let (keyval, unicode) = self.resolve(keycode, state & state::SHIFT != 0, self.altgr_held());
        let was_down = self.held.contains(&keycode);
        if pressed && !was_down {
            match self.vk(keycode) {
                Some(vk::CAPITAL) => self.locks.caps = !self.locks.caps,
                Some(vk::NUMLOCK) => self.locks.num = !self.locks.num,
                Some(vk::SCROLL) => self.locks.scroll = !self.locks.scroll,
                _ => {}
            }
            self.held.push(keycode);
        } else if !pressed {
            self.held.retain(|k| *k != keycode);
        }
        XkbKey {
            time,
            pressed,
            keycode,
            keyval,
            unicode,
            state,
            group: 0,
        }
    }

    fn lookup(&self, keycode: u16, group: u8, level: u8) -> u32 {
        if group != 0 || level > 3 {
            return 0;
        }
        let Some(vk) = self.vk(keycode) else {
            return 0;
        };
        if let Some(sym) = special(vk) {
            return if level == 0 { sym } else { 0 };
        }
        if level >= 2 && !self.altgr {
            return 0;
        }
        // The layout's level, with no lock: Caps Lock is a state, not a
        // level.
        let unlocked = Win32Keymap {
            locks: Locks::default(),
            held: Vec::new(),
            ..*self
        };
        unlocked
            .translate(vk, keycode, level % 2 == 1, level >= 2)
            .map_or(0, |(c, dead)| if dead { dead_keysym(c) } else { keysym(c) })
    }
}

/// A keysym for a character, as XKB has them: itself for Latin-1, in the
/// Unicode range of keysyms otherwise.
fn keysym(c: u32) -> u32 {
    if (0x20..=0x7e).contains(&c) || (0xa0..=0xff).contains(&c) {
        c
    } else {
        0x0100_0000 | c
    }
}

/// XKB's keysym for a dead key whose character is `c`, as a Windows
/// layout gives a dead key: its spacing accent, or the ASCII one a US
/// International layout uses; `keysym(c)` for one XKB names no dead key
/// for.
fn dead_keysym(c: u32) -> u32 {
    match c {
        0x60 => 0xfe50,         // dead_grave
        0xb4 | 0x27 => 0xfe51,  // dead_acute
        0x5e | 0x2c6 => 0xfe52, // dead_circumflex
        0x7e | 0x2dc => 0xfe53, // dead_tilde
        0xaf => 0xfe54,         // dead_macron
        0x2d8 => 0xfe55,        // dead_breve
        0x2d9 => 0xfe56,        // dead_abovedot
        0xa8 | 0x22 => 0xfe57,  // dead_diaeresis
        0x2da | 0xb0 => 0xfe58, // dead_abovering
        0x2dd => 0xfe59,        // dead_doubleacute
        0x2c7 => 0xfe5a,        // dead_caron
        0xb8 => 0xfe5b,         // dead_cedilla
        0x2db => 0xfe5c,        // dead_ogonek
        _ => keysym(c),
    }
}

/// The keysym of a key that is no character's.
fn special(vk: u8) -> Option<u32> {
    Some(match vk {
        vk::BACK => 0xff08,
        vk::TAB => 0xff09,
        vk::CLEAR => 0xff0b,
        vk::RETURN => 0xff0d,
        vk::PAUSE => 0xff13,
        vk::CAPITAL => 0xffe5,
        vk::ESCAPE => 0xff1b,
        vk::PRIOR => 0xff55,
        vk::NEXT => 0xff56,
        vk::END => 0xff57,
        vk::HOME => 0xff50,
        vk::LEFT => 0xff51,
        vk::UP => 0xff52,
        vk::RIGHT => 0xff53,
        vk::DOWN => 0xff54,
        vk::SNAPSHOT => 0xff61,
        vk::INSERT => 0xff63,
        vk::DELETE => 0xffff,
        vk::LWIN => 0xffeb,
        vk::RWIN => 0xffec,
        vk::APPS => 0xff67,
        vk::F1..=vk::F24 => 0xffbe + u32::from(vk - vk::F1),
        vk::NUMLOCK => 0xff7f,
        vk::SCROLL => 0xff14,
        vk::LSHIFT => 0xffe1,
        vk::RSHIFT => 0xffe2,
        vk::LCONTROL => 0xffe3,
        vk::RCONTROL => 0xffe4,
        vk::LMENU => 0xffe9,
        vk::RMENU => 0xffea,
        _ => return None,
    })
}

/// Whether `layout` has an AltGr: some key types a character with Control
/// and Alt held, which is how a Windows layout says AltGr.
pub(crate) fn has_altgr(layout: isize) -> bool {
    let probe = Win32Keymap {
        layout,
        altgr: false,
        locks: Locks::default(),
        held: Vec::new(),
    };
    // The keys of the main block: the digits' row to the last letter's.
    (0x02u16..=0x35).any(|scan| {
        let keycode = scan + EVDEV_OFFSET;
        probe.vk(keycode).is_some_and(|vk| {
            special(vk).is_none() && probe.translate(vk, keycode, false, true).is_some()
        })
    })
}

/// `MapVirtualKeyExW`'s scan code to a virtual key, Left and Right told
/// apart.
const MAPVK_VSC_TO_VK_EX: u32 = 3;

#[link(name = "user32")]
extern "system" {
    fn GetKeyState(vk: i32) -> i16;
    fn MapVirtualKeyExW(code: u32, map_type: u32, layout: isize) -> u32;
    fn ToUnicodeEx(
        vk: u32,
        scan: u32,
        keys: *const u8,
        out: *mut u16,
        len: i32,
        flags: u32,
        layout: isize,
    ) -> i32;
}

#[cfg(test)]
mod tests {
    use fl_input::xkb::{keycode_named, physical_key, Keys};
    use fl_input::KeyEventType;

    use super::*;

    #[allow(clippy::expect_used)]
    fn code(name: &str) -> u16 {
        keycode_named(name).expect("a key Flutter names")
    }

    fn press(map: &mut Win32Keymap, name: &str, pressed: bool) -> XkbKey {
        map.key(Duration::ZERO, code(name), pressed)
    }

    /// A layout this session has, by its language id, if it has it: the
    /// tests load none, which would change what the user has.
    fn layout(language: u16) -> Option<isize> {
        let mut list = [0isize; 64];
        // SAFETY: `list` holds the length said.
        let n = unsafe { GetKeyboardLayoutList(list.len() as i32, list.as_mut_ptr()) };
        list[..usize::try_from(n).unwrap_or(0)]
            .iter()
            .copied()
            .find(|hkl| (*hkl as usize & 0xffff) as u16 == language)
    }

    #[link(name = "user32")]
    extern "system" {
        fn GetKeyboardLayoutList(n: i32, list: *mut isize) -> i32;
    }

    /// A dead key is XKB's dead keysym, not its character's, so its
    /// logical key is what the Linux embedder gives it.
    #[test]
    fn dead_keys_are_xkbs() {
        assert_eq!(dead_keysym('^' as u32), 0xfe52);
        assert_eq!(dead_keysym(0xb4), 0xfe51);
        assert_eq!(dead_keysym(0xa8), 0xfe57);
        assert_eq!(dead_keysym('a' as u32), 0x61);
    }

    /// The scan codes Windows gives are the keys Flutter names, through
    /// the evdev codes the key path's tables are in.
    #[test]
    fn scan_codes_are_the_keys_flutter_names() {
        for (scan, extended, name) in [
            (0x01, false, "escape"),
            (0x1e, false, "keyA"),
            (0x2a, false, "shiftLeft"),
            (0x36, false, "shiftRight"),
            (0x1d, false, "controlLeft"),
            (0x1d, true, "controlRight"),
            (0x38, false, "altLeft"),
            (0x38, true, "altRight"),
            (0x5b, true, "metaLeft"),
            (0x1c, false, "enter"),
            (0x1c, true, "numpadEnter"),
            (0x48, true, "arrowUp"),
            (0x48, false, "numpad8"),
            (0x53, true, "delete"),
            (0x53, false, "numpadDecimal"),
            (0x45, true, "numLock"),
            (0x45, false, "pause"),
            (0x3a, false, "capsLock"),
            (0x56, false, "intlBackslash"),
            (0x57, false, "f11"),
            (0x58, false, "f12"),
            (0x64, false, "f13"),
        ] {
            assert_eq!(keycode(scan, extended), keycode_named(name), "{name}");
        }
        assert_eq!(keycode(0x7f, true), None);
        // Round trip, Pause by its own code.
        for k in 9..=135 {
            if let Some((s, e)) = scan(k) {
                assert_eq!(keycode(s, e), Some(k), "{k}");
            }
        }
        assert_eq!(physical_key(code("keyA")), 0x0007_0004);
    }

    /// On the US layout a key is resolved in the state before it, as an
    /// XKB keymap resolves it, and its character is the layout's.
    #[test]
    fn a_key_is_resolved_in_the_state_before_it() {
        let Some(us) = layout(0x0409) else {
            eprintln!("no US layout in this session: skipped");
            return;
        };
        let mut map = Win32Keymap::new(us, Locks::default());
        let shift = press(&mut map, "shiftLeft", true);
        assert_eq!((shift.keyval, shift.state, shift.unicode), (0xffe1, 0, 0));
        let a = press(&mut map, "keyA", true);
        assert_eq!((a.keyval, a.state, a.unicode), (0x41, state::SHIFT, 0x41));
        press(&mut map, "keyA", false);
        let up = press(&mut map, "shiftLeft", false);
        assert_eq!(up.state, state::SHIFT);
        let a = press(&mut map, "keyA", true);
        assert_eq!((a.keyval, a.state, a.unicode), (0x61, 0, 0x61));
        press(&mut map, "keyA", false);
        // Control is no level: its key is the letter's, as on XKB.
        press(&mut map, "controlLeft", true);
        let c = press(&mut map, "keyC", true);
        assert_eq!((c.keyval, c.state, c.unicode), (0x63, state::CONTROL, 0x63));
        press(&mut map, "keyC", false);
        press(&mut map, "controlLeft", false);
        let one = press(&mut map, "digit1", true);
        assert_eq!((one.keyval, one.unicode), (0x31, 0x31));
        press(&mut map, "digit1", false);
        let enter = press(&mut map, "enter", true);
        assert_eq!((enter.keyval, enter.unicode), (0xff0d, 0x0d));
        press(&mut map, "enter", false);
        let meta = press(&mut map, "metaLeft", true);
        assert_eq!(meta.keyval, 0xffeb);
        let x = press(&mut map, "keyX", true);
        assert_eq!(x.state, state::MOD4 | state::SUPER | state::META);
    }

    #[test]
    fn locks_show_in_the_state_from_the_event_after() {
        let Some(us) = layout(0x0409) else {
            eprintln!("no US layout in this session: skipped");
            return;
        };
        let mut map = Win32Keymap::new(us, Locks::default());
        assert_eq!(press(&mut map, "capsLock", true).state, 0);
        assert_eq!(press(&mut map, "capsLock", false).state, state::LOCK);
        let a = press(&mut map, "keyA", true);
        assert_eq!((a.keyval, a.state, a.unicode), (0x41, state::LOCK, 0x41));
        press(&mut map, "keyA", false);
        // Windows turns a lock off as it is pressed.
        press(&mut map, "capsLock", true);
        press(&mut map, "capsLock", false);
        assert_eq!(press(&mut map, "keyA", true).state, 0);
        press(&mut map, "keyA", false);

        let home = press(&mut map, "numpad7", true);
        assert_eq!((home.keyval, home.unicode), (0xff95, 0));
        press(&mut map, "numpad7", false);
        press(&mut map, "numLock", true);
        press(&mut map, "numLock", false);
        let one = press(&mut map, "numpad1", true);
        assert_eq!(
            (one.keyval, one.state, one.unicode),
            (0xffb1, state::MOD2, 0x31)
        );
        press(&mut map, "numpad1", false);
        press(&mut map, "numpadEnter", false);
        let dot = press(&mut map, "numpadDecimal", true);
        assert_eq!((dot.keyval, dot.unicode), (0xffae, 0x2e));
        let enter = press(&mut map, "numpadEnter", true);
        assert_eq!((enter.keyval, enter.unicode), (0xff8d, 0x0d));
    }

    /// A modifier held here that Windows says is up is one whose release
    /// went elsewhere; one Windows says is down, or a key that is no
    /// modifier, is not.
    #[test]
    fn modifiers_released_elsewhere_are_found() {
        let mut map = Win32Keymap::new(0, Locks::default());
        press(&mut map, "altLeft", true);
        press(&mut map, "shiftLeft", true);
        press(&mut map, "space", true);
        let shift_only = MODIFIERS
            .iter()
            .position(|(_, _, vk)| *vk == vk::LSHIFT)
            .map(|i| Modifiers(1 << i))
            .unwrap();
        assert_eq!(
            map.released(shift_only, code("keyA")),
            vec![code("altLeft")]
        );
        assert_eq!(
            map.released(Modifiers(0xff), code("keyA")),
            Vec::<u16>::new()
        );
        assert_eq!(Modifiers(0).down(code("space")), None);
        // Not the key moving, nor Shift while a keypad key does.
        assert_eq!(
            map.released(Modifiers(0), code("altLeft")),
            vec![code("shiftLeft")]
        );
        assert_eq!(
            map.released(Modifiers(0), code("numpad4")),
            vec![code("altLeft")]
        );
    }

    /// The layout's levels, as `guarantee_layout` reads them.
    #[test]
    fn levels_are_the_layouts() {
        let Some(us) = layout(0x0409) else {
            eprintln!("no US layout in this session: skipped");
            return;
        };
        let map = Win32Keymap::new(
            us,
            Locks {
                caps: true,
                ..Locks::default()
            },
        );
        assert_eq!(map.lookup(code("keyQ"), 0, 0), 0x71);
        assert_eq!(map.lookup(code("keyQ"), 0, 1), 0x51);
        assert_eq!(map.lookup(code("digit2"), 0, 1), 0x40);
        assert_eq!(map.lookup(code("keyQ"), 0, 2), 0, "no AltGr");
        assert_eq!(map.lookup(code("keyQ"), 1, 0), 0, "one layout");
        assert_eq!(map.lookup(code("enter"), 0, 0), 0xff0d);
    }

    /// The framework is told a key as the Linux embedder tells it: the
    /// path a board's keys take.
    #[test]
    fn keys_are_told_as_on_linux() {
        let Some(us) = layout(0x0409) else {
            eprintln!("no US layout in this session: skipped");
            return;
        };
        let mut map = Win32Keymap::new(us, Locks::default());
        let mut keys = Keys::new();
        let key = press(&mut map, "keyA", true);
        let event = keys.handle(&key, |c, g, l| map.lookup(c, g, l));
        let data = &event.data[0];
        assert_eq!(data.kind, KeyEventType::Down);
        assert_eq!(data.physical, 0x0007_0004);
        assert_eq!(data.logical, 0x61);
        assert_eq!(data.character.as_deref(), Some("a"));
    }

    /// On a layout with AltGr, Right Alt is AltGr: a level of its own, and
    /// no Control or Alt, so its characters type.
    #[test]
    fn altgr_is_a_level_not_control_and_alt() {
        // German, which has `@` on AltGr and Q.
        let Some(de) = layout(0x0407) else {
            eprintln!("no German layout in this session: skipped");
            return;
        };
        let mut map = Win32Keymap::new(de, Locks::default());
        let altgr = press(&mut map, "altRight", true);
        assert_eq!(altgr.keyval, LEVEL3_SHIFT);
        let q = press(&mut map, "keyQ", true);
        assert_eq!((q.keyval, q.unicode), (0x40, 0x40));
        assert_eq!(q.state & (state::CONTROL | state::MOD1), 0);
        assert_eq!(map.lookup(code("keyQ"), 0, 2), 0x40);
    }
}
