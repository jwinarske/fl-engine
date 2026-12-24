//! Memory running short, as the Linux kernel says it: pressure stall
//! information, the time tasks spend waiting for memory to be reclaimed.
//! A trigger is written to a pressure file and the file polled; the kernel
//! wakes the poll when the stall in a window passes the threshold. The
//! run's own cgroup is asked first (`memory.pressure`), which says how its
//! own tasks stall, whether the limit they meet is the unit's
//! (`MemoryHigh`) or the board's; where that cannot be opened, as in a
//! cgroup not delegated to the user, the system's (`/proc/pressure/memory`).
//! A kernel without either (`CONFIG_PSI` off, or `psi=0`, a Raspberry Pi
//! OS default), or an older one that lets only a privileged process set a
//! trigger, is watched by nothing, as before.
//!
//! `FL_MEMORY_PRESSURE` sets the trigger, as the kernel reads it
//! (`some|full <stall µs> <window µs>`), or `off` for none. An
//! unprivileged process's window must be a multiple of two seconds.

use std::io::Write;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::fs::OpenOptionsExt;
use std::path::PathBuf;
use std::time::Duration;

/// The trigger where none is given: tasks stalled for 150 ms of any two
/// seconds. Android's low-memory daemon calls 70 ms of one second medium
/// pressure, the point at which it asks apps to trim; this is that share
/// over the shortest window an unprivileged process may ask for.
const TRIGGER: &str = "some 150000 2000000";

/// The least time between two reports. The kernel reports once a window
/// while the stall lasts; what is trimmed is made again by the frames
/// that follow, which is no help repeated every two seconds.
const HOLD_OFF: Duration = Duration::from_secs(10);

/// Watches for memory pressure until it is dropped.
pub(crate) struct Watch {
    stop: OwnedFd,
    watcher: Option<std::thread::JoinHandle<()>>,
}

/// The trigger `FL_MEMORY_PRESSURE` with this value asks for: `None` for
/// no watch. A value the kernel would refuse is said and the default kept.
fn trigger_of(value: Option<&str>) -> Option<String> {
    let Some(value) = value.map(str::trim).filter(|v| !v.is_empty()) else {
        return Some(TRIGGER.to_owned());
    };
    if value == "off" || value == "0" {
        return None;
    }
    let mut parts = value.split_ascii_whitespace();
    let kind = parts.next().filter(|k| matches!(*k, "some" | "full"));
    let stall = parts.next().and_then(|n| n.parse::<u64>().ok());
    let window = parts.next().and_then(|n| n.parse::<u64>().ok());
    match (kind, stall, window, parts.next()) {
        // The kernel's own bounds on a window, half a second to ten.
        (Some(kind), Some(stall), Some(window), None)
            if stall > 0 && stall <= window && (500_000..=10_000_000).contains(&window) =>
        {
            Some(format!("{kind} {stall} {window}"))
        }
        _ => {
            eprintln!(
                "fl-dart: FL_MEMORY_PRESSURE={value:?} is not `off` or \
                 `some|full <stall us> <window us>`; using {TRIGGER:?}"
            );
            Some(TRIGGER.to_owned())
        }
    }
}

/// The process's cgroup in the unified hierarchy, from `/proc/self/cgroup`:
/// the path after `0::`. `None` for the root, which has no pressure file,
/// and for a system with no unified hierarchy.
fn own_cgroup(text: &str) -> Option<&str> {
    text.lines()
        .find_map(|line| line.strip_prefix("0::"))
        .map(str::trim)
        .filter(|path| path.starts_with('/') && *path != "/" && !path.contains(".."))
}

/// The pressure files to try, the run's own cgroup's first.
fn candidates() -> Vec<PathBuf> {
    let mut files = Vec::with_capacity(2);
    if let Ok(text) = std::fs::read_to_string("/proc/self/cgroup") {
        if let Some(path) = own_cgroup(&text) {
            files.push(PathBuf::from(format!(
                "/sys/fs/cgroup{path}/memory.pressure"
            )));
        }
    }
    files.push(PathBuf::from("/proc/pressure/memory"));
    files
}

/// `path` opened with `trigger` set on it: the kernel wakes a poll of it,
/// with `POLLPRI`, when the stall passes the threshold.
fn arm(path: &std::path::Path, trigger: &str) -> std::io::Result<std::fs::File> {
    let mut file = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .custom_flags(libc::O_NONBLOCK | libc::O_CLOEXEC)
        .open(path)?;
    // In one write, the terminator with it, as the kernel parses it.
    let mut line = Vec::with_capacity(trigger.len() + 1);
    line.extend_from_slice(trigger.as_bytes());
    line.push(0);
    file.write_all(&line)?;
    Ok(file)
}

/// Waits on `fds`, for `timeout` or with `None` for as long as it takes,
/// through interruptions; false if the wait itself failed.
fn poll(fds: &mut [libc::pollfd], timeout: Option<Duration>) -> bool {
    let ms = timeout.map_or(-1, |t| i32::try_from(t.as_millis()).unwrap_or(i32::MAX));
    loop {
        // SAFETY: `fds` is a valid slice of pollfd for the call's length.
        let n = unsafe { libc::poll(fds.as_mut_ptr(), fds.len() as libc::nfds_t, ms) };
        if n >= 0 {
            return true;
        }
        if std::io::Error::last_os_error().kind() != std::io::ErrorKind::Interrupted {
            return false;
        }
    }
}

/// Calls `on_low` each time `pressure` reports, no sooner than `hold_off`
/// after the last, until `stop` is readable or `pressure` fails, as a
/// cgroup's file does when the cgroup goes.
fn run(pressure: &impl AsRawFd, stop: &impl AsRawFd, hold_off: Duration, on_low: impl Fn()) {
    let stopped = |revents: libc::c_short| revents != 0;
    loop {
        let mut fds = [
            libc::pollfd {
                fd: pressure.as_raw_fd(),
                events: libc::POLLPRI,
                revents: 0,
            },
            libc::pollfd {
                fd: stop.as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            },
        ];
        if !poll(&mut fds, None) || stopped(fds[1].revents) {
            return;
        }
        // A file that has failed says so with every poll, and may say
        // `POLLPRI` with it, as a cgroup's does once the cgroup is gone:
        // looked at first, or a run moved to another cgroup would be told
        // memory is short for the rest of its life.
        if fds[0].revents & (libc::POLLERR | libc::POLLHUP | libc::POLLNVAL) != 0 {
            return;
        }
        if fds[0].revents & libc::POLLPRI != 0 {
            on_low();
        }
        let mut wait = [fds[1]];
        wait[0].revents = 0;
        if !poll(&mut wait, Some(hold_off)) || stopped(wait[0].revents) {
            return;
        }
    }
}

/// Watches for memory pressure and calls `on_low` when the kernel reports
/// it, from a thread of its own. `None` where nothing can be watched, or
/// `FL_MEMORY_PRESSURE` is `off`.
pub(crate) fn watch(on_low: impl Fn() + Send + 'static) -> Option<Watch> {
    let trigger = trigger_of(std::env::var("FL_MEMORY_PRESSURE").ok().as_deref())?;
    let files = candidates();
    let armed = |trigger: &str| files.iter().find_map(|path| arm(path, trigger).ok());
    let pressure = match armed(&trigger) {
        Some(file) => file,
        None if trigger == TRIGGER => return None,
        // One the kernel refuses that the default may not be: a window
        // that is no multiple of two seconds, from an unprivileged run.
        None => {
            let file = armed(TRIGGER)?;
            eprintln!(
                "fl-dart: FL_MEMORY_PRESSURE={trigger:?} was refused by the kernel; \
                 using {TRIGGER:?}"
            );
            file
        }
    };
    // SAFETY: eventfd takes no pointers; the descriptor is checked below.
    let fd = unsafe { libc::eventfd(0, libc::EFD_CLOEXEC | libc::EFD_NONBLOCK) };
    if fd < 0 {
        return None;
    }
    // SAFETY: a descriptor just made, owned by nothing else.
    let stop = unsafe { OwnedFd::from_raw_fd(fd) };
    let theirs = stop.try_clone().ok()?;
    let watcher = std::thread::Builder::new()
        .name("fl-pressure".into())
        .spawn(move || run(&pressure, &theirs, HOLD_OFF, on_low))
        .ok()?;
    Some(Watch {
        stop,
        watcher: Some(watcher),
    })
}

impl Drop for Watch {
    fn drop(&mut self) {
        let one = 1u64.to_ne_bytes();
        // SAFETY: eight bytes from a live buffer to a descriptor we own.
        // A failed write leaves the thread waiting, so it is not joined.
        let wrote = unsafe { libc::write(self.stop.as_raw_fd(), one.as_ptr().cast(), one.len()) };
        if let Some(watcher) = self.watcher.take() {
            if wrote == one.len() as isize {
                let _ = watcher.join();
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU32, Ordering};
    use std::sync::Arc;

    /// No value is the default trigger; `off` is none; a trigger is passed
    /// on as the kernel reads it; anything else is the default.
    #[test]
    fn the_trigger_is_as_the_variable_says() {
        assert_eq!(trigger_of(None).as_deref(), Some(TRIGGER));
        assert_eq!(trigger_of(Some("  ")).as_deref(), Some(TRIGGER));
        assert_eq!(trigger_of(Some("off")), None);
        assert_eq!(trigger_of(Some("0")), None);
        assert_eq!(
            trigger_of(Some(" full  700000 2000000 ")).as_deref(),
            Some("full 700000 2000000")
        );
        for bad in [
            "some",
            "most 1 2000000",
            "some 0 2000000",
            "some 3000000 2000000",
            "some 1000 100",
            "some 1000 20000000",
            "some 1000 2000000 more",
            "some x 2000000",
        ] {
            assert_eq!(trigger_of(Some(bad)).as_deref(), Some(TRIGGER), "{bad}");
        }
    }

    /// The unified hierarchy's line names the cgroup; the root, a version
    /// one hierarchy alone and a path that climbs name none.
    #[test]
    fn the_own_cgroup_is_read_from_proc() {
        let text = "1:name=systemd:/old\n0::/system.slice/app.service\n";
        assert_eq!(own_cgroup(text), Some("/system.slice/app.service"));
        assert_eq!(own_cgroup("0::/\n"), None);
        assert_eq!(own_cgroup("5:memory:/app\n"), None);
        assert_eq!(own_cgroup("0::/a/../../etc\n"), None);
        assert_eq!(own_cgroup(""), None);
    }

    /// The trigger is written whole, terminator included, in one write.
    #[test]
    fn a_trigger_is_written_to_the_file() {
        let dir = std::env::temp_dir().join(format!("fl-pressure-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("memory.pressure");
        std::fs::write(&path, b"").unwrap();
        drop(arm(&path, TRIGGER).unwrap());
        assert_eq!(std::fs::read(&path).unwrap(), b"some 150000 2000000\0");
        assert!(arm(&dir.join("none"), TRIGGER).is_err());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// A pair of connected sockets: urgent data sent on one is `POLLPRI`
    /// on the other, as a pressure file's report is.
    fn pair() -> (OwnedFd, OwnedFd) {
        let mut fds = [0; 2];
        // SAFETY: `fds` has room for the two descriptors.
        let r = unsafe { libc::socketpair(libc::AF_UNIX, libc::SOCK_STREAM, 0, fds.as_mut_ptr()) };
        assert_eq!(r, 0);
        // SAFETY: two descriptors just made, owned by nothing else.
        unsafe { (OwnedFd::from_raw_fd(fds[0]), OwnedFd::from_raw_fd(fds[1])) }
    }

    /// A report calls back, and not again within the hold-off; the watch
    /// ends when it is told to stop, and when the file fails.
    #[test]
    fn a_report_calls_back_until_stopped() {
        let (pressure, kernel) = pair();
        let (stop, stopper) = pair();
        let calls = Arc::new(AtomicU32::new(0));
        let watcher = {
            let calls = Arc::clone(&calls);
            std::thread::spawn(move || {
                run(&pressure, &stop, Duration::from_secs(3600), || {
                    calls.fetch_add(1, Ordering::SeqCst);
                });
            })
        };
        // SAFETY: one byte from a live buffer to a descriptor we own.
        let sent =
            unsafe { libc::send(kernel.as_raw_fd(), b"!".as_ptr().cast(), 1, libc::MSG_OOB) };
        if sent != 1 {
            // A kernel without urgent data on these sockets (before 5.15):
            // nothing here can stand in for a report.
            drop(stopper);
            watcher.join().unwrap();
            return;
        }
        let waited = std::time::Instant::now();
        while calls.load(Ordering::SeqCst) == 0 {
            assert!(waited.elapsed() < Duration::from_secs(30), "no call");
            std::thread::sleep(Duration::from_millis(5));
        }
        // Still reported, and held off: stopping ends the hold-off.
        // SAFETY: as above.
        assert_eq!(
            unsafe { libc::write(stopper.as_raw_fd(), b"s".as_ptr().cast(), 1) },
            1
        );
        watcher.join().unwrap();
        assert_eq!(calls.load(Ordering::SeqCst), 1);

        // The other end gone is the file failing: the watch ends, uncalled,
        // though a report is waiting with the failure.
        let (pressure, kernel) = pair();
        let (stop, _stopper) = pair();
        // SAFETY: as above.
        unsafe { libc::send(kernel.as_raw_fd(), b"!".as_ptr().cast(), 1, libc::MSG_OOB) };
        drop(kernel);
        let calls = Arc::new(AtomicU32::new(0));
        let counted = Arc::clone(&calls);
        run(&pressure, &stop, Duration::from_secs(3600), move || {
            counted.fetch_add(1, Ordering::SeqCst);
        });
        assert_eq!(calls.load(Ordering::SeqCst), 0);
    }
}
