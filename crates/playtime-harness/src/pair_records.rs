//! Read-only `pair-record-v1` extraction from saved `playtime-harness`
//! conversation sessions (`playtime-chat` and `playtime-task`).

use std::{collections::BTreeSet, fs, io, path::Path, time::UNIX_EPOCH};

use playtime_engine::{Record, chat::ConversationConfig};
use playtime_local::PrivateDirectory;
use playtime_protocol::pair_record::{PairBundle, PairExtractor, SourceConfig, format_utc_ms};
use serde_json::Value;
use sha2::{Digest, Sha256};

use crate::{CONFIG_BYTES, Head, invalid};

const MAX_INPUT_BYTES: u64 = 1024 * 1024;

struct EventBatch {
    start_seq: u64,
    turn_id: String,
    name: String,
}

fn parse_batch_name(name: &str) -> Option<EventBatch> {
    let middle = name.strip_prefix("events-")?.strip_suffix(".jsonl")?;
    let (turn_id, seq_str) = middle.rsplit_once('-')?;
    if turn_id.is_empty() || seq_str.len() != 20 || !seq_str.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let start_seq = seq_str.parse::<u64>().ok()?;
    Some(EventBatch {
        start_seq,
        turn_id: turn_id.to_owned(),
        name: name.to_owned(),
    })
}

fn file_mtime_unix_ms(path: &Path) -> Option<i128> {
    let modified = fs::symlink_metadata(path).ok()?.modified().ok()?;
    let duration = modified.duration_since(UNIX_EPOCH).ok()?;
    Some(duration.as_millis() as i128)
}

fn infer_agent(session_name: &str) -> &'static str {
    if session_name.starts_with("ptr-") {
        "playtime-readonly"
    } else if session_name.starts_with("ptc-") {
        "playtime-contract"
    } else if session_name.starts_with("ptw-") {
        "playtime-worker"
    } else {
        "playtime-chat"
    }
}

/// Extract `pair-record-v1` records from a saved `playtime-harness` session
/// directory without taking an exclusive write lock or modifying any files.
pub fn extract_session(path: impl AsRef<Path>) -> io::Result<PairBundle> {
    let path = path.as_ref();
    let directory = PrivateDirectory::open(path, false)?;
    let config: ConversationConfig =
        serde_json::from_slice(&directory.read("config.json", CONFIG_BYTES)?)?;
    let head: Head = serde_json::from_slice(&directory.read("head.json", 4096)?)?;
    if head.schema_version != 1 || head.configuration != config.fingerprint().map_err(invalid)? {
        return Err(invalid("invalid saved session metadata"));
    }

    let canonical = path.canonicalize().unwrap_or_else(|_| path.to_path_buf());
    let session_name = canonical
        .file_name()
        .and_then(|s| s.to_str())
        .filter(|s| !s.is_empty())
        .unwrap_or("playtime-session")
        .to_owned();

    let mut extractor = PairExtractor::new(SourceConfig {
        default_stem: session_name.clone(),
        session: session_name.clone(),
        log: canonical.display().to_string(),
        harness_version: Some(env!("CARGO_PKG_VERSION").into()),
        agent: Some(infer_agent(&session_name).into()),
        provider: Some("local".into()),
        model: Some(config.model.as_str().to_owned()),
    });
    extractor.set_window(config.execution.limits.context_tokens.get());
    if let Some(long_work) = &config.compaction.long_work {
        extractor.set_in_force(serde_json::to_value(long_work.in_force(0)).map_err(invalid)?);
    }

    let mut batches: Vec<EventBatch> = directory
        .names()?
        .into_iter()
        .filter_map(|name| parse_batch_name(&name))
        .collect();
    batches.sort_by(|a, b| {
        a.start_seq
            .cmp(&b.start_seq)
            .then_with(|| a.name.cmp(&b.name))
    });

    let session_base_ms = file_mtime_unix_ms(&canonical.join("config.json")).unwrap_or(0);
    let max_batch_bytes = config.execution.limits.log_bytes.get();
    let mut hasher = Sha256::new();
    let mut total_lines = 0u64;
    let mut parsed_lines = 0u64;
    let mut seen_turns = BTreeSet::new();
    let mut current_turn: Option<String> = None;
    let mut turn_start_unix_ms = session_base_ms;
    let mut last_unix_ms = session_base_ms;
    let mut turn_base_elapsed_ms = 0u64;
    let mut last_cumulative_elapsed_ms = 0u64;
    let mut expected_sequence: Option<u64> = None;

    for batch in &batches {
        if current_turn.as_deref() != Some(batch.turn_id.as_str()) {
            current_turn = Some(batch.turn_id.clone());
            turn_base_elapsed_ms = last_cumulative_elapsed_ms;
            let input_name = format!("input-{}.json", batch.turn_id);
            let mtime = file_mtime_unix_ms(&canonical.join(&input_name)).unwrap_or(last_unix_ms);
            turn_start_unix_ms = mtime.max(last_unix_ms);
            last_unix_ms = turn_start_unix_ms;

            if seen_turns.insert(batch.turn_id.clone())
                && let Ok(input_bytes) = directory.read(&input_name, MAX_INPUT_BYTES)
                && let Ok(input_val) = serde_json::from_slice::<Value>(&input_bytes)
                && let Some(text) = input_val["raw_user_input"]
                    .as_str()
                    .or_else(|| input_val["input"].as_str())
                    .filter(|s| !s.is_empty())
            {
                let turn_at = format_utc_ms(turn_start_unix_ms);
                extractor.observe_user_turn(&turn_at, turn_base_elapsed_ms, text);
            }
        }

        let bytes = directory.read(&batch.name, max_batch_bytes)?;
        hasher.update(&bytes);
        if bytes.is_empty() || !bytes.ends_with(b"\n") {
            return Err(invalid(format!("incomplete event batch {}", batch.name)));
        }

        let mut line_index = batch.start_seq;
        for raw_line in bytes.split_inclusive(|b| *b == b'\n') {
            total_lines += 1;
            let record: Record = serde_json::from_slice(raw_line)?;
            if record.sequence != line_index {
                return Err(invalid("conversation record sequence mismatch"));
            }
            if let Some(expected) = expected_sequence
                && record.sequence != expected
            {
                return Err(invalid("conversation event sequence gap"));
            }
            parsed_lines += 1;
            expected_sequence = Some(
                record
                    .sequence
                    .checked_add(1)
                    .ok_or_else(|| invalid("conversation sequence overflow"))?,
            );
            line_index = expected_sequence.unwrap();

            let cumulative_elapsed = turn_base_elapsed_ms.saturating_add(record.elapsed_ms);
            last_cumulative_elapsed_ms = last_cumulative_elapsed_ms.max(cumulative_elapsed);
            let unix_ms = (turn_start_unix_ms + i128::from(record.elapsed_ms)).max(last_unix_ms);
            last_unix_ms = unix_ms;
            let at = format_utc_ms(unix_ms);

            let tool_seq = if record.kind == "tool_request" {
                Some(record.sequence)
            } else {
                record.data["request_sequence"].as_u64()
            };
            extractor.observe_record(
                record.sequence,
                &at,
                cumulative_elapsed,
                record.session_id.as_ref().map(|s| s.as_str()),
                &record.kind,
                &record.data,
                None,
                None,
                tool_seq,
            );
        }
    }

    let digest: String = hasher
        .finalize()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect();
    Ok(extractor.finish(digest, total_lines, parsed_lines, 0))
}

#[cfg(test)]
mod tests {
    use super::*;
    use playtime_core::{
        CommonLimits, RequestId, RequestPurpose, RunMode, SessionId, Sha256Digest, WorkshopLimits,
    };
    use playtime_engine::{
        EffectKind, IdSource, Input, ModelResponse, Outcome, ToolPolicy,
        chat::ConversationConfig,
        compaction::CompactionSettings,
        execution::{ExecutionConfig, ToolProfile},
    };
    use serde_json::json;
    use std::num::{NonZeroU32, NonZeroU64};

    struct FixedIds;
    impl IdSource for FixedIds {
        fn session(&mut self, n: u32) -> SessionId {
            SessionId::new(format!("s{n}")).unwrap()
        }
        fn request(&mut self, n: u64) -> RequestId {
            RequestId::new(format!("r{n}")).unwrap()
        }
    }

    fn test_config() -> ConversationConfig {
        let limits = CommonLimits {
            wall_seconds: NonZeroU64::new(600).unwrap(),
            generated_tokens: NonZeroU64::new(32_768).unwrap(),
            tokens_per_call: NonZeroU64::new(2_048).unwrap(),
            context_tokens: NonZeroU64::new(32_768).unwrap(),
            model_seconds: NonZeroU64::new(60).unwrap(),
            command_seconds: NonZeroU64::new(30).unwrap(),
            output_bytes: NonZeroU64::new(8_192).unwrap(),
            log_bytes: NonZeroU64::new(16 * 1024 * 1024).unwrap(),
        };
        let workshop = WorkshopLimits {
            cpu_cores: 1.0,
            memory_bytes: NonZeroU64::new(4 * 1024 * 1024).unwrap(),
            workspace_bytes: NonZeroU64::new(1024 * 1024).unwrap(),
            tmp_bytes: NonZeroU64::new(1024 * 1024).unwrap(),
            pids: NonZeroU32::new(8).unwrap(),
        };
        ConversationConfig {
            schema_version: 2,
            mode: RunMode::Simulation,
            model: Sha256Digest::new("1".repeat(64)).unwrap(),
            workspace: Sha256Digest::new("2".repeat(64)).unwrap(),
            instructions: "Work carefully.".into(),
            inventory: "Tools: exec, read_file, write_file.".into(),
            execution: ExecutionConfig {
                tool_profile: ToolProfile::Workshop,
                tool_policy: ToolPolicy::default(),
                sampling_seed: 7,
                limits,
                workshop: Some(workshop),
                scratchpad: false,
            },
            compaction: CompactionSettings {
                schema_version: 1,
                trigger_percent: 35,
                recent_exchanges: 1,
                summary_tokens: NonZeroU64::new(1_024).unwrap(),
                instructions: "Summarize earlier work cleanly.".into(),
                allow_finish_run: false,
                ..Default::default()
            },
        }
    }

    #[test]
    fn extracts_compaction_pair_record_from_saved_chat_session() {
        let dir = std::env::temp_dir().join(format!(
            "playtime-harness-pair-records-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let session_dir = dir.join("ptr-compaction-test");
        let config = test_config();
        let session = crate::Session::create(&session_dir, config).unwrap();
        let mut turn = session
            .begin("Inspect alpha.txt and summarize.".into(), FixedIds, 0)
            .unwrap();

        let mut now = 100u64;
        let mut work_step = 0u32;
        while let Some(effect) = turn.pending().cloned() {
            now += 100;
            turn.advance(
                now,
                Input::Dispatched {
                    effect_id: effect.id,
                },
            )
            .unwrap();
            now += 100;
            let outcome = match effect.kind {
                EffectKind::StartWorkspace => Outcome::WorkspaceStarted,
                EffectKind::Model(req) if req.purpose == RequestPurpose::Compaction => {
                    Outcome::ModelCompleted {
                        response: ModelResponse {
                            message: json!({
                                "role": "assistant",
                                "content": "Wrote notes.txt and verified alpha.txt via exec."
                            }),
                            done: true,
                            generated_tokens: Some(42),
                            prompt_tokens: Some(12_000),
                        },
                        finish_reason: "stop".into(),
                    }
                }
                EffectKind::Model(_) => {
                    work_step += 1;
                    match work_step {
                        1 => Outcome::ModelCompleted {
                            response: ModelResponse {
                                message: json!({
                                    "role": "assistant",
                                    "content": "",
                                    "tool_calls": [{
                                        "id": "call-1",
                                        "function": {
                                            "name": "write_file",
                                            "arguments": {
                                                "path": "notes.txt",
                                                "content": "checked line\n".repeat(120)
                                            }
                                        }
                                    }]
                                }),
                                done: true,
                                generated_tokens: Some(30),
                                prompt_tokens: Some(1_000),
                            },
                            finish_reason: "stop".into(),
                        },
                        2 => Outcome::ModelCompleted {
                            response: ModelResponse {
                                message: json!({
                                    "role": "assistant",
                                    "content": "",
                                    "tool_calls": [{
                                        "id": "call-2",
                                        "function": {
                                            "name": "exec",
                                            "arguments": {"command": "cat alpha.txt"}
                                        }
                                    }]
                                }),
                                done: true,
                                generated_tokens: Some(30),
                                prompt_tokens: Some(18_000),
                            },
                            finish_reason: "stop".into(),
                        },
                        _ => Outcome::ModelCompleted {
                            response: ModelResponse {
                                message: json!({
                                    "role": "assistant",
                                    "content": "All done summarizing alpha.txt."
                                }),
                                done: true,
                                generated_tokens: Some(25),
                                prompt_tokens: Some(5_000),
                            },
                            finish_reason: "stop".into(),
                        },
                    }
                }
                EffectKind::Tool(tool) => {
                    let result = if tool.name == "write_file" {
                        json!({"bytes_written": 8})
                    } else {
                        json!({"exit_code": 0, "stdout": "alpha\n".repeat(400), "stderr": ""})
                    };
                    Outcome::Tool(result)
                }
                EffectKind::Cleanup => Outcome::Cleaned(vec![]),
                _ => unreachable!("unexpected chat effect"),
            };
            turn.advance(
                now,
                Input::Complete {
                    effect_id: effect.id,
                    outcome,
                },
            )
            .unwrap();
        }
        let _session = turn.finish().unwrap();

        let bundle = extract_session(&session_dir).unwrap();
        assert_eq!(bundle.records.len(), 1);
        let rec = &bundle.records[0];
        assert_eq!(rec.kind, "compaction");
        assert_eq!(rec.index, 1);
        assert_eq!(rec.source.agent.as_deref(), Some("playtime-readonly"));
        assert_eq!(
            rec.after.text.as_deref(),
            Some("Wrote notes.txt and verified alpha.txt via exec.")
        );
        assert_eq!(rec.context.before_tokens, Some(18_000));
        assert_eq!(rec.context.after_tokens, Some(5_000));
        assert_eq!(rec.context.window, Some(32_768));
        assert_eq!(rec.context.summary_request.input_tokens, Some(12_000));
        assert_eq!(rec.context.summary_request.output_tokens, Some(42));
        assert_eq!(rec.facts.files_changed, vec!["notes.txt"]);
        assert_eq!(rec.facts.commands.count, 1);
        assert_eq!(rec.facts.commands.failed_count, 0);
        assert_eq!(rec.kept.messages.len(), 1);
        assert_eq!(bundle.messages.len(), 1);
        assert_eq!(bundle.messages[0].text, "Inspect alpha.txt and summarize.");

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn extracts_in_force_and_summary_check_from_long_work_session() {
        use playtime_protocol::long_work::{Ledger, LedgerItem, LedgerStatus, LongWorkContext};

        let dir = std::env::temp_dir().join(format!(
            "playtime-harness-long-work-{}-{}",
            std::process::id(),
            playtime_local::Token::generate().unwrap().expose()
        ));
        let session_dir = dir.join("ptw-longwork");

        let mut cfg = test_config();
        cfg.compaction.long_work = Some(LongWorkContext {
            mission: "Ship SMB audit cleanly.".into(),
            rules: "SR1: Keep data out of Git.".into(),
            ledger: Ledger {
                schema_version: 1,
                items: vec![
                    LedgerItem {
                        id: "L1".into(),
                        title: "Write notes".into(),
                        status: LedgerStatus::Open,
                        owner: Some("worker".into()),
                        evidence: Vec::new(),
                        notes: None,
                    },
                    LedgerItem {
                        id: "L2".into(),
                        title: "Final check".into(),
                        status: LedgerStatus::Open,
                        owner: Some("worker".into()),
                        evidence: Vec::new(),
                        notes: None,
                    },
                ],
            },
        });
        cfg.compaction.structured_summary = true;

        let session = crate::Session::create(&session_dir, cfg).unwrap();
        let mut turn = session
            .begin("Inspect alpha.txt and update ledger.".into(), FixedIds, 0)
            .unwrap();

        let mut now = 0u64;
        let mut work_calls = 0usize;
        while let Some(effect) = turn.pending().cloned() {
            turn.advance(
                now,
                Input::Dispatched {
                    effect_id: effect.id,
                },
            )
            .unwrap();
            now += 100;
            let outcome = match &effect.kind {
                EffectKind::StartWorkspace => Outcome::WorkspaceStarted,
                EffectKind::Model(req) if req.purpose == RequestPurpose::Compaction => {
                    Outcome::ModelCompleted {
                        response: ModelResponse {
                            message: json!({
                                "role": "assistant",
                                "content": "## Rules in force\n- SR1\n## Open items\n- L2: Final check\n## Items done\n- L1 (`file:notes.txt`)\n## Work in progress\n- none\n## Settled results\n- notes written\n## Open questions\n- none\n## Free notes\n- none"
                            }),
                            done: true,
                            generated_tokens: Some(64),
                            prompt_tokens: Some(9_000),
                        },
                        finish_reason: "stop".into(),
                    }
                }
                EffectKind::Model(_) => {
                    work_calls += 1;
                    let (msg, prompt_tokens) = match work_calls {
                        1 => (
                            json!({
                                "role": "assistant",
                                "content": "Writing notes.",
                                "tool_calls": [{
                                    "function": {
                                        "name": "write_file",
                                        "arguments": {"path": "/work/notes.txt", "content": "done\n"}
                                    }
                                }]
                            }),
                            Some(3_000),
                        ),
                        2 => (
                            json!({
                                "role": "assistant",
                                "content": "Closing L1.",
                                "tool_calls": [{
                                    "function": {
                                        "name": "update_ledger",
                                        "arguments": {
                                            "id": "L1",
                                            "status": "done",
                                            "evidence": ["file:notes.txt"]
                                        }
                                    }
                                }]
                            }),
                            Some(4_000),
                        ),
                        3 => (
                            json!({
                                "role": "assistant",
                                "content": "Running inspection.",
                                "tool_calls": [{
                                    "function": {
                                        "name": "exec",
                                        "arguments": {"command": "cat /work/alpha.txt"}
                                    }
                                }]
                            }),
                            Some(18_000),
                        ),
                        _ => (
                            json!({
                                "role": "assistant",
                                "content": "All checks complete."
                            }),
                            Some(5_000),
                        ),
                    };
                    Outcome::ModelCompleted {
                        response: ModelResponse {
                            message: msg,
                            done: true,
                            generated_tokens: Some(30),
                            prompt_tokens,
                        },
                        finish_reason: "stop".into(),
                    }
                }
                EffectKind::Tool(tool) => {
                    let result = if tool.name == "write_file" {
                        json!({"path": "/work/notes.txt", "bytes": 5})
                    } else {
                        json!({"exit_code": 0, "stdout": "alpha\n".repeat(400), "stderr": ""})
                    };
                    Outcome::Tool(result)
                }
                EffectKind::Cleanup => Outcome::Cleaned(vec![]),
                _ => unreachable!("unexpected chat effect"),
            };
            turn.advance(
                now,
                Input::Complete {
                    effect_id: effect.id,
                    outcome,
                },
            )
            .unwrap();
        }
        let session = turn.finish().unwrap();
        assert_eq!(session.long_work_state().unwrap().ledger_revision, 1);

        let bundle = extract_session(&session_dir).unwrap();
        assert_eq!(bundle.records.len(), 1);
        let in_force = bundle.records[0]
            .in_force
            .as_ref()
            .expect("in_force populated on pair record");
        assert!(in_force["mission_sha256"].as_str().is_some());
        assert!(in_force["rules_sha256"].as_str().is_some());
        assert!(in_force["ledger_sha256"].as_str().is_some());
        assert_eq!(in_force["ledger_revision"], 1);
        assert_eq!(in_force["done_ids"], json!(["L1"]));
        assert_eq!(in_force["open_ids"], json!(["L2"]));
        assert_eq!(in_force["summary_check"]["ok"], true);

        let _ = fs::remove_dir_all(&dir);
    }
}
