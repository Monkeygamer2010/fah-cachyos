//! Every time and speed limit the fan control goes by, in one place.
//!
//! How fast a laptop's fans follow, and what its firmware does with them,
//! differs from one model to the next and is not written down anywhere. The
//! numbers in the first part were careful guesses. One laptop has been
//! measured since, an Acer Nitro V15 (ANV15-51) with DAMX, and is well within
//! them: Max was reached within 5 seconds and stayed within 2% of its speed,
//! and 5 seconds after automatic was set the fans had slowed down by 16%.
//! What another laptop shows is a reason to change them here, and nowhere
//! else. (tray/README.md names some of them.)

use std::time::Duration;

// --- How a laptop behaves -------------------------------------------------

/// The fans have this long to reach a speed they were sent, before it is
/// sent again.
pub const UP_WITHIN: i64 = 12;

/// The fans have this long to leave the tray's speed after they were put
/// back, before that is sent again. Longer: slowing down takes longer, and a
/// hot laptop keeps its fans fast for a while.
pub const DOWN_WITHIN: i64 = 20;

/// In Max mode each fan must reach this share of its Max speed, in percent.
pub const MAX_SHARE: u32 = 85;

/// At a level, each fan must come this close to the speed that level gave
/// before: within this share (in percent) or this many RPM, whichever is
/// more.
pub const NEAR_SHARE: u32 = 20;
pub const NEAR_RPM: u32 = 500;

/// After a put-back, a fan that stays this close to the tray's speed (in
/// percent, or RPM, whichever is more) counts as still held by it. Narrow on
/// purpose: automatic fans can be fast too, but they do not stand still at
/// exactly the tray's speed.
pub const STILL_SHARE: u32 = 5;
pub const STILL_RPM: u32 = 150;

/// At this temperature (°C) or above, automatic may well run the fans as
/// fast as the tray had them: then you are not told that they were not put
/// back, and it is only tried again.
/// (A laptop that has just stopped folding is still warm.)
pub const HOT: i64 = 60;

/// Some drivers set a fan level from earlier again when the charger changes
/// or the laptop wakes up. The tray looks for that this long afterwards.
pub const DRIVER_REMEMBERS: i64 = 10;

/// How long after such a change a level that is the tray's own from before
/// is taken for the driver's doing, not yours. Longer than DOWN_WITHIN: it
/// may only be seen after that.
pub const DISTURBED_FOR: i64 = 2 * DOWN_WITHIN;

// --- How often the tray tries and looks -------------------------------------

/// The fan thread checks this often (and at once when something changed).
pub const CHECK_EVERY: i64 = 2;

/// The fans stay up this long after folding stops, so that a short pause
/// does not make them flip back and forth.
pub const BACK_AFTER: i64 = 10;

/// A setting that did not take is sent this many times in all; then you are
/// told, and it is sent again every KEEP_TRYING seconds until it takes.
pub const TRIES: u32 = 3;
pub const KEEP_TRYING: i64 = 120;

/// After the app refused a setting, it is sent again this much later.
pub const REFUSED_AGAIN: i64 = 5;

/// An app that does not answer, or is not there, is asked again this often
/// while the fans should change (DAMX's service may start after the tray).
pub const ASK_AGAIN: i64 = 5;

/// The same while nothing needs it.
pub const LOOK_AGAIN: i64 = 60;

/// While the tray holds the fans up, it looks at their real speed this
/// often...
pub const SPEED_EVERY: i64 = 10;

/// ...and asks the app this often what it is set to, to see whether you
/// changed them. (DAMX writes every request to its log, so not more often.)
pub const READ_EVERY: i64 = 30;

/// The same while the settings window is open, which shows it.
pub const READ_EVERY_OPEN: i64 = 10;

/// The fans should be up, but nothing was sent for this long: the debug log
/// says why.
pub const SAY_WHY_AFTER: i64 = 5;

/// A gap this long between two of the tray's checks means that the computer
/// was asleep (or its clock was set).
pub const GAP: i64 = 20;

/// The same for the logged-out runner, which checks once a minute: a gap
/// longer than two missed runs.
pub const RUNNER_GAP: i64 = 150;

/// A run of the logged-out runner stays this long at most for fans that did
/// not follow yet. The next run, a minute later, tries again.
pub const RUNNER_STAYS: Duration = Duration::from_secs(20);

/// A window ended, but the client goes on folding without ever showing
/// Finish (the window was edited away): the general setting applies again
/// after this long.
pub const AFTER_WINDOW: i64 = 60;

// --- Quitting ----------------------------------------------------------------

/// When the tray quits, a put-back that did not take is sent again this much
/// later...
pub const QUIT_AGAIN: i64 = 4;

/// ...for at most this long. (The main loop waits a little longer, see
/// FAN_QUIT_WAIT in app.rs. What is not done by then stays noted for the next
/// start or the logged-out runner.)
pub const QUIT_WITHIN: i64 = 12;
