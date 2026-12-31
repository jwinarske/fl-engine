//! The window: made, sized and ended on the main thread, where AppKit tells
//! its delegate what happened to it, and the delegate says what that means
//! to whoever holds the [`Window`].

use std::cell::Cell;
use std::ffi::{c_void, CString};
use std::ptr::NonNull;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

use fl_input::pointer::{Gesture, Step};
use fl_input::text::ImEvent;
use fl_input::xkb::XkbKey;

use crate::keymap::{flags, Layout};
use crate::objc::{
    autoreleased, class, ivar_offset, kCAGravityTopLeft, make_class, msg, objc_release,
    objc_retain, on_main_thread, sel, CACurrentMediaTime, CGPoint, CGRect, CGSize, Id,
    NSDefaultRunLoopMode, NSRunLoopCommonModes, Sel,
};
use crate::view::{Cursor, Typing, View};

/// What the window was told, in the order it was told.
#[derive(Clone, Debug, PartialEq)]
pub enum Event {
    /// Its content is now this many physical pixels: the user's drag, a
    /// zoom, [`Window::resize`], or a move to a display of another scale.
    /// Never told while the window is minimized.
    Resized { width: u32, height: u32 },
    /// It is minimized to the Dock and has nothing on the screen to draw
    /// to. [`Window::size`] stays what it was.
    Minimized,
    /// It is back from the Dock, after [`Event::Minimized`]. A
    /// [`Event::Resized`] follows if it is not the size it was.
    Restored,
    /// It is now on a display of this many physical pixels to a point
    /// ([`Window::scale`]): two on a Retina display, one on most others. A
    /// [`Event::Resized`] follows, as the same points are now that many
    /// pixels.
    ScaleChanged { scale: f64 },
    /// The user asked it to close: its close button, the Dock's Quit, or
    /// [`Window::request_close`]. It stays open until the [`Window`] is
    /// dropped; whether to close is the holder's to decide.
    CloseRequested,
    /// When its display's vertical blanks are, after
    /// [`Window::ask_vblank`].
    Vblank(Vblank),
    /// The mouse is here, in physical pixels from the content's top left:
    /// moved, or come over it. Outside it too, while a button is down.
    MouseMoved { x: f64, y: f64 },
    MouseButton {
        button: Button,
        pressed: bool,
        x: f64,
        y: f64,
    },
    /// The mouse has left the content, or another window has the keyboard.
    MouseLeft,
    /// A wheel turned, by so many points: down and to the right are more.
    Scroll { x: f64, y: f64, dx: f64, dy: f64 },
    /// Two fingers on a trackpad.
    Gesture {
        gesture: Gesture,
        step: Step,
        x: f64,
        y: f64,
    },
    /// A key moved, its time not said.
    Key(XkbKey),
    /// The window has the keyboard, with these modifiers in effect as GDK
    /// reports them.
    Focused { state: u32 },
    /// It has not: what was down has been told up.
    FocusLost,
    /// The keyboard's layout is this from now on.
    LayoutChanged(Layout),
    /// What an input method did outside a key.
    Text(Vec<ImEvent>),
}

/// A button of the mouse.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Button {
    Left,
    Right,
    Middle,
    Back,
    Forward,
}

/// A vertical blank of the display a window is on, and the time between
/// two: those after it are whole periods on.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Vblank {
    /// The last there was when it was asked.
    pub at: Instant,
    pub period: Duration,
    /// Blanks a second: the display's refresh rate.
    pub hz: f64,
    /// `at` as the display link says it, in seconds by the host's clock:
    /// `at` is made of it with two clocks read one after the other.
    pub host: f64,
}

impl Vblank {
    /// The blank at `timestamp` by the host's clock, which reads `host_now`
    /// at `now`, and those `duration` seconds apart. `None` for what is no
    /// display's: under 20 a second or over 1,000, or a time that is none.
    fn new(timestamp: f64, duration: f64, host_now: f64, now: Instant) -> Option<Vblank> {
        let hz = 1.0 / duration;
        if !(20.0..=1000.0).contains(&hz) {
            return None;
        }
        let since = host_now - timestamp;
        let at = if since >= 0.0 {
            now.checked_sub(Duration::try_from_secs_f64(since).ok()?)?
        } else {
            now.checked_add(Duration::try_from_secs_f64(-since).ok()?)?
        };
        Some(Vblank {
            at,
            period: Duration::from_secs_f64(duration),
            hz,
            host: timestamp,
        })
    }
}

/// The ticks of a display link that was started, until one is told.
#[derive(Clone, Copy, Default)]
struct Ticks {
    /// When the last was, and how many there were.
    last: Option<f64>,
    count: u32,
    /// How many in a row, to the last, were whole periods after the one before.
    steady: u32,
}

impl Ticks {
    /// The last of so many is told whatever it is: a display whose blanks are
    /// on no grid has them told still.
    const MOST: u32 = 12;

    /// So many in a row are whole periods after the one before when one is
    /// told: three ticks that agree. A tick that follows some missed may be off
    /// the grid, as a new link's first may, and so, at times, may a few after
    /// it: on GitHub's Macs two that were off agreed, within 0.05, about once in
    /// 4,000 asks.
    const STEADY: u32 = 2;

    /// Ticks further apart, in periods, are not held against each other: a
    /// window hidden while asked has its next when it is shown again.
    const NEAR: f64 = 8.5;

    /// How far from whole periods apart two ticks that agree may be, in
    /// periods. Nearly all on the grid are within a hundredth. Two steps add
    /// up: with 0.05 here, a tick 0.063 off the grid was told.
    const OFF: f64 = 0.02;

    /// Takes the tick at `timestamp`, of a display whose blanks are `duration`
    /// apart, and says whether to tell it: where it and the one before are
    /// each whole periods after the one before them, and not many.
    fn tell(&mut self, timestamp: f64, duration: f64) -> bool {
        let steady = self.last.is_some_and(|last| {
            let periods = (timestamp - last) / duration;
            (0.5..Ticks::NEAR).contains(&periods) && (periods - periods.round()).abs() < Ticks::OFF
        });
        self.last = Some(timestamp);
        self.count += 1;
        self.steady = if steady { self.steady + 1 } else { 0 };
        let tell = self.steady >= Ticks::STEADY || self.count >= Ticks::MOST;
        if tell {
            *self = Ticks::default();
        }
        tell
    }
}

/// What a window is opened as.
#[derive(Clone, Debug)]
pub struct Options {
    /// The text of its title bar.
    pub title: String,
    /// Its content, in physical pixels, each taken as 1 to
    /// [`MAX_SIDE`]: a `CAMetalLayer` draws no more than that. At a scale of
    /// two an odd number is a half point, which AppKit may round.
    pub width: u32,
    pub height: u32,
    /// Shown, and the application activated as one the user opened is.
    /// Without it the window exists and is drawn to, and is not on the
    /// screen.
    pub visible: bool,
}

/// The most physical pixels a side of a window's content is taken as.
pub const MAX_SIDE: u32 = 16384;

/// The scale of the display a window opens on: the one with the keyboard's
/// window, or the first. 1 with none. For the main thread.
pub fn main_scale() -> f64 {
    let mut scale = 1.0;
    autoreleased(|| {
        // SAFETY: AppKit's own messages, with the types they are declared
        // with; the screen is used before the pool it is in is let go.
        unsafe {
            let screen: Id = msg!(class(c"NSScreen"), c"mainScreen" => Id);
            if !screen.is_null() {
                scale = msg!(screen, c"backingScaleFactor" => f64);
            }
        }
    });
    scale
}

/// A window could not be made, and why.
#[derive(Debug)]
pub struct WindowError(String);

impl std::fmt::Display for WindowError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for WindowError {}

/// What the delegate keeps current and the holder reads.
pub(crate) struct Shared {
    /// The content, its width in the high half and its height in the low.
    size: AtomicU64,
    /// The backing scale factor, an `f64`'s bits.
    scale: AtomicU64,
    minimized: AtomicBool,
}

impl Shared {
    pub(crate) fn scale(&self) -> f64 {
        f64::from_bits(self.scale.load(Ordering::Acquire))
    }
}

/// A window's size, scale and whether it is minimized, as they are: what
/// [`Window::state`] gives, for any thread.
#[derive(Clone)]
pub struct State(Arc<Shared>);

impl State {
    /// As [`Window::size`].
    pub fn size(&self) -> (u32, u32) {
        unpack(self.0.size.load(Ordering::Acquire))
    }

    /// As [`Window::minimized`].
    pub fn minimized(&self) -> bool {
        self.0.minimized.load(Ordering::Acquire)
    }

    /// As [`Window::scale`].
    pub fn scale(&self) -> f64 {
        f64::from_bits(self.0.scale.load(Ordering::Acquire))
    }
}

/// What the delegate reaches through its one instance variable: the
/// objects it reads and the channel it tells. Freed after the delegate is
/// taken off the window.
struct Inner {
    window: Id,
    view: Id,
    layer: Id,
    shared: Arc<Shared>,
    tx: Sender<Event>,
    /// The display link's ticks since it was asked, the main thread's alone.
    ticks: Cell<Ticks>,
}

/// A top-level window, open until this is dropped.
///
/// Made on the main thread and kept there: AppKit's windows are not to be
/// touched from another, so this is neither `Send` nor `Sync`. What the
/// user did arrives as [`Event`]s once [`pump_events`] has had AppKit
/// deliver it; what is asked here is told at once.
pub struct Window {
    window: Id,
    view: Id,
    layer: Id,
    delegate: Id,
    /// A `CADisplayLink` telling the delegate, paused but when asked.
    link: Id,
    inner: *mut Inner,
    shared: Arc<Shared>,
    events: Receiver<Event>,
}

/// `NSWindowStyleMaskTitled | Closable | Miniaturizable | Resizable`.
const STYLE: u64 = 1 | 2 | 4 | 8;
/// `NSBackingStoreBuffered`.
const BUFFERED: u64 = 2;
/// `NSApplicationActivationPolicyRegular`: a Dock icon and a menu bar.
const REGULAR: isize = 0;
/// Every kind of event.
const ANY_EVENT: u64 = u64::MAX;
/// `NSEventTypeKeyUp`.
const KEY_UP: u64 = 11;
/// `NSEventTypeApplicationDefined`.
const APPLICATION_DEFINED: u64 = 15;
/// What the display link tells the delegate.
const BLANKED: &std::ffi::CStr = c"flBlanked:";
const DELEGATE_IVAR: &std::ffi::CStr = c"fl_inner";

impl Window {
    /// Opens a window, at the scale of the display AppKit puts it on.
    ///
    /// On the main thread only, which is AppKit's; anywhere else this is an
    /// error. The application is made ready on the first call.
    pub fn open(options: Options) -> Result<Window, WindowError> {
        if !on_main_thread() {
            return Err(WindowError(
                "an AppKit window is opened on the main thread".into(),
            ));
        }
        let title = CString::new(options.title.replace('\0', ""))
            .map_err(|e| WindowError(format!("title: {e}")))?;
        let delegate_class = delegate_class()
            .ok_or_else(|| WindowError("the window delegate's class was refused".into()))?;
        let offset = ivar_offset(delegate_class, DELEGATE_IVAR)
            .ok_or_else(|| WindowError("the window delegate has no instance variable".into()))?;
        let (width, height) = (clamp(options.width), clamp(options.height));
        autoreleased(|| {
            // SAFETY: each message is AppKit's or Core Animation's, sent on
            // the main thread with the types it is declared with; the objects
            // made here are retained by this window until it is dropped.
            unsafe {
                let app = application(options.visible);
                let guess = main_scale();
                let rect = CGRect {
                    origin: CGPoint::default(),
                    size: points(width, height, guess),
                };
                let window: Id = msg!(class(c"NSWindow"), c"alloc" => Id);
                let window: Id = msg!(
                    window,
                    c"initWithContentRect:styleMask:backing:defer:",
                    rect; CGRect,
                    STYLE; u64,
                    BUFFERED; u64,
                    false; bool
                    => Id
                );
                if window.is_null() {
                    return Err(WindowError("NSWindow was not made".into()));
                }
                msg!(window, c"setReleasedWhenClosed:", false; bool => ());
                let title: Id = msg!(
                    class(c"NSString"),
                    c"stringWithUTF8String:",
                    title.as_ptr(); *const std::ffi::c_char
                    => Id
                );
                msg!(window, c"setTitle:", title; Id => ());

                // The view hosts the layer: set before the view wants one, so
                // the layer is this one and not one AppKit makes.
                let layer: Id = msg!(class(c"CAMetalLayer"), c"alloc" => Id);
                let layer: Id = msg!(layer, c"init" => Id);
                let (tx, events) = mpsc::channel();
                let shared = Arc::new(Shared {
                    size: AtomicU64::new(0),
                    scale: AtomicU64::new(guess.to_bits()),
                    minimized: AtomicBool::new(false),
                });
                let view = View::make(window, rect, Arc::clone(&shared), tx.clone());
                if layer.is_null() || view.is_null() {
                    if !view.is_null() {
                        View::end(view);
                    }
                    for object in [layer, view, window] {
                        release(object);
                    }
                    return Err(WindowError("the view or its layer was not made".into()));
                }
                // A frame of the size the window was stays at its top left
                // until one of its size is shown, and is not stretched.
                msg!(layer, c"setContentsGravity:", kCAGravityTopLeft; Id => ());
                msg!(view, c"setLayer:", layer; Id => ());
                msg!(view, c"setWantsLayer:", true; bool => ());
                msg!(window, c"setContentView:", view; Id => ());

                // At the display's own scale, which the guess may not have
                // been: the same pixels are then another number of points.
                let scale = msg!(window, c"backingScaleFactor" => f64);
                if scale != guess {
                    msg!(window, c"setContentSize:", points(width, height, scale); CGSize => ());
                }

                shared.scale.store(scale.to_bits(), Ordering::Release);
                let inner = Box::into_raw(Box::new(Inner {
                    window,
                    view,
                    layer,
                    shared: Arc::clone(&shared),
                    tx,
                    ticks: Cell::new(Ticks::default()),
                }));
                lay_out(&*inner, scale);
                let delegate: Id = msg!(delegate_class, c"alloc" => Id);
                let delegate: Id = msg!(delegate, c"init" => Id);
                if delegate.is_null() {
                    drop(Box::from_raw(inner));
                    View::end(view);
                    for object in [layer, view, window] {
                        release(object);
                    }
                    return Err(WindowError("the window delegate was not made".into()));
                }
                *delegate.cast::<u8>().offset(offset).cast::<*mut Inner>() = inner;
                msg!(window, c"setDelegate:", delegate; Id => ());

                // It holds the delegate until it is invalidated, and follows
                // the window from display to display.
                let link: Id = msg!(
                    window,
                    c"displayLinkWithTarget:selector:",
                    delegate; Id,
                    sel(BLANKED); Sel
                    => Id
                );
                if !link.is_null() {
                    objc_retain(link);
                    msg!(link, c"setPaused:", true; bool => ());
                    let run_loop: Id = msg!(class(c"NSRunLoop"), c"mainRunLoop" => Id);
                    msg!(link, c"addToRunLoop:forMode:", run_loop; Id, NSRunLoopCommonModes; Id => ());
                }

                // The keyboard is the view's whenever it is the window's.
                msg!(window, c"makeFirstResponder:", view; Id => bool);

                if options.visible {
                    msg!(window, c"center" => ());
                    msg!(window, c"makeKeyAndOrderFront:", std::ptr::null_mut(); Id => ());
                    msg!(app, c"activateIgnoringOtherApps:", true; bool => ());
                }
                Ok(Window {
                    window,
                    view,
                    layer,
                    delegate,
                    link,
                    inner,
                    shared,
                    events,
                })
            }
        })
    }

    /// The `CAMetalLayer` the window's content is: what names it to
    /// `VK_EXT_metal_surface`. It lives as long as the window, and is kept
    /// at the window's size and scale, its drawable size the content's
    /// pixels.
    pub fn layer(&self) -> NonNull<c_void> {
        // Never null: the window is not made without it.
        NonNull::new(self.layer).unwrap_or(NonNull::dangling())
    }

    /// The `NSWindow`, for what this crate does not do with it. It lives as
    /// long as this does, and is the main thread's.
    pub fn ns_window(&self) -> NonNull<c_void> {
        NonNull::new(self.window).unwrap_or(NonNull::dangling())
    }

    /// macOS's text input, as the input method of the engine whose app the
    /// window shows: what makes text of the keys the framework does not
    /// handle. `None` if the window has none to give.
    pub fn typing(&self) -> Option<Typing> {
        View::typing(self.view)
    }

    /// The mouse's cursor while it is over the window's content, for the
    /// engine of the app the window shows.
    pub fn cursor(&self) -> Option<Cursor> {
        View::cursor(self.view)
    }

    /// The keyboard's layout, as the window last saw it:
    /// [`Event::LayoutChanged`] tells another.
    pub fn layout(&self) -> Option<Layout> {
        View::layout(self.view)
    }

    /// The content in physical pixels, as last seen. While the window is
    /// minimized, what it was before.
    pub fn size(&self) -> (u32, u32) {
        unpack(self.shared.size.load(Ordering::Acquire))
    }

    /// Whether the window is minimized to the Dock ([`Event::Minimized`]).
    pub fn minimized(&self) -> bool {
        self.shared.minimized.load(Ordering::Acquire)
    }

    /// The device pixel ratio: physical pixels to a point, the display's
    /// backing scale factor.
    pub fn scale(&self) -> f64 {
        f64::from_bits(self.shared.scale.load(Ordering::Acquire))
    }

    /// What the window has been told since it was last asked.
    pub fn events(&self) -> &Receiver<Event> {
        &self.events
    }

    /// What the window is told, from now on, for a thread of the holder's
    /// to wait on: [`Window::events`] has none after this. The receiver
    /// ends when the window does.
    pub fn take_events(&mut self) -> Receiver<Event> {
        let (_, ended) = mpsc::channel();
        std::mem::replace(&mut self.events, ended)
    }

    /// The window's size, scale and whether it is minimized, as they are,
    /// for any thread: what a raster thread asks before each frame.
    pub fn state(&self) -> State {
        State(Arc::clone(&self.shared))
    }

    /// The most times a second the display the window is on is drawn, as
    /// the system says; `None` where it is on none, or it does not say.
    pub fn refresh_rate(&self) -> Option<f64> {
        // SAFETY: the window is live, on the main thread; a message to no
        // screen is answered with zero.
        let hz = autoreleased(|| unsafe {
            let screen: Id = msg!(self.window, c"screen" => Id);
            msg!(screen, c"maximumFramesPerSecond" => isize)
        });
        (20..=1000).contains(&hz).then_some(hz as f64)
    }

    /// Asks when the blanks of the display the window is on are: an
    /// [`Event::Vblank`] says within a few of them, once [`pump_events`] runs. None
    /// comes while the window is on no display, as one not shown. The
    /// display link is stopped between, as it would otherwise wake the main
    /// thread at each blank, with nothing drawn too.
    pub fn ask_vblank(&self) {
        // SAFETY: the link is this window's, on the main thread; none, where
        // it was not made, does nothing.
        autoreleased(|| unsafe { msg!(self.link, c"setPaused:", false; bool => ()) });
    }

    /// Asks for content of `width` by `height` physical pixels, each taken
    /// as 1 to [`MAX_SIDE`]. An [`Event::Resized`] says what it came to, if
    /// it changed. A minimized window stays so, and is that size when it is
    /// restored.
    pub fn resize(&self, width: u32, height: u32) {
        let size = points(clamp(width), clamp(height), self.scale());
        // SAFETY: the window is live and this is the main thread, the only
        // one a Window is on.
        autoreleased(|| unsafe { msg!(self.window, c"setContentSize:", size; CGSize => ()) });
    }

    /// Asks the window to close as its close button does: an
    /// [`Event::CloseRequested`] follows.
    pub fn request_close(&self) {
        // SAFETY: as in `resize`.
        autoreleased(|| unsafe {
            msg!(self.window, c"performClose:", std::ptr::null_mut(); Id => ());
        });
    }
}

impl Drop for Window {
    fn drop(&mut self) {
        autoreleased(|| {
            // SAFETY: the objects are this window's, retained since it was
            // made, and released once; the delegate is taken off before what
            // it reads is freed, so nothing tells it of the close.
            unsafe {
                // The link first: it tells the delegate, and holds it.
                msg!(self.link, c"invalidate" => ());
                msg!(self.window, c"setDelegate:", std::ptr::null_mut(); Id => ());
                msg!(self.window, c"orderOut:", std::ptr::null_mut(); Id => ());
                msg!(self.window, c"close" => ());
                View::end(self.view);
                for object in [self.link, self.delegate, self.view, self.layer, self.window] {
                    release(object);
                }
                drop(Box::from_raw(self.inner));
            }
        });
    }
}

/// Has AppKit deliver what is waiting for the application's windows,
/// waiting up to `timeout` for the first, then taking what else came with
/// it; what each window is told arrives on its [`Window::events`]. The
/// number delivered: nothing is delivered off the main thread.
pub fn pump_events(timeout: Duration) -> usize {
    if !on_main_thread() {
        return 0;
    }
    autoreleased(|| {
        // SAFETY: the shared application, its events and the dates are
        // AppKit's and Foundation's, sent on the main thread.
        unsafe {
            let app: Id = msg!(class(c"NSApplication"), c"sharedApplication" => Id);
            let mut until: Id = msg!(
                class(c"NSDate"),
                c"dateWithTimeIntervalSinceNow:",
                timeout.as_secs_f64(); f64
                => Id
            );
            let mut delivered = 0;
            loop {
                let event: Id = msg!(
                    app,
                    c"nextEventMatchingMask:untilDate:inMode:dequeue:",
                    ANY_EVENT; u64,
                    until; Id,
                    NSDefaultRunLoopMode; Id,
                    true; bool
                    => Id
                );
                if event.is_null() {
                    break;
                }
                // The application keeps back a key coming up with Command
                // down, which would then be held for ever.
                let kind = msg!(event, c"type" => u64);
                if kind == KEY_UP && msg!(event, c"modifierFlags" => u64) & flags::COMMAND != 0 {
                    let window: Id = msg!(app, c"keyWindow" => Id);
                    msg!(window, c"sendEvent:", event; Id => ());
                } else {
                    msg!(app, c"sendEvent:", event; Id => ());
                }
                delivered += 1;
                until = msg!(class(c"NSDate"), c"distantPast" => Id);
            }
            msg!(app, c"updateWindows" => ());
            delivered
        }
    })
}

/// Ends a [`pump_events`] that is waiting, or the next one if none is, as
/// an event that came would: from any thread, for what the main thread is
/// to see besides its windows.
pub fn wake() {
    autoreleased(|| {
        // SAFETY: an event may be posted to the application from any thread;
        // the types are those the methods are declared with.
        unsafe {
            let app: Id = msg!(class(c"NSApplication"), c"sharedApplication" => Id);
            let event: Id = msg!(
                class(c"NSEvent"),
                c"otherEventWithType:location:modifierFlags:timestamp:windowNumber:context:subtype:data1:data2:",
                APPLICATION_DEFINED; u64,
                CGPoint::default(); CGPoint,
                0; u64,
                0.0; f64,
                0; isize,
                std::ptr::null_mut(); Id,
                0; i16,
                0; isize,
                0; isize
                => Id
            );
            if !event.is_null() {
                msg!(app, c"postEvent:atStart:", event; Id, false; bool => ());
            }
        }
    });
}

/// The shared application, made ready to show windows on the first call,
/// and a regular one, with a Dock icon, once a window is shown.
///
/// # Safety
///
/// On the main thread.
unsafe fn application(visible: bool) -> Id {
    static LAUNCHED: OnceLock<()> = OnceLock::new();
    static REGULAR_SET: OnceLock<()> = OnceLock::new();
    // SAFETY: AppKit's own messages, on the main thread as the caller says.
    unsafe {
        let app: Id = msg!(class(c"NSApplication"), c"sharedApplication" => Id);
        if visible {
            REGULAR_SET.get_or_init(|| {
                msg!(app, c"setActivationPolicy:", REGULAR; isize => bool);
                make_menu(app);
            });
        }
        LAUNCHED.get_or_init(|| {
            // Its Quit, the Dock's, would end the process under the threads
            // that are drawing: it asks the windows to close instead. A host
            // with a delegate of its own answers for itself.
            let host: Id = msg!(app, c"delegate" => Id);
            if host.is_null() {
                let class = make_class(
                    c"FlPlatformAppDelegate",
                    c"NSObject",
                    DELEGATE_IVAR,
                    &[(
                        c"applicationShouldTerminate:",
                        should_terminate as extern "C" fn(Id, Sel, Id) -> u64 as *const c_void,
                        c"Q@:@",
                    )],
                );
                if !class.is_null() {
                    // Kept for the process: the application does not retain it.
                    let delegate: Id = msg!(class, c"new" => Id);
                    msg!(app, c"setDelegate:", delegate; Id => ());
                }
            }
            msg!(app, c"finishLaunching" => ());
        });
        app
    }
}

/// The menu every application has, if the host has made none: hide it,
/// minimize its window, quit it. Their shortcuts are the system's, before
/// the app sees the keys.
///
/// # Safety
///
/// On the main thread.
unsafe fn make_menu(app: Id) {
    // SAFETY: AppKit's own messages, on the main thread as the caller says;
    // each object made is kept by the menu it is put in, and let go here.
    unsafe {
        let there: Id = msg!(app, c"mainMenu" => Id);
        if !there.is_null() {
            return;
        }
        let string = |text: &std::ffi::CStr| -> Id {
            msg!(
                class(c"NSString"),
                c"stringWithUTF8String:",
                text.as_ptr(); *const std::ffi::c_char
                => Id
            )
        };
        let new = |name: &std::ffi::CStr| -> Id { msg!(class(name), c"new" => Id) };
        let (bar, item, menu) = (new(c"NSMenu"), new(c"NSMenuItem"), new(c"NSMenu"));
        for (title, action, key) in [
            (c"Hide", c"hide:", c"h"),
            (c"Minimize", c"performMiniaturize:", c"m"),
            (c"Quit", c"terminate:", c"q"),
        ] {
            msg!(
                menu,
                c"addItemWithTitle:action:keyEquivalent:",
                string(title); Id,
                sel(action); Sel,
                string(key); Id
                => Id
            );
        }
        msg!(item, c"setSubmenu:", menu; Id => ());
        msg!(bar, c"addItem:", item; Id => ());
        msg!(app, c"setMainMenu:", bar; Id => ());
        for object in [menu, item, bar] {
            release(object);
        }
    }
}

/// The delegate's class, made the first time it is asked for.
fn delegate_class() -> Option<Id> {
    static CLASS: OnceLock<usize> = OnceLock::new();
    let class = *CLASS.get_or_init(|| {
        type Notified = extern "C" fn(Id, Sel, Id);
        type Asked = extern "C" fn(Id, Sel, Id) -> bool;
        let methods: [(&std::ffi::CStr, *const c_void, &std::ffi::CStr); 8] = [
            (
                c"windowDidResize:",
                did_resize as Notified as *const c_void,
                c"v@:@",
            ),
            (
                c"windowDidMiniaturize:",
                did_miniaturize as Notified as *const c_void,
                c"v@:@",
            ),
            (
                c"windowDidDeminiaturize:",
                did_deminiaturize as Notified as *const c_void,
                c"v@:@",
            ),
            (
                c"windowDidChangeBackingProperties:",
                did_change_backing as Notified as *const c_void,
                c"v@:@",
            ),
            (
                c"windowDidBecomeKey:",
                did_become_key as Notified as *const c_void,
                c"v@:@",
            ),
            (
                c"windowDidResignKey:",
                did_resign_key as Notified as *const c_void,
                c"v@:@",
            ),
            (BLANKED, blanked as Notified as *const c_void, c"v@:@"),
            (
                c"windowShouldClose:",
                should_close as Asked as *const c_void,
                c"B@:@",
            ),
        ];
        // SAFETY: each function takes the receiver, the selector and the one
        // object its encoding names, with the C calling convention.
        unsafe {
            make_class(
                c"FlPlatformWindowDelegate",
                c"NSObject",
                DELEGATE_IVAR,
                &methods,
            ) as usize
        }
    });
    (class != 0).then_some(class as Id)
}

/// What the delegate `this` reaches; `None` for one with nothing set.
fn inner<'a>(this: Id) -> Option<&'a Inner> {
    let offset = ivar_offset(delegate_class()?, DELEGATE_IVAR)?;
    // SAFETY: `this` is an instance of the delegate class, whose variable
    // is set to a live Inner before the delegate is set on its window, and
    // the delegate is taken off before the Inner is freed.
    unsafe {
        this.cast::<u8>()
            .offset(offset)
            .cast::<*const Inner>()
            .read()
            .as_ref()
    }
}

/// The display link's message: a blank there was, told once, and the link
/// stopped until the next is asked for.
///
/// The first that agrees with the two before it ([`Ticks`]), so the third at
/// the soonest: a link just started, or that missed some blanks, may tick off
/// the display's blanks, by up to half a period, once and at times for a few
/// ticks. Each time, not once, as a link moved to another display may be as
/// good as new. A link on GitHub's Macs was also seen on another grid for nine
/// periods and more, its ticks agreeing all the while, which nothing here
/// can tell.
extern "C" fn blanked(this: Id, _: Sel, link: Id) {
    let Some(inner) = inner(this) else { return };
    // SAFETY: the link AppKit hands its target, on the main thread; its
    // times are doubles, in seconds by the host's clock.
    let (timestamp, duration) = unsafe {
        (
            msg!(link, c"timestamp" => f64),
            msg!(link, c"duration" => f64),
        )
    };
    let mut ticks = inner.ticks.get();
    let tell = ticks.tell(timestamp, duration);
    inner.ticks.set(ticks);
    if !tell {
        return;
    }
    // SAFETY: as above.
    let (host_now, now) = unsafe {
        msg!(link, c"setPaused:", true; bool => ());
        (CACurrentMediaTime(), Instant::now())
    };
    if let Some(vblank) = Vblank::new(timestamp, duration, host_now, now) {
        let _ = inner.tx.send(Event::Vblank(vblank));
    }
}

extern "C" fn did_become_key(this: Id, _: Sel, _: Id) {
    if let Some(inner) = inner(this) {
        // SAFETY: a class's own message, with no argument.
        let now = unsafe { msg!(class(c"NSEvent"), c"modifierFlags" => u64) };
        View::focused(inner.view, now);
    }
}

extern "C" fn did_resign_key(this: Id, _: Sel, _: Id) {
    if let Some(inner) = inner(this) {
        View::unfocused(inner.view);
    }
}

extern "C" fn did_resize(this: Id, _: Sel, _: Id) {
    if let Some(inner) = inner(this) {
        if !inner.shared.minimized.load(Ordering::Acquire) {
            // SAFETY: a delegate message, on the main thread.
            unsafe { resized(inner) };
        }
    }
}

extern "C" fn did_miniaturize(this: Id, _: Sel, _: Id) {
    if let Some(inner) = inner(this) {
        inner.shared.minimized.store(true, Ordering::Release);
        let _ = inner.tx.send(Event::Minimized);
    }
}

extern "C" fn did_deminiaturize(this: Id, _: Sel, _: Id) {
    if let Some(inner) = inner(this) {
        inner.shared.minimized.store(false, Ordering::Release);
        let _ = inner.tx.send(Event::Restored);
        // SAFETY: a delegate message, on the main thread.
        unsafe { resized(inner) };
    }
}

extern "C" fn did_change_backing(this: Id, _: Sel, _: Id) {
    let Some(inner) = inner(this) else { return };
    // SAFETY: the window is live while its delegate is set, and this is the
    // main thread.
    let scale = unsafe { msg!(inner.window, c"backingScaleFactor" => f64) };
    let was = f64::from_bits(inner.shared.scale.swap(scale.to_bits(), Ordering::AcqRel));
    if scale != was {
        let _ = inner.tx.send(Event::ScaleChanged { scale });
        if !inner.shared.minimized.load(Ordering::Acquire) {
            // SAFETY: as above.
            unsafe { resized(inner) };
        }
    }
}

/// The application was asked to quit: each of this crate's windows is
/// asked to close, and the holder of each decides.
extern "C" fn should_terminate(_: Id, _: Sel, app: Id) -> u64 {
    /// `NSTerminateCancel`.
    const CANCEL: u64 = 0;
    let Some(ours) = delegate_class() else {
        return CANCEL;
    };
    // SAFETY: AppKit's and Foundation's messages, on the main thread, where
    // AppKit asks this.
    unsafe {
        let windows: Id = msg!(app, c"windows" => Id);
        let count = msg!(windows, c"count" => usize);
        for i in 0..count {
            let window: Id = msg!(windows, c"objectAtIndex:", i; usize => Id);
            let delegate: Id = msg!(window, c"delegate" => Id);
            if msg!(delegate, c"isKindOfClass:", ours; Id => bool) {
                should_close(delegate, std::ptr::null(), window);
            }
        }
    }
    CANCEL
}

extern "C" fn should_close(this: Id, _: Sel, _: Id) -> bool {
    if let Some(inner) = inner(this) {
        let _ = inner.tx.send(Event::CloseRequested);
    }
    // The holder decides, by dropping the Window.
    false
}

/// Lays the layer out at the content's size and `scale`, and keeps the
/// size in pixels; tells a [`Event::Resized`] if it changed.
///
/// # Safety
///
/// On the main thread, with the window live.
unsafe fn resized(inner: &Inner) {
    let scale = f64::from_bits(inner.shared.scale.load(Ordering::Acquire));
    // SAFETY: as the caller says.
    let size = unsafe { lay_out(inner, scale) };
    let was = inner
        .shared
        .size
        .swap(pack(size.0, size.1), Ordering::AcqRel);
    if unpack(was) != size {
        let _ = inner.tx.send(Event::Resized {
            width: size.0,
            height: size.1,
        });
    }
}

/// Sets the layer's frame, scale and drawable size from the view's bounds
/// and `scale`, the first time too, and gives the size in pixels.
///
/// # Safety
///
/// On the main thread, with the window live.
unsafe fn lay_out(inner: &Inner, scale: f64) -> (u32, u32) {
    // SAFETY: the view and the layer are the window's, on the main thread
    // as the caller says.
    unsafe {
        let bounds: CGRect = msg!(inner.view, c"bounds" => CGRect);
        let size = (
            pixels(bounds.size.width, scale),
            pixels(bounds.size.height, scale),
        );
        msg!(inner.layer, c"setFrame:", bounds; CGRect => ());
        msg!(inner.layer, c"setContentsScale:", scale; f64 => ());
        let drawable = CGSize {
            width: f64::from(size.0),
            height: f64::from(size.1),
        };
        msg!(inner.layer, c"setDrawableSize:", drawable; CGSize => ());
        if inner.shared.size.load(Ordering::Acquire) == 0 {
            inner
                .shared
                .size
                .store(pack(size.0, size.1), Ordering::Release);
        }
        size
    }
}

/// `object`'s retain released, if it is one.
///
/// # Safety
///
/// `object` is null or an object this crate holds a retain on.
unsafe fn release(object: Id) {
    if !object.is_null() {
        // SAFETY: as the caller says.
        unsafe { objc_release(object) };
    }
}

fn clamp(side: u32) -> u32 {
    side.clamp(1, MAX_SIDE)
}

/// Physical pixels as points at `scale`.
fn points(width: u32, height: u32, scale: f64) -> CGSize {
    let scale = if scale > 0.0 { scale } else { 1.0 };
    CGSize {
        width: f64::from(width) / scale,
        height: f64::from(height) / scale,
    }
}

/// Points as physical pixels at `scale`, to the nearest, at least one.
fn pixels(points: f64, scale: f64) -> u32 {
    let px = (points * scale).round();
    if px.is_finite() && px >= 1.0 {
        // Within u32: a side is at most MAX_SIDE asked, and AppKit gives
        // no more than a screen's worth of points beyond it.
        px.min(f64::from(u32::MAX)) as u32
    } else {
        1
    }
}

fn pack(width: u32, height: u32) -> u64 {
    u64::from(width) << 32 | u64::from(height)
}

fn unpack(size: u64) -> (u32, u32) {
    ((size >> 32) as u32, size as u32)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pixels_and_points_round_trip_at_each_scale() {
        for scale in [1.0, 2.0, 3.0] {
            let p = points(640, 400, scale);
            assert_eq!(
                (pixels(p.width, scale), pixels(p.height, scale)),
                (640, 400)
            );
        }
        assert_eq!(pixels(0.0, 2.0), 1);
        assert_eq!(pixels(f64::NAN, 2.0), 1);
        assert_eq!(
            points(10, 10, 0.0),
            CGSize {
                width: 10.0,
                height: 10.0
            }
        );
    }

    #[test]
    fn a_side_is_held_to_what_a_layer_draws() {
        assert_eq!(clamp(0), 1);
        assert_eq!(clamp(u32::MAX), MAX_SIDE);
        assert_eq!(unpack(pack(7, 9)), (7, 9));
    }

    #[test]
    fn a_tick_is_told_once_three_in_a_row_are_whole_periods_apart() {
        const P: f64 = 1.0 / 60.0;
        // Which of the ticks, in periods, is told first.
        let told = |at: &[f64]| {
            let mut ticks = Ticks::default();
            at.iter().position(|t| ticks.tell(1000.0 + t * P, P))
        };
        assert_eq!(told(&[0.0, 1.0, 2.0]), Some(2));
        // The first off, as a new link's is, then the second too.
        assert_eq!(told(&[0.5, 1.0, 2.0, 3.0]), Some(3));
        assert_eq!(told(&[0.3, 1.1, 2.0, 3.0, 4.0]), Some(4));
        // Two that are off and agree within 0.05, after some were missed: the second and
        // third here, and the fourth and fifth below. So far as GitHub's Macs
        // told them; those after are supposed.
        let held = [0.0, 3.25, 8.213, 13.074, 14.0, 15.0, 16.0];
        assert_eq!(told(&held), Some(6));
        let held = [0.0, 1.195, 7.969, 8.909, 9.909, 11.195, 12.195, 13.195];
        assert_eq!(told(&held), Some(7));
        // Each near the one before, and the third not near the first.
        assert_eq!(told(&[0.0, 1.03, 2.06, 3.06, 4.06]), Some(4));
        // Ticks missed between, and the same one twice.
        assert_eq!(told(&[0.0, 4.0, 6.0]), Some(2));
        assert_eq!(told(&[0.0, 0.0, 1.0, 1.0, 2.0, 3.0]), Some(5));
        // Long after, as of a window hidden between.
        assert_eq!(told(&[0.0, 1.0, 600.0, 601.0, 602.0]), Some(4));
        // On no grid, or of no period: told in the end.
        let uneven: Vec<f64> = (0..20).map(|i| f64::from(i) * 1.3).collect();
        assert_eq!(told(&uneven), Some(11));
        assert_eq!(told(&[f64::NAN; 20]), Some(11));
        let mut ticks = Ticks::default();
        assert_eq!((0..20).position(|_| ticks.tell(1000.0, 0.0)), Some(11));
        // Told, it starts over.
        let mut ticks = Ticks::default();
        let twice = [0.0, 1.0, 2.0, 3.0, 4.5, 5.5, 6.5].map(|t| ticks.tell(1000.0 + t * P, P));
        assert_eq!(twice, [false, false, true, false, false, false, true]);
    }

    #[test]
    fn a_blank_is_told_in_the_clock_an_instant_is() {
        let now = Instant::now();
        let told = Vblank::new(99.995, 1.0 / 120.0, 100.0, now).expect("a blank");
        assert!((told.hz - 120.0).abs() < 1e-9);
        let ago = (now - told.at).as_secs_f64();
        assert!((ago - 0.005).abs() < 1e-6, "{ago}");
        // The next, not yet there.
        let next = Vblank::new(100.004, 1.0 / 60.0, 100.0, now).expect("a blank");
        assert!(next.at > now);
        for duration in [0.0, -1.0, 1.0, 1e-6, f64::NAN, f64::INFINITY] {
            assert_eq!(Vblank::new(99.0, duration, 100.0, now), None, "{duration}");
        }
        for timestamp in [f64::NAN, f64::INFINITY, -1e300] {
            assert_eq!(
                Vblank::new(timestamp, 0.01, 100.0, now),
                None,
                "{timestamp}"
            );
        }
    }

    #[test]
    fn a_window_is_not_opened_off_the_main_thread() {
        // The test harness runs this on a thread of its own.
        let made = Window::open(Options {
            title: "off the main thread".into(),
            width: 64,
            height: 64,
            visible: false,
        });
        assert!(made.is_err());
    }
}
