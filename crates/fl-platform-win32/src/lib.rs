//! fl-engine's Windows platform (#191): a Win32 window for the raster
//! thread to show frames in, through a Vulkan swapchain on it.
//!
//! The window lives on a thread of its own, which is the only one that
//! reads its messages: a window belongs to the thread that made it, and
//! while a user drags its edge that thread is inside the system's own
//! loop. So the engine's threads are never held by it, and what the window
//! has to say reaches them as `Event`s.
//!
//! What a swapchain needs of the window is its two handles
//! (`Window::hwnd`, `Window::hinstance`), which name it to
//! `VK_KHR_win32_surface`; this crate does not name Vulkan or emblema.
//!
//! user32, kernel32 and dwmapi alone, declared here. The display's
//! vertical blanks are the compositor's (`vblank`). Keys are XKB keycodes,
//! and the window's layout a keymap (`Win32Keymap`), for `fl-input`'s key
//! path, the Linux embedder's. Nothing above `fl-input` names
//! this crate.
//!
//! Windows only: elsewhere the crate is empty, so the workspace still
//! checks there.

#![cfg(windows)]

mod clipboard;
mod hold;
mod ime;
mod keymap;
mod pointer;
mod vsync;
mod window;

pub use clipboard::Clipboard;
pub use hold::Shown;
pub use ime::Typing;
pub use keymap::{keycode, Locks, Modifiers, Win32Keymap};
pub use pointer::{Pen, Touch};
pub use vsync::{vblank, Vblank};
pub use window::{Button, Cursor, Event, Options, State, Window, WindowError};
