//! The largest index in each part of a buffer, kept as the buffer is
//! written: what an indexed draw is checked against on a device that does
//! not bound a draw's vertex reads itself (#132).
//!
//! Which vertices an indexed draw reads is in its index data. Where the
//! device has `VK_EXT_pipeline_robustness` emblema bounds those reads, and
//! none of this is kept. Where it has not, an index past the vertex buffer
//! is a read out of bounds in the driver, so the largest index a draw can
//! read is known here before the draw is sent, or the draw is not sent.
//!
//! A buffer is not told what it holds, so every write is read both ways,
//! as 16-bit and as 32-bit indices, and the largest of each is kept for the
//! part written. A draw that reads exactly what one write wrote, which is
//! how a mesh is uploaded, is checked exactly. One that reads part of a
//! write is checked against the largest of the 1 KiB pieces it touches,
//! which may be an index beside its own; and what is left of a write that
//! another wrote over part of keeps the largest it had. Such a draw may be
//! refused where it need not have been, and is never drawn where it must
//! not be.

use std::collections::BTreeMap;

/// A write is kept in pieces no longer than this, each ending where a
/// multiple of it lies in the buffer, so that a draw reading part of a long
/// write is checked against little it does not read.
const PIECE: u64 = 1024;

/// A buffer keeps a part for each this many bytes at most, and sixteen
/// more: past that, parts beside one another are made one.
const BYTES_A_PART: u64 = 64;

/// A part of a buffer that was written, and the largest index in it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Part {
    end: u64,
    /// As 16-bit indices, each at a multiple of two bytes in the buffer.
    short: u16,
    /// As 32-bit indices, each at a multiple of four.
    wide: u32,
    /// Some of it was never written, or is the device's: parts joined
    /// across bytes that no part had. It holds no index that is known.
    holed: bool,
}

/// What a buffer's bytes hold, read as indices, by where each part begins.
/// Parts do not overlap. Bytes in no part hold nothing known.
#[derive(Debug)]
pub(super) struct Indices {
    parts: BTreeMap<u64, Part>,
    /// The most parts kept, which the buffer's size sets.
    most: usize,
}

impl Indices {
    /// Nothing known, of a buffer of `size` bytes.
    pub(super) fn new(size: u64) -> Self {
        Self {
            parts: BTreeMap::new(),
            most: usize::try_from(size / BYTES_A_PART + 16).unwrap_or(usize::MAX),
        }
    }

    /// `bytes` were written at `offset`.
    pub(super) fn wrote(&mut self, offset: u64, bytes: &[u8]) {
        let end = offset + bytes.len() as u64;
        self.forget(offset, end - offset);
        let mut from = offset;
        while from < end {
            let to = end.min((from / PIECE + 1) * PIECE);
            let piece = &bytes[(from - offset) as usize..(to - offset) as usize];
            self.parts.insert(
                from,
                Part {
                    end: to,
                    short: largest(piece, from, to, 2, |word| {
                        u32::from(u16::from_le_bytes([word[0], word[1]]))
                    }) as u16,
                    wide: largest(piece, from, to, 4, |word| {
                        u32::from_le_bytes([word[0], word[1], word[2], word[3]])
                    }),
                    holed: false,
                },
            );
            from = to;
        }
        self.hold();
    }

    /// Holds the parts to the most there may be.
    fn hold(&mut self) {
        while self.parts.len() > self.most {
            self.halve();
        }
    }

    /// `length` bytes from `offset` hold nothing known from here: the
    /// device writes them, or a write of them was not sent.
    pub(super) fn forget(&mut self, offset: u64, length: u64) {
        let end = offset + length;
        if length == 0 {
            return;
        }
        // The part that begins before the range and reaches into it keeps
        // what lies before; one that reaches past the range keeps what
        // lies after. Each keeps its largest, which is no less than the
        // largest of what is left of it.
        let before = self
            .parts
            .range(..offset)
            .next_back()
            .map(|(start, part)| (*start, *part))
            .filter(|(_, part)| part.end > offset);
        if let Some((start, part)) = before {
            self.parts.insert(
                start,
                Part {
                    end: offset,
                    ..part
                },
            );
            if part.end > end {
                self.parts.insert(end, part);
            }
        }
        let inside: Vec<(u64, Part)> = self
            .parts
            .range(offset..end)
            .map(|(start, part)| (*start, *part))
            .collect();
        for (start, part) in inside {
            self.parts.remove(&start);
            if part.end > end {
                self.parts.insert(end, part);
            }
        }
        // What is left of one part on either side is two.
        self.hold();
    }

    /// The largest index in `length` bytes from `offset`, read as 32-bit
    /// indices if `wide` and as 16-bit ones otherwise, or no less than it.
    /// `None` if any of those bytes hold nothing known.
    pub(super) fn largest(&self, offset: u64, length: u64, wide: bool) -> Option<u32> {
        let end = offset.checked_add(length)?;
        let mut reached = offset;
        let mut largest = 0;
        let first = self
            .parts
            .range(..=offset)
            .next_back()
            .map(|(start, _)| *start)
            .unwrap_or(offset);
        for (start, part) in self.parts.range(first..end) {
            if part.end <= reached {
                continue;
            }
            if *start > reached || part.holed {
                return None;
            }
            largest = largest.max(if wide {
                part.wide
            } else {
                u32::from(part.short)
            });
            reached = part.end;
        }
        (reached >= end).then_some(largest)
    }

    /// Makes one part of each two beside one another, so there are half as
    /// many. Two with bytes between them that no part has are made one
    /// that holds nothing known, as those bytes do.
    fn halve(&mut self) {
        let parts = std::mem::take(&mut self.parts);
        let mut parts = parts.into_iter();
        while let Some((start, first)) = parts.next() {
            let joined = match parts.next() {
                Some((next, second)) => Part {
                    end: second.end,
                    short: first.short.max(second.short),
                    wide: first.wide.max(second.wide),
                    holed: first.holed || second.holed || next != first.end,
                },
                None => first,
            };
            self.parts.insert(start, joined);
        }
    }

    #[cfg(test)]
    fn len(&self) -> usize {
        self.parts.len()
    }
}

/// The largest of the `width`-byte words of `piece`, which lies at `from`
/// to `to` in its buffer: every index a draw could read of it, since an
/// index lies at a multiple of its width. A piece that begins or ends
/// inside a word holds part of an index whose other part is not here, so
/// it is said to hold the largest there is.
fn largest(piece: &[u8], from: u64, to: u64, width: u64, word: impl Fn(&[u8]) -> u32) -> u32 {
    if !from.is_multiple_of(width) || !to.is_multiple_of(width) {
        return u32::MAX;
    }
    piece
        .chunks_exact(width as usize)
        .map(word)
        .max()
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    const SIZE: u64 = 1024;

    fn shorts(indices: &[u16]) -> Vec<u8> {
        indices.iter().flat_map(|i| i.to_le_bytes()).collect()
    }

    fn wides(indices: &[u32]) -> Vec<u8> {
        indices.iter().flat_map(|i| i.to_le_bytes()).collect()
    }

    /// What one write wrote is known exactly, read either way; what no
    /// write wrote is not known, nor a range that reaches into it.
    #[test]
    fn a_write_s_largest_index_is_known() {
        let mut indices = Indices::new(SIZE);
        assert_eq!(indices.largest(0, 4, false), None, "nothing written");
        indices.wrote(64, &shorts(&[3, 7, 5, 0xffff, 2, 1]));
        assert_eq!(indices.largest(64, 12, false), Some(0xffff));
        // The restart value is an index: no pipeline here restarts.
        indices.wrote(64, &shorts(&[3, 7, 5, 4, 2, 1]));
        assert_eq!(indices.largest(64, 12, false), Some(7));
        assert_eq!(indices.largest(64, 12, true), Some(0x0007_0003));
        assert_eq!(indices.largest(62, 14, false), None, "before it");
        assert_eq!(indices.largest(64, 14, false), None, "past it");
        assert_eq!(indices.largest(u64::MAX, 2, false), None);

        indices.wrote(128, &wides(&[70_000, 9]));
        assert_eq!(indices.largest(128, 8, true), Some(70_000));
        assert_eq!(indices.largest(64, 72, true), None, "a gap between");
    }

    /// Writes beside one another are read across; a write over part of
    /// another leaves the rest as it was known, which is no less than it
    /// holds.
    #[test]
    fn writes_beside_and_over_one_another() {
        let mut indices = Indices::new(SIZE);
        indices.wrote(0, &shorts(&[1, 2, 3, 4]));
        indices.wrote(8, &shorts(&[9, 8]));
        assert_eq!(indices.largest(0, 12, false), Some(9));
        assert_eq!(indices.largest(0, 8, false), Some(4));
        // Over the middle: what is left on either side keeps the old
        // largest, 4, though the left now holds 1 and 2 alone.
        indices.wrote(4, &shorts(&[0, 0]));
        assert_eq!(indices.largest(4, 4, false), Some(0));
        assert_eq!(indices.largest(0, 4, false), Some(4));
        assert_eq!(indices.largest(0, 12, false), Some(9));
        // Over all of it and more.
        indices.wrote(0, &shorts(&[5; 8]));
        assert_eq!(indices.largest(0, 16, false), Some(5));
        assert_eq!(indices.len(), 1);
        // Over the start of one, and the end of one.
        indices.wrote(0, &shorts(&[6]));
        indices.wrote(14, &shorts(&[7]));
        assert_eq!(indices.largest(2, 12, false), Some(5));
        assert_eq!(indices.largest(0, 16, false), Some(7));
        assert_eq!(indices.len(), 3);
    }

    /// What the device writes is not known, and the rest still is.
    #[test]
    fn what_the_device_writes_is_not_known() {
        let mut indices = Indices::new(SIZE);
        indices.wrote(0, &shorts(&[1; 32]));
        indices.forget(16, 8);
        assert_eq!(indices.largest(0, 16, false), Some(1));
        assert_eq!(indices.largest(24, 40, false), Some(1));
        assert_eq!(indices.largest(0, 18, false), None);
        assert_eq!(indices.largest(22, 4, false), None);
        indices.forget(0, 1024);
        assert_eq!(indices.largest(0, 2, false), None);
        assert_eq!(indices.len(), 0);
        indices.forget(0, 0);
    }

    /// A write that begins or ends inside an index holds part of one whose
    /// other part it has not got: that part of the buffer is read as the
    /// largest index there is.
    #[test]
    fn a_write_inside_an_index_is_the_largest() {
        let mut indices = Indices::new(SIZE);
        indices.wrote(1, &[0; 4]);
        assert_eq!(indices.largest(2, 2, false), Some(0xffff));
        // Whole 16-bit indices that are half a 32-bit one.
        let mut indices = Indices::new(SIZE);
        indices.wrote(0, &shorts(&[1, 2, 3]));
        assert_eq!(indices.largest(0, 6, false), Some(3));
        assert_eq!(indices.largest(0, 4, true), Some(u32::MAX));
    }

    /// A long write is kept in pieces, so a draw of part of it is checked
    /// against the pieces it reads and not the whole.
    #[test]
    fn a_long_write_is_kept_in_pieces() {
        let mut indices = Indices::new(1 << 20);
        let mut long = vec![10u16; 6000];
        long[5999] = 60_000;
        long[100] = 20;
        indices.wrote(4096 - 200, &shorts(&long));
        assert_eq!(indices.largest(4096 - 200, 12_000, false), Some(60_000));
        assert_eq!(indices.largest(4096 - 200, 200, false), Some(10));
        // The second piece, whole and in part: index 100 is its first.
        assert_eq!(indices.largest(4096, 1024, false), Some(20));
        assert_eq!(indices.largest(4096 + 512, 16, false), Some(20));
        assert_eq!(indices.largest(4096 + 1024, 8192, false), Some(10));
        assert_eq!(indices.len(), 13);
    }

    /// Many small writes are held to a number of parts the buffer's size
    /// sets, by joining them: what is known is then no less than before.
    #[test]
    fn the_parts_kept_are_held_to_the_buffer_s_size() {
        let mut indices = Indices::new(SIZE);
        let size = SIZE;
        for at in 0..256u64 {
            indices.wrote(at * 2, &shorts(&[at as u16]));
            assert!(indices.len() <= (size / BYTES_A_PART + 16) as usize);
        }
        assert_eq!(indices.largest(0, 512, false), Some(255));
        assert!(
            indices.largest(0, 2, false).unwrap() < 255,
            "joined, not all"
        );
        // Apart, with nothing known between: joined, they may be anything.
        let mut apart = Indices::new(SIZE);
        for at in 0..64u64 {
            apart.wrote(at * 16, &shorts(&[1]));
        }
        assert!(apart.len() <= (size / BYTES_A_PART + 16) as usize);
        assert_eq!(apart.largest(0, 2, false), None);
        // Written over, it is known again.
        apart.forget(32, size - 32);
        apart.wrote(0, &shorts(&[1; 16]));
        assert_eq!(apart.largest(0, 32, false), Some(1));
    }

    /// Whatever is written and forgotten, in whatever order, what is said
    /// of a range is no less than the largest index the bytes hold, read
    /// either way, and nothing is said of a range with bytes never written.
    #[test]
    fn what_is_known_is_never_less_than_what_is_held() {
        const SIZE: u64 = 6000;
        let mut indices = Indices::new(SIZE);
        // A generator of the same numbers each run.
        let mut seed = 0x2545_f491_4f6c_dd1du64;
        let mut next = |below: u64| {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed % below
        };
        let mut held: Vec<Option<u8>> = vec![None; SIZE as usize];
        for round in 0..4000 {
            let offset = next(SIZE);
            let length = 1 + next((SIZE - offset).min(if round % 7 == 0 { 3000 } else { 40 }));
            if round % 5 == 4 {
                indices.forget(offset, length);
                held[offset as usize..(offset + length) as usize].fill(None);
            } else {
                // Small indices mostly, so that a largest that is too low
                // would show.
                let bytes: Vec<u8> = (0..length)
                    .map(|_| if next(4) == 0 { next(256) as u8 } else { 0 })
                    .collect();
                indices.wrote(offset, &bytes);
                for (at, byte) in bytes.iter().enumerate() {
                    held[offset as usize + at] = Some(*byte);
                }
            }
            for width in [2u64, 4] {
                let from = next(SIZE / width) * width;
                let count = 1 + next(((SIZE - from) / width).clamp(1, 600));
                let to = (from + count * width).min(SIZE / width * width);
                let read = &held[from as usize..to as usize];
                let truly = read.iter().copied().collect::<Option<Vec<u8>>>().map(|b| {
                    b.chunks_exact(width as usize)
                        .map(|w| w.iter().rev().fold(0u32, |all, b| all << 8 | u32::from(*b)))
                        .max()
                        .unwrap_or(0)
                });
                let said = indices.largest(from, to - from, width == 4);
                match (said, truly) {
                    (Some(said), Some(truly)) => assert!(said >= truly, "round {round}"),
                    (Some(_), None) => panic!("round {round}: known of bytes never written"),
                    (None, _) => {}
                }
            }
            assert!(indices.len() <= (SIZE / BYTES_A_PART + 16) as usize);
        }
    }
}
