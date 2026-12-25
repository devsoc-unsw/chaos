//! Interview scheduling's database access.
//!
//! [`load_interview_state`] reads everything scheduling needs in one query.
//! [`with_campaign_lock`] must come before every write to a booking or to
//! availability, so that those writes happen one at a time within a campaign.
//!
//! An applicant's booking goes through [`hold`] and [`confirm`], or [`release`],
//! and later perhaps [`cancel`]. Each takes the lock itself and leaves the commit
//! to the caller, so that an email can be queued in the same transaction.
//!
//! A director's hours are saved with [`replace_availability`], which also moves
//! the interviews that no longer fit them.

// The server binary has no caller until the interview endpoints exist; remove
// this once it does.
#![allow(dead_code)]

use crate::models::email::EmailQueue;
use crate::models::error::ChaosError;
use crate::models::interview::{
    AvailabilityEdit, AvailabilityOutcome, AvailabilityPlan, BookingChoice, BookingState,
    ConfirmOutcome, EditEffect, HoldOutcome, InterviewApplication, InterviewBooking,
    InterviewChange, InterviewDirector, InterviewRole, InterviewSettings, InterviewState,
    PanelBooking, PanelSeat, TimeRange,
};
use crate::service::interview_scheduling::{assign_panel, local_time, plan_edit};
use chrono::{DateTime, NaiveDate, TimeDelta, Utc};
use snowflake::SnowflakeIdGenerator;
use sqlx::types::Json;
use sqlx::{Acquire, Postgres, Transaction};
use std::collections::HashMap;
use std::hash::{DefaultHasher, Hash, Hasher};

/// SQLSTATE for a row an `EXCLUDE` constraint refuses: someone on the booking
/// is already in another one at that time.
const EXCLUSION_VIOLATION: &str = "23P01";

/// How close to its start an interview can't be cancelled by a director's new
/// hours any more.
const REBOOK_FREEZE: TimeDelta = TimeDelta::hours(24);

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
/// can still be changed. If the old interview is gone by now, as when a director's
/// new hours cancelled it, a hold on the new time is still confirmed.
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
///   taken. A conflict when `choice` moves an interview it is too late to move,
///   not found when that interview is gone and there is no hold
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
    // The old interview, if it still is one of this application's.
    let replaced = choice.replaces_booking_id.filter(|id| {
        application
            .bookings
            .iter()
            .any(|booking| booking.id == *id && booking.state == BookingState::Confirmed)
    });
    if let Some(booking_id) = replaced {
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
    if let Some(booking_id) = replaced {
        delete_booking(booking_id, &mut attempt).await?;
    }
    if choice.replaces_booking_id.is_some() {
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

/// Replaces a director's hours in a campaign, and settles the interviews that
/// the new hours no longer cover.
///
/// Where someone else can take the director's place, the interview keeps its
/// time and they are emailed. Otherwise it is cancelled and the applicant is
/// emailed to pick a new time. Holds are simply released. Nothing happens to a
/// confirmed interview until `edit` carries the token of the current plan.
///
/// # Arguments
///
/// * `campaign_id` - The ID of the campaign
/// * `user_id` - The ID of the director
/// * `edit` - All of their hours, and the plan they agreed to, if any
/// * `frontend_url` - Base URL of the frontend, for links in emails
/// * `transaction` - Database transaction to use. After an error, it must be
///   rolled back
///
/// # Returns
///
/// * `Result<AvailabilityOutcome, ChaosError>` - Saved, or the plan to agree to
///   first. A conflict when an applicant would lose an interview within 24
///   hours, or when a replacement has just been booked elsewhere; a bad request
///   when the hours are invalid or the user directs no role in the campaign
pub async fn replace_availability(
    campaign_id: i64,
    user_id: i64,
    edit: &AvailabilityEdit,
    frontend_url: &str,
    transaction: &mut Transaction<'_, Postgres>,
) -> Result<AvailabilityOutcome, ChaosError> {
    with_campaign_lock(campaign_id, transaction).await?;
    let (state, _) = load_interview_state(campaign_id, None, transaction).await?;
    if !state.directors.iter().any(|d| d.user_id == user_id) {
        return Err(ChaosError::BadRequestWithMessage(
            "Only directors of a role in this campaign can set interview hours".to_string(),
        ));
    }
    let now = Utc::now();
    let interviews = load_panel_bookings(campaign_id, user_id, now, transaction).await?;
    let (released, changes): (Vec<_>, Vec<_>) = plan_edit(&state, user_id, edit, interviews, now)?
        .into_iter()
        .partition(|change| change.effect == EditEffect::ReleaseHold);

    if changes.iter().any(|change| {
        change.effect == EditEffect::Rebook
            && change.interview.booking.time.starts_at <= now + REBOOK_FREEZE
    }) {
        return Err(ChaosError::Conflict(
            "An interview in the next 24 hours has nobody to take your place, please contact \
             the organisers"
                .to_string(),
        ));
    }
    let token = plan_token(&changes);
    if !changes.is_empty() && edit.plan_token.as_ref() != Some(&token) {
        return Ok(AvailabilityOutcome::NeedsConfirmation(AvailabilityPlan {
            changes,
            token,
        }));
    }

    let released: Vec<i64> = released.iter().map(|c| c.interview.booking.id).collect();
    apply_changes(user_id, &released, &changes, transaction).await?;
    save_hours(campaign_id, user_id, edit, transaction).await?;
    queue_change_emails(&state.settings, &changes, frontend_url, transaction).await?;
    Ok(AvailabilityOutcome::Saved)
}

/// Loads the interviews and live holds in a campaign that a director is on and
/// that start after `now`.
async fn load_panel_bookings(
    campaign_id: i64,
    user_id: i64,
    now: DateTime<Utc>,
    transaction: &mut Transaction<'_, Postgres>,
) -> Result<Vec<PanelBooking>, ChaosError> {
    let rows = sqlx::query!(
        r#"
            SELECT
                b.id,
                b.application_id,
                lower(b.during) AS "starts_at!",
                upper(b.during) AS "ends_at!",
                b.hold_expires_at,
                u.name AS applicant_name,
                u.email AS applicant_email,
                c.name AS campaign_name,
                ARRAY(
                    SELECT br.campaign_role_id
                    FROM interview_booking_roles br
                    LEFT JOIN application_roles ar
                        ON ar.application_id = br.application_id
                        AND ar.campaign_role_id = br.campaign_role_id
                    WHERE br.booking_id = b.id
                    ORDER BY ar.preference_percentage DESC NULLS LAST, br.campaign_role_id
                ) AS "campaign_role_ids!",
                (
                    SELECT json_agg(json_build_object(
                        'user_id', p.user_id, 'campaign_role_id', p.campaign_role_id
                    ) ORDER BY p.user_id)
                    FROM interview_booking_panel p
                    WHERE p.booking_id = b.id
                ) AS "seats!: Json<Vec<PanelSeat>>"
            FROM interview_booking_panel mine
            JOIN interview_bookings b ON b.id = mine.booking_id
            JOIN campaigns c ON c.id = b.campaign_id
            JOIN applications a ON a.id = b.application_id
            JOIN users u ON u.id = a.user_id
            WHERE mine.user_id = $2
                AND b.campaign_id = $1
                AND lower(b.during) > $3
                AND (b.status = 'confirmed' OR b.hold_expires_at > now())
        "#,
        campaign_id,
        user_id,
        now
    )
    .fetch_all(&mut **transaction)
    .await?;
    Ok(rows
        .into_iter()
        .map(|row| PanelBooking {
            booking: InterviewBooking {
                id: row.id,
                time: TimeRange {
                    starts_at: row.starts_at,
                    ends_at: row.ends_at,
                },
                // Only holds expire.
                state: match row.hold_expires_at {
                    Some(expires_at) => BookingState::Held { expires_at },
                    None => BookingState::Confirmed,
                },
                campaign_role_ids: row.campaign_role_ids,
            },
            seats: row.seats.0,
            application_id: row.application_id,
            applicant_name: row.applicant_name,
            applicant_email: row.applicant_email,
            campaign_name: row.campaign_name,
        })
        .collect())
}

/// The token for a plan: the same interviews changing in the same way always
/// give the same one. A new server version may compute it differently, which
/// only means that the director is shown the plan again.
fn plan_token(changes: &[InterviewChange]) -> String {
    let mut hasher = DefaultHasher::new();
    for change in changes {
        (change.interview.booking.id, change.effect).hash(&mut hasher);
    }
    format!("{:016x}", hasher.finish())
}

/// Takes a director off the interviews in `changes`: replaced, simply gone, or
/// with the interview cancelled. Deletes the `released` holds.
async fn apply_changes(
    user_id: i64,
    released: &[i64],
    changes: &[InterviewChange],
    transaction: &mut Transaction<'_, Postgres>,
) -> Result<(), ChaosError> {
    if released.is_empty() && changes.is_empty() {
        return Ok(());
    }
    let mut deleted = released.to_vec();
    let mut left = Vec::new();
    let (mut swapped, mut new_user_ids, mut seat_role_ids) = (Vec::new(), Vec::new(), Vec::new());
    for change in changes {
        let booking_id = change.interview.booking.id;
        match change.effect {
            EditEffect::Rebook | EditEffect::ReleaseHold => deleted.push(booking_id),
            EditEffect::Leave => left.push(booking_id),
            EditEffect::Swap(seat) => {
                left.push(booking_id);
                swapped.push(booking_id);
                new_user_ids.push(seat.user_id);
                seat_role_ids.push(seat.campaign_role_id);
            }
        }
    }

    sqlx::query!(
        "DELETE FROM interview_bookings WHERE id = ANY($1)",
        &deleted
    )
    .execute(&mut **transaction)
    .await?;
    sqlx::query!(
        "DELETE FROM interview_booking_panel WHERE user_id = $1 AND booking_id = ANY($2)",
        user_id,
        &left
    )
    .execute(&mut **transaction)
    .await?;
    // By user, for the same reason as in `place_hold`.
    let seated = sqlx::query!(
        "
            INSERT INTO interview_booking_panel (booking_id, user_id, campaign_role_id, during)
            SELECT b.id, seat.user_id, seat.campaign_role_id, b.during
            FROM unnest($1::bigint[], $2::bigint[], $3::bigint[])
                AS seat(booking_id, user_id, campaign_role_id)
            JOIN interview_bookings b ON b.id = seat.booking_id
            ORDER BY seat.user_id
        ",
        &swapped,
        &new_user_ids,
        &seat_role_ids
    )
    .execute(&mut **transaction)
    .await;
    match seated {
        Ok(_) => Ok(()),
        Err(error) if is_double_booking(&error) => Err(ChaosError::Conflict(
            "Someone taking your place has just been booked elsewhere, please try again"
                .to_string(),
        )),
        Err(error) => Err(error.into()),
    }
}

/// Replaces a director's stored hours in a campaign.
async fn save_hours(
    campaign_id: i64,
    user_id: i64,
    edit: &AvailabilityEdit,
    transaction: &mut Transaction<'_, Postgres>,
) -> Result<(), ChaosError> {
    sqlx::query!(
        "
            WITH old_overrides AS (
                DELETE FROM interview_availability_overrides
                WHERE campaign_id = $1 AND user_id = $2
            )
            DELETE FROM interview_availability_rules WHERE campaign_id = $1 AND user_id = $2
        ",
        campaign_id,
        user_id
    )
    .execute(&mut **transaction)
    .await?;

    let weekdays: Vec<i16> = edit.rules.iter().map(|rule| rule.weekday).collect();
    let (starts, ends): (Vec<i16>, Vec<i16>) = edit
        .rules
        .iter()
        .map(|rule| (rule.hours.start_minute, rule.hours.end_minute))
        .unzip();
    sqlx::query!(
        "
            INSERT INTO interview_availability_rules
                (campaign_id, user_id, weekday, start_minute, end_minute)
            SELECT $1, $2, rule.weekday, rule.start_minute, rule.end_minute
            FROM unnest($3::smallint[], $4::smallint[], $5::smallint[])
                AS rule(weekday, start_minute, end_minute)
        ",
        campaign_id,
        user_id,
        &weekdays,
        &starts,
        &ends
    )
    .execute(&mut **transaction)
    .await?;

    let mut dates: Vec<NaiveDate> = Vec::new();
    let mut starts: Vec<Option<i16>> = Vec::new();
    let mut ends: Vec<Option<i16>> = Vec::new();
    for day in &edit.overrides {
        // A day off is stored as one row without minutes.
        if day.ranges.is_empty() {
            dates.push(day.date);
            starts.push(None);
            ends.push(None);
        }
        for range in &day.ranges {
            dates.push(day.date);
            starts.push(Some(range.start_minute));
            ends.push(Some(range.end_minute));
        }
    }
    sqlx::query!(
        "
            INSERT INTO interview_availability_overrides
                (campaign_id, user_id, on_date, start_minute, end_minute)
            SELECT $1, $2, day.on_date, day.start_minute, day.end_minute
            FROM unnest($3::date[], $4::smallint[], $5::smallint[])
                AS day(on_date, start_minute, end_minute)
        ",
        campaign_id,
        user_id,
        &dates,
        &starts as &[Option<i16>],
        &ends as &[Option<i16>]
    )
    .execute(&mut **transaction)
    .await?;
    Ok(())
}

/// Queues an email to everyone who takes a seat, and to every applicant who has
/// to pick a new time. An applicant whose panel changed isn't told.
async fn queue_change_emails(
    settings: &InterviewSettings,
    changes: &[InterviewChange],
    frontend_url: &str,
    transaction: &mut Transaction<'_, Postgres>,
) -> Result<(), ChaosError> {
    let new_user_ids: Vec<i64> = changes
        .iter()
        .filter_map(|change| match change.effect {
            EditEffect::Swap(seat) => Some(seat.user_id),
            EditEffect::Leave | EditEffect::Rebook | EditEffect::ReleaseHold => None,
        })
        .collect();
    let mut contacts: HashMap<i64, (String, String)> = HashMap::new();
    if !new_user_ids.is_empty() {
        contacts = sqlx::query!(
            "SELECT id, name, email FROM users WHERE id = ANY($1)",
            &new_user_ids
        )
        .fetch_all(&mut **transaction)
        .await?
        .into_iter()
        .map(|user| (user.id, (user.name, user.email)))
        .collect();
    }

    for InterviewChange { interview, effect } in changes {
        let campaign = &interview.campaign_name;
        let applicant = &interview.applicant_name;
        let time = local_time(settings, interview.booking.time.starts_at)?;
        let (name, email, subject, body) = match effect {
            EditEffect::Swap(seat) => {
                let (name, email) = contacts
                    .get(&seat.user_id)
                    .cloned()
                    .ok_or(ChaosError::NotFound)?;
                let subject = format!("You have a new interview for {campaign}");
                let body = format!(
                    "Hi {name},\n\nYou are now interviewing {applicant} for {campaign} on \
                     {time}, in place of an interviewer who can no longer make it.\n"
                );
                (name, email, subject, body)
            }
            EditEffect::Rebook => {
                let subject = format!("Please pick a new interview time for {campaign}");
                let body = format!(
                    "Hi {applicant},\n\nWe are sorry, but your interview for {campaign} on \
                     {time} can no longer go ahead. Please pick a new time here:\n\n\
                     {frontend_url}/application/{}/interview\n",
                    interview.application_id
                );
                let email = interview.applicant_email.clone();
                (applicant.clone(), email, subject, body)
            }
            EditEffect::Leave | EditEffect::ReleaseHold => continue,
        };
        EmailQueue::add_to_queue(Some(name), email, subject, body, transaction).await?;
    }
    Ok(())
}

/// Whether the database refused to put an interviewer in two places at once.
fn is_double_booking(error: &sqlx::Error) -> bool {
    error
        .as_database_error()
        .and_then(|error| error.code())
        .as_deref()
        == Some(EXCLUSION_VIOLATION)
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
        Err(error) if is_double_booking(&error) => return Ok(None),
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
