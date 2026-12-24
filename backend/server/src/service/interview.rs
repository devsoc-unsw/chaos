//! Interview scheduling's database access.
//!
//! [`load_interview_state`] reads everything scheduling needs in one query.
//! [`with_campaign_lock`] must come before every write to a booking or to
//! availability, so that those writes happen one at a time within a campaign.
//!
//! An applicant's booking goes through [`hold`] and [`confirm`], or [`release`],
//! and later perhaps [`cancel`]. Each takes the lock itself and leaves the commit
//! to the caller, so that an email can be queued in the same transaction.

// The server binary has no caller until the interview endpoints exist; remove
// this once it does.
#![allow(dead_code)]

use crate::models::error::ChaosError;
use crate::models::interview::{
    BookingChoice, BookingState, ConfirmOutcome, HoldOutcome, InterviewApplication,
    InterviewBooking, InterviewDirector, InterviewRole, InterviewSettings, InterviewState,
};
use crate::service::interview_scheduling::assign_panel;
use chrono::{DateTime, Utc};
use snowflake::SnowflakeIdGenerator;
use sqlx::types::Json;
use sqlx::{Acquire, Postgres, Transaction};

/// SQLSTATE for a row an `EXCLUDE` constraint refuses: someone on the booking
/// is already in another one at that time.
const EXCLUSION_VIOLATION: &str = "23P01";

/// Loads a campaign's interview settings, roles and directors, and optionally
/// one application to it, in a single query.
///
/// Directors' booked times come from every campaign, because nobody can be in
/// two interviews at once. Expired holds are left out everywhere.
///
/// # Arguments
///
/// * `campaign_id` - The ID of the campaign
/// * `application_id` - The application to load with it, if any
/// * `transaction` - Database transaction to use. Before writing, take the
///   campaign's lock on it first, so that what is loaded can't change
///
/// # Returns
///
/// * `Result<(InterviewState, Option<InterviewApplication>), ChaosError>` - The
///   campaign's state, and the application when one was asked for; not found
///   when the campaign doesn't exist or the application isn't to it
pub async fn load_interview_state(
    campaign_id: i64,
    application_id: Option<i64>,
    transaction: &mut Transaction<'_, Postgres>,
) -> Result<(InterviewState, Option<InterviewApplication>), ChaosError> {
    let row = sqlx::query!(
        r#"
            WITH live_bookings AS NOT MATERIALIZED (
                SELECT id, application_id, status, hold_expires_at, lower(during) AS starts_at,
                    json_build_object(
                        'starts_at', lower(during), 'ends_at', upper(during)
                    ) AS time
                FROM interview_bookings
                WHERE status = 'confirmed' OR hold_expires_at > now()
            )
            SELECT
                c.interview_period_starts_at,
                c.interview_period_ends_at,
                c.interview_timezone,
                c.interview_duration_minutes,
                c.interview_followup_minutes,
                c.max_roles_per_interview,
                c.interview_min_times_offered,
                c.interview_booking_closes_hours_before,
                (
                    SELECT COALESCE(json_agg(json_build_object(
                        'campaign_role_id', cr.id,
                        'directors_attend', cr.interview_directors_attend,
                        'director_ids', (
                            SELECT COALESCE(json_agg(d.user_id ORDER BY d.user_id), '[]')
                            FROM campaign_role_directors d
                            WHERE d.campaign_role_id = cr.id
                        )
                    ) ORDER BY cr.id), '[]')
                    FROM campaign_roles cr
                    WHERE cr.campaign_id = c.id
                ) AS "roles!: Json<Vec<InterviewRole>>",
                (
                    SELECT COALESCE(json_agg(json_build_object(
                        'user_id', director.user_id,
                        'rules', (
                            SELECT COALESCE(json_agg(json_build_object(
                                'weekday', r.weekday,
                                'hours', json_build_object(
                                    'start_minute', r.start_minute, 'end_minute', r.end_minute
                                )
                            ) ORDER BY r.weekday, r.start_minute), '[]')
                            FROM interview_availability_rules r
                            WHERE r.campaign_id = c.id AND r.user_id = director.user_id
                        ),
                        'overrides', (
                            SELECT COALESCE(json_agg(json_build_object(
                                'date', day.on_date, 'ranges', day.ranges
                            ) ORDER BY day.on_date), '[]')
                            FROM (
                                -- A row without minutes is a day off: no ranges.
                                SELECT o.on_date,
                                    COALESCE(json_agg(json_build_object(
                                        'start_minute', o.start_minute,
                                        'end_minute', o.end_minute
                                    ) ORDER BY o.start_minute)
                                        FILTER (WHERE o.start_minute IS NOT NULL), '[]') AS ranges
                                FROM interview_availability_overrides o
                                WHERE o.campaign_id = c.id AND o.user_id = director.user_id
                                GROUP BY o.on_date
                            ) day
                        ),
                        'booked', (
                            SELECT COALESCE(json_agg(b.time ORDER BY b.starts_at), '[]')
                            FROM interview_booking_panel p
                            JOIN live_bookings b ON b.id = p.booking_id
                            WHERE p.user_id = director.user_id
                        )
                    ) ORDER BY director.user_id), '[]')
                    FROM (
                        SELECT DISTINCT d.user_id
                        FROM campaign_role_directors d
                        JOIN campaign_roles cr ON cr.id = d.campaign_role_id
                        WHERE cr.campaign_id = c.id
                    ) director
                ) AS "directors!: Json<Vec<InterviewDirector>>",
                (
                    SELECT json_build_object(
                        'application_id', a.id,
                        'roles', (
                            SELECT COALESCE(json_agg(json_build_object(
                                'campaign_role_id', ar.campaign_role_id,
                                'preference_percentage', ar.preference_percentage,
                                'status', ar.role_status
                            ) ORDER BY ar.preference_percentage DESC, ar.campaign_role_id), '[]')
                            FROM application_roles ar
                            WHERE ar.application_id = a.id
                        ),
                        'bookings', (
                            SELECT COALESCE(json_agg(json_build_object(
                                'id', b.id,
                                'time', b.time,
                                'state', CASE b.status
                                    WHEN 'held' THEN json_build_object(
                                        'held', json_build_object('expires_at', b.hold_expires_at)
                                    )
                                    ELSE to_json(b.status)
                                END,
                                'campaign_role_ids', (
                                    SELECT COALESCE(
                                        json_agg(br.campaign_role_id ORDER BY br.campaign_role_id),
                                        '[]'
                                    )
                                    FROM interview_booking_roles br
                                    WHERE br.booking_id = b.id
                                )
                            ) ORDER BY b.starts_at), '[]')
                            FROM live_bookings b
                            WHERE b.application_id = a.id
                        )
                    )
                    FROM applications a
                    WHERE a.id = $2 AND a.campaign_id = c.id
                ) AS "application: Json<InterviewApplication>"
            FROM campaigns c
            WHERE c.id = $1
        "#,
        campaign_id,
        application_id
    )
    .fetch_optional(&mut **transaction)
    .await?
    .ok_or(ChaosError::NotFound)?;

    if application_id.is_some() && row.application.is_none() {
        return Err(ChaosError::NotFound);
    }

    let state = InterviewState {
        settings: InterviewSettings {
            period_starts_at: row.interview_period_starts_at,
            period_ends_at: row.interview_period_ends_at,
            timezone: row.interview_timezone,
            duration_minutes: row.interview_duration_minutes,
            followup_minutes: row.interview_followup_minutes,
            max_roles_per_interview: row.max_roles_per_interview,
            min_times_offered: row.interview_min_times_offered,
            booking_closes_hours_before: row.interview_booking_closes_hours_before,
        },
        roles: row.roles.0,
        directors: row.directors.0,
    };
    Ok((state, row.application.map(|application| application.0)))
}

/// Makes the transaction the only one changing the campaign's bookings and
/// availability until it ends, then deletes every expired hold.
///
/// Holds are purged in all campaigns, because one left behind anywhere would
/// still block its interviewers' time. A hold another transaction is working on
/// is skipped instead of waited for.
///
/// # Arguments
///
/// * `campaign_id` - The ID of the campaign to lock
/// * `transaction` - Database transaction that holds the lock. From here on, it
///   waits at most 5 seconds for any lock
///
/// # Returns
///
/// * `Result<(), ChaosError>` - A conflict when the lock isn't free in time
pub async fn with_campaign_lock(
    campaign_id: i64,
    transaction: &mut Transaction<'_, Postgres>,
) -> Result<(), ChaosError> {
    sqlx::query!("SET LOCAL lock_timeout = '5s'")
        .execute(&mut **transaction)
        .await?;
    sqlx::query!(
        "SELECT pg_advisory_xact_lock(hashtextextended('interview:' || $1::bigint::text, 0))",
        campaign_id
    )
    .execute(&mut **transaction)
    .await?;
    sqlx::query!(
        "
            DELETE FROM interview_bookings
            WHERE id IN (
                SELECT id FROM interview_bookings
                WHERE status = 'held' AND hold_expires_at <= now()
                FOR UPDATE SKIP LOCKED
            )
        "
    )
    .execute(&mut **transaction)
    .await?;
    Ok(())
}

/// Holds the time an applicant picked for 3 minutes, in place of any hold they
/// already have.
///
/// # Arguments
///
/// * `application_id` - The ID of the application
/// * `choice` - The time picked, and the roles shown for it
/// * `snowflake_generator` - Generator for the booking's ID
/// * `transaction` - Database transaction to use. When the time is taken, it is
///   left as it was, apart from holding the campaign's lock
///
/// # Returns
///
/// * `Result<HoldOutcome, ChaosError>` - The hold, or that the time is taken. A
///   conflict when `choice` moves an interview it is too late to move
pub async fn hold(
    application_id: i64,
    choice: &BookingChoice,
    snowflake_generator: &mut SnowflakeIdGenerator,
    transaction: &mut Transaction<'_, Postgres>,
) -> Result<HoldOutcome, ChaosError> {
    let campaign_id = lock_campaign_of(application_id, transaction).await?;
    let mut attempt = transaction.begin().await?;
    let placed = place_hold(
        campaign_id,
        application_id,
        choice,
        snowflake_generator,
        &mut attempt,
    )
    .await?;
    let Some(hold) = placed else {
        attempt.rollback().await?;
        return Ok(HoldOutcome::Taken);
    };
    attempt.commit().await?;
    Ok(HoldOutcome::Held(hold))
}

/// Books the time an applicant picked.
///
/// Their hold on it is confirmed. If it has expired, or is for something else,
/// the choice is booked anyway when it is still free. When rescheduling, the old
/// interview is deleted, and the new one takes over its ports from follow-ups that
/// can still be changed.
///
/// # Arguments
///
/// * `application_id` - The ID of the application
/// * `choice` - The same choice the hold was made with
/// * `snowflake_generator` - Generator for the booking's ID, if there is no hold
/// * `transaction` - Database transaction to use. When the time is taken, it is
///   left as it was, apart from holding the campaign's lock
///
/// # Returns
///
/// * `Result<ConfirmOutcome, ChaosError>` - The interview, or that the time is
///   taken. A conflict when `choice` moves an interview it is too late to move
pub async fn confirm(
    application_id: i64,
    choice: &BookingChoice,
    snowflake_generator: &mut SnowflakeIdGenerator,
    transaction: &mut Transaction<'_, Postgres>,
) -> Result<ConfirmOutcome, ChaosError> {
    let campaign_id = lock_campaign_of(application_id, transaction).await?;
    let mut attempt = transaction.begin().await?;

    // This campaign's lock doesn't stop others from purging the hold if it
    // expires from here on, but a purge skips locked rows.
    sqlx::query!(
        "
            SELECT id FROM interview_bookings
            WHERE application_id = $1 AND status = 'held'
            FOR UPDATE
        ",
        application_id
    )
    .fetch_optional(&mut *attempt)
    .await?;
    let (state, application) = load_application(campaign_id, application_id, &mut attempt).await?;
    let now = Utc::now();
    if let Some(booking_id) = choice.replaces_booking_id {
        check_can_change(&state.settings, &application, booking_id, now)?;
    }
    let hold = match find_hold(application, choice, state.settings.booking_cutoff(now)) {
        Some(hold) => Some(hold),
        None => {
            place_hold(
                campaign_id,
                application_id,
                choice,
                snowflake_generator,
                &mut attempt,
            )
            .await?
        }
    };
    let Some(hold) = hold else {
        attempt.rollback().await?;
        return Ok(ConfirmOutcome::Taken);
    };

    // A port has at most one confirmed booking, so the old ones go first.
    if let Some(booking_id) = choice.replaces_booking_id {
        delete_booking(booking_id, &mut attempt).await?;
        uncover_ports(
            application_id,
            &hold.campaign_role_ids,
            Some(hold.id),
            &mut attempt,
        )
        .await?;
    }
    sqlx::query!(
        "
            UPDATE interview_bookings
            SET status = 'confirmed', hold_expires_at = NULL
            WHERE id = $1
        ",
        hold.id
    )
    .execute(&mut *attempt)
    .await?;
    attempt.commit().await?;

    Ok(ConfirmOutcome::Confirmed(InterviewBooking {
        state: BookingState::Confirmed,
        ..hold
    }))
}

/// Gives up an applicant's hold, if they have one.
///
/// # Arguments
///
/// * `application_id` - The ID of the application
/// * `transaction` - Database transaction to use
///
/// # Returns
///
/// * `Result<(), ChaosError>` - Ok, also when there was no hold
pub async fn release(
    application_id: i64,
    transaction: &mut Transaction<'_, Postgres>,
) -> Result<(), ChaosError> {
    lock_campaign_of(application_id, transaction).await?;
    delete_hold(application_id, transaction).await
}

/// Cancels one of an applicant's confirmed interviews.
///
/// # Arguments
///
/// * `application_id` - The ID of the application
/// * `booking_id` - The ID of the interview
/// * `transaction` - Database transaction to use
///
/// # Returns
///
/// * `Result<(), ChaosError>` - Not found when it isn't a confirmed interview of
///   this application, a conflict when it is too late to cancel
pub async fn cancel(
    application_id: i64,
    booking_id: i64,
    transaction: &mut Transaction<'_, Postgres>,
) -> Result<(), ChaosError> {
    let campaign_id = lock_campaign_of(application_id, transaction).await?;
    let (state, application) = load_application(campaign_id, application_id, transaction).await?;
    check_can_change(&state.settings, &application, booking_id, Utc::now())?;
    delete_booking(booking_id, transaction).await
}

/// Takes ports off an applicant's bookings and holds, and deletes those left
/// without any.
///
/// Interviewers who came only for those ports are free again. One who also
/// directs a port that stays keeps their seat, now for that port. Interviews that
/// have started are kept as they are.
///
/// # Arguments
///
/// * `application_id` - The ID of the application
/// * `campaign_role_ids` - The ports to take off
/// * `keep_booking_id` - A booking to leave alone, because it takes the ports over
/// * `transaction` - Database transaction to use, which must already hold the
///   campaign's lock
///
/// # Returns
///
/// * `Result<(), ChaosError>` - Ok, also when nothing covered those ports
pub async fn uncover_ports(
    application_id: i64,
    campaign_role_ids: &[i64],
    keep_booking_id: Option<i64>,
    transaction: &mut Transaction<'_, Postgres>,
) -> Result<(), ChaosError> {
    // Before the ports go, because their seats are deleted with them.
    sqlx::query!(
        "
            UPDATE interview_booking_panel seat
            SET campaign_role_id = remaining.campaign_role_id
            FROM (
                SELECT DISTINCT ON (p.booking_id, p.user_id)
                    p.booking_id, p.user_id, br.campaign_role_id
                FROM interview_bookings b
                JOIN interview_booking_panel p ON p.booking_id = b.id
                JOIN interview_booking_roles br ON br.booking_id = b.id
                JOIN campaign_role_directors d
                    ON d.campaign_role_id = br.campaign_role_id AND d.user_id = p.user_id
                LEFT JOIN application_roles ar
                    ON ar.application_id = b.application_id
                    AND ar.campaign_role_id = br.campaign_role_id
                WHERE b.application_id = $1
                    AND b.id IS DISTINCT FROM $3
                    AND lower(b.during) > now()
                    AND p.campaign_role_id = ANY($2)
                    AND br.campaign_role_id <> ALL($2)
                ORDER BY p.booking_id, p.user_id,
                    ar.preference_percentage DESC NULLS LAST, br.campaign_role_id
            ) remaining
            WHERE seat.booking_id = remaining.booking_id AND seat.user_id = remaining.user_id
        ",
        application_id,
        campaign_role_ids,
        keep_booking_id
    )
    .execute(&mut **transaction)
    .await?;
    sqlx::query!(
        "
            DELETE FROM interview_booking_roles br
            USING interview_bookings b
            WHERE b.id = br.booking_id
                AND b.application_id = $1
                AND b.id IS DISTINCT FROM $3
                AND lower(b.during) > now()
                AND br.campaign_role_id = ANY($2)
        ",
        application_id,
        campaign_role_ids,
        keep_booking_id
    )
    .execute(&mut **transaction)
    .await?;
    sqlx::query!(
        "
            DELETE FROM interview_bookings b
            WHERE b.application_id = $1
                AND lower(b.during) > now()
                AND NOT EXISTS (
                    SELECT 1 FROM interview_booking_roles br WHERE br.booking_id = b.id
                )
        ",
        application_id
    )
    .execute(&mut **transaction)
    .await?;
    Ok(())
}

/// Takes the lock of the campaign an application is to, and returns the
/// campaign's ID.
async fn lock_campaign_of(
    application_id: i64,
    transaction: &mut Transaction<'_, Postgres>,
) -> Result<i64, ChaosError> {
    let campaign_id = sqlx::query_scalar!(
        "SELECT campaign_id FROM applications WHERE id = $1",
        application_id
    )
    .fetch_optional(&mut **transaction)
    .await?
    .ok_or(ChaosError::NotFound)?;
    with_campaign_lock(campaign_id, transaction).await?;
    Ok(campaign_id)
}

/// Loads a campaign's interview state together with one application to it.
async fn load_application(
    campaign_id: i64,
    application_id: i64,
    transaction: &mut Transaction<'_, Postgres>,
) -> Result<(InterviewState, InterviewApplication), ChaosError> {
    let (state, application) =
        load_interview_state(campaign_id, Some(application_id), transaction).await?;
    Ok((state, application.ok_or(ChaosError::NotFound)?))
}

/// Replaces the application's hold with one for `choice`. Returns `None` when
/// the time is taken; the transaction must then be rolled back.
async fn place_hold(
    campaign_id: i64,
    application_id: i64,
    choice: &BookingChoice,
    snowflake_generator: &mut SnowflakeIdGenerator,
    transaction: &mut Transaction<'_, Postgres>,
) -> Result<Option<InterviewBooking>, ChaosError> {
    // Before loading, so that the old hold doesn't count as busy time.
    delete_hold(application_id, transaction).await?;
    let (state, application) = load_application(campaign_id, application_id, transaction).await?;
    let now = Utc::now();
    if let Some(booking_id) = choice.replaces_booking_id {
        check_can_change(&state.settings, &application, booking_id, now)?;
    }
    let Some((time, panel)) = assign_panel(&state, &application, choice, now)? else {
        return Ok(None);
    };

    let id = snowflake_generator.real_time_generate();
    let (user_ids, seat_role_ids): (Vec<i64>, Vec<i64>) = panel
        .seats
        .iter()
        .map(|seat| (seat.user_id, seat.campaign_role_id))
        .unzip();
    // Seats go in by user, so that two campaigns booking the same directors wait
    // for each other instead of deadlocking.
    let inserted = sqlx::query_scalar!(
        r#"
            WITH booking AS (
                INSERT INTO interview_bookings
                    (id, campaign_id, application_id, during, status, hold_expires_at, booked_by)
                VALUES (
                    $1, $2, $3, tstzrange($4, $5), 'held', now() + interval '3 minutes', 'applicant'
                )
                RETURNING hold_expires_at
            ), ports AS (
                INSERT INTO interview_booking_roles
                    (booking_id, application_id, campaign_role_id, status)
                SELECT $1, $3, port.campaign_role_id, 'held'
                FROM unnest($6::bigint[]) AS port(campaign_role_id)
            ), seats AS (
                INSERT INTO interview_booking_panel
                    (booking_id, user_id, campaign_role_id, during)
                SELECT $1, seat.user_id, seat.campaign_role_id, tstzrange($4, $5)
                FROM unnest($7::bigint[], $8::bigint[]) AS seat(user_id, campaign_role_id)
                ORDER BY seat.user_id
            )
            SELECT hold_expires_at AS "expires_at!" FROM booking
        "#,
        id,
        campaign_id,
        application_id,
        time.starts_at,
        time.ends_at,
        &panel.campaign_role_ids,
        &user_ids,
        &seat_role_ids
    )
    .fetch_one(&mut **transaction)
    .await;
    let expires_at = match inserted {
        Ok(expires_at) => expires_at,
        // A campaign this one's lock doesn't cover has just booked a director.
        Err(sqlx::Error::Database(error))
            if error.code().as_deref() == Some(EXCLUSION_VIOLATION) =>
        {
            return Ok(None)
        }
        Err(error) => return Err(error.into()),
    };
    Ok(Some(InterviewBooking {
        id,
        time,
        state: BookingState::Held { expires_at },
        campaign_role_ids: panel.campaign_role_ids,
    }))
}

/// The application's live hold, if it is what `choice` asks to confirm.
///
/// The hold must also not cover a port that another confirmed interview keeps,
/// as when it was made to move an interview that `choice` doesn't move, or to
/// take over a follow-up that has passed the `cutoff` since.
fn find_hold(
    application: InterviewApplication,
    choice: &BookingChoice,
    cutoff: DateTime<Utc>,
) -> Option<InterviewBooking> {
    let replaces = choice.replaces_booking_id;
    let kept_role_ids: Vec<i64> = application
        .bookings
        .iter()
        .filter(|booking| booking.state == BookingState::Confirmed)
        .filter(|booking| Some(booking.id) != replaces)
        .filter(|booking| replaces.is_none() || booking.time.starts_at <= cutoff)
        .flat_map(|booking| booking.campaign_role_ids.iter().copied())
        .collect();
    application.bookings.into_iter().find(|booking| {
        let covered = &booking.campaign_role_ids;
        matches!(booking.state, BookingState::Held { .. })
            && booking.time.starts_at == choice.start
            && choice.role_ids.iter().all(|id| covered.contains(id))
            && !kept_role_ids.iter().any(|id| covered.contains(id))
    })
}

/// Refuses to move or cancel an interview once its booking has closed, which is
/// at the latest when it starts. Not found when `booking_id` isn't one of the
/// application's confirmed interviews.
fn check_can_change(
    settings: &InterviewSettings,
    application: &InterviewApplication,
    booking_id: i64,
    now: DateTime<Utc>,
) -> Result<(), ChaosError> {
    let booking = application
        .bookings
        .iter()
        .find(|booking| booking.id == booking_id && booking.state == BookingState::Confirmed)
        .ok_or(ChaosError::NotFound)?;
    if booking.time.starts_at <= settings.booking_cutoff(now) {
        return Err(ChaosError::Conflict(
            "It is too late to change this interview, please contact the organisers".to_string(),
        ));
    }
    Ok(())
}

/// Deletes the application's hold, if any, with its ports and panel.
async fn delete_hold(
    application_id: i64,
    transaction: &mut Transaction<'_, Postgres>,
) -> Result<(), ChaosError> {
    sqlx::query!(
        "DELETE FROM interview_bookings WHERE application_id = $1 AND status = 'held'",
        application_id
    )
    .execute(&mut **transaction)
    .await?;
    Ok(())
}

/// Deletes a booking with its ports and panel.
async fn delete_booking(
    booking_id: i64,
    transaction: &mut Transaction<'_, Postgres>,
) -> Result<(), ChaosError> {
    sqlx::query!("DELETE FROM interview_bookings WHERE id = $1", booking_id)
        .execute(&mut **transaction)
        .await?;
    Ok(())
}
