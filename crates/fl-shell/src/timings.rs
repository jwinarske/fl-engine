//! When each frame was built and drawn, for the app that asks
//! (`PlatformDispatcher.onReportTimings`, which the framework's
//! `SchedulerBinding.addTimingsCallback` sets), told in batches as the
//! engine's `Shell::OnFrameRasterized` tells them.

use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

/// The integers dart:ui's `FrameTiming` is made of: six times, four figures
/// of raster caches fl-engine has none of, and the frame's number.
const ROW: usize = 11;

/// Frames told at once at the most: with this many they are due, whatever
/// the time.
const BATCH: usize = 100;

/// The longest a frame waits to be told of. The tools that read a debug
/// build's want them within 100 ms; a release build's app is woken less.
const BATCH_FOR: Duration = Duration::from_millis(if cfg!(feature = "jit") { 100 } else { 1000 });

/// When a frame was built and drawn: dart:ui's `FrameTiming`.
#[derive(Clone, Copy, Debug)]
pub struct FrameTiming {
    /// The vsync tick it was begun for.
    pub vsync: Instant,
    pub build_start: Instant,
    /// The scene's `render`.
    pub build_finish: Instant,
    /// The raster thread took it up.
    pub raster_start: Instant,
    /// And had shown it: any wait for the frame before to reach the screen
    /// is in this, as it is where the engine presents.
    pub raster_finish: Instant,
    /// `raster_finish` by the system's clock.
    pub raster_finish_wall: SystemTime,
    /// Its number ([`crate::Wake::number_frame`]).
    pub number: i64,
}

impl FrameTiming {
    /// As dart:ui takes it, its times in microseconds from `epoch`, which
    /// is what `_beginFrame`'s are from.
    pub(crate) fn row(&self, epoch: Instant) -> [i64; ROW] {
        let us = |d: Duration| i64::try_from(d.as_micros()).unwrap_or(i64::MAX);
        let at = |t: Instant| us(t.saturating_duration_since(epoch));
        let wall = self.raster_finish_wall.duration_since(UNIX_EPOCH);
        [
            at(self.vsync),
            at(self.build_start),
            at(self.build_finish),
            at(self.raster_start),
            at(self.raster_finish),
            us(wall.unwrap_or_default()),
            0,
            0,
            0,
            0,
            self.number,
        ]
    }
}

/// The frames drawn and not yet told of.
#[derive(Debug, Default)]
pub(crate) struct Unreported {
    /// [`FrameTiming::row`]s, end to end.
    rows: Vec<i64>,
    /// When they are to be told, if there are any.
    due: Option<Instant>,
    /// The first was told: it goes at once, and the rest in batches.
    begun: bool,
}

impl Unreported {
    /// One more, drawn as of `now`: whether what there is is due sooner
    /// than it was.
    pub(crate) fn push(&mut self, row: [i64; ROW], now: Instant) -> bool {
        self.rows.extend_from_slice(&row);
        let at = if !self.begun || self.rows.len() >= BATCH * ROW {
            now
        } else {
            now + BATCH_FOR
        };
        self.begun = true;
        let sooner = self.due.is_none_or(|due| at < due);
        if sooner {
            self.due = Some(at);
        }
        sooner
    }

    /// When they are to be told, if there are any.
    pub(crate) fn due(&self) -> Option<Instant> {
        self.due
    }

    /// All there are, once they are due. The time is read only where there
    /// are any.
    pub(crate) fn take_due(&mut self, now: impl FnOnce() -> Instant) -> Option<Vec<i64>> {
        self.due.take_if(|due| now() >= *due)?;
        Some(std::mem::take(&mut self.rows))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn row(number: i64) -> [i64; ROW] {
        let mut row = [0; ROW];
        row[ROW - 1] = number;
        row
    }

    #[test]
    fn a_row_is_as_dart_ui_reads_it() {
        let epoch = Instant::now();
        let at = |ms| epoch + Duration::from_millis(ms);
        let timing = FrameTiming {
            vsync: at(1),
            build_start: at(2),
            build_finish: at(3),
            raster_start: at(4),
            raster_finish: at(5),
            raster_finish_wall: UNIX_EPOCH + Duration::from_secs(6),
            number: 7,
        };
        assert_eq!(
            timing.row(epoch),
            [1000, 2000, 3000, 4000, 5000, 6_000_000, 0, 0, 0, 0, 7]
        );
    }

    #[test]
    fn the_first_is_due_at_once_and_the_rest_together() {
        let now = Instant::now();
        let mut told = Unreported::default();
        assert_eq!(told.take_due(|| now), None);
        assert!(told.push(row(1), now));
        assert_eq!(told.take_due(|| now), Some(row(1).to_vec()));
        assert_eq!(told.due(), None);

        // The first of a batch says when; those after it do not put it off.
        assert!(told.push(row(2), now));
        let later = now + BATCH_FOR / 2;
        assert!(!told.push(row(3), later));
        assert_eq!(told.due(), Some(now + BATCH_FOR));
        assert_eq!(told.take_due(|| later), None);
        let both = [row(2), row(3)].concat();
        assert_eq!(told.take_due(|| now + BATCH_FOR), Some(both));
    }

    #[test]
    fn a_full_batch_does_not_wait() {
        let now = Instant::now();
        let mut told = Unreported::default();
        told.push(row(0), now);
        told.take_due(|| now);
        for n in 1..BATCH as i64 {
            assert_eq!(told.push(row(n), now), n == 1);
        }
        assert_eq!(told.take_due(|| now), None);
        assert!(told.push(row(100), now));
        assert_eq!(
            told.take_due(|| now).map(|rows| rows.len()),
            Some(BATCH * ROW)
        );
    }
}
