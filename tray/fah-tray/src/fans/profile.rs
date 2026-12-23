//! The laptop's thermal profile (Quiet, Balanced, Performance…), from the
//! kernel's own file, /sys/firmware/acpi/platform_profile, which everyone may
//! read. DAMX's window, KDE's power settings, `game-performance` and the
//! laptop's own key all write it.
//!
//! On some laptops, writing a profile may make the firmware forget how the
//! fans were set, without the fan app noticing. (The one that was measured, an
//! Acer Nitro V15 ANV15-51, does not.) So, to be safe, the tray sets the fans
//! again after every write, also one that sets the profile it has already
//! (DAMX's window does that when it opens). Reading the file does not show
//! such a write, but the kernel tells whoever has the file open: `poll` then
//! says so.

use std::fs::File;
use std::io::{Read, Seek};
use std::os::fd::AsRawFd;
use std::path::{Path, PathBuf};

/// Where the kernel keeps it.
pub const PROFILE: &str = "/sys/firmware/acpi/platform_profile";

/// Watches the profile.
pub struct Watch {
    path: PathBuf,
    /// Kept open: the kernel only tells an open file.
    file: Option<File>,
    /// The profile at the last look; `None` before the first, or on a
    /// computer without profiles.
    pub now: Option<String>,
}

impl Watch {
    pub fn new(path: &Path) -> Watch {
        Watch {
            path: path.to_path_buf(),
            file: None,
            now: None,
        }
    }

    /// Reads the profile. True if it was written since the last look (never
    /// at the first look: that is only where it starts).
    pub fn look(&mut self) -> bool {
        let told = self.file.as_ref().is_some_and(was_written);
        if self.file.is_none() {
            self.file = open(&self.path);
        }
        // Read from the start each time, or the kernel does not tell again.
        let mut text = String::new();
        let read = self
            .file
            .as_mut()
            .is_some_and(|file| file.rewind().is_ok() && file.read_to_string(&mut text).is_ok());
        let new = read.then(|| text.trim().to_string());
        if new.is_none() {
            self.file = None; // Opened again at the next look.
        }
        let written = self.now.is_some() && new.is_some() && (told || new != self.now);
        self.now = new;
        written
    }
}

/// Opens the file: from now on the kernel tells of every write.
fn open(path: &Path) -> Option<File> {
    #[cfg(test)]
    tests::TOLD.set(false);
    File::open(path).ok()
}

/// True if the kernel says that the file was written since it was last read
/// ("sysfs_notify").
fn was_written(file: &File) -> bool {
    #[cfg(test)]
    if tests::TOLD.take() {
        return true;
    }
    let mut poll = libc::pollfd {
        fd: file.as_raw_fd(),
        events: libc::POLLPRI,
        revents: 0,
    };
    // SAFETY: one valid pollfd whose descriptor stays open for the call; a
    // time limit of 0 makes it return at once.
    unsafe { libc::poll(&mut poll, 1, 0) > 0 && poll.revents & libc::POLLPRI != 0 }
}

#[cfg(test)]
pub mod tests {
    use super::*;
    use crate::fans::damx::tests::tempdir::TempDir;

    thread_local! {
        /// The kernel tells of a write. A test sets it: nobody tells of a
        /// write to a plain file, as the tests have it.
        pub static TOLD: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    }

    #[test]
    fn the_same_profile_written_again_is_noticed() {
        let dir = TempDir::new();
        let path = dir.path().join("platform_profile");
        std::fs::write(&path, "performance\n").unwrap();
        let mut watch = Watch::new(&path);
        TOLD.set(true); // Before it was opened: that does not count.
        assert!(!watch.look());
        assert!(!watch.look());
        TOLD.set(true);
        assert!(watch.look());
        assert!(!watch.look(), "once");
    }

    #[test]
    fn a_changed_profile_is_noticed_once() {
        let dir = TempDir::new();
        let path = dir.path().join("platform_profile");
        let mut watch = Watch::new(&path);
        // A computer without profiles.
        assert!(!watch.look());
        assert_eq!(watch.now, None);
        std::fs::write(&path, "balanced\n").unwrap();
        assert!(!watch.look(), "the first look is only where it starts");
        assert_eq!(watch.now.as_deref(), Some("balanced"));
        assert!(!watch.look());
        std::fs::write(&path, "performance\n").unwrap();
        assert!(watch.look());
        assert!(!watch.look());
        assert_eq!(watch.now.as_deref(), Some("performance"));
    }
}
