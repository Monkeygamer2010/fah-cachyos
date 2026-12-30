//! `--run-schedule` with a mistake in the schedule file: it ends before it
//! asks the client anything, still puts the fans back (here with a command of
//! your own that fails), and keeps its notice beside the earlier ones. It has
//! a schedule lock of its own, so a tray of yours that runs does not matter.

use std::fs;
use std::process::Command;

#[test]
fn a_mistake_in_the_schedule_file_still_puts_the_fans_back_and_keeps_every_notice() {
    // A folder's name can have spaces and quotes in it.
    let own_name = format!("fah-tray 'logged' \"out\" {}", std::process::id());
    let home = std::env::temp_dir().join(&own_name);
    let (config, state) = (
        home.join(".config/fah-tray"),
        home.join(".local/state/fah-tray"),
    );
    fs::create_dir_all(&config).unwrap();
    fs::create_dir_all(&state).unwrap();
    fs::write(config.join("schedule.toml"), "a mistake").unwrap();
    let down = r#"touch "$HOME/tried"; false"#;
    fs::write(
        config.join("config.toml"),
        format!("fan_app = 'custom'\nfan_command_up = 'true'\nfan_command_down = '{down}'\n"),
    )
    .unwrap();
    // Two tries failed before: the third one tells you.
    let restore = serde_json::json!({
        "app": "custom", "to": "auto", "only_if": null, "attempts": 2,
        "next_try": 0, "told": false, "problem": null,
        "custom": {"up": "true", "down": down, "read": ""},
    });
    fs::write(
        state.join("fan-state.json"),
        serde_json::json!({ "restore": restore }).to_string(),
    )
    .unwrap();
    fs::write(
        state.join("schedule-state.json"),
        r#"{"reports": ["earlier"]}"#,
    )
    .unwrap();
    let run = Command::new(env!("CARGO_BIN_EXE_fah-tray"))
        .args(["--run-schedule", &own_name])
        .env("HOME", &home)
        .env_remove("XDG_CONFIG_HOME")
        .env_remove("XDG_STATE_HOME")
        .env_remove("XDG_CACHE_HOME")
        .env("DBUS_SESSION_BUS_ADDRESS", "unix:path=/nonexistent")
        .output()
        .unwrap();
    let said = String::from_utf8_lossy(&run.stderr).to_string();
    let tried = home.join("tried").exists();
    let memory = fs::read_to_string(state.join("schedule-state.json")).unwrap();
    let _ = fs::remove_dir_all(&home);
    assert_eq!(run.status.code(), Some(1), "{said}");
    assert!(tried, "{said}");
    let memory: serde_json::Value = serde_json::from_str(&memory).unwrap();
    let reports = memory["reports"].as_array().unwrap();
    assert_eq!(reports.len(), 2, "{reports:?}");
    assert_eq!(reports[0], "earlier");
    assert!(
        reports[1]
            .as_str()
            .unwrap()
            .starts_with("Fans not put back")
    );
}
