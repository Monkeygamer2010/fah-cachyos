//! DAMX (Div Acer Manager Max), github.com/PXDiv/Div-Acer-Manager-Max, with
//! its Div-Linuwu-Sense driver. Checked against DAMX 1.0.2-h1 and its main
//! branch (both: daemon version 0.5.2).
//!
//! DAMX's daemon runs as root and listens on /var/run/DAMX.sock, which it
//! makes writable for everyone (chmod 0666), so no password is needed. Its
//! own window talks to it the same way. Each request is one JSON message:
//!
//! ```text
//! {"command": "set_fan_speed", "params": {"cpu": 70, "gpu": 70}}
//! {"command": "get_all_settings", "params": {}}
//! ```
//!
//! and each reply one JSON message with "success", "data" and "error". There
//! is nothing between messages to tell them apart: the daemon reads a
//! request with a single recv(4096). So the tray sends one request per
//! connection, waits for the whole reply (reading until it is complete
//! JSON), and never sends two at once.
//!
//! Fan levels (the driver's acer_set_fan_speed): 0,0 is the firmware's
//! automatic mode; 100,100 is its separate Max mode (which can spin faster
//! than 100% in custom mode); 0 for one fan puts just that fan on
//! automatic; 1 to 100 are custom levels in 1% steps. The daemon checks
//! `0 <= cpu <= 100`, so numbers must be sent as numbers.
//!
//! What it reports as fan_speed is the last value written through the
//! driver, kept in memory (0,0 after the driver loads), not a measurement:
//! it cannot show that the firmware reset the fans, e.g. after suspend. The
//! real speed comes from the driver's hwmon sensors (rpm.rs).
//!
//! In the Quiet and Low-power profiles the driver sets automatic, and
//! DAMX's window hides Max and manual fan control in Quiet. The tray does
//! the same: it does not turn the fans up in those profiles.

use serde_json::{Value, json};
use std::io::{ErrorKind, Read, Write};
use std::os::unix::fs::MetadataExt;
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::time::{Duration, Instant};

use crate::fans::{AppKind, FanApp, Reading, Setting};

/// Where the daemon listens.
pub const SOCKET: &str = "/var/run/DAMX.sock";

/// How long to wait for the daemon to answer.
const TIME_LIMIT: Duration = Duration::from_secs(5);

/// Replies larger than this are not DAMX's (get_all_settings is a few
/// hundred bytes).
const LONGEST_REPLY: usize = 1024 * 1024;

/// The profiles in which the fans are left alone.
const QUIET_PROFILES: [&str; 2] = ["quiet", "low-power"];

/// DAMX's daemon, reached through its socket.
pub struct Damx {
    socket: PathBuf,
}

impl Damx {
    pub fn new(socket: PathBuf) -> Damx {
        Damx { socket }
    }

    /// Sends one request and returns the reply's "data" if it says
    /// "success": true, or what went wrong in plain words.
    fn request(&self, command: &str, params: Value) -> Result<Value, String> {
        let mut stream = UnixStream::connect(&self.socket).map_err(|error| match error.kind() {
            ErrorKind::NotFound | ErrorKind::ConnectionRefused => {
                "DAMX's daemon is not running (start it with: sudo systemctl start damx-daemon)"
                    .to_string()
            }
            ErrorKind::PermissionDenied => "DAMX's socket does not let this user in".to_string(),
            _ => format!("could not reach DAMX's daemon: {error}"),
        })?;
        stream
            .set_read_timeout(Some(TIME_LIMIT))
            .and_then(|()| stream.set_write_timeout(Some(TIME_LIMIT)))
            .map_err(|error| format!("could not talk to DAMX's daemon: {error}"))?;
        let request = json!({ "command": command, "params": params });
        stream
            .write_all(request.to_string().as_bytes())
            .map_err(|error| format!("could not talk to DAMX's daemon: {error}"))?;
        let reply = read_reply(&mut stream)?;
        if reply.get("success").and_then(Value::as_bool) == Some(true) {
            Ok(reply.get("data").cloned().unwrap_or(Value::Null))
        } else {
            let error = reply
                .get("error")
                .and_then(Value::as_str)
                .unwrap_or("it gave no reason");
            Err(plain_error(command, error))
        }
    }

    /// What the socket file is now: it is made anew each time the daemon
    /// starts, so a change means the daemon restarted.
    fn instance(&self) -> Option<String> {
        let meta = std::fs::metadata(&self.socket).ok()?;
        Some(format!("{}:{}", meta.ino(), meta.ctime()))
    }
}

/// Reads one reply: until what came in so far is complete JSON. The daemon
/// may send it in more than one piece; all of it must come within
/// TIME_LIMIT (not each piece).
fn read_reply(stream: &mut UnixStream) -> Result<Value, String> {
    read_reply_within(stream, TIME_LIMIT)
}

/// What a reply is read from: DAMX's socket, or a stand-in in the tests.
trait ReplySource: Read {
    /// How long the next read may wait at most.
    fn set_time_limit(&mut self, limit: Duration) -> std::io::Result<()>;
}

impl ReplySource for UnixStream {
    fn set_time_limit(&mut self, limit: Duration) -> std::io::Result<()> {
        self.set_read_timeout(Some(limit))
    }
}

fn read_reply_within(stream: &mut impl ReplySource, limit: Duration) -> Result<Value, String> {
    let deadline = Instant::now() + limit;
    let mut bytes = Vec::new();
    let mut buffer = [0u8; 4096];
    loop {
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() || stream.set_time_limit(left).is_err() {
            return Err("DAMX's daemon did not answer in time".to_string());
        }
        let count = match stream.read(&mut buffer) {
            Ok(count) => count,
            Err(error) if matches!(error.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => {
                return Err("DAMX's daemon did not answer in time".to_string());
            }
            // A read with a time limit is not restarted after the process
            // was stopped and continued (while the laptop suspends, say;
            // see "man 7 signal"): it fails with "Interrupted system call".
            // Nothing is lost: read again, within the same time limit.
            Err(error) if error.kind() == ErrorKind::Interrupted => continue,
            Err(error) => return Err(format!("lost DAMX's daemon: {error}")),
        };
        if count == 0 {
            return Err("DAMX's daemon closed the connection without a full answer".to_string());
        }
        bytes.extend_from_slice(&buffer[..count]);
        match serde_json::from_slice::<Value>(&bytes) {
            Ok(value) => return Ok(value),
            // Not all of it yet: keep reading.
            Err(error) if error.is_eof() && bytes.len() < LONGEST_REPLY => continue,
            Err(_) => return Err("DAMX's daemon sent something unreadable".to_string()),
        }
    }
}

/// DAMX's own error messages, said plainly.
fn plain_error(command: &str, error: &str) -> String {
    if error.contains("not supported on this device") {
        return "DAMX says fan control is not supported on this laptop".to_string();
    }
    if error.contains("Unknown command") {
        return format!("this DAMX does not know \"{command}\" (too old?)");
    }
    format!("DAMX could not do it: {error}")
}

/// A fan_speed value, which DAMX reports as text ("70") but which could
/// also come as a number.
fn level(value: Option<&Value>) -> Option<u8> {
    let number = match value? {
        Value::String(text) => text.trim().parse::<u64>().ok()?,
        Value::Number(number) => number.as_u64()?,
        _ => return None,
    };
    u8::try_from(number).ok().filter(|level| *level <= 100)
}

/// The setting for a CPU and GPU level as the driver understands them.
pub fn setting_of(cpu: u8, gpu: u8) -> Setting {
    match (cpu, gpu) {
        (0, 0) => Setting::Auto,
        (100, 100) => Setting::Max,
        (cpu, gpu) => Setting::Levels(vec![cpu, gpu]),
    }
}

/// The highest custom level: 100 for both fans is DAMX's Max mode, a mode
/// of its own (often faster than any level), so levels stop at 99.
pub const TOP_LEVEL: u8 = 99;

/// The two numbers to send for a setting. `None` for a setting DAMX cannot
/// take (a saved state of another app). Max mode only ever comes from
/// `Setting::Max`: levels that would both be 100 become 99. One fan at 100
/// is a level like any other (a saved [100, 40] goes back as it was); the
/// tray's own targets stop at TOP_LEVEL anyway (worker.rs, rpm.rs).
pub fn levels_of(setting: &Setting) -> Option<(u8, u8)> {
    match setting {
        Setting::Auto => Some((0, 0)),
        Setting::Max => Some((100, 100)),
        Setting::Levels(levels) => {
            let cpu = (*levels.first()?).min(100);
            let gpu = (*levels.get(1).unwrap_or(&cpu)).min(100);
            if cpu == 100 && gpu == 100 {
                Some((TOP_LEVEL, TOP_LEVEL))
            } else {
                Some((cpu, gpu))
            }
        }
        Setting::Saved(_) => None,
    }
}

impl FanApp for Damx {
    fn kind(&self) -> AppKind {
        AppKind::Damx
    }

    fn read(&mut self) -> Result<Reading, String> {
        let data = self.request("get_all_settings", json!({}))?;
        let features: Vec<&str> = data
            .get("available_features")
            .and_then(Value::as_array)
            .map(|list| list.iter().filter_map(Value::as_str).collect())
            .unwrap_or_default();
        if !features.contains(&"fan_speed") {
            return Err("DAMX says fan control is not supported on this laptop".to_string());
        }
        let fans = data.get("fan_speed");
        let setting = match (
            level(fans.and_then(|fans| fans.get("cpu"))),
            level(fans.and_then(|fans| fans.get("gpu"))),
        ) {
            (Some(cpu), Some(gpu)) => Some(setting_of(cpu, gpu)),
            _ => None,
        };
        let profile = data
            .get("thermal_profile")
            .and_then(|profile| profile.get("current"))
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let hold_off = QUIET_PROFILES.contains(&profile.as_str()).then(|| {
            format!(
                "DAMX is in its {} profile, which keeps the fans quiet",
                if profile == "quiet" {
                    "Quiet"
                } else {
                    "Low-power"
                }
            )
        });
        let version = data
            .get("version")
            .and_then(Value::as_str)
            .map(|version| format!("daemon {version}"));
        Ok(Reading {
            setting,
            hold_off,
            instance: self.instance(),
            version,
        })
    }

    fn set(&mut self, setting: &Setting, _rpm: Option<u32>) -> Result<(), String> {
        let (cpu, gpu) = levels_of(setting)
            .ok_or_else(|| "DAMX cannot take another app's settings".to_string())?;
        // Numbers, not text: the daemon compares them with 0 and 100.
        self.request("set_fan_speed", json!({ "cpu": cpu, "gpu": gpu }))
            .map(|_| ())
    }

    fn fan_names(&self) -> Vec<String> {
        vec!["CPU fan".to_string(), "GPU fan".to_string()]
    }

    fn top_level(&self) -> u8 {
        TOP_LEVEL
    }
}

#[cfg(test)]
pub mod tests {
    use super::*;
    use std::os::unix::net::UnixListener;
    use std::sync::{Arc, Mutex};
    use std::thread;

    /// A stand-in for DAMX's daemon on a socket in a temporary folder. It
    /// answers like the real one (one recv per request, no delimiter),
    /// sends each reply in two pieces a moment apart, and records the
    /// requests.
    pub struct FakeDaemon {
        pub socket: PathBuf,
        pub requests: Arc<Mutex<Vec<Value>>>,
        /// Its state: the last fan_speed written, the profile, and how the
        /// next set_fan_speed should end ("Invalid argument" for the bug
        /// fixed in DAMX's main branch).
        pub state: Arc<Mutex<DaemonState>>,
        _dir: tempdir::TempDir,
    }

    #[derive(Debug, Clone)]
    pub struct DaemonState {
        pub cpu: String,
        pub gpu: String,
        pub profile: String,
        pub fan_supported: bool,
        /// The next this many set_fan_speed requests fail.
        pub fail_sets: u32,
    }

    impl Default for DaemonState {
        fn default() -> DaemonState {
            DaemonState {
                cpu: "0".to_string(),
                gpu: "0".to_string(),
                profile: "balanced".to_string(),
                fan_supported: true,
                fail_sets: 0,
            }
        }
    }

    impl FakeDaemon {
        pub fn start() -> FakeDaemon {
            let dir = tempdir::TempDir::new();
            let socket = dir.path().join("DAMX.sock");
            let listener = UnixListener::bind(&socket).unwrap();
            let requests = Arc::new(Mutex::new(Vec::new()));
            let state = Arc::new(Mutex::new(DaemonState::default()));
            let (log, shared) = (requests.clone(), state.clone());
            thread::spawn(move || {
                for stream in listener.incoming() {
                    let Ok(mut stream) = stream else { break };
                    let (log, shared) = (log.clone(), shared.clone());
                    thread::spawn(move || serve(&mut stream, &log, &shared));
                }
            });
            FakeDaemon {
                socket,
                requests,
                state,
                _dir: dir,
            }
        }

        /// The commands received so far.
        pub fn commands(&self) -> Vec<String> {
            self.requests
                .lock()
                .unwrap()
                .iter()
                .map(|request| request["command"].as_str().unwrap_or("").to_string())
                .collect()
        }

        pub fn set_profile(&self, profile: &str) {
            self.state.lock().unwrap().profile = profile.to_string();
        }
    }

    /// Like the daemon's handle_client: one recv(4096) per request.
    fn serve(stream: &mut UnixStream, log: &Mutex<Vec<Value>>, shared: &Mutex<DaemonState>) {
        let mut buffer = [0u8; 4096];
        loop {
            let count = match stream.read(&mut buffer) {
                Ok(0) | Err(_) => return,
                Ok(count) => count,
            };
            let reply = match serde_json::from_slice::<Value>(&buffer[..count]) {
                Ok(request) => {
                    log.lock().unwrap().push(request.clone());
                    answer(&request, &mut shared.lock().unwrap())
                }
                Err(_) => json!({"success": false, "error": "Invalid JSON format"}),
            };
            // In two pieces, a moment apart, to test reading until complete.
            let text = reply.to_string();
            let (first, second) = text.split_at(text.len() / 2);
            if stream.write_all(first.as_bytes()).is_err() {
                return;
            }
            thread::sleep(Duration::from_millis(30));
            if stream.write_all(second.as_bytes()).is_err() {
                return;
            }
        }
    }

    /// Like the daemon's process_command, for the commands the tray uses.
    fn answer(request: &Value, state: &mut DaemonState) -> Value {
        let mut features = vec!["thermal_profile"];
        if state.fan_supported {
            features.push("fan_speed");
        }
        match request["command"].as_str() {
            Some("get_all_settings") => {
                let mut data = json!({
                    "laptop_type": "NITRO",
                    "available_features": features,
                    "version": "0.5.2",
                    "thermal_profile": {"current": state.profile, "available": ["quiet", "balanced", "balanced-performance"]},
                });
                if state.fan_supported {
                    data["fan_speed"] = json!({"cpu": state.cpu, "gpu": state.gpu});
                }
                json!({"success": true, "data": data})
            }
            Some("set_fan_speed") => {
                if !state.fan_supported {
                    return json!({"success": false, "error": "Fan speed control is not supported on this device"});
                }
                let params = &request["params"];
                // The daemon's own check: numbers from 0 to 100.
                let (Some(cpu), Some(gpu)) = (params["cpu"].as_u64(), params["gpu"].as_u64())
                else {
                    return json!({"success": false, "error": "'<=' not supported between instances of 'int' and 'str'"});
                };
                if cpu > 100 || gpu > 100 || state.fail_sets > 0 {
                    state.fail_sets = state.fail_sets.saturating_sub(1);
                    return json!({"success": false, "data": null, "error": "Failed to set fan speed"});
                }
                state.cpu = cpu.to_string();
                state.gpu = gpu.to_string();
                json!({"success": true, "data": {"cpu": cpu, "gpu": gpu}, "error": null})
            }
            _ => {
                json!({"success": false, "error": format!("Unknown command: {}", request["command"])})
            }
        }
    }

    /// A temporary folder, removed afterwards (std has none).
    pub mod tempdir {
        use std::path::{Path, PathBuf};
        use std::sync::atomic::{AtomicU32, Ordering};

        static NEXT: AtomicU32 = AtomicU32::new(0);

        pub struct TempDir(PathBuf);

        impl TempDir {
            pub fn new() -> TempDir {
                let path = std::env::temp_dir().join(format!(
                    "fah-tray-test-{}-{}",
                    std::process::id(),
                    NEXT.fetch_add(1, Ordering::Relaxed)
                ));
                std::fs::create_dir_all(&path).unwrap();
                TempDir(path)
            }

            pub fn path(&self) -> &Path {
                &self.0
            }
        }

        impl Drop for TempDir {
            fn drop(&mut self) {
                let _ = std::fs::remove_dir_all(&self.0);
            }
        }
    }

    #[test]
    fn reads_the_fans_the_profile_and_the_version() {
        let daemon = FakeDaemon::start();
        let mut damx = Damx::new(daemon.socket.clone());
        let reading = damx.read().unwrap();
        assert_eq!(reading.setting, Some(Setting::Auto));
        assert_eq!(reading.hold_off, None);
        assert_eq!(reading.version.as_deref(), Some("daemon 0.5.2"));
        assert!(reading.instance.is_some());
    }

    #[test]
    fn sets_levels_as_numbers_and_reads_them_back() {
        let daemon = FakeDaemon::start();
        let mut damx = Damx::new(daemon.socket.clone());
        damx.set(&Setting::Levels(vec![60, 70]), None).unwrap();
        let sent = daemon.requests.lock().unwrap().last().cloned().unwrap();
        assert_eq!(
            sent,
            json!({"command": "set_fan_speed", "params": {"cpu": 60, "gpu": 70}})
        );
        assert!(sent["params"]["cpu"].is_number());
        assert_eq!(
            damx.read().unwrap().setting,
            Some(Setting::Levels(vec![60, 70]))
        );
    }

    #[test]
    fn max_and_auto_are_the_driver_s_special_pairs() {
        let daemon = FakeDaemon::start();
        let mut damx = Damx::new(daemon.socket.clone());
        damx.set(&Setting::Max, None).unwrap();
        assert_eq!(damx.read().unwrap().setting, Some(Setting::Max));
        damx.set(&Setting::Auto, None).unwrap();
        assert_eq!(damx.read().unwrap().setting, Some(Setting::Auto));
        let params: Vec<Value> = daemon
            .requests
            .lock()
            .unwrap()
            .iter()
            .filter(|request| request["command"] == "set_fan_speed")
            .map(|request| request["params"].clone())
            .collect();
        assert_eq!(
            params,
            vec![json!({"cpu": 100, "gpu": 100}), json!({"cpu": 0, "gpu": 0})]
        );
    }

    #[test]
    fn one_fan_on_automatic_reads_as_levels_with_a_zero() {
        assert_eq!(setting_of(0, 40), Setting::Levels(vec![0, 40]));
        assert_eq!(levels_of(&Setting::Levels(vec![55])), Some((55, 55)));
        // Levels never become Max mode: only Setting::Max does.
        assert_eq!(levels_of(&Setting::Levels(vec![100, 100])), Some((99, 99)));
        assert_eq!(levels_of(&Setting::Levels(vec![100])), Some((99, 99)));
        // One fan at 100 is not Max mode: kept, so it goes back as it was.
        assert_eq!(levels_of(&Setting::Levels(vec![100, 40])), Some((100, 40)));
        assert_eq!(levels_of(&Setting::Max), Some((100, 100)));
        assert_eq!(levels_of(&Setting::Saved("x".to_string())), None);
    }

    #[test]
    fn quiet_and_low_power_hold_the_fans_off() {
        let daemon = FakeDaemon::start();
        let mut damx = Damx::new(daemon.socket.clone());
        daemon.set_profile("quiet");
        let hold_off = damx.read().unwrap().hold_off.unwrap();
        assert!(hold_off.contains("Quiet profile"), "{hold_off}");
        daemon.set_profile("low-power");
        assert!(damx.read().unwrap().hold_off.unwrap().contains("Low-power"));
        daemon.set_profile("balanced-performance");
        assert_eq!(damx.read().unwrap().hold_off, None);
    }

    #[test]
    fn a_failed_set_is_reported_in_plain_words() {
        let daemon = FakeDaemon::start();
        daemon.state.lock().unwrap().fail_sets = 1;
        let mut damx = Damx::new(daemon.socket.clone());
        let problem = damx.set(&Setting::Auto, None).unwrap_err();
        assert_eq!(problem, "DAMX could not do it: Failed to set fan speed");
        // The next one works.
        damx.set(&Setting::Auto, None).unwrap();
    }

    #[test]
    fn no_fan_control_on_this_laptop() {
        let daemon = FakeDaemon::start();
        daemon.state.lock().unwrap().fan_supported = false;
        let mut damx = Damx::new(daemon.socket.clone());
        assert_eq!(
            damx.read().unwrap_err(),
            "DAMX says fan control is not supported on this laptop"
        );
        assert_eq!(
            damx.set(&Setting::Max, None).unwrap_err(),
            "DAMX says fan control is not supported on this laptop"
        );
    }

    #[test]
    fn the_daemon_not_running_is_said_plainly() {
        let dir = tempdir::TempDir::new();
        let mut damx = Damx::new(dir.path().join("DAMX.sock"));
        let problem = damx.read().unwrap_err();
        assert!(
            problem.starts_with("DAMX's daemon is not running"),
            "{problem}"
        );
    }

    /// A stand-in for DAMX's socket: each read gives the next piece, or
    /// fails as given.
    struct Pieces(Vec<std::io::Result<&'static [u8]>>);

    impl Read for Pieces {
        fn read(&mut self, buffer: &mut [u8]) -> std::io::Result<usize> {
            if self.0.is_empty() {
                return Ok(0);
            }
            let piece = self.0.remove(0)?;
            buffer[..piece.len()].copy_from_slice(piece);
            Ok(piece.len())
        }
    }

    impl ReplySource for Pieces {
        fn set_time_limit(&mut self, _limit: Duration) -> std::io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn a_read_interrupted_while_the_laptop_suspends_reads_again() {
        // The second read fails as a read with a time limit does after the
        // process was stopped and continued; the rest still comes.
        let mut socket = Pieces(vec![
            Ok(b"{\"success\": tr"),
            Err(std::io::Error::from(ErrorKind::Interrupted)),
            Ok(b"ue, \"data\": {\"fan_speed\": \"0,0\"}}"),
        ]);
        assert_eq!(
            read_reply_within(&mut socket, Duration::from_secs(5)),
            Ok(json!({ "success": true, "data": { "fan_speed": "0,0" } }))
        );
    }

    #[test]
    fn a_daemon_that_never_answers_times_out() {
        let dir = tempdir::TempDir::new();
        let socket = dir.path().join("DAMX.sock");
        let listener = UnixListener::bind(&socket).unwrap();
        // Accepts, reads, and keeps the connection open without a word.
        thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut buffer = [0u8; 4096];
            let _ = stream.read(&mut buffer);
            thread::sleep(Duration::from_secs(8));
        });
        let mut damx = Damx::new(socket);
        assert_eq!(
            damx.read().unwrap_err(),
            "DAMX's daemon did not answer in time"
        );
    }

    #[test]
    fn a_daemon_that_hangs_up_mid_answer() {
        let dir = tempdir::TempDir::new();
        let socket = dir.path().join("DAMX.sock");
        let listener = UnixListener::bind(&socket).unwrap();
        thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut buffer = [0u8; 4096];
            let _ = stream.read(&mut buffer);
            let _ = stream.write_all(b"{\"success\": tr");
        });
        let mut damx = Damx::new(socket);
        assert_eq!(
            damx.read().unwrap_err(),
            "DAMX's daemon closed the connection without a full answer"
        );
    }

    #[test]
    fn every_request_goes_on_its_own_connection_one_at_a_time() {
        let daemon = FakeDaemon::start();
        let mut damx = Damx::new(daemon.socket.clone());
        for _ in 0..5 {
            damx.read().unwrap();
            damx.set(&Setting::Levels(vec![50, 50]), None).unwrap();
        }
        // Each one arrived whole: none merged with the next.
        assert_eq!(daemon.commands().len(), 10);
    }

    #[test]
    fn a_reply_that_trickles_in_is_given_up_at_the_deadline() {
        // A service that sends one byte every 50 ms and never finishes.
        let (mut ours, mut theirs) = UnixStream::pair().unwrap();
        let writer = std::thread::spawn(move || {
            for _ in 0..60 {
                if std::io::Write::write_all(&mut theirs, b" ").is_err() {
                    return;
                }
                std::thread::sleep(Duration::from_millis(50));
            }
        });
        let started = Instant::now();
        let problem = read_reply_within(&mut ours, Duration::from_millis(300)).unwrap_err();
        assert!(problem.contains("did not answer in time"), "{problem}");
        assert!(started.elapsed() < Duration::from_secs(2));
        drop(ours);
        let _ = writer.join();
    }
}
