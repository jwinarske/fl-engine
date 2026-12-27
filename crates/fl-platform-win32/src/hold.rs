//! A resize held until the app has drawn at the new size, as the stock
//! Windows embedder holds one: the window's `WM_SIZE` does not return until
//! a frame of the size it says has been shown, or [`TIMEOUT`] has passed.
//! Until it returns the system shows the window as it was, and not the
//! last frame cut off or over black at the new size.
//!
//! The window's thread waits in short turns, and between them answers
//! what other threads send it: a driver making the swapchain again, or
//! presenting to it, may ask the window something, which would otherwise
//! wait for the hold to end and hold the frame it waits for.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

/// How long a resize is held for a frame at most: the stock embedder's.
/// An app that has not drawn by then is shown as it is, at the new size.
pub(crate) const TIMEOUT: Duration = Duration::from_millis(100);

/// How long the window's thread waits between answering what is sent it.
const TURN: Duration = Duration::from_millis(1);

/// What is called when a resize was let go with no frame of its size shown.
type Late = Box<dyn Fn() + Send>;

/// What a window holds a resize by.
#[derive(Default)]
pub(crate) struct Held {
    /// Whether a frame of each size is to come ([`Shown::hold`]): a resize
    /// is held only then.
    on: AtomicBool,
    /// What to call when one does not come in time.
    late: Mutex<Option<Late>>,
    /// The size a resize waits for a frame of, in physical pixels.
    want: Mutex<Option<(u32, u32)>>,
    told: Condvar,
}

impl Held {
    /// Says a resize to `size`, held while `tell` tells the app of it and
    /// until a frame of it has been shown or [`TIMEOUT`] has passed, with
    /// `between` called between turns of the wait. True if a frame was shown
    /// in time; if none was, what [`Shown::hold`] named is called. Not held
    /// while no frames are to come.
    pub(crate) fn resize(
        &self,
        size: (u32, u32),
        tell: impl FnOnce(),
        between: impl FnMut(),
    ) -> bool {
        self.resize_within(size, TIMEOUT, tell, between)
    }

    /// [`Held::resize`], held for `timeout` at most.
    fn resize_within(
        &self,
        size: (u32, u32),
        timeout: Duration,
        tell: impl FnOnce(),
        mut between: impl FnMut(),
    ) -> bool {
        if !self.on.load(Ordering::Acquire) {
            tell();
            return false;
        }
        // Wanted before it is told, so that a frame shown at once counts.
        *lock(&self.want) = Some(size);
        tell();
        let until = Instant::now() + timeout;
        let shown = loop {
            let want = lock(&self.want);
            let left = until.saturating_duration_since(Instant::now());
            let (mut want, _) = self
                .told
                .wait_timeout_while(want, left.min(TURN), |w| w.is_some())
                .unwrap_or_else(|e| e.into_inner());
            if want.is_none() {
                break true;
            }
            if left.is_zero() {
                *want = None;
                break false;
            }
            drop(want);
            between();
        };
        if !shown {
            if let Some(late) = lock(&self.late).as_ref() {
                late();
            }
        }
        shown
    }

    /// A frame of `size` was shown: a resize waiting for it is done.
    fn shown(&self, size: (u32, u32)) -> bool {
        let mut want = lock(&self.want);
        if *want != Some(size) {
            return false;
        }
        *want = None;
        self.told.notify_all();
        true
    }
}

/// What says to a window when a frame has been shown in it, for its
/// resizes to wait for one of their size ([`crate::Window::shown`]). For
/// any thread; one kept after its window is gone does nothing.
#[derive(Clone)]
pub struct Shown(pub(crate) Arc<crate::window::Shared>);

impl Shown {
    /// What says when frames are shown, `late` being what the window is to
    /// call, on its thread, when a resize is let go with no frame of its
    /// size shown: to draw what it has at the new size, say.
    pub(crate) fn new(
        shared: Arc<crate::window::Shared>,
        late: impl Fn() + Send + 'static,
    ) -> Shown {
        *lock(&shared.held.late) = Some(Box::new(late));
        Shown(shared)
    }

    /// Whether each resize from now on is held until a frame of its size
    /// is shown: only while an app is drawing frames, which is when one of
    /// each size comes. Off until said.
    pub fn hold(&self, on: bool) {
        self.0.held.on.store(on, Ordering::Release);
    }

    /// A frame `width` by `height` physical pixels has been shown. If a
    /// resize was waiting for one of that size, this waits for the system
    /// to have composed it, so that the window is not shown at its new size
    /// before the frame is: what the stock embedder does too.
    pub fn frame(&self, width: u32, height: u32) {
        if self.0.held.shown((width, height)) {
            // SAFETY: no arguments; waits for the next composition.
            unsafe { DwmFlush() };
        }
    }
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

#[link(name = "dwmapi")]
extern "system" {
    fn DwmFlush() -> i32;
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Instant;

    #[test]
    fn a_resize_no_one_is_told_frames_of_is_not_held() {
        let held = Held::default();
        let begun = Instant::now();
        let mut told = false;
        assert!(!held.resize((640, 480), || told = true, || {}));
        assert!(told);
        assert!(begun.elapsed() < TIMEOUT);
    }

    #[test]
    fn a_resize_is_held_until_a_frame_of_its_size() {
        let held = Arc::new(Held::default());
        held.on.store(true, Ordering::Release);
        let shower = Arc::clone(&held);
        let (turn, turned) = std::sync::mpsc::channel();
        let mut turns = 0;
        let shown = held.resize_within(
            (800, 600),
            // Long enough for a busy machine's thread to be run.
            Duration::from_secs(10),
            move || {
                std::thread::spawn(move || {
                    // Not before a turn, however late the waiting thread is
                    // run. If none comes the frame is shown all the same,
                    // and the count below is what fails.
                    let _ = turned.recv_timeout(Duration::from_secs(5));
                    // Another size's frame does not count.
                    assert!(!shower.shown((640, 480)));
                    assert!(shower.shown((800, 600)));
                });
            },
            || {
                turns += 1;
                let _ = turn.send(());
            },
        );
        assert!(shown);
        // What was sent the window's thread was answered while it waited.
        assert!(turns > 0);
        // Nothing waits now: a late frame of the size is no one's.
        assert!(!held.shown((800, 600)));
    }

    #[test]
    fn a_resize_no_frame_comes_for_is_let_go() {
        let held = Held::default();
        held.on.store(true, Ordering::Release);
        let late = Arc::new(AtomicBool::new(false));
        let told = Arc::clone(&late);
        *lock(&held.late) = Some(Box::new(move || told.store(true, Ordering::Release)));
        let begun = Instant::now();
        assert!(!held.resize((800, 600), || {}, || {}));
        assert!(begun.elapsed() >= TIMEOUT);
        // Told it came to nothing, for what the window has to be drawn.
        assert!(late.load(Ordering::Acquire));
        assert!(!held.shown((800, 600)));
    }
}
