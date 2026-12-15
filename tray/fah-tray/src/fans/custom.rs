//! Custom commands: the way to use any other fan app. You enter, in the
//! settings window, one command that turns the fans up and one that puts them
//! back, and optionally one that prints what the fans are set to now. They
//! run with `sh -c`, as you, without a password (so they must not need one).
//!
//! In the command that turns the fans up, `{percent}` is replaced with the
//! level (1 to 100) and `{rpm}` with the target speed in RPM ("max" for
//! Max). A command with `{rpm}` and no `{percent}` gets the RPM target
//! directly, and the tray then needs no measured table for it. Only numbers
//! (or "max") are ever put in, so nothing you did not type reaches the
//! shell.
//!
//! Without a read command the tray cannot tell whether you changed the fans
//! yourself, nor put back exactly what was there: it always runs the
//! command that puts them back.

use serde::{Deserialize, Serialize};
use std::sync::Arc;

use crate::fans::commands::Commands;
use crate::fans::{AppKind, FanApp, Reading, Setting};

/// The commands, as stored in the config file.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct CustomCommands {
    /// Turns the fans up: may contain {percent} and {rpm}.
    pub up: String,
    /// Puts them back.
    pub down: String,
    /// Optional: prints what they are set to now.
    pub read: String,
}

/// Longest output of the read command that is kept.
const LONGEST_READING: usize = 500;

pub struct Custom {
    commands: CustomCommands,
    runner: Arc<dyn Commands>,
}

impl Custom {
    pub fn new(commands: CustomCommands, runner: Arc<dyn Commands>) -> Custom {
        Custom { commands, runner }
    }

    /// Runs one of your commands with `sh -c`; what it printed.
    fn run(&self, which: &str, command: &str) -> Result<String, String> {
        let output = self
            .runner
            .run("sh", &["-c".to_string(), command.to_string()], None)?;
        if output.success {
            Ok(output.stdout)
        } else {
            Err(format!("your {which} command failed: {}", output.problem()))
        }
    }
}

/// The up command with its placeholders filled in.
pub fn fill_in(command: &str, percent: u8, rpm: Option<u32>, max: bool) -> String {
    let rpm = if max {
        "max".to_string()
    } else {
        rpm.map(|rpm| rpm.to_string()).unwrap_or_default()
    };
    command
        .replace("{percent}", &percent.min(100).to_string())
        .replace("{rpm}", &rpm)
}

impl FanApp for Custom {
    fn kind(&self) -> AppKind {
        AppKind::Custom
    }

    fn read(&mut self) -> Result<Reading, String> {
        let setting = if self.commands.read.trim().is_empty() {
            None
        } else {
            let text = self.run("read", &self.commands.read)?;
            let text: String = text.trim().chars().take(LONGEST_READING).collect();
            Some(Setting::Saved(text))
        };
        Ok(Reading {
            setting,
            ..Reading::default()
        })
    }

    fn set(&mut self, setting: &Setting, rpm: Option<u32>) -> Result<(), String> {
        let (percent, max) = match setting {
            Setting::Max => (100, true),
            Setting::Levels(levels) if levels.iter().any(|level| *level > 0) => {
                (levels.iter().copied().max().unwrap_or(100), false)
            }
            // Automatic, or anything saved: your command that puts them back.
            _ => return self.run("put-back", &self.commands.down).map(|_| ()),
        };
        if rpm.is_none() && !max && self.commands.up.contains("{rpm}") {
            // Not filled in with nothing: measuring and levels in percent
            // have no RPM (the settings window refuses {percent} with {rpm}).
            return Err(
                "your turn-up command needs a speed in RPM, and there is none here: use \
                 {percent} or {rpm}, not both"
                    .to_string(),
            );
        }
        let command = fill_in(&self.commands.up, percent, rpm, max);
        self.run("turn-up", &command).map(|_| ())
    }

    fn fan_names(&self) -> Vec<String> {
        vec!["fans".to_string()]
    }

    fn takes_rpm(&self) -> bool {
        self.commands.up.contains("{rpm}") && !self.commands.up.contains("{percent}")
    }

    fn shows_setting(&self) -> bool {
        !self.commands.read.trim().is_empty()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fans::commands::fake::FakeCommands;

    fn custom(up: &str, read: &str) -> (Custom, Arc<FakeCommands>) {
        let fake = Arc::new(FakeCommands::default());
        let commands = CustomCommands {
            up: up.to_string(),
            down: "myfans auto".to_string(),
            read: read.to_string(),
        };
        (Custom::new(commands, fake.clone()), fake)
    }

    #[test]
    fn the_placeholders_get_numbers() {
        let (mut app, fake) = custom("myfans set {percent} --rpm {rpm}", "");
        app.set(&Setting::Levels(vec![60, 70]), Some(5200)).unwrap();
        app.set(&Setting::Max, None).unwrap();
        assert_eq!(
            fake.lines(),
            vec![
                "sh -c myfans set 70 --rpm 5200",
                "sh -c myfans set 100 --rpm max",
            ]
        );
    }

    #[test]
    fn putting_back_runs_your_down_command() {
        let (mut app, fake) = custom("myfans set {percent}", "");
        app.set(&Setting::Auto, None).unwrap();
        app.set(&Setting::Saved("whatever".to_string()), None)
            .unwrap();
        assert_eq!(fake.lines(), vec!["sh -c myfans auto", "sh -c myfans auto"]);
    }

    #[test]
    fn a_read_command_gives_a_reading_to_compare() {
        let (mut app, fake) = custom("myfans set {percent}", "myfans get");
        fake.answer("myfans get", "mode: custom 70%\n");
        assert_eq!(
            app.read().unwrap().setting,
            Some(Setting::Saved("mode: custom 70%".to_string()))
        );
        let (mut app, _) = custom("myfans set {percent}", "");
        assert_eq!(app.read().unwrap().setting, None);
    }

    #[test]
    fn a_command_with_only_rpm_takes_rpm_itself() {
        assert!(custom("fanctl --rpm {rpm}", "").0.takes_rpm());
        assert!(!custom("fanctl {percent} {rpm}", "").0.takes_rpm());
        assert!(!custom("fanctl {percent}", "").0.takes_rpm());
    }

    #[test]
    fn a_failing_command_is_reported() {
        let (mut app, fake) = custom("myfans set {percent}", "");
        fake.fail("myfans set", "permission denied");
        assert_eq!(
            app.set(&Setting::Max, None).unwrap_err(),
            "your turn-up command failed: permission denied"
        );
    }

    #[test]
    fn rpm_without_a_speed_is_refused_not_left_empty() {
        let fake = Arc::new(FakeCommands::default());
        let commands = CustomCommands {
            up: "myfans {percent} {rpm}".to_string(),
            down: "myfans auto".to_string(),
            read: String::new(),
        };
        let mut custom = Custom::new(commands, fake.clone());
        let problem = custom
            .set(&Setting::Levels(vec![60, 60]), None)
            .unwrap_err();
        assert!(problem.contains("not both"), "{problem}");
        assert!(fake.calls.lock().unwrap().is_empty());
        // With a speed it runs.
        custom
            .set(&Setting::Levels(vec![60, 60]), Some(4000))
            .unwrap();
        assert_eq!(fake.lines(), vec!["sh -c myfans 60 4000"]);
    }
}
