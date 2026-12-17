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

/// The resident size in kB with the pages malloc keeps free for reuse taken
/// out, and malloc's share of it: (`resident_kb`'s, less what malloc's
/// regions hold resident, plus the bytes in its blocks in use; those
/// bytes). What Linux's RSS is once `malloc_trim` has given back the free
/// pages, which nothing on macOS does: macOS's malloc keeps regions it has
/// emptied, and text's RSS steps up 2 to 5 MB at a cycle of its own in
/// most runs while the bytes in use stay within 300 kB. `(0, 0)` if the
/// resident size cannot be read.
pub fn in_use_kb() -> (u64, u64) {
    let resident = resident_kb();
    if resident == 0 {
        return (0, 0);
    }
    let (malloc_resident, malloc_in_use) = malloc_kb();
    (
        resident.saturating_sub(malloc_resident) + malloc_in_use,
        malloc_in_use,
    )
}

/// (What malloc's regions hold resident, the bytes in its blocks in use),
/// in kB, over every zone.
fn malloc_kb() -> (u64, u64) {
    // SAFETY: sysconf takes no pointer.
    let page = u64::try_from(unsafe { libc::sysconf(libc::_SC_PAGESIZE) }).unwrap_or(0);
    let mut pages = 0u64;
    each_region(|r| {
        if is_malloc(r.user_tag) {
            pages += u64::from(r.pages_resident);
        }
    });
    // SAFETY: malloc_statistics_t is plain integers, for which zero is a
    // value.
    let mut stats: libc::malloc_statistics_t = unsafe { std::mem::zeroed() };
    // SAFETY: a null zone asks for the sum over every zone; stats is
    // writable.
    unsafe { libc::malloc_zone_statistics(std::ptr::null_mut(), &raw mut stats) };
    (pages * page / 1024, stats.size_in_use as u64 / 1024)
}

/// Whether a region's tag is one malloc gives its regions
/// (`<mach/vm_statistics.h>`): `VM_MEMORY_MALLOC` to
/// `VM_MEMORY_MALLOC_PROB_GUARD`, apart from `VM_MEMORY_ANALYSIS_TOOL`.
fn is_malloc(tag: u32) -> bool {
    matches!(tag, 1..=9 | 11..=13)
}

/// `struct proc_regioninfo` of `<sys/proc_info.h>`, which the libc crate
/// does not declare: a region of the address space. 96 bytes, as the SDK's
/// `PROC_PIDREGIONINFO_SIZE` is.
#[repr(C)]
#[derive(Clone, Copy, Default)]
struct RegionInfo {
    protection: u32,
    max_protection: u32,
    inheritance: u32,
    flags: u32,
    offset: u64,
    behavior: u32,
    user_wired_count: u32,
    user_tag: u32,
    pages_resident: u32,
    pages_shared_now_private: u32,
    pages_swapped_out: u32,
    pages_dirtied: u32,
    ref_count: u32,
    shadow_depth: u32,
    share_mode: u32,
    private_pages_resident: u32,
    shared_pages_resident: u32,
    obj_id: u32,
    depth: u32,
    address: u64,
    size: u64,
}

const _: () = assert!(std::mem::size_of::<RegionInfo>() == 96);

/// `PROC_PIDREGIONINFO`: the region at or after an address.
const PROC_PIDREGIONINFO: c_int = 7;

/// Each region of the process's address space, from the lowest, to `f`.
/// Stops at the first that cannot be read, and at the end.
fn each_region(mut f: impl FnMut(&RegionInfo)) {
    let size = std::mem::size_of::<RegionInfo>() as c_int;
    let mut address = 0u64;
    loop {
        let mut info = RegionInfo::default();
        // SAFETY: info is writable for the size bytes the call is told of.
        let got = unsafe {
            libc::proc_pidinfo(
                libc::getpid(),
                PROC_PIDREGIONINFO,
                address,
                (&raw mut info).cast::<c_void>(),
                size,
            )
        };
        if got != size || info.size == 0 {
            return;
        }
        f(&info);
        // The next region starts past this one; one that does not, or that
        // ends past the address space, ends the walk.
        match info.address.checked_add(info.size) {
            Some(next) if next > address => address = next,
            _ => return,
        }
    }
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

    /// Held by each test that measures the process's memory, as another's
    /// blocks are the process's too: one freed between two readings of
    /// another test read 65,644 kB before and 16,496 kB after 16 MiB was
    /// allocated.
    static MEMORY: std::sync::Mutex<()> = std::sync::Mutex::new(());

    fn measuring() -> std::sync::MutexGuard<'static, ()> {
        MEMORY
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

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

    /// Blocks malloc hands out are in use, and freed are not, however
    /// many pages malloc keeps. Compared with room, as above.
    #[test]
    fn malloc_s_blocks_in_use_are_counted() {
        let _alone = measuring();
        let (before, heap_before) = in_use_kb();
        assert!(before > 0 && heap_before > 0);
        let blocks: Vec<Vec<u8>> = (0..256)
            .map(|i| std::hint::black_box(vec![i as u8; 64 * 1024]))
            .collect();
        let (during, heap_during) = in_use_kb();
        assert!(
            heap_during >= heap_before + 8 * 1024,
            "{heap_before} to {heap_during} kB"
        );
        assert!(during >= before + 8 * 1024, "{before} to {during} kB");
        drop(blocks);
        let (_, heap_after) = in_use_kb();
        assert!(
            heap_after + 8 * 1024 <= heap_during,
            "{heap_during} to {heap_after} kB"
        );
    }

    /// The walk reaches the regions of the stack and malloc's.
    #[test]
    fn the_regions_are_walked() {
        let (mut regions, mut malloc) = (0, 0);
        each_region(|r| {
            regions += 1;
            malloc += usize::from(is_malloc(r.user_tag));
        });
        assert!(
            regions > 10 && malloc > 0,
            "{regions} regions, {malloc} malloc"
        );
    }

    /// Memory written to is resident. Compared with room, as above.
    #[test]
    fn memory_in_use_is_counted() {
        let _alone = measuring();
        const MIB: usize = 1 << 20;
        let before = resident_kb();
        assert!(before > 0);
        let block = std::hint::black_box(vec![1u8; 64 * MIB]);
        let after = resident_kb();
        assert!(after >= before + 32 * 1024, "from {before} to {after} kB");
        drop(block);
    }
}
