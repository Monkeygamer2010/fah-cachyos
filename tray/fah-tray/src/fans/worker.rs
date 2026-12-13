//! The fan thread: carries out what plan.rs decides, with the fan app
//! found in fans/mod.rs.
//!
//! The main loop (app.rs) sends it what the client does and which window
//! is open about once a second; it checks every CHECK_EVERY seconds on its
//! own thread, so a fan app that is slow to answer never holds up the tray
//! menu. It reports back what the Settings menu and the tooltip should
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

use std::path::PathBuf;
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender};
use std::thread;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use crate::event::Event;
use crate::fans::custom::CustomCommands;
use crate::fans::measure::{self, Measuring, Probe, Stopped};
use crate::fans::plan::{self, Action, Memory, Notice, Situation, WindowNow};
use crate::fans::rpm::{self, Correction, Sensor, Steer, Table};
use crate::fans::{AfterFolding, AppKind, FanApp, Found, Goal, Reading, Setting, Setup, power};
use crate::scheduler::Doing;
use crate::tray::FanView;

/// How often the fan thread checks.
pub const CHECK_EVERY: i64 = 2;

/// While no fan app answers, look again this often.
const LOOK_AGAIN: i64 = 60;

/// What the main loop tells the fan thread about once a second.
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

/// The fan settings from the config file.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct FanSettings {
    pub general: Option<Goal>,
    pub after: AfterFolding,
    pub app: AppKind,
    pub custom: CustomCommands,
}

/// Messages to the fan thread.
pub enum ToFans {
    Input(FanInput),
    Settings(FanSettings),
    Measure,
    StopMeasuring,
    /// Put the fans back and end; says so on the sender when done.
    Quit(Sender<()>),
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
                "Fans: not turned up: measure the fan speeds first (Settings)".to_string()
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
    /// The tray's first check counts as a disturbance (it may have just
    /// started after a crash); the runner's does not (it runs every minute).
    disturb_at_start: bool,
    asked_to_measure: bool,
    /// Why the fans could not go up at the last try (no table, no app).
    blocked: Option<FanLine>,
    measuring: Option<String>,
    line: FanLine,
    last_report: Option<(FanView, FanLine)>,
}

/// Now, in seconds since 1970.
pub fn now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |time| time.as_secs() as i64)
}

impl Worker {
    pub fn new(
        places: Places,
        settings: FanSettings,
        open: Open,
        disturb_at_start: bool,
    ) -> Worker {
        let memory = places
            .memory_file
            .as_deref()
            .map(plan::load)
            .unwrap_or_default();
        Worker {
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
            disturb_at_start,
            asked_to_measure: false,
            blocked: None,
            measuring: None,
            line: FanLine::Nothing,
            last_report: None,
        }
    }

    pub fn set_input(&mut self, input: FanInput) {
        self.input = input;
    }

    /// New settings. A change of fan app (or of your commands) while the
    /// tray has the fans up puts them back with the old app first.
    pub fn use_settings(&mut self, settings: FanSettings, now: i64) -> Vec<String> {
        let mut log = Vec::new();
        let app_changed =
            settings.app != self.settings.app || settings.custom != self.settings.custom;
        if app_changed {
            if self.memory.held.is_some() || self.memory.restore.is_some() {
                log.push(
                    "the fan app was changed: putting the fans back with the old one first"
                        .to_string(),
                );
                self.put_back_now(now, &mut log);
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
        if found != self.found {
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

    /// One check. Returns a report when something to show changed.
    pub fn check(&mut self, now: i64) -> Option<FanReport> {
        let mut log = Vec::new();
        let mut notice = None;
        let mut ask_measure = false;
        if !self.input.active || self.measuring.is_some() {
            return None;
        }
        self.ensure_app(now, &mut log);
        let on_battery = power::on_battery(&self.places.power);
        let mut disturbed = false;
        if !self.started {
            self.started = true;
            disturbed = self.disturb_at_start;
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
        };
        if plan::observe(&mut self.memory, &situation) {
            log.push("a gap between checks: the computer was asleep".to_string());
            situation.disturbed = true;
        }
        let want = plan::wanted(&self.memory, &situation);

        if self.app.is_none() {
            self.line = if want.is_some() || self.memory.held.is_some() {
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
        Some(match goal {
            Goal::Max => (Setting::Max, None),
            Goal::Percent(percent) => (Setting::Levels(vec![percent; fans]), None),
            Goal::Rpm(rpm) if app.takes_rpm() => (Setting::Levels(vec![100; fans]), Some(rpm)),
            Goal::Rpm(rpm) => {
                let table = self.table.as_ref()?;
                let levels = table.levels_for(rpm);
                let levels = if levels.len() == fans {
                    levels
                } else {
                    // The app's fans do not match the sensors one to one:
                    // one level for all, the highest.
                    vec![levels.iter().copied().max().unwrap_or(100); fans]
                };
                (Setting::Levels(levels), Some(rpm))
            }
        })
    }

    /// Carries out one action.
    fn carry_out(
        &mut self,
        action: Action,
        reading: Option<&Result<Reading, String>>,
        now: i64,
        log: &mut Vec<String>,
        notice: &mut Option<Notice>,
        ask_measure: &mut bool,
    ) {
        let Some(app) = self.app.as_ref() else { return };
        let name = app.kind().name();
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
                let before = match (action, reading) {
                    (Action::Raise(_), Some(Ok(reading))) => {
                        let same = |a: &Setting, b: &Setting| app.same(a, b);
                        plan::before_for_raise(&self.memory, reading, &same)
                    }
                    _ => None,
                };
                let Some(app) = self.app.as_mut() else { return };
                if let Err(problem) = app.set(&setting, rpm) {
                    log.push(format!("{name} did not turn the fans up: {problem}"));
                    self.blocked = Some(FanLine::NoApp(problem));
                    return;
                }
                let set = app
                    .read()
                    .ok()
                    .and_then(|reading| reading.setting)
                    .unwrap_or(setting.clone());
                log.push(format!(
                    "fans set to {} ({setting:?}) with {name}",
                    goal.words()
                ));
                self.blocked = None;
                if matches!(action, Action::Raise(_)) {
                    plan::raised(&mut self.memory, app.kind(), goal, set, before, now);
                } else {
                    plan::set_again(&mut self.memory, goal, set);
                }
                self.start_correction(goal, &setting);
            }
            Action::Reapply => {
                let Some(held) = self.memory.held.clone() else {
                    return;
                };
                let target = self.target_for(held.goal);
                let (setting, rpm) = target.unwrap_or((held.set.clone(), None));
                let Some(app) = self.app.as_mut() else { return };
                match app.set(&setting, rpm) {
                    Ok(()) => {
                        log.push(format!("fans set again to {}", held.goal.words()));
                        let set = app
                            .read()
                            .ok()
                            .and_then(|reading| reading.setting)
                            .unwrap_or(setting.clone());
                        plan::set_again(&mut self.memory, held.goal, set);
                        self.start_correction(held.goal, &setting);
                    }
                    Err(problem) => {
                        log.push(format!("{name} did not set the fans again: {problem}"))
                    }
                }
            }
            Action::Restore => {
                let Some(restore) = self.memory.restore.clone() else {
                    return;
                };
                let Some(app) = self.app.as_mut() else { return };
                let result = app.set(&restore.to, None);
                match &result {
                    Ok(()) => log.push(format!("fans put back ({:?})", restore.to)),
                    Err(problem) => log.push(format!("putting the fans back failed: {problem}")),
                }
                self.correction = None;
                *notice =
                    plan::restore_result(&mut self.memory, result, now, name).or(notice.take());
            }
        }
    }

    /// Starts steering towards a target in RPM (when the sensors match the
    /// app's fans one to one).
    fn start_correction(&mut self, goal: Goal, setting: &Setting) {
        self.correction = None;
        let (Goal::Rpm(rpm), Setting::Levels(levels), Some(table)) = (goal, setting, &self.table)
        else {
            return;
        };
        if self.app.as_ref().is_some_and(|app| app.takes_rpm())
            || levels.len() != self.sensors.len()
            || table.fans.len() != self.sensors.len()
        {
            return;
        }
        self.correction = Some((rpm, Correction::new(table.reachable(rpm), levels.clone())));
    }

    /// One step of steering towards the target speed.
    fn steer(&mut self, now: i64, log: &mut Vec<String>) {
        let settling = self.memory.settle_until.is_some_and(|until| now < until);
        if settling || self.memory.held.is_none() {
            return;
        }
        let (Some((rpm, correction)), Some(table)) =
            (self.correction.as_mut(), self.table.as_ref())
        else {
            return;
        };
        let speeds = rpm::read_rpm(&self.places.hwmon, &self.sensors);
        match correction.observe(table, &speeds) {
            Steer::Wait => {}
            Steer::Set(levels) => {
                let goal = Goal::Rpm(*rpm);
                let setting = Setting::Levels(levels);
                let Some(app) = self.app.as_mut() else { return };
                match app.set(&setting, Some(*rpm)) {
                    Ok(()) => {
                        log.push(format!(
                            "speeds {speeds:?}: nudging the fans to {setting:?}"
                        ));
                        let set = app
                            .read()
                            .ok()
                            .and_then(|reading| reading.setting)
                            .unwrap_or(setting);
                        plan::set_again(&mut self.memory, goal, set);
                    }
                    Err(problem) => {
                        log.push(format!("could not nudge the fans: {problem}"));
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
        if let Some(restore) = &self.memory.restore
            && restore.attempts > 0
        {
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
            AppKind::Auto => "no fan app found (see Settings, Fan app)".to_string(),
            kind => self
                .found
                .lines
                .last()
                .cloned()
                .unwrap_or_else(|| format!("{} is not available", kind.name())),
        }
    }

    /// What the Settings menu shows.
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

    /// Writes the memory file when it changed.
    fn save(&mut self) {
        if self.memory == self.saved {
            return;
        }
        if let Some(path) = &self.places.memory_file
            && plan::save(&self.memory, path).is_ok()
        {
            self.saved = self.memory.clone();
        }
    }

    /// Puts the fans back now (the tray quits, or the app changes): a few
    /// tries a moment apart. If it still fails, it stays remembered for the
    /// next start (or the logged-out runner).
    fn put_back_now(&mut self, now: i64, log: &mut Vec<String>) {
        if let Some(held) = self.memory.held.take() {
            let to = match self.settings.after {
                AfterFolding::Auto => Setting::Auto,
                AfterFolding::Back => held.before.clone().unwrap_or(Setting::Auto),
            };
            self.memory.restore = Some(plan::Restore {
                app: held.app,
                to,
                only_if: Some(held.set.clone()),
                attempts: 0,
                next_try: now,
                told: false,
                problem: None,
            });
        }
        self.ensure_app(now, log);
        for attempt in 0..plan::RETRIES_SOON {
            let (Some(restore), Some(app)) = (self.memory.restore.clone(), self.app.as_mut())
            else {
                break;
            };
            match app.set(&restore.to, None) {
                Ok(()) => {
                    log.push(format!("fans put back ({:?})", restore.to));
                    self.memory.restore = None;
                }
                Err(problem) => {
                    log.push(format!("putting the fans back failed: {problem}"));
                    if attempt + 1 < plan::RETRIES_SOON {
                        thread::sleep(self.places.second * 2);
                    }
                }
            }
        }
        self.save();
    }

    /// The tray quits: put the fans back.
    pub fn quit(&mut self, now: i64) -> Vec<String> {
        let mut log = Vec::new();
        if self.memory.held.is_some() || self.memory.restore.is_some() {
            self.put_back_now(now, &mut log);
        }
        log
    }

    /// "Measure now": measures the fan speeds, reporting progress on
    /// `events`, and puts the fans back afterwards. Messages that arrive
    /// meanwhile are kept in `later` (a Quit ends measuring at once).
    pub fn measure(
        &mut self,
        now: i64,
        control: &Receiver<ToFans>,
        events: &Sender<Event>,
        later: &mut Vec<ToFans>,
    ) {
        let mut log = Vec::new();
        self.ensure_app(now, &mut log);
        let problem = if self.app.is_none() {
            Some(self.no_app_words())
        } else if self.sensors.is_empty() {
            Some("no fan speed sensors were found on this computer".to_string())
        } else if power::on_battery(&self.places.power) {
            Some("the laptop runs on battery: plug in the charger first".to_string())
        } else {
            None
        };
        if let Some(problem) = problem {
            let _ = events.send(Event::Fans(FanReport {
                view: self.view(),
                line: self.line.clone(),
                notice: Some(Notice {
                    title: "Fan speeds not measured".to_string(),
                    body: problem,
                }),
                ..FanReport::default()
            }));
            return;
        }
        let Some(mut app) = self.app.take() else {
            return;
        };
        let before = app.read().ok().and_then(|reading| reading.setting);
        let kind = app.kind();
        let app_fans = app.fan_names().len().max(1);
        self.measuring = Some("Measuring fan speeds…".to_string());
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
            };
            let measuring = Measuring {
                app: kind.key(),
                sensors: &self.sensors,
                app_fans,
                top_level: if kind == AppKind::Damx { 99 } else { 100 },
                has_max_mode: kind == AppKind::Damx,
                now,
            };
            measure::measure(&mut probe, &measuring)
        };
        // Put the fans back as they were before measuring.
        let back = before.unwrap_or(Setting::Auto);
        let put_back = app.set(&back, None);
        self.app = Some(app);
        self.measuring = None;
        let notice = match (result, put_back) {
            (_, Err(problem)) => Notice {
                title: "Fans not put back after measuring".to_string(),
                body: format!("{problem}. Open the fan app and choose Auto."),
            },
            (Ok(table), Ok(())) => {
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
            (Err(Stopped::Cancelled), Ok(())) => Notice {
                title: "Measuring stopped".to_string(),
                body: "The fans are back to how they were.".to_string(),
            },
            (Err(Stopped::Failed(problem)), Ok(())) => Notice {
                title: "Fan speeds not measured".to_string(),
                body: format!("{problem}. The fans are back to how they were."),
            },
        };
        // The tray's own level, if it had the fans up, is set again soon.
        self.memory.reconcile_due = self.memory.held.is_some();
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
    later: &'a mut Vec<ToFans>,
    second: Duration,
    view: FanView,
}

impl Probe for WorkerProbe<'_> {
    fn set(&mut self, setting: &Setting) -> Result<(), String> {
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
                        self.later.push(ToFans::Quit(done));
                        return false;
                    }
                    ToFans::Measure => {}
                    other => self.later.push(other),
                }
            }
            thread::sleep(self.second / 10);
        }
        true
    }

    fn on_ac(&mut self) -> bool {
        !power::on_battery(self.power)
    }

    fn progress(&mut self, text: &str) {
        let mut view = self.view.clone();
        view.measuring = Some(text.to_string());
        let _ = self.events.send(Event::Fans(FanReport {
            view,
            line: FanLine::Measuring(text.to_string()),
            ..FanReport::default()
        }));
    }
}

/// The fan thread's loop: checks every CHECK_EVERY seconds and handles
/// messages, until told to quit (or the main loop is gone).
pub fn run(mut worker: Worker, control: Receiver<ToFans>, events: Sender<Event>) {
    let mut last_check = 0;
    let mut later: Vec<ToFans> = Vec::new();
    loop {
        let message = if let Some(message) = later.pop() {
            Ok(message)
        } else {
            control.recv_timeout(Duration::from_millis(500))
        };
        let now = now();
        match message {
            Ok(ToFans::Input(input)) => worker.set_input(input),
            Ok(ToFans::Settings(settings)) => {
                let log = worker.use_settings(settings, now);
                if !log.is_empty() {
                    let _ = events.send(Event::Fans(FanReport {
                        view: worker.view(),
                        log,
                        ..FanReport::default()
                    }));
                }
                last_check = 0;
            }
            Ok(ToFans::Measure) => worker.measure(now, &control, &events, &mut later),
            Ok(ToFans::StopMeasuring) => {}
            Ok(ToFans::Quit(done)) => {
                let log = worker.quit(now);
                let _ = events.send(Event::Fans(FanReport {
                    log,
                    ..FanReport::default()
                }));
                let _ = done.send(());
                return;
            }
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => {
                worker.quit(now);
                return;
            }
        }
        if now - last_check >= CHECK_EVERY {
            last_check = now;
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
                sets: Vec::new(),
                rpm_given: Vec::new(),
                down: false,
                instance: 0,
                reads: 0,
            }
        }
    }

    struct FakeApp {
        state: Arc<Mutex<Fake>>,
        takes_rpm: bool,
    }

    impl FanApp for FakeApp {
        fn kind(&self) -> AppKind {
            AppKind::Damx
        }
        fn read(&mut self) -> Result<Reading, String> {
            let mut state = self.state.lock().unwrap();
            state.reads += 1;
            if state.down {
                return Err("DAMX's daemon is not running".to_string());
            }
            Ok(Reading {
                setting: Some(state.setting.clone()),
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
            if state.fail_sets > 0 {
                state.fail_sets -= 1;
                return Err("DAMX could not do it: Invalid argument".to_string());
            }
            state.setting = setting.clone();
            state.sets.push(setting.clone());
            state.rpm_given.push(rpm);
            Ok(())
        }
        fn fan_names(&self) -> Vec<String> {
            vec!["CPU fan".to_string(), "GPU fan".to_string()]
        }
        fn takes_rpm(&self) -> bool {
            self.takes_rpm
        }
    }

    thread_local! {
        /// The pretend app the next `open` hands out (one per test thread).
        static NEXT: std::cell::RefCell<Option<Arc<Mutex<Fake>>>> = const { std::cell::RefCell::new(None) };
        static TAKES_RPM: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    }

    fn open_fake(_kind: AppKind, _setup: &Setup) -> (Option<Box<dyn FanApp>>, Found) {
        match NEXT.with(|next| next.borrow().clone()) {
            Some(state) => (
                Some(Box::new(FakeApp {
                    state,
                    takes_rpm: TAKES_RPM.with(|cell| cell.get()),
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
            let places = Places {
                memory_file: Some(dir.path().join("state").join(plan::MEMORY_FILE)),
                table_file: Some(dir.path().join("state").join(rpm::TABLE_FILE)),
                hwmon: dir.path().join("hwmon"),
                power: dir.path().join("power"),
                setup: Setup {
                    damx_socket: dir.path().join("DAMX.sock"),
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
            let mut worker = Worker::new(places, settings, open_fake, true);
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
        // Both fans top out at 5,500 RPM at 100%: both at 100, which for
        // DAMX is its Max mode.
        assert_eq!(rig.setting(), Setting::Levels(vec![100, 100]));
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
        rig.state.lock().unwrap().setting = Setting::Levels(vec![25, 25]);
        // The fans follow the level at once: 500 + 50 RPM per percent.
        let hwmon = rig.dir.path().join("hwmon");
        let state = rig.state.clone();
        let (control_sender, control) = mpsc::channel();
        let (events, receiver) = mpsc::channel();
        let done = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let stop = done.clone();
        rig.worker.places.second = Duration::from_millis(5);
        let follower = thread::spawn(move || {
            while !stop.load(std::sync::atomic::Ordering::Relaxed) {
                if let Setting::Levels(levels) = state.lock().unwrap().setting.clone() {
                    for (fan, level) in levels.iter().enumerate() {
                        let rpm = if *level < 5 {
                            0
                        } else {
                            500 + 50 * u32::from(*level)
                        };
                        set_rpm(&hwmon, 0, fan as u32 + 1, rpm);
                    }
                }
                if let Setting::Max = state.lock().unwrap().setting {
                    set_rpm(&hwmon, 0, 1, 6100);
                    set_rpm(&hwmon, 0, 2, 5900);
                }
                thread::sleep(Duration::from_millis(1));
            }
        });
        rig.worker.ensure_app(rig.now, &mut Vec::new());
        let mut later = Vec::new();
        rig.worker.measure(rig.now, &control, &events, &mut later);
        done.store(true, std::sync::atomic::Ordering::Relaxed);
        drop(control_sender);
        let _ = follower.join();
        assert_eq!(rig.setting(), Setting::Levels(vec![25, 25]), "put back");
        let view = rig.worker.view();
        assert_eq!(view.table.len(), 2, "{view:?}");
        assert!(view.top_rpm.unwrap() >= 5900);
        let notices: Vec<String> = receiver
            .try_iter()
            .filter_map(|event| match event {
                Event::Fans(report) => report.notice.map(|notice| notice.title),
                _ => None,
            })
            .collect();
        assert_eq!(notices, vec!["Fan speeds measured"]);
    }

    #[test]
    fn measuring_refuses_on_battery() {
        let rig = Rig::new(None);
        crate::fans::power::tests::plug(&rig.dir.path().join("power"), false);
        let mut worker = rig.worker;
        let (_sender, control) = mpsc::channel();
        let (events, receiver) = mpsc::channel();
        worker.measure(T, &control, &events, &mut Vec::new());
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
        let mut worker = Worker::new(places, settings, crate::fans::open, true);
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
