//! Program inputs: kernel dills (JIT) and AOT snapshots, and the version checks
//! that run before either reaches the VM.
//!
//! A snapshot is valid only for the exact VM build that wrote it, and the VM's
//! own refusal is easy to miss as that -- or, for a dill, can arrive as a
//! confusing compile error far into loading. Both formats carry their producer
//! in a fixed header, so it is read here first and a mismatch becomes
//! [`DartError::SnapshotVersionMismatch`] naming both sides.

#[cfg(feature = "aot")]
use std::ffi::c_void;
#[cfg(all(feature = "aot", not(windows)))]
use std::ffi::{CStr, CString};
#[cfg(feature = "aot")]
use std::os::raw::c_char;
#[cfg(all(feature = "aot", not(windows)))]
use std::os::raw::c_int;
#[cfg(feature = "aot")]
use std::path::Path;

use fl_dart_sys as sys;

use crate::error::DartError;

const KERNEL_MAGIC: u32 = 0x90AB_CDEF;
/// `Snapshot::kMagicValue` in `runtime/vm/snapshot.h`, stored little-endian.
const SNAPSHOT_MAGIC: u32 = 0xDCDC_F5F5;
/// Magic, then a 64-bit length, then a 64-bit kind: where the version hash starts.
const SNAPSHOT_HASH_OFFSET: usize = 4 + 8 + 8;
const SNAPSHOT_HASH_LEN: usize = 32;
/// The kernel header's SDK hash: the first ten characters of the producing
/// SDK's git revision. A dill compiled without one (`0000000000`, which is
/// what the platform dills ship with) is accepted by any VM.
const KERNEL_SDK_HASH_LEN: usize = 10;
const KERNEL_NO_SDK_HASH: &[u8] = b"0000000000";

/// Checks a kernel dill's header against the linked VM.
pub fn check_kernel(dill: &[u8]) -> Result<(), DartError> {
    let word = |at: usize| {
        dill.get(at..at + 4)
            .map(|b| u32::from_be_bytes([b[0], b[1], b[2], b[3]]))
    };
    if word(0) != Some(KERNEL_MAGIC) {
        return Err(DartError::Compilation(
            "not a kernel binary (bad magic)".to_owned(),
        ));
    }
    let format = word(4).unwrap_or(0);
    let hash = dill.get(8..8 + KERNEL_SDK_HASH_LEN).unwrap_or_default();
    let want_hash = &sys::DART_SDK_REVISION.as_bytes()[..KERNEL_SDK_HASH_LEN];
    if format != sys::DART_KERNEL_FORMAT_VERSION
        || (hash != want_hash && hash != KERNEL_NO_SDK_HASH)
    {
        return Err(DartError::SnapshotVersionMismatch {
            expected: format!(
                "kernel format {} from Dart {} ({})",
                sys::DART_KERNEL_FORMAT_VERSION,
                sys::DART_SDK_VERSION,
                String::from_utf8_lossy(want_hash)
            ),
            found: format!("kernel format {format} ({})", String::from_utf8_lossy(hash)),
        });
    }
    Ok(())
}

/// Checks an AOT snapshot's data section against the linked VM.
pub fn check_aot_header(data: &[u8]) -> Result<(), DartError> {
    let magic = data
        .get(0..4)
        .map(|b| u32::from_le_bytes([b[0], b[1], b[2], b[3]]));
    if magic != Some(SNAPSHOT_MAGIC) {
        return Err(DartError::Compilation(
            "not a Dart snapshot (bad magic)".to_owned(),
        ));
    }
    let hash = data
        .get(SNAPSHOT_HASH_OFFSET..SNAPSHOT_HASH_OFFSET + SNAPSHOT_HASH_LEN)
        .unwrap_or_default();
    if hash != sys::DART_SNAPSHOT_HASH.as_bytes() {
        return Err(DartError::SnapshotVersionMismatch {
            expected: format!(
                "snapshot {} (Dart {})",
                sys::DART_SNAPSHOT_HASH,
                sys::DART_SDK_VERSION
            ),
            found: format!("snapshot {}", String::from_utf8_lossy(hash)),
        });
    }
    Ok(())
}

/// Recognizes the VM's own wording for a version mismatch, for the cases the
/// header checks above do not see first (a snapshot handed over as bytes).
pub(crate) fn mismatch_from_message(msg: &str) -> Option<DartError> {
    // "Wrong full snapshot version, expected '<hash>' found '<hash>'"
    let rest = msg.split_once("snapshot version, expected '")?.1;
    let (expected, rest) = rest.split_once('\'')?;
    let found = rest.split_once("found '")?.1.split_once('\'')?.0;
    Some(DartError::SnapshotVersionMismatch {
        expected: expected.to_owned(),
        found: found.to_owned(),
    })
}

/// An AOT snapshot loaded with `dlopen`, the way the Flutter engine loads the
/// `libapp.so` its tooling builds (`DartSnapshot`'s `NativeLibrary` +
/// `SymbolMapping` path in `runtime/dart_snapshot.cc`).
///
/// Since Dart 3.13 a snapshot is one data section and one text section,
/// `kDartSnapshotData` and `kDartSnapshotText` (`dlsym` takes them with a
/// leading underscore on ELF); the separate VM and isolate snapshots older
/// embedders loaded four symbols for are gone, as is any snapshot argument to
/// `Dart_Initialize`. Flutter's `libapp.so` and the ELF
/// `dart compile aot-snapshot` writes have this same shape and both load this
/// way, as does the Mach-O dylib it writes for macOS (`--target-os macos`,
/// its default there), which dyld opens; on macOS an ELF snapshot does not
/// load. (Running one also needs the VM started with `--precompilation`, which
/// `Vm::init` passes in AOT builds; without it the VM treats AOT code as JIT
/// code and crashes at the first native call.)
///
/// On Windows the snapshot is ELF too (the SDK writes ELF for every target but
/// macOS), and `LoadLibrary` cannot open it. There the SDK's own ELF loader
/// maps it and finds both sections, as it does for the Flutter engine's
/// Windows embedder and `dartaotruntime`; the Windows archives carry it.
///
/// The text section is executable code mapped by the loader; it has to
/// stay mapped for as long as anything created from it can run, so the isolate
/// group holds an `Arc` of this and the library is closed only after the
/// group's cleanup.
#[cfg(feature = "aot")]
#[derive(Debug)]
pub struct AotSnapshot {
    handle: *mut c_void,
    data: *const u8,
    text: *const u8,
}

#[cfg(feature = "aot")]
// SAFETY: the handle is only closed (dlclose, or Dart_UnloadELF on Windows)
// in Drop and the two pointers are read-only mapped sections; nothing here is
// tied to a thread.
unsafe impl Send for AotSnapshot {}
#[cfg(feature = "aot")]
// SAFETY: as above -- no interior mutation.
unsafe impl Sync for AotSnapshot {}

#[cfg(all(feature = "aot", not(windows)))]
impl AotSnapshot {
    /// `dlopen`s an AOT snapshot -- a `libapp.so` from Flutter's tooling, or
    /// `dart compile aot-snapshot` output, ELF on Linux and a Mach-O dylib on
    /// macOS -- and checks its version.
    ///
    /// A snapshot is machine code, and `dlopen` runs its initializers, so
    /// opening one runs it: only open snapshots from a source you would run a
    /// binary from. The version check below happens after the library is
    /// mapped, so it protects against mismatched builds, not hostile files.
    pub fn open(path: &Path) -> Result<AotSnapshot, DartError> {
        // dlopen reads a name without a '/' as a library to search for on
        // the loader path, not a file in the current directory, so
        // `fl-dart run-aot hello.aot` failed. An absolute path is always
        // opened as given; canonicalizing also turns a missing file into an
        // error that says so.
        let abs = std::fs::canonicalize(path)
            .map_err(|e| DartError::Api(format!("{}: {e}", path.display())))?;
        let c = CString::new(abs.as_os_str().as_encoded_bytes())
            .map_err(|_| DartError::Api(format!("NUL in path {}", path.display())))?;
        // SAFETY: c is a valid C string; RTLD_LOCAL keeps the snapshot's
        // symbols from resolving anything else in the process.
        let handle = unsafe { dlopen(c.as_ptr(), RTLD_NOW | RTLD_LOCAL) };
        if handle.is_null() {
            return Err(DartError::Api(format!(
                "dlopen {}: {}",
                path.display(),
                dl_error()
            )));
        }
        // The struct is built once, after both lookups. An earlier version
        // built a placeholder to look symbols up through and then replaced
        // it; the raw handle is `Copy`, so the placeholder's `Drop` dlclose'd
        // the library at the end of this function and the VM read zeros.
        let lookup = |name: &CStr| match symbol(handle, name) {
            Ok(p) => Ok(p),
            Err(e) => {
                // SAFETY: handle came from dlopen above and nothing else
                // holds it yet.
                unsafe { dlclose(handle) };
                Err(e)
            }
        };
        let data = lookup(SNAPSHOT_DATA)?;
        let text = lookup(SNAPSHOT_TEXT)?;
        let snap = AotSnapshot { handle, data, text };
        // SAFETY: data points at a mapped snapshot section, which starts with
        // at least a full header (magic, length, kind, hash) when it is one;
        // the magic check fails first on anything that is not.
        let header = unsafe {
            std::slice::from_raw_parts(snap.data, SNAPSHOT_HASH_OFFSET + SNAPSHOT_HASH_LEN)
        };
        check_aot_header(header)?;
        Ok(snap)
    }
}

#[cfg(all(feature = "aot", windows))]
impl AotSnapshot {
    /// Maps an AOT snapshot, the ELF `dart compile aot-snapshot` writes, with
    /// the SDK's ELF loader, and checks its version.
    ///
    /// The file is read here and handed to `Dart_LoadELF_Memory`, which
    /// copies what it maps and borrows the bytes for the call only. Not
    /// `Dart_LoadELF` with the path: its file layer wraps a file it could not
    /// open (a directory, a file it may not read) and then crashes using it.
    ///
    /// The loader runs nothing as it maps the file, but the text it maps is
    /// machine code the VM then runs: only open snapshots from a source you
    /// would run a binary from. The version check protects against
    /// mismatched builds, not hostile files, and comes after the load: an ELF
    /// written for another OS (`--target-os linux`) stops the process in the
    /// loader on x86_64, whose unwinding records it asserts are Windows'.
    pub fn open(path: &Path) -> Result<AotSnapshot, DartError> {
        let bytes =
            std::fs::read(path).map_err(|e| DartError::Api(format!("{}: {e}", path.display())))?;
        let len = u64::try_from(bytes.len())
            .map_err(|_| DartError::Api(format!("{} is too large", path.display())))?;
        let mut error: *const c_char = std::ptr::null();
        let mut data: *const u8 = std::ptr::null();
        let mut text: *const u8 = std::ptr::null();
        // SAFETY: bytes is live and len long for the call, which copies what
        // it keeps; the out-pointers are live locals, and on success the
        // loader sets both section pointers into memory it owns.
        let handle =
            unsafe { Dart_LoadELF_Memory(bytes.as_ptr(), len, &mut error, &mut data, &mut text) };
        drop(bytes);
        if handle.is_null() {
            // SAFETY: on failure error is null or a static C string the
            // loader owns (elf_loader.h: not to be freed).
            let why = unsafe { crate::error::cstr(error) };
            return Err(DartError::Api(format!(
                "Dart_LoadELF_Memory {}: {why}",
                path.display()
            )));
        }
        let snap = AotSnapshot { handle, data, text };
        if data.is_null() || text.is_null() {
            return Err(DartError::Api(format!(
                "{} has no snapshot data or text section",
                path.display()
            )));
        }
        // SAFETY: as on Unix: data points at a mapped snapshot section, and
        // the magic check fails first on anything that is not one.
        let header = unsafe {
            std::slice::from_raw_parts(snap.data, SNAPSHOT_HASH_OFFSET + SNAPSHOT_HASH_LEN)
        };
        check_aot_header(header)?;
        Ok(snap)
    }
}

#[cfg(feature = "aot")]
impl AotSnapshot {
    pub(crate) fn data(&self) -> *const u8 {
        self.data
    }

    pub(crate) fn text(&self) -> *const u8 {
        self.text
    }
}

#[cfg(all(feature = "aot", not(windows)))]
impl Drop for AotSnapshot {
    fn drop(&mut self) {
        // SAFETY: handle came from dlopen and is closed exactly once.
        unsafe { dlclose(self.handle) };
    }
}

#[cfg(all(feature = "aot", windows))]
impl Drop for AotSnapshot {
    fn drop(&mut self) {
        // SAFETY: handle came from Dart_LoadELF_Memory and is unloaded
        // exactly once.
        unsafe { Dart_UnloadELF(self.handle) };
    }
}

// `runtime/bin/elf_loader.h`, which the archives do not ship as a header.
// `Dart_LoadedElf` is an empty struct there, held here as an opaque pointer.
#[cfg(all(feature = "aot", windows))]
extern "C" {
    fn Dart_LoadELF_Memory(
        snapshot: *const u8,
        snapshot_size: u64,
        error: *mut *const c_char,
        snapshot_data: *mut *const u8,
        snapshot_text: *mut *const u8,
    ) -> *mut c_void;
    fn Dart_UnloadELF(loaded: *mut c_void);
}

/// `dlsym` on `handle`. A free function rather than a method, so it needs no
/// `AotSnapshot` to exist yet (see `open`).
#[cfg(all(feature = "aot", not(windows)))]
fn symbol(handle: *mut c_void, name: &CStr) -> Result<*const u8, DartError> {
    // SAFETY: handle is a live dlopen handle; name is NUL-terminated.
    let p = unsafe { dlsym(handle, name.as_ptr()) };
    if p.is_null() {
        Err(DartError::Api(format!(
            "snapshot has no symbol {}: {}",
            name.to_string_lossy(),
            dl_error()
        )))
    } else {
        Ok(p.cast())
    }
}

/// The names `dlsym` takes, from the header: `_kDartSnapshotData` on ELF,
/// `kDartSnapshotData` on Darwin, whose `dlsym` adds the underscore Mach-O
/// symbols carry. Checked at compile time, so `open` has no error path between
/// `dlopen` and the lookups that close the handle on failure.
#[cfg(all(feature = "aot", not(windows)))]
const SNAPSHOT_DATA: &CStr = c_symbol(sys::kSnapshotDataCSymbol);
#[cfg(all(feature = "aot", not(windows)))]
const SNAPSHOT_TEXT: &CStr = c_symbol(sys::kSnapshotTextCSymbol);

/// One of the header's `kSnapshot*CSymbol` names, which bindgen carries as
/// NUL-terminated bytes, as the `CStr` `dlsym` takes. Called only to
/// initialize the consts above, so a bad binding fails the build, not a run.
#[cfg(all(feature = "aot", not(windows)))]
#[allow(clippy::panic)]
const fn c_symbol(name: &'static [u8]) -> &'static CStr {
    match CStr::from_bytes_with_nul(name) {
        Ok(c) => c,
        Err(_) => panic!("a kSnapshot*CSymbol binding is not one NUL-terminated name"),
    }
}

#[cfg(all(feature = "aot", not(windows)))]
fn dl_error() -> String {
    // SAFETY: dlerror returns null or a thread-local C string.
    unsafe { crate::error::cstr(dlerror()) }
}

#[cfg(all(feature = "aot", not(windows)))]
const RTLD_NOW: c_int = 2;
/// glibc's and musl's value; Darwin's is 4, and there a mode naming neither
/// `RTLD_LOCAL` nor `RTLD_GLOBAL` is global.
#[cfg(all(feature = "aot", not(windows), not(target_vendor = "apple")))]
const RTLD_LOCAL: c_int = 0;
#[cfg(all(feature = "aot", not(windows), target_vendor = "apple"))]
const RTLD_LOCAL: c_int = 4;

#[cfg(all(feature = "aot", not(windows)))]
#[link(name = "dl")]
extern "C" {
    fn dlopen(filename: *const c_char, flag: c_int) -> *mut c_void;
    fn dlsym(handle: *mut c_void, symbol: *const c_char) -> *mut c_void;
    fn dlclose(handle: *mut c_void) -> c_int;
    fn dlerror() -> *mut c_char;
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dill_header(format: u32, hash: &[u8]) -> Vec<u8> {
        let mut v = KERNEL_MAGIC.to_be_bytes().to_vec();
        v.extend_from_slice(&format.to_be_bytes());
        v.extend_from_slice(hash);
        v
    }

    #[test]
    fn kernel_from_pinned_sdk_is_accepted() {
        let h = dill_header(
            sys::DART_KERNEL_FORMAT_VERSION,
            &sys::DART_SDK_REVISION.as_bytes()[..10],
        );
        assert_eq!(check_kernel(&h), Ok(()));
    }

    #[test]
    fn kernel_without_sdk_hash_is_accepted() {
        let h = dill_header(sys::DART_KERNEL_FORMAT_VERSION, b"0000000000");
        assert_eq!(check_kernel(&h), Ok(()));
    }

    #[test]
    fn kernel_from_other_sdk_names_both() {
        let h = dill_header(sys::DART_KERNEL_FORMAT_VERSION, b"deadbeef00");
        match check_kernel(&h) {
            Err(DartError::SnapshotVersionMismatch { expected, found }) => {
                assert!(
                    expected.contains(&sys::DART_SDK_REVISION[..10]),
                    "{expected}"
                );
                assert!(found.contains("deadbeef00"), "{found}");
            }
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn kernel_format_mismatch_is_a_version_mismatch() {
        let h = dill_header(137, &sys::DART_SDK_REVISION.as_bytes()[..10]);
        assert!(matches!(
            check_kernel(&h),
            Err(DartError::SnapshotVersionMismatch { .. })
        ));
    }

    #[test]
    fn non_kernel_is_not_a_version_mismatch() {
        assert!(matches!(
            check_kernel(b"\x7fELF...."),
            Err(DartError::Compilation(_))
        ));
    }

    fn aot_header(hash: &str) -> Vec<u8> {
        let mut v = SNAPSHOT_MAGIC.to_le_bytes().to_vec();
        v.extend_from_slice(&[0; 16]);
        v.extend_from_slice(hash.as_bytes());
        v
    }

    #[test]
    fn aot_from_pinned_sdk_is_accepted() {
        assert_eq!(
            check_aot_header(&aot_header(sys::DART_SNAPSHOT_HASH)),
            Ok(())
        );
    }

    #[test]
    fn aot_from_other_sdk_names_both() {
        let other = "ffffffffffffffffffffffffffffffff";
        match check_aot_header(&aot_header(other)) {
            Err(DartError::SnapshotVersionMismatch { expected, found }) => {
                assert!(expected.contains(sys::DART_SNAPSHOT_HASH));
                assert!(found.contains(other));
            }
            e => panic!("{e:?}"),
        }
    }

    #[test]
    fn vm_mismatch_message_is_parsed() {
        let m = "Wrong full snapshot version, expected 'aaa' found 'bbb'";
        assert_eq!(
            mismatch_from_message(m),
            Some(DartError::SnapshotVersionMismatch {
                expected: "aaa".into(),
                found: "bbb".into()
            })
        );
        assert_eq!(mismatch_from_message("some other error"), None);
    }
}
