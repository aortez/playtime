//! Lead role orchestration: bounded helper dispatch, zero-token event waiting,
//! plain-code-verified report inspection, deterministic claim diffing, and
//! guaranteed process-tree cleanup.

use crate::{
    Result, inplace,
    runtime::{Effects, TurnTiming},
    worker,
};
use async_trait::async_trait;
use playtime_engine::{
    Effect, EffectKind, Outcome, ToolRequest, chat::ConversationConfig, execution::ToolProfile,
};
use playtime_local::PrivateDirectory;
use playtime_protocol::helper::{
    LEAD_CAPABILITY, MAX_EXPECTED_CLAIM_IDS, MAX_HELPER_BRIEF_BYTES, MAX_HELPER_LABEL_BYTES,
    VerifiedHelperReport, diff_verified_reports, is_valid_identifier,
};
use playtime_strata::ModelLock;
use rustix::process::{Pid, Signal};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, BTreeSet, VecDeque},
    fs,
    net::Ipv4Addr,
    path::{Path, PathBuf},
    process::Stdio,
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::{io::AsyncReadExt, process::Command, sync::mpsc, task::JoinHandle, time::Instant};
use tokio_util::sync::CancellationToken;

pub const CAPABILITY: &str = LEAD_CAPABILITY;
pub const SEATS_SCHEMA_VERSION: u32 = 1;
const DEFAULT_MAX_HELPERS: u32 = 16;
const MAX_MAX_HELPERS: u32 = 64;
const DEFAULT_MAX_CONCURRENT: u32 = 4;
const MAX_MAX_CONCURRENT: u32 = 16;
const DEFAULT_HELPER_WALL_SECONDS: u64 = 600;
const DEFAULT_HELPER_REPAIR_TURNS: u32 = 1;
const MAX_STDERR_BYTES: usize = 256 * 1024;
const READ_SLICE_BYTES: usize = 16 * 1024;

pub const INSTRUCTIONS: &str = "\
You are a Lead directing bounded work inside an approved window. \
You may inspect and edit the project checkout directly with exec, read_file, and write_file, \
and you may delegate bounded investigations, audits, measurements, or scratch prototypes to helpers using \
assign_helper, wait_events, read_helper_report, diff_helper_claims, and cancel_helper. \
\
Operating discipline: \
- Keep helpers focused on bounded, self-contained briefs. Helpers read the project checkout read-only and write only inside their own private scratch directory. \
- After assigning one or more helpers, call wait_events to sleep at zero inference tokens until a helper finishes — never busy-poll with sleep or repeated exec checks. \
- Plain code verifies every helper's claims[], units/denominators, committed tool evidence references, expected_claim_ids, and on-disk scratch artifact SHA-256 digests BEFORE waking you. Treat any helper event with verified=false as unverified and inspect diagnostics or reassign. Verified helper IDs may be cited in update_ledger as ref:<helper_id>. \
- For high-stakes measurements or blind replication, assign two helpers the same brief with identical expected_claim_ids, wait for both, and call diff_helper_claims to compare their verified claims deterministically before trusting prose. \
- Never commit, publish, access unrelated external services, or read host credentials. Preserve Git HEAD, branch, index, refs, and configuration. \
- Before finishing, ensure all useful helper findings are integrated or reconciled and any unneeded running helpers are waited for or cancelled. \
\
Final response must be ONE JSON object, without Markdown fences, matching the worker report contract: \
status (checkpoint, completed, needs_input, or blocked), summary (string), changes (string array), \
verification (array of {evidence_ref:string} from your own exec checks in this invocation), \
remaining_work (string array), questions (string array), blockers (string array). \
completed requires at least one passing exec check and no remaining work, questions, or blockers.";

fn default_max_helpers() -> u32 {
    DEFAULT_MAX_HELPERS
}
fn default_max_concurrent() -> u32 {
    DEFAULT_MAX_CONCURRENT
}
fn default_helper_wall_seconds() -> u64 {
    DEFAULT_HELPER_WALL_SECONDS
}
fn default_helper_generated_tokens() -> u64 {
    worker::DEFAULT_GENERATED_TOKENS
}
fn default_helper_tokens_per_call() -> u64 {
    worker::DEFAULT_TOKENS_PER_CALL
}
fn default_helper_model_seconds() -> u64 {
    worker::DEFAULT_MODEL_SECONDS
}
fn default_helper_repair_turns() -> u32 {
    DEFAULT_HELPER_REPAIR_TURNS
}
fn default_max_concurrent_per_seat() -> u32 {
    1
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct HelperSeatConfig {
    pub endpoint: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub allow_private_endpoint: Option<Ipv4Addr>,
    pub model_lock: PathBuf,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub executable: Option<PathBuf>,
    #[serde(default = "default_helper_wall_seconds")]
    pub wall_seconds: u64,
    #[serde(default = "default_helper_generated_tokens")]
    pub generated_tokens: u64,
    #[serde(default = "default_helper_tokens_per_call")]
    pub tokens_per_call: u64,
    #[serde(default = "default_helper_model_seconds")]
    pub model_seconds: u64,
    #[serde(default = "default_helper_repair_turns")]
    pub repair_turns: u32,
    #[serde(default = "default_max_concurrent_per_seat")]
    pub max_concurrent: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct HelperSeatsFile {
    pub schema_version: u32,
    #[serde(default = "default_max_helpers")]
    pub max_helpers: u32,
    #[serde(default = "default_max_concurrent")]
    pub max_concurrent: u32,
    pub seats: BTreeMap<String, HelperSeatConfig>,
}

impl HelperSeatsFile {
    pub fn load_private(path: &Path) -> Result<Self> {
        let bytes = playtime_local::read_private(path, 256 * 1024)?;
        let parsed: Self = serde_json::from_slice(&bytes)?;
        parsed.validate()?;
        Ok(parsed)
    }

    pub fn validate(&self) -> Result<()> {
        if self.schema_version != SEATS_SCHEMA_VERSION {
            return Err(format!(
                "unsupported helper seats schema_version {}; expected {SEATS_SCHEMA_VERSION}",
                self.schema_version
            )
            .into());
        }
        if self.max_helpers == 0 || self.max_helpers > MAX_MAX_HELPERS {
            return Err(format!("helper seats max_helpers must be 1..={MAX_MAX_HELPERS}").into());
        }
        if self.max_concurrent == 0 || self.max_concurrent > MAX_MAX_CONCURRENT {
            return Err(
                format!("helper seats max_concurrent must be 1..={MAX_MAX_CONCURRENT}").into(),
            );
        }
        if self.seats.is_empty() {
            return Err("helper seats configuration must define at least one seat".into());
        }
        for (name, seat) in &self.seats {
            if !is_valid_identifier(name, 64) {
                return Err(format!("invalid helper seat name {name:?}").into());
            }
            if seat.endpoint.trim().is_empty() {
                return Err(format!("seat {name:?} has empty endpoint").into());
            }
            if let Some(addr) = seat.allow_private_endpoint {
                if !addr.is_private() {
                    return Err(format!(
                        "seat {name:?} allow_private_endpoint {addr} must be private IPv4"
                    )
                    .into());
                }
                playtime_strata::Endpoint::parse_private(&seat.endpoint, addr)?;
            } else {
                playtime_strata::Endpoint::parse(&seat.endpoint)?;
            }
            if !seat.model_lock.is_absolute() || !seat.model_lock.is_file() {
                return Err(format!(
                    "seat {name:?} model_lock {} must be an existing absolute file",
                    seat.model_lock.display()
                )
                .into());
            }
            let lock: ModelLock = serde_json::from_slice(&fs::read(&seat.model_lock)?)?;
            lock.validate()?;
            if let Some(exec) = &seat.executable
                && (!exec.is_absolute() || !exec.is_file())
            {
                return Err(format!(
                    "seat {name:?} executable {} must be an existing absolute file",
                    exec.display()
                )
                .into());
            }
            if seat.wall_seconds < 10 || seat.wall_seconds > 7200 {
                return Err(format!("seat {name:?} wall_seconds must be 10..=7200").into());
            }
            if seat.repair_turns > crate::contract::MAX_REPAIR_TURNS {
                return Err(format!("seat {name:?} repair_turns must be 0..=1").into());
            }
            if seat.max_concurrent == 0 || seat.max_concurrent > self.max_concurrent {
                return Err(format!(
                    "seat {name:?} max_concurrent must be 1..={}",
                    self.max_concurrent
                )
                .into());
            }
        }
        Ok(())
    }

    /// Frozen seat identity summary bound into the Lead's execution config.
    pub fn binding(&self) -> Result<Value> {
        let mut seats = serde_json::Map::new();
        for (name, seat) in &self.seats {
            let lock: ModelLock = serde_json::from_slice(&fs::read(&seat.model_lock)?)?;
            seats.insert(
                name.clone(),
                json!({
                    "model_fingerprint": lock.fingerprint()?,
                    "wall_seconds": seat.wall_seconds,
                    "generated_tokens": seat.generated_tokens,
                    "repair_turns": seat.repair_turns,
                    "max_concurrent": seat.max_concurrent,
                }),
            );
        }
        Ok(json!({
            "capability": CAPABILITY,
            "schema_version": self.schema_version,
            "max_helpers": self.max_helpers,
            "max_concurrent": self.max_concurrent,
            "seats": seats,
        }))
    }

    pub fn inventory_description(&self) -> String {
        let mut lines = vec![format!(
            "Configured helper seats (max {} dispatches per turn, max {} concurrent):",
            self.max_helpers, self.max_concurrent
        )];
        for (name, seat) in &self.seats {
            let desc = seat
                .description
                .as_deref()
                .map(|d| format!(" — {d}"))
                .unwrap_or_default();
            lines.push(format!(
                "- {name}: max_wall={}s, max_concurrent={}, repair_turns={}{desc}",
                seat.wall_seconds, seat.max_concurrent, seat.repair_turns
            ));
        }
        lines.join("\n")
    }
}

pub fn inplace_config(
    lock: &ModelLock,
    workspace: &inplace::Workspace,
    seats: &HelperSeatsFile,
    wall_seconds: u64,
) -> Result<ConversationConfig> {
    if workspace.is_read_only() {
        return Err("lead role requires a standard (writable) in-place workspace".into());
    }
    let mut config = worker::inplace_config(lock, workspace, wall_seconds)?;
    let combined_binding = serde_json::to_vec(&json!({
        "workspace": workspace.binding(),
        "lead": seats.binding()?,
    }))?;
    config.workspace = playtime_core::Sha256Digest::new(sha256_hex(&combined_binding))?;
    config.execution.tool_profile = ToolProfile::InPlaceLeadV1;
    config.execution.limits.log_bytes = (256 * 1024 * 1024).try_into()?;
    config.instructions = format!(
        "{INSTRUCTIONS}\nProject checkout: {}",
        workspace.root().display()
    );
    config.inventory = format!(
        "{}\n\n{}",
        workspace.inventory(),
        seats.inventory_description()
    );
    config.validate()?;
    Ok(config)
}

fn sha256_hex(bytes: &[u8]) -> String {
    Sha256::digest(bytes)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum HelperRunState {
    Running,
    Completed,
    VerificationFailed,
    Failed,
    Cancelled,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct HelperOutcomeRecord {
    pub helper_id: String,
    pub seat: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    pub state: HelperRunState,
    pub verified: bool,
    pub cleanup_complete: bool,
    pub elapsed_ms: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub shared_endpoint: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub enqueued_offset_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub spawned_offset_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub queued_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exit_code: Option<i32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub report_sha256: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub diagnostics: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub usage: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timing: Option<TurnTiming>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub compact_report: Option<Value>,
    pub scratch_dir: PathBuf,
    pub run_dir: PathBuf,
}

struct FinishedHelper {
    outcome: HelperOutcomeRecord,
    verified_report: Option<VerifiedHelperReport>,
}

struct RunningHelper {
    seat: String,
    label: Option<String>,
    shared_endpoint: bool,
    cancel: CancellationToken,
    handle: JoinHandle<()>,
}

struct QueuedHelper {
    helper_id: String,
    seat_name: String,
    seat: HelperSeatConfig,
    label: Option<String>,
    expected_claim_ids: Vec<String>,
    wall_seconds: u64,
    enqueued_offset_ms: u64,
    helper_dir: PathBuf,
    run_dir: PathBuf,
    state_dir: PathBuf,
    scratch_dir: PathBuf,
}

fn endpoints_match(a: &str, b: &str) -> bool {
    a.trim().trim_end_matches('/') == b.trim().trim_end_matches('/')
}

struct HelperCompletion {
    finished: FinishedHelper,
}

/// Manages bounded helper subprocesses for one Lead turn.
pub struct LeadEffects<E> {
    pub inner: E,
    checkout: PathBuf,
    environment_identity: String,
    lead_endpoint: String,
    helpers_root: PathBuf,
    run_dir: PathBuf,
    seats: HelperSeatsFile,
    external_pids: Arc<Mutex<BTreeSet<i32>>>,
    turn_start: Instant,
    turn_wall_seconds: u64,
    next_ordinal: u32,
    running: BTreeMap<String, RunningHelper>,
    queued: VecDeque<QueuedHelper>,
    finished: BTreeMap<String, FinishedHelper>,
    undelivered: VecDeque<String>,
    completion_tx: mpsc::UnboundedSender<HelperCompletion>,
    completion_rx: mpsc::UnboundedReceiver<HelperCompletion>,
}

impl<E> LeadEffects<E> {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        inner: E,
        checkout: PathBuf,
        environment_identity: String,
        lead_endpoint: String,
        run_dir: PathBuf,
        seats: HelperSeatsFile,
        external_pids: Arc<Mutex<BTreeSet<i32>>>,
        turn_wall_seconds: u64,
    ) -> Result<Self> {
        let helpers_root = run_dir.join("helpers");
        PrivateDirectory::open(&helpers_root, true)?;
        let (completion_tx, completion_rx) = mpsc::unbounded_channel();
        Ok(Self {
            inner,
            checkout,
            environment_identity,
            lead_endpoint,
            helpers_root,
            run_dir,
            seats,
            external_pids,
            turn_start: Instant::now(),
            turn_wall_seconds,
            next_ordinal: 1,
            running: BTreeMap::new(),
            queued: VecDeque::new(),
            finished: BTreeMap::new(),
            undelivered: VecDeque::new(),
            completion_tx,
            completion_rx,
        })
    }

    pub fn summary_value(&self) -> Value {
        let entries: Vec<Value> = self
            .finished
            .values()
            .map(|item| {
                let claims_total = item.verified_report.as_ref().map_or(0, |r| r.claims.len());
                let claims_verified = item.verified_report.as_ref().map_or(0, |r| {
                    r.claims
                        .iter()
                        .filter(|c| c.status == playtime_protocol::helper::ClaimStatus::Verified)
                        .count()
                });
                let mut entry = json!({
                    "helper_id": item.outcome.helper_id,
                    "seat": item.outcome.seat,
                    "label": item.outcome.label,
                    "state": item.outcome.state,
                    "verified": item.outcome.verified,
                    "cleanup_complete": item.outcome.cleanup_complete,
                    "elapsed_ms": item.outcome.elapsed_ms,
                    "report_sha256": item.outcome.report_sha256,
                    "claims_total": claims_total,
                    "claims_verified": claims_verified,
                    "diagnostics": item.outcome.diagnostics,
                });
                if let Some(shared) = item.outcome.shared_endpoint {
                    entry["shared_endpoint"] = shared.into();
                }
                if let Some(queued_ms) = item.outcome.queued_ms {
                    entry["queued_ms"] = queued_ms.into();
                }
                if let Some(usage) = &item.outcome.usage {
                    entry["usage"] = usage.clone();
                }
                if let Some(timing) = &item.outcome.timing {
                    entry["timing"] = json!(timing);
                }
                entry
            })
            .collect();
        json!({
            "schema_version": 1,
            "dispatched": self.next_ordinal.saturating_sub(1),
            "still_running": self.running.len() + self.queued.len(),
            "helpers": entries,
        })
    }

    /// Reserve a graceful wind-down buffer at the end of long Lead turns (>= 120 s)
    /// so helpers complete early and the Lead can update the ledger and emit a
    /// clean `checkpoint` JSON report instead of hitting a hard `wall_limit`.
    fn wind_down_seconds(&self) -> u64 {
        if self.turn_wall_seconds >= 120 {
            (self.turn_wall_seconds / 12).clamp(60, 120)
        } else {
            15
        }
    }

    fn remaining_turn_seconds(&self) -> u64 {
        let turn_deadline = self.turn_start + Duration::from_secs(self.turn_wall_seconds);
        turn_deadline
            .saturating_duration_since(Instant::now())
            .as_secs()
    }

    fn maybe_attach_wind_down(&self, mut value: Value) -> Value {
        if self.turn_wall_seconds >= 120 {
            let rem = self.remaining_turn_seconds();
            let wind_down = self.wind_down_seconds();
            if rem <= wind_down
                && let Some(obj) = value.as_object_mut()
            {
                obj.insert("wind_down_active".into(), true.into());
                obj.insert("remaining_turn_seconds".into(), rem.into());
                obj.entry("wind_down_notice".to_owned()).or_insert_with(|| {
                    format!(
                        "Wall budget wind-down (~{rem}s remaining in this turn): stop dispatching new helpers or long commands. Call update_ledger to save progress and immediately emit your final checkpoint JSON report now."
                    )
                    .into()
                });
            }
        }
        value
    }

    fn drain_ready_completions(&mut self) {
        while let Ok(msg) = self.completion_rx.try_recv() {
            let id = msg.finished.outcome.helper_id.clone();
            self.running.remove(&id);
            self.finished.insert(id.clone(), msg.finished);
            self.undelivered.push_back(id);
        }
    }

    async fn handle_assign_helper(&mut self, arguments: &Value) -> Value {
        self.drain_ready_completions();
        let Some(seat_name) = arguments["seat"].as_str() else {
            return json!({"error": "seat must be a string"});
        };
        let Some(brief) = arguments["brief"].as_str() else {
            return json!({"error": "brief must be a string"});
        };
        if brief.trim().is_empty() || brief.len() > MAX_HELPER_BRIEF_BYTES {
            return json!({"error": format!("brief must be 1..={MAX_HELPER_BRIEF_BYTES} non-whitespace bytes")});
        }
        let label = match arguments.get("label") {
            None | Some(Value::Null) => None,
            Some(v) => match v.as_str() {
                Some(s) if is_valid_identifier(s, MAX_HELPER_LABEL_BYTES) => Some(s.to_owned()),
                _ => {
                    return json!({"error": format!("label must match [A-Za-z0-9][A-Za-z0-9._-]{{0,{}}}", MAX_HELPER_LABEL_BYTES - 1)});
                }
            },
        };
        let expected_claim_ids: Vec<String> = match arguments.get("expected_claim_ids") {
            None | Some(Value::Null) => Vec::new(),
            Some(Value::Array(items)) => {
                if items.len() > MAX_EXPECTED_CLAIM_IDS {
                    return json!({"error": format!("expected_claim_ids exceeds max {MAX_EXPECTED_CLAIM_IDS}")});
                }
                let mut seen = BTreeSet::new();
                let mut parsed = Vec::with_capacity(items.len());
                for item in items {
                    let Some(id) = item.as_str() else {
                        return json!({"error": "expected_claim_ids entries must be strings"});
                    };
                    if !is_valid_identifier(id, playtime_protocol::helper::MAX_CLAIM_ID_BYTES) {
                        return json!({"error": format!("invalid expected claim id {id:?}")});
                    }
                    if seen.insert(id.to_owned()) {
                        parsed.push(id.to_owned());
                    }
                }
                parsed
            }
            Some(_) => return json!({"error": "expected_claim_ids must be an array of strings"}),
        };

        let Some(seat) = self.seats.seats.get(seat_name).cloned() else {
            let names: Vec<&str> = self.seats.seats.keys().map(String::as_str).collect();
            return json!({"error": format!("unknown helper seat {seat_name:?}; configured seats: {}", names.join(", "))});
        };

        let dispatched_so_far = self.next_ordinal - 1;
        if dispatched_so_far >= self.seats.max_helpers {
            return json!({"error": format!("helper dispatch limit ({}) reached for this turn", self.seats.max_helpers)});
        }
        if (self.running.len() + self.queued.len()) as u32 >= self.seats.max_concurrent {
            return json!({"error": format!("maximum concurrent helpers ({}) already active; call wait_events first", self.seats.max_concurrent)});
        }
        let seat_busy: Vec<String> = self
            .running
            .iter()
            .filter(|(_, h)| h.seat == seat_name)
            .map(|(id, _)| id.clone())
            .chain(
                self.queued
                    .iter()
                    .filter(|h| h.seat_name == seat_name)
                    .map(|h| h.helper_id.clone()),
            )
            .collect();
        if seat_busy.len() as u32 >= seat.max_concurrent {
            return json!({"error": format!("seat {seat_name:?} is busy ({:?}); call wait_events first or assign an idle seat", seat_busy)});
        }

        let rem_total = self.remaining_turn_seconds();
        let wind_down = self.wind_down_seconds();
        let remaining_turn_secs = rem_total.saturating_sub(wind_down);
        let min_helper_secs = if self.turn_wall_seconds >= 120 {
            30
        } else {
            10
        };
        if remaining_turn_secs < min_helper_secs {
            return json!({
                "error": format!(
                    "wall_budget_wind_down: only ~{rem_total}s remaining in this turn (wind-down reserves {wind_down}s); do not dispatch new helpers. Call update_ledger to save your progress and immediately emit your final checkpoint JSON report now."
                ),
                "wind_down_active": true,
                "remaining_turn_seconds": rem_total,
            });
        }
        let requested_wall = arguments
            .get("wall_seconds")
            .and_then(Value::as_u64)
            .unwrap_or(seat.wall_seconds);
        let wall_seconds = requested_wall
            .min(seat.wall_seconds)
            .min(remaining_turn_secs)
            .max(10);

        let helper_id = format!("helper-{:03}", self.next_ordinal);
        self.next_ordinal += 1;

        let helper_dir = self.helpers_root.join(&helper_id);
        let run_dir = helper_dir.join("run");
        let state_dir = helper_dir.join("state");
        let scratch_dir = helper_dir.join("scratch");
        let shared_endpoint = endpoints_match(&seat.endpoint, &self.lead_endpoint);
        let enqueued_offset_ms = self.turn_start.elapsed().as_millis() as u64;
        if let Err(err) = (|| -> Result<()> {
            let dir = PrivateDirectory::open(&helper_dir, true)?;
            PrivateDirectory::open(&run_dir, true)?;
            PrivateDirectory::open(&state_dir, true)?;
            PrivateDirectory::open(&scratch_dir, true)?;
            dir.write_new("brief.txt", brief.as_bytes())?;
            let dispatch = json!({
                "schema_version": 1,
                "helper_id": helper_id,
                "seat": seat_name,
                "label": label,
                "brief_sha256": sha256_hex(brief.as_bytes()),
                "expected_claim_ids": expected_claim_ids,
                "wall_seconds": wall_seconds,
                "scratch_dir": scratch_dir,
                "shared_endpoint": shared_endpoint,
                "enqueued_offset_ms": enqueued_offset_ms,
                "started_offset_ms": enqueued_offset_ms,
            });
            dir.write_new("dispatch.json", &serde_json::to_vec_pretty(&dispatch)?)?;
            Ok(())
        })() {
            return json!({"error": format!("failed to prepare helper directory: {err}")});
        }

        let spec = QueuedHelper {
            helper_id: helper_id.clone(),
            seat_name: seat_name.to_owned(),
            seat,
            label: label.clone(),
            expected_claim_ids: expected_claim_ids.clone(),
            wall_seconds,
            enqueued_offset_ms,
            helper_dir,
            run_dir,
            state_dir,
            scratch_dir: scratch_dir.clone(),
        };

        if shared_endpoint {
            // Defer spawning until wait_events so the Lead is idle on the shared
            // single-slot inference endpoint and never trips Busy checks.
            self.queued.push_back(spec);
            return json!({
                "helper_id": helper_id,
                "seat": seat_name,
                "label": label,
                "status": "queued",
                "shared_endpoint": true,
                "wall_seconds": wall_seconds,
                "scratch_dir": scratch_dir,
                "expected_claim_ids": expected_claim_ids,
                "note": "helper shares the lead inference endpoint and will start as soon as you call wait_events",
            });
        }

        if let Err(err) = self.spawn_helper_process(spec, false) {
            return json!({"error": err});
        }

        json!({
            "helper_id": helper_id,
            "seat": seat_name,
            "label": label,
            "status": "running",
            "wall_seconds": wall_seconds,
            "scratch_dir": scratch_dir,
            "expected_claim_ids": expected_claim_ids,
        })
    }

    fn spawn_helper_process(
        &mut self,
        spec: QueuedHelper,
        shared_endpoint: bool,
    ) -> std::result::Result<(), String> {
        let executable = match spec.seat.executable.clone() {
            Some(path) => path,
            None => std::env::current_exe()
                .map_err(|err| format!("cannot resolve playtime-task binary: {err}"))?,
        };
        let remaining_available = self
            .remaining_turn_seconds()
            .saturating_sub(self.wind_down_seconds());
        let wall_seconds = spec.wall_seconds.min(remaining_available).max(10);

        let brief_path = spec.helper_dir.join("brief.txt");
        let mut cmd = Command::new(&executable);
        cmd.arg("--role")
            .arg("helper")
            .arg("--tool-backend")
            .arg("in-place")
            .arg("--environment-identity")
            .arg(&self.environment_identity)
            .arg("--endpoint")
            .arg(&spec.seat.endpoint)
            .arg("--model-lock")
            .arg(&spec.seat.model_lock)
            .arg("--workspace")
            .arg(&self.checkout)
            .arg("--scratch-dir")
            .arg(&spec.scratch_dir)
            .arg("--run-dir")
            .arg(&spec.run_dir)
            .arg("--state-dir")
            .arg(&spec.state_dir)
            .arg("--request")
            .arg(&brief_path)
            .arg("--wall-seconds")
            .arg(wall_seconds.to_string())
            .arg("--generated-tokens")
            .arg(spec.seat.generated_tokens.to_string())
            .arg("--tokens-per-call")
            .arg(spec.seat.tokens_per_call.to_string())
            .arg("--model-seconds")
            .arg(spec.seat.model_seconds.to_string())
            .arg("--repair-turns")
            .arg(spec.seat.repair_turns.to_string());
        if let Some(addr) = spec.seat.allow_private_endpoint {
            cmd.arg("--allow-private-endpoint").arg(addr.to_string());
        }
        for claim_id in &spec.expected_claim_ids {
            cmd.arg("--expected-claim-id").arg(claim_id);
        }
        cmd.stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .process_group(0)
            .kill_on_drop(true);

        let child = cmd
            .spawn()
            .map_err(|err| format!("failed to spawn helper {}: {err}", spec.helper_id))?;

        let pid = child.id().and_then(|id| i32::try_from(id).ok());
        if let Some(pid) = pid
            && let Ok(mut guard) = self.external_pids.lock()
        {
            guard.insert(pid);
        }

        let helper_cancel = CancellationToken::new();
        let tx = self.completion_tx.clone();
        let external_pids = self.external_pids.clone();
        let seat_owned = spec.seat_name.clone();
        let label_owned = spec.label.clone();
        let id_owned = spec.helper_id.clone();
        let cancel_watch = helper_cancel.clone();

        let spawned_offset_ms = self.turn_start.elapsed().as_millis() as u64;
        let queued_ms = spawned_offset_ms.saturating_sub(spec.enqueued_offset_ms);
        let enqueued_offset_ms = spec.enqueued_offset_ms;

        let handle = tokio::spawn(async move {
            let started = Instant::now();
            let finished = watch_helper_process(
                child,
                pid,
                external_pids,
                id_owned,
                seat_owned,
                label_owned,
                spec.helper_dir,
                spec.run_dir,
                spec.state_dir,
                spec.scratch_dir,
                started,
                shared_endpoint,
                enqueued_offset_ms,
                spawned_offset_ms,
                queued_ms,
                cancel_watch,
            )
            .await;
            let _ = tx.send(HelperCompletion { finished });
        });

        self.running.insert(
            spec.helper_id,
            RunningHelper {
                seat: spec.seat_name,
                label: spec.label,
                shared_endpoint,
                cancel: helper_cancel,
                handle,
            },
        );
        Ok(())
    }

    fn record_unstarted_outcome(
        &mut self,
        spec: QueuedHelper,
        state: HelperRunState,
        diagnostics: Option<String>,
    ) {
        let now_offset_ms = self.turn_start.elapsed().as_millis() as u64;
        let outcome = HelperOutcomeRecord {
            helper_id: spec.helper_id.clone(),
            seat: spec.seat_name,
            label: spec.label,
            state,
            verified: false,
            cleanup_complete: true,
            elapsed_ms: 0,
            shared_endpoint: Some(true),
            enqueued_offset_ms: Some(spec.enqueued_offset_ms),
            spawned_offset_ms: None,
            queued_ms: Some(now_offset_ms.saturating_sub(spec.enqueued_offset_ms)),
            exit_code: None,
            report_sha256: None,
            diagnostics,
            usage: None,
            timing: None,
            compact_report: None,
            scratch_dir: spec.scratch_dir,
            run_dir: spec.run_dir,
        };
        if let Ok(dir) = PrivateDirectory::open(&spec.helper_dir, false)
            && let Ok(bytes) = serde_json::to_vec_pretty(&outcome)
        {
            let _ = dir.replace("outcome.json", &bytes);
        }
        let id = spec.helper_id;
        self.finished.insert(
            id.clone(),
            FinishedHelper {
                outcome,
                verified_report: None,
            },
        );
        self.undelivered.push_back(id);
    }

    fn start_next_queued_shared_helper(&mut self, filter: &Option<BTreeSet<String>>) {
        while !self.running.values().any(|h| h.shared_endpoint) {
            let pos = self.queued.iter().position(|h| {
                filter
                    .as_ref()
                    .is_none_or(|set| set.contains(h.helper_id.as_str()))
            });
            let Some(idx) = pos else {
                break;
            };
            let spec = self.queued.remove(idx).expect("index valid");
            let helper_dir = spec.helper_dir.clone();
            let run_dir = spec.run_dir.clone();
            let state_dir = spec.state_dir.clone();
            let scratch_dir = spec.scratch_dir.clone();
            let helper_id = spec.helper_id.clone();
            let seat_name = spec.seat_name.clone();
            let label = spec.label.clone();
            let enqueued_offset_ms = spec.enqueued_offset_ms;
            if let Err(err) = self.spawn_helper_process(spec, true) {
                self.record_unstarted_outcome(
                    QueuedHelper {
                        helper_id,
                        seat_name,
                        seat: self
                            .seats
                            .seats
                            .values()
                            .next()
                            .cloned()
                            .expect("seat exists"),
                        label,
                        expected_claim_ids: Vec::new(),
                        wall_seconds: 10,
                        enqueued_offset_ms,
                        helper_dir,
                        run_dir,
                        state_dir,
                        scratch_dir,
                    },
                    HelperRunState::Failed,
                    Some(err),
                );
            }
        }
    }

    async fn handle_wait_events(
        &mut self,
        arguments: &Value,
        deadline: Instant,
        cancel: CancellationToken,
    ) -> Value {
        let wait_start = Instant::now();
        self.drain_ready_completions();

        let filter: Option<BTreeSet<String>> = match arguments.get("helper_ids") {
            None | Some(Value::Null) => None,
            Some(Value::Array(items)) => {
                let mut set = BTreeSet::new();
                for item in items {
                    let Some(id) = item.as_str() else {
                        return json!({"error": "helper_ids must contain strings"});
                    };
                    let is_queued = self.queued.iter().any(|h| h.helper_id == id);
                    if !self.running.contains_key(id)
                        && !is_queued
                        && !self.finished.contains_key(id)
                    {
                        return json!({"error": format!("unknown helper_id {id:?}")});
                    }
                    set.insert(id.to_owned());
                }
                Some(set)
            }
            Some(_) => return json!({"error": "helper_ids must be an array of strings"}),
        };
        let wait_all = arguments["wait_all"].as_bool().unwrap_or(false);

        let matches_filter =
            |id: &str| -> bool { filter.as_ref().is_none_or(|set| set.contains(id)) };

        // Launch the next queued shared-endpoint helper now that the Lead is
        // blocked inside wait_events (zero Lead inference requests in flight).
        self.start_next_queued_shared_helper(&filter);

        let mut delivered_ids: Vec<String> = Vec::new();
        let mut remaining_undelivered = VecDeque::new();
        while let Some(id) = self.undelivered.pop_front() {
            if matches_filter(&id) {
                delivered_ids.push(id);
            } else {
                remaining_undelivered.push_back(id);
            }
        }
        self.undelivered = remaining_undelivered;

        let matching_pending_count =
            |running: &BTreeMap<String, RunningHelper>, queued: &VecDeque<QueuedHelper>| -> usize {
                running.keys().filter(|id| matches_filter(id)).count()
                    + queued
                        .iter()
                        .filter(|h| matches_filter(&h.helper_id))
                        .count()
            };

        let should_wait = if matching_pending_count(&self.running, &self.queued) == 0 {
            false
        } else if wait_all || self.running.values().any(|h| h.shared_endpoint) {
            true
        } else {
            delivered_ids.is_empty()
        };

        let mut timed_out = false;
        let mut cancelled = false;
        let mut used_shared_endpoint = self.running.values().any(|h| h.shared_endpoint);
        if should_wait {
            let mut max_stop = deadline
                .checked_sub(Duration::from_secs(2))
                .unwrap_or(deadline);
            if self.turn_wall_seconds >= 120 {
                let wind_down_stop = self.turn_start
                    + Duration::from_secs(
                        self.turn_wall_seconds
                            .saturating_sub(self.wind_down_seconds()),
                    );
                max_stop = max_stop.min(wind_down_stop);
            }
            let caller_stop =
                if let Some(secs) = arguments.get("timeout_seconds").and_then(Value::as_u64) {
                    (Instant::now() + Duration::from_secs(secs)).min(max_stop)
                } else {
                    max_stop
                };

            loop {
                // Never return to the Lead while a shared-endpoint helper is
                // still running on the same server, or the Lead's next model
                // call would collide with it. Wait up to max_stop instead.
                let shared_active = self.running.values().any(|h| h.shared_endpoint);
                used_shared_endpoint |= shared_active;
                let wait_stop = if shared_active { max_stop } else { caller_stop };
                tokio::select! {
                    msg = self.completion_rx.recv() => {
                        let Some(msg) = msg else {
                            break;
                        };
                        let id = msg.finished.outcome.helper_id.clone();
                        let was_shared = self
                            .running
                            .remove(&id)
                            .is_some_and(|h| h.shared_endpoint);
                        used_shared_endpoint |= was_shared;
                        self.finished.insert(id.clone(), msg.finished);
                        if matches_filter(&id) {
                            delivered_ids.push(id);
                        } else {
                            self.undelivered.push_back(id);
                        }
                        if wait_all {
                            if was_shared && !self.queued.is_empty() {
                                wait_for_shared_endpoint_idle(
                                    &self.lead_endpoint,
                                    deadline,
                                    &cancel,
                                )
                                .await;
                            }
                            self.start_next_queued_shared_helper(&filter);
                            used_shared_endpoint |=
                                self.running.values().any(|h| h.shared_endpoint);
                            let mut rest = VecDeque::new();
                            while let Some(uid) = self.undelivered.pop_front() {
                                if matches_filter(&uid) {
                                    delivered_ids.push(uid);
                                } else {
                                    rest.push_back(uid);
                                }
                            }
                            self.undelivered = rest;
                            if matching_pending_count(&self.running, &self.queued) == 0 {
                                break;
                            }
                        } else if (!delivered_ids.is_empty()
                            && !self.running.values().any(|h| h.shared_endpoint))
                            || matching_pending_count(&self.running, &self.queued) == 0
                        {
                            break;
                        }
                    }
                    _ = tokio::time::sleep_until(wait_stop) => {
                        timed_out = true;
                        break;
                    }
                    _ = cancel.cancelled() => {
                        cancelled = true;
                        break;
                    }
                }
            }

            // If max_stop expired while a shared-endpoint helper is still alive,
            // cancel and reap it before returning so the shared inference server
            // is idle before the Lead issues its next request.
            if timed_out && !cancelled {
                let shared_ids: Vec<String> = self
                    .running
                    .iter()
                    .filter(|(_, h)| h.shared_endpoint)
                    .map(|(id, _)| id.clone())
                    .collect();
                for id in shared_ids {
                    if let Some(running) = self.running.remove(&id) {
                        used_shared_endpoint = true;
                        running.cancel.cancel();
                        let reap_stop = deadline.min(Instant::now() + Duration::from_secs(12));
                        let _ = tokio::time::timeout_at(reap_stop, running.handle).await;
                    }
                }
                self.drain_ready_completions();
                let mut rest = VecDeque::new();
                while let Some(id) = self.undelivered.pop_front() {
                    if matches_filter(&id) {
                        delivered_ids.push(id);
                    } else {
                        rest.push_back(id);
                    }
                }
                self.undelivered = rest;
            }
            if used_shared_endpoint && !cancelled {
                wait_for_shared_endpoint_idle(&self.lead_endpoint, deadline, &cancel).await;
            }
        }

        let events: Vec<Value> = delivered_ids
            .iter()
            .filter_map(|id| self.finished.get(id))
            .map(|item| {
                let mut ev = json!({
                    "helper_id": item.outcome.helper_id,
                    "seat": item.outcome.seat,
                    "label": item.outcome.label,
                    "state": item.outcome.state,
                    "verified": item.outcome.verified,
                    "cleanup_complete": item.outcome.cleanup_complete,
                    "elapsed_ms": item.outcome.elapsed_ms,
                    "scratch_dir": item.outcome.scratch_dir,
                });
                if let Some(report) = &item.outcome.compact_report {
                    ev["report"] = report.clone();
                }
                if let Some(diag) = &item.outcome.diagnostics {
                    ev["diagnostics"] = diag.clone().into();
                }
                ev
            })
            .collect();

        let still_running: Vec<Value> = self
            .running
            .iter()
            .map(|(id, h)| json!({"helper_id": id, "seat": h.seat, "label": h.label}))
            .chain(self.queued.iter().map(|h| {
                json!({"helper_id": h.helper_id, "seat": h.seat_name, "label": h.label, "state": "queued"})
            }))
            .collect();

        json!({
            "events": events,
            "still_running": still_running,
            "timed_out": timed_out,
            "cancelled": cancelled,
            "waited_ms": wait_start.elapsed().as_millis() as u64,
        })
    }

    fn handle_read_helper_report(&mut self, arguments: &Value) -> Value {
        self.drain_ready_completions();
        let Some(helper_id) = arguments["helper_id"].as_str() else {
            return json!({"error": "helper_id must be a string"});
        };
        if let Some(running) = self.running.get(helper_id) {
            return json!({
                "helper_id": helper_id,
                "seat": running.seat,
                "label": running.label,
                "state": "running",
                "verified": false,
                "note": "helper is still running; call wait_events before reading its report"
            });
        }
        if let Some(queued) = self.queued.iter().find(|h| h.helper_id == helper_id) {
            return json!({
                "helper_id": helper_id,
                "seat": queued.seat_name,
                "label": queued.label,
                "state": "queued",
                "verified": false,
                "note": "helper is queued on the shared inference endpoint; call wait_events to run it"
            });
        }
        let Some(item) = self.finished.get(helper_id) else {
            return json!({"error": format!("unknown helper_id {helper_id:?}")});
        };
        let section = arguments
            .get("section")
            .and_then(Value::as_str)
            .unwrap_or("claims");
        let offset = arguments
            .get("offset_bytes")
            .and_then(Value::as_u64)
            .unwrap_or(0) as usize;

        match section {
            "summary" => json!({
                "helper_id": helper_id,
                "seat": item.outcome.seat,
                "label": item.outcome.label,
                "state": item.outcome.state,
                "verified": item.outcome.verified,
                "cleanup_complete": item.outcome.cleanup_complete,
                "elapsed_ms": item.outcome.elapsed_ms,
                "report": item.outcome.compact_report,
                "diagnostics": item.outcome.diagnostics,
            }),
            "claims" => match &item.verified_report {
                Some(report) => json!({
                    "helper_id": helper_id,
                    "verified": true,
                    "status": report.status,
                    "claims": report.claims,
                    "summary": report.summary,
                    "not_checked": report.not_checked,
                    "questions": report.questions,
                    "blockers": report.blockers,
                }),
                None => json!({
                    "helper_id": helper_id,
                    "verified": false,
                    "state": item.outcome.state,
                    "diagnostics": item.outcome.diagnostics,
                }),
            },
            "artifacts" => match &item.verified_report {
                Some(report) => {
                    let entries: Vec<Value> = report
                        .artifacts
                        .iter()
                        .map(|a| {
                            json!({
                                "path": a.path,
                                "absolute_path": item.outcome.scratch_dir.join(&a.path),
                                "sha256": a.sha256,
                                "size_bytes": a.size_bytes,
                                "description": a.description,
                            })
                        })
                        .collect();
                    json!({
                        "helper_id": helper_id,
                        "verified": true,
                        "scratch_dir": item.outcome.scratch_dir,
                        "artifacts": entries,
                    })
                }
                None => json!({
                    "helper_id": helper_id,
                    "verified": false,
                    "scratch_dir": item.outcome.scratch_dir,
                    "diagnostics": item.outcome.diagnostics,
                }),
            },
            "diagnostics" => {
                let result_json = fs::read(item.outcome.run_dir.join("helper-result.json"))
                    .ok()
                    .and_then(|b| serde_json::from_slice::<Value>(&b).ok());
                let stderr_text =
                    fs::read_to_string(self.helpers_root.join(helper_id).join("stderr.log"))
                        .unwrap_or_default();
                let stderr_tail: String = if stderr_text.len() > READ_SLICE_BYTES {
                    let start =
                        stderr_text.floor_char_boundary(stderr_text.len() - READ_SLICE_BYTES);
                    stderr_text[start..].to_owned()
                } else {
                    stderr_text
                };
                json!({
                    "helper_id": helper_id,
                    "state": item.outcome.state,
                    "verified": item.outcome.verified,
                    "cleanup_complete": item.outcome.cleanup_complete,
                    "exit_code": item.outcome.exit_code,
                    "diagnostics": item.outcome.diagnostics,
                    "helper_result": result_json,
                    "stderr_tail": stderr_tail,
                })
            }
            "raw_report" => {
                let path = item.outcome.run_dir.join("helper-report.raw.txt");
                read_bounded_slice(
                    &path,
                    offset,
                    json!({"helper_id": helper_id, "verified": item.outcome.verified}),
                )
            }
            "evidence_log" => {
                let Some(ev_ref) = arguments.get("evidence_ref").and_then(Value::as_str) else {
                    return json!({"error": "section \"evidence_log\" requires evidence_ref"});
                };
                if ev_ref.is_empty()
                    || ev_ref.starts_with('.')
                    || ev_ref.contains('/')
                    || ev_ref.contains('\0')
                {
                    return json!({"error": "invalid evidence_ref name"});
                }
                let path = item.outcome.run_dir.join("artifacts").join(ev_ref);
                read_bounded_slice(
                    &path,
                    offset,
                    json!({"helper_id": helper_id, "evidence_ref": ev_ref, "verified": item.outcome.verified}),
                )
            }
            other => json!({"error": format!("unsupported section {other:?}")}),
        }
    }

    fn handle_diff_helper_claims(&mut self, arguments: &Value) -> Value {
        self.drain_ready_completions();
        let (Some(left_id), Some(right_id)) = (
            arguments["left_helper_id"].as_str(),
            arguments["right_helper_id"].as_str(),
        ) else {
            return json!({"error": "left_helper_id and right_helper_id must be strings"});
        };
        let get_verified = |id: &str| -> std::result::Result<&VerifiedHelperReport, String> {
            if self.running.contains_key(id) {
                return Err(format!("{id:?} is still running; call wait_events first"));
            }
            if self.queued.iter().any(|h| h.helper_id == id) {
                return Err(format!("{id:?} is queued; call wait_events first"));
            }
            let item = self
                .finished
                .get(id)
                .ok_or_else(|| format!("unknown helper_id {id:?}"))?;
            item.verified_report.as_ref().ok_or_else(|| {
                format!(
                    "{id:?} has no plain-code-verified report (state: {:?}; diagnostics: {})",
                    item.outcome.state,
                    item.outcome.diagnostics.as_deref().unwrap_or("none")
                )
            })
        };
        let left = match get_verified(left_id) {
            Ok(r) => r,
            Err(err) => return json!({"error": err}),
        };
        let right = match get_verified(right_id) {
            Ok(r) => r,
            Err(err) => return json!({"error": err}),
        };
        let diff = diff_verified_reports(left_id, left, right_id, right);
        serde_json::to_value(diff).unwrap_or_else(|e| json!({"error": e.to_string()}))
    }

    async fn handle_cancel_helper(&mut self, arguments: &Value, deadline: Instant) -> Value {
        self.drain_ready_completions();
        let Some(helper_id) = arguments["helper_id"].as_str() else {
            return json!({"error": "helper_id must be a string"});
        };
        let Some(reason) = arguments["reason"].as_str() else {
            return json!({"error": "reason must be a string"});
        };
        if let Some(pos) = self.queued.iter().position(|h| h.helper_id == helper_id) {
            let spec = self.queued.remove(pos).expect("index valid");
            let _ = PrivateDirectory::open(&spec.helper_dir, false).and_then(|dir| {
                dir.write_new(
                    "cancelled.json",
                    &serde_json::to_vec(&json!({"helper_id": helper_id, "reason": reason}))
                        .unwrap_or_default(),
                )
            });
            self.record_unstarted_outcome(
                spec,
                HelperRunState::Cancelled,
                Some(format!("cancelled before start: {reason}")),
            );
            self.undelivered.retain(|id| id != helper_id);
            return json!({
                "helper_id": helper_id,
                "state": "cancelled",
                "cleanup_complete": true,
                "reason": reason,
            });
        }
        let Some(running) = self.running.remove(helper_id) else {
            if let Some(done) = self.finished.get(helper_id) {
                return json!({
                    "helper_id": helper_id,
                    "state": done.outcome.state,
                    "already_finished": true,
                    "cleanup_complete": done.outcome.cleanup_complete,
                });
            }
            return json!({"error": format!("unknown helper_id {helper_id:?}")});
        };

        let _ = PrivateDirectory::open(&self.helpers_root.join(helper_id), false).and_then(|dir| {
            dir.write_new(
                "cancelled.json",
                &serde_json::to_vec(&json!({"helper_id": helper_id, "reason": reason}))
                    .unwrap_or_default(),
            )
        });
        let was_shared = running.shared_endpoint;
        running.cancel.cancel();
        let stop = deadline.min(Instant::now() + Duration::from_secs(12));
        let _ = tokio::time::timeout_at(stop, running.handle).await;
        if was_shared {
            let cancel = CancellationToken::new();
            wait_for_shared_endpoint_idle(&self.lead_endpoint, deadline, &cancel).await;
        }
        self.drain_ready_completions();
        // Remove cancelled helper from undelivered so future wait_events won't re-emit it.
        self.undelivered.retain(|id| id != helper_id);
        match self.finished.get(helper_id) {
            Some(done) => json!({
                "helper_id": helper_id,
                "state": done.outcome.state,
                "cleanup_complete": done.outcome.cleanup_complete,
                "reason": reason,
            }),
            None => json!({
                "helper_id": helper_id,
                "state": "cancelled",
                "cleanup_complete": false,
                "warning": "helper did not finish stopping before cancel deadline; turn cleanup will resolve it",
            }),
        }
    }

    async fn cleanup_helpers(&mut self, deadline: Instant) -> Vec<String> {
        // Idempotent across initial + repair turns so any helpers dispatched
        // during a repair turn are always reaped and written to helpers-summary.json.
        self.drain_ready_completions();

        let queued: Vec<QueuedHelper> = self.queued.drain(..).collect();
        for spec in queued {
            self.record_unstarted_outcome(
                spec,
                HelperRunState::Cancelled,
                Some("turn ended before queued helper started".to_owned()),
            );
        }
        self.undelivered.clear();

        let running: Vec<(String, RunningHelper)> =
            std::mem::take(&mut self.running).into_iter().collect();
        for (_, h) in &running {
            h.cancel.cancel();
        }
        let helper_deadline = deadline
            .checked_sub(Duration::from_secs(3))
            .unwrap_or(deadline);
        let mut residuals = Vec::new();
        for (id, h) in running {
            if tokio::time::timeout_at(helper_deadline, h.handle)
                .await
                .is_err()
            {
                residuals.push(format!("helper {id} did not exit before cleanup deadline"));
            }
        }
        self.drain_ready_completions();

        for (id, done) in &self.finished {
            if !done.outcome.cleanup_complete {
                residuals.push(format!(
                    "helper {id} cleanup incomplete ({})",
                    done.outcome.diagnostics.as_deref().unwrap_or("unresolved")
                ));
            }
        }

        if let Ok(records) = PrivateDirectory::open(&self.run_dir, false)
            && let Ok(bytes) = serde_json::to_vec_pretty(&self.summary_value())
        {
            let _ = records.replace("helpers-summary.json", &bytes);
        }
        residuals
    }
}

fn read_bounded_slice(path: &Path, offset: usize, mut meta: Value) -> Value {
    let bytes = match fs::read(path) {
        Ok(b) => b,
        Err(err) => return json!({"error": format!("failed to read {}: {err}", path.display())}),
    };
    let slice = bytes.get(offset..).unwrap_or_default();
    let take = slice.len().min(READ_SLICE_BYTES);
    meta["content"] = String::from_utf8_lossy(&slice[..take]).into_owned().into();
    meta["offset_bytes"] = offset.into();
    meta["total_bytes"] = bytes.len().into();
    meta["truncated"] = (slice.len() > take).into();
    meta
}

#[allow(clippy::too_many_arguments)]
async fn watch_helper_process(
    mut child: tokio::process::Child,
    pid: Option<i32>,
    external_pids: Arc<Mutex<BTreeSet<i32>>>,
    helper_id: String,
    seat: String,
    label: Option<String>,
    helper_dir: PathBuf,
    run_dir: PathBuf,
    state_dir: PathBuf,
    scratch_dir: PathBuf,
    started: Instant,
    shared_endpoint: bool,
    enqueued_offset_ms: u64,
    spawned_offset_ms: u64,
    queued_ms: u64,
    cancel: CancellationToken,
) -> FinishedHelper {
    let stdout = child.stdout.take();
    let stderr = child.stderr.take();
    let stdout_task = tokio::spawn(async move {
        if let Some(mut out) = stdout {
            let mut buf = [0u8; 8192];
            while let Ok(n) = out.read(&mut buf).await {
                if n == 0 {
                    break;
                }
            }
        }
    });
    let stderr_task = tokio::spawn(async move {
        let mut captured = Vec::new();
        if let Some(mut err) = stderr {
            let mut buf = [0u8; 8192];
            while let Ok(n) = err.read(&mut buf).await {
                if n == 0 {
                    break;
                }
                let room = MAX_STDERR_BYTES.saturating_sub(captured.len());
                if room > 0 {
                    captured.extend_from_slice(&buf[..n.min(room)]);
                }
            }
        }
        captured
    });

    let mut was_cancelled = false;
    let status = tokio::select! {
        res = child.wait() => res.ok(),
        _ = cancel.cancelled() => {
            was_cancelled = true;
            if let Some(p) = pid.and_then(Pid::from_raw) {
                // Signal the helper's process group gracefully so playtime-task
                // runs its own owned cleanup and writes its receipt.
                let _ = rustix::process::kill_process_group(p, Signal::TERM);
            }
            match tokio::time::timeout(Duration::from_secs(6), child.wait()).await {
                Ok(res) => res.ok(),
                Err(_) => {
                    if let Some(p) = pid.and_then(Pid::from_raw) {
                        let _ = rustix::process::kill_process_group(p, Signal::KILL);
                    }
                    let _ = child.start_kill();
                    tokio::time::timeout(Duration::from_secs(3), child.wait())
                        .await
                        .ok()
                        .and_then(|r| r.ok())
                }
            }
        }
    };

    if let Some(pid) = pid
        && let Ok(mut guard) = external_pids.lock()
    {
        guard.remove(&pid);
    }

    let _ = stdout_task.await;
    let stderr_bytes = stderr_task.await.unwrap_or_default();
    if let Ok(dir) = PrivateDirectory::open(&helper_dir, false) {
        let _ = dir.replace("stderr.log", &stderr_bytes);
    }

    let elapsed_ms = started.elapsed().as_millis() as u64;
    let exit_code = status.and_then(|s| s.code());
    let has_stale_fence = state_has_active_fence(&state_dir);

    let result_json: Option<Value> = fs::read(run_dir.join("helper-result.json"))
        .ok()
        .and_then(|b| serde_json::from_slice(&b).ok());

    let receipt_cleanup_complete = result_json
        .as_ref()
        .is_some_and(|v| v["cleanup"] == json!({"status": "complete"}));
    // Cleanup is confirmed when the helper process exited, no active fence
    // remains in its isolated state dir, and (if a receipt exists) the receipt
    // confirms complete cleanup.
    let cleanup_complete =
        status.is_some() && !has_stale_fence && (result_json.is_none() || receipt_cleanup_complete);

    let usage = result_json.as_ref().and_then(|v| v.get("usage").cloned());
    let timing: Option<TurnTiming> = result_json
        .as_ref()
        .and_then(|v| v.get("timing"))
        .and_then(|v| serde_json::from_value(v.clone()).ok())
        .or_else(|| {
            fs::read(run_dir.join("live-progress.json"))
                .ok()
                .and_then(|b| serde_json::from_slice::<Value>(&b).ok())
                .and_then(|v| v.get("timing").cloned())
                .and_then(|v| serde_json::from_value(v).ok())
        });

    let (state, verified, report_sha256, verified_report, diagnostics) = if was_cancelled {
        (
            HelperRunState::Cancelled,
            false,
            None,
            None,
            Some("cancelled by Lead".into()),
        )
    } else if let Some(ref receipt) = result_json
        && receipt["type"] == "helper_finished"
        && exit_code == Some(0)
        && cleanup_complete
    {
        match load_and_check_verified_report(&run_dir, receipt) {
            Ok((report, sha)) => (
                HelperRunState::Completed,
                true,
                Some(sha),
                Some(report),
                None,
            ),
            Err(err) => (
                HelperRunState::VerificationFailed,
                false,
                None,
                None,
                Some(err.to_string()),
            ),
        }
    } else if let Some(ref receipt) = result_json
        && receipt["type"] == "helper_failed"
    {
        let reason = receipt["reason"].as_str().unwrap_or("unknown");
        let detail = receipt["detail"].as_str().unwrap_or("");
        let msg = if detail.is_empty() {
            format!("helper failed ({reason})")
        } else {
            format!("helper failed ({reason}): {detail}")
        };
        let state = if matches!(reason, "invalid_claims" | "invalid_output") {
            HelperRunState::VerificationFailed
        } else {
            HelperRunState::Failed
        };
        (state, false, None, None, Some(msg))
    } else {
        let stderr_preview = String::from_utf8_lossy(&stderr_bytes);
        let first_line = stderr_preview.lines().last().unwrap_or("no stderr");
        let fence_note = if has_stale_fence {
            "; stale active fence remains in helper state"
        } else {
            ""
        };
        (
            HelperRunState::Failed,
            false,
            None,
            None,
            Some(format!(
                "helper exited with {:?}: {first_line}{fence_note}",
                exit_code
            )),
        )
    };

    let compact_report = verified_report
        .as_ref()
        .map(VerifiedHelperReport::compact_summary);

    let outcome = HelperOutcomeRecord {
        helper_id,
        seat,
        label,
        state,
        verified,
        cleanup_complete,
        elapsed_ms,
        shared_endpoint: Some(shared_endpoint),
        enqueued_offset_ms: Some(enqueued_offset_ms),
        spawned_offset_ms: Some(spawned_offset_ms),
        queued_ms: Some(queued_ms),
        exit_code,
        report_sha256,
        diagnostics,
        usage,
        timing,
        compact_report,
        scratch_dir,
        run_dir,
    };

    if let Ok(dir) = PrivateDirectory::open(&helper_dir, false)
        && let Ok(bytes) = serde_json::to_vec_pretty(&outcome)
    {
        let _ = dir.replace("outcome.json", &bytes);
    }

    FinishedHelper {
        outcome,
        verified_report,
    }
}

fn state_has_active_fence(state_dir: &Path) -> bool {
    let Ok(entries) = fs::read_dir(state_dir) else {
        return false;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        if name.to_str().is_some_and(|s| s.starts_with("project-"))
            && let Ok(dir) = PrivateDirectory::open(&entry.path(), false)
            && let Ok(names) = dir.names()
            && names
                .iter()
                .any(|n| n == "active" || n.starts_with("active-ro-"))
        {
            return true;
        }
    }
    false
}

fn load_and_check_verified_report(
    run_dir: &Path,
    receipt: &Value,
) -> Result<(VerifiedHelperReport, String)> {
    let expected_sha = receipt["report_sha256"]
        .as_str()
        .ok_or("helper receipt missing report_sha256")?;
    let bytes = fs::read(run_dir.join("helper-report.json"))?;
    let actual_sha = sha256_hex(&bytes);
    if actual_sha != expected_sha {
        return Err(format!(
            "helper-report.json sha256 mismatch: receipt {expected_sha}, disk {actual_sha}"
        )
        .into());
    }
    let report: VerifiedHelperReport = serde_json::from_slice(&bytes)?;
    Ok((report, actual_sha))
}

#[async_trait]
impl<E: Effects> Effects for LeadEffects<E> {
    async fn execute(
        &mut self,
        effect: &Effect,
        deadline: Instant,
        cancel: CancellationToken,
        chunks: mpsc::Sender<Value>,
    ) -> Outcome {
        if let EffectKind::Tool(ToolRequest { name, arguments }) = &effect.kind {
            match name.as_str() {
                "assign_helper" => {
                    let out = self.handle_assign_helper(arguments).await;
                    return Outcome::Tool(self.maybe_attach_wind_down(out));
                }
                "wait_events" => {
                    let out = self.handle_wait_events(arguments, deadline, cancel).await;
                    return Outcome::Tool(self.maybe_attach_wind_down(out));
                }
                "read_helper_report" => {
                    let out = self.handle_read_helper_report(arguments);
                    return Outcome::Tool(self.maybe_attach_wind_down(out));
                }
                "diff_helper_claims" => {
                    let out = self.handle_diff_helper_claims(arguments);
                    return Outcome::Tool(self.maybe_attach_wind_down(out));
                }
                "cancel_helper" => {
                    let out = self.handle_cancel_helper(arguments, deadline).await;
                    return Outcome::Tool(self.maybe_attach_wind_down(out));
                }
                _ => {}
            }
        }
        if matches!(effect.kind, EffectKind::Cleanup) {
            return Outcome::Cleaned(self.cleanup(deadline).await);
        }
        match self.inner.execute(effect, deadline, cancel, chunks).await {
            Outcome::Tool(value) => Outcome::Tool(self.maybe_attach_wind_down(value)),
            other => other,
        }
    }

    async fn cleanup(&mut self, deadline: Instant) -> Vec<String> {
        // Always stop and reap helpers BEFORE inner workspace cleanup so
        // external_pids is drained before inplace::Workspace::release sweeps.
        let mut residuals = self.cleanup_helpers(deadline).await;
        residuals.extend(self.inner.cleanup(deadline).await);
        residuals
    }
}

pub fn session_id(value: &str) -> Result<()> {
    let hex = value
        .strip_prefix("ptl-")
        .ok_or("invalid Playtime lead session ID")?;
    if hex.len() != 64
        || !hex
            .bytes()
            .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
    {
        return Err("invalid Playtime lead session ID".into());
    }
    Ok(())
}

pub fn capability() -> Value {
    json!({
        "protocol": "playtime-lead",
        "version": worker::PROTOCOL,
        "capability": CAPABILITY,
        "roles": ["lead"],
        "report": "worker-report-v1",
        "continuation": "completed-session-only",
        "caller_deadline": "unix-ms-v1",
        "tools": inplace::CAPABILITY,
        "lead_tools": [
            "assign_helper",
            "wait_events",
            "read_helper_report",
            "diff_helper_claims",
            "cancel_helper"
        ],
        "tool_backends": {"in-place": inplace::CAPABILITY}
    })
}

/// Wait briefly for a shared inference server (such as single-slot Strata)
/// to finish unwinding an aborted or just-finished helper request before the
/// Lead (or the next shared helper) calls `verify()`.
async fn wait_for_shared_endpoint_idle(
    lead_endpoint: &str,
    deadline: Instant,
    cancel: &CancellationToken,
) {
    let Ok(endpoint) = playtime_strata::Endpoint::parse(lead_endpoint) else {
        return;
    };
    let limits = playtime_strata::Limits::default();
    let stop = deadline.min(Instant::now() + Duration::from_secs(10));
    loop {
        if cancel.is_cancelled() || Instant::now() >= stop {
            return;
        }
        let probe_deadline = stop.min(Instant::now() + Duration::from_secs(2));
        match playtime_strata::inspect_endpoint(&endpoint, &limits, probe_deadline, cancel).await {
            Ok(seen) => {
                if seen.in_flight == 0
                    || (seen.identity.service == playtime_strata::Service::Basalt
                        && seen.in_flight < seen.identity.parallel)
                {
                    return;
                }
            }
            Err(_) => return,
        }
        tokio::select! {
            _ = tokio::time::sleep(Duration::from_millis(100)) => {}
            _ = cancel.cancelled() => return,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dummy_effects(turn_wall_seconds: u64, elapsed_seconds: u64) -> LeadEffects<()> {
        let token = playtime_local::Token::generate().unwrap();
        let dir = std::env::temp_dir().join(format!("playtime-lead-test-{}", token.expose()));
        PrivateDirectory::open(&dir, true).unwrap();
        let helpers_root = dir.join("helpers");
        PrivateDirectory::open(&helpers_root, true).unwrap();
        let (completion_tx, completion_rx) = mpsc::unbounded_channel();
        let mut seats = BTreeMap::new();
        seats.insert(
            "nash".to_owned(),
            HelperSeatConfig {
                endpoint: "http://127.0.0.1:9".to_owned(),
                allow_private_endpoint: None,
                model_lock: dir.join("lock.json"),
                executable: None,
                wall_seconds: 600,
                generated_tokens: 4096,
                tokens_per_call: 1024,
                model_seconds: 60,
                repair_turns: 1,
                max_concurrent: 1,
                description: None,
            },
        );
        LeadEffects {
            inner: (),
            checkout: dir.clone(),
            run_dir: dir.clone(),
            helpers_root,
            environment_identity: "test".to_owned(),
            lead_endpoint: "http://127.0.0.1:8".to_owned(),
            seats: HelperSeatsFile {
                schema_version: SEATS_SCHEMA_VERSION,
                max_helpers: 4,
                max_concurrent: 2,
                seats,
            },
            external_pids: Arc::new(Mutex::new(BTreeSet::new())),
            turn_start: Instant::now()
                .checked_sub(Duration::from_secs(elapsed_seconds))
                .unwrap_or_else(Instant::now),
            turn_wall_seconds,
            next_ordinal: 1,
            running: BTreeMap::new(),
            queued: VecDeque::new(),
            finished: BTreeMap::new(),
            undelivered: VecDeque::new(),
            completion_tx,
            completion_rx,
        }
    }

    #[tokio::test]
    async fn wind_down_refuses_late_helpers_and_annotates_tool_outputs() {
        let mut effects = dummy_effects(1800, 1700);
        assert_eq!(effects.wind_down_seconds(), 120);
        let err = effects
            .handle_assign_helper(&json!({
                "seat": "nash",
                "brief": "Run a late probe",
            }))
            .await;
        assert_eq!(err["wind_down_active"], true);
        assert!(
            err["error"]
                .as_str()
                .unwrap_or_default()
                .contains("wall_budget_wind_down")
        );
        let annotated = effects.maybe_attach_wind_down(json!({"exit_code": 0}));
        assert_eq!(annotated["wind_down_active"], true);
        assert!(
            annotated["wind_down_notice"]
                .as_str()
                .unwrap_or_default()
                .contains("update_ledger")
        );

        let early = dummy_effects(1800, 60);
        let clean = early.maybe_attach_wind_down(json!({"exit_code": 0}));
        assert!(clean.get("wind_down_active").is_none());
    }

    #[tokio::test]
    async fn shared_endpoint_queues_on_assign_and_cancels_cleanly_before_spawn() {
        let mut effects = dummy_effects(1800, 10);
        effects.lead_endpoint = "http://127.0.0.1:9/".to_owned();
        let assigned = effects
            .handle_assign_helper(&json!({
                "seat": "nash",
                "brief": "Run shared-endpoint check",
            }))
            .await;
        assert_eq!(assigned["status"], "queued");
        assert_eq!(assigned["shared_endpoint"], true);
        assert_eq!(effects.running.len(), 0);
        assert_eq!(effects.queued.len(), 1);

        let read = effects.handle_read_helper_report(&json!({"helper_id": "helper-001"}));
        assert_eq!(read["state"], "queued");

        let cancelled = effects
            .handle_cancel_helper(
                &json!({"helper_id": "helper-001", "reason": "test cancel"}),
                Instant::now() + Duration::from_secs(10),
            )
            .await;
        assert_eq!(cancelled["state"], "cancelled");
        assert_eq!(cancelled["cleanup_complete"], true);
        assert_eq!(effects.queued.len(), 0);
    }

    #[tokio::test]
    async fn wait_for_shared_endpoint_idle_polls_until_strata_in_flight_drains() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let status_polls = Arc::new(AtomicUsize::new(0));
        let polls_bg = status_polls.clone();

        let server = tokio::spawn(async move {
            loop {
                let Ok((mut stream, _)) = listener.accept().await else {
                    break;
                };
                let mut buf = [0u8; 2048];
                let Ok(n) = stream.read(&mut buf).await else {
                    continue;
                };
                if n == 0 {
                    continue;
                }
                let req = String::from_utf8_lossy(&buf[..n]);
                let path = req
                    .lines()
                    .next()
                    .and_then(|l| l.split_whitespace().nth(1))
                    .unwrap_or("/");
                let body = match path {
                    "/props" => json!({
                        "default_generation_settings":{"n_ctx":163840,"params":{"temperature":1.0}},
                        "total_slots":1,"model_alias":"fixture-gyro-m","chat_template":"t",
                        "chat_template_caps":{"supports_tools":true},"is_sleeping":false,
                        "model_path":"/fixture/gyro.gguf","build_info":"Strata 0.1.79"
                    }),
                    "/v1/status" => {
                        let count = polls_bg.fetch_add(1, Ordering::SeqCst) + 1;
                        let in_flight = if count < 3 { 1 } else { 0 };
                        json!({
                            "service":"strata","model":"fixture-gyro-m","engine":"0.1.79",
                            "loaded":true,"context":{"native":163840,"max_positions":163840},
                            "concurrency":{"serving":1},"dialects":["/v1/responses"],
                            "started":100,"activity":{"in_flight":in_flight}
                        })
                    }
                    "/settings" => json!({"shared":false,"defaults":{}}),
                    _ => json!({}),
                };
                let payload = body.to_string();
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    payload.len(),
                    payload
                );
                let _ = stream.write_all(resp.as_bytes()).await;
                let _ = stream.shutdown().await;
            }
        });

        let cancel = CancellationToken::new();
        wait_for_shared_endpoint_idle(
            &format!("http://{addr}/v1"),
            Instant::now() + Duration::from_secs(5),
            &cancel,
        )
        .await;

        assert_eq!(status_polls.load(Ordering::SeqCst), 3);
        server.abort();
    }
}
