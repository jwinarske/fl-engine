//! The UI thread's loop (brief M2 §5): the isolate's messages as they
//! arrive, and a frame at each vsync the framework asks for.
//!
//! A frame is the engine's sequence (`Animator::BeginFrame`, then
//! `RuntimeController::BeginFrame` and `Window::BeginFrame`): `_beginFrame`
//! with the vsync's time, the microtasks it queued, `_drawFrame`, and the
//! microtasks that queued. `ScheduleFrame` asks for one; it is served at the
//! first vsync tick from the request on, and never twice on one tick.
//!
//! Platform message replies dart:ui's natives queue are delivered between
//! steps, before anything else, with the microtasks they complete; any
//! still waiting when the loop returns are dropped. So are finished image
//! decodes, which arrive from the decode thread and wake the loop. The loop
//! does not end while a decode is outstanding.
//!
//! Messages the engine sends the framework ([`Wake::send`], brief M4 §3) are
//! queued from any thread and dispatched one a step, each with the
//! microtasks it queued. A message's continuation is kept by its response
//! id and run when the framework responds, on the UI thread; one still
//! waiting when the loop returns is run with `None`, as is one sent after,
//! so a sender never waits forever.
//!
//! Pointer events ([`Wake::input`], brief M4 §2, §4) are queued from any
//! thread and dispatched in the packets they were delivered in, one for
//! each call of [`EventSink::pointer_events`], as the engine dispatches
//! one for each `FlutterEngineSendPointerEvent`: made `PointerData`, put
//! through the engine's converter, whose state is this thread's, and
//! given to `_dispatchPointerDataPacket`, then the microtasks that
//! queued. The framework resolves a gesture's arena in a microtask, so
//! where one packet ends and the next begins shows. Nothing asks for a
//! frame on their account: the framework does, if what they did shows.
//! Past [`INPUT_LIMIT`] queued, motion is dropped first.
//!
//! Key events (brief M4 §2, D2) come the same way, in their place among
//! the pointer events, and are never dropped. Each is sent as the Linux
//! embedder sends it: its `KeyData` on `flutter/keydata`, then its legacy
//! message on `flutter/keyevent`, each with the microtasks it queued. The
//! framework answers both; the key is handled if either answer says so
//! (`fl_keyboard_manager`), and counted ([`Wake::keys`]). An answer that
//! never comes is the loop's end, and not handled.
//!
//! A key the framework did not handle is offered to text input (brief M4
//! §2, `fl_view`'s redispatch): the input method first, then the handler's
//! own keys. What that tells the framework goes on `flutter/textinput`
//! ahead of the next key, so the framework sees each key's text before the
//! key after it.
//!
//! Vsync is a clock: ticks `period` apart from when the `Wake` was made,
//! the frame clock's zero, until a display says otherwise. On KMS each flip
//! says when a vertical blank was and how far apart they are
//! ([`Wake::vsync`]), and the ticks are the blanks from then on: a frame is
//! begun at one, as `VsyncWaiter` fires at one. From the first frame
//! waited for until the loop is idle, waits are asked to end closely to when
//! they were to ([`crate::timer`]), which on Windows they otherwise do not.
//!
//! The VM is told when the loop expects to be idle, as `Animator` tells it:
//! when a frame is asked for, until the last frame's deadline; and when a
//! frame ends with none asked for, 51 ms on, if none has been asked for
//! since, for 100 ms. Not with less than a millisecond left, as
//! `RuntimeController::NotifyIdle`. The VM collects garbage then, and
//! empties its cache of heap pages. None is sent while the app is in
//! dart:ui's latency performance mode, as upstream sends none.

use std::cell::Cell;
use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicI64, AtomicU32, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, Weak};
use std::time::{Duration, Instant};

use fl_dart_vm::{DartError, Handle, HandleScope, IsolateScope, MessageNotify};
use fl_input::xkb::XkbKey;
use fl_input::{EventSink, KeyEvent, PointerEvent};
use fl_ui::key::{KEY_DATA_CHANNEL, KEY_EVENT_CHANNEL};
use fl_ui::pointer::{Converter, PointerData};
use fl_ui::text_input::TEXT_INPUT_CHANNEL;

use crate::timer::FineWaits;
use crate::timings::{FrameTiming, Unreported};
use crate::Recent;

/// `Animator`'s `kNotifyIdleTaskWaitTime`: a tad more than three frames at
/// 60 Hz with none asked for before the loop counts itself idle.
const IDLE_AFTER: Duration = Duration::from_millis(51);

/// How long an idle period after the last frame is reported to last.
const IDLE_FOR: Duration = Duration::from_millis(100);

/// How long a frame held for room ([`Wake::hold_frames_while`]) waits
/// before the loop asks again without having been told: what a drawing
/// thread that has gone costs a run that is to stop, and no more.
const HELD_CHECK: Duration = Duration::from_millis(100);

/// `RuntimeController::NotifyIdle`: less than this before the deadline and
/// the VM is not told.
const IDLE_AT_LEAST: Duration = Duration::from_millis(1);

/// One input event waiting for the loop.
enum Event {
    /// A pointer event, and the packet it was delivered in.
    Pointer(PointerEvent, u64),
    Key(KeyEvent),
    /// What an input method did outside a key, and when it was told.
    Text(Vec<fl_input::text::ImEvent>, Duration),
}

impl Event {
    fn timestamp(&self) -> Duration {
        match self {
            Event::Pointer(e, _) => e.timestamp,
            Event::Key(e) => e.timestamp(),
            Event::Text(_, at) => *at,
        }
    }
}

/// Key events delivered, and what the framework said of them
/// ([`Wake::keys`]). One dispatched and not yet answered is in neither of
/// the last two.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct KeyCounts {
    /// Delivered by a source.
    pub events: u64,
    /// The framework handled it, on either channel.
    pub handled: u64,
    /// Neither answer said so: the key was for whatever comes after the
    /// framework, text input first.
    pub unhandled: u64,
    /// Of the unhandled, those text input took: typed into a text field,
    /// or part of what is being composed.
    pub text: u64,
}

/// How many input events wait for the loop before motion is dropped
/// (brief M4 §15): a second of a 1,000 Hz mouse and ten fingers at 120 Hz,
/// far more than a loop that is running leaves waiting. Buttons, contacts
/// and signals are kept past it, so a pointer is never left down.
pub const INPUT_LIMIT: usize = 4096;

/// The channel an embedder tells the framework the app's state on, as text.
const LIFECYCLE_CHANNEL: &str = "flutter/lifecycle";

/// The channel an embedder tells the framework of the system on, as JSON,
/// and what it says when memory is short: `SystemChannels.system`, whose
/// `memoryPressure` the framework answers by emptying its image cache and
/// telling the app's observers (`didHaveMemoryPressure`).
const SYSTEM_CHANNEL: &str = "flutter/system";
const MEMORY_PRESSURE: &[u8] = br#"{"type":"memoryPressure"}"#;

/// The framework's `AppLifecycleState`, less `detached`, which is an engine
/// with no view.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Lifecycle {
    /// Shown, and with the input focus, or taken to have it: what a run
    /// starts as.
    Resumed,
    /// Shown, without the focus.
    Inactive,
    /// Not shown: a window minimized, or one its compositor draws none of.
    Hidden,
    /// Not shown, and not to run: an app the system has stopped.
    Paused,
}

impl Lifecycle {
    /// As the framework's `StringCodec` reads it.
    pub fn name(self) -> &'static str {
        match self {
            Lifecycle::Resumed => "AppLifecycleState.resumed",
            Lifecycle::Inactive => "AppLifecycleState.inactive",
            Lifecycle::Hidden => "AppLifecycleState.hidden",
            Lifecycle::Paused => "AppLifecycleState.paused",
        }
    }
}

/// What the loop waits for: messages for the isolate, from any thread, and
/// frame requests. Cloning shares it.
#[derive(Clone, Default)]
pub struct Wake {
    inner: Arc<Inner>,
}

struct Inner {
    pending: Mutex<Pending>,
    changed: Condvar,
    /// Told when the loop goes idle, or ends: what [`EventSink::wait_idle`]
    /// waits on.
    idled: Condvar,
    /// The frame clock's zero.
    epoch: Instant,
    /// Frames numbered so far ([`Wake::number_frame`]).
    frames: AtomicI64,
    /// Continuations of dispatched messages, by response id.
    waiting: Mutex<Waiting>,
}

/// What a message's sender is answered through: the framework's response,
/// or `None` for a null response or no response at all.
type Respond = Box<dyn FnOnce(Option<Vec<u8>>) + Send>;

/// A message for the framework, not yet dispatched.
struct Outbound {
    channel: String,
    data: Option<Vec<u8>>,
    respond: Option<Respond>,
}

impl Default for Inner {
    fn default() -> Inner {
        Inner {
            pending: Mutex::default(),
            changed: Condvar::new(),
            idled: Condvar::new(),
            epoch: Instant::now(),
            frames: AtomicI64::new(0),
            waiting: Mutex::default(),
        }
    }
}

#[derive(Default)]
struct Waiting {
    by_id: HashMap<i64, Respond>,
    /// The last id given out. 0 is never one: it is a message that wants
    /// no response.
    last_id: i64,
}

#[derive(Default)]
struct Pending {
    /// Messages announced and not yet handled.
    messages: u64,
    /// When a frame was first asked for, if it has not been begun. Its tick
    /// is the first from then on: computed from now instead, every wake-up
    /// just after a tick would push the frame to the next one.
    frame: Option<Instant>,
    /// Whether what draws the frames has yet to take the last one given
    /// it ([`Wake::hold_frames_while`]): none is begun while it says so.
    full: Option<Arc<dyn Fn() -> bool + Send + Sync>>,
    /// A vertical blank no frame is to begin on ([`Wake::skip_tick`]): one
    /// due then takes the blank after. Forgotten once a frame is due later.
    skip: Option<Instant>,
    /// A reply arrived from another thread.
    replies: bool,
    /// The app asked to leave (`SystemNavigator.pop`, an exit it did not
    /// cancel): the loop returns before its next step.
    exit: bool,
    /// The loop is to return once the replies queued so far have been
    /// given: what a lost device asks, so that the callbacks it answers
    /// are called before the app is gone.
    leaving: bool,
    /// Memory is short ([`Wake::low_memory`]), and the VM has not been
    /// told yet.
    low_memory: bool,
    /// Messages for the framework, oldest first.
    outbound: VecDeque<Outbound>,
    /// The loop has returned: nothing more is dispatched.
    closed: bool,
    /// Pointer and key events, oldest first.
    input: VecDeque<Event>,
    /// Pointer packets delivered so far: the last one's number.
    packets: u64,
    /// Key events so far.
    keys: KeyCounts,
    /// Motion dropped with the queue at its limit.
    input_dropped: u64,
    /// [`Input`]s alive: sources that may still deliver.
    sources: usize,
    /// The loop is waiting with nothing to do. Cleared by whatever gives
    /// it something.
    idle: bool,
    /// A vertical blank of the display, and the time between two.
    vsync: Option<(Instant, Duration)>,
    /// The view's size or scale changed, to this: the latest, not yet told
    /// to the framework ([`Wake::set_view`]).
    view: Option<crate::ViewConfig>,
    /// Frames drawn whose timings the app has yet to be told.
    timings: Unreported,
}

/// A source's way in to the loop ([`Wake::input`]). While one is alive the
/// loop does not end for want of something to do: the source may yet
/// deliver. Cloning shares it.
pub struct Input {
    inner: Arc<Inner>,
}

impl Clone for Input {
    fn clone(&self) -> Input {
        self.inner.lock().sources += 1;
        Input {
            inner: Arc::clone(&self.inner),
        }
    }
}

impl Drop for Input {
    fn drop(&mut self) {
        let mut p = self.inner.lock();
        p.sources -= 1;
        drop(p);
        // The loop may have been waiting on this source alone.
        self.inner.changed.notify_one();
    }
}

impl EventSink for Input {
    fn now(&self) -> Duration {
        self.inner.epoch.elapsed()
    }

    fn pointer_events(&self, events: &[PointerEvent]) {
        let mut p = self.inner.lock();
        if p.closed {
            return;
        }
        p.packets += 1;
        let packet = p.packets;
        for e in events {
            if p.input.len() >= INPUT_LIMIT && e.is_motion() {
                p.input_dropped += 1;
            } else {
                p.input.push_back(Event::Pointer(*e, packet));
            }
        }
        p.idle = false;
        drop(p);
        self.inner.changed.notify_one();
    }

    fn key_event(&self, event: KeyEvent) {
        let mut p = self.inner.lock();
        if p.closed {
            return;
        }
        p.keys.events += 1;
        p.input.push_back(Event::Key(event));
        p.idle = false;
        drop(p);
        self.inner.changed.notify_one();
    }

    fn wait_idle(&self) -> bool {
        let mut p = self.inner.lock();
        while !p.idle && !p.closed {
            p = self.inner.idled.wait(p).unwrap_or_else(|e| e.into_inner());
        }
        !p.closed
    }

    fn is_closed(&self) -> bool {
        self.inner.lock().closed
    }
}

impl Wake {
    /// The isolate's [`fl_dart_vm::IsolateConfig::notify`].
    pub fn notify(&self) -> MessageNotify {
        let inner = Arc::clone(&self.inner);
        Arc::new(move || {
            let mut p = inner.lock();
            p.messages += 1;
            p.idle = false;
            drop(p);
            inner.changed.notify_one();
        })
    }

    /// A way in for an input source: what it delivers events through, from
    /// any thread, and what keeps the loop running while it may.
    pub fn input(&self) -> Input {
        self.inner.lock().sources += 1;
        Input {
            inner: Arc::clone(&self.inner),
        }
    }

    /// What the input method did outside a key, told to the text field that
    /// has the keyboard, if one has. From any thread; a key's own is part of
    /// the key's answer. In turn with the keys delivered: the text handler
    /// is told on the UI thread, after the keys before it.
    pub fn text_events(&self, events: &[fl_input::text::ImEvent]) {
        let mut p = self.inner.lock();
        if p.closed || events.is_empty() {
            return;
        }
        let at = self.inner.epoch.elapsed();
        p.input.push_back(Event::Text(events.to_vec(), at));
        p.idle = false;
        drop(p);
        self.inner.changed.notify_one();
    }

    /// Pointer motion dropped so far, with more than [`INPUT_LIMIT`] events
    /// waiting.
    pub fn input_dropped(&self) -> u64 {
        self.inner.lock().input_dropped
    }

    /// Key events delivered so far, and how the framework answered them.
    pub fn keys(&self) -> KeyCounts {
        self.inner.lock().keys
    }

    /// Wakes the loop for a reply queued on another thread: dart:ui's reply
    /// waker.
    pub fn reply_arrived(&self) {
        let mut p = self.inner.lock();
        p.replies = true;
        p.idle = false;
        drop(p);
        self.inner.changed.notify_one();
    }

    /// Sends the framework a message on `channel`, from any thread: the
    /// engine's `DispatchPlatformMessage`. `data` of `None` arrives as a
    /// null `ByteData`. `respond` is run once, with the framework's
    /// response (`None` for a null one), on the UI thread inside the
    /// framework's call, so it must not block; or with `None` if the loop
    /// returns first or already has, on the thread that finds that out.
    ///
    /// A channel with no listener keeps its messages until one is set
    /// (`ChannelBuffers`): one message by default, an older one answered
    /// with null as a newer one arrives.
    pub fn send(
        &self,
        channel: &str,
        data: Option<Vec<u8>>,
        respond: impl FnOnce(Option<Vec<u8>>) + Send + 'static,
    ) {
        self.push(channel, data, Some(Box::new(respond)));
    }

    /// [`Wake::send`] for a message whose response nobody wants.
    pub fn post(&self, channel: &str, data: Option<Vec<u8>>) {
        self.push(channel, data, None);
    }

    fn push(&self, channel: &str, data: Option<Vec<u8>>, respond: Option<Respond>) {
        let mut p = self.inner.lock();
        if p.closed {
            drop(p);
            if let Some(respond) = respond {
                respond(None);
            }
            return;
        }
        p.outbound.push_back(Outbound {
            channel: channel.to_owned(),
            data,
            respond,
        });
        p.idle = false;
        drop(p);
        self.inner.changed.notify_one();
    }

    /// The framework's response to the message dispatched with `id`. An id
    /// not waiting is ignored: unknown, or answered already.
    fn respond(&self, id: i64, data: Option<Vec<u8>>) {
        let respond = self.inner.waiting().by_id.remove(&id);
        if let Some(respond) = respond {
            respond(data);
        }
    }

    /// No frame begins on the vertical blank at `at`, a blank still to come:
    /// the frame that would have takes the one after it.
    ///
    /// What a display asks when the frames it is given are finished long
    /// before the flip each waits for. A frame begun on a blank is then
    /// drawn at once and held a whole period for the frame before it to
    /// reach the screen, so it is seen two periods after its tick. With one
    /// blank passed over, the frame held is shown, nothing waits, and each
    /// frame after is committed as soon as it is drawn and seen one period
    /// after its tick. From any thread.
    pub fn skip_tick(&self, at: Instant) {
        self.inner.lock().skip = Some(at);
    }

    /// The display's vertical blanks: one was at `at`, and they are
    /// `period` apart. Frames are begun on them from now on, not on the
    /// loop's own clock. From any thread, at each flip.
    pub fn vsync(&self, at: Instant, period: Duration) {
        let mut p = self.inner.lock();
        p.vsync = Some((at, period));
        let waiting = p.frame.is_some();
        drop(p);
        // A frame waiting for its tick waits for the display's.
        if waiting {
            self.inner.changed.notify_one();
        }
    }

    /// Ends the loop before its next step, as the app's leaving does: what
    /// the Linux embedder's `quit_application` does. From any thread.
    pub fn request_exit(&self) {
        let mut p = self.inner.lock();
        p.exit = true;
        p.idle = false;
        drop(p);
        self.inner.changed.notify_one();
    }

    /// Ends the loop as [`Self::request_exit`] does, but after the replies
    /// already queued have been given to the app: for whoever has just
    /// answered callbacks and wants them heard. From any thread.
    pub fn request_exit_after_replies(&self) {
        let mut p = self.inner.lock();
        p.leaving = true;
        p.idle = false;
        drop(p);
        self.inner.changed.notify_one();
    }

    /// The view is now `view`, its window resized or moved to a display of
    /// another scale: the framework is told before the loop's next input
    /// or message, as the engine's `SetViewportMetrics` tells it, and lays
    /// out a frame at it. From any thread; only the latest of several told
    /// before the loop takes them is given.
    pub fn set_view(&self, view: crate::ViewConfig) {
        let mut p = self.inner.lock();
        p.view = Some(view);
        p.idle = false;
        drop(p);
        self.inner.changed.notify_one();
    }

    /// The app is now in `state`: the framework is told on
    /// `flutter/lifecycle`, as an embedder tells it, and schedules no frame
    /// while it is hidden or paused, so that none is built for a window
    /// nobody sees (#333). From any thread.
    pub fn lifecycle(&self, state: Lifecycle) {
        self.post(LIFECYCLE_CHANNEL, Some(state.name().as_bytes().to_vec()));
    }

    /// The next frame's number, from 1: that of a frame the loop begins,
    /// and of a scene rendered outside one, which the engine numbers as a
    /// frame of its own.
    pub fn number_frame(&self) -> i64 {
        self.inner.frames.fetch_add(1, Ordering::Relaxed) + 1
    }

    /// A frame of the app's was drawn, at these times: told to the app, if
    /// it asked ([`fl_ui::needs_timings`]), in batches as the engine tells
    /// them (`Shell::OnFrameRasterized`). From any thread. What has not been
    /// told as the loop ends is not.
    pub fn frame_drawn(&self, timing: &FrameTiming) {
        if !fl_ui::needs_timings() {
            return;
        }
        let row = timing.row(self.inner.epoch);
        let mut p = self.inner.lock();
        if p.closed {
            return;
        }
        // Only a loop waiting with nothing to do is woken, and only where
        // the next report is due sooner for it: one with a frame to begin
        // looks again as it begins it.
        let wakes = p.timings.push(row, Instant::now()) && p.frame.is_none();
        drop(p);
        if wakes {
            self.inner.changed.notify_one();
        }
    }

    /// The system is short of memory. The VM is told, which frees what it
    /// keeps for reuse and has each isolate collect its garbage
    /// (`Dart_NotifyLowMemory`); the runs of text shaped so far are
    /// forgotten; and the framework is told on `flutter/system`, as an
    /// embedder tells it, which empties its image cache and tells the app
    /// (`WidgetsBindingObserver.didHaveMemoryPressure`). What draws the
    /// frames is the caller's to tell. From any thread; told several times
    /// before the loop takes it, the VM is told once and the framework
    /// each time, so a caller with a noisy source spaces its calls.
    pub fn low_memory(&self) {
        {
            let mut p = self.inner.lock();
            if p.closed {
                return;
            }
            p.low_memory = true;
        }
        self.post(SYSTEM_CHANNEL, Some(MEMORY_PRESSURE.to_vec()));
    }

    /// No frame is begun while `full` says what draws them has not taken
    /// the last one it was given, as `Animator::BeginFrame` begins none
    /// while its pipeline is full and waits for a later vsync. A frame held
    /// is begun at the first tick from when there was room, not at once:
    /// begun the moment the one before is taken, frames follow the drawing
    /// and not the display, each queued behind the last for a refresh or
    /// two before it is shown (#327).
    ///
    /// [`Wake::room`] says when to ask again. `full` is called on the
    /// loop's thread with the loop's state locked: it must not wait, nor
    /// call this `Wake`.
    pub fn hold_frames_while(&self, full: impl Fn() -> bool + Send + Sync + 'static) {
        self.inner.lock().full = Some(Arc::new(full));
    }

    /// What draws the frames took one: a frame held for it may be begun.
    /// From any thread, and not from within `full`.
    pub fn room(&self) {
        // Locked, so that a loop between asking `full` and waiting has the
        // wait begun before this is told.
        drop(self.inner.lock());
        self.inner.changed.notify_one();
    }

    /// A frame at the next vsync: what `ScheduleFrame` does.
    pub fn request_frame(&self) {
        let mut p = self.inner.lock();
        if p.frame.is_none() {
            p.frame = Some(Instant::now());
        }
        p.idle = false;
        drop(p);
        self.inner.changed.notify_one();
    }
}

impl Inner {
    fn lock(&self) -> MutexGuard<'_, Pending> {
        self.pending.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn waiting(&self) -> MutexGuard<'_, Waiting> {
        self.waiting.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Keeps `respond` until the framework answers, and gives the id to
    /// dispatch its message with.
    fn await_response(&self, respond: Respond) -> i64 {
        let mut w = self.waiting();
        w.last_id += 1;
        let id = w.last_id;
        w.by_id.insert(id, respond);
        id
    }

    /// Ends dispatching: every message not yet answered, dispatched or
    /// not, is answered with `None`, oldest first, and so is any sent
    /// from now on.
    fn close(&self) {
        let queued = {
            let mut p = self.lock();
            p.closed = true;
            p.input.clear();
            std::mem::take(&mut p.outbound)
        };
        // A source waiting for the loop to go idle waits no longer.
        self.idled.notify_all();
        let mut dispatched: Vec<(i64, Respond)> = self.waiting().by_id.drain().collect();
        dispatched.sort_unstable_by_key(|(id, _)| *id);
        let dispatched = dispatched.into_iter().map(|(_, r)| r);
        for respond in dispatched.chain(queued.into_iter().filter_map(|m| m.respond)) {
            respond(None);
        }
    }
}

impl Drop for Inner {
    /// A `Wake` no loop ever ran for still answers what it was sent.
    fn drop(&mut self) {
        self.close();
    }
}

/// The frame the loop has begun and not ended.
static FRAME_BEGUN: std::sync::Mutex<Option<Begun>> = std::sync::Mutex::new(None);

/// A frame the loop has begun ([`frame_begun`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Begun {
    /// Its vsync tick.
    pub tick: Instant,
    /// Just before `_beginFrame`.
    pub at: Instant,
    /// Its number ([`Wake::number_frame`]), as `_beginFrame` was told it.
    pub number: i64,
}

/// The frame being built: from its [`Begun::at`] to the scene's `render`
/// is the frame's build time, as the engine's `FrameTiming` counts it,
/// `buildStart` to `buildFinish`. A frame sink reads it as the scene
/// arrives, before anything it does with the scene waits. `None` outside a
/// frame: `render` may be called there too, as the framework's warm-up
/// frame does.
pub fn frame_begun() -> Option<Begun> {
    *FRAME_BEGUN.lock().unwrap_or_else(|e| e.into_inner())
}

/// What a [`run`] did. Its figures are of the last [`crate::RECENT`] frames,
/// with the number and the largest of them all.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Report {
    /// The time each frame was begun with, in microseconds of the loop's
    /// clock: its vsync tick, not when the frame happened to start.
    pub frame_times_us: Recent<i64>,
    /// For each frame that input asked for, the time from the oldest event
    /// it shows to the end of its `_drawFrame`, the scene rendered, in
    /// microseconds: input latency on the UI thread (brief M4 §15).
    pub input_latency_us: Recent<u64>,
    /// The loop ended because the app asked to leave ([`Wake::request_exit`]).
    pub exited: bool,
    /// The exceptions the app left uncaught, and its
    /// `PlatformDispatcher.onError` unhandled.
    pub uncaught: u64,
    /// The frames not begun at their tick, what draws them not having
    /// taken the one before by then ([`Wake::hold_frames_while`]): each
    /// begun at a later tick, and none of them lost.
    pub frames_held: u64,
}

/// Runs the isolate until `stop` says so, until the app asks to leave, or
/// until it can receive nothing more and has no frame to draw. An exception
/// the app leaves uncaught does not end it ([`Report::uncaught`]). `stop` is
/// asked between steps, so a frame count it checks is never overshot by more
/// than the step in hand.
///
/// Installs `wake` as dart:ui's frame scheduler for the process. The
/// isolate must have been made with [`crate::isolate_config`] for the same
/// `wake`, or its messages are never announced.
pub fn run(
    isolate: &mut IsolateScope<'_>,
    wake: &Wake,
    period: Duration,
    stop: impl FnMut() -> bool,
) -> Result<Report, DartError> {
    let report = run_steps(isolate, wake, period, stop);
    // Their isolate is not to be touched once this returns, whether the
    // loop ended or failed.
    fl_ui::discard_replies();
    fl_ui::set_response_sink(|_, _| {});
    wake.inner.close();
    report
}

/// For a new isolate, which has left no exception uncaught.
pub(crate) fn forget_uncaught() {
    UNCAUGHT.set(0);
}

/// Points fl-ui's frame requests and reply wakes at `wake`. Done when the
/// isolate is configured ([`crate::isolate_config`]), before `main` runs: a
/// frame `main` asks for before the loop starts is the loop's first, not
/// lost, as the framework, having asked, does not ask again until it is
/// begun.
pub(crate) fn connect(wake: &Wake) {
    let scheduler = wake.clone();
    fl_ui::set_frame_scheduler(move || scheduler.request_frame());
    let replies = wake.clone();
    fl_ui::set_reply_waker(move || replies.reply_arrived());
    let responses = wake.clone();
    fl_ui::set_response_sink(move |id, data| responses.respond(id, data));
    let leave = wake.clone();
    fl_ui::system::set_exit_handler(move || leave.request_exit());
    let sender = wake.clone();
    fl_ui::system::set_framework_sender(move |channel, data, respond| {
        sender.send(channel, Some(data), respond)
    });
    // Nor has it said it is ready.
    fl_ui::system::reset();
    // A new isolate has been told of no key, and has no text field.
    fl_ui::key::reset_keyboard_state();
    fl_ui::text_input::reset();
}

fn run_steps(
    isolate: &mut IsolateScope<'_>,
    wake: &Wake,
    period: Duration,
    mut stop: impl FnMut() -> bool,
) -> Result<Report, DartError> {
    connect(wake);
    let inner = &wake.inner;
    let mut clock = Clock::new(inner.epoch, period);
    // The engine's `PointerDataPacketConverter`: which pointers there are,
    // where, and whether down. This thread's.
    let mut pointers = Converter::new();
    // The oldest event dispatched that a frame was asked for after and
    // has not been drawn since: what the next frame's latency is from.
    let mut undrawn_input: Option<Duration> = None;
    let mut last_tick = None;
    // From the first frame waited for until the loop is idle.
    let mut fine = FineWaits::default();
    let mut report = Report::default();
    // `Animator`'s state for idle notifications: the last frame's deadline,
    // its tick plus a period, once one has been drawn; whether the frame
    // asked for has had its notification; and when the loop counts itself
    // idle, after a frame ended with none asked for.
    let mut deadline: Option<Instant> = None;
    let mut awaited = false;
    let mut idle_check: Option<Instant> = None;
    // A frame was asked for and not begun, what draws them being full.
    let mut held = false;
    while !stop() {
        // Leaving goes before anything, a reply to the call that asked
        // for it included: the app sees nothing after it. Replies are
        // queued by natives on this thread, during the step before, so
        // there is nothing to wait for: they go next.
        let step = if inner.lock().exit {
            Step::Exit
        } else if fl_ui::has_pending_replies() {
            Step::Replies
        } else {
            let mut p = inner.lock();
            loop {
                if p.exit {
                    break Step::Exit;
                }
                if std::mem::take(&mut p.replies) {
                    break Step::Replies;
                }
                // The replies there were have been given.
                if p.leaving {
                    p.exit = true;
                    break Step::Exit;
                }
                if let Some(view) = p.view.take() {
                    break Step::View(view);
                }
                if p.messages > 0 {
                    p.messages -= 1;
                    break Step::Message;
                }
                if let Some(timings) = p.timings.take_due(Instant::now) {
                    // The app may do anything on hearing them.
                    p.idle = false;
                    break Step::Timings(timings);
                }
                // The VM first, as the engine tells it before anything
                // else. Its isolates collect when they take its message,
                // which is before the framework hears: what that lets go
                // of waits for the next collection.
                if std::mem::take(&mut p.low_memory) {
                    break Step::LowMemory;
                }
                if let Some(m) = p.outbound.pop_front() {
                    break Step::Dispatch(m);
                }
                if !p.input.is_empty() {
                    break Step::Input(p.input.drain(..).collect());
                }
                let Some(asked) = p.frame else {
                    break Step::Idle;
                };
                // `AwaitVSync`: once a frame has been drawn, asking for the
                // next tells the VM it is idle until the last one's deadline.
                if let (Some(d), false) = (deadline, awaited) {
                    awaited = true;
                    break Step::NotifyIdle(d);
                }
                if let Some((at, period)) = p.vsync {
                    clock.sync(at, period);
                }
                let was_held = held;
                match frame_due(&mut p, asked, &clock, last_tick, &mut held, Instant::now()) {
                    Due::Begin(due) => {
                        p.frame = None;
                        break Step::Frame(due);
                    }
                    Due::Wait(wait) => {
                        fine.begin();
                        // A message arriving meanwhile wakes this early.
                        p = inner
                            .changed
                            .wait_timeout(p, wait)
                            .unwrap_or_else(|e| e.into_inner())
                            .0;
                    }
                    Due::Held => {
                        if !was_held {
                            report.frames_held += 1;
                        }
                        // Until `Wake::room` says, or anything else is to
                        // be done; and looked at again without being told,
                        // for a drawing thread that has gone, and for
                        // `stop`.
                        drop(
                            inner
                                .changed
                                .wait_timeout(p, HELD_CHECK)
                                .unwrap_or_else(|e| e.into_inner()),
                        );
                        break Step::Held;
                    }
                }
            }
        };
        match step {
            Step::Exit => {
                report.exited = true;
                break;
            }
            Step::Message => isolate.with(|s| {
                // A message runs its own microtasks, up to one that throws.
                if guarded(s, |s| s.handle_message())? {
                    microtasks(s)?;
                }
                Ok(())
            })?,
            Step::View(view) => isolate.with(|s| crate::update_view(s, &view))?,
            Step::Replies => isolate.with(|s| {
                let mut ended = Ok(());
                // SAFETY: inside `with`, this isolate is current with a scope
                // open, and it is the isolate whose natives queued them; an
                // error is checked in that scope.
                unsafe {
                    fl_ui::deliver_replies(|error| {
                        let said = guarded(s, |s| s.check(error).map(drop)).map(drop);
                        if ended.is_ok() {
                            ended = said;
                        }
                    });
                }
                ended?;
                microtasks(s)
            })?,
            Step::Dispatch(m) => {
                let id = m.respond.map_or(0, |r| inner.await_response(r));
                isolate.with(|s| dispatch(s, &m.channel, m.data.as_deref(), id))?;
            }
            Step::Input(events) => {
                let oldest = events.iter().map(Event::timestamp).min();
                // Pointer events go in the packets they came in.
                let mut run = Vec::new();
                let mut run_packet = 0;
                let mut dispatched = false;
                for event in events {
                    match event {
                        Event::Pointer(e, packet) => {
                            if packet != run_packet {
                                dispatched |=
                                    dispatch_pointer_run(isolate, &mut pointers, &mut run)?;
                                run_packet = packet;
                            }
                            run.push(e);
                        }
                        Event::Text(events, _) => {
                            dispatched |= dispatch_pointer_run(isolate, &mut pointers, &mut run)?;
                            let messages = fl_ui::text_input::im_events(&events);
                            // Nothing told: no field has the keyboard.
                            dispatched |= !messages.is_empty();
                            {
                                let mut p = inner.lock();
                                p.outbound.extend(messages.into_iter().map(|data| Outbound {
                                    channel: TEXT_INPUT_CHANNEL.to_owned(),
                                    data: Some(data),
                                    respond: None,
                                }));
                            }
                            dispatch_outbound(isolate, inner)?;
                        }
                        Event::Key(e) => {
                            dispatch_pointer_run(isolate, &mut pointers, &mut run)?;
                            dispatch_key(isolate, inner, &e)?;
                            // What text input made of it, before the
                            // next key.
                            dispatch_outbound(isolate, inner)?;
                            dispatched = true;
                        }
                    }
                }
                dispatched |= dispatch_pointer_run(isolate, &mut pointers, &mut run)?;
                if dispatched && undrawn_input.is_none() && inner.lock().frame.is_some() {
                    undrawn_input = oldest;
                }
            }
            Step::Frame(tick) => {
                last_tick = Some(tick);
                let us = clock.micros(tick);
                report.frame_times_us.push(us);
                let n = wake.number_frame();
                isolate.with(|s| frame(s, tick, us, n))?;
                if let Some(since) = undrawn_input.take() {
                    let latency = inner.epoch.elapsed().saturating_sub(since);
                    report
                        .input_latency_us
                        .push(u64::try_from(latency.as_micros()).unwrap_or(u64::MAX));
                }
                deadline = Some(tick + clock.period);
                awaited = false;
                // `EndFrame`: none asked for, so the loop may be idle soon.
                idle_check = inner
                    .lock()
                    .frame
                    .is_none()
                    .then(|| Instant::now() + IDLE_AFTER);
            }
            Step::NotifyIdle(until) => notify_idle(isolate, until),
            Step::LowMemory => {
                fl_ui::trim_text_caches();
                isolate.with(|s| s.notify_low_memory());
            }
            // Not to an app that has stopped listening meanwhile.
            Step::Timings(rows) if fl_ui::needs_timings() => {
                isolate.with(|s| {
                    let ui = s.lookup_library("dart:ui")?;
                    let list = s.new_i64_list(&rows)?;
                    call(s, ui, "_reportTimings", &[list])
                })?;
            }
            Step::Timings(_) | Step::Held => {}
            Step::Idle => {
                let live = isolate.with(|s| s.has_live_ports());
                // A decode, or a platform message answered off this thread.
                let decoding = fl_ui::awaiting_replies();
                let mut p = inner.lock();
                if p.exit
                    || p.view.is_some()
                    || p.messages > 0
                    || p.frame.is_some()
                    || p.replies
                    || !p.outbound.is_empty()
                    || !p.input.is_empty()
                {
                    continue;
                }
                if !live && !decoding && p.sources == 0 {
                    // Nothing can post to it, nothing is asked of it, no
                    // decode or message is to answer and no source is to
                    // deliver.
                    break;
                }
                if !decoding && !p.idle {
                    p.idle = true;
                    inner.idled.notify_all();
                }
                // Where frames' timings are yet to be told, no longer than
                // until they are due.
                let now = Instant::now();
                let report = p.timings.due().map(|at| at.saturating_duration_since(now));
                match idle_check {
                    Some(at) if now >= at => {
                        // Still none asked for, and the last frame's
                        // deadline is past: idle for a while.
                        drop(p);
                        idle_check = None;
                        if deadline.is_none_or(|d| now > d) {
                            notify_idle(isolate, now + IDLE_FOR);
                        }
                    }
                    Some(at) => {
                        let wait = at.saturating_duration_since(now);
                        let wait = report.map_or(wait, |r| r.min(wait));
                        drop(
                            inner
                                .changed
                                .wait_timeout(p, wait)
                                .unwrap_or_else(|e| e.into_inner()),
                        );
                    }
                    None => {
                        // Idle for good, as far as is known: no wait here
                        // is for a time.
                        fine.end();
                        match report {
                            None => {
                                drop(inner.changed.wait(p).unwrap_or_else(|e| e.into_inner()));
                            }
                            Some(wait) => drop(
                                inner
                                    .changed
                                    .wait_timeout(p, wait)
                                    .unwrap_or_else(|e| e.into_inner()),
                            ),
                        }
                    }
                }
            }
        }
    }
    report.uncaught = UNCAUGHT.get();
    Ok(report)
}

/// What the loop does about the frame asked for.
#[derive(Debug, PartialEq, Eq)]
enum Due {
    /// Its tick has come, and there is room for it: begun, with that tick.
    Begin(Instant),
    /// Its tick is this far off.
    Wait(Duration),
    /// Its tick has come and what draws the frames has not taken the one
    /// before ([`Wake::hold_frames_while`]): not begun.
    Held,
}

/// Flips in a row a finished frame must have sat idle at before a blank is
/// passed over: one slow frame among quick ones is not a run of quick ones.
const IDLE_FLIPS: u32 = 3;

/// The most flips in a row [`PassOver`] comes to ask for: 6.4 s at 60 Hz.
const IDLE_FLIPS_AT_MOST: u32 = IDLE_FLIPS << 7;

/// Flips with no blank passed over after which [`PassOver`] asks for
/// [`IDLE_FLIPS`] again: 10 s at 60 Hz.
const QUIET_FLIPS: u32 = 600;

/// When a display's blank is passed over ([`Wake::skip_tick`]), to let out
/// the frame held for a flip with nothing behind it (#339).
///
/// A run of `IDLE_FLIPS` flips at which the held frame sat idle asks for
/// it. A run that needs it again soon is one that does better with a frame
/// in hand: an app that is quick but for a frame now and then, each of
/// which takes a period more, has it covered by the frame held, and
/// passing a blank over after each would cost it a step of its animation
/// every time. So each one that follows another within `QUIET_FLIPS`
/// doubles the run asked for, up to `IDLE_FLIPS_AT_MOST`: such a run is
/// soon left as it was.
pub struct PassOver {
    /// Flips in a row at which a finished frame had sat idle.
    idle: AtomicU32,
    /// How many of them ask for a blank to be passed over.
    needed: AtomicU32,
    /// Flips since one was, to [`QUIET_FLIPS`] and no further.
    quiet: AtomicU32,
}

impl Default for PassOver {
    fn default() -> PassOver {
        PassOver {
            idle: 0.into(),
            needed: IDLE_FLIPS.into(),
            quiet: QUIET_FLIPS.into(),
        }
    }
}

impl PassOver {
    /// At a flip, `sat_idle` being whether the frame held for it had sat
    /// finished long enough: whether the blank after it is to be passed
    /// over. From the one thread that hears the flips.
    pub fn at_flip(&self, sat_idle: bool) -> bool {
        use std::sync::atomic::Ordering::Relaxed;
        let quiet = self.quiet.load(Relaxed);
        if quiet < QUIET_FLIPS {
            self.quiet.store(quiet + 1, Relaxed);
        } else {
            self.needed.store(IDLE_FLIPS, Relaxed);
        }
        if !sat_idle {
            self.idle.store(0, Relaxed);
            return false;
        }
        let idle = self.idle.load(Relaxed) + 1;
        let needed = self.needed.load(Relaxed);
        if idle < needed {
            self.idle.store(idle, Relaxed);
            return false;
        }
        self.idle.store(0, Relaxed);
        // The first of a run asks for no more of the next; one that
        // follows another does.
        if quiet < QUIET_FLIPS {
            self.needed
                .store((needed * 2).min(IDLE_FLIPS_AT_MOST), Relaxed);
        }
        self.quiet.store(0, Relaxed);
        true
    }

    /// Whether a frame finished at `since` sat idle long enough before the flip
    /// at `flip` it waited for, the display's blanks `period` apart: half a
    /// period, which leaves a frame begun on a blank as long again to spare.
    pub fn idle_long_enough(since: Instant, flip: Instant, period: Duration) -> bool {
        // A mode that says no rate has no half of a period to have sat for.
        !period.is_zero() && flip.saturating_duration_since(since) >= period / 2
    }
}

/// What to do at `now` about the frame `asked` for, the last one begun at
/// `last_tick`. `held` is whether it has been held, and is kept between
/// calls: a frame held and then let go is asked for afresh, in `p` too, so
/// that its tick is the first from when there was room and not its own,
/// which has passed.
fn frame_due(
    p: &mut Pending,
    asked: Instant,
    clock: &Clock,
    last_tick: Option<Instant>,
    held: &mut bool,
    now: Instant,
) -> Due {
    let full = p.full.as_ref().is_some_and(|full| full());
    let asked = if !full && std::mem::take(held) {
        p.frame = Some(now);
        now
    } else {
        asked
    };
    let mut due = clock.tick_at_or_after(asked, last_tick);
    if let Some(skip) = p.skip {
        // The blank passed over, by half a period either way: a display's
        // blanks move by its jitter, and the clock's are reckoned from one
        // of them.
        let half = clock.period / 2;
        if due >= skip + half {
            p.skip = None;
        } else if due + half > skip {
            due = clock.tick_at_or_after(skip + half, last_tick);
        }
    }
    if now < due {
        // Full or not: there may be room by its tick, and it is no later
        // for the wait.
        return Due::Wait(due - now);
    }
    if full {
        *held = true;
        return Due::Held;
    }
    Due::Begin(due)
}

enum Step {
    Exit,
    View(crate::ViewConfig),
    Message,
    Replies,
    Dispatch(Outbound),
    Input(Vec<Event>),
    Frame(Instant),
    NotifyIdle(Instant),
    /// Memory is short: the VM is to be told.
    LowMemory,
    /// Frames' timings are due to be told: [`FrameTiming::row`]s, end to end.
    Timings(Vec<i64>),
    /// A frame is asked for and what draws them has no room: waited, and
    /// to be looked at again.
    Held,
    Idle,
}

/// Tells the VM the loop is idle until `until`, unless less than
/// [`IDLE_AT_LEAST`] is left.
fn notify_idle(isolate: &mut IsolateScope<'_>, until: Instant) {
    // In the latency mode the app asked for, none, as the engine's
    // `RuntimeController::NotifyIdle` sends none.
    if fl_ui::latency_mode() {
        return;
    }
    let left = until.saturating_duration_since(Instant::now());
    if left >= IDLE_AT_LEAST {
        isolate.with(|s| s.notify_idle(left));
    }
}

/// One message to the framework, as `PlatformConfiguration::
/// DispatchPlatformMessage` sends it, and the microtasks it queued.
fn dispatch(
    s: &mut HandleScope<'_>,
    channel: &str,
    data: Option<&[u8]>,
    response_id: i64,
) -> Result<(), DartError> {
    let ui = s.lookup_library("dart:ui")?;
    let name = s.new_string(channel)?;
    let data = match data {
        Some(d) => s.new_byte_data(d)?,
        None => s.null(),
    };
    let id = s.new_int(response_id);
    call(s, ui, "_dispatchPlatformMessage", &[name, data, id])
}

/// Every message waiting for the framework, now, oldest first: what a
/// step would have dispatched one at a time before any more input.
fn dispatch_outbound(isolate: &mut IsolateScope<'_>, inner: &Arc<Inner>) -> Result<(), DartError> {
    loop {
        let Some(m) = inner.lock().outbound.pop_front() else {
            return Ok(());
        };
        let id = m.respond.map_or(0, |r| inner.await_response(r));
        isolate.with(|s| dispatch(s, &m.channel, m.data.as_deref(), id))?;
    }
}

/// The pointer events of `run`, emptied, as one packet: made `PointerData`,
/// put through the converter, and dispatched if anything is left. Whether
/// anything was.
fn dispatch_pointer_run(
    isolate: &mut IsolateScope<'_>,
    pointers: &mut Converter,
    run: &mut Vec<PointerEvent>,
) -> Result<bool, DartError> {
    if run.is_empty() {
        return Ok(false);
    }
    let packet: Vec<PointerData> = run.drain(..).map(|e| PointerData::from_event(&e)).collect();
    let mut records = Vec::with_capacity(packet.len() + 2);
    pointers.convert(&packet, |v| v == crate::IMPLICIT_VIEW_ID, &mut records);
    if records.is_empty() {
        return Ok(false);
    }
    let bytes = fl_ui::pointer::encode_packet(&records);
    isolate.with(|s| dispatch_pointers(s, &bytes))?;
    Ok(true)
}

/// What the framework says of one key event: handled if either of its
/// answers says so, counted once both are in, and offered to text input
/// if neither did.
struct KeyAnswer {
    inner: Weak<Inner>,
    /// Answers still to come, and whether one has said handled.
    state: Mutex<(u8, bool)>,
    /// The key, for text input.
    native: Option<XkbKey>,
}

impl KeyAnswer {
    fn new(inner: &Arc<Inner>, awaited: u8, native: Option<XkbKey>) -> Arc<KeyAnswer> {
        Arc::new(KeyAnswer {
            inner: Arc::downgrade(inner),
            state: Mutex::new((awaited, false)),
            native,
        })
    }

    /// One of the answers.
    fn answer(&self, handled: bool) {
        let done = {
            let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
            state.0 = state.0.saturating_sub(1);
            state.1 |= handled;
            (state.0 == 0).then_some(state.1)
        };
        let (Some(handled), Some(inner)) = (done, self.inner.upgrade()) else {
            return;
        };
        if handled {
            inner.lock().keys.handled += 1;
            return;
        }
        // The loop has ended, and this is its unanswered keys being let
        // go: there is no framework to type into.
        {
            let mut p = inner.lock();
            if p.closed {
                p.keys.unhandled += 1;
                return;
            }
        }
        // `fl_view`'s redispatch: text input is offered the key. This is
        // the UI thread, inside the framework's response, as the handler's
        // state wants; its messages wait their turn like any other.
        let (taken, messages) = match &self.native {
            Some(key) => fl_ui::text_input::filter_key(key),
            None => (false, Vec::new()),
        };
        let mut p = inner.lock();
        p.keys.unhandled += 1;
        p.keys.text += u64::from(taken);
        if p.closed || messages.is_empty() {
            return;
        }
        for data in messages {
            p.outbound.push_back(Outbound {
                channel: TEXT_INPUT_CHANNEL.to_owned(),
                data: Some(data),
                respond: None,
            });
        }
        p.idle = false;
        drop(p);
        inner.changed.notify_one();
    }
}

/// One key event to the framework, as the Linux embedder sends it
/// (`fl_keyboard_manager_handle_event`): each `KeyData` on
/// `flutter/keydata`, then the legacy message on `flutter/keyevent`. The
/// answers awaited are those to the `KeyData` that is neither synthesized
/// nor empty and to the legacy message; with no such `KeyData` the event
/// is handled as it stands, as the embedder's responder says of a release
/// with no press.
fn dispatch_key(
    isolate: &mut IsolateScope<'_>,
    inner: &Arc<Inner>,
    event: &KeyEvent,
) -> Result<(), DartError> {
    let answered = event.answered();
    let answer = match answered {
        Some(_) => Some(KeyAnswer::new(
            inner,
            1 + u8::from(event.raw.is_some()),
            event.native,
        )),
        None => {
            inner.lock().keys.handled += 1;
            None
        }
    };
    for (i, data) in event.data.iter().enumerate() {
        let id = match (&answer, answered == Some(i)) {
            (Some(answer), true) => {
                let answer = Arc::clone(answer);
                inner.await_response(Box::new(move |r| {
                    answer.answer(fl_ui::key::key_data_handled(r.as_deref()));
                }))
            }
            _ => 0,
        };
        let packet = fl_ui::key::encode_packet(data);
        fl_ui::key::note_dispatched(data);
        isolate.with(|s| dispatch(s, KEY_DATA_CHANNEL, Some(&packet), id))?;
    }
    if let Some(raw) = &event.raw {
        let id = answer.map_or(0, |answer| {
            inner.await_response(Box::new(move |r| {
                answer.answer(fl_ui::key::key_event_handled(r.as_deref()));
            }))
        });
        isolate.with(|s| dispatch(s, KEY_EVENT_CHANNEL, Some(raw), id))?;
    }
    Ok(())
}

/// One pointer packet to the framework, as `PlatformConfiguration::
/// DispatchPointerDataPacket` sends it, and the microtasks it queued.
fn dispatch_pointers(s: &mut HandleScope<'_>, packet: &[u8]) -> Result<(), DartError> {
    let ui = s.lookup_library("dart:ui")?;
    let data = s.new_byte_data(packet)?;
    call(s, ui, "_dispatchPointerDataPacket", &[data])
}

/// One frame, as the engine runs it: begun for `tick`, which is `time_us`
/// of the loop's clock.
fn frame(
    s: &mut HandleScope<'_>,
    tick: Instant,
    time_us: i64,
    number: i64,
) -> Result<(), DartError> {
    let begun = |frame| *FRAME_BEGUN.lock().unwrap_or_else(|e| e.into_inner()) = frame;
    begun(Some(Begun {
        tick,
        at: Instant::now(),
        number,
    }));
    let mut build = || {
        let ui = s.lookup_library("dart:ui")?;
        let t = s.new_int(time_us);
        let n = s.new_int(number);
        call(s, ui, "_beginFrame", &[t, n])?;
        call(s, ui, "_drawFrame", &[])
    };
    let built = build();
    begun(None);
    built
}

/// Calls dart:ui's `name`, and runs the microtasks it queued.
pub(crate) fn call<'s>(
    s: &mut HandleScope<'s>,
    ui: Handle<'s>,
    name: &str,
    args: &[Handle<'s>],
) -> Result<(), DartError> {
    guarded(s, |s| s.invoke(ui, name, args).map(drop))?;
    microtasks(s)
}

/// Runs the microtasks queued, all of them: one that throws leaves those
/// after it for another call, as the engine's `DartMicrotaskQueue` goes on to
/// its next.
fn microtasks(s: &mut HandleScope<'_>) -> Result<(), DartError> {
    while guarded(s, |s| s.run_microtasks())? {}
    Ok(())
}

thread_local! {
    /// The exceptions left uncaught in this thread's run.
    static UNCAUGHT: Cell<u64> = const { Cell::new(0) };
}

/// The exceptions the app has left uncaught so far, as [`Report::uncaught`]
/// has them: for the thread [`run`] is called on, and what it asks to stop.
pub fn uncaught() -> u64 {
    UNCAUGHT.get()
}

/// `run`, with an exception it leaves uncaught told of as the engine's
/// `UIDartState::ReportUnhandledException` does, and the application going on:
/// it is the application's own `PlatformDispatcher.onError`'s, and is said on
/// stderr unless that answers that it has been handled. Whether there was
/// one: the microtasks it kept from running, or that `onError` queued, are to
/// be run.
pub(crate) fn guarded<'s>(
    s: &mut HandleScope<'s>,
    run: impl FnOnce(&mut HandleScope<'s>) -> Result<(), DartError>,
) -> Result<bool, DartError> {
    let uncaught = |s: &mut HandleScope<'s>, e: &DartError, exception, stack| {
        let ui = s.lookup_library("dart:ui")?;
        match s.invoke(ui, "_onError", &[exception, stack]) {
            Ok(answer) if s.is_true(answer) => return Ok(()),
            Ok(_) => {}
            Err(own @ DartError::UnhandledException { .. }) => {
                eprintln!("fl-shell: PlatformDispatcher.onError: {own}");
            }
            // The isolate is ending.
            Err(fatal) => return Err(fatal),
        }
        UNCAUGHT.set(UNCAUGHT.get() + 1);
        eprintln!("fl-shell: {e}");
        Ok(())
    };
    s.guard(run, uncaught).map(|done| done.is_none())
}

/// Ticks `period` apart, one of them at `phase`; times are told from
/// `start`.
struct Clock {
    start: Instant,
    phase: Instant,
    period: Duration,
}

impl Clock {
    fn new(start: Instant, period: Duration) -> Clock {
        Clock {
            start,
            phase: start,
            // A zero period would make every instant a tick, and a loop that
            // never waits. One microsecond is the clock's own resolution.
            period: period.max(Duration::from_micros(1)),
        }
    }

    /// The ticks are a display's from now on: one at `at`, `period` apart.
    fn sync(&mut self, at: Instant, period: Duration) {
        self.phase = at;
        self.period = period.max(Duration::from_micros(1));
    }

    /// The first tick at or after `t`, and after `last` if there was one.
    fn tick_at_or_after(&self, t: Instant, last: Option<Instant>) -> Instant {
        let p = self.period.as_nanos();
        let tick = if t >= self.phase {
            let n = t.duration_since(self.phase).as_nanos().div_ceil(p);
            self.phase + nanos(n.saturating_mul(p))
        } else {
            // Among the ticks before the phase: the earliest not before `t`.
            let n = self.phase.duration_since(t).as_nanos() / p;
            self.phase
                .checked_sub(nanos(n.saturating_mul(p)))
                .unwrap_or(self.phase)
        };
        let Some(last) = last else {
            return tick;
        };
        // The tick `last` was, or one that is it by another reckoning: a
        // display's blanks move by its jitter from one flip to the next,
        // and half a period apart is not the next blank.
        let after = last + self.period / 2;
        if tick >= after {
            return tick;
        }
        let n = after.duration_since(tick).as_nanos().div_ceil(p).max(1);
        tick + nanos(n.saturating_mul(p))
    }

    fn micros(&self, t: Instant) -> i64 {
        i64::try_from(t.saturating_duration_since(self.start).as_micros()).unwrap_or(i64::MAX)
    }
}

fn nanos(n: u128) -> Duration {
    Duration::from_nanos(u64::try_from(n).unwrap_or(u64::MAX))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_display_s_blanks_are_the_ticks_once_it_says_when_they_are() {
        let mut c = Clock::new(Instant::now(), Duration::from_millis(10));
        let t0 = c.start;
        let ms = Duration::from_millis;
        // A blank at 103 ms, 16 ms apart: the grid is the display's.
        c.sync(t0 + ms(103), ms(16));
        assert_eq!(c.tick_at_or_after(t0 + ms(104), None), t0 + ms(119));
        assert_eq!(c.tick_at_or_after(t0 + ms(103), None), t0 + ms(103));
        // Asked before the blank it was told of: the blanks before it.
        assert_eq!(c.tick_at_or_after(t0 + ms(80), None), t0 + ms(87));
        assert_eq!(c.tick_at_or_after(t0 + ms(87), None), t0 + ms(87));
        // The next flip puts the blank a little later than the last grid
        // had it. The frame begun on that blank is not begun again.
        let last = Some(t0 + ms(119));
        c.sync(t0 + ms(119) + Duration::from_micros(40), ms(16));
        assert_eq!(
            c.tick_at_or_after(t0 + ms(119), last),
            t0 + ms(135) + Duration::from_micros(40)
        );
        // Nor when it puts it a little earlier.
        c.sync(t0 + ms(119) - Duration::from_micros(40), ms(16));
        assert_eq!(
            c.tick_at_or_after(t0 + ms(120), last),
            t0 + ms(135) - Duration::from_micros(40)
        );
        // Times are still told from the loop's zero.
        assert_eq!(c.micros(t0 + ms(135)), 135_000);
    }

    #[test]
    fn ticks_are_on_the_grid_and_never_repeat() {
        let c = Clock::new(Instant::now(), Duration::from_millis(10));
        let t0 = c.start;
        // Mid-period rounds up to the next tick.
        assert_eq!(
            c.tick_at_or_after(t0 + Duration::from_millis(13), None),
            t0 + Duration::from_millis(20)
        );
        // Exactly on a tick is that tick...
        assert_eq!(
            c.tick_at_or_after(t0 + Duration::from_millis(20), None),
            t0 + Duration::from_millis(20)
        );
        // ...unless that tick already had its frame.
        let last = Some(t0 + Duration::from_millis(20));
        assert_eq!(
            c.tick_at_or_after(t0 + Duration::from_millis(20), last),
            t0 + Duration::from_millis(30)
        );
        // A late request skips the ticks it missed rather than catching up.
        assert_eq!(
            c.tick_at_or_after(t0 + Duration::from_millis(55), last),
            t0 + Duration::from_millis(60)
        );
        assert_eq!(c.micros(t0 + Duration::from_millis(60)), 60_000);
    }

    #[test]
    fn a_zero_period_is_one_microsecond() {
        let c = Clock::new(Instant::now(), Duration::ZERO);
        let t = c.tick_at_or_after(c.start, Some(c.start));
        assert_eq!(t - c.start, Duration::from_micros(1));
    }

    /// What each continuation was run with, by name, in order.
    type Log = Arc<Mutex<Vec<(&'static str, Option<Vec<u8>>)>>>;

    /// A continuation that records what it was run with, under `name`.
    fn record(log: &Log, name: &'static str) -> impl FnOnce(Option<Vec<u8>>) + Send + 'static {
        let log = Arc::clone(log);
        move |data| log.lock().unwrap().push((name, data))
    }

    #[test]
    fn a_response_runs_its_message_s_continuation_once() {
        let w = Wake::default();
        let log = Log::default();
        let a = w.inner.await_response(Box::new(record(&log, "a")));
        let b = w.inner.await_response(Box::new(record(&log, "b")));
        assert!(a != 0 && b != 0 && a != b);
        w.respond(b, Some(vec![1]));
        // Answered already, never given out, and the id of no response.
        w.respond(b, Some(vec![2]));
        w.respond(b + 1, None);
        w.respond(0, None);
        w.respond(a, None);
        assert_eq!(*log.lock().unwrap(), [("b", Some(vec![1])), ("a", None)]);
        assert!(w.inner.waiting().by_id.is_empty());
    }

    #[test]
    fn closing_answers_every_message_with_none() {
        let w = Wake::default();
        let log = Log::default();
        // Dispatched and waiting, then two still queued, one of them posted.
        let _ = w.inner.await_response(Box::new(record(&log, "dispatched")));
        w.send("c", Some(vec![1]), record(&log, "queued"));
        w.post("c", None);
        assert_eq!(w.inner.lock().outbound.len(), 2);
        w.inner.close();
        w.send("c", None, record(&log, "late"));
        assert_eq!(
            *log.lock().unwrap(),
            [("dispatched", None), ("queued", None), ("late", None)]
        );
        assert!(w.inner.lock().outbound.is_empty());
    }

    fn motion(x: f64) -> PointerEvent {
        use fl_input::{PointerDeviceKind, PointerPhase};
        PointerEvent::new(
            PointerPhase::Move,
            PointerDeviceKind::Touch,
            Duration::ZERO,
            x,
            0.0,
        )
    }

    fn pointer(e: &Event) -> Option<&PointerEvent> {
        match e {
            Event::Pointer(e, _) => Some(e),
            Event::Key(_) | Event::Text(..) => None,
        }
    }

    fn key_down() -> KeyEvent {
        use fl_input::KeyData;
        KeyEvent {
            data: vec![KeyData {
                physical: 0x0007_0004,
                logical: 0x61,
                ..KeyData::default()
            }],
            raw: Some(b"{}".to_vec()),
            native: None,
        }
    }

    #[test]
    fn keys_are_queued_in_their_place_and_never_dropped() {
        let w = Wake::default();
        let input = w.input();
        let moves: Vec<PointerEvent> = (0..INPUT_LIMIT).map(|i| motion(i as f64)).collect();
        input.pointer_events(&moves);
        input.key_event(key_down());
        input.pointer_events(&[motion(1.0)]);
        input.key_event(key_down());
        let p = w.inner.lock();
        // The limit is passed by the keys alone; the move after it is gone.
        assert_eq!(p.input.len(), INPUT_LIMIT + 2);
        assert_eq!(p.input_dropped, 1);
        assert!(matches!(p.input.back(), Some(Event::Key(_))));
        assert_eq!(p.keys.events, 2);
    }

    #[test]
    fn an_input_methods_text_waits_its_turn_behind_the_keys() {
        use fl_input::text::ImEvent;
        let w = Wake::default();
        let input = w.input();
        input.key_event(key_down());
        w.text_events(&[ImEvent::Commit("c".into())]);
        input.key_event(key_down());
        // Nothing is queued for nothing.
        w.text_events(&[]);
        let p = w.inner.lock();
        let kinds: Vec<&str> = p
            .input
            .iter()
            .map(|e| match e {
                Event::Key(_) => "key",
                Event::Text(..) => "text",
                Event::Pointer(..) => "pointer",
            })
            .collect();
        assert_eq!(kinds, ["key", "text", "key"]);
        // Not dispatched ahead of them as a message.
        assert!(p.outbound.is_empty());
    }

    /// `fl_keyboard_manager_test.cc`'s eight cases of who answered
    /// (`EngineHandledChannelNotHandledSync` and the rest): handled if
    /// either says so, in either order, and only once both have.
    #[test]
    fn a_key_is_handled_if_either_answer_says_so() {
        let w = Wake::default();
        for (engine, channel, engine_first) in [
            (true, false, true),
            (false, true, true),
            (true, true, true),
            (false, false, true),
            (true, false, false),
            (false, true, false),
            (true, true, false),
            (false, false, false),
        ] {
            let before = w.keys();
            let answer = KeyAnswer::new(&w.inner, 2, None);
            let (first, second) = if engine_first {
                (engine, channel)
            } else {
                (channel, engine)
            };
            answer.answer(first);
            assert_eq!(w.keys(), before, "one answer is not enough");
            answer.answer(second);
            let after = w.keys();
            let handled = engine || channel;
            assert_eq!(after.handled - before.handled, u64::from(handled));
            assert_eq!(after.unhandled - before.unhandled, u64::from(!handled));
        }
        // `EngineNoResponseChannelHandled`: with no answer from one, the
        // key is still waiting.
        let before = w.keys();
        let answer = KeyAnswer::new(&w.inner, 2, None);
        answer.answer(true);
        assert_eq!(w.keys(), before);
        // An answer after the wake is gone is counted nowhere, and harms
        // nothing.
        drop(w);
        answer.answer(false);
    }

    #[test]
    fn past_its_limit_the_input_queue_drops_motion_and_nothing_else() {
        use fl_input::PointerPhase;
        let w = Wake::default();
        let input = w.input();
        let moves: Vec<PointerEvent> = (0..INPUT_LIMIT + 10).map(|i| motion(i as f64)).collect();
        input.pointer_events(&moves);
        assert_eq!(w.inner.lock().input.len(), INPUT_LIMIT);
        assert_eq!(w.input_dropped(), 10);
        // The oldest are kept: the converter moves a pointer to its next
        // event, so what is lost is the way there.
        assert_eq!(
            w.inner.lock().input.back().and_then(pointer).map(|e| e.x),
            Some((INPUT_LIMIT - 1) as f64)
        );
        let up = PointerEvent {
            phase: PointerPhase::Up,
            ..motion(9.0)
        };
        input.pointer_events(&[motion(1.0), up, motion(2.0)]);
        assert_eq!(w.inner.lock().input.len(), INPUT_LIMIT + 1);
        assert_eq!(w.input_dropped(), 12);
        assert_eq!(
            w.inner
                .lock()
                .input
                .back()
                .and_then(pointer)
                .map(|e| e.phase),
            Some(PointerPhase::Up)
        );
    }

    /// A key the framework did not handle is offered to text input, and
    /// what it typed waits for the framework like any message (`fl_view`'s
    /// redispatch). The one test here that gives the handler a client: it
    /// is the process's.
    #[test]
    fn an_unhandled_key_is_offered_to_text_input() {
        let typed = |c: char| XkbKey {
            pressed: true,
            keyval: c as u32,
            unicode: c as u32,
            ..XkbKey::default()
        };
        let w = Wake::default();
        fl_ui::text_input::set_input_method(Box::new(fl_input::text::Direct));

        // No text field has the keyboard: unhandled, and that is all.
        KeyAnswer::new(&w.inner, 1, Some(typed('a'))).answer(false);
        assert_eq!((w.keys().unhandled, w.keys().text), (1, 0));
        assert!(w.inner.lock().outbound.is_empty());

        let call = br#"{"method":"TextInput.setClient","args":[5,{}]}"#;
        assert!(fl_ui::text_input::handle_call(Some(call)).is_some());
        // Handled by the framework: not text input's.
        KeyAnswer::new(&w.inner, 1, Some(typed('a'))).answer(true);
        assert_eq!((w.keys().handled, w.keys().text), (1, 0));
        // An event that is no key's, and a release.
        KeyAnswer::new(&w.inner, 1, None).answer(false);
        let release = XkbKey {
            pressed: false,
            ..typed('a')
        };
        KeyAnswer::new(&w.inner, 1, Some(release)).answer(false);
        assert_eq!((w.keys().unhandled, w.keys().text), (3, 0));
        assert!(w.inner.lock().outbound.is_empty());

        // Both answers in, neither handled: typed.
        let answer = KeyAnswer::new(&w.inner, 2, Some(typed('b')));
        answer.answer(false);
        assert!(w.inner.lock().outbound.is_empty(), "one answer to come");
        answer.answer(false);
        assert_eq!((w.keys().unhandled, w.keys().text), (4, 1));
        {
            let p = w.inner.lock();
            assert!(!p.idle);
            let sent: Vec<(&str, String)> = p
                .outbound
                .iter()
                .map(|m| {
                    let data = m.data.as_deref().unwrap_or_default();
                    (
                        m.channel.as_str(),
                        String::from_utf8_lossy(data).into_owned(),
                    )
                })
                .collect();
            assert_eq!(sent.len(), 1);
            assert_eq!(sent[0].0, "flutter/textinput");
            assert!(
                sent[0].1.starts_with(
                    r#"{"method":"TextInputClient.updateEditingState","args":[5,{"text":"b","#
                ),
                "{sent:?}"
            );
            assert!(p.outbound[0].respond.is_none());
        }

        // The loop ended: counted, and nothing queued for no one.
        w.inner.close();
        KeyAnswer::new(&w.inner, 1, Some(typed('c'))).answer(false);
        assert_eq!((w.keys().unhandled, w.keys().text), (5, 1));
        assert!(w.inner.lock().outbound.is_empty());
        fl_ui::text_input::reset();
    }

    /// Each delivery is a packet, as each `FlutterEngineSendPointerEvent`
    /// is: the queue keeps which events came together.
    #[test]
    fn pointer_events_keep_the_packets_they_came_in() {
        let w = Wake::default();
        let input = w.input();
        input.pointer_events(&[motion(1.0), motion(2.0)]);
        input.pointer_events(&[motion(3.0)]);
        input.key_event(key_down());
        input.pointer_events(&[]);
        input.pointer_events(&[motion(4.0)]);
        let p = w.inner.lock();
        let packets: Vec<Option<(f64, u64)>> = p
            .input
            .iter()
            .map(|e| match e {
                Event::Pointer(e, packet) => Some((e.x, *packet)),
                Event::Key(_) | Event::Text(..) => None,
            })
            .collect();
        assert_eq!(
            packets,
            [
                Some((1.0, 1)),
                Some((2.0, 1)),
                Some((3.0, 2)),
                None,
                Some((4.0, 4))
            ]
        );
    }

    #[test]
    fn a_source_is_counted_while_it_lives_and_told_when_the_loop_ends() {
        let w = Wake::default();
        let a = w.input();
        let b = a.clone();
        assert_eq!(w.inner.lock().sources, 2);
        drop(a);
        assert_eq!(w.inner.lock().sources, 1);
        assert!(!b.is_closed());
        // Never idle, but ended: the wait is over, and says which.
        let waiter = std::thread::spawn({
            let b = b.clone();
            move || b.wait_idle()
        });
        w.inner.close();
        assert!(!waiter.join().unwrap_or(true));
        assert!(b.is_closed());
        b.pointer_events(&[motion(1.0)]);
        assert!(w.inner.lock().input.is_empty());
        drop(b);
        assert_eq!(w.inner.lock().sources, 0);
    }

    #[test]
    fn idle_ends_with_anything_to_do() {
        let w = Wake::default();
        let input = w.input();
        let idle = |w: &Wake| w.inner.lock().idle;
        let set = |w: &Wake| w.inner.lock().idle = true;
        set(&w);
        assert!(input.wait_idle());
        input.pointer_events(&[motion(1.0)]);
        assert!(!idle(&w));
        set(&w);
        w.request_frame();
        assert!(!idle(&w));
        set(&w);
        w.post("c", None);
        assert!(!idle(&w));
        set(&w);
        w.reply_arrived();
        assert!(!idle(&w));
        set(&w);
        (w.notify())();
        assert!(!idle(&w));
    }

    /// A change of the app's state is a message for the framework on its
    /// lifecycle channel, the state's name as text, in the order told.
    #[test]
    fn a_lifecycle_state_is_told_on_its_channel() {
        let w = Wake::default();
        w.lifecycle(Lifecycle::Hidden);
        w.lifecycle(Lifecycle::Resumed);
        let mut p = w.inner.lock();
        let told: Vec<(String, Option<Vec<u8>>)> =
            p.outbound.drain(..).map(|m| (m.channel, m.data)).collect();
        assert_eq!(
            told,
            [
                (
                    "flutter/lifecycle".to_owned(),
                    Some(b"AppLifecycleState.hidden".to_vec())
                ),
                (
                    "flutter/lifecycle".to_owned(),
                    Some(b"AppLifecycleState.resumed".to_vec())
                ),
            ]
        );
        for state in [Lifecycle::Inactive, Lifecycle::Paused] {
            assert!(state.name().starts_with("AppLifecycleState."));
        }
    }

    /// Memory being short is a message for the framework on its system
    /// channel, as JSON, and a word for the VM, once for however many
    /// times it was said before the loop took it. Nothing once the loop
    /// has returned.
    #[test]
    fn low_memory_is_told_on_the_system_channel() {
        let w = Wake::default();
        w.low_memory();
        w.low_memory();
        {
            let mut p = w.inner.lock();
            assert!(p.low_memory);
            assert!(!p.idle);
            let told: Vec<(String, Option<Vec<u8>>)> =
                p.outbound.drain(..).map(|m| (m.channel, m.data)).collect();
            let pressure = Some(br#"{"type":"memoryPressure"}"#.to_vec());
            assert_eq!(
                told,
                [
                    ("flutter/system".to_owned(), pressure.clone()),
                    ("flutter/system".to_owned(), pressure),
                ]
            );
            p.low_memory = false;
        }
        w.inner.close();
        w.low_memory();
        let p = w.inner.lock();
        assert!(!p.low_memory);
        assert!(p.outbound.is_empty());
    }

    /// A frame is begun at its tick when there is room for it, held past
    /// it when there is not, and then begun at the first tick from when
    /// there was (#327).
    #[test]
    fn a_frame_waits_for_room_and_then_for_a_tick() {
        use std::sync::atomic::{AtomicBool, Ordering};
        let ms = Duration::from_millis;
        let start = Instant::now();
        let clock = Clock::new(start, ms(10));
        let w = Wake::default();
        let full = Arc::new(AtomicBool::new(false));
        {
            let full = Arc::clone(&full);
            w.hold_frames_while(move || full.load(Ordering::Acquire));
        }
        let mut p = w.inner.lock();
        let mut held = false;
        let asked = start + ms(3);
        p.frame = Some(asked);

        // Room: waited for its tick, and begun with it.
        let due = |p: &mut Pending, held: &mut bool, asked, at| {
            frame_due(p, asked, &clock, Some(start), held, at)
        };
        assert_eq!(
            due(&mut p, &mut held, asked, start + ms(4)),
            Due::Wait(ms(6))
        );
        assert_eq!(
            due(&mut p, &mut held, asked, start + ms(11)),
            Due::Begin(start + ms(10))
        );
        assert!(!held);

        // None: before its tick that is no hold, there may be room by then.
        full.store(true, Ordering::Release);
        assert_eq!(
            due(&mut p, &mut held, asked, start + ms(4)),
            Due::Wait(ms(6))
        );
        assert!(!held);
        // Room by its tick: begun at it, as if it had never been full.
        full.store(false, Ordering::Release);
        assert_eq!(
            due(&mut p, &mut held, asked, start + ms(10)),
            Due::Begin(start + ms(10))
        );
        assert_eq!(p.frame, Some(asked));

        // None at its tick: held, for as long as there is none.
        full.store(true, Ordering::Release);
        assert_eq!(due(&mut p, &mut held, asked, start + ms(10)), Due::Held);
        assert!(held);
        assert_eq!(due(&mut p, &mut held, asked, start + ms(13)), Due::Held);
        assert_eq!(p.frame, Some(asked));

        // Room, between two ticks: asked for afresh, and not begun at once
        // with the tick that passed.
        full.store(false, Ordering::Release);
        let room = start + ms(24);
        assert_eq!(due(&mut p, &mut held, asked, room), Due::Wait(ms(6)));
        assert!(!held);
        assert_eq!(p.frame, Some(room));
        // As the loop does from here: with what `p` says was asked.
        assert_eq!(
            due(&mut p, &mut held, room, start + ms(30)),
            Due::Begin(start + ms(30))
        );

        // Nothing says whether there is room: there always is.
        p.full = None;
        assert_eq!(
            due(&mut p, &mut held, asked, start + ms(10)),
            Due::Begin(start + ms(10))
        );
    }

    /// A blank is passed over after a run of flips at which the held frame
    /// sat idle, and after longer and longer runs when it is needed again
    /// soon; after a long while with none, after a short run again (#339).
    #[test]
    fn a_blank_is_passed_over_less_often_when_it_is_needed_again_soon() {
        let p = PassOver::default();
        // Flips until one says to pass a blank over, the frame idle at each.
        let run = |p: &PassOver| (1..).find(|_| p.at_flip(true)).unwrap();
        // One that did not sit idle starts the run again.
        assert!(!p.at_flip(true));
        assert!(!p.at_flip(true));
        assert!(!p.at_flip(false));
        assert_eq!(run(&p), IDLE_FLIPS);
        // Needed again at once: twice as long a run each time, to the most.
        assert_eq!(run(&p), IDLE_FLIPS);
        assert_eq!(run(&p), IDLE_FLIPS * 2);
        assert_eq!(run(&p), IDLE_FLIPS * 4);
        for _ in 0..12 {
            run(&p);
        }
        assert_eq!(run(&p), IDLE_FLIPS_AT_MOST);
        // A long while with nothing held, and it is as at first.
        for _ in 0..QUIET_FLIPS {
            assert!(!p.at_flip(false));
        }
        assert_eq!(run(&p), IDLE_FLIPS);

        // Half a period idle is long enough, and a mode with no rate has
        // none.
        let ms = Duration::from_millis;
        let at = Instant::now();
        assert!(PassOver::idle_long_enough(at, at + ms(8), ms(16)));
        assert!(!PassOver::idle_long_enough(at, at + ms(7), ms(16)));
        assert!(!PassOver::idle_long_enough(at + ms(1), at, ms(16)));
        assert!(!PassOver::idle_long_enough(at, at + ms(8), Duration::ZERO));
    }

    /// A frame due on a blank that is passed over begins on the one after,
    /// and only that frame: the next is due as it would have been (#339).
    #[test]
    fn a_frame_due_on_a_blank_passed_over_takes_the_next() {
        let ms = Duration::from_millis;
        let start = Instant::now();
        let clock = Clock::new(start, ms(10));
        let w = Wake::default();
        // The blank at 20 ms, as a display says it: a little off the
        // clock's reckoning.
        w.skip_tick(start + ms(20) + Duration::from_micros(300));
        let mut p = w.inner.lock();
        let mut held = false;
        let due = |p: &mut Pending, held: &mut bool, asked, last, at| {
            frame_due(p, asked, &clock, Some(last), held, at)
        };
        // Due before it: begun as ever, and the blank is still passed over.
        let asked = start + ms(3);
        assert_eq!(
            due(&mut p, &mut held, asked, start, start + ms(10)),
            Due::Begin(start + ms(10))
        );
        assert!(p.skip.is_some());
        // Due on it: waits for the one after, however often it is asked.
        let asked = start + ms(12);
        let last = start + ms(10);
        assert_eq!(
            due(&mut p, &mut held, asked, last, start + ms(20)),
            Due::Wait(ms(10))
        );
        assert_eq!(
            due(&mut p, &mut held, asked, last, start + ms(25)),
            Due::Wait(ms(5))
        );
        assert_eq!(
            due(&mut p, &mut held, asked, last, start + ms(30)),
            Due::Begin(start + ms(30))
        );
        // The next is due on its own blank, and nothing is passed over.
        let asked = start + ms(32);
        assert_eq!(
            due(&mut p, &mut held, asked, start + ms(30), start + ms(40)),
            Due::Begin(start + ms(40))
        );
        assert!(p.skip.is_none());
    }

    #[test]
    fn a_wake_never_run_answers_when_dropped() {
        let log = Log::default();
        let w = Wake::default();
        w.clone().send("c", None, record(&log, "queued"));
        assert!(log.lock().unwrap().is_empty());
        drop(w);
        assert_eq!(*log.lock().unwrap(), [("queued", None)]);
    }

    #[test]
    fn wake_counts_messages_and_one_frame_request() {
        let w = Wake::default();
        let n = w.notify();
        n();
        n();
        w.request_frame();
        w.request_frame();
        let p = w.inner.lock();
        assert_eq!(p.messages, 2);
        assert!(p.frame.is_some());
    }
}
