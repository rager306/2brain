//! Zero-dependency canonical JSONL wide-event logger (`2brain.log/v1`) on `stderr`.
//!
//! Never writes to `stdout` (reserved for MCP stdio transport and CLI JSON output) and never logs
//! bearer tokens, raw secrets, or note bodies.

use std::time::{SystemTime, UNIX_EPOCH};

use serde_json::{Map, Value, json};

/// Format one canonical `2brain.log/v1` wide event line for daemon lifecycle/watcher telemetry.
#[must_use]
pub(crate) fn format_daemon_event(event: &str, details: Value) -> String {
    let ts_unix = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs());
    let mut obj = Map::new();
    obj.insert("schema".into(), json!("2brain.log/v1"));
    obj.insert("ts_unix".into(), json!(ts_unix));
    obj.insert("component".into(), json!("daemon"));
    obj.insert("event".into(), json!(event));
    if let Value::Object(map) = details {
        for (k, v) in map {
            obj.insert(k, v);
        }
    }
    Value::Object(obj).to_string()
}

/// Emit one canonical `2brain.log/v1` wide event line to `stderr`.
pub(crate) fn emit_daemon_event(event: &str, details: Value) {
    eprintln!("{}", format_daemon_event(event, details));
}
