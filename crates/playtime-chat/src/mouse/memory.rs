//! Confirm-gated durable cross-session memory tool for Mouse.
//!
//! `playtime-chat` treats `<memory_file>` as **read-only**: `memory(action="list")`
//! reads confirmed entries, while `remember` and `forget` validate arguments and
//! return a structured `pending_confirmation: true` proposal for the operator UI
//! (`Confirm & Save` / `Confirm & Forget`). Mouse can never directly overwrite or
//! wipe long-term memory.

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::fs;
use std::path::Path;

pub const VALID_TOPICS: &[&str] = &["place", "object", "hazard", "preference", "lesson"];
const MAX_SUMMARY_CHARS: usize = 280;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct MemoryEntry {
    pub key: String,
    pub topic: String,
    pub summary: String,
    #[serde(default)]
    pub pinned: bool,
    #[serde(default)]
    pub updated_at: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct MemoryFile {
    #[serde(default = "default_version")]
    pub version: u32,
    #[serde(default = "default_enabled")]
    pub enabled: bool,
    #[serde(default)]
    pub entries: Vec<MemoryEntry>,
}

fn default_version() -> u32 {
    1
}

fn default_enabled() -> bool {
    true
}

impl Default for MemoryFile {
    fn default() -> Self {
        Self {
            version: 1,
            enabled: true,
            entries: Vec::new(),
        }
    }
}

pub fn is_valid_key(key: &str) -> bool {
    (2..=48).contains(&key.len())
        && key
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'_' | b'-'))
}

pub fn load_memory_file(path: &Path) -> MemoryFile {
    let Ok(bytes) = fs::read(path) else {
        return MemoryFile::default();
    };
    serde_json::from_slice(&bytes).unwrap_or_default()
}

pub fn handle_memory_tool(memory_path: Option<&Path>, args: &Value) -> Value {
    let Some(path) = memory_path else {
        return match args.get("action").and_then(Value::as_str) {
            Some("list") => json!({
                "ok": true,
                "enabled": false,
                "count": 0,
                "entries": [],
                "note": "Durable memory file is not attached for this run.",
            }),
            _ => json!({
                "ok": false,
                "reason": "memory_disabled",
                "error": "Durable memory file is not attached for this run.",
            }),
        };
    };

    let store = load_memory_file(path);
    match args.get("action").and_then(Value::as_str) {
        Some("list") => {
            if !store.enabled {
                return json!({
                    "ok": true,
                    "enabled": false,
                    "count": 0,
                    "entries": [],
                    "note": "Durable memory is currently toggled OFF by the operator.",
                });
            }
            json!({
                "ok": true,
                "enabled": true,
                "count": store.entries.len(),
                "entries": store.entries,
            })
        }
        Some("remember") => {
            if !store.enabled {
                return json!({
                    "ok": false,
                    "reason": "memory_disabled",
                    "error": "Durable memory is currently toggled OFF by the operator.",
                });
            }
            let Some(key) = args
                .get("key")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|k| is_valid_key(k))
            else {
                return json!({
                    "ok": false,
                    "error": "key must be a lowercase slug (2..=48 chars of a-z, 0-9, _, -)",
                });
            };
            let Some(topic) = args
                .get("topic")
                .and_then(Value::as_str)
                .filter(|t| VALID_TOPICS.contains(t))
            else {
                return json!({
                    "ok": false,
                    "error": "topic must be one of: place, object, hazard, preference, lesson",
                });
            };
            let Some(summary) = args
                .get("summary")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty() && s.chars().count() <= MAX_SUMMARY_CHARS)
            else {
                return json!({
                    "ok": false,
                    "error": "summary must be 1..=280 characters",
                });
            };
            let existing = store.entries.iter().find(|e| e.key == key);
            let pinned = args
                .get("pinned")
                .and_then(Value::as_bool)
                .unwrap_or_else(|| {
                    existing
                        .map(|e| e.pinned)
                        .unwrap_or_else(|| matches!(topic, "hazard" | "preference"))
                });
            json!({
                "ok": true,
                "pending_confirmation": true,
                "action": "remember",
                "key": key,
                "topic": topic,
                "summary": summary,
                "pinned": pinned,
                "is_update": existing.is_some(),
                "previous_summary": existing.map(|e| e.summary.as_str()),
                "previous_topic": existing.map(|e| e.topic.as_str()),
                "message": "Queued for operator Confirm & Save (not written until confirmed).",
            })
        }
        Some("forget") => {
            if !store.enabled {
                return json!({
                    "ok": false,
                    "reason": "memory_disabled",
                    "error": "Durable memory is currently toggled OFF by the operator.",
                });
            }
            let Some(key) = args
                .get("key")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|k| is_valid_key(k))
            else {
                return json!({
                    "ok": false,
                    "error": "key must be a valid lowercase slug",
                });
            };
            let Some(existing) = store.entries.iter().find(|e| e.key == key) else {
                return json!({
                    "ok": false,
                    "error": format!("unknown memory key: {key}"),
                });
            };
            json!({
                "ok": true,
                "pending_confirmation": true,
                "action": "forget",
                "key": key,
                "topic": existing.topic,
                "previous_summary": existing.summary,
                "message": "Queued for operator Confirm & Forget (not deleted until confirmed).",
            })
        }
        _ => json!({
            "ok": false,
            "error": "action must be list, remember, or forget",
        }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn memory_tool_reads_confirmed_entries_and_never_mutates_disk_directly() {
        let dir = std::env::temp_dir().join(format!(
            "playtime-mouse-mem-tool-{}",
            playtime_local::Token::generate().unwrap().expose()
        ));
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("memory.json");
        let seed = MemoryFile {
            version: 1,
            enabled: true,
            entries: vec![MemoryEntry {
                key: "red_low_box".into(),
                topic: "hazard".into(),
                summary: "Low red box sits below the LiDAR plane.".into(),
                pinned: true,
                updated_at: "2026-12-26T00:00:00Z".into(),
            }],
        };
        let raw_before = serde_json::to_vec_pretty(&seed).unwrap();
        fs::write(&path, &raw_before).unwrap();

        let listed = handle_memory_tool(Some(&path), &json!({"action": "list"}));
        assert_eq!(listed["ok"], true);
        assert_eq!(listed["count"], 1);
        assert_eq!(listed["entries"][0]["key"], "red_low_box");

        let rem = handle_memory_tool(
            Some(&path),
            &json!({
                "action": "remember",
                "key": "green_totoro",
                "topic": "object",
                "summary": "Green Totoro plush near the carpet edge.",
                "pinned": false
            }),
        );
        assert_eq!(rem["ok"], true);
        assert_eq!(rem["pending_confirmation"], true);
        assert_eq!(rem["is_update"], false);

        let fgt = handle_memory_tool(
            Some(&path),
            &json!({"action": "forget", "key": "red_low_box"}),
        );
        assert_eq!(fgt["ok"], true);
        assert_eq!(fgt["pending_confirmation"], true);
        assert_eq!(
            fgt["previous_summary"],
            "Low red box sits below the LiDAR plane."
        );

        // Disk file MUST be completely unchanged until operator confirms in UI.
        assert_eq!(fs::read(&path).unwrap(), raw_before);

        // Unknown key cannot be forgotten.
        let bad = handle_memory_tool(Some(&path), &json!({"action": "forget", "key": "missing"}));
        assert_eq!(bad["ok"], false);

        let _ = fs::remove_dir_all(&dir);
    }
}
