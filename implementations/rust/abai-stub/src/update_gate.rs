//! The update gate (contract section 4.6): whether this start checks for a
//! newer release. It makes no network call and runs no harness code. For a
//! program that declares no `update` it is one comparison; for one that
//! does, one read of a small file, and once a day one write of it.
//!
//! When a check is due the gate records the time itself, before the
//! harness is asked, so a start the harness then turns away (updates off
//! in the configuration, a source checkout) does not ask it again at the
//! next start.

use std::path::{Path, PathBuf};

use serde_json::{Map, Value};

use crate::env::{EnvFn, HarnessSelection};
use crate::manifest::Manifest;
use crate::time::{parse_rfc3339_utc_ms, rfc3339};

/// `off` turns updating at start off for one run; any other value is ignored.
pub const ENV_AUTOUPDATE: &str = "ABAI_AUTOUPDATE";
/// Set for the run an update starts, so the new release does not check
/// again at once: `<name>:<pid>`. It names the run, so a program that run
/// starts later, which inherits the variable, still checks for itself.
pub const ENV_UPDATED: &str = "ABAI_UPDATED";
/// The directory under the configuration directory that holds each
/// program's check time.
pub const UPDATE_DIR: &str = "update";
/// A program checks at most this often.
pub const UPDATE_INTERVAL_MS: u64 = 24 * 60 * 60 * 1000;

/// The mark for the run that replaces this process.
pub fn updated_mark(name: &str) -> String {
    format!("{name}:{}", std::process::id())
}

#[cfg(unix)]
fn parent_id() -> Option<u32> {
    Some(std::os::unix::process::parent_id())
}

#[cfg(not(unix))]
fn parent_id() -> Option<u32> {
    None
}

/// The configuration directory: `ABAI_HOME`, else `~/.abai`; None when the
/// environment names no home.
fn home_from(env: EnvFn) -> Option<PathBuf> {
    let set = |name: &str| {
        env(name)
            .map(|value| value.trim().to_string())
            .filter(|value| !value.is_empty())
    };
    set("ABAI_HOME")
        .map(PathBuf::from)
        .or_else(|| set("HOME").map(|home| Path::new(&home).join(".abai")))
}

fn safe_name(name: &str) -> bool {
    name.starts_with(|c: char| c.is_ascii_alphanumeric())
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
}

/// What the file holds, when it is a JSON object; else nothing.
fn read_stamp(path: &Path) -> Map<String, Value> {
    std::fs::read_to_string(path)
        .ok()
        .and_then(|text| serde_json::from_str::<Value>(&text).ok())
        .and_then(|value| value.as_object().cloned())
        .unwrap_or_default()
}

/// Whether a check was found due less than a day in the past. No time, or
/// one in the future: no.
fn due_lately(stamp: &Map<String, Value>, now_ms: u64) -> bool {
    stamp
        .get("due")
        .and_then(Value::as_str)
        .and_then(parse_rfc3339_utc_ms)
        .is_some_and(|due| due <= now_ms && now_ms - due < UPDATE_INTERVAL_MS)
}

fn write_stamp(dir: &Path, path: &Path, stamp: &Map<String, Value>) -> std::io::Result<()> {
    std::fs::create_dir_all(dir)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))?;
    }
    let mut temp = path.as_os_str().to_owned();
    temp.push(format!(".{}.tmp", std::process::id()));
    let temp = PathBuf::from(temp);
    let written = std::fs::write(&temp, format!("{}\n", Value::Object(stamp.clone())))
        .and_then(|()| std::fs::rename(&temp, path));
    if written.is_err() {
        let _ = std::fs::remove_file(&temp);
    }
    written
}

/// Whether a check is due at this start. When it is, the present time is
/// recorded first; when it cannot be recorded, no check is due, or every
/// start would check. The tests are the contract's, in its order.
pub fn check_due(manifest: &Manifest, harness: &HarnessSelection, env: EnvFn, now_ms: u64) -> bool {
    if manifest.update.is_none() {
        return false;
    }
    if *harness != HarnessSelection::Real {
        return false;
    }
    if env(ENV_AUTOUPDATE).is_some_and(|value| value.trim().eq_ignore_ascii_case("off")) {
        return false;
    }
    // the run an update started: this process, replaced, or its child
    if let Some(mark) = env(ENV_UPDATED) {
        let own = format!("{}:{}", manifest.name, std::process::id());
        let child = parent_id().map(|parent| format!("{}:{parent}", manifest.name));
        if mark == own || Some(mark) == child {
            return false;
        }
    }
    let Some(home) = home_from(env) else {
        return false;
    };
    if !safe_name(&manifest.name) {
        return false;
    }
    let dir = home.join(UPDATE_DIR);
    let path = dir.join(format!("{}.json", manifest.name));
    let mut stamp = read_stamp(&path);
    if due_lately(&stamp, now_ms) {
        return false;
    }
    // what the last check left (when, and how it ended) is the harness's to keep
    stamp.insert("due".to_string(), Value::String(rfc3339(now_ms)));
    write_stamp(&dir, &path, &stamp).is_ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::declare::Declarations;
    use crate::manifest::Mode;
    use std::collections::HashMap;

    const NOW: u64 = 1_796_040_000_000; // 2026-11-30T12:00:00Z

    fn home(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("abai-gate-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn declared() -> Manifest {
        Declarations::new("demo", [Mode::Turns])
            .update(
                "https://git.example.com/abaigrams/demo",
                [format!("ed25519:{}=", "A".repeat(43))],
            )
            .manifest()
            .unwrap()
    }

    fn plain() -> Manifest {
        Declarations::new("demo", [Mode::Turns]).manifest().unwrap()
    }

    fn due(
        manifest: &Manifest,
        harness: HarnessSelection,
        vars: &[(&str, &str)],
        now: u64,
    ) -> bool {
        let map: HashMap<String, String> = vars
            .iter()
            .map(|(key, value)| ((*key).to_string(), (*value).to_string()))
            .collect();
        check_due(manifest, &harness, &|name| map.get(name).cloned(), now)
    }

    fn stamp(dir: &Path) -> Value {
        serde_json::from_str(&std::fs::read_to_string(dir.join("update/demo.json")).unwrap())
            .unwrap()
    }

    #[test]
    fn a_program_that_declares_no_update_is_never_due_and_nothing_is_made() {
        let dir = home("plain");
        let at = dir.to_str().unwrap();
        assert!(!due(
            &plain(),
            HarnessSelection::Real,
            &[("ABAI_HOME", at)],
            NOW
        ));
        assert!(!dir.join("update").exists());
    }

    #[test]
    fn the_first_start_is_due_and_records_the_time_and_the_next_is_not() {
        let dir = home("first");
        let at = dir.to_str().unwrap();
        assert!(due(
            &declared(),
            HarnessSelection::Real,
            &[("ABAI_HOME", at)],
            NOW
        ));
        assert_eq!(
            stamp(&dir),
            serde_json::json!({"due": "2026-11-30T12:00:00.000Z"})
        );
        assert!(!due(
            &declared(),
            HarnessSelection::Real,
            &[("ABAI_HOME", at)],
            NOW + 1000
        ));
        assert!(!due(
            &declared(),
            HarnessSelection::Real,
            &[("ABAI_HOME", at)],
            NOW + UPDATE_INTERVAL_MS - 1
        ));
        assert!(due(
            &declared(),
            HarnessSelection::Real,
            &[("ABAI_HOME", at)],
            NOW + UPDATE_INTERVAL_MS
        ));
    }

    #[test]
    fn the_home_is_dot_abai_when_abai_home_is_not_set() {
        let dir = home("user");
        assert!(due(
            &declared(),
            HarnessSelection::Real,
            &[("HOME", dir.to_str().unwrap())],
            NOW
        ));
        assert!(dir.join(".abai/update/demo.json").exists());
    }

    #[test]
    fn what_the_last_check_left_is_kept_and_only_due_counts() {
        let dir = home("kept");
        let at = dir.to_str().unwrap();
        std::fs::create_dir_all(dir.join("update")).unwrap();
        std::fs::write(
            dir.join("update/demo.json"),
            r#"{"checked":"2026-11-30T11:59:59.000Z","latest":"0.2.0","result":"current"}"#,
        )
        .unwrap();
        assert!(due(
            &declared(),
            HarnessSelection::Real,
            &[("ABAI_HOME", at)],
            NOW
        ));
        assert_eq!(
            stamp(&dir),
            serde_json::json!({"checked": "2026-11-30T11:59:59.000Z", "latest": "0.2.0",
                "result": "current", "due": "2026-11-30T12:00:00.000Z"})
        );
    }

    #[test]
    fn no_check_under_a_null_harness_or_with_the_switch_off() {
        for harness in [
            HarnessSelection::Off,
            HarnessSelection::Null,
            HarnessSelection::Exercise,
        ] {
            let dir = home("null");
            assert!(!due(
                &declared(),
                harness,
                &[("ABAI_HOME", dir.to_str().unwrap())],
                NOW
            ));
            assert!(!dir.join("update").exists());
        }
        let dir = home("off");
        let at = dir.to_str().unwrap();
        assert!(!due(
            &declared(),
            HarnessSelection::Real,
            &[("ABAI_HOME", at), (ENV_AUTOUPDATE, " OFF ")],
            NOW
        ));
        assert!(!dir.join("update").exists());
        assert!(due(
            &declared(),
            HarnessSelection::Real,
            &[("ABAI_HOME", at), (ENV_AUTOUPDATE, "on")],
            NOW
        ));
    }

    #[test]
    fn the_run_an_update_started_does_not_check_and_another_run_does() {
        let dir = home("mark");
        let at = dir.to_str().unwrap();
        let own = updated_mark("demo");
        assert!(!due(
            &declared(),
            HarnessSelection::Real,
            &[("ABAI_HOME", at), (ENV_UPDATED, &own)],
            NOW
        ));
        #[cfg(unix)]
        {
            let child = format!("demo:{}", std::os::unix::process::parent_id());
            assert!(!due(
                &declared(),
                HarnessSelection::Real,
                &[("ABAI_HOME", at), (ENV_UPDATED, &child)],
                NOW
            ));
        }
        assert!(!dir.join("update").exists());
        for mark in [
            updated_mark("other"),
            "demo:1".to_string(),
            "1".to_string(),
            String::new(),
        ] {
            let dir = home("mark-other");
            let at = dir.to_str().unwrap();
            assert!(
                due(
                    &declared(),
                    HarnessSelection::Real,
                    &[("ABAI_HOME", at), (ENV_UPDATED, &mark)],
                    NOW
                ),
                "{mark}"
            );
        }
    }

    #[test]
    fn a_time_in_the_future_and_a_file_that_is_not_a_stamp_mean_a_check_is_due() {
        for text in [
            r#"{"due":"2026-11-30T12:01:00.000Z"}"#,
            "not json",
            "{}",
            "[]",
            "7",
            r#"{"due":7}"#,
        ] {
            let dir = home("odd");
            std::fs::create_dir_all(dir.join("update")).unwrap();
            std::fs::write(dir.join("update/demo.json"), text).unwrap();
            assert!(
                due(
                    &declared(),
                    HarnessSelection::Real,
                    &[("ABAI_HOME", dir.to_str().unwrap())],
                    NOW
                ),
                "{text}"
            );
        }
    }

    #[test]
    fn when_the_time_cannot_be_recorded_no_check_is_due() {
        let dir = home("blocked");
        // the update directory's place is taken by a file
        std::fs::write(dir.join("update"), "").unwrap();
        assert!(!due(
            &declared(),
            HarnessSelection::Real,
            &[("ABAI_HOME", dir.to_str().unwrap())],
            NOW
        ));
        assert!(!due(&declared(), HarnessSelection::Real, &[], NOW));
    }
}
