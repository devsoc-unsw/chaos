//! Generic interview scheduling.
//!
//! This crate holds the pure scheduling logic: given people, groups, their
//! availability and existing commitments, it works out which meeting windows
//! can be offered and who sits on each panel. It performs no I/O and knows
//! nothing about chaos; the server's `service::interview_scheduling` module
//! adapts chaos data to and from these types.
//!
//! Time is a grid of 15-minute slots starting at the calendar period's start.
//! Every function is deterministic: the same input always gives the same
//! output.
//!
//! Public API: [`expand_availability`], [`offerable_windows`], [`assign`] and
//! [`plan_availability_edit`], plus the types below. Everything else is
//! private.

mod expand;
mod policy;
mod slots;
mod windows;

pub use expand::expand_availability;
pub use policy::{assign, offerable_windows, plan_availability_edit};

use chrono::{DateTime, NaiveDate, Utc, Weekday};
use serde::{Deserialize, Serialize};

/// Length of one slot of the grid, in minutes. Every time and length the
/// crate accepts is a multiple of this.
pub const SLOT_MINUTES: u32 = 15;

/// A half-open span of time, `[start, end)`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct Interval {
    /// First instant inside the interval.
    pub start: DateTime<Utc>,
    /// First instant after the interval.
    pub end: DateTime<Utc>,
}

impl Interval {
    /// Creates the interval `[start, end)`.
    pub fn new(start: DateTime<Utc>, end: DateTime<Utc>) -> Self {
        Self { start, end }
    }
}

/// The period meetings can happen in, and the time zone that weekly rules and
/// date overrides are written in.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Calendar {
    /// The scheduling period. `start` must sit on a 15-minute boundary; a
    /// trailing part shorter than a slot is ignored.
    pub period: Interval,
    /// Zone that local rule and override times are read in.
    pub timezone: chrono_tz::Tz,
}

/// A recurring weekly range of availability, in the calendar's local time.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct WeeklyRule {
    /// Day of the week the rule applies to.
    pub weekday: Weekday,
    /// Start, in minutes after local midnight. A multiple of 15.
    pub start_minute: u16,
    /// End (exclusive), in minutes after local midnight. A multiple of 15,
    /// greater than `start_minute` and at most 1440.
    pub end_minute: u16,
}

/// Availability for one date that replaces that day's weekly rules.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DateOverride {
    /// Local date the override applies to.
    pub date: NaiveDate,
    /// Local `(start_minute, end_minute)` ranges, same rules as
    /// [`WeeklyRule`]. Empty means unavailable all day. Several overrides for
    /// one date are combined.
    pub ranges: Vec<(u16, u16)>,
}

/// Someone who can sit on a panel.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Person {
    /// Opaque id owned by the calling application.
    pub id: i64,
    /// Weekly availability.
    pub rules: Vec<WeeklyRule>,
    /// Date overrides of the weekly availability.
    pub overrides: Vec<DateOverride>,
    /// Meetings (and holds) this person is already in.
    pub booked: Vec<Interval>,
    /// Number of meetings already booked; fewer is preferred when one person
    /// must be picked.
    pub load: u32,
}

/// How many members of a group a meeting needs.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Need {
    /// One free member covers the group; other free members join too.
    One,
    /// Every member must attend.
    All,
}

/// A set of people who can cover one of a request's groups.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Group {
    /// Opaque id owned by the calling application.
    pub id: i64,
    /// Ids of the [`Person`]s in the group.
    pub members: Vec<i64>,
    /// How many members a meeting needs.
    pub need: Need,
}

/// Everything about the people and groups that scheduling needs.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Pool {
    /// Period and time zone.
    pub calendar: Calendar,
    /// Everyone who can sit on a panel. Ids are unique.
    pub people: Vec<Person>,
    /// Every group. Ids are unique; members must be in `people`.
    pub groups: Vec<Group>,
    /// Default meeting length in minutes; a positive multiple of 15.
    pub meeting_minutes: u32,
    /// Most groups one meeting may cover; at least 1.
    pub max_groups_per_meeting: u32,
    /// Lower ranks are added to an offer until it has at least this many
    /// windows.
    pub min_windows: u32,
}

/// Someone asking for a meeting with some groups.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Request {
    /// Opaque id owned by the calling application.
    pub id: i64,
    /// Group ids, most preferred first. Not empty, no repeats.
    pub groups_by_preference: Vec<i64>,
    /// The requester's own other meetings; offered windows never overlap them.
    pub busy: Vec<Interval>,
    /// Overrides [`Pool::meeting_minutes`], e.g. for a shorter follow-up.
    pub meeting_minutes: Option<u32>,
}

/// Which branch of the fallback ladder a window came from.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub enum Tier {
    /// Covers every group kept after culling to `max_groups_per_meeting`.
    AllGroups,
    /// Covers the top few groups (at least two), dropping lower preferences.
    FewerGroups,
    /// Covers only the top group, with every one of its members.
    WholeGroup,
    /// Covers only the top group, with whichever members are free.
    SingleMember,
}

/// The windows a request may choose from. Empty means unschedulable.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Offer {
    /// Best rank first; within a rank fuller panels first, then earliest.
    pub windows: Vec<Window>,
}

/// One meeting time that can be offered.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Window {
    /// When the meeting would happen.
    pub interval: Interval,
    /// Position on the fallback ladder, 1 = best.
    pub rank: u32,
    /// Ladder branch of that rank.
    pub tier: Tier,
    /// Groups the meeting would cover, in preference order.
    pub groups_covered: Vec<i64>,
    /// Number of people on the panel.
    pub panel_size: u32,
}

/// Who sits on a meeting and which groups it covers.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Panel {
    /// Each person once, in group preference order then member order.
    pub members: Vec<PanelMember>,
    /// Groups the meeting covers, in preference order.
    pub groups_covered: Vec<i64>,
}

/// One seat on a panel.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PanelMember {
    /// The person sitting.
    pub person_id: i64,
    /// The covered group they sit for (their most preferred one, if several).
    pub group_id: i64,
}

/// An existing meeting or hold, as input to [`plan_availability_edit`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Meeting {
    /// Opaque id owned by the calling application.
    pub id: i64,
    /// When the meeting happens.
    pub interval: Interval,
    /// Who sits on it and what it covers.
    pub panel: Panel,
    /// True for a hold that has not been confirmed yet.
    pub held: bool,
}

/// What an availability edit does to one affected meeting.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum EditOutcome {
    /// `to_person` takes the editing person's seat, sitting for `group_id`.
    Swap {
        /// The affected meeting.
        meeting_id: i64,
        /// Who takes the seat.
        to_person: i64,
        /// The group they sit for.
        group_id: i64,
    },
    /// The editing person leaves; the rest of the panel still covers it.
    Leave {
        /// The affected meeting.
        meeting_id: i64,
    },
    /// No one can take the seat; the requester must choose a new time.
    Rebook {
        /// The affected meeting.
        meeting_id: i64,
    },
    /// An affected hold is released.
    ReleaseHold {
        /// The affected hold.
        meeting_id: i64,
    },
}

/// One person's availability over the calendar period, for previews.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Availability {
    /// Available and not booked, merged into maximal intervals.
    pub free: Vec<Interval>,
    /// Booked time within the period, merged into maximal intervals.
    pub booked: Vec<Interval>,
}

/// The input breaks one of the documented rules; the message says which.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error, Serialize, Deserialize)]
#[error("invalid scheduling input: {0}")]
pub struct InvalidInput(pub String);

impl InvalidInput {
    pub(crate) fn new(message: impl Into<String>) -> Self {
        Self(message.into())
    }
}
