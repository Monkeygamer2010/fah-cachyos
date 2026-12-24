//! The settings window (settings.qml): every setting in one window that
//! stays open while you change several things.
//!
//! It replaces the Settings submenu. On Plasma a tray app's menu is a plain
//! Qt menu, and a Qt menu closes as soon as an item in it is chosen, so
//! changing three settings meant opening the menu three times.
//!
//! Like the schedule editor (editor.rs), the window is a QML file run by
//! Qt's own `qml6` program in KDE's desktop style, so it needs nothing new.
//! Unlike the editor, it stays open while the tray goes on working, so the
//! two talk to each other the whole time:
//!
//! - The tray writes everything the window shows to a small JSON file, the
//!   state file (in /run/user/<uid>), whenever any of it changes
//!   (`state_json`). The window reads that file four times a second.
//! - When you change something, the window prints one line,
//!   `FAH-TRAY-CHANGE {...}`, naming that one change. A thread here reads
//!   the window's output (`watch`) and hands each line to the main loop,
//!   which checks it like a typed value (`read_message`), uses it and saves
//!   the settings file at once. The next state file shows the result.
//!
//! The window only ever sends what you just did there. It never sends
//! values on its own, so a setting that changed some other way while the
//! window was open (in the settings file, say) is never overwritten with an
//! old value: the window simply shows the new one.

use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::fs;
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStderr, Command, Stdio};
use std::sync::mpsc::Sender;
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

use crate::config::Config;
use crate::event::{Event, MenuAction};
use crate::fans::{self, AfterFolding, AppKind, Goal};
use crate::settings::{self, BootStart, Change, FanCommand, Number, Switch};

/// The window, built into the program and written to a file when needed.
const WINDOW_QML: &str = include_str!("settings.qml");

/// The window's output lines that the tray reads: it has opened, and a
/// change you made.
const READY_MARK: &str = "FAH-TRAY-READY";
const CHANGE_MARK: &str = "FAH-TRAY-CHANGE ";

/// The file names, in the runtime directory (see `config::Paths`).
pub const QML_FILE: &str = "fah-tray-settings.qml";
pub const STATE_FILE: &str = "fah-tray-settings.json";

/// What the settings window shows, prepared by the main loop (app.rs).
#[derive(Debug, Clone, PartialEq, Default)]
pub struct SettingsView {
    /// The settings in use.
    pub config: Config,
    /// Why the auto-pause settings cannot be used here, e.g. "no NVIDIA GPU
    /// found"; the other settings still work.
    pub auto_pause_unavailable: Option<String>,
    /// What is wrong with the settings file. Then the defaults are in use and
    /// nothing can be changed until the file is fixed or reset.
    pub file_problem: Option<String>,
    /// The programs in the last GPU reading that are not ignored yet, with
    /// how busy each kept the GPU, for "Programs using the GPU now".
    pub using_gpu: Vec<(String, u32)>,
    /// The tray starts when you log in.
    pub autostart: bool,
    /// The client starts when the computer boots (systemd).
    pub boot_start: BootStart,
    /// What the fan settings show (from the fan thread).
    pub fans: FanView,
}

/// What the fan settings show, prepared from the fan thread's reports.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct FanView {
    /// The fan app in use, if one was found: "DAMX".
    pub app: Option<String>,
    /// What auto-detect (or the chosen app) found, one line per app.
    pub found: Vec<String>,
    /// What the tray wants, what the app says and the real speeds, one line
    /// each (only while the settings window is open).
    pub now: Vec<String>,
    /// The measured speeds: "CPU fan up to 5,400 RPM (Max mode 6,100)".
    pub table: Vec<String>,
    /// The fastest the fans went when measured, if they were.
    pub top_rpm: Option<u32>,
    /// Why speeds in RPM cannot be used here (no fan speed sensors): then
    /// levels are chosen in percent.
    pub no_rpm: Option<String>,
    /// Measuring now: how far it got.
    pub measuring: Option<String>,
    /// Why measuring cannot start now, if it cannot (for example "the
    /// laptop runs on battery: plug in the charger first").
    pub cannot_measure: Option<String>,
}

/// What only the window needs besides the settings.
#[derive(Debug, Clone, Default)]
pub struct Extras {
    /// How many of the window's messages the tray has handled. The window
    /// waits for this to catch up before it shows the state again, so a
    /// choice you just made does not flick back for a moment.
    pub handled: u64,
    /// Goes up each time "Settings…" is chosen while the window is open:
    /// the window then comes to the front.
    pub raise: u64,
    /// Changes the tray did not accept: the field they were about, and why.
    pub problems: BTreeMap<String, String>,
    /// There is a debug log (or an older copy) to delete.
    pub log_exists: bool,
    /// CoolerControl's access token is saved.
    pub token_saved: bool,
}

// --- What the window shows ---------------------------------------------------

/// One choice in a list: what the tray reads back, and what it shows.
fn choice(value: impl ToString, text: impl ToString) -> Value {
    json!({ "value": value.to_string(), "text": text.to_string() })
}

/// One setting with a list of choices. `custom` is the "Custom…" entry
/// that opens a field to type a value in, if the setting has one.
fn choice_setting(
    key: &str,
    name: &str,
    description: &str,
    value: String,
    choices: Vec<Value>,
    custom: Value,
) -> Value {
    json!({
        "key": key,
        "name": name,
        "description": description,
        "value": value,
        "choices": choices,
        "custom": custom,
    })
}

/// A setting that is on or off.
fn switch_setting(switch: Switch, on: bool, unavailable: Option<&str>) -> Value {
    json!({
        "key": switch.key(),
        "name": switch.name(),
        "description": switch.description(),
        "on": on,
        "unavailable": unavailable,
    })
}

/// "GPU threshold": the usual choices, the current value if it was typed
/// in, and "Custom…".
fn number_setting(number: Number, config: &Config) -> Value {
    let value = number.get(config);
    let mut choices: Vec<Value> = number
        .choices()
        .iter()
        .map(|choice_value| choice(choice_value, number.show(*choice_value)))
        .collect();
    if !number.choices().contains(&value) {
        choices.push(choice(value, format!("{} (custom)", number.show(value))));
    }
    let (min, max) = number.range();
    choice_setting(
        number.key(),
        number.name(),
        number.description(),
        value.to_string(),
        choices,
        json!({
            "text": "Custom…",
            "hint": format!("A whole number from {min} to {max} ({}).", number.unit_words()),
            "value": value.to_string(),
        }),
    )
}

/// The speeds offered in RPM: every 1,000 from 2,000 up to the fastest the
/// fans went when measured.
pub fn rpm_choices(top: u32) -> Vec<u32> {
    (2..=20)
        .map(|thousands| thousands * 1000)
        .filter(|rpm| *rpm <= top)
        .collect()
}

/// "Fans while folding": Off, Max, speeds in RPM (or levels in percent
/// where speeds cannot be read) and "Custom speed…" (or level).
fn fans_setting(chosen: Option<Goal>, fans: &FanView) -> Value {
    let mut goals: Vec<Option<Goal>> = vec![None, Some(Goal::Max)];
    let (hint, custom) = match (&fans.no_rpm, fans.top_rpm) {
        (Some(reason), _) => {
            goals.extend([50, 70, 85].map(|percent| Some(Goal::Percent(percent))));
            let value = match chosen {
                Some(Goal::Percent(percent)) => percent.to_string(),
                _ => "70".to_string(),
            };
            let custom = json!({
                "text": "Custom level…",
                "hint": "A level from 1 to 100 percent (the fan speeds cannot be read on this \
                         computer, so RPM cannot be used).",
                "value": value,
            });
            (
                Some(format!("No RPM here ({reason}): levels in percent.")),
                custom,
            )
        }
        (None, top) => {
            if let Some(top) = top {
                goals.extend(rpm_choices(top).into_iter().map(|rpm| Some(Goal::Rpm(rpm))));
            }
            let (min, max) = fans::RPM_RANGE;
            let max = top.map_or(max, |top| top.clamp(min, max));
            let value = match chosen {
                Some(Goal::Rpm(rpm)) => rpm.to_string(),
                _ => top.map_or(5000, |top| top.min(5000)).to_string(),
            };
            let custom = json!({
                "text": "Custom speed…",
                "hint": format!(
                    "A speed in RPM for both fans, from {min} to {max}. A fan that cannot spin \
                     that fast runs at its own top speed."
                ),
                "value": value,
            });
            let hint = top
                .is_none()
                .then(|| "Speeds in RPM: measure the fan speeds first.".to_string());
            (hint, custom)
        }
    };
    let words = |goal: &Option<Goal>| goal.map_or_else(|| "Off".to_string(), Goal::words);
    let mut choices: Vec<Value> = goals
        .iter()
        .map(|goal| choice(fans::general_key(*goal), words(goal)))
        .collect();
    if !goals.contains(&chosen) {
        choices.push(choice(
            fans::general_key(chosen),
            format!("{} (custom)", words(&chosen)),
        ));
    }
    let mut setting = choice_setting(
        "fans_while_folding",
        settings::FANS_NAME,
        settings::FANS_DESCRIPTION,
        fans::general_key(chosen),
        choices,
        custom,
    );
    setting["hint"] = json!(hint);
    setting
}

/// "Fan app": every app (untested ones marked), what was found, and for
/// CoolerControl its access token, for custom commands the commands.
fn fan_app_setting(config: &Config, fans: &FanView, token_saved: bool) -> Value {
    let chosen = config.fan_app;
    let choices = AppKind::ALL
        .iter()
        .map(|kind| {
            let text = match (*kind, chosen, &fans.app) {
                (AppKind::Auto, AppKind::Auto, Some(app)) => format!("Auto-detect ({app})"),
                (AppKind::Auto, AppKind::Auto, None) if !fans.found.is_empty() => {
                    "Auto-detect (none found)".to_string()
                }
                _ => kind.menu_name(),
            };
            choice(kind.key(), text)
        })
        .collect();
    let mut setting = choice_setting(
        "fan_app",
        settings::FAN_APP_NAME,
        settings::FAN_APP_DESCRIPTION,
        chosen.key().to_string(),
        choices,
        Value::Null,
    );
    setting["found"] = if fans.found.is_empty() {
        json!(["Looking for fan apps…"])
    } else {
        json!(fans.found)
    };
    setting["token"] = json!({
        "shown": chosen == AppKind::CoolerControl,
        "saved": token_saved,
        "help": settings::TOKEN_HELP,
    });
    let commands: Vec<Value> = FanCommand::ALL
        .iter()
        .map(|command| {
            json!({
                "key": command.key(),
                "name": command.name(),
                "description": command.description(),
                "value": command.get(config),
            })
        })
        .collect();
    setting["commands"] = json!({
        "shown": chosen == AppKind::Custom,
        "help": settings::COMMAND_HELP,
        "list": commands,
    });
    setting
}

/// Everything the window shows, as the JSON it reads (see settings.qml).
pub fn state_json(view: &SettingsView, extras: &Extras) -> String {
    let config = &view.config;
    let fans = &view.fans;
    let auto_pause_problem = view.auto_pause_unavailable.as_deref();
    let boot_problem = match &view.boot_start {
        BootStart::Unknown => Some("not checked yet"),
        BootStart::Unavailable(reason) => Some(reason.as_str()),
        BootStart::On | BootStart::Off => None,
    };
    let using_gpu: Vec<Value> = view
        .using_gpu
        .iter()
        .map(|(name, percent)| json!({ "name": name, "text": format!("{name} ({percent}%)") }))
        .collect();
    let numbers: Vec<Value> = Number::ALL
        .iter()
        .map(|number| number_setting(*number, config))
        .collect();
    json!({
        "handled": extras.handled,
        "raise": extras.raise,
        "file_problem": view.file_problem,
        "problems": extras.problems,
        "auto_pause": {
            "switch": switch_setting(Switch::AutoPause, config.auto_pause, auto_pause_problem),
            "unavailable": auto_pause_problem,
            "numbers": numbers,
            "ignore": {
                "name": settings::IGNORE_NAME,
                "description": settings::IGNORE_DESCRIPTION,
                "list": config.ignore,
                "using_gpu": using_gpu,
                "hint": "The name of a program to add, as the command ps -o comm= -p PID shows \
                         it (at most 15 characters).",
            },
        },
        "fans": {
            "name": settings::FANS_GROUP_NAME,
            "description": settings::FANS_GROUP_DESCRIPTION,
            "now": fans.now,
            "while_folding": fans_setting(config.fans_while_folding, fans),
            "after": choice_setting(
                "fans_after_folding",
                settings::FANS_AFTER_NAME,
                settings::FANS_AFTER_DESCRIPTION,
                config.fans_after_folding.key().to_string(),
                AfterFolding::ALL
                    .iter()
                    .map(|after| choice(after.key(), after.name()))
                    .collect(),
                Value::Null,
            ),
            "app": fan_app_setting(config, fans, extras.token_saved),
            "measure": {
                "name": settings::MEASURE_NAME.trim_end_matches('…'),
                "description": settings::MEASURE_DESCRIPTION,
                "table": fans.table,
                "measuring": fans.measuring,
                "cannot": fans.cannot_measure,
                "warning": settings::MEASURE_WARNING,
            },
        },
        "general": [
            switch_setting(Switch::Notifications, config.notifications, None),
            switch_setting(Switch::Debug, config.debug, None),
            switch_setting(Switch::BootStart, view.boot_start == BootStart::On, boot_problem),
            switch_setting(Switch::Autostart, view.autostart, None),
        ],
        "debug_log": {
            "exists": extras.log_exists,
            "question": settings::delete_log_question(config.debug),
        },
        "reset_question": settings::reset_question(),
    })
    .to_string()
}

// --- What the window sends -----------------------------------------------------

/// One message from the window, checked: the field it was about (the window
/// shows a refusal under that field) and what to do, or why not.
#[derive(Debug, PartialEq, Eq)]
pub struct Message {
    pub field: String,
    pub result: Result<MenuAction, String>,
}

/// Reads one change the window sent (the JSON after FAH-TRAY-CHANGE) and
/// checks it with the same rules as everything else (settings.rs). `fans`
/// says whether a typed fan speed is in RPM or in percent.
pub fn read_message(text: &str, fans: &FanView) -> Message {
    let not_understood = |field: &str| Message {
        field: field.to_string(),
        result: Err("The tray did not understand this change.".to_string()),
    };
    let Ok(message) = serde_json::from_str::<Value>(text) else {
        return not_understood("window");
    };
    let text_of = |name: &str| message.get(name).and_then(Value::as_str);
    let change = |field: &str, result: Result<Change, String>| Message {
        field: field.to_string(),
        result: result.map(MenuAction::Change),
    };

    if let Some(key) = text_of("switch") {
        let switch = Switch::ALL.into_iter().find(|switch| switch.key() == key);
        return match (switch, message.get("on").and_then(Value::as_bool)) {
            (Some(switch), Some(on)) => change(key, Ok(Change::Switch(switch, on))),
            _ => not_understood(key),
        };
    }
    if let Some(key) = text_of("choose") {
        let value = text_of("value").unwrap_or_default();
        return match chosen(key, value) {
            Some(result) => change(key, result),
            None => not_understood(key),
        };
    }
    if let Some(key) = text_of("custom") {
        let typed = text_of("text").unwrap_or_default();
        if let Some(number) = Number::ALL.into_iter().find(|number| number.key() == key) {
            return change(key, number.check(typed).map(|n| Change::Number(number, n)));
        }
        if key == "fans_while_folding" {
            let goal = if fans.no_rpm.is_some() {
                settings::check_percent(typed).map(Goal::Percent)
            } else {
                settings::check_rpm(typed, fans.top_rpm).map(Goal::Rpm)
            };
            return change(key, goal.map(|goal| Change::Fans(Some(goal))));
        }
        return not_understood(key);
    }
    if let Some(name) = text_of("ignore_add") {
        let result = settings::check_program_name(name).map(Change::AddIgnored);
        return change("ignore", result);
    }
    if let Some(name) = text_of("ignore_remove") {
        return change("ignore", Ok(Change::RemoveIgnored(name.to_string())));
    }
    if let Some(key) = text_of("fan_command") {
        let Some(command) = FanCommand::ALL.into_iter().find(|c| c.key() == key) else {
            return not_understood(key);
        };
        let typed = text_of("text").unwrap_or_default();
        let result = command
            .check(typed)
            .map(|text| Change::FanCommand(command, text));
        return change(key, result);
    }
    if let Some(token) = text_of("coolercontrol_token") {
        let result = settings::check_coolercontrol_token(token).map(Change::CoolerControlToken);
        return change("coolercontrol_token", result);
    }
    if let Some(action) = text_of("action") {
        let action = match action {
            "measure" => MenuAction::MeasureFans,
            "stop_measuring" => MenuAction::StopMeasuringFans,
            "open_settings_file" => MenuAction::OpenSettingsFile,
            "open_debug_log" => MenuAction::OpenDebugLog,
            "delete_debug_log" => MenuAction::DeleteDebugLog,
            "reset" => MenuAction::Change(Change::ResetToDefaults),
            _ => return not_understood("window"),
        };
        return Message {
            field: "window".to_string(),
            result: Ok(action),
        };
    }
    not_understood("window")
}

/// A choice from one of the lists: `None` if the window named a list the
/// tray does not have.
fn chosen(key: &str, value: &str) -> Option<Result<Change, String>> {
    if let Some(number) = Number::ALL.into_iter().find(|number| number.key() == key) {
        return Some(number.check(value).map(|n| Change::Number(number, n)));
    }
    let not_a_choice = || format!("\"{value}\" is not one of the choices.");
    match key {
        "fans_while_folding" => Some(fans::parse_general(value).map(Change::Fans)),
        "fans_after_folding" => Some(
            AfterFolding::ALL
                .into_iter()
                .find(|after| after.key() == value)
                .map(Change::FansAfter)
                .ok_or_else(not_a_choice),
        ),
        "fan_app" => Some(
            AppKind::ALL
                .into_iter()
                .find(|kind| kind.key() == value)
                .map(Change::FanApp)
                .ok_or_else(not_a_choice),
        ),
        _ => None,
    }
}

// --- Running the window ----------------------------------------------------------

/// What the window's output says, sent to the main loop as
/// `Event::SettingsWindow` with the window's number.
#[derive(Debug)]
pub enum WindowEvent {
    /// It is open (its first line).
    Opened,
    /// A change you made in it (not checked yet).
    Message(RawLine),
    /// It closed: `None` after it was open, or why it never opened.
    Closed(Option<String>),
}

/// A line the window printed. It may hold CoolerControl's access token, so
/// `{:?}` never shows it.
pub struct RawLine(pub String);

impl std::fmt::Debug for RawLine {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("<a line from the settings window>")
    }
}

/// Where the window's two files go, and its number (each window opened
/// gets the next one, so a late message from a closed window is ignored).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Start {
    pub id: u64,
    pub qml_file: PathBuf,
    pub state_file: PathBuf,
}

impl Start {
    /// The window's files in `dir` (the runtime directory).
    pub fn in_dir(id: u64, dir: &Path) -> Start {
        Start {
            id,
            qml_file: dir.join(QML_FILE),
            state_file: dir.join(STATE_FILE),
        }
    }
}

/// Closes the window when the tray quits. Tests use one with no window.
pub struct Stop(Option<Arc<Mutex<Child>>>);

impl Stop {
    pub fn none() -> Stop {
        Stop(None)
    }

    /// Ends the window's program, if it still runs.
    pub fn close(&self) {
        if let Some(child) = &self.0
            && let Ok(mut child) = child.lock()
        {
            let _ = child.kill();
        }
    }
}

/// The command that runs the window: qml6 with the QML file and the state
/// file, in KDE's style. The window reads the state file with an
/// XMLHttpRequest, which Qt allows for local files only when
/// QML_XHR_ALLOW_FILE_READ is set.
fn command(program: &str, qml_file: &Path, state_file: &Path) -> Command {
    let mut command = Command::new(program);
    command
        .arg(qml_file)
        .arg("--")
        .arg(state_file)
        .env("QT_QUICK_CONTROLS_STYLE", crate::editor::style())
        // Print the window's console.log lines as they are, nothing added,
        // and to its output even when that is not a terminal (Qt would
        // otherwise send them to the system journal).
        .env("QT_MESSAGE_PATTERN", "%{message}")
        .env("QT_FORCE_STDERR_LOGGING", "1")
        .env("QML_XHR_ALLOW_FILE_READ", "1");
    command
}

/// Writes the window's QML file and starts it; a thread of its own then
/// reads what it says (`watch`). The state file must be written first.
pub fn open(start: &Start, events: Sender<Event>) -> Result<Stop, String> {
    open_with("qml6", start, events)
}

/// `open` with another program in qml6's place (a stand-in in the tests).
pub fn open_with(program: &str, start: &Start, events: Sender<Event>) -> Result<Stop, String> {
    fs::write(&start.qml_file, WINDOW_QML).map_err(|error| {
        if error.raw_os_error() == Some(libc::EMFILE) {
            crate::editor::qml6_problem(&error)
        } else {
            format!("{}: {error}", start.qml_file.display())
        }
    })?;
    let mut child = command(program, &start.qml_file, &start.state_file)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|error| crate::editor::qml6_problem(&error))?;
    // Without its output (or a thread to read it), the window would run
    // untracked: it is ended at once instead.
    let end = |mut child: Child, problem: String| {
        let _ = child.kill();
        let _ = child.wait();
        problem
    };
    let Some(output) = child.stderr.take() else {
        return Err(end(child, "qml6 gave no output to read".to_string()));
    };
    let child = Arc::new(Mutex::new(child));
    let watched = Arc::clone(&child);
    let id = start.id;
    let started = thread::Builder::new()
        .name("settings-window".to_string())
        .spawn(move || watch(id, output, &watched, &events));
    if let Err(error) = started {
        let problem = format!("cannot watch the window: {error}");
        return Err(match Arc::try_unwrap(child).map(Mutex::into_inner) {
            Ok(Ok(child)) => end(child, problem),
            _ => problem,
        });
    }
    Ok(Stop(Some(child)))
}

/// Reads the window's output line by line until it closes, and tells the
/// main loop what it said. If it never said it was open, the first few
/// lines of its output say why (a missing QML module, say).
fn watch(id: u64, output: ChildStderr, child: &Mutex<Child>, events: &Sender<Event>) {
    let send = |what: WindowEvent| {
        let _ = events.send(Event::SettingsWindow { id, what });
    };
    let mut reader = BufReader::new(output);
    let mut ready = false;
    let mut other = Vec::new();
    let mut bytes = Vec::new();
    loop {
        bytes.clear();
        match reader.read_until(b'\n', &mut bytes) {
            Ok(0) | Err(_) => break,
            Ok(_) => {}
        }
        let line = String::from_utf8_lossy(&bytes);
        let line = line.trim_end_matches(['\n', '\r']);
        if line == READY_MARK {
            ready = true;
            send(WindowEvent::Opened);
        } else if let Some(message) = line.strip_prefix(CHANGE_MARK) {
            send(WindowEvent::Message(RawLine(message.to_string())));
        } else if !ready && other.len() < 3 && !line.trim().is_empty() {
            other.push(line.trim().to_string());
        }
    }
    // The output has ended, so the program is ending: wait for it (without
    // holding the lock for long, so `Stop::close` never waits).
    let status = loop {
        match child.lock().map(|mut child| child.try_wait()) {
            Ok(Ok(Some(status))) => break Some(status),
            Ok(Ok(None)) => thread::sleep(Duration::from_millis(50)),
            _ => break None,
        }
    };
    let problem = (!ready).then(|| {
        let why = if other.is_empty() {
            status.map_or("it ended at once".to_string(), |status| {
                format!("qml6 ended at once ({status})")
            })
        } else {
            other.join(" ")
        };
        format!("the settings window did not open: {why}")
    });
    send(WindowEvent::Closed(problem));
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Settings as on a laptop: one ignored program, Steam in the last GPU
    /// reading, the fans measured with DAMX.
    pub fn laptop() -> SettingsView {
        SettingsView {
            config: Config {
                ignore: vec!["obs*".to_string()],
                ..Config::default()
            },
            using_gpu: vec![("steam".to_string(), 12)],
            autostart: true,
            boot_start: BootStart::On,
            fans: measured(),
            ..SettingsView::default()
        }
    }

    /// The fan view of a laptop like the one DAMX was tried on.
    fn measured() -> FanView {
        FanView {
            app: Some("DAMX".to_string()),
            found: vec!["DAMX: found (daemon 0.5.2)".to_string()],
            table: vec![
                "CPU fan up to 5,400 RPM (Max mode 6,100)".to_string(),
                "GPU fan up to 5,100 RPM (Max mode 5,800)".to_string(),
            ],
            top_rpm: Some(6100),
            ..FanView::default()
        }
    }

    fn state(view: &SettingsView) -> Value {
        serde_json::from_str(&state_json(view, &Extras::default())).unwrap()
    }

    /// The texts of a list of choices.
    fn texts(choices: &Value) -> Vec<String> {
        choices
            .as_array()
            .unwrap()
            .iter()
            .map(|choice| choice["text"].as_str().unwrap().to_string())
            .collect()
    }

    #[test]
    fn what_the_fans_do_now_is_shown_line_by_line() {
        let mut view = laptop();
        assert_eq!(state(&view)["fans"]["now"], json!([]));
        view.fans.now = vec!["DAMX says: Max".to_string()];
        assert_eq!(state(&view)["fans"]["now"], json!(["DAMX says: Max"]));
    }

    #[test]
    fn the_window_shows_every_setting_in_three_groups() {
        let state = state(&laptop());
        let auto_pause = &state["auto_pause"];
        assert_eq!(auto_pause["switch"]["name"], "Auto-pause");
        assert_eq!(auto_pause["switch"]["on"], true);
        let numbers: Vec<&str> = auto_pause["numbers"]
            .as_array()
            .unwrap()
            .iter()
            .map(|number| number["name"].as_str().unwrap())
            .collect();
        assert_eq!(numbers, ["GPU threshold", "Pause after", "Resume after"]);
        let threshold = &auto_pause["numbers"][0];
        assert_eq!(threshold["value"], "8");
        assert_eq!(
            texts(&threshold["choices"]),
            ["3%", "5%", "6%", "8%", "10%", "15%", "20%"]
        );
        assert_eq!(threshold["custom"]["text"], "Custom…");
        assert_eq!(
            threshold["custom"]["hint"],
            "A whole number from 1 to 100 (percent)."
        );
        assert_eq!(auto_pause["ignore"]["list"], json!(["obs*"]));
        assert_eq!(
            auto_pause["ignore"]["using_gpu"],
            json!([{ "name": "steam", "text": "steam (12%)" }])
        );

        let fans = &state["fans"];
        assert_eq!(fans["name"], "Fans");
        assert_eq!(fans["while_folding"]["name"], "Fans while folding");
        assert_eq!(
            texts(&fans["while_folding"]["choices"]),
            [
                "Off",
                "Max",
                "2,000 RPM",
                "3,000 RPM",
                "4,000 RPM",
                "5,000 RPM",
                "6,000 RPM"
            ]
        );
        assert_eq!(fans["while_folding"]["custom"]["text"], "Custom speed…");
        assert_eq!(fans["while_folding"]["hint"], Value::Null);
        assert_eq!(
            texts(&fans["after"]["choices"]),
            ["back to how they were", "to auto"]
        );
        assert_eq!(
            texts(&fans["app"]["choices"]),
            [
                "Auto-detect (DAMX)",
                "DAMX",
                "NBFC-Linux (untested)",
                "asusctl (untested)",
                "CoolerControl (untested)",
                "Custom commands"
            ]
        );
        assert_eq!(fans["app"]["found"], json!(["DAMX: found (daemon 0.5.2)"]));
        assert_eq!(fans["measure"]["name"], "Measure fan speeds");
        assert_eq!(
            fans["measure"]["table"][0],
            "CPU fan up to 5,400 RPM (Max mode 6,100)"
        );
        assert!(
            fans["measure"]["warning"]
                .as_str()
                .unwrap()
                .contains("Keep the laptop plugged in")
        );

        let general: Vec<&str> = state["general"]
            .as_array()
            .unwrap()
            .iter()
            .map(|switch| switch["name"].as_str().unwrap())
            .collect();
        assert_eq!(
            general,
            [
                "Pause/resume notifications",
                "Debug log",
                "Start folding at boot",
                "Start the tray at login"
            ]
        );
        assert!(
            state["reset_question"]
                .as_str()
                .unwrap()
                .starts_with("Reset all settings to their defaults?")
        );
        assert!(
            state["debug_log"]["question"]
                .as_str()
                .unwrap()
                .contains("cannot be brought back")
        );
    }

    #[test]
    fn a_typed_value_is_in_the_list_marked_custom() {
        let mut view = laptop();
        view.config.gpu_threshold_percent = 12;
        view.config.fans_while_folding = Some(Goal::Rpm(6200));
        let state = state(&view);
        let threshold = &state["auto_pause"]["numbers"][0];
        assert_eq!(threshold["value"], "12");
        assert_eq!(
            threshold["choices"].as_array().unwrap().last().unwrap(),
            &json!({ "value": "12", "text": "12% (custom)" })
        );
        let fans = &state["fans"]["while_folding"];
        assert_eq!(fans["value"], "6200 rpm");
        assert_eq!(
            fans["choices"].as_array().unwrap().last().unwrap(),
            &json!({ "value": "6200 rpm", "text": "6,200 RPM (custom)" })
        );
        assert_eq!(fans["custom"]["value"], "6200");
    }

    #[test]
    fn fans_in_percent_without_speed_sensors_and_rpm_before_measuring() {
        let mut view = laptop();
        view.fans.no_rpm = Some("no fan speed sensors found".to_string());
        view.config.fans_while_folding = Some(Goal::Percent(60));
        let state = state(&view);
        let fans = &state["fans"]["while_folding"];
        assert_eq!(
            texts(&fans["choices"]),
            ["Off", "Max", "50%", "70%", "85%", "60% (custom)"]
        );
        assert_eq!(fans["custom"]["text"], "Custom level…");
        assert_eq!(
            fans["hint"],
            "No RPM here (no fan speed sensors found): levels in percent."
        );

        let mut view = laptop();
        view.fans = FanView::default();
        let state = super::tests::state(&view);
        let fans = &state["fans"]["while_folding"];
        assert_eq!(texts(&fans["choices"]), ["Off", "Max"]);
        assert_eq!(fans["hint"], "Speeds in RPM: measure the fan speeds first.");
        assert_eq!(
            state["fans"]["app"]["found"],
            json!(["Looking for fan apps…"])
        );
        assert_eq!(texts(&state["fans"]["app"]["choices"])[0], "Auto-detect");
    }

    #[test]
    fn the_token_and_the_commands_only_for_their_app() {
        let shown = |kind: AppKind| {
            let mut view = laptop();
            view.config.fan_app = kind;
            let state = state(&view);
            (
                state["fans"]["app"]["token"]["shown"].as_bool().unwrap(),
                state["fans"]["app"]["commands"]["shown"].as_bool().unwrap(),
            )
        };
        assert_eq!(shown(AppKind::Auto), (false, false));
        assert_eq!(shown(AppKind::Damx), (false, false));
        assert_eq!(shown(AppKind::CoolerControl), (true, false));
        assert_eq!(shown(AppKind::Custom), (false, true));
        let state = state(&laptop());
        let commands = &state["fans"]["app"]["commands"]["list"];
        assert_eq!(commands[0]["name"], "Command to turn the fans up");
        assert_eq!(commands[2]["key"], "fan_command_read");
    }

    #[test]
    fn unavailable_settings_say_why() {
        let mut view = laptop();
        view.auto_pause_unavailable = Some("no NVIDIA GPU found".to_string());
        view.boot_start = BootStart::Unavailable("the Folding@home client is not installed".into());
        let state = state(&view);
        assert_eq!(state["auto_pause"]["unavailable"], "no NVIDIA GPU found");
        assert_eq!(
            state["auto_pause"]["switch"]["unavailable"],
            "no NVIDIA GPU found"
        );
        assert_eq!(
            state["general"][2]["unavailable"],
            "the Folding@home client is not installed"
        );
        view.boot_start = BootStart::Unknown;
        assert_eq!(
            super::tests::state(&view)["general"][2]["unavailable"],
            "not checked yet"
        );
    }

    #[test]
    fn measuring_and_why_it_cannot_start() {
        let mut view = laptop();
        view.fans.cannot_measure =
            Some("the laptop runs on battery: plug in the charger first".to_string());
        let state = state(&view);
        assert_eq!(
            state["fans"]["measure"]["cannot"],
            "the laptop runs on battery: plug in the charger first"
        );
        view.fans.cannot_measure = None;
        view.fans.measuring = Some("Measuring fan speeds: step 3 of 15 (30%)".to_string());
        let state = super::tests::state(&view);
        assert_eq!(
            state["fans"]["measure"]["measuring"],
            "Measuring fan speeds: step 3 of 15 (30%)"
        );
    }

    #[test]
    fn what_only_the_window_needs() {
        let mut problems = BTreeMap::new();
        problems.insert(
            "fan_command_down".to_string(),
            "Enter the command that puts the fans back.".to_string(),
        );
        let extras = Extras {
            handled: 4,
            raise: 2,
            problems,
            log_exists: true,
            token_saved: true,
        };
        let mut view = laptop();
        view.file_problem = Some("line 2: invalid type".to_string());
        view.config.debug = true;
        let state: Value = serde_json::from_str(&state_json(&view, &extras)).unwrap();
        assert_eq!(state["handled"], 4);
        assert_eq!(state["raise"], 2);
        assert_eq!(state["file_problem"], "line 2: invalid type");
        assert_eq!(
            state["problems"]["fan_command_down"],
            "Enter the command that puts the fans back."
        );
        assert_eq!(state["debug_log"]["exists"], true);
        assert!(
            state["debug_log"]["question"]
                .as_str()
                .unwrap()
                .ends_with("a new log starts right away.")
        );
        assert_eq!(state["fans"]["app"]["token"]["saved"], true);
    }

    /// Every description the window shows (any "description" in its JSON),
    /// with the CoolerControl token and the custom commands shown too.
    fn descriptions_shown() -> Vec<String> {
        fn collect(value: &Value, found: &mut Vec<String>) {
            match value {
                Value::Object(map) => {
                    for (key, inner) in map {
                        match inner {
                            Value::String(text) if key == "description" => found.push(text.clone()),
                            _ => collect(inner, found),
                        }
                    }
                }
                Value::Array(list) => list.iter().for_each(|inner| collect(inner, found)),
                _ => {}
            }
        }
        let mut found = Vec::new();
        for kind in [AppKind::Auto, AppKind::CoolerControl, AppKind::Custom] {
            let mut view = laptop();
            view.config.fan_app = kind;
            collect(&state(&view), &mut found);
        }
        found.sort();
        found.dedup();
        found
    }

    #[test]
    fn the_readme_uses_the_same_descriptions() {
        // Line breaks in README.md do not matter, only the words.
        let words = |text: &str| text.split_whitespace().collect::<Vec<_>>().join(" ");
        let readme = words(include_str!("../../README.md"));
        let descriptions = descriptions_shown();
        // Every switch, number, the ignore list, the fan group with its four
        // parts, and the three commands.
        assert_eq!(descriptions.len(), 5 + 3 + 1 + 5 + 3, "{descriptions:#?}");
        for description in descriptions {
            assert!(
                readme.contains(&words(&description)),
                "README.md lacks: {description}"
            );
        }
    }

    /// Reads a message with the laptop's fan view.
    fn read(text: &str) -> Message {
        read_message(text, &measured())
    }

    fn changed(text: &str) -> Change {
        match read(text).result {
            Ok(MenuAction::Change(change)) => change,
            other => panic!("{text}: {other:?}"),
        }
    }

    #[test]
    fn reading_what_the_window_sends() {
        assert_eq!(
            changed(r#"{"switch":"auto_pause","on":false}"#),
            Change::Switch(Switch::AutoPause, false)
        );
        assert_eq!(
            changed(r#"{"switch":"boot_start","on":true}"#),
            Change::Switch(Switch::BootStart, true)
        );
        assert_eq!(
            changed(r#"{"choose":"gpu_threshold_percent","value":"15"}"#),
            Change::Number(Number::Threshold, 15)
        );
        assert_eq!(
            changed(r#"{"custom":"resume_delay_seconds","text":" 90 "}"#),
            Change::Number(Number::ResumeDelay, 90)
        );
        assert_eq!(
            changed(r#"{"choose":"fans_while_folding","value":"6000 rpm"}"#),
            Change::Fans(Some(Goal::Rpm(6000)))
        );
        assert_eq!(
            changed(r#"{"choose":"fans_while_folding","value":"off"}"#),
            Change::Fans(None)
        );
        assert_eq!(
            changed(r#"{"custom":"fans_while_folding","text":"5,500"}"#),
            Change::Fans(Some(Goal::Rpm(5500)))
        );
        assert_eq!(
            changed(r#"{"choose":"fans_after_folding","value":"auto"}"#),
            Change::FansAfter(AfterFolding::Auto)
        );
        assert_eq!(
            changed(r#"{"choose":"fan_app","value":"coolercontrol"}"#),
            Change::FanApp(AppKind::CoolerControl)
        );
        assert_eq!(
            changed(r#"{"ignore_add":" blender "}"#),
            Change::AddIgnored("blender".to_string())
        );
        assert_eq!(
            changed(r#"{"ignore_remove":"obs*"}"#),
            Change::RemoveIgnored("obs*".to_string())
        );
        assert_eq!(
            changed(r#"{"fan_command":"fan_command_up","text":"myfans {percent}"}"#),
            Change::FanCommand(FanCommand::Up, "myfans {percent}".to_string())
        );
        assert_eq!(
            changed(r#"{"coolercontrol_token":"cc_abc123"}"#),
            Change::CoolerControlToken(settings::Secret("cc_abc123".to_string()))
        );
        assert_eq!(changed(r#"{"action":"reset"}"#), Change::ResetToDefaults);
        for (name, action) in [
            ("measure", MenuAction::MeasureFans),
            ("stop_measuring", MenuAction::StopMeasuringFans),
            ("open_settings_file", MenuAction::OpenSettingsFile),
            ("open_debug_log", MenuAction::OpenDebugLog),
            ("delete_debug_log", MenuAction::DeleteDebugLog),
        ] {
            let message = read(&format!(r#"{{"action":"{name}"}}"#));
            assert_eq!(message.result, Ok(action), "{name}");
        }
    }

    #[test]
    fn a_change_the_tray_does_not_accept_says_why_and_where() {
        let refused = |text: &str| {
            let message = read(text);
            (message.field, message.result.unwrap_err())
        };
        assert_eq!(
            refused(r#"{"custom":"gpu_threshold_percent","text":"101"}"#),
            (
                "gpu_threshold_percent".to_string(),
                "101 is out of range. Enter a whole number from 1 to 100.".to_string()
            )
        );
        // Above the fastest the fans went when measured.
        let (field, why) = refused(r#"{"custom":"fans_while_folding","text":"9000"}"#);
        assert_eq!(field, "fans_while_folding");
        assert!(why.contains("from 500 to 6100"), "{why}");
        assert_eq!(refused(r#"{"ignore_add":"a*b"}"#).0, "ignore");
        assert_eq!(
            refused(r#"{"fan_command":"fan_command_down","text":"  "}"#),
            (
                "fan_command_down".to_string(),
                "Enter the command that puts the fans back.".to_string()
            )
        );
        assert_eq!(
            refused(r#"{"coolercontrol_token":"two words"}"#).0,
            "coolercontrol_token"
        );
        // Things the window should never send.
        assert_eq!(
            refused(r#"{"choose":"fan_app","value":"fancy"}"#).0,
            "fan_app"
        );
        assert_eq!(
            refused(r#"{"switch":"self_destruct","on":true}"#).0,
            "self_destruct"
        );
        assert_eq!(refused(r#"{"action":"format_disk"}"#).0, "window");
        assert_eq!(refused("not json").0, "window");
        assert_eq!(
            refused(r#"{"choose":"fans_while_folding","value":"loud"}"#).0,
            "fans_while_folding"
        );
    }

    #[test]
    fn a_typed_fan_level_is_in_percent_where_rpm_cannot_be_read() {
        let fans = FanView {
            no_rpm: Some("no fan speed sensors were found on this computer".to_string()),
            ..FanView::default()
        };
        let message = read_message(r#"{"custom":"fans_while_folding","text":"60%"}"#, &fans);
        assert_eq!(
            message.result,
            Ok(MenuAction::Change(Change::Fans(Some(Goal::Percent(60)))))
        );
    }

    #[test]
    fn the_token_never_shows_in_the_log() {
        let line = RawLine(r#"{"coolercontrol_token":"cc_secret"}"#.to_string());
        let event = Event::SettingsWindow {
            id: 1,
            what: WindowEvent::Message(line),
        };
        assert!(!format!("{event:?}").contains("cc_secret"));
        let message = read(r#"{"coolercontrol_token":"cc_secret"}"#);
        assert!(!format!("{message:?}").contains("cc_secret"));
    }

    #[test]
    fn the_mouse_wheel_scrolls_and_changes_nothing() {
        // KDE's style lets the wheel change a list or a number under the
        // mouse; each of them here must say no.
        for (name, qml) in [
            ("settings.qml", WINDOW_QML),
            ("editor.qml", crate::editor::EDITOR_QML),
        ] {
            let count = |text: &str| qml.matches(text).count();
            let controls = count("ComboBox {") + count("SpinBox {");
            assert!(controls > 0, "{name}");
            assert_eq!(count("wheelEnabled: false"), controls, "{name}");
        }
    }

    // --- The window itself, offscreen ---------------------------------------

    /// Runs the window's own test (the end of settings.qml) with qml6,
    /// offscreen, showing `view`, and returns its output lines. `None` if
    /// qml6 is not installed here (then the test is skipped, unless
    /// FAH_TRAY_QML_TESTS=1 says it must run, as in the package build).
    fn run_window_self_test(view: &SettingsView, name: &str) -> Option<Vec<String>> {
        let must_run = std::env::var("FAH_TRAY_QML_TESTS").is_ok_and(|value| value == "1");
        if Command::new("qml6").arg("--version").output().is_err() {
            assert!(!must_run, "qml6 is not installed, but FAH_TRAY_QML_TESTS=1");
            eprintln!("qml6 is not installed: the settings window's own test is skipped");
            return None;
        }
        let dir = std::env::temp_dir().join(format!(
            "fah-tray-window-test-{}-{name}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let start = Start::in_dir(1, &dir);
        let extras = Extras {
            log_exists: true,
            ..Extras::default()
        };
        fs::write(&start.state_file, state_json(view, &extras)).unwrap();
        fs::write(&start.qml_file, WINDOW_QML).unwrap();
        let child = command("qml6", &start.qml_file, &start.state_file)
            .arg("selftest")
            .env("QT_QPA_PLATFORM", "offscreen")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let pid = child.id();
        let (done, wait) = std::sync::mpsc::channel();
        thread::spawn(move || {
            let _ = done.send(child.wait_with_output());
        });
        let Ok(output) = wait.recv_timeout(Duration::from_secs(90)) else {
            // SAFETY: kill only sends a signal to the qml6 started above.
            unsafe { libc::kill(pid as i32, libc::SIGKILL) };
            panic!("the settings window's test did not finish within 90 s");
        };
        let output = output.unwrap();
        let _ = fs::remove_dir_all(&dir);
        let text = String::from_utf8_lossy(&output.stderr).to_string();
        assert!(
            text.contains("FAH-TRAY-SELFTEST done"),
            "the window's test did not run to the end:\n{text}"
        );
        // No QML warning or script error (they name the QML file and line).
        let warnings: Vec<&str> = text.lines().filter(|line| line.contains(".qml:")).collect();
        assert!(warnings.is_empty(), "the window warned: {warnings:#?}");
        Some(text.lines().map(str::to_string).collect())
    }

    /// Checks what the window's test sent for `view`: every setting comes
    /// back unchanged, nothing is refused, Cancel sends nothing, and the
    /// questions showed. Returns how many settings it chose.
    fn check_round_trip(view: &SettingsView, lines: &[String]) -> usize {
        let mut config = view.config.clone();
        let mut changes = 0;
        let mut cancelled = false;
        let mut actions_after_cancel = Vec::new();
        for line in lines {
            if line == "FAH-TRAY-SELFTEST cancelled" {
                cancelled = true;
                continue;
            }
            let Some(text) = line.strip_prefix(CHANGE_MARK) else {
                continue;
            };
            let message = read_message(text, &view.fans);
            let action = message
                .result
                .unwrap_or_else(|why| panic!("{text} was refused: {why}"));
            match action {
                MenuAction::Change(Change::Switch(Switch::Autostart, on)) => {
                    assert_eq!(on, view.autostart, "{text}");
                    changes += 1;
                }
                MenuAction::Change(Change::Switch(Switch::BootStart, on)) => {
                    assert_eq!(on, view.boot_start == BootStart::On, "{text}");
                    changes += 1;
                }
                MenuAction::Change(Change::ResetToDefaults) => panic!("reset was sent"),
                MenuAction::Change(change) => {
                    assert!(!cancelled, "a setting after the questions: {text}");
                    settings::apply(&mut config, &change);
                    changes += 1;
                }
                other => {
                    assert!(
                        cancelled,
                        "{other:?} was sent before the questions were answered"
                    );
                    actions_after_cancel.push(other);
                }
            }
        }
        assert_eq!(config, view.config, "a setting did not come back unchanged");
        // Cancel sent nothing; Delete sent the one action, then the two
        // buttons that open files.
        assert_eq!(
            actions_after_cancel,
            [
                MenuAction::DeleteDebugLog,
                MenuAction::OpenSettingsFile,
                MenuAction::OpenDebugLog
            ]
        );
        let has = |wanted: &str| lines.iter().any(|line| line.starts_with(wanted));
        assert!(has("FAH-TRAY-SELFTEST program rows kept: true"));
        assert!(has(
            "FAH-TRAY-SELFTEST program rows hidden, not removed: true"
        ));
        assert!(has("FAH-TRAY-SELFTEST ignores the program pressed: true"));
        assert!(has("FAH-TRAY-SELFTEST measure question shown: true"));
        assert!(has("FAH-TRAY-SELFTEST reset question shown: true"));
        let delete = format!(
            "FAH-TRAY-SELFTEST delete question shown: true {}",
            serde_json::to_string(&settings::delete_log_question(view.config.debug)).unwrap()
        );
        assert!(has(&delete), "{lines:#?}");
        changes
    }

    #[test]
    fn the_window_loads_and_every_setting_comes_back_unchanged() {
        // Custom values everywhere, custom commands, the debug log on.
        let mut view = laptop();
        view.config = Config {
            gpu_threshold_percent: 12,
            sustain_seconds: 7,
            resume_delay_seconds: 60,
            ignore: vec!["obs*".to_string(), "steam".to_string()],
            notifications: false,
            debug: true,
            fans_while_folding: Some(Goal::Rpm(5500)),
            fans_after_folding: AfterFolding::Auto,
            fan_app: AppKind::Custom,
            fan_command_up: "myfans set {percent} --name \"fah tray\"".to_string(),
            fan_command_down: "myfans auto".to_string(),
            fan_command_read: "myfans get".to_string(),
            ..Config::default()
        };
        view.using_gpu = vec![("blender".to_string(), 40)];
        let Some(lines) = run_window_self_test(&view, "custom") else {
            return;
        };
        // Auto-pause; each number chosen and typed in; the ignore list
        // (out and back in); the fan speed chosen and typed in; after
        // folding; the app; three commands; four general switches.
        let chosen = check_round_trip(&view, &lines);
        assert_eq!(chosen, 1 + 6 + 2 + 2 + 1 + 1 + 3 + 4, "{lines:#?}");
    }

    #[test]
    fn with_a_mistake_in_the_settings_file_the_window_changes_nothing_kept_in_it() {
        // Only the two settings not kept in the file can change; an open
        // "Custom…" field is greyed out with its list.
        let mut view = laptop();
        view.file_problem = Some("line 3: invalid type".to_string());
        let Some(lines) = run_window_self_test(&view, "locked") else {
            return;
        };
        let chosen = check_round_trip(&view, &lines);
        // Folding at boot and starting the tray at login.
        assert_eq!(chosen, 2, "{lines:#?}");
    }

    #[test]
    fn the_window_greys_out_what_cannot_change_here() {
        // No NVIDIA GPU, fan levels in percent, CoolerControl, folding at
        // boot not checked yet: those controls are greyed out, so nothing
        // is sent for them.
        let mut view = laptop();
        view.auto_pause_unavailable = Some("no NVIDIA GPU found".to_string());
        view.boot_start = BootStart::Unknown;
        view.autostart = false;
        view.fans.no_rpm = Some("no fan speed sensors were found on this computer".to_string());
        view.config.fans_while_folding = Some(Goal::Percent(60));
        view.config.fan_app = AppKind::CoolerControl;
        let Some(lines) = run_window_self_test(&view, "greyed") else {
            return;
        };
        // The fan level chosen and typed in, after folding, the app, and
        // notifications, debug log and starting at login.
        let chosen = check_round_trip(&view, &lines);
        assert_eq!(chosen, 2 + 1 + 1 + 3, "{lines:#?}");
    }
}
