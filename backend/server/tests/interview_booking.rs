//! Phase 4.2: holding, confirming, moving and cancelling interviews.
//!
//! Every action runs in a transaction of its own that is committed whatever
//! the outcome, so a refused one that left something behind would show.

mod common;

use chrono::{DateTime, DurationRound, TimeDelta, Utc};
use common::{
    count_rows, expire_hold, make_director, next_id, seed_application, seed_booking, seed_director,
    seed_role, seed_user, seed_weekly, Booking, Fixture, WED_10_00, WED_10_15, WED_10_30,
    WED_11_00, WED_12_00,
};
use scheduler::{offerable_windows, Window};
use server::models::error::ChaosError;
use server::models::interview::*;
use server::service::interview::{
    cancel, confirm, hold, load_interview_state, release, uncover_ports, with_campaign_lock,
};
use server::service::interview_scheduling::{to_pool, to_request};
use snowflake::SnowflakeIdGenerator;
use sqlx::PgPool;
use std::time::Duration;
use tokio::task::JoinSet;

/// Wednesday, counting from Monday.
const WEDNESDAY: i16 = 2;

/// Parses one of the shared test times.
fn at(time: &str) -> DateTime<Utc> {
    DateTime::parse_from_str(&format!("{time}00"), "%Y-%m-%d %H:%M%z")
        .unwrap()
        .to_utc()
}

/// A new booking's choice.
fn choice(start: &str, role_ids: &[i64]) -> BookingChoice {
    BookingChoice {
        start: at(start),
        role_ids: role_ids.to_vec(),
        replaces_booking_id: None,
    }
}

/// The choice that moves `booking_id`.
fn moving(booking_id: i64, start: &str, role_ids: &[i64]) -> BookingChoice {
    BookingChoice {
        replaces_booking_id: Some(booking_id),
        ..choice(start, role_ids)
    }
}

/// An id generator no other task in this test binary shares ids with.
fn ids() -> SnowflakeIdGenerator {
    let machine = i32::try_from(next_id()).unwrap();
    SnowflakeIdGenerator::new(machine / 32 % 32, machine % 32)
}

/// Marks every port of every application as being in Interview.
async fn invite_everyone(pool: &PgPool) {
    sqlx::query("UPDATE application_roles SET role_status = 'Interview'")
        .execute(pool)
        .await
        .unwrap();
}

/// Interviews of 30 minutes, follow-ups of 15, in the first week of July 2030.
/// The one director, for Marketing, is free on Wednesday from 10:00 to 12:00.
async fn open_campaign(pool: &PgPool) -> Fixture {
    let f = Fixture::new(pool).await;
    sqlx::query(
        "UPDATE campaigns SET
           interview_period_starts_at = '2030-07-01 00:00+10',
           interview_period_ends_at = '2030-07-08 00:00+10',
           interview_timezone = 'Australia/Sydney',
           interview_duration_minutes = 30
         WHERE id = $1",
    )
    .bind(f.campaign_id)
    .execute(pool)
    .await
    .unwrap();
    seed_weekly(pool, f.campaign_id, f.director_id, WEDNESDAY, 600, 720)
        .await
        .unwrap();
    invite_everyone(pool).await;
    f
}

/// Another applicant for Marketing, also invited.
async fn another_applicant(pool: &PgPool, f: &Fixture) -> i64 {
    let application_id = f.another_application(pool).await;
    invite_everyone(pool).await;
    application_id
}

/// An open campaign with a second port. Its director is free from 10:00 to
/// 10:30 and 12:00 to 12:15, so 10:00 is the only time for both ports.
struct TwoPorts {
    f: Fixture,
    events: i64,
    events_director: i64,
    /// Applied for Marketing first, then Events.
    alex: i64,
}

impl TwoPorts {
    async fn new(pool: &PgPool) -> Self {
        let f = open_campaign(pool).await;
        let events = seed_role(pool, f.campaign_id, "Events").await;
        let events_director = seed_director(pool, events).await;
        for (start, end) in [(600, 630), (720, 735)] {
            seed_weekly(pool, f.campaign_id, events_director, WEDNESDAY, start, end)
                .await
                .unwrap();
        }
        let user_id = seed_user(pool).await;
        let ports = [(f.role_id, 60), (events, 40)];
        let alex = seed_application(pool, f.campaign_id, user_id, &ports).await;
        invite_everyone(pool).await;
        Self {
            f,
            events,
            events_director,
            alex,
        }
    }

    /// Both ports, most preferred first.
    fn both(&self) -> [i64; 2] {
        [self.f.role_id, self.events]
    }
}

async fn try_hold(
    pool: &PgPool,
    application_id: i64,
    choice: &BookingChoice,
) -> Result<HoldOutcome, ChaosError> {
    let mut tx = pool.begin().await.unwrap();
    let outcome = hold(application_id, choice, &mut ids(), &mut tx).await?;
    tx.commit().await.unwrap();
    Ok(outcome)
}

async fn try_confirm(
    pool: &PgPool,
    application_id: i64,
    choice: &BookingChoice,
) -> Result<ConfirmOutcome, ChaosError> {
    let mut tx = pool.begin().await.unwrap();
    let outcome = confirm(application_id, choice, &mut ids(), &mut tx).await?;
    tx.commit().await.unwrap();
    Ok(outcome)
}

async fn try_cancel(pool: &PgPool, application_id: i64, booking_id: i64) -> Result<(), ChaosError> {
    let mut tx = pool.begin().await.unwrap();
    cancel(application_id, booking_id, &mut tx).await?;
    tx.commit().await.unwrap();
    Ok(())
}

/// Holds a time that must be free.
#[track_caller]
fn held(outcome: Result<HoldOutcome, ChaosError>) -> InterviewBooking {
    match outcome.unwrap() {
        HoldOutcome::Held(booking) => booking,
        HoldOutcome::Taken => panic!("the time was taken"),
    }
}

#[track_caller]
fn confirmed(outcome: Result<ConfirmOutcome, ChaosError>) -> InterviewBooking {
    match outcome.unwrap() {
        ConfirmOutcome::Confirmed(booking) => booking,
        ConfirmOutcome::Taken => panic!("the time was taken"),
    }
}

#[track_caller]
fn assert_hold_taken(outcome: Result<HoldOutcome, ChaosError>) {
    assert!(matches!(outcome, Ok(HoldOutcome::Taken)), "{outcome:?}");
}

#[track_caller]
fn assert_confirm_taken(outcome: Result<ConfirmOutcome, ChaosError>) {
    assert!(matches!(outcome, Ok(ConfirmOutcome::Taken)), "{outcome:?}");
}

/// Holds and confirms a time that must be free. Returns the booking's id.
async fn book(pool: &PgPool, application_id: i64, choice: &BookingChoice) -> i64 {
    held(try_hold(pool, application_id, choice).await);
    confirmed(try_confirm(pool, application_id, choice).await).id
}

async fn drop_ports(pool: &PgPool, campaign_id: i64, application_id: i64, role_ids: &[i64]) {
    let mut tx = pool.begin().await.unwrap();
    with_campaign_lock(campaign_id, &mut tx).await.unwrap();
    uncover_ports(application_id, role_ids, None, &mut tx)
        .await
        .unwrap();
    tx.commit().await.unwrap();
}

/// The times the applicant would be offered now.
async fn offered(pool: &PgPool, f: &Fixture, application_id: i64) -> Vec<Window> {
    let mut tx = pool.begin().await.unwrap();
    let (state, application) = load_interview_state(f.campaign_id, Some(application_id), &mut tx)
        .await
        .unwrap();
    let now = Utc::now();
    let campaign = to_pool(&state, now).unwrap().unwrap();
    let request = to_request(&state.settings, &application.unwrap(), None, now)
        .unwrap()
        .unwrap();
    offerable_windows(&campaign, &request).unwrap().windows
}

/// Every booking of the application: `(id, status, start)`, earliest first.
async fn bookings(pool: &PgPool, application_id: i64) -> Vec<(i64, String, DateTime<Utc>)> {
    sqlx::query_as(
        "SELECT id, status, lower(during) FROM interview_bookings
         WHERE application_id = $1 ORDER BY during",
    )
    .bind(application_id)
    .fetch_all(pool)
    .await
    .unwrap()
}

/// The ports a booking covers, with each one's status, by role id.
async fn ports(pool: &PgPool, booking_id: i64) -> Vec<(i64, String)> {
    sqlx::query_as(
        "SELECT campaign_role_id, status FROM interview_booking_roles
         WHERE booking_id = $1 ORDER BY campaign_role_id",
    )
    .bind(booking_id)
    .fetch_all(pool)
    .await
    .unwrap()
}

/// A booking's `(user_id, campaign_role_id)` seats, by user id.
async fn panel(pool: &PgPool, booking_id: i64) -> Vec<(i64, i64)> {
    sqlx::query_as(
        "SELECT user_id, campaign_role_id FROM interview_booking_panel
         WHERE booking_id = $1 ORDER BY user_id",
    )
    .bind(booking_id)
    .fetch_all(pool)
    .await
    .unwrap()
}

/// Waits until some transaction in this database is waiting for a lock.
async fn wait_until_blocked(pool: &PgPool) {
    let blocked = async {
        loop {
            let waiting: bool = sqlx::query_scalar(
                "SELECT EXISTS (SELECT 1 FROM pg_stat_activity
                 WHERE datname = current_database() AND wait_event_type = 'Lock')",
            )
            .fetch_one(pool)
            .await
            .unwrap();
            if waiting {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    };
    tokio::time::timeout(Duration::from_secs(4), blocked)
        .await
        .expect("a transaction waits for a lock");
}

/// Rejects everyone for Events, without touching their bookings.
async fn reject_events(pool: &PgPool, t: &TwoPorts) {
    sqlx::query(
        "UPDATE application_roles SET role_status = 'Rejected' WHERE campaign_role_id = $1",
    )
    .bind(t.events)
    .execute(pool)
    .await
    .unwrap();
}

/// Sets how long before an interview booking closes.
async fn close_booking(pool: &PgPool, campaign_id: i64, hours_before: i32) {
    sqlx::query("UPDATE campaigns SET interview_booking_closes_hours_before = $2 WHERE id = $1")
        .bind(campaign_id)
        .bind(hours_before)
        .execute(pool)
        .await
        .unwrap();
}

/// A confirmed interview that started five minutes ago.
async fn book_started(pool: &PgPool, application_id: i64, role_id: i64, director_id: i64) -> i64 {
    let start = (Utc::now() - TimeDelta::minutes(5)).to_rfc3339();
    let seats = [(director_id, role_id)];
    seed_booking(
        pool,
        application_id,
        Booking::Confirmed,
        &start,
        30,
        &[role_id],
        &seats,
    )
    .await
    .unwrap()
}

#[sqlx::test(migrations = "../migrations")]
async fn hold_writes_held_booking_and_panel(pool: PgPool) {
    let t = TwoPorts::new(&pool).await;

    let before = Utc::now();
    let booking = held(try_hold(&pool, t.alex, &choice(WED_10_00, &t.both())).await);

    assert_eq!(booking.time.starts_at, at(WED_10_00));
    assert_eq!(
        booking.time.ends_at - booking.time.starts_at,
        TimeDelta::minutes(30)
    );
    assert_eq!(booking.campaign_role_ids, t.both());
    let BookingState::Held { expires_at } = booking.state else {
        panic!("not a hold: {booking:?}");
    };
    let length = expires_at - before;
    assert!(
        (length - TimeDelta::minutes(3)).abs() < TimeDelta::seconds(5),
        "{length}"
    );

    let (campaign_id, ends_at, stored_expiry, booked_by): (
        i64,
        DateTime<Utc>,
        DateTime<Utc>,
        String,
    ) = sqlx::query_as(
        "SELECT campaign_id, upper(during), hold_expires_at, booked_by
         FROM interview_bookings WHERE id = $1",
    )
    .bind(booking.id)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(campaign_id, t.f.campaign_id);
    assert_eq!(ends_at, booking.time.ends_at);
    assert_eq!(stored_expiry, expires_at);
    assert_eq!(booked_by, "applicant");
    assert_eq!(
        bookings(&pool, t.alex).await,
        [(booking.id, "held".into(), at(WED_10_00))]
    );
    assert_eq!(
        ports(&pool, booking.id).await,
        [(t.f.role_id, "held".into()), (t.events, "held".into())]
    );
    assert_eq!(
        panel(&pool, booking.id).await,
        [
            (t.f.director_id, t.f.role_id),
            (t.events_director, t.events)
        ]
    );
}

#[sqlx::test(migrations = "../migrations")]
async fn hold_hides_time_from_other_applicants(pool: PgPool) {
    let f = open_campaign(&pool).await;
    let other = another_applicant(&pool, &f).await;
    let starts = |windows: Vec<Window>| -> Vec<_> {
        windows.iter().map(|window| window.interval.start).collect()
    };
    assert!(starts(offered(&pool, &f, other).await).contains(&at(WED_10_00)));

    held(try_hold(&pool, f.application_id, &choice(WED_10_00, &[f.role_id])).await);

    let left = starts(offered(&pool, &f, other).await);
    assert!(!left.contains(&at(WED_10_00)), "{left:?}");
    assert!(!left.contains(&at(WED_10_15)), "it overlaps: {left:?}");
    assert!(left.contains(&at(WED_11_00)), "{left:?}");
}

/// A refused hold changes nothing: the applicant's earlier hold stays.
#[sqlx::test(migrations = "../migrations")]
async fn hold_rejects_window_taken_meanwhile(pool: PgPool) {
    let f = open_campaign(&pool).await;
    let other = another_applicant(&pool, &f).await;
    let earlier = held(try_hold(&pool, f.application_id, &choice(WED_11_00, &[f.role_id])).await);
    book(&pool, other, &choice(WED_10_00, &[f.role_id])).await;

    assert_hold_taken(try_hold(&pool, f.application_id, &choice(WED_10_00, &[f.role_id])).await);

    assert_eq!(
        bookings(&pool, f.application_id).await,
        [(earlier.id, "held".into(), at(WED_11_00))]
    );
    assert_eq!(panel(&pool, earlier.id).await, [(f.director_id, f.role_id)]);
}

#[sqlx::test(migrations = "../migrations")]
async fn concurrent_holds_for_same_slot_one_wins(pool: PgPool) {
    let f = open_campaign(&pool).await;
    let mut applications = vec![f.application_id];
    for _ in 0..3 {
        applications.push(another_applicant(&pool, &f).await);
    }

    let mut holds = JoinSet::new();
    for application_id in applications {
        let pool = pool.clone();
        let choice = choice(WED_10_00, &[f.role_id]);
        holds.spawn(async move { try_hold(&pool, application_id, &choice).await.unwrap() });
    }
    let outcomes = holds.join_all().await;

    let winners = outcomes
        .iter()
        .filter(|outcome| matches!(outcome, HoldOutcome::Held(_)))
        .count();
    assert_eq!(winners, 1, "{outcomes:?}");
    assert_eq!(count_rows(&pool, "interview_bookings").await, 1);
    assert_eq!(count_rows(&pool, "interview_booking_roles").await, 1);
    assert_eq!(count_rows(&pool, "interview_booking_panel").await, 1);
}

/// The new time overlaps the old hold, which must not count as busy.
#[sqlx::test(migrations = "../migrations")]
async fn new_hold_replaces_previous_hold(pool: PgPool) {
    let f = open_campaign(&pool).await;
    held(try_hold(&pool, f.application_id, &choice(WED_10_00, &[f.role_id])).await);

    let second = held(try_hold(&pool, f.application_id, &choice(WED_10_15, &[f.role_id])).await);

    assert_eq!(
        bookings(&pool, f.application_id).await,
        [(second.id, "held".into(), at(WED_10_15))]
    );
}

#[sqlx::test(migrations = "../migrations")]
async fn confirm_turns_hold_into_booking(pool: PgPool) {
    let f = open_campaign(&pool).await;
    let picked = choice(WED_10_00, &[f.role_id]);
    let hold = held(try_hold(&pool, f.application_id, &picked).await);

    let booking = confirmed(try_confirm(&pool, f.application_id, &picked).await);

    assert_eq!(booking.id, hold.id, "the hold itself is confirmed");
    assert_eq!(booking.state, BookingState::Confirmed);
    assert_eq!(booking.time, hold.time);
    assert_eq!(
        bookings(&pool, f.application_id).await,
        [(hold.id, "confirmed".into(), at(WED_10_00))]
    );
    assert_eq!(panel(&pool, hold.id).await, [(f.director_id, f.role_id)]);
}

#[sqlx::test(migrations = "../migrations")]
async fn confirm_records_covered_ports(pool: PgPool) {
    let t = TwoPorts::new(&pool).await;
    let picked = choice(WED_10_00, &t.both());
    held(try_hold(&pool, t.alex, &picked).await);

    let booking = confirmed(try_confirm(&pool, t.alex, &picked).await);

    assert_eq!(booking.campaign_role_ids, t.both());
    assert_eq!(
        ports(&pool, booking.id).await,
        [
            (t.f.role_id, "confirmed".into()),
            (t.events, "confirmed".into())
        ]
    );
}

/// The hold is for another time, as when a second tab is open. The applicant
/// gets the time on the page they confirmed.
#[sqlx::test(migrations = "../migrations")]
async fn confirm_books_the_time_it_was_sent(pool: PgPool) {
    let f = open_campaign(&pool).await;
    held(try_hold(&pool, f.application_id, &choice(WED_10_00, &[f.role_id])).await);

    let picked = choice(WED_11_00, &[f.role_id]);
    let booking = confirmed(try_confirm(&pool, f.application_id, &picked).await);

    assert_eq!(
        bookings(&pool, f.application_id).await,
        [(booking.id, "confirmed".into(), at(WED_11_00))]
    );
}

/// The hold was made to move the interview. Confirming it as a new booking
/// would give the port a second interview.
#[sqlx::test(migrations = "../migrations")]
async fn confirm_never_books_a_port_twice(pool: PgPool) {
    let f = open_campaign(&pool).await;
    let booking = book(&pool, f.application_id, &choice(WED_10_00, &[f.role_id])).await;
    let picked = moving(booking, WED_11_00, &[f.role_id]);
    held(try_hold(&pool, f.application_id, &picked).await);

    let as_new = choice(WED_11_00, &[f.role_id]);
    assert_confirm_taken(try_confirm(&pool, f.application_id, &as_new).await);

    assert_eq!(
        bookings(&pool, f.application_id).await[0],
        (booking, "confirmed".into(), at(WED_10_00))
    );
}

#[sqlx::test(migrations = "../migrations")]
async fn followup_offers_only_uncovered_ports(pool: PgPool) {
    let t = TwoPorts::new(&pool).await;
    book(&pool, t.alex, &choice(WED_11_00, &[t.f.role_id])).await;

    let windows = offered(&pool, &t.f, t.alex).await;
    assert!(!windows.is_empty());
    for window in &windows {
        assert_eq!(window.groups_covered, [t.events], "{window:?}");
    }

    assert_hold_taken(try_hold(&pool, t.alex, &choice(WED_10_00, &t.both())).await);
    let followup = held(try_hold(&pool, t.alex, &choice(WED_12_00, &[t.events])).await);
    assert_eq!(followup.campaign_role_ids, [t.events]);
    assert_eq!(
        followup.time.ends_at - followup.time.starts_at,
        TimeDelta::minutes(15)
    );
}

/// The Events director is free at 10:15, but the applicant isn't.
#[sqlx::test(migrations = "../migrations")]
async fn followup_never_overlaps_own_interview(pool: PgPool) {
    let t = TwoPorts::new(&pool).await;
    book(&pool, t.alex, &choice(WED_10_15, &[t.f.role_id])).await;

    assert_hold_taken(try_hold(&pool, t.alex, &choice(WED_10_15, &[t.events])).await);
    held(try_hold(&pool, t.alex, &choice(WED_10_00, &[t.events])).await);
}

#[sqlx::test(migrations = "../migrations")]
async fn reschedule_covering_more_ports_drops_redundant_followup(pool: PgPool) {
    let t = TwoPorts::new(&pool).await;
    let main = book(&pool, t.alex, &choice(WED_11_00, &[t.f.role_id])).await;
    book(&pool, t.alex, &choice(WED_12_00, &[t.events])).await;

    let moved = book(&pool, t.alex, &moving(main, WED_10_00, &t.both())).await;

    assert_eq!(
        bookings(&pool, t.alex).await,
        [(moved, "confirmed".into(), at(WED_10_00))]
    );
    assert_eq!(
        ports(&pool, moved).await,
        [
            (t.f.role_id, "confirmed".into()),
            (t.events, "confirmed".into())
        ]
    );
}

/// Events loses its place with the old interview, and needs a follow-up.
#[sqlx::test(migrations = "../migrations")]
async fn reschedule_covering_fewer_ports_uncovers_the_rest(pool: PgPool) {
    let t = TwoPorts::new(&pool).await;
    let main = book(&pool, t.alex, &choice(WED_10_00, &t.both())).await;

    let moved = book(&pool, t.alex, &moving(main, WED_11_00, &[t.f.role_id])).await;

    assert_eq!(
        bookings(&pool, t.alex).await,
        [(moved, "confirmed".into(), at(WED_11_00))]
    );
    held(try_hold(&pool, t.alex, &choice(WED_10_00, &[t.events])).await);
}

/// Events left Interview while the applicant was looking at their hold.
#[sqlx::test(migrations = "../migrations")]
async fn confirm_rejects_when_a_port_left_the_hold(pool: PgPool) {
    let t = TwoPorts::new(&pool).await;
    let picked = choice(WED_10_00, &t.both());
    held(try_hold(&pool, t.alex, &picked).await);
    reject_events(&pool, &t).await;
    drop_ports(&pool, t.f.campaign_id, t.alex, &[t.events]).await;

    assert_confirm_taken(try_confirm(&pool, t.alex, &picked).await);
}

#[sqlx::test(migrations = "../migrations")]
async fn confirm_after_expiry_rebooks_if_free_else_409(pool: PgPool) {
    let f = open_campaign(&pool).await;
    let other = another_applicant(&pool, &f).await;
    let ten = choice(WED_10_00, &[f.role_id]);
    let eleven = choice(WED_11_00, &[f.role_id]);

    let hold = held(try_hold(&pool, f.application_id, &ten).await);
    expire_hold(&pool, hold.id).await;
    let booking = confirmed(try_confirm(&pool, f.application_id, &ten).await);
    assert_eq!(
        bookings(&pool, f.application_id).await,
        [(booking.id, "confirmed".into(), at(WED_10_00))]
    );

    let third = another_applicant(&pool, &f).await;
    let hold = held(try_hold(&pool, other, &eleven).await);
    expire_hold(&pool, hold.id).await;
    book(&pool, third, &eleven).await;
    assert_confirm_taken(try_confirm(&pool, other, &eleven).await);
    assert_eq!(bookings(&pool, other).await, []);
}

/// The hold runs out while it is being confirmed, and another campaign, which
/// this one's lock doesn't stop, purges expired holds.
#[sqlx::test(migrations = "../migrations")]
async fn confirm_keeps_its_hold_from_another_campaigns_purge(pool: PgPool) {
    let f = open_campaign(&pool).await;
    let elsewhere = open_campaign(&pool).await;
    let old = book(&pool, f.application_id, &choice(WED_10_00, &[f.role_id])).await;
    let picked = moving(old, WED_11_00, &[f.role_id]);
    let hold = held(try_hold(&pool, f.application_id, &picked).await);

    // Locking the old booking stops the confirm once it has read the hold.
    let mut pause = pool.begin().await.unwrap();
    sqlx::query("SELECT 1 FROM interview_bookings WHERE id = $1 FOR UPDATE")
        .bind(old)
        .execute(&mut *pause)
        .await
        .unwrap();
    let confirming = tokio::spawn({
        let pool = pool.clone();
        async move { try_confirm(&pool, f.application_id, &picked).await }
    });
    wait_until_blocked(&pool).await;
    let mut purge = pool.begin().await.unwrap();
    with_campaign_lock(elsewhere.campaign_id, &mut purge)
        .await
        .unwrap();
    // What the purge does to an expired hold, without waiting 3 minutes for it.
    sqlx::query(
        "DELETE FROM interview_bookings WHERE id IN (
           SELECT id FROM interview_bookings WHERE id = $1 FOR UPDATE SKIP LOCKED)",
    )
    .bind(hold.id)
    .execute(&mut *purge)
    .await
    .unwrap();
    purge.commit().await.unwrap();
    pause.commit().await.unwrap();

    let booking = confirmed(confirming.await.unwrap());
    assert_eq!(
        bookings(&pool, f.application_id).await,
        [(booking.id, "confirmed".into(), at(WED_11_00))]
    );
}

/// The hold covers both ports, but the Events follow-up has closed since. It
/// stays, so the applicant has to pick again.
#[sqlx::test(migrations = "../migrations")]
async fn reschedule_keeps_a_followup_inside_the_cutoff(pool: PgPool) {
    let t = TwoPorts::new(&pool).await;
    let quarter = TimeDelta::minutes(15);
    let in_hours = |hours| {
        (Utc::now() + TimeDelta::hours(hours))
            .duration_round_up(quarter)
            .unwrap()
    };
    let marketing = [t.f.role_id];
    let events = [t.events];
    let marketing_seat = [(t.f.director_id, t.f.role_id)];
    let events_seat = [(t.events_director, t.events)];
    let mut seeded = Vec::new();
    for (status, start, roles, seats) in [
        (Booking::Confirmed, in_hours(5), &events[..], &events_seat),
        (
            Booking::Confirmed,
            in_hours(48),
            &marketing[..],
            &marketing_seat,
        ),
        (Booking::Held, in_hours(72), &t.both()[..], &marketing_seat),
    ] {
        let start = start.to_rfc3339();
        let id = seed_booking(&pool, t.alex, status, &start, 15, roles, seats).await;
        seeded.push(id.unwrap());
    }
    let picked = BookingChoice {
        start: bookings(&pool, t.alex).await[2].2,
        role_ids: t.both().to_vec(),
        replaces_booking_id: Some(seeded[1]),
    };

    assert_confirm_taken(try_confirm(&pool, t.alex, &picked).await);

    let left: Vec<i64> = bookings(&pool, t.alex).await.iter().map(|b| b.0).collect();
    assert_eq!(left, seeded);
}

#[sqlx::test(migrations = "../migrations")]
async fn release_frees_the_slot(pool: PgPool) {
    let f = open_campaign(&pool).await;
    let other = another_applicant(&pool, &f).await;
    let main = book(&pool, f.application_id, &choice(WED_11_00, &[f.role_id])).await;
    let picked = moving(main, WED_10_00, &[f.role_id]);
    held(try_hold(&pool, f.application_id, &picked).await);

    // Going back twice is harmless, and never touches the confirmed interview.
    for _ in 0..2 {
        let mut tx = pool.begin().await.unwrap();
        release(f.application_id, &mut tx).await.unwrap();
        tx.commit().await.unwrap();
    }

    assert_eq!(
        bookings(&pool, f.application_id).await,
        [(main, "confirmed".into(), at(WED_11_00))]
    );
    held(try_hold(&pool, other, &choice(WED_10_00, &[f.role_id])).await);
}

/// The old interview stands until the new one is confirmed, and for good when
/// the new time turns out to be taken.
#[sqlx::test(migrations = "../migrations")]
async fn reschedule_swaps_atomically(pool: PgPool) {
    let f = open_campaign(&pool).await;
    let other = another_applicant(&pool, &f).await;
    let old = book(&pool, f.application_id, &choice(WED_10_00, &[f.role_id])).await;
    let picked = moving(old, WED_11_00, &[f.role_id]);

    let hold = held(try_hold(&pool, f.application_id, &picked).await);
    assert_eq!(
        bookings(&pool, f.application_id).await,
        [
            (old, "confirmed".into(), at(WED_10_00)),
            (hold.id, "held".into(), at(WED_11_00)),
        ]
    );

    let new = confirmed(try_confirm(&pool, f.application_id, &picked).await);
    assert_eq!(
        bookings(&pool, f.application_id).await,
        [(new.id, "confirmed".into(), at(WED_11_00))]
    );

    book(&pool, other, &choice(WED_10_00, &[f.role_id])).await;
    let back = moving(new.id, WED_10_00, &[f.role_id]);
    assert_confirm_taken(try_confirm(&pool, f.application_id, &back).await);
    assert_eq!(
        bookings(&pool, f.application_id).await,
        [(new.id, "confirmed".into(), at(WED_11_00))]
    );
}

#[sqlx::test(migrations = "../migrations")]
async fn cancel_frees_the_slot(pool: PgPool) {
    let f = open_campaign(&pool).await;
    let other = another_applicant(&pool, &f).await;
    let picked = choice(WED_10_00, &[f.role_id]);
    let booking = book(&pool, f.application_id, &picked).await;

    let not_theirs = try_cancel(&pool, other, booking).await;
    assert!(
        matches!(not_theirs, Err(ChaosError::NotFound)),
        "{not_theirs:?}"
    );
    let hold = held(try_hold(&pool, other, &choice(WED_11_00, &[f.role_id])).await);
    let not_confirmed = try_cancel(&pool, other, hold.id).await;
    assert!(
        matches!(not_confirmed, Err(ChaosError::NotFound)),
        "{not_confirmed:?}"
    );
    assert_eq!(count_rows(&pool, "interview_bookings").await, 2);

    try_cancel(&pool, f.application_id, booking).await.unwrap();

    assert_eq!(bookings(&pool, f.application_id).await, []);
    held(try_hold(&pool, other, &picked).await);
}

/// 10:00 was shown as covering both ports. Once Events is out, booking it
/// would quietly cover less than the applicant chose.
#[sqlx::test(migrations = "../migrations")]
async fn hold_rejects_when_a_shown_port_dropped_out(pool: PgPool) {
    let t = TwoPorts::new(&pool).await;
    reject_events(&pool, &t).await;

    assert_hold_taken(try_hold(&pool, t.alex, &choice(WED_10_00, &t.both())).await);
    assert_eq!(count_rows(&pool, "interview_bookings").await, 0);

    held(try_hold(&pool, t.alex, &choice(WED_10_00, &[t.f.role_id])).await);
}

/// The other campaign's booking isn't visible yet when this one is worked out,
/// and the campaign lock doesn't cover it, so the database has to refuse.
#[sqlx::test(migrations = "../migrations")]
async fn director_booked_in_other_campaign_is_conflict(pool: PgPool) {
    let here = open_campaign(&pool).await;
    let there = open_campaign(&pool).await;
    make_director(&pool, there.role_id, here.director_id).await;
    seed_weekly(
        &pool,
        there.campaign_id,
        here.director_id,
        WEDNESDAY,
        600,
        720,
    )
    .await
    .unwrap();

    let mut first = pool.begin().await.unwrap();
    let picked = choice(WED_10_00, &[there.role_id]);
    held(hold(there.application_id, &picked, &mut ids(), &mut first).await);

    let second = tokio::spawn({
        let (pool, picked) = (pool.clone(), choice(WED_10_00, &[here.role_id]));
        async move { try_hold(&pool, here.application_id, &picked).await }
    });
    wait_until_blocked(&pool).await;
    first.commit().await.unwrap();

    assert_hold_taken(second.await.unwrap());
    assert_eq!(bookings(&pool, here.application_id).await, []);
}

#[sqlx::test(migrations = "../migrations")]
async fn cancel_and_reschedule_refused_after_cutoff(pool: PgPool) {
    let f = open_campaign(&pool).await;
    let other = another_applicant(&pool, &f).await;
    let booking = book(&pool, f.application_id, &choice(WED_10_00, &[f.role_id])).await;
    let picked = moving(booking, WED_11_00, &[f.role_id]);
    held(try_hold(&pool, f.application_id, &picked).await);

    // The interview is years away; a cutoff of twenty years has passed.
    close_booking(&pool, f.campaign_id, 20 * 366 * 24).await;

    let refused = [
        try_cancel(&pool, f.application_id, booking).await.err(),
        try_hold(&pool, f.application_id, &picked).await.err(),
        try_confirm(&pool, f.application_id, &picked).await.err(),
    ];
    for error in refused {
        assert!(matches!(error, Some(ChaosError::Conflict(_))), "{error:?}");
    }
    assert_eq!(
        bookings(&pool, f.application_id).await[0],
        (booking, "confirmed".into(), at(WED_10_00))
    );
    // Nor can anyone book a time that has closed, though nobody has it.
    let free = choice(WED_10_30, &[f.role_id]);
    assert_hold_taken(try_hold(&pool, other, &free).await);

    // With no cutoff at all, an interview that has started still stays put.
    close_booking(&pool, f.campaign_id, 0).await;
    held(try_hold(&pool, other, &free).await);
    let started = book_started(&pool, other, f.role_id, f.director_id).await;
    let error = try_cancel(&pool, other, started).await.err();
    assert!(matches!(error, Some(ChaosError::Conflict(_))), "{error:?}");

    try_cancel(&pool, f.application_id, booking).await.unwrap();
}

#[sqlx::test(migrations = "../migrations")]
async fn leaving_interview_uncovers_only_that_port(pool: PgPool) {
    let t = TwoPorts::new(&pool).await;
    let booking = book(&pool, t.alex, &choice(WED_10_00, &t.both())).await;
    let other = book(
        &pool,
        t.f.application_id,
        &choice(WED_11_00, &[t.f.role_id]),
    )
    .await;

    drop_ports(&pool, t.f.campaign_id, t.alex, &[t.events]).await;
    assert_eq!(
        ports(&pool, booking).await,
        [(t.f.role_id, "confirmed".into())]
    );
    assert_eq!(
        panel(&pool, booking).await,
        [(t.f.director_id, t.f.role_id)],
        "the Events director is free again"
    );

    drop_ports(&pool, t.f.campaign_id, t.alex, &[t.f.role_id]).await;
    assert_eq!(bookings(&pool, t.alex).await, []);
    assert_eq!(panel(&pool, other).await.len(), 1, "someone else's booking");
}

#[sqlx::test(migrations = "../migrations")]
async fn shared_director_keeps_seat_for_remaining_port(pool: PgPool) {
    let t = TwoPorts::new(&pool).await;
    make_director(&pool, t.events, t.f.director_id).await;
    let booking = book(&pool, t.alex, &choice(WED_10_00, &t.both())).await;
    assert_eq!(
        panel(&pool, booking).await,
        [
            (t.f.director_id, t.f.role_id),
            (t.events_director, t.events)
        ]
    );

    drop_ports(&pool, t.f.campaign_id, t.alex, &[t.f.role_id]).await;

    assert_eq!(
        panel(&pool, booking).await,
        [(t.f.director_id, t.events), (t.events_director, t.events)]
    );
}

/// An interview counts as done once it starts, so it stays on record.
#[sqlx::test(migrations = "../migrations")]
async fn past_interview_survives_status_change(pool: PgPool) {
    let t = TwoPorts::new(&pool).await;
    let started = book_started(&pool, t.alex, t.f.role_id, t.f.director_id).await;
    book(&pool, t.alex, &choice(WED_12_00, &[t.events])).await;

    drop_ports(&pool, t.f.campaign_id, t.alex, &t.both()).await;

    let left: Vec<i64> = bookings(&pool, t.alex).await.iter().map(|b| b.0).collect();
    assert_eq!(left, [started]);
    assert_eq!(ports(&pool, started).await.len(), 1);
    assert_eq!(panel(&pool, started).await.len(), 1);
}
