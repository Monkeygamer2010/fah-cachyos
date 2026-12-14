//! On battery or on AC power: the fans are never turned up on battery.
//!
//! `on_battery` works it out exactly like the client (cbang's
//! LinPowerManagement) and the tray's battery check
//! (extras/fah_tray_battery.py): there must be a power supply of type
//! "Battery", and the first power supply of type "Mains" must say
//! online = 0. With no Mains supply (a desktop, or a laptop that only
//! reports USB-C chargers) the computer never counts as on battery.
//!
//! The fans use `fans_on_battery`, which is the same where there is a
//! Mains supply, but on a laptop without one looks at its USB chargers and
//! its battery's status, and counts "cannot tell" as battery: turning the
//! fans up or measuring needs AC power.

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

/// True if the fans must stay as they are because the computer may be on
/// battery: like `on_battery`, but stricter where there is no "Mains"
/// supply (a laptop that reports only USB-C chargers). Then a USB charger
/// that is online, or a battery that says it is charging, full or not
/// charging (plugged in), means AC power; anything else (discharging, or
/// nothing to tell) counts as battery. A computer without a battery is
/// never on battery.
pub fn fans_on_battery(dir: &Path) -> bool {
    let Some(battery) = find(dir, "Battery") else {
        return false;
    };
    if find(dir, "Mains").is_some() {
        return on_battery(dir);
    }
    let usb_online = all(dir)
        .into_iter()
        .filter(|path| {
            read(&path.join("type"))
                .is_some_and(|kind| kind == "USB" || kind.starts_with("USB_"))
        })
        .any(|path| read(&path.join("online")).as_deref() == Some("1"));
    if usb_online {
        return false;
    }
    let status = read(&battery.join("status")).unwrap_or_default();
    !matches!(status.as_str(), "Charging" | "Full" | "Not charging")
}

/// Every power supply, in directory order.
fn all(dir: &Path) -> Vec<PathBuf> {
    fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .map(|entry| entry.path())
        .collect()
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

    #[test]
    fn for_the_fans_a_usb_c_only_laptop_is_on_battery_unless_charging() {
        let dir = TempDir::new();
        let supply = |name: &str, kind: &str, file: &str, value: &str| {
            fs::create_dir_all(dir.path().join(name)).unwrap();
            fs::write(dir.path().join(name).join("type"), kind).unwrap();
            fs::write(dir.path().join(name).join(file), value).unwrap();
        };
        supply("BAT0", "Battery", "status", "Discharging\n");
        supply("ucsi-source-psy-1", "USB", "online", "0\n");
        assert!(fans_on_battery(dir.path()));
        // The USB-C charger is online: AC.
        fs::write(dir.path().join("ucsi-source-psy-1/online"), "1\n").unwrap();
        assert!(!fans_on_battery(dir.path()));
        // Not online, but the battery charges (or is full): AC.
        fs::write(dir.path().join("ucsi-source-psy-1/online"), "0\n").unwrap();
        for status in ["Charging", "Full", "Not charging"] {
            fs::write(dir.path().join("BAT0/status"), status).unwrap();
            assert!(!fans_on_battery(dir.path()), "{status}");
        }
        // Nothing to tell by: battery.
        fs::write(dir.path().join("BAT0/status"), "Unknown").unwrap();
        assert!(fans_on_battery(dir.path()));
        // With a Mains supply, exactly as the client.
        let laptop_dir = TempDir::new();
        laptop(laptop_dir.path(), true);
        assert!(!fans_on_battery(laptop_dir.path()));
        plug(laptop_dir.path(), false);
        assert!(fans_on_battery(laptop_dir.path()));
        // A desktop: never.
        assert!(!fans_on_battery(&dir.path().join("missing")));
    }
}
