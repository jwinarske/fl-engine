//! What the process holds, read from Windows as `main.rs` reads it from
//! procfs elsewhere: its memory, its handles and its threads, for the
//! reports of `cycle` and `app-cycle`.
//!
//! The functions are declared here, not taken from a crate: there are few,
//! all kernel32's, and each reading fails to zero, as a procfs that cannot
//! be read does.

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

/// `PROCESS_HEAP_ENTRY`, minwinbase.h. `union` is its Block or Region,
/// which are not read.
#[repr(C)]
struct HeapEntry {
    data: *mut c_void,
    len: u32,
    overhead: u8,
    region_index: u8,
    flags: u16,
    union: [usize; 3],
}

/// `MEMORY_BASIC_INFORMATION` as 64-bit Windows has it, winnt.h: no other
/// builds this, by the sizes below.
#[repr(C)]
struct Pages {
    base: usize,
    allocation: usize,
    allocation_protect: u32,
    partition: u16,
    size: usize,
    state: u32,
    protect: u32,
    kind: u32,
}

const _: () = assert!(std::mem::size_of::<HeapEntry>() == 40 && std::mem::size_of::<Pages>() == 48);

const TH32CS_SNAPTHREAD: u32 = 0x4;
const PROCESS_HEAP_REGION: u16 = 0x1;
const PROCESS_HEAP_ENTRY_BUSY: u16 = 0x4;
const ERROR_NO_MORE_ITEMS: u32 = 259;
const MEM_COMMIT: u32 = 0x1000;
const MEM_PRIVATE: u32 = 0x20000;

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
    fn GetLastError() -> u32;
    fn GetProcessHeap() -> Handle;
    fn HeapLock(heap: Handle) -> i32;
    fn HeapUnlock(heap: Handle) -> i32;
    fn HeapWalk(heap: Handle, entry: *mut HeapEntry) -> i32;
    fn VirtualQuery(address: *const c_void, pages: *mut Pages, len: usize) -> usize;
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

/// A block this large may be an allocation of address space of its own, not
/// in one of the heap's segments: on 64-bit Windows from just under 1 MiB.
const LARGE_BLOCK: usize = 256 << 10;

/// The most places of the heap [`heap`] keeps, past which it gives up: about
/// 1 GiB of large blocks. gif's soak has 14.
const MAX_PLACES: usize = 4096;

/// (The bytes in the process heap's blocks in use, an address in each
/// allocation of address space the heap is in). Rust's allocator and the C
/// runtime's `malloc`, the Dart VM's and a driver's with it, are all of that
/// heap. `None` if it cannot be walked to its end.
fn heap() -> Option<(u64, Vec<usize>)> {
    // Made before the walk, and never grown in it: the heap walked is the
    // one it is in.
    let mut places = Vec::with_capacity(MAX_PLACES);
    let (mut in_use, mut full) = (0u64, false);
    // SAFETY: no arguments; the process heap is there for the process's life.
    let heap = unsafe { GetProcessHeap() };
    // SAFETY: a heap that stays, and is unlocked below, once.
    if heap.is_null() || unsafe { HeapLock(heap) } == 0 {
        return None;
    }
    // SAFETY: HeapEntry is integers and a pointer, for which zero is a
    // value, and a walk starts from a null `data`.
    let mut entry: HeapEntry = unsafe { std::mem::zeroed() };
    // SAFETY: the heap is locked by this thread, and entry is what the call
    // before left, or the start.
    while unsafe { HeapWalk(heap, &mut entry) } != 0 {
        let busy = entry.flags & PROCESS_HEAP_ENTRY_BUSY != 0;
        if busy {
            in_use += u64::from(entry.len);
        }
        let place =
            entry.flags & PROCESS_HEAP_REGION != 0 || (busy && entry.len as usize >= LARGE_BLOCK);
        if place {
            if places.len() == MAX_PLACES {
                full = true;
                break;
            }
            places.push(entry.data as usize);
        }
    }
    // A walk ends as one that fails does, but for the error it leaves: read
    // before anything else sets another.
    // SAFETY: no arguments.
    let ended = unsafe { GetLastError() } == ERROR_NO_MORE_ITEMS;
    // SAFETY: locked above by this thread.
    unsafe { HeapUnlock(heap) };
    if full || !ended {
        return None;
    }
    places.sort_unstable();
    Some((in_use, places))
}

/// The private memory committed outside the heap, in bytes: that of every
/// allocation of address space with none of `places`, sorted, in it. The
/// Dart VM's pages and threads' stacks, mostly. `None` if the address space
/// cannot be walked.
fn committed_outside(places: &[usize]) -> Option<u64> {
    let mut total = 0u64;
    // The allocation the walk is in: its address, its end so far and what
    // it has committed.
    let (mut allocation, mut end, mut committed) = (0usize, 0usize, 0u64);
    let outside = |allocation: usize, end: usize, committed: u64| {
        let first = places.partition_point(|&p| p < allocation);
        match places.get(first) {
            Some(&p) if p < end => 0,
            _ => committed,
        }
    };
    let mut address = 0usize;
    loop {
        // SAFETY: Pages is plain integers, for which zero is a value.
        let mut pages: Pages = unsafe { std::mem::zeroed() };
        let len = std::mem::size_of::<Pages>();
        // SAFETY: any address may be asked about, and pages is writable for
        // the size the call is told of.
        if unsafe { VirtualQuery(address as *const c_void, &mut pages, len) } == 0 {
            // Past the last address, or refused from the first.
            if address == 0 {
                return None;
            }
            break;
        }
        if pages.allocation != allocation {
            total += outside(allocation, end, committed);
            (allocation, committed) = (pages.allocation, 0);
        }
        let Some(next) = pages.base.checked_add(pages.size).filter(|&n| n > address) else {
            break;
        };
        end = next;
        if pages.state == MEM_COMMIT && pages.kind == MEM_PRIVATE {
            committed += pages.size as u64;
        }
        address = next;
    }
    Some(total + outside(allocation, end, committed))
}

/// (The private memory in use in kB, the heap's share of it): the bytes in
/// the heap's blocks in use, and what is committed outside the heap.
///
/// What Linux's RSS is once `malloc_trim` has given back the heap's free
/// pages, which nothing on Windows does. The heap commits more when a
/// block fits none of its free places, and keeps it: gif's private commit
/// stepped up by as much as 860 kB at a cycle of its own, in most runs,
/// while the bytes in use stayed within 20 kB, and was level over 300
/// cycles. Nor is the working set what is in use: Windows trimmed gif's
/// from 68 to 24 MB in those 300, with as much in use as before, which
/// would hide a leak.
///
/// `(0, 0)` if either cannot be read whole.
pub fn in_use_kb() -> (u64, u64) {
    let read = || {
        let (in_use, places) = heap()?;
        Some((in_use, committed_outside(&places)?))
    };
    read().map_or((0, 0), |(in_use, outside)| {
        ((in_use + outside) / 1024, in_use / 1024)
    })
}

/// The private commit in kB: the memory the process has allocated for
/// itself, in memory or paged out, the heap's free pages with it: beside
/// [`in_use_kb`], for telling a step of those. Zero if it cannot be read.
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
        assert!(private_kb() > 0);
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

    /// Held by each test that measures the process's memory, as another's
    /// blocks are the process's too.
    static MEMORY: std::sync::Mutex<()> = std::sync::Mutex::new(());

    fn measuring() -> std::sync::MutexGuard<'static, ()> {
        MEMORY
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Blocks handed out are in use and freed ones are not, in the heap's
    /// segments (64 kB) and in allocations of their own (4 MiB), however
    /// many pages the heap keeps; and none is counted outside it as well.
    /// Compared with room, for the tests beside this one.
    #[test]
    fn the_heap_s_blocks_in_use_are_counted() {
        let _alone = measuring();
        for (count, len) in [(256, 64 << 10), (4, 4 << 20)] {
            let (before, heap_before) = in_use_kb();
            assert!(heap_before > 0 && before > heap_before);
            let blocks: Vec<Vec<u8>> = (0..count)
                .map(|i| std::hint::black_box(vec![i as u8; len]))
                .collect();
            let (during, heap_during) = in_use_kb();
            for (kb, was) in [(during, before), (heap_during, heap_before)] {
                assert!(
                    (was + 12 * 1024..was + 20 * 1024).contains(&kb),
                    "{len}: {was} to {kb} kB"
                );
            }
            drop(blocks);
            let (after, heap_after) = in_use_kb();
            for (kb, was) in [(after, before), (heap_after, heap_before)] {
                assert!(kb < was + 4 * 1024, "{len}: {was} to {kb} kB, all freed");
            }
        }
    }

    /// Memory the process commits for itself past the heap is counted, as
    /// the Dart VM's pages are, and not what is only reserved.
    #[test]
    fn memory_outside_the_heap_is_counted() {
        #[link(name = "kernel32")]
        extern "system" {
            fn VirtualAlloc(at: *mut c_void, len: usize, kind: u32, protect: u32) -> *mut c_void;
            fn VirtualFree(at: *mut c_void, len: usize, kind: u32) -> i32;
        }
        const MEM_RESERVE: u32 = 0x2000;
        const MEM_RELEASE: u32 = 0x8000;
        const PAGE_READWRITE: u32 = 0x4;
        const LEN: usize = 16 << 20;
        let _alone = measuring();
        let outside = || {
            let (total, heap) = in_use_kb();
            total - heap
        };
        let before = outside();
        // SAFETY: memory of its own, which nothing else has the address of
        // and nothing touches, released below.
        let at =
            unsafe { VirtualAlloc(std::ptr::null_mut(), 2 * LEN, MEM_RESERVE, PAGE_READWRITE) };
        assert!(!at.is_null());
        let reserved = outside();
        // SAFETY: the first half of what was reserved.
        let half = unsafe { VirtualAlloc(at, LEN, MEM_COMMIT, PAGE_READWRITE) };
        assert_eq!(half, at);
        let committed = outside();
        // SAFETY: reserved above, and released whole, once.
        assert!(unsafe { VirtualFree(at, 0, MEM_RELEASE) } != 0);
        let released = outside();
        let room = 4 * 1024;
        assert!(reserved < before + room, "{before} to {reserved} kB");
        assert!(
            (before + 16 * 1024 - room..before + 16 * 1024 + room).contains(&committed),
            "{before} to {committed} kB"
        );
        assert!(released < before + room, "{before} to {released} kB");
    }
}
