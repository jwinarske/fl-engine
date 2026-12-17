//! What the process holds, read from macOS as `main.rs` reads it from
//! procfs on Linux: its memory, its descriptors and its threads, for the
//! reports of `cycle` and `app-cycle`.
//!
//! Through libproc, which is part of the system's own library and may
//! always ask about the process itself. Each reading fails to zero, as a
//! procfs that cannot be read does.

use std::ffi::{c_int, c_void};

/// What the system keeps of the process as a task; `None` if it cannot be
/// read.
fn task() -> Option<libc::proc_taskinfo> {
    // SAFETY: proc_taskinfo is plain integers, for which zero is a value.
    let mut info: libc::proc_taskinfo = unsafe { std::mem::zeroed() };
    let size = std::mem::size_of::<libc::proc_taskinfo>() as c_int;
    // SAFETY: info is writable for the size bytes the call is told of.
    let got = unsafe {
        libc::proc_pidinfo(
            libc::getpid(),
            libc::PROC_PIDTASKINFO,
            0,
            (&raw mut info).cast::<c_void>(),
            size,
        )
    };
    (got == size).then_some(info)
}

/// The resident size in kB: the pages of the process that are in memory, as
/// `VmRSS` is. Zero if it cannot be read.
///
/// Nothing is asked of malloc first, as `malloc_trim` is of glibc's:
/// `malloc_zone_pressure_relief` gave back nothing at any sample of 1,000
/// cycles of hello and 60 of the counter. On a Mac the GPU's memory is the
/// process's own, so a drawn app's textures are in this too.
pub fn resident_kb() -> u64 {
    task().map_or(0, |t| t.pti_resident_size / 1024)
}

/// The process's threads; zero if they cannot be read.
pub fn thread_count() -> u64 {
    task().map_or(0, |t| u64::try_from(t.pti_threadnum).unwrap_or(0))
}

/// The process's open descriptors: files and sockets, and also the kernel
/// queues and the rest a descriptor may be of. Zero if they cannot be read.
pub fn descriptor_count() -> usize {
    const ENTRY: usize = std::mem::size_of::<libc::proc_fdinfo>();
    // The call fills what it is given and does not say whether there was
    // more, so a full buffer is tried again at twice the size. The last is
    // past the most descriptors the system lets a process have.
    let mut entries = 256usize;
    while entries <= 1 << 20 {
        let mut buffer: Vec<libc::proc_fdinfo> = Vec::with_capacity(entries);
        let Ok(bytes) = c_int::try_from(entries * ENTRY) else {
            return 0;
        };
        // SAFETY: the buffer has room for the bytes the call is told of, and
        // none of it is read.
        let got = unsafe {
            libc::proc_pidinfo(
                libc::getpid(),
                libc::PROC_PIDLISTFDS,
                0,
                buffer.as_mut_ptr().cast::<c_void>(),
                bytes,
            )
        };
        let Ok(count) = usize::try_from(got).map(|got| got / ENTRY) else {
            return 0;
        };
        if count < entries {
            return count;
        }
        entries *= 2;
    }
    0
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Other tests run beside this one, with threads and files of their
    /// own, so the counts are compared with room.
    #[test]
    fn a_thread_and_files_are_counted() {
        let (tx, rx) = std::sync::mpsc::channel::<()>();
        let parked = std::thread::spawn(move || {
            let _ = rx.recv();
        });
        assert!(thread_count() >= 2);
        // Few enough for a shell's limit, which is 256 to start with.
        let exe = std::env::current_exe().expect("exe");
        let files: Vec<_> = (0..100)
            .map(|_| std::fs::File::open(&exe).expect("open"))
            .collect();
        let open = descriptor_count();
        assert!(open >= 100, "{open}");
        drop(files);
        assert!(descriptor_count() + 50 < open, "100 closed, of {open}");
        drop(tx);
        parked.join().expect("join");
    }

    /// Memory written to is resident. Compared with room, as above.
    #[test]
    fn memory_in_use_is_counted() {
        const MIB: usize = 1 << 20;
        let before = resident_kb();
        assert!(before > 0);
        let block = std::hint::black_box(vec![1u8; 64 * MIB]);
        let after = resident_kb();
        assert!(after >= before + 32 * 1024, "from {before} to {after} kB");
        drop(block);
    }
}
