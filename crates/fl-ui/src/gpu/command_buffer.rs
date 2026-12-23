//! `CommandBuffer`: the passes an application records, sent to the device
//! together when it submits them.

// The natives are named as the engine exports them.
#![allow(non_snake_case)]

use std::any::Any;
use std::collections::HashMap;
use std::ffi::{c_int, c_void};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use fl_dart_ffi::{args, guard, peer, sys};

use super::buffer::Buffer;
use super::copy::GpuCopy;
use super::pass::{Commands, Recording, Step};
use super::texture::Texture;
use super::Command;
use crate::platform::{generation, queue_persistent_in, wake_for_replies, Persistent, ReplyArg};

/// The most passes one command buffer may hold. A frame is a few; each is
/// kept until the submit.
const MAX_PASSES: usize = 256;

/// The most copies one command buffer may hold, each kept until the
/// submit with what it names.
const MAX_COPIES: usize = 4096;

/// One thing a command buffer was asked to do.
enum Item {
    Pass(Arc<Mutex<Recording>>),
    Copy(Copied),
}

/// A copy, kept until the submit.
struct Copied {
    copy: GpuCopy,
    /// The buffer and textures it names, alive until it is sent.
    kept: Vec<Arc<dyn Any + Send + Sync>>,
    /// The texture it reads, and the level and slice, unless something
    /// before it in its command buffer writes that: it must hold something
    /// at the submit, whatever it held when the copy was made (#147).
    unshown: Option<(Arc<Texture>, u32, u32)>,
    /// Its command buffer's, where it is counted as waiting until it goes.
    shared: Arc<Commands>,
}

impl Copied {
    /// It is sent: the buffer it fills, if it fills one, is the device's
    /// from where it fills it, and holds no index that is known.
    fn fills(&self) {
        if let GpuCopy::TextureToBuffer { buffer, offset, .. } = self.copy {
            let filled = self
                .kept
                .iter()
                .filter_map(|kept| kept.downcast_ref::<Buffer>())
                .find(|kept| kept.id == buffer);
            if let Some(filled) = filled {
                filled.not_known_from(offset);
            }
        }
    }
}

impl Drop for Copied {
    /// Submitted, or let go of with its command buffer: it waits no
    /// longer.
    fn drop(&mut self) {
        self.shared.give_back(1);
    }
}

/// The command buffer's peer.
struct CommandBuffer {
    /// Its passes and copies, in the order they were begun and made: the
    /// order they are carried out in.
    items: Vec<Item>,
    /// How many of each.
    passes: usize,
    copies: usize,
    /// What its passes share: the draws they may still record between
    /// them, and what they draw into.
    shared: Arc<Commands>,
    submitted: bool,
    /// The surface frames presented with this, which wait for as long as
    /// its submission does.
    presents: Vec<super::Presented>,
}

/// Presents a surface's frame with the command buffer behind `raw`: the
/// frame waits until what the buffer submits has been taken. False for
/// one already submitted, as the engine's `AddCompletionCallback` is.
///
/// # Safety
/// `raw` is the `Pointer<Void>` the VM passed for a `CommandBuffer`.
pub(super) unsafe fn present(raw: *mut c_void, frame: super::Presented) -> bool {
    // SAFETY: per this function's contract.
    unsafe {
        peer::with::<CommandBuffer, _>(raw, |commands| {
            // As many as the surfaces have frames out, and no more: a
            // frame is presented once.
            if commands.submitted {
                return false;
            }
            commands.presents.push(frame);
            true
        })
    }
    .unwrap_or(false)
}

impl Drop for CommandBuffer {
    /// Collected, or never finished being made. What it did not submit it
    /// never will, so its passes' draws are let go of now, and not when the
    /// last `RenderPass` object that shares one of them is collected too.
    fn drop(&mut self) {
        for item in self.items.drain(..) {
            if let Item::Pass(pass) = item {
                drop(pass.lock().unwrap_or_else(|e| e.into_inner()).close());
            }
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
            if commands.passes == MAX_PASSES {
                return Err(format!(
                    "A CommandBuffer here holds at most {MAX_PASSES} render passes."
                ));
            }
            super::pass::begin_recording(&recording, Arc::clone(&commands.shared))?;
            commands.items.push(Item::Pass(recording));
            commands.passes += 1;
            Ok(())
        })
    }
    .unwrap_or_else(|| Err("Failed to begin RenderPass".to_owned()))
}

impl CommandBuffer {
    /// Takes a copy as the next thing it does, or says why not. `reads` is
    /// the texture the copy reads, if it reads one, and `kept` what it
    /// names.
    fn copy(
        &mut self,
        copy: GpuCopy,
        reads: Option<&Arc<Texture>>,
        kept: Vec<Arc<dyn Any + Send + Sync>>,
    ) -> Result<(), String> {
        if self.submitted {
            return Err("The CommandBuffer has already been submitted.".to_owned());
        }
        if self.copies == MAX_COPIES {
            return Err(format!(
                "A CommandBuffer here holds at most {MAX_COPIES} copies."
            ));
        }
        // And every command buffer's draws and copies together, which are
        // kept where the collector does not see them.
        if !self.shared.take() {
            return Err(
                "Too many draws and copies are recorded and not submitted; submit a \
                 CommandBuffer, or let go of one."
                    .to_owned(),
            );
        }
        let place = self.shared.next_place();
        // What it reads must hold something by the time it is carried out:
        // it does, or something before it in this command buffer writes
        // it, or it is asked of again at the submit.
        debug_assert_eq!(
            reads.is_some(),
            copy.reads().is_some(),
            "a copy that reads is given what it reads"
        );
        let unshown = reads.zip(copy.reads()).and_then(|(t, (id, level, slice))| {
            debug_assert_eq!(t.id, id, "the copy reads the texture it was given");
            let written = self.shared.written_before((t.id, level, slice), place);
            (!written).then(|| (Arc::clone(t), level, slice))
        });
        if let Some(written) = copy.writes() {
            self.shared.writes(written, place);
        }
        self.items.push(Item::Copy(Copied {
            copy,
            kept,
            unshown,
            shared: Arc::clone(&self.shared),
        }));
        self.copies += 1;
        Ok(())
    }
}

impl CommandBuffer {
    /// Whether an indexed draw of one of its passes may read a vertex its
    /// vertex buffers have not got, with what each index buffer holds now
    /// and what the copies before the pass fill
    /// ([`Recording::reads_past_its_vertices`]).
    fn reads_past_its_vertices(&self) -> bool {
        // Each buffer a copy so far fills, and from where.
        let mut filled: Vec<(u64, u64)> = Vec::new();
        self.items.iter().any(|item| match item {
            Item::Pass(pass) => pass
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .reads_past_its_vertices(&filled),
            Item::Copy(copied) => {
                if let GpuCopy::TextureToBuffer { buffer, offset, .. } = copied.copy {
                    filled.push((buffer, offset));
                }
                false
            }
        })
    }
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
/// commands out, or from one that waits for the device, whichever is first;
/// a second saying is ignored. The callback is called on the UI thread,
/// between its steps, if its isolate is still the one running.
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

/// Tells every completion callback still waiting `success`: nothing more
/// will be heard of their submissions.
pub(crate) fn answer_all(success: bool) {
    let unanswered: Vec<u64> = waiting(|w| w.keys().copied().collect());
    for token in unanswered {
        submitted(token, success);
    }
}

/// Lets go of the callbacks of an isolate that is gone: the VM freed their
/// handles with it.
pub(crate) fn end_generation() {
    waiting(|w| w.clear());
    super::pass::forget_sent();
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
                items: Vec::new(),
                passes: 0,
                copies: 0,
                shared: Commands::new(),
                submitted: false,
                presents: Vec::new(),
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
        let Some(Some((unshown, past))) =
            peer::with::<CommandBuffer, _>(command_buffer, |commands| {
                (!commands.submitted).then(|| {
                    let unshown = commands.items.iter().any(|item| match item {
                        Item::Pass(pass) => {
                            pass.lock().unwrap_or_else(|e| e.into_inner()).unshown()
                        }
                        Item::Copy(copied) => {
                            copied.unshown.as_ref().is_some_and(|(t, level, slice)| {
                                super::has_failed(t.id) || !t.holds(*level, *slice)
                            })
                        }
                    });
                    (unshown, commands.reads_past_its_vertices())
                })
            })
        else {
            return string("Failed to submit CommandBuffer");
        };
        if unshown {
            return string(
                "Failed to submit CommandBuffer: one of its passes loads or samples a texture \
                 that nothing has been written to or drawn into, or one of its copies reads \
                 one. If another command buffer draws into it, submit that one first.",
            );
        }
        if past {
            return string(
                "Failed to submit CommandBuffer: one of its indexed draws reads an index past \
                 its vertex buffer, or index data that has not been written or that a copy \
                 from a texture fills. This device does not bound what an indexed draw \
                 reads, so the index data is checked.",
            );
        }
        if super::is_lost() {
            return string("Failed to submit CommandBuffer: the GPU device is lost.");
        }
        // Held here, and not on the raster thread, while the device has as
        // many unfinished as may be: refused if it finishes none in time,
        // and the command buffer is as it was.
        if !super::submits() {
            return string(
                "Failed to submit CommandBuffer: the device has not finished the command \
                 buffers submitted before it.",
            );
        }
        let Some((items, presents)) = peer::with::<CommandBuffer, _>(command_buffer, |commands| {
            commands.submitted = true;
            (
                std::mem::take(&mut commands.items),
                std::mem::take(&mut commands.presents),
            )
        }) else {
            super::finished();
            return string("Failed to submit CommandBuffer");
        };
        let mut steps = Vec::with_capacity(items.len());
        // What the passes and copies name, held until they are sent: an
        // object collected before this would otherwise be destroyed ahead
        // of what reads it.
        let mut kept = Vec::new();
        for item in items {
            match item {
                Item::Pass(recording) => {
                    let mut recording = recording.lock().unwrap_or_else(|e| e.into_inner());
                    let begun = recording.begun();
                    let (pass, names) = recording.close();
                    if begun {
                        steps.push(Step::Pass(pass));
                        kept.extend(names);
                    }
                }
                Item::Copy(mut copied) => {
                    copied.fills();
                    steps.push(Step::Copy(copied.copy));
                    kept.append(&mut copied.kept);
                }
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
        // About to be sent to be drawn: from here each texture the passes
        // draw into is taken to hold something, to any command buffer,
        // until the device says it did not take this one.
        let token = super::pass::now_drawn(super::pass::drawn_by(&steps), &kept);
        let how = super::send_or_say(Command::Submit {
            steps,
            sent: token,
            done,
            presents,
        });
        let sent = how == super::Sent::Yes;
        drop(kept);
        if !sent {
            // Nor one it stores anything of.
            super::pass::taken(token, false);
            // Not one the device will finish.
            super::finished();
            // Never to be called: its handle is given back now.
            if let Some(waiting) = done.and_then(|token| waiting(|w| w.remove(&token))) {
                waiting.callback.delete();
            }
            // Where whoever carries commands out is gone, nothing sent
            // before will be answered either: each callback still waiting
            // is told so, and the application is owed nothing more. Where
            // it is only behind, those are answered when the device has
            // finished them.
            if how == super::Sent::NoOne {
                answer_all(false);
            }
            return string("Failed to submit CommandBuffer");
        }
        args::null()
    })
}

/// Makes a copy the next thing the command buffer whose peer `raw` is
/// does, and answers as the natives do: null, or why not.
///
/// # Safety
/// A Handle-result native: isolate current, scope open; `raw` is the VM's
/// pointer for a `CommandBuffer`.
unsafe fn copy(
    raw: *mut c_void,
    what: &str,
    made: Result<GpuCopy, &'static str>,
    reads: Option<&Arc<Texture>>,
    kept: Vec<Arc<dyn Any + Send + Sync>>,
) -> sys::Dart_Handle {
    // SAFETY: per this function's contract.
    unsafe {
        // First, whether there is a command buffer to take it: one that
        // is submitted takes none, whatever the copy is.
        match peer::with::<CommandBuffer, _>(raw, |commands| commands.submitted) {
            None => return string(&format!("Failed to append {what}")),
            Some(true) => return string("The CommandBuffer has already been submitted."),
            Some(false) => {}
        }
        let copy = match made {
            Ok(copy) => copy,
            Err(why) => return string(&format!("Failed to append {what}: {why}.")),
        };
        match peer::with::<CommandBuffer, _>(raw, |commands| commands.copy(copy, reads, kept)) {
            Some(Ok(())) => args::null(),
            Some(Err(why)) => string(&why),
            None => string(&format!("Failed to append {what}")),
        }
    }
}

/// `Handle Function(Pointer<Void>, Pointer<Void>, Int, Int, Pointer<Void>,
/// Int, Int, Int, Int, Int, Int)`: null, or why nothing was copied.
#[no_mangle]
#[allow(clippy::too_many_arguments)]
pub extern "C" fn InternalFlutterGpu_CommandBuffer_CopyBufferToTexture(
    command_buffer: *mut c_void,
    source: *mut c_void,
    source_offset_in_bytes: c_int,
    source_length_in_bytes: c_int,
    destination: *mut c_void,
    destination_x: c_int,
    destination_y: c_int,
    destination_width: c_int,
    destination_height: c_int,
    mip_level: c_int,
    slice: c_int,
) -> sys::Dart_Handle {
    // SAFETY: a Handle-result native: isolate current, scope open, with the
    // VM's pointers for the receiver, the buffer and the texture.
    guard(unsafe { args::null() }, || unsafe {
        let what = "copyBufferToTexture";
        let (Some(buffer), Some(texture)) =
            (super::buffer::of(source), super::texture::of(destination))
        else {
            return string(&format!("Failed to append {what}"));
        };
        let made = super::copy::buffer_to_texture(
            &buffer,
            i64::from(source_offset_in_bytes),
            i64::from(source_length_in_bytes),
            &texture,
            (
                i64::from(destination_x),
                i64::from(destination_y),
                i64::from(destination_width),
                i64::from(destination_height),
            ),
            i64::from(mip_level),
            i64::from(slice),
        );
        copy(command_buffer, what, made, None, vec![buffer, texture])
    })
}

/// `Handle Function(Pointer<Void>, Pointer<Void>, Int, Int, Int, Int,
/// Pointer<Void>, Int)`.
///
/// The bytes are in the buffer once the device has finished the command
/// buffer: a later write to them, and a draw that reads them, come after.
#[no_mangle]
#[allow(clippy::too_many_arguments)]
pub extern "C" fn InternalFlutterGpu_CommandBuffer_CopyTextureToBuffer(
    command_buffer: *mut c_void,
    source: *mut c_void,
    source_x: c_int,
    source_y: c_int,
    source_width: c_int,
    source_height: c_int,
    destination: *mut c_void,
    destination_offset_in_bytes: c_int,
) -> sys::Dart_Handle {
    // SAFETY: as `InternalFlutterGpu_CommandBuffer_CopyBufferToTexture`.
    guard(unsafe { args::null() }, || unsafe {
        let what = "copyTextureToBuffer";
        let (Some(texture), Some(buffer)) =
            (super::texture::of(source), super::buffer::of(destination))
        else {
            return string(&format!("Failed to append {what}"));
        };
        let made = super::copy::texture_to_buffer(
            &texture,
            (
                i64::from(source_x),
                i64::from(source_y),
                i64::from(source_width),
                i64::from(source_height),
            ),
            &buffer,
            i64::from(destination_offset_in_bytes),
        );
        let kept: Vec<Arc<dyn Any + Send + Sync>> = vec![texture.clone(), buffer];
        copy(command_buffer, what, made, Some(&texture), kept)
    })
}

/// `Handle Function(Pointer<Void>, Pointer<Void>, Pointer<Void>, Int, Int,
/// Int, Int, Int, Int)`.
#[no_mangle]
#[allow(clippy::too_many_arguments)]
pub extern "C" fn InternalFlutterGpu_CommandBuffer_CopyTextureToTexture(
    command_buffer: *mut c_void,
    source: *mut c_void,
    destination: *mut c_void,
    source_x: c_int,
    source_y: c_int,
    source_width: c_int,
    source_height: c_int,
    destination_x: c_int,
    destination_y: c_int,
) -> sys::Dart_Handle {
    // SAFETY: as `InternalFlutterGpu_CommandBuffer_CopyBufferToTexture`.
    guard(unsafe { args::null() }, || unsafe {
        let what = "copyTextureToTexture";
        let (Some(from), Some(to)) = (super::texture::of(source), super::texture::of(destination))
        else {
            return string(&format!("Failed to append {what}"));
        };
        let made = super::copy::texture_to_texture(
            &from,
            &to,
            (
                i64::from(source_x),
                i64::from(source_y),
                i64::from(source_width),
                i64::from(source_height),
            ),
            (i64::from(destination_x), i64::from(destination_y)),
        );
        let kept: Vec<Arc<dyn Any + Send + Sync>> = vec![from.clone(), to];
        copy(command_buffer, what, made, Some(&from), kept)
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gpu::buffer::Buffer;
    use crate::gpu::copy::{buffer_to_texture, texture_to_buffer, texture_to_texture};
    use crate::gpu::texture::{Kind, Storage, TextureSpec};

    fn commands() -> CommandBuffer {
        CommandBuffer {
            items: Vec::new(),
            passes: 0,
            copies: 0,
            shared: Commands::new(),
            submitted: false,
            presents: Vec::new(),
        }
    }

    fn texture(id: u64) -> Arc<Texture> {
        Texture::of_spec(
            id,
            TextureSpec {
                storage: Storage::DevicePrivate,
                // r8g8b8a8UNormInt
                format: 4,
                width: 4,
                height: 4,
                samples: 1,
                kind: Kind::Texture2D,
                render_target: false,
                shader_read: true,
                mip_levels: 1,
                zeroed: false,
            },
        )
    }

    fn unshown(commands: &CommandBuffer) -> Vec<bool> {
        commands
            .items
            .iter()
            .map(|item| match item {
                Item::Copy(copied) => copied.unshown.is_some(),
                Item::Pass(_) => false,
            })
            .collect()
    }

    /// An indexed draw is checked against what its index buffer holds when
    /// the command buffer is submitted, in the order of its passes and
    /// copies: a copy that fills the buffer before the pass leaves it
    /// nothing known, and one after the pass does not (#132).
    #[test]
    fn an_indexed_draw_is_asked_of_in_its_place() {
        let indices = Buffer::of_indices(1, 256, 0, &[0, 0, 1, 0, 2, 0]);
        let source = texture(2);
        let fill = || texture_to_buffer(&source, (0, 0, 4, 4), &indices, 64).unwrap();
        let pass = |offset, vertices| {
            Item::Pass(Arc::new(Mutex::new(Recording::reading(
                &indices, offset, 6, vertices,
            ))))
        };

        let mut drawn = commands();
        drawn.items.push(pass(0, 3));
        assert!(!drawn.reads_past_its_vertices());
        drawn.items.push(pass(0, 2));
        assert!(drawn.reads_past_its_vertices(), "index 2 of two vertices");

        // Filled from byte 64 on: a read before that is as it was, after
        // the copy or before it.
        let mut filled = commands();
        filled.copy(fill(), Some(&source), Vec::new()).unwrap();
        filled.items.push(pass(0, 3));
        assert!(!filled.reads_past_its_vertices());
        // A read of what the copy fills, recorded before the copy and
        // after it.
        indices.overwrite(64, &[0; 6]);
        let mut before = commands();
        before.items.push(pass(64, 3));
        before.copy(fill(), Some(&source), Vec::new()).unwrap();
        assert!(!before.reads_past_its_vertices());
        let mut after = commands();
        after.copy(fill(), Some(&source), Vec::new()).unwrap();
        after.items.push(pass(64, 3));
        assert!(after.reads_past_its_vertices());

        // Sent, the copy leaves what it fills unknown to every command
        // buffer after it, and what lies before that as it was.
        let kept: Vec<Arc<dyn Any + Send + Sync>> = vec![source.clone(), indices.clone()];
        let mut sent = commands();
        sent.copy(fill(), Some(&source), kept).unwrap();
        assert!(!before.reads_past_its_vertices());
        for item in &sent.items {
            if let Item::Copy(copied) = item {
                copied.fills();
            }
        }
        let mut later = commands();
        later.items.push(pass(64, 3));
        assert!(later.reads_past_its_vertices());
        later.items.clear();
        later.items.push(pass(0, 3));
        assert!(!later.reads_past_its_vertices());
    }

    /// A copy that reads a texture needs it to hold something by the time
    /// it is carried out: what an earlier copy of the same command buffer
    /// writes does at once, what a later one writes does not, and what
    /// nothing in the command buffer has written is asked of at the
    /// submit.
    #[test]
    fn a_copy_reads_what_holds_something_by_then() {
        let buffer = Buffer::of_size(1, 256);
        let (first, second, third) = (texture(2), texture(3), texture(4));
        let whole = (0, 0, 4, 4);
        let into = |t: &Arc<Texture>| buffer_to_texture(&buffer, 0, 64, t, whole, 0, 0).unwrap();
        let out_of = |t: &Arc<Texture>| texture_to_buffer(t, whole, &buffer, 0).unwrap();

        let mut commands = commands();
        // Read before anything writes it, then written, then read again.
        commands
            .copy(out_of(&first), Some(&first), Vec::new())
            .unwrap();
        commands.copy(into(&first), None, Vec::new()).unwrap();
        commands
            .copy(out_of(&first), Some(&first), Vec::new())
            .unwrap();
        // One texture into another: the source is read, and the other is
        // written, which a copy after it may read.
        let across = texture_to_texture(&first, &second, whole, (0, 0)).unwrap();
        commands.copy(across, Some(&first), Vec::new()).unwrap();
        commands
            .copy(out_of(&second), Some(&second), Vec::new())
            .unwrap();
        commands
            .copy(out_of(&third), Some(&third), Vec::new())
            .unwrap();
        assert_eq!(unshown(&commands), [true, false, false, false, false, true]);
        assert_eq!(commands.copies, 6);

        // Its second level written is not its first: a copy reads level 0.
        let leveled = Texture::of_spec(
            5,
            TextureSpec {
                mip_levels: 2,
                ..texture(5).spec
            },
        );
        commands
            .copy(
                buffer_to_texture(&buffer, 0, 16, &leveled, (0, 0, 2, 2), 1, 0).unwrap(),
                None,
                Vec::new(),
            )
            .unwrap();
        commands
            .copy(out_of(&leveled), Some(&leveled), Vec::new())
            .unwrap();
        assert!(unshown(&commands)[7], "level 1 written, level 0 read");

        // Written by another command buffer's submit, the third holds
        // something. A copy made after that is asked of it at the submit
        // all the same: the device may yet refuse that submit (#147).
        third.now_holds_something();
        commands
            .copy(out_of(&third), Some(&third), Vec::new())
            .unwrap();
        assert!(unshown(&commands)[8]);
        let Some(Item::Copy(last)) = commands.items.last() else {
            panic!("a copy");
        };
        let (read, level, slice) = last.unshown.as_ref().unwrap();
        assert!(read.holds(*level, *slice), "and is shown to hold it");

        commands.submitted = true;
        assert!(commands.copy(into(&first), None, Vec::new()).is_err());
    }

    /// A command buffer holds so many copies and no more, and each is
    /// counted as waiting until it goes with its command buffer.
    #[test]
    fn copies_are_counted_and_held_to_a_number() {
        let buffer = Buffer::of_size(1, 256);
        let target = texture(2);
        let copy = buffer_to_texture(&buffer, 0, 64, &target, (0, 0, 4, 4), 0, 0).unwrap();
        let mut commands = commands();
        for _ in 0..MAX_COPIES {
            commands.copy(copy, None, Vec::new()).unwrap();
        }
        assert!(commands.copy(copy, None, Vec::new()).is_err(), "one more");
        assert_eq!(commands.items.len(), MAX_COPIES);
        // Other tests record and let go of draws as this runs, and none
        // holds as many as this: counted while they wait.
        assert!(crate::gpu::unsubmitted_draws() >= MAX_COPIES);
        drop(commands);
    }
}
