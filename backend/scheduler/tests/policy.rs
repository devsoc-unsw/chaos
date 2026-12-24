//! `PreferenceFallback` through the crate's public API, in generic terms:
//! groups, members and requests.
//!
//! Every test uses one morning, Monday 1 March 2027 09:00-13:00 UTC, with
//! 30-minute meetings (two slots) unless it says otherwise. Person ids are
//! single digits; group ids are multiples of 10.

use chrono::{DateTime, TimeZone, Utc, Weekday};
use scheduler::{
    assign, offerable_windows, plan_availability_edit, Calendar, EditOutcome, Group, Interval,
    Meeting, Need, Offer, Panel, PanelMember, Person, Pool, Request, Tier, WeeklyRule,
};

/// 1 March 2027 at `h:m` UTC.
fn at(h: u32, m: u32) -> DateTime<Utc> {
    Utc.with_ymd_and_hms(2027, 3, 1, h, m, 0).unwrap()
}

fn iv(from: (u32, u32), to: (u32, u32)) -> Interval {
    Interval::new(at(from.0, from.1), at(to.0, to.1))
}

/// A local `(hour, minute)`.
type Hm = (u16, u16);

/// A person available on Mondays in each `(from, to)` range.
fn person(id: i64, ranges: &[(Hm, Hm)]) -> Person {
    Person {
        id,
        rules: ranges
            .iter()
            .map(|(from, to)| WeeklyRule {
                weekday: Weekday::Mon,
                start_minute: from.0 * 60 + from.1,
                end_minute: to.0 * 60 + to.1,
            })
            .collect(),
        overrides: vec![],
        booked: vec![],
        load: 0,
    }
}

/// A person available on Mondays from `from` to `to`.
fn free(id: i64, from: (u16, u16), to: (u16, u16)) -> Person {
    person(id, &[(from, to)])
}

/// A person with no availability.
fn away(id: i64) -> Person {
    person(id, &[])
}

fn group(id: i64, members: &[i64], need: Need) -> Group {
    Group {
        id,
        members: members.to_vec(),
        need,
    }
}

fn pool(people: Vec<Person>, groups: Vec<Group>) -> Pool {
    Pool {
        calendar: Calendar {
            period: iv((9, 0), (13, 0)),
            timezone: chrono_tz::UTC,
        },
        people,
        groups,
        meeting_minutes: 30,
        max_groups_per_meeting: 2,
        min_windows: 5,
    }
}

fn request(groups: &[i64]) -> Request {
    Request {
        id: 100,
        groups_by_preference: groups.to_vec(),
        busy: vec![],
        meeting_minutes: None,
    }
}

fn starts(offer: &Offer) -> Vec<DateTime<Utc>> {
    offer.windows.iter().map(|w| w.interval.start).collect()
}

fn people_on(panel: &Panel) -> Vec<i64> {
    panel.members.iter().map(|m| m.person_id).collect()
}

fn offer(pool: &Pool, groups: &[i64]) -> Offer {
    offerable_windows(pool, &request(groups)).unwrap()
}

// ---- offerable_windows: one test per flowchart edge ----

#[test]
fn single_group_all_free_offers_whole_group_tier() {
    let p = pool(
        vec![free(1, (10, 0), (11, 0)), free(2, (10, 0), (11, 0))],
        vec![group(10, &[1, 2], Need::One)],
    );
    let o = offer(&p, &[10]);
    assert_eq!(starts(&o), [at(10, 0), at(10, 15), at(10, 30)]);
    for w in &o.windows {
        assert_eq!((w.tier, w.rank, w.panel_size), (Tier::WholeGroup, 1, 2));
    }
}

#[test]
fn single_group_one_free_offers_single_member_tier() {
    let p = pool(
        vec![free(1, (10, 0), (11, 0)), away(2)],
        vec![group(10, &[1, 2], Need::One)],
    );
    let o = offer(&p, &[10]);
    assert_eq!(starts(&o), [at(10, 0), at(10, 15), at(10, 30)]);
    for w in &o.windows {
        assert_eq!((w.tier, w.panel_size), (Tier::SingleMember, 1));
    }
}

#[test]
fn single_member_panel_has_no_outsider() {
    // Person 3 is free all morning but directs a group the request didn't name.
    let p = pool(
        vec![free(1, (10, 0), (11, 0)), away(2), free(3, (9, 0), (13, 0))],
        vec![group(10, &[1, 2], Need::One), group(20, &[3], Need::One)],
    );
    let panel = assign(&p, &request(&[10]), at(10, 0), &[10])
        .unwrap()
        .unwrap();
    assert_eq!(people_on(&panel), [1]);
    assert_eq!(panel.groups_covered, [10]);
}

#[test]
fn need_all_group_requires_every_member_free() {
    let p = pool(
        vec![free(1, (10, 0), (11, 0)), free(2, (10, 30), (12, 0))],
        vec![group(10, &[1, 2], Need::All)],
    );
    let o = offer(&p, &[10]);
    assert_eq!(starts(&o), [at(10, 30)]);
    assert_eq!(o.windows[0].tier, Tier::WholeGroup);
    assert_eq!(o.windows[0].panel_size, 2);
}

#[test]
fn need_all_group_never_falls_back_to_one() {
    let p = pool(
        vec![free(1, (10, 0), (11, 0)), away(2)],
        vec![group(10, &[1, 2], Need::All)],
    );
    assert!(offer(&p, &[10]).windows.is_empty());
    assert_eq!(assign(&p, &request(&[10]), at(10, 0), &[10]).unwrap(), None);
}

#[test]
fn multi_group_with_need_all_puts_every_member_on_panel() {
    let p = pool(
        (1..=4).map(|id| free(id, (10, 0), (11, 0))).collect(),
        vec![group(10, &[1, 2], Need::One), group(20, &[3, 4], Need::All)],
    );
    let panel = assign(&p, &request(&[10, 20]), at(10, 0), &[10, 20])
        .unwrap()
        .unwrap();
    assert_eq!(people_on(&panel), [1, 2, 3, 4]);
    assert_eq!(panel.groups_covered, [10, 20]);
    // Without person 4, group 20 is no longer covered anywhere.
    let mut p = p;
    p.people[3] = away(4);
    let o = offer(&p, &[10, 20]);
    assert!(o.windows.iter().all(|w| w.groups_covered == [10]));
}

#[test]
fn top_up_adds_next_rank_until_min_windows() {
    let p = pool(
        vec![free(1, (9, 0), (13, 0)), free(2, (10, 0), (10, 45))],
        vec![group(10, &[1], Need::One), group(20, &[2], Need::One)],
    );
    let o = offer(&p, &[10, 20]);
    let got: Vec<_> = o
        .windows
        .iter()
        .map(|w| (w.interval.start, w.rank))
        .collect();
    assert_eq!(
        got,
        [
            (at(10, 0), 1),
            (at(10, 15), 1),
            (at(9, 0), 2),
            (at(9, 15), 2),
            (at(9, 30), 2),
        ]
    );
}

#[test]
fn top_up_stops_when_ranks_run_out() {
    let p = pool(
        vec![free(1, (10, 0), (11, 0)), free(2, (10, 0), (10, 45))],
        vec![group(10, &[1], Need::One), group(20, &[2], Need::One)],
    );
    let o = offer(&p, &[10, 20]);
    let got: Vec<_> = o
        .windows
        .iter()
        .map(|w| (w.interval.start, w.rank))
        .collect();
    assert_eq!(got, [(at(10, 0), 1), (at(10, 15), 1), (at(10, 30), 2)]);
}

#[test]
fn best_rank_first_fuller_panels_first() {
    let mut p = pool(
        vec![
            free(1, (9, 0), (11, 0)),
            free(2, (10, 0), (11, 0)),
            free(3, (9, 30), (11, 0)),
            free(4, (10, 30), (11, 0)),
        ],
        vec![group(10, &[1, 2], Need::One), group(20, &[3, 4], Need::One)],
    );
    p.min_windows = 8;
    let o = offer(&p, &[10, 20]);
    let got: Vec<_> = o
        .windows
        .iter()
        .map(|w| (w.interval.start, w.rank, w.panel_size))
        .collect();
    assert_eq!(
        got,
        [
            (at(10, 30), 1, 4),
            (at(10, 0), 1, 3),
            (at(10, 15), 1, 3),
            (at(9, 30), 1, 2),
            (at(9, 45), 1, 2),
            // Rank 2 (both of group 10) adds nothing new; rank 3 tops up.
            (at(9, 0), 3, 1),
            (at(9, 15), 3, 1),
        ]
    );
}

#[test]
fn windows_are_labelled_with_rank_and_groups() {
    let p = pool(
        vec![free(1, (9, 0), (10, 0)), free(2, (9, 0), (9, 30))],
        vec![group(10, &[1], Need::One), group(20, &[2], Need::One)],
    );
    let o = offer(&p, &[10, 20]);
    let first = &o.windows[0];
    assert_eq!(first.interval, iv((9, 0), (9, 30)));
    assert_eq!((first.rank, first.tier), (1, Tier::AllGroups));
    assert_eq!(first.groups_covered, [10, 20]);
    for w in &o.windows[1..] {
        assert_eq!((w.rank, w.tier), (2, Tier::SingleMember));
        assert_eq!(w.groups_covered, [10]);
    }
    assert_eq!(starts(&o)[1..], [at(9, 15), at(9, 30)]);
}

#[test]
fn request_minutes_override_for_follow_ups() {
    let p = pool(
        vec![free(1, (10, 0), (10, 30))],
        vec![group(10, &[1], Need::One)],
    );
    assert_eq!(starts(&offer(&p, &[10])), [at(10, 0)]);
    let follow_up = Request {
        meeting_minutes: Some(15),
        ..request(&[10])
    };
    let o = offerable_windows(&p, &follow_up).unwrap();
    let got: Vec<_> = o.windows.iter().map(|w| w.interval).collect();
    assert_eq!(got, [iv((10, 0), (10, 15)), iv((10, 15), (10, 30))]);
}

#[test]
fn single_group_no_member_free_is_none_tier() {
    let p = pool(vec![away(1), away(2)], vec![group(10, &[1, 2], Need::One)]);
    assert!(offer(&p, &[10]).windows.is_empty());
}

#[test]
fn group_with_one_member_takes_no_branch() {
    // With one member there is no "are both free?" question: the ladder is
    // one rank, whatever the group's need.
    for need in [Need::One, Need::All] {
        let p = pool(vec![free(1, (10, 0), (11, 0))], vec![group(10, &[1], need)]);
        let o = offer(&p, &[10]);
        assert_eq!(starts(&o), [at(10, 0), at(10, 15), at(10, 30)]);
        for w in &o.windows {
            assert_eq!((w.rank, w.tier, w.panel_size), (1, Tier::SingleMember, 1));
        }
    }
}

#[test]
fn group_with_no_members_is_none_tier() {
    for need in [Need::One, Need::All] {
        let p = pool(vec![free(1, (9, 0), (13, 0))], vec![group(10, &[], need)]);
        assert!(offer(&p, &[10]).windows.is_empty());
    }
}

#[test]
fn multi_group_within_max_offers_every_group_tier() {
    let mut p = pool(
        (1..=3).map(|id| free(id, (10, 0), (11, 0))).collect(),
        vec![
            group(10, &[1], Need::One),
            group(20, &[2], Need::One),
            group(30, &[3], Need::One),
        ],
    );
    p.max_groups_per_meeting = 3;
    let o = offer(&p, &[10, 20, 30]);
    let first = &o.windows[0];
    assert_eq!((first.rank, first.tier), (1, Tier::AllGroups));
    assert_eq!(first.groups_covered, [10, 20, 30]);
    assert_eq!(first.panel_size, 3);
}

#[test]
fn multi_group_over_max_culls_to_top_preferences() {
    let p = pool(
        (1..=3).map(|id| free(id, (10, 0), (11, 0))).collect(),
        vec![
            group(10, &[1], Need::One),
            group(20, &[2], Need::One),
            group(30, &[3], Need::One),
        ],
    );
    // max 2: group 20, the least preferred, is culled.
    let req = request(&[30, 10, 20]);
    let o = offerable_windows(&p, &req).unwrap();
    assert_eq!((o.windows[0].rank, o.windows[0].tier), (1, Tier::AllGroups));
    assert_eq!(o.windows[0].groups_covered, [30, 10]);
    assert!(o.windows.iter().all(|w| !w.groups_covered.contains(&20)));
    let panel = assign(&p, &req, at(10, 0), &[30, 10]).unwrap().unwrap();
    assert_eq!(people_on(&panel), [3, 1]);
}

#[test]
fn multi_group_drops_lowest_pref_until_window_exists() {
    let mut p = pool(
        vec![
            free(1, (10, 0), (11, 0)),
            free(2, (10, 0), (11, 0)),
            free(3, (12, 0), (13, 0)),
        ],
        vec![
            group(10, &[1], Need::One),
            group(20, &[2], Need::One),
            group(30, &[3], Need::One),
        ],
    );
    p.max_groups_per_meeting = 3;
    let o = offer(&p, &[10, 20, 30]);
    let first = &o.windows[0];
    assert_eq!((first.rank, first.tier), (2, Tier::FewerGroups));
    assert_eq!(first.groups_covered, [10, 20]);
    assert_eq!(first.interval.start, at(10, 0));
}

#[test]
fn multi_group_down_to_one_falls_back_to_single_group() {
    let p = pool(
        vec![
            free(1, (10, 0), (11, 0)),
            away(2),
            free(3, (12, 0), (13, 0)),
        ],
        vec![group(10, &[1, 2], Need::One), group(20, &[3], Need::One)],
    );
    let o = offer(&p, &[10, 20]);
    assert_eq!(starts(&o), [at(10, 0), at(10, 15), at(10, 30)]);
    for w in &o.windows {
        assert_eq!((w.rank, w.tier), (3, Tier::SingleMember));
        assert_eq!(w.groups_covered, [10]);
    }
}

#[test]
fn member_of_two_groups_counts_once() {
    let p = pool(
        (1..=3).map(|id| free(id, (10, 0), (11, 0))).collect(),
        vec![group(10, &[1, 2], Need::One), group(20, &[2, 3], Need::One)],
    );
    let req = request(&[10, 20]);
    assert_eq!(
        offerable_windows(&p, &req).unwrap().windows[0].panel_size,
        3
    );
    let panel = assign(&p, &req, at(10, 0), &[10, 20]).unwrap().unwrap();
    assert_eq!(
        panel.members,
        [
            PanelMember {
                person_id: 1,
                group_id: 10
            },
            PanelMember {
                person_id: 2,
                group_id: 10
            },
            PanelMember {
                person_id: 3,
                group_id: 20
            },
        ]
    );
    assert_eq!(panel.groups_covered, [10, 20]);
}

// ---- assign ----

#[test]
fn assign_returns_panel_for_offered_window() {
    let p = pool(
        vec![free(1, (10, 0), (11, 0)), free(2, (10, 0), (11, 0))],
        vec![group(10, &[1, 2], Need::One)],
    );
    let req = request(&[10]);
    for w in offerable_windows(&p, &req).unwrap().windows {
        let panel = assign(&p, &req, w.interval.start, &w.groups_covered)
            .unwrap()
            .unwrap();
        assert_eq!(people_on(&panel), [1, 2]);
        assert_eq!(panel.groups_covered, w.groups_covered);
    }
}

#[test]
fn assign_returns_none_for_window_no_longer_free() {
    let mut taken = free(1, (10, 0), (11, 0));
    taken.booked = vec![iv((10, 0), (10, 30))];
    let p = pool(vec![taken, away(2)], vec![group(10, &[1, 2], Need::One)]);
    let req = request(&[10]);
    assert_eq!(assign(&p, &req, at(10, 0), &[10]).unwrap(), None);
    assert_eq!(assign(&p, &req, at(10, 15), &[10]).unwrap(), None);
    assert!(assign(&p, &req, at(10, 30), &[10]).unwrap().is_some());
    // Outside the period: no longer free. Off the grid: invalid.
    assert_eq!(assign(&p, &req, at(14, 0), &[10]).unwrap(), None);
    assert!(assign(&p, &req, at(10, 5), &[10]).is_err());
}

#[test]
fn request_busy_windows_are_never_offered_or_assigned() {
    let p = pool(
        vec![free(1, (10, 0), (11, 0))],
        vec![group(10, &[1], Need::One)],
    );
    let req = Request {
        busy: vec![iv((10, 15), (10, 30))],
        ..request(&[10])
    };
    assert_eq!(starts(&offerable_windows(&p, &req).unwrap()), [at(10, 30)]);
    assert_eq!(assign(&p, &req, at(10, 0), &[10]).unwrap(), None);
}

#[test]
fn assign_returns_none_when_window_would_cover_fewer_groups() {
    let g = vec![group(10, &[1], Need::One), group(20, &[2], Need::One)];
    let req = request(&[10, 20]);
    let p = pool(
        vec![free(1, (9, 0), (13, 0)), free(2, (9, 0), (10, 0))],
        g.clone(),
    );
    let first = offerable_windows(&p, &req).unwrap().windows[0].clone();
    assert_eq!(first.interval.start, at(9, 0));
    assert_eq!(first.groups_covered, [10, 20]);

    // Person 2 is booked at 9:00 before the requester confirms: the time
    // still fits group 10 alone, but that is not what was chosen.
    let mut taken = free(2, (9, 0), (10, 0));
    taken.booked = vec![iv((9, 0), (9, 30))];
    let p = pool(vec![free(1, (9, 0), (13, 0)), taken], g);
    assert_eq!(
        assign(&p, &req, at(9, 0), &first.groups_covered).unwrap(),
        None
    );
    // Asking for group 10 alone at that time is fine.
    assert!(assign(&p, &req, at(9, 0), &[10]).unwrap().is_some());
}

#[test]
fn assign_accepts_a_window_that_now_covers_more_groups() {
    let g = vec![group(10, &[1], Need::One), group(20, &[2], Need::One)];
    let req = request(&[10, 20]);
    let p = pool(vec![free(1, (9, 0), (13, 0)), free(2, (9, 0), (10, 0))], g);
    let panel = assign(&p, &req, at(9, 0), &[10]).unwrap().unwrap();
    assert_eq!(panel.groups_covered, [10, 20]);
    assert_eq!(people_on(&panel), [1, 2]);
}

#[test]
fn assign_refuses_a_time_left_out_of_the_offer() {
    // Rank 1 has three windows, enough for min_windows = 1, so group 10's
    // single-member times are never offered.
    let mut p = pool(
        vec![free(1, (9, 0), (13, 0)), free(2, (9, 0), (10, 0))],
        vec![group(10, &[1], Need::One), group(20, &[2], Need::One)],
    );
    p.min_windows = 1;
    let req = request(&[10, 20]);
    assert_eq!(
        starts(&offerable_windows(&p, &req).unwrap()),
        [at(9, 0), at(9, 15), at(9, 30)]
    );
    assert_eq!(assign(&p, &req, at(12, 0), &[10]).unwrap(), None);
}

#[test]
fn assign_requires_expected_groups() {
    let p = pool(
        vec![free(1, (10, 0), (11, 0))],
        vec![group(10, &[1], Need::One)],
    );
    assert!(assign(&p, &request(&[10]), at(10, 0), &[]).is_err());
}

// ---- plan_availability_edit ----

fn meeting(id: i64, when: Interval, seats: &[(i64, i64)], covers: &[i64]) -> Meeting {
    Meeting {
        id,
        interval: when,
        panel: Panel {
            members: seats
                .iter()
                .map(|(person_id, group_id)| PanelMember {
                    person_id: *person_id,
                    group_id: *group_id,
                })
                .collect(),
            groups_covered: covers.to_vec(),
        },
        held: false,
    }
}

/// Person 1's new hours: Monday 10:00-11:00 only.
fn ten_to_eleven() -> Vec<WeeklyRule> {
    vec![WeeklyRule {
        weekday: Weekday::Mon,
        start_minute: 600,
        end_minute: 660,
    }]
}

#[test]
fn plan_edit_leaves_unaffected_meetings_alone() {
    let p = pool(
        vec![free(1, (9, 0), (13, 0)), free(2, (9, 0), (13, 0))],
        vec![group(10, &[1, 2], Need::One)],
    );
    let meetings = [
        meeting(1, iv((10, 0), (10, 30)), &[(1, 10)], &[10]), // still inside 1's hours
        meeting(2, iv((12, 0), (12, 30)), &[(2, 10)], &[10]), // 1 isn't on it
    ];
    let plan = plan_availability_edit(&p, 1, &ten_to_eleven(), &[], &meetings).unwrap();
    assert!(plan.is_empty());
}

#[test]
fn plan_edit_swaps_to_same_group_member_first() {
    // Person 5 is free and less loaded but sits in a group the meeting
    // doesn't cover, so only person 2 can take the seat.
    let mut outsider = free(5, (9, 0), (13, 0));
    outsider.load = 0;
    let mut co_member = free(2, (9, 0), (13, 0));
    co_member.load = 3;
    let p = pool(
        vec![free(1, (9, 0), (13, 0)), co_member, outsider],
        vec![group(10, &[1, 2], Need::One), group(30, &[5], Need::One)],
    );
    let meetings = [meeting(7, iv((12, 0), (12, 30)), &[(1, 10)], &[10])];
    let plan = plan_availability_edit(&p, 1, &ten_to_eleven(), &[], &meetings).unwrap();
    assert_eq!(
        plan,
        [EditOutcome::Swap {
            meeting_id: 7,
            to_person: 2,
            group_id: 10
        }]
    );
}

#[test]
fn plan_edit_shrinks_panel_when_need_one_and_co_member_present() {
    let p = pool(
        vec![free(1, (9, 0), (13, 0)), free(2, (9, 0), (13, 0))],
        vec![group(10, &[1, 2], Need::One)],
    );
    let meetings = [meeting(
        7,
        iv((12, 0), (12, 30)),
        &[(1, 10), (2, 10)],
        &[10],
    )];
    let plan = plan_availability_edit(&p, 1, &ten_to_eleven(), &[], &meetings).unwrap();
    assert_eq!(plan, [EditOutcome::Leave { meeting_id: 7 }]);
}

#[test]
fn plan_edit_rebooks_when_need_all() {
    let p = pool(
        vec![free(1, (9, 0), (13, 0)), free(2, (9, 0), (13, 0))],
        vec![group(10, &[1, 2], Need::All)],
    );
    let meetings = [meeting(
        7,
        iv((12, 0), (12, 30)),
        &[(1, 10), (2, 10)],
        &[10],
    )];
    let plan = plan_availability_edit(&p, 1, &ten_to_eleven(), &[], &meetings).unwrap();
    assert_eq!(plan, [EditOutcome::Rebook { meeting_id: 7 }]);
}

#[test]
fn plan_edit_marks_rebook_when_no_one_free() {
    let mut busy = free(2, (9, 0), (13, 0));
    busy.booked = vec![iv((12, 15), (12, 45))];
    let p = pool(
        vec![free(1, (9, 0), (13, 0)), busy],
        vec![group(10, &[1, 2], Need::One)],
    );
    let meetings = [meeting(7, iv((12, 0), (12, 30)), &[(1, 10)], &[10])];
    let plan = plan_availability_edit(&p, 1, &ten_to_eleven(), &[], &meetings).unwrap();
    assert_eq!(plan, [EditOutcome::Rebook { meeting_id: 7 }]);
}

#[test]
fn plan_edit_swaps_only_for_someone_covering_every_group_needed() {
    // Person 1 alone covers both groups; persons 2 and 3 cover one each.
    let mut p = pool(
        (1..=4).map(|id| free(id, (9, 0), (13, 0))).collect(),
        vec![group(10, &[1, 2], Need::One), group(20, &[1, 3], Need::One)],
    );
    let meetings = [meeting(7, iv((12, 0), (12, 30)), &[(1, 10)], &[10, 20])];
    let plan = plan_availability_edit(&p, 1, &ten_to_eleven(), &[], &meetings).unwrap();
    assert_eq!(plan, [EditOutcome::Rebook { meeting_id: 7 }]);

    // Person 4 belongs to both, so they can take the seat.
    for g in &mut p.groups {
        g.members.push(4);
    }
    let plan = plan_availability_edit(&p, 1, &ten_to_eleven(), &[], &meetings).unwrap();
    assert_eq!(
        plan,
        [EditOutcome::Swap {
            meeting_id: 7,
            to_person: 4,
            group_id: 10
        }]
    );
}

#[test]
fn plan_edit_substitute_sits_for_the_same_group() {
    // Persons 1 and 2 belong to both groups; person 1 sits for group 20.
    let p = pool(
        vec![free(1, (9, 0), (13, 0)), free(2, (9, 0), (13, 0))],
        vec![group(10, &[1, 2], Need::One), group(20, &[1, 2], Need::One)],
    );
    let meetings = [meeting(7, iv((12, 0), (12, 30)), &[(1, 20)], &[10, 20])];
    let plan = plan_availability_edit(&p, 1, &ten_to_eleven(), &[], &meetings).unwrap();
    assert_eq!(
        plan,
        [EditOutcome::Swap {
            meeting_id: 7,
            to_person: 2,
            group_id: 20
        }]
    );
}

/// Persons 1 and 2 share group 10. Person 4 joined group 20, which needs
/// every member, after the meetings below were booked with person 3 alone.
fn group_20_gained_a_member() -> Pool {
    pool(
        (1..=4).map(|id| free(id, (9, 0), (13, 0))).collect(),
        vec![group(10, &[1, 2], Need::One), group(20, &[3, 4], Need::All)],
    )
}

#[test]
fn plan_edit_leaves_when_only_another_group_is_short() {
    let meetings = [meeting(
        7,
        iv((12, 0), (12, 30)),
        &[(1, 10), (2, 10), (3, 20)],
        &[10, 20],
    )];
    let p = group_20_gained_a_member();
    let plan = plan_availability_edit(&p, 1, &ten_to_eleven(), &[], &meetings).unwrap();
    assert_eq!(plan, [EditOutcome::Leave { meeting_id: 7 }]);
}

#[test]
fn plan_edit_swaps_when_only_another_group_is_short() {
    let meetings = [meeting(
        7,
        iv((12, 0), (12, 30)),
        &[(1, 10), (3, 20)],
        &[10, 20],
    )];
    let p = group_20_gained_a_member();
    let plan = plan_availability_edit(&p, 1, &ten_to_eleven(), &[], &meetings).unwrap();
    assert_eq!(
        plan,
        [EditOutcome::Swap {
            meeting_id: 7,
            to_person: 2,
            group_id: 10
        }]
    );
}

#[test]
fn plan_edit_releases_affected_hold() {
    let p = pool(
        vec![free(1, (9, 0), (13, 0)), free(2, (9, 0), (13, 0))],
        vec![group(10, &[1, 2], Need::One)],
    );
    let mut hold = meeting(7, iv((12, 0), (12, 30)), &[(1, 10)], &[10]);
    hold.held = true;
    let plan = plan_availability_edit(&p, 1, &ten_to_eleven(), &[], &[hold]).unwrap();
    assert_eq!(plan, [EditOutcome::ReleaseHold { meeting_id: 7 }]);
}

#[test]
fn plan_edit_never_swaps_one_person_into_overlapping_meetings() {
    let p = pool(
        vec![
            free(1, (9, 0), (13, 0)),
            free(2, (9, 0), (13, 0)),
            free(3, (9, 0), (13, 0)),
        ],
        vec![group(10, &[1, 2], Need::One), group(20, &[1, 2], Need::One)],
    );
    // Two meetings overlap at 12:15; person 2 can take only one of them.
    let meetings = [
        meeting(8, iv((12, 15), (12, 45)), &[(1, 20)], &[20]),
        meeting(7, iv((12, 0), (12, 30)), &[(1, 10)], &[10]),
    ];
    let plan = plan_availability_edit(&p, 1, &ten_to_eleven(), &[], &meetings).unwrap();
    assert_eq!(
        plan,
        [
            EditOutcome::Swap {
                meeting_id: 7,
                to_person: 2,
                group_id: 10
            },
            EditOutcome::Rebook { meeting_id: 8 },
        ]
    );
}

#[test]
fn plan_edit_counts_earlier_swaps_toward_load() {
    // Persons 2 and 3 start equally loaded. Person 2 wins the first seat on
    // id; that swap gives them one more meeting, so person 3 takes the next.
    let p = pool(
        vec![
            free(1, (9, 0), (13, 0)),
            free(2, (9, 0), (13, 0)),
            free(3, (9, 0), (13, 0)),
        ],
        vec![group(10, &[1, 2, 3], Need::One)],
    );
    let meetings = [
        meeting(7, iv((11, 0), (11, 30)), &[(1, 10)], &[10]),
        meeting(8, iv((12, 0), (12, 30)), &[(1, 10)], &[10]),
    ];
    let plan = plan_availability_edit(&p, 1, &ten_to_eleven(), &[], &meetings).unwrap();
    assert_eq!(
        plan,
        [
            EditOutcome::Swap {
                meeting_id: 7,
                to_person: 2,
                group_id: 10
            },
            EditOutcome::Swap {
                meeting_id: 8,
                to_person: 3,
                group_id: 10
            },
        ]
    );
}

// ---- determinism and validation ----

#[test]
fn same_input_same_output() {
    let mut p = pool(
        vec![
            free(4, (9, 0), (12, 0)),
            free(1, (9, 30), (13, 0)),
            free(3, (10, 0), (11, 30)),
            free(2, (9, 0), (10, 30)),
        ],
        vec![group(20, &[3, 4], Need::One), group(10, &[2, 1], Need::One)],
    );
    p.min_windows = 10;
    let req = request(&[10, 20]);
    let first = offerable_windows(&p, &req).unwrap();
    assert!(!first.windows.is_empty());
    for _ in 0..20 {
        assert_eq!(offerable_windows(&p, &req).unwrap(), first);
    }
    let meetings = [
        meeting(1, iv((10, 0), (10, 30)), &[(1, 10), (3, 20)], &[10, 20]),
        meeting(2, iv((11, 0), (11, 30)), &[(1, 10), (4, 20)], &[10, 20]),
    ];
    let plan = plan_availability_edit(&p, 1, &[], &[], &meetings).unwrap();
    for _ in 0..20 {
        assert_eq!(
            plan_availability_edit(&p, 1, &[], &[], &meetings).unwrap(),
            plan
        );
    }
}

#[test]
fn invalid_input_is_rejected() {
    let p = pool(
        vec![free(1, (9, 0), (13, 0))],
        vec![group(10, &[1], Need::One)],
    );
    let check = |p: &Pool, req: &Request| offerable_windows(p, req).is_err();
    assert!(check(&p, &request(&[])), "no groups");
    assert!(check(&p, &request(&[99])), "unknown group");
    assert!(check(&p, &request(&[10, 10])), "repeated group");
    let odd_length = Request {
        meeting_minutes: Some(20),
        ..request(&[10])
    };
    assert!(check(&p, &odd_length), "length off the grid");
    let too_long = Request {
        meeting_minutes: Some(24 * 60 + 15),
        ..request(&[10])
    };
    assert!(check(&p, &too_long), "longer than a day");
    let mut bad = p.clone();
    bad.groups.push(group(20, &[9], Need::One));
    assert!(check(&bad, &request(&[10])), "unknown member");
    let mut bad = p.clone();
    bad.groups[0].members.push(1);
    assert!(check(&bad, &request(&[10])), "repeated member");
    let mut bad = p.clone();
    bad.people.push(away(1));
    assert!(check(&bad, &request(&[10])), "repeated person");
    let mut bad = p.clone();
    bad.groups.push(group(10, &[1], Need::One));
    assert!(check(&bad, &request(&[10])), "repeated group id");
    let mut bad = p.clone();
    bad.max_groups_per_meeting = 0;
    assert!(check(&bad, &request(&[10])), "max groups zero");
    assert!(
        plan_availability_edit(&p, 9, &[], &[], &[]).is_err(),
        "unknown person"
    );
}

// ---- performance ----

#[test]
#[ignore = "timing; run with --release --ignored"]
fn perf_offerable_windows_50_people_2_weeks_under_5ms() {
    use std::time::Instant;
    let weekdays = [
        Weekday::Mon,
        Weekday::Tue,
        Weekday::Wed,
        Weekday::Thu,
        Weekday::Fri,
    ];
    let people: Vec<Person> = (1..=50)
        .map(|id| Person {
            id,
            rules: weekdays
                .iter()
                .flat_map(|d| {
                    let shift = (id as u16 % 4) * 60;
                    [
                        WeeklyRule {
                            weekday: *d,
                            start_minute: 540 + shift,
                            end_minute: 720 + shift,
                        },
                        WeeklyRule {
                            weekday: *d,
                            start_minute: 840,
                            end_minute: 1080,
                        },
                    ]
                })
                .collect(),
            overrides: vec![],
            booked: (0..10)
                .map(|i| {
                    let s = Utc
                        .with_ymd_and_hms(2027, 3, 1 + i, 10 + (id as u32 % 5), 0, 0)
                        .unwrap();
                    Interval::new(s, s + chrono::Duration::minutes(30))
                })
                .collect(),
            load: (id % 7) as u32,
        })
        .collect();
    let groups: Vec<Group> = (0..25)
        .map(|g| group(10 * (g + 1), &[2 * g + 1, 2 * g + 2], Need::One))
        .collect();
    let p = Pool {
        calendar: Calendar {
            period: Interval::new(at(0, 0), at(0, 0) + chrono::Duration::days(14)),
            timezone: chrono_tz::Australia::Sydney,
        },
        people,
        groups,
        meeting_minutes: 30,
        max_groups_per_meeting: 3,
        min_windows: 5,
    };
    let req = request(&[10, 20, 30]);
    offerable_windows(&p, &req).unwrap();
    let runs = 50;
    let start = Instant::now();
    for _ in 0..runs {
        offerable_windows(&p, &req).unwrap();
    }
    let each = start.elapsed() / runs;
    assert!(each.as_millis() < 5, "offerable_windows took {each:?}");
}
