//! The raster thread with a window for its target (#191): a real window,
//! not shown, and the host's own Vulkan driver. With no Vulkan device that
//! presents to a window it says so and checks nothing.
//!
//!     cargo test -p fl-raster --features aot,window --test window
#![cfg(all(windows, feature = "window"))]
#![allow(clippy::unwrap_used, clippy::panic)]

use std::sync::{Arc, Mutex};
use std::time::Duration;

use fl_platform_win32::{Event, Options, Window};
use fl_raster::window::{Handles, RawDisplayHandle, RawWindowHandle};
use fl_raster::RasterThread;
use fl_ui::{Draw, ImageData, LayerOp, Paint, Picture, Scene};
use raw_window_handle::{Win32WindowHandle, WindowsDisplayHandle};

fn scene(shade: f32) -> Arc<Scene> {
    let rect = Draw::Rect {
        ltrb: [10.0, 10.0, 200.0, 120.0],
        paint: Paint {
            color: [shade, 0.2, 0.4, 1.0],
            ..Paint::default()
        },
    };
    Arc::new(Scene {
        ops: vec![LayerOp::AddPicture {
            dx: 0.0,
            dy: 0.0,
            picture: Arc::new(Picture { draws: vec![rect] }),
        }],
    })
}

fn open(width: u32, height: u32) -> Window {
    Window::open(Options {
        title: "fl-raster window test".into(),
        width,
        height,
        visible: false,
        fullscreen: false,
    })
    .unwrap()
}

/// What the test says of the window's client area: its size, or none.
type Client = Arc<Mutex<Option<(u32, u32)>>>;

/// A raster thread drawing a view of the window's size to it, or none
/// where there is no Vulkan device to do it with.
fn raster(window: &Window, client: &Client) -> Option<RasterThread> {
    let mut handle = Win32WindowHandle::new(std::num::NonZeroIsize::new(window.hwnd()).unwrap());
    handle.hinstance = std::num::NonZeroIsize::new(window.hinstance());
    let client = Arc::clone(client);
    // SAFETY: the window is live, and each test finishes its raster thread
    // before the window is dropped.
    let handles = unsafe {
        Handles::new(
            RawDisplayHandle::Windows(WindowsDisplayHandle::new()),
            RawWindowHandle::Win32(handle),
            move || *client.lock().unwrap(),
        )
    };
    let (width, height) = window.size();
    match RasterThread::spawn_window(handles, width, height, None, None) {
        Ok(raster) => Some(raster),
        Err(e) => {
            eprintln!("skipping: {e}");
            None
        }
    }
}

#[test]
fn frames_are_drawn_and_shown_in_the_window() {
    let window = open(640, 400);
    let Some(raster) = raster(&window, &Arc::new(Mutex::new(Some(window.size())))) else {
        return;
    };
    assert_eq!(raster.size(), (640, 400));
    for i in 0..6 {
        assert!(raster.submit(scene(i as f32 / 6.0)));
        raster.wait_drawn();
    }
    let done = raster.finish();
    assert_eq!(done.error, None);
    assert_eq!(done.unshown, 0);
    assert_eq!(done.frames, 6);
    // A window's frames are shown, not kept.
    assert_eq!(done.last, None);
}

/// The swapchain is the window's size, whatever the view's: resized under
/// the raster thread, and told so, the window is still drawn to.
#[test]
fn the_window_resized_is_still_drawn_to() {
    let window = open(640, 400);
    let client: Client = Arc::new(Mutex::new(Some(window.size())));
    let Some(raster) = raster(&window, &client) else {
        return;
    };
    assert!(raster.submit(scene(0.1)));
    raster.wait_drawn();
    for (i, (width, height)) in [(800, 500), (640, 400), (320, 200)].into_iter().enumerate() {
        window.resize(width, height);
        assert_eq!(
            window.events().recv_timeout(Duration::from_secs(10)),
            Ok(Event::Resized { width, height })
        );
        *client.lock().unwrap() = Some((width, height));
        for j in 0..3 {
            assert!(raster.submit(scene((i * 3 + j) as f32 / 9.0)));
            raster.wait_drawn();
        }
    }
    let done = raster.finish();
    assert_eq!(done.error, None);
    assert_eq!(done.unshown, 0);
    assert_eq!(done.frames, 10);
    // What was drawn into followed the window.
    assert_eq!((done.width, done.height), (320, 200));
}

/// A scene the same as the one in the window is not drawn again, until the
/// window is of another size, or has had no area since.
#[test]
fn a_scene_the_same_as_the_one_shown_is_drawn_again_only_for_a_new_size() {
    let window = open(640, 400);
    let client: Client = Arc::new(Mutex::new(Some(window.size())));
    let Some(raster) = raster(&window, &client) else {
        return;
    };
    let draw = || {
        assert!(raster.submit(scene(0.5)));
        raster.wait_drawn();
    };
    // Drawn, and not again.
    draw();
    draw();
    window.resize(800, 500);
    assert_eq!(
        window.events().recv_timeout(Duration::from_secs(10)),
        Ok(Event::Resized {
            width: 800,
            height: 500
        })
    );
    *client.lock().unwrap() = Some((800, 500));
    // Drawn at the new size, and not again.
    draw();
    draw();
    // With no area it is not shown, so it is not left out.
    *client.lock().unwrap() = None;
    draw();
    draw();
    // Drawn with its area back, and not again.
    *client.lock().unwrap() = Some((800, 500));
    draw();
    draw();
    let done = raster.finish();
    assert_eq!(done.error, None);
    assert_eq!((done.width, done.height), (800, 500));
    assert_eq!((done.frames, done.unchanged), (8, 3));
}

/// Each frame draws an image no other does, let go of once it is drawn while
/// the device may be drawing from it still: each is destroyed once its frame
/// has finished, across swapchains made again at another size, and between
/// them a window with no area.
#[test]
fn images_let_go_while_frames_are_drawn_from_them_are_waited_for() {
    /// A mebibyte each.
    const SIDE: u32 = 512;
    let mut early = 0;
    let window = open(640, 400);
    let client: Client = Arc::new(Mutex::new(Some(window.size())));
    let Some(raster) = raster(&window, &client) else {
        return;
    };
    for i in 0..60_u8 {
        if i % 20 == 19 {
            *client.lock().unwrap() = None;
            assert!(raster.submit(scene(0.5)));
            raster.wait_drawn();
            let (width, height) = (640 - u32::from(i), 400 - u32::from(i));
            window.resize(width, height);
            assert_eq!(
                window.events().recv_timeout(Duration::from_secs(10)),
                Ok(Event::Resized { width, height })
            );
            *client.lock().unwrap() = Some((width, height));
        }
        let image = Draw::Image {
            image: Arc::new(ImageData::new(
                SIDE,
                SIDE,
                vec![i; (SIDE * SIDE * 4) as usize],
            )),
            src: [0.0, 0.0, SIDE as f32, SIDE as f32],
            dst: [0.0, 0.0, 300.0, 200.0],
            paint: Paint::default(),
            quality: 1,
        };
        assert!(raster.submit(Arc::new(Scene {
            ops: vec![LayerOp::AddPicture {
                dx: 0.0,
                dy: 0.0,
                picture: Arc::new(Picture { draws: vec![image] }),
            }],
        })));
        if i == 9 {
            raster.wait_drawn();
            early = raster.memory_used().device;
        }
    }
    raster.wait_drawn();
    let grown = raster.memory_used().device.saturating_sub(early);
    let done = raster.finish();
    assert_eq!(done.error, None);
    assert_eq!(done.unshown, 0);
    assert_eq!(done.frames, 63);
    // Destroyed as the run went: fifty more were drawn since `early`.
    assert!(grown < 25 << 20, "{grown} bytes more held");
}

/// A scene that draws nothing is a frame like any other, as an application
/// with nothing to show yet has.
#[test]
fn a_scene_that_draws_nothing_is_shown() {
    let window = open(320, 200);
    let Some(raster) = raster(&window, &Arc::new(Mutex::new(Some(window.size())))) else {
        return;
    };
    for next in [Scene::default().into(), scene(0.3), Scene::default().into()] {
        assert!(raster.submit(next));
        raster.wait_drawn();
    }
    let done = raster.finish();
    assert_eq!(done.error, None);
    assert_eq!(done.unshown, 0);
    assert_eq!(done.frames, 3);
}

/// With nothing to draw to, a frame is recorded and not drawn, and showing
/// takes up again after.
#[test]
fn a_window_that_is_not_drawable_is_not_presented_to() {
    let window = open(320, 200);
    let client: Client = Arc::new(Mutex::new(Some(window.size())));
    let Some(raster) = raster(&window, &client) else {
        return;
    };
    for shown in [true, false, false, true] {
        *client.lock().unwrap() = shown.then(|| window.size());
        assert!(raster.submit(scene(0.5)));
        raster.wait_drawn();
    }
    let done = raster.finish();
    assert_eq!(done.error, None);
    assert_eq!(done.unshown, 0);
    assert_eq!(done.frames, 4);
}

/// With nothing to draw to when the raster thread starts, as a window
/// opened minimized has, the thread starts and shows frames once the window
/// has an area.
#[test]
fn a_window_not_drawable_at_the_start_is_shown_to_later() {
    let window = open(320, 200);
    let client: Client = Arc::new(Mutex::new(None));
    let Some(raster) = raster(&window, &client) else {
        return;
    };
    for shown in [false, true, true] {
        *client.lock().unwrap() = shown.then(|| window.size());
        assert!(raster.submit(scene(0.4)));
        raster.wait_drawn();
    }
    let done = raster.finish();
    assert_eq!(done.error, None);
    assert_eq!(done.unshown, 0);
    assert_eq!(done.frames, 3);
}

/// Minimized while the platform still says it has its area, as when the
/// user minimizes it between the two: the run goes on, and the window is
/// shown again once it is restored. Some drivers then find the surface has
/// no area, which is a frame not shown; this host's (Adreno) presents to a
/// minimized window as to any other, so here that path is not taken.
#[test]
fn a_window_minimized_before_the_platform_says_so_is_not_a_failure() {
    #[link(name = "user32")]
    extern "system" {
        fn ShowWindow(hwnd: isize, show: i32) -> i32;
    }
    const SW_SHOWNOACTIVATE: i32 = 4;
    const SW_SHOWMINNOACTIVE: i32 = 7;
    let window = open(320, 200);
    let client: Client = Arc::new(Mutex::new(Some(window.size())));
    let Some(raster) = raster(&window, &client) else {
        return;
    };
    assert!(raster.submit(scene(0.2)));
    raster.wait_drawn();
    // SAFETY: the window is live.
    unsafe { ShowWindow(window.hwnd(), SW_SHOWMINNOACTIVE) };
    assert_eq!(
        window.events().recv_timeout(Duration::from_secs(10)),
        Ok(Event::Minimized)
    );
    for i in 0..3 {
        assert!(raster.submit(scene(0.4 + i as f32 / 20.0)));
        raster.wait_drawn();
    }
    // SAFETY: the window is live.
    unsafe { ShowWindow(window.hwnd(), SW_SHOWNOACTIVATE) };
    assert_eq!(
        window.events().recv_timeout(Duration::from_secs(10)),
        Ok(Event::Restored)
    );
    assert!(raster.submit(scene(0.6)));
    raster.wait_drawn();
    let done = raster.finish();
    assert_eq!(done.error, None);
    assert_eq!(done.unshown, 0);
    assert_eq!(done.frames, 5);
}
