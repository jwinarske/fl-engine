// Derived in part from Flutter's shell/platform/linux/fl_text_input_handler.cc,
// Copyright 2013 The Flutter Authors. Used under the BSD-3-Clause license in
// LICENSES/LICENSE-flutter.

//! Text input (brief M4 §2, D4, D6): the text an input method edits, what
//! becomes of a key the framework did not handle, and the clipboard. The
//! Linux embedder's, ported, with the platform's parts behind traits:
//! [`InputMethod`] for GTK's `GtkIMContext`, [`Clipboard`] for its
//! `GtkClipboard`.

mod clipboard;
mod compose;
mod handler;
mod model;

pub use clipboard::{Clipboard, MemoryClipboard};
pub use compose::{compose_locale, Composer, Fed, Sequences};
pub use handler::{
    typed_character, Capitals, Content, Direct, EditedBy, EditingDelta, EditingState, ImEvent,
    InputMethod, InputType, Purpose, Surrounding, TextInput, Update, CLIENT_UNSET,
};
pub use model::{TextInputModel, TextRange};
