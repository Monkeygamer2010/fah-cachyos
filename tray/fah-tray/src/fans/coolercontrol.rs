//! CoolerControl (gitlab.com/coolercontrol/coolercontrol), through its web
//! API on this computer. Built from its source code and API description
//! (openapi/openapi.json, 5.2.0) and tested against a stand-in: untested on
//! a real computer.
//!
//! Its daemon runs as root and answers on http://localhost:11987. Every call
//! needs a login: the tray uses an access token that you make once in
//! CoolerControl (Settings, Access Tokens, with write access) and paste
//! into the tray's settings window; it is kept in a file only you can read, and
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
use std::collections::BTreeMap;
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
    /// Where the token is kept: read again for every call, so a token you
    /// replace in the settings window is used at once.
    token_file: Option<std::path::PathBuf>,
    /// Where the kernel lists listening sockets (/proc/net): the token is
    /// sent only to a port that root's service listens on. `None` in tests.
    net_dir: Option<std::path::PathBuf>,
    commands: Arc<dyn Commands>,
    channels: Vec<Channel>,
}

impl CoolerControl {
    pub fn new(url: String, token: String, commands: Arc<dyn Commands>) -> CoolerControl {
        CoolerControl {
            url,
            token,
            token_file: None,
            net_dir: None,
            commands,
            channels: Vec::new(),
        }
    }

    /// Before each call, checks in `net_dir` (/proc/net) that the port is
    /// held by root, as CoolerControl's service is: while it is stopped,
    /// another account on this computer could listen there and receive
    /// the token.
    pub fn with_listener_check(mut self, net_dir: std::path::PathBuf) -> CoolerControl {
        self.net_dir = Some(net_dir);
        self
    }

    /// Reads the token from `path` for every call (falling back to the
    /// one given to `new` while the file has none).
    pub fn with_token_file(mut self, path: std::path::PathBuf) -> CoolerControl {
        self.token_file = Some(path);
        self
    }

    /// One API call through curl. `body` is JSON for PUT. Returns the
    /// answer's JSON (Null when it had none).
    fn call(&self, method: &str, path: &str, body: Option<&Value>) -> Result<Value, String> {
        if let (Some(net_dir), Some(port)) = (&self.net_dir, port_of(&self.url)) {
            match listener_owner(net_dir, port) {
                Some(0) => {}
                None => {
                    return Err(
                        "CoolerControl's daemon is not running (start it with: sudo \
                                systemctl start coolercontrold)"
                            .to_string(),
                    );
                }
                Some(_) => {
                    return Err(format!(
                        "port {port} is held by another program than CoolerControl's service, \
                         so the access token was not sent"
                    ));
                }
            }
        }
        let token = self
            .token_file
            .as_deref()
            .and_then(read_token)
            .unwrap_or_else(|| self.token.clone());
        let mut config = format!(
            "url = \"{}\"\nheader = \"Authorization: Bearer {}\"\nrequest = \"{method}\"\n",
            quote(&format!("{}{path}", self.url)),
            quote(&token)
        );
        if let Some(body) = body {
            config.push_str("header = \"Content-Type: application/json\"\n");
            config.push_str(&format!("data = \"{}\"\n", quote(&body.to_string())));
        }
        let args: Vec<String> = [
            // First: no ~/.curlrc (it could send the answer to a file).
            "--disable",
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
        // The same order every time, whatever order CoolerControl lists
        // its devices in: levels are given in this order.
        channels.sort_by(|a, b| (&a.device, &a.name).cmp(&(&b.device, &b.name)));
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

    /// Puts back a saved state: each line "<device>\t<channel>\t<state>",
    /// matched by device and channel, never by position. A channel that is
    /// gone is an error (after the others were put back), so the put-back
    /// is not taken as done.
    fn put_back_saved(&mut self, saved: &str) -> Result<(), String> {
        let mut missing = Vec::new();
        for line in saved.lines() {
            let mut parts = line.splitn(3, '\t');
            let (Some(device), Some(name), Some(state)) =
                (parts.next(), parts.next(), parts.next())
            else {
                continue;
            };
            match self
                .channels
                .iter()
                .find(|channel| channel.device == device && channel.name == name)
            {
                Some(channel) => self.put_channel(channel, state)?,
                None => missing.push(name.to_string()),
            }
        }
        if missing.is_empty() {
            Ok(())
        } else {
            Err(format!(
                "CoolerControl no longer has the fan channel {}",
                missing.join(", ")
            ))
        }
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

/// The port of a local address such as "http://localhost:11987"; `None`
/// for any other host (then nothing is checked).
fn port_of(url: &str) -> Option<u16> {
    let rest = url.strip_prefix("http://")?;
    let host_port = rest.split('/').next()?;
    let (host, port) = host_port.rsplit_once(':')?;
    matches!(host, "localhost" | "127.0.0.1" | "[::1]")
        .then(|| port.parse().ok())
        .flatten()
}

/// The user ID that owns the socket listening on `port` (on any address),
/// from the kernel's tcp and tcp6 tables in `net_dir`; `None` if nothing
/// listens there.
fn listener_owner(net_dir: &Path, port: u16) -> Option<u32> {
    let wanted = format!("{port:04X}");
    ["tcp", "tcp6"]
        .iter()
        .filter_map(|file| fs::read_to_string(net_dir.join(file)).ok())
        .flat_map(|table| {
            table
                .lines()
                .skip(1)
                .filter_map(|line| {
                    let fields: Vec<&str> = line.split_whitespace().collect();
                    let local_port = fields.get(1)?.rsplit_once(':')?.1;
                    // "0A" is LISTEN.
                    (local_port == wanted && *fields.get(3)? == "0A")
                        .then(|| fields.get(7)?.parse().ok())
                        .flatten()
                })
                .collect::<Vec<u32>>()
        })
        // Any listener that is not root's counts.
        .max()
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
        // Every channel saved with its device and channel, automatic ones
        // too (and a fixed 0, which is not automatic), so each state goes
        // back to its own fan, and only to the fans it was read from, even
        // when channels come and go; never levels by position.
        let setting = Setting::Saved(
            self.channels
                .iter()
                .zip(&states)
                .map(|(channel, state)| format!("{}\t{}\t{state}", channel.device, channel.name))
                .collect::<Vec<_>>()
                .join("\n"),
        );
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
            Setting::Saved(saved) => return self.put_back_saved(saved),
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

    /// Compared channel by channel, on the channels both have: a channel
    /// that came or went is not a change of the others, and what the tray
    /// asked for (Max, levels) is the same as a reading that shows it.
    /// Back only when every channel the put-back names is there and shows
    /// its state: a channel that is gone is not done.
    fn back(&self, shows: &Setting, to: &Setting) -> bool {
        let (shows, to) = (self.states_of(shows), self.states_of(to));
        !to.is_empty() && to.iter().all(|(key, state)| shows.get(key) == Some(state))
    }

    fn same(&self, a: &Setting, b: &Setting) -> bool {
        let (a, b) = (self.states_of(a), self.states_of(b));
        let common: Vec<&(String, String)> = a.keys().filter(|key| b.contains_key(*key)).collect();
        !common.is_empty() && common.iter().all(|key| a[*key] == b[*key])
    }

    /// Levels go to every channel found now: only while the hold covers
    /// them all (one that came since has nothing saved to go back).
    fn covers(&self, held: &Setting) -> bool {
        let Setting::Saved(_) = held else {
            return true;
        };
        let held = self.states_of(held);
        self.channels
            .iter()
            .all(|channel| held.contains_key(&(channel.device.clone(), channel.name.clone())))
    }

    /// Automatic for the channels the tray held, by name: not one that came
    /// since, and not done while one of them is gone.
    fn auto_for(&self, held: &Setting) -> Setting {
        let Setting::Saved(_) = held else {
            return Setting::Auto;
        };
        let lines: Vec<String> = self
            .states_of(held)
            .into_keys()
            .map(|(device, channel)| format!("{device}\t{channel}\tauto"))
            .collect();
        if lines.is_empty() {
            Setting::Auto
        } else {
            Setting::Saved(lines.join("\n"))
        }
    }
}

impl CoolerControl {
    /// Each channel's state ("fixed 60", "profile <uid>", "auto") by device
    /// and channel: from a reading, or from what the tray asks for (levels
    /// go to the channels in their order, as `set` does).
    fn states_of(&self, setting: &Setting) -> BTreeMap<(String, String), String> {
        let key = |channel: &Channel| (channel.device.clone(), channel.name.clone());
        match setting {
            Setting::Saved(text) => text
                .lines()
                .filter_map(|line| {
                    let mut parts = line.splitn(3, '\t');
                    let (device, name, state) = (parts.next()?, parts.next()?, parts.next()?);
                    Some(((device.to_string(), name.to_string()), state.to_string()))
                })
                .collect(),
            Setting::Auto => self
                .channels
                .iter()
                .map(|channel| (key(channel), "auto".to_string()))
                .collect(),
            Setting::Max => self
                .channels
                .iter()
                .map(|channel| (key(channel), "fixed 100".to_string()))
                .collect(),
            Setting::Levels(levels) => self
                .channels
                .iter()
                .enumerate()
                .map(|(index, channel)| {
                    let level = levels.get(index).or(levels.last()).copied().unwrap_or(100);
                    let state = if level == 0 {
                        "auto".to_string()
                    } else {
                        format!("fixed {}", level.min(100))
                    };
                    (key(channel), state)
                })
                .collect(),
        }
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
        let reading = app.read().unwrap().setting.unwrap();
        // Automatic, saved per channel (so a put-back touches only these).
        assert_eq!(
            reading,
            Setting::Saved("abc123\tfan1\tauto\nabc123\tfan2\tauto".to_string())
        );
        assert!(app.same(&reading, &Setting::Auto));
        assert_eq!(app.fan_names(), vec!["Laptop fan1", "Laptop fan2"]);
    }

    #[test]
    fn readings_compare_channel_by_channel() {
        let fake = fake(r#"{"settings": []}"#);
        let mut app = app(&fake);
        app.read().unwrap();
        let both_max =
            Setting::Saved("abc123\tfan1\tfixed 100\nabc123\tfan2\tfixed 100".to_string());
        // What the tray asked for is the same as a reading that shows it.
        assert!(app.same(&both_max, &Setting::Max));
        assert!(app.same(
            &Setting::Levels(vec![60, 70]),
            &Setting::Saved("abc123\tfan1\tfixed 60\nabc123\tfan2\tfixed 70".to_string())
        ));
        // fan2 is gone: fan1 still shows the tray's Max, not your change.
        let fan1_max = Setting::Saved("abc123\tfan1\tfixed 100".to_string());
        assert!(app.same(&fan1_max, &both_max));
        // You changed fan1: a change.
        let fan1_yours = Setting::Saved("abc123\tfan1\tfixed 40".to_string());
        assert!(!app.same(&fan1_yours, &both_max));
        // Nothing in common: not the same.
        let other = Setting::Saved("xyz\tfan7\tfixed 100".to_string());
        assert!(!app.same(&other, &both_max));
        // A put-back is done only when every channel it names is back.
        let saved = Setting::Saved("abc123\tfan1\tfixed 40\nabc123\tfan2\tfixed 30".to_string());
        let fan1_back = Setting::Saved("abc123\tfan1\tfixed 40".to_string());
        assert!(app.same(&fan1_back, &saved));
        assert!(!app.back(&fan1_back, &saved));
        assert!(app.back(&saved, &saved));
    }

    #[test]
    fn the_token_goes_to_curl_s_input_never_its_command_line() {
        let fake = fake(r#"{"settings": []}"#);
        app(&fake).read().unwrap();
        for call in fake.calls.lock().unwrap().iter() {
            assert!(!call.line().contains("s3cret"), "{}", call.line());
            // Never through a proxy, and no ~/.curlrc.
            assert!(call.line().contains("--noproxy *"), "{}", call.line());
            assert_eq!(call.args[0], "--disable");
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
            Setting::Saved("abc123\tfan1\tprofile p-silent\nabc123\tfan2\tfixed 40".to_string())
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
    fn saved_states_go_back_to_the_same_channel_and_a_fixed_0_stays_fixed() {
        let fake = fake(
            r#"{"settings": [{"channel_name": "fan1", "speed_fixed": 0}, {"channel_name": "fan2", "speed_fixed": 40}]}"#,
        );
        let mut app = app(&fake);
        // Fixed 0% is not automatic: kept exactly.
        let saved = app.read().unwrap().setting.unwrap();
        assert_eq!(
            saved,
            Setting::Saved("abc123\tfan1\tfixed 0\nabc123\tfan2\tfixed 40".to_string())
        );
        // In another order (devices listed differently), each line still
        // goes to its own channel.
        let reversed = Setting::Saved("abc123\tfan2\tfixed 40\nabc123\tfan1\tfixed 0".to_string());
        app.set(&reversed, None).unwrap();
        let puts: Vec<String> = configs(&fake)
            .into_iter()
            .filter(|config| config.contains("PUT"))
            .collect();
        assert!(puts[0].contains("/fan2/manual") && puts[0].contains(r#"{\"speed_fixed\":40}"#));
        assert!(puts[1].contains("/fan1/manual") && puts[1].contains(r#"{\"speed_fixed\":0}"#));
        // A channel that is gone: not done.
        let gone = Setting::Saved("abc123\tfan9\tfixed 40".to_string());
        assert!(app.set(&gone, None).unwrap_err().contains("fan9"));
    }

    #[test]
    fn fixed_speeds_go_back_to_their_own_channel_when_another_is_gone() {
        let fake = fake(
            r#"{"settings": [{"channel_name": "fan1", "speed_fixed": 100}, {"channel_name": "fan2", "speed_fixed": 40}]}"#,
        );
        let mut app = app(&fake);
        let saved = app.read().unwrap().setting.unwrap();
        assert_eq!(
            saved,
            Setting::Saved("abc123\tfan1\tfixed 100\nabc123\tfan2\tfixed 40".to_string())
        );
        // fan1 is gone: fan2 gets its own 40, and the put-back is not done.
        app.channels.retain(|channel| channel.name != "fan1");
        let problem = app.set(&saved, None).unwrap_err();
        assert!(problem.contains("fan1"), "{problem}");
        let puts: Vec<String> = configs(&fake)
            .into_iter()
            .filter(|config| config.contains("PUT"))
            .collect();
        assert_eq!(puts.len(), 1);
        assert!(puts[0].contains("/fan2/manual") && puts[0].contains(r#"{\"speed_fixed\":40}"#));
    }

    #[test]
    fn levels_go_only_to_channels_the_tray_holds_and_automatic_names_them() {
        let fake = fake(
            r#"{"settings": [{"channel_name": "fan1", "speed_fixed": 100}, {"channel_name": "fan2", "speed_fixed": 40}]}"#,
        );
        let mut app = app(&fake);
        app.read().unwrap();
        // The tray held fan1 only; fan2 came since.
        let held = Setting::Saved("abc123\tfan1\tfixed 100".to_string());
        assert!(!app.covers(&held));
        app.channels.retain(|channel| channel.name != "fan2");
        assert!(app.covers(&held));
        assert_eq!(
            app.auto_for(&held),
            Setting::Saved("abc123\tfan1\tauto".to_string())
        );
        assert_eq!(app.auto_for(&Setting::Max), Setting::Auto);
    }

    #[test]
    fn a_replaced_token_is_used_at_once() {
        let dir = TempDir::new();
        let path = dir.path().join("coolercontrol-token");
        save_token(&path, "old-token").unwrap();
        let fake = fake(r#"{"settings": []}"#);
        let mut app = CoolerControl::new(URL.to_string(), "old-token".to_string(), fake.clone())
            .with_token_file(path.clone());
        app.read().unwrap();
        save_token(&path, "new-token").unwrap();
        app.read().unwrap();
        let last = configs(&fake).pop().unwrap();
        assert!(last.contains("Bearer new-token"), "{last}");
    }

    /// A /proc/net with `listeners` (port, uid) in tcp6.
    fn net(dir: &Path, listeners: &[(u16, u32)]) {
        let header = "  sl  local_address                         remote_address                        st tx_queue rx_queue tr tm->when retrnsmt   uid  timeout inode\n";
        let mut tcp6 = header.to_string();
        for (index, (port, uid)) in listeners.iter().enumerate() {
            tcp6.push_str(&format!(
                "   {index}: 00000000000000000000000000000000:{port:04X} 00000000000000000000000000000000:0000 0A 00000000:00000000 00:00000000 00000000  {uid}        0 1234 1 0000000000000000 100 0 0 10 0\n"
            ));
        }
        // An established connection from port 11987 is not a listener.
        let tcp = format!(
            "{header}   0: 0100007F:2EB3 0100007F:9C40 01 00000000:00000000 00:00000000 00000000  1000        0 99 1 0000000000000000 20 4 30 10 -1\n"
        );
        fs::write(dir.join("tcp"), tcp).unwrap();
        fs::write(dir.join("tcp6"), tcp6).unwrap();
    }

    #[test]
    fn the_token_goes_only_to_a_port_root_listens_on() {
        assert_eq!(port_of("http://localhost:11987"), Some(11987));
        assert_eq!(port_of("http://example.com:11987"), None);
        let dir = TempDir::new();
        let checked = |answers: &Arc<FakeCommands>| {
            CoolerControl::new(URL.to_string(), "s3cret".to_string(), answers.clone())
                .with_listener_check(dir.path().to_path_buf())
        };
        // CoolerControl's service (root) listens: fine.
        net(dir.path(), &[(22, 0), (11987, 0)]);
        let answers = fake(r#"{"settings": []}"#);
        checked(&answers).read().unwrap();
        // Nothing listens: not running, and curl is not even started.
        net(dir.path(), &[(22, 0)]);
        let answers = fake(r#"{"settings": []}"#);
        let problem = checked(&answers).read().unwrap_err();
        assert!(
            problem.starts_with("CoolerControl's daemon is not running"),
            "{problem}"
        );
        assert!(answers.calls.lock().unwrap().is_empty());
        // Another account listens there: the token is not sent.
        net(dir.path(), &[(11987, 1001)]);
        let answers = fake(r#"{"settings": []}"#);
        let problem = checked(&answers).read().unwrap_err();
        assert!(problem.contains("not sent"), "{problem}");
        assert!(answers.calls.lock().unwrap().is_empty());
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
