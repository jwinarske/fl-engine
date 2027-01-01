//! What an app's frames needed of the device's memory, kept in a file
//! between runs.
//!
//! What an app needs is not known before it has drawn: on a Pi 5 at
//! 1280x1440, `text_churn`, with no layers, allocated 86 MiB at the most,
//! twelve of its target's frames, and `counter` after a hover 114, sixteen.
//! So the most a run allocated at once is kept here, and the next run of
//! that app at that size knows it from the start: one that needed much has
//! the pass's buffers made before a frame needs them
//! (`Device::make_pass_buffers`). So has one whose frames clipped, which is
//! kept beside the figure: the stencil buffer is made by the first frame
//! that clips, and on a Pi 5 at 1280x1440 that frame, the `counter`'s
//! first hover, took 8.8 ms to hand to the GPU where it takes under 3.
//!
//! And whether its images were drawn without their mip chains being read,
//! as an app that draws them at FilterQuality.low does: the next run
//! uploads them with none, a quarter less of the device's memory for each
//! (`GpuImages::chains_on_demand`). The first run cannot know, and uploads
//! each with its chain, as the framework's default quality reads it.
//!
//! And how many memory blocks it used at once, which the next run has made
//! after its first frames (`Record::blocks_to_hold`): a block is otherwise taken
//! from the driver in the frame that first needs it. Unlike the need, this
//! comes down again, by one of each kind a run to one more than was used, so
//! a run that loaded much does not have every later one hold as much, and
//! one closed early does not take it all back.
//!
//! A build from before the fifth field, the sixth or the last two, takes a line that
//! has it for no line, and writes the file without it: going back to one
//! starts again.
//!
//! The figure sized the device's block once, and does not: a block of what
//! an app needed held up to as much again unused, of each kind of memory
//! (`memory_blocks`).
//!
//! The file is lines of text, one for an app at a size, and is kept as the
//! pipelines' is: read only if it is a regular file no larger than such a
//! file could be, a line taken only if every field of it reads, written
//! beside itself and renamed. A line's need and its clip are only ever
//! raised, so a run that needed less does not make the next one short; how
//! its images were drawn is as the last run to say found it. Removing the file starts
//! again.

use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::time::UNIX_EPOCH;

use emblema::{Context, HeldBlocks};

/// The lines kept: the apps a machine runs at the sizes it runs them, the
/// oldest dropped past this.
const LINES: usize = 64;
/// The longest the file could be, and the most of it read.
const LIMIT: usize = LINES * 96;

/// The most blocks held for an app, of both kinds together and whatever its
/// line says: at 16 MiB a block, 256 MiB. Together, as on a driver with one
/// kind of memory a host block is that size too. The file may be damaged or of another device,
/// and what is held is memory taken whether the app comes to need it or not.
const MOST_BLOCKS: u32 = 16;

/// Where a user's record is kept: `fl-engine/memory` beside the pipelines
/// ([`crate::compiled::default_path`]).
pub fn default_path() -> Option<PathBuf> {
    Some(crate::compiled::default_path()?.with_file_name("memory"))
}

/// Which app a line is of: its file's path, length and time of writing, so
/// that an app built again starts again. A number, there being nothing in a
/// path that could not be in a line.
pub fn key(app: &Path) -> u64 {
    let path = fs::canonicalize(app).unwrap_or_else(|_| app.to_owned());
    let (len, written) = fs::metadata(&path).map_or((0, 0), |m| {
        let written = m
            .modified()
            .ok()
            .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
            .map_or(0, |d| d.as_nanos() as u64);
        (m.len(), written)
    });
    let mut hash = FNV_BASIS;
    fnv(&mut hash, path.as_os_str().as_encoded_bytes());
    fnv(&mut hash, &len.to_le_bytes());
    fnv(&mut hash, &written.to_le_bytes());
    hash
}

/// `key` for a run whose canvases draw at `samples`. What a frame needs
/// is by its samples, the multisample buffer being the target's size that
/// many times, so another count is another line; the default is the key as
/// it was, and the lines kept before it stay.
pub(crate) fn key_at_samples(key: u64, samples: u32) -> u64 {
    if samples == crate::CANVAS_SAMPLES {
        return key;
    }
    let mut hash = key;
    fnv(&mut hash, b"samples");
    fnv(&mut hash, &samples.to_le_bytes());
    hash
}

// FNV-1a: the same number for the same app on every run, which the
// standard library's hasher does not promise.
const FNV_BASIS: u64 = 0xcbf2_9ce4_8422_2325;

fn fnv(hash: &mut u64, bytes: &[u8]) {
    for b in bytes {
        *hash ^= u64::from(*b);
        *hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
}

/// A file and the app whose line in it is this run's.
#[derive(Debug, Clone)]
pub struct Kept {
    pub path: PathBuf,
    pub key: u64,
}

/// One line: an app at a size, the most it allocated at once, in bytes,
/// and whether a frame of it clipped to more than a rectangle, which is
/// what needs the stencil buffer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Line {
    key: u64,
    width: u32,
    height: u32,
    need: u64,
    clipped: bool,
    /// Whether its images were drawn without their mip chains being read,
    /// so that the next run uploads them with none
    /// (`GpuImages::chains_on_demand`).
    plain_images: bool,
    /// The memory blocks of each kind it had at once.
    blocks: HeldBlocks,
}

impl Line {
    fn parse(text: &str) -> Option<Line> {
        let mut fields = text.split(' ');
        let line = Line {
            key: u64::from_str_radix(fields.next()?, 16).ok()?,
            width: fields.next()?.parse().ok()?,
            height: fields.next()?.parse().ok()?,
            need: fields.next()?.parse().ok()?,
            // Not in a line written before it was kept: not clipped.
            clipped: match fields.next() {
                None => false,
                Some("0") => false,
                Some("1") => true,
                Some(_) => return None,
            },
            // Nor this one.
            plain_images: match fields.next() {
                None => false,
                Some("0") => false,
                Some("1") => true,
                Some(_) => return None,
            },
            // Nor these, which are written together.
            blocks: match fields.next() {
                None => HeldBlocks::default(),
                Some(device) => at_most(HeldBlocks {
                    device: device.parse().ok()?,
                    host: fields.next()?.parse().ok()?,
                }),
            },
        };
        fields.next().is_none().then_some(line)
    }

    fn is_of(&self, other: &Line) -> bool {
        (self.key, self.width, self.height) == (other.key, other.width, other.height)
    }
}

fn read(path: &Path) -> Vec<Line> {
    let text = (|| {
        let file = fs::File::open(path).ok()?;
        let meta = file.metadata().ok()?;
        if !meta.is_file() || meta.len() > LIMIT as u64 {
            return None;
        }
        let mut text = String::new();
        file.take(LIMIT as u64).read_to_string(&mut text).ok()?;
        Some(text)
    })();
    text.map_or_else(Vec::new, |t| {
        t.lines().filter_map(Line::parse).take(LINES).collect()
    })
}

/// What a device allocated at the most, as one number: the device's own
/// memory, and the host's up to a host block of it, which on a driver with
/// one kind of memory is in the same blocks.
pub(crate) fn need(ctx: &Context, host_block: u64) -> u64 {
    ctx.memory_peak().map_or(0, |peak| {
        peak.device.saturating_add(peak.host.min(host_block))
    })
}

/// `blocks`, held to [`MOST_BLOCKS`] in all, the device's first.
fn at_most(blocks: HeldBlocks) -> HeldBlocks {
    let device = blocks.device.min(MOST_BLOCKS);
    HeldBlocks {
        device,
        host: blocks.host.min(MOST_BLOCKS - device),
    }
}

/// The more of each kind, held to [`MOST_BLOCKS`].
fn more(a: HeldBlocks, b: HeldBlocks) -> HeldBlocks {
    at_most(HeldBlocks {
        device: a.device.max(b.device),
        host: a.host.max(b.host),
    })
}

/// The most blocks of each kind this run has had something in at once: the
/// one place that is asked. Those held and never used are not among them,
/// so a run that needed fewer is seen to.
pub(crate) fn blocks(ctx: &Context) -> HeldBlocks {
    at_most(ctx.memory_blocks_used_peak().unwrap_or_default())
}

/// A run's line: what the file had for it at the start, and where it goes.
pub(crate) struct Record {
    path: PathBuf,
    line: Line,
    /// The blocks the file said at the start.
    had: HeldBlocks,
    /// Whether the line's blocks are not what was last written.
    blocks_changed: bool,
}

impl Record {
    /// The line of `kept`'s app at this size, 0 for its need if the file
    /// has none.
    pub(crate) fn load(kept: Kept, width: u32, height: u32) -> Record {
        let mut line = Line {
            key: kept.key,
            width,
            height,
            need: 0,
            clipped: false,
            plain_images: false,
            blocks: HeldBlocks::default(),
        };
        if let Some(had) = read(&kept.path).iter().find(|l| l.is_of(&line)) {
            line.need = had.need;
            line.clipped = had.clipped;
            line.plain_images = had.plain_images;
            line.blocks = had.blocks;
        }
        Record {
            path: kept.path,
            had: line.blocks,
            blocks_changed: false,
            line,
        }
    }

    /// What a run before needed, if one is kept.
    pub(crate) fn remembered(&self) -> Option<u64> {
        (self.line.need > 0).then_some(self.line.need)
    }

    /// Whether a frame of a run before clipped, if one is kept.
    pub(crate) fn clipped(&self) -> bool {
        self.line.clipped
    }

    /// Whether a run before found this app's images drawn without their
    /// mip chains being read, if one is kept.
    pub(crate) fn plain_images(&self) -> bool {
        self.line.plain_images
    }

    /// The blocks to have made early in the run: what the file said, none
    /// without a line.
    pub(crate) fn blocks_to_hold(&self) -> HeldBlocks {
        self.had
    }

    /// Whether this run has had more blocks at once than the line says.
    pub(crate) fn more_blocks(&self, found: HeldBlocks) -> bool {
        more(self.line.blocks, found) != self.line.blocks
    }

    /// Takes what this run has `found` into the line, for the next
    /// [`Self::save`]. While it goes on that only raises the line. Once it
    /// is `done` the line is what it found if that is more, and one fewer of
    /// a kind than the run before said if that is still more than it found.
    /// So one more than is used may stay: the same app uses one more in some
    /// runs than in others, as its images fall into blocks, and a line that
    /// followed it down would have the next run take one in a frame.
    pub(crate) fn note_blocks(&mut self, found: HeldBlocks, done: bool) {
        let found = at_most(found);
        let blocks = if done {
            let line = |had: u32, found: u32| {
                let fewer = had.saturating_sub(1);
                if fewer > found {
                    fewer
                } else {
                    had.max(found)
                }
            };
            at_most(HeldBlocks {
                device: line(self.had.device, found.device),
                host: line(self.had.host, found.host),
            })
        } else {
            more(found, self.line.blocks)
        };
        self.blocks_changed |= blocks != self.line.blocks;
        self.line.blocks = blocks;
    }

    /// Whether this run has needed more than the file says, or has clipped
    /// where the file says it did not, or has found its images drawn
    /// otherwise than the file says: `plain_images` is what it found, if
    /// its draws have said (`GpuImages::chains_learned`).
    pub(crate) fn stale(&self, need: u64, clipped: bool, plain_images: Option<bool>) -> bool {
        need > self.line.need
            || self.blocks_changed
            || (clipped && !self.line.clipped)
            || plain_images.is_some_and(|plain| plain != self.line.plain_images)
    }

    /// Raises the line to `need`, and to `clipped`, sets it to
    /// `plain_images` where that is known, the one thing of a line a run
    /// may take back, and writes the file, this line first and
    /// the others as they were read now, not at the start: another app's
    /// run may have written since. A file that cannot be written is tried
    /// again when more is needed.
    pub(crate) fn save(&mut self, need: u64, clipped: bool, plain_images: Option<bool>) {
        if !self.stale(need, clipped, plain_images) {
            return;
        }
        self.blocks_changed = false;
        self.line.need = self.line.need.max(need);
        self.line.clipped |= clipped;
        self.line.plain_images = plain_images.unwrap_or(self.line.plain_images);
        let mut lines = vec![self.line];
        lines.extend(
            read(&self.path)
                .into_iter()
                .filter(|l| !l.is_of(&self.line)),
        );
        lines.truncate(LINES);
        let text: String = lines
            .iter()
            .map(|l| {
                format!(
                    "{:016x} {} {} {} {} {} {} {}\n",
                    l.key,
                    l.width,
                    l.height,
                    l.need,
                    u8::from(l.clipped),
                    u8::from(l.plain_images),
                    l.blocks.device,
                    l.blocks.host
                )
            })
            .collect();
        let _ = crate::compiled::write(&self.path, text.as_bytes(), LIMIT);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn file(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("fl-raster-memory-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join(name);
        let _ = fs::remove_file(&path);
        path
    }

    #[test]
    fn a_count_besides_the_default_is_another_line() {
        let key = 0x0123_4567_89ab_cdef;
        assert_eq!(key_at_samples(key, crate::CANVAS_SAMPLES), key);
        let others: Vec<u64> = [1, 2, 8, 16]
            .into_iter()
            .map(|n| key_at_samples(key, n))
            .collect();
        for (i, k) in others.iter().enumerate() {
            assert_ne!(*k, key);
            assert!(!others[i + 1..].contains(k));
        }
    }

    fn kept(path: &Path, key: u64) -> Kept {
        Kept {
            path: path.to_owned(),
            key,
        }
    }

    #[test]
    fn a_need_is_kept_for_its_app_at_its_size_and_only_raised() {
        let path = file("raised");
        let mut a = Record::load(kept(&path, 1), 1280, 720);
        assert_eq!(a.remembered(), None);
        a.save(40 << 20, false, None);
        assert_eq!(
            Record::load(kept(&path, 1), 1280, 720).remembered(),
            Some(40 << 20)
        );
        // Another size, another app: lines of their own.
        assert_eq!(Record::load(kept(&path, 1), 1920, 1080).remembered(), None);
        assert_eq!(Record::load(kept(&path, 2), 1280, 720).remembered(), None);
        // A run that needed less leaves it; one that needed more raises it.
        let mut again = Record::load(kept(&path, 1), 1280, 720);
        assert!(!again.stale(30 << 20, false, None));
        again.save(30 << 20, false, None);
        assert_eq!(
            Record::load(kept(&path, 1), 1280, 720).remembered(),
            Some(40 << 20)
        );
        again.save(50 << 20, false, None);
        assert_eq!(
            Record::load(kept(&path, 1), 1280, 720).remembered(),
            Some(50 << 20)
        );
    }

    #[test]
    fn how_images_were_drawn_is_kept_and_may_be_taken_back() {
        let path = file("plain");
        let mut a = Record::load(kept(&path, 1), 1280, 720);
        assert!(!a.plain_images());
        // Nothing known is no news, and leaves what is kept.
        assert!(!a.stale(0, false, None));
        assert!(!a.stale(0, false, Some(false)));
        assert!(a.stale(0, false, Some(true)));
        a.save(40 << 20, false, Some(true));
        let mut b = Record::load(kept(&path, 1), 1280, 720);
        assert!(b.plain_images());
        b.save(50 << 20, true, None);
        let mut c = Record::load(kept(&path, 1), 1280, 720);
        assert!(c.plain_images() && c.clipped());
        // Taken back, where a need and a clip are not.
        assert!(c.stale(0, false, Some(false)));
        c.save(0, false, Some(false));
        let d = Record::load(kept(&path, 1), 1280, 720);
        assert!(!d.plain_images() && d.clipped());
        assert_eq!(d.remembered(), Some(50 << 20));
        // A line from before this was kept reads, as not.
        fs::write(
            &path,
            "0000000000000001 4 5 6 1\n0000000000000002 4 5 6 0 1\n",
        )
        .unwrap();
        assert!(!Record::load(kept(&path, 1), 4, 5).plain_images());
        assert!(Record::load(kept(&path, 2), 4, 5).plain_images());
        assert_eq!(Line::parse("0000000000000002 4 5 6 0 2"), None);
        assert_eq!(Line::parse("0000000000000002 4 5 6 0 1 0"), None);
    }

    fn of(device: u32, host: u32) -> HeldBlocks {
        HeldBlocks { device, host }
    }

    #[test]
    fn the_blocks_a_run_had_are_kept_and_come_down_one_a_run() {
        let path = file("blocks");
        let run = |found: HeldBlocks| {
            let mut r = Record::load(kept(&path, 1), 1280, 720);
            r.note_blocks(found, true);
            r.save(1, false, None);
            Record::load(kept(&path, 1), 1280, 720).blocks_to_hold()
        };
        // None known, then all that were found.
        let first = Record::load(kept(&path, 1), 1280, 720);
        assert_eq!(first.blocks_to_hold(), of(0, 0));
        assert_eq!(run(of(5, 2)), of(5, 2));
        // The same again is no news; more is taken at once, of either kind.
        let mut same = Record::load(kept(&path, 1), 1280, 720);
        same.note_blocks(of(5, 2), true);
        assert!(!same.stale(1, false, None));
        assert_eq!(run(of(5, 4)), of(5, 4));
        // Fewer brings each down by one a run, to one more than was found.
        assert_eq!(run(of(2, 1)), of(4, 3));
        assert_eq!(run(of(2, 1)), of(3, 2));
        assert_eq!(run(of(2, 1)), of(3, 2));
        assert_eq!(run(of(3, 2)), of(3, 2));
        assert_eq!(run(of(0, 0)), of(2, 1));
        // Another app's are its own.
        let other = Record::load(kept(&path, 2), 1280, 720);
        assert_eq!(other.blocks_to_hold(), of(0, 0));
    }

    #[test]
    fn a_run_that_goes_on_only_raises_its_blocks() {
        let path = file("blocks-on");
        let mut a = Record::load(kept(&path, 1), 4, 5);
        a.note_blocks(of(4, 1), true);
        a.save(1, false, None);
        let mut b = Record::load(kept(&path, 1), 4, 5);
        assert!(!b.more_blocks(of(1, 1)) && b.more_blocks(of(1, 2)));
        b.note_blocks(of(1, 1), false);
        assert!(!b.stale(1, false, None));
        b.note_blocks(of(6, 1), false);
        assert!(b.stale(1, false, None));
        b.save(1, false, None);
        assert!(!b.stale(1, false, None));
        // What it was asked to hold is what the file said at its start.
        assert_eq!(b.blocks_to_hold(), of(4, 1));
        let c = Record::load(kept(&path, 1), 4, 5);
        assert_eq!(c.blocks_to_hold(), of(6, 1));
    }

    #[test]
    fn blocks_are_held_to_a_limit_whatever_the_file_says() {
        let path = file("blocks-limit");
        fs::write(
            &path,
            "0000000000000001 4 5 6 0 1 4294967295 3\n0000000000000003 4 5 6 0 1 14 9\n0000000000000002 4 5 6 0 1\n",
        )
        .unwrap();
        let most = Record::load(kept(&path, 1), 4, 5).blocks_to_hold();
        assert_eq!(most, of(MOST_BLOCKS, 0));
        let both = Record::load(kept(&path, 3), 4, 5).blocks_to_hold();
        assert_eq!(both, of(14, 2));
        // A line from before they were kept reads, with none.
        let old = Record::load(kept(&path, 2), 4, 5);
        assert!(old.plain_images() && old.blocks_to_hold() == of(0, 0));
        let mut r = Record::load(kept(&path, 2), 4, 5);
        r.note_blocks(of(u32::MAX, u32::MAX), true);
        r.save(1, false, None);
        let most = Record::load(kept(&path, 2), 4, 5).blocks_to_hold();
        assert_eq!(most, of(MOST_BLOCKS, 0));
        // At the limit one kind's more is another's fewer, and that taken
        // in is no news again.
        let mut r = Record::load(kept(&path, 3), 4, 5);
        assert!(r.more_blocks(of(15, 0)));
        r.note_blocks(of(15, 0), false);
        r.save(1, false, None);
        assert!(!r.more_blocks(of(15, 0)) && !r.more_blocks(of(0, 9)));
        assert!(!r.stale(1, false, None));
        for bad in ["1 4 5 6 0 1 2", "1 4 5 6 0 1 2 -1", "1 4 5 6 0 1 2 3 4"] {
            assert_eq!(Line::parse(bad), None, "{bad:?}");
        }
    }

    #[test]
    fn that_a_frame_clipped_is_kept_and_not_taken_back() {
        let path = file("clipped");
        let mut a = Record::load(kept(&path, 1), 1280, 720);
        assert!(!a.clipped());
        a.save(40 << 20, false, None);
        assert!(!Record::load(kept(&path, 1), 1280, 720).clipped());
        // Clipping with no more needed is news all the same.
        let mut b = Record::load(kept(&path, 1), 1280, 720);
        assert!(b.stale(40 << 20, true, None));
        b.save(30 << 20, true, None);
        let c = Record::load(kept(&path, 1), 1280, 720);
        assert!(c.clipped());
        assert_eq!(c.remembered(), Some(40 << 20));
        // A run that did not clip leaves it, and writes nothing.
        let mut d = Record::load(kept(&path, 1), 1280, 720);
        assert!(!d.stale(40 << 20, false, None));
        d.save(40 << 20, false, None);
        assert!(Record::load(kept(&path, 1), 1280, 720).clipped());
        // Another size is another line.
        assert!(!Record::load(kept(&path, 1), 1920, 1080).clipped());
        // A line from before this was kept reads, as not clipped.
        fs::write(&path, "0000000000000001 4 5 6\n0000000000000002 4 5 6 1\n").unwrap();
        let old = Record::load(kept(&path, 1), 4, 5);
        assert_eq!((old.remembered(), old.clipped()), (Some(6), false));
        assert!(Record::load(kept(&path, 2), 4, 5).clipped());
        assert_eq!(
            Line::parse("0000000000000002 4 5 6 0").map(|l| l.clipped),
            Some(false)
        );
        // Another app's save keeps both, the old line's and the flag.
        Record::load(kept(&path, 3), 4, 5).save(9, true, None);
        assert_eq!(Record::load(kept(&path, 1), 4, 5).remembered(), Some(6));
        assert!(Record::load(kept(&path, 2), 4, 5).clipped());
        assert!(Record::load(kept(&path, 3), 4, 5).clipped());
    }

    #[test]
    fn a_file_of_the_longest_lines_is_within_the_limit() {
        let path = file("longest");
        for key in 0..LINES as u64 {
            Record::load(kept(&path, u64::MAX - key), u32::MAX, u32::MAX).save(
                u64::MAX,
                true,
                None,
            );
        }
        assert!(fs::metadata(&path).unwrap().len() <= LIMIT as u64);
        assert_eq!(read(&path).len(), LINES);
    }

    #[test]
    fn another_app_s_line_written_meanwhile_is_kept() {
        let path = file("meanwhile");
        let mut a = Record::load(kept(&path, 1), 800, 600);
        let mut b = Record::load(kept(&path, 2), 800, 600);
        b.save(7, false, None);
        a.save(9, false, None);
        assert_eq!(Record::load(kept(&path, 1), 800, 600).remembered(), Some(9));
        assert_eq!(Record::load(kept(&path, 2), 800, 600).remembered(), Some(7));
    }

    #[test]
    fn the_file_holds_so_many_lines_the_newest() {
        let path = file("many");
        for key in 0..(LINES as u64 + 8) {
            Record::load(kept(&path, key), 1, 1).save(key + 1, false, None);
        }
        assert!(fs::metadata(&path).unwrap().len() <= LIMIT as u64);
        assert_eq!(read(&path).len(), LINES);
        assert_eq!(Record::load(kept(&path, 0), 1, 1).remembered(), None);
        let last = LINES as u64 + 7;
        assert_eq!(
            Record::load(kept(&path, last), 1, 1).remembered(),
            Some(last + 1)
        );
    }

    #[test]
    fn a_line_that_does_not_read_is_no_line() {
        for bad in [
            "",
            "1 2 3",
            "1 2 3 4 5",
            "1 2 3 4 1 1 1",
            "1 2 3 4 true",
            "1 2 3 4 ",
            "zz 2 3 4",
            "1 -2 3 4",
            "1 2 3 4.5",
            "1 2 3 99999999999999999999999",
            "1  2 3 4",
        ] {
            assert_eq!(Line::parse(bad), None, "{bad:?}");
        }
        let path = file("bad");
        fs::write(&path, "garbage\n0000000000000001 4 5 6\n\u{0}\n").unwrap();
        assert_eq!(Record::load(kept(&path, 1), 4, 5).remembered(), Some(6));
        // A file too long to be one of these is not read at all.
        fs::write(&path, "0000000000000001 4 5 6\n".repeat(LINES * 8)).unwrap();
        assert_eq!(Record::load(kept(&path, 1), 4, 5).remembered(), None);
        // Nor is something that is not a file.
        assert_eq!(
            Record::load(kept(path.parent().unwrap(), 1), 4, 5).remembered(),
            None
        );
    }

    #[test]
    fn an_app_built_again_is_another_app() {
        let path = file("app");
        fs::write(&path, b"one").unwrap();
        let one = key(&path);
        assert_eq!(one, key(&path));
        fs::write(&path, b"another").unwrap();
        assert_ne!(one, key(&path));
        // One that is not there has a key all the same, its path's.
        let _ = fs::remove_file(&path);
        assert_eq!(key(&path), key(&path));
    }
}
