//! The fan thread: keeps the fans at what the rules (plan.rs) want, with the
//! fan app found in fans/mod.rs.
//!
//! The main loop (app.rs) sends it what the client does and which window is
//! open when that changes. It works on its own thread, so a fan app that is
//! slow to answer never holds up the tray menu, and nothing in the menu or
//! the settings window holds up the fans. The logged-out runner (runner.rs)
//! uses the same `Worker`, once a minute.
//!
//! Every CHECK_EVERY seconds it asks the same three questions (`check`):
//!
//! 1. **What should the fans be now?** Up, going back, or left alone.
//! 2. **What are they really doing?** What the app says is not enough: DAMX
//!    reports the last number it was given, whatever the fans do. So the
//!    real speeds are read too, after every change and now and then
//!    (follow.rs).
//! 3. **Is there a difference?** Then the setting is sent (again). After
//!    TRIES times you are told, and it is tried every KEEP_TRYING seconds.
//!
//! Some things may change the fans without the app noticing, on some laptops:
//! a new thermal profile (profile.rs), sleep, the charger, a restart of the
//! app's service.
//! After each of them the setting is sent again at once, and what the app
//! shows then is not taken for your change. Anything else it shows, twice in
//! a row, is: then the tray leaves the fans alone.
//!
//! It also turns a target in RPM into levels with the measured table
//! (rpm.rs), measures the fans when you agreed to (measure.rs), and puts the
//! fans back when the tray quits. All its waits and limits are in limits.rs.

use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use crate::event::Event;
use crate::fans::custom::CustomCommands;
use crate::fans::follow::{Expect, still_at};
use crate::fans::limits::*;
use crate::fans::measure::{self, Measuring, Probe, Stopped};
use crate::fans::plan::{self, Held, Memory, Notice, Restore, Situation, Want, WindowNow};
use crate::fans::profile::{self, Watch};
use crate::fans::rpm::{self, Correction, Sensor, Steer, Table};
use crate::fans::{
    AfterFolding, AppKind, FanApp, Found, Goal, Reading, ScheduleFans, Setting, Setup, power,
};
use crate::scheduler::Doing;
use crate::settings_window::FanView;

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
            Some(Doing::Paused) => "the client computes nothing now",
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
    /// The settings window, which shows what the fans do, is open now (or
    /// closed again).
    Watched(bool),
    /// The debug log was turned on.
    LogStarted,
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
    /// The tray has them up: "Fans: Max (DAMX) until 5:00 PM: 6,100 and
    /// 5,900 RPM".
    Up {
        goal: Goal,
        app: String,
        until: Option<i64>,
        /// The real speeds, if they can be read.
        rpm: Vec<u32>,
    },
    /// Sent several times, but the fans do not follow.
    NotFollowing {
        goal: Goal,
        app: String,
        rpm: Vec<u32>,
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
            FanLine::Up {
                goal,
                app,
                until,
                rpm,
            } => {
                let when = match until {
                    Some(until) => format!("until {}", time(*until)),
                    None => "while folding".to_string(),
                };
                let speeds = if rpm.is_empty() {
                    String::new()
                } else {
                    format!(": {}", speeds_words(rpm))
                };
                format!("Fans: {} ({app}) {when}{speeds}", goal.words())
            }
            FanLine::NotFollowing { goal, app, rpm } => format!(
                "Fans: {} sent to {app}, but they run at {}; trying again",
                goal.words(),
                speeds_words(rpm)
            ),
            FanLine::Measuring(progress) => progress.clone(),
            FanLine::Yours => "Fans: you changed them, so the tray leaves them alone".to_string(),
            FanLine::HeldOff(why) => format!("Fans: not turned up: {why}"),
            FanLine::OnBattery => "Fans: not turned up on battery".to_string(),
            FanLine::NotMeasured => {
                "Fans: not turned up: measure the fan speeds first (Settings… → Fans)".to_string()
            }
            FanLine::NoApp(why) => format!("Fans: not turned up: {why}"),
            FanLine::PutBackFailing(why) => {
                format!("Fans: could not be put back ({why}); trying again")
            }
        })
    }
}

/// "6,100 and 5,900 RPM".
fn speeds_words(rpm: &[u32]) -> String {
    let speeds: Vec<String> = rpm.iter().map(|rpm| rpm::commas(*rpm)).collect();
    format!("{} RPM", speeds.join(" and "))
}

/// Why the fans are wanted up.
fn want_words(want: &Want) -> String {
    match &want.schedule {
        Some(schedule) => format!("the schedule {schedule} wants it"),
        None => "the client folds".to_string(),
    }
}

/// What an app is set to: "Max", "60%", "60% and 70%", "automatic".
fn setting_words(setting: &Setting) -> String {
    match setting {
        Setting::Auto => "automatic".to_string(),
        Setting::Max => "Max".to_string(),
        Setting::Levels(levels) if levels.windows(2).all(|pair| pair[0] == pair[1]) => {
            format!("{}%", levels.first().unwrap_or(&0))
        }
        Setting::Levels(levels) => {
            let levels: Vec<String> = levels.iter().map(|level| format!("{level}%")).collect();
            levels.join(" and ")
        }
        Setting::Saved(_) => "settings of its own".to_string(),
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
    /// /sys/firmware/acpi/platform_profile.
    pub profile: PathBuf,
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
            profile: PathBuf::from(profile::PROFILE),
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
    /// The tray: a check every CHECK_EVERY seconds. Whatever happened to the
    /// fans before it started is not taken for your change.
    Tray,
    /// The logged-out runner: one check a minute, each a new start.
    LoggedOut,
}

impl Runs {
    /// A gap longer than this between checks counts as a wake.
    fn gap(self) -> i64 {
        match self {
            Runs::Tray => GAP,
            Runs::LoggedOut => RUNNER_GAP,
        }
    }
}

/// Asks `app` whether `restore` may be done now. False if the app shows
/// something else than the tray's level: you changed it.
fn may_put_back(app: &mut dyn FanApp, restore: &Restore) -> Result<bool, String> {
    let reading = app.read()?;
    if let Some(why) = reading.hold_off {
        return Err(format!("not now: {why}"));
    }
    let (Some(only_if), Some(shown)) = (&restore.only_if, &reading.setting) else {
        return Ok(true);
    };
    Ok(app.same(shown, only_if) || app.back(shown, &restore.to))
}

/// Where the tray holds the fans, as the app showed it: after the last
/// write, or (while that is not confirmed) before the fans went up.
fn scope_of(held: &Held) -> &Setting {
    match (&held.set, &held.before) {
        (Setting::Saved(_), _) | (_, None) => &held.set,
        (_, Some(before)) => before,
    }
}

/// True if an app that was sent `asked` can well show `shown`: the same, or
/// about it, or a state in its own words. (DAMX also says automatic when it
/// could not read the fans.)
fn believable(asked: &Setting, shown: &Setting) -> bool {
    match (asked, shown) {
        (_, Setting::Saved(_)) => true,
        (Setting::Levels(asked), Setting::Levels(shown)) => {
            asked.len() == shown.len() && asked.iter().zip(shown).all(|(a, b)| a.abs_diff(*b) <= 5)
        }
        // (NBFC calls 100% for every fan Max.)
        (Setting::Max, Setting::Levels(levels)) | (Setting::Levels(levels), Setting::Max) => {
            levels.iter().all(|level| *level >= 95)
        }
        (asked, shown) => asked == shown,
    }
}

/// What may have changed the fans without you.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Cause {
    Start,
    Sleep,
    Charger,
    Restart,
    Profile,
}

impl Cause {
    /// Why the setting is sent again, for the debug log.
    fn words(self) -> &'static str {
        match self {
            Cause::Start => "the tray just started",
            Cause::Sleep => "the computer was asleep (or its clock was set)",
            Cause::Charger => "the charger was plugged in or out",
            Cause::Restart => "the fan app answers again or was restarted",
            Cause::Profile => "the thermal profile was written",
        }
    }
}

/// A setting that was sent, until the fans were seen to follow it.
#[derive(Debug, Clone)]
struct Sent {
    setting: Setting,
    at: i64,
    /// The speeds just before.
    before: Vec<Option<u32>>,
    /// The app showed this setting already: the speeds need not change.
    already: bool,
}

/// What became of a put-back, by the real speeds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Went {
    Back,
    /// Every fan runs on as the tray had it.
    Not,
    /// Something in between, or nothing to compare with.
    Unclear,
}

/// What the app shows, compared with what the tray set.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Look {
    /// The tray's level, or something that is not your doing.
    Ours,
    /// Something else, seen once: asked again at the next check.
    Unsure,
    /// Something else, twice: you changed the fans.
    Yours,
    /// Not now: it does not answer, or keeps the fans quiet, or shows
    /// another place than where the tray holds the fans.
    NotNow,
}

pub struct Worker {
    places: Places,
    settings: FanSettings,
    input: FanInput,
    open: Open,
    runs: Runs,

    // The fan app, and what it needs.
    app: Option<Box<dyn FanApp>>,
    found: Found,
    /// When it was last looked for.
    looked_at: Option<i64>,
    sensors: Vec<Sensor>,
    table: Option<Table>,

    // What the tray remembers, and what of that is in fan-state.json.
    memory: Memory,
    saved: Memory,
    /// The earlier record could not be read and was moved aside: said at
    /// the first check.
    unreadable: Option<Notice>,
    /// The earlier record could not be read nor moved aside: nothing is
    /// saved over it (so the fans are not turned up either).
    record_problem: Option<String>,

    // What was seen last.
    /// What the app said it is set to, and when it was asked.
    said: Option<Setting>,
    asked_at: Option<i64>,
    /// Why the app did not answer the last time, if it did not.
    silent: Option<String>,
    /// Why the app keeps the fans quiet, by its last answer.
    held_off: Option<String>,
    instance: Option<String>,
    speeds: Vec<Option<u32>>,
    speeds_at: Option<i64>,
    /// The last few speeds, to see whether they have settled.
    recent: Vec<Vec<u32>>,
    profile: Watch,
    battery: Option<bool>,

    // What is going on.
    started: bool,
    /// Something happened that may have changed the fans, and the app has not
    /// shown the tray's level since.
    disturbed: Option<Cause>,
    /// When something last happened after which a driver may set an old
    /// level again.
    disturbed_at: Option<i64>,
    /// The setting must be sent again, and why.
    again: Option<String>,
    /// The setting that was sent, until the fans follow it.
    sent: Option<Sent>,
    /// How often it was sent.
    tries: u32,
    /// How often the app refused to turn the fans up. (To put them back:
    /// `Restore::attempts`.)
    refusals: u32,
    /// What the app showed right after it refused: anything else is your
    /// doing, not a write cut short.
    after_refusal: Option<Setting>,
    /// You were told that the fans do not follow, or do not go back: not
    /// again until they did.
    told: bool,
    told_not_back: bool,
    /// Not before this moment (the app refused, or did not answer).
    not_before: i64,
    /// Why the fans could not be turned up at the last try.
    problem: Option<String>,
    /// Something else than the tray's level that the app shows, and since
    /// when.
    doubt: Option<(Setting, i64)>,
    /// The fans were not as fast as they should be, at the last look.
    slow: bool,
    /// When to see whether a driver has set the tray's old level again.
    old_level_at: Option<i64>,
    /// Since when the fans should be up while nothing is sent, and the
    /// reason that the debug log gave.
    unsent: Option<(i64, String)>,
    /// Steering towards a target in RPM.
    correction: Option<(u32, Correction)>,
    /// A write would go elsewhere than where the tray holds the fans
    /// (FanApp::covers): said once.
    elsewhere: bool,
    asked_to_measure: bool,
    measuring: Option<String>,
    /// The settings window is open and shows what the fans do.
    watched: bool,
    quitting: bool,

    // For the next report.
    line: FanLine,
    last_report: Option<(FanView, FanLine)>,
    log: Vec<String>,
    notice: Option<Notice>,
    ask_measure: bool,
}

/// Now, in seconds since 1970.
pub fn now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |time| time.as_secs() as i64)
}

/// True if `every` seconds have passed since `last` (or it never was, or the
/// clock was set back).
fn due(last: Option<i64>, every: i64, now: i64) -> bool {
    last.is_none_or(|last| now - last >= every || now < last)
}

/// True while a wait until `until` is not over. (No wait is longer than
/// KEEP_TRYING: anything beyond means that the clock was set back.)
fn waits(until: i64, now: i64) -> bool {
    (1..=KEEP_TRYING).contains(&(until - now))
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
            profile: Watch::new(&places.profile),
            places,
            settings,
            input: FanInput::default(),
            open,
            runs,
            app: None,
            found: Found::default(),
            looked_at: None,
            sensors: Vec::new(),
            table: None,
            saved: memory.clone(),
            instance: memory.instance.clone(),
            memory,
            unreadable,
            record_problem,
            said: None,
            asked_at: None,
            silent: None,
            held_off: None,
            speeds: Vec::new(),
            speeds_at: None,
            recent: Vec::new(),
            battery: None,
            started: false,
            disturbed: None,
            disturbed_at: None,
            again: None,
            sent: None,
            tries: 0,
            refusals: 0,
            after_refusal: None,
            told: false,
            told_not_back: false,
            not_before: 0,
            problem: None,
            doubt: None,
            slow: false,
            old_level_at: None,
            unsent: None,
            correction: None,
            elsewhere: false,
            asked_to_measure: false,
            measuring: None,
            watched: false,
            quitting: false,
            line: FanLine::Nothing,
            last_report: None,
            log: Vec::new(),
            notice: None,
            ask_measure: false,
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

    /// The settings window, which shows what the fans do, opened or closed.
    pub fn set_watched(&mut self, watched: bool) {
        self.watched = watched;
    }

    /// The debug log was turned on: what it was told before went nowhere, so
    /// the next check says again why nothing is sent (explain_silence).
    pub fn log_started(&mut self) {
        if let Some((_, said)) = self.unsent.as_mut() {
            said.clear();
        }
    }

    /// New settings. A change of fan app (or of your commands) while the
    /// tray has the fans up puts them back with the old app first; what
    /// it cannot put back stays for the old app (`Memory::others`).
    pub fn use_settings(&mut self, settings: FanSettings, now: i64) {
        let app_changed =
            settings.app != self.settings.app || settings.custom != self.settings.custom;
        if app_changed {
            // Only while the tray acts on the fans: until then the
            // logged-out runner does, and its put-backs stay for later.
            if self.input.active && (self.memory.held.is_some() || self.memory.restore.is_some()) {
                self.say("the fan app was changed: putting the fans back with the old one first");
                self.put_back_now(now);
            }
            self.app = None;
            self.found = Found::default();
            self.looked_at = None;
            self.said = None;
            self.asked_at = None;
            self.silent = None;
            self.held_off = None;
            self.fresh_start();
        }
        if settings.general != self.settings.general {
            // A new choice counts from now on, also after you had changed
            // the fans in their app.
            self.memory.hands_off = false;
            self.told = false;
            if let Some(held) = self.memory.held.as_mut() {
                held.pending = true; // Whatever they show now.
            }
        }
        self.places.setup.custom = settings.custom.clone();
        self.settings = settings;
        self.save();
    }

    /// What it remembers, for the tests.
    #[cfg(test)]
    pub fn memory(&self) -> &Memory {
        &self.memory
    }

    /// A line for the debug log.
    fn say(&mut self, line: impl Into<String>) {
        self.log.push(line.into());
    }

    /// The fan app's name, for messages.
    fn name(&self) -> &'static str {
        self.app
            .as_ref()
            .map_or("the fan app", |app| app.kind().name())
    }

    // --- One check ----------------------------------------------------------

    /// One check. Returns a report when something to show changed.
    pub fn check(&mut self, now: i64) -> Option<FanReport> {
        if self.measuring.is_some() {
            return None;
        }
        if !self.input.active {
            let want = plan::wanted(&self.memory, &self.situation(now));
            self.explain_silence(want.as_ref(), now);
            return self.report(None).filter(|report| !report.log.is_empty());
        }
        if let Some(unreadable) = self.unreadable.take() {
            self.say(unreadable.body.clone());
            self.notice = Some(unreadable);
        }
        let want = self.look_around(now);
        self.ensure_app(now, want.is_some() || self.owes());
        self.adopt_others(self.own_kind(), now);
        self.retry_others(now);
        if self.app.is_some() {
            self.act(want.as_ref(), now);
            self.find_old_level(now);
            if self.watched {
                self.refresh(now);
            }
        }
        self.explain_silence(want.as_ref(), now);
        self.line = self.line_now(want.as_ref());
        self.save();
        self.report(want.as_ref())
    }

    /// For the debug log: something wants the fans up, but nothing was sent
    /// for a while. Says why, once for each reason.
    fn explain_silence(&mut self, want: Option<&Want>, now: i64) {
        let held = self.memory.held.is_some() && !self.memory.hands_off;
        let Some(want) = want.filter(|_| !held || self.again.is_some()) else {
            self.unsent = None;
            return;
        };
        let (since, said) = self.unsent.take().unwrap_or((now, String::new()));
        let why = match (0..SAY_WHY_AFTER).contains(&(now - since)) {
            true => said.clone(),
            false => self.why_unsent(want),
        };
        if why != said {
            let seconds = (now - since).max(0); // (Set back, maybe.)
            self.say(format!(
                "the fans should be up, but nothing was sent for {seconds} s: {why}"
            ));
        }
        self.unsent = Some((since, why));
    }

    /// Why the fans are not turned up now.
    fn why_unsent(&self, want: &Want) -> String {
        if !self.input.active {
            return "the logged-out runner still acts on them".to_string();
        }
        if self.app.is_none() {
            return self.no_app_words();
        }
        if self.memory.hands_off {
            return "you changed the fans".to_string();
        }
        if self.battery == Some(true) {
            return "the laptop runs on battery".to_string();
        }
        if let Some(quiet) = self.quiet() {
            return quiet;
        }
        if self.target_for(want.goal).is_none() {
            return "the fan speeds were not measured yet".to_string();
        }
        if self.memory.held.is_some() && self.elsewhere {
            let name = self.name();
            return format!("{name} is on another profile, or has a new channel");
        }
        if let Some(restore) = &self.memory.restore {
            let problem = restore.problem.clone().unwrap_or_default();
            return format!("they must be put back first. {problem}");
        }
        let problem = self.problem.clone();
        problem.unwrap_or("no reason is known".to_string())
    }

    /// The tray has the fans up, or still has to put them back.
    fn owes(&self) -> bool {
        self.memory.held.is_some() || self.memory.restore.is_some()
    }

    /// True while a check in a moment would do more: the fans have not
    /// followed yet, or the app showed something once. (The logged-out runner
    /// stays for it instead of leaving it to the next minute.)
    pub fn unfinished(&self) -> bool {
        self.app.is_some()
            && self.silent.is_none()
            && self.refusals == 0
            && (self.sent.is_some() || self.again.is_some() || self.doubt.is_some() || self.slow)
    }

    /// What decides whether the fans are wanted up now.
    fn situation(&self, now: i64) -> Situation {
        Situation {
            now,
            doing: self.input.doing,
            window: self.input.window.clone(),
            general: self.settings.general,
            gap: self.runs.gap(),
        }
    }

    /// Notices what may have changed the fans, and works out what is wanted.
    fn look_around(&mut self, now: i64) -> Option<Want> {
        if !self.started {
            self.started = true;
            if self.runs == Runs::Tray {
                self.disturb(Cause::Start, now);
            }
        }
        let on_battery = power::fans_on_battery(&self.places.power);
        if self.battery.is_some_and(|before| before != on_battery) {
            self.disturb(Cause::Charger, now);
        }
        self.battery = Some(on_battery);
        let situation = self.situation(now);
        if plan::observe(&mut self.memory, &situation) {
            self.disturb(Cause::Sleep, now);
        }
        let want = plan::wanted(&self.memory, &situation);
        // Only while it matters: reading the profile asks the firmware.
        if (want.is_some() || self.owes()) && self.profile.look() {
            self.disturb(Cause::Profile, now);
        }
        want
    }

    /// Something happened that may have changed the fans: what the tray
    /// wants is sent again at once.
    fn disturb(&mut self, cause: Cause, now: i64) {
        // A profile write explains less than the others: they stay.
        if cause != Cause::Profile || self.disturbed.is_none() {
            self.disturbed = Some(cause);
        }
        if cause != Cause::Profile {
            self.disturbed_at = Some(now);
            self.old_level_at = Some(now + DRIVER_REMEMBERS);
        }
        if self.owes() {
            self.say(format!("{}: setting the fans again", cause.words()));
            self.again = Some(cause.words().to_string());
            self.tries = 0;
            self.refusals = 0;
            self.not_before = now;
            if let Some(restore) = self.memory.restore.as_mut() {
                restore.attempts = 0;
            }
        }
    }

    /// The heart of it: compares what the fans should do with what they do,
    /// and closes the difference.
    fn act(&mut self, want: Option<&Want>, now: i64) {
        // Where the profile cannot be read, only the app can say when it no
        // longer keeps the fans quiet.
        let on_battery = self.battery == Some(true);
        if self.profile.now.is_none()
            && self.held_off.is_some()
            && (want.is_some() && !on_battery || self.owes())
            && due(self.asked_at, READ_EVERY, now)
        {
            let _ = self.ask(now);
        }
        let quiet = self.quiet();
        // The hold ends. (Fans that are yours are not the battery's.)
        if self.memory.held.is_some() {
            if want.is_none() {
                self.end_hold("nothing wants the fans up any more", quiet.is_some(), now);
            } else if on_battery && !self.memory.hands_off {
                self.end_hold("the laptop runs on battery", quiet.is_some(), now);
            }
        }
        if want.is_none() {
            self.memory.hands_off = false;
        }
        let allowed = !on_battery && !self.memory.hands_off && quiet.is_none();
        let want = want.filter(|_| allowed);
        // A put-back goes first, unless the fans can go straight up again.
        if self.memory.restore.is_some() && !want.is_some_and(|want| self.skips_put_back(want, now))
        {
            return self.put_back(quiet.is_some(), now);
        }
        match want {
            Some(want) => self.hold(want, now),
            None => {
                // Not while you, the battery or Quiet say no. After Quiet
                // the fans are set again.
                self.sent = None;
                self.correction = None;
                self.problem = None;
                if self.memory.held.is_some() && quiet.is_some() {
                    self.again = Some("the quiet profile ended".to_string());
                }
            }
        }
    }

    /// Why the app keeps the fans quiet now, if it does.
    fn quiet(&self) -> Option<String> {
        let app = self.app.as_ref()?;
        match &self.profile.now {
            Some(profile) => app.quiet_in(profile),
            None => self.held_off.clone(),
        }
    }

    /// True if the fans can go up again although a put-back waits: what it
    /// would have put back is then put back later. Not if it is for
    /// somewhere else than the app shows now (another asusctl profile), nor
    /// if the goal cannot be set (a speed without a table).
    fn skips_put_back(&mut self, want: &Want, now: i64) -> bool {
        self.target_for(want.goal).is_some()
            && !waits(self.not_before, now)
            && self.ask(now).is_ok()
            && !self.put_back_elsewhere()
    }

    /// Nothing wants the fans up any more: from now on they go back.
    fn end_hold(&mut self, why: &str, quiet: bool, now: i64) {
        let Some(held) = self.memory.held.clone() else {
            return;
        };
        // Choosing Quiet is a change of yours too.
        let yours = self.memory.hands_off || quiet;
        let speeds = match self.expect_up(&held.set) {
            _ if yours => Vec::new(), // They do not run at the tray's speed.
            _ if !held.rpm.is_empty() => held.rpm.clone(),
            Expect::AtLeast(speeds) | Expect::Near(speeds) => speeds,
            _ => Vec::new(),
        };
        // Fans that ran about like that before, too, say nothing.
        let speeds = match still_at(&speeds, &held.ran) {
            (0, _) => speeds,
            _ => Vec::new(),
        };
        plan::end_hold(&mut self.memory, self.settings.after, yours, speeds, now);
        self.scope_put_back(Some(scope_of(&held)));
        self.say(match &self.memory.restore {
            Some(restore) => format!("{why}: they go to {}", setting_words(&restore.to)),
            None => format!("{why}: they stay as you set them"),
        });
        // A change of yours seen once still counts as once.
        let doubt = self.doubt.take();
        self.fresh_start();
        self.doubt = doubt;
    }

    /// Forgets how the last setting went, for a new one.
    fn fresh_start(&mut self) {
        self.again = None;
        self.sent = None;
        self.tries = 0;
        self.refusals = 0;
        self.after_refusal = None;
        self.not_before = 0;
        self.problem = None;
        self.doubt = None;
        self.slow = false;
        self.correction = None;
        self.recent.clear();
    }

    // --- Up -----------------------------------------------------------------

    /// The fans are wanted up.
    fn hold(&mut self, want: &Want, now: i64) {
        if waits(self.not_before, now) {
            return;
        }
        let unmeasured = matches!(want.goal, Goal::Rpm(_)) && self.table.is_none();
        if self.memory.held.is_none() && !unmeasured {
            // The sensors may have changed since the app was found.
            self.sensors = rpm::find_sensors(&self.places.hwmon);
        }
        let Some((setting, rpm)) = self.target_for(want.goal) else {
            if !self.asked_to_measure {
                self.asked_to_measure = true;
                self.ask_measure = true;
                self.say(format!(
                    "{} wanted, but the fan speeds were not measured yet",
                    want.goal.words()
                ));
            }
            return;
        };
        match self.memory.held.as_ref() {
            None => return self.raise(want, setting, rpm, now),
            Some(held) if held.goal != want.goal => {
                // A change of yours just before is still yours.
                if self.look(now) != Look::Ours {
                    return;
                }
                let Some(held) = self.memory.held.as_mut() else {
                    return;
                };
                held.goal = want.goal;
                held.set = setting;
                held.rpm.clear();
                held.pending = true;
                self.fresh_start();
                self.again = Some(want_words(want));
            }
            Some(_) => {}
        }
        self.keep(now);
    }

    /// Turns the fans up: notes what they are set to now, then sets them.
    fn raise(&mut self, want: &Want, setting: Setting, rpm: Option<u32>, now: i64) {
        let Ok(reading) = self.ask(now) else {
            return;
        };
        if let Some(why) = reading.hold_off {
            // (Not seen in the thermal profile, or it came just now.)
            self.problem = Some(why);
            self.not_before = now + READ_EVERY;
            return;
        }
        let mut shown = reading.setting;
        // DAMX says automatic also when it could not read the fans: ask
        // twice before that is what they go back to.
        if shown == Some(Setting::Auto)
            && let Ok(second) = self.ask(now)
        {
            shown = second.setting.or(shown);
        }
        let Some(app) = &self.app else { return };
        let kind = app.kind();
        // Only from a reading that says how the fans are set: without it,
        // "back to how they were" would have nothing to go back to. (Custom
        // commands without a read command never can say: they put back with
        // their own.)
        if shown.is_none() && app.shows_setting() {
            let problem = format!("{} did not say how the fans are set", kind.name());
            if self.problem.as_ref() != Some(&problem) {
                self.say(format!("{problem}: not turning them up"));
            }
            self.problem = Some(problem);
            self.not_before = now + ASK_AGAIN;
            return;
        }
        let before = match (&self.memory.restore, &self.memory.last, &shown) {
            (Some(restore), _, _) => Some(restore.to.clone()),
            (None, Some(last), Some(now_shown)) if self.driver_remembered(now_shown, now) => {
                last.before.clone()
            }
            _ => shown,
        };
        // Remember first, then write: a crash right after the write must
        // still find what to put back.
        let snapshot = self.memory.clone();
        self.read_speeds(now);
        self.memory.held = Some(Held {
            app: kind,
            goal: want.goal,
            set: setting.clone(),
            before: before.clone(),
            since: now,
            pending: true,
            rpm: Vec::new(),
            ran: self.recent.last().cloned().unwrap_or_default(),
            custom: (kind == AppKind::Custom).then(|| self.places.setup.custom.clone()),
        });
        self.memory.restore = None;
        self.memory.last = None;
        if let Err(problem) = self.save_now() {
            if self.problem.as_ref() != Some(&problem) {
                self.say(format!("fans not turned up: {problem}"));
            }
            self.memory = snapshot;
            self.problem = Some(problem);
            self.not_before = now + READ_EVERY;
            return;
        }
        self.fresh_start();
        self.say(format!(
            "the fans were set to {}",
            before
                .as_ref()
                .map_or("nothing the app can say".to_string(), setting_words)
        ));
        self.send_up(setting, rpm, &want_words(want), now);
    }

    /// The fans are up: sees to it that they stay so.
    fn keep(&mut self, now: i64) {
        // Did you change them? (Always asked before they are set again.)
        let every = if self.watched {
            READ_EVERY_OPEN
        } else {
            READ_EVERY
        };
        if (self.again.is_some() || self.doubt.is_some() || due(self.asked_at, every, now))
            && self.look(now) != Look::Ours
        {
            return;
        }
        // Something else may have: then they are set again.
        if let Some(why) = self.again.clone() {
            if let Some((setting, rpm)) = self.held_target() {
                self.send_up(setting, rpm, &why, now);
            }
            return;
        }
        // Do they still run as they should?
        let settling = self
            .memory
            .held
            .as_ref()
            .is_some_and(|held| held.rpm.is_empty());
        if self.sent.is_some()
            || self.correction.is_some()
            || self.slow
            || settling
            || due(self.speeds_at, SPEED_EVERY, now)
        {
            self.read_speeds(now);
            if self
                .memory
                .held
                .as_ref()
                .is_some_and(|held| held.set == Setting::Max)
            {
                self.learn_max();
            }
            if self.sent.is_some() {
                return self.after_sending(now);
            }
            self.check_speeds();
            if !self.slow && self.again.is_none() {
                self.steer(now);
            }
        }
    }

    /// What to send for the hold: the levels it was corrected to, or those
    /// for its goal.
    fn held_target(&self) -> Option<(Setting, Option<u32>)> {
        let held = self.memory.held.as_ref()?;
        match (held.goal, &held.set) {
            (Goal::Rpm(rpm), Setting::Levels(_)) if !self.app.as_ref()?.takes_rpm() => {
                Some((held.set.clone(), Some(rpm)))
            }
            _ => self.target_for(held.goal),
        }
    }

    /// Sends the setting for the goal, and reads back what the app says.
    fn send_up(&mut self, setting: Setting, rpm: Option<u32>, why: &str, now: i64) {
        self.read_speeds(now);
        self.again = None;
        self.correction = None;
        self.recent.clear();
        if let Some(held) = self.memory.held.as_mut() {
            held.pending = true;
        }
        // (What to put back is on the disk already, so go on if it fails.)
        let _ = self.save_now();
        let ran = self.speeds_text();
        let name = self.name();
        let Some(app) = self.app.as_mut() else { return };
        if let Err(problem) = app.set(&setting, rpm) {
            return self.refused(&setting, problem, now);
        }
        self.problem = None;
        self.refusals = 0;
        self.after_refusal = None;
        self.tries += 1;
        self.say(format!(
            "sent {} to {name} (try {}): {why}; the fans ran at {ran}",
            setting_words(&setting),
            self.tries
        ));
        let already = match &self.sent {
            Some(sent) => sent.already,
            None => self.said.as_ref() == Some(&setting),
        };
        self.sent = Some(Sent {
            setting: setting.clone(),
            at: now,
            before: self.speeds.clone(),
            already,
        });
        self.confirm(&setting, now);
    }

    /// The app did not take the setting.
    fn refused(&mut self, setting: &Setting, problem: String, now: i64) {
        let name = self.name();
        self.say(format!(
            "{name} did not take {}: {problem}",
            setting_words(setting)
        ));
        self.sent = None;
        self.again = Some(format!("{name} did not take it before"));
        // A service that is down will be back; a refusal may stay.
        let down = self.ask(now).is_err();
        self.problem = Some(problem.clone());
        if down {
            self.not_before = now + ASK_AGAIN;
            return;
        }
        self.refusals += 1;
        self.after_refusal = self.said.clone();
        self.disturbed = None;
        self.not_before = now
            + if self.refusals < TRIES {
                REFUSED_AGAIN
            } else {
                KEEP_TRYING
            };
        if self.refusals >= TRIES {
            let problem = format!("{name} did not turn the fans up: {problem}");
            self.tell_not_up("Fans not turned up", problem);
        }
    }

    /// Reads back what the app says right after it took `asked`: that is the
    /// tray's level from now on.
    fn confirm(&mut self, asked: &Setting, now: i64) {
        let scope = self.memory.held.as_ref().map(|held| scope_of(held).clone());
        let reading = self.ask(now);
        // Another profile came between the write and the read: what it shows
        // is not where the tray holds the fans.
        let elsewhere = match (&scope, &self.app) {
            (Some(scope), Some(app)) => !app.covers(scope),
            _ => false,
        };
        let shown = match reading {
            Ok(reading) if !elsewhere => reading.setting.or(Some(asked.clone())),
            _ => None,
        };
        let believed = shown.clone().filter(|shown| believable(asked, shown));
        if let (Some(shown), None) = (&shown, &believed) {
            self.say(format!(
                "{} says {} right after",
                self.name(),
                setting_words(shown)
            ));
        }
        if let Some(held) = self.memory.held.as_mut() {
            held.pending = believed.is_none();
            held.set = believed.clone().unwrap_or_else(|| asked.clone());
        }
        if believed.is_some() {
            self.disturbed = None;
            self.doubt = None;
        }
    }

    /// Looks whether the fans follow what was sent, and what to do if not.
    fn after_sending(&mut self, now: i64) {
        let Some(sent) = self.sent.clone() else {
            return;
        };
        let waited = now - sent.at;
        let max = sent.setting == Setting::Max;
        let expect = self.expect_up(&sent.setting);
        let met = expect.met(&self.speeds);
        // With nothing to compare with, any change shows that they follow;
        // for Max, only getting faster (by a tenth, each of them).
        // (A connector without a fan always says 0.)
        let fans = self.speeds.iter().zip(&sent.before);
        let mut fans = fans.filter(|pair| *pair != (&Some(0), &Some(0))).peekable();
        let faster =
            |(now, before): (&Option<u32>, &Option<u32>)| *now > before.map(|rpm| rpm + rpm / 10);
        let changed = if max {
            fans.peek().is_some() && fans.all(faster)
        } else {
            let ran = sent.before.iter().copied().flatten().collect();
            Expect::AwayFrom(ran).met(&self.speeds) != Some(false)
        };
        let readable = !self.speeds.is_empty() && self.speeds.iter().all(Option::is_some);
        let instead = match (met, &expect) {
            (Some(true), _) => return self.followed(waited),
            (None, _) if !readable => return self.followed(waited),
            (None, _) if max && changed => {
                self.memory.max_rpm = self.speeds.iter().copied().flatten().collect();
                return self.followed(waited);
            }
            _ if (0..UP_WITHIN).contains(&waited) => return,
            (None, _) if changed || sent.already || (!max && self.tries >= TRIES) => {
                return self.followed(waited);
            }
            (_, Expect::AtLeast(rpm) | Expect::Near(rpm)) => format!(
                "instead of about {}. If that is as fast as they go now, measure them \
                 (Settings… → Fans)",
                speeds_words(rpm)
            ),
            _ => "no faster than before".to_string(),
        };
        if self.tries >= TRIES {
            // (Without a measured table: on a hot laptop they may have been
            // that fast already.)
            if met.is_some() || !self.hot() {
                let said = self.said.as_ref();
                let problem = format!(
                    "{} says {}, but the fans run at {}, {instead}",
                    self.name(),
                    said.map_or("nothing".to_string(), setting_words),
                    self.speeds_text()
                );
                self.tell_not_up("Fans do not follow", problem);
            }
            if (0..KEEP_TRYING).contains(&waited) {
                return;
            }
        }
        self.again = Some(format!(
            "the fans run at {}: they did not follow",
            self.speeds_text()
        ));
        self.keep(now);
    }

    /// The fans do what was sent.
    fn followed(&mut self, waited: i64) {
        let speeds = self.speeds_text();
        self.say(format!("after {waited} s the fans run at {speeds}: fine"));
        self.sent = None;
        self.tries = 0;
        self.told = false;
        self.start_correction();
    }

    /// Tells you once that the fans cannot be turned up.
    fn tell_not_up(&mut self, title: &str, problem: String) {
        if self.told {
            return;
        }
        self.told = true;
        self.say(format!("telling you: {problem}"));
        self.notice = Some(Notice {
            title: title.to_string(),
            body: format!(
                "{problem}. The tray keeps trying every {} minutes.",
                KEEP_TRYING / 60
            ),
        });
    }

    /// Now and then: do the fans still run as fast as they did?
    fn check_speeds(&mut self) {
        let Some(held) = &self.memory.held else {
            return;
        };
        let set = held.set.clone();
        if self.expect_up(&set).met(&self.speeds) == Some(false) {
            // Seen twice: one reading can be wrong.
            if self.slow {
                self.slow = false;
                self.tries = 0;
                self.again = Some(format!(
                    "the fans run at {}, although {} still says {}",
                    self.speeds_text(),
                    self.name(),
                    setting_words(&set)
                ));
            } else {
                self.slow = true;
            }
            return;
        }
        self.slow = false;
        // Once they have settled: the speeds that belong to this setting.
        if self.correction.is_none()
            && let Some(speeds) = self.settled()
            && let Some(held) = self.memory.held.as_mut()
            && held.rpm.is_empty()
        {
            held.rpm = speeds;
        }
    }

    /// Remembers how fast the fans get in Max mode, once they were seen to
    /// speed up for it. (Two readings in a row: one can be wrong.)
    fn learn_max(&mut self) {
        let [.., before, last] = &self.recent[..] else {
            return;
        };
        let known = &mut self.memory.max_rpm;
        for (known, (a, b)) in known.iter_mut().zip(before.iter().zip(last)) {
            *known = (*known).max(*a.min(b));
        }
    }

    // --- Going back -----------------------------------------------------------

    /// Puts the fans back, and sees to it that they really go.
    fn put_back(&mut self, quiet: bool, now: i64) {
        let Some(restore) = self.memory.restore.clone() else {
            return;
        };
        if quiet {
            // Nothing is written in a quiet profile, which has set the fans
            // to automatic itself. (To be sure of that, automatic is sent
            // once the profile ends; anything else is no longer wanted.)
            self.sent = None;
            if restore.to != Setting::Auto {
                self.say("a quiet profile was chosen: not putting the fans back");
                self.memory.restore = None;
                self.fresh_start();
            }
            return;
        }
        if let Some(sent) = self.sent.clone().filter(|_| self.again.is_none()) {
            self.read_speeds(now);
            let waited = now - sent.at;
            let went = self.went_back(&restore, &sent);
            if went == Went::Back {
                return self.are_back(waited);
            }
            let within = if self.quitting {
                QUIT_AGAIN
            } else {
                DOWN_WITHIN
            };
            if (0..within).contains(&waited) {
                return;
            }
            // Unclear, and no time left: fine unless they are as fast as the
            // tray had them.
            let fast = Expect::AtLeast(restore.from.clone()).met(&self.speeds) == Some(true);
            if self.quitting && went == Went::Unclear && !fast {
                return self.are_back(waited);
            }
            let still = format!("the fans still run at {}", self.speeds_text());
            if self.tries >= TRIES && !self.quitting {
                if went == Went::Unclear {
                    // They may well have been back before that.
                    return self.are_back(waited);
                }
                // (On a hot laptop, automatic may be just as fast.)
                if !self.hot() {
                    self.tell_not_back(&still);
                }
                if (0..KEEP_TRYING).contains(&waited) {
                    return;
                }
            }
            self.again = Some(still);
        } else if self.again.is_none() && waits(restore.next_try, now) {
            return;
        }
        // Look first. "Back to how they were" is only for the tray's own
        // level, and sending it again only while it still shows; a change of
        // yours is believed when seen twice.
        let shown = match self.ask(now) {
            Err(problem) => return self.put_back_failed(problem, now),
            Ok(reading) if reading.hold_off.is_some() => return,
            Ok(reading) => reading.setting,
        };
        if let Some(only_if) = &restore.only_if {
            let Some(app) = &self.app else { return };
            let held = self.memory.last.as_ref().map(|last| &last.set);
            if let Some(shown) = shown
                && !held.is_some_and(|held| app.same(&shown, held))
                && !app.same(&shown, only_if)
                && !app.back(&shown, &restore.to)
                && !self.explained(&shown, true)
                && !self.driver_remembered(&shown, now)
            {
                if self.you_changed_them(shown, &restore.from, now) {
                    self.memory.restore = None;
                    self.memory.last = None;
                    self.fresh_start();
                    return;
                }
                if self.doubt.is_some() {
                    return;
                }
                // It says automatic, but the fans run on: send it.
            }
        }
        let why = self.again.take();
        self.doubt = None;
        // From here on whatever the fans show is the tray's doing, also if it
        // stops halfway.
        if let Some(restore) = self.memory.restore.as_mut() {
            restore.only_if = None;
        }
        if let Err(problem) = self.save_now() {
            self.say(problem);
        }
        self.read_speeds(now);
        self.recent.clear();
        let ran = self.speeds_text();
        let name = self.name();
        let Some(app) = self.app.as_mut() else { return };
        if let Err(problem) = app.set(&restore.to, None) {
            self.sent = None;
            return self.put_back_failed(problem, now);
        }
        self.tries += 1;
        self.say(format!(
            "sent {} to {name} (try {}){}; the fans ran at {ran}",
            setting_words(&restore.to),
            self.tries,
            why.map_or(String::new(), |why| format!(": {why}"))
        ));
        // It must say so too, if it can be compared: a custom command (or
        // asusctl, for plain automatic) answers in words of its own.
        let shown = self.ask(now).ok().and_then(|reading| reading.setting);
        let own_words = |shown: &Setting| {
            matches!(shown, Setting::Saved(_)) && !matches!(restore.to, Setting::Saved(_))
        };
        if let (Some(shown), Some(app)) = (&shown, &self.app)
            && !app.back(shown, &restore.to)
            && !app.same(shown, &restore.to)
            && app.kind() != AppKind::Custom
            && !own_words(shown)
        {
            let shown = setting_words(shown);
            self.sent = None;
            return self.put_back_failed(format!("{name} says {shown} afterwards"), now);
        }
        self.disturbed = None;
        if let Some(restore) = self.memory.restore.as_mut() {
            restore.attempts = 0;
            restore.only_if = shown;
        }
        self.again = None;
        self.sent = Some(Sent {
            setting: restore.to.clone(),
            at: now,
            before: self.speeds.clone(),
            already: false,
        });
    }

    /// The fans are back.
    fn are_back(&mut self, waited: i64) {
        self.say(format!(
            "the fans are back: after {waited} s they run at {}",
            self.speeds_text()
        ));
        self.memory.restore = None;
        self.told_not_back = false;
        self.fresh_start();
    }

    /// Putting back did not work: tried again later.
    fn put_back_failed(&mut self, problem: String, now: i64) {
        let known = self
            .memory
            .restore
            .as_ref()
            .and_then(|restore| restore.problem.as_ref());
        if known != Some(&problem) {
            self.say(format!("putting the fans back failed: {problem}"));
        }
        let name = self.name();
        // A service that is down will be back soon.
        let down = self.silent.is_some() || self.ask(now).is_err();
        self.again = None;
        let said = self.said.clone();
        if let Some(restore) = self.memory.restore.as_mut() {
            if !down {
                // What it shows now is what became of the write; anything
                // else later is your doing.
                restore.only_if = said;
            }
            let notice = restore.failed(problem, now, name);
            if down {
                restore.next_try = now + ASK_AGAIN;
            }
            self.notice = notice.or(self.notice.take());
        }
    }

    /// Tells you once that the fans did not go back, although the app took
    /// it.
    fn tell_not_back(&mut self, still: &str) {
        let name = self.name();
        let Some(restore) = self.memory.restore.as_mut() else {
            return;
        };
        let words = setting_words(&restore.to);
        restore.problem = Some(still.to_string());
        if std::mem::replace(&mut restore.told, true) || self.told_not_back {
            return;
        }
        self.told_not_back = true;
        self.say(format!("telling you: {still}"));
        self.notice = Some(Notice {
            title: "Fans not put back".to_string(),
            body: format!(
                "{name} says {words}, but {still}, as fast as the tray had them. Open {name} and \
                 choose Auto. The tray keeps trying every {} minutes.",
                KEEP_TRYING / 60
            ),
        });
    }

    /// A while after the charger changed or the laptop woke up: did a driver
    /// set the tray's old level again although nothing wants it?
    fn find_old_level(&mut self, now: i64) {
        // Fans that run at that level already when it happens were set so by
        // you: a driver takes a moment.
        if self.old_level_at == Some(now + DRIVER_REMEMBERS)
            && !self.owes()
            && let Some(last) = self.memory.last.clone()
        {
            self.read_speeds(now);
            if self.expect_up(&last.set).met(&self.speeds) == Some(true) {
                self.memory.last = None;
            }
        }
        if self.old_level_at.is_none_or(|at| waits(at, now)) || self.memory.restore.is_some() {
            return;
        }
        self.old_level_at = None;
        let Some(last) = self.memory.last.clone() else {
            return;
        };
        if self.memory.held.is_some() || self.own_kind() != Some(last.app) {
            return;
        }
        let mut shown = match self.ask(now) {
            Ok(reading) => reading.setting,
            Err(_) => {
                self.old_level_at = Some(now + ASK_AGAIN);
                return;
            }
        };
        // (DAMX says automatic also when it could not read the fans.)
        if shown == Some(Setting::Auto)
            && let Ok(second) = self.ask(now)
        {
            shown = second.setting;
        }
        let Some(shown) = shown else { return };
        if self
            .app
            .as_ref()
            .is_some_and(|app| app.same(&shown, &last.set))
        {
            self.say("the fans show the tray's old level again: putting them back");
            let to = plan::back_to(self.settings.after, last.before.as_ref());
            let mut restore = Restore::new(last.app, to, None, now);
            restore.custom = last.custom;
            self.memory.restore = Some(restore);
            self.scope_put_back(Some(&last.set));
        }
    }

    // --- Looking ---------------------------------------------------------------

    /// Asks the app what it is set to.
    fn ask(&mut self, now: i64) -> Result<Reading, String> {
        let Some(app) = self.app.as_mut() else {
            return Err("no fan app".to_string());
        };
        self.asked_at = Some(now);
        match app.read() {
            Ok(reading) => {
                let again = self.silent.take().is_some();
                let new = reading.instance.is_some()
                    && self.instance.is_some()
                    && reading.instance != self.instance;
                if reading.instance.is_some() {
                    self.instance = reading.instance.clone();
                    self.memory.instance = reading.instance.clone();
                }
                self.said = reading.setting.clone();
                self.held_off = reading.hold_off.clone();
                if again || new {
                    self.disturb(Cause::Restart, now);
                }
                Ok(reading)
            }
            Err(problem) => {
                if self.silent.as_ref() != Some(&problem) {
                    self.say(format!("{}: {problem}", self.name()));
                }
                self.silent = Some(problem.clone());
                self.problem = Some(problem.clone());
                self.not_before = now + ASK_AGAIN;
                Err(problem)
            }
        }
    }

    /// Asks the app, and compares what it says with what the tray set.
    fn look(&mut self, now: i64) -> Look {
        let Ok(reading) = self.ask(now) else {
            return Look::NotNow;
        };
        if reading.hold_off.is_some() || !self.may_write() {
            return Look::NotNow;
        }
        let (Some(held), Some(app), Some(shown)) =
            (self.memory.held.as_mut(), &self.app, reading.setting)
        else {
            return Look::Ours; // It cannot say.
        };
        self.problem = None;
        if app.same(&shown, &held.set) {
            held.pending = false;
            self.disturbed = None;
            self.doubt = None;
            return Look::Ours;
        }
        let set = held.set.clone();
        let refused = self.after_refusal.as_ref();
        let pending = held.pending && refused.is_none_or(|then| app.same(&shown, then));
        if pending || self.explained(&shown, false) {
            let words = format!("{} says {}", self.name(), setting_words(&shown));
            self.say(format!(
                "{words}, which is not your doing: setting them again"
            ));
            self.doubt = None;
            if self.again.is_none() {
                self.again = Some(format!("{words} instead"));
            }
            return Look::Ours;
        }
        let held_at = match self.expect_up(&set) {
            Expect::AtLeast(speeds) | Expect::Near(speeds) => speeds,
            _ => Vec::new(),
        };
        if self.you_changed_them(shown, &held_at, now) {
            self.memory.hands_off = true;
            self.fresh_start();
            return Look::Yours;
        }
        if self.doubt.is_none() {
            return Look::Ours; // It says so, but the fans run on.
        }
        Look::Unsure
    }

    /// The app shows something that neither the tray nor anything it knows
    /// of has set. True once that is sure to be your change: when a second
    /// reading says the same. "Automatic" alone does not count while the
    /// fans still run at the tray's speed (`held_at`): DAMX says that too
    /// when it cannot read the fans. If that goes on, they are set again.
    fn you_changed_them(&mut self, shown: Setting, held_at: &[u32], now: i64) -> bool {
        let words = format!("{} says {}", self.name(), setting_words(&shown));
        let app = self.app.as_ref();
        let since = match &self.doubt {
            Some((doubt, since)) if app.is_some_and(|app| app.same(&shown, doubt)) => *since,
            _ => {
                self.say(format!("{words}, which the tray did not set: asking again"));
                self.doubt = Some((shown, now));
                return false;
            }
        };
        self.read_speeds(now);
        let speeds: Vec<u32> = self.speeds.iter().copied().flatten().collect();
        let run_on = speeds.len() == held_at.len() && still_at(held_at, &speeds).1 == 0;
        if shown == Setting::Auto && run_on && !speeds.is_empty() {
            if !(0..DOWN_WITHIN).contains(&(now - since)) {
                self.doubt = None;
                self.again = Some(format!("{words}, but the fans run on"));
            }
            return false;
        }
        self.say(format!(
            "{words}: you changed the fans, so they stay like that"
        ));
        true
    }

    /// True if something else than you can have made the app show `shown`.
    fn explained(&self, shown: &Setting, going_back: bool) -> bool {
        match self.disturbed {
            None => false,
            // The driver sets automatic itself, for a quiet profile that was
            // passed through.
            Some(Cause::Profile) => *shown == Setting::Auto,
            // Some drivers set an earlier level again.
            Some(Cause::Charger) => true,
            // After a reboot the fans are as the laptop starts them: right
            // to turn up again, but not to put "back".
            Some(Cause::Start | Cause::Sleep | Cause::Restart) => !going_back,
        }
    }

    /// True if `shown` is the tray's own old level, set again by a driver
    /// after the charger changed or the laptop woke up a moment ago: not
    /// your doing, and not how the fans were.
    fn driver_remembered(&self, shown: &Setting, now: i64) -> bool {
        !due(self.disturbed_at, DISTURBED_FOR, now)
            && matches!((&self.app, &self.memory.last), (Some(app), Some(last))
                if app.same(shown, &last.set))
    }

    /// Reads the real speeds.
    fn read_speeds(&mut self, now: i64) {
        self.speeds = rpm::read_rpm(&self.places.hwmon, &self.sensors);
        self.speeds_at = Some(now);
        match self.speeds.iter().copied().collect::<Option<Vec<u32>>>() {
            Some(speeds) if !speeds.is_empty() => self.recent.push(speeds),
            _ => self.recent.clear(),
        }
        if self.recent.len() > 3 {
            self.recent.remove(0);
        }
    }

    /// The speeds, once every fan has settled.
    fn settled(&self) -> Option<Vec<u32>> {
        let last = self.recent.last()?;
        let fan = |fan: usize| {
            self.recent
                .iter()
                .map(|speeds| speeds[fan])
                .collect::<Vec<_>>()
        };
        (0..last.len())
            .all(|n| rpm::settled(&fan(n)))
            .then(|| last.clone())
    }

    /// True if the laptop is so hot that automatic may be as fast as the
    /// tray's setting.
    fn hot(&self) -> bool {
        rpm::hottest(&self.places.hwmon, &self.sensors).is_some_and(|degrees| degrees >= HOT)
    }

    /// The speeds in words: "6,100 and 5,900 RPM".
    fn speeds_text(&self) -> String {
        if self.speeds.is_empty() {
            return "a speed that cannot be read here".to_string();
        }
        let speed = |rpm: &Option<u32>| rpm.map_or("?".to_string(), rpm::commas);
        let speeds: Vec<String> = self.speeds.iter().map(speed).collect();
        format!("{} RPM", speeds.join(" and "))
    }

    /// The settings window is open: keeps what it shows fresh.
    fn refresh(&mut self, now: i64) {
        if self.speeds_at != Some(now) {
            self.read_speeds(now);
        }
        if due(self.asked_at, READ_EVERY_OPEN, now) {
            let _ = self.ask(now);
        }
    }

    /// The table, if it was measured with the sensors found now.
    fn fitting_table(&self) -> Option<&Table> {
        self.table.as_ref().filter(|_| self.table_fits())
    }

    /// The speeds `setting` should give while the tray holds the fans.
    fn expect_up(&self, setting: &Setting) -> Expect {
        let seen = match (setting, &self.memory.held) {
            (Setting::Max, _) => &self.memory.max_rpm[..],
            (_, Some(held)) => &held.rpm[..],
            (_, None) => &[],
        };
        Expect::up(setting, seen, self.fitting_table())
    }

    /// Did the fans go back after `sent`?
    fn went_back(&self, restore: &Restore, sent: &Sent) -> Went {
        let Some(speeds) = self.speeds.iter().copied().collect::<Option<Vec<u32>>>() else {
            return Went::Back; // They cannot be read.
        };
        let table = self.fitting_table();
        match &restore.to {
            // Only the app knows what its own settings give.
            _ if speeds.is_empty() => return Went::Back,
            Setting::Saved(_) => return Went::Back,
            // (Level 0 is automatic for that fan: no speed of its own.)
            Setting::Levels(levels) if levels.contains(&0) => {}
            Setting::Max | Setting::Levels(_) if table.is_some() => {
                let expect = Expect::up(&restore.to, &[], table);
                let there = expect.met(&self.speeds) != Some(false);
                return if there { Went::Back } else { Went::Not };
            }
            _ => {}
        }
        // Automatic has no speed of its own to compare with: something must
        // have moved, and each fan must have left the tray's speed. Twice in
        // a row: on their way up they pass others.
        let before: Vec<u32> = sent.before.iter().copied().flatten().collect();
        let moved = |speeds: &Vec<u32>| still_at(&before, speeds).1 > 0;
        let left = |speeds: &Vec<u32>| still_at(&restore.from, speeds).0 == 0;
        let mut last = self.recent.iter().rev().take(2);
        if self.recent.len() >= 2 && last.all(|speeds| moved(speeds) && left(speeds)) {
            return Went::Back;
        }
        let another = match (&restore.to, self.memory.last.as_ref().map(|last| &last.set)) {
            (Setting::Auto, _) => true,
            (Setting::Levels(to), Some(Setting::Max)) => to.iter().any(|to| *to <= 80),
            (Setting::Levels(to), Some(Setting::Levels(held))) => to
                .iter()
                .zip(held)
                .any(|(to, held)| to.abs_diff(*held) >= 20),
            _ => false,
        };
        // All of them were at the tray's speed, and are: then it is sure.
        let all = |speeds: &[u32]| {
            speeds.len() == restore.from.len() && still_at(&restore.from, speeds).1 == 0
        };
        if another && all(&before) && all(&speeds) {
            Went::Not
        } else {
            Went::Unclear
        }
    }

    // --- The fan app -------------------------------------------------------------

    /// Finds the fan app if there is none yet, its fan sensors and its
    /// table. Looks again now and then; sooner while it is needed.
    fn ensure_app(&mut self, now: i64, needed: bool) {
        let every = if needed { ASK_AGAIN } else { LOOK_AGAIN };
        if self.app.is_some() || !due(self.looked_at, every, now) {
            return;
        }
        self.looked_at = Some(now);
        let (app, found) = (self.open)(self.settings.app, &self.places.setup);
        // (The logged-out runner starts anew every minute: only a problem is
        // worth a line in the journal each time.)
        if found != self.found && (self.runs == Runs::Tray || app.is_none()) {
            for line in &found.lines {
                self.log.push(format!("fan app: {line}"));
            }
        }
        self.found = found;
        if let Some(app) = app {
            self.sensors = rpm::find_sensors(&self.places.hwmon);
            self.table = self
                .places
                .table_file
                .as_deref()
                .and_then(rpm::load_table)
                .filter(|table| table.app == app.kind().key());
            self.app = Some(app);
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

    /// A hold or a put-back of another fan app than `own` (you switched
    /// apps, or auto-detect found another), or of other custom commands
    /// than the ones in use (you changed them), is moved to
    /// `memory.others`, to be done by its own app or commands, never by
    /// these. (`None`: auto-detect, none found yet; whatever it finds, it
    /// never picks custom commands, so theirs are someone else's already.)
    fn adopt_others(&mut self, own: Option<AppKind>, now: i64) {
        let current = self.places.setup.custom.clone();
        let foreign = |app: AppKind, custom: &Option<CustomCommands>| match own {
            Some(kind) => {
                app != kind
                    || (app == AppKind::Custom
                        && custom.as_ref().is_some_and(|old| *old != current))
            }
            None => app == AppKind::Custom,
        };
        if self
            .memory
            .held
            .as_ref()
            .is_some_and(|held| foreign(held.app, &held.custom))
        {
            self.end_hold("the fans were turned up with another app", false, now);
        }
        let memory = &mut self.memory;
        if let Some(restore) = memory
            .restore
            .take_if(|restore| foreign(restore.app, &restore.custom))
        {
            memory.others.push(restore);
        }
        memory.last.take_if(|last| foreign(last.app, &last.custom));
        // You switched back to an app that still owes a put-back: it is this
        // worker's own again, so that turning the fans up knows of it.
        if self.app.is_some() && memory.held.is_none() && memory.restore.is_none() {
            let its_own = |restore: &Restore| !foreign(restore.app, &restore.custom);
            if let Some(index) = memory.others.iter().position(its_own) {
                memory.restore = Some(memory.others.remove(index));
            }
        }
    }

    /// Tries the put-backs of other fan apps (or other custom commands)
    /// that are due, each with its own app.
    fn retry_others(&mut self, now: i64) {
        let mut index = 0;
        while let Some(restore) = self.memory.others.get(index).cloned() {
            if waits(restore.next_try, now) {
                index += 1;
                continue;
            }
            let name = restore.app.name();
            match self.put_back_other(index, &restore) {
                Ok(words) => {
                    self.say(words);
                    self.memory.others.remove(index);
                }
                Err(problem) => {
                    self.say(format!(
                        "putting the fans back with {name} failed: {problem}"
                    ));
                    let notice = self.memory.others[index].failed(problem, now, name);
                    self.notice = notice.or(self.notice.take());
                    index += 1;
                }
            }
        }
    }

    /// Does the put-back `restore`, which is `memory.others[index]`, with its
    /// own app. Returns what came of it, for the debug log.
    fn put_back_other(&mut self, index: usize, restore: &Restore) -> Result<String, String> {
        let name = restore.app.name();
        let mut setup = self.places.setup.clone();
        if let Some(custom) = &restore.custom {
            setup.custom = custom.clone();
        }
        let (Some(mut app), _) = (self.open)(restore.app, &setup) else {
            return Err(format!("{name} is not available"));
        };
        if !may_put_back(&mut *app, restore)? {
            return Ok(format!(
                "you changed the fans in {name} meanwhile: not putting them back"
            ));
        }
        // As in `put_back`: from here on whatever the fans show is the tray's
        // doing, also if it stops halfway (an app may set one fan after the
        // other). After a failure, that is what it shows now.
        self.memory.others[index].only_if = None;
        let _ = self.save_now();
        if let Err(problem) = app.set(&restore.to, None) {
            // (Automatic can also mean that it could not be read.)
            let shown = app.read().ok().and_then(|now| now.setting);
            self.memory.others[index].only_if = shown.filter(|shown| *shown != Setting::Auto);
            return Err(problem);
        }
        Ok(format!(
            "fans put back with {name}: {}",
            setting_words(&restore.to)
        ))
    }

    /// The level to set for a goal, and the RPM for an app that takes RPM
    /// itself. `None` for a speed in RPM without a measured table.
    fn target_for(&self, goal: Goal) -> Option<(Setting, Option<u32>)> {
        let app = self.app.as_ref()?;
        let fans = app.fan_count().max(1);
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
                let levels = self.fitting_table()?.levels_for(rpm);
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

    /// True while the waiting put-back is for somewhere the app does not
    /// show now: another asusctl profile.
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
    fn may_write(&mut self) -> bool {
        let (Some(app), Some(held)) = (self.app.as_ref(), self.memory.held.as_ref()) else {
            return true;
        };
        let covered = app.covers(scope_of(held));
        if !covered && !self.elsewhere {
            self.say(format!(
                "{} is not where the tray holds the fans (another profile, or a new \
                 channel): not writing until it is back",
                self.name()
            ));
        }
        self.elsewhere = !covered;
        covered
    }

    /// A put-back to automatic covers just what the tray held (its
    /// condition, or the hold that ended, says what): that asusctl
    /// profile, those CoolerControl channels (FanApp::auto_for).
    /// `scope`: what the app showed where the tray changed the fans.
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

    // --- Steering to a speed in RPM --------------------------------------------

    /// Starts steering towards a target in RPM (when the sensors found now
    /// are the ones the table was measured with, one per fan of the app).
    fn start_correction(&mut self) {
        self.correction = None;
        let (Some(held), Some(app), Some(table)) =
            (&self.memory.held, &self.app, self.fitting_table())
        else {
            return;
        };
        let (Goal::Rpm(rpm), Some((Setting::Levels(levels), _))) = (held.goal, self.held_target())
        else {
            return;
        };
        if app.takes_rpm() || levels.len() != self.sensors.len() {
            return;
        }
        let correction = Correction::new(table.reachable(rpm), levels, app.top_level());
        self.correction = Some((rpm, correction));
    }

    /// One step of steering towards the target speed.
    fn steer(&mut self, now: i64) {
        let Some((target, before)) = self.correction.take() else {
            return;
        };
        let Some(table) = self.table.as_ref() else {
            return;
        };
        let mut correction = before.clone();
        let step = correction.observe(table, &self.speeds);
        if step != Steer::Wait && (self.look(now) != Look::Ours || self.again.is_some()) {
            // Did you change them, or something else? Then this is not to be
            // corrected.
            self.correction = (!self.memory.hands_off).then_some((target, before));
            return;
        }
        let speeds = self.speeds_text();
        match step {
            Steer::Wait => self.correction = Some((target, correction)),
            Steer::Set(levels) => {
                let setting = Setting::Levels(levels);
                // As in `send_up`: until it is confirmed, whatever the fans
                // show is the tray's doing.
                if let Some(held) = self.memory.held.as_mut() {
                    held.pending = true;
                }
                let _ = self.save_now();
                let Some(app) = self.app.as_mut() else { return };
                if let Err(problem) = app.set(&setting, Some(target)) {
                    self.refused(&setting, problem, now);
                    self.problem = None; // They are up, at the level before.
                    return;
                }
                self.say(format!(
                    "the fans run at {speeds}, wanted {} RPM: corrected to {}",
                    rpm::commas(target),
                    setting_words(&setting)
                ));
                self.correction = Some((target, correction));
                self.confirm(&setting, now);
            }
            Steer::Done { reached, levels } => {
                let words = if reached {
                    "reached"
                } else {
                    "as close as it gets to"
                };
                self.say(format!(
                    "{speeds}: {words} {} RPM with {}",
                    rpm::commas(target),
                    setting_words(&Setting::Levels(levels.clone()))
                ));
                if let (Some(speeds), Some(held)) = (self.settled(), self.memory.held.as_mut()) {
                    held.rpm = speeds;
                }
                let Some(table) = self.table.as_mut().filter(|_| reached) else {
                    return;
                };
                if table.learned.insert(target, levels.clone()) != Some(levels)
                    && let Some(path) = &self.places.table_file
                    && let Err(error) = rpm::save_table(table, path)
                {
                    let path = path.display().to_string();
                    self.say(format!("cannot save {path}: {error}"));
                }
            }
        }
    }

    // --- What you see ------------------------------------------------------------

    /// The real speeds, rounded: they wobble all the time.
    fn shown_speeds(&self) -> Vec<u32> {
        let round = |rpm: u32| (rpm + 25) / 50 * 50;
        let speeds: Option<Vec<u32>> = self.speeds.iter().map(|rpm| rpm.map(round)).collect();
        speeds.unwrap_or_default()
    }

    /// What the tooltip says now.
    fn line_now(&self, want: Option<&Want>) -> FanLine {
        let failing = |restore: &Restore| restore.problem.clone();
        if let Some(problem) = self.memory.restore.as_ref().and_then(failing) {
            return FanLine::PutBackFailing(problem);
        }
        if self.app.is_none() && self.owes() {
            return match self.memory.restore {
                // Not a quiet tooltip while fans wait to be put back.
                Some(_) => FanLine::PutBackFailing(self.no_app_words()),
                None => FanLine::NoApp(self.no_app_words()),
            };
        }
        let Some(want) = want else {
            // (Another app's put-back does not hide what this one does.)
            let other = self.memory.others.iter().find_map(failing);
            return other.map_or(FanLine::Nothing, FanLine::PutBackFailing);
        };
        if self.memory.hands_off {
            return FanLine::Yours;
        }
        if self.battery == Some(true) {
            return FanLine::OnBattery;
        }
        if self.app.is_none() {
            return FanLine::NoApp(self.no_app_words());
        }
        if let Some(why) = self.quiet() {
            return FanLine::HeldOff(why);
        }
        if let Some(problem) = &self.problem {
            return FanLine::NoApp(problem.clone());
        }
        let Some(held) = &self.memory.held else {
            return if self.target_for(want.goal).is_none() {
                FanLine::NotMeasured
            } else {
                FanLine::Nothing
            };
        };
        let app = self.name().to_string();
        let rpm = self.shown_speeds();
        if self.told && self.tries >= TRIES {
            return FanLine::NotFollowing {
                goal: held.goal,
                app,
                rpm,
            };
        }
        FanLine::Up {
            goal: held.goal,
            app,
            until: want.until,
            rpm,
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
        } else if self.app.as_ref().is_some_and(|app| app.takes_rpm()) {
            Some(
                "your custom command takes a speed in RPM itself, so there is nothing to measure"
                    .to_string(),
            )
        } else if self.memory.held.is_some() {
            Some("the tray has the fans up: pause folding first".to_string())
        } else if self.owes() {
            Some("the tray still has to put the fans back; measure once they are back".to_string())
        } else if self.sensors.is_empty() {
            Some("no fan speed sensors were found on this computer".to_string())
        } else if on_battery {
            Some("the laptop runs on battery: plug in the charger first".to_string())
        } else {
            None
        }
    }

    /// What the settings window shows. (What the fans do now only while it
    /// is open: see `truth`.)
    pub fn view(&self) -> FanView {
        let takes_rpm = self.app.as_ref().is_some_and(|app| app.takes_rpm());
        FanView {
            app: self.found.kind.map(|kind| kind.name().to_string()),
            found: self.found.lines.clone(),
            now: Vec::new(),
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

    /// For the settings window: what the tray wants, what the app says and
    /// what the fans really do.
    fn truth(&self, want: Option<&Want>) -> Vec<String> {
        let wants = match want {
            _ if self.memory.restore.is_some() => {
                let to = self
                    .memory
                    .restore
                    .as_ref()
                    .map(|restore| setting_words(&restore.to));
                format!("the fans go back to {}", to.unwrap_or_default())
            }
            None => {
                "nothing: the client does not fold, or no setting turns the fans up".to_string()
            }
            Some(_) if self.memory.hands_off => {
                "nothing: you changed the fans while folding".to_string()
            }
            Some(_) if self.battery == Some(true) => "nothing on battery".to_string(),
            Some(_) if self.quiet().is_some() => "nothing in a quiet profile".to_string(),
            Some(want) => format!("{} ({})", want.goal.words(), want_words(want)),
        };
        let says = match (&self.silent, &self.said) {
            (Some(problem), _) => format!("nothing ({problem})"),
            (None, Some(said)) => setting_words(said),
            (None, None) => "nothing yet".to_string(),
        };
        let speeds: Vec<String> = self
            .sensors
            .iter()
            .zip(self.shown_speeds())
            .map(|(sensor, rpm)| format!("{} {} RPM", sensor.label, rpm::commas(rpm)))
            .collect();
        vec![
            format!("The tray wants: {wants}"),
            format!("{} says: {says}", self.name()),
            if speeds.is_empty() {
                "The real speed cannot be read on this computer".to_string()
            } else {
                format!("Real speed: {}", speeds.join(", "))
            },
        ]
    }

    /// A report if anything changed (or there is news).
    fn report(&mut self, want: Option<&Want>) -> Option<FanReport> {
        let mut view = self.view();
        if self.watched && self.app.is_some() {
            view.now = self.truth(want);
        }
        let shown = Some((view.clone(), self.line.clone()));
        if shown == self.last_report
            && self.log.is_empty()
            && self.notice.is_none()
            && !self.ask_measure
        {
            return None;
        }
        self.last_report = shown;
        Some(FanReport {
            view,
            line: self.line.clone(),
            notice: self.notice.take(),
            ask_measure: std::mem::take(&mut self.ask_measure),
            log: std::mem::take(&mut self.log),
        })
    }

    /// Writes the memory file when it changed. In the tray the time of the
    /// last check alone is not worth a write (and a sync to disk) every 2
    /// seconds; the logged-out runner starts anew each minute and needs it.
    fn save(&mut self) {
        let mut without_the_time = self.memory.clone();
        without_the_time.last_check = self.saved.last_check;
        if self.runs == Runs::LoggedOut || without_the_time != self.saved {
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

    // --- Quitting ------------------------------------------------------------------

    /// Puts the fans back now (the tray quits, the app changes, or measuring
    /// ended), as the checks would, only sooner: for at most QUIT_WITHIN
    /// seconds. Whatever is not done stays remembered for the next start (or
    /// the logged-out runner).
    fn put_back_now(&mut self, now: i64) {
        let quiet = self.quiet().is_some();
        self.end_hold("the tray lets go of the fans", quiet, now);
        // On disk before trying: if the tray is gone before it is done, the
        // next start (or the runner) finishes it.
        self.save();
        self.looked_at = None;
        self.ensure_app(now, true);
        self.adopt_others(self.own_kind(), now);
        self.quitting = true;
        let started = Instant::now();
        for second in 0..=QUIT_WITHIN {
            if let Some(restore) = self.memory.restore.as_mut() {
                restore.next_try = restore.next_try.min(now + second);
            }
            self.put_back(quiet, now + second);
            if quiet
                || self.memory.restore.is_none()
                || started.elapsed() >= Duration::from_secs(QUIT_WITHIN as u64)
            {
                break;
            }
            thread::sleep(self.places.second);
        }
        self.quitting = false;
        if self.memory.restore.is_some() {
            self.say("the fans are not back yet: kept for later");
        }
        self.save();
    }

    /// The tray quits: put the fans back (only if the tray acts on them;
    /// while the logged-out runner does, it goes on doing so).
    pub fn quit(&mut self, now: i64) -> Vec<String> {
        if !self.input.active {
            self.say("quitting: the logged-out runner acts on the fans, not the tray");
        } else if self.owes() {
            self.say("quitting: putting the fans back first");
            self.put_back_now(now);
            // The next start counts anew, and tells you if it still fails.
            if let Some(restore) = self.memory.restore.as_mut() {
                *restore = Restore {
                    attempts: 0,
                    next_try: now,
                    told: false,
                    ..restore.clone()
                };
                self.save();
            }
        } else {
            self.say("quitting: nothing to put back");
            let _ = self.save_now();
        }
        std::mem::take(&mut self.log)
    }

    // --- Measuring ------------------------------------------------------------------

    /// "Measure now": measures the fan speeds, reporting progress on
    /// `events`, and puts the fans back afterwards. Messages that arrive
    /// meanwhile are kept in `later` (a Quit ends measuring at once).
    ///
    /// Not while the tray has the fans up: it could then owe two put-backs
    /// at once, its own and measuring's, but remembers one.
    ///
    /// Before the first test level, a put-back is saved in fan-state.json
    /// (`memory.restore`, with no condition: the fans may show any test
    /// level), so a crash while measuring still ends with the fans back, at
    /// the next start or by the logged-out runner. It stays until the fans
    /// are back, like any other put-back.
    pub fn measure(
        &mut self,
        now: i64,
        control: &Receiver<ToFans>,
        events: &Sender<Event>,
        later: &mut VecDeque<ToFans>,
    ) {
        self.ensure_app(now, true);
        // A sensor may have come or gone since the app was found.
        self.sensors = rpm::find_sensors(&self.places.hwmon);
        let refuse = |worker: &mut Worker, problem: String| {
            worker.notice = Some(Notice {
                title: "Fan speeds not measured".to_string(),
                body: problem,
            });
            worker.send_report(events);
        };
        if let Some(problem) = self.measure_problem(power::fans_on_battery(&self.places.power)) {
            return refuse(self, problem);
        }
        // What to put back afterwards. If the app cannot be read, or does
        // not say how the fans are set, nothing is changed: the fans could
        // not be put back as they were. (Custom commands without a read
        // command never can say: they put back with their own command.)
        // Nor in a profile that keeps the fans quiet (DAMX's Quiet).
        let reading = match self.ask(now) {
            Ok(reading) => reading,
            Err(problem) => {
                return refuse(self, format!("{problem}; the fans were not changed"));
            }
        };
        if let Some(why) = reading.hold_off {
            return refuse(
                self,
                format!("{why}: choose another profile first; the fans were not changed"),
            );
        }
        let name = self.name();
        let Some(mut app) = self.app.take() else {
            return;
        };
        let kind = app.kind();
        if reading.setting.is_none() && app.shows_setting() {
            self.app = Some(app);
            return refuse(
                self,
                format!(
                    "{name} did not say how the fans are set now, so they could not be put back \
                     afterwards; the fans were not changed"
                ),
            );
        }
        let back = reading.setting.clone().unwrap_or(Setting::Auto);
        let mut record = Restore::new(kind, back.clone(), None, now);
        record.custom = (kind == AppKind::Custom).then(|| self.places.setup.custom.clone());
        self.memory.restore = Some(record);
        if let Err(problem) = self.save_now() {
            self.memory.restore = None;
            self.app = Some(app);
            return refuse(self, format!("{problem}; the fans were not changed"));
        }
        self.measuring = Some("Measuring fan speeds…".to_string());
        let result = {
            let mut probe = WorkerProbe {
                app: &mut *app,
                hwmon: &self.places.hwmon,
                power: &self.places.power,
                sensors: &self.sensors,
                control,
                events,
                later,
                second: self.places.second,
                view: self.view(),
                progress_text: "Measuring fan speeds…".to_string(),
            };
            let before = reading.setting.as_ref();
            probe.log(format!(
                "measuring: before, {name} says {}; that goes back afterwards",
                before.map_or("nothing".to_string(), setting_words)
            ));
            let measuring = Measuring {
                app: kind.key(),
                sensors: &self.sensors,
                app_fans: probe.app.fan_count().max(1),
                top_level: probe.app.top_level(),
                has_max_mode: kind == AppKind::Damx,
                now,
            };
            measure::measure(&mut probe, &measuring)
        };
        self.app = Some(app);
        self.measuring = None;
        self.say(match &result {
            Ok(table) => format!("measuring: done: {}", table.summary().join("; ")),
            Err(Stopped::Cancelled) => "measuring: stopped before the end".to_string(),
            Err(Stopped::Failed(problem)) => format!("measuring: failed: {problem}"),
        });
        // Put the fans back, and see to it that they go: they leave the
        // speed of the last step.
        let ended = now.max(self::now());
        self.profile.look();
        self.read_speeds(ended);
        let speeds: Option<Vec<u32>> = self.speeds.iter().copied().collect();
        if let Some(restore) = self.memory.restore.as_mut() {
            restore.from = speeds.unwrap_or_default();
        }
        // (Chosen meanwhile, Quiet keeps the fans from going back now.)
        let _ = self.ask(ended);
        self.put_back_now(ended);
        let waiting = self
            .memory
            .restore
            .as_ref()
            .map(|restore| restore.problem.clone());
        let back_words = match &waiting {
            None if self.quiet().is_some() => "The quiet profile has the fans now.",
            None => "The fans are back to how they were.",
            Some(_) => "The tray checks the fans again and puts them back as soon as it can.",
        };
        let notice = match (result, waiting) {
            (_, Some(Some(problem))) => {
                if let Some(restore) = self.memory.restore.as_mut() {
                    restore.told = true; // This notice says so.
                }
                Notice {
                    title: "Fans not put back after measuring".to_string(),
                    body: format!(
                        "{problem}. The tray keeps trying to put them back; you can also open \
                         {name} and choose Auto."
                    ),
                }
            }
            (Ok(table), _) => {
                let summary = table.summary().join("; ");
                if let Some(path) = &self.places.table_file
                    && let Err(error) = rpm::save_table(&table, path)
                {
                    let path = path.display().to_string();
                    self.say(format!("cannot save {path}: {error}"));
                }
                self.table = Some(table);
                self.told = false;
                Notice {
                    title: "Fan speeds measured".to_string(),
                    body: format!("{summary}. You can now choose a speed in RPM."),
                }
            }
            (Err(Stopped::Cancelled), _) => Notice {
                title: "Measuring stopped".to_string(),
                body: back_words.to_string(),
            },
            (Err(Stopped::Failed(problem)), _) => Notice {
                title: "Fan speeds not measured".to_string(),
                body: format!("{problem}. {back_words}"),
            },
        };
        self.notice = Some(notice);
        // The minutes spent measuring were no sleep: the next check is not
        // taken for a wake.
        self.memory.last_check = None;
        self.save();
        self.asked_to_measure = false;
        self.send_report(events);
    }

    /// Reports now, not at the next check: what is shown stays as it is.
    fn send_report(&mut self, events: &Sender<Event>) {
        let _ = events.send(Event::Fans(FanReport {
            view: self.view(),
            line: self.line.clone(),
            notice: self.notice.take(),
            ask_measure: false,
            log: std::mem::take(&mut self.log),
        }));
    }
}

/// Measuring's view of the world, through the fan thread.
struct WorkerProbe<'a> {
    app: &'a mut dyn FanApp,
    hwmon: &'a std::path::Path,
    power: &'a std::path::Path,
    sensors: &'a [Sensor],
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
        self.app.set(setting, None)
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

/// The fan thread's loop: checks every CHECK_EVERY seconds, and at once when
/// a message came, until told to quit (or the main loop is gone).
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
            Ok(ToFans::Settings(settings)) => worker.use_settings(settings, now),
            Ok(ToFans::Watched(watched)) => worker.set_watched(watched),
            Ok(ToFans::LogStarted) => worker.log_started(),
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
        if later.is_empty() {
            next_check = Instant::now() + Duration::from_secs(CHECK_EVERY as u64);
            if let Some(report) = worker.check(clock()) {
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
        /// The fake fan sensors, which follow each set at once (500 RPM
        /// plus 50 per percent, Max 6,100 and 5,900): no thread to lag
        /// behind. How slow and stubborn fans are handled: sim.rs.
        hwmon: PathBuf,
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
                hwmon: PathBuf::new(),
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
            let rpm = match &self.setting {
                Setting::Levels(levels) => levels
                    .iter()
                    .map(|level| match level {
                        0..5 => 0,
                        level => 500 + 50 * u32::from(*level),
                    })
                    .collect(),
                Setting::Max => vec![6100, 5900],
                _ => vec![2000, 1900],
            };
            for (fan, rpm) in rpm.into_iter().enumerate() {
                set_rpm(&self.hwmon, 0, fan as u32 + 1, rpm);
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
        fn fan_count(&self) -> usize {
            2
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
            let state = Arc::new(Mutex::new(Fake {
                hwmon: dir.path().join("hwmon"),
                ..Fake::default()
            }));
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
                profile: dir.join("platform_profile"),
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
        // Unplugged: back at once; plugged in: up again at once.
        crate::fans::power::tests::plug(&rig.dir.path().join("power"), false);
        rig.run_for(2);
        assert_eq!(rig.setting(), Setting::Auto);
        assert_eq!(rig.line(), FanLine::OnBattery);
        crate::fans::power::tests::plug(&rig.dir.path().join("power"), true);
        rig.run_for(2);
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
        rig.state.lock().unwrap().fail_sets = 100;
        rig.worker.quit(rig.now);
        assert_eq!(rig.setting(), Setting::Max);
        let saved = plan::load(&rig.dir.path().join("state").join(plan::MEMORY_FILE));
        assert!(saved.restore.is_some(), "kept for the next start");

        // The next start (or the logged-out runner) puts them back.
        rig.state.lock().unwrap().fail_sets = 0;
        rig.worker = Rig::worker(&rig.dir, Some(Goal::Max));
        rig.now += 3600;
        rig.run_for(8);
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
        rig.state.lock().unwrap().setting = Setting::Levels(vec![25, 25]);
        let notices = measure_notices(&mut rig, |_| {});
        assert_eq!(rig.setting(), Setting::Levels(vec![25, 25]), "put back");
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
            profile: dir.path().join("platform_profile"),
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
        run(&mut worker, Doing::Paused, BACK_AFTER + 4);
        assert_eq!(fans(&daemon), "100,100", "still failing");
        run(&mut worker, Doing::Paused, 2 * REFUSED_AGAIN + 2);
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
        rig.worker.settings.after = AfterFolding::Auto;
        rig.doing(Doing::Folding);
        rig.run_for(60);
        rig.state.lock().unwrap().hold_off = Some(QUIET.to_string());
        rig.doing(Doing::Paused);
        rig.run_for(BACK_AFTER + 2);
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
        // (set once).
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
        rig.state.lock().unwrap().fail_reads = 100;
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
    fn a_raise_that_changes_one_fan_and_fails_is_tried_again() {
        // NBFC sets one fan at a time: the first takes 70%, the second
        // fails. Not left half changed, and not taken as your change.
        let mut rig = Rig::new(Some(Goal::Percent(70)));
        rig.state.lock().unwrap().setting = Setting::Levels(vec![30, 30]);
        rig.state.lock().unwrap().half_sets = 1;
        rig.run_for(30);
        rig.doing(Doing::Folding);
        rig.run_for(2);
        assert_eq!(rig.setting(), Setting::Levels(vec![70, 30]), "half done");
        rig.run_for(REFUSED_AGAIN + 2);
        assert_eq!(rig.setting(), Setting::Levels(vec![70, 70]));
        assert!(!rig.worker.memory.hands_off);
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
        rig.run_for(BACK_AFTER + 2);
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
    fn another_app_s_half_done_put_back_is_finished() {
        // NBFC sets one fan after the other, and fails after the first one.
        for yours in [false, true] {
            let mut rig = Rig::new(Some(Goal::Max));
            let (tray, before) = (Setting::Levels(vec![70, 70]), Setting::Levels(vec![30, 30]));
            let other = Arc::new(Mutex::new(Fake {
                setting: tray.clone(),
                hwmon: rig.dir.path().join("hwmon"),
                half_sets: 1,
                memory_file: Some(memory_file(&rig)),
                ..Fake::default()
            }));
            OTHER.with(|next| *next.borrow_mut() = Some(other.clone()));
            let mut memory = Memory::default();
            let restore = Restore::new(AppKind::Nbfc, before.clone(), Some(tray), T);
            memory.others.push(restore);
            plan::save(&memory, &memory_file(&rig)).unwrap();
            rig.worker = Rig::worker(&rig.dir, Some(Goal::Max));
            rig.run_for(2);
            let half = Setting::Levels(vec![30, 70]);
            assert_eq!(other.lock().unwrap().setting, half);
            // After a crash just then, they are not taken for yours either.
            let disk = other.lock().unwrap().disk.clone();
            assert_eq!(disk[0].others[0].only_if, None, "in progress");
            // Unless you set them now.
            let mut expected = before;
            if yours {
                expected = Setting::Levels(vec![50, 50]);
                other.lock().unwrap().setting = expected.clone();
            }
            rig.run_for(30);
            assert_eq!(other.lock().unwrap().setting, expected);
            assert!(rig.worker.memory.others.is_empty());
        }
    }

    /// The fan app you choose in the settings window.
    fn choose_app(rig: &mut Rig, app: AppKind) {
        let settings = FanSettings {
            general: Some(Goal::Max),
            app,
            ..FanSettings::default()
        };
        rig.worker.use_settings(settings, rig.now);
    }

    /// Max while folding with DAMX, which then refuses to put the fans back
    /// when you choose NBFC.
    fn damx_left_with_the_fans_up() -> Rig {
        let mut rig = Rig::new(Some(Goal::Max));
        rig.run_for(30);
        rig.doing(Doing::Folding);
        rig.run_for(30);
        assert_eq!(rig.setting(), Setting::Max);
        let other = Fake {
            hwmon: rig.dir.path().join("hwmon"),
            ..Fake::default()
        };
        OTHER.with(|next| *next.borrow_mut() = Some(Arc::new(Mutex::new(other))));
        rig.state.lock().unwrap().fail_sets = 1000;
        choose_app(&mut rig, AppKind::Nbfc);
        rig.run_for(10);
        assert_eq!(rig.worker.memory.others.len(), 1);
        rig
    }

    #[test]
    fn a_moment_without_readings_does_not_lose_another_app_s_put_back() {
        let mut rig = damx_left_with_the_fans_up();
        // At one of the next tries it cannot read them either: "automatic".
        rig.state.lock().unwrap().setting = Setting::Auto;
        rig.run_for(KEEP_TRYING);
        // Then all is well again: it says what they really are, and obeys.
        rig.state.lock().unwrap().setting = Setting::Max;
        rig.state.lock().unwrap().fail_sets = 0;
        rig.run_for(2 * KEEP_TRYING);
        let log: Vec<_> = rig.reports.iter().flat_map(|r| r.log.clone()).collect();
        assert_eq!(rig.setting(), Setting::Auto, "{log:#?}");
    }

    #[test]
    fn back_to_the_first_app_while_folding_leaves_its_fans_up() {
        let mut rig = damx_left_with_the_fans_up();
        rig.state.lock().unwrap().fail_sets = 0;
        choose_app(&mut rig, AppKind::Damx);
        rig.run_for(3 * KEEP_TRYING);
        let log: Vec<_> = rig.reports.iter().flat_map(|r| r.log.clone()).collect();
        assert_eq!(rig.setting(), Setting::Max, "{log:#?}");
        assert!(rig.worker.memory.others.is_empty());
        // And they still go back to how they were before all that.
        rig.doing(Doing::Paused);
        rig.run_for(60);
        assert_eq!(rig.setting(), Setting::Auto);
    }

    #[test]
    fn a_refused_correction_does_not_say_that_the_fans_are_not_up() {
        let mut rig = Rig::new(Some(Goal::Rpm(3500)));
        rig.measured();
        rig.state.lock().unwrap().setting = Setting::Levels(vec![30, 30]);
        rig.doing(Doing::Folding);
        rig.run_for(2);
        rig.state.lock().unwrap().fail_setting = Some(Setting::Levels(vec![68, 68]));
        for _ in 0..30 {
            rig.spin(400);
            rig.run_for(2);
            let level = Setting::Levels(vec![60, 60]);
            assert_eq!(rig.setting(), level, "up all the time");
            let line = rig.line();
            assert!(matches!(line, FanLine::Up { .. }), "{line:?}");
        }
    }

    #[test]
    fn the_log_knows_why_nothing_is_sent_on_another_profile() {
        let mut rig = Rig::new(Some(Goal::Max));
        let profile = rig.dir.path().join("platform_profile");
        std::fs::write(&profile, "balanced\n").unwrap();
        rig.run_for(30);
        rig.doing(Doing::Folding);
        rig.run_for(30);
        // You switch asusctl's profile, which writes the thermal profile.
        rig.state.lock().unwrap().elsewhere = true;
        std::fs::write(&profile, "performance\n").unwrap();
        rig.run_for(60);
        let log = rig.reports.iter().flat_map(|report| report.log.iter());
        let why: Vec<_> = log.filter(|l| l.contains("nothing was sent")).collect();
        assert_eq!(why.len(), 1, "{why:?}");
        assert!(why[0].contains("another profile"), "{why:?}");
    }

    #[test]
    fn a_half_done_correction_is_not_your_change() {
        for yours in [false, true] {
            let mut rig = Rig::new(Some(Goal::Rpm(3500)));
            rig.measured();
            rig.worker.settings.after = AfterFolding::Back;
            rig.state.lock().unwrap().setting = Setting::Levels(vec![30, 30]);
            rig.doing(Doing::Folding);
            rig.run_for(2);
            assert_eq!(rig.setting(), Setting::Levels(vec![60, 60]));
            // The fans are slower than measured, and the first correction
            // reaches one of them only.
            let mut state = rig.state.lock().unwrap();
            state.half_sets = 1;
            state.memory_file = Some(memory_file(&rig));
            drop(state);
            for _ in 0..30 {
                rig.spin(400);
                rig.run_for(2);
                if rig.state.lock().unwrap().half_sets == 0 {
                    break;
                }
            }
            let Setting::Levels(half) = rig.setting() else {
                panic!()
            };
            assert!(half[0] > 60 && half[1] == 60, "{half:?}");
            let disk = rig.state.lock().unwrap().disk.clone();
            let held = disk.last().unwrap().held.clone().unwrap();
            assert!(held.pending, "after a crash just then, too");
            if yours {
                rig.state.lock().unwrap().setting = Setting::Levels(vec![45, 45]);
            }
            for _ in 0..30 {
                rig.spin(400);
                rig.run_for(2);
            }
            let Setting::Levels(levels) = rig.setting() else {
                panic!()
            };
            let right = if yours { 45..=45 } else { 67..=69 };
            assert!(levels.iter().all(|l| right.contains(l)), "{levels:?}");
            assert_eq!(rig.worker.memory.hands_off, yours);
            // And they go back to how they were, unless they are yours now.
            rig.doing(Doing::Paused);
            rig.run_for(60);
            let back = if yours { 45 } else { 30 };
            assert_eq!(rig.setting(), Setting::Levels(vec![back, back]));
        }
    }

    #[test]
    fn a_raise_cut_short_by_a_crash_is_put_back() {
        // NBFC had set the first fan when the tray stopped: the hold on disk
        // is pending, the fans show a mix.
        let mut rig = Rig::new(Some(Goal::Percent(70)));
        let memory = Memory {
            held: Some(Held {
                app: AppKind::Damx,
                goal: Goal::Percent(70),
                set: Setting::Levels(vec![70, 70]),
                before: Some(Setting::Levels(vec![30, 30])),
                since: T,
                pending: true,
                rpm: Vec::new(),
                ran: Vec::new(),
                custom: None,
            }),
            ..Memory::default()
        };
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
            profile: dir.path().join("platform_profile"),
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
            profile: dir.path().join("platform_profile"),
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
        assert!(rig.sets().is_empty(), "nothing on Performance");
        rig.doing(Doing::Paused);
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
        rig.doing(Doing::Paused);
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
        let (notices, log) = measure_all(rig, watch);
        let titles = notices.into_iter().map(|notice| notice.title).collect();
        (titles, log)
    }

    /// Measures, and returns the notices in full and the debug log's lines.
    fn measure_all(
        rig: &mut Rig,
        watch: impl Fn(&mut Fake) + Send + 'static,
    ) -> (Vec<Notice>, Vec<String>) {
        {
            let mut state = rig.state.lock().unwrap();
            state.on_set = Some(Box::new(watch));
        }
        let (_control_sender, control) = mpsc::channel();
        let (events, receiver) = mpsc::channel();
        rig.worker.places.second = Duration::from_millis(5);
        rig.worker.ensure_app(rig.now, true);
        let mut later = VecDeque::new();
        rig.worker.measure(rig.now, &control, &events, &mut later);
        let mut notices = Vec::new();
        let mut log = Vec::new();
        for event in receiver.try_iter() {
            if let Event::Fans(report) = event {
                notices.extend(report.notice);
                log.extend(report.log);
            }
        }
        (notices, log)
    }

    /// Measures as measure_with, and returns the notices in full.
    fn measure_notices(rig: &mut Rig, watch: impl Fn(&mut Fake) + Send + 'static) -> Vec<Notice> {
        measure_all(rig, watch).0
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
    fn quiet_during_measuring_stops_it_and_has_the_fans_from_then_on() {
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
        // Nor after Quiet, which set them to automatic: that was your choice.
        rig.state.lock().unwrap().hold_off = None;
        rig.state.lock().unwrap().on_set = None;
        rig.run_for(30);
        assert_eq!(rig.sets().len(), 3, "{:?}", rig.sets());
        assert!(rig.worker.memory.restore.is_none());
    }

    #[test]
    fn a_put_back_that_cannot_be_read_is_judged_by_the_real_speed() {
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
        assert!(body.contains("are back to how they were"), "{body}");
        assert!(rig.worker.memory.restore.is_none());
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
        let before = find("measuring: before, DAMX says 25%");
        let first = find("measuring step 1 of ");
        let done = find("measuring: done: CPU fan up to ");
        let putting = find("sent 25% to DAMX (try 1)");
        let back = find("the fans are back: after ");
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
                .any(|line| line.contains("DAMX says Max afterwards")),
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
        assert!(pending.attempts >= 1);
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
        rig.worker.ensure_app(rig.now, true);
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
    fn measuring_is_refused_while_the_tray_has_the_fans_up() {
        // On asusctl, measuring on another profile than the one the tray
        // holds would leave two put-backs to remember, and there is one.
        let mut rig = Rig::new(Some(Goal::Max));
        rig.state.lock().unwrap().profile = Some("balanced".to_string());
        rig.doing(Doing::Folding);
        rig.run_for(10);
        rig.state.lock().unwrap().profile = Some("performance".to_string());
        let held = rig.worker.memory.held.clone().expect("up");
        let sets = rig.sets().len();
        let notices = measure_notices(&mut rig, |_| {});
        assert_eq!(notices[0].title, "Fan speeds not measured");
        assert!(
            notices[0].body.contains("pause folding first"),
            "{notices:?}"
        );
        assert_eq!(rig.sets().len(), sets, "nothing changed");
        assert_eq!(rig.worker.memory.held, Some(held));
        // The settings window says so before you ask.
        assert!(rig.worker.view().cannot_measure.is_some());
    }

    #[test]
    fn measuring_looks_for_the_sensors_again() {
        let mut rig = Rig::new(None);
        rig.worker.ensure_app(rig.now, true);
        assert_eq!(rig.worker.sensors.len(), 2);
        // The GPU fan's sensor goes away after the app was found.
        std::fs::remove_file(rig.dir.path().join("hwmon/hwmon0/fan2_input")).unwrap();
        let titles = measure_with(&mut rig, |_| {});
        assert_eq!(titles, ["Fan speeds measured"]);
        assert_eq!(rig.worker.view().table.len(), 1, "one fan measured");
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
    fn the_fans_go_back_also_when_that_cannot_be_saved() {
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
        rig.run_for(20);
        assert_eq!(rig.setting(), Setting::Auto);
        let log: Vec<&String> = rig.reports.iter().flat_map(|report| &report.log).collect();
        assert!(
            log.iter().any(|line| line.contains("cannot save")),
            "{log:?}"
        );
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
            rpm: vec![6050, 5900],
        };
        assert_eq!(
            up.text(&time).unwrap(),
            "Fans: 6,000 RPM (DAMX) until 5:00 PM: 6,050 and 5,900 RPM"
        );
        let up = FanLine::Up {
            goal: Goal::Max,
            app: "DAMX".to_string(),
            until: None,
            rpm: Vec::new(),
        };
        assert_eq!(up.text(&time).unwrap(), "Fans: Max (DAMX) while folding");
        let stubborn = FanLine::NotFollowing {
            goal: Goal::Max,
            app: "DAMX".to_string(),
            rpm: vec![2000, 1900],
        };
        assert_eq!(
            stubborn.text(&time).unwrap(),
            "Fans: Max sent to DAMX, but they run at 2,000 and 1,900 RPM; trying again"
        );
        assert_eq!(FanLine::Nothing.text(&time), None);
    }

    #[test]
    fn quitting_in_quiet_does_not_wait_for_nothing() {
        use crate::fans::sim::Laptop;
        let mut laptop = Laptop::new(Goal::Max, AfterFolding::Auto, true);
        laptop.client(Doing::Folding);
        laptop.run(60);
        laptop.machine().set_profile("quiet");
        laptop.run(60);
        let writes = laptop.machine().writes.len();
        laptop.worker.places.second = Duration::from_millis(50);
        let start = Instant::now();
        let said = laptop.worker.quit(laptop.now);
        let seconds = start.elapsed().as_millis() / 50;
        assert_eq!(laptop.machine().writes.len(), writes, "nothing is sent");
        assert!(seconds <= 2, "quitting took {seconds} s: {said:#?}");
    }

    #[test]
    fn a_put_back_for_an_app_that_is_gone_does_not_block_for_ever() {
        // NBFC had the fans up; it was removed, and you chose DAMX.
        let mut rig = Rig::new(Some(Goal::Max));
        let mut memory = Memory::default();
        let restore = Restore::new(AppKind::Nbfc, Setting::Auto, None, T);
        memory.others.push(restore);
        plan::save(&memory, &memory_file(&rig)).unwrap();
        rig.worker = Rig::worker(&rig.dir, Some(Goal::Max));
        rig.run_for(7 * 86_400);
        assert_eq!(rig.worker.view().cannot_measure, None);
        rig.doing(Doing::Folding);
        rig.run_for(60);
        assert_eq!(rig.setting(), Setting::Max);
        let line = &rig.reports.last().unwrap().line;
        assert!(matches!(line, FanLine::Up { .. }), "{line:?}");
    }

    #[test]
    fn quitting_looks_at_the_fans_before_it_says_they_are_back() {
        use crate::fans::sim::Laptop;
        use std::sync::atomic::{AtomicBool, Ordering};
        for measured in [true, false] {
            let mut laptop = Laptop::new(Goal::Max, AfterFolding::Auto, measured);
            laptop.run(40);
            laptop.client(Doing::Folding);
            laptop.run(if measured { 3 } else { 5 });
            laptop.machine().ignored = 1; // The firmware ignores one write.
            // The fans go on while the tray quits (a second is 20 ms).
            let second = Duration::from_millis(20);
            laptop.worker.places.second = second;
            let (machine, ended) = (laptop.machine.clone(), Arc::new(AtomicBool::new(false)));
            let end = ended.clone();
            let clock = thread::spawn(move || {
                while !end.load(Ordering::Relaxed) {
                    machine.lock().unwrap().second();
                    thread::sleep(second);
                }
            });
            let said = laptop.worker.quit(laptop.now).join("\n");
            ended.store(true, Ordering::Relaxed);
            clock.join().unwrap();
            assert!(
                laptop.machine().real == (0, 0) || laptop.worker.memory().restore.is_some(),
                "measured {measured}: still at Max, and nothing is noted\n{said}"
            );
        }
    }

    #[test]
    fn an_app_that_calls_100_percent_max_is_not_sent_it_for_ever() {
        // NBFC (nbfc.rs): 100% for every fan reads back as Max.
        let mut rig = Rig::new(Some(Goal::Percent(100)));
        rig.state.lock().unwrap().on_set = Some(Box::new(|fake: &mut Fake| {
            if fake.setting == Setting::Levels(vec![100, 100]) {
                fake.setting = Setting::Max;
            }
        }));
        OTHER.with(|other| *other.borrow_mut() = Some(rig.state.clone()));
        let settings = FanSettings {
            general: Some(Goal::Percent(100)),
            app: AppKind::Nbfc,
            ..FanSettings::default()
        };
        rig.worker.use_settings(settings, rig.now);
        rig.doing(Doing::Folding);
        rig.run_for(600);
        assert_eq!(rig.sets().len(), 1, "sent in ten minutes");
        // Your own change counts, too.
        rig.state.lock().unwrap().setting = Setting::Levels(vec![40, 40]);
        rig.run_for(120);
        assert_eq!(rig.setting(), Setting::Levels(vec![40, 40]));
    }

    #[test]
    fn quitting_sends_an_ignored_put_back_again() {
        use crate::fans::sim::Laptop;
        use std::sync::atomic::{AtomicBool, Ordering};
        let mut laptop = Laptop::new(Goal::Max, AfterFolding::Auto, true);
        laptop.client(Doing::Folding);
        laptop.run(60);
        laptop.machine().ignored = 1;
        let second = Duration::from_millis(20);
        laptop.worker.places.second = second;
        let (machine, ended) = (laptop.machine.clone(), Arc::new(AtomicBool::new(false)));
        let end = ended.clone();
        let clock = thread::spawn(move || {
            while !end.load(Ordering::Relaxed) {
                machine.lock().unwrap().second();
                thread::sleep(second);
            }
        });
        let said = laptop.worker.quit(laptop.now);
        ended.store(true, Ordering::Relaxed);
        clock.join().unwrap();
        assert_eq!(laptop.machine().real, (0, 0), "{said:#?}");
    }

    #[test]
    fn the_fans_go_back_when_the_main_loop_is_gone() {
        use crate::fans::sim::Laptop;
        let mut laptop = Laptop::new(Goal::Max, AfterFolding::Auto, true);
        laptop.client(Doing::Folding);
        laptop.run(60);
        let machine = laptop.machine.clone();
        let (to_fans, control) = mpsc::channel();
        let (events, _reports) = mpsc::channel();
        drop(to_fans);
        run(laptop.worker, control, events);
        assert_eq!(machine.lock().unwrap().real, (0, 0));
    }
}
