//! `DeviceBuffer`: bytes on the device, for a draw's vertices, indices and
//! uniforms.

// The natives are named as the engine exports them.
#![allow(non_snake_case)]

use std::ffi::{c_int, c_void};
use std::sync::{Arc, Mutex};

use fl_dart_ffi::{args, guard, peer, sys};

use super::indices::Indices;
use super::Command;

/// `StorageMode.hostVisible`'s index, and `devicePrivate`'s. A buffer has
/// no third: `deviceTransient` is an attachment's.
const HOST_VISIBLE: i64 = 0;
const DEVICE_PRIVATE: i64 = 1;

/// The most bytes one buffer may have. Flutter GPU's own host buffer takes
/// its memory a megabyte at a time; this is far past what one would be.
pub(super) const MAX_BUFFER_BYTES: u64 = 256 << 20;

/// A buffer: its id, which is the buffer to the device, and what the
/// natives check a use of it against. Shared by its Dart object and by
/// every pass that draws from it and has not been submitted, so that it
/// outlives the object where a draw still names it.
pub(super) struct Buffer {
    pub(super) id: u64,
    pub(super) size: u64,
    host_visible: bool,
    /// What it took of the budget, given back when it goes.
    held: u64,
    /// The largest index in each part of it, on a device that does not
    /// bound an indexed draw's vertex reads itself; `None` on one that
    /// does, where nothing is kept (#132).
    indices: Option<Mutex<Indices>>,
}

/// What is known of the largest index a draw reads from a buffer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Largest {
    /// The device bounds the draw's reads: nothing is kept to know it by.
    Bounded,
    /// No index is larger than this.
    Known(u32),
    /// Some of what the draw reads was never written, or was written by
    /// the device.
    Unknown,
}

impl Buffer {
    fn indices(&self) -> Option<std::sync::MutexGuard<'_, Indices>> {
        Some(
            self.indices
                .as_ref()?
                .lock()
                .unwrap_or_else(|e| e.into_inner()),
        )
    }

    /// Whether the largest index in each part of it is kept.
    pub(super) fn keeps_indices(&self) -> bool {
        self.indices.is_some()
    }

    /// `bytes` are written at `offset`, which with them is inside it.
    fn wrote(&self, offset: u64, bytes: &[u8]) {
        if let Some(mut indices) = self.indices() {
            indices.wrote(offset, bytes);
        }
    }

    /// What it holds from `offset` on is not known from here: the device
    /// writes there, or a write there was not sent.
    pub(super) fn not_known_from(&self, offset: u64) {
        if let Some(mut indices) = self.indices() {
            indices.forget(offset, self.size.saturating_sub(offset));
        }
    }

    /// The largest index in `length` bytes from `offset`, as 32-bit
    /// indices if `wide` and 16-bit ones otherwise.
    pub(super) fn largest_index(&self, offset: u64, length: u64, wide: bool) -> Largest {
        match self.indices() {
            None => Largest::Bounded,
            Some(indices) => indices
                .largest(offset, length, wide)
                .map_or(Largest::Unknown, Largest::Known),
        }
    }
}

/// The buffer whose peer `raw` is.
///
/// # Safety
/// `raw` is the VM's pointer for a `DeviceBuffer`.
pub(super) unsafe fn of(raw: *mut c_void) -> Option<Arc<Buffer>> {
    // SAFETY: per this function's contract.
    unsafe { peer::with::<Arc<Buffer>, _>(raw, |b| Arc::clone(b)) }
}

#[cfg(test)]
impl Buffer {
    /// One for a test: no object, nothing of the budget.
    pub(super) fn of_size(id: u64, size: u64) -> Arc<Buffer> {
        Arc::new(Self::bare(id, size, None))
    }

    /// One on a device that does not bound an indexed draw's reads, with
    /// `bytes` written at `offset`.
    pub(super) fn of_indices(id: u64, size: u64, offset: u64, bytes: &[u8]) -> Arc<Buffer> {
        let buffer = Self::bare(id, size, Some(Mutex::new(Indices::new(size))));
        buffer.wrote(offset, bytes);
        Arc::new(buffer)
    }

    /// As [`DeviceBuffer.overwrite`] writes it.
    pub(super) fn overwrite(&self, offset: u64, bytes: &[u8]) {
        self.wrote(offset, bytes);
    }

    fn bare(id: u64, size: u64, indices: Option<Mutex<Indices>>) -> Buffer {
        Buffer {
            id: crate::gpu::TEST_IDS + id,
            size,
            host_visible: true,
            held: 0,
            indices,
        }
    }
}

impl Drop for Buffer {
    /// The object was collected, or never finished being made, and no pass
    /// still draws from it. On whatever thread let go of it last: the
    /// collector's, where that was the object.
    fn drop(&mut self) {
        super::send(Command::DestroyBuffer { id: self.id });
        super::forget(self.id);
        super::release(self.held);
    }
}

/// Whether a buffer of `size` bytes in `storage_mode` is one this makes.
fn describes_a_buffer(storage_mode: i64, size: i64) -> Option<(bool, u64)> {
    let host_visible = match storage_mode {
        HOST_VISIBLE => true,
        DEVICE_PRIVATE => false,
        _ => return None,
    };
    let size = u64::try_from(size).ok()?;
    (1..=MAX_BUFFER_BYTES)
        .contains(&size)
        .then_some((host_visible, size))
}

/// Whether `length` bytes at `offset` lie inside a buffer of `size`.
fn inside(size: u64, offset: i64, length: usize) -> Option<u64> {
    let offset = u64::try_from(offset).ok()?;
    let end = offset.checked_add(u64::try_from(length).ok()?)?;
    (end <= size).then_some(offset)
}

/// Makes the buffer and its peer. The budget is taken first and given back
/// by the peer, so a buffer refused anywhere after that costs nothing.
///
/// # Safety
/// A Handle-parameter native: isolate current, scope open; `context` is the
/// VM's pointer for the `GpuContext` argument.
unsafe fn make(
    wrapper: sys::Dart_Handle,
    context: *mut c_void,
    host_visible: bool,
    size: u64,
    bytes: Option<Vec<u8>>,
) -> bool {
    // SAFETY: per this function's contract.
    let Some(device) = (unsafe { super::context::device_of(context) }) else {
        return false;
    };
    if !super::hold(size, device.buffer_budget) {
        eprintln!(
            "fl-ui: a {size}-byte buffer is past what Flutter GPU's buffers may hold, {} bytes",
            device.buffer_budget
        );
        return false;
    }
    let buffer = Arc::new(Buffer {
        id: super::new_id(),
        size,
        host_visible,
        held: size,
        indices: (!device.pipeline_robustness).then(|| Mutex::new(Indices::new(size))),
    });
    if let Some(bytes) = &bytes {
        buffer.wrote(0, bytes);
    }
    let id = buffer.id;
    // The object's size to the collector: memory it cannot see otherwise.
    let external = usize::try_from(size).unwrap_or(usize::MAX);
    // SAFETY: per this function's contract. A peer not attached is dropped,
    // which gives the budget back.
    if let Err(e) = unsafe { peer::attach(wrapper, buffer, external) } {
        eprintln!("fl-ui: DeviceBuffer: {e}");
        return false;
    }
    // After the peer: from here the object's end is what destroys it.
    super::send(Command::CreateBuffer {
        id,
        size,
        host_visible,
        bytes,
    })
}

/// `Bool Function(Handle, Pointer<Void>, Int, Int)`.
///
/// Dart's `Int` is C's `int`, 32 bits: taken as one, since the rest of the
/// register or stack slot it arrives in is whatever was there before.
#[no_mangle]
pub extern "C" fn InternalFlutterGpu_DeviceBuffer_Initialize(
    wrapper: sys::Dart_Handle,
    context: *mut c_void,
    storage_mode: c_int,
    size_in_bytes: c_int,
) -> bool {
    guard(false, || {
        let Some((host_visible, size)) =
            describes_a_buffer(i64::from(storage_mode), i64::from(size_in_bytes))
        else {
            return false;
        };
        // SAFETY: a Handle-parameter native, with the VM's pointer for the
        // context.
        unsafe { make(wrapper, context, host_visible, size, None) }
    })
}

/// `Bool Function(Handle, Pointer<Void>, Handle)`: a host-visible buffer
/// holding a copy of the bytes.
#[no_mangle]
pub extern "C" fn InternalFlutterGpu_DeviceBuffer_InitializeWithHostData(
    wrapper: sys::Dart_Handle,
    context: *mut c_void,
    byte_data: sys::Dart_Handle,
) -> bool {
    guard(false, || {
        // SAFETY: a Handle-parameter native; `byte_data` is a live handle.
        let Some(bytes) = (unsafe { args::bytes(byte_data) }) else {
            return false;
        };
        let Some((host_visible, size)) = i64::try_from(bytes.len())
            .ok()
            .and_then(|size| describes_a_buffer(HOST_VISIBLE, size))
        else {
            return false;
        };
        // SAFETY: as above, with the VM's pointer for the context.
        unsafe { make(wrapper, context, host_visible, size, Some(bytes)) }
    })
}

/// `Bool Function(Pointer<Void>, Handle, Int)`.
///
/// The engine writes into the buffer's mapped memory here and now. This
/// sends the bytes after whatever was sent before them, so a command buffer
/// submitted earlier reads what the buffer held when it was submitted, and
/// one submitted later reads these.
#[no_mangle]
pub extern "C" fn InternalFlutterGpu_DeviceBuffer_Overwrite(
    buffer: *mut c_void,
    source_byte_data: sys::Dart_Handle,
    destination_offset_in_bytes: c_int,
) -> bool {
    guard(false, || {
        // SAFETY: `buffer` is the VM's pointer for the receiver.
        let Some(buffer) = (unsafe { of(buffer) }) else {
            return false;
        };
        let (id, size, host_visible) = (buffer.id, buffer.size, buffer.host_visible);
        if !host_visible || super::has_failed(id) {
            return false;
        }
        // SAFETY: a Handle-parameter native; a live handle.
        let Some(bytes) = (unsafe { args::bytes(source_byte_data) }) else {
            return false;
        };
        let Some(offset) = inside(size, i64::from(destination_offset_in_bytes), bytes.len()) else {
            return false;
        };
        if bytes.is_empty() {
            return true;
        }
        // Known before it is sent, so nothing submitted after this reads
        // what it was not checked against. One not sent leaves the buffer
        // as it was, which is no longer what is known of it.
        buffer.wrote(offset, &bytes);
        let sent = super::send(Command::WriteBuffer { id, offset, bytes });
        if !sent {
            buffer.not_known_from(offset);
        }
        sent
    })
}

/// `Void Function(Pointer<Void>, Int, Int)`. Nothing: a write is sent whole
/// and is in the buffer when the device next reads it.
#[no_mangle]
pub extern "C" fn InternalFlutterGpu_DeviceBuffer_Flush(
    _buffer: *mut c_void,
    _offset_in_bytes: c_int,
    _size_in_bytes: c_int,
) {
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A buffer is host visible or device private, and from one byte to the
    /// limit: no other storage mode, and no size a 32-bit count wraps to.
    #[test]
    fn a_buffer_has_a_storage_mode_and_a_size_that_are_ones() {
        assert_eq!(describes_a_buffer(0, 16), Some((true, 16)));
        assert_eq!(describes_a_buffer(1, 16), Some((false, 16)));
        assert_eq!(describes_a_buffer(2, 16), None, "transient");
        assert_eq!(describes_a_buffer(-1, 16), None);
        assert_eq!(describes_a_buffer(0, 0), None);
        assert_eq!(describes_a_buffer(0, -16), None);
        let max = i64::try_from(MAX_BUFFER_BYTES).unwrap();
        assert_eq!(describes_a_buffer(0, max), Some((true, MAX_BUFFER_BYTES)));
        assert_eq!(describes_a_buffer(0, max + 1), None);
        assert_eq!(describes_a_buffer(0, i64::MAX), None);
    }

    /// A write is inside the buffer or it is not sent: its end is what is
    /// checked, without wrapping, and an offset below zero is no offset.
    #[test]
    fn a_write_lies_inside_its_buffer() {
        assert_eq!(inside(16, 0, 16), Some(0));
        assert_eq!(inside(16, 8, 8), Some(8));
        assert_eq!(inside(16, 16, 0), Some(16));
        assert_eq!(inside(16, 9, 8), None);
        assert_eq!(inside(16, 17, 0), None);
        assert_eq!(inside(16, -1, 1), None);
        assert_eq!(inside(16, i64::MAX, 1), None);
        assert_eq!(inside(u64::MAX, i64::MAX, usize::MAX), None);
    }

    /// The budget is taken by a buffer and given back when it goes, and one
    /// that does not fit takes nothing.
    #[test]
    fn the_budget_is_taken_and_given_back() {
        let before = crate::gpu::held_bytes();
        // Other tests may hold and release around this one: a limit that
        // only this one's bytes decide.
        let limit = before + 100;
        assert!(crate::gpu::hold(60, limit));
        assert!(!crate::gpu::hold(60, limit), "past the limit");
        assert!(crate::gpu::hold(40, limit));
        crate::gpu::release(60);
        crate::gpu::release(40);
        assert_eq!(crate::gpu::held_bytes(), before);
    }
}
