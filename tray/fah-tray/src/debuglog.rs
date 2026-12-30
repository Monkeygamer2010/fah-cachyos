//! An optional log of what the tray sees and does (auto-pause, schedules,
//! fans, settings), for finding out why something did or did not happen.
//! Off unless "Debug log" is ticked in the settings window (`debug = true`
//! in the config file).
//!
//! It is written to `~/.local/state/fah-tray/debug.log` (see
//! `config::Paths`). Once it is bigger than MAX_SIZE it is renamed to
//! `debug.log.old` (replacing the previous one) and a new log is started, so
//! the two never take more than about 2 MB.
//!
//! Each line starts with the time in UTC, then says what happened, e.g.
//!
//! ```text
//! 2026-12-02 14:03:07 UTC  GPU above 8%: hl2_linux 34%
//! 2026-12-02 14:03:12 UTC  pausing: hl2_linux used the GPU for 5 s
//! ```
//!
//! It holds program names and busy percentages, resource group names and
//! what the tray did; nothing else about you or the computer.
//!
//! "Delete debug log…" in the settings window deletes both files (`delete`
//! below), and nothing else.

use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

/// Start a new log once the current one is bigger than this (in bytes).
const MAX_SIZE: u64 = 1_000_000;

/// The log's file name in the state directory, and the older copy's.
pub const LOG_NAME: &str = "debug.log";
pub const OLD_NAME: &str = "debug.log.old";

/// Where to write, or nowhere.
pub struct DebugLog {
    /// `None` when the log is off.
    path: Option<PathBuf>,
}

impl DebugLog {
    /// A log in `state_dir` if `enabled`, otherwise one that writes nothing.
    pub fn new(state_dir: Option<PathBuf>, enabled: bool) -> DebugLog {
        let path = match state_dir {
            Some(dir) if enabled => Some(dir.join(LOG_NAME)),
            _ => None,
        };
        DebugLog { path }
    }

    /// Adds one line. Problems (a full disk, say) are ignored: the log must
    /// never get in the way of the tray.
    pub fn write(&self, message: &str) {
        self.try_write(message);
    }

    /// `write`, saying whether the line was written (false while the log
    /// is off).
    pub fn try_write(&self, message: &str) -> bool {
        let Some(path) = &self.path else {
            return false;
        };
        if let Some(dir) = path.parent() {
            let _ = fs::create_dir_all(dir);
        }
        // Too big: keep it as debug.log.old and start a new one.
        if fs::metadata(path).is_ok_and(|info| info.len() > MAX_SIZE) {
            let _ = fs::rename(path, path.with_file_name(OLD_NAME));
        }
        let file = OpenOptions::new().create(true).append(true).open(path);
        let Ok(mut file) = file else {
            return false;
        };
        let seconds = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |time| time.as_secs());
        writeln!(file, "{} UTC  {message}", utc_time(seconds)).is_ok()
    }
}

/// True if there is a debug log (or its older copy) in `state_dir`.
pub fn exists(state_dir: &Path) -> bool {
    [LOG_NAME, OLD_NAME]
        .iter()
        .any(|name| state_dir.join(name).exists())
}

/// What `delete` did: the files deleted, and what went wrong with the
/// others, if anything.
#[derive(Debug, PartialEq, Eq)]
pub struct Deleted {
    pub names: Vec<&'static str>,
    pub problem: Option<String>,
}

/// Deletes the debug log and its older copy in `state_dir`, and nothing
/// else. Says which files were deleted (none if there were none), and what
/// went wrong with one that could not be. A file that is a link is removed
/// as a link: what it points to is not touched.
pub fn delete(state_dir: &Path) -> Deleted {
    let mut deleted = Deleted {
        names: Vec::new(),
        problem: None,
    };
    for name in [LOG_NAME, OLD_NAME] {
        let path = state_dir.join(name);
        match fs::remove_file(&path) {
            Ok(()) => deleted.names.push(name),
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => {
                deleted.problem = Some(format!("{}: {error}", path.display()));
                break;
            }
        }
    }
    deleted
}

/// The log to open: the current one, or else the older copy.
pub fn to_open(state_dir: &Path) -> std::path::PathBuf {
    let log = state_dir.join(LOG_NAME);
    let old = state_dir.join(OLD_NAME);
    if !log.exists() && old.exists() {
        old
    } else {
        log
    }
}

/// Seconds since 1970 as "YYYY-MM-DD hh:mm:ss" in UTC.
///
/// The standard library cannot format dates, and the tray uses no date
/// crate for this one line. The day count is turned into a date with Howard
/// Hinnant's well-known "civil from days" method: it counts in 400-year
/// eras (each exactly 146097 days) of years that start on 1 March, so that
/// the leap day is the last day of a year.
pub fn utc_time(seconds: u64) -> String {
    let days = (seconds / 86_400) as i64;
    let rest = seconds % 86_400;
    let (hour, minute, second) = (rest / 3600, rest % 3600 / 60, rest % 60);

    let z = days + 719_468; // days since 0000-03-01
    let era = z.div_euclid(146_097);
    let day_of_era = z - era * 146_097; // 0..=146096
    let year_of_era =
        (day_of_era - day_of_era / 1460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let month_from_march = (5 * day_of_year + 2) / 153; // 0 = March
    let day = day_of_year - (153 * month_from_march + 2) / 5 + 1;
    let month = if month_from_march < 10 {
        month_from_march + 3
    } else {
        month_from_march - 9
    };
    let year = year_of_era + era * 400 + i64::from(month <= 2);
    format!("{year:04}-{month:02}-{day:02} {hour:02}:{minute:02}:{second:02}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dates() {
        assert_eq!(utc_time(0), "1970-01-01 00:00:00");
        assert_eq!(utc_time(951_782_400), "2000-02-29 00:00:00");
        assert_eq!(utc_time(1_764_560_000), "2025-12-01 03:33:20");
        assert_eq!(utc_time(4_102_444_799), "2099-12-31 23:59:59");
    }

    #[test]
    fn off_writes_nothing_and_on_keeps_the_size_down() {
        let dir = std::env::temp_dir().join(format!("fah-tray-debuglog-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        DebugLog::new(Some(dir.clone()), false).write("not written");
        assert!(!dir.exists());

        let log = DebugLog::new(Some(dir.clone()), true);
        log.write("first line");
        let text = fs::read_to_string(dir.join("debug.log")).unwrap();
        assert!(text.ends_with(" UTC  first line\n"), "{text}");

        // Past MAX_SIZE the log moves to debug.log.old.
        fs::write(dir.join("debug.log"), vec![b'x'; MAX_SIZE as usize + 1]).unwrap();
        log.write("new log");
        let old = fs::metadata(dir.join("debug.log.old")).unwrap().len();
        assert_eq!(old, MAX_SIZE + 1);
        let text = fs::read_to_string(dir.join("debug.log")).unwrap();
        assert_eq!(text.lines().count(), 1);
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_line_that_cannot_be_written_says_so() {
        let dir = std::env::temp_dir().join(format!(
            "fah-tray-debuglog-unwritable-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        // The state "folder" is a file: no log can be made in it.
        fs::write(dir.join("state"), "a file").unwrap();
        assert!(!DebugLog::new(Some(dir.join("state")), true).try_write("lost"));
        assert!(DebugLog::new(Some(dir.join("ok")), true).try_write("kept"));
        assert!(!DebugLog::new(Some(dir.join("off")), false).try_write("off"));
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn deleting_removes_the_log_and_its_older_copy_only() {
        let dir =
            std::env::temp_dir().join(format!("fah-tray-debuglog-delete-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        // Nothing there yet.
        assert!(!exists(&dir));
        assert_eq!(delete(&dir).names, Vec::<&str>::new());

        for name in [
            LOG_NAME,
            OLD_NAME,
            "pause.json",
            "debug.log.bak",
            "fan-memory.json",
        ] {
            fs::write(dir.join(name), "x").unwrap();
        }
        assert!(exists(&dir));
        assert_eq!(
            delete(&dir),
            Deleted {
                names: vec![LOG_NAME, OLD_NAME],
                problem: None
            }
        );
        assert!(!exists(&dir));
        let mut left: Vec<String> = fs::read_dir(&dir)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().to_string())
            .collect();
        left.sort();
        assert_eq!(left, ["debug.log.bak", "fan-memory.json", "pause.json"]);

        // A log that is a link: the link goes, the file it points to stays.
        let elsewhere = dir.join("elsewhere.txt");
        fs::write(&elsewhere, "keep me").unwrap();
        std::os::unix::fs::symlink(&elsewhere, dir.join(LOG_NAME)).unwrap();
        assert_eq!(delete(&dir).names, vec![LOG_NAME]);
        assert_eq!(fs::read_to_string(&elsewhere).unwrap(), "keep me");

        // On, a new log starts with the next line.
        let log = DebugLog::new(Some(dir.clone()), true);
        log.write("a new log starts here");
        let text = fs::read_to_string(dir.join(LOG_NAME)).unwrap();
        assert_eq!(text.lines().count(), 1);
        fs::remove_dir_all(&dir).unwrap();
    }
}
