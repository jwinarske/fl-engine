//! The last of a run's figures, where a run may have no end.

/// How many figures a [`Recent`] keeps: two minutes of frames at 120 Hz, in
/// 128 KiB of 64-bit figures. More than any test draws in one run, so a
/// test's report is of every frame.
pub const RECENT: usize = 16_384;

/// One figure a frame, the last [`RECENT`] of them, with how many there were
/// and the largest over the whole run. An app may be open for days: a list
/// of every frame's grows until the process ends.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Recent<T> {
    /// In order until it is full; from then on the oldest is at
    /// `count % RECENT`, and is the next written over.
    kept: Vec<T>,
    count: u64,
    max: Option<T>,
}

impl<T> Default for Recent<T> {
    fn default() -> Recent<T> {
        Recent {
            kept: Vec::new(),
            count: 0,
            max: None,
        }
    }
}

impl<T: Copy + Ord> Recent<T> {
    /// Adds the next figure, over the oldest once [`RECENT`] are kept.
    pub fn push(&mut self, figure: T) {
        if self.kept.len() < RECENT {
            self.kept.push(figure);
        } else {
            let oldest = self.oldest();
            self.kept[oldest] = figure;
        }
        self.count += 1;
        self.max = self.max.max(Some(figure));
    }

    /// Where the oldest figure kept is.
    fn oldest(&self) -> usize {
        if self.kept.len() < RECENT {
            0
        } else {
            // Bounded by the remainder, and `usize` holds it.
            usize::try_from(self.count % RECENT as u64).unwrap_or(0)
        }
    }

    /// How many there were, kept or not.
    pub fn count(&self) -> u64 {
        self.count
    }

    /// The largest there was, kept or not.
    pub fn max(&self) -> Option<T> {
        self.max
    }

    /// Those kept, oldest first.
    pub fn iter(&self) -> impl Iterator<Item = T> + '_ {
        let (newer, older) = self.kept.split_at(self.oldest());
        older.iter().chain(newer).copied()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_short_run_is_kept_whole() {
        let mut r = Recent::default();
        assert_eq!((r.count(), r.max(), r.iter().count()), (0, None, 0));
        for v in [5u64, 9, 2] {
            r.push(v);
        }
        assert_eq!(r.iter().collect::<Vec<_>>(), [5, 9, 2]);
        assert_eq!((r.count(), r.max()), (3, Some(9)));
    }

    #[test]
    fn a_long_run_keeps_its_last_and_its_totals() {
        let n = RECENT as i64;
        let mut r = Recent::default();
        r.push(i64::MAX);
        for v in 1..n {
            r.push(v);
        }
        // Full, and nothing written over yet.
        assert_eq!(r.iter().next(), Some(i64::MAX));
        for v in n..2 * n + 7 {
            r.push(v);
            assert_eq!(r.kept.len(), RECENT);
        }
        assert!(r.iter().eq(n + 7..2 * n + 7));
        assert_eq!(r.count(), 2 * RECENT as u64 + 7);
        assert_eq!(r.max(), Some(i64::MAX), "the first, long written over");
    }
}
