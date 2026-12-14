use crate::Result;
use playtime_engine::{Effect, EffectKind, Input, Outcome, RunResult, simulation::SequentialIds};
use playtime_harness::{Session, Turn};
use serde::Serialize;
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
pub struct Completed {
    pub session: Option<Session>,
    pub long_work: Option<playtime_protocol::long_work::LongWorkState>,
    pub result: RunResult,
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
    let start = Instant::now();
    let owned = cancel.child_token();
    let _on_drop = owned.clone().drop_guard();
    let result = drive(
        session,
        input,
        summary_override,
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
    let cleanup = effects
        .lock()
        .await
        .cleanup(Instant::now() + Duration::from_secs(20))
        .await;
    if !cleanup.is_empty() {
        return Err(format!("owned cleanup unresolved: {}", cleanup.join("; ")).into());
    }
    result
}
#[derive(Default)]
struct LiveMetrics {
    model_calls: u64,
    tool_calls: u64,
    last_tool: Option<String>,
    active_effect: Option<String>,
    context_input_bound: Option<u64>,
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
    let payload = json!({
        "schema_version": 1,
        "turn_id": turn.id().to_string(),
        "phase": phase,
        "updated_unix_ms": updated_unix_ms,
        "elapsed_ms": now(start),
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
    effects: Arc<Mutex<E>>,
    events: &mpsc::Sender<Event>,
    cancel: CancellationToken,
    start: Instant,
    live_progress: Option<PathBuf>,
) -> Result<Completed> {
    let mut turn = tokio::task::spawn_blocking(move || {
        session.begin_with_summary_override(input, summary_override, SequentialIds, 0)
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
                    playtime_core::RequestPurpose::Compaction => "compacting".to_owned(),
                    playtime_core::RequestPurpose::Handoff => "handoff".to_owned(),
                    playtime_core::RequestPurpose::Work => "model".to_owned(),
                });
                write_live_progress(live_progress.as_deref(), &turn, start, &metrics, "running");
            }
            EffectKind::Tool(req) => {
                metrics.tool_calls += 1;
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
        let tool_reply = if let Outcome::Tool(value) = &outcome {
            Some(value.clone())
        } else {
            None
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
    })
}
