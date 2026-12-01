//! SIGINT and SIGTERM end a run as its own end would: the loop is asked to
//! exit, so `run-app` prints its report (`--times` among it), the raster
//! thread finishes, and a display's seat is let go. Until this, either
//! signal ended the process where it stood, a board's run with nothing
//! printed, and under `--kms` an interrupt was not always delivered at all.
//!
//! The handler sets a flag and nothing more, which is all a signal handler
//! may safely do; a thread watching it asks the loop to exit. It is
//! installed for one delivery (`SA_RESETHAND`), so a second signal, for a
//! run that does not end when asked, ends the process as before.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

static SIGNALED: AtomicBool = AtomicBool::new(false);

extern "C" fn handle(_: libc::c_int) {
    SIGNALED.store(true, Ordering::SeqCst);
}

/// Watches for SIGINT and SIGTERM until it is dropped, asking `wake`'s loop
/// to exit when one comes.
pub(crate) struct Stop {
    done: Arc<AtomicBool>,
    watcher: Option<std::thread::JoinHandle<()>>,
}

/// Installs the handlers and starts the watcher for this run's loop.
pub(crate) fn on_signal(wake: &fl_shell::Wake) -> Stop {
    for signal in [libc::SIGINT, libc::SIGTERM] {
        // SAFETY: a zeroed sigaction is a valid empty one; the handler only
        // stores to an atomic, which is async-signal-safe.
        unsafe {
            let mut action: libc::sigaction = std::mem::zeroed();
            action.sa_sigaction = handle as extern "C" fn(libc::c_int) as libc::sighandler_t;
            action.sa_flags = libc::SA_RESETHAND;
            libc::sigemptyset(&mut action.sa_mask);
            if libc::sigaction(signal, &action, std::ptr::null_mut()) != 0 {
                eprintln!("fl-dart: cannot handle signal {signal}");
            }
        }
    }
    let done = Arc::new(AtomicBool::new(false));
    let watcher = {
        let (done, wake) = (Arc::clone(&done), wake.clone());
        std::thread::Builder::new()
            .name("fl-stop".into())
            .spawn(move || {
                while !done.load(Ordering::Acquire) {
                    if SIGNALED.load(Ordering::SeqCst) {
                        eprintln!("fl-dart: signaled; ending the run");
                        wake.request_exit();
                        return;
                    }
                    std::thread::sleep(Duration::from_millis(100));
                }
            })
            .ok()
    };
    Stop { done, watcher }
}

impl Drop for Stop {
    fn drop(&mut self) {
        self.done.store(true, Ordering::Release);
        if let Some(w) = self.watcher.take() {
            let _ = w.join();
        }
    }
}
