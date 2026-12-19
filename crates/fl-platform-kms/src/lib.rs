//! fl-engine's KMS platform, through drmkit (brief M4 §4, §7, D3, D9).
//! Its keymap: an XKB keymap from the system's rules, which every key of an
//! XKB source is resolved against, the script's as the boards'. Its input
//! method: dead keys and compose sequences from xkbcommon's compose tables.
//! Its seat, which the card and the devices are held through, and its
//! display: emblema's `ScanoutOutput` over drmkit's modesetting. Its
//! devices: libinput's, through drmkit-input, opened through the seat. Its
//! display may be a Wayland compositor's instead, leased from it, or one of
//! AGL's lease manager's ([`Managed`]), with no seat ([`Leased`]). Its cursor: an XCursor theme's, through drmkit-cursor, on the card's cursor
//! plane.
//!
//! Links the system's libxkbcommon, through drmkit-input's `Keyboard` and
//! beside it, libseat, through drmkit-session, and libinput and libudev,
//! through drmkit-input.
//! Nothing above `fl-input` names this crate (D8).
//!
//! Linux only: KMS, libseat, libinput and libudev are Linux's. Elsewhere the
//! crate is empty and its dependencies are not built, so the workspace still
//! checks there. `fl-dart`'s `kms` feature, the one way into it, cannot be
//! built off Linux anyway: it turns on emblema's `drm`, which emblema
//! refuses there.

#![cfg(target_os = "linux")]

mod capture;
mod compose;
mod cursor;
mod devices;
mod display;
mod keymap;
mod lease;
mod manager;
mod seat;

pub use capture::capture;
pub use compose::{Compose, ComposeError};
pub use cursor::{Cursor, CursorTarget, Pointer};
pub use devices::DevicesConfig;
pub use display::{Display, DisplayError, Flip, Pacing, WantedMode};
pub use keymap::{KeymapError, XkbKeymap};
pub use lease::Leased;
pub use manager::Managed;
pub use seat::{Activity, Seat, SeatError};
