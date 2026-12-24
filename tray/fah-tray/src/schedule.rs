//! The folding schedules, kept in ~/.config/fah-tray/schedule.toml.
//!
//! A schedule says when to fold: on chosen days of the week (or on one
//! date), in one or more windows with a start and an end time, and what
//! happens when a window ends (Finish or Pause). It can also ask for a
//! cause while it folds. timetable.rs works out from these what should
//! happen when, and scheduler.rs acts on that.
//!
//! The file is meant to be readable and editable by hand. The tray's
//! Schedule menu and editor write it (always the whole file, with the
//! explanation at the top), and a mistake made by hand is reported with
//! its line number, like config.toml.

use serde::{Deserialize, Deserializer};
use std::fs;
use std::io;
use std::path::Path;

use crate::fans::ScheduleFans;
use crate::localtime::{Clock, Date, Weekday};

/// What happens when a folding window ends.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Deserialize, serde::Serialize)]
#[serde(rename_all = "lowercase")]
pub enum EndAction {
    /// The work unit in progress is the last; then folding stops.
    #[default]
    Finish,
    /// Folding stops at once; the work unit waits, paused.
    Pause,
}

impl EndAction {
    /// The word in the file: "finish".
    pub fn key(self) -> &'static str {
        match self {
            EndAction::Finish => "finish",
            EndAction::Pause => "pause",
        }
    }

    /// The word in the menu: "Finish".
    pub fn name(self) -> &'static str {
        match self {
            EndAction::Finish => "Finish",
            EndAction::Pause => "Pause",
        }
    }
}

/// What to do about a scheduled change that was missed because nothing was
/// running to make it (the computer was asleep or off, or you were logged
/// out and "Run schedules when logged out" was off).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum IfMissed {
    /// A notification asks what to do.
    #[default]
    Ask,
    /// Do what the schedule wants now.
    Apply,
    Pause,
    Finish,
    /// Leave folding as it is.
    Skip,
}

impl IfMissed {
    pub const ALL: [IfMissed; 5] = [
        IfMissed::Ask,
        IfMissed::Apply,
        IfMissed::Pause,
        IfMissed::Finish,
        IfMissed::Skip,
    ];

    /// The word in the file: "ask".
    pub fn key(self) -> &'static str {
        match self {
            IfMissed::Ask => "ask",
            IfMissed::Apply => "apply",
            IfMissed::Pause => "pause",
            IfMissed::Finish => "finish",
            IfMissed::Skip => "skip",
        }
    }

    /// The choice in the menu: "Ask me".
    pub fn name(self) -> &'static str {
        match self {
            IfMissed::Ask => "Ask me",
            IfMissed::Apply => "Apply it",
            IfMissed::Pause => "Pause",
            IfMissed::Finish => "Finish",
            IfMissed::Skip => "Skip",
        }
    }

    /// What the choice does, after its name in the menu ("Ask me: a
    /// notification asks…").
    pub fn description(self) -> &'static str {
        match self {
            IfMissed::Ask => "a notification asks what to do (after login or wake-up)",
            IfMissed::Apply => "do what the schedule wants now, without asking",
            IfMissed::Pause => "pause folding, without asking",
            IfMissed::Finish => "finish the current work unit, then stop, without asking",
            IfMissed::Skip => "leave folding as it is; a missed one-time schedule is deleted",
        }
    }
}

/// A time of day: minutes since midnight, 0 (00:00) to 1439 (23:59).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct TimeOfDay(pub u32);

impl TimeOfDay {
    /// Reads a 24-hour "HH:MM" time such as "06:00" or "23:30".
    pub fn parse(text: &str) -> Option<TimeOfDay> {
        let (hours, minutes) = text.trim().split_once(':')?;
        if hours.is_empty() || hours.len() > 2 || minutes.len() != 2 {
            return None;
        }
        let hours: u32 = hours.parse().ok()?;
        let minutes: u32 = minutes.parse().ok()?;
        (hours < 24 && minutes < 60).then_some(TimeOfDay(hours * 60 + minutes))
    }
}

impl std::fmt::Display for TimeOfDay {
    /// "06:00", as the file writes it.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{:02}:{:02}", self.0 / 60, self.0 % 60)
    }
}

/// One folding window: from `start` to `end`. An end at or before the start
/// is on the next day ("22:00" to "06:00" folds overnight; the same start
/// and end time folds for 24 hours).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Window {
    pub start: TimeOfDay,
    pub end: TimeOfDay,
}

impl Window {
    /// True if the window ends on the day after it starts. The same start
    /// and end means 24 hours.
    pub fn crosses_midnight(self) -> bool {
        self.end <= self.start
    }
}

/// One schedule, a `[[schedule]]` table in the file.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Schedule {
    /// The name shown in the menu.
    pub name: String,
    /// Switched on. One-time schedules switch themselves off after they ran.
    #[serde(default = "switched_on")]
    pub on: bool,
    /// The days of the week it repeats on, Monday first. Empty for a
    /// one-time schedule.
    #[serde(default, deserialize_with = "read_days")]
    pub days: Vec<Weekday>,
    /// The date of a one-time schedule; `None` for a repeating one.
    #[serde(default)]
    pub date: Option<Date>,
    /// When to fold on those days.
    pub windows: Vec<Window>,
    /// What happens when a window ends.
    #[serde(default)]
    pub end_action: EndAction,
    /// The cause to fold for, or `None` for "my usual cause" (whatever the
    /// client is set to).
    #[serde(default, deserialize_with = "read_cause")]
    pub cause: Option<String>,
    /// What the window does with the fans (fans/mod.rs).
    #[serde(default, deserialize_with = "read_fans")]
    pub fans: ScheduleFans,
}

/// serde's way of saying "true when missing".
fn switched_on() -> bool {
    true
}

impl Schedule {
    /// "Every day", "Weekdays", "Weekends", "Mon, Wed, Fri" or
    /// "Once, Thu 24 Dec".
    pub fn days_text(&self) -> String {
        if let Some(date) = self.date {
            return format!("Once, {}", date.short_text());
        }
        let has = |day: Weekday| self.days.contains(&day);
        let weekdays = Weekday::ALL[..5].iter().all(|day| has(*day));
        let weekend = has(Weekday::Sat) && has(Weekday::Sun);
        let count = Weekday::ALL.iter().filter(|day| has(**day)).count();
        match (weekdays, weekend, count) {
            (true, true, _) => "Every day".to_string(),
            (true, false, 5) => "Weekdays".to_string(),
            (false, true, 2) => "Weekends".to_string(),
            _ => Weekday::ALL
                .iter()
                .filter(|day| has(**day))
                .map(|day| day.short_name())
                .collect::<Vec<_>>()
                .join(", "),
        }
    }

    /// What it does, for the menu: "Weekdays, 6:00 AM to 11:00 PM, then
    /// Finish", "Sat, Sun, 8:00 AM to 12:00 PM and 2:00 PM to 6:00 PM, then
    /// Pause".
    pub fn summary(&self, clock: &Clock) -> String {
        let windows: Vec<String> = self
            .windows
            .iter()
            .map(|window| {
                let start = clock.show(window.start.0);
                if window.start == window.end {
                    format!("{start} for 24 hours")
                } else {
                    format!("{start} to {}", clock.show(window.end.0))
                }
            })
            .collect();
        let windows = match windows.split_last() {
            Some((last, [])) => last.clone(),
            Some((last, others)) => format!("{} and {last}", others.join(", ")),
            None => "no times".to_string(),
        };
        format!(
            "{}, {windows}, then {}",
            self.days_text(),
            self.end_action.name()
        )
    }
}

/// The whole schedule file. Anything missing from the file is taken from
/// `Schedules::default()`.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Schedules {
    /// All schedules on or off (the switch at the top of the Schedule menu).
    pub on: bool,
    /// What to do about a missed scheduled change.
    pub if_missed: IfMissed,
    /// The schedules, in the order of the menu.
    #[serde(rename = "schedule")]
    pub list: Vec<Schedule>,
}

impl Default for Schedules {
    /// No schedules yet, all switched on, asking about missed changes.
    fn default() -> Schedules {
        Schedules {
            on: true,
            if_missed: IfMissed::Ask,
            list: Vec::new(),
        }
    }
}

// --- Reading the words in the file ---------------------------------------
//
// serde reads each of these as text and then checks it. A mistake becomes an
// error message, and the toml crate adds the line number to it.

impl<'de> Deserialize<'de> for TimeOfDay {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<TimeOfDay, D::Error> {
        let text = String::deserialize(deserializer)?;
        TimeOfDay::parse(&text).ok_or_else(|| {
            serde::de::Error::custom(format!(
                "\"{text}\" is not a time: use 24-hour HH:MM, such as \"06:00\" or \"23:30\""
            ))
        })
    }
}

impl<'de> Deserialize<'de> for Weekday {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Weekday, D::Error> {
        let text = String::deserialize(deserializer)?;
        let key = text.trim().to_lowercase();
        Weekday::ALL
            .into_iter()
            .find(|day| day.key() == key)
            .ok_or_else(|| {
                serde::de::Error::custom(format!(
                    "\"{text}\" is not a day: use \"mon\", \"tue\", \"wed\", \"thu\", \"fri\", \
                     \"sat\" or \"sun\""
                ))
            })
    }
}

impl<'de> Deserialize<'de> for Date {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Date, D::Error> {
        let text = String::deserialize(deserializer).map_err(|_| {
            serde::de::Error::custom("write the date in quotes, such as \"2026-12-24\"")
        })?;
        Date::parse(&text).ok_or_else(|| {
            serde::de::Error::custom(format!(
                "\"{text}\" is not a date: use YYYY-MM-DD, such as \"2026-12-24\""
            ))
        })
    }
}

/// Reads `days` in any order, keeping each day once, Monday first.
fn read_days<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Vec<Weekday>, D::Error> {
    let days = Vec::<Weekday>::deserialize(deserializer)?;
    Ok(Weekday::ALL
        .into_iter()
        .filter(|day| days.contains(day))
        .collect())
}

/// Reads `cause`: "usual" means `None`. Other names are checked against the
/// list of causes later (`check`), since that list can change.
fn read_cause<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Option<String>, D::Error> {
    let text = String::deserialize(deserializer)?;
    let name = text.trim().to_lowercase();
    Ok(if name == "usual" || name.is_empty() {
        None
    } else {
        Some(name)
    })
}

/// Reads `fans`: "general", "max", "6000 rpm", "70%" or "leave".
fn read_fans<'de, D: Deserializer<'de>>(deserializer: D) -> Result<ScheduleFans, D::Error> {
    let text = String::deserialize(deserializer)?;
    ScheduleFans::parse(&text).map_err(serde::de::Error::custom)
}

// --- The file -------------------------------------------------------------

/// Reads the schedule file's text and checks it. `causes` is the list of
/// causes a schedule may ask for (causes.rs). On a mistake, says what is
/// wrong in one line ("line 9: ..." where the line is known).
pub fn parse(text: &str, causes: &[String]) -> Result<Schedules, String> {
    let schedules: Schedules =
        toml::from_str(text).map_err(|error| crate::config::short_problem(&error.to_string()))?;
    check(&schedules, causes)?;
    Ok(schedules)
}

/// Checks what serde cannot check on its own: each schedule has a name,
/// days or a date (not both), at least one window and a known cause.
pub fn check(schedules: &Schedules, causes: &[String]) -> Result<(), String> {
    for (index, schedule) in schedules.list.iter().enumerate() {
        let which = if schedule.name.trim().is_empty() {
            return Err(format!("schedule {} has no name", index + 1));
        } else {
            format!("schedule \"{}\"", schedule.name)
        };
        match (schedule.days.is_empty(), schedule.date) {
            (true, None) => {
                return Err(format!(
                    "{which}: choose the days it repeats on, such as days = [\"mon\", \"tue\"], \
                     or one date, such as date = \"2026-12-24\""
                ));
            }
            (false, Some(_)) => {
                return Err(format!("{which}: give either days or a date, not both"));
            }
            _ => {}
        }
        if schedule.windows.is_empty() {
            return Err(format!(
                "{which} has no folding windows, such as windows = [{{ start = \"06:00\", end = \
                 \"23:00\" }}]"
            ));
        }
        if let Some(cause) = &schedule.cause
            && !causes.contains(cause)
        {
            return Err(format!(
                "{which}: \"{cause}\" is not a cause; use \"usual\" or one of: {}",
                causes.join(", ")
            ));
        }
    }
    Ok(())
}

/// The text of the file for `schedules`: an explanation, then the settings
/// and one `[[schedule]]` table per schedule.
pub fn file_text(schedules: &Schedules) -> String {
    let mut text = String::from(FILE_HEADER);
    text.push_str(&format!("on = {}\n", schedules.on));
    text.push_str(&format!("if_missed = \"{}\"\n", schedules.if_missed.key()));
    for schedule in &schedules.list {
        text.push_str("\n[[schedule]]\n");
        text.push_str(&format!("name = {}\n", quoted(&schedule.name)));
        text.push_str(&format!("on = {}\n", schedule.on));
        match schedule.date {
            Some(date) => text.push_str(&format!("date = \"{date}\"\n")),
            None => {
                let days: Vec<String> = Weekday::ALL
                    .iter()
                    .filter(|day| schedule.days.contains(day))
                    .map(|day| format!("\"{}\"", day.key()))
                    .collect();
                text.push_str(&format!("days = [{}]\n", days.join(", ")));
            }
        }
        let windows: Vec<String> = schedule
            .windows
            .iter()
            .map(|window| {
                format!(
                    "{{ start = \"{}\", end = \"{}\" }}",
                    window.start, window.end
                )
            })
            .collect();
        text.push_str(&format!("windows = [{}]\n", windows.join(", ")));
        text.push_str(&format!("end_action = \"{}\"\n", schedule.end_action.key()));
        let cause = schedule.cause.as_deref().unwrap_or("usual");
        text.push_str(&format!("cause = {}\n", quoted(cause)));
        // Only when it is not the default: tray 0.4.0 refuses a schedule
        // file with keys it does not know, so going back to it keeps every
        // schedule that leaves the fans to the general setting.
        if schedule.fans != ScheduleFans::General {
            text.push_str(&format!("fans = {}\n", quoted(&schedule.fans.key())));
        }
    }
    text
}

/// `text` as a TOML string, in quotes, with any quotes or backslashes in it
/// escaped.
fn quoted(text: &str) -> String {
    toml::Value::String(text.to_string()).to_string()
}

/// The explanation at the top of the file.
const FILE_HEADER: &str = "\
# Folding schedules for the Folding@home tray (fah-tray).
#
# The tray's Schedule menu writes this file; you can also edit it by hand.
# The tray notices changes within a few seconds. If something is wrong,
# its tooltip and the Schedule menu say what and where, and no schedule
# runs until it is fixed.
#
# on         true or false: all schedules on or off.
# if_missed  what to do about a scheduled change that was missed because the
#            computer was asleep or off, or you were logged out: \"ask\" (a
#            notification asks),
#            \"apply\" (do what the schedule wants now), \"pause\", \"finish\"
#            or \"skip\" (leave folding as it is).
#
# Each [[schedule]] below has:
# name        the name shown in the menu
# on          true or false
# days        the days it repeats on: \"mon\", \"tue\", \"wed\", \"thu\", \"fri\",
#             \"sat\", \"sun\"; or, instead of days,
# date        one date, such as \"2026-12-24\" (it switches itself off after
#             it has run)
# windows     when to fold, in 24-hour time, such as
#             [{ start = \"06:00\", end = \"12:00\" }, { start = \"18:00\", end = \"23:00\" }]
#             An end at or before the start is on the next day.
# end_action  what happens when a window ends: \"finish\" (the work unit in
#             progress is the last, then folding stops) or \"pause\"
# cause       \"usual\" (the cause the client is set to) or a cause to fold
#             for while the window lasts, such as \"cancer\" (see the
#             editor for the list)
# fans        what the window does with the fans: \"general\" (the tray's
#             setting Fans while folding), \"max\", a speed such as
#             \"6000 rpm\", a level such as \"70%\", or \"leave\" (the tray
#             does not change them). The fans go back at the window's end.

";

/// `name`, or "name (2)", "name (3)"... if a schedule in `others` has it: the
/// name tells schedules apart in the menu, and which one a waiting change is
/// from. (In a file edited by hand, two can still share one.)
pub fn free_name(name: String, others: &[Schedule]) -> String {
    let taken = |name: &str| others.iter().any(|other| other.name == name);
    let numbered = (2..).map(|number| format!("{name} ({number})"));
    let mut names = std::iter::once(name.clone()).chain(numbered);
    names.find(|name| !taken(name)).unwrap_or(name)
}

/// Reads the schedule file at `path`. A missing file means no schedules
/// (the tray then creates it). On a mistake, returns what is wrong in one
/// line; the caller then runs no schedules and must not save over the file.
pub fn load(path: &Path, causes: &[String]) -> Result<Schedules, String> {
    match fs::read_to_string(path) {
        Ok(text) => parse(&text, causes),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(Schedules::default()),
        Err(error) => Err(error.to_string()),
    }
}

/// Writes `schedules` to the file at `path`, like config::save: first to a
/// temporary file, then renamed over the real one, so a crash never leaves
/// half a file behind.
pub fn save(schedules: &Schedules, path: &Path) -> io::Result<()> {
    if let Some(dir) = path.parent() {
        fs::create_dir_all(dir)?;
    }
    let temporary = path.with_extension("toml.tmp");
    fs::write(&temporary, file_text(schedules))?;
    fs::rename(&temporary, path)
}

#[cfg(test)]
pub mod tests {
    use super::*;

    /// The causes the built-in list has, for tests.
    pub fn causes() -> Vec<String> {
        crate::causes::BUILT_IN
            .iter()
            .map(|cause| cause.to_string())
            .collect()
    }

    /// "06:00" -> TimeOfDay, for tests.
    pub fn time(text: &str) -> TimeOfDay {
        TimeOfDay::parse(text).unwrap()
    }

    /// A window from "06:00" to "23:00", for tests.
    pub fn window(start: &str, end: &str) -> Window {
        Window {
            start: time(start),
            end: time(end),
        }
    }

    /// A repeating schedule, for tests.
    pub fn repeating(name: &str, days: &[Weekday], windows: &[Window]) -> Schedule {
        Schedule {
            name: name.to_string(),
            on: true,
            days: days.to_vec(),
            date: None,
            windows: windows.to_vec(),
            end_action: EndAction::Finish,
            cause: None,
            fans: ScheduleFans::General,
        }
    }

    /// A one-time schedule, for tests.
    pub fn once(name: &str, date: Date, windows: &[Window]) -> Schedule {
        Schedule {
            days: Vec::new(),
            date: Some(date),
            ..repeating(name, &[], windows)
        }
    }

    #[test]
    fn a_name_that_is_taken_gets_a_number() {
        let window = window("06:00", "23:00");
        let mut list = vec![repeating("Weekdays", &[Weekday::Mon], &[window])];
        assert_eq!(free_name("Weekends".to_string(), &list), "Weekends");
        for name in ["Weekdays (2)", "Weekdays (3)"] {
            let next = free_name("Weekdays".to_string(), &list);
            assert_eq!(next, name);
            list.push(repeating(&next, &[Weekday::Mon], &[window]));
        }
    }

    #[test]
    fn times_of_day() {
        assert_eq!(TimeOfDay::parse("06:00"), Some(TimeOfDay(360)));
        assert_eq!(TimeOfDay::parse("6:05"), Some(TimeOfDay(365)));
        assert_eq!(TimeOfDay::parse("23:59"), Some(TimeOfDay(1439)));
        assert_eq!(TimeOfDay::parse("00:00"), Some(TimeOfDay(0)));
        for bad in [
            "24:00", "12:60", "12", "12:5", "noon", "-1:00", "", "123:00",
        ] {
            assert_eq!(TimeOfDay::parse(bad), None, "{bad}");
        }
        assert_eq!(TimeOfDay(365).to_string(), "06:05");
    }

    #[test]
    fn windows() {
        assert!(!window("06:00", "23:00").crosses_midnight());
        assert!(window("22:00", "06:00").crosses_midnight());
        // The same start and end: the whole day, until the next day.
        assert!(window("08:00", "08:00").crosses_midnight());
    }

    #[test]
    fn days_in_words() {
        use Weekday::*;
        let with = |days: &[Weekday]| repeating("x", days, &[]).days_text();
        assert_eq!(with(&Weekday::ALL), "Every day");
        assert_eq!(with(&[Mon, Tue, Wed, Thu, Fri]), "Weekdays");
        assert_eq!(with(&[Sat, Sun]), "Weekends");
        assert_eq!(with(&[Fri, Mon, Wed]), "Mon, Wed, Fri");
        let date = Date::parse("2026-12-24").unwrap();
        assert_eq!(once("x", date, &[]).days_text(), "Once, Thu 24 Dec");
    }

    #[test]
    fn what_a_schedule_does_in_words() {
        let twelve = Clock::twelve_hour();
        let weekdays = &Weekday::ALL[..5];
        let mut schedule = repeating("x", weekdays, &[window("06:00", "23:00")]);
        assert_eq!(
            schedule.summary(&twelve),
            "Weekdays, 6:00 AM to 11:00 PM, then Finish"
        );
        assert_eq!(
            schedule.summary(&Clock::twenty_four_hour()),
            "Weekdays, 06:00 to 23:00, then Finish"
        );
        schedule.windows = vec![
            window("06:00", "08:00"),
            window("12:00", "13:00"),
            window("22:00", "02:00"),
        ];
        schedule.end_action = EndAction::Pause;
        assert_eq!(
            schedule.summary(&twelve),
            "Weekdays, 6:00 AM to 8:00 AM, 12:00 PM to 1:00 PM and 10:00 PM to 2:00 AM, \
             then Pause"
        );
        let date = Date::parse("2026-12-24").unwrap();
        let around = once("x", date, &[window("09:00", "09:00")]);
        assert_eq!(
            around.summary(&twelve),
            "Once, Thu 24 Dec, 9:00 AM for 24 hours, then Finish"
        );
    }

    #[test]
    fn reading_a_file() {
        let text = r#"
            on = true
            if_missed = "skip"

            [[schedule]]
            name = "Nights"
            days = ["mon", "TUE"]
            windows = [{ start = "22:00", end = "06:00" }, { start = "12:00", end = "13:00" }]
            end_action = "pause"
            cause = "cancer"
            fans = "5500 RPM"

            [[schedule]]
            name = "Holiday"
            on = false
            date = "2026-12-24"
            windows = [{ start = "08:00", end = "20:00" }]
        "#;
        let schedules = parse(text, &causes()).unwrap();
        assert_eq!(schedules.if_missed, IfMissed::Skip);
        let nights = &schedules.list[0];
        assert!(nights.on, "on unless it says otherwise");
        assert_eq!(nights.days, vec![Weekday::Mon, Weekday::Tue]);
        // Days in any order, or twice, read Monday first, once each.
        let text = "[[schedule]]\nname = \"x\"\ndays = [\"sun\", \"wed\", \"sun\"]\n\
                    windows = [{ start = \"05:00\", end = \"06:00\" }]";
        let days = &parse(text, &causes()).unwrap().list[0].days;
        assert_eq!(days, &vec![Weekday::Wed, Weekday::Sun]);
        assert_eq!(nights.windows[0], window("22:00", "06:00"));
        assert_eq!(nights.end_action, EndAction::Pause);
        assert_eq!(nights.cause.as_deref(), Some("cancer"));
        let holiday = &schedules.list[1];
        assert!(!holiday.on);
        assert_eq!(holiday.date, Date::parse("2026-12-24"));
        assert_eq!(holiday.end_action, EndAction::Finish, "the default");
        assert_eq!(holiday.cause, None, "the usual cause");
        assert_eq!(
            nights.fans,
            ScheduleFans::Goal(crate::fans::Goal::Rpm(5500))
        );
        assert_eq!(holiday.fans, ScheduleFans::General, "the default");
        let wrong = "[[schedule]]\nname = \"x\"\ndays = [\"mon\"]\n\
                     windows = [{ start = \"05:00\", end = \"06:00\" }]\nfans = \"loud\"";
        let problem = parse(wrong, &causes()).unwrap_err();
        assert!(problem.contains("not a fan choice"), "{problem}");
    }

    #[test]
    fn an_empty_or_missing_file_means_no_schedules() {
        assert_eq!(parse("", &causes()), Ok(Schedules::default()));
        let path = std::env::temp_dir().join("fah-tray-no-such-schedule.toml");
        assert_eq!(load(&path, &causes()), Ok(Schedules::default()));
    }

    #[test]
    fn writing_and_reading_back() {
        let mut nights = repeating(
            "Nights \"and\" lunch \\ breaks",
            &[Weekday::Mon, Weekday::Fri],
            &[window("22:00", "06:00"), window("12:00", "13:00")],
        );
        nights.end_action = EndAction::Pause;
        nights.cause = Some("covid-19".to_string());
        nights.fans = ScheduleFans::Goal(crate::fans::Goal::Max);
        let mut holiday = once(
            "Ünïcode holiday",
            Date::parse("2026-12-24").unwrap(),
            &[window("08:00", "08:00")],
        );
        holiday.on = false;
        let schedules = Schedules {
            on: false,
            if_missed: IfMissed::Finish,
            list: vec![nights, holiday],
        };
        let text = file_text(&schedules);
        assert_eq!(parse(&text, &causes()), Ok(schedules.clone()));
        assert!(text.contains("days = [\"mon\", \"fri\"]"), "{text}");
        assert!(text.contains("date = \"2026-12-24\""), "{text}");
        assert!(text.contains("cause = \"usual\""), "{text}");
        assert!(text.contains("fans = \"max\""), "{text}");
        // The default is not written (see the next test).
        assert_eq!(text.matches("\nfans = ").count(), 1, "{text}");

        // Through a real file, leaving no temporary file behind.
        let dir = std::env::temp_dir().join(format!("fah-tray-schedule-{}", std::process::id()));
        let path = dir.join("fah-tray/schedule.toml");
        save(&schedules, &path).unwrap();
        assert_eq!(load(&path, &causes()), Ok(schedules));
        assert!(!path.with_extension("toml.tmp").exists());
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn schedules_without_a_fan_choice_still_read_in_tray_0_4_0() {
        // Tray 0.4.0 refuses keys it does not know: a file whose schedules
        // all leave the fans to the general setting has no `fans` key.
        let schedules = Schedules {
            list: vec![repeating(
                "Days",
                &[Weekday::Mon],
                &[window("06:00", "23:00")],
            )],
            ..Schedules::default()
        };
        let text = file_text(&schedules);
        assert!(!text.lines().any(|line| line.starts_with("fans")), "{text}");
        assert_eq!(parse(&text, &causes()), Ok(schedules));
    }

    #[test]
    fn mistakes_are_explained() {
        let problem = |text: &str| parse(text, &causes()).unwrap_err();
        let schedule = |body: &str| format!("[[schedule]]\nname = \"Mornings\"\n{body}");

        let error = problem(&schedule(
            "days = [\"mon\"]\nwindows = [{ start = \"25:00\", end = \"06:00\" }]",
        ));
        assert!(
            error.starts_with("line 4: \"25:00\" is not a time: use 24-hour HH:MM"),
            "{error}"
        );
        let error = problem(&schedule(
            "days = [\"monday\"]\nwindows = [{ start = \"05:00\", end = \"06:00\" }]",
        ));
        assert!(
            error.starts_with("line 3: \"monday\" is not a day"),
            "{error}"
        );
        let error = problem(&schedule(
            "date = \"2026-02-30\"\nwindows = [{ start = \"05:00\", end = \"06:00\" }]",
        ));
        assert!(error.contains("\"2026-02-30\" is not a date"), "{error}");
        let error = problem(&schedule(
            "date = 2026-12-24\nwindows = [{ start = \"05:00\", end = \"06:00\" }]",
        ));
        assert!(error.contains("write the date in quotes"), "{error}");
        let error = problem(&schedule(
            "days = [\"mon\"]\nwindows = [{ start = \"05:00\", end = \"06:00\" }]\n\
             end_action = \"stop\"",
        ));
        assert!(
            error.starts_with("line 5: unknown variant `stop`"),
            "{error}"
        );
        let error = problem("if_missed = \"later\"");
        assert!(
            error.starts_with("line 1: unknown variant `later`"),
            "{error}"
        );
        let error = problem(&schedule(
            "days = [\"mon\"]\nwindows = [{ start = \"05:00\", end = \"06:00\" }]\ncolour = 1",
        ));
        assert!(error.contains("unknown field `colour`"), "{error}");

        // Checks across lines name the schedule instead.
        let error = problem(&schedule(
            "windows = [{ start = \"05:00\", end = \"06:00\" }]",
        ));
        assert!(
            error.starts_with("schedule \"Mornings\": choose the days"),
            "{error}"
        );
        let error = problem(&schedule(
            "days = [\"mon\"]\ndate = \"2026-12-24\"\n\
             windows = [{ start = \"05:00\", end = \"06:00\" }]",
        ));
        assert!(error.contains("either days or a date, not both"), "{error}");
        let error = problem(&schedule("days = [\"mon\"]\nwindows = []"));
        assert!(error.contains("has no folding windows"), "{error}");
        let error = problem(
            "[[schedule]]\nname = \" \"\ndays = [\"mon\"]\n\
             windows = [{ start = \"05:00\", end = \"06:00\" }]",
        );
        assert_eq!(error, "schedule 1 has no name");
        let error = problem(&schedule(
            "days = [\"mon\"]\nwindows = [{ start = \"05:00\", end = \"06:00\" }]\n\
             cause = \"Cancr\"",
        ));
        assert!(
            error.starts_with("schedule \"Mornings\": \"cancr\" is not a cause"),
            "{error}"
        );
    }

    #[test]
    fn a_new_cause_is_fine_once_it_is_in_the_list() {
        let text = "[[schedule]]\nname = \"New\"\ndays = [\"sun\"]\n\
                    windows = [{ start = \"05:00\", end = \"06:00\" }]\ncause = \"malaria\"";
        assert!(parse(text, &causes()).is_err());
        let mut with_new = causes();
        with_new.push("malaria".to_string());
        let schedules = parse(text, &with_new).unwrap();
        assert_eq!(schedules.list[0].cause.as_deref(), Some("malaria"));
    }
}
