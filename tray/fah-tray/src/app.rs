//! The main loop's state and rules: what to do with each `Event`, and what
//! the tray should show.

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Sender};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use crate::autopause::{self, AutoPause, Decision, Holding, Settings, should_read_gpu};
use crate::causes;
use crate::client::{Command, FoldState};
use crate::config::{self, Config, Paths};
use crate::debuglog::{self, DebugLog};
use crate::desktop;
use crate::editor::{self, Request, Target};
use crate::event::{Event, MenuAction, Preset, ServiceAction};
use crate::fans::plan::WindowNow;
use crate::fans::worker::{self, FanInput, FanLine, FanReport, FanSettings, Places, ToFans};
use crate::gpu::{self, GpuProcess};
use crate::localtime::{self, Clock, LocalZone, Utc, Weekday, Zone};
use crate::pause_file::{self, SavedGroup, SavedPause, SavedUnit};
use crate::runner::{self, LoggedOut, ScheduleLock, Switched};
use crate::schedule::{self, Schedule, Schedules};
use crate::scheduler::{
    self, Act, ClientNow, Doing, MEMORY_FILE, Memory, Outcome, Question, Situation, Step,
};
use crate::settings::{self, BootStart, Change, MEASURE_WARNING, Switch};
use crate::settings_window::{self, Extras, FanView, SettingsView, Start, Stop, WindowEvent};
use crate::state::{ClientState, Status, Summary};
use crate::timetable::{self, ChangeKind};
use crate::tray::{ScheduleLine, ScheduleView, View};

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

/// The schedules are checked every second, but what they remember is saved
/// at most this often when only the time of the last check changed. (It is
/// saved at once when anything else changed, and when the tray quits.)
const MEMORY_SAVE_INTERVAL: Duration = Duration::from_secs(60);

/// How long to wait, when the tray quits, for the fan thread to put the
/// fans back.
pub const FAN_QUIT_WAIT: Duration = Duration::from_secs(15);

/// The tray's count of open files (descriptors) goes to the debug log this
/// often, and whenever it grew by DESCRIPTOR_JUMP since the last such line.
/// Past DESCRIPTOR_WARN_PERCENT of the limit, a notification says so once:
/// something leaks them, and at the limit nothing can be opened any more
/// (no settings window, no files).
const DESCRIPTOR_LOG_EVERY: Duration = Duration::from_secs(600);
const DESCRIPTOR_JUMP: usize = 100;
const DESCRIPTOR_WARN_PERCENT: usize = 80;

/// The safety net's memory (see DESCRIPTOR_LOG_EVERY).
#[derive(Debug, Default)]
struct DescriptorWatch {
    /// When the count was last looked at (at most once a second).
    checked_at: Option<Instant>,
    /// The count in the last debug log line, and when it was written.
    logged: Option<(usize, Instant)>,
    /// The notification was shown.
    warned: bool,
}

/// How many files (descriptors) this process has open, from /proc/self/fd.
pub fn open_descriptors() -> Option<usize> {
    // The folder's own descriptor, open while it is read, is not counted.
    Some(
        std::fs::read_dir("/proc/self/fd")
            .ok()?
            .count()
            .saturating_sub(1),
    )
}

/// How many files this process may have open (its soft limit).
pub fn descriptor_limit() -> Option<usize> {
    let mut limit = libc::rlimit {
        rlim_cur: 0,
        rlim_max: 0,
    };
    // SAFETY: getrlimit only fills in `limit`, which lives for the call.
    if unsafe { libc::getrlimit(libc::RLIMIT_NOFILE, &mut limit) } != 0 {
        return None;
    }
    usize::try_from(limit.rlim_cur).ok()
}

/// Starts the fan thread (fans/worker.rs) and returns its channel.
pub fn start_fans(
    places: Places,
    settings: FanSettings,
    events: Sender<Event>,
) -> Option<Sender<ToFans>> {
    let (sender, receiver) = mpsc::channel();
    let worker = worker::Worker::new(places, settings, crate::fans::open, worker::Runs::Tray);
    thread::Builder::new()
        .name("fans".to_string())
        .spawn(move || worker::run(worker, receiver, events))
        .ok()?;
    Some(sender)
}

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

/// The settings window, while it is open (settings_window.rs).
struct OpenWindow {
    /// Its number, and where its files are.
    start: Start,
    /// Ends it when the tray quits.
    stop: Stop,
    /// What its state file says besides the settings (see `Extras`).
    extras: Extras,
    /// The state file as last written, to write it only when it changes.
    written: String,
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
    /// When the config file was last changed (and its size and inode), as
    /// the tray last read or wrote it, to notice edits by hand or by
    /// another program (`file_stamp`).
    config_modified: Option<FileStamp>,
    /// The GPU monitor thread, started once auto-pause is on.
    gpu: GpuMonitor,
    /// The last GPU reading, for "Programs using the GPU now" in the
    /// settings window.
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
    /// The client starts at boot, as systemd last said.
    boot_start: BootStart,
    /// When we last asked systemd about that.
    boot_checked_at: Option<Instant>,
    /// What the fan settings show (from the fan thread).
    fan_view: FanView,
    /// What the tooltip says about the fans.
    fan_line: FanLine,
    /// The fan thread's channel, once started (with the first event).
    fans: Option<Sender<ToFans>>,
    fans_started: bool,
    /// What was last sent to it.
    fan_input_sent: Option<FanInput>,
    /// Asked once whether to measure the fan speeds.
    asked_to_measure: bool,
    /// Starts the fan thread (start_fans); swapped in tests, with how long
    /// to wait for it when quitting.
    start_fans: fn(Places, FanSettings, Sender<Event>) -> Option<Sender<ToFans>>,
    fan_quit_wait: Duration,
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
    /// The settings window, while it is open; how many were opened so far;
    /// and how one is opened (settings_window::open), swapped in tests.
    window: Option<OpenWindow>,
    windows_opened: u64,
    open_window: fn(&Start, Sender<Event>) -> Result<Stop, String>,
    /// The safety net for open files, and how the count and the limit are
    /// read (open_descriptors, descriptor_limit); swapped in tests.
    descriptors: DescriptorWatch,
    count_descriptors: fn() -> Option<usize>,
    descriptor_limit: fn() -> Option<usize>,
    /// Asks systemd whether the client starts at boot, and changes it
    /// (desktop.rs); swapped in tests too.
    read_boot: fn(Sender<Event>),
    change_boot: fn(bool, Sender<Event>),

    // --- Schedules (schedule.rs, timetable.rs, scheduler.rs) ---
    /// The schedules in use, from the schedule file.
    schedules: Schedules,
    /// What is wrong with the schedule file, if anything. Then no schedule
    /// is used, and nothing is saved over the file until it is fixed.
    schedule_problem: Option<String>,
    /// When the schedule file was last changed, to notice edits by hand.
    schedule_modified: Option<FileStamp>,
    /// What the schedules remember, and the same as last saved (and when).
    memory: Memory,
    saved_memory: Memory,
    memory_saved_at: Option<Instant>,
    /// Check the schedules at the next event, even in the same second
    /// (after an edit).
    check_schedules_now: bool,
    /// The client was there at the last check (a change also means: check
    /// again at once).
    client_at_last_check: bool,
    /// The causes a schedule may set (causes.rs).
    causes: Vec<String>,
    /// How times are shown: 12- or 24-hour, as the language setting says.
    clock: Clock,
    /// The schedule editor is open; only one at a time.
    editor_open: bool,
    /// Tests set the time for schedules here (UTC); `None` means the real
    /// clock and time zone.
    test_time: Option<i64>,
    /// Opens the schedule editor (editor::open), asks about a missed
    /// change (desktop::ask_missed) and asks before deleting
    /// (desktop::confirm); swapped in tests.
    open_editor: fn(Request, Option<PathBuf>, Option<PathBuf>, Sender<Event>),
    ask_missed: fn(Question, Sender<Event>),
    confirm: fn(String, &'static str, MenuAction, Sender<Event>),
    /// Only the holder of this lock acts on the schedules: the tray, or
    /// the background runner while the tray is not running (runner.rs).
    /// `None` until the tray has it.
    schedule_lock: Option<ScheduleLock>,
    /// The runner held the lock at the last try (said once in the log).
    waiting_for_lock: bool,
    /// "Run schedules when logged out", as systemd last said.
    logged_out: LoggedOut,
    /// Take the lock, read and change "Run schedules when logged out"
    /// (runner.rs); swapped in tests.
    take_schedule_lock: fn() -> Option<ScheduleLock>,
    read_logged_out: fn(Sender<Event>),
    switch_logged_out: fn(bool, bool, Sender<Event>),
    /// Reads which programs use the GPU, on the GPU monitor's thread
    /// (gpu::gpu_processes); opens a file or web page (desktop::open_url);
    /// starts or stops the client (desktop::systemctl). Swapped in tests.
    ///
    /// Every field here that reaches the real system (a program, systemd,
    /// the GPU, a lock, a file outside `paths`) must also be swapped in
    /// `tests::test_app`, the only way the tests make an App.
    read_gpu: fn() -> Result<Vec<GpuProcess>, String>,
    open_url: fn(&str),
    run_service: fn(ServiceAction, Sender<Event>),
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
        let causes = causes::known(paths.cause_cache.as_deref());
        let (schedules, schedule_problem) = load_schedules(paths.schedule_file.as_deref(), &causes);
        let schedule_modified = paths.schedule_file.as_deref().and_then(file_stamp);
        let config_modified = paths.config_file.as_deref().and_then(file_stamp);
        let app = App {
            config,
            connected: false,
            state: ClientState::new(),
            auto_pause,
            gpu_problem,
            config_problem: None,
            config_modified,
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
            boot_start: BootStart::Unknown,
            boot_checked_at: None,
            fan_view: FanView::default(),
            fan_line: FanLine::Nothing,
            fans: None,
            fans_started: false,
            fan_input_sent: None,
            asked_to_measure: false,
            start_fans,
            fan_quit_wait: FAN_QUIT_WAIT,
            note: None,
            commands,
            events,
            notify: desktop::notify,
            window: None,
            windows_opened: 0,
            open_window: settings_window::open,
            descriptors: DescriptorWatch::default(),
            count_descriptors: open_descriptors,
            descriptor_limit,
            read_boot: desktop::read_boot_start,
            change_boot: desktop::change_boot_start,
            schedules,
            schedule_problem,
            schedule_modified,
            // Read once the tray holds the schedule lock.
            memory: Memory::default(),
            saved_memory: Memory::default(),
            memory_saved_at: None,
            check_schedules_now: true,
            client_at_last_check: false,
            causes,
            clock: Clock::from_locale(),
            editor_open: false,
            test_time: None,
            open_editor: editor::open,
            ask_missed: desktop::ask_missed,
            confirm: desktop::confirm,
            schedule_lock: None,
            waiting_for_lock: false,
            logged_out: LoggedOut::Unknown,
            take_schedule_lock: ScheduleLock::take,
            read_logged_out: runner::read_logged_out,
            switch_logged_out: runner::switch_logged_out,
            read_gpu: gpu::gpu_processes,
            open_url: desktop::open_url,
            run_service: desktop::systemctl,
        };
        if let Some(problem) = &app.schedule_problem {
            app.log
                .write(&format!("the schedule file was not used: {problem}"));
        }
        // The GPU monitor starts with the first event (handle_at), not
        // here, so that nothing runs before a test has swapped `read_gpu`.
        app
    }

    /// Starts the GPU monitor thread, if there is an NVIDIA GPU and it is
    /// not running yet. It stays idle until readings are switched on.
    fn start_gpu_monitor(&mut self) {
        if let GpuMonitor::NotStarted = self.gpu {
            let (control, control_receiver) = mpsc::channel::<bool>();
            let events = self.events.clone();
            let read = self.read_gpu;
            thread::spawn(move || gpu::monitor(events, control_receiver, read));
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
        // With auto-pause on, the GPU monitor runs from the first event on
        // (the main loop's first event comes within a second of starting).
        if self.config.auto_pause {
            self.start_gpu_monitor();
        }
        // The fan thread too, from the first event on.
        if !self.fans_started {
            self.fans_started = true;
            let setup = crate::fans::Setup::real(
                self.paths.coolercontrol_token.clone(),
                self.config.fan_settings().custom,
            );
            let places = Places::real(self.paths.state_dir.clone(), setup);
            self.fans = (self.start_fans)(places, self.config.fan_settings(), self.events.clone());
        }
        self.now = now;
        // A settings file saved by hand (or another program) is read again
        // first, so nothing below works with old settings.
        self.reload_config_if_edited();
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
            Event::EditorDone {
                target,
                result,
                causes,
            } => {
                self.on_editor_done(target, result, causes);
                Flow::Continue
            }
            Event::LoggedOut(state) => {
                if state != self.logged_out {
                    self.log
                        .write(&format!("run schedules when logged out: {state:?}"));
                }
                self.logged_out = state;
                Flow::Continue
            }
            Event::LoggedOutSwitched(switched) => {
                self.logged_out_switched(switched);
                Flow::Continue
            }
            Event::Fans(report) => {
                self.on_fan_report(report);
                Flow::Continue
            }
            Event::SettingsWindow { id, what } => {
                self.on_window(id, what);
                Flow::Continue
            }
            Event::MissedAnswer { at, act, choice } => {
                self.log.write(&format!(
                    "answer about the missed schedule: {}",
                    choice.map_or("none (closed)", |choice| choice.name())
                ));
                // An answer may delete a schedule, and that is saved. Asked
                // again once the file has no mistake any more.
                if !self.may_save_schedules() {
                    let pending = self.memory.pending.as_mut();
                    if let Some(pending) = pending.filter(|p| p.change.at == at) {
                        pending.asked = false;
                    }
                    return Flow::Continue;
                }
                let (zone, now) = self.schedule_time();
                let client = self.client_for_schedules();
                let situation = Situation {
                    zone: &*zone,
                    clock: &self.clock,
                    now,
                    client: client.as_ref(),
                    causes: &self.causes,
                    can_ask: true,
                };
                let outcome = scheduler::answer(
                    &mut self.memory,
                    &mut self.schedules,
                    &situation,
                    at,
                    act,
                    choice,
                );
                self.carry_out(outcome);
                self.check_schedules_now = true;
                Flow::Continue
            }
        };
        // After every event, whatever it was:
        self.check_resume();
        self.let_go_if_auto_pause_did();
        self.update_pause_file();
        self.switch_gpu_readings();
        self.write_auto_pause_notes();
        self.check_boot_start_now_and_then();
        self.check_schedules();
        self.feed_fans();
        self.update_window();
        self.watch_descriptors();
        flow
    }

    /// The safety net for open files (see DESCRIPTOR_LOG_EVERY): looks at
    /// most once a second.
    fn watch_descriptors(&mut self) {
        let watch = &mut self.descriptors;
        if watch
            .checked_at
            .is_some_and(|at| self.now.duration_since(at) < Duration::from_secs(1))
        {
            return;
        }
        watch.checked_at = Some(self.now);
        let Some(count) = (self.count_descriptors)() else {
            return;
        };
        let limit = (self.descriptor_limit)();
        let due = match watch.logged {
            None => true,
            Some((logged, at)) => {
                count >= logged + DESCRIPTOR_JUMP
                    || self.now.duration_since(at) >= DESCRIPTOR_LOG_EVERY
            }
        };
        if due {
            watch.logged = Some((count, self.now));
            let of = limit.map_or(String::new(), |limit| format!(" of {limit}"));
            self.log.write(&format!("open files: {count}{of}"));
        }
        let Some(limit) = limit.filter(|limit| *limit > 0) else {
            return;
        };
        if !self.descriptors.warned && count * 100 > limit * DESCRIPTOR_WARN_PERCENT {
            self.descriptors.warned = true;
            self.log.write(&format!(
                "open files: {count} of {limit}: something in the tray is leaking them"
            ));
            (self.notify)(
                "Folding@home tray is leaking open files",
                &format!(
                    "It has {count} files open, of the {limit} it may have. Restarting the tray \
                     clears this: choose Close tray only, then start Folding@home Tray again \
                     from the application launcher. Please report it, with the debug log \
                     (Settings…, Debug log), at github.com/Monkeygamer2010/fah-cachyos/issues."
                ),
                "fah-tray-error",
            );
        }
    }

    /// For the debug log: an event kept the main loop busy for `time`, and
    /// nothing else was heard meanwhile.
    pub fn note_slow_pass(&self, event: &str, time: Duration) {
        self.log.write(&format!(
            "slow: the tray needed {:.1} s for one event ({event})",
            time.as_secs_f64()
        ));
    }

    /// Call when the main loop ends: closes the settings window, saves what
    /// the schedules remember and lets the fan thread put the fans back.
    pub fn finish(&mut self) {
        if let Some(window) = self.window.take() {
            window.stop.close();
            remove_window_files(&window.start);
            self.log.write("settings window closed: the tray quits");
        }
        self.save_memory(true);
        if let Some(fans) = self.fans.take() {
            let (done, wait) = mpsc::channel();
            if fans.send(ToFans::Quit(done)).is_ok() {
                match wait.recv_timeout(self.fan_quit_wait) {
                    Ok(lines) => {
                        for line in lines {
                            self.log.write(&format!("fans: {line}"));
                        }
                    }
                    Err(_) => self.log.write(
                        "fans: quitting: the fan thread did not say in time whether the fans \
                         are back",
                    ),
                }
            }
        }
    }

    /// Asks systemd whether the client starts at boot (and whether schedules
    /// run when logged out): at start-up, then every BOOT_CHECK_INTERVAL.
    /// The answers come back as events.
    fn check_boot_start_now_and_then(&mut self) {
        let due = match self.boot_checked_at {
            None => true,
            Some(at) => self.now.duration_since(at) >= BOOT_CHECK_INTERVAL,
        };
        if due {
            self.boot_checked_at = Some(self.now);
            (self.read_boot)(self.events.clone());
            // "Run schedules when logged out" too, the same way.
            (self.read_logged_out)(self.events.clone());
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
        // settings window while the monitor runs).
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
        // What was seen before the gap is out of date.
        self.last_reading.clear();
        self.gpu_problem = None;
        if let Some(auto_pause) = self.auto_pause.as_mut() {
            auto_pause.forget_readings();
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
                // Not "the GPU is free": without a pause to end, that would
                // end your choice to fold while a game runs. (A pause does
                // end after its delay, or it would last until NVML works.)
                if let Some(auto_pause) = self.auto_pause.as_mut()
                    && !auto_pause.holding_pause()
                {
                    return auto_pause.forget_readings();
                }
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
        self.carry_out_action(action)
    }

    /// Does what a menu item, the settings window or a question asked for.
    fn carry_out_action(&mut self, action: MenuAction) -> Flow {
        match action {
            MenuAction::WebControl => (self.open_url)(&self.web_url()),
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
                (self.run_service)(ServiceAction::Start, self.events.clone())
            }
            MenuAction::QuitAndStop => (self.run_service)(ServiceAction::Stop, self.events.clone()),
            MenuAction::CloseTray => return Flow::Quit,
            MenuAction::OpenSettingsWindow => self.open_settings_window(),
            MenuAction::Change(change) => self.change_setting(change),
            MenuAction::MeasureFans | MenuAction::StopMeasuringFans => self.on_fan_menu(action),
            MenuAction::OpenSettingsFile => self.open_settings_file(),
            MenuAction::OpenDebugLog => {
                if let Some(dir) = &self.paths.state_dir {
                    self.log.write("opening the debug log");
                    (self.open_url)(&debuglog::to_open(dir).display().to_string());
                }
            }
            MenuAction::DeleteDebugLog => self.delete_debug_log(),
            action => self.on_schedule_menu(action),
        }
        Flow::Continue
    }

    /// Opens the settings file in the text editor.
    fn open_settings_file(&mut self) {
        if let Some(path) = &self.paths.config_file {
            (self.open_url)(&path.display().to_string());
        }
    }

    /// "Delete debug log…", after the window asked first: deletes the log
    /// and its older copy (nothing else), and says so in a notification.
    /// With the debug log on, a new log starts at once.
    fn delete_debug_log(&mut self) {
        let Some(dir) = self.paths.state_dir.clone() else {
            return;
        };
        let deleted = debuglog::delete(&dir);
        let names = deleted.names.join(" and ");
        match deleted.problem {
            None => {
                let mut body = if deleted.names.is_empty() {
                    "There was no debug log to delete.".to_string()
                } else {
                    format!("Deleted {names} in {}.", dir.display())
                };
                // Said only once the new log really has its first line.
                if self.config.debug
                    && self
                        .log
                        .try_write("the debug log was deleted; a new log starts here")
                {
                    body.push_str(" Debug log is on, so a new log has started.");
                }
                (self.notify)("Debug log deleted", &body, "fah-tray-folding");
            }
            Some(problem) if deleted.names.is_empty() => {
                self.log
                    .write(&format!("the debug log was not deleted: {problem}"));
                (self.notify)("Debug log not deleted", &problem, "fah-tray-error");
            }
            // The log went, its older copy did not.
            Some(problem) => {
                self.log.write(&format!(
                    "the debug log was partly deleted ({names}): {problem}"
                ));
                (self.notify)(
                    "Debug log partly deleted",
                    &format!("Deleted {names}, but not {}: {problem}", debuglog::OLD_NAME),
                    "fah-tray-error",
                );
            }
        }
    }

    // --- The settings window ----------------------------------------------

    /// "Settings…": opens the settings window, or brings the open one to the
    /// front (there is only ever one). If it cannot open, a notification
    /// says why and the settings file opens instead, so the settings are
    /// never out of reach.
    fn open_settings_window(&mut self) {
        if let Some(window) = self.window.as_mut() {
            // The window sees the new number in its state file (written
            // after this event) and comes to the front.
            window.extras.raise += 1;
            self.log.write("settings window: brought to the front");
            return;
        }
        let Some(dir) = self.paths.runtime_dir.clone() else {
            return self.window_failed("there is no folder for its files (HOME is not set)");
        };
        if let Err(error) = fs::create_dir_all(&dir) {
            return self.window_failed(&format!("{}: {error}", dir.display()));
        }
        self.windows_opened += 1;
        let mut window = OpenWindow {
            start: Start::in_dir(self.windows_opened, &dir),
            stop: Stop::none(),
            extras: Extras::default(),
            written: String::new(),
        };
        // The window reads its first state as it starts.
        if let Err(problem) = self.write_window_state(&mut window) {
            return self.window_failed(&problem);
        }
        match (self.open_window)(&window.start, self.events.clone()) {
            Ok(stop) => {
                window.stop = stop;
                self.window = Some(window);
                self.log.write("opening the settings window");
                self.fans_are_watched(true);
            }
            Err(problem) => {
                remove_window_files(&window.start);
                self.window_failed(&problem);
            }
        }
    }

    /// The settings window did not open: say why, and open the settings
    /// file instead.
    fn window_failed(&mut self, problem: &str) {
        self.log
            .write(&format!("the settings window did not open: {problem}"));
        (self.notify)(
            "Settings window did not open",
            &format!(
                "{problem}\n\nThe settings file opens instead. The tray reads it again a \
                 second or two after you save it."
            ),
            "fah-tray-error",
        );
        self.open_settings_file();
    }

    /// What the settings window said.
    fn on_window(&mut self, id: u64, what: WindowEvent) {
        // Only the open window counts (not a late line from a closed one).
        let Some(window) = self.window.as_mut().filter(|window| window.start.id == id) else {
            return;
        };
        match what {
            WindowEvent::Opened => self.log.write("settings window open"),
            WindowEvent::Message(line) => {
                window.extras.handled += 1;
                let message = settings_window::read_message(&line.0, &self.fan_view);
                match message.result {
                    Ok(action) => {
                        window.extras.problems.remove(&message.field);
                        self.log
                            .write(&format!("you chose {action:?} in the settings window"));
                        self.carry_out_action(action);
                    }
                    Err(why) => {
                        self.log.write(&format!(
                            "not changed in the settings window ({}): {why}",
                            message.field
                        ));
                        window.extras.problems.insert(message.field, why);
                    }
                }
            }
            WindowEvent::Closed(problem) => {
                if let Some(window) = self.window.take() {
                    remove_window_files(&window.start);
                }
                self.fans_are_watched(false);
                match problem {
                    None => self.log.write("settings window closed"),
                    Some(problem) => self.window_failed(&problem),
                }
            }
        }
    }

    /// Writes the open window's state file again if what it shows changed.
    fn update_window(&mut self) {
        if let Some(mut window) = self.window.take() {
            if let Err(problem) = self.write_window_state(&mut window) {
                self.log
                    .write(&format!("settings window not updated: {problem}"));
            }
            self.window = Some(window);
        }
    }

    /// Writes `window`'s state file (settings_window::state_json) if it
    /// changed: to a temporary file first, then renamed, so the window
    /// never reads half a file.
    fn write_window_state(&self, window: &mut OpenWindow) -> Result<(), String> {
        let state_dir = self.paths.state_dir.as_deref();
        window.extras.log_exists = state_dir.is_some_and(debuglog::exists);
        window.extras.token_saved = self
            .paths
            .coolercontrol_token
            .as_deref()
            .is_some_and(Path::exists);
        let text = settings_window::state_json(&self.settings_view(), &window.extras);
        if text == window.written {
            return Ok(());
        }
        let path = &window.start.state_file;
        let temporary = path.with_extension("json.tmp");
        fs::write(&temporary, &text)
            .and_then(|()| fs::rename(&temporary, path))
            .map_err(|error| format!("{}: {error}", path.display()))?;
        window.written = text;
        Ok(())
    }

    // --- Fans ---------------------------------------------------------------

    /// "Measure now…" (after the warning) and "Stop measuring".
    fn on_fan_menu(&mut self, action: MenuAction) {
        let message = match action {
            MenuAction::MeasureFans => ToFans::Measure,
            _ => ToFans::StopMeasuring,
        };
        self.log.write(&format!("fans: {action:?}"));
        if let Some(fans) = &self.fans {
            let _ = fans.send(message);
        }
    }

    /// Tells the fan thread whether the settings window, which shows what
    /// the fans do, is open.
    fn fans_are_watched(&self, watched: bool) {
        if let Some(fans) = &self.fans {
            let _ = fans.send(ToFans::Watched(watched));
        }
    }

    /// Tells the fan thread what the client does and which window is open,
    /// when that changed.
    fn feed_fans(&mut self) {
        let Some(fans) = &self.fans else { return };
        let window = if self.schedule_problem.is_some() {
            None
        } else {
            let (zone, now) = self.schedule_time();
            timetable::wanted_at(&self.schedules, &*zone, now).map(|folding| WindowNow {
                fans: folding.fans,
                until: folding.fans_until,
                schedule: folding.fans_schedule,
            })
        };
        let input = FanInput {
            doing: self.summary().map(|summary| Doing::for_the_fans(&summary)),
            window,
            active: self.schedule_lock.is_some(),
        };
        if self.fan_input_sent.as_ref() == Some(&input) {
            return;
        }
        let clock = &self.clock;
        let time = |moment: i64| {
            let (_, minute) = localtime::local_day_and_minute(&LocalZone::now(), moment);
            clock.show(minute)
        };
        self.log.write(&format!(
            "fans: the tray tells the fan thread: {}",
            input.words(&time)
        ));
        let _ = fans.send(ToFans::Input(input.clone()));
        self.fan_input_sent = Some(input);
    }

    /// What the fan thread reported.
    fn on_fan_report(&mut self, report: FanReport) {
        for line in &report.log {
            self.log.write(&format!("fans: {line}"));
        }
        if let Some(notice) = &report.notice {
            (self.notify)(&notice.title, &notice.body, "fah-tray-error");
        }
        if report.ask_measure && !self.asked_to_measure {
            self.asked_to_measure = true;
            (self.confirm)(
                format!(
                    "The fans should go to a speed in RPM, but this laptop's fan speeds were \
                     not measured yet, so the tray does not know which level gives which \
                     speed.\n\n{}",
                    MEASURE_WARNING.trim_start_matches("Measure the fan speeds now?\n\n")
                ),
                "Measure",
                MenuAction::MeasureFans,
                self.events.clone(),
            );
        }
        self.fan_view = report.view;
        self.fan_line = report.line;
    }

    // --- Settings ---------------------------------------------------------

    /// A setting was changed in the settings window: use it now and save it.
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
        // Kept in a file of its own, never in the settings file.
        if let Change::CoolerControlToken(token) = &change {
            return self.save_coolercontrol_token(&token.0);
        }
        // With a broken settings file, saving would throw away what is in
        // it. Only "Reset to defaults" may replace it (the window greys out
        // everything else, so this is just a safety net).
        if self.config_problem.is_some() && change != Change::ResetToDefaults {
            self.log
                .write("not changed: the settings file has a mistake; fix or reset it first");
            return;
        }
        if change == Change::ResetToDefaults {
            self.config_problem = None;
        }
        let mut config = self.config.clone();
        settings::apply(&mut config, &change);
        self.use_config(config);
        self.save_config();
    }

    /// Reads the settings file again if it was saved by hand (or by another
    /// program) since the tray last read or wrote it, and uses it. A file
    /// with a mistake is not used: the defaults are, as at start-up, and
    /// nothing is saved over it until it is fixed or reset.
    fn reload_config_if_edited(&mut self) {
        let Some(path) = self.paths.config_file.clone() else {
            return;
        };
        let modified = file_stamp(&path);
        if modified.is_none() || modified == self.config_modified {
            return;
        }
        self.config_modified = modified;
        // A file that cannot be read (not UTF-8 text, say) counts as a
        // mistake too: nothing is saved over it until it is fixed or reset.
        let (config, problem) = match fs::read_to_string(&path) {
            Ok(text) => match config::parse(&text) {
                Ok(config) => (config, None),
                Err(error) => (Config::default(), Some(config::short_problem(&error))),
            },
            Err(error) => (Config::default(), Some(config::read_problem(&error))),
        };
        if problem.is_none() && self.config_problem.is_none() && config == self.config {
            return;
        }
        self.config_problem = problem.clone();
        self.use_config(config);
        self.log.write(&match problem {
            Some(problem) => {
                format!("the settings file has a mistake, so the defaults are in use: {problem}")
            }
            None => "the settings file was changed: read again".to_string(),
        });
    }

    /// Saves CoolerControl's access token where only you can read it.
    fn save_coolercontrol_token(&mut self, token: &str) {
        let Some(path) = self.paths.coolercontrol_token.clone() else {
            return;
        };
        match crate::fans::coolercontrol::save_token(&path, token) {
            Ok(()) => self.log.write("CoolerControl access token saved"),
            Err(error) => (self.notify)(
                "Access token not saved",
                &format!("{}: {error}", path.display()),
                "fah-tray-error",
            ),
        }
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
            // Said in the log that stops, or in the one that starts.
            if !self.config.debug {
                self.log.write("debug log turned off");
            }
            self.log = DebugLog::new(self.paths.state_dir.clone(), self.config.debug);
            if self.config.debug {
                self.log.write("debug log turned on");
                if let Some(fans) = &self.fans {
                    let _ = fans.send(ToFans::LogStarted);
                }
            }
        }
        if old.fan_settings() != self.config.fan_settings()
            && let Some(fans) = &self.fans
        {
            let settings = self.config.fan_settings();
            self.log.write(&format!(
                "fans: the tray tells the fan thread: {}",
                settings.words()
            ));
            let _ = fans.send(ToFans::Settings(settings));
        }
    }

    /// Writes the settings file. A failure is shown as a notification.
    fn save_config(&mut self) {
        let Some(path) = self.paths.config_file.clone() else {
            return;
        };
        let saved = config::save(&self.config, &path);
        // The tray's own change is not an edit by hand.
        self.config_modified = file_stamp(&path);
        match saved {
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
        self.log.write(&format!(
            "start at login: {}",
            if desktop::autostart_enabled(path) {
                "on"
            } else {
                "off"
            }
        ));
    }

    /// What the settings window shows.
    fn settings_view(&self) -> SettingsView {
        // The programs in the last reading that auto-pause does not ignore
        // yet, each name once, by name: a row must not change places under
        // the mouse.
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
        using_gpu.sort();

        let auto_pause_unavailable = match self.gpu {
            GpuMonitor::NoNvidiaGpu => Some("no NVIDIA GPU found".to_string()),
            _ => None,
        };
        SettingsView {
            config: self.config.clone(),
            auto_pause_unavailable,
            file_problem: self.config_problem.clone(),
            using_gpu,
            autostart: (self.paths.autostart_file.as_deref())
                .is_some_and(desktop::autostart_enabled),
            boot_start: self.boot_start.clone(),
            fans: self.fan_view.clone(),
        }
    }

    // --- Schedules ---------------------------------------------------------

    /// A click in the Schedule menu.
    fn on_schedule_menu(&mut self, action: MenuAction) {
        let edits = matches!(
            action,
            MenuAction::SchedulesOn(_)
                | MenuAction::ScheduleOn { .. }
                | MenuAction::DeleteSchedule { .. }
                | MenuAction::AddPreset(_)
                | MenuAction::IfMissed(_)
        );
        if edits && !self.may_save_schedules() {
            return;
        }
        let mut new = self.schedules.clone();
        match action {
            MenuAction::SchedulesOn(on) => new.on = on,
            MenuAction::ScheduleOn { index, name, on } => match find(&mut new, index, &name) {
                Some(schedule) => schedule.on = on,
                None => return,
            },
            MenuAction::EditSchedule { index, name } => {
                if let Some(schedule) = find(&mut new, index, &name).cloned() {
                    self.open_editor(Target::Edit { index, name }, schedule);
                }
                return;
            }
            MenuAction::AskDeleteSchedule { index, name } => {
                let question = format!("Delete the schedule \u{201c}{name}\u{201d}?");
                let delete = MenuAction::DeleteSchedule { index, name };
                return (self.confirm)(question, "Delete", delete, self.events.clone());
            }
            MenuAction::DeleteSchedule { index, name } => {
                if find(&mut new, index, &name).is_none() {
                    return;
                }
                self.delete_schedule(&mut new, index);
            }
            MenuAction::AddSchedule => {
                return self.open_editor(Target::Add, editor::new_schedule());
            }
            MenuAction::AddPreset(preset) => {
                let mut schedule = preset_schedule(preset);
                // Clicked twice: once is enough, whatever name it has now.
                let same = |old: &Schedule| {
                    let name = schedule.name.clone();
                    Schedule {
                        name,
                        ..old.clone()
                    } == schedule
                };
                if !new.list.iter().any(same) {
                    schedule.name = schedule::free_name(schedule.name, &new.list);
                    new.list.push(schedule);
                }
                new.on = true;
            }
            MenuAction::FoldUntil => {
                return self.open_editor(Target::Until, editor::new_schedule());
            }
            MenuAction::IfMissed(choice) => new.if_missed = choice,
            MenuAction::OpenScheduleFile => {
                if let Some(path) = self.paths.schedule_file.clone() {
                    if !path.exists() && self.schedule_problem.is_none() {
                        self.save_schedules();
                    }
                    (self.open_url)(&path.display().to_string());
                }
                return;
            }
            MenuAction::AskResetSchedules => {
                let question = "Start over without schedules? The schedule file is replaced \
                                with an empty one, and what is in it now is lost."
                    .to_string();
                let reset = MenuAction::ResetSchedules;
                return (self.confirm)(question, "Start over", reset, self.events.clone());
            }
            MenuAction::ResetSchedules => {
                self.schedule_problem = None;
                self.memory.pending = None;
                new = Schedules::default();
            }
            MenuAction::RunWhenLoggedOut(on) => {
                self.log.write(&format!(
                    "turning \"run schedules when logged out\" {}",
                    if on { "on" } else { "off" }
                ));
                let undo_linger = self.memory.linger_by_tray;
                return (self.switch_logged_out)(on, undo_linger, self.events.clone());
            }
            // The other menu items are handled in on_menu.
            _ => return,
        }
        self.use_schedules(new);
    }

    /// Takes the schedule at `index` out of `new`, together with an end of it
    /// that still waits.
    fn delete_schedule(&mut self, new: &mut Schedules, index: usize) {
        let (zone, _) = self.schedule_time();
        scheduler::edited_in_the_tray(&mut self.memory, new, &*zone, index, None);
        new.list.remove(index);
    }

    /// To ask before every change that is saved to the schedule file: reads
    /// it again if you changed it by hand just now. False while it has a
    /// mistake: saving would throw away what is in it. Then you are told.
    fn may_save_schedules(&mut self) -> bool {
        let (zone, now) = self.schedule_time();
        self.reload_schedules_if_edited(&*zone, now);
        let Some(problem) = &self.schedule_problem else {
            return true;
        };
        self.log
            .write("not changed: the schedule file has a mistake; fix it or start over");
        (self.notify)(
            "The schedule file has a mistake",
            &format!("{problem}. Nothing was changed: fix the file first."),
            "fah-tray-error",
        );
        false
    }

    /// Starts using `new` schedules after an edit in the menu or editor,
    /// and saves them (see `may_save_schedules`). What they want now takes
    /// effect at once (see scheduler::schedules_edited).
    fn use_schedules(&mut self, new: Schedules) {
        let (zone, now) = self.schedule_time();
        scheduler::schedules_edited(&mut self.memory, &self.schedules, &new, &*zone, now);
        self.schedules = new;
        self.save_schedules();
        self.check_schedules_now = true;
    }

    /// Opens the schedule editor for `target`, showing `schedule`.
    fn open_editor(&mut self, target: Target, schedule: Schedule) {
        if self.schedule_problem.is_some() {
            return;
        }
        if self.editor_open {
            (self.notify)(
                "The schedule editor is already open",
                "Save or cancel it first.",
                "fah-tray-folding",
            );
            return;
        }
        let editing = match &target {
            Target::Edit { index, .. } => Some(*index),
            _ => None,
        };
        // The other schedules that are on, to warn about overlaps.
        let others = (self.schedules.list.iter().enumerate())
            .filter(|(index, other)| other.on && Some(*index) != editing)
            .map(|(_, other)| other.clone())
            .collect();
        let (zone, now) = self.schedule_time();
        let (today, now_minute) = localtime::local_day_and_minute(&*zone, now);
        let request = Request {
            target,
            schedule,
            others,
            clock: self.clock.clone(),
            today,
            now_minute,
            fans: editor::EditorFans {
                general: self.config.fans_while_folding,
                top_rpm: self.fan_view.top_rpm,
                percent_only: self.fan_view.no_rpm.is_some(),
            },
        };
        self.log.write("opening the schedule editor");
        self.editor_open = true;
        (self.open_editor)(
            request,
            self.paths.cause_cache.clone(),
            self.paths.state_dir.clone(),
            self.events.clone(),
        );
    }

    /// The editor closed: uses the schedule saved in it, if any.
    fn on_editor_done(
        &mut self,
        target: Target,
        result: Result<Option<Schedule>, String>,
        causes: Vec<String>,
    ) {
        self.editor_open = false;
        // The editor asked the server for the list of causes.
        if !causes.is_empty() && causes != self.causes {
            self.causes = causes;
            // A cause the file uses may be known now: read it again.
            if self.schedule_problem.is_some() {
                self.schedule_modified = None;
            }
        }
        let mut schedule = match result {
            Ok(Some(schedule)) => schedule,
            Ok(None) => return self.log.write("schedule editor closed without saving"),
            Err(problem) => {
                self.log
                    .write(&format!("schedule editor problem: {problem}"));
                return (self.notify)("Schedule not saved", &problem, "fah-tray-error");
            }
        };
        self.log.write(&format!(
            "schedule \"{}\" saved in the editor",
            schedule.name
        ));
        if !self.may_save_schedules() {
            return;
        }
        let mut new = self.schedules.clone();
        match target {
            Target::Add => {
                schedule.name = schedule::free_name(schedule.name, &new.list);
                new.list.push(schedule);
                new.on = true;
            }
            Target::Until => {
                // Earlier "Fold until" schedules that have run are replaced,
                // so they do not pile up in the menu.
                for index in (0..new.list.len()).rev() {
                    let old = &new.list[index];
                    if old.date.is_some() && !old.on && old.name.starts_with("Fold until ") {
                        self.delete_schedule(&mut new, index);
                    }
                }
                schedule.name = schedule::free_name(schedule.name, &new.list);
                new.list.push(schedule);
                new.on = true;
            }
            Target::Edit { index, name } => {
                // Deleted or renamed meanwhile (by hand): keep the edit.
                let found = find(&mut new, index, &name).is_some();
                let at = if found { index } else { new.list.len() };
                if found {
                    new.list.remove(index);
                }
                schedule.name = schedule::free_name(schedule.name, &new.list);
                if found {
                    let (zone, _) = self.schedule_time();
                    let new_name = Some(schedule.name.as_str());
                    let old = &self.schedules;
                    scheduler::edited_in_the_tray(&mut self.memory, old, &*zone, index, new_name);
                }
                new.list.insert(at, schedule);
            }
        }
        self.use_schedules(new);
    }

    /// Checks the schedules (once a second) and does what they want.
    fn check_schedules(&mut self) {
        if !self.have_schedule_lock() {
            return;
        }
        let (zone, now) = self.schedule_time();
        let client = self.client_for_schedules();
        let client_changed = client.is_some() != self.client_at_last_check;
        if self.memory.last_checked == Some(now) && !self.check_schedules_now && !client_changed {
            return;
        }
        self.check_schedules_now = false;
        self.client_at_last_check = client.is_some();
        self.reload_schedules_if_edited(&*zone, now);

        // What the background runner did while you were logged out.
        for report in std::mem::take(&mut self.memory.reports) {
            (self.notify)("Missed schedule", &report, "fah-tray-folding");
        }
        if self.schedule_problem.is_some() {
            return; // Everything waits until the mistake is fixed.
        }
        let situation = Situation {
            zone: &*zone,
            clock: &self.clock,
            now,
            client: client.as_ref(),
            causes: &self.causes,
            can_ask: true,
        };
        let outcome = scheduler::check(&mut self.memory, &mut self.schedules, &situation);
        self.carry_out(outcome);
    }

    /// True once the tray holds the schedule lock; tries to take it if not.
    /// The background runner holds it for a moment once a minute when
    /// "Run schedules when logged out" is on; the tray then tries again at
    /// the next event. On taking it, the tray reads what the schedules
    /// remember, which the runner may have changed.
    fn have_schedule_lock(&mut self) -> bool {
        if self.schedule_lock.is_some() {
            return true;
        }
        let Some(lock) = (self.take_schedule_lock)() else {
            if !self.waiting_for_lock {
                self.waiting_for_lock = true;
                self.log
                    .write("the background runner is checking the schedules; waiting for it");
            }
            return false;
        };
        self.schedule_lock = Some(lock);
        self.waiting_for_lock = false;
        if let Some(dir) = &self.paths.state_dir {
            // An edit made while the runner was still at it counts.
            let edited = self.memory.pending.take();
            let linger = self.memory.linger_by_tray;
            self.memory = scheduler::load_memory(&dir.join(MEMORY_FILE));
            self.saved_memory = self.memory.clone();
            self.memory.pending = edited.or(self.memory.pending.take());
            self.memory.linger_by_tray |= linger;
        }
        // The runner may have changed the schedule file too.
        self.schedule_modified = None;
        self.log
            .write("checking the schedules (holding the schedule lock)");
        true
    }

    /// Turning "Run schedules when logged out" on or off has finished.
    fn logged_out_switched(&mut self, switched: Switched) {
        match switched.linger {
            Some(true) => self.log.write("lingering turned on"),
            Some(false) => self.log.write("lingering turned off again"),
            None => {}
        }
        if let Some(linger) = switched.linger {
            // Remembered so that turning it off undoes only what we did.
            self.memory.linger_by_tray = linger;
            self.save_memory(true);
        }
        if let Some(problem) = switched.problem {
            self.log.write(&format!(
                "run schedules when logged out not changed: {problem}"
            ));
            (self.notify)(
                "Run schedules when logged out: not changed",
                &problem,
                "fah-tray-error",
            );
        }
        self.logged_out = switched.now;
    }

    /// Reads the schedule file again if it was changed by hand.
    fn reload_schedules_if_edited(&mut self, zone: &dyn Zone, now: i64) {
        let Some(path) = self.paths.schedule_file.clone() else {
            return;
        };
        let modified = file_stamp(&path);
        if modified == self.schedule_modified {
            return;
        }
        self.schedule_modified = modified;
        match schedule::load(&path, &self.causes) {
            Ok(new) => {
                self.log.write("the schedule file was changed: read again");
                scheduler::schedules_edited(&mut self.memory, &self.schedules, &new, zone, now);
                self.schedules = new;
                self.schedule_problem = None;
            }
            // Not used, but the last good schedules are kept to compare with
            // once the mistake is fixed.
            Err(problem) => {
                self.log
                    .write(&format!("the schedule file has a mistake: {problem}"));
                self.schedule_problem = Some(problem);
            }
        }
    }

    /// Carries out what a check (or an answer) decided.
    fn carry_out(&mut self, outcome: Outcome) {
        let acted = !outcome.steps.is_empty();
        for step in outcome.steps {
            match step {
                Step::Do(act) => self.scheduled(act),
                Step::SetCause(cause) => {
                    self.log
                        .write(&format!("schedule: setting the cause to {cause}"));
                    // Fails only if the WebSocket thread has died.
                    let _ = self.commands.send(Command::Cause(cause));
                }
                Step::Ask(question) => {
                    self.log
                        .write(&format!("asking about a missed change: {}", question.text));
                    (self.ask_missed)(question, self.events.clone());
                }
                // Always shown, even with notifications turned off: it
                // explains a change you did not see happen.
                Step::Report(report) => {
                    self.log.write(&report);
                    (self.notify)("Missed schedule", &report, "fah-tray-folding");
                }
            }
        }
        if outcome.schedules_changed {
            self.log
                .write("a one-time schedule has run: switched off (or deleted)");
            self.save_schedules();
        }
        self.save_memory(acted);
    }

    /// Tells the client to fold, finish or pause for a schedule. Auto-pause
    /// for games still wins inside a window: while it holds a pause, a
    /// window's start does not fold (folding resumes when the GPU is free),
    /// and a Finish waits for that resume.
    fn scheduled(&mut self, act: Act) {
        let Some(summary) = self.summary() else {
            return;
        };
        let auto_paused = self
            .auto_pause
            .as_ref()
            .is_some_and(AutoPause::holding_pause);
        self.log.write(&format!(
            "schedule: {}{}",
            act.verb(),
            if auto_paused {
                " (auto-pause holds a pause)"
            } else {
                ""
            }
        ));
        match act {
            Act::Fold if auto_paused => {
                // A Finish from before no longer applies after the resume.
                self.set_finishing_of_our_groups(false);
                // The groups that auto-pause does not hold fold now.
                for group in summary.groups {
                    if !self
                        .paused_groups
                        .iter()
                        .any(|ours| ours.name == group.name)
                    {
                        self.send(FoldState::Fold, Some(group.name));
                    }
                }
            }
            Act::Fold => {
                if let Some(auto_pause) = self.auto_pause.as_mut()
                    && summary.all_paused()
                {
                    auto_pause.scheduled_fold();
                }
                self.resume_failed = false;
                self.send(FoldState::Fold, None);
            }
            Act::Pause => {
                // Like Pause in the menu: the pause is not auto-pause's.
                if let Some(auto_pause) = self.auto_pause.as_mut() {
                    auto_pause.user_paused();
                }
                self.paused_groups.clear();
                self.resuming = None;
                self.resume_failed = false;
                self.send(FoldState::Pause, None);
            }
            Act::Finish => {
                // Auto-pause folds its groups again later; they finish then.
                if auto_paused {
                    self.set_finishing_of_our_groups(true);
                }
                // A paused client has nothing to finish (Finish in the menu
                // folds first; a schedule does not).
                if !summary.all_paused() {
                    self.send(FoldState::Finish, None);
                }
            }
        }
    }

    /// Sets whether the groups auto-pause paused (or is resuming) finish
    /// their work unit once they fold again.
    fn set_finishing_of_our_groups(&mut self, finishing: bool) {
        for group in &mut self.paused_groups {
            group.finishing = finishing;
        }
        if let Some(resuming) = self.resuming.as_mut() {
            for group in &mut resuming.groups {
                group.finishing = finishing;
            }
        }
    }

    /// What the client does; `None` while it is not running.
    fn client_now(&self) -> Option<ClientNow> {
        self.summary().map(|summary| ClientNow {
            doing: Doing::of(&summary),
            cause: summary.cause.clone(),
        })
    }

    /// The client as the schedules see it. The groups that auto-pause has
    /// paused (or is resuming) count as folding, or finishing: they go on
    /// once the game is done. The others count as what they are.
    fn client_for_schedules(&self) -> Option<ClientNow> {
        let mut summary = self.summary()?;
        let resuming = self.resuming.iter().flat_map(|resuming| &resuming.groups);
        for ours in self.paused_groups.iter().chain(resuming) {
            for group in &mut summary.groups {
                if group.name == ours.name {
                    group.paused = false;
                    group.finishing |= ours.finishing;
                }
            }
        }
        Some(ClientNow {
            doing: Doing::of(&summary),
            cause: summary.cause.clone(),
        })
    }

    /// The time zone and time for schedules.
    fn schedule_time(&self) -> (Box<dyn Zone>, i64) {
        match self.test_time {
            Some(now) => (Box::new(Utc), now),
            None => (Box::new(LocalZone::now()), localtime::now_utc()),
        }
    }

    /// The tooltip line about schedules, if any, and the "Next: ..." line
    /// of the Schedule menu.
    fn describe_schedules(&self) -> (Option<String>, String) {
        if let Some(problem) = &self.schedule_problem {
            let line = format!("Schedules not used: the schedule file has a mistake ({problem})");
            return (Some(line), String::new());
        }
        if !self.schedules.on {
            return (None, "Schedules are off".to_string());
        }
        let (zone, now) = self.schedule_time();
        let zone = &*zone;
        let when = |utc: i64| localtime::show_when(zone, &self.clock, utc, now);
        let next = timetable::next_change(&self.schedules, zone, now);
        let next_line = match &next {
            Some(change) => format!(
                "Next: {}",
                change_words(change.kind, &change.cause, when(change.at))
            ),
            None if self.schedules.list.iter().any(|schedule| schedule.on) => {
                "Next: nothing within a week".to_string()
            }
            None => "Next: nothing (no schedule is on)".to_string(),
        };

        let client = self.client_now();
        let line = match timetable::wanted_at(&self.schedules, zone, now) {
            Some(folding) => {
                let cause = match &folding.cause {
                    Some(cause) => format!(" for {}", causes::friendly_name(cause)),
                    None => String::new(),
                };
                let until = match folding.until {
                    Some(until) => format!("until {}", when(until)),
                    None => "around the clock".to_string(),
                };
                let auto_paused = self
                    .auto_pause
                    .as_ref()
                    .is_some_and(AutoPause::holding_pause);
                match &client {
                    None => format!(
                        "Scheduled to fold {until}, but the client is not running \
                         (schedules never start it)"
                    ),
                    Some(client) if client.doing == Doing::Paused && !auto_paused => {
                        format!("Scheduled to fold {until}, but paused: choose Fold to go on")
                    }
                    Some(_) if folding.until.is_some() => format!(
                        "Scheduled: folding{cause} {until}, then {}",
                        folding.then.name()
                    ),
                    Some(_) => format!("Scheduled: folding{cause} {until}"),
                }
            }
            None => match (&next, &client) {
                (Some(change), Some(_)) if change.kind == ChangeKind::Start => {
                    format!("Scheduled: next fold at {}", when(change.at))
                }
                (Some(change), None) if change.kind == ChangeKind::Start => format!(
                    "Scheduled: next fold at {}, if the client is running then",
                    when(change.at)
                ),
                _ => return (None, next_line),
            },
        };
        (Some(line), next_line)
    }

    /// Writes the schedule file. A failure is shown as a notification.
    fn save_schedules(&mut self) {
        let Some(path) = self.paths.schedule_file.clone() else {
            return;
        };
        match schedule::save(&self.schedules, &path) {
            Ok(()) => {
                // Our own change, not one by hand.
                self.schedule_modified = file_stamp(&path);
                self.log.write("schedules saved");
            }
            Err(error) => {
                self.log
                    .write(&format!("cannot save the schedules: {error}"));
                (self.notify)(
                    "Schedules not saved",
                    &format!("{}: {error}", path.display()),
                    "fah-tray-error",
                );
            }
        }
    }

    /// Saves what the schedules remember: at once when something changed
    /// or `now` is true, otherwise at most every MEMORY_SAVE_INTERVAL.
    fn save_memory(&mut self, now: bool) {
        let Some(dir) = &self.paths.state_dir else {
            return;
        };
        // Without the lock, the runner is the one that writes it.
        if self.memory == self.saved_memory || self.schedule_lock.is_none() {
            return;
        }
        let mut without_the_time = self.memory.clone();
        without_the_time.last_checked = self.saved_memory.last_checked;
        let due = self
            .memory_saved_at
            .is_none_or(|at| self.now.duration_since(at) >= MEMORY_SAVE_INTERVAL);
        if without_the_time == self.saved_memory && !now && !due {
            return;
        }
        if let Err(error) = scheduler::save_memory(&self.memory, &dir.join(MEMORY_FILE)) {
            self.log
                .write(&format!("cannot save what the schedules remember: {error}"));
        }
        self.saved_memory = self.memory.clone();
        self.memory_saved_at = Some(self.now);
    }

    /// What the Schedule submenu shows; `next` is its "Next: ..." line.
    fn schedule_view(&self, next: String) -> ScheduleView {
        let list = (self.schedules.list.iter())
            .map(|schedule| ScheduleLine {
                name: schedule.name.clone(),
                on: schedule.on,
                summary: schedule.summary(&self.clock),
                cause: match &schedule.cause {
                    Some(cause) => format!("Cause: {}", causes::friendly_name(cause)),
                    None => "Cause: your usual one".to_string(),
                },
                fans: schedule.fans.words(self.config.fans_while_folding),
            })
            .collect();
        let presets = [Preset::EveryDay, Preset::Weekdays]
            .into_iter()
            .map(|preset| (preset, preset_words(preset, &self.clock)))
            .collect();
        ScheduleView {
            on: self.schedules.on,
            file_problem: self.schedule_problem.clone(),
            list,
            next,
            if_missed: self.schedules.if_missed,
            presets,
            logged_out: self.logged_out.clone(),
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
        let _ = self.commands.send(Command::State { state, group });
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
        let (schedule_line, next) = self.describe_schedules();
        view.lines.extend(schedule_line);
        let clock = &self.clock;
        let time = |moment: i64| {
            let (_, minute) = localtime::local_day_and_minute(&LocalZone::now(), moment);
            clock.show(minute)
        };
        view.lines.extend(self.fan_line.text(&time));
        if let Some((note, at)) = &self.note
            && self.now.duration_since(*at) < NOTE_TIME
        {
            view.lines.push(note.clone());
        }
        if let Some(problem) = &self.config_problem {
            view.lines
                .push(format!("Settings not used, defaults instead ({problem})"));
        }
        view.measuring = self.fan_view.measuring.is_some();
        view.schedules = self.schedule_view(next);
        view
    }

    /// The view without the lines about the fans and the settings file, and
    /// without the Schedule menu.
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
                measuring: false,
                schedules: ScheduleView::default(),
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
        // What the client waits for without saying so (waits.rs).
        lines.extend(summary.waits.iter().cloned());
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
            measuring: false,
            schedules: ScheduleView::default(),
        }
    }
}

/// When a file was last changed, its size and its inode number. File times
/// only move every few milliseconds, so a file saved twice in a row can
/// keep its time; the size or the inode (a new one for each file an editor
/// writes and renames into place) then still shows the change.
type FileStamp = (SystemTime, u64, u64);

fn file_stamp(path: &Path) -> Option<FileStamp> {
    use std::os::unix::fs::MetadataExt;
    let data = fs::metadata(path).ok()?;
    Some((data.modified().ok()?, data.len(), data.ino()))
}

/// Deletes the settings window's two files once it is closed.
fn remove_window_files(start: &Start) {
    let _ = fs::remove_file(&start.state_file);
    let _ = fs::remove_file(&start.qml_file);
}

/// Reads the schedule file, creating it (with no schedules) if it does not
/// exist yet, so "Open schedule file" has something to open. On a mistake
/// no schedule is used, and the mistake is returned for the menu.
fn load_schedules(path: Option<&Path>, causes: &[String]) -> (Schedules, Option<String>) {
    let Some(path) = path else {
        return (Schedules::default(), None);
    };
    if !path.exists() {
        let schedules = Schedules::default();
        if let Err(error) = schedule::save(&schedules, path) {
            eprintln!("fah-tray: cannot create {}: {error}", path.display());
        }
        return (schedules, None);
    }
    match schedule::load(path, causes) {
        Ok(schedules) => (schedules, None),
        Err(problem) => {
            eprintln!(
                "fah-tray: {}: {problem}; no schedule is used",
                path.display()
            );
            (not_used(), Some(problem))
        }
    }
}

/// The schedules while the file has a mistake: none, and switched off.
fn not_used() -> Schedules {
    Schedules {
        on: false,
        ..Schedules::default()
    }
}

/// The schedule at `index` if it is still called `name` (the menu may have
/// been built before the list changed).
fn find<'a>(schedules: &'a mut Schedules, index: usize, name: &str) -> Option<&'a mut Schedule> {
    schedules
        .list
        .get_mut(index)
        .filter(|schedule| schedule.name == name)
}

/// The ready-made schedules of the Schedule menu.
fn preset_schedule(preset: Preset) -> Schedule {
    let (name, days) = match preset {
        Preset::EveryDay => ("Every day", &Weekday::ALL[..]),
        Preset::Weekdays => ("Weekdays", &Weekday::ALL[..5]),
    };
    Schedule {
        name: name.to_string(),
        days: days.to_vec(),
        ..editor::new_schedule()
    }
}

/// A ready-made schedule in words: "Every day, 6:00 AM to 11:00 PM, then
/// Finish", "Weekdays only, ...".
fn preset_words(preset: Preset, clock: &Clock) -> String {
    let words = preset_schedule(preset).summary(clock);
    match preset {
        Preset::Weekdays => words.replacen("Weekdays", "Weekdays only", 1),
        Preset::EveryDay => words,
    }
}

/// A scheduled change in words, for "Next: ...": "start folding at 6:00 AM
/// tomorrow", "Finish at 11:00 PM", "switch to Cancer at 3:00 PM".
fn change_words(kind: ChangeKind, cause: &Option<String>, when: String) -> String {
    let cause_name = match cause {
        Some(cause) => causes::friendly_name(cause),
        None => "your usual cause".to_string(),
    };
    match kind {
        ChangeKind::Start if cause.is_some() => format!("start folding for {cause_name} at {when}"),
        ChangeKind::Start => format!("start folding at {when}"),
        ChangeKind::Cause => format!("switch to {cause_name} at {when}"),
        ChangeKind::End(action) => format!("{} at {when}", action.name()),
        ChangeKind::CauseOnly => format!("a change at {when}"),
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

    thread_local! {
        /// The settings windows opened by `record_window_open`, and the
        /// files and web pages opened by `record_browser`.
        static WINDOWS: std::cell::RefCell<Vec<Start>> = const { std::cell::RefCell::new(Vec::new()) };
        static BROWSED: std::cell::RefCell<Vec<String>> = const { std::cell::RefCell::new(Vec::new()) };
    }

    /// Instead of running qml6: notes which window would open.
    fn record_window_open(start: &Start, _events: Sender<Event>) -> Result<Stop, String> {
        WINDOWS.with(|windows| windows.borrow_mut().push(start.clone()));
        Ok(Stop::none())
    }

    fn record_browser(url: &str) {
        BROWSED.with(|browsed| browsed.borrow_mut().push(url.to_string()));
    }

    /// Instead of asking systemd: notes that it was asked.
    fn record_boot_read(_events: Sender<Event>) {
        BOOT_CALLS.with(|calls| calls.borrow_mut().push("read".to_string()));
    }

    /// Instead of running systemctl enable/disable: notes what was asked.
    fn record_boot_change(on: bool, _events: Sender<Event>) {
        let call = if on { "enable" } else { "disable" };
        BOOT_CALLS.with(|calls| calls.borrow_mut().push(call.to_string()));
    }

    fn no_logged_out_read(_events: Sender<Event>) {}

    /// Instead of systemctl and loginctl: notes what was asked.
    fn record_logged_out_switch(on: bool, undo_linger: bool, _events: Sender<Event>) {
        let call = format!("logged out {on}, undo linger {undo_linger}");
        BOOT_CALLS.with(|calls| calls.borrow_mut().push(call));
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
        let (gpu_control, gpu_control_receiver) = mpsc::channel();
        let (app, commands, _events) = test_app(config, GpuMonitor::Running(gpu_control), paths);
        (app, commands, gpu_control_receiver)
    }

    /// The only way the tests make an App (never `App::new` directly).
    /// Everything that would reach the real system is swapped for a stub:
    /// notifications, dialogs, the schedule editor and its questions,
    /// systemd (starting at boot, running schedules when logged out,
    /// starting and stopping the client), the schedule lock, the browser,
    /// the battery marker in /run and the GPU. `paths` says where files go:
    /// `Paths::default()` keeps none, `paths_in` keeps them in a test
    /// directory. Returns the App, what it sends to the client, and the
    /// events its threads send back.
    ///
    /// A test that hands an App the real thing again, or builds one any
    /// other way, depends on the machine it runs on. A test that missed
    /// one stub once failed in package builds on computers without the
    /// tray installed, whenever the real systemd's answer ("the timer is
    /// not installed") arrived before the GPU reading it waited for.
    fn test_app(
        config: Config,
        gpu: GpuMonitor,
        paths: Paths,
    ) -> (App, Receiver<Command>, Receiver<Event>) {
        let (commands, command_receiver) = mpsc::channel();
        let (events, event_receiver) = mpsc::channel();
        let mut app = App::new(config, commands, events, gpu, paths);
        app.notify = no_notification;
        app.open_window = record_window_open;
        app.count_descriptors = || Some(20);
        app.descriptor_limit = || Some(1024);
        app.read_boot = record_boot_read;
        app.change_boot = record_boot_change;
        app.open_editor = record_editor;
        app.ask_missed = record_question;
        app.confirm = record_confirm;
        app.take_schedule_lock = ScheduleLock::for_tests;
        app.read_logged_out = no_logged_out_read;
        app.switch_logged_out = record_logged_out_switch;
        app.read_gpu = no_gpu_in_use;
        app.open_url = no_browser;
        app.run_service = no_systemctl;
        app.start_fans = record_fans_start;
        app.fan_quit_wait = Duration::ZERO;
        // An empty path never exists: never "stopped on battery", whatever
        // the machine running the tests is doing.
        app.battery_marker = PathBuf::new();
        (app, command_receiver, event_receiver)
    }

    thread_local! {
        /// What the App sent to the fan thread (which tests never start).
        static FAN_MESSAGES: std::cell::RefCell<Option<Receiver<ToFans>>> =
            const { std::cell::RefCell::new(None) };
    }

    /// Instead of starting the fan thread: keeps what would reach it.
    fn record_fans_start(
        _places: Places,
        _settings: FanSettings,
        _events: Sender<Event>,
    ) -> Option<Sender<ToFans>> {
        let (sender, receiver) = mpsc::channel();
        FAN_MESSAGES.with(|messages| *messages.borrow_mut() = Some(receiver));
        Some(sender)
    }

    /// The messages sent to the fan thread since the last call.
    fn fan_messages() -> Vec<ToFans> {
        FAN_MESSAGES.with(|messages| {
            messages
                .borrow()
                .as_ref()
                .map(|receiver| receiver.try_iter().collect())
                .unwrap_or_default()
        })
    }

    /// Instead of reading the GPU: nothing uses it.
    fn no_gpu_in_use() -> Result<Vec<GpuProcess>, String> {
        Ok(Vec::new())
    }

    /// Instead of xdg-open.
    fn no_browser(_url: &str) {}

    /// Instead of systemctl start/stop fah-client.
    fn no_systemctl(_action: ServiceAction, _events: Sender<Event>) {}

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
        Command::State {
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
            vec![Command::State {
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
            vec![Command::State {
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
        let states: Vec<FoldState> = sent(&commands).iter().filter_map(|c| c.state()).collect();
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
        let states: Vec<FoldState> = sent(&commands).iter().filter_map(|c| c.state()).collect();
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
    fn a_failed_reading_is_not_a_free_gpu() {
        // You choose to fold while a game runs: no new pause until the GPU
        // was free once.
        let dir = TempDir::new("failed-reading");
        let (mut app, commands, _control) = app_with_files(Config::default(), &dir);
        let start = Instant::now();
        let game = || gpu(&[("hl2_linux", 60)]);
        for second in [0, 2, 4, 6] {
            app.handle_at(game(), start + secs(second));
        }
        pause_takes_effect(&mut app);
        app.handle_at(Event::Menu(MenuAction::Fold), start + secs(8));
        client_reports_paused(&mut app, false);
        sent(&commands);

        app.handle_at(Event::Gpu(Err("it hung".to_string())), start + secs(10));
        for second in [12, 14, 16, 18, 20] {
            app.handle_at(game(), start + secs(second));
        }
        assert_eq!(sent(&commands), vec![], "your choice still counts");
        // Free once: from then on a game pauses again.
        app.handle_at(gpu(&[]), start + secs(22));
        for second in [24, 26, 28, 30] {
            app.handle_at(game(), start + secs(second));
        }
        assert_eq!(sent(&commands), vec![command(FoldState::Pause, "")]);
    }

    #[test]
    fn readings_from_before_a_gap_are_forgotten() {
        let dir = TempDir::new("reading-gap");
        let (mut app, commands, _control) = app_with_files(Config::default(), &dir);
        let start = Instant::now();
        app.handle_at(gpu(&[("firefox", 5)]), start);
        app.handle_at(Event::Gpu(Err("it hung".to_string())), start + secs(2));
        // The work unit ends: readings stop, and nothing old is shown.
        change(&mut app, json!(["units", 0, "gpus", []]));
        assert_eq!(app.settings_view().using_gpu, vec![]);
        assert_eq!(auto_pause_line(&app), "");
        // The reading that was under way comes in late: a browser is busy.
        app.handle_at(gpu(&[("firefox", 20)]), start + secs(4));
        // The next one starts an hour later. The browser being busy just
        // then is one reading, not an hour: no pause.
        move_unit_to_nvidia(&mut app);
        app.handle_at(gpu(&[("firefox", 20)]), start + secs(3600));
        assert_eq!(sent(&commands), vec![]);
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
        let states: Vec<FoldState> = commands.try_iter().filter_map(|c| c.state()).collect();
        assert_eq!(states, vec![FoldState::Pause, FoldState::Fold]);
        // Until the client reports folding again, nothing needs the GPU.
        assert_eq!(control.try_iter().collect::<Vec<_>>(), vec![false]);
    }

    #[test]
    fn the_tooltip_says_what_the_client_waits_for() {
        // A real client 8.5.6 that was told to fold while a GPU it cannot
        // use is ticked: it shows no unit, no error, and gets no work.
        let all: serde_json::Value =
            serde_json::from_str(include_str!("testdata/fah-client-8.5.6-waits.json")).unwrap();
        let (mut app, _commands, _control) = new_app(Config::default(), None);
        connect(
            &mut app,
            all["moments"]["waiting_for_gpu_after_fold"]["state"].clone(),
        );
        assert_eq!(
            app.view().lines,
            vec![
                "Waiting for work".to_string(),
                "Waiting for GPU gpu:01:00.0, which the client cannot use: no new work \
                 until the client restarts or the GPU is unticked in Web Control"
                    .to_string(),
            ]
        );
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
        let (mut app, _commands, _events) =
            test_app(Config::default(), GpuMonitor::NoNvidiaGpu, Paths::default());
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
        let (mut app, _commands, _events) =
            test_app(config, GpuMonitor::NoNvidiaGpu, Paths::default());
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

    #[test]
    fn schedules_see_a_group_that_folds_beside_an_auto_paused_one() {
        // The group "gpu" finishes, and auto-pause has paused both. Then you
        // fold the other one, without Finish: a missed Finish is not done yet.
        let t = Instant::now();
        let (mut app, _commands, _control) = app_with_gpu_control(1);
        change(
            &mut app,
            json!(["groups", "gpu", {"config": {"paused": false, "finish": true}}]),
        );
        app.handle_at(gpu(&[("steam", 50)]), t);
        change(&mut app, json!(["groups", "", "config", "paused", true]));
        change(&mut app, json!(["groups", "gpu", "config", "paused", true]));
        app.handle_at(gpu(&[("steam", 50)]), t + secs(2));
        change(&mut app, json!(["groups", "", "config", "paused", false]));
        app.handle_at(gpu(&[("steam", 50)]), t + secs(4));
        let doing = |app: &App| app.client_for_schedules().unwrap().doing;
        assert_eq!(doing(&app), Doing::Folding);
        // Both finish now: that is one for all.
        change(&mut app, json!(["groups", "", "config", "finish", true]));
        assert_eq!(doing(&app), Doing::Finishing);
    }

    #[test]
    fn an_edit_made_while_the_runner_holds_the_lock_counts() {
        let dir = TempDir::new("brk-lock-edit");
        let paths = paths_in(&dir);
        schedule::save(
            &Schedules::default(),
            paths.schedule_file.as_deref().unwrap(),
        )
        .unwrap();
        let (mut app, commands, _control) = new_app_with(quick_config(), paths);
        app.take_schedule_lock = lock_taken;
        app.test_time = Some(monday(10, 0));
        let recording: serde_json::Value = serde_json::from_str(RECORDING).unwrap();
        connect(&mut app, recording["initial"].clone()); // paused
        sent(&commands);
        // You add "Every day, 6 AM to 11 PM" just after logging in, while the
        // runner still holds the lock (now up to 20 s for the fans).
        app.handle(Event::Menu(MenuAction::AddPreset(Preset::EveryDay)));
        tick_at(&mut app, monday(10, 0) + 1);
        app.take_schedule_lock = ScheduleLock::for_tests;
        tick_at(&mut app, monday(10, 0) + 2);
        tick_at(&mut app, monday(10, 0) + 3);
        assert_eq!(states(&commands), vec![to_all(FoldState::Fold)]);
    }

    #[test]
    fn quitting_before_the_lock_keeps_what_the_runner_remembers() {
        let dir = TempDir::new("brk-lock-quit");
        let paths = paths_in(&dir);
        schedule::save(&every_day(), paths.schedule_file.as_deref().unwrap()).unwrap();
        let memory = Memory {
            last_checked: Some(monday(9, 59)),
            cause_before: Some("any".into()),
            cause_set: Some("cancer".into()),
            linger_by_tray: true,
            reports: vec!["Missed the 6:00 AM start: folding now".into()],
            ..Memory::default()
        };
        remembered(&dir, &memory);
        let (mut app, _commands, _control) = new_app_with(quick_config(), paths.clone());
        app.take_schedule_lock = lock_taken;
        app.test_time = Some(monday(10, 0));
        let recording: serde_json::Value = serde_json::from_str(RECORDING).unwrap();
        connect(&mut app, recording["initial"].clone());
        // An edit that covers now, then log out before the runner is done.
        app.handle(Event::Menu(MenuAction::SchedulesOn(false)));
        app.handle(Event::Menu(MenuAction::SchedulesOn(true)));
        app.finish();
        let after = scheduler::load_memory(&paths.state_dir.unwrap().join(MEMORY_FILE));
        assert!(
            after.linger_by_tray && after.cause_set.is_some() && !after.reports.is_empty(),
            "{after:?}"
        );
    }

    #[test]
    fn a_mistake_for_a_moment_does_not_answer_a_question() {
        let dir = TempDir::new("brk-mistake-ask");
        let paths = paths_in(&dir);
        schedule::save(&every_day(), paths.schedule_file.as_deref().unwrap()).unwrap();
        remembered(
            &dir,
            &Memory {
                last_checked: Some(monday(5, 0)),
                ..Memory::default()
            },
        );
        let (mut app, commands) = scheduled_app(&dir, &every_day(), monday(7, 0), PAUSED);
        tick_at(&mut app, monday(7, 0) + 1);
        assert_eq!(QUESTIONS.with(|list| list.take()).len(), 1);
        // A typo in the file, put right a minute later. The question is open.
        let file = paths.schedule_file.unwrap();
        let good = std::fs::read_to_string(&file).unwrap();
        std::fs::write(&file, format!("{good}\nx")).unwrap();
        tick_at(&mut app, monday(7, 1));
        std::fs::write(&file, good).unwrap();
        tick_at(&mut app, monday(7, 2));
        assert_eq!(states(&commands), vec![], "folds without your answer");
    }

    #[test]
    fn a_mistake_for_a_moment_does_not_undo_your_pause() {
        let dir = TempDir::new("brk-mistake-pause");
        let (mut app, commands) = scheduled_app(&dir, &every_day(), monday(10, 0), PAUSED);
        tick_at(&mut app, monday(10, 1));
        assert_eq!(states(&commands), vec![]);
        let file = paths_in(&dir).schedule_file.unwrap();
        let good = std::fs::read_to_string(&file).unwrap();
        std::fs::write(&file, format!("{good}\nx")).unwrap();
        tick_at(&mut app, monday(10, 2));
        std::fs::write(&file, good).unwrap();
        tick_at(&mut app, monday(10, 3));
        assert_eq!(states(&commands), vec![], "folds although you paused");
    }

    #[test]
    fn an_end_during_a_mistake_is_missed_not_lost() {
        let dir = TempDir::new("brk-mistake-end");
        let (mut app, commands) = scheduled_app(&dir, &every_day(), monday(22, 50), FOLDING);
        tick_at(&mut app, monday(22, 51));
        let file = paths_in(&dir).schedule_file.unwrap();
        let good = std::fs::read_to_string(&file).unwrap();
        std::fs::write(&file, format!("{good}\nx")).unwrap();
        tick_at(&mut app, monday(22, 58));
        tick_at(&mut app, monday(23, 0));
        std::fs::write(&file, good).unwrap();
        tick_at(&mut app, monday(23, 3));
        tick_at(&mut app, monday(23, 4));
        // Made, or asked about as missed: but not nothing at all.
        let asked = QUESTIONS.with(|list| list.take()).len();
        assert_eq!(states(&commands).len() + asked, 1);
    }

    #[test]
    fn switching_a_schedule_off_does_not_undo_your_pause() {
        let dir = TempDir::new("brk-off-folds");
        let mut all = every_day();
        let mut b = repeating("Cancer", &Weekday::ALL, &[window("12:00", "18:00")]);
        b.cause = Some("cancer".into());
        all.list.push(b);
        let (mut app, commands) = scheduled_app(&dir, &all, monday(13, 0), PAUSED);
        tick_at(&mut app, monday(13, 1));
        assert_eq!(states(&commands), vec![]);
        app.handle(Event::Menu(MenuAction::ScheduleOn {
            index: 1,
            name: "Cancer".into(),
            on: false,
        }));
        tick_at(&mut app, monday(13, 2));
        assert_eq!(states(&commands), vec![], "folds although you paused");
    }

    fn two_groups_one_held(default_paused: bool) -> (App, Receiver<Command>, Instant) {
        let t = Instant::now();
        let (mut app, commands, _control) = app_with_gpu_control(1);
        if default_paused {
            change(&mut app, json!(["groups", "", "config", "paused", true]));
        }
        change(
            &mut app,
            json!(["groups", "gpu", {"config": {"paused": false, "finish": false}}]),
        );
        app.handle_at(gpu(&[]), t);
        app.handle_at(gpu(&[("steam", 50)]), t);
        if !default_paused {
            change(&mut app, json!(["groups", "", "config", "paused", true]));
        }
        change(&mut app, json!(["groups", "gpu", "config", "paused", true]));
        app.handle_at(gpu(&[("steam", 50)]), t + secs(2));
        (app, commands, t)
    }

    #[test]
    fn a_finish_set_during_our_pause_counts_for_the_schedules() {
        let (mut app, _commands, t) = two_groups_one_held(true);
        // Finish, in Web Control, while the game runs: resume() keeps it.
        change(&mut app, json!(["groups", "gpu", "config", "finish", true]));
        app.handle_at(gpu(&[("steam", 50)]), t + secs(4));
        assert_eq!(app.client_for_schedules().unwrap().doing, Doing::Finishing);
    }

    #[test]
    fn a_window_start_folds_the_groups_auto_pause_does_not_hold() {
        let (mut app, commands, t) = two_groups_one_held(true);
        sent(&commands);
        app.scheduled(Act::Fold); // a window starts while the game runs
        app.handle_at(gpu(&[]), t + secs(6));
        let sent = sent(&commands);
        assert!(
            sent.contains(&command(FoldState::Fold, "")) || sent.contains(&to_all(FoldState::Fold)),
            "{sent:?}"
        );
    }

    #[test]
    fn schedules_see_a_deleted_group_a_resume_and_your_pause() {
        let (mut app, _commands, t) = two_groups_one_held(false);
        let doing = |app: &App| app.client_for_schedules().unwrap().doing;
        assert_eq!(doing(&app), Doing::Folding);
        // "gpu" is deleted: the default group is still ours.
        change(&mut app, json!(["groups", "gpu", null]));
        assert_eq!(doing(&app), Doing::Folding);
        // The game ends; the client does not follow at once.
        app.handle_at(gpu(&[]), t + secs(6));
        assert_eq!(doing(&app), Doing::Folding, "resuming");
        app.handle_at(ping(), t + secs(20));
        assert_eq!(doing(&app), Doing::Folding, "second try");
        app.handle_at(Event::Menu(MenuAction::Pause), t + secs(21));
        assert_eq!(doing(&app), Doing::Paused, "you paused");
    }

    #[test]
    fn a_finishing_group_we_hold_or_resume_counts_as_finishing() {
        let t = Instant::now();
        let (mut app, _commands, _control) = app_with_gpu_control(1);
        let doing = |app: &App| app.client_for_schedules().unwrap().doing;
        change(&mut app, json!(["groups", "", "config", "finish", true]));
        app.handle_at(gpu(&[("steam", 50)]), t);
        // Our pause arrives; the client forgets the Finish, the tray does not.
        change(&mut app, json!(["groups", "", "config", "finish", false]));
        change(&mut app, json!(["groups", "", "config", "paused", true]));
        assert_eq!(doing(&app), Doing::Finishing, "held");
        app.handle_at(gpu(&[]), t + secs(6));
        assert_eq!(doing(&app), Doing::Finishing, "resuming, not folding yet");
        app.handle_at(ping(), t + secs(20));
        assert_eq!(doing(&app), Doing::Finishing, "second try");
    }

    #[test]
    fn a_mistake_for_a_moment_does_not_lose_your_answer() {
        let dir = TempDir::new("mistake-answer");
        let last = Memory {
            last_checked: Some(monday(22, 0)),
            ..Memory::default()
        };
        remembered(&dir, &last);
        let (mut app, commands) = scheduled_app(&dir, &every_day(), monday(23, 30), FOLDING);
        tick_at(&mut app, monday(23, 30) + 1);
        let questions = QUESTIONS.with(|list| list.take());
        assert_eq!(questions.len(), 1);
        let file = paths_in(&dir).schedule_file.unwrap();
        let good = fs::read_to_string(&file).unwrap();
        fs::write(&file, format!("{good}\nx")).unwrap();
        tick_at(&mut app, monday(23, 31));
        fs::write(&file, good).unwrap();
        tick_at(&mut app, monday(23, 32));
        // The question is still on the screen; you choose Apply.
        bodies();
        app.handle(Event::MissedAnswer {
            at: questions[0].at,
            act: questions[0].act,
            choice: Some(IfMissed::Apply),
        });
        assert_eq!(
            (states(&commands), bodies().len()),
            (vec![to_all(FoldState::Finish)], 1)
        );
    }

    /// The evenings' Finish is missed (the computer slept), and the tray
    /// asks: returns the app and the question's moment.
    fn asked_about_a_missed_end(
        dir: &TempDir,
        schedules: &Schedules,
    ) -> (App, Receiver<Command>, i64) {
        let last = Memory {
            last_checked: Some(monday(22, 0)),
            ..Memory::default()
        };
        remembered(dir, &last);
        let (mut app, commands) = scheduled_app(dir, schedules, monday(23, 30), FOLDING);
        tick_at(&mut app, monday(23, 30) + 1);
        let questions = QUESTIONS.with(|list| list.take());
        assert_eq!(questions.len(), 1);
        bodies();
        (app, commands, questions[0].at)
    }

    #[test]
    fn nothing_is_saved_over_a_schedule_file_with_a_mistake() {
        // 7 December, once.
        let date = Date::parse("2026-12-07").unwrap();
        let once = only(once("Once", date, &[window("18:00", "23:00")]));
        type Do = fn(&mut App, i64);
        let ways: [(&str, Do); 4] = [
            ("Skip", |app, at| {
                app.handle(Event::MissedAnswer {
                    at,
                    act: Act::Finish,
                    choice: Some(IfMissed::Skip),
                });
            }),
            ("the menu", |app, _| {
                app.handle(Event::Menu(MenuAction::SchedulesOn(false)));
            }),
            ("a ready-made one", |app, _| {
                app.handle(Event::Menu(MenuAction::AddPreset(Preset::EveryDay)));
            }),
            ("the editor", |app, _| {
                app.handle(Event::EditorDone {
                    target: Target::Add,
                    result: Ok(Some(evenings())),
                    causes: vec![],
                });
            }),
        ];
        for (what, act) in ways {
            // Seen by a check already, or broken just now.
            for seen in [true, false] {
                let dir = TempDir::new(&format!("mistake-{}-{seen}", what.replace(' ', "-")));
                let (mut app, _commands, at) = asked_about_a_missed_end(&dir, &once);
                let file = paths_in(&dir).schedule_file.unwrap();
                let broken = format!("{}\nx", fs::read_to_string(&file).unwrap());
                fs::write(&file, &broken).unwrap();
                if seen {
                    tick_at(&mut app, monday(23, 31));
                }
                bodies();
                act(&mut app, at);
                let kept = fs::read_to_string(&file).unwrap() == broken;
                assert!(kept, "{what}, seen {seen}: the file was replaced");
                assert_eq!(bodies().len(), 1, "{what}, seen {seen}: and you are told");
                // Once it is repaired, the question comes again.
                fs::write(&file, broken.trim_end_matches("\nx")).unwrap();
                tick_at(&mut app, monday(23, 32));
                let again = QUESTIONS.with(|list| list.take()).len();
                assert_eq!(again, usize::from(what == "Skip"), "{what}, seen {seen}");
            }
        }
    }

    #[test]
    fn a_button_never_does_something_else_than_it_says() {
        let dir = TempDir::new("other-action");
        let mut schedule = evenings();
        schedule.end_action = EndAction::Pause;
        let (mut app, commands, at) = asked_about_a_missed_end(&dir, &only(schedule.clone()));
        // The button says "Apply (pause)"; then the schedule is changed.
        schedule.end_action = EndAction::Finish;
        let target = Target::Edit {
            index: 0,
            name: schedule.name.clone(),
        };
        app.handle(Event::EditorDone {
            target,
            result: Ok(Some(schedule)),
            causes: vec![],
        });
        tick_at(&mut app, monday(23, 31));
        let apply = |act| Event::MissedAnswer {
            at,
            act,
            choice: Some(IfMissed::Apply),
        };
        app.handle(apply(Act::Pause));
        tick_at(&mut app, monday(23, 32));
        assert_eq!(states(&commands), vec![], "not what the button said");
        let questions = QUESTIONS.with(|list| list.take());
        assert_eq!(questions.len(), 1, "asked again");
        assert_eq!(questions[0].act, Act::Finish);
        app.handle(apply(Act::Finish));
        assert_eq!(states(&commands), vec![to_all(FoldState::Finish)]);
    }

    #[test]
    fn a_waiting_end_follows_its_schedule_through_edits_in_the_tray() {
        type Edit = fn(&mut App);
        let edit = |schedule: Schedule| Event::EditorDone {
            target: Target::Edit {
                index: 0,
                name: "Evenings".to_string(),
            },
            result: Ok(Some(schedule)),
            causes: vec![],
        };
        fn add(app: &mut App, name: &str) {
            let mut schedule = evenings();
            schedule.name = name.to_string();
            schedule.windows = vec![window("06:00", "07:00")];
            app.handle(Event::EditorDone {
                target: Target::Add,
                result: Ok(Some(schedule)),
                causes: vec![],
            });
        }
        fn delete(app: &mut App) {
            app.handle(Event::Menu(MenuAction::DeleteSchedule {
                index: 0,
                name: "Evenings".to_string(),
            }));
        }
        let cases: [(&str, Edit, bool); 4] = [
            ("new name and times at once", |_| {}, true),
            ("deleted", delete, false),
            (
                "deleted, and a new one with its name",
                |app| {
                    delete(app);
                    add(app, "Evenings");
                },
                false,
            ),
            ("another one added", |app| add(app, "Mornings"), true),
        ];
        for (what, change, counts) in cases {
            for crash in [false, true] {
                let dir = TempDir::new(&format!("follows-{}-{crash}", what.replace(' ', "-")));
                let schedules = only(evenings());
                let (mut app, _commands) = scheduled_app(&dir, &schedules, monday(22, 58), FOLDING);
                tick_at(&mut app, monday(22, 59));
                let client = app.state.to_json();
                app.handle(Event::ClientDisconnected); // on battery, say
                tick_at(&mut app, monday(23, 0));
                tick_at(&mut app, monday(23, 5));
                if what.starts_with("new name") {
                    let mut new = evenings();
                    new.name = "Nights".to_string();
                    new.windows = vec![window("18:00", "22:30")];
                    app.handle(edit(new));
                }
                change(&mut app);
                let (mut app, commands) = if crash {
                    drop(app);
                    let schedules = saved_schedules(&dir);
                    scheduled_app(&dir, &schedules, monday(23, 30), FOLDING)
                } else {
                    connect(&mut app, client);
                    (app, _commands)
                };
                tick_at(&mut app, monday(23, 31));
                let expected = if counts {
                    vec![to_all(FoldState::Finish)]
                } else {
                    vec![]
                };
                assert_eq!(states(&commands), expected, "{what}, crash {crash}");
            }
        }
    }

    /// Everything in `schedules` ends at 23:00 while the client is away: that
    /// end waits. Returns the client's state too, to connect it again.
    fn an_end_waits(
        dir: &TempDir,
        schedules: &Schedules,
    ) -> (App, Receiver<Command>, serde_json::Value) {
        let (mut app, commands) = scheduled_app(dir, schedules, monday(22, 58), FOLDING);
        tick_at(&mut app, monday(22, 59));
        let client = app.state.to_json();
        app.handle(Event::ClientDisconnected);
        tick_at(&mut app, monday(23, 0));
        tick_at(&mut app, monday(23, 5));
        states(&commands);
        (app, commands, client)
    }

    #[test]
    fn a_deleted_schedule_s_end_does_not_go_to_a_new_one() {
        // The new one ends at the same time of day, as every ready-made one.
        let dir = TempDir::new("deleted-new-one");
        let (mut app, commands, client) = an_end_waits(&dir, &every_day());
        app.handle(Event::Menu(MenuAction::DeleteSchedule {
            index: 0,
            name: "Every day".to_string(),
        }));
        tick_at(&mut app, monday(23, 6));
        app.handle(Event::Menu(MenuAction::AddPreset(Preset::Weekdays)));
        connect(&mut app, client);
        tick_at(&mut app, monday(23, 30));
        assert_eq!(states(&commands), vec![], "its end was dropped");
    }

    #[test]
    fn a_waiting_end_stays_with_its_own_schedule_beside_another_one() {
        // Both end at 23:00; the first one's Finish counts.
        let mut late = repeating("Late", &Weekday::ALL, &[window("20:00", "23:00")]);
        late.end_action = EndAction::Pause;
        let mut schedules = only(evenings());
        schedules.list.push(late);
        let edit_first = |app: &mut App| {
            let mut new = evenings();
            new.windows = vec![window("18:00", "22:30")];
            app.handle(Event::EditorDone {
                target: Target::Edit {
                    index: 0,
                    name: "Evenings".to_string(),
                },
                result: Ok(Some(new)),
                causes: vec![],
            });
        };
        let delete = |app: &mut App, index: usize, name: &str| {
            let name = name.to_string();
            app.handle(Event::Menu(MenuAction::DeleteSchedule { index, name }));
        };
        for what in ["new times", "new times, other deleted", "deleted"] {
            let dir = TempDir::new(&format!("two-ends-{}", what.replace(' ', "-")));
            let (mut app, commands, client) = an_end_waits(&dir, &schedules);
            match what {
                "deleted" => delete(&mut app, 0, "Evenings"),
                _ => edit_first(&mut app),
            }
            if what.ends_with("other deleted") {
                delete(&mut app, 1, "Late");
            }
            connect(&mut app, client);
            tick_at(&mut app, monday(23, 30));
            // With the first one deleted, the other one's end is still due.
            let expected = match what {
                "deleted" => FoldState::Pause,
                _ => FoldState::Finish,
            };
            assert_eq!(states(&commands), vec![to_all(expected)], "{what}");
        }
    }

    #[test]
    fn an_answer_while_the_client_is_stopped_is_not_lost() {
        let dir = TempDir::new("answer-stopped");
        let last = Memory {
            last_checked: Some(monday(22, 0)),
            ..Memory::default()
        };
        remembered(&dir, &last);
        let (mut app, commands) = scheduled_app(&dir, &every_day(), monday(23, 30), FOLDING);
        tick_at(&mut app, monday(23, 30) + 1);
        let at = QUESTIONS.with(|list| list.take())[0].at;
        let client = app.state.to_json();
        app.handle(Event::ClientDisconnected); // on battery, say
        bodies();
        app.handle(Event::MissedAnswer {
            at,
            act: Act::Finish,
            choice: Some(IfMissed::Apply),
        });
        connect(&mut app, client);
        tick_at(&mut app, monday(23, 32));
        // Finished now, or asked again: but not nothing at all.
        let asked = QUESTIONS.with(|list| list.take()).len();
        assert_eq!(states(&commands).len() + bodies().len() + asked, 1);
    }

    #[test]
    fn another_cause_in_the_editor_does_not_undo_your_pause() {
        let dir = TempDir::new("cause-edit");
        let (mut app, commands) = scheduled_app(&dir, &every_day(), monday(10, 0), PAUSED);
        tick_at(&mut app, monday(10, 1));
        sent(&commands);
        let mut schedule = every_day().list.remove(0);
        let target = Target::Edit {
            index: 0,
            name: schedule.name.clone(),
        };
        schedule.cause = Some("cancer".to_string());
        app.handle(Event::EditorDone {
            target,
            result: Ok(Some(schedule)),
            causes: vec![],
        });
        tick_at(&mut app, monday(10, 2));
        assert_eq!(states(&commands), vec![], "folds although you paused");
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
            .filter(|command| command.state() == Some(FoldState::Fold))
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
        let states: Vec<FoldState> = sent(&commands).iter().filter_map(|c| c.state()).collect();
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
    fn the_coolercontrol_token_never_reaches_the_debug_log() {
        let dir = TempDir::new("token-log");
        let config = Config {
            debug: true,
            ..Config::default()
        };
        let (mut app, _commands, _events) = new_app_with(config, paths_in(&dir));
        let token = "cc-token-1234567890abcdef";
        // As the settings window sends it.
        app.handle(Event::Menu(MenuAction::OpenSettingsWindow));
        let id = WINDOWS.with(|windows| windows.take())[0].id;
        app.handle(window_line(
            id,
            &format!(r#"{{"coolercontrol_token":"{token}"}}"#),
        ));
        app.finish();
        let saved = std::fs::read_to_string(dir.0.join("config/fah-tray/coolercontrol-token"));
        assert_eq!(saved.unwrap().trim(), token);
        let log = std::fs::read_to_string(dir.0.join("state/debug.log")).unwrap();
        assert!(log.contains("CoolerControl access token saved"), "{log}");
        assert!(log.contains("<hidden>"), "{log}");
        assert!(!log.contains(token), "{log}");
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
            // The readings of the last 10 s: at 0, 2, 4 and 6 s.
            "not counted: steamwebhelper 20% (above the threshold in only 1 of the last 4 readings)",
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

    // --- Settings ----------------------------------------------------------

    /// Every file in `dir`: the settings file, the state directory (pause
    /// file, debug log) and the autostart file.
    fn paths_in(dir: &TempDir) -> Paths {
        Paths {
            config_file: Some(dir.0.join("config/fah-tray/config.toml")),
            state_dir: Some(dir.0.join("state")),
            autostart_file: Some(dir.0.join("config/autostart/fah-tray.desktop")),
            schedule_file: Some(dir.0.join("config/fah-tray/schedule.toml")),
            cause_cache: Some(dir.0.join("cache/fah-tray/causes.json")),
            coolercontrol_token: Some(dir.0.join("config/fah-tray/coolercontrol-token")),
            runtime_dir: Some(dir.0.join("run")),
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

    /// A settings change, as the main loop gets it from the settings window
    /// once checked.
    fn setting(change: Change) -> Event {
        Event::Menu(MenuAction::Change(change))
    }

    /// What the settings file in `dir` says now.
    fn saved_config(dir: &TempDir) -> Config {
        let text = std::fs::read_to_string(paths_in(dir).config_file.unwrap()).unwrap();
        config::parse(&text).unwrap()
    }

    thread_local! {
        /// The titles of the notifications shown by `record_notification`,
        /// and what they said.
        static SHOWN: std::cell::RefCell<Vec<String>> = const { std::cell::RefCell::new(Vec::new()) };
        static BODIES: std::cell::RefCell<Vec<String>> = const { std::cell::RefCell::new(Vec::new()) };
    }

    fn record_notification(title: &str, body: &str, _icon: &str) {
        SHOWN.with(|shown| shown.borrow_mut().push(title.to_string()));
        BODIES.with(|bodies| bodies.borrow_mut().push(body.to_string()));
    }

    /// The notifications shown since the last call.
    fn shown() -> Vec<String> {
        BODIES.with(|bodies| bodies.take());
        SHOWN.with(|shown| shown.take())
    }

    /// What the notifications since the last call said.
    fn bodies() -> Vec<String> {
        SHOWN.with(|shown| shown.take());
        BODIES.with(|bodies| bodies.take())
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
        assert_eq!(app.settings_view().config.gpu_threshold_percent, 60);
    }

    #[test]
    fn ignoring_the_program_that_holds_the_pause() {
        let dir = TempDir::new("ignore");
        let (mut app, commands, _control) = app_with_files(quick_config(), &dir);
        app.handle(gpu(&[("steam", 50), ("mpv", 3)]));
        pause_takes_effect(&mut app);
        // "Programs using the GPU now" lists the last reading, by name.
        assert_eq!(
            app.settings_view().using_gpu,
            vec![("mpv".to_string(), 3), ("steam".to_string(), 50)]
        );
        app.handle(setting(Change::AddIgnored("steam".to_string())));
        assert_eq!(app.settings_view().using_gpu, vec![("mpv".to_string(), 3)]);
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
        let (mut app, _commands, events) =
            test_app(config, GpuMonitor::NotStarted, Paths::default());
        let recording: serde_json::Value = serde_json::from_str(RECORDING).unwrap();
        connect(&mut app, recording["initial"].clone());
        for message in recording["steps"][0]["received"].as_array().unwrap() {
            app.handle(Event::ClientMessage(message.clone()));
        }
        move_unit_to_nvidia(&mut app);
        assert!(matches!(app.gpu, GpuMonitor::NotStarted));

        app.handle(setting(Change::Switch(Switch::AutoPause, true)));
        assert!(matches!(app.gpu, GpuMonitor::Running(_)));
        // The monitor thread now reads the GPU (with test_app's stand-in
        // reader). Other events may come first: skip them, for up to 5 s.
        let deadline = Instant::now() + Duration::from_secs(5);
        let reading = loop {
            match events.recv_timeout(deadline.saturating_duration_since(Instant::now())) {
                Ok(Event::Gpu(reading)) => break Some(reading),
                Ok(_) => continue,
                Err(_) => break None,
            }
        };
        assert_eq!(reading, Some(Ok(Vec::new())));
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

        assert!(app.settings_view().autostart);
        app.handle(setting(Change::Switch(Switch::Autostart, false)));
        assert!(!app.settings_view().autostart);
        let autostart = paths_in(&dir).autostart_file.unwrap();
        assert!(
            std::fs::read_to_string(&autostart)
                .unwrap()
                .contains("Hidden=true")
        );
        app.handle(setting(Change::Switch(Switch::Autostart, true)));
        assert!(app.settings_view().autostart);
        assert!(!autostart.exists());
        // Turned off in System Settings meanwhile: the window says so too.
        std::fs::write(&autostart, "[Desktop Entry]\nHidden=true\n").unwrap();
        assert!(!app.settings_view().autostart);
    }

    #[test]
    fn the_debug_log_says_when_it_is_turned_off_and_on() {
        let dir = TempDir::new("debug-off-on");
        let config = Config {
            debug: true,
            ..quick_config()
        };
        let (mut app, _commands, _control) = app_with_files(config, &dir);
        let log = dir.0.join("state/debug.log");
        let text = || std::fs::read_to_string(&log).unwrap();
        // Off: its last line says so, then nothing more is written.
        app.handle(setting(Change::Switch(Switch::Debug, false)));
        let last = text().lines().last().unwrap().to_string();
        assert!(last.ends_with("  debug log turned off"), "{last}");
        let length = text().len();
        app.handle(setting(Change::Switch(Switch::Notifications, false)));
        assert_eq!(text().len(), length);
        // On again: "turned on" once, after "turned off".
        app.handle(setting(Change::Switch(Switch::Debug, true)));
        let turned: Vec<String> = text()
            .lines()
            .filter(|line| line.contains("debug log turned"))
            .map(|line| line.split("  ").last().unwrap().to_string())
            .collect();
        assert_eq!(turned, ["debug log turned off", "debug log turned on"]);
    }

    #[test]
    fn a_broken_settings_file_is_only_replaced_by_reset() {
        let dir = TempDir::new("reset");
        let (mut app, _commands, _control) = app_with_files(quick_config(), &dir);
        let file = paths_in(&dir).config_file.unwrap();
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        // Broken while the tray runs: read at the next event, the defaults
        // are used, as at start-up.
        std::fs::write(&file, "gpu_threshold_percent = 8.5\n").unwrap();
        app.handle(Event::Tick);
        let problem = "line 1: invalid type: floating point `8.5`, expected u32";
        assert_eq!(app.settings_view().file_problem, Some(problem.to_string()));
        assert_eq!(app.settings_view().config, Config::default());

        // Starting at login is not kept in that file: it still changes.
        app.handle(setting(Change::Switch(Switch::Autostart, false)));
        assert!(!app.settings_view().autostart);

        // Other changes would throw the file away: refused.
        app.handle(setting(Change::Number(Number::Sustain, 10)));
        assert_eq!(
            std::fs::read_to_string(&file).unwrap(),
            "gpu_threshold_percent = 8.5\n"
        );
        assert_eq!(app.settings_view().config.sustain_seconds, 5);

        app.handle(setting(Change::ResetToDefaults));
        assert_eq!(saved_config(&dir), Config::default());
        assert_eq!(app.settings_view().config, Config::default());
        assert_eq!(app.settings_view().file_problem, None);
        assert!(
            !app.view()
                .lines
                .iter()
                .any(|l| l.starts_with("Settings not used"))
        );
    }

    /// A line the settings window printed (after FAH-TRAY-CHANGE).
    fn window_line(id: u64, text: &str) -> Event {
        Event::SettingsWindow {
            id,
            what: WindowEvent::Message(settings_window::RawLine(text.to_string())),
        }
    }

    /// What the open settings window's state file says.
    fn window_state(app: &App) -> serde_json::Value {
        let window = app.window.as_ref().expect("the window is open");
        let text = std::fs::read_to_string(&window.start.state_file).unwrap();
        serde_json::from_str(&text).unwrap()
    }

    #[test]
    fn the_settings_window_opens_once_and_comes_to_the_front() {
        let dir = TempDir::new("window-once");
        let (mut app, _commands, _control) = app_with_files(quick_config(), &dir);
        WINDOWS.with(|windows| windows.take());
        app.handle(Event::Menu(MenuAction::OpenSettingsWindow));
        let opened = WINDOWS.with(|windows| windows.take());
        assert_eq!(opened, [Start::in_dir(1, &dir.0.join("run"))]);
        // Its state file is there before it starts, with the settings.
        let state = window_state(&app);
        assert_eq!(state["raise"], 0);
        assert_eq!(state["auto_pause"]["numbers"][1]["value"], "0");

        // "Settings…" again: no second window, the open one comes forward.
        app.handle(Event::Menu(MenuAction::OpenSettingsWindow));
        assert!(WINDOWS.with(|windows| windows.take()).is_empty());
        assert_eq!(window_state(&app)["raise"], 1);

        // Closed: its files go; the next one is a new window.
        app.handle(Event::SettingsWindow {
            id: 1,
            what: WindowEvent::Closed(None),
        });
        assert!(app.window.is_none());
        assert!(!opened[0].state_file.exists());
        app.handle(Event::Menu(MenuAction::OpenSettingsWindow));
        assert_eq!(WINDOWS.with(|windows| windows.take())[0].id, 2);
        // A late line from the first window changes nothing.
        app.handle(window_line(1, r#"{"switch":"notifications","on":false}"#));
        assert!(app.settings_view().config.notifications);

        // Quitting the tray closes it.
        let state_file = app.window.as_ref().unwrap().start.state_file.clone();
        app.finish();
        assert!(app.window.is_none());
        assert!(!state_file.exists());
    }

    #[test]
    fn the_window_s_changes_are_checked_used_and_saved() {
        let dir = TempDir::new("window-changes");
        let (mut app, _commands, _control) = app_with_files(quick_config(), &dir);
        app.handle(Event::Menu(MenuAction::OpenSettingsWindow));
        let id = WINDOWS.with(|windows| windows.take())[0].id;
        app.handle(Event::SettingsWindow {
            id,
            what: WindowEvent::Opened,
        });

        app.handle(window_line(
            id,
            r#"{"choose":"gpu_threshold_percent","value":"15"}"#,
        ));
        assert_eq!(saved_config(&dir).gpu_threshold_percent, 15);
        let state = window_state(&app);
        assert_eq!(state["handled"], 1);
        assert_eq!(state["auto_pause"]["numbers"][0]["value"], "15");

        // Not accepted: the window shows why under the field; nothing saved.
        app.handle(window_line(
            id,
            r#"{"custom":"gpu_threshold_percent","text":"101"}"#,
        ));
        let state = window_state(&app);
        assert_eq!(state["handled"], 2);
        assert_eq!(
            state["problems"]["gpu_threshold_percent"],
            "101 is out of range. Enter a whole number from 1 to 100."
        );
        assert_eq!(saved_config(&dir).gpu_threshold_percent, 15);
        // Fixed: the problem goes.
        app.handle(window_line(
            id,
            r#"{"custom":"gpu_threshold_percent","text":"12"}"#,
        ));
        let state = window_state(&app);
        assert_eq!(state["problems"], serde_json::json!({}));
        assert_eq!(saved_config(&dir).gpu_threshold_percent, 12);

        // The ignore list, a fan setting and a switch, the same way.
        app.handle(window_line(id, r#"{"ignore_add":"blender"}"#));
        app.handle(window_line(
            id,
            r#"{"choose":"fans_after_folding","value":"auto"}"#,
        ));
        app.handle(window_line(id, r#"{"switch":"notifications","on":false}"#));
        let saved = saved_config(&dir);
        assert_eq!(saved.ignore, ["blender"]);
        assert_eq!(saved.fans_after_folding, crate::fans::AfterFolding::Auto);
        assert!(!saved.notifications);
        // Starting at login is not in the settings file, but changes too.
        app.handle(window_line(id, r#"{"switch":"autostart","on":false}"#));
        assert!(!app.settings_view().autostart);
        // Reset, after the window asked.
        app.handle(window_line(id, r#"{"action":"reset"}"#));
        assert_eq!(saved_config(&dir), Config::default());
    }

    #[test]
    fn a_window_that_cannot_open_says_why_and_opens_the_settings_file() {
        let dir = TempDir::new("window-fails");
        let (mut app, _commands, _control) = app_with_files(quick_config(), &dir);
        app.notify = record_notification;
        app.open_url = record_browser;
        shown();
        BROWSED.with(|browsed| browsed.take());
        fn no_qml6(_start: &Start, _events: Sender<Event>) -> Result<Stop, String> {
            Err("qml6 is not installed (install the qt6-declarative package)".to_string())
        }
        app.open_window = no_qml6;
        app.handle(Event::Menu(MenuAction::OpenSettingsWindow));
        assert!(app.window.is_none());
        let settings_file = paths_in(&dir).config_file.unwrap().display().to_string();
        assert_eq!(
            BROWSED.with(|browsed| browsed.take()),
            [settings_file.as_str()]
        );
        let said = bodies();
        assert!(said[0].starts_with("qml6 is not installed"), "{said:?}");
        assert!(said[0].contains("The settings file opens instead."));
        assert!(!dir.0.join("run").join(settings_window::STATE_FILE).exists());

        // It started, but closed before it was open (a QML error, say).
        app.open_window = record_window_open;
        app.handle(Event::Menu(MenuAction::OpenSettingsWindow));
        let id = WINDOWS.with(|windows| windows.take())[0].id;
        app.handle(Event::SettingsWindow {
            id,
            what: WindowEvent::Closed(Some(
                "the settings window did not open: module \"QtQuick.Controls\" is not installed"
                    .to_string(),
            )),
        });
        assert_eq!(shown(), ["Settings window did not open"]);
        assert_eq!(
            BROWSED.with(|browsed| browsed.take()),
            [settings_file.as_str()]
        );
        assert!(app.window.is_none());
    }

    #[test]
    fn a_settings_file_that_is_not_text_is_not_overwritten() {
        let dir = TempDir::new("not-text");
        let (mut app, _commands, _control) = app_with_files(quick_config(), &dir);
        app.handle(Event::Menu(MenuAction::OpenSettingsWindow));
        let id = WINDOWS.with(|windows| windows.take())[0].id;
        app.handle(window_line(
            id,
            r#"{"choose":"gpu_threshold_percent","value":"15"}"#,
        ));
        // Saved by hand with bytes that are not UTF-8 text.
        let file = paths_in(&dir).config_file.unwrap();
        let mut bytes = std::fs::read(&file).unwrap();
        bytes.extend_from_slice(b"# caf\xe9\n");
        std::fs::write(&file, &bytes).unwrap();
        app.handle(Event::Tick);
        let problem = app.settings_view().file_problem.unwrap_or_default();
        assert!(problem.contains("not valid UTF-8"), "{problem}");
        // A change in the window does not write over it.
        app.handle(window_line(
            id,
            r#"{"choose":"sustain_seconds","value":"3"}"#,
        ));
        assert_eq!(std::fs::read(&file).unwrap(), bytes);
    }

    #[test]
    fn a_settings_file_saved_by_hand_is_read_again_and_not_overwritten() {
        let dir = TempDir::new("hand-edit");
        let (mut app, _commands, _control) = app_with_files(quick_config(), &dir);
        app.handle(Event::Menu(MenuAction::OpenSettingsWindow));
        let id = WINDOWS.with(|windows| windows.take())[0].id;
        app.handle(window_line(
            id,
            r#"{"choose":"gpu_threshold_percent","value":"15"}"#,
        ));

        // Saved by hand while the window is open: read at the next event,
        // and the window shows it.
        let file = paths_in(&dir).config_file.unwrap();
        let mut edited = saved_config(&dir);
        edited.sustain_seconds = 10;
        std::fs::write(&file, settings::file_text(&edited) + "# edited by hand\n").unwrap();
        app.handle(Event::Tick);
        assert_eq!(app.settings_view().config.sustain_seconds, 10);
        assert_eq!(
            window_state(&app)["auto_pause"]["numbers"][1]["value"],
            "10"
        );

        // The next change in the window keeps the hand-made one.
        app.handle(window_line(
            id,
            r#"{"choose":"resume_delay_seconds","value":"60"}"#,
        ));
        let saved = saved_config(&dir);
        assert_eq!(saved.sustain_seconds, 10);
        assert_eq!(saved.resume_delay_seconds, 60);
        assert_eq!(saved.gpu_threshold_percent, 15);

        // A change in the same moment as the edit: the file is read first.
        let mut edited = saved_config(&dir);
        edited.ignore = vec!["obs*".to_string()];
        std::fs::write(&file, settings::file_text(&edited)).unwrap();
        app.handle(window_line(id, r#"{"switch":"debug","on":true}"#));
        let saved = saved_config(&dir);
        assert_eq!(saved.ignore, ["obs*"]);
        assert!(saved.debug);

        // A mistake: the defaults, the window says why and greys out what
        // would be saved over the file.
        std::fs::write(&file, "sustain_seconds = \"ten\"\n").unwrap();
        app.handle(Event::Tick);
        let state = window_state(&app);
        assert!(
            state["file_problem"]
                .as_str()
                .unwrap()
                .starts_with("line 1: invalid type"),
            "{state}"
        );
        assert_eq!(app.settings_view().config, Config::default());
        app.handle(window_line(
            id,
            r#"{"choose":"sustain_seconds","value":"3"}"#,
        ));
        assert_eq!(
            std::fs::read_to_string(&file).unwrap(),
            "sustain_seconds = \"ten\"\n"
        );
    }

    /// The files in the state directory now, by name.
    fn state_files(dir: &TempDir) -> Vec<String> {
        let mut names: Vec<String> = std::fs::read_dir(dir.0.join("state"))
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().to_string())
            .collect();
        names.sort();
        names
    }

    #[test]
    fn open_debug_log_opens_the_older_copy_when_it_is_the_only_one() {
        let dir = TempDir::new("open-old-log");
        let (mut app, _commands, _control) = app_with_files(quick_config(), &dir);
        app.open_url = record_browser;
        BROWSED.with(|browsed| browsed.take());
        let state_dir = dir.0.join("state");
        std::fs::create_dir_all(&state_dir).unwrap();
        std::fs::write(state_dir.join("debug.log.old"), "older lines\n").unwrap();
        app.handle(Event::Menu(MenuAction::OpenSettingsWindow));
        let id = WINDOWS.with(|windows| windows.take())[0].id;
        app.handle(window_line(id, r#"{"action":"open_debug_log"}"#));
        let old = state_dir.join("debug.log.old").display().to_string();
        assert_eq!(BROWSED.with(|browsed| browsed.take()), [old.as_str()]);
        // With the current log there, that one.
        std::fs::write(state_dir.join("debug.log"), "new lines\n").unwrap();
        app.handle(window_line(id, r#"{"action":"open_debug_log"}"#));
        let log = state_dir.join("debug.log").display().to_string();
        assert_eq!(BROWSED.with(|browsed| browsed.take()), [log.as_str()]);
    }

    #[test]
    fn a_partly_deleted_debug_log_is_said_so() {
        let dir = TempDir::new("delete-log-partly");
        let (mut app, _commands, _control) = app_with_files(quick_config(), &dir);
        app.notify = record_notification;
        shown();
        let state_dir = dir.0.join("state");
        std::fs::create_dir_all(&state_dir).unwrap();
        std::fs::write(state_dir.join("debug.log"), "lines\n").unwrap();
        // The older copy cannot be deleted (here: it is a folder).
        std::fs::create_dir(state_dir.join("debug.log.old")).unwrap();
        app.handle(Event::Menu(MenuAction::DeleteDebugLog));
        assert!(!state_dir.join("debug.log").exists());
        let said = SHOWN.with(|shown| shown.take());
        let bodies = BODIES.with(|bodies| bodies.take());
        assert_eq!(said, ["Debug log partly deleted"], "{bodies:?}");
        assert!(
            bodies[0].starts_with("Deleted debug.log, but not debug.log.old:"),
            "{bodies:?}"
        );
    }

    #[test]
    fn deleting_the_debug_log_after_the_window_asked() {
        let dir = TempDir::new("delete-log");
        let config = Config {
            debug: true,
            ..quick_config()
        };
        let (mut app, _commands, _control) = app_with_files(config, &dir);
        app.notify = record_notification;
        shown();
        let state_dir = dir.0.join("state");
        std::fs::write(state_dir.join("debug.log.old"), "older lines\n").unwrap();
        std::fs::write(state_dir.join("notes.txt"), "not the tray's\n").unwrap();
        app.handle(Event::Menu(MenuAction::OpenSettingsWindow));
        let id = WINDOWS.with(|windows| windows.take())[0].id;
        let state = window_state(&app);
        assert_eq!(state["debug_log"]["exists"], true);
        assert!(
            state["debug_log"]["question"]
                .as_str()
                .unwrap()
                .ends_with("Debug log is on, so a new log starts right away.")
        );
        // Asking (and Cancel) happen in the window: until it sends the
        // change, nothing is deleted.
        app.handle(Event::Tick);
        assert!(state_files(&dir).contains(&"debug.log.old".to_string()));

        let before = state_files(&dir);
        app.handle(window_line(id, r#"{"action":"delete_debug_log"}"#));
        // Only the older copy is gone (and the log, started again below);
        // every other file is still there.
        let mut expected = before.clone();
        expected.retain(|name| name != "debug.log.old");
        assert_eq!(state_files(&dir), expected);
        assert!(expected.contains(&"notes.txt".to_string()));
        // A new log, started right away.
        let log = std::fs::read_to_string(state_dir.join("debug.log")).unwrap();
        assert_eq!(log.lines().count(), 1, "{log}");
        assert!(log.ends_with("the debug log was deleted; a new log starts here\n"));
        assert_eq!(shown(), ["Debug log deleted"]);

        // With the debug log off, nothing new is written.
        app.handle(window_line(id, r#"{"switch":"debug","on":false}"#));
        app.handle(window_line(id, r#"{"action":"delete_debug_log"}"#));
        assert!(!state_dir.join("debug.log").exists());
        let said = bodies();
        assert_eq!(said.len(), 1);
        assert!(said[0].starts_with("Deleted debug.log in "), "{said:?}");
        assert!(!said[0].contains("new log"));
        assert_eq!(window_state(&app)["debug_log"]["exists"], false);
        app.handle(window_line(id, r#"{"action":"delete_debug_log"}"#));
        assert_eq!(bodies(), ["There was no debug log to delete."]);

        // It cannot be deleted (here: it is a folder): the notification says why.
        std::fs::create_dir(state_dir.join("debug.log")).unwrap();
        app.handle(window_line(id, r#"{"action":"delete_debug_log"}"#));
        assert_eq!(shown(), ["Debug log not deleted"]);
        assert!(state_files(&dir).contains(&"notes.txt".to_string()));
    }

    thread_local! {
        /// What `counted_descriptors` answers.
        static DESCRIPTORS: std::cell::Cell<usize> = const { std::cell::Cell::new(20) };
    }

    fn counted_descriptors() -> Option<usize> {
        Some(DESCRIPTORS.with(std::cell::Cell::get))
    }

    #[test]
    fn the_open_files_go_to_the_debug_log_and_a_leak_is_told_once() {
        let dir = TempDir::new("open-files-log");
        let config = Config {
            debug: true,
            ..quick_config()
        };
        let (mut app, _commands, _control) = app_with_files(config, &dir);
        app.notify = record_notification;
        app.count_descriptors = counted_descriptors;
        shown();
        let log = || {
            std::fs::read_to_string(dir.0.join("state/debug.log"))
                .unwrap()
                .lines()
                .filter(|line| line.contains("open files"))
                .map(|line| line.split("  ").last().unwrap().to_string())
                .collect::<Vec<_>>()
        };
        // The first event wrote the count (20 in the test App).
        assert_eq!(log(), ["open files: 20 of 1024"]);
        let start = Instant::now() + secs(5);
        let at = |seconds: u64| start + secs(seconds);
        let lines = log().len();
        // A little more, a few minutes later: no new line.
        DESCRIPTORS.with(|count| count.set(60));
        app.handle_at(Event::Tick, at(120));
        assert_eq!(log().len(), lines);
        // Ten minutes after the last line: a new one.
        app.handle_at(Event::Tick, at(601));
        assert_eq!(log().last().unwrap(), "open files: 60 of 1024");
        // 100 more than the last line: at once.
        DESCRIPTORS.with(|count| count.set(160));
        app.handle_at(Event::Tick, at(605));
        assert_eq!(log().last().unwrap(), "open files: 160 of 1024");
        assert!(shown().is_empty());
        // Past 80% of the limit: told once, with how to clear it.
        DESCRIPTORS.with(|count| count.set(830));
        app.handle_at(Event::Tick, at(610));
        DESCRIPTORS.with(|count| count.set(940));
        app.handle_at(Event::Tick, at(620));
        let said = BODIES.with(|bodies| bodies.take());
        assert_eq!(
            SHOWN.with(|shown| shown.take()),
            ["Folding@home tray is leaking open files"]
        );
        assert!(
            said[0].starts_with("It has 830 files open, of the 1024"),
            "{said:?}"
        );
        assert!(
            said[0].contains("Restarting the tray clears this"),
            "{said:?}"
        );
        assert!(said[0].contains("debug log"), "{said:?}");
        assert!(log().contains(
            &"open files: 830 of 1024: something in the tray is leaking them".to_string()
        ));
    }

    // --- Open files ----------------------------------------------------------

    /// Set for the second run of this test program, which counts its open
    /// files in a process of its own (other tests open and close files at
    /// the same time in this one).
    const OPEN_FILES_HELPER: &str = "FAH_TRAY_OPEN_FILES_HELPER";

    /// The open files now, once threads that are ending have closed theirs
    /// (a fake DAMX daemon's, say): waits up to 3 s for at most `target`.
    fn open_files_settled(target: Option<usize>) -> usize {
        let deadline = Instant::now() + secs(3);
        loop {
            let now = open_descriptors().unwrap();
            if target.is_none_or(|target| now <= target) || Instant::now() > deadline {
                return now;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    /// Runs `each` a few times to warm up, then `runs` times, and prints the
    /// open files before and after for the parent test.
    fn count_open_files(name: &str, runs: usize, mut each: impl FnMut()) {
        for _ in 0..3 {
            each();
        }
        std::thread::sleep(Duration::from_millis(200));
        let before = open_files_settled(None);
        for _ in 0..runs {
            each();
        }
        let after = open_files_settled(Some(before));
        println!("OPEN-FILES {name}: {before} {after}");
    }

    /// The stand-in for qml6 in the open-files test: says it is open, then
    /// closes at once, as if you closed the window.
    static FAKE_QML6: std::sync::OnceLock<String> = std::sync::OnceLock::new();

    fn open_fake_window(start: &Start, events: Sender<Event>) -> Result<Stop, String> {
        settings_window::open_with(FAKE_QML6.get().unwrap(), start, events)
    }

    /// Run by `every_regular_path_keeps_its_open_files_flat` in a process
    /// of its own; does nothing in a normal run of the ignored tests.
    #[test]
    #[ignore = "runs only as a helper of every_regular_path_keeps_its_open_files_flat"]
    fn open_files_helper() {
        use crate::fans::FanApp;
        use crate::fans::commands::{Commands, RealCommands};
        if std::env::var_os(OPEN_FILES_HELPER).is_none() {
            return;
        }
        let dir = TempDir::new("open-files");

        // The control: a leak in the tray's own process adds up. (This is
        // what NVIDIA's library did when NVML ran in the tray.)
        count_open_files("a leak in the tray itself", 10, || {
            gpu::tests::leak_eventfds(5)
        });

        // The GPU check, through a helper that leaks just as much.
        let sysfs = gpu::tests::fake_sysfs("open-files", &[("0x10de", "0x030000", "active")]);
        let helper = gpu::Helper {
            program: std::env::current_exe().unwrap().display().to_string(),
            args: [
                "--exact",
                "gpu::tests::leaky_helper",
                "--ignored",
                "--nocapture",
                "--test-threads=1",
            ]
            .map(String::from)
            .to_vec(),
            limit: secs(30),
        };
        count_open_files("the GPU check through its helper", 20, || {
            let reading = gpu::read_with(&sysfs, &helper).unwrap();
            assert_eq!(reading[0].name, "game");
        });

        // DAMX reads, from a fake daemon.
        let daemon = crate::fans::damx::tests::FakeDaemon::start();
        let mut damx = crate::fans::damx::Damx::new(daemon.socket.clone());
        count_open_files("DAMX reads", 50, || {
            damx.read().unwrap();
        });

        // Fan speed (hwmon) reads.
        let hwmon = dir.0.join("hwmon");
        crate::fans::rpm::tests::fake_hwmon(&hwmon, &[("acer", &[(1, 2000), (2, 1900)])]);
        count_open_files("fan speed (hwmon) reads", 200, || {
            let sensors = crate::fans::rpm::find_sensors(&hwmon);
            assert_eq!(crate::fans::rpm::read_rpm(&hwmon, &sensors).len(), 2);
        });

        // The command runner: a program that prints, and one stopped for
        // taking too long.
        count_open_files("the command runner", 50, || {
            let args = ["-c", "echo out; echo err >&2"].map(String::from);
            RealCommands::default()
                .run("sh", &args, Some("in"))
                .unwrap();
        });
        count_open_files("the command runner, stopped programs", 5, || {
            let runner = RealCommands::stopping_after(Duration::from_millis(200));
            assert!(runner.run("sleep", &["30".to_string()], None).is_err());
        });

        // The settings file watcher: the file saved by hand, then read again.
        let (mut app, _commands, events) =
            test_app(quick_config(), GpuMonitor::NoNvidiaGpu, paths_in(&dir));
        app.handle(Event::Tick);
        let file = paths_in(&dir).config_file.unwrap();
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        let mut sustain = 5;
        count_open_files("the settings file watcher", 50, || {
            sustain = if sustain == 5 { 10 } else { 5 };
            std::fs::write(&file, format!("sustain_seconds = {sustain}\n")).unwrap();
            app.handle(Event::Tick);
            assert_eq!(app.settings_view().config.sustain_seconds, sustain);
        });

        // Opening and closing the settings window, with a stand-in for qml6.
        let fake = dir.0.join("fake-qml6");
        std::fs::write(&fake, "#!/bin/sh\necho FAH-TRAY-READY >&2\nsleep 0.05\n").unwrap();
        std::fs::set_permissions(&fake, std::os::unix::fs::PermissionsExt::from_mode(0o755))
            .unwrap();
        FAKE_QML6.set(fake.display().to_string()).unwrap();
        app.open_window = open_fake_window;
        count_open_files("opening and closing the settings window", 30, || {
            app.handle(Event::Menu(MenuAction::OpenSettingsWindow));
            loop {
                let event = events.recv_timeout(secs(10)).unwrap();
                let closed = matches!(
                    event,
                    Event::SettingsWindow {
                        what: WindowEvent::Closed(_),
                        ..
                    }
                );
                app.handle(event);
                if closed {
                    break;
                }
            }
            assert!(app.window.is_none());
        });
        println!("OPEN-FILES done");
    }

    #[test]
    fn every_regular_path_keeps_its_open_files_flat() {
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "app::tests::open_files_helper",
                "--ignored",
                "--nocapture",
                "--test-threads=1",
            ])
            .env(OPEN_FILES_HELPER, "1")
            .output()
            .unwrap();
        let text = String::from_utf8_lossy(&output.stdout).to_string()
            + &String::from_utf8_lossy(&output.stderr);
        assert!(text.contains("OPEN-FILES done"), "{text}");
        let counts: Vec<(String, usize, usize)> = text
            .lines()
            .filter_map(|line| line.split_once("OPEN-FILES ").map(|(_, rest)| rest))
            .filter_map(|rest| {
                let (name, numbers) = rest.rsplit_once(": ")?;
                let (before, after) = numbers.split_once(' ')?;
                Some((name.to_string(), before.parse().ok()?, after.parse().ok()?))
            })
            .collect();
        assert_eq!(counts.len(), 8, "{text}");
        for (name, before, after) in counts {
            if name == "a leak in the tray itself" {
                // The test sees a leak where there is one.
                assert_eq!(after, before + 50, "{name}");
            } else {
                assert_eq!(after, before, "{name} left files open");
            }
        }
    }

    #[test]
    fn the_settings_menu_works_without_a_client_or_a_gpu() {
        let (mut app, _commands, _events) =
            test_app(Config::default(), GpuMonitor::NoNvidiaGpu, Paths::default());
        app.handle(Event::ClientDisconnected);
        let settings = app.settings_view();
        assert_eq!(settings.config, Config::default());
        assert_eq!(
            settings.auto_pause_unavailable,
            Some("no NVIDIA GPU found".to_string())
        );
        // Settings that do not need the GPU still change.
        app.handle(setting(Change::Switch(Switch::Notifications, false)));
        assert!(!app.settings_view().config.notifications);
    }

    #[test]
    fn start_folding_at_boot_from_the_menu() {
        let t = Instant::now();
        let (mut app, _commands) = app_after(1);
        // Asked once at start-up, not again for a minute.
        assert_eq!(boot_calls(), ["read"]);
        assert_eq!(app.settings_view().boot_start, BootStart::Unknown);
        app.handle_at(Event::BootStart(BootStart::On), t);
        assert_eq!(app.settings_view().boot_start, BootStart::On);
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
        assert_eq!(app.settings_view().boot_start, BootStart::On);
        app.handle_at(Event::BootStart(BootStart::Off), t + secs(63));
        assert_eq!(app.settings_view().boot_start, BootStart::Off);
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

    // --- Schedules -------------------------------------------------------------

    use crate::localtime::{Date, utc_of};
    use crate::schedule::tests::{once, repeating, window};
    use crate::schedule::{EndAction, IfMissed};

    thread_local! {
        /// What `record_question`, `record_editor` and `record_confirm` were
        /// asked to do.
        static QUESTIONS: std::cell::RefCell<Vec<Question>> = const { std::cell::RefCell::new(Vec::new()) };
        static EDITORS: std::cell::RefCell<Vec<(Target, Schedule)>> = const { std::cell::RefCell::new(Vec::new()) };
        static CONFIRMS: std::cell::RefCell<Vec<(String, MenuAction)>> = const { std::cell::RefCell::new(Vec::new()) };
    }

    fn record_question(question: Question, _events: Sender<Event>) {
        QUESTIONS.with(|list| list.borrow_mut().push(question));
    }

    fn record_editor(
        request: Request,
        _cache: Option<PathBuf>,
        _state_dir: Option<PathBuf>,
        _events: Sender<Event>,
    ) {
        EDITORS.with(|list| list.borrow_mut().push((request.target, request.schedule)));
    }

    fn record_confirm(
        question: String,
        _button: &'static str,
        action: MenuAction,
        _events: Sender<Event>,
    ) {
        CONFIRMS.with(|list| list.borrow_mut().push((question, action)));
    }

    /// 2026-12-07, a Monday, at `hour`:`minute`. With `test_time` set the
    /// schedules use UTC, so this is local time too.
    fn monday(hour: i64, minute: i64) -> i64 {
        utc_of(2026, 12, 7, hour, minute)
    }

    /// One schedule, as the whole schedule file.
    fn only(schedule: Schedule) -> Schedules {
        Schedules {
            list: vec![schedule],
            ..Schedules::default()
        }
    }

    /// Every day, 18:00 to 23:00, then Finish.
    fn evenings() -> Schedule {
        repeating("Evenings", &Weekday::ALL, &[window("18:00", "23:00")])
    }

    const PAUSED: bool = true;
    const FOLDING: bool = false;

    /// An App with `schedules` in its schedule file (in `dir`), its time for
    /// schedules at `at` and a 12-hour clock, connected to the recording's
    /// client, `PAUSED` or `FOLDING`. Notifications, questions, the editor
    /// and confirmations are recorded instead of shown.
    fn scheduled_app(
        dir: &TempDir,
        schedules: &Schedules,
        at: i64,
        paused: bool,
    ) -> (App, Receiver<Command>) {
        let paths = paths_in(dir);
        schedule::save(schedules, paths.schedule_file.as_deref().unwrap()).unwrap();
        let (mut app, commands, _control) = new_app_with(quick_config(), paths);
        app.test_time = Some(at);
        app.clock = Clock::twelve_hour();
        app.notify = record_notification;
        let mut state: serde_json::Value = serde_json::from_str(RECORDING).unwrap();
        state["initial"]["groups"][""]["config"]["paused"] = json!(paused);
        connect(&mut app, state["initial"].clone());
        (app, commands)
    }

    /// Moves the schedules' clock on to `at` and lets a second pass.
    fn tick_at(app: &mut App, at: i64) {
        app.test_time = Some(at);
        app.handle(Event::Tick);
    }

    /// The fold states sent since the last call.
    fn states(commands: &Receiver<Command>) -> Vec<Command> {
        sent(commands)
            .into_iter()
            .filter(|command| matches!(command, Command::State { .. }))
            .collect()
    }

    /// A command for every group.
    fn to_all(state: FoldState) -> Command {
        Command::State { state, group: None }
    }

    /// The schedule file in `dir`, read back.
    fn saved_schedules(dir: &TempDir) -> Schedules {
        schedule::load(&paths_in(dir).schedule_file.unwrap(), &causes::built_in()).unwrap()
    }

    /// The tooltip line about schedules, or "" if there is none.
    fn schedule_line(app: &App) -> String {
        let lines = app.view().lines;
        let line = lines.iter().find(|line| line.starts_with("Scheduled"));
        line.cloned().unwrap_or_default()
    }

    #[test]
    fn a_window_folds_then_finishes_and_auto_pause_still_wins() {
        let dir = TempDir::new("window");
        let (mut app, commands) = scheduled_app(&dir, &only(evenings()), monday(17, 59), FOLDING);
        assert_eq!(app.view().schedules.next, "Next: start folding at 6:00 PM");
        assert_eq!(schedule_line(&app), "Scheduled: next fold at 6:00 PM");

        // Someone paused in Web Control; at 18:00 the schedule folds.
        client_reports_paused(&mut app, true);
        tick_at(&mut app, monday(18, 0));
        assert_eq!(sent(&commands), vec![to_all(FoldState::Fold)]);
        client_reports_paused(&mut app, false);
        assert_eq!(
            schedule_line(&app),
            "Scheduled: folding until 11:00 PM, then Finish"
        );
        assert_eq!(app.view().schedules.next, "Next: Finish at 11:00 PM");

        // A game starts: auto-pause pauses as usual (the schedule's fold
        // was not someone folding while a game runs).
        app.handle(gpu(&[("steam", 50)]));
        assert_eq!(sent(&commands), vec![command(FoldState::Pause, "")]);
        pause_takes_effect(&mut app);

        // 23:00, still auto-paused: nothing to finish now...
        tick_at(&mut app, monday(23, 0));
        assert_eq!(sent(&commands), vec![]);
        // ...but the resume finishes the work unit.
        app.handle(gpu(&[]));
        assert_eq!(
            sent(&commands),
            vec![command(FoldState::Fold, ""), command(FoldState::Finish, "")]
        );
        assert_eq!(
            app.view().schedules.next,
            "Next: start folding at 6:00 PM tomorrow"
        );
    }

    #[test]
    fn a_window_that_ends_with_pause_takes_over_an_auto_pause() {
        let dir = TempDir::new("window-pause");
        let mut schedule = evenings();
        schedule.end_action = EndAction::Pause;
        let (mut app, commands) = scheduled_app(&dir, &only(schedule), monday(22, 59), FOLDING);
        app.handle(gpu(&[("steam", 50)]));
        pause_takes_effect(&mut app);
        sent(&commands);
        tick_at(&mut app, monday(23, 0));
        assert_eq!(sent(&commands), vec![to_all(FoldState::Pause)]);
        // The pause is the schedule's now: a free GPU does not fold.
        app.handle(gpu(&[]));
        app.handle(gpu(&[]));
        assert_eq!(sent(&commands), vec![]);
    }

    #[test]
    fn a_window_that_ends_while_you_play_and_the_laptop_sleeps_still_ends() {
        for (end_action, if_missed) in [
            (EndAction::Finish, IfMissed::Apply),
            (EndAction::Finish, IfMissed::Ask),
            (EndAction::Pause, IfMissed::Apply),
        ] {
            let dir = TempDir::new("asleep-in-a-game");
            let mut schedules = only(evenings());
            schedules.list[0].end_action = end_action;
            schedules.if_missed = if_missed;
            let (mut app, commands) = scheduled_app(&dir, &schedules, monday(22, 40), FOLDING);
            app.handle(gpu(&[("steam", 50)]));
            pause_takes_effect(&mut app);
            sent(&commands);
            // The lid was closed over 11 PM; the game is still open.
            tick_at(&mut app, monday(23, 30));
            for question in QUESTIONS.with(|list| list.take()) {
                assert_eq!(if_missed, IfMissed::Ask);
                app.handle(Event::MissedAnswer {
                    at: question.at,
                    act: question.act,
                    choice: Some(IfMissed::Apply),
                });
            }
            sent(&commands);
            app.handle(gpu(&[]));
            let expected = match end_action {
                EndAction::Finish => {
                    vec![command(FoldState::Fold, ""), command(FoldState::Finish, "")]
                }
                EndAction::Pause => vec![],
            };
            assert_eq!(sent(&commands), expected, "{end_action:?}, {if_missed:?}");
        }
    }

    #[test]
    fn the_cause_is_set_for_the_window_and_switched_back() {
        let dir = TempDir::new("cause");
        let mut schedule = evenings();
        schedule.cause = Some("cancer".to_string());
        let (mut app, commands) = scheduled_app(&dir, &only(schedule), monday(17, 59), FOLDING);
        tick_at(&mut app, monday(18, 0));
        assert_eq!(
            sent(&commands),
            vec![
                to_all(FoldState::Fold),
                Command::Cause("cancer".to_string())
            ]
        );
        change(&mut app, json!(["config", "cause", "cancer"]));
        tick_at(&mut app, monday(18, 1));
        assert_eq!(
            schedule_line(&app),
            "Scheduled: folding for Cancer until 11:00 PM, then Finish"
        );
        tick_at(&mut app, monday(23, 0));
        assert_eq!(
            sent(&commands),
            vec![to_all(FoldState::Finish), Command::Cause("any".to_string())]
        );
    }

    #[test]
    fn schedules_never_start_a_stopped_client() {
        let dir = TempDir::new("stopped");
        let (mut app, commands) = scheduled_app(&dir, &only(evenings()), monday(17, 59), FOLDING);
        app.handle(Event::ClientDisconnected);
        tick_at(&mut app, monday(18, 0));
        assert_eq!(sent(&commands), vec![]);
        assert_eq!(
            schedule_line(&app),
            "Scheduled to fold until 11:00 PM, but the client is not running \
             (schedules never start it)"
        );
        // Started by hand later: the change waited for it.
        let recording: serde_json::Value = serde_json::from_str(RECORDING).unwrap();
        connect(&mut app, recording["initial"].clone()); // paused
        tick_at(&mut app, monday(18, 30));
        assert_eq!(states(&commands), vec![to_all(FoldState::Fold)]);
        assert!(QUESTIONS.with(|list| list.take()).is_empty());
    }

    /// Writes what the schedules remember into `dir`, as an earlier run
    /// left it.
    fn remembered(dir: &TempDir, memory: &Memory) {
        let file = paths_in(dir).state_dir.unwrap().join(MEMORY_FILE);
        scheduler::save_memory(memory, &file).unwrap();
    }

    /// Every day, 6:00 to 23:00, then Finish.
    fn every_day() -> Schedules {
        only(preset_schedule(Preset::EveryDay))
    }

    #[test]
    fn a_missed_start_asks_once_and_the_answer_is_carried_out() {
        let dir = TempDir::new("missed");
        // The tray last ran on Sunday night; the computer was off at 6:00.
        remembered(
            &dir,
            &Memory {
                last_checked: Some(monday(0, 0) - 30 * 60),
                ..Memory::default()
            },
        );
        let (mut app, commands) = scheduled_app(&dir, &every_day(), monday(7, 0), PAUSED);
        tick_at(&mut app, monday(7, 0) + 1);
        tick_at(&mut app, monday(7, 0) + 2);
        let questions = QUESTIONS.with(|list| list.take());
        assert_eq!(questions.len(), 1, "asked once");
        assert_eq!(
            questions[0].text,
            "Missed the 6:00 AM start (schedule \"Every day\"). The client is paused."
        );
        assert_eq!(sent(&commands), vec![]);

        bodies();
        app.handle(Event::MissedAnswer {
            at: questions[0].at,
            act: questions[0].act,
            choice: Some(IfMissed::Apply),
        });
        assert_eq!(sent(&commands), vec![to_all(FoldState::Fold)]);
        assert_eq!(bodies(), ["Missed the 6:00 AM start: folding now"]);
    }

    #[test]
    fn a_missed_change_the_client_already_follows_asks_nothing() {
        let dir = TempDir::new("missed-folding");
        remembered(
            &dir,
            &Memory {
                last_checked: Some(monday(5, 0)),
                ..Memory::default()
            },
        );
        let (mut app, commands) = scheduled_app(&dir, &every_day(), monday(7, 0), FOLDING);
        tick_at(&mut app, monday(7, 1));
        assert!(QUESTIONS.with(|list| list.take()).is_empty());
        assert_eq!(states(&commands), vec![]);
    }

    #[test]
    fn apply_it_does_a_missed_change_without_asking() {
        let dir = TempDir::new("missed-apply");
        remembered(
            &dir,
            &Memory {
                last_checked: Some(monday(5, 0)),
                ..Memory::default()
            },
        );
        let mut schedules = every_day();
        schedules.if_missed = IfMissed::Apply;
        let (mut app, commands) = scheduled_app(&dir, &schedules, monday(7, 0), PAUSED);
        tick_at(&mut app, monday(7, 1));
        assert!(QUESTIONS.with(|list| list.take()).is_empty());
        assert_eq!(states(&commands), vec![to_all(FoldState::Fold)]);
        assert_eq!(bodies(), ["Missed the 6:00 AM start: folding now"]);
    }

    #[test]
    fn what_the_runner_did_is_shown_and_memory_is_saved_on_quit() {
        let dir = TempDir::new("reports");
        remembered(
            &dir,
            &Memory {
                last_checked: Some(monday(6, 59)),
                reports: vec!["Missed the 6:00 AM start: folding now".to_string()],
                ..Memory::default()
            },
        );
        let (mut app, _commands) =
            scheduled_app(&dir, &Schedules::default(), monday(7, 0), FOLDING);
        assert_eq!(bodies(), ["Missed the 6:00 AM start: folding now"]);
        tick_at(&mut app, monday(7, 0) + 5);
        app.finish();
        let file = paths_in(&dir).state_dir.unwrap().join(MEMORY_FILE);
        let memory = scheduler::load_memory(&file);
        assert_eq!(memory.reports, Vec::<String>::new());
        assert_eq!(memory.last_checked, Some(monday(7, 0) + 5));
    }

    #[test]
    fn a_preset_is_added_once_also_when_its_name_was_taken() {
        let dir = TempDir::new("preset-name-taken");
        let mut yours = evenings();
        yours.name = "Every day".to_string();
        let (mut app, _commands) = scheduled_app(&dir, &only(yours), monday(10, 0), PAUSED);
        for _ in 0..3 {
            app.handle(Event::Menu(MenuAction::AddPreset(Preset::EveryDay)));
        }
        let names: Vec<String> = saved_schedules(&dir)
            .list
            .into_iter()
            .map(|schedule| schedule.name)
            .collect();
        assert_eq!(names, ["Every day", "Every day (2)"]);
    }

    #[test]
    fn presets_are_added_once_and_start_at_once() {
        let dir = TempDir::new("presets");
        let (mut app, commands) = scheduled_app(&dir, &Schedules::default(), monday(10, 0), PAUSED);
        assert_eq!(
            app.view().schedules.next,
            "Next: nothing (no schedule is on)"
        );
        app.handle(Event::Menu(MenuAction::AddPreset(Preset::EveryDay)));
        assert_eq!(states(&commands), vec![to_all(FoldState::Fold)]);
        app.handle(Event::Menu(MenuAction::AddPreset(Preset::EveryDay)));
        app.handle(Event::Menu(MenuAction::AddPreset(Preset::Weekdays)));
        let names: Vec<String> = saved_schedules(&dir)
            .list
            .into_iter()
            .map(|schedule| schedule.name)
            .collect();
        assert_eq!(names, ["Every day", "Weekdays"]);
        let view = app.view().schedules;
        assert_eq!(
            view.list[0].summary,
            "Every day, 6:00 AM to 11:00 PM, then Finish"
        );
        assert_eq!(view.list[0].cause, "Cause: your usual one");
        assert_eq!(
            view.presets,
            vec![
                (
                    Preset::EveryDay,
                    "Every day, 6:00 AM to 11:00 PM, then Finish".to_string()
                ),
                (
                    Preset::Weekdays,
                    "Weekdays only, 6:00 AM to 11:00 PM, then Finish".to_string()
                ),
            ]
        );
    }

    #[test]
    fn switching_off_and_deleting_from_the_menu() {
        let dir = TempDir::new("delete");
        let mut schedules = every_day();
        schedules.list.push(evenings());
        let (mut app, _commands) = scheduled_app(&dir, &schedules, monday(10, 0), FOLDING);
        let every_day = |on| MenuAction::ScheduleOn {
            index: 0,
            name: "Every day".to_string(),
            on,
        };
        app.handle(Event::Menu(every_day(false)));
        assert!(!saved_schedules(&dir).list[0].on);
        assert_eq!(app.view().schedules.next, "Next: start folding at 6:00 PM");

        // Delete asks first.
        let ask = MenuAction::AskDeleteSchedule {
            index: 1,
            name: "Evenings".to_string(),
        };
        app.handle(Event::Menu(ask));
        let confirms = CONFIRMS.with(|list| list.take());
        assert_eq!(
            confirms[0].0,
            "Delete the schedule \u{201c}Evenings\u{201d}?"
        );
        // A click in a menu built before the list changed does nothing.
        let stale = MenuAction::DeleteSchedule {
            index: 0,
            name: "Evenings".to_string(),
        };
        app.handle(Event::Menu(stale));
        assert_eq!(saved_schedules(&dir).list.len(), 2);
        app.handle(Event::Menu(confirms[0].1.clone()));
        assert_eq!(saved_schedules(&dir).list.len(), 1);

        // All schedules off, and the missed-schedule choice.
        app.handle(Event::Menu(MenuAction::SchedulesOn(false)));
        app.handle(Event::Menu(MenuAction::IfMissed(IfMissed::Skip)));
        let saved = saved_schedules(&dir);
        assert!(!saved.on);
        assert_eq!(saved.if_missed, IfMissed::Skip);
        assert_eq!(app.view().schedules.next, "Schedules are off");
    }

    #[test]
    fn what_is_saved_in_the_editor_is_used() {
        let dir = TempDir::new("editor");
        let mut schedules = every_day();
        // A "Fold until" that has run: replaced by the next one.
        let mut old = once(
            "Fold until 2:00 PM",
            Date::parse("2026-12-01").unwrap(),
            &[window("10:00", "14:00")],
        );
        old.on = false;
        schedules.list.push(old);
        let (mut app, commands) = scheduled_app(&dir, &schedules, monday(10, 0), PAUSED);
        sent(&commands);

        let edit = MenuAction::EditSchedule {
            index: 0,
            name: "Every day".to_string(),
        };
        app.handle(Event::Menu(edit.clone()));
        let editors = EDITORS.with(|list| list.take());
        assert_eq!(
            editors[0].0,
            Target::Edit {
                index: 0,
                name: "Every day".to_string()
            }
        );
        // Only one editor at a time.
        shown();
        app.handle(Event::Menu(edit));
        assert_eq!(shown(), ["The schedule editor is already open"]);

        let mut changed = editors[0].1.clone();
        changed.name = "Days".to_string();
        changed.windows = vec![window("08:00", "20:00")];
        app.handle(Event::EditorDone {
            target: editors[0].0.clone(),
            result: Ok(Some(changed)),
            causes: causes::built_in(),
        });
        assert_eq!(saved_schedules(&dir).list[0].name, "Days");

        app.handle(Event::Menu(MenuAction::FoldUntil));
        let editors = EDITORS.with(|list| list.take());
        assert_eq!(editors[0].0, Target::Until);
        let until = once(
            "Fold until 3:00 PM",
            Date::parse("2026-12-07").unwrap(),
            &[window("10:00", "15:00")],
        );
        app.handle(Event::EditorDone {
            target: Target::Until,
            result: Ok(Some(until)),
            causes: causes::built_in(),
        });
        let names: Vec<String> = saved_schedules(&dir)
            .list
            .into_iter()
            .map(|schedule| schedule.name)
            .collect();
        assert_eq!(names, ["Days", "Fold until 3:00 PM"]);

        // A problem is shown, nothing is changed.
        app.handle(Event::Menu(MenuAction::AddSchedule));
        app.handle(Event::EditorDone {
            target: Target::Add,
            result: Err("the editor did not open: no display".to_string()),
            causes: causes::built_in(),
        });
        assert_eq!(shown(), ["Schedule not saved"]);
        assert_eq!(saved_schedules(&dir).list.len(), 2);
    }

    #[test]
    fn a_one_time_schedule_switches_itself_off() {
        let dir = TempDir::new("one-time");
        let today = once(
            "Today",
            Date::parse("2026-12-07").unwrap(),
            &[window("10:00", "11:00")],
        );
        let (mut app, commands) = scheduled_app(&dir, &only(today), monday(9, 59), FOLDING);
        tick_at(&mut app, monday(10, 0));
        tick_at(&mut app, monday(11, 0));
        assert_eq!(
            states(&commands),
            vec![to_all(FoldState::Fold), to_all(FoldState::Finish)]
        );
        assert!(!saved_schedules(&dir).list[0].on);
    }

    #[test]
    fn a_mistake_in_the_schedule_file_is_shown_and_kept() {
        let dir = TempDir::new("schedule-mistake");
        let (mut app, commands) = scheduled_app(&dir, &every_day(), monday(10, 0), FOLDING);
        let file = paths_in(&dir).schedule_file.unwrap();
        let broken = "on = true\n[[schedule]]\nname = \"x\"\nwindows = []\ncause = \"mars\"\n";
        std::fs::write(&file, broken).unwrap();
        tick_at(&mut app, monday(10, 1));
        let view = app.view();
        assert!(view.schedules.file_problem.is_some());
        assert!(
            view.lines
                .iter()
                .any(|line| line.starts_with("Schedules not used: the schedule file has a mistake"))
        );
        // Nothing is saved over it, and nothing is stopped.
        app.handle(Event::Menu(MenuAction::AddPreset(Preset::Weekdays)));
        app.handle(Event::Menu(MenuAction::AddSchedule));
        assert!(EDITORS.with(|list| list.take()).is_empty());
        assert_eq!(std::fs::read_to_string(&file).unwrap(), broken);
        tick_at(&mut app, monday(23, 0));
        assert_eq!(states(&commands), vec![]);

        // "Start over" asks, then replaces the file.
        app.handle(Event::Menu(MenuAction::AskResetSchedules));
        let confirms = CONFIRMS.with(|list| list.take());
        assert_eq!(confirms[0].1, MenuAction::ResetSchedules);
        app.handle(Event::Menu(MenuAction::ResetSchedules));
        assert_eq!(saved_schedules(&dir), Schedules::default());
        assert_eq!(app.view().schedules.file_problem, None);
    }

    #[test]
    fn a_file_edited_by_hand_is_read_again() {
        let dir = TempDir::new("by-hand");
        let (mut app, commands) = scheduled_app(&dir, &Schedules::default(), monday(10, 0), PAUSED);
        let file = paths_in(&dir).schedule_file.unwrap();
        schedule::save(&every_day(), &file).unwrap();
        tick_at(&mut app, monday(10, 1));
        assert_eq!(app.view().schedules.list.len(), 1);
        // It wants folding now: that takes effect at once.
        assert_eq!(states(&commands), vec![to_all(FoldState::Fold)]);
        // Saved again so soon after that the file still has the same time.
        let time = fs::metadata(&file).unwrap().modified().unwrap();
        schedule::save(&Schedules::default(), &file).unwrap();
        fs::File::open(&file).unwrap().set_modified(time).unwrap();
        tick_at(&mut app, monday(10, 2));
        assert_eq!(app.view().schedules.list.len(), 0);
    }

    /// The schedule lock, held by someone else (the background runner).
    fn lock_taken() -> Option<ScheduleLock> {
        None
    }

    #[test]
    fn the_tray_waits_while_the_runner_holds_the_lock() {
        let dir = TempDir::new("lock");
        let paths = paths_in(&dir);
        schedule::save(&every_day(), paths.schedule_file.as_deref().unwrap()).unwrap();
        // The tray last ran at 5:00; a question about the 6:00 start is due.
        remembered(
            &dir,
            &Memory {
                last_checked: Some(monday(5, 0)),
                ..Memory::default()
            },
        );
        let (mut app, commands, _control) = new_app_with(quick_config(), paths);
        app.take_schedule_lock = lock_taken;
        app.test_time = Some(monday(7, 0));
        app.ask_missed = record_question;
        app.notify = record_notification;
        let recording: serde_json::Value = serde_json::from_str(RECORDING).unwrap();
        connect(&mut app, recording["initial"].clone()); // paused
        tick_at(&mut app, monday(7, 0) + 1);
        assert!(QUESTIONS.with(|list| list.take()).is_empty());
        assert_eq!(sent(&commands), vec![]);

        // Meanwhile the runner (with "Apply it") folded and noted it down.
        remembered(
            &dir,
            &Memory {
                last_checked: Some(monday(7, 0) + 30),
                reports: vec!["Missed the 6:00 AM start: folding now".to_string()],
                ..Memory::default()
            },
        );
        app.take_schedule_lock = ScheduleLock::for_tests;
        tick_at(&mut app, monday(7, 1));
        // The tray takes over from there: it shows what the runner did and
        // asks nothing.
        assert_eq!(bodies(), ["Missed the 6:00 AM start: folding now"]);
        assert!(QUESTIONS.with(|list| list.take()).is_empty());
    }

    #[test]
    fn running_when_logged_out_undoes_only_its_own_lingering() {
        let dir = TempDir::new("logged-out");
        let (mut app, _commands) =
            scheduled_app(&dir, &Schedules::default(), monday(10, 0), FOLDING);
        let switches = || -> Vec<String> {
            boot_calls()
                .into_iter()
                .filter(|call| call.starts_with("logged out"))
                .collect()
        };
        app.handle(Event::LoggedOut(LoggedOut::Off));
        assert_eq!(app.view().schedules.logged_out, LoggedOut::Off);

        app.handle(Event::Menu(MenuAction::RunWhenLoggedOut(true)));
        assert_eq!(switches(), ["logged out true, undo linger false"]);
        app.handle(Event::LoggedOutSwitched(Switched {
            linger: Some(true),
            problem: None,
            now: LoggedOut::On,
        }));
        assert_eq!(app.view().schedules.logged_out, LoggedOut::On);
        let file = paths_in(&dir).state_dir.unwrap().join(MEMORY_FILE);
        assert!(scheduler::load_memory(&file).linger_by_tray);

        app.handle(Event::Menu(MenuAction::RunWhenLoggedOut(false)));
        assert_eq!(switches(), ["logged out false, undo linger true"]);
        shown();
        app.handle(Event::LoggedOutSwitched(Switched {
            linger: Some(false),
            problem: None,
            now: LoggedOut::Off,
        }));
        assert!(!scheduler::load_memory(&file).linger_by_tray);
        assert_eq!(shown(), Vec::<String>::new());

        // A failure is shown.
        app.handle(Event::LoggedOutSwitched(Switched {
            linger: None,
            problem: Some("systemctl --user enable --now fah-tray-schedule.timer failed".into()),
            now: LoggedOut::Off,
        }));
        assert_eq!(shown(), ["Run schedules when logged out: not changed"]);
    }

    // --- Fans ----------------------------------------------------------------

    /// The inputs sent to the fan thread since the last call.
    fn fan_inputs() -> Vec<FanInput> {
        fan_messages()
            .into_iter()
            .filter_map(|message| match message {
                ToFans::Input(input) => Some(input),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn the_fan_thread_hears_what_the_client_does_and_which_window_is_open() {
        use crate::fans::{Goal, ScheduleFans};
        let dir = TempDir::new("fan-input");
        let mut work = repeating("Work", &Weekday::ALL, &[window("08:00", "17:00")]);
        work.fans = ScheduleFans::Goal(Goal::Max);
        let schedules = Schedules {
            list: vec![work],
            ..Schedules::default()
        };
        let (mut app, _commands) = scheduled_app(&dir, &schedules, monday(9, 0), FOLDING);
        tick_at(&mut app, monday(9, 0) + 1);
        let input = fan_inputs().pop().expect("an input");
        assert_eq!(input.doing, Some(Doing::Folding));
        assert!(input.active, "the tray acts on schedules");
        let window = input.window.expect("the window");
        assert_eq!(window.fans, ScheduleFans::Goal(Goal::Max));
        assert_eq!(window.until, Some(monday(17, 0)));
        assert_eq!(window.schedule, "Work");

        // Told once: nothing changes for a while.
        for second in 2..6 {
            tick_at(&mut app, monday(9, 0) + second);
        }
        assert_eq!(fan_inputs(), vec![]);

        // After the window: none, and the client still reported.
        tick_at(&mut app, monday(17, 30));
        let input = fan_inputs().pop().expect("an input");
        assert_eq!(input.window, None);
        assert_eq!(input.doing, Some(Doing::Folding));
    }

    #[test]
    fn the_fan_thread_hears_when_the_debug_log_is_turned_on() {
        let dir = TempDir::new("fan-log");
        let (mut app, _commands) =
            scheduled_app(&dir, &Schedules::default(), monday(9, 0), FOLDING);
        let mut told = |change: Change| {
            fan_messages();
            app.handle(setting(change));
            let messages = fan_messages();
            let started = |message: &&ToFans| matches!(message, ToFans::LogStarted);
            messages.iter().filter(started).count()
        };
        assert_eq!(told(Change::Switch(Switch::Debug, true)), 1);
        assert_eq!(told(Change::Switch(Switch::Notifications, false)), 0);
        assert_eq!(told(Change::Switch(Switch::Debug, false)), 0);
    }

    #[test]
    fn fan_settings_and_measuring_reach_the_fan_thread() {
        use crate::fans::Goal;
        let dir = TempDir::new("fan-settings");
        let (mut app, _commands) =
            scheduled_app(&dir, &Schedules::default(), monday(9, 0), FOLDING);
        fan_messages();
        app.handle(Event::Menu(MenuAction::Change(Change::Fans(Some(
            Goal::Rpm(5000),
        )))));
        let settings: Vec<FanSettings> = fan_messages()
            .into_iter()
            .filter_map(|message| match message {
                ToFans::Settings(settings) => Some(settings),
                _ => None,
            })
            .collect();
        assert_eq!(settings.len(), 1);
        assert_eq!(settings[0].general, Some(Goal::Rpm(5000)));
        // Saved in the settings file.
        let (saved, _) = config::load(paths_in(&dir).config_file.as_deref());
        assert_eq!(saved.fans_while_folding, Some(Goal::Rpm(5000)));

        // "Measure now…" in the window (which warned first), "Stop
        // measuring fans" in the tray menu.
        app.handle(Event::Menu(MenuAction::OpenSettingsWindow));
        let id = WINDOWS.with(|windows| windows.take())[0].id;
        app.handle(window_line(id, r#"{"action":"measure"}"#));
        app.handle(Event::Menu(MenuAction::StopMeasuringFans));
        let kinds: Vec<&str> = fan_messages()
            .iter()
            .filter_map(|message| match message {
                ToFans::Measure => Some("measure"),
                ToFans::StopMeasuring => Some("stop"),
                _ => None,
            })
            .collect();
        assert_eq!(kinds, ["measure", "stop"]);
    }

    #[test]
    fn what_the_fan_thread_reports_is_shown() {
        use crate::fans::Goal;
        use crate::fans::plan::Notice;
        let dir = TempDir::new("fan-report");
        let (mut app, _commands) =
            scheduled_app(&dir, &Schedules::default(), monday(9, 0), FOLDING);
        shown();
        let report = FanReport {
            view: FanView {
                app: Some("DAMX".to_string()),
                ..FanView::default()
            },
            line: FanLine::Up {
                goal: Goal::Max,
                app: "DAMX".to_string(),
                until: None,
                rpm: vec![6100, 5900],
            },
            notice: Some(Notice {
                title: "Fans not put back".to_string(),
                body: "…".to_string(),
            }),
            ask_measure: true,
            log: Vec::new(),
        };
        app.handle(Event::Fans(report.clone()));
        let view = app.view();
        assert!(
            view.lines
                .contains(&"Fans: Max (DAMX) while folding: 6,100 and 5,900 RPM".to_string()),
            "{:?}",
            view.lines
        );
        assert_eq!(app.settings_view().fans.app.as_deref(), Some("DAMX"));
        assert_eq!(shown(), ["Fans not put back"]);
        // Asked once whether to measure, not every time.
        app.handle(Event::Fans(report));
        let confirms = CONFIRMS.with(|list| list.take());
        assert_eq!(confirms.len(), 1);
        assert!(confirms[0].0.contains("not measured yet"));
    }

    #[test]
    fn quitting_lets_the_fan_thread_put_the_fans_back() {
        let dir = TempDir::new("fan-quit");
        let (mut app, _commands) =
            scheduled_app(&dir, &Schedules::default(), monday(9, 0), FOLDING);
        fan_messages();
        app.finish();
        assert!(
            fan_messages()
                .iter()
                .any(|message| matches!(message, ToFans::Quit(_)))
        );
    }

    /// Instead of the fan thread: answers Quit as it does after putting
    /// the fans back.
    fn answering_fans_start(
        _places: Places,
        _settings: FanSettings,
        _events: Sender<Event>,
    ) -> Option<Sender<ToFans>> {
        let (sender, receiver) = mpsc::channel();
        std::thread::spawn(move || {
            for message in receiver {
                if let ToFans::Quit(done) = message {
                    let _ = done.send(vec![
                        "quitting: putting the fans back first".to_string(),
                        "fans put back (Auto)".to_string(),
                    ]);
                    return;
                }
            }
        });
        Some(sender)
    }

    #[test]
    fn what_the_tray_tells_the_fan_thread_is_logged_when_it_changes() {
        use crate::fans::Goal;
        let dir = TempDir::new("fan-input-log");
        let config = Config {
            debug: true,
            ..Config::default()
        };
        let (mut app, _commands, _control) = new_app_with(config, paths_in(&dir));
        let mut state: serde_json::Value = serde_json::from_str(RECORDING).unwrap();
        state["initial"]["groups"][""]["config"]["paused"] = json!(false);
        connect(&mut app, state["initial"].clone());
        // Sent again every second, but logged only when it changes.
        for _ in 0..3 {
            app.handle(Event::Tick);
        }
        change(&mut app, json!(["groups", "", "config", "paused", true]));
        app.handle(Event::Tick);
        app.handle(Event::Menu(MenuAction::Change(Change::Fans(Some(
            Goal::Max,
        )))));
        let log = std::fs::read_to_string(dir.0.join("state/debug.log")).unwrap();
        let inputs: Vec<&str> = log
            .lines()
            .filter_map(|line| line.split_once("fans: the tray tells the fan thread: the client"))
            .map(|(_, rest)| rest)
            .collect();
        // Before connecting, folding, paused: once each.
        assert_eq!(inputs.len(), 3, "{log}");
        assert!(
            inputs[0].starts_with(" is not running; no schedule window"),
            "{log}"
        );
        assert!(inputs[1].starts_with(" folds; no schedule window"), "{log}");
        assert!(
            inputs[2].starts_with(" computes nothing now; no schedule window"),
            "{log}"
        );
        assert!(
            log.contains(
                "fans: the tray tells the fan thread: Fans while folding Max; after folding \
                 back to how they were; fan app Auto-detect"
            ),
            "{log}"
        );
    }

    #[test]
    fn what_the_fans_did_at_quit_reaches_the_debug_log() {
        let dir = TempDir::new("fan-quit-log");
        let config = Config {
            debug: true,
            ..Config::default()
        };
        let (mut app, _commands, _control) = new_app_with(config, paths_in(&dir));
        app.start_fans = answering_fans_start;
        app.fan_quit_wait = Duration::from_secs(5);
        app.handle(Event::Tick);
        app.finish();
        let log = std::fs::read_to_string(dir.0.join("state/debug.log")).unwrap();
        assert!(
            log.contains("fans: quitting: putting the fans back first")
                && log.contains("fans: fans put back (Auto)"),
            "{log}"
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
