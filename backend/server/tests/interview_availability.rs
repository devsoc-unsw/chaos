//! Phase 4.3: directors changing their hours, and what that does to the
//! interviews they are on.
//!
//! Like the booking tests, every save runs in a transaction of its own that is
//! committed whatever the outcome, so a refused one that left something behind
//! would show.

mod common;

use chrono::{DateTime, DurationRound, NaiveDate, TimeDelta, Utc};
use common::{
    another_applicant, at, bookings, choice, count_rows, ids, make_director, open_campaign, panel,
    seed_booking, seed_director, seed_weekly, wait_until_blocked, Booking, Fixture, WEDNESDAY,
    WED_10_00, WED_10_30, WED_11_00,
};
use server::models::error::ChaosError;
use server::models::interview::*;
use server::service::interview::{confirm, hold, load_interview_state, replace_availability};
use sqlx::PgPool;

const FRONTEND_URL: &str = "https://chaos.test";

fn range(start_minute: i16, end_minute: i16) -> MinuteRange {
    MinuteRange {
        start_minute,
        end_minute,
    }
}

/// Hours on Wednesdays only, not confirming any plan.
fn wednesdays(start_minute: i16, end_minute: i16) -> AvailabilityEdit {
    AvailabilityEdit {
        rules: vec![AvailabilityRule {
            weekday: WEDNESDAY,
            hours: range(start_minute, end_minute),
        }],
        overrides: vec![],
        plan_token: None,
    }
}

/// No hours at all, not confirming any plan.
fn no_hours() -> AvailabilityEdit {
    AvailabilityEdit {
        rules: vec![],
        overrides: vec![],
        plan_token: None,
    }
}

/// The same edit, confirming `plan`.
fn confirming(edit: &AvailabilityEdit, plan: &AvailabilityPlan) -> AvailabilityEdit {
    AvailabilityEdit {
        plan_token: Some(plan.token.clone()),
        ..edit.clone()
    }
}

async fn try_save(
    pool: &PgPool,
    campaign_id: i64,
    user_id: i64,
    edit: &AvailabilityEdit,
) -> Result<AvailabilityOutcome, ChaosError> {
    let mut tx = pool.begin().await.unwrap();
    let outcome = replace_availability(campaign_id, user_id, edit, FRONTEND_URL, &mut tx).await?;
    tx.commit().await.unwrap();
    Ok(outcome)
}

#[track_caller]
fn assert_saved(outcome: Result<AvailabilityOutcome, ChaosError>) {
    assert!(
        matches!(outcome, Ok(AvailabilityOutcome::Saved)),
        "{outcome:?}"
    );
}

#[track_caller]
fn plan(outcome: Result<AvailabilityOutcome, ChaosError>) -> AvailabilityPlan {
    match outcome.unwrap() {
        AvailabilityOutcome::NeedsConfirmation(plan) => plan,
        AvailabilityOutcome::Saved => panic!("saved without asking"),
    }
}

/// What a plan does: `(booking_id, effect)`, in order.
fn effects(plan: &AvailabilityPlan) -> Vec<(i64, EditEffect)> {
    plan.changes
        .iter()
        .map(|change| (change.interview.booking.id, change.effect))
        .collect()
}

/// A director's stored hours in the campaign.
async fn hours(
    pool: &PgPool,
    campaign_id: i64,
    user_id: i64,
) -> (Vec<AvailabilityRule>, Vec<AvailabilityOverride>) {
    let mut tx = pool.begin().await.unwrap();
    let (state, _) = load_interview_state(campaign_id, None, &mut tx)
        .await
        .unwrap();
    let director = state
        .directors
        .into_iter()
        .find(|director| director.user_id == user_id)
        .unwrap();
    (director.rules, director.overrides)
}

/// Every queued email, `(address, subject, body)`, in the order queued.
async fn emails(pool: &PgPool) -> Vec<(String, String, String)> {
    sqlx::query_as("SELECT recepient_email_address, subject, body FROM email_queue ORDER BY id")
        .fetch_all(pool)
        .await
        .unwrap()
}

async fn applicant_email(pool: &PgPool, application_id: i64) -> String {
    sqlx::query_scalar(
        "SELECT u.email FROM users u JOIN applications a ON a.user_id = u.id WHERE a.id = $1",
    )
    .bind(application_id)
    .fetch_one(pool)
    .await
    .unwrap()
}

/// A second director for Marketing, also free on Wednesday from 10:00 to 12:00.
async fn co_director(pool: &PgPool, f: &Fixture) -> i64 {
    let user_id = seed_director(pool, f.role_id).await;
    seed_weekly(pool, f.campaign_id, user_id, WEDNESDAY, 600, 720)
        .await
        .unwrap();
    user_id
}

/// Moves the campaign's interview period to the days around now, in UTC, with
/// every one of these directors free all the time.
async fn interview_now(pool: &PgPool, campaign_id: i64, director_ids: &[i64]) {
    sqlx::query(
        "UPDATE campaigns SET
           interview_period_starts_at = date_trunc('day', now()) - interval '1 day',
           interview_period_ends_at = date_trunc('day', now()) + interval '10 days',
           interview_timezone = 'UTC'
         WHERE id = $1",
    )
    .bind(campaign_id)
    .execute(pool)
    .await
    .unwrap();
    for &user_id in director_ids {
        for weekday in 0..7 {
            seed_weekly(pool, campaign_id, user_id, weekday, 0, 1440)
                .await
                .unwrap();
        }
    }
}

/// The first quarter of an hour that is at least `hours` from now.
fn in_hours(hours: i64) -> DateTime<Utc> {
    (Utc::now() + TimeDelta::hours(hours))
        .duration_round_up(TimeDelta::minutes(15))
        .unwrap()
}

/// Saving sends the whole form, so doing it again changes nothing, and nobody
/// else's hours, nor the director's own elsewhere, are touched.
#[sqlx::test(migrations = "../migrations")]
async fn replace_availability_is_idempotent(pool: PgPool) {
    let f = open_campaign(&pool).await;
    let lee = co_director(&pool, &f).await;
    let elsewhere = open_campaign(&pool).await;
    make_director(&pool, elsewhere.role_id, f.director_id).await;
    seed_weekly(&pool, elsewhere.campaign_id, f.director_id, 0, 540, 600)
        .await
        .unwrap();
    let kept = [
        (f.campaign_id, lee),
        (elsewhere.campaign_id, f.director_id),
        (elsewhere.campaign_id, elsewhere.director_id),
    ];
    let mut before = Vec::new();
    for (campaign_id, user_id) in kept {
        before.push(hours(&pool, campaign_id, user_id).await);
    }

    let day = |day| NaiveDate::from_ymd_opt(2030, 7, day).unwrap();
    let edit = AvailabilityEdit {
        rules: vec![
            AvailabilityRule {
                weekday: 0,
                hours: range(540, 600),
            },
            AvailabilityRule {
                weekday: WEDNESDAY,
                hours: range(600, 660),
            },
        ],
        overrides: vec![
            AvailabilityOverride {
                date: day(4),
                ranges: vec![],
            },
            AvailabilityOverride {
                date: day(5),
                ranges: vec![range(540, 600), range(840, 960)],
            },
        ],
        plan_token: None,
    };
    for _ in 0..2 {
        assert_saved(try_save(&pool, f.campaign_id, f.director_id, &edit).await);
        assert_eq!(
            hours(&pool, f.campaign_id, f.director_id).await,
            (edit.rules.clone(), edit.overrides.clone())
        );
        // A day off is one row; two ranges on a day are two.
        assert_eq!(
            count_rows(&pool, "interview_availability_overrides").await,
            3
        );
    }

    for ((campaign_id, user_id), before) in kept.into_iter().zip(before) {
        assert_eq!(hours(&pool, campaign_id, user_id).await, before);
    }
}

/// At 10:00 Lee is free and takes the seat; at 10:30 Lee is on the panel
/// already, so it just shrinks. Neither applicant is told.
#[sqlx::test(migrations = "../migrations")]
async fn edit_swaps_panel_member_keeping_the_time(pool: PgPool) {
    let f = open_campaign(&pool).await;
    let lee = co_director(&pool, &f).await;
    let other = another_applicant(&pool, &f).await;
    let alone = f
        .book(&pool, f.application_id, WED_10_00, 30, &[f.director_id])
        .await
        .unwrap();
    let together = f
        .book(&pool, other, WED_10_30, 30, &[f.director_id, lee])
        .await
        .unwrap();

    let edit = wednesdays(660, 720);
    let preview = plan(try_save(&pool, f.campaign_id, f.director_id, &edit).await);
    let lees_seat = PanelSeat {
        user_id: lee,
        campaign_role_id: f.role_id,
    };
    assert_eq!(
        effects(&preview),
        [
            (alone, EditEffect::Swap(lees_seat)),
            (together, EditEffect::Leave)
        ]
    );
    assert_eq!(
        panel(&pool, alone).await,
        [(f.director_id, f.role_id)],
        "a preview changes nothing"
    );

    let edit = confirming(&edit, &preview);
    assert_saved(try_save(&pool, f.campaign_id, f.director_id, &edit).await);

    assert_eq!(
        bookings(&pool, f.application_id).await,
        [(alone, "confirmed".into(), at(WED_10_00))]
    );
    assert_eq!(panel(&pool, alone).await, [(lee, f.role_id)]);
    assert_eq!(panel(&pool, together).await, [(lee, f.role_id)]);
    assert_eq!(
        hours(&pool, f.campaign_id, f.director_id).await.0,
        edit.rules
    );

    let queued = emails(&pool).await;
    assert_eq!(queued.len(), 1, "{queued:#?}");
    let (address, _, body) = &queued[0];
    assert_eq!(*address, format!("user{lee}@example.com"));
    assert!(
        body.contains("Wednesday 3 July 2030 at 10:00 AM (Australia/Sydney)"),
        "{body}"
    );
}

#[sqlx::test(migrations = "../migrations")]
async fn edit_cancels_unswappable_booking_and_queues_email(pool: PgPool) {
    let f = open_campaign(&pool).await;
    let other = another_applicant(&pool, &f).await;
    let cancelled = f
        .book(&pool, f.application_id, WED_10_00, 30, &[f.director_id])
        .await
        .unwrap();
    let kept = f
        .book(&pool, other, WED_11_00, 30, &[f.director_id])
        .await
        .unwrap();

    let edit = wednesdays(660, 720);
    let preview = plan(try_save(&pool, f.campaign_id, f.director_id, &edit).await);
    assert_eq!(effects(&preview), [(cancelled, EditEffect::Rebook)]);
    assert_eq!(emails(&pool).await, [], "a preview emails nobody");

    let edit = confirming(&edit, &preview);
    assert_saved(try_save(&pool, f.campaign_id, f.director_id, &edit).await);

    assert_eq!(bookings(&pool, f.application_id).await, []);
    assert_eq!(panel(&pool, kept).await, [(f.director_id, f.role_id)]);
    let queued = emails(&pool).await;
    assert_eq!(queued.len(), 1, "{queued:#?}");
    let (address, _, body) = &queued[0];
    assert_eq!(*address, applicant_email(&pool, f.application_id).await);
    let link = format!("{FRONTEND_URL}/application/{}/interview", f.application_id);
    assert!(body.contains(&link), "{body}");
    assert!(
        body.contains("Wednesday 3 July 2030 at 10:00 AM (Australia/Sydney)"),
        "{body}"
    );
    // Applicants never learn who interviews them.
    assert!(!body.contains(&format!("User {}", f.director_id)), "{body}");
}

/// A hold isn't a promise yet, so it goes without asking, and confirming it
/// says the time is taken.
#[sqlx::test(migrations = "../migrations")]
async fn edit_releases_conflicting_hold(pool: PgPool) {
    let f = open_campaign(&pool).await;
    let other = another_applicant(&pool, &f).await;
    f.hold(&pool, f.application_id, WED_10_00, 30, &[f.director_id])
        .await
        .unwrap();
    f.hold(&pool, other, WED_11_00, 30, &[f.director_id])
        .await
        .unwrap();

    let edit = wednesdays(660, 720);
    assert_saved(try_save(&pool, f.campaign_id, f.director_id, &edit).await);

    assert_eq!(bookings(&pool, f.application_id).await, []);
    assert_eq!(bookings(&pool, other).await.len(), 1, "not in the way");
    assert_eq!(emails(&pool).await, []);
    let mut tx = pool.begin().await.unwrap();
    let picked = choice(WED_10_00, &[f.role_id]);
    let outcome = confirm(f.application_id, &picked, &mut ids(), &mut tx).await;
    assert!(matches!(outcome, Ok(ConfirmOutcome::Taken)), "{outcome:?}");
}

#[sqlx::test(migrations = "../migrations")]
async fn edit_refuses_when_plan_changed_since_preview(pool: PgPool) {
    let f = open_campaign(&pool).await;
    let lee = co_director(&pool, &f).await;
    let booking = f
        .book(&pool, f.application_id, WED_10_00, 30, &[f.director_id])
        .await
        .unwrap();
    let edit = wednesdays(660, 720);
    let preview = plan(try_save(&pool, f.campaign_id, f.director_id, &edit).await);

    // Someone else's passing hold is released by the edit, but isn't in the plan.
    let other = another_applicant(&pool, &f).await;
    f.hold(&pool, other, WED_10_30, 30, &[f.director_id])
        .await
        .unwrap();
    let again = plan(try_save(&pool, f.campaign_id, f.director_id, &edit).await);
    assert_eq!(again.token, preview.token);
    assert_eq!(effects(&again), effects(&preview));

    // Lee, who was to take the seat, gets an interview at that time.
    let third = another_applicant(&pool, &f).await;
    f.book(&pool, third, WED_10_00, 30, &[lee]).await.unwrap();
    let stale = confirming(&edit, &preview);
    let changed = plan(try_save(&pool, f.campaign_id, f.director_id, &stale).await);

    assert_eq!(effects(&changed), [(booking, EditEffect::Rebook)]);
    assert_ne!(changed.token, preview.token);
    assert_eq!(panel(&pool, booking).await, [(f.director_id, f.role_id)]);
    assert_eq!(bookings(&pool, other).await.len(), 1, "the hold stays");
    assert_eq!(
        hours(&pool, f.campaign_id, f.director_id).await.0,
        wednesdays(600, 720).rules
    );
    assert_eq!(emails(&pool).await, []);
}

#[sqlx::test(migrations = "../migrations")]
async fn edit_inside_freeze_allows_swap_refuses_rebook(pool: PgPool) {
    let f = open_campaign(&pool).await;
    let lee = co_director(&pool, &f).await;
    interview_now(&pool, f.campaign_id, &[f.director_id, lee]).await;
    let soon = in_hours(23);
    f.book(
        &pool,
        f.application_id,
        &soon.to_rfc3339(),
        30,
        &[f.director_id],
    )
    .await
    .unwrap();

    // Lee can take over, however late.
    let preview = plan(try_save(&pool, f.campaign_id, f.director_id, &no_hours()).await);
    let edit = confirming(&no_hours(), &preview);
    assert_saved(try_save(&pool, f.campaign_id, f.director_id, &edit).await);

    // Nobody can take over from Lee, and it is too late to ask the applicant.
    let error = try_save(&pool, f.campaign_id, lee, &no_hours()).await.err();
    assert!(matches!(error, Some(ChaosError::Conflict(_))), "{error:?}");
    assert_eq!(bookings(&pool, f.application_id).await.len(), 1);
    assert_ne!(hours(&pool, f.campaign_id, lee).await.0, []);

    // More than a day ahead, the applicant can still be asked.
    sqlx::query("DELETE FROM interview_bookings")
        .execute(&pool)
        .await
        .unwrap();
    let later = in_hours(25).to_rfc3339();
    let booking = f
        .book(&pool, f.application_id, &later, 30, &[lee])
        .await
        .unwrap();
    let preview = plan(try_save(&pool, f.campaign_id, lee, &no_hours()).await);
    assert_eq!(effects(&preview), [(booking, EditEffect::Rebook)]);
}

/// Whichever comes first, the other one waits for it and then sees it.
#[sqlx::test(migrations = "../migrations")]
async fn concurrent_edit_and_hold_never_leaves_booking_outside_availability(pool: PgPool) {
    let f = open_campaign(&pool).await;
    let (campaign_id, director_id, application_id) =
        (f.campaign_id, f.director_id, f.application_id);
    let picked = choice(WED_10_00, &[f.role_id]);

    // The applicant is booking when the edit arrives.
    let mut booking = pool.begin().await.unwrap();
    let outcome = confirm(application_id, &picked, &mut ids(), &mut booking).await;
    assert!(
        matches!(outcome, Ok(ConfirmOutcome::Confirmed(_))),
        "{outcome:?}"
    );
    let saving = tokio::spawn({
        let pool = pool.clone();
        async move { try_save(&pool, campaign_id, director_id, &wednesdays(660, 720)).await }
    });
    wait_until_blocked(&pool).await;
    booking.commit().await.unwrap();
    let preview = plan(saving.await.unwrap());
    assert_eq!(preview.changes[0].effect, EditEffect::Rebook);

    // The edit is being saved when another applicant arrives.
    let other = another_applicant(&pool, &f).await;
    let mut saving = pool.begin().await.unwrap();
    let edit = confirming(&wednesdays(660, 720), &preview);
    let outcome =
        replace_availability(campaign_id, director_id, &edit, FRONTEND_URL, &mut saving).await;
    assert_saved(outcome);
    let holding = tokio::spawn({
        let pool = pool.clone();
        async move {
            let mut tx = pool.begin().await.unwrap();
            let outcome = hold(other, &picked, &mut ids(), &mut tx).await;
            tx.commit().await.unwrap();
            outcome
        }
    });
    wait_until_blocked(&pool).await;
    saving.commit().await.unwrap();
    let outcome = holding.await.unwrap();
    assert!(matches!(outcome, Ok(HoldOutcome::Taken)), "{outcome:?}");
    assert_eq!(count_rows(&pool, "interview_bookings").await, 0);
}

#[sqlx::test(migrations = "../migrations")]
async fn edit_with_no_affected_booking_saves_at_once(pool: PgPool) {
    let f = open_campaign(&pool).await;
    let booking = f
        .book(&pool, f.application_id, WED_10_00, 30, &[f.director_id])
        .await
        .unwrap();

    // Hours are set per campaign, so an interview elsewhere isn't affected.
    let elsewhere = open_campaign(&pool).await;
    make_director(&pool, elsewhere.role_id, f.director_id).await;
    let other = elsewhere
        .book(
            &pool,
            elsewhere.application_id,
            WED_11_00,
            30,
            &[f.director_id],
        )
        .await
        .unwrap();

    let edit = wednesdays(600, 630);
    assert_saved(try_save(&pool, f.campaign_id, f.director_id, &edit).await);

    assert_eq!(
        hours(&pool, f.campaign_id, f.director_id).await.0,
        edit.rules
    );
    assert_eq!(panel(&pool, booking).await, [(f.director_id, f.role_id)]);
    assert_eq!(panel(&pool, other).await.len(), 1);
    assert_eq!(emails(&pool).await, []);
}

/// One save is refused before it writes anything. The other fails halfway: Lee
/// is booked by another campaign, which this one's lock doesn't stop, just as
/// they are to take the seat.
#[sqlx::test(migrations = "../migrations")]
async fn failed_save_changes_nothing(pool: PgPool) {
    let f = open_campaign(&pool).await;
    let lee = co_director(&pool, &f).await;
    let elsewhere = open_campaign(&pool).await;
    make_director(&pool, elsewhere.role_id, lee).await;
    let booking = f
        .book(&pool, f.application_id, WED_10_00, 30, &[f.director_id])
        .await
        .unwrap();
    let before = hours(&pool, f.campaign_id, f.director_id).await;

    let off_the_grid = wednesdays(600, 725);
    let error = try_save(&pool, f.campaign_id, f.director_id, &off_the_grid)
        .await
        .err();
    assert!(
        matches!(error, Some(ChaosError::BadRequestWithMessage(_))),
        "{error:?}"
    );

    let edit = wednesdays(660, 720);
    let preview = plan(try_save(&pool, f.campaign_id, f.director_id, &edit).await);
    let edit = confirming(&edit, &preview);
    let mut booking_lee = pool.begin().await.unwrap();
    let seeded = sqlx::query(
        "WITH booking AS (
           INSERT INTO interview_bookings
             (id, campaign_id, application_id, during, status, booked_by)
           VALUES (1, $1, $2, tstzrange($3, $3 + interval '30 minutes'), 'confirmed', 'applicant')
           RETURNING id, during
         ), port AS (
           INSERT INTO interview_booking_roles
             (booking_id, application_id, campaign_role_id, status)
           VALUES (1, $2, $4, 'confirmed')
         )
         INSERT INTO interview_booking_panel (booking_id, user_id, campaign_role_id, during)
         SELECT id, $5, $4, during FROM booking",
    )
    .bind(elsewhere.campaign_id)
    .bind(elsewhere.application_id)
    .bind(at(WED_10_00))
    .bind(elsewhere.role_id)
    .bind(lee)
    .execute(&mut *booking_lee)
    .await;
    seeded.unwrap();
    let saving = tokio::spawn({
        let pool = pool.clone();
        async move { try_save(&pool, f.campaign_id, f.director_id, &edit).await }
    });
    wait_until_blocked(&pool).await;
    booking_lee.commit().await.unwrap();
    let error = saving.await.unwrap().err();
    assert!(matches!(error, Some(ChaosError::Conflict(_))), "{error:?}");

    assert_eq!(hours(&pool, f.campaign_id, f.director_id).await, before);
    assert_eq!(panel(&pool, booking).await, [(f.director_id, f.role_id)]);
    assert_eq!(emails(&pool).await, []);
}

/// It is on record as it happened, and would otherwise block the save.
#[sqlx::test(migrations = "../migrations")]
async fn edit_leaves_a_started_interview_alone(pool: PgPool) {
    let f = open_campaign(&pool).await;
    interview_now(&pool, f.campaign_id, &[f.director_id]).await;
    let start = (Utc::now() - TimeDelta::minutes(5)).to_rfc3339();
    let started = seed_booking(
        &pool,
        f.application_id,
        Booking::Confirmed,
        &start,
        60,
        &[f.role_id],
        &[(f.director_id, f.role_id)],
    )
    .await
    .unwrap();

    assert_saved(try_save(&pool, f.campaign_id, f.director_id, &no_hours()).await);
    assert_eq!(panel(&pool, started).await, [(f.director_id, f.role_id)]);
}

#[sqlx::test(migrations = "../migrations")]
async fn only_a_director_of_the_campaign_has_hours(pool: PgPool) {
    let f = open_campaign(&pool).await;
    let elsewhere = open_campaign(&pool).await;

    let edit = wednesdays(600, 720);
    let error = try_save(&pool, f.campaign_id, elsewhere.director_id, &edit)
        .await
        .err();

    assert!(
        matches!(&error, Some(ChaosError::BadRequestWithMessage(why)) if why.starts_with("Only directors")),
        "{error:?}"
    );
    assert_eq!(count_rows(&pool, "interview_availability_rules").await, 2);
}
