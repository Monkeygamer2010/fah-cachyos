//! The tray icon's own thread.
//!
//! Showing something in the tray means waiting for Plasma: ksni's `update`
//! returns only when its connection to Plasma is free, and there is no time
//! limit on that. While Plasma's panel restarts, that can take long. So the
//! main loop never does it itself: it leaves the newest view here and goes
//! on, and this thread shows it when Plasma is ready. Views that were never
//! shown because a newer one came are skipped.

use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, Condvar, Mutex, PoisonError};
use std::thread;
use std::time::Duration;

use ksni::blocking::TrayMethods;

use crate::tray::{FahTray, View};

/// How long quitting waits for the icon to go away. (It goes with the
/// process anyway.)
const GOODBYE: Duration = Duration::from_secs(3);

/// What the main loop leaves for the icon's thread.
#[derive(Default)]
struct Next {
    /// The newest view, until it is shown.
    view: Option<View>,
    quit: bool,
}

/// The main loop's end of the icon.
pub struct Icon {
    next: Arc<(Mutex<Next>, Condvar)>,
    /// Closed when the icon's thread has ended.
    ended: Receiver<()>,
}

impl Icon {
    /// Shows `tray` in Plasma's system tray. `failed` is called with the
    /// reason if that is not possible.
    pub fn start(tray: FahTray, failed: impl FnOnce(String) + Send + 'static) -> Icon {
        Icon::with(move |views| {
            // assume_sni_available(true): at login we may start before
            // Plasma's system tray is ready; wait for it instead of failing.
            let handle = match tray.assume_sni_available(true).spawn() {
                Ok(handle) => handle,
                Err(error) => return failed(error.to_string()),
            };
            while let Some(view) = views.wait() {
                handle.update(|tray| tray.view = view);
            }
            handle.shutdown().wait();
        })
    }

    /// Runs `work` on the icon's thread (a stand-in in the tests).
    fn with(work: impl FnOnce(Views) + Send + 'static) -> Icon {
        let next = Arc::new((Mutex::new(Next::default()), Condvar::new()));
        let (ending, ended): (Sender<()>, _) = mpsc::channel();
        let views = Views(next.clone());
        thread::spawn(move || {
            let _ending = ending; // Closes the channel when this thread ends.
            work(views);
        });
        Icon { next, ended }
    }

    /// Shows `view` as soon as Plasma is ready. Never waits.
    pub fn show(&self, view: View) {
        self.leave(|next| next.view = Some(view));
    }

    /// Takes the icon away; waits a moment for that.
    pub fn close(self) {
        self.leave(|next| next.quit = true);
        // Nothing is ever sent: the wait ends when the channel is closed.
        if self.ended.recv_timeout(GOODBYE) == Err(RecvTimeoutError::Timeout) {
            eprintln!("fah-tray: Plasma did not answer; the icon goes with the tray");
        }
    }

    fn leave(&self, change: impl FnOnce(&mut Next)) {
        let (next, changed) = &*self.next;
        change(&mut next.lock().unwrap_or_else(PoisonError::into_inner));
        changed.notify_one();
    }
}

/// The icon thread's end.
struct Views(Arc<(Mutex<Next>, Condvar)>);

impl Views {
    /// Waits for the next view to show; `None` when the tray quits.
    fn wait(&self) -> Option<View> {
        let (next, changed) = &*self.0;
        let mut next = next.lock().unwrap_or_else(PoisonError::into_inner);
        loop {
            if next.quit {
                return None;
            }
            if let Some(view) = next.view.take() {
                return Some(view);
            }
            next = changed.wait(next).unwrap_or_else(PoisonError::into_inner);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::state::Status;
    use crate::tray::ScheduleView;
    use std::time::Instant;

    fn view(line: &str) -> View {
        View {
            status: Status::Folding,
            lines: vec![line.to_string()],
            measuring: false,
            schedules: ScheduleView::default(),
        }
    }

    #[test]
    fn a_plasma_that_does_not_answer_holds_nobody_up_and_gets_the_newest_view() {
        let (plasma, answers) = mpsc::channel::<()>();
        let (shows, shown) = mpsc::channel();
        let icon = Icon::with(move |views| {
            while let Some(view) = views.wait() {
                shows.send(view.lines[0].clone()).unwrap();
                answers.recv().unwrap(); // Until Plasma answers.
            }
        });
        let start = Instant::now();
        icon.show(view("folding"));
        assert_eq!(shown.recv().unwrap(), "folding");
        // Plasma's panel restarts: the main loop goes on all the same.
        for second in 0..100 {
            icon.show(view(&format!("{second} s")));
        }
        assert!(start.elapsed() < Duration::from_secs(1));
        plasma.send(()).unwrap();
        assert_eq!(shown.recv().unwrap(), "99 s", "only the newest");
        plasma.send(()).unwrap();
        icon.close();
        assert!(start.elapsed() < Duration::from_secs(2), "closed at once");
    }

    #[test]
    fn quitting_does_not_wait_for_plasma_for_long() {
        let (_plasma, answers) = mpsc::channel::<()>();
        let icon = Icon::with(move |views| {
            views.wait();
            let _ = answers.recv(); // Never.
        });
        icon.show(view("folding"));
        thread::sleep(Duration::from_millis(50));
        let start = Instant::now();
        icon.close();
        let waited = start.elapsed();
        assert!((GOODBYE..GOODBYE * 2).contains(&waited), "{waited:?}");
    }
}
