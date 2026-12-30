//! Did the fans do what they were sent?
//!
//! A fan app only knows what it was told: DAMX, for one, reports the last
//! number written, also when the fans never changed or went back on their
//! own. So after every change the tray looks at the real speeds. What they
//! should be depends on what was sent (`Expect`).

use crate::fans::Setting;
use crate::fans::limits::{MAX_SHARE, NEAR_RPM, NEAR_SHARE, STILL_RPM, STILL_SHARE};
use crate::fans::rpm::Table;

/// What the speeds should look like, one number per fan.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Expect {
    /// At least about this fast: Max mode. (Faster is fine.)
    AtLeast(Vec<u32>),
    /// About this fast: a level.
    Near(Vec<u32>),
    /// Each fan at another speed than this, the one the tray held it at:
    /// automatic, which has no speed of its own to compare with.
    AwayFrom(Vec<u32>),
    /// There is nothing to compare with (no sensors, never measured).
    Unknown,
}

impl Expect {
    /// What `sent` should give, while the tray holds the fans up. `seen`:
    /// the speeds the fans had at this very setting before. For a level they
    /// count more than the table. Max goes by the table if there is one: its
    /// `seen` can be from before that was measured, and measuring again must
    /// help when the fans have become slower.
    pub fn up(sent: &Setting, seen: &[u32], table: Option<&Table>) -> Expect {
        if matches!(sent, Setting::Max) {
            let max = |table: &Table| table.fans.iter().map(|fan| fan.max_rpm()).collect();
            return match table.map(max) {
                Some(speeds) => Expect::AtLeast(speeds),
                None if !seen.is_empty() => Expect::AtLeast(seen.to_vec()),
                None => Expect::Unknown,
            };
        }
        if !seen.is_empty() {
            return Expect::Near(seen.to_vec());
        }
        match (sent, table) {
            (Setting::Levels(levels), Some(table)) if levels.len() == table.fans.len() => {
                let speed = |(level, fan): (&u8, &crate::fans::rpm::FanTable)| fan.rpm_for(*level);
                Expect::Near(levels.iter().zip(&table.fans).map(speed).collect())
            }
            _ => Expect::Unknown,
        }
    }

    /// True if `speeds` are as expected; `None` if that cannot be told (a
    /// sensor that does not answer counts as that too).
    pub fn met(&self, speeds: &[Option<u32>]) -> Option<bool> {
        let (Expect::AtLeast(wanted) | Expect::Near(wanted) | Expect::AwayFrom(wanted)) = self
        else {
            return None;
        };
        let speeds: Vec<u32> = speeds.iter().copied().collect::<Option<_>>()?;
        if speeds.is_empty() || speeds.len() != wanted.len() {
            return None;
        }
        let mut pairs = speeds.iter().zip(wanted);
        Some(match self {
            Expect::AtLeast(_) => pairs.all(|(rpm, max)| *rpm >= max * MAX_SHARE / 100),
            Expect::Near(_) => pairs.all(|(rpm, near)| within(*rpm, *near, NEAR_SHARE, NEAR_RPM)),
            _ => still_at(wanted, &speeds).0 == 0,
        })
    }
}

/// True if `rpm` is within `share` percent of `wanted`, or `least` RPM.
fn within(rpm: u32, wanted: u32, share: u32, least: u32) -> bool {
    rpm.abs_diff(wanted) <= (wanted * share / 100).max(least)
}

/// How many fans still run at the speed in `held`, and how many do not. (A
/// connector without a fan always says 0: it counts as neither.)
pub fn still_at(held: &[u32], speeds: &[u32]) -> (usize, usize) {
    let fans = speeds.iter().zip(held).filter(|pair| *pair != (&0, &0));
    let still = |(rpm, held): (&u32, &u32)| within(*rpm, *held, STILL_SHARE, STILL_RPM);
    let (still, gone): (Vec<bool>, Vec<bool>) = fans.map(still).partition(|still| *still);
    (still.len(), gone.len())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn met(expect: &Expect, speeds: [u32; 2]) -> bool {
        expect.met(&speeds.map(Some)).unwrap()
    }

    #[test]
    fn max_is_a_least_speed_for_every_fan() {
        let max = Expect::AtLeast(vec![6000, 5800]);
        assert!(met(&max, [6050, 5700]));
        assert!(met(&max, [5200, 5000]), "a little slower than measured");
        assert!(!met(&max, [6000, 2000]), "one fan did not follow");
        assert!(!met(&max, [4500, 4400]), "a hot laptop's automatic fans");
    }

    #[test]
    fn a_level_is_about_its_speed() {
        let near = Expect::Near(vec![3500, 3500]);
        assert!(met(&near, [3300, 3900]));
        assert!(!met(&near, [2000, 1900]));
        assert!(!met(&near, [6000, 5900]));
        // Slow fans: a share of little is too strict.
        assert!(met(&Expect::Near(vec![900, 900]), [600, 1300]));
    }

    #[test]
    fn automatic_is_anything_but_the_tray_s_speed() {
        let away = Expect::AwayFrom(vec![6000, 5800]);
        assert!(!met(&away, [5950, 5830]), "still at Max");
        assert!(met(&away, [5000, 4800]), "fast, but on its own");
        assert!(!met(&away, [6000, 4000]), "one of them still is");
        assert_eq!(still_at(&[6000, 5800], &[6000, 4000]), (1, 1));
        // A connector without a fan does not hold anything up.
        assert_eq!(still_at(&[6000, 0], &[2000, 0]), (0, 1));
    }

    #[test]
    fn without_speeds_to_compare_nothing_is_claimed() {
        assert_eq!(Expect::Unknown.met(&[Some(2000)]), None);
        assert_eq!(Expect::AtLeast(vec![6000]).met(&[None]), None);
        assert_eq!(Expect::AtLeast(vec![]).met(&[]), None);
        assert_eq!(Expect::up(&Setting::Max, &[], None), Expect::Unknown);
        assert_eq!(
            Expect::up(&Setting::Max, &[6000], None),
            Expect::AtLeast(vec![6000])
        );
    }
}
