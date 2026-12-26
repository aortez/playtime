//! Durable cross-session long-term memory store, starting fixtures, and
//! deterministic prompt auto-injection for Mouse Operator Chat.
//!
//! Stored outside individual chat sessions under `<state_dir>/<bucket>/memory/`
//! (`mouse/memory/` for live rover vs `mouse-sim/memory/` for simulation, or an
//! explicit `--memory-file` override). Only the operator UI mutates this store
//! (directly in the Memory drawer or via `Confirm & Save` / `Confirm & Forget`
//! cards); `playtime-chat` reads it strictly read-only.

use serde::{Deserialize, Serialize};
use std::{
    fs::{self, OpenOptions},
    io::{self, Write},
    os::unix::fs::{DirBuilderExt, OpenOptionsExt},
    path::{Path, PathBuf},
};

pub const MEMORY_TOPICS: &[&str] = &["place", "object", "hazard", "preference", "lesson"];
pub const MAX_MEMORY_ENTRIES: usize = 64;
pub const MAX_SUMMARY_CHARS: usize = 280;
pub const MAX_PREAMBLE_CHARS: usize = 2400;

/// One operator-confirmed durable memory fact.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DurableMemoryEntry {
    pub key: String,
    pub topic: String,
    pub summary: String,
    #[serde(default)]
    pub pinned: bool,
    #[serde(default)]
    pub updated_at: String,
}

/// On-disk JSON store shared read-only with `playtime-chat --memory-file`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DurableMemoryStore {
    #[serde(default = "default_version")]
    pub version: u32,
    #[serde(default = "default_enabled")]
    pub enabled: bool,
    #[serde(default)]
    pub entries: Vec<DurableMemoryEntry>,
}

fn default_version() -> u32 {
    1
}

fn default_enabled() -> bool {
    true
}

impl Default for DurableMemoryStore {
    fn default() -> Self {
        Self {
            version: 1,
            enabled: true,
            entries: Vec::new(),
        }
    }
}

/// Metadata for one built-in or user-saved starting memory fixture.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct MemoryFixtureInfo {
    pub id: String,
    pub label: String,
    pub builtin: bool,
    pub count: usize,
}

/// Snapshot emitted via `ChatEvent::MemoryUpdated` for rendering the Memory drawer.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct MemorySnapshot {
    pub enabled: bool,
    pub path_display: String,
    pub entries: Vec<DurableMemoryEntry>,
    pub fixtures: Vec<MemoryFixtureInfo>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct CustomFixtureFile {
    #[serde(default = "default_version")]
    version: u32,
    label: String,
    #[serde(default)]
    entries: Vec<DurableMemoryEntry>,
}

pub fn is_valid_key(key: &str) -> bool {
    (2..=48).contains(&key.len())
        && key
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'_' | b'-'))
}

pub fn is_valid_topic(topic: &str) -> bool {
    MEMORY_TOPICS.contains(&topic)
}

/// Normalize a human-typed key or fixture name into a valid lowercase slug
/// (`a-z`, `0-9`, `_`, `-`, length 2..=48).
pub fn normalize_slug(raw: &str) -> Option<String> {
    let mut out = String::with_capacity(raw.len().min(48));
    let mut prev_sep = false;
    for ch in raw.trim().chars() {
        let lower = ch.to_ascii_lowercase();
        if lower.is_ascii_lowercase() || lower.is_ascii_digit() {
            out.push(lower);
            prev_sep = false;
        } else if matches!(lower, '_' | '-' | ' ' | '.' | '/') && !out.is_empty() && !prev_sep {
            out.push(if lower == '-' { '-' } else { '_' });
            prev_sep = true;
        }
        if out.len() >= 48 {
            break;
        }
    }
    while out.ends_with(['_', '-']) {
        out.pop();
    }
    is_valid_key(&out).then_some(out)
}

fn topic_rank(topic: &str) -> u8 {
    match topic {
        "hazard" => 0,
        "preference" => 1,
        "place" => 2,
        "object" => 3,
        "lesson" => 4,
        _ => 5,
    }
}

impl DurableMemoryStore {
    pub fn load(path: &Path) -> Self {
        let Ok(bytes) = fs::read(path) else {
            return Self::default();
        };
        let mut store = serde_json::from_slice::<Self>(&bytes).unwrap_or_default();
        store.sort_entries();
        store
    }

    pub fn save(&self, path: &Path) -> io::Result<()> {
        if let Some(parent) = path.parent() {
            ensure_private_dir(parent)?;
        }
        let mut copy = self.clone();
        copy.sort_entries();
        let bytes = serde_json::to_vec_pretty(&copy)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
        write_atomic_private(path, &bytes)
    }

    pub fn sort_entries(&mut self) {
        self.entries.sort_by(|a, b| {
            b.pinned
                .cmp(&a.pinned)
                .then_with(|| topic_rank(&a.topic).cmp(&topic_rank(&b.topic)))
                .then_with(|| a.key.cmp(&b.key))
        });
    }

    /// Upsert an entry by key. Returns `Ok(true)` if an existing entry was
    /// updated, `Ok(false)` if a new entry was inserted.
    pub fn upsert(
        &mut self,
        raw_key: &str,
        topic: &str,
        raw_summary: &str,
        pinned: bool,
        updated_at: &str,
    ) -> Result<bool, String> {
        let key = normalize_slug(raw_key).ok_or_else(|| {
            "Key must normalize to 2..=48 lowercase letters, digits, '_' or '-'.".to_owned()
        })?;
        let topic = topic.trim();
        if !is_valid_topic(topic) {
            return Err(format!(
                "Topic must be one of: {}.",
                MEMORY_TOPICS.join(", ")
            ));
        }
        let summary = raw_summary.trim();
        if summary.is_empty() {
            return Err("Summary cannot be empty.".to_owned());
        }
        if summary.chars().count() > MAX_SUMMARY_CHARS {
            return Err(format!("Summary exceeds {MAX_SUMMARY_CHARS} characters."));
        }
        if let Some(existing) = self.entries.iter_mut().find(|e| e.key == key) {
            existing.topic = topic.to_owned();
            existing.summary = summary.to_owned();
            existing.pinned = pinned;
            existing.updated_at = updated_at.to_owned();
            self.sort_entries();
            return Ok(true);
        }
        if self.entries.len() >= MAX_MEMORY_ENTRIES {
            return Err(format!(
                "Durable memory is full ({MAX_MEMORY_ENTRIES} entries); forget or wipe entries first."
            ));
        }
        self.entries.push(DurableMemoryEntry {
            key,
            topic: topic.to_owned(),
            summary: summary.to_owned(),
            pinned,
            updated_at: updated_at.to_owned(),
        });
        self.sort_entries();
        Ok(false)
    }

    pub fn forget(&mut self, key: &str) -> bool {
        let before = self.entries.len();
        self.entries.retain(|e| e.key != key);
        self.entries.len() != before
    }

    pub fn toggle_pin(&mut self, key: &str, updated_at: &str) -> bool {
        if let Some(entry) = self.entries.iter_mut().find(|e| e.key == key) {
            entry.pinned = !entry.pinned;
            entry.updated_at = updated_at.to_owned();
            self.sort_entries();
            true
        } else {
            false
        }
    }

    pub fn wipe(&mut self) {
        self.entries.clear();
    }

    /// Render the bounded auto-injection block for the model prompt, or `None`
    /// when durable memory is disabled or empty.
    pub fn render_auto_inject_block(&self) -> Option<String> {
        if !self.enabled || self.entries.is_empty() {
            return None;
        }
        let mut sorted = self.entries.clone();
        sorted.sort_by(|a, b| {
            b.pinned
                .cmp(&a.pinned)
                .then_with(|| topic_rank(&a.topic).cmp(&topic_rank(&b.topic)))
                .then_with(|| a.key.cmp(&b.key))
        });

        let header = "[Durable long-term memory — operator-confirmed facts]\n\
Treat these as cross-session facts (live sensors still override stale details; use `memory` to propose updates/forgets):\n";
        let footer = "[/Durable long-term memory]";
        let mut body = String::from(header);
        let mut included = 0usize;
        let reserved = footer.len() + 96;

        for entry in &sorted {
            let tag = if entry.pinned {
                format!("{}|pinned", entry.topic)
            } else {
                entry.topic.clone()
            };
            let summary = entry.summary.replace(['\r', '\n'], " ");
            let line = format!("- [{tag}] {}: {summary}\n", entry.key);
            if body.len() + line.len() + reserved > MAX_PREAMBLE_CHARS && included > 0 {
                break;
            }
            body.push_str(&line);
            included += 1;
        }
        let omitted = sorted.len().saturating_sub(included);
        if omitted > 0 {
            body.push_str(&format!(
                "- (... {omitted} more entry/entries; call memory(action=\"list\") to inspect all)\n"
            ));
        }
        body.push_str(footer);
        Some(body)
    }

    /// Deterministic signature identifying the exact injected memory state.
    pub fn auto_inject_signature(&self) -> String {
        if !self.enabled {
            return "off".into();
        }
        match self.render_auto_inject_block() {
            None => "empty".into(),
            Some(block) => format!("v1:{}", fnv1a_hex(block.as_bytes())),
        }
    }
}

/// Compose the wire prompt sent to `playtime-chat --prompt` while tracking the
/// signature of the last memory snapshot injected into this chat session.
///
/// - Turn 1 with empty/OFF memory: untouched `user_prompt` (0 extra tokens).
/// - Turn 1 with populated ON memory: prepends the compact memory block.
/// - Later turns with unchanged memory: untouched `user_prompt` (no duplicate bloat).
/// - Mid-chat update/fixture load: prepends the new snapshot once.
/// - Mid-chat wipe or OFF toggle after prior injection: prepends a one-line clear notice.
pub fn compose_prompt_with_memory(
    user_prompt: &str,
    store: &DurableMemoryStore,
    last_injected_sig: Option<&str>,
) -> (String, String) {
    let cur_sig = store.auto_inject_signature();
    if last_injected_sig == Some(cur_sig.as_str()) {
        return (user_prompt.to_owned(), cur_sig);
    }
    if let Some(block) = store.render_auto_inject_block() {
        return (format!("{block}\n\n{user_prompt}"), cur_sig);
    }
    if last_injected_sig.is_some_and(|prev| prev.starts_with("v1:")) {
        let notice = "[Durable long-term memory update: durable memory was cleared or disabled by the operator; disregard earlier durable memory entries.]";
        return (format!("{notice}\n\n{user_prompt}"), cur_sig);
    }
    (user_prompt.to_owned(), cur_sig)
}

fn builtin_fixtures() -> Vec<(String, String, Vec<DurableMemoryEntry>)> {
    vec![
        (
            "builtin:blank".into(),
            "Blank (fresh start)".into(),
            Vec::new(),
        ),
        (
            "builtin:living_room".into(),
            "Living room starter".into(),
            vec![
                DurableMemoryEntry {
                    key: "carpet_hardwood_seam".into(),
                    topic: "hazard".into(),
                    summary: "Carpet-to-hardwood edge can catch wheels at shallow angles; cross squarely and watch for weak_turn or stall.".into(),
                    pinned: true,
                    updated_at: "fixture".into(),
                },
                DurableMemoryEntry {
                    key: "chair_legs_low_profile".into(),
                    topic: "hazard".into(),
                    summary: "Thin chair legs and low clutter can sit below the 2D LiDAR plane; check the 8x8 front ToF depth sensor before moving.".into(),
                    pinned: true,
                    updated_at: "fixture".into(),
                },
                DurableMemoryEntry {
                    key: "dock_tether_rule".into(),
                    topic: "preference".into(),
                    summary: "Stay parked while tethered or charging; verify tether_state=disconnected in get_vitals before wheel moves.".into(),
                    pinned: true,
                    updated_at: "fixture".into(),
                },
                DurableMemoryEntry {
                    key: "fixed_front_camera".into(),
                    topic: "lesson".into(),
                    summary: "Front camera is fixed to the chassis; use survey_from_here or chassis pivots to inspect other directions.".into(),
                    pinned: false,
                    updated_at: "fixture".into(),
                },
            ],
        ),
        (
            "builtin:sim_room".into(),
            "Sim test room starter".into(),
            vec![
                DurableMemoryEntry {
                    key: "red_low_box".into(),
                    topic: "hazard".into(),
                    summary: "Low red obstacle box ahead of origin sits below the 2D LiDAR plane; detect it with front ToF or look before driving straight.".into(),
                    pinned: true,
                    updated_at: "fixture".into(),
                },
                DurableMemoryEntry {
                    key: "sim_room_tags".into(),
                    topic: "place".into(),
                    summary: "Simulated test room contains numbered visual tags (Tag 1, Tag 2) useful for heading and landmark checks.".into(),
                    pinned: false,
                    updated_at: "fixture".into(),
                },
            ],
        ),
    ]
}

pub fn fixtures_dir_for_memory_file(memory_path: &Path) -> PathBuf {
    memory_path
        .parent()
        .unwrap_or_else(|| Path::new("."))
        .join("fixtures")
}

pub fn list_fixtures(fixtures_dir: &Path) -> Vec<MemoryFixtureInfo> {
    let mut out: Vec<MemoryFixtureInfo> = builtin_fixtures()
        .into_iter()
        .map(|(id, label, entries)| MemoryFixtureInfo {
            id,
            label,
            builtin: true,
            count: entries.len(),
        })
        .collect();

    let mut custom = Vec::new();
    if let Ok(rd) = fs::read_dir(fixtures_dir) {
        for entry in rd.flatten() {
            let path = entry.path();
            if path.extension().and_then(|e| e.to_str()) != Some("json") {
                continue;
            }
            let Some(stem) = path.file_stem().and_then(|s| s.to_str()) else {
                continue;
            };
            if !is_valid_key(stem) {
                continue;
            }
            if let Ok(bytes) = fs::read(&path)
                && let Ok(parsed) = serde_json::from_slice::<CustomFixtureFile>(&bytes)
            {
                custom.push(MemoryFixtureInfo {
                    id: format!("custom:{stem}"),
                    label: parsed.label,
                    builtin: false,
                    count: parsed.entries.len(),
                });
            }
        }
    }
    custom.sort_by(|a, b| a.label.to_lowercase().cmp(&b.label.to_lowercase()));
    out.extend(custom);
    out
}

pub fn load_fixture_entries(
    fixtures_dir: &Path,
    fixture_id: &str,
) -> Result<(String, Vec<DurableMemoryEntry>), String> {
    for (id, label, entries) in builtin_fixtures() {
        if id == fixture_id {
            return Ok((label, entries));
        }
    }
    if let Some(slug) = fixture_id.strip_prefix("custom:") {
        if !is_valid_key(slug) {
            return Err("Invalid fixture identifier.".into());
        }
        let path = fixtures_dir.join(format!("{slug}.json"));
        let bytes = fs::read(&path).map_err(|e| format!("Failed to read fixture '{slug}': {e}"))?;
        let parsed = serde_json::from_slice::<CustomFixtureFile>(&bytes)
            .map_err(|e| format!("Invalid fixture '{slug}': {e}"))?;
        return Ok((parsed.label, parsed.entries));
    }
    Err(format!("Unknown memory fixture: {fixture_id}"))
}

pub fn save_custom_fixture(
    fixtures_dir: &Path,
    name: &str,
    entries: &[DurableMemoryEntry],
) -> Result<MemoryFixtureInfo, String> {
    let label = name.trim();
    if label.is_empty() {
        return Err("Enter a fixture name first.".into());
    }
    let slug = normalize_slug(label)
        .ok_or_else(|| "Fixture name must include at least 2 letters or digits.".to_owned())?;
    ensure_private_dir(fixtures_dir)
        .map_err(|e| format!("Failed to create fixtures directory: {e}"))?;
    let file = CustomFixtureFile {
        version: 1,
        label: label.to_owned(),
        entries: entries.to_vec(),
    };
    let bytes = serde_json::to_vec_pretty(&file)
        .map_err(|e| format!("Failed to serialize fixture: {e}"))?;
    write_atomic_private(&fixtures_dir.join(format!("{slug}.json")), &bytes)
        .map_err(|e| format!("Failed to write fixture: {e}"))?;
    Ok(MemoryFixtureInfo {
        id: format!("custom:{slug}"),
        label: label.to_owned(),
        builtin: false,
        count: entries.len(),
    })
}

pub fn build_snapshot(memory_path: &Path) -> MemorySnapshot {
    let store = DurableMemoryStore::load(memory_path);
    let fixtures_dir = fixtures_dir_for_memory_file(memory_path);
    MemorySnapshot {
        enabled: store.enabled,
        path_display: memory_path.display().to_string(),
        entries: store.entries,
        fixtures: list_fixtures(&fixtures_dir),
    }
}

fn fnv1a_hex(bytes: &[u8]) -> String {
    let mut hash: u64 = 0xcbf29ce484222325;
    for &b in bytes {
        hash ^= u64::from(b);
        hash = hash.wrapping_mul(0x100000001b3);
    }
    format!("{hash:016x}")
}

fn ensure_private_dir(path: &Path) -> io::Result<()> {
    if path.exists() {
        return Ok(());
    }
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(path)
}

fn write_atomic_private(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let tmp = path.with_extension("tmp");
    let mut file = OpenOptions::new()
        .create(true)
        .truncate(true)
        .write(true)
        .mode(0o600)
        .open(&tmp)?;
    file.write_all(bytes)?;
    file.sync_all()?;
    fs::rename(&tmp, path)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn slug_normalization_and_store_crud_sort_deterministically() {
        assert_eq!(
            normalize_slug("  Front Rug Edge! "),
            Some("front_rug_edge".into())
        );
        assert_eq!(normalize_slug("x"), None);

        let mut store = DurableMemoryStore::default();
        assert!(
            !store
                .upsert(
                    "totoro_plush",
                    "object",
                    "Green Totoro plush near the carpet seam.",
                    false,
                    "2026-12-26T00:00:00Z"
                )
                .unwrap()
        );
        assert!(
            !store
                .upsert(
                    "low_box",
                    "hazard",
                    "Low obstacle sits below LiDAR plane.",
                    true,
                    "2026-12-26T00:00:01Z"
                )
                .unwrap()
        );
        // Pinned entry sorts ahead of unpinned.
        assert_eq!(store.entries[0].key, "low_box");
        assert_eq!(store.entries[1].key, "totoro_plush");

        // Update existing key in place.
        assert!(
            store
                .upsert(
                    "totoro_plush",
                    "object",
                    "Green Totoro plush moved to the east corner.",
                    true,
                    "2026-12-26T00:00:02Z"
                )
                .unwrap()
        );
        assert_eq!(store.entries.len(), 2);
        assert!(store.entries.iter().all(|e| e.pinned));

        assert!(store.toggle_pin("totoro_plush", "2026-12-26T00:00:03Z"));
        assert!(!store.entries[1].pinned);

        assert!(store.forget("low_box"));
        assert_eq!(store.entries.len(), 1);
        store.wipe();
        assert!(store.entries.is_empty());
    }

    #[test]
    fn auto_inject_preamble_tracks_signatures_deltas_and_wipes() {
        let mut store = DurableMemoryStore::default();
        // Turn 1 with empty store: zero extra tokens.
        let (wire1, sig1) = compose_prompt_with_memory("Look around", &store, None);
        assert_eq!(wire1, "Look around");
        assert_eq!(sig1, "empty");

        // Populate a memory entry: next turn injects preamble.
        store
            .upsert(
                "red_box",
                "hazard",
                "Red low box sits ahead of start.",
                true,
                "2026-12-26T00:00:00Z",
            )
            .unwrap();
        let (wire2, sig2) = compose_prompt_with_memory("Check ahead", &store, Some(&sig1));
        assert!(wire2.starts_with("[Durable long-term memory"));
        assert!(wire2.contains("[hazard|pinned] red_box: Red low box sits ahead of start."));
        assert!(wire2.ends_with("\n\nCheck ahead"));
        assert!(sig2.starts_with("v1:"));

        // Unchanged store on next turn: no duplicate preamble.
        let (wire3, sig3) = compose_prompt_with_memory("Step forward", &store, Some(&sig2));
        assert_eq!(wire3, "Step forward");
        assert_eq!(sig3, sig2);

        // Wipe mid-chat: emits one-line clear notice so earlier injected facts are invalidated.
        store.wipe();
        let (wire4, sig4) = compose_prompt_with_memory("Start fresh", &store, Some(&sig3));
        assert!(wire4.contains("cleared or disabled"));
        assert!(wire4.ends_with("\n\nStart fresh"));
        assert_eq!(sig4, "empty");

        // Follow-up while still wiped: clean prompt again.
        let (wire5, sig5) = compose_prompt_with_memory("Anything new?", &store, Some(&sig4));
        assert_eq!(wire5, "Anything new?");
        assert_eq!(sig5, "empty");
    }

    #[test]
    fn fixtures_list_load_and_save_custom_round_trip() {
        let tmp =
            std::env::temp_dir().join(format!("playtime-mem-fixtures-{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        let mem_path = tmp.join("memory.json");
        let fixtures_dir = fixtures_dir_for_memory_file(&mem_path);

        let initial = list_fixtures(&fixtures_dir);
        assert!(
            initial
                .iter()
                .any(|f| f.id == "builtin:blank" && f.count == 0)
        );
        assert!(
            initial
                .iter()
                .any(|f| f.id == "builtin:living_room" && f.count >= 3)
        );
        assert!(
            initial
                .iter()
                .any(|f| f.id == "builtin:sim_room" && f.count >= 2)
        );

        let (label, sim_entries) = load_fixture_entries(&fixtures_dir, "builtin:sim_room").unwrap();
        assert_eq!(label, "Sim test room starter");
        assert!(!sim_entries.is_empty());

        let saved = save_custom_fixture(&fixtures_dir, "Lab Bench v1", &sim_entries).unwrap();
        assert_eq!(saved.id, "custom:lab_bench_v1");
        assert!(!saved.builtin);

        let listed = list_fixtures(&fixtures_dir);
        assert!(listed.iter().any(|f| f.id == "custom:lab_bench_v1"));
        let (loaded_label, loaded_entries) =
            load_fixture_entries(&fixtures_dir, "custom:lab_bench_v1").unwrap();
        assert_eq!(loaded_label, "Lab Bench v1");
        assert_eq!(loaded_entries, sim_entries);

        let _ = fs::remove_dir_all(&tmp);
    }
}
