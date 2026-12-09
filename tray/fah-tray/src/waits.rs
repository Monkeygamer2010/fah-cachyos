//! Plain-words tooltip lines for the times fah-client waits without saying
//! so.
//!
//! Web Control shows little when the client is waiting. With no work unit
//! at all, a group that waits for a GPU shows nothing; a paused unit being
//! dumped still shows "Paused"; a failed request shows only a short status.
//! Everything here is read from the client's own state, the same JSON Web
//! Control gets, and nothing is guessed: each rule matches one place in the
//! client's source (fah-client 8.5.6, src/fah/client/):
//!
//! - Group.cpp, `Group::update`: a group asks for no new work while
//!   `waitOnGPU()` is true. In 8.5.6 that is "a GPU is ticked in this
//!   group but the client does not list it as supported", and it lasts
//!   until the client is restarted or the GPU is unticked. From 8.5.7 the
//!   client only waits until its first GPU detection.
//! - Group.cpp, `Group::unitComplete`: after a failed work unit the group
//!   waits (2, 4, 8 ... up to 1024 seconds) before asking for new work.
//!   The group's `"wait"` holds when that ends, `"failed_wus"` how many
//!   failed. Pause and Fold clear it.
//! - Group.cpp: `"failed"` is set, and the group paused, after five work
//!   units were lost without one being credited.
//! - Group.cpp: with Finish set, the group asks for no new work.
//! - Unit.cpp, `Unit::next`: a unit being dumped (`"state": "DUMP"`) first
//!   waits for its folding core to exit (the unit has a `"pid"` while the
//!   core runs); the client kills a core 60 s after asking it to stop.
//! - Unit.cpp, `Unit::retry`: a request that failed is tried again after
//!   2, 4, 8 ... up to 512 seconds. The unit's `"wait"` holds when,
//!   `"retries"` how many tries failed, `"error"` what the server said, if
//!   anything. Asking for work is retried without end, and the group asks
//!   for no other work meanwhile; a dump report up to 50 times (about 6
//!   hours).
//!
//! The client writes its times as UTC text, "2026-12-09T21:26:38Z" (cbang's
//! `Time::toString`).

use serde_json::Value;

use crate::localtime::Date;

/// The client's lines for its current state. `now` is the Unix time.
pub fn silent_waits(data: &Value, now: u64) -> Vec<String> {
    let mut lines = Vec::new();
    let units = data["units"].as_array().cloned().unwrap_or_default();

    if let Some(groups) = data["groups"].as_object() {
        for (name, group) in groups {
            let has_units = units.iter().any(|unit| text(&unit["group"]) == *name);
            group_lines(&mut lines, data, name, group, has_units, now);
        }
    }
    for unit in &units {
        unit_lines(&mut lines, unit, now);
    }
    lines
}

/// The lines about one resource group.
fn group_lines(
    lines: &mut Vec<String>,
    data: &Value,
    name: &str,
    group: &Value,
    has_units: bool,
    now: u64,
) {
    let config = &group["config"];
    let paused = config["paused"].as_bool().unwrap_or(false);
    // Most machines have only the default group, "", which needs no name.
    let prefix = if name.is_empty() {
        String::new()
    } else {
        format!("Group {name}: ")
    };

    if !text(&group["failed"]).is_empty() {
        lines.push(format!(
            "{prefix}The client stopped after too many failed work units; \
             choose Fold to try again"
        ));
    }

    for gpu in unusable_gpus(data, config) {
        if waits_for_missing_gpus(data) {
            lines.push(format!(
                "{prefix}Waiting for GPU {gpu}, which the client cannot use: \
                 no new work until the client restarts or the GPU is unticked \
                 in Web Control"
            ));
        } else {
            lines.push(format!(
                "{prefix}GPU {gpu} is ticked but the client cannot use it"
            ));
        }
    }

    let failed = group["failed_wus"].as_u64().unwrap_or(0);
    if let Some(left) = seconds_left(&group["wait"], now)
        && failed > 0
        && !paused
    {
        let units = if failed == 1 { "unit" } else { "units" };
        lines.push(format!(
            "{prefix}{failed} work {units} failed: waiting {} before asking for new work",
            duration_text(left)
        ));
    }

    if config["finish"].as_bool().unwrap_or(false) && !has_units {
        lines.push(format!(
            "{prefix}Finish is set and no work is left: choose Fold to get new work"
        ));
    }
}

/// The lines about one work unit.
fn unit_lines(lines: &mut Vec<String>, unit: &Value, now: u64) {
    let number = unit["number"].as_u64().unwrap_or(0);
    let state = text(&unit["state"]);
    let tries = unit["retries"].as_u64().unwrap_or(0);
    let left = seconds_left(&unit["wait"], now);
    let error = match text(&unit["error"]) {
        error if error.is_empty() => String::new(),
        error => format!(" (the server said: {error})"),
    };
    // What failed, for a unit that waits to try again.
    let failed = |what: &str, left: u64| {
        let times = if tries == 1 { "once" } else { "times" };
        let count = if tries == 1 {
            String::new()
        } else {
            format!("{tries} ")
        };
        format!(
            "{what} failed {count}{times}{error}; next try in {}",
            duration_text(left)
        )
    };

    match (state.as_str(), left) {
        ("DUMP", _) if !unit["pid"].is_null() => lines.push(format!(
            "Work unit {number} is being dumped, but its folding core has not \
             stopped yet (the client kills it a minute after asking it to stop)"
        )),
        ("DUMP", Some(left)) => lines.push(failed(
            &format!("Work unit {number}: sending the dump report"),
            left,
        )),
        ("DUMP", None) => lines.push(format!("Work unit {number}: sending the dump report")),
        ("ASSIGN", Some(left)) => lines.push(failed("Asking for a work unit", left)),
        ("DOWNLOAD" | "CORE", Some(left)) => {
            lines.push(failed(&format!("Work unit {number}: download"), left));
        }
        ("UPLOAD", Some(left)) => lines.push(failed(
            &format!("Work unit {number}: sending the results"),
            left,
        )),
        ("RUN", Some(left)) => lines.push(format!(
            "Work unit {number}: the folding core stopped; starting it again in {}",
            duration_text(left)
        )),
        _ => {}
    }
}

/// The GPUs ticked in a group's config that the client does not list as
/// supported, by description (or id, if the client has no description).
fn unusable_gpus(data: &Value, config: &Value) -> Vec<String> {
    let mut gpus = Vec::new();
    if let Some(ticked) = config["gpus"].as_object() {
        for (id, gpu) in ticked {
            if !gpu["enabled"].as_bool().unwrap_or(false) {
                continue;
            }
            let info = &data["info"]["gpus"][id];
            if info["supported"].as_bool().unwrap_or(false) {
                continue;
            }
            gpus.push(match text(&info["description"]) {
                description if description.is_empty() => id.clone(),
                description => description,
            });
        }
    }
    gpus
}

/// True for clients before 8.5.7, which wait for a ticked GPU they cannot
/// use until they are restarted ("Don't wait for previously enabled GPUs
/// that are missing or unsupported", 8.5.7 changelog).
fn waits_for_missing_gpus(data: &Value) -> bool {
    let version = text(&data["info"]["version"]);
    let mut parts = version.split('.').map(|part| part.parse::<u32>().ok());
    let number = [
        parts.next().flatten(),
        parts.next().flatten(),
        parts.next().flatten(),
    ];
    match number {
        [Some(major), Some(minor), Some(patch)] => (major, minor, patch) < (8, 5, 7),
        // An unknown version: say what 8.5.6 does.
        _ => true,
    }
}

/// Seconds from `now` until the time in `value`, if that is in the future.
fn seconds_left(value: &Value, now: u64) -> Option<u64> {
    let until = parse_time(value.as_str()?)?;
    (until > now).then(|| until - now)
}

/// The Unix time of "2026-12-09T21:26:38Z", the client's time format.
pub fn parse_time(text: &str) -> Option<u64> {
    let (date, time) = text.strip_suffix('Z')?.split_once('T')?;
    let mut date_parts = date.split('-');
    let date = Date {
        year: date_parts.next()?.parse().ok()?,
        month: date_parts.next()?.parse().ok()?,
        day: date_parts.next()?.parse().ok()?,
    };
    let mut time_parts = time.split(':').map(|part| part.parse::<u64>().ok());
    let (hour, minute, second) = (
        time_parts.next()??,
        time_parts.next()??,
        time_parts.next()??,
    );
    if date_parts.next().is_some()
        || time_parts.next().is_some()
        || !(1..=12).contains(&date.month)
        || !(1..=31).contains(&date.day)
        || hour > 23
        || minute > 59
        || second > 60
    {
        return None;
    }
    let days = u64::try_from(date.days()).ok()?;
    Some(days * 86_400 + hour * 3_600 + minute * 60 + second)
}

/// "45 s", "4 min", "1 h 5 min": rounded up, so it never says 0.
fn duration_text(seconds: u64) -> String {
    if seconds < 60 {
        return format!("{} s", seconds.max(1));
    }
    let minutes = seconds.div_ceil(60);
    if minutes < 60 {
        return format!("{minutes} min");
    }
    match minutes % 60 {
        0 => format!("{} h", minutes / 60),
        rest => format!("{} h {rest} min", minutes / 60),
    }
}

/// A JSON string as a Rust `String`, or an empty string if it is not text.
fn text(value: &Value) -> String {
    value.as_str().unwrap_or("").to_string()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    /// Real states of fah-client 8.5.6 at moments when it waits (see the
    /// file's "_about" and each moment's "about").
    const WAITS: &str = include_str!("testdata/fah-client-8.5.6-waits.json");

    /// One recorded moment: the client's state and the time it was taken.
    fn moment(name: &str) -> (Value, u64) {
        let all: Value = serde_json::from_str(WAITS).expect("valid JSON");
        let moment = &all["moments"][name];
        assert!(moment.is_object(), "no moment {name}");
        (moment["state"].clone(), moment["now"].as_u64().unwrap())
    }

    /// Applies change messages the way the client sends them (state.rs
    /// does the work, so the change rules are the tray's own).
    fn changed(state: Value, changes: &[Value]) -> Value {
        let mut client = crate::state::ClientState::new();
        client.apply(state);
        for change in changes {
            client.apply(change.clone());
        }
        client.to_json()
    }

    #[test]
    fn nothing_while_folding_or_simply_paused() {
        for name in ["paused_after_dump", "folding_after_restart"] {
            let (state, now) = moment(name);
            assert_eq!(silent_waits(&state, now), Vec::<String>::new(), "{name}");
        }
    }

    #[test]
    fn a_dump_waiting_for_its_core() {
        // Web Control shows this unit as "Paused" for the whole minute.
        let (state, now) = moment("dumping_core_still_running");
        assert_eq!(
            silent_waits(&state, now),
            vec![
                "Work unit 3 is being dumped, but its folding core has not stopped yet \
                 (the client kills it a minute after asking it to stop)"
            ]
        );
    }

    #[test]
    fn a_dump_report_that_could_not_be_sent() {
        let (state, now) = moment("dump_report_retrying");
        assert_eq!(
            silent_waits(&state, now),
            vec!["Work unit 5: sending the dump report failed 6 times; next try in 45 s"]
        );
        // Between tries the report is on its way again.
        assert_eq!(
            silent_waits(&state, now + 60),
            vec!["Work unit 5: sending the dump report"]
        );
    }

    #[test]
    fn a_ticked_gpu_the_client_cannot_use() {
        // Fold was pressed 60 s before: no work unit, no error, no log line.
        let (state, now) = moment("waiting_for_gpu_after_fold");
        assert_eq!(
            silent_waits(&state, now),
            vec![
                "Waiting for GPU gpu:01:00.0, which the client cannot use: no new work \
                 until the client restarts or the GPU is unticked in Web Control"
            ]
        );

        // With its description, if the client found the GPU on the PCI bus.
        let described = changed(
            state.clone(),
            &[json!(["info", "gpus", "gpu:01:00.0", {
                "description": "AD107M [GeForce RTX 4060 Max-Q / Mobile]",
                "supported": false, "type": "nvidia", "vendor": 4318
            }])],
        );
        assert!(
            silent_waits(&described, now)[0]
                .starts_with("Waiting for GPU AD107M [GeForce RTX 4060 Max-Q / Mobile], which")
        );

        // A GPU the client can use is no reason to wait.
        let usable = changed(
            state.clone(),
            &[json!(["info", "gpus", "gpu:01:00.0", {"supported": true}])],
        );
        assert_eq!(silent_waits(&usable, now), Vec::<String>::new());

        // Unticked: nothing.
        let unticked = changed(
            state.clone(),
            &[json!(["groups", "", "config", "gpus", {"gpu:01:00.0": {"enabled": false}}])],
        );
        assert_eq!(silent_waits(&unticked, now), Vec::<String>::new());

        // 8.5.7 (and 8.5.6.1, which reports 8.5.7) folds without it.
        let newer = changed(state, &[json!(["info", "version", "8.5.7"])]);
        assert_eq!(
            silent_waits(&newer, now),
            vec!["GPU gpu:01:00.0 is ticked but the client cannot use it"]
        );
    }

    #[test]
    fn finish_with_nothing_left() {
        let (state, now) = moment("finish_while_paused");
        let lines = silent_waits(&state, now);
        assert_eq!(lines.len(), 2);
        assert!(lines[0].starts_with("Waiting for GPU gpu:01:00.0"));
        assert_eq!(
            lines[1],
            "Finish is set and no work is left: choose Fold to get new work"
        );
    }

    #[test]
    fn asking_for_work_that_does_not_come() {
        let (state, now) = moment("asking_for_work_retrying");
        assert_eq!(
            silent_waits(&state, now),
            vec!["Asking for a work unit failed 5 times; next try in 20 s"]
        );
        // What the server said, when it said something (Unit::response).
        let refused = changed(
            state,
            &[json!([
                "units",
                0,
                "error",
                "No WUs available for this configuration"
            ])],
        );
        assert_eq!(
            silent_waits(&refused, now),
            vec![
                "Asking for a work unit failed 5 times (the server said: No WUs \
                 available for this configuration); next try in 20 s"
            ]
        );
    }

    #[test]
    fn waiting_after_failed_units() {
        // The fields Group::unitComplete sets, on a recorded state.
        let (state, now) = moment("paused_after_dump");
        let waiting = changed(
            state,
            &[
                json!(["groups", "", "config", "paused", false]),
                json!(["groups", "", "failed_wus", 3]),
                json!(["groups", "", "wait", "2026-12-09T21:18:02Z"]), // now + 4 min
            ],
        );
        assert_eq!(
            silent_waits(&waiting, now),
            vec!["3 work units failed: waiting 4 min before asking for new work"]
        );
        // Once the wait is over, nothing.
        assert_eq!(silent_waits(&waiting, now + 240), Vec::<String>::new());
    }

    #[test]
    fn stopped_after_too_many_failures() {
        let (state, now) = moment("paused_after_dump");
        let failed = changed(
            state,
            &[
                json!(["groups", "", "lost_wus", 5]),
                json!([
                    "groups",
                    "",
                    "failed",
                    "Paused due too many failed Work Units."
                ]),
            ],
        );
        assert_eq!(
            silent_waits(&failed, now),
            vec!["The client stopped after too many failed work units; choose Fold to try again"]
        );
    }

    #[test]
    fn named_groups_are_named() {
        let (state, now) = moment("waiting_for_gpu_after_fold");
        let mut state = state;
        let default = state["groups"][""].clone();
        state["groups"] = json!({ "gpu": default });
        assert!(silent_waits(&state, now)[0].starts_with("Group gpu: Waiting for GPU"));
    }

    #[test]
    fn other_retries() {
        let unit = |state: &str, tries: u64| {
            json!({"units": [{"number": 9, "state": state, "retries": tries,
                              "wait": "2026-12-09T21:00:30Z", "group": ""}]})
        };
        let now = parse_time("2026-12-09T21:00:00Z").unwrap();
        assert_eq!(
            silent_waits(&unit("UPLOAD", 1), now),
            vec!["Work unit 9: sending the results failed once; next try in 30 s"]
        );
        assert_eq!(
            silent_waits(&unit("CORE", 2), now),
            vec!["Work unit 9: download failed 2 times; next try in 30 s"]
        );
        assert_eq!(
            silent_waits(&unit("RUN", 1), now),
            vec!["Work unit 9: the folding core stopped; starting it again in 30 s"]
        );
    }

    #[test]
    fn client_times() {
        assert_eq!(parse_time("1970-01-01T00:00:00Z"), Some(0));
        assert_eq!(parse_time("2026-12-09T21:26:38Z"), Some(1_796_851_598));
        for bad in [
            "",
            "2026-12-09 21:26:38Z",
            "2026-12-09T21:26:38",
            "2026-13-09T21:26:38Z",
            "2026-12-09T24:00:00Z",
            "x-y-zTa:b:cZ",
        ] {
            assert_eq!(parse_time(bad), None, "{bad}");
        }
    }

    #[test]
    fn durations() {
        assert_eq!(duration_text(0), "1 s");
        assert_eq!(duration_text(45), "45 s");
        assert_eq!(duration_text(61), "2 min");
        assert_eq!(duration_text(512), "9 min");
        assert_eq!(duration_text(3600), "1 h");
        assert_eq!(duration_text(3_900), "1 h 5 min");
    }
}
