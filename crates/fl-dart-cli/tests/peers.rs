//! What `fl_dart_ffi::peer` tells the garbage collector an object holds,
//! against a real VM: the size rides on a handle of its own, which `take`
//! deletes for a disposed object and the VM's callback for one collected
//! with its value still in it. Either way it is gone once, and so is the
//! value. Collection timing is the GC's, so the test pins the shutdown half,
//! as the finalizer test does.
//!
//! Its own test binary: a `Vm` is once per process.

#![allow(clippy::unwrap_used, clippy::panic)]

mod common;

use common::{compile, MODE};
use fl_dart_ffi::peer;
use fl_dart_vm::{sys, IsolateConfig, Vm, VmConfig};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

struct Value(Arc<AtomicUsize>);

impl Drop for Value {
    fn drop(&mut self) {
        self.0.fetch_add(1, Ordering::SeqCst);
    }
}

/// The program's top-level `name`.
///
/// # Safety
/// An isolate is current with an API scope open.
unsafe fn top_level(name: &std::ffi::CStr) -> sys::Dart_Handle {
    // SAFETY: per this function's contract.
    unsafe {
        let field = sys::Dart_GetField(
            sys::Dart_RootLibrary(),
            sys::Dart_NewStringFromCString(name.as_ptr()),
        );
        assert!(!sys::Dart_IsError(field), "{name:?} is read");
        field
    }
}

/// The text of a Dart string.
///
/// # Safety
/// As [`top_level`], and `s` is a live handle.
unsafe fn text(s: sys::Dart_Handle) -> String {
    let mut chars = std::ptr::null();
    // SAFETY: per this function's contract; the string lives as long as the
    // scope, and is copied here.
    unsafe {
        assert!(!sys::Dart_IsError(sys::Dart_StringToCString(s, &mut chars)));
        std::ffi::CStr::from_ptr(chars)
            .to_string_lossy()
            .into_owned()
    }
}

#[test]
fn a_size_is_told_until_dispose_or_collection_and_never_after() {
    let prog = compile("peers", MODE.0);
    let vm = Vm::init(VmConfig::default()).unwrap();
    let cfg = IsolateConfig {
        print: Arc::new(|_| {}),
        ..IsolateConfig::default()
    };
    #[cfg(feature = "jit")]
    let dill = std::fs::read(&prog).unwrap();
    #[cfg(feature = "jit")]
    let mut isolate = vm.isolate_from_kernel(&dill, cfg).unwrap();
    #[cfg(feature = "aot")]
    let snapshot = Arc::new(fl_dart_vm::AotSnapshot::open(&prog).unwrap());
    #[cfg(feature = "aot")]
    let mut isolate = vm.isolate_from_aot(&snapshot, cfg).unwrap();

    let drops = Arc::new(AtomicUsize::new(0));
    assert_eq!(peer::live_weights(), 0);
    let mut own = std::ptr::null_mut();
    isolate.enter().unwrap().with(|_| {
        // SAFETY: the isolate is entered with a scope open, and each
        // wrapper is a live handle in it with its field unset.
        unsafe {
            let disposed = top_level(c"disposed");
            let kept = top_level(c"kept");
            let weightless = top_level(c"weightless");
            peer::attach(disposed, Value(Arc::clone(&drops)), 4096).unwrap();
            peer::attach(kept, Value(Arc::clone(&drops)), 4096).unwrap();
            peer::attach(weightless, Value(Arc::clone(&drops)), 0).unwrap();
            assert_eq!(peer::live_weights(), 2, "one for each with a size");

            // What a dispose native does, twice over.
            let field = peer::field(disposed).unwrap();
            let taken = peer::take::<Value>(field);
            assert!(taken.is_some());
            assert_eq!(peer::live_weights(), 1, "a disposed object weighs nothing");
            assert!(peer::take::<Value>(field).is_none(), "taken once");
            assert_eq!(peer::live_weights(), 1, "and is not unweighed again");
            drop(taken);
            assert_eq!(drops.load(Ordering::SeqCst), 1);

            // One with no size has no handle to delete.
            let field = peer::field(weightless).unwrap();
            drop(peer::take::<Value>(field));
            assert_eq!(peer::live_weights(), 1);
            assert_eq!(drops.load(Ordering::SeqCst), 2);

            // Why a value without a lock asks which isolate is current. A
            // list goes to another isolate; an object with a native field
            // does not, nor a list of one; but one of a class marked deeply
            // immutable does, as the same object, and all it holds with it.
            assert_eq!(
                text(top_level(c"sendable")),
                "sent refused refused sent sent"
            );
            let object = top_level(c"own");
            peer::attach_own(object, Value(Arc::clone(&drops))).unwrap();
            own = peer::field(object).unwrap();
            assert!(peer::with_own::<Value, _>(own, |_| ()).is_some());
        }
    });

    // Its isolate reaches it, and no other does, nor a thread in none.
    // SAFETY: the object is live, held by a variable of its isolate's.
    let reached = || unsafe { peer::with_own::<Value, _>(own, |_| ()).is_some() };
    assert!(!reached(), "in no isolate");
    #[cfg(feature = "jit")]
    let mut other = vm
        .isolate_from_kernel(&dill, IsolateConfig::default())
        .unwrap();
    #[cfg(feature = "aot")]
    let mut other = vm
        .isolate_from_aot(&snapshot, IsolateConfig::default())
        .unwrap();
    other
        .enter()
        .unwrap()
        .with(|_| assert!(!reached(), "in another isolate"));
    other.shutdown();
    isolate
        .enter()
        .unwrap()
        .with(|_| assert!(reached(), "in its own again"));
    isolate.shutdown();
    assert_eq!(
        peer::live_weights(),
        0,
        "the one never disposed is unweighed by shutdown"
    );
    assert_eq!(drops.load(Ordering::SeqCst), 4, "and the values dropped");
    drop(vm);
    assert_eq!(peer::live_weights(), 0);
    assert_eq!(drops.load(Ordering::SeqCst), 4, "none dropped twice");
}
