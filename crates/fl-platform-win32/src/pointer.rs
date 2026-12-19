//! Touch and pen, from the window's `WM_POINTER` messages.
//!
//! Windows sends a touch screen's fingers and a pen as pointers of their
//! own. Answered, they are not made into mouse messages as well, which is
//! what happens to a window that leaves them to the system. A mouse's and
//! a touchpad's are left to it: they come as mouse messages.

use std::cell::RefCell;

use crate::window::{GetClientRect, Point, Rect};
use crate::Event;

/// What a finger on the screen did, as [`Event::Touch`] says it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Touch {
    Down,
    Moved,
    Up,
    /// It did not come up: the system took it for a gesture of its own,
    /// or another window took the pointer.
    Canceled,
}

/// A pen in range of the screen over the client area, as [`Event::Pen`]
/// says it: hovering, or touching it.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Pen {
    /// In physical pixels of the client area.
    pub x: i32,
    pub y: i32,
    /// Its tip is on the screen.
    pub contact: bool,
    /// Its barrel button is held.
    pub barrel: bool,
    /// Its eraser button is held: a pen's button of its own, where a pen
    /// has one, not its other end.
    pub eraser_button: bool,
    /// It is turned over: its eraser end is the one in range.
    pub inverted: bool,
    /// How hard its tip is pressed, 0 to 1; 1 while touching for a pen
    /// that does not say.
    pub pressure: f64,
    /// Its rotation, in degrees, if the pen says it; otherwise 0.
    pub rotation: f64,
}

/// A finger down or a pen in range, as last seen: what is told of it if the
/// system can no longer say, as for a pointer gone by the time its last
/// message is read.
#[derive(Clone, Copy)]
struct Seen {
    id: u32,
    pen: bool,
    x: i32,
    y: i32,
}

thread_local! {
    /// The window thread's: its fingers down and its pen in range.
    static SEEN: RefCell<Vec<Seen>> = const { RefCell::new(Vec::new()) };
}

/// What a pointer message is to be told as: `None` for a pointer this does
/// not take, which is left to the system; `Some(None)` for one taken with
/// nothing to tell.
///
/// # Safety
///
/// On the window's thread, with its message.
pub(crate) unsafe fn read(
    hwnd: isize,
    msg: u32,
    wparam: usize,
    lparam: isize,
) -> Option<Option<Event>> {
    let id = (wparam & 0xffff) as u32;
    let mut kind = 0;
    // SAFETY: a plain call; `kind` is a POINTER_INPUT_TYPE.
    if unsafe { GetPointerType(id, &mut kind) } == 0 {
        return gone(id);
    }
    match kind {
        PT_TOUCH => {
            let mut info = PointerInfo::default();
            // SAFETY: `info` is a POINTER_INFO.
            if unsafe { GetPointerInfo(id, &mut info) } == 0 {
                return gone(id);
            }
            let Some(touch) = touch_of(msg, info.flags) else {
                return Some(None);
            };
            // SAFETY: the window is this thread's.
            let (x, y) = unsafe { client(hwnd, info.pixel) };
            if matches!(touch, Touch::Down | Touch::Moved) {
                seen(Seen {
                    id,
                    pen: false,
                    x,
                    y,
                });
            } else {
                forget(id);
            }
            Some(Some(Event::Touch { id, touch, x, y }))
        }
        PT_PEN => {
            let mut pen = PenInfo::default();
            // SAFETY: `pen` is a POINTER_PEN_INFO.
            if unsafe { GetPointerPenInfo(id, &mut pen) } == 0 {
                return gone(id);
            }
            // SAFETY: the window is this thread's.
            let (x, y) = unsafe { client(hwnd, pen.info.pixel) };
            // SAFETY: the window is this thread's.
            let inside = unsafe { inside(hwnd, x, y) };
            let taken = msg == WM_POINTERCAPTURECHANGED && lparam != 0 && lparam != hwnd;
            let event = pen_of(msg, &pen, x, y, inside, taken);
            match event {
                Some(Event::Pen(_)) => seen(Seen {
                    id,
                    pen: true,
                    x,
                    y,
                }),
                Some(Event::PenLeft) => forget(id),
                _ => {}
            }
            Some(event)
        }
        _ => None,
    }
}

/// A pointer the system no longer says anything of: a finger seen down is
/// canceled where it was, a pen seen in range is gone; any other is the
/// system's.
fn gone(id: u32) -> Option<Option<Event>> {
    let was = SEEN.with(|seen| {
        let mut seen = seen.borrow_mut();
        let at = seen.iter().position(|s| s.id == id)?;
        Some(seen.swap_remove(at))
    })?;
    Some(Some(if was.pen {
        Event::PenLeft
    } else {
        Event::Touch {
            id,
            touch: Touch::Canceled,
            x: was.x,
            y: was.y,
        }
    }))
}

fn seen(now: Seen) {
    SEEN.with(|seen| {
        let mut seen = seen.borrow_mut();
        match seen.iter_mut().find(|s| s.id == now.id) {
            Some(was) => *was = now,
            None => seen.push(now),
        }
    });
}

fn forget(id: u32) {
    SEEN.with(|seen| seen.borrow_mut().retain(|s| s.id != id));
}

/// What a finger's message is, from its message and its flags: `None` for
/// one with nothing to tell. A finger has no hovering, and its leaving
/// follows its coming up.
fn touch_of(msg: u32, flags: u32) -> Option<Touch> {
    if msg == WM_POINTERCAPTURECHANGED || flags & POINTER_FLAG_CANCELED != 0 {
        return Some(Touch::Canceled);
    }
    match msg {
        WM_POINTERDOWN => Some(Touch::Down),
        WM_POINTERUP => Some(Touch::Up),
        WM_POINTERUPDATE if flags & POINTER_FLAG_INCONTACT != 0 => Some(Touch::Moved),
        _ => None,
    }
}

/// What a pen's message is, from its message and what the system says of
/// it, at `x`, `y` of the client area, `inside` it or not; `taken` for the
/// capture lost to another window. `None` for nothing to tell.
///
/// Touching, it is told wherever it is, as a stroke dragged past the
/// window's edge goes on. Not touching, it is gone once off the client
/// area, as a pen lifted outside it is.
fn pen_of(msg: u32, pen: &PenInfo, x: i32, y: i32, inside: bool, taken: bool) -> Option<Event> {
    let flags = pen.info.flags;
    let touching = flags & POINTER_FLAG_INCONTACT != 0;
    if taken || flags & POINTER_FLAG_CANCELED != 0 || flags & POINTER_FLAG_INRANGE == 0 {
        return Some(Event::PenLeft);
    }
    // The capture let go of: as the pen lifts, nothing; while it still
    // touches, as for a window disabled under it, the stroke cannot go on.
    if msg == WM_POINTERCAPTURECHANGED {
        return touching.then_some(Event::PenLeft);
    }
    if !touching && (msg == WM_POINTERLEAVE || !inside) {
        return Some(Event::PenLeft);
    }
    if msg == WM_POINTERLEAVE {
        return None;
    }
    Some(Event::Pen(Pen {
        x,
        y,
        contact: touching,
        barrel: pen.pen_flags & PEN_FLAG_BARREL != 0,
        // The eraser end touching says both: it is no button then.
        eraser_button: pen.pen_flags & PEN_FLAG_ERASER != 0
            && pen.pen_flags & PEN_FLAG_INVERTED == 0,
        inverted: pen.pen_flags & PEN_FLAG_INVERTED != 0,
        pressure: if pen.pen_mask & PEN_MASK_PRESSURE != 0 {
            f64::from(pen.pressure.min(1024)) / 1024.0
        } else if touching {
            1.0
        } else {
            0.0
        },
        rotation: if pen.pen_mask & PEN_MASK_ROTATION != 0 {
            f64::from(pen.rotation)
        } else {
            0.0
        },
    }))
}

/// Whether the mouse message being read was made by the system of a pen's
/// or a finger's: its extra information is signed so (`MI_WP_SIGNATURE`).
pub(crate) fn made_of_pointer() -> bool {
    // SAFETY: a plain call.
    let extra = unsafe { GetMessageExtraInfo() };
    (extra as u32) & 0xffff_ff00 == 0xff51_5700
}

/// `screen`, a point of the screen, as one of the window's client area.
///
/// # Safety
///
/// The window is this thread's.
unsafe fn client(hwnd: isize, screen: Point) -> (i32, i32) {
    let mut at = screen;
    // SAFETY: `at` is a POINT.
    unsafe { ScreenToClient(hwnd, &mut at) };
    (at.x, at.y)
}

/// Whether `x`, `y` of the client area is within it.
///
/// # Safety
///
/// The window is this thread's.
unsafe fn inside(hwnd: isize, x: i32, y: i32) -> bool {
    let mut rect = Rect::default();
    // SAFETY: `rect` is a RECT.
    if unsafe { GetClientRect(hwnd, &mut rect) } == 0 {
        return true;
    }
    x >= rect.left && y >= rect.top && x < rect.right && y < rect.bottom
}

pub(crate) const WM_POINTERUPDATE: u32 = 0x0245;
pub(crate) const WM_POINTERDOWN: u32 = 0x0246;
pub(crate) const WM_POINTERUP: u32 = 0x0247;
pub(crate) const WM_POINTERENTER: u32 = 0x0249;
pub(crate) const WM_POINTERLEAVE: u32 = 0x024a;
pub(crate) const WM_POINTERCAPTURECHANGED: u32 = 0x024c;

const PT_TOUCH: u32 = 2;
const PT_PEN: u32 = 3;
const POINTER_FLAG_INRANGE: u32 = 0x0002;
const POINTER_FLAG_INCONTACT: u32 = 0x0004;
const POINTER_FLAG_CANCELED: u32 = 0x8000;
const PEN_FLAG_BARREL: u32 = 0x1;
const PEN_FLAG_INVERTED: u32 = 0x2;
const PEN_FLAG_ERASER: u32 = 0x4;
const PEN_MASK_PRESSURE: u32 = 0x1;
const PEN_MASK_ROTATION: u32 = 0x2;

/// `POINTER_INFO`.
#[repr(C)]
#[derive(Default)]
struct PointerInfo {
    kind: u32,
    id: u32,
    frame: u32,
    flags: u32,
    source_device: isize,
    target: isize,
    pixel: Point,
    himetric: Point,
    pixel_raw: Point,
    himetric_raw: Point,
    time: u32,
    history_count: u32,
    input_data: i32,
    key_states: u32,
    performance_count: u64,
    button_change: u32,
}

/// `POINTER_PEN_INFO`.
#[repr(C)]
#[derive(Default)]
struct PenInfo {
    info: PointerInfo,
    pen_flags: u32,
    pen_mask: u32,
    pressure: u32,
    rotation: u32,
    tilt_x: i32,
    tilt_y: i32,
}

#[link(name = "user32")]
extern "system" {
    fn GetPointerType(id: u32, kind: *mut u32) -> i32;
    fn GetPointerInfo(id: u32, info: *mut PointerInfo) -> i32;
    fn GetPointerPenInfo(id: u32, info: *mut PenInfo) -> i32;
    fn ScreenToClient(hwnd: isize, point: *mut Point) -> i32;
    fn GetMessageExtraInfo() -> isize;
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The structures are the system's sizes, which it checks nothing of.
    #[test]
    fn the_structures_are_the_systems() {
        #[cfg(target_pointer_width = "64")]
        {
            assert_eq!(std::mem::size_of::<PointerInfo>(), 96);
            assert_eq!(std::mem::size_of::<PenInfo>(), 120);
        }
        #[cfg(target_pointer_width = "32")]
        {
            assert_eq!(std::mem::size_of::<PointerInfo>(), 88);
            assert_eq!(std::mem::size_of::<PenInfo>(), 112);
        }
    }

    /// A finger's messages: down, moved while in contact, up, and canceled
    /// however it comes; the rest are nothing.
    #[test]
    fn a_fingers_messages_are_its_touches() {
        let touching = POINTER_FLAG_INRANGE | POINTER_FLAG_INCONTACT;
        assert_eq!(touch_of(WM_POINTERDOWN, touching), Some(Touch::Down));
        assert_eq!(touch_of(WM_POINTERUPDATE, touching), Some(Touch::Moved));
        assert_eq!(touch_of(WM_POINTERUPDATE, POINTER_FLAG_INRANGE), None);
        assert_eq!(touch_of(WM_POINTERUP, 0), Some(Touch::Up));
        assert_eq!(touch_of(WM_POINTERLEAVE, 0), None);
        assert_eq!(touch_of(WM_POINTERENTER, POINTER_FLAG_INRANGE), None);
        assert_eq!(
            touch_of(WM_POINTERUPDATE, touching | POINTER_FLAG_CANCELED),
            Some(Touch::Canceled)
        );
        assert_eq!(touch_of(WM_POINTERCAPTURECHANGED, 0), Some(Touch::Canceled));
    }

    /// A pen's: in range it is told as it is, its pressure and rotation as
    /// it says them, its eraser button a button and its eraser end a kind.
    #[test]
    fn a_pens_messages_are_how_it_is() {
        let hovering = pen(POINTER_FLAG_INRANGE, 0, PEN_MASK_PRESSURE, 0, 0);
        assert_eq!(
            pen_of(WM_POINTERUPDATE, &hovering, 3, 4, true, false),
            Some(Event::Pen(Pen {
                x: 3,
                y: 4,
                contact: false,
                barrel: false,
                eraser_button: false,
                inverted: false,
                pressure: 0.0,
                rotation: 0.0,
            }))
        );
        let pressed = pen(
            POINTER_FLAG_INRANGE | POINTER_FLAG_INCONTACT,
            PEN_FLAG_BARREL | PEN_FLAG_ERASER,
            PEN_MASK_PRESSURE | PEN_MASK_ROTATION,
            512,
            90,
        );
        let Some(Event::Pen(told)) = pen_of(WM_POINTERDOWN, &pressed, 0, 0, true, false) else {
            panic!("not a pen");
        };
        assert!(told.contact && told.barrel && told.eraser_button && !told.inverted);
        assert_eq!((told.pressure, told.rotation), (0.5, 90.0));
        let over = pen(POINTER_FLAG_INRANGE, PEN_FLAG_INVERTED, 0, 0, 0);
        let Some(Event::Pen(told)) = pen_of(WM_POINTERUPDATE, &over, 0, 0, true, false) else {
            panic!("not a pen");
        };
        assert!(told.inverted && !told.eraser_button);
        // The eraser end touching: turned over, no button.
        let erasing = pen(
            POINTER_FLAG_INRANGE | POINTER_FLAG_INCONTACT,
            PEN_FLAG_INVERTED | PEN_FLAG_ERASER,
            0,
            0,
            0,
        );
        let Some(Event::Pen(told)) = pen_of(WM_POINTERDOWN, &erasing, 0, 0, true, false) else {
            panic!("not a pen");
        };
        assert!(told.inverted && told.contact && !told.eraser_button);
        // A pen that says no pressure presses fully while touching.
        let unsaid = pen(POINTER_FLAG_INRANGE | POINTER_FLAG_INCONTACT, 0, 0, 0, 0);
        let Some(Event::Pen(told)) = pen_of(WM_POINTERDOWN, &unsaid, 0, 0, true, false) else {
            panic!("not a pen");
        };
        assert_eq!(told.pressure, 1.0);
    }

    /// When a pen is gone, and when it is not: a stroke goes on past the
    /// window's edge, a pen lifted there is gone, and the capture let go of
    /// as it lifts is nothing; let go of while it touches, or taken by
    /// another window, it is gone.
    #[test]
    fn a_pen_is_gone_when_it_is() {
        let left = Some(Event::PenLeft);
        let hovering = pen(POINTER_FLAG_INRANGE, 0, 0, 0, 0);
        let stroke = pen(POINTER_FLAG_INRANGE | POINTER_FLAG_INCONTACT, 0, 0, 0, 0);
        assert_eq!(pen_of(WM_POINTERLEAVE, &hovering, 0, 0, true, false), left);
        assert_eq!(pen_of(WM_POINTERLEAVE, &stroke, 0, 0, false, false), None);
        assert!(matches!(
            pen_of(WM_POINTERUPDATE, &stroke, -5, 0, false, false),
            Some(Event::Pen(Pen { contact: true, .. }))
        ));
        assert_eq!(pen_of(WM_POINTERUP, &hovering, -5, 0, false, false), left);
        assert_eq!(
            pen_of(WM_POINTERUPDATE, &hovering, -5, 0, false, false),
            left
        );
        assert_eq!(
            pen_of(WM_POINTERCAPTURECHANGED, &hovering, 0, 0, true, false),
            None
        );
        assert_eq!(
            pen_of(WM_POINTERCAPTURECHANGED, &stroke, 0, 0, true, true),
            left
        );
        assert_eq!(
            pen_of(WM_POINTERCAPTURECHANGED, &stroke, 0, 0, true, false),
            left
        );
        assert_eq!(
            pen_of(WM_POINTERUPDATE, &pen(0, 0, 0, 0, 0), 0, 0, true, false),
            left
        );
        let canceled = pen(POINTER_FLAG_INRANGE | POINTER_FLAG_CANCELED, 0, 0, 0, 0);
        assert_eq!(pen_of(WM_POINTERUPDATE, &canceled, 0, 0, true, false), left);
    }

    /// A pointer the system no longer says anything of: a finger seen down
    /// is canceled where it was last, once; a pen seen is gone; one never
    /// seen is the system's.
    #[test]
    fn a_pointer_gone_is_told_from_what_was_seen() {
        seen(Seen {
            id: 31,
            pen: false,
            x: 7,
            y: 8,
        });
        seen(Seen {
            id: 32,
            pen: true,
            x: 0,
            y: 0,
        });
        assert_eq!(
            gone(31),
            Some(Some(Event::Touch {
                id: 31,
                touch: Touch::Canceled,
                x: 7,
                y: 8,
            }))
        );
        assert_eq!(gone(31), None);
        assert_eq!(gone(32), Some(Some(Event::PenLeft)));
        assert_eq!(gone(33), None);
    }

    fn pen(flags: u32, pen_flags: u32, pen_mask: u32, pressure: u32, rotation: u32) -> PenInfo {
        PenInfo {
            info: PointerInfo {
                flags,
                ..PointerInfo::default()
            },
            pen_flags,
            pen_mask,
            pressure,
            rotation,
            ..PenInfo::default()
        }
    }

    /// A pointer the system does not know of is left to it.
    #[test]
    fn an_unknown_pointer_is_the_systems() {
        // SAFETY: no window is named; the pointer does not exist.
        assert_eq!(unsafe { read(0, WM_POINTERDOWN, 0xfffe, 0) }, None);
    }
}
