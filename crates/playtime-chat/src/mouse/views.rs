//! Per-session episodic visual memory (`mouse-views.json`) linking saved camera
//! and survey images to their capture pose, clearance, and named landmarks.
//! Survives conversation compaction so Mouse can recall prior views without
//! driving back to re-photograph them.

use super::landmarks::MapPose;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    fs,
    path::{Path, PathBuf},
};

pub const MAX_RETAINED_VIEWS: usize = 48;

fn is_false(v: &bool) -> bool {
    !*v
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct VisualView {
    pub view_id: String,
    pub source: String,
    pub pose: MapPose,
    #[serde(default, skip_serializing_if = "is_false")]
    pub external_view: bool,
    #[serde(default, skip_serializing_if = "is_false")]
    pub pose_unknown: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub forward_clearance_m: Option<f64>,
    pub media_type: String,
    pub ext: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub width: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub height: Option<u32>,
    pub sha256: String,
    pub label: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub landmarks: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
    #[serde(default)]
    pub map_epoch: u64,
}

impl VisualView {
    pub fn compact_json(&self) -> Value {
        let pose_val = if self.pose_unknown {
            Value::Null
        } else {
            json!({
                "x_m": (self.pose.position.x_m * 1000.0).round() / 1000.0,
                "y_m": (self.pose.position.y_m * 1000.0).round() / 1000.0,
                "heading_deg": (self.pose.heading_deg * 10.0).round() / 10.0,
            })
        };
        let mut obj = json!({
            "view_id": self.view_id,
            "source": self.source,
            "pose": pose_val,
            "label": self.label,
            "sha256": self.sha256,
        });
        if self.external_view {
            obj["external_view"] = json!(true);
        }
        if let Some(clr) = self.forward_clearance_m {
            obj["forward_clearance_m"] = json!((clr * 1000.0).round() / 1000.0);
        }
        if !self.landmarks.is_empty() {
            obj["landmarks"] = json!(self.landmarks);
        }
        if let Some(note) = &self.note
            && !note.is_empty()
        {
            obj["note"] = json!(note);
        }
        obj
    }
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct ViewStore {
    next_id: u64,
    #[serde(default)]
    current_map_epoch: u64,
    views: Vec<VisualView>,
}

impl ViewStore {
    pub fn path_for_notes(notes_path: &Path) -> Option<PathBuf> {
        let parent = notes_path.parent().filter(|p| !p.as_os_str().is_empty())?;
        Some(parent.join("mouse-views.json"))
    }

    pub fn load_for_notes(notes_path: &Path) -> Self {
        let Some(path) = Self::path_for_notes(notes_path) else {
            return Self::default();
        };
        let Ok(raw) = fs::read(&path) else {
            return Self::default();
        };
        let mut store: Self = serde_json::from_slice(&raw).unwrap_or_default();
        if store.next_id == 0 {
            store.next_id = store.views.len() as u64;
        }
        store
    }

    pub fn save_for_notes(&self, notes_path: &Path) {
        let Some(path) = Self::path_for_notes(notes_path) else {
            return;
        };
        if let Some(parent) = path.parent()
            && fs::create_dir_all(parent).is_err()
        {
            return;
        }
        if let Ok(bytes) = serde_json::to_vec_pretty(self) {
            let _ = super::write_atomic(&path, &bytes);
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub fn record(
        &mut self,
        source: &str,
        pose: MapPose,
        forward_clearance_m: Option<f64>,
        media_type: &str,
        ext: &str,
        width: Option<u32>,
        height: Option<u32>,
        sha256: String,
        label: String,
    ) -> String {
        self.next_id += 1;
        let view_id = format!("v{}", self.next_id);
        self.views.push(VisualView {
            view_id: view_id.clone(),
            source: source.to_owned(),
            pose,
            external_view: false,
            pose_unknown: false,
            forward_clearance_m,
            media_type: media_type.to_owned(),
            ext: ext.to_owned(),
            width,
            height,
            sha256,
            label,
            landmarks: Vec::new(),
            note: None,
            map_epoch: self.current_map_epoch,
        });
        self.trim_to_cap();
        view_id
    }

    /// Record an external (non-directional, e.g. overhead arena camera) view,
    /// preserving unknown rover pose explicitly and excluding it from onboard sightlines.
    #[allow(clippy::too_many_arguments)]
    pub fn record_external(
        &mut self,
        source: &str,
        pose: Option<MapPose>,
        media_type: &str,
        ext: &str,
        width: Option<u32>,
        height: Option<u32>,
        sha256: String,
        label: String,
    ) -> String {
        self.next_id += 1;
        let view_id = format!("v{}", self.next_id);
        self.views.push(VisualView {
            view_id: view_id.clone(),
            source: source.to_owned(),
            pose: pose.unwrap_or_default(),
            external_view: true,
            pose_unknown: pose.is_none(),
            forward_clearance_m: None,
            media_type: media_type.to_owned(),
            ext: ext.to_owned(),
            width,
            height,
            sha256,
            label,
            landmarks: Vec::new(),
            note: None,
            map_epoch: self.current_map_epoch,
        });
        self.trim_to_cap();
        view_id
    }

    pub fn current_map_epoch(&self) -> u64 {
        self.current_map_epoch
    }

    /// Advance the active map epoch after a map reset so pre-reset camera poses
    /// no longer appear as current map sightlines or `space.recent_views`.
    pub fn advance_map_epoch(&mut self) {
        self.current_map_epoch = self.current_map_epoch.saturating_add(1);
    }

    fn trim_to_cap(&mut self) {
        while self.views.len() > MAX_RETAINED_VIEWS {
            if let Some(idx) = self.views.iter().position(|v| v.landmarks.is_empty()) {
                self.views.remove(idx);
            } else {
                self.views.remove(0);
            }
        }
    }

    /// Link a landmark label (and optional short note) onto a recorded view
    /// (`"latest"` selects the most recent view). Returns the linked `view_id`.
    pub fn link_landmark(
        &mut self,
        view_ref: &str,
        landmark: &str,
        note: Option<&str>,
    ) -> Option<String> {
        let trimmed = view_ref.trim();
        let entry = if trimmed.eq_ignore_ascii_case("latest") {
            self.views.last_mut()
        } else {
            self.views
                .iter_mut()
                .rev()
                .find(|v| v.view_id.eq_ignore_ascii_case(trimmed))
        }?;
        if !entry
            .landmarks
            .iter()
            .any(|l| l.eq_ignore_ascii_case(landmark))
        {
            entry.landmarks.push(landmark.to_owned());
        }
        if let Some(n) = note.map(str::trim).filter(|s| !s.is_empty()) {
            entry.note = Some(n.chars().take(160).collect());
        }
        Some(entry.view_id.clone())
    }

    pub fn get_by_id(&self, view_id: &str) -> Option<&VisualView> {
        let trimmed = view_id.trim();
        if trimmed.eq_ignore_ascii_case("latest") {
            return self.views.last();
        }
        self.views
            .iter()
            .rev()
            .find(|v| v.view_id.eq_ignore_ascii_case(trimmed))
    }

    pub fn get_by_landmark(&self, landmark: &str) -> Option<&VisualView> {
        let needle = landmark.trim();
        self.views
            .iter()
            .rev()
            .find(|v| v.landmarks.iter().any(|l| l.eq_ignore_ascii_case(needle)))
    }

    pub fn list_recent(&self, limit: usize) -> Vec<Value> {
        self.views
            .iter()
            .rev()
            .take(limit)
            .map(|v| {
                let mut item = v.compact_json();
                if v.map_epoch != self.current_map_epoch {
                    item["historical_map_frame"] = json!(true);
                }
                item
            })
            .collect()
    }

    pub fn list_recent_current_epoch(&self, limit: usize) -> Vec<Value> {
        self.views
            .iter()
            .rev()
            .filter(|v| v.map_epoch == self.current_map_epoch)
            .take(limit)
            .map(VisualView::compact_json)
            .collect()
    }

    pub fn total_count(&self) -> usize {
        self.views.len()
    }

    /// Deduplicated camera capture poses from the current map epoch (true chassis pose + heading,
    /// never fabricating an uncalibrated lens cone) for subtle map sightline ticks.
    pub fn map_sightlines(&self, max_items: usize) -> Vec<MapPose> {
        let mut out: Vec<MapPose> = Vec::new();
        for view in self.views.iter().rev() {
            if view.map_epoch != self.current_map_epoch
                || view.external_view
                || view.pose_unknown
                || view.source == "look_arena"
                || !view.pose.position.finite()
                || !view.pose.heading_deg.is_finite()
            {
                continue;
            }
            let duplicate = out.iter().any(|existing| {
                existing.position.distance(view.pose.position) < 0.04
                    && angle_diff_deg(existing.heading_deg, view.pose.heading_deg) < 10.0
            });
            if !duplicate {
                out.push(view.pose);
                if out.len() >= max_items {
                    break;
                }
            }
        }
        out.reverse();
        out
    }
}

fn angle_diff_deg(a: f64, b: f64) -> f64 {
    ((a - b + 180.0).rem_euclid(360.0) - 180.0).abs()
}

#[cfg(test)]
mod tests {
    use super::super::landmarks::Point;
    use super::*;

    #[test]
    fn view_store_records_links_deduplicates_sightlines_and_preserves_pinned_views() {
        let mut store = ViewStore::default();
        let v1 = store.record(
            "look",
            MapPose {
                position: Point::new(0.0, 0.0),
                heading_deg: 0.0,
            },
            Some(0.72),
            "image/jpeg",
            "jpg",
            Some(640),
            Some(480),
            "a".repeat(64),
            "Front view".into(),
        );
        assert_eq!(v1, "v1");
        assert_eq!(
            store.link_landmark("latest", "totoro", Some("Green plush on left")),
            Some("v1".into())
        );

        // Fill beyond cap with unlinked views; landmark-linked v1 must survive eviction!
        for i in 0..(MAX_RETAINED_VIEWS + 5) {
            store.record(
                "look",
                MapPose {
                    position: Point::new(0.0, 0.0),
                    heading_deg: ((i % 4) * 90) as f64,
                },
                Some(0.6),
                "image/jpeg",
                "jpg",
                Some(640),
                Some(480),
                format!("{i:064x}"),
                format!("View {i}"),
            );
        }
        assert_eq!(store.total_count(), MAX_RETAINED_VIEWS);
        assert_eq!(
            store.get_by_landmark("TOTORO").map(|v| v.view_id.as_str()),
            Some("v1")
        );
        // Sightlines deduplicate repeated captures at identical pose + 4 headings.
        assert_eq!(store.map_sightlines(32).len(), 4);
    }
}
