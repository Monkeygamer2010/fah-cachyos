//! Opens the schedule editor (editor.qml) and reads back what was saved.
//!
//! The form is a small QML file run by Qt's own `qml6` program (from the
//! qt6-declarative package, which Plasma needs anyway) in KDE's desktop
//! style, so it looks like the rest of the desktop and needs no extra
//! crates. Everything the form needs goes in as JSON on its command line;
//! the saved schedule comes back as JSON on one line of its output. The
//! result is checked again here like a hand-edited file, so the form can
//! never save something the tray would not accept.

use serde_json::{Value, json};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::mpsc::{self, Sender};
use std::thread;
use std::time::Duration;

use crate::causes;
use crate::event::Event;
use crate::fans::Goal;
use crate::localtime::{Clock, DAY, Date};
use crate::schedule::{self, EndAction, Schedule, Schedules, TimeOfDay, Window};

/// The form, built into the program and written to a file when needed.
pub const EDITOR_QML: &str = include_str!("editor.qml");

/// The line of the form's output that holds the saved schedule.
const RESULT_MARK: &str = "FAH-TRAY-RESULT ";

/// How long to wait for a fresh list of causes before opening the form
/// with the list known so far (the refresh goes on and is kept for later).
const CAUSES_WAIT: Duration = Duration::from_millis(1500);

/// What the form is for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Target {
    Add,
    /// Edit the schedule at this place in the list, if it still has this
    /// name (the list may have changed while the form was open).
    Edit {
        index: usize,
        name: String,
    },
    /// "Fold until…": a one-time window from now.
    Until,
}

/// Everything the form starts with.
pub struct Request {
    pub target: Target,
    /// The schedule shown in the form.
    pub schedule: Schedule,
    /// The other schedules that are on, to warn about overlaps.
    pub others: Vec<Schedule>,
    pub clock: Clock,
    /// Today (local days since 1970) and the time now (minutes).
    pub today: i64,
    pub now_minute: u32,
    /// What the form needs for its Fans choice.
    pub fans: EditorFans,
}

/// The fan settings the form shows next to a schedule's own choice.
#[derive(Debug, Clone, Default)]
pub struct EditorFans {
    /// "Fans while folding", for "Use the general setting (Max)".
    pub general: Option<Goal>,
    /// The fastest the fans went when measured, if they were.
    pub top_rpm: Option<u32>,
    /// Speeds in RPM cannot be used here: offer a level in percent.
    pub percent_only: bool,
}

/// A new schedule as "Add schedule…" shows it: every day, 6 AM to 11 PM.
pub fn new_schedule() -> Schedule {
    Schedule {
        name: String::new(),
        on: true,
        days: crate::localtime::Weekday::ALL.to_vec(),
        date: None,
        windows: vec![Window {
            start: TimeOfDay(6 * 60),
            end: TimeOfDay(23 * 60),
        }],
        end_action: EndAction::Finish,
        cause: None,
        fans: crate::fans::ScheduleFans::General,
    }
}

/// The JSON the form reads (see the top of editor.qml).
pub fn input_json(request: &Request, causes: &[String]) -> String {
    let (mode, title) = match request.target {
        Target::Add => ("add", "Add schedule"),
        Target::Edit { .. } => ("edit", "Edit schedule"),
        Target::Until => ("until", "Fold until"),
    };
    let mut cause_list = vec![json!({
        "key": "usual",
        "text": "My usual cause (whatever the client is set to)",
    })];
    for cause in causes {
        cause_list.push(json!({ "key": cause, "text": causes::friendly_name(cause) }));
    }
    let clock = match &request.clock.am_pm {
        Some((am, pm)) => json!({ "am": am, "pm": pm }),
        None => Value::Null,
    };
    json!({
        "mode": mode,
        "title": title,
        "schedule": schedule_json(&request.schedule),
        "causes": cause_list,
        "others": request.others.iter().map(schedule_json).collect::<Vec<_>>(),
        "clock": clock,
        "today": Date::from_days(request.today).to_string(),
        "now": TimeOfDay(request.now_minute).to_string(),
        "dates": dates(request.today, request.schedule.date),
        "fans": {
            "general": request.fans.general.map_or_else(|| "off".to_string(), Goal::words),
            "top": request.fans.top_rpm,
            "percent": request.fans.percent_only,
        },
    })
    .to_string()
}

/// One schedule as the form reads it (the same words as the file).
fn schedule_json(schedule: &Schedule) -> Value {
    json!({
        "name": schedule.name,
        "on": schedule.on,
        "days": schedule.days.iter().map(|day| day.key()).collect::<Vec<_>>(),
        "date": schedule.date.map(|date| date.to_string()),
        "weekday": schedule.date.map(|date| date.weekday().index()),
        "windows": schedule.windows.iter().map(|window| json!({
            "start": window.start.to_string(),
            "end": window.end.to_string(),
        })).collect::<Vec<_>>(),
        "end_action": schedule.end_action.key(),
        "cause": schedule.cause.as_deref().unwrap_or("usual"),
        "fans": schedule.fans.key(),
    })
}

/// The dates to choose from for a one-time schedule: today and the next
/// year ("Today, Mon 7 Dec", "Tomorrow, Tue 8 Dec", "Wed 9 Dec", ...), and
/// the schedule's own date first if it has passed.
fn dates(today: i64, current: Option<Date>) -> Vec<Value> {
    let this_year = Date::from_days(today).year;
    let mut list = Vec::new();
    if let Some(date) = current.filter(|date| date.days() < today) {
        list.push(json!({
            "key": date.to_string(),
            "text": format!("{} {} (passed)", date.short_text(), date.year),
            "short": date.short_text(),
            "weekday": date.weekday().index(),
        }));
    }
    for day in today..today + 366 {
        let date = Date::from_days(day);
        let mut text = date.short_text();
        if date.year != this_year {
            text = format!("{text} {}", date.year);
        }
        let text = match day - today {
            0 => format!("Today, {text}"),
            1 => format!("Tomorrow, {text}"),
            _ => text,
        };
        list.push(json!({
            "key": date.to_string(),
            "text": text,
            "short": date.short_text(),
            "weekday": date.weekday().index(),
        }));
    }
    list
}

/// Reads the form's output: `Ok(None)` if it was cancelled, the saved
/// schedule, or what is wrong with it.
pub fn read_result(output: &str, causes: &[String]) -> Result<Option<Schedule>, String> {
    let Some(line) = output
        .lines()
        .rev()
        .find_map(|line| line.trim().strip_prefix(RESULT_MARK))
    else {
        return Ok(None);
    };
    let schedule: Schedule = serde_json::from_str(line).map_err(|error| error.to_string())?;
    let check = Schedules {
        list: vec![schedule],
        ..Schedules::default()
    };
    schedule::check(&check, causes)?;
    Ok(check.list.into_iter().next())
}

/// Why `qml6` could not be started, in plain words. Only a missing program
/// is about installing anything; "Too many open files" means the tray has
/// run out of them, which restarting it clears.
pub fn qml6_problem(error: &std::io::Error) -> String {
    if error.kind() == std::io::ErrorKind::NotFound {
        "qml6 is not installed (install the qt6-declarative package)".to_string()
    } else if error.raw_os_error() == Some(libc::EMFILE)
        || error.raw_os_error() == Some(libc::ENFILE)
    {
        format!(
            "the tray has too many files open ({error}); restart the tray: choose Close tray \
             only, then start Folding@home Tray again from the application launcher"
        )
    } else {
        format!("qml6 could not be started: {error}")
    }
}

/// The style that makes the form (and the settings window) look like KDE:
/// Plasma's own, if its QML module is installed (qqc2-desktop-style),
/// otherwise Qt's Fusion.
pub fn style() -> &'static str {
    if Path::new("/usr/lib/qt6/qml/org/kde/desktop").exists() {
        "org.kde.desktop"
    } else {
        "Fusion"
    }
}

/// Where to put editor.qml while the form is open: the per-user runtime
/// directory (/run/user/<uid>), or else the tray's state directory.
fn qml_file(state_dir: Option<&Path>) -> Option<PathBuf> {
    let dir = std::env::var_os("XDG_RUNTIME_DIR")
        .map(PathBuf::from)
        .filter(|dir| dir.is_absolute())
        .or_else(|| state_dir.map(Path::to_path_buf))?;
    Some(dir.join("fah-tray-editor.qml"))
}

/// Opens the form on a thread of its own and sends the result to the main
/// loop as `Event::EditorDone`. First asks api.foldingathome.org for the
/// list of causes, as Web Control does, waiting at most CAUSES_WAIT.
pub fn open(
    request: Request,
    cause_cache: Option<PathBuf>,
    state_dir: Option<PathBuf>,
    events: Sender<Event>,
) {
    thread::spawn(move || {
        let (sender, receiver) = mpsc::channel();
        let cache = cause_cache.clone();
        thread::spawn(move || {
            let _ = sender.send(causes::refresh(cache.as_deref()));
        });
        let causes = match receiver.recv_timeout(CAUSES_WAIT) {
            Ok(Ok(fresh)) => fresh,
            _ => causes::known(cause_cache.as_deref()),
        };
        let result = run_form(&request, &causes, state_dir.as_deref());
        let _ = events.send(Event::EditorDone {
            target: request.target,
            result,
            causes,
        });
    });
}

/// Runs qml6 with the form and waits for it to close.
fn run_form(
    request: &Request,
    causes: &[String],
    state_dir: Option<&Path>,
) -> Result<Option<Schedule>, String> {
    let file = qml_file(state_dir).ok_or("no folder for the editor's file")?;
    fs::write(&file, EDITOR_QML).map_err(|error| format!("{}: {error}", file.display()))?;
    let output = Command::new("qml6")
        .arg(&file)
        .arg("--")
        .arg(input_json(request, causes))
        .env("QT_QUICK_CONTROLS_STYLE", style())
        // Print the form's console.log lines as they are, nothing added,
        // and to its output even when that is not a terminal (Qt would
        // otherwise send them to the system journal).
        .env("QT_MESSAGE_PATTERN", "%{message}")
        .env("QT_FORCE_STDERR_LOGGING", "1")
        .output()
        .map_err(|error| qml6_problem(&error))?;
    let _ = fs::remove_file(&file);
    let text = String::from_utf8_lossy(&output.stderr);
    let result = read_result(&text, causes);
    if result == Ok(None) && !output.status.success() {
        // It did not even open; say why (the first few lines are enough).
        let why: Vec<&str> = text.lines().take(3).collect();
        return Err(format!("the editor did not open: {}", why.join(" ")));
    }
    result
}

/// The local day and minute now, for a `Request`.
pub fn today_and_minute(zone: &dyn crate::localtime::Zone, now: i64) -> (i64, u32) {
    let local = crate::localtime::to_local(zone, now);
    (local.div_euclid(DAY), (local.rem_euclid(DAY) / 60) as u32)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::localtime::Weekday;
    use crate::schedule::tests::{causes, once, repeating, window};

    fn request(target: Target, schedule: Schedule) -> Request {
        Request {
            target,
            schedule,
            others: vec![repeating(
                "Weekdays",
                &[Weekday::Mon],
                &[window("06:00", "23:00")],
            )],
            clock: Clock::twelve_hour(),
            today: Date::parse("2026-12-07").unwrap().days(),
            now_minute: 10 * 60 + 37,
            fans: EditorFans {
                general: Some(Goal::Max),
                top_rpm: Some(6100),
                percent_only: false,
            },
        }
    }

    #[test]
    fn why_qml6_did_not_start_in_plain_words() {
        use std::io::{Error, ErrorKind};
        // Only a missing qml6 is about installing anything.
        assert_eq!(
            qml6_problem(&Error::from(ErrorKind::NotFound)),
            "qml6 is not installed (install the qt6-declarative package)"
        );
        let too_many = qml6_problem(&Error::from_raw_os_error(libc::EMFILE));
        assert!(
            too_many.starts_with("the tray has too many files open"),
            "{too_many}"
        );
        assert!(too_many.contains("restart the tray"), "{too_many}");
        assert!(!too_many.contains("qt6-declarative"), "{too_many}");
        let denied = qml6_problem(&Error::from_raw_os_error(libc::EACCES));
        assert!(
            denied.starts_with("qml6 could not be started: Permission denied"),
            "{denied}"
        );
        assert!(!denied.contains("qt6-declarative"), "{denied}");
    }

    #[test]
    fn what_the_form_gets() {
        let input = input_json(&request(Target::Add, new_schedule()), &causes());
        let input: Value = serde_json::from_str(&input).unwrap();
        assert_eq!(input["mode"], "add");
        assert_eq!(input["now"], "10:37");
        assert_eq!(input["today"], "2026-12-07");
        assert_eq!(input["clock"], json!({"am": "AM", "pm": "PM"}));
        assert_eq!(
            input["schedule"]["windows"][0],
            json!({"start": "06:00", "end": "23:00"})
        );
        assert_eq!(input["schedule"]["cause"], "usual");
        assert_eq!(input["schedule"]["days"].as_array().unwrap().len(), 7);
        // "My usual cause", then every cause with its friendly name.
        assert_eq!(input["causes"][0]["key"], "usual");
        assert_eq!(
            input["causes"][1],
            json!({"key": "any", "text": "Any (Folding@home chooses)"})
        );
        assert_eq!(input["causes"].as_array().unwrap().len(), 9);
        assert_eq!(input["others"][0]["name"], "Weekdays");
        assert_eq!(input["dates"][0]["text"], "Today, Mon 7 Dec");
        assert_eq!(input["dates"][1]["text"], "Tomorrow, Tue 8 Dec");
        assert_eq!(input["dates"][25]["text"], "Fri 1 Jan 2027");
        assert_eq!(input["dates"][0]["weekday"], 0);
        assert_eq!(input["schedule"]["fans"], "general");
        assert_eq!(
            input["fans"],
            json!({"general": "Max", "top": 6100, "percent": false})
        );
    }

    #[test]
    fn a_passed_date_is_kept_in_the_list() {
        let old = once(
            "Old",
            Date::parse("2026-11-30").unwrap(),
            &[window("06:00", "07:00")],
        );
        let input = input_json(
            &request(
                Target::Edit {
                    index: 0,
                    name: "Old".to_string(),
                },
                old,
            ),
            &causes(),
        );
        let input: Value = serde_json::from_str(&input).unwrap();
        assert_eq!(input["mode"], "edit");
        assert_eq!(input["dates"][0]["key"], "2026-11-30");
        assert_eq!(input["dates"][0]["text"], "Mon 30 Nov 2026 (passed)");
        assert_eq!(input["dates"][1]["text"], "Today, Mon 7 Dec");
    }

    #[test]
    fn reading_what_the_form_saved() {
        // Cancelled: nothing printed.
        assert_eq!(read_result("some Qt warning\n", &causes()), Ok(None));
        let output = "qt.qpa: something\nFAH-TRAY-RESULT {\"name\":\"Evenings\",\"on\":true,\
                      \"days\":[\"sat\",\"mon\"],\"date\":null,\"windows\":[{\"start\":\"18:00\",\
                      \"end\":\"23:30\"}],\"end_action\":\"pause\",\"cause\":\"cancer\"}\n";
        let schedule = read_result(output, &causes()).unwrap().unwrap();
        assert_eq!(schedule.name, "Evenings");
        assert_eq!(schedule.days, vec![Weekday::Mon, Weekday::Sat]);
        assert_eq!(schedule.windows, vec![window("18:00", "23:30")]);
        assert_eq!(schedule.end_action, EndAction::Pause);
        assert_eq!(schedule.cause.as_deref(), Some("cancer"));
        assert_eq!(
            schedule.fans,
            crate::fans::ScheduleFans::General,
            "none sent"
        );
        // With a fan choice.
        let output = output.replace(
            "\"cause\":\"cancer\"",
            "\"cause\":\"cancer\",\"fans\":\"6000 rpm\"",
        );
        let schedule = read_result(&output, &causes()).unwrap().unwrap();
        assert_eq!(
            schedule.fans,
            crate::fans::ScheduleFans::Goal(Goal::Rpm(6000))
        );
        // "Fold until": one date, the usual cause.
        let output = "FAH-TRAY-RESULT {\"name\":\"Fold until 3:00 PM\",\"on\":true,\"days\":[],\
                      \"date\":\"2026-12-07\",\"windows\":[{\"start\":\"10:37\",\"end\":\"15:00\"}],\
                      \"end_action\":\"finish\",\"cause\":\"usual\"}";
        let schedule = read_result(output, &causes()).unwrap().unwrap();
        assert_eq!(schedule.date, Date::parse("2026-12-07"));
        assert_eq!(schedule.cause, None);
    }

    #[test]
    fn a_bad_result_is_refused() {
        // A cause that is not in the list.
        let output = "FAH-TRAY-RESULT {\"name\":\"x\",\"on\":true,\"days\":[\"mon\"],\"date\":null,\
                      \"windows\":[{\"start\":\"18:00\",\"end\":\"23:30\"}],\
                      \"end_action\":\"pause\",\"cause\":\"mars\"}";
        assert!(
            read_result(output, &causes())
                .unwrap_err()
                .contains("not a cause")
        );
        // No days and no date.
        let output = "FAH-TRAY-RESULT {\"name\":\"x\",\"on\":true,\"days\":[],\"date\":null,\
                      \"windows\":[{\"start\":\"18:00\",\"end\":\"23:30\"}],\
                      \"end_action\":\"pause\",\"cause\":\"usual\"}";
        assert!(read_result(output, &causes()).is_err());
        // Not JSON at all.
        assert!(read_result("FAH-TRAY-RESULT {", &causes()).is_err());
        // A fan choice that is not one.
        let output = "FAH-TRAY-RESULT {\"name\":\"x\",\"on\":true,\"days\":[\"mon\"],\"date\":null,\
                      \"windows\":[{\"start\":\"18:00\",\"end\":\"23:30\"}],\
                      \"end_action\":\"pause\",\"cause\":\"usual\",\"fans\":\"99 rpm\"}";
        assert!(
            read_result(output, &causes())
                .unwrap_err()
                .contains("not a fan choice")
        );
    }
}
