//! CoolerControl (gitlab.com/coolercontrol/coolercontrol), through its web
//! API on this computer. Built from its source code and API description
//! (openapi/openapi.json, 5.2.0) and tested against a stand-in: untested on
//! a real computer.
//!
//! Its daemon runs as root and answers on http://localhost:11987. Every call
//! needs a login: the tray uses an access token that you make once in
//! CoolerControl (Settings, Access Tokens, with write access) and paste
//! into the tray's Settings; it is kept in a file only you can read, and
//! handed to curl on its standard input, never on the command line where
//! other users could see it.
//!
//! The tray changes only channels whose name starts with "fan" and that
//! CoolerControl lets you set by hand ("fixed_enabled"); pumps and anything
//! else are left alone. Per channel:
//!
//! - a level: PUT /devices/{uid}/settings/{channel}/manual {"speed_fixed": 70}
//! - automatic: PUT /devices/{uid}/settings/{channel}/reset
//! - putting back a profile: PUT .../profile {"profile_uid": "..."}
//!
//! CoolerControl's own Modes (and switching them with the power profile)
//! can change these too; the tray then sees that you changed the fans.

use serde_json::{Value, json};
use std::fs;
use std::path::Path;
use std::sync::Arc;

use crate::fans::commands::Commands;
use crate::fans::{AppKind, FanApp, Reading, Setting};

/// Where CoolerControl answers by default.
pub const URL: &str = "http://localhost:11987";

/// Reads the access token from its file; `None` if there is none.
pub fn read_token(path: &Path) -> Option<String> {
    let token = fs::read_to_string(path).ok()?.trim().to_string();
    (!token.is_empty()).then_some(token)
}

/// Saves the access token in a file only you can read: a new file first,
/// renamed over the old one only once it is written, so a full disk never
/// leaves you without a token.
pub fn save_token(path: &Path, token: &str) -> std::io::Result<()> {
    use std::os::unix::fs::OpenOptionsExt;
    if let Some(dir) = path.parent() {
        fs::create_dir_all(dir)?;
    }
    let temporary = path.with_extension("new");
    let _ = fs::remove_file(&temporary);
    let written = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&temporary)
        .and_then(|mut file| {
            std::io::Write::write_all(&mut file, format!("{}\n", token.trim()).as_bytes())?;
            file.sync_all()
        });
    if let Err(error) = written {
        let _ = fs::remove_file(&temporary);
        return Err(error);
    }
    fs::rename(&temporary, path)
}

/// One fan channel: which device, which channel.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Channel {
    device: String,
    name: String,
    /// "Laptop fan1", for messages.
    label: String,
}

pub struct CoolerControl {
    url: String,
    token: String,
    commands: Arc<dyn Commands>,
    channels: Vec<Channel>,
}

impl CoolerControl {
    pub fn new(url: String, token: String, commands: Arc<dyn Commands>) -> CoolerControl {
        CoolerControl {
            url,
            token,
            commands,
            channels: Vec::new(),
        }
    }

    /// One API call through curl. `body` is JSON for PUT. Returns the
    /// answer's JSON (Null when it had none).
    fn call(&self, method: &str, path: &str, body: Option<&Value>) -> Result<Value, String> {
        let mut config = format!(
            "url = \"{}\"\nheader = \"Authorization: Bearer {}\"\nrequest = \"{method}\"\n",
            quote(&format!("{}{path}", self.url)),
            quote(&self.token)
        );
        if let Some(body) = body {
            config.push_str("header = \"Content-Type: application/json\"\n");
            config.push_str(&format!("data = \"{}\"\n", quote(&body.to_string())));
        }
        let args: Vec<String> = [
            "--silent",
            "--show-error",
            "--max-time",
            "10",
            // Never through a proxy: the token must only reach CoolerControl.
            "--noproxy",
            "*",
            "--config",
            "-",
            "--write-out",
            "\n%{http_code}",
        ]
        .iter()
        .map(|arg| (*arg).to_string())
        .collect();
        let output = self.commands.run("curl", &args, Some(&config))?;
        if !output.success {
            let problem = output.problem();
            return Err(
                if problem.contains("Failed to connect") || problem.contains("Couldn't connect") {
                    "CoolerControl's daemon is not running (start it with: sudo systemctl start coolercontrold)".to_string()
                } else {
                    format!("could not reach CoolerControl: {problem}")
                },
            );
        }
        let (text, code) = output
            .stdout
            .rsplit_once('\n')
            .unwrap_or(("", output.stdout.as_str()));
        match code.trim() {
            "200" | "204" => {}
            "401" | "403" => {
                return Err(
                    "CoolerControl did not accept the access token (make one with write access)"
                        .to_string(),
                );
            }
            other => return Err(format!("CoolerControl answered with error {other}")),
        }
        if text.trim().is_empty() {
            Ok(Value::Null)
        } else {
            serde_json::from_str(text)
                .map_err(|_| "CoolerControl sent something unreadable".to_string())
        }
    }

    /// Finds the fan channels that can be set by hand.
    fn find_channels(&mut self) -> Result<(), String> {
        let devices = self.call("GET", "/devices", None)?;
        let mut channels = Vec::new();
        for device in devices["devices"].as_array().into_iter().flatten() {
            let (Some(uid), Some(device_name)) = (device["uid"].as_str(), device["name"].as_str())
            else {
                continue;
            };
            let Some(map) = device["info"]["channels"].as_object() else {
                continue;
            };
            let mut names: Vec<&String> = map.keys().collect();
            names.sort();
            for name in names {
                let fixed = map[name]["speed_options"]["fixed_enabled"].as_bool() == Some(true);
                if fixed && name.to_lowercase().starts_with("fan") {
                    channels.push(Channel {
                        device: uid.to_string(),
                        name: name.clone(),
                        label: format!("{device_name} {name}"),
                    });
                }
            }
        }
        if channels.is_empty() {
            return Err("CoolerControl has no fans that can be set by hand".to_string());
        }
        self.channels = channels;
        Ok(())
    }

    /// The path of one channel's settings.
    fn channel_path(channel: &Channel, what: &str) -> String {
        format!(
            "/devices/{}/settings/{}/{what}",
            encode(&channel.device),
            encode(&channel.name)
        )
    }

    /// Sets one channel from a saved state: "fixed 60", "profile <uid>" or
    /// "auto".
    fn put_channel(&self, channel: &Channel, state: &str) -> Result<(), String> {
        if let Some(level) = state.strip_prefix("fixed ") {
            let level: u8 = level.parse().unwrap_or(100);
            self.call(
                "PUT",
                &Self::channel_path(channel, "manual"),
                Some(&json!({"speed_fixed": level})),
            )?;
        } else if let Some(profile) = state.strip_prefix("profile ") {
            self.call(
                "PUT",
                &Self::channel_path(channel, "profile"),
                Some(&json!({"profile_uid": profile})),
            )?;
        } else {
            self.call("PUT", &Self::channel_path(channel, "reset"), None)?;
        }
        Ok(())
    }
}

/// Escapes text for a double-quoted value in curl's config format.
fn quote(text: &str) -> String {
    text.replace('\\', "\\\\").replace('"', "\\\"")
}

/// Percent-encodes a part of a URL path.
fn encode(text: &str) -> String {
    text.bytes()
        .map(|byte| {
            if byte.is_ascii_alphanumeric() || b"-_.~".contains(&byte) {
                (byte as char).to_string()
            } else {
                format!("%{byte:02X}")
            }
        })
        .collect()
}

impl FanApp for CoolerControl {
    fn kind(&self) -> AppKind {
        AppKind::CoolerControl
    }

    fn read(&mut self) -> Result<Reading, String> {
        self.find_channels()?;
        // Each channel's state: "fixed 60", "profile <uid>" or "auto".
        let mut states = Vec::new();
        for channel in &self.channels {
            let settings = self.call(
                "GET",
                &format!("/devices/{}/settings", encode(&channel.device)),
                None,
            )?;
            let setting = settings["settings"]
                .as_array()
                .into_iter()
                .flatten()
                .find(|setting| setting["channel_name"].as_str() == Some(channel.name.as_str()));
            let state = match setting {
                Some(setting) if setting["speed_fixed"].is_u64() => {
                    format!(
                        "fixed {}",
                        setting["speed_fixed"].as_u64().unwrap_or(0).min(100)
                    )
                }
                Some(setting) if setting["profile_uid"].is_string() => {
                    format!("profile {}", setting["profile_uid"].as_str().unwrap_or(""))
                }
                _ => "auto".to_string(),
            };
            states.push(state);
        }
        let levels: Option<Vec<u8>> = states
            .iter()
            .map(|state| {
                state
                    .strip_prefix("fixed ")
                    .and_then(|level| level.parse().ok())
            })
            .collect();
        let setting = if states.iter().all(|state| state == "auto") {
            Setting::Auto
        } else {
            match levels {
                Some(levels) if levels.iter().all(|level| *level == 100) => Setting::Max,
                Some(levels) => Setting::Levels(levels),
                None => Setting::Saved(states.join("\n")),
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
        if self.channels.is_empty() {
            self.find_channels()?;
        }
        let states: Vec<String> = match setting {
            Setting::Auto => vec!["auto".to_string(); self.channels.len()],
            Setting::Max => vec!["fixed 100".to_string(); self.channels.len()],
            Setting::Levels(levels) => (0..self.channels.len())
                .map(|index| {
                    let level = levels.get(index).or(levels.last()).copied().unwrap_or(100);
                    if level == 0 {
                        "auto".to_string()
                    } else {
                        format!("fixed {}", level.min(100))
                    }
                })
                .collect(),
            Setting::Saved(saved) => saved.lines().map(str::to_string).collect(),
        };
        for (channel, state) in self.channels.iter().zip(&states) {
            self.put_channel(channel, state)?;
        }
        Ok(())
    }

    fn fan_names(&self) -> Vec<String> {
        self.channels
            .iter()
            .map(|channel| channel.label.clone())
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fans::commands::Output;
    use crate::fans::commands::fake::FakeCommands;
    use crate::fans::damx::tests::tempdir::TempDir;

    const DEVICES: &str = r#"{"devices": [
        {"uid": "abc123", "name": "Laptop", "system_name": "acer", "type": "Hwmon", "type_index": 1, "lc_info": null,
         "info": {"channels": {
            "fan1": {"label": null, "speed_options": {"min_duty": 0, "max_duty": 100, "fixed_enabled": true, "extension": null}, "lighting_modes": [], "lcd_modes": [], "lcd_info": null},
            "fan2": {"label": null, "speed_options": {"min_duty": 0, "max_duty": 100, "fixed_enabled": true, "extension": null}, "lighting_modes": [], "lcd_modes": [], "lcd_info": null},
            "pump": {"label": null, "speed_options": {"min_duty": 0, "max_duty": 100, "fixed_enabled": true, "extension": null}, "lighting_modes": [], "lcd_modes": [], "lcd_info": null},
            "fan3": {"label": null, "speed_options": {"min_duty": 0, "max_duty": 100, "fixed_enabled": false, "extension": null}, "lighting_modes": [], "lcd_modes": [], "lcd_info": null}
         }}}]}"#;

    fn ok(body: &str) -> Output {
        Output {
            success: true,
            stdout: format!("{body}\n200"),
            stderr: String::new(),
        }
    }

    fn fake(settings: &str) -> Arc<FakeCommands> {
        let fake = Arc::new(FakeCommands::default());
        fake.answers
            .lock()
            .unwrap()
            .push(("/devices\"".to_string(), Ok(ok(DEVICES))));
        fake.answers
            .lock()
            .unwrap()
            .push(("/devices/abc123/settings\"".to_string(), Ok(ok(settings))));
        fake.answers.lock().unwrap().push((
            "request = \"PUT\"".to_string(),
            Ok(Output {
                success: true,
                stdout: "\n204".to_string(),
                stderr: String::new(),
            }),
        ));
        fake
    }

    fn app(fake: &Arc<FakeCommands>) -> CoolerControl {
        CoolerControl::new(URL.to_string(), "s3cret".to_string(), fake.clone())
    }

    /// The curl configs sent so far (what went to curl's standard input).
    fn configs(fake: &FakeCommands) -> Vec<String> {
        fake.calls
            .lock()
            .unwrap()
            .iter()
            .filter_map(|call| call.input.clone())
            .collect()
    }

    #[test]
    fn finds_the_fans_but_not_the_pump_or_read_only_fans() {
        let fake = fake(r#"{"settings": []}"#);
        let mut app = app(&fake);
        assert_eq!(app.read().unwrap().setting, Some(Setting::Auto));
        assert_eq!(app.fan_names(), vec!["Laptop fan1", "Laptop fan2"]);
    }

    #[test]
    fn the_token_goes_to_curl_s_input_never_its_command_line() {
        let fake = fake(r#"{"settings": []}"#);
        app(&fake).read().unwrap();
        for call in fake.calls.lock().unwrap().iter() {
            assert!(!call.line().contains("s3cret"), "{}", call.line());
            // Never through a proxy.
            assert!(call.line().contains("--noproxy *"), "{}", call.line());
            assert!(
                call.input
                    .as_deref()
                    .unwrap()
                    .contains("Authorization: Bearer s3cret")
            );
        }
    }

    #[test]
    fn sets_a_fixed_speed_on_each_fan_channel() {
        let fake = fake(r#"{"settings": []}"#);
        let mut app = app(&fake);
        app.read().unwrap();
        app.set(&Setting::Levels(vec![60, 70]), None).unwrap();
        let puts: Vec<String> = configs(&fake)
            .into_iter()
            .filter(|config| config.contains("PUT"))
            .collect();
        assert_eq!(puts.len(), 2);
        assert!(puts[0].contains("/devices/abc123/settings/fan1/manual"));
        assert!(
            puts[0].contains(r#"data = "{\"speed_fixed\":60}""#),
            "{}",
            puts[0]
        );
        assert!(puts[1].contains("/settings/fan2/manual"));
        assert!(puts[1].contains(r#"{\"speed_fixed\":70}"#));
    }

    #[test]
    fn profiles_are_saved_and_put_back_and_automatic_resets() {
        let fake = fake(
            r#"{"settings": [{"channel_name": "fan1", "profile_uid": "p-silent"}, {"channel_name": "fan2", "speed_fixed": 40}]}"#,
        );
        let mut app = app(&fake);
        let saved = app.read().unwrap().setting.unwrap();
        assert_eq!(
            saved,
            Setting::Saved("profile p-silent\nfixed 40".to_string())
        );
        app.set(&saved, None).unwrap();
        app.set(&Setting::Auto, None).unwrap();
        let puts: Vec<String> = configs(&fake)
            .into_iter()
            .filter(|config| config.contains("PUT"))
            .collect();
        assert!(puts[0].contains("/fan1/profile") && puts[0].contains("p-silent"));
        assert!(puts[1].contains("/fan2/manual") && puts[1].contains("40"));
        assert!(puts[2].contains("/fan1/reset") && puts[3].contains("/fan2/reset"));
    }

    #[test]
    fn a_refused_token_and_a_stopped_daemon() {
        let fake = Arc::new(FakeCommands::default());
        fake.answers.lock().unwrap().push((
            "/devices".to_string(),
            Ok(Output {
                success: true,
                stdout: "{}\n401".to_string(),
                stderr: String::new(),
            }),
        ));
        assert!(
            app(&fake)
                .read()
                .unwrap_err()
                .contains("did not accept the access token")
        );
        let fake = Arc::new(FakeCommands::default());
        fake.fail(
            "curl",
            "curl: (7) Failed to connect to localhost port 11987",
        );
        assert!(
            app(&fake)
                .read()
                .unwrap_err()
                .starts_with("CoolerControl's daemon is not running")
        );
    }

    #[test]
    fn the_token_file_is_private() {
        use std::os::unix::fs::PermissionsExt;
        let dir = TempDir::new();
        let path = dir.path().join("coolercontrol-token");
        save_token(&path, "  abc  \n").unwrap();
        assert_eq!(read_token(&path).as_deref(), Some("abc"));
        let mode = fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
        // A new token replaces the old one, still private, with nothing
        // left over.
        save_token(&path, "def").unwrap();
        assert_eq!(read_token(&path).as_deref(), Some("def"));
        let mode = fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 1);
    }

    #[test]
    fn urls_and_config_values_are_escaped() {
        assert_eq!(encode("a b/c"), "a%20b%2Fc");
        assert_eq!(quote(r#"say "hi" \o/"#), r#"say \"hi\" \\o/"#);
    }
}
