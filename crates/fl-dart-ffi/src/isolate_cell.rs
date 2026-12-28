//! A value that belongs to one Dart isolate.

use std::cell::UnsafeCell;
use std::sync::atomic::{AtomicBool, Ordering};

use fl_dart_vm::sys;

/// A value only the isolate that was current when it was made reaches,
/// without a lock.
///
/// An isolate is current on one thread at a time, and moving to another is
/// an exit and an entry, which the VM orders. So asking which isolate is
/// current, a read of the thread's own, does what a lock would, which on a
/// small Arm core costs more than most of what is done under it.
pub struct IsolateCell<T> {
    /// Told by its address. Another isolate may have it once this one is
    /// gone, and is then the only one that does.
    owner: sys::Dart_Isolate,
    /// Set while the value is lent, for a native that comes back to it.
    busy: AtomicBool,
    value: UnsafeCell<T>,
}

// SAFETY: `owner` is compared and never followed. The value may be made on
// one thread and dropped on another: `T: Send`.
unsafe impl<T: Send> Send for IsolateCell<T> {}
// SAFETY: `with`, the only way to the value through a shared reference,
// reaches it on the thread its isolate is current on alone, and an isolate is
// current on one at a time, so the value goes from thread to thread as the
// isolate does: `T: Send`.
unsafe impl<T: Send> Sync for IsolateCell<T> {}

impl<T> IsolateCell<T> {
    /// The current isolate's. With none current, nobody's.
    pub fn new(value: T) -> IsolateCell<T> {
        IsolateCell {
            owner: current(),
            busy: AtomicBool::new(false),
            value: UnsafeCell::new(value),
        }
    }

    /// Runs `f` on the value; `None`, and `f` is not run, in another isolate
    /// or in none, and from within another `with` of the same value.
    ///
    /// # Safety
    /// `f` does not leave the isolate: it neither exits it nor shuts it
    /// down. No native does.
    pub unsafe fn with<R>(&self, f: impl FnOnce(&mut T) -> R) -> Option<R> {
        let now = current();
        // Loads and stores alone, which are as cheap as any: past the first
        // test no other thread is here.
        if now != self.owner || now.is_null() || self.busy.load(Ordering::Relaxed) {
            return None;
        }
        self.busy.store(true, Ordering::Relaxed);
        let _done = Done(&self.busy);
        // SAFETY: the value's isolate is current on this thread, and so on
        // no other, until f returns, per this function's contract.
        // No call further up this thread has the value, which the flag says.
        Some(f(unsafe { &mut *self.value.get() }))
    }
}

/// The isolate current on this thread, or null.
#[cfg(not(test))]
fn current() -> sys::Dart_Isolate {
    // SAFETY: asks the thread's own state, whatever that is.
    unsafe { sys::Dart_CurrentIsolate() }
}

#[cfg(test)]
use tests::current;

/// Clears the flag, also where what was run panicked.
struct Done<'a>(&'a AtomicBool);

impl Drop for Done<'_> {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Relaxed);
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
pub(crate) mod tests {
    use super::*;

    thread_local! {
        /// Stands for the VM's: a test's thread is in isolate 8.
        static NOW: std::cell::Cell<usize> = const { std::cell::Cell::new(8) };
    }

    pub(crate) fn current() -> sys::Dart_Isolate {
        NOW.get() as sys::Dart_Isolate
    }

    fn with<T, R>(cell: &IsolateCell<T>, f: impl FnOnce(&mut T) -> R) -> Option<R> {
        // SAFETY: no closure here changes what isolate is current.
        unsafe { cell.with(f) }
    }

    #[test]
    fn a_value_is_reached_once_at_a_time() {
        let cell = IsolateCell::new(1);
        let inner = with(&cell, |v| {
            *v += 1;
            with(&cell, |v| *v = 9)
        });
        assert_eq!(inner, Some(None), "not from within");
        assert_eq!(with(&cell, |v| *v), Some(2));
        let failed = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            with(&cell, |v| {
                *v = 3;
                std::panic::resume_unwind(Box::new("in it"));
            })
        }));
        assert!(failed.is_err());
        assert_eq!(with(&cell, |v| *v), Some(3), "after a panic too");
    }

    #[test]
    fn a_value_is_reached_in_its_own_isolate_only() {
        let cell = IsolateCell::new(1);
        std::thread::scope(|s| {
            s.spawn(|| {
                NOW.set(16);
                assert_eq!(with(&cell, |v| *v = 9), None, "another isolate");
                NOW.set(0);
                assert_eq!(with(&cell, |v| *v = 9), None, "none");
                let nobodys = IsolateCell::new(1);
                assert_eq!(with(&nobodys, |v| *v), None, "made in none");
            });
        });
        NOW.set(16);
        assert_eq!(with(&cell, |v| *v = 9), None);
        NOW.set(8);
        assert_eq!(with(&cell, |v| *v), Some(1));
        // The isolate goes on on another thread.
        std::thread::scope(|s| {
            s.spawn(|| assert_eq!(with(&cell, |v| *v), Some(1)));
        });
    }
}
