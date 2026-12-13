//! Native assets: the libraries an app's build hooks made, found by the asset
//! id an `@Native` declaration names, as the engine finds them
//! (`InitDartFFIForIsolateGroup` and `NativeAssetsDlopen` in
//! `runtime/dart_isolate.cc`).
//!
//! The VM asks the isolate group's embedder to open an asset id; an id the
//! embedder does not know falls through to the VM's own lookup in the
//! process, as before. An id it knows and cannot open is an error that names
//! the library, not a missing symbol.

use std::collections::HashMap;
use std::ffi::{c_void, CStr};
use std::os::raw::c_char;
use std::path::{Path, PathBuf};

use fl_dart_sys as sys;

use crate::error::{cstr, malloc_string};

/// Where an isolate group's code assets are: each id's kind and path, as the
/// bundle's `NativeAssetsManifest.json` gives them for this platform, and the
/// directories a bare library name is looked for in.
///
/// The flutter tool writes `["absolute", "libfoo.so"]` for a Linux bundle:
/// a file name, which the engine opens with `dlopen` as it is, and which is
/// found because the engine's library carries `RUNPATH $ORIGIN` and sits in
/// the bundle's `lib/` beside it. Here the search is explicit: each of
/// `search` in order, then the loader's own search.
///
/// For a macOS bundle it writes `["absolute",
/// "@rpath/foo.framework/foo"]`, which dyld resolves in the runner's rpath.
/// That is looked for in `search` too, then left to dyld as it is.
#[derive(Debug, Default, Clone)]
pub struct NativeAssets {
    assets: HashMap<String, Vec<String>>,
    search: Vec<PathBuf>,
}

impl NativeAssets {
    /// `assets` maps an asset id to its kind (`absolute`, `relative`,
    /// `system`, `process`, `executable`) and, for the first three, a path.
    /// A relative path, and a bare file name, are looked for in `search`.
    pub fn new(assets: HashMap<String, Vec<String>>, search: Vec<PathBuf>) -> NativeAssets {
        NativeAssets { assets, search }
    }

    /// No assets: every id falls through to the VM's process lookup.
    pub fn is_empty(&self) -> bool {
        self.assets.is_empty()
    }

    /// Opens `id`'s library. `Ok(null)` is an id this does not map, or one
    /// mapped to the process (`RTLD_DEFAULT`, which is null): the VM then
    /// looks in the process, as the engine's does.
    fn open(&self, id: &str) -> Result<*mut c_void, String> {
        let Some(location) = self.assets.get(id) else {
            return Ok(std::ptr::null_mut());
        };
        let path = location.get(1).map(String::as_str);
        match (location.first().map(String::as_str), path) {
            (Some("absolute"), Some(p)) if p.starts_with("@rpath/") => {
                match p.strip_prefix("@rpath/").and_then(|rest| self.find(rest)) {
                    Some(found) => open(&found),
                    None => open(Path::new(p)),
                }
            }
            (Some("absolute"), Some(p)) if p.contains(std::path::is_separator) => {
                open(Path::new(p))
            }
            (Some("absolute" | "relative"), Some(p)) => match self.find(p) {
                Some(found) => open(&found),
                // Not beside the app: the loader's search, as the engine's
                // `dlopen` of the bare name does.
                None => open(Path::new(p)),
            },
            (Some("system"), Some(p)) => open(Path::new(p)),
            (Some("process"), _) => Ok(std::ptr::null_mut()),
            (Some("executable"), _) => {
                dl::executable().map_err(|e| format!("Failed to open the executable: {e}"))
            }
            _ => Err(format!(
                "Asset '{id}' has a location this embedder does not know: {location:?}"
            )),
        }
    }

    /// The first of `search` that has `name`.
    fn find(&self, name: &str) -> Option<PathBuf> {
        self.search
            .iter()
            .map(|dir| dir.join(name))
            .find(|p| p.is_file())
    }

    /// What the VM says is available when an id is not found.
    fn available(&self) -> String {
        if self.assets.is_empty() {
            return "No available native assets.".to_owned();
        }
        let mut ids: Vec<&str> = self.assets.keys().map(String::as_str).collect();
        ids.sort_unstable();
        format!("Available native assets: {}.", ids.join(", "))
    }
}

/// Opens a library as the VM's `Utils::LoadDynamicLibrary` does:
/// `dlopen(path, RTLD_LAZY)`, or `LoadLibraryW` on Windows.
fn open(path: &Path) -> Result<*mut c_void, String> {
    dl::open(path).map_err(|e| format!("Failed to load dynamic library '{}': {e}", path.display()))
}

/// Gives the current isolate group the resolver. Called once per group,
/// right after it is made and before any of its code runs.
///
/// # Safety
/// An isolate of a group made by this crate must be current, with its
/// group data a `GroupData` (see `crate::isolate::group_native_assets`).
pub(crate) unsafe fn install() {
    let mut api = sys::NativeAssetsApi {
        dlopen_absolute: None,
        dlopen_relative: None,
        dlopen_system: None,
        dlopen_process: None,
        dlopen_executable: None,
        dlsym: Some(on_dlsym),
        dlclose: None,
        dlopen: Some(on_dlopen),
        available_assets: Some(on_available_assets),
        // Not the pair that asks whether an id is registered and then
        // loads it: `dlopen` already leaves an id this does not map to the
        // process, which is where an `@Native` with no asset is found. The
        // engine sets `dlopen` too.
        contains_asset: None,
        dlopen_asset: None,
    };
    // SAFETY: per this function's contract; the VM copies the struct.
    unsafe { sys::Dart_InitializeNativeAssetsResolver(&mut api) };
}

/// The current group's assets. The VM calls the callbacks below on a mutator
/// thread with its isolate set aside but its group current.
fn current() -> Option<&'static NativeAssets> {
    // SAFETY: the VM calls these callbacks with a group of this crate's
    // current (see `install`).
    unsafe { crate::isolate::group_native_assets() }
}

/// Writes `msg` to the VM's error out-pointer, which it frees with free().
///
/// # Safety
/// `error` is null or a valid out-pointer.
unsafe fn set_error(error: *mut *mut c_char, msg: &str) {
    if !error.is_null() {
        // SAFETY: per this function's contract.
        unsafe { *error = malloc_string(msg) };
    }
}

unsafe extern "C" fn on_dlopen(asset_id: *const c_char, error: *mut *mut c_char) -> *mut c_void {
    let r = std::panic::catch_unwind(|| {
        // SAFETY: the VM passes the id as a NUL-terminated string.
        let id = unsafe { CStr::from_ptr(asset_id) }.to_string_lossy();
        match current() {
            Some(assets) => assets.open(&id),
            None => Ok(std::ptr::null_mut()),
        }
    });
    match r.unwrap_or_else(|_| Err("panicked opening a native asset".to_owned())) {
        Ok(h) => h,
        Err(msg) => {
            // SAFETY: the VM's out-pointer.
            unsafe { set_error(error, &msg) };
            std::ptr::null_mut()
        }
    }
}

unsafe extern "C" fn on_dlsym(
    handle: *mut c_void,
    symbol: *const c_char,
    error: *mut *mut c_char,
) -> *mut c_void {
    // SAFETY: a handle on_dlopen returned and a NUL-terminated name.
    unsafe {
        match dl::lookup(handle, symbol) {
            Ok(p) => p,
            Err(e) => {
                let msg = format!("Failed to lookup symbol '{}': {e}", cstr(symbol));
                set_error(error, &msg);
                std::ptr::null_mut()
            }
        }
    }
}

unsafe extern "C" fn on_available_assets() -> *mut c_char {
    let text = std::panic::catch_unwind(|| {
        current().map_or_else(
            || "No available native assets.".to_owned(),
            NativeAssets::available,
        )
    })
    .unwrap_or_default();
    malloc_string(&text)
}

/// The loader, as the VM's `Utils` uses it on each platform.
#[cfg(not(windows))]
mod dl {
    use std::ffi::{c_void, CString};
    use std::os::raw::{c_char, c_int};
    use std::path::Path;

    use crate::error::cstr;

    const RTLD_LAZY: c_int = 1;

    #[link(name = "dl")]
    extern "C" {
        fn dlopen(filename: *const c_char, flag: c_int) -> *mut c_void;
        fn dlsym(handle: *mut c_void, symbol: *const c_char) -> *mut c_void;
        fn dlerror() -> *mut c_char;
    }

    fn error() -> String {
        // SAFETY: dlerror returns null or a thread-local C string.
        unsafe { cstr(dlerror()) }
    }

    pub(super) fn open(path: &Path) -> Result<*mut c_void, String> {
        let c = CString::new(path.as_os_str().as_encoded_bytes())
            .map_err(|_| "a NUL in its path".to_owned())?;
        // SAFETY: c is a valid C string.
        let h = unsafe { dlopen(c.as_ptr(), RTLD_LAZY) };
        if h.is_null() {
            Err(error())
        } else {
            Ok(h)
        }
    }

    pub(super) fn executable() -> Result<*mut c_void, String> {
        // SAFETY: a null name opens the program itself.
        let h = unsafe { dlopen(std::ptr::null(), RTLD_LAZY) };
        if h.is_null() {
            Err(error())
        } else {
            Ok(h)
        }
    }

    /// `dlsym`; on glibc a null handle is `RTLD_DEFAULT`, the whole process.
    ///
    /// # Safety
    /// `handle` is null or from `open`/`executable`; `symbol` is a C string.
    pub(super) unsafe fn lookup(
        handle: *mut c_void,
        symbol: *const c_char,
    ) -> Result<*mut c_void, String> {
        // SAFETY: the caller's; dlerror is cleared first so a stale message
        // is not taken for this lookup's.
        unsafe {
            dlerror();
            let p = dlsym(handle, symbol);
            let e = dlerror();
            if e.is_null() {
                Ok(p)
            } else {
                Err(cstr(e))
            }
        }
    }
}

/// The loader, as the VM's `Utils` uses it on Windows: `LoadLibraryExW` and
/// `GetProcAddress`, with the whole process searched module by module, as
/// `dart:ffi`'s process lookup does there.
#[cfg(windows)]
mod dl {
    use std::ffi::c_void;
    use std::os::raw::c_char;
    use std::os::windows::ffi::OsStrExt;
    use std::path::Path;

    type Hmodule = *mut c_void;

    const FORMAT_MESSAGE_FROM_SYSTEM: u32 = 0x1000;
    const FORMAT_MESSAGE_IGNORE_INSERTS: u32 = 0x200;
    /// `MAKELANGID(LANG_ENGLISH, SUBLANG_ENGLISH_US)`, as Dart asks for.
    const ENGLISH_US: u32 = 0x0409;
    const LOAD_WITH_ALTERED_SEARCH_PATH: u32 = 0x8;

    #[link(name = "kernel32")]
    extern "system" {
        fn LoadLibraryExW(name: *const u16, file: *mut c_void, flags: u32) -> Hmodule;
        fn GetModuleHandleW(name: *const u16) -> Hmodule;
        fn GetProcAddress(module: Hmodule, name: *const c_char) -> *mut c_void;
        fn GetCurrentProcess() -> *mut c_void;
        fn K32EnumProcessModules(
            process: *mut c_void,
            modules: *mut Hmodule,
            bytes: u32,
            needed: *mut u32,
        ) -> i32;
        fn GetLastError() -> u32;
        fn FormatMessageW(
            flags: u32,
            source: *const c_void,
            id: u32,
            lang: u32,
            buf: *mut u16,
            size: u32,
            args: *mut c_void,
        ) -> u32;
    }

    /// The system's text for the thread's last error, and its code.
    fn error() -> String {
        // SAFETY: no pointers.
        let code = unsafe { GetLastError() };
        let mut buf = [0u16; 512];
        // SAFETY: buf is writable for its length; no inserts are read.
        let n = unsafe {
            FormatMessageW(
                FORMAT_MESSAGE_FROM_SYSTEM | FORMAT_MESSAGE_IGNORE_INSERTS,
                std::ptr::null(),
                code,
                ENGLISH_US,
                buf.as_mut_ptr(),
                buf.len() as u32,
                std::ptr::null_mut(),
            )
        };
        let text = String::from_utf16_lossy(&buf[..(n as usize).min(buf.len())]);
        let text = text.trim();
        if text.is_empty() {
            format!("error code: {code}")
        } else {
            format!("{text} (error code: {code})")
        }
    }

    /// A full path is opened as Dart opens an absolute or relative asset,
    /// with its own directory searched for the libraries it needs; a bare
    /// name, as Dart opens a system one, by the loader's standard search.
    /// Forward slashes, which a joined asset path can carry, are made
    /// backslashes first, as `LoadLibraryExW` wants.
    pub(super) fn open(path: &Path) -> Result<*mut c_void, String> {
        let slash = u16::from(b'/');
        let wide: Vec<u16> = path
            .as_os_str()
            .encode_wide()
            .map(|c| if c == slash { u16::from(b'\\') } else { c })
            .collect();
        if wide.contains(&0) {
            return Err("a NUL in its path".to_owned());
        }
        let wide: Vec<u16> = wide.into_iter().chain([0]).collect();
        let flags = if path.is_absolute() {
            LOAD_WITH_ALTERED_SEARCH_PATH
        } else {
            0
        };
        // SAFETY: wide is NUL-terminated; no file handle is passed.
        let h = unsafe { LoadLibraryExW(wide.as_ptr(), std::ptr::null_mut(), flags) };
        if h.is_null() {
            Err(error())
        } else {
            Ok(h)
        }
    }

    pub(super) fn executable() -> Result<*mut c_void, String> {
        // SAFETY: a null name is the program's own module.
        let h = unsafe { GetModuleHandleW(std::ptr::null()) };
        if h.is_null() {
            Err(error())
        } else {
            Ok(h)
        }
    }

    /// The modules loaded in the process, the program's first.
    fn modules() -> Result<Vec<Hmodule>, String> {
        let mut list: Vec<Hmodule> = Vec::new();
        loop {
            let bytes = u32::try_from(list.len() * size_of::<Hmodule>())
                .map_err(|_| "too many modules".to_owned())?;
            let mut needed = 0u32;
            // SAFETY: list has room for `bytes`; the pseudo handle needs no
            // closing.
            let ok = unsafe {
                K32EnumProcessModules(GetCurrentProcess(), list.as_mut_ptr(), bytes, &mut needed)
            };
            if ok == 0 {
                return Err(error());
            }
            let n = needed as usize / size_of::<Hmodule>();
            if needed <= bytes {
                list.truncate(n);
                return Ok(list);
            }
            // Modules loaded in between are caught by the next pass.
            list.resize(n, std::ptr::null_mut());
        }
    }

    /// `GetProcAddress`; a null handle searches every module. The VM does not
    /// pass one while `dlopen_process` is unset, as it is here: a "process"
    /// asset's null from `on_dlopen` sends it to its own process lookup. Kept
    /// so a null means the same as it does to `dlsym` on glibc.
    ///
    /// # Safety
    /// `handle` is null or from `open`/`executable`; `symbol` is a C string.
    pub(super) unsafe fn lookup(
        handle: *mut c_void,
        symbol: *const c_char,
    ) -> Result<*mut c_void, String> {
        if handle.is_null() {
            for m in modules()? {
                // SAFETY: a module the process has loaded; the caller's name.
                let p = unsafe { GetProcAddress(m, symbol) };
                if !p.is_null() {
                    return Ok(p);
                }
            }
            return Err("not found in any module of the process".to_owned());
        }
        // SAFETY: the caller's.
        let p = unsafe { GetProcAddress(handle, symbol) };
        if p.is_null() {
            Err(error())
        } else {
            Ok(p)
        }
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use super::*;

    fn assets(entries: &[(&str, &[&str])], search: Vec<PathBuf>) -> NativeAssets {
        NativeAssets::new(
            entries
                .iter()
                .map(|(id, loc)| {
                    (
                        (*id).to_owned(),
                        loc.iter().map(|s| (*s).to_owned()).collect(),
                    )
                })
                .collect(),
            search,
        )
    }

    #[test]
    fn an_unmapped_id_falls_through_to_the_process() {
        let a = assets(&[], vec![]);
        assert!(a.open("package:p/q.dart").unwrap().is_null());
        assert_eq!(a.available(), "No available native assets.");
    }

    #[test]
    fn a_bare_name_is_found_in_the_search_directories_first() {
        let dir = std::env::temp_dir().join(format!("fl-native-assets-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        // Not a library: the open fails, and its message names the file it
        // found in the directory, not the bare name.
        std::fs::write(dir.join("libnot.so"), b"not an ELF").unwrap();
        let a = assets(
            &[("package:p/q.dart", &["absolute", "libnot.so"])],
            vec![PathBuf::from("/nonexistent"), dir.clone()],
        );
        let e = a.open("package:p/q.dart").unwrap_err();
        assert!(
            e.contains(&dir.join("libnot.so").display().to_string()),
            "{e}"
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn an_rpath_name_is_found_in_the_search_directories_first() {
        // As a macOS bundle's manifest names a framework's library.
        let dir =
            std::env::temp_dir().join(format!("fl-native-assets-rpath-{}", std::process::id()));
        std::fs::create_dir_all(dir.join("not.framework")).unwrap();
        std::fs::write(dir.join("not.framework/not"), b"not a library").unwrap();
        let a = assets(
            &[(
                "package:p/q.dart",
                &["absolute", "@rpath/not.framework/not"],
            )],
            vec![PathBuf::from("/nonexistent"), dir.clone()],
        );
        let e = a.open("package:p/q.dart").unwrap_err();
        assert!(
            e.contains(&dir.join("not.framework/not").display().to_string()),
            "{e}"
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_library_that_is_not_there_is_an_error_naming_it() {
        let a = assets(
            &[("package:p/q.dart", &["absolute", "libfl_no_such_lib.so"])],
            vec![],
        );
        let e = a.open("package:p/q.dart").unwrap_err();
        assert!(e.contains("libfl_no_such_lib.so"), "{e}");
        assert_eq!(a.available(), "Available native assets: package:p/q.dart.");
    }

    /// A system library with `cos` in it, by the name its loader finds it:
    /// glibc's libm, Darwin's libSystem, which dyld opens from its cache, or
    /// Windows' universal C runtime.
    #[cfg(not(any(target_vendor = "apple", windows)))]
    const SYSTEM_LIBM: &str = "libm.so.6";
    #[cfg(windows)]
    const SYSTEM_LIBM: &str = "ucrtbase.dll";
    #[cfg(target_vendor = "apple")]
    const SYSTEM_LIBM: &str = "libSystem.B.dylib";

    #[test]
    fn a_system_library_opens_and_resolves() {
        let a = assets(&[("package:p/q.dart", &["system", SYSTEM_LIBM])], vec![]);
        let h = a.open("package:p/q.dart").unwrap();
        assert!(!h.is_null());
        let mut err: *mut c_char = std::ptr::null_mut();
        // SAFETY: a live handle and a NUL-terminated name.
        let p = unsafe { on_dlsym(h, c"cos".as_ptr(), &mut err) };
        assert!(!p.is_null() && err.is_null());
        // SAFETY: as above.
        let p = unsafe { on_dlsym(h, c"fl_no_such_symbol".as_ptr(), &mut err) };
        assert!(p.is_null() && !err.is_null());
        // SAFETY: a malloc'd message we own.
        let msg = unsafe { crate::error::take_c_error(err) };
        assert!(
            msg.starts_with("Failed to lookup symbol 'fl_no_such_symbol'"),
            "{msg}"
        );
    }

    #[test]
    fn process_and_executable() {
        let a = assets(
            &[
                ("package:p/a.dart", &["process"]),
                ("package:p/b.dart", &["executable"]),
            ],
            vec![],
        );
        assert!(a.open("package:p/a.dart").unwrap().is_null());
        assert!(!a.open("package:p/b.dart").unwrap().is_null());
        let bad = assets(&[("package:p/c.dart", &["elsewhere", "x"])], vec![]);
        assert!(bad.open("package:p/c.dart").is_err());
    }
}
