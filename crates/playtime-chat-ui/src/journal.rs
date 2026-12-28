//! Cross-project reusable Field Journal store (`<session>/journal/`).
//!
//! Persists structured entries (`journal.json`), copies generated diagrams/sketches
//! safely into `images/` so clearing `/scratch` never breaks past entries, and
//! regenerates a portable human-readable `journal.md` on every update.

use serde::{Deserialize, Serialize};
use std::{
    fs, io,
    path::{Path, PathBuf},
};

const MAX_JOURNAL_ENTRIES: usize = 64;
const MAX_IMAGE_BYTES: usize = 4 * 1024 * 1024;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CandidateStatus {
    #[default]
    Pending,
    Visited,
    Blocked,
    Skipped,
}

impl CandidateStatus {
    pub fn checkbox(self) -> &'static str {
        match self {
            Self::Pending => "[ ]",
            Self::Visited => "[x]",
            Self::Blocked => "[!]",
            Self::Skipped => "[-]",
        }
    }
}

/// Candidate follow-up area or target noted during exploration or analysis.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct JournalCandidate {
    pub id: String,
    pub label: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub target_hint: String,
    #[serde(default)]
    pub status: CandidateStatus,
}

/// Raw image payload passed when appending a new [`JournalEntry`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct JournalImageBlob {
    pub kind: String,
    pub label: String,
    pub ext: String,
    pub bytes: Vec<u8>,
}

/// Visual attachment belonging to a [`JournalEntry`] (e.g. overhead 2D diagram,
/// creative sketch/cartoon, or reference photo).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct JournalImage {
    pub id: String,
    pub kind: String,
    pub label: String,
    pub filename: String,
    pub mime: String,
    pub sha256: String,
    #[serde(skip)]
    pub bytes: Vec<u8>,
}

/// One documented stop / finding in a reusable Field Journal.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct JournalEntry {
    pub id: String,
    pub title: String,
    pub created_at: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub behavior_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stop_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub location_label: Option<String>,
    #[serde(default)]
    pub prose: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tags: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub images: Vec<JournalImage>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub candidates: Vec<JournalCandidate>,
}

/// UI snapshot of a session's Field Journal.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct JournalSnapshot {
    pub session_id: String,
    pub journal_dir: Option<String>,
    pub entries: Vec<JournalEntry>,
}

/// Persistent per-session Field Journal store.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct JournalStore {
    #[serde(default = "default_version")]
    pub version: u8,
    #[serde(default)]
    pub entries: Vec<JournalEntry>,
}

fn default_version() -> u8 {
    1
}

impl JournalStore {
    pub fn json_path(dir: &Path) -> PathBuf {
        dir.join("journal.json")
    }

    pub fn markdown_path(dir: &Path) -> PathBuf {
        dir.join("journal.md")
    }

    pub fn images_dir(dir: &Path) -> PathBuf {
        dir.join("images")
    }

    pub fn load(dir: &Path) -> Self {
        let Ok(raw) = fs::read(Self::json_path(dir)) else {
            return Self {
                version: 1,
                entries: Vec::new(),
            };
        };
        let mut store: Self = serde_json::from_slice(&raw).unwrap_or_else(|_| Self {
            version: 1,
            entries: Vec::new(),
        });
        let img_dir = Self::images_dir(dir);
        for entry in &mut store.entries {
            for img in &mut entry.images {
                if is_safe_filename(&img.filename)
                    && let Ok(bytes) = fs::read(img_dir.join(&img.filename))
                    && bytes.len() <= MAX_IMAGE_BYTES
                {
                    img.bytes = bytes;
                }
            }
        }
        store
    }

    pub fn save(&self, dir: &Path) -> io::Result<()> {
        fs::create_dir_all(dir)?;
        let json_bytes = serde_json::to_vec_pretty(self)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
        write_atomic(&Self::json_path(dir), &json_bytes)?;
        let md = self.render_markdown();
        write_atomic(&Self::markdown_path(dir), md.as_bytes())?;
        Ok(())
    }

    /// Persist image blobs into `dir/images/`, attach them onto `entry`, append
    /// to the store (bounded to `MAX_JOURNAL_ENTRIES`), and rewrite `journal.json`
    /// and `journal.md`.
    pub fn append_entry(
        &mut self,
        dir: &Path,
        mut entry: JournalEntry,
        images: Vec<JournalImageBlob>,
    ) -> io::Result<JournalEntry> {
        let img_dir = Self::images_dir(dir);
        fs::create_dir_all(&img_dir)?;
        let entry_slug = sanitize_slug(&entry.id);
        for (idx, blob) in images.into_iter().enumerate() {
            let JournalImageBlob {
                kind,
                label,
                ext,
                bytes,
            } = blob;
            if bytes.is_empty() || bytes.len() > MAX_IMAGE_BYTES {
                continue;
            }
            let safe_ext = match ext.to_ascii_lowercase().as_str() {
                "jpg" | "jpeg" => "jpg",
                _ => "png",
            };
            let mime = if safe_ext == "jpg" {
                "image/jpeg"
            } else {
                "image/png"
            };
            let sha = sha256_hex(&bytes);
            let kind_slug = sanitize_slug(&kind);
            let filename = format!("{entry_slug}_{idx}_{kind_slug}.{safe_ext}");
            write_atomic(&img_dir.join(&filename), &bytes)?;
            entry.images.push(JournalImage {
                id: format!("journal-{entry_slug}-{idx}-{}", &sha[..sha.len().min(12)]),
                kind,
                label,
                filename,
                mime: mime.to_owned(),
                sha256: sha,
                bytes,
            });
        }
        self.entries.push(entry.clone());
        if self.entries.len() > MAX_JOURNAL_ENTRIES {
            let excess = self.entries.len() - MAX_JOURNAL_ENTRIES;
            self.entries.drain(0..excess);
        }
        self.save(dir)?;
        Ok(entry)
    }

    /// Update a candidate's status across entries (e.g. `Pending` -> `Visited` / `Blocked`).
    pub fn update_candidate_status(
        &mut self,
        dir: &Path,
        stop_id: &str,
        candidate_id: &str,
        status: CandidateStatus,
    ) -> io::Result<()> {
        let mut changed = false;
        for entry in &mut self.entries {
            if entry.stop_id.as_deref() == Some(stop_id) {
                for cand in &mut entry.candidates {
                    if cand.id == candidate_id && cand.status != status {
                        cand.status = status;
                        changed = true;
                    }
                }
            }
        }
        if changed {
            self.save(dir)?;
        }
        Ok(())
    }

    pub fn clear(&mut self, dir: &Path) -> io::Result<()> {
        self.entries.clear();
        let img_dir = Self::images_dir(dir);
        if img_dir.is_dir() {
            let _ = fs::remove_dir_all(&img_dir);
        }
        self.save(dir)
    }

    pub fn render_markdown(&self) -> String {
        let mut out = String::from("# Field Journal\n\n");
        if self.entries.is_empty() {
            out.push_str("_No entries recorded yet._\n");
            return out;
        }
        for (i, e) in self.entries.iter().enumerate() {
            out.push_str(&format!("## {}. {}\n\n", i + 1, e.title));
            let mut meta = Vec::new();
            if let Some(stop) = &e.stop_id {
                meta.push(format!("`{stop}`"));
            }
            if let Some(loc) = &e.location_label {
                meta.push(loc.clone());
            }
            if let Some(beh) = &e.behavior_id {
                meta.push(format!("behavior: `{beh}`"));
            }
            if !e.created_at.is_empty() {
                meta.push(e.created_at.clone());
            }
            if !meta.is_empty() {
                out.push_str(&format!("*{}*\n\n", meta.join(" · ")));
            }
            if !e.prose.trim().is_empty() {
                out.push_str(e.prose.trim());
                out.push_str("\n\n");
            }
            if !e.tags.is_empty() {
                out.push_str(&format!("**Noted:** {}\n\n", e.tags.join(", ")));
            }
            for img in &e.images {
                out.push_str(&format!("![{}](images/{})\n\n", img.label, img.filename));
            }
            if !e.candidates.is_empty() {
                out.push_str("**Areas to explore:**\n");
                for c in &e.candidates {
                    if c.target_hint.is_empty() {
                        out.push_str(&format!("- {} {}\n", c.status.checkbox(), c.label));
                    } else {
                        out.push_str(&format!(
                            "- {} {} — {}\n",
                            c.status.checkbox(),
                            c.label,
                            c.target_hint
                        ));
                    }
                }
                out.push('\n');
            }
        }
        out
    }
}

fn is_safe_filename(name: &str) -> bool {
    !name.is_empty()
        && !name.contains('/')
        && !name.contains('\\')
        && !name.contains("..")
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.'))
}

fn sanitize_slug(raw: &str) -> String {
    let mut out: String = raw
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() {
                c.to_ascii_lowercase()
            } else {
                '_'
            }
        })
        .take(32)
        .collect();
    if out.is_empty() {
        out.push_str("item");
    }
    out
}

fn sha256_hex(bytes: &[u8]) -> String {
    // Deterministic zero-dependency 128-bit FNV-1a content fingerprint for image cache IDs.
    let mut h: u128 = 0x6c62_272e_07bb_0142_62b8_2175_6295_c58d;
    for &b in bytes {
        h ^= u128::from(b);
        h = h.wrapping_mul(0x0000_0000_0100_0000_0000_0000_0000_013b);
    }
    format!("{h:032x}")
}

fn write_atomic(path: &Path, bytes: &[u8]) -> io::Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let tmp = path.with_extension("tmp");
    fs::write(&tmp, bytes)?;
    fs::rename(&tmp, path)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn journal_store_persists_images_regenerates_markdown_and_updates_candidates() {
        let dir = std::env::temp_dir().join(format!(
            "playtime-journal-test-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let mut store = JournalStore::default();
        let entry = JournalEntry {
            id: "entry-1".into(),
            title: "White Box & Duck Outlook".into(),
            created_at: "2026-12-27T21:00:00Z".into(),
            behavior_id: Some("explorer".into()),
            stop_id: Some("stop_01".into()),
            location_label: Some("(0.00, 0.00) · 0°".into()),
            prose: "A cheerful yellow duck guards the white monolith ahead.".into(),
            tags: vec!["yellow duck".into(), "white box".into()],
            images: Vec::new(),
            candidates: vec![JournalCandidate {
                id: "c1".into(),
                label: "Gap left of box".into(),
                target_hint: "viewpoint B".into(),
                status: CandidateStatus::Pending,
            }],
        };
        let saved = store
            .append_entry(
                &dir,
                entry,
                vec![
                    JournalImageBlob {
                        kind: "overhead".into(),
                        label: "2D Overhead Area Diagram".into(),
                        ext: "png".into(),
                        bytes: vec![137, 80, 78, 71, 13, 10, 26, 10],
                    },
                    JournalImageBlob {
                        kind: "sketch".into(),
                        label: "Inspired Cartoon Sketch".into(),
                        ext: "png".into(),
                        bytes: vec![137, 80, 78, 71, 1, 2, 3, 4],
                    },
                ],
            )
            .unwrap();
        assert_eq!(saved.images.len(), 2);
        assert!(dir.join("images").join(&saved.images[0].filename).is_file());
        let md = fs::read_to_string(JournalStore::markdown_path(&dir)).unwrap();
        assert!(md.contains("White Box & Duck Outlook"));
        assert!(md.contains("![2D Overhead Area Diagram](images/"));
        assert!(md.contains("- [ ] Gap left of box — viewpoint B"));

        store
            .update_candidate_status(&dir, "stop_01", "c1", CandidateStatus::Visited)
            .unwrap();
        let md2 = fs::read_to_string(JournalStore::markdown_path(&dir)).unwrap();
        assert!(md2.contains("- [x] Gap left of box — viewpoint B"));

        let reloaded = JournalStore::load(&dir);
        assert_eq!(reloaded.entries.len(), 1);
        assert_eq!(reloaded.entries[0].images[0].bytes.len(), 8);

        let _ = fs::remove_dir_all(&dir);
    }
}
