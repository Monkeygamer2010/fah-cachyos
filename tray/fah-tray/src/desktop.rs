//! Runs desktop programs: the browser, notifications, systemctl and small
//! questions (kdialog). Also turns starting at login on and off.
//!
//! Each program runs on a short-lived thread of its own. Waiting for a
//! program on the main loop would freeze the tray, for example while KDE's
//! password dialog for systemctl, or a question, is open.

use std::fs;
use std::io;
use std::path::Path;
use std::process::Command;
use std::sync::mpsc::Sender;
use std::thread;

use crate::event::{Event, MenuAction, ServiceAction};
use crate::schedule::IfMissed;
use crate::scheduler::{Act, Question};
use crate::settings::BootStart;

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

// --- Questions ------------------------------------------------------------------

/// The title of every question's window.
const DIALOG_TITLE: &str = "Folding@home tray";

/// Runs kdialog with `args` and waits. `Ok(Some(output))` if the user
/// pressed OK (or Continue), `Ok(None)` for Cancel, `Err` if kdialog
/// cannot run at all.
fn kdialog(args: &[String]) -> Result<Option<String>, String> {
    match Command::new("kdialog").args(args).output() {
        Ok(output) if output.status.success() => {
            let text = String::from_utf8_lossy(&output.stdout);
            Ok(Some(text.trim_end_matches('\n').to_string()))
        }
        Ok(_) => Ok(None),
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            Err("kdialog is not installed.".to_string())
        }
        Err(error) => Err(format!("kdialog could not run: {error}.")),
    }
}

// --- Schedules ----------------------------------------------------------------

/// The answers to a question about a missed schedule: (key, button label).
/// "Apply" says what it does, since that depends on the schedule.
pub fn missed_buttons(act: Act) -> Vec<(&'static str, String)> {
    vec![
        ("apply", format!("Apply ({})", act.verb())),
        ("pause", "Pause".to_string()),
        ("finish", "Finish".to_string()),
        ("skip", "Skip".to_string()),
    ]
}

/// The choice behind an answer key.
pub fn missed_choice(key: &str) -> Option<IfMissed> {
    match key.trim() {
        "apply" => Some(IfMissed::Apply),
        "pause" => Some(IfMissed::Pause),
        "finish" => Some(IfMissed::Finish),
        "skip" => Some(IfMissed::Skip),
        _ => None,
    }
}

/// notify-send's arguments for the question: a notification with a button
/// per answer that stays until answered or closed (`--expire-time=0`).
/// `--wait` keeps notify-send running until then; it prints the key of the
/// button pressed.
pub fn missed_notification_args(question: &Question) -> Vec<String> {
    let mut args = vec![
        "--app-name=Folding@home".to_string(),
        "--icon=fah-tray-paused".to_string(),
        "--expire-time=0".to_string(),
        "--wait".to_string(),
    ];
    for (key, label) in missed_buttons(question.act) {
        args.push(format!("--action={key}={label}"));
    }
    args.push("Missed schedule".to_string());
    args.push(format!("{} What now?", question.text));
    args
}

/// kdialog's arguments for the question, for desktops whose notifications
/// cannot show buttons: a small window with a list to choose from.
pub fn missed_dialog_args(question: &Question) -> Vec<String> {
    let mut args = vec![
        "--title".to_string(),
        DIALOG_TITLE.to_string(),
        "--menu".to_string(),
        format!("{}\n\nWhat now?", question.text),
    ];
    for (key, label) in missed_buttons(question.act) {
        args.push(key.to_string());
        args.push(label);
    }
    args
}

/// True if the notification server can show buttons ("actions"). Plasma's
/// can; asking costs nothing and needs no password.
fn notifications_have_buttons() -> bool {
    let output = Command::new("busctl")
        .args([
            "--user",
            "call",
            "org.freedesktop.Notifications",
            "/org/freedesktop/Notifications",
            "org.freedesktop.Notifications",
            "GetCapabilities",
        ])
        .output();
    matches!(output, Ok(output) if String::from_utf8_lossy(&output.stdout).contains("\"actions\""))
}

/// Asks what to do about a missed schedule, on a thread of its own, and
/// sends the answer to the main loop as `Event::MissedAnswer` (`None` if
/// the question was closed without an answer).
pub fn ask_missed(question: Question, events: Sender<Event>) {
    thread::spawn(move || {
        let answer = if notifications_have_buttons() {
            Command::new("notify-send")
                .args(missed_notification_args(&question))
                .output()
                .ok()
                .map(|output| String::from_utf8_lossy(&output.stdout).to_string())
        } else {
            kdialog(&missed_dialog_args(&question)).ok().flatten()
        };
        let choice = answer.as_deref().and_then(missed_choice);
        let _ = events.send(Event::MissedAnswer {
            at: question.at,
            act: question.act,
            choice,
        });
    });
}

/// Asks `question` with kdialog, with `button` to go ahead and Cancel; on
/// yes, sends `action` to the main loop as a menu action. Used before
/// deleting a schedule ("Delete the schedule “Evenings”?").
pub fn confirm(question: String, button: &'static str, action: MenuAction, events: Sender<Event>) {
    thread::spawn(move || {
        let args = [
            "--title".to_string(),
            DIALOG_TITLE.to_string(),
            "--warningcontinuecancel".to_string(),
            question,
            "--continue-label".to_string(),
            button.to_string(),
        ];
        match kdialog(&args) {
            Ok(Some(_)) => {
                let _ = events.send(Event::Menu(action));
            }
            Ok(None) => {}
            Err(problem) => notify(
                "Cannot ask first",
                &format!("{problem} Install the kdialog package."),
                "fah-tray-error",
            ),
        }
    });
}

// --- Starting folding at boot ------------------------------------------------

/// The client's systemd service. The AUR's foldingathome package and this
/// repository's client package both install it under this name.
const CLIENT_SERVICE: &str = "fah-client.service";

/// Asks systemd whether the client starts at boot, on a thread of its own,
/// and sends the answer to the main loop as `Event::BootStart`. No password
/// is needed to ask.
pub fn read_boot_start(events: Sender<Event>) {
    thread::spawn(move || {
        let _ = events.send(Event::BootStart(boot_start_now()));
    });
}

/// Turns starting the client at boot on or off with `systemctl enable` or
/// `systemctl disable`. Neither starts nor stops the client now. Changing
/// what starts at boot needs administrator rights, so polkit asks for the
/// password (KDE shows the dialog); no rule is installed to skip it. Then
/// the new state is read and sent to the main loop; a failure (often a
/// cancelled password dialog) is shown as a notification.
pub fn change_boot_start(on: bool, events: Sender<Event>) {
    thread::spawn(move || {
        let verb = if on { "enable" } else { "disable" };
        let status = Command::new("systemctl")
            .arg(verb)
            .arg(CLIENT_SERVICE)
            .status();
        if !matches!(status, Ok(exit) if exit.success()) {
            notify(
                "Start folding at boot not changed",
                "Changing it failed or was cancelled.",
                "fah-tray-error",
            );
        }
        let _ = events.send(Event::BootStart(boot_start_now()));
    });
}

/// Runs `systemctl is-enabled fah-client.service` and reads its answer.
fn boot_start_now() -> BootStart {
    match Command::new("systemctl")
        .arg("is-enabled")
        .arg(CLIENT_SERVICE)
        .output()
    {
        // It exits with 1 for "disabled" and 4 for "not-found", so only
        // what it printed counts.
        Ok(output) => BootStart::from_systemctl(
            &String::from_utf8_lossy(&output.stdout),
            &String::from_utf8_lossy(&output.stderr),
        ),
        Err(error) => BootStart::Unavailable(format!("systemctl could not run: {error}")),
    }
}

// --- Starting at login -------------------------------------------------------

/// What we write to ~/.config/autostart/fah-tray.desktop to stop the tray
/// from starting at login. It has the same name as the package's
/// /etc/xdg/autostart/fah-tray.desktop, so it replaces that one, and
/// `Hidden=true` says "do not start". KDE's own Autostart settings page
/// does the same.
const AUTOSTART_OFF: &str = "[Desktop Entry]\nType=Application\nName=Folding@home Tray\n\
                             Exec=fah-tray\nHidden=true\n";

/// True if the tray starts at login: unless the file at `path` (in
/// ~/.config/autostart) hides the package's autostart entry.
pub fn autostart_enabled(path: &Path) -> bool {
    match fs::read_to_string(path) {
        Ok(text) => !text
            .lines()
            .any(|line| line.replace(' ', "").eq_ignore_ascii_case("hidden=true")),
        Err(_) => true,
    }
}

/// Turns starting at login on (removes our hiding file, so the package's
/// entry counts again) or off (writes AUTOSTART_OFF to `path`).
pub fn set_autostart(path: &Path, on: bool) -> io::Result<()> {
    if on {
        // A file there that does not hide the tray is someone's own: keep it.
        if !autostart_enabled(path) {
            fs::remove_file(path)?;
        }
        return Ok(());
    }
    if let Some(dir) = path.parent() {
        fs::create_dir_all(dir)?;
    }
    fs::write(path, AUTOSTART_OFF)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn asking_about_a_missed_schedule() {
        let question = Question {
            at: 0,
            act: Act::Fold,
            text: "Missed the 6:00 AM start (schedule \"Every day\"). The client is paused."
                .to_string(),
        };
        let args = missed_notification_args(&question);
        assert!(args.contains(&"--wait".to_string()));
        assert!(args.contains(&"--action=apply=Apply (fold)".to_string()));
        assert!(args.contains(&"--action=skip=Skip".to_string()));
        assert_eq!(args[args.len() - 2], "Missed schedule");
        assert!(args[args.len() - 1].ends_with("The client is paused. What now?"));
        let dialog = missed_dialog_args(&question);
        assert_eq!(dialog[2], "--menu");
        assert_eq!(&dialog[4..6], ["apply", "Apply (fold)"]);
        // The keys notify-send or kdialog print, and anything else.
        assert_eq!(missed_choice("apply\n"), Some(IfMissed::Apply));
        assert_eq!(missed_choice("skip"), Some(IfMissed::Skip));
        assert_eq!(missed_choice(""), None);
        assert_eq!(missed_choice("ask"), None);
    }

    #[test]
    fn starting_at_login() {
        let dir = std::env::temp_dir().join(format!("fah-tray-autostart-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let path = dir.join("autostart/fah-tray.desktop");
        assert!(
            autostart_enabled(&path),
            "no file: the package's entry counts"
        );

        set_autostart(&path, false).unwrap();
        assert!(!autostart_enabled(&path));
        set_autostart(&path, true).unwrap();
        assert!(autostart_enabled(&path));
        assert!(!path.exists());

        // KDE's settings page writes the same kind of file.
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, "[Desktop Entry]\nHidden = True\n").unwrap();
        assert!(!autostart_enabled(&path));
        // Someone's own file that starts something: left alone.
        fs::write(&path, "[Desktop Entry]\nExec=fah-tray\n").unwrap();
        set_autostart(&path, true).unwrap();
        assert!(path.exists());
        fs::remove_dir_all(&dir).unwrap();
    }
}
