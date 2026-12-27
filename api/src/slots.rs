//! Pure slot calculation: opening hours minus everything already taken.

use chrono::{DateTime, Duration, NaiveDate, NaiveTime, TimeZone, Utc};
use chrono_tz::Tz;

/// Visits start on a fixed grid counted from the beginning of each window.
const STEP_MIN: i64 = 60;

#[derive(Debug, Clone, Copy)]
pub struct Window {
    pub start: NaiveTime,
    pub end: NaiveTime,
}

pub struct Rules<'a> {
    pub tz: Tz,
    pub duration: Duration,
    pub buffer: Duration,
    /// Nothing may start before this moment (now + minimum notice).
    pub earliest: DateTime<Utc>,
    /// Other visits: hours they block are reported as taken.
    pub booked: &'a [Span],
    /// Time off: hours it covers are left out, as if the practice were closed.
    pub closed: &'a [Span],
}

pub type Span = (DateTime<Utc>, DateTime<Utc>);

#[derive(Debug, Default)]
pub struct DaySlots {
    pub free: Vec<DateTime<Tz>>,
    pub taken: Vec<DateTime<Tz>>,
}

pub fn day_slots(date: NaiveDate, windows: &[Window], rules: &Rules) -> DaySlots {
    let mut slots = DaySlots::default();
    for window in windows {
        let end = date.and_time(window.end);
        let mut cursor = date.and_time(window.start);
        while cursor + rules.duration <= end {
            // `earliest()` is None for local times skipped by the spring clock change.
            if let Some(start) = rules.tz.from_local_datetime(&cursor).earliest() {
                let start_utc = start.with_timezone(&Utc);
                let blocked_until = start_utc + rules.duration + rules.buffer;
                let hits = |spans: &[Span]| spans.iter().any(|(from, to)| blocked_until > *from && start_utc < *to);
                if start_utc >= rules.earliest && !hits(rules.closed) {
                    if hits(rules.booked) { slots.taken.push(start) } else { slots.free.push(start) }
                }
            }
            cursor += Duration::minutes(STEP_MIN);
        }
    }
    for list in [&mut slots.free, &mut slots.taken] {
        list.sort();
        list.dedup();
    }
    slots
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono_tz::Europe::Warsaw;

    fn t(h: u32, m: u32) -> NaiveTime {
        NaiveTime::from_hms_opt(h, m, 0).unwrap()
    }
    fn d(y: i32, m: u32, day: u32) -> NaiveDate {
        NaiveDate::from_ymd_opt(y, m, day).unwrap()
    }
    fn utc(date: NaiveDate, h: u32, m: u32) -> DateTime<Utc> {
        Warsaw.from_local_datetime(&date.and_time(t(h, m))).unwrap().with_timezone(&Utc)
    }
    fn run(
        date: NaiveDate,
        windows: &[(NaiveTime, NaiveTime)],
        duration: i64,
        busy: &[(DateTime<Utc>, DateTime<Utc>)],
        earliest: DateTime<Utc>,
    ) -> Vec<String> {
        let windows: Vec<_> = windows.iter().map(|&(start, end)| Window { start, end }).collect();
        let rules = Rules {
            tz: Warsaw,
            duration: Duration::minutes(duration),
            buffer: Duration::minutes(10),
            earliest,
            booked: busy,
            closed: &[],
        };
        day_slots(date, &windows, &rules).free.iter().map(|s| s.format("%H:%M%:z").to_string()).collect()
    }

    const LONG_AGO: DateTime<Utc> = DateTime::<Utc>::MIN_UTC;

    #[test]
    fn fills_the_window_without_running_past_its_end() {
        let day = d(2027, 1, 11);
        assert_eq!(run(day, &[(t(9, 0), t(12, 0))], 50, &[], LONG_AGO), ["09:00+01:00", "10:00+01:00", "11:00+01:00"]);
        assert_eq!(run(day, &[(t(9, 0), t(12, 0))], 80, &[], LONG_AGO), ["09:00+01:00", "10:00+01:00"]);
    }

    #[test]
    fn long_visit_needs_room_before_the_next_booking() {
        let day = d(2027, 1, 11);
        let busy = [(utc(day, 11, 0), utc(day, 12, 0))];
        assert_eq!(run(day, &[(t(9, 0), t(14, 0))], 80, &busy, LONG_AGO), ["09:00+01:00", "12:00+01:00"]);
        // A 50-minute visit plus its break fits exactly up to the booking.
        assert_eq!(
            run(day, &[(t(9, 0), t(13, 0))], 50, &busy, LONG_AGO),
            ["09:00+01:00", "10:00+01:00", "12:00+01:00"]
        );
    }

    #[test]
    fn booked_hours_are_taken_but_time_off_is_left_out() {
        let day = d(2027, 1, 11);
        let rules = Rules {
            tz: Warsaw,
            duration: Duration::minutes(50),
            buffer: Duration::minutes(10),
            earliest: utc(day, 10, 0),
            booked: &[(utc(day, 9, 0), utc(day, 11, 0))],
            closed: &[(utc(day, 12, 0), utc(day, 13, 0))],
        };
        let slots = day_slots(day, &[Window { start: t(9, 0), end: t(14, 0) }], &rules);
        let hours = |list: &[DateTime<Tz>]| list.iter().map(|s| s.format("%H").to_string()).collect::<Vec<_>>();
        // 9:00 is booked too, but it is already too late to book it.
        assert_eq!(hours(&slots.taken), ["10"]);
        assert_eq!(hours(&slots.free), ["11", "13"]);
    }

    #[test]
    fn respects_minimum_notice() {
        let day = d(2027, 1, 11);
        assert_eq!(run(day, &[(t(9, 0), t(12, 0))], 50, &[], utc(day, 9, 1)), ["10:00+01:00", "11:00+01:00"]);
    }

    #[test]
    fn overlapping_windows_do_not_duplicate_slots() {
        let day = d(2027, 1, 11);
        assert_eq!(
            run(day, &[(t(9, 0), t(11, 0)), (t(10, 0), t(12, 0))], 50, &[], LONG_AGO),
            ["09:00+01:00", "10:00+01:00", "11:00+01:00"]
        );
    }

    #[test]
    fn clock_changes_keep_local_hours() {
        // 28 March 2027: 02:00 does not exist in Poland.
        assert_eq!(run(d(2027, 3, 28), &[(t(1, 0), t(4, 0))], 50, &[], LONG_AGO), ["01:00+01:00", "03:00+02:00"]);
        assert_eq!(run(d(2027, 7, 5), &[(t(9, 0), t(10, 0))], 50, &[], LONG_AGO), ["09:00+02:00"]);
    }
}
