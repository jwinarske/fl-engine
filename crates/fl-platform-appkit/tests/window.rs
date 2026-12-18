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

    use fl_platform_appkit::{pump_events, wake, Event, Options, Window};

    pub fn main() {
        let tests: [(&str, fn()); 12] = [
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

    /// Asked a few times, each once: the display's rate, and blanks on one
    /// grid. The window is put behind the others, as only one on a display
    /// has blanks. A display that answers none, as a runner's may, is said.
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
        for next in &told[1..] {
            assert!((next.hz - first.hz).abs() < 0.5, "{first:?} then {next:?}");
            let periods = (next.at - first.at).as_secs_f64() / first.period.as_secs_f64();
            assert!(
                (periods - periods.round()).abs() < 0.1,
                "{first:?} then {next:?}: {periods} periods apart"
            );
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
