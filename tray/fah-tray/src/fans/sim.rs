//! A pretend laptop with DAMX, and the fan tests that run on it.
//!
//! What DAMX says and what the fans do are two things here, as on a real
//! laptop: the driver keeps the last number it was given, whatever the
//! firmware makes of it. What could go wrong there is a switch, and the tests
//! run with it on and off: a profile write can drop the fan mode, a write can
//! be ignored or refused, and a read inside DAMX can fail (it then says 0,0).
//! The one real laptop that was measured did none of that; others may.
//!
//! Time is pretended too: `run(60)` takes no time.
//!
//! All of it runs twice (mod.rs): once with made-up fans, and once with the
//! speeds of a real laptop (`fans`).

use std::cell::RefCell;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use crate::fans::commands::fake::FakeCommands;
use crate::fans::custom::CustomCommands;
use crate::fans::damx::tests::tempdir::TempDir;
use crate::fans::damx::{TOP_LEVEL, levels_of, setting_of};
use crate::fans::limits::*;
use crate::fans::plan::{self, Memory, Notice, Restore, WindowNow};
use crate::fans::profile::tests::TOLD;
use crate::fans::rpm::{self, FanTable, Sensor, Table};
use crate::fans::worker::{FanInput, FanLine, FanSettings, Places, Runs, Worker};
use crate::fans::{
    AfterFolding, AppKind, FanApp, Found, Goal, Reading, ScheduleFans, Setting, Setup, power,
};
use crate::scheduler::Doing;

pub const MAX: (u8, u8) = (100, 100);
pub const AUTO: (u8, u8) = (0, 0);

/// How fast the two fans run, and how quickly they change, in RPM.
struct Fans {
    max: [f64; 2],
    /// By themselves, on a cool laptop and on a hot one.
    auto: [f64; 2],
    hot: [f64; 2],
    /// What one percent more gives (0% would be 500 RPM).
    per_percent: f64,
    /// A second changes them by this much at most.
    faster: f64,
    slower: [f64; 2],
    /// Slower than this, they slow down more slowly.
    calm: [f64; 2],
    slower_then: [f64; 2],
}

static MADE_UP: Fans = Fans {
    max: [6100.0, 5900.0],
    auto: [2000.0, 1900.0],
    hot: [5000.0, 4800.0],
    per_percent: 50.0,
    faster: 900.0,
    slower: [700.0, 700.0],
    calm: [0.0, 0.0],
    slower_then: [700.0, 700.0],
};

/// An Acer Nitro V15 (ANV15-51), measured with DAMX: Max after 5 seconds;
/// then automatic, with 7,000 and 6,594 RPM after 5 seconds, 3,978 and 3,796
/// after 15, and 3,267 and 2,822 after 30. (`hot` and `per_percent` are made
/// up.)
static ANV15: Fans = Fans {
    max: [8357.0, 7840.0],
    auto: [3267.0, 2822.0],
    hot: [6600.0, 6400.0],
    per_percent: 75.0,
    faster: 1100.0,
    slower: [290.0, 265.0],
    calm: [4000.0, 3850.0],
    slower_then: [47.0, 65.0],
};

/// The fans of the pretend laptop: this file is compiled twice (mod.rs).
fn fans() -> &'static Fans {
    match module_path!().ends_with("anv15") {
        true => &ANV15,
        false => &MADE_UP,
    }
}

/// The speed at a level in percent.
fn rpm_at(percent: u32) -> u32 {
    500 + fans().per_percent as u32 * percent
}

/// The laptop: its fans, its driver and DAMX's daemon.
pub struct Machine {
    /// The last number the driver was given: all that DAMX can say.
    pub number: (u8, u8),
    /// What the firmware really does.
    pub real: (u8, u8),
    rpm: [f64; 2],
    /// Automatic fans are fast on a hot laptop.
    pub hot: bool,
    pub profile: String,
    /// Writing a profile drops the fans to automatic; the number stays.
    pub profile_resets: bool,
    /// The kernel tells of every profile write, also of the same one again.
    pub tells: bool,
    /// The next fan writes change only the number.
    pub ignored: u32,
    /// The next reads fail inside the daemon: it says 0,0.
    pub blind: u32,
    /// The next fan writes are refused.
    pub refused: u32,
    /// The daemon does not run.
    pub down: bool,
    /// Counts its starts.
    pub starts: u32,
    dir: PathBuf,
    /// Every fan write that reached the driver.
    pub writes: Vec<(u8, u8)>,
    /// What the number was before each of them.
    befores: Vec<(u8, u8)>,
    /// How often DAMX was asked.
    pub reads: u32,
    /// Writes in a row that did not take, if the last one was one.
    trouble: u32,
    failed: u32,
}

impl Machine {
    /// A profile is written: by DAMX's window, KDE, `game-performance` or the
    /// laptop's own key.
    pub fn set_profile(&mut self, profile: &str) {
        self.profile = profile.to_string();
        std::fs::write(self.dir.join("platform_profile"), format!("{profile}\n")).unwrap();
        TOLD.set(self.tells);
        if matches!(profile, "quiet" | "low-power") {
            self.by_hand(AUTO); // The driver does that.
        } else if self.profile_resets {
            self.real = AUTO;
        }
    }

    /// You set the fans in DAMX's window.
    pub fn by_hand(&mut self, levels: (u8, u8)) {
        self.number = levels;
        self.real = levels;
    }

    pub fn plug(&self, plugged_in: bool) {
        power::tests::plug(&self.dir.join("power"), plugged_in);
    }

    /// The speed the firmware steers fan `fan` to now.
    fn goal(&self, fan: usize) -> f64 {
        let level = if fan == 0 { self.real.0 } else { self.real.1 };
        match level {
            _ if self.real == MAX => fans().max[fan],
            0 if self.hot => fans().hot[fan],
            0 => fans().auto[fan],
            1..5 => 0.0,
            level => f64::from(rpm_at(level.into())),
        }
    }

    /// A second passes, and the fans get closer to their speed.
    pub fn second(&mut self) {
        for fan in 0..2 {
            let step = self.goal(fan) - self.rpm[fan];
            let slower = match self.rpm[fan] > fans().calm[fan] {
                true => fans().slower[fan],
                false => fans().slower_then[fan],
            };
            self.rpm[fan] += step.clamp(-slower, fans().faster);
            if step != 0.0 {
                let rpm = self.rpm[fan] as u32;
                rpm::tests::set_rpm(&self.dir.join("hwmon"), 0, fan as u32 + 1, rpm);
            }
        }
    }
}

/// DAMX, as the tray sees it.
struct Damx(Arc<Mutex<Machine>>);

const NOT_RUNNING: &str = "DAMX's daemon is not running";

impl FanApp for Damx {
    fn kind(&self) -> AppKind {
        AppKind::Damx
    }
    fn read(&mut self) -> Result<Reading, String> {
        let mut machine = self.0.lock().unwrap();
        machine.reads += 1;
        if machine.down {
            return Err(NOT_RUNNING.to_string());
        }
        let blind = machine.blind > 0;
        machine.blind = machine.blind.saturating_sub(1);
        let (cpu, gpu) = if blind { AUTO } else { machine.number };
        let profile = machine.profile.clone();
        Ok(Reading {
            setting: Some(setting_of(cpu, gpu)),
            instance: Some(machine.starts.to_string()),
            hold_off: self.quiet_in(&profile),
            version: None,
        })
    }
    fn set(&mut self, setting: &Setting, _rpm: Option<u32>) -> Result<(), String> {
        let mut machine = self.0.lock().unwrap();
        if machine.down {
            return Err(NOT_RUNNING.to_string());
        }
        if machine.refused > 0 {
            machine.refused -= 1;
            machine.failed += 1;
            machine.trouble = machine.failed;
            return Err("DAMX could not do it: Invalid argument".to_string());
        }
        let levels = levels_of(setting).unwrap();
        let before = machine.number;
        machine.befores.push(before);
        machine.writes.push(levels);
        machine.number = levels;
        if machine.ignored > 0 {
            machine.ignored -= 1;
            machine.failed += 1;
            machine.trouble = machine.failed;
        } else {
            machine.failed = 0;
            machine.real = levels;
        }
        Ok(())
    }
    fn quiet_in(&self, profile: &str) -> Option<String> {
        matches!(profile, "quiet" | "low-power").then(|| "DAMX is in Quiet".to_string())
    }
    fn fan_count(&self) -> usize {
        2
    }
    fn top_level(&self) -> u8 {
        TOP_LEVEL
    }
}

thread_local! {
    /// The machine that `open` finds (one per test thread).
    static MACHINE: RefCell<Option<Arc<Mutex<Machine>>>> = const { RefCell::new(None) };
}

fn open(_kind: AppKind, _setup: &Setup) -> (Option<Box<dyn FanApp>>, Found) {
    let machine = MACHINE.with(|machine| machine.borrow().clone()).unwrap();
    let down = machine.lock().unwrap().down;
    let found = Found {
        kind: (!down).then_some(AppKind::Damx),
        lines: vec![format!(
            "DAMX: {}",
            if down { NOT_RUNNING } else { "found" }
        )],
    };
    (
        (!down).then(|| Box::new(Damx(machine)) as Box<dyn FanApp>),
        found,
    )
}

/// The laptop with the tray's fan thread on it.
pub struct Laptop {
    pub machine: Arc<Mutex<Machine>>,
    pub worker: Worker,
    pub now: i64,
    pub input: FanInput,
    pub settings: FanSettings,
    pub log: Vec<String>,
    pub notices: Vec<Notice>,
    pub line: FanLine,
    /// What Settings → Fans shows under "Right now".
    pub now_lines: Vec<String>,
    dir: TempDir,
}

/// An even second, a while after 1970.
const T: i64 = 1_800_000_000;

impl Laptop {
    /// Plugged in, not folding; "Fans while folding" at `goal`. `measured`:
    /// with a table of the fans' speeds.
    pub fn new(goal: Goal, after: AfterFolding, measured: bool) -> Laptop {
        let dir = TempDir::new();
        let path = dir.path().to_path_buf();
        let [cpu, gpu] = fans().auto.map(|rpm| rpm as u32);
        rpm::tests::fake_hwmon(&path.join("hwmon"), &[("acer", &[(1, cpu), (2, gpu)])]);
        power::tests::laptop(&path.join("power"), true);
        let machine = Arc::new(Mutex::new(Machine {
            number: AUTO,
            real: AUTO,
            rpm: fans().auto,
            hot: false,
            profile: String::new(),
            profile_resets: false,
            tells: false,
            ignored: 0,
            blind: 0,
            refused: 0,
            down: false,
            starts: 1,
            dir: path.clone(),
            writes: Vec::new(),
            befores: Vec::new(),
            reads: 0,
            trouble: 0,
            failed: 0,
        }));
        machine.lock().unwrap().set_profile("balanced-performance");
        MACHINE.with(|current| *current.borrow_mut() = Some(machine.clone()));
        if measured {
            let fan = |label: &str, file: &str, max: f64| FanTable {
                sensor: Sensor {
                    device: "acer".to_string(),
                    file: file.to_string(),
                    label: label.to_string(),
                },
                points: (1..=10)
                    .map(|n| (n * 10, rpm_at(u32::from(n) * 10)))
                    .collect(),
                lowest_spinning: Some(5),
                max_mode_rpm: max as u32,
            };
            let table = Table {
                app: "damx".to_string(),
                fans: vec![
                    fan("CPU fan", "fan1_input", fans().max[0]),
                    fan("GPU fan", "fan2_input", fans().max[1]),
                ],
                ..Table::default()
            };
            rpm::save_table(&table, &path.join("state").join(rpm::TABLE_FILE)).unwrap();
        }
        let settings = FanSettings {
            general: Some(goal),
            after,
            ..FanSettings::default()
        };
        Laptop {
            worker: Laptop::tray(&path, settings.clone(), Runs::Tray),
            machine,
            now: T,
            input: FanInput::default(),
            settings,
            log: Vec::new(),
            notices: Vec::new(),
            line: FanLine::Nothing,
            now_lines: Vec::new(),
            dir,
        }
    }

    /// A tray's fan thread, as it starts.
    fn tray(dir: &std::path::Path, settings: FanSettings, runs: Runs) -> Worker {
        let places = Places {
            memory_file: Some(dir.join("state").join(plan::MEMORY_FILE)),
            table_file: Some(dir.join("state").join(rpm::TABLE_FILE)),
            hwmon: dir.join("hwmon"),
            power: dir.join("power"),
            profile: dir.join("platform_profile"),
            setup: Setup {
                damx_socket: PathBuf::new(),
                nbfc_sockets: Vec::new(),
                coolercontrol_url: String::new(),
                coolercontrol_token_file: None,
                custom: CustomCommands::default(),
                commands: Arc::new(FakeCommands::default()),
            },
            second: Duration::ZERO,
        };
        let mut worker = Worker::new(places, settings, open, runs);
        worker.set_input(FanInput {
            active: true,
            ..FanInput::default()
        });
        worker
    }

    pub fn machine(&self) -> std::sync::MutexGuard<'_, Machine> {
        self.machine.lock().unwrap()
    }

    fn check(&mut self) {
        let Some(report) = self.worker.check(self.now) else {
            return;
        };
        let at = self.now - T;
        let log = report
            .log
            .into_iter()
            .map(|line| format!("{at:>5} s  {line}"));
        self.log.extend(log);
        self.notices.extend(report.notice);
        self.line = report.line;
        self.now_lines = report.view.now;
    }

    /// The client or the schedule changes: the fan thread hears it at once.
    pub fn hears(&mut self, change: impl FnOnce(&mut FanInput)) {
        self.input.active = true;
        change(&mut self.input);
        self.worker.set_input(self.input.clone());
        self.check();
    }

    pub fn client(&mut self, doing: Doing) {
        self.hears(|input| input.doing = Some(doing));
    }

    pub fn run(&mut self, seconds: i64) {
        for _ in 0..seconds {
            self.machine().second();
            self.now += 1;
            if self.now % CHECK_EVERY == 0 {
                self.check();
            }
        }
    }

    /// Seconds until the firmware really does `real`; fails after `limit`.
    #[track_caller]
    pub fn takes(&mut self, real: (u8, u8), limit: i64) -> i64 {
        for seconds in 0..=limit {
            if self.machine().real == real {
                return seconds;
            }
            self.run(1);
        }
        panic!("not {real:?} within {limit} s:\n{}", self.log.join("\n"));
    }

    /// Folding for a minute, the fans up.
    fn folding(goal: Goal, after: AfterFolding, measured: bool) -> Laptop {
        let mut laptop = Laptop::new(goal, after, measured);
        laptop.run(40);
        laptop.client(Doing::Folding);
        laptop.takes(MAX, 0);
        laptop.run(60);
        laptop
    }

    /// The tray is gone without a word (a crash, a power cut), and starts
    /// again.
    pub fn crash(&mut self) {
        self.worker = Laptop::tray(self.dir.path(), self.settings.clone(), Runs::Tray);
        self.hears(|_| {});
    }
}

/// The real laptop's output, row by row: what was sent, and the speeds so
/// many seconds later.
#[test]
fn the_pretend_fans_are_as_fast_as_the_measured_ones() {
    if !std::ptr::eq(fans(), &ANV15) {
        return; // Made up.
    }
    let mut laptop = Laptop::new(Goal::Max, AfterFolding::Auto, true);
    type Speeds = &'static [(i64, [f64; 2])];
    let rows: [((u8, u8), Speeds); 4] = [
        (MAX, &[(5, [8325.0, 7784.0]), (10, [8325.0, 7840.0])]),
        (
            AUTO,
            &[
                (5, [7000.0, 6594.0]),
                (15, [3978.0, 3796.0]),
                (30, [3267.0, 2822.0]),
            ],
        ),
        (MAX, &[(8, [8325.0, 7728.0])]),
        (AUTO, &[(12, [4911.0, 4647.0])]),
    ];
    for (level, speeds) in rows {
        laptop.machine().by_hand(level);
        let start = laptop.now;
        for (after, measured) in speeds {
            laptop.run(start + after - laptop.now);
            for (fan, measured) in measured.iter().enumerate() {
                let rpm = laptop.machine().rpm[fan];
                assert!(
                    (rpm / measured - 1.0).abs() < 0.03,
                    "{level:?}, {after} s: {rpm}, not {measured}"
                );
            }
        }
    }
}

/// The two ways back, with measured fans and without.
const WAYS: [(AfterFolding, bool); 4] = [
    (AfterFolding::Auto, true),
    (AfterFolding::Auto, false),
    (AfterFolding::Back, true),
    (AfterFolding::Back, false),
];

#[test]
fn the_fans_go_up_at_once_and_back_ten_seconds_after_folding_stops() {
    for (after, measured) in WAYS {
        // Right after the tray started, too.
        let mut laptop = Laptop::new(Goal::Max, after, measured);
        laptop.client(Doing::Folding);
        assert!(laptop.takes(MAX, 4) <= 4);
        laptop.run(60);
        laptop.client(Doing::Paused);
        let waited = laptop.takes(AUTO, 12);
        assert!((BACK_AFTER..=12).contains(&waited), "{waited} s");
        // A pause of a few seconds changes nothing.
        laptop.run(30);
        laptop.client(Doing::Folding);
        laptop.run(20);
        let writes = laptop.machine().writes.len();
        laptop.client(Doing::Paused);
        laptop.run(BACK_AFTER - 2);
        laptop.client(Doing::Folding);
        laptop.run(60);
        assert_eq!(laptop.machine().writes.len(), writes, "{:?}", laptop.log);
        assert_eq!(laptop.notices, []);
    }
}

#[test]
fn a_max_the_firmware_ignored_is_sent_again() {
    for (after, measured) in WAYS {
        let mut laptop = Laptop::new(Goal::Max, after, measured);
        laptop.run(40);
        laptop.machine().ignored = 2;
        laptop.client(Doing::Folding);
        laptop.takes(MAX, 2 * UP_WITHIN + 4);
        laptop.run(30);
        assert_eq!(laptop.notices, []);
    }
}

#[test]
fn an_automatic_the_firmware_ignored_is_sent_again() {
    for (after, measured) in WAYS {
        let mut laptop = Laptop::folding(Goal::Max, after, measured);
        laptop.machine().ignored = 2;
        laptop.client(Doing::Paused);
        laptop.takes(AUTO, BACK_AFTER + 2 * DOWN_WITHIN + 6);
        laptop.run(30);
        assert_eq!(laptop.notices, []);
    }
}

#[test]
fn fans_that_never_follow_are_told_once_and_tried_every_two_minutes() {
    let mut laptop = Laptop::new(Goal::Max, AfterFolding::Auto, true);
    laptop.run(40);
    laptop.machine().ignored = 7;
    laptop.client(Doing::Folding);
    laptop.run(4 * KEEP_TRYING);
    let writes = laptop.machine().writes.len();
    assert!(
        (6..=7).contains(&writes),
        "{writes} writes: {:?}",
        laptop.log
    );
    assert_eq!(laptop.notices.len(), 1, "{:?}", laptop.notices);
    assert_eq!(laptop.notices[0].title, "Fans do not follow");
    assert!(
        matches!(laptop.line, FanLine::NotFollowing { .. }),
        "{:?}",
        laptop.line
    );
    laptop.takes(MAX, 2 * KEEP_TRYING);
    laptop.run(30);
    assert!(
        matches!(laptop.line, FanLine::Up { .. }),
        "{:?}",
        laptop.line
    );

    // The same on the way back.
    laptop.machine().ignored = 5;
    laptop.notices.clear();
    laptop.client(Doing::Paused);
    laptop.takes(AUTO, 4 * KEEP_TRYING);
    assert_eq!(laptop.notices.len(), 1, "{:?}", laptop.notices);
    assert_eq!(laptop.notices[0].title, "Fans not put back");
    laptop.run(30);
    assert_eq!(laptop.line, FanLine::Nothing);
}

#[test]
fn automatic_fans_that_are_loud_on_a_hot_laptop_are_no_alarm() {
    for measured in [true, false] {
        let mut laptop = Laptop::folding(Goal::Max, AfterFolding::Auto, measured);
        laptop.machine().hot = true;
        let hwmon = laptop.dir.path().join("hwmon/hwmon0");
        std::fs::write(hwmon.join("temp1_input"), "88000\n").unwrap();
        laptop.client(Doing::Paused);
        laptop.run(300);
        assert_eq!(laptop.machine().real, AUTO);
        // Sent once: that is loud, but not the tray's speed.
        let autos = laptop
            .machine()
            .writes
            .iter()
            .filter(|to| **to == AUTO)
            .count();
        assert_eq!(autos, 1, "{:?}", laptop.log);
        assert_eq!(laptop.notices, []);
    }
}

#[test]
fn a_profile_written_again_does_not_leave_the_fans_down() {
    for (after, measured) in WAYS {
        for resets in [true, false] {
            // Another profile, and the same one again, which the file does
            // not show: DAMX's window sends it whenever it opens.
            for profile in ["performance", "balanced-performance"] {
                // The kernel tells of it; if not, the speed shows it.
                for (tells, within) in [(true, CHECK_EVERY), (false, SPEED_EVERY + 8)] {
                    let mut laptop = Laptop::folding(Goal::Max, after, measured);
                    laptop.machine().profile_resets = resets;
                    laptop.machine().tells = tells;
                    laptop.machine().set_profile(profile);
                    laptop.run(1);
                    laptop.takes(MAX, within);
                    laptop.run(200);
                    assert_eq!(laptop.machine().real, MAX);
                    assert_eq!(laptop.notices, []);
                }
            }
        }
    }
}

#[test]
fn one_failed_read_inside_damx_is_not_your_change() {
    for (after, measured) in WAYS {
        // At any moment: while folding...
        for moment in 0..READ_EVERY {
            let mut laptop = Laptop::folding(Goal::Max, after, measured);
            laptop.run(moment);
            laptop.machine().blind = 1;
            laptop.run(READ_EVERY + 4);
            assert_eq!(laptop.machine().real, MAX, "{:?}", laptop.log);
            // ...and just when the fans go back.
            laptop.client(Doing::Paused);
            laptop.run(BACK_AFTER - 2);
            laptop.machine().blind = 1;
            laptop.takes(AUTO, 8);
        }
    }
}

#[test]
fn a_failed_read_just_before_the_fans_go_up_does_not_change_where_they_go_back() {
    let mut laptop = Laptop::new(Goal::Max, AfterFolding::Back, true);
    laptop.machine().by_hand((30, 30));
    laptop.run(40);
    laptop.machine().blind = 1;
    laptop.client(Doing::Folding);
    laptop.takes(MAX, 4);
    laptop.run(60);
    laptop.client(Doing::Paused);
    laptop.takes((30, 30), 14);
}

#[test]
fn your_own_change_stays_while_folding_and_auto_still_comes_after_it() {
    for (after, measured) in WAYS {
        let mut laptop = Laptop::folding(Goal::Max, after, measured);
        laptop.machine().by_hand((60, 60));
        laptop.run(300);
        assert_eq!(laptop.machine().real, (60, 60), "{:?}", laptop.log);
        assert_eq!(laptop.line, FanLine::Yours);
        laptop.client(Doing::Paused);
        laptop.run(60);
        let back = match after {
            AfterFolding::Auto => AUTO,
            AfterFolding::Back => (60, 60),
        };
        assert_eq!(laptop.machine().real, back);
        // The next time folding starts, the tray has them again.
        laptop.client(Doing::Folding);
        laptop.takes(MAX, 4);
    }
}

#[test]
fn a_new_choice_in_settings_ends_your_change() {
    let mut laptop = Laptop::folding(Goal::Max, AfterFolding::Back, true);
    laptop.machine().by_hand((45, 45));
    laptop.run(60);
    assert_eq!(laptop.line, FanLine::Yours);
    laptop.settings.general = Some(Goal::Percent(60));
    let settings = laptop.settings.clone();
    laptop.worker.use_settings(settings, laptop.now);
    laptop.takes((60, 60), 4);
}

#[test]
fn putting_back_writes_also_when_damx_says_it_is_so_already() {
    for (after, measured) in WAYS {
        let mut laptop = Laptop::folding(Goal::Max, after, measured);
        laptop.client(Doing::Paused);
        laptop.run(BACK_AFTER - 4);
        // The number is automatic, the fans are not.
        laptop.machine().number = AUTO;
        laptop.run(10);
        match after {
            AfterFolding::Auto => assert_eq!(laptop.machine().real, AUTO),
            // There it looks as if you had set automatic yourself.
            AfterFolding::Back => {}
        }
    }
}

#[test]
fn quiet_means_hands_off_and_after_it_the_fans_go_up_again() {
    for (after, measured) in WAYS {
        let mut laptop = Laptop::folding(Goal::Max, after, measured);
        laptop.machine().set_profile("quiet");
        let writes = laptop.machine().writes.len();
        laptop.run(300);
        assert_eq!(laptop.machine().writes.len(), writes, "{:?}", laptop.log);
        assert_eq!(
            laptop.line,
            FanLine::HeldOff("DAMX is in Quiet".to_string())
        );
        laptop.machine().set_profile("balanced-performance");
        laptop.takes(MAX, 4);
        // Passed through quickly, with the laptop's own key.
        laptop.run(60);
        laptop.machine().set_profile("quiet");
        laptop.machine().set_profile("performance");
        laptop.takes(MAX, 4);
        laptop.run(100);
        assert_eq!(laptop.machine().real, MAX, "{:?}", laptop.log);
        // Folding stops in Quiet: nothing is written then.
        laptop.machine().set_profile("quiet");
        laptop.run(4);
        let writes = laptop.machine().writes.len();
        laptop.client(Doing::Paused);
        laptop.run(60);
        assert_eq!(laptop.machine().writes.len(), writes);
        assert_eq!(laptop.machine().real, AUTO);
    }
}

#[test]
fn never_on_battery_and_up_again_with_the_charger() {
    for (after, measured) in WAYS {
        let mut laptop = Laptop::folding(Goal::Max, after, measured);
        laptop.machine().plug(false);
        laptop.takes(AUTO, 4);
        laptop.run(60);
        assert_eq!(laptop.line, FanLine::OnBattery);
        laptop.machine().plug(true);
        laptop.takes(MAX, 4);
    }
}

#[test]
fn a_driver_that_sets_the_old_level_again_is_put_back() {
    for (after, measured) in WAYS {
        let mut laptop = Laptop::folding(Goal::Max, after, measured);
        laptop.client(Doing::Paused);
        laptop.takes(AUTO, 14);
        laptop.run(60);
        laptop.machine().plug(false);
        laptop.run(30);
        // Plugged in again: the driver remembers the tray's Max.
        laptop.machine().plug(true);
        laptop.run(4);
        laptop.machine().by_hand(MAX);
        laptop.takes(AUTO, DRIVER_REMEMBERS + 6);
        // Folding starts just then: that Max is not how they were.
        laptop.machine().plug(false);
        laptop.run(30);
        laptop.machine().plug(true);
        laptop.machine().by_hand(MAX);
        laptop.client(Doing::Folding);
        laptop.run(60);
        laptop.client(Doing::Paused);
        laptop.takes(AUTO, 14);
    }
}

#[test]
fn damx_may_refuse_be_late_or_restart() {
    for (after, measured) in WAYS {
        // It starts after the tray.
        let mut laptop = Laptop::new(Goal::Max, after, measured);
        laptop.machine().down = true;
        laptop.client(Doing::Folding);
        laptop.run(14);
        laptop.machine().down = false;
        laptop.takes(MAX, ASK_AGAIN + 2);
        laptop.run(60);
        // It restarts, and its driver with it: the fans are automatic again.
        laptop.machine().down = true;
        laptop.machine().by_hand(AUTO);
        laptop.run(40);
        laptop.machine().down = false;
        laptop.machine().starts += 1;
        laptop.takes(MAX, ASK_AGAIN + 4);
        laptop.run(60);
        // It refuses twice, on the way back and up ("Invalid argument").
        for (doing, real) in [(Doing::Paused, AUTO), (Doing::Folding, MAX)] {
            laptop.machine().refused = 2;
            laptop.client(doing);
            laptop.takes(real, BACK_AFTER + 2 * REFUSED_AGAIN + 6);
            laptop.run(60);
        }
        assert_eq!(laptop.notices, [], "{:?}", laptop.log);
    }
}

#[test]
fn after_a_crash_the_fans_are_put_right() {
    for (after, measured) in WAYS {
        // Still folding: they stay up.
        let mut laptop = Laptop::folding(Goal::Max, after, measured);
        laptop.now += 60;
        laptop.crash();
        laptop.run(60);
        assert_eq!(laptop.machine().real, MAX);
        // Folding stopped while the tray was gone.
        laptop.input.doing = Some(Doing::Paused);
        laptop.now += 60;
        laptop.crash();
        laptop.takes(AUTO, BACK_AFTER + 4);
        laptop.run(30);
        // A power cut with the fans up: after it they are automatic.
        laptop.client(Doing::Folding);
        laptop.run(60);
        laptop.machine().by_hand(AUTO);
        laptop.now += 600;
        laptop.crash();
        laptop.takes(MAX, 4);
        laptop.run(100);
        assert_eq!(laptop.machine().real, MAX, "{:?}", laptop.log);
    }
}

#[test]
fn asleep_with_the_fans_up() {
    for (after, measured) in WAYS {
        let mut laptop = Laptop::folding(Goal::Max, after, measured);
        // The firmware forgets, DAMX's number stays.
        laptop.now += 3600;
        laptop.machine().real = AUTO;
        laptop.takes(MAX, 4);
        // Or the number is gone too.
        laptop.run(60);
        laptop.now += 3600;
        laptop.machine().by_hand(AUTO);
        laptop.takes(MAX, 4);
        laptop.run(100);
        assert_eq!(laptop.machine().real, MAX, "{:?}", laptop.log);
    }
}

#[test]
fn quitting_puts_the_fans_back_and_makes_sure() {
    for (after, measured) in WAYS {
        let mut laptop = Laptop::folding(Goal::Max, after, measured);
        let log = laptop.worker.quit(laptop.now);
        assert_eq!(laptop.machine().real, AUTO, "{log:?}");
        assert!(laptop.machine().writes.ends_with(&[AUTO]));
    }
}

#[test]
fn a_window_s_fans_go_back_at_its_end() {
    for (after, measured) in WAYS {
        let mut laptop = Laptop::new(Goal::Max, after, measured);
        laptop.settings.general = None;
        laptop.worker.use_settings(laptop.settings.clone(), T);
        let window = |fans| {
            Some(WindowNow {
                fans,
                until: Some(T + 7200),
                schedule: "Nights".to_string(),
            })
        };
        laptop.client(Doing::Folding);
        laptop.run(60);
        assert_eq!(laptop.machine().writes, [], "nothing asks for the fans");
        laptop.hears(|input| input.window = window(ScheduleFans::Goal(Goal::Max)));
        laptop.takes(MAX, 0);
        laptop.run(60);
        // Your change, then the end while Finish keeps folding.
        laptop.machine().by_hand((60, 60));
        laptop.run(60);
        laptop.hears(|input| {
            input.window = None;
            input.doing = Some(Doing::Finishing);
        });
        laptop.run(10);
        let back = match after {
            AfterFolding::Auto => AUTO,
            AfterFolding::Back => (60, 60),
        };
        assert_eq!(laptop.machine().real, back);
        // "Don't change the fans": not touched at all.
        laptop.run(60);
        let writes = laptop.machine().writes.len();
        laptop.hears(|input| {
            input.window = window(ScheduleFans::Leave);
            input.doing = Some(Doing::Folding);
        });
        laptop.run(300);
        assert_eq!(laptop.machine().writes.len(), writes);
    }
}

#[test]
fn a_damx_that_cannot_read_for_a_while_is_not_your_change() {
    for (after, measured) in WAYS {
        let mut laptop = Laptop::folding(Goal::Max, after, measured);
        // Its driver is loaded again, say: ten seconds of 0,0.
        laptop.machine().blind = 5;
        laptop.run(60);
        assert_eq!(laptop.machine().real, MAX);
        assert!(
            matches!(laptop.line, FanLine::Up { .. }),
            "{:?}",
            laptop.log
        );
        laptop.client(Doing::Paused);
        laptop.takes(AUTO, 12);
    }
}

#[test]
fn a_test_level_left_by_measuring_is_not_how_the_fans_were() {
    // The tray crashed while measuring: a test level, and what to put back
    // is on the disk.
    let yours = Setting::Levels(vec![30, 30]);
    for folds in [false, true] {
        let mut laptop = Laptop::new(Goal::Max, AfterFolding::Back, true);
        let memory = Memory {
            restore: Some(Restore::new(AppKind::Damx, yours.clone(), None, T)),
            ..Memory::default()
        };
        plan::save(&memory, &laptop.dir.path().join("state/fan-state.json")).unwrap();
        laptop.machine().by_hand((10, 10));
        laptop.crash();
        if folds {
            // Straight up, and back to yours afterwards.
            laptop.client(Doing::Folding);
            laptop.takes(MAX, 4);
            laptop.run(60);
            laptop.client(Doing::Paused);
        }
        laptop.takes((30, 30), 14);
        laptop.run(30);
        assert_eq!(laptop.worker.memory().restore, None);
    }
}

#[test]
fn a_max_of_your_own_is_yours_again_afterwards() {
    let mut laptop = Laptop::folding(Goal::Max, AfterFolding::Back, true);
    laptop.client(Doing::Paused);
    laptop.run(60);
    // The same level as the tray's, but set by you.
    laptop.machine().set_profile("performance");
    laptop.machine().by_hand(MAX);
    laptop.run(60);
    laptop.client(Doing::Folding);
    laptop.run(60);
    laptop.client(Doing::Paused);
    laptop.run(60);
    assert_eq!(laptop.machine().real, MAX, "{:?}", laptop.log);
    assert_eq!(laptop.line, FanLine::Nothing);
}

#[test]
fn damx_is_asked_only_as_often_as_needed() {
    // It writes every request to its log.
    let mut laptop = Laptop::new(Goal::Max, AfterFolding::Back, true);
    let asked = |laptop: &mut Laptop, seconds: i64| {
        let before = laptop.machine().reads;
        laptop.run(seconds);
        laptop.machine().reads - before
    };
    asked(&mut laptop, 60);
    assert_eq!(asked(&mut laptop, 600), 0, "nothing folds");
    laptop.client(Doing::Folding);
    asked(&mut laptop, 60);
    assert!(asked(&mut laptop, 600) <= 21, "the fans are up");
    laptop.machine().by_hand((60, 60));
    asked(&mut laptop, 60);
    assert_eq!(asked(&mut laptop, 600), 0, "they are yours");
}

#[test]
fn settings_show_what_is_wanted_said_and_real() {
    let mut laptop = Laptop::new(Goal::Max, AfterFolding::Auto, true);
    laptop.worker.set_watched(true);
    let now = |laptop: &mut Laptop, seconds: i64| {
        laptop.run(seconds);
        laptop.now_lines.clone()
    };
    let [cpu, gpu] = fans()
        .auto
        .map(|rpm| rpm::commas((rpm as u32 + 25) / 50 * 50));
    let real = format!("Real speed: CPU fan {cpu} RPM, GPU fan {gpu} RPM");
    assert_eq!(
        now(&mut laptop, 10),
        [
            "The tray wants: nothing: the client does not fold, or no setting turns the fans up",
            "DAMX says: automatic",
            real.as_str(),
        ]
    );
    // The firmware does not follow: that is what it shows.
    laptop.machine().ignored = 5;
    laptop.client(Doing::Folding);
    assert_eq!(
        now(&mut laptop, 60),
        [
            "The tray wants: Max (the client folds)",
            "DAMX says: Max",
            real.as_str(),
        ]
    );
    laptop.client(Doing::Paused);
    assert_eq!(
        now(&mut laptop, 12)[0],
        "The tray wants: the fans go back to automatic"
    );
    // DAMX stops, and answers again.
    laptop.run(60);
    laptop.machine().down = true;
    assert_eq!(
        now(&mut laptop, 14)[1],
        "DAMX says: nothing (DAMX's daemon is not running)"
    );
    laptop.machine().down = false;
    assert_eq!(now(&mut laptop, 14)[1], "DAMX says: automatic");
    // Nothing of that while the window is closed.
    laptop.worker.set_watched(false);
    assert_eq!(now(&mut laptop, 30), [""; 0]);
}

/// The debug log's lines about fans that should be up while nothing is sent.
#[test]
fn the_log_says_once_why_nothing_was_sent() {
    let why = |laptop: &Laptop| -> Vec<String> {
        let lines = laptop.log.iter();
        let lines = lines.filter_map(|line| line.split_once("nothing was sent"));
        lines.map(|(_, why)| why.to_string()).collect()
    };
    type Block = fn(&mut Laptop);
    let cases: [(&str, Block, &str); 6] = [
        ("nothing", |_| {}, ""),
        ("no DAMX", |l| l.machine().down = true, NOT_RUNNING),
        ("battery", |l| l.machine().plug(false), "on battery"),
        (
            "Quiet",
            |l| l.machine().set_profile("quiet"),
            "DAMX is in Quiet",
        ),
        ("refused", |l| l.machine().refused = 99, "Invalid argument"),
        (
            "the runner",
            |l| l.input.active = false,
            "logged-out runner",
        ),
    ];
    for (what, block, expected) in cases {
        for before in [true, false] {
            let mut laptop = Laptop::new(Goal::Max, AfterFolding::Auto, true);
            laptop.hears(|_| {});
            laptop.run(40);
            // In the way from the start, or while the fans are up.
            if before {
                block(&mut laptop);
            } else {
                laptop.client(Doing::Folding);
                laptop.run(60);
                block(&mut laptop);
            }
            laptop.input.doing = Some(Doing::Folding);
            laptop.worker.set_input(laptop.input.clone());
            laptop.run(4);
            assert_eq!(why(&laptop), [""; 0], "{what}: too early");
            laptop.run(300);
            let said = why(&laptop);
            // (Fans that are up already stay so without DAMX, too, and while
            // the runner has them.)
            let up = !before && ["no DAMX", "refused", "the runner"].contains(&what);
            if what == "nothing" || up {
                assert_eq!(said, [""; 0], "{what}, before {before}");
            } else {
                assert_eq!(said.len(), 1, "{what}, before {before}: {said:?}");
                assert!(said[0].contains(expected), "{what}: {said:?}");
            }
        }
    }
    // Your own change, and a tray that starts after it.
    let mut laptop = Laptop::folding(Goal::Max, AfterFolding::Auto, true);
    laptop.machine().by_hand((45, 45));
    laptop.run(120);
    assert_eq!(why(&laptop), [" for 6 s: you changed the fans"]);
    laptop.crash();
    laptop.run(60);
    assert_eq!(why(&laptop).len(), 2, "said again by the new tray");
    // The debug log is turned on only now: it gets the reason once, too.
    laptop.worker.log_started();
    laptop.run(2);
    assert_eq!(why(&laptop).len(), 3);
    laptop.run(300);
    assert_eq!(why(&laptop).len(), 3);
    // Nothing is in the way: nothing to say.
    let mut laptop = Laptop::folding(Goal::Max, AfterFolding::Auto, true);
    laptop.worker.log_started();
    laptop.run(300);
    assert_eq!(why(&laptop), [""; 0]);
}

/// A long time with everything happening at random moments, and a check every
/// second that the fans are right.
mod at_random {
    use super::*;

    /// Small and good enough (xorshift).
    struct Dice(u64);

    impl Dice {
        fn below(&mut self, n: u64) -> u64 {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            self.0 % n
        }
        /// Until the next event: some come close together.
        fn gap(&mut self) -> i64 {
            let most = if self.below(3) == 0 { 12 } else { 150 };
            self.below(most) as i64
        }
    }

    /// What the fans should be, worked out from what happened and nothing
    /// else: on purpose not with the tray's own rules (plan.rs).
    struct Judge {
        after: AfterFolding,
        /// "Fans while folding".
        general: (u8, u8),
        /// What the window open now wants; `None`: leave the fans alone.
        window: Option<Option<(u8, u8)>>,
        doing: Option<Doing>,
        /// A window ended and the client still finishes: nothing wanted.
        finishing_after_window: bool,
        plugged_in: bool,
        /// You changed the fans while the tray had them up.
        yours: bool,
        /// What the fans are, or go back to, when the tray leaves them alone.
        own: (u8, u8),
        /// Something else set them to automatic while the tray did not have
        /// them: then that is right too.
        or_auto: bool,
        /// The fans may be wrong until then, and why.
        excused: i64,
        why: &'static str,
        wrong_for: i64,
        longest: i64,
    }

    impl Judge {
        /// What is asked for while the client folds.
        fn goal(&self) -> Option<(u8, u8)> {
            let folding = matches!(self.doing, Some(Doing::Folding | Doing::Finishing));
            let goal = match self.window {
                Some(goal) => goal,
                None if self.finishing_after_window => None,
                None => Some(self.general),
            };
            goal.filter(|_| folding)
        }

        /// The tray has the fans up (or would, but for a quiet profile).
        fn held(&self) -> bool {
            self.goal().is_some() && self.plugged_in && !self.yours
        }

        /// Something else than you set the fans to automatic.
        fn now_automatic(&mut self) {
            self.or_auto |= !self.held();
        }

        fn excuse(&mut self, now: i64, seconds: i64, why: &'static str) {
            if now + seconds > self.excused {
                self.excused = now + seconds;
                self.why = why;
            }
        }
    }

    /// Runs for `hours`; the numbers of `seed` decide what happens.
    fn live(seed: u64, after: AfterFolding, resets: bool, measured: bool, hours: i64) -> i64 {
        let mut dice = Dice(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1);
        let goals = [
            (Goal::Max, MAX),
            (Goal::Percent(60), (60, 60)),
            (Goal::Rpm(rpm_at(70)), (70, 70)),
        ];
        // Without a table a level can only be checked once it was seen.
        let pick = |dice: &mut Dice| goals[if measured { dice.below(3) as usize } else { 0 }];
        let (goal, general) = pick(&mut dice);
        let mut laptop = Laptop::new(goal, after, measured);
        laptop.machine().profile_resets = resets;
        laptop.machine().tells = seed.is_multiple_of(2);
        let mut judge = Judge {
            after,
            general,
            window: None,
            doing: None,
            finishing_after_window: false,
            plugged_in: true,
            yours: false,
            own: AUTO,
            or_auto: false,
            excused: 0,
            why: "the start",
            wrong_for: 0,
            longest: 0,
        };
        let mut story: Vec<String> = Vec::new();
        let mut next_event = laptop.now + 5;
        let mut back_up_at: Option<i64> = None;
        let mut held = None;
        let mut last_fold = 0;
        let mut stopped_for = 0;
        let mut writes_before = 0;
        let mut window_was_open = false;
        let end = laptop.now + hours * 3600;
        while laptop.now < end {
            let quiet = |laptop: &Laptop| laptop.machine().profile == "quiet";
            let now = laptop.now;
            let number_before = laptop.machine().number;
            let writes = laptop.machine().writes.len();
            if back_up_at.is_some_and(|at| now >= at) {
                back_up_at = None;
                laptop.machine().down = false;
                laptop.machine().starts += 1;
                judge.excuse(now, ASK_AGAIN + 6, "DAMX is back");
            }
            if now >= next_event {
                next_event = now + 1 + dice.gap();
                let what = dice.below(20);
                let calm = now > judge.excused && back_up_at.is_none() && !quiet(&laptop);
                let words = match what {
                    // The client: Fold, Pause, Finish, gone.
                    0..=5 => {
                        let doing = [
                            Some(Doing::Folding),
                            Some(Doing::Folding),
                            Some(Doing::Paused),
                            Some(Doing::Paused),
                            Some(Doing::Finishing),
                            None,
                        ][what as usize];
                        // (Finish only means something while folding. And
                        // nobody can say whether your change still counts
                        // after a pause of about BACK_AFTER.)
                        let was = judge.doing;
                        let unclear =
                            judge.yours && (BACK_AFTER - 3..BACK_AFTER + 6).contains(&stopped_for);
                        let doing = match (was, doing) {
                            _ if unclear => was,
                            (Some(Doing::Folding), _) => doing,
                            (_, Some(Doing::Finishing)) => was,
                            _ => doing,
                        };
                        if doing != Some(Doing::Finishing) {
                            judge.finishing_after_window = false;
                        }
                        let stopped = !matches!(doing, Some(Doing::Folding | Doing::Finishing));
                        judge.doing = doing;
                        judge.excuse(now, if stopped { BACK_AFTER + 4 } else { 5 }, "the client");
                        laptop.hears(|input| input.doing = doing);
                        format!("client {doing:?}")
                    }
                    // A schedule's window opens or ends (with Finish or Pause).
                    6 | 7 => {
                        let open = judge.window.is_none();
                        let folds = matches!(judge.doing, Some(Doing::Folding | Doing::Finishing));
                        if open {
                            let (goal, levels) = pick(&mut dice);
                            let (fans, wanted) = match dice.below(4) {
                                0 => (ScheduleFans::Leave, None),
                                1 => (ScheduleFans::General, Some(judge.general)),
                                _ => (ScheduleFans::Goal(goal), Some(levels)),
                            };
                            judge.window = Some(wanted);
                            judge.finishing_after_window = false;
                            judge.doing = Some(Doing::Folding);
                            let until = Some(now + 9999);
                            let schedule = "Nights".to_string();
                            laptop.hears(|input| {
                                input.doing = Some(Doing::Folding);
                                input.window = Some(WindowNow {
                                    fans,
                                    until,
                                    schedule,
                                });
                            });
                        } else {
                            judge.window = None;
                            let doing = match dice.below(2) {
                                0 if folds => Doing::Finishing,
                                _ => Doing::Paused,
                            };
                            judge.finishing_after_window = doing == Doing::Finishing;
                            judge.doing = Some(doing);
                            laptop.hears(|input| {
                                input.doing = Some(doing);
                                input.window = None;
                            });
                        }
                        judge.excuse(now, 5, "a window");
                        format!("window {:?}, client {:?}", judge.window, judge.doing)
                    }
                    // A profile: another, the same again, or Quiet.
                    8..=10 => {
                        let was_quiet = quiet(&laptop);
                        let profile = ["performance", "balanced-performance", "quiet"][if what == 10
                            && dice.below(2) == 0
                        {
                            2
                        } else {
                            dice.below(2) as usize
                        }];
                        laptop.machine().set_profile(profile);
                        if profile == "quiet" || resets {
                            judge.now_automatic();
                        }
                        // Long enough to be seen: a plain file cannot tell
                        // of a write in between, as the real one does.
                        next_event = next_event.max(now + CHECK_EVERY + 1);
                        // The same one again shows in the speeds only.
                        judge.excuse(now, SPEED_EVERY + 8, "a profile");
                        format!("profile {profile} (was quiet: {was_quiet})")
                    }
                    // The charger; some drivers set an old level again.
                    11 | 12 => {
                        judge.plugged_in = !judge.plugged_in;
                        laptop.machine().plug(judge.plugged_in);
                        judge.excuse(now, 6, "the charger");
                        let old = laptop.machine().writes.last().copied();
                        let set_by_tray = held.is_some() && old == held && writes > writes_before;
                        if dice.below(2) == 0 && !quiet(&laptop) && set_by_tray {
                            laptop.run(2);
                            laptop.machine().by_hand(old.unwrap());
                            laptop.machine().failed += 1; // Like a write in vain.
                            // Just as they go back, it looks like fans that
                            // are slow to follow.
                            judge.excuse(now, DOWN_WITHIN + 6, "the driver's memory");
                        }
                        format!("plugged in: {}", judge.plugged_in)
                    }
                    // Asleep: the firmware may forget, and DAMX's number too.
                    13 => {
                        laptop.now += 60 + dice.below(4000) as i64;
                        let forgets = dice.below(3);
                        if forgets > 0 {
                            laptop.machine().real = AUTO;
                            judge.now_automatic();
                        }
                        if forgets > 1 {
                            laptop.machine().number = AUTO;
                        }
                        judge.excuse(laptop.now, 6, "sleep");
                        next_event = laptop.now + 1 + dice.below(60) as i64;
                        format!("slept, forgot {forgets}")
                    }
                    // DAMX restarts, maybe with its driver.
                    14 if back_up_at.is_none() => {
                        back_up_at = Some(now + 2 + dice.below(60) as i64);
                        laptop.machine().down = true;
                        if dice.below(2) == 0 {
                            laptop.machine().by_hand(AUTO);
                            judge.now_automatic();
                        }
                        format!("DAMX down until {}", back_up_at.unwrap() - T)
                    }
                    // A read inside DAMX fails, the firmware ignores writes,
                    // or DAMX refuses them.
                    15 => {
                        laptop.machine().blind = 1;
                        "blind".to_string()
                    }
                    16 => {
                        laptop.machine().ignored = 1 + dice.below(2) as u32;
                        "ignores".to_string()
                    }
                    17 => {
                        laptop.machine().refused = 1 + dice.below(2) as u32;
                        "refuses".to_string()
                    }
                    // You set the fans in DAMX (not in the middle of
                    // something else: then nobody can say who it was).
                    18 if calm => {
                        let levels = [(45, 45), (30, 80), AUTO][dice.below(3) as usize];
                        judge.yours |= judge.held();
                        judge.own = levels;
                        laptop.machine().by_hand(levels);
                        // Nothing else for a while, until that was seen.
                        next_event = now + READ_EVERY + DOWN_WITHIN + 5;
                        format!("you set {levels:?}")
                    }
                    // The tray crashes and starts again.
                    19 => {
                        laptop.now += dice.below(10) as i64;
                        laptop.crash();
                        judge.excuse(laptop.now, 6, "a new tray");
                        "the tray crashed".to_string()
                    }
                    _ => "nothing".to_string(),
                };
                story.push(format!("{:>6} s  {words}", now - T));
            }

            // What should they be now?
            let quiet = quiet(&laptop);
            // Your change counts until folding stops or the window ends; a
            // pause of a few seconds is no stop.
            let folds = matches!(judge.doing, Some(Doing::Folding | Doing::Finishing));
            if folds {
                last_fold = laptop.now;
            }
            stopped_for = laptop.now - last_fold;
            let over = judge.goal().is_none() && (folds || stopped_for > BACK_AFTER);
            if judge.yours && (over || laptop.input.window.is_none() && window_was_open) {
                judge.yours = false;
                if judge.after == AfterFolding::Auto {
                    judge.own = AUTO;
                    judge.excuse(laptop.now, 5, "your change is over");
                }
            }
            window_was_open = laptop.input.window.is_some();
            if held.is_none() {
                writes_before = writes;
            }
            let writes = laptop.machine().writes.len();
            if held.is_some() && !judge.held() && !judge.yours && writes == writes_before {
                judge.or_auto = true; // DAMX took nothing yet: both are right.
            } else if held.is_some() && !judge.held() && !judge.yours {
                // From now on they go back.
                judge.or_auto = quiet || number_before == AUTO;
                if judge.after == AfterFolding::Auto {
                    judge.own = AUTO;
                }
            }
            held = judge.goal().filter(|_| judge.held());
            // "How they were" is what DAMX said just before the first write.
            // (Unless that was still the tray's own level.)
            if held.is_some()
                && let Some(before) = laptop.machine().befores.get(writes_before)
                && !goals.iter().any(|(_, levels)| levels == before)
            {
                judge.own = *before;
                judge.or_auto = false;
            }
            let expected = held.filter(|_| !quiet).unwrap_or(judge.own);
            let expected = if quiet { AUTO } else { expected };
            let (number, real, trouble) = {
                let mut machine = laptop.machine();
                let trouble = std::mem::take(&mut machine.trouble);
                (machine.number, machine.real, trouble)
            };
            if trouble > 0 {
                let wait = DOWN_WITHIN + 4 + if trouble > 2 { KEEP_TRYING } else { 0 };
                judge.excuse(laptop.now, wait, "a write that did not take");
                // Never measured: three in vain and DAMX is believed, and
                // for a level of yours any change of speed is.
                let in_vain = trouble > 2 || judge.own != AUTO;
                judge.or_auto |= in_vain && !measured && held.is_none();
            }
            if back_up_at.is_some() {
                judge.excuse(laptop.now, 1, "DAMX is down");
            }
            // (A speed in RPM is steered to, around the measured level.)
            let near = expected == (70, 70) && (60..=80).contains(&real.0) && real.0 == real.1;
            let right =
                real == expected || near || (judge.or_auto && held.is_none() && real == AUTO);
            if right && held.is_none() && number == real && laptop.now > judge.excused {
                judge.own = real;
                judge.or_auto = false;
            }
            judge.wrong_for = if right { 0 } else { judge.wrong_for + 1 };
            judge.longest = judge.longest.max(judge.wrong_for);
            assert!(
                right || laptop.now <= judge.excused,
                "seed {seed}, {after:?}, resets {resets}, measured {measured}: at {} s the \
                 fans are {real:?}, not {expected:?} (last excuse: {}, until {})\n{}\n\n{}",
                laptop.now - T,
                judge.why,
                judge.excused - T,
                story[story.len().saturating_sub(12)..].join("\n"),
                laptop.log[laptop.log.len().saturating_sub(30)..].join("\n"),
            );
            laptop.run(1);
        }
        judge.longest
    }

    /// More seeds and hours with FAH_TRAY_LONG_TEST=<seeds>.
    fn all(after: AfterFolding, resets: bool) {
        let seeds = std::env::var("FAH_TRAY_LONG_TEST")
            .ok()
            .and_then(|seeds| seeds.parse().ok())
            .unwrap_or(5);
        for seed in 1..=seeds {
            for measured in [true, false] {
                live(seed, after, resets, measured, 5);
            }
        }
    }

    #[test]
    fn to_auto_with_profile_reset() {
        all(AfterFolding::Auto, true);
    }

    #[test]
    fn to_auto_without_profile_reset() {
        all(AfterFolding::Auto, false);
    }

    #[test]
    fn back_with_profile_reset() {
        all(AfterFolding::Back, true);
    }

    #[test]
    fn back_without_profile_reset() {
        all(AfterFolding::Back, false);
    }
}

/// What a second pair of eyes found: each of these once left the fans wrong,
/// or told you so for nothing.
mod found_later {
    use super::*;

    fn log(laptop: &Laptop) -> String {
        laptop.log.join("\n")
    }

    /// Folded once, long ago; now `general` is off and nothing folds.
    fn folded_before() -> Laptop {
        let mut laptop = Laptop::folding(Goal::Max, AfterFolding::Back, true);
        laptop.client(Doing::Paused);
        laptop.run(60);
        laptop.settings.general = None;
        let settings = laptop.settings.clone();
        laptop.worker.use_settings(settings, laptop.now);
        laptop.run(3600);
        laptop
    }

    #[test]
    fn your_own_max_is_not_the_driver_s() {
        let mut wrong = Vec::new();
        for what in ["charger", "sleep", "login", "leave window"] {
            let mut laptop = folded_before();
            if what == "leave window" {
                laptop.hears(|input| {
                    input.doing = Some(Doing::Folding);
                    input.window = Some(WindowNow {
                        fans: ScheduleFans::Leave,
                        until: None,
                        schedule: "Nights".to_string(),
                    });
                });
            }
            // For a game, in DAMX's window.
            laptop.machine().by_hand(MAX);
            laptop.run(600);
            match what {
                "sleep" => laptop.now += 3600,
                "login" => laptop.crash(),
                _ => laptop.machine().plug(false),
            }
            laptop.run(60);
            if laptop.machine().real != MAX {
                wrong.push(format!("{what}:\n{}", log(&laptop)));
            }
        }
        assert!(wrong.is_empty(), "{}", wrong.join("\n"));
    }

    #[test]
    fn fans_at_max_already_are_no_alarm() {
        let mut laptop = Laptop::new(Goal::Max, AfterFolding::Back, false);
        laptop.machine().by_hand(MAX);
        laptop.run(40);
        laptop.client(Doing::Folding);
        laptop.run(600);
        laptop.client(Doing::Paused);
        laptop.run(60);
        laptop.client(Doing::Folding);
        laptop.run(600);
        assert_eq!(laptop.notices, [], "{}", log(&laptop));
    }

    #[test]
    fn a_fan_connector_with_nothing_on_it_is_no_alarm() {
        let mut laptop = Laptop::new(Goal::Max, AfterFolding::Back, false);
        rpm::tests::set_rpm(&laptop.dir.path().join("hwmon"), 0, 3, 0);
        laptop.run(40);
        laptop.client(Doing::Folding);
        laptop.run(600);
        assert_eq!(laptop.notices, [], "{}", log(&laptop));
    }

    #[test]
    fn one_fan_on_automatic_before_is_no_alarm() {
        for before in [(50, 0), (0, 50)] {
            let mut laptop = Laptop::new(Goal::Max, AfterFolding::Back, true);
            laptop.machine().by_hand(before);
            laptop.run(40);
            laptop.client(Doing::Folding);
            laptop.takes(MAX, 0);
            laptop.run(60);
            laptop.client(Doing::Paused);
            laptop.run(1200);
            assert_eq!(laptop.machine().real, before);
            assert_eq!(laptop.notices, [], "{}", log(&laptop));
        }
    }

    #[test]
    fn your_level_after_a_refusal_stays() {
        // On the way up.
        let mut laptop = Laptop::new(Goal::Max, AfterFolding::Back, true);
        laptop.run(40);
        laptop.machine().refused = 3;
        laptop.client(Doing::Folding);
        laptop.run(30);
        assert_eq!(laptop.notices[0].title, "Fans not turned up");
        laptop.machine().by_hand((60, 60));
        laptop.run(600);
        assert_eq!(laptop.machine().real, (60, 60), "{}", log(&laptop));
    }

    #[test]
    fn your_level_after_a_refused_put_back_stays() {
        let mut laptop = Laptop::folding(Goal::Max, AfterFolding::Back, true);
        laptop.machine().refused = 3;
        laptop.client(Doing::Paused);
        laptop.run(40);
        assert_eq!(laptop.notices[0].title, "Fans not put back");
        laptop.machine().by_hand((45, 45));
        laptop.run(600);
        assert_eq!(laptop.machine().real, (45, 45), "{}", log(&laptop));
    }

    #[test]
    fn fans_that_got_slower_are_told_once_not_at_every_start() {
        let mut laptop = Laptop::new(Goal::Max, AfterFolding::Auto, true);
        let file = laptop.dir.path().join("state").join(rpm::TABLE_FILE);
        let mut table = rpm::load_table(&file).unwrap();
        for fan in &mut table.fans {
            // They reach 83% of that now.
            fan.max_mode_rpm = (fans().max[0] / 0.835) as u32;
        }
        rpm::save_table(&table, &file).unwrap();
        laptop.run(40);
        for _ in 0..6 {
            laptop.client(Doing::Folding);
            laptop.run(600);
            laptop.client(Doing::Paused);
            laptop.run(120);
        }
        assert_eq!(laptop.notices.len(), 1, "notifications in 72 minutes");
    }

    #[test]
    fn automatic_as_fast_as_the_target_is_no_alarm() {
        // A slow target, and a fast one on a laptop that is still warm.
        let (slow, fast) = (fans().auto[0] as u32, fans().hot[1] as u32 + 100);
        for (rpm, warm) in [(slow, false), (fast, true)] {
            let goal = Goal::Rpm(rpm);
            let mut laptop = Laptop::new(goal, AfterFolding::Auto, true);
            let temperature = laptop.dir.path().join("hwmon/hwmon0/temp1_input");
            std::fs::write(temperature, "76000\n").unwrap();
            laptop.run(40);
            laptop.client(Doing::Folding);
            laptop.run(120);
            laptop.machine().hot = warm;
            laptop.client(Doing::Paused);
            laptop.run(120);
            assert_eq!(laptop.machine().real, AUTO);
            assert_eq!(laptop.notices, [], "{goal:?}\n{}", log(&laptop));
        }
    }

    #[test]
    fn a_damx_that_cannot_read_for_half_a_minute_does_not_leave_the_fans_up() {
        for (before, blind_when) in [(AUTO, "folding"), ((30, 30), "stopping")] {
            let mut laptop = Laptop::new(Goal::Max, AfterFolding::Back, true);
            laptop.machine().by_hand(before);
            laptop.run(40);
            laptop.client(Doing::Folding);
            laptop.takes(MAX, 0);
            laptop.run(100);
            laptop.machine().blind = 15; // Up to 30 s of 0,0.
            if blind_when == "folding" {
                laptop.run(120);
            }
            laptop.client(Doing::Paused);
            laptop.run(3600);
            assert_eq!(
                laptop.machine().real,
                before,
                "{blind_when}\n{}",
                log(&laptop)
            );
        }
    }

    /// One run of the logged-out runner, as runner.rs does it, and the rest
    /// of its minute.
    fn logged_out(laptop: &mut Laptop) {
        let dir = laptop.dir.path().to_path_buf();
        laptop.worker = Laptop::tray(&dir, laptop.settings.clone(), Runs::LoggedOut);
        laptop.input = FanInput {
            doing: Some(Doing::Folding),
            window: None,
            active: true,
        };
        laptop.worker.set_input(laptop.input.clone());
        let start = laptop.now;
        laptop.check();
        while laptop.now < start + 60 {
            laptop.machine().second();
            laptop.now += 1;
            let since = laptop.now - start;
            if since % CHECK_EVERY == 0 && since <= 20 && laptop.worker.unfinished() {
                laptop.check();
            }
        }
    }

    #[test]
    fn a_reboot_or_a_new_damx_while_logged_out_is_not_your_change() {
        for away in [0, 45] {
            let mut laptop = Laptop::new(Goal::Max, AfterFolding::Back, true);
            for _ in 0..5 {
                logged_out(&mut laptop);
            }
            assert_eq!(laptop.machine().real, MAX);
            // A new DAMX (0 s), or a reboot: the driver starts at automatic.
            laptop.machine().by_hand(AUTO);
            laptop.machine().starts += 1;
            laptop.now += away;
            for _ in 0..30 {
                logged_out(&mut laptop);
            }
            assert_eq!(laptop.machine().real, MAX, "{away} s\n{}", log(&laptop));
        }
    }

    #[test]
    fn one_failed_read_does_not_hide_the_driver_s_old_level() {
        let mut laptop = Laptop::folding(Goal::Max, AfterFolding::Auto, true);
        laptop.client(Doing::Paused);
        laptop.run(60);
        laptop.machine().plug(false);
        laptop.run(60);
        laptop.machine().plug(true);
        laptop.run(3);
        laptop.machine().by_hand(MAX); // The driver does that.
        laptop.machine().blind = 1;
        laptop.run(600);
        assert_eq!(laptop.machine().real, AUTO, "{}", log(&laptop));
    }

    #[test]
    fn one_fan_that_stays_up_is_noticed() {
        let mut laptop = Laptop::new(Goal::Percent(99), AfterFolding::Auto, true);
        laptop.run(40);
        laptop.client(Doing::Folding);
        laptop.run(60);
        laptop.client(Doing::Paused);
        laptop.takes(AUTO, 14);
        // The firmware did it for the CPU fan only.
        laptop.machine().real = (0, 99);
        laptop.run(1200);
        assert_eq!(laptop.machine().real, AUTO, "{}", log(&laptop));
    }

    #[test]
    fn a_goal_that_changes_does_not_go_over_your_change() {
        let mut laptop = Laptop::folding(Goal::Max, AfterFolding::Back, true);
        laptop.machine().by_hand((45, 45));
        laptop.run(6);
        laptop.hears(|input| {
            input.window = Some(WindowNow {
                fans: ScheduleFans::Goal(Goal::Percent(60)),
                until: None,
                schedule: "Nights".to_string(),
            })
        });
        laptop.run(100);
        assert_eq!(laptop.machine().real, (45, 45), "{}", log(&laptop));
    }

    #[test]
    fn a_sensor_s_nonsense_is_not_learned_for_ever() {
        let mut laptop = Laptop::folding(Goal::Max, AfterFolding::Back, false);
        laptop.client(Doing::Paused);
        laptop.run(60);
        laptop.client(Doing::Folding);
        let hwmon = laptop.dir.path().join("hwmon");
        for second in 0..14 {
            laptop.machine().second();
            if second < 4 {
                rpm::tests::set_rpm(&hwmon, 0, 1, 65535);
                rpm::tests::set_rpm(&hwmon, 0, 2, 65535);
            }
            if second == 13 {
                rpm::tests::set_rpm(&hwmon, 0, 1, fans().max[0] as u32);
                rpm::tests::set_rpm(&hwmon, 0, 2, fans().max[1] as u32);
            }
            laptop.now += 1;
            if laptop.now % CHECK_EVERY == 0 {
                laptop.check();
            }
        }
        laptop.run(120);
        laptop.notices.clear();
        // The next day.
        laptop.client(Doing::Paused);
        laptop.run(60);
        laptop.client(Doing::Folding);
        laptop.run(120);
        assert_eq!(laptop.notices, []);
    }

    // HOT: nothing tested it (0, 80 and 200 all passed).
    #[test]
    fn hot_fans_that_do_not_slow_down_are_no_alarm_and_cool_ones_are() {
        for (degrees, notices) in [(88, 0), (45, 1)] {
            let goal = Goal::Rpm(fans().hot[1] as u32 + 100);
            let mut laptop = Laptop::new(goal, AfterFolding::Auto, true);
            let temperature = laptop.dir.path().join("hwmon/hwmon0/temp1_input");
            std::fs::write(temperature, format!("{degrees}000\n")).unwrap();
            laptop.run(40);
            laptop.client(Doing::Folding);
            laptop.run(120);
            if degrees > 80 {
                laptop.machine().hot = true; // About as fast by itself.
            } else {
                laptop.machine().ignored = 1000;
            }
            laptop.client(Doing::Paused);
            laptop.run(400);
            assert_eq!(laptop.notices.len(), notices, "{degrees}: {:?}", laptop.log);
        }
    }

    // Your own level is not the battery's.
    #[test]
    fn your_level_stays_on_battery() {
        let mut laptop = Laptop::folding(Goal::Max, AfterFolding::Auto, true);
        laptop.machine().by_hand((60, 60));
        laptop.run(60);
        laptop.machine().plug(false);
        laptop.run(120);
        assert_eq!(laptop.machine().real, (60, 60), "{:?}", laptop.log);
    }

    // The firmware does what it was sent for one fan only.
    #[test]
    fn a_level_that_only_one_fan_follows_is_sent_again() {
        let mut laptop = Laptop::new(Goal::Percent(60), AfterFolding::Auto, true);
        laptop.run(40);
        laptop.client(Doing::Folding);
        laptop.machine().real = (60, 0);
        laptop.takes((60, 60), UP_WITHIN + 4);
    }

    // One wrong reading is no reason to set the fans again.
    #[test]
    fn one_wrong_speed_is_ignored() {
        let mut laptop = Laptop::folding(Goal::Max, AfterFolding::Auto, true);
        let hwmon = laptop.dir.path().join("hwmon");
        for _ in 0..12 {
            rpm::tests::set_rpm(&hwmon, 0, 1, fans().auto[0] as u32);
            laptop.run(2);
            rpm::tests::set_rpm(&hwmon, 0, 1, fans().max[0] as u32);
            laptop.run(10);
        }
        assert_eq!(laptop.machine().writes.len(), 1, "{:?}", laptop.log);
    }
}
