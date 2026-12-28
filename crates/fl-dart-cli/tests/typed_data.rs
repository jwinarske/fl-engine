//! What `fl_dart_ffi::args` reads of typed data, against a real VM: the
//! elements of the type asked for, nothing of null or of anything else, and
//! the data given back each time, without which the VM takes no call that
//! may run Dart and collects nothing.
//!
//! Its own test binary: a `Vm` is once per process.

#![allow(clippy::unwrap_used, clippy::panic)]

mod common;

use common::{compile, MODE};
use fl_dart_ffi::args;
use fl_dart_vm::{sys, IsolateConfig, Vm, VmConfig};
use std::sync::Arc;

/// The VM lends nothing any more: it reads a variable of the program's,
/// which it refuses while it does.
///
/// # Safety
/// An isolate is current with an API scope open.
unsafe fn given_back(what: &str) {
    // SAFETY: per this function's contract.
    unsafe {
        let field = sys::Dart_GetField(
            sys::Dart_RootLibrary(),
            sys::Dart_NewStringFromCString(c"kept".as_ptr()),
        );
        assert!(!sys::Dart_IsError(field), "{what}: not given back");
    }
}

#[test]
fn typed_data_is_read_and_given_back() {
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

    isolate.enter().unwrap().with(|_| {
        // SAFETY: the isolate is entered with a scope open, in which every
        // handle here is made; the external data has no elements.
        unsafe {
            let matrix: Vec<f64> = (0..16).map(f64::from).collect();
            let doubles = args::new_f64s(&matrix);
            assert_eq!(args::f64_array::<16>(doubles).unwrap()[..], matrix[..]);
            given_back("a matrix");
            assert!(args::f64_array::<9>(doubles).is_none(), "another length");
            given_back("a matrix of another length");
            assert_eq!(args::f64s(doubles), Some(matrix.clone()));
            assert!(args::f32s(doubles).is_none(), "another type");
            given_back("a list of another type");
            let as_bytes: Vec<u8> = matrix.iter().flat_map(|v| v.to_ne_bytes()).collect();
            assert_eq!(args::bytes(doubles), Some(as_bytes), "eight a double");

            let data = args::new_byte_data(&[1, 2, 3]);
            assert_eq!(args::with_bytes(data, <[u8]>::to_vec), Some(vec![1, 2, 3]));
            given_back("a ByteData");
            assert_eq!(args::bytes(data), Some(vec![1, 2, 3]));
            let empty = args::new_byte_data(&[]);
            assert_eq!(args::with_bytes(empty, <[u8]>::len), Some(0));
            given_back("an empty ByteData");

            assert_eq!(
                args::f32s(args::new_f32s(&[0.5, -2.0])),
                Some(vec![0.5, -2.0])
            );
            let ints = args::new_i32s(&[7, -1]);
            assert_eq!(args::i32s(ints), Some(vec![7, -1]));
            assert!(args::u16s(ints).is_none(), "another type");
            let shorts =
                sys::Dart_NewTypedData(sys::Dart_TypedData_Type::Dart_TypedData_kUint16, 3);
            assert_eq!(args::u16s(shorts), Some(vec![0; 3]));
            let no_doubles = args::new_f64s(&[]);
            assert_eq!(args::f64s(no_doubles), Some(vec![]));
            assert!(args::f64_array::<16>(no_doubles).is_none(), "none of 16");
            given_back("lists of the other types");

            let nowhere = sys::Dart_NewExternalTypedData(
                sys::Dart_TypedData_Type::Dart_TypedData_kUint8,
                std::ptr::null_mut(),
                0,
            );
            assert!(!sys::Dart_IsError(nowhere));
            assert_eq!(args::bytes(nowhere), None, "no address to read from");
            assert_eq!(args::with_bytes(nowhere, <[u8]>::len), None);
            given_back("data with no address");

            let text = sys::Dart_NewStringFromCString(c"text".as_ptr());
            for (other, what) in [(sys::Dart_Null(), "null"), (text, "a String")] {
                assert!(args::with_bytes(other, <[u8]>::len).is_none(), "{what}");
                assert!(args::bytes(other).is_none(), "{what}");
                assert!(args::f64_array::<16>(other).is_none(), "{what}");
                assert!(args::f64s(other).is_none(), "{what}");
                given_back(what);
            }

            // What reads them panics: given back all the same.
            let panicked = std::panic::catch_unwind(|| {
                args::with_bytes(data, |_| -> () { panic!("in the read") })
            });
            assert!(panicked.is_err());
            given_back("data whose reading panicked");
        }
    });
}
