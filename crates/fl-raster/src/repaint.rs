//! What only the changed part of a frame is drawn by (#335), for a target
//! whose buffers keep their pictures and say how old each is: a display's
//! ring ([`crate::scanout`]) and a window's swapchain ([`crate::window`]).

use std::time::{Duration, Instant};

use emblema::{Canvas, Extent2D, PixelFormat};
use fl_ui::Scene;

use crate::damage::{self, Damage};
use crate::{canvas_of, Device, RasterError, Settle};

/// The most of a buffer drawn alone, one in this many: the frame's pass
/// loads and stores all of it however little is drawn, and past some size
/// drawing everything is the less work. On a Raspberry Pi 5 at 1280x1440 a
/// twentieth takes under half a whole frame's time and a half takes more
/// than it (emblema's figures).
const REPAINT_AT_MOST: u64 = 4;

/// How long only what changes is drawn before every buffer is drawn whole
/// again. Nothing calls for it but a fault: a pixel once wrong, by a driver
/// that lost what a buffer held, say, would otherwise stay for as long as
/// the application changes little. Seldom, as an application whose whole
/// frames are slow is late with each.
const WHOLE_EVERY: Duration = Duration::from_secs(5);

/// So many comparisons in a row that found too much changed to draw only
/// that, and the next frames are not compared but drawn whole: first one,
/// then twice as many each time to [`SKIP_AT_MOST`], until one finds
/// little. Reading two scenes of 11,000 draws took 11 ms of a PC's frame of
/// 65, for nothing where all of it moves.
const FRUITLESS: u32 = 4;

/// The most frames in a row not compared: what an application still drawing
/// may go on being drawn whole for once little of it moves, and as many more
/// as a ring has buffers.
const SKIP_AT_MOST: u32 = 8;

/// So long after the last frame was shown, and the one that comes is
/// compared whatever went before: whatever moved has come to rest, and what
/// is left may be a cursor blinking, whose next eight frames are seconds.
/// An application that is only slow has its next frame sooner after the
/// last, having built it meanwhile.
const RESTED: Duration = Duration::from_millis(250);

/// How far, of 255, a pixel of a frame drawn in part may be from the same
/// drawn whole. The part is drawn in a layer, so its edges are smoothed
/// there and not in place: up to 2. And where a 10-bit display's whole frame
/// keeps ten bits, a layer keeps eight, rounded again by each thing blended:
/// up to 4 there, as measured on a Raspberry Pi 5. A gradient in a layer of
/// the application's that is turned or scaled as it is drawn may be further
/// off than this and nothing be amiss: it is dithered by where the layer
/// starts, which a part of the frame moves.
fn levels_allowed(format: PixelFormat) -> u32 {
    match format {
        PixelFormat::Rgb10A2Unorm => 4,
        _ => 2,
    }
}

/// The furthest apart two pixels of `format` are in any channel, in levels
/// of 255, the nearest.
fn levels_off(format: PixelFormat, a: &[u8], b: &[u8]) -> u32 {
    if let (PixelFormat::Rgb10A2Unorm, Ok(a), Ok(b)) = (format, a.try_into(), b.try_into()) {
        let (a, b) = (u32::from_le_bytes(a), u32::from_le_bytes(b));
        let apart = |shift: u32, most: u32| {
            let of = |v: u32| v >> shift & most;
            (of(a).abs_diff(of(b)) * 255 + most / 2) / most
        };
        return apart(0, 1023)
            .max(apart(10, 1023))
            .max(apart(20, 1023))
            .max(apart(30, 3));
    }
    let apart = a.iter().zip(b).map(|(a, b)| u32::from(a.abs_diff(*b)));
    apart.max().unwrap_or(0)
}

/// What is known of the buffers' pictures, for a frame to draw only what
/// has changed of the one it is given (#335). The buffer says how many
/// frames ago its picture was shown; what those since changed is kept here.
#[derive(Default)]
pub(crate) struct Repaint {
    /// On a display unless `FL_RASTER_REPAINT=0`, in a window with
    /// `FL_RASTER_REPAINT=1`.
    pub(crate) on: bool,
    /// `FL_RASTER_CHECK_DAMAGE=1`: each such frame held to a whole one.
    pub(crate) check: bool,
    /// What each frame shown changed, the last first. No more than a ring
    /// has buffers are asked for.
    pub(crate) shown: std::collections::VecDeque<Damage>,
    /// What was changed since: by the frame being drawn, and those before
    /// it that were drawn and not shown.
    since: Option<Damage>,
    /// When a frame was last shown that changed everything, after which
    /// each buffer is drawn whole.
    whole_at: Option<Instant>,
    /// When a frame was last shown.
    shown_at: Option<Instant>,
    /// Comparisons in a row that found too much changed ([`FRUITLESS`]),
    /// and the frames yet to go without one.
    fruitless: u32,
    skip: u32,
    steady: damage::Steady,
    pub(crate) frames: u64,
    /// Of those, the ones not as a whole frame, where that was looked at.
    pub(crate) wrong: u64,
}

impl Repaint {
    /// More than a ring has buffers, or a swapchain is likely to have images:
    /// one older than these reach is drawn whole.
    const KEPT: usize = 8;

    /// `unasked`: whether it is done where `FL_RASTER_REPAINT` says neither.
    pub(crate) fn asked(unasked: bool) -> Repaint {
        let var = |name| std::env::var(name).unwrap_or_default();
        Repaint {
            on: wanted(&var("FL_RASTER_REPAINT"), unasked),
            check: !matches!(var("FL_RASTER_CHECK_DAMAGE").trim(), "" | "0"),
            ..Repaint::default()
        }
    }

    /// Whether the frame changes little enough to be worth waiting for its
    /// buffer first, which says what else it lacks.
    pub(crate) fn small(&self, size: (u32, u32)) -> bool {
        self.on && is_small(self.since.unwrap_or(Damage::All), size)
    }

    /// The rectangle to draw `scene` in, over a picture shown `age` frames
    /// ago, or `None` for all of it. Also where nothing changed: such a
    /// frame is asked for because something may be amiss with the last.
    pub(crate) fn of(&mut self, scene: &Scene, age: u32, size: (u32, u32)) -> Option<[u32; 4]> {
        let missed = usize::try_from(age).ok()?.checked_sub(1)?;
        if missed > self.shown.len() {
            return None;
        }
        let changed = self
            .shown
            .iter()
            .take(missed)
            .fold(self.since?, |all, one| all.and(*one));
        let fits = |d| is_small(d, size);
        match self.steady.repaint(changed, scene, size, fits) {
            d @ Damage::Rect(rect) if fits(d) => Some(rect),
            _ => None,
        }
    }

    /// Whether the frame about to be drawn is worth comparing with the one
    /// before it. Asked once a frame.
    pub(crate) fn compares(&mut self, now: Instant) -> bool {
        if self
            .shown_at
            .is_some_and(|at| now.saturating_duration_since(at) >= RESTED)
        {
            self.fruitless = 0;
            self.skip = 0;
        }
        let compares = self.skip == 0;
        self.skip = self.skip.saturating_sub(1);
        compares
    }

    /// It was compared, and changes `damage` of a target of `size`.
    pub(crate) fn compared(&mut self, damage: Damage, size: (u32, u32), now: Instant) {
        if damage == Damage::Nothing || is_small(damage, size) {
            self.fruitless = 0;
        } else {
            self.fruitless = self.fruitless.saturating_add(1);
            if let Some(times) = self.fruitless.checked_sub(FRUITLESS) {
                self.skip = 1_u32
                    .checked_shl(times)
                    .map_or(SKIP_AT_MOST, |n| n.min(SKIP_AT_MOST));
            }
        }
        self.changed(damage, now);
    }

    /// The frame about to be drawn changes `damage`, or everything, where
    /// it is time for that ([`WHOLE_EVERY`]).
    pub(crate) fn changed(&mut self, damage: Damage, now: Instant) {
        let due = self
            .whole_at
            .is_none_or(|at| now.saturating_duration_since(at) >= WHOLE_EVERY);
        let damage = if due { Damage::All } else { damage };
        self.since = Some(self.since.unwrap_or(Damage::Nothing).and(damage));
    }

    /// The frame drawn last is shown.
    pub(crate) fn presented(&mut self, now: Instant) {
        let changed = self.since.take().unwrap_or(Damage::All);
        if changed == Damage::All {
            self.whole_at = Some(now);
        }
        self.shown_at = Some(now);
        self.shown.push_front(changed);
        self.shown.truncate(Self::KEPT);
    }

    /// Says where the frame just drawn, `only` of it anew, is not as `scene`
    /// drawn whole: `got` is its pixels, and `after` what its target draws
    /// after the scene. It may be [`levels_allowed`] off.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn hold(
        &mut self,
        device: &mut Device,
        format: PixelFormat,
        got: &[u8],
        scene: &Scene,
        only: [u32; 4],
        settle: &mut Settle<'_>,
        after: impl FnOnce(&mut Canvas) -> Result<(), RasterError>,
    ) -> Result<(), RasterError> {
        let size = (device.width, device.height);
        let Device {
            ctx,
            images,
            glyphs,
            gpu,
            ..
        } = device;
        let mut whole = ctx.create_surface(Extent2D::new(size.0, size.1), format)?;
        let drawn = canvas_of(
            ctx, images, glyphs, gpu, size, format, false, scene, 0, None, settle,
        )
        .and_then(|(mut canvas, slots)| {
            after(&mut canvas)?;
            Ok(ctx.draw_with_images(&mut whole, &canvas.finish(), &slots.table)?)
        })
        .and_then(|()| Ok(ctx.read(&mut whole)?));
        ctx.destroy_surface(whole);
        let want = drawn?;
        let bytes = format.bytes_per_pixel() as usize;
        let allowed = levels_allowed(format);
        let (mut far, mut most, mut first) = (0, 0, 0);
        for (i, (a, b)) in got
            .chunks_exact(bytes)
            .zip(want.chunks_exact(bytes))
            .enumerate()
        {
            let off = levels_off(format, a, b);
            most = most.max(off);
            if off > allowed {
                if far == 0 {
                    first = i as u32;
                }
                far += 1;
            }
        }
        if far > 0 {
            self.wrong += 1;
            eprintln!(
                "fl-raster: repaint: {far} pixels are not as in the whole frame, by {most} levels of 255 at the most, {only:?} drawn, the first at {},{}",
                first % size.0,
                first / size.0,
            );
        }
        Ok(())
    }
}

fn is_small(damage: Damage, size: (u32, u32)) -> bool {
    match damage {
        Damage::Rect([l, t, r, b]) => {
            let area = u64::from(r - l) * u64::from(b - t);
            area * REPAINT_AT_MOST <= u64::from(size.0) * u64::from(size.1)
        }
        _ => false,
    }
}

/// What `FL_RASTER_REPAINT` says: `0` no, `1` yes, and otherwise `unasked`.
fn wanted(said: &str, unasked: bool) -> bool {
    match said.trim() {
        "0" => false,
        "1" => true,
        _ => unasked,
    }
}

#[cfg(test)]
mod tests {
    use std::time::{Duration, Instant};

    use super::{wanted, Repaint, WHOLE_EVERY};
    use crate::damage::Damage;

    #[test]
    fn a_display_is_drawn_in_part_unless_told_and_a_window_if_told() {
        for (said, display, window) in [
            ("", true, false),
            ("0", false, false),
            (" 1 ", true, true),
            ("yes", true, false),
        ] {
            assert_eq!(wanted(said, true), display, "{said:?}");
            assert_eq!(wanted(said, false), window, "{said:?}");
        }
    }

    /// An application that never changes but a little: each buffer of a
    /// ring of three is drawn whole once in [`WHOLE_EVERY`], and no more.
    #[test]
    fn every_buffer_is_drawn_whole_now_and_then() {
        let size = (1280, 1440);
        let scene = fl_ui::Scene { ops: Vec::new() };
        let mut repaint = Repaint {
            on: true,
            ..Repaint::default()
        };
        let begun = Instant::now();
        let mut whole = Vec::new();
        // At 60 Hz, for two turns of it and a little.
        for frame in 0..620_u32 {
            let now = begun + Duration::from_micros(16_667) * frame;
            repaint.changed(Damage::Rect([64, 64, 128, 128]), now);
            // A buffer comes round again after the other two.
            let age = if frame < 3 { 0 } else { 3 };
            let only = repaint
                .small(size)
                .then(|| repaint.of(&scene, age, size))
                .flatten();
            if only.is_none() {
                whole.push(frame);
            }
            repaint.presented(now);
        }
        let turn = (WHOLE_EVERY.as_micros() / 16_667 + 1) as u32;
        let of = |first: u32| [first, first + 1, first + 2];
        assert_eq!(whole, [of(0), of(turn), of(2 * turn)].concat());
    }

    /// An application all of which moves is compared ever more seldom, and
    /// one that comes to rest is drawn in part again soon after.
    #[test]
    fn a_scene_that_all_moves_is_seldom_compared() {
        let size = (1280, 1440);
        let mut repaint = Repaint::default();
        let mut frame = |damage| {
            let compares = repaint.compares(Instant::now());
            if compares {
                repaint.compared(damage, size, Instant::now());
            }
            compares
        };
        let large = Damage::Rect([0, 0, 1280, 1000]);
        let compared: Vec<u32> = (0..50).filter(|_| frame(large)).collect();
        assert_eq!(compared, [0, 1, 2, 3, 5, 8, 13, 22, 31, 40, 49]);
        // Once one finds little, each is.
        let small = Damage::Rect([64, 64, 128, 128]);
        let first = (0..50).position(|_| frame(small));
        assert_eq!(first, Some(super::SKIP_AT_MOST as usize));
        assert!((0..50).all(|_| frame(small)));
        // A frame now and then that changes much puts none off.
        assert!((0..50).all(|n| frame(if n % 4 == 0 { small } else { large })));
        assert!((0..50).all(|_| frame(Damage::Nothing)));
    }

    /// What is not compared counts as all changed: a buffer that missed such
    /// a frame is drawn whole, however little those after it change.
    #[test]
    fn a_buffer_that_missed_a_frame_not_compared_is_drawn_whole() {
        let size = (1280, 1440);
        let scene = fl_ui::Scene { ops: Vec::new() };
        let small = Damage::Rect([64, 64, 128, 128]);
        let mut repaint = Repaint {
            on: true,
            ..Repaint::default()
        };
        let now = Instant::now();
        let mut in_part = Vec::new();
        for frame in 0..12 {
            if frame == 5 {
                repaint.changed(Damage::All, now);
            } else {
                repaint.compared(small, size, now);
            }
            in_part.push(repaint.of(&scene, 3, size).is_some());
            repaint.presented(now);
        }
        // The first is whole as nothing was shown before it, and so are the
        // two after for having missed it.
        let whole = |from: usize| from..from + 3;
        for (frame, in_part) in in_part.into_iter().enumerate() {
            let expected = !whole(0).contains(&frame) && !whole(5).contains(&frame);
            assert_eq!(in_part, expected, "frame {frame}");
        }
    }

    /// An application come to rest is compared at once, where frames alone
    /// would have a cursor's blinks drawn whole for seconds; one that is
    /// only slow is not.
    #[test]
    fn a_frame_after_a_rest_is_compared() {
        let size = (1280, 1440);
        let mut repaint = Repaint::default();
        let mut now = Instant::now();
        let mut compared = |frames: u32, apart: Duration, damage| -> u32 {
            (0..frames)
                .filter(|_| {
                    now += apart;
                    let compares = repaint.compares(now);
                    if compares {
                        repaint.compared(damage, size, now);
                    } else {
                        repaint.changed(Damage::All, now);
                    }
                    repaint.presented(now);
                    compares
                })
                .count() as u32
        };
        let slow = Duration::from_millis(200);
        assert_eq!(compared(50, slow, Damage::All), 11);
        let small = Damage::Rect([64, 64, 128, 128]);
        assert_eq!(compared(4, Duration::from_millis(500), small), 4);
    }
}
