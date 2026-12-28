//! Reusable triggered Autonomous Behavior Framework (`MissionState` +
//! `BehaviorId`) with Mouse's `explorer` prototype and shared `Backtrack` /
//! `ReturnHome` stop-graph primitives.
//!
//! Each autonomous phase runs as one bounded `playtime-chat` turn inside the
//! active session so compaction, pause/resume, operator interjection, Read-only
//! proposal cards, and battery/tether safety gates remain transparent.

use crate::journal::{
    CandidateStatus, JournalCandidate, JournalEntry, JournalImageBlob, JournalStore,
};
use crate::model::{ChatTurn, MotionMode, ProposalStatus, ToolStatus};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{
    fs, io,
    path::{Path, PathBuf},
    time::{SystemTime, UNIX_EPOCH},
};

/// Minimum translation from the originating stop required before Navigate counts as a new stop.
const MIN_NEW_STOP_DISPLACEMENT_M: f64 = 0.15;

/// Registered autonomous behavior templates.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BehaviorId {
    /// Survey -> Document (2D overhead diagram + inspired sketch/prose) ->
    /// Navigate to next frontier -> Backtrack junctions / Return Home -> Summarize.
    Explorer,
    /// Standalone reusable backtrack-to-start behavior.
    ReturnHome,
}

impl BehaviorId {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Explorer => "explorer",
            Self::ReturnHome => "return_home",
        }
    }

    pub fn display_label(self) -> &'static str {
        match self {
            Self::Explorer => "Explorer",
            Self::ReturnHome => "Return Home",
        }
    }
}

/// Configurable bounds for an autonomous run.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct BehaviorConfig {
    #[serde(default = "default_max_stops")]
    pub max_stops: u32,
    #[serde(default = "default_true")]
    pub return_home: bool,
    #[serde(default = "default_max_wall_secs")]
    pub max_wall_secs: u64,
    #[serde(default = "default_min_battery_v")]
    pub min_battery_v: f64,
    #[serde(default = "default_min_soc_pct")]
    pub min_soc_pct: f64,
}

fn default_max_stops() -> u32 {
    4
}
fn default_true() -> bool {
    true
}
fn default_max_wall_secs() -> u64 {
    900
}
fn default_min_battery_v() -> f64 {
    11.1
}
fn default_min_soc_pct() -> f64 {
    20.0
}

impl Default for BehaviorConfig {
    fn default() -> Self {
        Self {
            max_stops: default_max_stops(),
            return_home: true,
            max_wall_secs: default_max_wall_secs(),
            min_battery_v: default_min_battery_v(),
            min_soc_pct: default_min_soc_pct(),
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MissionStatus {
    #[default]
    Idle,
    Running,
    Paused,
    WaitingConfirmation,
    Completed,
    Stopped,
}

impl MissionStatus {
    pub fn label(self) -> &'static str {
        match self {
            Self::Idle => "idle",
            Self::Running => "running",
            Self::Paused => "paused",
            Self::WaitingConfirmation => "awaiting confirm",
            Self::Completed => "completed",
            Self::Stopped => "stopped",
        }
    }
}

/// Compact 2D rover pose captured at an exploration stop node.
#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct StopPose {
    pub x_m: f64,
    pub y_m: f64,
    pub heading_deg: f64,
}

impl StopPose {
    pub fn format_short(self) -> String {
        format!(
            "({:.2}m, {:.2}m) · {:.0}°",
            self.x_m,
            self.y_m,
            self.heading_deg.rem_euclid(360.0)
        )
    }

    pub fn distance(self, other: Self) -> f64 {
        (self.x_m - other.x_m).hypot(self.y_m - other.y_m)
    }
}

/// One node in the reusable visited-stop breadcrumb tree.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct StopNode {
    pub id: String,
    pub stop_index: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_stop_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pose: Option<StopPose>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub view_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub journal_entry_id: Option<String>,
    #[serde(default)]
    pub candidates: Vec<JournalCandidate>,
}

/// Discrete bounded phase executed as one Playtime chat turn.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum MissionPhase {
    Observe {
        stop_index: u32,
    },
    Document {
        stop_index: u32,
    },
    Navigate {
        from_stop_id: String,
        candidate_id: Option<String>,
        target_label: String,
        target_hint: String,
    },
    /// Reusable dead-end recovery phase: backtrack along trail to a prior junction stop.
    Backtrack {
        target_stop_id: String,
        target_pose: Option<StopPose>,
        reason: String,
    },
    /// Reusable return-to-start phase: retrace breadcrumbs back to origin.
    ReturnHome {
        reason: String,
    },
    Summarize,
}

impl MissionPhase {
    pub fn label(&self, max_stops: u32) -> String {
        match self {
            Self::Observe { stop_index } => {
                format!("Stop {stop_index}/{max_stops} · Observe & Map")
            }
            Self::Document { stop_index } => {
                format!("Stop {stop_index}/{max_stops} · Document & Draw")
            }
            Self::Navigate { target_label, .. } => {
                format!("Navigate → {}", clip_str(target_label, 28))
            }
            Self::Backtrack { target_stop_id, .. } => format!("Backtrack → {target_stop_id}"),
            Self::ReturnHome { .. } => "Return Home".into(),
            Self::Summarize => "Expedition Summary".into(),
        }
    }
}

/// Durable autonomous mission state stored at `<session>/journal/mission.json`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct MissionState {
    #[serde(default = "default_version")]
    pub version: u8,
    pub behavior: BehaviorId,
    pub status: MissionStatus,
    pub phase: MissionPhase,
    #[serde(default)]
    pub config: BehaviorConfig,
    #[serde(default)]
    pub started_at_unix: u64,
    #[serde(default)]
    pub stops: Vec<StopNode>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub current_stop_id: Option<String>,
    #[serde(default)]
    pub consecutive_nav_failures: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_note: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_battery_v: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_soc_pct: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_tether_state: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_motion_armed: Option<bool>,
}

fn default_version() -> u8 {
    1
}

/// Compact UI view pushed to [`crate::ChatPanel`].
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct MissionSnapshot {
    pub session_id: String,
    pub active: bool,
    pub behavior_id: Option<BehaviorId>,
    pub behavior_label: String,
    pub status: MissionStatus,
    pub phase_label: String,
    pub stops_documented: u32,
    pub max_stops: u32,
    pub pending_candidates: usize,
    pub last_note: Option<String>,
}

/// Outcome of advancing a [`MissionState`] after one phase turn completes.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum StepDecision {
    /// Immediately queue the next bounded phase turn with this prompt.
    ContinueWithPrompt(String),
    /// Pause/stop cleanly (waiting for user confirmation, paused, completed, or aborted).
    Hold,
}

/// Scratch JSON schema written by Mouse during the `Document` phase.
#[derive(Clone, Debug, Deserialize)]
struct ScratchStopNote {
    #[serde(default)]
    title: String,
    #[serde(default)]
    prose: String,
    #[serde(default)]
    landmarks: Vec<String>,
    #[serde(default)]
    overhead_image: Option<String>,
    #[serde(default)]
    sketch_image: Option<String>,
    #[serde(default)]
    candidates: Vec<ScratchCandidate>,
}

#[derive(Clone, Debug, Deserialize)]
struct ScratchCandidate {
    #[serde(default)]
    label: String,
    #[serde(default)]
    target_hint: String,
}

impl MissionState {
    pub fn start(behavior: BehaviorId, mut config: BehaviorConfig) -> Self {
        config.max_stops = config.max_stops.clamp(1, 8);
        let phase = match behavior {
            BehaviorId::Explorer => MissionPhase::Observe { stop_index: 1 },
            BehaviorId::ReturnHome => MissionPhase::ReturnHome {
                reason: "operator requested return home".into(),
            },
        };
        Self {
            version: 1,
            behavior,
            status: MissionStatus::Running,
            phase,
            config,
            started_at_unix: now_unix_secs(),
            stops: Vec::new(),
            current_stop_id: None,
            consecutive_nav_failures: 0,
            last_note: None,
            last_battery_v: None,
            last_soc_pct: None,
            last_tether_state: None,
            last_motion_armed: None,
        }
    }

    pub fn path_in_journal(journal_dir: &Path) -> PathBuf {
        journal_dir.join("mission.json")
    }

    pub fn load(journal_dir: &Path) -> Option<Self> {
        let raw = fs::read(Self::path_in_journal(journal_dir)).ok()?;
        serde_json::from_slice(&raw).ok()
    }

    pub fn save(&self, journal_dir: &Path) -> io::Result<()> {
        fs::create_dir_all(journal_dir)?;
        let bytes = serde_json::to_vec_pretty(self)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
        let path = Self::path_in_journal(journal_dir);
        let tmp = path.with_extension("tmp");
        fs::write(&tmp, bytes)?;
        fs::rename(&tmp, path)
    }

    pub fn snapshot(&self, session_id: &str) -> MissionSnapshot {
        let stops_documented = self
            .stops
            .iter()
            .filter(|s| s.journal_entry_id.is_some())
            .count() as u32;
        let pending_candidates = self
            .stops
            .iter()
            .flat_map(|s| s.candidates.iter())
            .filter(|c| c.status == CandidateStatus::Pending)
            .count();
        MissionSnapshot {
            session_id: session_id.to_owned(),
            active: self.status != MissionStatus::Idle,
            behavior_id: Some(self.behavior),
            behavior_label: self.behavior.display_label().to_owned(),
            status: self.status,
            phase_label: self.phase.label(self.config.max_stops),
            stops_documented,
            max_stops: self.config.max_stops,
            pending_candidates,
            last_note: self.last_note.clone(),
        }
    }

    fn stops_documented(&self) -> u32 {
        self.stops
            .iter()
            .filter(|s| s.journal_entry_id.is_some())
            .count() as u32
    }

    fn wall_budget_exceeded(&self) -> bool {
        self.started_at_unix > 0
            && now_unix_secs().saturating_sub(self.started_at_unix) >= self.config.max_wall_secs
    }

    fn low_battery(&self) -> bool {
        self.last_battery_v
            .is_some_and(|v| v > 1.0 && v < self.config.min_battery_v)
            || self
                .last_soc_pct
                .is_some_and(|pct| pct < self.config.min_soc_pct)
    }

    fn moved_away_from_start(&self) -> bool {
        let (Some(first), Some(cur)) = (
            self.stops.first().and_then(|s| s.pose),
            self.current_stop().and_then(|s| s.pose),
        ) else {
            return self.stops.len() > 1;
        };
        first.distance(cur) >= 0.12
    }

    fn current_stop(&self) -> Option<&StopNode> {
        let id = self.current_stop_id.as_deref()?;
        self.stops.iter().find(|s| s.id == id)
    }

    fn current_stop_mut(&mut self) -> Option<&mut StopNode> {
        let id = self.current_stop_id.clone()?;
        self.stops.iter_mut().find(|s| s.id == id)
    }

    fn next_pending_candidate_on(&self, stop_id: &str) -> Option<JournalCandidate> {
        self.stops
            .iter()
            .find(|s| s.id == stop_id)?
            .candidates
            .iter()
            .find(|c| c.status == CandidateStatus::Pending)
            .cloned()
    }

    /// Walk up `parent_stop_id` (or fall back to newest prior stop) to find the
    /// nearest already-visited junction stop that still has an unvisited candidate.
    fn find_backtrack_junction(&self) -> Option<&StopNode> {
        let mut cursor = self
            .current_stop()
            .and_then(|s| s.parent_stop_id.as_deref());
        let mut hops = 0usize;
        while let Some(pid) = cursor
            && hops < self.stops.len()
        {
            hops += 1;
            if let Some(node) = self.stops.iter().find(|s| s.id == pid) {
                if node
                    .candidates
                    .iter()
                    .any(|c| c.status == CandidateStatus::Pending)
                {
                    return Some(node);
                }
                cursor = node.parent_stop_id.as_deref();
            } else {
                break;
            }
        }
        // Fallback: any earlier stop with pending candidates.
        let cur_id = self.current_stop_id.as_deref();
        self.stops.iter().rev().find(|s| {
            Some(s.id.as_str()) != cur_id
                && s.candidates
                    .iter()
                    .any(|c| c.status == CandidateStatus::Pending)
        })
    }

    /// Build the focused turn prompt for the current [`MissionPhase`].
    pub fn build_phase_prompt(&self, motion_mode: MotionMode) -> String {
        match &self.phase {
            MissionPhase::Observe { stop_index } => {
                let stop_id = format!("stop_{stop_index:02}");
                let motion_hint = if motion_mode == MotionMode::Armed {
                    if *stop_index == 1 {
                        "If untethered and motion_armed, run `survey_from_here` (full 360°; omit `stops` so it auto-picks 4×90° on wide lenses or 6×60° on standard) to document the surroundings (OLED will show your live compass automatically)."
                    } else {
                        "If untethered and motion_armed, run a quick `survey_from_here` (e.g. sector `angles_deg: [-60, 0, 60]`, or omit `stops` for a full 360° sweep in a brand-new space) to document this new vantage point."
                    }
                } else {
                    "Motion is currently Read-only: DO NOT drive wheels; call `look` and `get_vitals(include_terrain=true)` to inspect from here."
                };
                format!(
                    "[Autonomous Explorer · {stop_id} ({stop_index}/{}) · Phase 1/3: Observe & Map]\n\
                     1. Call `get_map_image` to check vitals, pose, and viewpoints.\n\
                     2. {motion_hint}\n\
                     3. Pin notable objects with `record_landmark(view_id=\"latest\", low_obstacle=false)` (pass map-frame `world_heading_deg`+`range_m` from a survey stop's `heading_deg`, or body-relative `bearing_deg`+`range_m`) so they stay recallable. ONLY set `low_obstacle=true` for real below-LiDAR obstacles or cliff drops—never for traversable carpet/floor transitions or ToF `step_up_ahead` lips.\n\
                     4. Reply concisely with your pose, what you observed in each direction, hazards/floor edges, and 1–3 promising unvisited directions to explore next. Do not draw diagrams yet (that's the next phase).",
                    self.config.max_stops
                )
            }
            MissionPhase::Document { stop_index } => {
                let stop_id = format!("stop_{stop_index:02}");
                let overhead = format!("{stop_id}_overhead.png");
                let sketch = format!("{stop_id}_sketch.png");
                let note_json = format!("{stop_id}_note.json");
                let known_stops = self.visited_stops_summary();
                format!(
                    "[Autonomous Explorer · {stop_id} ({stop_index}/{}) · Phase 2/3: Document & Draw]\n\
                     Do NOT move wheels in this phase.\n\
                     Use one `scratch_run` Python (Pillow) call with `preview_images: [\"{overhead}\", \"{sketch}\"]` to create TWO distinct drawings plus a tiny JSON note:\n\
                     1. `/scratch/{overhead}` (480×320 PNG): an **imaginary 2D overhead diagram** of this immediate area—Mouse in the center facing up (0° = up, negative bearings = LEFT/-X, positive bearings = RIGHT/+X, 180° = down). Sketch walls, boxes, plushies, furniture, and floor borders cleanly with short padded label pills so text never overlaps boxes or arrows, and draw dashed arrows toward 1–3 unvisited areas worth exploring next.\n\
                     2. `/scratch/{sketch}` (360×240 PNG): a **small creative cartoon / field sketch** inspired by what you just saw here (e.g. Mouse reacting with a neat speech bubble and the memorable landmark/scene—keep text cleanly inside boxes and use high-contrast dark text on light fills/speech bubbles, light text on dark fills).\n\
                     3. `/scratch/{note_json}`: valid UTF-8 JSON with keys:\n\
                        `{{\"title\":\"3-6 word area title\",\"prose\":\"2-4 sentences of field-journal prose inspired by this spot\",\"landmarks\":[\"...\"],\"overhead_image\":\"{overhead}\",\"sketch_image\":\"{sketch}\",\"candidates\":[{{\"label\":\"short area name\",\"target_hint\":\"viewpoint ID or direction/distance\"}}]}}`.\n\
                     {known_stops}\n\
                     Finish with a short 2–3 sentence journal recap of this stop.",
                    self.config.max_stops
                )
            }
            MissionPhase::Navigate {
                target_label,
                target_hint,
                ..
            } => {
                let known_stops = self.visited_stops_summary();
                let hint_part = if target_hint.is_empty() {
                    String::new()
                } else {
                    format!(" ({target_hint})")
                };
                format!(
                    "[Autonomous Explorer · Phase 3/3: Navigate to Next Area]\n\
                     Goal candidate: **{target_label}**{hint_part}.\n\
                     {known_stops}\n\
                     1. Call `get_map_image` first to inspect fresh viewpoints and keep-outs.\n\
                     2. Choose the safest reachable move toward this new area (prefer `navigate_to_viewpoint`, `goto(..., look_after=true)`, or `move_path(..., look_after=true)`—the OLED will show your abstract route map automatically; `step(kind=\"reverse\", distance_m=0.05..0.20)` can back straight out of a tight pinch if rear LiDAR is clear). Avoid revisiting already-documented stop coordinates.\n\
                     3. Report clearly whether you `ARRIVED` at the new area (must have actually translated, not just pivoted in place, with final pose) or were `BLOCKED` (with reason)."
                )
            }
            MissionPhase::Backtrack {
                target_stop_id,
                target_pose,
                reason,
            } => {
                let target_cmd = match target_pose {
                    Some(p) => format!(
                        "`goto(x_m={:.3}, y_m={:.3}, follow_trail=true, look_after=true)`",
                        p.x_m, p.y_m
                    ),
                    None => "`goto(target=\"start\", follow_trail=true, look_after=true)`".into(),
                };
                format!(
                    "[Autonomous Backtrack · Junction `{target_stop_id}`]\n\
                     Reason: {reason}.\n\
                     1. Call `get_vitals` to verify safe motion gates.\n\
                     2. Retrace cleanly to `{target_stop_id}` using {target_cmd} (fall back to direct `goto` if trail retrace isn't available).\n\
                     3. Report your settled pose once parked so exploration can branch from this junction."
                )
            }
            MissionPhase::ReturnHome { reason } => {
                format!(
                    "[Autonomous Return Home]\n\
                     Reason: {reason}.\n\
                     1. Call `get_vitals` to verify safe motion gates.\n\
                     2. Backtrack to the start pose using `goto(target=\"start\", follow_trail=true, look_after=true)`.\n\
                     3. Confirm once parked at start (or report clearly if blocked/tethered)."
                )
            }
            MissionPhase::Summarize => {
                let summary_lines: Vec<String> = self
                    .stops
                    .iter()
                    .map(|s| {
                        let pose = s
                            .pose
                            .map(StopPose::format_short)
                            .unwrap_or_else(|| "pose n/a".into());
                        format!("- `{}` at {pose}", s.id)
                    })
                    .collect();
                format!(
                    "[Autonomous Explorer · Expedition Wrap-Up]\n\
                     Do NOT move wheels.\n\
                     Stops visited:\n{}\n\
                     Write a concise final Expedition Summary highlighting what you discovered, any hazards/floor transitions to remember, and promising unvisited areas left for next time.",
                    if summary_lines.is_empty() {
                        "- (none)".into()
                    } else {
                        summary_lines.join("\n")
                    }
                )
            }
        }
    }

    fn visited_stops_summary(&self) -> String {
        if self.stops.is_empty() {
            return String::new();
        }
        let items: Vec<String> = self
            .stops
            .iter()
            .map(|s| {
                let pose = s
                    .pose
                    .map(StopPose::format_short)
                    .unwrap_or_else(|| "pose unknown".into());
                format!("{} {}", s.id, pose)
            })
            .collect();
        format!("Already visited stops: {}.", items.join("; "))
    }

    /// Process a completed phase turn, ingest journal notes/images when in `Document`,
    /// check safety/budget gates, and decide whether to auto-launch the next phase.
    pub fn advance_after_turn(
        &mut self,
        turn: &ChatTurn,
        motion_mode: MotionMode,
        journal_dir: &Path,
        scratch_work_dir: Option<&Path>,
        journal: &mut JournalStore,
    ) -> StepDecision {
        if self.status != MissionStatus::Running {
            return StepDecision::Hold;
        }

        // Update latest vitals/pose telemetry observed in this turn's tools.
        let obs = extract_turn_observations(turn);
        if let Some(v) = obs.battery_v {
            self.last_battery_v = Some(v);
        }
        if let Some(soc) = obs.soc_pct {
            self.last_soc_pct = Some(soc);
        }
        if let Some(ref tether) = obs.tether_state {
            self.last_tether_state = Some(tether.clone());
        }
        if let Some(armed) = obs.motion_armed {
            self.last_motion_armed = Some(armed);
        }

        // If the turn failed/stopped abnormally, pause safely for operator review.
        if turn.status != crate::model::TurnStatus::Completed {
            self.status = MissionStatus::Paused;
            self.last_note = Some(format!(
                "Paused: phase ended with {}",
                turn.stop_reason.as_deref().unwrap_or(turn.status.as_str())
            ));
            let _ = self.save(journal_dir);
            return StepDecision::Hold;
        }

        // If Read-only mode produced a pending motion ProposalCard, pause cleanly on it!
        if turn
            .proposals
            .iter()
            .any(|p| p.status == ProposalStatus::Pending && p.action != "memory")
        {
            self.status = MissionStatus::WaitingConfirmation;
            self.last_note =
                Some("Paused at motion proposal — Confirm & Run or Arm + Resume".into());
            let _ = self.save(journal_dir);
            return StepDecision::Hold;
        }

        match self.phase.clone() {
            MissionPhase::Observe { stop_index } => {
                let stop_id = format!("stop_{stop_index:02}");
                let parent_stop_id = self.current_stop_id.clone();
                self.stops.push(StopNode {
                    id: stop_id.clone(),
                    stop_index,
                    parent_stop_id,
                    pose: obs.pose,
                    view_id: obs.view_id,
                    journal_entry_id: None,
                    candidates: Vec::new(),
                });
                self.current_stop_id = Some(stop_id);
                self.phase = MissionPhase::Document { stop_index };
                self.last_note = None;
                let _ = self.save(journal_dir);
                StepDecision::ContinueWithPrompt(self.build_phase_prompt(motion_mode))
            }
            MissionPhase::Document { stop_index } => {
                let stop_id = format!("stop_{stop_index:02}");
                let entry_id = format!("entry-{}", journal.entries.len() + 1);
                let pose = self.current_stop().and_then(|s| s.pose);
                let (entry, blobs) = build_journal_entry_from_turn(
                    &entry_id,
                    &stop_id,
                    stop_index,
                    pose,
                    turn,
                    scratch_work_dir,
                );
                let candidates = entry.candidates.clone();
                if let Ok(saved) = journal.append_entry(journal_dir, entry, blobs)
                    && let Some(node) = self.current_stop_mut()
                {
                    node.journal_entry_id = Some(saved.id);
                    node.candidates = candidates;
                }

                // Decide next phase: wrap up if stop limit / wall time / low battery hit!
                if self.low_battery() {
                    return self.transition_to_wrap_up(
                        motion_mode,
                        journal_dir,
                        "battery reserve reached",
                    );
                }
                if self.stops_documented() >= self.config.max_stops {
                    return self.transition_to_wrap_up(
                        motion_mode,
                        journal_dir,
                        "completed target stops",
                    );
                }
                if self.wall_budget_exceeded() {
                    return self.transition_to_wrap_up(
                        motion_mode,
                        journal_dir,
                        "mission time limit reached",
                    );
                }

                // Pick next unvisited candidate on current stop, else backtrack to a junction,
                // else try one frontier lookup via map viewpoints!
                let next_phase = if let Some(cand) = self.next_pending_candidate_on(&stop_id) {
                    MissionPhase::Navigate {
                        from_stop_id: stop_id,
                        candidate_id: Some(cand.id),
                        target_label: cand.label,
                        target_hint: cand.target_hint,
                    }
                } else if let Some(junction) = self.find_backtrack_junction().cloned() {
                    MissionPhase::Backtrack {
                        target_stop_id: junction.id,
                        target_pose: junction.pose,
                        reason: "no new candidates here; backtracking to earlier junction".into(),
                    }
                } else {
                    MissionPhase::Navigate {
                        from_stop_id: stop_id,
                        candidate_id: None,
                        target_label: "Next unvisited map viewpoint".into(),
                        target_hint: "pick best unvisited viewpoint from get_map_image".into(),
                    }
                };
                self.phase = next_phase;
                if let Some(gate_msg) = self.motion_gate_pause_reason(motion_mode) {
                    self.status = MissionStatus::Paused;
                    self.last_note = Some(gate_msg);
                    let _ = self.save(journal_dir);
                    return StepDecision::Hold;
                }
                self.last_note = matches!(self.phase, MissionPhase::Backtrack { .. })
                    .then(|| "Backtracking to earlier junction".into());
                let _ = self.save(journal_dir);
                StepDecision::ContinueWithPrompt(self.build_phase_prompt(motion_mode))
            }
            MissionPhase::Navigate {
                from_stop_id,
                candidate_id,
                ..
            } => {
                if self.low_battery() {
                    return self.transition_to_wrap_up(
                        motion_mode,
                        journal_dir,
                        "battery reserve reached",
                    );
                }
                let moved_enough = match (
                    self.stops
                        .iter()
                        .find(|s| s.id == from_stop_id)
                        .and_then(|s| s.pose),
                    obs.pose,
                ) {
                    (Some(from), Some(to)) => {
                        (to.x_m - from.x_m).hypot(to.y_m - from.y_m) >= MIN_NEW_STOP_DISPLACEMENT_M
                    }
                    _ => true,
                };
                let arrived = obs.motion_succeeded && !obs.looks_blocked && moved_enough;
                if arrived {
                    self.consecutive_nav_failures = 0;
                    if let Some(cid) = candidate_id.as_deref() {
                        self.set_candidate_status(
                            &from_stop_id,
                            cid,
                            CandidateStatus::Visited,
                            journal_dir,
                            journal,
                        );
                    }
                    let next_stop = self.stops.len() as u32 + 1;
                    self.phase = MissionPhase::Observe {
                        stop_index: next_stop,
                    };
                    self.last_note = None;
                    let _ = self.save(journal_dir);
                    return StepDecision::ContinueWithPrompt(self.build_phase_prompt(motion_mode));
                }

                // If the move could not run because tether is connected/unknown or motion
                // isn't armed on the rover, pause cleanly WITHOUT marking the candidate blocked!
                if obs.tether_blocked {
                    self.status = MissionStatus::Paused;
                    self.last_note = Some(
                        "Paused: rover is tethered or charging — unplug, Confirm Unplugged & Resume"
                            .into(),
                    );
                    let _ = self.save(journal_dir);
                    return StepDecision::Hold;
                }
                if let Some(gate_msg) = self.motion_gate_pause_reason(motion_mode) {
                    self.status = MissionStatus::Paused;
                    self.last_note = Some(gate_msg);
                    let _ = self.save(journal_dir);
                    return StepDecision::Hold;
                }

                // Navigation actually failed/blocked on the physical route.
                if let Some(cid) = candidate_id.as_deref() {
                    self.set_candidate_status(
                        &from_stop_id,
                        cid,
                        CandidateStatus::Blocked,
                        journal_dir,
                        journal,
                    );
                }
                self.consecutive_nav_failures += 1;
                if self.consecutive_nav_failures >= 2 {
                    if let Some(junction) = self.find_backtrack_junction().cloned() {
                        self.consecutive_nav_failures = 0;
                        self.phase = MissionPhase::Backtrack {
                            target_stop_id: junction.id,
                            target_pose: junction.pose,
                            reason: "forward paths blocked; backtracking to earlier junction"
                                .into(),
                        };
                        self.last_note = Some("Blocked — backtracking to junction".into());
                        let _ = self.save(journal_dir);
                        return StepDecision::ContinueWithPrompt(
                            self.build_phase_prompt(motion_mode),
                        );
                    }
                    return self.transition_to_wrap_up(
                        motion_mode,
                        journal_dir,
                        "consecutive paths blocked",
                    );
                }

                // Try another pending candidate at current stop, else backtrack, else wrap up.
                if let Some(next_cand) = self.next_pending_candidate_on(&from_stop_id) {
                    self.phase = MissionPhase::Navigate {
                        from_stop_id,
                        candidate_id: Some(next_cand.id),
                        target_label: next_cand.label,
                        target_hint: next_cand.target_hint,
                    };
                    self.last_note = Some("Previous route blocked — trying next area".into());
                    let _ = self.save(journal_dir);
                    StepDecision::ContinueWithPrompt(self.build_phase_prompt(motion_mode))
                } else if let Some(junction) = self.find_backtrack_junction().cloned() {
                    self.phase = MissionPhase::Backtrack {
                        target_stop_id: junction.id,
                        target_pose: junction.pose,
                        reason: "all local candidates blocked; backtracking to junction".into(),
                    };
                    self.last_note = Some("Backtracking to earlier junction".into());
                    let _ = self.save(journal_dir);
                    StepDecision::ContinueWithPrompt(self.build_phase_prompt(motion_mode))
                } else {
                    self.transition_to_wrap_up(
                        motion_mode,
                        journal_dir,
                        "no remaining reachable candidates",
                    )
                }
            }
            MissionPhase::Backtrack { target_stop_id, .. } => {
                if obs.motion_succeeded {
                    self.current_stop_id = Some(target_stop_id.clone());
                    self.consecutive_nav_failures = 0;
                    if let Some(cand) = self.next_pending_candidate_on(&target_stop_id) {
                        self.phase = MissionPhase::Navigate {
                            from_stop_id: target_stop_id,
                            candidate_id: Some(cand.id),
                            target_label: cand.label,
                            target_hint: cand.target_hint,
                        };
                        self.last_note = None;
                        let _ = self.save(journal_dir);
                        return StepDecision::ContinueWithPrompt(
                            self.build_phase_prompt(motion_mode),
                        );
                    }
                }
                self.transition_to_wrap_up(
                    motion_mode,
                    journal_dir,
                    "backtrack complete or blocked",
                )
            }
            MissionPhase::ReturnHome { .. } => {
                if self.behavior == BehaviorId::ReturnHome {
                    self.status = MissionStatus::Completed;
                    self.last_note = Some(if obs.motion_succeeded {
                        "Returned home".into()
                    } else {
                        "Return home ended — check pose".into()
                    });
                    let _ = self.save(journal_dir);
                    return StepDecision::Hold;
                }
                self.phase = MissionPhase::Summarize;
                self.last_note = None;
                let _ = self.save(journal_dir);
                StepDecision::ContinueWithPrompt(self.build_phase_prompt(motion_mode))
            }
            MissionPhase::Summarize => {
                self.status = MissionStatus::Completed;
                self.last_note = Some(format!("Finished {} stop(s)", self.stops_documented()));
                let _ = self.save(journal_dir);
                StepDecision::Hold
            }
        }
    }

    fn transition_to_wrap_up(
        &mut self,
        motion_mode: MotionMode,
        journal_dir: &Path,
        reason: &str,
    ) -> StepDecision {
        if self.config.return_home
            && motion_mode == MotionMode::Armed
            && self.moved_away_from_start()
        {
            self.phase = MissionPhase::ReturnHome {
                reason: reason.to_owned(),
            };
            self.last_note = Some(format!("Returning home ({reason})"));
        } else {
            self.phase = MissionPhase::Summarize;
            self.last_note = Some(format!("Wrapping up ({reason})"));
        }
        let _ = self.save(journal_dir);
        StepDecision::ContinueWithPrompt(self.build_phase_prompt(motion_mode))
    }

    fn motion_gate_pause_reason(&self, motion_mode: MotionMode) -> Option<String> {
        if let Some(tether) = self.last_tether_state.as_deref()
            && tether != "disconnected"
        {
            return Some(format!(
                "Paused before driving: tether is '{tether}' — unplug, click Confirm Unplugged & Resume"
            ));
        }
        if motion_mode == MotionMode::Armed && self.last_motion_armed == Some(false) {
            return Some(
                "Paused before driving: rover motion_armed is false — check Arm / Confirm Unplugged & Resume"
                    .into(),
            );
        }
        None
    }

    fn set_candidate_status(
        &mut self,
        stop_id: &str,
        candidate_id: &str,
        status: CandidateStatus,
        journal_dir: &Path,
        journal: &mut JournalStore,
    ) {
        if let Some(node) = self.stops.iter_mut().find(|s| s.id == stop_id)
            && let Some(cand) = node.candidates.iter_mut().find(|c| c.id == candidate_id)
        {
            cand.status = status;
        }
        let _ = journal.update_candidate_status(journal_dir, stop_id, candidate_id, status);
    }
}

struct TurnObservations {
    pose: Option<StopPose>,
    view_id: Option<String>,
    battery_v: Option<f64>,
    soc_pct: Option<f64>,
    tether_state: Option<String>,
    motion_armed: Option<bool>,
    motion_succeeded: bool,
    tether_blocked: bool,
    looks_blocked: bool,
}

fn extract_turn_observations(turn: &ChatTurn) -> TurnObservations {
    let mut obs = TurnObservations {
        pose: None,
        view_id: None,
        battery_v: None,
        soc_pct: None,
        tether_state: None,
        motion_armed: None,
        motion_succeeded: false,
        tether_blocked: false,
        looks_blocked: false,
    };
    if let Some(tel) = &turn.telemetry {
        if let (Some(x), Some(y)) = (tel.x_m, tel.y_m) {
            obs.pose = Some(StopPose {
                x_m: x,
                y_m: y,
                heading_deg: tel.heading_deg.unwrap_or(0.0),
            });
        }
        obs.view_id = tel.view_id.clone();
        obs.battery_v = tel.battery_v;
        obs.soc_pct = tel.soc_pct;
        obs.tether_state = tel.tether_state.clone();
        obs.motion_armed = tel.motion_armed;
        obs.motion_succeeded = tel.motion_succeeded;
        obs.tether_blocked = tel.tether_blocked;
    }
    for tool in &turn.tools {
        let Some(detail) = tool.detail.as_deref() else {
            continue;
        };
        let json_str = detail
            .split_once("\n\nresult:\n")
            .map(|(_, r)| r)
            .unwrap_or(detail);
        if let Ok(val) = serde_json::from_str::<Value>(json_str) {
            if obs.battery_v.is_none()
                && let Some(v) = val["battery_v"]
                    .as_f64()
                    .or_else(|| val["body"]["battery_v"].as_f64())
            {
                obs.battery_v = Some(v);
            }
            if obs.soc_pct.is_none()
                && let Some(s) = val["soc_pct"]
                    .as_f64()
                    .or_else(|| val["body"]["soc_pct"].as_f64())
            {
                obs.soc_pct = Some(s);
            }
            if obs.tether_state.is_none()
                && let Some(t) = val["tether_state"]
                    .as_str()
                    .or_else(|| val["body"]["tether_state"].as_str())
            {
                obs.tether_state = Some(t.to_owned());
            }
            if obs.motion_armed.is_none()
                && let Some(a) = val["motion_armed"]
                    .as_bool()
                    .or_else(|| val["body"]["motion_armed"].as_bool())
            {
                obs.motion_armed = Some(a);
            }
            if obs.pose.is_none() {
                for pose_val in [
                    &val["end_pose"],
                    &val["pose"],
                    &val["space"]["pose"],
                    &val["world"]["pose"],
                ] {
                    if let Some(p) = parse_pose(pose_val) {
                        obs.pose = Some(p);
                    }
                }
            }
            if obs.view_id.is_none()
                && let Some(vid) = val["view_id"]
                    .as_str()
                    .or_else(|| val["look_after"]["view_id"].as_str())
            {
                obs.view_id = Some(vid.to_owned());
            }
            if val["reason"].as_str() == Some("tether_not_disconnected") {
                obs.tether_blocked = true;
            }
            if matches!(
                tool.name.as_str(),
                "goto" | "navigate_to_viewpoint" | "move_path" | "step" | "orbit_landmark"
            ) && val["dry_run"] != true
                && val["ok"] == true
                && tool.status == ToolStatus::Done
                && !is_pivot_step_detail(tool, detail, &val)
            {
                obs.motion_succeeded = true;
            }
        } else if !obs.motion_succeeded
            && matches!(
                tool.name.as_str(),
                "goto" | "navigate_to_viewpoint" | "move_path" | "step" | "orbit_landmark"
            )
            && tool.status == ToolStatus::Done
        {
            // Fallback when tool detail was truncated beyond JSON validity.
            let is_pivot = tool.name == "step"
                && (detail.contains("\"kind\": \"pivot\"")
                    || detail.contains("\"kind\":\"pivot\"")
                    || detail.contains("\"move\": \"pivot:")
                    || detail.contains("\"move_spec\": \"pivot:"));
            if !is_pivot
                && !detail.contains("\"dry_run\": true")
                && !detail.contains("\"vetoed\": true")
            {
                obs.motion_succeeded = true;
            }
        }
    }
    let upper = turn.assistant_text.to_ascii_uppercase();
    if upper.contains("BLOCKED") && !upper.contains("ARRIVED") {
        obs.looks_blocked = true;
    }
    obs
}

fn is_pivot_step_detail(tool: &crate::model::ToolTrace, detail: &str, val: &Value) -> bool {
    if tool.name != "step" {
        return false;
    }
    if val["move"]
        .as_str()
        .or_else(|| val["move_spec"].as_str())
        .is_some_and(|m| m.starts_with("pivot:"))
    {
        return true;
    }
    if detail.contains("\"kind\": \"pivot\"") || detail.contains("\"kind\":\"pivot\"") {
        return true;
    }
    val["travel_cm"].as_f64() == Some(0.0)
        && val["gyro_deg"]
            .as_f64()
            .is_some_and(|g| g.is_finite() && g.abs() >= 1.0)
}

fn parse_pose(v: &Value) -> Option<StopPose> {
    let x = v.get("x_m")?.as_f64()?;
    let y = v.get("y_m")?.as_f64()?;
    let h = v
        .get("heading_deg")
        .or_else(|| v.get("yaw_deg"))
        .and_then(Value::as_f64)
        .unwrap_or(0.0);
    if x.is_finite() && y.is_finite() && h.is_finite() {
        Some(StopPose {
            x_m: x,
            y_m: y,
            heading_deg: h,
        })
    } else {
        None
    }
}

fn build_journal_entry_from_turn(
    entry_id: &str,
    stop_id: &str,
    stop_index: u32,
    pose: Option<StopPose>,
    turn: &ChatTurn,
    scratch_work_dir: Option<&Path>,
) -> (JournalEntry, Vec<JournalImageBlob>) {
    let note_file = format!("{stop_id}_note.json");
    let parsed_note: Option<ScratchStopNote> = scratch_work_dir
        .and_then(|dir| fs::read(dir.join(&note_file)).ok())
        .and_then(|raw| serde_json::from_slice(&raw).ok());

    let mut blobs: Vec<JournalImageBlob> = Vec::new();

    if let Some(note) = parsed_note {
        let overhead_rel = note
            .overhead_image
            .unwrap_or_else(|| format!("{stop_id}_overhead.png"));
        let sketch_rel = note
            .sketch_image
            .unwrap_or_else(|| format!("{stop_id}_sketch.png"));

        if let Some(work) = scratch_work_dir {
            if let Some(bytes) = read_safe_scratch_image(work, &overhead_rel) {
                blobs.push(JournalImageBlob {
                    kind: "overhead".into(),
                    label: "2D Overhead Area Diagram".into(),
                    ext: ext_of(&overhead_rel),
                    bytes,
                });
            }
            if let Some(bytes) = read_safe_scratch_image(work, &sketch_rel) {
                blobs.push(JournalImageBlob {
                    kind: "sketch".into(),
                    label: "Inspired Drawing".into(),
                    ext: ext_of(&sketch_rel),
                    bytes,
                });
            }
        }
        // Fallback to any inline turn images if scratch files weren't found at those paths.
        if blobs.is_empty() {
            append_turn_images_fallback(turn, &mut blobs);
        }

        let candidates: Vec<JournalCandidate> = note
            .candidates
            .into_iter()
            .filter(|c| !c.label.trim().is_empty())
            .take(5)
            .enumerate()
            .map(|(i, c)| JournalCandidate {
                id: format!("c{}", i + 1),
                label: clip_str(c.label.trim(), 80),
                target_hint: clip_str(c.target_hint.trim(), 140),
                status: CandidateStatus::Pending,
            })
            .collect();

        let title = if note.title.trim().is_empty() {
            format!("Stop {stop_index}")
        } else {
            clip_str(note.title.trim(), 80)
        };
        let prose = if note.prose.trim().is_empty() {
            clip_str(turn.assistant_text.trim(), 800)
        } else {
            clip_str(note.prose.trim(), 1200)
        };
        let entry = JournalEntry {
            id: entry_id.to_owned(),
            title,
            created_at: turn
                .finished_at
                .clone()
                .unwrap_or_else(|| turn.started_at.clone()),
            behavior_id: Some(BehaviorId::Explorer.as_str().to_owned()),
            stop_id: Some(stop_id.to_owned()),
            location_label: pose.map(StopPose::format_short),
            prose,
            tags: note
                .landmarks
                .into_iter()
                .map(|s| clip_str(s.trim(), 48))
                .filter(|s| !s.is_empty())
                .take(10)
                .collect(),
            images: Vec::new(),
            candidates,
        };
        return (entry, blobs);
    }

    // Graceful fallback when Mouse replied in prose + inline images without writing JSON.
    append_turn_images_fallback(turn, &mut blobs);
    let entry = JournalEntry {
        id: entry_id.to_owned(),
        title: format!("Stop {stop_index} Field Note"),
        created_at: turn
            .finished_at
            .clone()
            .unwrap_or_else(|| turn.started_at.clone()),
        behavior_id: Some(BehaviorId::Explorer.as_str().to_owned()),
        stop_id: Some(stop_id.to_owned()),
        location_label: pose.map(StopPose::format_short),
        prose: clip_str(turn.assistant_text.trim(), 1000),
        tags: Vec::new(),
        images: Vec::new(),
        candidates: Vec::new(),
    };
    (entry, blobs)
}

fn append_turn_images_fallback(turn: &ChatTurn, blobs: &mut Vec<JournalImageBlob>) {
    for (idx, img) in turn.images.iter().take(2).enumerate() {
        if !img.bytes.is_empty() {
            let kind = if idx == 0 { "overhead" } else { "sketch" };
            let ext = if img.mime == "image/jpeg" {
                "jpg"
            } else {
                "png"
            };
            blobs.push(JournalImageBlob {
                kind: kind.into(),
                label: img.label.clone(),
                ext: ext.into(),
                bytes: img.bytes.clone(),
            });
        }
    }
}

fn read_safe_scratch_image(work_dir: &Path, rel: &str) -> Option<Vec<u8>> {
    let trimmed = rel.trim().trim_start_matches("/scratch/");
    if trimmed.is_empty()
        || trimmed.contains("..")
        || trimmed.starts_with('/')
        || trimmed.contains('\\')
    {
        return None;
    }
    fs::read(work_dir.join(trimmed)).ok()
}

fn ext_of(path: &str) -> String {
    match Path::new(path)
        .extension()
        .and_then(|e| e.to_str())
        .map(str::to_ascii_lowercase)
        .as_deref()
    {
        Some("jpg" | "jpeg") => "jpg".into(),
        _ => "png".into(),
    }
}

fn clip_str(s: &str, max_chars: usize) -> String {
    let mut out: String = s.chars().take(max_chars).collect();
    if s.chars().count() > max_chars {
        out.push('…');
    }
    out
}

fn now_unix_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{ProposalCard, ToolTrace, TurnStatus};

    fn done_turn(tools: Vec<ToolTrace>, text: &str) -> ChatTurn {
        ChatTurn {
            id: "t1".into(),
            prompt: "p".into(),
            status: TurnStatus::Completed,
            started_at: "2026-12-27T21:00:00Z".into(),
            finished_at: Some("2026-12-27T21:00:05Z".into()),
            assistant_text: text.into(),
            tools,
            ..Default::default()
        }
    }

    #[test]
    fn explorer_cycles_observe_document_navigate_backtrack_return_home_and_summarize() {
        let dir = std::env::temp_dir().join(format!(
            "playtime-autonomy-test-{}",
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let journal_dir = dir.join("journal");
        let work_dir = dir.join("scratch/work");
        fs::create_dir_all(&work_dir).unwrap();

        let mut journal = JournalStore::default();
        let mut mission = MissionState::start(
            BehaviorId::Explorer,
            BehaviorConfig {
                max_stops: 2,
                return_home: true,
                ..Default::default()
            },
        );

        // Phase 1: Observe stop 1
        let t_obs1 = done_turn(
            vec![ToolTrace {
                index: 1,
                name: "survey_from_here".into(),
                status: ToolStatus::Done,
                detail: Some(
                    r#"{"ok":true,"view_id":"v1","end_pose":{"x_m":0.0,"y_m":0.0,"heading_deg":0.0}}"#
                        .into(),
                ),
                ..Default::default()
            }],
            "Surveyed stop 1.",
        );
        let d1 = mission.advance_after_turn(
            &t_obs1,
            MotionMode::Armed,
            &journal_dir,
            Some(&work_dir),
            &mut journal,
        );
        assert!(matches!(d1, StepDecision::ContinueWithPrompt(_)));
        assert_eq!(mission.phase, MissionPhase::Document { stop_index: 1 });

        // Phase 2: Document stop 1 (write both images + note JSON into scratch)
        fs::write(work_dir.join("stop_01_overhead.png"), [137, 80, 78, 71, 1]).unwrap();
        fs::write(work_dir.join("stop_01_sketch.png"), [137, 80, 78, 71, 2]).unwrap();
        fs::write(
            work_dir.join("stop_01_note.json"),
            r#"{"title":"Start Nook","prose":"Calm carpet beside white box.","landmarks":["white box"],"candidates":[{"label":"Left gap","target_hint":"viewpoint B"},{"label":"Right alcove","target_hint":"viewpoint C"}]}"#,
        )
        .unwrap();
        let t_doc1 = done_turn(vec![], "Documented stop 1.");
        let d2 = mission.advance_after_turn(
            &t_doc1,
            MotionMode::Armed,
            &journal_dir,
            Some(&work_dir),
            &mut journal,
        );
        assert!(matches!(d2, StepDecision::ContinueWithPrompt(_)));
        assert_eq!(journal.entries.len(), 1);
        assert_eq!(journal.entries[0].images.len(), 2);
        assert!(matches!(
            mission.phase,
            MissionPhase::Navigate { ref target_label, .. } if target_label == "Left gap"
        ));

        // Phase 3: Navigate to Left gap succeeds -> Observe stop 2
        let t_nav1 = done_turn(
            vec![ToolTrace {
                index: 1,
                name: "goto".into(),
                status: ToolStatus::Done,
                detail: Some(
                    r#"{"ok":true,"pose":{"x_m":0.6,"y_m":0.3,"heading_deg":45.0}}"#.into(),
                ),
                ..Default::default()
            }],
            "ARRIVED at Left gap.",
        );
        let d3 = mission.advance_after_turn(
            &t_nav1,
            MotionMode::Armed,
            &journal_dir,
            Some(&work_dir),
            &mut journal,
        );
        assert!(matches!(d3, StepDecision::ContinueWithPrompt(_)));
        assert_eq!(mission.phase, MissionPhase::Observe { stop_index: 2 });

        // Observe stop 2 at (0.6, 0.3) -> Document stop 2 -> max_stops (2) hit -> ReturnHome!
        let t_obs2 = done_turn(
            vec![ToolTrace {
                index: 1,
                name: "get_map_image".into(),
                status: ToolStatus::Done,
                detail: Some(
                    r#"{"ok":true,"space":{"pose":{"x_m":0.6,"y_m":0.3,"heading_deg":45.0}}}"#
                        .into(),
                ),
                ..Default::default()
            }],
            "Observed stop 2.",
        );
        let _ = mission.advance_after_turn(
            &t_obs2,
            MotionMode::Armed,
            &journal_dir,
            Some(&work_dir),
            &mut journal,
        );
        let t_doc2 = done_turn(vec![], "Found Totoro behind the box!");
        let d5 = mission.advance_after_turn(
            &t_doc2,
            MotionMode::Armed,
            &journal_dir,
            Some(&work_dir),
            &mut journal,
        );
        assert!(matches!(d5, StepDecision::ContinueWithPrompt(_)));
        assert!(matches!(mission.phase, MissionPhase::ReturnHome { .. }));

        // ReturnHome succeeds -> Summarize -> Completed!
        let t_home = done_turn(
            vec![ToolTrace {
                index: 1,
                name: "goto".into(),
                status: ToolStatus::Done,
                detail: Some(r#"{"ok":true,"mode":"trail_retrace","arrived":true}"#.into()),
                ..Default::default()
            }],
            "Back at start.",
        );
        let d6 = mission.advance_after_turn(
            &t_home,
            MotionMode::Armed,
            &journal_dir,
            Some(&work_dir),
            &mut journal,
        );
        assert!(matches!(d6, StepDecision::ContinueWithPrompt(_)));
        assert_eq!(mission.phase, MissionPhase::Summarize);

        let t_sum = done_turn(vec![], "Expedition complete!");
        let d7 = mission.advance_after_turn(
            &t_sum,
            MotionMode::Armed,
            &journal_dir,
            Some(&work_dir),
            &mut journal,
        );
        assert_eq!(d7, StepDecision::Hold);
        assert_eq!(mission.status, MissionStatus::Completed);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn readonly_mode_pauses_cleanly_on_pending_navigation_proposal_and_dead_end_backtracks() {
        let dir = std::env::temp_dir().join(format!(
            "playtime-autonomy-ro-{}",
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let journal_dir = dir.join("journal");
        let mut journal = JournalStore::default();
        let mut mission = MissionState::start(BehaviorId::Explorer, BehaviorConfig::default());
        mission.phase = MissionPhase::Navigate {
            from_stop_id: "stop_01".into(),
            candidate_id: Some("c1".into()),
            target_label: "Hallway".into(),
            target_hint: "viewpoint A".into(),
        };

        let mut ro_turn = done_turn(vec![], "Proposed moving to Hallway.");
        ro_turn.proposals.push(ProposalCard {
            id: "p1".into(),
            action: "goto".into(),
            label: "Go to Hallway".into(),
            status: ProposalStatus::Pending,
            ..Default::default()
        });
        let dec = mission.advance_after_turn(
            &ro_turn,
            MotionMode::ReadOnly,
            &journal_dir,
            None,
            &mut journal,
        );
        assert_eq!(dec, StepDecision::Hold);
        assert_eq!(mission.status, MissionStatus::WaitingConfirmation);

        // Dead-end backtrack test: stop_01 has pending c2; stop_02 has no pending -> backtracks to stop_01!
        mission.status = MissionStatus::Running;
        mission.stops = vec![
            StopNode {
                id: "stop_01".into(),
                stop_index: 1,
                parent_stop_id: None,
                pose: Some(StopPose {
                    x_m: 0.0,
                    y_m: 0.0,
                    heading_deg: 0.0,
                }),
                candidates: vec![JournalCandidate {
                    id: "c2".into(),
                    label: "South doorway".into(),
                    target_hint: "viewpoint C".into(),
                    status: CandidateStatus::Pending,
                }],
                ..Default::default()
            },
            StopNode {
                id: "stop_02".into(),
                stop_index: 2,
                parent_stop_id: Some("stop_01".into()),
                pose: Some(StopPose {
                    x_m: 0.8,
                    y_m: 0.0,
                    heading_deg: 0.0,
                }),
                candidates: vec![JournalCandidate {
                    id: "c1".into(),
                    label: "Corner".into(),
                    target_hint: "ahead".into(),
                    status: CandidateStatus::Pending,
                }],
                ..Default::default()
            },
        ];
        mission.current_stop_id = Some("stop_02".into());
        mission.phase = MissionPhase::Navigate {
            from_stop_id: "stop_02".into(),
            candidate_id: Some("c1".into()),
            target_label: "Corner".into(),
            target_hint: "ahead".into(),
        };
        let blocked = done_turn(vec![], "BLOCKED: wall ahead.");
        let dec2 = mission.advance_after_turn(
            &blocked,
            MotionMode::Armed,
            &journal_dir,
            None,
            &mut journal,
        );
        assert!(matches!(dec2, StepDecision::ContinueWithPrompt(_)));
        assert!(matches!(
            mission.phase,
            MissionPhase::Backtrack { ref target_stop_id, .. } if target_stop_id == "stop_01"
        ));

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn unknown_tether_pauses_before_navigate_preserving_pose_and_pending_candidates() {
        let dir = std::env::temp_dir().join(format!(
            "playtime-autonomy-tether-{}",
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let journal_dir = dir.join("journal");
        let work_dir = dir.join("scratch/work");
        fs::create_dir_all(&work_dir).unwrap();
        let mut journal = JournalStore::default();
        let mut mission = MissionState::start(BehaviorId::Explorer, BehaviorConfig::default());

        // Observe sees untruncated TurnTelemetry with pose (0.1, -0.2, 15.0) and tether="unknown".
        let mut t_obs = done_turn(vec![], "Observed stop 1.");
        t_obs.telemetry = Some(crate::model::TurnTelemetry {
            x_m: Some(0.1),
            y_m: Some(-0.2),
            heading_deg: Some(15.0),
            battery_v: Some(12.04),
            soc_pct: Some(91.0),
            tether_state: Some("unknown".into()),
            motion_armed: Some(false),
            view_id: Some("v1".into()),
            motion_succeeded: false,
            tether_blocked: false,
        });
        let d1 = mission.advance_after_turn(
            &t_obs,
            MotionMode::Armed,
            &journal_dir,
            Some(&work_dir),
            &mut journal,
        );
        assert!(matches!(d1, StepDecision::ContinueWithPrompt(_)));
        assert_eq!(
            mission.stops[0].pose,
            Some(StopPose {
                x_m: 0.1,
                y_m: -0.2,
                heading_deg: 15.0,
            })
        );

        // Document stop 1 with pending candidates -> must PAUSE before Navigate without marking blocked!
        fs::write(
            work_dir.join("stop_01_note.json"),
            r#"{"title":"Shelf Outlook","prose":"Yellow duck ahead.","candidates":[{"label":"Viewpoint B","target_hint":"-73 deg"}]}"#,
        )
        .unwrap();
        let t_doc = done_turn(vec![], "Documented stop 1.");
        let d2 = mission.advance_after_turn(
            &t_doc,
            MotionMode::Armed,
            &journal_dir,
            Some(&work_dir),
            &mut journal,
        );
        assert_eq!(d2, StepDecision::Hold);
        assert_eq!(mission.status, MissionStatus::Paused);
        assert_eq!(mission.consecutive_nav_failures, 0);
        assert_eq!(
            mission.stops[0].candidates[0].status,
            CandidateStatus::Pending
        );
        assert!(
            mission
                .last_note
                .as_deref()
                .unwrap_or("")
                .contains("Confirm Unplugged")
        );
        assert_eq!(
            journal.entries[0].location_label.as_deref(),
            Some("(0.10m, -0.20m) · 15°")
        );

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn in_place_pivot_and_small_drift_do_not_count_as_arrived_at_new_stop() {
        let dir = std::env::temp_dir().join(format!(
            "playtime-autonomy-pivot-{}",
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let journal_dir = dir.join("journal");
        let mut journal = JournalStore::default();
        let mut mission = MissionState::start(BehaviorId::Explorer, BehaviorConfig::default());
        mission.stops = vec![StopNode {
            id: "stop_01".into(),
            stop_index: 1,
            parent_stop_id: None,
            pose: Some(StopPose {
                x_m: -0.10,
                y_m: 0.05,
                heading_deg: 14.0,
            }),
            candidates: vec![
                JournalCandidate {
                    id: "c1".into(),
                    label: "Box side".into(),
                    target_hint: "+60 deg".into(),
                    status: CandidateStatus::Pending,
                },
                JournalCandidate {
                    id: "c2".into(),
                    label: "Shelf".into(),
                    target_hint: "0 deg".into(),
                    status: CandidateStatus::Pending,
                },
            ],
            ..Default::default()
        }];
        mission.current_stop_id = Some("stop_01".into());
        mission.phase = MissionPhase::Navigate {
            from_stop_id: "stop_01".into(),
            candidate_id: Some("c1".into()),
            target_label: "Box side".into(),
            target_hint: "+60 deg".into(),
        };

        // Turn ran `step(pivot:+60)` (ok=true, drifted 5 cm) then forward step was vetoed -> BLOCKED.
        let pivot_only = done_turn(
            vec![
                ToolTrace {
                    index: 1,
                    name: "step".into(),
                    status: ToolStatus::Done,
                    detail: Some(
                        "args:\n{\"angle_deg\": 60.0, \"kind\": \"pivot\"}\n\nresult:\n{\"ok\":true,\"gyro_deg\":58.7,\"pose\":{\"x_m\":-0.123,\"y_m\":0.005,\"heading_deg\":72.4}}"
                            .into(),
                    ),
                    ..Default::default()
                },
                ToolTrace {
                    index: 2,
                    name: "step".into(),
                    status: ToolStatus::Done,
                    detail: Some(
                        "args:\n{\"distance_m\": 0.25, \"kind\": \"forward\"}\n\nresult:\n{\"ok\":false,\"vetoed\":true,\"reason\":\"supervisor_rejected\"}"
                            .into(),
                    ),
                    ..Default::default()
                },
            ],
            "BLOCKED — forward translation vetoed.",
        );
        let dec = mission.advance_after_turn(
            &pivot_only,
            MotionMode::Armed,
            &journal_dir,
            None,
            &mut journal,
        );
        assert!(matches!(dec, StepDecision::ContinueWithPrompt(_)));
        // Must NOT create stop_02 or mark c1 visited; should mark c1 blocked and try c2!
        assert_eq!(
            mission.stops[0].candidates[0].status,
            CandidateStatus::Blocked
        );
        assert!(matches!(
            mission.phase,
            MissionPhase::Navigate { ref target_label, .. } if target_label == "Shelf"
        ));

        let _ = fs::remove_dir_all(&dir);
    }
}
