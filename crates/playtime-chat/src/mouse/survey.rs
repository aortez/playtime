//! 360-degree in-place survey (`survey_from_here`): pivots step-by-step across
//! `stops` headings (default 6 x 60° for full IMX708 visual overlap), captures
//! a settled camera frame + 8x8 ToF depth grid + LiDAR clearance at each stop,
//! and returns a stitched labeled panorama JPEG plus a 360° polar depth ring PNG.

use super::draw::Canvas;
use super::landmarks::{MapPose, Point};
use super::spatial::veto;
use super::{MouseTarget, MouseWorkspace};
use crate::Result;
use image::imageops::FilterType;
use playtime_engine::{ImageAttachment, Outcome};
use serde_json::{Value, json};
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

const DEFAULT_STOPS: usize = 6;
const WIDE_FOV_DEFAULT_STOPS: usize = 4;
const WIDE_FOV_THRESHOLD_DEG: f64 = 95.0;
const MIN_STOPS: usize = 2;
const MAX_STOPS: usize = 8;
const TOF_HFOV_DEG: f64 = 60.0;
const SURVEY_HIGH_DRIFT_WARN_M: f64 = 0.10;
const SURVEY_HIGH_EXCURSION_WARN_M: f64 = 0.12;
const SURVEY_MAX_EXCURSION_ABORT_M: f64 = 0.20;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum DepthKind {
    None,
    Floor,
    Low,
    Raised,
    Drop,
}

impl DepthKind {
    fn from_str(s: &str) -> Self {
        match s {
            "floor" => Self::Floor,
            "low" => Self::Low,
            "raised" => Self::Raised,
            "drop" => Self::Drop,
            _ => Self::None,
        }
    }
}

#[derive(Clone, Debug)]
struct SurveyDepth {
    available: bool,
    finding: String,
    raw_mm: [[u16; 8]; 8],
    kinds: [[DepthKind; 8]; 8],
    nearest_mm: Option<u16>,
    nearest_low_mm: Option<u16>,
    floor_cells: usize,
    low_cells: usize,
    raised_cells: usize,
    drop_cells: usize,
    col_min_mm: [Option<u16>; 8],
    floor_transition: Option<Value>,
}

impl SurveyDepth {
    fn unavailable() -> Self {
        Self {
            available: false,
            finding: "unavailable".into(),
            raw_mm: [[0; 8]; 8],
            kinds: [[DepthKind::None; 8]; 8],
            nearest_mm: None,
            nearest_low_mm: None,
            floor_cells: 0,
            low_cells: 0,
            raised_cells: 0,
            drop_cells: 0,
            col_min_mm: [None; 8],
            floor_transition: None,
        }
    }

    fn from_grid(
        raw_mm: [[u16; 8]; 8],
        kinds: [[DepthKind; 8]; 8],
        finding_override: Option<String>,
        nearest_low_override: Option<u16>,
    ) -> Self {
        let mut nearest_mm: Option<u16> = None;
        let mut nearest_low_mm: Option<u16> = nearest_low_override;
        let mut floor_cells = 0usize;
        let mut low_cells = 0usize;
        let mut raised_cells = 0usize;
        let mut drop_cells = 0usize;
        let mut col_min_mm: [Option<u16>; 8] = [None; 8];

        for r in 0..8 {
            for c in 0..8 {
                let mm = raw_mm[r][c];
                let valid_mm = (mm > 0 && mm < 3900).then_some(mm);
                if let Some(d) = valid_mm {
                    nearest_mm = Some(nearest_mm.map_or(d, |cur| cur.min(d)));
                    col_min_mm[c] = Some(col_min_mm[c].map_or(d, |cur| cur.min(d)));
                }
                match kinds[r][c] {
                    DepthKind::Floor => floor_cells += 1,
                    DepthKind::Low => {
                        low_cells += 1;
                        if let Some(d) = valid_mm {
                            nearest_low_mm = Some(nearest_low_mm.map_or(d, |cur| cur.min(d)));
                        }
                    }
                    DepthKind::Raised => raised_cells += 1,
                    DepthKind::Drop => drop_cells += 1,
                    DepthKind::None => {}
                }
            }
        }

        let finding = finding_override.unwrap_or_else(|| {
            if drop_cells > 0 {
                "drop".into()
            } else if low_cells > 0 {
                "low".into()
            } else if floor_cells > 0 {
                "floor".into()
            } else if raised_cells > 0 {
                "raised".into()
            } else {
                "unknown".into()
            }
        });

        Self {
            available: nearest_mm.is_some()
                || floor_cells + low_cells + raised_cells + drop_cells > 0,
            finding,
            raw_mm,
            kinds,
            nearest_mm,
            nearest_low_mm,
            floor_cells,
            low_cells,
            raised_cells,
            drop_cells,
            col_min_mm,
            floor_transition: None,
        }
    }

    fn from_live_terrain(v: &Value) -> Self {
        let mut raw_mm = [[0u16; 8]; 8];
        if let Some(rows) = v["depth"]["raw_mm"].as_array() {
            for (r, row) in rows.iter().take(8).enumerate() {
                if let Some(cols) = row.as_array() {
                    for (c, val) in cols.iter().take(8).enumerate() {
                        if let Some(mm) = val.as_u64() {
                            raw_mm[r][c] = mm.min(u64::from(u16::MAX)) as u16;
                        }
                    }
                }
            }
        }
        let mut kinds = [[DepthKind::None; 8]; 8];
        for path in [
            v["observation"]["local_map"]["samples"].as_array(),
            v["observation"]["estimate"]["local_map"]["samples"].as_array(),
            v["observation"]["estimate"]["evidence"].as_array(),
        ]
        .into_iter()
        .flatten()
        {
            for item in path {
                if let (Some(r), Some(c), Some(k)) = (
                    item.get("row").and_then(Value::as_u64),
                    item.get("col").and_then(Value::as_u64),
                    item.get("kind").and_then(Value::as_str),
                ) && (r as usize) < 8
                    && (c as usize) < 8
                {
                    let parsed = DepthKind::from_str(k);
                    if parsed != DepthKind::None {
                        kinds[r as usize][c as usize] = parsed;
                    }
                }
            }
        }
        let summary = &v["summary"];
        let finding = summary
            .get("finding")
            .and_then(Value::as_str)
            .map(ToOwned::to_owned);
        let nearest_low_mm = summary
            .get("nearest_low_mm")
            .and_then(|val| {
                val.as_f64().or_else(|| {
                    let arr = val.as_array()?;
                    let x = arr.first()?.as_f64()?;
                    let y = arr.get(1)?.as_f64()?;
                    Some(x.hypot(y))
                })
            })
            .filter(|x| x.is_finite() && *x > 0.0)
            .map(|x| x.round().clamp(1.0, f64::from(u16::MAX)) as u16);
        let mut depth = Self::from_grid(raw_mm, kinds, finding, nearest_low_mm);
        if let Some(n) = summary.get("low").and_then(Value::as_u64) {
            depth.low_cells = depth.low_cells.max(n as usize);
        }
        if let Some(n) = summary.get("raised").and_then(Value::as_u64) {
            depth.raised_cells = depth.raised_cells.max(n as usize);
        }
        if let Some(n) = summary.get("supported").and_then(Value::as_u64) {
            depth.floor_cells = depth.floor_cells.max(n as usize);
        }
        depth.floor_transition = floor_transition_from_live_terrain(v);
        depth
    }

    pub(super) fn from_sim_depth(raw_mm: [[u16; 8]; 8], kind_strs: [[&'static str; 8]; 8]) -> Self {
        let mut kinds = [[DepthKind::None; 8]; 8];
        for r in 0..8 {
            for col in 0..8 {
                kinds[r][col] = DepthKind::from_str(kind_strs[r][col]);
            }
        }
        Self::from_grid(raw_mm, kinds, None, None)
    }

    /// Summarize nearest non-floor obstacles across three forward horizontal zones
    /// (left `col 0..=2`, center `col 3..=4`, right `col 5..=7`), optionally fused
    /// with 2D LiDAR 15-deg sectors (`10..=11` left, `12` center, `13..=14` right).
    pub(super) fn forward_zones_json(
        &self,
        lidar_sectors: Option<&[Option<f64>; 24]>,
    ) -> Option<Value> {
        let round_mm = |m: f64| (m * 1000.0).round() / 1000.0;
        let zone_tof = |cols: std::ops::RangeInclusive<usize>| -> (Option<f64>, Option<f64>) {
            let mut min_any: Option<f64> = None;
            let mut min_low: Option<f64> = None;
            if !self.available {
                return (None, None);
            }
            for r in 0..8 {
                for c in cols.clone() {
                    let mm = self.raw_mm[r][c];
                    if mm == 0 || mm >= 3900 {
                        continue;
                    }
                    let d_m = f64::from(mm) / 1000.0;
                    match self.kinds[r][c] {
                        DepthKind::Low => {
                            min_low = Some(min_low.map_or(d_m, |cur| cur.min(d_m)));
                            min_any = Some(min_any.map_or(d_m, |cur| cur.min(d_m)));
                        }
                        DepthKind::Raised => {
                            min_any = Some(min_any.map_or(d_m, |cur| cur.min(d_m)));
                        }
                        // Fallback when live /terrain omits per-cell classification: use upper half rows
                        // (rows 0..=3) which look near-horizontal rather than down at the floor.
                        DepthKind::None if r <= 3 => {
                            min_any = Some(min_any.map_or(d_m, |cur| cur.min(d_m)));
                        }
                        _ => {}
                    }
                }
            }
            (min_any, min_low)
        };
        let sector_min = |idxs: &[usize]| -> Option<f64> {
            let secs = lidar_sectors?;
            idxs.iter()
                .filter_map(|&i| secs.get(i).copied().flatten())
                .filter(|v| v.is_finite() && *v > 0.0)
                .reduce(f64::min)
        };
        let merge = |a: Option<f64>, b: Option<f64>| match (a, b) {
            (Some(x), Some(y)) => Some(x.min(y)),
            (x, y) => x.or(y),
        };

        let (tl, tl_low) = zone_tof(0..=2);
        let (tc, tc_low) = zone_tof(3..=4);
        let (tr, tr_low) = zone_tof(5..=7);
        let left_m = merge(tl, sector_min(&[10, 11]));
        let center_m = merge(tc, sector_min(&[12]));
        let right_m = merge(tr, sector_min(&[13, 14]));
        if left_m.is_none() && center_m.is_none() && right_m.is_none() {
            return None;
        }
        let source = match (self.available, lidar_sectors.is_some()) {
            (true, true) => "lidar_and_tof",
            (true, false) => "tof_8x8",
            (false, true) => "lidar",
            (false, false) => return None,
        };
        let mut obj = serde_json::Map::new();
        obj.insert("source".into(), json!(source));
        if let Some(v) = left_m {
            obj.insert("left_m".into(), json!(round_mm(v)));
        }
        if let Some(v) = center_m {
            obj.insert("center_m".into(), json!(round_mm(v)));
        }
        if let Some(v) = right_m {
            obj.insert("right_m".into(), json!(round_mm(v)));
        }
        if let Some(v) = tl_low {
            obj.insert("left_low_m".into(), json!(round_mm(v)));
        }
        if let Some(v) = tc_low {
            obj.insert("center_low_m".into(), json!(round_mm(v)));
        }
        if let Some(v) = tr_low {
            obj.insert("right_low_m".into(), json!(round_mm(v)));
        }
        Some(Value::Object(obj))
    }

    fn to_json(&self) -> Value {
        let mut out = json!({
            "available": self.available,
            "finding": self.finding,
            "nearest_mm": self.nearest_mm,
            "nearest_low_mm": self.nearest_low_mm,
            "floor_cells": self.floor_cells,
            "low_cells": self.low_cells,
            "raised_cells": self.raised_cells,
            "drop_cells": self.drop_cells,
            "col_min_mm": self.col_min_mm,
        });
        if let Some(ft) = &self.floor_transition {
            out["floor_transition"] = ft.clone();
        }
        out
    }
}

/// Derive a compact carpet/hardwood floor-edge cue from `moused`'s calibrated
/// lower-three-row ToF cell heights (`observation.estimate.cells` = rows 5, 6, 7),
/// even when IMU tilt is withheld (`finding == "untrusted_tilt"`).
pub(super) fn floor_transition_from_live_terrain(terrain: &Value) -> Option<Value> {
    let rows = terrain
        .pointer("/observation/estimate/cells")
        .and_then(Value::as_array)?;
    if rows.len() < 3 {
        return None;
    }
    let forward_offset_mm = terrain
        .pointer("/depth/mount/forward_mm")
        .and_then(Value::as_f64)
        .filter(|v| v.is_finite())
        .unwrap_or(95.0);

    let parse_row = |idx: usize| -> [Option<(f64, f64)>; 8] {
        let mut out = [None; 8];
        if let Some(cols) = rows.get(idx).and_then(Value::as_array) {
            for (c, cell) in cols.iter().take(8).enumerate() {
                let Some(xyz) = cell.get("xyz_mm").and_then(Value::as_array) else {
                    continue;
                };
                if let (Some(y_body), Some(z)) = (
                    xyz.get(1).and_then(Value::as_f64),
                    xyz.get(2).and_then(Value::as_f64),
                ) && y_body.is_finite()
                    && z.is_finite()
                {
                    out[c] = Some((y_body - forward_offset_mm, z));
                }
            }
        }
        out
    };

    let r5 = parse_row(0);
    let r6 = parse_row(1);
    let r7 = parse_row(2);

    let r6_vals: Vec<(f64, f64)> = r6.into_iter().flatten().collect();
    let r7_vals: Vec<(f64, f64)> = r7.into_iter().flatten().collect();
    if r6_vals.len() < 5 || r7_vals.len() < 5 {
        return None;
    }
    let mean_z = |v: &[(f64, f64)]| v.iter().map(|(_, z)| *z).sum::<f64>() / v.len() as f64;
    let mean_y = |v: &[(f64, f64)]| v.iter().map(|(y, _)| *y).sum::<f64>() / v.len() as f64;
    let round1 = |x: f64| (x * 10.0).round() / 10.0;
    let round2 = |x: f64| (x * 100.0).round() / 100.0;

    let r7_mean_z = mean_z(&r7_vals);
    let r6_mean_z = mean_z(&r6_vals);
    let r7_mean_y = mean_y(&r7_vals);
    let r6_mean_y = mean_y(&r6_vals);

    let mut paired_dz = Vec::new();
    let mut drop_cols = 0usize;
    let mut rise_cols = 0usize;
    for c in 0..8 {
        if let (Some((_, z6)), Some((_, z7))) = (r6[c], r7[c]) {
            let dz = z6 - z7;
            paired_dz.push(dz);
            if dz <= -6.0 {
                drop_cols += 1;
            } else if dz >= 6.0 {
                rise_cols += 1;
            }
        }
    }
    if paired_dz.len() < 5 {
        return None;
    }
    let r6_minus_r7 = paired_dz.iter().sum::<f64>() / paired_dz.len() as f64;

    let r5_vals: Vec<(f64, f64)> = r5.into_iter().flatten().collect();
    let r5_mean_z = (!r5_vals.is_empty()).then(|| mean_z(&r5_vals));
    let r5_below_cols = r5_vals.iter().filter(|(_, z)| *z <= -20.0).count();
    let r5_far_min_mm: u64 = match (
        terrain
            .pointer("/depth/mount/height_mm")
            .and_then(Value::as_f64),
        terrain
            .pointer("/depth/mount/pitch_down_deg")
            .and_then(Value::as_f64),
    ) {
        (Some(h), Some(p)) if h.is_finite() && h > 10.0 && p.is_finite() => {
            // Row 5 center sits 1.5 * 7.5° = 11.25° below the ToF optical axis.
            let (sp, cp) = p.to_radians().sin_cos();
            let denom = sp + cp * (11.25_f64).to_radians().tan();
            if denom > 0.05 {
                ((h / denom).round() as u64 + 50).clamp(340, 600)
            } else {
                460
            }
        }
        _ => 460,
    };
    let r5_far_raw_cols = terrain
        .pointer("/depth/raw_mm/5")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_u64)
                .filter(|&mm| (r5_far_min_mm..3900).contains(&mm))
                .count()
        })
        .unwrap_or(0);

    let (status, estimated_edge_m, note) = if r7_mean_z <= -18.0 {
        (
            "lower_or_specular_surface",
            Some(round2((r7_mean_y / 1000.0).max(0.18))),
            format!(
                "Near floor (~{:.0}-{:.0} cm ahead) reads {:.1} mm below nominal carpet plane (consistent with smooth hardwood / specular floor ahead).",
                r7_mean_y / 10.0,
                r6_mean_y / 10.0,
                -r7_mean_z
            ),
        )
    } else if r6_minus_r7 <= -8.0 && drop_cols >= 5 {
        let edge_m = round2(((r7_mean_y + r6_mean_y) * 0.5 / 1000.0).max(0.20));
        (
            "drop_ahead",
            Some(edge_m),
            format!(
                "Floor drops {:.1} mm between ~{:.0} cm and ~{:.0} cm ahead ({}/{} cols; consistent with carpet-to-hardwood border or step-down).",
                -r6_minus_r7,
                r7_mean_y / 10.0,
                r6_mean_y / 10.0,
                drop_cols,
                paired_dz.len()
            ),
        )
    } else if r6_minus_r7 >= 8.0 && rise_cols >= 5 {
        let edge_m = round2(((r7_mean_y + r6_mean_y) * 0.5 / 1000.0).max(0.20));
        (
            "step_up_ahead",
            Some(edge_m),
            format!(
                "Floor rises {:.1} mm between ~{:.0} cm and ~{:.0} cm ahead ({}/{} cols; consistent with hardwood-to-carpet lip or threshold). Traversable floor-edge note — do NOT pin low_obstacle=true unless visibly impassable.",
                r6_minus_r7,
                r7_mean_y / 10.0,
                r6_mean_y / 10.0,
                rise_cols,
                paired_dz.len()
            ),
        )
    } else if r6_minus_r7.abs() < 6.0
        && r5_mean_z.is_none_or(|z| z <= 5.0)
        && (r5_below_cols >= 2 || (r5_vals.len() <= 4 && r5_far_raw_cols >= 2))
    {
        let est_edge_m = round2((r6_mean_y / 1000.0 + 0.06).clamp(0.24, 0.45));
        (
            "far_drop_or_specular",
            Some(est_edge_m),
            format!(
                "Near floor (~{:.0}-{:.0} cm) is level, but far row shows drop/specular scatter (possible carpet-to-hardwood edge ~{:.0} cm ahead).",
                r7_mean_y / 10.0,
                r6_mean_y / 10.0,
                est_edge_m * 100.0
            ),
        )
    } else {
        (
            "level",
            None,
            format!(
                "Near floor rows (~{:.0}-{:.0} cm ahead) are level.",
                r7_mean_y / 10.0,
                r6_mean_y / 10.0
            ),
        )
    };

    let tilt_untrusted = terrain.pointer("/summary/finding").and_then(Value::as_str)
        == Some("untrusted_tilt")
        || terrain.pointer("/summary/tilt").is_none_or(Value::is_null);

    let mut obj = json!({
        "status": status,
        "row7_mean_z_mm": round1(r7_mean_z),
        "row6_mean_z_mm": round1(r6_mean_z),
        "row6_minus_row7_mm": round1(r6_minus_r7),
        "row5_valid_cols": r5_vals.len(),
        "tilt_untrusted": tilt_untrusted,
        "note": note,
    });
    if let Some(z5) = r5_mean_z {
        obj["row5_mean_z_mm"] = json!(round1(z5));
    }
    if let Some(edge_m) = estimated_edge_m {
        obj["estimated_edge_m"] = json!(edge_m);
    }
    Some(obj)
}

pub(super) fn forward_zones_from_live_terrain(terrain: &Value) -> Option<Value> {
    SurveyDepth::from_live_terrain(terrain).forward_zones_json(None)
}

pub(super) fn forward_zones_from_sim(
    raw_mm: [[u16; 8]; 8],
    kind_strs: [[&'static str; 8]; 8],
    lidar_sectors: &[Option<f64>; 24],
) -> Option<Value> {
    SurveyDepth::from_sim_depth(raw_mm, kind_strs).forward_zones_json(Some(lidar_sectors))
}

struct SurveyStop {
    index: usize,
    nominal_bearing_deg: f64,
    pose: MapPose,
    forward_clearance_m: Option<f64>,
    reflex_veto: bool,
    depth: Option<SurveyDepth>,
    forward_zones_m: Option<Value>,
    frame_bytes: Vec<u8>,
}

/// Break a requested turn angle into safe `[-90, 90]` degree `/step` legs.
fn pivot_legs(delta_deg: f64) -> Vec<f64> {
    let abs = delta_deg.abs();
    if abs < 5.0 {
        return Vec::new();
    }
    let count = (abs / 90.0).ceil().max(1.0) as usize;
    let leg = delta_deg / count as f64;
    vec![leg; count]
}

pub(super) fn parse_status_pose_opt(status: &Value) -> Option<MapPose> {
    let p = status.pointer("/world/pose")?.as_object()?;
    let x = p
        .get("x_m")
        .and_then(Value::as_f64)
        .filter(|v| v.is_finite())?;
    let y = p
        .get("y_m")
        .and_then(Value::as_f64)
        .filter(|v| v.is_finite())?;
    let heading = p
        .get("heading_deg")
        .and_then(Value::as_f64)
        .filter(|v| v.is_finite())?;
    Some(MapPose {
        position: Point::new(x, y),
        heading_deg: heading,
    })
}

pub(super) fn parse_status_pose(status: &Value) -> MapPose {
    parse_status_pose_opt(status).unwrap_or_default()
}

fn shortest_angle_delta_deg(from: f64, to: f64) -> f64 {
    (to - from + 180.0).rem_euclid(360.0) - 180.0
}

fn format_bearing_label(index: usize, deg: f64, sector_mode: bool) -> String {
    if sector_mode {
        let rounded = deg.round() as i32;
        let tag = match rounded {
            0 => "0° (start)".to_owned(),
            90 => "+90° (right)".to_owned(),
            -90 => "-90° (left)".to_owned(),
            180 | -180 => "±180° (rear)".to_owned(),
            n if n > 0 => format!("+{n}°"),
            n => format!("{n}°"),
        };
        return format!("#{index} {tag}");
    }
    let norm = deg.rem_euclid(360.0).round() as i32;
    let tag = match norm {
        0 | 360 => "0° (start)".to_owned(),
        180 => "+180° (rear)".to_owned(),
        90 => "+90° (right)".to_owned(),
        270 => "+270° (left)".to_owned(),
        n => format!("+{n}°"),
    };
    format!("#{index} {tag}")
}

/// Render all survey frames into a compact, labeled contact-sheet panorama JPEG.
fn render_survey_panorama(
    stops: &[SurveyStop],
    sector_mode: bool,
) -> std::result::Result<(Vec<u8>, u32, u32), String> {
    let count = stops.len().max(1);
    let (cols, tile_w, default_tile_h) = match count {
        1..=3 => (count as u32, 320u32, 240u32),
        4 => (2, 320, 240),
        5..=6 => (3, 320, 240),
        _ => (4, 280, 210),
    };
    let decoded: Vec<Option<image::DynamicImage>> = stops
        .iter()
        .map(|stop| image::load_from_memory(&stop.frame_bytes).ok())
        .collect();
    // Preserve native frame aspect ratio (e.g. 768x432 16:9 -> 320x180, 640x480 4:3 -> 320x240).
    let tile_h = decoded
        .iter()
        .flatten()
        .find(|img| img.width() > 0 && img.height() > 0)
        .map_or(default_tile_h, |img| {
            ((tile_w as f32) * (img.height() as f32) / (img.width() as f32))
                .round()
                .clamp(160.0, 260.0) as u32
        });
    let rows = (count as u32).div_ceil(cols);
    let header_h = 26u32;
    let gap = 4u32;
    let cell_w = tile_w;
    let cell_h = header_h + tile_h;
    let width = cols * cell_w + (cols + 1) * gap;
    let height = rows * cell_h + (rows + 1) * gap;

    let mut canvas = Canvas::new(width, height);
    canvas.rect(0.0, 0.0, width as f32, height as f32, [10, 17, 24, 255]);

    for (i, stop) in stops.iter().enumerate() {
        let col = (i as u32) % cols;
        let row = (i as u32) / cols;
        let x0 = gap + col * (cell_w + gap);
        let y0 = gap + row * (cell_h + gap);

        // Header bar background
        canvas.rect(
            x0 as f32,
            y0 as f32,
            cell_w as f32,
            header_h as f32,
            [18, 30, 42, 255],
        );
        let title = format_bearing_label(stop.index, stop.nominal_bearing_deg, sector_mode);
        canvas.text(
            x0 as f32 + 6.0,
            y0 as f32 + 18.0,
            13.0,
            &title,
            [228, 238, 248, 255],
        );

        let clr_str = stop
            .forward_clearance_m
            .map(|c| format!("clr {c:.2}m"))
            .unwrap_or_else(|| "clr n/a".into());
        let (tof_str, tof_col) = match &stop.depth {
            Some(d) if d.available && d.drop_cells > 0 => ("DROP".into(), [248, 113, 113, 255]),
            Some(d) if d.available && d.low_cells > 0 => {
                let mm = d
                    .nearest_low_mm
                    .map(|m| format!("LOW {m}mm"))
                    .unwrap_or_else(|| "LOW".into());
                (mm, [245, 178, 66, 255])
            }
            Some(d) if d.available => ("ToF ok".into(), [71, 224, 172, 255]),
            Some(_) => ("ToF n/a".into(), [130, 150, 168, 255]),
            None => (String::new(), [130, 150, 168, 255]),
        };
        let right_label = if tof_str.is_empty() {
            clr_str
        } else {
            format!("{clr_str} · {tof_str}")
        };
        let approx_w = right_label.len() as f32 * 6.8;
        let rx = (x0 as f32 + cell_w as f32 - approx_w - 6.0).max(x0 as f32 + 125.0);
        canvas.text(rx, y0 as f32 + 18.0, 12.0, &right_label, tof_col);

        // Resize decoded camera image cleanly into the tile body
        let img_y = y0 + header_h;
        match decoded.get(i).and_then(Option::as_ref) {
            Some(dyn_img) => {
                let resized = dyn_img
                    .resize_exact(tile_w, tile_h, FilterType::Triangle)
                    .to_rgb8();
                canvas.blit_rgb(x0, img_y, tile_w, tile_h, resized.as_raw());
            }
            None => {
                canvas.rect(
                    x0 as f32,
                    img_y as f32,
                    tile_w as f32,
                    tile_h as f32,
                    [28, 36, 46, 255],
                );
                canvas.text(
                    x0 as f32 + 16.0,
                    img_y as f32 + tile_h as f32 * 0.5,
                    14.0,
                    "(decode failed)",
                    [248, 113, 113, 255],
                );
            }
        }
    }

    let jpeg = canvas.finish_jpeg(86)?;
    Ok((jpeg, width, height))
}

fn format_spoke_label(deg: f64, sector_mode: bool) -> String {
    if sector_mode {
        let rounded = deg.round() as i32;
        match rounded {
            0 => "0°".to_owned(),
            180 | -180 => "±180°".to_owned(),
            n if n > 0 => format!("+{n}°"),
            n => format!("{n}°"),
        }
    } else {
        let norm = deg.rem_euclid(360.0).round() as i32 % 360;
        if norm == 0 {
            "0°".to_owned()
        } else {
            format!("+{norm}°")
        }
    }
}

/// Choose radial spoke bearings and labels matching the survey's actual stop
/// geometry (e.g. 4x90° cardinal spokes for wide-lens surveys, 6x60° for
/// narrow-lens surveys, signed stop bearings for sector surveys).
fn depth_ring_spokes(stops: &[SurveyStop], sector_mode: bool) -> Vec<(f64, String)> {
    if sector_mode {
        let mut spokes: Vec<(f64, String)> = Vec::new();
        let mut has_zero = false;
        for stop in stops {
            let deg = stop.nominal_bearing_deg;
            if shortest_angle_delta_deg(0.0, deg).abs() < 1.0 {
                has_zero = true;
            }
            if !spokes
                .iter()
                .any(|(existing, _)| shortest_angle_delta_deg(*existing, deg).abs() < 1.0)
            {
                spokes.push((deg, format_spoke_label(deg, true)));
            }
        }
        if !has_zero {
            spokes.insert(0, (0.0, "0°".to_owned()));
        }
        return spokes;
    }

    if stops.len() >= 2 {
        let delta = (stops[1].nominal_bearing_deg - stops[0].nominal_bearing_deg).rem_euclid(360.0);
        let step = delta.min(360.0 - delta);
        if step >= 10.0 {
            let n = (360.0 / step).round() as usize;
            if n == 2 {
                return [0.0, 90.0, 180.0, 270.0]
                    .into_iter()
                    .map(|d| (d, format_spoke_label(d, false)))
                    .collect();
            }
            if (3..=12).contains(&n) && (360.0 / n as f64 - step).abs() < 2.0 {
                let even_step = 360.0 / n as f64;
                return (0..n)
                    .map(|k| {
                        let d = k as f64 * even_step;
                        (d, format_spoke_label(d, false))
                    })
                    .collect();
            }
        }

        let mut spokes: Vec<(f64, String)> = vec![(0.0, "0°".to_owned())];
        for stop in stops {
            let d = stop.nominal_bearing_deg.rem_euclid(360.0);
            if !spokes
                .iter()
                .any(|(existing, _)| shortest_angle_delta_deg(*existing, d).abs() < 1.0)
            {
                spokes.push((d, format_spoke_label(d, false)));
            }
        }
        return spokes;
    }

    [0.0, 90.0, 180.0, 270.0]
        .into_iter()
        .map(|d| (d, format_spoke_label(d, false)))
        .collect()
}

/// Render a polar radar plot combining ToF 8x8 depth cells and LiDAR
/// forward clearances around the surveyed headings (forward = start heading up).
fn render_survey_depth_ring(
    stops: &[SurveyStop],
    sector_mode: bool,
) -> std::result::Result<(Vec<u8>, u32, u32), String> {
    const SIZE: u32 = 560;
    const CX: f32 = 280.0;
    const CY: f32 = 290.0;
    const MAX_R_M: f64 = 2.2;
    const MAX_R_PX: f32 = 215.0;
    const PPM: f32 = MAX_R_PX / MAX_R_M as f32;
    const SPOKE_END_R: f32 = MAX_R_PX + 8.0;
    const LABEL_SIZE: f32 = 11.5;

    let mut c = Canvas::new(SIZE, SIZE);
    c.rect(0.0, 0.0, SIZE as f32, SIZE as f32, [13, 22, 32, 255]);

    // Title + legend bar
    c.rect(0.0, 0.0, SIZE as f32, 42.0, [18, 30, 42, 255]);
    c.text(
        14.0,
        19.0,
        14.0,
        if sector_mode {
            "Sector Survey Depth + LiDAR Ring (start heading UP)"
        } else {
            "360° Survey Depth + LiDAR Ring (start heading UP)"
        },
        [228, 238, 248, 255],
    );
    c.text(
        14.0,
        35.0,
        11.5,
        "teal=ToF floor  amber=ToF LOW hazard  blue=ToF wall  cyan=LiDAR clr",
        [154, 178, 198, 255],
    );

    // Concentric range rings at 0.5m, 1.0m, 1.5m, 2.0m
    for ring_m in [0.5_f32, 1.0, 1.5, 2.0] {
        let r_px = ring_m * PPM;
        c.circle_stroke((CX, CY), r_px, 1.0, [36, 54, 70, 255]);
        c.text(
            CX + 4.0,
            CY - r_px + 11.0,
            10.5,
            &format!("{ring_m:.1}m"),
            [112, 134, 154, 255],
        );
    }

    // Radial spokes aligned to the survey's actual stop geometry.
    let spokes = depth_ring_spokes(stops, sector_mode);
    if sector_mode {
        // Faint cardinal reference crosshairs behind sector spokes for orientation.
        for deg in [0.0_f64, 90.0, 180.0, 270.0] {
            if spokes
                .iter()
                .any(|(s, _)| shortest_angle_delta_deg(*s, deg).abs() < 5.0)
            {
                continue;
            }
            let rad = (deg as f32).to_radians();
            let ex = CX + rad.sin() * MAX_R_PX;
            let ey = CY - rad.cos() * MAX_R_PX;
            c.line((CX, CY), (ex, ey), 1.0, [22, 34, 46, 255]);
        }
    }
    let spoke_col = if sector_mode {
        [40, 62, 82, 255]
    } else {
        [30, 46, 62, 255]
    };
    for (deg, lbl) in &spokes {
        let rad = (*deg as f32).to_radians();
        let dx = rad.sin();
        let dy = -rad.cos();
        let ex = CX + dx * SPOKE_END_R;
        let ey = CY + dy * SPOKE_END_R;
        c.line((CX, CY), (ex, ey), 1.0, spoke_col);

        let label_w = c.text_width(LABEL_SIZE, lbl);
        let cx = CX + dx * (SPOKE_END_R + 8.0 + 0.5 * label_w * dx.abs());
        let cy = CY + dy * (SPOKE_END_R + 8.0 + 0.5 * LABEL_SIZE * dy.abs());
        let lx = (cx - 0.5 * label_w).clamp(4.0, SIZE as f32 - label_w - 4.0);
        let ly = (cy + 4.0).clamp(52.0, SIZE as f32 - 6.0);
        c.text(lx, ly, LABEL_SIZE, lbl, [160, 184, 204, 255]);
    }

    // Plot each stop's ToF depth cells and LiDAR forward clearance arc
    for stop in stops {
        let base_deg = stop.nominal_bearing_deg;

        if let Some(depth) = &stop.depth
            && depth.available
        {
            for row in 0..8 {
                for col in 0..8 {
                    let mm = depth.raw_mm[row][col];
                    if mm == 0 || mm >= 3900 {
                        continue;
                    }
                    let dist_m = (f64::from(mm) / 1000.0).min(MAX_R_M);
                    let col_offset_deg = ((col as f64 + 0.5) / 8.0 - 0.5) * TOF_HFOV_DEG;
                    let ang = (base_deg + col_offset_deg).to_radians();
                    let r_px = (dist_m as f32) * PPM;
                    let px = CX + (ang.sin() as f32) * r_px;
                    let py = CY - (ang.cos() as f32) * r_px;
                    let (col_rgba, radius) = match depth.kinds[row][col] {
                        DepthKind::Drop => ([248, 86, 86, 255], 4.2),
                        DepthKind::Low => ([248, 178, 56, 255], 4.0),
                        DepthKind::Raised => ([136, 192, 240, 255], 2.8),
                        DepthKind::Floor => ([52, 188, 168, 255], 2.4),
                        DepthKind::None => ([92, 116, 138, 255], 2.0),
                    };
                    c.disk((px, py), radius, col_rgba);
                }
            }
        }

        // LiDAR forward clearance arc across ±22° for this stop
        if let Some(clr) = stop.forward_clearance_m
            && clr.is_finite()
            && clr > 0.0
        {
            let r_px = (clr.min(MAX_R_M) as f32) * PPM;
            let arc_col = if stop.reflex_veto || clr < 0.25 {
                [248, 102, 102, 255]
            } else {
                [105, 227, 206, 255]
            };
            let segs = 8;
            let mut prev = None;
            for k in 0..=segs {
                let frac = (k as f64 / segs as f64) - 0.5;
                let ang = (base_deg + frac * 44.0).to_radians();
                let pt = (
                    CX + (ang.sin() as f32) * r_px,
                    CY - (ang.cos() as f32) * r_px,
                );
                if let Some(p0) = prev {
                    c.line(p0, pt, 2.5, arc_col);
                }
                prev = Some(pt);
            }
        }
    }

    // Center Mouse chassis marker facing UP
    c.disk((CX, CY), 12.0, [24, 44, 58, 255]);
    c.circle_stroke((CX, CY), 12.0, 1.5, [105, 227, 206, 255]);
    c.polygon(
        &[(CX, CY - 9.0), (CX - 6.0, CY + 6.0), (CX + 6.0, CY + 6.0)],
        [105, 227, 206, 255],
    );

    let png = c.finish()?;
    Ok((png, SIZE, SIZE))
}

impl MouseWorkspace {
    pub(super) async fn execute_survey_pivot_delta(
        &mut self,
        delta_deg: f64,
        deadline: Instant,
        cancel: CancellationToken,
    ) -> Result<Option<String>> {
        let legs = pivot_legs(delta_deg);
        if legs.is_empty() {
            return Ok(None);
        }
        for leg_deg in legs {
            if cancel.is_cancelled() || deadline <= Instant::now() {
                return Ok(Some("cancelled_or_deadline".into()));
            }
            // Q2: Re-verify safety gates (including lift_latched/lift_hold_active) before EVERY
            // individual pivot leg so a mid-turn lift vetoes the next leg with its exact reason.
            let pre_vitals = self.fetch_vitals(deadline, cancel.clone()).await?;
            if let Some(v) = self.motion_veto(&pre_vitals) {
                return Ok(Some(
                    v["reason"].as_str().unwrap_or("motion_vetoed").to_owned(),
                ));
            }
            let step_res = if let Some(sim) = self.sim.as_mut() {
                sim.pivot(leg_deg)
            } else {
                let move_spec = format!("pivot:{leg_deg:.1}");
                match self
                    .dispatch_motion(
                        "/step",
                        json!({"move": move_spec}),
                        false,
                        None,
                        false,
                        deadline,
                        cancel.clone(),
                    )
                    .await
                {
                    Ok(v) => v,
                    Err(err) => return Ok(Some(err.to_string())),
                }
            };
            let ok = step_res["ok"].as_bool().unwrap_or(false);
            let stop_reason = step_res["stop_reason"].as_str().unwrap_or("");
            if !ok || (!stop_reason.is_empty() && stop_reason != "target_reached") {
                return Ok(Some(
                    step_res["stop_reason"]
                        .as_str()
                        .or_else(|| step_res["reason"].as_str())
                        .or_else(|| step_res["error"].as_str())
                        .unwrap_or("pivot_failed")
                        .to_owned(),
                ));
            }
        }
        Ok(None)
    }

    pub(super) async fn survey_from_here_tool(
        &mut self,
        args: &Value,
        deadline: Instant,
        cancel: CancellationToken,
    ) -> Result<Outcome> {
        let sector_angles: Option<Vec<f64>> = match args.get("angles_deg") {
            None => None,
            Some(v) => {
                if args.get("stops").is_some() || args.get("clockwise").is_some() {
                    return Ok(Outcome::Tool(json!({
                        "ok": false,
                        "error": "angles_deg cannot be combined with stops or clockwise"
                    })));
                }
                let Some(arr) = v.as_array() else {
                    return Ok(Outcome::Tool(json!({
                        "ok": false,
                        "error": "angles_deg must be an array of 2..=6 numbers in -180..=180"
                    })));
                };
                if !(2..=6).contains(&arr.len()) {
                    return Ok(Outcome::Tool(json!({
                        "ok": false,
                        "error": "angles_deg must contain 2..=6 bearings in -180..=180"
                    })));
                }
                let mut parsed = Vec::with_capacity(arr.len());
                for item in arr {
                    let Some(a) = item
                        .as_f64()
                        .filter(|x| x.is_finite() && (-180.0..=180.0).contains(x))
                    else {
                        return Ok(Outcome::Tool(json!({
                            "ok": false,
                            "error": "angles_deg entries must be finite numbers in -180..=180"
                        })));
                    };
                    parsed.push((a * 10.0).round() / 10.0);
                }
                Some(parsed)
            }
        };
        let is_sector = sector_angles.is_some();

        let explicit_stops = if sector_angles.is_some() {
            None
        } else {
            match args.get("stops") {
                None => None,
                Some(v) => {
                    let Some(n) = v.as_u64() else {
                        return Ok(Outcome::Tool(
                            json!({"ok": false, "error": "stops must be an integer in 2..=8"}),
                        ));
                    };
                    let n = n as usize;
                    if !(MIN_STOPS..=MAX_STOPS).contains(&n) {
                        return Ok(Outcome::Tool(
                            json!({"ok": false, "error": "stops must be an integer in 2..=8"}),
                        ));
                    }
                    Some(n)
                }
            }
        };
        let clockwise = args
            .get("clockwise")
            .and_then(Value::as_bool)
            .unwrap_or(true);
        let include_depth = args
            .get("include_depth")
            .and_then(Value::as_bool)
            .unwrap_or(true);
        let return_to_start = args
            .get("return_to_start")
            .and_then(Value::as_bool)
            .unwrap_or(true);

        if !self.allow_motion {
            return Ok(Outcome::Tool(veto("motion_disabled")));
        }
        let initial_vitals = self.fetch_vitals(deadline, cancel.clone()).await?;
        if let Some(v) = self.motion_veto(&initial_vitals) {
            return Ok(Outcome::Tool(v));
        }

        let reported_hfov_deg = initial_vitals["horizontal_fov_deg"]
            .as_f64()
            .or_else(|| initial_vitals["camera_profile"]["horizontal_fov_deg"].as_f64())
            .filter(|v| v.is_finite() && (1.0..180.0).contains(v));
        let stops_requested = if let Some(ref angles) = sector_angles {
            angles.len()
        } else if let Some(n) = explicit_stops {
            n
        } else if reported_hfov_deg.is_some_and(|fov| fov >= WIDE_FOV_THRESHOLD_DEG) {
            WIDE_FOV_DEFAULT_STOPS
        } else {
            DEFAULT_STOPS
        };

        self.offered = None;
        let step_angle_deg = if is_sector {
            0.0
        } else {
            (360.0 / stops_requested as f64) * if clockwise { 1.0 } else { -1.0 }
        };

        let start_pose = match (&self.target, &self.sim) {
            (MouseTarget::Live { .. }, _) => {
                let status = self
                    .live_get_json("/status", deadline, cancel.clone())
                    .await?;
                parse_status_pose(&status)
            }
            (MouseTarget::Simulated(_), Some(sim)) => sim.pose,
            _ => return Err("inconsistent mouse workspace state".into()),
        };

        let mut captured: Vec<SurveyStop> = Vec::with_capacity(stops_requested);
        let mut max_excursion_m = 0.0_f64;
        let mut aborted_reason: Option<String> = None;
        let mut returned_to_start = false;
        let mut current_offset_deg = 0.0_f64;

        let planned_world_headings: Vec<f64> = if let Some(ref angles) = sector_angles {
            angles
                .iter()
                .map(|&a| (start_pose.heading_deg + a).rem_euclid(360.0))
                .collect()
        } else {
            (0..stops_requested)
                .map(|i| (start_pose.heading_deg + i as f64 * step_angle_deg).rem_euclid(360.0))
                .collect()
        };
        let mut recorded_world_headings: Vec<f64> = Vec::with_capacity(stops_requested);
        // Never block survey supervision on an optional map fetch or console HTTP POST:
        // reuse the latest cached scene for the current map epoch and dispatch latest-frame-only.
        let mut survey_scene = if self.console_canvas_ready() {
            self.cached_scene()
        } else {
            None
        };
        if self.oled_supported {
            let fb = super::oled_viz::render_survey_compass_oled(
                &planned_world_headings,
                &recorded_world_headings,
                start_pose.heading_deg,
                is_sector,
                "STARTING",
                None,
                None,
            );
            self.push_oled_bitmap(&fb, deadline, cancel.clone()).await;
        }
        if self.console_canvas_ready() {
            let frame = super::console_viz::render_survey_console(
                survey_scene.as_ref(),
                &planned_world_headings,
                &recorded_world_headings,
                start_pose.heading_deg,
                is_sector,
                "STARTING",
                None,
                None,
            );
            self.queue_console_canvas_activity(&frame, true, 30.0);
        }

        for idx in 0..stops_requested {
            if cancel.is_cancelled() || deadline <= Instant::now() {
                aborted_reason = Some("cancelled_or_deadline".into());
                break;
            }
            let nominal_bearing = if let Some(ref angles) = sector_angles {
                let target = angles[idx];
                let delta = shortest_angle_delta_deg(current_offset_deg, target);
                if let Some(reason) = self
                    .execute_survey_pivot_delta(delta, deadline, cancel.clone())
                    .await?
                {
                    aborted_reason = Some(reason);
                    break;
                }
                current_offset_deg = target;
                target
            } else {
                (idx as f64 * step_angle_deg).rem_euclid(360.0)
            };

            // Capture settled view + depth + pose/clearance at this stop.
            let stop = match (&self.target, &mut self.sim) {
                (MouseTarget::Live { .. }, _) => {
                    let status = self
                        .live_get_json("/status", deadline, cancel.clone())
                        .await?;
                    let pose = parse_status_pose(&status);
                    let forward_clearance_m =
                        status["motion"]["lidar"]["forward_clearance_m"].as_f64();
                    let reflex_veto = status["motion"]["lidar"]["reflex_veto"]
                        .as_bool()
                        .unwrap_or(false);
                    let frame_bytes = self.fresh_frame(deadline, cancel.clone()).await?;
                    let depth = if include_depth {
                        match self
                            .live_get_json("/terrain", deadline, cancel.clone())
                            .await
                        {
                            Ok(t) => Some(SurveyDepth::from_live_terrain(&t)),
                            Err(_) => Some(SurveyDepth::unavailable()),
                        }
                    } else {
                        None
                    };
                    let forward_zones_m = depth.as_ref().and_then(|d| d.forward_zones_json(None));
                    SurveyStop {
                        index: idx + 1,
                        nominal_bearing_deg: nominal_bearing,
                        pose,
                        forward_clearance_m,
                        reflex_veto,
                        depth,
                        forward_zones_m,
                        frame_bytes,
                    }
                }
                (MouseTarget::Simulated(_), Some(sim)) => {
                    let frame = sim.optics();
                    let png = sim.camera(frame)?;
                    let depth = if include_depth {
                        let (raw_mm, kind_strs) = sim.depth_frame();
                        Some(SurveyDepth::from_sim_depth(raw_mm, kind_strs))
                    } else {
                        None
                    };
                    let forward_zones_m = depth
                        .as_ref()
                        .and_then(|d| d.forward_zones_json(Some(&sim.sectors)))
                        .or_else(|| {
                            SurveyDepth::unavailable().forward_zones_json(Some(&sim.sectors))
                        });
                    SurveyStop {
                        index: idx + 1,
                        nominal_bearing_deg: nominal_bearing,
                        pose: sim.pose,
                        forward_clearance_m: Some(sim.forward_clearance_m),
                        reflex_veto: sim.forward_clearance_m < 0.25,
                        depth,
                        forward_zones_m,
                        frame_bytes: png,
                    }
                }
                _ => return Err("inconsistent mouse workspace state".into()),
            };

            let excursion_m = start_pose.position.distance(stop.pose.position);
            max_excursion_m = max_excursion_m.max(excursion_m);
            recorded_world_headings.push(stop.pose.heading_deg);
            let rel_now = shortest_angle_delta_deg(start_pose.heading_deg, stop.pose.heading_deg);
            let low_cm = stop
                .depth
                .as_ref()
                .and_then(|d| d.nearest_low_mm)
                .map(|mm| (mm + 5) / 10);
            if self.oled_supported {
                let hdg_str = format!("HDG {:+.0}°", rel_now);
                let fb = super::oled_viz::render_survey_compass_oled(
                    &planned_world_headings,
                    &recorded_world_headings,
                    stop.pose.heading_deg,
                    is_sector,
                    &hdg_str,
                    stop.forward_clearance_m,
                    low_cm,
                );
                self.push_oled_bitmap(&fb, deadline, cancel.clone()).await;
            }
            if self.console_canvas_ready() {
                if let Some(ref mut s) = survey_scene {
                    s.pose = stop.pose;
                }
                let hdg_ascii = format!("HDG {:+.0}", rel_now);
                let frame = super::console_viz::render_survey_console(
                    survey_scene.as_ref(),
                    &planned_world_headings,
                    &recorded_world_headings,
                    stop.pose.heading_deg,
                    is_sector,
                    &hdg_ascii,
                    stop.forward_clearance_m,
                    low_cm,
                );
                self.queue_console_canvas_activity(&frame, true, 30.0);
            }
            captured.push(stop);

            let is_last = idx + 1 == stops_requested;
            // Guard against excessive skid-steer pivot drift walking the rover into nearby walls.
            if !is_last && excursion_m >= SURVEY_MAX_EXCURSION_ABORT_M {
                aborted_reason = Some(format!(
                    "excessive_pivot_drift ({:.1}cm)",
                    excursion_m * 100.0
                ));
                break;
            }
            if is_sector {
                if is_last && return_to_start {
                    let return_delta = shortest_angle_delta_deg(current_offset_deg, 0.0);
                    if let Some(reason) = self
                        .execute_survey_pivot_delta(return_delta, deadline, cancel.clone())
                        .await?
                    {
                        aborted_reason = Some(reason);
                        break;
                    }
                    returned_to_start = true;
                }
            } else {
                let should_pivot = !is_last || return_to_start;
                if !should_pivot {
                    break;
                }
                if let Some(reason) = self
                    .execute_survey_pivot_delta(step_angle_deg, deadline, cancel.clone())
                    .await?
                {
                    aborted_reason = Some(reason);
                    break;
                }
                if is_last && return_to_start {
                    returned_to_start = true;
                }
            }
        }

        // Obtain final heading and forward clearance from the SAME status observation so
        // post-return heading is never paired with a previous stop's stale clearance.
        let (end_pose, end_clearance_m) = match (&self.target, &self.sim) {
            (MouseTarget::Live { .. }, _) => {
                match self
                    .live_get_json("/status", deadline, cancel.clone())
                    .await
                {
                    Ok(s) => (
                        parse_status_pose(&s),
                        s["motion"]["lidar"]["forward_clearance_m"]
                            .as_f64()
                            .filter(|v| v.is_finite() && *v > 0.0),
                    ),
                    Err(_) => (
                        captured.last().map_or(start_pose, |s| s.pose),
                        if !returned_to_start {
                            captured.last().and_then(|s| s.forward_clearance_m)
                        } else {
                            None
                        },
                    ),
                }
            }
            (MouseTarget::Simulated(_), Some(sim)) => (sim.pose, Some(sim.forward_clearance_m)),
            _ => (start_pose, None),
        };
        if !captured.is_empty() {
            let final_status = if aborted_reason.is_some() {
                "STOPPED"
            } else {
                "COMPLETE"
            };
            let final_low_cm = if !returned_to_start {
                captured
                    .last()
                    .and_then(|s| s.depth.as_ref().and_then(|d| d.nearest_low_mm))
                    .map(|mm| (mm + 5) / 10)
            } else {
                None
            };
            if self.oled_supported {
                let fb = super::oled_viz::render_survey_compass_oled(
                    &planned_world_headings,
                    &recorded_world_headings,
                    end_pose.heading_deg,
                    is_sector,
                    final_status,
                    end_clearance_m,
                    final_low_cm,
                );
                self.push_oled_bitmap(&fb, deadline, cancel.clone()).await;
            }
            if self.console_canvas_ready() {
                if let Some(ref mut s) = survey_scene {
                    s.pose = end_pose;
                }
                let frame = super::console_viz::render_survey_console(
                    survey_scene.as_ref(),
                    &planned_world_headings,
                    &recorded_world_headings,
                    end_pose.heading_deg,
                    is_sector,
                    final_status,
                    end_clearance_m,
                    final_low_cm,
                );
                self.queue_console_canvas_activity(&frame, true, 30.0);
            }
        }
        let net_drift_m = start_pose.position.distance(end_pose.position);
        max_excursion_m = max_excursion_m.max(net_drift_m);

        let mut images = Vec::new();
        let mut panorama_sha256 = None;
        let mut depth_ring_sha256 = None;
        let mut view_id = None;
        if !captured.is_empty() {
            let (pano_jpeg, pw, ph) = render_survey_panorama(&captured, is_sector)?;
            let pano_label = if is_sector {
                format!(
                    "Sector Survey Panorama ({}/{} stops)",
                    captured.len(),
                    stops_requested,
                )
            } else {
                format!(
                    "360° Survey Panorama ({}/{} stops, {:.0}° steps)",
                    captured.len(),
                    stops_requested,
                    step_angle_deg.abs()
                )
            };
            let pano_img = ImageAttachment::from_bytes(
                "image/jpeg",
                &pano_jpeg,
                Some(pw),
                Some(ph),
                Some(pano_label.clone()),
            )
            .map_err(|e| e.0)?;
            panorama_sha256 = Some(pano_img.sha256.clone());
            self.save_tool_image(&pano_img.sha256, "jpg", &pano_jpeg);
            self.publish_scratch_bytes("latest_survey_pano.jpg", &pano_jpeg);
            let recorded_id = self.views.record(
                if is_sector {
                    "sector_survey"
                } else {
                    "survey_360"
                },
                start_pose,
                captured.first().and_then(|s| s.forward_clearance_m),
                "image/jpeg",
                "jpg",
                Some(pw),
                Some(ph),
                pano_img.sha256.clone(),
                pano_label,
            );
            self.views.save_for_notes(&self.notes_path);
            view_id = Some(recorded_id);
            images.push(pano_img);

            if include_depth {
                let (ring_png, rw, rh) = render_survey_depth_ring(&captured, is_sector)?;
                let ring_label = format!(
                    "{} Polar ToF Depth + LiDAR Ring ({}/{} stops)",
                    if is_sector { "Sector" } else { "360°" },
                    captured.len(),
                    stops_requested
                );
                let ring_img = ImageAttachment::from_bytes(
                    "image/png",
                    &ring_png,
                    Some(rw),
                    Some(rh),
                    Some(ring_label),
                )
                .map_err(|e| e.0)?;
                depth_ring_sha256 = Some(ring_img.sha256.clone());
                self.save_tool_image(&ring_img.sha256, "png", &ring_png);
                self.publish_scratch_bytes("latest_survey_depth.png", &ring_png);
                images.push(ring_img);
            }
        }

        let low_hazards: Vec<Value> = captured
            .iter()
            .filter_map(|s| {
                let d = s.depth.as_ref()?;
                if d.available && (d.low_cells > 0 || d.drop_cells > 0) {
                    Some(json!({
                        "stop": s.index,
                        "bearing_deg": s.nominal_bearing_deg,
                        "finding": d.finding,
                        "nearest_low_m": d.nearest_low_mm.map(|m| (f64::from(m) / 1000.0 * 1000.0).round() / 1000.0),
                        "low_cells": d.low_cells,
                        "drop_cells": d.drop_cells,
                    }))
                } else {
                    None
                }
            })
            .collect();

        let floor_transitions: Vec<Value> = captured
            .iter()
            .filter_map(|s| {
                let ft = s.depth.as_ref()?.floor_transition.as_ref()?;
                let status = ft["status"].as_str()?;
                if status == "level" {
                    return None;
                }
                Some(json!({
                    "stop": s.index,
                    "bearing_deg": s.nominal_bearing_deg,
                    "status": status,
                    "row6_minus_row7_mm": ft["row6_minus_row7_mm"],
                    "estimated_edge_m": ft["estimated_edge_m"],
                    "note": ft["note"],
                }))
            })
            .collect();

        let stops_json: Vec<Value> = captured
            .iter()
            .map(|s| {
                let mut item = json!({
                    "index": s.index,
                    "bearing_deg": s.nominal_bearing_deg,
                    "heading_deg": (s.pose.heading_deg * 10.0).round() / 10.0,
                    "forward_clearance_m": s.forward_clearance_m.map(|c| (c * 1000.0).round() / 1000.0),
                    "reflex_veto": s.reflex_veto,
                });
                if let Some(d) = &s.depth {
                    item["tof"] = d.to_json();
                }
                if let Some(zones) = &s.forward_zones_m {
                    item["forward_zones_m"] = zones.clone();
                }
                item
            })
            .collect();

        let completed_full_circle =
            !is_sector && captured.len() == stops_requested && aborted_reason.is_none();
        let source = match self.target {
            MouseTarget::Live { .. } => "live",
            MouseTarget::Simulated(_) => "simulated",
        };
        let mut result = json!({
            "ok": !captured.is_empty() && aborted_reason.is_none(),
            "mode": if is_sector { "sector" } else { "full_360" },
            "source": source,
            "stops_requested": stops_requested,
            "stops_completed": captured.len(),
            "completed_full_circle": completed_full_circle,
            "returned_to_start": returned_to_start,
            "aborted_reason": aborted_reason,
            "start_pose": start_pose,
            "end_pose": end_pose,
            "net_drift_m": (net_drift_m * 1000.0).round() / 1000.0,
            "max_excursion_m": (max_excursion_m * 1000.0).round() / 1000.0,
            "panorama_sha256": panorama_sha256,
            "depth_ring_sha256": depth_ring_sha256,
            "low_hazards": low_hazards,
            "floor_transitions": floor_transitions,
            "stops": stops_json,
        });
        if let Some(angles) = sector_angles {
            result["angles_deg"] = json!(angles);
        } else {
            result["step_angle_deg"] = json!((step_angle_deg * 10.0).round() / 10.0);
        }
        if let Some(vid) = view_id {
            result["view_id"] = json!(vid);
        }
        if net_drift_m >= SURVEY_HIGH_DRIFT_WARN_M
            || max_excursion_m >= SURVEY_HIGH_EXCURSION_WARN_M
        {
            result["drift_warning"] = json!(format!(
                "High pivot drift ({:.1} cm net, {:.1} cm max excursion) — in-place turns shifted the chassis; refresh get_map_image and check flank clearance before pivoting again.",
                net_drift_m * 100.0,
                max_excursion_m * 100.0
            ));
        }
        self.publish_scratch_json("latest_survey.json", &result);

        if images.is_empty() {
            Ok(Outcome::Tool(result))
        } else {
            Ok(Outcome::ToolWithImages { result, images })
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mouse::{MouseTarget, MouseWorkspace, SimMouseConfig};
    use std::time::Duration;

    #[test]
    fn pivot_legs_always_respect_ninety_degree_step_limit() {
        assert_eq!(pivot_legs(60.0), vec![60.0]);
        assert_eq!(pivot_legs(-60.0), vec![-60.0]);
        assert_eq!(pivot_legs(90.0), vec![90.0]);
        assert_eq!(pivot_legs(120.0), vec![60.0, 60.0]);
        assert_eq!(pivot_legs(-180.0), vec![-90.0, -90.0]);
    }

    #[test]
    fn floor_transition_classifies_carpet_border_drop_hardwood_and_level() {
        let make_row = |y_body: f64, zs: [Option<f64>; 8]| -> Value {
            Value::Array(
                zs.into_iter()
                    .enumerate()
                    .map(|(c, opt)| match opt {
                        Some(z) => json!({
                            "xyz_mm": [(c as f64 - 3.5) * 35.0, y_body, z],
                            "depth_mm": 300,
                            "mad_mm": 1.2,
                        }),
                        None => Value::Null,
                    })
                    .collect(),
            )
        };
        let wrap = |r5: Value, r6: Value, r7: Value| {
            json!({
                "summary": {"finding": "untrusted_tilt", "tilt": null},
                "depth": {"mount": {"forward_mm": 95.0}},
                "observation": {"estimate": {"cells": [r5, r6, r7]}}
            })
        };

        // 1. Level carpet across all three rows.
        let level = wrap(
            make_row(520.0, [Some(-4.0); 8]),
            make_row(395.0, [Some(-6.0); 8]),
            make_row(315.0, [Some(-5.5); 8]),
        );
        let ft_level = floor_transition_from_live_terrain(&level).unwrap();
        assert_eq!(ft_level["status"], "level");
        assert_eq!(ft_level["tilt_untrusted"], true);

        // 2. Border ~34 cm ahead: rows 6-7 level on carpet, row 5 drops/scatters on hardwood.
        let far = wrap(
            make_row(
                540.0,
                [
                    Some(-8.6),
                    Some(-5.6),
                    Some(3.9),
                    Some(-5.4),
                    None,
                    Some(-26.3),
                    Some(-77.1),
                    Some(-55.0),
                ],
            ),
            make_row(395.0, [Some(-6.7); 8]),
            make_row(315.0, [Some(-5.7); 8]),
        );
        let ft_far = floor_transition_from_live_terrain(&far).unwrap();
        assert_eq!(ft_far["status"], "far_drop_or_specular");

        // 3. Border ~27 cm ahead: row 7 on carpet (-6.7 mm), row 6 on hardwood (-20.1 mm).
        let drop = wrap(
            make_row(
                650.0,
                [
                    None,
                    None,
                    None,
                    None,
                    None,
                    Some(-74.8),
                    Some(-64.6),
                    Some(-44.7),
                ],
            ),
            make_row(423.0, [Some(-20.1); 8]),
            make_row(314.0, [Some(-6.7); 8]),
        );
        let ft_drop = floor_transition_from_live_terrain(&drop).unwrap();
        assert_eq!(ft_drop["status"], "drop_ahead");
        assert_eq!(ft_drop["row6_minus_row7_mm"], -13.4);

        // 4. Both row 7 (-24.4 mm) and row 6 (-40.2 mm) on hardwood.
        let hw = wrap(
            make_row(760.0, [Some(-75.2); 8]),
            make_row(467.0, [Some(-40.2); 8]),
            make_row(342.0, [Some(-24.4); 8]),
        );
        let ft_hw = floor_transition_from_live_terrain(&hw).unwrap();
        assert_eq!(ft_hw["status"], "lower_or_specular_surface");

        // 5. Step-up lip (hardwood -> carpet).
        let up = wrap(
            make_row(520.0, [Some(-4.0); 8]),
            make_row(395.0, [Some(-5.0); 8]),
            make_row(315.0, [Some(-16.0); 8]),
        );
        let ft_up = floor_transition_from_live_terrain(&up).unwrap();
        assert_eq!(ft_up["status"], "step_up_ahead");
    }

    #[tokio::test]
    async fn sim_survey_6x60_captures_pano_and_detects_low_box_in_depth_ring() {
        let dir = std::env::temp_dir().join(format!(
            "playtime-mouse-survey-sim-{}",
            playtime_local::Token::generate().unwrap().expose()
        ));
        let notes = dir.join("mouse-notes.md");
        let mut ws = MouseWorkspace::open(
            MouseTarget::Simulated(SimMouseConfig {
                charging: false,
                tether_state: "disconnected".into(),
                fixed_camera: true,
                ..Default::default()
            }),
            true,
            notes,
        )
        .unwrap();

        let deadline = Instant::now() + Duration::from_secs(10);
        let outcome = ws
            .survey_from_here_tool(&json!({}), deadline, CancellationToken::new())
            .await
            .unwrap();
        match outcome {
            Outcome::ToolWithImages { result, images } => {
                assert_eq!(result["ok"], true);
                assert_eq!(result["stops_requested"], 6);
                assert_eq!(result["stops_completed"], 6);
                assert_eq!(result["step_angle_deg"], 60.0);
                assert_eq!(result["completed_full_circle"], true);
                assert_eq!(result["returned_to_start"], true);
                assert_eq!(images.len(), 2, "expected panorama JPEG + polar depth PNG");
                assert_eq!(
                    result["panorama_sha256"].as_str(),
                    Some(images[0].sha256.as_str())
                );
                assert_eq!(
                    result["depth_ring_sha256"].as_str(),
                    Some(images[1].sha256.as_str())
                );
                assert_eq!(images[0].media_type, "image/jpeg");
                assert_eq!(images[0].width, Some(976));
                assert_eq!(images[0].height, Some(490));
                assert_eq!(images[1].media_type, "image/png");
                assert_eq!(images[1].width, Some(560));
                assert_eq!(images[1].height, Some(560));

                // Stop 1 (0° start heading) faces the below-LiDAR red box at (0, 0.52)
                // and must report it in low_hazards!
                let hazards = result["low_hazards"].as_array().unwrap();
                assert!(
                    hazards
                        .iter()
                        .any(|h| h["stop"] == 1 && h["low_cells"].as_u64().unwrap_or(0) > 0),
                    "expected stop 1 to detect simulated low box: {hazards:?}"
                );
                // Both artifacts were also saved to <session>/tool-images/.
                assert!(
                    dir.join("tool-images")
                        .join(format!("{}.jpg", images[0].sha256))
                        .is_file()
                );
                assert!(
                    dir.join("tool-images")
                        .join(format!("{}.png", images[1].sha256))
                        .is_file()
                );
            }
            other => panic!("expected ToolWithImages, got {other:?}"),
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn sim_sector_survey_peeks_angles_returns_to_start_and_records_recallable_view() {
        let dir = std::env::temp_dir().join(format!(
            "playtime-mouse-sector-sim-{}",
            playtime_local::Token::generate().unwrap().expose()
        ));
        let notes = dir.join("mouse-notes.md");
        let mut ws = MouseWorkspace::open(
            MouseTarget::Simulated(SimMouseConfig {
                charging: false,
                tether_state: "disconnected".into(),
                fixed_camera: true,
                ..Default::default()
            }),
            true,
            notes,
        )
        .unwrap();

        let deadline = Instant::now() + Duration::from_secs(10);
        let outcome = ws
            .survey_from_here_tool(
                &json!({"angles_deg": [-45, 0, 45], "return_to_start": true}),
                deadline,
                CancellationToken::new(),
            )
            .await
            .unwrap();
        match outcome {
            Outcome::ToolWithImages { result, images } => {
                assert_eq!(result["ok"], true, "{result}");
                assert_eq!(result["mode"], "sector");
                assert_eq!(result["stops_requested"], 3);
                assert_eq!(result["stops_completed"], 3);
                assert_eq!(result["completed_full_circle"], false);
                assert_eq!(result["returned_to_start"], true);
                assert_eq!(result["angles_deg"], json!([-45.0, 0.0, 45.0]));
                assert_eq!(result["view_id"], "v1");
                assert_eq!(images.len(), 2);
                let end_h = result["end_pose"]["heading_deg"].as_f64().unwrap();
                assert!(
                    end_h.abs() < 1e-6 || (end_h - 360.0).abs() < 1e-6,
                    "expected return to 0 deg, got {end_h}"
                );
            }
            other => panic!("expected sector ToolWithImages, got {other:?}"),
        }
        let recalled = ws.tool_recall_view(&json!({"view_id": "v1"}));
        match recalled {
            Outcome::ToolWithImages { result, images } => {
                assert_eq!(result["ok"], true);
                assert_eq!(result["source"], "sector_survey");
                assert_eq!(images.len(), 1);
            }
            other => panic!("expected recalled sector pano, got {other:?}"),
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn survey_refuses_when_disarmed_or_tethered() {
        let mut ws = MouseWorkspace::open(
            MouseTarget::Simulated(SimMouseConfig {
                charging: false,
                tether_state: "disconnected".into(),
                fixed_camera: true,
                ..Default::default()
            }),
            false,
            "unused".into(),
        )
        .unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        let out = ws
            .survey_from_here_tool(&json!({}), deadline, CancellationToken::new())
            .await
            .unwrap();
        match out {
            Outcome::Tool(v) => assert_eq!(v["reason"], "motion_disabled"),
            other => panic!("expected veto Tool, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn live_survey_captures_terrain_pivots_and_returns_partial_on_veto() {
        use std::io::{Read, Write};
        use std::net::TcpListener;
        use std::sync::{
            Arc,
            atomic::{AtomicUsize, Ordering},
        };

        // Tiny valid 16x16 JPEG for loopback /snapshot.jpg.
        let tiny_jpeg = {
            let mut c = Canvas::new(16, 16);
            c.rect(0.0, 0.0, 16.0, 16.0, [40, 120, 180, 255]);
            c.finish_jpeg(80).unwrap()
        };
        let step_calls = Arc::new(AtomicUsize::new(0));
        let srv_steps = Arc::clone(&step_calls);
        let srv_jpeg = tiny_jpeg.clone();
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let _srv = std::thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                let mut s = stream;
                let _ = s.set_read_timeout(Some(Duration::from_secs(2)));
                let mut buf = [0u8; 4096];
                let n = s.read(&mut buf).unwrap_or(0);
                let req = String::from_utf8_lossy(&buf[..n]);
                let first_line = req.lines().next().unwrap_or("");
                let (ct, body): (&str, Vec<u8>) = if first_line.starts_with("GET /status ") {
                    let step_n = srv_steps.load(Ordering::Relaxed);
                    let h = step_n as f64 * 60.0;
                    let last_step = if step_n == 0 {
                        Value::Null
                    } else if step_n == 1 {
                        json!({
                            "step_id": 1,
                            "move_spec": "pivot:60.0",
                            "stop_reason": "target_reached",
                            "settled_at_rest": true,
                            "travel_cm": 0.0,
                            "gyro_deg": 60.0
                        })
                    } else {
                        json!({
                            "step_id": step_n,
                            "move_spec": "pivot:60.0",
                            "stop_reason": "reflex_veto",
                            "settled_at_rest": true,
                            "travel_cm": 0.0,
                            "gyro_deg": 4.0
                        })
                    };
                    let j = json!({
                        "hardware": {"camera": {"mount": "fixed"}},
                        "world": {"pose": {"x_m": 0.0, "y_m": 0.0, "heading_deg": h}},
                        "power": {"tether_state": "disconnected", "state": "discharging", "v_volts": 11.8},
                        "motion": {
                            "motion_enabled": true,
                            "mode": "idle",
                            "last_step": last_step,
                            "lidar": {"forward_clearance_m": 0.85, "forward_coverage_ok": true, "reflex_veto": false}
                        }
                    });
                    ("application/json", serde_json::to_vec(&j).unwrap())
                } else if first_line.starts_with("GET /motion ") {
                    let step_n = srv_steps.load(Ordering::Relaxed);
                    let last_step = if step_n == 0 {
                        Value::Null
                    } else if step_n == 1 {
                        json!({
                            "step_id": 1,
                            "move_spec": "pivot:60.0",
                            "stop_reason": "target_reached",
                            "settled_at_rest": true,
                            "travel_cm": 0.0,
                            "gyro_deg": 60.0
                        })
                    } else {
                        json!({
                            "step_id": step_n,
                            "move_spec": "pivot:60.0",
                            "stop_reason": "reflex_veto",
                            "settled_at_rest": true,
                            "travel_cm": 0.0,
                            "gyro_deg": 4.0
                        })
                    };
                    let j = json!({
                        "motion_enabled": true,
                        "mode": "idle",
                        "active_step_id": null,
                        "last_step": last_step
                    });
                    ("application/json", serde_json::to_vec(&j).unwrap())
                } else if first_line.starts_with("GET /snapshot.jpg ") {
                    ("image/jpeg", srv_jpeg.clone())
                } else if first_line.starts_with("GET /terrain ") {
                    let mut raw = vec![vec![1200u16; 8]; 8];
                    raw[5][3] = 340;
                    let j = json!({
                        "depth": {"raw_mm": raw},
                        "observation": {"estimate": {"local_map": {"samples": [
                            {"row": 5, "col": 3, "kind": "low"},
                            {"row": 6, "col": 4, "kind": "floor"}
                        ]}}},
                        "summary": {"finding": "low", "nearest_low_mm": 340.0, "low": 1, "supported": 1, "raised": 0}
                    });
                    ("application/json", serde_json::to_vec(&j).unwrap())
                } else if first_line.starts_with("POST /step ") {
                    let call = srv_steps.fetch_add(1, Ordering::Relaxed) + 1;
                    let j = json!({"ok": true, "accepted": true, "step_id": call});
                    ("application/json", serde_json::to_vec(&j).unwrap())
                } else {
                    ("application/json", b"{\"ok\":true}".to_vec())
                };
                let hdr = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: {ct}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                );
                let _ = s.write_all(hdr.as_bytes());
                let _ = s.write_all(&body);
                let _ = s.flush();
            }
        });

        let dir = std::env::temp_dir().join(format!(
            "playtime-mouse-survey-live-{}",
            playtime_local::Token::generate().unwrap().expose()
        ));
        let mut ws = MouseWorkspace::open(
            MouseTarget::Live {
                base_url: format!("http://{addr}"),
            },
            true,
            dir.join("mouse-notes.md"),
        )
        .unwrap();

        let deadline = Instant::now() + Duration::from_secs(10);
        let outcome = ws
            .survey_from_here_tool(&json!({"stops": 6}), deadline, CancellationToken::new())
            .await
            .unwrap();
        match outcome {
            Outcome::ToolWithImages { result, images } => {
                assert_eq!(result["source"], "live");
                assert_eq!(result["stops_completed"], 2);
                assert_eq!(result["completed_full_circle"], false);
                assert_eq!(result["aborted_reason"], "reflex_veto");
                assert_eq!(images.len(), 2);
                let hazards = result["low_hazards"].as_array().unwrap();
                assert!(!hazards.is_empty());
                assert_eq!(hazards[0]["nearest_low_m"], 0.34);
            }
            other => panic!("expected partial ToolWithImages, got {other:?}"),
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn live_survey_aborts_and_warns_on_excessive_pivot_drift() {
        use std::io::{Read, Write};
        use std::net::TcpListener;
        use std::sync::{
            Arc,
            atomic::{AtomicU64, Ordering},
        };

        let mut jpeg_buf = Vec::new();
        {
            let img = image::RgbImage::from_pixel(64, 48, image::Rgb([60, 70, 80]));
            let mut cursor = std::io::Cursor::new(&mut jpeg_buf);
            image::DynamicImage::ImageRgb8(img)
                .write_to(&mut cursor, image::ImageFormat::Jpeg)
                .unwrap();
        }
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let steps_seen = Arc::new(AtomicU64::new(0));
        let srv_steps = steps_seen.clone();
        let srv_jpeg = jpeg_buf.clone();
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut s) = stream else { break };
                let mut buf = [0u8; 4096];
                let n = s.read(&mut buf).unwrap_or(0);
                if n == 0 {
                    continue;
                }
                let req = String::from_utf8_lossy(&buf[..n]);
                let first_line = req.lines().next().unwrap_or("");
                let step_no = srv_steps.load(Ordering::Relaxed);
                let (ct, body) = if first_line.starts_with("GET /status ") {
                    // Simulate 11 cm backward drift per pivot -> 22 cm by stop 2 (>= 20 cm abort).
                    let drift = (step_no as f64) * 0.11;
                    let j = json!({
                        "hardware": {"camera": {"mount": "fixed"}},
                        "power": {"tether_state": "disconnected", "state": "discharging", "v_volts": 11.9},
                        "motion": {
                            "mode": "idle",
                            "motion_enabled": true,
                            "lidar": {"forward_clearance_m": 0.90, "forward_coverage_ok": true, "reflex_veto": false}
                        },
                        "world": {"pose": {"x_m": -drift, "y_m": 0.0, "heading_deg": (step_no as f64) * 60.0}}
                    });
                    ("application/json", serde_json::to_vec(&j).unwrap())
                } else if first_line.starts_with("GET /motion ") {
                    let j = json!({
                        "motion_enabled": true,
                        "mode": "idle",
                        "active_step_id": null,
                        "last_step": {
                            "step_id": step_no,
                            "stop_reason": "target_reached",
                            "settled_at_rest": true,
                            "travel_cm": 15.0,
                            "gyro_deg": 59.0
                        }
                    });
                    ("application/json", serde_json::to_vec(&j).unwrap())
                } else if first_line.starts_with("GET /snapshot.jpg ") {
                    ("image/jpeg", srv_jpeg.clone())
                } else if first_line.starts_with("POST /step ") {
                    let call = srv_steps.fetch_add(1, Ordering::Relaxed) + 1;
                    let j = json!({"ok": true, "accepted": true, "step_id": call});
                    ("application/json", serde_json::to_vec(&j).unwrap())
                } else {
                    ("application/json", b"{\"ok\":true}".to_vec())
                };
                let hdr = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: {ct}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                );
                let _ = s.write_all(hdr.as_bytes());
                let _ = s.write_all(&body);
                let _ = s.flush();
            }
        });

        let dir = std::env::temp_dir().join(format!(
            "playtime-mouse-survey-drift-{}",
            playtime_local::Token::generate().unwrap().expose()
        ));
        let mut ws = MouseWorkspace::open(
            MouseTarget::Live {
                base_url: format!("http://{addr}"),
            },
            true,
            dir.join("mouse-notes.md"),
        )
        .unwrap();

        let deadline = Instant::now() + Duration::from_secs(10);
        let outcome = ws
            .survey_from_here_tool(
                &json!({"angles_deg": [-60, 0, 60], "include_depth": false}),
                deadline,
                CancellationToken::new(),
            )
            .await
            .unwrap();
        match outcome {
            Outcome::ToolWithImages { result, .. } => {
                assert_eq!(result["stops_completed"], 2);
                assert!(
                    result["aborted_reason"]
                        .as_str()
                        .unwrap_or("")
                        .starts_with("excessive_pivot_drift"),
                    "got: {result}"
                );
                assert!(
                    result["drift_warning"]
                        .as_str()
                        .unwrap_or("")
                        .contains("High pivot drift"),
                    "expected drift_warning, got: {result}"
                );
            }
            other => panic!("expected ToolWithImages, got {other:?}"),
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn survey_panorama_preserves_16x9_and_4x3_frame_aspect_ratios() {
        let make_stop = |w: u32, h: u32| -> SurveyStop {
            let img = image::RgbImage::from_pixel(w, h, image::Rgb([40, 80, 120]));
            let mut bytes = Vec::new();
            image::DynamicImage::ImageRgb8(img)
                .write_to(
                    &mut std::io::Cursor::new(&mut bytes),
                    image::ImageFormat::Jpeg,
                )
                .unwrap();
            SurveyStop {
                index: 1,
                nominal_bearing_deg: 0.0,
                pose: MapPose::default(),
                forward_clearance_m: Some(0.8),
                forward_zones_m: None,
                reflex_veto: false,
                frame_bytes: bytes,
                depth: None,
            }
        };

        // 16:9 (768x432) -> 320x180 tile + 26px header + 8px vertical gaps = 214px tall
        let (_, w16, h16) = render_survey_panorama(&[make_stop(768, 432)], false).unwrap();
        assert_eq!((w16, h16), (328, 214));

        // 4:3 (640x480) -> 320x240 tile + 26px header + 8px vertical gaps = 274px tall
        let (_, w43, h43) = render_survey_panorama(&[make_stop(640, 480)], false).unwrap();
        assert_eq!((w43, h43), (328, 274));
    }

    #[test]
    fn depth_ring_spokes_match_survey_stop_geometry() {
        let stop_at = |idx: usize, bearing: f64| SurveyStop {
            index: idx,
            nominal_bearing_deg: bearing,
            pose: MapPose::default(),
            forward_clearance_m: Some(0.9),
            forward_zones_m: None,
            reflex_veto: false,
            frame_bytes: Vec::new(),
            depth: None,
        };

        // 4-stop wide-lens 360° survey -> cardinal 90° spokes
        let wide_stops: Vec<_> = [0.0, 90.0, 180.0, 270.0]
            .into_iter()
            .enumerate()
            .map(|(i, b)| stop_at(i + 1, b))
            .collect();
        let wide_spokes = depth_ring_spokes(&wide_stops, false);
        assert_eq!(
            wide_spokes,
            vec![
                (0.0, "0°".into()),
                (90.0, "+90°".into()),
                (180.0, "+180°".into()),
                (270.0, "+270°".into()),
            ]
        );
        let (png4, w4, h4) = render_survey_depth_ring(&wide_stops, false).unwrap();
        assert_eq!((w4, h4), (560, 560));
        assert!(png4.starts_with(b"\x89PNG"));

        // 4-stop aborted after 2 stops (or CCW) still recovers all 4 cardinal spokes
        let aborted_ccw = vec![stop_at(1, 0.0), stop_at(2, 270.0)];
        assert_eq!(depth_ring_spokes(&aborted_ccw, false), wide_spokes);

        // 6-stop standard 360° survey -> 60° spokes
        let six_stops: Vec<_> = (0..6).map(|i| stop_at(i + 1, (i * 60) as f64)).collect();
        let six_spokes = depth_ring_spokes(&six_stops, false);
        assert_eq!(
            six_spokes,
            vec![
                (0.0, "0°".into()),
                (60.0, "+60°".into()),
                (120.0, "+120°".into()),
                (180.0, "+180°".into()),
                (240.0, "+240°".into()),
                (300.0, "+300°".into()),
            ]
        );
        let (png6, w6, h6) = render_survey_depth_ring(&six_stops, false).unwrap();
        assert_eq!((w6, h6), (560, 560));
        assert!(png6.starts_with(b"\x89PNG"));

        // Sector survey -> signed stop bearings + guaranteed 0° reference
        let sector_stops = vec![stop_at(1, -45.0), stop_at(2, 45.0)];
        assert_eq!(
            depth_ring_spokes(&sector_stops, true),
            vec![
                (0.0, "0°".into()),
                (-45.0, "-45°".into()),
                (45.0, "+45°".into()),
            ]
        );
        let (png_sec, ws, hs) = render_survey_depth_ring(&sector_stops, true).unwrap();
        assert_eq!((ws, hs), (560, 560));
        assert!(png_sec.starts_with(b"\x89PNG"));
    }

    #[test]
    fn live_terrain_parses_xyz_nearest_low_and_r06_far_row_threshold() {
        let terrain = json!({
            "summary": {
                "finding": "level",
                "tilt": {"pitch_deg": 0.0, "roll_deg": -0.1},
                "nearest_low_mm": [30.0, 240.0, 35.0],
                "low": 1,
                "raised": 0,
                "supported": 20
            },
            "depth": {
                "mount": {"forward_mm": 101.5, "height_mm": 107.0, "pitch_down_deg": 8.5},
                "raw_mm": [
                    [4000, 4000, 4000, 4000, 4000, 4000, 4000, 4000],
                    [4000, 4000, 4000, 4000, 4000, 4000, 4000, 4000],
                    [4000, 4000, 4000, 4000, 4000, 4000, 4000, 4000],
                    [4000, 4000, 4000, 4000, 4000, 4000, 4000, 4000],
                    [4000, 4000, 4000, 4000, 4000, 4000, 4000, 4000],
                    [390, 410, 420, 4000, 4000, 4000, 4000, 4000],
                    [230, 230, 230, 230, 230, 230, 230, 230],
                    [170, 170, 170, 170, 170, 170, 170, 170]
                ]
            },
            "observation": {
                "estimate": {
                    "cells": [
                        [null, null, null, null, null, null, null, null],
                        [
                            {"xyz_mm": [-120.0, 315.0, -2.0]},
                            {"xyz_mm": [-85.0, 315.0, -2.0]},
                            {"xyz_mm": [-50.0, 315.0, -2.0]},
                            {"xyz_mm": [-15.0, 315.0, -2.0]},
                            {"xyz_mm": [15.0, 315.0, -2.0]},
                            {"xyz_mm": [50.0, 315.0, -2.0]},
                            {"xyz_mm": [85.0, 315.0, -2.0]},
                            {"xyz_mm": [120.0, 315.0, -2.0]}
                        ],
                        [
                            {"xyz_mm": [-100.0, 255.0, -1.0]},
                            {"xyz_mm": [-70.0, 255.0, -1.0]},
                            {"xyz_mm": [-40.0, 255.0, -1.0]},
                            {"xyz_mm": [-12.0, 255.0, -1.0]},
                            {"xyz_mm": [12.0, 255.0, -1.0]},
                            {"xyz_mm": [40.0, 255.0, -1.0]},
                            {"xyz_mm": [70.0, 255.0, -1.0]},
                            {"xyz_mm": [100.0, 255.0, -1.0]}
                        ]
                    ]
                }
            }
        });
        let depth = SurveyDepth::from_live_terrain(&terrain);
        assert_eq!(depth.nearest_low_mm, Some(242));
        let ft = depth.floor_transition.expect("expected floor transition");
        assert_eq!(ft["status"], "far_drop_or_specular");
        assert_eq!(ft["tilt_untrusted"], false);
        assert!(
            ft["note"].as_str().unwrap().contains("15-21 cm"),
            "expected actual r06 near-row cm in note, got: {}",
            ft["note"]
        );
    }

    #[tokio::test]
    async fn wide_camera_profile_defaults_survey_from_here_to_4_stops_90_deg() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        let img = image::RgbImage::from_pixel(64, 36, image::Rgb([30, 60, 90]));
        let mut jpeg = Vec::new();
        image::DynamicImage::ImageRgb8(img)
            .write_to(
                &mut std::io::Cursor::new(&mut jpeg),
                image::ImageFormat::Jpeg,
            )
            .unwrap();
        let jpeg = std::sync::Arc::new(jpeg);

        tokio::spawn(async move {
            let mut heading = 0.0_f64;
            let mut step_id = 0_u64;
            let mut seq = 1_u64;
            for _ in 0..80 {
                let Ok((mut s, _)) = listener.accept().await else {
                    break;
                };
                let mut buf = vec![0u8; 4096];
                let n = s.read(&mut buf).await.unwrap_or(0);
                if n == 0 {
                    continue;
                }
                let req = String::from_utf8_lossy(&buf[..n]);
                let first_line = req.lines().next().unwrap_or("");
                if first_line.starts_with("GET /status ") {
                    let body = json!({
                        "hardware": {
                            "camera": {
                                "mount": "fixed",
                                "profile_label": "r06-wide-25",
                                "horizontal_fov_deg": 102.0,
                                "vertical_fov_deg": 67.0,
                                "pose": {"forward_mm": 98.9, "right_mm": 0.0, "height_mm": 124.6, "pitch_deg": -25.0},
                                "projection_calibrated": false
                            },
                            "front_depth": {"enabled": false}
                        },
                        "power": {"tether_state": "disconnected", "charging_estimate": "discharging", "v_volts": 11.8},
                        "world": {"pose": {"x_m": 0.0, "y_m": 0.0, "heading_deg": heading}},
                        "motion": {"motion_enabled": true, "mode": "idle", "lidar": {"forward_clearance_m": 0.85, "forward_coverage_ok": true, "reflex_veto": false}}
                    })
                    .to_string();
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        body.len(),
                        body
                    );
                    let _ = s.write_all(resp.as_bytes()).await;
                } else if first_line.starts_with("GET /snapshot.jpg") {
                    seq += 1;
                    let hdr = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: image/jpeg\r\nX-Frame-Seq: {seq}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        jpeg.len()
                    );
                    let _ = s.write_all(hdr.as_bytes()).await;
                    let _ = s.write_all(&jpeg).await;
                } else if first_line.starts_with("GET /lidar/sectors") {
                    let body = json!({"sectors": []}).to_string();
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        body.len(),
                        body
                    );
                    let _ = s.write_all(resp.as_bytes()).await;
                } else if first_line.starts_with("POST /step ") {
                    step_id += 1;
                    heading = (heading + 90.0).rem_euclid(360.0);
                    let body = json!({"ok": true, "step_id": step_id}).to_string();
                    let resp = format!(
                        "HTTP/1.1 202 Accepted\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        body.len(),
                        body
                    );
                    let _ = s.write_all(resp.as_bytes()).await;
                } else if first_line.starts_with("GET /motion ") {
                    let body = json!({
                        "mode": "idle",
                        "last_step": {
                            "step_id": step_id,
                            "move_spec": "pivot:90.0",
                            "stop_reason": "target_reached",
                            "settled_at_rest": true,
                            "travel_cm": 0.0,
                            "gyro_deg": 90.0
                        }
                    })
                    .to_string();
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        body.len(),
                        body
                    );
                    let _ = s.write_all(resp.as_bytes()).await;
                } else {
                    let body = json!({"ok": true}).to_string();
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        body.len(),
                        body
                    );
                    let _ = s.write_all(resp.as_bytes()).await;
                }
            }
        });

        let dir = std::env::temp_dir().join(format!(
            "playtime-mouse-survey-wide-{}",
            playtime_local::Token::generate().unwrap().expose()
        ));
        let mut ws = MouseWorkspace::open(
            MouseTarget::Live {
                base_url: format!("http://{addr}"),
            },
            true,
            dir.join("mouse-notes.md"),
        )
        .unwrap();

        let deadline = Instant::now() + Duration::from_secs(10);
        let outcome = ws
            .survey_from_here_tool(
                &json!({"include_depth": false, "return_to_start": false}),
                deadline,
                CancellationToken::new(),
            )
            .await
            .unwrap();
        match outcome {
            Outcome::ToolWithImages { result, .. } => {
                assert_eq!(
                    result["stops_requested"], 4,
                    "wide 102° camera should default to 4x90° stops: {result}"
                );
                assert_eq!(result["stops_completed"], 4);
                assert_eq!(result["step_angle_deg"], 90.0);
                assert_eq!(result["completed_full_circle"], true);
            }
            other => panic!("expected ToolWithImages, got {other:?}"),
        }
        let _ = std::fs::remove_dir_all(&dir);
    }
}
