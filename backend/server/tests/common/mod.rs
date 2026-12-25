//! Shared fixtures for server integration tests.
//!
//! Each `#[sqlx::test]` gets its own fresh database with every migration
//! applied, so fixtures insert directly with plain SQL and return the new ids.

#![allow(dead_code)]

use chrono::{DateTime, Utc};
use server::models::interview::BookingChoice;
use snowflake::SnowflakeIdGenerator;
use sqlx::PgPool;
use std::sync::atomic::{AtomicI64, Ordering};
use std::time::Duration;

/// Source of unique ids for fixture rows. Starts high so ids are clearly
/// fixture ids, and is shared across tests, which is harmless because each
/// test has its own database.
static NEXT_ID: AtomicI64 = AtomicI64::new(1_000_000);

/// Returns a new id, unique within this test binary.
pub fn next_id() -> i64 {
    NEXT_ID.fetch_add(1, Ordering::Relaxed)
}

/// Inserts a user and returns its id. The email is derived from the id, so
/// repeated calls never collide on the unique email index.
pub async fn seed_user(pool: &PgPool) -> i64 {
    let id = next_id();
    sqlx::query("INSERT INTO users (id, email, name) VALUES ($1, $2, $3)")
        .bind(id)
        .bind(format!("user{id}@example.com"))
        .bind(format!("User {id}"))
        .execute(pool)
        .await
        .expect("seed_user");
    id
}

/// Inserts an organisation and returns its id.
pub async fn seed_organisation(pool: &PgPool) -> i64 {
    let id = next_id();
    sqlx::query(
        "INSERT INTO organisations (id, slug, name, contact_email) VALUES ($1, $2, $3, $4)",
    )
    .bind(id)
    .bind(format!("org-{id}"))
    .bind(format!("Organisation {id}"))
    .bind(format!("org{id}@example.com"))
    .execute(pool)
    .await
    .expect("seed_organisation");
    id
}

/// Inserts a new organisation and a published campaign in it, open from a day
/// ago to thirty days from now. Returns the campaign id.
pub async fn seed_campaign(pool: &PgPool) -> i64 {
    let organisation_id = seed_organisation(pool).await;
    let id = next_id();
    sqlx::query(
        "INSERT INTO campaigns (id, organisation_id, slug, name, starts_at, ends_at, published)
         VALUES ($1, $2, $3, $4, now() - interval '1 day', now() + interval '30 days', true)",
    )
    .bind(id)
    .bind(organisation_id)
    .bind(format!("campaign-{id}"))
    .bind(format!("Campaign {id}"))
    .execute(pool)
    .await
    .expect("seed_campaign");
    id
}

/// Inserts a role (port) in the given campaign and returns its id.
pub async fn seed_role(pool: &PgPool, campaign_id: i64, name: &str) -> i64 {
    let id = next_id();
    sqlx::query(
        "INSERT INTO campaign_roles (id, campaign_id, name, min_available, max_available, finalised)
         VALUES ($1, $2, $3, 1, 2, false)",
    )
    .bind(id)
    .bind(campaign_id)
    .bind(name)
    .execute(pool)
    .await
    .expect("seed_role");
    id
}

/// Inserts a submitted application by `user_id` to `campaign_id`, applying for
/// each `(campaign_role_id, preference_percentage)` in `roles_with_prefs`.
/// The percentages must sum to 100, which the database checks on submit.
/// Returns the application id.
pub async fn seed_application(
    pool: &PgPool,
    campaign_id: i64,
    user_id: i64,
    roles_with_prefs: &[(i64, i32)],
) -> i64 {
    let id = next_id();
    let mut tx = pool.begin().await.expect("begin");
    sqlx::query("INSERT INTO applications (id, campaign_id, user_id) VALUES ($1, $2, $3)")
        .bind(id)
        .bind(campaign_id)
        .bind(user_id)
        .execute(&mut *tx)
        .await
        .expect("seed_application: application");
    for (campaign_role_id, preference_percentage) in roles_with_prefs {
        sqlx::query(
            "INSERT INTO application_roles (application_id, campaign_role_id, preference_percentage)
             VALUES ($1, $2, $3)",
        )
        .bind(id)
        .bind(campaign_role_id)
        .bind(preference_percentage)
        .execute(&mut *tx)
        .await
        .expect("seed_application: role");
    }
    sqlx::query("UPDATE applications SET submitted = true WHERE id = $1")
        .bind(id)
        .execute(&mut *tx)
        .await
        .expect("seed_application: submit");
    tx.commit().await.expect("commit");
    id
}

/// Inserts a new user and makes them a director of `campaign_role_id`.
/// Returns the user id.
pub async fn seed_director(pool: &PgPool, campaign_role_id: i64) -> i64 {
    let user_id = seed_user(pool).await;
    make_director(pool, campaign_role_id, user_id).await;
    user_id
}

/// Makes an existing user a director of `campaign_role_id`.
pub async fn make_director(pool: &PgPool, campaign_role_id: i64, user_id: i64) {
    sqlx::query("INSERT INTO campaign_role_directors (campaign_role_id, user_id) VALUES ($1, $2)")
        .bind(campaign_role_id)
        .bind(user_id)
        .execute(pool)
        .await
        .expect("make_director");
}

/// Inserts one weekly availability rule. `weekday` is 0 = Monday; minutes are
/// since local midnight. Returns the database result, so tests can assert that
/// invalid rules are rejected.
pub async fn seed_weekly(
    pool: &PgPool,
    campaign_id: i64,
    user_id: i64,
    weekday: i16,
    start_minute: i16,
    end_minute: i16,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "INSERT INTO interview_availability_rules
           (campaign_id, user_id, weekday, start_minute, end_minute)
         VALUES ($1, $2, $3, $4, $5)",
    )
    .bind(campaign_id)
    .bind(user_id)
    .bind(weekday)
    .bind(start_minute)
    .bind(end_minute)
    .execute(pool)
    .await
    .map(|_| ())
}

/// Status of a booking: a hold (expires in 3 minutes) or a confirmed booking.
#[derive(Clone, Copy)]
pub enum Booking {
    Held,
    Confirmed,
}

impl Booking {
    fn as_str(self) -> &'static str {
        match self {
            Booking::Held => "held",
            Booking::Confirmed => "confirmed",
        }
    }
}

/// Books `application_id` in its campaign from `start` (a timestamptz literal,
/// e.g. `"2030-07-03 10:00+10"`) for `minutes`, covering `roles`, with
/// `panel` as `(user_id, campaign_role_id)` pairs. All rows are inserted in
/// one transaction, so a rejected row leaves nothing behind. Returns the
/// booking id, or the database error for tests that expect a violation.
pub async fn seed_booking(
    pool: &PgPool,
    application_id: i64,
    status: Booking,
    start: &str,
    minutes: i32,
    roles: &[i64],
    panel: &[(i64, i64)],
) -> Result<i64, sqlx::Error> {
    let id = next_id();
    let mut tx = pool.begin().await?;
    sqlx::query(
        "INSERT INTO interview_bookings
           (id, campaign_id, application_id, during, status, hold_expires_at, booked_by)
         SELECT $1, campaign_id, id,
                tstzrange($3::timestamptz, $3::timestamptz + make_interval(mins => $4)),
                $5,
                CASE WHEN $5 = 'held' THEN now() + interval '3 minutes' END,
                'applicant'
         FROM applications WHERE id = $2",
    )
    .bind(id)
    .bind(application_id)
    .bind(start)
    .bind(minutes)
    .bind(status.as_str())
    .execute(&mut *tx)
    .await?;
    for campaign_role_id in roles {
        sqlx::query(
            "INSERT INTO interview_booking_roles (booking_id, application_id, campaign_role_id, status)
             VALUES ($1, $2, $3, $4)",
        )
        .bind(id)
        .bind(application_id)
        .bind(campaign_role_id)
        .bind(status.as_str())
        .execute(&mut *tx)
        .await?;
    }
    for (user_id, campaign_role_id) in panel {
        sqlx::query(
            "INSERT INTO interview_booking_panel (booking_id, user_id, campaign_role_id, during)
             SELECT $1, $2, $3, during FROM interview_bookings WHERE id = $1",
        )
        .bind(id)
        .bind(user_id)
        .bind(campaign_role_id)
        .execute(&mut *tx)
        .await?;
    }
    tx.commit().await?;
    Ok(id)
}

/// Wednesday 3 July 2030, in Sydney time.
pub const WED_10_00: &str = "2030-07-03 10:00+10";
pub const WED_10_15: &str = "2030-07-03 10:15+10";
pub const WED_10_30: &str = "2030-07-03 10:30+10";
pub const WED_11_00: &str = "2030-07-03 11:00+10";
pub const WED_12_00: &str = "2030-07-03 12:00+10";

/// A campaign with one role, one director and one applicant for that role.
pub struct Fixture {
    pub campaign_id: i64,
    pub role_id: i64,
    pub director_id: i64,
    pub application_id: i64,
}

impl Fixture {
    pub async fn new(pool: &PgPool) -> Self {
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
    pub async fn another_application(&self, pool: &PgPool) -> i64 {
        applicant(pool, self.campaign_id, self.role_id).await
    }

    /// A confirmed booking for `application_id` covering the role, interviewed
    /// by `panel` (users of this fixture's role).
    pub async fn book(
        &self,
        pool: &PgPool,
        application_id: i64,
        start: &str,
        minutes: i32,
        panel: &[i64],
    ) -> Result<i64, sqlx::Error> {
        self.seed(
            pool,
            application_id,
            Booking::Confirmed,
            start,
            minutes,
            panel,
        )
        .await
    }

    /// Like [`Fixture::book`], but a hold.
    pub async fn hold(
        &self,
        pool: &PgPool,
        application_id: i64,
        start: &str,
        minutes: i32,
        panel: &[i64],
    ) -> Result<i64, sqlx::Error> {
        self.seed(pool, application_id, Booking::Held, start, minutes, panel)
            .await
    }

    /// Inserts the booking for [`Fixture::book`] and [`Fixture::hold`].
    async fn seed(
        &self,
        pool: &PgPool,
        application_id: i64,
        status: Booking,
        start: &str,
        minutes: i32,
        panel: &[i64],
    ) -> Result<i64, sqlx::Error> {
        let panel: Vec<(i64, i64)> = panel.iter().map(|&user| (user, self.role_id)).collect();
        seed_booking(
            pool,
            application_id,
            status,
            start,
            minutes,
            &[self.role_id],
            &panel,
        )
        .await
    }
}

/// A new user's application to `campaign_role_id` only.
pub async fn applicant(pool: &PgPool, campaign_id: i64, campaign_role_id: i64) -> i64 {
    let user_id = seed_user(pool).await;
    seed_application(pool, campaign_id, user_id, &[(campaign_role_id, 100)]).await
}

/// Makes the hold `booking_id` expire a minute ago.
pub async fn expire_hold(pool: &PgPool, booking_id: i64) {
    let expired = sqlx::query(
        "UPDATE interview_bookings SET hold_expires_at = now() - interval '1 minute'
         WHERE id = $1 AND status = 'held'",
    )
    .bind(booking_id)
    .execute(pool)
    .await
    .expect("expire_hold");
    assert_eq!(expired.rows_affected(), 1, "expire_hold: not a hold");
}

/// Wednesday, counting from Monday.
pub const WEDNESDAY: i16 = 2;

/// Parses one of the shared test times.
pub fn at(time: &str) -> DateTime<Utc> {
    DateTime::parse_from_str(&format!("{time}00"), "%Y-%m-%d %H:%M%z")
        .unwrap()
        .to_utc()
}

/// A new booking's choice.
pub fn choice(start: &str, role_ids: &[i64]) -> BookingChoice {
    BookingChoice {
        start: at(start),
        role_ids: role_ids.to_vec(),
        replaces_booking_id: None,
    }
}

/// An id generator no other task in this test binary shares ids with.
pub fn ids() -> SnowflakeIdGenerator {
    let machine = i32::try_from(next_id()).unwrap();
    SnowflakeIdGenerator::new(machine / 32 % 32, machine % 32)
}

/// Marks every port of every application as being in Interview.
pub async fn invite_everyone(pool: &PgPool) {
    sqlx::query("UPDATE application_roles SET role_status = 'Interview'")
        .execute(pool)
        .await
        .unwrap();
}

/// Interviews of 30 minutes, follow-ups of 15, in the first week of July 2030.
/// The one director, for Marketing, is free on Wednesday from 10:00 to 12:00.
pub async fn open_campaign(pool: &PgPool) -> Fixture {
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
pub async fn another_applicant(pool: &PgPool, f: &Fixture) -> i64 {
    let application_id = f.another_application(pool).await;
    invite_everyone(pool).await;
    application_id
}

/// Every booking of the application: `(id, status, start)`, earliest first.
pub async fn bookings(pool: &PgPool, application_id: i64) -> Vec<(i64, String, DateTime<Utc>)> {
    sqlx::query_as(
        "SELECT id, status, lower(during) FROM interview_bookings
         WHERE application_id = $1 ORDER BY during",
    )
    .bind(application_id)
    .fetch_all(pool)
    .await
    .unwrap()
}

/// A booking's `(user_id, campaign_role_id)` seats, by user id.
pub async fn panel(pool: &PgPool, booking_id: i64) -> Vec<(i64, i64)> {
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
pub async fn wait_until_blocked(pool: &PgPool) {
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

/// Returns the number of rows in `table`. Test code passes only literal
/// table names, so the interpolated query is safe.
pub async fn count_rows(pool: &PgPool, table: &'static str) -> i64 {
    let sql = sqlx::AssertSqlSafe(format!("SELECT count(*) FROM {table}"));
    let (count,): (i64,) = sqlx::query_as(sql)
        .fetch_one(pool)
        .await
        .expect("count_rows");
    count
}

/// SQLSTATE codes for the constraint violations the schema tests expect.
pub const CHECK_VIOLATION: &str = "23514";
pub const UNIQUE_VIOLATION: &str = "23505";
pub const EXCLUSION_VIOLATION: &str = "23P01";
pub const FOREIGN_KEY_VIOLATION: &str = "23503";

/// Asserts that `result` failed with the database error `sqlstate`.
#[track_caller]
pub fn assert_violation<T: std::fmt::Debug>(result: Result<T, sqlx::Error>, sqlstate: &str) {
    let error = result.expect_err("expected a constraint violation");
    let code = error
        .as_database_error()
        .and_then(|db| db.code())
        .unwrap_or_else(|| panic!("expected a database error, got {error}"));
    assert_eq!(code, sqlstate, "{error}");
}
