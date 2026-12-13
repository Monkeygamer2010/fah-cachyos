//! Fan control while folding: the tray turns the laptop's fans up through a
//! fan-control app while the client folds, and puts them back afterwards.
//!
//! The tray never writes to the fans itself (that needs root). It asks an
//! app that already runs as a system service and lets normal users in:
//!
//! - damx.rs: DAMX (Div Acer Manager Max), through its daemon's socket.
//! - nbfc.rs: NBFC-Linux, through its service's socket.
//! - asusctl.rs: asusctl (asusd), through its own command, `asusctl`.
//! - coolercontrol.rs: CoolerControl, through its web API (with an access
//!   token made once in CoolerControl).
//! - custom.rs: two commands of your own, for any other app.
//!
//! Each of them is a `FanApp`: it reads what the app is set to (a
//! `Reading`) and sets it (a `Setting`). Everything else — when to turn the
//! fans up, when to put them back, noticing that you changed them yourself
//! — is decided elsewhere, the same way for every app.

// Until the tray uses all of this (the fan wiring commit), some of it is
// only used by the tests.
#![allow(dead_code)]

pub mod asusctl;
pub mod commands;
pub mod coolercontrol;
pub mod custom;
pub mod damx;
pub mod measure;
pub mod nbfc;
pub mod rpm;

use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use crate::fans::commands::Commands;

/// What a fan app is set to, as the tray sees it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Setting {
    /// The app's automatic fan control (the firmware decides).
    Auto,
    /// The app's Max mode. For DAMX this is the firmware's own Max mode,
    /// which can spin faster than 100% in custom mode.
    Max,
    /// A level per fan, in percent (1 to 100), in the app's order of fans
    /// (DAMX: CPU fan, then GPU fan). 0 means that one fan is on automatic.
    Levels(Vec<u8>),
    /// A state only the app itself understands (asusctl's fan curves,
    /// CoolerControl's channel settings, what a custom read command
    /// printed). It can be put back exactly as it was.
    Saved(String),
}

impl Setting {
    /// "automatic", "Max", "70%", "CPU 60%, GPU 70%", "as saved".
    pub fn words(&self, fan_names: &[String]) -> String {
        match self {
            Setting::Auto => "automatic".to_string(),
            Setting::Max => "Max".to_string(),
            Setting::Levels(levels) if levels.iter().all(|level| *level == levels[0]) => {
                match levels.first() {
                    Some(0) => "automatic".to_string(),
                    Some(level) => format!("{level}%"),
                    None => "no fans".to_string(),
                }
            }
            Setting::Levels(levels) => levels
                .iter()
                .enumerate()
                .map(|(index, level)| {
                    let name = fan_names
                        .get(index)
                        .cloned()
                        .unwrap_or_else(|| format!("fan {}", index + 1));
                    if *level == 0 {
                        format!("{name} automatic")
                    } else {
                        format!("{name} {level}%")
                    }
                })
                .collect::<Vec<_>>()
                .join(", "),
            Setting::Saved(_) => "its own settings".to_string(),
        }
    }
}

/// What a fan app said when it was asked.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Reading {
    /// What it is set to now; `None` when the app cannot say (a custom
    /// setup without a read command).
    pub setting: Option<Setting>,
    /// Why the fans must not be turned up now, if the app says so: DAMX in
    /// its Quiet (or Low-power) profile, where its own window hides Max and
    /// manual fan control.
    pub hold_off: Option<String>,
    /// Something that changes when the app's service restarts (DAMX: its
    /// socket file; NBFC: its process ID). A restart can put the fans back
    /// on its own, so it is treated like a wake from sleep.
    pub instance: Option<String>,
    /// "DAMX 0.5.2", for Settings.
    pub version: Option<String>,
}

/// One fan-control app. All of them run as a system service; the tray only
/// ever talks to that service, as a normal user, without a password.
pub trait FanApp: Send {
    /// Which app this is.
    fn kind(&self) -> AppKind;
    /// Reads what the app is set to now.
    fn read(&mut self) -> Result<Reading, String>;
    /// Sets the fans. `rpm` is the target in RPM when there is one, for a
    /// custom command that takes RPM itself (`{rpm}`).
    fn set(&mut self, setting: &Setting, rpm: Option<u32>) -> Result<(), String>;
    /// The fans' names in the order of `Setting::Levels`, as far as known.
    fn fan_names(&self) -> Vec<String>;
    /// True if two readings mean the same. Apps that store levels
    /// differently from how they show them (asusctl: 0-255) allow for the
    /// rounding.
    fn same(&self, a: &Setting, b: &Setting) -> bool {
        a == b
    }
    /// True if the app takes a target in RPM itself (a custom command with
    /// `{rpm}` and no `{percent}`): then no measured table is needed.
    fn takes_rpm(&self) -> bool {
        false
    }
}

/// The fan apps the tray knows, and the choice in Settings.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum AppKind {
    /// Use the first app found running (Settings shows which).
    #[default]
    Auto,
    Damx,
    Nbfc,
    Asusctl,
    CoolerControl,
    /// Your own commands (custom.rs).
    Custom,
}

impl AppKind {
    /// The choices in Settings, in menu order.
    pub const ALL: [AppKind; 6] = [
        AppKind::Auto,
        AppKind::Damx,
        AppKind::Nbfc,
        AppKind::Asusctl,
        AppKind::CoolerControl,
        AppKind::Custom,
    ];

    /// The apps auto-detect tries, in this order.
    pub const DETECTED: [AppKind; 4] = [
        AppKind::Damx,
        AppKind::Nbfc,
        AppKind::CoolerControl,
        AppKind::Asusctl,
    ];

    /// The word in the config file: "damx".
    pub fn key(self) -> &'static str {
        match self {
            AppKind::Auto => "auto",
            AppKind::Damx => "damx",
            AppKind::Nbfc => "nbfc",
            AppKind::Asusctl => "asusctl",
            AppKind::CoolerControl => "coolercontrol",
            AppKind::Custom => "custom",
        }
    }

    /// Its name: "DAMX".
    pub fn name(self) -> &'static str {
        match self {
            AppKind::Auto => "Auto-detect",
            AppKind::Damx => "DAMX",
            AppKind::Nbfc => "NBFC-Linux",
            AppKind::Asusctl => "asusctl",
            AppKind::CoolerControl => "CoolerControl",
            AppKind::Custom => "Custom commands",
        }
    }

    /// Only DAMX has been tried on a real laptop; the others are built from
    /// their source code and tested against stand-ins.
    pub fn tested(self) -> bool {
        matches!(self, AppKind::Damx | AppKind::Auto)
    }

    /// The name with "(untested)" where that applies, for Settings.
    pub fn menu_name(self) -> String {
        if self.tested() || self == AppKind::Custom {
            self.name().to_string()
        } else {
            format!("{} (untested)", self.name())
        }
    }
}

/// Everything the apps need from outside: where their sockets are, how to
/// run commands, and your settings for CoolerControl and custom commands.
/// Tests point all of it at stand-ins.
#[derive(Clone)]
pub struct Setup {
    /// DAMX's socket.
    pub damx_socket: PathBuf,
    /// NBFC's socket (the first one that exists is used).
    pub nbfc_sockets: Vec<PathBuf>,
    /// CoolerControl's address and the file holding your access token.
    pub coolercontrol_url: String,
    pub coolercontrol_token_file: Option<PathBuf>,
    /// Your custom commands.
    pub custom: custom::CustomCommands,
    /// Runs programs (asusctl, curl, your commands).
    pub commands: Arc<dyn Commands>,
}

impl Setup {
    /// The real places.
    pub fn real(token_file: Option<PathBuf>, custom: custom::CustomCommands) -> Setup {
        Setup {
            damx_socket: PathBuf::from(damx::SOCKET),
            nbfc_sockets: nbfc::SOCKETS.iter().map(PathBuf::from).collect(),
            coolercontrol_url: coolercontrol::URL.to_string(),
            coolercontrol_token_file: token_file,
            custom,
            commands: Arc::new(commands::RealCommands::default()),
        }
    }

    /// The NBFC socket that exists, if any.
    fn nbfc_socket(&self) -> Option<&Path> {
        self.nbfc_sockets
            .iter()
            .find(|path| path.exists())
            .map(PathBuf::as_path)
    }
}

/// What auto-detect (or the chosen app) found, for Settings.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Found {
    /// The app in use, if one answered.
    pub kind: Option<AppKind>,
    /// One line per app looked at: "DAMX: found (daemon 0.5.2)",
    /// "NBFC-Linux (untested): not set up".
    pub lines: Vec<String>,
}

/// Opens the app chosen in Settings, or with `AppKind::Auto` the first one
/// that answers. Returns the app and what was found.
pub fn open(choice: AppKind, setup: &Setup) -> (Option<Box<dyn FanApp>>, Found) {
    let kinds: Vec<AppKind> = match choice {
        AppKind::Auto => AppKind::DETECTED.to_vec(),
        kind => vec![kind],
    };
    let mut lines = Vec::new();
    for kind in kinds {
        let Some(mut app) = make(kind, setup) else {
            lines.push(format!("{}: {}", kind.menu_name(), not_set_up(kind)));
            continue;
        };
        match app.read() {
            Ok(reading) => {
                let version = reading
                    .version
                    .map(|version| format!(" ({version})"))
                    .unwrap_or_default();
                lines.push(format!("{}: found{version}", kind.menu_name()));
                return (
                    Some(app),
                    Found {
                        kind: Some(kind),
                        lines,
                    },
                );
            }
            Err(problem) => lines.push(format!("{}: {problem}", kind.menu_name())),
        }
    }
    (None, Found { kind: None, lines })
}

/// Why `make` could not make an app of this kind.
fn not_set_up(kind: AppKind) -> &'static str {
    match kind {
        AppKind::Nbfc => "not running (no service socket)",
        AppKind::CoolerControl => "no access token yet (see Settings)",
        AppKind::Custom => "no commands entered yet",
        _ => "not available",
    }
}

/// Makes one app from `setup`, or `None` if it cannot be used at all (no
/// socket, no token, no commands). Making one does not talk to it yet.
pub fn make(kind: AppKind, setup: &Setup) -> Option<Box<dyn FanApp>> {
    match kind {
        AppKind::Damx => Some(Box::new(damx::Damx::new(setup.damx_socket.clone()))),
        AppKind::Nbfc => setup
            .nbfc_socket()
            .map(|path| Box::new(nbfc::Nbfc::new(path.to_path_buf())) as Box<dyn FanApp>),
        AppKind::CoolerControl => {
            let token = setup
                .coolercontrol_token_file
                .as_deref()
                .and_then(coolercontrol::read_token)?;
            Some(Box::new(coolercontrol::CoolerControl::new(
                setup.coolercontrol_url.clone(),
                token,
                setup.commands.clone(),
            )))
        }
        AppKind::Asusctl => Some(Box::new(asusctl::Asusctl::new(setup.commands.clone()))),
        AppKind::Custom => {
            if setup.custom.up.trim().is_empty() || setup.custom.down.trim().is_empty() {
                None
            } else {
                Some(Box::new(custom::Custom::new(
                    setup.custom.clone(),
                    setup.commands.clone(),
                )))
            }
        }
        AppKind::Auto => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fans::commands::fake::FakeCommands;
    use crate::fans::damx::tests::{FakeDaemon, tempdir::TempDir};

    /// A setup where nothing is installed, except what a test adds.
    fn nothing(dir: &TempDir) -> Setup {
        Setup {
            damx_socket: dir.path().join("DAMX.sock"),
            nbfc_sockets: vec![dir.path().join("nbfc_service.socket")],
            coolercontrol_url: coolercontrol::URL.to_string(),
            coolercontrol_token_file: Some(dir.path().join("coolercontrol-token")),
            custom: custom::CustomCommands::default(),
            commands: Arc::new({
                let fake = FakeCommands::default();
                fake.fail("asusctl", "asusctl is not installed");
                fake
            }),
        }
    }

    #[test]
    fn auto_detect_finds_damx_first() {
        let dir = TempDir::new();
        let daemon = FakeDaemon::start();
        let mut setup = nothing(&dir);
        setup.damx_socket = daemon.socket.clone();
        let (app, found) = open(AppKind::Auto, &setup);
        assert_eq!(app.unwrap().kind(), AppKind::Damx);
        assert_eq!(found.kind, Some(AppKind::Damx));
        assert_eq!(found.lines, vec!["DAMX: found (daemon 0.5.2)"]);
    }

    #[test]
    fn auto_detect_says_what_it_tried() {
        let dir = TempDir::new();
        let (app, found) = open(AppKind::Auto, &nothing(&dir));
        assert!(app.is_none());
        assert_eq!(found.kind, None);
        assert_eq!(found.lines.len(), 4);
        assert!(found.lines[0].starts_with("DAMX: DAMX's daemon is not running"));
        assert_eq!(
            found.lines[1],
            "NBFC-Linux (untested): not running (no service socket)"
        );
        assert_eq!(
            found.lines[2],
            "CoolerControl (untested): no access token yet (see Settings)"
        );
        assert_eq!(
            found.lines[3],
            "asusctl (untested): asusctl: asusctl is not installed"
        );
    }

    #[test]
    fn custom_commands_are_used_only_when_chosen_and_entered() {
        let dir = TempDir::new();
        let mut setup = nothing(&dir);
        assert!(open(AppKind::Custom, &setup).0.is_none());
        setup.custom = custom::CustomCommands {
            up: "myfans {percent}".to_string(),
            down: "myfans auto".to_string(),
            read: String::new(),
        };
        let (app, found) = open(AppKind::Custom, &setup);
        assert_eq!(app.unwrap().kind(), AppKind::Custom);
        assert_eq!(found.lines, vec!["Custom commands: found"]);
        // Auto-detect never picks your commands on its own.
        assert!(open(AppKind::Auto, &setup).0.is_none());
    }

    #[test]
    fn settings_in_words() {
        let names = vec!["CPU fan".to_string(), "GPU fan".to_string()];
        assert_eq!(Setting::Auto.words(&names), "automatic");
        assert_eq!(Setting::Levels(vec![70, 70]).words(&names), "70%");
        assert_eq!(
            Setting::Levels(vec![0, 70]).words(&names),
            "CPU fan automatic, GPU fan 70%"
        );
    }
}
