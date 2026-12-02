//! `CommandBuffer`: the passes an application records, sent to the device
//! together when it submits them.

// The natives are named as the engine exports them.
#![allow(non_snake_case)]

use std::collections::HashMap;
use std::ffi::c_void;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use fl_dart_ffi::{args, guard, peer, sys};

use super::pass::{Commands, Recording};
use super::Command;
use crate::platform::{generation, queue_persistent_in, wake_for_replies, Persistent, ReplyArg};

/// The most passes one command buffer may hold. A frame is a few; each is
/// kept until the submit.
const MAX_PASSES: usize = 256;

/// The command buffer's peer.
struct CommandBuffer {
    /// Its passes, in the order they were begun.
    passes: Vec<Arc<Mutex<Recording>>>,
    /// What its passes share: the draws they may still record between
    /// them, and what they draw into.
    shared: Arc<Commands>,
    submitted: bool,
}

impl Drop for CommandBuffer {
    /// Collected, or never finished being made. What it did not submit it
    /// never will, so its passes' draws are let go of now, and not when the
    /// last `RenderPass` object that shares one of them is collected too.
    fn drop(&mut self) {
        for pass in self.passes.drain(..) {
            drop(pass.lock().unwrap_or_else(|e| e.into_inner()).close());
        }
    }
}

/// Makes `recording` the next pass of the command buffer whose peer `raw`
/// is, or says why not.
///
/// # Safety
/// `raw` is the VM's pointer for a `CommandBuffer`.
pub(super) unsafe fn begin(
    raw: *mut c_void,
    recording: Arc<Mutex<Recording>>,
) -> Result<(), String> {
    // SAFETY: per this function's contract.
    unsafe {
        peer::with::<CommandBuffer, _>(raw, |commands| {
            if commands.submitted {
                return Err("The CommandBuffer has already been submitted.".to_owned());
            }
            if commands.passes.len() == MAX_PASSES {
                return Err(format!(
                    "A CommandBuffer here holds at most {MAX_PASSES} render passes."
                ));
            }
            super::pass::begin_recording(&recording, Arc::clone(&commands.shared))?;
            commands.passes.push(recording);
            Ok(())
        })
    }
    .unwrap_or_else(|| Err("Failed to begin RenderPass".to_owned()))
}

/// A completion callback waiting for the device, and the isolate it is of.
struct Waiting {
    callback: Persistent,
    generation: u64,
}

static NEXT_TOKEN: AtomicU64 = AtomicU64::new(1);
static WAITING: Mutex<Option<HashMap<u64, Waiting>>> = Mutex::new(None);

fn waiting<R>(f: impl FnOnce(&mut HashMap<u64, Waiting>) -> R) -> R {
    f(WAITING
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get_or_insert_with(HashMap::new))
}

/// How many completion callbacks wait for the device: while one does, the
/// application is still owed an answer.
pub(crate) fn awaited() -> usize {
    waiting(|w| w.len())
}

/// Says the submission whose callback `token` names is finished, and
/// whether everything in it was carried out: from the thread that carries
/// commands out. The callback is called on the UI thread, between its
/// steps, if its isolate is still the one running.
pub fn submitted(token: u64, success: bool) {
    // Queued before it stops being counted as waiting, under the one lock:
    // the UI loop ends when nothing waits and nothing is queued, and must
    // not look between the two.
    let told = waiting(|w| {
        let Some(waiting) = w.remove(&token) else {
            return false;
        };
        queue_persistent_in(
            waiting.generation,
            waiting.callback,
            ReplyArg::Bool(success),
        );
        true
    });
    if told {
        wake_for_replies();
    }
}

/// Lets go of the callbacks of an isolate that is gone: the VM freed their
/// handles with it.
pub(crate) fn end_generation() {
    waiting(|w| w.clear());
}

/// # Safety
/// The isolate is current with an API scope open.
unsafe fn string(msg: &str) -> sys::Dart_Handle {
    // SAFETY: per this function's contract.
    unsafe { sys::Dart_NewStringFromUTF8(msg.as_ptr(), msg.len() as isize) }
}

/// `Bool Function(Handle, Pointer<Void>)`.
#[no_mangle]
pub extern "C" fn InternalFlutterGpu_CommandBuffer_Initialize(
    wrapper: sys::Dart_Handle,
    context: *mut c_void,
) -> bool {
    guard(false, || {
        // SAFETY: a Handle-parameter native: isolate current, scope open,
        // with the VM's pointer for the context.
        unsafe {
            if super::context::device_of(context).is_none() {
                return false;
            }
            let commands = CommandBuffer {
                passes: Vec::new(),
                shared: Commands::new(),
                submitted: false,
            };
            match peer::attach(wrapper, commands, 0) {
                Ok(()) => true,
                Err(e) => {
                    eprintln!("fl-ui: CommandBuffer: {e}");
                    false
                }
            }
        }
    })
}

/// `Handle Function(Pointer<Void>, Handle)`: null, or why nothing was
/// submitted.
///
/// The engine records its passes into the device's command buffer and
/// hands that to the device here. This sends the passes after everything
/// sent before them, so they draw with what each buffer and texture held
/// when this was called. The callback, if there is one, is called once the
/// device has finished them, with whether it carried all of them out.
#[no_mangle]
pub extern "C" fn InternalFlutterGpu_CommandBuffer_Submit(
    command_buffer: *mut c_void,
    completion_callback: sys::Dart_Handle,
) -> sys::Dart_Handle {
    // SAFETY: a Handle-parameter native: isolate current, scope open, with
    // the VM's pointer for the receiver.
    guard(unsafe { args::null() }, || unsafe {
        let has_callback = !sys::Dart_IsNull(completion_callback);
        if has_callback && !sys::Dart_IsClosure(completion_callback) {
            return string("Completion callback must be a function");
        }
        // Looked at before anything is taken: a command buffer that is
        // refused here is as it was, and may be submitted once what it
        // waits for has been.
        let Some(Some(unshown)) = peer::with::<CommandBuffer, _>(command_buffer, |commands| {
            (!commands.submitted).then(|| {
                commands
                    .passes
                    .iter()
                    .any(|pass| pass.lock().unwrap_or_else(|e| e.into_inner()).unshown())
            })
        }) else {
            return string("Failed to submit CommandBuffer");
        };
        if unshown {
            return string(
                "Failed to submit CommandBuffer: one of its passes loads or samples a texture \
                 that nothing has been written to or drawn into. If another command buffer \
                 draws into it, submit that one first.",
            );
        }
        let Some(recordings) = peer::with::<CommandBuffer, _>(command_buffer, |commands| {
            commands.submitted = true;
            std::mem::take(&mut commands.passes)
        }) else {
            return string("Failed to submit CommandBuffer");
        };
        let mut passes = Vec::with_capacity(recordings.len());
        // What the passes name, held until they are sent: an object
        // collected before this would otherwise be destroyed ahead of the
        // draws that read it.
        let mut kept = Vec::new();
        for recording in &recordings {
            let mut recording = recording.lock().unwrap_or_else(|e| e.into_inner());
            let begun = recording.begun();
            let (pass, names) = recording.close();
            if begun {
                passes.push(pass);
                kept.extend(names);
            }
        }
        let done = has_callback.then(|| {
            let token = NEXT_TOKEN.fetch_add(1, Ordering::Relaxed);
            waiting(|w| {
                w.insert(
                    token,
                    Waiting {
                        callback: Persistent::new(completion_callback),
                        generation: generation(),
                    },
                );
            });
            token
        });
        let drawn = super::pass::drawn_by(&passes);
        let sent = super::send(Command::Submit { passes, done });
        if sent {
            // Sent to be drawn: from here each texture the passes draw into
            // holds something, to any command buffer.
            super::pass::now_drawn(&drawn, &kept);
        }
        drop(kept);
        if !sent {
            // Never to be called: its handle is given back now.
            if let Some(waiting) = done.and_then(|token| waiting(|w| w.remove(&token))) {
                waiting.callback.delete();
            }
            // And whoever carries commands out is gone, so nothing sent
            // before will be answered either: each callback still waiting
            // is told so, and the application is owed nothing more.
            let unanswered: Vec<u64> = waiting(|w| w.keys().copied().collect());
            for token in unanswered {
                submitted(token, false);
            }
            return string("Failed to submit CommandBuffer");
        }
        args::null()
    })
}
