//! The messages that flow into the main loop.
//!
//! Every other part of the program runs on its own thread: the WebSocket
//! connection (client.rs), the GPU monitor (gpu.rs), the tray menu (tray.rs)
//! and short-lived threads that run `systemctl`. None of them changes the
//! program's state directly. Instead each one sends an `Event` down a channel,
//! and the main loop (app.rs) handles the events one at a time. That way only
//! one thread ever touches the state, so no locks are needed.

use crate::editor::Target;
use crate::gpu::GpuProcess;
use crate::runner::{LoggedOut, Switched};
use crate::schedule::{IfMissed, Schedule};
use crate::settings::{BootStart, Change, FanCommand, Number};

/// Something that happened, sent to the main loop.
#[derive(Debug)]
pub enum Event {
    /// The WebSocket connection to fah-client is open.
    ClientConnected,
    /// One message from fah-client, already parsed from JSON.
    ClientMessage(serde_json::Value),
    /// Not connected: the connection ended (client stopped or restarted),
    /// or another attempt to connect failed (about once a second).
    ClientDisconnected,
    /// A fresh reading from the GPU monitor, or why it could not be read.
    Gpu(Result<Vec<GpuProcess>, String>),
    /// Whether the client starts at boot, as systemctl answered (desktop.rs).
    BootStart(BootStart),
    /// Sent by the main loop itself when nothing else happened for a
    /// second, so that time-based checks (asking the client again to fold,
    /// the countdown in the tooltip) run even when all is quiet.
    Tick,
    /// The user clicked a tray menu item.
    Menu(MenuAction),
    /// A `systemctl start/stop fah-client` we ran has finished.
    ServiceDone {
        action: ServiceAction,
        success: bool,
    },
    /// The schedule editor closed (editor.rs): the schedule saved in it
    /// (`Ok(None)` if cancelled) and the list of causes it offered.
    EditorDone {
        target: Target,
        result: Result<Option<Schedule>, String>,
        causes: Vec<String>,
    },
    /// The answer to the question about the missed change at `at`
    /// (desktop::ask_missed); `None` if it was closed without one.
    MissedAnswer { at: i64, choice: Option<IfMissed> },
    /// Whether schedules run when logged out, as systemd answered
    /// (runner.rs).
    LoggedOut(LoggedOut),
    /// Turning that on or off has finished (runner::switch_logged_out).
    LoggedOutSwitched(Switched),
    /// What the fan thread reports (fans/worker.rs).
    Fans(crate::fans::worker::FanReport),
}

/// The tray menu items. `Clone` lets every menu item keep its own copy.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MenuAction {
    WebControl,
    Fold,
    Pause,
    Finish,
    About,
    StartFolding,
    QuitAndStop,
    CloseTray,
    /// Change a setting now (a menu choice, or the answer from a dialog).
    Change(Change),
    /// Ask for an exact value in a dialog ("Custom…").
    AskNumber(Number),
    /// Ask for the name of a program to ignore ("Add by name…").
    AskProgramName,
    /// Ask whether to reset every setting ("Reset to defaults…").
    AskReset,
    OpenSettingsFile,
    OpenDebugLog,
    // --- Fans (Settings) ---
    /// Ask for a speed in RPM ("Custom speed…").
    AskFanRpm,
    /// Ask for a level in percent, where RPM cannot be read.
    AskFanPercent,
    /// Ask for one of the custom commands.
    AskFanCommand(FanCommand),
    /// Ask for CoolerControl's access token.
    AskCoolerControlToken,
    /// "Measure fan speeds…": warns first, then sends `MeasureFans`.
    AskMeasureFans,
    MeasureFans,
    StopMeasuringFans,
    // --- The Schedule submenu ---
    /// All schedules on or off.
    SchedulesOn(bool),
    /// One schedule on or off. Each schedule is named by its place in the
    /// list and its name, so a click in a menu built before the list
    /// changed does nothing.
    ScheduleOn {
        index: usize,
        name: String,
        on: bool,
    },
    EditSchedule {
        index: usize,
        name: String,
    },
    /// Asks first, then sends `DeleteSchedule`.
    AskDeleteSchedule {
        index: usize,
        name: String,
    },
    DeleteSchedule {
        index: usize,
        name: String,
    },
    AddSchedule,
    AddPreset(Preset),
    FoldUntil,
    IfMissed(IfMissed),
    OpenScheduleFile,
    /// The schedule file has a mistake: asks first, then sends
    /// `ResetSchedules`, which replaces it with an empty one.
    AskResetSchedules,
    ResetSchedules,
    /// "Run schedules when logged out" on or off.
    RunWhenLoggedOut(bool),
}

/// The ready-made schedules in the Schedule menu.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Preset {
    /// Every day, 6 AM to 11 PM, then Finish.
    EveryDay,
    /// Weekdays only, 6 AM to 11 PM, then Finish.
    Weekdays,
}

/// What we asked systemd to do with the fah-client service.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ServiceAction {
    Start,
    Stop,
}

impl ServiceAction {
    /// The word systemctl expects: `systemctl start ...` or `systemctl stop ...`.
    pub fn as_str(self) -> &'static str {
        match self {
            ServiceAction::Start => "start",
            ServiceAction::Stop => "stop",
        }
    }
}
