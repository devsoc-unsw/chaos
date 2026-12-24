//! Interview scheduling's database access.
//!
//! [`load_interview_state`] reads everything scheduling needs in one query.
//! [`with_campaign_lock`] must come before every write to a booking or to
//! availability, so that those writes happen one at a time within a campaign.

// The server binary has no caller until the interview endpoints exist; remove
// this once it does.
#![allow(dead_code)]

use crate::models::error::ChaosError;
use crate::models::interview::{
    InterviewApplication, InterviewDirector, InterviewRole, InterviewSettings, InterviewState,
};
use sqlx::types::Json;
use sqlx::{Postgres, Transaction};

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
