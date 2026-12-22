//! The fan rules, as plain functions: what the fans should do now, and what
//! the tray must remember (`Memory`, saved as fan-state.json in the state
//! folder). Nothing here touches a fan; the fan thread and the logged-out
//! runner do (worker.rs).
//!
//! The rules:
//!
//! - **What is wanted.** Inside a schedule's window, the window's choice
//!   ("the general setting", Max, a speed, or leave the fans alone);
//!   outside, "Fans while folding". Either way only while the client folds.
//! - **Putting back.** When folding stops (a pause, auto-pause, a finish, the
//!   client stopping), the fans go back after BACK_AFTER seconds, so a very
//!   short pause does not make them flip back and forth. A window's fans go
//!   back at the window's end, even when Finish keeps folding past it; the
//!   general setting then waits until folding stops (or you press Fold
//!   again).
//! - **Where they go back to.** "To auto": the app's automatic mode, always,
//!   also when you changed the fans while folding. "Back to how they were":
//!   what the app was set to before the tray turned the fans up; but if you
//!   changed them meanwhile, they stay as you set them.
//! - **Your own changes** are left alone for as long as something wants the
//!   fans up, the same rule as for the cause.
//! - **Never on battery.** On battery the fans are not turned up, and fans
//!   the tray turned up go back at once; they go up again when the charger
//!   is back, if something still wants them up.
//! - **Quiet.** While DAMX is in its Quiet or Low-power profile the tray does
//!   not touch the fans.
//! - **A put-back stays remembered** until it worked, also across a crash,
//!   logout or reboot.

use serde::{Deserialize, Serialize};
use std::fs;
use std::io;
use std::path::Path;

use crate::fans::custom::CustomCommands;
use crate::fans::limits::{AFTER_WINDOW, BACK_AFTER, KEEP_TRYING, REFUSED_AGAIN, TRIES};
use crate::fans::{AfterFolding, AppKind, Goal, ScheduleFans, Setting};
use crate::scheduler::Doing;

/// The memory file's name, in the tray's state folder.
pub const MEMORY_FILE: &str = "fan-state.json";

/// The window open now, as the fan rules need it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WindowNow {
    pub fans: ScheduleFans,
    /// When it ends; `None` for a window that does not end within a week.
    pub until: Option<i64>,
    /// The schedule that decides the fans now.
    pub schedule: String,
}

/// What decides whether the fans are wanted up.
#[derive(Debug, Clone)]
pub struct Situation {
    /// Seconds since 1970.
    pub now: i64,
    /// What the client is doing; `None` while it is not running.
    pub doing: Option<Doing>,
    /// The schedule window open now, if any.
    pub window: Option<WindowNow>,
    /// "Fans while folding"; `None` for off.
    pub general: Option<Goal>,
    /// A gap longer than this since the last check counts as a sleep.
    pub gap: i64,
}

/// What the fans should do now.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Want {
    pub goal: Goal,
    /// When they go back (a window's end), if known.
    pub until: Option<i64>,
    /// The schedule that wants it; `None` for "Fans while folding".
    pub schedule: Option<String>,
}

/// What the tray has done to the fans and must remember, also across a
/// restart (fan-state.json).
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Memory {
    /// The tray has the fans up.
    pub held: Option<Held>,
    /// The fans must be put back; stays until that worked.
    pub restore: Option<Restore>,
    /// Put-backs for a fan app that is no longer the one in use (you
    /// switched apps, or auto-detect found another): each stays until its
    /// own app has put the fans back, and is never sent to another app.
    pub others: Vec<Restore>,
    /// The last time the tray had the fans up, after it ended: a driver
    /// that sets that level again by itself (some Acer models do when the
    /// charger changes) is noticed and put back.
    pub last: Option<Last>,
    /// Since when the client has not been folding; `None` while it folds.
    pub stopped_at: Option<i64>,
    /// A window was open at the last check.
    pub window_open: bool,
    /// A window ended and the client may still be finishing: the general
    /// setting waits.
    pub after_window: Option<AfterWindow>,
    /// You changed the fans yourself: left alone until nothing wants them.
    pub hands_off: bool,
    /// The speeds seen in the app's Max mode, for a laptop whose fans were
    /// never measured.
    pub max_rpm: Vec<u32>,
    /// The last check (seconds since 1970), to notice gaps (sleep).
    pub last_check: Option<i64>,
    /// Which run of the app's service answered last (`Reading::instance`):
    /// the logged-out runner starts anew every minute, and would otherwise
    /// take what a restarted service shows for your change.
    pub instance: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Held {
    pub app: AppKind,
    pub goal: Goal,
    /// What the app showed after the tray set it (while `pending`: what the
    /// tray is setting).
    pub set: Setting,
    /// What it was before; `None` if the app cannot say (then "auto").
    pub before: Option<Setting>,
    pub since: i64,
    /// Saved just before a write, cleared once the app has shown the
    /// result: still set after a crash, it means the fans may show
    /// anything between the old and the new level, none of it your change.
    #[serde(default)]
    pub pending: bool,
    /// The speeds the fans settled at with `set`; empty until then.
    #[serde(default)]
    pub rpm: Vec<u32>,
    /// The speeds just before the tray turned them up.
    #[serde(default)]
    pub ran: Vec<u32>,
    /// For custom commands: the commands that turned the fans up (they may
    /// be changed in the settings window before they are put back).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub custom: Option<CustomCommands>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Restore {
    pub app: AppKind,
    /// What to set.
    pub to: Setting,
    /// Only while the app still shows this (the tray's level); anything
    /// else means you changed the fans, and they are left alone. `None`:
    /// whatever it shows.
    pub only_if: Option<Setting>,
    /// How often the app refused it, or did not answer.
    pub attempts: u32,
    pub next_try: i64,
    /// You were told that it fails.
    pub told: bool,
    pub problem: Option<String>,
    /// The speeds the fans had under the tray: they are back once they have
    /// left them.
    #[serde(default)]
    pub from: Vec<u32>,
    /// For custom commands: the commands to put the fans back with.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub custom: Option<CustomCommands>,
}

impl Restore {
    /// A put-back to try now.
    pub fn new(app: AppKind, to: Setting, only_if: Option<Setting>, now: i64) -> Restore {
        Restore {
            app,
            to,
            only_if,
            attempts: 0,
            next_try: now,
            told: false,
            problem: None,
            from: Vec::new(),
            custom: None,
        }
    }

    /// A try failed: when to try again, and a notice once it keeps failing.
    pub fn failed(&mut self, problem: String, now: i64, app_name: &str) -> Option<Notice> {
        self.attempts += 1;
        let soon = self.attempts < TRIES;
        self.next_try = now + if soon { REFUSED_AGAIN } else { KEEP_TRYING };
        self.problem = Some(problem.clone());
        if soon || self.told {
            return None;
        }
        self.told = true;
        Some(Notice {
            title: "Fans not put back".to_string(),
            body: format!(
                "Putting the fans back failed: {problem}. They may still be turned up: open \
                 {app_name} and choose Auto. The tray keeps trying every {} minutes.",
                KEEP_TRYING / 60
            ),
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Last {
    pub app: AppKind,
    pub set: Setting,
    pub before: Option<Setting>,
    /// For custom commands: the commands that set it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub custom: Option<CustomCommands>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AfterWindow {
    pub ended: i64,
    /// The client showed Finish (or a pause) after the window ended.
    pub stop_seen: bool,
}

/// Something to tell you in a notification.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Notice {
    pub title: String,
    pub body: String,
}

fn folding(doing: Option<Doing>) -> bool {
    matches!(doing, Some(Doing::Folding | Doing::Finishing))
}

/// Notes the start of a check: the time, whether it came after a gap
/// (sleep), since when the client does not fold and whether a window just
/// ended. Returns true if there was a gap. Call once per check, before
/// `wanted`.
pub fn observe(memory: &mut Memory, situation: &Situation) -> bool {
    let now = situation.now;
    let gap = memory
        .last_check
        .is_some_and(|last| now - last > situation.gap || now < last);
    memory.last_check = Some(now);
    if folding(situation.doing) {
        memory.stopped_at = None;
    } else if memory.stopped_at.is_none() {
        memory.stopped_at = Some(now);
    }
    // A window ended: the general setting waits while the client finishes.
    if situation.window.is_some() {
        memory.after_window = None;
    } else if memory.window_open {
        memory.after_window = Some(AfterWindow {
            ended: now,
            stop_seen: false,
        });
        // Its fans go back at its end, also after a pause just before it.
        memory.stopped_at = memory.stopped_at.map(|_| now - BACK_AFTER);
    }
    memory.window_open = situation.window.is_some();
    if let Some(after) = memory.after_window.as_mut() {
        match situation.doing {
            // Folding stopped: the next folding is yours again.
            Some(Doing::Paused) | None => memory.after_window = None,
            Some(Doing::Finishing) => after.stop_seen = true,
            Some(Doing::Folding) => {
                // Fold pressed after Finish showed, or no Finish came.
                if after.stop_seen || now - after.ended >= AFTER_WINDOW {
                    memory.after_window = None;
                }
            }
        }
    }
    gap
}

/// What the fans should do now (ignoring the battery, Quiet and your own
/// changes, which the fan thread looks at): `None` if nothing wants them up.
pub fn wanted(memory: &Memory, situation: &Situation) -> Option<Want> {
    let (goal, until, schedule) = match &situation.window {
        Some(window) => {
            let goal = match window.fans {
                ScheduleFans::Leave => None,
                ScheduleFans::General => situation.general,
                ScheduleFans::Goal(goal) => Some(goal),
            };
            (goal?, window.until, Some(window.schedule.clone()))
        }
        None if memory.after_window.is_some() => return None,
        None => (situation.general?, None, None),
    };
    // Folding stopped a moment ago: fans that are up stay up a little while,
    // at the same goal. (Not after the clock was set back.)
    let just_stopped = memory.held.as_ref().is_some_and(|held| held.goal == goal)
        && memory
            .stopped_at
            .is_some_and(|at| (0..BACK_AFTER).contains(&(situation.now - at)));
    (folding(situation.doing) || just_stopped).then_some(Want {
        goal,
        until,
        schedule,
    })
}

/// Nothing wants the fans up any more (or the laptop runs on battery): what
/// the tray held becomes a put-back, or nothing if the fans are yours.
/// `speeds`: what they ran at under the tray, as far as known.
pub fn end_hold(memory: &mut Memory, after: AfterFolding, yours: bool, speeds: Vec<u32>, now: i64) {
    let Some(held) = memory.held.take() else {
        return;
    };
    let back = after == AfterFolding::Back;
    if back && yours {
        memory.last = None;
        return;
    }
    // "To auto" is for whatever the fans show. "Back" is only for the tray's
    // own level, unless that was never seen (a write cut short).
    let only_if = (back && !held.pending).then(|| held.set.clone());
    let mut restore = Restore::new(held.app, back_to(after, held.before.as_ref()), only_if, now);
    restore.custom = held.custom.clone();
    restore.from = speeds;
    memory.restore = Some(restore);
    memory.last = Some(Last {
        app: held.app,
        set: held.set,
        before: held.before,
        custom: held.custom,
    });
}

/// Where the fans go back to after a hold, by "After folding, fans go".
pub fn back_to(after: AfterFolding, before: Option<&Setting>) -> Setting {
    match after {
        AfterFolding::Auto => Setting::Auto,
        AfterFolding::Back => before.cloned().unwrap_or(Setting::Auto),
    }
}

/// Reads the memory file; a missing or unreadable one means nothing to
/// remember.
pub fn load(path: &Path) -> Memory {
    load_checked(path).unwrap_or_default()
}

/// Reads the memory file: an empty memory if there is none yet, or what is
/// wrong with one that is there but cannot be read.
pub fn load_checked(path: &Path) -> Result<Memory, String> {
    match fs::read_to_string(path) {
        Ok(text) => serde_json::from_str(&text).map_err(|error| error.to_string()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(Memory::default()),
        Err(error) => Err(error.to_string()),
    }
}

/// Writes the memory file (a temporary file first, then renamed).
pub fn save(memory: &Memory, path: &Path) -> io::Result<()> {
    if let Some(dir) = path.parent() {
        fs::create_dir_all(dir)?;
    }
    let text = serde_json::to_string_pretty(memory).map_err(io::Error::other)?;
    let temporary = path.with_extension("json.tmp");
    // On the disk before it replaces the old file, and the rename on the
    // disk before returning: what it says must survive a power cut.
    let mut file = fs::File::create(&temporary)?;
    io::Write::write_all(&mut file, (text + "\n").as_bytes())?;
    file.sync_all()?;
    fs::rename(&temporary, path)?;
    if let Some(dir) = path.parent() {
        fs::File::open(dir)?.sync_all()?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fans::damx::tests::tempdir::TempDir;
    use crate::fans::limits::{GAP, RUNNER_GAP};

    // What comes of these rules on a laptop is tested in sim.rs.

    const T: i64 = 1_800_000_000;
    const HALF: Goal = Goal::Percent(50);

    /// The rules, one check after the other.
    struct Rules {
        memory: Memory,
        situation: Situation,
    }

    impl Rules {
        /// "Fans while folding" is Max; paused, no window.
        fn new() -> Rules {
            Rules {
                memory: Memory::default(),
                situation: Situation {
                    now: T,
                    doing: Some(Doing::Paused),
                    window: None,
                    general: Some(Goal::Max),
                    gap: GAP,
                },
            }
        }

        fn window(&mut self, fans: Option<ScheduleFans>) {
            self.situation.window = fans.map(|fans| WindowNow {
                fans,
                until: Some(T + 3600),
                schedule: "Nights".to_string(),
            });
        }

        /// What is wanted `seconds` later, with the client at `doing`. What
        /// is wanted is held, as the fan thread does.
        fn after(&mut self, seconds: i64, doing: Option<Doing>) -> Option<Goal> {
            self.situation.now += seconds;
            self.situation.doing = doing;
            observe(&mut self.memory, &self.situation);
            let goal = wanted(&self.memory, &self.situation).map(|want| want.goal);
            self.memory.held = goal.map(|goal| held(goal, Setting::Max));
            goal
        }
    }

    fn held(goal: Goal, set: Setting) -> Held {
        Held {
            app: AppKind::Damx,
            goal,
            set,
            before: Some(Setting::Levels(vec![30, 30])),
            since: T,
            pending: false,
            rpm: vec![6000, 5800],
            ran: Vec::new(),
            custom: None,
        }
    }

    const PAUSED: Option<Doing> = Some(Doing::Paused);
    const FOLDING: Option<Doing> = Some(Doing::Folding);
    const FINISHING: Option<Doing> = Some(Doing::Finishing);

    #[test]
    fn up_while_the_client_folds_and_a_moment_after() {
        let mut rules = Rules::new();
        assert_eq!(rules.after(2, PAUSED), None);
        assert_eq!(rules.after(2, FOLDING), Some(Goal::Max));
        assert_eq!(rules.after(2, FINISHING), Some(Goal::Max));
        // A pause, or the client gone: a little longer, then back.
        for stopped in [PAUSED, None] {
            assert_eq!(rules.after(2, stopped), Some(Goal::Max));
            assert_eq!(rules.after(BACK_AFTER - 2, stopped), Some(Goal::Max));
            assert_eq!(rules.after(2, stopped), None);
            // Not up again by itself, whatever happens to the memory.
            assert_eq!(rules.after(2, stopped), None);
            assert_eq!(rules.after(2, FOLDING), Some(Goal::Max));
        }
        rules.situation.general = None;
        assert_eq!(rules.after(2, FOLDING), None);
    }

    #[test]
    fn a_stop_counts_from_its_start_also_after_a_restart() {
        // Folding stopped a minute ago, and that is on the disk: the tray
        // starts again and does not take it for a fresh stop.
        let mut rules = Rules::new();
        rules.after(2, FOLDING);
        rules.after(2, PAUSED);
        let text = serde_json::to_string(&rules.memory).unwrap();
        rules.memory = serde_json::from_str(&text).unwrap();
        assert_eq!(rules.after(60, PAUSED), None);
        // The clock set back does not hold them up either.
        rules.after(2, FOLDING);
        rules.after(2, PAUSED);
        assert_eq!(rules.after(-7200, PAUSED), None);
    }

    #[test]
    fn a_window_decides_while_it_is_open() {
        let mut rules = Rules::new();
        rules.window(Some(ScheduleFans::Goal(HALF)));
        assert_eq!(rules.after(2, FOLDING), Some(HALF));
        rules.window(Some(ScheduleFans::General));
        assert_eq!(rules.after(2, FOLDING), Some(Goal::Max));
        rules.window(Some(ScheduleFans::Leave));
        assert_eq!(rules.after(2, FOLDING), None);
    }

    #[test]
    fn after_a_window_the_general_setting_waits_until_folding_stops() {
        for window in [ScheduleFans::Goal(HALF), ScheduleFans::Leave] {
            let mut rules = Rules::new();
            rules.window(Some(window));
            rules.after(2, FOLDING);
            // It ends with Finish, which shows a moment later.
            rules.window(None);
            assert_eq!(rules.after(2, FOLDING), None);
            assert_eq!(rules.after(2, FINISHING), None);
            assert_eq!(rules.after(1800, FINISHING), None);
            // Fold pressed, or folding again after a stop: yours again.
            assert_eq!(rules.after(2, FOLDING), Some(Goal::Max));
            rules.window(Some(window));
            rules.after(2, FOLDING);
            rules.window(None);
            rules.after(2, FINISHING);
            rules.after(60, PAUSED);
            assert_eq!(rules.after(2, FOLDING), Some(Goal::Max));
            // It ends and no Finish comes: yours too, after a while.
            rules.window(Some(window));
            rules.after(2, FOLDING);
            rules.window(None);
            assert_eq!(rules.after(2, FOLDING), None);
            assert_eq!(rules.after(AFTER_WINDOW, FOLDING), Some(Goal::Max));
        }
    }

    #[test]
    fn a_window_that_ends_during_a_pause_ends_its_hold() {
        // Also if the general setting is the same: back at the window's end,
        // not a moment later.
        for window in [ScheduleFans::Goal(HALF), ScheduleFans::Goal(Goal::Max)] {
            let mut rules = Rules::new();
            rules.window(Some(window));
            rules.after(2, FOLDING);
            assert!(rules.after(2, PAUSED).is_some());
            rules.window(None);
            assert_eq!(rules.after(2, PAUSED), None);
        }
    }

    #[test]
    fn a_gap_between_checks_is_a_sleep() {
        let mut memory = Memory::default();
        let mut situation = Rules::new().situation;
        assert!(!observe(&mut memory, &situation));
        situation.now += 2;
        assert!(!observe(&mut memory, &situation));
        situation.now += 3600;
        assert!(observe(&mut memory, &situation));
        situation.now -= 100; // the clock set back
        assert!(observe(&mut memory, &situation));
        // The logged-out runner checks once a minute: that is no gap, two
        // missed runs are not either, a sleep is.
        situation.gap = RUNNER_GAP;
        for _ in 0..5 {
            situation.now += 60;
            assert!(!observe(&mut memory, &situation));
        }
        situation.now += 140;
        assert!(!observe(&mut memory, &situation));
        situation.now += 3600;
        assert!(observe(&mut memory, &situation));
    }

    #[test]
    fn where_the_fans_go_when_a_hold_ends() {
        let yours = Setting::Levels(vec![30, 30]);
        let end = |after, changed, pending| {
            let mut memory = Memory {
                held: Some(Held {
                    pending,
                    ..held(Goal::Max, Setting::Max)
                }),
                ..Memory::default()
            };
            end_hold(&mut memory, after, changed, Vec::new(), T);
            assert_eq!(memory.held, None);
            memory.restore.map(|restore| (restore.to, restore.only_if))
        };
        // To auto: always.
        for changed in [false, true] {
            assert_eq!(
                end(AfterFolding::Auto, changed, false),
                Some((Setting::Auto, None))
            );
        }
        // Back: only the tray's own level, never your change.
        assert_eq!(
            end(AfterFolding::Back, false, false),
            Some((yours.clone(), Some(Setting::Max)))
        );
        assert_eq!(end(AfterFolding::Back, true, false), None);
        // A write cut short: whatever they show.
        assert_eq!(end(AfterFolding::Back, false, true), Some((yours, None)));
    }

    #[test]
    fn a_put_back_the_app_refuses_is_told_once_and_kept() {
        let mut restore = Restore::new(AppKind::Damx, Setting::Auto, None, T);
        let mut now = T;
        let mut told = Vec::new();
        let mut waits = Vec::new();
        for _ in 0..5 {
            told.extend(restore.failed("Invalid argument".to_string(), now, "DAMX"));
            waits.push(restore.next_try - now);
            now = restore.next_try;
        }
        assert_eq!(
            waits,
            [
                REFUSED_AGAIN,
                REFUSED_AGAIN,
                KEEP_TRYING,
                KEEP_TRYING,
                KEEP_TRYING
            ]
        );
        assert_eq!(told.len(), 1);
        assert!(
            told[0].body.contains("open DAMX and choose Auto"),
            "{told:?}"
        );
    }

    #[test]
    fn the_memory_file() {
        let dir = TempDir::new();
        let path = dir.path().join("state").join(MEMORY_FILE);
        assert_eq!(load(&path), Memory::default());
        let memory = Memory {
            held: Some(held(Goal::Rpm(3500), Setting::Levels(vec![60, 60]))),
            restore: Some(Restore::new(AppKind::Damx, Setting::Auto, None, T)),
            max_rpm: vec![6100, 5900],
            ..Memory::default()
        };
        save(&memory, &path).unwrap();
        assert_eq!(load_checked(&path), Ok(memory));
        fs::write(&path, "{\"held\": oops").unwrap();
        assert!(load_checked(&path).is_err());
    }

    #[test]
    fn a_memory_file_of_version_0_5_0_still_says_what_to_put_back() {
        let old = r#"{
            "held": {"app": "damx", "goal": "max", "set": "max",
                "before": {"levels": [30, 30]}, "since": 1800000000, "pending": false},
            "restore": null, "others": [], "last": null,
            "folding_seen": 1800000000, "window_open": false, "after_window": null,
            "before_next": null, "hands_off": false, "settle_until": null, "reconcile_due": false,
            "last_check": 1800000000}"#;
        let memory: Memory = serde_json::from_str(old).unwrap();
        let held = memory.held.unwrap();
        assert_eq!(held.set, Setting::Max);
        assert_eq!(held.before, Some(Setting::Levels(vec![30, 30])));
    }
}
