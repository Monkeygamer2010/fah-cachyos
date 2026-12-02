//! Remembers a pause that auto-pause made, in a small file, so that the next
//! run of the tray can still resume it.
//!
//! Without the file, a tray that is restarted (or crashes, or the computer
//! reboots) while it holds a pause finds a paused client, and following the
//! rule "never undo a pause the user made" it leaves it paused for good.
//!
//! The file is `~/.local/state/fah-tray/pause.json` (see
//! `config::state_dir`). It looks like this:
//!
//! ```json
//! {
//!   "paused_at": 1764560000,
//!   "programs": ["hl2_linux"],
//!   "groups": [
//!     {"name": "", "finishing": false, "units": [{"number": 1, "run_time": 18}]}
//!   ]
//! }
//! ```
//!
//! app.rs writes it when auto-pause pauses, keeps it up to date while the
//! pause lasts, and deletes it once folding has resumed, or when you pause
//! or fold yourself. A new tray takes a group over only if the client still
//! shows it paused and none of its work units has run since (`ran_since` in
//! app.rs). The client adds to a unit's run time whenever the unit stops
//! running, so if someone folded and paused that group again while no tray
//! was running, a run time has grown and the pause is left alone.

use serde::{Deserialize, Serialize};
use std::fs;
use std::io;
use std::path::Path;

/// Everything the file holds.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SavedPause {
    /// When the pause was made, in seconds since 1970 (for people reading
    /// the file and for the debug log).
    pub paused_at: u64,
    /// The programs that caused the pause (they keep it going, see
    /// autopause.rs).
    pub programs: Vec<String>,
    pub groups: Vec<SavedGroup>,
}

/// One resource group that auto-pause paused.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SavedGroup {
    pub name: String,
    /// It was set to "finish", which pausing clears; set it again on resume.
    pub finishing: bool,
    /// The group's work units, to see whether anything ran since.
    pub units: Vec<SavedUnit>,
}

/// One work unit, by the client's own number for it ("number" in the
/// client's state, 1, 2, 3...), and how long it has run in seconds.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SavedUnit {
    pub number: u64,
    pub run_time: u64,
}

/// Reads the file. `None` if there is none, or if it cannot be read (then
/// it is ignored; it is rewritten or deleted later).
pub fn load(path: &Path) -> Option<SavedPause> {
    let text = fs::read_to_string(path).ok()?;
    match serde_json::from_str(&text) {
        Ok(saved) => Some(saved),
        Err(error) => {
            eprintln!("fah-tray: ignoring {}: {error}", path.display());
            None
        }
    }
}

/// Writes the file, creating its directory if needed. It writes a
/// temporary file first and then renames it, so a crash halfway never
/// leaves half a file behind.
pub fn save(path: &Path, saved: &SavedPause) -> io::Result<()> {
    if let Some(dir) = path.parent() {
        fs::create_dir_all(dir)?;
    }
    let text = serde_json::to_string_pretty(saved).map_err(io::Error::other)?;
    let temporary = path.with_extension("json.tmp");
    fs::write(&temporary, text + "\n")?;
    fs::rename(&temporary, path)
}

/// Deletes the file. A file that is not there is fine.
pub fn delete(path: &Path) -> io::Result<()> {
    match fs::remove_file(path) {
        Err(error) if error.kind() != io::ErrorKind::NotFound => Err(error),
        _ => Ok(()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn save_load_delete() {
        let dir = std::env::temp_dir().join(format!("fah-tray-pause-file-{}", std::process::id()));
        let path = dir.join("state").join("pause.json");
        let saved = SavedPause {
            paused_at: 1_764_560_000,
            programs: vec!["hl2_linux".to_string()],
            groups: vec![SavedGroup {
                name: String::new(),
                finishing: true,
                units: vec![SavedUnit {
                    number: 1,
                    run_time: 18,
                }],
            }],
        };
        assert_eq!(load(&path), None);
        save(&path, &saved).unwrap();
        assert_eq!(load(&path), Some(saved));
        delete(&path).unwrap();
        delete(&path).unwrap(); // already gone: fine
        assert_eq!(load(&path), None);

        // A damaged file is ignored.
        fs::write(&path, "{\"paused_at\": ").unwrap();
        assert_eq!(load(&path), None);
        fs::remove_dir_all(&dir).unwrap();
    }
}
