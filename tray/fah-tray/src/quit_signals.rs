//! Quitting cleanly on SIGTERM (logout, shutdown), SIGINT and SIGHUP, so the
//! fans are put back before the tray ends.
//!
//! A signal handler may only do a few things safely; this one only writes
//! a byte to a pipe. A thread reads the pipe and asks the main loop to close
//! the tray, like Close tray only in the menu.
//!
//! Why not block the signals and wait for them with sigwait: a blocked
//! signal stays blocked in every program the tray starts (the browser, an
//! editor, kdialog, the schedule editor), so those would ignore SIGTERM at
//! logout. A handler is different: every program starts with the usual
//! handling again (exec resets handlers), and nothing is blocked.

use std::fs::File;
use std::io::{self, Read};
use std::os::fd::FromRawFd;
use std::sync::atomic::{AtomicI32, Ordering};
use std::sync::mpsc::Sender;
use std::thread;

use crate::event::{Event, MenuAction};

/// The signals that close the tray.
pub const SIGNALS: [libc::c_int; 3] = [libc::SIGTERM, libc::SIGINT, libc::SIGHUP];

/// The pipe's write end, for the handler (-1 until set up).
static WRITE_END: AtomicI32 = AtomicI32::new(-1);

/// The handler: writes the signal's number to the pipe, nothing else.
extern "C" fn on_signal(signal: libc::c_int) {
    let fd = WRITE_END.load(Ordering::Relaxed);
    if fd < 0 {
        return;
    }
    let byte = signal as u8;
    // SAFETY: write is async-signal-safe; errno is saved and restored so
    // that the interrupted code does not see this write's errno.
    unsafe {
        let errno = libc::__errno_location();
        let saved = *errno;
        libc::write(fd, (&raw const byte).cast(), 1);
        *errno = saved;
    }
}

/// Sets up the handlers and the thread that sends `CloseTray` to `events`
/// when one of the signals arrives.
pub fn close_on_quit_signals(events: Sender<Event>) -> io::Result<()> {
    let mut fds = [0 as libc::c_int; 2];
    // SAFETY: pipe2 writes two new file descriptors into `fds`. O_CLOEXEC
    // keeps them out of the programs the tray starts.
    if unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC) } != 0 {
        return Err(io::Error::last_os_error());
    }
    let [read_end, write_end] = fds;
    // The handler must never wait: the write end does not block (if the
    // pipe were ever full, one more byte would not matter).
    // SAFETY: fcntl on a descriptor owned here.
    unsafe {
        let flags = libc::fcntl(write_end, libc::F_GETFL);
        libc::fcntl(write_end, libc::F_SETFL, flags | libc::O_NONBLOCK);
    }
    // SAFETY: `read_end` is a new descriptor that nothing else owns.
    let mut pipe = unsafe { File::from_raw_fd(read_end) };
    WRITE_END.store(write_end, Ordering::Relaxed);
    for signal in SIGNALS {
        // SAFETY: a zeroed sigaction is valid; the handler only calls
        // async-signal-safe functions. SA_RESTART lets the other threads'
        // reads and writes go on after the handler ran.
        unsafe {
            let mut action: libc::sigaction = std::mem::zeroed();
            action.sa_sigaction = on_signal as extern "C" fn(libc::c_int) as libc::sighandler_t;
            action.sa_flags = libc::SA_RESTART;
            libc::sigemptyset(&mut action.sa_mask);
            if libc::sigaction(signal, &action, std::ptr::null_mut()) != 0 {
                return Err(io::Error::last_os_error());
            }
        }
    }
    thread::spawn(move || {
        let mut byte = [0u8; 1];
        loop {
            match pipe.read(&mut byte) {
                Ok(1) => {
                    if events.send(Event::Menu(MenuAction::CloseTray)).is_err() {
                        return;
                    }
                }
                Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
                _ => return,
            }
        }
    });
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::Command;
    use std::sync::mpsc;
    use std::time::Duration;

    /// Set for the second run of this test program, which sets up the
    /// handlers in a process of its own (handlers apply to the whole
    /// process; the other tests should not get them).
    const HELPER: &str = "FAH_TRAY_SIGNAL_HELPER";

    /// The bits of the three signals in a /proc status mask.
    fn quit_bits(mask: u64) -> Vec<libc::c_int> {
        SIGNALS
            .into_iter()
            .filter(|signal| mask & (1 << (signal - 1)) != 0)
            .collect()
    }

    fn mask(status: &str, name: &str) -> u64 {
        status
            .lines()
            .find_map(|line| line.strip_prefix(name))
            .and_then(|value| u64::from_str_radix(value.trim(), 16).ok())
            .unwrap_or_else(|| panic!("no {name} in {status}"))
    }

    /// Run by `started_programs_get_the_usual_signals` in a process of its
    /// own; does nothing in a normal test run.
    #[test]
    #[ignore = "runs only as a helper of started_programs_get_the_usual_signals"]
    fn signal_helper() {
        if std::env::var_os(HELPER).is_none() {
            return;
        }
        let (sender, receiver) = mpsc::channel();
        close_on_quit_signals(sender).unwrap();
        // A program started directly, as the tray starts xdg-open, an editor
        // or kdialog. (Not through sh: dash clears the mask itself, bash,
        // which is /bin/sh on Arch, does not.)
        let output = Command::new("cat")
            .arg("/proc/self/status")
            .output()
            .unwrap();
        let status = String::from_utf8_lossy(&output.stdout);
        println!("CHILD-BLOCKED {:x}", mask(&status, "SigBlk:"));
        println!("CHILD-IGNORED {:x}", mask(&status, "SigIgn:"));
        println!("CHILD-CAUGHT {:x}", mask(&status, "SigCgt:"));
        // SAFETY: sends SIGTERM to this process, which has the handler.
        unsafe { libc::kill(libc::getpid(), libc::SIGTERM) };
        let event = receiver.recv_timeout(Duration::from_secs(5));
        println!(
            "CLOSED {}",
            matches!(event, Ok(Event::Menu(MenuAction::CloseTray)))
        );
    }

    #[test]
    fn started_programs_get_the_usual_signals() {
        let output = Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "quit_signals::tests::signal_helper",
                "--ignored",
                "--nocapture",
                "--test-threads=1",
            ])
            .env(HELPER, "1")
            .output()
            .unwrap();
        let text = String::from_utf8_lossy(&output.stdout);
        let value = |name: &str| {
            // The first line may start with the test harness's "test …".
            text.lines()
                .find_map(|line| line.split_once(name).map(|(_, value)| value))
                .map(|value| value.trim().to_string())
                .unwrap_or_else(|| panic!("no {name} in {text}"))
        };
        let hex = |name: &str| u64::from_str_radix(&value(name), 16).unwrap();
        assert_eq!(quit_bits(hex("CHILD-BLOCKED")), Vec::<libc::c_int>::new());
        assert_eq!(quit_bits(hex("CHILD-IGNORED")), Vec::<libc::c_int>::new());
        assert_eq!(quit_bits(hex("CHILD-CAUGHT")), Vec::<libc::c_int>::new());
        assert_eq!(value("CLOSED"), "true", "{text}");
    }
}
