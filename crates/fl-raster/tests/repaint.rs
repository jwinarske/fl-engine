//! A display's frames of which only what changed is drawn (#335), over an
//! output that is no card, each held to the same frame drawn whole. A test
//! of its own process, as what turns it on is read from the environment.
//!
//!     cargo test -p fl-raster --features aot,scanout --test repaint -- --ignored
#![cfg(feature = "scanout")]
#![allow(clippy::unwrap_used, clippy::panic)]

use std::collections::HashSet;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use fl_raster::scanout::{
    CommitRequest, DmaBufPlanes, Error, Extent2D, FbHandle, FormatModifierSet, Fourcc, Mode,
    Modifier, OutputEvent, ScanoutOutput,
};
use fl_raster::RasterThread;
use fl_ui::{Clip, Draw, ImageFilter, LayerOp, Paint, Picture, Scene};

#[derive(Default)]
struct Log {
    imports: usize,
    /// The planes of each import, and its size.
    shapes: Vec<(usize, u32, u32)>,
    live: HashSet<u64>,
    commits: usize,
    refused: usize,
    /// Commits that came with a fence for the card to wait on, and those of
    /// them that also set the mode, which a card is not asked to do.
    fenced: usize,
    fenced_modesets: usize,
}

struct Fake {
    log: Arc<Mutex<Log>>,
    formats: Vec<FormatModifierSet>,
    pending: Vec<OutputEvent>,
    /// The commit at which the card is lost and had again: its buffers
    /// gone, the commit refused.
    rebuild_at: Option<usize>,
    next: u64,
    /// How long after its commit a flip is done, as a card's is at the next
    /// vblank; done at once where none.
    flip_after: Option<Duration>,
    /// Flips committed and not yet done, with when they will be.
    flips: Vec<(Instant, OutputEvent)>,
}

impl Fake {
    fn new(log: &Arc<Mutex<Log>>, rebuild_at: Option<usize>, flip_after: Option<Duration>) -> Fake {
        Fake {
            log: Arc::clone(log),
            // What a primary plane commonly takes, and emblema renders to.
            formats: vec![FormatModifierSet::new(
                Fourcc::ARGB8888,
                vec![Modifier::LINEAR],
            )],
            pending: Vec::new(),
            rebuild_at,
            next: 0,
            flip_after,
            flips: Vec::new(),
        }
    }

    /// The flips done by now, among the events.
    fn land(&mut self) {
        let now = Instant::now();
        let (done, later): (Vec<_>, Vec<_>) = std::mem::take(&mut self.flips)
            .into_iter()
            .partition(|(at, _)| *at <= now);
        self.flips = later;
        self.pending.extend(done.into_iter().map(|(_, e)| e));
    }
}

impl ScanoutOutput for Fake {
    fn mode(&self) -> Mode {
        Mode {
            extent: Extent2D::new(320, 240),
            refresh_mhz: 60_000,
        }
    }

    fn supported_formats(&self) -> &[FormatModifierSet] {
        &self.formats
    }

    fn import_dmabuf(&mut self, buffer: DmaBufPlanes) -> Result<FbHandle, Error> {
        let mut log = self.log.lock().unwrap();
        log.imports += 1;
        log.shapes.push((
            buffer.planes.len(),
            buffer.extent.width,
            buffer.extent.height,
        ));
        self.next += 1;
        log.live.insert(self.next);
        Ok(FbHandle(self.next))
    }

    fn release_framebuffer(&mut self, fb: FbHandle) {
        self.log.lock().unwrap().live.remove(&fb.0);
    }

    fn commit(&mut self, request: CommitRequest) -> Result<(), Error> {
        let mut log = self.log.lock().unwrap();
        if self.rebuild_at == Some(log.commits) {
            self.rebuild_at = None;
            log.live.clear();
            self.pending.push(OutputEvent::Reconfigured);
        }
        if !log.live.contains(&request.fb.0) {
            log.refused += 1;
            return Err(Error::Unsupported("a framebuffer of the card before"));
        }
        log.commits += 1;
        // A card waits on the fence before it flips. This is no card, and
        // says the flip is done at once; the frame is drawn regardless.
        if request.in_fence_fd.is_some() {
            log.fenced += 1;
            log.fenced_modesets += usize::from(request.allow_modeset);
        }
        let done = OutputEvent::FlipComplete { fb: request.fb };
        match self.flip_after {
            Some(after) => self.flips.push((Instant::now() + after, done)),
            None => self.pending.push(done),
        }
        Ok(())
    }

    fn poll_events(&mut self) -> Vec<OutputEvent> {
        self.land();
        std::mem::take(&mut self.pending)
    }

    fn wait_for_event(&mut self, timeout_nanos: u64) -> Result<Vec<OutputEvent>, Error> {
        self.land();
        if self.pending.is_empty() {
            let until = Instant::now() + Duration::from_nanos(timeout_nanos);
            let next = self.flips.iter().map(|(at, _)| *at).min();
            std::thread::sleep(next.map_or(until, |at| at.min(until)) - Instant::now().min(until));
            self.land();
        }
        Ok(std::mem::take(&mut self.pending))
    }
}

fn picture(draws: Vec<Draw>) -> LayerOp {
    LayerOp::AddPicture {
        dx: 0.0,
        dy: 0.0,
        picture: Arc::new(Picture { draws }),
    }
}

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

/// A ground of smoothed shapes that stays, a blurred one, and a small one
/// that goes around, now and then over the blurred.
fn scene(ground: &Arc<Picture>, frame: usize) -> Arc<Scene> {
    let turn = frame as f32 * 0.31;
    let at = [160.0 + 110.0 * turn.cos(), 120.0 + 80.0 * turn.sin()];
    Arc::new(Scene {
        ops: vec![
            LayerOp::AddPicture {
                dx: 0.0,
                dy: 0.0,
                picture: Arc::clone(ground),
            },
            LayerOp::PushClipRect {
                ltrb: [180.0, 130.0, 260.0, 200.0],
                clip: Clip::HardEdge,
            },
            LayerOp::PushImageFilter {
                filter: Some(Arc::new(ImageFilter::Blur {
                    sigma_x: 5.0,
                    sigma_y: 5.0,
                    tile: None,
                    bounds: None,
                })),
                dx: 0.0,
                dy: 0.0,
            },
            picture(vec![circle([220.0, 165.0], 20.0, [0.9, 0.3, 0.2, 1.0])]),
            LayerOp::Pop,
            LayerOp::Pop,
            picture(vec![circle(at, 9.0, [0.2, 0.7, 0.9, 0.7])]),
        ],
    })
}

#[test]
#[ignore = "needs a Vulkan driver that exports dma-bufs"]
fn a_frame_of_what_changed_is_the_whole_frame() {
    std::env::set_var("FL_RASTER_REPAINT", "1");
    std::env::set_var("FL_RASTER_CHECK_DAMAGE", "1");
    let log = Arc::new(Mutex::new(Log::default()));
    // The card is lost once on the way, a commit refused and every buffer
    // made again.
    let fake = Fake::new(&log, Some(20), Some(Duration::from_millis(2)));
    let raster = match RasterThread::spawn_scanout(Box::new(fake), None, None, None) {
        Ok(r) => r,
        Err(e)
            if e.to_string()
                .contains("cannot allocate its own scanout buffers") =>
        {
            println!("SKIPPED: {e}");
            return;
        }
        Err(e) => panic!("{e}"),
    };
    let mut draws = vec![Draw::Color {
        color: [0.95, 0.94, 0.9, 1.0],
        blend_mode: 3,
    }];
    for i in 0..60 {
        let at = [(i * 37 % 320) as f32, (i * 53 % 240) as f32];
        draws.push(circle(at, 14.5, [0.1, i as f32 / 60.0, 0.5, 0.5]));
    }
    let ground = Arc::new(Picture { draws });
    let mut last = 0;
    for frame in 0..60 {
        // Every seventh is the one before again, which is not drawn.
        last = if frame % 7 == 6 { last } else { frame };
        assert!(raster.submit(scene(&ground, last)));
        if frame == 40 {
            raster.redrawer()();
        }
    }
    let done = raster.finish();
    assert_eq!(done.error, None);
    assert_eq!(done.frames, 60);
    assert_eq!(log.lock().unwrap().refused, 1);
    println!(
        "repainted={} wrong={} unchanged={}",
        done.repainted, done.repainted_wrong, done.unchanged
    );
    // Most of them: not the first of each ring's buffers, twice, nor after
    // the redraw.
    assert!(done.repainted >= 30, "{} repainted", done.repainted);
    assert_eq!(done.repainted_wrong, 0);
}
