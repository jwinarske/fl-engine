//! fl-engine's macOS platform (#192): an AppKit window whose view hosts a
//! `CAMetalLayer`, for the raster thread to show frames in through a Vulkan
//! swapchain on it.
//!
//! AppKit wants its windows made, changed and ended on the main thread, and
//! tells them what happened there too, so a `Window` is opened on the
//! main thread and stays on it: it is neither `Send` nor `Sync`. What the
//! window is told arrives as `Event`s; `pump_events` has AppKit deliver
//! what the user did, and what this crate asks of a window it tells at once.
//!
//! What a swapchain needs of the window is its layer (`Window::layer`),
//! which names it to `VK_EXT_metal_surface`; this crate does not name
//! Vulkan or emblema.
//!
//! The Objective-C runtime and AppKit alone, declared here. Nothing above
//! `fl-input` names this crate.
//!
//! macOS on Apple silicon only, where KosmicKrisp is: elsewhere the crate is
//! empty, so the workspace still checks there.

#![cfg(all(target_os = "macos", target_arch = "aarch64"))]

mod clipboard;
mod keymap;
mod objc;
mod view;
mod window;

pub use clipboard::Clipboard;
pub use keymap::Layout;
pub use view::{Cursor, Typing};
pub use window::{
    main_scale, pump_events, wake, Button, Event, Options, State, Vblank, Window, WindowError,
    MAX_SIDE,
};
