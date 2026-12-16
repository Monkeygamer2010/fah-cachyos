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
//! A reading is always every curve as it is, points and switches
//! (`Setting::Saved`), never just a level: curves that are off may hold
//! points of your own, and so may flat ones, and the flat curves the tray
//! writes overwrite them. So they go back exactly. asusd stores levels as
//! 0-255 and shows them as percent, so the tray's own curves read back a
//! percent or two off; readings are only ever compared with readings.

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
        let curve = Curve {
            fan,
            enabled,
            points,
        };
        // Eight points, each "<temperature>c:<level>%".
        curve.levels().filter(|levels| levels.len() == 8)?;
        Some(curve)
    }

    /// Each point's level in percent.
    fn levels(&self) -> Option<Vec<u8>> {
        self.points
            .split(',')
            .map(|point| {
                let (_, level) = point.split_once(':')?;
                level.trim().trim_end_matches('%').parse().ok()
            })
            .collect()
    }

    /// True if the curve is on and flat at `level`, give or take the
    /// rounding of asusd's 0-255 steps.
    fn flat_at(&self, level: u8) -> bool {
        self.enabled
            && self
                .levels()
                .is_some_and(|levels| levels.iter().all(|point| point.abs_diff(level) <= 2))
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
        if !output.success {
            return Err(format!("asusctl: {}", output.problem()));
        }
        // asusctl 6.3.8 prints its errors (asusd refused, not supported, a
        // missing option) and still exits with 0.
        let refused = output.stdout.lines().map(str::trim).find(|line| {
            line.starts_with("Error:")
                || line.contains("not supported")
                || line.starts_with("Missing arg")
                || line.contains("options require --mod-profile")
        });
        match refused {
            Some(line) => Err(format!("asusctl: {line}")),
            None => Ok(output.stdout),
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
        // --get-enabled reads the active profile's curves: the snapshot says
        // which profile they belong to, so it must not change meanwhile.
        let text = self.asusctl(&["fan-curve", "--get-enabled"])?;
        if self.active_profile()? != self.profile {
            return Err(
                "the profile changed while the fan curves were read; reading again later"
                    .to_string(),
            );
        }
        self.curves = text.lines().filter_map(Curve::parse).collect();
        if self.curves.is_empty() {
            return Err("asusctl found no fan curves on this laptop".to_string());
        }
        // Always every curve as it is, points and switches: curves of your
        // own, curves switched off (automatic, but with points that may be
        // yours), even flat ones (whose temperatures are yours too). That is
        // what goes back; the tray's own flat curves read back the same way,
        // so two readings compare exactly.
        let mut saved = format!("profile {}\n", self.profile);
        for curve in &self.curves {
            saved.push_str(&curve.line());
            saved.push('\n');
        }
        let setting = Setting::Saved(saved);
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

    /// Two readings compare exactly. A reading and what the tray asked for
    /// (as kept before the reading came back, say after a crash right
    /// after setting) compare by what the curves do: off for automatic,
    /// flat at the level for levels and Max.
    fn same(&self, a: &Setting, b: &Setting) -> bool {
        match (a, b) {
            // Another profile is active now: its curves say nothing about
            // the profile the tray changed (put back by name, whatever is
            // active), so that is not your change.
            (Setting::Saved(a), Setting::Saved(b)) if profile_of(a) != profile_of(b) => true,
            (Setting::Saved(a), Setting::Saved(b)) => a == b,
            (Setting::Saved(saved), asked) | (asked, Setting::Saved(saved)) => {
                let curves: Vec<Curve> = saved.lines().filter_map(Curve::parse).collect();
                !curves.is_empty()
                    && curves.iter().enumerate().all(|(index, curve)| match asked {
                        Setting::Auto => !curve.enabled,
                        Setting::Max => curve.flat_at(100),
                        Setting::Levels(levels) => levels
                            .get(index)
                            .or(levels.last())
                            .is_some_and(|level| curve.flat_at((*level).min(100))),
                        Setting::Saved(_) => false,
                    })
            }
            _ => a == b,
        }
    }

    /// Back only when the very same curves show, of the same profile: with
    /// another profile active, the one to put back cannot be seen.
    fn back(&self, shows: &Setting, to: &Setting) -> bool {
        match (shows, to) {
            (Setting::Saved(shows), Setting::Saved(to)) => shows == to,
            _ => self.same(shows, to),
        }
    }

    /// Levels go to the active profile: only while that is the profile the
    /// tray holds (another one's curves were never saved to go back).
    fn covers(&self, held: &Setting) -> bool {
        match held {
            Setting::Saved(saved) => {
                self.profile.is_empty() || profile_of(saved).is_none_or(|held| held == self.profile)
            }
            _ => true,
        }
    }

    /// That profile's curves switched off (automatic), by name, whichever
    /// profile is active then.
    fn auto_for(&self, held: &Setting) -> Setting {
        let Setting::Saved(saved) = held else {
            return Setting::Auto;
        };
        let Some(profile) = profile_of(saved) else {
            return Setting::Auto;
        };
        let mut auto = format!("profile {profile}\n");
        for curve in saved.lines().filter_map(Curve::parse) {
            let off = Curve {
                enabled: false,
                ..curve
            };
            auto.push_str(&off.line());
            auto.push('\n');
        }
        Setting::Saved(auto)
    }
}

/// The profile line of a saved state ("profile balanced").
fn profile_of(saved: &str) -> Option<&str> {
    saved
        .lines()
        .next()
        .and_then(|line| line.strip_prefix("profile "))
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
    fn flat_curves_of_your_own_go_back_with_their_own_temperatures() {
        let own = "CPU: enabled: true, 20c:40%,35c:40%,45c:40%,55c:40%,65c:40%,75c:40%,85c:40%,95c:40%\n\
                   GPU: enabled: true, 20c:45%,35c:45%,45c:45%,55c:45%,65c:45%,75c:45%,85c:45%,95c:45%\n";
        let fake = fake(own);
        let mut asusctl = Asusctl::new(fake.clone());
        let Some(Setting::Saved(saved)) = asusctl.read().unwrap().setting else {
            panic!("expected saved curves");
        };
        asusctl.set(&Setting::Levels(vec![80, 80]), None).unwrap();
        asusctl.set(&Setting::Saved(saved), None).unwrap();
        assert!(
            fake.lines().contains(
                &"asusctl fan-curve --mod-profile balanced --fan cpu --data \
              20c:40%,35c:40%,45c:40%,55c:40%,65c:40%,75c:40%,85c:40%,95c:40%"
                    .to_string()
            )
        );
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
    fn what_the_tray_asked_for_matches_the_curves_that_show_it() {
        let flat = "profile balanced\n\
                    CPU: enabled: true, 30c:69%,40c:69%,50c:69%,60c:69%,70c:69%,80c:69%,90c:69%,100c:69%\n\
                    GPU: enabled: true, 30c:70%,40c:70%,50c:70%,60c:70%,70c:70%,80c:70%,90c:70%,100c:70%\n";
        let asusctl = Asusctl::new(Arc::new(FakeCommands::default()));
        let flat = Setting::Saved(flat.to_string());
        assert!(asusctl.same(&flat, &Setting::Levels(vec![70, 70])));
        assert!(!asusctl.same(&flat, &Setting::Levels(vec![50, 70])));
        assert!(!asusctl.same(&flat, &Setting::Max));
        assert!(!asusctl.same(&flat, &Setting::Auto));
        let off = Setting::Saved(format!("profile balanced\n{CURVES_OFF}"));
        assert!(asusctl.same(&off, &Setting::Auto));
    }

    #[test]
    fn an_error_printed_with_exit_status_0_is_an_error() {
        // asusctl 6.3.8 prints asusd's refusal and exits with 0.
        let fake = fake(CURVES_OFF);
        fake.answer(
            "--data",
            "\nError: org.freedesktop.DBus.Error.AccessDenied: Rejected\n",
        );
        let mut asusctl = Asusctl::new(fake);
        asusctl.read().unwrap();
        let problem = asusctl
            .set(&Setting::Levels(vec![60, 60]), None)
            .unwrap_err();
        assert!(problem.starts_with("asusctl: Error:"), "{problem}");
    }

    #[test]
    fn a_profile_switch_is_not_a_change_and_not_a_put_back_done() {
        let asusctl = Asusctl::new(Arc::new(FakeCommands::default()));
        let balanced = Setting::Saved(format!("profile balanced\n{CURVES_OFF}"));
        let performance = Setting::Saved(format!("profile performance\n{CURVES_OFF}"));
        // Not your change of the balanced curves the tray changed...
        assert!(asusctl.same(&performance, &balanced));
        // ...but they cannot be seen to be back either.
        assert!(!asusctl.back(&performance, &balanced));
        assert!(asusctl.back(&balanced, &balanced));
    }

    #[test]
    fn levels_go_only_to_the_profile_the_tray_holds_and_automatic_names_it() {
        let mut asusctl = Asusctl::new(Arc::new(FakeCommands::default()));
        let balanced = Setting::Saved(format!("profile balanced\n{CURVES_OFF}"));
        asusctl.profile = "balanced".to_string();
        assert!(asusctl.covers(&balanced));
        asusctl.profile = "performance".to_string();
        assert!(!asusctl.covers(&balanced));
        // Automatic for the balanced curves, by name, points kept.
        let flat = CURVES_OFF.replace("enabled: false", "enabled: true");
        let held = Setting::Saved(format!("profile balanced\n{flat}"));
        assert_eq!(
            asusctl.auto_for(&held),
            Setting::Saved(format!("profile balanced\n{CURVES_OFF}"))
        );
        assert_eq!(asusctl.auto_for(&Setting::Max), Setting::Auto);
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
