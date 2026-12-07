//! fah-tray: a KDE Plasma system tray icon for the Folding@home client.
//!
//! This file only wires the parts together. Start reading here, then follow
//! ../../LEARNING.md (tray/LEARNING.md) for the order of the other files.
//!
//! Threads and channels:
//!
//! ```text
//!   client.rs  (WebSocket) --+
//!   gpu.rs     (GPU monitor) +--> Event channel --> main loop (app.rs) --> tray (tray.rs)
//!   tray.rs    (menu clicks) +                         |  |
//!   desktop.rs (systemctl)   +                         |  +--> Command channel --> client.rs
//!   editor.rs  (schedules)  -+                         |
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
mod gpu;
mod localtime;
mod pause_file;
mod schedule;
mod scheduler;
mod settings;
mod state;
mod timetable;
mod tray;

use ksni::blocking::TrayMethods;
use std::os::linux::net::SocketAddrExt;
use std::os::unix::fs::MetadataExt;
use std::os::unix::net::{SocketAddr, UnixListener};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::thread;
use std::time::Duration;

use crate::app::{App, Flow, GpuMonitor};
use crate::config::Paths;
use crate::event::Event;
use crate::tray::FahTray;

/// Starts everything and runs the main loop until the user quits.
fn main() {
    // Keep the lock alive (by holding `_lock`) until main returns.
    let Some(_lock) = single_instance_lock() else {
        eprintln!("fah-tray is already running");
        return;
    };

    // Show times the way the language setting writes them (12- or 24-hour,
    // see localtime::Clock). Only the time format is taken from it.
    // SAFETY: setlocale changes settings that the C library's functions
    // read. It is called before any other thread starts, so nothing reads
    // them at the same time.
    unsafe { libc::setlocale(libc::LC_TIME, c"".as_ptr()) };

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

    // The GPU monitor thread is started by the main loop (App::new, or when
    // auto-pause is turned on in the Settings menu), and only if there is an
    // NVIDIA GPU to watch.
    let gpu = if gpu::nvidia_gpu_present() {
        GpuMonitor::NotStarted
    } else {
        GpuMonitor::NoNvidiaGpu
    };

    // The tray icon. assume_sni_available(true): at login we may start
    // before Plasma's system tray is ready; wait for it instead of failing.
    let tray = FahTray::new(event_sender.clone());
    let handle = match tray.assume_sni_available(true).spawn() {
        Ok(handle) => handle,
        Err(error) => {
            eprintln!("fah-tray: cannot create the tray icon: {error}");
            std::process::exit(1);
        }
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
        let flow = app.handle(event);
        // Only bother the tray (and Plasma) when something changed.
        let view = app.view();
        if shown.as_ref() != Some(&view) {
            shown = Some(view.clone());
            handle.update(|tray| tray.view = view);
        }
        if flow == Flow::Quit {
            break;
        }
    }
    app.finish();

    handle.shutdown().wait();
}

/// Makes sure only one fah-tray runs per user (autostart plus a click on
/// the menu entry would otherwise give two icons).
///
/// It claims a name in Linux's "abstract" socket namespace, which needs no
/// file and is released automatically when the process exits. Returns
/// `None` if another fah-tray holds the name.
fn single_instance_lock() -> Option<UnixListener> {
    // The user id, from the owner of /proc/self (this process). Unlike $USER
    // it is always set, and two users never share it.
    let uid = std::fs::metadata("/proc/self").ok()?.uid();
    let name = format!("fah-tray-{uid}");
    let address = SocketAddr::from_abstract_name(name.as_bytes()).ok()?;
    // A tray that was just told to quit (`pkill -x fah-tray` and a new one
    // started right after) can hold the name a moment longer. Try for up to
    // 2 seconds before deciding that another tray is running.
    for _ in 0..20 {
        if let Ok(listener) = UnixListener::bind_addr(&address) {
            return Some(listener);
        }
        thread::sleep(Duration::from_millis(100));
    }
    None
}
