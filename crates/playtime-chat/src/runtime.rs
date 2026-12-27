use crate::Result;
use playtime_engine::{Effect, EffectKind, Input, Outcome, RunResult, simulation::SequentialIds};
use playtime_harness::{Session, Turn};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    fs::{self, OpenOptions},
    io::Write,
    os::unix::fs::OpenOptionsExt,
    path::{Path, PathBuf},
    sync::Arc,
    time::{Duration, SystemTime, UNIX_EPOCH},
};
use tokio::{
    sync::{Mutex, mpsc},
    time::Instant,
};
use tokio_util::sync::CancellationToken;

#[derive(Clone, Debug, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Event {
    Started { turn: String },
    Effect { effect: Effect },
    Chunk { chunk: Value },
    ToolResult { value: Value },
    Stopped { result: Box<RunResult> },
}
pub fn events() -> (mpsc::Sender<Event>, mpsc::Receiver<Event>) {
    mpsc::channel(256)
}

/// Effects own their native bounds. A possibly dispatched failure must never be
/// retried here. `cleanup` must stop only this turn's owned processes and retain
/// uncertainty if cessation cannot be proven. The shared controller owns policy.
#[async_trait::async_trait]
pub trait Effects: Send + 'static {
    async fn execute(
        &mut self,
        effect: &Effect,
        deadline: Instant,
        cancel: CancellationToken,
        chunks: mpsc::Sender<Value>,
    ) -> Outcome;
    async fn cleanup(&mut self, deadline: Instant) -> Vec<String>;
}

#[async_trait::async_trait]
impl<E: Effects> Effects for Box<E> {
    async fn execute(
        &mut self,
        effect: &Effect,
        deadline: Instant,
        cancel: CancellationToken,
        chunks: mpsc::Sender<Value>,
    ) -> Outcome {
        (**self).execute(effect, deadline, cancel, chunks).await
    }

    async fn cleanup(&mut self, deadline: Instant) -> Vec<String> {
        (**self).cleanup(deadline).await
    }
}
/// Per-turn wall-clock attribution across inference, tool execution, zero-token
/// helper waits, cleanup, and harness overhead.
///
/// The seven duration buckets (`model_work_ms`, `model_compaction_ms`,
/// `model_handoff_ms`, `tool_ms`, `wait_events_ms`, `cleanup_ms`, `harness_ms`)
/// always sum exactly to `wall_ms`.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct TurnTiming {
    pub wall_ms: u64,
    pub model_work_ms: u64,
    pub model_compaction_ms: u64,
    pub model_handoff_ms: u64,
    pub tool_ms: u64,
    pub wait_events_ms: u64,
    pub cleanup_ms: u64,
    pub harness_ms: u64,
    pub model_calls: u64,
    pub compaction_calls: u64,
    pub handoff_calls: u64,
    pub tool_calls: u64,
    pub wait_events_calls: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effective_tok_per_s: Option<f64>,
}

impl TurnTiming {
    pub fn total_model_ms(&self) -> u64 {
        self.model_work_ms
            .saturating_add(self.model_compaction_ms)
            .saturating_add(self.model_handoff_ms)
    }

    pub fn compute_tok_per_s(known_generated_tokens: u64, total_model_ms: u64) -> Option<f64> {
        if known_generated_tokens == 0 || total_model_ms == 0 {
            return None;
        }
        let raw = (known_generated_tokens as f64) * 1000.0 / (total_model_ms as f64);
        Some((raw * 100.0).round() / 100.0)
    }

    /// Accumulate a follow-up turn (e.g., a schema repair turn) into this timing
    /// summary and recompute `effective_tok_per_s` over the combined tokens.
    pub fn merge(&mut self, other: &Self, total_known_generated_tokens: u64) {
        self.wall_ms = self.wall_ms.saturating_add(other.wall_ms);
        self.model_work_ms = self.model_work_ms.saturating_add(other.model_work_ms);
        self.model_compaction_ms = self
            .model_compaction_ms
            .saturating_add(other.model_compaction_ms);
        self.model_handoff_ms = self.model_handoff_ms.saturating_add(other.model_handoff_ms);
        self.tool_ms = self.tool_ms.saturating_add(other.tool_ms);
        self.wait_events_ms = self.wait_events_ms.saturating_add(other.wait_events_ms);
        self.cleanup_ms = self.cleanup_ms.saturating_add(other.cleanup_ms);
        self.harness_ms = self.harness_ms.saturating_add(other.harness_ms);
        self.model_calls = self.model_calls.saturating_add(other.model_calls);
        self.compaction_calls = self.compaction_calls.saturating_add(other.compaction_calls);
        self.handoff_calls = self.handoff_calls.saturating_add(other.handoff_calls);
        self.tool_calls = self.tool_calls.saturating_add(other.tool_calls);
        self.wait_events_calls = self
            .wait_events_calls
            .saturating_add(other.wait_events_calls);
        self.effective_tok_per_s =
            Self::compute_tok_per_s(total_known_generated_tokens, self.total_model_ms());
    }
}

pub struct Completed {
    pub session: Option<Session>,
    pub long_work: Option<playtime_protocol::long_work::LongWorkState>,
    pub result: RunResult,
    pub timing: TurnTiming,
}
type ChatTurn = Turn<SequentialIds>;
fn now(start: Instant) -> u64 {
    start.elapsed().as_millis().try_into().unwrap_or(u64::MAX)
}
async fn advance(
    mut turn: ChatTurn,
    start: Instant,
    input: Input,
) -> Result<(ChatTurn, Option<String>)> {
    Ok(tokio::task::spawn_blocking(move || {
        let error = turn.advance(now(start), input).err().map(|e| e.to_string());
        (turn, error)
    })
    .await?)
}
fn emit(tx: &mpsc::Sender<Event>, event: Event, cancel: &CancellationToken) {
    // A disconnected or blocked frontend stops work; it never blocks process
    // deadlines or permits an invisible stream of editing commands.
    if tx.try_send(event).is_err() {
        cancel.cancel();
    }
}

/// Runs one turn, including cleanup on storage/adapter errors. The owner must
/// signal `cancel`, not abort this future. On interruption the saved turn remains
/// fenced; only a successfully committed checkpoint returns a reusable Session.
pub async fn run_turn<E: Effects>(
    session: Session,
    input: String,
    effects: Arc<Mutex<E>>,
    events: mpsc::Sender<Event>,
    cancel: CancellationToken,
) -> Result<Completed> {
    run_turn_with_summary_override(session, input, None, effects, events, cancel).await
}

pub async fn run_turn_with_summary_override<E: Effects>(
    session: Session,
    input: String,
    summary_override: Option<String>,
    effects: Arc<Mutex<E>>,
    events: mpsc::Sender<Event>,
    cancel: CancellationToken,
) -> Result<Completed> {
    run_turn_with_live_progress(
        session,
        input,
        summary_override,
        effects,
        events,
        cancel,
        None,
    )
    .await
}

pub async fn run_turn_with_live_progress<E: Effects>(
    session: Session,
    input: String,
    summary_override: Option<String>,
    effects: Arc<Mutex<E>>,
    events: mpsc::Sender<Event>,
    cancel: CancellationToken,
    live_progress: Option<PathBuf>,
) -> Result<Completed> {
    run_turn_with_options(
        session,
        input,
        summary_override,
        None,
        effects,
        events,
        cancel,
        live_progress,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
pub async fn run_turn_with_options<E: Effects>(
    session: Session,
    input: String,
    summary_override: Option<String>,
    wall_cap_seconds: Option<u64>,
    effects: Arc<Mutex<E>>,
    events: mpsc::Sender<Event>,
    cancel: CancellationToken,
    live_progress: Option<PathBuf>,
) -> Result<Completed> {
    let start = Instant::now();
    let owned = cancel.child_token();
    let _on_drop = owned.clone().drop_guard();
    let mut result = drive(
        session,
        input,
        summary_override,
        wall_cap_seconds,
        effects.clone(),
        &events,
        owned,
        start,
        live_progress,
    )
    .await;
    if result.as_ref().is_ok_and(|done| {
        done.result.cleanup == playtime_protocol::events::CleanupOutcome::Complete
    }) {
        return result;
    }
    // Even a failure before begin/dispatch must release the project reservation.
    // The exclusive adapter borrow waits for any cancelled native task; its
    // absolute deadline remains independent of record persistence.
    let cleanup_started = Instant::now();
    let cleanup = effects
        .lock()
        .await
        .cleanup(Instant::now() + Duration::from_secs(20))
        .await;
    let fallback_cleanup_ms =
        u64::try_from(cleanup_started.elapsed().as_millis()).unwrap_or(u64::MAX);
    if let Ok(done) = result.as_mut() {
        done.timing.cleanup_ms = done.timing.cleanup_ms.saturating_add(fallback_cleanup_ms);
        let accounted = done
            .timing
            .total_model_ms()
            .saturating_add(done.timing.tool_ms)
            .saturating_add(done.timing.wait_events_ms)
            .saturating_add(done.timing.cleanup_ms);
        done.timing.wall_ms = now(start).max(accounted);
        done.timing.harness_ms = done.timing.wall_ms.saturating_sub(accounted);
    }
    if !cleanup.is_empty() {
        return Err(format!("owned cleanup unresolved: {}", cleanup.join("; ")).into());
    }
    result
}
#[derive(Default)]
struct LiveMetrics {
    model_calls: u64,
    tool_calls: u64,
    model_work_calls: u64,
    compaction_calls: u64,
    handoff_calls: u64,
    exec_tool_calls: u64,
    wait_events_calls: u64,
    model_work_ms: u64,
    model_compaction_ms: u64,
    model_handoff_ms: u64,
    tool_ms: u64,
    wait_events_ms: u64,
    cleanup_ms: u64,
    last_tool: Option<String>,
    active_effect: Option<String>,
    context_input_bound: Option<u64>,
}

impl LiveMetrics {
    fn snapshot(&self, elapsed_ms: u64, known_generated_tokens: u64) -> TurnTiming {
        let total_model_ms = self
            .model_work_ms
            .saturating_add(self.model_compaction_ms)
            .saturating_add(self.model_handoff_ms);
        let accounted = total_model_ms
            .saturating_add(self.tool_ms)
            .saturating_add(self.wait_events_ms)
            .saturating_add(self.cleanup_ms);
        let wall_ms = elapsed_ms.max(accounted);
        TurnTiming {
            wall_ms,
            model_work_ms: self.model_work_ms,
            model_compaction_ms: self.model_compaction_ms,
            model_handoff_ms: self.model_handoff_ms,
            tool_ms: self.tool_ms,
            wait_events_ms: self.wait_events_ms,
            cleanup_ms: self.cleanup_ms,
            harness_ms: wall_ms.saturating_sub(accounted),
            model_calls: self.model_work_calls,
            compaction_calls: self.compaction_calls,
            handoff_calls: self.handoff_calls,
            tool_calls: self.exec_tool_calls,
            wait_events_calls: self.wait_events_calls,
            effective_tok_per_s: TurnTiming::compute_tok_per_s(
                known_generated_tokens,
                total_model_ms,
            ),
        }
    }

    fn record_effect_elapsed(&mut self, kind: &EffectKind, elapsed_ms: u64) {
        match kind {
            EffectKind::Model(req) => match req.purpose {
                playtime_core::RequestPurpose::Work => {
                    self.model_work_ms = self.model_work_ms.saturating_add(elapsed_ms);
                }
                playtime_core::RequestPurpose::Compaction => {
                    self.model_compaction_ms = self.model_compaction_ms.saturating_add(elapsed_ms);
                }
                playtime_core::RequestPurpose::Handoff => {
                    self.model_handoff_ms = self.model_handoff_ms.saturating_add(elapsed_ms);
                }
            },
            EffectKind::Tool(req) => {
                if req.name == "wait_events" {
                    self.wait_events_ms = self.wait_events_ms.saturating_add(elapsed_ms);
                } else {
                    self.tool_ms = self.tool_ms.saturating_add(elapsed_ms);
                }
            }
            EffectKind::Cleanup => {
                self.cleanup_ms = self.cleanup_ms.saturating_add(elapsed_ms);
            }
            _ => {}
        }
    }
}

fn write_live_progress(
    path: Option<&Path>,
    turn: &ChatTurn,
    start: Instant,
    metrics: &LiveMetrics,
    phase: &str,
) {
    let Some(path) = path else {
        return;
    };
    let updated_unix_ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
        .unwrap_or(0);
    let ledger = turn.long_work_state().map(|lw| {
        use playtime_protocol::long_work::LedgerStatus;
        let (mut open, mut in_progress, mut done, mut blocked) = (0usize, 0usize, 0usize, 0usize);
        let items: Vec<Value> = lw
            .ledger
            .items
            .iter()
            .map(|item| {
                match item.status {
                    LedgerStatus::Open => open += 1,
                    LedgerStatus::InProgress => in_progress += 1,
                    LedgerStatus::Done => done += 1,
                    LedgerStatus::Blocked => blocked += 1,
                }
                json!({
                    "id": item.id,
                    "title": item.title,
                    "status": item.status.as_str(),
                    "evidence_count": item.evidence.len(),
                })
            })
            .collect();
        json!({
            "revision": lw.ledger_revision,
            "total": lw.ledger.items.len(),
            "open": open,
            "in_progress": in_progress,
            "done": done,
            "blocked": blocked,
            "items": items,
        })
    });
    let usage = turn.usage();
    let stop_reason = turn.result().map(|r| r.reason);
    let cleanup_complete = turn
        .result()
        .map(|r| r.cleanup == playtime_protocol::events::CleanupOutcome::Complete);
    let elapsed_ms = now(start);
    let timing = metrics.snapshot(elapsed_ms, usage.known_generated_tokens());
    let payload = json!({
        "schema_version": 1,
        "turn_id": turn.id().to_string(),
        "phase": phase,
        "updated_unix_ms": updated_unix_ms,
        "elapsed_ms": elapsed_ms,
        "model_calls": metrics.model_calls,
        "tool_calls": metrics.tool_calls,
        "last_tool": metrics.last_tool,
        "active_effect": metrics.active_effect,
        "context_input_bound": metrics.context_input_bound,
        "compactions": turn.compaction_count(),
        "stop_reason": stop_reason,
        "cleanup_complete": cleanup_complete,
        "usage": {
            "known_generated_tokens": usage.known_generated_tokens(),
            "unknown_reserved_tokens": usage.unknown_reserved_tokens(),
            "unknown_requests": usage.unknown_requests(),
        },
        "timing": timing,
        "ledger": ledger,
    });
    let Ok(bytes) = serde_json::to_vec(&payload) else {
        return;
    };
    let Some(parent) = path.parent() else {
        return;
    };
    let tmp = parent.join(".live-progress.json.tmp");
    if let Ok(mut file) = OpenOptions::new()
        .create(true)
        .truncate(true)
        .write(true)
        .mode(0o600)
        .open(&tmp)
        && file.write_all(&bytes).is_ok()
    {
        let _ = fs::rename(&tmp, path);
    }
}

#[allow(clippy::too_many_arguments)]
async fn drive<E: Effects>(
    session: Session,
    input: String,
    summary_override: Option<String>,
    wall_cap_seconds: Option<u64>,
    effects: Arc<Mutex<E>>,
    events: &mpsc::Sender<Event>,
    cancel: CancellationToken,
    start: Instant,
    live_progress: Option<PathBuf>,
) -> Result<Completed> {
    let mut turn = tokio::task::spawn_blocking(move || {
        session.begin_with_wall_cap(input, summary_override, wall_cap_seconds, SequentialIds, 0)
    })
    .await??;
    let mut metrics = LiveMetrics::default();
    write_live_progress(live_progress.as_deref(), &turn, start, &metrics, "running");
    emit(
        events,
        Event::Started {
            turn: turn.id().to_string(),
        },
        &cancel,
    );
    let mut storage_error = None;
    let mut cancelled = false;
    loop {
        if cancel.is_cancelled() && !cancelled {
            let (next, error) = advance(turn, start, Input::Cancel).await?;
            turn = next;
            storage_error = storage_error.or(error);
            cancelled = true;
        }
        let Some(effect) = turn.pending().cloned() else {
            break;
        };
        let (next, error) = advance(
            turn,
            start,
            Input::Dispatched {
                effect_id: effect.id,
            },
        )
        .await?;
        turn = next;
        storage_error = storage_error.or(error);
        if turn.pending().is_none_or(|e| e.id != effect.id) {
            continue;
        }
        match &effect.kind {
            EffectKind::Model(req) => {
                metrics.model_calls += 1;
                metrics.context_input_bound = Some(req.context_input_bound);
                metrics.active_effect = Some(match req.purpose {
                    playtime_core::RequestPurpose::Compaction => {
                        metrics.compaction_calls += 1;
                        "compacting".to_owned()
                    }
                    playtime_core::RequestPurpose::Handoff => {
                        metrics.handoff_calls += 1;
                        "handoff".to_owned()
                    }
                    playtime_core::RequestPurpose::Work => {
                        metrics.model_work_calls += 1;
                        "model".to_owned()
                    }
                });
                write_live_progress(live_progress.as_deref(), &turn, start, &metrics, "running");
            }
            EffectKind::Tool(req) => {
                metrics.tool_calls += 1;
                if req.name == "wait_events" {
                    metrics.wait_events_calls += 1;
                } else {
                    metrics.exec_tool_calls += 1;
                }
                metrics.last_tool = Some(req.name.clone());
                metrics.active_effect = Some(format!("tool:{}", req.name));
                write_live_progress(live_progress.as_deref(), &turn, start, &metrics, "running");
            }
            EffectKind::Cleanup => {
                metrics.active_effect = Some("cleanup".to_owned());
                write_live_progress(live_progress.as_deref(), &turn, start, &metrics, "cleanup");
            }
            _ => {}
        }
        emit(
            events,
            Event::Effect {
                effect: effect.clone(),
            },
            &cancel,
        );
        let deadline = start + Duration::from_millis(effect.deadline_ms);
        let cleanup = matches!(effect.kind, EffectKind::Cleanup);
        let effect_cancel = if cleanup {
            CancellationToken::new()
        } else {
            cancel.child_token()
        };
        let task_cancel = effect_cancel.clone();
        let _cancel_effect = effect_cancel.clone().drop_guard();
        let (tx, mut rx) = mpsc::channel(64);
        let task_effect = effect.clone();
        let task_effects = effects.clone();
        let effect_started = Instant::now();
        let task = tokio::spawn(async move {
            task_effects
                .lock()
                .await
                .execute(&task_effect, deadline, task_cancel, tx)
                .await
        });
        // The adapter task services cancellation/deadlines while record fsync
        // runs on a blocking worker. No later effect can pass that commit.
        while let Some(chunk) = rx.recv().await {
            let (next, error) = advance(
                turn,
                start,
                Input::Chunk {
                    effect_id: effect.id,
                    chunk: chunk.clone(),
                },
            )
            .await?;
            turn = next;
            storage_error = storage_error.or(error);
            emit(events, Event::Chunk { chunk }, &cancel);
            if turn.pending().is_none_or(|e| e.id != effect.id) {
                effect_cancel.cancel();
                break;
            }
        }
        drop(rx);
        let outcome = task
            .await
            .map_err(|e| format!("effect worker failed: {e}"))?;
        let effect_elapsed_ms =
            u64::try_from(effect_started.elapsed().as_millis()).unwrap_or(u64::MAX);
        metrics.record_effect_elapsed(&effect.kind, effect_elapsed_ms);
        if cancel.is_cancelled() && !cancelled && !cleanup {
            let (next, error) = advance(turn, start, Input::Cancel).await?;
            turn = next;
            storage_error = storage_error.or(error);
            cancelled = true;
        }
        // Cancellation or a chunk budget can replace this effect with cleanup.
        // Its late reply cannot complete the replacement or settle an unknown
        // request through the ordinary completion path.
        if turn.pending().is_none_or(|e| e.id != effect.id) {
            continue;
        }
        let tool_reply = match &outcome {
            Outcome::Tool(value) => Some(value.clone()),
            Outcome::ToolWithImages { result, .. } => Some(result.clone()),
            _ => None,
        };
        let (next, error) = advance(
            turn,
            start,
            Input::Complete {
                effect_id: effect.id,
                outcome,
            },
        )
        .await?;
        turn = next;
        storage_error = storage_error.or(error);
        metrics.active_effect = None;
        write_live_progress(live_progress.as_deref(), &turn, start, &metrics, "running");
        if storage_error.is_none()
            && let Some(value) = tool_reply
        {
            emit(events, Event::ToolResult { value }, &cancel);
        }
    }
    metrics.active_effect = None;
    write_live_progress(live_progress.as_deref(), &turn, start, &metrics, "stopped");
    let result = turn
        .result()
        .ok_or("controller stopped without a result")?
        .clone();
    emit(
        events,
        Event::Stopped {
            result: Box::new(result.clone()),
        },
        &cancel,
    );
    if let Some(error) = storage_error {
        return Err(format!("session write failed; turn remains fenced: {error}").into());
    }
    let long_work = turn.long_work_state().cloned();
    let timing = metrics.snapshot(now(start), result.usage.known_generated_tokens);
    let session = if result.reason == playtime_core::StopReason::AgentFinished
        && result.cleanup == playtime_protocol::events::CleanupOutcome::Complete
    {
        Some(tokio::task::spawn_blocking(move || turn.finish()).await??)
    } else {
        None
    };
    Ok(Completed {
        session,
        long_work,
        result,
        timing,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn timing_snapshot_sums_exactly_to_wall_and_computes_rate() {
        let mut metrics = LiveMetrics {
            model_work_calls: 3,
            compaction_calls: 1,
            exec_tool_calls: 4,
            wait_events_calls: 1,
            model_work_ms: 4_000,
            model_compaction_ms: 1_000,
            tool_ms: 600,
            wait_events_ms: 2_000,
            cleanup_ms: 150,
            ..Default::default()
        };
        let snap = metrics.snapshot(8_000, 500);
        assert_eq!(snap.wall_ms, 8_000);
        assert_eq!(snap.harness_ms, 250);
        assert_eq!(
            snap.model_work_ms
                + snap.model_compaction_ms
                + snap.model_handoff_ms
                + snap.tool_ms
                + snap.wait_events_ms
                + snap.cleanup_ms
                + snap.harness_ms,
            snap.wall_ms
        );
        assert_eq!(snap.effective_tok_per_s, Some(100.0));

        // If sub-ms clock skew makes accounted slightly exceed elapsed_ms, wall_ms clamps up.
        metrics.model_handoff_ms = 500;
        let clamped = metrics.snapshot(8_100, 550);
        assert_eq!(clamped.wall_ms, 8_250);
        assert_eq!(clamped.harness_ms, 0);
        assert_eq!(clamped.effective_tok_per_s, Some(100.0));
    }

    #[test]
    fn timing_merge_combines_initial_and_repair_turns() {
        let mut total = TurnTiming {
            wall_ms: 5_000,
            model_work_ms: 4_000,
            tool_ms: 800,
            harness_ms: 200,
            model_calls: 2,
            tool_calls: 3,
            effective_tok_per_s: Some(100.0),
            ..Default::default()
        };
        let repair = TurnTiming {
            wall_ms: 1_100,
            model_work_ms: 1_000,
            harness_ms: 100,
            model_calls: 1,
            effective_tok_per_s: Some(50.0),
            ..Default::default()
        };
        total.merge(&repair, 450);
        assert_eq!(total.wall_ms, 6_100);
        assert_eq!(total.model_work_ms, 5_000);
        assert_eq!(total.tool_ms, 800);
        assert_eq!(total.harness_ms, 300);
        assert_eq!(total.model_calls, 3);
        assert_eq!(total.tool_calls, 3);
        assert_eq!(total.effective_tok_per_s, Some(90.0));
    }
}
