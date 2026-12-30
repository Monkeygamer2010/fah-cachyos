//! Running other programs (asusctl, curl, your custom commands) with a time
//! limit, behind a trait so the tests can use a stand-in that records what
//! would have been run.

use std::io::{ErrorKind, Read, Write};
use std::os::fd::AsRawFd;
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::{Child, Command, Stdio};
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
    /// What `ps` and the messages here call the program; `None`: as it was
    /// started.
    pub shown_as: Option<&'static str>,
}

impl RealCommands {
    /// With another time limit than TIME_LIMIT.
    pub fn stopping_after(limit: Duration) -> RealCommands {
        RealCommands {
            limit,
            shown_as: None,
        }
    }
}

impl Default for RealCommands {
    fn default() -> RealCommands {
        RealCommands::stopping_after(TIME_LIMIT)
    }
}

impl Commands for RealCommands {
    fn run(&self, program: &str, args: &[String], input: Option<&str>) -> Result<Output, String> {
        let name = self.shown_as.unwrap_or(program);
        let mut child = Command::new(program)
            // The first word of its command line, in `ps`.
            .arg0(name)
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
                    format!("{name} is not installed")
                } else {
                    format!("could not start {name}: {error}")
                }
            })?;
        let deadline = Instant::now() + self.limit;
        let result = talk(&mut child, input.unwrap_or("").as_bytes(), deadline);
        if result.is_err() {
            // The group's number is the program's process ID.
            stop_group(child.id() as libc::pid_t);
            let _ = child.kill();
            let _ = child.wait();
        }
        result.map_err(|problem| match problem {
            Problem::TooLong => format!(
                "{name} did not finish within {} seconds",
                self.limit.as_secs()
            ),
            Problem::LeftRunning => {
                format!("{name} ended, but left a program running that keeps its output open")
            }
            Problem::Other(error) => format!("{name}: {error}"),
        })
    }
}

/// Why `talk` gave up.
enum Problem {
    TooLong,
    LeftRunning,
    Other(std::io::Error),
}

/// Most of a program's output that is kept, per stream.
const LONGEST_OUTPUT: usize = 1024 * 1024;

/// Writes `input` to the program, reads what it prints and waits for it to
/// end, all in this thread and all by `deadline`: the pipes do not block,
/// and `poll` waits for any of them. After the program ends, something it
/// started may still hold its output open (`sleep 60 &`): its process group
/// is then stopped, which closes the output, with a second's grace. A
/// program that left the group (`setsid`) and keeps the output open is
/// given up on; nothing is left waiting for it.
fn talk(child: &mut Child, input: &[u8], deadline: Instant) -> Result<Output, Problem> {
    let mut stdin = child.stdin.take().filter(|_| !input.is_empty());
    let mut stdout = child.stdout.take();
    let mut stderr = child.stderr.take();
    for fd in [
        stdin.as_ref().map(AsRawFd::as_raw_fd),
        stdout.as_ref().map(AsRawFd::as_raw_fd),
        stderr.as_ref().map(AsRawFd::as_raw_fd),
    ]
    .into_iter()
    .flatten()
    {
        set_nonblocking(fd);
    }
    let group = child.id() as libc::pid_t;
    let (mut out, mut err) = (Vec::new(), Vec::new());
    let mut written = 0;
    let mut status = None;
    let mut until = deadline;
    let mut stopped = false;
    loop {
        if status.is_none() {
            status = child.try_wait().map_err(Problem::Other)?;
        }
        let open = stdout.is_some() || stderr.is_some();
        if let (Some(_), false, true) = (status, open, stopped) {
            // Something it left running had to be stopped: what it was
            // doing may not be done, so it did not work.
            return Err(Problem::LeftRunning);
        }
        if let (Some(status), false) = (status, open) {
            return Ok(Output {
                success: status.success(),
                stdout: String::from_utf8_lossy(&out).into_owned(),
                stderr: String::from_utf8_lossy(&err).into_owned(),
            });
        }
        let now = Instant::now();
        if now >= until {
            if status.is_none() {
                return Err(Problem::TooLong);
            }
            if stopped {
                return Err(Problem::LeftRunning);
            }
            stop_group(group);
            stopped = true;
            until = now + Duration::from_secs(1);
            continue;
        }
        // Wait until a pipe can be used, or 20 ms (to see the program end).
        let mut fds: Vec<libc::pollfd> = Vec::new();
        let mut watch = |fd: Option<i32>, events: libc::c_short| {
            if let Some(fd) = fd {
                fds.push(libc::pollfd {
                    fd,
                    events,
                    revents: 0,
                });
            }
        };
        watch(stdin.as_ref().map(AsRawFd::as_raw_fd), libc::POLLOUT);
        watch(stdout.as_ref().map(AsRawFd::as_raw_fd), libc::POLLIN);
        watch(stderr.as_ref().map(AsRawFd::as_raw_fd), libc::POLLIN);
        let wait = until
            .saturating_duration_since(now)
            .min(Duration::from_millis(20));
        if fds.is_empty() {
            thread::sleep(wait);
        } else {
            // SAFETY: `fds` is a valid array of pollfd for the call; the
            // descriptors stay open while it runs.
            unsafe {
                libc::poll(
                    fds.as_mut_ptr(),
                    fds.len() as libc::nfds_t,
                    wait.as_millis() as libc::c_int,
                )
            };
        }
        if let Some(pipe) = stdin.as_mut() {
            match pipe.write(&input[written..]) {
                Ok(count) => {
                    written += count;
                    if written >= input.len() {
                        // Closed, so the program sees the end of its input.
                        stdin = None;
                    }
                }
                Err(error) if error.kind() == ErrorKind::WouldBlock => {}
                Err(error) if error.kind() == ErrorKind::Interrupted => {}
                // It stopped reading its input: fine.
                Err(_) => stdin = None,
            }
        }
        read_some(&mut stdout, &mut out);
        read_some(&mut stderr, &mut err);
    }
}

/// Reads what a pipe has now (up to a limit), without waiting; drops the
/// pipe at its end.
fn read_some(pipe: &mut Option<impl Read>, kept: &mut Vec<u8>) {
    let Some(reader) = pipe.as_mut() else {
        return;
    };
    let mut buffer = [0u8; 8192];
    // At most 128 KiB a time, so that a program that never stops printing
    // cannot keep the loop from its deadline.
    for _ in 0..16 {
        match reader.read(&mut buffer) {
            Ok(0) => {
                *pipe = None;
                return;
            }
            Ok(count) => {
                let room = LONGEST_OUTPUT.saturating_sub(kept.len());
                kept.extend_from_slice(&buffer[..count.min(room)]);
            }
            Err(error) if error.kind() == ErrorKind::Interrupted => {}
            Err(error) if error.kind() == ErrorKind::WouldBlock => return,
            Err(_) => {
                *pipe = None;
                return;
            }
        }
    }
}

/// Makes a pipe not block.
fn set_nonblocking(fd: i32) {
    // SAFETY: fcntl on a descriptor this process owns.
    unsafe {
        let flags = libc::fcntl(fd, libc::F_GETFL);
        libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK);
    }
}

/// Stops every program left in a process group.
fn stop_group(group: libc::pid_t) {
    // SAFETY: kill with a negative number signals that process group only;
    // the group is one this runner made for the program it started.
    unsafe { libc::kill(-group, libc::SIGKILL) };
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
        let commands = RealCommands::stopping_after(Duration::from_secs(1));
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
        let commands = RealCommands::stopping_after(Duration::from_secs(1));
        let started = Instant::now();
        // The shell ends at once, but `sleep` keeps its output open (as
        // `(sleep 30; myfans auto) &` would, which never puts the fans back).
        let script = format!("sleep 30 & echo $! > {}; echo set", pid_file.display());
        let problem = commands
            .run("sh", &["-c".to_string(), script], None)
            .unwrap_err();
        // Stopped, and not taken as done.
        assert_eq!(
            problem,
            "sh ended, but left a program running that keeps its output open"
        );
        assert!(started.elapsed() < Duration::from_secs(10));
        assert_gone(&pid_file);
    }

    #[test]
    fn a_program_that_never_stops_printing_is_stopped_on_time() {
        let commands = RealCommands::stopping_after(Duration::from_secs(1));
        let started = Instant::now();
        let problem = commands
            .run("sh", &["-c".to_string(), "yes".to_string()], None)
            .unwrap_err();
        assert_eq!(problem, "sh did not finish within 1 seconds");
        assert!(started.elapsed() < Duration::from_secs(5));
    }

    #[test]
    fn a_program_that_left_the_group_and_holds_the_output_is_given_up_on() {
        let dir = crate::fans::damx::tests::tempdir::TempDir::new();
        let pid_file = dir.path().join("pid");
        let commands = RealCommands::stopping_after(Duration::from_secs(1));
        let started = Instant::now();
        // setsid: out of the process group, so stopping the group does not
        // close the output it holds.
        let script = format!(
            "setsid sh -c 'echo $$ > {}; exec sleep 30' & echo set",
            pid_file.display()
        );
        let problem = commands
            .run("sh", &["-c".to_string(), script], None)
            .unwrap_err();
        assert_eq!(
            problem,
            "sh ended, but left a program running that keeps its output open"
        );
        assert!(started.elapsed() < Duration::from_secs(5));
        // Clean up the program the test left running.
        let pid: i32 = std::fs::read_to_string(&pid_file)
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        // SAFETY: signals the test's own leftover sleep.
        unsafe { libc::kill(pid, libc::SIGKILL) };
    }

    #[test]
    fn a_lot_of_output_is_read_while_the_program_runs() {
        // More than a pipe holds: it would block if nobody read meanwhile.
        let output = RealCommands::default()
            .run(
                "sh",
                &[
                    "-c".to_string(),
                    "head -c 300000 /dev/zero | tr '\\0' x".to_string(),
                ],
                Some(&"y".repeat(200_000)),
            )
            .unwrap();
        assert!(output.success);
        assert_eq!(output.stdout.len(), 300_000);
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
