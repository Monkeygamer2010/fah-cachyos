//! The real program's two short runs, `--read-gpu` (gpu.rs) and
//! `--run-schedule` (runner.rs): they do their one job and end, and
//! `pkill -x fah-tray` does not find them.

use std::fs;
use std::process::{Command, Stdio};
use std::thread;
use std::time::Duration;

/// Runs `fah-tray <argument>` with a home folder of its own and returns the
/// name the process had, and what it printed.
fn run(argument: &str) -> (String, String) {
    let home = std::env::temp_dir().join(format!("fah-tray{argument}-{}", std::process::id()));
    let mut child = Command::new(env!("CARGO_BIN_EXE_fah-tray"))
        .arg(argument)
        .env("HOME", &home)
        .env_remove("XDG_CONFIG_HOME")
        .env_remove("XDG_STATE_HOME")
        .env_remove("XDG_CACHE_HOME")
        // Should it start a tray after all: not one on your desktop.
        .env("DBUS_SESSION_BUS_ADDRESS", "unix:path=/nonexistent")
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    // A process that has ended stays listed, with its name and the state
    // "Z", until it is waited for.
    let stat = format!("/proc/{}/stat", child.id());
    let mut line = String::new();
    for _ in 0..200 {
        line = fs::read_to_string(&stat).unwrap();
        if line.contains(") Z ") {
            break;
        }
        thread::sleep(Duration::from_millis(100));
    }
    let _ = child.kill();
    let output = child.wait_with_output().unwrap();
    let _ = fs::remove_dir_all(&home);
    let (before, _) = line
        .split_once(") Z ")
        .unwrap_or_else(|| panic!("fah-tray {argument} did not end within 20 s: {line}"));
    let (_, name) = before.split_once('(').unwrap();
    (
        name.to_string(),
        String::from_utf8_lossy(&output.stdout).to_string(),
    )
}

#[test]
fn read_gpu_prints_one_reading_and_ends() {
    let (name, printed) = run("--read-gpu");
    assert_eq!(name, "fah-tray-gpu");
    // On a computer without an NVIDIA GPU the answer says so.
    assert!(
        printed.starts_with(r#"{"Ok":["#) || printed.starts_with(r#"{"Err":""#),
        "{printed}"
    );
    assert_eq!(printed.lines().count(), 1, "{printed}");
}

#[test]
fn a_schedule_check_has_a_name_of_its_own() {
    let (name, _) = run("--run-schedule");
    assert_eq!(name, "fah-tray-sched");
}
