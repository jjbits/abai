//! The audit log (contract section 10): one JSON line per act of control,
//! written by the harness (the real one or the stub's null harness), readable
//! back by the agent.

use std::fs::{File, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};

use serde_json::{Map, Value};

use crate::manifest::DecisionDecl;
use crate::time::{now_ms, rfc3339};

/// The most bytes of a reason, an error or a name a line keeps.
pub const TEXT_CAP: usize = 512;
/// The most bytes of a value's JSON a line keeps as the value itself.
pub const VALUE_CAP: usize = 512;
/// The most bytes of a name, an id or an address from the network a
/// message line keeps.
pub const FIELD_CAP: usize = 256;

/// A text cut to at most `cap` bytes, on a UTF-8 boundary.
pub fn cut(text: &str, cap: usize) -> String {
    crate::manifest::cut_utf8(text, cap).to_string()
}

/// A value as a line keeps it: itself when its compact JSON is at most
/// 512 bytes, else `{"truncated": true, "bytes": <the JSON's length>,
/// "head": <the JSON's first 512 bytes>}`, so the line stays JSON.
pub fn cap_value(value: &Value) -> Value {
    let json = value.to_string();
    if json.len() <= VALUE_CAP {
        return value.clone();
    }
    serde_json::json!({
        "truncated": true,
        "bytes": json.len(),
        "head": cut(&json, VALUE_CAP),
    })
}

/// What a line keeps of a decision's value: never the value itself. A
/// decision with `options` keeps the option chosen; any other value
/// keeps whether it changed something (a non-empty object).
pub fn summarize_answer(decision: &DecisionDecl, value: &Value) -> Value {
    match value {
        Value::String(option) if decision.options.is_some() => {
            serde_json::json!({"option": option})
        }
        Value::Object(fields) => serde_json::json!({"changed": !fields.is_empty()}),
        _ => serde_json::json!({"changed": false}),
    }
}

/// One line of the log, being built. Whatever order the builder is
/// called in, the line starts `ts`, `pid`, `conn`, `act`, `name`; the
/// other fields follow in the order they were added.
///
/// The acts: `knob`, `capability`, `decision`, `turn`, `lifecycle`,
/// `counters`, `message`, `update`, and the Rust harness's own
/// `touchpoint`. The outcomes: `ok`, `error`, `forbidden`, `agent`,
/// `default`, `failed`; why an act was refused or defaulted is its
/// `cause` (`unknown`, `invalid`, `denied`, `timeout`, `error`,
/// `detached`, `forbidden`, ...).
#[derive(Debug, Clone, PartialEq)]
pub struct Entry {
    ts: String,
    pid: Option<u32>,
    conn: Option<String>,
    fields: Map<String, Value>,
}

impl Entry {
    /// An entry for an act on a named thing, stamped with the time now.
    pub fn new(act: &str, name: &str) -> Self {
        let mut fields = Map::new();
        fields.insert("act".to_string(), Value::String(act.to_string()));
        fields.insert("name".to_string(), Value::String(cut(name, TEXT_CAP)));
        Self {
            ts: rfc3339(now_ms()),
            pid: None,
            conn: None,
            fields,
        }
    }

    /// The program's process id; it goes right after `ts`.
    pub fn pid(mut self, pid: u32) -> Self {
        self.pid = Some(pid);
        self
    }

    /// The connection that acted (`direct`, `k1`); it goes right after
    /// `pid`.
    pub fn conn(mut self, conn: &str) -> Self {
        self.conn = Some(conn.to_string());
        self
    }

    /// How the act ended: `ok`, `error`, `forbidden`, `agent`,
    /// `default`, `failed` (and a `touchpoint`'s or an `update`'s own
    /// words).
    pub fn outcome(self, outcome: &str) -> Self {
        self.text("outcome", outcome)
    }

    /// A short text field, cut to 512 bytes.
    pub fn text(self, key: &str, text: &str) -> Self {
        self.raw(key, Value::String(cut(text, TEXT_CAP)))
    }

    /// A text field that is left out when there is nothing to say.
    pub fn maybe(self, key: &str, text: Option<&str>) -> Self {
        match text {
            Some(text) if !text.is_empty() => self.text(key, text),
            _ => self,
        }
    }

    /// A value, capped (see `cap_value`).
    pub fn value(self, key: &str, value: &Value) -> Self {
        self.raw(key, cap_value(value))
    }

    /// A field as it is given: the caller has bounded it.
    pub fn raw(mut self, key: &str, value: Value) -> Self {
        self.fields.insert(key.to_string(), value);
        self
    }

    /// A count or a duration.
    pub fn number(self, key: &str, number: u64) -> Self {
        self.raw(key, Value::from(number))
    }

    /// Milliseconds the act took.
    pub fn ms(self, ms: u64) -> Self {
        self.number("ms", ms)
    }

    /// The entry as a value, its fields in the line's order.
    pub fn into_value(self) -> Value {
        let mut map = Map::new();
        map.insert("ts".to_string(), Value::String(self.ts));
        if let Some(pid) = self.pid {
            map.insert("pid".to_string(), Value::from(pid));
        }
        if let Some(conn) = self.conn {
            map.insert("conn".to_string(), Value::String(conn));
        }
        map.extend(self.fields);
        Value::Object(map)
    }
}

/// Milliseconds since `started`, for a line's `ms`.
pub fn elapsed_ms(started: std::time::Instant) -> u64 {
    u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX)
}

/// The audit log of one program.
#[derive(Debug)]
pub struct AuditLog {
    path: PathBuf,
    file: Option<File>,
    failed: Option<String>,
}

/// Where a manifest's audit path is: `~/` is the home directory, and a
/// relative path is under the program's root, or the working directory
/// when the root is not known.
pub fn resolve(declared: &str, root: Option<&Path>, home: Option<&Path>) -> PathBuf {
    if let (Some(rest), Some(home)) = (declared.strip_prefix("~/"), home) {
        return home.join(rest);
    }
    let path = Path::new(declared);
    match root {
        Some(root) if path.is_relative() => root.join(path),
        _ => path.to_path_buf(),
    }
}

impl AuditLog {
    /// Open the log for appending, making its directory. A log that
    /// cannot be opened is kept as failed: the acts go on and `failed`
    /// says why nothing is recorded.
    pub fn open(path: PathBuf) -> Self {
        let opened = (|| {
            if let Some(dir) = path.parent() {
                std::fs::create_dir_all(dir)?;
            }
            let mut options = OpenOptions::new();
            options.create(true).append(true);
            #[cfg(unix)]
            std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
            options.open(&path)
        })();
        match opened {
            Ok(file) => Self {
                path,
                file: Some(file),
                failed: None,
            },
            Err(error) => Self {
                path,
                file: None,
                failed: Some(error.to_string()),
            },
        }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Why the log cannot be written, when it cannot.
    pub fn failed(&self) -> Option<&str> {
        self.failed.as_deref()
    }

    /// Append one line. Returns whether it was written.
    pub fn record(&mut self, entry: Entry) -> bool {
        let Some(file) = self.file.as_mut() else {
            return false;
        };
        let mut line = entry.into_value().to_string();
        line.push('\n');
        match file.write_all(line.as_bytes()) {
            Ok(()) => true,
            Err(error) => {
                self.failed = Some(error.to_string());
                self.file = None;
                false
            }
        }
    }

    /// The last `limit` lines, oldest first. A line that is not JSON is
    /// kept as text.
    pub fn tail(&self, limit: usize) -> Vec<Value> {
        let Ok(text) = std::fs::read_to_string(&self.path) else {
            return Vec::new();
        };
        let lines: Vec<&str> = text.lines().filter(|line| !line.is_empty()).collect();
        lines[lines.len().saturating_sub(limit)..]
            .iter()
            .map(|line| {
                serde_json::from_str(line).unwrap_or_else(|_| Value::String(line.to_string()))
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn temp(label: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "abai-audit-{label}-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        dir
    }

    #[test]
    fn lines_are_appended_and_read_back() {
        let dir = temp("append");
        let path = dir.join("deep/audit.jsonl");
        let mut log = AuditLog::open(path.clone());
        assert_eq!(log.failed(), None);
        assert!(
            log.record(
                Entry::new("knob", "step")
                    .value("value", &json!(5))
                    .outcome("ok")
                    .maybe("consent", None)
                    .text("reason", "the queue is long")
                    .ms(0)
                    .conn("direct")
                    .pid(42)
            )
        );
        assert!(
            log.record(
                Entry::new("capability", "reset")
                    .outcome("error")
                    .text("cause", "timeout")
                    .ms(5000)
            )
        );
        drop(log);

        // a second open appends
        let mut log = AuditLog::open(path.clone());
        assert!(log.record(Entry::new("turn", "lap").outcome("ok")));
        let lines = log.tail(10);
        assert_eq!(lines.len(), 3);
        assert_eq!(lines[0]["act"], "knob");
        assert_eq!(lines[0]["value"], 5);
        assert_eq!(lines[0]["reason"], "the queue is long");
        assert!(lines[0].get("consent").is_none());
        assert!(lines[0]["ts"].as_str().unwrap().ends_with('Z'));
        assert_eq!(lines[1]["ms"], 5000);
        assert_eq!(log.tail(1)[0]["name"], "lap");
        // ts, pid and conn come first whenever they were added
        let text = std::fs::read_to_string(&path).unwrap();
        let first: Map<String, Value> = serde_json::from_str(text.lines().next().unwrap()).unwrap();
        let keys: Vec<&str> = first.keys().map(String::as_str).collect();
        assert_eq!(
            keys,
            [
                "ts", "pid", "conn", "act", "name", "value", "outcome", "reason", "ms"
            ]
        );
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn long_texts_are_cut_and_long_values_capped() {
        let entry = Entry::new("capability", &"n".repeat(600))
            .text("reason", &"é".repeat(400))
            .value("params", &json!({"text": "x".repeat(5000)}))
            .into_value();
        assert_eq!(entry["name"].as_str().unwrap().len(), 512);
        assert_eq!(entry["reason"].as_str().unwrap().len(), 512);
        assert_eq!(entry["params"]["truncated"], true);
        assert_eq!(entry["params"]["head"].as_str().unwrap().len(), 512);
    }

    #[test]
    fn a_short_value_is_kept_as_itself() {
        let value = json!({"step": 5, "why": "short"});
        assert_eq!(cap_value(&value), value);
        // exactly at the cap is still itself
        let at = Value::String("x".repeat(VALUE_CAP - 2));
        assert_eq!(at.to_string().len(), 512);
        assert_eq!(cap_value(&at), at);
    }

    #[test]
    fn a_value_over_the_cap_becomes_its_head() {
        // a string of 511 bytes is 513 bytes of JSON with its quotes
        let over = Value::String("x".repeat(511));
        assert_eq!(over.to_string().len(), 513);
        let capped = cap_value(&over);
        let keys: Vec<&str> = capped
            .as_object()
            .unwrap()
            .keys()
            .map(String::as_str)
            .collect();
        assert_eq!(keys, ["truncated", "bytes", "head"]);
        assert_eq!(capped["truncated"], true);
        assert_eq!(capped["bytes"], 513);
        let head = capped["head"].as_str().unwrap();
        assert_eq!(head.len(), 512);
        assert_eq!(head, &over.to_string()[..512]);
    }

    #[test]
    fn a_character_across_the_cut_is_not_split() {
        // `"` then 510 bytes, then a two-byte character over bytes 511
        // and 512: the head stops before it
        let text = format!("{}é{}", "x".repeat(510), "y".repeat(10));
        let capped = cap_value(&Value::String(text.clone()));
        assert_eq!(capped["bytes"], text.len() + 2);
        let head = capped["head"].as_str().unwrap();
        assert_eq!(head.len(), 511);
        assert_eq!(head, format!("\"{}", "x".repeat(510)));
    }

    fn decision(options: Option<&[&str]>) -> DecisionDecl {
        DecisionDecl {
            name: "pick".to_string(),
            doc: String::new(),
            context: crate::manifest::Schema::default(),
            options: options.map(|options| options.iter().map(|o| o.to_string()).collect()),
            answer: None,
            default: json!(null),
            timeout: "5s".to_string(),
            policy: crate::manifest::Policy::Auto,
        }
    }

    #[test]
    fn a_decision_value_is_summarized() {
        let options = decision(Some(&["keep", "reset"]));
        let fields = decision(None);
        assert_eq!(
            summarize_answer(&options, &json!("reset")),
            json!({"option": "reset"})
        );
        assert_eq!(
            summarize_answer(&fields, &json!({"limit": 9})),
            json!({"changed": true})
        );
        assert_eq!(
            summarize_answer(&fields, &json!({})),
            json!({"changed": false})
        );
        assert_eq!(
            summarize_answer(&fields, &json!(7)),
            json!({"changed": false})
        );
        assert_eq!(
            summarize_answer(&fields, &json!(null)),
            json!({"changed": false})
        );
        assert_eq!(
            summarize_answer(&fields, &json!("reset")),
            json!({"changed": false})
        );
        // an options decision with a value that is not a string
        assert_eq!(
            summarize_answer(&options, &json!({"a": 1})),
            json!({"changed": true})
        );
    }

    #[test]
    fn a_log_that_cannot_be_opened_is_failed_not_fatal() {
        let dir = temp("blocked");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("file"), "x").unwrap();
        let mut log = AuditLog::open(dir.join("file/audit.jsonl"));
        assert!(log.failed().is_some());
        assert!(!log.record(Entry::new("turn", "lap")));
        assert!(log.tail(5).is_empty());
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn paths_resolve_against_home_and_root() {
        let home = Path::new("/home/u");
        let root = Path::new("/repo");
        assert_eq!(
            resolve("~/.abai/audit/p.jsonl", Some(root), Some(home)),
            Path::new("/home/u/.abai/audit/p.jsonl")
        );
        assert_eq!(
            resolve("log/a.jsonl", Some(root), Some(home)),
            Path::new("/repo/log/a.jsonl")
        );
        assert_eq!(
            resolve("/var/a.jsonl", Some(root), None),
            Path::new("/var/a.jsonl")
        );
        assert_eq!(resolve("a.jsonl", None, None), Path::new("a.jsonl"));
        assert_eq!(resolve("~/a.jsonl", None, None), Path::new("~/a.jsonl"));
    }
}
