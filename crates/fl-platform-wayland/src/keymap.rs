//! The keymap a compositor gives with a keyboard, and the state it says the
//! keyboard is in, through the system's libxkbcommon: answering what GDK
//! answers the Linux embedder.
//!
//! The library is loaded when the first keymap comes. Without it, or with a
//! keymap it cannot read, a key is still told, by its place: the key it is
//! on a US keyboard, typing nothing ([`unmapped`]).

use std::ffi::c_char;
use std::fmt;
use std::ptr::NonNull;
use std::sync::Arc;
use std::time::Duration;

use fl_input::xkb::{state, XkbKey};
use xkbcommon_dl as ffi;
use xkbcommon_dl::XkbCommon;

/// The groups a keymap is looked up in: what X11's protocol, and so every
/// layout list in use, has at most.
const GROUPS: u32 = 4;
/// The shift levels Flutter derives a layout from, plain and shifted.
const LEVELS: u32 = 2;

/// Which keysym each key has in each layout of a keymap, plain and shifted:
/// what a key path derives Flutter's logical keys from. Cheap to clone.
#[derive(Clone, Default, PartialEq)]
pub struct Layout(Arc<Vec<[u32; (GROUPS * LEVELS) as usize]>>);

impl Layout {
    /// The keysym of a key at a shift level of a layout, or 0.
    pub fn lookup(&self, keycode: u16, group: u8, level: u8) -> u32 {
        let (group, level) = (usize::from(group), usize::from(level));
        if group >= GROUPS as usize || level >= LEVELS as usize {
            return 0;
        }
        self.0
            .get(usize::from(keycode))
            .map_or(0, |key| key[group * LEVELS as usize + level])
    }

    /// The first key that has a keysym.
    pub(crate) fn keycode(&self, keyval: u32) -> Option<u16> {
        let at = self.0.iter().position(|key| key.contains(&keyval))?;
        u16::try_from(at).ok().filter(|_| keyval != 0)
    }
}

impl fmt::Debug for Layout {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Layout({} keys)", self.0.len())
    }
}

/// The keysyms of a US keyboard's keys that type no character, by evdev code.
/// The rest Flutter knows by their place when their keysyms say nothing.
const UNMAPPED: [(u16, u32); 54] = [
    (1, 0xff1b),  // Escape
    (14, 0xff08), // BackSpace
    (15, 0xff09), // Tab
    (28, 0xff0d), // Return
    (29, 0xffe3), // Control_L
    (42, 0xffe1), // Shift_L
    (54, 0xffe2), // Shift_R
    (55, 0xffaa), // KP_Multiply
    (56, 0xffe9), // Alt_L
    (57, 0x20),   // space
    (58, 0xffe5), // Caps_Lock
    (59, 0xffbe), // F1, and those after it
    (60, 0xffbf),
    (61, 0xffc0),
    (62, 0xffc1),
    (63, 0xffc2),
    (64, 0xffc3),
    (65, 0xffc4),
    (66, 0xffc5),
    (67, 0xffc6),
    (68, 0xffc7), // F10
    (69, 0xff7f), // Num_Lock
    (70, 0xff14), // Scroll_Lock
    (71, 0xff95), // KP_Home, the keypad's keys with no Num Lock
    (72, 0xff97),
    (73, 0xff9a),
    (74, 0xffad), // KP_Subtract
    (75, 0xff96),
    (76, 0xff9d),
    (77, 0xff98),
    (78, 0xffab), // KP_Add
    (79, 0xff9c),
    (80, 0xff99),
    (81, 0xff9b),
    (82, 0xff9e),
    (83, 0xff9f),  // KP_Delete
    (87, 0xffc8),  // F11
    (88, 0xffc9),  // F12
    (96, 0xff8d),  // KP_Enter
    (97, 0xffe4),  // Control_R
    (98, 0xffaf),  // KP_Divide
    (100, 0xffea), // Alt_R
    (102, 0xff50), // Home
    (103, 0xff52), // Up
    (104, 0xff55), // Page_Up
    (105, 0xff51), // Left
    (106, 0xff53), // Right
    (107, 0xff57), // End
    (108, 0xff54), // Down
    (109, 0xff56), // Page_Down
    (110, 0xff63), // Insert
    (111, 0xffff), // Delete
    (125, 0xffeb), // Super_L
    (126, 0xffec), // Super_R
];

/// The key that has a keysym on a US keyboard, of those that type none.
pub(crate) fn keycode_of(keyval: u32) -> Option<u16> {
    let of = UNMAPPED.iter().find(|(_, keysym)| *keysym == keyval);
    of.map(|(evdev, _)| evdev + 8)
}

/// A keysym's character, or 0.
pub(crate) fn character(keyval: u32) -> u32 {
    // SAFETY: it looks the number up.
    ffi::xkbcommon_option().map_or(0, |xkb| unsafe { (xkb.xkb_keysym_to_utf32)(keyval) })
}

/// A key where there is no keymap: what it is on a US keyboard, with the
/// modifiers that `held`, the keys down before it, are.
pub(crate) fn unmapped(keycode: u16, pressed: bool, held: &[u16]) -> XkbKey {
    let keyval = UNMAPPED
        .iter()
        .find(|(evdev, _)| evdev + 8 == keycode)
        .map_or(0, |(_, keysym)| *keysym);
    let state = held.iter().fold(0, |state, key| {
        state
            | match key {
                50 | 62 => state::SHIFT,
                37 | 105 => state::CONTROL,
                64 | 108 => state::MOD1,
                133 | 134 => state::MOD4 | state::SUPER | state::META,
                _ => 0,
            }
    });
    XkbKey {
        pressed,
        keycode,
        keyval,
        state,
        ..XkbKey::default()
    }
}

/// A keymap, and the state of the keyboard it is of.
pub(crate) struct Keymap {
    xkb: &'static XkbCommon,
    keymap: NonNull<ffi::xkb_keymap>,
    state: NonNull<ffi::xkb_state>,
    /// The modifiers' places in this keymap, with what GDK reports each as.
    modifiers: Vec<(ffi::xkb_mod_index_t, u32)>,
    /// The locks and the layout last said.
    kept: (u32, u32),
}

// SAFETY: plain heap objects of libxkbcommon's with no thread of their own,
// which no two threads may use at once: this value holds the only references
// to them, and gives none out.
unsafe impl Send for Keymap {}

impl Drop for Keymap {
    fn drop(&mut self) {
        // SAFETY: each reference is this value's, and is given up once.
        unsafe {
            (self.xkb.xkb_state_unref)(self.state.as_ptr());
            (self.xkb.xkb_keymap_unref)(self.keymap.as_ptr());
        }
    }
}

impl Keymap {
    /// The keymap `text` is, in the format compositors send. Why not, if it
    /// is none.
    pub(crate) fn new(text: &[u8]) -> Result<Keymap, &'static str> {
        let xkb = ffi::xkbcommon_option()
            .ok_or("libxkbcommon is not there to be loaded (libxkbcommon.so.0)")?;
        // With the zero that ends it, or not.
        let text = text.split(|b| *b == 0).next().unwrap_or_default();
        // A compositor's keymap is whole: the system's files, which may not
        // be installed, are not read for it.
        //
        // SAFETY: the context is this function's, released here; the keymap
        // keeps what it needs of it. The text is read for its length alone.
        // What is returned is checked before it is used.
        let keymap = unsafe {
            let context =
                (xkb.xkb_context_new)(ffi::xkb_context_flags::XKB_CONTEXT_NO_DEFAULT_INCLUDES);
            if context.is_null() {
                return Err("libxkbcommon gave no context");
            }
            let keymap = (xkb.xkb_keymap_new_from_buffer)(
                context,
                text.as_ptr().cast::<c_char>(),
                text.len(),
                ffi::xkb_keymap_format::XKB_KEYMAP_FORMAT_TEXT_V1,
                ffi::xkb_keymap_compile_flags::XKB_KEYMAP_COMPILE_NO_FLAGS,
            );
            (xkb.xkb_context_unref)(context);
            keymap
        };
        let keymap = NonNull::new(keymap).ok_or("libxkbcommon does not read it")?;
        // SAFETY: the keymap is good, and what the state needs of it the
        // state keeps.
        let state = unsafe { (xkb.xkb_state_new)(keymap.as_ptr()) };
        let Some(state) = NonNull::new(state) else {
            // SAFETY: the only reference, given up as this returns.
            unsafe { (xkb.xkb_keymap_unref)(keymap.as_ptr()) };
            return Err("libxkbcommon gave no state for it");
        };
        // The logo key is Mod4, and GDK's Super and Meta, as on a board
        // (fl-platform-kms): the embedder reads Meta's bit for it.
        let modifiers = [
            (c"Shift", state::SHIFT),
            (c"Lock", state::LOCK),
            (c"Control", state::CONTROL),
            (c"Mod1", state::MOD1),
            (c"Mod2", state::MOD2),
            (c"Mod4", state::MOD4 | state::SUPER | state::META),
        ]
        .into_iter()
        .map(|(name, bits)| {
            // SAFETY: the keymap is good, and the name ends with a zero.
            let index = unsafe { (xkb.xkb_keymap_mod_get_index)(keymap.as_ptr(), name.as_ptr()) };
            (index, bits)
        })
        .filter(|(index, _)| *index < 32)
        .collect();
        Ok(Keymap {
            xkb,
            keymap,
            state,
            modifiers,
            kept: (0, 0),
        })
    }

    /// The compositor's word on the modifiers and the layout: it follows the
    /// keys, and this does not.
    pub(crate) fn update(&mut self, depressed: u32, latched: u32, locked: u32, group: u32) {
        self.kept = (locked, group);
        // SAFETY: the state is good. Bits and groups it has not are passed
        // over.
        unsafe {
            (self.xkb.xkb_state_update_mask)(
                self.state.as_ptr(),
                depressed,
                latched,
                locked,
                0,
                0,
                group,
            );
        }
    }

    /// The keyboard is another's: no modifier of it is held here.
    pub(crate) fn let_go(&mut self) {
        let (locked, group) = self.kept;
        self.update(0, 0, locked, group);
    }

    /// The modifiers and locks in effect, as GDK reports an event's state.
    pub(crate) fn state(&self) -> u32 {
        // SAFETY: the state is good.
        let mask = unsafe {
            (self.xkb.xkb_state_serialize_mods)(
                self.state.as_ptr(),
                ffi::xkb_state_component::XKB_STATE_MODS_EFFECTIVE,
            )
        };
        self.modifiers
            .iter()
            .filter(|(index, _)| mask & (1 << index) != 0)
            .fold(0, |state, (_, bits)| state | bits)
    }

    /// A key going down or coming up, in the state the keyboard is in.
    pub(crate) fn key(&self, keycode: u16, pressed: bool) -> XkbKey {
        let code = u32::from(keycode);
        // SAFETY: the state is good, and a keycode the keymap has not is
        // answered with no symbol and no layout.
        let (keyval, unicode, group) = unsafe {
            let sym = (self.xkb.xkb_state_key_get_one_sym)(self.state.as_ptr(), code);
            (
                sym,
                (self.xkb.xkb_keysym_to_utf32)(sym),
                (self.xkb.xkb_state_key_get_layout)(self.state.as_ptr(), code),
            )
        };
        XkbKey {
            time: Duration::ZERO,
            pressed,
            keycode,
            keyval,
            unicode,
            state: self.state(),
            // A key with no symbols has no layout, and is in the first.
            group: u8::try_from(group).unwrap_or(0),
        }
    }

    /// Whether a key held down repeats: a letter does, Shift does not.
    pub(crate) fn repeats(&self, keycode: u16) -> bool {
        // SAFETY: the keymap is good.
        unsafe { (self.xkb.xkb_keymap_key_repeats)(self.keymap.as_ptr(), keycode.into()) != 0 }
    }

    /// Its keysyms, for another thread to look up.
    pub(crate) fn layout(&self) -> Layout {
        let (xkb, keymap) = (self.xkb, self.keymap.as_ptr());
        // SAFETY: the keymap is good.
        let last = unsafe { (xkb.xkb_keymap_max_keycode)(keymap) };
        // The last keycode evdev has, with XKB's 8 more.
        let keys = (0..=last.min(775)).map(|code| {
            let mut key = [0; (GROUPS * LEVELS) as usize];
            // SAFETY: as above, here and below.
            let groups = unsafe { (xkb.xkb_keymap_num_layouts_for_key)(keymap, code) };
            for group in 0..groups.min(GROUPS) {
                for level in 0..LEVELS {
                    let mut syms = std::ptr::null();
                    let count = unsafe {
                        (xkb.xkb_keymap_key_get_syms_by_level)(
                            keymap, code, group, level, &mut syms,
                        )
                    };
                    if count > 0 && !syms.is_null() {
                        // SAFETY: `count` symbols, the keymap's own.
                        key[(group * LEVELS + level) as usize] = unsafe { *syms };
                    }
                }
            }
            key
        });
        Layout(Arc::new(keys.collect()))
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use fl_input::xkb::keycode_named;
    use std::ffi::{CStr, CString};

    /// A layout's keymap as a compositor sends it: the system's, as text.
    /// `None` where libxkbcommon or its layouts are not installed, but in
    /// CI, where they are to be.
    pub(crate) fn text(layout: &str, variant: &str) -> Option<Vec<u8>> {
        let there = ffi::xkbcommon_option().and_then(|xkb| {
            let [rules, model, layout, variant, options] =
                ["evdev", "pc105", layout, variant, ""].map(|s| CString::new(s).unwrap());
            let names = ffi::xkb_rule_names {
                rules: rules.as_ptr(),
                model: model.as_ptr(),
                layout: layout.as_ptr(),
                variant: variant.as_ptr(),
                options: options.as_ptr(),
            };
            // SAFETY: each pointer is checked before it is used, and the
            // text is copied before its keymap goes. The test leaves the
            // text itself to the process.
            unsafe {
                let context = (xkb.xkb_context_new)(ffi::xkb_context_flags::XKB_CONTEXT_NO_FLAGS);
                assert!(!context.is_null());
                let keymap = (xkb.xkb_keymap_new_from_names)(
                    context,
                    &names,
                    ffi::xkb_keymap_compile_flags::XKB_KEYMAP_COMPILE_NO_FLAGS,
                );
                (xkb.xkb_context_unref)(context);
                if keymap.is_null() {
                    return None;
                }
                let text = (xkb.xkb_keymap_get_as_string)(
                    keymap,
                    ffi::xkb_keymap_format::XKB_KEYMAP_FORMAT_TEXT_V1,
                );
                let copy = CStr::from_ptr(text).to_bytes_with_nul().to_vec();
                (xkb.xkb_keymap_unref)(keymap);
                Some(copy)
            }
        });
        assert!(
            there.is_some() || std::env::var_os("CI").is_none(),
            "no keymap: libxkbcommon and xkb-data are to be installed"
        );
        there
    }

    fn code(name: &str) -> u16 {
        keycode_named(name).unwrap()
    }

    #[test]
    fn a_key_is_resolved_in_the_state_the_compositor_says() {
        let Some(text) = text("us", "") else { return };
        let mut map = Keymap::new(&text).unwrap();
        let a = map.key(code("keyA"), true);
        assert_eq!((a.keyval, a.unicode, a.state), (0x61, 0x61, 0));
        // Shift, and Caps Lock: one each way.
        map.update(1, 0, 0, 0);
        let a = map.key(code("keyA"), true);
        assert_eq!((a.keyval, a.unicode, a.state), (0x41, 0x41, state::SHIFT));
        map.update(0, 0, 2, 0);
        assert_eq!(map.state(), state::LOCK);
        assert_eq!(map.key(code("keyA"), true).keyval, 0x41);
        // The logo key, Control, Alt and Num Lock, as GDK says them.
        map.update(1 << 6 | 1 << 2 | 1 << 3, 0, 1 << 4, 0);
        assert_eq!(
            map.state(),
            state::MOD4 | state::SUPER | state::META | state::CONTROL | state::MOD1 | state::MOD2
        );
        assert!(map.repeats(code("keyA")) && !map.repeats(code("shiftLeft")));
        // Not a key: no symbol, and no crash.
        assert_eq!(map.key(u16::MAX, true).keyval, 0);
    }

    #[test]
    fn each_layout_of_a_keymap_is_looked_up() {
        let Some(text) = text("us,fr", "") else {
            return;
        };
        let mut map = Keymap::new(&text).unwrap();
        let layout = map.layout();
        let at = |group, level| layout.lookup(code("keyQ"), group, level);
        assert_eq!([at(0, 0), at(0, 1)], [0x71, 0x51]);
        assert_eq!([at(1, 0), at(1, 1)], [0x61, 0x41]);
        // No such layout, level or key.
        assert_eq!([at(2, 0), at(9, 0), at(0, 2)], [0; 3]);
        assert_eq!(layout.lookup(u16::MAX, 0, 0), 0);
        map.update(0, 0, 0, 1);
        let q = map.key(code("keyQ"), true);
        assert_eq!((q.keyval, q.group), (0x61, 1));
        assert_eq!(layout, Keymap::new(&text).unwrap().layout());
    }

    #[test]
    fn what_is_no_keymap_is_refused() {
        for bad in [&b""[..], b"\0", b"xkb_keymap {", &[0xff; 64]] {
            assert!(Keymap::new(bad).is_err());
        }
    }
}
