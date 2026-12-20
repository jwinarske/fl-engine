//! The raster thread drawing to an AppKit window's layer (#192): a real
//! window, not shown, and the host's own Vulkan driver. With no Vulkan
//! device that presents to a layer it says so and checks nothing.
//!
//!     cargo test -p fl-raster --features aot,window --test window_appkit
//!
//! A program of its own, as AppKit's windows are the main thread's.
#![allow(clippy::unwrap_used, clippy::panic)]

#[cfg(not(all(target_os = "macos", target_arch = "aarch64", feature = "window")))]
fn main() {}

#[cfg(all(target_os = "macos", target_arch = "aarch64", feature = "window"))]
fn main() {
    use std::sync::Arc;

    use fl_platform_appkit::{Options, Window};
    use fl_raster::window::Handles;
    use fl_raster::RasterThread;
    use fl_ui::{Draw, LayerOp, Paint, Picture, Scene};

    let scene = |shade: f32| {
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
    };

    let window = Window::open(Options {
        title: "fl-raster window test".into(),
        width: 640,
        height: 400,
        visible: false,
    })
    .unwrap();
    let state = window.state();
    // SAFETY: the layer is the window's, and the raster thread is finished
    // before the window is dropped.
    let handles = unsafe {
        Handles::metal_layer(window.layer(), move || {
            (!state.minimized()).then(|| state.size())
        })
    };
    let raster = match RasterThread::spawn_window(handles, 640, 400, None, None) {
        Ok(raster) => raster,
        Err(e) => {
            eprintln!("skipping: {e}");
            return;
        }
    };
    // Frames at each size: the swapchain and what is drawn follow the
    // window, resized here while the raster thread has the layer.
    let sizes = [(640, 400), (800, 500), (640, 400), (320, 200)];
    for (i, (width, height)) in sizes.into_iter().enumerate() {
        window.resize(width, height);
        assert_eq!(window.size(), (width, height));
        for j in 0..3 {
            assert!(raster.submit(scene((i * 3 + j) as f32 / 12.0)));
            raster.wait_drawn();
        }
        // One that draws nothing is a frame too.
        assert!(raster.submit(Arc::new(Scene::default())));
        raster.wait_drawn();
    }
    let done = raster.finish();
    assert_eq!(done.error, None);
    assert_eq!(done.unshown, 0);
    assert_eq!(done.frames, 16);
    assert_eq!((done.width, done.height), (320, 200));
    // A window's frames are shown, not kept.
    assert_eq!(done.last, None);
    println!("frames are shown in the window and follow its size ... ok");
}
