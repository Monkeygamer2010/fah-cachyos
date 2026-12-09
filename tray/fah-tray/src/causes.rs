//! The causes a schedule can fold for.
//!
//! The client folds for one cause at a time, the "cause" setting in its
//! config ("any" lets Folding@home choose). Web Control gets the list of
//! causes from https://api.foldingathome.org/project/cause, drops
//! "unspecified", sorts the rest and puts "any" first. The tray does the
//! same:
//!
//! - It ships that list (`BUILT_IN`), so schedules work offline.
//! - When the schedule editor opens, it asks the same server again with
//!   curl and keeps the answer in ~/.cache/fah-tray/causes.json, so a cause
//!   added later shows up too (by its raw name until the tray knows a
//!   friendlier one).
//! - It only ever sends the client a cause from that list.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

/// Where Web Control gets the list of causes.
pub const URL: &str = "https://api.foldingathome.org/project/cause";

/// The list as the server gave it on 2026-12-07, after Web Control's rules.
pub const BUILT_IN: [&str; 8] = [
    "any",
    "alzheimers",
    "cancer",
    "covid-19",
    "diabetes",
    "huntingtons",
    "influenza",
    "parkinsons",
];

/// The name shown in the editor and menu for a cause. A cause the tray does
/// not know yet keeps its raw name.
pub fn friendly_name(cause: &str) -> String {
    match cause {
        "any" => "Any (Folding@home chooses)",
        "alzheimers" => "Alzheimer's",
        "cancer" => "Cancer",
        "covid-19" => "COVID-19",
        "diabetes" => "Diabetes",
        "huntingtons" => "Huntington's",
        "influenza" => "Influenza",
        "parkinsons" => "Parkinson's",
        other => other,
    }
    .to_string()
}

/// Turns the server's answer (a JSON list of names) into the list of causes,
/// following Web Control: lowercase, without "unspecified", sorted, with
/// "any" first. Names with characters a cause never has are left out, so a
/// strange answer can never put odd text into the client's settings.
pub fn parse(json: &str) -> Result<Vec<String>, String> {
    let names: Vec<String> =
        serde_json::from_str(json).map_err(|error| format!("not a list of causes: {error}"))?;
    let mut causes: Vec<String> = names
        .iter()
        .map(|name| name.trim().to_lowercase())
        .filter(|name| name != "unspecified" && name != "any" && looks_like_a_cause(name))
        .collect();
    causes.sort();
    causes.dedup();
    if causes.is_empty() {
        return Err("the list of causes is empty".to_string());
    }
    causes.insert(0, "any".to_string());
    Ok(causes)
}

/// True for names made of lowercase letters, digits, "-" and "_", like every
/// cause so far.
fn looks_like_a_cause(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 40
        && name
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-' || c == '_')
}

/// The built-in list, as owned strings.
pub fn built_in() -> Vec<String> {
    BUILT_IN.iter().map(|cause| cause.to_string()).collect()
}

/// ~/.cache/fah-tray/causes.json (or under $XDG_CACHE_HOME), `None` if
/// HOME is not set.
pub fn cache_file() -> Option<PathBuf> {
    crate::config::base_dir("XDG_CACHE_HOME", ".cache").map(|dir| dir.join("fah-tray/causes.json"))
}

/// The causes to offer and accept: the last list from the server if there
/// is one, otherwise the built-in list. The built-in causes are always
/// included, so a schedule saved earlier stays valid even if a cause
/// disappears from the server's list.
pub fn known(cache: Option<&Path>) -> Vec<String> {
    let cached = cache
        .and_then(|path| fs::read_to_string(path).ok())
        .and_then(|text| parse(&text).ok())
        .unwrap_or_default();
    merge(cached)
}

/// The built-in causes plus `more`, with "any" first and the rest sorted.
fn merge(more: Vec<String>) -> Vec<String> {
    let mut causes: Vec<String> = built_in().into_iter().skip(1).chain(more).collect();
    causes.retain(|cause| cause != "any");
    causes.sort();
    causes.dedup();
    causes.insert(0, "any".to_string());
    causes
}

/// Asks the server for the list again (with curl, which pacman itself
/// needs, so it is always there) and keeps the answer in `cache`. Takes a
/// few seconds at most; call it on a thread of its own. Returns the new
/// list of known causes.
pub fn refresh(cache: Option<&Path>) -> Result<Vec<String>, String> {
    let output = Command::new("curl")
        .args([
            "--silent",
            "--show-error",
            "--fail",
            "--location",
            "--proto",
            "=https",
            "--max-time",
            "10",
            URL,
        ])
        .output()
        .map_err(|error| format!("cannot run curl: {error}"))?;
    if !output.status.success() {
        return Err(String::from_utf8_lossy(&output.stderr).trim().to_string());
    }
    let text = String::from_utf8_lossy(&output.stdout).to_string();
    let causes = parse(&text)?;
    if let Some(path) = cache {
        if let Some(dir) = path.parent() {
            let _ = fs::create_dir_all(dir);
        }
        // Same as the other files: write a temporary file, then rename it.
        let temporary = path.with_extension("json.tmp");
        let saved = fs::write(
            &temporary,
            serde_json::to_string(&causes).unwrap_or_default(),
        )
        .and_then(|()| fs::rename(&temporary, path));
        if let Err(error) = saved {
            eprintln!("fah-tray: cannot save {}: {error}", path.display());
        }
    }
    Ok(merge(causes))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_servers_list_like_web_control() {
        // The answer from the server on 2026-12-07.
        let answer = r#"["unspecified","alzheimers","cancer","huntingtons","parkinsons","influenza","diabetes","covid-19"]"#;
        assert_eq!(parse(answer).unwrap(), built_in());
    }

    #[test]
    fn a_new_cause_is_added_in_order() {
        let answer = r#"["Unspecified","cancer","Malaria","alzheimers","cancer"]"#;
        assert_eq!(
            parse(answer).unwrap(),
            vec!["any", "alzheimers", "cancer", "malaria"]
        );
        // Shown by its raw name; the known ones get friendly names.
        assert_eq!(friendly_name("malaria"), "malaria");
        assert_eq!(friendly_name("alzheimers"), "Alzheimer's");
        assert_eq!(friendly_name("any"), "Any (Folding@home chooses)");
        assert_eq!(friendly_name("covid-19"), "COVID-19");
        // Every built-in cause has a friendly name.
        for cause in BUILT_IN {
            assert_ne!(friendly_name(cause), cause);
        }
    }

    #[test]
    fn odd_answers_are_refused_or_cleaned() {
        assert!(parse("<html>Bad gateway</html>").is_err());
        assert!(parse(r#"{"causes": []}"#).is_err());
        assert!(parse(r#"["unspecified"]"#).is_err());
        assert!(parse("[]").is_err());
        // Names that could never be a cause are left out.
        let answer = r#"["cancer", "bad\"quote", "has space", "", "any"]"#;
        assert_eq!(parse(answer).unwrap(), vec!["any", "cancer"]);
    }

    #[test]
    fn known_causes_come_from_the_cache_or_the_built_in_list() {
        assert_eq!(known(None), built_in());
        let dir = std::env::temp_dir().join(format!("fah-tray-causes-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("causes.json");
        assert_eq!(known(Some(&path)), built_in(), "no cache yet");
        fs::write(&path, r#"["any","cancer","malaria"]"#).unwrap();
        let causes = known(Some(&path));
        assert_eq!(causes[0], "any");
        assert!(causes.contains(&"malaria".to_string()));
        assert!(causes.contains(&"diabetes".to_string()), "built-in kept");
        fs::write(&path, "not json").unwrap();
        assert_eq!(known(Some(&path)), built_in(), "a broken cache is ignored");
        fs::remove_dir_all(&dir).unwrap();
    }

    /// Asks the real server. Run with `cargo test -- --ignored` online.
    #[test]
    #[ignore = "needs the internet"]
    fn live_server() {
        let causes = refresh(None).unwrap();
        println!("{causes:?}");
        assert_eq!(causes[0], "any");
        assert!(causes.contains(&"cancer".to_string()));
    }
}
