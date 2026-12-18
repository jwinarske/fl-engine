//! `--window`: the app's frames shown in a window of its own (#191), on
//! Windows, through fl-platform-win32's window and fl-raster's window
//! target.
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

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::Receiver;
use std::sync::{Arc, Mutex, PoisonError};

use fl_input::pointer::{button, At, Mouse, Scroll, Scrolling};
use fl_input::EventSink;
use fl_platform_win32::{Button, Event, Options, Window};
use fl_raster::window::{Handles, RawDisplayHandle, RawWindowHandle};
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
    /// which is after the run, and the process ends after that.
    _window: Window,
    attached: Attached,
    view: View,
    /// Frames are begun at the display's blanks ([`pace`]).
    paced: bool,
}

static SHOWN: Mutex<Option<Shown>> = Mutex::new(None);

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
    let mut window = Window::open(Options {
        title: format!("{name} - fl-dart"),
        width: view.width.round() as u32,
        height: view.height.round() as u32,
        visible: true,
    })
    .map_err(|e| e.to_string())?;
    let (width, height) = window.size();
    view.width = f64::from(width);
    view.height = f64::from(height);
    if !dpr_given {
        view.device_pixel_ratio = window.scale();
    }
    // The display's rate, which frames are begun at, unless `--hz` said.
    if !hz_given {
        if let Some(vblank) = fl_platform_win32::vblank() {
            view.refresh_rate = vblank.hz;
        }
    }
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
    // What this app needed of the device's memory in a run before, kept
    // beside the pipelines and by the app's file, as a display's.
    let memory = fl_raster::memory::default_path().map(|path| fl_raster::memory::Kept {
        path,
        key: fl_raster::memory::key(std::path::Path::new(app_path)),
    });
    let raster = fl_raster::RasterThread::spawn_window(
        handles,
        width,
        height,
        fl_raster::compiled::default_path(),
        memory,
    )
    .map_err(|e| e.to_string())?;
    let attached: Attached = Arc::default();
    let shared: View = Arc::new(Mutex::new(*view));
    watch(
        window.take_events(),
        Arc::clone(&attached),
        raster.redrawer(),
        Arc::clone(&shared),
        dpr_given,
    )?;
    if !hz_given {
        pace(Arc::clone(&attached))?;
    }
    *lock(&SHOWN) = Some(Shown {
        _window: window,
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
            if let Some(vblank) = fl_platform_win32::vblank() {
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
fn pace(attached: Attached) -> Result<(), String> {
    std::thread::Builder::new()
        .name("fl-window-vsync".into())
        .spawn(move || loop {
            std::thread::sleep(PACE_EVERY);
            if let Some(vblank) = fl_platform_win32::vblank() {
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
) -> Result<(), String> {
    let scale = lock(&view).device_pixel_ratio;
    std::thread::Builder::new()
        .name("fl-window-events".into())
        .spawn(move || {
            let mut pointer = Pointer::new(scale);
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
