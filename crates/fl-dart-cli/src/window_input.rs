//! What a Mac's window says of its mouse, trackpad and keyboard, made into
//! the events a run's framework is given: fl-input's converters, which a
//! board's devices go through too, and its trackpad, a Mac's own.

use fl_input::pointer::{button, At, Mouse, Scroll, Scrolling, Trackpad, SCROLL_OFFSET_MULTIPLIER};
use fl_input::xkb::{Keys, XkbKey};
use fl_input::EventSink;
use fl_platform_appkit::{Button, Event, Layout};

pub(crate) struct Input {
    /// The run the converters' state is of: a run's framework has been told
    /// of no mouse and no key.
    run: Option<u64>,
    mouse: Mouse,
    scrolling: Scrolling,
    trackpad: Trackpad,
    keys: Keys,
    /// `None` until the window says: its first key comes after that.
    layout: Option<Layout>,
    /// Where the mouse last was.
    last: (f64, f64),
    out: Vec<fl_input::PointerEvent>,
}

impl Input {
    pub(crate) fn new(layout: Option<Layout>) -> Input {
        Input {
            run: None,
            mouse: Mouse::new(0),
            scrolling: Scrolling::new(0),
            trackpad: Trackpad::new(0),
            keys: Keys::new(),
            layout,
            last: (0.0, 0.0),
            out: Vec::new(),
        }
    }

    /// What `event` is, to the run attached if there is one, its id and its
    /// sink; `scale` is the view's. Events that are no input are none here.
    pub(crate) fn handle(&mut self, event: &Event, scale: f64, to: Option<(u64, &dyn EventSink)>) {
        if let Event::LayoutChanged(layout) = event {
            self.layout = Some(layout.clone());
            self.keys.keymap_changed();
            return;
        }
        let Some((id, sink)) = to else { return };
        if self.run != Some(id) {
            *self = Input {
                run: Some(id),
                ..Input::new(self.layout.take())
            };
        }
        let time = sink.now();
        let out = &mut self.out;
        out.clear();
        match *event {
            Event::MouseMoved { x, y } => {
                self.last = (x, y);
                self.mouse.motion(&At::mouse(time, x, y), out);
            }
            Event::MouseButton {
                button: which,
                pressed,
                x,
                y,
            } => {
                self.last = (x, y);
                let at = At::mouse(time, x, y);
                let which = match which {
                    Button::Left => button::PRIMARY,
                    Button::Right => button::SECONDARY,
                    Button::Middle => button::MIDDLE,
                    Button::Back => button::BACK,
                    Button::Forward => button::FORWARD,
                };
                if pressed {
                    self.mouse.button_press(&at, which, out);
                } else {
                    self.mouse.button_release(&at, which, out);
                }
            }
            // Where it left is not said: where it last was.
            Event::MouseLeft => {
                let at = At::mouse(time, self.last.0, self.last.1);
                self.mouse.leave(&at, out);
            }
            Event::Scroll { x, y, dx, dy } => {
                self.mouse.enter(&At::mouse(time, x, y), out);
                self.last = (x, y);
                // Points, of which the converter has so many to a notch.
                self.scrolling.scroll(
                    &Scroll {
                        time,
                        x,
                        y,
                        delta_x: dx / SCROLL_OFFSET_MULTIPLIER,
                        delta_y: dy / SCROLL_OFFSET_MULTIPLIER,
                        touchpad: false,
                        stop: false,
                    },
                    scale,
                    out,
                );
            }
            Event::Gesture {
                gesture,
                step,
                x,
                y,
            } => {
                self.mouse.enter(&At::mouse(time, x, y), out);
                self.last = (x, y);
                self.trackpad.step(time, (x, y), gesture, step, out);
            }
            Event::Key(key) => {
                let layout = self.layout.as_ref();
                let event = self
                    .keys
                    .handle(&XkbKey { time, ..key }, |keycode, group, level| {
                        layout.map_or(0, |l| l.lookup(keycode, group, level))
                    });
                sink.key_event(event);
            }
            // The modifiers as they now are, which the framework was told
            // otherwise if they changed while another window had the
            // keyboard.
            Event::Focused { state } => {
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

    use fl_input::pointer::{Gesture, Step};
    use fl_input::{KeyEvent, PointerEvent, PointerPhase, PointerSignalKind};

    use super::*;

    #[derive(Default)]
    struct Heard(Mutex<Vec<PointerEvent>>);

    impl EventSink for Heard {
        fn now(&self) -> Duration {
            Duration::from_millis(5)
        }
        fn pointer_events(&self, events: &[PointerEvent]) {
            if let Ok(mut heard) = self.0.lock() {
                heard.extend_from_slice(events);
            }
        }
        fn key_event(&self, _: KeyEvent) {}
        fn wait_idle(&self) -> bool {
            true
        }
        fn is_closed(&self) -> bool {
            false
        }
    }

    /// A wheel's points are the framework's logical pixels at the view's
    /// scale; the mouse is told to be there before anything it did, to each
    /// run from its start.
    #[test]
    fn a_mouse_is_there_before_what_it_did() {
        let mut input = Input::new(None);
        let events = [
            Event::Scroll {
                x: 4.0,
                y: 6.0,
                dx: 0.0,
                dy: 40.0,
            },
            Event::Gesture {
                gesture: Gesture::Pan,
                step: Step::Changed(0.0, 9.0),
                x: 4.0,
                y: 6.0,
            },
            Event::MouseLeft,
        ];
        for run in [1, 2] {
            let heard = Heard::default();
            for event in &events {
                input.handle(event, 2.0, Some((run, &heard)));
                // Nobody's: nothing is told, and nothing is kept of it.
                input.handle(event, 2.0, None);
            }
            let heard = heard.0.into_inner().unwrap_or_default();
            let phases: Vec<_> = heard.iter().map(|e| e.phase).collect();
            assert_eq!(
                phases,
                [
                    PointerPhase::Add,
                    PointerPhase::Move,
                    PointerPhase::PanZoomStart,
                    PointerPhase::PanZoomUpdate,
                    PointerPhase::Remove,
                ],
                "run {run}"
            );
            assert_eq!(heard[1].signal_kind, PointerSignalKind::Scroll);
            assert!((heard[1].scroll_delta_y - 80.0).abs() < 1e-9);
            assert!((heard[3].pan_y - 9.0).abs() < 1e-9);
        }
    }
}
