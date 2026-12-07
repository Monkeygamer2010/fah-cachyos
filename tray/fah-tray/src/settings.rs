//! Everything about each setting in one place: its name, a one-sentence
//! description, the choices the Settings menu offers, the range a custom
//! value must be in, and how to check what someone typed.
//!
//! The menu (tray.rs), the dialogs (desktop.rs) and the comments in the
//! config file (`file_text` below) all take the descriptions from here, and
//! a test checks that README.md uses the same sentences, so they cannot
//! drift apart.

use crate::config::Config;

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
                "Write what auto-pause sees and does to a log file, to find out why it paused or \
                 did not resume."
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
        for description in descriptions {
            assert!(
                readme.contains(&words(description)),
                "README.md lacks: {description}"
            );
        }
    }
}
