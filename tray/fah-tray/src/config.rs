//! Settings from ~/.config/fah-tray/config.toml, created with the defaults
//! on first run, rewritten by the settings window and read again when it
//! is saved by hand (see settings.rs for what each setting means).

use serde::{Deserialize, Deserializer};
use std::ffi::OsString;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use crate::fans::{self, AfterFolding, AppKind, Goal};
use crate::settings;

/// The settings. `#[derive(Deserialize)]` lets the `toml` crate fill this in
/// from the file; `#[serde(default)]` takes any missing setting from
/// `Config::default()`, and `deny_unknown_fields` reports typos.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Config {
    /// Pause folding while another program uses the NVIDIA GPU.
    pub auto_pause: bool,
    /// A program counts as using the GPU above this busy percentage.
    pub gpu_threshold_percent: u32,
    /// ...when it stays above the threshold for this many seconds.
    pub sustain_seconds: u64,
    /// Fold again this many seconds after the GPU is free.
    pub resume_delay_seconds: u64,
    /// Extra process names that never trigger a pause. A name ending in "*"
    /// matches every name that starts with the part before it.
    pub ignore: Vec<String>,
    /// Show a notification when auto-pause pauses or resumes folding.
    pub notifications: bool,
    /// Write what auto-pause sees and does to a log file (debuglog.rs).
    pub debug: bool,
    /// "Fans while folding": `None` for off (fans/mod.rs).
    #[serde(deserialize_with = "read_fans")]
    pub fans_while_folding: Option<Goal>,
    /// "After folding, fans go".
    pub fans_after_folding: AfterFolding,
    /// "Fan app": which fan-control app to ask.
    pub fan_app: AppKind,
    /// Custom commands (fans/custom.rs): turn the fans up, put them back,
    /// and (optional) read what they are set to.
    pub fan_command_up: String,
    pub fan_command_down: String,
    pub fan_command_read: String,
}

impl Config {
    /// The fan settings, as the fan thread takes them.
    pub fn fan_settings(&self) -> fans::worker::FanSettings {
        fans::worker::FanSettings {
            general: self.fans_while_folding,
            after: self.fans_after_folding,
            app: self.fan_app,
            custom: fans::custom::CustomCommands {
                up: self.fan_command_up.clone(),
                down: self.fan_command_down.clone(),
                read: self.fan_command_read.clone(),
            },
        }
    }
}

/// Reads `fans_while_folding`: "off", "max", "6000 rpm" or "70%".
fn read_fans<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Option<Goal>, D::Error> {
    let text = String::deserialize(deserializer)?;
    fans::parse_general(&text).map_err(serde::de::Error::custom)
}

impl Default for Config {
    /// The defaults, written to the file on first run and by "Reset to
    /// defaults". 8% for 5 s catches quiet game scenes that sit at 12-14%,
    /// which 10% for 10 s missed.
    fn default() -> Config {
        Config {
            auto_pause: true,
            gpu_threshold_percent: 8,
            sustain_seconds: 5,
            resume_delay_seconds: 30,
            ignore: Vec::new(),
            notifications: true,
            debug: false,
            fans_while_folding: None,
            fans_after_folding: AfterFolding::Back,
            fan_app: AppKind::Auto,
            fan_command_up: String::new(),
            fan_command_down: String::new(),
            fan_command_read: String::new(),
        }
    }
}

/// Where the tray keeps its files. Each is `None` when HOME is not set.
#[derive(Debug, Clone, Default)]
pub struct Paths {
    /// ~/.config/fah-tray/config.toml
    pub config_file: Option<PathBuf>,
    /// ~/.local/state/fah-tray: the pause file, the debug log and what the
    /// schedules remember (scheduler.rs).
    pub state_dir: Option<PathBuf>,
    /// ~/.config/fah-tray/schedule.toml (schedule.rs).
    pub schedule_file: Option<PathBuf>,
    /// ~/.cache/fah-tray/causes.json: the list of causes (causes.rs).
    pub cause_cache: Option<PathBuf>,
    /// ~/.config/autostart/fah-tray.desktop. A file there with the same name
    /// as the package's /etc/xdg/autostart/fah-tray.desktop replaces it, so
    /// one with `Hidden=true` turns starting at login off (desktop.rs).
    pub autostart_file: Option<PathBuf>,
    /// ~/.config/fah-tray/coolercontrol-token: CoolerControl's access
    /// token, readable only by you (fans/coolercontrol.rs).
    pub coolercontrol_token: Option<PathBuf>,
    /// $XDG_RUNTIME_DIR (/run/user/<uid>), or the state directory if that
    /// is not set: the settings window's two files, while it is open
    /// (settings_window.rs).
    pub runtime_dir: Option<PathBuf>,
}

impl Paths {
    /// The usual places, honouring $XDG_CONFIG_HOME and $XDG_STATE_HOME.
    pub fn for_this_user() -> Paths {
        let config = base_dir("XDG_CONFIG_HOME", ".config");
        let state_dir = base_dir("XDG_STATE_HOME", ".local/state").map(|dir| dir.join("fah-tray"));
        let runtime_dir = std::env::var_os("XDG_RUNTIME_DIR")
            .map(PathBuf::from)
            .filter(|dir| dir.is_absolute())
            .or_else(|| state_dir.clone());
        Paths {
            config_file: config.clone().map(|dir| dir.join("fah-tray/config.toml")),
            state_dir,
            runtime_dir,
            schedule_file: config.clone().map(|dir| dir.join("fah-tray/schedule.toml")),
            cause_cache: crate::causes::cache_file(),
            autostart_file: config
                .clone()
                .map(|dir| dir.join("autostart/fah-tray.desktop")),
            coolercontrol_token: config.map(|dir| dir.join("fah-tray/coolercontrol-token")),
        }
    }
}

/// Reads the config file, creating it with the defaults if it does not exist
/// yet. Never fails: on any problem it uses the defaults, so the tray always
/// starts, and also returns a short description of the problem for the
/// tooltip (the tray usually starts at login, where nobody sees what it
/// prints).
pub fn load(path: Option<&Path>) -> (Config, Option<String>) {
    let Some(path) = path else {
        eprintln!("fah-tray: HOME is not set, using default settings");
        return (Config::default(), None);
    };

    match fs::read_to_string(path) {
        Ok(text) => match parse(&text) {
            Ok(config) => (config, None),
            Err(error) => {
                eprintln!(
                    "fah-tray: {}: {error}; using default settings",
                    path.display()
                );
                (Config::default(), Some(short_problem(&error)))
            }
        },
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            // First run: write the defaults.
            if let Err(error) = save(&Config::default(), path) {
                eprintln!("fah-tray: could not create {}: {error}", path.display());
            }
            (Config::default(), None)
        }
        // There, but it cannot be read (not UTF-8 text, say): the defaults,
        // and the file is left as it is for you to fix.
        Err(error) => {
            eprintln!(
                "fah-tray: {}: {error}; using default settings",
                path.display()
            );
            (Config::default(), Some(read_problem(&error)))
        }
    }
}

/// Why the settings file could not be read, in a few words.
pub fn read_problem(error: &io::Error) -> String {
    if error.kind() == io::ErrorKind::InvalidData {
        "it is not valid UTF-8 text".to_string()
    } else {
        format!("it cannot be read: {error}")
    }
}

/// Writes `config` to the file at `path`, with every setting explained
/// (settings::file_text). Like the pause file, it writes a temporary file
/// first and renames it, so a crash never leaves half a file behind.
pub fn save(config: &Config, path: &Path) -> io::Result<()> {
    if let Some(dir) = path.parent() {
        fs::create_dir_all(dir)?;
    }
    let temporary = path.with_extension("toml.tmp");
    fs::write(&temporary, settings::file_text(config))?;
    fs::rename(&temporary, path)
}

/// Boils a TOML error message down to one line: "line 3: invalid type:
/// floating point `8.5`, expected u32". The full message also draws the
/// line with a marker under the mistake, which does not fit a tooltip.
pub fn short_problem(error: &str) -> String {
    let lines: Vec<&str> = error.lines().map(str::trim).collect();
    let what = lines.iter().rev().find(|line| !line.is_empty());
    let line_number = lines
        .first()
        .and_then(|first| first.split(" at line ").nth(1))
        .and_then(|rest| rest.split(',').next());
    match (line_number, what) {
        (Some(number), Some(what)) => format!("line {number}: {what}"),
        _ => what.unwrap_or(&"unreadable").to_string(),
    }
}

/// Turns the text of a config file into a `Config`, or explains what is
/// wrong with it.
pub fn parse(text: &str) -> Result<Config, String> {
    toml::from_str(text).map_err(|error| error.to_string())
}

/// The directory named by the environment variable `variable` (e.g.
/// $XDG_CONFIG_HOME), or `under_home` inside the home directory if it is
/// not set. `None` if HOME is not set either.
pub fn base_dir(variable: &str, under_home: &str) -> Option<PathBuf> {
    choose_dir(
        std::env::var_os(variable),
        std::env::var_os("HOME"),
        under_home,
    )
}

/// `base_dir` without reading the environment, so it can be tested. The
/// XDG Base Directory rules say to ignore a relative path in these
/// variables: it would depend on the folder the tray was started from.
fn choose_dir(
    value: Option<OsString>,
    home: Option<OsString>,
    under_home: &str,
) -> Option<PathBuf> {
    match value {
        Some(dir) if Path::new(&dir).is_absolute() => Some(PathBuf::from(dir)),
        _ => Some(PathBuf::from(home?).join(under_home)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn xdg_directories() {
        let home = || Some(OsString::from("/home/someone"));
        let dir = |text: &str| Some(OsString::from(text));
        assert_eq!(
            choose_dir(dir("/data/config"), home(), ".config"),
            Some(PathBuf::from("/data/config"))
        );
        // Not set, empty or relative: the usual place in the home directory.
        for value in [None, dir(""), dir("config"), dir("./config")] {
            assert_eq!(
                choose_dir(value, home(), ".config"),
                Some(PathBuf::from("/home/someone/.config"))
            );
        }
        assert_eq!(choose_dir(None, None, ".config"), None);
    }

    #[test]
    fn missing_settings_use_defaults() {
        let config = parse("resume_delay_seconds = 60\nignore = [\"obs*\"]").unwrap();
        assert_eq!(config.resume_delay_seconds, 60);
        assert_eq!(config.ignore, vec!["obs*".to_string()]);
        assert_eq!(config.gpu_threshold_percent, 8);
        assert!(config.auto_pause && config.notifications);
    }

    #[test]
    fn a_file_from_an_older_version_still_reads() {
        // 0.1.x files have no "notifications" line and an older header.
        let old = "# fah-tray settings. After editing, restart the tray\n\
                   auto_pause = true\ngpu_threshold_percent = 10\nsustain_seconds = 10\n\
                   resume_delay_seconds = 30\nignore = []\ndebug = false\n";
        let config = parse(old).unwrap();
        assert_eq!(config.gpu_threshold_percent, 10);
        assert!(config.notifications);
    }

    #[test]
    fn saving_and_first_run() {
        let dir = std::env::temp_dir().join(format!("fah-tray-config-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let path = dir.join("fah-tray/config.toml");

        // First run: the file is created with the defaults.
        assert_eq!(load(Some(&path)), (Config::default(), None));
        assert_eq!(
            parse(&fs::read_to_string(&path).unwrap()),
            Ok(Config::default())
        );

        // Saved values come back, and no temporary file is left over.
        let config = Config {
            ignore: vec!["obs*".to_string()],
            ..Config::default()
        };
        save(&config, &path).unwrap();
        assert_eq!(load(Some(&path)), (config, None));
        assert!(!path.with_extension("toml.tmp").exists());

        // A mistake: defaults, and what is wrong.
        fs::write(&path, "gpu_threshold_percent = 8.5\n").unwrap();
        let (config, problem) = load(Some(&path));
        assert_eq!(config, Config::default());
        assert!(problem.unwrap().starts_with("line 1: invalid type"));
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_file_that_cannot_be_read_is_not_replaced_at_start() {
        let dir =
            std::env::temp_dir().join(format!("fah-tray-config-bytes-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("config.toml");
        let bytes = b"gpu_threshold_percent = 12\n# caf\xe9\n".to_vec();
        fs::write(&path, &bytes).unwrap();
        let (config, problem) = load(Some(&path));
        assert_eq!(config, Config::default());
        assert!(problem.unwrap().contains("not valid UTF-8"));
        assert_eq!(fs::read(&path).unwrap(), bytes, "kept as it was");
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn typos_are_reported() {
        assert!(parse("auto_paws = false").is_err());
        assert!(parse("gpu_threshold_percent = \"ten\"").is_err());
    }

    #[test]
    fn problems_fit_on_one_line() {
        let error = parse("auto_pause = true\ngpu_threshold_percent = 8.5").unwrap_err();
        assert_eq!(
            short_problem(&error),
            "line 2: invalid type: floating point `8.5`, expected u32"
        );
        let error = parse("auto_paws = false").unwrap_err();
        assert!(
            short_problem(&error).starts_with("line 1: unknown field `auto_paws`"),
            "{error}"
        );
    }
}
