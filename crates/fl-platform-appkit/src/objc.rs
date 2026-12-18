//! The Objective-C runtime, as much of it as a window needs: classes and
//! selectors by name, a message sent with the types it takes, a class of
//! this crate's own made at run time, and autorelease pools.
//!
//! On arm64 every message goes through `objc_msgSend`, whatever it returns:
//! a structure of up to four doubles, as `CGRect` is, comes back in
//! registers, so there is no `_stret` form to choose.

use std::ffi::{c_char, c_void, CStr};

/// An object: an instance, or a class.
pub type Id = *mut c_void;
/// A selector.
pub type Sel = *const c_void;

/// `CGFloat` is a double on every 64-bit target.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct CGSize {
    pub width: f64,
    pub height: f64,
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct CGPoint {
    pub x: f64,
    pub y: f64,
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct CGRect {
    pub origin: CGPoint,
    pub size: CGSize,
}

#[link(name = "objc", kind = "dylib")]
extern "C" {
    fn objc_getClass(name: *const c_char) -> Id;
    fn sel_registerName(name: *const c_char) -> Sel;
    pub fn objc_msgSend();
    fn objc_allocateClassPair(superclass: Id, name: *const c_char, extra: usize) -> Id;
    fn objc_registerClassPair(class: Id);
    fn class_addIvar(
        class: Id,
        name: *const c_char,
        size: usize,
        alignment: u8,
        types: *const c_char,
    ) -> bool;
    fn class_addMethod(class: Id, sel: Sel, imp: *const c_void, types: *const c_char) -> bool;
    fn class_addProtocol(class: Id, protocol: Id) -> bool;
    fn objc_getProtocol(name: *const c_char) -> Id;
    fn sel_getName(sel: Sel) -> *const c_char;
    fn class_getInstanceVariable(class: Id, name: *const c_char) -> *mut c_void;
    fn ivar_getOffset(ivar: *mut c_void) -> isize;
    pub fn objc_release(object: Id);
    pub fn objc_retain(object: Id) -> Id;
    fn objc_autoreleasePoolPush() -> *mut c_void;
    fn objc_autoreleasePoolPop(pool: *mut c_void);
}

// The classes the window is made of are AppKit's and Core Animation's, and
// the runtime finds a class by name only in an image that is loaded.
#[link(name = "AppKit", kind = "framework")]
extern "C" {}
#[link(name = "QuartzCore", kind = "framework")]
extern "C" {
    /// `kCAGravityTopLeft`: contents at the top left, at their own size.
    pub static kCAGravityTopLeft: Id;
    /// The host's clock in seconds, the one a display link's times are in.
    pub fn CACurrentMediaTime() -> f64;
}

#[link(name = "Foundation", kind = "framework")]
extern "C" {
    /// `NSDefaultRunLoopMode`, the mode events are read in.
    pub static NSDefaultRunLoopMode: Id;
    /// `NSRunLoopCommonModes`: the default, and those AppKit runs while the
    /// user drags or a menu is open.
    pub static NSRunLoopCommonModes: Id;
}

extern "C" {
    fn pthread_main_np() -> i32;
}

/// Whether this is the process's main thread, the one AppKit's windows are
/// made and changed on.
pub fn on_main_thread() -> bool {
    // SAFETY: takes nothing and reads only the calling thread.
    unsafe { pthread_main_np() == 1 }
}

/// The class named `name`, NUL-terminated; null if none is loaded.
pub fn class(name: &CStr) -> Id {
    // SAFETY: the name is a NUL-terminated string.
    unsafe { objc_getClass(name.as_ptr()) }
}

/// The selector named `name`, NUL-terminated.
pub fn sel(name: &CStr) -> Sel {
    // SAFETY: the name is a NUL-terminated string; a selector is made for
    // any name the runtime has not seen.
    unsafe { sel_registerName(name.as_ptr()) }
}

/// Sends `$obj` the message `$sel` with arguments of the types given,
/// returning `$ret`: `msg!(window, c"setContentSize:", size; CGSize => ())`.
///
/// # Safety
///
/// Used in an unsafe block: the receiver must be a live object or null, and
/// the types must be those the method is declared with.
macro_rules! msg {
    ($obj:expr, $sel:expr $(, $arg:expr ; $ty:ty)* => $ret:ty) => {{
        let send: unsafe extern "C" fn($crate::objc::Id, $crate::objc::Sel $(, $ty)*) -> $ret =
            std::mem::transmute($crate::objc::objc_msgSend as unsafe extern "C" fn());
        send($obj, $crate::objc::sel($sel) $(, $arg)*)
    }};
}
pub(crate) use msg;

/// Runs `f` inside an autorelease pool, which releases what AppKit handed
/// back autoreleased once `f` returns.
pub fn autoreleased<T>(f: impl FnOnce() -> T) -> T {
    // SAFETY: a pool pushed is popped on this thread, after `f`.
    let pool = unsafe { objc_autoreleasePoolPush() };
    let out = f();
    // SAFETY: the pool pushed above, and the innermost.
    unsafe { objc_autoreleasePoolPop(pool) };
    out
}

/// `NSRange`.
#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct NSRange {
    pub location: usize,
    pub length: usize,
}

/// An `NSString`'s text, or an `NSAttributedString`'s; empty for neither.
pub fn string_of(text: Id) -> String {
    if text.is_null() {
        return String::new();
    }
    // SAFETY: an object AppKit handed over, asked what it is first. The
    // units are written into room for as many as the string says it has.
    unsafe {
        let attributed = class(c"NSAttributedString");
        let text = if msg!(text, c"isKindOfClass:", attributed; Id => bool) {
            msg!(text, c"string" => Id)
        } else {
            text
        };
        if !msg!(text, c"isKindOfClass:", class(c"NSString"); Id => bool) {
            return String::new();
        }
        let length = msg!(text, c"length" => usize);
        let mut units = vec![0u16; length];
        msg!(
            text,
            c"getCharacters:range:",
            units.as_mut_ptr(); *mut u16,
            NSRange { location: 0, length }; NSRange
            => ()
        );
        String::from_utf16_lossy(&units)
    }
}

/// An autoreleased `NSString` of `text`, a NUL in it and all.
pub fn string(text: &str) -> Id {
    string_from(&text.encode_utf16().collect::<Vec<_>>())
}

/// An autoreleased `NSString` of UTF-16 code units, copied.
pub fn string_from(units: &[u16]) -> Id {
    // SAFETY: as many units as said are read, and copied.
    unsafe {
        msg!(
            class(c"NSString"),
            c"stringWithCharacters:length:",
            units.as_ptr(); *const u16,
            units.len(); usize
            => Id
        )
    }
}

/// A class of this crate's own, made once: a subclass of `superclass` with
/// one pointer-sized instance variable, `ivar`, and the methods given, each
/// a selector, its function and its type encoding. Null if the runtime
/// refused it.
///
/// # Safety
///
/// Each function must take the arguments its encoding names, the receiver
/// and the selector first, with the C calling convention.
pub unsafe fn make_class(
    name: &CStr,
    superclass: &CStr,
    ivar: &CStr,
    methods: &[(&CStr, *const c_void, &CStr)],
) -> Id {
    // SAFETY: the names are NUL-terminated; a class of this name not yet
    // registered is made here, and the caller makes it once.
    unsafe {
        let class = objc_allocateClassPair(self::class(superclass), name.as_ptr(), 0);
        if class.is_null() {
            return std::ptr::null_mut();
        }
        let size = std::mem::size_of::<*mut c_void>();
        // The alignment is given as its log2.
        let added = class_addIvar(
            class,
            ivar.as_ptr(),
            size,
            size.trailing_zeros() as u8,
            c"^v".as_ptr(),
        );
        for (selector, imp, types) in methods {
            class_addMethod(class, sel(selector), *imp, types.as_ptr());
        }
        objc_registerClassPair(class);
        if added {
            class
        } else {
            std::ptr::null_mut()
        }
    }
}

/// Says `class` conforms to the protocol named `name`, if there are both.
///
/// # Safety
///
/// `class` is null or a class this crate made.
pub unsafe fn conform(class: Id, name: &CStr) {
    // SAFETY: the class is live, as the caller says, and the name
    // NUL-terminated.
    unsafe {
        let protocol = objc_getProtocol(name.as_ptr());
        if !class.is_null() && !protocol.is_null() {
            class_addProtocol(class, protocol);
        }
    }
}

/// A selector's name; empty for none.
pub fn name_of(sel: Sel) -> &'static CStr {
    if sel.is_null() {
        return c"";
    }
    // SAFETY: a selector's name is the runtime's, for the process's life.
    unsafe { CStr::from_ptr(sel_getName(sel)) }
}

/// Where the pointer-sized instance variable `ivar` of `class` is in each
/// of its instances, in bytes; `None` if it has none.
pub fn ivar_offset(class: Id, ivar: &CStr) -> Option<isize> {
    // SAFETY: the class is a live class and the name NUL-terminated.
    let ivar = unsafe { class_getInstanceVariable(class, ivar.as_ptr()) };
    // SAFETY: an instance variable the runtime handed back.
    (!ivar.is_null()).then(|| unsafe { ivar_getOffset(ivar) })
}
