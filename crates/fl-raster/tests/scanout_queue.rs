//! Frames that wait in line for the display (`FL_RASTER_QUEUE=1`), over an
//! output that takes one commit at a time and refuses another, as a card
//! does. In a file of its own for the environment it sets.
#![cfg(feature = "scanout")]
#![allow(clippy::unwrap_used, clippy::panic)]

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
    refused: usize,
    busy: usize,
    not_imported: usize,
    /// What was committed, and when; what was released.
    commits: Vec<(u64, Instant)>,
    released: usize,
}

/// A card with a flip every `every`.
struct Card {
    log: Arc<Mutex<Log>>,
    formats: Vec<FormatModifierSet>,
    in_flight: Option<(u64, Instant)>,
    every: Duration,
    /// How long the commit after the fourth is refused, from the first time.
    refuses: Duration,
    refused_since: Option<Instant>,
    /// The commit at which the card is lost and had again: its framebuffers
    /// are gone, and it says so.
    lost_at: Option<usize>,
    live: std::collections::HashSet<u64>,
    says: Vec<OutputEvent>,
    /// The commit whose flip never lands.
    stuck_at: Option<usize>,
    /// How long no buffer is taken after the first ring's, from the first.
    imports_none: Duration,
    imports_none_since: Option<Instant>,
}

const EVERY: Duration = Duration::from_millis(20);

/// For a test in which a frame must be in line, the raster thread's next
/// ready well before a flip: a loaded machine does not make it late.
const SLOW: Duration = Duration::from_millis(200);

impl ScanoutOutput for Card {
    fn mode(&self) -> Mode {
        Mode {
            extent: Extent2D::new(320, 240),
            refresh_mhz: 60_000,
        }
    }

    fn supported_formats(&self) -> &[FormatModifierSet] {
        &self.formats
    }

    fn import_dmabuf(&mut self, _: DmaBufPlanes) -> Result<FbHandle, Error> {
        let mut log = self.log.lock().unwrap();
        if log.imports >= 4 && !self.imports_none.is_zero() {
            let since = *self.imports_none_since.get_or_insert_with(Instant::now);
            if since.elapsed() < self.imports_none {
                log.not_imported += 1;
                return Err(Error::Unsupported("no room for a framebuffer"));
            }
        }
        log.imports += 1;
        self.live.insert(log.imports as u64);
        Ok(FbHandle(log.imports as u64))
    }

    fn release_framebuffer(&mut self, fb: FbHandle) {
        self.live.remove(&fb.0);
        self.log.lock().unwrap().released += 1;
    }

    fn commit(&mut self, request: CommitRequest) -> Result<(), Error> {
        let mut log = self.log.lock().unwrap();
        if self.in_flight.is_some() {
            log.refused += 1;
            return Err(Error::Unsupported("a commit while one is pending"));
        }
        if self.lost_at == Some(log.commits.len()) {
            self.lost_at = None;
            self.live.clear();
            self.says.push(OutputEvent::Reconfigured);
        }
        if !self.live.contains(&request.fb.0) {
            return Err(Error::Unsupported("a framebuffer of the card before"));
        }
        if log.commits.len() == 4 && !self.refuses.is_zero() {
            let since = *self.refused_since.get_or_insert_with(Instant::now);
            if since.elapsed() >= self.refuses {
                self.refuses = Duration::ZERO;
            }
        }
        if log.commits.len() == 4 && !self.refuses.is_zero() {
            log.busy += 1;
            return Err(Error::Unsupported("busy with something else"));
        }
        let now = Instant::now();
        log.commits.push((request.fb.0, now));
        let never = self.stuck_at == Some(log.commits.len());
        let lands = now + self.every * if never { 100_000 } else { 1 };
        self.in_flight = Some((request.fb.0, lands));
        Ok(())
    }

    fn poll_events(&mut self) -> Vec<OutputEvent> {
        let done = self.in_flight.take_if(|(_, at)| *at <= Instant::now());
        let mut events = std::mem::take(&mut self.says);
        events.extend(done.map(|(fb, _)| OutputEvent::FlipComplete { fb: FbHandle(fb) }));
        events
    }

    fn wait_for_event(&mut self, timeout_nanos: u64) -> Result<Vec<OutputEvent>, Error> {
        let until = Instant::now() + Duration::from_nanos(timeout_nanos);
        let at = self.in_flight.map_or(until, |(_, at)| at.min(until));
        std::thread::sleep(at.saturating_duration_since(Instant::now()));
        Ok(self.poll_events())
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

/// A raster thread on such a card, with frames in line; none where the
/// driver cannot export its buffers.
fn raster(
    log: &Arc<Mutex<Log>>,
    every: Duration,
    refuses: Duration,
    lost_at: Option<usize>,
    stuck_at: Option<usize>,
) -> Option<RasterThread> {
    raster_importing(log, every, refuses, lost_at, stuck_at, Duration::ZERO)
}

fn raster_importing(
    log: &Arc<Mutex<Log>>,
    every: Duration,
    refuses: Duration,
    lost_at: Option<usize>,
    stuck_at: Option<usize>,
    imports_none: Duration,
) -> Option<RasterThread> {
    static ASKED: std::sync::Once = std::sync::Once::new();
    ASKED.call_once(|| std::env::set_var("FL_RASTER_QUEUE", "1"));
    let card = Card {
        log: Arc::clone(log),
        formats: vec![FormatModifierSet::new(
            Fourcc::ARGB8888,
            vec![Modifier::LINEAR],
        )],
        in_flight: None,
        every,
        refuses,
        refused_since: None,
        lost_at,
        live: Default::default(),
        says: Vec::new(),
        stuck_at,
        imports_none,
        imports_none_since: None,
    };
    match RasterThread::spawn_scanout(Box::new(card), None, None, fl_raster::DeviceAhead::begin()) {
        Ok(raster) => Some(raster),
        Err(e)
            if e.to_string()
                .contains("cannot allocate its own scanout buffers") =>
        {
            println!("SKIPPED: {e}");
            None
        }
        Err(e) => panic!("{e}"),
    }
}

/// Every frame reaches the card, one commit at a time and each as the flip
/// before lands, from a ring one buffer deeper; no buffer is drawn into
/// again while it is shown or waits to be; and the frame that waits as the
/// run goes quiet is shown without another behind it.
#[test]
#[ignore = "needs a Vulkan driver that exports dma-bufs"]
fn a_frame_waits_in_line_for_the_display() {
    let log = Arc::new(Mutex::new(Log::default()));
    let Some(raster) = raster(&log, SLOW, Duration::from_millis(3), None, None) else {
        return;
    };
    for i in 0..8 {
        assert!(raster.submit(scene(i as f32 / 8.0)));
    }
    let until = Instant::now() + Duration::from_secs(5);
    while log.lock().unwrap().commits.len() < 8 && Instant::now() < until {
        std::thread::sleep(Duration::from_millis(2));
    }
    {
        let log = log.lock().unwrap();
        assert_eq!(log.commits.len(), 8, "with the raster thread idle");
        assert_eq!(log.imports, 4);
        assert_eq!(log.refused, 0);
        assert!(log.busy >= 1);
        for pair in log.commits.windows(2) {
            assert!(pair[1].1 - pair[0].1 >= SLOW, "{:?}", log.commits);
        }
        // As a frame is drawn, the three before it are on the screen, on
        // their way to it and in line.
        for four in log.commits.windows(4) {
            assert!(four[..3].iter().all(|before| before.0 != four[3].0));
        }
        let took = log.commits[7].1 - log.commits[1].1;
        println!("7 frames {took:?} apart, {:?} at best", SLOW * 6);
        assert!(took < SLOW * 6 + SLOW * 4, "a flip was missed: {took:?}");
    }
    let done = raster.finish();
    assert_eq!(done.error, None);
    assert_eq!(done.frames, 8);
    let log = log.lock().unwrap();
    assert_eq!(log.released, 4);
}

/// The card lost with a frame in line, and had again: the ring is made
/// again, the run goes on, and what is drawn after is shown.
#[test]
#[ignore = "needs a Vulkan driver that exports dma-bufs"]
fn a_card_lost_with_a_frame_in_line_is_drawn_to_again() {
    let log = Arc::new(Mutex::new(Log::default()));
    let Some(raster) = raster(&log, EVERY, Duration::ZERO, Some(3), None) else {
        return;
    };
    for i in 0..8 {
        assert!(raster.submit(scene(i as f32 / 8.0)));
    }
    raster.wait_drawn();
    let until = Instant::now() + Duration::from_millis(500);
    while Instant::now() < until {
        std::thread::sleep(Duration::from_millis(5));
    }
    let done = raster.finish();
    assert_eq!(done.error, None);
    assert_eq!(done.frames, 8);
    let log = log.lock().unwrap();
    let after = log.commits.iter().filter(|(fb, _)| *fb > 4).count();
    println!("{} shown, {after} of them after", log.commits.len());
    assert_eq!((log.imports, log.refused), (8, 0));
    // What was in line went with the card, and the last frame did not.
    assert!((3..=5).contains(&after), "{after}");
}

/// A display that stops flipping with a frame in line does not keep the run
/// from ending.
#[test]
#[ignore = "needs a Vulkan driver that exports dma-bufs"]
fn a_display_that_stops_flipping_does_not_keep_the_run() {
    let log = Arc::new(Mutex::new(Log::default()));
    let Some(raster) = raster(&log, EVERY, Duration::ZERO, None, Some(3)) else {
        return;
    };
    for i in 0..4 {
        assert!(raster.submit(scene(i as f32 / 4.0)));
    }
    raster.wait_drawn();
    let (said, heard) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let _ = said.send(raster.finish().frames);
    });
    let frames = heard.recv_timeout(Duration::from_secs(20));
    assert_eq!(frames, Ok(4), "still waiting for the display");
    assert_eq!(log.lock().unwrap().commits.len(), 3);
}

/// A frame the display refuses for longer than it is tried is drawn again,
/// until the display takes it, with nothing more asked of the raster thread.
#[test]
#[ignore = "needs a Vulkan driver that exports dma-bufs"]
fn a_frame_given_up_on_is_drawn_again() {
    let log = Arc::new(Mutex::new(Log::default()));
    let Some(raster) = raster(&log, SLOW, Duration::from_millis(1300), None, None) else {
        return;
    };
    for i in 0..5 {
        assert!(raster.submit(scene(i as f32 / 5.0)));
    }
    let until = Instant::now() + Duration::from_secs(10);
    while log.lock().unwrap().commits.len() < 5 && Instant::now() < until {
        std::thread::sleep(Duration::from_millis(5));
    }
    {
        let log = log.lock().unwrap();
        assert_eq!(log.commits.len(), 5, "the last frame was not shown");
        assert!(log.commits[4].0 > 4 && log.imports >= 8);
        assert_eq!(log.refused, 0);
    }
    assert_eq!(raster.finish().error, None);
}

/// An application that goes on drawing while the display refuses its frames,
/// longer than a commit is tried and into the next ring, goes on: what it
/// drew meanwhile is late, and is no error.
#[test]
#[ignore = "needs a Vulkan driver that exports dma-bufs"]
fn frames_drawn_while_the_display_refuses_are_no_error() {
    let log = Arc::new(Mutex::new(Log::default()));
    let Some(raster) = raster(&log, SLOW, Duration::from_millis(2300), None, None) else {
        return;
    };
    let until = Instant::now() + Duration::from_secs(10);
    let mut drawn = 0;
    while log.lock().unwrap().commits.len() < 8 && Instant::now() < until {
        assert!(raster.submit(scene((drawn % 50) as f32 / 50.0)));
        drawn += 1;
        std::thread::sleep(Duration::from_millis(30));
    }
    let done = raster.finish();
    assert_eq!((done.error, done.frames), (None, drawn));
    let log = log.lock().unwrap();
    println!("{} commits, {} refused", log.commits.len(), log.busy);
    assert!(log.commits.len() >= 8, "nothing shown after");
    assert!(log.imports >= 8);
}

/// A ring that cannot be made again for a while, after a frame was given up
/// on, is made once it can, with nothing more asked of the raster thread.
#[test]
#[ignore = "needs a Vulkan driver that exports dma-bufs"]
fn a_ring_that_could_not_be_made_is_made_later() {
    let log = Arc::new(Mutex::new(Log::default()));
    let refuses = Duration::from_millis(1100);
    let none = Duration::from_millis(1500);
    let Some(raster) = raster_importing(&log, SLOW, refuses, None, None, none) else {
        return;
    };
    for i in 0..5 {
        assert!(raster.submit(scene(i as f32 / 5.0)));
    }
    let until = Instant::now() + Duration::from_secs(10);
    while log.lock().unwrap().commits.len() < 5 && Instant::now() < until {
        std::thread::sleep(Duration::from_millis(5));
    }
    assert_eq!(raster.finish().error, None);
    let log = log.lock().unwrap();
    assert!(log.not_imported > 0);
    assert_eq!(log.commits.len(), 5, "the last frame was not shown");
}

/// The frame in line as a run ends is shown before the ring goes. It is
/// waited for no longer than a tenth of a second, which a loaded machine may
/// take over it: once in three runs is enough, as without the wait it is
/// shown in none.
#[test]
#[ignore = "needs a Vulkan driver that exports dma-bufs"]
fn the_last_frame_of_a_run_is_shown() {
    let mut shown = 0;
    for _ in 0..3 {
        let log = Arc::new(Mutex::new(Log::default()));
        let Some(raster) = raster(&log, EVERY, Duration::ZERO, None, None) else {
            return;
        };
        for i in 0..3 {
            assert!(raster.submit(scene(i as f32 / 3.0)));
        }
        let done = raster.finish();
        assert_eq!((done.error, done.frames), (None, 3));
        shown = log.lock().unwrap().commits.len();
        if shown == 3 {
            break;
        }
    }
    assert_eq!(shown, 3);
}
