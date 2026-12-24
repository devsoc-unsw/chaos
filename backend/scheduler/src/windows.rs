//! The one primitive every rank uses: windows of `k` slots where every cover
//! group has a member free for the whole window.

use crate::slots::SlotSet;

/// Start slots, earliest first, of windows of `k` consecutive slots where
/// every cover group has at least one member free for the whole window and
/// no slot of the window is in `busy`.
///
/// Each cover group is a list of its members' free slots. Runs are computed
/// per member before groups are combined, so one member covers the whole
/// window rather than two members swapping halfway. A cover group with no
/// members is never covered, and an empty list of groups covers nothing.
pub(crate) fn windows(groups: &[Vec<&SlotSet>], k: usize, busy: &SlotSet) -> Vec<usize> {
    let Some(starts) = cover(groups, k) else {
        return Vec::new();
    };
    starts.and(&busy.not().runs(k)).iter().collect()
}

/// Every member free for the whole window `start..start + k`, in the order
/// given, each id once.
pub(crate) fn panel_at(start: usize, k: usize, members: &[(i64, &SlotSet)]) -> Vec<i64> {
    let mut panel: Vec<i64> = Vec::new();
    for (id, free) in members {
        if free.contains_range(start, start + k) && !panel.contains(id) {
            panel.push(*id);
        }
    }
    panel
}

/// Start slots where every group is covered, before removing busy time.
fn cover(groups: &[Vec<&SlotSet>], k: usize) -> Option<SlotSet> {
    let len = groups.iter().flatten().next().map(|s| s.len())?;
    let mut all = SlotSet::full(len);
    for members in groups {
        let group = members
            .iter()
            .fold(SlotSet::empty(len), |acc, free| acc.or(&free.runs(k)));
        all = all.and(&group);
    }
    Some(all)
}

#[cfg(test)]
mod tests {
    use super::*;

    const LEN: usize = 16;

    fn free(range: std::ops::Range<usize>) -> SlotSet {
        let mut s = SlotSet::empty(LEN);
        s.insert_range(range.start, range.end);
        s
    }

    fn none() -> SlotSet {
        SlotSet::empty(LEN)
    }

    #[test]
    fn earliest_first_every_group_covered() {
        let (a, b) = (free(0..8), free(4..12));
        assert_eq!(windows(&[vec![&a], vec![&b]], 2, &none()), [4, 5, 6]);
    }

    #[test]
    fn group_cover_needs_one_member_for_whole_window() {
        // a covers the first half, b the second: per-slot OR would offer 0.
        let (a, b) = (free(0..2), free(2..4));
        assert!(windows(&[vec![&a, &b]], 4, &none()).is_empty());
        assert_eq!(windows(&[vec![&a, &b]], 2, &none()), [0, 2]);
    }

    #[test]
    fn none_when_a_group_is_never_free() {
        let (a, b) = (free(0..8), none());
        assert!(windows(&[vec![&a], vec![&b]], 2, &none()).is_empty());
        assert!(windows(&[vec![&a], vec![]], 2, &none()).is_empty());
        assert!(windows(&[], 2, &none()).is_empty());
    }

    #[test]
    fn busy_slots_are_excluded() {
        // A member's booked slots are removed from their free time first.
        let mut booked = none();
        booked.insert(2);
        let a = free(0..8).and_not(&booked);
        assert_eq!(windows(&[vec![&a]], 2, &none()), [0, 3, 4, 5, 6]);
    }

    #[test]
    fn every_free_member_joins_panel() {
        let (a, b, c) = (free(0..8), free(2..6), free(5..8));
        let members = [(1, &a), (2, &b), (3, &c), (1, &a)];
        assert_eq!(panel_at(2, 2, &members), [1, 2]);
        assert_eq!(panel_at(4, 2, &members), [1, 2]);
        assert_eq!(panel_at(5, 2, &members), [1, 3]);
    }

    #[test]
    fn request_busy_times_are_excluded() {
        let a = free(0..8);
        let mut busy = none();
        busy.insert(3);
        assert_eq!(windows(&[vec![&a]], 2, &busy), [0, 1, 4, 5, 6]);
    }
}
