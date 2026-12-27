//! The window on a real desktop: what it says of its size, its scale and
//! its close, and a Vulkan swapchain made on it. The windows are not shown.
#![cfg(windows)]
// A helper a test calls is not itself a test to clippy; a failed assumption
// in one should stop the run as it does in a test.
#![allow(clippy::unwrap_used)]

use std::time::Duration;

use fl_platform_win32::{Button, Event, Locks, Modifiers, Options, Win32Keymap, Window};

fn open(width: u32, height: u32) -> Window {
    Window::open(Options {
        title: "fl-platform-win32 test".into(),
        width,
        height,
        visible: false,
        fullscreen: false,
    })
    .unwrap()
}

/// The next event, which a window that is told something says within
/// moments.
fn next(window: &Window) -> Event {
    window
        .events()
        .recv_timeout(Duration::from_secs(10))
        .expect("an event")
}

#[test]
fn a_window_opens_at_the_client_size_asked_for() {
    let window = open(640, 400);
    assert_ne!(window.hwnd(), 0);
    assert_ne!(window.hinstance(), 0);
    assert_eq!(window.size(), (640, 400));
    assert!(window.dpi() >= 96, "{}", window.dpi());
    assert!((window.scale() - f64::from(window.dpi()) / 96.0).abs() < 1e-9);
    // Making it and sizing it are not news.
    assert!(window.events().try_recv().is_err());
}

#[test]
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
    // To the size it has: nothing to tell. The close after it is in order
    // behind it, so it is what comes next.
    window.resize(800, 500);
    window.request_close();
    assert_eq!(next(&window), Event::CloseRequested);
}

#[test]
fn a_resize_is_held_until_a_frame_of_its_size_is_shown() {
    let window = open(640, 400);
    let late = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let told = std::sync::Arc::clone(&late);
    let shown = window.shown(move || {
        told.fetch_add(1, std::sync::atomic::Ordering::AcqRel);
    });
    // Not held until frames are said to come.
    window.resize(720, 450);
    window.request_close();
    assert_eq!(
        next(&window),
        Event::Resized {
            width: 720,
            height: 450
        }
    );
    assert_eq!(next(&window), Event::CloseRequested);
    shown.hold(true);
    let asked = std::time::Instant::now();
    window.resize(800, 500);
    assert_eq!(
        next(&window),
        Event::Resized {
            width: 800,
            height: 500
        }
    );
    // Asked while the resize is held, and told only once it is let go.
    window.request_close();
    std::thread::sleep(Duration::from_millis(20));
    // Held for a tenth of a second at most: a busy machine may have let it
    // go before this looks, which says nothing.
    let early = window.events().try_recv();
    if asked.elapsed() < Duration::from_millis(90) {
        assert!(early.is_err(), "the resize was not held");
    }
    // Another size's frame does not let it go; this one's does.
    shown.frame(640, 400);
    shown.frame(800, 500);
    if early.is_err() {
        assert_eq!(next(&window), Event::CloseRequested);
    }

    // With no frame shown it is let go all the same, in a moment.
    window.resize(700, 450);
    assert_eq!(
        next(&window),
        Event::Resized {
            width: 700,
            height: 450
        }
    );
    window.request_close();
    assert_eq!(next(&window), Event::CloseRequested);
    assert_eq!(window.size(), (700, 450));
    // And told so, for the window to be drawn at it.
    assert!(late.load(std::sync::atomic::Ordering::Acquire) >= 1);
}

#[test]
fn a_close_is_asked_for_and_the_window_stays() {
    let window = open(320, 200);
    window.request_close();
    assert_eq!(next(&window), Event::CloseRequested);
    // Still there to be resized, and to be asked again.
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

/// A move to a display of another scale, as the system tells a window of
/// it: the scale first, then the size it suggests.
#[test]
fn a_change_of_scale_is_told_and_the_suggested_size_taken() {
    #[repr(C)]
    struct Rect {
        left: i32,
        top: i32,
        right: i32,
        bottom: i32,
    }
    #[link(name = "user32")]
    extern "system" {
        fn SendMessageW(hwnd: isize, msg: u32, wparam: usize, lparam: isize) -> isize;
        fn GetWindowRect(hwnd: isize, rect: *mut Rect) -> i32;
    }
    const WM_DPICHANGED: u32 = 0x02E0;
    let window = open(640, 400);
    let (was, dpi) = (window.size(), window.dpi());
    let to = if dpi == 192 { 96 } else { 192 };
    let mut rect = Rect {
        left: 0,
        top: 0,
        right: 0,
        bottom: 0,
    };
    // SAFETY: the window is live and the rectangle valid to write.
    assert_ne!(unsafe { GetWindowRect(window.hwnd(), &mut rect) }, 0);
    // The system's suggestion is a window of the same place and another
    // size: here, forty pixels wider and taller.
    rect.right += 40;
    rect.bottom += 40;
    // SAFETY: sent, not posted, so the rectangle is read before this
    // returns; the words of wparam are the x and y scale.
    unsafe {
        SendMessageW(
            window.hwnd(),
            WM_DPICHANGED,
            (to << 16 | to) as usize,
            std::ptr::from_ref(&rect) as isize,
        );
    }
    assert_eq!(next(&window), Event::ScaleChanged { dpi: to });
    assert_eq!(window.dpi(), to);
    assert_eq!(
        next(&window),
        Event::Resized {
            width: was.0 + 40,
            height: was.1 + 40
        }
    );
}

/// Minimized, a window has nothing to draw to and says so; a size asked
/// for meanwhile is the one it is restored to. Neither takes the user's
/// focus: the window is minimized and restored without being activated.
#[test]
fn a_minimized_window_says_so_and_is_restored_to_the_size_asked_for() {
    #[link(name = "user32")]
    extern "system" {
        fn ShowWindow(hwnd: isize, show: i32) -> i32;
    }
    const SW_SHOWNOACTIVATE: i32 = 4;
    const SW_SHOWMINNOACTIVE: i32 = 7;
    const WM_MOUSEMOVE: u32 = 0x0200;
    const WM_LBUTTONDOWN: u32 = 0x0201;
    let window = open(640, 400);
    assert!(!window.minimized());
    // SAFETY: the window is live.
    unsafe { ShowWindow(window.hwnd(), SW_SHOWMINNOACTIVE) };
    assert_eq!(next(&window), Event::Minimized);
    assert!(window.minimized());
    // What it was, not nothing.
    assert_eq!(window.size(), (640, 400));
    // The mouse is over nothing of it, and presses nothing.
    send(&window, WM_MOUSEMOVE, 0, (20 << 16) | 30);
    send(&window, WM_LBUTTONDOWN, 0, (20 << 16) | 30);
    window.resize(800, 500);
    // The resize is the window's thread's to do, and tells nothing while
    // the window is minimized: a close asked for behind it is told once it
    // is done.
    window.request_close();
    assert_eq!(next(&window), Event::CloseRequested);
    assert!(window.minimized());
    // SAFETY: the window is live.
    unsafe { ShowWindow(window.hwnd(), SW_SHOWNOACTIVATE) };
    assert_eq!(next(&window), Event::Restored);
    assert_eq!(
        next(&window),
        Event::Resized {
            width: 800,
            height: 500
        }
    );
    assert!(!window.minimized());
    assert_eq!(window.size(), (800, 500));
}

/// Restored by another thread, the taskbar's or a test's, a window may be
/// given the mouse before the `WM_SIZE` that says it is restored: it says so
/// first all the same. Here it is told it is minimized and is not, which is
/// how it stands in between.
#[test]
fn a_restored_window_says_so_before_it_tells_of_the_mouse() {
    const WM_SIZE: u32 = 0x0005;
    const SIZE_MINIMIZED: usize = 1;
    const WM_MOUSEMOVE: u32 = 0x0200;
    const WM_LBUTTONDOWN: u32 = 0x0201;
    for (message, first) in [
        (WM_MOUSEMOVE, Event::MouseMoved { x: 30, y: 20 }),
        (WM_LBUTTONDOWN, Event::MouseMoved { x: 30, y: 20 }),
    ] {
        let window = open(640, 400);
        send(&window, WM_SIZE, SIZE_MINIMIZED, 0);
        assert_eq!(next(&window), Event::Minimized);
        send(&window, message, 0, (20 << 16) | 30);
        assert_eq!(next(&window), Event::Restored);
        assert!(!window.minimized());
        assert_eq!(next(&window), first);
        // The size it has is the one it had, which it does not say again.
        assert_eq!(window.size(), (640, 400));
    }
}

/// A size of nothing, or of more than any window is, is taken as the
/// least and the most a window can be, and the window's thread lives.
#[test]
fn a_size_out_of_range_is_taken_as_the_nearest_a_window_can_be() {
    let window = open(640, 400);
    window.resize(0, 0);
    let Event::Resized { width, height } = next(&window) else {
        panic!("a resize");
    };
    assert!(width >= 1 && height >= 1, "{width}x{height}");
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

#[test]
fn two_windows_are_open_at_once_and_each_ends_alone() {
    let (a, b) = (open(320, 200), open(480, 320));
    assert_ne!(a.hwnd(), b.hwnd());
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

/// emblema's Vulkan swapchain on the window: made at the window's size,
/// frames drawn into it and presented, and made again when the window is
/// resized. With no Vulkan device, or one that cannot present to a window,
/// there is nothing to test and the test says so.
#[test]
fn a_swapchain_on_the_window_shows_frames_and_follows_its_size() {
    use emblema::present::PresentTarget;
    use emblema::wsi::{create_window_surface, destroy_surface, PresentMode, SwapchainTarget};
    use emblema::{BackendPreference, Canvas, Color, Context, Extent2D, Paint, Rect};
    use raw_window_handle::{
        RawDisplayHandle, RawWindowHandle, Win32WindowHandle, WindowsDisplayHandle,
    };

    let window = open(640, 400);
    let mut ctx = match Context::new(BackendPreference::Vulkan) {
        Ok(Context::Vulkan(ctx)) => ctx,
        Err(e) => {
            eprintln!("skipping: no Vulkan device ({e})");
            return;
        }
    };
    let mut handle = Win32WindowHandle::new(std::num::NonZeroIsize::new(window.hwnd()).unwrap());
    handle.hinstance = std::num::NonZeroIsize::new(window.hinstance());
    // SAFETY: the handles are the live window's, which outlives the surface.
    let surface = unsafe {
        create_window_surface(
            &ctx,
            RawDisplayHandle::Windows(WindowsDisplayHandle::new()),
            RawWindowHandle::Win32(handle),
        )
    };
    let surface = match surface {
        Ok(surface) => surface,
        Err(e) => {
            eprintln!("skipping: no surface on a window ({e})");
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
            eprintln!("skipping: this device does not present to a window ({e})");
            return;
        }
    };
    assert_eq!(target.extent(), Extent2D::new(640, 400));

    let frame = |ctx: &mut _, target: &mut SwapchainTarget, shade: u8| {
        let mut canvas = Canvas::new(target.extent());
        canvas.clear(Color::rgba8(shade, 96, 200, 255));
        // A frame of a clear alone is nothing to submit.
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

    target.destroy(&mut ctx);
    // SAFETY: its swapchain is destroyed, and the window still open.
    unsafe { destroy_surface(&ctx, surface) };
}

/// What the window is told can be had on a thread of the holder's own, and
/// what it is read from any thread, while the window is open and after.
#[test]
fn events_and_state_are_had_on_other_threads() {
    let mut window = open(640, 400);
    let state = window.state();
    let events = window.take_events();
    let waiter = std::thread::spawn(move || events.recv_timeout(Duration::from_secs(10)));
    window.resize(800, 500);
    assert_eq!(
        waiter.join().unwrap(),
        Ok(Event::Resized {
            width: 800,
            height: 500
        })
    );
    // Nothing is left for the window's own.
    window.request_close();
    assert!(window
        .events()
        .recv_timeout(Duration::from_millis(200))
        .is_err());
    let reader = std::thread::spawn(move || (state.size(), state.minimized(), state.scale()));
    let (size, minimized, scale) = reader.join().unwrap();
    assert_eq!(size, (800, 500));
    assert!(!minimized);
    assert!((scale - window.scale()).abs() < 1e-9);
}

#[link(name = "kernel32")]
extern "system" {
    fn GetCurrentThreadId() -> u32;
}

#[link(name = "user32")]
extern "system" {
    fn PostMessageW(hwnd: isize, msg: u32, wparam: usize, lparam: isize) -> i32;
    fn GetWindowThreadProcessId(hwnd: isize, process: *mut u32) -> u32;
    fn GetKeyboardLayout(thread: u32) -> isize;
    fn SendMessageW(hwnd: isize, msg: u32, wparam: usize, lparam: isize) -> isize;
    fn GetCursor() -> isize;
    fn LoadCursorW(instance: isize, name: *const u16) -> isize;
    fn AttachThreadInput(attach: u32, to: u32, on: i32) -> i32;
    fn OpenClipboard(owner: isize) -> i32;
    fn CloseClipboard() -> i32;
    fn EmptyClipboard() -> i32;
}

/// A message sent to the window, answered before this returns.
fn send(window: &Window, msg: u32, wparam: usize, lparam: isize) {
    // SAFETY: a live window, and a message that carries no pointer.
    unsafe { SendMessageW(window.hwnd(), msg, wparam, lparam) };
}

/// A mouse message for the window, as the system would send it: `x` and
/// `y` packed as a mouse message's `lparam` packs them.
fn post(window: &Window, msg: u32, wparam: usize, x: i32, y: i32) {
    let lparam = ((y as u16 as u32) << 16 | x as u16 as u32) as i32 as isize;
    // SAFETY: the window is live.
    assert_ne!(
        unsafe { PostMessageW(window.hwnd(), msg, wparam, lparam) },
        0
    );
}

/// The mouse's moves, buttons and wheels are told, in order: a button
/// pressed is told coming up outside the window, and as the window loses
/// the mouse, and one that came up without going down in it is not.
///
/// The real cursor is not over a hidden window, so the system says the
/// mouse left it soon after it is asked to watch, at a moment of its own,
/// and a button pressed after may be told with a move before it or not:
/// [`Event::MouseLeft`] and the moves are set aside here, the moves to be
/// looked at after.
#[test]
fn the_mouse_is_told() {
    const WM_MOUSEMOVE: u32 = 0x0200;
    const WM_LBUTTONDOWN: u32 = 0x0201;
    const WM_LBUTTONUP: u32 = 0x0202;
    const WM_RBUTTONDOWN: u32 = 0x0204;
    const WM_MOUSEWHEEL: u32 = 0x020A;
    const WM_XBUTTONDOWN: u32 = 0x020B;
    const WM_XBUTTONUP: u32 = 0x020C;
    const WM_MOUSEHWHEEL: u32 = 0x020E;
    const WM_CAPTURECHANGED: u32 = 0x0215;
    let window = open(320, 200);
    let mut moves = Vec::new();
    let mut told = || loop {
        match next(&window) {
            Event::MouseLeft => {}
            Event::MouseMoved { x, y } => moves.push((x, y)),
            event => return event,
        }
    };
    let button = |button, pressed, x, y| Event::MouseButton {
        button,
        pressed,
        x,
        y,
    };

    post(&window, WM_MOUSEMOVE, 0, 10, 20);
    post(&window, WM_LBUTTONDOWN, 0, 10, 20);
    assert_eq!(told(), button(Button::Left, true, 10, 20));
    // Dragged out past the left edge, and let go there.
    post(&window, WM_MOUSEMOVE, 0, -5, 30);
    post(&window, WM_LBUTTONUP, 0, -5, 30);
    assert_eq!(told(), button(Button::Left, false, -5, 30));

    // An extra button: the high word of `wparam` says which.
    post(&window, WM_XBUTTONDOWN, 2 << 16, 40, 50);
    assert_eq!(told(), button(Button::Forward, true, 40, 50));
    post(&window, WM_XBUTTONUP, 2 << 16, 40, 50);
    assert_eq!(told(), button(Button::Forward, false, 40, 50));

    // A button down as the mouse is taken from the window comes up.
    post(&window, WM_RBUTTONDOWN, 0, 60, 70);
    assert_eq!(told(), button(Button::Right, true, 60, 70));
    post(&window, WM_CAPTURECHANGED, 0, 0, 0);
    assert!(matches!(
        told(),
        Event::MouseButton {
            button: Button::Right,
            pressed: false,
            ..
        }
    ));

    // A button that came up without going down in the window is nobody's,
    // and a wheel turned where the window is not on the screen is not the
    // window's: the next told is the wheels during a drag. The turn is in
    // the high word of `wparam`, signed.
    post(&window, WM_LBUTTONUP, 0, 10, 10);
    post(&window, WM_MOUSEWHEEL, 120 << 16, 0, 0);
    post(&window, WM_LBUTTONDOWN, 0, 80, 90);
    assert_eq!(told(), button(Button::Left, true, 80, 90));
    post(
        &window,
        WM_MOUSEWHEEL,
        (-240i16 as u16 as usize) << 16,
        0,
        0,
    );
    assert!(matches!(
        told(),
        Event::Wheel {
            delta: -240,
            horizontal: false,
            ..
        }
    ));
    post(&window, WM_MOUSEHWHEEL, 120 << 16, 0, 0);
    assert!(matches!(
        told(),
        Event::Wheel {
            delta: 120,
            horizontal: true,
            ..
        }
    ));
    post(&window, WM_LBUTTONUP, 0, 80, 90);
    assert_eq!(told(), button(Button::Left, false, 80, 90));
    // Each move posted, the drag's outside the window among them, and
    // none the window made up but where a button went down.
    for at in [(10, 20), (-5, 30)] {
        assert!(moves.contains(&at), "{at:?} not in {moves:?}");
    }
    for at in &moves {
        assert!(
            [(10, 20), (-5, 30), (40, 50), (60, 70), (80, 90)].contains(at),
            "{at:?}"
        );
    }
}

/// A key message for the window, as the system would send it: `scan` in
/// `lparam`, extended or not, and the bits a release has.
fn post_key(window: &Window, msg: u32, vk: usize, scan: u32, extended: bool) {
    let up = matches!(msg, 0x0101 | 0x0105);
    let lparam = 1 | scan << 16 | u32::from(extended) << 24 | if up { 3 << 30 } else { 0 };
    // SAFETY: the window is live.
    assert_ne!(
        unsafe { PostMessageW(window.hwnd(), msg, vk, lparam as i32 as isize) },
        0
    );
}

/// Keys are told by their XKB keycodes, extended ones and Alt's too, and a
/// key no evdev code is had for is not; the Left Control a layout with
/// AltGr sends with Right Alt, at the same moment, is not told; and the
/// keyboard's loss and a layout's change are.
#[test]
fn keys_are_told() {
    const WM_KILLFOCUS: u32 = 0x0008;
    const WM_INPUTLANGCHANGE: u32 = 0x0051;
    const WM_KEYDOWN: u32 = 0x0100;
    const WM_KEYUP: u32 = 0x0101;
    const WM_SYSKEYDOWN: u32 = 0x0104;
    const WM_SYSKEYUP: u32 = 0x0105;
    let window = open(320, 200);
    // Posted, the keys are not in Windows' own state, which says no
    // modifier is down; its locks are what they are.
    let key = |keycode, pressed| (keycode, pressed, Modifiers::default());
    let told = |window: &Window| match next(window) {
        Event::Key {
            keycode,
            pressed,
            modifiers,
            ..
        } => (keycode, pressed, modifiers),
        other => panic!("not a key: {other:?}"),
    };
    let named = |name| fl_input::xkb::keycode_named(name).unwrap();

    post_key(&window, WM_KEYDOWN, 0x41, 0x1e, false);
    assert_eq!(told(&window), key(named("keyA"), true));
    post_key(&window, WM_KEYUP, 0x41, 0x1e, false);
    assert_eq!(told(&window), key(named("keyA"), false));
    // Extended: Right Control, not Left.
    post_key(&window, WM_KEYDOWN, 0x11, 0x1d, true);
    assert_eq!(told(&window), key(named("controlRight"), true));
    post_key(&window, WM_KEYUP, 0x11, 0x1d, true);
    assert_eq!(told(&window), key(named("controlRight"), false));
    // Alt's, which go on to the system too.
    post_key(&window, WM_SYSKEYDOWN, 0x12, 0x38, false);
    assert_eq!(told(&window), key(named("altLeft"), true));
    post_key(&window, WM_SYSKEYUP, 0x12, 0x38, false);
    assert_eq!(told(&window), key(named("altLeft"), false));

    // No evdev code: not told, so the next told is the key after it.
    post_key(&window, WM_KEYDOWN, 0xff, 0x7f, true);
    post_key(&window, WM_KEYDOWN, 0x42, 0x30, false);
    assert_eq!(told(&window), key(named("keyB"), true));

    // On a layout with AltGr, the Left Control posted with Right Alt, in
    // the same moment of the system's clock, is not told; on one without,
    // it is a key. The window's thread may take the first before the
    // second is posted, or the clock tick between them, and then has no
    // way to know: tried until it was not so.
    // SAFETY: the window is live; plain calls.
    let layout = unsafe {
        GetKeyboardLayout(GetWindowThreadProcessId(
            window.hwnd(),
            std::ptr::null_mut(),
        ))
    };
    let altgr = Win32Keymap::new(layout, Locks::default()).has_altgr();
    let mut dropped = false;
    for _ in 0..20 {
        post_key(&window, WM_KEYDOWN, 0x11, 0x1d, false);
        post_key(&window, WM_KEYDOWN, 0x12, 0x38, true);
        let first = told(&window);
        if first == key(named("altRight"), true) {
            dropped = true;
            break;
        }
        assert_eq!(first, key(named("controlLeft"), true));
        assert_eq!(told(&window), key(named("altRight"), true));
        if !altgr {
            break;
        }
    }
    assert_eq!(
        dropped, altgr,
        "AltGr's Left Control on a layout with AltGr: {altgr}"
    );

    // An input method's key going up is told: it may have gone down
    // before the method was on.
    post_key(&window, WM_KEYUP, 0xe5, 0x1e, false);
    assert_eq!(told(&window), key(named("keyA"), false));

    // A key an input method takes is not told, nor a character given as
    // such, which is no key's.
    post_key(&window, WM_KEYDOWN, 0xe5, 0x1e, false);
    post_key(&window, WM_KEYDOWN, 0xe7, 0x31, false);
    post_key(&window, WM_KEYDOWN, 0x43, 0x2e, false);
    assert_eq!(told(&window), key(named("keyC"), true));
    // Pause from a source that gave no scan code is Pause.
    post_key(&window, WM_KEYDOWN, 0x13, 0, false);
    assert_eq!(told(&window), key(named("pause"), true));

    post_key(&window, WM_KILLFOCUS, 0, 0, false);
    assert_eq!(next(&window), Event::FocusLost);
    // SAFETY: the window is live; a layout id the window passes on.
    unsafe { PostMessageW(window.hwnd(), WM_INPUTLANGCHANGE, 0, 0x0409_0409) };
    assert_eq!(
        next(&window),
        Event::LayoutChanged {
            layout: 0x0409_0409
        }
    );
}

/// The app's cursor is the window's over its client area, the system's
/// over its frame, and none when the app asks for none. Read through the
/// window thread's input state, shared with this one, so the mouse is not
/// moved.
#[test]
fn the_apps_cursor_is_shown_over_the_client_area() {
    use fl_input::MouseCursor;
    const WM_SETCURSOR: u32 = 0x0020;
    const WM_MOUSEMOVE: isize = 0x0200;
    const HTCLIENT: isize = 1;
    const HTCAPTION: isize = 2;
    let window = open(320, 200);
    // SAFETY: plain calls, for a live window and this thread.
    let (window_thread, this) = unsafe {
        (
            GetWindowThreadProcessId(window.hwnd(), std::ptr::null_mut()),
            GetCurrentThreadId(),
        )
    };
    // SAFETY: two live threads' input, joined until the end of the test.
    assert_ne!(unsafe { AttachThreadInput(this, window_thread, 1) }, 0);
    // SAFETY: a null module and a system cursor's id.
    let system = |id: usize| unsafe { LoadCursorW(0, id as *const u16) };
    // The window asked to set it over `hit`, as when the mouse moves:
    // whether it did, and the cursor now.
    let over = |hit: isize| {
        // SAFETY: a live window; the message's own arguments.
        let set = unsafe {
            SendMessageW(
                window.hwnd(),
                WM_SETCURSOR,
                window.hwnd() as usize,
                hit | (WM_MOUSEMOVE << 16),
            )
        };
        // SAFETY: a plain call, of the shared input state.
        (set, unsafe { GetCursor() })
    };

    assert_eq!(over(HTCLIENT), (1, system(32512)), "the arrow at first");
    let mut cursor = window.cursor();
    cursor.activate("text");
    assert_eq!(over(HTCLIENT), (1, system(32513)));
    cursor.activate("pointer");
    assert_eq!(over(HTCLIENT), (1, system(32649)));
    cursor.activate("nwse-resize");
    assert_eq!(over(HTCLIENT), (1, system(32642)));
    // The frame's is the system's.
    assert_eq!(over(HTCAPTION).1, system(32512));
    cursor.activate("none");
    assert_eq!(over(HTCLIENT), (1, 0));
    // One Windows has no cursor for: the arrow.
    cursor.activate("zoom-in");
    assert_eq!(over(HTCLIENT), (1, system(32512)));
    // SAFETY: as above.
    unsafe { AttachThreadInput(this, window_thread, 0) };
    // A cursor kept after its window is gone does nothing.
    drop(window);
    cursor.activate("text");
}

/// The system's clipboard: text put there is read back, any of Unicode's,
/// a zero within it as the replacement character, and it is had with no
/// window open, the process owning it. What was on the clipboard before,
/// as text, is put back after.
#[test]
fn the_clipboard_is_the_systems() {
    use fl_input::text::Clipboard;
    // Some hosts deny a process the clipboard altogether, as a sandbox
    // may: nothing to check there.
    // SAFETY: plain calls, the clipboard opened and closed here.
    unsafe {
        if OpenClipboard(0) == 0 {
            eprintln!(
                "skipped: the clipboard is not this process's to open ({})",
                std::io::Error::last_os_error()
            );
            return;
        }
        CloseClipboard();
    }
    let window = open(320, 200);
    let mut clipboard = fl_platform_win32::Clipboard::new();
    let before = clipboard.text();

    for text in ["fl-engine", "a😄 é\r\nb", ""] {
        clipboard.set_text(text);
        assert_eq!(clipboard.text().as_deref(), Some(text));
    }
    clipboard.set_text("a\0b");
    assert_eq!(clipboard.text().as_deref(), Some("a\u{fffd}b"));
    clipboard.set_text("kept");
    assert!(clipboard.has_text());
    // Another's handle to the same clipboard reads it.
    assert_eq!(
        fl_platform_win32::Clipboard::new().text().as_deref(),
        Some("kept")
    );

    drop(window);
    clipboard.set_text("after");
    assert_eq!(clipboard.text().as_deref(), Some("after"));
    assert_eq!(
        fl_platform_win32::Clipboard::new().text().as_deref(),
        Some("after")
    );

    match before {
        Some(text) => clipboard.set_text(&text),
        // SAFETY: plain calls, the clipboard opened and closed here.
        None => unsafe {
            if OpenClipboard(0) != 0 {
                EmptyClipboard();
                CloseClipboard();
            }
        },
    }
}

/// Full screen, a window has no frame and is the whole of the primary
/// monitor, whatever size it was given, and stays so at a new scale and
/// when it is moved or sized by anyone else.
#[test]
fn a_full_screen_window_is_the_whole_monitor() {
    #[repr(C)]
    #[derive(Default, Debug, PartialEq)]
    struct Rect {
        left: i32,
        top: i32,
        right: i32,
        bottom: i32,
    }
    #[repr(C)]
    #[derive(Default)]
    struct MonitorInfo {
        size: u32,
        monitor: Rect,
        work: Rect,
        flags: u32,
    }
    #[link(name = "user32")]
    extern "system" {
        fn SetThreadDpiAwarenessContext(context: isize) -> isize;
        fn MonitorFromWindow(hwnd: isize, flags: u32) -> isize;
        fn GetMonitorInfoW(monitor: isize, info: *mut MonitorInfo) -> i32;
        fn GetWindowRect(hwnd: isize, rect: *mut Rect) -> i32;
        fn GetWindowLongPtrW(hwnd: isize, index: i32) -> isize;
        fn SendMessageW(hwnd: isize, msg: u32, wparam: usize, lparam: isize) -> isize;
        fn SetWindowPos(
            hwnd: isize,
            after: isize,
            x: i32,
            y: i32,
            cx: i32,
            cy: i32,
            flags: u32,
        ) -> i32;
    }
    const SWP_NOZORDER_NOACTIVATE: u32 = 0x0004 | 0x0010;
    const WM_DPICHANGED: u32 = 0x02E0;
    const WS_CAPTION: isize = 0x00C0_0000;
    const WS_THICKFRAME: isize = 0x0004_0000;
    let window = Window::open(Options {
        title: "fl-platform-win32 test".into(),
        width: 320,
        height: 200,
        visible: false,
        fullscreen: true,
    })
    .unwrap();
    let mut info = MonitorInfo {
        size: std::mem::size_of::<MonitorInfo>() as u32,
        ..MonitorInfo::default()
    };
    let mut rect = Rect::default();
    // SAFETY: this thread reads in physical pixels as the window's does;
    // the window is live and the structures valid to write.
    let style = unsafe {
        SetThreadDpiAwarenessContext(-4);
        assert_ne!(
            GetMonitorInfoW(MonitorFromWindow(window.hwnd(), 1), &mut info),
            0
        );
        assert_ne!(GetWindowRect(window.hwnd(), &mut rect), 0);
        GetWindowLongPtrW(window.hwnd(), -16)
    };
    assert_eq!(style & (WS_CAPTION | WS_THICKFRAME), 0, "{style:#x}");
    assert_eq!(rect, info.monitor);
    let m = &info.monitor;
    let whole = ((m.right - m.left) as u32, (m.bottom - m.top) as u32);
    assert_eq!(window.size(), whole);
    // A new scale, with the small window the system would suggest to keep
    // the size to the eye: it stays the whole monitor, and the window is
    // told only the scale.
    let to = if window.dpi() == 192 { 96 } else { 192 };
    let suggested = Rect {
        left: 0,
        top: 0,
        right: 100,
        bottom: 100,
    };
    // SAFETY: sent, so the rectangle is read before this returns.
    unsafe {
        SendMessageW(
            window.hwnd(),
            WM_DPICHANGED,
            (to << 16 | to) as usize,
            std::ptr::from_ref(&suggested) as isize,
        );
        assert_ne!(GetWindowRect(window.hwnd(), &mut rect), 0);
    }
    assert_eq!(next(&window), Event::ScaleChanged { dpi: to });
    assert_eq!(rect, info.monitor);
    assert_eq!(window.size(), whole);
    assert!(window.events().try_recv().is_err());
    // Moved and sized from outside, as a move to another monitor is: it is
    // put back over its monitor, and the app is told no size but that.
    // SAFETY: the window is live; SetWindowPos waits for its thread.
    unsafe {
        assert_ne!(
            SetWindowPos(window.hwnd(), 0, 10, 10, 100, 100, SWP_NOZORDER_NOACTIVATE),
            0
        );
        assert_ne!(GetWindowRect(window.hwnd(), &mut rect), 0);
    }
    assert_eq!(rect, info.monitor);
    assert_eq!(window.size(), whole);
    assert!(window.events().try_recv().is_err());
}
