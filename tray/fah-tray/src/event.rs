//! The messages that flow into the main loop.
//!
//! Every other part of the program runs on its own thread: the WebSocket
//! connection (client.rs), the GPU monitor (gpu.rs), the tray menu (tray.rs)
//! and short-lived threads that run `systemctl`. None of them changes the
//! program's state directly. Instead each one sends an `Event` down a channel,
//! and the main loop (app.rs) handles the events one at a time. That way only
//! one thread ever touches the state, so no locks are needed.

use crate::gpu::GpuProcess;
use crate::settings::{BootStart, Change, Number};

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
