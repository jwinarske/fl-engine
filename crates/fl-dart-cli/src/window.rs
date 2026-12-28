//! `--window`: the app's frames shown in a window of its own, on Windows
//! (#191) through fl-platform-win32's window, on macOS (#192) through
//! fl-platform-appkit's and on Linux (#200) through fl-platform-wayland's,
//! and fl-raster's window target.
//!
//! The window is opened before the app runs, at the view's size, and the
//! view is then what the system gave it: its client area, at its display's
//! scale unless one was given. It stays open until the process ends; the
//! raster thread draws to it until it is finished.
//!
//! What the window is told is read on a thread of its own. Its close ends
//! the run, as the app's leaving does; back from minimized, its last frame
//! is drawn again, as nothing of it is kept. While a run is attached the
//! loop is kept running, as a board's devices keep it, until the window is
//! closed or the run stopped.
//!
//! Without `--input` the mouse over the window is the app's: its moves,
//! buttons and wheels are made into pointer events by fl-input's
//! converters, as a board's mouse is, and delivered to the run. With a
//! script, the script is the input, and the window's mouse is not.
//!
//! So are its keys, on Windows, while it has the keyboard: resolved
//! against its layout by fl-platform-win32's keymap and told as the Linux
//! embedder tells them, through fl-input's key path, a board's. Text input
//! is offered those the framework did not handle, as there. A key down
//! when the window loses the keyboard is told up.
//!
//! So they are on macOS, with the trackpad's gestures ([`crate::
//! window_input`]). There a key the framework did not handle goes to the
//! system's text input, which has the input methods and the key bindings
//! ([`typing`]).
//!
//! And on Linux, by every seat's devices ([`crate::window_seat`]): the mouse
//! and its cursor, the touchpad, the touch screen, and the keys by the
//! compositor's keymap. Text input is offered the keys as on Windows, with
//! dead keys and compose sequences, and the compositor's input methods.
//!
//! AppKit's windows are the main thread's. So on macOS a command given
//! `--window` runs on a thread of its own, the app's UI thread with it, and
//! the main thread opens the window when the command asks and then has
//! AppKit deliver its events until the command ends ([`beside_main`]).

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::Receiver;
use std::sync::{Arc, Mutex, PoisonError};

#[cfg(windows)]
use fl_input::pointer::{button, At, Mouse, Scroll, Scrolling, TouchAction, Touches};
#[cfg(windows)]
use fl_input::xkb::{Keymap, Keys};
#[cfg(windows)]
use fl_input::{EventSink, PointerDeviceKind};
#[cfg(target_os = "macos")]
use fl_platform_appkit::{Event, Options, Vblank, Window};
#[cfg(target_os = "linux")]
use fl_platform_wayland::{Area, Event, Options, Role, Shell, Vblank, Window};
#[cfg(windows)]
use fl_platform_win32::{vblank, Button, Event, Locks, Options, Touch, Win32Keymap, Window};
use fl_raster::window::Handles;
#[cfg(any(windows, target_os = "linux"))]
use fl_raster::window::{RawDisplayHandle, RawWindowHandle};
#[cfg(target_os = "linux")]
use raw_window_handle::{WaylandDisplayHandle, WaylandWindowHandle};
#[cfg(windows)]
use raw_window_handle::{Win32WindowHandle, WindowsDisplayHandle};

/// The run attached to the window.
struct Run {
    /// What the window's close ends.
    wake: fl_shell::Wake,
    /// What the window's mouse is delivered through, which keeps the loop
    /// running: none with a script, which is the input then.
    input: Option<fl_shell::Input>,
    /// Which run it is: the mouse is told to each from its start.
    id: u64,
}

type Attached = Arc<Mutex<Option<Run>>>;

/// The window has been closed: a run attached after it, the app still
/// loading when it was or an `app-cycle`'s next, ends at once.
static CLOSED: AtomicBool = AtomicBool::new(false);

/// The window is minimized, or its compositor draws none of it: a run
/// attached meanwhile is told, as one attached before was.
static HIDDEN: AtomicBool = AtomicBool::new(false);

/// The window went with its compositor, not by a user's close.
#[cfg(target_os = "linux")]
static LOST: AtomicBool = AtomicBool::new(false);

/// Whether the window was lost with its compositor: the run failed, and may
/// be started again once there is one.
#[cfg(target_os = "linux")]
pub(crate) fn lost() -> bool {
    LOST.load(Ordering::Acquire)
}

/// The view as the window makes it: its client area, and its display's
/// scale unless one was given.
type View = Arc<Mutex<fl_shell::ViewConfig>>;

/// The window, and the run it is attached to.
struct Shown {
    /// Never dropped: the raster thread draws to it until it is finished,
    /// which is after the run, and the process ends after that. On macOS
    /// the main thread keeps it.
    #[cfg(any(windows, target_os = "linux"))]
    #[cfg_attr(windows, allow(dead_code))]
    window: Window,
    /// The view's scale, if it was given.
    #[cfg(target_os = "linux")]
    dpr: Option<f64>,
    attached: Attached,
    view: View,
    /// Frames are begun at the display's blanks: [`pace`] tells them, or on
    /// macOS the window does.
    paced: bool,
}

static SHOWN: Mutex<Option<Shown>> = Mutex::new(None);

/// A window as it was opened: what the threads that are not its own need.
struct Opened {
    size: (u32, u32),
    scale: f64,
    handles: Handles,
    events: Receiver<Event>,
    /// The display's rate, if the system says one.
    hz: Option<f64>,
    #[cfg(target_os = "macos")]
    layout: Option<fl_platform_appkit::Layout>,
    #[cfg(target_os = "macos")]
    typing: Option<fl_platform_appkit::Typing>,
    #[cfg(target_os = "macos")]
    cursor: Option<fl_platform_appkit::Cursor>,
    #[cfg(windows)]
    typing: Option<fl_platform_win32::Typing>,
    #[cfg(windows)]
    cursor: Option<fl_platform_win32::Cursor>,
    #[cfg(target_os = "linux")]
    cursor: Option<fl_platform_wayland::Cursor>,
    #[cfg(target_os = "linux")]
    clipboard: fl_platform_wayland::Clipboard,
    #[cfg(any(windows, target_os = "linux"))]
    window: Window,
}

/// How a Wayland compositor is to show the window: the command line's.
#[cfg(target_os = "linux")]
#[derive(Debug, Default)]
pub(crate) struct How {
    pub(crate) fullscreen: bool,
    shell: Shell,
    role: Option<Role>,
    ivi_id: Option<u32>,
    activation_area: Option<Area>,
    output: Option<String>,
    app_id: Option<String>,
}

#[cfg(target_os = "linux")]
impl How {
    /// The option `name` given as `said`, or `None` if it is none of its.
    pub(crate) fn take(&mut self, name: &str, said: &str) -> Option<()> {
        match name {
            "--shell" => self.shell = said.parse().ok()?,
            "--shell-role" => self.role = Some(said.parse().ok()?),
            "--ivi-surface" => self.ivi_id = Some(said.parse().ok()?),
            "--activation-area" => {
                let (at, size) = said.rsplit_once(',')?;
                let (x, y) = at.split_once(',')?;
                let (width, height) = size.split_once('x')?;
                let side = |said: &str| said.parse().ok().filter(|s: &i32| *s > 0);
                let from = |said: &str| said.parse().ok().filter(|s: &i32| *s >= 0);
                self.activation_area = Some(Area {
                    x: from(x)?,
                    y: from(y)?,
                    width: side(width)?,
                    height: side(height)?,
                });
            }
            "--output" => self.output = Some(said.to_owned()).filter(|s| !s.is_empty()),
            "--app-id" => self.app_id = Some(said.to_owned()).filter(|s| !s.is_empty()),
            _ => return None,
        }
        Some(())
    }
}

/// Opens the window, which says when its display's blanks are in any case.
#[cfg(target_os = "linux")]
fn open_window(options: Options, _paced: bool) -> Result<Opened, String> {
    let mut window = Window::open(options).map_err(|e| e.to_string())?;
    let state = window.state();
    // SAFETY: the handles are the window's, which is kept open until the
    // process ends, and so outlives the raster thread.
    let handles = unsafe {
        Handles::new(
            RawDisplayHandle::Wayland(WaylandDisplayHandle::new(window.display())),
            RawWindowHandle::Wayland(WaylandWindowHandle::new(window.surface())),
            move || (!state.minimized()).then(|| state.size()),
        )
    }
    .when_shown(window.drawn());
    Ok(Opened {
        size: window.size(),
        scale: window.scale(),
        handles,
        events: window.take_events(),
        hz: window.refresh_rate(),
        cursor: Some(window.cursor()),
        clipboard: window.clipboard(),
        window,
    })
}

/// Opens the window. Whether its run is paced is the main thread's to know
/// on macOS, where that thread asks for the display's blanks.
#[cfg(windows)]
fn open_window(options: Options, _paced: bool) -> Result<Opened, String> {
    let mut window = Window::open(options).map_err(|e| e.to_string())?;
    let mut handle = Win32WindowHandle::new(
        std::num::NonZeroIsize::new(window.hwnd()).ok_or("the window has no handle")?,
    );
    handle.hinstance = std::num::NonZeroIsize::new(window.hinstance());
    let state = window.state();
    // Opened minimized, as a shortcut may ask: no event says so, the
    // window having had none to send it to when it was shown.
    HIDDEN.store(state.minimized(), Ordering::Release);
    // SAFETY: the handles are the window's, which is kept open until the
    // process ends, and so outlives the raster thread.
    let handles = unsafe {
        Handles::new(
            RawDisplayHandle::Windows(WindowsDisplayHandle::new()),
            RawWindowHandle::Win32(handle),
            move || (!state.minimized()).then(|| state.size()),
        )
    };
    Ok(Opened {
        size: window.size(),
        scale: window.scale(),
        handles,
        events: window.take_events(),
        hz: vblank().map(|vblank| vblank.hz),
        typing: Some(window.typing()),
        cursor: Some(window.cursor()),
        window,
    })
}

/// What the command asks of the main thread: a window, and where to say
/// what came of it.
#[cfg(target_os = "macos")]
struct Ask {
    options: Options,
    /// Whether the window is to say when its display's blanks are.
    paced: bool,
    reply: std::sync::mpsc::Sender<Result<Opened, String>>,
}

/// How the command asks, while [`beside_main`] runs it.
#[cfg(target_os = "macos")]
static MAIN: Mutex<Option<std::sync::mpsc::Sender<Ask>>> = Mutex::new(None);

/// The last blank the window told, for a run attached after it.
#[cfg(any(target_os = "macos", target_os = "linux"))]
static BLANK: Mutex<Option<Vblank>> = Mutex::new(None);

/// A blank of the window's display and its rate, or `None` before it has
/// told one.
#[cfg(any(target_os = "macos", target_os = "linux"))]
fn vblank() -> Option<Vblank> {
    *lock(&BLANK)
}

#[cfg(target_os = "macos")]
fn open_window(options: Options, paced: bool) -> Result<Opened, String> {
    let (reply, opened) = std::sync::mpsc::channel();
    lock(&MAIN)
        .as_ref()
        .and_then(|main| {
            main.send(Ask {
                options,
                paced,
                reply,
            })
            .ok()
        })
        .ok_or("the main thread is not there to open it")?;
    opened
        .recv()
        .map_err(|_| "the main thread did not open it")?
}

/// The window's text input, until a run takes it ([`typing`]).
#[cfg(target_os = "macos")]
static TYPING: Mutex<Option<fl_platform_appkit::Typing>> = Mutex::new(None);
#[cfg(windows)]
static TYPING: Mutex<Option<fl_platform_win32::Typing>> = Mutex::new(None);

/// The mouse's cursor over the window, for each run's engine.
#[cfg(target_os = "macos")]
static CURSOR: Mutex<Option<fl_platform_appkit::Cursor>> = Mutex::new(None);
#[cfg(windows)]
static CURSOR: Mutex<Option<fl_platform_win32::Cursor>> = Mutex::new(None);
#[cfg(target_os = "linux")]
static CURSOR: Mutex<Option<fl_platform_wayland::Cursor>> = Mutex::new(None);

/// The window's input methods and on-screen keyboards, with `keys` for the
/// keys they do not take.
#[cfg(target_os = "linux")]
pub(crate) fn typing(
    keys: Box<dyn fl_input::text::InputMethod>,
) -> Box<dyn fl_input::text::InputMethod> {
    let shown = lock(&SHOWN);
    let Some(shown) = shown.as_ref() else {
        return keys;
    };
    let typing = shown.window.typing(keys);
    Box::new(match shown.dpr {
        Some(dpr) => typing.at_scale(dpr),
        None => typing,
    })
}

/// The clipboard of the window's seats, for each run's engine.
#[cfg(target_os = "linux")]
static CLIPBOARD: Mutex<Option<fl_platform_wayland::Clipboard>> = Mutex::new(None);

#[cfg(target_os = "linux")]
pub(crate) fn clipboard() -> Option<fl_platform_wayland::Clipboard> {
    lock(&CLIPBOARD).clone()
}

pub(crate) fn cursor() -> Option<Box<dyn fl_input::MouseCursor>> {
    Some(Box::new(lock(&CURSOR).clone()?))
}

/// What tells the window a frame has been shown in it, for its resizes to
/// be held until one of the new size is.
#[cfg(windows)]
static PRESENTED: Mutex<Option<fl_platform_win32::Shown>> = Mutex::new(None);

/// What the raster thread is to call once a frame `width` by `height`
/// physical pixels, the size it was laid out at, has been shown in the
/// window: the window's resize to that size, if one is held, is let go.
#[cfg(windows)]
pub(crate) fn then_shown(width: f64, height: f64) -> Option<fl_raster::Then> {
    let shown = lock(&PRESENTED).clone()?;
    // Laid out at the view's size, which is the window's whole pixels.
    let (width, height) = (width.round() as u32, height.round() as u32);
    Some(Box::new(move || shown.frame(width, height)))
}

/// The window's text input, for the engine, which keeps it from run to run:
/// given once.
#[cfg(target_os = "macos")]
pub(crate) fn typing() -> Option<fl_platform_appkit::Typing> {
    lock(&TYPING).take()
}
#[cfg(windows)]
pub(crate) fn typing() -> Option<fl_platform_win32::Typing> {
    lock(&TYPING).take()
}

/// Runs `command` on a thread of its own, and on this one, the main, opens
/// the window it asks for and has AppKit deliver what the window is told,
/// until the command ends. What it returned, or `failed` if it panicked,
/// which has been said.
#[cfg(target_os = "macos")]
pub(crate) fn beside_main(command: fn() -> u8, failed: u8) -> u8 {
    use std::time::{Duration, Instant};

    /// The command has ended.
    static ENDED: AtomicBool = AtomicBool::new(false);
    /// A window is open, and the main thread in AppKit.
    static OPEN: AtomicBool = AtomicBool::new(false);
    /// Says so as the command's thread ends, by a panic too.
    struct Ending;
    impl Drop for Ending {
        fn drop(&mut self) {
            lock(&MAIN).take();
            ENDED.store(true, Ordering::Release);
            if OPEN.load(Ordering::Acquire) {
                fl_platform_appkit::wake();
            }
        }
    }
    /// The stack macOS gives a main thread, which the command is written to
    /// have; another thread's is half a megabyte to two.
    const STACK: usize = 8 << 20;

    let (main, asked) = std::sync::mpsc::channel::<Ask>();
    *lock(&MAIN) = Some(main);
    let spawned = std::thread::Builder::new()
        .name("fl-dart".into())
        .stack_size(STACK)
        .spawn(move || {
            let _ending = Ending;
            command()
        });
    let thread = match spawned {
        Ok(thread) => thread,
        Err(e) => {
            eprintln!("fl-dart: --window: {e}");
            return failed;
        }
    };
    // Ends with the command, if it never asks.
    while let Ok(Ask {
        options,
        paced,
        reply,
    }) = asked.recv()
    {
        // A bundle's app is given no size: the view's is then in points, as
        // a stock app's window's is, and the same on any display.
        let options = if crate::app_bundle::opened().is_some() {
            let scale = fl_platform_appkit::main_scale();
            Options {
                width: (f64::from(options.width) * scale).round() as u32,
                height: (f64::from(options.height) * scale).round() as u32,
                ..options
            }
        } else {
            options
        };
        let mut window = match Window::open(options) {
            Ok(window) => window,
            Err(e) => {
                let _ = reply.send(Err(e.to_string()));
                continue;
            }
        };
        let state = window.state();
        // SAFETY: the layer is the window's, which is kept until the process
        // ends, below, and so outlives the raster thread.
        let handles = unsafe {
            Handles::metal_layer(window.layer(), move || {
                (!state.minimized()).then(|| state.size())
            })
        };
        let opened = Opened {
            size: window.size(),
            scale: window.scale(),
            handles,
            events: window.take_events(),
            hz: window.refresh_rate(),
            layout: window.layout(),
            typing: window.typing(),
            cursor: window.cursor(),
        };
        OPEN.store(true, Ordering::Release);
        let _ = reply.send(Ok(opened));
        // Waits for events, the command's end among them. The time is the
        // next ask's, and with none to make only so that the wait has one.
        let mut asked_at = None::<Instant>;
        while !ENDED.load(Ordering::Acquire) {
            let wait = if paced {
                let since = asked_at.map_or(PACE_EVERY, |at| at.elapsed());
                if since >= PACE_EVERY {
                    window.ask_vblank();
                    asked_at = Some(Instant::now());
                    PACE_EVERY
                } else {
                    PACE_EVERY - since
                }
            } else {
                Duration::from_secs(3600)
            };
            fl_platform_appkit::pump_events(wait);
        }
        // Never dropped, as on Windows.
        std::mem::forget(window);
        break;
    }
    thread.join().unwrap_or(failed)
}

/// Opens the window and a raster thread drawing to it, and makes `view`
/// the window's: its size, its scale unless `dpr_given`, and its display's
/// rate unless `hz_given`. What it is, for the run's last line.
pub(crate) fn open(
    app_path: &str,
    view: &mut fl_shell::ViewConfig,
    dpr_given: bool,
    hz_given: bool,
    #[cfg(target_os = "linux")] how: &How,
    #[cfg(windows)] fullscreen: bool,
) -> Result<(Arc<fl_raster::RasterThread>, String), String> {
    let name = std::path::Path::new(app_path)
        .file_name()
        .map_or_else(|| app_path.into(), |n| n.to_string_lossy());
    let title = format!("{name} - fl-dart");
    #[cfg(target_os = "macos")]
    let title = if crate::app_bundle::opened().is_some() {
        name.trim_end_matches(".app").to_owned()
    } else {
        title
    };
    let options = Options {
        title,
        width: view.width.round() as u32,
        height: view.height.round() as u32,
        #[cfg(not(target_os = "linux"))]
        visible: true,
        #[cfg(windows)]
        fullscreen,
        #[cfg(target_os = "linux")]
        app_id: how.app_id.clone().unwrap_or_else(|| "fl-dart".into()),
        #[cfg(target_os = "linux")]
        shell: how.shell,
        #[cfg(target_os = "linux")]
        role: how.role,
        #[cfg(target_os = "linux")]
        ivi_id: how.ivi_id,
        #[cfg(target_os = "linux")]
        activation_area: how.activation_area,
        #[cfg(target_os = "linux")]
        output: how.output.clone(),
        #[cfg(target_os = "linux")]
        fullscreen: how.fullscreen,
    };
    let opened = open_window(options, !hz_given)?;
    let (width, height) = opened.size;
    view.width = f64::from(width);
    view.height = f64::from(height);
    if !dpr_given {
        view.device_pixel_ratio = opened.scale;
    }
    // The display's rate, which frames are begun at, unless `--hz` said.
    if let (false, Some(hz)) = (hz_given, opened.hz) {
        view.refresh_rate = hz;
    }
    // What this app needed of the device's memory in a run before, kept
    // beside the pipelines and by the app's file, as a display's.
    let memory = fl_raster::memory::default_path().map(|path| fl_raster::memory::Kept {
        path,
        key: fl_raster::memory::key(std::path::Path::new(app_path)),
    });
    let raster = fl_raster::RasterThread::spawn_window(
        opened.handles,
        width,
        height,
        fl_raster::compiled::default_path(),
        memory,
    )
    .map_err(|e| e.to_string())?;
    let attached: Attached = Arc::default();
    let shared: View = Arc::new(Mutex::new(*view));
    watch(
        opened.events,
        Arc::clone(&attached),
        raster.redrawer(),
        Arc::clone(&shared),
        dpr_given,
        #[cfg(target_os = "macos")]
        opened.layout,
    )?;
    // An app laid out at `--dpr`'s scale says where its caret is at that
    // scale, not the display's.
    #[cfg(windows)]
    let typing = opened.typing.map(|typing| {
        if dpr_given {
            typing.at_scale(view.device_pixel_ratio)
        } else {
            typing
        }
    });
    #[cfg(target_os = "macos")]
    let typing = opened.typing;
    #[cfg(not(target_os = "linux"))]
    {
        *lock(&TYPING) = typing;
    }
    *lock(&CURSOR) = opened.cursor;
    #[cfg(target_os = "linux")]
    {
        *lock(&CLIPBOARD) = Some(opened.clipboard);
    }
    // While a run is attached, each resize is held until a frame of its
    // size is shown; one that none comes for in time has the last drawn at
    // it, as with no run.
    #[cfg(windows)]
    {
        *lock(&PRESENTED) = Some(opened.window.shown(raster.redrawer()));
    }
    #[cfg(windows)]
    if !hz_given {
        pace(Arc::clone(&attached), Arc::clone(&shared))?;
    }
    *lock(&SHOWN) = Some(Shown {
        #[cfg(any(windows, target_os = "linux"))]
        window: opened.window,
        #[cfg(target_os = "linux")]
        dpr: dpr_given.then_some(view.device_pixel_ratio),
        attached,
        view: shared,
        paced: !hz_given,
    });
    let what = format!(
        "{width}x{height}@{}",
        (view.device_pixel_ratio * 100.0).round() / 100.0
    );
    Ok((Arc::new(raster), what))
}

/// Tells the window's close to `wake`'s loop, or ends it now if the window
/// was closed before. With `hold` the loop runs until the window is closed,
/// as a user's input may come at any time; without, a script being the
/// input, it ends when the app and the script have. `started` is the view
/// the run was started with: the window's size and scale now, if they have
/// changed since, are told to it, and each change from now on.
pub(crate) fn attach(wake: &fl_shell::Wake, hold: bool, started: &fl_shell::ViewConfig) {
    static RUNS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    if let Some(shown) = lock(&SHOWN).as_ref() {
        let mut attached = lock(&shown.attached);
        *attached = Some(Run {
            wake: wake.clone(),
            input: hold.then(|| wake.input()),
            id: RUNS.fetch_add(1, Ordering::Relaxed),
        });
        // Its frames come at each size the window is resized to.
        #[cfg(windows)]
        if let Some(presented) = lock(&PRESENTED).as_ref() {
            presented.hold(true);
        }
        // Read under the lock a change is told under, as the close is.
        let now = *lock(&shown.view);
        if now != *started {
            wake.set_view(now);
        }
        // Its frames at the display's blanks from the first, unless a rate
        // was given: the view's is the display's then ([`open`]).
        if shown.paced {
            if let Some(vblank) = vblank() {
                wake.vsync(vblank.at, vblank.period);
            }
        }
        // A run starts as resumed: one begun with the window minimized is
        // told it is not, and when the window is back.
        if HIDDEN.load(Ordering::Acquire) {
            wake.lifecycle(fl_shell::Lifecycle::Hidden);
        }
        // Read under the lock the close is told under: one or the other
        // sees it.
        if CLOSED.load(Ordering::Acquire) {
            wake.request_exit();
        }
    }
}

/// The run's loop has ended: the window's close is told to none.
pub(crate) fn detach() {
    if let Some(shown) = lock(&SHOWN).as_ref() {
        let mut attached = lock(&shown.attached);
        // No frame comes now but the last drawn again.
        #[cfg(windows)]
        if let Some(presented) = lock(&PRESENTED).as_ref() {
            presented.hold(false);
        }
        attached.take();
    }
}

/// How often the display's blanks are asked for: their rate is exact, and
/// a loop extrapolates from the last, so this is for a drift, a rate that
/// changes, or a compositor gone idle and back. On Windows a quarter of a
/// second: a laptop's panel can change its rate as what it shows changes
/// (dynamic refresh rate), and asking costs under a microsecond (#340).
#[cfg(windows)]
const PACE_EVERY: std::time::Duration = std::time::Duration::from_millis(250);
#[cfg(target_os = "macos")]
const PACE_EVERY: std::time::Duration = std::time::Duration::from_secs(1);

/// The attached run's frames begun at the display's blanks, as a KMS
/// display's flips begin them ([`fl_shell::Wake::vsync`]): the
/// compositor's, told every [`PACE_EVERY`], on a thread that ends with the
/// process. A run is told first as it is attached ([`attach`]). The view
/// is told the rate too once it has moved, as a panel's dynamic refresh
/// rate moves it. Both are the primary display's, as the compositor gives
/// them ([`vblank`]), as the rate the view opened with is.
#[cfg(windows)]
fn pace(attached: Attached, view: View) -> Result<(), String> {
    std::thread::Builder::new()
        .name("fl-window-vsync".into())
        .spawn(move || {
            // A new rate seen at the last ask: told once the next agrees, so
            // that a panel moving back and forth between two rates is not
            // told each move.
            let mut seen = None::<f64>;
            loop {
                std::thread::sleep(PACE_EVERY);
                if let Some(vblank) = vblank() {
                    // Under the lock a run is attached under, as a resize is.
                    let attached = lock(&attached);
                    let mut now = lock(&view);
                    // A change of rate is a change of the display's metrics,
                    // and the framework builds a frame for one, as for a
                    // resize: none while the window is minimized, which is told
                    // after it is back.
                    let other = (now.refresh_rate - vblank.hz).abs() > 0.5;
                    let held = seen.is_some_and(|hz| (hz - vblank.hz).abs() <= 0.5);
                    seen = other.then_some(vblank.hz);
                    let moved = other && held && !HIDDEN.load(Ordering::Acquire);
                    if moved {
                        now.refresh_rate = vblank.hz;
                    }
                    if let Some(run) = attached.as_ref() {
                        run.wake.vsync(vblank.at, vblank.period);
                        if moved {
                            run.wake.set_view(*now);
                        }
                    }
                }
            }
        })
        .map(drop)
        .map_err(|e| e.to_string())
}

/// The window has been closed: the run attached ends, and any after it.
fn close(attached: &Attached) {
    let attached = lock(attached);
    CLOSED.store(true, Ordering::Release);
    // The loop, or the run's last frames after it, may be waiting for a
    // slow device or for a pipeline being built, as for an interrupt. Left
    // so: a run after this one ends at once too.
    fl_ui::gpu::end_soon(true);
    if let Some(run) = attached.as_ref() {
        run.wake.request_exit();
    }
}

/// The window's events, on a thread that ends with the window. `view` is
/// kept the window's, its scale too unless `dpr_given`; a wheel's notch
/// scrolls so many logical pixels at its scale.
fn watch(
    events: Receiver<Event>,
    attached: Attached,
    redraw: impl Fn() + Send + 'static,
    view: View,
    dpr_given: bool,
    #[cfg(target_os = "macos")] layout: Option<fl_platform_appkit::Layout>,
) -> Result<(), String> {
    #[cfg(windows)]
    let scale = lock(&view).device_pixel_ratio;
    std::thread::Builder::new()
        .name("fl-window-events".into())
        .spawn(move || {
            #[cfg(windows)]
            let mut pointer = Pointer::new(scale);
            #[cfg(windows)]
            let mut keyboard = Keyboard::new();
            #[cfg(target_os = "macos")]
            let mut input = crate::window_input::Input::new(layout);
            #[cfg(target_os = "linux")]
            let mut input = crate::window_seat::Input::default();
            for event in events {
                match event {
                    // Lost, it is closed, and the run has failed.
                    #[cfg(target_os = "linux")]
                    Event::Lost => {
                        LOST.store(true, Ordering::Release);
                        close(&attached);
                    }
                    Event::CloseRequested => close(&attached),
                    #[cfg(windows)]
                    Event::MouseMoved { .. }
                    | Event::MouseButton { .. }
                    | Event::MouseLeft
                    | Event::Wheel { .. }
                    | Event::Touch { .. }
                    | Event::Pen(_)
                    | Event::PenLeft => {
                        if let Some(Run {
                            input: Some(input),
                            id,
                            ..
                        }) = lock(&attached).as_ref()
                        {
                            pointer.deliver(*id, &event, input);
                        }
                    }
                    #[cfg(windows)]
                    Event::Key { .. }
                    | Event::Focused { .. }
                    | Event::FocusLost
                    | Event::LayoutChanged { .. } => {
                        let attached = lock(&attached);
                        let to = attached
                            .as_ref()
                            .and_then(|run| Some((run.id, run.input.as_ref()?)));
                        keyboard
                            .handle(&event, to.map(|(id, input)| (id, input as &dyn EventSink)));
                    }
                    Event::Text(events) => {
                        if let Some(Run {
                            wake,
                            input: Some(_),
                            ..
                        }) = lock(&attached).as_ref()
                        {
                            wake.text_events(&events);
                        }
                    }
                    #[cfg(target_os = "macos")]
                    Event::MouseMoved { .. }
                    | Event::MouseButton { .. }
                    | Event::MouseLeft
                    | Event::Scroll { .. }
                    | Event::Gesture { .. }
                    | Event::Key(_)
                    | Event::Focused { .. }
                    | Event::FocusLost
                    | Event::LayoutChanged(_) => {
                        let attached = lock(&attached);
                        let scale = lock(&view).device_pixel_ratio;
                        let to = attached.as_ref().and_then(|run| {
                            Some((run.id, run.input.as_ref()? as &dyn fl_input::EventSink))
                        });
                        input.handle(&event, scale, to);
                    }
                    #[cfg(target_os = "linux")]
                    Event::MouseMoved { .. }
                    | Event::MouseButton { .. }
                    | Event::MouseLeft
                    | Event::Scroll { .. }
                    | Event::ScrollEnded { .. }
                    | Event::Pinch { .. }
                    | Event::Touch { .. }
                    | Event::Key(_)
                    | Event::Modifiers { .. }
                    | Event::LayoutChanged(_) => {
                        let attached = lock(&attached);
                        let scale = lock(&view).device_pixel_ratio;
                        let to = attached.as_ref().and_then(|run| {
                            Some((run.id, run.input.as_ref()? as &dyn fl_input::EventSink))
                        });
                        input.handle(&event, scale, to);
                    }
                    // The view is the window's: the run is told, and lays out
                    // a frame at it. Meanwhile the last is drawn again, at
                    // the window's top left: nothing of it is kept by a
                    // window, and the raster thread's texture and swapchain
                    // are made again at the window's size as it is drawn.
                    //
                    // On Windows the window is held at the size it was
                    // until a frame of the new one is shown, for a tenth of
                    // a second at most: the last is drawn again only with
                    // no run to lay one out, as drawn now it would be shown
                    // cut off or over black while the window is held.
                    Event::Resized { width, height } => {
                        let attached = lock(&attached);
                        let mut now = lock(&view);
                        now.width = f64::from(width);
                        now.height = f64::from(height);
                        let running = attached.as_ref().map(|run| run.wake.set_view(*now));
                        drop((now, attached));
                        if !cfg!(windows) || running.is_none() {
                            redraw();
                        }
                    }
                    // Followed by the window's resizing, as the system
                    // suggests: the run is told both at once.
                    // A run lays out a frame at the new scale, which the
                    // resize after this is held for.
                    #[cfg(windows)]
                    Event::ScaleChanged { dpi } => {
                        let attached = lock(&attached);
                        if !dpr_given {
                            let mut now = lock(&view);
                            now.device_pixel_ratio = f64::from(dpi) / 96.0;
                            pointer.scale = now.device_pixel_ratio;
                            if let Some(run) = attached.as_ref() {
                                run.wake.set_view(*now);
                            }
                        }
                        let running = attached.is_some();
                        drop(attached);
                        if !running {
                            redraw();
                        }
                    }
                    #[cfg(not(windows))]
                    Event::ScaleChanged { scale } => {
                        if !dpr_given {
                            let attached = lock(&attached);
                            let mut now = lock(&view);
                            now.device_pixel_ratio = scale;
                            if let Some(run) = attached.as_ref() {
                                run.wake.set_view(*now);
                            }
                        }
                        redraw();
                    }
                    // Told to the run as a KMS display's flips are. The view
                    // is told the rate too once the window is on a display
                    // of another; what the system rounds is the same one.
                    #[cfg(not(windows))]
                    Event::Vblank(vblank) => {
                        let attached = lock(&attached);
                        *lock(&BLANK) = Some(vblank);
                        let mut now = lock(&view);
                        let moved = (now.refresh_rate - vblank.hz).abs() > 0.5;
                        if moved {
                            now.refresh_rate = vblank.hz;
                        }
                        if let Some(run) = attached.as_ref() {
                            run.wake.vsync(vblank.at, vblank.period);
                            if moved {
                                run.wake.set_view(*now);
                            }
                        }
                    }
                    // Nobody sees it: the framework is told, and schedules
                    // no frame until it is back. Under the lock a run is
                    // attached under, which is told what this left.
                    Event::Minimized => {
                        let attached = lock(&attached);
                        HIDDEN.store(true, Ordering::Release);
                        if let Some(run) = attached.as_ref() {
                            run.wake.lifecycle(fl_shell::Lifecycle::Hidden);
                        }
                    }
                    // Nothing of the last frame is kept by a window.
                    Event::Restored => {
                        let attached = lock(&attached);
                        HIDDEN.store(false, Ordering::Release);
                        if let Some(run) = attached.as_ref() {
                            run.wake.lifecycle(fl_shell::Lifecycle::Resumed);
                        }
                        drop(attached);
                        redraw();
                    }
                }
            }
        })
        .map(drop)
        .map_err(|e| format!("the window's events: {e}"))
}

/// The window's mouse, made into pointer events for a run.
#[cfg(windows)]
/// The window's keys, as the framework is told them: its layout as a
/// keymap, which follows every key, and the key path of the run they are
/// told to.
struct Keyboard {
    /// The run `keys` is of: a run's framework has been told of no key.
    run: Option<u64>,
    keymap: Win32Keymap,
    keys: Keys,
}

#[cfg(windows)]
impl Keyboard {
    fn new() -> Keyboard {
        Keyboard {
            run: None,
            keymap: Win32Keymap::new(0, Locks::default()),
            keys: Keys::new(),
        }
    }

    /// What `event` is, to run `id` through its sink if one is attached.
    fn handle(&mut self, event: &Event, to: Option<(u64, &dyn EventSink)>) {
        if let Some((id, _)) = to {
            if self.run != Some(id) {
                self.run = Some(id);
                self.keys = Keys::new();
            }
        }
        let sink = to.map(|(_, sink)| sink);
        match *event {
            Event::Key {
                keycode,
                pressed,
                modifiers,
                locks,
            } => {
                for released in self.keymap.released(modifiers, keycode) {
                    self.key(released, false, sink);
                }
                self.key(keycode, pressed, sink);
                // Windows' own, which the keymap's could part from.
                self.keymap.set_locks(locks);
            }
            Event::Focused { layout, locks } => {
                self.keymap.set_layout(layout);
                self.keys.keymap_changed();
                self.keymap.focused(locks);
                // The locks as they now are, which the framework was told
                // otherwise if they changed while the window had not the
                // keyboard.
                if let Some(sink) = sink {
                    if let Some(sync) = self.keys.sync_modifiers(self.keymap.state(), sink.now()) {
                        sink.key_event(sync);
                    }
                }
            }
            Event::FocusLost => {
                for keycode in self.keymap.held().into_iter().rev() {
                    self.key(keycode, false, sink);
                }
            }
            Event::LayoutChanged { layout } => {
                self.keymap.set_layout(layout);
                self.keys.keymap_changed();
            }
            _ => {}
        }
    }

    /// One key: the keymap follows it, and the run is told it.
    fn key(&mut self, keycode: u16, pressed: bool, sink: Option<&dyn EventSink>) {
        let time = sink.map_or(std::time::Duration::ZERO, |s| s.now());
        let key = self.keymap.key(time, keycode, pressed);
        if let Some(sink) = sink {
            let keymap = &self.keymap;
            let event = self.keys.handle(&key, |c, g, l| keymap.lookup(c, g, l));
            sink.key_event(event);
        }
    }
}

#[cfg(windows)]
struct Pointer {
    /// The run the converters' state is of: a run's framework is told the
    /// mouse is there before it is told anything it did.
    run: Option<u64>,
    mouse: Mouse,
    scrolling: Scrolling,
    /// The mouse's buttons held, as GDK numbers them: what is let go if the
    /// pen comes during a drag.
    mouse_held: Vec<u32>,
    /// A touch screen's fingers, each a pointer of its own, and the
    /// system's ids of those down: a finger's message after it is up or
    /// canceled, as the system can send, is not told again.
    touches: Touches,
    fingers: Vec<u32>,
    /// The pen, a stylus to the framework, and what it last was while it
    /// had the device; and whether it is in range at all, having it or not.
    pen: Mouse,
    pen_was: Option<fl_platform_win32::Pen>,
    pen_near: bool,
    scale: f64,
    /// Where the mouse last was.
    last: (f64, f64),
    out: Vec<fl_input::PointerEvent>,
}

#[cfg(windows)]
impl Pointer {
    fn new(scale: f64) -> Pointer {
        Pointer {
            run: None,
            mouse: Mouse::new(0),
            scrolling: Scrolling::new(0),
            mouse_held: Vec::new(),
            touches: Touches::new(0),
            fingers: Vec::new(),
            pen: Mouse::new(0),
            pen_was: None,
            pen_near: false,
            scale,
            last: (0.0, 0.0),
            out: Vec::new(),
        }
    }

    /// Delivers what `event` is to run `id` through `sink`, as one packet.
    fn deliver(&mut self, id: u64, event: &Event, sink: &dyn EventSink) {
        if self.run != Some(id) {
            self.run = Some(id);
            self.mouse = Mouse::new(0);
            self.scrolling = Scrolling::new(0);
            self.mouse_held.clear();
            self.touches = Touches::new(0);
            self.fingers.clear();
            self.pen = Mouse::new(0);
            self.pen_was = None;
            self.pen_near = false;
        }
        let time = sink.now();
        self.out.clear();
        match *event {
            Event::MouseMoved { x, y } => {
                // The mouse and the pen are one device: the mouse moving
                // takes it from the pen.
                self.pen_left(time);
                let (x, y) = (f64::from(x), f64::from(y));
                self.last = (x, y);
                self.scrolling.set_last_mouse_position(x, y);
                self.mouse.motion(&At::mouse(time, x, y), &mut self.out);
            }
            Event::MouseButton {
                button: which,
                pressed,
                x,
                y,
            } => {
                let at = At::mouse(time, f64::from(x), f64::from(y));
                self.last = (at.x, at.y);
                let which = match which {
                    Button::Left => button::PRIMARY,
                    Button::Right => button::SECONDARY,
                    Button::Middle => button::MIDDLE,
                    Button::Back => button::BACK,
                    Button::Forward => button::FORWARD,
                };
                if pressed {
                    self.pen_left(time);
                    if !self.mouse_held.contains(&which) {
                        self.mouse_held.push(which);
                    }
                    self.mouse.button_press(&at, which, &mut self.out);
                } else if let Some(held) = self.mouse_held.iter().position(|&b| b == which) {
                    self.mouse_held.swap_remove(held);
                    self.mouse.button_release(&at, which, &mut self.out);
                }
                // A button let go that is not held was let go as the pen
                // came: nothing more, and the pen keeps the device.
            }
            Event::MouseLeft => {
                // Where it left is not said: where it last was.
                let at = At::mouse(time, self.last.0, self.last.1);
                self.mouse.leave(&at, &mut self.out);
            }
            Event::Wheel {
                x,
                y,
                delta,
                horizontal,
            } => {
                // Notches, a turn away from the user being up the page:
                // GDK's sign, which the converter takes, is the other way.
                let notches = f64::from(delta) / 120.0;
                let (delta_x, delta_y) = if horizontal {
                    (notches, 0.0)
                } else {
                    (0.0, -notches)
                };
                self.pen_left(time);
                let (x, y) = (f64::from(x), f64::from(y));
                // The window says the mouse is there before a wheel; this
                // is for a run attached since.
                self.mouse.enter(&At::mouse(time, x, y), &mut self.out);
                self.last = (x, y);
                self.scrolling.set_last_mouse_position(x, y);
                self.scrolling.scroll(
                    &Scroll {
                        time,
                        x,
                        y,
                        delta_x,
                        delta_y,
                        touchpad: false,
                        stop: false,
                    },
                    self.scale,
                    &mut self.out,
                );
            }
            Event::Touch { id, touch, x, y } => {
                let down = self.fingers.iter().position(|&f| f == id);
                let action = match (touch, down) {
                    (Touch::Down, None) => {
                        self.fingers.push(id);
                        TouchAction::Begin
                    }
                    (Touch::Down, Some(_)) | (Touch::Moved, Some(_)) => TouchAction::Update,
                    (Touch::Up, Some(i)) => {
                        self.fingers.swap_remove(i);
                        TouchAction::End
                    }
                    (Touch::Canceled, Some(i)) => {
                        self.fingers.swap_remove(i);
                        TouchAction::Cancel
                    }
                    // Not down: already up, or canceled.
                    (_, None) => return,
                };
                self.touches
                    .touch(time, action, id, f64::from(x), f64::from(y), &mut self.out);
            }
            Event::Pen(pen) => self.pen(time, pen),
            Event::PenLeft => {
                self.pen_left(time);
                self.pen_near = false;
            }
            _ => {}
        }
        if !self.out.is_empty() {
            sink.pointer_events(&self.out);
        }
    }

    /// Where the pen is, as a stylus: an inverted one for its eraser end.
    fn stylus(time: std::time::Duration, pen: &fl_platform_win32::Pen) -> At {
        At {
            time,
            kind: if pen.inverted {
                PointerDeviceKind::InvertedStylus
            } else {
                PointerDeviceKind::Stylus
            },
            x: f64::from(pen.x),
            y: f64::from(pen.y),
            rotation: pen.rotation,
            pressure: pen.pressure,
        }
    }

    /// The pen as it now is. It and the mouse are one device to the
    /// framework, as on Linux. The pen takes it as it comes, unless the
    /// mouse is dragging, and as it touches; the mouse takes it back as it
    /// moves, and then a pen only lying in range does not take it again.
    /// The pen is told gone and come again as it turns over, as a stylus
    /// does not change its kind.
    fn pen(&mut self, time: std::time::Duration, pen: fl_platform_win32::Pen) {
        let coming = !self.pen_near;
        self.pen_near = true;
        let at = Pointer::stylus(time, &pen);
        match self.pen_was {
            None => {
                if !(pen.contact || coming && self.mouse_held.is_empty()) {
                    return;
                }
                // The mouse's buttons are let go, as its drag cannot go on
                // under the pen, and it is gone.
                let mouse = At::mouse(time, self.last.0, self.last.1);
                for which in self.mouse_held.drain(..) {
                    self.mouse.button_release(&mouse, which, &mut self.out);
                }
                self.mouse.leave(&mouse, &mut self.out);
            }
            Some(was) if was.inverted != pen.inverted => self.pen_left(time),
            Some(_) => {}
        }
        let was = self.pen_was.unwrap_or(fl_platform_win32::Pen {
            contact: false,
            barrel: false,
            eraser_button: false,
            ..pen
        });
        let mut changed = false;
        // The tip is the stylus's contact, the barrel its primary button
        // and an eraser button its secondary, as GDK's buttons map to them.
        // The tip is pressed first and let go last, so a stroke's down and
        // up are its contact's whatever else changed with it.
        let states = [
            (pen.contact, was.contact, button::PRIMARY),
            (pen.barrel, was.barrel, button::SECONDARY),
            (pen.eraser_button, was.eraser_button, button::MIDDLE),
        ];
        for &(now, before, which) in &states {
            if now && !before {
                changed = true;
                self.pen.button_press(&at, which, &mut self.out);
            }
        }
        for &(now, before, which) in states.iter().rev() {
            if !now && before {
                changed = true;
                self.pen.button_release(&at, which, &mut self.out);
            }
        }
        if !changed {
            self.pen.motion(&at, &mut self.out);
        }
        self.pen_was = Some(pen);
    }

    /// The pen is gone: what of it was held comes up, and it leaves.
    fn pen_left(&mut self, time: std::time::Duration) {
        let Some(was) = self.pen_was.take() else {
            return;
        };
        let at = Pointer::stylus(time, &was);
        // Its tip let go last, as the stroke's up.
        if was.barrel {
            self.pen
                .button_release(&at, button::SECONDARY, &mut self.out);
        }
        if was.eraser_button {
            self.pen.button_release(&at, button::MIDDLE, &mut self.out);
        }
        if was.contact {
            self.pen.button_release(&at, button::PRIMARY, &mut self.out);
        }
        self.pen.leave(&at, &mut self.out);
    }
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

#[cfg(all(test, windows))]
mod tests {
    use super::*;
    use fl_input::pointer::stylus_button;
    use fl_input::{KeyEvent, PointerEvent, PointerPhase};
    use fl_platform_win32::Pen;

    /// What the framework would be told, in order.
    #[derive(Default)]
    struct Told(Mutex<Vec<PointerEvent>>);

    impl EventSink for Told {
        fn now(&self) -> std::time::Duration {
            std::time::Duration::ZERO
        }
        fn pointer_events(&self, events: &[PointerEvent]) {
            lock(&self.0).extend_from_slice(events);
        }
        fn key_event(&self, _: KeyEvent) {}
        fn wait_idle(&self) -> bool {
            true
        }
        fn is_closed(&self) -> bool {
            false
        }
    }

    impl Told {
        /// What was told since last asked: each event's phase, kind and
        /// buttons.
        fn take(&self) -> Vec<(PointerPhase, PointerDeviceKind, i64)> {
            lock(&self.0)
                .drain(..)
                .map(|e| (e.phase, e.device_kind, e.buttons))
                .collect()
        }
    }

    fn pen(contact: bool, barrel: bool, inverted: bool) -> Event {
        Event::Pen(Pen {
            x: 10,
            y: 20,
            contact,
            barrel,
            eraser_button: false,
            inverted,
            pressure: if contact { 0.5 } else { 0.0 },
            rotation: 0.0,
        })
    }

    /// The pen is a stylus: hovering, its tip and barrel its buttons, its
    /// eraser an inverted one, gone when it leaves. The mouse it comes after
    /// is told gone first, as they are one device to the framework.
    #[test]
    fn the_pen_is_a_stylus() {
        use PointerDeviceKind::{InvertedStylus, Mouse as M, Stylus};
        use PointerPhase::*;
        let told = Told::default();
        let mut pointer = Pointer::new(1.0);
        pointer.deliver(1, &Event::MouseMoved { x: 1, y: 2 }, &told);
        assert_eq!(told.take(), [(Add, M, 0), (Hover, M, 0)]);

        pointer.deliver(1, &pen(false, false, false), &told);
        assert_eq!(
            told.take(),
            [(Remove, M, 0), (Add, Stylus, 0), (Hover, Stylus, 0)]
        );
        pointer.deliver(1, &pen(true, false, false), &told);
        assert_eq!(told.take(), [(Down, Stylus, stylus_button::CONTACT)]);
        pointer.deliver(1, &pen(true, false, false), &told);
        assert_eq!(told.take(), [(Move, Stylus, stylus_button::CONTACT)]);
        let both = stylus_button::CONTACT | stylus_button::PRIMARY;
        pointer.deliver(1, &pen(true, true, false), &told);
        assert_eq!(told.take(), [(Move, Stylus, both)]);
        pointer.deliver(1, &pen(false, true, false), &told);
        assert_eq!(told.take(), [(Move, Stylus, stylus_button::PRIMARY)]);
        // Leaving with its barrel held: released, then gone.
        pointer.deliver(1, &Event::PenLeft, &told);
        assert_eq!(told.take(), [(Up, Stylus, 0), (Remove, Stylus, 0)]);
        pointer.deliver(1, &Event::PenLeft, &told);
        assert_eq!(told.take(), []);

        // Turned over while hovering: gone as one kind, come as the other.
        pointer.deliver(1, &pen(false, false, false), &told);
        assert_eq!(told.take(), [(Add, Stylus, 0), (Hover, Stylus, 0)]);
        pointer.deliver(1, &pen(false, false, true), &told);
        assert_eq!(
            told.take(),
            [
                (Remove, Stylus, 0),
                (Add, InvertedStylus, 0),
                (Hover, InvertedStylus, 0)
            ]
        );
        // Lifted away while touching: its tip comes up first.
        pointer.deliver(1, &pen(true, false, true), &told);
        assert_eq!(
            told.take(),
            [(Down, InvertedStylus, stylus_button::CONTACT)]
        );
        pointer.deliver(1, &Event::PenLeft, &told);
        assert_eq!(
            told.take(),
            [(Up, InvertedStylus, 0), (Remove, InvertedStylus, 0)]
        );
    }

    /// The pen coming during a mouse drag lets the mouse's button go first;
    /// the drag's own release, later, is nothing. The mouse moving while
    /// the pen is in range takes the device back.
    #[test]
    fn the_mouse_and_the_pen_take_turns() {
        use PointerDeviceKind::{Mouse as M, Stylus};
        use PointerPhase::*;
        let told = Told::default();
        let mut pointer = Pointer::new(1.0);
        let left = |pressed| Event::MouseButton {
            button: Button::Left,
            pressed,
            x: 1,
            y: 2,
        };
        pointer.deliver(1, &left(true), &told);
        assert_eq!(
            told.take(),
            [(Add, M, 0), (Down, M, fl_input::mouse_button::PRIMARY)]
        );
        // Coming in range during the drag, hovering: the drag goes on.
        pointer.deliver(1, &pen(false, false, false), &told);
        assert_eq!(told.take(), []);
        // Touching: the drag is let go, and the pen has the device.
        pointer.deliver(1, &pen(true, false, false), &told);
        assert_eq!(
            told.take(),
            [
                (Up, M, 0),
                (Remove, M, 0),
                (Add, Stylus, 0),
                (Down, Stylus, stylus_button::CONTACT)
            ]
        );
        pointer.deliver(1, &left(false), &told);
        assert_eq!(told.take(), []);
        pointer.deliver(1, &pen(false, false, false), &told);
        told.take();
        // The mouse moving takes it back; the pen lying in range does not
        // take it again, but touching does.
        pointer.deliver(1, &Event::MouseMoved { x: 3, y: 4 }, &told);
        assert_eq!(
            told.take(),
            [(Remove, Stylus, 0), (Add, M, 0), (Hover, M, 0)]
        );
        pointer.deliver(1, &pen(false, false, false), &told);
        assert_eq!(told.take(), []);
        pointer.deliver(1, &pen(true, false, false), &told);
        assert_eq!(
            told.take(),
            [
                (Remove, M, 0),
                (Add, Stylus, 0),
                (Down, Stylus, stylus_button::CONTACT)
            ]
        );
    }

    /// A pen landing with its barrel held is a stroke: its down is the
    /// contact's, and so is its up.
    #[test]
    fn a_stroke_is_its_contacts() {
        use PointerDeviceKind::Stylus;
        use PointerPhase::*;
        let told = Told::default();
        let mut pointer = Pointer::new(1.0);
        pointer.deliver(1, &pen(false, false, false), &told);
        told.take();
        pointer.deliver(1, &pen(true, true, false), &told);
        let both = stylus_button::CONTACT | stylus_button::PRIMARY;
        assert_eq!(
            told.take(),
            [(Down, Stylus, stylus_button::CONTACT), (Move, Stylus, both)]
        );
        pointer.deliver(1, &pen(false, false, false), &told);
        assert_eq!(
            told.take(),
            [(Move, Stylus, stylus_button::CONTACT), (Up, Stylus, 0)]
        );
    }

    /// A pen's eraser button is a button of the stylus, not its other end:
    /// pressed during a stroke, the stroke goes on.
    #[test]
    fn the_eraser_button_is_a_button() {
        use PointerDeviceKind::Stylus;
        use PointerPhase::*;
        let told = Told::default();
        let mut pointer = Pointer::new(1.0);
        let stroke = |eraser_button| {
            Event::Pen(Pen {
                x: 0,
                y: 0,
                contact: true,
                barrel: false,
                eraser_button,
                inverted: false,
                pressure: 0.5,
                rotation: 0.0,
            })
        };
        pointer.deliver(1, &stroke(false), &told);
        told.take();
        pointer.deliver(1, &stroke(true), &told);
        let both = stylus_button::CONTACT | stylus_button::SECONDARY;
        assert_eq!(told.take(), [(Move, Stylus, both)]);
        pointer.deliver(1, &Event::PenLeft, &told);
        assert_eq!(
            told.take(),
            [
                (Move, Stylus, stylus_button::CONTACT),
                (Up, Stylus, 0),
                (Remove, Stylus, 0)
            ]
        );
    }

    /// A finger's messages after it is up or canceled, which the system
    /// sends, are not a new finger's.
    #[test]
    fn a_finger_up_is_told_once() {
        use fl_platform_win32::Touch as T;
        let told = Told::default();
        let mut pointer = Pointer::new(1.0);
        let finger = |t| Event::Touch {
            id: 4,
            touch: t,
            x: 0,
            y: 0,
        };
        pointer.deliver(1, &finger(T::Down), &told);
        pointer.deliver(1, &finger(T::Canceled), &told);
        told.take();
        for t in [T::Canceled, T::Up, T::Moved] {
            pointer.deliver(1, &finger(t), &told);
        }
        assert_eq!(told.take(), []);
    }

    /// Each finger is a pointer of its own, added as it goes down and
    /// removed as it comes up or is canceled.
    #[test]
    fn each_finger_is_a_pointer() {
        use fl_platform_win32::Touch as T;
        use PointerPhase::*;
        let touch = PointerDeviceKind::Touch;
        let told = Told::default();
        let mut pointer = Pointer::new(1.0);
        let finger = |id, t| Event::Touch {
            id,
            touch: t,
            x: 5,
            y: 6,
        };
        pointer.deliver(1, &finger(7, T::Down), &told);
        pointer.deliver(1, &finger(9, T::Down), &told);
        pointer.deliver(1, &finger(7, T::Moved), &told);
        pointer.deliver(1, &finger(7, T::Up), &told);
        pointer.deliver(1, &finger(9, T::Canceled), &told);
        let events: Vec<_> = lock(&told.0).drain(..).collect();
        let phases: Vec<_> = events.iter().map(|e| (e.phase, e.device_kind)).collect();
        assert_eq!(
            phases,
            [
                (Add, touch),
                (Down, touch),
                (Add, touch),
                (Down, touch),
                (Move, touch),
                (Up, touch),
                (Remove, touch),
                (Cancel, touch),
                (Remove, touch),
            ]
        );
        // Two fingers at once are two devices; the first's are its own.
        assert_ne!(events[0].device, events[2].device);
        assert_eq!(events[0].device, events[4].device);
    }
}
