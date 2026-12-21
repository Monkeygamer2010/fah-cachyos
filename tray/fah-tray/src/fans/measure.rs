//! "Measure fan speeds…": finds out which RPM each fan level gives on this
//! laptop, for rpm.rs to turn RPM targets into levels.
//!
//! Only on AC power, and only after you agreed to a warning: the fans
//! spin up and down for two or three minutes. It sets both fans to 10%,
//! 20%, … 90% and the top level, waits each time until the speed has
//! settled, and reads every fan's RPM. Then it looks for the lowest level
//! that still spins each fan, and measures the app's Max mode separately.
//! Whoever calls `measure` puts the fans back afterwards, also when it was
//! cancelled or failed.

use crate::fans::Setting;
use crate::fans::rpm::{self, FanTable, Sensor, Table};

/// The levels measured first, before the top level.
const STEPS: [u8; 9] = [10, 20, 30, 40, 50, 60, 70, 80, 90];

/// Below this a fan counts as standing still (some report a few RPM).
const SPINNING: u32 = 200;

/// How often to read the speed while it settles, and how many readings to
/// wait for at most (after that the last one counts).
const READ_EVERY: u64 = 2;
const MOST_READINGS: usize = 15;

/// At most this many extra steps to find the lowest spinning level.
const LOWEST_SEARCH_STEPS: usize = 4;

/// What measuring needs from the world. The fan thread provides the real
/// one; the tests a pretend laptop.
pub trait Probe {
    /// Sets the fans through the fan app.
    fn set(&mut self, setting: &Setting) -> Result<(), String>;
    /// Reads each fan's RPM.
    fn rpm(&mut self) -> Vec<Option<u32>>;
    /// Waits; `false` if measuring was cancelled meanwhile.
    fn wait(&mut self, seconds: u64) -> bool;
    /// The laptop runs on AC power.
    fn on_ac(&mut self) -> bool;
    /// Says how far it got, for the tooltip: "Measuring fan speeds: 40%".
    fn progress(&mut self, text: &str);
    /// A line for the debug log: each step's level and speeds.
    fn log(&mut self, line: String);
}

/// Why measuring stopped without a table.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Stopped {
    /// You cancelled it.
    Cancelled,
    /// Something went wrong, in plain words.
    Failed(String),
}

/// Everything about the app that measuring needs.
pub struct Measuring<'a> {
    /// "damx", stored with the table.
    pub app: &'a str,
    pub sensors: &'a [Sensor],
    /// How many fans the app sets (each step sets them all to the level).
    pub app_fans: usize,
    /// The highest custom level: 99 for DAMX (100 for both fans would be
    /// its Max mode), 100 for the others.
    pub top_level: u8,
    /// The app has a Max mode of its own (DAMX), measured separately.
    pub has_max_mode: bool,
    /// Now, in seconds since 1970, stored with the table.
    pub now: i64,
}

/// Measures, and returns the table.
pub fn measure(probe: &mut dyn Probe, measuring: &Measuring) -> Result<Table, Stopped> {
    let count = measuring.sensors.len();
    if count == 0 {
        return Err(Stopped::Failed(
            "no fan speed sensors were found, so speeds cannot be measured".to_string(),
        ));
    }
    let mut points: Vec<Vec<(u8, u32)>> = vec![Vec::new(); count];
    let mut levels: Vec<u8> = STEPS.to_vec();
    levels.push(measuring.top_level);
    let total = levels.len() + LOWEST_SEARCH_STEPS + usize::from(measuring.has_max_mode);
    let mut done = 0;

    for level in levels {
        done += 1;
        let speeds = step(probe, &levels_of(measuring, level), measuring, done, total)?;
        for (fan, rpm) in speeds.into_iter().enumerate() {
            points[fan].push((level, rpm));
        }
    }

    // The lowest level that still spins each fan: between the highest
    // measured level where it stood still and the lowest where it spun.
    for _ in 0..LOWEST_SEARCH_STEPS {
        let Some(level) = next_lowest_probe(&points) else {
            break;
        };
        done += 1;
        let speeds = step(probe, &levels_of(measuring, level), measuring, done, total)?;
        for (fan, rpm) in speeds.into_iter().enumerate() {
            points[fan].push((level, rpm));
            points[fan].sort();
        }
    }

    let mut max_mode = vec![0; count];
    if measuring.has_max_mode {
        done += 1;
        max_mode = step(probe, &Setting::Max, measuring, done, total)?;
    }

    let fans = measuring
        .sensors
        .iter()
        .zip(points)
        .zip(max_mode)
        .map(|((sensor, mut points), max_mode_rpm)| {
            points.sort();
            points.dedup_by_key(|(level, _)| *level);
            let lowest_spinning = points
                .iter()
                .find(|(_, rpm)| *rpm >= SPINNING)
                .map(|(level, _)| *level);
            let top = points.iter().map(|(_, rpm)| *rpm).max().unwrap_or(0);
            FanTable {
                sensor: sensor.clone(),
                points,
                lowest_spinning,
                max_mode_rpm: max_mode_rpm.max(top),
            }
        })
        .collect::<Vec<_>>();
    if fans.iter().all(|fan| fan.lowest_spinning.is_none()) {
        return Err(Stopped::Failed(
            "the fans never seemed to spin: the speed sensors may belong to something else"
                .to_string(),
        ));
    }
    Ok(Table {
        app: measuring.app.to_string(),
        measured_at: measuring.now,
        fans,
        learned: Default::default(),
    })
}

/// A step in words: "40%", "Max".
fn step_words(setting: &Setting) -> String {
    match setting {
        Setting::Levels(levels) => format!("{}%", levels[0]),
        _ => "Max".to_string(),
    }
}

/// The same level for every fan of the app.
fn levels_of(measuring: &Measuring, level: u8) -> Setting {
    Setting::Levels(vec![level; measuring.app_fans.max(1)])
}

/// Sets one level, waits until every fan's speed has settled, and returns
/// the speeds (a fan that never settled, one that keeps hunting: its last
/// reading). A fan whose sensor gives fewer than three valid readings
/// during the step (as opposed to 0 RPM, a fan standing still), too few to
/// tell whether it settled, or whose last one is more than two readings
/// old at the end (it stopped answering: that reading may be from before
/// the fan got there), fails the measurement: guessing would put wrong
/// speeds in the table. So does unplugging the charger meanwhile.
fn step(
    probe: &mut dyn Probe,
    setting: &Setting,
    measuring: &Measuring,
    done: usize,
    total: usize,
) -> Result<Vec<u32>, Stopped> {
    let unplugged =
        || Stopped::Failed("the charger was unplugged; measure again on AC power".to_string());
    if !probe.on_ac() {
        return Err(unplugged());
    }
    probe.progress(&format!(
        "Measuring fan speeds: step {done} of {total} ({})",
        step_words(setting)
    ));
    probe.set(setting).map_err(Stopped::Failed)?;
    let count = measuring.sensors.len();
    // The readings per fan, whether the latest one was missing, and which
    // reading of the step each fan's latest valid one was.
    let mut history: Vec<Vec<u32>> = vec![Vec::new(); count];
    let mut missing = vec![true; count];
    let mut last_seen = vec![0usize; count];
    let mut taken = 0;
    for _ in 0..MOST_READINGS {
        if !probe.wait(READ_EVERY) {
            return Err(Stopped::Cancelled);
        }
        if !probe.on_ac() {
            return Err(unplugged());
        }
        let speeds = probe.rpm();
        taken += 1;
        for fan in 0..count {
            match speeds.get(fan).copied().flatten() {
                Some(rpm) => {
                    history[fan].push(rpm);
                    missing[fan] = false;
                    last_seen[fan] = taken;
                }
                None => missing[fan] = true,
            }
        }
        let settled = history
            .iter()
            .zip(&missing)
            .all(|(readings, missing)| !missing && rpm::settled(readings));
        if settled {
            break;
        }
    }
    probe.log(format!(
        "measuring step {done} of {total}, {}: {}",
        step_words(setting),
        speeds_words(measuring, &history, &missing)
    ));
    if let Some(fan) =
        (0..count).position(|fan| history[fan].len() < 3 || taken - last_seen[fan] > 2)
    {
        return Err(Stopped::Failed(format!(
            "the {} speed sensor stopped answering",
            measuring.sensors[fan].label
        )));
    }
    Ok(history
        .into_iter()
        .map(|readings| readings.last().copied().unwrap_or(0))
        .collect())
}

/// Each fan's last speed in a step, for the debug log: "CPU fan 2,450 RPM,
/// GPU fan 2,300 RPM (still changing)".
fn speeds_words(measuring: &Measuring, history: &[Vec<u32>], missing: &[bool]) -> String {
    measuring
        .sensors
        .iter()
        .zip(history.iter().zip(missing))
        .map(|(sensor, (readings, missing))| match readings.last() {
            None => format!("{} no reading", sensor.label),
            Some(rpm) => {
                let mut words = format!("{} {} RPM", sensor.label, rpm::commas(*rpm));
                if *missing {
                    words.push_str(" (no reading at the end)");
                } else if !rpm::settled(readings) {
                    words.push_str(" (still changing)");
                }
                words
            }
        })
        .collect::<Vec<_>>()
        .join(", ")
}

/// The next level to try when looking for the lowest spinning level: the
/// middle of the widest gap, over all fans, between a level where the fan
/// stood still (or 0) and the lowest where it spun. `None` when every gap
/// is down to one step.
fn next_lowest_probe(points: &[Vec<(u8, u32)>]) -> Option<u8> {
    points
        .iter()
        .filter_map(|fan| {
            let lowest_spinning = fan
                .iter()
                .filter(|(_, rpm)| *rpm >= SPINNING)
                .map(|(level, _)| *level)
                .min()?;
            let still = fan
                .iter()
                .filter(|(level, rpm)| *rpm < SPINNING && *level < lowest_spinning)
                .map(|(level, _)| *level)
                .max()
                .unwrap_or(0);
            (lowest_spinning - still > 1).then_some((still, lowest_spinning))
        })
        .max_by_key(|(still, spinning)| spinning - still)
        .map(|(still, spinning)| (still + spinning) / 2)
        .filter(|level| *level >= 1)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A pretend laptop: two fans whose speed follows the level, reaching it
    /// gradually (half the remaining way at each reading), and which stand
    /// still below 7% (CPU) and 12% (GPU). Max mode spins faster than 100%.
    struct PretendLaptop {
        setting: Setting,
        speeds: Vec<f64>,
        /// Waits allowed before "Cancel" is chosen; `None` for never.
        cancel_after: Option<usize>,
        unplug_after: Option<usize>,
        /// Readings after which the GPU fan's sensor stops answering.
        gpu_sensor_dies_after: Option<usize>,
        /// The GPU fan's sensor answers only every this many readings.
        gpu_sensor_answers_every: Option<usize>,
        /// The GPU fan's sensor answers only this many readings after each
        /// level is set, then nothing until the next.
        gpu_sensor_answers_per_step: Option<usize>,
        step_readings: usize,
        readings: usize,
        waits: usize,
        sets: Vec<Setting>,
        progress: Vec<String>,
        log: Vec<String>,
    }

    impl PretendLaptop {
        fn new() -> PretendLaptop {
            PretendLaptop {
                setting: Setting::Auto,
                speeds: vec![2000.0, 1800.0],
                cancel_after: None,
                unplug_after: None,
                gpu_sensor_dies_after: None,
                gpu_sensor_answers_every: None,
                gpu_sensor_answers_per_step: None,
                step_readings: 0,
                readings: 0,
                waits: 0,
                sets: Vec::new(),
                progress: Vec::new(),
                log: Vec::new(),
            }
        }

        /// Where each fan is heading at the current setting.
        fn targets(&self) -> Vec<f64> {
            let stops = [7u8, 12];
            match &self.setting {
                Setting::Max => vec![6200.0, 5800.0],
                Setting::Levels(levels) => levels
                    .iter()
                    .zip(stops)
                    .zip([52.0, 45.0])
                    .map(|((level, stop), per_level)| {
                        if *level < stop {
                            0.0
                        } else {
                            900.0 + per_level * f64::from(*level)
                        }
                    })
                    .collect(),
                _ => vec![2000.0, 1800.0],
            }
        }
    }

    impl Probe for PretendLaptop {
        fn set(&mut self, setting: &Setting) -> Result<(), String> {
            self.setting = setting.clone();
            self.sets.push(setting.clone());
            self.step_readings = 0;
            Ok(())
        }
        fn rpm(&mut self) -> Vec<Option<u32>> {
            let targets = self.targets();
            for (speed, target) in self.speeds.iter_mut().zip(targets) {
                *speed += (target - *speed) / 2.0;
            }
            self.readings += 1;
            self.step_readings += 1;
            let gpu_dead = self
                .gpu_sensor_answers_per_step
                .is_some_and(|limit| self.step_readings > limit)
                || self
                    .gpu_sensor_dies_after
                    .is_some_and(|limit| self.readings > limit)
                || self
                    .gpu_sensor_answers_every
                    .is_some_and(|every| !self.readings.is_multiple_of(every));
            self.speeds
                .iter()
                .enumerate()
                .map(|(fan, speed)| (fan == 0 || !gpu_dead).then_some(*speed as u32))
                .collect()
        }
        fn wait(&mut self, _seconds: u64) -> bool {
            self.waits += 1;
            self.cancel_after.is_none_or(|limit| self.waits <= limit)
        }
        fn on_ac(&mut self) -> bool {
            self.unplug_after.is_none_or(|limit| self.waits < limit)
        }
        fn progress(&mut self, text: &str) {
            self.progress.push(text.to_string());
        }
        fn log(&mut self, line: String) {
            self.log.push(line);
        }
    }

    fn sensors() -> Vec<Sensor> {
        ["CPU fan", "GPU fan"]
            .iter()
            .enumerate()
            .map(|(index, label)| Sensor {
                device: "acer".to_string(),
                file: format!("fan{}_input", index + 1),
                label: (*label).to_string(),
            })
            .collect()
    }

    fn damx(sensors: &[Sensor]) -> Measuring<'_> {
        Measuring {
            app: "damx",
            sensors,
            app_fans: 2,
            top_level: 99,
            has_max_mode: true,
            now: 1_800_000_000,
        }
    }

    #[test]
    fn every_step_is_logged_with_its_level_and_each_fan_s_speed() {
        let mut laptop = PretendLaptop::new();
        let sensors = sensors();
        measure(&mut laptop, &damx(&sensors)).unwrap();
        // One line per step, each with both fans.
        assert_eq!(laptop.log.len(), laptop.sets.len(), "{:?}", laptop.log);
        assert!(
            laptop.log[0].starts_with("measuring step 1 of ")
                && laptop.log[0].contains(", 10%: CPU fan 1,4")
                && laptop.log[0].contains("RPM, GPU fan "),
            "{}",
            laptop.log[0]
        );
        let last = laptop.log.last().unwrap();
        assert!(last.contains(", Max: CPU fan 6,"), "{last}");
        // A failing step is logged too, before it fails.
        let mut laptop = PretendLaptop::new();
        laptop.gpu_sensor_answers_per_step = Some(3);
        assert!(measure(&mut laptop, &damx(&sensors)).is_err());
        assert!(
            laptop.log[0].contains("GPU fan") && laptop.log[0].contains("(no reading at the end)"),
            "{:?}",
            laptop.log
        );
    }

    #[test]
    fn measures_every_step_the_lowest_level_and_max_mode() {
        let mut laptop = PretendLaptop::new();
        let sensors = sensors();
        let table = measure(&mut laptop, &damx(&sensors)).unwrap();
        assert_eq!(table.app, "damx");
        assert_eq!(table.fans.len(), 2);
        let cpu = &table.fans[0];
        // 10% gives about 900 + 520 = 1,420 RPM.
        let at_10 = cpu.points.iter().find(|(level, _)| *level == 10).unwrap().1;
        assert!((1380..=1480).contains(&at_10), "{at_10}");
        assert_eq!(cpu.lowest_spinning, Some(7));
        assert_eq!(table.fans[1].lowest_spinning, Some(12));
        assert!(cpu.max_mode_rpm > cpu.top_rpm());
        // Never 100% for both (DAMX's Max mode) as a step, and Max at the end.
        assert!(!laptop.sets.contains(&Setting::Levels(vec![100, 100])));
        assert_eq!(laptop.sets.last(), Some(&Setting::Max));
        assert!(laptop.progress[0].starts_with("Measuring fan speeds: step 1 of"));
        // And the table turns targets into sensible levels.
        let levels = table.levels_for(3500);
        assert!((48..=52).contains(&levels[0]), "{levels:?}");
    }

    #[test]
    fn never_sends_zero_which_would_mean_automatic() {
        let mut laptop = PretendLaptop::new();
        let sensors = sensors();
        measure(&mut laptop, &damx(&sensors)).unwrap();
        for setting in &laptop.sets {
            if let Setting::Levels(levels) = setting {
                assert!(levels.iter().all(|level| *level >= 1), "{levels:?}");
            }
        }
    }

    #[test]
    fn cancelling_stops_at_once() {
        let mut laptop = PretendLaptop::new();
        laptop.cancel_after = Some(5);
        let sensors = sensors();
        assert_eq!(
            measure(&mut laptop, &damx(&sensors)).unwrap_err(),
            Stopped::Cancelled
        );
        assert!(laptop.sets.len() <= 3);
    }

    #[test]
    fn unplugging_the_charger_stops_it() {
        let mut laptop = PretendLaptop::new();
        laptop.unplug_after = Some(8);
        let sensors = sensors();
        assert_eq!(
            measure(&mut laptop, &damx(&sensors)).unwrap_err(),
            Stopped::Failed("the charger was unplugged; measure again on AC power".to_string())
        );
    }

    #[test]
    fn a_sensor_that_stops_answering_fails_it_instead_of_reading_0() {
        // The GPU fan's sensor answers for a few steps, then gives nothing
        // while the CPU fan's goes on: not 0 RPM, a failure.
        let mut laptop = PretendLaptop::new();
        laptop.gpu_sensor_dies_after = Some(20);
        let sensors = sensors();
        assert_eq!(
            measure(&mut laptop, &damx(&sensors)).unwrap_err(),
            Stopped::Failed("the GPU fan speed sensor stopped answering".to_string())
        );
    }

    #[test]
    fn a_sensor_that_answers_once_a_step_does_not_give_a_speed() {
        // One reading in a step cannot tell whether the fan settled.
        let mut laptop = PretendLaptop::new();
        laptop.gpu_sensor_answers_every = Some(15);
        let sensors = sensors();
        assert_eq!(
            measure(&mut laptop, &damx(&sensors)).unwrap_err(),
            Stopped::Failed("the GPU fan speed sensor stopped answering".to_string())
        );
    }

    #[test]
    fn a_sensor_that_goes_quiet_within_a_step_does_not_leave_an_old_speed() {
        // Three readings right after each level is set, while the fan is
        // still getting there, then nothing: those are not its speed.
        let mut laptop = PretendLaptop::new();
        laptop.gpu_sensor_answers_per_step = Some(3);
        let sensors = sensors();
        assert_eq!(
            measure(&mut laptop, &damx(&sensors)).unwrap_err(),
            Stopped::Failed("the GPU fan speed sensor stopped answering".to_string())
        );
    }

    #[test]
    fn unplugging_during_the_last_step_stops_it_too() {
        // Unplugged while the last step settles: no table from it.
        let mut complete = PretendLaptop::new();
        let sensors = sensors();
        measure(&mut complete, &damx(&sensors)).unwrap();
        let mut laptop = PretendLaptop::new();
        laptop.unplug_after = Some(complete.waits - 1);
        assert_eq!(
            measure(&mut laptop, &damx(&sensors)).unwrap_err(),
            Stopped::Failed("the charger was unplugged; measure again on AC power".to_string())
        );
    }

    #[test]
    fn without_sensors_there_is_nothing_to_measure() {
        let mut laptop = PretendLaptop::new();
        let error = measure(&mut laptop, &damx(&[])).unwrap_err();
        assert!(matches!(error, Stopped::Failed(text) if text.contains("no fan speed sensors")));
        assert!(laptop.sets.is_empty());
    }

    #[test]
    fn apps_without_a_max_mode_go_to_100() {
        let mut laptop = PretendLaptop::new();
        let sensors = sensors();
        let measuring = Measuring {
            app: "nbfc",
            top_level: 100,
            has_max_mode: false,
            ..damx(&sensors)
        };
        let table = measure(&mut laptop, &measuring).unwrap();
        assert!(laptop.sets.contains(&Setting::Levels(vec![100, 100])));
        assert!(!laptop.sets.contains(&Setting::Max));
        assert_eq!(table.fans[0].max_mode_rpm, table.fans[0].top_rpm());
    }
}
