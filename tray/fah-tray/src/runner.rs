//! Runs the schedules while you are logged out ("Run schedules when logged
//! out" in the Schedule menu).
//!
//! The tray only runs while you are logged in. For the rest of the time a
//! small systemd *user* timer, fah-tray-schedule.timer, starts
//! `fah-tray --run-schedule` once a minute. That run reads the same
//! schedule file, checks it once with the same code as the tray
//! (scheduler::check), tells the client what to do, and ends.
//!
//! Exactly one of the two acts on the schedules at a time: whoever holds
//! the *schedule lock* (a name in Linux's abstract socket namespace, like
//! the tray's single-instance lock in main.rs). The tray takes it when it
//! starts and keeps it; a run that finds it taken ends at once, so while
//! you are logged in the timer's runs do nothing.
//!
//! A user's timers normally stop when they log out. "Lingering"
//! (`loginctl enable-linger`) keeps that user's systemd running from boot
//! to shutdown, so the timer goes on. Turning lingering on for yourself
//! needs no password (polkit allows it by default); if polkit does ask, it
//! asks with its usual password dialog. No polkit rule is ever installed.
//!
//! What the runner cannot do is ask: with "If a schedule was missed: Ask
//! me" it changes nothing, and the tray asks at your next login. What it
//! did about a missed change is kept and shown as a notification then.

use std::collections::HashMap;
use std::fs;
use std::os::linux::net::SocketAddrExt;
use std::os::unix::fs::MetadataExt;
use std::os::unix::net::{SocketAddr, UnixListener};
use std::process::Command as Program;
use std::sync::mpsc::Sender;
use std::thread;
use std::time::{Duration, Instant};

use crate::causes;
use crate::client::{self, Command, FoldState};
use crate::config::Paths;
use crate::event::Event;
use crate::localtime::{self, Clock, LocalZone};
use crate::schedule;
use crate::scheduler::{self, Act, ClientNow, Doing, Situation, Step};
use crate::state::ClientState;

/// The systemd user timer that starts the runner every minute
/// (tray/extras/fah-tray-schedule.timer, installed in
/// /usr/lib/systemd/user/).
pub const TIMER: &str = "fah-tray-schedule.timer";

// --- The schedule lock ------------------------------------------------------

/// Claims `name` (plus the user id) in Linux's abstract socket namespace,
/// which needs no file and is given back when the process ends. `None`
/// if another process holds it.
pub fn claim(name: &str) -> Option<UnixListener> {
    // The user id, from the owner of /proc/self (this process). Unlike
    // $USER it is always set, and two users never share it.
    let uid = fs::metadata("/proc/self").ok()?.uid();
    let address = SocketAddr::from_abstract_name(format!("{name}-{uid}").as_bytes()).ok()?;
    UnixListener::bind_addr(&address).ok()
}

/// Held by whoever acts on the schedules: the tray, or one run of the
/// runner. Dropping it (or ending the process) gives it back.
pub struct ScheduleLock {
    /// `None` only in tests, which must not take the real lock.
    _held: Option<UnixListener>,
}

impl ScheduleLock {
    /// Takes the lock, or `None` if the tray or a run holds it.
    pub fn take() -> Option<ScheduleLock> {
        ScheduleLock::named("fah-tray-schedule")
    }

    fn named(name: &str) -> Option<ScheduleLock> {
        claim(name).map(|listener| ScheduleLock {
            _held: Some(listener),
        })
    }

    /// A lock that locks nothing, for the tray's tests.
    #[cfg(test)]
    pub fn for_tests() -> Option<ScheduleLock> {
        Some(ScheduleLock { _held: None })
    }
}

// --- One run ------------------------------------------------------------------

/// `fah-tray --run-schedule`: one check of the schedules. Returns the exit
/// code: 0, or 1 if the schedule file cannot be used. `lock`: a name for the
/// schedule lock; only a test gives one, to run beside your own tray.
pub fn run(lock: Option<String>) -> i32 {
    let taken = match lock {
        Some(name) => ScheduleLock::named(&name),
        None => ScheduleLock::take(),
    };
    let Some(_lock) = taken else {
        // The tray runs (or another run): it checks the schedules.
        return 0;
    };
    let paths = Paths::for_this_user();
    let (Some(schedule_file), Some(state_dir)) =
        (paths.schedule_file.clone(), paths.state_dir.clone())
    else {
        say(
            Level::Warning,
            "HOME is not set, so there is no schedule file",
        );
        return 1;
    };
    let causes = causes::known(paths.cause_cache.as_deref());
    let mut schedules = match schedule::load(&schedule_file, &causes) {
        Ok(schedules) => schedules,
        Err(problem) => {
            say(
                Level::Warning,
                &format!(
                    "{}: {problem}; no schedule is used",
                    schedule_file.display()
                ),
            );
            // Fans the tray turned up still go back: with no window and no
            // client, nothing wants them up and nothing new goes up.
            fans_and_reports(&paths, &state_dir, None, None);
            return 1;
        }
    };
    let loaded = schedules.clone();
    let memory_file = state_dir.join(scheduler::MEMORY_FILE);
    let mut memory = scheduler::load_memory(&memory_file);

    // The client, if it runs: its whole state comes as the first message.
    let mut connection = client::connect_once().ok();
    let client = connection.as_ref().and_then(|(_, state)| client_now(state));

    let zone = LocalZone::now();
    let clock = Clock::from_locale();
    let situation = Situation {
        zone: &zone,
        clock: &clock,
        now: localtime::now_utc(),
        client: client.as_ref(),
        causes: &causes,
        can_ask: false,
    };
    let outcome = scheduler::check(&mut memory, &mut schedules, &situation);

    let doing = client.as_ref().map_or(Doing::Paused, |client| client.doing);
    let (commands, reports) = commands_for(&outcome.steps, doing);
    if let Some((socket, _)) = connection.as_mut() {
        let mut last_sent = HashMap::new();
        for command in &commands {
            match client::send(socket, command, &mut last_sent) {
                Ok(()) => say(Level::Notice, &describe(command)),
                Err(error) => say(
                    Level::Warning,
                    &format!("could not tell the client: {error}"),
                ),
            }
        }
        client::close(socket);
    }
    // Shown as notifications by the tray at the next login.
    for report in reports {
        say(Level::Notice, &report);
        memory.reports.push(report);
    }

    // Not over an edit that you made by hand just now: the next run sees it.
    if outcome.schedules_changed
        && schedule::load(&schedule_file, &causes).is_ok_and(|now| now == loaded)
        && let Err(error) = schedule::save(&schedules, &schedule_file)
    {
        say(
            Level::Warning,
            &format!("cannot save {}: {error}", schedule_file.display()),
        );
    }
    if let Err(error) = scheduler::save_memory(&memory, &memory_file) {
        say(
            Level::Warning,
            &format!("cannot save {}: {error}", memory_file.display()),
        );
    }

    // The fans, as the tray would (fans/worker.rs). Last: that can take a
    // while, and what the schedules did is on the disk by now.
    let window = crate::timetable::wanted_at(&schedules, &zone, situation.now).map(|folding| {
        crate::fans::plan::WindowNow {
            fans: folding.fans,
            until: folding.fans_until,
            schedule: folding.fans_schedule,
        }
    });
    let doing = connection.as_ref().and_then(|(_, state)| fans_doing(state));
    fans_and_reports(&paths, &state_dir, window, doing);
    0
}

/// Checks the fans (check_fans), writes what it did to the journal and keeps
/// its notices for the tray, which shows them at the next login.
fn fans_and_reports(
    paths: &Paths,
    state_dir: &std::path::Path,
    window: Option<crate::fans::plan::WindowNow>,
    doing: Option<Doing>,
) {
    let lines = check_fans(paths, state_dir, window, doing);
    for line in &lines {
        say(Level::Notice, &format!("fans: {line}"));
    }
    let notices = lines.iter().filter_map(|line| line.strip_prefix("NOTICE "));
    let notices: Vec<String> = notices.map(str::to_string).collect();
    if notices.is_empty() {
        return;
    }
    let memory_file = state_dir.join(scheduler::MEMORY_FILE);
    let mut memory = scheduler::load_memory(&memory_file);
    memory.reports.extend(notices);
    if let Err(error) = scheduler::save_memory(&memory, &memory_file) {
        say(
            Level::Warning,
            &format!("cannot save {}: {error}", memory_file.display()),
        );
    }
}

/// The fans while you are logged out, if they matter at all: a
/// "Fans while folding" setting, a window with a fan choice of its own, or
/// fans the tray still has to put back. Returns lines for the journal; a
/// notification the tray should show at the next login starts "NOTICE ".
fn check_fans(
    paths: &Paths,
    state_dir: &std::path::Path,
    window: Option<crate::fans::plan::WindowNow>,
    doing: Option<Doing>,
) -> Vec<String> {
    use crate::fans::limits::RUNNER_STAYS;
    use crate::fans::worker::{FanInput, Places, Runs, Worker};
    let (config, _) = crate::config::load(paths.config_file.as_deref());
    let settings = config.fan_settings();
    let memory = crate::fans::plan::load(&state_dir.join(crate::fans::plan::MEMORY_FILE));
    let window_wants = window
        .as_ref()
        .is_some_and(|window| matches!(window.fans, crate::fans::ScheduleFans::Goal(_)));
    let pending = memory.held.is_some()
        || memory.restore.is_some()
        || memory.last.is_some()
        || !memory.others.is_empty();
    if settings.general.is_none() && !window_wants && !pending {
        return Vec::new();
    }
    let setup =
        crate::fans::Setup::real(paths.coolercontrol_token.clone(), settings.custom.clone());
    let places = Places::real(Some(state_dir.to_path_buf()), setup);
    // Not a disturbance by itself: the runner starts every minute. A gap
    // of more than two missed runs since the last check (sleep, a reboot)
    // still counts (limits::RUNNER_GAP).
    let mut worker = Worker::new(places, settings, crate::fans::open, Runs::LoggedOut);
    worker.set_input(FanInput {
        doing,
        window,
        active: true,
    });
    check_until_they_follow(&mut worker, RUNNER_STAYS)
}

/// Checks the fans once, and again until they were seen to follow. No check
/// starts after `stays`: one can take long, and the next run, or the tray,
/// may be waiting for the schedule lock.
fn check_until_they_follow(
    worker: &mut crate::fans::worker::Worker,
    stays: Duration,
) -> Vec<String> {
    let every = Duration::from_secs(crate::fans::limits::CHECK_EVERY as u64);
    let mut lines = Vec::new();
    let start = Instant::now();
    loop {
        if let Some(report) = worker.check(crate::fans::worker::now()) {
            lines.extend(report.log);
            if let Some(notice) = report.notice {
                lines.push(format!("NOTICE {}: {}", notice.title, notice.body));
            }
        }
        if !worker.unfinished() {
            return lines;
        }
        thread::sleep(every.min(stays.saturating_sub(start.elapsed())));
        if start.elapsed() >= stays {
            return lines;
        }
    }
}

/// The client as the schedules see it, from its whole state.
fn client_now(state: &serde_json::Value) -> Option<ClientNow> {
    let mut client = ClientState::new();
    client.apply(state.clone());
    let summary = client.summary()?;
    Some(ClientNow {
        doing: Doing::of(&summary),
        cause: summary.cause.clone(),
    })
}

/// What the client does as far as the fans care, from its whole state.
fn fans_doing(state: &serde_json::Value) -> Option<Doing> {
    let mut client = ClientState::new();
    client.apply(state.clone());
    client
        .summary()
        .map(|summary| Doing::for_the_fans(&summary))
}

/// What a run sends for the steps of a check, and the reports to keep for
/// the tray. There is no auto-pause while you are logged out, so this is
/// simpler than the tray's version (App::scheduled): only a Finish is
/// left out when every group is paused, since there is nothing to finish.
pub fn commands_for(steps: &[Step], doing: Doing) -> (Vec<Command>, Vec<String>) {
    let mut commands = Vec::new();
    let mut reports = Vec::new();
    for step in steps {
        match step {
            Step::Do(Act::Finish) if doing == Doing::Paused => {}
            Step::Do(act) => commands.push(Command::State {
                state: match act {
                    Act::Fold => FoldState::Fold,
                    Act::Finish => FoldState::Finish,
                    Act::Pause => FoldState::Pause,
                },
                group: None,
            }),
            Step::SetCause(cause) => commands.push(Command::Cause(cause.clone())),
            // Never asked for: the runner cannot ask (`can_ask: false`).
            Step::Ask(_) => {}
            Step::Report(report) => reports.push(report.clone()),
        }
    }
    (commands, reports)
}

/// A command in words, for the journal.
fn describe(command: &Command) -> String {
    match command {
        Command::State { state, .. } => format!("schedule: told the client to {}", state.as_str()),
        Command::Cause(cause) => format!("schedule: set the cause to {cause}"),
    }
}

/// How important a message is, for the journal.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Level {
    Warning,
    Notice,
}

/// Prints a message for `journalctl --user -u fah-tray-schedule`. Under
/// systemd (which sets $JOURNAL_STREAM) a "<4>" or "<5>" in front gives it
/// the level "warning" or "notice"; the service keeps only those
/// (LogLevelMax=notice), not systemd's own "Starting..." every minute.
fn say(level: Level, text: &str) {
    let under_systemd = std::env::var_os("JOURNAL_STREAM").is_some();
    eprintln!("{}", journal_line(level, text, under_systemd));
}

/// The line `say` prints.
fn journal_line(level: Level, text: &str, under_systemd: bool) -> String {
    match (under_systemd, level) {
        (true, Level::Warning) => format!("<4>{text}"),
        (true, Level::Notice) => format!("<5>{text}"),
        (false, _) => format!("fah-tray: {text}"),
    }
}

// --- Turning it on and off (from the tray) ------------------------------------

/// "Run schedules when logged out", as systemd says.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum LoggedOut {
    /// Not asked yet.
    #[default]
    Unknown,
    /// The timer is on and you linger, so it also runs logged out.
    On,
    Off,
    /// It cannot be turned on here, and why.
    Unavailable(String),
}

/// What turning it on or off did, sent to the main loop.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Switched {
    /// The tray turned lingering on (`Some(true)`) or off again
    /// (`Some(false)`); `None`: left as it was.
    pub linger: Option<bool>,
    /// What went wrong, if anything.
    pub problem: Option<String>,
    /// How it is now.
    pub now: LoggedOut,
}

/// Reads whether schedules run when logged out, on a thread of its own,
/// and sends the answer to the main loop as `Event::LoggedOut`.
pub fn read_logged_out(events: Sender<Event>) {
    thread::spawn(move || {
        let _ = events.send(Event::LoggedOut(logged_out_now()));
    });
}

/// Turns it on (the timer, then lingering if it is off) or off (the timer,
/// then lingering if `undo_linger`: only if the tray turned it on). Runs
/// on a thread of its own and sends `Event::LoggedOutSwitched`. Neither
/// step needs a password: the timer is your own, and polkit lets you
/// linger by default. If turning lingering on fails, the timer is turned
/// off again, so nothing is left half done.
pub fn switch_logged_out(on: bool, undo_linger: bool, events: Sender<Event>) {
    thread::spawn(move || {
        let mut switched = Switched {
            linger: None,
            problem: None,
            now: LoggedOut::Unknown,
        };
        let timer = if on { "enable" } else { "disable" };
        if let Err(problem) = run_program("systemctl", &["--user", timer, "--now", TIMER]) {
            switched.problem = Some(problem);
        } else if on && !lingering() {
            match run_program("loginctl", &["enable-linger"]) {
                Ok(()) => switched.linger = Some(true),
                Err(problem) => {
                    switched.problem = Some(problem);
                    let _ = run_program("systemctl", &["--user", "disable", "--now", TIMER]);
                }
            }
        } else if !on && undo_linger {
            match run_program("loginctl", &["disable-linger"]) {
                Ok(()) => switched.linger = Some(false),
                Err(problem) => switched.problem = Some(problem),
            }
        }
        switched.now = logged_out_now();
        let _ = events.send(Event::LoggedOutSwitched(switched));
    });
}

/// Runs a program and waits for it; on failure says what it printed.
fn run_program(program: &str, args: &[&str]) -> Result<(), String> {
    let output = Program::new(program)
        .args(args)
        .output()
        .map_err(|error| format!("{program} could not run: {error}"))?;
    if output.status.success() {
        return Ok(());
    }
    let errors = String::from_utf8_lossy(&output.stderr);
    let first_line = errors.lines().next().unwrap_or("").trim();
    Err(format!("{program} {} failed: {first_line}", args.join(" ")))
}

/// Asks systemd about the timer and about lingering.
fn logged_out_now() -> LoggedOut {
    match Program::new("systemctl")
        .args(["--user", "is-enabled", TIMER])
        .output()
    {
        Ok(output) => {
            let timer = timer_state(
                &String::from_utf8_lossy(&output.stdout),
                &String::from_utf8_lossy(&output.stderr),
            );
            match timer {
                LoggedOut::On if !lingering() => LoggedOut::Off,
                other => other,
            }
        }
        Err(error) => LoggedOut::Unavailable(format!("systemctl could not run: {error}")),
    }
}

/// Reads what `systemctl --user is-enabled fah-tray-schedule.timer`
/// printed: "enabled", "disabled", "not-found" and so on.
pub fn timer_state(output: &str, errors: &str) -> LoggedOut {
    match output.trim() {
        "enabled" => LoggedOut::On,
        // "enabled-runtime" lasts only until the next reboot.
        "disabled" | "enabled-runtime" => LoggedOut::Off,
        "masked" | "masked-runtime" => LoggedOut::Unavailable(format!(
            "the timer is masked (systemctl --user unmask {TIMER})"
        )),
        "not-found" => LoggedOut::Unavailable(format!(
            "{TIMER} is not installed (reinstall the tray package)"
        )),
        "" if errors.contains("No such file or directory") => LoggedOut::Unavailable(format!(
            "{TIMER} is not installed (reinstall the tray package)"
        )),
        "" => {
            let first_line = errors.lines().next().unwrap_or("").trim();
            LoggedOut::Unavailable(format!("systemd could not be asked ({first_line})"))
        }
        other => LoggedOut::Unavailable(format!("systemd says the timer is \"{other}\"")),
    }
}

/// True if your systemd keeps running while you are logged out.
fn lingering() -> bool {
    let Ok(metadata) = fs::metadata("/proc/self") else {
        return false;
    };
    let output = Program::new("loginctl")
        .args([
            "show-user",
            &metadata.uid().to_string(),
            "--property=Linger",
            "--value",
        ])
        .output();
    matches!(output, Ok(output) if is_yes(&String::from_utf8_lossy(&output.stdout)))
}

/// What `loginctl show-user --property=Linger --value` printed: "yes" or
/// "no".
fn is_yes(output: &str) -> bool {
    output.trim() == "yes"
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::scheduler::Question;

    #[test]
    fn what_a_run_sends() {
        let steps = vec![
            Step::Do(Act::Fold),
            Step::SetCause("cancer".to_string()),
            Step::Report("Missed the 6:00 AM start: folding now".to_string()),
        ];
        let (commands, reports) = commands_for(&steps, Doing::Paused);
        assert_eq!(
            commands,
            vec![
                Command::State {
                    state: FoldState::Fold,
                    group: None
                },
                Command::Cause("cancer".to_string()),
            ]
        );
        assert_eq!(reports, ["Missed the 6:00 AM start: folding now"]);

        // Nothing to finish on a paused client; a folding one finishes.
        let finish = [Step::Do(Act::Finish)];
        assert_eq!(commands_for(&finish, Doing::Paused).0, vec![]);
        assert_eq!(
            commands_for(&finish, Doing::Folding).0,
            vec![Command::State {
                state: FoldState::Finish,
                group: None
            }]
        );
        // A question is never sent (and never asked for).
        let ask = [Step::Ask(Question {
            at: 0,
            act: Act::Fold,
            text: String::new(),
        })];
        assert_eq!(commands_for(&ask, Doing::Paused), (vec![], vec![]));
    }

    #[test]
    fn the_fans_get_one_check_and_no_more_after_the_time_limit() {
        use crate::fans::sim::Laptop;
        use crate::fans::{AfterFolding, Goal};
        for stays in [0, 1] {
            // (No time passes on the pretend laptop: its fans never follow.)
            let mut laptop = Laptop::new(Goal::Max, AfterFolding::Auto, true);
            laptop.client(Doing::Folding);
            laptop.crash();
            let start = Instant::now();
            check_until_they_follow(&mut laptop.worker, Duration::from_secs(stays));
            let took = start.elapsed().as_secs_f32();
            assert!(took < stays as f32 + 0.5, "{took} s instead of {stays}");
            assert!(laptop.worker.unfinished());
            assert_eq!(laptop.machine().number, crate::fans::sim::MAX);
        }
    }

    #[test]
    fn what_systemd_says_about_the_timer() {
        assert_eq!(timer_state("enabled\n", ""), LoggedOut::On);
        assert_eq!(timer_state("disabled\n", ""), LoggedOut::Off);
        assert!(matches!(
            timer_state("not-found\n", ""),
            LoggedOut::Unavailable(reason) if reason.contains("not installed")
        ));
        assert!(matches!(
            timer_state("", "Failed to get unit file state: No such file or directory"),
            LoggedOut::Unavailable(reason) if reason.contains("not installed")
        ));
        assert!(matches!(
            timer_state("", "Failed to connect to bus: No medium found"),
            LoggedOut::Unavailable(reason) if reason.contains("could not be asked")
        ));
        assert!(matches!(
            timer_state("masked\n", ""),
            LoggedOut::Unavailable(reason) if reason.contains("unmask")
        ));
        assert!(is_yes("yes\n"));
        assert!(!is_yes("no\n"));
        assert!(!is_yes(""));
    }

    #[test]
    fn journal_levels() {
        assert_eq!(journal_line(Level::Notice, "x", true), "<5>x");
        assert_eq!(journal_line(Level::Warning, "x", true), "<4>x");
        assert_eq!(journal_line(Level::Warning, "x", false), "fah-tray: x");
    }
}
