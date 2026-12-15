//! The tray icon, its tooltip and its menu, using the ksni crate.
//!
//! ksni puts the icon in Plasma's system tray over D-Bus (the
//! StatusNotifierItem standard). It runs its own background thread; we give
//! it a `FahTray` value and later change that value through a handle (see
//! main.rs). Whenever it changes, ksni asks it again for the icon, tooltip
//! and menu by calling the methods of the `ksni::Tray` trait below.

use ksni::menu::{CheckmarkItem, MenuItem, RadioGroup, RadioItem, StandardItem, SubMenu};
use ksni::{ToolTip, Tray};
use std::sync::mpsc::Sender;

use crate::config::Config;
use crate::event::{Event, MenuAction, Preset};
use crate::fans::{AfterFolding, AppKind, Goal};
use crate::runner::LoggedOut;
use crate::schedule::IfMissed;
use crate::settings::{self, BootStart, Change, FanCommand, Number, Switch};
use crate::state::Status;

/// Everything the tray displays, prepared by the main loop (app.rs).
#[derive(Debug, Clone, PartialEq)]
pub struct View {
    pub status: Status,
    /// Tooltip lines (state, progress, points per day, auto-pause).
    pub lines: Vec<String>,
    /// What the Settings submenu shows.
    pub settings: SettingsView,
    /// What the Schedule submenu shows.
    pub schedules: ScheduleView,
}

/// What the Schedule submenu shows, prepared by the main loop (app.rs).
#[derive(Debug, Clone, PartialEq, Default)]
pub struct ScheduleView {
    /// "Use schedules": all schedules on or off.
    pub on: bool,
    /// What is wrong with the schedule file. Then no schedule is used and
    /// nothing can be changed until the file is fixed or started again.
    pub file_problem: Option<String>,
    /// The schedules, in the order of the file.
    pub list: Vec<ScheduleLine>,
    /// "Next: Finish at 11:00 PM", "Schedules are off", ...
    pub next: String,
    pub if_missed: IfMissed,
    /// The ready-made schedules, in words: "Every day, 6:00 AM to 11:00 PM,
    /// then Finish" (the times as the language setting writes them).
    pub presets: Vec<(Preset, String)>,
    /// "Run schedules when logged out" (runner.rs).
    pub logged_out: LoggedOut,
}

/// One schedule in the Schedule submenu.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct ScheduleLine {
    pub name: String,
    pub on: bool,
    /// "Weekdays, 6:00 AM to 11:00 PM, then Finish".
    pub summary: String,
    /// "Cause: Cancer" or "Cause: your usual one".
    pub cause: String,
    /// "Fans: the general setting (Max)", "Fans: 6,000 RPM".
    pub fans: String,
}

/// What the Settings submenu shows, prepared by the main loop (app.rs).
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
    /// how busy each kept the GPU, for "Add a program using the GPU now".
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
    /// The measured speeds: "CPU fan up to 5,400 RPM (Max mode 6,100)".
    pub table: Vec<String>,
    /// The fastest the fans went when measured, if they were.
    pub top_rpm: Option<u32>,
    /// Why speeds in RPM cannot be used here (no fan speed sensors): then
    /// levels are chosen in percent.
    pub no_rpm: Option<String>,
    /// Measuring now: how far it got.
    pub measuring: Option<String>,
}

/// The value ksni owns. Menu clicks are sent to the main loop through
/// `events`; nothing is decided here.
pub struct FahTray {
    pub view: View,
    events: Sender<Event>,
}

impl FahTray {
    /// A tray that shows "not running" until the main loop says otherwise.
    pub fn new(events: Sender<Event>) -> FahTray {
        let view = View {
            status: Status::NotRunning,
            lines: vec!["Connecting to the client...".to_string()],
            settings: SettingsView::default(),
            schedules: ScheduleView::default(),
        };
        FahTray { view, events }
    }
}

/// The icon file name (without .svg) for each status; the files are in
/// tray/icons/ and get installed under /usr/share/icons/hicolor/.
pub fn icon_name(status: Status) -> &'static str {
    match status {
        Status::Folding => "fah-tray-folding",
        Status::Paused => "fah-tray-paused",
        Status::Error => "fah-tray-error",
        Status::NotRunning => "fah-tray-stopped",
    }
}

/// A menu entry that sends `action` to the main loop when clicked.
fn item(label: &str, action: MenuAction) -> MenuItem<FahTray> {
    StandardItem {
        label: label.to_string(),
        // `move` gives the closure its own `action`; each click sends a
        // copy of it (`clone`), so it can be clicked again.
        activate: Box::new(move |tray: &mut FahTray| {
            let _ = tray.events.send(Event::Menu(action.clone()));
        }),
        ..Default::default()
    }
    .into()
}

/// A line of text in a menu that cannot be clicked (shown greyed out).
fn text(label: &str) -> MenuItem<FahTray> {
    StandardItem {
        label: label.to_string(),
        enabled: false,
        ..Default::default()
    }
    .into()
}

/// A submenu. `enabled: false` greys it out so it cannot be opened.
fn submenu(label: String, items: Vec<MenuItem<FahTray>>, enabled: bool) -> MenuItem<FahTray> {
    SubMenu {
        label,
        enabled,
        submenu: items,
        ..Default::default()
    }
    .into()
}

/// Sends a settings change to the main loop (from a click in the menu).
fn send_change(tray: &mut FahTray, change: Change) {
    let _ = tray.events.send(Event::Menu(MenuAction::Change(change)));
}

/// The Settings submenu. Each setting gets a submenu titled with its name
/// and value, starting with a one-sentence description (settings.rs).
fn settings_menu(view: &SettingsView) -> MenuItem<FahTray> {
    let config = &view.config;
    // With a broken settings file nothing is changed until it is fixed.
    let can_change = view.file_problem.is_none();
    let auto_pause_problem = view.auto_pause_unavailable.as_deref();

    let mut items = Vec::new();
    if let Some(problem) = &view.file_problem {
        items.push(text(
            "The settings file has a mistake, so the defaults are in use:",
        ));
        items.push(text(problem));
        items.push(item("Open settings file", MenuAction::OpenSettingsFile));
        items.push(item("Reset to defaults…", MenuAction::AskReset));
        items.push(MenuItem::Separator);
    }

    items.push(switch_menu(
        Switch::AutoPause,
        config.auto_pause,
        can_change,
        auto_pause_problem,
        Vec::new(),
    ));
    for number in Number::ALL {
        items.push(number_menu(
            number,
            number.get(config),
            can_change,
            auto_pause_problem,
        ));
    }
    items.push(ignore_menu(view, can_change, auto_pause_problem));
    items.push(MenuItem::Separator);

    items.push(fans_menu(view, can_change));
    items.push(MenuItem::Separator);

    items.push(switch_menu(
        Switch::Notifications,
        config.notifications,
        can_change,
        None,
        Vec::new(),
    ));
    let open_log = if config.debug {
        vec![item("Open debug log", MenuAction::OpenDebugLog)]
    } else {
        Vec::new()
    };
    items.push(switch_menu(
        Switch::Debug,
        config.debug,
        can_change,
        None,
        open_log,
    ));
    // These two are not kept in the settings file, so they always work.
    let boot_problem = match &view.boot_start {
        BootStart::Unknown => Some("not checked yet"),
        BootStart::Unavailable(reason) => Some(reason.as_str()),
        BootStart::On | BootStart::Off => None,
    };
    items.push(switch_menu(
        Switch::BootStart,
        view.boot_start == BootStart::On,
        true,
        boot_problem,
        Vec::new(),
    ));
    items.push(switch_menu(
        Switch::Autostart,
        view.autostart,
        true,
        None,
        Vec::new(),
    ));

    if can_change {
        items.push(MenuItem::Separator);
        items.push(item("Open settings file", MenuAction::OpenSettingsFile));
        items.push(item("Reset to defaults…", MenuAction::AskReset));
    }
    submenu("Settings".to_string(), items, true)
}

/// "Fans: Max": everything about the fans in one submenu. Inside, "Fans
/// while folding", "After folding, fans go", "Fan app" and "Measure fan
/// speeds", each a submenu starting with its description, like the other
/// settings.
fn fans_menu(view: &SettingsView, can_change: bool) -> MenuItem<FahTray> {
    let fans = &view.fans;
    let config = &view.config;
    let items = vec![
        text(settings::FANS_GROUP_DESCRIPTION),
        MenuItem::Separator,
        fans_while_folding_menu(config.fans_while_folding, fans, can_change),
        after_folding_menu(config.fans_after_folding, can_change),
        fan_app_menu(config, fans, can_change),
        measure_menu(fans),
    ];
    let mut label = format!(
        "{}: {}",
        settings::FANS_GROUP_NAME,
        goal_words(&config.fans_while_folding)
    );
    if fans.measuring.is_some() {
        label.push_str(", measuring now");
    }
    submenu(label, items, true)
}

/// "off", "Max", "6,000 RPM".
fn goal_words(goal: &Option<Goal>) -> String {
    goal.map_or_else(|| "off".to_string(), Goal::words)
}

/// The speeds offered in RPM: every 1,000 from 2,000 up to the fastest the
/// fans went when measured.
pub fn rpm_choices(top: u32) -> Vec<u32> {
    (2..=20)
        .map(|thousands| thousands * 1000)
        .filter(|rpm| *rpm <= top)
        .collect()
}

/// "Fans while folding: 6,000 RPM" with its description, Off, Max, speeds
/// in RPM (or levels in percent where speeds cannot be read) and a custom
/// value.
fn fans_while_folding_menu(
    chosen: Option<Goal>,
    fans: &FanView,
    can_change: bool,
) -> MenuItem<FahTray> {
    let mut items = vec![text(settings::FANS_DESCRIPTION), MenuItem::Separator];
    let mut choices: Vec<Option<Goal>> = vec![None, Some(Goal::Max)];
    let custom = match (&fans.no_rpm, fans.top_rpm) {
        (Some(reason), _) => {
            items.push(text(&format!("No RPM here ({reason}): levels in percent.")));
            choices.extend([50, 70, 85].map(|percent| Some(Goal::Percent(percent))));
            item("Custom level…", MenuAction::AskFanPercent)
        }
        (None, Some(top)) => {
            choices.extend(rpm_choices(top).into_iter().map(|rpm| Some(Goal::Rpm(rpm))));
            item("Custom speed…", MenuAction::AskFanRpm)
        }
        (None, None) => {
            items.push(text("Speeds in RPM: measure the fan speeds first."));
            item("Custom speed…", MenuAction::AskFanRpm)
        }
    };
    if !choices.contains(&chosen) {
        choices.push(chosen);
    }
    let words = |goal: &Option<Goal>| goal.map_or_else(|| "Off".to_string(), Goal::words);
    let selected = choices.iter().position(|goal| *goal == chosen).unwrap_or(0);
    let labels: Vec<String> = choices.iter().map(words).collect();
    let value = goal_words(&chosen);
    items.push(
        RadioGroup {
            selected,
            select: Box::new(move |tray: &mut FahTray, index: usize| {
                if let Some(goal) = choices.get(index) {
                    send_change(tray, Change::Fans(*goal));
                }
            }),
            options: labels
                .into_iter()
                .map(|label| RadioItem {
                    label,
                    ..Default::default()
                })
                .collect(),
        }
        .into(),
    );
    items.push(MenuItem::Separator);
    items.push(custom);
    submenu(
        format!("{}: {value}", settings::FANS_NAME),
        items,
        can_change,
    )
}

/// "After folding, fans go: back to how they were".
fn after_folding_menu(chosen: AfterFolding, can_change: bool) -> MenuItem<FahTray> {
    let items = vec![
        text(settings::FANS_AFTER_DESCRIPTION),
        MenuItem::Separator,
        RadioGroup {
            selected: AfterFolding::ALL
                .iter()
                .position(|after| *after == chosen)
                .unwrap_or(0),
            select: Box::new(|tray: &mut FahTray, index: usize| {
                if let Some(after) = AfterFolding::ALL.get(index) {
                    send_change(tray, Change::FansAfter(*after));
                }
            }),
            options: AfterFolding::ALL
                .iter()
                .map(|after| RadioItem {
                    label: after.name().to_string(),
                    ..Default::default()
                })
                .collect(),
        }
        .into(),
    ];
    submenu(
        format!("{}: {}", settings::FANS_AFTER_NAME, chosen.name()),
        items,
        can_change,
    )
}

/// "Fan app: Auto-detect (DAMX)", with every app (untested ones marked) and
/// what was found; the CoolerControl token only with CoolerControl chosen,
/// the custom commands only with custom commands chosen.
fn fan_app_menu(config: &Config, fans: &FanView, can_change: bool) -> MenuItem<FahTray> {
    let chosen = config.fan_app;
    let mut items = vec![
        text(settings::FAN_APP_DESCRIPTION),
        MenuItem::Separator,
        RadioGroup {
            selected: AppKind::ALL
                .iter()
                .position(|kind| *kind == chosen)
                .unwrap_or(0),
            select: Box::new(|tray: &mut FahTray, index: usize| {
                if let Some(kind) = AppKind::ALL.get(index) {
                    send_change(tray, Change::FanApp(*kind));
                }
            }),
            options: AppKind::ALL
                .iter()
                .map(|kind| RadioItem {
                    label: kind.menu_name(),
                    ..Default::default()
                })
                .collect(),
        }
        .into(),
        MenuItem::Separator,
    ];
    if fans.found.is_empty() {
        items.push(text("Looking for fan apps…"));
    }
    for line in &fans.found {
        items.push(text(line));
    }
    match chosen {
        AppKind::CoolerControl => {
            items.push(MenuItem::Separator);
            items.push(item(
                "CoolerControl access token…",
                MenuAction::AskCoolerControlToken,
            ));
        }
        AppKind::Custom => {
            items.push(MenuItem::Separator);
            for command in FanCommand::ALL {
                let current = command.get(config);
                let shown = if current.is_empty() {
                    "not set".to_string()
                } else if current.chars().count() > 40 {
                    format!("{}…", current.chars().take(40).collect::<String>())
                } else {
                    current.to_string()
                };
                items.push(item(
                    &format!("{}: {shown}…", command.name()),
                    MenuAction::AskFanCommand(command),
                ));
            }
        }
        _ => {}
    }
    let in_use = match (chosen, &fans.app) {
        (AppKind::Auto, Some(app)) => format!("Auto-detect ({app})"),
        (AppKind::Auto, None) => "Auto-detect (none found)".to_string(),
        (kind, _) => kind.menu_name(),
    };
    submenu(
        format!("{}: {in_use}", settings::FAN_APP_NAME),
        items,
        can_change,
    )
}

/// "Measure fan speeds": its description, what was measured, and the
/// button (or how far it got, and Stop).
fn measure_menu(fans: &FanView) -> MenuItem<FahTray> {
    let mut items = vec![text(settings::MEASURE_DESCRIPTION), MenuItem::Separator];
    if let Some(progress) = &fans.measuring {
        items.push(text(progress));
        items.push(item("Stop measuring", MenuAction::StopMeasuringFans));
    } else {
        if fans.table.is_empty() {
            items.push(text("Not measured yet."));
        }
        for line in &fans.table {
            items.push(text(line));
        }
        items.push(item("Measure now…", MenuAction::AskMeasureFans));
    }
    let label = settings::MEASURE_NAME.trim_end_matches('…');
    let label = if fans.measuring.is_some() {
        format!("{label}: measuring now")
    } else {
        label.to_string()
    };
    submenu(label, items, true)
}

/// The Schedule submenu: the switch for all schedules, the next change,
/// each schedule (a submenu with its checkbox, Edit… and Delete…), ways to
/// add one, and what to do about a missed schedule.
fn schedule_menu(view: &ScheduleView) -> MenuItem<FahTray> {
    let mut items = vec![
        text("Fold at the times you choose. Fold, Pause and Finish"),
        text("in this menu win until the next scheduled change."),
        MenuItem::Separator,
    ];
    if let Some(problem) = &view.file_problem {
        items.push(text(
            "The schedule file has a mistake, so no schedule is used:",
        ));
        items.push(text(problem));
        items.push(item("Open schedule file", MenuAction::OpenScheduleFile));
        items.push(item(
            "Start over without schedules…",
            MenuAction::AskResetSchedules,
        ));
        return submenu("Schedule: not used".to_string(), items, true);
    }

    let on = view.on;
    items.push(
        CheckmarkItem {
            label: "Use schedules".to_string(),
            checked: on,
            activate: Box::new(move |tray: &mut FahTray| {
                let _ = tray.events.send(Event::Menu(MenuAction::SchedulesOn(!on)));
            }),
            ..Default::default()
        }
        .into(),
    );
    items.push(text(&view.next));
    items.push(MenuItem::Separator);

    for (index, line) in view.list.iter().enumerate() {
        items.push(schedule_entry(index, line));
    }
    if view.list.is_empty() {
        items.push(text("No schedules yet"));
    }
    items.push(MenuItem::Separator);

    items.push(item("Add schedule…", MenuAction::AddSchedule));
    for (preset, words) in &view.presets {
        items.push(item(
            &format!("Add \u{201c}{words}\u{201d}"),
            MenuAction::AddPreset(*preset),
        ));
    }
    items.push(item("Fold until…", MenuAction::FoldUntil));
    items.push(MenuItem::Separator);

    items.push(if_missed_menu(view.if_missed));
    items.push(logged_out_menu(&view.logged_out));
    items.push(MenuItem::Separator);
    items.push(item("Open schedule file", MenuAction::OpenScheduleFile));

    let label = if on { "Schedule: on" } else { "Schedule: off" };
    submenu(label.to_string(), items, true)
}

/// One schedule: "Weekdays: on" with what it does, its checkbox, Edit…
/// and Delete…. (A menu entry cannot be both a checkbox and open the
/// editor, so each schedule gets a small submenu of its own.)
fn schedule_entry(index: usize, line: &ScheduleLine) -> MenuItem<FahTray> {
    let name = line.name.clone();
    let on = line.on;
    let switch = MenuAction::ScheduleOn {
        index,
        name: name.clone(),
        on: !on,
    };
    let items = vec![
        text(&line.summary),
        text(&line.cause),
        text(&line.fans),
        MenuItem::Separator,
        CheckmarkItem {
            label: "On".to_string(),
            checked: on,
            activate: Box::new(move |tray: &mut FahTray| {
                let _ = tray.events.send(Event::Menu(switch.clone()));
            }),
            ..Default::default()
        }
        .into(),
        item(
            "Edit…",
            MenuAction::EditSchedule {
                index,
                name: name.clone(),
            },
        ),
        item("Delete…", MenuAction::AskDeleteSchedule { index, name }),
    ];
    let state = if on { "on" } else { "off" };
    submenu(format!("{}: {state}", line.name), items, true)
}

/// "If a schedule was missed: Ask me", with one radio button per choice,
/// each saying what it does.
fn if_missed_menu(chosen: IfMissed) -> MenuItem<FahTray> {
    let items = vec![
        text("When a scheduled change was missed because the computer"),
        text("was asleep or off, or you were logged out:"),
        MenuItem::Separator,
        RadioGroup {
            selected: IfMissed::ALL
                .iter()
                .position(|choice| *choice == chosen)
                .unwrap_or(0),
            select: Box::new(|tray: &mut FahTray, index: usize| {
                if let Some(choice) = IfMissed::ALL.get(index) {
                    let _ = tray.events.send(Event::Menu(MenuAction::IfMissed(*choice)));
                }
            }),
            options: IfMissed::ALL
                .iter()
                .map(|choice| RadioItem {
                    label: format!("{}: {}", choice.name(), choice.description()),
                    ..Default::default()
                })
                .collect(),
        }
        .into(),
    ];
    submenu(
        format!("If a schedule was missed: {}", chosen.name()),
        items,
        true,
    )
}

/// "Run schedules when logged out: off", with what it does and a checkbox,
/// or why it is unavailable.
fn logged_out_menu(state: &LoggedOut) -> MenuItem<FahTray> {
    const NAME: &str = "Run schedules when logged out";
    let mut items = vec![
        text("Checks the schedules every minute, also while you are logged"),
        text("out or before you log in (a systemd timer of your own; no"),
        text("password needed). A missed change set to \u{201c}Ask me\u{201d} waits"),
        text("for your next login."),
        MenuItem::Separator,
    ];
    let label = match state {
        LoggedOut::Unknown => {
            items.push(text("Checking…"));
            format!("{NAME}: checking")
        }
        LoggedOut::Unavailable(reason) => {
            items.push(text(&format!("Unavailable: {reason}")));
            format!("{NAME}: unavailable")
        }
        LoggedOut::On | LoggedOut::Off => {
            let on = *state == LoggedOut::On;
            items.push(
                CheckmarkItem {
                    label: NAME.to_string(),
                    checked: on,
                    activate: Box::new(move |tray: &mut FahTray| {
                        let action = MenuAction::RunWhenLoggedOut(!on);
                        let _ = tray.events.send(Event::Menu(action));
                    }),
                    ..Default::default()
                }
                .into(),
            );
            format!("{NAME}: {}", if on { "on" } else { "off" })
        }
    };
    submenu(label, items, true)
}

/// "Debug log: off" with the description and a checkbox (plus `extra`
/// items), or the reason it is unavailable.
fn switch_menu(
    switch: Switch,
    on: bool,
    enabled: bool,
    unavailable: Option<&str>,
    extra: Vec<MenuItem<FahTray>>,
) -> MenuItem<FahTray> {
    let mut items = vec![text(switch.description()), MenuItem::Separator];
    let label = match unavailable {
        Some(reason) => {
            items.push(text(&format!("Unavailable: {reason}")));
            format!("{}: unavailable", switch.name())
        }
        None => {
            items.push(
                CheckmarkItem {
                    label: switch.name().to_string(),
                    checked: on,
                    activate: Box::new(move |tray: &mut FahTray| {
                        send_change(tray, Change::Switch(switch, !on))
                    }),
                    ..Default::default()
                }
                .into(),
            );
            items.extend(extra);
            format!("{}: {}", switch.name(), if on { "on" } else { "off" })
        }
    };
    submenu(label, items, enabled)
}

/// "GPU threshold: 8%" with the description, one radio button per choice
/// and "Custom…", or the reason it is unavailable.
fn number_menu(
    number: Number,
    value: u64,
    enabled: bool,
    unavailable: Option<&str>,
) -> MenuItem<FahTray> {
    let mut items = vec![text(number.description()), MenuItem::Separator];
    if let Some(reason) = unavailable {
        items.push(text(&format!("Unavailable: {reason}")));
        return submenu(format!("{}: unavailable", number.name()), items, enabled);
    }

    // The menu's choices, plus the current value if it was typed in.
    let mut values: Vec<u64> = number.choices().to_vec();
    let mut labels: Vec<String> = values.iter().map(|v| number.show(*v)).collect();
    if !values.contains(&value) {
        values.push(value);
        labels.push(format!("{} (custom)", number.show(value)));
    }
    let selected = values.iter().position(|v| *v == value).unwrap_or(0);
    items.push(
        RadioGroup {
            selected,
            // ksni says which button was clicked by its position in the list.
            select: Box::new(move |tray: &mut FahTray, index: usize| {
                if let Some(chosen) = values.get(index) {
                    send_change(tray, Change::Number(number, *chosen));
                }
            }),
            options: labels
                .into_iter()
                .map(|label| RadioItem {
                    label,
                    ..Default::default()
                })
                .collect(),
        }
        .into(),
    );
    items.push(MenuItem::Separator);
    items.push(item("Custom…", MenuAction::AskNumber(number)));
    let label = format!("{}: {}", number.name(), number.show(value));
    submenu(label, items, enabled)
}

/// "Ignored programs: 2" with the list (click one to remove it), the
/// programs in the last GPU reading and "Add by name…".
fn ignore_menu(view: &SettingsView, enabled: bool, unavailable: Option<&str>) -> MenuItem<FahTray> {
    let ignore = &view.config.ignore;
    let mut items = vec![text(settings::IGNORE_DESCRIPTION), MenuItem::Separator];
    if let Some(reason) = unavailable {
        items.push(text(&format!("Unavailable: {reason}")));
        return submenu(
            format!("{}: unavailable", settings::IGNORE_NAME),
            items,
            enabled,
        );
    }

    if ignore.is_empty() {
        items.push(text("None yet"));
    } else {
        items.push(text("Click a name to remove it:"));
        for name in ignore {
            let remove = MenuAction::Change(Change::RemoveIgnored(name.clone()));
            items.push(item(name, remove));
        }
    }
    items.push(MenuItem::Separator);

    // Only from the last reading: building a menu never wakes the GPU.
    let mut programs = Vec::new();
    for (name, percent) in &view.using_gpu {
        let add = MenuAction::Change(Change::AddIgnored(name.clone()));
        programs.push(item(&format!("{name} ({percent}%)"), add));
    }
    if programs.is_empty() {
        programs.push(text("None in the last GPU reading"));
        programs.push(text("(the GPU is read while a work unit folds on it)"));
    }
    items.push(submenu(
        "Add a program using the GPU now".to_string(),
        programs,
        true,
    ));
    items.push(item("Add by name…", MenuAction::AskProgramName));

    let count = if ignore.is_empty() {
        "none".to_string()
    } else {
        ignore.len().to_string()
    };
    submenu(
        format!("{}: {count}", settings::IGNORE_NAME),
        items,
        enabled,
    )
}

/// Makes text safe to show in the tooltip, which Plasma reads as HTML.
fn escape_html(text: &str) -> String {
    text.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

impl Tray for FahTray {
    /// Left click opens the menu too, like the Windows tray.
    const MENU_ON_ACTIVATE: bool = true;

    /// A stable name for this tray item.
    fn id(&self) -> String {
        "fah-tray".to_string()
    }

    /// The name Plasma shows in its system tray settings.
    fn title(&self) -> String {
        "Folding@home".to_string()
    }

    /// The icon, chosen by status.
    fn icon_name(&self) -> String {
        icon_name(self.view.status).to_string()
    }

    /// The hover text: a title and one line per entry in the view.
    fn tool_tip(&self) -> ToolTip {
        let lines: Vec<String> = self
            .view
            .lines
            .iter()
            .map(|line| escape_html(line))
            .collect();
        ToolTip {
            title: "Folding@home".to_string(),
            description: lines.join("<br>"),
            icon_name: icon_name(self.view.status).to_string(),
            ..Default::default()
        }
    }

    /// The menu: the Windows tray's items plus Finish, and two ways to quit.
    /// While the client is not running, "Start folding" replaces the
    /// folding controls.
    fn menu(&self) -> Vec<MenuItem<Self>> {
        let running = self.view.status != Status::NotRunning;
        let mut menu = vec![
            item("Web Control", MenuAction::WebControl),
            MenuItem::Separator,
        ];
        if running {
            menu.push(item("Fold", MenuAction::Fold));
            menu.push(item("Pause", MenuAction::Pause));
            menu.push(item("Finish", MenuAction::Finish));
        } else {
            menu.push(item("Start folding", MenuAction::StartFolding));
        }
        menu.push(MenuItem::Separator);
        // These work whether or not the client runs.
        menu.push(schedule_menu(&self.view.schedules));
        menu.push(settings_menu(&self.view.settings));
        menu.push(item("About", MenuAction::About));
        menu.push(MenuItem::Separator);
        if running {
            menu.push(item("Quit and stop folding", MenuAction::QuitAndStop));
        }
        menu.push(item("Close tray only", MenuAction::CloseTray));
        menu
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc;

    /// The labels of a menu, with "---" for separators and " >" after a
    /// submenu.
    fn labels(menu: &[MenuItem<FahTray>]) -> Vec<String> {
        menu.iter()
            .map(|entry| match entry {
                MenuItem::Standard(standard) => standard.label.clone(),
                MenuItem::Separator => "---".to_string(),
                MenuItem::SubMenu(sub) => format!("{} >", sub.label),
                _ => "?".to_string(),
            })
            .collect()
    }

    /// The whole menu as indented lines: "~ " marks text that cannot be
    /// clicked, "[x]" a ticked checkbox, "(•)" the chosen radio button.
    fn tree(menu: &[MenuItem<FahTray>], depth: usize, lines: &mut Vec<String>) {
        let indent = "  ".repeat(depth);
        for entry in menu {
            match entry {
                MenuItem::Standard(item) => {
                    let grey = if item.enabled { "" } else { "~ " };
                    lines.push(format!("{indent}{grey}{}", item.label));
                }
                MenuItem::Separator => lines.push(format!("{indent}---")),
                MenuItem::Checkmark(item) => {
                    let tick = if item.checked { "x" } else { " " };
                    lines.push(format!("{indent}[{tick}] {}", item.label));
                }
                MenuItem::SubMenu(sub) => {
                    let grey = if sub.enabled { "" } else { "~ " };
                    lines.push(format!("{indent}{grey}{} >", sub.label));
                    tree(&sub.submenu, depth + 1, lines);
                }
                MenuItem::RadioGroup(group) => {
                    for (index, option) in group.options.iter().enumerate() {
                        let dot = if index == group.selected { "•" } else { " " };
                        lines.push(format!("{indent}({dot}) {}", option.label));
                    }
                }
            }
        }
    }

    /// The Settings submenu of a tray showing `settings`, as lines.
    fn settings_lines(settings: SettingsView) -> Vec<String> {
        let (sender, _receiver) = mpsc::channel();
        let mut tray = FahTray::new(sender);
        tray.view.settings = settings;
        let mut lines = Vec::new();
        tree(&[settings_menu(&tray.view.settings)], 0, &mut lines);
        lines
    }

    /// Settings as on a laptop: defaults, one ignored program, Steam in the
    /// last GPU reading.
    fn laptop() -> SettingsView {
        SettingsView {
            config: Config {
                ignore: vec!["obs*".to_string()],
                ..Config::default()
            },
            using_gpu: vec![("steam".to_string(), 12)],
            autostart: true,
            boot_start: BootStart::On,
            ..SettingsView::default()
        }
    }

    /// Finds a submenu (at any depth) by the start of its label.
    fn find<'a>(menu: &'a [MenuItem<FahTray>], label: &str) -> &'a [MenuItem<FahTray>] {
        for entry in menu {
            if let MenuItem::SubMenu(sub) = entry {
                if sub.label.starts_with(label) {
                    return &sub.submenu;
                }
                let inner = find(&sub.submenu, label);
                if !inner.is_empty() {
                    return inner;
                }
            }
        }
        &[]
    }

    /// A Schedule menu with two schedules, one of them off.
    fn two_schedules() -> ScheduleView {
        ScheduleView {
            on: true,
            file_problem: None,
            list: vec![
                ScheduleLine {
                    name: "Weekdays".to_string(),
                    on: true,
                    summary: "Weekdays, 6:00 AM to 11:00 PM, then Finish".to_string(),
                    cause: "Cause: your usual one".to_string(),
                    fans: "Fans: the general setting (off)".to_string(),
                },
                ScheduleLine {
                    name: "Weekend".to_string(),
                    on: false,
                    summary: "Weekends, 8:00 AM to 6:00 PM, then Pause".to_string(),
                    cause: "Cause: Cancer".to_string(),
                    fans: "Fans: Max".to_string(),
                },
            ],
            next: "Next: Finish at 11:00 PM".to_string(),
            if_missed: IfMissed::Ask,
            presets: vec![
                (
                    Preset::EveryDay,
                    "Every day, 6:00 AM to 11:00 PM, then Finish".to_string(),
                ),
                (
                    Preset::Weekdays,
                    "Weekdays only, 6:00 AM to 11:00 PM, then Finish".to_string(),
                ),
            ],
            logged_out: LoggedOut::Off,
        }
    }

    /// The Schedule submenu showing `view`, as lines.
    fn schedule_lines(view: &ScheduleView) -> Vec<String> {
        let mut lines = Vec::new();
        tree(&[schedule_menu(view)], 0, &mut lines);
        lines
    }

    #[test]
    fn the_schedule_menu() {
        assert_eq!(
            schedule_lines(&two_schedules()),
            [
                "Schedule: on >",
                "  ~ Fold at the times you choose. Fold, Pause and Finish",
                "  ~ in this menu win until the next scheduled change.",
                "  ---",
                "  [x] Use schedules",
                "  ~ Next: Finish at 11:00 PM",
                "  ---",
                "  Weekdays: on >",
                "    ~ Weekdays, 6:00 AM to 11:00 PM, then Finish",
                "    ~ Cause: your usual one",
                "    ~ Fans: the general setting (off)",
                "    ---",
                "    [x] On",
                "    Edit…",
                "    Delete…",
                "  Weekend: off >",
                "    ~ Weekends, 8:00 AM to 6:00 PM, then Pause",
                "    ~ Cause: Cancer",
                "    ~ Fans: Max",
                "    ---",
                "    [ ] On",
                "    Edit…",
                "    Delete…",
                "  ---",
                "  Add schedule…",
                "  Add \u{201c}Every day, 6:00 AM to 11:00 PM, then Finish\u{201d}",
                "  Add \u{201c}Weekdays only, 6:00 AM to 11:00 PM, then Finish\u{201d}",
                "  Fold until…",
                "  ---",
                "  If a schedule was missed: Ask me >",
                "    ~ When a scheduled change was missed because the computer",
                "    ~ was asleep or off, or you were logged out:",
                "    ---",
                "    (•) Ask me: a notification asks what to do (after login or wake-up)",
                "    ( ) Apply it: do what the schedule wants now, without asking",
                "    ( ) Pause: pause folding, without asking",
                "    ( ) Finish: finish the current work unit, then stop, without asking",
                "    ( ) Skip: leave folding as it is; a missed one-time schedule is deleted",
                "  Run schedules when logged out: off >",
                "    ~ Checks the schedules every minute, also while you are logged",
                "    ~ out or before you log in (a systemd timer of your own; no",
                "    ~ password needed). A missed change set to \u{201c}Ask me\u{201d} waits",
                "    ~ for your next login.",
                "    ---",
                "    [ ] Run schedules when logged out",
                "  ---",
                "  Open schedule file",
            ]
        );
    }

    #[test]
    fn a_broken_schedule_file_only_offers_a_way_out() {
        let broken = ScheduleView {
            file_problem: Some("line 3: missing field `windows`".to_string()),
            ..ScheduleView::default()
        };
        assert_eq!(
            schedule_lines(&broken),
            [
                "Schedule: not used >",
                "  ~ Fold at the times you choose. Fold, Pause and Finish",
                "  ~ in this menu win until the next scheduled change.",
                "  ---",
                "  ~ The schedule file has a mistake, so no schedule is used:",
                "  ~ line 3: missing field `windows`",
                "  Open schedule file",
                "  Start over without schedules…",
            ]
        );
    }

    #[test]
    fn schedule_clicks_send_the_action() {
        let (sender, receiver) = mpsc::channel();
        let mut tray = FahTray::new(sender);
        let menu = vec![schedule_menu(&two_schedules())];
        // The "On" checkbox of the second schedule switches it on.
        let weekend = find(&menu, "Weekend");
        let MenuItem::Checkmark(on) = &weekend[4] else {
            panic!("expected the On checkbox")
        };
        (on.activate)(&mut tray);
        assert!(matches!(
            receiver.try_recv(),
            Ok(Event::Menu(MenuAction::ScheduleOn { index: 1, ref name, on: true })) if name == "Weekend"
        ));
        // Choosing "Skip" for missed schedules.
        let missed = find(&menu, "If a schedule was missed");
        let MenuItem::RadioGroup(group) = &missed[3] else {
            panic!("expected the choices")
        };
        (group.select)(&mut tray, 4);
        assert!(matches!(
            receiver.try_recv(),
            Ok(Event::Menu(MenuAction::IfMissed(IfMissed::Skip)))
        ));
        // "Run schedules when logged out" on.
        let logged_out = find(&menu, "Run schedules when logged out");
        let MenuItem::Checkmark(switch) = &logged_out[5] else {
            panic!("expected the checkbox")
        };
        (switch.activate)(&mut tray);
        assert!(matches!(
            receiver.try_recv(),
            Ok(Event::Menu(MenuAction::RunWhenLoggedOut(true)))
        ));
    }

    #[test]
    fn run_when_logged_out_says_why_it_is_unavailable() {
        let view = ScheduleView {
            logged_out: LoggedOut::Unavailable("fah-tray-schedule.timer is not installed".into()),
            ..two_schedules()
        };
        let lines = schedule_lines(&view);
        let at = lines
            .iter()
            .position(|line| line.starts_with("  Run schedules when logged out"))
            .unwrap();
        assert_eq!(lines[at], "  Run schedules when logged out: unavailable >");
        assert_eq!(
            lines[at + 6],
            "    ~ Unavailable: fah-tray-schedule.timer is not installed"
        );
    }

    #[test]
    fn menu_while_running_and_stopped() {
        let (sender, _receiver) = mpsc::channel();
        let mut tray = FahTray::new(sender);
        tray.view.status = Status::Folding;
        assert_eq!(
            labels(&tray.menu()),
            [
                "Web Control",
                "---",
                "Fold",
                "Pause",
                "Finish",
                "---",
                "Schedule: off >",
                "Settings >",
                "About",
                "---",
                "Quit and stop folding",
                "Close tray only"
            ]
        );
        tray.view.status = Status::NotRunning;
        assert_eq!(
            labels(&tray.menu()),
            [
                "Web Control",
                "---",
                "Start folding",
                "---",
                "Schedule: off >",
                "Settings >",
                "About",
                "---",
                "Close tray only"
            ]
        );
    }

    #[test]
    fn clicking_sends_the_action() {
        let (sender, receiver) = mpsc::channel();
        let mut tray = FahTray::new(sender);
        tray.view.status = Status::Paused;
        let menu = tray.menu();
        let MenuItem::Standard(fold) = &menu[2] else {
            panic!("expected Fold")
        };
        (fold.activate)(&mut tray);
        assert!(matches!(
            receiver.try_recv(),
            Ok(Event::Menu(MenuAction::Fold))
        ));
    }

    #[test]
    fn the_settings_menu() {
        let lines = settings_lines(laptop());
        // The settings themselves (the second level).
        let top: Vec<&str> = lines
            .iter()
            .filter(|line| line.starts_with("  ") && !line.starts_with("    "))
            .map(|line| line.trim())
            .collect();
        assert_eq!(
            top,
            [
                "Auto-pause: on >",
                "GPU threshold: 8% >",
                "Pause after: 5 s >",
                "Resume after: 30 s >",
                "Ignored programs: 1 >",
                "---",
                "Fans: off >",
                "---",
                "Pause/resume notifications: on >",
                "Debug log: off >",
                "Start folding at boot: on >",
                "Start the tray at login: on >",
                "---",
                "Open settings file",
                "Reset to defaults…"
            ]
        );

        // One number setting in full.
        let start = lines
            .iter()
            .position(|l| l == "  GPU threshold: 8% >")
            .unwrap();
        assert_eq!(
            lines[start + 1..start + 12],
            [
                "    ~ A program counts as using the GPU when it keeps the GPU busier than this.",
                "    ---",
                "    ( ) 3%",
                "    ( ) 5%",
                "    ( ) 6%",
                "    (•) 8%",
                "    ( ) 10%",
                "    ( ) 15%",
                "    ( ) 20%",
                "    ---",
                "    Custom…",
            ]
        );
        let has = |line: &str| lines.iter().any(|l| l == line);
        assert!(has("    [x] Auto-pause"));
        assert!(has("    ( ) 2 min"));
        assert!(has("    ~ Click a name to remove it:"));
        assert!(has("    obs*"));
        assert!(has("      steam (12%)"));
        assert!(has("    Add by name…"));
        assert!(has("    [ ] Debug log"));
        assert!(!lines.iter().any(|l| l.contains("Open debug log")));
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
            no_rpm: None,
            measuring: None,
        }
    }

    #[test]
    fn the_fan_settings() {
        let mut view = laptop();
        view.fans = measured();
        view.config.fans_while_folding = Some(Goal::Rpm(6000));
        let lines = settings_lines(view);
        // One submenu for everything about the fans.
        let start = lines
            .iter()
            .position(|l| l == "  Fans: 6,000 RPM >")
            .unwrap();
        let inside: Vec<&str> = lines[start + 1..]
            .iter()
            .take_while(|line| line.starts_with("    "))
            .filter(|line| !line.starts_with("      "))
            .map(|line| line.trim())
            .collect();
        assert_eq!(
            inside,
            [
                "~ Turn the laptop's fans up through your fan app while the client folds.",
                "---",
                "Fans while folding: 6,000 RPM >",
                "After folding, fans go: back to how they were >",
                "Fan app: Auto-detect (DAMX) >",
                "Measure fan speeds >",
            ]
        );
        let start = lines
            .iter()
            .position(|l| l == "    Fans while folding: 6,000 RPM >")
            .unwrap();
        assert_eq!(
            lines[start + 1..start + 12],
            [
                "      ~ How fast the fans run while the client folds; schedules can choose their own.",
                "      ---",
                "      ( ) Off",
                "      ( ) Max",
                "      ( ) 2,000 RPM",
                "      ( ) 3,000 RPM",
                "      ( ) 4,000 RPM",
                "      ( ) 5,000 RPM",
                "      (•) 6,000 RPM",
                "      ---",
                "      Custom speed…",
            ]
        );
        let has = |line: &str| lines.iter().any(|l| l == line);
        assert!(has("      (•) back to how they were"));
        assert!(has("      ( ) to auto"));
        assert!(has("      ( ) DAMX"));
        assert!(has("      ( ) NBFC-Linux (untested)"));
        assert!(has("      ( ) CoolerControl (untested)"));
        assert!(has("      ( ) Custom commands"));
        assert!(has("      ~ DAMX: found (daemon 0.5.2)"));
        // The measured speeds, once, where they were measured.
        assert!(has("      ~ CPU fan up to 5,400 RPM (Max mode 6,100)"));
        assert_eq!(
            lines.iter().filter(|l| l.contains("CPU fan up to")).count(),
            1
        );
        assert!(has("      Measure now…"));
    }

    #[test]
    fn app_specific_items_only_for_the_chosen_app() {
        let lines_for = |app: AppKind| {
            let mut view = laptop();
            view.fans = measured();
            view.config.fan_app = app;
            settings_lines(view)
        };
        let token = |lines: &[String]| lines.iter().any(|l| l.contains("access token…"));
        let commands = |lines: &[String]| lines.iter().any(|l| l.contains("Command to "));
        let auto = lines_for(AppKind::Auto);
        assert!(!token(&auto) && !commands(&auto));
        let damx = lines_for(AppKind::Damx);
        assert!(!token(&damx) && !commands(&damx));
        let cooler = lines_for(AppKind::CoolerControl);
        assert!(cooler.contains(&"      CoolerControl access token…".to_string()));
        assert!(!commands(&cooler));
        let custom = lines_for(AppKind::Custom);
        assert!(!token(&custom));
        for line in [
            "      Command to turn the fans up: not set…",
            "      Command to put the fans back: not set…",
            "      Command to read the fans: not set…",
        ] {
            assert!(custom.contains(&line.to_string()), "{line}");
        }
    }

    #[test]
    fn fans_in_percent_without_speed_sensors() {
        let mut view = laptop();
        view.fans.no_rpm = Some("no fan speed sensors found".to_string());
        view.config.fans_while_folding = Some(Goal::Percent(60));
        let lines = settings_lines(view);
        let has = |line: &str| lines.iter().any(|l| l == line);
        assert!(has("  Fans: 60% >"));
        assert!(has("    Fans while folding: 60% >"));
        assert!(has(
            "      ~ No RPM here (no fan speed sensors found): levels in percent."
        ));
        assert!(has("      ( ) 70%"));
        assert!(has("      (•) 60%"));
        assert!(has("      Custom level…"));
        assert!(!has("      Custom speed…"));
    }

    #[test]
    fn measuring_shows_its_progress_and_stop() {
        let mut view = laptop();
        view.fans = measured();
        view.fans.measuring = Some("Measuring fan speeds: step 3 of 15 (30%)".to_string());
        let lines = settings_lines(view);
        let has = |line: &str| lines.iter().any(|l| l == line);
        assert!(has("  Fans: off, measuring now >"));
        assert!(has("    Measure fan speeds: measuring now >"));
        assert!(has("      ~ Measuring fan speeds: step 3 of 15 (30%)"));
        assert!(has("      Stop measuring"));
        assert!(!has("      Measure now…"));
    }

    #[test]
    fn rpm_choices_stop_at_the_top_speed() {
        assert_eq!(rpm_choices(5400), vec![2000, 3000, 4000, 5000]);
        assert_eq!(rpm_choices(1500), Vec::<u32>::new());
    }

    #[test]
    fn custom_values_and_the_debug_log() {
        let mut view = laptop();
        view.config.gpu_threshold_percent = 12;
        view.config.debug = true;
        view.using_gpu.clear();
        let lines = settings_lines(view);
        let has = |line: &str| lines.iter().any(|l| l == line);
        assert!(has("  GPU threshold: 12% >"));
        assert!(has("    (•) 12% (custom)"));
        assert!(has("    Open debug log"));
        assert!(has("      ~ None in the last GPU reading"));
    }

    #[test]
    fn start_folding_at_boot() {
        let has = |view: SettingsView, line: &str| settings_lines(view).iter().any(|l| l == line);
        let mut view = laptop();
        view.boot_start = BootStart::Off;
        assert!(has(view.clone(), "  Start folding at boot: off >"));
        assert!(has(view.clone(), "    [ ] Start folding at boot"));

        view.boot_start = BootStart::Unavailable("the Folding@home client is not installed".into());
        assert!(has(view.clone(), "  Start folding at boot: unavailable >"));
        assert!(has(
            view.clone(),
            "    ~ Unavailable: the Folding@home client is not installed"
        ));

        // Not in the settings file: still works when that file is broken.
        view.boot_start = BootStart::On;
        view.file_problem = Some("line 1: invalid type".to_string());
        assert!(has(view, "  Start folding at boot: on >"));
    }

    #[test]
    fn without_an_nvidia_gpu() {
        let mut view = laptop();
        view.auto_pause_unavailable = Some("no NVIDIA GPU found".to_string());
        let lines = settings_lines(view);
        let has = |line: &str| lines.iter().any(|l| l == line);
        for name in [
            "Auto-pause",
            "GPU threshold",
            "Pause after",
            "Resume after",
            "Ignored programs",
        ] {
            assert!(has(&format!("  {name}: unavailable >")), "{name}");
        }
        assert!(has("    ~ Unavailable: no NVIDIA GPU found"));
        // The rest still works.
        assert!(has("  Pause/resume notifications: on >"));
        assert!(has("    [x] Pause/resume notifications"));
    }

    #[test]
    fn with_a_mistake_in_the_settings_file() {
        let mut view = laptop();
        view.file_problem = Some("line 2: invalid type".to_string());
        let lines = settings_lines(view);
        assert_eq!(
            lines[..6],
            [
                "Settings >",
                "  ~ The settings file has a mistake, so the defaults are in use:",
                "  ~ line 2: invalid type",
                "  Open settings file",
                "  Reset to defaults…",
                "  ---",
            ]
        );
        assert!(lines.contains(&"  ~ GPU threshold: 8% >".to_string()));
        assert!(lines.contains(&"  Start the tray at login: on >".to_string()));
    }

    #[test]
    fn clicking_in_the_settings_menu() {
        let (sender, receiver) = mpsc::channel();
        let mut tray = FahTray::new(sender);
        tray.view.settings = laptop();
        let menu = [settings_menu(&tray.view.settings)];
        let mut sent = Vec::new();

        // The radio button "20%" (the 7th choice).
        let MenuItem::RadioGroup(group) = &find(&menu, "GPU threshold")[2] else {
            panic!("expected the choices")
        };
        (group.select)(&mut tray, 6);
        sent.push(receiver.try_recv().unwrap());

        // The Auto-pause checkbox, ticked now.
        let MenuItem::Checkmark(checkbox) = &find(&menu, "Auto-pause")[2] else {
            panic!("expected a checkbox")
        };
        (checkbox.activate)(&mut tray);
        sent.push(receiver.try_recv().unwrap());

        // "obs*" in the ignore list, and Steam from the GPU reading.
        let ignore = find(&menu, "Ignored programs");
        let MenuItem::Standard(obs) = &ignore[3] else {
            panic!("expected obs*")
        };
        (obs.activate)(&mut tray);
        sent.push(receiver.try_recv().unwrap());
        let MenuItem::Standard(steam) = &find(&menu, "Add a program using")[0] else {
            panic!("expected steam")
        };
        (steam.activate)(&mut tray);
        sent.push(receiver.try_recv().unwrap());

        let changes: Vec<Change> = sent
            .into_iter()
            .map(|event| match event {
                Event::Menu(MenuAction::Change(change)) => change,
                other => panic!("unexpected {other:?}"),
            })
            .collect();
        assert_eq!(
            changes,
            [
                Change::Number(Number::Threshold, 20),
                Change::Switch(Switch::AutoPause, false),
                Change::RemoveIgnored("obs*".to_string()),
                Change::AddIgnored("steam".to_string()),
            ]
        );
    }

    #[test]
    fn tooltip_is_escaped() {
        let (sender, _receiver) = mpsc::channel();
        let mut tray = FahTray::new(sender);
        tray.view.lines = vec![
            "Folding".to_string(),
            "Auto-paused: <game> & co".to_string(),
        ];
        assert_eq!(
            tray.tool_tip().description,
            "Folding<br>Auto-paused: &lt;game&gt; &amp; co"
        );
    }
}
