//! Acts on the timetable: at each check, decides what to tell the client.
//!
//! The tray (app.rs) checks every second while it runs; the background
//! runner (runner.rs) checks once a minute while you are logged out, if
//! "Run schedules when logged out" is on. Both call `check` and carry out
//! the `Step`s it returns. They never run at the same time (main.rs), and
//! they share what they remember through `Memory`, saved in
//! ~/.local/state/fah-tray/schedule-state.json.
//!
//! The rules, as the README explains them:
//!
//! - Only *changes* are acted on: a window starting (fold), ending (Finish
//!   or Pause) or switching cause. In between, Pause, Fold and Finish from
//!   the menu win until the next scheduled change.
//! - A change noticed more than LATE after it happened was *missed*:
//!   nothing was running to make it (the computer was asleep or off, or
//!   you were logged out). "If a schedule was missed" then decides, but
//!   only if what the schedule wants differs from what the client does.
//! - While the client is not running, changes wait for it (a schedule
//!   never starts the client); they are made when it is back. What waits is
//!   checked against the schedules as they are *then* (`still_counts`), so
//!   it does not matter how they were edited meanwhile, or whether the tray
//!   crashed in between. An end belongs to one schedule (`owner`): it goes
//!   along when the tray's editor renames that one, and is gone when you
//!   delete it (`edited_in_the_tray`).
//! - The cause is switched back when the window ends, unless you changed it
//!   yourself during the window.

use serde::{Deserialize, Serialize};
use std::fs;
use std::io;
use std::path::Path;

use crate::localtime::{self, Clock, MINUTE, Zone};
use crate::schedule::{EndAction, IfMissed, Schedules};
use crate::state::{Summary, Unit};
use crate::timetable::{self, Change, ChangeKind};

/// The memory file's name, in the tray's state directory.
pub const MEMORY_FILE: &str = "schedule-state.json";

/// A change noticed later than this after it happened was missed. The tray
/// checks every second and the background runner every minute, so a change
/// made on time is never this late.
pub const LATE: i64 = 2 * MINUTE;

/// What the tray and the runner remember between checks (and between runs).
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Memory {
    /// When the schedules were last checked (seconds since 1970, UTC).
    pub last_checked: Option<i64>,
    /// The client's cause before a schedule changed it, to switch back to.
    pub cause_before: Option<String>,
    /// The cause a schedule set, while it is in effect.
    pub cause_set: Option<String>,
    /// The latest change, until it has been made (or answered).
    pub pending: Option<Pending>,
    /// What the runner did about missed changes, for the tray to show as
    /// notifications at the next login.
    pub reports: Vec<String>,
    /// The tray turned on "lingering" (runner.rs) and turns it off again.
    pub linger_by_tray: bool,
}

/// A change waiting to be made.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Pending {
    pub change: Change,
    /// Noticed late (see LATE).
    pub missed: bool,
    /// A notification is asking about it now. Not saved: a tray started
    /// again asks again.
    #[serde(skip)]
    pub asked: bool,
}

/// What the client is doing, as far as schedules care.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Doing {
    Folding,
    /// Folding, but every folding group finishes its work unit and stops.
    Finishing,
    Paused,
}

impl Doing {
    /// Reads it from the client's state.
    pub fn of(summary: &Summary) -> Doing {
        let folding: Vec<_> = summary.groups.iter().filter(|g| !g.paused).collect();
        if folding.is_empty() {
            Doing::Paused
        } else if folding.iter().all(|group| group.finishing) {
            Doing::Finishing
        } else {
            Doing::Folding
        }
    }

    /// The same for the fans, which only matter while something computes: it
    /// also counts as paused while the client may run none of its work units
    /// (it waits for idle time, say), and while it finishes and only has
    /// results left to upload, which can take long.
    pub fn for_the_fans(summary: &Summary) -> Doing {
        let doing = Doing::of(summary);
        let folding = |unit: &&Unit| {
            let group = summary.groups.iter().find(|group| group.name == unit.group);
            group.is_some_and(|group| !group.paused)
        };
        let units: Vec<&Unit> = summary.units.iter().filter(folding).collect();
        let waiting = !units.is_empty() && units.iter().all(|unit| !unit.active);
        let uploading = doing == Doing::Finishing && units.iter().all(|unit| unit.computed);
        if waiting || uploading {
            Doing::Paused
        } else {
            doing
        }
    }

    /// "folding", for messages.
    fn words(self) -> &'static str {
        match self {
            Doing::Folding => "folding",
            Doing::Finishing => "finishing its work unit",
            Doing::Paused => "paused",
        }
    }
}

/// The client, as a check needs it. `None` while it is not running.
#[derive(Debug, Clone, PartialEq)]
pub struct ClientNow {
    pub doing: Doing,
    /// Its "cause" setting.
    pub cause: String,
}

/// The fold state a change asks for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Act {
    Fold,
    Finish,
    Pause,
}

impl Act {
    /// True if the client already does what this asks: Finish is satisfied
    /// by a client that finishes or is paused.
    fn done_by(self, doing: Doing) -> bool {
        match self {
            Act::Fold => doing == Doing::Folding,
            Act::Finish => doing != Doing::Folding,
            Act::Pause => doing == Doing::Paused,
        }
    }

    /// "folding now", for the notification afterwards.
    fn result(self) -> &'static str {
        match self {
            Act::Fold => "folding now",
            Act::Finish => "finishing the current work unit",
            Act::Pause => "paused",
        }
    }

    /// "fold", for buttons.
    pub fn verb(self) -> &'static str {
        match self {
            Act::Fold => "fold",
            Act::Finish => "finish",
            Act::Pause => "pause",
        }
    }
}

impl From<EndAction> for Act {
    fn from(action: EndAction) -> Act {
        match action {
            EndAction::Finish => Act::Finish,
            EndAction::Pause => Act::Pause,
        }
    }
}

/// What a change asks the client to do; `None` if it only sets the cause.
fn act_of(kind: ChangeKind) -> Option<Act> {
    match kind {
        ChangeKind::Start | ChangeKind::Cause => Some(Act::Fold),
        ChangeKind::End(action) => Some(Act::from(action)),
        ChangeKind::CauseOnly => None,
    }
}

/// Something for the tray or runner to do.
#[derive(Debug, Clone, PartialEq)]
pub enum Step {
    /// Tell the client to fold, finish or pause.
    Do(Act),
    /// Set the client's cause (always one from the list of causes).
    SetCause(String),
    /// Ask what to do about a missed change (the tray only).
    Ask(Question),
    /// Say what was done about a missed change, in a notification.
    Report(String),
}

/// A question about a missed change.
#[derive(Debug, Clone, PartialEq)]
pub struct Question {
    /// Which change it is about (its moment), to match the answer.
    pub at: i64,
    /// What the schedule wants now ("Apply" does this).
    pub act: Act,
    /// "Missed the 6:00 AM start (schedule "Every day"). Folding is paused."
    pub text: String,
}

/// What a check found out.
#[derive(Debug, Default, PartialEq)]
pub struct Outcome {
    pub steps: Vec<Step>,
    /// The schedules were changed (a one-time schedule switched off or
    /// deleted): save them.
    pub schedules_changed: bool,
}

/// Everything a check looks at besides the schedules and memory.
pub struct Situation<'a> {
    pub zone: &'a dyn Zone,
    pub clock: &'a Clock,
    pub now: i64,
    /// `None` while the client is not running.
    pub client: Option<&'a ClientNow>,
    /// The causes that may be sent (causes.rs).
    pub causes: &'a [String],
    /// The tray can ask; the background runner cannot.
    pub can_ask: bool,
}

/// One check: notices the latest change since the last check, makes it if
/// the client is there, and switches off one-time schedules that have run.
pub fn check(memory: &mut Memory, schedules: &mut Schedules, situation: &Situation) -> Outcome {
    let now = situation.now;
    // The first check ever notices nothing. If the clock was set back,
    // start again from now.
    let previous = memory.last_checked.unwrap_or(now).min(now);
    memory.last_checked = Some(now);

    // Only the latest change matters: it replaces any older one, also one
    // that is being asked about.
    if let Some(change) = timetable::last_change(schedules, situation.zone, previous, now) {
        memory.pending = Some(Pending {
            missed: now - change.at > LATE,
            change,
            asked: false,
        });
    }

    let mut outcome = Outcome::default();
    if let (Some(pending), Some(client)) = (memory.pending.clone(), situation.client) {
        resolve(
            memory,
            schedules,
            situation,
            client,
            pending,
            None,
            &mut outcome,
        );
    }

    // No window asks for a cause any more: back to the usual one. (Its
    // schedule may have been deleted, or the end still waits for an answer.)
    if let Some(client) = situation.client
        && memory.cause_set.is_some()
        && timetable::wanted_at(schedules, situation.zone, now).is_none_or(|w| w.cause.is_none())
    {
        set_cause(memory, client, None, situation.causes, &mut outcome);
    }

    // One-time schedules switch themselves off once their time has passed,
    // and no end of theirs waits any more.
    let mut waiting = Vec::new();
    if let Some(end) = waiting_end(memory) {
        waiting = timetable::one_time_schedules_at(schedules, situation.zone, end.at);
        waiting.extend(owner(end, schedules, situation.zone));
    }
    for index in timetable::finished_one_time(schedules, situation.zone, now) {
        if !waiting.contains(&index) {
            schedules.list[index].on = false;
            outcome.schedules_changed = true;
        }
    }
    outcome
}

/// The end that waits to be made, if one does.
fn waiting_end(memory: &Memory) -> Option<&Change> {
    let change = &memory.pending.as_ref()?.change;
    matches!(change.kind, ChangeKind::End(_)).then_some(change)
}

/// The schedule that a waiting end belongs to (its place in the list): the
/// only one with its name, if that is on; or else (renamed by hand, say) the
/// one whose window ends at that moment.
fn owner(end: &Change, schedules: &Schedules, zone: &dyn Zone) -> Option<usize> {
    let mut named =
        (0..schedules.list.len()).filter(|index| schedules.list[*index].name == end.schedule);
    let only = named.next().filter(|_| named.next().is_none());
    only.filter(|index| schedules.list[*index].on)
        .or_else(|| timetable::ended_by(schedules, zone, end.at))
        .or(only)
}

/// You edited the schedule at `index` in the tray (`new_name`: what it is
/// called now) or deleted it (`None`). An end of it that waits goes along, or
/// is dropped. (`schedules`: as they were before.)
pub fn edited_in_the_tray(
    memory: &mut Memory,
    schedules: &Schedules,
    zone: &dyn Zone,
    index: usize,
    new_name: Option<&str>,
) {
    let Some(end) = waiting_end(memory) else {
        return;
    };
    if owner(end, schedules, zone) != Some(index) {
        return;
    }
    let name = new_name.map(str::to_string).or_else(|| {
        // Another one that ended at that moment, too, still wants it.
        let mut others = schedules.clone();
        others.list.remove(index);
        let heir = timetable::ended_by(&others, zone, end.at)?;
        Some(others.list[heir].name.clone())
    });
    match (name, memory.pending.as_mut()) {
        (Some(name), Some(pending)) => pending.change.schedule = name,
        _ => memory.pending = None,
    }
}

/// Does a change that waits (for the client, or for an answer) still count?
/// Returns it as the schedules are now, or `None`. The one rule: they must
/// still ask for it.
///
/// - A start (or another cause) counts while a window is open, whichever
///   schedule it is from.
/// - An end counts while its schedule (`owner`) is on and no window is open;
///   what is done then is that schedule's end action now.
/// - "Only the cause" always counts: it sets the cause that is wanted now.
fn still_counts(
    change: &Change,
    schedules: &Schedules,
    zone: &dyn Zone,
    now: i64,
) -> Option<Change> {
    let open = timetable::wanted_at(schedules, zone, now).is_some();
    match change.kind {
        ChangeKind::Start | ChangeKind::Cause => open.then(|| change.clone()),
        ChangeKind::CauseOnly => Some(change.clone()),
        ChangeKind::End(_) if open || !schedules.on => None,
        ChangeKind::End(_) => {
            let schedule = &schedules.list[owner(change, schedules, zone)?];
            schedule.on.then(|| Change {
                kind: ChangeKind::End(schedule.end_action),
                schedule: schedule.name.clone(),
                ..change.clone()
            })
        }
    }
}

/// The answer to a `Question` about the change at `at`: `Some(choice)` from
/// its buttons (never `Ask`), or `None` if it was closed without one (then
/// nothing is done). `shown` is what its "Apply" button said it would do.
pub fn answer(
    memory: &mut Memory,
    schedules: &mut Schedules,
    situation: &Situation,
    at: i64,
    shown: Act,
    choice: Option<IfMissed>,
) -> Outcome {
    let mut outcome = Outcome::default();
    // A newer change may have replaced the question meanwhile.
    let Some(pending) = memory.pending.as_mut().filter(|p| p.change.at == at) else {
        return outcome;
    };
    let Some(choice) = choice else {
        memory.pending = None;
        return outcome;
    };
    let Some(client) = situation.client else {
        // Nobody to do it now: asked again once the client is back.
        pending.asked = false;
        return outcome;
    };
    // The schedule was edited meanwhile, and "Apply" would now do something
    // else than its button said: asked again at the next check.
    let now = still_counts(&pending.change, schedules, situation.zone, situation.now);
    let act = now.and_then(|change| act_of(change.kind));
    if choice == IfMissed::Apply && act.is_some_and(|act| act != shown) {
        pending.asked = false;
        return outcome;
    }
    let pending = pending.clone();
    resolve(
        memory,
        schedules,
        situation,
        client,
        pending,
        Some(choice),
        &mut outcome,
    );
    outcome
}

/// The schedules were edited (in the editor, the menu or by hand), from
/// `old` to `new`. Edits take effect at once when they change what is
/// wanted now: a window that now covers the present starts folding, and
/// another cause is set. Folding is never stopped by an edit, nor started by
/// one that only changes the cause: Pause, Finish and Fold do that. (What
/// already waits is not touched: it is checked when it is made.)
pub fn schedules_edited(
    memory: &mut Memory,
    old: &Schedules,
    new: &Schedules,
    zone: &dyn Zone,
    now: i64,
) {
    let before = timetable::wanted_at(old, zone, now);
    let Some(folding) = timetable::wanted_at(new, zone, now) else {
        return;
    };
    let kind = match before {
        None => ChangeKind::Start,
        // (A change that waits sets the cause too.)
        Some(was) if was.cause != folding.cause && memory.pending.is_none() => {
            ChangeKind::CauseOnly
        }
        Some(_) => return,
    };
    memory.pending = Some(Pending {
        change: Change {
            at: now,
            kind,
            cause: folding.cause,
            schedule: folding.schedule,
        },
        missed: false,
        asked: false,
    });
}

/// Makes the pending change, or decides what to do about a missed one.
/// `choice` is an answer to a question; otherwise "If a schedule was
/// missed" decides.
fn resolve(
    memory: &mut Memory,
    schedules: &mut Schedules,
    situation: &Situation,
    client: &ClientNow,
    pending: Pending,
    choice: Option<IfMissed>,
    outcome: &mut Outcome,
) {
    let zone = situation.zone;
    let Some(change) = still_counts(&pending.change, schedules, zone, situation.now) else {
        memory.pending = None;
        return;
    };
    // What the change asks for, and the cause wanted now.
    let cause = timetable::wanted_at(schedules, zone, situation.now).and_then(|w| w.cause);
    let Some(act) = act_of(change.kind) else {
        set_cause(memory, client, cause, situation.causes, outcome);
        memory.pending = None;
        return;
    };

    // On time (or waiting for the client): make it.
    if !pending.missed {
        outcome.steps.push(Step::Do(act));
        set_cause(memory, client, cause, situation.causes, outcome);
        memory.pending = None;
        return;
    }

    // Missed, but the client already does what the schedule wants.
    if act.done_by(client.doing) {
        set_cause(memory, client, cause, situation.causes, outcome);
        memory.pending = None;
        return;
    }

    let missed = missed_words(&change, zone, situation.clock, situation.now);
    let choice = choice.unwrap_or(schedules.if_missed);
    let done = match choice {
        IfMissed::Ask => {
            // The runner cannot ask: the tray asks at the next login.
            if situation.can_ask && !pending.asked {
                outcome.steps.push(Step::Ask(Question {
                    at: pending.change.at,
                    act,
                    text: format!(
                        "{missed} (schedule \"{}\"). The client is {}.",
                        change.schedule,
                        client.doing.words()
                    ),
                }));
                if let Some(pending) = memory.pending.as_mut() {
                    pending.asked = true;
                }
            }
            return;
        }
        IfMissed::Apply => Some(act),
        IfMissed::Pause => Some(Act::Pause),
        IfMissed::Finish => Some(Act::Finish),
        IfMissed::Skip => None,
    };
    match done {
        Some(act) => {
            outcome.steps.push(Step::Do(act));
            set_cause(memory, client, cause, situation.causes, outcome);
            let result = match act {
                Act::Finish if client.doing == Doing::Paused => "paused, so nothing to finish",
                _ => act.result(),
            };
            outcome
                .steps
                .push(Step::Report(format!("{missed}: {result}")));
        }
        None => {
            // Skip: leave folding as it is. A missed one-time schedule is
            // deleted; a repeating one just skips this time. A cause from
            // an earlier window is still switched back once none is wanted.
            if cause.is_none() {
                set_cause(memory, client, None, situation.causes, outcome);
            }
            let mut deleted = Vec::new();
            for index in timetable::one_time_schedules_at(schedules, zone, pending.change.at)
                .into_iter()
                .rev()
            {
                deleted.push(schedules.list.remove(index).name);
                outcome.schedules_changed = true;
            }
            let report = match deleted.as_slice() {
                [] => format!("{missed}: skipped"),
                [name] => {
                    format!("{missed}: skipped, and the one-time schedule \"{name}\" deleted")
                }
                _ => format!("{missed}: skipped, and its one-time schedules deleted"),
            };
            outcome.steps.push(Step::Report(report));
        }
    }
    memory.pending = None;
}

/// "Missed the 6:00 AM start", "Missed the 11:00 PM Finish (yesterday)".
fn missed_words(change: &Change, zone: &dyn Zone, clock: &Clock, now: i64) -> String {
    let what = match change.kind {
        ChangeKind::Start | ChangeKind::Cause | ChangeKind::CauseOnly => "start",
        ChangeKind::End(action) => action.name(),
    };
    let (day, minute) = localtime::local_day_and_minute(zone, change.at);
    let time = clock.show(minute);
    match localtime::day_words(zone, day, now) {
        Some(day) => format!("Missed the {time} {what} ({day})"),
        None => format!("Missed the {time} {what}"),
    }
}

/// Sets the cause a window asks for (`Some`), or switches back to the cause
/// from before once no window asks for one (`None`), unless it was changed
/// by someone else meanwhile.
fn set_cause(
    memory: &mut Memory,
    client: &ClientNow,
    wanted: Option<String>,
    causes: &[String],
    outcome: &mut Outcome,
) {
    match wanted {
        Some(cause) => {
            // Only causes from the list are ever sent.
            if !causes.contains(&cause) {
                return;
            }
            // Remember what to switch back to: the cause before the first
            // window, or the one chosen since if it was changed meanwhile.
            if memory.cause_set.as_ref() != Some(&client.cause) {
                memory.cause_before = Some(client.cause.clone());
            }
            if client.cause != cause {
                outcome.steps.push(Step::SetCause(cause.clone()));
            }
            memory.cause_set = Some(cause);
        }
        None => {
            let (Some(set), Some(before)) = (memory.cause_set.take(), memory.cause_before.take())
            else {
                return;
            };
            // Changed during the window by someone else: leave it.
            if client.cause == set && before != set && causes.contains(&before) {
                outcome.steps.push(Step::SetCause(before));
            }
        }
    }
}

// --- The memory file ----------------------------------------------------------

/// Reads the memory file; a missing or unreadable one means a fresh start.
pub fn load_memory(path: &Path) -> Memory {
    fs::read_to_string(path)
        .ok()
        .and_then(|text| serde_json::from_str(&text).ok())
        .unwrap_or_default()
}

/// Writes the memory file (a temporary file first, then renamed).
pub fn save_memory(memory: &Memory, path: &Path) -> io::Result<()> {
    if let Some(dir) = path.parent() {
        fs::create_dir_all(dir)?;
    }
    let text = serde_json::to_string_pretty(memory).map_err(io::Error::other)?;
    let temporary = path.with_extension("json.tmp");
    fs::write(&temporary, text + "\n")?;
    fs::rename(&temporary, path)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::localtime::{Date, TestZone, Weekday, utc_of};
    use crate::schedule::Schedule;
    use crate::schedule::tests::{causes, once, repeating, window};

    /// A test setup: UTC, 12-hour times, the built-in causes, and a client
    /// that does what it is told (unless a test says otherwise).
    struct Test {
        zone: TestZone,
        clock: Clock,
        causes: Vec<String>,
        memory: Memory,
        schedules: Schedules,
        client: Option<ClientNow>,
        can_ask: bool,
    }

    impl Test {
        /// Every day from 06:00 to 23:00, then Finish.
        fn every_day() -> Test {
            Test::with(vec![repeating(
                "Every day",
                &Weekday::ALL,
                &[window("06:00", "23:00")],
            )])
        }

        fn with(list: Vec<Schedule>) -> Test {
            Test {
                zone: TestZone::utc(),
                clock: Clock::twelve_hour(),
                causes: causes(),
                memory: Memory::default(),
                schedules: Schedules {
                    list,
                    ..Schedules::default()
                },
                client: Some(ClientNow {
                    doing: Doing::Paused,
                    cause: "any".to_string(),
                }),
                can_ask: true,
            }
        }

        /// Checks at `now`; the client then does what it was told.
        fn check(&mut self, now: i64) -> Outcome {
            let situation = Situation {
                zone: &self.zone,
                clock: &self.clock,
                now,
                client: self.client.as_ref(),
                causes: &self.causes,
                can_ask: self.can_ask,
            };
            let outcome = check(&mut self.memory, &mut self.schedules, &situation);
            self.obey(&outcome);
            outcome
        }

        /// Answers the question about the change at `at`.
        fn answer(&mut self, now: i64, at: i64, choice: Option<IfMissed>) -> Outcome {
            // (What its button said is tested in app.rs.)
            let pending = self.memory.pending.as_ref();
            let shown = pending.and_then(|pending| act_of(pending.change.kind));
            let situation = Situation {
                zone: &self.zone,
                clock: &self.clock,
                now,
                client: self.client.as_ref(),
                causes: &self.causes,
                can_ask: self.can_ask,
            };
            let outcome = answer(
                &mut self.memory,
                &mut self.schedules,
                &situation,
                at,
                shown.unwrap_or(Act::Fold),
                choice,
            );
            self.obey(&outcome);
            outcome
        }

        /// The client follows the steps, like the real one.
        fn obey(&mut self, outcome: &Outcome) {
            let Some(client) = self.client.as_mut() else {
                return;
            };
            for step in &outcome.steps {
                match step {
                    Step::Do(Act::Fold) => client.doing = Doing::Folding,
                    Step::Do(Act::Pause) => client.doing = Doing::Paused,
                    Step::Do(Act::Finish) if client.doing == Doing::Folding => {
                        client.doing = Doing::Finishing
                    }
                    Step::SetCause(cause) => client.cause = cause.clone(),
                    _ => {}
                }
            }
        }

        fn doing(&mut self, doing: Doing) {
            self.client.as_mut().unwrap().doing = doing;
        }
    }

    /// 7 December 2026 (a Monday) at this time, UTC.
    fn monday(hour: i64, minute: i64) -> i64 {
        utc_of(2026, 12, 7, hour, minute)
    }

    #[test]
    fn changes_on_time_are_made() {
        let mut test = Test::every_day();
        // The first check ever notices nothing that happened before it.
        assert_eq!(test.check(monday(5, 0)), Outcome::default());
        test.check(monday(5, 59));
        assert_eq!(test.check(monday(6, 0)).steps, vec![Step::Do(Act::Fold)]);
        // Nothing more while nothing changes.
        assert_eq!(test.check(monday(6, 0) + 1).steps, vec![]);
        assert_eq!(test.check(monday(12, 0)).steps, vec![]);
        assert_eq!(
            test.check(monday(23, 0) + 1).steps,
            vec![Step::Do(Act::Finish)]
        );
        assert_eq!(test.check(monday(23, 30)).steps, vec![]);
    }

    #[test]
    fn a_manual_change_wins_until_the_next_scheduled_one() {
        let mut test = Test::every_day();
        test.check(monday(5, 59));
        test.check(monday(6, 0));
        // You pause at 9:00: the schedule leaves it alone...
        test.doing(Doing::Paused);
        for minute in 1..120 {
            assert_eq!(test.check(monday(9, 0) + minute * 60).steps, vec![]);
        }
        // ...until its next change, the Finish at 23:00, and the start next
        // morning.
        test.check(monday(22, 59));
        assert_eq!(test.check(monday(23, 0)).steps, vec![Step::Do(Act::Finish)]);
        test.check(monday(23, 59));
        assert_eq!(test.check(monday(30, 0)).steps, vec![Step::Do(Act::Fold)]);
    }

    #[test]
    fn a_noticed_late_change_counts_as_missed() {
        // Every second, or once a minute (the runner), is on time.
        let mut test = Test::every_day();
        test.schedules.if_missed = IfMissed::Skip;
        test.check(monday(5, 59));
        assert_eq!(test.check(monday(6, 1)).steps, vec![Step::Do(Act::Fold)]);
        // Two minutes is on time too, just.
        let mut test = Test::every_day();
        test.schedules.if_missed = IfMissed::Skip;
        test.check(monday(5, 50));
        assert_eq!(test.check(monday(6, 2)).steps, vec![Step::Do(Act::Fold)]);
        // Asleep from 5:50 to 6:30: missed.
        let mut test = Test::every_day();
        test.schedules.if_missed = IfMissed::Skip;
        test.check(monday(5, 50));
        assert_eq!(
            test.check(monday(6, 30)).steps,
            vec![Step::Report(
                "Missed the 6:00 AM start: skipped".to_string()
            )]
        );
    }

    #[test]
    fn missed_ask_me() {
        let mut test = Test::every_day();
        test.check(monday(5, 50));
        // Woken at 6:30 with the client paused: ask.
        let outcome = test.check(monday(6, 30));
        let question = Question {
            at: monday(6, 0),
            act: Act::Fold,
            text: "Missed the 6:00 AM start (schedule \"Every day\"). The client is paused."
                .to_string(),
        };
        assert_eq!(outcome.steps, vec![Step::Ask(question)]);
        // Asked once, not every second.
        assert_eq!(test.check(monday(6, 30) + 1).steps, vec![]);
        // "Apply" folds, and says so.
        let outcome = test.answer(monday(6, 31), monday(6, 0), Some(IfMissed::Apply));
        assert_eq!(
            outcome.steps,
            vec![
                Step::Do(Act::Fold),
                Step::Report("Missed the 6:00 AM start: folding now".to_string())
            ]
        );
        assert_eq!(test.memory.pending, None);
        // An answer that comes again (or late) does nothing.
        assert_eq!(
            test.answer(monday(6, 32), monday(6, 0), Some(IfMissed::Apply)),
            Outcome::default()
        );
    }

    #[test]
    fn missed_but_nothing_to_do() {
        // Asleep from 22:00 to 07:00 while folding: the 23:00 Finish and
        // the 06:00 start were missed, but the schedule wants folding now,
        // which the client does. Nothing to ask.
        let mut test = Test::every_day();
        test.doing(Doing::Folding);
        test.check(monday(22, 0));
        assert_eq!(test.check(monday(31, 0)), Outcome::default());
        // Asleep across the 23:00 Finish while paused: Finish is satisfied.
        test.doing(Doing::Paused);
        test.check(monday(42, 0));
        assert_eq!(test.check(monday(47, 30)), Outcome::default());
    }

    #[test]
    fn missed_each_choice() {
        let asleep = |if_missed: IfMissed, doing: Doing, wake: i64| {
            let mut test = Test::every_day();
            test.schedules.if_missed = if_missed;
            test.doing(doing);
            test.check(monday(5, 0));
            test.check(wake).steps
        };
        let report = |text: &str| Step::Report(text.to_string());
        // A missed start, client paused.
        let at_seven = monday(7, 0);
        assert_eq!(
            asleep(IfMissed::Apply, Doing::Paused, at_seven),
            [
                Step::Do(Act::Fold),
                report("Missed the 6:00 AM start: folding now")
            ]
        );
        assert_eq!(
            asleep(IfMissed::Pause, Doing::Paused, at_seven),
            [
                Step::Do(Act::Pause),
                report("Missed the 6:00 AM start: paused")
            ]
        );
        assert_eq!(
            asleep(IfMissed::Finish, Doing::Paused, at_seven),
            [
                Step::Do(Act::Finish),
                report("Missed the 6:00 AM start: paused, so nothing to finish")
            ]
        );
        assert_eq!(
            asleep(IfMissed::Skip, Doing::Paused, at_seven),
            [report("Missed the 6:00 AM start: skipped")]
        );
        // A missed Finish, client folding, noticed the next morning before
        // the next start.
        let next_morning = monday(29, 0);
        assert_eq!(
            asleep(IfMissed::Apply, Doing::Folding, next_morning),
            [
                Step::Do(Act::Finish),
                report("Missed the 11:00 PM Finish (yesterday): finishing the current work unit")
            ]
        );
        assert_eq!(
            asleep(IfMissed::Pause, Doing::Folding, next_morning),
            [
                Step::Do(Act::Pause),
                report("Missed the 11:00 PM Finish (yesterday): paused")
            ]
        );
    }

    #[test]
    fn the_runner_cannot_ask_so_the_tray_asks_at_login() {
        let mut test = Test::every_day();
        test.can_ask = false;
        test.check(monday(5, 0));
        // The runner's check at 7:00 after the computer slept through 6:00:
        // nothing done, the question waits.
        assert_eq!(test.check(monday(7, 0)).steps, vec![]);
        assert!(test.memory.pending.as_ref().unwrap().missed);
        test.check(monday(7, 1));
        // At login the tray takes over (the memory went through the file).
        let path =
            std::env::temp_dir().join(format!("fah-tray-memory-{}.json", std::process::id()));
        save_memory(&test.memory, &path).unwrap();
        test.memory = load_memory(&path);
        std::fs::remove_file(&path).unwrap();
        test.can_ask = true;
        let outcome = test.check(monday(7, 2));
        assert!(matches!(outcome.steps.as_slice(), [Step::Ask(q)] if q.at == monday(6, 0)));
    }

    #[test]
    fn a_new_change_replaces_an_open_question() {
        let mut test = Test::every_day();
        test.check(monday(22, 0));
        test.doing(Doing::Paused);
        // Paused, and asleep from 5:00 to 7:00 on Tuesday: the 6:00 start
        // was missed, so a notification asks.
        test.check(monday(29, 0));
        let outcome = test.check(monday(31, 0));
        assert!(matches!(outcome.steps.as_slice(), [Step::Ask(_)]));
        // Nobody answers; at 23:00 the window ends on time.
        test.check(monday(46, 59));
        assert_eq!(test.check(monday(47, 0)).steps, vec![Step::Do(Act::Finish)]);
        // The old question's answer comes too late to matter.
        assert_eq!(
            test.answer(monday(47, 1), monday(30, 0), Some(IfMissed::Apply)),
            Outcome::default()
        );
    }

    #[test]
    fn closing_the_question_does_nothing() {
        let mut test = Test::every_day();
        test.check(monday(5, 0));
        test.check(monday(7, 0));
        assert_eq!(
            test.answer(monday(7, 1), monday(6, 0), None),
            Outcome::default()
        );
        assert_eq!(test.memory.pending, None);
        assert_eq!(test.check(monday(7, 2)).steps, vec![]);
    }

    #[test]
    fn skipping_deletes_a_missed_one_time_schedule() {
        let monday_date = Date::parse("2026-12-07").unwrap();
        let mut test = Test::with(vec![
            repeating("Weekends", &[Weekday::Sat], &[window("06:00", "23:00")]),
            once("Movie night", monday_date, &[window("18:00", "23:00")]),
        ]);
        test.schedules.if_missed = IfMissed::Skip;
        test.check(monday(17, 0));
        let outcome = test.check(monday(19, 0));
        assert_eq!(
            outcome.steps,
            vec![Step::Report(
                "Missed the 6:00 PM start: skipped, and the one-time schedule \"Movie night\" \
                 deleted"
                    .to_string()
            )]
        );
        assert!(outcome.schedules_changed);
        assert_eq!(test.schedules.list.len(), 1);
        assert_eq!(test.schedules.list[0].name, "Weekends");
    }

    #[test]
    fn one_time_schedules_switch_off_after_they_ran() {
        let monday_date = Date::parse("2026-12-07").unwrap();
        let mut test = Test::with(vec![once(
            "Late shift",
            monday_date,
            &[window("20:00", "02:00")],
        )]);
        test.check(monday(19, 59));
        assert_eq!(test.check(monday(20, 0)).steps, vec![Step::Do(Act::Fold)]);
        assert!(!test.check(monday(25, 59)).schedules_changed);
        let outcome = test.check(monday(26, 0));
        assert_eq!(outcome.steps, vec![Step::Do(Act::Finish)]);
        assert!(outcome.schedules_changed);
        assert!(!test.schedules.list[0].on);
    }

    #[test]
    fn changes_wait_while_the_client_is_not_running() {
        let mut test = Test::every_day();
        let client = test.client.take();
        test.check(monday(5, 59));
        // 6:00 comes while the client is stopped: nothing can be done, and
        // a schedule never starts the client.
        assert_eq!(test.check(monday(6, 0)).steps, vec![]);
        assert_eq!(test.check(monday(9, 0)).steps, vec![]);
        // Started (by you, or by the battery check) at 9:00: fold.
        test.client = client;
        assert_eq!(
            test.check(monday(9, 0) + 1).steps,
            vec![Step::Do(Act::Fold)]
        );
        assert_eq!(test.check(monday(9, 0) + 2).steps, vec![]);
        // The same for the end of the window.
        let client = test.client.take();
        test.check(monday(23, 0));
        test.client = client;
        assert_eq!(test.check(monday(23, 5)).steps, vec![Step::Do(Act::Finish)]);
    }

    #[test]
    fn the_cause_is_set_and_switched_back() {
        let mut schedule = repeating("Cancer", &Weekday::ALL, &[window("06:00", "23:00")]);
        schedule.cause = Some("cancer".to_string());
        let mut test = Test::with(vec![schedule]);
        test.check(monday(5, 59));
        assert_eq!(
            test.check(monday(6, 0)).steps,
            vec![Step::Do(Act::Fold), Step::SetCause("cancer".to_string())]
        );
        assert_eq!(test.memory.cause_before.as_deref(), Some("any"));
        test.check(monday(22, 59));
        assert_eq!(
            test.check(monday(23, 0)).steps,
            vec![Step::Do(Act::Finish), Step::SetCause("any".to_string())]
        );
        assert_eq!(test.memory.cause_set, None);

        // Next day you choose Diabetes in Web Control during the window: it
        // stays when the window ends.
        test.check(monday(29, 59));
        test.check(monday(30, 0));
        test.client.as_mut().unwrap().cause = "diabetes".to_string();
        test.check(monday(46, 59));
        assert_eq!(test.check(monday(47, 0)).steps, vec![Step::Do(Act::Finish)]);
        // And the day after, Diabetes is what it switches back to.
        test.check(monday(53, 59));
        test.check(monday(54, 0));
        assert_eq!(test.memory.cause_before.as_deref(), Some("diabetes"));
    }

    #[test]
    fn only_causes_from_the_list_are_sent() {
        let mut schedule = repeating("New", &Weekday::ALL, &[window("06:00", "23:00")]);
        schedule.cause = Some("malaria".to_string());
        let mut test = Test::with(vec![schedule]);
        test.check(monday(5, 59));
        assert_eq!(test.check(monday(6, 0)).steps, vec![Step::Do(Act::Fold)]);
        test.causes.push("malaria".to_string());
        test.check(monday(29, 59));
        assert_eq!(
            test.check(monday(30, 0)).steps,
            vec![Step::Do(Act::Fold), Step::SetCause("malaria".to_string())]
        );
    }

    #[test]
    fn edits_that_cover_now_start_folding() {
        // "Fold until 3 PM" made at 10:00: folds at once.
        let mut test = Test::with(Vec::new());
        test.check(monday(10, 0));
        let old = test.schedules.clone();
        let today = Date::parse("2026-12-07").unwrap();
        let mut new = old.clone();
        new.list.push(once(
            "Fold until 3:00 PM",
            today,
            &[window("10:00", "15:00")],
        ));
        schedules_edited(&mut test.memory, &old, &new, &test.zone, monday(10, 0));
        test.schedules = new;
        assert_eq!(
            test.check(monday(10, 0) + 1).steps,
            vec![Step::Do(Act::Fold)]
        );
        // Switching it off again does not stop folding (Pause does).
        let old = test.schedules.clone();
        let mut new = old.clone();
        new.list[0].on = false;
        schedules_edited(&mut test.memory, &old, &new, &test.zone, monday(11, 0));
        test.schedules = new;
        assert_eq!(test.check(monday(11, 0) + 1).steps, vec![]);
        // An edit that changes nothing now does nothing.
        let old = test.schedules.clone();
        let mut new = old.clone();
        new.if_missed = IfMissed::Skip;
        schedules_edited(&mut test.memory, &old, &new, &test.zone, monday(12, 0));
        assert_eq!(test.memory.pending, None);
    }

    #[test]
    fn switching_schedules_off_switches_the_cause_back() {
        let mut schedule = repeating("Cancer", &Weekday::ALL, &[window("06:00", "23:00")]);
        schedule.cause = Some("cancer".to_string());
        let mut test = Test::with(vec![schedule]);
        test.check(monday(5, 59));
        test.check(monday(6, 0));
        let old = test.schedules.clone();
        let mut new = old.clone();
        new.on = false;
        schedules_edited(&mut test.memory, &old, &new, &test.zone, monday(9, 0));
        test.schedules = new;
        assert_eq!(
            test.check(monday(9, 0) + 1).steps,
            vec![Step::SetCause("any".to_string())]
        );
    }

    #[test]
    fn missed_across_a_clock_change() {
        // Asleep in Berlin from Saturday 28 March 2026 23:00 to Sunday
        // 09:00, across the night the clocks go forward. The 06:00 start
        // (04:00 UTC that day) was missed.
        let mut test = Test::every_day();
        test.zone = TestZone::europe_2026();
        test.schedules.if_missed = IfMissed::Apply;
        test.check(utc_of(2026, 3, 28, 22, 0));
        let outcome = test.check(utc_of(2026, 3, 29, 7, 0));
        assert_eq!(
            outcome.steps,
            vec![
                Step::Do(Act::Fold),
                Step::Report("Missed the 6:00 AM start: folding now".to_string())
            ]
        );
        assert_eq!(test.memory.pending, None);
    }

    #[test]
    fn a_clock_set_back_is_harmless() {
        let mut test = Test::every_day();
        test.check(monday(12, 0));
        assert_eq!(test.check(monday(5, 0)).steps, vec![]);
        // The 6:00 start comes again and is made again.
        assert_eq!(test.check(monday(6, 0)).steps, vec![Step::Do(Act::Fold)]);
    }

    /// What becomes of a waiting change after an edit: at 23:00 (or 6:00)
    /// the client is stopped, the edit is made half an hour later, and the
    /// client comes back (folding, or paused) at `back`. `crash`: the edit
    /// was saved, but the tray stopped before it saved its memory.
    fn after_an_edit(
        list: Vec<Schedule>,
        waits_from: i64,
        edit: &dyn Fn(&mut Schedules),
        crash: bool,
    ) -> Vec<Step> {
        let mut test = Test::with(list);
        test.check(waits_from - 60);
        let client = test.client.take();
        test.check(waits_from);
        assert!(test.memory.pending.is_some());
        let old = test.schedules.clone();
        edit(&mut test.schedules);
        if !crash {
            let new = test.schedules.clone();
            let now = waits_from + 1800;
            schedules_edited(&mut test.memory, &old, &new, &test.zone, now);
        }
        test.client = client;
        let is_end = waits_from == monday(23, 0);
        test.doing(if is_end {
            Doing::Folding
        } else {
            Doing::Paused
        });
        test.check(waits_from + 2700).steps
    }

    #[test]
    fn a_waiting_end_counts_as_long_as_its_schedule_is_on() {
        let every_day = || repeating("Every day", &Weekday::ALL, &[window("06:00", "23:00")]);
        let date = Date::parse("2026-12-07").unwrap();
        let finish = vec![Step::Do(Act::Finish)];
        type Edit = (&'static str, fn(&mut Schedules), bool);
        let edits: [Edit; 8] = [
            (
                "renamed",
                |all| all.list[0].name = "Nights".to_string(),
                true,
            ),
            (
                "other days",
                |all| all.list[0].days = vec![Weekday::Mon],
                true,
            ),
            (
                "an earlier end",
                |all| all.list[0].windows = vec![window("06:00", "22:00")],
                true,
            ),
            ("another one deleted", |all| drop(all.list.remove(1)), true),
            ("deleted", |all| drop(all.list.remove(0)), false),
            ("off", |all| all.list[0].on = false, false),
            ("all off", |all| all.on = false, false),
            ("nothing", |_| {}, true),
        ];
        for one_time in [false, true] {
            for (what, edit, counts) in edits {
                if one_time && what == "other days" {
                    continue;
                }
                for crash in [false, true] {
                    let mut first = every_day();
                    if one_time {
                        first = once("Every day", date, &[window("06:00", "23:00")]);
                    }
                    let other = repeating("Other", &[Weekday::Sun], &[window("06:00", "07:00")]);
                    let steps = after_an_edit(vec![first, other], monday(23, 0), &edit, crash);
                    let expected = if counts { finish.clone() } else { vec![] };
                    assert_eq!(
                        steps, expected,
                        "{what}, one-time {one_time}, crash {crash}"
                    );
                }
            }
        }
        // Finish became Pause: the schedule as it is now.
        let steps = after_an_edit(
            vec![every_day()],
            monday(23, 0),
            &|all| all.list[0].end_action = EndAction::Pause,
            false,
        );
        assert_eq!(steps, vec![Step::Do(Act::Pause)]);
    }

    #[test]
    fn a_waiting_start_counts_as_long_as_any_window_is_open() {
        let fold = vec![Step::Do(Act::Fold)];
        type Edit = (&'static str, fn(&mut Schedules), bool);
        let edits: [Edit; 5] = [
            ("the first deleted", |all| drop(all.list.remove(0)), true),
            ("the first off", |all| all.list[0].on = false, true),
            ("renamed", |all| all.list[0].name = "Days".to_string(), true),
            ("both deleted", |all| all.list.clear(), false),
            ("all off", |all| all.on = false, false),
        ];
        for (what, edit, counts) in edits {
            for crash in [false, true] {
                let list = vec![
                    repeating("Every day", &Weekday::ALL, &[window("06:00", "23:00")]),
                    repeating("Mondays", &[Weekday::Mon], &[window("06:00", "12:00")]),
                ];
                let steps = after_an_edit(list, monday(6, 0), &edit, crash);
                let expected = if counts { fold.clone() } else { vec![] };
                assert_eq!(steps, expected, "{what}, crash {crash}");
            }
        }
    }

    #[test]
    fn a_one_time_schedule_stays_on_until_its_end_was_made() {
        let date = Date::parse("2026-12-07").unwrap();
        let mut test = Test::with(vec![once("Once", date, &[window("06:00", "23:00")])]);
        test.check(monday(22, 59));
        let client = test.client.take();
        test.check(monday(23, 0));
        assert!(test.schedules.list[0].on, "its Finish still waits");
        test.client = client;
        test.doing(Doing::Folding);
        let outcome = test.check(monday(23, 45));
        assert_eq!(outcome.steps, vec![Step::Do(Act::Finish)]);
        assert!(outcome.schedules_changed && !test.schedules.list[0].on);
    }

    #[test]
    fn a_schedule_s_cause_is_switched_back_also_after_a_crash() {
        // Deleted during its window, and the tray stopped before it saved
        // what it remembers.
        let mut schedule = repeating("Cancer", &Weekday::ALL, &[window("06:00", "23:00")]);
        schedule.cause = Some("cancer".to_string());
        let mut test = Test::with(vec![schedule]);
        test.check(monday(5, 59));
        test.check(monday(6, 0));
        assert_eq!(test.client.as_ref().unwrap().cause, "cancer");
        test.schedules.list.clear();
        let steps = test.check(monday(9, 0)).steps;
        assert_eq!(steps, vec![Step::SetCause("any".to_string())]);
        assert_eq!(test.check(monday(9, 1)).steps, vec![]);
    }

    fn edit_then_checks(list: Vec<Schedule>, end: i64, edit: &dyn Fn(&mut Schedules)) -> Vec<Step> {
        let mut test = Test::with(list);
        test.check(end - 60);
        let client = test.client.take(); // on battery, say
        test.check(end);
        let old = test.schedules.clone();
        edit(&mut test.schedules);
        let new = test.schedules.clone();
        schedules_edited(&mut test.memory, &old, &new, &test.zone, end + 600);
        for second in 0..5 {
            test.check(end + 600 + second);
        }
        test.client = client;
        test.doing(Doing::Folding);
        test.check(end + 1800).steps
    }

    #[test]
    fn a_waiting_end_of_a_one_time_schedule_survives_new_times() {
        let date = Date::parse("2026-12-07").unwrap();
        let steps = edit_then_checks(
            vec![once("Once", date, &[window("06:00", "23:00")])],
            monday(23, 0),
            &|all| all.list[0].windows = vec![window("06:00", "22:30")],
        );
        assert_eq!(steps, vec![Step::Do(Act::Finish)]);
    }

    #[test]
    fn two_schedules_with_one_name_do_not_lend_each_other_their_end() {
        let mut evening = repeating("Weekdays", &Weekday::ALL, &[window("18:00", "23:00")]);
        evening.end_action = EndAction::Pause;
        let morning = repeating("Weekdays", &Weekday::ALL, &[window("06:00", "12:00")]);
        let steps = edit_then_checks(vec![evening, morning], monday(12, 0), &|all| {
            all.list[1].windows = vec![window("06:00", "11:30")]
        });
        // Nobody can say which one it was: rather nothing than the wrong end.
        // (Names given in the tray are never the same: schedule::free_name.)
        assert_eq!(steps, vec![]);
    }

    #[test]
    fn a_waiting_end_keeps_only_its_own_schedule_on() {
        // Two schedules with one name (written by hand): the end that waits
        // is the repeating one's.
        let date = Date::parse("2026-12-07").unwrap();
        let mut test = Test::with(vec![
            once("Work", date, &[window("06:00", "12:00")]),
            repeating("Work", &Weekday::ALL, &[window("18:00", "23:00")]),
        ]);
        test.check(monday(5, 0));
        test.check(monday(11, 59));
        test.client = None;
        test.check(monday(12, 0));
        test.check(monday(23, 30)); // It slept from noon on.
        test.check(monday(23, 31));
        let on = |test: &Test| test.schedules.list.iter().map(|s| s.on).collect::<Vec<_>>();
        assert_eq!(on(&test), [false, true]);
    }

    #[test]
    fn an_answer_while_the_client_is_away_is_asked_for_again() {
        let mut test = Test::every_day();
        test.doing(Doing::Folding);
        test.check(monday(22, 0));
        assert!(matches!(test.check(monday(23, 30)).steps[0], Step::Ask(_)));
        let client = test.client.take();
        test.check(monday(23, 31));
        test.answer(monday(23, 31), monday(23, 0), Some(IfMissed::Apply));
        test.client = client;
        let steps = test.check(monday(23, 32)).steps;
        assert!(matches!(steps[..], [Step::Ask(_)]), "{steps:?}");
        let answered = test.answer(monday(23, 33), monday(23, 0), Some(IfMissed::Apply));
        assert!(answered.steps.contains(&Step::Do(Act::Finish)));
    }

    #[test]
    fn the_cause_goes_back_while_a_missed_end_waits() {
        let mut schedule = repeating("Cancer", &Weekday::ALL, &[window("06:00", "23:00")]);
        schedule.cause = Some("cancer".to_string());
        let mut test = Test::with(vec![schedule]);
        test.can_ask = false; // the runner, at night
        test.check(monday(5, 59));
        test.check(monday(6, 0));
        test.check(monday(22, 0));
        test.check(monday(23, 30));
        test.check(monday(28, 0));
        assert_eq!(test.client.as_ref().unwrap().cause, "any");
    }

    #[test]
    fn a_waiting_end_does_not_stop_a_window_that_is_open() {
        for crash in [false, true] {
            let list = vec![repeating(
                "Every day",
                &Weekday::ALL,
                &[window("06:00", "23:00")],
            )];
            let late = |all: &mut Schedules| {
                all.list.push(repeating(
                    "Late",
                    &Weekday::ALL,
                    &[window("22:30", "23:59")],
                ))
            };
            let steps = after_an_edit(list, monday(23, 0), &late, crash);
            let wrong = [Step::Do(Act::Finish), Step::Do(Act::Pause)];
            assert!(
                !steps.iter().any(|step| wrong.contains(step)),
                "crash {crash}: {steps:?}"
            );
        }
    }

    #[test]
    fn a_memory_file_of_tray_0_5_0_with_an_edit_in_it() {
        let mut test = Test::every_day();
        test.memory = serde_json::from_value(serde_json::json!({
            "last_checked": monday(10, 0), "cause_before": "any", "cause_set": "cancer",
            "linger_by_tray": true, "reports": ["kept"],
            "pending": {"missed": false, "change": {
                "at": monday(10, 0), "kind": "released", "cause": null, "schedule": "x"}},
        }))
        .unwrap();
        test.client.as_mut().unwrap().cause = "cancer".to_string();
        assert_eq!(
            test.check(monday(10, 1)).steps,
            vec![Step::SetCause("any".to_string())]
        );
        assert!(test.memory.linger_by_tray && test.memory.reports == ["kept"]);
    }

    #[test]
    fn an_end_that_waits_for_the_client_goes_with_its_schedule() {
        for edit in ["all off", "deleted", "another renamed"] {
            let mut test = Test::every_day();
            let other = repeating("Other", &[Weekday::Sun], &[window("06:00", "07:00")]);
            test.schedules.list.push(other);
            // The client is stopped (on battery) when the window ends.
            test.check(monday(22, 59));
            let client = test.client.take();
            test.check(monday(23, 0));
            let old = test.schedules.clone();
            match edit {
                "all off" => test.schedules.on = false,
                "deleted" => drop(test.schedules.list.remove(0)),
                _ => test.schedules.list[1].name = "Sundays".to_string(),
            }
            let new = test.schedules.clone();
            schedules_edited(&mut test.memory, &old, &new, &test.zone, monday(23, 30));
            // It starts again, folding.
            test.client = client;
            test.doing(Doing::Folding);
            let expected = match edit {
                "another renamed" => vec![Step::Do(Act::Finish)],
                _ => vec![],
            };
            assert_eq!(test.check(monday(23, 45)).steps, expected, "{edit}");
        }
    }

    #[test]
    fn the_fans_only_matter_while_something_computes() {
        use crate::state::ClientState;
        // Units as (group, state, why it may not run); the group "a" folds,
        // "off" is paused.
        let doing = |finish: bool, units: &[(&str, &str, Option<&str>)]| {
            let units = units.iter().map(|(group, state, why)| {
                let mut unit = serde_json::json!({"group": group, "state": state});
                if let Some(why) = why {
                    unit["pause_reason"] = (*why).into();
                }
                unit
            });
            let mut client = ClientState::new();
            client.apply(serde_json::json!({
                "info": {}, "config": {},
                "groups": {
                    "a": {"config": {"paused": false, "finish": finish}},
                    "off": {"config": {"paused": true}},
                },
                "units": units.collect::<Vec<_>>(),
            }));
            Doing::for_the_fans(&client.summary().unwrap())
        };
        let run = ("a", "RUN", None);
        assert_eq!(doing(false, &[run]), Doing::Folding);
        assert_eq!(doing(true, &[run]), Doing::Finishing);
        // Between two work units the fans stay up...
        assert_eq!(doing(false, &[]), Doing::Folding);
        assert_eq!(doing(false, &[("a", "UPLOAD", None)]), Doing::Folding);
        assert_eq!(doing(false, &[("a", "ASSIGN", None)]), Doing::Folding);
        // ...but not after the last one, however long its upload takes.
        let last = [("a", "UPLOAD", None), ("off", "RUN", Some("Paused"))];
        assert_eq!(doing(true, &last), Doing::Paused);
        assert_eq!(doing(true, &[]), Doing::Paused);
        assert_eq!(doing(true, &[run, last[0]]), Doing::Finishing);
        // The client itself waits.
        let waits = ("a", "RUN", Some("Waiting for idle system"));
        assert_eq!(doing(false, &[waits]), Doing::Paused);
        assert_eq!(doing(false, &[waits, run]), Doing::Folding);
    }

    #[test]
    fn what_the_client_is_doing() {
        use crate::state::{Group, Status};
        let summary = |groups: &[(bool, bool)]| Summary {
            status: Status::Folding,
            reason: String::new(),
            groups: groups
                .iter()
                .enumerate()
                .map(|(i, (paused, finishing))| Group {
                    name: format!("g{i}"),
                    paused: *paused,
                    finishing: *finishing,
                })
                .collect(),
            units: Vec::new(),
            ppd: 0,
            nvidia_unit_active: false,
            version: String::new(),
            web_url: String::new(),
            cause: "any".to_string(),
            waits: Vec::new(),
        };
        assert_eq!(Doing::of(&summary(&[(true, false)])), Doing::Paused);
        assert_eq!(Doing::of(&summary(&[(false, false)])), Doing::Folding);
        assert_eq!(Doing::of(&summary(&[(false, true)])), Doing::Finishing);
        // A paused group that is set to finish is still paused.
        assert_eq!(
            Doing::of(&summary(&[(true, true), (false, true)])),
            Doing::Finishing
        );
        assert_eq!(
            Doing::of(&summary(&[(true, false), (false, false)])),
            Doing::Folding
        );
        assert_eq!(Doing::of(&summary(&[])), Doing::Paused);
    }
}
