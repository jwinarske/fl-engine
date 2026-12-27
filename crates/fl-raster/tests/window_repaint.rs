//! A window's frames of which only what changed is drawn (#335), each held
//! to the same frame drawn whole, through resizes. A test of its own
//! process, as what asks for it is read from the environment. With no Vulkan
//! device that presents to a window it says so and checks nothing.
//!
//!     cargo test -p fl-raster --features aot,window --test window_repaint
#![cfg(all(windows, feature = "window"))]
#![allow(clippy::unwrap_used, clippy::panic)]

use std::sync::{Arc, Mutex};
use std::time::Duration;

use fl_platform_win32::{Event, Options, Window};
use fl_raster::window::{Handles, RawDisplayHandle, RawWindowHandle};
use fl_raster::RasterThread;
use fl_ui::{Draw, LayerOp, Paint, Picture, Scene};
use raw_window_handle::{Win32WindowHandle, WindowsDisplayHandle};

fn circle(center: [f32; 2], radius: f32, color: [f32; 4]) -> Draw {
    Draw::Circle {
        center,
        radius,
        paint: Paint {
            color,
            anti_alias: true,
            ..Paint::default()
        },
    }
}

/// A ground of smoothed shapes that stays, and a small one that moves.
fn scene(ground: &Arc<Picture>, frame: usize) -> Arc<Scene> {
    let at = [40.0 + (frame * 17 % 240) as f32, 100.0];
    let moving = Picture {
        draws: vec![circle(at, 9.0, [0.2, 0.7, 0.9, 0.7])],
    };
    let add = |picture| LayerOp::AddPicture {
        dx: 0.0,
        dy: 0.0,
        picture,
    };
    Arc::new(Scene {
        ops: vec![add(Arc::clone(ground)), add(Arc::new(moving))],
    })
}

#[test]
fn a_window_s_frame_of_what_changed_is_the_whole_frame() {
    std::env::set_var("FL_RASTER_REPAINT", "1");
    std::env::set_var("FL_RASTER_CHECK_DAMAGE", "1");
    let window = Window::open(Options {
        title: "fl-raster window repaint test".into(),
        width: 640,
        height: 400,
        visible: false,
        fullscreen: false,
    })
    .unwrap();
    let client = Arc::new(Mutex::new(Some(window.size())));
    let mut handle = Win32WindowHandle::new(std::num::NonZeroIsize::new(window.hwnd()).unwrap());
    handle.hinstance = std::num::NonZeroIsize::new(window.hinstance());
    let says = Arc::clone(&client);
    // SAFETY: the window is live, and the raster thread is finished before
    // it is dropped.
    let handles = unsafe {
        Handles::new(
            RawDisplayHandle::Windows(WindowsDisplayHandle::new()),
            RawWindowHandle::Win32(handle),
            move || *says.lock().unwrap(),
        )
    };
    let (width, height) = window.size();
    let raster = match RasterThread::spawn_window(handles, width, height, None, None) {
        Ok(raster) => raster,
        Err(e) => {
            eprintln!("skipping: {e}");
            return;
        }
    };
    let mut draws = vec![Draw::Color {
        color: [0.95, 0.94, 0.9, 1.0],
        blend_mode: 3,
    }];
    for i in 0..60 {
        let at = [(i * 37 % 800) as f32, (i * 53 % 500) as f32];
        draws.push(circle(at, 14.5, [0.1, i as f32 / 60.0, 0.5, 0.5]));
    }
    let ground = Arc::new(Picture { draws });
    let mut frame = 0;
    let mut draw = |frames: usize| {
        for _ in 0..frames {
            assert!(raster.submit(scene(&ground, frame)));
            raster.wait_drawn();
            frame += 1;
        }
    };
    draw(16);
    for (width, height) in [(800, 500), (640, 400), (480, 300)] {
        window.resize(width, height);
        assert_eq!(
            window.events().recv_timeout(Duration::from_secs(10)),
            Ok(Event::Resized { width, height })
        );
        *client.lock().unwrap() = Some((width, height));
        draw(16);
        // No area for a while, as minimized: recorded and not drawn.
        *client.lock().unwrap() = None;
        draw(2);
        *client.lock().unwrap() = Some((width, height));
        draw(6);
    }
    let done = raster.finish();
    assert_eq!(done.error, None);
    assert_eq!(done.unshown, 0);
    println!(
        "frames={} repainted={} wrong={}",
        done.frames, done.repainted, done.repainted_wrong
    );
    // Not the first of each swapchain's images, four times over.
    assert!(done.repainted >= 40, "{} repainted", done.repainted);
    assert_eq!(done.repainted_wrong, 0);
}
