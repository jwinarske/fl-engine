//! How closely the loop's waits end to when they were to.
//!
//! Windows ends a wait at a step of its own timer, 15.6 ms apart unless a
//! program asks for less: about a frame at 60 Hz, so a frame was begun up to
//! that late and reached the display a refresh late for it. The others have
//! no such step, and there is nothing to ask.

/// Waits that end within a millisecond or two, from [`FineWaits::begin`]
/// until [`FineWaits::end`] or this is dropped. Asked for only while frames
/// are, as it keeps the processor from its deeper sleep: an app that
/// animates in a minimized window asks for them still, though Windows 11
/// may not give it finer waits there.
#[derive(Default)]
pub(crate) struct FineWaits {
    asked: bool,
}

impl FineWaits {
    pub(crate) fn begin(&mut self) {
        if !self.asked {
            self.asked = system::begin();
        }
    }

    pub(crate) fn end(&mut self) {
        if std::mem::take(&mut self.asked) {
            system::end();
        }
    }
}

impl Drop for FineWaits {
    fn drop(&mut self) {
        self.end();
    }
}

#[cfg(windows)]
mod system {
    /// The steps asked for, in milliseconds: the least every Windows takes.
    const STEP_MS: u32 = 1;

    /// Whether the steps are to be ended: asked for, and given.
    pub(super) fn begin() -> bool {
        // SAFETY: takes a number and returns one; 0 is `TIMERR_NOERROR`.
        unsafe { timeBeginPeriod(STEP_MS) == 0 }
    }

    pub(super) fn end() {
        // SAFETY: as above; each call is for one `begin` that was given.
        unsafe { timeEndPeriod(STEP_MS) };
    }

    #[link(name = "winmm")]
    extern "system" {
        fn timeBeginPeriod(ms: u32) -> u32;
        fn timeEndPeriod(ms: u32) -> u32;
    }
}

#[cfg(not(windows))]
mod system {
    pub(super) fn begin() -> bool {
        false
    }

    pub(super) fn end() {}
}

#[cfg(test)]
mod tests {
    use super::FineWaits;

    /// A wait as the loop's is ends at one of the steps asked for, and not at
    /// the next of the system's own, 15.6 ms apart. On Windows alone: nothing
    /// is asked for elsewhere, and GitHub's Macs can end a wait over 5 ms late.
    #[cfg(windows)]
    #[test]
    fn a_wait_ends_when_it_was_to() {
        use std::sync::{Condvar, Mutex};
        use std::time::{Duration, Instant};

        let mut fine = FineWaits::default();
        fine.begin();
        let (lock, changed) = (Mutex::new(()), Condvar::new());
        let mut late: Vec<Duration> = (0..21)
            .map(|_| {
                let due = Instant::now() + Duration::from_millis(5);
                while Instant::now() < due {
                    let left = due.saturating_duration_since(Instant::now());
                    drop(changed.wait_timeout(lock.lock().unwrap(), left).unwrap());
                }
                due.elapsed()
            })
            .collect();
        late.sort();
        // The lower quartile: a busy machine makes some late, and a step of
        // 15.6 ms makes nearly all.
        assert!(late[5] < Duration::from_millis(5), "{late:?}");
    }

    /// Ended once for each time it was begun, however often either is asked.
    #[test]
    fn it_is_asked_for_once_and_ended_once() {
        let mut fine = FineWaits::default();
        fine.end();
        fine.begin();
        fine.begin();
        assert_eq!(fine.asked, cfg!(windows));
        fine.end();
        assert!(!fine.asked);
        fine.end();
    }
}
