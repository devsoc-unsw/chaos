//! Turning weekly rules and date overrides into slots of the calendar grid.

use crate::slots::SlotSet;
use crate::{
    Availability, Calendar, DateOverride, Interval, InvalidInput, Person, WeeklyRule, SLOT_MINUTES,
};
use chrono::{DateTime, Datelike, Duration, LocalResult, NaiveDate, TimeZone, Utc};
use chrono_tz::Tz;

/// Longest calendar period accepted, in days. Guards against a typo in the
/// period allocating a huge grid.
const MAX_PERIOD_DAYS: i64 = 366;

const SLOT_SECONDS: i64 = SLOT_MINUTES as i64 * 60;

/// The 15-minute grid of a calendar period: slot `i` starts at
/// `start + 15 min * i`.
#[derive(Clone, Debug)]
pub(crate) struct Grid {
    start: DateTime<Utc>,
    len: usize,
    tz: Tz,
    /// First local date that can hold a slot, padded by a day for offsets.
    first_day: NaiveDate,
    /// Last local date that can hold a slot, padded by a day for offsets.
    last_day: NaiveDate,
}

impl Grid {
    /// Builds the grid of `calendar`, checking its period.
    pub(crate) fn new(calendar: &Calendar) -> Result<Self, InvalidInput> {
        let Interval { start, end } = calendar.period;
        if start.timestamp() % SLOT_SECONDS != 0 || start.timestamp_subsec_nanos() != 0 {
            return Err(InvalidInput::new(
                "calendar period must start on a 15-minute boundary",
            ));
        }
        if end <= start {
            return Err(InvalidInput::new("calendar period must not be empty"));
        }
        if end - start > Duration::days(MAX_PERIOD_DAYS) {
            return Err(InvalidInput::new(format!(
                "calendar period must be at most {MAX_PERIOD_DAYS} days"
            )));
        }
        let len = ((end - start).num_seconds() / SLOT_SECONDS) as usize;
        if len == 0 {
            return Err(InvalidInput::new(
                "calendar period must hold at least one slot",
            ));
        }
        let tz = calendar.timezone;
        // One local day either side covers any time-zone offset. Near the
        // ends of the supported date range that day does not exist.
        let out_of_range = || InvalidInput::new("calendar period is outside the supported dates");
        let first_day = start
            .with_timezone(&tz)
            .date_naive()
            .pred_opt()
            .ok_or_else(out_of_range)?;
        let last_day = end
            .with_timezone(&tz)
            .date_naive()
            .succ_opt()
            .ok_or_else(out_of_range)?;
        Ok(Self {
            start,
            len,
            tz,
            first_day,
            last_day,
        })
    }

    /// Number of slots in the period.
    pub(crate) fn len(&self) -> usize {
        self.len
    }

    /// Start of slot `i` (which may be `len`, the end of the grid).
    pub(crate) fn at(&self, i: usize) -> DateTime<Utc> {
        self.start + Duration::minutes(i as i64 * SLOT_MINUTES as i64)
    }

    /// Slot starting exactly at `t`: `Ok(None)` outside the period, an error
    /// when `t` is off the 15-minute grid.
    pub(crate) fn slot_at(&self, t: DateTime<Utc>) -> Result<Option<usize>, InvalidInput> {
        let secs = (t - self.start).num_seconds();
        if secs % SLOT_SECONDS != 0 || t.timestamp_subsec_nanos() != 0 {
            return Err(InvalidInput::new("time must be on the 15-minute grid"));
        }
        let i = secs.div_euclid(SLOT_SECONDS);
        Ok((0..self.len as i64).contains(&i).then_some(i as usize))
    }

    /// Every slot that overlaps `interval`, clipped to the period.
    pub(crate) fn slots_of(&self, interval: &Interval) -> Result<SlotSet, InvalidInput> {
        if interval.end < interval.start {
            return Err(InvalidInput::new("interval must not end before it starts"));
        }
        let mut set = SlotSet::empty(self.len);
        let from = (interval.start - self.start).num_seconds();
        let to = (interval.end - self.start).num_seconds();
        let first = from.div_euclid(SLOT_SECONDS).max(0);
        let last = (to + SLOT_SECONDS - 1)
            .div_euclid(SLOT_SECONDS)
            .min(self.len as i64);
        if first < last {
            set.insert_range(first as usize, last as usize);
        }
        Ok(set)
    }

    /// Union of the slots of every interval.
    pub(crate) fn slots_of_all(&self, intervals: &[Interval]) -> Result<SlotSet, InvalidInput> {
        intervals
            .iter()
            .try_fold(SlotSet::empty(self.len), |acc, iv| {
                Ok(acc.or(&self.slots_of(iv)?))
            })
    }

    /// The slots of `person`'s bookings, naming the person when one is
    /// invalid so a bad row can be traced.
    pub(crate) fn booked_slots(&self, person: &Person) -> Result<SlotSet, InvalidInput> {
        self.slots_of_all(&person.booked)
            .map_err(|e| InvalidInput::new(format!("person {}: {}", person.id, e.0)))
    }

    /// The set as maximal intervals, earliest first.
    pub(crate) fn intervals_of(&self, set: &SlotSet) -> Vec<Interval> {
        let mut out: Vec<Interval> = Vec::new();
        for i in set.iter() {
            match out.last_mut() {
                Some(last) if last.end == self.at(i) => last.end = self.at(i + 1),
                _ => out.push(Interval::new(self.at(i), self.at(i + 1))),
            }
        }
        out
    }

    /// Marks the slot starting at local `date` + `minute` (in the grid's
    /// zone). A time skipped by a daylight-saving change marks nothing; a
    /// time that happens twice marks both.
    fn mark_local(&self, set: &mut SlotSet, date: NaiveDate, minute: u32) {
        let naive =
            date.and_hms_opt(0, 0, 0).expect("midnight exists") + Duration::minutes(minute as i64);
        let instants = match self.tz.from_local_datetime(&naive) {
            LocalResult::Single(t) => vec![t],
            LocalResult::Ambiguous(a, b) => vec![a, b],
            LocalResult::None => vec![],
        };
        for t in instants {
            if let Ok(Some(i)) = self.slot_at(t.with_timezone(&Utc)) {
                set.insert(i);
            }
        }
    }
}

/// Checks a local `(start_minute, end_minute)` range.
fn check_range(start: u16, end: u16) -> Result<(), InvalidInput> {
    let step = SLOT_MINUTES as u16;
    if !start.is_multiple_of(step) || !end.is_multiple_of(step) {
        return Err(InvalidInput::new(
            "availability times must be multiples of 15 minutes",
        ));
    }
    if start >= end || end > 1440 {
        return Err(InvalidInput::new(
            "availability ranges must end after they start, by midnight",
        ));
    }
    Ok(())
}

/// The slots of the grid covered by weekly `rules`, where a date with
/// `overrides` uses only those overrides' ranges instead of that weekday's
/// rules.
pub(crate) fn expand(
    rules: &[WeeklyRule],
    overrides: &[DateOverride],
    grid: &Grid,
) -> Result<SlotSet, InvalidInput> {
    for rule in rules {
        check_range(rule.start_minute, rule.end_minute)?;
    }
    for o in overrides {
        for (start, end) in &o.ranges {
            check_range(*start, *end)?;
        }
    }

    let mut set = SlotSet::empty(grid.len());
    for date in grid
        .first_day
        .iter_days()
        .take_while(|d| *d <= grid.last_day)
    {
        let day_overrides: Vec<&DateOverride> =
            overrides.iter().filter(|o| o.date == date).collect();
        let ranges: Vec<(u16, u16)> = if day_overrides.is_empty() {
            rules
                .iter()
                .filter(|r| r.weekday == date.weekday())
                .map(|r| (r.start_minute, r.end_minute))
                .collect()
        } else {
            day_overrides
                .iter()
                .flat_map(|o| o.ranges.iter().copied())
                .collect()
        };
        for (start, end) in ranges {
            for minute in (start..end).step_by(SLOT_MINUTES as usize) {
                grid.mark_local(&mut set, date, minute as u32);
            }
        }
    }
    Ok(set)
}

/// A person's free and booked time over the calendar period, as merged
/// intervals, for showing them their availability.
pub fn expand_availability(
    calendar: &Calendar,
    person: &Person,
) -> Result<Availability, InvalidInput> {
    let grid = Grid::new(calendar)?;
    let available = expand(&person.rules, &person.overrides, &grid)?;
    let booked = grid.booked_slots(person)?;
    Ok(Availability {
        free: grid.intervals_of(&available.and_not(&booked)),
        booked: grid.intervals_of(&booked),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::Weekday;
    use chrono_tz::{Australia::Sydney, UTC};

    fn utc(y: i32, mo: u32, d: u32, h: u32, mi: u32) -> DateTime<Utc> {
        Utc.with_ymd_and_hms(y, mo, d, h, mi, 0).unwrap()
    }

    fn grid(start: DateTime<Utc>, end: DateTime<Utc>, tz: Tz) -> Grid {
        Grid::new(&Calendar {
            period: Interval::new(start, end),
            timezone: tz,
        })
        .unwrap()
    }

    /// Two weeks from Monday 1 March 2027, in UTC.
    fn two_weeks_utc() -> Grid {
        grid(utc(2027, 3, 1, 0, 0), utc(2027, 3, 15, 0, 0), UTC)
    }

    fn rule(weekday: Weekday, start: (u16, u16), end: (u16, u16)) -> WeeklyRule {
        WeeklyRule {
            weekday,
            start_minute: start.0 * 60 + start.1,
            end_minute: end.0 * 60 + end.1,
        }
    }

    fn date(y: i32, m: u32, d: u32) -> NaiveDate {
        NaiveDate::from_ymd_opt(y, m, d).unwrap()
    }

    /// The set as merged UTC intervals.
    fn spans(g: &Grid, s: &SlotSet) -> Vec<(DateTime<Utc>, DateTime<Utc>)> {
        g.intervals_of(s)
            .into_iter()
            .map(|iv| (iv.start, iv.end))
            .collect()
    }

    #[test]
    fn weekly_rule_fills_matching_weekdays() {
        let g = two_weeks_utc();
        let s = expand(&[rule(Weekday::Mon, (10, 0), (11, 0))], &[], &g).unwrap();
        assert_eq!(
            spans(&g, &s),
            [
                (utc(2027, 3, 1, 10, 0), utc(2027, 3, 1, 11, 0)),
                (utc(2027, 3, 8, 10, 0), utc(2027, 3, 8, 11, 0)),
            ]
        );
        assert_eq!(s.iter().count(), 8);
    }

    #[test]
    fn override_unavailable_clears_whole_day() {
        let g = two_weeks_utc();
        let off = DateOverride {
            date: date(2027, 3, 1),
            ranges: vec![],
        };
        let s = expand(&[rule(Weekday::Mon, (10, 0), (11, 0))], &[off], &g).unwrap();
        assert_eq!(
            spans(&g, &s),
            [(utc(2027, 3, 8, 10, 0), utc(2027, 3, 8, 11, 0))]
        );
    }

    #[test]
    fn override_ranges_replace_that_days_rules() {
        let g = two_weeks_utc();
        let only_afternoon = DateOverride {
            date: date(2027, 3, 1),
            ranges: vec![(14 * 60, 15 * 60)],
        };
        let s = expand(
            &[rule(Weekday::Mon, (10, 0), (11, 0))],
            &[only_afternoon],
            &g,
        )
        .unwrap();
        assert_eq!(
            spans(&g, &s),
            [
                (utc(2027, 3, 1, 14, 0), utc(2027, 3, 1, 15, 0)),
                (utc(2027, 3, 8, 10, 0), utc(2027, 3, 8, 11, 0)),
            ]
        );
    }

    #[test]
    fn rules_outside_period_are_ignored() {
        let g = grid(utc(2027, 3, 1, 10, 30), utc(2027, 3, 8, 10, 15), UTC);
        let s = expand(&[rule(Weekday::Mon, (10, 0), (11, 0))], &[], &g).unwrap();
        assert_eq!(
            spans(&g, &s),
            [
                (utc(2027, 3, 1, 10, 30), utc(2027, 3, 1, 11, 0)),
                (utc(2027, 3, 8, 10, 0), utc(2027, 3, 8, 10, 15)),
            ]
        );
        // An override for a date outside the period adds nothing.
        let far = DateOverride {
            date: date(2027, 5, 1),
            ranges: vec![(0, 1440)],
        };
        assert!(expand(&[], &[far], &g).unwrap().is_empty());
    }

    #[test]
    fn dst_start_day_shifts_correctly() {
        // Sydney moves from UTC+10 to UTC+11 at 02:00 on Sunday 4 October 2026.
        let start = Sydney
            .with_ymd_and_hms(2026, 9, 27, 0, 0, 0)
            .unwrap()
            .with_timezone(&Utc);
        let g = grid(start, start + Duration::days(14), Sydney);
        let s = expand(&[rule(Weekday::Sun, (9, 0), (10, 0))], &[], &g).unwrap();
        assert_eq!(
            spans(&g, &s),
            [
                (utc(2026, 9, 26, 23, 0), utc(2026, 9, 27, 0, 0)), // 09:00 AEST
                (utc(2026, 10, 3, 22, 0), utc(2026, 10, 3, 23, 0)), // 09:00 AEDT
            ]
        );
        // 02:00-03:00 does not exist on the change day.
        let gap = expand(&[rule(Weekday::Sun, (2, 0), (3, 0))], &[], &g).unwrap();
        assert_eq!(
            spans(&g, &gap),
            [(utc(2026, 9, 26, 16, 0), utc(2026, 9, 26, 17, 0))]
        );
    }

    #[test]
    fn dst_end_day_shifts_correctly() {
        // Sydney moves from UTC+11 back to UTC+10 at 03:00 on Sunday 4 April 2027.
        let start = Sydney
            .with_ymd_and_hms(2027, 3, 28, 0, 0, 0)
            .unwrap()
            .with_timezone(&Utc);
        let g = grid(start, start + Duration::days(14), Sydney);
        let s = expand(&[rule(Weekday::Sun, (9, 0), (10, 0))], &[], &g).unwrap();
        assert_eq!(
            spans(&g, &s),
            [
                (utc(2027, 3, 27, 22, 0), utc(2027, 3, 27, 23, 0)), // 09:00 AEDT
                (utc(2027, 4, 3, 23, 0), utc(2027, 4, 4, 0, 0)),    // 09:00 AEST
            ]
        );
        // 02:00-03:00 happens twice on the change day: both are available.
        let twice = expand(
            &[],
            &[DateOverride {
                date: date(2027, 4, 4),
                ranges: vec![(2 * 60, 3 * 60)],
            }],
            &g,
        )
        .unwrap();
        assert_eq!(
            spans(&g, &twice),
            [(utc(2027, 4, 3, 15, 0), utc(2027, 4, 3, 17, 0))]
        );
    }

    #[test]
    fn overlapping_rules_merge() {
        let g = two_weeks_utc();
        let s = expand(
            &[
                rule(Weekday::Mon, (10, 0), (11, 0)),
                rule(Weekday::Mon, (10, 30), (12, 0)),
            ],
            &[],
            &g,
        )
        .unwrap();
        assert_eq!(
            spans(&g, &s),
            [
                (utc(2027, 3, 1, 10, 0), utc(2027, 3, 1, 12, 0)),
                (utc(2027, 3, 8, 10, 0), utc(2027, 3, 8, 12, 0)),
            ]
        );
    }

    #[test]
    fn rule_times_must_be_15_minute_steps() {
        let g = two_weeks_utc();
        let bad = WeeklyRule {
            weekday: Weekday::Mon,
            start_minute: 610,
            end_minute: 660,
        };
        assert!(expand(&[bad], &[], &g).is_err());
        let backwards = rule(Weekday::Mon, (11, 0), (10, 0));
        assert!(expand(&[backwards], &[], &g).is_err());
        let past_midnight = rule(Weekday::Mon, (23, 0), (24, 15));
        assert!(expand(&[past_midnight], &[], &g).is_err());
    }

    #[test]
    fn period_must_start_on_the_grid() {
        let cal = Calendar {
            period: Interval::new(utc(2027, 3, 1, 10, 5), utc(2027, 3, 2, 0, 0)),
            timezone: UTC,
        };
        assert!(Grid::new(&cal).is_err());
    }

    #[test]
    fn period_length_is_checked() {
        let start = utc(2027, 3, 1, 0, 0);
        let accepted = |length: Duration| {
            Grid::new(&Calendar {
                period: Interval::new(start, start + length),
                timezone: UTC,
            })
            .is_ok()
        };
        assert!(!accepted(Duration::days(-1)), "ends before it starts");
        assert!(!accepted(Duration::zero()), "empty");
        assert!(!accepted(Duration::minutes(10)), "shorter than a slot");
        assert!(accepted(Duration::minutes(15)));
        assert!(accepted(Duration::days(366)));
        assert!(!accepted(Duration::days(367)), "too long");
    }

    #[test]
    fn booking_blocks_every_slot_it_touches() {
        let g = two_weeks_utc();
        let blocked = |start, end| {
            let slots = g.slots_of(&Interval::new(start, end)).unwrap();
            spans(&g, &slots)
        };
        // Started before the period: the part inside still counts.
        assert_eq!(
            blocked(utc(2027, 2, 28, 23, 30), utc(2027, 3, 1, 0, 30)),
            [(utc(2027, 3, 1, 0, 0), utc(2027, 3, 1, 0, 30))]
        );
        // Off the 15-minute grid at both ends: whole slots are blocked.
        assert_eq!(
            blocked(utc(2027, 3, 1, 10, 5), utc(2027, 3, 1, 10, 20)),
            [(utc(2027, 3, 1, 10, 0), utc(2027, 3, 1, 10, 30))]
        );
    }

    #[test]
    fn period_at_the_ends_of_the_date_range_is_rejected() {
        let min = DateTime::<Utc>::MIN_UTC;
        let low = Calendar {
            period: Interval::new(min, min + Duration::days(1)),
            timezone: UTC,
        };
        assert!(Grid::new(&low).is_err());
        let max = DateTime::<Utc>::MAX_UTC
            .date_naive()
            .and_hms_opt(0, 0, 0)
            .unwrap()
            .and_utc();
        let high = Calendar {
            period: Interval::new(max - Duration::days(1), max),
            timezone: UTC,
        };
        assert!(Grid::new(&high).is_err());
    }

    #[test]
    fn bad_booking_names_its_person() {
        let cal = Calendar {
            period: Interval::new(utc(2027, 3, 1, 0, 0), utc(2027, 3, 2, 0, 0)),
            timezone: UTC,
        };
        let person = Person {
            id: 7,
            rules: vec![],
            overrides: vec![],
            booked: vec![Interval::new(
                utc(2027, 3, 1, 11, 0),
                utc(2027, 3, 1, 10, 0),
            )],
            load: 1,
        };
        let err = expand_availability(&cal, &person).unwrap_err();
        assert!(err.0.contains("person 7"), "{err}");
    }

    #[test]
    fn expand_availability_splits_free_and_booked() {
        let cal = Calendar {
            period: Interval::new(utc(2027, 3, 1, 0, 0), utc(2027, 3, 2, 0, 0)),
            timezone: UTC,
        };
        let person = Person {
            id: 1,
            rules: vec![rule(Weekday::Mon, (10, 0), (12, 0))],
            overrides: vec![],
            booked: vec![Interval::new(
                utc(2027, 3, 1, 10, 30),
                utc(2027, 3, 1, 11, 0),
            )],
            load: 1,
        };
        let a = expand_availability(&cal, &person).unwrap();
        assert_eq!(
            a.free,
            [
                Interval::new(utc(2027, 3, 1, 10, 0), utc(2027, 3, 1, 10, 30)),
                Interval::new(utc(2027, 3, 1, 11, 0), utc(2027, 3, 1, 12, 0)),
            ]
        );
        assert_eq!(
            a.booked,
            [Interval::new(
                utc(2027, 3, 1, 10, 30),
                utc(2027, 3, 1, 11, 0)
            )]
        );
    }
}
