//! The main loop's state and rules: what to do with each `Event`, and what
//! the tray should show.

use std::path::PathBuf;
use std::sync::mpsc::{self, Sender};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use crate::autopause::{self, AutoPause, Decision, Holding, Settings, should_read_gpu};
use crate::client::{Command, FoldState};
use crate::config::{self, Config, Paths};
use crate::debuglog::DebugLog;
use crate::desktop::{self, Dialog};
use crate::event::{Event, MenuAction, ServiceAction};
use crate::gpu::{self, GpuProcess};
use crate::pause_file::{self, SavedGroup, SavedPause, SavedUnit};
use crate::settings::{BootStart, Change, Switch};
use crate::state::{ClientState, Status, Summary};
use crate::tray::{SettingsView, View};

/// Used when the client has not told us its web control address.
const DEFAULT_WEB_URL: &str = "https://v8-5.foldingathome.org/";

/// Left by the battery check while it has stopped the client because the
/// laptop is on battery (tray/extras/fah_tray_battery.py, installed with
/// the tray).
const BATTERY_MARKER: &str = "/run/fah-tray/stopped-on-battery";

/// After asking the client to fold again, wait this long for it to show
/// folding before asking again...
const RESUME_RETRY: Duration = Duration::from_secs(10);
/// ...and ask at most this many times in all.
const RESUME_ATTEMPTS: u32 = 3;

/// How long a note such as "Auto-pause turned off" stays in the tooltip.
const NOTE_TIME: Duration = Duration::from_secs(60);

/// How often to ask systemd again whether the client starts at boot, in
/// case it was changed elsewhere (e.g. `systemctl disable` in a terminal).
const BOOT_CHECK_INTERVAL: Duration = Duration::from_secs(60);

/// The GPU monitor thread (gpu.rs), as the main loop sees it.
pub enum GpuMonitor {
    /// There is no NVIDIA GPU, so auto-pause cannot work.
    NoNvidiaGpu,
    /// There is one, but auto-pause has been off so far: no thread yet.
    NotStarted,
    /// Running; this switches its readings on and off.
    Running(Sender<bool>),
}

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
    /// The client has shown this group paused. If it folds after that,
    /// someone else made it fold, and the group is no longer ours.
    seen_paused: bool,
}

/// Our Fold commands, until the client shows every group folding.
struct Resuming {
    /// The groups that still show paused.
    groups: Vec<PausedGroup>,
    /// When we last sent Fold, and how many times so far.
    sent_at: Instant,
    attempts: u32,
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
    /// What is wrong with the config file, if anything (config::load).
    config_problem: Option<String>,
    /// The GPU monitor thread, started once auto-pause is on.
    gpu: GpuMonitor,
    /// The last GPU reading, for "Add a program using the GPU now".
    last_reading: Vec<GpuProcess>,
    /// What we last told the GPU monitor.
    reading_gpu: bool,
    /// See BATTERY_MARKER; a field so tests can use another file.
    battery_marker: PathBuf,
    /// The groups auto-pause paused and has not resumed yet.
    paused_groups: Vec<PausedGroup>,
    /// When that pause was made, in seconds since 1970 (for the file).
    paused_at: u64,
    /// Set while we wait for the client to follow our Fold.
    resuming: Option<Resuming>,
    /// The client did not follow our Fold; the tooltip says so.
    resume_failed: bool,
    /// Where we remember our pause between runs (see pause_file.rs), or
    /// `None` for nowhere.
    pause_file: Option<PathBuf>,
    /// What that file holds now, as we wrote it.
    saved_pause: Option<SavedPause>,
    /// The file is read once, when the client's state first arrives.
    pause_file_checked: bool,
    /// The time of the event being handled (the tooltip's countdown uses
    /// it). Tests set it through `handle_at`.
    now: Instant,
    /// Off unless the config says `debug = true`.
    log: DebugLog,
    /// Where the tray keeps its files.
    paths: Paths,
    /// The tray starts at login (desktop::autostart_enabled).
    autostart: bool,
    /// The client starts at boot, as systemd last said.
    boot_start: BootStart,
    /// When we last asked systemd about that.
    boot_checked_at: Option<Instant>,
    /// A short note for the tooltip and when it was made, e.g. "Auto-pause
    /// turned off: folding again". Shown for NOTE_TIME.
    note: Option<(String, Instant)>,
    /// Commands for the WebSocket thread.
    commands: Sender<Command>,
    /// Handed to the systemctl threads so they can report back.
    events: Sender<Event>,
    /// Shows a notification. A plain function stored in a field, so tests
    /// can swap in one that does nothing.
    notify: fn(&str, &str, &str),
    /// Asks something in a dialog window (desktop::ask); swapped in tests
    /// like `notify`.
    ask: fn(Dialog, Sender<Event>),
    /// Asks systemd whether the client starts at boot, and changes it
    /// (desktop.rs); swapped in tests too.
    read_boot: fn(Sender<Event>),
    change_boot: fn(bool, Sender<Event>),
}

impl App {
    /// Sets up the main loop's state from the config. `gpu` says whether
    /// there is an NVIDIA GPU to watch (see main.rs), and `paths` where the
    /// tray keeps its files.
    pub fn new(
        config: Config,
        commands: Sender<Command>,
        events: Sender<Event>,
        gpu: GpuMonitor,
        paths: Paths,
    ) -> App {
        let auto_pause = if config.auto_pause {
            Some(AutoPause::new(Settings::from_config(&config)))
        } else {
            None
        };
        // Auto-pause is on but there is nothing to watch: say so once, in
        // the tooltip, and never look again.
        let gpu_problem = no_gpu_problem(&config, &gpu);
        let log = DebugLog::new(paths.state_dir.clone(), config.debug);
        log.write(&format!(
            "fah-tray {} started; auto-pause: {}",
            env!("CARGO_PKG_VERSION"),
            match (&auto_pause, &gpu_problem) {
                (None, _) => "off".to_string(),
                (Some(_), Some(problem)) => format!("off, {problem}"),
                (Some(_), None) => format!(
                    "above {}% for {} s pauses, resumes {} s after the GPU is free",
                    config.gpu_threshold_percent,
                    config.sustain_seconds,
                    config.resume_delay_seconds
                ),
            }
        ));
        let autostart = paths
            .autostart_file
            .as_deref()
            .is_some_and(desktop::autostart_enabled);
        let mut app = App {
            config,
            connected: false,
            state: ClientState::new(),
            auto_pause,
            gpu_problem,
            config_problem: None,
            gpu,
            last_reading: Vec::new(),
            reading_gpu: false,
            battery_marker: PathBuf::from(BATTERY_MARKER),
            paused_groups: Vec::new(),
            paused_at: 0,
            resuming: None,
            resume_failed: false,
            pause_file: paths.state_dir.as_ref().map(|dir| dir.join("pause.json")),
            saved_pause: None,
            pause_file_checked: false,
            now: Instant::now(),
            log,
            paths,
            autostart,
            boot_start: BootStart::Unknown,
            boot_checked_at: None,
            note: None,
            commands,
            events,
            notify: desktop::notify,
            ask: desktop::ask,
            read_boot: desktop::read_boot_start,
            change_boot: desktop::change_boot_start,
        };
        if app.config.auto_pause {
            app.start_gpu_monitor();
        }
        app
    }

    /// Starts the GPU monitor thread, if there is an NVIDIA GPU and it is
    /// not running yet. It stays idle until readings are switched on.
    fn start_gpu_monitor(&mut self) {
        if let GpuMonitor::NotStarted = self.gpu {
            let (control, control_receiver) = mpsc::channel::<bool>();
            let events = self.events.clone();
            thread::spawn(move || gpu::monitor(events, control_receiver));
            self.gpu = GpuMonitor::Running(control);
            self.log.write("GPU monitor started");
        }
    }

    /// Shows `problem` (from config::load) in the tooltip.
    pub fn set_config_problem(&mut self, problem: Option<String>) {
        if let Some(problem) = &problem {
            self.log
                .write(&format!("the config file was not used: {problem}"));
        }
        self.config_problem = problem;
    }

    /// Handles one event. Returns `Flow::Quit` when the tray should exit.
    pub fn handle(&mut self, event: Event) -> Flow {
        self.handle_at(event, Instant::now())
    }

    /// `handle` with the time passed in, so tests can pretend time passes.
    pub fn handle_at(&mut self, event: Event, now: Instant) -> Flow {
        self.now = now;
        let flow = match event {
            Event::ClientConnected | Event::ClientDisconnected => {
                let connected = matches!(event, Event::ClientConnected);
                // A failed attempt to connect comes every second: log changes only.
                if connected != self.connected {
                    self.log.write(if connected {
                        "connected to the client"
                    } else {
                        "the client went away"
                    });
                }
                self.connected = connected;
                // Start over; a new connection begins with the full state.
                self.state = ClientState::new();
                self.after_client_change();
                Flow::Continue
            }
            Event::ClientMessage(message) => {
                self.state.apply(message);
                self.after_client_change();
                Flow::Continue
            }
            Event::Gpu(reading) => {
                self.on_gpu(reading);
                Flow::Continue
            }
            // Only here so that the checks below run at least once a second.
            Event::Tick => Flow::Continue,
            Event::BootStart(state) => {
                if state != self.boot_start {
                    self.log.write(&format!("start folding at boot: {state:?}"));
                }
                self.boot_start = state;
                Flow::Continue
            }
            Event::Menu(action) => self.on_menu(action),
            Event::ServiceDone { action, success } => self.on_service_done(action, success),
        };
        // After every event, whatever it was:
        self.check_resume();
        self.let_go_if_auto_pause_did();
        self.update_pause_file();
        self.switch_gpu_readings();
        self.write_auto_pause_notes();
        self.check_boot_start_now_and_then();
        flow
    }

    /// Asks systemd whether the client starts at boot: at start-up, then
    /// every BOOT_CHECK_INTERVAL. The answer comes back as an event.
    fn check_boot_start_now_and_then(&mut self) {
        let due = match self.boot_checked_at {
            None => true,
            Some(at) => self.now.duration_since(at) >= BOOT_CHECK_INTERVAL,
        };
        if due {
            self.boot_checked_at = Some(self.now);
            (self.read_boot)(self.events.clone());
        }
    }

    /// Copies what auto-pause noted down into the debug log.
    fn write_auto_pause_notes(&mut self) {
        if let Some(auto_pause) = self.auto_pause.as_mut() {
            for note in auto_pause.take_notes() {
                self.log.write(&note);
            }
        }
    }

    /// The client's state changed, or the connection did. Lets auto-pause
    /// see every change of the paused state, also between GPU readings (for
    /// example the user folding).
    fn after_client_change(&mut self) {
        let Some(summary) = self.summary() else {
            return; // not connected: nothing to compare
        };
        if !self.pause_file_checked {
            self.pause_file_checked = true;
            self.adopt_saved_pause(&summary);
        }
        self.follow_our_groups(&summary);
        if !summary.all_paused() {
            self.resume_failed = false;
        }
        let paused = self.client_paused(&summary);
        if let Some(auto_pause) = self.auto_pause.as_mut() {
            auto_pause.client_changed(Some(paused));
        }
        self.write_auto_pause_notes();
    }

    /// What auto-pause should take as "the client is paused". While we hold
    /// a pause: are all the groups we paused still paused? Otherwise: is
    /// every group paused? With several groups this matters: if you fold
    /// one of the groups we paused, the others are still ours to resume.
    fn client_paused(&self, summary: &Summary) -> bool {
        if self.paused_groups.is_empty() {
            return summary.all_paused();
        }
        self.paused_groups.iter().all(|ours| {
            summary
                .groups
                .iter()
                .any(|group| group.name == ours.name && group.paused)
        })
    }

    /// Keeps track of the groups we paused: notes when the client shows
    /// them paused, and lets go of a group that someone folded again after
    /// that (or that was deleted).
    fn follow_our_groups(&mut self, summary: &Summary) {
        let mut let_go = Vec::new();
        self.paused_groups.retain_mut(|ours| {
            let group = summary.groups.iter().find(|group| group.name == ours.name);
            let still_ours = match group {
                None => false,
                Some(group) if group.paused => {
                    ours.seen_paused = true;
                    true
                }
                // Folding: still ours only if our pause has not arrived yet.
                Some(_) => !ours.seen_paused,
            };
            if !still_ours {
                let_go.push(group_name(&ours.name));
            }
            still_ours
        });
        if !let_go.is_empty() {
            self.log.write(&format!(
                "folding again or gone, not by us: {}; no longer ours",
                let_go.join(", ")
            ));
        }
    }

    /// Reads the pause file an earlier run of the tray left (see
    /// pause_file.rs) and takes over the groups that are still paused and
    /// whose work units have not run since. Anything else in it is out of
    /// date.
    fn adopt_saved_pause(&mut self, summary: &Summary) {
        let Some(saved) = self.pause_file.as_deref().and_then(pause_file::load) else {
            return;
        };
        self.log.write(&format!(
            "found the pause file of an earlier run (paused {} UTC, by {}, groups {})",
            crate::debuglog::utc_time(saved.paused_at),
            saved.programs.join(", "),
            names_of(saved.groups.iter().map(|group| &group.name)),
        ));
        let groups: Vec<PausedGroup> = saved
            .groups
            .iter()
            .filter(|saved_group| {
                let still_paused = summary
                    .groups
                    .iter()
                    .any(|group| group.name == saved_group.name && group.paused);
                let now = units_of(summary, &saved_group.name);
                still_paused && !ran_since(&saved_group.units, &now)
            })
            .map(|saved_group| PausedGroup {
                name: saved_group.name.clone(),
                finishing: saved_group.finishing,
                seen_paused: true,
            })
            .collect();
        // Without a GPU monitor we could never see the GPU free again.
        let can_watch = matches!(self.gpu, GpuMonitor::Running(_));
        match self.auto_pause.as_mut() {
            Some(auto_pause) if !groups.is_empty() && can_watch => {
                self.log.write(&format!(
                    "taking over its pause of {}",
                    names_of(groups.iter().map(|group| &group.name))
                ));
                auto_pause.adopt(saved.programs.clone(), self.now);
                self.paused_groups = groups;
                self.paused_at = saved.paused_at;
                self.saved_pause = Some(saved);
            }
            // Nothing left to take over (or auto-pause is off now): the
            // file is out of date. update_pause_file deletes it.
            _ => {
                self.log
                    .write("not taking it over: the groups fold, ran since, or auto-pause is off");
                self.saved_pause = Some(saved);
            }
        }
    }

    /// If auto-pause let go of its pause (someone folded, or our pause never
    /// showed up), the groups are no longer ours.
    fn let_go_if_auto_pause_did(&mut self) {
        let holding = self
            .auto_pause
            .as_ref()
            .is_some_and(|auto_pause| auto_pause.holding_pause());
        if !holding {
            self.paused_groups.clear();
        }
    }

    /// After we asked the client to fold again: checks that it did, asks
    /// again every RESUME_RETRY if not, and gives up after RESUME_ATTEMPTS.
    fn check_resume(&mut self) {
        let Some(summary) = self.summary() else {
            return; // not connected: ask again once it is back
        };
        let Some(resuming) = self.resuming.as_mut() else {
            return;
        };
        // A group that folds is done, even if someone pauses it again later.
        resuming.groups.retain(|ours| {
            summary
                .groups
                .iter()
                .any(|group| group.name == ours.name && group.paused)
        });
        if resuming.groups.is_empty() {
            self.log.write("the client folds again: resume confirmed");
            self.resuming = None;
            return;
        }
        if self.now.duration_since(resuming.sent_at) < RESUME_RETRY {
            return;
        }
        if resuming.attempts >= RESUME_ATTEMPTS {
            // Something is wrong with the client; leave it to the user.
            eprintln!("fah-tray: the client did not fold again; giving up");
            self.log.write(&format!(
                "still paused after {RESUME_ATTEMPTS} Fold commands: giving up, the user must fold"
            ));
            self.resuming = None;
            self.resume_failed = true;
            if let Some(auto_pause) = self.auto_pause.as_mut() {
                auto_pause.forget_resume();
            }
            (self.notify)(
                "Folding did not resume",
                "The client did not follow auto-pause. Choose Fold in the tray menu.",
                "fah-tray-error",
            );
            return;
        }
        resuming.attempts += 1;
        resuming.sent_at = self.now;
        let attempt = resuming.attempts;
        let groups = resuming.groups.clone();
        self.log.write(&format!(
            "still paused {} s after Fold: sending it again (try {attempt} of {RESUME_ATTEMPTS})",
            RESUME_RETRY.as_secs()
        ));
        self.send_fold(&groups);
    }

    /// Keeps the pause file in step with the pause we hold (or are
    /// resuming): writes it when that changes, deletes it when there is
    /// none. While the client is away it is left as it is.
    fn update_pause_file(&mut self) {
        let Some(path) = self.pause_file.clone() else {
            return;
        };
        let wanted = match self.summary() {
            Some(summary) => self.pause_to_save(&summary),
            None => self.saved_pause.clone(),
        };
        if wanted == self.saved_pause {
            return;
        }
        let result = match &wanted {
            Some(saved) => pause_file::save(&path, saved),
            None => pause_file::delete(&path),
        };
        match (&result, &wanted) {
            (Err(error), _) => {
                eprintln!("fah-tray: cannot update {}: {error}", path.display());
                self.log
                    .write(&format!("cannot update the pause file: {error}"));
            }
            (Ok(()), Some(_)) if self.saved_pause.is_none() => {
                self.log.write("pause file written");
            }
            (Ok(()), None) => self.log.write("pause file deleted"),
            (Ok(()), Some(_)) => {} // brought up to date: not worth a line
        }
        self.saved_pause = wanted;
    }

    /// What the pause file should hold now.
    fn pause_to_save(&self, summary: &Summary) -> Option<SavedPause> {
        let groups = match &self.resuming {
            Some(resuming) if self.paused_groups.is_empty() => &resuming.groups,
            _ => &self.paused_groups,
        };
        if groups.is_empty() {
            return None;
        }
        // While resuming, auto-pause has already forgotten the programs.
        let programs = match &self.auto_pause {
            Some(auto_pause) if auto_pause.holding_pause() => auto_pause.culprits().to_vec(),
            _ => self
                .saved_pause
                .as_ref()
                .map(|saved| saved.programs.clone())
                .unwrap_or_default(),
        };
        Some(SavedPause {
            paused_at: self.paused_at,
            programs,
            groups: groups
                .iter()
                .map(|group| SavedGroup {
                    name: group.name.clone(),
                    finishing: group.finishing,
                    units: units_of(summary, &group.name),
                })
                .collect(),
        })
    }

    /// Switches the GPU monitor on or off according to `should_read_gpu`,
    /// so NVML is only asked when the answer matters.
    fn switch_gpu_readings(&mut self) {
        let holding_pause = self
            .auto_pause
            .as_ref()
            .is_some_and(|auto_pause| auto_pause.holding_pause());
        // Never while auto-pause is off (it can be switched off in the
        // Settings menu while the monitor runs).
        let wanted =
            self.auto_pause.is_some() && should_read_gpu(self.summary().as_ref(), holding_pause);
        if wanted == self.reading_gpu {
            return;
        }
        let GpuMonitor::Running(control) = &self.gpu else {
            return;
        };
        // Fails only if the monitor thread has died; nothing to do then.
        if control.send(wanted).is_err() {
            self.log.write("the GPU monitor has stopped");
        }
        self.reading_gpu = wanted;
        self.log.write(if wanted {
            "GPU readings on"
        } else {
            "GPU readings off"
        });
        match self.auto_pause.as_mut() {
            // Readings stop: what was seen so far will be out of date.
            Some(auto_pause) if !wanted => auto_pause.forget_readings(),
            _ => {}
        }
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
                self.last_reading = list.clone();
                list
            }
            Err(problem) => {
                // Print each new problem once, not every 2 seconds.
                if self.gpu_problem.as_ref() != Some(&problem) {
                    eprintln!("fah-tray: auto-pause cannot read the GPU: {problem}");
                    self.log.write(&format!("cannot read the GPU: {problem}"));
                }
                self.gpu_problem = Some(problem);
                Vec::new()
            }
        };

        let summary = self.summary();
        let client_paused = summary.as_ref().map(|s| self.client_paused(s));
        let now = self.now;
        let decision = match self.auto_pause.as_mut() {
            Some(auto_pause) => auto_pause.update(&processes, client_paused, now),
            None => return,
        };
        self.write_auto_pause_notes();

        match (decision, summary) {
            (Decision::Pause(programs), Some(summary)) => self.pause_for(&programs, &summary),
            (Decision::Resume, _) => self.resume("The GPU is free again."),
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
                seen_paused: false,
            })
            .collect();
        for group in self.paused_groups.clone() {
            self.send(FoldState::Pause, Some(group.name));
        }
        self.log.write(&format!(
            "sent Pause to {}",
            names_of(self.paused_groups.iter().map(|group| &group.name))
        ));
        // Groups we were still resuming are still paused: ours again.
        if let Some(resuming) = self.resuming.take() {
            self.paused_groups.extend(resuming.groups);
        }
        self.paused_at = seconds_since_1970();
        self.resume_failed = false;
        let body = format!(
            "{} is using the GPU. Folding continues {} seconds after it stops.",
            programs.join(", "),
            self.config.resume_delay_seconds
        );
        self.notify_pause_or_resume("Folding paused", &body, "fah-tray-paused");
    }

    /// Shows a pause or resume notification, unless they are turned off in
    /// the settings. (Errors always show; they call `notify` directly.)
    fn notify_pause_or_resume(&self, title: &str, body: &str, icon: &str) {
        if self.config.notifications {
            (self.notify)(title, body, icon);
        }
    }

    /// Folds again in exactly the groups auto-pause paused. check_resume
    /// then makes sure the client does. `why` goes in the notification.
    fn resume(&mut self, why: &str) {
        // `take` moves the list out and leaves an empty one behind.
        let mut groups = std::mem::take(&mut self.paused_groups);
        // Folding clears "finish" too, so a group set to Finish during our
        // pause (in the web control) is set to Finish again as well.
        if let Some(summary) = self.summary() {
            for ours in &mut groups {
                let finishing = summary
                    .groups
                    .iter()
                    .any(|group| group.name == ours.name && group.finishing);
                ours.finishing |= finishing;
            }
        }
        self.send_fold(&groups);
        self.log.write(&format!(
            "sent Fold to {} (try 1 of {RESUME_ATTEMPTS})",
            names_of(groups.iter().map(|group| &group.name))
        ));
        self.resuming = Some(Resuming {
            groups,
            sent_at: self.now,
            attempts: 1,
        });
        self.notify_pause_or_resume("Folding resumed", why, "fah-tray-folding");
    }

    /// Sends Fold to each group, then Finish to those set to finish.
    fn send_fold(&self, groups: &[PausedGroup]) {
        for group in groups {
            self.send(FoldState::Fold, Some(group.name.clone()));
        }
        for group in groups.iter().filter(|group| group.finishing) {
            self.send(FoldState::Finish, Some(group.name.clone()));
        }
    }

    /// A tray menu item was clicked.
    fn on_menu(&mut self, action: MenuAction) -> Flow {
        if action != MenuAction::About && action != MenuAction::WebControl {
            self.log
                .write(&format!("you chose {action:?} in the tray menu"));
        }
        match action {
            MenuAction::WebControl => desktop::open_url(&self.web_url()),
            MenuAction::Fold => {
                // Auto-pause notices on its own that folding resumed. Our
                // pause (if any) is over: update_pause_file deletes the file.
                self.paused_groups.clear();
                self.resuming = None;
                self.resume_failed = false;
                self.send(FoldState::Fold, None);
            }
            MenuAction::Pause => {
                // From now on this pause belongs to the user.
                if let Some(auto_pause) = self.auto_pause.as_mut() {
                    auto_pause.user_paused();
                }
                self.paused_groups.clear();
                self.resuming = None;
                self.resume_failed = false;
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
            MenuAction::Change(change) => self.change_setting(change),
            MenuAction::AskNumber(number) => {
                let current = number.get(&self.config);
                (self.ask)(Dialog::Number(number, current), self.events.clone());
            }
            MenuAction::AskProgramName => (self.ask)(Dialog::ProgramName, self.events.clone()),
            MenuAction::AskReset => (self.ask)(Dialog::Reset, self.events.clone()),
            MenuAction::OpenSettingsFile => {
                if let Some(path) = &self.paths.config_file {
                    desktop::open_url(&path.display().to_string());
                }
            }
            MenuAction::OpenDebugLog => {
                if let Some(dir) = &self.paths.state_dir {
                    self.log.write("opening the debug log");
                    desktop::open_url(&dir.join("debug.log").display().to_string());
                }
            }
        }
        Flow::Continue
    }

    // --- Settings ---------------------------------------------------------

    /// A setting was changed in the Settings menu (or a dialog): use it now
    /// and save it.
    fn change_setting(&mut self, change: Change) {
        // These two are not kept in the settings file: they always work.
        match change {
            Change::Switch(Switch::Autostart, on) => return self.set_autostart(on),
            Change::Switch(Switch::BootStart, on) => {
                // systemctl asks for the password and answers later.
                let verb = if on { "enable" } else { "disable" };
                self.log
                    .write(&format!("asking systemctl to {verb} fah-client.service"));
                return (self.change_boot)(on, self.events.clone());
            }
            _ => {}
        }
        // With a broken settings file, saving would throw away what is in
        // it. Only "Reset to defaults" may replace it (the menu greys out
        // everything else, so this is just a safety net).
        if self.config_problem.is_some() && change != Change::ResetToDefaults {
            self.log
                .write("not changed: the settings file has a mistake; fix or reset it first");
            return;
        }
        let mut config = self.config.clone();
        match change {
            Change::Switch(switch, on) => switch.set(&mut config, on),
            Change::Number(number, value) => number.set(&mut config, value),
            Change::AddIgnored(name) => {
                if !config.ignore.contains(&name) {
                    config.ignore.push(name);
                }
            }
            Change::RemoveIgnored(name) => config.ignore.retain(|ignored| *ignored != name),
            Change::ResetToDefaults => {
                config = Config::default();
                self.config_problem = None;
            }
        }
        self.use_config(config);
        self.save_config();
    }

    /// Starts using `config`. Only what changed takes effect, and a pause
    /// that auto-pause holds goes on under the new settings, unless
    /// auto-pause was switched off.
    fn use_config(&mut self, config: Config) {
        // `replace` puts the new config in and hands back the old one.
        let old = std::mem::replace(&mut self.config, config);
        let new_settings = Settings::from_config(&self.config);

        if old.auto_pause && !self.config.auto_pause {
            // Off: give back a pause it holds right away, then stop.
            let holding = self
                .auto_pause
                .as_ref()
                .is_some_and(AutoPause::holding_pause);
            if holding {
                self.resume("Auto-pause was turned off.");
                self.note = Some(("Auto-pause turned off: folding again".to_string(), self.now));
            }
            self.auto_pause = None;
            self.log.write("auto-pause turned off");
        } else if !old.auto_pause && self.config.auto_pause {
            // On: start watching, starting the GPU monitor if it never ran.
            self.auto_pause = Some(AutoPause::new(new_settings.clone()));
            self.start_gpu_monitor();
            self.note = None;
            self.log.write("auto-pause turned on");
        } else if let Some(auto_pause) = self.auto_pause.as_mut()
            && Settings::from_config(&old) != new_settings
        {
            // Still on, with new numbers or ignore list.
            auto_pause.set_settings(new_settings);
        }
        self.gpu_problem = match no_gpu_problem(&self.config, &self.gpu) {
            Some(problem) => Some(problem),
            // A problem reading the GPU no longer matters once it is off.
            None if !self.config.auto_pause => None,
            None => self.gpu_problem.take(),
        };

        if old.debug != self.config.debug {
            self.log = DebugLog::new(self.paths.state_dir.clone(), self.config.debug);
            self.log.write("debug log turned on");
        }
    }

    /// Writes the settings file. A failure is shown as a notification.
    fn save_config(&mut self) {
        let Some(path) = &self.paths.config_file else {
            return;
        };
        match config::save(&self.config, path) {
            Ok(()) => self.log.write("settings saved"),
            Err(error) => {
                self.log
                    .write(&format!("cannot save the settings: {error}"));
                (self.notify)(
                    "Settings not saved",
                    &format!("{}: {error}", path.display()),
                    "fah-tray-error",
                );
            }
        }
    }

    /// Turns starting at login on or off (desktop::set_autostart).
    fn set_autostart(&mut self, on: bool) {
        let Some(path) = &self.paths.autostart_file else {
            return;
        };
        if let Err(error) = desktop::set_autostart(path, on) {
            (self.notify)(
                "Start at login not changed",
                &format!("{}: {error}", path.display()),
                "fah-tray-error",
            );
        }
        self.autostart = desktop::autostart_enabled(path);
        self.log.write(&format!(
            "start at login: {}",
            if self.autostart { "on" } else { "off" }
        ));
    }

    /// What the Settings submenu shows.
    fn settings_view(&self) -> SettingsView {
        // The programs in the last reading that auto-pause does not ignore
        // yet, busiest first, each name once.
        let mut using_gpu: Vec<(String, u32)> = Vec::new();
        for process in &self.last_reading {
            if autopause::is_ignored(&process.name, &self.config.ignore) {
                continue;
            }
            match using_gpu.iter_mut().find(|(name, _)| *name == process.name) {
                Some((_, percent)) => *percent = (*percent).max(process.percent),
                None => using_gpu.push((process.name.clone(), process.percent)),
            }
        }
        // `Reverse` sorts from the biggest percentage down.
        using_gpu.sort_by_key(|(_, percent)| std::cmp::Reverse(*percent));

        let auto_pause_unavailable = match self.gpu {
            GpuMonitor::NoNvidiaGpu => Some("no NVIDIA GPU found".to_string()),
            _ => None,
        };
        SettingsView {
            config: self.config.clone(),
            auto_pause_unavailable,
            file_problem: self.config_problem.clone(),
            using_gpu,
            autostart: self.autostart,
            boot_start: self.boot_start.clone(),
        }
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
        let mut view = self.client_view();
        if let Some((note, at)) = &self.note
            && self.now.duration_since(*at) < NOTE_TIME
        {
            view.lines.push(note.clone());
        }
        if let Some(problem) = &self.config_problem {
            view.lines
                .push(format!("Settings not used, defaults instead ({problem})"));
        }
        view.settings = self.settings_view();
        view
    }

    /// The view without the config problem line.
    fn client_view(&self) -> View {
        let Some(summary) = self.summary() else {
            // The client package stopped it because the laptop is on battery.
            let lines = if self.battery_marker.exists() {
                vec![
                    "Stopped on battery".to_string(),
                    "Folding starts again when the charger is plugged in".to_string(),
                ]
            } else {
                vec!["The client is not running".to_string()]
            };
            return View {
                status: Status::NotRunning,
                lines,
                settings: SettingsView::default(),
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

        let holding = match &self.auto_pause {
            Some(auto_pause) => auto_pause.holding(self.now),
            None => None,
        };
        match holding {
            Some(Holding::InUse(programs)) => {
                let programs: Vec<String> = programs
                    .iter()
                    .map(|(name, percent)| format!("{name} ({percent}%)"))
                    .collect();
                lines.push(format!(
                    "Auto-paused: GPU in use by {}",
                    programs.join(", ")
                ));
            }
            Some(Holding::ResumingIn(seconds)) => lines.push(format!(
                "Auto-paused: GPU free, folding again in {seconds} s"
            )),
            Some(Holding::Waiting) => lines.push("Auto-paused: checking the GPU".to_string()),
            None => {}
        }
        if self.resume_failed {
            lines.push("Auto-pause could not restart folding: choose Fold".to_string());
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
            settings: SettingsView::default(),
        }
    }
}

/// How the debug log names a resource group. The default group's name is
/// empty.
fn group_name(name: &str) -> String {
    if name.is_empty() {
        "the default group".to_string()
    } else {
        format!("group \"{name}\"")
    }
}

/// "the default group, group \"gpu\"", for the debug log.
fn names_of<'a>(names: impl Iterator<Item = &'a String>) -> String {
    let names: Vec<String> = names.map(|name| group_name(name)).collect();
    names.join(", ")
}

/// "no NVIDIA GPU found" while auto-pause is on but has no GPU to watch.
fn no_gpu_problem(config: &Config, gpu: &GpuMonitor) -> Option<String> {
    match gpu {
        GpuMonitor::NoNvidiaGpu if config.auto_pause => Some("no NVIDIA GPU found".to_string()),
        _ => None,
    }
}

/// The work units of one group as the pause file stores them, sorted by
/// number.
fn units_of(summary: &Summary, group: &str) -> Vec<SavedUnit> {
    let mut units: Vec<SavedUnit> = summary
        .units
        .iter()
        .filter(|unit| unit.group == group)
        .map(|unit| SavedUnit {
            number: unit.number,
            run_time: unit.run_time,
        })
        .collect();
    units.sort_by_key(|unit| unit.number);
    units
}

/// True if a work unit has run since `saved` was written: one with more run
/// time now than then, or a new one that has run at all. The client adds to
/// a unit's run time whenever it stops running, so this means someone
/// folded in between. Units that are gone say nothing: while a group is
/// paused the client drops units that are still waiting for work, and
/// finished ones leave after they are sent back.
fn ran_since(saved: &[SavedUnit], now: &[SavedUnit]) -> bool {
    now.iter().any(|unit| {
        let before = saved
            .iter()
            .find(|old| old.number == unit.number)
            .map_or(0, |old| old.run_time);
        unit.run_time > before
    })
}

/// The current time in seconds since 1970.
fn seconds_since_1970() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |time| time.as_secs())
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
    use crate::pause_file::{SavedGroup, SavedUnit};
    use crate::settings::Number;
    use serde_json::json;
    use std::path::Path;
    use std::sync::mpsc::{self, Receiver};
    use std::time::Duration;

    const RECORDING: &str = include_str!("testdata/fah-client-8.5.6.json");

    /// A notification function that shows nothing.
    fn no_notification(_title: &str, _body: &str, _icon: &str) {}

    /// A dialog function that shows nothing.
    fn no_dialog(_dialog: Dialog, _events: Sender<Event>) {}

    /// Instead of asking systemd: notes that it was asked.
    fn record_boot_read(_events: Sender<Event>) {
        BOOT_CALLS.with(|calls| calls.borrow_mut().push("read".to_string()));
    }

    /// Instead of running systemctl enable/disable: notes what was asked.
    fn record_boot_change(on: bool, _events: Sender<Event>) {
        let call = if on { "enable" } else { "disable" };
        BOOT_CALLS.with(|calls| calls.borrow_mut().push(call.to_string()));
    }

    /// What `record_boot_read` and `record_boot_change` noted since the
    /// last call.
    fn boot_calls() -> Vec<String> {
        BOOT_CALLS.with(|calls| calls.take())
    }

    thread_local! {
        static BOOT_CALLS: std::cell::RefCell<Vec<String>> =
            const { std::cell::RefCell::new(Vec::new()) };
    }

    /// An App connected to a client in the state the recording reaches after
    /// `steps` steps, with auto-pause acting on the first reading (sustain
    /// 0 s) and resuming on the first free reading (delay 0 s).
    fn app_after(steps: usize) -> (App, Receiver<Command>) {
        let (app, commands, _gpu_control) = app_with_gpu_control(steps);
        (app, commands)
    }

    /// Like `app_after`, and also returns what the App tells the GPU
    /// monitor (`true`: start reading, `false`: stop).
    fn app_with_gpu_control(steps: usize) -> (App, Receiver<Command>, Receiver<bool>) {
        app_in(quick_config(), None, steps)
    }

    /// Auto-pause acts on the first reading (sustain 0 s) and resumes on
    /// the first free reading (delay 0 s).
    fn quick_config() -> Config {
        Config {
            sustain_seconds: 0,
            resume_delay_seconds: 0,
            ..Config::default()
        }
    }

    /// Like `app_with_gpu_control`, with any config, keeping its files in
    /// `state_dir` (`None`: nowhere).
    fn app_in(
        config: Config,
        state_dir: Option<&Path>,
        steps: usize,
    ) -> (App, Receiver<Command>, Receiver<bool>) {
        let (mut app, commands, control) = new_app(config, state_dir);
        let recording: serde_json::Value = serde_json::from_str(RECORDING).unwrap();
        connect(&mut app, recording["initial"].clone());
        for step in recording["steps"].as_array().unwrap().iter().take(steps) {
            for message in step["received"].as_array().unwrap() {
                app.handle(Event::ClientMessage(message.clone()));
            }
        }
        // In the recording someone pressed Fold (step 1). Auto-pause leaves
        // a client the user just started folding alone until one GPU reading
        // shows the GPU free, so give it that reading.
        app.handle(gpu(&[]));
        (app, commands, control)
    }

    /// A new App, not connected yet. Also returns what it sends to the
    /// client and to the GPU monitor.
    fn new_app(
        config: Config,
        state_dir: Option<&Path>,
    ) -> (App, Receiver<Command>, Receiver<bool>) {
        let paths = Paths {
            state_dir: state_dir.map(Path::to_path_buf),
            ..Paths::default()
        };
        new_app_with(config, paths)
    }

    /// Like `new_app`, keeping every file where `paths` says.
    fn new_app_with(config: Config, paths: Paths) -> (App, Receiver<Command>, Receiver<bool>) {
        let (commands, command_receiver) = mpsc::channel();
        let (events, _event_receiver) = mpsc::channel();
        let (gpu_control, gpu_control_receiver) = mpsc::channel();
        let gpu = GpuMonitor::Running(gpu_control);
        let mut app = App::new(config, commands, events, gpu, paths);
        app.notify = no_notification;
        app.ask = no_dialog;
        app.read_boot = record_boot_read;
        app.change_boot = record_boot_change;
        (app, command_receiver, gpu_control_receiver)
    }

    /// Connects the App to a client whose whole state is `state`.
    fn connect(app: &mut App, state: serde_json::Value) {
        app.handle(Event::ClientConnected);
        app.handle(Event::ClientMessage(state));
    }

    /// An empty directory for one test, deleted again when it is dropped.
    struct TempDir(PathBuf);

    impl TempDir {
        fn new(name: &str) -> TempDir {
            let path =
                std::env::temp_dir().join(format!("fah-tray-test-{}-{name}", std::process::id()));
            let _ = std::fs::remove_dir_all(&path);
            std::fs::create_dir_all(&path).unwrap();
            TempDir(path)
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn secs(seconds: u64) -> Duration {
        Duration::from_secs(seconds)
    }

    /// A state command for one group.
    fn command(state: FoldState, group: &str) -> Command {
        Command {
            state,
            group: Some(group.to_string()),
        }
    }

    /// The client's keep-alive message.
    fn ping() -> Event {
        Event::ClientMessage(json!("ping"))
    }

    /// What the real client sends when the default group pauses.
    fn pause_takes_effect(app: &mut App) {
        change(app, json!(["groups", "", "config", "paused", true]));
        change(app, json!(["units", 0, "pause_reason", "Paused"]));
        change(app, json!(["units", 0, "run_time", 18]));
    }

    /// The tooltip line about auto-pause, or "" if there is none.
    fn auto_pause_line(app: &App) -> String {
        let lines = app.view().lines;
        let line = lines.iter().find(|line| line.starts_with("Auto-pause"));
        line.cloned().unwrap_or_default()
    }

    /// Feeds the App one change message from the client.
    fn change(app: &mut App, message: serde_json::Value) {
        app.handle(Event::ClientMessage(message));
    }

    /// Moves the recording's work unit onto an NVIDIA GPU.
    fn move_unit_to_nvidia(app: &mut App) {
        change(
            app,
            serde_json::json!(["info", "gpus", "gpu:01:00.0", {"type": "nvidia", "vendor": 4318}]),
        );
        change(
            app,
            serde_json::json!(["units", 0, "gpus", ["gpu:01:00.0"]]),
        );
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
                .contains(&"Auto-paused: GPU in use by steam (50%)".to_string())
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
    fn gpu_readings_follow_the_client() {
        let (mut app, _commands, control) = app_with_gpu_control(1);
        // Folding on the CPU only: the GPU is left alone.
        assert_eq!(control.try_iter().collect::<Vec<_>>(), Vec::<bool>::new());

        // The unit runs on the NVIDIA GPU: start reading.
        move_unit_to_nvidia(&mut app);
        // The user pauses (the unit gets a pause_reason): stop reading.
        change(
            &mut app,
            serde_json::json!(["groups", "", "config", "paused", true]),
        );
        change(
            &mut app,
            serde_json::json!(["units", 0, "pause_reason", "Paused"]),
        );
        // The user folds again: read again.
        change(
            &mut app,
            serde_json::json!(["groups", "", "config", "paused", false]),
        );
        change(
            &mut app,
            serde_json::json!(["units", 0, "pause_reason", null]),
        );
        // The client stops: stop reading.
        app.handle(Event::ClientDisconnected);
        app.handle(Event::ClientDisconnected); // said again every second: no repeat

        assert_eq!(
            control.try_iter().collect::<Vec<_>>(),
            vec![true, false, true, false]
        );
    }

    #[test]
    fn our_pause_keeps_the_readings_on_until_it_resumes() {
        let (mut app, commands, control) = app_with_gpu_control(1);
        move_unit_to_nvidia(&mut app);
        app.handle(gpu(&[("steam", 50)])); // pauses (sustain 0 s)
        change(
            &mut app,
            serde_json::json!(["groups", "", "config", "paused", true]),
        );
        change(
            &mut app,
            serde_json::json!(["units", 0, "pause_reason", "Paused"]),
        );
        // Nothing runs on the GPU now, but we must see when it is free.
        assert_eq!(control.try_iter().collect::<Vec<_>>(), vec![true]);

        app.handle(gpu(&[])); // free: resume (delay 0 s)
        let states: Vec<FoldState> = commands.try_iter().map(|c| c.state).collect();
        assert_eq!(states, vec![FoldState::Pause, FoldState::Fold]);
        // Until the client reports folding again, nothing needs the GPU.
        assert_eq!(control.try_iter().collect::<Vec<_>>(), vec![false]);
    }

    #[test]
    fn stopped_on_battery_tooltip() {
        let (mut app, _commands) = app_after(1);
        let marker = std::env::temp_dir().join(format!("fah-tray-marker-{}", std::process::id()));
        app.battery_marker = marker.clone();
        app.handle(Event::ClientDisconnected);
        assert_eq!(app.view().lines, vec!["The client is not running"]);

        std::fs::write(&marker, "stopped").unwrap();
        app.handle(Event::ClientDisconnected); // the next failed attempt
        let view = app.view();
        assert_eq!(view.status, Status::NotRunning);
        assert_eq!(
            view.lines,
            vec![
                "Stopped on battery",
                "Folding starts again when the charger is plugged in"
            ]
        );
        std::fs::remove_file(&marker).unwrap();
    }

    #[test]
    fn no_nvidia_gpu_switches_auto_pause_off() {
        let (commands, _command_receiver) = mpsc::channel();
        let (events, _event_receiver) = mpsc::channel();
        let gpu = GpuMonitor::NoNvidiaGpu;
        let mut app = App::new(Config::default(), commands, events, gpu, Paths::default());
        app.read_boot = record_boot_read;
        app.handle(Event::ClientConnected);
        let recording: serde_json::Value = serde_json::from_str(RECORDING).unwrap();
        app.handle(Event::ClientMessage(recording["initial"].clone()));
        assert!(
            app.view()
                .lines
                .contains(&"Auto-pause off: no NVIDIA GPU found".to_string())
        );

        // With auto-pause turned off in the config, nothing is said.
        let config = Config {
            auto_pause: false,
            ..Config::default()
        };
        let (commands, _command_receiver) = mpsc::channel();
        let (events, _event_receiver) = mpsc::channel();
        let gpu = GpuMonitor::NoNvidiaGpu;
        let mut app = App::new(config, commands, events, gpu, Paths::default());
        app.read_boot = record_boot_read;
        app.handle(Event::ClientConnected);
        app.handle(Event::ClientMessage(recording["initial"].clone()));
        assert_eq!(app.view().lines, vec!["Paused"]);
    }

    // --- Folding that never resumed (hypotheses A to E) -----------------------

    #[test]
    fn a_restarted_tray_resumes_the_pause_it_made() {
        // A: the tray is restarted (pkill, a crash, a reboot) while
        // auto-pause holds a pause. The client stays paused, and the new
        // tray took that for a pause the user made.
        let dir = TempDir::new("restart");
        let t = Instant::now();
        let (mut app, commands, _control) = app_in(quick_config(), Some(&dir.0), 1);
        move_unit_to_nvidia(&mut app);
        app.handle_at(gpu(&[("steam", 50)]), t);
        pause_takes_effect(&mut app);
        assert_eq!(sent(&commands), vec![command(FoldState::Pause, "")]);
        let client = app.state.to_json();
        drop(app);

        let (mut app, commands, control) = new_app(quick_config(), Some(&dir.0));
        connect(&mut app, client);
        // The new tray watches the GPU to see when the game ends...
        assert_eq!(control.try_iter().collect::<Vec<_>>(), vec![true]);
        app.handle_at(gpu(&[("steam", 50)]), t + secs(30));
        assert!(sent(&commands).is_empty());
        // ...and folds once it has.
        app.handle_at(gpu(&[]), t + secs(32));
        assert_eq!(sent(&commands), vec![command(FoldState::Fold, "")]);
    }

    #[test]
    fn the_tooltip_says_what_holds_the_pause() {
        // B: the tooltip kept naming the game until folding resumed, even
        // after the game had quit, and showed no countdown.
        let config = Config {
            sustain_seconds: 10,
            resume_delay_seconds: 30,
            ..Config::default()
        };
        let t = Instant::now();
        let (mut app, commands, _control) = app_in(config, None, 1);
        move_unit_to_nvidia(&mut app);
        for second in (0..=10).step_by(2) {
            app.handle_at(gpu(&[("hl2_linux", 34)]), t + secs(second));
        }
        pause_takes_effect(&mut app);
        app.handle_at(gpu(&[("hl2_linux", 33)]), t + secs(12));
        assert_eq!(
            auto_pause_line(&app),
            "Auto-paused: GPU in use by hl2_linux (33%)"
        );

        // The game quits at 14 s.
        app.handle_at(gpu(&[]), t + secs(14));
        assert_eq!(
            auto_pause_line(&app),
            "Auto-paused: GPU free, folding again in 30 s"
        );
        app.handle_at(gpu(&[]), t + secs(16));
        app.handle_at(gpu(&[]), t + secs(18));
        // One short spike from another program does not restart the countdown.
        app.handle_at(gpu(&[("steamwebhelper", 20)]), t + secs(20));
        assert_eq!(
            auto_pause_line(&app),
            "Auto-paused: GPU free, folding again in 24 s"
        );
        for second in (22..=42).step_by(2) {
            app.handle_at(gpu(&[]), t + secs(second));
        }
        assert_eq!(sent(&commands), vec![command(FoldState::Pause, "")]);
        app.handle_at(gpu(&[]), t + secs(44));
        assert_eq!(sent(&commands), vec![command(FoldState::Fold, "")]);
    }

    #[test]
    fn a_lost_fold_is_sent_again() {
        // C: the client never acts on our Fold (the connection dropped just
        // then, or the client ignored it because of its clock rule, see
        // client.rs). Nothing checked, so folding stayed paused.
        let t = Instant::now();
        let (mut app, commands, _control) = app_with_gpu_control(1);
        move_unit_to_nvidia(&mut app);
        app.handle_at(gpu(&[("steam", 50)]), t);
        pause_takes_effect(&mut app);
        app.handle_at(gpu(&[]), t + secs(2)); // free: fold (delay 0 s)
        assert_eq!(
            sent(&commands),
            vec![command(FoldState::Pause, ""), command(FoldState::Fold, "")]
        );
        // The client still says paused. Ten seconds later, try again.
        app.handle_at(ping(), t + secs(8));
        assert!(sent(&commands).is_empty());
        app.handle_at(ping(), t + secs(13));
        assert_eq!(sent(&commands), vec![command(FoldState::Fold, "")]);
        app.handle_at(ping(), t + secs(14));
        assert!(sent(&commands).is_empty(), "not again right away");
        // This time it worked: nothing more is sent.
        change(&mut app, json!(["groups", "", "config", "paused", false]));
        app.handle_at(ping(), t + secs(40));
        assert!(sent(&commands).is_empty());
    }

    #[test]
    fn readings_come_back_when_the_client_reconnects() {
        // D: GPU readings stop while the client is away. They must start
        // again when it is back and our pause is still held.
        let t = Instant::now();
        let (mut app, commands, control) = app_with_gpu_control(1);
        move_unit_to_nvidia(&mut app);
        app.handle_at(gpu(&[("steam", 50)]), t);
        pause_takes_effect(&mut app);
        let client = app.state.to_json();
        app.handle(Event::ClientDisconnected);
        connect(&mut app, client);
        assert_eq!(
            control.try_iter().collect::<Vec<_>>(),
            vec![true, false, true]
        );
        app.handle_at(gpu(&[]), t + secs(4));
        assert_eq!(
            sent(&commands),
            vec![command(FoldState::Pause, ""), command(FoldState::Fold, "")]
        );
    }

    #[test]
    fn folding_one_group_by_hand_does_not_strand_the_others() {
        // E, with two resource groups: auto-pause pauses both, then the user
        // folds one of them in the web control. That looked like "the user
        // folded", so auto-pause let go, and the other group stayed paused.
        let t = Instant::now();
        let (mut app, commands, _control) = app_with_gpu_control(1);
        change(
            &mut app,
            json!(["groups", "gpu", {"config": {"paused": false, "finish": false}}]),
        );
        app.handle_at(gpu(&[("steam", 50)]), t);
        assert_eq!(
            sent(&commands),
            vec![
                command(FoldState::Pause, ""),
                command(FoldState::Pause, "gpu")
            ]
        );
        change(&mut app, json!(["groups", "", "config", "paused", true]));
        change(&mut app, json!(["groups", "gpu", "config", "paused", true]));
        app.handle_at(gpu(&[("steam", 50)]), t + secs(2));
        // The user folds the default group while the game runs.
        change(&mut app, json!(["groups", "", "config", "paused", false]));
        app.handle_at(gpu(&[("steam", 50)]), t + secs(4));
        assert!(sent(&commands).is_empty());
        // The game ends: the "gpu" group folds again.
        app.handle_at(gpu(&[]), t + secs(6));
        assert_eq!(sent(&commands), vec![command(FoldState::Fold, "gpu")]);
    }

    // --- The pause file and asking again -------------------------------------

    /// What the pause file in `dir` holds, if anything.
    fn saved_in(dir: &TempDir) -> Option<SavedPause> {
        pause_file::load(&dir.0.join("pause.json"))
    }

    #[test]
    fn the_pause_file_follows_our_pause() {
        let dir = TempDir::new("file");
        let t = Instant::now();
        let (mut app, commands, _control) = app_in(quick_config(), Some(&dir.0), 1);
        assert_eq!(saved_in(&dir), None);
        app.handle_at(gpu(&[("steam", 50)]), t);
        pause_takes_effect(&mut app);
        let saved = saved_in(&dir).expect("written when pausing");
        assert_eq!(saved.programs, vec!["steam"]);
        assert_eq!(
            saved.groups,
            vec![SavedGroup {
                name: String::new(),
                finishing: false,
                // The run time the client reported when the unit paused.
                units: vec![SavedUnit {
                    number: 1,
                    run_time: 18
                }],
            }]
        );

        // Fold is sent, but the file stays until the client really folds.
        app.handle_at(gpu(&[]), t + secs(2));
        assert_eq!(sent(&commands).len(), 2);
        assert!(saved_in(&dir).is_some());
        change(&mut app, json!(["groups", "", "config", "paused", false]));
        assert_eq!(saved_in(&dir), None);
    }

    #[test]
    fn your_own_pause_or_fold_deletes_the_pause_file() {
        for action in [MenuAction::Pause, MenuAction::Fold] {
            let dir = TempDir::new("menu");
            let (mut app, _commands, _control) = app_in(quick_config(), Some(&dir.0), 1);
            app.handle(gpu(&[("steam", 50)]));
            pause_takes_effect(&mut app);
            assert!(saved_in(&dir).is_some());
            app.handle(Event::Menu(action.clone()));
            assert_eq!(saved_in(&dir), None, "{action:?}");
        }
    }

    #[test]
    fn a_restarted_tray_leaves_a_pause_alone_if_the_group_ran_since() {
        // The tray was not running while someone folded and paused again
        // (web control, fahctl): the unit's run time grew. That pause is
        // theirs now.
        let dir = TempDir::new("ran-since");
        let t = Instant::now();
        let (mut app, _commands, _control) = app_in(quick_config(), Some(&dir.0), 1);
        app.handle_at(gpu(&[("steam", 50)]), t);
        pause_takes_effect(&mut app);
        let mut client = app.state.to_json();
        drop(app);
        client["units"][0]["run_time"] = json!(25);

        let (mut app, commands, _control) = new_app(quick_config(), Some(&dir.0));
        connect(&mut app, client);
        assert_eq!(saved_in(&dir), None, "out of date: deleted");
        app.handle_at(gpu(&[]), t + secs(30));
        app.handle_at(gpu(&[]), t + secs(32));
        assert!(sent(&commands).is_empty());
        assert_eq!(auto_pause_line(&app), "");
    }

    #[test]
    fn a_restarted_tray_takes_over_although_a_waiting_unit_went_away() {
        // Seen with a real 8.5.6 client that could not get work: while the
        // group was paused, the client dropped its unit that was still
        // waiting for an assignment. Nothing ran, so the pause is ours.
        let dir = TempDir::new("unit-gone");
        let (mut app, _commands, _control) = app_in(quick_config(), Some(&dir.0), 1);
        app.handle(gpu(&[("steam", 50)]));
        pause_takes_effect(&mut app);
        let mut client = app.state.to_json();
        drop(app);
        client["units"] = json!([]);

        let (mut app, commands, _control) = new_app(quick_config(), Some(&dir.0));
        connect(&mut app, client);
        assert_eq!(auto_pause_line(&app), "Auto-paused: checking the GPU");
        app.handle(gpu(&[]));
        assert_eq!(sent(&commands), vec![command(FoldState::Fold, "")]);
    }

    #[test]
    fn what_counts_as_having_run() {
        let unit = |number, run_time| SavedUnit { number, run_time };
        // Nothing changed, or a unit is gone: nothing ran.
        assert!(!ran_since(&[unit(1, 18)], &[unit(1, 18)]));
        assert!(!ran_since(&[unit(1, 18), unit(2, 0)], &[unit(1, 18)]));
        assert!(!ran_since(&[unit(8, 0)], &[]));
        // A new unit that has not run yet (still downloading): nothing ran.
        assert!(!ran_since(&[unit(1, 18)], &[unit(1, 18), unit(2, 0)]));
        // More run time, or a new unit with run time: it ran.
        assert!(ran_since(&[unit(1, 18)], &[unit(1, 25)]));
        assert!(ran_since(&[], &[unit(3, 40)]));
    }

    #[test]
    fn a_restarted_tray_leaves_a_folding_client_alone() {
        // Someone folded while no tray was running: nothing to take over.
        let dir = TempDir::new("folding");
        let (mut app, _commands, _control) = app_in(quick_config(), Some(&dir.0), 1);
        app.handle(gpu(&[("steam", 50)]));
        pause_takes_effect(&mut app);
        let mut client = app.state.to_json();
        drop(app);
        client["groups"][""]["config"]["paused"] = json!(false);

        let (mut app, commands, _control) = new_app(quick_config(), Some(&dir.0));
        connect(&mut app, client);
        assert_eq!(saved_in(&dir), None);
        assert!(sent(&commands).is_empty());
    }

    #[test]
    fn a_restarted_tray_shows_it_is_checking_the_gpu() {
        let dir = TempDir::new("checking");
        let (mut app, _commands, _control) = app_in(quick_config(), Some(&dir.0), 1);
        app.handle(gpu(&[("steam", 50)]));
        pause_takes_effect(&mut app);
        let client = app.state.to_json();
        drop(app);

        let (mut app, _commands, _control) = new_app(quick_config(), Some(&dir.0));
        connect(&mut app, client);
        assert_eq!(auto_pause_line(&app), "Auto-paused: checking the GPU");
    }

    #[test]
    fn asking_again_stops_after_three_tries() {
        let t = Instant::now();
        let (mut app, commands, _control) = app_with_gpu_control(1);
        app.handle_at(gpu(&[("steam", 50)]), t);
        pause_takes_effect(&mut app);
        app.handle_at(gpu(&[]), t + secs(2)); // Fold, first time
        for second in 3..=60 {
            app.handle_at(Event::Tick, t + secs(second));
        }
        let folds: Vec<Command> = sent(&commands)
            .into_iter()
            .filter(|command| command.state == FoldState::Fold)
            .collect();
        assert_eq!(folds.len(), 3, "at 2, 12 and 22 s");
        assert_eq!(
            auto_pause_line(&app),
            "Auto-pause could not restart folding: choose Fold"
        );

        // When the user folds, the message goes away and folding goes on.
        app.handle(Event::Menu(MenuAction::Fold));
        change(&mut app, json!(["groups", "", "config", "paused", false]));
        assert_eq!(auto_pause_line(&app), "");
    }

    #[test]
    fn finish_set_during_our_pause_is_kept() {
        // In the web control, someone chooses Finish while auto-pause holds
        // its pause. Folding clears "finish", so the tray sets it again.
        let (mut app, commands) = app_after(1);
        app.handle(gpu(&[("steam", 50)]));
        pause_takes_effect(&mut app);
        change(&mut app, json!(["groups", "", "config", "finish", true]));
        app.handle(gpu(&[]));
        let states: Vec<FoldState> = sent(&commands).iter().map(|c| c.state).collect();
        assert_eq!(
            states,
            vec![FoldState::Pause, FoldState::Fold, FoldState::Finish]
        );
    }

    #[test]
    fn a_new_group_during_our_pause_changes_nothing() {
        // E: a group added in the web control (it starts folding) while
        // auto-pause holds its pause.
        let (mut app, commands) = app_after(1);
        app.handle(gpu(&[("steam", 50)]));
        pause_takes_effect(&mut app);
        change(
            &mut app,
            json!(["groups", "gpu", {"config": {"paused": false, "finish": false}}]),
        );
        app.handle(gpu(&[("steam", 50)]));
        app.handle(gpu(&[]));
        assert_eq!(
            sent(&commands),
            vec![command(FoldState::Pause, ""), command(FoldState::Fold, "")]
        );
    }

    #[test]
    fn the_debug_log_tells_the_story() {
        let dir = TempDir::new("debug");
        let config = Config {
            debug: true,
            gpu_threshold_percent: 10,
            sustain_seconds: 4,
            resume_delay_seconds: 6,
            ..Config::default()
        };
        let t = Instant::now();
        let (mut app, _commands, _control) = app_in(config, Some(&dir.0), 1);
        move_unit_to_nvidia(&mut app);
        for second in [0, 2, 4] {
            app.handle_at(gpu(&[("hl2_linux", 34)]), t + secs(second));
        }
        pause_takes_effect(&mut app);
        app.handle_at(gpu(&[("steamwebhelper", 20)]), t + secs(6));
        for second in [8, 10, 12, 14] {
            app.handle_at(gpu(&[]), t + secs(second));
        }
        change(&mut app, json!(["groups", "", "config", "paused", false]));

        let log = std::fs::read_to_string(dir.0.join("debug.log")).unwrap();
        // Drop the time at the start of each line.
        let lines: Vec<&str> = log
            .lines()
            .map(|line| line.split_once(" UTC  ").unwrap().1)
            .collect();
        for expected in [
            "connected to the client",
            "GPU readings on",
            "GPU above 10%: hl2_linux 34%",
            "pausing: hl2_linux above 10% for 4 s",
            "sent Pause to the default group",
            "pause file written",
            "the client shows our pause",
            "GPU above 10%: steamwebhelper 20%",
            // The readings of the last 10 s: app_in's free one, then 0, 2, 4, 6 s.
            "not counted: steamwebhelper 20% (above the threshold in only 1 of the last 5 readings)",
            "the GPU is free: folding again in 6 s unless it gets busy",
            "the GPU was free for 6 s: resuming",
            "sent Fold to the default group (try 1 of 3)",
            "the client folds again: resume confirmed",
            "pause file deleted",
        ] {
            assert!(lines.contains(&expected), "{expected:?} missing in:\n{log}");
        }
    }

    #[test]
    fn a_mistake_in_the_config_file_is_shown() {
        let (mut app, _commands) = app_after(1);
        app.set_config_problem(Some("line 2: invalid type".to_string()));
        assert_eq!(
            app.view().lines.last().unwrap(),
            "Settings not used, defaults instead (line 2: invalid type)"
        );
        app.handle(Event::ClientDisconnected);
        assert_eq!(
            app.view().lines,
            vec![
                "The client is not running",
                "Settings not used, defaults instead (line 2: invalid type)"
            ]
        );
    }

    // --- The Settings menu ---------------------------------------------------

    /// Every file in `dir`: the settings file, the state directory (pause
    /// file, debug log) and the autostart file.
    fn paths_in(dir: &TempDir) -> Paths {
        Paths {
            config_file: Some(dir.0.join("config/fah-tray/config.toml")),
            state_dir: Some(dir.0.join("state")),
            autostart_file: Some(dir.0.join("config/autostart/fah-tray.desktop")),
        }
    }

    /// An App folding on the NVIDIA GPU, keeping its files in `dir`.
    fn app_with_files(config: Config, dir: &TempDir) -> (App, Receiver<Command>, Receiver<bool>) {
        let (mut app, commands, control) = new_app_with(config, paths_in(dir));
        let recording: serde_json::Value = serde_json::from_str(RECORDING).unwrap();
        connect(&mut app, recording["initial"].clone());
        for message in recording["steps"][0]["received"].as_array().unwrap() {
            app.handle(Event::ClientMessage(message.clone()));
        }
        move_unit_to_nvidia(&mut app);
        app.handle(gpu(&[])); // the user just folded: one free reading first
        (app, commands, control)
    }

    /// A settings change, as the menu or a dialog sends it.
    fn setting(change: Change) -> Event {
        Event::Menu(MenuAction::Change(change))
    }

    /// What the settings file in `dir` says now.
    fn saved_config(dir: &TempDir) -> Config {
        let text = std::fs::read_to_string(paths_in(dir).config_file.unwrap()).unwrap();
        config::parse(&text).unwrap()
    }

    thread_local! {
        /// The titles of the notifications shown by `record_notification`.
        static SHOWN: std::cell::RefCell<Vec<String>> = const { std::cell::RefCell::new(Vec::new()) };
        /// The dialogs asked by `record_dialog`.
        static ASKED: std::cell::RefCell<Vec<Dialog>> = const { std::cell::RefCell::new(Vec::new()) };
    }

    fn record_notification(title: &str, _body: &str, _icon: &str) {
        SHOWN.with(|shown| shown.borrow_mut().push(title.to_string()));
    }

    fn record_dialog(dialog: Dialog, _events: Sender<Event>) {
        ASKED.with(|asked| asked.borrow_mut().push(dialog));
    }

    /// The notifications shown since the last call.
    fn shown() -> Vec<String> {
        SHOWN.with(|shown| shown.take())
    }

    #[test]
    fn a_new_threshold_applies_to_a_pause_in_progress_and_is_saved() {
        let dir = TempDir::new("threshold");
        let (mut app, commands, _control) = app_with_files(quick_config(), &dir);
        app.handle(gpu(&[("steam", 50)]));
        pause_takes_effect(&mut app);
        assert_eq!(sent(&commands), vec![command(FoldState::Pause, "")]);

        // 50% no longer counts at a 60% threshold: the pause ends.
        app.handle(setting(Change::Number(Number::Threshold, 60)));
        assert!(
            app.view()
                .lines
                .iter()
                .any(|l| l.starts_with("Auto-paused"))
        );
        app.handle(gpu(&[("steam", 50)]));
        assert_eq!(sent(&commands), vec![command(FoldState::Fold, "")]);
        assert_eq!(saved_config(&dir).gpu_threshold_percent, 60);
        assert_eq!(app.view().settings.config.gpu_threshold_percent, 60);
    }

    #[test]
    fn ignoring_the_program_that_holds_the_pause() {
        let dir = TempDir::new("ignore");
        let (mut app, commands, _control) = app_with_files(quick_config(), &dir);
        app.handle(gpu(&[("steam", 50), ("vlc", 3)]));
        pause_takes_effect(&mut app);
        // "Add a program using the GPU now" lists the last reading.
        assert_eq!(
            app.view().settings.using_gpu,
            vec![("steam".to_string(), 50), ("vlc".to_string(), 3)]
        );
        app.handle(setting(Change::AddIgnored("steam".to_string())));
        assert_eq!(app.view().settings.using_gpu, vec![("vlc".to_string(), 3)]);
        app.handle(gpu(&[("steam", 50)]));
        assert_eq!(
            sent(&commands),
            vec![command(FoldState::Pause, ""), command(FoldState::Fold, "")]
        );
        assert_eq!(saved_config(&dir).ignore, vec!["steam"]);
        app.handle(setting(Change::RemoveIgnored("steam".to_string())));
        assert!(saved_config(&dir).ignore.is_empty());
    }

    #[test]
    fn turning_auto_pause_off_folds_again_right_away() {
        let dir = TempDir::new("off");
        let t = Instant::now();
        let (mut app, commands, control) = app_with_files(quick_config(), &dir);
        app.handle_at(gpu(&[("steam", 50)]), t);
        pause_takes_effect(&mut app);
        let _ = sent(&commands);
        let _ = control.try_iter().count();

        app.handle_at(
            setting(Change::Switch(Switch::AutoPause, false)),
            t + secs(2),
        );
        assert_eq!(sent(&commands), vec![command(FoldState::Fold, "")]);
        assert!(
            app.view()
                .lines
                .contains(&"Auto-pause turned off: folding again".to_string())
        );
        assert_eq!(control.try_iter().collect::<Vec<_>>(), vec![false]);
        assert!(!saved_config(&dir).auto_pause);

        // The client folds on the NVIDIA GPU again: the GPU is left alone,
        // and a reading still on its way changes nothing.
        change(&mut app, json!(["groups", "", "config", "paused", false]));
        change(&mut app, json!(["units", 0, "pause_reason", null]));
        assert_eq!(control.try_iter().count(), 0);
        app.handle_at(gpu(&[("steam", 90)]), t + secs(4));
        assert!(sent(&commands).is_empty());
        // The note goes away after a minute.
        app.handle_at(Event::Tick, t + secs(70));
        assert!(!app.view().lines.iter().any(|l| l.contains("turned off")));
    }

    #[test]
    fn turning_auto_pause_on_starts_the_gpu_monitor() {
        // Off at start: no GPU monitor thread yet.
        let config = Config {
            auto_pause: false,
            ..quick_config()
        };
        let (commands, _command_receiver) = mpsc::channel();
        let (events, event_receiver) = mpsc::channel();
        let mut app = App::new(
            config,
            commands,
            events,
            GpuMonitor::NotStarted,
            Paths::default(),
        );
        app.read_boot = record_boot_read;
        app.notify = no_notification;
        let recording: serde_json::Value = serde_json::from_str(RECORDING).unwrap();
        connect(&mut app, recording["initial"].clone());
        for message in recording["steps"][0]["received"].as_array().unwrap() {
            app.handle(Event::ClientMessage(message.clone()));
        }
        move_unit_to_nvidia(&mut app);
        assert!(matches!(app.gpu, GpuMonitor::NotStarted));

        app.handle(setting(Change::Switch(Switch::AutoPause, true)));
        assert!(matches!(app.gpu, GpuMonitor::Running(_)));
        // The real monitor now reads the GPU (on a machine without an NVIDIA
        // GPU the reading is an error, but a reading all the same).
        let reading = event_receiver.recv_timeout(Duration::from_secs(5));
        assert!(matches!(reading, Ok(Event::Gpu(_))), "{reading:?}");
    }

    #[test]
    fn notifications_off_silences_only_pause_and_resume() {
        let t = Instant::now();
        let (mut app, _commands, _control) = app_with_gpu_control(1);
        app.notify = record_notification;
        app.handle_at(gpu(&[("steam", 50)]), t);
        pause_takes_effect(&mut app);
        app.handle_at(gpu(&[]), t + secs(1));
        assert_eq!(shown(), ["Folding paused", "Folding resumed"]);
        change(&mut app, json!(["groups", "", "config", "paused", false]));

        app.handle_at(
            setting(Change::Switch(Switch::Notifications, false)),
            t + secs(2),
        );
        app.handle_at(gpu(&[("steam", 50)]), t + secs(3));
        pause_takes_effect(&mut app);
        app.handle_at(gpu(&[]), t + secs(4));
        assert!(shown().is_empty());
        // The client never folds: the error still shows.
        for second in 5..40 {
            app.handle_at(Event::Tick, t + secs(second));
        }
        assert_eq!(shown(), ["Folding did not resume"]);
    }

    #[test]
    fn debug_log_and_start_at_login_from_the_menu() {
        let dir = TempDir::new("debug-autostart");
        let (mut app, _commands, _control) = app_with_files(quick_config(), &dir);
        let log = dir.0.join("state/debug.log");
        assert!(!log.exists());
        app.handle(setting(Change::Switch(Switch::Debug, true)));
        assert!(
            std::fs::read_to_string(&log)
                .unwrap()
                .contains("debug log turned on")
        );
        assert!(saved_config(&dir).debug);

        assert!(app.view().settings.autostart);
        app.handle(setting(Change::Switch(Switch::Autostart, false)));
        assert!(!app.view().settings.autostart);
        let autostart = paths_in(&dir).autostart_file.unwrap();
        assert!(
            std::fs::read_to_string(&autostart)
                .unwrap()
                .contains("Hidden=true")
        );
        app.handle(setting(Change::Switch(Switch::Autostart, true)));
        assert!(app.view().settings.autostart);
        assert!(!autostart.exists());
    }

    #[test]
    fn a_broken_settings_file_is_only_replaced_by_reset() {
        let dir = TempDir::new("reset");
        let (mut app, _commands, _control) = app_with_files(quick_config(), &dir);
        let file = paths_in(&dir).config_file.unwrap();
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        std::fs::write(&file, "gpu_threshold_percent = 8.5\n").unwrap();
        app.set_config_problem(Some("line 1: invalid type".to_string()));
        assert_eq!(
            app.view().settings.file_problem,
            Some("line 1: invalid type".to_string())
        );

        // Starting at login is not kept in that file: it still changes.
        app.handle(setting(Change::Switch(Switch::Autostart, false)));
        assert!(!app.view().settings.autostart);

        // Other changes would throw the file away: refused.
        app.handle(setting(Change::Number(Number::Sustain, 10)));
        assert_eq!(
            std::fs::read_to_string(&file).unwrap(),
            "gpu_threshold_percent = 8.5\n"
        );
        assert_eq!(app.view().settings.config.sustain_seconds, 0);

        app.handle(setting(Change::ResetToDefaults));
        assert_eq!(saved_config(&dir), Config::default());
        assert_eq!(app.view().settings.config, Config::default());
        assert_eq!(app.view().settings.file_problem, None);
        assert!(
            !app.view()
                .lines
                .iter()
                .any(|l| l.starts_with("Settings not used"))
        );
    }

    #[test]
    fn dialogs_are_asked_with_the_current_value() {
        let (mut app, _commands) = app_after(1);
        app.ask = record_dialog;
        app.handle(Event::Menu(MenuAction::AskNumber(Number::ResumeDelay)));
        app.handle(Event::Menu(MenuAction::AskProgramName));
        app.handle(Event::Menu(MenuAction::AskReset));
        let asked = ASKED.with(|asked| asked.take());
        assert_eq!(
            asked,
            [
                Dialog::Number(Number::ResumeDelay, 0),
                Dialog::ProgramName,
                Dialog::Reset
            ]
        );
    }

    #[test]
    fn the_settings_menu_works_without_a_client_or_a_gpu() {
        let (commands, _command_receiver) = mpsc::channel();
        let (events, _event_receiver) = mpsc::channel();
        let gpu = GpuMonitor::NoNvidiaGpu;
        let mut app = App::new(Config::default(), commands, events, gpu, Paths::default());
        app.read_boot = record_boot_read;
        app.notify = no_notification;
        app.handle(Event::ClientDisconnected);
        let settings = app.view().settings;
        assert_eq!(settings.config, Config::default());
        assert_eq!(
            settings.auto_pause_unavailable,
            Some("no NVIDIA GPU found".to_string())
        );
        // Settings that do not need the GPU still change.
        app.handle(setting(Change::Switch(Switch::Notifications, false)));
        assert!(!app.view().settings.config.notifications);
    }

    #[test]
    fn start_folding_at_boot_from_the_menu() {
        let t = Instant::now();
        let (mut app, _commands) = app_after(1);
        // Asked once at start-up, not again for a minute.
        assert_eq!(boot_calls(), ["read"]);
        assert_eq!(app.view().settings.boot_start, BootStart::Unknown);
        app.handle_at(Event::BootStart(BootStart::On), t);
        assert_eq!(app.view().settings.boot_start, BootStart::On);
        app.handle_at(Event::Tick, t + secs(30));
        assert!(boot_calls().is_empty());
        app.handle_at(Event::Tick, t + secs(61));
        assert_eq!(boot_calls(), ["read"]);

        // Turning it off runs systemctl disable; the menu changes once
        // systemd's new answer arrives.
        app.handle_at(
            setting(Change::Switch(Switch::BootStart, false)),
            t + secs(62),
        );
        assert_eq!(boot_calls(), ["disable"]);
        assert_eq!(app.view().settings.boot_start, BootStart::On);
        app.handle_at(Event::BootStart(BootStart::Off), t + secs(63));
        assert_eq!(app.view().settings.boot_start, BootStart::Off);
        app.handle_at(
            setting(Change::Switch(Switch::BootStart, true)),
            t + secs(64),
        );
        assert_eq!(boot_calls(), ["enable"]);

        // A broken settings file does not matter: this is not kept there.
        app.set_config_problem(Some("line 1: invalid type".to_string()));
        app.handle_at(
            setting(Change::Switch(Switch::BootStart, false)),
            t + secs(65),
        );
        assert_eq!(boot_calls(), ["disable"]);
    }

    #[test]
    fn commas() {
        assert_eq!(with_commas(0), "0");
        assert_eq!(with_commas(999), "999");
        assert_eq!(with_commas(19935), "19,935");
        assert_eq!(with_commas(2_500_000), "2,500,000");
    }
}
