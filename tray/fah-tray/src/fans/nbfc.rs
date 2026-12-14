//! NBFC-Linux (github.com/nbfc-linux/nbfc-linux), the notebook fan control
//! service. Built from its source code (PROTOCOL.md, src/server.c) and
//! tested against a stand-in: untested on a real laptop.
//!
//! Its service listens on /run/nbfc_service.socket (/var/run on older
//! setups), which it makes writable for everyone (chmod 0666), so no
//! password is needed. Its own `nbfc` command talks to it the same way.
//! Every message, both ways, is JSON followed by a newline and "END":
//!
//! ```text
//! {"Command": "set-fan-speed", "Speed": 70}\nEND
//! {"Command": "set-fan-speed", "Speed": "auto"}\nEND
//! {"Command": "status"}\nEND
//! ```
//!
//! Speeds are percent (0 to 100) for all fans at once, or per fan with
//! "Fan": N. It has no separate Max mode: Max is 100% for every fan. NBFC
//! saves the speeds it was given and sets them again when its service
//! starts, so after a restart the tray checks again (like after sleep).

use serde_json::{Value, json};
use std::io::{ErrorKind, Read, Write};
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::time::{Duration, Instant};

use crate::fans::{AppKind, FanApp, Reading, Setting};

/// Where the service may listen, in the order tried.
pub const SOCKETS: [&str; 2] = ["/run/nbfc_service.socket", "/var/run/nbfc_service.socket"];

/// The end of every message.
const END: &str = "\nEND";

const TIME_LIMIT: Duration = Duration::from_secs(5);

pub struct Nbfc {
    socket: PathBuf,
    /// The fans' names from the last status.
    names: Vec<String>,
}

impl Nbfc {
    pub fn new(socket: PathBuf) -> Nbfc {
        Nbfc {
            socket,
            names: Vec::new(),
        }
    }

    /// Sends one message and returns the answer, or what went wrong.
    fn request(&self, message: &Value) -> Result<Value, String> {
        let mut stream = UnixStream::connect(&self.socket).map_err(|error| match error.kind() {
            ErrorKind::NotFound | ErrorKind::ConnectionRefused => {
                "NBFC's service is not running (start it with: sudo systemctl start nbfc_service)"
                    .to_string()
            }
            _ => format!("could not reach NBFC's service: {error}"),
        })?;
        stream
            .set_read_timeout(Some(TIME_LIMIT))
            .and_then(|()| stream.set_write_timeout(Some(TIME_LIMIT)))
            .map_err(|error| format!("could not talk to NBFC's service: {error}"))?;
        stream
            .write_all(format!("{message}{END}").as_bytes())
            .map_err(|error| format!("could not talk to NBFC's service: {error}"))?;
        let text = read_message(&mut stream)?;
        let answer: Value = serde_json::from_str(&text)
            .map_err(|_| "NBFC's service sent something unreadable".to_string())?;
        if let Some(error) = answer.get("Error").and_then(Value::as_str) {
            return Err(format!("NBFC could not do it: {error}"));
        }
        Ok(answer)
    }
}

/// Replies larger than this are not NBFC's.
const LONGEST_REPLY: usize = 1024 * 1024;

/// Reads until "\nEND" and returns what came before it: all of it within
/// TIME_LIMIT, and at most LONGEST_REPLY bytes.
fn read_message(stream: &mut UnixStream) -> Result<String, String> {
    read_message_within(stream, TIME_LIMIT)
}

fn read_message_within(stream: &mut UnixStream, limit: Duration) -> Result<String, String> {
    let deadline = Instant::now() + limit;
    let mut bytes: Vec<u8> = Vec::new();
    let mut buffer = [0u8; 4096];
    let mut searched: usize = 0;
    loop {
        // Look only at what is new (and the few bytes before it, where END
        // may have started).
        let from = searched.saturating_sub(END.len());
        if let Some(at) = bytes[from..]
            .windows(END.len())
            .position(|window| window == END.as_bytes())
        {
            return Ok(String::from_utf8_lossy(&bytes[..from + at]).into_owned());
        }
        searched = bytes.len();
        if bytes.len() > LONGEST_REPLY {
            return Err("NBFC's service sent something too long".to_string());
        }
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() || stream.set_read_timeout(Some(left)).is_err() {
            return Err("NBFC's service did not answer in time".to_string());
        }
        let count = match stream.read(&mut buffer) {
            Ok(count) => count,
            Err(error) if matches!(error.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => {
                return Err("NBFC's service did not answer in time".to_string());
            }
            Err(error) => return Err(format!("lost NBFC's service: {error}")),
        };
        if count == 0 {
            return Err("NBFC's service closed the connection without a full answer".to_string());
        }
        bytes.extend_from_slice(&buffer[..count]);
    }
}

/// A fan's speed in whole percent.
fn percent(value: f64) -> u8 {
    value.round().clamp(0.0, 100.0) as u8
}

impl FanApp for Nbfc {
    fn kind(&self) -> AppKind {
        AppKind::Nbfc
    }

    fn read(&mut self) -> Result<Reading, String> {
        let status = self.request(&json!({"Command": "status"}))?;
        let fans = status
            .get("Fans")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        if fans.is_empty() {
            return Err("NBFC has no fans configured (choose a model config first)".to_string());
        }
        if status.get("ReadOnly").and_then(Value::as_bool) == Some(true) {
            return Err("NBFC's service runs read-only, so it cannot set the fans".to_string());
        }
        self.names = fans
            .iter()
            .enumerate()
            .map(|(index, fan)| {
                fan.get("Name")
                    .and_then(Value::as_str)
                    .filter(|name| !name.trim().is_empty())
                    .map(str::to_string)
                    .unwrap_or_else(|| format!("fan {}", index + 1))
            })
            .collect();
        // Per fan: 0 for automatic, else the speed it was asked for.
        let levels: Vec<u8> = fans
            .iter()
            .map(|fan| {
                if fan.get("AutoMode").and_then(Value::as_bool) == Some(true) {
                    0
                } else {
                    fan.get("RequestedSpeed")
                        .and_then(Value::as_f64)
                        .map_or(0, percent)
                        .max(1)
                }
            })
            .collect();
        let setting = if levels.iter().all(|level| *level == 0) {
            Setting::Auto
        } else if levels.iter().all(|level| *level == 100) {
            Setting::Max
        } else {
            Setting::Levels(levels)
        };
        Ok(Reading {
            setting: Some(setting),
            hold_off: None,
            instance: status
                .get("PID")
                .and_then(Value::as_i64)
                .map(|pid| pid.to_string()),
            version: None,
        })
    }

    fn set(&mut self, setting: &Setting, _rpm: Option<u32>) -> Result<(), String> {
        match setting {
            Setting::Auto => {
                self.request(&json!({"Command": "set-fan-speed", "Speed": "auto"}))?;
            }
            Setting::Max => {
                self.request(&json!({"Command": "set-fan-speed", "Speed": 100}))?;
            }
            Setting::Levels(levels) => {
                for (fan, level) in levels.iter().enumerate() {
                    let speed = if *level == 0 {
                        json!("auto")
                    } else {
                        json!(level.min(&100))
                    };
                    self.request(&json!({"Command": "set-fan-speed", "Fan": fan, "Speed": speed}))?;
                }
            }
            Setting::Saved(_) => return Err("NBFC cannot take another app's settings".to_string()),
        }
        Ok(())
    }

    fn fan_names(&self) -> Vec<String> {
        self.names.clone()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fans::damx::tests::tempdir::TempDir;
    use std::os::unix::net::UnixListener;
    use std::sync::{Arc, Mutex};
    use std::thread;

    /// A stand-in for NBFC's service with two fans, answering in pieces.
    struct FakeService {
        socket: PathBuf,
        requests: Arc<Mutex<Vec<Value>>>,
        _dir: TempDir,
    }

    impl FakeService {
        fn start(read_only: bool) -> FakeService {
            let dir = TempDir::new();
            let socket = dir.path().join("nbfc_service.socket");
            let listener = UnixListener::bind(&socket).unwrap();
            let requests = Arc::new(Mutex::new(Vec::new()));
            let log = requests.clone();
            thread::spawn(move || {
                // Per fan: automatic, and the requested speed.
                let mut fans = [(true, 0.0), (true, 0.0)];
                for stream in listener.incoming() {
                    let Ok(mut stream) = stream else { break };
                    let Ok(text) = read_message(&mut stream) else {
                        continue;
                    };
                    let request: Value = serde_json::from_str(&text).unwrap();
                    log.lock().unwrap().push(request.clone());
                    let answer = match request["Command"].as_str() {
                        Some("status") => json!({
                            "PID": 4242,
                            "ReadOnly": read_only,
                            "Fans": fans.iter().enumerate().map(|(index, (auto, speed))| json!({
                                "Name": format!("Fan #{}", index + 1),
                                "AutoMode": auto,
                                "RequestedSpeed": speed,
                                "CurrentSpeed": speed,
                            })).collect::<Vec<_>>(),
                        }),
                        Some("set-fan-speed") => {
                            let speed = &request["Speed"];
                            let which: Vec<usize> = match request["Fan"].as_u64() {
                                Some(fan) => vec![fan as usize],
                                None => (0..fans.len()).collect(),
                            };
                            for fan in which {
                                fans[fan] = match speed.as_f64() {
                                    Some(speed) => (false, speed),
                                    None => (true, 0.0),
                                };
                            }
                            json!({"Status": "OK"})
                        }
                        _ => json!({"Error": "Unknown command"}),
                    };
                    let text = format!("{answer}{END}");
                    let (first, second) = text.split_at(text.len() - 3);
                    let _ = stream.write_all(first.as_bytes());
                    thread::sleep(Duration::from_millis(20));
                    let _ = stream.write_all(second.as_bytes());
                }
            });
            FakeService {
                socket,
                requests,
                _dir: dir,
            }
        }
    }

    #[test]
    fn reads_automatic_fans_and_their_names() {
        let service = FakeService::start(false);
        let mut nbfc = Nbfc::new(service.socket.clone());
        let reading = nbfc.read().unwrap();
        assert_eq!(reading.setting, Some(Setting::Auto));
        assert_eq!(reading.instance.as_deref(), Some("4242"));
        assert_eq!(nbfc.fan_names(), vec!["Fan #1", "Fan #2"]);
    }

    #[test]
    fn sets_each_fan_and_puts_them_back_on_auto() {
        let service = FakeService::start(false);
        let mut nbfc = Nbfc::new(service.socket.clone());
        nbfc.set(&Setting::Levels(vec![60, 75]), None).unwrap();
        assert_eq!(
            nbfc.read().unwrap().setting,
            Some(Setting::Levels(vec![60, 75]))
        );
        nbfc.set(&Setting::Max, None).unwrap();
        assert_eq!(nbfc.read().unwrap().setting, Some(Setting::Max));
        nbfc.set(&Setting::Auto, None).unwrap();
        assert_eq!(nbfc.read().unwrap().setting, Some(Setting::Auto));
        let sets: Vec<Value> = service
            .requests
            .lock()
            .unwrap()
            .iter()
            .filter(|request| request["Command"] == "set-fan-speed")
            .cloned()
            .collect();
        assert_eq!(
            sets,
            vec![
                json!({"Command": "set-fan-speed", "Fan": 0, "Speed": 60}),
                json!({"Command": "set-fan-speed", "Fan": 1, "Speed": 75}),
                json!({"Command": "set-fan-speed", "Speed": 100}),
                json!({"Command": "set-fan-speed", "Speed": "auto"}),
            ]
        );
    }

    #[test]
    fn a_read_only_service_cannot_be_used() {
        let service = FakeService::start(true);
        let mut nbfc = Nbfc::new(service.socket.clone());
        assert!(nbfc.read().unwrap_err().contains("read-only"));
    }

    #[test]
    fn a_service_that_is_not_running() {
        let dir = TempDir::new();
        let mut nbfc = Nbfc::new(dir.path().join("nbfc_service.socket"));
        assert!(
            nbfc.read()
                .unwrap_err()
                .starts_with("NBFC's service is not running")
        );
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
        let problem = read_message_within(&mut ours, Duration::from_millis(300)).unwrap_err();
        assert!(problem.contains("did not answer in time"), "{problem}");
        assert!(started.elapsed() < Duration::from_secs(2));
        drop(ours);
        let _ = writer.join();
    }
}
