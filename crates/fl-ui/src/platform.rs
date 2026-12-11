//! `PlatformConfigurationNativeApi`: the dispatcher's way out to the engine.

use std::sync::atomic::{AtomicI32, AtomicI64, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use fl_dart_ffi::{args, guard, peer, sys};

use crate::compositing::Scene;
use crate::image::ImageData;
use crate::system;

/// One `FlutterView.render`: a scene for a view, at a size in physical
/// pixels.
#[derive(Debug, Clone)]
pub struct Frame {
    pub view_id: i64,
    pub width: f64,
    pub height: f64,
    pub scene: Arc<Scene>,
}

type FrameSink = Box<dyn FnMut(Frame) + Send>;

/// Where [`render`] sends frames. One per process: the VM is (fl-dart-vm's
/// `Vm`), and so is the engine that owns its root isolate.
static FRAME_SINK: Mutex<Option<FrameSink>> = Mutex::new(None);

/// Sets where rendered frames go. The sink runs on the UI thread, inside the
/// `Render` native, and must not call this again (the slot is locked).
pub fn set_frame_sink(sink: impl FnMut(Frame) + Send + 'static) {
    *FRAME_SINK.lock().unwrap_or_else(|e| e.into_inner()) = Some(Box::new(sink));
}

type FrameScheduler = Box<dyn Fn() + Send>;

/// What [`schedule_frame`] calls: the shell's vsync request.
static FRAME_SCHEDULER: Mutex<Option<FrameScheduler>> = Mutex::new(None);

/// View 0's device pixel ratio, as `f64` bits: what `drawShadow` scales its
/// elevation by.
static DPR: AtomicU64 = AtomicU64::new(0x3FF0_0000_0000_0000);

/// Sets the device pixel ratio `drawShadow` reads, the implicit view's, as
/// the engine reads it from view 0's metrics. 1 until set.
pub fn set_device_pixel_ratio(dpr: f64) {
    let dpr = if dpr.is_finite() && dpr > 0.0 {
        dpr
    } else {
        1.0
    };
    DPR.store(dpr.to_bits(), Ordering::Relaxed);
}

pub(crate) fn device_pixel_ratio() -> f64 {
    f64::from_bits(DPR.load(Ordering::Relaxed))
}

/// Sets what `PlatformDispatcher.scheduleFrame` asks for a frame through.
/// It runs on the UI thread, inside the `ScheduleFrame` native, and must not
/// call this again (the slot is locked).
pub fn set_frame_scheduler(schedule: impl Fn() + Send + 'static) {
    *FRAME_SCHEDULER.lock().unwrap_or_else(|e| e.into_inner()) = Some(Box::new(schedule));
}

/// `Int64 Function()`. The framework caches it (`RootIsolateToken.instance`)
/// and takes 0 to mean a background isolate, whose messenger then throws.
pub(crate) extern "C" fn get_root_isolate_token() -> i64 {
    static NEXT: AtomicI64 = AtomicI64::new(1);
    guard(1, || NEXT.fetch_add(1, Ordering::Relaxed))
}

/// `Void Function(Handle name, Bool listening)`.
pub(crate) extern "C" fn send_channel_update(_name: sys::Dart_Handle, _listening: bool) {}

/// `Handle Function(Handle name, Handle callback, Handle data)`. Null is
/// success; a returned String is thrown as an error.
///
/// Seven channels are answered:
/// * `flutter/assets`: the data is an asset key as UTF-8; the answer is the
///   asset's bytes from the bundle [`crate::set_asset_bundle`] set, or null,
///   which the framework reads as not found. Every request is answered,
///   found or not (brief M3 §15)
/// * `flutter/restoration` `get`, which `MaterialApp` awaits before its
///   first frame when it has a restoration scope. The answer is a successful
///   method result of null, no restoration data; an empty reply would mean
///   no handler, and the framework would throw
/// * `flutter/keyboard` `getKeyboardState`, which `HardwareKeyboard` asks
///   as the binding starts: the keys the framework has been told are down
///   ([`crate::key`]), a map of physical key to logical key
/// * `flutter/textinput`, the text input handler's ([`crate::text_input`]):
///   which field has the keyboard, what is in it, where it is. A method
///   the Linux embedder does not implement is answered with null, which
///   the framework's optional channel reads as no such method
/// * `flutter/platform`'s clipboard methods ([`crate::clipboard`]) and its
///   system methods ([`crate::system`]): sounds, the app's readiness, and
///   leaving, which may wait for the framework's own answer
/// * `flutter/mousecursor` ([`crate::mouse_cursor`]): the cursor a
///   `MouseRegion` asks for, shown by the platform if it has one
/// * `url_launcher_linux`'s pigeon channels, and before 3.2.0 its method
///   channel ([`crate::url_launcher`]): a plugin whose Linux side is C,
///   answered here by the platform's launcher
///
/// Every other message, on these channels or any other, is answered with an
/// empty reply, as the Linux embedder answers a channel it has no handler
/// for and a method its handler does not have: an `OptionalMethodChannel`
/// reads it as null, any other as `MissingPluginException`. Unanswered, the
/// framework's `await` on a haptic or an orientation would never return.
///
/// Replies are asynchronous, as the engine's are: queued here and delivered
/// by [`deliver_replies`], which the shell's loop calls between steps.
pub(crate) extern "C" fn send_platform_message(
    name: sys::Dart_Handle,
    callback: sys::Dart_Handle,
    data: sys::Dart_Handle,
) -> sys::Dart_Handle {
    // SAFETY: a native with Handle parameters runs with an isolate current
    // and a scope open. Made first so a panic below still returns a handle.
    let null = unsafe { args::null() };
    guard(null, || {
        // SAFETY: as above; the three are live handles.
        let (name, bytes) = unsafe { (args::string(name), args::bytes(data)) };
        let reply = match name.as_deref() {
            Some("flutter/assets") => Some(
                bytes
                    .as_deref()
                    .and_then(|k| std::str::from_utf8(k).ok())
                    .and_then(crate::buffer::load_asset)
                    .map_or(ReplyArg::Null, ReplyArg::Bytes),
            ),
            Some("flutter/restoration")
                if bytes.as_deref().and_then(method_name) == Some("get") =>
            {
                Some(ReplyArg::Bytes(RESULT_NULL.to_vec()))
            }
            Some("flutter/keyboard")
                if bytes.as_deref().and_then(method_name) == Some("getKeyboardState") =>
            {
                Some(ReplyArg::Bytes(crate::key::keyboard_state_reply()))
            }
            Some(crate::text_input::TEXT_INPUT_CHANNEL) => Some(
                crate::text_input::handle_call(bytes.as_deref())
                    .map_or(ReplyArg::Null, ReplyArg::Bytes),
            ),
            Some(crate::mouse_cursor::MOUSE_CURSOR_CHANNEL) => Some(
                crate::mouse_cursor::handle_call(bytes.as_deref())
                    .map_or(ReplyArg::Null, ReplyArg::Bytes),
            ),
            Some("flutter/platform") => match crate::clipboard::handle_call(bytes.as_deref()) {
                Some(reply) => Some(ReplyArg::Bytes(reply)),
                None => match crate::system::handle_call(bytes.as_deref()) {
                    Some(system::Answer::Reply(reply)) => Some(ReplyArg::Bytes(reply)),
                    Some(system::Answer::AskFramework) => {
                        // SAFETY: as above; callback is a live handle.
                        let callback = unsafe {
                            (!sys::Dart_IsNull(callback)).then(|| Persistent::new(callback))
                        };
                        system::ask_framework(callback);
                        // Answered when the framework has.
                        None
                    }
                    None => Some(ReplyArg::Null),
                },
            },
            // `url_launcher_linux`'s two calls, answered by the platform's
            // launcher ([`crate::url_launcher`]); every other channel with an
            // empty reply, as the Linux embedder answers one with no handler.
            other => match other
                .and_then(|channel| crate::url_launcher::handle(channel, bytes.as_deref()))
            {
                Some(crate::url_launcher::Answer::Reply(reply)) => Some(ReplyArg::Bytes(reply)),
                Some(crate::url_launcher::Answer::Launch(url, protocol)) => {
                    // Answered when the launch is over, from whichever thread
                    // says so, and only into the isolate that asked.
                    // SAFETY: as above; callback is a live handle.
                    let kept =
                        unsafe { (!sys::Dart_IsNull(callback)).then(|| Persistent::new(callback)) };
                    let generation = generation();
                    // Counted until it is answered, so the loop does not end
                    // with the app still awaiting it ([`awaiting_replies`]).
                    let counted = OffThread::begin();
                    crate::url_launcher::launch(&url, protocol, move |reply| {
                        if let Some(callback) = kept {
                            queue_persistent_in(generation, callback, ReplyArg::Bytes(reply));
                        }
                        drop(counted);
                        wake_for_replies();
                    });
                    None
                }
                None => Some(ReplyArg::Null),
            },
        };
        if let Some(reply) = reply {
            // SAFETY: as above; callback is a live handle.
            unsafe { queue_reply(callback, reply) };
        }
        null
    })
}

type ResponseSink = Box<dyn Fn(i64, Option<Vec<u8>>) + Send>;

/// Where the framework's responses to the engine's messages go: the shell,
/// which owns the response ids.
static RESPONSE_SINK: Mutex<Option<ResponseSink>> = Mutex::new(None);

/// Sets what takes the framework's response to a message the engine sent
/// with `_dispatchPlatformMessage`: the message's response id, and the
/// response's bytes, `None` for a null response. The sink runs on the UI
/// thread, inside the `RespondToPlatformMessage` native, and must not call
/// this again (the slot is locked).
pub fn set_response_sink(sink: impl Fn(i64, Option<Vec<u8>>) + Send + 'static) {
    *RESPONSE_SINK.lock().unwrap_or_else(|e| e.into_inner()) = Some(Box::new(sink));
}

/// `Void Function(IntPtr responseId, Handle data)`: the framework's answer
/// to a message the engine dispatched. Id 0 is a message that wanted none,
/// as the engine's `RespondToPlatformMessage` reads it; null data is an
/// empty response (`CompleteEmpty`), not the same as no bytes.
pub(crate) extern "C" fn respond_to_platform_message(response_id: isize, data: sys::Dart_Handle) {
    guard((), || {
        if response_id == 0 {
            return;
        }
        // SAFETY: a native with a Handle parameter runs with an isolate
        // current and a scope open; data is a live handle.
        let bytes = unsafe { args::bytes(data) };
        if let Some(sink) = RESPONSE_SINK
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
        {
            sink(response_id as i64, bytes);
        }
    });
}

/// A `StandardMethodCodec` success envelope holding null: the result byte 0,
/// then `StandardMessageCodec`'s null.
const RESULT_NULL: [u8; 2] = [0, 0];

/// The method name of a `StandardMethodCodec` method call: its first value,
/// a string (type 7, a one-byte length below 254, UTF-8). `None` for
/// anything else.
fn method_name(call: &[u8]) -> Option<&str> {
    let (&[7, len], rest) = call.split_first_chunk::<2>()? else {
        return None;
    };
    if len >= 254 {
        return None;
    }
    std::str::from_utf8(rest.get(..usize::from(len))?).ok()
}

/// What a reply calls its callback with.
pub(crate) enum ReplyArg {
    Null,
    /// The `void` type object: what the engine passes a `_Callback<void>`
    /// to mean success (`Dart_TypeVoid`), since `_futurize` reads null as
    /// failure.
    Void,
    /// A new `ByteData`.
    Bytes(Vec<u8>),
    Int(i64),
    Bool(bool),
    /// `getNextFrame`'s three: a new `_Image`, its duration in ms, and "".
    Frame(Arc<ImageData>, u32),
    /// `getNextFrame`'s three on failure: null, 0, and why.
    FrameError(String),
    /// A new `_Image`: what `toImage`'s callback is given.
    Image(Arc<ImageData>),
    /// `toByteData`'s two: a new `Uint8List` and null, or null and why.
    BytesOrError(Result<Vec<u8>, String>),
}

/// A persistent handle to a callback, kept from the native that was given
/// it until its reply is delivered.
pub(crate) struct Persistent(sys::Dart_PersistentHandle);

impl Persistent {
    /// # Safety
    /// The isolate is current with an API scope open; `h` is a live handle.
    pub(crate) unsafe fn new(h: sys::Dart_Handle) -> Persistent {
        // SAFETY: per this function's contract; deleted by deliver_replies,
        // or with the isolate.
        Persistent(unsafe { sys::Dart_NewPersistentHandle(h) })
    }
}

impl Persistent {
    /// Lets go of a callback that will never be called.
    ///
    /// # Safety
    /// The isolate it was made in is current.
    pub(crate) unsafe fn delete(self) {
        // SAFETY: per this function's contract; made by `new`, and deleted
        // nowhere else, since this takes it.
        unsafe { sys::Dart_DeletePersistentHandle(self.0) }
    }
}

// SAFETY: a Persistent is made on the UI thread with the isolate current,
// and only dereferenced by deliver_replies, whose contract is the same
// thread and isolate. Moving the pointer between is never touching it.
unsafe impl Send for Persistent {}

/// A reply waiting to be delivered: the response callback, kept alive, and
/// what to call it with.
struct Reply {
    callback: Persistent,
    arg: ReplyArg,
}

/// Queues `arg` for `callback`, to be delivered between loop steps. A null
/// callback is nothing to answer.
///
/// # Safety
/// A Handle-parameter native: isolate current, scope open; `callback` is a
/// live handle.
pub(crate) unsafe fn queue_reply(callback: sys::Dart_Handle, arg: ReplyArg) {
    // SAFETY: per this function's contract.
    unsafe {
        if sys::Dart_IsNull(callback) {
            return;
        }
        queue_persistent(Persistent::new(callback), arg);
    }
}

/// Replies to platform messages being made off the UI thread: a URL being
/// opened, whose answer comes when its opener exits.
static OFF_THREAD: AtomicUsize = AtomicUsize::new(0);

/// One reply counted in [`OFF_THREAD`] until it is dropped: answered, or
/// let go unanswered by a launcher that broke its word, which still has the
/// loop free to end.
pub(crate) struct OffThread;

impl OffThread {
    pub(crate) fn begin() -> OffThread {
        OFF_THREAD.fetch_add(1, Ordering::AcqRel);
        OffThread
    }
}

impl Drop for OffThread {
    fn drop(&mut self) {
        OFF_THREAD.fetch_sub(1, Ordering::AcqRel);
    }
}

/// Whether a reply is still to come from another thread, a decode's or a
/// platform message's: the loop must not end while one is, as nothing else
/// may be left alive to keep it running and the app is awaiting it.
pub fn awaiting_replies() -> bool {
    crate::image::awaiting_decodes()
        || OFF_THREAD.load(Ordering::Acquire) > 0
        // A submission's callback, still waiting for the device or queued
        // and not yet called. Asked in that order: a finished one is queued
        // before it stops being counted, so one of the two always says so.
        || crate::gpu::awaited_submissions() > 0
        || !REPLIES.lock().unwrap_or_else(|e| e.into_inner()).is_empty()
}

/// Queues `arg` for a callback already kept.
pub(crate) fn queue_persistent(callback: Persistent, arg: ReplyArg) {
    REPLIES
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .push(Reply { callback, arg });
}

/// Which isolate's replies are being queued: counted up by
/// [`discard_replies`], as each isolate's are let go.
static GENERATION: AtomicU64 = AtomicU64::new(0);

/// The isolate whose replies are being queued now, for a callback kept
/// across steps: [`queue_persistent_in`] drops it if that isolate is gone.
pub(crate) fn generation() -> u64 {
    GENERATION.load(Ordering::Acquire)
}

/// [`queue_persistent`], for a callback kept since `generation`. One whose
/// isolate is gone is dropped, not delivered to the next: the VM freed its
/// handle with that isolate.
pub(crate) fn queue_persistent_in(generation: u64, callback: Persistent, arg: ReplyArg) {
    let mut replies = REPLIES.lock().unwrap_or_else(|e| e.into_inner());
    // Checked under the lock discard_replies counts under.
    if GENERATION.load(Ordering::Acquire) == generation {
        replies.push(Reply { callback, arg });
    }
}

static REPLIES: Mutex<Vec<Reply>> = Mutex::new(Vec::new());

static REPLY_WAKER: Mutex<Option<Box<dyn Fn() + Send>>> = Mutex::new(None);

/// Sets what wakes the UI loop when a reply arrives from another thread: a
/// finished decode. Replies queued on the UI thread need no waking.
pub fn set_reply_waker(wake: impl Fn() + Send + 'static) {
    *REPLY_WAKER.lock().unwrap_or_else(|e| e.into_inner()) = Some(Box::new(wake));
}

/// Wakes the UI loop for a reply, from any thread.
pub(crate) fn wake_for_replies() {
    if let Some(wake) = REPLY_WAKER
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .as_ref()
    {
        wake();
    }
}

/// Whether a reply is waiting for [`deliver_replies`]: a platform message's
/// or a finished decode's.
pub fn has_pending_replies() -> bool {
    !REPLIES.lock().unwrap_or_else(|e| e.into_inner()).is_empty() || crate::image::has_done()
}

/// Calls each waiting reply's response callback with its data, in the order
/// the messages were sent. The microtasks that completes are the caller's
/// to run. An exception a callback leaves uncaught is the error; the replies
/// after it are still delivered.
///
/// # Safety
/// The isolate that sent the messages is current on this thread, with an API
/// scope open.
pub unsafe fn deliver_replies() -> Result<(), String> {
    crate::image::take_done();
    let replies = std::mem::take(&mut *REPLIES.lock().unwrap_or_else(|e| e.into_inner()));
    let mut first_error = None;
    for r in replies {
        // SAFETY: per this function's contract; the handle was made by
        // Persistent::new in this isolate and is deleted only here.
        unsafe {
            let callback = sys::Dart_HandleFromPersistent(r.callback.0);
            let mut args3 = [
                args::null(),
                sys::Dart_NewInteger(0),
                sys::Dart_EmptyString(),
            ];
            let one = match &r.arg {
                ReplyArg::Bytes(d) => Some(args::new_byte_data(d)),
                ReplyArg::Int(n) => Some(sys::Dart_NewInteger(*n)),
                ReplyArg::Bool(b) => Some(sys::Dart_NewBoolean(*b)),
                ReplyArg::Null => Some(args::null()),
                ReplyArg::Void => Some(sys::Dart_TypeVoid()),
                ReplyArg::Image(image) => {
                    Some(crate::image::new_image(image).unwrap_or_else(|e| {
                        eprintln!("fl-ui: toImage: {e}");
                        args::null()
                    }))
                }
                ReplyArg::Frame(image, ms) => {
                    match crate::image::new_image(image) {
                        Ok(h) => {
                            args3[0] = h;
                            args3[1] = sys::Dart_NewInteger(i64::from(*ms));
                        }
                        Err(e) => args3[2] = error_string(&e),
                    }
                    None
                }
                ReplyArg::FrameError(e) => {
                    args3[2] = error_string(e);
                    None
                }
                ReplyArg::BytesOrError(_) => None,
            };
            let result = match (&r.arg, one) {
                (ReplyArg::BytesOrError(read), _) => {
                    let mut two = match read {
                        Ok(bytes) => [args::new_u8s(bytes), args::null()],
                        Err(e) => [args::null(), error_string(e)],
                    };
                    sys::Dart_InvokeClosure(callback, 2, two.as_mut_ptr())
                }
                (_, Some(a)) => {
                    let mut a = [a];
                    sys::Dart_InvokeClosure(callback, 1, a.as_mut_ptr())
                }
                (_, None) => sys::Dart_InvokeClosure(callback, 3, args3.as_mut_ptr()),
            };
            sys::Dart_DeletePersistentHandle(r.callback.0);
            // A submission's callback is the application's own closure,
            // called with nothing between: what it throws is said, as the
            // engine says it, and is no reason to end the run.
            if sys::Dart_IsError(result) && matches!(r.arg, ReplyArg::Bool(_)) {
                let msg = sys::Dart_GetError(result);
                if !msg.is_null() {
                    eprintln!(
                        "fl-ui: a Flutter GPU completion callback: {}",
                        std::ffi::CStr::from_ptr(msg).to_string_lossy()
                    );
                }
                continue;
            }
            if sys::Dart_IsError(result) && first_error.is_none() {
                let msg = sys::Dart_GetError(result);
                first_error = Some(if msg.is_null() {
                    "a platform message reply callback failed".to_owned()
                } else {
                    std::ffi::CStr::from_ptr(msg).to_string_lossy().into_owned()
                });
            }
        }
    }
    first_error.map_or(Ok(()), Err)
}

/// A Dart String of `s`.
///
/// # Safety
/// The isolate is current with an API scope open.
unsafe fn error_string(s: &str) -> sys::Dart_Handle {
    let s = std::ffi::CString::new(s).unwrap_or_default();
    // SAFETY: per this function's contract.
    unsafe { sys::Dart_NewStringFromCString(s.as_ptr()) }
}

/// Drops waiting replies without delivering them, for when their isolate is
/// gone: the VM freed their handles with it. Decodes for it are dropped
/// too, queued or finishing.
pub fn discard_replies() {
    let mut replies = REPLIES.lock().unwrap_or_else(|e| e.into_inner());
    GENERATION.fetch_add(1, Ordering::AcqRel);
    replies.clear();
    drop(replies);
    crate::image::end_generation();
    crate::gpu::end_generation();
}

/// `Handle Function()`: the route the app starts at. `/`, the engine's
/// default when the embedder names none (`Settings::route`).
pub(crate) extern "C" fn default_route_name() -> sys::Dart_Handle {
    // SAFETY: a Handle-result native: isolate current, scope open.
    unsafe { sys::Dart_NewStringFromCString(c"/".as_ptr()) }
}

/// `Void Function(Handle locale)`: the locale the app resolved, for the
/// platform's use. No platform here wants it.
pub(crate) extern "C" fn set_application_locale(_locale: sys::Dart_Handle) {}

/// `Void Function(Int64 viewId, Int64 state, Int64 direction)`: the
/// framework telling the platform where focus moved. One view, no platform
/// focus to move.
pub(crate) extern "C" fn request_view_focus_change(_view_id: i64, _state: i64, _direction: i64) {}

/// `Void Function(Bool)`.
pub(crate) extern "C" fn set_semantics_tree_enabled(_enabled: bool) {}

/// The Dart performance mode the app asked for last: `DartPerformanceMode`'s
/// index, 0 balanced, 1 latency, 2 throughput, 3 memory. The engine keeps
/// it process-wide (`current_performance_mode_`); here it is reset with
/// each isolate ([`reset_performance_mode`]), whose heap it is the mode of.
static PERFORMANCE_MODE: AtomicI32 = AtomicI32::new(0);

/// `Int Function(Int)`: the VM's performance mode set to `mode`, as
/// `PlatformConfigurationNativeApi::RequestDartPerformanceMode` sets it,
/// and the mode before returned. The framework asks for latency around a
/// route's transition and for balanced after. A mode past the four is
/// refused, the mode unchanged and returned: the VM takes the enum as is.
pub(crate) extern "C" fn request_dart_performance_mode(mode: i32) -> i32 {
    guard(PERFORMANCE_MODE.load(Ordering::Relaxed), || {
        if !(0..=3).contains(&mode) {
            eprintln!("fl-ui: RequestDartPerformanceMode: no mode {mode}");
            return PERFORMANCE_MODE.load(Ordering::Relaxed);
        }
        PERFORMANCE_MODE.store(mode, Ordering::Relaxed);
        // Dart_PerformanceMode wraps the C enum, which is unsigned under the
        // 64-bit Linux and macOS ABIs and signed under Windows MSVC; cast with
        // the same per-target predicates fl-dart-sys uses to pick the bindings,
        // so the two cannot drift. On any other target fl-dart-sys's own
        // compile_error! fires; this one keeps the failure here as clear,
        // rather than a bare "cannot find value `raw`" on top of it.
        #[cfg(not(any(
            all(
                any(target_os = "linux", target_os = "macos"),
                target_pointer_width = "64"
            ),
            all(
                target_os = "windows",
                target_env = "msvc",
                target_pointer_width = "64"
            )
        )))]
        compile_error!(
            "request_dart_performance_mode: Dart_PerformanceMode's signedness \
             is known only for the targets fl-dart-sys ships bindings for \
             (64-bit Linux, macOS and Windows MSVC); add this target's cast \
             alongside fl-dart-sys's bindings"
        );
        #[cfg(all(
            any(target_os = "linux", target_os = "macos"),
            target_pointer_width = "64"
        ))]
        let raw = mode as std::ffi::c_uint;
        #[cfg(all(
            target_os = "windows",
            target_env = "msvc",
            target_pointer_width = "64"
        ))]
        let raw = mode as std::ffi::c_int;
        // SAFETY: a native: the isolate is current, as the VM's call
        // requires; the mode is one of its four.
        let before = unsafe { sys::Dart_SetPerformanceMode(sys::Dart_PerformanceMode(raw)) };
        before.0 as i32
    })
}

/// Whether the app is in the latency mode, in which the engine tells the
/// VM of no idle time (`RuntimeController::NotifyIdle`): a collection then
/// would be the pause the app asked to be spared.
pub fn latency_mode() -> bool {
    PERFORMANCE_MODE.load(Ordering::Relaxed) == 1
}

/// The balanced mode, for a new isolate: the VM's own until it is asked.
pub fn reset_performance_mode() {
    PERFORMANCE_MODE.store(0, Ordering::Relaxed);
}

/// `Void Function()`, a leaf call: asks for `_beginFrame` and `_drawFrame`
/// at the next vsync. Without a scheduler set, nothing.
pub(crate) extern "C" fn schedule_frame() {
    guard((), || {
        if let Some(schedule) = FRAME_SCHEDULER
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
        {
            schedule();
        }
    });
}

/// `Void Function(Bool)`.
pub(crate) extern "C" fn set_needs_report_timings(_needed: bool) {}

/// `Void Function()`. The engine drops its caches, offscreen render targets
/// among them, so that one test's do not reach the next; an application is
/// told not to call it. Nothing is dropped here: what the raster thread
/// keeps is keyed by what is drawn, and is the same whichever test drew it.
pub(crate) extern "C" fn reset_internal_state() {}

/// `Void Function()`. A frame scheduled during the warm-up frame stays
/// pending with the scheduler and is begun at the next vsync, so nothing is
/// left to do here.
pub(crate) extern "C" fn end_warm_up_frame() {}

/// `Void Function(Int64 viewId, Pointer<Void> scene, Double width, Double height)`.
pub(crate) extern "C" fn render(
    view_id: i64,
    scene: *mut std::ffi::c_void,
    width: f64,
    height: f64,
) {
    guard((), || {
        // SAFETY: scene is the Scene argument's native field.
        let Some(scene) = (unsafe { peer::with::<Arc<Scene>, _>(scene, |s| Arc::clone(s)) }) else {
            eprintln!("fl-ui: render: not a live Scene");
            return;
        };
        let frame = Frame {
            view_id,
            width,
            height,
            scene,
        };
        if let Some(sink) = FRAME_SINK
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .as_mut()
        {
            sink(frame);
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_performance_mode_past_the_four_is_refused() {
        // Refused before the VM is called: none is needed here.
        reset_performance_mode();
        assert_eq!(request_dart_performance_mode(4), 0);
        assert_eq!(request_dart_performance_mode(-1), 0);
        assert!(!latency_mode());
    }

    #[test]
    fn method_names_are_read_from_standard_method_calls() {
        // MethodCall('get') as StandardMethodCodec writes it: the name, then
        // null arguments.
        assert_eq!(method_name(&[7, 3, b'g', b'e', b't', 0]), Some("get"));
        assert_eq!(method_name(&[7, 3, b'g', b'e']), None);
        assert_eq!(method_name(&[3, 1, 0, 0, 0]), None);
        assert_eq!(method_name(&[]), None);
    }
}
