//! A window on a compositor, on a thread of its own.

use std::fmt;
use std::os::fd::{AsFd, OwnedFd};
use std::ptr::NonNull;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::mpsc::{channel, Receiver, Sender};
use std::sync::Arc;
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use fl_input::text::ImEvent;
use fl_input::xkb::XkbKey;
use rustix::event::{poll, PollFd, PollFlags, Timespec};
use rustix::time::{clock_gettime, ClockId};
use wayland_client::globals::{registry_queue_init, GlobalList, GlobalListContents};
use wayland_client::protocol::{
    wl_compositor::WlCompositor, wl_output, wl_output::WlOutput, wl_registry, wl_surface,
    wl_surface::WlSurface,
};
use wayland_client::{delegate_noop, Connection, Dispatch, EventQueue, Proxy, QueueHandle, WEnum};
use wayland_protocols::wp::fractional_scale::v1::client::{
    wp_fractional_scale_manager_v1::WpFractionalScaleManagerV1,
    wp_fractional_scale_v1::{self, WpFractionalScaleV1},
};
use wayland_protocols::wp::presentation_time::client::{
    wp_presentation::{self, WpPresentation},
    wp_presentation_feedback::{self, WpPresentationFeedback},
};
use wayland_protocols::wp::viewporter::client::{
    wp_viewport::WpViewport, wp_viewporter::WpViewporter,
};
use wayland_protocols::xdg::decoration::zv1::client::{
    zxdg_decoration_manager_v1::ZxdgDecorationManagerV1,
    zxdg_toplevel_decoration_v1::{Mode, ZxdgToplevelDecorationV1},
};
use wayland_protocols::xdg::shell::client::{
    xdg_surface::{self, XdgSurface},
    xdg_toplevel::{self, XdgToplevel},
    xdg_wm_base::{self, XdgWmBase},
};

use crate::clipboard::Clipboard;
use crate::cursor::{Asks, Cursor};
use crate::ime::Typing;
use crate::keymap::Layout;
use crate::protocols::agl::agl_shell::{self, AglShell, Edge};
use crate::protocols::ivi::ivi_application::IviApplication;
use crate::protocols::ivi::ivi_surface::{self, IviSurface};
use crate::protocols::simple::wl_simple_shell::{self, WlSimpleShell};
use crate::seat::{Pinch, Seats, Touch};
use crate::shell::{choose, Area, Offered, Role, Shell};

/// The most physical pixels a side of a window is taken as: what every
/// Vulkan device here can draw to.
pub const MAX_SIDE: u32 = 16384;

/// A scale of one, as the fractional scale protocol counts: in 120ths.
const ONE: u32 = 120;

/// How long a shell is given to give a window its role, by a compositor
/// that answers at all: one that is hung holds up any client.
const ANSWER: Duration = Duration::from_secs(5);

/// How often a frame is asked when it was shown: the display's blanks are
/// extrapolated from the last told.
const BLANK_EVERY: Duration = Duration::from_secs(1);

/// What the window was told, in the order it was told.
///
/// Positions on it are in physical pixels, from its top left. They can be
/// outside it while a button or a finger is held.
#[derive(Clone, Debug, PartialEq)]
pub enum Event {
    /// It is now this many physical pixels: the user's drag, a maximize,
    /// the compositor's layout, or a move to a display of another scale.
    Resized { width: u32, height: u32 },
    /// Nothing of it is shown, the compositor says (xdg-shell's
    /// `suspended`): its frames need not be.
    Minimized,
    /// It is shown again, after [`Event::Minimized`].
    Restored,
    /// Its scale is now this, and a [`Event::Resized`] after this says the
    /// pixels it is at it.
    ScaleChanged { scale: f64 },
    /// A frame of it was shown at this blank of its display.
    Vblank(Vblank),
    /// The mouse is at this position, having moved or come over the window.
    MouseMoved { x: f64, y: f64 },
    /// A button went down or came up, by GDK's number of it
    /// ([`fl_input::pointer::button`]). One held as the mouse is taken from
    /// the window is told up first.
    MouseButton {
        button: u32,
        pressed: bool,
        x: f64,
        y: f64,
    },
    /// The mouse is no longer over it.
    MouseLeft,
    /// A wheel or two fingers scrolled, as GDK counts: a wheel's notch is 1,
    /// and down the page and to its right are positive.
    Scroll {
        x: f64,
        y: f64,
        delta_x: f64,
        delta_y: f64,
        /// By two fingers, until [`Event::ScrollEnded`].
        touchpad: bool,
    },
    /// The two fingers that scrolled have lifted.
    ScrollEnded { x: f64, y: f64 },
    /// Two fingers on a touchpad pinch or turn, with the mouse here.
    Pinch { pinch: Pinch, x: f64, y: f64 },
    /// A finger on a touch screen. `id` is its own from its down to its up.
    Touch {
        id: u32,
        touch: Touch,
        x: f64,
        y: f64,
    },
    /// A key went down or came up, or is held and repeats, which is another
    /// down; resolved by the compositor's keymap, and with no time. One held
    /// as the window loses the keyboard is told up.
    Key(XkbKey),
    /// What an input method or an on-screen keyboard composed or typed, all
    /// at once: the app's text input's ([`Window::typing`]), in turn with the
    /// keys.
    Text(Vec<ImEvent>),
    /// The modifiers and locks now in effect, as [`fl_input::xkb::state`]
    /// has them: after each key that changes them, and as the window is
    /// given the keyboard and loses it.
    Modifiers { state: u32 },
    /// The keys after this are of a keymap with these keysyms.
    LayoutChanged(Layout),
    /// The user asked it to close. It stays until the [`Window`] is
    /// dropped; whether to close is the holder's to decide.
    CloseRequested,
    /// The connection to the compositor has ended, and the window with it:
    /// the compositor exited, or refused something. The last event.
    Lost,
}

/// A vertical blank of the display a window is on, and the time between
/// two: those after it are whole periods on.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Vblank {
    pub at: Instant,
    pub period: Duration,
    /// Blanks a second: the display's refresh rate.
    pub hz: f64,
}

impl Vblank {
    /// The blank that was at `at` by a clock which reads `clock_now` at
    /// `now`, `period` before the next. `None` for a rate that is no
    /// display's, under 10 a second or over 1,000: a compositor that does
    /// not know it says zero.
    fn new(at: Duration, period: Duration, clock_now: Duration, now: Instant) -> Option<Vblank> {
        let hz = 1.0 / period.as_secs_f64();
        if !(10.0..=1000.0).contains(&hz) {
            return None;
        }
        let at = match clock_now.checked_sub(at) {
            Some(since) => now.checked_sub(since)?,
            None => now.checked_add(at.checked_sub(clock_now)?)?,
        };
        Some(Vblank { at, period, hz })
    }
}

/// What a window is opened as.
#[derive(Clone, Debug)]
pub struct Options {
    /// The text of its title bar, where the shell has one.
    pub title: String,
    /// What the compositor knows the application by: its desktop file's
    /// name, AGL's application ID, the simple shell's surface name.
    pub app_id: String,
    /// Its size in physical pixels, each taken as 1 to [`MAX_SIDE`]. The
    /// compositor may give it another.
    pub width: u32,
    pub height: u32,
    pub shell: Shell,
    /// What it is to its output: if not said, a window, or the background
    /// with [`Shell::Agl`].
    pub role: Option<Role>,
    /// The surface's ID, which ivi-shell's controller knows it by.
    pub ivi_id: Option<u32>,
    /// With [`Role::Background`], and refused without, the part of the
    /// output AGL's compositor shows applications in, if not what the panels
    /// leave.
    pub activation_area: Option<Area>,
    /// The output it goes to, by its name (`HDMI-A-1`) or its number in the
    /// order the compositor has them, from 0: where it is fullscreen, or
    /// AGL's background or panel, and refused for a window that is neither,
    /// whose place is the compositor's to choose. The first if not said.
    pub output: Option<String>,
    /// The whole of the output, where the shell or its compositor lets a
    /// client say so.
    pub fullscreen: bool,
}

/// A window could not be opened, and why.
#[derive(Debug)]
pub struct WindowError(String);

impl fmt::Display for WindowError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for WindowError {}

impl From<String> for WindowError {
    fn from(why: String) -> WindowError {
        WindowError(why)
    }
}

/// What other threads read of the window.
#[derive(Debug)]
struct Shared {
    /// Width above height, so that one is never read with the other's
    /// before.
    size: AtomicU64,
    scale: AtomicU32,
    minimized: AtomicBool,
}

impl Shared {
    fn size(&self) -> (u32, u32) {
        let both = self.size.load(Ordering::Acquire);
        ((both >> 32) as u32, both as u32)
    }

    fn set_size(&self, (width, height): (u32, u32)) {
        self.size.store(
            u64::from(width) << 32 | u64::from(height),
            Ordering::Release,
        );
    }
}

/// What the window is now, from any thread.
#[derive(Clone, Debug)]
pub struct State(Arc<Shared>);

impl State {
    /// Its size in physical pixels.
    pub fn size(&self) -> (u32, u32) {
        self.0.size()
    }

    /// Whether nothing of it is shown.
    pub fn minimized(&self) -> bool {
        self.0.minimized.load(Ordering::Acquire)
    }

    /// Physical pixels to a logical one.
    pub fn scale(&self) -> f64 {
        f64::from(self.0.scale.load(Ordering::Acquire)) / f64::from(ONE)
    }
}

/// A window, open until this is dropped. A swapchain on its surface goes
/// first, and so does the thread that presents to it.
pub struct Window {
    shared: Arc<Shared>,
    events: Receiver<Event>,
    shell: Shell,
    hz: Option<f64>,
    display: NonNull<std::ffi::c_void>,
    surface: NonNull<std::ffi::c_void>,
    clipboard: Clipboard,
    /// What its thread is asked.
    asks: Arc<Asks>,
    thread: Option<JoinHandle<()>>,
    /// Kept for the pointers' sake: the last of it disconnects.
    connection: Connection,
}

// SAFETY: the two pointers are only handed out, never read here, and what
// they name is libwayland's, whose proxies and display any thread may use.
unsafe impl Send for Window {}

impl Window {
    /// Opens a window on the compositor the environment names
    /// (`WAYLAND_DISPLAY`, `WAYLAND_SOCKET`).
    pub fn open(options: Options) -> Result<Window, WindowError> {
        let connection = Connection::connect_to_env()
            .map_err(|e| WindowError(format!("no Wayland compositor: {e}")))?;
        Window::open_on(connection, options)
    }

    pub(crate) fn open_on(connection: Connection, options: Options) -> Result<Window, WindowError> {
        let (events, received) = channel();
        let (mut queue, mut app) = App::start(&connection, &options, events)?;
        app.settle(&mut queue, &connection)?;
        let pointer = |p: *mut std::ffi::c_void, what: &str| {
            NonNull::new(p).ok_or_else(|| WindowError(format!("the window has no {what}")))
        };
        let display = pointer(connection.backend().display_ptr().cast(), "display")?;
        let surface = pointer(app.surface.id().as_ptr().cast(), "surface")?;
        let (shared, shell, hz) = (Arc::clone(&app.shared), app.shell, app.hz());
        let clipboard = app.seats.clipboard.clone();
        let asks = Arc::new(Asks::new().map_err(|e| WindowError(format!("an eventfd: {e}")))?);
        let (asked, reads) = (Arc::clone(&asks), connection.clone());
        let thread = std::thread::Builder::new()
            .name("fl-window".into())
            .spawn(move || app.run(queue, &reads, &asked))
            .map_err(|e| WindowError(format!("the window's thread: {e}")))?;
        Ok(Window {
            shared,
            events: received,
            shell,
            hz,
            display,
            surface,
            clipboard,
            asks,
            thread: Some(thread),
            connection,
        })
    }

    /// The connection, a `wl_display`: for `VK_KHR_wayland_surface`. It is
    /// good while the window is.
    pub fn display(&self) -> NonNull<std::ffi::c_void> {
        self.display
    }

    /// The window's `wl_surface`. It is good while the window is.
    pub fn surface(&self) -> NonNull<std::ffi::c_void> {
        self.surface
    }

    /// The shell it is shown by: never [`Shell::Auto`].
    pub fn shell(&self) -> Shell {
        self.shell
    }

    /// Its size in physical pixels.
    pub fn size(&self) -> (u32, u32) {
        self.shared.size()
    }

    /// Physical pixels to a logical one.
    pub fn scale(&self) -> f64 {
        self.state().scale()
    }

    /// The refresh rate of the output it was opened on, if the compositor
    /// says one.
    pub fn refresh_rate(&self) -> Option<f64> {
        self.hz
    }

    /// What it is told, in order.
    pub fn events(&self) -> &Receiver<Event> {
        &self.events
    }

    /// Its events, to read on another thread: those after it are this
    /// receiver's alone.
    pub fn take_events(&mut self) -> Receiver<Event> {
        std::mem::replace(&mut self.events, channel().1)
    }

    /// The mouse's cursor over it, for another thread.
    pub fn cursor(&self) -> Cursor {
        Cursor(Arc::clone(&self.asks))
    }

    /// The app's text input, for another thread, with what the keys no input
    /// method takes type through ([`crate::Compose`]).
    pub fn typing(&self, keys: Box<dyn fl_input::text::InputMethod>) -> Typing {
        Typing::new(Arc::clone(&self.asks), keys)
    }

    /// The clipboard, for another thread. It may outlive the window, and then
    /// is the app's alone.
    pub fn clipboard(&self) -> Clipboard {
        self.clipboard.clone()
    }

    /// To be called once a first frame has been presented on the surface, on
    /// any thread. On AGL's shell it must be: the screen is black until it is,
    /// and no other application's window is shown.
    pub fn drawn(&self) -> impl Fn() + Send + 'static {
        let asks = Arc::clone(&self.asks);
        move || asks.draw()
    }

    /// What it is now, for another thread.
    pub fn state(&self) -> State {
        State(Arc::clone(&self.shared))
    }
}

impl Drop for Window {
    fn drop(&mut self) {
        self.asks.end();
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
        let _ = self.connection.flush();
    }
}

impl fmt::Debug for Window {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Window")
            .field("shell", &self.shell)
            .field("size", &self.size())
            .finish_non_exhaustive()
    }
}

/// An output, as far as it has been described.
struct Output {
    /// The registry's name of it, to know its removal by.
    global: u32,
    output: WlOutput,
    name: Option<String>,
    /// Whole logical scales alone, as `wl_output` says them.
    scale: i32,
    /// The current mode, in physical pixels, and its rate in millihertz.
    mode: Option<(i32, i32, i32)>,
    /// It is turned on its side: the mode's width is its height.
    turned: bool,
    /// Whether the surface is on it.
    entered: bool,
}

/// What holds the surface's role, and goes before it does: nothing, on the
/// simple shell.
enum Held {
    Nothing,
    Xdg {
        surface: XdgSurface,
        toplevel: XdgToplevel,
        decoration: Option<ZxdgToplevelDecorationV1>,
        /// AGL's, for a background or a panel.
        agl: Option<AglShell>,
    },
    Ivi(IviSurface),
}

/// What the window's thread knows and does.
pub(crate) struct App {
    shared: Arc<Shared>,
    events: Sender<Event>,
    handle: QueueHandle<App>,
    shell: Shell,
    role: Role,
    app_id: String,
    pub(crate) surface: WlSurface,
    held: Held,
    /// The mice, keyboards and touch screens.
    pub(crate) seats: Seats,
    outputs: Vec<Output>,
    /// The output it was opened for.
    opened: Option<WlOutput>,
    viewport: Option<WpViewport>,
    /// The surface's own scale, where the compositor says it.
    fractional: Option<WpFractionalScaleV1>,
    presentation: Option<WpPresentation>,
    /// The clock the compositor says times by.
    clock: Option<ClockId>,
    /// When a frame is next to be asked when it was shown: `None` while one
    /// has been.
    ask_at: Option<Instant>,
    /// In 120ths.
    scale: u32,
    /// The compositor has said the surface's own scale.
    scaled: bool,
    /// The simple shell and the surface's ID on it, until it is laid out.
    simple: Option<(WlSimpleShell, u32)>,
    /// The window's size is known: what comes before that is kept for it.
    sized: bool,
    /// The size in logical pixels.
    logical: (i32, i32),
    /// What the window is when the compositor leaves a side to it.
    wanted: (i32, i32),
    /// What `xdg_toplevel` last said, until `xdg_surface` ends it.
    pending: Option<Pending>,
    /// The role is the surface's, and a frame may be shown.
    ready: bool,
    /// A frame has been shown on it.
    shown: bool,
    /// Whether AGL's shell is ours to use, once it has said.
    bound: Option<bool>,
}

#[derive(Clone, Copy)]
struct Pending {
    width: i32,
    height: i32,
    suspended: bool,
}

/// `logical` at a scale in 120ths, halves away from zero, as the fractional
/// scale protocol has it.
fn physical(logical: i32, scale: u32) -> u32 {
    let scaled =
        (u64::from(logical.max(1) as u32) * u64::from(scale) + u64::from(ONE) / 2) / u64::from(ONE);
    scaled.clamp(1, u64::from(MAX_SIDE)) as u32
}

/// The logical size that is `physical` pixels at `scale`, as near as one is.
fn logical(physical: u32, scale: u32) -> i32 {
    let physical = u64::from(physical.clamp(1, MAX_SIDE));
    ((physical * u64::from(ONE) + u64::from(scale) / 2) / u64::from(scale)).max(1) as i32
}

impl App {
    /// Connects, finds the shell and asks it for the window's role.
    fn start(
        connection: &Connection,
        options: &Options,
        events: Sender<Event>,
    ) -> Result<(EventQueue<App>, App), WindowError> {
        let (globals, mut queue) = registry_queue_init::<App>(connection)
            .map_err(|e| WindowError(format!("the Wayland compositor: {e}")))?;
        let handle = queue.handle();
        let missing = |what: &str| WindowError(format!("the compositor does not offer {what}"));
        let offers = |name: &str| {
            globals
                .contents()
                .with_list(|list| list.iter().any(|g| g.interface == name))
        };
        let (shell, role) = choose(
            options.shell,
            options.role,
            options.ivi_id,
            Offered {
                xdg: offers("xdg_wm_base"),
                agl: offers("agl_shell"),
                ivi: offers("ivi_application"),
                simple: offers("wl_simple_shell"),
            },
        )?;
        if options.activation_area.is_some() && role != Role::Background {
            return Err(WindowError(
                "an activation area is AGL's background's alone".into(),
            ));
        }
        if options.output.is_some() && role == Role::Window && !options.fullscreen {
            return Err(WindowError(
                "an output is for a fullscreen window, a background or a panel: \
                 where another window goes is the compositor's to say"
                    .into(),
            ));
        }
        // From 3 a buffer can have a scale of its own; before, it is one to
        // one.
        let compositor: WlCompositor = globals
            .bind(&handle, 1..=6, ())
            .map_err(|_| missing("wl_compositor"))?;
        // The simple shell tells a surface its ID as the surface is made, if
        // it is bound by then.
        if shell == Shell::Simple {
            let _: WlSimpleShell = globals
                .bind(&handle, 1..=1, ())
                .map_err(|_| missing("wl_simple_shell"))?;
        }
        let surface = compositor.create_surface(&handle, ());
        let viewporter: Option<WpViewporter> = globals.bind(&handle, 1..=1, ()).ok();
        let viewport = viewporter
            .as_ref()
            .map(|v| v.get_viewport(&surface, &handle, ()));
        // Only a viewport can show a fraction.
        let fractional = viewport.as_ref().and_then(|_| {
            let manager = globals
                .bind::<WpFractionalScaleManagerV1, _, _>(&handle, 1..=1, ())
                .ok()?;
            Some(manager.get_fractional_scale(&surface, &handle, ()))
        });
        let presentation = globals.bind(&handle, 1..=1, ()).ok();
        let seats = Seats::new(
            &globals,
            connection,
            &handle,
            compositor,
            viewporter,
            &surface,
            events.clone(),
        );
        let mut app = App {
            shared: Arc::new(Shared {
                size: AtomicU64::new(0),
                scale: AtomicU32::new(ONE),
                minimized: AtomicBool::new(false),
            }),
            events,
            handle: handle.clone(),
            shell,
            role,
            app_id: options.app_id.clone(),
            surface,
            held: Held::Nothing,
            seats,
            outputs: Vec::new(),
            opened: None,
            viewport,
            fractional,
            presentation,
            clock: None,
            ask_at: Some(Instant::now()),
            scale: ONE,
            scaled: false,
            simple: None,
            sized: false,
            logical: (1, 1),
            wanted: (1, 1),
            pending: None,
            ready: false,
            shown: false,
            bound: None,
        };
        for global in globals.contents().clone_list() {
            if global.interface == "wl_output" {
                app.output(globals.registry(), global.name, global.version);
            }
        }
        // The outputs' scales and names.
        queue
            .roundtrip(&mut app)
            .map_err(|e| WindowError(format!("the Wayland compositor: {e}")))?;
        let output = app.wanted_output(options.output.as_deref())?;
        app.opened.clone_from(&output);
        // The scale it will have, as near as is known before it is shown:
        // its output's. The compositor says if it is another.
        if let (false, Some(on)) = (app.scaled, output.as_ref()) {
            app.scale = app.output_scale(on);
        }
        app.wanted = (
            logical(options.width, app.scale),
            logical(options.height, app.scale),
        );
        if options.fullscreen || role == Role::Background {
            // What it will be told it is, or on a shell that does not say,
            // what it is.
            if let Some((width, height, _)) = output.as_ref().and_then(|o| app.mode_of(o)) {
                app.wanted = (
                    logical(width.unsigned_abs(), app.scale),
                    logical(height.unsigned_abs(), app.scale),
                );
            }
        }
        app.logical = app.wanted;
        app.sized = true;
        app.lay_out();
        let agl = app.take_agl(&globals, &mut queue, connection)?;
        app.take_role(&globals, options, output.as_ref(), agl)?;
        Ok((queue, app))
    }

    /// AGL's shell, if it is the one chosen, once the compositor has said it
    /// is this client's: it ends the connection of one that asks anything of
    /// it before, or when it is another's.
    fn take_agl(
        &mut self,
        globals: &GlobalList,
        queue: &mut EventQueue<App>,
        connection: &Connection,
    ) -> Result<Option<AglShell>, WindowError> {
        if self.shell != Shell::Agl {
            return Ok(None);
        }
        let agl: AglShell = globals
            .bind(&self.handle, 1..=11, ())
            .map_err(|_| WindowError("the compositor did not give agl_shell".into()))?;
        // Below 2 it does not say, and ends the connection if it is not.
        if agl.version() >= 2 {
            self.wait(queue, connection, |app| app.bound.is_some())?;
            if self.bound == Some(false) {
                agl.destroy();
                let _ = connection.flush();
                return Err(WindowError(
                    "another client has the compositor's agl_shell, which takes one at a time"
                        .into(),
                ));
            }
        }
        Ok(Some(agl))
    }

    /// Gives the surface its role on the shell chosen.
    fn take_role(
        &mut self,
        globals: &GlobalList,
        options: &Options,
        output: Option<&WlOutput>,
        agl: Option<AglShell>,
    ) -> Result<(), WindowError> {
        let handle = self.handle.clone();
        let refused = |what: &str| WindowError(format!("the compositor did not give {what}"));
        match self.shell {
            Shell::Xdg | Shell::Agl | Shell::Auto => {
                let base: XdgWmBase = globals
                    .bind(&handle, 1..=6, ())
                    .map_err(|_| refused("xdg_wm_base"))?;
                let surface = base.get_xdg_surface(&self.surface, &handle, ());
                let toplevel = surface.get_toplevel(&handle, ());
                toplevel.set_title(options.title.clone());
                toplevel.set_app_id(options.app_id.clone());
                if options.fullscreen && self.role == Role::Window {
                    toplevel.set_fullscreen(output);
                }
                // A title bar, from a compositor that draws them. One that
                // has each client draw its own gives none, and nor does
                // this.
                let decoration = globals
                    .bind::<ZxdgDecorationManagerV1, _, _>(&handle, 1..=1, ())
                    .ok()
                    .filter(|_| self.role == Role::Window)
                    .map(|manager| {
                        let decoration = manager.get_toplevel_decoration(&toplevel, &handle, ());
                        decoration.set_mode(Mode::ServerSide);
                        decoration
                    });
                self.held = Held::Xdg {
                    surface,
                    toplevel,
                    decoration,
                    agl,
                };
                // With no buffer, for which the compositor says what size
                // one is to be.
                self.surface.commit();
                self.manage(options, output)?;
            }
            Shell::Ivi => {
                let shell: IviApplication = globals
                    .bind(&handle, 1..=1, ())
                    .map_err(|_| refused("ivi_application"))?;
                let id = options.ivi_id.ok_or_else(|| refused("a surface ID"))?;
                self.held = Held::Ivi(shell.surface_create(id, &self.surface, &handle, ()));
                // Shown at the size it is until a controller lays it out.
                self.ready = true;
            }
            // Bound before the surface was made ([`App::start`]), and its ID
            // is on the way.
            Shell::Simple => self.lay_out_simple(),
        }
        Ok(())
    }

    /// The surface made its output's background or panel, on AGL's shell.
    fn manage(&self, options: &Options, output: Option<&WlOutput>) -> Result<(), WindowError> {
        let Held::Xdg { agl: Some(agl), .. } = &self.held else {
            return Ok(());
        };
        let output =
            output.ok_or_else(|| WindowError("the compositor has no output".to_owned()))?;
        let edge = match self.role {
            Role::Window => return Ok(()),
            Role::Background => {
                agl.set_background(&self.surface, output);
                if let Some(Area {
                    x,
                    y,
                    width,
                    height,
                }) = options.activation_area
                {
                    if agl.version() < 4 {
                        return Err(WindowError(
                            "the compositor's agl_shell takes no activation area".into(),
                        ));
                    }
                    agl.set_activate_region(output, x, y, width, height);
                }
                return Ok(());
            }
            Role::PanelTop => Edge::Top,
            Role::PanelBottom => Edge::Bottom,
            Role::PanelLeft => Edge::Left,
            Role::PanelRight => Edge::Right,
        };
        agl.set_panel(&self.surface, output, edge);
        Ok(())
    }

    /// Waits, up to [`ANSWER`], until the shell has answered.
    fn wait(
        &mut self,
        queue: &mut EventQueue<App>,
        connection: &Connection,
        answered: impl Fn(&App) -> bool,
    ) -> Result<(), WindowError> {
        let begun = Instant::now();
        while !answered(self) {
            let left = ANSWER.saturating_sub(begun.elapsed());
            if left.is_zero() {
                return Err(WindowError(format!(
                    "the {} shell did not answer in {} s",
                    self.shell,
                    ANSWER.as_secs()
                )));
            }
            step(queue, self, connection, None, left).map_err(|e| {
                WindowError(format!("the Wayland compositor: {}", said(connection, &e)))
            })?;
        }
        Ok(())
    }

    /// Waits until the window has its role and its size.
    fn settle(
        &mut self,
        queue: &mut EventQueue<App>,
        connection: &Connection,
    ) -> Result<(), WindowError> {
        let lost = |why: String| WindowError(format!("the Wayland compositor: {why}"));
        // What was asked is refused, if it is, by the answer to this.
        queue
            .roundtrip(self)
            .map_err(|e| lost(said(connection, &e.to_string())))?;
        self.wait(queue, connection, |app| app.ready)?;
        // Told as the window's state, not as events, so far.
        self.ask_blank();
        connection
            .flush()
            .map_err(|e| lost(said(connection, &e.to_string())))
    }

    /// The window's thread, until the window is dropped or lost.
    fn run(mut self, mut queue: EventQueue<App>, connection: &Connection, asks: &Asks) {
        loop {
            let now = Instant::now();
            if self.ask_at.is_some_and(|at| at <= now) {
                self.ask_blank();
            }
            if self.seats.due().is_some_and(|at| at <= now) {
                self.seats.tick(now, connection);
            }
            let due = [self.ask_at, self.seats.due()].into_iter().flatten().min();
            let wait = due.map_or(Duration::from_secs(3600), |at| {
                at.saturating_duration_since(Instant::now())
            });
            match step(&mut queue, &mut self, connection, Some(asks.fd()), wait) {
                Ok(false) => {}
                Ok(true) => match asks.take() {
                    Some(cursor) => {
                        self.seats.set_cursor(cursor);
                        self.seats.inputs.set_field(asks.now());
                        if asks.drawn() {
                            self.drawn();
                        }
                    }
                    None => break,
                },
                Err(e) => {
                    eprintln!(
                        "fl-platform-wayland: the window is lost: {}",
                        said(connection, &e)
                    );
                    self.seats.clipboard.close();
                    self.tell(Event::Lost);
                    return;
                }
            }
        }
        self.close();
        let _ = connection.flush();
    }

    /// The window has its first frame: AGL's screen, black until it is told
    /// so, may show it. Not before: its compositor puts up the background and
    /// the panels as it is told, and ends on a background with no picture.
    /// The other applications' windows wait for it too.
    fn drawn(&mut self) {
        if std::mem::replace(&mut self.shown, true) {
            return;
        }
        if let Held::Xdg { agl: Some(agl), .. } = &self.held {
            agl.ready();
        }
    }

    /// The role given up, and then the surface.
    fn close(&mut self) {
        self.seats.close();
        if let Some(f) = self.fractional.take() {
            f.destroy();
        }
        if let Some(v) = self.viewport.take() {
            v.destroy();
        }
        match std::mem::replace(&mut self.held, Held::Nothing) {
            Held::Nothing => {}
            Held::Ivi(surface) => surface.destroy(),
            Held::Xdg {
                surface,
                toplevel,
                decoration,
                agl,
            } => {
                if let Some(decoration) = decoration {
                    decoration.destroy();
                }
                toplevel.destroy();
                surface.destroy();
                if let Some(agl) = agl.filter(|a| a.version() >= 2) {
                    agl.destroy();
                }
            }
        }
        self.surface.destroy();
    }

    fn tell(&self, event: Event) {
        // To no one, once they are no longer read.
        let _ = self.events.send(event);
    }

    /// Asks when the next frame shown is shown.
    fn ask_blank(&mut self) {
        self.ask_at = None;
        if let Some(presentation) = &self.presentation {
            presentation.feedback(&self.surface, &self.handle, ());
        }
    }

    fn output(&mut self, registry: &wl_registry::WlRegistry, global: u32, version: u32) {
        self.outputs.push(Output {
            global,
            output: registry.bind(global, version.min(4), &self.handle, ()),
            name: None,
            scale: 1,
            mode: None,
            turned: false,
            entered: false,
        });
    }

    /// The output asked for, or the first.
    fn wanted_output(&self, wanted: Option<&str>) -> Result<Option<WlOutput>, WindowError> {
        let Some(wanted) = wanted else {
            return Ok(self.outputs.first().map(|o| o.output.clone()));
        };
        let named = self
            .outputs
            .iter()
            .find(|o| o.name.as_deref() == Some(wanted))
            .or_else(|| self.outputs.get(wanted.parse::<usize>().ok()?));
        match named {
            Some(found) => Ok(Some(found.output.clone())),
            None => {
                let there: Vec<&str> = self
                    .outputs
                    .iter()
                    .map(|o| o.name.as_deref().unwrap_or("(no name)"))
                    .collect();
                Err(WindowError(format!(
                    "no output {wanted}: the compositor has {}",
                    if there.is_empty() {
                        "none".to_owned()
                    } else {
                        there.join(", ")
                    }
                )))
            }
        }
    }

    fn mode_of(&self, output: &WlOutput) -> Option<(i32, i32, i32)> {
        let on = self.outputs.iter().find(|o| &o.output == output)?;
        let (width, height, rate) = on.mode?;
        Some(if on.turned {
            (height, width, rate)
        } else {
            (width, height, rate)
        })
    }

    /// An output's scale in 120ths, as far as a window can be at it.
    fn output_scale(&self, output: &WlOutput) -> u32 {
        // Below 3 the surface cannot say a buffer's scale.
        if self.viewport.is_none() && self.surface.version() < 3 {
            return ONE;
        }
        self.outputs
            .iter()
            .find(|o| &o.output == output)
            .map_or(ONE, |o| o.scale.clamp(1, 16) as u32 * ONE)
    }

    /// The rate of the output it is on, or was opened for.
    fn hz(&self) -> Option<f64> {
        let on = self.outputs.iter().find(|o| o.entered).or_else(|| {
            self.outputs
                .iter()
                .find(|o| Some(&o.output) == self.opened.as_ref())
        })?;
        let hz = f64::from(on.mode?.2) / 1000.0;
        (10.0..=1000.0).contains(&hz).then_some(hz)
    }

    /// The window at `logical` and `scale`, told if it is another.
    fn set(&mut self, size: (i32, i32), scale: u32) {
        let rescaled = scale != self.scale;
        if size == self.logical && !rescaled {
            return;
        }
        (self.logical, self.scale) = (size, scale);
        let was = self.shared.size();
        self.lay_out();
        if rescaled {
            self.tell(Event::ScaleChanged {
                scale: f64::from(scale) / f64::from(ONE),
            });
        }
        let (width, height) = self.shared.size();
        if (width, height) != was {
            self.tell(Event::Resized { width, height });
        }
    }

    /// Says what the surface's next buffer is, and how large it is shown:
    /// taken with that buffer, when the raster thread presents it.
    fn lay_out(&mut self) {
        let (width, height) = self.logical;
        let mut size = (physical(width, self.scale), physical(height, self.scale));
        if self.viewport.is_none() {
            // A buffer that is no multiple of its scale ends the connection,
            // and the largest side is not one of every scale.
            let whole = (self.scale / ONE).max(1);
            size = (size.0 - size.0 % whole, size.1 - size.1 % whole);
        }
        self.shared.set_size(size);
        self.shared.scale.store(self.scale, Ordering::Release);
        self.seats.set_scale(self.scale);
        if let Some(viewport) = &self.viewport {
            // Whatever the buffer, it fills the window: one still at the
            // size before is stretched, for a frame.
            viewport.set_destination(width, height);
        } else if self.surface.version() >= 3 {
            self.surface.set_buffer_scale((self.scale / ONE) as i32);
        }
    }

    /// On the simple shell, the surface put on the screen at its size, once
    /// both that and its ID are known.
    fn lay_out_simple(&mut self) {
        if !self.sized {
            return;
        }
        if let Some((shell, id)) = self.simple.take() {
            let (width, height) = self.logical;
            shell.set_name(id, self.app_id.clone());
            shell.set_geometry(id, 0, 0, width, height);
            shell.set_zorder(id, 0.5);
            shell.set_opacity(id, 1.0);
            shell.set_visible(id, 1);
            self.ready = true;
        }
    }

    /// The scale of the outputs the surface is on, the largest, where the
    /// compositor does not say the surface's own.
    ///
    /// Without a viewport the scale stays as it was opened at: a buffer
    /// must be a whole multiple of it, and one of the size before could be
    /// presented after it changed, which ends the connection.
    fn follow_outputs(&mut self) {
        if !self.sized || self.fractional.is_some() || self.viewport.is_none() {
            return;
        }
        let largest = self
            .outputs
            .iter()
            .filter(|o| o.entered)
            .map(|o| o.scale.clamp(1, 16) as u32 * ONE)
            .max();
        if let Some(scale) = largest {
            self.set(self.logical, scale);
        }
    }
}

/// Waits up to `wait` for something from the compositor, or for `woken` to be
/// readable, and answers the first. Whether the second is.
pub(crate) fn step<S>(
    queue: &mut EventQueue<S>,
    app: &mut S,
    connection: &Connection,
    woken: Option<&OwnedFd>,
    wait: Duration,
) -> Result<bool, String> {
    if queue.dispatch_pending(app).map_err(|e| e.to_string())? > 0 {
        return Ok(false);
    }
    let full = match connection.flush() {
        Ok(()) => false,
        // The compositor is behind: the rest goes when there is room.
        Err(wayland_client::backend::WaylandError::Io(e))
            if e.kind() == std::io::ErrorKind::WouldBlock =>
        {
            true
        }
        // What it said before it hung up, why perhaps, is still to be read.
        Err(e) => {
            if let Some(reading) = queue.prepare_read() {
                let _ = reading.read();
            }
            let _ = queue.dispatch_pending(app);
            return Err(e.to_string());
        }
    };
    // Another thread, the driver's, reads the connection too: each says
    // when it is to, and one reads for all.
    let Some(reading) = queue.prepare_read() else {
        return Ok(false);
    };
    let fd = reading.connection_fd();
    let mut on = PollFlags::IN;
    if full {
        on |= PollFlags::OUT;
    }
    let mut fds = vec![PollFd::new(&fd, on)];
    if let Some(woken) = woken {
        fds.push(PollFd::from_borrowed_fd(woken.as_fd(), PollFlags::IN));
    }
    let wait = Timespec {
        tv_sec: wait.as_secs() as _,
        tv_nsec: wait.subsec_nanos() as _,
    };
    match poll(&mut fds, Some(&wait)) {
        Ok(_) | Err(rustix::io::Errno::INTR) => {}
        Err(e) => return Err(e.to_string()),
    }
    let woken = fds.get(1).is_some_and(|fd| !fd.revents().is_empty());
    let readable = fds.first().is_some_and(|fd| {
        fd.revents()
            .intersects(PollFlags::IN | PollFlags::HUP | PollFlags::ERR)
    });
    drop(fds);
    if readable {
        match reading.read() {
            Ok(_) => {}
            Err(wayland_client::backend::WaylandError::Io(e))
                if e.kind() == std::io::ErrorKind::WouldBlock => {}
            Err(e) => return Err(e.to_string()),
        }
    }
    queue.dispatch_pending(app).map_err(|e| e.to_string())?;
    Ok(woken)
}

/// Why the connection ended: what the compositor said, if it did.
pub(crate) fn said(connection: &Connection, otherwise: &str) -> String {
    let Some(e) = connection.protocol_error() else {
        return otherwise.to_owned();
    };
    if (e.object_interface.as_str(), e.code) == ("ivi_application", 1) {
        return "another surface has the ivi surface ID asked for".into();
    }
    // libwayland prints the message and does not hand it on.
    let message = match e.message.as_str() {
        "" => String::new(),
        message => format!(": {message}"),
    };
    format!(
        "it refused a request on {} with code {}{message}",
        e.object_interface, e.code
    )
}

/// The clock of `clockid_t` `id`, of those a compositor says times by.
fn clock(id: u32) -> Option<ClockId> {
    Some(match id {
        1 => ClockId::Monotonic,
        4 => ClockId::MonotonicRaw,
        6 => ClockId::MonotonicCoarse,
        7 => ClockId::Boottime,
        _ => return None,
    })
}

impl Dispatch<wl_registry::WlRegistry, GlobalListContents> for App {
    fn event(
        app: &mut App,
        registry: &wl_registry::WlRegistry,
        event: wl_registry::Event,
        _: &GlobalListContents,
        _: &Connection,
        _: &QueueHandle<App>,
    ) {
        match event {
            wl_registry::Event::Global {
                name,
                interface,
                version,
            } => match interface.as_str() {
                "wl_output" => app.output(registry, name, version),
                "wl_seat" => app.seats.add(registry, name, version),
                _ => {}
            },
            wl_registry::Event::GlobalRemove { name } => {
                app.seats.remove(name);
                if let Some(i) = app.outputs.iter().position(|o| o.global == name) {
                    let gone = app.outputs.remove(i);
                    if gone.output.version() >= 3 {
                        gone.output.release();
                    }
                    app.follow_outputs();
                }
            }
            _ => {}
        }
    }
}

impl Dispatch<WlOutput, ()> for App {
    fn event(
        app: &mut App,
        output: &WlOutput,
        event: wl_output::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<App>,
    ) {
        let Some(known) = app.outputs.iter_mut().find(|o| &o.output == output) else {
            return;
        };
        match event {
            wl_output::Event::Geometry {
                transform: WEnum::Value(transform),
                ..
            } => {
                use wl_output::Transform;
                known.turned = matches!(
                    transform,
                    Transform::_90 | Transform::_270 | Transform::Flipped90 | Transform::Flipped270
                );
            }
            wl_output::Event::Name { name } => known.name = Some(name),
            wl_output::Event::Scale { factor } => {
                known.scale = factor;
                // An output below 2 has no end of its description.
                app.follow_outputs();
            }
            wl_output::Event::Mode {
                flags: WEnum::Value(flags),
                width,
                height,
                refresh,
            } if flags.contains(wl_output::Mode::Current) => {
                known.mode = Some((width, height, refresh));
            }
            _ => {}
        }
    }
}

impl Dispatch<WlSurface, ()> for App {
    fn event(
        app: &mut App,
        surface: &WlSurface,
        event: wl_surface::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<App>,
    ) {
        if surface != &app.surface {
            return;
        }
        let (on, entered) = match &event {
            wl_surface::Event::Enter { output } => (output, true),
            wl_surface::Event::Leave { output } => (output, false),
            _ => return,
        };
        // Each bind of an output is an object of its own, the driver's too.
        if let Some(known) = app.outputs.iter_mut().find(|o| &o.output == on) {
            known.entered = entered;
            app.follow_outputs();
        }
    }
}

impl Dispatch<WpFractionalScaleV1, ()> for App {
    fn event(
        app: &mut App,
        _: &WpFractionalScaleV1,
        event: wp_fractional_scale_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<App>,
    ) {
        if let wp_fractional_scale_v1::Event::PreferredScale { scale } = event {
            if (1..=16 * ONE).contains(&scale) {
                app.scaled = true;
                if !app.sized {
                    app.scale = scale;
                    return;
                }
                // Not yet shown: the size is still the one asked for, in
                // pixels, which is another in logical ones.
                if !app.ready && app.logical == app.wanted {
                    let (width, height) = app.shared.size();
                    app.wanted = (logical(width, scale), logical(height, scale));
                    app.logical = app.wanted;
                    app.scale = scale;
                    app.lay_out();
                } else {
                    app.set(app.logical, scale);
                }
            }
        }
    }
}

impl Dispatch<WpPresentation, ()> for App {
    fn event(
        app: &mut App,
        _: &WpPresentation,
        event: wp_presentation::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<App>,
    ) {
        if let wp_presentation::Event::ClockId { clk_id } = event {
            app.clock = clock(clk_id);
        }
    }
}

impl Dispatch<WpPresentationFeedback, ()> for App {
    fn event(
        app: &mut App,
        _: &WpPresentationFeedback,
        event: wp_presentation_feedback::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<App>,
    ) {
        match event {
            wp_presentation_feedback::Event::Presented {
                tv_sec_hi,
                tv_sec_lo,
                tv_nsec,
                refresh,
                ..
            } => {
                app.ask_at = Some(Instant::now() + BLANK_EVERY);
                let Some(clock) = app.clock else { return };
                let read = clock_gettime(clock);
                let now = Instant::now();
                let read = Duration::new(read.tv_sec as u64, read.tv_nsec as u32);
                let at = Duration::new(
                    u64::from(tv_sec_hi) << 32 | u64::from(tv_sec_lo),
                    tv_nsec.min(999_999_999),
                );
                let period = Duration::from_nanos(u64::from(refresh));
                if let Some(vblank) = Vblank::new(at, period, read, now) {
                    app.tell(Event::Vblank(vblank));
                }
            }
            // Never shown, another frame having come first: the next is
            // asked.
            wp_presentation_feedback::Event::Discarded => app.ask_at = Some(Instant::now()),
            _ => {}
        }
    }
}

impl Dispatch<XdgWmBase, ()> for App {
    fn event(
        _: &mut App,
        base: &XdgWmBase,
        event: xdg_wm_base::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<App>,
    ) {
        if let xdg_wm_base::Event::Ping { serial } = event {
            base.pong(serial);
        }
    }
}

impl Dispatch<XdgToplevel, ()> for App {
    fn event(
        app: &mut App,
        _: &XdgToplevel,
        event: xdg_toplevel::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<App>,
    ) {
        match event {
            xdg_toplevel::Event::Configure {
                width,
                height,
                states,
            } => {
                let suspended = states.chunks_exact(4).any(|state| {
                    <[u8; 4]>::try_from(state).is_ok_and(|s| {
                        u32::from_ne_bytes(s) == u32::from(xdg_toplevel::State::Suspended)
                    })
                });
                app.pending = Some(Pending {
                    width,
                    height,
                    suspended,
                });
            }
            xdg_toplevel::Event::Close => app.tell(Event::CloseRequested),
            _ => {}
        }
    }
}

impl Dispatch<XdgSurface, ()> for App {
    fn event(
        app: &mut App,
        surface: &XdgSurface,
        event: xdg_surface::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<App>,
    ) {
        let xdg_surface::Event::Configure { serial } = event else {
            return;
        };
        let Some(pending) = app.pending.take() else {
            surface.ack_configure(serial);
            app.ready = true;
            return;
        };
        // A side of zero is the window's to say.
        let side = |said: i32, own: i32| if said > 0 { said } else { own };
        let size = (
            side(pending.width, app.wanted.0),
            side(pending.height, app.wanted.1),
        );
        if app.ready {
            app.set(size, app.scale);
        } else {
            app.logical = size;
            app.lay_out();
            app.ready = true;
        }
        let was = app
            .shared
            .minimized
            .swap(pending.suspended, Ordering::AcqRel);
        match (was, pending.suspended) {
            (false, true) => app.tell(Event::Minimized),
            (true, false) => app.tell(Event::Restored),
            _ => {}
        }
        // Last: a frame the raster thread presents from here on is taken
        // for an answer to this, and is shown at the new size.
        surface.ack_configure(serial);
    }
}

impl Dispatch<AglShell, ()> for App {
    fn event(
        app: &mut App,
        _: &AglShell,
        event: agl_shell::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<App>,
    ) {
        match event {
            agl_shell::Event::BoundOk => app.bound = Some(true),
            agl_shell::Event::BoundFail => app.bound = Some(false),
            // Of other applications, which are a home screen's to follow.
            _ => {}
        }
    }
}

impl Dispatch<IviSurface, ()> for App {
    fn event(
        app: &mut App,
        _: &IviSurface,
        event: ivi_surface::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<App>,
    ) {
        let ivi_surface::Event::Configure { width, height } = event;
        if width > 0 && height > 0 {
            app.set((width, height), app.scale);
        }
    }
}

impl Dispatch<WlSimpleShell, ()> for App {
    fn event(
        app: &mut App,
        shell: &WlSimpleShell,
        event: wl_simple_shell::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<App>,
    ) {
        let wl_simple_shell::Event::SurfaceId {
            surface,
            surfaceId: id,
        } = event
        else {
            return;
        };
        if surface != app.surface {
            return;
        }
        app.simple = Some((shell.clone(), id));
        app.lay_out_simple();
    }
}

delegate_noop!(App: ignore WlCompositor);
delegate_noop!(App: ignore WpViewporter);
delegate_noop!(App: ignore WpViewport);
delegate_noop!(App: ignore WpFractionalScaleManagerV1);
delegate_noop!(App: ignore ZxdgDecorationManagerV1);
delegate_noop!(App: ignore ZxdgToplevelDecorationV1);
delegate_noop!(App: ignore IviApplication);

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sizes_go_to_pixels_and_back() {
        // The protocol's own example: halves away from zero.
        assert_eq!(physical(100, 150), 125);
        assert_eq!(physical(1, 180), 2);
        assert_eq!(logical(1280, 2 * ONE), 640);
        assert_eq!(logical(1281, 2 * ONE), 641);
        for scale in [ONE, 150, 180, 2 * ONE, 3 * ONE] {
            for side in [1, 37, 800, 1921] {
                assert_eq!(
                    logical(physical(side, scale), scale),
                    side,
                    "{side} at {scale}"
                );
            }
        }
        for (side, scale) in [(i32::MAX, 16), (1 << 28, 16), (1_431_655_766, 3)] {
            assert_eq!(physical(side, scale * ONE), MAX_SIDE);
        }
        assert_eq!((physical(0, ONE), logical(0, ONE)), (1, 1));
    }

    #[test]
    fn a_blank_is_placed_by_the_clock_it_was_told_by() {
        let now = Instant::now();
        let ms = Duration::from_millis;
        let period = Duration::from_nanos(16_666_667);
        let past = Vblank::new(ms(5_000), period, ms(5_004), now).unwrap();
        assert_eq!(now - past.at, ms(4));
        assert!((past.hz - 60.0).abs() < 0.01);
        let coming = Vblank::new(ms(5_010), period, ms(5_004), now).unwrap();
        assert_eq!(coming.at - now, ms(6));
        assert_eq!(Vblank::new(ms(1), Duration::ZERO, ms(2), now), None);
    }
}
