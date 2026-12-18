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

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::Receiver;
use std::sync::{Arc, Mutex, PoisonError};

use fl_platform_win32::{Event, Options, Window};
use fl_raster::window::{Handles, RawDisplayHandle, RawWindowHandle};
use raw_window_handle::{Win32WindowHandle, WindowsDisplayHandle};

/// The run the window's close ends: its loop, and what keeps the loop
/// running while it is attached.
type Attached = Arc<Mutex<Option<(fl_shell::Wake, Option<fl_shell::Input>)>>>;

/// The window has been closed: a run attached after it, the app still
/// loading when it was or an `app-cycle`'s next, ends at once.
static CLOSED: AtomicBool = AtomicBool::new(false);

/// The window, and the run it is attached to.
struct Shown {
    /// Never dropped: the raster thread draws to it until it is finished,
    /// which is after the run, and the process ends after that.
    _window: Window,
    attached: Attached,
}

static SHOWN: Mutex<Option<Shown>> = Mutex::new(None);

/// Opens the window and a raster thread drawing to it, and makes `view`
/// the window's: its size, and its scale unless `dpr_given`. What it is,
/// for the run's last line.
pub(crate) fn open(
    app_path: &str,
    view: &mut fl_shell::ViewConfig,
    dpr_given: bool,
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
    watch(
        window.take_events(),
        Arc::clone(&attached),
        raster.redrawer(),
    )?;
    *lock(&SHOWN) = Some(Shown {
        _window: window,
        attached,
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
/// input, it ends when the app and the script have.
pub(crate) fn attach(wake: &fl_shell::Wake, hold: bool) {
    if let Some(shown) = lock(&SHOWN).as_ref() {
        let mut attached = lock(&shown.attached);
        *attached = Some((wake.clone(), hold.then(|| wake.input())));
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

/// The window's events, on a thread that ends with the window.
fn watch(
    events: Receiver<Event>,
    attached: Attached,
    redraw: impl Fn() + Send + 'static,
) -> Result<(), String> {
    std::thread::Builder::new()
        .name("fl-window-events".into())
        .spawn(move || {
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
                        if let Some((wake, _)) = attached.as_ref() {
                            wake.request_exit();
                        }
                    }
                    // Nothing of the last frame is kept by a window, and
                    // a resized one's swapchain is made again at its new
                    // size when a frame is shown. The view follows the
                    // window, and its scale, in a part to come; until then
                    // the frame is drawn at the window's top left.
                    Event::Restored | Event::Resized { .. } | Event::ScaleChanged { .. } => {
                        redraw()
                    }
                    Event::Minimized => {}
                }
            }
        })
        .map(drop)
        .map_err(|e| format!("the window's events: {e}"))
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}
