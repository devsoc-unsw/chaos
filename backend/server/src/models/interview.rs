//! Interview scheduling state for the Chaos application.
//!
//! These are the plain facts scheduling works from: a campaign's interview
//! settings, its roles and their directors, and one applicant's roles and
//! bookings. `service::interview_scheduling` translates them for the
//! `scheduler` crate. `service::interview` loads them, which is why most can be
//! read from JSON: the names here are the keys its query builds.

// The server binary has no caller until the interview endpoints exist; remove
// this once it does.
#![allow(dead_code)]

use crate::models::application::ApplicationStatus;
use chrono::{DateTime, NaiveDate, TimeDelta, Utc};
use serde::Deserialize;

/// Everything about a campaign that scheduling its interviews needs.
#[derive(Clone, Debug)]
pub struct InterviewState {
    /// The campaign's interview settings.
    pub settings: InterviewSettings,
    /// Every role of the campaign.
    pub roles: Vec<InterviewRole>,
    /// Every director of those roles, once each.
    pub directors: Vec<InterviewDirector>,
}

/// A campaign's interview settings. The optional ones start unset, and
/// interviews cannot be scheduled until an admin fills in all but
/// `max_roles_per_interview`.
#[derive(Clone, Debug)]
pub struct InterviewSettings {
    /// When the interview period begins.
    pub period_starts_at: Option<DateTime<Utc>>,
    /// When the interview period ends.
    pub period_ends_at: Option<DateTime<Utc>>,
    /// IANA name of the zone availability is written in, e.g.
    /// `Australia/Sydney`.
    pub timezone: Option<String>,
    /// Length of an interview, in minutes.
    pub duration_minutes: Option<i32>,
    /// Length of a follow-up interview, in minutes.
    pub followup_minutes: i32,
    /// Most roles one interview may cover; `None` means no cap.
    pub max_roles_per_interview: Option<i32>,
    /// Fewest times to offer an applicant, when that many exist.
    pub min_times_offered: i32,
    /// How many hours before it starts an interview can last be booked, moved
    /// or cancelled.
    pub booking_closes_hours_before: i32,
}

impl InterviewSettings {
    /// The booking cutoff at `now`: an interview that starts at or before this
    /// time can no longer be booked, moved or cancelled.
    pub fn booking_cutoff(&self, now: DateTime<Utc>) -> DateTime<Utc> {
        now + TimeDelta::hours(self.booking_closes_hours_before.into())
    }
}

/// Whether one or every director of a role must attend its interviews.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DirectorsAttend {
    /// One free director is enough; the others join if they are free.
    One,
    /// Every director always attends.
    All,
}

/// A campaign role, as far as interviews are concerned.
#[derive(Clone, Debug, Deserialize)]
pub struct InterviewRole {
    /// The ID of the campaign role.
    pub campaign_role_id: i64,
    /// How many of its directors must attend.
    pub directors_attend: DirectorsAttend,
    /// User IDs of its directors.
    pub director_ids: Vec<i64>,
}

/// A director's availability in the campaign, and when they are booked.
#[derive(Clone, Debug, Deserialize)]
pub struct InterviewDirector {
    /// The director's user ID.
    pub user_id: i64,
    /// Weekly hours.
    pub rules: Vec<AvailabilityRule>,
    /// Dates that replace the weekly hours.
    pub overrides: Vec<AvailabilityOverride>,
    /// Interviews and live holds they are on, in any campaign.
    pub booked: Vec<TimeRange>,
}

/// A weekly range of availability, in the campaign's time zone.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
pub struct AvailabilityRule {
    /// Day of the week: 0 = Monday to 6 = Sunday.
    pub weekday: i16,
    /// Hours available on that day.
    pub hours: MinuteRange,
}

/// Availability for one date, replacing that day's weekly hours.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
pub struct AvailabilityOverride {
    /// The date, in the campaign's time zone.
    pub date: NaiveDate,
    /// Hours available on that date; empty means unavailable all day.
    pub ranges: Vec<MinuteRange>,
}

/// A range of a day, in minutes since local midnight.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize)]
pub struct MinuteRange {
    /// First minute in the range.
    pub start_minute: i16,
    /// First minute after the range.
    pub end_minute: i16,
}

/// A span of time, from `starts_at` up to but not including `ends_at`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize)]
pub struct TimeRange {
    /// When it starts.
    pub starts_at: DateTime<Utc>,
    /// When it ends.
    pub ends_at: DateTime<Utc>,
}

/// One application's roles and interviews.
#[derive(Clone, Debug, Deserialize)]
pub struct InterviewApplication {
    /// The ID of the application.
    pub application_id: i64,
    /// Every role applied for.
    pub roles: Vec<AppliedRole>,
    /// The applicant's confirmed interviews and live hold.
    pub bookings: Vec<InterviewBooking>,
}

/// A role an applicant applied for.
#[derive(Clone, Debug, Deserialize)]
pub struct AppliedRole {
    /// The ID of the campaign role.
    pub campaign_role_id: i64,
    /// Share of the applicant's preference; higher is preferred.
    pub preference_percentage: i32,
    /// The applicant's status for this role.
    pub status: ApplicationStatus,
}

/// An applicant's interview, or their hold on a time.
#[derive(Clone, Debug, Deserialize)]
pub struct InterviewBooking {
    /// The ID of the booking.
    pub id: i64,
    /// When the interview happens.
    pub time: TimeRange,
    /// Whether it is held or confirmed.
    pub state: BookingState,
    /// IDs of the campaign roles it covers.
    pub campaign_role_ids: Vec<i64>,
}

/// Whether a booking is a temporary hold or a confirmed interview.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BookingState {
    /// Kept for the applicant until it expires, like a cinema seat.
    Held {
        /// When the hold lapses.
        expires_at: DateTime<Utc>,
    },
    /// The interview is booked.
    Confirmed,
}

/// Who interviews an applicant, and for which roles.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct InterviewPanel {
    /// The interviewers, once each.
    pub seats: Vec<PanelSeat>,
    /// IDs of the campaign roles the interview covers. Listed separately
    /// because a director of two covered roles has only one seat.
    pub campaign_role_ids: Vec<i64>,
}

/// One interviewer on a panel.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Deserialize)]
pub struct PanelSeat {
    /// The interviewer's user ID.
    pub user_id: i64,
    /// The ID of the campaign role they sit for.
    pub campaign_role_id: i64,
}

/// The interview time an applicant picked. Holding it and confirming it both
/// send the same choice, so a confirm still works after the hold has expired.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BookingChoice {
    /// When the interview starts.
    pub start: DateTime<Utc>,
    /// IDs of the campaign roles shown for that time. The interview covers at
    /// least these, or isn't booked.
    pub role_ids: Vec<i64>,
    /// The confirmed booking this one replaces, when rescheduling.
    pub replaces_booking_id: Option<i64>,
}

/// What came of asking to hold a time.
#[derive(Clone, Debug)]
#[must_use]
pub enum HoldOutcome {
    /// The time is kept for the applicant until the hold expires.
    Held(InterviewBooking),
    /// The time can't be booked as chosen any more, and nothing was changed.
    Taken,
}

/// What came of asking to confirm a time.
#[derive(Clone, Debug)]
#[must_use]
pub enum ConfirmOutcome {
    /// The interview is booked.
    Confirmed(InterviewBooking),
    /// The time can't be booked as chosen any more, and nothing was changed.
    Taken,
}

/// A director's new hours in a campaign, replacing all of their old ones.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AvailabilityEdit {
    /// Weekly hours.
    pub rules: Vec<AvailabilityRule>,
    /// Dates that replace the weekly hours.
    pub overrides: Vec<AvailabilityOverride>,
    /// The token of the plan the director agreed to, if they were shown one.
    pub plan_token: Option<String>,
}

/// An upcoming interview or live hold, as its interviewers see it.
#[derive(Clone, Debug)]
pub struct PanelBooking {
    /// The booking, with its roles in the applicant's order of preference.
    pub booking: InterviewBooking,
    /// Its interviewers.
    pub seats: Vec<PanelSeat>,
    /// The ID of the application it is for.
    pub application_id: i64,
    /// The applicant's name.
    pub applicant_name: String,
    /// The applicant's email address.
    pub applicant_email: String,
    /// Name of the campaign it is in.
    pub campaign_name: String,
}

/// What new hours do to an interview the director can't attend any more.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum EditEffect {
    /// Someone else takes the director's place, in this seat.
    Swap(PanelSeat),
    /// The director leaves, and the rest of the panel is enough.
    Leave,
    /// Nobody can take over: it is cancelled and the applicant picks a new time.
    Rebook,
    /// It was only a hold, which is released.
    ReleaseHold,
}

/// An interview affected by a director's new hours.
#[derive(Clone, Debug)]
pub struct InterviewChange {
    /// The interview, as it is before the change.
    pub interview: PanelBooking,
    /// What happens to it.
    pub effect: EditEffect,
}

/// What saving a director's new hours would do to confirmed interviews.
#[derive(Clone, Debug)]
pub struct AvailabilityPlan {
    /// The interviews affected, earliest first. Released holds aren't listed.
    pub changes: Vec<InterviewChange>,
    /// Identifies these changes. Sending it back agrees to them.
    pub token: String,
}

/// What came of asking to save a director's hours.
#[derive(Clone, Debug)]
#[must_use]
pub enum AvailabilityOutcome {
    /// The hours are saved.
    Saved,
    /// Interviews are affected in a way the director hasn't agreed to, and
    /// nothing was changed.
    NeedsConfirmation(AvailabilityPlan),
}
