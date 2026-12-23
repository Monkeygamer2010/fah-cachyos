//! fah-tray: a KDE Plasma system tray icon for the Folding@home client.
//!
//! This file only wires the parts together. Start reading here, then follow
//! ../../LEARNING.md (tray/LEARNING.md) for the order of the other files.
//!
//! Threads and channels:
//!
//! ```text
//!   client.rs  (WebSocket) --+
//!   gpu.rs     (GPU monitor) +--> Event channel --> main loop (app.rs) --> icon.rs --> tray.rs
//!   tray.rs    (menu clicks) +                         |  |
//!   desktop.rs (systemctl)   +                         |  +--> Command channel --> client.rs
//!   editor.rs  (schedules)   +                         |  |
//!   settings_window.rs       +                         |  +--> fan channel (ToFans) --> fans/worker.rs
//!   fans/worker.rs (fans)   -+                         |  +--> state file --> settings_window.rs
//!                                                      +-----> GPU control (on/off) --> gpu.rs
//! ```

mod app;
mod autopause;
mod causes;
mod client;
mod config;
mod debuglog;
mod desktop;
mod editor;
mod event;
mod fans;
mod gpu;
mod icon;
mod localtime;
mod pause_file;
mod quit_signals;
mod runner;
mod schedule;
mod scheduler;
mod settings;
mod settings_window;
mod state;
mod timetable;
mod tray;
mod waits;

use std::ffi::CStr;
use std::os::unix::net::UnixListener;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::thread;
use std::time::{Duration, Instant};

use crate::app::{App, Flow, GpuMonitor};
use crate::config::Paths;
use crate::event::{Event, MenuAction};
use crate::icon::Icon;
use crate::tray::FahTray;

/// The main loop writes a line in the debug log when one event kept it busy
/// for longer: the fans hear nothing new meanwhile.
const SLOW_PASS: Duration = Duration::from_secs(2);

/// Starts everything and runs the main loop until the user quits.
fn main() {
    // Show times the way the language setting writes them (12- or 24-hour,
    // see localtime::Clock). Only the time format is taken from it.
    // SAFETY: setlocale changes settings that the C library's functions
    // read. It is called before any other thread starts, so nothing reads
    // them at the same time.
    unsafe { libc::setlocale(libc::LC_TIME, c"".as_ptr()) };

    match std::env::args().nth(1).as_deref() {
        // `fah-tray --run-schedule`: one check of the schedules, started
        // every minute by a systemd timer while you are logged out
        // (runner.rs).
        Some("--run-schedule") => {
            rename_this_process(c"fah-tray-sched");
            std::process::exit(runner::run(std::env::args().nth(2)));
        }
        // `fah-tray --read-gpu`: one reading of the GPU, by the tray's helper
        // process (gpu.rs), so that NVIDIA's library never runs in the tray.
        Some(gpu::HELPER_ARG) => {
            rename_this_process(gpu::HELPER_NAME);
            return gpu::helper_main(std::env::args().nth(2));
        }
        _ => {}
    }

    // Keep the lock alive (by holding `_lock`) until main returns.
    let Some(_lock) = single_instance_lock("fah-tray") else {
        eprintln!("fah-tray is already running");
        return;
    };

    let paths = Paths::for_this_user();
    let (config, config_problem) = config::load(paths.config_file.as_deref());

    // Two channels here, and a third for the GPU monitor (app.rs). Many
    // senders, one receiver each:
    //  events:   everything -> main loop
    //  commands: main loop  -> WebSocket thread
    let (event_sender, event_receiver) = mpsc::channel::<Event>();
    let (command_sender, command_receiver) = mpsc::channel::<client::Command>();

    // The WebSocket thread. `move` hands the sender and receiver over to it.
    let sender = event_sender.clone();
    thread::spawn(move || client::run(sender, command_receiver));

    // Quit cleanly on SIGTERM (logout, shutdown), SIGINT and SIGHUP, so the
    // fans are put back first: they become "Close tray" (quit_signals.rs).
    if let Err(error) = quit_signals::close_on_quit_signals(event_sender.clone()) {
        eprintln!("fah-tray: cannot handle quit signals: {error}");
    }

    // The GPU monitor thread is started by the main loop (App::new, or when
    // auto-pause is turned on in the settings window), and only if there is an
    // NVIDIA GPU to watch.
    let gpu = if gpu::nvidia_gpu_present() {
        GpuMonitor::NotStarted
    } else {
        GpuMonitor::NoNvidiaGpu
    };

    // The tray icon, on its own thread (icon.rs). Without it the tray is of
    // no use: it quits, putting the fans back first.
    let no_icon = Arc::new(AtomicBool::new(false));
    let icon = {
        let (events, no_icon) = (event_sender.clone(), no_icon.clone());
        Icon::start(FahTray::new(event_sender.clone()), move |error| {
            eprintln!("fah-tray: cannot create the tray icon: {error}");
            no_icon.store(true, Ordering::Relaxed);
            let _ = events.send(Event::Menu(MenuAction::CloseTray));
        })
    };

    // The main loop: handle one event at a time, then show the result. If
    // nothing happens for a second, handle a Tick instead.
    let mut app = App::new(config, command_sender, event_sender, gpu, paths);
    app.set_config_problem(config_problem);
    let mut shown = None;
    loop {
        let event = match event_receiver.recv_timeout(Duration::from_secs(1)) {
            Ok(event) => event,
            Err(RecvTimeoutError::Timeout) => Event::Tick,
            Err(RecvTimeoutError::Disconnected) => break,
        };
        let (name, start) = (event.name(), Instant::now());
        let flow = app.handle(event);
        // Only bother the tray (and Plasma) when something changed.
        let view = app.view();
        if shown.as_ref() != Some(&view) {
            shown = Some(view.clone());
            icon.show(view);
        }
        if start.elapsed() > SLOW_PASS {
            app.note_slow_pass(&name, start.elapsed());
        }
        if flow == Flow::Quit {
            break;
        }
    }
    app.finish();
    icon.close();
    if no_icon.load(Ordering::Relaxed) {
        std::process::exit(1);
    }
}

/// Gives this process another name than "fah-tray", so that `pkill -x
/// fah-tray` and `pgrep -x fah-tray` find only the tray.
fn rename_this_process(name: &CStr) {
    // SAFETY: PR_SET_NAME copies at most 16 bytes of `name`, which ends in a
    // zero byte.
    unsafe { libc::prctl(libc::PR_SET_NAME, name.as_ptr()) };
}

/// Makes sure only one fah-tray runs per user (autostart plus a click on
/// the menu entry would otherwise give two icons).
///
/// It claims a name in Linux's "abstract" socket namespace, which needs no
/// file and is released automatically when the process exits. Returns
/// `None` if another fah-tray holds the name.
fn single_instance_lock(name: &str) -> Option<UnixListener> {
    // A tray that was just told to quit (`pkill -x fah-tray` and a new one
    // started right after) keeps the name while it puts the fans back. Wait
    // longer than that takes before deciding that another tray is running.
    let give_up = Instant::now() + app::FAN_QUIT_WAIT + Duration::from_secs(5);
    loop {
        let lock = runner::claim(name);
        if lock.is_some() || Instant::now() >= give_up {
            return lock;
        }
        thread::sleep(Duration::from_millis(100));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_new_tray_waits_for_one_that_is_putting_the_fans_back() {
        let name = format!("fah-tray-lock-test-{}", std::process::id());
        let quitting = runner::claim(&name).unwrap();
        thread::spawn(move || {
            thread::sleep(Duration::from_secs(3));
            drop(quitting);
        });
        assert!(single_instance_lock(&name).is_some());
    }
}
