//! Fan speeds in RPM: reading them, and turning an RPM target into the
//! levels (percent) that fan apps take.
//!
//! The real speed comes from the kernel's hwmon sensors,
//! /sys/class/hwmon/hwmon*/fanN_input, which every user may read. This is
//! how DAMX's own window shows the speed (Dashboard.axaml.cs,
//! FindFanSpeedPaths). The Div-Linuwu-Sense driver registers a hwmon device
//! named "acer" whose fan1 is the CPU fan and fan2 the GPU fan
//! (acer_wmi_fan_channel_to_sensor_id); that device is preferred. Other
//! laptops have other names ("asus", "thinkpad", "dell_smm", ...): then
//! every fan sensor that is not a graphics card's is used.
//!
//! Fan apps take a level, not RPM, and the same level spins different
//! laptops at different speeds. So the tray measures this laptop once
//! (measure.rs): which RPM each level gives, per fan. That table turns a
//! target into levels; after setting them the tray checks the real RPM and
//! nudges the levels a few times at most (`nudge`), and remembers the
//! levels that reached the target.

use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

/// Where the kernel lists its hwmon devices.
pub const HWMON: &str = "/sys/class/hwmon";

/// The measured table's file name, in the tray's state folder.
pub const TABLE_FILE: &str = "fan-speeds.json";

/// hwmon devices of graphics cards: their fans belong to the card's own
/// driver, not to the laptop's fan app.
const GPU_DRIVERS: [&str; 4] = ["amdgpu", "radeon", "nouveau", "nvidia"];

/// A fan sensor, found by its hwmon device's name and its file, since the
/// number in hwmonN can change from one boot to the next.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Sensor {
    /// The hwmon device's name: "acer".
    pub device: String,
    /// The file: "fan1_input".
    pub file: String,
    /// "CPU fan", "GPU fan", or the sensor's own label.
    pub label: String,
}

/// Every hwmon device's name and folder, in name order.
fn devices(hwmon: &Path) -> Vec<(String, PathBuf)> {
    let mut devices: Vec<(String, PathBuf)> = fs::read_dir(hwmon)
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|entry| {
            let name = fs::read_to_string(entry.path().join("name")).ok()?;
            Some((name.trim().to_string(), entry.path()))
        })
        .collect();
    devices.sort();
    devices
}

/// The fan sensors on this computer, the "acer" device's first.
pub fn find_sensors(hwmon: &Path) -> Vec<Sensor> {
    let devices = devices(hwmon);
    let acer: Vec<&(String, PathBuf)> = devices.iter().filter(|(name, _)| name == "acer").collect();
    let chosen: Vec<&(String, PathBuf)> = if acer.is_empty() {
        devices
            .iter()
            .filter(|(name, _)| !GPU_DRIVERS.contains(&name.as_str()))
            .collect()
    } else {
        acer
    };
    let mut sensors = Vec::new();
    for (name, path) in chosen {
        // Sensors are found again by device name (the number in hwmonN can
        // change at every boot): a name that two devices share cannot tell
        // them apart, so neither is used.
        if ambiguous(&devices, name) {
            continue;
        }
        let mut files: Vec<String> = fs::read_dir(path)
            .into_iter()
            .flatten()
            .flatten()
            .filter_map(|entry| entry.file_name().into_string().ok())
            .filter(|file| file.starts_with("fan") && file.ends_with("_input"))
            .collect();
        files.sort_by_key(|file| fan_number(file));
        for file in files {
            let number = fan_number(&file);
            let label = if name == "acer" {
                match number {
                    1 => "CPU fan".to_string(),
                    2 => "GPU fan".to_string(),
                    _ => format!("fan {number}"),
                }
            } else {
                fs::read_to_string(path.join(format!("fan{number}_label")))
                    .ok()
                    .map(|label| label.trim().to_string())
                    .filter(|label| !label.is_empty())
                    .unwrap_or_else(|| format!("{name} fan {number}"))
            };
            sensors.push(Sensor {
                device: name.clone(),
                file,
                label,
            });
        }
    }
    sensors
}

/// True if more than one device has `name`.
fn ambiguous(devices: &[(String, PathBuf)], name: &str) -> bool {
    devices.iter().filter(|(other, _)| other == name).count() > 1
}

/// The number in "fan2_input".
fn fan_number(file: &str) -> u32 {
    file.trim_start_matches("fan")
        .trim_end_matches("_input")
        .parse()
        .unwrap_or(0)
}

/// Reads each sensor's RPM now (`None` for one that cannot be read).
pub fn read_rpm(hwmon: &Path, sensors: &[Sensor]) -> Vec<Option<u32>> {
    // The device folders, found again each time (cheap: a few files).
    let devices = devices(hwmon);
    sensors
        .iter()
        .map(|sensor| {
            // Exactly one device of that name, or no reading (one that has
            // appeared since could be the other).
            let mut matching = devices.iter().filter(|(name, _)| *name == sensor.device);
            let (_, path) = matching.next()?;
            if matching.next().is_some() {
                return None;
            }
            fs::read_to_string(path.join(&sensor.file))
                .ok()
                .and_then(|text| text.trim().parse().ok())
                // (65,535, say, is no speed but a sensor that failed.)
                .filter(|rpm| *rpm <= crate::fans::RPM_RANGE.1)
        })
        .collect()
}

/// The highest temperature (°C) that the fan sensors' own device shows.
pub fn hottest(hwmon: &Path, sensors: &[Sensor]) -> Option<i64> {
    let devices = devices(hwmon);
    let ours = |name: &str| sensors.iter().any(|sensor| sensor.device == name);
    devices
        .iter()
        .filter(|(name, _)| ours(name))
        .flat_map(|(_, path)| fs::read_dir(path).into_iter().flatten().flatten())
        .filter(|entry| {
            let file = entry.file_name();
            let file = file.to_string_lossy();
            file.starts_with("temp") && file.ends_with("_input")
        })
        .filter_map(|entry| {
            fs::read_to_string(entry.path())
                .ok()?
                .trim()
                .parse::<i64>()
                .ok()
        })
        .max()
        .map(|thousandths| thousandths / 1000)
}

/// One fan's measurements.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FanTable {
    pub sensor: Sensor,
    /// (level, RPM), lowest level first.
    pub points: Vec<(u8, u32)>,
    /// The lowest level at which it spins; `None` if it never did.
    pub lowest_spinning: Option<u8>,
    /// The RPM in the app's Max mode.
    pub max_mode_rpm: u32,
}

impl FanTable {
    /// The highest RPM reached by a level (not Max mode).
    pub fn top_rpm(&self) -> u32 {
        self.points.iter().map(|(_, rpm)| *rpm).max().unwrap_or(0)
    }

    /// The fastest it went at all, Max mode included.
    pub fn max_rpm(&self) -> u32 {
        self.top_rpm().max(self.max_mode_rpm)
    }

    /// The level that should give `rpm`: between two measured points it is
    /// worked out along the straight line between them. Below the lowest
    /// spinning level it is that level; above the top, the top level.
    pub fn level_for(&self, rpm: u32) -> u8 {
        let lowest = self.lowest_spinning.unwrap_or(1).max(1);
        let spinning: Vec<(u8, u32)> = self
            .points
            .iter()
            .copied()
            .filter(|(level, speed)| *level >= lowest && *speed > 0)
            .collect();
        let Some(&(first_level, first_rpm)) = spinning.first() else {
            return 100;
        };
        if rpm <= first_rpm {
            return first_level.max(lowest);
        }
        for pair in spinning.windows(2) {
            let ((low_level, low_rpm), (high_level, high_rpm)) = (pair[0], pair[1]);
            if rpm <= high_rpm {
                if high_rpm <= low_rpm {
                    return high_level;
                }
                let share = f64::from(rpm - low_rpm) / f64::from(high_rpm - low_rpm);
                let level = f64::from(low_level) + share * f64::from(high_level - low_level);
                return (level.round() as u8).clamp(lowest, 100);
            }
        }
        // Faster than any level went: the highest level there is.
        100
    }

    /// The RPM a level should give, worked out the same way.
    pub fn rpm_for(&self, level: u8) -> u32 {
        let points = &self.points;
        let Some(&(first_level, first_rpm)) = points.first() else {
            return 0;
        };
        if level <= first_level {
            return first_rpm;
        }
        for pair in points.windows(2) {
            let ((low_level, low_rpm), (high_level, high_rpm)) = (pair[0], pair[1]);
            if level <= high_level {
                let share = f64::from(level - low_level) / f64::from(high_level - low_level);
                let rpm = f64::from(low_rpm) + share * (f64::from(high_rpm) - f64::from(low_rpm));
                return rpm.round().max(0.0) as u32;
            }
        }
        points.last().map_or(0, |(_, rpm)| *rpm)
    }
}

/// The measured table for this laptop and fan app, saved in the state
/// folder (fan-speeds.json).
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Table {
    /// The app it was measured with ("damx"): levels mean different
    /// things in different apps.
    pub app: String,
    /// When (seconds since 1970).
    pub measured_at: i64,
    /// One per fan, in the app's order of fans.
    pub fans: Vec<FanTable>,
    /// Levels that reached a target before, by target RPM.
    pub learned: BTreeMap<u32, Vec<u8>>,
}

impl Table {
    /// The levels to try for a target: the ones that worked before, or
    /// else from the measurements. Each fan is capped at its own top speed.
    pub fn levels_for(&self, rpm: u32) -> Vec<u8> {
        if let Some(levels) = self.learned.get(&rpm)
            && levels.len() == self.fans.len()
        {
            return levels.clone();
        }
        self.fans
            .iter()
            .map(|fan| fan.level_for(rpm.min(fan.top_rpm())))
            .collect()
    }

    /// The target each fan can actually reach: `rpm`, or its top speed if
    /// that is lower ("one target for both fans, each capped").
    pub fn reachable(&self, rpm: u32) -> Vec<u32> {
        self.fans.iter().map(|fan| rpm.min(fan.top_rpm())).collect()
    }

    /// "CPU fan up to 5,400 RPM (Max mode 6,100)", one line per fan.
    pub fn summary(&self) -> Vec<String> {
        self.fans
            .iter()
            .map(|fan| {
                let mut line = format!("{} up to {} RPM", fan.sensor.label, commas(fan.top_rpm()));
                if fan.max_mode_rpm > fan.top_rpm() {
                    line.push_str(&format!(" (Max mode {})", commas(fan.max_mode_rpm)));
                }
                line
            })
            .collect()
    }
}

/// Reads the table; `None` if there is none (or it is unreadable).
pub fn load_table(path: &Path) -> Option<Table> {
    let text = fs::read_to_string(path).ok()?;
    serde_json::from_str(&text).ok()
}

/// Writes the table (a temporary file first, then renamed).
pub fn save_table(table: &Table, path: &Path) -> io::Result<()> {
    if let Some(dir) = path.parent() {
        fs::create_dir_all(dir)?;
    }
    let text = serde_json::to_string_pretty(table).map_err(io::Error::other)?;
    let temporary = path.with_extension("json.tmp");
    fs::write(&temporary, text + "\n")?;
    fs::rename(&temporary, path)
}

/// How close is close enough: within 150 RPM or 4% of the target, whichever
/// is more. Fans wobble by a few percent on their own.
pub fn tolerance(target: u32) -> u32 {
    (target / 25).max(150)
}

/// After a level was set and the speed settled: the level to try instead,
/// or `None` if the speed is close enough (or nothing better can be done).
/// The table's shape is trusted, shifted by what was really measured.
/// Never above `top`, the app's highest level (99 for DAMX, whose 100 is
/// its Max mode).
pub fn nudge(fan: &FanTable, level: u8, measured: u32, target: u32, top: u8) -> Option<u8> {
    if measured.abs_diff(target) <= tolerance(target) {
        return None;
    }
    // What the table expected at this level, and how far off it was.
    let expected = fan.rpm_for(level);
    let corrected = i64::from(target) + i64::from(expected) - i64::from(measured);
    let corrected = corrected.clamp(0, i64::from(u32::MAX)) as u32;
    let mut new = fan.level_for(corrected);
    // Always move at least one step the right way.
    if measured < target && new <= level {
        new = level.saturating_add(1);
    }
    if measured > target && new >= level {
        new = level.saturating_sub(1);
    }
    let top = top.clamp(1, 100);
    let lowest = fan.lowest_spinning.unwrap_or(1).clamp(1, top);
    let new = new.clamp(lowest, top);
    (new != level).then_some(new)
}

/// At most this many nudges per target; then the levels stay as they are.
pub const MOST_NUDGES: u8 = 3;

/// Steering towards an RPM target after the levels were set: wait until the
/// speeds settle, nudge the levels a few times at most, then stop.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Correction {
    /// The target per fan (each capped at that fan's top speed).
    pub targets: Vec<u32>,
    /// The levels set now.
    pub levels: Vec<u8>,
    /// Nudges made so far.
    pub nudges: u8,
    /// The app's highest level (see `nudge`).
    top: u8,
    /// The last few readings since the levels were last set, per fan.
    readings: Vec<Vec<u32>>,
    /// Readings taken since the levels were last set.
    waited: usize,
}

/// Steering gives up after this many readings without every fan settling
/// (a sensor that stopped answering, a fan that keeps changing).
pub const MOST_WAITS: usize = 15;

/// What to do after a reading.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Steer {
    /// Not settled yet: read again later.
    Wait,
    /// Set these levels and read again.
    Set(Vec<u8>),
    /// Finished: `reached` says whether every fan got close enough. The
    /// levels are worth remembering when it did.
    Done { reached: bool, levels: Vec<u8> },
}

impl Correction {
    pub fn new(targets: Vec<u32>, levels: Vec<u8>, top: u8) -> Correction {
        let count = levels.len();
        Correction {
            targets,
            levels,
            nudges: 0,
            top,
            readings: vec![Vec::new(); count],
            waited: 0,
        }
    }

    /// Takes one reading of every fan and says what to do next.
    pub fn observe(&mut self, table: &Table, speeds: &[Option<u32>]) -> Steer {
        self.waited += 1;
        for fan in 0..self.readings.len() {
            let readings = &mut self.readings[fan];
            match speeds.get(fan).copied().flatten() {
                Some(rpm) => {
                    readings.push(rpm);
                    // Only the last three count (`settled`).
                    if readings.len() > 3 {
                        readings.remove(0);
                    }
                }
                // No reading: what came before is stale, it must settle
                // again from new readings.
                None => readings.clear(),
            }
        }
        // Wait until every fan has settled. Fans that cannot be read at all
        // would never settle, nor would one whose sensor stopped answering:
        // give up (without learning anything) after MOST_WAITS readings.
        if self.readings.iter().any(|readings| !settled(readings)) {
            if self.readings.iter().all(Vec::is_empty) || self.waited >= MOST_WAITS {
                return Steer::Done {
                    reached: false,
                    levels: self.levels.clone(),
                };
            }
            return Steer::Wait;
        }
        let measured: Vec<u32> = self
            .readings
            .iter()
            .map(|readings| readings.last().copied().unwrap_or(0))
            .collect();
        let mut new = self.levels.clone();
        for (fan, table_fan) in table.fans.iter().enumerate().take(new.len()) {
            let target = self.targets.get(fan).copied().unwrap_or(0);
            if let Some(level) = nudge(table_fan, self.levels[fan], measured[fan], target, self.top)
            {
                new[fan] = level;
            }
        }
        if new == self.levels || self.nudges >= MOST_NUDGES {
            let reached = measured
                .iter()
                .zip(&self.targets)
                .all(|(rpm, target)| rpm.abs_diff(*target) <= tolerance(*target));
            return Steer::Done {
                reached,
                levels: self.levels.clone(),
            };
        }
        self.nudges += 1;
        self.levels = new.clone();
        for readings in &mut self.readings {
            readings.clear();
        }
        self.waited = 0;
        Steer::Set(new)
    }
}

/// True once the last three readings agree to within 60 RPM or 2%: the
/// fan has finished speeding up or slowing down.
pub fn settled(readings: &[u32]) -> bool {
    let Some(last) = readings
        .len()
        .checked_sub(3)
        .map(|start| &readings[start..])
    else {
        return false;
    };
    let high = *last.iter().max().unwrap_or(&0);
    let low = *last.iter().min().unwrap_or(&0);
    high - low <= (high / 50).max(60)
}

/// 8100 as "8,100".
pub fn commas(number: u32) -> String {
    let digits = number.to_string();
    let mut text = String::new();
    for (index, digit) in digits.chars().enumerate() {
        if index > 0 && (digits.len() - index).is_multiple_of(3) {
            text.push(',');
        }
        text.push(digit);
    }
    text
}

#[cfg(test)]
pub mod tests {
    use super::*;
    use crate::fans::damx::tests::tempdir::TempDir;

    /// A fake /sys/class/hwmon: devices with a name and fan files.
    pub fn fake_hwmon(dir: &Path, devices: &[(&str, &[(u32, u32)])]) {
        for (index, (name, fans)) in devices.iter().enumerate() {
            let device = dir.join(format!("hwmon{index}"));
            fs::create_dir_all(&device).unwrap();
            fs::write(device.join("name"), format!("{name}\n")).unwrap();
            for (number, rpm) in fans.iter() {
                fs::write(
                    device.join(format!("fan{number}_input")),
                    format!("{rpm}\n"),
                )
                .unwrap();
            }
        }
    }

    /// Sets one fan file in a fake hwmon device, all at once (as a real
    /// sensor file is: written to a new file, then renamed over it).
    pub fn set_rpm(dir: &Path, device: usize, fan: u32, rpm: u32) {
        let file = dir.join(format!("hwmon{device}/fan{fan}_input"));
        let new = file.with_extension(format!("new{:?}", std::thread::current().id()));
        fs::write(&new, format!("{rpm}\n")).unwrap();
        fs::rename(&new, &file).unwrap();
    }

    /// A fan whose RPM rises from 1,000 at 10% to 5,000 at 100%, and which
    /// stops below 8%.
    pub fn fan(label: &str) -> FanTable {
        FanTable {
            sensor: Sensor {
                device: "acer".to_string(),
                file: "fan1_input".to_string(),
                label: label.to_string(),
            },
            points: vec![
                (5, 0),
                (10, 1000),
                (20, 1500),
                (40, 2500),
                (60, 3300),
                (80, 4200),
                (100, 5000),
            ],
            lowest_spinning: Some(8),
            max_mode_rpm: 6000,
        }
    }

    #[test]
    fn devices_that_share_a_name_are_not_used() {
        // Two devices named alike could swap hwmonN numbers at the next
        // boot: neither gives sensors; another device still does.
        let dir = TempDir::new();
        fake_hwmon(
            dir.path(),
            &[
                ("nct6775", &[(1, 900)]),
                ("nct6775", &[(1, 1500)]),
                ("thinkpad", &[(1, 2100)]),
            ],
        );
        let sensors = find_sensors(dir.path());
        assert_eq!(sensors.len(), 1, "{sensors:?}");
        assert_eq!(sensors[0].device, "thinkpad");
        // A second device with a sensor's name appears: no reading.
        let thinkpad = Sensor {
            device: "nct6775".to_string(),
            file: "fan1_input".to_string(),
            label: "fan".to_string(),
        };
        assert_eq!(read_rpm(dir.path(), &[thinkpad]), vec![None]);
    }

    #[test]
    fn the_acer_device_is_preferred_and_named() {
        let dir = TempDir::new();
        fake_hwmon(
            dir.path(),
            &[
                ("nvme", &[]),
                ("amdgpu", &[(1, 900)]),
                ("acer", &[(2, 2600), (1, 3100)]),
                ("thinkpad", &[(1, 100)]),
            ],
        );
        let sensors = find_sensors(dir.path());
        let labels: Vec<&str> = sensors.iter().map(|sensor| sensor.label.as_str()).collect();
        assert_eq!(labels, vec!["CPU fan", "GPU fan"]);
        assert_eq!(read_rpm(dir.path(), &sensors), vec![Some(3100), Some(2600)]);
    }

    #[test]
    fn other_layouts_use_every_fan_but_graphics_cards() {
        let dir = TempDir::new();
        fake_hwmon(
            dir.path(),
            &[("amdgpu", &[(1, 900)]), ("asus", &[(1, 2000), (2, 2200)])],
        );
        fs::write(dir.path().join("hwmon1/fan1_label"), "cpu_fan\n").unwrap();
        let sensors = find_sensors(dir.path());
        let labels: Vec<&str> = sensors.iter().map(|sensor| sensor.label.as_str()).collect();
        assert_eq!(labels, vec!["cpu_fan", "asus fan 2"]);
    }

    #[test]
    fn no_fan_sensors_at_all() {
        let dir = TempDir::new();
        fake_hwmon(dir.path(), &[("coretemp", &[])]);
        assert!(find_sensors(dir.path()).is_empty());
        assert!(find_sensors(&dir.path().join("missing")).is_empty());
    }

    #[test]
    fn sensors_are_found_again_when_hwmon_numbers_change() {
        let dir = TempDir::new();
        fake_hwmon(dir.path(), &[("acer", &[(1, 3000)])]);
        let sensors = find_sensors(dir.path());
        // After a reboot the device is hwmon1 instead of hwmon0.
        fs::rename(dir.path().join("hwmon0"), dir.path().join("hwmon1")).unwrap();
        assert_eq!(read_rpm(dir.path(), &sensors), vec![Some(3000)]);
    }

    #[test]
    fn rpm_to_level_follows_the_measurements() {
        let fan = fan("CPU fan");
        assert_eq!(fan.level_for(1500), 20);
        assert_eq!(fan.level_for(2000), 30);
        assert_eq!(fan.level_for(4600), 90);
        // Slower than the slowest spinning level: that level.
        assert_eq!(fan.level_for(200), 10);
        // Faster than any level: 100.
        assert_eq!(fan.level_for(9000), 100);
        assert_eq!(fan.rpm_for(30), 2000);
        assert_eq!(fan.rpm_for(100), 5000);
    }

    #[test]
    fn one_target_each_fan_capped_at_its_own_top() {
        let mut gpu = fan("GPU fan");
        // The GPU fan tops out lower: 4,000 RPM at 100%.
        gpu.points = vec![(10, 800), (50, 2400), (100, 4000)];
        let table = Table {
            app: "damx".to_string(),
            fans: vec![fan("CPU fan"), gpu],
            ..Table::default()
        };
        assert_eq!(table.reachable(4500), vec![4500, 4000]);
        assert_eq!(table.levels_for(4500), vec![88, 100]);
        assert_eq!(
            table.summary(),
            vec![
                "CPU fan up to 5,000 RPM (Max mode 6,000)",
                "GPU fan up to 4,000 RPM (Max mode 6,000)"
            ]
        );
    }

    #[test]
    fn learned_levels_win_over_the_measurements() {
        let mut table = Table {
            fans: vec![fan("CPU fan"), fan("GPU fan")],
            ..Table::default()
        };
        table.learned.insert(3000, vec![57, 61]);
        assert_eq!(table.levels_for(3000), vec![57, 61]);
        assert_eq!(table.levels_for(3300), vec![60, 60]);
    }

    #[test]
    fn nudging_moves_towards_the_target_and_stops_when_close() {
        let fan = fan("CPU fan");
        // Asked for 3,300 at 60%, measured 2,900: the table was 400 too
        // high here, so aim 400 higher.
        assert_eq!(nudge(&fan, 60, 2900, 3300, 100), Some(69));
        // Too fast: down.
        assert_eq!(nudge(&fan, 60, 3700, 3300, 100), Some(50));
        // Close enough (within 150 RPM or 4%).
        assert_eq!(nudge(&fan, 60, 3200, 3300, 100), None);
        // Already at the top and still too slow: nothing more to do.
        assert_eq!(nudge(&fan, 100, 4000, 5500, 100), None);
        // 210 slow at 40%: aim at 2,710 on the table.
        assert_eq!(nudge(&fan, 40, 2290, 2500, 100), Some(45));
        // DAMX: 100 would be its Max mode, so 99 is as high as it goes.
        assert_eq!(nudge(&fan, 95, 4000, 5500, 99), Some(99));
        assert_eq!(nudge(&fan, 99, 4000, 5500, 99), None);
    }

    #[test]
    fn steering_never_reaches_damx_max_mode() {
        let table = Table {
            fans: vec![fan("CPU fan"), fan("GPU fan")],
            ..Table::default()
        };
        // Both fans at 99% and still far too slow.
        let mut correction = Correction::new(vec![5500, 5500], vec![99, 99], 99);
        let mut steer = Steer::Wait;
        for _ in 0..5 {
            steer = correction.observe(&table, &[Some(4000), Some(4000)]);
        }
        assert_eq!(
            steer,
            Steer::Done {
                reached: false,
                levels: vec![99, 99]
            }
        );
    }

    #[test]
    fn steering_gives_up_when_a_sensor_stops_answering() {
        let table = Table {
            fans: vec![fan("CPU fan"), fan("GPU fan")],
            ..Table::default()
        };
        let mut correction = Correction::new(vec![3300, 3300], vec![60, 60], 100);
        let mut steps = Vec::new();
        for _ in 0..MOST_WAITS {
            steps.push(correction.observe(&table, &[Some(3300), None]));
        }
        assert!(
            steps[..MOST_WAITS - 1]
                .iter()
                .all(|steer| *steer == Steer::Wait)
        );
        assert_eq!(
            steps.last(),
            Some(&Steer::Done {
                reached: false,
                levels: vec![60, 60]
            })
        );
        // Only the last few readings are kept.
        assert!(
            correction
                .readings
                .iter()
                .all(|readings| readings.len() <= 3)
        );
    }

    #[test]
    fn readings_from_before_a_sensor_stopped_do_not_count() {
        let table = Table {
            fans: vec![fan("CPU fan"), fan("GPU fan")],
            ..Table::default()
        };
        let mut correction = Correction::new(vec![3300, 3300], vec![60, 60], 100);
        // The GPU fan settles at once, then its sensor stops answering
        // while the CPU fan is still speeding up.
        for cpu in [2000, 2600, 3000] {
            assert_eq!(
                correction.observe(&table, &[Some(cpu), Some(3300)]),
                Steer::Wait
            );
        }
        // The CPU fan settles; the GPU fan's old readings are not enough.
        for _ in 0..4 {
            assert_eq!(correction.observe(&table, &[Some(3300), None]), Steer::Wait);
        }
    }

    /// Plays a fan that gives `offset` RPM more (or less) than the table
    /// says, and settles at once.
    fn play(correction: &mut Correction, table: &Table, offset: i64) -> (Steer, u32) {
        let mut sets = 0;
        loop {
            let speeds: Vec<Option<u32>> = correction
                .levels
                .iter()
                .zip(&table.fans)
                .map(|(level, fan)| Some((i64::from(fan.rpm_for(*level)) + offset).max(0) as u32))
                .collect();
            for _ in 0..2 {
                assert_eq!(correction.observe(table, &speeds), Steer::Wait);
            }
            match correction.observe(table, &speeds) {
                Steer::Set(_) => sets += 1,
                done => return (done, sets),
            }
        }
    }

    #[test]
    fn correction_reaches_the_target_and_stops() {
        let table = Table {
            fans: vec![fan("CPU fan")],
            ..Table::default()
        };
        // This fan runs 500 RPM slower than measured (dust, a warm day).
        let mut correction = Correction::new(vec![3300], table.levels_for(3300), 100);
        let (done, sets) = play(&mut correction, &table, -500);
        assert_eq!(
            done,
            Steer::Done {
                reached: true,
                levels: vec![71]
            }
        );
        assert_eq!(sets, 1);
    }

    #[test]
    fn correction_gives_up_after_three_nudges() {
        let table = Table {
            fans: vec![fan("CPU fan")],
            ..Table::default()
        };
        // A fan that never behaves: far too slow up to 60%, far too fast
        // above. The tray must not keep adjusting it for ever.
        let mut correction = Correction::new(vec![2500], vec![40], 100);
        let mut sets = 0;
        let done = loop {
            let rpm = if correction.levels[0] <= 60 {
                1500
            } else {
                3500
            };
            for _ in 0..2 {
                assert_eq!(correction.observe(&table, &[Some(rpm)]), Steer::Wait);
            }
            match correction.observe(&table, &[Some(rpm)]) {
                Steer::Set(_) => sets += 1,
                done => break done,
            }
        };
        assert_eq!(sets, MOST_NUDGES);
        assert!(matches!(done, Steer::Done { reached: false, .. }));
    }

    #[test]
    fn correction_waits_for_the_speed_to_settle() {
        let table = Table {
            fans: vec![fan("CPU fan")],
            ..Table::default()
        };
        let mut correction = Correction::new(vec![3300], vec![60], 100);
        assert_eq!(correction.observe(&table, &[Some(1000)]), Steer::Wait);
        assert_eq!(correction.observe(&table, &[Some(2500)]), Steer::Wait);
        assert_eq!(correction.observe(&table, &[Some(3200)]), Steer::Wait);
        assert_eq!(correction.observe(&table, &[Some(3290)]), Steer::Wait);
        assert_eq!(correction.observe(&table, &[Some(3300)]), Steer::Wait);
        assert_eq!(
            correction.observe(&table, &[Some(3300)]),
            Steer::Done {
                reached: true,
                levels: vec![60]
            }
        );
    }

    #[test]
    fn correction_without_readable_sensors_stops() {
        let table = Table {
            fans: vec![fan("CPU fan")],
            ..Table::default()
        };
        let mut correction = Correction::new(vec![3300], vec![60], 100);
        assert_eq!(
            correction.observe(&table, &[None]),
            Steer::Done {
                reached: false,
                levels: vec![60]
            }
        );
    }

    #[test]
    fn settling_needs_three_steady_readings() {
        assert!(!settled(&[3000, 3010]));
        assert!(!settled(&[1000, 2000, 3000]));
        assert!(settled(&[1000, 2900, 2950, 2960]));
        assert!(settled(&[0, 0, 0]));
    }

    #[test]
    fn the_table_survives_saving() {
        let dir = TempDir::new();
        let path = dir.path().join(TABLE_FILE);
        let mut table = Table {
            app: "damx".to_string(),
            measured_at: 1_800_000_000,
            fans: vec![fan("CPU fan")],
            ..Table::default()
        };
        table.learned.insert(3000, vec![57]);
        save_table(&table, &path).unwrap();
        assert_eq!(load_table(&path), Some(table));
        assert_eq!(load_table(&dir.path().join("missing.json")), None);
    }

    #[test]
    fn numbers_with_commas() {
        assert_eq!(commas(0), "0");
        assert_eq!(commas(950), "950");
        assert_eq!(commas(8100), "8,100");
        assert_eq!(commas(1_234_567), "1,234,567");
    }
}
