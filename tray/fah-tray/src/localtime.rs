//! Dates, times of day and the computer's time zone, for the schedules.
//!
//! Times are kept as whole seconds since 1970-01-01 00:00 UTC, the way the
//! system clock counts. A schedule, though, says "06:00 on weekdays" in
//! local time, and local time jumps twice a year where clocks change for
//! daylight saving time (DST). This file converts between the two:
//!
//! - `Zone::offset_at` says how far local time is ahead of UTC at a given
//!   moment (e.g. +1 hour in Berlin in winter, +2 hours in summer).
//! - `to_utc` finds the moment a wall clock shows a given local time,
//!   including on the days the clocks change.
//!
//! The real time zone comes from the C library (`localtime_r`, the same
//! function `date` uses), so no extra crate is needed. Tests use a made-up
//! zone instead, so they give the same result on every computer.

/// Seconds in a minute, an hour and a day.
pub const MINUTE: i64 = 60;
pub const HOUR: i64 = 60 * MINUTE;
pub const DAY: i64 = 24 * HOUR;

/// A time zone: how far local time is ahead of UTC at each moment.
pub trait Zone {
    /// Seconds to add to the UTC time `utc` (seconds since 1970) to get
    /// local time at that moment. Negative west of Greenwich.
    fn offset_at(&self, utc: i64) -> i64;
}

/// Coordinated Universal Time: no offset, no daylight saving time. Used
/// when the tray's tests set the time.
pub struct Utc;

impl Zone for Utc {
    fn offset_at(&self, _utc: i64) -> i64 {
        0
    }
}

/// The computer's own time zone (/etc/localtime, or $TZ if set).
pub struct LocalZone;

impl LocalZone {
    /// The computer's time zone, re-read in case it was changed (for
    /// example by a trip abroad) since the last call.
    pub fn now() -> LocalZone {
        // SAFETY: tzset only re-reads the time zone setting. It is safe to
        // call from any thread as long as nobody changes the environment
        // at the same time, and this program never does.
        unsafe { tzset() };
        LocalZone
    }
}

// The libc crate does not list tzset for Linux, so it is declared here:
// a C function without arguments or result, in the C library.
unsafe extern "C" {
    fn tzset();
}

impl Zone for LocalZone {
    fn offset_at(&self, utc: i64) -> i64 {
        let time = utc as libc::time_t;
        // SAFETY: `tm` is a plain C struct of numbers (and one pointer that
        // localtime_r fills in), so all zeros is a valid start. localtime_r
        // only writes into the `tm` we pass and is safe on any thread.
        let mut tm: libc::tm = unsafe { std::mem::zeroed() };
        let result = unsafe { libc::localtime_r(&time, &mut tm) };
        if result.is_null() {
            0 // a time the C library cannot handle: treat it as UTC
        } else {
            tm.tm_gmtoff
        }
    }
}

/// The time now, in seconds since 1970 (UTC).
pub fn now_utc() -> i64 {
    match std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH) {
        Ok(since) => since.as_secs() as i64,
        Err(_) => 0, // the clock is set before 1970
    }
}

// --- Dates --------------------------------------------------------------

/// A day on the calendar, e.g. 2026-12-24.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct Date {
    pub year: i32,
    /// 1 to 12.
    pub month: u32,
    /// 1 to 31.
    pub day: u32,
}

/// The days of the week, Monday first (the ISO 8601 order).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Weekday {
    Mon,
    Tue,
    Wed,
    Thu,
    Fri,
    Sat,
    Sun,
}

impl Weekday {
    pub const ALL: [Weekday; 7] = [
        Weekday::Mon,
        Weekday::Tue,
        Weekday::Wed,
        Weekday::Thu,
        Weekday::Fri,
        Weekday::Sat,
        Weekday::Sun,
    ];

    /// 0 for Monday up to 6 for Sunday.
    pub fn index(self) -> usize {
        self as usize
    }

    /// The three-letter name used in the schedule file: "mon".
    pub fn key(self) -> &'static str {
        ["mon", "tue", "wed", "thu", "fri", "sat", "sun"][self.index()]
    }

    /// The short name shown in the menu: "Mon".
    pub fn short_name(self) -> &'static str {
        ["Mon", "Tue", "Wed", "Thu", "Fri", "Sat", "Sun"][self.index()]
    }
}

impl Date {
    /// Reads "2026-12-24". `None` if it is not a real date.
    pub fn parse(text: &str) -> Option<Date> {
        let mut parts = text.trim().split('-');
        let year = parts.next()?;
        let month = parts.next()?;
        let day = parts.next()?;
        if parts.next().is_some() || year.len() != 4 || month.len() != 2 || day.len() != 2 {
            return None;
        }
        let date = Date {
            year: year.parse().ok()?,
            month: month.parse().ok()?,
            day: day.parse().ok()?,
        };
        // A date that does not exist (2026-02-30) would come back different.
        let valid =
            (1..=12).contains(&date.month) && date.day >= 1 && Date::from_days(date.days()) == date;
        valid.then_some(date)
    }

    /// The days since 1970-01-01 (negative before). Howard Hinnant's
    /// "days_from_civil" algorithm: it counts years from March, so the leap
    /// day is the last day of the counting year and no table is needed.
    pub fn days(self) -> i64 {
        let year = i64::from(self.year) - i64::from(self.month <= 2);
        let era = year.div_euclid(400);
        let year_of_era = year - era * 400; // 0..=399
        let month = i64::from(self.month);
        let day_of_year =
            (153 * (month + if month > 2 { -3 } else { 9 }) + 2) / 5 + i64::from(self.day) - 1; // 0..=365
        let day_of_era = year_of_era * 365 + year_of_era / 4 - year_of_era / 100 + day_of_year;
        era * 146_097 + day_of_era - 719_468
    }

    /// The date `days` after 1970-01-01: the reverse of `days`.
    pub fn from_days(days: i64) -> Date {
        let days = days + 719_468;
        let era = days.div_euclid(146_097);
        let day_of_era = days - era * 146_097; // 0..=146096
        let year_of_era =
            (day_of_era - day_of_era / 1460 + day_of_era / 36524 - day_of_era / 146_096) / 365;
        let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
        let month_index = (5 * day_of_year + 2) / 153; // 0 = March
        let day = day_of_year - (153 * month_index + 2) / 5 + 1;
        let month = if month_index < 10 {
            month_index + 3
        } else {
            month_index - 9
        };
        let year = year_of_era + era * 400 + i64::from(month <= 2);
        Date {
            year: year as i32,
            month: month as u32,
            day: day as u32,
        }
    }

    /// The day of the week.
    pub fn weekday(self) -> Weekday {
        weekday_of(self.days())
    }

    /// "Thu 24 Dec".
    pub fn short_text(self) -> String {
        const MONTHS: [&str; 12] = [
            "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
        ];
        format!(
            "{} {} {}",
            self.weekday().short_name(),
            self.day,
            MONTHS[(self.month - 1) as usize]
        )
    }
}

impl std::fmt::Display for Date {
    /// "2026-12-24", as the schedule file writes it.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{:04}-{:02}-{:02}", self.year, self.month, self.day)
    }
}

/// The day of the week of the day `days` after 1970-01-01, a Thursday.
pub fn weekday_of(days: i64) -> Weekday {
    Weekday::ALL[(days + 3).rem_euclid(7) as usize]
}

// --- Local time -----------------------------------------------------------

/// Local time as "seconds since 1970 if local time were UTC". Adding a day
/// to this always gives the same time of day on the next day, which makes
/// it easy to work with; `to_utc` turns it into a real moment.
pub type Local = i64;

/// The local time on the wall clock at the moment `utc`.
pub fn to_local(zone: &dyn Zone, utc: i64) -> Local {
    utc + zone.offset_at(utc)
}

/// The local day (days since 1970) and the minute of that day (0 to 1439)
/// at the moment `utc`.
pub fn local_day_and_minute(zone: &dyn Zone, utc: i64) -> (i64, u32) {
    let local = to_local(zone, utc);
    (
        local.div_euclid(DAY),
        (local.rem_euclid(DAY) / MINUTE) as u32,
    )
}

/// The moment (UTC) at which a wall clock shows `local`.
///
/// Two cases need a rule, both on the days the clocks change:
/// - When clocks spring forward (02:00 becomes 03:00), the times in between
///   never happen. They are taken to mean the moment of the jump, so a
///   window from 02:30 starts at 03:00 that day.
/// - When clocks fall back (03:00 becomes 02:00 again), the times in
///   between happen twice. The first time counts.
pub fn to_utc(zone: &dyn Zone, local: Local) -> i64 {
    // Clocks change at most a few times a year, so the offset in use at
    // `local` is one of the offsets a day before and a day after it.
    let before = zone.offset_at(local - DAY);
    let after = zone.offset_at(local + DAY);
    let fits = |offset: i64| zone.offset_at(local - offset) == offset;
    match (fits(before), fits(after)) {
        // Happens twice (or no change at all): the earlier moment. A bigger
        // offset means an earlier moment.
        (true, true) => local - before.max(after),
        (true, false) => local - before,
        (false, true) => local - after,
        // Never happens: clocks jumped over it. Find the jump: the first
        // moment that uses the new offset.
        (false, false) => {
            let mut low = local - after.max(before); // still the old offset
            let mut high = local - after.min(before); // already the new one
            let old = zone.offset_at(low);
            while high - low > 1 {
                let middle = low + (high - low) / 2;
                if zone.offset_at(middle) == old {
                    low = middle;
                } else {
                    high = middle;
                }
            }
            high
        }
    }
}

// --- Showing times --------------------------------------------------------

/// How times of day are shown: 12-hour with AM/PM, or 24-hour.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Clock {
    /// The words for morning and afternoon (e.g. "AM" and "PM") when the
    /// language setting uses a 12-hour clock; `None` for a 24-hour clock.
    pub am_pm: Option<(String, String)>,
}

impl Clock {
    /// 24-hour times: "18:00".
    pub fn twenty_four_hour() -> Clock {
        Clock { am_pm: None }
    }

    /// 12-hour times with AM and PM: "6:00 PM".
    pub fn twelve_hour() -> Clock {
        Clock {
            am_pm: Some(("AM".to_string(), "PM".to_string())),
        }
    }

    /// The clock the language setting (LC_TIME) asks for: 12-hour if its
    /// way of writing a time uses AM/PM (as in American English), 24-hour
    /// otherwise (as in British English or German). main.rs turns the
    /// language setting on with `setlocale`; without it, 24-hour.
    pub fn from_locale() -> Clock {
        if !uses_am_pm(&time_format()) {
            return Clock::twenty_four_hour();
        }
        match (am_pm_word(9), am_pm_word(21)) {
            (Some(am), Some(pm)) => Clock {
                am_pm: Some((am, pm)),
            },
            _ => Clock::twelve_hour(),
        }
    }

    /// The time of day `minute` (0 to 1439): "6:00 AM" or "06:00".
    pub fn show(&self, minute: u32) -> String {
        let (hour, minute) = (minute / 60, minute % 60);
        match &self.am_pm {
            None => format!("{hour:02}:{minute:02}"),
            Some((am, pm)) => {
                let word = if hour < 12 { am } else { pm };
                let hour = match hour % 12 {
                    0 => 12,
                    other => other,
                };
                format!("{hour}:{minute:02} {word}")
            }
        }
    }
}

/// How the language setting writes a time, as a strftime format: "%r" in
/// American English ("06:00:00 PM"), "%T" in British English ("18:00:00").
fn time_format() -> String {
    // SAFETY: nl_langinfo returns a pointer to a text that ends with a zero
    // byte, owned by the C library; it is copied at once.
    let pointer = unsafe { libc::nl_langinfo(libc::T_FMT) };
    if pointer.is_null() {
        return String::new();
    }
    unsafe { std::ffi::CStr::from_ptr(pointer) }
        .to_string_lossy()
        .into_owned()
}

/// True if a strftime time format uses a 12-hour clock: %p is the AM/PM
/// word, %r a whole 12-hour time, %I and %l a 12-hour hour.
fn uses_am_pm(format: &str) -> bool {
    ["%p", "%r", "%I", "%l"]
        .iter()
        .any(|code| format.contains(code))
}

/// What `strftime("%p")` gives at `hour` o'clock: the AM/PM word of the
/// current language, or `None` when it has none.
fn am_pm_word(hour: i32) -> Option<String> {
    // SAFETY: as in offset_at: `tm` starts as all zeros; strftime writes at
    // most `buffer.len()` bytes into `buffer` and reads the format string,
    // which ends with a zero byte.
    let mut tm: libc::tm = unsafe { std::mem::zeroed() };
    tm.tm_hour = hour;
    tm.tm_mday = 1;
    let mut buffer = [0u8; 32];
    let format = c"%p";
    let length = unsafe {
        libc::strftime(
            buffer.as_mut_ptr().cast(),
            buffer.len(),
            format.as_ptr(),
            &tm,
        )
    };
    let word = String::from_utf8_lossy(&buffer[..length])
        .trim()
        .to_string();
    (!word.is_empty()).then_some(word)
}

/// How the local day `day` (days since 1970) is said, seen from `now`:
/// `None` for today, then "tomorrow", "yesterday" or "Thu 24 Dec".
pub fn day_words(zone: &dyn Zone, day: i64, now: i64) -> Option<String> {
    let (today, _) = local_day_and_minute(zone, now);
    match day - today {
        0 => None,
        1 => Some("tomorrow".to_string()),
        -1 => Some("yesterday".to_string()),
        _ => Some(Date::from_days(day).short_text()),
    }
}

/// Says when the moment `utc` is, as seen from `now`: "11:00 PM",
/// "11:00 PM tomorrow", "11:00 PM yesterday" or "11:00 PM on Thu 24 Dec".
pub fn show_when(zone: &dyn Zone, clock: &Clock, utc: i64, now: i64) -> String {
    let (day, minute) = local_day_and_minute(zone, utc);
    let time = clock.show(minute);
    let (today, _) = local_day_and_minute(zone, now);
    match day_words(zone, day, now) {
        None => time,
        Some(words) if (day - today).abs() <= 1 => format!("{time} {words}"),
        Some(date) => format!("{time} on {date}"),
    }
}

/// A made-up time zone for tests: a list of (from this UTC moment, this
/// offset). Used by the tests here and in the schedule files.
#[cfg(test)]
pub struct TestZone {
    /// The offset before the first change.
    pub first: i64,
    /// (moment, new offset), in time order.
    pub changes: Vec<(i64, i64)>,
}

#[cfg(test)]
impl Zone for TestZone {
    fn offset_at(&self, utc: i64) -> i64 {
        let mut offset = self.first;
        for (at, new) in &self.changes {
            if utc >= *at {
                offset = *new;
            }
        }
        offset
    }
}

#[cfg(test)]
impl TestZone {
    /// UTC, no changes.
    pub fn utc() -> TestZone {
        TestZone {
            first: 0,
            changes: Vec::new(),
        }
    }

    /// Like Central Europe in 2026: UTC+1, UTC+2 from 29 March 01:00 UTC
    /// (02:00 local becomes 03:00) to 25 October 01:00 UTC (03:00 local
    /// becomes 02:00).
    pub fn europe_2026() -> TestZone {
        let spring = utc_of(2026, 3, 29, 1, 0);
        let autumn = utc_of(2026, 10, 25, 1, 0);
        TestZone {
            first: HOUR,
            changes: vec![(spring, 2 * HOUR), (autumn, HOUR)],
        }
    }

    /// Like US Eastern time in 2026: UTC-5, UTC-4 from 8 March 07:00 UTC
    /// (02:00 local becomes 03:00) to 1 November 06:00 UTC (02:00 local
    /// becomes 01:00).
    pub fn us_eastern_2026() -> TestZone {
        TestZone {
            first: -5 * HOUR,
            changes: vec![
                (utc_of(2026, 3, 8, 7, 0), -4 * HOUR),
                (utc_of(2026, 11, 1, 6, 0), -5 * HOUR),
            ],
        }
    }
}

/// The UTC moment of a date and time given in UTC, for tests.
#[cfg(test)]
pub fn utc_of(year: i32, month: u32, day: u32, hour: i64, minute: i64) -> i64 {
    Date { year, month, day }.days() * DAY + hour * HOUR + minute * MINUTE
}

/// The UTC moment a wall clock in `zone` shows this date and time, for
/// tests.
#[cfg(test)]
pub fn at_local(zone: &dyn Zone, year: i32, month: u32, day: u32, hour: i64, minute: i64) -> i64 {
    to_utc(zone, utc_of(year, month, day, hour, minute))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dates_and_days() {
        let date = |year, month, day| Date { year, month, day };
        assert_eq!(date(1970, 1, 1).days(), 0);
        assert_eq!(date(2000, 3, 1).days(), 11_017);
        assert_eq!(date(2026, 12, 7).days(), 20_794);
        assert_eq!(date(1969, 12, 31).days(), -1);
        // Every day for a few centuries goes there and back unchanged.
        for days in -200_000..200_000 {
            let date = Date::from_days(days);
            assert_eq!(date.days(), days, "{date}");
        }
        // Leap years: 2000 and 2028 yes, 2100 no.
        assert_eq!(
            Date::from_days(date(2028, 2, 28).days() + 1),
            date(2028, 2, 29)
        );
        assert_eq!(
            Date::from_days(date(2100, 2, 28).days() + 1),
            date(2100, 3, 1)
        );
        assert_eq!(
            Date::from_days(date(2000, 2, 28).days() + 1),
            date(2000, 2, 29)
        );
    }

    #[test]
    fn weekdays() {
        let date = |year, month, day| Date { year, month, day };
        assert_eq!(date(1970, 1, 1).weekday(), Weekday::Thu);
        assert_eq!(date(2026, 12, 7).weekday(), Weekday::Mon);
        assert_eq!(date(2026, 12, 24).weekday(), Weekday::Thu);
        assert_eq!(date(1969, 12, 29).weekday(), Weekday::Mon);
        assert_eq!(date(2026, 12, 24).short_text(), "Thu 24 Dec");
    }

    #[test]
    fn reading_dates() {
        let christmas_eve = Date {
            year: 2026,
            month: 12,
            day: 24,
        };
        assert_eq!(Date::parse("2026-12-24"), Some(christmas_eve));
        assert_eq!(christmas_eve.to_string(), "2026-12-24");
        assert_eq!(Date::parse("2028-02-29").map(|d| d.day), Some(29));
        for bad in [
            "2026-02-29",
            "2026-13-01",
            "2026-00-10",
            "2026-12-32",
            "2026-1-5",
            "24.12.2026",
            "2026-12-24-1",
            "",
        ] {
            assert_eq!(Date::parse(bad), None, "{bad}");
        }
    }

    #[test]
    fn ordinary_times() {
        let zone = TestZone::europe_2026();
        // Winter: UTC+1. 06:00 local is 05:00 UTC.
        assert_eq!(
            at_local(&zone, 2026, 1, 15, 6, 0),
            utc_of(2026, 1, 15, 5, 0)
        );
        // Summer: UTC+2.
        assert_eq!(
            at_local(&zone, 2026, 7, 15, 6, 0),
            utc_of(2026, 7, 15, 4, 0)
        );
        assert_eq!(
            local_day_and_minute(&zone, utc_of(2026, 7, 15, 4, 0)),
            (
                Date {
                    year: 2026,
                    month: 7,
                    day: 15
                }
                .days(),
                6 * 60
            )
        );
        // West of Greenwich the offset is negative.
        let us = TestZone::us_eastern_2026();
        assert_eq!(at_local(&us, 2026, 1, 15, 23, 0), utc_of(2026, 1, 16, 4, 0));
    }

    #[test]
    fn spring_forward_skips_an_hour() {
        let zone = TestZone::europe_2026();
        // 29 March 2026: 02:00 becomes 03:00. 01:59 still exists.
        assert_eq!(
            at_local(&zone, 2026, 3, 29, 1, 59),
            utc_of(2026, 3, 29, 0, 59)
        );
        // 02:00 to 02:59 never happen: they mean the jump, 03:00 = 01:00 UTC.
        for minute in [0, 30, 59] {
            assert_eq!(
                at_local(&zone, 2026, 3, 29, 2, minute),
                utc_of(2026, 3, 29, 1, 0)
            );
        }
        assert_eq!(
            at_local(&zone, 2026, 3, 29, 3, 0),
            utc_of(2026, 3, 29, 1, 0)
        );
        assert_eq!(
            at_local(&zone, 2026, 3, 29, 3, 1),
            utc_of(2026, 3, 29, 1, 1)
        );
        // The same in the US, where the change is at 02:00 local too.
        let us = TestZone::us_eastern_2026();
        assert_eq!(at_local(&us, 2026, 3, 8, 2, 30), utc_of(2026, 3, 8, 7, 0));
    }

    #[test]
    fn fall_back_repeats_an_hour() {
        let zone = TestZone::europe_2026();
        // 25 October 2026: 03:00 becomes 02:00 again, so 02:00 to 02:59
        // happen twice. The first time (still UTC+2) counts.
        assert_eq!(
            at_local(&zone, 2026, 10, 25, 2, 30),
            utc_of(2026, 10, 25, 0, 30)
        );
        assert_eq!(
            at_local(&zone, 2026, 10, 25, 3, 0),
            utc_of(2026, 10, 25, 2, 0)
        );
        assert_eq!(
            at_local(&zone, 2026, 10, 25, 1, 59),
            utc_of(2026, 10, 24, 23, 59)
        );
        // That day has 25 hours: midnight to midnight.
        let midnight = at_local(&zone, 2026, 10, 25, 0, 0);
        let next = at_local(&zone, 2026, 10, 26, 0, 0);
        assert_eq!(next - midnight, 25 * HOUR);
        let us = TestZone::us_eastern_2026();
        assert_eq!(
            at_local(&us, 2026, 11, 1, 1, 30),
            utc_of(2026, 11, 1, 5, 30)
        );
    }

    #[test]
    fn showing_times() {
        let twelve = Clock::twelve_hour();
        let twenty_four = Clock::twenty_four_hour();
        assert_eq!(twelve.show(0), "12:00 AM");
        assert_eq!(twelve.show(6 * 60), "6:00 AM");
        assert_eq!(twelve.show(12 * 60 + 5), "12:05 PM");
        assert_eq!(twelve.show(23 * 60), "11:00 PM");
        assert_eq!(twenty_four.show(6 * 60), "06:00");
        assert_eq!(twenty_four.show(23 * 60 + 30), "23:30");

        let zone = TestZone::utc();
        let now = utc_of(2026, 12, 7, 12, 0);
        let show = |utc| show_when(&zone, &twelve, utc, now);
        assert_eq!(show(utc_of(2026, 12, 7, 23, 0)), "11:00 PM");
        assert_eq!(show(utc_of(2026, 12, 8, 6, 0)), "6:00 AM tomorrow");
        assert_eq!(show(utc_of(2026, 12, 6, 23, 0)), "11:00 PM yesterday");
        assert_eq!(show(utc_of(2026, 12, 24, 6, 0)), "6:00 AM on Thu 24 Dec");
    }

    #[test]
    fn twelve_or_twenty_four_hours_from_the_language_setting() {
        assert!(uses_am_pm("%r")); // American English
        assert!(uses_am_pm("%I:%M:%S %p"));
        assert!(uses_am_pm("%l:%M %p"));
        assert!(!uses_am_pm("%T")); // British English, German, ...
        assert!(!uses_am_pm("%H:%M:%S"));
        assert!(!uses_am_pm(""));
        // Tests run without `setlocale`, in the C library's plain "C"
        // language, which writes 24-hour times.
        assert_eq!(Clock::from_locale(), Clock::twenty_four_hour());
    }

    #[test]
    fn the_computers_zone_agrees_with_itself() {
        // Whatever zone this computer is in: converting a local time to UTC
        // and back gives the same local time (away from clock changes).
        let zone = LocalZone::now();
        let start = utc_of(2026, 1, 1, 12, 0);
        for day in 0..365 {
            let utc = start + day * DAY;
            let offset = zone.offset_at(utc);
            assert!(offset.abs() <= 14 * HOUR);
            let local = to_local(&zone, utc);
            assert_eq!(to_local(&zone, to_utc(&zone, local)), local);
        }
    }

    /// Run by `real_zone_with_daylight_saving_time` in a copy of the test
    /// program with TZ set; on its own it does nothing useful.
    #[test]
    #[ignore = "run by real_zone_with_daylight_saving_time"]
    fn real_zone_child() {
        let zone = LocalZone::now();
        assert_eq!(zone.offset_at(utc_of(2026, 1, 15, 12, 0)), HOUR);
        assert_eq!(zone.offset_at(utc_of(2026, 7, 15, 12, 0)), 2 * HOUR);
        assert_eq!(
            to_utc(&zone, utc_of(2026, 3, 29, 2, 30)),
            utc_of(2026, 3, 29, 1, 0)
        );
        assert_eq!(
            to_utc(&zone, utc_of(2026, 10, 25, 2, 30)),
            utc_of(2026, 10, 25, 0, 30)
        );
    }

    #[test]
    fn real_zone_with_daylight_saving_time() {
        // The C library's own rules for Central Europe, written out so no
        // time zone files are needed: UTC+1 ("CET"), and UTC+2 ("CEST")
        // from the last Sunday in March 02:00 to the last Sunday in October
        // 03:00. Changing TZ inside this test program could upset other
        // tests running at the same time, so a second copy of the program
        // runs `real_zone_child` with it instead.
        let program = std::env::current_exe().unwrap();
        let output = std::process::Command::new(program)
            .args(["localtime::tests::real_zone_child", "--exact", "--ignored"])
            .env("TZ", "CET-1CEST,M3.5.0,M10.5.0/3")
            .output()
            .unwrap();
        let text = String::from_utf8_lossy(&output.stdout);
        assert!(output.status.success(), "{text}");
        assert!(text.contains("1 passed"), "{text}");
    }
}
