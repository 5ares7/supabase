//! The schedule language of `pg_cron`: five cron fields in UTC, `$` for the
//! last day of the month, or `N seconds`. `cron.is_valid_schedule` accepts the
//! same language so that bad schedules are rejected when saved.

use chrono::{DateTime, Datelike, Timelike, Utc};

#[derive(Debug, PartialEq, Eq)]
pub enum Schedule {
    Seconds(u32),
    Calendar(Calendar),
}

/// Each field is a bit set indexed by value.
#[derive(Debug, PartialEq, Eq)]
pub struct Calendar {
    minutes: u64,
    hours: u64,
    days: u64,
    last_day: bool,
    months: u64,
    weekdays: u64,
    any_day: bool,
    any_weekday: bool,
}

const MONTHS: [&str; 12] = ["jan", "feb", "mar", "apr", "may", "jun", "jul", "aug", "sep", "oct", "nov", "dec"];
const WEEKDAYS: [&str; 7] = ["sun", "mon", "tue", "wed", "thu", "fri", "sat"];

impl Schedule {
    pub fn parse(text: &str) -> Option<Self> {
        let fields: Vec<&str> = text.split_ascii_whitespace().collect();
        if let [count, unit] = fields[..]
            && (unit.eq_ignore_ascii_case("second") || unit.eq_ignore_ascii_case("seconds"))
        {
            return digits(count).filter(|n| (1..=59).contains(n)).map(Self::Seconds);
        }
        let [minute, hour, day, month, weekday] = fields[..] else { return None };
        let mut last_day = false;
        let mut days = 0;
        for item in day.split(',') {
            if item == "$" {
                last_day = true;
            } else {
                days |= item_bits(item, 1, 31, &[])?;
            }
        }
        // Sunday is both 0 and 7.
        let weekdays = field_bits(weekday, 0, 7, &WEEKDAYS)?;
        Some(Self::Calendar(Calendar {
            minutes: field_bits(minute, 0, 59, &[])?,
            hours: field_bits(hour, 0, 23, &[])?,
            days,
            last_day,
            months: field_bits(month, 1, 12, &MONTHS)?,
            weekdays: weekdays | (weekdays >> 7),
            any_day: day.starts_with('*'),
            any_weekday: weekday.starts_with('*'),
        }))
    }
}

impl Calendar {
    /// Whether a job with this schedule runs in the minute that contains `at`.
    pub fn matches(&self, at: DateTime<Utc>) -> bool {
        let has = |set: u64, value: u32| set & (1 << value) != 0;
        let last_of_month = at.date_naive().succ_opt().is_none_or(|next| next.month() != at.month());
        let day = has(self.days, at.day()) || (self.last_day && last_of_month);
        let weekday = has(self.weekdays, at.weekday().num_days_from_sunday());
        // As in Vixie cron: when both day fields are restricted either one is enough.
        let date = if self.any_day || self.any_weekday { day && weekday } else { day || weekday };
        has(self.minutes, at.minute()) && has(self.hours, at.hour()) && has(self.months, at.month()) && date
    }
}

fn digits(text: &str) -> Option<u32> {
    (!text.is_empty() && text.len() <= 2 && text.bytes().all(|b| b.is_ascii_digit())).then(|| text.parse().ok())?
}

fn field_bits(field: &str, lowest: u32, highest: u32, names: &[&str]) -> Option<u64> {
    field.split(',').try_fold(0, |set, item| Some(set | item_bits(item, lowest, highest, names)?))
}

fn item_bits(item: &str, lowest: u32, highest: u32, names: &[&str]) -> Option<u64> {
    let (range, step) = match item.split_once('/') {
        Some((range, step)) => (range, Some(digits(step).filter(|s| *s > 0)?)),
        None => (item, None),
    };
    let value = |text: &str| {
        digits(text)
            .or_else(|| (lowest..).zip(names).find(|(_, name)| name.eq_ignore_ascii_case(text)).map(|(n, _)| n))
            .filter(|n| (lowest..=highest).contains(n))
    };
    let (from, to) = match range.split_once('-') {
        _ if range == "*" => (lowest, highest),
        Some((from, to)) => (value(from)?, value(to)?),
        // A step needs something to step through.
        None if step.is_none() => (value(range)?, value(range)?),
        None => return None,
    };
    (from <= to).then(|| (from..=to).step_by(step.unwrap_or(1) as usize).fold(0, |set, n| set | (1 << n)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;

    fn at(y: i32, mo: u32, d: u32, h: u32, mi: u32) -> DateTime<Utc> {
        Utc.with_ymd_and_hms(y, mo, d, h, mi, 0).unwrap()
    }

    fn runs(schedule: &str, when: DateTime<Utc>) -> bool {
        match Schedule::parse(schedule) {
            Some(Schedule::Calendar(c)) => c.matches(when),
            other => panic!("{schedule}: {other:?}"),
        }
    }

    #[test]
    fn matches_fields_ranges_lists_steps_and_names() {
        // 2026-03-02 is a Monday.
        assert!(runs("*/15 6 * * *", at(2026, 3, 2, 6, 45)));
        assert!(!runs("*/15 6 * * *", at(2026, 3, 2, 6, 46)));
        assert!(runs("0 1-5/2,23 * mar mon-fri", at(2026, 3, 2, 3, 0)));
        assert!(!runs("0 1-5/2,23 * apr *", at(2026, 3, 2, 3, 0)));
        assert!(runs("0 0 * * 7", at(2026, 3, 1, 0, 0)));
        assert!(runs("0 0 * * sun", at(2026, 3, 1, 0, 0)));
    }

    #[test]
    fn day_of_month_and_weekday_combine_like_cron() {
        assert!(runs("0 0 15 * mon", at(2026, 3, 2, 0, 0)));
        assert!(runs("0 0 15 * mon", at(2026, 3, 15, 0, 0)));
        assert!(!runs("0 0 */2 * mon", at(2026, 3, 2, 0, 0)));
    }

    #[test]
    fn dollar_is_the_last_day_of_the_month() {
        assert!(runs("0 0 $ * *", at(2026, 2, 28, 0, 0)));
        assert!(!runs("0 0 $ * *", at(2028, 2, 28, 0, 0)));
        assert!(runs("0 0 $ * *", at(2026, 12, 31, 0, 0)));
    }

    /// Kept equal to the cases checked against `cron.is_valid_schedule`.
    #[test]
    fn accepts_and_rejects() {
        for good in ["1 seconds", "59 second", "* * * * *", "0-59/5 0,12 1,$ jan-dec 0-7", " 5 4 3 2 1 "] {
            assert!(Schedule::parse(good).is_some(), "{good}");
        }
        for bad in BAD {
            assert!(Schedule::parse(bad).is_none(), "{bad}");
        }
    }

    const BAD: [&str; 14] = [
        "",
        "* * * *",
        "* * * * * *",
        "60 * * * *",
        "* 24 * * *",
        "* * 0 * *",
        "* * * 13 *",
        "* * * * 8",
        "5/2 * * * *",
        "*/0 * * * *",
        "5-1 * * * *",
        "1,,2 * * * *",
        "0 seconds",
        "60 seconds",
    ];
}
