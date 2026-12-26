//! Translates chaos interview data to and from the `scheduler` crate.
//!
//! This is the only file in the server that imports `scheduler`. The crate
//! works with people, groups and requests; here a director is a person, a
//! campaign role is a group and an application is a request. Nothing in this
//! file reads or writes the database.

// The server binary has no caller until the interview endpoints exist; remove
// this once it does.
#![allow(dead_code)]

use crate::models::application::ApplicationStatus;
use crate::models::error::ChaosError;
use crate::models::interview::{
    AppliedRole, AvailabilityEdit, AvailabilityOverride, AvailabilityRule, BookingChoice,
    BookingState, DirectorsAttend, EditEffect, InterviewApplication, InterviewBooking,
    InterviewChange, InterviewDirector, InterviewPanel, InterviewRole, InterviewSettings,
    InterviewState, MinuteRange, PanelBooking, PanelSeat, TimeRange,
};
use chrono::{DateTime, DurationRound, TimeDelta, Utc, Weekday};
use chrono_tz::Tz;
use scheduler::{
    Calendar, DateOverride, EditOutcome, Group, Interval, InvalidInput, Meeting, Need, Panel,
    PanelMember, Person, Pool, Request, WeeklyRule, SLOT_MINUTES,
};
use std::cmp::Reverse;
use std::collections::HashMap;

/// Input the scheduler refuses is a bad request, with the scheduler's reason.
impl From<InvalidInput> for ChaosError {
    fn from(error: InvalidInput) -> Self {
        ChaosError::BadRequestWithMessage(error.to_string())
    }
}

/// Translates a campaign's interview state into the scheduler's pool.
///
/// # Arguments
///
/// * `state` - The campaign's settings, roles and directors
/// * `from` - Earliest time an interview may start. The pool's calendar starts
///   at this or the period start, whichever is later, rounded up to a slot
///
/// # Returns
///
/// * `Result<Option<Pool>, ChaosError>` - The pool, `None` when no bookable
///   time is left, or a bad request naming the settings that are missing or
///   invalid
pub fn to_pool(state: &InterviewState, from: DateTime<Utc>) -> Result<Option<Pool>, ChaosError> {
    let settings = &state.settings;
    let (Some(starts_at), Some(ends_at), Some(timezone), Some(duration_minutes)) = (
        settings.period_starts_at,
        settings.period_ends_at,
        settings.timezone.as_deref(),
        settings.duration_minutes,
    ) else {
        return Err(missing_settings(settings));
    };
    let timezone = parse_timezone(timezone)?;

    let slot = TimeDelta::minutes(SLOT_MINUTES.into());
    let start = starts_at
        .max(from)
        .duration_round_up(slot)
        .map_err(|_| out_of_range("interview period start"))?;
    if ends_at - start < slot {
        return Ok(None);
    }

    Ok(Some(Pool {
        calendar: Calendar {
            period: Interval::new(start, ends_at),
            timezone,
        },
        people: state
            .directors
            .iter()
            .map(|director| to_person(director, starts_at, ends_at))
            .collect::<Result<_, _>>()?,
        groups: state.roles.iter().map(to_group).collect(),
        meeting_minutes: convert(duration_minutes, "interview length")?,
        max_groups_per_meeting: settings
            .max_roles_per_interview
            .map_or(Ok(u32::MAX), |max| convert(max, "max roles per interview"))?,
        min_windows: convert(settings.min_times_offered, "minimum times offered")?,
    }))
}

/// Translates the interview an applicant can book next into a request.
///
/// Only roles whose status is Interview are requested, most preferred first.
/// A new booking asks for those without a confirmed interview. Moving the main
/// interview asks for all of them except those whose own interview is past the
/// booking cutoff or over; moving a follow-up asks for the ones it covers plus
/// those without an interview.
///
/// The main interview is full length. So is one that asks for a role preferred
/// over every role in the applicant's other interviews, such as when their main
/// interview was cancelled and a follow-up remains. Any other is a shorter
/// follow-up.
///
/// # Arguments
///
/// * `settings` - The campaign's interview settings
/// * `application` - The applicant's roles and bookings
/// * `replaces` - The confirmed booking being rescheduled, if any
/// * `now` - The current time, which decides which interviews are past the
///   cutoff
///
/// # Returns
///
/// * `Result<Option<Request>, ChaosError>` - The request, `None` when no role
///   needs an interview, or not found when `replaces` isn't one of the
///   application's confirmed bookings
pub fn to_request(
    settings: &InterviewSettings,
    application: &InterviewApplication,
    replaces: Option<i64>,
    now: DateTime<Utc>,
) -> Result<Option<Request>, ChaosError> {
    let mut roles: Vec<&AppliedRole> = application.roles.iter().collect();
    roles.sort_by_key(|role| (Reverse(role.preference_percentage), role.campaign_role_id));

    let confirmed: Vec<&InterviewBooking> = application
        .bookings
        .iter()
        .filter(|booking| booking.state == BookingState::Confirmed)
        .collect();
    if replaces.is_some_and(|id| confirmed.iter().all(|booking| booking.id != id)) {
        return Err(ChaosError::NotFound);
    }

    // The main interview covers the most preferred role of any interview. With
    // none booked yet, the one being asked for will be it.
    let best_rank = |role_ids: &[i64]| {
        roles
            .iter()
            .position(|role| role_ids.contains(&role.campaign_role_id))
            .unwrap_or(usize::MAX)
    };
    let main = confirmed
        .iter()
        .min_by_key(|booking| best_rank(&booking.campaign_role_ids));
    let is_main = main.map(|booking| booking.id) == replaces;

    // Moving the main interview may take over ports from upcoming follow-ups,
    // but never from one past the cutoff: nobody is interviewed twice, and no
    // director loses an interview at short notice.
    let cutoff = settings.booking_cutoff(now);
    let covered_elsewhere = |role: &AppliedRole| {
        confirmed
            .iter()
            .filter(|booking| Some(booking.id) != replaces)
            .filter(|booking| !is_main || booking.time.starts_at <= cutoff)
            .any(|booking| booking.campaign_role_ids.contains(&role.campaign_role_id))
    };
    let groups_by_preference: Vec<i64> = roles
        .iter()
        .filter(|role| matches!(role.status, ApplicationStatus::Interview))
        .filter(|role| !covered_elsewhere(role))
        .map(|role| role.campaign_role_id)
        .collect();
    if groups_by_preference.is_empty() {
        return Ok(None);
    }

    let requested_rank = best_rank(&groups_by_preference);
    let outranks_the_rest = confirmed
        .iter()
        .filter(|booking| Some(booking.id) != replaces)
        .all(|booking| requested_rank < best_rank(&booking.campaign_role_ids));
    let meeting_minutes = if is_main || outranks_the_rest {
        None
    } else {
        Some(convert(settings.followup_minutes, "follow-up length")?)
    };
    Ok(Some(Request {
        id: application.application_id,
        groups_by_preference,
        busy: application
            .bookings
            .iter()
            .map(|booking| to_interval(&booking.time))
            .collect(),
        meeting_minutes,
    }))
}

/// Works out when the chosen interview ends and who sits on it.
///
/// # Arguments
///
/// * `state` - The campaign's settings, roles and directors
/// * `application` - The applicant's roles and bookings
/// * `choice` - The time the applicant picked, and the roles shown for it
/// * `now` - The current time. Times that start before this plus the campaign's
///   booking cutoff are closed
///
/// # Returns
///
/// * `Result<Option<(TimeRange, InterviewPanel)>, ChaosError>` - The interview's
///   time and panel, or `None` when the choice can't be booked any more
pub fn assign_panel(
    state: &InterviewState,
    application: &InterviewApplication,
    choice: &BookingChoice,
    now: DateTime<Utc>,
) -> Result<Option<(TimeRange, InterviewPanel)>, ChaosError> {
    let Some(pool) = to_pool(state, state.settings.booking_cutoff(now))? else {
        return Ok(None);
    };
    let replaces = choice.replaces_booking_id;
    let Some(request) = to_request(&state.settings, application, replaces, now)? else {
        return Ok(None);
    };
    let Some(panel) = scheduler::assign(&pool, &request, choice.start, &choice.role_ids)? else {
        return Ok(None);
    };

    let minutes = request.meeting_minutes.unwrap_or(pool.meeting_minutes);
    let time = TimeRange {
        starts_at: choice.start,
        ends_at: choice.start + TimeDelta::minutes(minutes.into()),
    };
    Ok(Some((time, from_panel(panel))))
}

/// Translates a panel the scheduler picked back into users and campaign roles.
///
/// # Arguments
///
/// * `panel` - The scheduler's panel
///
/// # Returns
///
/// * `InterviewPanel` - The interviewers and the campaign roles covered
pub fn from_panel(panel: Panel) -> InterviewPanel {
    InterviewPanel {
        seats: panel
            .members
            .into_iter()
            .map(|member| PanelSeat {
                user_id: member.person_id,
                campaign_role_id: member.group_id,
            })
            .collect(),
        campaign_role_ids: panel.groups_covered,
    }
}

/// Works out what a director's new hours do to the interviews they are on.
///
/// # Arguments
///
/// * `state` - The campaign's settings, roles and directors, with the
///   director's old hours
/// * `user_id` - The director, who must be one of the campaign's
/// * `edit` - Their new hours
/// * `interviews` - The upcoming interviews and live holds they are on
/// * `now` - The current time
///
/// # Returns
///
/// * `Result<Vec<InterviewChange>, ChaosError>` - The interviews outside the new
///   hours and what happens to each, earliest first. A bad request when the
///   hours or the campaign's settings are invalid
pub fn plan_edit(
    state: &InterviewState,
    user_id: i64,
    edit: &AvailabilityEdit,
    interviews: Vec<PanelBooking>,
    now: DateTime<Utc>,
) -> Result<Vec<InterviewChange>, ChaosError> {
    // The booking cutoff is for applicants; a director's seat can still be
    // swapped after it.
    let Some(pool) = to_pool(state, now)? else {
        return Ok(Vec::new());
    };
    let rules = to_weekly_rules(&edit.rules)?;
    let overrides = to_date_overrides(&edit.overrides)?;
    let meetings: Vec<Meeting> = interviews.iter().map(to_meeting).collect();
    let outcomes =
        scheduler::plan_availability_edit(&pool, user_id, &rules, &overrides, &meetings)?;

    let mut by_id: HashMap<i64, PanelBooking> = interviews
        .into_iter()
        .map(|interview| (interview.booking.id, interview))
        .collect();
    Ok(outcomes
        .into_iter()
        .filter_map(|outcome| {
            let (id, effect) = from_outcome(outcome);
            let interview = by_id.remove(&id)?;
            Some(InterviewChange { interview, effect })
        })
        .collect())
}

/// Writes a time out for people to read, in the campaign's time zone, which is
/// named.
///
/// # Arguments
///
/// * `settings` - The campaign's interview settings
/// * `time` - The time to write out
///
/// # Returns
///
/// * `Result<String, ChaosError>` - For example `Wednesday 3 July 2030 at
///   10:00 AM (Australia/Sydney)`, or a bad request when the time zone is
///   missing or unknown
pub fn local_time(settings: &InterviewSettings, time: DateTime<Utc>) -> Result<String, ChaosError> {
    let name = settings
        .timezone
        .as_deref()
        .ok_or_else(|| missing_settings(settings))?;
    let local = time.with_timezone(&parse_timezone(name)?);
    Ok(format!(
        "{} ({name})",
        local.format("%A %-d %B %Y at %-I:%M %p")
    ))
}

/// Finds a time zone by its IANA name.
fn parse_timezone(name: &str) -> Result<Tz, ChaosError> {
    name.parse().map_err(|_| {
        ChaosError::BadRequestWithMessage(format!("Unknown interview time zone: {name}"))
    })
}

/// Translates an interview or hold into a meeting.
fn to_meeting(interview: &PanelBooking) -> Meeting {
    let booking = &interview.booking;
    Meeting {
        id: booking.id,
        interval: to_interval(&booking.time),
        panel: Panel {
            members: interview
                .seats
                .iter()
                .map(|seat| PanelMember {
                    person_id: seat.user_id,
                    group_id: seat.campaign_role_id,
                })
                .collect(),
            groups_covered: booking.campaign_role_ids.clone(),
        },
        held: matches!(booking.state, BookingState::Held { .. }),
    }
}

/// Translates what happens to a meeting; returns the booking's ID with it.
fn from_outcome(outcome: EditOutcome) -> (i64, EditEffect) {
    match outcome {
        EditOutcome::Swap {
            meeting_id,
            to_person,
            group_id,
        } => (
            meeting_id,
            EditEffect::Swap(PanelSeat {
                user_id: to_person,
                campaign_role_id: group_id,
            }),
        ),
        EditOutcome::Leave { meeting_id } => (meeting_id, EditEffect::Leave),
        EditOutcome::Rebook { meeting_id } => (meeting_id, EditEffect::Rebook),
        EditOutcome::ReleaseHold { meeting_id } => (meeting_id, EditEffect::ReleaseHold),
    }
}

/// Translates a director, with their hours and bookings, into a person.
///
/// Every booking makes them busy, but only those within the interview period
/// count towards how much they have to do. Past campaigns don't.
fn to_person(
    director: &InterviewDirector,
    period_starts_at: DateTime<Utc>,
    period_ends_at: DateTime<Utc>,
) -> Result<Person, ChaosError> {
    let in_period = director
        .booked
        .iter()
        .filter(|time| time.starts_at < period_ends_at && time.ends_at > period_starts_at)
        .count();
    Ok(Person {
        id: director.user_id,
        rules: to_weekly_rules(&director.rules)?,
        overrides: to_date_overrides(&director.overrides)?,
        booked: director.booked.iter().map(to_interval).collect(),
        load: convert(in_period, "number of bookings")?,
    })
}

/// Translates weekly hours.
fn to_weekly_rules(rules: &[AvailabilityRule]) -> Result<Vec<WeeklyRule>, ChaosError> {
    rules
        .iter()
        .map(|rule| {
            let (start_minute, end_minute) = to_minutes(&rule.hours)?;
            Ok(WeeklyRule {
                weekday: to_weekday(rule.weekday)?,
                start_minute,
                end_minute,
            })
        })
        .collect()
}

/// Translates the dates that replace the weekly hours.
fn to_date_overrides(overrides: &[AvailabilityOverride]) -> Result<Vec<DateOverride>, ChaosError> {
    overrides
        .iter()
        .map(|day| {
            Ok(DateOverride {
                date: day.date,
                ranges: day
                    .ranges
                    .iter()
                    .map(to_minutes)
                    .collect::<Result<_, _>>()?,
            })
        })
        .collect()
}

/// Translates a campaign role and its directors into a group.
fn to_group(role: &InterviewRole) -> Group {
    Group {
        id: role.campaign_role_id,
        members: role.director_ids.clone(),
        need: match role.directors_attend {
            DirectorsAttend::One => Need::One,
            DirectorsAttend::All => Need::All,
        },
    }
}

/// Translates a span of time.
fn to_interval(time: &TimeRange) -> Interval {
    Interval::new(time.starts_at, time.ends_at)
}

/// Translates a range of a day into the scheduler's `(start, end)` minutes.
fn to_minutes(range: &MinuteRange) -> Result<(u16, u16), ChaosError> {
    Ok((
        convert(range.start_minute, "availability start")?,
        convert(range.end_minute, "availability end")?,
    ))
}

/// Translates a stored weekday, where 0 is Monday.
fn to_weekday(weekday: i16) -> Result<Weekday, ChaosError> {
    Weekday::try_from(convert::<_, u8>(weekday, "weekday")?).map_err(|_| out_of_range("weekday"))
}

/// Converts a number to the scheduler's type; `name` says which one is wrong
/// when it doesn't fit.
fn convert<S, T: TryFrom<S>>(value: S, name: &str) -> Result<T, ChaosError> {
    T::try_from(value).map_err(|_| out_of_range(name))
}

/// The bad request for a value outside its allowed range.
fn out_of_range(name: &str) -> ChaosError {
    ChaosError::BadRequestWithMessage(format!("Invalid {name}"))
}

/// The bad request that lists every required setting `settings` lacks.
fn missing_settings(settings: &InterviewSettings) -> ChaosError {
    let missing: Vec<&str> = [
        (
            settings.period_starts_at.is_none(),
            "interview period start",
        ),
        (settings.period_ends_at.is_none(), "interview period end"),
        (settings.timezone.is_none(), "time zone"),
        (settings.duration_minutes.is_none(), "interview length"),
    ]
    .into_iter()
    .filter_map(|(is_missing, name)| is_missing.then_some(name))
    .collect();
    ChaosError::BadRequestWithMessage(format!(
        "Interview settings are incomplete, missing: {}",
        missing.join(", ")
    ))
}
