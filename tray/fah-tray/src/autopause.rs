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
//! - Once nothing is above the threshold, wait (30 s) and fold again, but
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
#[derive(Debug, Clone)]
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
    /// The programs that caused the current pause (for the tooltip).
    culprits: Vec<String>,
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
        }
    }

    /// The programs that made us pause; empty when we are not pausing.
    pub fn culprits(&self) -> &[String] {
        &self.culprits
    }

    /// True while a pause that auto-pause made is in effect.
    pub fn holding_pause(&self) -> bool {
        self.paused_by_us
    }

    /// Call when the user chose Pause in the tray menu. If we were holding
    /// a pause, it now belongs to the user and we will never undo it.
    pub fn user_paused(&mut self) {
        self.release();
    }

    /// Call when GPU readings stop (see `should_read_gpu`). What we saw
    /// before the gap is out of date, so the next readings start afresh: a
    /// game must again stay busy for the whole sustain time, and the GPU
    /// must again be free for the whole resume delay.
    pub fn forget_readings(&mut self) {
        self.above_since.clear();
        self.free_since = None;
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
                self.pause_confirmed = true;
            } else if self.pause_confirmed || started_folding {
                // The client was paused and someone made it fold: the user
                // wins, and we wait for the GPU to be free before watching.
                self.release();
                self.wait_until_free = true;
            }
        } else if started_folding {
            if self.resumed_by_us {
                // That was our own Resume.
                self.resumed_by_us = false;
            } else {
                // Someone chose to fold; maybe while a game runs.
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
        // Step 1: which programs are above the threshold right now?
        let mut above: Vec<String> = Vec::new();
        for process in processes {
            let counts = process.percent > self.settings.threshold_percent
                && !self.is_ignored(&process.name);
            if counts && !above.contains(&process.name) {
                above.push(process.name.clone());
            }
        }

        // Step 2: remember since when each one has been above; forget those
        // that dropped below, so their clock starts over.
        self.above_since.retain(|name, _| above.contains(name));
        for name in &above {
            self.above_since.entry(name.clone()).or_insert(now);
        }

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
        above: &[String],
        needs_gpu: Vec<String>,
        paused: bool,
        now: Instant,
    ) -> Decision {
        // The user chose to fold: leave it until the GPU is free once.
        if self.wait_until_free {
            if above.is_empty() {
                self.wait_until_free = false;
            }
            return Decision::Nothing;
        }

        if !needs_gpu.is_empty() && !paused {
            self.paused_by_us = true;
            self.paused_at = Some(now);
            self.pause_confirmed = false;
            self.free_since = None;
            self.culprits = needs_gpu.clone();
            return Decision::Pause(needs_gpu);
        }
        Decision::Nothing
    }

    /// The rules while our pause is in effect (or on its way).
    fn while_we_pause(
        &mut self,
        above: &[String],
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
            self.release();
            return Decision::Nothing;
        }

        if !above.is_empty() {
            // Still in use: keep the pause and restart the resume countdown.
            self.free_since = None;
            if !needs_gpu.is_empty() {
                self.culprits = needs_gpu;
            }
            return Decision::Nothing;
        }

        let free_since = *self.free_since.get_or_insert(now);
        if now.duration_since(free_since) >= self.settings.resume_delay {
            self.release();
            self.resumed_by_us = true;
            return Decision::Resume;
        }
        Decision::Nothing
    }

    /// Forgets our pause.
    fn release(&mut self) {
        self.paused_by_us = false;
        self.paused_at = None;
        self.pause_confirmed = false;
        self.free_since = None;
        self.culprits.clear();
    }

    /// True if `name` is the folding core, the desktop or in the ignore list.
    fn is_ignored(&self, name: &str) -> bool {
        let built_in = ALWAYS_IGNORED
            .iter()
            .any(|pattern| name_matches(pattern, name));
        let configured = self
            .settings
            .ignore
            .iter()
            .any(|pattern| name_matches(pattern, name));
        built_in || configured
    }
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

    /// Default settings: 10%, 10 s, 30 s, nothing extra ignored.
    fn auto_pause() -> AutoPause {
        AutoPause::new(Settings::from_config(&Config::default()))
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
        // `..Config::default()` fills in every field not listed.
        let config = Config {
            ignore: vec!["obs*".to_string(), "blender".to_string()],
            ..Config::default()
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
    fn name_patterns() {
        assert!(name_matches("FahCore_*", "FahCore_22"));
        assert!(name_matches("steam", "steam"));
        assert!(!name_matches("steam", "steamwebhelper"));
        assert!(name_matches("steam*", "steamwebhelper"));
    }
}
