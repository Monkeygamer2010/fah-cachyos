//! The real program's two short runs, `--read-gpu` (gpu.rs) and
//! `--run-schedule` (runner.rs): they do their one job and end, and
//! `pkill -x fah-tray` does not find them.
//!
//! Neither reaches your GPU or your client: the first looks for the GPU in an
//! empty folder, and the second finds a schedule file with a mistake, so it
//! ends before it asks the client anything.

use std::fs;
use std::process::{Command, Stdio};
use std::thread;
use std::time::Duration;

/// Runs `fah-tray <argument> <a name of this test's own>` in a home folder
/// with that name (an empty folder for the GPU, a schedule lock that no tray
/// of yours holds), and returns the name the process had and what it printed,
/// on both outputs.
fn run(argument: &str) -> (String, String, String) {
    let own_name = format!("fah-tray{argument}-{}", std::process::id());
    let home = std::env::temp_dir().join(&own_name);
    let config = home.join(".config/fah-tray");
    fs::create_dir_all(&config).unwrap();
    fs::write(config.join("schedule.toml"), "a mistake").unwrap();
    let mut child = Command::new(env!("CARGO_BIN_EXE_fah-tray"))
        .arg(argument)
        .arg(&own_name)
        .current_dir(std::env::temp_dir())
        .env("HOME", &home)
        .env_remove("XDG_CONFIG_HOME")
        .env_remove("XDG_STATE_HOME")
        .env_remove("XDG_CACHE_HOME")
        // Should it start a tray after all: not one on your desktop.
        .env("DBUS_SESSION_BUS_ADDRESS", "unix:path=/nonexistent")
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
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
    let text = |bytes: &[u8]| String::from_utf8_lossy(bytes).to_string();
    (name.to_string(), text(&output.stdout), text(&output.stderr))
}

#[test]
fn read_gpu_prints_one_reading_and_ends() {
    let (name, printed, _) = run("--read-gpu");
    assert_eq!(name, "fah-tray-gpu");
    assert_eq!(printed, "{\"Err\":\"no NVIDIA GPU found\"}\n");
}

#[test]
fn a_schedule_check_has_a_name_of_its_own() {
    let (name, _, said) = run("--run-schedule");
    assert_eq!(name, "fah-tray-sched");
    assert!(said.contains("no schedule is used"), "{said}");
}
