//! The window on a real desktop: what it says of its size, its scale and
//! its close, and a Vulkan swapchain made on it. The windows are not shown.
#![cfg(windows)]
// A helper a test calls is not itself a test to clippy; a failed assumption
// in one should stop the run as it does in a test.
#![allow(clippy::unwrap_used)]

use std::time::Duration;

use fl_platform_win32::{Event, Options, Window};

fn open(width: u32, height: u32) -> Window {
    Window::open(Options {
        title: "fl-platform-win32 test".into(),
        width,
        height,
        visible: false,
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
    let window = open(640, 400);
    assert!(!window.minimized());
    // SAFETY: the window is live.
    unsafe { ShowWindow(window.hwnd(), SW_SHOWMINNOACTIVE) };
    assert_eq!(next(&window), Event::Minimized);
    assert!(window.minimized());
    // What it was, not nothing.
    assert_eq!(window.size(), (640, 400));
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
