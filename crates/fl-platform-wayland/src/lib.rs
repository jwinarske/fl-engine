//! fl-engine's Wayland platform (#200): a window on a running compositor
//! for the raster thread to show frames in, through a Vulkan swapchain on
//! its surface.
//!
//! A Wayland surface is shown only once it has a role, and which protocol
//! gives one is the compositor's: xdg-shell on a desktop, with AGL's own
//! shell beside it for the surface that is an output's background or a
//! panel, ivi-shell in a vehicle's, RDK's simple shell on Westeros. Each is
//! a [`Shell`], found among what the compositor offers or asked for.
//!
//! The window lives on a thread of its own, which reads what the compositor
//! says and answers it. What the window has to say reaches the engine's
//! threads as [`Event`]s.
//!
//! Its input is every seat's: the mouse and the touchpad, the touch screen,
//! and the keyboard by the compositor's own keymap, told among the events in
//! the terms of fl-input's converters. The cursor is the compositor's by
//! name, or the system's theme's ([`Window::cursor`]), and the clipboard the
//! seats' ([`Window::clipboard`]). Dead keys and compose sequences are made
//! into text here ([`Compose`]), and input methods and on-screen keyboards
//! are the compositor's ([`Window::typing`]).
//!
//! Beside the window, a display of the compositor's can be leased, to be
//! driven by fl-platform-kms ([`Lease`]).
//!
//! What a swapchain needs of the window is its two pointers
//! ([`Window::display`], [`Window::surface`]), which name it to
//! `VK_KHR_wayland_surface`; this crate does not name Vulkan or emblema.
//! Nothing above `fl-input` names this crate.
//!
//! Linux only: elsewhere the crate is empty, so the workspace still checks
//! there.

#![cfg(target_os = "linux")]

mod clipboard;
mod compose;
mod cursor;
mod ime;
mod keymap;
mod lease;
mod protocols;
mod seat;
mod shell;
mod window;

#[cfg(test)]
mod lease_tests;
#[cfg(test)]
mod tests;

pub use clipboard::Clipboard;
pub use compose::{Compose, ComposeError};
pub use cursor::Cursor;
pub use ime::Typing;
pub use keymap::Layout;
pub use lease::{Change, Granted, Lease, LeaseError, Wanted};
pub use seat::{Pinch, Touch};
pub use shell::{Area, Role, Shell};
pub use window::{Event, Options, State, Vblank, Window, WindowError, MAX_SIDE};
