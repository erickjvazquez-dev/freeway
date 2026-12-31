//! Five-field schedules as `cron` writes them: minute, hour, day of the
//! month, month, day of the week. Times are UTC.
//!
//! Each field is `*`, a number, a range `a-b`, a list `a,b,c`, or any of
//! those with a step (`*/15`, `10-40/10`). Days of the week run 0 to 6 from
//! Sunday, and 7 is Sunday too. When both day fields are restricted, a time
//! matches if either does, as in cron.

/// A parsed schedule: which values of each field it fires at.
#[derive(Clone, Debug, PartialEq)]
pub struct Schedule {
    minutes: u64,
    hours: u64,
    days: u64,
    months: u64,
    weekdays: u64,
    day_any: bool,
    weekday_any: bool,
}

fn field(text: &str, low: u32, high: u32, what: &str) -> Result<u64, String> {
    let bad = || {
        format!("the {what} field `{text}` is not valid ({low}-{high}, *, lists, ranges, steps)")
    };
    let mut bits = 0u64;
    for part in text.split(',') {
        let (range, step) = match part.split_once('/') {
            Some((range, step)) => (range, step.parse::<u32>().map_err(|_| bad())?),
            None => (part, 1),
        };
        if step == 0 {
            return Err(bad());
        }
        let (from, to) = if range == "*" {
            (low, high)
        } else if let Some((a, b)) = range.split_once('-') {
            (a.parse().map_err(|_| bad())?, b.parse().map_err(|_| bad())?)
        } else {
            let one: u32 = range.parse().map_err(|_| bad())?;
            // `5/15` means from 5 on, every 15.
            (one, if part.contains('/') { high } else { one })
        };
        if from < low || to > high || from > to {
            return Err(bad());
        }
        let mut value = from;
        while value <= to {
            bits |= 1 << value;
            value += step;
        }
    }
    Ok(bits)
}

impl Schedule {
    pub fn parse(text: &str) -> Result<Self, String> {
        let parts: Vec<&str> = text.split_whitespace().collect();
        let [minute, hour, day, month, weekday] = parts.as_slice() else {
            return Err(
                "a schedule has five fields: minute hour day-of-month month day-of-week (UTC), such as `0 3 * * *`"
                    .into(),
            );
        };
        let mut weekdays = field(weekday, 0, 7, "day-of-week")?;
        if weekdays & (1 << 7) != 0 {
            weekdays = (weekdays | 1) & !(1 << 7);
        }
        Ok(Schedule {
            minutes: field(minute, 0, 59, "minute")?,
            hours: field(hour, 0, 23, "hour")?,
            days: field(day, 1, 31, "day-of-month")?,
            months: field(month, 1, 12, "month")?,
            weekdays,
            day_any: day.starts_with('*'),
            weekday_any: weekday.starts_with('*'),
        })
    }

    /// True if the schedule fired in a minute after the one that holds
    /// `before`, up to and with the one that holds `now`. Looks back at most
    /// `LOOK_BACK` minutes.
    pub fn fired_since(&self, before: i64, now: i64) -> bool {
        const LOOK_BACK: i64 = 62 * 24 * 60;
        let now = now.div_euclid(60);
        let first = (before.div_euclid(60) + 1).max(now - LOOK_BACK);
        (first..=now).rev().any(|minute| self.fires_at(minute * 60))
    }

    /// True if the schedule fires in the minute that holds `unix_seconds`.
    pub fn fires_at(&self, unix_seconds: i64) -> bool {
        let (month, day, weekday, hour, minute) = civil(unix_seconds);
        let on = |bits: u64, value: u32| bits & (1 << value) != 0;
        let day_ok = match (self.day_any, self.weekday_any) {
            (true, true) => true,
            (false, true) => on(self.days, day),
            (true, false) => on(self.weekdays, weekday),
            (false, false) => on(self.days, day) || on(self.weekdays, weekday),
        };
        on(self.minutes, minute) && on(self.hours, hour) && on(self.months, month) && day_ok
    }
}

/// A moment given in seconds since 1970, as `2026-12-31T21:48:00Z`.
pub fn utc(unix_seconds: i64) -> String {
    let (month, day, _, hour, minute) = civil(unix_seconds);
    let second = unix_seconds.rem_euclid(60);
    // The middle of the same month is never in another year.
    let since_january = i64::from(month - 1) * 30 + 15;
    let days = unix_seconds.div_euclid(86_400) - i64::from(day) + 15 - since_january;
    let year = 1970 + (days as f64 / 365.2425).round() as i64;
    format!("{year:04}-{month:02}-{day:02}T{hour:02}:{minute:02}:{second:02}Z")
}

/// Month, day of the month, day of the week (0 is Sunday), hour and minute,
/// in UTC, of a moment given in seconds since 1970.
fn civil(unix_seconds: i64) -> (u32, u32, u32, u32, u32) {
    let days = unix_seconds.div_euclid(86_400);
    let secs = unix_seconds.rem_euclid(86_400);
    // Days to a date, after Howard Hinnant's `civil_from_days`.
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let month = (if mp < 10 { mp + 3 } else { mp - 9 }) as u32;
    let _ = era;
    // 1970-01-01 was a Thursday.
    let weekday = (days + 4).rem_euclid(7) as u32;
    (
        month,
        day,
        weekday,
        (secs / 3600) as u32,
        (secs % 3600 / 60) as u32,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Seconds since 1970 of a UTC time, worked out the slow way.
    fn at(year: i64, month: u32, day: u32, hour: i64, minute: i64) -> i64 {
        let leap = |y: i64| (y % 4 == 0 && y % 100 != 0) || y % 400 == 0;
        let mut days = 0i64;
        for y in 1970..year {
            days += if leap(y) { 366 } else { 365 };
        }
        let lengths = [
            31,
            if leap(year) { 29 } else { 28 },
            31,
            30,
            31,
            30,
            31,
            31,
            30,
            31,
            30,
            31,
        ];
        days += lengths[..(month - 1) as usize].iter().sum::<i64>() + i64::from(day) - 1;
        days * 86_400 + hour * 3600 + minute * 60
    }

    #[test]
    fn a_moment_is_written_with_its_year() {
        assert_eq!(utc(0), "1970-01-01T00:00:00Z");
        assert_eq!(utc(951_782_399), "2000-02-28T23:59:59Z");
        for year in 1970..2200 {
            for (month, day) in [(1, 1), (2, 28), (3, 1), (6, 30), (12, 31)] {
                let said = utc(at(year, month, day, 23, 59) + 7);
                assert_eq!(said, format!("{year}-{month:02}-{day:02}T23:59:07Z"));
            }
        }
    }

    #[test]
    fn dates_are_worked_out_right() {
        assert_eq!(civil(0), (1, 1, 4, 0, 0));
        // 2026-12-26 was a Saturday; 2024-02-29 a Thursday; 2000-02-29 a Tuesday.
        assert_eq!(civil(at(2026, 12, 26, 18, 45) + 59), (12, 26, 6, 18, 45));
        assert_eq!(civil(at(2024, 2, 29, 23, 59)), (2, 29, 4, 23, 59));
        assert_eq!(civil(at(2000, 2, 29, 0, 0)), (2, 29, 2, 0, 0));
        assert_eq!(civil(at(2100, 3, 1, 12, 0)), (3, 1, 1, 12, 0));
        // Every day of four years agrees with the slow way.
        let mut expected = (2023i64, 1u32, 1u32);
        let leap = |y: i64| (y % 4 == 0 && y % 100 != 0) || y % 400 == 0;
        for n in 0..(365 * 4 + 1) {
            let (month, day, _, _, _) = civil(at(2023, 1, 1, 0, 0) + n * 86_400);
            assert_eq!((month, day), (expected.1, expected.2), "day {n}");
            let lengths = [
                31,
                if leap(expected.0) { 29 } else { 28 },
                31,
                30,
                31,
                30,
                31,
                31,
                30,
                31,
                30,
                31,
            ];
            expected.2 += 1;
            if expected.2 > lengths[(expected.1 - 1) as usize] {
                expected = (expected.0, expected.1 + 1, 1);
                if expected.1 > 12 {
                    expected = (expected.0 + 1, 1, 1);
                }
            }
        }
    }

    #[test]
    fn schedules_fire_when_cron_would() {
        let fires = |text: &str, when: i64| Schedule::parse(text).unwrap().fires_at(when);
        let sat = at(2026, 12, 26, 3, 0); // a Saturday
        assert!(fires("* * * * *", sat + 17 * 60));
        assert!(fires("0 3 * * *", sat) && fires("0 3 * * *", sat + 59));
        assert!(!fires("0 3 * * *", sat + 60) && !fires("0 3 * * *", sat - 3600));
        assert!(fires("*/15 * * * *", sat + 45 * 60) && !fires("*/15 * * * *", sat + 44 * 60));
        assert!(fires("0 1-5 * * *", sat) && !fires("0 4-5 * * *", sat));
        assert!(fires("0,30 3 * * *", sat + 30 * 60) && !fires("0,30 3 * * *", sat + 15 * 60));
        assert!(
            fires("10-40/10 * * * *", sat + 30 * 60) && !fires("10-40/10 * * * *", sat + 50 * 60)
        );
        assert!(fires("5/20 * * * *", sat + 25 * 60) && !fires("5/20 * * * *", sat));
        // Days of the week: Saturday is 6; Sunday is 0 and 7.
        assert!(fires("0 3 * * 6", sat) && !fires("0 3 * * 1-5", sat));
        assert!(fires("0 3 * * 7", sat + 86_400) && fires("0 3 * * 0", sat + 86_400));
        // Month and day of the month.
        assert!(
            fires("0 3 26 12 *", sat) && !fires("0 3 25 12 *", sat) && !fires("0 3 26 11 *", sat)
        );
        // Both day fields set: either is enough, as in cron.
        assert!(fires("0 3 1 * 6", sat) && fires("0 3 26 * 1", sat) && !fires("0 3 1 * 1", sat));
    }

    #[test]
    fn a_time_that_was_missed_is_still_found() {
        let nightly = Schedule::parse("0 3 * * *").unwrap();
        let three = at(2026, 12, 26, 3, 0);
        assert!(nightly.fired_since(three - 60, three));
        assert!(nightly.fired_since(three - 60, three + 5 * 3600));
        assert!(
            !nightly.fired_since(three, three + 59),
            "once in its minute"
        );
        assert!(!nightly.fired_since(three, three + 86_399));
        assert!(nightly.fired_since(three, three + 86_400));
        assert!(!nightly.fired_since(three + 60, three), "a clock set back");
        let yearly = Schedule::parse("0 0 1 1 *").unwrap();
        assert!(!yearly.fired_since(0, three), "too long ago to matter");
    }

    #[test]
    fn schedules_that_make_no_sense_are_refused() {
        for bad in [
            "",
            "* * * *",
            "* * * * * *",
            "60 * * * *",
            "* 24 * * *",
            "* * 0 * *",
            "* * 32 * *",
            "* * * 13 *",
            "* * * * 8",
            "*/0 * * * *",
            "5-1 * * * *",
            "a * * * *",
            "1,,2 * * * *",
            "-1 * * * *",
            "@daily",
            "1- * * * *",
        ] {
            assert!(Schedule::parse(bad).is_err(), "{bad:?}");
        }
        assert!(
            Schedule::parse("  0   3 * * *  ").is_ok(),
            "extra spaces are fine"
        );
    }
}
