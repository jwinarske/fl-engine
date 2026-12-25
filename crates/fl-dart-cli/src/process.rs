//! What the process holds, read from Windows as `main.rs` reads it from
//! procfs elsewhere: its memory, its handles and its threads, for the
//! reports of `cycle` and `app-cycle`.
//!
//! The functions are declared here, not taken from a crate: there are eight,
//! all kernel32's, and each fails to zero, as a procfs that cannot be read
//! does.

use std::ffi::c_void;

type Handle = *mut c_void;

/// `PROCESS_MEMORY_COUNTERS_EX`, psapi.h.
#[repr(C)]
struct MemoryCounters {
    cb: u32,
    page_fault_count: u32,
    peak_working_set_size: usize,
    working_set_size: usize,
    quota_peak_paged_pool_usage: usize,
    quota_paged_pool_usage: usize,
    quota_peak_non_paged_pool_usage: usize,
    quota_non_paged_pool_usage: usize,
    pagefile_usage: usize,
    peak_pagefile_usage: usize,
    private_usage: usize,
}

/// `THREADENTRY32`, tlhelp32.h.
#[repr(C)]
struct ThreadEntry {
    size: u32,
    usage: u32,
    thread_id: u32,
    owner_process_id: u32,
    base_priority: i32,
    delta_priority: i32,
    flags: u32,
}

const TH32CS_SNAPTHREAD: u32 = 0x4;

#[link(name = "kernel32")]
extern "system" {
    fn GetCurrentProcess() -> Handle;
    fn GetCurrentProcessId() -> u32;
    fn K32GetProcessMemoryInfo(process: Handle, counters: *mut MemoryCounters, cb: u32) -> i32;
    fn GetProcessHandleCount(process: Handle, count: *mut u32) -> i32;
    fn CreateToolhelp32Snapshot(flags: u32, process_id: u32) -> Handle;
    fn Thread32First(snapshot: Handle, entry: *mut ThreadEntry) -> i32;
    fn Thread32Next(snapshot: Handle, entry: *mut ThreadEntry) -> i32;
    fn CloseHandle(handle: Handle) -> i32;
}

/// The process's memory counters, or `None` if they cannot be read.
fn memory() -> Option<MemoryCounters> {
    // SAFETY: MemoryCounters is plain integers, for which zero is a value.
    let mut counters: MemoryCounters = unsafe { std::mem::zeroed() };
    counters.cb = std::mem::size_of::<MemoryCounters>() as u32;
    // SAFETY: the pseudo-handle is always valid and is not closed; counters
    // is writable for the cb bytes it says it has.
    let ok = unsafe { K32GetProcessMemoryInfo(GetCurrentProcess(), &mut counters, counters.cb) };
    (ok != 0).then_some(counters)
}

/// The working set in kB: the pages of the process that are in memory, as
/// `VmRSS` is. Zero if it cannot be read.
pub fn resident_kb() -> u64 {
    memory().map_or(0, |c| c.working_set_size as u64 / 1024)
}

/// The private commit in kB: the memory the process has allocated for
/// itself, in memory or paged out. The system trimming the working set does
/// not move it, nor do files and other processes' pages mapped in. Zero if
/// it cannot be read.
pub fn private_kb() -> u64 {
    memory().map_or(0, |c| c.private_usage as u64 / 1024)
}

/// The handles the process has open, which is what there is of procfs's
/// descriptors: files, and also threads, events, sections and the rest a
/// kernel object is held by. Zero if it cannot be read.
pub fn handle_count() -> usize {
    let mut count = 0u32;
    // SAFETY: the pseudo-handle is always valid; count is a u32 to write.
    let ok = unsafe { GetProcessHandleCount(GetCurrentProcess(), &mut count) };
    if ok == 0 {
        return 0;
    }
    count as usize
}

/// The process's threads, counted from a snapshot of the system's: zero if
/// none can be taken. Among them are the workers the system's own thread
/// pool starts in a process and retires when idle, so the count is not only
/// of threads the program started. The snapshot is of every thread there is,
/// tens of milliseconds to take: for a report's ten samples, not for each
/// cycle.
pub fn thread_count() -> u64 {
    // SAFETY: no pointer is passed; the handle returned is checked, and
    // closed below.
    let snapshot = unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPTHREAD, 0) };
    // INVALID_HANDLE_VALUE is all ones.
    if snapshot.is_null() || snapshot as isize == -1 {
        return 0;
    }
    // SAFETY: no arguments, and it cannot fail.
    let process = unsafe { GetCurrentProcessId() };
    // SAFETY: ThreadEntry is plain integers, for which zero is a value.
    let mut entry: ThreadEntry = unsafe { std::mem::zeroed() };
    entry.size = std::mem::size_of::<ThreadEntry>() as u32;
    let mut threads = 0u64;
    // SAFETY: snapshot is the open snapshot, and entry is writable for the
    // size it says it has.
    let mut more = unsafe { Thread32First(snapshot, &mut entry) } != 0;
    while more {
        if entry.owner_process_id == process {
            threads += 1;
        }
        // SAFETY: as for Thread32First.
        more = unsafe { Thread32Next(snapshot, &mut entry) } != 0;
    }
    // SAFETY: snapshot was opened above and is closed once.
    unsafe {
        CloseHandle(snapshot);
    }
    threads
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_process_is_read() {
        assert!(resident_kb() > 0);
        assert!(handle_count() > 0);
        assert!(thread_count() >= 1);
    }

    #[test]
    fn a_thread_and_a_file_are_counted() {
        // Other tests run beside this one and start threads and open files
        // of their own, so the counts are compared with room: two threads at
        // the least while one is parked, and fewer handles once more files
        // are closed than a test beside this would open meanwhile.
        let (tx, rx) = std::sync::mpsc::channel::<()>();
        let before = thread_count();
        let parked = std::thread::spawn(move || {
            let _ = rx.recv();
        });
        let files: Vec<_> = (0..256)
            .map(|_| std::fs::File::open(std::env::current_exe().expect("exe")).expect("open"))
            .collect();
        let handles = handle_count();
        assert!(thread_count() >= 2, "from {before}");
        drop(files);
        assert!(handle_count() < handles, "256 files closed, of {handles}");
        drop(tx);
        parked.join().expect("join");
    }
}
