//! Phase 4.1: loading a campaign's interview state, and the campaign lock.

mod common;

use axum::body::to_bytes;
use axum::http::StatusCode;
use axum::response::IntoResponse;
use chrono::{DateTime, Utc};
use common::{
    applicant, assert_violation, count_rows, expire_hold, make_director, seed_application,
    seed_booking, seed_campaign, seed_director, seed_role, seed_user, seed_weekly, Booking,
    Fixture, EXCLUSION_VIOLATION, WED_10_00, WED_11_00, WED_12_00,
};
use server::models::application::ApplicationStatus;
use server::models::error::ChaosError;
use server::models::interview::*;
use server::service::interview::{load_interview_state, with_campaign_lock};
use sqlx::PgPool;

/// Parses an RFC 3339 time.
fn at(time: &str) -> DateTime<Utc> {
    time.parse().unwrap()
}

/// A span of time between two RFC 3339 times.
fn range(starts_at: &str, ends_at: &str) -> TimeRange {
    TimeRange {
        starts_at: at(starts_at),
        ends_at: at(ends_at),
    }
}

/// Inserts one availability override row; `None` means unavailable all day.
async fn seed_override(
    pool: &PgPool,
    campaign_id: i64,
    user_id: i64,
    date: &str,
    minutes: Option<(i16, i16)>,
) {
    sqlx::query(
        "INSERT INTO interview_availability_overrides
           (campaign_id, user_id, on_date, start_minute, end_minute)
         VALUES ($1, $2, $3::date, $4, $5)",
    )
    .bind(campaign_id)
    .bind(user_id)
    .bind(date)
    .bind(minutes.map(|(start, _)| start))
    .bind(minutes.map(|(_, end)| end))
    .execute(pool)
    .await
    .unwrap();
}

/// Loads in a transaction of its own.
async fn load(
    pool: &PgPool,
    campaign_id: i64,
    application_id: Option<i64>,
) -> Result<(InterviewState, Option<InterviewApplication>), ChaosError> {
    let mut tx = pool.begin().await.unwrap();
    load_interview_state(campaign_id, application_id, &mut tx).await
}

/// Takes and releases the campaign's lock, which purges expired holds.
async fn lock_and_commit(pool: &PgPool, campaign_id: i64) {
    let mut tx = pool.begin().await.unwrap();
    with_campaign_lock(campaign_id, &mut tx).await.unwrap();
    tx.commit().await.unwrap();
}

/// However many roles, directors and bookings there are, the connection runs
/// one statement, once.
#[sqlx::test(migrations = "../migrations")]
async fn load_issues_one_query(pool: PgPool) {
    let f = Fixture::new(&pool).await;
    let events = seed_role(&pool, f.campaign_id, "Events").await;
    for _ in 0..3 {
        seed_director(&pool, events).await;
    }
    f.book(&pool, f.application_id, WED_10_00, 30, &[f.director_id])
        .await
        .unwrap();

    let mut tx = pool.begin().await.unwrap();
    // Statements already prepared on this pooled connection aren't the load's.
    sqlx::raw_sql("DEALLOCATE ALL")
        .execute(&mut *tx)
        .await
        .unwrap();
    load_interview_state(f.campaign_id, Some(f.application_id), &mut tx)
        .await
        .unwrap();

    // Every statement sqlx runs is prepared on the connection, and Postgres
    // counts how often each one was planned to run.
    let runs: Vec<(String, i64)> = sqlx::query_as(
        "SELECT statement, generic_plans + custom_plans FROM pg_prepared_statements
         WHERE statement NOT LIKE '%pg_prepared_statements%'",
    )
    .fetch_all(&mut *tx)
    .await
    .unwrap();
    assert_eq!(runs.len(), 1, "{runs:#?}");
    assert_eq!(runs[0].1, 1, "the statement ran once");
}

#[sqlx::test(migrations = "../migrations")]
async fn load_includes_rules_overrides_bookings_and_roles(pool: PgPool) {
    let campaign_id = seed_campaign(&pool).await;
    sqlx::query(
        "UPDATE campaigns SET
           interview_period_starts_at = '2030-07-01T00:00:00Z',
           interview_period_ends_at = '2030-07-15T00:00:00Z',
           interview_timezone = 'Australia/Sydney',
           interview_duration_minutes = 30,
           interview_followup_minutes = 45,
           max_roles_per_interview = 2,
           interview_min_times_offered = 7,
           interview_booking_closes_hours_before = 48
         WHERE id = $1",
    )
    .bind(campaign_id)
    .execute(&pool)
    .await
    .unwrap();

    // Sam directs both roles, Lee only Events, and nobody directs Design.
    let marketing = seed_role(&pool, campaign_id, "Marketing").await;
    let events = seed_role(&pool, campaign_id, "Events").await;
    let design = seed_role(&pool, campaign_id, "Design").await;
    let sam = seed_director(&pool, marketing).await;
    make_director(&pool, events, sam).await;
    let lee = seed_director(&pool, events).await;
    sqlx::query("UPDATE campaign_roles SET interview_directors_attend = 'all' WHERE id = $1")
        .bind(events)
        .execute(&pool)
        .await
        .unwrap();

    seed_weekly(&pool, campaign_id, sam, 2, 780, 1020)
        .await
        .unwrap();
    seed_weekly(&pool, campaign_id, sam, 2, 540, 720)
        .await
        .unwrap();
    seed_weekly(&pool, campaign_id, sam, 0, 540, 600)
        .await
        .unwrap();
    seed_override(&pool, campaign_id, sam, "2030-07-04", Some((900, 960))).await;
    seed_override(&pool, campaign_id, sam, "2030-07-04", Some((600, 660))).await;
    seed_override(&pool, campaign_id, sam, "2030-07-03", None).await;

    // Hours set for another campaign are not this campaign's.
    let elsewhere = seed_campaign(&pool).await;
    seed_weekly(&pool, elsewhere, sam, 4, 540, 600)
        .await
        .unwrap();
    seed_override(&pool, elsewhere, sam, "2030-07-05", None).await;

    let user_id = seed_user(&pool).await;
    let application_id = seed_application(
        &pool,
        campaign_id,
        user_id,
        &[(marketing, 60), (events, 40)],
    )
    .await;
    sqlx::query(
        "UPDATE application_roles SET role_status = 'Interview'
         WHERE application_id = $1 AND campaign_role_id = $2",
    )
    .bind(application_id)
    .bind(marketing)
    .execute(&pool)
    .await
    .unwrap();
    let confirmed = seed_booking(
        &pool,
        application_id,
        Booking::Confirmed,
        WED_11_00,
        30,
        &[marketing, events],
        &[(sam, marketing), (lee, events)],
    )
    .await
    .unwrap();
    let held = seed_booking(
        &pool,
        application_id,
        Booking::Held,
        WED_10_00,
        15,
        &[marketing],
        &[(sam, marketing)],
    )
    .await
    .unwrap();
    // Another applicant's booking fills Lee's time, but isn't this applicant's.
    let other = applicant(&pool, campaign_id, events).await;
    seed_booking(
        &pool,
        other,
        Booking::Confirmed,
        WED_12_00,
        30,
        &[events],
        &[(lee, events)],
    )
    .await
    .unwrap();

    let (state, application) = load(&pool, campaign_id, Some(application_id))
        .await
        .unwrap();

    let settings = &state.settings;
    assert_eq!(settings.period_starts_at, Some(at("2030-07-01T00:00:00Z")));
    assert_eq!(settings.period_ends_at, Some(at("2030-07-15T00:00:00Z")));
    assert_eq!(settings.timezone.as_deref(), Some("Australia/Sydney"));
    assert_eq!(settings.duration_minutes, Some(30));
    assert_eq!(settings.followup_minutes, 45);
    assert_eq!(settings.max_roles_per_interview, Some(2));
    assert_eq!(settings.min_times_offered, 7);
    assert_eq!(settings.booking_closes_hours_before, 48);

    let roles: Vec<_> = state
        .roles
        .iter()
        .map(|role| {
            (
                role.campaign_role_id,
                role.directors_attend,
                role.director_ids.clone(),
            )
        })
        .collect();
    assert_eq!(
        roles,
        [
            (marketing, DirectorsAttend::One, vec![sam]),
            (events, DirectorsAttend::All, vec![sam, lee]),
            (design, DirectorsAttend::One, vec![]),
        ]
    );

    let first = range("2030-07-03T00:00:00Z", "2030-07-03T00:15:00Z");
    let second = range("2030-07-03T01:00:00Z", "2030-07-03T01:30:00Z");
    let third = range("2030-07-03T02:00:00Z", "2030-07-03T02:30:00Z");
    let hours = |start_minute, end_minute| MinuteRange {
        start_minute,
        end_minute,
    };
    let rule = |weekday, start, end| AvailabilityRule {
        weekday,
        hours: hours(start, end),
    };
    let [s, l] = state.directors.as_slice() else {
        panic!("each director once: {:#?}", state.directors);
    };
    assert_eq!((s.user_id, l.user_id), (sam, lee));
    assert_eq!(
        s.rules,
        [rule(0, 540, 600), rule(2, 540, 720), rule(2, 780, 1020)]
    );
    assert_eq!(
        s.overrides,
        [
            AvailabilityOverride {
                date: "2030-07-03".parse().unwrap(),
                ranges: vec![],
            },
            AvailabilityOverride {
                date: "2030-07-04".parse().unwrap(),
                ranges: vec![hours(600, 660), hours(900, 960)],
            },
        ]
    );
    assert_eq!(s.booked, [first, second]);
    assert!(l.rules.is_empty() && l.overrides.is_empty());
    assert_eq!(l.booked, [second, third]);

    let application = application.expect("the application was asked for");
    assert_eq!(application.application_id, application_id);
    let [a, b] = application.roles.as_slice() else {
        panic!("two roles: {:#?}", application.roles);
    };
    assert_eq!(
        (a.campaign_role_id, a.preference_percentage),
        (marketing, 60)
    );
    assert!(matches!(a.status, ApplicationStatus::Interview));
    assert_eq!((b.campaign_role_id, b.preference_percentage), (events, 40));
    assert!(matches!(b.status, ApplicationStatus::Pending));
    let [h, c] = application.bookings.as_slice() else {
        panic!("two bookings: {:#?}", application.bookings);
    };
    assert_eq!((h.id, h.time), (held, first));
    assert!(matches!(h.state, BookingState::Held { expires_at } if expires_at > Utc::now()));
    assert_eq!(h.campaign_role_ids, [marketing]);
    assert_eq!((c.id, c.time), (confirmed, second));
    assert_eq!(c.state, BookingState::Confirmed);
    assert_eq!(c.campaign_role_ids, [marketing, events]);

    // Without an application there is none, and one from another campaign, or a
    // campaign that doesn't exist, is not found.
    let (_, none) = load(&pool, campaign_id, None).await.unwrap();
    assert!(none.is_none());
    for (campaign_id, application_id) in [(elsewhere, Some(application_id)), (-1, None)] {
        let error = load(&pool, campaign_id, application_id).await.unwrap_err();
        assert!(matches!(error, ChaosError::NotFound), "{error:?}");
    }
}

#[sqlx::test(migrations = "../migrations")]
async fn load_ignores_expired_holds(pool: PgPool) {
    let f = Fixture::new(&pool).await;
    let hold = f
        .hold(&pool, f.application_id, WED_10_00, 30, &[f.director_id])
        .await
        .unwrap();

    let (state, application) = load(&pool, f.campaign_id, Some(f.application_id))
        .await
        .unwrap();
    assert_eq!(state.directors[0].booked.len(), 1, "a live hold counts");
    assert_eq!(application.unwrap().bookings.len(), 1);

    expire_hold(&pool, hold).await;
    let (state, application) = load(&pool, f.campaign_id, Some(f.application_id))
        .await
        .unwrap();
    assert!(state.directors[0].booked.is_empty());
    assert!(application.unwrap().bookings.is_empty());
    assert_eq!(
        count_rows(&pool, "interview_bookings").await,
        1,
        "loading deletes nothing"
    );
}

/// Only expired holds go, and one that another transaction is using is left to
/// it rather than waited for.
#[sqlx::test(migrations = "../migrations")]
async fn expired_holds_are_purged_under_the_lock(pool: PgPool) {
    let f = Fixture::new(&pool).await;
    let confirmed = f
        .book(&pool, f.application_id, WED_10_00, 30, &[f.director_id])
        .await
        .unwrap();
    let expired = f
        .hold(&pool, f.application_id, WED_11_00, 30, &[f.director_id])
        .await
        .unwrap();
    let other = f.another_application(&pool).await;
    let live = f
        .hold(&pool, other, WED_12_00, 30, &[f.director_id])
        .await
        .unwrap();
    expire_hold(&pool, expired).await;

    let remaining = || async {
        sqlx::query_scalar::<_, i64>("SELECT id FROM interview_bookings ORDER BY id")
            .fetch_all(&pool)
            .await
            .unwrap()
    };

    let mut busy = pool.begin().await.unwrap();
    sqlx::query("SELECT 1 FROM interview_bookings WHERE id = $1 FOR UPDATE")
        .bind(expired)
        .execute(&mut *busy)
        .await
        .unwrap();
    lock_and_commit(&pool, f.campaign_id).await;
    assert_eq!(remaining().await, [confirmed, expired, live]);
    busy.rollback().await.unwrap();

    lock_and_commit(&pool, f.campaign_id).await;
    assert_eq!(remaining().await, [confirmed, live]);
    assert_eq!(count_rows(&pool, "interview_booking_panel").await, 2);
}

#[sqlx::test(migrations = "../migrations")]
async fn load_includes_bookings_from_other_campaigns(pool: PgPool) {
    let here = Fixture::new(&pool).await;
    let there = Fixture::new(&pool).await;
    make_director(&pool, here.role_id, there.director_id).await;
    there
        .book(
            &pool,
            there.application_id,
            WED_10_00,
            30,
            &[there.director_id],
        )
        .await
        .unwrap();
    let other = there.another_application(&pool).await;
    there
        .hold(&pool, other, WED_11_00, 30, &[there.director_id])
        .await
        .unwrap();

    let (state, _) = load(&pool, here.campaign_id, None).await.unwrap();

    let shared = state
        .directors
        .iter()
        .find(|director| director.user_id == there.director_id)
        .expect("the shared director");
    assert_eq!(
        shared.booked,
        [
            range("2030-07-03T00:00:00Z", "2030-07-03T00:30:00Z"),
            range("2030-07-03T01:00:00Z", "2030-07-03T01:30:00Z"),
        ]
    );
    assert_eq!(state.roles.len(), 1, "only this campaign's roles");
}

#[sqlx::test(migrations = "../migrations")]
async fn expired_hold_in_another_campaign_never_blocks(pool: PgPool) {
    let here = Fixture::new(&pool).await;
    let there = Fixture::new(&pool).await;
    make_director(&pool, here.role_id, there.director_id).await;
    let hold = there
        .hold(
            &pool,
            there.application_id,
            WED_10_00,
            30,
            &[there.director_id],
        )
        .await
        .unwrap();
    expire_hold(&pool, hold).await;

    let panel = [(there.director_id, here.role_id)];
    let roles = [here.role_id];
    let blocked = seed_booking(
        &pool,
        here.application_id,
        Booking::Confirmed,
        WED_10_00,
        30,
        &roles,
        &panel,
    )
    .await;
    assert_violation(blocked, EXCLUSION_VIOLATION);

    lock_and_commit(&pool, here.campaign_id).await;

    seed_booking(
        &pool,
        here.application_id,
        Booking::Confirmed,
        WED_10_00,
        30,
        &roles,
        &panel,
    )
    .await
    .expect("the expired hold is gone");
}

/// A second transaction waits for the campaign's lock, then gives up with a
/// 409. Other campaigns aren't held up. Takes the 5 seconds of the timeout.
#[sqlx::test(migrations = "../migrations")]
async fn lock_wait_times_out_as_conflict(pool: PgPool) {
    let campaign_id = seed_campaign(&pool).await;
    let other_campaign_id = seed_campaign(&pool).await;
    let mut holder = pool.begin().await.unwrap();
    with_campaign_lock(campaign_id, &mut holder).await.unwrap();

    lock_and_commit(&pool, other_campaign_id).await;

    let mut waiter = pool.begin().await.unwrap();
    let error = with_campaign_lock(campaign_id, &mut waiter)
        .await
        .expect_err("the lock is taken");
    assert!(matches!(error, ChaosError::Conflict(_)), "{error:?}");
    let response = error.into_response();
    assert_eq!(response.status(), StatusCode::CONFLICT);
    let body = to_bytes(response.into_body(), 1024).await.unwrap();
    let body = String::from_utf8(body.to_vec()).unwrap();
    assert!(body.contains("try again"), "{body}");
    waiter.rollback().await.unwrap();

    holder.commit().await.unwrap();
    lock_and_commit(&pool, campaign_id).await;
}
