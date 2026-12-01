//! The tray icon, its tooltip and its menu, using the ksni crate.
//!
//! ksni puts the icon in Plasma's system tray over D-Bus (the
//! StatusNotifierItem standard). It runs its own background thread; we give
//! it a `FahTray` value and later change that value through a handle (see
//! main.rs). Whenever it changes, ksni asks it again for the icon, tooltip
//! and menu by calling the methods of the `ksni::Tray` trait below.

use ksni::menu::{MenuItem, StandardItem};
use ksni::{ToolTip, Tray};
use std::sync::mpsc::Sender;

use crate::event::{Event, MenuAction};
use crate::state::Status;

/// Everything the tray displays, prepared by the main loop (app.rs).
#[derive(Debug, Clone, PartialEq)]
pub struct View {
    pub status: Status,
    /// Tooltip lines (state, progress, points per day, auto-pause).
    pub lines: Vec<String>,
}

/// The value ksni owns. Menu clicks are sent to the main loop through
/// `events`; nothing is decided here.
pub struct FahTray {
    pub view: View,
    events: Sender<Event>,
}

impl FahTray {
    /// A tray that shows "not running" until the main loop says otherwise.
    pub fn new(events: Sender<Event>) -> FahTray {
        let view = View {
            status: Status::NotRunning,
            lines: vec!["Connecting to the client...".to_string()],
        };
        FahTray { view, events }
    }
}

/// The icon file name (without .svg) for each status; the files are in
/// tray/icons/ and get installed under /usr/share/icons/hicolor/.
pub fn icon_name(status: Status) -> &'static str {
    match status {
        Status::Folding => "fah-tray-folding",
        Status::Paused => "fah-tray-paused",
        Status::Error => "fah-tray-error",
        Status::NotRunning => "fah-tray-stopped",
    }
}

/// A menu entry that sends `action` to the main loop when clicked.
fn item(label: &str, action: MenuAction) -> MenuItem<FahTray> {
    StandardItem {
        label: label.to_string(),
        // `move` gives the closure its own copy of `action`.
        activate: Box::new(move |tray: &mut FahTray| {
            let _ = tray.events.send(Event::Menu(action));
        }),
        ..Default::default()
    }
    .into()
}

/// Makes text safe to show in the tooltip, which Plasma reads as HTML.
fn escape_html(text: &str) -> String {
    text.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

impl Tray for FahTray {
    /// Left click opens the menu too, like the Windows tray.
    const MENU_ON_ACTIVATE: bool = true;

    /// A stable name for this tray item.
    fn id(&self) -> String {
        "fah-tray".to_string()
    }

    /// The name Plasma shows in its system tray settings.
    fn title(&self) -> String {
        "Folding@home".to_string()
    }

    /// The icon, chosen by status.
    fn icon_name(&self) -> String {
        icon_name(self.view.status).to_string()
    }

    /// The hover text: a title and one line per entry in the view.
    fn tool_tip(&self) -> ToolTip {
        let lines: Vec<String> = self
            .view
            .lines
            .iter()
            .map(|line| escape_html(line))
            .collect();
        ToolTip {
            title: "Folding@home".to_string(),
            description: lines.join("<br>"),
            icon_name: icon_name(self.view.status).to_string(),
            ..Default::default()
        }
    }

    /// The menu: the Windows tray's items plus Finish, and two ways to quit.
    /// While the client is not running, "Start folding" replaces the
    /// folding controls.
    fn menu(&self) -> Vec<MenuItem<Self>> {
        let running = self.view.status != Status::NotRunning;
        let mut menu = vec![
            item("Web Control", MenuAction::WebControl),
            MenuItem::Separator,
        ];
        if running {
            menu.push(item("Fold", MenuAction::Fold));
            menu.push(item("Pause", MenuAction::Pause));
            menu.push(item("Finish", MenuAction::Finish));
        } else {
            menu.push(item("Start folding", MenuAction::StartFolding));
        }
        menu.push(MenuItem::Separator);
        menu.push(item("About", MenuAction::About));
        menu.push(MenuItem::Separator);
        if running {
            menu.push(item("Quit and stop folding", MenuAction::QuitAndStop));
        }
        menu.push(item("Close tray only", MenuAction::CloseTray));
        menu
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc;

    /// The labels of a menu, with "---" for separators.
    fn labels(menu: &[MenuItem<FahTray>]) -> Vec<String> {
        menu.iter()
            .map(|entry| match entry {
                MenuItem::Standard(standard) => standard.label.clone(),
                MenuItem::Separator => "---".to_string(),
                _ => "?".to_string(),
            })
            .collect()
    }

    #[test]
    fn menu_while_running_and_stopped() {
        let (sender, _receiver) = mpsc::channel();
        let mut tray = FahTray::new(sender);
        tray.view.status = Status::Folding;
        assert_eq!(
            labels(&tray.menu()),
            [
                "Web Control",
                "---",
                "Fold",
                "Pause",
                "Finish",
                "---",
                "About",
                "---",
                "Quit and stop folding",
                "Close tray only"
            ]
        );
        tray.view.status = Status::NotRunning;
        assert_eq!(
            labels(&tray.menu()),
            [
                "Web Control",
                "---",
                "Start folding",
                "---",
                "About",
                "---",
                "Close tray only"
            ]
        );
    }

    #[test]
    fn clicking_sends_the_action() {
        let (sender, receiver) = mpsc::channel();
        let mut tray = FahTray::new(sender);
        tray.view.status = Status::Paused;
        let menu = tray.menu();
        let MenuItem::Standard(fold) = &menu[2] else {
            panic!("expected Fold")
        };
        (fold.activate)(&mut tray);
        assert!(matches!(
            receiver.try_recv(),
            Ok(Event::Menu(MenuAction::Fold))
        ));
    }

    #[test]
    fn tooltip_is_escaped() {
        let (sender, _receiver) = mpsc::channel();
        let mut tray = FahTray::new(sender);
        tray.view.lines = vec![
            "Folding".to_string(),
            "Auto-paused: <game> & co".to_string(),
        ];
        assert_eq!(
            tray.tool_tip().description,
            "Folding<br>Auto-paused: &lt;game&gt; &amp; co"
        );
    }
}
