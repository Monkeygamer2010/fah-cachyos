//! Runs desktop programs: the browser, notifications, systemctl and the
//! settings dialogs (kdialog). Also turns starting at login on and off.
//!
//! Each program runs on a short-lived thread of its own. Waiting for a
//! program on the main loop would freeze the tray, for example while KDE's
//! password dialog for systemctl, or a settings dialog, is open.

use std::fs;
use std::io;
use std::path::Path;
use std::process::Command;
use std::sync::mpsc::Sender;
use std::thread;

use crate::config::Config;
use crate::event::{Event, MenuAction, ServiceAction};
use crate::settings::{self, BootStart, Change, Number};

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

// --- Settings dialogs --------------------------------------------------------

/// The title of every dialog window.
const DIALOG_TITLE: &str = "Folding@home tray";

/// A question for the user, asked in a dialog window.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Dialog {
    /// An exact value for a number setting; the current value is filled in.
    Number(Number, u64),
    /// The name of a program for the ignore list.
    ProgramName,
    /// Whether to reset every setting to its default.
    Reset,
}

/// Asks `dialog` with kdialog, on a thread of its own, and sends a valid
/// answer back to the main loop as a settings change. If what was typed is
/// not valid, a second window says what is wrong and the question is asked
/// again; Cancel ends it. Without kdialog, a notification says so.
pub fn ask(dialog: Dialog, events: Sender<Event>) {
    thread::spawn(move || match answer(&dialog) {
        Ok(Some(change)) => {
            let _ = events.send(Event::Menu(MenuAction::Change(change)));
        }
        Ok(None) => {} // cancelled
        Err(problem) => notify(
            "Cannot show the settings dialog",
            &format!("{problem} Install the kdialog package, or edit the settings file instead."),
            "fah-tray-error",
        ),
    });
}

/// Runs kdialog until it has a valid answer (`Some`), the user cancels
/// (`None`), or kdialog cannot run (`Err`).
fn answer(dialog: &Dialog) -> Result<Option<Change>, String> {
    if *dialog == Dialog::Reset {
        let pressed = kdialog(&reset_args())?;
        return Ok(pressed.map(|_| Change::ResetToDefaults));
    }
    let mut text = match dialog {
        Dialog::Number(_, current) => current.to_string(),
        _ => String::new(),
    };
    loop {
        let Some(typed) = kdialog(&input_args(dialog, &text))? else {
            return Ok(None);
        };
        match check(dialog, &typed) {
            Ok(change) => return Ok(Some(change)),
            Err(problem) => {
                kdialog(&[
                    "--title".to_string(),
                    DIALOG_TITLE.to_string(),
                    "--sorry".to_string(),
                    problem,
                ])?;
                text = typed; // ask again, with what was typed filled in
            }
        }
    }
}

/// Checks an answer typed into `dialog` (settings.rs has the rules).
pub fn check(dialog: &Dialog, typed: &str) -> Result<Change, String> {
    match dialog {
        Dialog::Number(number, _) => number
            .check(typed)
            .map(|value| Change::Number(*number, value)),
        Dialog::ProgramName => settings::check_program_name(typed).map(Change::AddIgnored),
        Dialog::Reset => Ok(Change::ResetToDefaults),
    }
}

/// kdialog's arguments for a question with a text field holding `text`.
/// The window shows the setting's name and description and what to type.
/// (Plain words only: kdialog takes text in angle brackets for HTML.)
pub fn input_args(dialog: &Dialog, text: &str) -> Vec<String> {
    let question = match dialog {
        Dialog::Number(number, _) => {
            let (min, max) = number.range();
            format!(
                "{}\n\n{}\n\nA whole number from {min} to {max} ({}).",
                number.name(),
                number.description(),
                number.unit_words()
            )
        }
        _ => format!(
            "{}\n\n{}\n\nThe name of a program to add, as the command \
             ps -o comm= -p PID shows it (at most 15 characters).",
            settings::IGNORE_NAME,
            settings::IGNORE_DESCRIPTION
        ),
    };
    vec![
        "--title".to_string(),
        DIALOG_TITLE.to_string(),
        "--inputbox".to_string(),
        question,
        text.to_string(),
    ]
}

/// kdialog's arguments for "Reset to defaults?", listing the defaults.
pub fn reset_args() -> Vec<String> {
    let defaults = Config::default();
    let numbers: Vec<String> = Number::ALL
        .iter()
        .map(|number| format!("{} {}", number.name(), number.show(number.get(&defaults))))
        .collect();
    let question = format!(
        "Reset all settings to their defaults?\n\nAuto-pause on, {}, no ignored programs, \
         pause/resume notifications on, debug log off. Starting at login is not changed.",
        numbers.join(", ")
    );
    vec![
        "--title".to_string(),
        DIALOG_TITLE.to_string(),
        "--warningcontinuecancel".to_string(),
        question,
        "--continue-label".to_string(),
        "Reset".to_string(),
    ]
}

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
    fn dialog_answers_are_checked() {
        let threshold = Dialog::Number(Number::Threshold, 8);
        assert_eq!(
            check(&threshold, "12"),
            Ok(Change::Number(Number::Threshold, 12))
        );
        assert!(check(&threshold, "101").is_err());
        assert_eq!(
            check(&Dialog::ProgramName, " obs* "),
            Ok(Change::AddIgnored("obs*".to_string()))
        );
        assert!(check(&Dialog::ProgramName, "").is_err());
    }

    #[test]
    fn dialogs_explain_the_setting() {
        let args = input_args(&Dialog::Number(Number::Sustain, 5), "5");
        assert_eq!(args[2], "--inputbox");
        assert!(args[3].starts_with("Pause after\n\nHow long a program must stay"));
        assert!(args[3].ends_with("A whole number from 1 to 60 (seconds)."));
        assert_eq!(args[4], "5");
        assert!(!input_args(&Dialog::ProgramName, "").join(" ").contains('<'));

        let reset = reset_args().join(" ");
        assert!(
            reset.contains("GPU threshold 8%, Pause after 5 s, Resume after 30 s"),
            "{reset}"
        );
        assert!(reset.contains("--continue-label Reset"));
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
