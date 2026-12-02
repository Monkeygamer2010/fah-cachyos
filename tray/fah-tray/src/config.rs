//! Settings from ~/.config/fah-tray/config.toml, created with the defaults
//! on first run.

use serde::Deserialize;
use std::fs;
use std::path::PathBuf;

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
    /// Write what auto-pause sees and does to a log file (debuglog.rs).
    pub debug: bool,
}

impl Default for Config {
    /// The defaults, also written out as DEFAULT_FILE below.
    fn default() -> Config {
        Config {
            auto_pause: true,
            gpu_threshold_percent: 10,
            sustain_seconds: 10,
            resume_delay_seconds: 30,
            ignore: Vec::new(),
            debug: false,
        }
    }
}

/// The file written on first run. A test checks that it matches
/// `Config::default()`.
pub const DEFAULT_FILE: &str = r#"# fah-tray settings. After editing, restart the tray: choose "Close tray
# only" in its menu, then start "Folding@home Tray" from the app menu.

# Pause folding while another program uses the NVIDIA GPU, and fold again
# once it is done. Only undoes pauses that fah-tray made itself.
auto_pause = true

# A program counts as using the GPU when it keeps the GPU busier than this
# (percent, 0-100) for at least sustain_seconds.
gpu_threshold_percent = 10
sustain_seconds = 10

# Seconds to wait after the GPU is free before folding again.
resume_delay_seconds = 30

# Process names that never trigger a pause, as shown by
#   ps -o comm= -p <pid>
# (at most 15 characters). A name ending in "*" matches every name that
# starts with the rest, e.g. "obs*". The folding cores (FahCore_*) and the
# desktop (kwin_wayland, kwin_x11, Xwayland, Xorg, plasmashell) are always
# ignored.
ignore = []

# Write what auto-pause sees and does (programs above the threshold, the
# countdown, pauses and resumes) to ~/.local/state/fah-tray/debug.log, to
# find out why it paused or did not resume. Read it with
#   tail -n 50 ~/.local/state/fah-tray/debug.log
debug = false
"#;

/// Reads the config file, creating it with the defaults if it does not exist
/// yet. Never fails: on any problem it uses the defaults, so the tray always
/// starts, and also returns a short description of the problem for the
/// tooltip (the tray usually starts at login, where nobody sees what it
/// prints).
pub fn load() -> (Config, Option<String>) {
    let Some(path) = config_path() else {
        eprintln!("fah-tray: HOME is not set, using default settings");
        return (Config::default(), None);
    };

    match fs::read_to_string(&path) {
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
        Err(_) => {
            // First run (or unreadable file): write the defaults.
            let written = path
                .parent()
                .map_or(Ok(()), fs::create_dir_all)
                .and_then(|()| fs::write(&path, DEFAULT_FILE));
            if let Err(error) = written {
                eprintln!("fah-tray: could not create {}: {error}", path.display());
            }
            (Config::default(), None)
        }
    }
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

/// ~/.local/state/fah-tray, honouring $XDG_STATE_HOME: where the tray keeps
/// files that are not settings (pause_file.rs). `None` if HOME is not set.
pub fn state_dir() -> Option<PathBuf> {
    let base = match std::env::var_os("XDG_STATE_HOME") {
        Some(dir) if !dir.is_empty() => PathBuf::from(dir),
        _ => PathBuf::from(std::env::var_os("HOME")?).join(".local/state"),
    };
    Some(base.join("fah-tray"))
}

/// ~/.config/fah-tray/config.toml, honouring $XDG_CONFIG_HOME.
fn config_path() -> Option<PathBuf> {
    let base = match std::env::var_os("XDG_CONFIG_HOME") {
        Some(dir) if !dir.is_empty() => PathBuf::from(dir),
        _ => PathBuf::from(std::env::var_os("HOME")?).join(".config"),
    };
    Some(base.join("fah-tray").join("config.toml"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_file_matches_defaults() {
        assert_eq!(parse(DEFAULT_FILE), Ok(Config::default()));
    }

    #[test]
    fn missing_settings_use_defaults() {
        let config = parse("resume_delay_seconds = 60\nignore = [\"obs*\"]").unwrap();
        assert_eq!(config.resume_delay_seconds, 60);
        assert_eq!(config.ignore, vec!["obs*".to_string()]);
        assert_eq!(config.gpu_threshold_percent, 10);
        assert!(config.auto_pause);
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
