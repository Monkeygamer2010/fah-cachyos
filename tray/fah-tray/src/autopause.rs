//! Decides when to pause folding because another program needs the GPU,
//! and when to fold again.
//!
//! The rules:
//! - A program "needs the GPU" once it has kept the GPU busier than the
//!   threshold (10%) for the sustain time (10 s) without a break. Programs
//!   are not known in advance: anything counts except the folding core, the
//!   desktop and the ignore list. The desktop is ignored by name because on
//!   a hybrid laptop with an external monitor it can run on the NVIDIA GPU.
//! - Then pause, but only if the client is folding. A pause the user made is
//!   never touched.
//! - While the pause lasts, a program keeps it going if it caused the pause
//!   and is above the threshold again, or if it is busy steadily: above the
//!   threshold in at least half of the readings of the last 10 s. A single
//!   short spike from some other program does not count.
//! - Once nothing keeps the pause going, wait (30 s) and fold again, but
//!   only if this code made the pause.
//! - If the user folds while something is using the GPU, accept that and do
//!   not pause again until the GPU has been free once.
//! - The GPU is only looked at when one of these rules could need it (see
//!   `should_read_gpu`), so a laptop's GPU can power down the rest of the time.
//!
//! Everything here works on plain lists and a clock passed in by the caller,
//! so the tests below can play out whole scenarios in microseconds.

use std::collections::HashMap;
use std::time::{Duration, Instant};

use crate::config::Config;
use crate::gpu::GpuProcess;
use crate::state::Summary;

/// Processes that never trigger a pause: the folding cores themselves, and
/// the desktop (compositor, X servers, Plasma's shell).
const ALWAYS_IGNORED: [&str; 6] = [
    "FahCore_*",
    "kwin_wayland",
    "kwin_x11",
    "Xwayland",
    "Xorg",
    "plasmashell",
];

/// How long our own pause may take to show up in the client's state before
/// we assume it did not work and try again.
const CONFIRM_TIME: Duration = Duration::from_secs(10);

/// While we hold a pause, a program that did not cause it must have been
/// above the threshold in at least half of the readings of this long to
/// keep the pause going (see `keeps_pause`).
const STEADY_WINDOW: Duration = Duration::from_secs(10);

/// Should the tray ask NVIDIA's driver (NVML) about the GPU right now?
///
/// Every NVML call counts as using the GPU, and a GPU in use cannot power
/// down. So only ask when the answer can change what auto-pause does:
/// - a work unit is running on an NVIDIA GPU (a game could start, and we
///   would pause), or
/// - auto-pause made a pause and waits for the GPU to be free to resume.
///
/// Not while the client is stopped or not connected (`summary` is `None`),
/// paused by the user, waiting for work, or folding on the CPU only.
pub fn should_read_gpu(summary: Option<&Summary>, holding_our_pause: bool) -> bool {
    match summary {
        None => false,
        Some(summary) => holding_our_pause || summary.nvidia_unit_active,
    }
}

/// The settings auto-pause needs, taken from the config file.
#[derive(Debug, Clone, PartialEq)]
pub struct Settings {
    pub threshold_percent: u32,
    pub sustain: Duration,
    pub resume_delay: Duration,
    pub ignore: Vec<String>,
}

impl Settings {
    /// Copies the auto-pause settings out of the config.
    pub fn from_config(config: &Config) -> Settings {
        Settings {
            threshold_percent: config.gpu_threshold_percent,
            sustain: Duration::from_secs(config.sustain_seconds),
            resume_delay: Duration::from_secs(config.resume_delay_seconds),
            ignore: config.ignore.clone(),
        }
    }
}

/// What the main loop should do after an update.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Decision {
    Nothing,
    /// Pause folding; these programs need the GPU.
    Pause(Vec<String>),
    /// Fold again; the GPU is free and we made the pause.
    Resume,
}

/// What a pause of ours is waiting for, for the tooltip.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Holding {
    /// These programs keep the pause going: (name, busy percent in the last
    /// reading).
    InUse(Vec<(String, u32)>),
    /// The GPU is free; folding resumes in this many seconds.
    ResumingIn(u64),
    /// No GPU reading yet since the pause began (or readings restarted).
    Waiting,
}

/// Auto-pause's memory between updates.
pub struct AutoPause {
    settings: Settings,
    /// Program name -> when it went above the threshold (and stayed there).
    above_since: HashMap<String, Instant>,
    /// True while a pause that we made is in effect.
    paused_by_us: bool,
    /// When we asked for that pause.
    paused_at: Option<Instant>,
    /// True once the client's state showed our pause.
    pause_confirmed: bool,
    /// When the GPU became free while we hold a pause.
    free_since: Option<Instant>,
    /// The user folded while something might use the GPU: wait until a
    /// reading shows the GPU free.
    wait_until_free: bool,
    /// We just asked the client to fold; the change it reports is ours.
    resumed_by_us: bool,
    /// The client's paused state when we last looked, to see changes.
    was_paused: Option<bool>,
    /// The programs that caused the current pause. While they run, any
    /// reading above the threshold keeps the pause going.
    culprits: Vec<String>,
    /// The programs above the threshold in each reading of the last
    /// STEADY_WINDOW, oldest first.
    recent: Vec<(Instant, Vec<String>)>,
    /// What kept our pause going in the last reading, with busy percents.
    blocking: Vec<(String, u32)>,
    /// What happened, in words, for the debug log (debuglog.rs). app.rs
    /// collects these with `take_notes` after every call.
    notes: Vec<String>,
}

impl AutoPause {
    /// Starts with no pause and nothing seen yet.
    pub fn new(settings: Settings) -> AutoPause {
        AutoPause {
            settings,
            above_since: HashMap::new(),
            paused_by_us: false,
            paused_at: None,
            pause_confirmed: false,
            free_since: None,
            wait_until_free: false,
            resumed_by_us: false,
            was_paused: None,
            culprits: Vec::new(),
            recent: Vec::new(),
            blocking: Vec::new(),
            notes: Vec::new(),
        }
    }

    /// Hands over the notes for the debug log written since the last call.
    pub fn take_notes(&mut self) -> Vec<String> {
        std::mem::take(&mut self.notes)
    }

    /// The programs that made us pause; empty when we are not pausing.
    pub fn culprits(&self) -> &[String] {
        &self.culprits
    }

    /// What our pause is waiting for, for the tooltip. `None` when we hold
    /// no pause. `now` is needed for the countdown.
    pub fn holding(&self, now: Instant) -> Option<Holding> {
        if !self.paused_by_us {
            return None;
        }
        if !self.blocking.is_empty() {
            return Some(Holding::InUse(self.blocking.clone()));
        }
        let Some(free_since) = self.free_since else {
            return Some(Holding::Waiting);
        };
        let left = self
            .settings
            .resume_delay
            .saturating_sub(now.duration_since(free_since));
        // Round up, so it says "in 1 s" until it is really time.
        let seconds = left.as_millis().div_ceil(1000) as u64;
        Some(Holding::ResumingIn(seconds))
    }

    /// Takes over a pause that an earlier run of the tray made (see
    /// pause_file.rs), as if this run had made it. `culprits` are the
    /// programs that caused it.
    pub fn adopt(&mut self, culprits: Vec<String>, now: Instant) {
        self.paused_by_us = true;
        self.paused_at = Some(now);
        self.pause_confirmed = true;
        self.free_since = None;
        self.wait_until_free = false;
        self.resumed_by_us = false;
        self.blocking.clear();
        self.culprits = culprits;
    }

    /// Call when the client did not follow our Fold however often app.rs
    /// asked. If it folds later, that is someone else's doing.
    pub fn forget_resume(&mut self) {
        self.resumed_by_us = false;
    }

    /// Takes new settings from the settings window. Everything else stays as
    /// it is, so a pause in progress goes on under the new rules: a new
    /// resume delay counts from when the GPU became free, a new threshold
    /// or ignore list applies from the next reading.
    pub fn set_settings(&mut self, settings: Settings) {
        self.notes.push(format!(
            "settings now: above {}% for {} s pauses, resumes {} s after the GPU is free, \
             ignoring [{}]",
            settings.threshold_percent,
            settings.sustain.as_secs(),
            settings.resume_delay.as_secs(),
            settings.ignore.join(", ")
        ));
        self.settings = settings;
    }

    /// True while a pause that auto-pause made is in effect.
    pub fn holding_pause(&self) -> bool {
        self.paused_by_us
    }

    /// Call when the user chose Pause in the tray menu. If we were holding
    /// a pause, it now belongs to the user and we will never undo it.
    pub fn user_paused(&mut self) {
        if self.paused_by_us {
            self.notes
                .push("you paused from the tray: the pause is yours now".to_string());
        }
        self.release();
    }

    /// Call when a schedule makes a paused client fold. Like our own
    /// resume, that is not someone choosing to fold while a game runs: a
    /// game still pauses folding after it, as usual.
    pub fn scheduled_fold(&mut self) {
        self.resumed_by_us = true;
    }

    /// Call when GPU readings stop (see `should_read_gpu`). What we saw
    /// before the gap is out of date, so the next readings start afresh: a
    /// game must again stay busy for the whole sustain time, and the GPU
    /// must again be free for the whole resume delay.
    pub fn forget_readings(&mut self) {
        self.above_since.clear();
        self.free_since = None;
        self.recent.clear();
        self.blocking.clear();
    }

    /// Call whenever the client's state changes, GPU reading or not.
    /// `client_paused` is `None` while the client is not connected. Notices
    /// someone (the user, the web page, fahctl) starting to fold.
    pub fn client_changed(&mut self, client_paused: Option<bool>) {
        let Some(paused) = client_paused else {
            return;
        };
        let started_folding = self.was_paused == Some(true) && !paused;
        self.was_paused = Some(paused);

        if self.paused_by_us {
            if paused {
                if !self.pause_confirmed {
                    self.notes.push("the client shows our pause".to_string());
                }
                self.pause_confirmed = true;
            } else if self.pause_confirmed || started_folding {
                // The client was paused and someone made it fold: the user
                // wins, and we wait for the GPU to be free before watching.
                self.notes.push(
                    "someone folded during our pause: it is over; no new pause until the \
                     GPU has been free once"
                        .to_string(),
                );
                self.release();
                self.wait_until_free = true;
            }
        } else if started_folding {
            if self.resumed_by_us {
                // That was our own Resume.
                self.resumed_by_us = false;
            } else {
                // Someone chose to fold; maybe while a game runs.
                self.notes.push(
                    "someone else started folding: no new pause until the GPU has been free \
                     once"
                        .to_string(),
                );
                self.wait_until_free = true;
            }
        }
    }

    /// Takes a fresh GPU reading and the client's state, and decides what to
    /// do. `client_paused` is `None` while the client is not connected.
    pub fn update(
        &mut self,
        processes: &[GpuProcess],
        client_paused: Option<bool>,
        now: Instant,
    ) -> Decision {
        // Step 1: which programs are above the threshold right now, and how
        // busy is each? A program can have several processes with the same
        // name; keep the busiest.
        let mut above: Vec<(String, u32)> = Vec::new();
        for process in processes {
            if process.percent <= self.settings.threshold_percent || self.is_ignored(&process.name)
            {
                continue;
            }
            match above.iter_mut().find(|(name, _)| *name == process.name) {
                Some((_, percent)) => *percent = (*percent).max(process.percent),
                None => above.push((process.name.clone(), process.percent)),
            }
        }
        let names: Vec<String> = above.iter().map(|(name, _)| name.clone()).collect();
        if !above.is_empty() {
            let threshold = self.settings.threshold_percent;
            self.notes
                .push(format!("GPU above {threshold}%: {}", with_percents(&above)));
        }

        // Step 2: remember since when each one has been above; forget those
        // that dropped below, so their clock starts over. Also keep the last
        // STEADY_WINDOW of readings.
        self.above_since.retain(|name, _| names.contains(name));
        for name in &names {
            self.above_since.entry(name.clone()).or_insert(now);
        }
        self.recent.push((now, names));
        self.recent
            .retain(|(at, _)| now.duration_since(*at) < STEADY_WINDOW);

        // Step 3: the ones that have been above for long enough.
        let mut needs_gpu: Vec<String> = Vec::new();
        for (name, since) in &self.above_since {
            if now.duration_since(*since) >= self.settings.sustain {
                needs_gpu.push(name.clone());
            }
        }
        needs_gpu.sort();

        // Step 4: take note of what the client did since last time.
        self.client_changed(client_paused);

        // Without a connection we cannot see or change anything.
        let Some(paused) = client_paused else {
            return Decision::Nothing;
        };

        if self.paused_by_us {
            self.while_we_pause(&above, needs_gpu, paused, now)
        } else {
            self.while_we_do_not_pause(&above, needs_gpu, paused, now)
        }
    }

    /// The rules while no pause of ours is in effect.
    fn while_we_do_not_pause(
        &mut self,
        above: &[(String, u32)],
        needs_gpu: Vec<String>,
        paused: bool,
        now: Instant,
    ) -> Decision {
        // The user chose to fold: leave it until the GPU is free once.
        if self.wait_until_free {
            if above.is_empty() {
                self.wait_until_free = false;
                self.notes
                    .push("the GPU is free: watching for programs again".to_string());
            }
            return Decision::Nothing;
        }

        if !needs_gpu.is_empty() && !paused {
            self.notes.push(format!(
                "pausing: {} above {}% for {} s",
                needs_gpu.join(", "),
                self.settings.threshold_percent,
                self.settings.sustain.as_secs()
            ));
            self.paused_by_us = true;
            self.paused_at = Some(now);
            self.pause_confirmed = false;
            self.free_since = None;
            self.culprits = needs_gpu.clone();
            self.blocking = above
                .iter()
                .filter(|(name, _)| needs_gpu.contains(name))
                .cloned()
                .collect();
            return Decision::Pause(needs_gpu);
        }
        Decision::Nothing
    }

    /// The rules while our pause is in effect (or on its way).
    fn while_we_pause(
        &mut self,
        above: &[(String, u32)],
        needs_gpu: Vec<String>,
        paused: bool,
        now: Instant,
    ) -> Decision {
        let waited_too_long = self
            .paused_at
            .is_some_and(|at| now.duration_since(at) >= CONFIRM_TIME);
        if !paused && !self.pause_confirmed && waited_too_long {
            // Our pause never showed up (the client can drop a command, see
            // client.rs). Forget it; the next update will try again.
            self.notes.push(format!(
                "our pause did not show up within {} s: trying again",
                CONFIRM_TIME.as_secs()
            ));
            self.release();
            return Decision::Nothing;
        }

        // A program busy for the sustain time is a cause of the pause from
        // now on, like the ones that started it.
        for name in needs_gpu {
            if !self.culprits.contains(&name) {
                self.notes
                    .push(format!("{name} now counts as a cause of the pause too"));
                self.culprits.push(name);
            }
        }

        let mut blocking: Vec<(String, u32)> = Vec::new();
        for (name, percent) in above {
            if self.keeps_pause(name) {
                blocking.push((name.clone(), *percent));
            } else {
                let busy = self.busy_readings(name);
                self.notes.push(format!(
                    "not counted: {name} {percent}% (above the threshold in only {busy} of \
                     the last {} readings)",
                    self.recent.len()
                ));
            }
        }
        if !blocking.is_empty() {
            // Still in use: keep the pause and restart the resume countdown.
            if self.free_since.is_some() {
                self.notes.push(format!(
                    "countdown restarted by {}",
                    with_percents(&blocking)
                ));
            }
            self.free_since = None;
            self.blocking = blocking;
            return Decision::Nothing;
        }
        self.blocking.clear();

        let delay = self.settings.resume_delay;
        if self.free_since.is_none() {
            self.notes.push(format!(
                "the GPU is free: folding again in {} s unless it gets busy",
                delay.as_secs()
            ));
        }
        let free_since = *self.free_since.get_or_insert(now);
        if now.duration_since(free_since) >= delay {
            self.notes.push(format!(
                "the GPU was free for {} s: resuming",
                delay.as_secs()
            ));
            self.release();
            self.resumed_by_us = true;
            return Decision::Resume;
        }
        Decision::Nothing
    }

    /// True if `name`, which is above the threshold now, keeps our pause
    /// going (and restarts the resume countdown): it caused the pause, or it
    /// was above the threshold in at least half of the readings of the last
    /// STEADY_WINDOW.
    ///
    /// The trade-off: before, any single reading above the threshold
    /// restarted the countdown, so a browser or Steam's web view that spikes
    /// for a moment every few seconds kept folding paused for good. Now only
    /// steady use does. The game that caused the pause still counts on
    /// every spike, so a game in a quiet scene is not missed; and a program
    /// that is busy only now and then could not have caused a pause either.
    fn keeps_pause(&self, name: &str) -> bool {
        if self.culprits.iter().any(|culprit| culprit == name) {
            return true;
        }
        self.busy_readings(name) * 2 >= self.recent.len()
    }

    /// In how many of the readings of the last STEADY_WINDOW `name` was
    /// above the threshold.
    fn busy_readings(&self, name: &str) -> usize {
        self.recent
            .iter()
            .filter(|(_, names)| names.iter().any(|other| other == name))
            .count()
    }

    /// Forgets our pause.
    fn release(&mut self) {
        self.paused_by_us = false;
        self.paused_at = None;
        self.pause_confirmed = false;
        self.free_since = None;
        self.culprits.clear();
        self.blocking.clear();
    }

    /// True if `name` is the folding core, the desktop or in the ignore list.
    fn is_ignored(&self, name: &str) -> bool {
        is_ignored(name, &self.settings.ignore)
    }
}

/// "hl2_linux 34%, steam 12%", for the debug log.
fn with_percents(programs: &[(String, u32)]) -> String {
    let parts: Vec<String> = programs
        .iter()
        .map(|(name, percent)| format!("{name} {percent}%"))
        .collect();
    parts.join(", ")
}

/// True if `name` never counts: the folding core, the desktop, or a name in
/// `ignore` (the ignore list from the settings).
pub fn is_ignored(name: &str, ignore: &[String]) -> bool {
    let built_in = ALWAYS_IGNORED
        .iter()
        .any(|pattern| name_matches(pattern, name));
    let configured = ignore.iter().any(|pattern| name_matches(pattern, name));
    built_in || configured
}

/// `"obs*"` matches every name starting with "obs"; any other pattern must
/// match the whole name.
pub fn name_matches(pattern: &str, name: &str) -> bool {
    match pattern.strip_suffix('*') {
        Some(prefix) => name.starts_with(prefix),
        None => name == pattern,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The settings these tests were written for: 10%, 10 s, 30 s, nothing
    /// extra ignored. (The defaults are now 8% and 5 s.)
    fn ten_ten_thirty() -> Config {
        Config {
            gpu_threshold_percent: 10,
            sustain_seconds: 10,
            resume_delay_seconds: 30,
            ..Config::default()
        }
    }

    fn auto_pause() -> AutoPause {
        AutoPause::new(Settings::from_config(&ten_ten_thirty()))
    }

    /// A fake GPU reading.
    fn reading(list: &[(&str, u32)]) -> Vec<GpuProcess> {
        list.iter()
            .map(|(name, percent)| GpuProcess {
                name: name.to_string(),
                percent: *percent,
            })
            .collect()
    }

    /// Feeds the same reading every 2 seconds, like the real monitor, from
    /// `from` to `to` seconds after `start`, and returns every decision that
    /// was not `Nothing`, with the second it happened at.
    fn play(
        auto: &mut AutoPause,
        start: Instant,
        from: u64,
        to: u64,
        list: &[(&str, u32)],
        client_paused: bool,
    ) -> Vec<(u64, Decision)> {
        let mut decisions = Vec::new();
        let mut second = from;
        while second <= to {
            let decision = auto.update(
                &reading(list),
                Some(client_paused),
                start + Duration::from_secs(second),
            );
            if decision != Decision::Nothing {
                decisions.push((second, decision));
            }
            second += 2;
        }
        decisions
    }

    #[test]
    fn game_pauses_after_ten_seconds_and_resumes_thirty_seconds_after_it_ends() {
        let mut auto = auto_pause();
        let t = Instant::now();
        let folding = &[("FahCore_22", 98)];
        let game = &[("FahCore_22", 40), ("GameThread.exe", 55)];

        assert_eq!(play(&mut auto, t, 0, 10, folding, false), vec![]);
        // The game starts at 12 s and keeps the GPU 55% busy.
        assert_eq!(
            play(&mut auto, t, 12, 22, game, false),
            vec![(22, Decision::Pause(vec!["GameThread.exe".to_string()]))]
        );
        assert_eq!(auto.culprits(), ["GameThread.exe".to_string()]);
        // While paused, the client reports paused; the game is still running.
        assert_eq!(
            play(&mut auto, t, 24, 100, &[("GameThread.exe", 70)], true),
            vec![]
        );
        // The game quits at 102 s; folding resumes 30 s later.
        assert_eq!(
            play(&mut auto, t, 102, 140, &[], true),
            vec![(132, Decision::Resume)]
        );
        assert!(auto.culprits().is_empty());
    }

    #[test]
    fn short_bursts_do_not_count() {
        let mut auto = auto_pause();
        let t = Instant::now();
        // 8 seconds busy, a gap, 8 seconds busy again: never 10 s in a row.
        assert_eq!(play(&mut auto, t, 0, 8, &[("browser", 60)], false), vec![]);
        assert_eq!(play(&mut auto, t, 10, 10, &[("browser", 3)], false), vec![]);
        assert_eq!(
            play(&mut auto, t, 12, 20, &[("browser", 60)], false),
            vec![]
        );
    }

    #[test]
    fn below_threshold_never_counts() {
        let mut auto = auto_pause();
        let t = Instant::now();
        assert_eq!(
            play(&mut auto, t, 0, 120, &[("steam", 10), ("vlc", 4)], false),
            vec![]
        );
    }

    #[test]
    fn desktop_on_the_nvidia_gpu_never_pauses() {
        // Hybrid laptop with an external monitor on the NVIDIA GPU: the
        // compositor, Xwayland and Plasma's shell show up there and can be
        // busy, but must not count.
        let mut auto = auto_pause();
        let t = Instant::now();
        let desktop = &[
            ("kwin_wayland", 65),
            ("Xwayland", 20),
            ("plasmashell", 18),
            ("FahCore_23", 99),
        ];
        assert_eq!(play(&mut auto, t, 0, 300, desktop, false), vec![]);
    }

    #[test]
    fn configured_ignore_list() {
        // `..ten_ten_thirty()` fills in every field not listed.
        let config = Config {
            ignore: vec!["obs*".to_string(), "blender".to_string()],
            ..ten_ten_thirty()
        };
        let mut auto = AutoPause::new(Settings::from_config(&config));
        let t = Instant::now();
        let list = &[("obs", 50), ("obs-ffmpeg-mux", 30), ("blender", 90)];
        assert_eq!(play(&mut auto, t, 0, 60, list, false), vec![]);
        // "blender-softwa" is not "blender": no "*" means an exact match.
        assert_eq!(
            play(&mut auto, t, 62, 72, &[("blender-softwa", 90)], false).len(),
            1
        );
    }

    #[test]
    fn never_undoes_a_pause_the_user_made() {
        let mut auto = auto_pause();
        let t = Instant::now();
        // The user paused before the game started: nothing to do, and no
        // resume when the game ends.
        assert_eq!(play(&mut auto, t, 0, 60, &[("steam", 80)], true), vec![]);
        assert_eq!(play(&mut auto, t, 62, 200, &[], true), vec![]);
    }

    #[test]
    fn user_pause_takes_over_our_pause() {
        let mut auto = auto_pause();
        let t = Instant::now();
        assert_eq!(play(&mut auto, t, 0, 10, &[("steam", 80)], false).len(), 1);
        play(&mut auto, t, 12, 20, &[("steam", 80)], true);
        // The user picks Pause in the tray while our pause is in effect.
        auto.user_paused();
        assert_eq!(play(&mut auto, t, 22, 200, &[], true), vec![]);
    }

    #[test]
    fn user_folding_during_our_pause_wins_until_the_gpu_is_free() {
        let mut auto = auto_pause();
        let t = Instant::now();
        assert_eq!(play(&mut auto, t, 0, 10, &[("steam", 80)], false).len(), 1);
        play(&mut auto, t, 12, 20, &[("steam", 80)], true);
        // The user folds again (tray, web page or fahctl) while Steam runs.
        assert_eq!(play(&mut auto, t, 22, 120, &[("steam", 80)], false), vec![]);
        // Steam quits; no resume needed, folding was never paused.
        assert_eq!(play(&mut auto, t, 122, 200, &[], false), vec![]);
        // A new game later is handled normally again.
        assert_eq!(
            play(&mut auto, t, 202, 212, &[("lutris-wrapper", 50)], false).len(),
            1
        );
    }

    #[test]
    fn user_folding_while_a_game_runs_is_respected() {
        let mut auto = auto_pause();
        let t = Instant::now();
        // The user had paused, the game is running, then the user folds.
        play(&mut auto, t, 0, 30, &[("steam", 80)], true);
        assert_eq!(play(&mut auto, t, 32, 120, &[("steam", 80)], false), vec![]);
    }

    #[test]
    fn retries_if_our_pause_never_shows_up() {
        let mut auto = auto_pause();
        let t = Instant::now();
        let decisions = play(&mut auto, t, 0, 40, &[("steam", 80)], false);
        // Paused at 10 s; the client still folds 10 s later, so try again.
        assert_eq!(
            decisions.iter().map(|(s, _)| *s).collect::<Vec<_>>(),
            vec![10, 22, 34]
        );
    }

    #[test]
    fn several_programs_are_all_named() {
        let mut auto = auto_pause();
        let t = Instant::now();
        let decisions = play(
            &mut auto,
            t,
            0,
            10,
            &[("steam", 30), ("dolphin-emu", 40)],
            false,
        );
        assert_eq!(
            decisions,
            vec![(
                10,
                Decision::Pause(vec!["dolphin-emu".to_string(), "steam".to_string()])
            )]
        );
    }

    #[test]
    fn nothing_happens_while_disconnected() {
        let mut auto = auto_pause();
        let t = Instant::now();
        for second in (0..60).step_by(2) {
            let decision = auto.update(
                &reading(&[("steam", 90)]),
                None,
                t + Duration::from_secs(second),
            );
            assert_eq!(decision, Decision::Nothing);
        }
    }

    // --- When to read the GPU ---------------------------------------------

    /// The client's summary after `steps` steps of the real recording
    /// (0: paused, 1: folding a CPU unit, 2: paused by the user...).
    fn recorded(steps: usize) -> Summary {
        let recording: serde_json::Value =
            serde_json::from_str(include_str!("testdata/fah-client-8.5.6.json")).unwrap();
        let mut state = crate::state::ClientState::new();
        state.apply(recording["initial"].clone());
        for step in recording["steps"].as_array().unwrap().iter().take(steps) {
            for message in step["received"].as_array().unwrap() {
                state.apply(message.clone());
            }
        }
        state.summary().unwrap()
    }

    /// The recording's folding client, with its unit moved to an NVIDIA GPU.
    fn folding_on_nvidia() -> Summary {
        let mut summary = recorded(1);
        summary.units[0].uses_nvidia = true;
        summary.nvidia_unit_active = true;
        summary
    }

    #[test]
    fn read_the_gpu_while_a_unit_runs_on_the_nvidia_gpu() {
        assert!(should_read_gpu(Some(&folding_on_nvidia()), false));
    }

    #[test]
    fn read_the_gpu_while_waiting_to_resume_our_pause() {
        // Our pause: the unit is paused, so nothing runs on the GPU.
        let paused = recorded(2);
        assert!(!paused.nvidia_unit_active);
        assert!(should_read_gpu(Some(&paused), true));
    }

    #[test]
    fn leave_the_gpu_alone_when_the_user_paused() {
        assert!(!should_read_gpu(Some(&recorded(2)), false));
    }

    #[test]
    fn leave_the_gpu_alone_when_the_client_is_stopped_or_disconnected() {
        assert!(!should_read_gpu(None, false));
        // Even with a pause of ours: once the client is back, we read again.
        assert!(!should_read_gpu(None, true));
    }

    #[test]
    fn leave_the_gpu_alone_while_waiting_for_work() {
        // Folding, but no work unit yet.
        let mut waiting = recorded(1);
        waiting.units.clear();
        waiting.nvidia_unit_active = false;
        assert!(!waiting.all_paused());
        assert!(!should_read_gpu(Some(&waiting), false));
    }

    #[test]
    fn leave_the_gpu_alone_when_folding_on_the_cpu_only() {
        let cpu = recorded(1);
        assert!(cpu.units[0].active && !cpu.units[0].uses_nvidia);
        assert!(!should_read_gpu(Some(&cpu), false));
    }

    // --- Readings with gaps --------------------------------------------------

    #[test]
    fn holding_pause_follows_our_pause() {
        let mut auto = auto_pause();
        let t = Instant::now();
        assert!(!auto.holding_pause());
        play(&mut auto, t, 0, 10, &[("steam", 80)], false);
        assert!(auto.holding_pause());
        play(&mut auto, t, 12, 20, &[("steam", 80)], true);
        play(&mut auto, t, 22, 60, &[], true);
        assert!(!auto.holding_pause(), "resumed");
    }

    #[test]
    fn folding_between_readings_is_still_the_users_choice() {
        let mut auto = auto_pause();
        let t = Instant::now();
        // The user pauses; no GPU readings while paused (nothing runs).
        auto.client_changed(Some(false));
        auto.client_changed(Some(true));
        // A game starts, then the user folds anyway. Readings start again.
        auto.client_changed(Some(false));
        assert_eq!(play(&mut auto, t, 0, 60, &[("steam", 80)], false), vec![]);
        // Once the game is gone, the next one is handled normally.
        play(&mut auto, t, 62, 64, &[], false);
        assert_eq!(
            play(&mut auto, t, 66, 76, &[("heroic", 50)], false).len(),
            1
        );
    }

    #[test]
    fn a_gap_in_readings_restarts_the_clock() {
        let mut auto = auto_pause();
        let t = Instant::now();
        // 8 s of a busy game, then the readings stop (e.g. the work unit
        // finished and the client waits for a new one)...
        assert_eq!(play(&mut auto, t, 0, 8, &[("steam", 80)], false), vec![]);
        auto.forget_readings();
        // ...and start again 60 s later. The game must be seen for another
        // full 10 s; the earlier 8 s do not count.
        let decisions = play(&mut auto, t, 68, 80, &[("steam", 80)], false);
        assert_eq!(
            decisions.iter().map(|(s, _)| *s).collect::<Vec<_>>(),
            vec![78]
        );
    }

    #[test]
    fn our_own_resume_is_not_the_user_folding() {
        let mut auto = auto_pause();
        let t = Instant::now();
        play(&mut auto, t, 0, 10, &[("steam", 80)], false);
        play(&mut auto, t, 12, 20, &[("steam", 80)], true);
        assert_eq!(
            play(&mut auto, t, 22, 52, &[], true),
            vec![(52, Decision::Resume)]
        );
        // The client reports folding because we asked it to...
        play(&mut auto, t, 54, 56, &[], false);
        // ...so the next game pauses after the usual 10 s.
        assert_eq!(
            play(&mut auto, t, 58, 68, &[("lutris", 40)], false).len(),
            1
        );
    }

    // --- Bugs seen on a laptop ----------------------------------------------

    #[test]
    fn short_spikes_after_the_game_do_not_hold_the_pause_forever() {
        // Hypothesis B: after the game quits, another program (a browser, or
        // Steam's web view) goes above the threshold for one reading every
        // 10 s. Each spike used to restart the 30 s countdown, so folding
        // never resumed.
        let mut auto = auto_pause();
        let t = Instant::now();
        play(&mut auto, t, 0, 10, &[("GameThread.exe", 55)], false);
        play(&mut auto, t, 12, 100, &[("GameThread.exe", 55)], true);
        // The game quits at 102 s.
        let mut decisions = Vec::new();
        for second in (102..=200).step_by(2) {
            let list: &[(&str, u32)] = if second % 10 == 0 {
                &[("steamwebhelper", 20)]
            } else {
                &[]
            };
            let decision = auto.update(&reading(list), Some(true), t + Duration::from_secs(second));
            if decision != Decision::Nothing {
                decisions.push((second, decision));
            }
        }
        assert_eq!(decisions, vec![(132, Decision::Resume)]);
    }

    #[test]
    fn the_game_coming_back_restarts_the_countdown() {
        // The program that caused the pause counts on every reading above
        // the threshold, so a game in a quiet scene is not missed.
        let mut auto = auto_pause();
        let t = Instant::now();
        play(&mut auto, t, 0, 10, &[("hl2_linux", 34)], false);
        play(&mut auto, t, 12, 20, &[("hl2_linux", 34)], true);
        assert_eq!(
            play(&mut auto, t, 22, 38, &[("hl2_linux", 5)], true),
            vec![]
        );
        assert_eq!(
            play(&mut auto, t, 40, 40, &[("hl2_linux", 12)], true),
            vec![]
        );
        assert_eq!(
            play(&mut auto, t, 42, 80, &[("hl2_linux", 5)], true),
            vec![(72, Decision::Resume)]
        );
    }

    #[test]
    fn steady_use_by_another_program_keeps_the_pause() {
        // Busy in every other reading: half of them, so it counts.
        let mut auto = auto_pause();
        let t = Instant::now();
        play(&mut auto, t, 0, 10, &[("GameThread.exe", 55)], false);
        play(&mut auto, t, 12, 20, &[("GameThread.exe", 55)], true);
        for second in (22..=200).step_by(2) {
            let list: &[(&str, u32)] = if second % 4 == 0 {
                &[("blender", 30)]
            } else {
                &[]
            };
            let decision = auto.update(&reading(list), Some(true), t + Duration::from_secs(second));
            assert_eq!(decision, Decision::Nothing, "at {second} s");
        }
    }

    #[test]
    fn what_the_pause_is_waiting_for() {
        let mut auto = auto_pause();
        let t = Instant::now();
        let at = |second| t + Duration::from_secs(second);
        assert_eq!(auto.holding(at(0)), None);
        play(&mut auto, t, 0, 10, &[("steam", 80), ("vlc", 3)], false);
        assert_eq!(
            auto.holding(at(10)),
            Some(Holding::InUse(vec![("steam".to_string(), 80)]))
        );
        play(&mut auto, t, 12, 12, &[("steam", 64), ("steam", 71)], true);
        assert_eq!(
            auto.holding(at(12)),
            Some(Holding::InUse(vec![("steam".to_string(), 71)]))
        );
        play(&mut auto, t, 14, 14, &[], true);
        assert_eq!(auto.holding(at(14)), Some(Holding::ResumingIn(30)));
        assert_eq!(auto.holding(at(15)), Some(Holding::ResumingIn(29)));
        // Rounded up: 0.5 s left is "1 s".
        assert_eq!(
            auto.holding(at(43) + Duration::from_millis(500)),
            Some(Holding::ResumingIn(1))
        );
        // The client went away and came back: no reading yet.
        auto.forget_readings();
        assert_eq!(auto.holding(at(50)), Some(Holding::Waiting));
    }

    #[test]
    fn an_adopted_pause_resumes_like_our_own() {
        let mut auto = auto_pause();
        let t = Instant::now();
        auto.client_changed(Some(true));
        auto.adopt(vec!["hl2_linux".to_string()], t);
        assert!(auto.holding_pause());
        assert_eq!(auto.holding(t), Some(Holding::Waiting));
        assert_eq!(
            play(&mut auto, t, 0, 10, &[("hl2_linux", 15)], true),
            vec![]
        );
        assert_eq!(
            play(&mut auto, t, 12, 60, &[], true),
            vec![(42, Decision::Resume)]
        );
    }

    #[test]
    fn new_settings_keep_a_pause_going() {
        let mut auto = auto_pause();
        let t = Instant::now();
        play(&mut auto, t, 0, 10, &[("steam", 80)], false);
        play(&mut auto, t, 12, 20, &[("steam", 80)], true);
        // Steam is still busy, then the user ignores it in the settings window
        // and shortens the resume delay: the pause goes on, and ends 10 s
        // after the first reading that no longer counts Steam.
        let config = Config {
            ignore: vec!["steam".to_string()],
            resume_delay_seconds: 10,
            ..ten_ten_thirty()
        };
        auto.set_settings(Settings::from_config(&config));
        assert!(auto.holding_pause());
        assert_eq!(
            play(&mut auto, t, 22, 40, &[("steam", 80)], true),
            vec![(32, Decision::Resume)]
        );
    }

    #[test]
    fn name_patterns() {
        assert!(name_matches("FahCore_*", "FahCore_22"));
        assert!(name_matches("steam", "steam"));
        assert!(!name_matches("steam", "steamwebhelper"));
        assert!(name_matches("steam*", "steamwebhelper"));
    }
}
