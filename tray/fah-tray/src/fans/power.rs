//! On battery or on AC power: the fans are never turned up on battery.
//!
//! Worked out exactly like the client (cbang's LinPowerManagement) and the
//! tray's battery check (extras/fah_tray_battery.py), so the three never
//! disagree: there must be a power supply of type "Battery", and the first
//! power supply of type "Mains" must say online = 0. With no Mains supply
//! (a desktop, or a laptop that only reports USB-C chargers) the computer
//! never counts as on battery.

use std::fs;
use std::path::{Path, PathBuf};

/// Where the kernel lists power supplies.
pub const POWER_SUPPLIES: &str = "/sys/class/power_supply";

/// True if the computer runs on battery.
pub fn on_battery(dir: &Path) -> bool {
    if find(dir, "Battery").is_none() {
        return false;
    }
    let Some(mains) = find(dir, "Mains") else {
        return false;
    };
    read(&mains.join("online")).as_deref() == Some("0")
}

/// The first power supply of `kind`, in directory order like the client.
fn find(dir: &Path, kind: &str) -> Option<PathBuf> {
    fs::read_dir(dir)
        .ok()?
        .flatten()
        .map(|entry| entry.path())
        .find(|path| read(&path.join("type")).as_deref() == Some(kind))
}

fn read(path: &Path) -> Option<String> {
    fs::read_to_string(path)
        .ok()
        .map(|text| text.trim().to_string())
}

#[cfg(test)]
pub mod tests {
    use super::*;
    use crate::fans::damx::tests::tempdir::TempDir;

    /// A fake /sys/class/power_supply with a battery and a charger.
    pub fn laptop(dir: &Path, plugged_in: bool) {
        for (name, kind) in [("BAT1", "Battery"), ("ACAD", "Mains")] {
            fs::create_dir_all(dir.join(name)).unwrap();
            fs::write(dir.join(name).join("type"), format!("{kind}\n")).unwrap();
        }
        plug(dir, plugged_in);
    }

    pub fn plug(dir: &Path, plugged_in: bool) {
        let online = if plugged_in { "1\n" } else { "0\n" };
        fs::write(dir.join("ACAD/online"), online).unwrap();
    }

    #[test]
    fn a_laptop_on_battery_and_on_ac() {
        let dir = TempDir::new();
        laptop(dir.path(), false);
        assert!(on_battery(dir.path()));
        plug(dir.path(), true);
        assert!(!on_battery(dir.path()));
    }

    #[test]
    fn a_desktop_or_usb_c_only_is_never_on_battery() {
        let dir = TempDir::new();
        // No Mains supply at all, only a battery and a USB-C charger.
        for (name, kind) in [("BAT0", "Battery"), ("ucsi-source-psy-1", "USB")] {
            fs::create_dir_all(dir.path().join(name)).unwrap();
            fs::write(dir.path().join(name).join("type"), kind).unwrap();
        }
        assert!(!on_battery(dir.path()));
        assert!(!on_battery(&dir.path().join("missing")));
    }
}
