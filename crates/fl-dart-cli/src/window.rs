//! `--window`: the app's frames shown in a window of its own, on Windows
//! (#191) through fl-platform-win32's window and on macOS (#192) through
//! fl-platform-appkit's, and fl-raster's window target.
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
//! AppKit's windows are the main thread's. So on macOS a command given
//! `--window` runs on a thread of its own, the app's UI thread with it, and
//! the main thread opens the window when the command asks and then has
//! AppKit deliver its events until the command ends ([`beside_main`]).

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::Receiver;
use std::sync::{Arc, Mutex, PoisonError};

#[cfg(windows)]
use fl_input::pointer::{button, At, Mouse, Scroll, Scrolling};
#[cfg(windows)]
use fl_input::xkb::{Keymap, Keys};
#[cfg(windows)]
use fl_input::EventSink;
#[cfg(target_os = "macos")]
use fl_platform_appkit::{Event, Options, Vblank, Window};
#[cfg(windows)]
use fl_platform_win32::{vblank, Button, Event, Locks, Options, Win32Keymap, Window};
use fl_raster::window::Handles;
#[cfg(windows)]
use fl_raster::window::{RawDisplayHandle, RawWindowHandle};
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

/// The view as the window makes it: its client area, and its display's
/// scale unless one was given.
type View = Arc<Mutex<fl_shell::ViewConfig>>;

/// The window, and the run it is attached to.
struct Shown {
    /// Never dropped: the raster thread draws to it until it is finished,
    /// which is after the run, and the process ends after that. On macOS
    /// the main thread keeps it.
    #[cfg(windows)]
    _window: Window,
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
    cursor: Option<fl_platform_win32::Cursor>,
    #[cfg(windows)]
    window: Window,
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
#[cfg(target_os = "macos")]
static BLANK: Mutex<Option<Vblank>> = Mutex::new(None);

/// A blank of the window's display and its rate, or `None` before it has
/// told one.
#[cfg(target_os = "macos")]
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

/// The mouse's cursor over the window, for each run's engine.
#[cfg(target_os = "macos")]
static CURSOR: Mutex<Option<fl_platform_appkit::Cursor>> = Mutex::new(None);
#[cfg(windows)]
static CURSOR: Mutex<Option<fl_platform_win32::Cursor>> = Mutex::new(None);

pub(crate) fn cursor() -> Option<Box<dyn fl_input::MouseCursor>> {
    Some(Box::new(lock(&CURSOR).clone()?))
}

/// The window's text input, for the engine, which keeps it from run to run:
/// given once.
#[cfg(target_os = "macos")]
pub(crate) fn typing() -> Option<fl_platform_appkit::Typing> {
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
        visible: true,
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
    #[cfg(target_os = "macos")]
    {
        *lock(&TYPING) = opened.typing;
    }
    *lock(&CURSOR) = opened.cursor;
    #[cfg(windows)]
    if !hz_given {
        pace(Arc::clone(&attached))?;
    }
    *lock(&SHOWN) = Some(Shown {
        #[cfg(windows)]
        _window: opened.window,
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
        lock(&shown.attached).take();
    }
}

/// How often the display's blanks are asked for: their rate is exact, and
/// a loop extrapolates from the last, so this is for a drift, a rate that
/// changes, or a compositor gone idle and back.
const PACE_EVERY: std::time::Duration = std::time::Duration::from_secs(1);

/// The attached run's frames begun at the display's blanks, as a KMS
/// display's flips begin them ([`fl_shell::Wake::vsync`]): the
/// compositor's, told every [`PACE_EVERY`], on a thread that ends with the
/// process. A run is told first as it is attached ([`attach`]).
#[cfg(windows)]
fn pace(attached: Attached) -> Result<(), String> {
    std::thread::Builder::new()
        .name("fl-window-vsync".into())
        .spawn(move || loop {
            std::thread::sleep(PACE_EVERY);
            if let Some(vblank) = vblank() {
                if let Some(run) = lock(&attached).as_ref() {
                    run.wake.vsync(vblank.at, vblank.period);
                }
            }
        })
        .map(drop)
        .map_err(|e| e.to_string())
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
            for event in events {
                match event {
                    Event::CloseRequested => {
                        let attached = lock(&attached);
                        CLOSED.store(true, Ordering::Release);
                        // The loop, or the run's last frames after it, may
                        // be waiting for a slow device or for a pipeline
                        // being built, as for an interrupt. Left so: a run
                        // after this one ends at once too.
                        fl_ui::gpu::end_soon(true);
                        if let Some(run) = attached.as_ref() {
                            run.wake.request_exit();
                        }
                    }
                    #[cfg(windows)]
                    Event::MouseMoved { .. }
                    | Event::MouseButton { .. }
                    | Event::MouseLeft
                    | Event::Wheel { .. } => {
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
                    #[cfg(target_os = "macos")]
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
                    // The view is the window's: the run is told, and lays out
                    // a frame at it. Meanwhile the last is drawn again, at
                    // the window's top left: nothing of it is kept by a
                    // window, and the raster thread's texture and swapchain
                    // are made again at the window's size as it is drawn.
                    Event::Resized { width, height } => {
                        let attached = lock(&attached);
                        let mut now = lock(&view);
                        now.width = f64::from(width);
                        now.height = f64::from(height);
                        if let Some(run) = attached.as_ref() {
                            run.wake.set_view(*now);
                        }
                        drop((now, attached));
                        redraw();
                    }
                    // Followed by the window's resizing, as the system
                    // suggests: the run is told both at once.
                    #[cfg(windows)]
                    Event::ScaleChanged { dpi } => {
                        if !dpr_given {
                            let attached = lock(&attached);
                            let mut now = lock(&view);
                            now.device_pixel_ratio = f64::from(dpi) / 96.0;
                            pointer.scale = now.device_pixel_ratio;
                            if let Some(run) = attached.as_ref() {
                                run.wake.set_view(*now);
                            }
                        }
                        redraw();
                    }
                    #[cfg(target_os = "macos")]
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
                    #[cfg(target_os = "macos")]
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
                    // Nothing of the last frame is kept by a window.
                    Event::Restored => redraw(),
                    Event::Minimized => {}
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
        }
        let time = sink.now();
        self.out.clear();
        match *event {
            Event::MouseMoved { x, y } => {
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
                    self.mouse.button_press(&at, which, &mut self.out);
                } else {
                    self.mouse.button_release(&at, which, &mut self.out);
                }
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
            _ => {}
        }
        if !self.out.is_empty() {
            sink.pointer_events(&self.out);
        }
    }
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}
