//! `PreferenceFallback`: the policy that decides which windows a request is
//! offered, who sits on each panel, and what an availability edit does to
//! existing meetings.
//!
//! The policy is a ladder of ranks, best first:
//!
//! 1. the top `r` groups together, for `r` = every group kept after culling
//!    to `max_groups_per_meeting` ([`Tier::AllGroups`]) down to 2
//!    ([`Tier::FewerGroups`]);
//! 2. every member of the top group ([`Tier::WholeGroup`]), when it has two
//!    or more members;
//! 3. any member of the top group ([`Tier::SingleMember`]), when it needs only
//!    one member or has only one.
//!
//! A group that needs every member is covered only when all are free; a
//! group with no members is never covered. The panel at a window is every
//! member of the covered groups who is free for the whole window.

use std::cmp::Reverse;
use std::collections::{BTreeMap, BTreeSet};

use crate::expand::{expand, Grid};
use crate::slots::SlotSet;
use crate::windows::{panel_at, windows};
use crate::{
    DateOverride, EditOutcome, Group, InvalidInput, Meeting, Need, Offer, Panel, PanelMember,
    Person, Pool, Request, Tier, WeeklyRule, Window, SLOT_MINUTES,
};
use chrono::{DateTime, Utc};

/// A pool checked against the documented rules, with its grid built.
struct Checked<'a> {
    grid: Grid,
    people: BTreeMap<i64, &'a Person>,
    groups: BTreeMap<i64, &'a Group>,
}

/// A pool and request ready for window searches.
struct Prepared<'a> {
    grid: Grid,
    /// Meeting length in slots.
    k: usize,
    /// Each person's available slots minus their booked slots.
    free: BTreeMap<i64, SlotSet>,
    /// The request's own busy slots.
    busy: SlotSet,
    /// Ladder of ranks, best first.
    ladder: Vec<Rank<'a>>,
    /// [`Pool::min_windows`].
    min_windows: usize,
}

/// One rung of the ladder: which groups it covers, and how.
struct Rank<'a> {
    tier: Tier,
    /// Covered groups, in preference order.
    groups: Vec<&'a Group>,
}

impl Rank<'_> {
    /// The cover groups [`windows`] needs: a `Need::One` group is one cover
    /// group; a `Need::All` group, and the top group of a
    /// [`Tier::WholeGroup`] rank, is one cover group per member. A group
    /// without members is one empty cover group, so it is never covered.
    fn cover<'s>(&self, free: &'s BTreeMap<i64, SlotSet>) -> Vec<Vec<&'s SlotSet>> {
        let mut cover = Vec::new();
        for group in &self.groups {
            let sets: Vec<&SlotSet> = group.members.iter().map(|m| &free[m]).collect();
            let each_member = match self.tier {
                Tier::WholeGroup => true,
                Tier::SingleMember => false,
                Tier::AllGroups | Tier::FewerGroups => group.need == Need::All,
            };
            if each_member && !sets.is_empty() {
                cover.extend(sets.into_iter().map(|s| vec![s]));
            } else {
                cover.push(sets);
            }
        }
        cover
    }

    /// Every member of the covered groups free for the whole window at
    /// `start`, each once, sitting for their most preferred covered group.
    fn panel(&self, start: usize, k: usize, free: &BTreeMap<i64, SlotSet>) -> Vec<PanelMember> {
        let members: Vec<(i64, &SlotSet)> = self
            .groups
            .iter()
            .flat_map(|g| g.members.iter().map(|m| (*m, &free[m])))
            .collect();
        panel_at(start, k, &members)
            .into_iter()
            .map(|person_id| PanelMember {
                person_id,
                group_id: self
                    .groups
                    .iter()
                    .find(|g| g.members.contains(&person_id))
                    .expect("panel members come from the covered groups")
                    .id,
            })
            .collect()
    }

    /// Ids of the covered groups, in preference order.
    fn group_ids(&self) -> Vec<i64> {
        self.groups.iter().map(|g| g.id).collect()
    }
}

/// Meeting length in slots, checking it is a positive multiple of 15 minutes
/// of at most a day.
fn meeting_slots(minutes: u32) -> Result<usize, InvalidInput> {
    if minutes == 0 || !minutes.is_multiple_of(SLOT_MINUTES) || minutes > 24 * 60 {
        return Err(InvalidInput::new(
            "meeting length must be a positive multiple of 15 minutes, at most a day",
        ));
    }
    Ok((minutes / SLOT_MINUTES) as usize)
}

/// Checks the pool's settings and ids and builds its grid.
fn check_pool(pool: &Pool) -> Result<Checked<'_>, InvalidInput> {
    let grid = Grid::new(&pool.calendar)?;
    meeting_slots(pool.meeting_minutes)?;
    if pool.max_groups_per_meeting == 0 {
        return Err(InvalidInput::new(
            "max_groups_per_meeting must be at least 1",
        ));
    }
    let mut people = BTreeMap::new();
    for person in &pool.people {
        if people.insert(person.id, person).is_some() {
            return Err(InvalidInput::new(format!(
                "person {} appears twice",
                person.id
            )));
        }
    }
    let mut groups = BTreeMap::new();
    for group in &pool.groups {
        if groups.insert(group.id, group).is_some() {
            return Err(InvalidInput::new(format!(
                "group {} appears twice",
                group.id
            )));
        }
        let mut seen = BTreeSet::new();
        for member in &group.members {
            if !people.contains_key(member) {
                return Err(InvalidInput::new(format!(
                    "group {} has unknown member {member}",
                    group.id
                )));
            }
            if !seen.insert(member) {
                return Err(InvalidInput::new(format!(
                    "group {} lists member {member} twice",
                    group.id
                )));
            }
        }
    }
    Ok(Checked {
        grid,
        people,
        groups,
    })
}

/// Each person's free slots: their availability minus their bookings.
fn free_slots(checked: &Checked) -> Result<BTreeMap<i64, SlotSet>, InvalidInput> {
    checked
        .people
        .values()
        .map(|p| {
            let available = expand(&p.rules, &p.overrides, &checked.grid)?;
            let booked = checked.grid.booked_slots(p)?;
            Ok((p.id, available.and_not(&booked)))
        })
        .collect()
}

/// Checks the request and builds everything a window search needs.
fn prepare<'a>(pool: &'a Pool, req: &Request) -> Result<Prepared<'a>, InvalidInput> {
    let checked = check_pool(pool)?;
    let k = meeting_slots(req.meeting_minutes.unwrap_or(pool.meeting_minutes))?;
    if req.groups_by_preference.is_empty() {
        return Err(InvalidInput::new("request must name at least one group"));
    }
    let mut wanted: Vec<&Group> = Vec::new();
    for id in &req.groups_by_preference {
        let group = checked
            .groups
            .get(id)
            .ok_or_else(|| InvalidInput::new(format!("request names unknown group {id}")))?;
        if wanted.iter().any(|g| g.id == *id) {
            return Err(InvalidInput::new(format!("request names group {id} twice")));
        }
        wanted.push(group);
    }
    wanted.truncate(pool.max_groups_per_meeting as usize);

    Ok(Prepared {
        k,
        free: free_slots(&checked)?,
        busy: checked.grid.slots_of_all(&req.busy)?,
        ladder: ladder(&wanted),
        min_windows: pool.min_windows as usize,
        grid: checked.grid,
    })
}

/// The ranks for groups already culled to the maximum, best first.
fn ladder<'a>(culled: &[&'a Group]) -> Vec<Rank<'a>> {
    let mut ladder = Vec::new();
    for r in (2..=culled.len()).rev() {
        ladder.push(Rank {
            tier: if r == culled.len() {
                Tier::AllGroups
            } else {
                Tier::FewerGroups
            },
            groups: culled[..r].to_vec(),
        });
    }
    let top = culled[0];
    if top.members.len() >= 2 {
        ladder.push(Rank {
            tier: Tier::WholeGroup,
            groups: vec![top],
        });
    }
    if top.need == Need::One || top.members.len() == 1 {
        ladder.push(Rank {
            tier: Tier::SingleMember,
            groups: vec![top],
        });
    }
    ladder
}

/// One offered window before it is turned into a [`Window`].
struct Offered {
    /// Start slot.
    start: usize,
    /// Index into [`Prepared::ladder`].
    rank: usize,
    /// Who would sit on the panel.
    panel: Vec<PanelMember>,
}

/// The offer for a prepared request, best rank first; see
/// [`offerable_windows`] for the rules. [`assign`] uses the same list, so a
/// time can only be booked if it would be offered.
fn offer(p: &Prepared) -> Vec<Offered> {
    let min = p.min_windows;
    let mut offered: Vec<Offered> = Vec::new();
    let mut seen = BTreeSet::new();
    for (i, rank) in p.ladder.iter().enumerate() {
        if !offered.is_empty() && offered.len() >= min {
            break;
        }
        let first_rank = offered.is_empty();
        let mut found: Vec<(usize, Vec<PanelMember>)> = windows(&rank.cover(&p.free), p.k, &p.busy)
            .into_iter()
            .filter(|s| !seen.contains(s))
            .map(|s| (s, rank.panel(s, p.k, &p.free)))
            .collect();
        found.sort_by_key(|(s, panel)| (Reverse(panel.len()), *s));
        for (start, panel) in found {
            if !first_rank && offered.len() >= min {
                break;
            }
            seen.insert(start);
            offered.push(Offered {
                start,
                rank: i,
                panel,
            });
        }
    }
    offered
}

/// The windows `req` may choose from.
///
/// Every window of the first rank that has any is offered; then later ranks
/// are added, in order, until the offer holds at least
/// [`Pool::min_windows`]. A start time already offered is not repeated at a
/// later rank. Within a rank, fuller panels come first, then earlier starts.
/// No window overlaps [`Request::busy`].
pub fn offerable_windows(pool: &Pool, req: &Request) -> Result<Offer, InvalidInput> {
    let p = prepare(pool, req)?;
    let windows = offer(&p)
        .into_iter()
        .map(|o| {
            let rank = &p.ladder[o.rank];
            Window {
                interval: crate::Interval::new(p.grid.at(o.start), p.grid.at(o.start + p.k)),
                rank: o.rank as u32 + 1,
                tier: rank.tier,
                groups_covered: rank.group_ids(),
                panel_size: o.panel.len() as u32,
            }
        })
        .collect();
    Ok(Offer { windows })
}

/// The panel for a meeting starting at `start`, worked out on the data given,
/// or `None` when that time can no longer be booked as expected.
///
/// `expected_groups` are the groups the requester was shown for that time
/// (the chosen [`Window::groups_covered`]). The time is accepted only when
/// [`offerable_windows`] would still offer it on this data and that window
/// still covers every expected group, so a meeting never silently covers
/// fewer groups than the requester chose, and a time the offer left out
/// cannot be booked. Covering more groups than expected is accepted.
pub fn assign(
    pool: &Pool,
    req: &Request,
    start: DateTime<Utc>,
    expected_groups: &[i64],
) -> Result<Option<Panel>, InvalidInput> {
    if expected_groups.is_empty() {
        return Err(InvalidInput::new("assign must name the expected groups"));
    }
    let p = prepare(pool, req)?;
    let Some(s) = p.grid.slot_at(start)? else {
        return Ok(None);
    };
    let Some(o) = offer(&p).into_iter().find(|o| o.start == s) else {
        return Ok(None);
    };
    let groups_covered = p.ladder[o.rank].group_ids();
    if !expected_groups.iter().all(|g| groups_covered.contains(g)) {
        return Ok(None);
    }
    Ok(Some(Panel {
        members: o.panel,
        groups_covered,
    }))
}

/// What replacing `person_id`'s availability with `rules` and `overrides`
/// does to `meetings`: one outcome per meeting the person sits on that the
/// new availability no longer covers. Meetings are taken earliest first.
///
/// - An affected hold is released.
/// - If the rest of the panel still covers every group the person was needed
///   for, the person just leaves. Those are the group they sit for and any
///   other covered group they belong to.
/// - Otherwise a member of one of those groups takes the seat when free for
///   the whole meeting: the group the person sits for first, then fewest
///   meetings, then lowest id. Someone swapped in is busy for that meeting,
///   and has one more meeting, in later decisions. A group that needs every
///   member cannot take a substitute.
/// - Otherwise the meeting must be rebooked.
///
/// [`Person::booked`] in the pool should include every meeting given, so a
/// substitute is never put in two meetings at once.
pub fn plan_availability_edit(
    pool: &Pool,
    person_id: i64,
    rules: &[WeeklyRule],
    overrides: &[DateOverride],
    meetings: &[Meeting],
) -> Result<Vec<EditOutcome>, InvalidInput> {
    let checked = check_pool(pool)?;
    if !checked.people.contains_key(&person_id) {
        return Err(InvalidInput::new(format!(
            "person {person_id} is not in the pool"
        )));
    }
    let new_available = expand(rules, overrides, &checked.grid)?;
    let mut free = free_slots(&checked)?;
    let mut load: BTreeMap<i64, u32> = checked.people.iter().map(|(id, p)| (*id, p.load)).collect();

    let mut ordered: Vec<&Meeting> = meetings.iter().collect();
    ordered.sort_by_key(|m| (m.interval.start, m.id));

    let mut outcomes = Vec::new();
    for meeting in ordered {
        let Some(seat) = meeting
            .panel
            .members
            .iter()
            .find(|pm| pm.person_id == person_id)
        else {
            continue;
        };
        let slots = checked.grid.slots_of(&meeting.interval)?;
        if slots.and_not(&new_available).is_empty() {
            continue;
        }
        let meeting_id = meeting.id;
        if meeting.held {
            outcomes.push(EditOutcome::ReleaseHold { meeting_id });
            continue;
        }

        let covered: Vec<&Group> = meeting
            .panel
            .groups_covered
            .iter()
            .map(|id| {
                checked.groups.get(id).copied().ok_or_else(|| {
                    InvalidInput::new(format!("meeting {meeting_id} covers unknown group {id}"))
                })
            })
            .collect::<Result<_, _>>()?;
        // Other covered groups don't depend on this person, even if one has
        // gained a member since the meeting was booked.
        let mut needed_for: Vec<&Group> = covered
            .into_iter()
            .filter(|g| g.id == seat.group_id || g.members.contains(&person_id))
            .collect();
        needed_for.sort_by_key(|g| g.id != seat.group_id);
        let remaining: Vec<i64> = meeting
            .panel
            .members
            .iter()
            .map(|pm| pm.person_id)
            .filter(|id| *id != person_id)
            .collect();
        if satisfied(&remaining, &needed_for) {
            outcomes.push(EditOutcome::Leave { meeting_id });
            continue;
        }

        let mut candidates: Vec<(i64, i64)> = Vec::new();
        for group in &needed_for {
            let mut members: Vec<i64> = group
                .members
                .iter()
                .copied()
                .filter(|m| *m != person_id && !remaining.contains(m))
                .filter(|m| !candidates.iter().any(|(c, _)| c == m))
                .collect();
            members.sort_by_key(|m| (load[m], *m));
            candidates.extend(members.into_iter().map(|m| (m, group.id)));
        }

        let swap = candidates.into_iter().find(|(candidate, _)| {
            let mut panel = remaining.clone();
            panel.push(*candidate);
            slots.and_not(&free[candidate]).is_empty() && satisfied(&panel, &needed_for)
        });
        match swap {
            Some((to_person, group_id)) => {
                let busy = free[&to_person].and_not(&slots);
                free.insert(to_person, busy);
                *load
                    .get_mut(&to_person)
                    .expect("candidates are in the pool") += 1;
                outcomes.push(EditOutcome::Swap {
                    meeting_id,
                    to_person,
                    group_id,
                });
            }
            None => outcomes.push(EditOutcome::Rebook { meeting_id }),
        }
    }
    Ok(outcomes)
}

/// True when `panel` covers every group: one member of a `Need::One` group,
/// every member of a `Need::All` group, and never a group with no members.
fn satisfied(panel: &[i64], groups: &[&Group]) -> bool {
    groups.iter().all(|g| match g.need {
        Need::One => g.members.iter().any(|m| panel.contains(m)),
        Need::All => !g.members.is_empty() && g.members.iter().all(|m| panel.contains(m)),
    })
}
