//! `SlotSet`: a bitset over the 15-minute slots of a calendar period.

/// A set of slot indices `0..len`, one bit per slot. Bits at or past `len`
/// are always zero.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct SlotSet {
    words: Vec<u64>,
    len: usize,
}

impl SlotSet {
    /// The empty set over `len` slots.
    pub(crate) fn empty(len: usize) -> Self {
        Self {
            words: vec![0; len.div_ceil(64)],
            len,
        }
    }

    /// The set of every slot in `0..len`.
    pub(crate) fn full(len: usize) -> Self {
        let mut set = Self::empty(len);
        set.insert_range(0, len);
        set
    }

    /// Number of slots the set ranges over (not the number of members).
    pub(crate) fn len(&self) -> usize {
        self.len
    }

    /// True when no slot is in the set.
    pub(crate) fn is_empty(&self) -> bool {
        self.words.iter().all(|w| *w == 0)
    }

    /// True when slot `i` is in the set.
    pub(crate) fn contains(&self, i: usize) -> bool {
        i < self.len && self.words[i / 64] & (1 << (i % 64)) != 0
    }

    /// True when every slot in `start..end` is in the set. An empty or
    /// out-of-range span is never contained.
    pub(crate) fn contains_range(&self, start: usize, end: usize) -> bool {
        start < end && end <= self.len && (start..end).all(|i| self.contains(i))
    }

    /// Adds slot `i`; ignored when out of range.
    pub(crate) fn insert(&mut self, i: usize) {
        if i < self.len {
            self.words[i / 64] |= 1 << (i % 64);
        }
    }

    /// Adds every slot in `start..end`, clipped to the set's range.
    pub(crate) fn insert_range(&mut self, start: usize, end: usize) {
        for i in start..end.min(self.len) {
            self.insert(i);
        }
    }

    /// Slots in both sets.
    pub(crate) fn and(&self, other: &Self) -> Self {
        self.zip(other, |a, b| a & b)
    }

    /// Slots in either set.
    pub(crate) fn or(&self, other: &Self) -> Self {
        self.zip(other, |a, b| a | b)
    }

    /// Slots in `self` but not in `other`.
    pub(crate) fn and_not(&self, other: &Self) -> Self {
        self.zip(other, |a, b| a & !b)
    }

    /// Slots not in the set.
    pub(crate) fn not(&self) -> Self {
        Self::full(self.len).and_not(self)
    }

    /// Start slots of runs of `k` consecutive members: slot `i` is in the
    /// result when every slot in `i..i + k` is in `self`. `k` is at least 1.
    pub(crate) fn runs(&self, k: usize) -> Self {
        let mut out = self.clone();
        for shift in 1..k {
            out = out.and(&self.shifted_down(shift));
        }
        out
    }

    /// Members in increasing order.
    pub(crate) fn iter(&self) -> impl Iterator<Item = usize> + '_ {
        (0..self.len).filter(|i| self.contains(*i))
    }

    /// Bit `i` of the result is bit `i + shift` of `self`.
    fn shifted_down(&self, shift: usize) -> Self {
        let (skip, bits) = (shift / 64, shift % 64);
        let word = |i: usize| self.words.get(i).copied().unwrap_or(0);
        let words = (0..self.words.len())
            .map(|i| {
                let low = word(i + skip) >> bits;
                let high = if bits == 0 {
                    0
                } else {
                    word(i + skip + 1) << (64 - bits)
                };
                low | high
            })
            .collect();
        Self {
            words,
            len: self.len,
        }
    }

    /// Combines two sets of the same range word by word.
    fn zip(&self, other: &Self, op: impl Fn(u64, u64) -> u64) -> Self {
        debug_assert_eq!(self.len, other.len, "slot sets over different ranges");
        Self {
            words: self
                .words
                .iter()
                .zip(&other.words)
                .map(|(a, b)| op(*a, *b))
                .collect(),
            len: self.len,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn set(len: usize, members: &[usize]) -> SlotSet {
        let mut s = SlotSet::empty(len);
        for m in members {
            s.insert(*m);
        }
        s
    }

    #[test]
    fn and_or_and_not_are_wordwise() {
        // 130 slots span three words; members sit in each word.
        let a = set(130, &[1, 63, 64, 100, 129]);
        let b = set(130, &[1, 64, 65, 128]);
        assert_eq!(a.and(&b).iter().collect::<Vec<_>>(), [1, 64]);
        assert_eq!(
            a.or(&b).iter().collect::<Vec<_>>(),
            [1, 63, 64, 65, 100, 128, 129]
        );
        assert_eq!(a.and_not(&b).iter().collect::<Vec<_>>(), [63, 100, 129]);
        // `not` stays within range: no stray bits past slot 129.
        assert_eq!(a.not().not(), a);
        assert_eq!(SlotSet::full(130).iter().count(), 130);
    }

    #[test]
    fn runs_require_k_consecutive_slots() {
        let s = set(20, &[2, 3, 4, 7, 8, 12]);
        assert_eq!(s.runs(1), s);
        assert_eq!(s.runs(2).iter().collect::<Vec<_>>(), [2, 3, 7]);
        assert_eq!(s.runs(3).iter().collect::<Vec<_>>(), [2]);
        assert!(s.runs(4).is_empty());
        // A run cannot extend past the end of the range.
        assert_eq!(set(4, &[2, 3]).runs(3).iter().count(), 0);
    }

    #[test]
    fn runs_cross_u64_word_boundary() {
        let mut s = SlotSet::empty(200);
        s.insert_range(62, 66);
        assert_eq!(s.runs(4).iter().collect::<Vec<_>>(), [62]);
        assert!(s.runs(5).is_empty());

        let mut long = SlotSet::empty(200);
        long.insert_range(60, 130);
        // A 66-slot run crosses two word boundaries (64 and 128).
        assert_eq!(
            long.runs(66).iter().collect::<Vec<_>>(),
            [60, 61, 62, 63, 64]
        );
    }
}
