//! The window on a real desktop: what it says of its size, its close and
//! its minimizing, and a Vulkan swapchain made on its layer. The windows
//! are not shown.
//!
//! AppKit's windows are the main thread's, and the test harness runs each
//! test on a thread of its own, so this is a program of its own: each test
//! runs in turn on the main thread, and a failure is reported and the rest
//! still run.
// A failed assumption in a helper should stop that test as it does in a
// test.
#![allow(clippy::unwrap_used, clippy::panic)]

#[cfg(not(all(target_os = "macos", target_arch = "aarch64")))]
fn main() {}

#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
fn main() {
    tests::main();
}

#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
mod tests {
    use std::ffi::c_void;
    use std::time::{Duration, Instant};

    use fl_input::text::{ImEvent, InputMethod, Surrounding};
    use fl_input::xkb::{keycode_named, state, XkbKey};
    use fl_platform_appkit::{pump_events, wake, Button, Event, Options, Window};

    #[link(name = "objc", kind = "dylib")]
    extern "C" {
        fn objc_getClass(name: *const std::ffi::c_char) -> *mut c_void;
        fn sel_registerName(name: *const std::ffi::c_char) -> *const c_void;
        fn objc_msgSend();
    }

    type Id = *mut c_void;

    #[repr(C)]
    #[derive(Clone, Copy)]
    struct Point(f64, f64);

    #[repr(C)]
    #[derive(Clone, Copy)]
    struct Range(usize, usize);

    const NO_RANGE: Range = Range(isize::MAX as usize, 0);

    /// `[to selector: args…]`, each argument with its type.
    macro_rules! send {
        ($to:expr, $selector:expr $(, $arg:expr ; $ty:ty)* => $ret:ty) => {{
            // SAFETY: live objects, on the main thread, told with the types
            // their methods are declared with.
            unsafe {
                let send: unsafe extern "C" fn(Id, *const c_void $(, $ty)*) -> $ret =
                    std::mem::transmute(objc_msgSend as unsafe extern "C" fn());
                send($to, sel_registerName($selector.as_ptr()) $(, $arg)*)
            }
        }};
    }

    fn class(name: &std::ffi::CStr) -> Id {
        // SAFETY: a NUL-terminated name.
        unsafe { objc_getClass(name.as_ptr()) }
    }

    fn string(text: &str) -> Id {
        let text = std::ffi::CString::new(text).unwrap();
        send!(class(c"NSString"), c"stringWithUTF8String:", text.as_ptr(); *const std::ffi::c_char => Id)
    }

    const DOWN: u64 = 10;
    const UP: u64 = 11;
    const FLAGS: u64 = 12;
    const SHIFT: u64 = 1 << 17 | 2;
    const COMMAND: u64 = 1 << 20 | 8;

    /// A key event as AppKit brings the window one.
    fn key(window: &Window, kind: u64, code: u16, flags: u64, typed: &str) {
        let number = send!(window.ns_window().as_ptr(), c"windowNumber" => isize);
        let typed = string(typed);
        let event = send!(
            class(c"NSEvent"),
            c"keyEventWithType:location:modifierFlags:timestamp:windowNumber:context:characters:charactersIgnoringModifiers:isARepeat:keyCode:",
            kind; u64, Point(0.0, 0.0); Point, flags; u64, 0.0; f64,
            number; isize,
            std::ptr::null_mut(); Id, typed; Id, typed; Id, false; bool, code; u16
            => Id
        );
        assert!(!event.is_null());
        send!(window.ns_window().as_ptr(), c"sendEvent:", event; Id => ());
    }

    /// The events there are now.
    fn told(window: &Window) -> Vec<Event> {
        window.events().try_iter().collect()
    }

    fn keys(window: &Window) -> Vec<XkbKey> {
        told(window)
            .into_iter()
            .filter_map(|e| match e {
                Event::Key(key) => Some(key),
                _ => None,
            })
            .collect()
    }

    fn mouse(window: &Window, kind: u64, at: Point) {
        let number = send!(window.ns_window().as_ptr(), c"windowNumber" => isize);
        let event = send!(
            class(c"NSEvent"),
            c"mouseEventWithType:location:modifierFlags:timestamp:windowNumber:context:eventNumber:clickCount:pressure:",
            kind; u64, at; Point, 0; u64, 0.0; f64,
            number; isize,
            std::ptr::null_mut(); Id, 0; isize, 1; isize, 1.0; f32
            => Id
        );
        let view = send!(window.ns_window().as_ptr(), c"contentView" => Id);
        // To the view itself: a click sent to the window has AppKit wait for
        // the button to come up.
        let selector = match kind {
            1 => c"mouseDown:",
            2 => c"mouseUp:",
            3 => c"rightMouseDown:",
            5 => c"mouseMoved:",
            6 => c"mouseDragged:",
            _ => panic!("{kind}"),
        };
        send!(view, selector, event; Id => ());
    }

    /// A drag that leaves the window goes on, and the mouse has left once it
    /// ends; a wheel's lines are points.
    fn the_mouse_is_told_from_the_top_left() {
        let window = open(640, 400);
        let scale = window.scale();
        let (x, y) = (10.0 * scale, 400.0 - 30.0 * scale);
        told(&window);
        mouse(&window, 5, Point(10.0, 30.0));
        mouse(&window, 1, Point(10.0, 30.0));
        let view = send!(window.ns_window().as_ptr(), c"contentView" => Id);
        send!(view, c"mouseExited:", std::ptr::null_mut(); Id => ());
        mouse(&window, 6, Point(-5.0, 30.0));
        mouse(&window, 2, Point(-5.0, 30.0));
        let button = |pressed, x| Event::MouseButton {
            button: Button::Left,
            pressed,
            x,
            y,
        };
        assert_eq!(
            told(&window),
            [
                Event::MouseMoved { x, y },
                button(true, x),
                Event::MouseMoved { x: -5.0 * scale, y },
                button(false, -5.0 * scale),
                Event::MouseLeft,
            ]
        );
        #[link(name = "CoreGraphics", kind = "framework")]
        extern "C" {
            fn CGEventCreateScrollWheelEvent2(
                source: *const c_void,
                units: u32,
                wheels: u32,
                y: i32,
                x: i32,
                z: i32,
            ) -> Id;
        }
        // SAFETY: a plain call; one line down, as a wheel reports it.
        let turned = unsafe { CGEventCreateScrollWheelEvent2(std::ptr::null(), 1, 1, -1, 0, 0) };
        let event = send!(class(c"NSEvent"), c"eventWithCGEvent:", turned; Id => Id);
        send!(view, c"scrollWheel:", event; Id => ());
        let events = told(&window);
        let [Event::Scroll { dx, dy, .. }] = events[..] else {
            panic!("{events:?}");
        };
        assert!(dx == 0.0 && dy > 0.0, "{dx} {dy}");
    }

    /// What is shown is waited for, as it is asked for on another thread's
    /// behalf. A session that shows no cursor of a program behind the others
    /// has nothing to check, and the test says so.
    fn the_cursor_is_the_app_s_over_the_content_alone() {
        use fl_input::MouseCursor;
        let window = open(160, 100);
        let view = send!(window.ns_window().as_ptr(), c"contentView" => Id);
        let shown = || send!(class(c"NSCursor"), c"currentCursor" => Id);
        let named = |name: &std::ffi::CStr| send!(class(c"NSCursor"), name => Id);
        let leave = || send!(view, c"mouseExited:", std::ptr::null_mut(); Id => ());
        let settle = || {
            let until = Instant::now() + Duration::from_millis(200);
            while Instant::now() < until {
                pump_events(Duration::from_millis(10));
            }
        };
        let comes = |name: &std::ffi::CStr, why: &str| {
            let until = Instant::now() + Duration::from_secs(5);
            while shown() != named(name) {
                assert!(Instant::now() < until, "{why}: no {name:?}");
                pump_events(Duration::from_millis(10));
            }
        };
        settle();
        for name in [c"IBeamCursor", c"arrowCursor"] {
            send!(named(name), c"set" => ());
            if shown() != named(name) {
                eprintln!("skipping: {name:?} set here is not shown");
                return;
            }
        }
        let mut cursor = window.cursor().unwrap();
        // Asked for with the mouse elsewhere: shown once it is here.
        leave();
        cursor.activate("text");
        settle();
        assert_eq!(shown(), named(c"arrowCursor"), "the mouse is elsewhere");
        mouse(&window, 5, Point(10.0, 30.0));
        comes(c"IBeamCursor", "the mouse is here");
        // And at once while it is.
        for (name, is) in [
            ("pointer", c"pointingHandCursor"),
            ("a cursor of no theme", c"arrowCursor"),
            ("grab", c"openHandCursor"),
            ("none", c"openHandCursor"),
        ] {
            cursor.activate(name);
            comes(is, name);
        }
        settle();
        leave();
        comes(c"arrowCursor", "the mouse left");
        // Of a window that is gone: nothing.
        mouse(&window, 5, Point(10.0, 30.0));
        cursor.activate("grab");
        comes(c"openHandCursor", "the mouse is back");
        drop(window);
        comes(c"arrowCursor", "the window is gone");
        cursor.activate("text");
        settle();
        assert_eq!(shown(), named(c"arrowCursor"), "still gone");
    }

    fn keys_are_told_and_let_go_with_the_keyboard() {
        let window = open(160, 100);
        told(&window);
        let named = |name| keycode_named(name).unwrap();
        // Shift, A, and A coming up with Shift still held.
        key(&window, FLAGS, 0x38, SHIFT, "");
        key(&window, DOWN, 0x00, SHIFT, "A");
        key(&window, UP, 0x00, SHIFT, "A");
        let got = keys(&window);
        let brief: Vec<_> = got
            .iter()
            .map(|k| (k.keycode, k.pressed, k.state))
            .collect();
        assert_eq!(
            brief,
            [
                (named("shiftLeft"), true, 0),
                (named("keyA"), true, state::SHIFT),
                (named("keyA"), false, state::SHIFT),
            ]
        );
        // The layout's own letter, whatever the runner's layout: A's place
        // types a letter on every one this is run on.
        assert!(
            char::from_u32(got[1].unicode).unwrap().is_alphabetic(),
            "{got:?}"
        );
        let layout = window.layout().unwrap();
        assert_ne!(
            layout.lookup(named("keyA"), 0, 0),
            layout.lookup(named("keyA"), 0, 1)
        );
        // Caps Lock, turned on: a press and a release.
        key(&window, FLAGS, 0x39, SHIFT | 1 << 16, "");
        let caps: Vec<_> = keys(&window)
            .iter()
            .map(|k| (k.pressed, k.state & state::LOCK))
            .collect();
        assert_eq!(caps, [(true, 0), (false, state::LOCK)]);
        // A release of what never went down is none.
        key(&window, UP, 0x01, 0, "s");
        assert!(keys(&window).is_empty());
        // The keyboard lost: Shift, still held, is told up.
        key(&window, DOWN, 0x24, SHIFT, "\r");
        told(&window);
        let delegate = send!(window.ns_window().as_ptr(), c"delegate" => Id);
        send!(delegate, c"windowDidResignKey:", std::ptr::null_mut(); Id => ());
        let events = told(&window);
        let up: Vec<_> = events
            .iter()
            .filter_map(|e| match e {
                Event::Key(k) => Some((k.keycode, k.pressed)),
                _ => None,
            })
            .collect();
        assert_eq!(up, [(named("enter"), false), (named("shiftLeft"), false)]);
        assert_eq!(events.last(), Some(&Event::FocusLost));
    }

    /// Asks the window's input method what it makes of `key`, from a thread
    /// of its own as an engine does, with the main thread in AppKit.
    fn offer(typing: &mut fl_platform_appkit::Typing, key: XkbKey) -> (bool, Vec<ImEvent>) {
        std::thread::scope(|s| {
            let asked = s.spawn(move || {
                let mut events = Vec::new();
                let taken = typing.filter_key(&key, &mut events);
                wake();
                (taken, events)
            });
            let until = Instant::now() + Duration::from_secs(5);
            while !asked.is_finished() && Instant::now() < until {
                pump_events(Duration::from_millis(20));
            }
            asked.join().unwrap()
        })
    }

    fn field(text: &str, at: usize) -> Option<Surrounding> {
        Some(Surrounding {
            text: text.into(),
            selection: (at, at),
            composing: None,
        })
    }

    fn an_unhandled_key_is_text_or_a_command() {
        let window = open(160, 100);
        let mut typing = window.typing().unwrap();
        let press = |typing: &mut fl_platform_appkit::Typing, code, flags, typed: &str| {
            told(&window);
            key(&window, DOWN, code, flags, typed);
            let k = keys(&window)[0];
            key(&window, UP, code, flags, typed);
            offer(typing, k)
        };
        // No field wants input.
        assert_eq!(press(&mut typing, 0x00, 0, "a"), (false, vec![]));
        typing.focus_in();
        typing.set_surrounding(field("xy", 2), true);
        assert_eq!(
            press(&mut typing, 0x00, 0, "a"),
            (true, vec![ImEvent::Commit("a".into())])
        );
        let command = |name: &str| (true, vec![ImEvent::Perform(name.into())]);
        assert_eq!(
            press(&mut typing, 0x33, 0, "\u{7f}"),
            command("deleteBackward:")
        );
        // An arrow has Function and the keypad's flag; with Option, by words.
        let arrow = 1 << 23 | 1 << 21;
        assert_eq!(
            press(&mut typing, 0x7b, arrow, "\u{f702}"),
            command("moveLeft:")
        );
        assert_eq!(
            press(&mut typing, 0x7b, arrow | 1 << 19 | 0x20, "\u{f702}"),
            command("moveWordLeft:")
        );
        // Return is the engine's; a shortcut that types nothing is no text.
        assert_eq!(press(&mut typing, 0x24, 0, "\r"), (false, vec![]));
        assert_eq!(press(&mut typing, 0x28, COMMAND, "k"), (false, vec![]));
        // A key the framework handled was never offered: the next is still
        // itself.
        key(&window, DOWN, 0x01, 0, "s");
        assert_eq!(
            press(&mut typing, 0x02, 0, "d"),
            (true, vec![ImEvent::Commit("d".into())])
        );
        // Asked after the window is gone: not taken, at once.
        key(&window, DOWN, 0x00, 0, "a");
        let k = *keys(&window).last().unwrap();
        drop(window);
        let start = Instant::now();
        assert_eq!(offer(&mut typing, k), (false, vec![]));
        assert!(
            start.elapsed() < Duration::from_millis(900),
            "{:?}",
            start.elapsed()
        );
    }

    /// The text client, as an input method uses it: composing, choosing,
    /// settling; then an accent picked in place of a letter.
    fn an_input_method_composes_into_the_field() {
        let window = open(160, 100);
        let view = send!(window.ns_window().as_ptr(), c"contentView" => Id);
        let mut typing = window.typing().unwrap();
        typing.focus_in();
        typing.set_surrounding(field("a😄", 3), true);
        told(&window);
        let mark = |text: &str, at: usize| {
            send!(view, c"setMarkedText:selectedRange:replacementRange:", string(text); Id, Range(at, 0); Range, NO_RANGE; Range => ());
        };
        let marked = || {
            let Range(at, len) = send!(view, c"markedRange" => Range);
            (send!(view, c"hasMarkedText" => bool), at, len)
        };
        let preedit = |text: &str, cursor| ImEvent::PreeditChanged {
            text: text.into(),
            cursor,
        };
        mark("に", 1);
        assert_eq!(marked(), (true, 3, 1));
        mark("日本", 2);
        assert_eq!(marked(), (true, 3, 2));
        let Range(at, 0) = send!(view, c"selectedRange" => Range) else {
            panic!("a caret");
        };
        assert_eq!(at, 5);
        send!(view, c"insertText:replacementRange:", string("日本"); Id, NO_RANGE; Range => ());
        assert!(!marked().0);
        // e, then é in its place.
        send!(view, c"insertText:replacementRange:", string("e"); Id, NO_RANGE; Range => ());
        send!(view, c"insertText:replacementRange:", string("é"); Id, Range(5, 1); Range => ());
        assert_eq!(
            told(&window),
            [
                Event::Text(vec![ImEvent::PreeditStart, preedit("に", 1)]),
                Event::Text(vec![preedit("日本", 2)]),
                Event::Text(vec![ImEvent::Commit("日本".into()), ImEvent::PreeditEnd]),
                Event::Text(vec![ImEvent::Commit("e".into())]),
                Event::Text(vec![
                    ImEvent::Select { start: 5, end: 6 },
                    ImEvent::Commit("é".into())
                ]),
            ]
        );
        // What was typed, read back.
        let mut actual = NO_RANGE;
        let got = send!(view, c"attributedSubstringForProposedRange:actualRange:", Range(3, 99); Range, &raw mut actual; *mut Range => Id);
        let got = send!(got, c"string" => Id);
        let length = send!(got, c"length" => usize);
        assert_eq!((length, actual.0, actual.1), (3, 3, 3));
        // No field: nothing to type into.
        typing.set_surrounding(None, true);
        mark("x", 1);
        assert!(!marked().0 && told(&window).is_empty());
    }

    pub fn main() {
        let tests: [(&str, fn()); 18] = [
            (
                "the_cursor_is_the_app_s_over_the_content_alone",
                the_cursor_is_the_app_s_over_the_content_alone,
            ),
            (
                "the_mouse_is_told_from_the_top_left",
                the_mouse_is_told_from_the_top_left,
            ),
            (
                "keys_are_told_and_let_go_with_the_keyboard",
                keys_are_told_and_let_go_with_the_keyboard,
            ),
            (
                "an_unhandled_key_is_text_or_a_command",
                an_unhandled_key_is_text_or_a_command,
            ),
            (
                "an_input_method_composes_into_the_field",
                an_input_method_composes_into_the_field,
            ),
            (
                "a_blank_off_alone_is_told_from_a_grid_that_changed",
                a_blank_off_alone_is_told_from_a_grid_that_changed,
            ),
            (
                "a_shown_window_s_blanks_are_whole_periods_apart",
                a_shown_window_s_blanks_are_whole_periods_apart,
            ),
            (
                "a_windows_state_and_events_are_read_on_another_thread",
                a_windows_state_and_events_are_read_on_another_thread,
            ),
            (
                "a_wake_ends_the_wait_for_events",
                a_wake_ends_the_wait_for_events,
            ),
            (
                "a_quit_asks_every_window_to_close",
                a_quit_asks_every_window_to_close,
            ),
            (
                "a_window_opens_at_the_size_asked_for",
                a_window_opens_at_the_size_asked_for,
            ),
            (
                "a_resize_is_told_once_and_read_back",
                a_resize_is_told_once_and_read_back,
            ),
            (
                "a_close_is_asked_for_and_the_window_stays",
                a_close_is_asked_for_and_the_window_stays,
            ),
            (
                "a_minimized_window_says_so_and_is_restored_to_the_size_asked_for",
                a_minimized_window_says_so_and_is_restored_to_the_size_asked_for,
            ),
            (
                "a_size_out_of_range_is_taken_as_the_nearest_a_window_can_be",
                a_size_out_of_range_is_taken_as_the_nearest_a_window_can_be,
            ),
            (
                "two_windows_are_open_at_once_and_each_ends_alone",
                two_windows_are_open_at_once_and_each_ends_alone,
            ),
            (
                "pumping_with_nothing_waiting_returns_by_its_timeout",
                pumping_with_nothing_waiting_returns_by_its_timeout,
            ),
            (
                "a_swapchain_on_the_layer_shows_frames_and_follows_its_size",
                a_swapchain_on_the_layer_shows_frames_and_follows_its_size,
            ),
        ];
        let filter: Vec<String> = std::env::args()
            .skip(1)
            .filter(|a| !a.starts_with('-'))
            .collect();
        let mut failed = Vec::new();
        let mut ran = 0;
        for (name, test) in tests {
            if !filter.is_empty() && !filter.iter().any(|f| name.contains(f.as_str())) {
                continue;
            }
            ran += 1;
            match std::panic::catch_unwind(test) {
                Ok(()) => println!("test {name} ... ok"),
                Err(_) => {
                    println!("test {name} ... FAILED");
                    failed.push(name);
                }
            }
        }
        println!(
            "\ntest result: {}. {} passed; {} failed",
            if failed.is_empty() { "ok" } else { "FAILED" },
            ran - failed.len(),
            failed.len()
        );
        if !failed.is_empty() {
            std::process::exit(101);
        }
    }

    fn open(width: u32, height: u32) -> Window {
        Window::open(Options {
            title: "fl-platform-appkit test".into(),
            width,
            height,
            visible: false,
        })
        .unwrap()
    }

    /// The next event, which a window that is told something says within
    /// moments; AppKit's own are delivered meanwhile.
    fn next(window: &Window) -> Event {
        let until = Instant::now() + Duration::from_secs(10);
        loop {
            if let Ok(event) = window.events().try_recv() {
                return event;
            }
            assert!(Instant::now() < until, "no event");
            pump_events(Duration::from_millis(20));
        }
    }

    /// Sends the NSWindow a message of no arguments but one object.
    fn tell(window: &Window, selector: &std::ffi::CStr) {
        #[link(name = "objc", kind = "dylib")]
        extern "C" {
            fn sel_registerName(name: *const std::ffi::c_char) -> *const c_void;
            fn objc_msgSend();
        }
        // SAFETY: the window is live, this is the main thread, and each
        // selector told takes one object.
        unsafe {
            let send: unsafe extern "C" fn(*mut c_void, *const c_void, *mut c_void) =
                std::mem::transmute(objc_msgSend as unsafe extern "C" fn());
            send(
                window.ns_window().as_ptr(),
                sel_registerName(selector.as_ptr()),
                std::ptr::null_mut(),
            );
        }
    }

    fn a_window_opens_at_the_size_asked_for() {
        let window = open(640, 400);
        assert_eq!(window.size(), (640, 400));
        assert!(window.scale() >= 1.0, "{}", window.scale());
        assert!(!window.minimized());
        // Making it and sizing it are not news.
        pump_events(Duration::from_millis(50));
        assert!(window.events().try_recv().is_err());
    }

    fn a_resize_is_told_once_and_read_back() {
        let window = open(640, 400);
        window.resize(800, 500);
        assert_eq!(
            next(&window),
            Event::Resized {
                width: 800,
                height: 500
            }
        );
        assert_eq!(window.size(), (800, 500));
        // To the size it has: nothing to tell. The close after it is
        // what comes next.
        window.resize(800, 500);
        window.request_close();
        assert_eq!(next(&window), Event::CloseRequested);
    }

    fn a_close_is_asked_for_and_the_window_stays() {
        let window = open(320, 200);
        window.request_close();
        assert_eq!(next(&window), Event::CloseRequested);
        window.resize(400, 300);
        assert_eq!(
            next(&window),
            Event::Resized {
                width: 400,
                height: 300
            }
        );
        window.request_close();
        assert_eq!(next(&window), Event::CloseRequested);
    }

    /// Minimized, the window says so; a size asked for meanwhile is told
    /// once it is restored. AppKit minimizes only a window on the screen,
    /// so this one is put there, behind the others and not made key, for
    /// as long as the test runs.
    fn a_minimized_window_says_so_and_is_restored_to_the_size_asked_for() {
        let window = open(640, 400);
        tell(&window, c"orderBack:");
        tell(&window, c"miniaturize:");
        assert_eq!(next(&window), Event::Minimized);
        assert!(window.minimized());
        assert_eq!(window.size(), (640, 400));
        window.resize(800, 500);
        window.request_close();
        assert_eq!(next(&window), Event::CloseRequested);
        tell(&window, c"deminiaturize:");
        assert_eq!(next(&window), Event::Restored);
        assert_eq!(
            next(&window),
            Event::Resized {
                width: 800,
                height: 500
            }
        );
        assert!(!window.minimized());
    }

    fn a_size_out_of_range_is_taken_as_the_nearest_a_window_can_be() {
        let window = open(640, 400);
        window.resize(0, 0);
        let Event::Resized { width, height } = next(&window) else {
            panic!("a resize");
        };
        assert!(width >= 1 && height >= 1 && width < 640, "{width}x{height}");
        window.resize(u32::MAX, u32::MAX);
        let Event::Resized { width, height } = next(&window) else {
            panic!("a resize");
        };
        assert!(width > 640 && height > 400, "{width}x{height}");
        window.resize(640, 400);
        assert_eq!(
            next(&window),
            Event::Resized {
                width: 640,
                height: 400
            }
        );
    }

    fn two_windows_are_open_at_once_and_each_ends_alone() {
        let (a, b) = (open(320, 200), open(480, 320));
        assert_ne!(a.layer(), b.layer());
        drop(a);
        b.resize(500, 340);
        assert_eq!(
            next(&b),
            Event::Resized {
                width: 500,
                height: 340
            }
        );
    }

    fn a_windows_state_and_events_are_read_on_another_thread() {
        let mut window = open(640, 400);
        let (state, events) = (window.state(), window.take_events());
        let told = std::thread::spawn(move || {
            let event = events.recv_timeout(Duration::from_secs(10)).unwrap();
            (event, state.size(), state.minimized(), state.scale())
        });
        window.resize(800, 500);
        let (event, size, minimized, scale) = told.join().unwrap();
        assert_eq!(
            event,
            Event::Resized {
                width: 800,
                height: 500
            }
        );
        assert_eq!(
            (size, minimized, scale),
            ((800, 500), false, window.scale())
        );
        assert!(window.events().try_recv().is_err());
    }

    /// Both while the main thread waits and before it does.
    fn a_wake_ends_the_wait_for_events() {
        let _window = open(160, 100);
        pump_events(Duration::from_millis(50));
        for before in [Duration::ZERO, Duration::from_millis(200)] {
            let waker = std::thread::spawn(move || {
                std::thread::sleep(before);
                wake();
            });
            if before.is_zero() {
                std::thread::sleep(Duration::from_millis(50));
            }
            let start = Instant::now();
            pump_events(Duration::from_secs(30));
            assert!(
                start.elapsed() < Duration::from_secs(10),
                "{:?}",
                start.elapsed()
            );
            waker.join().unwrap();
        }
    }

    /// The process would be gone by the next line had it been let quit.
    fn a_quit_asks_every_window_to_close() {
        let (a, b) = (open(320, 200), open(480, 320));
        #[link(name = "objc", kind = "dylib")]
        extern "C" {
            fn objc_getClass(name: *const std::ffi::c_char) -> *mut c_void;
            fn sel_registerName(name: *const std::ffi::c_char) -> *const c_void;
            fn objc_msgSend();
        }
        // SAFETY: the shared application, on the main thread, told to quit
        // as the Dock tells it; each message is sent with its types.
        unsafe {
            let get: unsafe extern "C" fn(*mut c_void, *const c_void) -> *mut c_void =
                std::mem::transmute(objc_msgSend as unsafe extern "C" fn());
            let quit: unsafe extern "C" fn(*mut c_void, *const c_void, *mut c_void) =
                std::mem::transmute(objc_msgSend as unsafe extern "C" fn());
            let app = get(
                objc_getClass(c"NSApplication".as_ptr()),
                sel_registerName(c"sharedApplication".as_ptr()),
            );
            quit(
                app,
                sel_registerName(c"terminate:".as_ptr()),
                std::ptr::null_mut(),
            );
        }
        assert_eq!(next(&a), Event::CloseRequested);
        assert_eq!(next(&b), Event::CloseRequested);
    }

    /// The stretches of blanks, at these times in periods, that are whole
    /// periods apart: how many blanks each has. A display link's blanks go
    /// from one grid to another now and then, seen in 2 of 6,000 runs on
    /// GitHub's Macs, and hold to it for nine periods and more: which is the
    /// display's is not known. One blank alone is one that was told too soon.
    /// The limit is over what the two steps before a blank told, each within
    /// 0.02 of whole periods, add up to.
    fn stretches(periods: &[f64]) -> Vec<usize> {
        let mut grid = f64::NAN;
        let mut lengths = Vec::new();
        for at in periods {
            let apart = at - grid;
            // Not on it too where there is none yet.
            if (apart - apart.round()).abs() < 0.05 {
                *lengths.last_mut().unwrap() += 1;
            } else {
                grid = *at;
                lengths.push(1);
            }
        }
        lengths
    }

    /// As GitHub's Macs told them: three with a blank off alone, two that
    /// went to another grid, one of them and back, and one more off alone.
    fn a_blank_off_alone_is_told_from_a_grid_that_changed() {
        for (periods, lengths) in [
            (
                [0.0, 7.314, 11.001, 13.001, 15.001, 17.001, 19.001, 21.001],
                vec![1, 1, 6],
            ),
            (
                [0.0, 4.643, 8.002, 10.002, 12.002, 14.002, 16.002, 18.002],
                vec![1, 1, 6],
            ),
            (
                [0.0, 39.597, 41.597, 43.597, 45.597, 47.597, 49.597, 51.597],
                vec![1, 7],
            ),
            (
                [0.0, 4.0, 7.0, 15.188, 18.188, 22.188, 26.188, 30.188],
                vec![3, 5],
            ),
            (
                [0.0, 26.262, 28.262, 31.262, 33.262, 37.262, 41.0, 43.0],
                // Refused below, as the first is alone.
                vec![1, 5, 2],
            ),
            (
                [0.0, 3.0, 7.0, 11.0, 17.063, 20.0, 24.0, 28.0],
                vec![4, 1, 3],
            ),
            // Supposed: a period that is wrong by a hundredth.
            (
                [0.0, 4.04, 8.08, 12.12, 16.16, 20.2, 24.24, 28.28],
                vec![2; 4],
            ),
        ] {
            assert_eq!(stretches(&periods), lengths, "{periods:?}");
        }
    }

    /// Asked a few times, each once: the display's rate, and blanks none of
    /// which is off alone. The window is put behind the others, as only one on a
    /// display has blanks. A display that answers none, as a runner's may, is said.
    fn a_shown_window_s_blanks_are_whole_periods_apart() {
        let window = open(160, 100);
        tell(&window, c"orderBack:");
        let mut told = Vec::new();
        for _ in 0..8 {
            window.ask_vblank();
            let until = Instant::now() + Duration::from_secs(2);
            while Instant::now() < until {
                pump_events(Duration::from_millis(30));
                if let Ok(event) = window.events().try_recv() {
                    let Event::Vblank(vblank) = event else {
                        panic!("{event:?}");
                    };
                    told.push(vblank);
                    break;
                }
            }
            if told.is_empty() {
                eprintln!("skipping: the display tells no blanks");
                return;
            }
        }
        assert_eq!(told.len(), 8);
        // Told once each: nothing more comes unasked.
        pump_events(Duration::from_millis(100));
        assert!(window.events().try_recv().is_err());
        let first = told[0];
        eprintln!("{:.3} Hz of at most {:?}", first.hz, window.refresh_rate());
        // In periods after the first: as told, and by the display link's own
        // clock, to tell a link that is off from clocks read apart.
        let period = first.period.as_secs_f64();
        let periods: Vec<(f64, f64)> = told
            .iter()
            .map(|v| {
                let at = v.at.saturating_duration_since(first.at);
                (at.as_secs_f64() / period, (v.host - first.host) / period)
            })
            .collect();
        for next in &told {
            assert!((next.hz - first.hz).abs() < 0.5, "{first:?} then {next:?}");
        }
        for (at, host) in &periods {
            assert!(
                (at - host).abs() < 0.1,
                "the clocks read apart, in periods (told, by the link): {periods:.3?}"
            );
        }
        let host: Vec<f64> = periods.iter().map(|(_, host)| *host).collect();
        let lengths = stretches(&host);
        assert!(
            !lengths.contains(&1) && lengths.len() <= 3,
            "off the grid, in periods (told, by the link): {periods:.3?}"
        );
        if lengths.len() > 1 {
            eprintln!("the link changed its grid: {periods:.3?}");
        }
    }

    fn pumping_with_nothing_waiting_returns_by_its_timeout() {
        let _window = open(160, 100);
        let start = Instant::now();
        pump_events(Duration::from_millis(100));
        assert!(
            start.elapsed() < Duration::from_secs(2),
            "{:?}",
            start.elapsed()
        );
    }

    /// emblema's Vulkan swapchain on the layer: made at the window's size,
    /// frames drawn into it and presented, and made again when the window
    /// is resized. With no Vulkan device, or no Metal surface, there is
    /// nothing to test and the test says so.
    fn a_swapchain_on_the_layer_shows_frames_and_follows_its_size() {
        use emblema::present::PresentTarget;
        use emblema::wsi::{create_metal_surface, destroy_surface, PresentMode, SwapchainTarget};
        use emblema::{BackendPreference, Canvas, Color, Context, Extent2D, Paint, Rect};

        let window = open(640, 400);
        let mut ctx = match Context::new(BackendPreference::Vulkan) {
            Ok(Context::Vulkan(ctx)) => ctx,
            Err(e) => {
                eprintln!("skipping: no Vulkan device ({e})");
                return;
            }
        };
        // SAFETY: the layer is the live window's, which outlives the surface.
        let surface = match unsafe { create_metal_surface(&ctx, window.layer()) } {
            Ok(surface) => surface,
            Err(e) => {
                eprintln!("skipping: no Metal surface ({e})");
                return;
            }
        };
        let (width, height) = window.size();
        let mut target = match SwapchainTarget::new(
            &mut ctx,
            surface,
            Extent2D::new(width, height),
            PresentMode::Fifo,
        ) {
            Ok(target) => target,
            Err(e) => {
                // SAFETY: no swapchain was made on it.
                unsafe { destroy_surface(&ctx, surface) };
                eprintln!("skipping: this device does not present to a layer ({e})");
                return;
            }
        };
        assert_eq!(target.extent(), Extent2D::new(640, 400));

        let frame = |ctx: &mut _, target: &mut SwapchainTarget, shade: u8| {
            let mut canvas = Canvas::new(target.extent());
            canvas.clear(Color::rgba8(shade, 96, 200, 255));
            canvas
                .draw_rect(
                    Rect::new(32.0, 32.0, 224.0, 224.0),
                    &Paint::fill(Color::rgba8(255, 255, 255, 255)),
                )
                .unwrap();
            target.acquire(ctx).unwrap();
            target.submit_recording(ctx, &canvas.finish(), &[]).unwrap();
            target.present(ctx).unwrap();
        };
        for shade in [0, 80, 160] {
            frame(&mut ctx, &mut target, shade);
        }
        assert_eq!(target.presented_frames(), 3);

        window.resize(800, 500);
        assert_eq!(
            next(&window),
            Event::Resized {
                width: 800,
                height: 500
            }
        );
        target
            .reconfigure(&mut ctx, Extent2D::new(800, 500))
            .unwrap();
        assert_eq!(target.extent(), Extent2D::new(800, 500));
        frame(&mut ctx, &mut target, 240);
        assert_eq!(target.presented_frames(), 4);
        // The presentation engine never called the swapchain stale: the
        // layer's drawable size is the window's.
        assert_eq!(target.stale_rebuilds(), 0);

        target.destroy(&mut ctx);
        // SAFETY: its swapchain is destroyed, and the window still open.
        unsafe { destroy_surface(&ctx, surface) };
    }
}
