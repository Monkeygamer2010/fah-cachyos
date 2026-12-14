//! asusctl (gitlab.com/asus-linux/asusctl) for ASUS laptops, through its own
//! command, `asusctl`. Built from its source code (asusctl/src/main.rs,
//! rog-profiles, data/asusd.conf; 6.3.8) and tested against a stand-in:
//! untested on a real laptop.
//!
//! asusd runs as root; its D-Bus policy lets members of the users, wheel,
//! sudo and adm groups use it without a password, and `asusctl` is how its
//! own tools talk to it.
//!
//! ASUS laptops have no single fan level: each platform profile (Quiet,
//! Balanced, Performance) has a fan curve per fan (8 temperature points),
//! which can be turned on or off. So the tray, for the active profile:
//!
//! - sets a level by giving every fan a flat curve at that level and
//!   turning the curves on,
//! - sets automatic by turning the curves off (the firmware's own control),
//! - puts back what was there by writing the old curves and switches again.
//!
//! Curves that are off read as a saved state, not as automatic: they may
//! hold points of your own, which the flat curves overwrite, so they are
//! put back with their points and switched off again.
//!
//! asusd stores levels as 0-255 and shows them as percent, so a level can
//! read back one or two percent lower than it was set; `same` allows that.

use std::sync::Arc;

use crate::fans::commands::Commands;
use crate::fans::{AppKind, FanApp, Reading, Setting};

/// The temperatures of the flat curves (any rising list of 8 will do).
const TEMPERATURES: [u8; 8] = [30, 40, 50, 60, 70, 80, 90, 100];

/// One fan's curve, as `asusctl fan-curve --get-enabled` prints it:
/// "CPU: enabled: true, 30c:1%,49c:2%,...".
#[derive(Debug, Clone, PartialEq, Eq)]
struct Curve {
    /// "cpu", "gpu" or "mid".
    fan: String,
    enabled: bool,
    /// The curve's points: "30c:1%,49c:2%,...", as asusctl takes them.
    points: String,
    /// Each point's level in percent.
    levels: Vec<u8>,
}

impl Curve {
    /// Reads one line; `None` if it is not a curve.
    fn parse(line: &str) -> Option<Curve> {
        let (fan, rest) = line.trim().split_once(':')?;
        let fan = fan.trim().to_lowercase();
        if !["cpu", "gpu", "mid"].contains(&fan.as_str()) {
            return None;
        }
        let rest = rest.trim().strip_prefix("enabled:")?;
        let (enabled, points) = rest.split_once(',')?;
        let enabled = enabled.trim() == "true";
        let points = points.trim().to_string();
        let levels: Option<Vec<u8>> = points
            .split(',')
            .map(|point| {
                let (_, level) = point.split_once(':')?;
                level.trim().trim_end_matches('%').parse().ok()
            })
            .collect();
        let levels = levels.filter(|levels| levels.len() == 8)?;
        Some(Curve {
            fan,
            enabled,
            points,
            levels,
        })
    }

    /// The line again, for `Setting::Saved`.
    fn line(&self) -> String {
        format!(
            "{}: enabled: {}, {}",
            self.fan.to_uppercase(),
            self.enabled,
            self.points
        )
    }

    /// Its level if the curve is flat.
    fn flat_level(&self) -> Option<u8> {
        let first = *self.levels.first()?;
        self.levels
            .iter()
            .all(|level| level.abs_diff(first) <= 1)
            .then_some(first)
    }
}

/// asusctl, run as a program.
pub struct Asusctl {
    commands: Arc<dyn Commands>,
    /// The active profile and its curves, from the last reading.
    profile: String,
    curves: Vec<Curve>,
}

impl Asusctl {
    pub fn new(commands: Arc<dyn Commands>) -> Asusctl {
        Asusctl {
            commands,
            profile: String::new(),
            curves: Vec::new(),
        }
    }

    /// Runs `asusctl` with `args`; its output, or what went wrong.
    fn asusctl(&self, args: &[&str]) -> Result<String, String> {
        let args: Vec<String> = args.iter().map(|arg| (*arg).to_string()).collect();
        let output = self.commands.run("asusctl", &args, None)?;
        if output.success {
            Ok(output.stdout)
        } else {
            Err(format!("asusctl: {}", output.problem()))
        }
    }

    /// The active profile in asusctl's words: "balanced", "lowpower".
    fn active_profile(&self) -> Result<String, String> {
        let text = self.asusctl(&["profile", "get"])?;
        text.lines()
            .find_map(|line| line.trim().strip_prefix("Active profile:"))
            .map(|name| {
                name.trim()
                    .to_lowercase()
                    .replace(|c: char| !c.is_alphabetic(), "")
            })
            .filter(|name| !name.is_empty())
            .ok_or_else(|| "asusctl did not say which profile is active".to_string())
    }

    /// Gives every fan a flat curve at `level` (percent) and turns the
    /// curves on.
    fn set_flat(&self, levels: &[u8]) -> Result<(), String> {
        for (index, curve) in self.curves.iter().enumerate() {
            let level = levels.get(index).or(levels.last()).copied().unwrap_or(100);
            let points: Vec<String> = TEMPERATURES
                .iter()
                .map(|temperature| format!("{temperature}c:{}%", level.min(100)))
                .collect();
            self.asusctl(&[
                "fan-curve",
                "--mod-profile",
                &self.profile,
                "--fan",
                &curve.fan,
                "--data",
                &points.join(","),
            ])?;
        }
        self.asusctl(&[
            "fan-curve",
            "--mod-profile",
            &self.profile,
            "--enable-fan-curves",
            "true",
        ])
        .map(|_| ())
    }

    /// Writes back curves saved earlier, each with its own on or off.
    fn put_back(&self, saved: &str) -> Result<(), String> {
        let mut lines = saved.lines();
        let profile = lines
            .next()
            .and_then(|line| line.strip_prefix("profile "))
            .ok_or_else(|| "the saved fan curves are unreadable".to_string())?;
        for curve in lines.filter_map(Curve::parse) {
            self.asusctl(&[
                "fan-curve",
                "--mod-profile",
                profile,
                "--fan",
                &curve.fan,
                "--data",
                &curve.points,
            ])?;
            self.asusctl(&[
                "fan-curve",
                "--mod-profile",
                profile,
                "--fan",
                &curve.fan,
                "--enable-fan-curve",
                if curve.enabled { "true" } else { "false" },
            ])?;
        }
        Ok(())
    }
}

impl FanApp for Asusctl {
    fn kind(&self) -> AppKind {
        AppKind::Asusctl
    }

    fn read(&mut self) -> Result<Reading, String> {
        self.profile = self.active_profile()?;
        let text = self.asusctl(&["fan-curve", "--get-enabled"])?;
        self.curves = text.lines().filter_map(Curve::parse).collect();
        if self.curves.is_empty() {
            return Err("asusctl found no fan curves on this laptop".to_string());
        }
        let setting = match self
            .curves
            .iter()
            .map(|curve| curve.enabled.then(|| curve.flat_level()).flatten())
            .collect::<Option<Vec<u8>>>()
        {
            Some(levels) if levels.iter().all(|level| *level >= 99) => Setting::Max,
            Some(levels) => Setting::Levels(levels),
            // Curves of your own, or curves switched off (automatic, but
            // with points that may be yours): kept as they are, points and
            // switches, to put back.
            None => {
                let mut saved = format!("profile {}\n", self.profile);
                for curve in &self.curves {
                    saved.push_str(&curve.line());
                    saved.push('\n');
                }
                Setting::Saved(saved)
            }
        };
        Ok(Reading {
            setting: Some(setting),
            hold_off: None,
            instance: None,
            version: None,
        })
    }

    fn set(&mut self, setting: &Setting, _rpm: Option<u32>) -> Result<(), String> {
        if self.curves.is_empty() {
            self.read()?;
        }
        match setting {
            Setting::Auto => self
                .asusctl(&[
                    "fan-curve",
                    "--mod-profile",
                    &self.profile,
                    "--enable-fan-curves",
                    "false",
                ])
                .map(|_| ()),
            Setting::Max => self.set_flat(&[100]),
            Setting::Levels(levels) => self.set_flat(levels),
            Setting::Saved(saved) => self.put_back(saved),
        }
    }

    fn fan_names(&self) -> Vec<String> {
        self.curves
            .iter()
            .map(|curve| format!("{} fan", curve.fan.to_uppercase()))
            .collect()
    }

    /// Levels go through 0-255 and back: allow two percent.
    fn same(&self, a: &Setting, b: &Setting) -> bool {
        match (a, b) {
            (Setting::Levels(a), Setting::Levels(b)) => {
                a.len() == b.len() && a.iter().zip(b).all(|(a, b)| a.abs_diff(*b) <= 2)
            }
            _ => a == b,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fans::commands::fake::FakeCommands;

    const CURVES_OFF: &str = "\
CPU: enabled: false, 30c:1%,49c:2%,59c:3%,69c:4%,79c:31%,89c:49%,99c:56%,109c:58%
GPU: enabled: false, 30c:1%,49c:2%,59c:3%,69c:4%,79c:31%,89c:49%,99c:56%,109c:58%
";

    fn fake(curves: &str) -> Arc<FakeCommands> {
        let fake = Arc::new(FakeCommands::default());
        fake.answer(
            "profile get",
            "Active profile: Balanced\n\nAC profile Balanced\n",
        );
        fake.answer("--get-enabled", curves);
        fake
    }

    #[test]
    fn curves_off_are_kept_with_their_points() {
        // Automatic, but the points may be yours: the flat curves would
        // overwrite them, so they are saved and put back, still off.
        let fake = fake(CURVES_OFF);
        let mut asusctl = Asusctl::new(fake.clone());
        let Some(Setting::Saved(saved)) = asusctl.read().unwrap().setting else {
            panic!("expected saved curves");
        };
        assert_eq!(asusctl.fan_names(), vec!["CPU fan", "GPU fan"]);
        asusctl.set(&Setting::Levels(vec![60, 60]), None).unwrap();
        asusctl.set(&Setting::Saved(saved), None).unwrap();
        let lines = fake.lines();
        assert!(
            lines.contains(
                &"asusctl fan-curve --mod-profile balanced --fan cpu --data \
              30c:1%,49c:2%,59c:3%,69c:4%,79c:31%,89c:49%,99c:56%,109c:58%"
                    .to_string()
            )
        );
        assert!(
            lines.contains(
                &"asusctl fan-curve --mod-profile balanced --fan gpu --enable-fan-curve false"
                    .to_string()
            )
        );
    }

    #[test]
    fn a_level_is_a_flat_curve_turned_on() {
        let fake = fake(CURVES_OFF);
        let mut asusctl = Asusctl::new(fake.clone());
        asusctl.read().unwrap();
        asusctl.set(&Setting::Levels(vec![60, 70]), None).unwrap();
        let lines = fake.lines();
        assert!(
            lines.contains(
                &"asusctl fan-curve --mod-profile balanced --fan cpu --data \
              30c:60%,40c:60%,50c:60%,60c:60%,70c:60%,80c:60%,90c:60%,100c:60%"
                    .to_string()
            )
        );
        assert!(
            lines
                .iter()
                .any(|line| line.contains("--fan gpu --data 30c:70%"))
        );
        assert_eq!(
            lines.last().unwrap(),
            "asusctl fan-curve --mod-profile balanced --enable-fan-curves true"
        );
    }

    #[test]
    fn flat_curves_read_back_as_levels_allowing_for_rounding() {
        let fake = fake(
            "CPU: enabled: true, 30c:59%,40c:59%,50c:59%,60c:59%,70c:59%,80c:59%,90c:59%,100c:59%\n\
             GPU: enabled: true, 30c:69%,40c:69%,50c:69%,60c:69%,70c:69%,80c:69%,90c:69%,100c:69%\n",
        );
        let mut asusctl = Asusctl::new(fake);
        let setting = asusctl.read().unwrap().setting.unwrap();
        assert_eq!(setting, Setting::Levels(vec![59, 69]));
        assert!(asusctl.same(&setting, &Setting::Levels(vec![60, 70])));
        assert!(!asusctl.same(&setting, &Setting::Levels(vec![65, 70])));
    }

    #[test]
    fn automatic_turns_the_curves_off() {
        let fake = fake(CURVES_OFF);
        let mut asusctl = Asusctl::new(fake.clone());
        asusctl.read().unwrap();
        asusctl.set(&Setting::Auto, None).unwrap();
        assert_eq!(
            fake.lines().last().unwrap(),
            "asusctl fan-curve --mod-profile balanced --enable-fan-curves false"
        );
    }

    #[test]
    fn your_own_curves_are_saved_and_put_back_exactly() {
        let own = "CPU: enabled: true, 30c:10%,49c:20%,59c:30%,69c:40%,79c:50%,89c:60%,99c:70%,109c:80%\n\
                   GPU: enabled: false, 30c:1%,49c:2%,59c:3%,69c:4%,79c:31%,89c:49%,99c:56%,109c:58%\n";
        let fake = fake(own);
        let mut asusctl = Asusctl::new(fake.clone());
        let Some(Setting::Saved(saved)) = asusctl.read().unwrap().setting else {
            panic!("expected saved curves");
        };
        asusctl.set(&Setting::Saved(saved), None).unwrap();
        let lines = fake.lines();
        assert!(
            lines.contains(
                &"asusctl fan-curve --mod-profile balanced --fan cpu --data \
              30c:10%,49c:20%,59c:30%,69c:40%,79c:50%,89c:60%,99c:70%,109c:80%"
                    .to_string()
            )
        );
        assert!(
            lines.contains(
                &"asusctl fan-curve --mod-profile balanced --fan cpu --enable-fan-curve true"
                    .to_string()
            )
        );
        assert!(
            lines.contains(
                &"asusctl fan-curve --mod-profile balanced --fan gpu --enable-fan-curve false"
                    .to_string()
            )
        );
    }

    #[test]
    fn asusctl_missing_or_failing() {
        let fake = Arc::new(FakeCommands::default());
        fake.fail(
            "profile get",
            "Error: zbus error: org.freedesktop.DBus.Error.ServiceUnknown",
        );
        let mut asusctl = Asusctl::new(fake);
        assert_eq!(
            asusctl.read().unwrap_err(),
            "asusctl: Error: zbus error: org.freedesktop.DBus.Error.ServiceUnknown"
        );
    }

    #[test]
    fn no_curves_on_this_laptop() {
        let fake = fake("");
        let mut asusctl = Asusctl::new(fake);
        assert_eq!(
            asusctl.read().unwrap_err(),
            "asusctl found no fan curves on this laptop"
        );
    }
}
