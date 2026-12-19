//! What a Wayland window says of its mouse, touchpad, touch screen and
//! keyboard, made into the events a run's framework is given: by fl-input's
//! converters, which a board's devices go through too.

use fl_input::pointer::{At, Mouse, Scroll, Scrolling, TouchAction, Touches};
use fl_input::xkb::{Keys, XkbKey};
use fl_input::EventSink;
use fl_platform_wayland::{Event, Layout, Pinch, Touch};

#[derive(Default)]
pub(crate) struct Input {
    /// The run the converters' state is of: a run's framework has been told
    /// of no mouse and no key.
    run: Option<u64>,
    mouse: Mouse,
    scrolling: Scrolling,
    /// Two fingers' scroll, and their pinch, have been told begun; and how
    /// far the pinch has turned.
    panning: bool,
    pinching: bool,
    turned: f64,
    touches: Touches,
    /// The fingers told down.
    fingers: Vec<u32>,
    keys: Keys,
    layout: Layout,
    /// Where the mouse last was.
    last: (f64, f64),
    out: Vec<fl_input::PointerEvent>,
}

impl Input {
    /// What `event` is, to the run attached if there is one, its id and its
    /// sink; `scale` is the view's. Events that are no input are none here.
    pub(crate) fn handle(&mut self, event: &Event, scale: f64, to: Option<(u64, &dyn EventSink)>) {
        if let Event::LayoutChanged(layout) = event {
            self.layout = layout.clone();
            self.keys.keymap_changed();
            return;
        }
        let Some((id, sink)) = to else { return };
        if self.run != Some(id) {
            *self = Input {
                run: Some(id),
                layout: std::mem::take(&mut self.layout),
                ..Input::default()
            };
        }
        let time = sink.now();
        let out = &mut self.out;
        out.clear();
        match *event {
            Event::MouseMoved { x, y } => {
                self.last = (x, y);
                self.scrolling.set_last_mouse_position(x, y);
                self.mouse.motion(&At::mouse(time, x, y), out);
            }
            Event::MouseButton {
                button,
                pressed,
                x,
                y,
            } => {
                self.last = (x, y);
                let at = At::mouse(time, x, y);
                if pressed {
                    self.mouse.button_press(&at, button, out);
                } else {
                    self.mouse.button_release(&at, button, out);
                }
            }
            // Where it left is not said: where it last was.
            Event::MouseLeft => {
                let at = At::mouse(time, self.last.0, self.last.1);
                self.mouse.leave(&at, out);
            }
            Event::Scroll {
                x,
                y,
                delta_x,
                delta_y,
                touchpad,
            } => {
                self.panning |= touchpad;
                // For a run attached since the mouse came.
                self.mouse.enter(&At::mouse(time, x, y), out);
                let scroll = Scroll {
                    time,
                    x,
                    y,
                    delta_x,
                    delta_y,
                    touchpad,
                    stop: false,
                };
                self.scrolling.scroll(&scroll, scale, out);
            }
            // Of one this run was not told begun, nothing.
            Event::ScrollEnded { x, y } if self.panning => {
                self.panning = false;
                let scroll = Scroll {
                    time,
                    x,
                    y,
                    delta_x: 0.0,
                    delta_y: 0.0,
                    touchpad: true,
                    stop: true,
                };
                self.scrolling.scroll(&scroll, scale, out);
            }
            // A zoom and a rotation at once, GTK's two gestures, which the
            // framework is told as one.
            Event::Pinch { pinch, x, y } => {
                self.mouse.enter(&At::mouse(time, x, y), out);
                self.last = (x, y);
                self.scrolling.set_last_mouse_position(x, y);
                match pinch {
                    Pinch::Began => {
                        (self.pinching, self.turned) = (true, 0.0);
                        self.scrolling.zoom_begin(time, out);
                        self.scrolling.rotation_begin(time, out);
                    }
                    // Of one this run was not told begun, nothing.
                    _ if !self.pinching => {}
                    Pinch::Changed { scale, turned } => {
                        if scale > 0.0 {
                            self.scrolling.zoom_update(time, scale, out);
                        }
                        if turned != 0.0 {
                            self.turned += turned;
                            self.scrolling.rotation_update(time, self.turned, out);
                        }
                    }
                    Pinch::Ended => {
                        self.pinching = false;
                        self.scrolling.zoom_end(time, out);
                        self.scrolling.rotation_end(time, out);
                    }
                }
            }
            Event::Touch { id, touch, x, y } => {
                let known = self.fingers.iter().position(|f| *f == id);
                let action = match (touch, known) {
                    (Touch::Down, None) => {
                        self.fingers.push(id);
                        TouchAction::Begin
                    }
                    (Touch::Moved, Some(_)) => TouchAction::Update,
                    (Touch::Up | Touch::Canceled, Some(i)) => {
                        self.fingers.swap_remove(i);
                        if touch == Touch::Up {
                            TouchAction::End
                        } else {
                            TouchAction::Cancel
                        }
                    }
                    // One that was down before this run began.
                    _ => return,
                };
                self.touches.touch(time, action, id, x, y, out);
            }
            Event::Key(key) => {
                let layout = &self.layout;
                let event = self
                    .keys
                    .handle(&XkbKey { time, ..key }, |keycode, group, level| {
                        layout.lookup(keycode, group, level)
                    });
                sink.key_event(event);
            }
            // What the framework was told otherwise of: a modifier pressed or
            // let go while another window had the keyboard.
            Event::Modifiers { state } => {
                if let Some(sync) = self.keys.sync_modifiers(state, time) {
                    sink.key_event(sync);
                }
            }
            _ => {}
        }
        if !self.out.is_empty() {
            sink.pointer_events(&self.out);
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;
    use std::time::Duration;

    use fl_input::pointer::button;
    use fl_input::xkb::{keycode_named, state};
    use fl_input::{KeyEvent, KeyEventType, PointerEvent, PointerPhase, PointerSignalKind};

    use super::*;

    #[derive(Default)]
    struct Told(Mutex<(Vec<PointerEvent>, Vec<KeyEvent>)>);

    impl EventSink for Told {
        fn now(&self) -> Duration {
            Duration::from_millis(5)
        }
        fn pointer_events(&self, events: &[PointerEvent]) {
            self.0.lock().unwrap().0.extend_from_slice(events);
        }
        fn key_event(&self, event: KeyEvent) {
            self.0.lock().unwrap().1.push(event);
        }
        fn wait_idle(&self) -> bool {
            true
        }
        fn is_closed(&self) -> bool {
            false
        }
    }

    impl Told {
        fn pointers(&self) -> Vec<PointerEvent> {
            std::mem::take(&mut self.0.lock().unwrap().0)
        }
        fn phases(&self) -> Vec<PointerPhase> {
            self.pointers().iter().map(|e| e.phase).collect()
        }
        /// Each key told: its kind, its logical key, and whether it was made
        /// up for a modifier.
        fn keys(&self) -> Vec<(KeyEventType, u64, bool)> {
            std::mem::take(&mut self.0.lock().unwrap().1)
                .iter()
                .flat_map(|e| &e.data)
                .map(|k| (k.kind, k.logical, k.synthesized))
                .collect()
        }
    }

    #[test]
    fn the_mouse_is_told_to_each_run_from_its_start() {
        use PointerPhase::*;
        let (told, mut input) = (Told::default(), Input::default());
        let moved = Event::MouseMoved { x: 1.5, y: 2.5 };
        let pressed = |pressed| Event::MouseButton {
            button: button::PRIMARY,
            pressed,
            x: 1.5,
            y: 2.5,
        };
        input.handle(&moved, 1.0, None);
        for event in [
            &moved,
            &pressed(true),
            &moved,
            &pressed(false),
            &Event::MouseLeft,
        ] {
            input.handle(event, 1.0, Some((1, &told)));
        }
        let all = told.pointers();
        let phases: Vec<_> = all.iter().map(|e| e.phase).collect();
        assert_eq!(phases, [Add, Hover, Down, Move, Up, Remove]);
        assert_eq!((all[5].x, all[5].y), (1.5, 2.5));
        // Held as a run ends, and let go in the next: nothing to let go.
        input.handle(&pressed(true), 1.0, Some((1, &told)));
        told.pointers();
        input.handle(&pressed(false), 1.0, Some((2, &told)));
        input.handle(&moved, 1.0, Some((2, &told)));
        assert_eq!(told.phases(), [Add, Hover]);
    }

    #[test]
    fn a_wheel_scrolls_and_two_fingers_pan_and_pinch() {
        use PointerPhase::*;
        let (told, mut input) = (Told::default(), Input::default());
        let scroll = |delta_y, touchpad| Event::Scroll {
            x: 3.0,
            y: 4.0,
            delta_x: 0.0,
            delta_y,
            touchpad,
        };
        let ended = Event::ScrollEnded { x: 3.0, y: 4.0 };
        // The end of one begun before the run.
        input.handle(&ended, 2.0, Some((1, &told)));
        assert_eq!(told.phases(), []);
        let pinch = |pinch| Event::Pinch {
            pinch,
            x: 3.0,
            y: 4.0,
        };
        input.handle(&pinch(Pinch::Ended), 2.0, Some((9, &told)));
        assert_eq!(told.phases(), [Add]);
        input.handle(&scroll(1.0, false), 2.0, Some((1, &told)));
        let all = told.pointers();
        assert_eq!(all[0].phase, Add);
        assert_eq!(all[1].signal_kind, PointerSignalKind::Scroll);
        assert_eq!(all[1].scroll_delta_y, 106.0);

        for event in [scroll(1.0, true), scroll(0.5, true), ended] {
            input.handle(&event, 2.0, Some((1, &told)));
        }
        let all = told.pointers();
        let phases: Vec<_> = all.iter().map(|e| e.phase).collect();
        assert_eq!(
            phases,
            [PanZoomStart, PanZoomUpdate, PanZoomUpdate, PanZoomEnd]
        );
        assert_eq!(all[2].pan_y, -159.0);

        let changed = |scale, turned| pinch(Pinch::Changed { scale, turned });
        for event in [
            pinch(Pinch::Began),
            changed(1.5, 0.25),
            changed(0.0, 0.25),
            pinch(Pinch::Ended),
        ] {
            input.handle(&event, 2.0, Some((1, &told)));
        }
        let all = told.pointers();
        let last = &all[all.len() - 2];
        assert_eq!((last.scale, last.rotation), (1.5, 0.5));
        assert_eq!((last.x, last.y), (3.0, 4.0));
        assert_eq!(all[0].phase, PanZoomStart);
        assert_eq!(all.iter().filter(|e| e.phase == PanZoomEnd).count(), 1);
    }

    #[test]
    fn a_finger_is_a_pointer_from_its_down_to_its_up() {
        use PointerPhase::*;
        let (told, mut input) = (Told::default(), Input::default());
        let finger = |id, touch| Event::Touch {
            id,
            touch,
            x: 1.0,
            y: 2.0,
        };
        // Down before the run.
        input.handle(&finger(0, Touch::Moved), 1.0, Some((1, &told)));
        input.handle(&finger(0, Touch::Up), 1.0, Some((1, &told)));
        assert_eq!(told.phases(), []);
        for event in [
            finger(1, Touch::Down),
            finger(2, Touch::Down),
            finger(1, Touch::Moved),
            finger(1, Touch::Up),
            finger(2, Touch::Canceled),
        ] {
            input.handle(&event, 1.0, Some((1, &told)));
        }
        let all = told.pointers();
        let phases: Vec<_> = all.iter().map(|e| e.phase).collect();
        assert_eq!(
            phases,
            [Add, Down, Add, Down, Move, Up, Remove, Cancel, Remove]
        );
        assert_ne!(all[0].device, all[2].device);
    }

    #[test]
    fn a_modifier_held_elsewhere_is_told_with_the_keyboard() {
        use KeyEventType::*;
        const ALT_LEFT: u64 = 0x2_0000_0104;
        let (told, mut input) = (Told::default(), Input::default());
        let key = |name, pressed, state| {
            Event::Key(XkbKey {
                keycode: keycode_named(name).unwrap(),
                pressed,
                keyval: if name == "altLeft" { 0xffe9 } else { 0x61 },
                unicode: if name == "altLeft" { 0 } else { 0x61 },
                state,
                ..XkbKey::default()
            })
        };
        // Alt and Tab, to this window: Alt is down as it is given the
        // keyboard, and comes up in it.
        input.handle(
            &Event::Modifiers { state: state::MOD1 },
            1.0,
            Some((1, &told)),
        );
        assert_eq!(told.keys(), [(Down, ALT_LEFT, true)]);
        input.handle(&key("altLeft", false, state::MOD1), 1.0, Some((1, &told)));
        assert_eq!(told.keys(), [(Up, ALT_LEFT, false)]);
        input.handle(&Event::Modifiers { state: 0 }, 1.0, Some((1, &told)));
        assert_eq!(told.keys(), []);
        // Away from it with Alt still down.
        input.handle(
            &Event::Modifiers { state: state::MOD1 },
            1.0,
            Some((1, &told)),
        );
        input.handle(&Event::Modifiers { state: 0 }, 1.0, Some((1, &told)));
        assert_eq!(told.keys(), [(Down, ALT_LEFT, true), (Up, ALT_LEFT, true)]);
        // A key, held: down, and a repeat.
        for pressed in [true, true, false] {
            input.handle(&key("keyA", pressed, 0), 1.0, Some((1, &told)));
        }
        assert_eq!(
            told.keys(),
            [
                (Down, 0x61, false),
                (Repeat, 0x61, false),
                (Up, 0x61, false)
            ]
        );
    }
}
