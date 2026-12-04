//! A flatbuffer written front to back and read with every offset bounds
//! checked: the tables impellerc's IPLR and shader bundle formats are made
//! of, enough of the format for those two schemas and no more.

pub(crate) enum F {
    U8(u8),
    U32(u32),
    U64(u64),
    Str(String),
    Bytes(Vec<u8>),
    Table(T),
    Tables(Vec<T>),
}

/// A table's fields, by index; defaults are left out by whoever makes it.
pub(crate) struct T(pub(crate) Vec<(u16, F)>);

fn pad_to(b: &mut Vec<u8>, align: usize) {
    while !b.len().is_multiple_of(align) {
        b.push(0);
    }
}

/// Points the offset at `slot` forward to `target`.
fn patch(b: &mut [u8], slot: usize, target: usize) {
    b[slot..slot + 4].copy_from_slice(&((target - slot) as u32).to_le_bytes());
}

/// Writes `t`'s vtable, then the table, then what it refers to, and
/// returns where the table starts.
pub(crate) fn write_table(b: &mut Vec<u8>, t: &T) -> usize {
    // 8-byte fields first, so each is aligned in an 8-aligned table.
    let mut fields: Vec<&(u16, F)> = t.0.iter().collect();
    fields.sort_by_key(|(_, f)| !matches!(f, F::U64(_)));
    let mut offsets = Vec::with_capacity(fields.len());
    let mut size = 4usize; // the vtable offset
    for (_, f) in &fields {
        let width = match f {
            F::U8(_) => 1,
            F::U64(_) => 8,
            _ => 4,
        };
        size = size.next_multiple_of(width);
        offsets.push(size);
        size += width;
    }
    let slots = t.0.iter().map(|(i, _)| *i as usize + 1).max().unwrap_or(0);
    pad_to(b, 2);
    let vtable = b.len();
    b.extend_from_slice(&((4 + 2 * slots) as u16).to_le_bytes());
    b.extend_from_slice(&(size as u16).to_le_bytes());
    let mut entries = vec![0u16; slots];
    for ((i, _), off) in fields.iter().zip(&offsets) {
        entries[*i as usize] = *off as u16;
    }
    for e in entries {
        b.extend_from_slice(&e.to_le_bytes());
    }
    pad_to(b, 8);
    let table = b.len();
    b.resize(table + size, 0);
    b[table..table + 4].copy_from_slice(&((table - vtable) as i32).to_le_bytes());
    let mut refs = Vec::new();
    for ((_, f), off) in fields.iter().zip(&offsets) {
        let at = table + off;
        match f {
            F::U8(v) => b[at] = *v,
            F::U32(v) => b[at..at + 4].copy_from_slice(&v.to_le_bytes()),
            F::U64(v) => b[at..at + 8].copy_from_slice(&v.to_le_bytes()),
            other => refs.push((at, other)),
        }
    }
    for (slot, f) in refs {
        let target = match f {
            F::Str(s) => {
                pad_to(b, 4);
                let at = b.len();
                b.extend_from_slice(&(s.len() as u32).to_le_bytes());
                b.extend_from_slice(s.as_bytes());
                b.push(0);
                at
            }
            F::Bytes(v) => {
                pad_to(b, 4);
                let at = b.len();
                b.extend_from_slice(&(v.len() as u32).to_le_bytes());
                b.extend_from_slice(v);
                at
            }
            F::Table(t) => write_table(b, t),
            F::Tables(ts) => {
                pad_to(b, 4);
                let at = b.len();
                b.extend_from_slice(&(ts.len() as u32).to_le_bytes());
                let base = b.len();
                b.resize(base + 4 * ts.len(), 0);
                for (k, t) in ts.iter().enumerate() {
                    let child = write_table(b, t);
                    patch(b, base + 4 * k, child);
                }
                at
            }
            F::U8(_) | F::U32(_) | F::U64(_) => continue,
        };
        patch(b, slot, target);
    }
    table
}

fn u16_at(b: &[u8], at: usize) -> Option<u16> {
    Some(u16::from_le_bytes(b.get(at..at + 2)?.try_into().ok()?))
}
pub(crate) fn u32_at(b: &[u8], at: usize) -> Option<u32> {
    Some(u32::from_le_bytes(b.get(at..at + 4)?.try_into().ok()?))
}
fn u64_at(b: &[u8], at: usize) -> Option<u64> {
    Some(u64::from_le_bytes(b.get(at..at + 8)?.try_into().ok()?))
}

/// A table in a buffer, every read bounds checked.
#[derive(Clone, Copy)]
pub(crate) struct Table<'a> {
    pub(crate) buf: &'a [u8],
    pub(crate) pos: usize,
}

impl<'a> Table<'a> {
    fn field(&self, i: usize) -> Option<usize> {
        let soffset = u32_at(self.buf, self.pos)? as i32;
        let vtable = usize::try_from(self.pos as i64 - i64::from(soffset)).ok()?;
        let slot = 4 + 2 * i;
        if slot >= usize::from(u16_at(self.buf, vtable)?) {
            return None;
        }
        match u16_at(self.buf, vtable + slot)? {
            0 => None,
            off => Some(self.pos + usize::from(off)),
        }
    }
    pub(crate) fn u8(&self, i: usize) -> u8 {
        self.field(i)
            .and_then(|p| self.buf.get(p).copied())
            .unwrap_or(0)
    }
    pub(crate) fn u32(&self, i: usize) -> u32 {
        self.field(i).and_then(|p| u32_at(self.buf, p)).unwrap_or(0)
    }
    pub(crate) fn u64(&self, i: usize) -> u64 {
        self.field(i).and_then(|p| u64_at(self.buf, p)).unwrap_or(0)
    }
    fn indirect(&self, i: usize) -> Option<usize> {
        let p = self.field(i)?;
        p.checked_add(u32_at(self.buf, p)? as usize)
    }
    pub(crate) fn table(&self, i: usize) -> Option<Table<'a>> {
        Some(Table {
            buf: self.buf,
            pos: self.indirect(i)?,
        })
    }
    pub(crate) fn bytes(&self, i: usize) -> Option<&'a [u8]> {
        let p = self.indirect(i)?;
        let n = u32_at(self.buf, p)? as usize;
        self.buf.get(p + 4..p + 4 + n)
    }
    pub(crate) fn string(&self, i: usize) -> String {
        self.bytes(i)
            .map(|b| String::from_utf8_lossy(b).into_owned())
            .unwrap_or_default()
    }
    pub(crate) fn tables(&self, i: usize) -> Vec<Table<'a>> {
        let Some(p) = self.indirect(i) else {
            return Vec::new();
        };
        // No more entries than the buffer has room for: a forged count is
        // not looped over.
        let room = self.buf.len().saturating_sub(p + 4) / 4;
        let n = (u32_at(self.buf, p).unwrap_or(0) as usize).min(room);
        (0..n)
            .filter_map(|k| {
                let e = p + 4 + 4 * k;
                Some(Table {
                    buf: self.buf,
                    pos: e.checked_add(u32_at(self.buf, e)? as usize)?,
                })
            })
            .collect()
    }
}
