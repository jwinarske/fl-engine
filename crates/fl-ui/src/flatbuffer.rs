// Derived in part from Flutter's impeller/runtime_stage/runtime_stage.cc,
// Copyright 2013 The Flutter Authors. Used under the BSD-3-Clause license in
// LICENSES/LICENSE-flutter.

//! A flatbuffer, read without trusting it: what impellerc writes a
//! FragmentProgram's stages and a Flutter GPU shader bundle as. Both are
//! bytes an application supplies, so every offset is checked against the
//! buffer and a malformed one is `None`, never a read past the end.

/// A flatbuffer, read only through bounds-checked accessors.
#[derive(Clone, Copy)]
pub(crate) struct Buf<'a>(pub(crate) &'a [u8]);

impl<'a> Buf<'a> {
    pub(crate) fn slice(self, at: usize, len: usize) -> Option<&'a [u8]> {
        self.0.get(at..at.checked_add(len)?)
    }

    pub(crate) fn u16(self, at: usize) -> Option<u16> {
        Some(u16::from_le_bytes(self.slice(at, 2)?.try_into().ok()?))
    }

    pub(crate) fn u32(self, at: usize) -> Option<u32> {
        Some(u32::from_le_bytes(self.slice(at, 4)?.try_into().ok()?))
    }

    pub(crate) fn i32(self, at: usize) -> Option<i32> {
        Some(i32::from_le_bytes(self.slice(at, 4)?.try_into().ok()?))
    }

    pub(crate) fn u64(self, at: usize) -> Option<u64> {
        Some(u64::from_le_bytes(self.slice(at, 8)?.try_into().ok()?))
    }

    /// Follows the unsigned offset stored at `at`, which counts from `at`.
    pub(crate) fn follow(self, at: usize) -> Option<usize> {
        at.checked_add(self.u32(at)? as usize)
    }

    pub(crate) fn root(self) -> Option<Table<'a>> {
        self.table_at(self.follow(0)?)
    }

    /// The table at `at`, with its vtable checked to lie inside the buffer.
    pub(crate) fn table_at(self, at: usize) -> Option<Table<'a>> {
        // The vtable is at the table minus the signed offset stored there.
        let vtable = (at as i64).checked_sub(i64::from(self.i32(at)?))?;
        let vtable = usize::try_from(vtable).ok()?;
        let vtable_len = self.u16(vtable)? as usize;
        let table_len = self.u16(vtable.checked_add(2)?)? as usize;
        if vtable_len < 4 || !vtable_len.is_multiple_of(2) {
            return None;
        }
        self.slice(vtable, vtable_len)?;
        self.slice(at, table_len)?;
        Some(Table {
            buf: self,
            at,
            vtable,
            fields: (vtable_len - 4) / 2,
            len: table_len,
        })
    }
}

/// A table: each field's position comes from its vtable, and a field the
/// vtable leaves out (or gives 0) has its default.
#[derive(Clone, Copy)]
pub(crate) struct Table<'a> {
    buf: Buf<'a>,
    at: usize,
    vtable: usize,
    fields: usize,
    len: usize,
}

impl<'a> Table<'a> {
    /// Where field `i` is, or `Some(None)` when it is absent. `None` when
    /// the vtable puts it outside the table.
    pub(crate) fn field(self, i: usize, size: usize) -> Option<Option<usize>> {
        if i >= self.fields {
            return Some(None);
        }
        let offset = self.buf.u16(self.vtable + 4 + 2 * i)? as usize;
        if offset == 0 {
            return Some(None);
        }
        if offset.checked_add(size)? > self.len {
            return None;
        }
        Some(Some(self.at + offset))
    }

    /// A one-byte field: a `byte` enum, or a `bool`.
    pub(crate) fn u8(self, i: usize) -> Option<u8> {
        match self.field(i, 1)? {
            Some(at) => Some(*self.buf.slice(at, 1)?.first()?),
            None => Some(0),
        }
    }

    pub(crate) fn u32(self, i: usize) -> Option<u32> {
        match self.field(i, 4)? {
            Some(at) => self.buf.u32(at),
            None => Some(0),
        }
    }

    pub(crate) fn u64(self, i: usize) -> Option<u64> {
        match self.field(i, 8)? {
            Some(at) => self.buf.u64(at),
            None => Some(0),
        }
    }

    /// A vector's length and where its first element is.
    pub(crate) fn vector(self, i: usize, element: usize) -> Option<Option<(usize, usize)>> {
        let Some(at) = self.field(i, 4)? else {
            return Some(None);
        };
        let start = self.buf.follow(at)?;
        let len = self.buf.u32(start)? as usize;
        let first = start.checked_add(4)?;
        self.buf.slice(first, len.checked_mul(element)?)?;
        Some(Some((len, first)))
    }

    pub(crate) fn bytes(self, i: usize) -> Option<Option<&'a [u8]>> {
        match self.vector(i, 1)? {
            Some((len, first)) => Some(Some(self.buf.slice(first, len)?)),
            None => Some(None),
        }
    }

    pub(crate) fn string(self, i: usize) -> Option<Option<String>> {
        match self.bytes(i)? {
            // A string is a byte vector with a NUL after it.
            Some(b) => Some(Some(String::from_utf8(b.to_vec()).ok()?)),
            None => Some(None),
        }
    }

    pub(crate) fn table(self, i: usize) -> Option<Option<Table<'a>>> {
        match self.field(i, 4)? {
            Some(at) => Some(Some(self.buf.table_at(self.buf.follow(at)?)?)),
            None => Some(None),
        }
    }

    /// A vector of tables, each read when the iterator reaches it.
    pub(crate) fn tables(
        self,
        i: usize,
    ) -> Option<Option<impl Iterator<Item = Option<Table<'a>>> + 'a>> {
        let Some((len, first)) = self.vector(i, 4)? else {
            return Some(None);
        };
        let buf = self.buf;
        Some(Some((0..len).map(move |k| {
            let at = first + 4 * k;
            buf.table_at(buf.follow(at)?)
        })))
    }
}
