//! Running other programs (asusctl, curl, your custom commands) with a time
//! limit, behind a trait so the tests can use a stand-in that records what
//! would have been run.

use std::io::{Read, Write};
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::mpsc::{self, Sender};
use std::thread;
use std::time::{Duration, Instant};

/// A program that takes longer than this is stopped: a fan app that hangs
/// must not hang the tray's fan thread.
pub const TIME_LIMIT: Duration = Duration::from_secs(15);

/// What a program printed and how it ended.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Output {
    /// It exited with status 0.
    pub success: bool,
    pub stdout: String,
    pub stderr: String,
}

impl Output {
    /// What went wrong, in one line, for messages: the first line of what
    /// it printed as an error, or else of its normal output.
    pub fn problem(&self) -> String {
        let text = if self.stderr.trim().is_empty() {
            &self.stdout
        } else {
            &self.stderr
        };
        text.lines()
            .map(str::trim)
            .find(|line| !line.is_empty())
            .unwrap_or("it failed without saying why")
            .to_string()
    }
}

/// Runs programs. `Send + Sync` so the fan thread can own it and the apps
/// can share it.
pub trait Commands: Send + Sync {
    /// Runs `program` with `args`, writes `input` (if any) to its standard
    /// input, and waits at most TIME_LIMIT. `Err` if it could not be
    /// started or took too long.
    fn run(&self, program: &str, args: &[String], input: Option<&str>) -> Result<Output, String>;
}

/// Runs real programs, stopping them after `limit`.
pub struct RealCommands {
    pub limit: Duration,
}

impl Default for RealCommands {
    fn default() -> RealCommands {
        RealCommands { limit: TIME_LIMIT }
    }
}

impl Commands for RealCommands {
    fn run(&self, program: &str, args: &[String], input: Option<&str>) -> Result<Output, String> {
        let mut child = Command::new(program)
            .args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            // A process group of its own, so that stopping it also stops
            // every program it started.
            .process_group(0)
            .spawn()
            .map_err(|error| {
                // A folder in PATH that cannot be read makes a missing
                // program fail with "Permission denied" instead.
                if error.kind() == std::io::ErrorKind::NotFound || !on_path(program) {
                    format!("{program} is not installed")
                } else {
                    format!("could not start {program}: {error}")
                }
            })?;
        // The group's number is the program's process ID.
        let group = child.id() as libc::pid_t;
        // Write the input, then close it so the program sees its end.
        if let Some(mut stdin) = child.stdin.take() {
            let input = input.unwrap_or("").to_string();
            // A program that exits without reading its input is fine.
            thread::spawn(move || {
                let _ = stdin.write_all(input.as_bytes());
            });
        }
        // Read what it prints on other threads, so a program that prints a
        // lot never waits for us to read. Each sends what it read when its
        // pipe closes.
        let (sender, outputs) = mpsc::channel();
        if let Some(pipe) = child.stdout.take() {
            read_all(pipe, Stream::Out, sender.clone());
        }
        if let Some(pipe) = child.stderr.take() {
            read_all(pipe, Stream::Err, sender);
        }
        let deadline = Instant::now() + self.limit;
        let too_long = || {
            format!(
                "{program} did not finish within {} seconds",
                self.limit.as_secs()
            )
        };
        let status = loop {
            match child.try_wait() {
                Ok(Some(status)) => break status,
                Ok(None) if Instant::now() >= deadline => {
                    stop_group(group);
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err(too_long());
                }
                Ok(None) => thread::sleep(Duration::from_millis(20)),
                Err(error) => {
                    stop_group(group);
                    return Err(format!("{program}: {error}"));
                }
            }
        };
        // It ended, but something it started may still hold its output open
        // (`sleep 60 &`). Wait for the output until the same deadline; then
        // stop what is left of its group, which closes the output.
        let mut output = Output {
            success: status.success(),
            ..Output::default()
        };
        let mut open = 2;
        let mut until = deadline;
        let mut stopped = false;
        while open > 0 {
            let wait = until.saturating_duration_since(Instant::now());
            match outputs.recv_timeout(wait) {
                Ok((Stream::Out, text)) => output.stdout = text,
                Ok((Stream::Err, text)) => output.stderr = text,
                Err(mpsc::RecvTimeoutError::Disconnected) => break,
                Err(mpsc::RecvTimeoutError::Timeout) if !stopped => {
                    stop_group(group);
                    stopped = true;
                    // A moment for the pipes to close.
                    until = Instant::now() + Duration::from_secs(1);
                    continue;
                }
                Err(mpsc::RecvTimeoutError::Timeout) => return Err(too_long()),
            }
            open -= 1;
        }
        Ok(output)
    }
}

/// Stops every program left in a process group.
fn stop_group(group: libc::pid_t) {
    // SAFETY: kill with a negative number signals that process group only;
    // the group is one this runner made for the program it started.
    unsafe { libc::kill(-group, libc::SIGKILL) };
}

/// Which output a reader thread reads.
enum Stream {
    Out,
    Err,
}

/// True if `program` is a path that exists, or a name found in a folder
/// in PATH.
fn on_path(program: &str) -> bool {
    if program.contains('/') {
        return Path::new(program).exists();
    }
    std::env::var_os("PATH").is_some_and(|path| {
        std::env::split_paths(&path).any(|folder| folder.join(program).exists())
    })
}

/// Reads everything from `pipe` on a new thread and sends it to `done`
/// when the pipe closes.
fn read_all(mut pipe: impl Read + Send + 'static, stream: Stream, done: Sender<(Stream, String)>) {
    thread::spawn(move || {
        let mut bytes = Vec::new();
        let _ = pipe.read_to_end(&mut bytes);
        let _ = done.send((stream, String::from_utf8_lossy(&bytes).into_owned()));
    });
}

/// A stand-in for the tests: answers from a script and records every call.
#[cfg(test)]
pub mod fake {
    use super::{Commands, Output};
    use std::sync::Mutex;

    /// One call as it would have been made: the program, its arguments and
    /// its input.
    #[derive(Debug, Clone, PartialEq, Eq)]
    pub struct Call {
        pub program: String,
        pub args: Vec<String>,
        pub input: Option<String>,
    }

    impl Call {
        /// The program and arguments as one line, for easy checks.
        pub fn line(&self) -> String {
            std::iter::once(self.program.clone())
                .chain(self.args.iter().cloned())
                .collect::<Vec<_>>()
                .join(" ")
        }
    }

    /// Answers each call with the first scripted answer whose pattern is
    /// part of the call's line (or input); unscripted calls succeed with no
    /// output.
    #[derive(Default)]
    pub struct FakeCommands {
        pub answers: Mutex<Vec<(String, Result<Output, String>)>>,
        pub calls: Mutex<Vec<Call>>,
    }

    impl FakeCommands {
        /// Answers calls containing `pattern` with `stdout` and success,
        /// from now on (until another answer for the same pattern is added
        /// in front with `answer_once`).
        pub fn answer(&self, pattern: &str, stdout: &str) {
            self.answers.lock().unwrap().push((
                pattern.to_string(),
                Ok(Output {
                    success: true,
                    stdout: stdout.to_string(),
                    stderr: String::new(),
                }),
            ));
        }

        /// Answers calls containing `pattern` with a failure.
        pub fn fail(&self, pattern: &str, stderr: &str) {
            self.answers.lock().unwrap().push((
                pattern.to_string(),
                Ok(Output {
                    success: false,
                    stdout: String::new(),
                    stderr: stderr.to_string(),
                }),
            ));
        }

        /// Every call so far, as lines.
        pub fn lines(&self) -> Vec<String> {
            self.calls.lock().unwrap().iter().map(Call::line).collect()
        }
    }

    impl Commands for FakeCommands {
        fn run(
            &self,
            program: &str,
            args: &[String],
            input: Option<&str>,
        ) -> Result<Output, String> {
            let call = Call {
                program: program.to_string(),
                args: args.to_vec(),
                input: input.map(str::to_string),
            };
            let line = call.line();
            self.calls.lock().unwrap().push(call);
            let answers = self.answers.lock().unwrap();
            // The last matching answer wins, so a test can change one.
            answers
                .iter()
                .rev()
                .find(|(pattern, _)| {
                    line.contains(pattern.as_str())
                        || input.is_some_and(|input| input.contains(pattern.as_str()))
                })
                .map(|(_, answer)| answer.clone())
                .unwrap_or_else(|| {
                    Ok(Output {
                        success: true,
                        ..Output::default()
                    })
                })
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // These run `sh`, a harmless program every Linux system has; they never
    // touch a fan app.

    #[test]
    fn a_program_s_output_and_status() {
        let output = RealCommands::default()
            .run(
                "sh",
                &[
                    "-c".to_string(),
                    "echo hello; echo oops >&2; exit 3".to_string(),
                ],
                None,
            )
            .unwrap();
        assert!(!output.success);
        assert_eq!(output.stdout, "hello\n");
        assert_eq!(output.problem(), "oops");
    }

    #[test]
    fn input_reaches_the_program() {
        let output = RealCommands::default()
            .run(
                "sh",
                &["-c".to_string(), "cat".to_string()],
                Some("secret\n"),
            )
            .unwrap();
        assert!(output.success);
        assert_eq!(output.stdout, "secret\n");
    }

    #[test]
    fn a_missing_program_is_named() {
        let problem = RealCommands::default()
            .run("fah-tray-no-such-program", &[], None)
            .unwrap_err();
        assert_eq!(problem, "fah-tray-no-such-program is not installed");
    }

    #[test]
    fn programs_are_looked_for_in_path() {
        assert!(on_path("sh"));
        assert!(!on_path("fah-tray-no-such-program"));
        assert!(!on_path("/nonexistent/fah-tray-no-such-program"));
    }

    #[test]
    fn a_program_that_hangs_is_stopped() {
        let dir = crate::fans::damx::tests::tempdir::TempDir::new();
        let pid_file = dir.path().join("pid");
        let commands = RealCommands {
            limit: Duration::from_secs(1),
        };
        let started = Instant::now();
        // The shell waits for a program it started: both must be stopped.
        let script = format!("sleep 30 & echo $! > {}; wait", pid_file.display());
        let problem = commands
            .run("sh", &["-c".to_string(), script], None)
            .unwrap_err();
        assert_eq!(problem, "sh did not finish within 1 seconds");
        assert!(started.elapsed() < Duration::from_secs(10));
        assert_gone(&pid_file);
    }

    #[test]
    fn a_program_left_holding_the_output_does_not_hang_the_runner() {
        let dir = crate::fans::damx::tests::tempdir::TempDir::new();
        let pid_file = dir.path().join("pid");
        let commands = RealCommands {
            limit: Duration::from_secs(1),
        };
        let started = Instant::now();
        // The shell ends at once, but `sleep` keeps its output open.
        let script = format!("sleep 30 & echo $! > {}; echo set", pid_file.display());
        let output = commands
            .run("sh", &["-c".to_string(), script], None)
            .unwrap();
        assert!(output.success);
        assert_eq!(output.stdout, "set\n");
        assert!(started.elapsed() < Duration::from_secs(10));
        assert_gone(&pid_file);
    }

    /// The program whose process ID is in `pid_file` has ended (or is only
    /// waiting to be collected).
    fn assert_gone(pid_file: &std::path::Path) {
        let pid = std::fs::read_to_string(pid_file)
            .unwrap()
            .trim()
            .to_string();
        let stat = format!("/proc/{pid}/stat");
        for _ in 0..100 {
            match std::fs::read_to_string(&stat) {
                Err(_) => return,
                Ok(text)
                    if text
                        .rsplit_once(") ")
                        .is_some_and(|(_, rest)| rest.starts_with('Z')) =>
                {
                    return;
                }
                Ok(_) => thread::sleep(Duration::from_millis(20)),
            }
        }
        panic!("process {pid} still runs");
    }
}
