//! The client's state, kept up to date from its WebSocket messages, and a
//! short summary of it for the tray.
//!
//! fah-client 8.5.6 sends three kinds of message (Remote.cpp and
//! WebsocketRemote.cpp in the client source):
//!
//! 1. Right after connecting: one JSON object holding the whole state,
//!    `{"info": {...}, "config": {...}, "groups": {...}, "units": [...]}`.
//! 2. After that, one JSON array per change, for example
//!    `["groups", "", "config", "paused", true]`. Every item except the last
//!    is a path into the state (object keys and list indexes); the last item
//!    is the new value. A `null` value deletes, and in a list the index `-1`
//!    appends and `-2` appends several items. This is exactly how the
//!    official web control applies them (`do_update` in updatable.js).
//! 3. The JSON string `"ping"` when nothing else was sent for 15 seconds.
//!
//! src/testdata/fah-client-8.5.6.json is a recording of real messages; the
//! tests at the bottom replay it.

use serde_json::Value;
use std::time::{SystemTime, UNIX_EPOCH};

/// What the tray icon shows. The first three match the Windows tray's icons
/// (WinOSImpl::updateIcon); `NotRunning` is new.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Status {
    Folding,
    Paused,
    Error,
    NotRunning,
}

/// One resource group (most machines have just the default group, `""`).
#[derive(Debug, Clone, PartialEq)]
pub struct Group {
    pub name: String,
    pub paused: bool,
    pub finishing: bool,
}

/// One work unit, reduced to what the tooltip needs.
#[derive(Debug, Clone, PartialEq)]
pub struct Unit {
    /// "CPU" or "GPU".
    pub kind: &'static str,
    /// Work unit progress, 0.0 to 100.0.
    pub percent: f64,
    /// Points per day the client estimates for this unit (0 if unknown).
    pub ppd: u64,
    /// True while the unit is allowed to run (it has no "pause_reason").
    pub active: bool,
    /// Its computing is over: the result is being uploaded, or cleaned up.
    pub computed: bool,
    /// True if one of its GPUs is an NVIDIA GPU.
    pub uses_nvidia: bool,
    /// The resource group it belongs to.
    pub group: String,
    /// The client's number for it (1, 2, 3...).
    pub number: u64,
    /// Seconds it has run, up to the last time it stopped. The client adds
    /// to it whenever the unit stops running (pause_file.rs uses that).
    pub run_time: u64,
}

/// Everything the rest of the program needs to know about the client.
#[derive(Debug, Clone, PartialEq)]
pub struct Summary {
    pub status: Status,
    /// Why nothing is folding, e.g. "Paused" or "Pausing on battery".
    pub reason: String,
    pub groups: Vec<Group>,
    pub units: Vec<Unit>,
    /// Total points per day of the units that are running.
    pub ppd: u64,
    /// A work unit is running (or about to) on an NVIDIA GPU. Only then
    /// can auto-pause need to look at the GPU.
    pub nvidia_unit_active: bool,
    pub version: String,
    pub web_url: String,
    /// The cause the client folds for ("any" lets Folding@home choose), a
    /// machine-wide setting that schedules can change (scheduler.rs).
    pub cause: String,
    /// Plain-words lines about waits the client does not show, such as a
    /// GPU it waits for or a dump report it cannot send (waits.rs).
    pub waits: Vec<String>,
}

impl Summary {
    /// True when every group is paused, the same rule the client uses
    /// (Groups::getPaused). Auto-pause only acts when this is false.
    pub fn all_paused(&self) -> bool {
        self.groups.iter().all(|group| group.paused)
    }
}

/// The client's full state as JSON. Starts empty (`Value::Null`) until the
/// first message arrives.
pub struct ClientState {
    data: Value,
}

impl ClientState {
    /// An empty state, used before connecting and after a disconnect.
    pub fn new() -> ClientState {
        ClientState { data: Value::Null }
    }

    /// True once the first, complete state message has arrived.
    pub fn has_data(&self) -> bool {
        self.data.is_object()
    }

    /// Updates the state with one message from the client.
    pub fn apply(&mut self, message: Value) {
        match message {
            // A whole new state (the first message after connecting).
            Value::Object(_) => self.data = message,
            // One change, if we already have a state to change. ("if" after
            // a pattern is a match guard: this arm only matches when it holds.)
            Value::Array(change) if self.has_data() => apply_change(&mut self.data, change),
            // "ping" (keep-alive), changes that arrive too early, and
            // anything unexpected: nothing to do.
            _ => {}
        }
    }

    /// The whole state as JSON, as the client would send it to a new
    /// connection. Tests use it to start a second tray.
    #[cfg(test)]
    pub fn to_json(&self) -> Value {
        self.data.clone()
    }

    /// Boils the JSON down to a `Summary`. Returns `None` before the first
    /// state message.
    pub fn summary(&self) -> Option<Summary> {
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |time| time.as_secs());
        self.summary_at(now)
    }

    /// `summary` at the Unix time `now` (the client's waits end at a time
    /// of day, so the lines about them depend on it).
    pub fn summary_at(&self, now: u64) -> Option<Summary> {
        if !self.has_data() {
            return None;
        }

        let groups = read_groups(&self.data["groups"]);
        let units = read_units(&self.data["units"], &self.data["info"]["gpus"]);
        let ppd = units.iter().filter(|u| u.active).map(|u| u.ppd).sum();
        let nvidia_unit_active = units.iter().any(|u| u.active && u.uses_nvidia);

        // Same order of checks as the Windows tray: failure first, then
        // "is anything active".
        let status = if has_failure(&self.data) {
            Status::Error
        } else if units.iter().any(|u| u.active) {
            Status::Folding
        } else {
            Status::Paused
        };

        Some(Summary {
            status,
            reason: not_folding_reason(&self.data, &groups),
            groups,
            units,
            ppd,
            nvidia_unit_active,
            version: text(&self.data["info"]["version"]),
            web_url: text(&self.data["info"]["url"]),
            // "any" is the client's own default (App.cpp).
            cause: match text(&self.data["config"]["cause"]) {
                cause if cause.is_empty() => "any".to_string(),
                cause => cause,
            },
            waits: crate::waits::silent_waits(&self.data, now),
        })
    }
}

/// Applies one change array, like `["units", 0, "progress", 0.5]`, to
/// `root`. Changes that do not fit the current state are ignored, so a bad
/// message can never crash the tray.
fn apply_change(root: &mut Value, mut change: Vec<Value>) {
    if change.len() < 2 {
        return;
    }
    // `pop` takes items off the end: first the new value, then its key.
    // What is left in `change` is the path to the parent.
    let value = change.pop().unwrap_or(Value::Null);
    let last_key = change.pop().unwrap_or(Value::Null);

    // Walk down the path. `parent` is a mutable reference that we move one
    // level deeper on every step.
    let mut parent = root;
    for (i, key) in change.iter().enumerate() {
        // Like the web control: a missing step is created as a list if the
        // next key is a number, otherwise as an object.
        let next_key = change.get(i + 1).unwrap_or(&last_key);
        let make_list = next_key.is_i64();
        match child_mut(parent, key, make_list) {
            Some(child) => parent = child,
            None => return,
        }
    }

    set_child(parent, &last_key, value);
}

/// Returns a mutable reference to `parent[key]`, creating it in an object if
/// it is missing. `None` if the key does not fit (e.g. a text key on a list).
fn child_mut<'a>(parent: &'a mut Value, key: &Value, make_list: bool) -> Option<&'a mut Value> {
    match (parent, key) {
        (Value::Object(map), Value::String(name)) => {
            let empty = if make_list {
                Value::Array(Vec::new())
            } else {
                Value::Object(Default::default())
            };
            Some(map.entry(name.clone()).or_insert(empty))
        }
        (Value::Array(list), Value::Number(n)) => {
            let index = n.as_u64()? as usize;
            list.get_mut(index)
        }
        _ => None,
    }
}

/// Sets, appends or deletes `parent[key]` following the rules in the comment
/// at the top of this file.
fn set_child(parent: &mut Value, key: &Value, value: Value) {
    match parent {
        Value::Object(map) => {
            if let Some(name) = key.as_str() {
                if value.is_null() {
                    map.remove(name);
                } else {
                    map.insert(name.to_string(), value);
                }
            }
        }
        Value::Array(list) => {
            let Some(index) = key.as_i64() else { return };
            if index == -1 {
                list.push(value);
            } else if index == -2 {
                if let Value::Array(items) = value {
                    list.extend(items);
                }
            } else if index >= 0 {
                let index = index as usize;
                if value.is_null() {
                    if index < list.len() {
                        list.remove(index);
                    }
                } else if index < list.len() {
                    list[index] = value;
                } else if index == list.len() {
                    // The client reports an append as "set the index just
                    // past the end" (Observable.h).
                    list.push(value);
                }
            }
        }
        _ => {}
    }
}

/// Reads `groups` (an object of group name -> group) into a list.
fn read_groups(groups: &Value) -> Vec<Group> {
    let mut result = Vec::new();
    if let Some(map) = groups.as_object() {
        for (name, group) in map {
            result.push(Group {
                name: name.clone(),
                paused: group["config"]["paused"].as_bool().unwrap_or(false),
                finishing: group["config"]["finish"].as_bool().unwrap_or(false),
            });
        }
    }
    result
}

/// Reads the `units` list. `gpus_info` is `info.gpus`, the client's list of
/// GPUs (GPU id -> details); a unit's `gpus` holds ids from it.
fn read_units(units: &Value, gpus_info: &Value) -> Vec<Unit> {
    let mut result = Vec::new();
    if let Some(list) = units.as_array() {
        for unit in list {
            let gpu_ids = unit["gpus"].as_array().cloned().unwrap_or_default();
            let uses_nvidia = gpu_ids
                .iter()
                .any(|id| id.as_str().is_some_and(|id| is_nvidia(&gpus_info[id])));
            result.push(Unit {
                // A unit with GPUs assigned is a GPU unit.
                kind: if gpu_ids.is_empty() { "CPU" } else { "GPU" },
                percent: unit["wu_progress"].as_f64().unwrap_or(0.0) * 100.0,
                ppd: unit["ppd"].as_f64().unwrap_or(0.0).round() as u64,
                // The client adds "pause_reason" whenever a unit may not run.
                active: unit.get("pause_reason").is_none(),
                computed: matches!(unit["state"].as_str(), Some("UPLOAD" | "DUMP" | "DONE")),
                uses_nvidia,
                group: text(&unit["group"]),
                number: unit["number"].as_u64().unwrap_or(0),
                run_time: unit["run_time"].as_u64().unwrap_or(0),
            });
        }
    }
    result
}

/// True if a GPU from `info.gpus` is made by NVIDIA. The client sets
/// "type" to "nvidia" and "vendor" to the PCI vendor id 0x10de (4318);
/// either is enough (both 8.5.6 and the newer client set them).
fn is_nvidia(gpu: &Value) -> bool {
    gpu["type"].as_str() == Some("nvidia") || gpu["vendor"].as_u64() == Some(0x10de)
}

/// True if folding has failed. The Windows tray checks for work units with
/// retries (Units::hasFailure); a group that the client paused after too
/// many lost work units has a non-empty "failed" message (Group.cpp).
fn has_failure(data: &Value) -> bool {
    let unit_retrying = data["units"].as_array().is_some_and(|units| {
        units
            .iter()
            .any(|unit| unit["retries"].as_u64().unwrap_or(0) > 0)
    });

    let group_failed = data["groups"].as_object().is_some_and(|groups| {
        groups
            .values()
            .any(|group| !text(&group["failed"]).is_empty())
    });

    unit_retrying || group_failed
}

/// A short explanation of why nothing is folding (empty while folding).
fn not_folding_reason(data: &Value, groups: &[Group]) -> String {
    // A group that failed explains itself.
    if let Some(groups_json) = data["groups"].as_object() {
        for group in groups_json.values() {
            let failed = text(&group["failed"]);
            if !failed.is_empty() {
                return failed;
            }
        }
    }
    if !groups.is_empty() && groups.iter().all(|g| g.paused) {
        return "Paused".to_string();
    }
    // Otherwise use the first unit's reason, e.g. "Pausing on battery".
    if let Some(units) = data["units"].as_array() {
        for unit in units {
            let reason = text(&unit["pause_reason"]);
            if !reason.is_empty() {
                return reason;
            }
        }
        if !units.is_empty() {
            return String::new(); // something is running
        }
    }
    "Waiting for work".to_string()
}

/// A JSON string as a Rust `String`, or an empty string if it is not text.
fn text(value: &Value) -> String {
    value.as_str().unwrap_or("").to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The recording of a real fah-client 8.5.6 session (see the file).
    const RECORDING: &str = include_str!("testdata/fah-client-8.5.6.json");

    /// Loads the recording as JSON.
    fn recording() -> Value {
        serde_json::from_str(RECORDING).expect("recording is valid JSON")
    }

    /// Returns a state that has received the initial message and every
    /// message of the first `steps` steps of the recording.
    fn state_after(steps: usize) -> ClientState {
        let rec = recording();
        let mut state = ClientState::new();
        state.apply(rec["initial"].clone());
        for step in rec["steps"].as_array().unwrap().iter().take(steps) {
            for message in step["received"].as_array().unwrap() {
                state.apply(message.clone());
            }
        }
        state
    }

    #[test]
    fn the_summary_lists_the_waits_at_the_given_time() {
        // A real dump report that could not be sent (no network), retried
        // at 21:22:35; the moment was taken at 21:21:50.
        let all: Value =
            serde_json::from_str(include_str!("testdata/fah-client-8.5.6-waits.json")).unwrap();
        let moment = &all["moments"]["dump_report_retrying"];
        let mut state = ClientState::new();
        state.apply(moment["state"].clone());
        let now = moment["now"].as_u64().unwrap();
        assert_eq!(
            state.summary_at(now).unwrap().waits,
            vec!["Work unit 5: sending the dump report failed 6 times; next try in 45 s"]
        );
        assert_eq!(
            state.summary_at(now + 45).unwrap().waits,
            vec!["Work unit 5: sending the dump report"]
        );
    }

    #[test]
    fn nothing_before_the_first_message() {
        let mut state = ClientState::new();
        assert_eq!(state.summary(), None);
        // A change that arrives before the full state is ignored.
        state.apply(serde_json::json!(["groups", "", "config", "paused", false]));
        assert_eq!(state.summary(), None);
    }

    #[test]
    fn initial_state_is_paused() {
        let summary = state_after(0).summary().unwrap();
        assert_eq!(summary.status, Status::Paused);
        assert_eq!(summary.reason, "Paused");
        assert!(summary.all_paused());
        assert_eq!(
            summary.groups,
            vec![Group {
                name: String::new(),
                paused: true,
                finishing: false
            }]
        );
        assert!(summary.units.is_empty());
        assert_eq!(summary.version, "8.5.6");
        assert_eq!(summary.web_url, "https://v8-5.foldingathome.org/");
    }

    #[test]
    fn fold_creates_a_running_cpu_unit_with_ppd() {
        let summary = state_after(1).summary().unwrap();
        assert_eq!(summary.status, Status::Folding);
        assert!(!summary.all_paused());
        assert_eq!(summary.reason, "");
        assert_eq!(summary.units.len(), 1);
        let unit = &summary.units[0];
        assert_eq!(unit.kind, "CPU");
        assert!(unit.active);
        assert_eq!(unit.ppd, 19935);
        assert_eq!(unit.percent, 0.0);
        assert_eq!(summary.ppd, 19935);
    }

    #[test]
    fn pause_makes_the_unit_inactive() {
        let summary = state_after(2).summary().unwrap();
        assert_eq!(summary.status, Status::Paused);
        assert_eq!(summary.reason, "Paused");
        assert!(summary.all_paused());
        assert!(!summary.units[0].active);
        assert_eq!(summary.ppd, 0, "paused units do not count towards PPD");
    }

    #[test]
    fn finish_sets_and_pause_clears_the_finish_flag() {
        assert!(state_after(3).summary().unwrap().groups[0].finishing);
        assert!(!state_after(4).summary().unwrap().groups[0].finishing);
    }

    #[test]
    fn a_null_value_removes_the_unit() {
        // Step 5 dumps the unit; the client ends with ["units", 0, null].
        let summary = state_after(5).summary().unwrap();
        assert!(summary.units.is_empty());
        assert_eq!(summary.reason, "Paused");
    }

    #[test]
    fn ping_changes_nothing() {
        let mut state = state_after(1);
        let before = state.summary();
        state.apply(Value::String("ping".to_string()));
        assert_eq!(state.summary(), before);
    }

    #[test]
    fn progress_and_gpu_units() {
        let mut state = state_after(1);
        // wu_progress is 0..1 in the protocol; a GPU unit has a "gpus" list.
        state.apply(serde_json::json!(["units", 0, "wu_progress", 0.425]));
        state.apply(serde_json::json!(["units", 1, {"state": "RUN", "gpus": ["pci:01:00:00"], "ppd": 2500000.0, "wu_progress": 0.1}]));
        let summary = state.summary().unwrap();
        assert_eq!(summary.units[0].percent, 42.5);
        assert_eq!(summary.units[1].kind, "GPU");
        assert_eq!(summary.ppd, 19935 + 2_500_000);
    }

    /// A client folding on one NVIDIA and one AMD GPU, in the format of
    /// info.gpus (GPUResource.cpp): id -> type, vendor, description...
    fn state_with_gpus() -> ClientState {
        let mut state = state_after(1);
        state.apply(serde_json::json!(["info", "gpus", "gpu:01:00.0",
            {"type": "nvidia", "vendor": 4318, "device": 10400, "supported": true,
             "description": "AD107M [GeForce RTX 4060 Max-Q / Mobile]"}]));
        state.apply(serde_json::json!(["info", "gpus", "gpu:03:00.0",
            {"type": "amd", "vendor": 4098, "supported": true}]));
        state
    }

    #[test]
    fn the_recorded_cpu_unit_is_not_on_an_nvidia_gpu() {
        let summary = state_after(1).summary().unwrap();
        assert!(!summary.units[0].uses_nvidia);
        assert!(!summary.nvidia_unit_active);
    }

    #[test]
    fn a_running_unit_on_the_nvidia_gpu() {
        let mut state = state_with_gpus();
        state.apply(serde_json::json!(["units", 1, {"state": "RUN", "gpus": ["gpu:01:00.0"]}]));
        let summary = state.summary().unwrap();
        assert!(summary.units[1].uses_nvidia);
        assert!(summary.nvidia_unit_active);

        // Paused (it gets a pause_reason): no longer active.
        state.apply(serde_json::json!(["units", 1, "pause_reason", "Paused"]));
        assert!(!state.summary().unwrap().nvidia_unit_active);
    }

    #[test]
    fn other_gpus_and_vendor_only_entries() {
        let mut state = state_with_gpus();
        state.apply(serde_json::json!(["units", 1, {"state": "RUN", "gpus": ["gpu:03:00.0"]}]));
        assert!(!state.summary().unwrap().nvidia_unit_active, "AMD only");

        // An entry with only the PCI vendor id still counts as NVIDIA.
        state.apply(serde_json::json!(["info", "gpus", "gpu:04:00.0", {"vendor": 4318}]));
        state.apply(serde_json::json!(["units", 1, "gpus", ["gpu:04:00.0"]]));
        assert!(state.summary().unwrap().nvidia_unit_active);

        // An id the client does not list (yet) does not count.
        state.apply(serde_json::json!(["units", 1, "gpus", ["gpu:09:00.0"]]));
        assert!(!state.summary().unwrap().nvidia_unit_active);
    }

    #[test]
    fn retries_or_a_failed_group_mean_error() {
        let mut state = state_after(1);
        state.apply(serde_json::json!(["units", 0, "retries", 2]));
        assert_eq!(state.summary().unwrap().status, Status::Error);

        let mut state = state_after(0);
        let message = "Paused due too many failed Work Units.";
        state.apply(serde_json::json!(["groups", "", "failed", message]));
        let summary = state.summary().unwrap();
        assert_eq!(summary.status, Status::Error);
        assert_eq!(summary.reason, message);
    }

    #[test]
    fn list_appends_and_bad_changes() {
        let mut state = state_after(0);
        state.apply(serde_json::json!(["log", -2, ["line 1", "line 2"]]));
        state.apply(serde_json::json!(["log", -1, "line 3"]));
        assert_eq!(
            state.data["log"],
            serde_json::json!(["line 1", "line 2", "line 3"])
        );

        // Changes that do not fit are ignored rather than crashing.
        state.apply(serde_json::json!(["units", 7, "ppd", 1]));
        state.apply(serde_json::json!(["units", "x", 1]));
        state.apply(serde_json::json!(["ppd"]));
        assert!(state.summary().unwrap().units.is_empty());
    }
}
