//! The display's vertical blanks, as the system compositor (DWM) times
//! them: when one was, and how far apart they are. What a frame loop's
//! ticks follow on a window, as a KMS display's flips tell them on a
//! board.
//!
//! The compositor gives the times of the monitor it composes to first, the
//! primary: since Windows 8.1 it takes no window to ask of another. A
//! window on a monitor of another rate is paced at the primary's.
//!
//! With nothing on the screen changing the compositor composes nothing,
//! and the blank it gives is the last it composed at, which may be
//! seconds old. It is still one of the display's, and the rate is exact,
//! so the blanks since are where it says; a window being drawn to keeps it
//! composing, and the blank it gives recent.

use std::time::{Duration, Instant};

/// A vertical blank of the display, and the time between two.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Vblank {
    /// One of them: the last the compositor composed at, or one to come, up
    /// to two periods ahead.
    pub at: Instant,
    /// The time between two.
    pub period: Duration,
    /// Blanks a second: the display's refresh rate.
    pub hz: f64,
}

/// `DWM_TIMING_INFO`'s size: dwmapi.h packs it to a byte.
const TIMING_INFO_SIZE: usize = 292;

/// The display's latest blank and its rate, or `None` with no compositor
/// to ask, as in a session that has no display, or a rate it does not
/// know.
pub fn vblank() -> Option<Vblank> {
    let mut info = [0u8; TIMING_INFO_SIZE];
    info[..4].copy_from_slice(&(TIMING_INFO_SIZE as u32).to_ne_bytes());
    let (mut freq, mut now_qpc) = (0i64, 0i64);
    // SAFETY: `info` is a `DWM_TIMING_INFO` of the size its first field
    // says, which the call fills in; the counters are plain integers.
    let (hr, now) = unsafe {
        let hr = DwmGetCompositionTimingInfo(0, info.as_mut_ptr());
        // As close together as they can be: the blank is said in the
        // counter's time, and an `Instant` is wanted.
        let now = Instant::now();
        QueryPerformanceCounter(&mut now_qpc);
        QueryPerformanceFrequency(&mut freq);
        (hr, now)
    };
    if hr < 0 || freq <= 0 {
        return None;
    }
    let u32_at = |at: usize| u32::from_ne_bytes(*info[at..].first_chunk().expect("in the struct"));
    let u64_at = |at: usize| u64::from_ne_bytes(*info[at..].first_chunk().expect("in the struct"));
    // `rateRefresh`, `qpcRefreshPeriod`, then `rateCompose`, `qpcVBlank`.
    let (num, den) = (u32_at(4), u32_at(8));
    let period_qpc = u64_at(12);
    let vblank_qpc = u64_at(28) as i64;
    let hz = if num > 0 && den > 0 {
        f64::from(num) / f64::from(den)
    } else if period_qpc > 0 {
        freq as f64 / period_qpc as f64
    } else {
        return None;
    };
    // Blanks under 20 a second or over 1,000 are not a display's.
    if !(20.0..=1000.0).contains(&hz) {
        return None;
    }
    let to_duration = |ticks: i64| {
        Duration::from_nanos(
            u64::try_from(i128::from(ticks) * 1_000_000_000 / i128::from(freq)).unwrap_or(0),
        )
    };
    let since = now_qpc - vblank_qpc;
    let at = if since >= 0 {
        now.checked_sub(to_duration(since))?
    } else {
        now + to_duration(-since)
    };
    Some(Vblank {
        at,
        period: Duration::from_secs_f64(1.0 / hz),
        hz,
    })
}

#[link(name = "dwmapi")]
extern "system" {
    fn DwmGetCompositionTimingInfo(hwnd: isize, info: *mut u8) -> i32;
}

#[link(name = "kernel32")]
extern "system" {
    fn QueryPerformanceCounter(count: *mut i64) -> i32;
    fn QueryPerformanceFrequency(freq: *mut i64) -> i32;
}

#[cfg(test)]
mod tests {
    use super::*;

    /// On a desktop the compositor answers with a display's rate, and a
    /// blank no later than the second to come: a virtual machine's has been
    /// seen 1.13 periods ahead. Ten asks a short while apart agree on
    /// the rate, and their blanks are whole periods apart, or the same one
    /// while the compositor is idle.
    #[test]
    fn the_compositor_says_when_a_blank_is() {
        let Some(first) = vblank() else {
            eprintln!("no compositor to ask: skipped");
            return;
        };
        assert!((20.0..=1000.0).contains(&first.hz), "{first:?}");
        let ahead = first.at.saturating_duration_since(Instant::now());
        assert!(ahead <= first.period * 2, "{first:?} is {ahead:?} ahead");
        for _ in 0..10 {
            std::thread::sleep(Duration::from_millis(7));
            let next = vblank().expect("the compositor answered once");
            assert!((next.hz - first.hz).abs() < 0.5, "{first:?} then {next:?}");
            let apart = if next.at > first.at {
                next.at - first.at
            } else {
                first.at - next.at
            };
            let periods = apart.as_secs_f64() / first.period.as_secs_f64();
            // Within a tenth of a period of a whole number of them: the
            // counter's jitter and the rate's rounding.
            assert!(
                (periods - periods.round()).abs() < 0.1,
                "{first:?} then {next:?}: {periods} periods apart"
            );
        }
    }
}
