//! Reading native arguments.

use crate::sys;

/// The UTF-8 of a Dart `String`, or `None` for null or a non-string.
///
/// # Safety
/// The isolate is current with an API scope open, and `h` is a live handle.
pub unsafe fn string(h: sys::Dart_Handle) -> Option<String> {
    // SAFETY: per this function's contract.
    unsafe {
        if sys::Dart_IsNull(h) || !sys::Dart_IsString(h) {
            return None;
        }
        let mut p: *mut u8 = std::ptr::null_mut();
        let mut len: isize = 0;
        if sys::Dart_IsError(sys::Dart_StringToUTF8(h, &mut p, &mut len)) || p.is_null() {
            return None;
        }
        // The VM owns the bytes for the scope's lifetime; copy them out.
        let bytes = std::slice::from_raw_parts(p, len as usize);
        Some(String::from_utf8_lossy(bytes).into_owned())
    }
}

/// Dart `null`, for natives that return a `Handle`.
///
/// # Safety
/// The isolate is current.
pub unsafe fn null() -> sys::Dart_Handle {
    // SAFETY: per this function's contract.
    unsafe { sys::Dart_Null() }
}

/// A copy of the bytes of a typed-data object (`ByteData`, `Uint8List`, any
/// `TypedData`), or `None` for null or anything else.
///
/// # Safety
/// The isolate is current with an API scope open, and `h` is a live handle.
pub unsafe fn bytes(h: sys::Dart_Handle) -> Option<Vec<u8>> {
    // SAFETY: per this function's contract.
    unsafe {
        // Many callers' arguments are null as often as not, for which this
        // is cheaper than the error the VM makes when asked for the data.
        if sys::Dart_IsNull(h) {
            return None;
        }
        with_bytes(h, <[u8]>::to_vec)
    }
}

/// What `read` makes of the bytes of a typed-data object, or `None` for
/// null or anything else. Copies nothing, where [`bytes`] does: for data
/// that is never null and read many times a frame, a paint's. For null the
/// VM makes an `ArgumentError`, in Dart code, which is dropped.
///
/// # Safety
/// As [`bytes`]. `read` calls nothing of the VM's, which has lent the bytes.
pub unsafe fn with_bytes<R>(h: sys::Dart_Handle, read: impl FnOnce(&[u8]) -> R) -> Option<R> {
    // SAFETY: per this function's contract; the VM says the data has as many
    // elements of its type.
    unsafe {
        lend(h, |ty, data, len| {
            // Every element type is a whole number of bytes, and ByteData's
            // element is one.
            let size = match ty {
                sys::Dart_TypedData_Type::Dart_TypedData_kByteData
                | sys::Dart_TypedData_Type::Dart_TypedData_kInt8
                | sys::Dart_TypedData_Type::Dart_TypedData_kUint8
                | sys::Dart_TypedData_Type::Dart_TypedData_kUint8Clamped => 1,
                sys::Dart_TypedData_Type::Dart_TypedData_kInt16
                | sys::Dart_TypedData_Type::Dart_TypedData_kUint16 => 2,
                sys::Dart_TypedData_Type::Dart_TypedData_kInt32
                | sys::Dart_TypedData_Type::Dart_TypedData_kUint32
                | sys::Dart_TypedData_Type::Dart_TypedData_kFloat32 => 4,
                sys::Dart_TypedData_Type::Dart_TypedData_kInt64
                | sys::Dart_TypedData_Type::Dart_TypedData_kUint64
                | sys::Dart_TypedData_Type::Dart_TypedData_kFloat64 => 8,
                _ => return None,
            };
            Some(read(std::slice::from_raw_parts(data, len * size)))
        })
    }
}

/// The elements of a `Float32List`, or `None` for null or any other type.
///
/// # Safety
/// As [`bytes`].
pub unsafe fn f32s(h: sys::Dart_Handle) -> Option<Vec<f32>> {
    // SAFETY: per this function's contract.
    unsafe {
        typed(h, sys::Dart_TypedData_Type::Dart_TypedData_kFloat32, |b| {
            b.iter().map(|c| f32::from_ne_bytes(*c)).collect()
        })
    }
}

/// The elements of a `Float64List`, or `None` for null or any other type.
///
/// # Safety
/// As [`bytes`].
pub unsafe fn f64s(h: sys::Dart_Handle) -> Option<Vec<f64>> {
    // SAFETY: per this function's contract.
    unsafe {
        typed(h, sys::Dart_TypedData_Type::Dart_TypedData_kFloat64, |b| {
            b.iter().map(|c| f64::from_ne_bytes(*c)).collect()
        })
    }
}

/// The elements of an `Int32List`, or `None` for null or any other type.
///
/// # Safety
/// As [`bytes`].
pub unsafe fn i32s(h: sys::Dart_Handle) -> Option<Vec<i32>> {
    // SAFETY: per this function's contract.
    unsafe {
        typed(h, sys::Dart_TypedData_Type::Dart_TypedData_kInt32, |b| {
            b.iter().map(|c| i32::from_ne_bytes(*c)).collect()
        })
    }
}

/// The elements of a `Uint16List`, or `None` for null or any other type.
///
/// # Safety
/// As [`bytes`].
pub unsafe fn u16s(h: sys::Dart_Handle) -> Option<Vec<u16>> {
    // SAFETY: per this function's contract.
    unsafe {
        typed(h, sys::Dart_TypedData_Type::Dart_TypedData_kUint16, |b| {
            b.iter().map(|c| u16::from_ne_bytes(*c)).collect()
        })
    }
}

/// The elements of a `Float64List` of exactly `L`, or `None` for null, any
/// other type or any other length. Allocates nothing, where [`f64s`] does:
/// for a list of a known length read many times a frame and seldom null, a
/// matrix.
///
/// # Safety
/// As [`bytes`].
pub unsafe fn f64_array<const L: usize>(h: sys::Dart_Handle) -> Option<[f64; L]> {
    // SAFETY: per this function's contract.
    unsafe {
        lend_typed(h, sys::Dart_TypedData_Type::Dart_TypedData_kFloat64, |b| {
            <[[u8; 8]; L]>::try_from(b)
                .ok()
                .map(|b| b.map(f64::from_ne_bytes))
        })
    }
    .flatten()
}

/// What `read` makes of the elements of typed data of type `want`, given as
/// `N` bytes each; `N` is that type's size. `None` for null or any other
/// type. `read` copies what it keeps, and calls nothing of the VM's: the
/// data is the VM's own, and lent.
///
/// # Safety
/// As [`bytes`].
unsafe fn typed<const N: usize, R>(
    h: sys::Dart_Handle,
    want: sys::Dart_TypedData_Type,
    read: impl FnOnce(&[[u8; N]]) -> R,
) -> Option<R> {
    // SAFETY: per this function's contract; data of this type has elements of
    // `N` bytes.
    unsafe {
        if sys::Dart_IsNull(h) {
            return None;
        }
        lend_typed(h, want, read)
    }
}

/// As [`typed`], for an argument that is seldom null, which costs what it
/// does in [`with_bytes`].
///
/// # Safety
/// As [`bytes`].
unsafe fn lend_typed<const N: usize, R>(
    h: sys::Dart_Handle,
    want: sys::Dart_TypedData_Type,
    read: impl FnOnce(&[[u8; N]]) -> R,
) -> Option<R> {
    // SAFETY: per this function's contract; data of this type has elements of
    // `N` bytes.
    unsafe {
        lend(h, |ty, data, len| {
            (ty == want).then(|| read(std::slice::from_raw_parts(data, len * N).as_chunks().0))
        })
    }
}

/// Runs `read` on the type, address and length in elements of typed data the
/// VM lends, and gives the data back. `None` for null or anything that is
/// not typed data. Each call into the VM costs, and this makes two for data
/// that is there: whether the first failed is asked only where it gave no
/// address.
///
/// # Safety
/// As [`bytes`]. `read` calls nothing of the VM's and keeps no reference to
/// the data.
unsafe fn lend<R>(
    h: sys::Dart_Handle,
    read: impl FnOnce(sys::Dart_TypedData_Type, *const u8, usize) -> Option<R>,
) -> Option<R> {
    let mut ty = sys::Dart_TypedData_Type::Dart_TypedData_kInvalid;
    let mut data: *mut std::ffi::c_void = std::ptr::null_mut();
    let mut len: isize = 0;
    // SAFETY: per this function's contract. Between acquire and release no
    // other API call is made but where nothing was read. The VM writes the
    // address only where it lends the data.
    unsafe {
        let acquired = sys::Dart_TypedDataAcquireData(h, &mut ty, &mut data, &mut len);
        if data.is_null() && sys::Dart_IsError(acquired) {
            return None;
        }
        let _lent = Lent(h);
        let len = usize::try_from(len).ok()?;
        (!data.is_null())
            .then(|| read(ty, data as *const u8, len))
            .flatten()
    }
}

/// Typed data the VM has lent, given back when this goes, also where what
/// reads it panics.
struct Lent(sys::Dart_Handle);

impl Drop for Lent {
    fn drop(&mut self) {
        // SAFETY: made with the data acquired, in the scope the handle is
        // of, which it does not leave.
        let _ = unsafe { sys::Dart_TypedDataReleaseData(self.0) };
    }
}

/// A new `Float32List` holding `values`, for natives that return one. Dart
/// null if the VM cannot make it.
///
/// # Safety
/// The isolate is current with an API scope open.
pub unsafe fn new_f32s(values: &[f32]) -> sys::Dart_Handle {
    // SAFETY: per this function's contract.
    unsafe { new_typed(sys::Dart_TypedData_Type::Dart_TypedData_kFloat32, values) }
}

/// A `Uint8List` over `bytes` themselves, which the VM lets go of when it
/// collects the list, or when the last isolate of its group ends: there may
/// be many, and a copy would be made on the thread the application runs on.
/// The VM is told how much memory they hold, spare room among it, and counts
/// that as its own when it decides to collect. Dart null, and `bytes` let go
/// of here, if the VM cannot make it.
///
/// # Safety
/// As [`new_f32s`].
pub unsafe fn give_u8s(bytes: Vec<u8>) -> sys::Dart_Handle {
    /// Lets go of what [`give_u8s`] gave the VM, on whichever thread it
    /// collects on.
    unsafe extern "C" fn release(_: *mut std::ffi::c_void, peer: *mut std::ffi::c_void) {
        // SAFETY: the box give_u8s made of them, given to one list only,
        // whose finalizer the VM calls once.
        drop(unsafe { Box::from_raw(peer.cast::<Vec<u8>>()) });
    }
    let (len, held) = (bytes.len(), bytes.capacity());
    let peer = Box::into_raw(Box::new(bytes));
    // SAFETY: per this function's contract. The bytes stay where they are
    // until `release`: nothing else has the box they are held by. The VM
    // calls that only for a list it made, so the box is still ours if it
    // made none.
    unsafe {
        let data = (*peer).as_mut_ptr().cast();
        let h = sys::Dart_NewExternalTypedDataWithFinalizer(
            sys::Dart_TypedData_Type::Dart_TypedData_kUint8,
            data,
            len as isize,
            peer.cast(),
            held as isize,
            Some(release),
        );
        if sys::Dart_IsError(h) {
            drop(Box::from_raw(peer));
            return sys::Dart_Null();
        }
        h
    }
}

/// A new `Float64List` holding `values`; as [`new_f32s`].
///
/// # Safety
/// As [`new_f32s`].
pub unsafe fn new_f64s(values: &[f64]) -> sys::Dart_Handle {
    // SAFETY: per this function's contract.
    unsafe { new_typed(sys::Dart_TypedData_Type::Dart_TypedData_kFloat64, values) }
}

/// A new `Int32List` holding `values`; as [`new_f32s`].
///
/// # Safety
/// As [`new_f32s`].
pub unsafe fn new_i32s(values: &[i32]) -> sys::Dart_Handle {
    // SAFETY: per this function's contract.
    unsafe { new_typed(sys::Dart_TypedData_Type::Dart_TypedData_kInt32, values) }
}

/// A new `Int64List` holding `values`, which is a Dart `List<int>`; as
/// [`new_f32s`].
///
/// # Safety
/// As [`new_f32s`].
pub unsafe fn new_i64s(values: &[i64]) -> sys::Dart_Handle {
    // SAFETY: per this function's contract.
    unsafe { new_typed(sys::Dart_TypedData_Type::Dart_TypedData_kInt64, values) }
}

/// Typed data of `ty` holding `values`, whose element type must be `ty`'s.
///
/// # Safety
/// As [`new_f32s`]; `T` is the element type of `ty`.
unsafe fn new_typed<T: Copy>(ty: sys::Dart_TypedData_Type, values: &[T]) -> sys::Dart_Handle {
    // SAFETY: per this function's contract; the copy is bounded by the
    // length the list was made with, in elements of T.
    unsafe {
        let h = sys::Dart_NewTypedData(ty, values.len() as isize);
        if sys::Dart_IsError(h) {
            return sys::Dart_Null();
        }
        let mut got = ty;
        let mut data: *mut std::ffi::c_void = std::ptr::null_mut();
        let mut len: isize = 0;
        if sys::Dart_IsError(sys::Dart_TypedDataAcquireData(
            h, &mut got, &mut data, &mut len,
        )) || data.is_null()
        {
            return sys::Dart_Null();
        }
        let n = values.len().min(len.max(0) as usize);
        std::ptr::copy_nonoverlapping(values.as_ptr(), data as *mut T, n);
        let _ = sys::Dart_TypedDataReleaseData(h);
        h
    }
}

/// Whether `h` is a `List` with any element that is not null. Null, or
/// anything that is not a list, is false.
///
/// # Safety
/// As [`bytes`].
pub unsafe fn any_non_null(h: sys::Dart_Handle) -> bool {
    // SAFETY: per this function's contract; indices stay below the length
    // the VM reported.
    unsafe {
        if sys::Dart_IsNull(h) || !sys::Dart_IsList(h) {
            return false;
        }
        let mut len: isize = 0;
        if sys::Dart_IsError(sys::Dart_ListLength(h, &mut len)) {
            return false;
        }
        (0..len).any(|i| {
            let e = sys::Dart_ListGetAt(h, i);
            !sys::Dart_IsError(e) && !sys::Dart_IsNull(e)
        })
    }
}

/// A new `ByteData` holding `bytes`, to hand to Dart. Dart null if the VM
/// cannot make it.
///
/// # Safety
/// The isolate is current with an API scope open.
pub unsafe fn new_byte_data(bytes: &[u8]) -> sys::Dart_Handle {
    // SAFETY: per this function's contract; the copy is bounded by the
    // length the data was made with.
    unsafe {
        let h = sys::Dart_NewTypedData(
            sys::Dart_TypedData_Type::Dart_TypedData_kByteData,
            bytes.len() as isize,
        );
        if sys::Dart_IsError(h) {
            return sys::Dart_Null();
        }
        let mut ty = sys::Dart_TypedData_Type::Dart_TypedData_kByteData;
        let mut data: *mut std::ffi::c_void = std::ptr::null_mut();
        let mut len: isize = 0;
        if sys::Dart_IsError(sys::Dart_TypedDataAcquireData(
            h, &mut ty, &mut data, &mut len,
        )) || data.is_null()
        {
            return sys::Dart_Null();
        }
        let n = bytes.len().min(len.max(0) as usize);
        std::ptr::copy_nonoverlapping(bytes.as_ptr(), data as *mut u8, n);
        let _ = sys::Dart_TypedDataReleaseData(h);
        h
    }
}
