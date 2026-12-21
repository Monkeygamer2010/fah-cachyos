//! The fan rules, as plain functions: what the fans should do now, and what
//! to do about it. They read and change a `Memory` (saved in the state
//! folder, fan-state.json) and never touch a fan themselves; the fan thread
//! (worker.rs) and the logged-out runner carry out what they decide.
//!
//! The rules:
//!
//! - **What is wanted.** Inside a schedule's window, the window's choice
//!   ("the general setting", Max, a speed, or leave the fans alone);
//!   outside, "Fans while folding". Either way only while the client folds:
//!   the fans go up when folding starts.
//! - **Putting back.** When folding stops (a pause, auto-pause, the client
//!   stopping), the fans go back after DELAY, so a short pause does not
//!   make them flip back and forth. A window's fans go back at the window's
//!   end time, even when Finish keeps folding past it; the general setting
//!   then waits until folding stops (or you press Fold again).
//! - **Where they go back to.** "Back to how they were": what the app was
//!   set to before the tray turned the fans up, read and remembered first.
//!   "To auto": the app's automatic mode.
//! - **Your own changes win.** If the app shows something other than what
//!   the tray set, you changed the fans: the tray leaves them alone (and
//!   does not put them back) until nothing wants them up any more, the same
//!   rule as for the cause. Except in the first SETTLE seconds after the
//!   laptop wakes from sleep, the charger is plugged in or out, the fan
//!   app's service restarts, or the tray starts: what is seen then is not
//!   you. After those seconds the tray checks again: it sets its level once
//!   more if something still wants the fans up, or puts the fans back if
//!   nothing does but they show the tray's level.
//! - **Never on battery.** On battery the fans are not turned up, and fans
//!   the tray turned up go back at once; they go up again when the charger
//!   is back, if something still wants them up.
//! - **Hold off.** When the app says the fans must stay quiet (DAMX in its
//!   Quiet or Low-power profile, where its own window hides Max and manual
//!   control), the fans are not turned up. A switch to Quiet while the tray
//!   has them up counts as your change.
//! - **A put-back that fails** is tried RETRIES_SOON times in all, RETRY_SOON
//!   seconds apart; then you are told, and it is tried every RETRY_LATER
//!   seconds. It stays remembered until it works, also across a crash,
//!   logout or reboot.

use serde::{Deserialize, Serialize};
use std::fs;
use std::io;
use std::path::Path;

use crate::fans::custom::CustomCommands;
use crate::fans::{AfterFolding, AppKind, Goal, Reading, ScheduleFans, Setting};
use crate::scheduler::Doing;

/// The memory file's name, in the tray's state folder.
pub const MEMORY_FILE: &str = "fan-state.json";

/// How long the fans stay up after folding stops, so that a short pause
/// or auto-pause does not make them flip back and forth.
pub const DELAY: i64 = 60;

/// How long after a wake, a charger change, a restart of the fan app or
/// the tray's start what the app shows is not taken as your change.
pub const SETTLE: i64 = 20;

/// After a window ends while the client goes on folding without ever
/// showing Finish (the window was edited away), the general setting
/// applies again after this long.
pub const AFTER_WINDOW: i64 = 60;

/// A put-back that fails: tried this many times in all, this far apart,
/// then you are told and it is tried every RETRY_LATER seconds.
pub const RETRIES_SOON: u32 = 3;
pub const RETRY_SOON: i64 = 5;
pub const RETRY_LATER: i64 = 120;

/// While the tray has the fans up, it reads the app this often to see
/// whether you changed them. (DAMX writes every request to its log, so not
/// more often.)
pub const READ_EVERY: i64 = 30;

/// A gap this long between two of the tray's checks (every 2 seconds)
/// means the computer was asleep (or the clock was changed): treated like
/// a wake.
pub const GAP: i64 = 20;

/// The same for the logged-out runner, which checks once a minute: a gap
/// longer than two missed runs.
pub const RUNNER_GAP: i64 = 150;

/// The window open now, as the fan rules need it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WindowNow {
    pub fans: ScheduleFans,
    /// When it ends; `None` for a window that does not end within a week.
    pub until: Option<i64>,
    /// The schedule that decides the fans now.
    pub schedule: String,
}

/// Everything a check looks at besides the memory.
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
    pub after: AfterFolding,
    pub on_battery: bool,
    /// Woke from sleep, the charger changed, the app's service restarted
    /// or the tray just started.
    pub disturbed: bool,
    /// A gap longer than this since the last check counts as a wake: GAP
    /// for the tray, RUNNER_GAP for the logged-out runner.
    pub gap: i64,
    /// The waiting put-back is for somewhere the app does not show now
    /// (another asusctl profile than the one it puts back).
    pub put_back_elsewhere: bool,
    /// The goal wanted now cannot be set: a speed in RPM, but the fan
    /// speeds were not measured.
    pub goal_unmeasured: bool,
}

/// Who wants the fans up.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum By {
    Schedule(String),
    /// "Fans while folding".
    Folding,
}

/// What the fans should do now.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Want {
    pub goal: Goal,
    /// When they go back (a window's end), if known.
    pub until: Option<i64>,
    pub by: By,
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
    /// that sets that level again by itself (some Acer models do on
    /// plug-in) is noticed and put back.
    pub last: Option<Last>,
    /// What to put back when the fans go up again before a put-back was
    /// done (taken from that put-back).
    pub before_next: Option<Setting>,
    /// When the client was last seen folding.
    pub folding_seen: Option<i64>,
    /// A window was open at the last check.
    pub window_open: bool,
    /// A window ended and the client may still be finishing: the general
    /// setting waits.
    pub after_window: Option<AfterWindow>,
    /// You changed the fans yourself: left alone until nothing wants them.
    pub hands_off: bool,
    /// Until then, what the app shows is not taken as your change.
    pub settle_until: Option<i64>,
    /// Check once more when settling is over.
    pub reconcile_due: bool,
    /// The last check (seconds since 1970), to notice gaps (sleep).
    pub last_check: Option<i64>,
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
    /// else means you changed the fans, and they are left alone.
    pub only_if: Option<Setting>,
    pub attempts: u32,
    pub next_try: i64,
    /// You were told that it fails.
    pub told: bool,
    pub problem: Option<String>,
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
            custom: None,
        }
    }
}

/// Where the fans go back to after a hold, by "After folding, fans go".
pub fn back_to(after: AfterFolding, before: Option<&Setting>) -> Setting {
    match after {
        AfterFolding::Auto => Setting::Auto,
        AfterFolding::Back => before.cloned().unwrap_or(Setting::Auto),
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

/// What to do now.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Action {
    /// Turn the fans up: read what they are first (`before_for_raise`),
    /// set the goal, and record it with `raised`.
    Raise(Goal),
    /// Already up: change to another goal (a window with another choice).
    Change(Goal),
    /// Set the tray's level once more (after a wake or a restart).
    Reapply,
    /// Put the fans back as `memory.restore` says; report with
    /// `restore_result`.
    Restore,
}

/// What a check decided: actions, and lines for the debug log.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Outcome {
    pub actions: Vec<Action>,
    pub log: Vec<String>,
    /// This is the check right after settling (a wake, a plug change, a
    /// restart): `before_for_raise` may use the tray's last hold.
    pub reconciling: bool,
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
/// (sleep), what the client does and whether a window just ended. Returns
/// true if there was a gap. Call once per check, before `wanted`.
pub fn observe(memory: &mut Memory, situation: &Situation) -> bool {
    let now = situation.now;
    let gap = memory
        .last_check
        .is_some_and(|last| now - last > situation.gap || now < last);
    memory.last_check = Some(now);
    if folding(situation.doing) {
        memory.folding_seen = Some(now);
    }
    // A window ended: the general setting waits while the client finishes.
    if situation.window.is_some() {
        memory.after_window = None;
    } else if memory.window_open {
        memory.after_window = Some(AfterWindow {
            ended: now,
            stop_seen: false,
        });
    }
    // A window ended while the client was not folding (a pause just
    // before its end): its fans go back at its end, not a minute later.
    if memory.window_open && situation.window.is_none() && !folding(situation.doing) {
        memory.folding_seen = None;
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

/// What the fans should do now (ignoring the battery, which `decide`
/// handles): `None` if nothing wants them up.
pub fn wanted(memory: &Memory, situation: &Situation) -> Option<Want> {
    let (goal, until, by) = match &situation.window {
        Some(window) => {
            let goal = match window.fans {
                ScheduleFans::Leave => None,
                ScheduleFans::General => situation.general,
                ScheduleFans::Goal(goal) => Some(goal),
            };
            (goal?, window.until, By::Schedule(window.schedule.clone()))
        }
        None if memory.after_window.is_some() => return None,
        None => (situation.general?, None, By::Folding),
    };
    let up = folding(situation.doing)
        // Folding stopped a moment ago: fans that are up stay up a while,
        // at the same goal. (A window that ends meanwhile does not hand
        // over to the general setting: its fans go back.)
        || (memory.held.as_ref().is_some_and(|held| held.goal == goal)
            && memory
                .folding_seen
                // (Not after the clock was set back.)
                .is_some_and(|seen| (0..DELAY).contains(&(situation.now - seen))));
    up.then_some(Want { goal, until, by })
}

/// True if the app should be read at this check: to raise, to put back, to
/// check again after settling, or (every READ_EVERY seconds) to see
/// whether you changed the fans.
pub fn needs_reading(
    memory: &Memory,
    want: Option<&Want>,
    now: i64,
    last_read: Option<i64>,
) -> bool {
    let due = last_read.is_none_or(|read| now - read >= READ_EVERY);
    let settling = memory.settle_until.is_some_and(|until| now < until);
    let reconcile = memory.reconcile_due && !settling;
    let restore_due = memory
        .restore
        .as_ref()
        .is_some_and(|restore| now >= restore.next_try);
    match &memory.held {
        Some(_) => due || reconcile || want.is_none(),
        None => {
            restore_due
                || reconcile
                || (want.is_some() && !memory.hands_off && !settling && memory.restore.is_none())
                || (due && want.is_some() && memory.restore.is_some())
        }
    }
}

/// Decides what to do. `reading` is what the app said at this check:
/// `None` if it was not asked, `Some(Err)` if it could not be asked. `same`
/// compares two readings the way the app needs (FanApp::same).
pub fn decide(
    memory: &mut Memory,
    situation: &Situation,
    want: Option<&Want>,
    reading: Option<&Result<Reading, String>>,
    same: &dyn Fn(&Setting, &Setting) -> bool,
) -> Outcome {
    let now = situation.now;
    let mut outcome = Outcome::default();
    if situation.disturbed {
        memory.settle_until = Some(now + SETTLE);
        memory.reconcile_due = true;
    }
    // A write that was not confirmed (the tray stopped halfway): what the
    // fans show is not yours; set the tray's level once more.
    if memory.held.as_ref().is_some_and(|held| held.pending) {
        memory.reconcile_due = true;
    }
    let settling = memory.settle_until.is_some_and(|until| now < until);
    outcome.reconciling = memory.reconcile_due && !settling;
    let read = match reading {
        Some(Ok(reading)) => Some(reading),
        _ => None,
    };
    let held_off = read.and_then(|reading| reading.hold_off.clone());

    // A hold ends: on battery, or nothing wants the fans up any more.
    if let Some(held) = memory.held.clone()
        && (situation.on_battery || want.is_none())
    {
        let to = match situation.after {
            AfterFolding::Auto => Setting::Auto,
            AfterFolding::Back => held.before.clone().unwrap_or(Setting::Auto),
        };
        outcome.log.push(format!(
            "putting the fans back ({}): {to:?}",
            if situation.on_battery {
                "on battery"
            } else {
                "nothing wants them up"
            }
        ));
        // Unconditional while the fans may show something else than the
        // tray's level without you having changed them: a put-back left by
        // measuring (a test level), or a write that was not confirmed.
        let only_if = match &memory.restore {
            Some(pending) if pending.only_if.is_none() => None,
            _ if held.pending => None,
            _ => Some(held.set.clone()),
        };
        let mut restore = Restore::new(held.app, to, only_if, now);
        restore.custom = held.custom.clone();
        memory.restore = Some(restore);
        memory.last = Some(Last {
            app: held.app,
            set: held.set,
            before: held.before,
            custom: held.custom,
        });
        memory.held = None;
    }

    // You changed the fans while the tray had them up: hands off. A
    // different level counts only after settling (the check right after it
    // sets the tray's level once more instead), and not while a put-back
    // without a condition waits (measuring's, or one cut short: the fans
    // may show a test or half-set level, not yours); Quiet always counts:
    // it is your choice of profile, and the fans must stay quiet in it.
    let unsure = memory
        .restore
        .as_ref()
        .is_some_and(|restore| restore.only_if.is_none());
    if let (Some(held), Some(reading)) = (&memory.held, read)
        && ((!held.pending && !unsure) || reading.hold_off.is_some())
    {
        let different = reading
            .setting
            .as_ref()
            .is_some_and(|setting| !same(setting, &held.set));
        let changed =
            reading.hold_off.is_some() || (different && !settling && !memory.reconcile_due);
        if changed {
            outcome.log.push(format!(
                "you changed the fans ({:?}{}): leaving them alone",
                reading.setting,
                reading
                    .hold_off
                    .as_ref()
                    .map(|why| format!(", {why}"))
                    .unwrap_or_default()
            ));
            // A put-back without a condition that waits (measuring's) would
            // put back the tray's own level, which nothing wants now: it
            // puts back what was there before the tray, once it can.
            if unsure && let Some(restore) = memory.restore.as_mut() {
                restore.to = match situation.after {
                    AfterFolding::Auto => Setting::Auto,
                    AfterFolding::Back => held.before.clone().unwrap_or(Setting::Auto),
                };
            }
            memory.held = None;
            memory.last = None;
            memory.hands_off = true;
        }
    }

    // Still up: follow the goal, and set the level once more after a wake.
    // (Not while a put-back waits, as one left by measuring does: it goes
    // first, then the goal is set.)
    if let (Some(held), Some(want)) = (&memory.held, want)
        && held_off.is_none()
        && memory.restore.is_none()
    {
        if want.goal != held.goal {
            outcome.actions.push(Action::Change(want.goal));
        } else if memory.reconcile_due && !settling {
            outcome.log.push(
                "setting the fans again after a wake, a plug change or a restart".to_string(),
            );
            outcome.actions.push(Action::Reapply);
        }
    }

    // A put-back that is waiting.
    if let Some(restore) = memory.restore.clone() {
        // Not one without a condition (measuring's, or one interrupted
        // halfway): the fans may be at a test or half-set level, and the
        // goal may not be possible (a speed without a table); put back
        // first.
        // Nor one for somewhere else than the app shows now (another
        // profile): ending it would raise this one on the other's saved
        // state, with this one's own never saved; it goes first. And only
        // on a reading of this check, which says where the app is now.
        // Nor while the goal cannot be set (a speed without a table): the
        // fans would stay up with nothing left to put them back.
        let wanted_again = want.is_some()
            && !situation.on_battery
            && held_off.is_none()
            && restore.only_if.is_some()
            && !situation.put_back_elsewhere
            && !situation.goal_unmeasured
            && read.is_some();
        if wanted_again && !memory.hands_off {
            // Up again before it was done: what it would have put back is
            // what to put back later. (While the tray still holds them, a
            // put-back left by measuring only ends: the hold's own `before`
            // stays what goes back.)
            outcome
                .log
                .push("the fans are wanted up again: no put-back".to_string());
            if memory.held.is_none() {
                memory.before_next = Some(restore.to);
            }
            memory.restore = None;
        } else if now >= restore.next_try {
            let changed = match (
                &restore.only_if,
                read.and_then(|reading| reading.setting.as_ref()),
            ) {
                (Some(only_if), Some(setting)) => !same(setting, only_if),
                _ => false,
            };
            if changed {
                outcome
                    .log
                    .push("you changed the fans meanwhile: not putting them back".to_string());
                memory.restore = None;
            } else if held_off.is_none() {
                outcome.actions.push(Action::Restore);
            } else if let Some(restore) = memory.restore.as_mut() {
                // Not while the app holds them quiet: nothing is written
                // then. It waits, and is looked at again later.
                restore.next_try = now + READ_EVERY;
            }
        }
    }

    // After a wake, a plug change or a restart: the app shows the tray's
    // old level again although nothing wants it (a driver that set it
    // again): put the fans back.
    if memory.held.is_none()
        && memory.restore.is_none()
        && memory.reconcile_due
        && !settling
        && want.is_none()
        && let (Some(last), Some(setting)) = (
            &memory.last,
            read.and_then(|reading| reading.setting.as_ref()),
        )
        && same(setting, &last.set)
    {
        outcome
            .log
            .push("the fans show the tray's old level again: putting them back".to_string());
        let to = match situation.after {
            AfterFolding::Auto => Setting::Auto,
            AfterFolding::Back => last.before.clone().unwrap_or(Setting::Auto),
        };
        let mut restore = Restore::new(last.app, to, Some(last.set.clone()), now);
        restore.custom = last.custom.clone();
        memory.restore = Some(restore);
        outcome.actions.push(Action::Restore);
    }

    // Turn the fans up.
    if memory.held.is_none()
        && memory.restore.is_none()
        && !memory.hands_off
        && !settling
        && !situation.on_battery
        && held_off.is_none()
        && let (Some(want), Some(_)) = (want, read)
    {
        outcome.actions.push(Action::Raise(want.goal));
    }

    if want.is_none() {
        memory.hands_off = false;
    }
    if !settling {
        memory.reconcile_due = false;
    }
    outcome
}

/// What to put back after the fans go up now, given what the app shows:
/// a put-back that was not done yet; or, at the check right after a wake,
/// a plug change or a restart (`reconciling`), when the app still shows
/// the tray's old level (a driver set it again), what was there before
/// that; or else what the app shows. (At any other time a level that
/// matches the old one is yours.)
pub fn before_for_raise(
    memory: &Memory,
    reading: &Reading,
    same: &dyn Fn(&Setting, &Setting) -> bool,
    reconciling: bool,
) -> Option<Setting> {
    if let Some(before) = &memory.before_next {
        return Some(before.clone());
    }
    if let (true, Some(last), Some(setting)) = (reconciling, &memory.last, &reading.setting)
        && same(setting, &last.set)
    {
        return last.before.clone();
    }
    reading.setting.clone()
}

/// The fans went up to `goal`: the app now shows `set`.
pub fn raised(
    memory: &mut Memory,
    app: AppKind,
    goal: Goal,
    set: Setting,
    before: Option<Setting>,
    now: i64,
) {
    memory.held = Some(Held {
        app,
        goal,
        set,
        before,
        since: now,
        pending: false,
        custom: None,
    });
    memory.before_next = None;
    memory.last = None;
}

/// The tray set the fans again while holding them (another goal, once more
/// after a wake, or an RPM correction): the app now shows `set`.
pub fn set_again(memory: &mut Memory, goal: Goal, set: Setting) {
    if let Some(held) = memory.held.as_mut() {
        held.goal = goal;
        held.set = set;
        held.pending = false;
    }
}

/// A put-back was tried. Returns a notice when you should be told that it
/// keeps failing.
pub fn restore_result(
    memory: &mut Memory,
    result: Result<(), String>,
    now: i64,
    app_name: &str,
) -> Option<Notice> {
    let restore = memory.restore.as_mut()?;
    let (done, notice) = tried(restore, result, now, app_name);
    if done {
        memory.restore = None;
    }
    notice
}

/// A put-back was tried: true if it is done; and a notice when you should
/// be told that it keeps failing.
pub fn tried(
    restore: &mut Restore,
    result: Result<(), String>,
    now: i64,
    app_name: &str,
) -> (bool, Option<Notice>) {
    match result {
        Ok(()) => (true, None),
        Err(problem) => {
            restore.attempts += 1;
            restore.next_try = now
                + if restore.attempts < RETRIES_SOON {
                    RETRY_SOON
                } else {
                    RETRY_LATER
                };
            restore.problem = Some(problem.clone());
            if restore.attempts >= RETRIES_SOON && !restore.told {
                restore.told = true;
                return (
                    false,
                    Some(Notice {
                        title: "Fans not put back".to_string(),
                        body: format!(
                            "Putting the fans back failed: {problem}. They may still be turned \
                             up: open {app_name} and choose Auto. The tray keeps trying every \
                             {} minutes.",
                            RETRY_LATER / 60
                        ),
                    }),
                );
            }
            (false, None)
        }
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

    const MAX: Goal = Goal::Max;
    const RPM: Goal = Goal::Rpm(6000);
    const T: i64 = 1_800_000_000;

    /// A pretend fan app: what it is set to, and whether it holds the fans
    /// quiet. The test plays the fan thread: it reads, decides and carries
    /// out what was decided, like worker.rs.
    struct Laptop {
        memory: Memory,
        setting: Setting,
        hold_off: Option<String>,
        /// The app cannot be reached, or put-backs fail.
        unreachable: bool,
        failing_restores: u32,
        notices: Vec<Notice>,
        /// Everything set, in order.
        sets: Vec<Setting>,
        situation: Situation,
        last_read: Option<i64>,
    }

    impl Laptop {
        fn new() -> Laptop {
            Laptop {
                memory: Memory::default(),
                setting: Setting::Auto,
                hold_off: None,
                unreachable: false,
                failing_restores: 0,
                notices: Vec::new(),
                sets: Vec::new(),
                situation: Situation {
                    now: T,
                    doing: Some(Doing::Paused),
                    window: None,
                    general: None,
                    after: AfterFolding::Back,
                    on_battery: false,
                    disturbed: false,
                    gap: GAP,
                    put_back_elsewhere: false,
                    goal_unmeasured: false,
                },
                last_read: None,
            }
        }

        /// The level the tray sets for a goal (no RPM table needed here).
        fn setting_for(goal: Goal) -> Setting {
            match goal {
                Goal::Max => Setting::Max,
                Goal::Rpm(rpm) => Setting::Levels(vec![(rpm / 100) as u8, (rpm / 100) as u8]),
                Goal::Percent(percent) => Setting::Levels(vec![percent, percent]),
            }
        }

        fn reading(&self) -> Result<Reading, String> {
            if self.unreachable {
                return Err("DAMX's daemon is not running".to_string());
            }
            Ok(Reading {
                setting: Some(self.setting.clone()),
                hold_off: self.hold_off.clone(),
                ..Reading::default()
            })
        }

        /// One check, `seconds` after the last, as the fan thread does it.
        fn check_after(&mut self, seconds: i64) {
            self.situation.now += seconds;
            let gap = observe(&mut self.memory, &self.situation);
            self.situation.disturbed |= gap;
            let want = wanted(&self.memory, &self.situation);
            let reading = needs_reading(
                &self.memory,
                want.as_ref(),
                self.situation.now,
                self.last_read,
            )
            .then(|| self.reading());
            if reading.is_some() {
                self.last_read = Some(self.situation.now);
            }
            let same = |a: &Setting, b: &Setting| a == b;
            let outcome = decide(
                &mut self.memory,
                &self.situation,
                want.as_ref(),
                reading.as_ref(),
                &same,
            );
            self.situation.disturbed = false;
            for action in outcome.actions {
                match action {
                    Action::Raise(goal) => {
                        let Some(Ok(reading)) = &reading else {
                            panic!("raise without a reading")
                        };
                        let before =
                            before_for_raise(&self.memory, reading, &same, outcome.reconciling);
                        self.set(Laptop::setting_for(goal));
                        let set = self.setting.clone();
                        raised(
                            &mut self.memory,
                            AppKind::Damx,
                            goal,
                            set,
                            before,
                            self.situation.now,
                        );
                    }
                    Action::Change(goal) => {
                        self.set(Laptop::setting_for(goal));
                        let set = self.setting.clone();
                        set_again(&mut self.memory, goal, set);
                    }
                    Action::Reapply => {
                        let set = self.memory.held.as_ref().unwrap().set.clone();
                        self.set(set);
                    }
                    Action::Restore => {
                        let to = self.memory.restore.as_ref().unwrap().to.clone();
                        let result = if self.unreachable {
                            Err("DAMX's daemon is not running".to_string())
                        } else if self.failing_restores > 0 {
                            self.failing_restores -= 1;
                            Err("DAMX could not do it: Invalid argument".to_string())
                        } else {
                            self.set(to);
                            Ok(())
                        };
                        if let Some(notice) =
                            restore_result(&mut self.memory, result, self.situation.now, "DAMX")
                        {
                            self.notices.push(notice);
                        }
                    }
                }
            }
        }

        fn set(&mut self, setting: Setting) {
            self.setting = setting.clone();
            self.sets.push(setting);
        }

        /// Checks every 2 s for `seconds`.
        fn run_for(&mut self, seconds: i64) {
            for _ in 0..seconds / 2 {
                self.check_after(2);
            }
        }

        fn fold(&mut self) {
            self.situation.doing = Some(Doing::Folding);
        }
        fn pause(&mut self) {
            self.situation.doing = Some(Doing::Paused);
        }
        fn window(&mut self, fans: ScheduleFans, until: i64) {
            self.situation.window = Some(WindowNow {
                fans,
                until: Some(until),
                schedule: "Work".to_string(),
            });
        }
    }

    #[test]
    fn manual_folding_turns_the_fans_up_and_back_a_minute_after_it_stops() {
        let mut laptop = Laptop::new();
        laptop.situation.general = Some(MAX);
        laptop.run_for(10);
        assert_eq!(laptop.setting, Setting::Auto, "not while paused");
        laptop.fold();
        laptop.check_after(2);
        assert_eq!(laptop.setting, Setting::Max);
        assert_eq!(
            laptop.memory.held.as_ref().unwrap().before,
            Some(Setting::Auto)
        );
        laptop.pause();
        laptop.run_for(50);
        assert_eq!(laptop.setting, Setting::Max, "still up within the minute");
        laptop.run_for(12);
        assert_eq!(laptop.setting, Setting::Auto, "back after the minute");
        assert_eq!(laptop.memory.held, None);
        assert_eq!(laptop.memory.restore, None);
    }

    #[test]
    fn a_short_pause_or_auto_pause_does_not_flip_the_fans() {
        let mut laptop = Laptop::new();
        laptop.situation.general = Some(RPM);
        laptop.fold();
        laptop.check_after(2);
        laptop.pause(); // auto-pause for a game, 30 s
        laptop.run_for(30);
        laptop.fold();
        laptop.run_for(120);
        assert_eq!(
            laptop.sets,
            vec![Setting::Levels(vec![60, 60])],
            "set once, never back"
        );
    }

    #[test]
    fn back_to_how_they_were_or_to_auto() {
        for (after, expected) in [
            (AfterFolding::Back, Setting::Levels(vec![30, 40])),
            (AfterFolding::Auto, Setting::Auto),
        ] {
            let mut laptop = Laptop::new();
            laptop.setting = Setting::Levels(vec![30, 40]);
            laptop.situation.general = Some(MAX);
            laptop.situation.after = after;
            laptop.fold();
            laptop.check_after(2);
            assert_eq!(laptop.setting, Setting::Max);
            laptop.pause();
            laptop.run_for(70);
            assert_eq!(laptop.setting, expected, "{after:?}");
        }
    }

    #[test]
    fn a_window_turns_them_up_at_its_start_and_back_at_its_end_despite_finish() {
        let mut laptop = Laptop::new();
        laptop.situation.general = Some(RPM);
        let end = T + 9 * 3600;
        // 8:00 AM: the window starts, the scheduler makes the client fold.
        laptop.window(ScheduleFans::Goal(MAX), end);
        laptop.fold();
        laptop.check_after(2);
        assert_eq!(laptop.setting, Setting::Max);
        // 5:00 PM: the window ends with Finish; the client keeps folding.
        laptop.situation.now = end - 2;
        laptop.situation.window = None;
        laptop.check_after(2);
        laptop.situation.doing = Some(Doing::Finishing);
        laptop.check_after(2);
        assert_eq!(laptop.setting, Setting::Auto, "back at the end time");
        // Finishing goes on for half an hour: the general setting waits.
        laptop.run_for(1800);
        assert_eq!(laptop.setting, Setting::Auto);
        laptop.pause();
        laptop.run_for(10);
        // Later you fold by hand: the general setting applies again.
        laptop.fold();
        laptop.check_after(2);
        assert_eq!(laptop.setting, Setting::Levels(vec![60, 60]));
    }

    #[test]
    fn fold_pressed_after_a_window_s_finish_brings_the_general_setting_back() {
        let mut laptop = Laptop::new();
        laptop.situation.general = Some(MAX);
        laptop.window(ScheduleFans::Leave, T + 600);
        laptop.fold();
        laptop.run_for(10);
        assert_eq!(
            laptop.setting,
            Setting::Auto,
            "the window leaves the fans alone"
        );
        laptop.situation.window = None;
        laptop.situation.doing = Some(Doing::Finishing);
        laptop.run_for(10);
        assert_eq!(laptop.setting, Setting::Auto);
        laptop.fold();
        laptop.check_after(2);
        assert_eq!(laptop.setting, Setting::Max);
    }

    #[test]
    fn overlapping_windows_change_the_goal_and_keep_the_first_before() {
        let mut laptop = Laptop::new();
        laptop.setting = Setting::Levels(vec![20, 20]);
        laptop.window(ScheduleFans::Goal(RPM), T + 3600);
        laptop.fold();
        laptop.check_after(2);
        laptop.window(ScheduleFans::Goal(MAX), T + 3600);
        laptop.check_after(2);
        assert_eq!(laptop.setting, Setting::Max);
        assert_eq!(
            laptop.memory.held.as_ref().unwrap().before,
            Some(Setting::Levels(vec![20, 20]))
        );
        laptop.situation.window = None;
        laptop.pause();
        laptop.check_after(2);
        assert_eq!(laptop.setting, Setting::Levels(vec![20, 20]));
    }

    #[test]
    fn your_own_change_is_left_alone_until_folding_stops() {
        let mut laptop = Laptop::new();
        laptop.situation.general = Some(MAX);
        laptop.fold();
        laptop.check_after(2);
        // You choose 50% in DAMX.
        laptop.setting = Setting::Levels(vec![50, 50]);
        laptop.run_for(60);
        assert!(laptop.memory.hands_off);
        assert_eq!(laptop.memory.held, None);
        laptop.pause();
        laptop.run_for(120);
        assert_eq!(
            laptop.setting,
            Setting::Levels(vec![50, 50]),
            "not put back"
        );
        assert!(!laptop.memory.hands_off, "next time is a new start");
        laptop.fold();
        laptop.check_after(2);
        assert_eq!(laptop.setting, Setting::Max);
        assert_eq!(
            laptop.memory.held.as_ref().unwrap().before,
            Some(Setting::Levels(vec![50, 50]))
        );
    }

    #[test]
    fn never_on_battery_and_up_again_when_the_charger_is_back() {
        let mut laptop = Laptop::new();
        laptop.situation.general = Some(MAX);
        laptop.situation.on_battery = true;
        laptop.fold();
        laptop.run_for(10);
        assert_eq!(laptop.setting, Setting::Auto, "never on battery");
        laptop.situation.on_battery = false;
        laptop.situation.disturbed = true; // the charger came back
        laptop.check_after(2);
        assert_eq!(laptop.setting, Setting::Auto, "settling first");
        laptop.run_for(22);
        assert_eq!(laptop.setting, Setting::Max);
        // Unplugged while up: back at once, not after the minute.
        laptop.situation.on_battery = true;
        laptop.situation.disturbed = true;
        laptop.check_after(2);
        assert_eq!(laptop.setting, Setting::Auto);
    }

    #[test]
    fn after_a_wake_the_level_is_set_once_more_and_nothing_counts_as_yours() {
        let mut laptop = Laptop::new();
        laptop.situation.general = Some(MAX);
        laptop.fold();
        laptop.check_after(2);
        // Asleep for an hour. The firmware put the fans on automatic, but
        // DAMX still shows what was last written.
        laptop.check_after(3600);
        assert!(!laptop.memory.hands_off);
        laptop.run_for(30);
        assert_eq!(
            laptop.sets,
            vec![Setting::Max, Setting::Max],
            "set once more"
        );
        assert!(laptop.memory.held.is_some());
        laptop.run_for(120);
        assert_eq!(laptop.sets.len(), 2, "only once");
    }

    #[test]
    fn something_seen_while_settling_is_not_your_change() {
        let mut laptop = Laptop::new();
        laptop.situation.general = Some(MAX);
        laptop.fold();
        laptop.check_after(2);
        // A restarted fan service shows automatic for a few seconds.
        laptop.situation.disturbed = true;
        laptop.setting = Setting::Auto;
        laptop.last_read = None;
        laptop.run_for(10);
        assert!(!laptop.memory.hands_off);
        laptop.run_for(20);
        assert_eq!(laptop.setting, Setting::Max, "set again after settling");
        assert!(laptop.memory.held.is_some());
    }

    #[test]
    fn quiet_holds_the_fans_off_and_switching_to_it_counts_as_yours() {
        let mut laptop = Laptop::new();
        laptop.situation.general = Some(MAX);
        laptop.hold_off = Some("DAMX is in its Quiet profile".to_string());
        laptop.fold();
        laptop.run_for(10);
        assert!(laptop.sets.is_empty(), "not raised in Quiet");
        laptop.hold_off = None;
        laptop.run_for(4);
        assert_eq!(laptop.setting, Setting::Max);
        // You switch DAMX to Quiet: the driver puts the fans on automatic.
        laptop.hold_off = Some("DAMX is in its Quiet profile".to_string());
        laptop.setting = Setting::Auto;
        laptop.run_for(32);
        assert!(laptop.memory.hands_off);
        laptop.pause();
        laptop.run_for(120);
        assert_eq!(laptop.setting, Setting::Auto, "nothing put back over Quiet");
    }

    #[test]
    fn a_restart_mid_window_carries_on() {
        let mut laptop = Laptop::new();
        laptop.window(ScheduleFans::Goal(MAX), T + 3600);
        laptop.fold();
        laptop.check_after(2);
        // The tray crashes and starts again ten seconds later.
        let saved = laptop.memory.clone();
        let mut again = Laptop::new();
        again.memory = saved;
        again.setting = Setting::Max;
        again.situation = laptop.situation.clone();
        again.situation.disturbed = true;
        again.run_for(30);
        assert_eq!(again.sets, vec![Setting::Max], "set once more, kept");
        again.situation.window = None;
        again.pause();
        again.check_after(2);
        assert_eq!(again.setting, Setting::Auto);
    }

    #[test]
    fn after_a_crash_or_reboot_the_fans_are_put_back_when_nothing_wants_them() {
        let mut laptop = Laptop::new();
        laptop.situation.general = Some(MAX);
        laptop.fold();
        laptop.check_after(2);
        // Reboot: the client is not running yet, the tray starts.
        let mut again = Laptop::new();
        again.memory = laptop.memory.clone();
        again.setting = Setting::Max;
        again.situation.general = Some(MAX);
        again.situation.now = T + 600;
        again.situation.doing = None;
        again.situation.disturbed = true;
        again.check_after(2);
        assert_eq!(again.setting, Setting::Auto);
        assert_eq!(again.memory.restore, None);
        assert_eq!(again.memory.held, None);
    }

    #[test]
    fn a_failed_put_back_is_retried_told_and_kept_until_it_works() {
        let mut laptop = Laptop::new();
        laptop.situation.general = Some(MAX);
        laptop.fold();
        laptop.check_after(2);
        laptop.failing_restores = 10;
        laptop.pause();
        laptop.run_for(62);
        assert_eq!(laptop.memory.restore.as_ref().unwrap().attempts, 1);
        laptop.run_for(12);
        assert_eq!(laptop.memory.restore.as_ref().unwrap().attempts, 3);
        assert_eq!(laptop.notices.len(), 1);
        assert!(
            laptop.notices[0].body.contains("open DAMX and choose Auto"),
            "{:?}",
            laptop.notices
        );
        // Then every two minutes, without telling you again.
        laptop.run_for(240);
        assert_eq!(laptop.memory.restore.as_ref().unwrap().attempts, 5);
        assert_eq!(laptop.notices.len(), 1);
        // Saved and loaded again: still there.
        let dir = TempDir::new();
        let path = dir.path().join(MEMORY_FILE);
        save(&laptop.memory, &path).unwrap();
        assert_eq!(load(&path), laptop.memory);
        laptop.failing_restores = 0;
        laptop.run_for(120);
        assert_eq!(laptop.memory.restore, None);
        assert_eq!(laptop.setting, Setting::Auto);
    }

    #[test]
    fn a_put_back_waits_for_an_unreachable_app() {
        let mut laptop = Laptop::new();
        laptop.situation.general = Some(MAX);
        laptop.fold();
        laptop.check_after(2);
        laptop.unreachable = true;
        laptop.pause();
        laptop.run_for(80);
        assert!(laptop.memory.restore.is_some());
        laptop.unreachable = false;
        laptop.run_for(130);
        assert_eq!(laptop.memory.restore, None);
        assert_eq!(laptop.setting, Setting::Auto);
    }

    #[test]
    fn a_driver_that_sets_the_old_level_again_on_plug_in_is_put_back() {
        // Some Acer models (the driver's Predator and Nitro v4 quirks)
        // remember fan speeds for AC and battery and set them again when
        // the charger changes.
        let mut laptop = Laptop::new();
        laptop.situation.general = Some(MAX);
        laptop.fold();
        laptop.check_after(2);
        // Unplugged: the driver sets its battery state (automatic), the
        // tray puts the fans back.
        laptop.situation.on_battery = true;
        laptop.situation.disturbed = true;
        laptop.setting = Setting::Auto;
        laptop.check_after(2);
        laptop.pause();
        laptop.run_for(120);
        // Plugged in, folding stopped: the driver sets the AC state, the
        // tray's old Max.
        laptop.situation.on_battery = false;
        laptop.situation.disturbed = true;
        laptop.setting = Setting::Max;
        laptop.run_for(30);
        assert_eq!(laptop.setting, Setting::Auto, "put back after settling");
    }

    #[test]
    fn up_again_after_the_driver_set_the_old_level_keeps_the_real_before() {
        let mut laptop = Laptop::new();
        laptop.setting = Setting::Levels(vec![30, 30]);
        laptop.situation.general = Some(MAX);
        laptop.fold();
        laptop.check_after(2);
        laptop.situation.on_battery = true;
        laptop.situation.disturbed = true;
        laptop.check_after(2);
        assert_eq!(laptop.setting, Setting::Levels(vec![30, 30]));
        // The driver sets the old Max again on plug-in, while folding.
        laptop.situation.on_battery = false;
        laptop.situation.disturbed = true;
        laptop.setting = Setting::Max;
        laptop.run_for(30);
        assert_eq!(
            laptop.memory.held.as_ref().unwrap().before,
            Some(Setting::Levels(vec![30, 30])),
            "not the tray's own Max"
        );
    }

    #[test]
    fn the_general_setting_off_and_leave_windows_do_nothing() {
        let mut laptop = Laptop::new();
        laptop.fold();
        laptop.run_for(20);
        laptop.window(ScheduleFans::General, T + 600);
        laptop.run_for(20);
        laptop.window(ScheduleFans::Leave, T + 600);
        laptop.situation.general = Some(MAX);
        laptop.run_for(20);
        assert!(laptop.sets.is_empty());
    }

    #[test]
    fn the_client_not_running_counts_as_not_folding() {
        let mut laptop = Laptop::new();
        laptop.situation.general = Some(MAX);
        laptop.fold();
        laptop.check_after(2);
        laptop.situation.doing = None;
        laptop.run_for(70);
        assert_eq!(laptop.setting, Setting::Auto);
    }

    #[test]
    fn the_app_is_read_only_when_needed() {
        let mut laptop = Laptop::new();
        laptop.run_for(300);
        assert_eq!(laptop.last_read, None, "nothing wanted: never read");
        laptop.situation.general = Some(MAX);
        laptop.fold();
        laptop.check_after(2);
        let reads = std::cell::Cell::new(0);
        let mut last = laptop.last_read;
        for _ in 0..90 {
            laptop.check_after(2);
            if laptop.last_read != last {
                reads.set(reads.get() + 1);
                last = laptop.last_read;
            }
        }
        // Three minutes while holding: every 30 s.
        assert_eq!(reads.get(), 6);
    }

    #[test]
    fn a_gap_between_checks_is_a_wake() {
        let mut memory = Memory::default();
        let mut situation = Laptop::new().situation;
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
    fn a_window_that_ends_during_a_pause_puts_the_fans_back_not_the_general_setting() {
        let mut laptop = Laptop::new();
        laptop.situation.general = Some(Goal::Percent(70));
        let end = T + 3600;
        laptop.window(ScheduleFans::Goal(MAX), end);
        laptop.fold();
        laptop.check_after(2);
        assert_eq!(laptop.setting, Setting::Max);
        // Paused 20 seconds before the window ends: Max stays a while
        // (DELAY), but at the end the fans go back, not to 70%.
        laptop.situation.now = end - 22;
        laptop.pause();
        laptop.check_after(2);
        laptop.situation.window = None;
        laptop.run_for(30);
        assert_eq!(laptop.setting, Setting::Auto);
        assert!(!laptop.sets.contains(&Setting::Levels(vec![70, 70])));
    }

    #[test]
    fn a_window_that_ends_during_a_pause_ends_its_hold_even_with_the_same_general_goal() {
        let mut laptop = Laptop::new();
        laptop.situation.general = Some(MAX);
        let end = T + 3600;
        laptop.window(ScheduleFans::Goal(MAX), end);
        laptop.fold();
        laptop.check_after(2);
        assert_eq!(laptop.setting, Setting::Max);
        // Folding until 20 seconds before the end, then a pause.
        laptop.situation.now = end - 22;
        laptop.check_after(2);
        laptop.pause();
        laptop.check_after(2);
        assert_eq!(laptop.setting, Setting::Max, "the pause's minute");
        laptop.situation.now = end - 2;
        laptop.situation.window = None;
        // Back at the window's end, not a minute after the pause.
        laptop.run_for(6);
        assert_eq!(laptop.setting, Setting::Auto);
    }

    #[test]
    fn a_put_back_without_a_condition_is_done_before_the_fans_go_up() {
        // Measuring could not put the fans back (they show a test level);
        // folding wants a speed that may not be possible yet.
        let mut laptop = Laptop::new();
        laptop.situation.general = Some(MAX);
        laptop.setting = Setting::Levels(vec![10, 10]);
        laptop.memory.restore = Some(Restore::new(
            AppKind::Damx,
            Setting::Levels(vec![30, 30]),
            None,
            T,
        ));
        laptop.fold();
        laptop.check_after(2);
        assert_eq!(laptop.sets.first(), Some(&Setting::Levels(vec![30, 30])));
        laptop.run_for(4);
        assert_eq!(laptop.setting, Setting::Max);
        assert_eq!(
            laptop.memory.held.as_ref().unwrap().before,
            Some(Setting::Levels(vec![30, 30]))
        );
    }

    #[test]
    fn a_goal_change_waits_for_a_put_back_left_by_measuring() {
        // The tray holds Max; measuring could not put Max back (a test
        // level shows); now a window wants 70%.
        let mut laptop = Laptop::new();
        laptop.situation.general = Some(MAX);
        laptop.fold();
        laptop.check_after(2);
        laptop.setting = Setting::Levels(vec![10, 10]);
        laptop.memory.restore = Some(Restore::new(AppKind::Damx, Setting::Max, None, T));
        laptop.window(ScheduleFans::Goal(Goal::Percent(70)), T + 3600);
        let sets = laptop.sets.len();
        laptop.check_after(2);
        // The put-back first, then the new goal.
        assert_eq!(laptop.sets[sets], Setting::Max);
        laptop.run_for(4);
        assert_eq!(laptop.setting, Setting::Levels(vec![70, 70]));
        assert_eq!(laptop.memory.held.as_ref().unwrap().goal, Goal::Percent(70));
    }

    #[test]
    fn a_test_level_left_by_measuring_is_not_your_change() {
        // The tray holds Max (30% before); measuring was cancelled at 10%
        // and could not put Max back; its put-back keeps failing while
        // reads work.
        let mut laptop = Laptop::new();
        laptop.situation.general = Some(MAX);
        laptop.setting = Setting::Levels(vec![30, 30]);
        laptop.fold();
        laptop.check_after(2);
        assert_eq!(laptop.setting, Setting::Max);
        laptop.setting = Setting::Levels(vec![10, 10]);
        laptop.memory.restore = Some(Restore::new(AppKind::Damx, Setting::Max, None, T));
        laptop.failing_restores = 1000;
        laptop.run_for(300);
        // Still held, with what goes back at the end.
        let held = laptop.memory.held.as_ref().expect("still held");
        assert_eq!(held.before, Some(Setting::Levels(vec![30, 30])));
        assert!(!laptop.memory.hands_off);
        // Folding stops and the app works again: back to 30%, not Max.
        laptop.failing_restores = 0;
        laptop.pause();
        laptop.run_for(600);
        assert_eq!(laptop.setting, Setting::Levels(vec![30, 30]));
    }

    #[test]
    fn the_new_goal_follows_once_a_long_failing_measuring_put_back_is_done() {
        // As above, but a window wants 70% meanwhile, and the put-back
        // fails for longer than READ_EVERY before it works.
        let mut laptop = Laptop::new();
        laptop.situation.general = Some(MAX);
        laptop.setting = Setting::Levels(vec![30, 30]);
        laptop.fold();
        laptop.check_after(2);
        laptop.setting = Setting::Levels(vec![10, 10]);
        laptop.memory.restore = Some(Restore::new(AppKind::Damx, Setting::Max, None, T));
        laptop.failing_restores = 1000;
        laptop.window(ScheduleFans::Goal(Goal::Percent(70)), T + 3600);
        laptop.run_for(4 * READ_EVERY);
        assert!(laptop.memory.held.is_some() && !laptop.memory.hands_off);
        assert_eq!(laptop.setting, Setting::Levels(vec![10, 10]));
        laptop.failing_restores = 0;
        laptop.run_for(600);
        assert_eq!(laptop.setting, Setting::Levels(vec![70, 70]));
        let held = laptop.memory.held.as_ref().unwrap();
        assert_eq!(held.goal, Goal::Percent(70));
        assert_eq!(held.before, Some(Setting::Levels(vec![30, 30])));
    }

    #[test]
    fn quiet_during_a_measuring_put_back_writes_nothing_and_later_puts_back_yours() {
        // The tray holds Max (30% before); measuring left a test level and
        // its put-back to Max keeps failing; then you choose Quiet.
        let mut laptop = Laptop::new();
        laptop.situation.general = Some(MAX);
        laptop.setting = Setting::Levels(vec![30, 30]);
        laptop.fold();
        laptop.check_after(2);
        laptop.setting = Setting::Levels(vec![10, 10]);
        laptop.memory.restore = Some(Restore::new(AppKind::Damx, Setting::Max, None, T));
        laptop.failing_restores = 3;
        laptop.run_for(60);
        laptop.hold_off = Some("DAMX is in its Quiet profile".to_string());
        let sets = laptop.sets.len();
        laptop.run_for(600);
        // Nothing written while Quiet, and the tray lets go.
        assert_eq!(laptop.sets.len(), sets, "{:?}", &laptop.sets[sets..]);
        assert!(laptop.memory.held.is_none() && laptop.memory.hands_off);
        // Out of Quiet: what you had before the tray goes back, not Max.
        laptop.hold_off = None;
        laptop.run_for(600);
        assert_eq!(laptop.setting, Setting::Levels(vec![30, 30]));
        assert!(laptop.memory.restore.is_none());
    }

    #[test]
    fn an_unconfirmed_hold_is_put_back_whatever_the_fans_show() {
        // The tray stopped halfway through setting the fans: the hold on
        // disk is pending and the fans show a mix, not your change.
        let mut laptop = Laptop::new();
        laptop.situation.general = Some(MAX);
        raised(
            &mut laptop.memory,
            AppKind::Damx,
            MAX,
            Setting::Levels(vec![70, 70]),
            Some(Setting::Levels(vec![30, 30])),
            T,
        );
        laptop.memory.held.as_mut().unwrap().pending = true;
        laptop.setting = Setting::Levels(vec![70, 30]);
        laptop.run_for(10);
        assert_eq!(laptop.setting, Setting::Levels(vec![30, 30]));
        assert!(!laptop.memory.hands_off);
    }

    #[test]
    fn your_own_level_matching_the_tray_s_old_one_is_yours() {
        // The tray put Max back to automatic; later you choose Max yourself
        // and folding starts: afterwards your Max stays.
        let mut laptop = Laptop::new();
        laptop.situation.general = Some(MAX);
        laptop.fold();
        laptop.check_after(2);
        laptop.pause();
        laptop.run_for(70);
        assert_eq!(laptop.setting, Setting::Auto);
        laptop.setting = Setting::Max;
        laptop.run_for(10);
        laptop.fold();
        laptop.check_after(2);
        assert_eq!(
            laptop.memory.held.as_ref().unwrap().before,
            Some(Setting::Max)
        );
        laptop.pause();
        laptop.run_for(70);
        assert_eq!(laptop.setting, Setting::Max, "yours, left as it was");
    }

    #[test]
    fn quiet_seen_while_settling_ends_the_hold_and_nothing_is_set_again() {
        let mut laptop = Laptop::new();
        laptop.situation.general = Some(MAX);
        laptop.fold();
        laptop.check_after(2);
        assert_eq!(laptop.setting, Setting::Max);
        let sets = laptop.sets.len();
        // DAMX's daemon comes back from a restart in Quiet.
        laptop.situation.disturbed = true;
        laptop.hold_off = Some("DAMX is in its Quiet profile".to_string());
        laptop.setting = Setting::Auto;
        laptop.run_for(60);
        assert_eq!(laptop.sets.len(), sets, "not set again in Quiet");
        assert!(laptop.memory.hands_off);
    }
}
