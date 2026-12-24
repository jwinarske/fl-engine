//! SIGINT and SIGTERM end a run as its own end would: the loop is asked to
//! exit, so `run-app` prints its report (`--times` among it), the raster
//! thread finishes, and a display's seat is let go. Until this, either
//! signal ended the process where it stood, a board's run with nothing
//! printed, and under `--kms` an interrupt was not always delivered at all.
//! On Windows there are no such signals; Ctrl+C and Ctrl+Break, the console
//! interrupts a run is stopped by, stand in for them.
//!
//! The handler sets a flag and nothing more, which is all a signal handler
//! may safely do; a thread watching it asks the loop to exit. It is
//! installed for one delivery (`SA_RESETHAND`, and on Windows by
//! unregistering itself), so a second interrupt, for a run that does not end
//! when asked, ends the process as before.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

static SIGNALED: AtomicBool = AtomicBool::new(false);

/// Installs the SIGINT and SIGTERM handlers; each only stores to [`SIGNALED`].
#[cfg(unix)]
fn install() {
    extern "C" fn handle(_: libc::c_int) {
        SIGNALED.store(true, Ordering::SeqCst);
    }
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
}

/// Installs the console control handler; it only stores to [`SIGNALED`].
#[cfg(windows)]
fn install() {
    // `dwCtrlType` values from <consoleapi.h>. Ctrl+C and Ctrl+Break are the
    // console's interrupts, and a run is stopped by one of them: CI sends
    // CTRL_BREAK through GenerateConsoleCtrlEvent. Logoff, shutdown, and the
    // console closing are left to the default handler, which ends the
    // process -- on those the OS terminates once a handler returns, so there
    // is no clean shutdown for the watcher to drive.
    const CTRL_C_EVENT: u32 = 0;
    const CTRL_BREAK_EVENT: u32 = 1;
    const TRUE: i32 = 1;
    const FALSE: i32 = 0;

    // `BOOL WINAPI HandlerRoutine(DWORD dwCtrlType)`. WINAPI is the platform's
    // own calling convention, which `extern "system"` names; kernel32, where
    // SetConsoleCtrlHandler lives, is a default import library under MSVC.
    type HandlerRoutine = unsafe extern "system" fn(u32) -> i32;
    extern "system" {
        fn SetConsoleCtrlHandler(handler: Option<HandlerRoutine>, add: i32) -> i32;
    }

    unsafe extern "system" fn handle(ctrl_type: u32) -> i32 {
        if ctrl_type == CTRL_C_EVENT || ctrl_type == CTRL_BREAK_EVENT {
            SIGNALED.store(true, Ordering::SeqCst);
            // One delivery: unregister, so a second interrupt takes the
            // default, which ends the process, as `SA_RESETHAND` does.
            // SAFETY: a valid function pointer; the call only removes it.
            unsafe { SetConsoleCtrlHandler(Some(handle), FALSE) };
            // Handled, so the default -- which would end the process now --
            // does not run; the watcher asks the loop to exit instead.
            TRUE
        } else {
            FALSE
        }
    }

    // SAFETY: a valid function pointer that only stores to an atomic and
    // unregisters itself; the flag adds it.
    if unsafe { SetConsoleCtrlHandler(Some(handle), TRUE) } == 0 {
        eprintln!("fl-dart: cannot handle console control events");
    }
}

/// Watches for an interrupt until it is dropped, and ends the run when one
/// comes.
pub(crate) struct Stop {
    done: Arc<AtomicBool>,
    watcher: Option<std::thread::JoinHandle<()>>,
}

/// Installs the handler and starts the watcher for this run's loop.
pub(crate) fn on_signal(wake: &fl_shell::Wake) -> Stop {
    install();
    watch(Some(wake.clone()))
}

/// Watches for an interrupt once the loop is over, for the frames still to be
/// drawn: they are not waited for after one.
pub(crate) fn while_finishing() -> Stop {
    watch(None)
}

fn watch(wake: Option<fl_shell::Wake>) -> Stop {
    let done = Arc::new(AtomicBool::new(false));
    let watcher = {
        let done = Arc::clone(&done);
        std::thread::Builder::new()
            .name("fl-stop".into())
            .spawn(move || {
                while !done.load(Ordering::Acquire) {
                    if SIGNALED.load(Ordering::SeqCst) {
                        // Said by the loop's watcher, if it was there.
                        if !fl_ui::gpu::ending() {
                            eprintln!("fl-dart: signaled; ending the run");
                        }
                        // The loop may be waiting for a slow device.
                        fl_ui::gpu::end_soon(true);
                        if let Some(wake) = wake {
                            wake.request_exit();
                        }
                        return;
                    }
                    std::thread::park_timeout(Duration::from_millis(100));
                }
            })
            .ok()
    };
    Stop { done, watcher }
}

impl Stop {
    /// The handles the watcher itself holds open, which a count of the
    /// process's includes: on Windows its thread's. Elsewhere a thread opens
    /// no descriptor.
    pub(crate) fn handles(&self) -> usize {
        usize::from(cfg!(windows) && self.watcher.is_some())
    }

    /// The threads the watcher itself adds to a count of the process's: its
    /// own, while it runs.
    pub(crate) fn threads(&self) -> u64 {
        u64::from(self.watcher.is_some())
    }
}

impl Drop for Stop {
    fn drop(&mut self) {
        self.done.store(true, Ordering::Release);
        if let Some(w) = self.watcher.take() {
            w.thread().unpark();
            let _ = w.join();
        }
    }
}
