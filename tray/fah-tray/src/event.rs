//! The messages that flow into the main loop.
//!
//! Every other part of the program runs on its own thread: the WebSocket
//! connection (client.rs), the GPU monitor (gpu.rs), the tray menu (tray.rs),
//! the settings window (settings_window.rs) and short-lived threads that run
//! `systemctl`. None of them changes the
//! program's state directly. Instead each one sends an `Event` down a channel,
//! and the main loop (app.rs) handles the events one at a time. That way only
//! one thread ever touches the state, so no locks are needed.

use crate::editor::Target;
use crate::gpu::GpuProcess;
use crate::runner::{LoggedOut, Switched};
use crate::schedule::{IfMissed, Schedule};
use crate::scheduler::Act;
use crate::settings::{BootStart, Change};
use crate::settings_window::WindowEvent;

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
    /// (desktop::ask_missed); `None` if it was closed without one. `act`:
    /// what its "Apply" button said.
    MissedAnswer {
        at: i64,
        act: Act,
        choice: Option<IfMissed>,
    },
    /// Whether schedules run when logged out, as systemd answered
    /// (runner.rs).
    LoggedOut(LoggedOut),
    /// Turning that on or off has finished (runner::switch_logged_out).
    LoggedOutSwitched(Switched),
    /// What the fan thread reports (fans/worker.rs).
    Fans(crate::fans::worker::FanReport),
    /// What the settings window said (settings_window.rs); `id` is the
    /// window's number.
    SettingsWindow { id: u64, what: WindowEvent },
}

impl Event {
    /// What kind of event it is, without what it says: for the debug log.
    pub fn name(&self) -> &'static str {
        match self {
            Event::ClientConnected => "ClientConnected",
            Event::ClientMessage(_) => "ClientMessage",
            Event::ClientDisconnected => "ClientDisconnected",
            Event::Gpu(_) => "Gpu",
            Event::BootStart(_) => "BootStart",
            Event::Tick => "Tick",
            Event::Menu(_) => "Menu",
            Event::ServiceDone { .. } => "ServiceDone",
            Event::EditorDone { .. } => "EditorDone",
            Event::MissedAnswer { .. } => "MissedAnswer",
            Event::LoggedOut(_) => "LoggedOut",
            Event::LoggedOutSwitched(_) => "LoggedOutSwitched",
            Event::Fans(_) => "Fans",
            Event::SettingsWindow { .. } => "SettingsWindow",
        }
    }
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
    /// "Settings…": opens the settings window, or brings it to the front.
    OpenSettingsWindow,
    // --- From the settings window (settings_window.rs) ---
    /// Change a setting now.
    Change(Change),
    OpenSettingsFile,
    OpenDebugLog,
    /// "Delete debug log…", after the window asked first.
    DeleteDebugLog,
    /// "Measure now…" (after the window's warning), or the answer to the
    /// tray's own question about measuring.
    MeasureFans,
    /// "Stop measuring" in the window, or "Stop measuring fans" in the menu.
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
