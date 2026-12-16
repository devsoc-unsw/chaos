//! Phase 1: the interview scheduling schema enforces its invariants itself,
//! so no code path can double-book an interviewer or leave orphaned rows.

mod common;

use common::{
    assert_violation, count_rows, seed_application, seed_booking, seed_campaign, seed_director,
    seed_role, seed_user, seed_weekly, Booking, CHECK_VIOLATION, EXCLUSION_VIOLATION,
    FOREIGN_KEY_VIOLATION, UNIQUE_VIOLATION,
};
use sqlx::PgPool;

/// Wednesday 3 July 2030, in Sydney time.
const WED_10_00: &str = "2030-07-03 10:00+10";
const WED_10_15: &str = "2030-07-03 10:15+10";
const WED_10_30: &str = "2030-07-03 10:30+10";
const WED_11_00: &str = "2030-07-03 11:00+10";

/// A campaign with one role, one director and one applicant for that role.
struct Fixture {
    campaign_id: i64,
    role_id: i64,
    director_id: i64,
    application_id: i64,
}

impl Fixture {
    async fn new(pool: &PgPool) -> Self {
        let campaign_id = seed_campaign(pool).await;
        let role_id = seed_role(pool, campaign_id, "Marketing").await;
        let director_id = seed_director(pool, role_id).await;
        let application_id = applicant(pool, campaign_id, role_id).await;
        Self {
            campaign_id,
            role_id,
            director_id,
            application_id,
        }
    }

    /// Another applicant for this fixture's role.
    async fn another_application(&self, pool: &PgPool) -> i64 {
        applicant(pool, self.campaign_id, self.role_id).await
    }

    /// A confirmed booking for `application_id` covering the role, interviewed
    /// by `panel` (users of this fixture's role).
    async fn book(
        &self,
        pool: &PgPool,
        application_id: i64,
        start: &str,
        minutes: i32,
        panel: &[i64],
    ) -> Result<i64, sqlx::Error> {
        let panel: Vec<(i64, i64)> = panel.iter().map(|&user| (user, self.role_id)).collect();
        seed_booking(
            pool,
            application_id,
            Booking::Confirmed,
            start,
            minutes,
            &[self.role_id],
            &panel,
        )
        .await
    }
}

/// A new user's application to `role_id` only.
async fn applicant(pool: &PgPool, campaign_id: i64, role_id: i64) -> i64 {
    let user_id = seed_user(pool).await;
    seed_application(pool, campaign_id, user_id, &[(role_id, 100)]).await
}

#[sqlx::test(migrations = "../migrations")]
async fn directors_attend_defaults_to_one(pool: PgPool) {
    let campaign_id = seed_campaign(&pool).await;
    let role_id = seed_role(&pool, campaign_id, "Marketing").await;

    let (attend,): (String,) =
        sqlx::query_as("SELECT interview_directors_attend FROM campaign_roles WHERE id = $1")
            .bind(role_id)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(attend, "one");

    let invalid =
        sqlx::query("UPDATE campaign_roles SET interview_directors_attend = 'some' WHERE id = $1")
            .bind(role_id)
            .execute(&pool)
            .await;
    assert_violation(invalid, CHECK_VIOLATION);
}

#[sqlx::test(migrations = "../migrations")]
async fn overlapping_panel_for_same_user_is_rejected(pool: PgPool) {
    let f = Fixture::new(&pool).await;
    let other = f.another_application(&pool).await;

    f.book(&pool, f.application_id, WED_10_00, 30, &[f.director_id])
        .await
        .unwrap();
    let overlapping = f.book(&pool, other, WED_10_15, 30, &[f.director_id]).await;

    assert_violation(overlapping, EXCLUSION_VIOLATION);
    assert_eq!(
        count_rows(&pool, "interview_bookings").await,
        1,
        "rolled back"
    );
}

#[sqlx::test(migrations = "../migrations")]
async fn adjacent_bookings_are_allowed(pool: PgPool) {
    let f = Fixture::new(&pool).await;
    let other = f.another_application(&pool).await;

    f.book(&pool, f.application_id, WED_10_00, 30, &[f.director_id])
        .await
        .unwrap();
    f.book(&pool, other, WED_10_30, 30, &[f.director_id])
        .await
        .expect("10:00-10:30 and 10:30-11:00 do not overlap");
}

#[sqlx::test(migrations = "../migrations")]
async fn same_window_different_users_is_allowed(pool: PgPool) {
    let f = Fixture::new(&pool).await;
    let co_director = seed_director(&pool, f.role_id).await;
    let other = f.another_application(&pool).await;

    f.book(&pool, f.application_id, WED_10_00, 30, &[f.director_id])
        .await
        .unwrap();
    f.book(&pool, other, WED_10_00, 30, &[co_director])
        .await
        .expect("different interviewers may share a window");
}

#[sqlx::test(migrations = "../migrations")]
async fn application_has_at_most_one_hold(pool: PgPool) {
    let f = Fixture::new(&pool).await;
    let hold = |start| seed_booking(&pool, f.application_id, Booking::Held, start, 30, &[], &[]);

    hold(WED_10_00).await.unwrap();
    assert_violation(hold(WED_10_30).await, UNIQUE_VIOLATION);
}

#[sqlx::test(migrations = "../migrations")]
async fn port_is_covered_by_at_most_one_confirmed_booking(pool: PgPool) {
    let f = Fixture::new(&pool).await;
    f.book(&pool, f.application_id, WED_10_00, 30, &[])
        .await
        .unwrap();

    // A hold for the same port is fine: that is how a reschedule starts.
    seed_booking(
        &pool,
        f.application_id,
        Booking::Held,
        WED_10_30,
        30,
        &[f.role_id],
        &[],
    )
    .await
    .expect("a hold may cover an already-covered port");

    let second = f.book(&pool, f.application_id, WED_11_00, 30, &[]).await;
    assert_violation(second, UNIQUE_VIOLATION);
}

#[sqlx::test(migrations = "../migrations")]
async fn booking_roles_cascade_with_booking(pool: PgPool) {
    let f = Fixture::new(&pool).await;
    let booking_id = f
        .book(&pool, f.application_id, WED_10_00, 30, &[f.director_id])
        .await
        .unwrap();

    sqlx::query("DELETE FROM interview_bookings WHERE id = $1")
        .bind(booking_id)
        .execute(&pool)
        .await
        .unwrap();

    assert_eq!(count_rows(&pool, "interview_booking_roles").await, 0);
    assert_eq!(count_rows(&pool, "interview_booking_panel").await, 0);
}

#[sqlx::test(migrations = "../migrations")]
async fn followup_minutes_must_be_15_minute_steps(pool: PgPool) {
    let campaign_id = seed_campaign(&pool).await;
    let set = |minutes: i32| {
        sqlx::query("UPDATE campaigns SET interview_followup_minutes = $1 WHERE id = $2")
            .bind(minutes)
            .bind(campaign_id)
            .execute(&pool)
    };

    assert_violation(set(10).await, CHECK_VIOLATION);
    assert_violation(set(0).await, CHECK_VIOLATION);
    set(30).await.expect("30 minutes is a 15-minute step");
}

#[sqlx::test(migrations = "../migrations")]
async fn hold_requires_expiry_and_booking_forbids_it(pool: PgPool) {
    let f = Fixture::new(&pool).await;
    // Each insert gets its own time, so the applicant's own bookings never overlap.
    let insert = |start: &'static str, status: &'static str, expires: Option<&'static str>| {
        sqlx::query(
            "INSERT INTO interview_bookings
               (id, campaign_id, application_id, during, status, hold_expires_at, booked_by)
             VALUES ($1, $2, $3,
                     tstzrange($4::timestamptz, $4::timestamptz + interval '30 minutes'),
                     $5, $6::timestamptz, 'applicant')",
        )
        .bind(common::next_id())
        .bind(f.campaign_id)
        .bind(f.application_id)
        .bind(start)
        .bind(status)
        .bind(expires)
        .execute(&pool)
    };

    assert_violation(insert(WED_10_00, "held", None).await, CHECK_VIOLATION);
    assert_violation(
        insert(WED_10_00, "confirmed", Some("2030-01-01")).await,
        CHECK_VIOLATION,
    );
    insert(WED_10_00, "held", Some("2030-01-01")).await.unwrap();
    insert(WED_10_30, "confirmed", None).await.unwrap();
}

#[sqlx::test(migrations = "../migrations")]
async fn deleting_application_cascades_booking_and_panel(pool: PgPool) {
    let f = Fixture::new(&pool).await;
    f.book(&pool, f.application_id, WED_10_00, 30, &[f.director_id])
        .await
        .unwrap();

    sqlx::query("DELETE FROM applications WHERE id = $1")
        .bind(f.application_id)
        .execute(&pool)
        .await
        .unwrap();

    for table in [
        "interview_bookings",
        "interview_booking_roles",
        "interview_booking_panel",
    ] {
        assert_eq!(count_rows(&pool, table).await, 0, "{table}");
    }
}

#[sqlx::test(migrations = "../migrations")]
async fn deleting_role_cascades_directors_and_panel_rows(pool: PgPool) {
    let f = Fixture::new(&pool).await;
    // A second port keeps the application (and so the booking) alive.
    let events = seed_role(&pool, f.campaign_id, "Events").await;
    let events_director = seed_director(&pool, events).await;
    let user_id = seed_user(&pool).await;
    let application_id = seed_application(
        &pool,
        f.campaign_id,
        user_id,
        &[(f.role_id, 60), (events, 40)],
    )
    .await;
    seed_booking(
        &pool,
        application_id,
        Booking::Confirmed,
        WED_10_00,
        30,
        &[f.role_id, events],
        &[(f.director_id, f.role_id), (events_director, events)],
    )
    .await
    .unwrap();

    sqlx::query("DELETE FROM campaign_roles WHERE id = $1")
        .bind(f.role_id)
        .execute(&pool)
        .await
        .unwrap();

    assert_eq!(
        count_rows(&pool, "interview_bookings").await,
        1,
        "booking stays"
    );
    let remaining: Vec<(i64,)> = sqlx::query_as(
        "SELECT campaign_role_id FROM campaign_role_directors
         UNION ALL SELECT campaign_role_id FROM interview_booking_roles
         UNION ALL SELECT campaign_role_id FROM interview_booking_panel",
    )
    .fetch_all(&pool)
    .await
    .unwrap();
    assert_eq!(remaining, vec![(events,); 3], "only the Events rows remain");
}

#[sqlx::test(migrations = "../migrations")]
async fn deleting_campaign_cascades_all_interview_rows(pool: PgPool) {
    let f = Fixture::new(&pool).await;
    seed_weekly(&pool, f.campaign_id, f.director_id, 2, 600, 780)
        .await
        .unwrap();
    sqlx::query(
        "INSERT INTO interview_availability_overrides (campaign_id, user_id, on_date)
         VALUES ($1, $2, '2030-07-31')",
    )
    .bind(f.campaign_id)
    .bind(f.director_id)
    .execute(&pool)
    .await
    .unwrap();
    f.book(&pool, f.application_id, WED_10_00, 30, &[f.director_id])
        .await
        .unwrap();

    sqlx::query("DELETE FROM campaigns WHERE id = $1")
        .bind(f.campaign_id)
        .execute(&pool)
        .await
        .unwrap();

    for table in [
        "campaign_role_directors",
        "interview_availability_rules",
        "interview_availability_overrides",
        "interview_bookings",
        "interview_booking_roles",
        "interview_booking_panel",
    ] {
        assert_eq!(count_rows(&pool, table).await, 0, "{table}");
    }
}

#[sqlx::test(migrations = "../migrations")]
async fn rule_rejects_non_15_minute_times(pool: PgPool) {
    let f = Fixture::new(&pool).await;
    let rule = |start, end| seed_weekly(&pool, f.campaign_id, f.director_id, 2, start, end);

    assert_violation(rule(605, 780).await, CHECK_VIOLATION);
    assert_violation(rule(600, 790).await, CHECK_VIOLATION);
    assert_violation(rule(780, 600).await, CHECK_VIOLATION);
    assert_violation(rule(600, 1455).await, CHECK_VIOLATION);
    rule(600, 780).await.expect("10:00-13:00 is valid");
}

#[sqlx::test(migrations = "../migrations")]
async fn hold_blocks_overlapping_panel_like_a_booking(pool: PgPool) {
    let f = Fixture::new(&pool).await;
    let other = f.another_application(&pool).await;

    seed_booking(
        &pool,
        f.application_id,
        Booking::Held,
        WED_10_00,
        30,
        &[f.role_id],
        &[(f.director_id, f.role_id)],
    )
    .await
    .unwrap();
    let overlapping = f.book(&pool, other, WED_10_15, 30, &[f.director_id]).await;

    assert_violation(overlapping, EXCLUSION_VIOLATION);
}

#[sqlx::test(migrations = "../migrations")]
async fn booking_rejects_empty_or_unbounded_range(pool: PgPool) {
    let f = Fixture::new(&pool).await;
    let insert = |during: &'static str| {
        sqlx::query(
            "INSERT INTO interview_bookings
               (id, campaign_id, application_id, during, status, booked_by)
             VALUES ($1, $2, $3, $4::tstzrange, 'confirmed', 'applicant')",
        )
        .bind(common::next_id())
        .bind(f.campaign_id)
        .bind(f.application_id)
        .bind(during)
        .execute(&pool)
    };

    // An empty range overlaps nothing, so it would bypass the EXCLUDE.
    assert_violation(insert("empty").await, CHECK_VIOLATION);
    assert_violation(
        insert("[2030-07-03 10:00+10,2030-07-03 10:00+10)").await,
        CHECK_VIOLATION,
    );
    assert_violation(insert("[2030-07-03 10:00+10,)").await, CHECK_VIOLATION);
    assert_violation(insert("(,2030-07-03 10:00+10)").await, CHECK_VIOLATION);
    insert("[2030-07-03 10:00+10,2030-07-03 10:30+10)")
        .await
        .expect("a bounded, non-empty range is valid");
}

#[sqlx::test(migrations = "../migrations")]
async fn panel_during_follows_booking(pool: PgPool) {
    let f = Fixture::new(&pool).await;
    let booking_id = f
        .book(&pool, f.application_id, WED_10_00, 30, &[f.director_id])
        .await
        .unwrap();

    // Moving the booking moves its panel rows with it.
    sqlx::query(
        "UPDATE interview_bookings
         SET during = tstzrange($2::timestamptz, $2::timestamptz + interval '30 minutes')
         WHERE id = $1",
    )
    .bind(booking_id)
    .bind(WED_10_30)
    .execute(&pool)
    .await
    .unwrap();
    let (moved,): (bool,) = sqlx::query_as(
        "SELECT bool_and(p.during = b.during)
         FROM interview_booking_panel p JOIN interview_bookings b ON b.id = p.booking_id",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert!(moved, "panel during follows the booking");

    // A panel row can't carry a different time from its booking.
    let co_director = seed_director(&pool, f.role_id).await;
    let mismatched = sqlx::query(
        "INSERT INTO interview_booking_panel (booking_id, user_id, campaign_role_id, during)
         VALUES ($1, $2, $3, tstzrange($4::timestamptz, $4::timestamptz + interval '30 minutes'))",
    )
    .bind(booking_id)
    .bind(co_director)
    .bind(f.role_id)
    .bind(WED_10_00)
    .execute(&pool)
    .await;
    assert_violation(mismatched, FOREIGN_KEY_VIOLATION);
}

#[sqlx::test(migrations = "../migrations")]
async fn role_status_follows_booking(pool: PgPool) {
    let f = Fixture::new(&pool).await;
    f.book(&pool, f.application_id, WED_10_00, 30, &[])
        .await
        .unwrap();
    let hold_id = seed_booking(
        &pool,
        f.application_id,
        Booking::Held,
        WED_10_30,
        30,
        &[f.role_id],
        &[],
    )
    .await
    .unwrap();

    // Confirming the hold confirms its ports too, so the port's unique index
    // sees a second confirmed booking and refuses it.
    let confirm = sqlx::query(
        "UPDATE interview_bookings SET status = 'confirmed', hold_expires_at = NULL
         WHERE id = $1",
    )
    .bind(hold_id)
    .execute(&pool)
    .await;
    assert_violation(confirm, UNIQUE_VIOLATION);

    // A port row can't disagree with its booking's status or application.
    let other = f.another_application(&pool).await;
    for (application_id, status) in [(f.application_id, "confirmed"), (other, "held")] {
        let mismatched = sqlx::query(
            "INSERT INTO interview_booking_roles
               (booking_id, application_id, campaign_role_id, status)
             VALUES ($1, $2, $3, $4)",
        )
        .bind(hold_id)
        .bind(application_id)
        .bind(seed_role(&pool, f.campaign_id, "Events").await)
        .bind(status)
        .execute(&pool)
        .await;
        assert_violation(mismatched, FOREIGN_KEY_VIOLATION);
    }
}

#[sqlx::test(migrations = "../migrations")]
async fn override_rejects_half_ranges_and_non_15_minute_times(pool: PgPool) {
    let f = Fixture::new(&pool).await;
    let set = |start: Option<i16>, end: Option<i16>| {
        sqlx::query(
            "INSERT INTO interview_availability_overrides
               (campaign_id, user_id, on_date, start_minute, end_minute)
             VALUES ($1, $2, '2030-07-31', $3, $4)",
        )
        .bind(f.campaign_id)
        .bind(f.director_id)
        .bind(start)
        .bind(end)
        .execute(&pool)
    };

    assert_violation(set(Some(600), None).await, CHECK_VIOLATION);
    assert_violation(set(None, Some(780)).await, CHECK_VIOLATION);
    assert_violation(set(Some(605), Some(780)).await, CHECK_VIOLATION);
    assert_violation(set(Some(780), Some(600)).await, CHECK_VIOLATION);
    assert_violation(set(Some(600), Some(1455)).await, CHECK_VIOLATION);
    set(None, None).await.expect("unavailable all day");
    set(Some(840), Some(960)).await.expect("14:00-16:00");
}

/// A confirmed 30-minute interview for one port, with one director.
async fn interview(
    pool: &PgPool,
    application_id: i64,
    start: &str,
    role_id: i64,
    director_id: i64,
) -> Result<i64, sqlx::Error> {
    seed_booking(
        pool,
        application_id,
        Booking::Confirmed,
        start,
        30,
        &[role_id],
        &[(director_id, role_id)],
    )
    .await
}

#[sqlx::test(migrations = "../migrations")]
async fn applicant_cannot_be_in_two_interviews_at_once(pool: PgPool) {
    let f = Fixture::new(&pool).await;
    // A second port with its own director, so only the applicant overlaps.
    let events = seed_role(&pool, f.campaign_id, "Events").await;
    let events_director = seed_director(&pool, events).await;
    let user_id = seed_user(&pool).await;
    let application_id = seed_application(
        &pool,
        f.campaign_id,
        user_id,
        &[(f.role_id, 60), (events, 40)],
    )
    .await;
    interview(&pool, application_id, WED_10_00, f.role_id, f.director_id)
        .await
        .unwrap();
    assert_violation(
        interview(&pool, application_id, WED_10_15, events, events_director).await,
        EXCLUSION_VIOLATION,
    );
    interview(&pool, application_id, WED_10_30, events, events_director)
        .await
        .expect("back-to-back interviews are fine");
}

#[sqlx::test(migrations = "../migrations")]
async fn panel_role_must_be_a_covered_port(pool: PgPool) {
    let f = Fixture::new(&pool).await;
    let events = seed_role(&pool, f.campaign_id, "Events").await;
    let events_director = seed_director(&pool, events).await;

    // The booking covers Marketing only, so an Events seat is refused.
    let outsider = seed_booking(
        &pool,
        f.application_id,
        Booking::Confirmed,
        WED_10_00,
        30,
        &[f.role_id],
        &[(f.director_id, f.role_id), (events_director, events)],
    )
    .await;

    assert_violation(outsider, FOREIGN_KEY_VIOLATION);
    assert_eq!(
        count_rows(&pool, "interview_bookings").await,
        0,
        "rolled back"
    );
}
