//! Everything about each setting in one place: its name, a one-sentence
//! description, the choices the Settings menu offers, the range a custom
//! value must be in, and how to check what someone typed.
//!
//! The menu (tray.rs), the dialogs (desktop.rs) and the comments in the
//! config file (`file_text` below) all take the descriptions from here, and
//! a test checks that README.md uses the same sentences, so they cannot
//! drift apart.

use crate::config::Config;
use crate::fans::{self, AfterFolding, AppKind, Goal};

/// The settings that are a number.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Number {
    Threshold,
    Sustain,
    ResumeDelay,
}

/// The settings that are on or off.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Switch {
    AutoPause,
    Notifications,
    Debug,
    /// Not in the config file: a file in ~/.config/autostart (desktop.rs).
    Autostart,
    /// Not in the config file either: whether systemd starts the client's
    /// service when the computer boots (desktop.rs).
    BootStart,
}

/// Whether the client's service starts when the computer boots, as
/// `systemctl is-enabled fah-client.service` says (desktop.rs asks).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum BootStart {
    /// Not asked yet.
    #[default]
    Unknown,
    On,
    Off,
    /// It cannot be changed here, and why (e.g. the client is not installed).
    Unavailable(String),
}

impl BootStart {
    /// Turns what `systemctl is-enabled` printed into a `BootStart`. It
    /// prints one word: "enabled", "disabled", "masked", "not-found", and a
    /// few more that only matter for unusual setups. When it prints nothing,
    /// `errors` (what it printed as errors) says why: older systemd says "No
    /// such file or directory" for a service that does not exist; anything
    /// else means systemd could not be asked at all.
    pub fn from_systemctl(output: &str, errors: &str) -> BootStart {
        let errors = errors.trim();
        if output.trim().is_empty()
            && !errors.is_empty()
            && !errors.contains("No such file or directory")
        {
            let first_line = errors.lines().next().unwrap_or(errors);
            return BootStart::Unavailable(format!("systemd could not be asked ({first_line})"));
        }
        match output.trim() {
            "enabled" => BootStart::On,
            // "enabled-runtime" lasts only until the next reboot.
            "disabled" | "enabled-runtime" => BootStart::Off,
            "masked" | "masked-runtime" => BootStart::Unavailable(
                "the client's service is masked (sudo systemctl unmask fah-client)".to_string(),
            ),
            "" | "not-found" => {
                BootStart::Unavailable("the Folding@home client is not installed".to_string())
            }
            other => BootStart::Unavailable(format!("systemd says the service is \"{other}\"")),
        }
    }
}

/// What the user asked to change, from the menu or a dialog.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Change {
    Switch(Switch, bool),
    Number(Number, u64),
    AddIgnored(String),
    RemoveIgnored(String),
    ResetToDefaults,
    /// "Fans while folding": `None` for off.
    Fans(Option<Goal>),
    /// "After folding, fans go".
    FansAfter(AfterFolding),
    /// "Fan app".
    FanApp(AppKind),
    /// One of the custom commands.
    FanCommand(FanCommand, String),
    /// CoolerControl's access token, kept in a file of its own (never in
    /// the settings file).
    CoolerControlToken(Secret),
}

/// A secret, such as CoolerControl's access token. `{:?}` shows it as
/// "<hidden>", so it never reaches the debug log (which people attach to
/// bug reports) when the menu action carrying it is logged.
#[derive(Clone, PartialEq, Eq)]
pub struct Secret(pub String);

impl std::fmt::Debug for Secret {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("<hidden>")
    }
}

/// The fan settings' names and descriptions. In the menu they are all in
/// one submenu, "Fans".
pub const FANS_GROUP_NAME: &str = "Fans";
pub const FANS_GROUP_DESCRIPTION: &str =
    "Turn the laptop's fans up through your fan app while the client folds.";
pub const FANS_NAME: &str = "Fans while folding";
pub const FANS_DESCRIPTION: &str = "How fast the fans run while the client folds; schedules can \
     choose their own.";
pub const FANS_AFTER_NAME: &str = "After folding, fans go";
pub const FANS_AFTER_DESCRIPTION: &str = "Where the fans go about a minute after folding stops.";
pub const FAN_APP_NAME: &str = "Fan app";
pub const FAN_APP_DESCRIPTION: &str = "The app the tray asks to change the fans; only DAMX has \
     been tried on a real laptop.";
pub const MEASURE_NAME: &str = "Measure fan speeds…";
pub const MEASURE_DESCRIPTION: &str = "Spins the fans up and down for two or three minutes, on \
     AC power, to learn which RPM each level gives.";

/// The custom commands (fans/custom.rs).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FanCommand {
    Up,
    Down,
    Read,
}

impl FanCommand {
    pub const ALL: [FanCommand; 3] = [FanCommand::Up, FanCommand::Down, FanCommand::Read];

    pub fn name(self) -> &'static str {
        match self {
            FanCommand::Up => "Command to turn the fans up",
            FanCommand::Down => "Command to put the fans back",
            FanCommand::Read => "Command to read the fans",
        }
    }

    pub fn description(self) -> &'static str {
        match self {
            FanCommand::Up => {
                "Runs to turn the fans up; where it says {percent} or {rpm}, the level (1 to \
                 100) or the target in RPM (or max) is filled in."
            }
            FanCommand::Down => "Runs to put the fans back, also when the tray quits.",
            FanCommand::Read => {
                "Optional: prints what the fans are set to now, so the tray can tell when you \
                 changed them yourself."
            }
        }
    }

    pub fn key(self) -> &'static str {
        match self {
            FanCommand::Up => "fan_command_up",
            FanCommand::Down => "fan_command_down",
            FanCommand::Read => "fan_command_read",
        }
    }

    pub fn get(self, config: &Config) -> &str {
        match self {
            FanCommand::Up => &config.fan_command_up,
            FanCommand::Down => &config.fan_command_down,
            FanCommand::Read => &config.fan_command_read,
        }
    }

    pub fn set(self, config: &mut Config, command: String) {
        match self {
            FanCommand::Up => config.fan_command_up = command,
            FanCommand::Down => config.fan_command_down = command,
            FanCommand::Read => config.fan_command_read = command,
        }
    }

    /// Checks a typed command; returns it without surrounding spaces.
    pub fn check(self, text: &str) -> Result<String, String> {
        let command = text.trim();
        if command.contains(['\n', '\r']) {
            return Err("Put the command on one line.".to_string());
        }
        match self {
            FanCommand::Up if command.is_empty() => Err(
                "Enter the command that turns the fans up, such as: myfans set {percent}"
                    .to_string(),
            ),
            // Measuring and levels in percent have no RPM to fill in.
            FanCommand::Up if command.contains("{percent}") && command.contains("{rpm}") => Err(
                "Use {percent} or {rpm}, not both: measuring the fan speeds and levels in \
                 percent have no RPM to fill in."
                    .to_string(),
            ),
            FanCommand::Down if command.is_empty() => {
                Err("Enter the command that puts the fans back.".to_string())
            }
            _ => Ok(command.to_string()),
        }
    }
}

/// Checks a typed RPM target, up to `top` (the fastest the fans went when
/// measured) if known.
pub fn check_rpm(text: &str, top: Option<u32>) -> Result<u32, String> {
    let (min, max) = fans::RPM_RANGE;
    let max = top.map_or(max, |top| top.clamp(min, max));
    let wanted = format!("Enter a whole number of RPM from {min} to {max}.");
    let text = text.trim().replace(',', "");
    match text.parse::<u32>() {
        Ok(rpm) if (min..=max).contains(&rpm) => Ok(rpm),
        Ok(_) => Err(format!("{text} is out of range. {wanted}")),
        Err(_) => Err(wanted),
    }
}

/// Checks a typed level in percent.
pub fn check_percent(text: &str) -> Result<u8, String> {
    let wanted = "Enter a whole number from 1 to 100.".to_string();
    match text.trim().trim_end_matches('%').trim().parse::<u8>() {
        Ok(percent) if (1..=100).contains(&percent) => Ok(percent),
        _ => Err(wanted),
    }
}

/// The name and description of the ignore list.
pub const IGNORE_NAME: &str = "Ignored programs";
pub const IGNORE_DESCRIPTION: &str = "Programs that never pause folding; a name ending in * matches every name starting with the rest.";

/// Longest program name (or pattern) accepted in the ignore list. Linux
/// cuts process names to 15 characters; patterns are allowed some more.
const LONGEST_NAME: usize = 40;

impl Number {
    /// All of them, in menu order.
    pub const ALL: [Number; 3] = [Number::Threshold, Number::Sustain, Number::ResumeDelay];

    /// The name in the menu.
    pub fn name(self) -> &'static str {
        match self {
            Number::Threshold => "GPU threshold",
            Number::Sustain => "Pause after",
            Number::ResumeDelay => "Resume after",
        }
    }

    /// One sentence saying what it does.
    pub fn description(self) -> &'static str {
        match self {
            Number::Threshold => {
                "A program counts as using the GPU when it keeps the GPU busier than this."
            }
            Number::Sustain => {
                "How long a program must stay above the threshold before folding pauses."
            }
            Number::ResumeDelay => "How long the GPU must be free before folding starts again.",
        }
    }

    /// The name in the config file.
    pub fn key(self) -> &'static str {
        match self {
            Number::Threshold => "gpu_threshold_percent",
            Number::Sustain => "sustain_seconds",
            Number::ResumeDelay => "resume_delay_seconds",
        }
    }

    /// The values offered in the menu.
    pub fn choices(self) -> &'static [u64] {
        match self {
            Number::Threshold => &[3, 5, 6, 8, 10, 15, 20],
            Number::Sustain => &[2, 3, 5, 10, 15],
            Number::ResumeDelay => &[10, 30, 60, 120, 300],
        }
    }

    /// The smallest and largest value a custom value may have.
    pub fn range(self) -> (u64, u64) {
        match self {
            Number::Threshold => (1, 100),
            Number::Sustain => (1, 60),
            Number::ResumeDelay => (5, 3600),
        }
    }

    /// The unit, in words, for the dialog and the config file.
    pub fn unit_words(self) -> &'static str {
        match self {
            Number::Threshold => "percent",
            Number::Sustain | Number::ResumeDelay => "seconds",
        }
    }

    /// The current value in `config`.
    pub fn get(self, config: &Config) -> u64 {
        match self {
            Number::Threshold => u64::from(config.gpu_threshold_percent),
            Number::Sustain => config.sustain_seconds,
            Number::ResumeDelay => config.resume_delay_seconds,
        }
    }

    /// Stores `value` in `config`.
    pub fn set(self, config: &mut Config, value: u64) {
        match self {
            // The threshold is at most 100 (see `range`), so it fits.
            Number::Threshold => config.gpu_threshold_percent = value.min(100) as u32,
            Number::Sustain => config.sustain_seconds = value,
            Number::ResumeDelay => config.resume_delay_seconds = value,
        }
    }

    /// A value as the menu shows it: "8%", "5 s", "2 min".
    pub fn show(self, value: u64) -> String {
        match self {
            Number::Threshold => format!("{value}%"),
            _ if value >= 60 && value.is_multiple_of(60) => format!("{} min", value / 60),
            _ => format!("{value} s"),
        }
    }

    /// Checks what someone typed in the "Custom…" dialog. Returns the value,
    /// or a message saying what is wrong.
    pub fn check(self, text: &str) -> Result<u64, String> {
        let (min, max) = self.range();
        let wanted = format!("Enter a whole number from {min} to {max}.");
        let text = text.trim();
        match text.parse::<u64>() {
            Ok(value) if (min..=max).contains(&value) => Ok(value),
            Ok(_) => Err(format!("{text} is out of range. {wanted}")),
            Err(_) if text.is_empty() => Err(wanted),
            Err(_) => Err(format!("\"{text}\" is not a whole number. {wanted}")),
        }
    }
}

impl Switch {
    /// The name in the menu.
    pub fn name(self) -> &'static str {
        match self {
            Switch::AutoPause => "Auto-pause",
            Switch::Notifications => "Pause/resume notifications",
            Switch::Debug => "Debug log",
            Switch::Autostart => "Start the tray at login",
            Switch::BootStart => "Start folding at boot",
        }
    }

    /// One sentence saying what it does.
    pub fn description(self) -> &'static str {
        match self {
            Switch::AutoPause => {
                "Pause folding while a game or another program needs the NVIDIA GPU, and fold \
                 again once it is done."
            }
            Switch::Notifications => {
                "Show a notification when auto-pause pauses or resumes folding; error messages \
                 always show."
            }
            Switch::Debug => {
                "Write what the tray sees and does (auto-pause, schedules, fans) to a log file, \
                 to find out why something happened."
            }
            Switch::Autostart => {
                "Start this tray icon when you log in to Plasma; whether folding itself starts \
                 with the computer is the setting Start folding at boot."
            }
            Switch::BootStart => {
                "Start the Folding@home client when the computer starts; turning this off does \
                 not stop folding now, and the tray icon has its own setting, Start the tray at \
                 login."
            }
        }
    }

    /// Stores `on` in `config` (nothing for the two that are not kept there).
    pub fn set(self, config: &mut Config, on: bool) {
        match self {
            Switch::AutoPause => config.auto_pause = on,
            Switch::Notifications => config.notifications = on,
            Switch::Debug => config.debug = on,
            Switch::Autostart | Switch::BootStart => {}
        }
    }
}

/// Checks a program name typed in the "Add by name…" dialog. Returns the
/// name without surrounding spaces, or a message saying what is wrong.
pub fn check_program_name(text: &str) -> Result<String, String> {
    let name = text.trim();
    if name.is_empty() {
        return Err(
            "Enter a program name, as the command ps -o comm= -p PID shows it.".to_string(),
        );
    }
    if name.chars().count() > LONGEST_NAME {
        return Err(format!(
            "That is too long. Program names have at most 15 characters \
             (patterns at most {LONGEST_NAME})."
        ));
    }
    if name.chars().any(char::is_control) {
        return Err("A program name cannot contain line breaks or tabs.".to_string());
    }
    if name.trim_end_matches('*').contains('*') {
        return Err("Only a * at the end is allowed, e.g. obs*.".to_string());
    }
    Ok(name.to_string())
}

/// The text of the config file for `config`: every setting with its
/// description as a comment. Written on first run and whenever the
/// Settings menu changes something; `config::parse` reads it back.
pub fn file_text(config: &Config) -> String {
    let mut text = String::new();
    comment(
        &mut text,
        "fah-tray settings. Changes made in the tray's Settings menu apply at once and \
         rewrite this file. After editing it by hand, restart the tray:",
    );
    text.push_str("#   pkill -x fah-tray; setsid -f fah-tray >/dev/null 2>&1\n");

    setting(
        &mut text,
        Switch::AutoPause.name(),
        Switch::AutoPause.description(),
        &format!("auto_pause = {}", config.auto_pause),
    );
    for number in Number::ALL {
        let (min, max) = number.range();
        let about = format!(
            "{} In {}, from {min} to {max}.",
            number.description(),
            number.unit_words()
        );
        let line = format!("{} = {}", number.key(), number.get(config));
        setting(&mut text, number.name(), &about, &line);
    }
    let names: Vec<String> = config.ignore.iter().map(|name| quoted(name)).collect();
    setting(
        &mut text,
        IGNORE_NAME,
        &format!(
            "{IGNORE_DESCRIPTION} Names as `ps -o comm= -p <pid>` shows them (at most 15 \
             characters). The folding cores (FahCore_*) and the desktop (kwin_wayland, \
             kwin_x11, Xwayland, Xorg, plasmashell) are always ignored. Example: \
             [\"obs*\", \"blender\"]"
        ),
        &format!("ignore = [{}]", names.join(", ")),
    );
    setting(
        &mut text,
        Switch::Notifications.name(),
        Switch::Notifications.description(),
        &format!("notifications = {}", config.notifications),
    );
    setting(
        &mut text,
        FANS_NAME,
        &format!(
            "{FANS_DESCRIPTION} \"off\", \"max\" (the fan app's Max mode), a speed such as \
             \"6000 rpm\" for both fans (from {} to {}; measure the fan speeds first), or, \
             where the fan speeds cannot be read, a level such as \"70%\".",
            fans::RPM_RANGE.0,
            fans::RPM_RANGE.1
        ),
        &format!(
            "fans_while_folding = {}",
            quoted(&fans::general_key(config.fans_while_folding))
        ),
    );
    setting(
        &mut text,
        FANS_AFTER_NAME,
        &format!("{FANS_AFTER_DESCRIPTION} \"back\" or \"auto\"."),
        &format!(
            "fans_after_folding = \"{}\"",
            config.fans_after_folding.key()
        ),
    );
    let apps: Vec<String> = AppKind::ALL
        .iter()
        .map(|kind| format!("\"{}\"", kind.key()))
        .collect();
    setting(
        &mut text,
        FAN_APP_NAME,
        &format!(
            "{FAN_APP_DESCRIPTION} One of {} (\"auto\" uses the first one found running; \
             \"custom\" uses the commands below).",
            apps.join(", ")
        ),
        &format!("fan_app = \"{}\"", config.fan_app.key()),
    );
    for command in FanCommand::ALL {
        setting(
            &mut text,
            command.name(),
            command.description(),
            &format!("{} = {}", command.key(), quoted(command.get(config))),
        );
    }
    // The command to read the log goes on a line of its own.
    let about = format!("{} Read it with:", Switch::Debug.description());
    let line = format!(
        "#   tail -n 50 ~/.local/state/fah-tray/debug.log\ndebug = {}",
        config.debug
    );
    setting(&mut text, Switch::Debug.name(), &about, &line);
    text
}

/// Adds a blank line, "# Name: description" wrapped to fit, and the setting.
fn setting(text: &mut String, name: &str, about: &str, line: &str) {
    text.push('\n');
    comment(text, &format!("{name}: {about}"));
    text.push_str(line);
    text.push('\n');
}

/// Adds `words` as comment lines of at most 76 characters.
fn comment(text: &mut String, words: &str) {
    let mut line = String::from("#");
    for word in words.split_whitespace() {
        if line.len() + 1 + word.len() > 76 && line != "#" {
            text.push_str(&line);
            text.push('\n');
            line = String::from("#");
        }
        line.push(' ');
        line.push_str(word);
    }
    text.push_str(&line);
    text.push('\n');
}

/// `name` as a TOML string in double quotes. A JSON string is also a valid
/// TOML string (same escapes), so serde_json can write it.
fn quoted(name: &str) -> String {
    serde_json::Value::from(name).to_string()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::parse;

    #[test]
    fn the_file_reads_back_as_the_same_settings() {
        let config = Config {
            auto_pause: false,
            gpu_threshold_percent: 12,
            sustain_seconds: 7,
            resume_delay_seconds: 600,
            ignore: vec![
                "obs*".to_string(),
                "Main \"Thread\"".to_string(),
                "back\\slash".to_string(),
            ],
            notifications: false,
            debug: true,
            fans_while_folding: Some(Goal::Rpm(6000)),
            fans_after_folding: AfterFolding::Auto,
            fan_app: AppKind::CoolerControl,
            fan_command_up: "myfans set {percent} --name \"x\"".to_string(),
            fan_command_down: "myfans auto".to_string(),
            fan_command_read: String::new(),
        };
        assert_eq!(parse(&file_text(&config)), Ok(config));
        assert_eq!(parse(&file_text(&Config::default())), Ok(Config::default()));
    }

    #[test]
    fn the_file_explains_each_setting() {
        let text = file_text(&Config::default());
        assert!(
            text.contains("# Auto-pause: Pause folding while a game"),
            "{text}"
        );
        assert!(text.contains("\ngpu_threshold_percent = 8\n"));
        assert!(text.contains("from 1 to 100."));
        assert!(text.contains("#   pkill -x fah-tray; setsid -f fah-tray >/dev/null 2>&1"));
        assert!(text.contains("Read it with:\n#   tail -n 50 ~/.local/state/fah-tray/debug.log\n"));
        assert!(text.lines().all(|line| line.len() <= 76), "{text}");
    }

    #[test]
    fn checking_numbers() {
        assert_eq!(Number::Threshold.check(" 12 "), Ok(12));
        assert_eq!(Number::Threshold.check("100"), Ok(100));
        assert_eq!(
            Number::Threshold.check("0"),
            Err("0 is out of range. Enter a whole number from 1 to 100.".to_string())
        );
        assert_eq!(
            Number::Threshold.check("8.5"),
            Err("\"8.5\" is not a whole number. Enter a whole number from 1 to 100.".to_string())
        );
        assert_eq!(
            Number::Sustain.check(""),
            Err("Enter a whole number from 1 to 60.".to_string())
        );
        assert!(Number::Sustain.check("-3").is_err());
        assert!(Number::ResumeDelay.check("4").is_err());
        assert_eq!(Number::ResumeDelay.check("3600"), Ok(3600));
    }

    #[test]
    fn checking_program_names() {
        assert_eq!(check_program_name("  steam "), Ok("steam".to_string()));
        assert_eq!(check_program_name("obs*"), Ok("obs*".to_string()));
        assert_eq!(
            check_program_name("GameThread.exe"),
            Ok("GameThread.exe".to_string())
        );
        assert!(check_program_name("   ").is_err());
        assert!(check_program_name("a*b").is_err());
        assert!(check_program_name("two\nlines").is_err());
        assert!(check_program_name(&"x".repeat(41)).is_err());
    }

    #[test]
    fn the_fan_settings_in_the_file() {
        let text = file_text(&Config::default());
        assert!(text.contains("\nfans_while_folding = \"off\"\n"), "{text}");
        assert!(text.contains("\nfans_after_folding = \"back\"\n"));
        assert!(text.contains("\nfan_app = \"auto\"\n"));
        assert!(text.contains("\nfan_command_up = \"\"\n"));
        for (key, value) in [("max", Some(Goal::Max)), ("70%", Some(Goal::Percent(70)))] {
            let config = parse(&format!("fans_while_folding = \"{key}\"\n")).unwrap();
            assert_eq!(config.fans_while_folding, value);
        }
        let problem = parse("fans_while_folding = \"loud\"\n").unwrap_err();
        assert!(problem.contains("not a fan setting"), "{problem}");
        assert!(parse("fan_app = \"fancy\"\n").is_err());
    }

    #[test]
    fn checking_fan_values() {
        assert_eq!(check_rpm("6,000", Some(7000)), Ok(6000));
        assert_eq!(
            check_rpm("8000", Some(7000)),
            Err("8000 is out of range. Enter a whole number of RPM from 500 to 7000.".to_string())
        );
        assert!(check_rpm("fast", None).is_err());
        assert_eq!(check_percent(" 70% "), Ok(70));
        assert!(check_percent("0").is_err());
        assert_eq!(
            FanCommand::Up.check(" myfans {percent} "),
            Ok("myfans {percent}".to_string())
        );
        // A command without a placeholder is fine (it sets a fixed level or
        // switches a profile); an empty one is not.
        assert_eq!(
            FanCommand::Up.check("fw-fanctrl use deaf"),
            Ok("fw-fanctrl use deaf".to_string())
        );
        assert!(FanCommand::Up.check("  ").is_err());
        assert!(
            FanCommand::Up
                .check("myfans {percent} {rpm}")
                .unwrap_err()
                .contains("not both")
        );
        assert!(FanCommand::Up.check("myfans --rpm {rpm}").is_ok());
        assert!(FanCommand::Down.check("  ").is_err());
        assert_eq!(FanCommand::Read.check(""), Ok(String::new()));
        assert!(FanCommand::Read.check("a\nb").is_err());
    }

    #[test]
    fn showing_values() {
        assert_eq!(Number::Threshold.show(8), "8%");
        assert_eq!(Number::Sustain.show(5), "5 s");
        assert_eq!(Number::ResumeDelay.show(90), "90 s");
        assert_eq!(Number::ResumeDelay.show(120), "2 min");
    }

    #[test]
    fn choices_are_in_range_and_include_the_defaults() {
        let defaults = Config::default();
        for number in Number::ALL {
            let (min, max) = number.range();
            assert!(number.choices().iter().all(|v| (min..=max).contains(v)));
            assert!(number.choices().contains(&number.get(&defaults)));
        }
    }

    #[test]
    fn reading_systemctl_is_enabled() {
        assert_eq!(BootStart::from_systemctl("enabled\n", ""), BootStart::On);
        assert_eq!(BootStart::from_systemctl("disabled\n", ""), BootStart::Off);
        assert_eq!(
            BootStart::from_systemctl("enabled-runtime\n", ""),
            BootStart::Off
        );
        // Older systemd, for a service that does not exist.
        let missing = "Failed to get unit file state for fah-client.service: \
                       No such file or directory\n";
        assert_eq!(
            BootStart::from_systemctl("", missing),
            BootStart::Unavailable("the Folding@home client is not installed".to_string())
        );
        // No systemd to ask (seen in a container).
        let no_bus = "Failed to connect to system scope bus via local transport: \
                      No medium found\n";
        assert_eq!(
            BootStart::from_systemctl("", no_bus),
            BootStart::Unavailable(format!("systemd could not be asked ({})", no_bus.trim()))
        );
        let unavailable = |text: &str| match BootStart::from_systemctl(text, "") {
            BootStart::Unavailable(reason) => reason,
            other => panic!("{other:?}"),
        };
        assert!(unavailable("masked\n").contains("masked"));
        assert_eq!(
            unavailable("not-found\n"),
            "the Folding@home client is not installed"
        );
        assert_eq!(unavailable(""), "the Folding@home client is not installed");
        assert_eq!(
            unavailable("static\n"),
            "systemd says the service is \"static\""
        );
    }

    #[test]
    fn the_two_start_settings_point_to_each_other() {
        assert!(
            Switch::BootStart
                .description()
                .contains(Switch::Autostart.name())
        );
        assert!(
            Switch::Autostart
                .description()
                .contains(Switch::BootStart.name())
        );
        assert!(
            Switch::BootStart
                .description()
                .contains("does not stop folding now")
        );
    }

    #[test]
    fn the_readme_uses_the_same_descriptions() {
        // Line breaks in README.md do not matter, only the words.
        let words = |text: &str| text.split_whitespace().collect::<Vec<_>>().join(" ");
        let readme = words(include_str!("../../README.md"));
        let mut descriptions: Vec<&str> = Number::ALL.iter().map(|n| n.description()).collect();
        let switches = [
            Switch::AutoPause,
            Switch::Notifications,
            Switch::Debug,
            Switch::Autostart,
            Switch::BootStart,
        ];
        descriptions.extend(switches.iter().map(|s| s.description()));
        descriptions.push(IGNORE_DESCRIPTION);
        descriptions.extend([
            FANS_GROUP_DESCRIPTION,
            FANS_DESCRIPTION,
            FANS_AFTER_DESCRIPTION,
            FAN_APP_DESCRIPTION,
            MEASURE_DESCRIPTION,
        ]);
        for description in descriptions {
            assert!(
                readme.contains(&words(description)),
                "README.md lacks: {description}"
            );
        }
    }
}
