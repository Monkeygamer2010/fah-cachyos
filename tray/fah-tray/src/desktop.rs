//! Runs desktop programs: the browser, notifications and systemctl.
//!
//! Each one runs on a short-lived thread of its own. Waiting for a program
//! on the main loop would freeze the tray, for example while KDE's password
//! dialog for systemctl is open.

use std::process::Command;
use std::sync::mpsc::Sender;
use std::thread;

use crate::event::{Event, ServiceAction};

/// Name of the systemd service that runs the client (see client/).
const SERVICE: &str = "fah-client";

/// Opens `url` in the default browser with xdg-open.
pub fn open_url(url: &str) {
    run_in_background("xdg-open", vec![url.to_string()]);
}

/// Shows a desktop notification (KDE shows it as a popup) with notify-send.
/// `icon` is an icon name such as "fah-tray-paused".
pub fn notify(title: &str, body: &str, icon: &str) {
    let args = vec![
        "--app-name=Folding@home".to_string(),
        format!("--icon={icon}"),
        title.to_string(),
        body.to_string(),
    ];
    run_in_background("notify-send", args);
}

/// Runs `systemctl start|stop fah-client` and reports the result to the main
/// loop as an `Event::ServiceDone`.
///
/// Starting and stopping a system service needs administrator rights.
/// systemctl asks polkit, and polkit shows KDE's password dialog. We add no
/// rule that skips the password.
pub fn systemctl(action: ServiceAction, events: Sender<Event>) {
    thread::spawn(move || {
        let status = Command::new("systemctl")
            .arg(action.as_str())
            .arg(SERVICE)
            .status();
        let success = matches!(status, Ok(exit) if exit.success());
        // If the main loop is gone there is nobody to tell; ignore the error.
        let _ = events.send(Event::ServiceDone { action, success });
    });
}

/// Starts `program` on a new thread and waits for it there, so it never
/// blocks the caller and does not linger as a zombie process.
fn run_in_background(program: &'static str, args: Vec<String>) {
    thread::spawn(move || {
        if let Err(error) = Command::new(program).args(&args).status() {
            eprintln!("fah-tray: could not run {program}: {error}");
        }
    });
}
