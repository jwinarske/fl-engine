//! The seats' mice, touchpads, touch screens and keyboards, over the window
//! and while it has them: told as [`Event`]s, and the cursor shown.
//!
//! Every seat's are the window's. A vehicle's compositor may have a seat for
//! each of its screens, and which one a user is at is not the client's to
//! know. Each finger is its own whichever screen it is on, but the mice are
//! one mouse to the framework and the keyboards one keyboard: two seats that
//! drag at once end each other's.

use std::fs::File;
use std::os::fd::OwnedFd;
use std::os::unix::fs::FileExt;
use std::sync::mpsc::Sender;
use std::time::{Duration, Instant};

use fl_input::pointer::button;
use fl_input::xkb::XkbKey;
use wayland_client::globals::GlobalList;
use wayland_client::protocol::{
    wl_buffer::WlBuffer,
    wl_callback::{self, WlCallback},
    wl_compositor::WlCompositor,
    wl_keyboard::{self, WlKeyboard},
    wl_pointer::{self, WlPointer},
    wl_registry::WlRegistry,
    wl_seat::{self, WlSeat},
    wl_shm::WlShm,
    wl_shm_pool::WlShmPool,
    wl_surface::WlSurface,
    wl_touch::{self, WlTouch},
};
use wayland_client::{delegate_noop, Connection, Dispatch, Proxy, QueueHandle, WEnum};
use wayland_protocols::wp::cursor_shape::v1::client::{
    wp_cursor_shape_device_v1::WpCursorShapeDeviceV1,
    wp_cursor_shape_manager_v1::WpCursorShapeManagerV1,
};
use wayland_protocols::wp::pointer_gestures::zv1::client::{
    zwp_pointer_gesture_pinch_v1::{self, ZwpPointerGesturePinchV1},
    zwp_pointer_gestures_v1::ZwpPointerGesturesV1,
};
use wayland_protocols::wp::viewporter::client::{
    wp_viewport::WpViewport, wp_viewporter::WpViewporter,
};

use crate::clipboard::Clipboard;
use crate::cursor::{shape, Theme};
use crate::ime::Inputs;
use crate::keymap::{character, keycode_of, unmapped, Keymap, Layout};
use crate::window::{App, Event};

/// The kernel's codes of a mouse's buttons, which the protocol says.
const BTN_LEFT: u32 = 0x110;
const BTN_RIGHT: u32 = 0x111;
const BTN_MIDDLE: u32 = 0x112;
const BTN_SIDE: u32 = 0x113;
const BTN_EXTRA: u32 = 0x114;
const BTN_FORWARD: u32 = 0x115;
const BTN_BACK: u32 = 0x116;

/// XKB keycodes are evdev codes plus this.
const EVDEV_OFFSET: u32 = 8;

/// A compositor's scroll distance to GDK's scroll delta, as GDK divides it.
const SCROLL: f64 = 10.0;

/// A key's repeat where the compositor does not say one: what a board's has
/// (fl-platform-kms).
const REPEAT: Repeat = Repeat {
    delay: Duration::from_millis(600),
    every: Duration::from_millis(40),
};

/// The largest keymap read: those there are take a hundred kilobytes or so.
const MAX_KEYMAP: u32 = 16 << 20;

/// Fingers followed at once on a screen, as on a board's (fl-platform-kms).
const MAX_FINGERS: usize = 64;

/// What a finger on a touch screen did.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Touch {
    Down,
    Moved,
    Up,
    /// The compositor took the gesture for its own: it is given up, not
    /// finished.
    Canceled,
}

/// What two fingers on a touchpad do beside scrolling.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Pinch {
    Began,
    /// The fingers are now `scale` times as far apart as when they began,
    /// and have turned `turned` radians clockwise since the last.
    Changed {
        scale: f64,
        turned: f64,
    },
    Ended,
}

#[derive(Clone, Copy)]
struct Repeat {
    delay: Duration,
    every: Duration,
}

/// A scroll's parts, until its frame ends.
#[derive(Default)]
struct Scroll {
    /// Horizontal and vertical, each.
    distance: [f64; 2],
    notches: [f64; 2],
    stopped: [bool; 2],
    finger: bool,
}

struct Pointer {
    pointer: WlPointer,
    /// What names the cursor, where the compositor has that.
    shape: Option<WpCursorShapeDeviceV1>,
    pinch: Option<ZwpPointerGesturePinchV1>,
    /// What shows the theme's cursor otherwise, once one is.
    picture: Option<(WlSurface, Option<WpViewport>)>,
    /// When an animated one's next image is shown, and which.
    next: Option<(Instant, usize)>,
    /// It is over the window, since the event of this serial.
    over: Option<u32>,
    /// In logical pixels, as the protocol says it: the scale may change with
    /// the mouse still.
    at: (f64, f64),
    /// The buttons down, as GDK numbers them.
    held: Vec<u32>,
    scroll: Scroll,
    /// Two fingers' scroll, and their pinch, are under way.
    panning: bool,
    pinching: bool,
}

struct Keyboard {
    keyboard: WlKeyboard,
    /// `None` until one that can be read is given.
    keymap: Option<Keymap>,
    layout: Layout,
    /// The window has it.
    focused: bool,
    /// The keys down, oldest first.
    held: Vec<u16>,
    /// `None` for no repeating, or the compositor's own.
    repeat: Option<Repeat>,
    repeating: Option<Repeating>,
    /// Counts the keys that began to repeat.
    turn: u64,
}

/// The key that is repeating, and when it does next: `None` while the
/// compositor is asked whether it has come up by now.
struct Repeating {
    keycode: u16,
    at: Option<Instant>,
}

/// Which key's repeat the compositor is asked about.
pub(crate) struct Asked {
    seat: u32,
    turn: u64,
}

struct Screen {
    touch: WlTouch,
    /// The fingers down: the compositor's number for each, the window's, and
    /// where it last was, in logical pixels.
    fingers: Vec<(i32, u32, f64, f64)>,
}

struct Seat {
    /// The registry's name of it.
    global: u32,
    seat: WlSeat,
    pointer: Option<Pointer>,
    keyboard: Option<Keyboard>,
    screen: Option<Screen>,
}

/// The window's seats, and what their cursors are shown with.
pub(crate) struct Seats {
    pub(crate) clipboard: Clipboard,
    pub(crate) inputs: Inputs,
    events: Sender<Event>,
    handle: QueueHandle<App>,
    compositor: WlCompositor,
    viewporter: Option<WpViewporter>,
    shapes: Option<WpCursorShapeManagerV1>,
    gestures: Option<ZwpPointerGesturesV1>,
    theme: Option<Theme>,
    seats: Vec<Seat>,
    /// The cursor wanted, by a theme's name or `none`.
    cursor: String,
    /// The window's, in 120ths.
    scale: u32,
    /// The layout last told.
    layout: Layout,
    /// Counts the fingers there have been.
    fingers: u32,
    /// A keymap that could not be read has been said.
    said: bool,
}

impl Seats {
    pub(crate) fn new(
        globals: &GlobalList,
        connection: &Connection,
        handle: &QueueHandle<App>,
        compositor: WlCompositor,
        viewporter: Option<WpViewporter>,
        surface: &WlSurface,
        events: Sender<Event>,
    ) -> Seats {
        let shapes: Option<WpCursorShapeManagerV1> = globals.bind(handle, 1..=1, ()).ok();
        // The theme's, only where the compositor has not its own.
        let theme = match &shapes {
            Some(_) => None,
            None => globals.bind::<WlShm, _, _>(handle, 1..=1, ()).ok(),
        };
        let mut seats = Seats {
            clipboard: Clipboard::new(globals, handle, connection),
            inputs: Inputs::new(globals, handle, surface.clone(), events.clone()),
            events,
            handle: handle.clone(),
            compositor,
            viewporter,
            shapes,
            gestures: globals.bind(handle, 1..=2, ()).ok(),
            theme: theme.map(Theme::new),
            seats: Vec::new(),
            cursor: fl_input::FALLBACK_CURSOR.into(),
            scale: 120,
            layout: Layout::default(),
            fingers: 0,
            said: false,
        };
        for global in globals.contents().clone_list() {
            if global.interface == "wl_seat" {
                seats.add(globals.registry(), global.name, global.version);
            }
        }
        seats
    }

    pub(crate) fn add(&mut self, registry: &WlRegistry, global: u32, version: u32) {
        let seat: WlSeat = registry.bind(global, version.min(10), &self.handle, global);
        self.clipboard.add(global, &seat);
        self.inputs.add(global, &seat);
        self.seats.push(Seat {
            global,
            seat,
            pointer: None,
            keyboard: None,
            screen: None,
        });
    }

    /// The seat of the registry's name `global`, if it was one, is gone.
    pub(crate) fn remove(&mut self, global: u32) {
        let Some(at) = self.seats.iter().position(|s| s.global == global) else {
            return;
        };
        self.offers(global, wl_seat::Capability::empty());
        self.clipboard.remove(global);
        self.inputs.remove(global);
        let seat = self.seats.swap_remove(at).seat;
        if seat.version() >= 5 {
            seat.release();
        }
    }

    /// The window is closing: what its cursors are shown with goes first.
    pub(crate) fn close(&mut self) {
        while let Some(global) = self.seats.first().map(|s| s.global) {
            self.remove(global);
        }
        self.clipboard.close();
        self.inputs.close();
    }

    fn tell(&self, event: Event) {
        // To no one, once they are no longer read.
        let _ = self.events.send(event);
    }

    fn seat(&mut self, global: u32) -> Option<&mut Seat> {
        self.seats.iter_mut().find(|s| s.global == global)
    }

    fn pointer(&mut self, seat: u32) -> Option<&mut Pointer> {
        self.seat(seat)?.pointer.as_mut()
    }

    fn keyboard(&mut self, seat: u32) -> Option<&mut Keyboard> {
        self.seat(seat)?.keyboard.as_mut()
    }

    /// The devices a seat has now: those new are taken, and those gone are
    /// let go, with what was held on them.
    fn offers(&mut self, global: u32, has: wl_seat::Capability) {
        let (handle, shapes, gestures) = (
            self.handle.clone(),
            self.shapes.clone(),
            self.gestures.clone(),
        );
        let Some(seat) = self.seat(global) else {
            return;
        };
        if has.contains(wl_seat::Capability::Pointer) {
            if seat.pointer.is_none() {
                let pointer = seat.seat.get_pointer(&handle, global);
                seat.pointer = Some(Pointer {
                    shape: shapes.map(|s| s.get_pointer(&pointer, &handle, ())),
                    pinch: gestures.map(|g| g.get_pinch_gesture(&pointer, &handle, global)),
                    pointer,
                    picture: None,
                    next: None,
                    over: None,
                    at: (0.0, 0.0),
                    held: Vec::new(),
                    scroll: Scroll::default(),
                    panning: false,
                    pinching: false,
                });
            }
        } else {
            self.mouse_left(global);
            if let Some(gone) = self.seat(global).and_then(|s| s.pointer.take()) {
                if let Some(shape) = gone.shape {
                    shape.destroy();
                }
                if let Some(pinch) = gone.pinch {
                    pinch.destroy();
                }
                if gone.pointer.version() >= 3 {
                    gone.pointer.release();
                }
                if let Some((surface, viewport)) = gone.picture {
                    if let Some(viewport) = viewport {
                        viewport.destroy();
                    }
                    surface.destroy();
                }
            }
        }
        let Some(seat) = self.seat(global) else {
            return;
        };
        if has.contains(wl_seat::Capability::Keyboard) {
            if seat.keyboard.is_none() {
                let keyboard = seat.seat.get_keyboard(&handle, global);
                seat.keyboard = Some(Keyboard {
                    // Below 4 it does not say how its keys repeat.
                    repeat: (keyboard.version() < 4).then_some(REPEAT),
                    keyboard,
                    keymap: None,
                    layout: Layout::default(),
                    focused: false,
                    held: Vec::new(),
                    repeating: None,
                    turn: 0,
                });
            }
        } else {
            self.keys_left(global);
            if let Some(gone) = self.seat(global).and_then(|s| s.keyboard.take()) {
                if gone.keyboard.version() >= 3 {
                    gone.keyboard.release();
                }
            }
        }
        let Some(seat) = self.seat(global) else {
            return;
        };
        if has.contains(wl_seat::Capability::Touch) {
            if seat.screen.is_none() {
                seat.screen = Some(Screen {
                    touch: seat.seat.get_touch(&handle, global),
                    fingers: Vec::new(),
                });
            }
        } else {
            self.touches_canceled(global);
            if let Some(gone) = self.seat(global).and_then(|s| s.screen.take()) {
                if gone.touch.version() >= 3 {
                    gone.touch.release();
                }
            }
        }
    }

    /// A position on the window, in its physical pixels at the scale it is
    /// now.
    fn physical(&self, (x, y): (f64, f64)) -> (f64, f64) {
        let scale = f64::from(self.scale) / 120.0;
        (x * scale, y * scale)
    }

    // The mouse and the touchpad.

    fn mouse(&mut self, global: u32, event: &wl_pointer::Event, window: &WlSurface) {
        use wl_pointer::{Axis, AxisSource, ButtonState, Event as E};
        let axis = |axis: &WEnum<Axis>| match axis {
            WEnum::Value(Axis::HorizontalScroll) => Some(0),
            WEnum::Value(Axis::VerticalScroll) => Some(1),
            _ => None,
        };
        if let E::Enter {
            serial,
            surface,
            surface_x,
            surface_y,
        } = event
        {
            if surface == window {
                if let Some(pointer) = self.pointer(global) {
                    pointer.over = Some(*serial);
                }
                // What is shown as it enters is not said until this.
                self.show_cursor(global);
                self.moved(global, *surface_x, *surface_y);
            }
            return;
        }
        if let E::Button { serial, state, .. } = event {
            self.clipboard.done(global, *serial);
            if *state == WEnum::Value(ButtonState::Pressed) {
                self.inputs.at_window(global, true);
            }
        }
        // Of a surface that is not the window's, or no longer.
        let Some(pointer) = self.pointer(global).filter(|p| p.over.is_some()) else {
            return;
        };
        let at = pointer.at;
        match event {
            E::Leave { .. } => self.mouse_left(global),
            E::Motion {
                surface_x,
                surface_y,
                ..
            } => self.moved(global, *surface_x, *surface_y),
            E::Button { button, state, .. } => {
                let which = match *button {
                    BTN_LEFT => button::PRIMARY,
                    BTN_MIDDLE => button::MIDDLE,
                    BTN_RIGHT => button::SECONDARY,
                    BTN_SIDE | BTN_BACK => button::BACK,
                    BTN_EXTRA | BTN_FORWARD => button::FORWARD,
                    _ => return,
                };
                let pressed = *state == WEnum::Value(ButtonState::Pressed);
                let held = pointer.held.iter().position(|b| *b == which);
                match (pressed, held) {
                    (true, None) => pointer.held.push(which),
                    (false, Some(i)) => {
                        pointer.held.remove(i);
                    }
                    // Nothing new: two of the kernel's are one of these.
                    _ => return,
                }
                let (x, y) = self.physical(at);
                self.tell(Event::MouseButton {
                    button: which,
                    pressed,
                    x,
                    y,
                });
            }
            E::Axis {
                axis: of, value, ..
            } => {
                if let Some(of) = axis(of) {
                    pointer.scroll.distance[of] += finite(*value);
                    // Below 5 nothing ends a frame: each is one.
                    if pointer.pointer.version() < 5 {
                        self.scrolled(global);
                    }
                }
            }
            E::AxisSource { axis_source } => {
                pointer.scroll.finger = *axis_source == WEnum::Value(AxisSource::Finger);
            }
            E::AxisDiscrete { axis: of, discrete } => {
                if let Some(of) = axis(of) {
                    pointer.scroll.notches[of] += f64::from(*discrete);
                }
            }
            E::AxisValue120 { axis: of, value120 } => {
                if let Some(of) = axis(of) {
                    pointer.scroll.notches[of] += f64::from(*value120) / 120.0;
                }
            }
            E::AxisStop { axis: of, .. } => {
                if let Some(of) = axis(of) {
                    pointer.scroll.stopped[of] = true;
                }
            }
            E::Frame => self.scrolled(global),
            _ => {}
        }
    }

    fn moved(&mut self, global: u32, x: f64, y: f64) {
        let at = (finite(x), finite(y));
        if let Some(pointer) = self.pointer(global) {
            pointer.at = at;
            let (x, y) = self.physical(at);
            self.tell(Event::MouseMoved { x, y });
        }
    }

    /// What the frame that has ended scrolled.
    fn scrolled(&mut self, global: u32) {
        let Some(pointer) = self.pointer(global) else {
            return;
        };
        let scroll = std::mem::take(&mut pointer.scroll);
        let at = pointer.at;
        // Notches where they are said, which a wheel's distance is another
        // number of on each compositor.
        let delta = if scroll.notches == [0.0; 2] {
            scroll.distance.map(|d| d / SCROLL)
        } else {
            scroll.notches
        };
        let was = pointer.panning;
        let moves = delta != [0.0; 2];
        // A pan ends as a direction stops and the other has nothing to say:
        // both do, as the fingers lift.
        let stops = scroll.stopped != [false; 2] && !moves;
        if scroll.finger || was {
            pointer.panning = !stops && (was || moves);
        }
        let (x, y) = self.physical(at);
        if moves {
            self.tell(Event::Scroll {
                x,
                y,
                delta_x: delta[0],
                delta_y: delta[1],
                touchpad: scroll.finger,
            });
            if scroll.finger && scroll.stopped == [true; 2] {
                self.pan_ended(global);
            }
        } else if stops && was {
            self.tell(Event::ScrollEnded { x, y });
        }
    }

    fn pan_ended(&mut self, global: u32) {
        if let Some(pointer) = self.pointer(global).filter(|p| p.panning) {
            pointer.panning = false;
            let at = pointer.at;
            let (x, y) = self.physical(at);
            self.tell(Event::ScrollEnded { x, y });
        }
    }

    fn pinched(&mut self, global: u32, event: &zwp_pointer_gesture_pinch_v1::Event) {
        use zwp_pointer_gesture_pinch_v1::Event as E;
        let Some(pointer) = self.pointer(global).filter(|p| p.over.is_some()) else {
            return;
        };
        let pinch = match event {
            E::Begin { .. } if !pointer.pinching => Pinch::Began,
            E::Update {
                scale, rotation, ..
            } if pointer.pinching => Pinch::Changed {
                scale: finite(*scale),
                turned: finite(*rotation).to_radians(),
            },
            E::End { .. } if pointer.pinching => Pinch::Ended,
            _ => return,
        };
        pointer.pinching = pinch != Pinch::Ended;
        let at = pointer.at;
        // The scroll its fingers may have begun with is over.
        if pinch == Pinch::Began {
            self.pan_ended(global);
        }
        let (x, y) = self.physical(at);
        self.tell(Event::Pinch { pinch, x, y });
    }

    /// The mouse is no longer over the window, or is gone. What is held on
    /// it is let go: its release is told to another, or no one. The
    /// compositor keeps a drag the window's own, beyond its edges too, so
    /// this is none.
    fn mouse_left(&mut self, global: u32) {
        self.pan_ended(global);
        let Some(pointer) = self.pointer(global).filter(|p| p.over.is_some()) else {
            return;
        };
        pointer.over = None;
        pointer.next = None;
        pointer.scroll = Scroll::default();
        let at = pointer.at;
        let held = std::mem::take(&mut pointer.held);
        let pinching = std::mem::take(&mut pointer.pinching);
        let (x, y) = self.physical(at);
        if pinching {
            self.tell(Event::Pinch {
                pinch: Pinch::Ended,
                x,
                y,
            });
        }
        for button in held {
            self.tell(Event::MouseButton {
                button,
                pressed: false,
                x,
                y,
            });
        }
        self.tell(Event::MouseLeft);
    }

    // The cursor.

    /// The cursor is to be `name` from now.
    pub(crate) fn set_cursor(&mut self, name: String) {
        if self.cursor != name {
            self.cursor = name;
            self.show_cursors();
        }
    }

    /// The window is at this scale, and what is on it.
    pub(crate) fn set_scale(&mut self, scale: u32) {
        if self.scale != scale {
            self.scale = scale;
            self.inputs.set_scale(scale);
            self.show_cursors();
        }
    }

    fn show_cursors(&mut self) {
        let seats: Vec<u32> = self.seats.iter().map(|s| s.global).collect();
        for seat in seats {
            self.show_cursor(seat);
        }
    }

    /// Shows the cursor wanted, if the seat's mouse is over the window.
    fn show_cursor(&mut self, global: u32) {
        let Some(pointer) = self.pointer(global) else {
            return;
        };
        pointer.next = None;
        let Some(serial) = pointer.over else { return };
        let mouse = pointer.pointer.clone();
        let device = pointer.shape.clone();
        if self.cursor == "none" {
            mouse.set_cursor(serial, None, 0, 0);
        } else if let Some(device) = device {
            let shape = shape(&self.cursor).or_else(|| shape(fl_input::FALLBACK_CURSOR));
            if let Some(shape) = shape {
                device.set_shape(serial, shape);
            }
        } else {
            self.show_picture(global, 0);
        }
    }

    /// Shows an image of the theme's cursor, and says when the next of an
    /// animated one is due.
    fn show_picture(&mut self, global: u32, which: usize) {
        // A size of its own only a viewport can give it.
        let scale = if self.viewporter.is_some() {
            self.scale
        } else {
            120
        };
        let (Some(theme), Some(pointer)) = (
            self.theme.as_mut(),
            self.seats
                .iter_mut()
                .find(|s| s.global == global)
                .and_then(|s| s.pointer.as_mut()),
        ) else {
            return;
        };
        let Some(serial) = pointer.over else { return };
        let images = theme.images(&self.cursor, scale, &self.handle);
        // With no theme there is no cursor to show: the compositor's last
        // stays.
        let Some(image) = images.get(which) else {
            return;
        };
        let (surface, viewport) = pointer.picture.get_or_insert_with(|| {
            let surface = self.compositor.create_surface(&self.handle, ());
            let viewport = self
                .viewporter
                .as_ref()
                .map(|v| v.get_viewport(&surface, &self.handle, ()));
            (surface, viewport)
        });
        surface.attach(Some(&image.buffer), 0, 0);
        if let Some(viewport) = viewport {
            viewport.set_destination(image.size.0, image.size.1);
        }
        surface.damage(0, 0, i32::MAX, i32::MAX);
        surface.commit();
        // Once for each cursor: its other images are the same size.
        if which == 0 {
            pointer
                .pointer
                .set_cursor(serial, Some(surface), image.hot.0, image.hot.1);
        }
        pointer.next = (images.len() > 1).then(|| {
            let shown = image.delay.max(Duration::from_millis(10));
            (Instant::now() + shown, (which + 1) % images.len())
        });
    }

    // The keyboard.

    fn keyed(&mut self, global: u32, event: wl_keyboard::Event, window: &WlSurface) {
        use wl_keyboard::{Event as E, KeyState, KeymapFormat};
        match event {
            E::Keymap { format, fd, size } => {
                let keymap = if format == WEnum::Value(KeymapFormat::XkbV1) {
                    read_keymap(fd, size)
                        .map_err(|e| e.to_string())
                        .and_then(|text| Keymap::new(&text).map_err(str::to_owned))
                } else {
                    Err("it is of no format known here".into())
                };
                if let (Err(why), false) = (&keymap, self.said) {
                    self.said = true;
                    eprintln!(
                        "fl-platform-wayland: the compositor's keymap: {why}; \
                         keys are told by their place, and type nothing"
                    );
                }
                if let Some(keyboard) = self.keyboard(global) {
                    keyboard.keymap = keymap.ok();
                    keyboard.layout = keyboard
                        .keymap
                        .as_ref()
                        .map_or_else(Layout::default, Keymap::layout);
                }
                // Not that of a keyboard beside the one in use.
                let in_use = |s: &Seat| s.keyboard.as_ref().is_some_and(|k| k.focused);
                let own = self.seat(global).is_some_and(|s| in_use(s));
                if own || !self.seats.iter().any(in_use) {
                    self.tell_layout(global);
                }
            }
            E::Enter { surface, .. } if &surface == window => {
                // Its modifiers are told next, and after those its keys. One
                // already down is another window's, until it comes up.
                let state = self.keyboard(global).map_or(0, |keyboard| {
                    keyboard.focused = true;
                    keyboard.keymap.as_ref().map_or(0, Keymap::state)
                });
                self.tell_layout(global);
                self.inputs.at_window(global, true);
                // Unless the compositor has said them already.
                if state != 0 {
                    self.tell(Event::Modifiers { state });
                }
            }
            E::Leave { .. } => self.keys_left(global),
            E::Key {
                serial, key, state, ..
            } => {
                self.clipboard.done(global, serial);
                let Some(keycode) = key
                    .checked_add(EVDEV_OFFSET)
                    .and_then(|code| u16::try_from(code).ok())
                else {
                    return;
                };
                let pressed = match state {
                    WEnum::Value(KeyState::Released) => false,
                    // Pressed, or repeated by a compositor that does that.
                    _ => true,
                };
                self.key(global, keycode, pressed);
            }
            E::Modifiers {
                mods_depressed,
                mods_latched,
                mods_locked,
                group,
                ..
            } => {
                let Some(keyboard) = self.keyboard(global) else {
                    return;
                };
                let Some(keymap) = &mut keyboard.keymap else {
                    return;
                };
                keymap.update(mods_depressed, mods_latched, mods_locked, group);
                let state = keymap.state();
                if keyboard.focused {
                    self.tell(Event::Modifiers { state });
                }
            }
            E::RepeatInfo { rate, delay } => {
                if let Some(keyboard) = self.keyboard(global) {
                    keyboard.repeat = (rate > 0).then(|| Repeat {
                        delay: Duration::from_millis(delay.max(0) as u64),
                        every: Duration::from_secs(1) / rate.clamp(1, 1000) as u32,
                    });
                    keyboard.repeating = None;
                }
            }
            _ => {}
        }
    }

    /// The layout of the keyboard in use, if it is another than was told.
    fn tell_layout(&mut self, global: u32) {
        let Some(layout) = self.keyboard(global).map(|k| k.layout.clone()) else {
            return;
        };
        if self.layout != layout {
            self.layout = layout.clone();
            self.tell(Event::LayoutChanged(layout));
        }
    }

    /// One key, and the repeating it begins or ends.
    fn key(&mut self, global: u32, keycode: u16, pressed: bool) {
        let Some(keyboard) = self.keyboard(global).filter(|k| k.focused) else {
            return;
        };
        let down = keyboard.held.contains(&keycode);
        if pressed && !down {
            keyboard.held.push(keycode);
        } else if !pressed {
            keyboard.held.retain(|k| *k != keycode);
        }
        if pressed {
            // The last key down is the one that repeats.
            if let (Some(repeat), Some(keymap)) = (keyboard.repeat, &keyboard.keymap) {
                if !down && keymap.repeats(keycode) {
                    keyboard.turn += 1;
                    keyboard.repeating = Some(Repeating {
                        keycode,
                        at: Some(Instant::now() + repeat.delay),
                    });
                }
            }
        } else if keyboard
            .repeating
            .as_ref()
            .is_some_and(|r| r.keycode == keycode)
        {
            keyboard.repeating = None;
        }
        self.tell_key(global, keycode, pressed);
    }

    fn tell_key(&mut self, global: u32, keycode: u16, pressed: bool) {
        self.tell_layout(global);
        let Some(keyboard) = self.keyboard(global) else {
            return;
        };
        let key = match &keyboard.keymap {
            Some(keymap) => keymap.key(keycode, pressed),
            // The state before it, as a keymap's is: it is among those held
            // already as it goes down, and no more as it comes up.
            None => {
                let mut held = keyboard.held.clone();
                held.retain(|k| *k != keycode);
                if !pressed {
                    held.push(keycode);
                }
                unmapped(keycode, pressed, &held)
            }
        };
        self.tell(Event::Key(key));
    }

    /// A key of an on-screen keyboard, by its keysym: the one that has it on
    /// the seat's keyboard, or on a US one. A character on none is typed.
    pub(crate) fn typed(&mut self, global: u32, keyval: u32, pressed: bool, state: u32) {
        let layout = self.keyboard(global).map(|k| k.layout.clone());
        let of = layout.as_ref().and_then(|layout| layout.keycode(keyval));
        let unicode = character(keyval);
        if let Some(keycode) = of.or_else(|| keycode_of(keyval)) {
            self.tell_layout(global);
            self.inputs.key(
                global,
                XkbKey {
                    pressed,
                    keycode,
                    keyval,
                    unicode,
                    state,
                    ..XkbKey::default()
                },
            );
        } else if let (true, Some(c)) = (pressed, char::from_u32(unicode)) {
            if !c.is_control() {
                self.inputs.character(global, c);
            }
        }
    }

    /// The window has the keyboard no more: the keys down are told up, the
    /// last first, as another is told when they are.
    fn keys_left(&mut self, global: u32) {
        let Some(keyboard) = self.keyboard(global).filter(|k| k.focused) else {
            return;
        };
        keyboard.repeating = None;
        while let Some(keycode) = self.keyboard(global).and_then(|k| k.held.pop()) {
            self.tell_key(global, keycode, false);
        }
        if let Some(keyboard) = self.keyboard(global) {
            keyboard.focused = false;
            if let Some(keymap) = &mut keyboard.keymap {
                keymap.let_go();
            }
        }
        self.inputs.at_window(global, false);
        // And a modifier that was down before it had the keyboard.
        self.tell(Event::Modifiers { state: 0 });
    }

    /// The compositor has said all it had to before the key was to repeat:
    /// it does, unless it has come up.
    fn repeated(&mut self, asked: &Asked) {
        let Some(keyboard) = self.keyboard(asked.seat) else {
            return;
        };
        let (Some(repeat), Some(repeating)) = (keyboard.repeat, &mut keyboard.repeating) else {
            return;
        };
        if keyboard.turn != asked.turn || repeating.at.is_some() {
            return;
        }
        repeating.at = Some(Instant::now() + repeat.every);
        let keycode = repeating.keycode;
        self.tell_key(asked.seat, keycode, true);
    }

    // The touch screen.

    fn touched(&mut self, global: u32, event: &wl_touch::Event, window: &WlSurface) {
        use wl_touch::Event as E;
        let (id, touch, at) = match event {
            E::Down {
                surface, id, x, y, ..
            } if surface == window => (*id, Touch::Down, Some((*x, *y))),
            E::Motion { id, x, y, .. } => (*id, Touch::Moved, Some((*x, *y))),
            E::Up { id, .. } => (*id, Touch::Up, None),
            E::Cancel => return self.touches_canceled(global),
            _ => return,
        };
        if let E::Down { serial, .. } | E::Up { serial, .. } = event {
            self.clipboard.done(global, *serial);
        }
        if touch == Touch::Down {
            self.inputs.at_window(global, true);
        }
        let at = at.map(|(x, y)| (finite(x), finite(y)));
        let next = self.fingers;
        let Some(screen) = self.seat(global).and_then(|s| s.screen.as_mut()) else {
            return;
        };
        let known = screen.fingers.iter().position(|f| f.0 == id);
        let (number, x, y) = match (touch, known, at) {
            (Touch::Down, None, Some((x, y))) if screen.fingers.len() < MAX_FINGERS => {
                screen.fingers.push((id, next, x, y));
                self.fingers = next.wrapping_add(1);
                (next, x, y)
            }
            (Touch::Moved, Some(i), Some((x, y))) => {
                let finger = &mut screen.fingers[i];
                (finger.2, finger.3) = (x, y);
                (finger.1, x, y)
            }
            // Where it was: it is not said where it came up.
            (Touch::Up, Some(i), _) => {
                let (_, number, x, y) = screen.fingers.swap_remove(i);
                (number, x, y)
            }
            _ => return,
        };
        let (x, y) = self.physical((x, y));
        self.tell(Event::Touch {
            id: number,
            touch,
            x,
            y,
        });
    }

    /// Every finger on a seat's screen is given up.
    fn touches_canceled(&mut self, global: u32) {
        let Some(screen) = self.seat(global).and_then(|s| s.screen.as_mut()) else {
            return;
        };
        for (_, id, x, y) in std::mem::take(&mut screen.fingers) {
            let (x, y) = self.physical((x, y));
            self.tell(Event::Touch {
                id,
                touch: Touch::Canceled,
                x,
                y,
            });
        }
    }

    // What is due by the clock.

    /// When [`Seats::tick`] is next to be called.
    pub(crate) fn due(&self) -> Option<Instant> {
        self.seats
            .iter()
            .flat_map(|seat| {
                let cursor = seat.pointer.as_ref().and_then(|p| Some(p.next?.0));
                let key = seat
                    .keyboard
                    .as_ref()
                    .and_then(|k| k.repeating.as_ref()?.at);
                [cursor, key]
            })
            .flatten()
            .min()
    }

    /// An animated cursor's next image, and a held key's repeat. The
    /// compositor is asked first whether the key is still down: if it was
    /// held up, the key's release may be on the way, and a key that is up
    /// does not repeat.
    pub(crate) fn tick(&mut self, now: Instant, connection: &Connection) {
        let mut pictures = Vec::new();
        for seat in &mut self.seats {
            if let Some((_, which)) = seat
                .pointer
                .as_ref()
                .and_then(|p| p.next)
                .filter(|(at, _)| *at <= now)
            {
                pictures.push((seat.global, which));
            }
            let Some(keyboard) = &mut seat.keyboard else {
                continue;
            };
            let turn = keyboard.turn;
            if let Some(repeating) = &mut keyboard.repeating {
                if repeating.at.is_some_and(|at| at <= now) {
                    repeating.at = None;
                    let seat = seat.global;
                    connection
                        .display()
                        .sync(&self.handle, Asked { seat, turn });
                }
            }
        }
        for (seat, which) in pictures {
            self.show_picture(seat, which);
        }
    }
}

/// What is no number is no distance.
fn finite(v: f64) -> f64 {
    if v.is_finite() {
        v
    } else {
        0.0
    }
}

/// The keymap's text, read and not mapped: the file may be shorter than it
/// is said to be, and a map of it would then end the process.
fn read_keymap(fd: OwnedFd, size: u32) -> std::io::Result<Vec<u8>> {
    if size > MAX_KEYMAP {
        return Err(std::io::Error::other("it is too large"));
    }
    // From its start, wherever another that has the file has read to.
    let (file, mut text, mut read) = (File::from(fd), vec![0; size as usize], 0);
    while read < text.len() {
        match file.read_at(&mut text[read..], read as u64) {
            Ok(0) => break,
            Ok(more) => read += more,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
    text.truncate(read);
    Ok(text)
}

impl Dispatch<WlSeat, u32> for App {
    fn event(
        app: &mut App,
        _: &WlSeat,
        event: wl_seat::Event,
        seat: &u32,
        _: &Connection,
        _: &QueueHandle<App>,
    ) {
        if let wl_seat::Event::Capabilities { capabilities } = event {
            let has = match capabilities {
                WEnum::Value(has) => has,
                WEnum::Unknown(bits) => wl_seat::Capability::from_bits_truncate(bits),
            };
            app.seats.offers(*seat, has);
        }
    }
}

impl Dispatch<WlPointer, u32> for App {
    fn event(
        app: &mut App,
        pointer: &WlPointer,
        event: wl_pointer::Event,
        seat: &u32,
        _: &Connection,
        _: &QueueHandle<App>,
    ) {
        // Not of one let go, whose last events may still be on the way.
        if app
            .seats
            .pointer(*seat)
            .is_some_and(|p| &p.pointer == pointer)
        {
            app.seats.mouse(*seat, &event, &app.surface);
        }
    }
}

impl Dispatch<ZwpPointerGesturePinchV1, u32> for App {
    fn event(
        app: &mut App,
        pinch: &ZwpPointerGesturePinchV1,
        event: zwp_pointer_gesture_pinch_v1::Event,
        seat: &u32,
        _: &Connection,
        _: &QueueHandle<App>,
    ) {
        if app
            .seats
            .pointer(*seat)
            .is_some_and(|p| p.pinch.as_ref() == Some(pinch))
        {
            app.seats.pinched(*seat, &event);
        }
    }
}

impl Dispatch<WlKeyboard, u32> for App {
    fn event(
        app: &mut App,
        keyboard: &WlKeyboard,
        event: wl_keyboard::Event,
        seat: &u32,
        _: &Connection,
        _: &QueueHandle<App>,
    ) {
        if app
            .seats
            .keyboard(*seat)
            .is_some_and(|k| &k.keyboard == keyboard)
        {
            app.seats.keyed(*seat, event, &app.surface);
        }
    }
}

impl Dispatch<WlTouch, u32> for App {
    fn event(
        app: &mut App,
        touch: &WlTouch,
        event: wl_touch::Event,
        seat: &u32,
        _: &Connection,
        _: &QueueHandle<App>,
    ) {
        if app
            .seats
            .seat(*seat)
            .and_then(|s| s.screen.as_ref())
            .is_some_and(|s| &s.touch == touch)
        {
            app.seats.touched(*seat, &event, &app.surface);
        }
    }
}

impl Dispatch<WlCallback, Asked> for App {
    fn event(
        app: &mut App,
        _: &WlCallback,
        event: wl_callback::Event,
        asked: &Asked,
        _: &Connection,
        _: &QueueHandle<App>,
    ) {
        if let wl_callback::Event::Done { .. } = event {
            app.seats.repeated(asked);
        }
    }
}

delegate_noop!(App: ignore WlShm);
delegate_noop!(App: ignore WlShmPool);
// A theme's images are never written to again, so when one is let go of does
// not matter.
delegate_noop!(App: ignore WlBuffer);
delegate_noop!(App: ignore WpCursorShapeManagerV1);
delegate_noop!(App: ignore WpCursorShapeDeviceV1);
delegate_noop!(App: ignore ZwpPointerGesturesV1);
