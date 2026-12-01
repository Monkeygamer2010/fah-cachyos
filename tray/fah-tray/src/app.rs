//! The main loop's state and rules: what to do with each `Event`, and what
//! the tray should show.

use std::sync::mpsc::Sender;
use std::time::Instant;

use crate::autopause::{AutoPause, Decision, Settings};
use crate::client::{Command, FoldState};
use crate::config::Config;
use crate::desktop;
use crate::event::{Event, MenuAction, ServiceAction};
use crate::gpu::GpuProcess;
use crate::state::{ClientState, Status, Summary};
use crate::tray::View;

/// Used when the client has not told us its web control address.
const DEFAULT_WEB_URL: &str = "https://v8-5.foldingathome.org/";

/// Whether the main loop should keep going.
#[derive(Debug, PartialEq, Eq)]
pub enum Flow {
    Continue,
    Quit,
}

/// A group that auto-pause paused, remembered so it can be resumed.
#[derive(Debug, Clone)]
struct PausedGroup {
    name: String,
    /// It was set to "finish". Pausing clears that flag in the client
    /// (Config::setPaused), so we set it again when resuming.
    finishing: bool,
}

/// Everything the main loop knows.
pub struct App {
    config: Config,
    connected: bool,
    state: ClientState,
    /// `None` when auto-pause is turned off in the config.
    auto_pause: Option<AutoPause>,
    /// The last reason the GPU could not be read, if any.
    gpu_problem: Option<String>,
    paused_groups: Vec<PausedGroup>,
    /// Commands for the WebSocket thread.
    commands: Sender<Command>,
    /// Handed to the systemctl threads so they can report back.
    events: Sender<Event>,
    /// Shows a notification. A plain function stored in a field, so tests
    /// can swap in one that does nothing.
    notify: fn(&str, &str, &str),
}

impl App {
    /// Sets up the main loop's state from the config.
    pub fn new(config: Config, commands: Sender<Command>, events: Sender<Event>) -> App {
        let auto_pause = if config.auto_pause {
            Some(AutoPause::new(Settings::from_config(&config)))
        } else {
            None
        };
        App {
            config,
            connected: false,
            state: ClientState::new(),
            auto_pause,
            gpu_problem: None,
            paused_groups: Vec::new(),
            commands,
            events,
            notify: desktop::notify,
        }
    }

    /// Handles one event. Returns `Flow::Quit` when the tray should exit.
    pub fn handle(&mut self, event: Event) -> Flow {
        match event {
            Event::ClientConnected | Event::ClientDisconnected => {
                self.connected = matches!(event, Event::ClientConnected);
                // Start over; a new connection begins with the full state.
                self.state = ClientState::new();
            }
            Event::ClientMessage(message) => self.state.apply(message),
            Event::Gpu(reading) => self.on_gpu(reading),
            Event::Menu(action) => return self.on_menu(action),
            Event::ServiceDone { action, success } => return self.on_service_done(action, success),
        }
        Flow::Continue
    }

    /// The client's summary, or `None` if it is not connected (yet).
    fn summary(&self) -> Option<Summary> {
        if self.connected {
            self.state.summary()
        } else {
            None
        }
    }

    /// A new GPU reading: let auto-pause decide, then act on its decision.
    fn on_gpu(&mut self, reading: Result<Vec<GpuProcess>, String>) {
        let processes = match reading {
            Ok(list) => {
                self.gpu_problem = None;
                list
            }
            Err(problem) => {
                // Print each new problem once, not every 2 seconds.
                if self.gpu_problem.as_ref() != Some(&problem) {
                    eprintln!("fah-tray: auto-pause cannot read the GPU: {problem}");
                }
                self.gpu_problem = Some(problem);
                Vec::new()
            }
        };

        let summary = self.summary();
        let client_paused = summary.as_ref().map(|s| s.all_paused());
        let decision = match self.auto_pause.as_mut() {
            Some(auto_pause) => auto_pause.update(&processes, client_paused, Instant::now()),
            None => return,
        };

        match (decision, summary) {
            (Decision::Pause(programs), Some(summary)) => self.pause_for(&programs, &summary),
            (Decision::Resume, _) => self.resume(),
            _ => {}
        }
    }

    /// Pauses every group that is folding, because `programs` need the GPU.
    fn pause_for(&mut self, programs: &[String], summary: &Summary) {
        self.paused_groups = summary
            .groups
            .iter()
            .filter(|group| !group.paused)
            .map(|group| PausedGroup {
                name: group.name.clone(),
                finishing: group.finishing,
            })
            .collect();
        for group in self.paused_groups.clone() {
            self.send(FoldState::Pause, Some(group.name));
        }
        let body = format!(
            "{} is using the GPU. Folding continues {} seconds after it stops.",
            programs.join(", "),
            self.config.resume_delay_seconds
        );
        (self.notify)("Folding paused", &body, "fah-tray-paused");
    }

    /// Folds again in exactly the groups auto-pause paused.
    fn resume(&mut self) {
        // `take` moves the list out and leaves an empty one behind.
        let groups = std::mem::take(&mut self.paused_groups);
        for group in &groups {
            self.send(FoldState::Fold, Some(group.name.clone()));
        }
        for group in groups.iter().filter(|group| group.finishing) {
            self.send(FoldState::Finish, Some(group.name.clone()));
        }
        (self.notify)(
            "Folding resumed",
            "The GPU is free again.",
            "fah-tray-folding",
        );
    }

    /// A tray menu item was clicked.
    fn on_menu(&mut self, action: MenuAction) -> Flow {
        match action {
            MenuAction::WebControl => desktop::open_url(&self.web_url()),
            MenuAction::Fold => {
                // Auto-pause notices on its own that folding resumed.
                self.paused_groups.clear();
                self.send(FoldState::Fold, None);
            }
            MenuAction::Pause => {
                // From now on this pause belongs to the user.
                if let Some(auto_pause) = self.auto_pause.as_mut() {
                    auto_pause.user_paused();
                }
                self.paused_groups.clear();
                self.send(FoldState::Pause, None);
            }
            MenuAction::Finish => {
                // "finish" alone does not unpause, so a paused client would
                // not finish anything. Fold first in that case.
                if self.summary().is_some_and(|s| s.all_paused()) {
                    self.send(FoldState::Fold, None);
                }
                self.send(FoldState::Finish, None);
            }
            MenuAction::About => (self.notify)(
                "About Folding@home tray",
                &self.about_text(),
                "fah-tray-folding",
            ),
            MenuAction::StartFolding => {
                desktop::systemctl(ServiceAction::Start, self.events.clone())
            }
            MenuAction::QuitAndStop => desktop::systemctl(ServiceAction::Stop, self.events.clone()),
            MenuAction::CloseTray => return Flow::Quit,
        }
        Flow::Continue
    }

    /// systemctl finished. A successful stop ends the tray; failures (often
    /// a cancelled password dialog) are reported.
    fn on_service_done(&mut self, action: ServiceAction, success: bool) -> Flow {
        match (action, success) {
            (ServiceAction::Stop, true) => return Flow::Quit,
            (ServiceAction::Stop, false) => (self.notify)(
                "Folding@home is still running",
                "Stopping it failed or was cancelled.",
                "fah-tray-error",
            ),
            (ServiceAction::Start, false) => (self.notify)(
                "Folding@home did not start",
                "Starting it failed or was cancelled.",
                "fah-tray-error",
            ),
            // The WebSocket thread connects by itself once the client is up.
            (ServiceAction::Start, true) => {}
        }
        Flow::Continue
    }

    /// Sends a state command to the client.
    fn send(&self, state: FoldState, group: Option<String>) {
        // Fails only if the WebSocket thread has died; nothing to do then.
        let _ = self.commands.send(Command { state, group });
    }

    /// The web control address the client reports, or the default.
    fn web_url(&self) -> String {
        match self.summary() {
            Some(summary) if !summary.web_url.is_empty() => summary.web_url,
            _ => DEFAULT_WEB_URL.to_string(),
        }
    }

    /// Text for the About notification.
    fn about_text(&self) -> String {
        let client = match self.summary() {
            Some(summary) => format!("Folding@home client {}", summary.version),
            None => "Folding@home client: not running".to_string(),
        };
        // env! reads the version from Cargo.toml when the program is built.
        format!(
            "fah-tray {}\n{client}\n\nFolding@home uses spare computing power to help scientists \
             study diseases.\nhttps://foldingathome.org/",
            env!("CARGO_PKG_VERSION")
        )
    }

    /// What the tray should show right now.
    pub fn view(&self) -> View {
        let Some(summary) = self.summary() else {
            return View {
                status: Status::NotRunning,
                lines: vec!["The client is not running".to_string()],
            };
        };

        let mut lines = Vec::new();
        let finishing = summary.groups.iter().any(|group| group.finishing);
        lines.push(match summary.status {
            Status::Folding if finishing => "Folding (finishing current work)".to_string(),
            Status::Folding => "Folding".to_string(),
            Status::Error if summary.reason.is_empty() => {
                "Error: a folding process has failed".to_string()
            }
            Status::Error => format!("Error: {}", summary.reason),
            Status::Paused | Status::NotRunning => summary.reason.clone(),
        });

        let culprits = match &self.auto_pause {
            Some(auto_pause) => auto_pause.culprits(),
            None => &[],
        };
        if !culprits.is_empty() {
            lines.push(format!(
                "Auto-paused: {} is using the GPU",
                culprits.join(", ")
            ));
        }
        for unit in &summary.units {
            lines.push(format!("{} work unit: {:.1}%", unit.kind, unit.percent));
        }
        if summary.ppd > 0 {
            lines.push(format!("Points per day: {}", with_commas(summary.ppd)));
        }
        if let Some(problem) = &self.gpu_problem {
            lines.push(format!("Auto-pause off: {problem}"));
        }

        View {
            status: summary.status,
            lines,
        }
    }
}

/// 1234567 -> "1,234,567".
fn with_commas(number: u64) -> String {
    let digits = number.to_string();
    let mut result = String::new();
    for (i, digit) in digits.chars().enumerate() {
        // A comma goes before every digit that has a multiple of 3 digits
        // after it (but not before the first one).
        if i > 0 && (digits.len() - i).is_multiple_of(3) {
            result.push(',');
        }
        result.push(digit);
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc::{self, Receiver};

    const RECORDING: &str = include_str!("testdata/fah-client-8.5.6.json");

    /// A notification function that shows nothing.
    fn no_notification(_title: &str, _body: &str, _icon: &str) {}

    /// An App connected to a client in the state the recording reaches after
    /// `steps` steps, with auto-pause acting on the first reading (sustain
    /// 0 s) and resuming on the first free reading (delay 0 s).
    fn app_after(steps: usize) -> (App, Receiver<Command>) {
        let config = Config {
            sustain_seconds: 0,
            resume_delay_seconds: 0,
            ..Config::default()
        };
        let (commands, command_receiver) = mpsc::channel();
        let (events, _event_receiver) = mpsc::channel();
        let mut app = App::new(config, commands, events);
        app.notify = no_notification;

        let recording: serde_json::Value = serde_json::from_str(RECORDING).unwrap();
        app.handle(Event::ClientConnected);
        app.handle(Event::ClientMessage(recording["initial"].clone()));
        for step in recording["steps"].as_array().unwrap().iter().take(steps) {
            for message in step["received"].as_array().unwrap() {
                app.handle(Event::ClientMessage(message.clone()));
            }
        }
        (app, command_receiver)
    }

    /// A GPU reading event.
    fn gpu(list: &[(&str, u32)]) -> Event {
        Event::Gpu(Ok(list
            .iter()
            .map(|(name, percent)| GpuProcess {
                name: name.to_string(),
                percent: *percent,
            })
            .collect()))
    }

    /// Everything sent to the WebSocket thread so far.
    fn sent(receiver: &Receiver<Command>) -> Vec<Command> {
        receiver.try_iter().collect()
    }

    /// Feeds the client's reaction to a pause or fold of the default group.
    fn client_reports_paused(app: &mut App, paused: bool) {
        app.handle(Event::ClientMessage(serde_json::json!([
            "groups", "", "config", "paused", paused
        ])));
    }

    #[test]
    fn auto_pause_and_resume_the_default_group() {
        let (mut app, commands) = app_after(1); // folding
        app.handle(gpu(&[("steam", 50)]));
        assert_eq!(
            sent(&commands),
            vec![Command {
                state: FoldState::Pause,
                group: Some(String::new())
            }]
        );

        client_reports_paused(&mut app, true);
        app.handle(gpu(&[("steam", 50)]));
        assert!(
            app.view()
                .lines
                .contains(&"Auto-paused: steam is using the GPU".to_string())
        );

        app.handle(gpu(&[])); // GPU free; with a 0 s delay this resumes at once
        app.handle(gpu(&[])); // nothing more to do
        assert_eq!(
            sent(&commands),
            vec![Command {
                state: FoldState::Fold,
                group: Some(String::new())
            }]
        );
        assert!(
            !app.view()
                .lines
                .iter()
                .any(|line| line.starts_with("Auto-paused"))
        );
    }

    #[test]
    fn resuming_restores_finish() {
        let (mut app, commands) = app_after(1);
        app.handle(Event::ClientMessage(serde_json::json!([
            "groups", "", "config", "finish", true
        ])));
        app.handle(gpu(&[("steam", 50)]));
        client_reports_paused(&mut app, true);
        app.handle(gpu(&[]));
        app.handle(gpu(&[]));
        let states: Vec<FoldState> = sent(&commands).iter().map(|c| c.state).collect();
        assert_eq!(
            states,
            vec![FoldState::Pause, FoldState::Fold, FoldState::Finish]
        );
    }

    #[test]
    fn a_paused_client_is_left_alone() {
        let (mut app, commands) = app_after(2); // the user paused
        for _ in 0..5 {
            app.handle(gpu(&[("steam", 50)]));
        }
        app.handle(gpu(&[]));
        app.handle(gpu(&[]));
        assert!(sent(&commands).is_empty());
    }

    #[test]
    fn finish_on_a_paused_client_folds_first() {
        let (mut app, commands) = app_after(2);
        app.handle(Event::Menu(MenuAction::Finish));
        let states: Vec<FoldState> = sent(&commands).iter().map(|c| c.state).collect();
        assert_eq!(states, vec![FoldState::Fold, FoldState::Finish]);
    }

    #[test]
    fn tooltip_lines() {
        let (mut app, _commands) = app_after(1);
        app.handle(Event::ClientMessage(serde_json::json!([
            "units",
            0,
            "wu_progress",
            0.4237
        ])));
        let view = app.view();
        assert_eq!(view.status, Status::Folding);
        assert_eq!(
            view.lines,
            vec!["Folding", "CPU work unit: 42.4%", "Points per day: 19,935"]
        );

        app.handle(Event::ClientDisconnected);
        assert_eq!(app.view().status, Status::NotRunning);
    }

    #[test]
    fn gpu_problems_are_shown() {
        let (mut app, _commands) = app_after(2);
        app.handle(Event::Gpu(Err("no NVIDIA GPU found".to_string())));
        assert!(
            app.view()
                .lines
                .contains(&"Auto-pause off: no NVIDIA GPU found".to_string())
        );
    }

    #[test]
    fn quitting() {
        let (mut app, _commands) = app_after(1);
        assert_eq!(app.handle(Event::Menu(MenuAction::CloseTray)), Flow::Quit);
        assert_eq!(
            app.handle(Event::ServiceDone {
                action: ServiceAction::Stop,
                success: false
            }),
            Flow::Continue
        );
        assert_eq!(
            app.handle(Event::ServiceDone {
                action: ServiceAction::Stop,
                success: true
            }),
            Flow::Quit
        );
    }

    #[test]
    fn commas() {
        assert_eq!(with_commas(0), "0");
        assert_eq!(with_commas(999), "999");
        assert_eq!(with_commas(19935), "19,935");
        assert_eq!(with_commas(2_500_000), "2,500,000");
    }
}
