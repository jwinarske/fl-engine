//! The window: made, sized and ended on its own thread, which reads its
//! messages and says what they mean to whoever holds the [`Window`].

use std::cell::Cell;
use std::ffi::c_void;
use std::sync::atomic::{AtomicBool, AtomicIsize, AtomicU32, AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;

use crate::keymap::{keycode, Locks, Modifiers};

/// What the window was told, in the order it was told.
#[derive(Clone, Debug, PartialEq)]
pub enum Event {
    /// Its client area is now this many physical pixels: the user's drag,
    /// a maximize or a restore, [`Window::resize`], or a move to a display
    /// of another scale. Never with a width or a height of zero: a window
    /// with no client area is [`Event::Minimized`].
    Resized { width: u32, height: u32 },
    /// It has no client area to draw to: minimized, or its edge dragged
    /// until nothing is left. [`Window::size`] stays what it last was.
    Minimized,
    /// It has a client area again, after [`Event::Minimized`]. A
    /// [`Event::Resized`] follows if it is not the size it was.
    Restored,
    /// It is now on a display of this many dots to the inch
    /// ([`Window::dpi`]), and has been resized as the system suggests, which
    /// a [`Event::Resized`] after this says.
    ScaleChanged { dpi: u32 },
    /// The user asked it to close: its close button, Alt+F4, or the
    /// system's menu. It stays open until the [`Window`] is dropped; whether
    /// to close is the holder's to decide.
    CloseRequested,
    /// The mouse moved over the client area, or anywhere while a button
    /// pressed in it is down. Positions are physical pixels from the client
    /// area's top left, outside it while a drag goes on.
    MouseMoved { x: i32, y: i32 },
    /// A mouse button went down or came up. While any pressed in the
    /// client area is down the mouse is the window's, so that each that
    /// went down is told coming up, outside the window too, or as it is
    /// taken from the window (a switch to another, say).
    MouseButton {
        button: Button,
        pressed: bool,
        x: i32,
        y: i32,
    },
    /// The mouse left the client area with no button down, or a drag
    /// ended outside it.
    MouseLeft,
    /// A mouse wheel turned with the mouse over the client area, or during
    /// a drag: in 120ths of a notch, as the system counts, positive away
    /// from the user or, `horizontal`, to the right. A [`Event::MouseMoved`]
    /// there comes first if the mouse was not over it.
    Wheel {
        x: i32,
        y: i32,
        delta: i32,
        horizontal: bool,
    },
    /// A finger on a touch screen, over the client area when it went down:
    /// `id` is the system's for it, the same from its going down to its
    /// coming up, and the position is in physical pixels of the client
    /// area. Not told as the mouse as well.
    Touch {
        id: u32,
        touch: crate::Touch,
        x: i32,
        y: i32,
    },
    /// A pen in range over the client area, or touching it: each time it
    /// moves, or something of it changes. Not told as the mouse as well.
    Pen(crate::Pen),
    /// The pen went out of range or off the client area, or the system took
    /// it: the next [`Event::Pen`] is as one newly come.
    PenLeft,
    /// A key went down, again while held, or came up, with the window
    /// having the keyboard: its XKB keycode ([`crate::keycode`]), which a
    /// [`crate::Win32Keymap`] resolves. AltGr is Right Alt alone: the Left
    /// Control a Windows layout with AltGr sends with it is not told. A key
    /// an input method is taking (`VK_PROCESSKEY`) is not told going down:
    /// what the method makes of them is not yet had. Coming up it is, as
    /// it may have gone down before the method was on.
    ///
    /// So is a character an input source gave as such (`VK_PACKET`),
    /// which is no key's: it is [`Event::Text`].
    ///
    /// `modifiers` are those Windows has down with it: one a keymap holds
    /// that Windows does not had its release go elsewhere, a menu's loop
    /// or another desktop ([`crate::Win32Keymap::released`]). `locks` are
    /// Windows' after it.
    Key {
        keycode: u16,
        pressed: bool,
        modifiers: Modifiers,
        locks: Locks,
    },
    /// It has the keyboard, with this layout (an `HKL`) and these locks on.
    /// Whatever was down before is not known to be: a key told down while
    /// it had the keyboard last is told up before it lost it.
    Focused { layout: isize, locks: Locks },
    /// It no longer has the keyboard, or a menu of its has it: the keys it
    /// was told went down are still down as far as the holder knows, and
    /// no more is told of them. A menu's ending is [`Event::Focused`].
    FocusLost,
    /// The user switched its keyboard layout to this one.
    LayoutChanged { layout: isize },
    /// What an IME composed, in order: composing begun, changed, committed
    /// and ended. So is a character an input source gave as such
    /// (`VK_PACKET`), the touch keyboard's or the emoji panel's, as a
    /// commit.
    Text(Vec<fl_input::text::ImEvent>),
}

/// A mouse button, as [`Event::MouseButton`] names it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Button {
    Left,
    Right,
    Middle,
    /// The first extra button (`XBUTTON1`), back in a browser.
    Back,
    /// The second extra button (`XBUTTON2`), forward.
    Forward,
}

impl Button {
    fn bit(self) -> u8 {
        match self {
            Button::Left => 1,
            Button::Right => 2,
            Button::Middle => 4,
            Button::Back => 8,
            Button::Forward => 16,
        }
    }

    const ALL: [Button; 5] = [
        Button::Left,
        Button::Right,
        Button::Middle,
        Button::Back,
        Button::Forward,
    ];
}

/// What a window is opened as.
#[derive(Clone, Debug)]
pub struct Options {
    /// The text of its title bar.
    pub title: String,
    /// Its client area, in physical pixels, each of 1 to 32767. The system
    /// may give less: a window is no larger than its display allows.
    pub width: u32,
    pub height: u32,
    /// Shown, and activated as a window the user opened is. Without it the
    /// window exists and is drawn to, and is not on the screen.
    pub visible: bool,
    /// No frame, and the whole of the primary monitor, over the taskbar:
    /// `width` and `height` are then not used. It stays the whole of the
    /// monitor it is on: moved to another, restored, or as a monitor's
    /// scale, resolution or orientation changes. A size asked for with
    /// [`Window::resize`] is not given.
    pub fullscreen: bool,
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

/// What a [`Window`] says of itself, read from any thread, as the window's
/// own thread last saw it. It outlives the window, and then says what was
/// last seen.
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
        f64::from(self.0.dpi.load(Ordering::Acquire)) / f64::from(DEFAULT_DPI)
    }
}

/// What the window's thread keeps current and any thread reads.
pub(crate) struct Shared {
    /// The client area, its width in the high half and its height in the
    /// low: one value, so that no reader sees one of a size and the other
    /// of the next.
    size: AtomicU64,
    pub(crate) dpi: AtomicU32,
    minimized: AtomicBool,
    /// The cursor shown over the client area: a system cursor's handle, or
    /// none, hidden.
    cursor: AtomicIsize,
    /// The window is gone, and its handle may name another's: nothing is
    /// posted to it.
    pub(crate) destroyed: AtomicBool,
    /// Where the app's text field last said its caret, or its composing
    /// text, is: x, y, width and height in logical pixels of the client
    /// area, for an IME's windows; and the app's scale, if it is not the
    /// display's.
    pub(crate) caret: Mutex<([f64; 4], Option<f64>)>,
    /// A resize held until a frame of its size is shown.
    pub(crate) held: crate::hold::Held,
    /// The IME's compositions begun, counted: a cancel meant for one is not
    /// taken by the next.
    pub(crate) compositions: AtomicU32,
}

#[cfg(test)]
impl Shared {
    /// One of no window, at the default scale.
    pub(crate) fn for_tests() -> Shared {
        Shared {
            size: AtomicU64::new(0),
            dpi: AtomicU32::new(DEFAULT_DPI),
            minimized: AtomicBool::new(false),
            cursor: AtomicIsize::new(0),
            destroyed: AtomicBool::new(true),
            caret: Mutex::new(([0.0; 4], None)),
            held: crate::hold::Held::default(),
            compositions: AtomicU32::new(0),
        }
    }
}

/// The mouse's cursor over a window's client area, for the engine of the
/// app it shows ([`Window::cursor`]). The window keeps the last asked for,
/// and shows it whenever the mouse is over its client area. One kept after
/// its window is gone does nothing.
#[derive(Clone)]
pub struct Cursor {
    hwnd: isize,
    shared: Arc<Shared>,
}

impl fl_input::MouseCursor for Cursor {
    fn activate(&mut self, name: &str) {
        self.shared
            .cursor
            .store(cursor_for(name), Ordering::Release);
        // The window's thread sets `destroyed` before the handle is freed,
        // so one seen live may only be gone by the time the message
        // arrives, when it is refused, as in `Window::resize`.
        if self.shared.destroyed.load(Ordering::Acquire) {
            return;
        }
        // SAFETY: as in `Window::resize`.
        unsafe {
            PostMessageW(self.hwnd, WM_FL_CURSOR, 0, 0);
        }
    }
}

/// The system cursor for a cursor theme's name: the stock Windows
/// embedder's table (`cursor_handler.cc`), by fl-input's names for the
/// framework's kinds; none for `none`, and the arrow for one Windows has
/// no cursor for.
fn cursor_for(name: &str) -> isize {
    let id: u16 = match name {
        "none" => return 0,
        "all-scroll" | "move" => IDC_SIZEALL,
        "pointer" => IDC_HAND,
        "not-allowed" | "no-drop" => IDC_NO,
        "help" => IDC_HELP,
        "crosshair" => IDC_CROSS,
        "progress" => IDC_APPSTARTING,
        "text" | "vertical-text" => IDC_IBEAM,
        "col-resize" | "ew-resize" | "w-resize" | "e-resize" => IDC_SIZEWE,
        "row-resize" | "ns-resize" | "n-resize" | "s-resize" => IDC_SIZENS,
        "nesw-resize" | "sw-resize" | "ne-resize" => IDC_SIZENESW,
        "nwse-resize" | "se-resize" | "nw-resize" => IDC_SIZENWSE,
        "wait" => IDC_WAIT,
        _ => IDC_ARROW_ID,
    };
    // SAFETY: a null module and a system cursor's id name a shared cursor,
    // never freed, which any thread may load.
    unsafe { LoadCursorW(0, usize::from(id) as *const u16) }
}

/// A top-level window, open until this is dropped.
///
/// Its messages are read on a thread of its own, so nothing here waits on
/// the user: what they did arrives as [`Event`]s, and the size and scale
/// read here are the latest that thread saw.
pub struct Window {
    hwnd: isize,
    hinstance: isize,
    shared: Arc<Shared>,
    events: Receiver<Event>,
    thread: Option<JoinHandle<()>>,
}

impl Window {
    /// Opens a window, at the scale of the display the system puts it on.
    ///
    /// The process is made aware of each display's own scale, if nothing
    /// has said what it is aware of yet: its manifest, or a host that
    /// embeds the engine. The window's own thread is made so whatever the
    /// process is, but that is not enough alone: a Vulkan driver asks the
    /// system for the window's size on the thread that makes the swapchain,
    /// and a thread that is not aware is told a size divided by the scale,
    /// 426 pixels of a window that has 640 at 150%.
    pub fn open(options: Options) -> Result<Window, WindowError> {
        // Refused when it is set already, which is then what it stays.
        if let Some(set) = scaling().set_process {
            // SAFETY: the context is one of the system's constants.
            unsafe { set(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2) };
        }
        let (ready_tx, ready_rx) = mpsc::channel();
        let (tx, events) = mpsc::channel();
        let shared = Arc::new(Shared {
            size: AtomicU64::new(0),
            dpi: AtomicU32::new(DEFAULT_DPI),
            minimized: AtomicBool::new(false),
            cursor: AtomicIsize::new(cursor_for(fl_input::FALLBACK_CURSOR)),
            destroyed: AtomicBool::new(false),
            caret: Mutex::new(([0.0; 4], None)),
            held: crate::hold::Held::default(),
            compositions: AtomicU32::new(0),
        });
        let on_thread = Arc::clone(&shared);
        let thread = std::thread::Builder::new()
            .name("fl-window".into())
            .spawn(move || run(&options, on_thread, tx, &ready_tx))
            .map_err(|e| WindowError(format!("window thread: {e}")))?;
        match ready_rx.recv() {
            Ok(Ok((hwnd, hinstance))) => Ok(Window {
                hwnd,
                hinstance,
                shared,
                events,
                thread: Some(thread),
            }),
            Ok(Err(e)) => {
                let _ = thread.join();
                Err(e)
            }
            Err(_) => {
                let _ = thread.join();
                Err(WindowError(
                    "the window's thread ended before it was made".into(),
                ))
            }
        }
    }

    /// The window's handle, an `HWND`: with [`Window::hinstance`], what
    /// names it to `VK_KHR_win32_surface`. Never zero.
    pub fn hwnd(&self) -> isize {
        self.hwnd
    }

    /// The module the window's class belongs to, an `HINSTANCE`: the
    /// executable or the library this crate is linked into.
    pub fn hinstance(&self) -> isize {
        self.hinstance
    }

    /// The client area in physical pixels, as last seen: the two of one
    /// moment. While the window is minimized, what it was before.
    pub fn size(&self) -> (u32, u32) {
        unpack(self.shared.size.load(Ordering::Acquire))
    }

    /// Whether the window has no client area to draw to
    /// ([`Event::Minimized`]), as last seen.
    pub fn minimized(&self) -> bool {
        self.shared.minimized.load(Ordering::Acquire)
    }

    /// The dots to the inch of the display the window is on, as last seen:
    /// 96 at a scale of one.
    pub fn dpi(&self) -> u32 {
        self.shared.dpi.load(Ordering::Acquire)
    }

    /// The device pixel ratio: [`Window::dpi`] over 96.
    pub fn scale(&self) -> f64 {
        f64::from(self.dpi()) / f64::from(DEFAULT_DPI)
    }

    /// What the window has been told since it was last asked. The sender is
    /// the window's thread, so this ends only when the window does. Empty
    /// and ended once [`Window::take_events`] has them.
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

    /// The mouse's cursor over the client area, which an app's engine sets
    /// from any thread: the arrow until it does.
    pub fn cursor(&self) -> Cursor {
        Cursor {
            hwnd: self.hwnd,
            shared: Arc::clone(&self.shared),
        }
    }

    /// What says when a frame has been shown in the window, for whoever
    /// shows them: from when it is first asked for, each resize is held
    /// until a frame of the new size has been shown, for a tenth of a second
    /// at most, as the stock embedder holds one. Until then the system
    /// shows the window as it was, not the last frame at the new size.
    ///
    /// Held only while [`crate::Shown::hold`] says frames are coming; `late`
    /// is called on the window's thread when a resize is let go with none
    /// of its size shown, for what the window has to be drawn at it.
    pub fn shown(&self, late: impl Fn() + Send + 'static) -> crate::Shown {
        crate::Shown::new(Arc::clone(&self.shared), late)
    }

    /// The app's text input, which an app's engine has for its input
    /// method: what an IME composes in the window comes as [`Event::Text`].
    pub fn typing(&self) -> crate::Typing {
        crate::Typing {
            hwnd: self.hwnd,
            shared: Arc::clone(&self.shared),
            scale: None,
        }
    }

    /// Asks for a client area of `width` by `height` physical pixels, each
    /// taken as 1 to 32767. The window's thread does it, and an
    /// [`Event::Resized`] says what it came to, if it changed. A maximized
    /// window is restored first. A minimized one stays so, and is that size
    /// when it is restored.
    pub fn resize(&self, width: u32, height: u32) {
        // SAFETY: a message posted to a window that may have gone is refused,
        // not undefined.
        unsafe {
            PostMessageW(
                self.hwnd,
                WM_FL_RESIZE,
                width as usize,
                isize::try_from(height).unwrap_or(isize::MAX),
            );
        }
    }

    /// Asks the window to close as its close button does: an
    /// [`Event::CloseRequested`] follows.
    pub fn request_close(&self) {
        // SAFETY: as in `resize`.
        unsafe {
            PostMessageW(self.hwnd, WM_CLOSE, 0, 0);
        }
    }
}

impl Drop for Window {
    fn drop(&mut self) {
        // SAFETY: as in `resize`. The thread destroys the window, which
        // ends its loop.
        unsafe {
            PostMessageW(self.hwnd, WM_FL_END, 0, 0);
        }
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

/// What the window procedure reads through the window's user data: owned
/// by the window's thread, which outlives the window.
struct Proc {
    shared: Arc<Shared>,
    events: Sender<Event>,
    /// Set once the window is as it was asked for: what it is told while it
    /// is made and first sized is not news to anyone.
    live: AtomicBool,
    /// The mouse buttons down that went down in the client area, as
    /// [`Button::bit`]s: while any is, the window has the mouse captured.
    /// The window's thread alone reads and writes these.
    buttons: Cell<u8>,
    /// Whether the system was asked to say when the mouse leaves.
    tracking: Cell<bool>,
    /// Whether the mouse is over the client area as the holder was told:
    /// moved there, and not yet told [`Event::MouseLeft`].
    inside: Cell<bool>,
    /// The layout the thread last had, and whether it has AltGr.
    altgr: Cell<(isize, bool)>,
    /// What an IME is composing.
    ime: crate::ime::State,
    /// [`Options::fullscreen`]: the window is kept over its whole monitor.
    fullscreen: bool,
    /// Set while the window is being put over its monitor: the size and
    /// moves that makes are its own, not ones to undo.
    covering: Cell<bool>,
}

impl Proc {
    /// Full screen and not minimized, puts the window back over the whole
    /// of the monitor it is on if it is not, and says whether it did. The
    /// `WM_SIZE` that makes, if it is sized, tells its size: a
    /// move to another monitor, a restore to a size from before a change of
    /// resolution, or a monitor changed under it.
    ///
    /// # Safety
    ///
    /// `hwnd` must be this `Proc`'s window, on its thread.
    unsafe fn keep_covering(&self, hwnd: isize) -> bool {
        if !self.fullscreen || self.covering.get() {
            return false;
        }
        let mut info = MonitorInfo {
            size: std::mem::size_of::<MonitorInfo>() as u32,
            ..MonitorInfo::default()
        };
        let mut rect = Rect::default();
        // SAFETY: the caller's window; the structures are valid to write.
        let covered = unsafe {
            IsIconic(hwnd) != 0
                || GetWindowRect(hwnd, &mut rect) == 0
                || GetMonitorInfoW(MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST), &mut info)
                    == 0
                || rect == info.monitor
        };
        if covered {
            return false;
        }
        self.covering.set(true);
        // SAFETY: the caller's.
        let done = unsafe { cover_monitor(hwnd) };
        self.covering.set(false);
        done
    }
}

impl Proc {
    /// Keeps what a `WM_SIZE` said, and says what of it is new, if anyone
    /// is told.
    fn sized(&self, minimized: bool, width: u32, height: u32) {
        let live = self.live.load(Ordering::Acquire);
        if minimized || width == 0 || height == 0 {
            if !self.shared.minimized.swap(true, Ordering::AcqRel) && live {
                let _ = self.events.send(Event::Minimized);
            }
            return;
        }
        if self.shared.minimized.swap(false, Ordering::AcqRel) && live {
            let _ = self.events.send(Event::Restored);
        }
        let now = pack(width, height);
        if self.shared.size.swap(now, Ordering::AcqRel) != now && live {
            // Held, if frames are said to be shown, until one of this size.
            self.shared.held.resize(
                (width, height),
                || {
                    let _ = self.events.send(Event::Resized { width, height });
                },
                // What other threads send the window is answered meanwhile:
                // a driver may ask it something while the frame waited for
                // is presented.
                || {
                    let mut msg = Msg::default();
                    // SAFETY: a message struct of this thread's, which a
                    // message sent it may be answered into.
                    unsafe { PeekMessageW(&mut msg, 0, 0, 0, PM_NOREMOVE | PM_QS_SENDMESSAGE) };
                },
            );
        }
    }
}

impl Proc {
    /// The client area as it is now, a full-screen window put back over its
    /// monitor first.
    ///
    /// # Safety
    /// On the window's thread, `hwnd` being the window.
    unsafe fn size_now(&self, hwnd: isize) -> Option<(u32, u32)> {
        let mut client = Rect::default();
        // SAFETY: as this function's; the rect is valid to write.
        unsafe {
            self.keep_covering(hwnd);
            (GetClientRect(hwnd, &mut client) != 0)
                .then_some((client.right as u32, client.bottom as u32))
        }
    }

    /// Says the window is restored, and its size, if it is and has not said
    /// so. The system restores a window from another thread, the taskbar's
    /// or a test's, before it sends this one the `WM_SIZE` that says so, and
    /// may give it the mouse in between: without this a holder is told of
    /// the mouse over a window it was told is minimized.
    ///
    /// # Safety
    /// On the window's thread, `hwnd` being the window.
    unsafe fn told_if_restored(&self, hwnd: isize) {
        if !self.shared.minimized.load(Ordering::Acquire) {
            return;
        }
        // SAFETY: as this function's.
        unsafe {
            if IsIconic(hwnd) == 0 {
                if let Some((width, height)) = self.size_now(hwnd) {
                    self.sized(false, width, height);
                }
            }
        }
    }

    fn send(&self, event: Event) {
        if self.live.load(Ordering::Acquire) {
            let _ = self.events.send(event);
        }
    }

    /// The mouse moved to `x`, `y` of the client area.
    ///
    /// # Safety
    /// On the window's thread, `hwnd` being the window.
    unsafe fn mouse_moved(&self, hwnd: isize, x: i32, y: i32) {
        if !self.tracking.get() {
            // SAFETY: as this function's.
            unsafe { self.watch_leaving(hwnd) };
        }
        self.inside.set(true);
        self.send(Event::MouseMoved { x, y });
    }

    /// Asks the system to say when the mouse leaves the client area: at
    /// once, if it is not over it now, as the system judges it, the window
    /// on the screen there and not another over it.
    ///
    /// # Safety
    /// On the window's thread, `hwnd` being the window.
    unsafe fn watch_leaving(&self, hwnd: isize) {
        let mut track = TrackMouseEventInfo {
            size: std::mem::size_of::<TrackMouseEventInfo>() as u32,
            flags: TME_LEAVE,
            hwnd,
            hover_time: 0,
        };
        // SAFETY: `track` is a TRACKMOUSEEVENT for this thread's window.
        self.tracking
            .set(unsafe { TrackMouseEvent(&mut track) } != 0);
    }

    /// The last button is up, or the mouse was taken: the drag is over, at
    /// `x`, `y`. Out of the client area, the mouse has left it; in it, the
    /// system is asked again to say when it leaves, which it says at once
    /// if another window is over it there.
    ///
    /// # Safety
    /// On the window's thread, `hwnd` being the window.
    unsafe fn drag_ended(&self, hwnd: isize, x: i32, y: i32) {
        // SAFETY: as this function's.
        if unsafe { in_client(hwnd, x, y) } {
            // SAFETY: as this function's.
            unsafe { self.watch_leaving(hwnd) };
        } else {
            self.left();
        }
    }

    /// A button went down or came up at `x`, `y` of the client area.
    ///
    /// # Safety
    /// On the window's thread, `hwnd` being the window.
    unsafe fn mouse_button(&self, hwnd: isize, button: Button, pressed: bool, x: i32, y: i32) {
        let before = self.buttons.get();
        if pressed {
            if before & button.bit() != 0 {
                return;
            }
            if !self.inside.get() {
                // SAFETY: as this function's.
                unsafe { self.mouse_moved(hwnd, x, y) };
            }
            self.buttons.set(before | button.bit());
            if before == 0 {
                // SAFETY: the window is this thread's.
                unsafe { SetCapture(hwnd) };
            }
            self.send(Event::MouseButton {
                button,
                pressed,
                x,
                y,
            });
            return;
        }
        if before & button.bit() == 0 {
            // Pressed elsewhere: nothing the holder was told of.
            return;
        }
        let after = before & !button.bit();
        self.buttons.set(after);
        self.send(Event::MouseButton {
            button,
            pressed,
            x,
            y,
        });
        if after == 0 {
            // Taken again by WM_CAPTURECHANGED, which finds no button down.
            // SAFETY: on this thread, which has the capture.
            unsafe { ReleaseCapture() };
            // SAFETY: as this function's.
            unsafe { self.drag_ended(hwnd, x, y) };
        }
    }

    /// The window no longer has the mouse: each button still down comes up
    /// where the mouse is.
    ///
    /// # Safety
    /// On the window's thread, `hwnd` being the window.
    unsafe fn capture_lost(&self, hwnd: isize) {
        let down = self.buttons.replace(0);
        if down == 0 {
            return;
        }
        // SAFETY: as this function's.
        let (x, y) = unsafe { cursor_in_client(hwnd) };
        for button in Button::ALL {
            if down & button.bit() != 0 {
                self.send(Event::MouseButton {
                    button,
                    pressed: false,
                    x,
                    y,
                });
            }
        }
        // SAFETY: as this function's.
        unsafe { self.drag_ended(hwnd, x, y) };
    }

    /// A wheel turned with the mouse at `x`, `y` of the client area. The
    /// system sends it to the window with the keyboard's focus wherever the
    /// mouse is: over the title bar, say. It is told only during a drag, or
    /// with the mouse over the client area as the holder was told, so that
    /// the [`Event::MouseLeft`] that follows a move follows it too.
    ///
    /// # Safety
    /// On the window's thread, `hwnd` being the window.
    unsafe fn wheel(&self, hwnd: isize, x: i32, y: i32, delta: i32, horizontal: bool) {
        // SAFETY: as this function's.
        if self.buttons.get() == 0 && !(self.inside.get() && unsafe { in_client(hwnd, x, y) }) {
            return;
        }
        self.send(Event::Wheel {
            x,
            y,
            delta,
            horizontal,
        });
    }

    /// The system says the mouse left the client area. With a button down
    /// the drag goes on, and its end asks again.
    fn mouse_left(&self) {
        self.tracking.set(false);
        if self.buttons.get() == 0 {
            self.left();
        }
    }

    fn left(&self) {
        if self.inside.replace(false) {
            self.send(Event::MouseLeft);
        }
    }
}

/// Where the mouse is, in physical pixels of the client area.
///
/// # Safety
/// `hwnd` is a window.
unsafe fn cursor_in_client(hwnd: isize) -> (i32, i32) {
    let mut at = Point::default();
    // SAFETY: `at` is a POINT to write to; `hwnd` a window.
    unsafe {
        GetCursorPos(&mut at);
        ScreenToClient(hwnd, &mut at);
    }
    (at.x, at.y)
}

/// Whether `x`, `y` of the client area is in it.
///
/// # Safety
/// `hwnd` is a window.
unsafe fn in_client(hwnd: isize, x: i32, y: i32) -> bool {
    let mut client = Rect::default();
    // SAFETY: `client` is a RECT to write to.
    unsafe { GetClientRect(hwnd, &mut client) };
    x >= client.left && y >= client.top && x < client.right && y < client.bottom
}

/// The signed position packed in a mouse message's `lparam`: the low word
/// is x, the high y, each a 16-bit signed number (`GET_X_LPARAM`).
fn position(lparam: isize) -> (i32, i32) {
    (
        i32::from(lparam as u16 as i16),
        i32::from((lparam >> 16) as u16 as i16),
    )
}

fn pack(width: u32, height: u32) -> u64 {
    u64::from(width) << 32 | u64::from(height)
}

fn unpack(size: u64) -> (u32, u32) {
    ((size >> 32) as u32, size as u32)
}

/// The window's thread: makes it, says so, and reads its messages until it
/// is destroyed.
fn run(
    options: &Options,
    shared: Arc<Shared>,
    events: Sender<Event>,
    ready: &Sender<Result<(isize, isize), WindowError>>,
) {
    let proc = Proc {
        shared,
        events,
        live: AtomicBool::new(false),
        buttons: Cell::new(0),
        tracking: Cell::new(false),
        inside: Cell::new(false),
        altgr: Cell::new((0, false)),
        ime: crate::ime::State::default(),
        fullscreen: options.fullscreen,
        covering: Cell::new(false),
    };
    // SAFETY: `proc` is on this thread's stack until the loop below has
    // ended, which is after the window that points to it is destroyed.
    let made = unsafe { make(options, &proc) };
    let hwnd = match made {
        Ok((hwnd, hinstance)) => {
            proc.live.store(true, Ordering::Release);
            if ready.send(Ok((hwnd, hinstance))).is_err() {
                // Nobody is left to hold it.
                // SAFETY: the window is this thread's.
                unsafe { DestroyWindow(hwnd) };
            }
            hwnd
        }
        Err(e) => {
            let _ = ready.send(Err(e));
            return;
        }
    };
    let mut msg = Msg::default();
    // SAFETY: `msg` is a valid MSG to write to; the loop is this thread's
    // own. Zero is WM_QUIT, which WM_DESTROY posts, and -1 an error.
    //
    // Not translated: a key's character is the layout's, asked of it
    // (`Win32Keymap`), and a translation would keep a dead key's state on
    // this thread, which the next key's character would hang on. A key an
    // IME took, and a character given as such, are: the IME composes from
    // the one, and the other is its character.
    unsafe {
        while GetMessageW(&mut msg, 0, 0, 0) > 0 {
            if crate::ime::translated(msg.message, msg.wparam) {
                TranslateMessage(&msg);
            }
            DispatchMessageW(&msg);
        }
    }
    let _ = hwnd;
}

/// Makes the window on this thread, with a client area of the size asked
/// for at its display's scale.
///
/// # Safety
///
/// `proc` must outlive the window: the window procedure reads it for every
/// message until `WM_NCDESTROY`.
unsafe fn make(options: &Options, proc: &Proc) -> Result<(isize, isize), WindowError> {
    // This thread's windows are told of every display's own scale and
    // size themselves, whatever the process was made aware of before
    // `Window::open` asked. Windows 10 1703 on.
    if let Some(set) = scaling().set_thread {
        // SAFETY: the context is one of the system's constants.
        unsafe { set(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2) };
    }
    // The module this code is in, not the executable: the class is looked
    // up by its name and its module, so a second copy of this crate in the
    // process, in a library of its own, has a class of its own and never
    // another copy's procedure.
    let mut hinstance = 0;
    // SAFETY: the address is this crate's own function, and `hinstance`
    // valid to write. The module's count of references is left as it is.
    let found = unsafe {
        GetModuleHandleExW(
            GET_MODULE_HANDLE_EX_FLAG_FROM_ADDRESS | GET_MODULE_HANDLE_EX_FLAG_UNCHANGED_REFCOUNT,
            window_proc as *const u16,
            &mut hinstance,
        )
    };
    if found == 0 || hinstance == 0 {
        // SAFETY: reads this thread's last error.
        let e = unsafe { GetLastError() };
        return Err(WindowError(format!("GetModuleHandleExW: error {e}")));
    }
    let class: Vec<u16> = "fl-engine.window\0".encode_utf16().collect();
    let wc = WndClassExW {
        size: std::mem::size_of::<WndClassExW>() as u32,
        style: 0,
        wnd_proc: window_proc,
        cls_extra: 0,
        wnd_extra: 0,
        instance: hinstance,
        icon: 0,
        // SAFETY: a null module and IDC_ARROW name the system's arrow.
        cursor: unsafe { LoadCursorW(0, IDC_ARROW) },
        // No brush: the swapchain draws all of the client area, and one
        // erased first would flash between frames as it is resized.
        background: 0,
        menu_name: std::ptr::null(),
        class_name: class.as_ptr(),
        icon_small: 0,
    };
    // SAFETY: `wc` is whole and `class` is NUL-terminated and outlives the
    // call. A second window finds the class registered already.
    if unsafe { RegisterClassExW(&wc) } == 0 {
        // SAFETY: reads this thread's last error.
        let e = unsafe { GetLastError() };
        if e != ERROR_CLASS_ALREADY_EXISTS {
            return Err(WindowError(format!("RegisterClassExW: error {e}")));
        }
    }
    let title: Vec<u16> = options.title.encode_utf16().chain([0]).collect();
    // A window with no frame has no default place: it is made at the
    // primary monitor's corner, and then given the whole of that monitor.
    let (style, at) = if options.fullscreen {
        // No frame, but the system menu and a minimize, so that the
        // taskbar's button and Alt+Space minimize it as any window.
        (WS_POPUP | WS_SYSMENU | WS_MINIMIZEBOX, 0)
    } else {
        (WS_OVERLAPPEDWINDOW, CW_USEDEFAULT)
    };
    // SAFETY: the strings are NUL-terminated and outlive the call; `proc`
    // is the caller's to keep alive, and is read from WM_NCCREATE on.
    let hwnd = unsafe {
        CreateWindowExW(
            0,
            class.as_ptr(),
            title.as_ptr(),
            style,
            at,
            at,
            at,
            at,
            0,
            0,
            hinstance,
            std::ptr::from_ref(proc).cast_mut().cast(),
        )
    };
    if hwnd == 0 {
        // SAFETY: reads this thread's last error.
        let e = unsafe { GetLastError() };
        return Err(WindowError(format!("CreateWindowExW: error {e}")));
    }
    // SAFETY: `hwnd` is this thread's window, just made.
    unsafe {
        proc.shared.dpi.store(dpi_of(hwnd), Ordering::Release);
        // A monitor that cannot be read, which the system does not do, leaves
        // the size asked for.
        if !(options.fullscreen && cover_monitor(hwnd)) {
            client_size(hwnd, options.width, options.height);
        }
        if options.visible {
            ShowWindow(hwnd, SW_SHOWNORMAL);
        }
    }
    Ok((hwnd, hinstance))
}

/// The scale of the display `hwnd` is on, or one where the system is too
/// old to say.
///
/// # Safety
///
/// `hwnd` must be a live window.
unsafe fn dpi_of(hwnd: isize) -> u32 {
    // SAFETY: the caller's.
    match scaling().for_window.map(|of| unsafe { of(hwnd) }) {
        Some(dpi) if dpi != 0 => dpi,
        _ => DEFAULT_DPI,
    }
}

/// Places `hwnd` over the whole of the monitor it is on, and says whether it
/// could. What it came to is kept by `WM_SIZE`, sent from inside the call.
///
/// # Safety
///
/// `hwnd` must be a window of the calling thread.
unsafe fn cover_monitor(hwnd: isize) -> bool {
    let mut info = MonitorInfo {
        size: std::mem::size_of::<MonitorInfo>() as u32,
        ..MonitorInfo::default()
    };
    // SAFETY: the window is the caller's; `info` is valid to write and says
    // its own size.
    let monitor = unsafe { MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST) };
    if unsafe { GetMonitorInfoW(monitor, &mut info) } == 0 {
        return false;
    }
    let r = info.monitor;
    // SAFETY: the window is the caller's.
    unsafe {
        SetWindowPos(
            hwnd,
            0,
            r.left,
            r.top,
            r.right.saturating_sub(r.left),
            r.bottom.saturating_sub(r.top),
            SWP_NOZORDER | SWP_NOACTIVATE,
        );
    }
    true
}

/// Sizes `hwnd` so that its client area is `width` by `height` physical
/// pixels at its display's scale, or what the system allows of that. What
/// it came to is kept by `WM_SIZE`, sent from inside the call.
///
/// # Safety
///
/// `hwnd` must be a window of the calling thread.
unsafe fn client_size(hwnd: isize, width: u32, height: u32) {
    // No window is larger than the system's coordinates, sixteen bits of
    // them, and with these the frame added below cannot overflow.
    let mut rect = Rect {
        left: 0,
        top: 0,
        right: width.clamp(1, MAX_SIDE) as i32,
        bottom: height.clamp(1, MAX_SIDE) as i32,
    };
    // SAFETY: `rect` is valid to read and write; the window is the caller's.
    unsafe {
        // The frame its own style gives it: none for a full-screen window.
        let style = GetWindowLongPtrW(hwnd, GWL_STYLE) as u32;
        match scaling().adjust {
            Some(adjust) => adjust(&mut rect, style, 0, 0, dpi_of(hwnd)),
            None => AdjustWindowRectEx(&mut rect, style, 0, 0),
        };
    }
    let (width, height) = (
        rect.right.saturating_sub(rect.left),
        rect.bottom.saturating_sub(rect.top),
    );
    // SAFETY: the window is the caller's, and the placement valid to read
    // and write.
    unsafe {
        if IsIconic(hwnd) != 0 {
            // Minimized, it has no size to set: the one it is restored to
            // is set, and it stays as it is, minimized or hidden.
            let mut placement = WindowPlacement {
                length: std::mem::size_of::<WindowPlacement>() as u32,
                ..WindowPlacement::default()
            };
            if GetWindowPlacement(hwnd, &mut placement) != 0 {
                placement.normal.right = placement.normal.left.saturating_add(width);
                placement.normal.bottom = placement.normal.top.saturating_add(height);
                // As it is, and not activated, which the placement read
                // back would do.
                placement.show = if IsWindowVisible(hwnd) == 0 {
                    SW_HIDE
                } else {
                    SW_SHOWMINNOACTIVE
                };
                SetWindowPlacement(hwnd, &placement);
            }
            return;
        }
        if IsZoomed(hwnd) != 0 {
            // A maximized window given a size is still called maximized,
            // and cannot be dragged by its edges.
            ShowWindow(hwnd, SW_RESTORE);
        }
        SetWindowPos(
            hwnd,
            0,
            0,
            0,
            width,
            height,
            SWP_NOMOVE | SWP_NOZORDER | SWP_NOACTIVATE,
        );
    }
}

/// The window's procedure, on the window's thread.
///
/// # Safety
///
/// Called by the system alone, for a window [`make`] made.
unsafe extern "system" fn window_proc(
    hwnd: isize,
    msg: u32,
    wparam: usize,
    lparam: isize,
) -> isize {
    if msg == WM_NCCREATE {
        // SAFETY: for WM_NCCREATE `lparam` is the CREATESTRUCTW, whose
        // first field is the pointer CreateWindowExW was given.
        unsafe {
            let created = lparam as *const *mut c_void;
            SetWindowLongPtrW(hwnd, GWLP_USERDATA, *created as isize);
        }
    }
    // SAFETY: the user data is null before WM_NCCREATE and after
    // WM_NCDESTROY, and between them the `Proc` the window's thread keeps
    // until its loop has ended.
    let proc = unsafe { (GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *const Proc).as_ref() };
    let Some(proc) = proc else {
        // SAFETY: the system's own arguments, passed on.
        return unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) };
    };
    // SAFETY: on the window's thread, with its message.
    if let Some(answer) = unsafe {
        crate::ime::message(
            &proc.ime,
            &proc.shared,
            &proc.events,
            hwnd,
            msg,
            wparam,
            lparam,
        )
    } {
        return answer;
    }
    if matches!(
        msg,
        WM_MOUSEMOVE
            | WM_LBUTTONDOWN
            | WM_LBUTTONUP
            | WM_RBUTTONDOWN
            | WM_RBUTTONUP
            | WM_MBUTTONDOWN
            | WM_MBUTTONUP
            | WM_XBUTTONDOWN
            | WM_XBUTTONUP
            | WM_MOUSEWHEEL
            | WM_MOUSEHWHEEL
            | crate::pointer::WM_POINTERENTER
            | crate::pointer::WM_POINTERDOWN
            | crate::pointer::WM_POINTERUPDATE
            | crate::pointer::WM_POINTERUP
    ) {
        // SAFETY: on the window's thread.
        unsafe { proc.told_if_restored(hwnd) };
    }
    match msg {
        WM_SIZE => {
            // The low and high words of `lparam`.
            let minimized = wparam == SIZE_MINIMIZED;
            let (mut width, mut height) = (lparam as u32 & 0xffff, (lparam as u32 >> 16) & 0xffff);
            // Full screen and not its monitor's size, as when restored after
            // the monitor's resolution changed, it is put back over it. The
            // size told is then the window's as it is, read now: `lparam`'s
            // was read before this, and before a WM_MOVE that may have put
            // it back already.
            if proc.fullscreen && !minimized {
                // SAFETY: the window is this thread's.
                if let Some(now) = unsafe { proc.size_now(hwnd) } {
                    (width, height) = now;
                }
            }
            proc.sized(minimized, width, height);
            0
        }
        // Full screen, moved to another monitor, as Win+Shift+Arrow moves it
        // or the system does when a monitor goes.
        WM_MOVE => {
            // SAFETY: the window is this thread's.
            unsafe { proc.keep_covering(hwnd) };
            0
        }
        WM_DPICHANGED => {
            // The low word of `wparam`: the x scale, which the y is equal to.
            let dpi = wparam as u32 & 0xffff;
            proc.shared.dpi.store(dpi, Ordering::Release);
            if proc.live.load(Ordering::Acquire) {
                let _ = proc.events.send(Event::ScaleChanged { dpi });
            }
            // The IME's windows, by the field's caret at the new scale.
            // SAFETY: a message to this thread's own window.
            unsafe { PostMessageW(hwnd, crate::ime::WM_FL_IME_CARET, 0, 0) };
            // Full screen, it is the monitor's whole again, not the size to
            // the eye the system suggests. Minimized, it is when restored.
            // SAFETY: the window is this thread's.
            if proc.fullscreen && (unsafe { IsIconic(hwnd) } != 0 || unsafe { cover_monitor(hwnd) })
            {
                return 0;
            }
            // SAFETY: for WM_DPICHANGED `lparam` is a RECT, the window the
            // system suggests at the new scale: the same size to the eye.
            unsafe {
                if let Some(to) = (lparam as *const Rect).as_ref() {
                    SetWindowPos(
                        hwnd,
                        0,
                        to.left,
                        to.top,
                        to.right - to.left,
                        to.bottom - to.top,
                        SWP_NOZORDER | SWP_NOACTIVATE,
                    );
                }
            }
            0
        }
        // Painted by the swapchain, so there is nothing to erase.
        WM_ERASEBKGND => 1,
        // The mouse's messages the system makes of a pen's or a finger's,
        // which are told as themselves: nothing, as the stock embedder does.
        WM_MOUSEMOVE | WM_LBUTTONDOWN | WM_LBUTTONUP | WM_RBUTTONDOWN | WM_RBUTTONUP
        | WM_MBUTTONDOWN | WM_MBUTTONUP
            if crate::pointer::made_of_pointer() =>
        {
            0
        }
        // One from before it was minimized: there is nothing for the mouse to
        // be over, or to press. A button that comes up is told all the same.
        WM_MOUSEMOVE | WM_LBUTTONDOWN | WM_RBUTTONDOWN | WM_MBUTTONDOWN | WM_XBUTTONDOWN
            if proc.shared.minimized.load(Ordering::Acquire) =>
        {
            isize::from(msg == WM_XBUTTONDOWN)
        }
        WM_MOUSEMOVE => {
            let (x, y) = position(lparam);
            // SAFETY: on the window's thread.
            unsafe { proc.mouse_moved(hwnd, x, y) };
            0
        }
        WM_LBUTTONDOWN | WM_LBUTTONUP | WM_RBUTTONDOWN | WM_RBUTTONUP | WM_MBUTTONDOWN
        | WM_MBUTTONUP | WM_XBUTTONDOWN | WM_XBUTTONUP => {
            let button = match msg {
                WM_LBUTTONDOWN | WM_LBUTTONUP => Button::Left,
                WM_RBUTTONDOWN | WM_RBUTTONUP => Button::Right,
                WM_MBUTTONDOWN | WM_MBUTTONUP => Button::Middle,
                // The high word of `wparam` says which extra button.
                _ if (wparam >> 16) & 0xffff == XBUTTON2 => Button::Forward,
                _ => Button::Back,
            };
            let pressed = matches!(
                msg,
                WM_LBUTTONDOWN | WM_RBUTTONDOWN | WM_MBUTTONDOWN | WM_XBUTTONDOWN
            );
            let (x, y) = position(lparam);
            // SAFETY: on the window's thread.
            unsafe { proc.mouse_button(hwnd, button, pressed, x, y) };
            // An extra button's message is answered TRUE, the others 0.
            isize::from(matches!(msg, WM_XBUTTONDOWN | WM_XBUTTONUP))
        }
        WM_MOUSEWHEEL | WM_MOUSEHWHEEL => {
            // The high word of `wparam` is the turn, signed; the position
            // is the screen's.
            let delta = i32::from((wparam >> 16) as u16 as i16);
            let (sx, sy) = position(lparam);
            let mut at = Point { x: sx, y: sy };
            // SAFETY: `at` is a POINT; the window is this thread's.
            unsafe { ScreenToClient(hwnd, &mut at) };
            // SAFETY: on the window's thread.
            unsafe { proc.wheel(hwnd, at.x, at.y, delta, msg == WM_MOUSEHWHEEL) };
            0
        }
        WM_MOUSELEAVE => {
            proc.mouse_left();
            0
        }
        // A finger's or a pen's: taken, and so not made into the mouse's
        // too. A mouse's and a touchpad's are the system's, which sends
        // them as the mouse's.
        crate::pointer::WM_POINTERDOWN
        | crate::pointer::WM_POINTERUPDATE
        | crate::pointer::WM_POINTERUP
        | crate::pointer::WM_POINTERENTER
        | crate::pointer::WM_POINTERLEAVE
        | crate::pointer::WM_POINTERCAPTURECHANGED => {
            // SAFETY: on the window's thread, with its message.
            match unsafe { crate::pointer::read(hwnd, msg, wparam, lparam) } {
                Some(event) => {
                    if let Some(event) = event {
                        proc.send(event);
                    }
                    0
                }
                // SAFETY: the system's own arguments, passed on.
                None => unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) },
            }
        }
        WM_CAPTURECHANGED => {
            // `lparam` is the window gaining the mouse: not this one, once
            // its last button came up and let it go, or another took it.
            if lparam != hwnd {
                // SAFETY: on the window's thread.
                unsafe { proc.capture_lost(hwnd) };
            }
            0
        }
        WM_KEYDOWN | WM_SYSKEYDOWN | WM_KEYUP | WM_SYSKEYUP => {
            let pressed = matches!(msg, WM_KEYDOWN | WM_SYSKEYDOWN);
            // As the message has them: read before anything else is.
            let modifiers = Modifiers::now();
            // SAFETY: on the window's thread.
            let locks = unsafe { locks_now() };
            // SAFETY: a plain call, for this thread's layout.
            let layout = unsafe { GetKeyboardLayout(0) };
            if proc.altgr.get().0 != layout {
                proc.altgr.set((layout, crate::keymap::has_altgr(layout)));
            }
            let altgr = proc.altgr.get().1;
            // SAFETY: on the window's thread, with its message.
            if let Some(keycode) = unsafe { key_of(hwnd, msg, wparam, lparam, altgr) } {
                let _ = proc.events.send(Event::Key {
                    keycode,
                    pressed,
                    modifiers,
                    locks,
                });
            }
            match msg {
                // Alt's keys go on to the system, which closes the window
                // on Alt and F4. Untranslated, they make no character the
                // system would sound its bell at.
                // SAFETY: the system's own arguments, passed on.
                WM_SYSKEYDOWN | WM_SYSKEYUP => unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) },
                _ => 0,
            }
        }
        // Alt alone or F10 would put the window in its menu's mode, where
        // its keys go to a menu it does not show.
        WM_SYSCOMMAND if wparam & 0xfff0 == SC_KEYMENU && lparam == 0 => 0,
        // The window's menu, from its title bar, takes the keys while it
        // is open, their releases too: as the keyboard's loss and return.
        WM_SETFOCUS | WM_EXITMENULOOP => {
            // SAFETY: plain calls, for this thread's own input state.
            let (layout, locks) = unsafe { (GetKeyboardLayout(0), locks_now()) };
            let _ = proc.events.send(Event::Focused { layout, locks });
            0
        }
        WM_KILLFOCUS | WM_ENTERMENULOOP => {
            let _ = proc.events.send(Event::FocusLost);
            0
        }
        WM_INPUTLANGCHANGE => {
            let _ = proc.events.send(Event::LayoutChanged { layout: lparam });
            // SAFETY: the system's own arguments, passed on.
            unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
        }
        WM_CLOSE => {
            // Not destroyed, as the default would: the holder is told.
            let _ = proc.events.send(Event::CloseRequested);
            0
        }
        // Full screen, the window's size is its monitor's alone.
        WM_FL_RESIZE => {
            if !proc.fullscreen {
                // SAFETY: the window is this thread's.
                unsafe { client_size(hwnd, wparam as u32, lparam as u32) };
            }
            0
        }
        // A monitor's resolution or orientation changed: full screen, the
        // window is its monitor's whole again.
        WM_DISPLAYCHANGE => {
            // SAFETY: the window is this thread's.
            unsafe { proc.keep_covering(hwnd) };
            0
        }
        // The cursor the app asked for, shown now if the mouse is over the
        // client area; otherwise when it gets there.
        WM_FL_CURSOR => {
            if proc.inside.get() {
                // SAFETY: a system cursor's handle, or none.
                unsafe { SetCursor(proc.shared.cursor.load(Ordering::Acquire)) };
            }
            0
        }
        // Over the client area the cursor is the app's; over the frame and
        // its edges, the system's.
        WM_SETCURSOR if lparam & 0xffff == HTCLIENT => {
            // SAFETY: a system cursor's handle, or none.
            unsafe { SetCursor(proc.shared.cursor.load(Ordering::Acquire)) };
            1
        }
        WM_FL_END => {
            // SAFETY: the window is this thread's.
            unsafe { DestroyWindow(hwnd) };
            0
        }
        WM_DESTROY => {
            proc.shared.destroyed.store(true, Ordering::Release);
            // SAFETY: ends this thread's loop.
            unsafe { PostQuitMessage(0) };
            0
        }
        WM_NCDESTROY => {
            // The last message: nothing reads `proc` after it.
            // SAFETY: the system's own arguments, passed on.
            unsafe {
                SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0);
                DefWindowProcW(hwnd, msg, wparam, lparam)
            }
        }
        // SAFETY: the system's own arguments, passed on.
        _ => unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) },
    }
}

/// The scan code of a virtual key, and whether it is extended, for a key
/// message some source gave no scan code: 0 for none.
pub(crate) fn scan_of_virtual_key(vk: usize) -> (u16, bool) {
    // SAFETY: plain values.
    let code = unsafe { MapVirtualKeyW(vk as u32, MAPVK_VK_TO_VSC_EX) };
    match code & 0xff00 {
        // Pause, which alone has the 0xE1 prefix: as Windows gives it with
        // a scan code.
        0xe100 => (0x45, false),
        prefix => ((code & 0xff) as u16, prefix == 0xe000),
    }
}

/// Whether a virtual key is down, as of the message being handled.
///
/// # Safety
///
/// On the window's thread.
pub(crate) unsafe fn key_down(vk: u16) -> bool {
    // SAFETY: a plain call, for this thread's own input state.
    unsafe { GetKeyState(i32::from(vk)) < 0 }
}

/// The virtual key of a scan code, Left and Right told apart: 0 for none.
pub(crate) fn virtual_key_of_scan(scan: u16, extended: bool) -> u16 {
    let code = u32::from(scan) | if extended { 0xe000 } else { 0 };
    // SAFETY: plain values.
    unsafe { MapVirtualKeyW(code, MAPVK_VSC_TO_VK_EX) as u16 }
}

/// The XKB keycode of the key a key message is of, or `None` for one that
/// is not told: no key evdev names, or the Left Control a Windows layout
/// with AltGr sends just before its Right Alt, at the same time.
///
/// # Safety
///
/// On the window's thread, with the message it is handling.
unsafe fn key_of(hwnd: isize, msg: u32, wparam: usize, lparam: isize, altgr: bool) -> Option<u16> {
    let up = matches!(msg, WM_KEYUP | WM_SYSKEYUP);
    // An input method's key is not told going down; coming up it is, by
    // its scan code, as it may have gone down before the method was on.
    if wparam == VK_PACKET || (wparam == VK_PROCESSKEY && !up) {
        return None;
    }
    let (mut scan, mut extended) = (((lparam >> 16) & 0xff) as u16, (lparam >> 24) & 1 != 0);
    if scan == 0 {
        // A key some source gave no scan code: its virtual key's.
        (scan, extended) = scan_of_virtual_key(wparam);
    }
    if altgr && scan == 0x1d && !extended {
        let mut next = Msg::default();
        // SAFETY: `next` is a MSG; the window is this thread's, and the
        // message is left where it is. Keys alone are looked at, so no
        // message sent from another thread is handled meanwhile.
        let peeked = unsafe {
            PeekMessageW(
                &mut next,
                hwnd,
                WM_KEYFIRST,
                WM_KEYLAST,
                PM_NOREMOVE | PM_QS_KEY,
            )
        };
        let same_way = matches!(
            (msg, next.message),
            (WM_KEYDOWN | WM_SYSKEYDOWN, WM_KEYDOWN | WM_SYSKEYDOWN)
                | (WM_KEYUP | WM_SYSKEYUP, WM_KEYUP | WM_SYSKEYUP)
        );
        let right_alt = (next.lparam >> 16) & 0xff == 0x38 && (next.lparam >> 24) & 1 != 0;
        // SAFETY: a plain call, of this thread's message.
        if peeked != 0 && same_way && right_alt && next.time == unsafe { GetMessageTime() } as u32 {
            return None;
        }
    }
    keycode(scan, extended)
}

/// The locks as this thread's input state has them.
///
/// # Safety
///
/// On the window's thread.
pub(crate) unsafe fn locks_now() -> Locks {
    // SAFETY: plain calls, for this thread's own input state.
    unsafe {
        Locks {
            caps: GetKeyState(VK_CAPITAL) & 1 != 0,
            num: GetKeyState(VK_NUMLOCK) & 1 != 0,
            scroll: GetKeyState(VK_SCROLL) & 1 != 0,
        }
    }
}

/// A display at a scale of one.
const DEFAULT_DPI: u32 = 96;

const WM_DESTROY: u32 = 0x0002;
const WM_SIZE: u32 = 0x0005;
const WM_CLOSE: u32 = 0x0010;
const WM_SETFOCUS: u32 = 0x0007;
const WM_KILLFOCUS: u32 = 0x0008;
const WM_INPUTLANGCHANGE: u32 = 0x0051;
const WM_KEYFIRST: u32 = 0x0100;
const WM_KEYDOWN: u32 = 0x0100;
const WM_KEYUP: u32 = 0x0101;
const WM_SYSKEYDOWN: u32 = 0x0104;
const WM_SYSKEYUP: u32 = 0x0105;
const WM_KEYLAST: u32 = 0x0109;
const WM_SYSCOMMAND: u32 = 0x0112;
const SC_KEYMENU: usize = 0xf100;
const PM_NOREMOVE: u32 = 0;
/// `QS_SENDMESSAGE << 16`: only what other threads send is answered.
const PM_QS_SENDMESSAGE: u32 = 0x0040 << 16;
/// `PM_QS_INPUT` for keys alone: `QS_KEY` in the high word.
const PM_QS_KEY: u32 = 0x0001 << 16;
const MAPVK_VK_TO_VSC_EX: u32 = 4;
const MAPVK_VSC_TO_VK_EX: u32 = 3;
const VK_PROCESSKEY: usize = 0xe5;
const VK_PACKET: usize = 0xe7;
const WM_ENTERMENULOOP: u32 = 0x0211;
const WM_EXITMENULOOP: u32 = 0x0212;
const VK_CAPITAL: i32 = 0x14;
const VK_NUMLOCK: i32 = 0x90;
const VK_SCROLL: i32 = 0x91;
const WM_ERASEBKGND: u32 = 0x0014;
const WM_NCCREATE: u32 = 0x0081;
const WM_NCDESTROY: u32 = 0x0082;
const WM_DPICHANGED: u32 = 0x02E0;
const WM_DISPLAYCHANGE: u32 = 0x007E;
const WM_MOUSEMOVE: u32 = 0x0200;
const WM_LBUTTONDOWN: u32 = 0x0201;
const WM_LBUTTONUP: u32 = 0x0202;
const WM_RBUTTONDOWN: u32 = 0x0204;
const WM_RBUTTONUP: u32 = 0x0205;
const WM_MBUTTONDOWN: u32 = 0x0207;
const WM_MBUTTONUP: u32 = 0x0208;
const WM_MOUSEWHEEL: u32 = 0x020A;
const WM_XBUTTONDOWN: u32 = 0x020B;
const WM_XBUTTONUP: u32 = 0x020C;
const WM_MOUSEHWHEEL: u32 = 0x020E;
const WM_CAPTURECHANGED: u32 = 0x0215;
const WM_MOUSELEAVE: u32 = 0x02A3;
const XBUTTON2: usize = 2;
const TME_LEAVE: u32 = 0x2;
/// `WM_APP`, the first of the messages that are an application's own.
const WM_APP: u32 = 0x8000;
/// [`Window::resize`]: `wparam` wide, `lparam` high.
const WM_FL_RESIZE: u32 = WM_APP + 1;
/// The [`Window`] was dropped.
const WM_FL_END: u32 = WM_APP + 2;
/// The app's cursor changed ([`Cursor`]).
const WM_FL_CURSOR: u32 = WM_APP + 3;
const WM_SETCURSOR: u32 = 0x0020;
/// `WM_SETCURSOR`'s hit test: the client area.
const HTCLIENT: isize = 1;
const IDC_ARROW_ID: u16 = 32512;
const IDC_IBEAM: u16 = 32513;
const IDC_WAIT: u16 = 32514;
const IDC_CROSS: u16 = 32515;
const IDC_SIZENWSE: u16 = 32642;
const IDC_SIZENESW: u16 = 32643;
const IDC_SIZEWE: u16 = 32644;
const IDC_SIZENS: u16 = 32645;
const IDC_SIZEALL: u16 = 32646;
const IDC_NO: u16 = 32648;
const IDC_HAND: u16 = 32649;
const IDC_APPSTARTING: u16 = 32650;
const IDC_HELP: u16 = 32651;

const SIZE_MINIMIZED: usize = 1;
const WS_OVERLAPPEDWINDOW: u32 = 0x00CF_0000;
const WS_POPUP: u32 = 0x8000_0000;
const WS_SYSMENU: u32 = 0x0008_0000;
const WS_MINIMIZEBOX: u32 = 0x0002_0000;
const GWL_STYLE: i32 = -16;
/// A window made at the primary monitor's corner is on that one.
const MONITOR_DEFAULTTONEAREST: u32 = 2;
const WM_MOVE: u32 = 0x0003;
const CW_USEDEFAULT: i32 = i32::MIN;
const SW_HIDE: u32 = 0;
const SW_SHOWMINNOACTIVE: u32 = 7;
const SW_SHOWNORMAL: i32 = 1;
const SW_RESTORE: i32 = 9;
/// The most a window's side is asked to be: the system's own limit.
const MAX_SIDE: u32 = 32767;
const GET_MODULE_HANDLE_EX_FLAG_UNCHANGED_REFCOUNT: u32 = 0x2;
const GET_MODULE_HANDLE_EX_FLAG_FROM_ADDRESS: u32 = 0x4;
const SWP_NOMOVE: u32 = 0x0002;
const SWP_NOZORDER: u32 = 0x0004;
const SWP_NOACTIVATE: u32 = 0x0010;
const GWLP_USERDATA: i32 = -21;
const ERROR_CLASS_ALREADY_EXISTS: u32 = 1410;
/// `MAKEINTRESOURCE(32512)`.
const IDC_ARROW: *const u16 = 32512 as *const u16;
/// `((DPI_AWARENESS_CONTEXT)-4)`.
const DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2: isize = -4;

#[repr(C)]
struct WndClassExW {
    size: u32,
    style: u32,
    wnd_proc: unsafe extern "system" fn(isize, u32, usize, isize) -> isize,
    cls_extra: i32,
    wnd_extra: i32,
    instance: isize,
    icon: isize,
    cursor: isize,
    background: isize,
    menu_name: *const u16,
    class_name: *const u16,
    icon_small: isize,
}

#[repr(C)]
#[derive(Default, PartialEq)]
pub(crate) struct Rect {
    pub(crate) left: i32,
    pub(crate) top: i32,
    pub(crate) right: i32,
    pub(crate) bottom: i32,
}

/// `MONITORINFO`.
#[repr(C)]
#[derive(Default)]
struct MonitorInfo {
    size: u32,
    monitor: Rect,
    work: Rect,
    flags: u32,
}

#[repr(C)]
#[derive(Default, Clone, Copy)]
pub(crate) struct Point {
    pub(crate) x: i32,
    pub(crate) y: i32,
}

/// `TRACKMOUSEEVENT`.
#[repr(C)]
struct TrackMouseEventInfo {
    size: u32,
    flags: u32,
    hwnd: isize,
    hover_time: u32,
}

#[repr(C)]
#[derive(Default)]
pub(crate) struct Msg {
    hwnd: isize,
    message: u32,
    wparam: usize,
    lparam: isize,
    time: u32,
    x: i32,
    y: i32,
}

/// `WINDOWPLACEMENT`: where a window is when it is neither minimized nor
/// maximized, and which of them it is.
#[repr(C)]
#[derive(Default)]
struct WindowPlacement {
    length: u32,
    flags: u32,
    show: u32,
    min_x: i32,
    min_y: i32,
    max_x: i32,
    max_y: i32,
    normal: Rect,
}

/// user32's functions for a display's scale, each where the system has it.
/// They are looked up, not imported: an import the system lacks stops the
/// process before `main`, whether or not it ever opens a window, and
/// Windows 10 before 1703 and Windows Server 2016 lack some of these. There
/// a window is made as at a scale of one, and the system stretches it.
struct Scaling {
    /// `SetProcessDpiAwarenessContext`, Windows 10 1703.
    set_process: Option<unsafe extern "system" fn(isize) -> i32>,
    /// `SetThreadDpiAwarenessContext`, Windows 10 1607.
    set_thread: Option<unsafe extern "system" fn(isize) -> isize>,
    /// `GetDpiForWindow`, Windows 10 1607.
    for_window: Option<unsafe extern "system" fn(isize) -> u32>,
    /// `AdjustWindowRectExForDpi`, Windows 10 1607.
    adjust: Option<unsafe extern "system" fn(*mut Rect, u32, i32, u32, u32) -> i32>,
}

type Looked = Option<unsafe extern "system" fn() -> isize>;

fn scaling() -> &'static Scaling {
    static SCALING: std::sync::OnceLock<Scaling> = std::sync::OnceLock::new();
    SCALING.get_or_init(|| {
        let user32: Vec<u16> = "user32.dll\0".encode_utf16().collect();
        // SAFETY: the name is NUL-terminated; user32 is loaded, this crate
        // importing from it, and is never unloaded.
        let module = unsafe { GetModuleHandleW(user32.as_ptr()) };
        let look = |name: &std::ffi::CStr| -> Looked {
            if module == 0 {
                return None;
            }
            // SAFETY: the module is user32 and the name NUL-terminated.
            unsafe { GetProcAddress(module, name.as_ptr()) }
        };
        // SAFETY: each is the function of that name, whose signature is
        // the field's; only the type of the pointer changes.
        unsafe {
            Scaling {
                set_process: std::mem::transmute::<
                    Looked,
                    Option<unsafe extern "system" fn(isize) -> i32>,
                >(look(c"SetProcessDpiAwarenessContext")),
                set_thread: std::mem::transmute::<
                    Looked,
                    Option<unsafe extern "system" fn(isize) -> isize>,
                >(look(c"SetThreadDpiAwarenessContext")),
                for_window: std::mem::transmute::<
                    Looked,
                    Option<unsafe extern "system" fn(isize) -> u32>,
                >(look(c"GetDpiForWindow")),
                adjust: std::mem::transmute::<
                    Looked,
                    Option<unsafe extern "system" fn(*mut Rect, u32, i32, u32, u32) -> i32>,
                >(look(c"AdjustWindowRectExForDpi")),
            }
        }
    })
}

#[link(name = "kernel32")]
extern "system" {
    fn GetModuleHandleW(name: *const u16) -> isize;
    fn GetModuleHandleExW(flags: u32, name: *const u16, module: *mut isize) -> i32;
    fn GetProcAddress(module: isize, name: *const std::ffi::c_char) -> Looked;
    fn GetLastError() -> u32;
}

#[link(name = "user32")]
extern "system" {
    fn RegisterClassExW(class: *const WndClassExW) -> u16;
    fn LoadCursorW(instance: isize, name: *const u16) -> isize;
    fn SetCursor(cursor: isize) -> isize;
    fn CreateWindowExW(
        ex_style: u32,
        class: *const u16,
        name: *const u16,
        style: u32,
        x: i32,
        y: i32,
        width: i32,
        height: i32,
        parent: isize,
        menu: isize,
        instance: isize,
        param: *mut c_void,
    ) -> isize;
    fn DestroyWindow(hwnd: isize) -> i32;
    fn ShowWindow(hwnd: isize, show: i32) -> i32;
    fn DefWindowProcW(hwnd: isize, msg: u32, wparam: usize, lparam: isize) -> isize;
    fn PeekMessageW(msg: *mut Msg, hwnd: isize, first: u32, last: u32, remove: u32) -> i32;
    fn GetMessageTime() -> i32;
    fn GetKeyboardLayout(thread: u32) -> isize;
    fn GetKeyState(vk: i32) -> i16;
    fn MapVirtualKeyW(code: u32, map_type: u32) -> u32;
    fn GetMessageW(msg: *mut Msg, hwnd: isize, first: u32, last: u32) -> i32;
    fn DispatchMessageW(msg: *const Msg) -> isize;
    fn TranslateMessage(msg: *const Msg) -> i32;
    fn PostMessageW(hwnd: isize, msg: u32, wparam: usize, lparam: isize) -> i32;
    fn PostQuitMessage(code: i32);
    fn SetWindowPos(
        hwnd: isize,
        after: isize,
        x: i32,
        y: i32,
        width: i32,
        height: i32,
        flags: u32,
    ) -> i32;
    fn AdjustWindowRectEx(rect: *mut Rect, style: u32, menu: i32, ex_style: u32) -> i32;
    fn IsIconic(hwnd: isize) -> i32;
    fn IsZoomed(hwnd: isize) -> i32;
    fn IsWindowVisible(hwnd: isize) -> i32;
    fn GetWindowPlacement(hwnd: isize, placement: *mut WindowPlacement) -> i32;
    fn SetWindowPlacement(hwnd: isize, placement: *const WindowPlacement) -> i32;
    fn SetWindowLongPtrW(hwnd: isize, index: i32, value: isize) -> isize;
    fn GetWindowLongPtrW(hwnd: isize, index: i32) -> isize;
    fn MonitorFromWindow(hwnd: isize, flags: u32) -> isize;
    fn GetWindowRect(hwnd: isize, rect: *mut Rect) -> i32;
    fn GetMonitorInfoW(monitor: isize, info: *mut MonitorInfo) -> i32;
    fn SetCapture(hwnd: isize) -> isize;
    fn ReleaseCapture() -> i32;
    fn TrackMouseEvent(track: *mut TrackMouseEventInfo) -> i32;
    fn ScreenToClient(hwnd: isize, point: *mut Point) -> i32;
    fn GetCursorPos(point: *mut Point) -> i32;
    pub(crate) fn GetClientRect(hwnd: isize, rect: *mut Rect) -> i32;

}
