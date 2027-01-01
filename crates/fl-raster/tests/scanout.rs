//! The raster thread with a display for its target (brief M4 D9), over an
//! output that is no card: it takes the ring's buffers, counts what it is
//! asked, and once says everything is to be rebuilt, as a card taken back
//! after a switch of terminals does. What a real output adds is KMS, which
//! the boards check.
//!
//! Needs a Vulkan driver that exports dma-bufs with modifiers, which
//! lavapipe does at Mesa 26.2 and not at 25.2; with one that does not, it
//! says so and
//! checks nothing:
//!
//!     cargo test -p fl-raster --features aot,scanout --test scanout -- --ignored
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
use fl_ui::{Draw, LayerOp, Paint, Picture, Scene};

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
            picture: Arc::new(Picture::new(vec![rect])),
        }],
    })
}

#[test]
#[ignore = "needs a Vulkan driver that exports dma-bufs"]
fn frames_go_to_the_output_and_the_ring_is_rebuilt_when_it_says_so() {
    let log = Arc::new(Mutex::new(Log::default()));
    let fake = Fake::new(&log, Some(3), None);
    // Where the run keeps its pipelines: nothing there at the start.
    let kept = std::env::temp_dir().join(format!("fl-scanout-{}", std::process::id()));
    let pipelines = kept.join("pipelines");
    let _ = std::fs::remove_dir_all(&kept);
    // And what it needed of the device's memory, as app 7.
    let memory = fl_raster::memory::Kept {
        path: kept.join("memory"),
        key: 7,
    };
    let raster = match RasterThread::spawn_scanout(
        Box::new(fake),
        Some(pipelines.clone()),
        Some(memory.clone()),
        None,
    ) {
        Ok(r) => r,
        // A driver that exports no dma-buf with a modifier has no ring to
        // test: lavapipe at Mesa 25.2, which a hosted runner has. Said,
        // and not counted as the check it was not.
        Err(e)
            if e.to_string()
                .contains("cannot allocate its own scanout buffers") =>
        {
            println!("SKIPPED: {e}");
            return;
        }
        Err(e) => panic!("{e}"),
    };
    // The target is the mode's size.
    assert_eq!(raster.size(), (320, 240));
    let ring = log.lock().unwrap().imports;
    assert!(ring >= 2, "a ring of {ring}");
    for i in 0..8 {
        assert!(raster.submit(scene(i as f32 / 8.0)));
    }
    let done = raster.finish();
    assert_eq!(done.error, None);
    assert_eq!(done.frames, 8);
    // No pixels are kept of a frame that went to a display.
    assert!(done.last.is_none());
    let log = log.lock().unwrap();
    // Every frame committed; the one the card was lost under refused once
    // and committed again from the new ring.
    assert_eq!((log.commits, log.refused), (8, 1));
    assert_eq!(log.imports, 2 * ring);
    assert!(
        log.shapes.iter().all(|s| *s == (1, 320, 240)),
        "{:?}",
        log.shapes
    );
    // A frame is not waited for by the raster thread: its fence goes with
    // its commit, or, where there is none to give (the commit that sets the
    // mode, a driver that exports none, a frame already drawn), it was
    // waited for and counted. The ring after the card was lost counts anew.
    assert_eq!(log.fenced_modesets, 0);
    assert!(
        log.fenced as u64 + done.fence_waits <= 8,
        "{} fenced, {} waited for",
        log.fenced,
        done.fence_waits
    );
    println!("fenced={} fence_waits={}", log.fenced, done.fence_waits);
    // The frames built pipelines, and the driver's bytes for them are in
    // the file, the owner's alone; there was no file to take any from.
    assert!(!done.pipelines_loaded);
    let meta = std::fs::metadata(&pipelines).expect("the pipelines' file");
    assert!(meta.len() > 0);
    assert_eq!(
        std::os::unix::fs::PermissionsExt::mode(&meta.permissions()) & 0o777,
        0o600
    );
    // What the run allocated at the most is in its file too, as this app's
    // line at this size, with no frame of it clipped: there was no line
    // before, and the next run has this.
    assert!(!done.memory_remembered);
    let (device, host) = done.memory_peak;
    assert!(device > 0, "a frame was drawn from the device's memory");
    let need = device + host.min(8 << 20);
    assert_eq!(
        std::fs::read_to_string(&memory.path).expect("the memory's file"),
        format!(
            "{:016x} 320 240 {need} 0 0 {} {}\n",
            7, done.blocks_peak.0, done.blocks_peak.1
        )
    );
    let meta = std::fs::metadata(&memory.path).expect("the memory's file");
    assert_eq!(
        std::os::unix::fs::PermissionsExt::mode(&meta.permissions()) & 0o777,
        0o600
    );
    let _ = std::fs::remove_dir_all(&kept);
    // And every buffer given back by the end.
    assert!(log.live.is_empty(), "{:?}", log.live);
}

/// A flip that takes a while, as a card's does until the next vblank: the
/// raster thread waits for it between drawing the next frame and committing
/// it, not in that frame's present (#202), so presenting is the commit
/// alone, and every frame still reaches the display one flip at a time.
#[test]
#[ignore = "needs a Vulkan driver that exports dma-bufs"]
fn a_pending_flip_is_waited_for_by_the_raster_loop_not_in_the_present() {
    const FLIP: Duration = Duration::from_millis(30);
    let log = Arc::new(Mutex::new(Log::default()));
    let fake = Fake::new(&log, None, Some(FLIP));
    let raster = match RasterThread::spawn_scanout(
        Box::new(fake),
        None,
        None,
        fl_raster::DeviceAhead::begin(),
    ) {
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
    let begun = Instant::now();
    for i in 0..6 {
        assert!(raster.submit(scene(i as f32 / 6.0)));
    }
    let done = raster.finish();
    let took = begun.elapsed();
    assert_eq!(done.error, None);
    assert_eq!(done.frames, 6);
    assert_eq!(log.lock().unwrap().commits, 6);
    // One flip at a time: each frame after the first waited for the one
    // before.
    assert!(took >= FLIP * 5, "6 frames in {took:?}");
    // And not in its present, which before this waited out most of a flip.
    // The median: the first frame's present, which sets the mode, waits for
    // its drawing instead of handing its fence over.
    let show = done.stages.show.median_us();
    assert!(
        u128::from(show) < FLIP.as_micros() / 3,
        "a present took {show} us"
    );
    // The raster loop's wait, which is where that time went.
    let flip = done.stages.flip.max_us();
    assert!(
        u128::from(flip) > FLIP.as_micros() / 3,
        "the longest flip wait was {flip} us"
    );
}

/// A scene the same as the one on the screen is not drawn: nothing is
/// committed, and it counts as a frame all the same. One that differs is,
/// and so is the last one drawn again, for a screen that lost it, and the
/// scene after that whatever it is.
#[test]
#[ignore = "needs a Vulkan driver that exports dma-bufs"]
fn a_scene_the_same_as_the_one_shown_is_not_drawn_again() {
    let log = Arc::new(Mutex::new(Log::default()));
    let fake = Fake::new(&log, None, None);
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
    let told = Arc::new(Mutex::new(0));
    let first = scene(0.1);
    // Drawn; the same object; made again the same; another; the first.
    for s in [
        Arc::clone(&first),
        Arc::clone(&first),
        scene(0.1),
        scene(0.2),
        first,
    ] {
        let told = Arc::clone(&told);
        assert!(raster.submit_then(s, Some(Box::new(move || *told.lock().unwrap() += 1))));
    }
    // Drawn again, and then the same scene, which is drawn too, and not
    // the one after. Waited for in between: a scene already queued goes
    // before the last is drawn again.
    let committed = |n: usize| {
        let until = Instant::now() + Duration::from_secs(20);
        while log.lock().unwrap().commits < n {
            assert!(Instant::now() < until, "{n} commits in time");
            std::thread::sleep(Duration::from_millis(1));
        }
    };
    committed(3);
    raster.redrawer()();
    committed(4);
    assert!(raster.submit(scene(0.1)));
    assert!(raster.submit(scene(0.1)));
    let done = raster.finish();
    assert_eq!(done.error, None);
    assert_eq!((done.frames, done.unchanged), (7, 3));
    assert_eq!(log.lock().unwrap().commits, 5);
    // Whoever waits for a frame to be shown is told of one that is already.
    assert_eq!(*told.lock().unwrap(), 5);
}
