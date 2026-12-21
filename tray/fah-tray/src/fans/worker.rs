//! The fan thread: carries out what plan.rs decides, with the fan app
//! found in fans/mod.rs.
//!
//! The main loop (app.rs) sends it what the client does and which window
//! is open when that changes; it checks every CHECK_EVERY seconds on its
//! own thread, so a fan app that is slow to answer never holds up the tray
//! menu. It reports back what the settings window and the tooltip should
//! show. The logged-out runner (runner.rs) uses the same `Worker` for one
//! check a minute.
//!
//! Besides the rules, it:
//!
//! - notices a wake from sleep (a gap between checks), the charger being
//!   plugged in or out, and the fan app's service restarting (it could not
//!   be reached, or its socket changed);
//! - turns a target in RPM into levels with the measured table (rpm.rs),
//!   then checks the real speed and nudges the levels a few times at most;
//!   with no table yet it asks you once to measure, and does not measure
//!   without asking;
//! - measures the fan speeds when you agreed to (measure.rs), and puts the
//!   fans back afterwards;
//! - puts the fans back when the tray quits.

use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use crate::event::Event;
use crate::fans::custom::CustomCommands;
use crate::fans::measure::{self, Measuring, Probe, Stopped};
use crate::fans::plan::{self, Action, Memory, Notice, Situation, WindowNow};
use crate::fans::rpm::{self, Correction, Sensor, Steer, Table};
use crate::fans::{
    AfterFolding, AppKind, FanApp, Found, Goal, Reading, ScheduleFans, Setting, Setup, power,
};
use crate::scheduler::Doing;
use crate::settings_window::FanView;

/// How often the fan thread checks.
pub const CHECK_EVERY: i64 = 2;

/// While no fan app answers, look again this often.
const LOOK_AGAIN: i64 = 60;

/// What the main loop tells the fan thread whenever it changes.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct FanInput {
    /// What the client does; `None` while it is not running.
    pub doing: Option<Doing>,
    /// The schedule window open now.
    pub window: Option<WindowNow>,
    /// The tray acts on schedules (it holds the schedule lock); until then
    /// the logged-out runner may still be acting, and the fan thread waits.
    pub active: bool,
}

impl FanInput {
    /// For the debug log: "the client folds; schedule window Work (Max)
    /// until 5:00 PM; the tray acts on the fans".
    pub fn words(&self, time: &dyn Fn(i64) -> String) -> String {
        let client = match self.doing {
            Some(Doing::Folding) => "the client folds",
            Some(Doing::Finishing) => "the client finishes its work units",
            Some(Doing::Paused) => "the client is paused",
            None => "the client is not running",
        };
        let window = match &self.window {
            None => "no schedule window".to_string(),
            Some(window) => format!(
                "schedule window {} ({}){}",
                window.schedule,
                match window.fans {
                    ScheduleFans::General => "the general setting".to_string(),
                    ScheduleFans::Goal(goal) => goal.words(),
                    ScheduleFans::Leave => "don't change the fans".to_string(),
                },
                window
                    .until
                    .map(|until| format!(" until {}", time(until)))
                    .unwrap_or_default()
            ),
        };
        let who = if self.active {
            "the tray acts on the fans"
        } else {
            "the logged-out runner still acts on the fans"
        };
        format!("{client}; {window}; {who}")
    }
}

/// The fan settings from the config file.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct FanSettings {
    pub general: Option<Goal>,
    pub after: AfterFolding,
    pub app: AppKind,
    pub custom: CustomCommands,
}

impl FanSettings {
    /// For the debug log: "Fans while folding Max; after folding back to
    /// how they were; fan app Auto-detect".
    pub fn words(&self) -> String {
        format!(
            "Fans while folding {}; after folding {}; fan app {}",
            self.general.map_or_else(|| "Off".to_string(), Goal::words),
            self.after.name(),
            self.app.name()
        )
    }
}

/// Messages to the fan thread.
pub enum ToFans {
    Input(FanInput),
    Settings(FanSettings),
    Measure,
    StopMeasuring,
    /// Put the fans back and end; sends what it did (for the debug log)
    /// on the sender when done.
    Quit(Sender<Vec<String>>),
}

/// What the tooltip says about the fans.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub enum FanLine {
    /// Nothing to say.
    #[default]
    Nothing,
    /// The tray has them up: "Fans: 6,000 RPM (DAMX) until 5:00 PM".
    Up {
        goal: Goal,
        app: String,
        until: Option<i64>,
    },
    Measuring(String),
    /// You changed them: left alone.
    Yours,
    /// The app holds them quiet, and why.
    HeldOff(String),
    OnBattery,
    /// A speed in RPM is wanted, but the fan speeds were not measured yet.
    NotMeasured,
    /// Wanted up, after the 20 seconds that follow a start, a wake or a
    /// plug change: "Fans: Max (DAMX) in a few seconds".
    Soon {
        goal: Goal,
        app: String,
    },
    /// No fan app to ask, or it fails, and why.
    NoApp(String),
    /// Putting them back keeps failing, and why.
    PutBackFailing(String),
}

impl FanLine {
    /// The tooltip line; `time` shows a moment as "5:00 PM".
    pub fn text(&self, time: &dyn Fn(i64) -> String) -> Option<String> {
        Some(match self {
            FanLine::Nothing => return None,
            FanLine::Up { goal, app, until } => match until {
                Some(until) => format!("Fans: {} ({app}) until {}", goal.words(), time(*until)),
                None => format!("Fans: {} ({app}) while folding", goal.words()),
            },
            FanLine::Measuring(progress) => progress.clone(),
            FanLine::Yours => "Fans: you changed them, so the tray leaves them alone".to_string(),
            FanLine::HeldOff(why) => format!("Fans: not turned up: {why}"),
            FanLine::OnBattery => "Fans: not turned up on battery".to_string(),
            FanLine::NotMeasured => {
                "Fans: not turned up: measure the fan speeds first (Settings… → Fans)".to_string()
            }
            FanLine::Soon { goal, app } => {
                format!("Fans: {} ({app}) in a few seconds", goal.words())
            }
            FanLine::NoApp(why) => format!("Fans: not turned up: {why}"),
            FanLine::PutBackFailing(why) => {
                format!("Fans: could not be put back ({why}); trying again")
            }
        })
    }
}

/// What the fan thread reports to the main loop.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct FanReport {
    pub view: FanView,
    pub line: FanLine,
    /// A notification to show.
    pub notice: Option<Notice>,
    /// Ask whether to measure the fan speeds now (once).
    pub ask_measure: bool,
    /// Lines for the debug log.
    pub log: Vec<String>,
}

/// Where the fan thread finds things. Tests point all of it at stand-ins.
#[derive(Clone)]
pub struct Places {
    /// fan-state.json and fan-speeds.json, in the state folder.
    pub memory_file: Option<PathBuf>,
    pub table_file: Option<PathBuf>,
    /// /sys/class/hwmon and /sys/class/power_supply.
    pub hwmon: PathBuf,
    pub power: PathBuf,
    pub setup: Setup,
    /// How long one second of waiting lasts while measuring (tests: none).
    pub second: Duration,
}

impl Places {
    /// The real places, with the tray's state folder.
    pub fn real(state_dir: Option<PathBuf>, setup: Setup) -> Places {
        Places {
            memory_file: state_dir.as_ref().map(|dir| dir.join(plan::MEMORY_FILE)),
            table_file: state_dir.as_ref().map(|dir| dir.join(rpm::TABLE_FILE)),
            hwmon: PathBuf::from(rpm::HWMON),
            power: PathBuf::from(power::POWER_SUPPLIES),
            setup,
            second: Duration::from_secs(1),
        }
    }
}

/// Opens a fan app (fans::open); swapped in tests.
pub type Open = fn(AppKind, &Setup) -> (Option<Box<dyn FanApp>>, Found);

/// Who runs the fan checks.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Runs {
    /// The tray: a check every CHECK_EVERY seconds. Its start counts as a
    /// disturbance (it may have just started after a crash).
    Tray,
    /// The logged-out runner: one check a minute, each a new start.
    LoggedOut,
}

impl Runs {
    /// A gap longer than this between checks counts as a wake.
    fn gap(self) -> i64 {
        match self {
            Runs::Tray => plan::GAP,
            Runs::LoggedOut => plan::RUNNER_GAP,
        }
    }
}

/// How long quitting (or switching fan apps) may keep trying to put the
/// fans back. The main loop waits a little longer (app.rs); whatever is not
/// done by then stays in fan-state.json for the next start or the runner.
const PUT_BACK_NOW_FOR: Duration = Duration::from_secs(12);

/// What came of putting the fans back with one app.
enum PutBack {
    Done,
    /// The app shows something else than the tray's level: you changed it.
    Yours,
    /// It failed; and what that left (`After`).
    Failed(String, After),
}

/// What a failed put-back left.
enum After {
    /// Nothing was written (the app could not be read or reached).
    Untouched,
    /// A write failed, and the app shows this now (perhaps some fans
    /// changed and not others).
    Shows(Setting),
    /// A write failed and the app cannot say what it shows now.
    Unknown,
}

impl After {
    /// What the app shows after a write that failed.
    fn of(app: &mut dyn FanApp) -> After {
        match shows(app) {
            Some(setting) => After::Shows(setting),
            None => After::Unknown,
        }
    }

    /// The next try's condition, from the one the put-back had before:
    /// a half-done write is not your change, so the condition follows what
    /// the fans show, or is dropped while that is unknown (the next try
    /// then writes whatever the fans show).
    fn guard(self, before: Option<Setting>) -> Option<Setting> {
        match self {
            After::Untouched => before,
            After::Shows(setting) => before.map(|_| setting),
            After::Unknown => None,
        }
    }
}

/// Reads before putting the fans back with `app`: `Some` when that settles
/// it (they are back already, you changed them since, or the app cannot be
/// read: no writing blind), `None` when they must be set.
fn before_put_back(app: &mut dyn FanApp, restore: &plan::Restore) -> Option<PutBack> {
    match app.read() {
        Err(problem) => Some(PutBack::Failed(problem, After::Untouched)),
        // The app holds the fans quiet (Quiet profile): nothing is written
        // then; tried again later.
        Ok(Reading {
            hold_off: Some(why),
            ..
        }) => Some(PutBack::Failed(format!("not now: {why}"), After::Untouched)),
        Ok(reading) => {
            // An app that cannot say what it is set to: just put back.
            let setting = reading.setting?;
            if app.back(&setting, &restore.to) {
                return Some(PutBack::Done);
            }
            match &restore.only_if {
                Some(only_if) if !app.same(&setting, only_if) => Some(PutBack::Yours),
                _ => None,
            }
        }
    }
}

/// Sets the fans back with `app`.
fn write_put_back(app: &mut dyn FanApp, restore: &plan::Restore) -> PutBack {
    match app.set(&restore.to, None) {
        Ok(()) => PutBack::Done,
        Err(problem) => PutBack::Failed(problem, After::of(app)),
    }
}

/// What the app shows now, if it can say (after a write that failed, which
/// may have changed some fans and not others).
fn shows(app: &mut dyn FanApp) -> Option<Setting> {
    app.read().ok().and_then(|reading| reading.setting)
}

/// What the app shows now (after a write that failed), if it can say and
/// still shows where the tray holds the fans (`scope`): a reading of
/// another asusctl profile says nothing about the one the tray changed.
fn shows_within(app: &mut dyn FanApp, scope: Option<&Setting>) -> Option<Setting> {
    let shown = shows(app)?;
    match scope {
        Some(scope) if !app.covers(scope) => None,
        _ => Some(shown),
    }
}

/// What the app shows right after it took `asked`: what it reads, or
/// `asked` itself for an app that cannot say what it is set to (a custom
/// command without a read command). `None` if the read failed: what it
/// shows is unknown then (a custom read command answers in its own words,
/// never as `asked`).
fn read_back(app: &mut dyn FanApp, asked: &Setting) -> Option<Setting> {
    app.read()
        .ok()
        .map(|reading| reading.setting.unwrap_or_else(|| asked.clone()))
}

/// A reading for the debug log: "Levels([30, 30])", or that there is none.
fn setting_words(setting: Option<&Setting>) -> String {
    match setting {
        Some(setting) => format!("{setting:?}"),
        None => "nothing it can read (Auto)".to_string(),
    }
}

/// Where the tray holds the fans, as the app showed it: after the last
/// write, or (while that is not confirmed) before the fans went up.
fn scope_of(held: &plan::Held) -> &Setting {
    match (&held.set, &held.before) {
        (Setting::Saved(_), _) | (_, None) => &held.set,
        (_, Some(before)) => before,
    }
}

pub struct Worker {
    places: Places,
    settings: FanSettings,
    input: FanInput,
    open: Open,
    app: Option<Box<dyn FanApp>>,
    found: Found,
    look_again_at: i64,
    memory: Memory,
    saved: Memory,
    last_read: Option<i64>,
    instance: Option<String>,
    app_down: bool,
    battery: Option<bool>,
    sensors: Vec<Sensor>,
    table: Option<Table>,
    /// Steering towards a target in RPM.
    correction: Option<(u32, Correction)>,
    started: bool,
    runs: Runs,
    asked_to_measure: bool,
    /// Why the fans could not go up at the last try (no table, no app).
    blocked: Option<FanLine>,
    measuring: Option<String>,
    line: FanLine,
    last_report: Option<(FanView, FanLine)>,
    /// A write would go elsewhere than where the tray holds the fans
    /// (FanApp::covers): said once.
    elsewhere: bool,
    /// The earlier record could not be read and was moved aside: said at
    /// the first check.
    unreadable: Option<Notice>,
    /// The earlier record could not be read nor moved aside: nothing is
    /// saved over it (so the fans are not turned up either).
    record_problem: Option<String>,
}

/// Now, in seconds since 1970.
pub fn now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |time| time.as_secs() as i64)
}

impl Worker {
    pub fn new(places: Places, settings: FanSettings, open: Open, runs: Runs) -> Worker {
        // A record that is there but cannot be read may still say what to
        // put back: it is moved aside, never written over, and you are
        // told. If it cannot even be moved, nothing is written in its place.
        let mut unreadable = None;
        let mut record_problem = None;
        let memory = match places.memory_file.as_deref() {
            Some(path) => match plan::load_checked(path) {
                Ok(memory) => memory,
                Err(problem) => {
                    let aside = path.with_extension("json.unreadable");
                    match std::fs::rename(path, &aside) {
                        Ok(()) => {
                            unreadable = Some(Notice {
                                title: "Earlier fan record unreadable".to_string(),
                                body: format!(
                                    "The tray could not read what it had done to the fans \
                                 ({problem}); it is kept as {}. Check in your fan app that \
                                 the fans are as you want them.",
                                    aside.display()
                                ),
                            })
                        }
                        Err(error) => {
                            record_problem = Some(format!(
                                "{} cannot be read ({problem}) or moved aside ({error})",
                                path.display()
                            ))
                        }
                    }
                    Memory::default()
                }
            },
            None => Memory::default(),
        };
        Worker {
            unreadable,
            record_problem,
            places,
            settings,
            input: FanInput::default(),
            open,
            app: None,
            found: Found::default(),
            look_again_at: 0,
            saved: memory.clone(),
            memory,
            last_read: None,
            instance: None,
            app_down: false,
            battery: None,
            sensors: Vec::new(),
            table: None,
            correction: None,
            started: false,
            runs,
            asked_to_measure: false,
            blocked: None,
            measuring: None,
            line: FanLine::Nothing,
            last_report: None,
            elsewhere: false,
        }
    }

    pub fn set_input(&mut self, input: FanInput) {
        if input.active && !self.input.active {
            // The tray takes over from the logged-out runner, which may
            // have changed the fans meanwhile: start from what it saved.
            if let Some(path) = &self.places.memory_file {
                self.memory = plan::load(path);
                self.saved = self.memory.clone();
            }
        }
        self.input = input;
    }

    /// New settings. A change of fan app (or of your commands) while the
    /// tray has the fans up puts them back with the old app first; what
    /// it cannot put back stays for the old app (`Memory::others`).
    pub fn use_settings(&mut self, settings: FanSettings, now: i64) -> Vec<String> {
        let mut log = Vec::new();
        let app_changed =
            settings.app != self.settings.app || settings.custom != self.settings.custom;
        if app_changed {
            // Only while the tray acts on the fans: until then the
            // logged-out runner does, and its put-backs stay for later.
            if self.input.active && (self.memory.held.is_some() || self.memory.restore.is_some()) {
                log.push(
                    "the fan app was changed: putting the fans back with the old one first"
                        .to_string(),
                );
                self.put_back_now(now, Instant::now() + PUT_BACK_NOW_FOR, &mut log);
            }
            self.app = None;
            self.found = Found::default();
            self.look_again_at = now;
            self.blocked = None;
            self.correction = None;
        }
        self.places.setup.custom = settings.custom.clone();
        self.settings = settings;
        self.save();
        log
    }

    /// Finds the fan app if there is none yet (again every LOOK_AGAIN
    /// seconds while none answers), its fan sensors and its table.
    fn ensure_app(&mut self, now: i64, log: &mut Vec<String>) {
        if self.app.is_some() || now < self.look_again_at {
            return;
        }
        let (app, found) = (self.open)(self.settings.app, &self.places.setup);
        // (The logged-out runner starts anew every minute: only a problem is
        // worth a line in the journal each time.)
        if found != self.found && (self.runs == Runs::Tray || app.is_none()) {
            log.extend(found.lines.iter().map(|line| format!("fan app: {line}")));
        }
        self.found = found;
        match app {
            Some(app) => {
                self.sensors = rpm::find_sensors(&self.places.hwmon);
                self.table = self
                    .places
                    .table_file
                    .as_deref()
                    .and_then(rpm::load_table)
                    .filter(|table| table.app == app.kind().key());
                self.app = Some(app);
                self.app_down = false;
            }
            None => self.look_again_at = now + LOOK_AGAIN,
        }
    }

    /// A hold or a put-back of another fan app than `kind` (you switched
    /// apps, or auto-detect found another), or of other custom commands
    /// than the ones in use (you changed them), is moved to
    /// `memory.others`, to be done by its own app or commands, never by
    /// these. `own`: this worker's app (`None`: auto-detect, none found yet;
    /// whatever it finds, it never picks custom commands, so theirs are
    /// someone else's already).
    fn adopt_others(&mut self, own: Option<AppKind>, now: i64, log: &mut Vec<String>) {
        let current = self.places.setup.custom.clone();
        let foreign = |app: AppKind, custom: &Option<CustomCommands>| match own {
            Some(kind) => {
                app != kind
                    || (app == AppKind::Custom
                        && custom.as_ref().is_some_and(|old| *old != current))
            }
            None => app == AppKind::Custom,
        };
        if let Some(held) = self
            .memory
            .held
            .take_if(|held| foreign(held.app, &held.custom))
        {
            log.push(format!(
                "the fans were turned up with {}: putting them back with it",
                held.app.name()
            ));
            let to = plan::back_to(self.settings.after, held.before.as_ref());
            let only_if = (!held.pending).then_some(held.set);
            let mut restore = plan::Restore::new(held.app, to, only_if, now);
            restore.custom = held.custom;
            self.memory.others.push(restore);
            self.correction = None;
        }
        if let Some(restore) = self
            .memory
            .restore
            .take_if(|restore| foreign(restore.app, &restore.custom))
        {
            self.memory.others.push(restore);
        }
        if self
            .memory
            .last
            .as_ref()
            .is_some_and(|last| foreign(last.app, &last.custom))
        {
            self.memory.last = None;
        }
    }

    /// The fan app whose holds and put-backs are this worker's own: the one
    /// in use, or, while it cannot be opened, the one chosen in the settings
    /// window (with auto-detect, `None` until one answers: then only custom
    /// commands' are known not to be its own).
    fn own_kind(&self) -> Option<AppKind> {
        match self.app.as_ref() {
            Some(app) => Some(app.kind()),
            None => (self.settings.app != AppKind::Auto).then_some(self.settings.app),
        }
    }

    /// Notes before writing a put-back (`which`: `None` for
    /// `memory.restore`, else that one of `memory.others`) that it is being
    /// written: no condition any more, saved. If the tray stops halfway, the
    /// next try finishes it instead of taking the half-set fans for yours.
    /// If that cannot be saved, nothing is written (`Err`), and the
    /// put-back keeps its condition, to be tried again.
    fn writing_put_back(&mut self, which: Option<usize>) -> Result<(), String> {
        fn slot(memory: &mut Memory, which: Option<usize>) -> Option<&mut plan::Restore> {
            match which {
                None => memory.restore.as_mut(),
                Some(index) => memory.others.get_mut(index),
            }
        }
        let guard = slot(&mut self.memory, which).and_then(|restore| restore.only_if.take());
        let saved = self.save_now();
        if saved.is_err()
            && let Some(restore) = slot(&mut self.memory, which)
        {
            restore.only_if = guard;
        }
        saved
    }

    /// Tries the put-backs of other fan apps (or other custom commands)
    /// that are due, each with its own app.
    fn retry_others(&mut self, now: i64, log: &mut Vec<String>, notice: &mut Option<Notice>) {
        let mut index = 0;
        while index < self.memory.others.len() {
            let pending = self.memory.others[index].clone();
            if now < pending.next_try {
                index += 1;
                continue;
            }
            let name = pending.app.name();
            let mut setup = self.places.setup.clone();
            if let Some(custom) = &pending.custom {
                setup.custom = custom.clone();
            }
            let result = match (self.open)(pending.app, &setup) {
                (None, _) => PutBack::Failed(format!("{name} is not available"), After::Untouched),
                (Some(mut app), _) => match before_put_back(&mut *app, &pending) {
                    Some(result) => result,
                    None => match self.writing_put_back(Some(index)) {
                        Ok(()) => write_put_back(&mut *app, &pending),
                        Err(problem) => PutBack::Failed(problem, After::Untouched),
                    },
                },
            };
            match result {
                PutBack::Done => {
                    log.push(format!("fans put back with {name} ({:?})", pending.to));
                    self.memory.others.remove(index);
                }
                PutBack::Yours => {
                    log.push(format!(
                        "you changed the fans in {name} meanwhile: not putting them back"
                    ));
                    self.memory.others.remove(index);
                }
                PutBack::Failed(problem, after) => {
                    log.push(format!(
                        "putting the fans back with {name} failed: {problem}"
                    ));
                    let entry = &mut self.memory.others[index];
                    entry.only_if = after.guard(pending.only_if.clone());
                    let (_, told) = plan::tried(entry, Err(problem), now, name);
                    if told.is_some() {
                        *notice = told;
                    }
                    index += 1;
                }
            }
        }
    }

    /// A put-back for custom commands remembers which commands: the ones in
    /// use when it was made.
    fn stamp_custom(&mut self) {
        let current = &self.places.setup.custom;
        if let Some(restore) = self.memory.restore.as_mut()
            && restore.app == AppKind::Custom
            && restore.custom.is_none()
        {
            restore.custom = Some(current.clone());
        }
    }

    /// One check. Returns a report when something to show changed.
    pub fn check(&mut self, now: i64) -> Option<FanReport> {
        let mut log = Vec::new();
        let mut notice = None;
        let mut ask_measure = false;
        if !self.input.active || self.measuring.is_some() {
            return None;
        }
        if let Some(unreadable) = self.unreadable.take() {
            log.push(unreadable.body.clone());
            notice = Some(unreadable);
        }
        self.ensure_app(now, &mut log);
        self.adopt_others(self.own_kind(), now, &mut log);
        self.retry_others(now, &mut log, &mut notice);
        let on_battery = power::fans_on_battery(&self.places.power);
        let mut disturbed = false;
        // The start counts from when the fan app answers: after a reboot its
        // service may come up later than the tray.
        if !self.started && self.app.is_some() {
            self.started = true;
            disturbed = self.runs == Runs::Tray;
        }
        if self.battery.is_some_and(|before| before != on_battery) {
            log.push(if on_battery {
                "the charger was unplugged".to_string()
            } else {
                "the charger was plugged in".to_string()
            });
            disturbed = true;
        }
        self.battery = Some(on_battery);
        let mut situation = Situation {
            now,
            doing: self.input.doing,
            window: self.input.window.clone(),
            general: self.settings.general,
            after: self.settings.after,
            on_battery,
            disturbed,
            gap: self.runs.gap(),
            put_back_elsewhere: false,
            goal_unmeasured: false,
        };
        if plan::observe(&mut self.memory, &situation) {
            log.push("a gap between checks: the computer was asleep".to_string());
            situation.disturbed = true;
        }
        let want = plan::wanted(&self.memory, &situation);
        // A table measured with other sensors than the ones found now (they
        // were not there yet when the app was found), or, before the fans go
        // to a speed in RPM, a sensor that does not answer any more: look for
        // them again. (Reading them asks the fans' own chip each time.)
        let to_set = want.as_ref().map(|want| want.goal);
        let goes_to_rpm = matches!(to_set, Some(Goal::Rpm(_)))
            && to_set != self.memory.held.as_ref().map(|held| held.goal);
        if self.table.is_some()
            && (!self.table_fits()
                || goes_to_rpm
                    && rpm::read_rpm(&self.places.hwmon, &self.sensors)
                        .iter()
                        .any(Option::is_none))
        {
            self.sensors = rpm::find_sensors(&self.places.hwmon);
        }

        if self.app.is_none() {
            let waiting = self.memory.restore.is_some() || !self.memory.others.is_empty();
            self.line = if waiting {
                // Not a quiet tooltip while fans wait to be put back.
                FanLine::PutBackFailing(self.no_app_words())
            } else if want.is_some() || self.memory.held.is_some() {
                FanLine::NoApp(self.no_app_words())
            } else {
                FanLine::Nothing
            };
            self.save();
            return self.report(log, notice, ask_measure);
        }

        // Read the app only when needed: not on battery unless something
        // must be put back, and not every check while the fans cannot go
        // up anyway (DAMX writes every request to its log).
        let recently = self
            .last_read
            .is_some_and(|read| now - read < plan::READ_EVERY);
        let nothing_to_put_back = self.memory.held.is_none() && self.memory.restore.is_none();
        let throttled = ((self.blocked.is_some() || self.app_down)
            && recently
            && self.memory.restore.is_none())
            || (on_battery && nothing_to_put_back);
        let app = self.app.as_mut()?;
        let reading = (plan::needs_reading(&self.memory, want.as_ref(), now, self.last_read)
            && !throttled)
            .then(|| app.read());
        if let Some(result) = &reading {
            self.last_read = Some(now);
            match result {
                Ok(read) => {
                    let restarted = self.app_down
                        || (read.instance.is_some()
                            && self.instance.is_some()
                            && read.instance != self.instance);
                    if restarted {
                        log.push(format!("{} answers again (restarted?)", app.kind().name()));
                        situation.disturbed = true;
                    }
                    self.app_down = false;
                    if read.instance.is_some() {
                        self.instance = read.instance.clone();
                    }
                }
                Err(problem) => {
                    if !self.app_down {
                        log.push(format!("{}: {problem}", app.kind().name()));
                    }
                    self.app_down = true;
                }
            }
        }
        situation.put_back_elsewhere = self.put_back_elsewhere();
        situation.goal_unmeasured = want
            .as_ref()
            .is_some_and(|want| self.target_for(want.goal).is_none());
        let app = self.app.as_ref()?;
        let outcome = {
            let app = &**app;
            let same = |a: &Setting, b: &Setting| app.same(a, b);
            plan::decide(
                &mut self.memory,
                &situation,
                want.as_ref(),
                reading.as_ref(),
                &same,
            )
        };
        log.extend(outcome.log);
        self.stamp_custom();
        self.scope_put_back(None);
        // Held off (Quiet): remember why, so the app is not read every check.
        match &reading {
            Some(Ok(Reading {
                hold_off: Some(why),
                ..
            })) if self.memory.held.is_none() => {
                self.blocked = Some(FanLine::HeldOff(why.clone()));
            }
            Some(Ok(_)) if matches!(self.blocked, Some(FanLine::HeldOff(_))) => self.blocked = None,
            _ => {}
        }
        for action in outcome.actions {
            self.carry_out(
                action,
                reading.as_ref(),
                outcome.reconciling,
                now,
                &mut log,
                &mut notice,
                &mut ask_measure,
            );
        }
        self.steer(now, &mut log);
        self.line = self.line_now(&situation, want.as_ref(), reading.as_ref());
        self.save();
        self.report(log, notice, ask_measure)
    }

    /// The level to set for a goal, and the RPM for an app that takes RPM
    /// itself. `None` for a speed in RPM without a measured table.
    fn target_for(&self, goal: Goal) -> Option<(Setting, Option<u32>)> {
        let app = self.app.as_ref()?;
        let fans = app.fan_names().len().max(1);
        // Levels stop at the app's top level (99 for DAMX): only Goal::Max
        // gives the app's own Max mode.
        let top = app.top_level();
        Some(match goal {
            Goal::Max => (Setting::Max, None),
            Goal::Percent(percent) => (Setting::Levels(vec![percent.min(top); fans]), None),
            Goal::Rpm(rpm) if app.takes_rpm() => (Setting::Levels(vec![top; fans]), Some(rpm)),
            Goal::Rpm(rpm) => {
                // Only a table measured with the sensors found now: one
                // from other sensors says nothing about these fans.
                let table = self.table.as_ref().filter(|_| self.table_fits())?;
                let levels = table.levels_for(rpm);
                let levels = if levels.len() == fans {
                    levels
                } else {
                    // The app's fans do not match the sensors one to one:
                    // one level for all, the highest.
                    vec![levels.iter().copied().max().unwrap_or(top); fans]
                };
                let levels = levels.into_iter().map(|level| level.min(top)).collect();
                (Setting::Levels(levels), Some(rpm))
            }
        })
    }

    /// Carries out one action.
    #[allow(clippy::too_many_arguments)]
    fn carry_out(
        &mut self,
        action: Action,
        reading: Option<&Result<Reading, String>>,
        reconciling: bool,
        now: i64,
        log: &mut Vec<String>,
        notice: &mut Option<Notice>,
        ask_measure: &mut bool,
    ) {
        let Some(app) = self.app.as_ref() else { return };
        let name = app.kind().name();
        let kind = app.kind();
        match action {
            Action::Raise(goal) | Action::Change(goal) => {
                let Some((setting, rpm)) = self.target_for(goal) else {
                    if !self.asked_to_measure {
                        self.asked_to_measure = true;
                        *ask_measure = true;
                    }
                    log.push(format!(
                        "{} wanted, but the fan speeds were not measured yet",
                        goal.words()
                    ));
                    self.blocked = Some(FanLine::NotMeasured);
                    return;
                };
                let raise = matches!(action, Action::Raise(_));
                let before = match (raise, reading) {
                    (true, Some(Ok(reading))) => {
                        let same = |a: &Setting, b: &Setting| app.same(a, b);
                        plan::before_for_raise(&self.memory, reading, &same, reconciling)
                    }
                    _ => None,
                };
                // Up only from a reading that says how the fans are set:
                // without it, "back to how they were" would have nothing to
                // go back to (except for an app that can never say: custom
                // commands without a read command put back with theirs).
                let unknown = matches!(reading, Some(Ok(Reading { setting: None, .. })));
                if raise && before.is_none() && unknown && app.shows_setting() {
                    let line = FanLine::NoApp(format!("{name} did not say how the fans are set"));
                    if self.blocked.as_ref() != Some(&line) {
                        log.push(format!(
                            "{name} did not say how the fans are set: not turning them up"
                        ));
                    }
                    self.blocked = Some(line);
                    return;
                }
                if !raise && !self.may_write(log) {
                    return;
                }
                // Remember first, then write: a crash right after the write
                // must still find what to put back.
                let snapshot = self.memory.clone();
                if raise {
                    plan::raised(
                        &mut self.memory,
                        kind,
                        goal,
                        setting.clone(),
                        before.clone(),
                        now,
                    );
                } else {
                    plan::set_again(&mut self.memory, goal, setting.clone());
                }
                // Not confirmed until the app shows it (`pending`), and with
                // the commands it was set with.
                let custom = (kind == AppKind::Custom).then(|| self.places.setup.custom.clone());
                if let Some(held) = self.memory.held.as_mut() {
                    held.pending = true;
                    if raise {
                        held.custom = custom;
                    }
                }
                if let Err(problem) = self.save_now() {
                    log.push(format!("fans not turned up: {problem}"));
                    self.memory = snapshot;
                    self.blocked = Some(FanLine::NoApp(problem));
                    return;
                }
                let scope = if raise {
                    before.clone()
                } else {
                    snapshot.held.as_ref().map(|held| scope_of(held).clone())
                };
                let Some(app) = self.app.as_mut() else { return };
                if let Err(problem) = app.set(&setting, rpm) {
                    log.push(format!("{name} did not turn the fans up: {problem}"));
                    self.blocked = Some(FanLine::NoApp(problem));
                    // It may have changed some fans and not others (NBFC and
                    // CoolerControl set one fan at a time).
                    let now_shows = shows_within(&mut **app, scope.as_ref());
                    let unchanged = now_shows.as_ref().is_some_and(|now_shows| {
                        let old = if raise {
                            before.as_ref()
                        } else {
                            snapshot.held.as_ref().map(|held| &held.set)
                        };
                        old.is_some_and(|old| app.same(now_shows, old))
                    });
                    self.memory = snapshot;
                    if unchanged {
                        return;
                    }
                    match self.memory.held.as_mut() {
                        // A goal change half done: the tray still holds the
                        // fans, at whatever they show now (not your change);
                        // if that is unknown, the next check sets them again
                        // instead of taking what it reads as yours.
                        Some(held) => match now_shows {
                            Some(now_shows) => held.set = now_shows,
                            None => {
                                held.pending = true;
                                self.memory.reconcile_due = true;
                            }
                        },
                        // A raise half done (or unknown): put back what was
                        // there before, whatever the fans show now.
                        None => {
                            log.push("the fans may be half changed: putting them back".to_string());
                            let to = plan::back_to(self.settings.after, before.as_ref());
                            self.memory.restore = Some(plan::Restore::new(kind, to, None, now));
                            // Automatic for where the tray wrote (that
                            // profile), whatever is active by then.
                            self.scope_put_back(before.as_ref());
                        }
                    }
                    return;
                }
                log.push(format!(
                    "fans set to {} ({setting:?}) with {name}",
                    goal.words()
                ));
                self.blocked = None;
                self.took(goal, &setting, now);
                self.start_correction(goal, &setting);
            }
            Action::Reapply => {
                let Some(held) = self.memory.held.clone() else {
                    return;
                };
                if !self.may_write(log) {
                    // Set again once it is back.
                    self.memory.reconcile_due = true;
                    return;
                }
                let target = self.target_for(held.goal);
                let (setting, rpm) = target.unwrap_or((held.set.clone(), None));
                // Not confirmed until the app shows it; not written unless
                // that is saved.
                if let Some(held) = self.memory.held.as_mut() {
                    held.pending = true;
                }
                if let Err(problem) = self.save_now() {
                    log.push(format!("fans not set again: {problem}"));
                    if let Some(now_held) = self.memory.held.as_mut() {
                        now_held.pending = held.pending;
                    }
                    return;
                }
                let Some(app) = self.app.as_mut() else { return };
                match app.set(&setting, rpm) {
                    Ok(()) => {
                        log.push(format!("fans set again to {}", held.goal.words()));
                        self.took(held.goal, &setting, now);
                        self.start_correction(held.goal, &setting);
                    }
                    Err(problem) => {
                        log.push(format!(
                            "{name} did not set the fans again: {problem}; trying again soon"
                        ));
                        // Whatever it shows now is not your change; and try
                        // again after a moment.
                        let now_shows = shows_within(&mut **app, Some(scope_of(&held)));
                        if let Some(held) = self.memory.held.as_mut() {
                            held.pending = now_shows.is_none();
                            if let Some(now_shows) = now_shows {
                                held.set = now_shows;
                            }
                        }
                        self.memory.reconcile_due = true;
                        self.memory.settle_until = Some(now + plan::RETRY_SOON);
                    }
                }
            }
            Action::Restore => {
                let Some(restore) = self.memory.restore.clone() else {
                    return;
                };
                // Read first (decide did, with this check's reading); a
                // reading that failed means trying again later, not writing
                // blind.
                let checked = {
                    let Some(app) = self.app.as_mut() else { return };
                    match reading {
                        Some(Ok(read))
                            if read
                                .setting
                                .as_ref()
                                .is_some_and(|setting| app.back(setting, &restore.to)) =>
                        {
                            Some(PutBack::Done)
                        }
                        Some(Ok(_)) => None,
                        Some(Err(problem)) => {
                            Some(PutBack::Failed(problem.clone(), After::Untouched))
                        }
                        None => before_put_back(&mut **app, &restore),
                    }
                };
                let result = match checked {
                    Some(result) => result,
                    None => match self.writing_put_back(None) {
                        Ok(()) => {
                            let Some(app) = self.app.as_mut() else { return };
                            write_put_back(&mut **app, &restore)
                        }
                        Err(problem) => PutBack::Failed(problem, After::Untouched),
                    },
                };
                self.correction = None;
                let result = match result {
                    PutBack::Done => {
                        log.push(format!("fans put back ({:?})", restore.to));
                        Ok(())
                    }
                    PutBack::Yours => {
                        log.push(
                            "you changed the fans meanwhile: not putting them back".to_string(),
                        );
                        Ok(())
                    }
                    PutBack::Failed(problem, after) => {
                        log.push(format!("putting the fans back failed: {problem}"));
                        if let Some(pending) = self.memory.restore.as_mut() {
                            pending.only_if = after.guard(restore.only_if.clone());
                        }
                        Err(problem)
                    }
                };
                *notice =
                    plan::restore_result(&mut self.memory, result, now, name).or(notice.take());
            }
        }
    }

    /// The app took `asked` (for `goal`): what it shows now is the tray's.
    /// If it cannot be read just now, the write stays unconfirmed
    /// (`pending`): not compared with your changes, and set once more after
    /// a while (at most every READ_EVERY seconds, should reading keep
    /// failing).
    fn took(&mut self, goal: Goal, asked: &Setting, now: i64) {
        let scope = self.memory.held.as_ref().map(|held| scope_of(held).clone());
        let shown = self
            .app
            .as_mut()
            .and_then(|app| read_back(&mut **app, asked));
        // Another profile came between the write and the read: what it
        // shows is not where the tray holds the fans; that stays the hold's
        // (unconfirmed), not the other profile.
        let elsewhere = match (&scope, self.app.as_ref()) {
            (Some(scope), Some(app)) => !app.covers(scope),
            _ => false,
        };
        let shown = shown.filter(|_| !elsewhere);
        plan::set_again(
            &mut self.memory,
            goal,
            shown.clone().unwrap_or_else(|| asked.clone()),
        );
        if shown.is_none() {
            if let Some(held) = self.memory.held.as_mut() {
                held.pending = true;
            }
            let later = now + plan::READ_EVERY;
            self.memory.settle_until = Some(
                self.memory
                    .settle_until
                    .map_or(later, |until| until.max(later)),
            );
        }
    }

    /// True while the waiting put-back is for somewhere the app does not
    /// show now (another asusctl profile): see Situation.
    fn put_back_elsewhere(&self) -> bool {
        let (Some(app), Some(restore)) = (self.app.as_ref(), self.memory.restore.as_ref()) else {
            return false;
        };
        restore.app == app.kind()
            && [Some(&restore.to), restore.only_if.as_ref()]
                .into_iter()
                .flatten()
                .find(|setting| matches!(setting, Setting::Saved(_)))
                .is_some_and(|scope| !app.covers(scope))
    }

    /// False (said once) while a write would go elsewhere than where the
    /// tray holds the fans: another asusctl profile, a CoolerControl
    /// channel that came since (FanApp::covers).
    fn may_write(&mut self, log: &mut Vec<String>) -> bool {
        let (Some(app), Some(held)) = (self.app.as_ref(), self.memory.held.as_ref()) else {
            return true;
        };
        let covered = app.covers(scope_of(held));
        if !covered && !self.elsewhere {
            log.push(format!(
                "{} is not where the tray holds the fans (another profile, or a new \
                 channel): not writing until it is back",
                app.kind().name()
            ));
        }
        self.elsewhere = !covered;
        covered
    }

    /// A put-back to automatic covers just what the tray held (its
    /// condition, or the hold that ended, says what): that asusctl
    /// profile, those CoolerControl channels (FanApp::auto_for).
    /// `scope`: what the app showed where the tray changed the fans, when
    /// the caller knows (the reading before a raise, the hold's).
    fn scope_put_back(&mut self, scope: Option<&Setting>) {
        let (Some(app), Some(restore)) = (self.app.as_ref(), self.memory.restore.as_mut()) else {
            return;
        };
        if restore.to != Setting::Auto || restore.app != app.kind() {
            return;
        }
        let last = self
            .memory
            .last
            .as_ref()
            .filter(|last| last.app == restore.app);
        // The first that names where (a reading: an asusctl profile, the
        // CoolerControl channels), not just levels.
        let named = [
            scope,
            restore.only_if.as_ref(),
            last.map(|last| &last.set),
            last.and_then(|last| last.before.as_ref()),
        ]
        .into_iter()
        .flatten()
        .find(|setting| matches!(setting, Setting::Saved(_)));
        if let Some(held) = named {
            restore.to = app.auto_for(held);
        }
    }

    /// True if the measured table was measured with the sensors found now
    /// (by device name and file, so hwmonN numbers do not matter).
    fn table_fits(&self) -> bool {
        self.table.as_ref().is_some_and(|table| {
            table.fans.len() == self.sensors.len()
                && table.fans.iter().zip(&self.sensors).all(|(fan, sensor)| {
                    fan.sensor.device == sensor.device && fan.sensor.file == sensor.file
                })
        })
    }

    /// Starts steering towards a target in RPM (when the sensors found now
    /// are the ones the table was measured with, one per fan of the app).
    fn start_correction(&mut self, goal: Goal, setting: &Setting) {
        self.correction = None;
        let (Goal::Rpm(rpm), Setting::Levels(levels), Some(table)) = (goal, setting, &self.table)
        else {
            return;
        };
        if self.app.as_ref().is_some_and(|app| app.takes_rpm())
            || levels.len() != self.sensors.len()
            || !self.table_fits()
        {
            return;
        }
        let top = self.app.as_ref().map_or(100, |app| app.top_level());
        self.correction = Some((
            rpm,
            Correction::new(table.reachable(rpm), levels.clone(), top),
        ));
    }

    /// One step of steering towards the target speed.
    fn steer(&mut self, now: i64, log: &mut Vec<String>) {
        let settling = self.memory.settle_until.is_some_and(|until| now < until);
        // Not while a put-back waits (it goes first).
        if settling || self.memory.held.is_none() || self.memory.restore.is_some() {
            return;
        }
        let (Some((rpm, correction)), Some(table)) =
            (self.correction.as_mut(), self.table.as_ref())
        else {
            return;
        };
        let speeds = rpm::read_rpm(&self.places.hwmon, &self.sensors);
        let target = *rpm;
        match correction.observe(table, &speeds) {
            Steer::Wait => {}
            Steer::Set(levels) => {
                if !self.may_write(log) {
                    return;
                }
                let goal = Goal::Rpm(target);
                let setting = Setting::Levels(levels);
                // Not confirmed until the app shows it; not written unless
                // that is saved.
                let was_pending = self.memory.held.as_ref().is_some_and(|held| held.pending);
                if let Some(held) = self.memory.held.as_mut() {
                    held.pending = true;
                }
                if let Err(problem) = self.save_now() {
                    log.push(format!("fans not nudged: {problem}"));
                    if let Some(held) = self.memory.held.as_mut() {
                        held.pending = was_pending;
                    }
                    self.correction = None;
                    return;
                }
                let scope = self.memory.held.as_ref().map(|held| scope_of(held).clone());
                let Some(app) = self.app.as_mut() else { return };
                match app.set(&setting, Some(target)) {
                    Ok(()) => {
                        log.push(format!(
                            "speeds {speeds:?}: nudging the fans to {setting:?}"
                        ));
                        self.took(goal, &setting, now);
                    }
                    Err(problem) => {
                        log.push(format!("could not nudge the fans: {problem}"));
                        // Whatever it shows now is the tray's, not yours; if
                        // that is unknown, set the goal again next check.
                        let now_shows = shows_within(&mut **app, scope.as_ref());
                        if let Some(held) = self.memory.held.as_mut() {
                            held.pending = now_shows.is_none();
                            if let Some(now_shows) = now_shows {
                                held.set = now_shows;
                            }
                        }
                        self.correction = None;
                    }
                }
            }
            Steer::Done { reached, levels } => {
                let target = *rpm;
                log.push(format!(
                    "speeds {speeds:?}: {} {} RPM with {levels:?}",
                    if reached {
                        "reached"
                    } else {
                        "as close as it gets to"
                    },
                    target
                ));
                self.correction = None;
                if reached && let Some(table) = self.table.as_mut() {
                    table.learned.insert(target, levels);
                    if let Some(path) = &self.places.table_file
                        && let Err(error) = rpm::save_table(table, path)
                    {
                        log.push(format!("cannot save {}: {error}", path.display()));
                    }
                }
            }
        }
    }

    /// What the tooltip says now.
    fn line_now(
        &self,
        situation: &Situation,
        want: Option<&plan::Want>,
        reading: Option<&Result<Reading, String>>,
    ) -> FanLine {
        let failing = self
            .memory
            .restore
            .iter()
            .chain(&self.memory.others)
            .find(|restore| restore.attempts > 0);
        if let Some(restore) = failing {
            return FanLine::PutBackFailing(restore.problem.clone().unwrap_or_default());
        }
        if let Some(held) = &self.memory.held {
            return FanLine::Up {
                goal: held.goal,
                app: self
                    .app
                    .as_ref()
                    .map_or("fan app", |app| app.kind().name())
                    .to_string(),
                until: want.and_then(|want| want.until),
            };
        }
        if want.is_none() {
            return FanLine::Nothing;
        }
        if self.memory.hands_off {
            return FanLine::Yours;
        }
        if situation.on_battery {
            return FanLine::OnBattery;
        }
        if let Some(Ok(Reading {
            hold_off: Some(why),
            ..
        })) = reading
        {
            return FanLine::HeldOff(why.clone());
        }
        if let Some(Err(problem)) = reading {
            return FanLine::NoApp(problem.clone());
        }
        // Waiting out the 20 seconds after a start, a wake or a plug change
        // (what the app shows then is not taken as yours): up after that.
        let settling = self
            .memory
            .settle_until
            .is_some_and(|until| situation.now < until);
        if let Some(want) = want
            && settling
            && self.blocked.is_none()
            && self.memory.restore.is_none()
        {
            if self.target_for(want.goal).is_none() {
                return FanLine::NotMeasured;
            }
            return FanLine::Soon {
                goal: want.goal,
                app: self
                    .app
                    .as_ref()
                    .map_or("fan app", |app| app.kind().name())
                    .to_string(),
            };
        }
        match &self.blocked {
            Some(line) => line.clone(),
            // Still held off from the last reading, while not read again.
            None => match &self.line {
                FanLine::HeldOff(_) | FanLine::NoApp(_) => self.line.clone(),
                _ => FanLine::Nothing,
            },
        }
    }

    /// Why no app can be used, in words.
    fn no_app_words(&self) -> String {
        match self.settings.app {
            AppKind::Auto => "no fan app found (see Settings… → Fans → Fan app)".to_string(),
            kind => self
                .found
                .lines
                .last()
                .cloned()
                .unwrap_or_else(|| format!("{} is not available", kind.name())),
        }
    }

    /// Why the fan speeds cannot be measured now, if they cannot.
    /// `on_battery` is read just now when measuring starts; the settings
    /// window gets it as last read, so it can grey out "Measure now…".
    fn measure_problem(&self, on_battery: bool) -> Option<String> {
        if !self.input.active {
            Some(
                "the schedules are still being run in the background (you were logged out a \
                 moment ago); try again in a minute"
                    .to_string(),
            )
        } else if self.app.is_none() {
            Some(self.no_app_words())
        } else if self.memory.restore.is_some() || !self.memory.others.is_empty() {
            Some(
                "the tray holds the fans up now, or still has to put them back; measure once they \
                 are back"
                    .to_string(),
            )
        } else if self.app.as_ref().is_some_and(|app| app.takes_rpm()) {
            Some(
                "your custom command takes a speed in RPM itself, so there is nothing to measure"
                    .to_string(),
            )
        } else if self.sensors.is_empty() {
            Some("no fan speed sensors were found on this computer".to_string())
        } else if on_battery {
            Some("the laptop runs on battery: plug in the charger first".to_string())
        } else {
            None
        }
    }

    /// What the settings window shows.
    pub fn view(&self) -> FanView {
        let takes_rpm = self.app.as_ref().is_some_and(|app| app.takes_rpm());
        FanView {
            app: self.found.kind.map(|kind| kind.name().to_string()),
            found: self.found.lines.clone(),
            table: self.table.as_ref().map(Table::summary).unwrap_or_default(),
            top_rpm: self
                .table
                .as_ref()
                .and_then(|table| table.fans.iter().map(rpm::FanTable::max_rpm).max()),
            no_rpm: (self.app.is_some() && self.sensors.is_empty() && !takes_rpm)
                .then(|| "no fan speed sensors were found on this computer".to_string()),
            measuring: self.measuring.clone(),
            cannot_measure: if self.measuring.is_some() {
                None
            } else {
                self.measure_problem(self.battery == Some(true))
            },
        }
    }

    /// A report if anything changed (or there is news).
    fn report(
        &mut self,
        log: Vec<String>,
        notice: Option<Notice>,
        ask_measure: bool,
    ) -> Option<FanReport> {
        let view = self.view();
        let shown = Some((view.clone(), self.line.clone()));
        if shown == self.last_report && log.is_empty() && notice.is_none() && !ask_measure {
            return None;
        }
        self.last_report = shown;
        Some(FanReport {
            view,
            line: self.line.clone(),
            notice,
            ask_measure,
            log,
        })
    }

    /// A report with lines for the debug log that leaves the tooltip as it
    /// is (a report sets the tooltip's fan line: an empty one would clear
    /// it until something changed).
    fn log_report(&self, log: Vec<String>) -> FanReport {
        FanReport {
            view: self.view(),
            line: self.line.clone(),
            log,
            ..FanReport::default()
        }
    }

    /// Writes the memory file when it changed. In the tray the two times
    /// that move at every check are not worth a write (and a sync to disk)
    /// every 2 seconds; the logged-out runner starts anew each minute and
    /// needs them.
    fn save(&mut self) {
        let mut without_the_times = self.memory.clone();
        without_the_times.last_check = self.saved.last_check;
        without_the_times.folding_seen = self.saved.folding_seen;
        if self.runs == Runs::LoggedOut || without_the_times != self.saved {
            let _ = self.save_now();
        }
    }

    /// Writes the memory file when it changed, and says why it could not.
    fn save_now(&mut self) -> Result<(), String> {
        if self.memory == self.saved {
            return Ok(());
        }
        if let Some(problem) = &self.record_problem {
            return Err(problem.clone());
        }
        // Without a state folder (HOME not set) nothing could be put back
        // after a crash: that counts as a failed save.
        let Some(path) = &self.places.memory_file else {
            return Err("there is no folder to remember the fans in (HOME is not set)".to_string());
        };
        match plan::save(&self.memory, path) {
            Ok(()) => {
                self.saved = self.memory.clone();
                Ok(())
            }
            Err(error) => Err(format!("cannot save {}: {error}", path.display())),
        }
    }

    /// Puts the fans back now (the tray quits, or the app changes): reads
    /// first, as the timed put-back does, so a change you made since the
    /// last check wins; a few tries a moment apart, until `deadline`.
    /// Whatever is not done stays remembered for the next start (or the
    /// logged-out runner).
    fn put_back_now(&mut self, now: i64, deadline: Instant, log: &mut Vec<String>) {
        let scope = self.memory.held.as_ref().map(|held| scope_of(held).clone());
        if let Some(held) = self.memory.held.take() {
            let to = plan::back_to(self.settings.after, held.before.as_ref());
            let only_if = match &self.memory.restore {
                Some(pending) if pending.only_if.is_none() => None,
                _ if held.pending => None,
                _ => Some(held.set.clone()),
            };
            let mut restore = plan::Restore::new(held.app, to, only_if, now);
            restore.custom = held.custom;
            self.memory.restore = Some(restore);
        }
        self.stamp_custom();
        self.scope_put_back(scope.as_ref());
        self.correction = None;
        // On disk before trying: if the tray is gone before it is done, the
        // next start (or the runner) finishes it.
        self.save();
        self.ensure_app(now, log);
        self.adopt_others(self.own_kind(), now, log);
        self.scope_put_back(scope.as_ref());
        for attempt in 0..plan::RETRIES_SOON {
            if attempt > 0 {
                if Instant::now() + self.places.second * 2 >= deadline {
                    break;
                }
                thread::sleep(self.places.second * 2);
            }
            let (Some(restore), Some(app)) = (self.memory.restore.clone(), self.app.as_mut())
            else {
                break;
            };
            let result = match before_put_back(&mut **app, &restore) {
                Some(result) => result,
                None => match self.writing_put_back(None) {
                    Ok(()) => {
                        let Some(app) = self.app.as_mut() else { break };
                        write_put_back(&mut **app, &restore)
                    }
                    Err(problem) => PutBack::Failed(problem, After::Untouched),
                },
            };
            match result {
                PutBack::Done => {
                    log.push(format!("fans put back ({:?})", restore.to));
                    self.memory.restore = None;
                }
                PutBack::Yours => {
                    log.push("you changed the fans meanwhile: not putting them back".to_string());
                    self.memory.restore = None;
                }
                PutBack::Failed(problem, after) => {
                    log.push(format!(
                        "putting the fans back failed: {problem}; kept for later"
                    ));
                    if let Some(pending) = self.memory.restore.as_mut() {
                        pending.only_if = after.guard(restore.only_if.clone());
                    }
                }
            }
        }
        self.save();
    }

    /// The tray quits: put the fans back (only if the tray acts on them;
    /// while the logged-out runner does, it goes on doing so).
    pub fn quit(&mut self, now: i64) -> Vec<String> {
        let mut log = Vec::new();
        if !self.input.active {
            log.push("quitting: the logged-out runner acts on the fans, not the tray".to_string());
        } else if self.memory.held.is_some() || self.memory.restore.is_some() {
            log.push("quitting: putting the fans back first".to_string());
            self.put_back_now(now, Instant::now() + PUT_BACK_NOW_FOR, &mut log);
        } else {
            log.push("quitting: nothing to put back".to_string());
            let _ = self.save_now();
        }
        log
    }

    /// "Measure now": measures the fan speeds, reporting progress on
    /// `events`, and puts the fans back afterwards. Messages that arrive
    /// meanwhile are kept in `later` (a Quit ends measuring at once).
    ///
    /// Before the first test level, a put-back is saved in fan-state.json
    /// (`memory.restore`, with no condition: the fans may show any test
    /// level), so a crash while measuring still ends with the fans back,
    /// at the next start or by the logged-out runner. It is cleared once
    /// the fans are back; if putting them back fails, it stays and is tried
    /// again like any other put-back.
    pub fn measure(
        &mut self,
        now: i64,
        control: &Receiver<ToFans>,
        events: &Sender<Event>,
        later: &mut VecDeque<ToFans>,
    ) {
        let mut log = Vec::new();
        self.ensure_app(now, &mut log);
        let tell = |worker: &Worker, problem: String, log: Vec<String>| {
            let _ = events.send(Event::Fans(FanReport {
                view: worker.view(),
                line: worker.line.clone(),
                notice: Some(Notice {
                    title: "Fan speeds not measured".to_string(),
                    body: problem,
                }),
                log,
                ..FanReport::default()
            }));
        };
        let problem = self.measure_problem(power::fans_on_battery(&self.places.power));
        if let Some(problem) = problem {
            return tell(self, problem, log);
        }
        let Some(mut app) = self.app.take() else {
            return;
        };
        let kind = app.kind();
        // What to put back afterwards. If the app cannot be read, or does
        // not say how the fans are set, nothing is changed: the fans could
        // not be put back as they were. (Custom commands without a read
        // command never can say: they put back with their own command.)
        // Nor in a profile that keeps the fans quiet (DAMX's Quiet).
        let before = match app.read() {
            Ok(Reading {
                hold_off: Some(why),
                ..
            }) => {
                self.app = Some(app);
                return tell(
                    self,
                    format!("{why}: choose another profile first; the fans were not changed"),
                    log,
                );
            }
            Ok(Reading { setting: None, .. }) if app.shows_setting() => {
                self.app = Some(app);
                return tell(
                    self,
                    format!(
                        "{} did not say how the fans are set now, so they could not be put \
                         back afterwards; the fans were not changed",
                        kind.name()
                    ),
                    log,
                );
            }
            Ok(reading) => reading.setting,
            Err(problem) => {
                self.app = Some(app);
                return tell(self, format!("{problem}; the fans were not changed"), log);
            }
        };
        let back = before.clone().unwrap_or(Setting::Auto);
        // The fans go back to how they are now, whatever test level they
        // show (no put-back was waiting: see above).
        let mut record = plan::Restore::new(kind, back.clone(), None, now);
        record.custom = (kind == AppKind::Custom).then(|| self.places.setup.custom.clone());
        self.memory.restore = Some(record);
        // If the tray has the fans up, its level is set again afterwards
        // (and after a crash), not taken as your change.
        self.memory.reconcile_due |= self.memory.held.is_some();
        if let Err(problem) = self.save_now() {
            self.memory.restore = None;
            self.app = Some(app);
            return tell(self, format!("{problem}; the fans were not changed"), log);
        }
        let app_fans = app.fan_names().len().max(1);
        let top_level = app.top_level();
        self.measuring = Some("Measuring fan speeds…".to_string());
        let name = kind.name();
        let result = {
            let mut probe = WorkerProbe {
                app: &mut *app,
                hwmon: &self.places.hwmon,
                power: &self.places.power,
                sensors: &self.sensors,
                app_fans,
                control,
                events,
                later,
                second: self.places.second,
                view: self.view(),
                progress_text: "Measuring fan speeds…".to_string(),
            };
            probe.log(format!(
                "measuring: before, {name} shows {}; that goes back afterwards",
                setting_words(before.as_ref())
            ));
            let measuring = Measuring {
                app: kind.key(),
                sensors: &self.sensors,
                app_fans,
                top_level,
                has_max_mode: kind == AppKind::Damx,
                now,
            };
            measure::measure(&mut probe, &measuring)
        };
        log.push(match &result {
            Ok(table) => format!("measuring: done: {}", table.summary().join("; ")),
            Err(Stopped::Cancelled) => "measuring: stopped before the end".to_string(),
            Err(Stopped::Failed(problem)) => format!("measuring: failed: {problem}"),
        });
        // Put the fans back as they were before measuring, and see that
        // the app shows them back. Not in a profile that keeps the fans
        // quiet (you chose DAMX's Quiet meanwhile): the put-back waits, and
        // is done like any other once that ends.
        let quiet = match app.read() {
            Ok(Reading {
                hold_off: Some(why),
                ..
            }) => Some(why),
            _ => None,
        };
        if let Some(why) = &quiet {
            log.push(format!(
                "measuring: not putting the fans back now ({why}): later"
            ));
        } else {
            log.push(format!("measuring: putting the fans back: {back:?}"));
        }
        let put_back = if quiet.is_some() {
            Ok(false)
        } else {
            app.set(&back, None).and_then(|()| match app.read() {
                Ok(Reading {
                    setting: Some(shown),
                    ..
                }) if app.back(&shown, &back) => {
                    log.push(format!(
                        "measuring: {name} shows {shown:?}: the fans are back"
                    ));
                    Ok(true)
                }
                Ok(Reading {
                    setting: Some(shown),
                    ..
                }) => Err(format!("{name} shows {shown:?} afterwards, not {back:?}")),
                Ok(Reading { setting: None, .. }) => {
                    log.push(format!(
                        "measuring: {name} cannot say what it is set to: taken as back"
                    ));
                    Ok(true)
                }
                Err(problem) => {
                    log.push(format!(
                        "measuring: {name} could not be read after putting back ({problem}): \
                     checking again at the next check"
                    ));
                    Ok(false)
                }
            })
        };
        self.app = Some(app);
        self.measuring = None;
        let ended = now.max(self::now());
        // Not confirmed yet (Quiet, or the app could not be read after):
        // the notice must not say the fans are back.
        let unconfirmed = matches!(put_back, Ok(false));
        let back_words = if unconfirmed {
            "The tray checks the fans again and puts them back as soon as it can."
        } else {
            "The fans are back to how they were."
        };
        let put_back_problem = match put_back {
            Ok(true) => {
                self.memory.restore = None;
                None
            }
            // Kept as it is: the next check reads the app and finishes it.
            Ok(false) => None,
            Err(problem) => {
                log.push(format!(
                    "putting the fans back after measuring failed: {problem}"
                ));
                // Kept, and tried again like any other put-back; this
                // notice says so, the later one would repeat it.
                if let Some(pending) = self.memory.restore.as_mut() {
                    plan::tried(pending, Err(problem.clone()), ended, kind.name());
                    pending.told = true;
                }
                Some(problem)
            }
        };
        let notice = match (result, put_back_problem) {
            (_, Some(problem)) => Notice {
                title: "Fans not put back after measuring".to_string(),
                body: format!(
                    "{problem}. The tray keeps trying to put them back; you can also open {} \
                     and choose Auto.",
                    kind.name()
                ),
            },
            (Ok(table), None) => {
                let summary = table.summary().join("; ");
                if let Some(path) = &self.places.table_file
                    && let Err(error) = rpm::save_table(&table, path)
                {
                    log.push(format!("cannot save {}: {error}", path.display()));
                }
                self.table = Some(table);
                Notice {
                    title: "Fan speeds measured".to_string(),
                    body: format!("{summary}. You can now choose a speed in RPM."),
                }
            }
            (Err(Stopped::Cancelled), None) => Notice {
                title: "Measuring stopped".to_string(),
                body: back_words.to_string(),
            },
            (Err(Stopped::Failed(problem)), None) => Notice {
                title: "Fan speeds not measured".to_string(),
                body: format!("{problem}. {back_words}"),
            },
        };
        // The tray's own level, if it had the fans up, is set again soon.
        self.memory.reconcile_due = self.memory.held.is_some();
        // The minutes spent measuring were no sleep: the next check is not
        // taken for a wake.
        self.memory.last_check = None;
        self.save();
        self.asked_to_measure = false;
        self.blocked = None;
        let _ = events.send(Event::Fans(FanReport {
            view: self.view(),
            line: self.line.clone(),
            notice: Some(notice),
            log,
            ..FanReport::default()
        }));
    }
}

/// Measuring's view of the world, through the fan thread.
struct WorkerProbe<'a> {
    app: &'a mut dyn FanApp,
    hwmon: &'a std::path::Path,
    power: &'a std::path::Path,
    sensors: &'a [Sensor],
    app_fans: usize,
    control: &'a Receiver<ToFans>,
    events: &'a Sender<Event>,
    later: &'a mut VecDeque<ToFans>,
    second: Duration,
    view: FanView,
    /// What the tooltip says now ("Measuring fan speeds: step 3 of 15 …").
    progress_text: String,
}

impl WorkerProbe<'_> {
    /// Sends what measuring shows now, with `log` for the debug log.
    fn send(&mut self, log: Vec<String>) {
        let mut view = self.view.clone();
        view.measuring = Some(self.progress_text.clone());
        let _ = self.events.send(Event::Fans(FanReport {
            view,
            line: FanLine::Measuring(self.progress_text.clone()),
            log,
            ..FanReport::default()
        }));
    }
}

impl Probe for WorkerProbe<'_> {
    fn set(&mut self, setting: &Setting) -> Result<(), String> {
        // Not a single test level more once the app keeps the fans quiet
        // (you chose DAMX's Quiet meanwhile): measuring stops.
        if let Ok(Reading {
            hold_off: Some(why),
            ..
        }) = self.app.read()
        {
            return Err(why);
        }
        // Measuring sets the same level on every fan of the app.
        let setting = match setting {
            Setting::Levels(levels) => {
                Setting::Levels(vec![levels.first().copied().unwrap_or(100); self.app_fans])
            }
            other => other.clone(),
        };
        self.app.set(&setting, None)
    }

    fn rpm(&mut self) -> Vec<Option<u32>> {
        rpm::read_rpm(self.hwmon, self.sensors)
    }

    fn wait(&mut self, seconds: u64) -> bool {
        for _ in 0..seconds * 10 {
            while let Ok(message) = self.control.try_recv() {
                match message {
                    ToFans::StopMeasuring => return false,
                    ToFans::Quit(done) => {
                        self.later.push_back(ToFans::Quit(done));
                        return false;
                    }
                    ToFans::Measure => {}
                    // Kept in the order they came.
                    other => self.later.push_back(other),
                }
            }
            thread::sleep(self.second / 10);
        }
        true
    }

    fn on_ac(&mut self) -> bool {
        !power::fans_on_battery(self.power)
    }

    fn progress(&mut self, text: &str) {
        self.progress_text = text.to_string();
        self.send(Vec::new());
    }

    fn log(&mut self, line: String) {
        self.send(vec![line]);
    }
}

/// The fan thread's loop: checks every CHECK_EVERY seconds and handles
/// messages, until told to quit (or the main loop is gone).
pub fn run(worker: Worker, control: Receiver<ToFans>, events: Sender<Event>) {
    run_by(now, worker, control, events);
}

/// `run` with a clock given (a stand-in in the tests). The clock only says
/// what time it is; when to check goes by an `Instant`, which does not jump
/// when the clock is set.
fn run_by(
    clock: fn() -> i64,
    mut worker: Worker,
    control: Receiver<ToFans>,
    events: Sender<Event>,
) {
    let mut next_check = Instant::now();
    // Messages that came while measuring, oldest first.
    let mut later: VecDeque<ToFans> = VecDeque::new();
    loop {
        let message = if let Some(message) = later.pop_front() {
            Ok(message)
        } else {
            control.recv_timeout(next_check.saturating_duration_since(Instant::now()))
        };
        let now = clock();
        match message {
            Ok(ToFans::Input(input)) => worker.set_input(input),
            Ok(ToFans::Settings(settings)) => {
                let log = worker.use_settings(settings, now);
                if !log.is_empty() {
                    let _ = events.send(Event::Fans(worker.log_report(log)));
                }
                next_check = Instant::now();
            }
            Ok(ToFans::Measure) => worker.measure(now, &control, &events, &mut later),
            Ok(ToFans::StopMeasuring) => {}
            Ok(ToFans::Quit(done)) => {
                // Back to the tray, which writes them to the debug log
                // before it exits (its main loop no longer reads events).
                let _ = done.send(worker.quit(now));
                return;
            }
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => {
                worker.quit(now);
                return;
            }
        }
        // Not while messages from measuring wait: the newest settings and
        // input first.
        if later.is_empty() && Instant::now() >= next_check {
            next_check = Instant::now() + Duration::from_secs(CHECK_EVERY as u64);
            if let Some(report) = worker.check(now) {
                let _ = events.send(Event::Fans(report));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fans::commands::fake::FakeCommands;
    use crate::fans::damx::tests::tempdir::TempDir;
    use crate::fans::rpm::tests::{fake_hwmon, set_rpm};
    use crate::fans::rpm::{FanTable, Sensor};
    use std::sync::{Arc, Mutex, mpsc};

    const T: i64 = 1_800_000_000;

    /// A pretend fan app shared with the test: its setting, what it holds
    /// off for, how many sets fail, and every set.
    struct Fake {
        setting: Setting,
        hold_off: Option<String>,
        fail_sets: u32,
        /// Sets of exactly this setting fail.
        fail_setting: Option<Setting>,
        /// Sets that fail after changing the first fan only.
        half_sets: u32,
        /// After such a set, the next read fails too.
        blind_after_half: bool,
        /// Reads that fail.
        fail_reads: u32,
        /// After this many more sets that work, the next read fails.
        blind_after_sets: Option<u32>,
        /// Shows its setting in words of its own, as a custom read command
        /// does (never as the setting the tray asked for).
        as_text: bool,
        /// Sets of exactly this setting say yes but change nothing.
        ignore_setting: Option<Setting>,
        /// Fake fan sensors that follow each set at once (500 RPM plus 50
        /// per percent, Max 6,100 and 5,900): no thread to lag behind.
        follow_in: Option<PathBuf>,
        /// Runs right after each set (to look at fan-state.json then).
        on_set: Option<OnSet>,
        /// Compares channel by channel and is back only when every channel
        /// is, as CoolerControl does; with the second fan's channel gone,
        /// it shows and sets the first only.
        per_channel: bool,
        second_gone: bool,
        /// Reads answer without saying how the fans are set.
        hides_setting: bool,
        /// Another profile is active than the one the tray holds.
        elsewhere: bool,
        /// Automatic for just what the tray held, as asusctl does.
        scoped_auto: bool,
        /// The active profile, as asusctl has: readings name it, and the
        /// tray's writes are covered only on the profile it holds.
        profile: Option<String>,
        /// Right after the next set that works, this profile is active.
        switch_after_set: Option<String>,
        /// The profile the last reading that worked showed (asusctl knows
        /// only that one).
        seen_profile: Option<String>,
        /// fan-state.json, looked at whenever something is set.
        memory_file: Option<std::path::PathBuf>,
        /// What fan-state.json held at each set.
        disk: Vec<Memory>,
        sets: Vec<Setting>,
        rpm_given: Vec<Option<u32>>,
        down: bool,
        instance: u32,
        reads: u32,
    }

    impl Default for Fake {
        fn default() -> Fake {
            Fake {
                setting: Setting::Auto,
                hold_off: None,
                fail_sets: 0,
                fail_setting: None,
                half_sets: 0,
                blind_after_half: false,
                fail_reads: 0,
                blind_after_sets: None,
                as_text: false,
                ignore_setting: None,
                follow_in: None,
                on_set: None,
                per_channel: false,
                second_gone: false,
                hides_setting: false,
                elsewhere: false,
                scoped_auto: false,
                profile: None,
                switch_after_set: None,
                seen_profile: None,
                memory_file: None,
                disk: Vec::new(),
                sets: Vec::new(),
                rpm_given: Vec::new(),
                down: false,
                instance: 0,
                reads: 0,
            }
        }
    }

    /// A test's hook, run right after each set.
    type OnSet = Box<dyn Fn(&mut Fake) + Send>;

    impl Fake {
        /// The fake sensors follow the setting, and the test's hook runs.
        fn after_set(&mut self) {
            if let Some(hwmon) = self.follow_in.clone() {
                match &self.setting {
                    Setting::Levels(levels) => {
                        for (fan, level) in levels.iter().enumerate() {
                            let rpm = if *level < 5 {
                                0
                            } else {
                                500 + 50 * u32::from(*level)
                            };
                            set_rpm(&hwmon, 0, fan as u32 + 1, rpm);
                        }
                    }
                    Setting::Max => {
                        set_rpm(&hwmon, 0, 1, 6100);
                        set_rpm(&hwmon, 0, 2, 5900);
                    }
                    _ => {}
                }
            }
            if let Some(hook) = self.on_set.take() {
                hook(self);
                self.on_set = Some(hook);
            }
        }
    }

    struct FakeApp {
        state: Arc<Mutex<Fake>>,
        takes_rpm: bool,
        kind: AppKind,
    }

    impl FanApp for FakeApp {
        fn kind(&self) -> AppKind {
            self.kind
        }
        fn read(&mut self) -> Result<Reading, String> {
            let mut state = self.state.lock().unwrap();
            state.reads += 1;
            if state.down {
                return Err("DAMX's daemon is not running".to_string());
            }
            if state.fail_reads > 0 {
                state.fail_reads -= 1;
                return Err("DAMX's daemon did not answer in time".to_string());
            }
            let setting = match &state.setting {
                Setting::Saved(text) if state.as_text => Setting::Saved(text.clone()),
                setting if state.as_text => Setting::Saved(format!("{setting:?}")),
                Setting::Levels(levels) if state.second_gone => Setting::Levels(vec![levels[0]]),
                setting => setting.clone(),
            };
            let setting = match &state.profile {
                Some(profile) => Setting::Saved(format!("{profile}: {setting:?}")),
                None => setting,
            };
            state.seen_profile = state.profile.clone();
            Ok(Reading {
                setting: (!state.hides_setting).then_some(setting),
                hold_off: state.hold_off.clone(),
                instance: Some(state.instance.to_string()),
                version: Some("daemon 0.5.2".to_string()),
            })
        }
        fn set(&mut self, setting: &Setting, rpm: Option<u32>) -> Result<(), String> {
            let mut state = self.state.lock().unwrap();
            if state.down {
                return Err("DAMX's daemon is not running".to_string());
            }
            if let Some(path) = state.memory_file.clone() {
                let memory = plan::load(&path);
                state.disk.push(memory);
            }
            if let Some(profile) = state.switch_after_set.take() {
                state.profile = Some(profile);
            }
            if state.fail_sets > 0 || state.fail_setting.as_ref() == Some(setting) {
                state.fail_sets = state.fail_sets.saturating_sub(1);
                return Err("DAMX could not do it: Invalid argument".to_string());
            }
            if state.half_sets > 0
                && let (Setting::Levels(new), Setting::Levels(old)) =
                    (setting, state.setting.clone())
            {
                state.half_sets -= 1;
                let half = vec![new[0], old.get(1).copied().unwrap_or(new[0])];
                state.setting = Setting::Levels(half);
                if state.blind_after_half {
                    state.fail_reads = 1;
                }
                return Err("NBFC could not set fan 2".to_string());
            }
            if state.ignore_setting.as_ref() == Some(setting) {
                state.sets.push(setting.clone());
                state.after_set();
                return Ok(());
            }
            if state.second_gone
                && let (Setting::Levels(new), Setting::Levels(old)) =
                    (setting, state.setting.clone())
            {
                state.setting = Setting::Levels(vec![new[0], old[1]]);
                state.sets.push(setting.clone());
                return Err("the GPU fan's channel is gone".to_string());
            }
            state.setting = setting.clone();
            state.sets.push(setting.clone());
            state.rpm_given.push(rpm);
            match state.blind_after_sets {
                Some(0) => {
                    state.blind_after_sets = None;
                    state.fail_reads += 1;
                }
                Some(sets) => state.blind_after_sets = Some(sets - 1),
                None => {}
            }
            state.after_set();
            Ok(())
        }
        fn same(&self, a: &Setting, b: &Setting) -> bool {
            let profile = |text: &str| {
                text.split_once(": ")
                    .map(|(profile, _)| profile.to_string())
            };
            match (a, b) {
                // Another profile, as asusctl: not your change.
                (Setting::Saved(a), Setting::Saved(b))
                    if self.state.lock().unwrap().profile.is_some() && profile(a) != profile(b) =>
                {
                    true
                }
                (Setting::Levels(a), Setting::Levels(b))
                    if self.state.lock().unwrap().per_channel =>
                {
                    a.iter().zip(b).all(|(a, b)| a == b)
                }
                _ => a == b,
            }
        }
        fn back(&self, shows: &Setting, to: &Setting) -> bool {
            match (shows, to) {
                (Setting::Levels(shows), Setting::Levels(to)) => shows == to,
                _ => shows == to,
            }
        }
        fn covers(&self, held: &Setting) -> bool {
            let state = self.state.lock().unwrap();
            let on_profile = match (&state.seen_profile, held) {
                (Some(profile), Setting::Saved(held)) => held.starts_with(&format!("{profile}: ")),
                _ => true,
            };
            !state.elsewhere && on_profile
        }
        fn auto_for(&self, held: &Setting) -> Setting {
            if self.state.lock().unwrap().scoped_auto {
                Setting::Saved(format!("auto for {held:?}"))
            } else {
                Setting::Auto
            }
        }
        fn fan_names(&self) -> Vec<String> {
            vec!["CPU fan".to_string(), "GPU fan".to_string()]
        }
        fn takes_rpm(&self) -> bool {
            self.takes_rpm
        }
        fn top_level(&self) -> u8 {
            if self.kind == AppKind::Damx { 99 } else { 100 }
        }
    }

    thread_local! {
        /// The pretend app the next `open` hands out (one per test thread).
        static NEXT: std::cell::RefCell<Option<Arc<Mutex<Fake>>>> = const { std::cell::RefCell::new(None) };
        /// The pretend NBFC, for switching apps.
        static OTHER: std::cell::RefCell<Option<Arc<Mutex<Fake>>>> = const { std::cell::RefCell::new(None) };
        static TAKES_RPM: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    }

    fn open_fake(kind: AppKind, _setup: &Setup) -> (Option<Box<dyn FanApp>>, Found) {
        if kind == AppKind::Nbfc {
            return match OTHER.with(|other| other.borrow().clone()) {
                Some(state) => (
                    Some(Box::new(FakeApp {
                        state,
                        takes_rpm: false,
                        kind,
                    })),
                    Found {
                        kind: Some(kind),
                        lines: vec!["NBFC-Linux (untested): found".to_string()],
                    },
                ),
                None => (None, Found::default()),
            };
        }
        match NEXT.with(|next| next.borrow().clone()) {
            Some(state) => (
                Some(Box::new(FakeApp {
                    state,
                    takes_rpm: TAKES_RPM.with(|cell| cell.get()),
                    kind: AppKind::Damx,
                })),
                Found {
                    kind: Some(AppKind::Damx),
                    lines: vec!["DAMX: found (daemon 0.5.2)".to_string()],
                },
            ),
            None => (
                None,
                Found {
                    kind: None,
                    lines: vec!["DAMX: DAMX's daemon is not running".to_string()],
                },
            ),
        }
    }

    /// A laptop on AC with two fans, a fake fan app, and a worker.
    struct Rig {
        dir: TempDir,
        state: Arc<Mutex<Fake>>,
        worker: Worker,
        now: i64,
        reports: Vec<FanReport>,
    }

    impl Rig {
        fn new(general: Option<Goal>) -> Rig {
            let dir = TempDir::new();
            fake_hwmon(
                &dir.path().join("hwmon"),
                &[("acer", &[(1, 2000), (2, 1900)])],
            );
            crate::fans::power::tests::laptop(&dir.path().join("power"), true);
            let state = Arc::new(Mutex::new(Fake::default()));
            NEXT.with(|next| *next.borrow_mut() = Some(state.clone()));
            let worker = Rig::worker(&dir, general);
            Rig {
                dir,
                state,
                worker,
                now: T,
                reports: Vec::new(),
            }
        }

        fn worker(dir: &TempDir, general: Option<Goal>) -> Worker {
            Rig::worker_as(dir, general, Runs::Tray)
        }

        fn worker_as(dir: &TempDir, general: Option<Goal>, runs: Runs) -> Worker {
            Rig::worker_in(dir.path(), general, runs)
        }

        fn worker_in(dir: &std::path::Path, general: Option<Goal>, runs: Runs) -> Worker {
            let places = Places {
                memory_file: Some(dir.join("state").join(plan::MEMORY_FILE)),
                table_file: Some(dir.join("state").join(rpm::TABLE_FILE)),
                hwmon: dir.join("hwmon"),
                power: dir.join("power"),
                setup: Setup {
                    damx_socket: dir.join("DAMX.sock"),
                    nbfc_sockets: Vec::new(),
                    coolercontrol_url: String::new(),
                    coolercontrol_token_file: None,
                    custom: CustomCommands::default(),
                    commands: Arc::new(FakeCommands::default()),
                },
                second: Duration::ZERO,
            };
            let settings = FanSettings {
                general,
                ..FanSettings::default()
            };
            let mut worker = Worker::new(places, settings, open_fake, runs);
            worker.set_input(FanInput {
                doing: Some(Doing::Paused),
                window: None,
                active: true,
            });
            worker
        }

        fn doing(&mut self, doing: Doing) {
            let mut input = self.worker.input.clone();
            input.doing = Some(doing);
            self.worker.set_input(input);
        }

        fn run_for(&mut self, seconds: i64) {
            for _ in 0..seconds / CHECK_EVERY {
                self.now += CHECK_EVERY;
                if let Some(report) = self.worker.check(self.now) {
                    self.reports.push(report);
                }
            }
        }

        fn setting(&self) -> Setting {
            self.state.lock().unwrap().setting.clone()
        }

        fn sets(&self) -> Vec<Setting> {
            self.state.lock().unwrap().sets.clone()
        }

        /// A measured table: each fan gives 50 RPM per percent, plus 500.
        fn measured(&self) {
            let fan = |label: &str, file: &str| FanTable {
                sensor: Sensor {
                    device: "acer".to_string(),
                    file: file.to_string(),
                    label: label.to_string(),
                },
                points: (1..=10)
                    .map(|step| (step * 10, 500 + 500 * u32::from(step)))
                    .collect(),
                lowest_spinning: Some(10),
                max_mode_rpm: 6000,
            };
            let table = Table {
                app: "damx".to_string(),
                measured_at: T,
                fans: vec![fan("CPU fan", "fan1_input"), fan("GPU fan", "fan2_input")],
                learned: Default::default(),
            };
            rpm::save_table(&table, &self.dir.path().join("state").join(rpm::TABLE_FILE)).unwrap();
        }

        /// The fans spin as the table says for the levels set now, minus
        /// `slower` RPM.
        fn spin(&self, slower: u32) {
            if let Setting::Levels(levels) = self.setting() {
                for (fan, level) in levels.iter().enumerate() {
                    let rpm = (500 + 50 * u32::from(*level)).saturating_sub(slower);
                    set_rpm(&self.dir.path().join("hwmon"), 0, fan as u32 + 1, rpm);
                }
            }
        }

        fn line(&self) -> FanLine {
            self.worker.line.clone()
        }
    }

    #[test]
    fn up_while_folding_with_the_measured_levels_and_steered_to_the_target() {
        let mut rig = Rig::new(Some(Goal::Rpm(3500)));
        rig.measured();
        rig.run_for(30); // settles after starting
        rig.doing(Doing::Folding);
        rig.run_for(2);
        assert_eq!(rig.setting(), Setting::Levels(vec![60, 60]));
        assert!(matches!(
            rig.line(),
            FanLine::Up {
                goal: Goal::Rpm(3500),
                ..
            }
        ));
        // These fans run 400 RPM slower than measured: nudged up, once or
        // twice, then left alone.
        for _ in 0..20 {
            rig.spin(400);
            rig.run_for(2);
        }
        let Setting::Levels(levels) = rig.setting() else {
            panic!()
        };
        assert!(
            levels.iter().all(|level| (67..=69).contains(level)),
            "{levels:?}"
        );
        let sets = rig.sets().len();
        assert!((2..=4).contains(&sets), "{sets} sets");
        // And remembered for next time.
        let table = rpm::load_table(&rig.dir.path().join("state").join(rpm::TABLE_FILE)).unwrap();
        assert_eq!(table.learned.get(&3500), Some(&levels));
    }

    #[test]
    fn a_target_above_a_fan_s_top_speed_caps_that_fan() {
        let mut rig = Rig::new(Some(Goal::Rpm(9000)));
        rig.measured();
        rig.run_for(30);
        rig.doing(Doing::Folding);
        rig.run_for(2);
        // Both fans top out at 5,500 RPM at 100%; for DAMX 99 is as high as
        // levels go (100 for both would be its Max mode).
        assert_eq!(rig.setting(), Setting::Levels(vec![99, 99]));
    }

    #[test]
    fn without_a_table_it_asks_once_to_measure_and_does_not_measure() {
        let mut rig = Rig::new(Some(Goal::Rpm(4000)));
        rig.run_for(30);
        rig.doing(Doing::Folding);
        rig.run_for(60);
        assert!(rig.sets().is_empty());
        assert_eq!(rig.line(), FanLine::NotMeasured);
        let asks = rig
            .reports
            .iter()
            .filter(|report| report.ask_measure)
            .count();
        assert_eq!(asks, 1);
    }

    #[test]
    fn a_custom_command_that_takes_rpm_needs_no_table() {
        TAKES_RPM.with(|cell| cell.set(true));
        let mut rig = Rig::new(Some(Goal::Rpm(4000)));
        rig.run_for(30);
        rig.doing(Doing::Folding);
        rig.run_for(2);
        TAKES_RPM.with(|cell| cell.set(false));
        assert_eq!(rig.state.lock().unwrap().rpm_given, vec![Some(4000)]);
    }

    #[test]
    fn max_and_percent_need_no_table() {
        let mut rig = Rig::new(Some(Goal::Max));
        rig.run_for(30);
        rig.doing(Doing::Folding);
        rig.run_for(2);
        assert_eq!(rig.setting(), Setting::Max);
        let mut rig = Rig::new(Some(Goal::Percent(70)));
        rig.run_for(30);
        rig.doing(Doing::Folding);
        rig.run_for(2);
        assert_eq!(rig.setting(), Setting::Levels(vec![70, 70]));
    }

    #[test]
    fn no_app_yet_then_found_a_minute_later() {
        let mut rig = Rig::new(Some(Goal::Max));
        NEXT.with(|next| *next.borrow_mut() = None);
        rig.worker = Rig::worker(&rig.dir, Some(Goal::Max));
        rig.doing(Doing::Folding);
        rig.run_for(30);
        assert!(matches!(rig.line(), FanLine::NoApp(_)), "{:?}", rig.line());
        NEXT.with(|next| *next.borrow_mut() = Some(rig.state.clone()));
        rig.run_for(70);
        assert_eq!(rig.setting(), Setting::Max);
    }

    #[test]
    fn the_charger_and_a_restarted_daemon_are_disturbances() {
        let mut rig = Rig::new(Some(Goal::Max));
        rig.run_for(30);
        rig.doing(Doing::Folding);
        rig.run_for(2);
        assert_eq!(rig.sets(), vec![Setting::Max]);
        // The daemon restarts and comes back showing automatic for a moment.
        rig.state.lock().unwrap().instance = 1;
        rig.state.lock().unwrap().setting = Setting::Auto;
        rig.run_for(60);
        assert_eq!(rig.setting(), Setting::Max, "set again, not taken as yours");
        assert_eq!(rig.sets().len(), 2);
        // Unplugged: back at once; plugged in: up again after settling.
        crate::fans::power::tests::plug(&rig.dir.path().join("power"), false);
        rig.run_for(2);
        assert_eq!(rig.setting(), Setting::Auto);
        assert_eq!(rig.line(), FanLine::OnBattery);
        crate::fans::power::tests::plug(&rig.dir.path().join("power"), true);
        rig.run_for(30);
        assert_eq!(rig.setting(), Setting::Max);
    }

    #[test]
    fn quitting_puts_the_fans_back_and_a_failure_is_kept_for_next_time() {
        let mut rig = Rig::new(Some(Goal::Max));
        rig.state.lock().unwrap().setting = Setting::Levels(vec![30, 30]);
        rig.run_for(30);
        rig.doing(Doing::Folding);
        rig.run_for(2);
        rig.worker.quit(rig.now);
        assert_eq!(rig.setting(), Setting::Levels(vec![30, 30]));

        // Again, but putting back fails (DAMX's "Invalid argument").
        rig.worker = Rig::worker(&rig.dir, Some(Goal::Max));
        rig.doing(Doing::Folding);
        rig.run_for(30);
        assert_eq!(rig.setting(), Setting::Max);
        rig.state.lock().unwrap().fail_sets = 5;
        rig.worker.quit(rig.now);
        assert_eq!(rig.setting(), Setting::Max);
        let saved = plan::load(&rig.dir.path().join("state").join(plan::MEMORY_FILE));
        assert!(saved.restore.is_some(), "kept for the next start");

        // The next start (or the logged-out runner) puts them back.
        rig.state.lock().unwrap().fail_sets = 0;
        rig.worker = Rig::worker(&rig.dir, Some(Goal::Max));
        rig.now += 3600;
        rig.run_for(4);
        assert_eq!(rig.setting(), Setting::Levels(vec![30, 30]));
        let saved = plan::load(&rig.dir.path().join("state").join(plan::MEMORY_FILE));
        assert_eq!(saved.restore, None);
        assert_eq!(saved.held, None);
    }

    #[test]
    fn a_waiting_put_back_stays_when_the_new_goal_cannot_be_set() {
        // Up to Max while folding; putting them back fails (DAMX's "Invalid
        // argument"), so a put-back waits.
        let mut rig = Rig::new(Some(Goal::Max));
        rig.state.lock().unwrap().setting = Setting::Levels(vec![30, 30]);
        rig.run_for(30);
        rig.doing(Doing::Folding);
        rig.run_for(30);
        assert_eq!(rig.setting(), Setting::Max);
        rig.state.lock().unwrap().fail_sets = 100;
        rig.doing(Doing::Paused);
        rig.run_for(120);
        assert!(rig.worker.memory.restore.is_some());
        assert_eq!(rig.setting(), Setting::Max);

        // Folding again, now for a speed in RPM, but the fan speeds were
        // never measured: the tray cannot set that speed.
        let settings = FanSettings {
            general: Some(Goal::Rpm(5000)),
            ..FanSettings::default()
        };
        rig.worker.use_settings(settings, rig.now);
        rig.doing(Doing::Folding);
        rig.run_for(10);
        // The put-back still waits, so quitting still puts the fans back.
        assert!(
            rig.worker.memory.restore.is_some(),
            "the fans are left at Max with nothing to put them back"
        );
        rig.state.lock().unwrap().fail_sets = 0;
        rig.worker.quit(rig.now);
        assert_eq!(rig.setting(), Setting::Levels(vec![30, 30]));
    }

    #[test]
    fn an_unreadable_record_is_kept_aside_not_written_over() {
        let mut rig = Rig::new(Some(Goal::Max));
        let file = rig.dir.path().join("state").join(plan::MEMORY_FILE);
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        std::fs::write(&file, "{\"restore\": not json").unwrap();
        rig.worker = Rig::worker(&rig.dir, Some(Goal::Max));
        rig.run_for(4);
        let aside = file.with_extension("json.unreadable");
        assert_eq!(
            std::fs::read_to_string(&aside).unwrap_or_default(),
            "{\"restore\": not json",
            "the old record must not be lost"
        );
        let notices: Vec<&Notice> = rig
            .reports
            .iter()
            .filter_map(|report| report.notice.as_ref())
            .collect();
        assert_eq!(notices.len(), 1, "{notices:?}");
        assert!(
            notices[0].body.contains("fan-state.json.unreadable"),
            "{:?}",
            notices[0]
        );
        // The tray goes on with a new record.
        rig.doing(Doing::Folding);
        rig.run_for(30);
        assert_eq!(rig.setting(), Setting::Max);
        assert!(plan::load(&file).held.is_some());
    }

    #[test]
    fn changing_the_fan_app_puts_the_fans_back_with_the_old_one() {
        let mut rig = Rig::new(Some(Goal::Max));
        rig.run_for(30);
        rig.doing(Doing::Folding);
        rig.run_for(2);
        let settings = FanSettings {
            general: Some(Goal::Max),
            app: AppKind::Nbfc,
            ..FanSettings::default()
        };
        rig.worker.use_settings(settings, rig.now);
        assert_eq!(rig.setting(), Setting::Auto);
    }

    #[test]
    fn quiet_is_shown_and_the_app_is_not_read_every_check() {
        let mut rig = Rig::new(Some(Goal::Max));
        rig.state.lock().unwrap().hold_off = Some("DAMX is in its Quiet profile".to_string());
        rig.run_for(30);
        rig.doing(Doing::Folding);
        rig.run_for(2);
        assert_eq!(
            rig.line(),
            FanLine::HeldOff("DAMX is in its Quiet profile".to_string())
        );
        assert!(rig.sets().is_empty());
        assert_eq!(
            rig.line().text(&|_| String::new()).unwrap(),
            "Fans: not turned up: DAMX is in its Quiet profile"
        );
        let reads = rig.state.lock().unwrap().reads;
        rig.run_for(60);
        let more = rig.state.lock().unwrap().reads - reads;
        assert!(more <= 2, "read {more} times in a minute");
        // On battery with nothing to put back: not read at all.
        rig.state.lock().unwrap().hold_off = None;
        crate::fans::power::tests::plug(&rig.dir.path().join("power"), false);
        rig.run_for(4);
        let reads = rig.state.lock().unwrap().reads;
        rig.run_for(120);
        assert_eq!(rig.state.lock().unwrap().reads, reads);
    }

    #[test]
    fn measuring_through_the_worker_and_putting_the_fans_back() {
        let mut rig = Rig::new(None);
        {
            let mut state = rig.state.lock().unwrap();
            state.setting = Setting::Levels(vec![25, 25]);
            // The fans follow the level at once: 500 + 50 RPM per percent.
            state.follow_in = Some(rig.dir.path().join("hwmon"));
        }
        let (_control_sender, control) = mpsc::channel();
        let (events, receiver) = mpsc::channel();
        rig.worker.places.second = Duration::from_millis(5);
        rig.worker.ensure_app(rig.now, &mut Vec::new());
        let mut later = VecDeque::new();
        rig.worker.measure(rig.now, &control, &events, &mut later);
        assert_eq!(rig.setting(), Setting::Levels(vec![25, 25]), "put back");
        let notices: Vec<Notice> = receiver
            .try_iter()
            .filter_map(|event| match event {
                Event::Fans(report) => report.notice,
                _ => None,
            })
            .collect();
        let view = rig.worker.view();
        assert_eq!(view.table.len(), 2, "{view:?} {notices:?}");
        assert!(view.top_rpm.unwrap() >= 5900);
        let titles: Vec<&str> = notices.iter().map(|notice| notice.title.as_str()).collect();
        assert_eq!(titles, vec!["Fan speeds measured"]);
    }

    #[test]
    fn measuring_refuses_on_battery() {
        let rig = Rig::new(None);
        crate::fans::power::tests::plug(&rig.dir.path().join("power"), false);
        let mut worker = rig.worker;
        let (_sender, control) = mpsc::channel();
        let (events, receiver) = mpsc::channel();
        worker.measure(T, &control, &events, &mut VecDeque::new());
        let Ok(Event::Fans(report)) = receiver.try_recv() else {
            panic!()
        };
        assert!(report.notice.unwrap().body.contains("plug in the charger"));
        assert!(rig.state.lock().unwrap().sets.is_empty());
    }

    #[test]
    fn end_to_end_with_the_damx_code_and_a_fake_daemon() {
        use crate::fans::damx::tests::FakeDaemon;
        let daemon = FakeDaemon::start();
        daemon.state.lock().unwrap().cpu = "40".to_string();
        daemon.state.lock().unwrap().gpu = "40".to_string();
        let dir = TempDir::new();
        fake_hwmon(
            &dir.path().join("hwmon"),
            &[("acer", &[(1, 2000), (2, 1900)])],
        );
        crate::fans::power::tests::laptop(&dir.path().join("power"), true);
        let places = Places {
            memory_file: Some(dir.path().join("state").join(plan::MEMORY_FILE)),
            table_file: Some(dir.path().join("state").join(rpm::TABLE_FILE)),
            hwmon: dir.path().join("hwmon"),
            power: dir.path().join("power"),
            setup: Setup {
                damx_socket: daemon.socket.clone(),
                nbfc_sockets: Vec::new(),
                coolercontrol_url: String::new(),
                coolercontrol_token_file: None,
                custom: CustomCommands::default(),
                commands: Arc::new(FakeCommands::default()),
            },
            second: Duration::ZERO,
        };
        let settings = FanSettings {
            general: Some(Goal::Max),
            app: AppKind::Damx,
            ..FanSettings::default()
        };
        let mut worker = Worker::new(places, settings, crate::fans::open, Runs::Tray);
        let mut now = T;
        let mut run = |worker: &mut Worker, doing: Doing, seconds: i64| {
            worker.set_input(FanInput {
                doing: Some(doing),
                window: None,
                active: true,
            });
            for _ in 0..seconds / CHECK_EVERY {
                now += CHECK_EVERY;
                worker.check(now);
            }
        };
        let fans = |daemon: &FakeDaemon| {
            let state = daemon.state.lock().unwrap();
            format!("{},{}", state.cpu, state.gpu)
        };
        run(&mut worker, Doing::Paused, 30);
        run(&mut worker, Doing::Folding, 2);
        assert_eq!(fans(&daemon), "100,100", "DAMX's Max mode");
        // DAMX's auto bug: the first two put-backs fail with an error.
        daemon.state.lock().unwrap().fail_sets = 2;
        run(&mut worker, Doing::Paused, 70);
        assert_eq!(fans(&daemon), "100,100", "still failing");
        run(&mut worker, Doing::Paused, 10);
        assert_eq!(fans(&daemon), "40,40", "back to how they were");
        // Quiet: not turned up.
        daemon.set_profile("quiet");
        run(&mut worker, Doing::Folding, 10);
        assert_eq!(fans(&daemon), "40,40");
        assert!(matches!(worker.line, FanLine::HeldOff(_)));
        // Every request was a whole command of its own.
        let commands = daemon.commands();
        assert!(
            commands
                .iter()
                .all(|command| command == "get_all_settings" || command == "set_fan_speed")
        );
    }

    fn memory_file(rig: &Rig) -> std::path::PathBuf {
        rig.dir.path().join("state").join(plan::MEMORY_FILE)
    }

    #[test]
    fn the_memory_file_is_not_written_at_every_check() {
        let mut rig = Rig::new(Some(Goal::Max));
        let file = memory_file(&rig);
        let writes = |rig: &mut Rig| {
            // A write replaces the file: a new one with another number.
            use std::os::unix::fs::MetadataExt;
            let number = || std::fs::metadata(&file).unwrap().ino();
            let mut count = 0;
            for _ in 0..30 {
                let before = number();
                rig.run_for(2);
                count += u32::from(number() != before);
            }
            count
        };
        rig.run_for(60);
        assert_eq!(writes(&mut rig), 0, "nothing folds");
        rig.doing(Doing::Folding);
        rig.run_for(60);
        assert_eq!(rig.setting(), Setting::Max);
        assert_eq!(writes(&mut rig), 0, "the fans are up");
    }

    #[test]
    fn the_fan_sensors_are_left_alone_until_a_speed_is_set() {
        for general in [None, Some(Goal::Rpm(3500))] {
            let mut rig = Rig::new(general);
            rig.measured();
            rig.run_for(30);
            assert_eq!(rig.worker.sensors.len(), 2);
            // A look at the sensors would find them gone.
            std::fs::remove_dir_all(rig.dir.path().join("hwmon")).unwrap();
            rig.run_for(30);
            assert_eq!(rig.worker.sensors.len(), 2, "{general:?}: not looked at");
        }
    }

    #[test]
    fn a_clock_set_back_does_not_stop_the_checks() {
        use std::sync::atomic::{AtomicI64, Ordering};
        static CLOCK: AtomicI64 = AtomicI64::new(T);
        let rig = Rig::new(Some(Goal::Max));
        let worker = Rig::worker(&rig.dir, Some(Goal::Max));
        let (control, messages) = mpsc::channel();
        let (events, _reports) = mpsc::channel();
        let state = rig.state.clone();
        let thread = thread::spawn(move || {
            NEXT.with(|next| *next.borrow_mut() = Some(state));
            run_by(|| CLOCK.load(Ordering::SeqCst), worker, messages, events);
        });
        let client = |doing: Doing| {
            let input = FanInput {
                doing: Some(doing),
                window: None,
                active: true,
            };
            control.send(ToFans::Input(input)).unwrap();
        };
        // Waits for the fans; the clock runs five times as fast meanwhile.
        let set_to = |wanted: Setting| {
            for _ in 0..75 {
                if rig.setting() == wanted {
                    return true;
                }
                thread::sleep(Duration::from_millis(200));
                CLOCK.fetch_add(1, Ordering::SeqCst);
            }
            false
        };
        client(Doing::Folding);
        assert!(set_to(Setting::Max), "the fans go up");
        // Two hours back, as after another system had set the clock.
        CLOCK.fetch_sub(7200, Ordering::SeqCst);
        client(Doing::Paused);
        assert!(set_to(Setting::Auto), "the fans go back");
        drop(control);
        thread.join().unwrap();
    }

    #[test]
    fn a_put_back_that_waits_does_not_ask_the_app_at_every_check() {
        let reads = |rig: &mut Rig| {
            let before = rig.state.lock().unwrap().reads;
            rig.run_for(600);
            rig.state.lock().unwrap().reads - before
        };
        // Quiet chosen and folding stopped, both since the last look: the
        // put-back waits until Quiet ends.
        let mut rig = Rig::new(Some(Goal::Max));
        rig.run_for(30);
        rig.doing(Doing::Folding);
        rig.run_for(60);
        rig.doing(Doing::Paused);
        rig.run_for(56);
        rig.state.lock().unwrap().hold_off = Some(QUIET.to_string());
        rig.run_for(10);
        assert!(rig.worker.memory.restore.is_some(), "waits");
        let count = reads(&mut rig);
        assert!(count <= 21, "asked {count} times in 10 minutes");
        // Folding again meanwhile.
        rig.doing(Doing::Folding);
        let count = reads(&mut rig);
        assert!(count <= 21, "asked {count} times in 10 minutes");
    }

    #[test]
    fn a_fan_app_that_comes_up_late_after_a_crash_is_not_your_change() {
        let mut rig = Rig::new(Some(Goal::Max));
        rig.run_for(30);
        rig.doing(Doing::Folding);
        rig.run_for(10);
        assert_eq!(rig.setting(), Setting::Max);
        // A power cut: the laptop starts with automatic fans, and DAMX's
        // service answers only a minute after the tray's first check.
        rig.state.lock().unwrap().setting = Setting::Auto;
        rig.worker = Rig::worker(&rig.dir, Some(Goal::Max));
        let state = NEXT.with(|next| next.borrow_mut().take());
        rig.now += 120;
        rig.doing(Doing::Folding);
        rig.run_for(10);
        NEXT.with(|next| *next.borrow_mut() = state);
        rig.run_for(120);
        assert_eq!(rig.setting(), Setting::Max, "{:?}", rig.line());
    }

    /// A schedule window from `T` for `minutes`, with the fans at `goal`.
    fn window(goal: Goal, minutes: i64) -> Option<WindowNow> {
        Some(WindowNow {
            fans: crate::fans::ScheduleFans::Goal(goal),
            until: Some(T + minutes * 60),
            schedule: "Nights".to_string(),
        })
    }

    #[test]
    fn the_logged_out_runner_turns_the_fans_up_and_back_over_several_runs() {
        // One run a minute, each a new Worker reading fan-state.json, as
        // runner.rs does: the minute between runs is not a wake.
        let mut rig = Rig::new(None);
        rig.state.lock().unwrap().setting = Setting::Levels(vec![30, 30]);
        let logs = std::cell::RefCell::new(Vec::new());
        let run = |rig: &mut Rig, minute: i64, window: Option<WindowNow>| {
            let mut worker = Rig::worker_as(&rig.dir, None, Runs::LoggedOut);
            worker.set_input(FanInput {
                doing: Some(Doing::Folding),
                window,
                active: true,
            });
            if let Some(report) = worker.check(T + minute * 60) {
                logs.borrow_mut().extend(report.log);
            }
            rig.setting()
        };
        // A 5-minute window with Max: up at the first run, and it stays up
        // (set once, never "settling" again).
        assert_eq!(run(&mut rig, 0, window(Goal::Max, 5)), Setting::Max);
        logs.borrow_mut().clear();
        for minute in 1..5 {
            assert_eq!(run(&mut rig, minute, window(Goal::Max, 5)), Setting::Max);
        }
        assert_eq!(rig.sets(), vec![Setting::Max]);
        // Nothing happened, not even a wake: nothing for the journal.
        assert_eq!(logs.borrow().as_slice(), [""; 0]);
        // The window ends (Finish keeps folding): back at the next run.
        assert_eq!(run(&mut rig, 5, None), Setting::Levels(vec![30, 30]));
        // A real gap (the laptop slept for an hour) still counts as a wake.
        run(&mut rig, 65, None);
        assert!(
            logs.borrow().iter().any(|line| line.contains("asleep")),
            "{logs:?}"
        );
    }

    #[test]
    fn quitting_reads_first_and_leaves_a_change_you_just_made() {
        let mut rig = Rig::new(Some(Goal::Max));
        rig.run_for(30);
        rig.doing(Doing::Folding);
        rig.run_for(2);
        assert_eq!(rig.setting(), Setting::Max);
        // You set 50% a few seconds ago; the tray has not read it yet.
        rig.state.lock().unwrap().setting = Setting::Levels(vec![50, 50]);
        rig.worker.quit(rig.now);
        assert_eq!(rig.setting(), Setting::Levels(vec![50, 50]));
        assert_eq!(rig.sets(), vec![Setting::Max]);
        let saved = plan::load(&memory_file(&rig));
        assert_eq!((saved.held, saved.restore), (None, None));
    }

    #[test]
    fn quitting_keeps_the_put_back_when_the_app_cannot_be_read() {
        let mut rig = Rig::new(Some(Goal::Max));
        rig.run_for(30);
        rig.doing(Doing::Folding);
        rig.run_for(2);
        rig.state.lock().unwrap().fail_reads = 10;
        rig.worker.quit(rig.now);
        assert_eq!(rig.setting(), Setting::Max, "not written blind");
        let saved = plan::load(&memory_file(&rig));
        assert!(saved.restore.is_some(), "kept for the next start");
        // The next start reads, and puts them back.
        rig.state.lock().unwrap().fail_reads = 0;
        rig.worker = Rig::worker(&rig.dir, Some(Goal::Max));
        rig.now += 3600;
        rig.run_for(4);
        assert_eq!(rig.setting(), Setting::Auto);
    }

    #[test]
    fn the_hold_is_on_disk_before_the_fans_are_turned_up() {
        let mut rig = Rig::new(Some(Goal::Max));
        rig.state.lock().unwrap().memory_file = Some(memory_file(&rig));
        rig.run_for(30);
        rig.doing(Doing::Folding);
        rig.run_for(2);
        let disk = rig.state.lock().unwrap().disk.clone();
        assert_eq!(disk.len(), 1);
        // Saved before the write, and not confirmed yet.
        let held = disk[0].held.clone().expect("the hold was on disk");
        assert!(held.pending);
        // Confirmed once the app showed it.
        assert!(!plan::load(&memory_file(&rig)).held.unwrap().pending);
    }

    #[test]
    fn a_raise_that_changes_one_fan_and_fails_is_put_back() {
        // NBFC sets one fan at a time: the first takes 70%, the second
        // fails. Not left half changed, and not taken as your change.
        let mut rig = Rig::new(Some(Goal::Percent(70)));
        rig.state.lock().unwrap().setting = Setting::Levels(vec![30, 30]);
        rig.state.lock().unwrap().half_sets = 1;
        rig.run_for(30);
        rig.doing(Doing::Folding);
        rig.run_for(2);
        // Put back first (the half-set fans are not yours, and not up).
        rig.run_for(4);
        assert_eq!(rig.setting(), Setting::Levels(vec![30, 30]));
        // Still wanted up: tried again a little later, and up.
        rig.run_for(40);
        assert_eq!(rig.setting(), Setting::Levels(vec![70, 70]));
        // And afterwards back to how they were before the failed try.
        rig.doing(Doing::Paused);
        rig.run_for(70);
        assert_eq!(rig.setting(), Setting::Levels(vec![30, 30]));
    }

    #[test]
    fn a_half_done_put_back_that_cannot_be_read_is_not_taken_as_yours() {
        // Putting back changes the first fan, fails on the second, and the
        // app cannot be read right after: the mixed state is not yours.
        let mut rig = Rig::new(Some(Goal::Percent(70)));
        rig.state.lock().unwrap().setting = Setting::Levels(vec![30, 30]);
        rig.run_for(30);
        rig.doing(Doing::Folding);
        rig.run_for(2);
        assert_eq!(rig.setting(), Setting::Levels(vec![70, 70]));
        rig.state.lock().unwrap().half_sets = 1;
        rig.state.lock().unwrap().blind_after_half = true;
        rig.doing(Doing::Paused);
        rig.run_for(64);
        assert_eq!(rig.setting(), Setting::Levels(vec![30, 70]), "half done");
        // The next try still puts them back.
        rig.run_for(10);
        assert_eq!(rig.setting(), Setting::Levels(vec![30, 30]));
        assert_eq!(plan::load(&memory_file(&rig)).restore, None);
    }

    #[test]
    fn without_a_state_folder_the_fans_are_not_turned_up() {
        // Nothing could be put back after a crash.
        let mut rig = Rig::new(Some(Goal::Max));
        rig.worker.places.memory_file = None;
        rig.run_for(30);
        rig.doing(Doing::Folding);
        rig.run_for(10);
        assert!(rig.sets().is_empty());
        assert!(
            matches!(&rig.worker.line, FanLine::NoApp(why) if why.contains("HOME")),
            "{:?}",
            rig.worker.line
        );
    }

    #[test]
    fn a_put_back_is_saved_as_in_progress_before_it_writes() {
        // If the tray stops halfway through a put-back, the next try must
        // not take the half-set fans for yours.
        let mut rig = Rig::new(Some(Goal::Max));
        rig.run_for(30);
        rig.doing(Doing::Folding);
        rig.run_for(2);
        rig.state.lock().unwrap().memory_file = Some(memory_file(&rig));
        rig.doing(Doing::Paused);
        rig.run_for(64);
        assert_eq!(rig.setting(), Setting::Auto);
        let disk = rig.state.lock().unwrap().disk.clone();
        let restore = disk.last().unwrap().restore.clone().expect("on disk");
        assert_eq!(restore.only_if, None, "in progress: no condition");
    }

    #[test]
    fn a_raise_cut_short_by_a_crash_is_put_back() {
        // NBFC had set the first fan when the tray stopped: the hold on disk
        // is pending, the fans show a mix.
        let mut rig = Rig::new(Some(Goal::Percent(70)));
        let mut memory = Memory::default();
        plan::raised(
            &mut memory,
            AppKind::Damx,
            Goal::Percent(70),
            Setting::Levels(vec![70, 70]),
            Some(Setting::Levels(vec![30, 30])),
            T,
        );
        memory.held.as_mut().unwrap().pending = true;
        memory.folding_seen = Some(T);
        plan::save(&memory, &memory_file(&rig)).unwrap();
        rig.state.lock().unwrap().setting = Setting::Levels(vec![70, 30]);
        // The next start, with folding stopped: put back, not "yours".
        rig.worker = Rig::worker(&rig.dir, Some(Goal::Percent(70)));
        rig.now = T + 3600;
        rig.run_for(30);
        assert_eq!(rig.setting(), Setting::Levels(vec![30, 30]));
    }

    #[test]
    fn the_old_app_is_tried_again_even_when_the_new_one_is_missing() {
        let mut rig = Rig::new(Some(Goal::Max));
        OTHER.with(|other| *other.borrow_mut() = None);
        rig.run_for(30);
        rig.doing(Doing::Folding);
        rig.run_for(2);
        rig.state.lock().unwrap().fail_sets = 100;
        // Switched to NBFC, which is not there.
        let settings = FanSettings {
            general: Some(Goal::Max),
            app: AppKind::Nbfc,
            ..FanSettings::default()
        };
        rig.worker.use_settings(settings, rig.now);
        rig.doing(Doing::Paused);
        rig.run_for(30);
        // DAMX works again: it puts its own fans back.
        rig.state.lock().unwrap().fail_sets = 0;
        rig.run_for(240);
        assert_eq!(rig.setting(), Setting::Auto);
        assert!(plan::load(&memory_file(&rig)).others.is_empty());
    }

    #[test]
    fn a_put_back_stays_with_the_custom_commands_that_raised_the_fans() {
        // Real custom commands, run by a stand-in.
        let dir = TempDir::new();
        fake_hwmon(&dir.path().join("hwmon"), &[]);
        crate::fans::power::tests::laptop(&dir.path().join("power"), true);
        let fake = Arc::new(FakeCommands::default());
        let old = CustomCommands {
            up: "oldfans up {percent}".to_string(),
            down: "oldfans down".to_string(),
            read: String::new(),
        };
        let places = Places {
            memory_file: Some(dir.path().join("state").join(plan::MEMORY_FILE)),
            table_file: None,
            hwmon: dir.path().join("hwmon"),
            power: dir.path().join("power"),
            setup: Setup {
                damx_socket: dir.path().join("DAMX.sock"),
                nbfc_sockets: Vec::new(),
                coolercontrol_url: String::new(),
                coolercontrol_token_file: None,
                custom: old.clone(),
                commands: fake.clone(),
            },
            second: Duration::ZERO,
        };
        let settings = |custom: &CustomCommands| FanSettings {
            general: Some(Goal::Percent(70)),
            app: AppKind::Custom,
            custom: custom.clone(),
            ..FanSettings::default()
        };
        let mut worker = Worker::new(places, settings(&old), crate::fans::open, Runs::Tray);
        let now = std::cell::Cell::new(T);
        let run = |worker: &mut Worker, doing: Doing, seconds: i64| {
            worker.set_input(FanInput {
                doing: Some(doing),
                window: None,
                active: true,
            });
            for _ in 0..seconds / CHECK_EVERY {
                now.set(now.get() + CHECK_EVERY);
                worker.check(now.get());
            }
        };
        run(&mut worker, Doing::Paused, 30);
        run(&mut worker, Doing::Folding, 2);
        assert!(fake.lines().contains(&"sh -c oldfans up 70".to_string()));
        // The old put-back command fails while you change the commands.
        fake.fail("oldfans down", "busy");
        let new = CustomCommands {
            up: "newfans up {percent}".to_string(),
            down: "newfans down".to_string(),
            read: String::new(),
        };
        worker.use_settings(settings(&new), now.get());
        run(&mut worker, Doing::Paused, 300);
        // It works again: the old command puts the fans back.
        fake.answer("oldfans down", "");
        run(&mut worker, Doing::Paused, 240);
        let lines = fake.lines();
        assert!(
            !lines.iter().any(|line| line.contains("newfans down")),
            "{lines:?}"
        );
        assert!(lines.last().unwrap().contains("oldfans down"), "{lines:?}");
        let saved = plan::load(&dir.path().join("state").join(plan::MEMORY_FILE));
        assert!(
            saved.others.is_empty() && saved.restore.is_none(),
            "{saved:?}"
        );
    }

    #[test]
    fn a_custom_put_back_is_retried_after_switching_to_auto_detect_that_finds_nothing() {
        let dir = TempDir::new();
        fake_hwmon(&dir.path().join("hwmon"), &[]);
        crate::fans::power::tests::laptop(&dir.path().join("power"), true);
        let fake = Arc::new(FakeCommands::default());
        fake.fail("asusctl", "not installed");
        let custom = CustomCommands {
            up: "myfans up {percent}".to_string(),
            down: "myfans down".to_string(),
            read: String::new(),
        };
        let places = Places {
            memory_file: Some(dir.path().join("state").join(plan::MEMORY_FILE)),
            table_file: None,
            hwmon: dir.path().join("hwmon"),
            power: dir.path().join("power"),
            setup: Setup {
                damx_socket: dir.path().join("DAMX.sock"),
                nbfc_sockets: Vec::new(),
                coolercontrol_url: String::new(),
                coolercontrol_token_file: None,
                custom: custom.clone(),
                commands: fake.clone(),
            },
            second: Duration::ZERO,
        };
        let settings = |app: AppKind| FanSettings {
            general: Some(Goal::Percent(70)),
            app,
            custom: custom.clone(),
            ..FanSettings::default()
        };
        let mut worker = Worker::new(
            places,
            settings(AppKind::Custom),
            crate::fans::open,
            Runs::Tray,
        );
        let now = std::cell::Cell::new(T);
        let run = |worker: &mut Worker, doing: Doing, seconds: i64| {
            worker.set_input(FanInput {
                doing: Some(doing),
                window: None,
                active: true,
            });
            for _ in 0..seconds / CHECK_EVERY {
                now.set(now.get() + CHECK_EVERY);
                worker.check(now.get());
            }
        };
        run(&mut worker, Doing::Paused, 30);
        run(&mut worker, Doing::Folding, 2);
        assert!(fake.lines().contains(&"sh -c myfans up 70".to_string()));
        // The put-back command fails while you switch to auto-detect, which
        // finds no fan app.
        fake.fail("myfans down", "busy");
        worker.use_settings(settings(AppKind::Auto), now.get());
        run(&mut worker, Doing::Paused, 300);
        // It works again: tried again (once more), and done.
        let downs = || {
            fake.lines()
                .iter()
                .filter(|line| line.contains("myfans down"))
                .count()
        };
        let before = downs();
        fake.answer("myfans down", "");
        run(&mut worker, Doing::Paused, 240);
        assert_eq!(downs(), before + 1, "{:?}", fake.lines());
        let saved = plan::load(&dir.path().join("state").join(plan::MEMORY_FILE));
        assert!(
            saved.others.is_empty() && saved.restore.is_none(),
            "{saved:?}"
        );
    }

    #[test]
    fn a_read_that_fails_right_after_a_set_does_not_make_the_level_yours() {
        // Read in words of its own, as a custom read command does; the read
        // right after the fans go up fails.
        let mut rig = Rig::new(Some(Goal::Percent(70)));
        {
            let mut state = rig.state.lock().unwrap();
            state.as_text = true;
            state.blind_after_sets = Some(0);
        }
        rig.run_for(30);
        rig.doing(Doing::Folding);
        rig.run_for(120);
        assert_eq!(rig.setting(), Setting::Levels(vec![70, 70]));
        let memory = &rig.worker.memory;
        assert!(
            memory.held.as_ref().is_some_and(|held| !held.pending) && !memory.hands_off,
            "{memory:?}"
        );
        // Folding stops: the fans go back.
        rig.doing(Doing::Paused);
        rig.run_for(300);
        assert_eq!(rig.setting(), Setting::Saved("Auto".to_string()));
    }

    #[test]
    fn a_put_back_is_not_done_while_a_fan_channel_is_gone() {
        // As with CoolerControl: the GPU fan's channel is gone when the fans
        // go back; the CPU fan is put back, and the rest waits for it.
        let mut rig = Rig::new(Some(Goal::Percent(70)));
        {
            let mut state = rig.state.lock().unwrap();
            state.setting = Setting::Levels(vec![30, 30]);
            state.per_channel = true;
        }
        rig.run_for(30);
        rig.doing(Doing::Folding);
        rig.run_for(2);
        assert_eq!(rig.setting(), Setting::Levels(vec![70, 70]));
        rig.state.lock().unwrap().second_gone = true;
        rig.doing(Doing::Paused);
        rig.run_for(300);
        assert_eq!(rig.setting(), Setting::Levels(vec![30, 70]));
        let tries = rig
            .sets()
            .iter()
            .filter(|set| **set == Setting::Levels(vec![30, 30]))
            .count();
        assert!(tries >= 2, "{:?}", rig.sets());
        assert!(rig.worker.memory.restore.is_some());
        // The channel is back: the put-back finishes.
        rig.state.lock().unwrap().second_gone = false;
        rig.run_for(300);
        assert_eq!(rig.setting(), Setting::Levels(vec![30, 30]));
        assert!(rig.worker.memory.restore.is_none());
    }

    #[test]
    fn no_raise_on_a_reading_that_does_not_say_how_the_fans_are_set() {
        let mut rig = Rig::new(Some(Goal::Percent(70)));
        rig.state.lock().unwrap().hides_setting = true;
        rig.run_for(30);
        rig.doing(Doing::Folding);
        rig.run_for(60);
        assert!(rig.sets().is_empty(), "{:?}", rig.sets());
        assert!(matches!(rig.line(), FanLine::NoApp(_)), "{:?}", rig.line());
        // It says again: up.
        rig.state.lock().unwrap().hides_setting = false;
        rig.run_for(60);
        assert_eq!(rig.setting(), Setting::Levels(vec![70, 70]));
    }

    #[test]
    fn nothing_is_written_while_another_profile_is_active() {
        let mut rig = Rig::new(Some(Goal::Max));
        rig.run_for(30);
        rig.doing(Doing::Folding);
        rig.run_for(2);
        assert_eq!(rig.setting(), Setting::Max);
        // You switch profiles, and the goal changes meanwhile.
        rig.state.lock().unwrap().elsewhere = true;
        let settings = FanSettings {
            general: Some(Goal::Percent(70)),
            ..FanSettings::default()
        };
        rig.worker.use_settings(settings, rig.now);
        rig.run_for(120);
        assert_eq!(rig.sets(), vec![Setting::Max]);
        assert!(rig.worker.memory.held.is_some());
        // Back on the tray's profile: the new goal.
        rig.state.lock().unwrap().elsewhere = false;
        rig.run_for(30);
        assert_eq!(rig.setting(), Setting::Levels(vec![70, 70]));
    }

    #[test]
    fn a_profile_switch_between_the_write_and_its_reading_is_not_taken_as_the_hold() {
        let mut rig = Rig::new(Some(Goal::Max));
        rig.state.lock().unwrap().profile = Some("balanced".to_string());
        rig.run_for(30);
        // You switch to Performance just as the fans go up.
        rig.state.lock().unwrap().switch_after_set = Some("performance".to_string());
        rig.doing(Doing::Folding);
        rig.run_for(2);
        assert_eq!(rig.sets(), vec![Setting::Max]);
        // A new goal while Performance is active: nothing written there.
        let settings = FanSettings {
            general: Some(Goal::Percent(70)),
            ..FanSettings::default()
        };
        rig.worker.use_settings(settings, rig.now);
        rig.run_for(120);
        assert_eq!(rig.sets(), vec![Setting::Max]);
        // Back on Balanced: the new goal there.
        rig.state.lock().unwrap().profile = Some("balanced".to_string());
        rig.run_for(60);
        assert_eq!(rig.setting(), Setting::Levels(vec![70, 70]));
    }

    #[test]
    fn nothing_is_put_back_at_quit_while_the_app_holds_the_fans_quiet() {
        let mut rig = Rig::new(Some(Goal::Max));
        rig.run_for(30);
        rig.doing(Doing::Folding);
        rig.run_for(2);
        assert_eq!(rig.setting(), Setting::Max);
        // Quiet just before the tray quits: no write; kept for later.
        rig.state.lock().unwrap().hold_off = Some("DAMX is in its Quiet profile".to_string());
        rig.worker.quit(rig.now);
        assert_eq!(rig.sets(), vec![Setting::Max]);
        assert!(plan::load(&memory_file(&rig)).restore.is_some());
    }

    #[test]
    fn a_failed_write_that_reads_back_another_profile_leaves_that_profile_alone() {
        let mut rig = Rig::new(Some(Goal::Max));
        rig.state.lock().unwrap().profile = Some("balanced".to_string());
        rig.run_for(30);
        rig.doing(Doing::Folding);
        rig.run_for(2);
        assert_eq!(rig.sets(), vec![Setting::Max]);
        // After a sleep the tray sets the fans again; that write fails as
        // you switch to Performance. Then a new goal.
        {
            let mut state = rig.state.lock().unwrap();
            state.fail_sets = 1;
            state.switch_after_set = Some("performance".to_string());
        }
        rig.now += 3600;
        rig.run_for(60);
        let settings = FanSettings {
            general: Some(Goal::Percent(70)),
            ..FanSettings::default()
        };
        rig.worker.use_settings(settings, rig.now);
        rig.run_for(120);
        // Nothing written to Performance.
        assert_eq!(rig.sets(), vec![Setting::Max]);
        rig.state.lock().unwrap().profile = Some("balanced".to_string());
        rig.run_for(60);
        assert_eq!(rig.setting(), Setting::Levels(vec![70, 70]));
    }

    #[test]
    fn a_failed_raise_as_the_profile_switches_still_puts_the_first_one_back() {
        let mut rig = Rig::new(Some(Goal::Max));
        rig.state.lock().unwrap().profile = Some("balanced".to_string());
        rig.run_for(30);
        {
            let mut state = rig.state.lock().unwrap();
            state.fail_sets = 1;
            state.switch_after_set = Some("performance".to_string());
        }
        rig.doing(Doing::Folding);
        rig.run_for(30);
        // Balanced may be half set: put back by name, whatever is active.
        assert!(
            rig.sets()
                .contains(&Setting::Saved("balanced: Auto".to_string())),
            "{:?}",
            rig.sets()
        );
    }

    #[test]
    fn a_failed_raise_puts_back_automatic_for_the_profile_it_was_on() {
        let mut rig = Rig::new(Some(Goal::Max));
        rig.state.lock().unwrap().profile = Some("balanced".to_string());
        rig.state.lock().unwrap().scoped_auto = true;
        let settings = FanSettings {
            general: Some(Goal::Max),
            after: AfterFolding::Auto,
            ..FanSettings::default()
        };
        rig.worker.use_settings(settings, rig.now);
        rig.run_for(30);
        {
            let mut state = rig.state.lock().unwrap();
            state.fail_sets = 1;
            state.switch_after_set = Some("performance".to_string());
        }
        rig.doing(Doing::Folding);
        rig.run_for(30);
        let balanced = Setting::Saved("auto for Saved(\"balanced: Auto\")".to_string());
        assert!(rig.sets().contains(&balanced), "{:?}", rig.sets());
        assert!(!rig.sets().contains(&Setting::Auto), "{:?}", rig.sets());
    }

    #[test]
    fn a_waiting_put_back_for_another_profile_goes_first_when_folding_resumes() {
        let mut rig = Rig::new(Some(Goal::Max));
        rig.state.lock().unwrap().profile = Some("balanced".to_string());
        rig.run_for(30);
        rig.doing(Doing::Folding);
        rig.run_for(2);
        assert_eq!(rig.setting(), Setting::Max);
        // Folding stops; putting Balanced back fails for a while.
        let balanced_back = Setting::Saved("balanced: Auto".to_string());
        rig.state.lock().unwrap().fail_setting = Some(balanced_back.clone());
        rig.doing(Doing::Paused);
        rig.run_for(300);
        assert!(rig.worker.memory.restore.is_some());
        // You switch to Performance and folding starts again: Balanced's
        // put-back stays, and Performance is not turned up meanwhile.
        rig.state.lock().unwrap().profile = Some("performance".to_string());
        rig.doing(Doing::Folding);
        rig.run_for(60);
        assert!(rig.worker.memory.restore.is_some());
        assert!(rig.worker.memory.held.is_none());
        // Balanced goes back; then Performance goes up, with its own state
        // saved to go back.
        rig.state.lock().unwrap().fail_setting = None;
        rig.run_for(300);
        assert!(rig.sets().contains(&balanced_back), "{:?}", rig.sets());
        let held = rig.worker.memory.held.as_ref().expect("up again");
        let before = held.before.as_ref().expect("saved");
        assert!(
            matches!(before, Setting::Saved(text) if text.starts_with("performance: ")),
            "{before:?}"
        );
    }

    #[test]
    fn a_waiting_put_back_stays_while_the_profile_cannot_be_read() {
        let mut rig = Rig::new(Some(Goal::Max));
        rig.state.lock().unwrap().profile = Some("balanced".to_string());
        rig.run_for(30);
        rig.doing(Doing::Folding);
        rig.run_for(2);
        let balanced_back = Setting::Saved("balanced: Auto".to_string());
        rig.state.lock().unwrap().fail_setting = Some(balanced_back.clone());
        rig.doing(Doing::Paused);
        rig.run_for(300);
        assert!(rig.worker.memory.restore.is_some());
        // You switch to Performance; folding starts again while the app
        // cannot be read for a moment (the last profile it showed is
        // Balanced).
        {
            let mut state = rig.state.lock().unwrap();
            state.profile = Some("performance".to_string());
            state.fail_reads = 3;
        }
        rig.doing(Doing::Folding);
        rig.run_for(60);
        assert!(rig.worker.memory.restore.is_some());
        rig.state.lock().unwrap().fail_setting = None;
        rig.run_for(300);
        assert!(rig.sets().contains(&balanced_back), "{:?}", rig.sets());
        let held = rig.worker.memory.held.as_ref().expect("up again");
        let before = held.before.as_ref().expect("saved");
        assert!(
            matches!(before, Setting::Saved(text) if text.starts_with("performance: ")),
            "{before:?}"
        );
    }

    #[test]
    fn a_put_back_to_automatic_covers_just_what_the_tray_held() {
        let mut rig = Rig::new(Some(Goal::Max));
        rig.state.lock().unwrap().scoped_auto = true;
        rig.state.lock().unwrap().profile = Some("balanced".to_string());
        let settings = FanSettings {
            general: Some(Goal::Max),
            after: AfterFolding::Auto,
            ..FanSettings::default()
        };
        rig.worker.use_settings(settings, rig.now);
        rig.run_for(30);
        rig.doing(Doing::Folding);
        rig.run_for(2);
        assert_eq!(rig.setting(), Setting::Max);
        rig.doing(Doing::Paused);
        rig.run_for(300);
        assert_eq!(
            rig.setting(),
            Setting::Saved("auto for Saved(\"balanced: Max\")".to_string())
        );
        assert!(rig.worker.memory.restore.is_none());
    }

    #[test]
    fn the_tooltip_says_so_while_a_put_back_waits_for_a_missing_app() {
        let mut rig = Rig::new(Some(Goal::Max));
        let memory = Memory {
            restore: Some(plan::Restore::new(AppKind::Damx, Setting::Auto, None, T)),
            ..Memory::default()
        };
        plan::save(&memory, &memory_file(&rig)).unwrap();
        // DAMX's daemon is not running.
        NEXT.with(|next| *next.borrow_mut() = None);
        rig.worker = Rig::worker(&rig.dir, Some(Goal::Max));
        rig.run_for(10);
        assert!(
            matches!(rig.line(), FanLine::PutBackFailing(_)),
            "{:?}",
            rig.line()
        );
    }

    #[test]
    fn a_table_from_other_sensors_is_not_used() {
        let mut rig = Rig::new(Some(Goal::Rpm(3500)));
        rig.measured();
        // The table was measured with another device's sensors.
        let path = rig.dir.path().join("state").join(rpm::TABLE_FILE);
        let mut table = rpm::load_table(&path).unwrap();
        for fan in &mut table.fans {
            fan.sensor.device = "nct6775".to_string();
        }
        rpm::save_table(&table, &path).unwrap();
        rig.worker = Rig::worker(&rig.dir, Some(Goal::Rpm(3500)));
        rig.run_for(30);
        rig.doing(Doing::Folding);
        rig.run_for(10);
        assert!(rig.sets().is_empty());
        assert_eq!(rig.line(), FanLine::NotMeasured);
    }

    #[test]
    fn a_put_back_of_another_app_is_never_sent_to_the_new_one() {
        let mut rig = Rig::new(Some(Goal::Max));
        let nbfc = Arc::new(Mutex::new(Fake::default()));
        nbfc.lock().unwrap().setting = Setting::Levels(vec![40, 40]);
        OTHER.with(|other| *other.borrow_mut() = Some(nbfc.clone()));
        rig.run_for(30);
        rig.doing(Doing::Folding);
        rig.run_for(2);
        assert_eq!(rig.setting(), Setting::Max);
        // DAMX cannot put them back ("Invalid argument") while you switch
        // to NBFC.
        rig.state.lock().unwrap().fail_sets = 100;
        let settings = FanSettings {
            general: Some(Goal::Max),
            app: AppKind::Nbfc,
            ..FanSettings::default()
        };
        rig.worker.use_settings(settings, rig.now);
        rig.doing(Doing::Paused);
        rig.run_for(300);
        // NBFC never got DAMX's setting.
        assert!(
            !nbfc.lock().unwrap().sets.contains(&Setting::Auto),
            "{:?}",
            nbfc.lock().unwrap().sets
        );
        assert!(
            matches!(rig.line(), FanLine::PutBackFailing(_)),
            "{:?}",
            rig.line()
        );
        // DAMX works again: DAMX puts its own fans back.
        rig.state.lock().unwrap().fail_sets = 0;
        rig.run_for(240);
        assert_eq!(rig.setting(), Setting::Auto);
        assert!(plan::load(&memory_file(&rig)).others.is_empty());
        OTHER.with(|other| *other.borrow_mut() = None);
    }

    #[test]
    fn the_tray_starts_from_what_the_runner_saved_when_it_takes_over() {
        let mut rig = Rig::new(Some(Goal::Max));
        let mut input = rig.worker.input.clone();
        input.active = false;
        rig.worker.set_input(input.clone());
        // Meanwhile the runner turned the fans up and saved that.
        let mut runner = Rig::worker_as(&rig.dir, Some(Goal::Max), Runs::LoggedOut);
        runner.set_input(FanInput {
            doing: Some(Doing::Folding),
            window: None,
            active: true,
        });
        runner.check(rig.now);
        assert_eq!(rig.setting(), Setting::Max);
        // The tray takes over: it knows about the runner's hold.
        input.active = true;
        input.doing = Some(Doing::Paused);
        rig.worker.set_input(input);
        rig.run_for(90);
        assert_eq!(
            rig.setting(),
            Setting::Auto,
            "put back, as the runner would"
        );
    }

    /// Measures with a fan follower thread (500 + 50 RPM per percent);
    /// `watch` runs at each set, with the fake's state.
    fn measure_with(rig: &mut Rig, watch: impl Fn(&mut Fake) + Send + 'static) -> Vec<String> {
        measure_logged(rig, watch).0
    }

    /// Measures as measure_with, and also returns the debug log's lines.
    fn measure_logged(
        rig: &mut Rig,
        watch: impl Fn(&mut Fake) + Send + 'static,
    ) -> (Vec<String>, Vec<String>) {
        {
            let mut state = rig.state.lock().unwrap();
            state.follow_in = Some(rig.dir.path().join("hwmon"));
            state.on_set = Some(Box::new(watch));
        }
        let (_control_sender, control) = mpsc::channel();
        let (events, receiver) = mpsc::channel();
        rig.worker.places.second = Duration::from_millis(5);
        rig.worker.ensure_app(rig.now, &mut Vec::new());
        let mut later = VecDeque::new();
        rig.worker.measure(rig.now, &control, &events, &mut later);
        let mut notices = Vec::new();
        let mut log = Vec::new();
        for event in receiver.try_iter() {
            if let Event::Fans(report) = event {
                notices.extend(report.notice.map(|notice| notice.title));
                log.extend(report.log);
            }
        }
        (notices, log)
    }

    /// Measures as measure_with, and returns the notices in full.
    fn measure_notices(rig: &mut Rig, watch: impl Fn(&mut Fake) + Send + 'static) -> Vec<Notice> {
        {
            let mut state = rig.state.lock().unwrap();
            state.follow_in = Some(rig.dir.path().join("hwmon"));
            state.on_set = Some(Box::new(watch));
        }
        let (_control_sender, control) = mpsc::channel();
        let (events, receiver) = mpsc::channel();
        rig.worker.places.second = Duration::from_millis(5);
        rig.worker.ensure_app(rig.now, &mut Vec::new());
        rig.worker
            .measure(rig.now, &control, &events, &mut VecDeque::new());
        receiver
            .try_iter()
            .filter_map(|event| match event {
                Event::Fans(report) => report.notice,
                _ => None,
            })
            .collect()
    }

    const QUIET: &str = "DAMX is in its Quiet profile, which keeps the fans quiet";

    #[test]
    fn measuring_does_not_start_in_quiet() {
        let mut rig = Rig::new(None);
        rig.state.lock().unwrap().hold_off = Some(QUIET.to_string());
        let notices = measure_notices(&mut rig, |_| {});
        assert!(rig.sets().is_empty(), "{:?}", rig.sets());
        assert_eq!(notices[0].title, "Fan speeds not measured");
        assert!(notices[0].body.starts_with(QUIET), "{}", notices[0].body);
        assert!(rig.worker.memory.restore.is_none());
    }

    #[test]
    fn measuring_does_not_start_without_knowing_what_to_put_back() {
        // DAMX answers without its fan levels: nothing could go back.
        let mut rig = Rig::new(None);
        rig.state.lock().unwrap().hides_setting = true;
        let notices = measure_notices(&mut rig, |_| {});
        assert!(rig.sets().is_empty(), "{:?}", rig.sets());
        assert!(
            notices[0].body.contains("did not say how the fans are set"),
            "{}",
            notices[0].body
        );
    }

    #[test]
    fn quiet_during_measuring_stops_it_and_the_put_back_waits() {
        let mut rig = Rig::new(None);
        rig.state.lock().unwrap().setting = Setting::Levels(vec![25, 25]);
        // You choose Quiet after the third test level.
        let notices = measure_notices(&mut rig, |fake| {
            if fake.sets.len() == 3 {
                fake.hold_off = Some(QUIET.to_string());
            }
        });
        // Nothing more was written in Quiet: no further test level, and no
        // put-back over Quiet.
        assert_eq!(rig.sets().len(), 3, "{:?}", rig.sets());
        assert_eq!(notices[0].title, "Fan speeds not measured");
        assert!(notices[0].body.contains(QUIET), "{}", notices[0].body);
        assert!(!notices[0].body.contains("are back"), "{}", notices[0].body);
        assert_eq!(
            rig.worker
                .memory
                .restore
                .as_ref()
                .map(|restore| &restore.to),
            Some(&Setting::Levels(vec![25, 25]))
        );
        // Out of Quiet: the put-back is done.
        rig.state.lock().unwrap().hold_off = None;
        rig.state.lock().unwrap().on_set = None;
        rig.run_for(30);
        assert_eq!(rig.setting(), Setting::Levels(vec![25, 25]));
        assert!(rig.worker.memory.restore.is_none());
    }

    #[test]
    fn a_put_back_that_could_not_be_checked_is_not_called_done() {
        let mut rig = Rig::new(None);
        rig.state.lock().unwrap().setting = Setting::Levels(vec![25, 25]);
        // Stops at the first step; the read after putting back fails.
        let notices = measure_notices(&mut rig, |fake| {
            if fake.sets.len() == 1 {
                fake.fail_sets = 1;
            }
            if fake.setting == Setting::Levels(vec![25, 25]) {
                fake.fail_reads = 1;
            }
        });
        assert_eq!(rig.setting(), Setting::Levels(vec![25, 25]));
        let body = &notices[0].body;
        assert!(!body.contains("are back to how they were"), "{body}");
        assert!(body.contains("checks the fans again"), "{body}");
        assert!(rig.worker.memory.restore.is_some(), "kept until checked");
    }

    #[test]
    fn the_tooltip_says_the_fans_go_up_after_the_wait_after_a_start() {
        let mut rig = Rig::new(Some(Goal::Max));
        rig.doing(Doing::Folding);
        rig.run_for(2);
        let soon = FanLine::Soon {
            goal: Goal::Max,
            app: "DAMX".to_string(),
        };
        assert_eq!(rig.line(), soon);
        assert_eq!(
            soon.text(&|_| String::new()).as_deref(),
            Some("Fans: Max (DAMX) in a few seconds")
        );
        assert!(rig.sets().is_empty());
        rig.run_for(30);
        assert!(matches!(rig.line(), FanLine::Up { .. }), "{:?}", rig.line());
        // A speed without a table says so at once, not after the wait.
        let mut rig = Rig::new(Some(Goal::Rpm(3500)));
        rig.doing(Doing::Folding);
        rig.run_for(2);
        assert_eq!(rig.line(), FanLine::NotMeasured);
    }

    #[test]
    fn the_check_after_measuring_does_not_take_it_for_sleep() {
        let mut rig = Rig::new(Some(Goal::Max));
        rig.run_for(30);
        measure_with(&mut rig, |_| {});
        // Measuring took three minutes of the fan thread's time.
        rig.now += 180;
        rig.run_for(10);
        let log: Vec<&String> = rig.reports.iter().flat_map(|report| &report.log).collect();
        assert!(!log.iter().any(|line| line.contains("asleep")), "{log:#?}");
    }

    #[test]
    fn measuring_is_logged_from_the_reading_before_to_the_put_back() {
        let mut rig = Rig::new(None);
        rig.state.lock().unwrap().setting = Setting::Levels(vec![25, 25]);
        let (notices, log) = measure_logged(&mut rig, |_| {});
        assert_eq!(notices, ["Fan speeds measured"]);
        let find = |start: &str| {
            log.iter()
                .position(|line| line.starts_with(start))
                .unwrap_or_else(|| panic!("no {start:?} in {log:#?}"))
        };
        let before = find("measuring: before, DAMX shows Levels([25, 25])");
        let first = find("measuring step 1 of ");
        let done = find("measuring: done: CPU fan up to ");
        let putting = find("measuring: putting the fans back: Levels([25, 25])");
        let back = find("measuring: DAMX shows Levels([25, 25]): the fans are back");
        assert!(before < first && first < done && done < putting && putting < back);
        assert!(log[first].contains("CPU fan") && log[first].contains("RPM"));
    }

    #[test]
    fn a_put_back_after_measuring_that_does_not_show_is_a_failed_put_back() {
        let mut rig = Rig::new(None);
        {
            let mut state = rig.state.lock().unwrap();
            state.setting = Setting::Levels(vec![25, 25]);
            // DAMX says yes to the put-back but keeps the last test level.
            state.ignore_setting = Some(Setting::Levels(vec![25, 25]));
        }
        let (notices, log) = measure_logged(&mut rig, |_| {});
        assert_eq!(notices, ["Fans not put back after measuring"]);
        assert!(
            log.iter()
                .any(|line| line.contains("DAMX shows Max afterwards, not Levels([25, 25])")),
            "{log:#?}"
        );
        // Kept, to be tried again.
        assert!(plan::load(&memory_file(&rig)).restore.is_some());
    }

    #[test]
    fn a_crash_while_measuring_still_ends_with_the_fans_back() {
        let mut rig = Rig::new(None);
        rig.state.lock().unwrap().setting = Setting::Levels(vec![25, 25]);
        // What fan-state.json holds at the first test level.
        let file = memory_file(&rig);
        let copy = rig.dir.path().join("mid-measuring.json");
        let (from, to) = (file.clone(), copy.clone());
        measure_with(&mut rig, move |fake| {
            if fake.sets.len() == 1 {
                std::fs::copy(&from, &to).unwrap();
            }
        });
        let during = plan::load(&copy);
        let restore = during.restore.expect("saved before the first test level");
        assert_eq!(restore.to, Setting::Levels(vec![25, 25]));
        assert_eq!(restore.only_if, None, "whatever test level the fans show");
        // Afterwards nothing is left to do.
        assert_eq!(plan::load(&file).restore, None);

        // The crash: the fans stay at a test level with that file. The next
        // start (or the runner) puts them back.
        std::fs::copy(&copy, &file).unwrap();
        rig.state.lock().unwrap().setting = Setting::Levels(vec![10, 10]);
        rig.worker = Rig::worker(&rig.dir, None);
        rig.now += 600;
        rig.run_for(30);
        assert_eq!(rig.setting(), Setting::Levels(vec![25, 25]));
        assert_eq!(plan::load(&file).restore, None);
    }

    #[test]
    fn a_failed_put_back_after_measuring_is_tried_again() {
        let mut rig = Rig::new(None);
        rig.state.lock().unwrap().setting = Setting::Levels(vec![25, 25]);
        rig.state.lock().unwrap().fail_setting = Some(Setting::Levels(vec![25, 25]));
        let notices = measure_with(&mut rig, |_| {});
        assert_eq!(notices, vec!["Fans not put back after measuring"]);
        assert_ne!(rig.setting(), Setting::Levels(vec![25, 25]));
        let pending = plan::load(&memory_file(&rig)).restore.expect("kept");
        assert_eq!(pending.attempts, 1);
        // It works again: the next checks put them back.
        rig.state.lock().unwrap().fail_setting = None;
        rig.now = rig.now.max(now());
        rig.run_for(30);
        assert_eq!(rig.setting(), Setting::Levels(vec![25, 25]));
        assert_eq!(plan::load(&memory_file(&rig)).restore, None);
    }

    #[test]
    fn measuring_changes_nothing_when_the_app_cannot_be_read() {
        let mut rig = Rig::new(None);
        rig.worker.ensure_app(rig.now, &mut Vec::new());
        rig.state.lock().unwrap().fail_reads = 1;
        let notices = measure_with(&mut rig, |_| {});
        assert_eq!(notices, vec!["Fan speeds not measured"]);
        assert!(rig.sets().is_empty());
    }

    #[test]
    fn measuring_waits_for_a_put_back_from_before() {
        let mut rig = Rig::new(None);
        rig.worker.memory.restore = Some(plan::Restore::new(AppKind::Damx, Setting::Auto, None, T));
        let notices = measure_with(&mut rig, |_| {});
        assert_eq!(notices, vec!["Fan speeds not measured"]);
        assert!(rig.sets().is_empty());
    }

    #[test]
    fn a_table_is_not_used_once_its_sensor_is_gone() {
        let mut rig = Rig::new(Some(Goal::Rpm(3500)));
        rig.measured();
        rig.run_for(30);
        // The GPU fan's sensor file goes away after the sensors were found.
        std::fs::remove_file(rig.dir.path().join("hwmon/hwmon0/fan2_input")).unwrap();
        rig.doing(Doing::Folding);
        rig.run_for(10);
        assert!(rig.sets().is_empty());
        assert_eq!(rig.line(), FanLine::NotMeasured);
    }

    #[test]
    fn no_put_back_is_written_when_it_cannot_be_saved_as_in_progress() {
        let mut rig = Rig::new(Some(Goal::Max));
        rig.run_for(30);
        rig.doing(Doing::Folding);
        rig.run_for(2);
        assert_eq!(rig.setting(), Setting::Max);
        // The state folder can no longer be written to: a file where the
        // folder was.
        let state = rig.dir.path().join("state");
        std::fs::remove_dir_all(&state).unwrap();
        std::fs::write(&state, "not a folder").unwrap();
        rig.doing(Doing::Paused);
        rig.run_for(70);
        assert_eq!(rig.setting(), Setting::Max, "not written blind");
        assert!(rig.worker.memory.restore.is_some(), "still to do");
        // Writable again: put back.
        std::fs::remove_file(&state).unwrap();
        rig.run_for(130);
        assert_eq!(rig.setting(), Setting::Auto);
    }

    #[test]
    fn measuring_is_refused_for_a_command_that_takes_rpm() {
        TAKES_RPM.with(|cell| cell.set(true));
        let mut rig = Rig::new(None);
        rig.state.lock().unwrap().setting = Setting::Levels(vec![40, 40]);
        let notices = measure_with(&mut rig, |_| {});
        TAKES_RPM.with(|cell| cell.set(false));
        assert_eq!(notices, vec!["Fan speeds not measured"]);
        assert!(rig.sets().is_empty(), "nothing changed, nothing put back");
    }

    #[test]
    fn measuring_waits_until_the_tray_acts_on_the_schedules() {
        let mut rig = Rig::new(None);
        let mut input = rig.worker.input.clone();
        input.active = false;
        rig.worker.set_input(input);
        let notices = measure_with(&mut rig, |_| {});
        assert_eq!(notices, vec!["Fan speeds not measured"]);
        assert!(rig.sets().is_empty());
    }

    #[test]
    fn the_tooltip_lines() {
        let time = |_| "5:00 PM".to_string();
        let up = FanLine::Up {
            goal: Goal::Rpm(6000),
            app: "DAMX".to_string(),
            until: Some(T),
        };
        assert_eq!(
            up.text(&time).unwrap(),
            "Fans: 6,000 RPM (DAMX) until 5:00 PM"
        );
        let up = FanLine::Up {
            goal: Goal::Max,
            app: "DAMX".to_string(),
            until: None,
        };
        assert_eq!(up.text(&time).unwrap(), "Fans: Max (DAMX) while folding");
        assert_eq!(FanLine::Nothing.text(&time), None);
    }
}
