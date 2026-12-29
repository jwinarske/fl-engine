//! SIGINT and SIGTERM end a run as its own end would: the loop is asked to
//! exit, so `run-app` prints its report (`--times` among it), the raster
//! thread finishes, and a display's seat is let go. Until this, either
//! signal ended the process where it stood, a board's run with nothing
//! printed, and under `--kms` an interrupt was not always delivered at all.
//! On Windows there are no such signals; Ctrl+C and Ctrl+Break, the console
//! interrupts a run is stopped by, stand in for them.
//!
//! The handler sets a flag and wakes a thread watching it, which asks the
//! loop to exit: on Unix by a byte written to a pipe the watcher waits on,
//! all a signal handler may safely do; on Windows, where the handler runs on
//! a thread of its own, by unparking the watcher. The watcher used to look
//! every 100 ms, and an interrupt took about that long to be heard (#340).
//! It is
//! installed for one delivery (`SA_RESETHAND`, and on Windows by
//! unregistering itself), so a second interrupt, for a run that does not end
//! when asked, ends the process as before.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

static SIGNALED: AtomicBool = AtomicBool::new(false);

/// The pipe a watcher waits on and a handler writes to: made once, by the
/// first watcher, before any handler can write, and kept for the process.
#[cfg(unix)]
mod bell {
    use std::sync::atomic::{AtomicI32, Ordering};
    use std::sync::Once;

    static READ: AtomicI32 = AtomicI32::new(-1);
    static WRITE: AtomicI32 = AtomicI32::new(-1);

    /// Makes the pipe, if it has not been made: both ends close on exec,
    /// and neither blocks, so a handler's write never waits and a watcher
    /// can empty it.
    pub(super) fn make() {
        static MADE: Once = Once::new();
        MADE.call_once(|| {
            let mut fds = [0; 2];
            // Close-on-exec as they are made where the system can, so that
            // a process the app starts meanwhile never has them.
            // SAFETY: `fds` has room for the two descriptors written.
            #[cfg(target_os = "linux")]
            let made = unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC | libc::O_NONBLOCK) };
            // SAFETY: as above.
            #[cfg(not(target_os = "linux"))]
            let made = unsafe { libc::pipe(fds.as_mut_ptr()) };
            if made != 0 {
                eprintln!("fl-dart: no pipe for signals; they are looked for every 100 ms");
                return;
            }
            #[cfg(not(target_os = "linux"))]
            for fd in fds {
                // SAFETY: descriptors just made; flags read and set.
                unsafe {
                    let fd_flags = libc::fcntl(fd, libc::F_GETFD);
                    libc::fcntl(fd, libc::F_SETFD, fd_flags | libc::FD_CLOEXEC);
                    let fl_flags = libc::fcntl(fd, libc::F_GETFL);
                    libc::fcntl(fd, libc::F_SETFL, fl_flags | libc::O_NONBLOCK);
                }
            }
            READ.store(fds[0], Ordering::SeqCst);
            WRITE.store(fds[1], Ordering::SeqCst);
        });
    }

    /// Wakes the watcher. Async-signal-safe: an atomic load and one write,
    /// which fails harmlessly when the pipe is full, a wake being there,
    /// with `errno` as it was, for the code the signal interrupted.
    pub(super) fn ring() {
        let fd = WRITE.load(Ordering::SeqCst);
        if fd >= 0 {
            let errno = errno();
            // SAFETY: a byte from a live buffer to a descriptor kept open;
            // `errno`, where it is known, is this thread's, as it was.
            unsafe {
                libc::write(fd, [1u8].as_ptr().cast(), 1);
                if let Some((at, was)) = errno {
                    *at = was;
                }
            }
        }
    }

    /// This thread's `errno`, where it is and what it holds, on the
    /// systems whose C library is known here; elsewhere it is not kept.
    fn errno() -> Option<(*mut libc::c_int, libc::c_int)> {
        // SAFETY: the C library's own thread-local; always valid to read.
        unsafe {
            #[cfg(target_os = "linux")]
            let at = Some(libc::__errno_location());
            #[cfg(target_os = "android")]
            let at = Some(libc::__errno());
            #[cfg(any(target_vendor = "apple", target_os = "freebsd"))]
            let at = Some(libc::__error());
            #[cfg(not(any(
                target_os = "linux",
                target_os = "android",
                target_vendor = "apple",
                target_os = "freebsd"
            )))]
            let at: Option<*mut libc::c_int> = None;
            at.map(|at| (at, *at))
        }
    }

    /// Waits until it is rung, and empties it; with no pipe, 100 ms.
    pub(super) fn wait() {
        let fd = READ.load(Ordering::SeqCst);
        if fd < 0 {
            // Unparked by its `Stop` being dropped.
            std::thread::park_timeout(std::time::Duration::from_millis(100));
            return;
        }
        let mut ready = libc::pollfd {
            fd,
            events: libc::POLLIN,
            revents: 0,
        };
        // SAFETY: one valid pollfd; no timeout. An interrupted poll returns
        // early, and the caller looks again.
        unsafe { libc::poll(&mut ready, 1, -1) };
        let mut drained = [0u8; 64];
        // SAFETY: reads into a live buffer of its length, until empty.
        while unsafe { libc::read(fd, drained.as_mut_ptr().cast(), drained.len()) } > 0 {}
    }
}

/// The watcher the handler wakes: on Windows the handler is called on a
/// thread of its own, which may take a lock and unpark one.
#[cfg(windows)]
mod bell {
    use std::sync::Mutex;
    use std::thread::Thread;

    static WATCHER: Mutex<Option<Thread>> = Mutex::new(None);

    /// Makes the calling thread the one woken.
    pub(super) fn make() {
        *WATCHER.lock().unwrap_or_else(|e| e.into_inner()) = Some(std::thread::current());
    }

    /// Wakes the watcher, if there is one.
    pub(super) fn ring() {
        if let Some(watcher) = WATCHER.lock().unwrap_or_else(|e| e.into_inner()).as_ref() {
            watcher.unpark();
        }
    }

    /// Waits until it is rung, or unparked by its `Stop` being dropped.
    pub(super) fn wait() {
        std::thread::park();
    }
}

/// Installs the SIGINT and SIGTERM handlers; each stores to [`SIGNALED`]
/// and rings the bell.
#[cfg(unix)]
fn install() {
    extern "C" fn handle(_: libc::c_int) {
        SIGNALED.store(true, Ordering::SeqCst);
        bell::ring();
    }
    // Before the handler: it rings a pipe that is already there.
    bell::make();
    for signal in [libc::SIGINT, libc::SIGTERM] {
        // SAFETY: a zeroed sigaction is a valid empty one; the handler only
        // stores to an atomic and writes to a pipe, both async-signal-safe.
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

/// Installs the console control handler; it stores to [`SIGNALED`] and
/// wakes the watcher.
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
            bell::ring();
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

    // SAFETY: a valid function pointer that stores to an atomic, unparks a
    // thread and unregisters itself; the flag adds it.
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
                // Before the flag is first looked at: a signal after that
                // look rings this, and one before it is seen by it.
                bell::make();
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
                    bell::wait();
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
            #[cfg(unix)]
            bell::ring();
            w.thread().unpark();
            let _ = w.join();
        }
    }
}
