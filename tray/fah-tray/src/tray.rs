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

use crate::event::{Event, MenuAction, Preset};
use crate::runner::LoggedOut;
use crate::schedule::IfMissed;
use crate::state::Status;

/// Everything the tray displays, prepared by the main loop (app.rs).
#[derive(Debug, Clone, PartialEq)]
pub struct View {
    pub status: Status,
    /// Tooltip lines (state, progress, points per day, auto-pause).
    pub lines: Vec<String>,
    /// The fan speeds are being measured: "Stop measuring fans" is shown.
    pub measuring: bool,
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
            measuring: false,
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
    /// folding controls. "Settings…" opens the settings window; a tray menu
    /// closes after every click on Plasma, so the settings are not in it.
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
        menu.push(item("Settings…", MenuAction::OpenSettingsWindow));
        // Measuring can be stopped here too, without the window.
        if self.view.measuring {
            menu.push(item("Stop measuring fans", MenuAction::StopMeasuringFans));
        }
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
                "Settings…",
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
                "Settings…",
                "About",
                "---",
                "Close tray only"
            ]
        );
    }

    #[test]
    fn settings_open_the_window_and_measuring_can_be_stopped_from_the_menu() {
        let (sender, receiver) = mpsc::channel();
        let mut tray = FahTray::new(sender);
        tray.view.status = Status::Folding;
        // No settings in the menu itself: one item opens the window.
        let lines = {
            let mut lines = Vec::new();
            tree(&tray.menu(), 0, &mut lines);
            lines
        };
        assert!(!lines.iter().any(|line| line.contains("Auto-pause")));
        assert!(!lines.iter().any(|line| line.contains("Stop measuring")));
        let menu = tray.menu();
        let MenuItem::Standard(settings) = &menu[7] else {
            panic!("expected Settings…")
        };
        assert_eq!(settings.label, "Settings…");
        (settings.activate)(&mut tray);
        assert!(matches!(
            receiver.try_recv(),
            Ok(Event::Menu(MenuAction::OpenSettingsWindow))
        ));

        // While the fan speeds are measured: "Stop measuring fans".
        tray.view.measuring = true;
        let menu = tray.menu();
        assert_eq!(
            labels(&menu)[6..10],
            [
                "Schedule: off >",
                "Settings…",
                "Stop measuring fans",
                "About"
            ]
        );
        let MenuItem::Standard(stop) = &menu[8] else {
            panic!("expected Stop measuring fans")
        };
        (stop.activate)(&mut tray);
        assert!(matches!(
            receiver.try_recv(),
            Ok(Event::Menu(MenuAction::StopMeasuringFans))
        ));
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
