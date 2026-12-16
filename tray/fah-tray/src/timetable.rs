//! Works out from the schedules what should happen when.
//!
//! Everything here is a plain function of the schedules, a time zone and a
//! moment, so it is easy to test (with the made-up zones in localtime.rs).
//! The words used:
//!
//! - A *run* is one window on one day: "Mon 06:00 to 23:00", turned into
//!   two moments (seconds since 1970, UTC) with `localtime::to_utc`, which
//!   takes care of the days the clocks change.
//! - Runs that overlap or touch form a *block*: folding goes on until the
//!   last of them ends, and that run's end action (Finish or Pause) is the
//!   one used. If two end at the same moment, the one listed first in the
//!   schedule file decides.
//! - A *change* is a moment where what the schedules want changes: a block
//!   starts (fold), a block ends (Finish or Pause), or the cause changes
//!   inside a block.
//! - The cause at a moment comes from the run that started most recently
//!   among those that ask for a cause; if none does, it is the usual cause.

use serde::{Deserialize, Serialize};
use std::cmp::Reverse;

use crate::fans::ScheduleFans;
use crate::localtime::{self, DAY, MINUTE, Zone, weekday_of};
use crate::schedule::{EndAction, Schedule, Schedules};

/// How far ahead to look for the next change (and for the end of the
/// current window), and how far back to look for a missed change.
pub const LOOK_AHEAD: i64 = 8 * DAY;
pub const LOOK_BACK: i64 = 8 * DAY;

/// One window on one day.
#[derive(Debug, Clone, PartialEq)]
struct Run {
    start: i64,
    end: i64,
    /// Which schedule (its place in the file) and which of its windows.
    schedule: usize,
    window: usize,
    end_action: EndAction,
    cause: Option<String>,
    fans: ScheduleFans,
}

impl Run {
    /// Its place in the file: earlier schedules and windows come first.
    fn listed(&self) -> (usize, usize) {
        (self.schedule, self.window)
    }
}

/// Runs that overlap or touch: folding goes on from `start` to `end`.
#[derive(Debug, Clone)]
struct Block {
    start: i64,
    end: i64,
    /// The run whose end is the block's end (it decides the end action).
    last: Run,
    runs: Vec<Run>,
}

/// What a change does.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ChangeKind {
    /// Folding starts.
    Start,
    /// Folding goes on, for another cause.
    Cause,
    /// The last window ends: finish or pause.
    End(EndAction),
    /// The schedules were edited and no longer ask for folding now. Unlike
    /// `End` this changes nothing but the cause (see scheduler.rs).
    Released,
}

/// A moment where what the schedules want changes.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Change {
    /// When, in seconds since 1970 (UTC).
    pub at: i64,
    pub kind: ChangeKind,
    /// The cause wanted from then on; `None` for the usual cause.
    pub cause: Option<String>,
    /// The name of the schedule that makes the change, for messages.
    pub schedule: String,
}

/// What the schedules want at one moment, while they want folding.
#[derive(Debug, Clone, PartialEq)]
pub struct Folding {
    /// When this stretch of folding started.
    pub since: i64,
    /// When it ends, or `None` if not within LOOK_AHEAD (a schedule that
    /// folds around the clock).
    pub until: Option<i64>,
    /// What happens then.
    pub then: EndAction,
    /// The cause wanted now; `None` for the usual cause.
    pub cause: Option<String>,
    /// The schedule that asks for folding now (for the tooltip).
    pub schedule: String,
    /// What the windows going on now want from the fans, and the schedule
    /// that decides it.
    pub fans: ScheduleFans,
    pub fans_schedule: String,
    /// When that choice changes (another window starts or ends), or the
    /// block ends: the fans' own "until", which can be before `until`.
    pub fans_until: Option<i64>,
}

/// The blocks between two moments, worked out once.
struct Timetable<'a> {
    schedules: &'a Schedules,
    blocks: Vec<Block>,
    /// Blocks that end at or after this moment may go on beyond it.
    horizon: i64,
}

impl<'a> Timetable<'a> {
    /// The blocks around `from` to `to`: every block that touches that
    /// span, complete. A few extra days on each side make sure a block is
    /// never cut off inside the span; a window lasts at most a day (plus
    /// one hour where clocks fall back).
    fn new(schedules: &'a Schedules, zone: &dyn Zone, from: i64, to: i64) -> Timetable<'a> {
        let (first, _) = localtime::local_day_and_minute(zone, from);
        let (last, _) = localtime::local_day_and_minute(zone, to);
        let (first_day, last_day) = (first - 3, last + 3);
        let mut runs = Vec::new();
        if schedules.on {
            for (index, schedule) in schedules.list.iter().enumerate() {
                if schedule.on {
                    add_runs(&mut runs, schedule, index, zone, first_day, last_day);
                }
            }
        }
        // In time order; at the same moment, in the order of the file.
        runs.sort_by_key(|run| (run.start, run.listed()));
        Timetable {
            schedules,
            blocks: merge(runs),
            // The runs of the day after `last_day` were not added; one of
            // them could start at that day's midnight and join a block.
            horizon: localtime::to_utc(zone, (last_day + 1) * DAY),
        }
    }

    /// The name of the schedule a run belongs to.
    fn name(&self, run: &Run) -> String {
        self.schedules.list[run.schedule].name.clone()
    }

    /// Every change in a block, in time order. Its end only if the block
    /// surely ends there.
    fn changes_of(&self, block: &Block) -> Vec<Change> {
        let mut cause = cause_at(block, block.start);
        let mut changes = vec![Change {
            at: block.start,
            kind: ChangeKind::Start,
            cause: cause.clone(),
            schedule: self.name(run_at(block, block.start)),
        }];
        // The cause can only change where a run starts or ends.
        let mut moments: Vec<i64> = block
            .runs
            .iter()
            .flat_map(|run| [run.start, run.end])
            .filter(|moment| *moment > block.start && *moment < block.end)
            .collect();
        moments.sort();
        moments.dedup();
        for moment in moments {
            let now = cause_at(block, moment);
            if now != cause {
                changes.push(Change {
                    at: moment,
                    kind: ChangeKind::Cause,
                    cause: now.clone(),
                    schedule: self.name(run_at(block, moment)),
                });
                cause = now;
            }
        }
        if block.end < self.horizon {
            changes.push(Change {
                at: block.end,
                kind: ChangeKind::End(block.last.end_action),
                cause: None,
                schedule: self.name(&block.last),
            });
        }
        changes
    }

    /// The changes after `after`, up to and including `until`.
    fn changes(&self, after: i64, until: i64) -> Vec<Change> {
        self.blocks
            .iter()
            .flat_map(|block| self.changes_of(block))
            .filter(|change| change.at > after && change.at <= until)
            .collect()
    }

    /// What the schedules want at `moment`: `Some` while a window is open.
    fn wanted_at(&self, moment: i64) -> Option<Folding> {
        let block = self
            .blocks
            .iter()
            .find(|block| block.start <= moment && moment < block.end)?;
        let run = run_at(block, moment);
        // The same choice as `fans_until` below works with.
        let fans_run = fans_run_at(block, moment).unwrap_or(run);
        // The first moment the fans' choice is different.
        // By the schedule's place in the file, not its name: two schedules
        // can share a name.
        let choice = |at: i64| fans_run_at(block, at).map(|run| (run.fans, run.schedule));
        let now = choice(moment);
        let mut changes: Vec<i64> = block
            .runs
            .iter()
            .flat_map(|run| [run.start, run.end])
            .filter(|at| *at > moment && *at < block.end)
            .collect();
        changes.sort_unstable();
        let fans_end = changes
            .into_iter()
            .find(|at| choice(*at) != now)
            .unwrap_or(block.end);
        Some(Folding {
            since: block.start,
            until: (block.end < self.horizon).then_some(block.end),
            then: block.last.end_action,
            cause: cause_at(block, moment),
            schedule: self.name(run),
            fans: fans_run.fans,
            fans_schedule: self.name(fans_run),
            fans_until: (fans_end < self.horizon).then_some(fans_end),
        })
    }
}

/// Adds the runs of one schedule on the local days `first_day` to
/// `last_day` (days since 1970).
fn add_runs(
    runs: &mut Vec<Run>,
    schedule: &Schedule,
    index: usize,
    zone: &dyn Zone,
    first_day: i64,
    last_day: i64,
) {
    for day in first_day..=last_day {
        let runs_today = match schedule.date {
            Some(date) => date.days() == day,
            None => schedule.days.contains(&weekday_of(day)),
        };
        if !runs_today {
            continue;
        }
        for (number, window) in schedule.windows.iter().enumerate() {
            // Local times first ("day 20794, 06:00"), then the real moments.
            let start = day * DAY + i64::from(window.start.0) * MINUTE;
            let end_day = if window.crosses_midnight() {
                day + 1
            } else {
                day
            };
            let end = end_day * DAY + i64::from(window.end.0) * MINUTE;
            let (start, end) = (localtime::to_utc(zone, start), localtime::to_utc(zone, end));
            // A window that lies wholly in the hour skipped when clocks
            // spring forward never happens.
            if end > start {
                runs.push(Run {
                    start,
                    end,
                    schedule: index,
                    window: number,
                    end_action: schedule.end_action,
                    cause: schedule.cause.clone(),
                    fans: schedule.fans,
                });
            }
        }
    }
}

/// Joins runs (in time order) that overlap or touch into blocks.
fn merge(runs: Vec<Run>) -> Vec<Block> {
    let mut blocks: Vec<Block> = Vec::new();
    for run in runs {
        match blocks.last_mut() {
            // Starts before (or just as) the block ends: folding goes on.
            Some(block) if run.start <= block.end => {
                let ends_later = run.end > block.end;
                let same_end_listed_first =
                    run.end == block.end && run.listed() < block.last.listed();
                if ends_later || same_end_listed_first {
                    block.end = run.end;
                    block.last = run.clone();
                }
                block.runs.push(run);
            }
            _ => blocks.push(Block {
                start: run.start,
                end: run.end,
                last: run.clone(),
                runs: vec![run],
            }),
        }
    }
    blocks
}

/// The run that decides the cause at `moment`: of the runs going on then
/// that ask for a cause, the one that started last (the one listed first if
/// they started together). `None` if no run going on asks for a cause.
fn deciding_run(block: &Block, moment: i64) -> Option<&Run> {
    block
        .runs
        .iter()
        .filter(|run| run.start <= moment && moment < run.end && run.cause.is_some())
        .max_by_key(|run| (run.start, Reverse(run.listed())))
}

/// The run that speaks for `block` at `moment`, for messages: the one that
/// decides the cause, or else the one going on then that started last.
fn run_at(block: &Block, moment: i64) -> &Run {
    deciding_run(block, moment)
        .or_else(|| {
            block
                .runs
                .iter()
                .filter(|run| run.start <= moment && moment < run.end)
                .max_by_key(|run| (run.start, Reverse(run.listed())))
        })
        .unwrap_or(&block.runs[0])
}

/// The run that decides the fans at `moment`, like the cause: of the runs
/// going on then that make a choice of their own (not "the general
/// setting"), the one that started last. `None` if none does.
fn fans_run(block: &Block, moment: i64) -> Option<&Run> {
    block
        .runs
        .iter()
        .filter(|run| run.start <= moment && moment < run.end && run.fans != ScheduleFans::General)
        .max_by_key(|run| (run.start, Reverse(run.listed())))
}

/// The run whose fan choice counts at `moment`: `fans_run`, or else the
/// run going on then (whose choice is the general setting).
fn fans_run_at(block: &Block, moment: i64) -> Option<&Run> {
    fans_run(block, moment).or_else(|| {
        block
            .runs
            .iter()
            .filter(|run| run.start <= moment && moment < run.end)
            .max_by_key(|run| (run.start, Reverse(run.listed())))
    })
}

/// The cause wanted at `moment` in `block`; `None` for the usual cause.
fn cause_at(block: &Block, moment: i64) -> Option<String> {
    deciding_run(block, moment).and_then(|run| run.cause.clone())
}

// --- What the rest of the program asks --------------------------------------

/// What the schedules want at `moment`: `Some` while a window is open,
/// `None` outside every window (or with schedules switched off).
pub fn wanted_at(schedules: &Schedules, zone: &dyn Zone, moment: i64) -> Option<Folding> {
    Timetable::new(schedules, zone, moment, moment + LOOK_AHEAD).wanted_at(moment)
}

/// The changes after `after`, up to and including `until`, in time order.
pub fn changes_between(
    schedules: &Schedules,
    zone: &dyn Zone,
    after: i64,
    until: i64,
) -> Vec<Change> {
    Timetable::new(schedules, zone, after, until).changes(after, until)
}

/// The first change after `now`, if there is one within LOOK_AHEAD.
pub fn next_change(schedules: &Schedules, zone: &dyn Zone, now: i64) -> Option<Change> {
    changes_between(schedules, zone, now, now + LOOK_AHEAD)
        .into_iter()
        .next()
}

/// The latest change after `after`, up to and including `now` (looking back
/// at most LOOK_BACK: only the latest one matters).
pub fn last_change(schedules: &Schedules, zone: &dyn Zone, after: i64, now: i64) -> Option<Change> {
    let after = after.max(now - LOOK_BACK);
    if after >= now {
        return None;
    }
    changes_between(schedules, zone, after, now).pop()
}

/// The one-time schedules (their places in the list) with a window that
/// starts or ends at `moment`: the ones that made a change then.
pub fn one_time_schedules_at(schedules: &Schedules, zone: &dyn Zone, moment: i64) -> Vec<usize> {
    let mut found = Vec::new();
    for (index, schedule) in schedules.list.iter().enumerate() {
        let Some(date) = schedule.date else { continue };
        let mut runs = Vec::new();
        add_runs(&mut runs, schedule, index, zone, date.days(), date.days());
        if runs
            .iter()
            .any(|run| run.start == moment || run.end == moment)
        {
            found.push(index);
        }
    }
    found
}

/// The one-time schedules (their places in the list) that are still on but
/// whose windows have all ended by `now`: they switch themselves off.
pub fn finished_one_time(schedules: &Schedules, zone: &dyn Zone, now: i64) -> Vec<usize> {
    let mut found = Vec::new();
    for (index, schedule) in schedules.list.iter().enumerate() {
        let Some(date) = schedule.date else { continue };
        if !schedule.on {
            continue;
        }
        // The end of the last window, which may be the next day. A window
        // that never happens (skipped by a clock change) counts as ended at
        // its start.
        let last_end = schedule
            .windows
            .iter()
            .map(|window| {
                let end_day = date.days() + i64::from(window.crosses_midnight());
                let start = date.days() * DAY + i64::from(window.start.0) * MINUTE;
                let end = end_day * DAY + i64::from(window.end.0) * MINUTE;
                localtime::to_utc(zone, end).max(localtime::to_utc(zone, start))
            })
            .max();
        if last_end.is_some_and(|end| end <= now) {
            found.push(index);
        }
    }
    found
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::localtime::{Date, TestZone, Weekday, at_local, utc_of};
    use crate::schedule::tests::{once, repeating, window};
    use Weekday::*;

    /// Schedules with the given list, switched on.
    fn with(list: Vec<Schedule>) -> Schedules {
        Schedules {
            list,
            ..Schedules::default()
        }
    }

    /// The changes as "at, kind, cause" lines in local time, to compare
    /// easily: "Mon 06:00 start", "Mon 23:00 end finish", "Tue 10:00 cause
    /// cancer".
    fn describe(zone: &dyn Zone, changes: &[Change]) -> Vec<String> {
        changes
            .iter()
            .map(|change| {
                let (day, minute) = localtime::local_day_and_minute(zone, change.at);
                let when = format!(
                    "{} {:02}:{:02}",
                    weekday_of(day).short_name(),
                    minute / 60,
                    minute % 60
                );
                let what = match change.kind {
                    ChangeKind::Start => "start".to_string(),
                    ChangeKind::Cause => "cause".to_string(),
                    ChangeKind::End(action) => format!("end {}", action.key()),
                    ChangeKind::Released => "released".to_string(),
                };
                match &change.cause {
                    Some(cause) => format!("{when} {what} {cause}"),
                    None => format!("{when} {what}"),
                }
            })
            .collect()
    }

    /// The changes in the week starting Monday 7 December 2026 00:00 local.
    fn week(schedules: &Schedules, zone: &dyn Zone) -> Vec<String> {
        let from = at_local(zone, 2026, 12, 7, 0, 0);
        let to = at_local(zone, 2026, 12, 14, 0, 0);
        describe(zone, &changes_between(schedules, zone, from - 1, to - 1))
    }

    #[test]
    fn every_day_from_six_to_eleven() {
        let zone = TestZone::europe_2026();
        let schedules = with(vec![repeating(
            "Every day",
            &Weekday::ALL,
            &[window("06:00", "23:00")],
        )]);
        let changes = week(&schedules, &zone);
        assert_eq!(changes.len(), 14);
        assert_eq!(
            &changes[..3],
            ["Mon 06:00 start", "Mon 23:00 end finish", "Tue 06:00 start"]
        );

        // Inside the window: fold until 23:00, then Finish.
        let noon = at_local(&zone, 2026, 12, 7, 12, 0);
        let folding = wanted_at(&schedules, &zone, noon).unwrap();
        assert_eq!(folding.since, at_local(&zone, 2026, 12, 7, 6, 0));
        assert_eq!(folding.until, Some(at_local(&zone, 2026, 12, 7, 23, 0)));
        assert_eq!(folding.then, EndAction::Finish);
        assert_eq!(folding.schedule, "Every day");
        // The start is inside, the end is not.
        assert!(wanted_at(&schedules, &zone, folding.since).is_some());
        assert!(wanted_at(&schedules, &zone, folding.until.unwrap()).is_none());
        assert!(wanted_at(&schedules, &zone, at_local(&zone, 2026, 12, 7, 5, 59)).is_none());

        let next = next_change(&schedules, &zone, noon).unwrap();
        assert_eq!(next.at, at_local(&zone, 2026, 12, 7, 23, 0));
        assert_eq!(next.kind, ChangeKind::End(EndAction::Finish));
        let last = last_change(&schedules, &zone, noon - 7 * 3600, noon).unwrap();
        assert_eq!(last.kind, ChangeKind::Start);
        assert_eq!(last_change(&schedules, &zone, noon - 60, noon), None);
    }

    #[test]
    fn the_fans_name_and_end_come_from_the_same_window() {
        use crate::fans::ScheduleFans;
        let zone = TestZone::utc();
        // Both on the general setting; A has a cause (which decides the
        // cause, not the fans).
        let mut a = repeating("A", &Weekday::ALL, &[window("08:00", "17:00")]);
        a.cause = Some("cancer".to_string());
        let b = repeating("B", &Weekday::ALL, &[window("12:00", "20:00")]);
        let schedules = with(vec![a, b]);
        let at = |hour| wanted_at(&schedules, &zone, utc_of(2026, 12, 7, hour, 0)).unwrap();
        let morning = at(9);
        assert_eq!(morning.fans, ScheduleFans::General);
        assert_eq!(morning.fans_schedule, "A");
        assert_eq!(morning.fans_until, Some(utc_of(2026, 12, 7, 12, 0)));
        let afternoon = at(13);
        assert_eq!(afternoon.fans_schedule, "B");
        assert_eq!(afternoon.fans_until, Some(utc_of(2026, 12, 7, 20, 0)));
    }

    #[test]
    fn two_schedules_with_one_name_still_end_the_fans_at_their_own_time() {
        use crate::fans::{Goal, ScheduleFans};
        let zone = TestZone::utc();
        let mut first = repeating("Work", &Weekday::ALL, &[window("08:00", "17:00")]);
        first.fans = ScheduleFans::Goal(Goal::Max);
        let mut second = repeating("Work", &Weekday::ALL, &[window("12:00", "20:00")]);
        second.fans = ScheduleFans::Goal(Goal::Max);
        let schedules = with(vec![first, second]);
        let morning = wanted_at(&schedules, &zone, utc_of(2026, 12, 7, 9, 0)).unwrap();
        // The second Work takes over at noon.
        assert_eq!(morning.fans_until, Some(utc_of(2026, 12, 7, 12, 0)));
    }

    #[test]
    fn the_fans_of_overlapping_windows_follow_the_latest_choice() {
        use crate::fans::{Goal, ScheduleFans};
        let zone = TestZone::utc();
        // Work 08:00-17:00 with Max; a lunch window 12:00-13:00 that
        // leaves the fans alone; an evening 16:00-20:00 on the general
        // setting.
        let mut work = repeating("Work", &Weekday::ALL, &[window("08:00", "17:00")]);
        work.fans = ScheduleFans::Goal(Goal::Max);
        let mut lunch = repeating("Lunch", &Weekday::ALL, &[window("12:00", "13:00")]);
        lunch.fans = ScheduleFans::Leave;
        let evening = repeating("Evening", &Weekday::ALL, &[window("16:00", "20:00")]);
        let schedules = with(vec![work, lunch, evening]);
        let at = |hour, minute| wanted_at(&schedules, &zone, utc_of(2026, 12, 7, hour, minute));
        let morning = at(9, 0).unwrap();
        assert_eq!(morning.fans, ScheduleFans::Goal(Goal::Max));
        assert_eq!(morning.fans_schedule, "Work");
        // One block from 08:00 to 20:00, but Lunch's choice starts at
        // 12:00: the fans' own "until".
        assert_eq!(morning.until, Some(utc_of(2026, 12, 7, 20, 0)));
        assert_eq!(morning.fans_until, Some(utc_of(2026, 12, 7, 12, 0)));
        // From 13:00 Work's Max again, until Work ends at 17:00 (Evening,
        // from 16:00, makes no choice of its own).
        assert_eq!(
            at(13, 0).unwrap().fans_until,
            Some(utc_of(2026, 12, 7, 17, 0))
        );
        let noon = at(12, 30).unwrap();
        assert_eq!(noon.fans, ScheduleFans::Leave);
        assert_eq!(noon.fans_schedule, "Lunch");
        // Evening makes no choice of its own: Work's Max still counts.
        assert_eq!(at(16, 30).unwrap().fans, ScheduleFans::Goal(Goal::Max));
        // After Work ends only Evening is left: the general setting.
        let late = at(18, 0).unwrap();
        assert_eq!(late.fans, ScheduleFans::General);
        assert_eq!(late.fans_schedule, "Evening");
        assert_eq!(late.fans_until, Some(utc_of(2026, 12, 7, 20, 0)));
        assert_eq!(at(20, 0), None);
    }

    #[test]
    fn weekdays_only_and_several_windows_a_day() {
        let zone = TestZone::utc();
        let schedules = with(vec![repeating(
            "Weekdays",
            &[Mon, Tue, Wed, Thu, Fri],
            &[window("18:00", "23:00"), window("06:00", "08:00")],
        )]);
        let changes = week(&schedules, &zone);
        assert_eq!(changes.len(), 20);
        assert_eq!(
            &changes[..4],
            [
                "Mon 06:00 start",
                "Mon 08:00 end finish",
                "Mon 18:00 start",
                "Mon 23:00 end finish"
            ]
        );
        assert_eq!(changes[19], "Fri 23:00 end finish");
        // From Friday night, the next change is on Monday.
        let friday_night = utc_of(2026, 12, 11, 23, 30);
        let next = next_change(&schedules, &zone, friday_night).unwrap();
        assert_eq!(next.at, utc_of(2026, 12, 14, 6, 0));
    }

    #[test]
    fn a_window_across_midnight_belongs_to_the_day_it_starts() {
        let zone = TestZone::utc();
        let mut nights = repeating("Friday nights", &[Fri], &[window("22:00", "06:00")]);
        nights.end_action = EndAction::Pause;
        let schedules = with(vec![nights]);
        assert_eq!(
            week(&schedules, &zone),
            ["Fri 22:00 start", "Sat 06:00 end pause"]
        );
        // Saturday 03:00 is in Friday's window; Friday 03:00 is not (no
        // Thursday window).
        assert!(wanted_at(&schedules, &zone, utc_of(2026, 12, 12, 3, 0)).is_some());
        assert!(wanted_at(&schedules, &zone, utc_of(2026, 12, 11, 3, 0)).is_none());
        // A window started on Sunday 6 December runs into Monday morning,
        // seen from inside the week too.
        let schedules = with(vec![repeating("Sun", &[Sun], &[window("22:00", "06:00")])]);
        assert_eq!(
            week(&schedules, &zone),
            ["Mon 06:00 end finish", "Sun 22:00 start"]
        );
    }

    #[test]
    fn around_the_clock() {
        let zone = TestZone::utc();
        // The same start and end: 24 hours. Every day: one endless block.
        let schedules = with(vec![repeating(
            "Always",
            &Weekday::ALL,
            &[window("00:00", "00:00")],
        )]);
        assert_eq!(week(&schedules, &zone), Vec::<String>::new());
        let folding = wanted_at(&schedules, &zone, utc_of(2026, 12, 9, 15, 0)).unwrap();
        assert_eq!(folding.until, None, "no end in sight");
        assert_eq!(
            next_change(&schedules, &zone, utc_of(2026, 12, 9, 15, 0)),
            None
        );
        // Weekdays only: from Monday 00:00 to Saturday 00:00, in one go.
        let schedules = with(vec![repeating(
            "Weekdays",
            &[Mon, Tue, Wed, Thu, Fri],
            &[window("00:00", "00:00")],
        )]);
        assert_eq!(
            week(&schedules, &zone),
            ["Mon 00:00 start", "Sat 00:00 end finish"]
        );
    }

    #[test]
    fn overlapping_windows_fold_until_the_last_one_ends() {
        let zone = TestZone::utc();
        let mut mornings = repeating("Mornings", &[Mon], &[window("06:00", "12:00")]);
        mornings.end_action = EndAction::Pause;
        let days = repeating("Days", &[Mon], &[window("10:00", "18:00")]);
        let schedules = with(vec![mornings.clone(), days.clone()]);
        // One block from 06:00 to 18:00, ending with Days' Finish.
        assert_eq!(
            week(&schedules, &zone),
            ["Mon 06:00 start", "Mon 18:00 end finish"]
        );
        let folding = wanted_at(&schedules, &zone, utc_of(2026, 12, 7, 11, 0)).unwrap();
        assert_eq!(folding.until, Some(utc_of(2026, 12, 7, 18, 0)));
        assert_eq!(folding.then, EndAction::Finish);

        // The same end: the schedule listed first decides (Mornings, Pause).
        let mut days_until_noon = days.clone();
        days_until_noon.windows = vec![window("10:00", "12:00")];
        let schedules = with(vec![mornings.clone(), days_until_noon.clone()]);
        assert_eq!(
            week(&schedules, &zone),
            ["Mon 06:00 start", "Mon 12:00 end pause"]
        );
        let schedules = with(vec![days_until_noon, mornings.clone()]);
        assert_eq!(
            week(&schedules, &zone),
            ["Mon 06:00 start", "Mon 12:00 end finish"]
        );

        // Windows that touch (12:00 to 12:00) join up: no stop at noon.
        let mut afternoons = days;
        afternoons.windows = vec![window("12:00", "15:00")];
        let schedules = with(vec![mornings.clone(), afternoons]);
        assert_eq!(
            week(&schedules, &zone),
            ["Mon 06:00 start", "Mon 15:00 end finish"]
        );

        // Two windows of one schedule overlapping each other.
        let mut both = mornings;
        both.windows = vec![window("06:00", "09:00"), window("08:00", "10:00")];
        let schedules = with(vec![both]);
        assert_eq!(
            week(&schedules, &zone),
            ["Mon 06:00 start", "Mon 10:00 end pause"]
        );
    }

    #[test]
    fn the_cause_follows_the_window_that_started_last() {
        let zone = TestZone::utc();
        let mut cancer = repeating("Cancer days", &[Tue], &[window("06:00", "14:00")]);
        cancer.cause = Some("cancer".to_string());
        let mut evenings = repeating("Evenings", &[Tue], &[window("12:00", "20:00")]);
        evenings.cause = Some("alzheimers".to_string());
        let usual = repeating("Usual", &[Tue], &[window("10:00", "22:00")]);
        let schedules = with(vec![cancer, evenings, usual]);
        assert_eq!(
            week(&schedules, &zone),
            [
                "Tue 06:00 start cancer",
                "Tue 12:00 cause alzheimers",
                // From 20:00 only "Usual" is left: the usual cause.
                "Tue 20:00 cause",
                "Tue 22:00 end finish",
            ]
        );
        let at_one = wanted_at(&schedules, &zone, utc_of(2026, 12, 8, 13, 0)).unwrap();
        assert_eq!(at_one.cause.as_deref(), Some("alzheimers"));
        assert_eq!(at_one.schedule, "Evenings");
        let at_nine = wanted_at(&schedules, &zone, utc_of(2026, 12, 8, 21, 0)).unwrap();
        assert_eq!(at_nine.cause, None);
        assert_eq!(at_nine.schedule, "Usual");
    }

    #[test]
    fn switched_off_schedules_do_nothing() {
        let zone = TestZone::utc();
        let mut off = repeating("Off", &Weekday::ALL, &[window("06:00", "23:00")]);
        off.on = false;
        assert_eq!(week(&with(vec![off]), &zone), Vec::<String>::new());
        let mut all_off = with(vec![repeating(
            "On",
            &Weekday::ALL,
            &[window("06:00", "23:00")],
        )]);
        all_off.on = false;
        assert_eq!(week(&all_off, &zone), Vec::<String>::new());
        assert_eq!(wanted_at(&all_off, &zone, utc_of(2026, 12, 7, 12, 0)), None);
    }

    #[test]
    fn one_time_schedules() {
        let zone = TestZone::utc();
        let wednesday = Date::parse("2026-12-09").unwrap();
        let schedules = with(vec![once(
            "Late shift",
            wednesday,
            &[window("20:00", "02:00")],
        )]);
        assert_eq!(
            week(&schedules, &zone),
            ["Wed 20:00 start", "Thu 02:00 end finish"]
        );
        // Still on until its window has ended, the next day at 02:00.
        let before = utc_of(2026, 12, 10, 1, 59);
        assert_eq!(
            finished_one_time(&schedules, &zone, before),
            Vec::<usize>::new()
        );
        let after = utc_of(2026, 12, 10, 2, 0);
        assert_eq!(finished_one_time(&schedules, &zone, after), vec![0]);
        // The schedule that started or ended something at a moment.
        assert_eq!(
            one_time_schedules_at(&schedules, &zone, utc_of(2026, 12, 9, 20, 0)),
            vec![0]
        );
        assert_eq!(
            one_time_schedules_at(&schedules, &zone, utc_of(2026, 12, 9, 21, 0)),
            Vec::<usize>::new()
        );
        // Repeating schedules never finish.
        let daily = with(vec![repeating(
            "Daily",
            &[Wed],
            &[window("01:00", "02:00")],
        )]);
        assert_eq!(finished_one_time(&daily, &zone, after), Vec::<usize>::new());
    }

    #[test]
    fn daylight_saving_time_starts() {
        // Sunday 29 March 2026 in Central Europe: 02:00 becomes 03:00.
        let zone = TestZone::europe_2026();
        let sunday = Date::parse("2026-03-29").unwrap();
        let day = |windows: &[_]| with(vec![once("DST", sunday, windows)]);

        // 06:00 to 23:00 is one hour shorter that day, at the right times.
        let schedules = day(&[window("06:00", "23:00")]);
        let folding = wanted_at(&schedules, &zone, utc_of(2026, 3, 29, 10, 0)).unwrap();
        assert_eq!(folding.since, utc_of(2026, 3, 29, 4, 0)); // 06:00 CEST
        assert_eq!(folding.until, Some(utc_of(2026, 3, 29, 21, 0))); // 23:00 CEST
        // From 01:00 to 03:30: 01:00 CET is 00:00 UTC, 03:30 CEST 01:30 UTC.
        let schedules = day(&[window("01:00", "03:30")]);
        let folding = wanted_at(&schedules, &zone, utc_of(2026, 3, 29, 0, 30)).unwrap();
        assert_eq!(folding.since, utc_of(2026, 3, 29, 0, 0));
        assert_eq!(folding.until, Some(utc_of(2026, 3, 29, 1, 30)));
        // A window starting in the skipped hour starts at 03:00.
        let schedules = day(&[window("02:30", "05:00")]);
        let folding = wanted_at(&schedules, &zone, utc_of(2026, 3, 29, 2, 0)).unwrap();
        assert_eq!(folding.since, utc_of(2026, 3, 29, 1, 0));
        // A window wholly inside the skipped hour never happens, and the
        // one-time schedule still finishes.
        let schedules = day(&[window("02:15", "02:45")]);
        let from = utc_of(2026, 3, 28, 0, 0);
        assert_eq!(
            changes_between(&schedules, &zone, from, from + 3 * DAY),
            vec![]
        );
        assert_eq!(
            finished_one_time(&schedules, &zone, utc_of(2026, 3, 29, 1, 0)),
            vec![0]
        );
        // A daily 06:00 start stays at 06:00 on the wall clock across the
        // change: 05:00 UTC before, 04:00 UTC after.
        let daily = with(vec![repeating(
            "Daily",
            &Weekday::ALL,
            &[window("06:00", "07:00")],
        )]);
        let starts: Vec<i64> = changes_between(&daily, &zone, from, from + 3 * DAY)
            .iter()
            .filter(|change| change.kind == ChangeKind::Start)
            .map(|change| change.at)
            .collect();
        assert_eq!(
            starts,
            [
                utc_of(2026, 3, 28, 5, 0),
                utc_of(2026, 3, 29, 4, 0),
                utc_of(2026, 3, 30, 4, 0)
            ]
        );
    }

    #[test]
    fn daylight_saving_time_ends() {
        // Sunday 25 October 2026: 03:00 becomes 02:00, so 02:00 to 02:59
        // happen twice.
        let zone = TestZone::europe_2026();
        let sunday = Date::parse("2026-10-25").unwrap();
        // Midnight to 06:00 lasts seven hours that day.
        let schedules = with(vec![once("Night", sunday, &[window("00:00", "06:00")])]);
        let folding = wanted_at(&schedules, &zone, utc_of(2026, 10, 25, 1, 0)).unwrap();
        assert_eq!(folding.until.unwrap() - folding.since, 7 * 3600);
        // A window from 02:30 starts the first time 02:30 comes round and
        // ends at 02:45 the first time too: a quarter of an hour.
        let schedules = with(vec![once("Short", sunday, &[window("02:30", "02:45")])]);
        let from = utc_of(2026, 10, 24, 0, 0);
        let changes = changes_between(&schedules, &zone, from, from + 3 * DAY);
        assert_eq!(changes.len(), 2);
        assert_eq!(changes[0].at, utc_of(2026, 10, 25, 0, 30));
        assert_eq!(changes[1].at, utc_of(2026, 10, 25, 0, 45));
        // A daily window across the night of the change: Saturday 22:00 to
        // Sunday 06:00 is nine hours.
        let nights = with(vec![repeating(
            "Nights",
            &[Sat],
            &[window("22:00", "06:00")],
        )]);
        let folding = wanted_at(&nights, &zone, utc_of(2026, 10, 25, 1, 0)).unwrap();
        assert_eq!(folding.since, utc_of(2026, 10, 24, 20, 0));
        assert_eq!(folding.until, Some(utc_of(2026, 10, 25, 5, 0)));
    }

    #[test]
    fn daylight_saving_time_in_the_us() {
        // Sunday 8 March 2026, US Eastern: 02:00 becomes 03:00. A window
        // from 01:00 to 04:00 lasts two hours.
        let zone = TestZone::us_eastern_2026();
        let sunday = Date::parse("2026-03-08").unwrap();
        let schedules = with(vec![once("Night", sunday, &[window("01:00", "04:00")])]);
        let folding = wanted_at(&schedules, &zone, utc_of(2026, 3, 8, 7, 0)).unwrap();
        assert_eq!(folding.until.unwrap() - folding.since, 2 * 3600);
        assert_eq!(folding.since, utc_of(2026, 3, 8, 6, 0));
    }

    #[test]
    fn changes_are_found_from_far_away() {
        // Looking back over two weeks only finds the latest change.
        let zone = TestZone::utc();
        let schedules = with(vec![repeating(
            "Daily",
            &Weekday::ALL,
            &[window("06:00", "23:00")],
        )]);
        let now = utc_of(2026, 12, 21, 7, 0);
        let last = last_change(&schedules, &zone, now - 14 * DAY, now).unwrap();
        assert_eq!(last.at, utc_of(2026, 12, 21, 6, 0));
        // Nothing after `now` counts; a clock set back gives nothing.
        assert_eq!(last_change(&schedules, &zone, now, now), None);
        assert_eq!(last_change(&schedules, &zone, now + 100, now), None);
    }
}
