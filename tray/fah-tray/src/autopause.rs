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
//!
//! Everything here works on plain lists and a clock passed in by the caller,
//! so the tests below can play out whole scenarios in microseconds.

use std::collections::HashMap;
use std::time::{Duration, Instant};

use crate::config::Config;
use crate::gpu::GpuProcess;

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
    /// The user folded while something used the GPU: wait for it to be free.
    wait_until_free: bool,
    /// The client's paused state at the previous update, to see changes.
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
            was_paused: None,
            culprits: Vec::new(),
        }
    }

    /// The programs that made us pause; empty when we are not pausing.
    pub fn culprits(&self) -> &[String] {
        &self.culprits
    }

    /// Call when the user chose Pause in the tray menu. If we were holding
    /// a pause, it now belongs to the user and we will never undo it.
    pub fn user_paused(&mut self) {
        self.release();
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

        // Without a connection we cannot see or change anything.
        let Some(paused) = client_paused else {
            return Decision::Nothing;
        };

        // Did someone (the user, the web page, fahctl) just start folding?
        let someone_folded = self.was_paused == Some(true) && !paused;
        self.was_paused = Some(paused);

        if self.paused_by_us {
            self.while_we_pause(&above, needs_gpu, paused, someone_folded, now)
        } else {
            self.while_we_do_not_pause(&above, needs_gpu, paused, someone_folded, now)
        }
    }

    /// The rules while no pause of ours is in effect.
    fn while_we_do_not_pause(
        &mut self,
        above: &[String],
        needs_gpu: Vec<String>,
        paused: bool,
        someone_folded: bool,
        now: Instant,
    ) -> Decision {
        // The user chose to fold while a program was using the GPU.
        if someone_folded && !above.is_empty() {
            self.wait_until_free = true;
        }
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
        someone_folded: bool,
        now: Instant,
    ) -> Decision {
        if paused {
            self.pause_confirmed = true;
        } else if self.pause_confirmed || someone_folded {
            // The client was paused and someone made it fold: the user wins.
            self.release();
            self.wait_until_free = !above.is_empty();
            return Decision::Nothing;
        } else if self
            .paused_at
            .is_some_and(|at| now.duration_since(at) >= CONFIRM_TIME)
        {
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

    #[test]
    fn name_patterns() {
        assert!(name_matches("FahCore_*", "FahCore_22"));
        assert!(name_matches("steam", "steam"));
        assert!(!name_matches("steam", "steamwebhelper"));
        assert!(name_matches("steam*", "steamwebhelper"));
    }
}
