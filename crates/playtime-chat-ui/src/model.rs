//! Host-agnostic view model for Playtime Operator Chat sessions, turns,
//! tool calls, context usage, inline images, and operator confirmation cards.

use serde::{Deserialize, Serialize};
use serde_json::Value;

/// Session-level motion authority state (used for embodied presets such as Mouse).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MotionMode {
    ReadOnly,
    Armed,
}

/// Independent operator authority toggles for Space Wars sessions.
/// Both default to `false` (confirm-gated via proposal cards) and can be
/// flipped mid-session without invalidating conversation history.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SpacewarsAuthority {
    pub app_control: bool,
    pub training_mutations: bool,
}

/// Static + live header configuration supplied by the host or runner.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ChatConfigView {
    pub title: String,
    pub assistant_name: String,
    pub profile_label: Option<String>,
    pub authority_note: String,
    pub composer_hint: String,
    pub empty_state_hint: String,
    pub show_close_button: bool,
    pub controls_enabled: bool,
    pub motion_mode: Option<MotionMode>,
    pub spacewars_authority: Option<SpacewarsAuthority>,
    pub emergency_stop_available: bool,
    pub emergency_stop_label: String,
    pub emergency_stop_tooltip: String,
    pub armed_mode_label: String,
    pub armed_mode_tooltip: String,
    pub readonly_mode_tooltip: String,
    pub rover_hardware_controls_available: bool,
    pub notes_available: bool,
    pub notes_filename: Option<String>,
    pub memory_available: bool,
    pub scratch_available: bool,
    pub journal_available: bool,
    pub behaviors_available: bool,
}

impl Default for ChatConfigView {
    fn default() -> Self {
        Self {
            title: "Operator Chat".into(),
            assistant_name: "Playtime".into(),
            profile_label: None,
            authority_note: "Playtime compacting harness".into(),
            composer_hint: "Ask Playtime to inspect state, analyze data, or run tools…".into(),
            empty_state_hint:
                "Start a conversation below. Tool calls, thinking, and context usage stream live."
                    .into(),
            show_close_button: false,
            controls_enabled: true,
            motion_mode: None,
            spacewars_authority: None,
            emergency_stop_available: false,
            emergency_stop_label: "STOP Rover".into(),
            emergency_stop_tooltip: "Immediately send POST /stop to Mouse".into(),
            armed_mode_label: "Motion armed".into(),
            armed_mode_tooltip:
                "Autonomous bounded motion is armed for this chat. Click to disarm back to Read-only."
                    .into(),
            readonly_mode_tooltip:
                "Click to arm autonomous bounded motion for the next turn in this chat (--allow-motion)."
                    .into(),
            rover_hardware_controls_available: false,
            notes_available: false,
            notes_filename: None,
            memory_available: false,
            scratch_available: false,
            journal_available: false,
            behaviors_available: false,
        }
    }
}

/// One file entry inside a session's scratchpad (`/scratch` or `/in`).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScratchFileView {
    pub path: String,
    pub bytes: u64,
}

/// Snapshot of a session's sandboxed scratchpad files and optional text preview.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ScratchSnapshot {
    pub session_id: String,
    pub files: Vec<ScratchFileView>,
    pub input_files: Vec<ScratchFileView>,
    pub total_bytes: u64,
    pub preview_path: Option<String>,
    pub preview_content: Option<String>,
}

/// Compact summary row shown in the session selector dropdown.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChatSessionSummary {
    pub id: String,
    pub title: String,
    pub turns_count: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub updated_at: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub badge: Option<String>,
    #[serde(default)]
    pub needs_recovery: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub motion_mode: Option<MotionMode>,
}

/// Context-window occupancy and compaction count for the header pill.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChatContextSummary {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context_tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub used_tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub percent: Option<u64>,
    #[serde(default = "default_trigger_percent")]
    pub trigger_percent: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub trigger_tokens: Option<u64>,
    #[serde(default)]
    pub compactions: u64,
}

fn default_trigger_percent() -> u64 {
    75
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TurnStatus {
    #[default]
    Running,
    Completed,
    Stopped,
    Failed,
}

impl TurnStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Running => "running",
            Self::Completed => "completed",
            Self::Stopped => "stopped",
            Self::Failed => "failed",
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ToolStatus {
    #[default]
    Running,
    Done,
    Error,
}

/// One captured heading stop inside a `survey_from_here` spatial overlay.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SurveyStopAnnotation {
    pub index: u64,
    pub bearing_deg: f64,
    pub heading_deg: f64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub forward_clearance_m: Option<f64>,
    #[serde(default)]
    pub low_hazard: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub nearest_low_m: Option<f64>,
}

/// Structured spatial geometry extracted from untruncated Mouse tool results so
/// host map/3D views (e.g. `mouse-desktop`) can overlay surveys and planned
/// routes cleanly without scraping truncated tool detail text.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum MouseSpatialAnnotation {
    Survey {
        start_x_m: f64,
        start_y_m: f64,
        start_heading_deg: f64,
        stops: Vec<SurveyStopAnnotation>,
    },
    PlannedRoute {
        label: String,
        #[serde(default)]
        dry_run: bool,
        world_waypoints: Vec<[f64; 2]>,
    },
}

/// One tool invocation inside a chat turn.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct ToolTrace {
    pub index: usize,
    pub name: String,
    pub status: ToolStatus,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub summary: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub spatial: Option<MouseSpatialAnnotation>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub started_at_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub elapsed_ms: Option<u64>,
}

/// Format an elapsed duration in milliseconds for compact UI badges (`4s`, `1m 12s`).
pub fn format_elapsed_ms(ms: u64) -> String {
    let secs = ms / 1000;
    if secs < 60 {
        format!("{secs}s")
    } else if secs < 3600 {
        format!("{}m {:02}s", secs / 60, secs % 60)
    } else {
        format!("{}h {:02}m", secs / 3600, (secs % 3600) / 60)
    }
}

/// Inline image captured during a turn (e.g., Mouse `look` JPEG or map PNG).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TurnImage {
    pub id: String,
    pub label: String,
    pub mime: String,
    #[serde(skip)]
    pub bytes: Vec<u8>,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProposalStatus {
    #[default]
    Pending,
    Queued,
    Running,
    Completed,
    Blocked,
    Failed,
    Interrupted,
    Discarded,
}

impl ProposalStatus {
    pub fn label(self) -> &'static str {
        match self {
            Self::Pending => "Awaiting your confirmation",
            Self::Queued => "queued",
            Self::Running => "running",
            Self::Completed => "completed",
            Self::Blocked => "blocked",
            Self::Failed => "failed",
            Self::Interrupted => "interrupted",
            Self::Discarded => "discarded",
        }
    }
}

/// Operator confirmation card (Devbot action preview OR Mouse read-only motion proposal).
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct ProposalCard {
    pub id: String,
    pub action: String,
    pub label: String,
    #[serde(default)]
    pub rationale: String,
    #[serde(default)]
    pub fields: Vec<(String, String)>,
    #[serde(default)]
    pub effects: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
    #[serde(default)]
    pub status: ProposalStatus,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub progress_phase: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    #[serde(default)]
    pub can_refresh: bool,
    #[serde(default)]
    pub payload: Value,
}

/// Per-turn usage & timing footer displayed beneath an assistant turn.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TurnUsage {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context_input_tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context_tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub generated_tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model_calls: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub elapsed_ms: Option<u64>,
    #[serde(default)]
    pub compacted: bool,
}

impl TurnUsage {
    pub fn is_empty(&self) -> bool {
        self.context_input_tokens.is_none()
            && self.generated_tokens.is_none()
            && self.model_calls.is_none()
            && self.elapsed_ms.is_none()
            && !self.compacted
    }
}

/// Compact structured Mouse telemetry extracted from untruncated tool results
/// inside the streaming reducer so autonomous behaviors never lose `pose`,
/// `tether_state`, `motion_armed`, or battery readings to detail truncation.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct TurnTelemetry {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub x_m: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub y_m: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub heading_deg: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub battery_v: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub soc_pct: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tether_state: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub motion_armed: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub view_id: Option<String>,
    #[serde(default)]
    pub motion_succeeded: bool,
    #[serde(default)]
    pub tether_blocked: bool,
}

/// One user prompt + streaming assistant response inside a chat session.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct ChatTurn {
    pub id: String,
    pub prompt: String,
    #[serde(default)]
    pub status: TurnStatus,
    #[serde(default)]
    pub started_at: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub finished_at: Option<String>,
    #[serde(default)]
    pub assistant_text: String,
    #[serde(default)]
    pub thinking_text: String,
    #[serde(default)]
    pub tools: Vec<ToolTrace>,
    #[serde(default)]
    pub images: Vec<TurnImage>,
    #[serde(default)]
    pub proposals: Vec<ProposalCard>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stop_reason: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    #[serde(default)]
    pub needs_recovery: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub usage: Option<TurnUsage>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub telemetry: Option<TurnTelemetry>,
}

/// Format token counts compactly (`850`, `20.6k`, `262k`).
pub fn format_tokens(n: u64) -> String {
    if n >= 100_000 {
        format!("{}k", n / 1000)
    } else if n >= 1_000 {
        format!("{:.1}k", n as f64 / 1000.0)
    } else {
        n.to_string()
    }
}

/// Compute label, hover tooltip, and near-compaction warning flag for a context pill.
pub fn context_pill_spec(ctx: &ChatContextSummary) -> Option<(String, String, bool)> {
    let total = ctx.context_tokens;
    let used = ctx.used_tokens;
    let trigger_pct = if ctx.trigger_percent == 0 {
        75
    } else {
        ctx.trigger_percent
    };
    let compactions = ctx.compactions;
    let pct = ctx.percent.or_else(|| match (used, total) {
        (Some(u), Some(t)) if t > 0 => Some((u.saturating_mul(100) / t).min(100)),
        _ => None,
    });

    let mut label = match (used, total, pct) {
        (Some(u), Some(t), Some(p)) => {
            format!("{} / {} ctx ({p}%)", format_tokens(u), format_tokens(t))
        }
        (Some(u), None, _) => format!("{} ctx", format_tokens(u)),
        (None, Some(t), _) => format!("{} ctx", format_tokens(t)),
        _ if compactions > 0 => "compacting".into(),
        _ => return None,
    };
    if compactions > 0 {
        label.push_str(&format!(" · {compactions} compacted"));
    }

    let mut tip = vec!["Playtime compacting harness".to_owned()];
    if let Some(t) = total {
        let trigger_toks = ctx
            .trigger_tokens
            .unwrap_or_else(|| t.saturating_mul(trigger_pct) / 100);
        tip.push(format!(
            "Context window: {t} tokens (auto-compacts at {trigger_pct}% ≈ {trigger_toks})"
        ));
    }
    if let Some(u) = used {
        tip.push(format!("Latest call input bound: {u} tokens"));
    }
    tip.push(format!("Compactions in this session: {compactions}"));
    let warn = pct.is_some_and(|p| p >= trigger_pct.saturating_sub(5));
    Some((label, tip.join("\n"), warn))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn context_pill_formats_usage_compactions_and_warning_threshold() {
        assert_eq!(format_tokens(850), "850");
        assert_eq!(format_tokens(12_400), "12.4k");
        assert_eq!(format_tokens(262_144), "262k");

        let normal = ChatContextSummary {
            context_tokens: Some(262_144),
            used_tokens: Some(42_100),
            percent: Some(16),
            trigger_percent: 75,
            trigger_tokens: None,
            compactions: 1,
        };
        let (label, tip, warn) = context_pill_spec(&normal).unwrap();
        assert_eq!(label, "42.1k / 262k ctx (16%) · 1 compacted");
        assert!(tip.contains("auto-compacts at 75%"));
        assert!(!warn);

        let near = ChatContextSummary {
            context_tokens: Some(262_144),
            used_tokens: Some(188_000),
            percent: Some(71),
            trigger_percent: 75,
            trigger_tokens: None,
            compactions: 0,
        };
        let (label, _, warn) = context_pill_spec(&near).unwrap();
        assert_eq!(label, "188k / 262k ctx (71%)");
        assert!(warn);
    }
}
