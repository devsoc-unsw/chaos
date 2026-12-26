//! Phase 3: translating chaos interview data to and from the scheduler crate.

use axum::body::to_bytes;
use axum::http::StatusCode;
use axum::response::IntoResponse;
use chrono::{DateTime, NaiveDate, Utc, Weekday};
use scheduler::{Interval, Need, Panel, PanelMember};
use server::models::application::ApplicationStatus::{self, Interview, Pending, Rejected};
use server::models::error::ChaosError;
use server::models::interview::*;
use server::service::interview_scheduling::{from_panel, to_pool, to_request};

const MARKETING: i64 = 10;
const EVENTS: i64 = 20;
const DESIGN: i64 = 30;
const SAM: i64 = 1;
const LEE: i64 = 2;
const KIM: i64 = 3;
const MAIN: i64 = 100;
const FOLLOW_UP: i64 = 200;

/// Parses an RFC 3339 time.
fn at(time: &str) -> DateTime<Utc> {
    time.parse().unwrap()
}

/// Two weeks from Monday 1 March 2027, with every setting filled in.
fn settings() -> InterviewSettings {
    InterviewSettings {
        period_starts_at: Some(at("2027-03-01T00:00:00Z")),
        period_ends_at: Some(at("2027-03-15T00:00:00Z")),
        timezone: Some("Australia/Sydney".into()),
        duration_minutes: Some(30),
        followup_minutes: 15,
        max_roles_per_interview: Some(2),
        min_times_offered: 5,
        booking_closes_hours_before: 24,
    }
}

fn role(campaign_role_id: i64, director_ids: &[i64]) -> InterviewRole {
    InterviewRole {
        campaign_role_id,
        directors_attend: DirectorsAttend::One,
        director_ids: director_ids.to_vec(),
    }
}

/// A director with no hours and no bookings.
fn director(user_id: i64) -> InterviewDirector {
    InterviewDirector {
        user_id,
        rules: vec![],
        overrides: vec![],
        booked: vec![],
    }
}

/// Marketing directed by Sam and Lee, Events by Kim.
fn state() -> InterviewState {
    InterviewState {
        settings: settings(),
        roles: vec![role(MARKETING, &[SAM, LEE]), role(EVENTS, &[KIM])],
        directors: vec![director(SAM), director(LEE), director(KIM)],
    }
}

fn range(starts_at: &str, ends_at: &str) -> TimeRange {
    TimeRange {
        starts_at: at(starts_at),
        ends_at: at(ends_at),
    }
}

fn minutes(start_minute: i16, end_minute: i16) -> MinuteRange {
    MinuteRange {
        start_minute,
        end_minute,
    }
}

fn booking(id: i64, day: u32, state: BookingState, roles: &[i64]) -> InterviewBooking {
    InterviewBooking {
        id,
        time: range(
            &format!("2027-03-{day:02}T01:00:00Z"),
            &format!("2027-03-{day:02}T01:30:00Z"),
        ),
        state,
        campaign_role_ids: roles.to_vec(),
    }
}

fn application(
    roles: &[(i64, i32, ApplicationStatus)],
    bookings: Vec<InterviewBooking>,
) -> InterviewApplication {
    InterviewApplication {
        application_id: 500,
        roles: roles
            .iter()
            .map(|(id, preference, status)| AppliedRole {
                campaign_role_id: *id,
                preference_percentage: *preference,
                status: status.clone(),
            })
            .collect(),
        bookings,
    }
}

fn interval(time: TimeRange) -> Interval {
    Interval::new(time.starts_at, time.ends_at)
}

/// A time before every booking in these tests.
fn before() -> DateTime<Utc> {
    at("2027-03-01T00:00:00Z")
}

/// The groups `to_request` asks for, and the length it overrides, if any.
fn requested(application: &InterviewApplication, replaces: Option<i64>) -> (Vec<i64>, Option<u32>) {
    let request = to_request(&settings(), application, replaces, before())
        .unwrap()
        .expect("a port needs an interview");
    (request.groups_by_preference, request.meeting_minutes)
}

/// Asserts that `error` is a 400 and returns its body.
async fn bad_request_body(error: ChaosError) -> String {
    let response = error.into_response();
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    String::from_utf8(body.to_vec()).unwrap()
}

#[test]
fn directors_map_to_people() {
    let mut state = state();
    let first = range("2027-03-02T01:00:00Z", "2027-03-02T01:30:00Z");
    let second = range("2027-03-03T01:00:00Z", "2027-03-03T01:15:00Z");
    let date = NaiveDate::from_ymd_opt(2027, 3, 4).unwrap();
    let day_off = NaiveDate::from_ymd_opt(2027, 3, 5).unwrap();
    state.directors[0] = InterviewDirector {
        user_id: SAM,
        rules: vec![AvailabilityRule {
            weekday: 2,
            hours: minutes(600, 780),
        }],
        overrides: vec![
            AvailabilityOverride {
                date,
                ranges: vec![minutes(540, 600), minutes(840, 960)],
            },
            AvailabilityOverride {
                date: day_off,
                ranges: vec![],
            },
        ],
        booked: vec![first, second],
    };

    let pool = to_pool(&state, at("2027-01-01T00:00:00Z"))
        .unwrap()
        .unwrap();

    let ids: Vec<i64> = pool.people.iter().map(|p| p.id).collect();
    assert_eq!(ids, [SAM, LEE, KIM]);
    let sam = &pool.people[0];
    assert_eq!(sam.rules.len(), 1);
    assert_eq!(sam.rules[0].weekday, Weekday::Wed);
    assert_eq!(
        (sam.rules[0].start_minute, sam.rules[0].end_minute),
        (600, 780)
    );
    assert_eq!(sam.overrides.len(), 2);
    assert_eq!(sam.overrides[0].date, date);
    assert_eq!(sam.overrides[0].ranges, [(540, 600), (840, 960)]);
    assert_eq!(sam.overrides[1].date, day_off);
    assert!(sam.overrides[1].ranges.is_empty());
    assert_eq!(sam.booked, [interval(first), interval(second)]);
    assert_eq!(sam.load, 2);
}

/// Last year's interviews don't make a director busier this year. They are
/// still passed on as booked time.
#[test]
fn load_counts_only_interviews_in_the_period() {
    let mut state = state();
    state.directors[0].booked = vec![
        range("2026-03-03T01:00:00Z", "2026-03-03T01:30:00Z"),
        range("2027-02-28T23:30:00Z", "2027-03-01T00:00:00Z"),
        range("2027-03-01T00:00:00Z", "2027-03-01T00:30:00Z"),
        range("2027-03-14T23:30:00Z", "2027-03-15T00:00:00Z"),
        range("2027-03-15T00:00:00Z", "2027-03-15T00:30:00Z"),
    ];
    // Interviews earlier in the period count, though they are over by now.
    let pool = to_pool(&state, at("2027-03-10T00:00:00Z"))
        .unwrap()
        .unwrap();
    assert_eq!(pool.people[0].load, 2);
    assert_eq!(pool.people[0].booked.len(), 5);
}

#[test]
fn roles_map_to_groups_with_their_directors() {
    let mut state = state();
    let pool = to_pool(&state, at("2027-01-01T00:00:00Z"))
        .unwrap()
        .unwrap();
    let groups: Vec<(i64, Vec<i64>)> = pool
        .groups
        .iter()
        .map(|g| (g.id, g.members.clone()))
        .collect();
    assert_eq!(groups, [(MARKETING, vec![SAM, LEE]), (EVENTS, vec![KIM])]);
    assert_eq!(pool.meeting_minutes, 30);
    assert_eq!(pool.max_groups_per_meeting, 2);
    assert_eq!(pool.min_windows, 5);
    assert_eq!(pool.calendar.timezone, chrono_tz::Australia::Sydney);

    state.settings.max_roles_per_interview = None;
    let uncapped = to_pool(&state, at("2027-01-01T00:00:00Z"))
        .unwrap()
        .unwrap();
    assert_eq!(uncapped.max_groups_per_meeting, u32::MAX);
}

#[test]
fn attend_setting_maps_to_group_need() {
    let mut state = state();
    state.roles[1].directors_attend = DirectorsAttend::All;
    let pool = to_pool(&state, at("2027-01-01T00:00:00Z"))
        .unwrap()
        .unwrap();
    assert_eq!(pool.groups[0].need, Need::One);
    assert_eq!(pool.groups[1].need, Need::All);
}

#[test]
fn director_of_two_roles_is_one_person() {
    let mut state = state();
    state.roles = vec![role(MARKETING, &[SAM]), role(EVENTS, &[SAM])];
    state.directors = vec![director(SAM)];
    let pool = to_pool(&state, at("2027-01-01T00:00:00Z"))
        .unwrap()
        .unwrap();
    assert_eq!(pool.people.len(), 1);
    assert_eq!(pool.groups[0].members, [SAM]);
    assert_eq!(pool.groups[1].members, [SAM]);
}

#[test]
fn weekday_zero_is_monday() {
    let mut state = state();
    state.directors[0].rules = (0..7)
        .map(|weekday| AvailabilityRule {
            weekday,
            hours: minutes(600, 660),
        })
        .collect();
    let pool = to_pool(&state, at("2027-01-01T00:00:00Z"))
        .unwrap()
        .unwrap();
    let days: Vec<Weekday> = pool.people[0].rules.iter().map(|r| r.weekday).collect();
    use Weekday::*;
    assert_eq!(days, [Mon, Tue, Wed, Thu, Fri, Sat, Sun]);
}

#[test]
fn cutoff_moves_the_period_start_to_the_next_slot() {
    let start = |from: &str| {
        let pool = to_pool(&state(), at(from)).unwrap().unwrap();
        assert_eq!(pool.calendar.period.end, at("2027-03-15T00:00:00Z"));
        pool.calendar.period.start
    };
    // Before the period: the period start stands.
    assert_eq!(start("2027-02-01T09:07:00Z"), at("2027-03-01T00:00:00Z"));
    // Inside it: rounded up, never down, to the 15-minute grid.
    assert_eq!(start("2027-03-02T09:07:00Z"), at("2027-03-02T09:15:00Z"));
    assert_eq!(
        start("2027-03-02T09:15:00.001Z"),
        at("2027-03-02T09:30:00Z")
    );
    // Already on the grid: unchanged.
    assert_eq!(start("2027-03-02T09:15:00Z"), at("2027-03-02T09:15:00Z"));

    // A period that starts off the grid is rounded up too.
    let mut off_grid = state();
    off_grid.settings.period_starts_at = Some(at("2027-03-01T00:05:00Z"));
    let pool = to_pool(&off_grid, at("2027-01-01T00:00:00Z"))
        .unwrap()
        .unwrap();
    assert_eq!(pool.calendar.period.start, at("2027-03-01T00:15:00Z"));
}

#[test]
fn no_bookable_time_left_is_none() {
    let left = |from: &str| to_pool(&state(), at(from)).unwrap().is_some();
    assert!(left("2027-03-14T23:45:00Z"), "one whole slot is left");
    assert!(!left("2027-03-14T23:46:00Z"), "less than a slot is left");
    assert!(!left("2027-04-01T00:00:00Z"), "the period is over");
}

#[tokio::test]
async fn incomplete_settings_name_what_is_missing() {
    let error = |change: fn(&mut InterviewSettings)| {
        let mut state = state();
        change(&mut state.settings);
        bad_request_body(to_pool(&state, at("2027-01-01T00:00:00Z")).unwrap_err())
    };
    assert!(error(|s| s.timezone = None).await.contains("time zone"));
    assert!(error(|s| s.duration_minutes = None)
        .await
        .contains("interview length"));
    assert!(error(|s| s.period_starts_at = None)
        .await
        .contains("interview period start"));
    assert!(error(|s| s.period_ends_at = None)
        .await
        .contains("interview period end"));

    let several = error(|s| {
        s.timezone = None;
        s.duration_minutes = None;
    })
    .await;
    assert!(several.contains("time zone") && several.contains("interview length"));
    assert!(!several.contains("interview period"));

    let unknown = error(|s| s.timezone = Some("Australia/Sydny".into())).await;
    assert!(unknown.contains("Australia/Sydny"), "{unknown}");
}

#[tokio::test]
async fn invalid_input_maps_to_400() {
    // The scheduler refuses hours off the 15-minute grid.
    let mut state = state();
    state.directors[0].rules = vec![AvailabilityRule {
        weekday: 0,
        hours: minutes(607, 660),
    }];
    let pool = to_pool(&state, at("2027-01-01T00:00:00Z"))
        .unwrap()
        .unwrap();
    let request = to_request(
        &state.settings,
        &application(&[(MARKETING, 100, Interview)], vec![]),
        None,
        before(),
    )
    .unwrap()
    .unwrap();
    let error = scheduler::offerable_windows(&pool, &request).unwrap_err();
    let body = bad_request_body(error.into()).await;
    assert!(body.contains("multiples of 15 minutes"), "{body}");

    // Values the scheduler's types cannot hold are refused before it runs.
    state.directors[0].rules[0] = AvailabilityRule {
        weekday: 7,
        hours: minutes(600, 660),
    };
    let error = to_pool(&state, at("2027-01-01T00:00:00Z")).unwrap_err();
    assert!(bad_request_body(error).await.contains("weekday"));
}

#[test]
fn applicant_roles_map_in_preference_order_ties_by_role_id() {
    let application = application(
        &[
            (DESIGN, 30, Interview),
            (EVENTS, 30, Interview),
            (MARKETING, 40, Interview),
        ],
        vec![],
    );
    let request = to_request(&settings(), &application, None, before())
        .unwrap()
        .unwrap();
    assert_eq!(request.id, 500);
    assert_eq!(request.groups_by_preference, [MARKETING, EVENTS, DESIGN]);
    assert_eq!(request.meeting_minutes, None);
    assert!(request.busy.is_empty());
}

#[test]
fn only_interview_ports_are_requested() {
    let mixed = application(
        &[
            (MARKETING, 50, Rejected),
            (EVENTS, 30, Interview),
            (DESIGN, 20, Pending),
        ],
        vec![],
    );
    assert_eq!(requested(&mixed, None), (vec![EVENTS], None));

    let none = application(&[(MARKETING, 100, Pending)], vec![]);
    assert!(to_request(&settings(), &none, None, before())
        .unwrap()
        .is_none());
}

#[test]
fn uncovered_ports_and_own_bookings_map_to_request() {
    use BookingState::*;
    let ports = [
        (MARKETING, 50, Interview),
        (EVENTS, 30, Interview),
        (DESIGN, 20, Interview),
    ];
    let hold = Held {
        expires_at: at("2027-03-01T00:03:00Z"),
    };

    // A hold is busy time, but covers nothing and makes nothing a follow-up.
    let held = application(&ports, vec![booking(MAIN, 2, hold, &[MARKETING])]);
    assert_eq!(
        requested(&held, None),
        (vec![MARKETING, EVENTS, DESIGN], None)
    );
    let request = to_request(&settings(), &held, None, before())
        .unwrap()
        .unwrap();
    assert_eq!(request.busy, [interval(held.bookings[0].time)]);

    // A confirmed interview leaves the other ports for a shorter follow-up.
    let main = booking(MAIN, 2, Confirmed, &[MARKETING]);
    let one = application(&ports, vec![main.clone()]);
    assert_eq!(requested(&one, None), (vec![EVENTS, DESIGN], Some(15)));

    // Moving the main interview asks for every port again, at full length;
    // moving the follow-up asks for its own ports plus uncovered ones.
    let follow_up = booking(FOLLOW_UP, 3, Confirmed, &[EVENTS]);
    let both = application(&ports, vec![follow_up, main]);
    assert_eq!(requested(&both, None), (vec![DESIGN], Some(15)));
    assert_eq!(
        requested(&both, Some(MAIN)),
        (vec![MARKETING, EVENTS, DESIGN], None)
    );
    assert_eq!(
        requested(&both, Some(FOLLOW_UP)),
        (vec![EVENTS, DESIGN], Some(15))
    );
    // Both interviews stay busy, including the one being replaced.
    let request = to_request(&settings(), &both, Some(MAIN), before())
        .unwrap()
        .unwrap();
    assert_eq!(request.busy.len(), 2);

    // An applicant's only interview is their main one, even when a port they
    // prefer reached Interview after it was booked.
    let only = application(&ports, vec![booking(MAIN, 2, Confirmed, &[EVENTS])]);
    assert_eq!(
        requested(&only, Some(MAIN)),
        (vec![MARKETING, EVENTS, DESIGN], None)
    );

    // Booking that port on its own is full length too, and so is moving a
    // follow-up to cover it. The ports already covered are still left out.
    assert_eq!(requested(&only, None), (vec![MARKETING, DESIGN], None));
    let follow_ups = application(
        &ports,
        vec![
            booking(MAIN, 2, Confirmed, &[EVENTS]),
            booking(FOLLOW_UP, 3, Confirmed, &[DESIGN]),
        ],
    );
    assert_eq!(
        requested(&follow_ups, Some(FOLLOW_UP)),
        (vec![MARKETING, DESIGN], None)
    );

    // Every port covered: nothing to ask for.
    let all = [MARKETING, EVENTS, DESIGN];
    let done = application(&ports, vec![booking(MAIN, 2, Confirmed, &all)]);
    assert!(to_request(&settings(), &done, None, before())
        .unwrap()
        .is_none());

    // Only the applicant's own confirmed interviews can be replaced.
    for (application, id) in [(&held, MAIN), (&both, 999)] {
        let error = to_request(&settings(), application, Some(id), before()).unwrap_err();
        assert!(matches!(error, ChaosError::NotFound));
    }
}

/// Moving the main interview never asks for a port that has already had its
/// interview, so no director interviews the same applicant twice.
#[test]
fn port_already_interviewed_is_not_requested_again() {
    // The follow-up for Events is on 3 March, 01:00 to 01:30; the main
    // interview for Marketing is on 5 March.
    let application = application(
        &[
            (MARKETING, 50, Interview),
            (EVENTS, 30, Interview),
            (DESIGN, 20, Interview),
        ],
        vec![
            booking(MAIN, 5, BookingState::Confirmed, &[MARKETING]),
            booking(FOLLOW_UP, 3, BookingState::Confirmed, &[EVENTS]),
        ],
    );
    let ports = |now: &str| {
        let request = to_request(&settings(), &application, Some(MAIN), at(now))
            .unwrap()
            .unwrap();
        assert_eq!(request.meeting_minutes, None, "still the main interview");
        request.groups_by_preference
    };
    // More than 24 hours away: one new time may cover it too.
    assert_eq!(ports("2027-03-02T00:59:59Z"), [MARKETING, EVENTS, DESIGN]);
    // From the cutoff on it stays, so its directors aren't let down late.
    assert_eq!(ports("2027-03-02T01:00:00Z"), [MARKETING, DESIGN]);
    assert_eq!(ports("2027-03-03T01:00:00Z"), [MARKETING, DESIGN]);
    assert_eq!(ports("2027-03-04T00:00:00Z"), [MARKETING, DESIGN]);
}

#[test]
fn panel_maps_back_to_users_and_roles() {
    // Sam directs both ports: one seat, two ports covered.
    let panel = from_panel(Panel {
        members: vec![
            PanelMember {
                person_id: SAM,
                group_id: MARKETING,
            },
            PanelMember {
                person_id: KIM,
                group_id: EVENTS,
            },
        ],
        groups_covered: vec![MARKETING, EVENTS, DESIGN],
    });
    let seats: Vec<(i64, i64)> = panel
        .seats
        .iter()
        .map(|s| (s.user_id, s.campaign_role_id))
        .collect();
    assert_eq!(seats, [(SAM, MARKETING), (KIM, EVENTS)]);
    assert_eq!(panel.campaign_role_ids, [MARKETING, EVENTS, DESIGN]);
}

/// The scheduler stays pure: only these crates, so no `sqlx`, `axum`, `tonic`,
/// `tokio` or `server`.
#[test]
fn scheduler_has_no_io_or_chaos_dependencies() {
    const ALLOWED: [&str; 4] = ["chrono", "chrono-tz", "serde", "thiserror"];
    let output = std::process::Command::new(env!("CARGO"))
        .args(["metadata", "--format-version", "1", "--no-deps"])
        .current_dir(env!("CARGO_MANIFEST_DIR"))
        .output()
        .expect("run cargo metadata");
    assert!(output.status.success(), "cargo metadata failed");
    let metadata: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    let scheduler = metadata["packages"]
        .as_array()
        .unwrap()
        .iter()
        .find(|package| package["name"] == "scheduler")
        .expect("scheduler is in the workspace");
    let dependencies: Vec<&str> = scheduler["dependencies"]
        .as_array()
        .unwrap()
        .iter()
        .map(|dependency| dependency["name"].as_str().unwrap())
        .collect();
    assert!(!dependencies.is_empty());
    for dependency in dependencies {
        assert!(
            ALLOWED.contains(&dependency),
            "scheduler must not depend on {dependency}"
        );
    }
}
