use std::{
    fs,
    os::unix::fs::{MetadataExt, PermissionsExt, symlink},
    path::PathBuf,
};

use playtime_core::{RequestPurpose, RunId, RunMode, Sha256Digest, StopReason};
use playtime_engine::{
    chat::ConversationConfig,
    compaction::CompactionSettings,
    simulation::{Scenario, SequentialIds},
    *,
};
use playtime_harness::{Session, Turn};
use playtime_local::Token;
use serde_json::json;

struct Root(PathBuf);
impl Root {
    fn new() -> Self {
        Self(std::env::temp_dir().join(format!(
            "playtime-chat-{}",
            Token::generate().unwrap().expose()
        )))
    }
}
impl Drop for Root {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn config() -> ConversationConfig {
    let fixture: Scenario = serde_json::from_str(include_str!(
        "../../playtime-engine/tests/fixtures/two-session.json"
    ))
    .unwrap();
    let mut parameters = fixture.parameters.common();
    parameters.limits.context_tokens = 16384.try_into().unwrap();
    parameters.limits.tokens_per_call = 512.try_into().unwrap();
    parameters.limits.generated_tokens = 10000.try_into().unwrap();
    parameters.limits.output_bytes = 2048.try_into().unwrap();
    ConversationConfig {
        schema_version: 1,
        mode: RunMode::Simulation,
        execution: playtime_engine::execution::ExecutionConfig::workshop(
            parameters,
            ToolPolicy::Simulation,
        ),
        model: Sha256Digest::new("1".repeat(64)).unwrap(),
        workspace: Sha256Digest::new("2".repeat(64)).unwrap(),
        instructions: "Answer when finished.".into(),
        inventory: "Owned workshop.".into(),
        compaction: CompactionSettings {
            allow_finish_run: false,
            summary_tokens: 256.try_into().unwrap(),
            ..Default::default()
        },
    }
}

fn complete(turn: &mut Turn<SequentialIds>, now: &mut u64, outcome: Outcome) {
    let effect_id = turn.pending().unwrap().id;
    turn.advance(*now, Input::Dispatched { effect_id }).unwrap();
    assert_eq!(turn.pending().unwrap().id, effect_id);
    *now += 1;
    turn.advance(*now, Input::Complete { effect_id, outcome })
        .unwrap();
}
fn answer(turn: &mut Turn<SequentialIds>, now: &mut u64, text: &str) {
    complete(
        turn,
        now,
        Outcome::ModelCompleted {
            response: ModelResponse {
                message: json!({"role":"assistant", "content":text}),
                done: true,
                generated_tokens: Some(10),
                prompt_tokens: None,
            },
            finish_reason: "stop".into(),
        },
    );
    assert!(matches!(turn.pending().unwrap().kind, EffectKind::Cleanup));
    complete(turn, now, Outcome::Cleaned(vec![]));
}
fn read_records(root: &Root) -> Vec<Record> {
    let mut records = Vec::new();
    for entry in fs::read_dir(&root.0).unwrap() {
        let path = entry.unwrap().path();
        if path.extension().is_some_and(|e| e == "jsonl") {
            for line in fs::read_to_string(path).unwrap().lines() {
                records.push(serde_json::from_str::<Record>(line).unwrap());
            }
        }
    }
    records.sort_by_key(|r| r.sequence);
    records
}

fn truncated_first_compaction() -> (Root, ConversationConfig, RunId) {
    let root = Root::new();
    let mut config = config();
    config.compaction.recent_exchanges = 0;
    config.compaction.trigger_percent = 60;
    let mut turn = Session::create(&root.0, config.clone())
        .unwrap()
        .begin("Investigate the parser.".into(), SequentialIds, 0)
        .unwrap();
    let mut now = 0;
    complete(&mut turn, &mut now, Outcome::WorkspaceStarted);
    answer(&mut turn, &mut now, &"checked details ".repeat(600));
    let session = turn.finish().unwrap();
    let mut turn = session
        .begin("Now fix it.".into(), SequentialIds, 0)
        .unwrap();
    now = 0;
    complete(&mut turn, &mut now, Outcome::WorkspaceStarted);
    for _ in 0..2 {
        let EffectKind::Model(request) = &turn.pending().unwrap().kind else {
            panic!("expected summary")
        };
        assert_eq!(request.purpose, RequestPurpose::Compaction);
        complete(
            &mut turn,
            &mut now,
            Outcome::ModelCompleted {
                response: ModelResponse {
                    message: json!({"role":"assistant","content":"unfinished summary"}),
                    done: true,
                    generated_tokens: Some(config.compaction.summary_tokens.get()),
                    prompt_tokens: Some(10_000),
                },
                finish_reason: "length".into(),
            },
        );
    }
    complete(&mut turn, &mut now, Outcome::Cleaned(vec![]));
    assert_eq!(turn.result().unwrap().reason, StopReason::CompactionFailed);
    let failed = turn.id().clone();
    drop(turn);
    (root, config, failed)
}

#[test]
fn truncated_first_compaction_forks_intact_history_and_can_finish_with_more_headroom() {
    let (source, config, failed) = truncated_first_compaction();
    let source_head = fs::read(source.0.join("head.json")).unwrap();
    let destination = Root::new();
    let mut updated = config.clone();
    updated.compaction.summary_tokens = 512.try_into().unwrap();
    let recovered =
        Session::recover_compaction(&source.0, &destination.0, updated.clone()).unwrap();
    assert_eq!(recovered.pending_input, "Now fix it.");
    assert_eq!(fs::read(source.0.join("head.json")).unwrap(), source_head);
    assert!(Session::open(&source.0, &config).is_err());
    let old = recovered.session.checkpoint().unwrap().clone();
    assert!(
        !serde_json::to_string(&old)
            .unwrap()
            .contains("unfinished summary")
    );
    assert!(
        serde_json::to_string(&old)
            .unwrap()
            .contains("checked details")
    );
    assert!(destination.0.join("recovery.json").exists());
    let mut turn = recovered
        .session
        .begin(recovered.pending_input, SequentialIds, 0)
        .unwrap();
    assert_ne!(turn.id(), &failed);
    let mut now = 0;
    complete(&mut turn, &mut now, Outcome::WorkspaceStarted);
    let EffectKind::Model(request) = &turn.pending().unwrap().kind else {
        panic!()
    };
    assert_eq!(request.purpose, RequestPurpose::Compaction);
    assert_eq!(request.maximum_tokens, 512);
    complete(
        &mut turn,
        &mut now,
        Outcome::ModelCompleted {
            response: ModelResponse {
                message: json!({"role":"assistant","content":"The parser needs a delimiter check."}),
                done: true,
                generated_tokens: Some(20),
                prompt_tokens: Some(4000),
            },
            finish_reason: "stop".into(),
        },
    );
    let EffectKind::Model(request) = &turn.pending().unwrap().kind else {
        panic!()
    };
    assert_eq!(request.purpose, RequestPurpose::Work);
    assert_eq!(request.messages.last().unwrap()["content"], "Now fix it.");
    answer(&mut turn, &mut now, "Fixed and checked.");
    drop(turn.finish().unwrap());
    let reopened = Session::open(&destination.0, &updated).unwrap();
    assert_eq!(reopened.checkpoint().unwrap().history.compactions, 1);
}

#[test]
fn compaction_recovery_rejects_uncertainty_changed_identity_and_missing_or_unsafe_records() {
    for case in [
        "same_cap",
        "workspace",
        "unknown_usage",
        "cleanup",
        "missing_batch",
        "work_request",
        "tools",
        "request_tools",
        "duplicate_call_completion",
        "missing_result",
    ] {
        let (source, config, failed) = truncated_first_compaction();
        let destination = Root::new();
        let mut updated = config.clone();
        updated.compaction.summary_tokens = 512.try_into().unwrap();
        let result_path = source.0.join(format!("result-{failed}.json"));
        match case {
            "same_cap" => updated = config.clone(),
            "workspace" => updated.workspace = Sha256Digest::new("3".repeat(64)).unwrap(),
            "unknown_usage" | "cleanup" => {
                let mut result: serde_json::Value =
                    serde_json::from_slice(&fs::read(&result_path).unwrap()).unwrap();
                if case == "unknown_usage" {
                    result["usage"]["unknown_requests"] = json!(1);
                } else {
                    result["cleanup"] = json!({"status":"failed","errors":["still running"]});
                }
                fs::write(result_path, serde_json::to_vec(&result).unwrap()).unwrap();
            }
            "missing_result" => fs::remove_file(result_path).unwrap(),
            "duplicate_call_completion" => {
                // Rewrite call 2's model_completion to call 1 so call 1 has two
                // completions and call 2 has none; per-call checks must reject it.
                let mut patched = false;
                for entry in fs::read_dir(&source.0).unwrap() {
                    let path = entry.unwrap().path();
                    let name = path.file_name().unwrap().to_string_lossy();
                    if !name.starts_with(&format!("events-{failed}-")) {
                        continue;
                    }
                    let mut records: Vec<Record> = fs::read_to_string(&path)
                        .unwrap()
                        .lines()
                        .map(|line| serde_json::from_str(line).unwrap())
                        .collect();
                    for record in &mut records {
                        if record.kind == "model_completion" && record.data["call"] == 2 {
                            record.data["call"] = json!(1);
                            patched = true;
                        }
                    }
                    if patched {
                        fs::write(
                            &path,
                            records
                                .iter()
                                .map(|r| serde_json::to_string(r).unwrap() + "\n")
                                .collect::<String>(),
                        )
                        .unwrap();
                        break;
                    }
                }
                assert!(patched, "expected call 2 model_completion in failed turn");
            }
            _ => {
                let path = fs::read_dir(&source.0)
                    .unwrap()
                    .map(|e| e.unwrap().path())
                    .find(|p| {
                        p.file_name()
                            .unwrap()
                            .to_string_lossy()
                            .starts_with(&format!("events-{failed}-"))
                            && fs::read_to_string(p)
                                .unwrap()
                                .contains("\"kind\":\"model_request\"")
                    })
                    .unwrap();
                if case == "missing_batch" {
                    fs::remove_file(path).unwrap();
                } else {
                    let mut records: Vec<Record> = fs::read_to_string(&path)
                        .unwrap()
                        .lines()
                        .map(|line| serde_json::from_str(line).unwrap())
                        .collect();
                    let record = records
                        .iter_mut()
                        .find(|r| r.kind == "model_request")
                        .unwrap();
                    if case == "work_request" {
                        record.data["purpose"] = json!("work");
                    }
                    if case == "tools" {
                        record.kind = "tool_request".into();
                    }
                    if case == "request_tools" {
                        record.data["tools"] = json!([{"name":"exec"}]);
                    }
                    fs::write(
                        path,
                        records
                            .iter()
                            .map(|r| serde_json::to_string(r).unwrap() + "\n")
                            .collect::<String>(),
                    )
                    .unwrap();
                }
            }
        }
        assert!(
            Session::recover_compaction(&source.0, &destination.0, updated).is_err(),
            "{case}"
        );
        assert!(
            !destination.0.exists(),
            "{case} created destination before validating source"
        );
    }
}

#[test]
fn saved_turn_reopens_without_a_service_and_keeps_incremental_private_history() {
    let root = Root::new();
    let config = config();
    let session = Session::create(&root.0, config.clone()).unwrap();
    let mut turn = session
        .begin("Find the issue.".into(), SequentialIds, 0)
        .unwrap();
    assert!(root.0.join("head.json").exists());
    assert!(!read_records(&root).is_empty());
    let mut now = 0;
    complete(&mut turn, &mut now, Outcome::WorkspaceStarted);
    answer(
        &mut turn,
        &mut now,
        "The parser is missing a delimiter check.",
    );
    let first_id = turn.id().clone();
    let session = turn.finish().unwrap();
    let checkpoint = session.checkpoint().unwrap().clone();
    drop(session);

    let session = Session::open(&root.0, &config).unwrap();
    assert_eq!(session.checkpoint(), Some(&checkpoint));
    let mut turn = session
        .begin("Fix it.".into(), SequentialIds, 100_000)
        .unwrap();
    assert_ne!(*turn.id(), first_id);
    now = 100_000;
    complete(&mut turn, &mut now, Outcome::WorkspaceStarted);
    let EffectKind::Model(request) = &turn.pending().unwrap().kind else {
        panic!("expected inference")
    };
    assert!(
        request
            .messages
            .iter()
            .any(|m| m["content"] == "The parser is missing a delimiter check.")
    );
    assert_eq!(request.messages.last().unwrap()["content"], "Fix it.");
    answer(&mut turn, &mut now, "Fixed.");
    drop(turn.finish().unwrap());

    let records = read_records(&root);
    for (index, record) in records.iter().enumerate() {
        assert_eq!(record.sequence, index as u64 + 1);
    }
    assert_eq!(
        records
            .iter()
            .filter(|r| r.kind == "controller_finished")
            .count(),
        2
    );
    assert_eq!(fs::metadata(&root.0).unwrap().mode() & 0o777, 0o700);
    for entry in fs::read_dir(&root.0).unwrap() {
        assert_eq!(entry.unwrap().metadata().unwrap().mode() & 0o777, 0o600);
    }
}

#[test]
fn a_crash_fences_the_whole_unfinished_turn_without_replaying_it() {
    let root = Root::new();
    let config = config();
    let mut turn = Session::create(&root.0, config.clone())
        .unwrap()
        .begin("Edit a file.".into(), SequentialIds, 0)
        .unwrap();
    let mut now = 0;
    complete(&mut turn, &mut now, Outcome::WorkspaceStarted);
    complete(
        &mut turn,
        &mut now,
        Outcome::ModelCompleted {
            response: ModelResponse {
                message: json!({"role":"assistant", "tool_calls":[{"function":{"name":"write_file", "arguments":{"path":"a", "content":"changed"}}}]}),
                done: true,
                generated_tokens: Some(10),
                prompt_tokens: None,
            },
            finish_reason: "tool_calls".into(),
        },
    );
    assert!(
        matches!(&turn.pending().unwrap().kind, EffectKind::Tool(request) if request.name == "write_file")
    );
    let effect_id = turn.pending().unwrap().id;
    turn.advance(now, Input::Dispatched { effect_id }).unwrap();
    drop(turn);
    let error = Session::open(&root.0, &config).err().unwrap();
    assert!(error.to_string().contains("automatic recovery is disabled"));
    assert!(read_records(&root).iter().any(|r| r.kind == "tool_request"));
}

#[test]
fn a_failed_record_write_stops_work_but_still_exposes_cleanup() {
    let root = Root::new();
    let config = config();
    let mut turn = Session::create(&root.0, config.clone())
        .unwrap()
        .begin("Fix it.".into(), SequentialIds, 0)
        .unwrap();
    let next_sequence = read_records(&root).last().unwrap().sequence + 1;
    let blocked = root
        .0
        .join(format!("events-{}-{next_sequence:020}.jsonl", turn.id()));
    fs::write(&blocked, b"existing evidence").unwrap();
    let effect_id = turn.pending().unwrap().id;
    turn.advance(0, Input::Dispatched { effect_id }).unwrap();
    assert!(
        turn.advance(
            1,
            Input::Complete {
                effect_id,
                outcome: Outcome::WorkspaceStarted
            }
        )
        .is_err()
    );
    assert!(matches!(turn.pending().unwrap().kind, EffectKind::Cleanup));
    let mut now = 1;
    complete(&mut turn, &mut now, Outcome::Cleaned(vec![]));
    assert_eq!(
        turn.result().unwrap().reason,
        StopReason::InfrastructureFailure
    );
    assert!(turn.finish().is_err());
    assert_eq!(fs::read(&blocked).unwrap(), b"existing evidence");
    assert!(Session::open(&root.0, &config).is_err());
}

#[test]
fn cancellation_persists_unknown_usage_but_cannot_advance_the_saved_head() {
    let root = Root::new();
    let config = config();
    let mut turn = Session::create(&root.0, config.clone())
        .unwrap()
        .begin("Fix it.".into(), SequentialIds, 0)
        .unwrap();
    let mut now = 0;
    complete(&mut turn, &mut now, Outcome::WorkspaceStarted);
    let effect_id = turn.pending().unwrap().id;
    turn.advance(now, Input::Dispatched { effect_id }).unwrap();
    turn.advance(now, Input::Cancel).unwrap();
    complete(&mut turn, &mut now, Outcome::Cleaned(vec![]));
    let result: RunResult = serde_json::from_slice(
        &fs::read(root.0.join(format!("result-{}.json", turn.id()))).unwrap(),
    )
    .unwrap();
    assert_eq!(result.usage.unknown_requests, 1);
    assert_eq!(result.usage.unknown_reserved_tokens, 512);
    assert!(turn.finish().is_err());
    assert!(Session::open(&root.0, &config).is_err());
}

#[test]
fn resume_refuses_changed_configuration_and_unsafe_private_files() {
    let root = Root::new();
    let config = config();
    drop(Session::create(&root.0, config.clone()).unwrap());
    let mut changed = config.clone();
    changed.workspace = Sha256Digest::new("3".repeat(64)).unwrap();
    assert!(Session::open(&root.0, &changed).is_err());
    let path = root.0.join("head.json");
    fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).unwrap();
    assert!(Session::open(&root.0, &config).is_err());
    fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
    fs::rename(&path, root.0.join("real-head.json")).unwrap();
    symlink("real-head.json", path).unwrap();
    assert!(Session::open(&root.0, &config).is_err());
}

#[test]
fn a_large_checkpoint_is_immutable_and_does_not_hit_the_small_head_replace_limit() {
    let root = Root::new();
    let mut config = config();
    config.execution.limits.context_tokens = 2_000_000.try_into().unwrap();
    config.execution.limits.log_bytes = 16_000_000.try_into().unwrap();
    let mut turn = Session::create(&root.0, config.clone())
        .unwrap()
        .begin("Investigate.".into(), SequentialIds, 0)
        .unwrap();
    let mut now = 0;
    complete(&mut turn, &mut now, Outcome::WorkspaceStarted);
    answer(&mut turn, &mut now, &"x".repeat(1_100_000));
    let checkpoint_path = root.0.join(format!("checkpoint-{}.json", turn.id()));
    drop(turn.finish().unwrap());
    assert!(fs::metadata(checkpoint_path).unwrap().len() > 1024 * 1024);
    let session = Session::open(&root.0, &config).unwrap();
    let mut turn = session
        .begin("Continue.".into(), SequentialIds, 100_000)
        .unwrap();
    now = 100_000;
    complete(&mut turn, &mut now, Outcome::WorkspaceStarted);
    answer(&mut turn, &mut now, "Done.");
    drop(turn.finish().unwrap());
    assert!(Session::open(&root.0, &config).is_ok());
}

fn interrupted_tool(previous: bool, disposition: &str) -> (Root, ConversationConfig, RunId) {
    let root = Root::new();
    let config = config();
    let mut session = Session::create(&root.0, config.clone()).unwrap();
    let mut now = 0;
    if previous {
        let mut turn = session
            .begin("Remember bluejay.".into(), SequentialIds, now)
            .unwrap();
        complete(&mut turn, &mut now, Outcome::WorkspaceStarted);
        answer(&mut turn, &mut now, "The previous answer is bluejay.");
        session = turn.finish().unwrap();
    }
    let mut turn = session
        .begin("Update the file.".into(), SequentialIds, 0)
        .unwrap();
    now = 0;
    complete(&mut turn, &mut now, Outcome::WorkspaceStarted);
    complete(
        &mut turn,
        &mut now,
        Outcome::ModelCompleted {
            response: ModelResponse {
                message: json!({"role":"assistant","content":"unfinished work", "tool_calls":[{"function":{"name":"write_file","arguments":{"path":"a","content":"new contents"}}}]}),
                done: true,
                generated_tokens: Some(20),
                prompt_tokens: None,
            },
            finish_reason: "tool_calls".into(),
        },
    );
    match disposition {
        "observed" => complete(&mut turn, &mut now, Outcome::Tool(json!({"ok": true}))),
        "unknown" | "cleanup_failed" => {
            let effect_id = turn.pending().unwrap().id;
            turn.advance(now, Input::Dispatched { effect_id }).unwrap();
        }
        "not_dispatched" => (),
        _ => panic!(),
    }
    turn.advance(now, Input::Cancel).unwrap();
    complete(
        &mut turn,
        &mut now,
        Outcome::Cleaned(if disposition == "cleanup_failed" {
            vec!["still running".into()]
        } else {
            vec![]
        }),
    );
    let id = turn.id().clone();
    assert_eq!(turn.result().unwrap().reason, StopReason::Interrupted);
    drop(turn);
    (root, config, id)
}

#[test]
fn interrupted_recovery_carries_history_and_observations_once_without_replaying() {
    for previous in [false, true] {
        for disposition in ["observed", "unknown", "not_dispatched"] {
            let (source, config, _) = interrupted_tool(previous, disposition);
            let before: Vec<_> = fs::read_dir(&source.0)
                .unwrap()
                .map(|e| {
                    let path = e.unwrap().path();
                    (path.clone(), fs::read(path).unwrap())
                })
                .collect();
            let report = Session::inspect_interrupted(&source.0, &config).unwrap();
            assert_eq!(
                report.uncertain_tools,
                usize::from(disposition == "unknown")
            );
            assert_eq!(report.tool_requests, 1);
            assert_eq!(report.pending_input.text, "Update the file.");
            let value = serde_json::to_value(&report.tools[0]).unwrap();
            assert_eq!(
                value["observation"],
                match disposition {
                    "observed" => "result_observed",
                    "unknown" => "outcome_unknown",
                    _ => "not_dispatched",
                }
            );
            let destination = Root::new();
            if disposition == "unknown" {
                assert!(
                    Session::recover_interrupted(&source.0, &destination.0, config.clone(), false)
                        .is_err()
                );
                assert!(!destination.0.exists());
            }
            let recovered =
                Session::recover_interrupted(&source.0, &destination.0, config.clone(), true)
                    .unwrap();
            assert_eq!(recovered.checkpoint().is_some(), previous);
            drop(recovered);
            let recovered = Session::open(&destination.0, &config).unwrap();
            assert!(recovered.pending_recovery().is_some());
            assert!(
                read_records(&destination).is_empty(),
                "fork dispatched effects"
            );
            assert!(recovered.begin(" ".into(), SequentialIds, 0).is_err());
            let recovered = Session::open(&destination.0, &config).unwrap();
            let mut turn = recovered
                .begin(
                    "Inspect current files before continuing.".into(),
                    SequentialIds,
                    0,
                )
                .unwrap();
            let id = turn.id().clone();
            let mut now = 0;
            complete(&mut turn, &mut now, Outcome::WorkspaceStarted);
            let EffectKind::Model(request) = &turn.pending().unwrap().kind else {
                panic!()
            };
            let content = request.messages.last().unwrap()["content"]
                .as_str()
                .unwrap();
            assert!(content.contains("[Interrupted-session recovery]"));
            assert!(content.ends_with("Inspect current files before continuing."));
            assert!(!content.contains("unfinished work"));
            if previous {
                assert!(
                    serde_json::to_string(&request.messages)
                        .unwrap()
                        .contains("bluejay")
                );
            }
            let input: serde_json::Value = serde_json::from_slice(
                &fs::read(destination.0.join(format!("input-{id}.json"))).unwrap(),
            )
            .unwrap();
            assert_eq!(
                input["raw_user_input"],
                "Inspect current files before continuing."
            );
            answer(&mut turn, &mut now, "Checked the current state.");
            let recovered = turn.finish().unwrap();
            assert!(recovered.pending_recovery().is_none());
            let mut turn = recovered.begin("Next.".into(), SequentialIds, 0).unwrap();
            now = 0;
            complete(&mut turn, &mut now, Outcome::WorkspaceStarted);
            let EffectKind::Model(request) = &turn.pending().unwrap().kind else {
                panic!()
            };
            assert_eq!(request.messages.last().unwrap()["content"], "Next.");
            for (path, bytes) in before {
                assert_eq!(fs::read(path).unwrap(), bytes);
            }
            assert!(Session::open(&source.0, &config).is_err());
        }
    }
}

#[test]
fn interrupted_recovery_rejects_live_missing_inconsistent_and_unclean_evidence() {
    for case in [
        "cleanup_failed",
        "missing_result",
        "missing_batch",
        "wrong_result",
        "wrong_sequence",
        "unknown_event",
        "wrong_tool_reference",
        "settings",
        "locked",
    ] {
        let (source, mut config, failed) = interrupted_tool(
            true,
            if case == "cleanup_failed" {
                case
            } else {
                "unknown"
            },
        );
        let directory = playtime_local::PrivateDirectory::open(&source.0, false).unwrap();
        let _lock = (case == "locked").then(|| directory.try_lock().unwrap());
        match case {
            "missing_result" => {
                fs::remove_file(source.0.join(format!("result-{failed}.json"))).unwrap()
            }
            "wrong_result" => {
                let path = source.0.join(format!("result-{failed}.json"));
                let mut value: serde_json::Value =
                    serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
                value["model_calls"] = json!(20);
                fs::write(path, serde_json::to_vec(&value).unwrap()).unwrap();
            }
            "missing_batch" | "wrong_sequence" | "unknown_event" | "wrong_tool_reference" => {
                let path = fs::read_dir(&source.0)
                    .unwrap()
                    .map(|e| e.unwrap().path())
                    .find(|p| {
                        p.file_name()
                            .unwrap()
                            .to_string_lossy()
                            .starts_with(&format!("events-{failed}-"))
                            && fs::read_to_string(p)
                                .unwrap()
                                .contains("\"kind\":\"tool_dispatch\"")
                    })
                    .unwrap();
                if case == "missing_batch" {
                    fs::remove_file(path).unwrap();
                } else {
                    let mut records: Vec<Record> = fs::read_to_string(&path)
                        .unwrap()
                        .lines()
                        .map(|l| serde_json::from_str(l).unwrap())
                        .collect();
                    let record = records
                        .iter_mut()
                        .find(|r| r.kind == "tool_dispatch")
                        .unwrap();
                    match case {
                        "wrong_sequence" => record.sequence += 1,
                        "unknown_event" => record.kind = "future_effect".into(),
                        _ => record.data["request_sequence"] = json!(999999),
                    }
                    fs::write(
                        path,
                        records
                            .iter()
                            .map(|r| serde_json::to_string(r).unwrap() + "\n")
                            .collect::<String>(),
                    )
                    .unwrap();
                }
            }
            "settings" => config.instructions.push_str(" Changed."),
            _ => (),
        }
        let destination = Root::new();
        assert!(
            Session::recover_interrupted(&source.0, &destination.0, config, true).is_err(),
            "{case}"
        );
        assert!(!destination.0.exists(), "{case}");
    }
}

#[test]
fn interruption_during_inference_preserves_unknown_usage_and_never_submits_pending_input() {
    let source = Root::new();
    let config = config();
    let mut turn = Session::create(&source.0, config.clone())
        .unwrap()
        .begin("Investigate.".into(), SequentialIds, 0)
        .unwrap();
    let mut now = 0;
    complete(&mut turn, &mut now, Outcome::WorkspaceStarted);
    let effect_id = turn.pending().unwrap().id;
    turn.advance(now, Input::Dispatched { effect_id }).unwrap();
    turn.advance(now, Input::Cancel).unwrap();
    complete(&mut turn, &mut now, Outcome::Cleaned(vec![]));
    drop(turn);
    let report = Session::inspect_interrupted(&source.0, &config).unwrap();
    assert_eq!(report.unknown_model_requests, 1);
    assert_eq!(report.uncertain_tools, 0);
    let destination = Root::new();
    let recovered = Session::recover_interrupted(&source.0, &destination.0, config, false).unwrap();
    assert!(recovered.checkpoint().is_none());
    assert!(read_records(&destination).is_empty());
}

#[test]
fn repeated_interruption_keeps_new_input_separate_from_earlier_recovery() {
    let (source, config, _) = interrupted_tool(true, "unknown");
    let fork = Root::new();
    let recovered = Session::recover_interrupted(&source.0, &fork.0, config.clone(), true).unwrap();
    let mut turn = recovered
        .begin("Review the partial edit.".into(), SequentialIds, 0)
        .unwrap();
    let mut now = 0;
    complete(&mut turn, &mut now, Outcome::WorkspaceStarted);
    turn.advance(now, Input::Cancel).unwrap();
    complete(&mut turn, &mut now, Outcome::Cleaned(vec![]));
    drop(turn);
    let report = Session::inspect_interrupted(&fork.0, &config).unwrap();
    assert_eq!(report.pending_input.text, "Review the partial edit.");
    assert!(
        report
            .earlier_recovery
            .unwrap()
            .text
            .contains("outcome_unknown")
    );
}

#[test]
fn long_interrupted_input_has_a_bounded_preview_and_explicit_omission_count() {
    let source = Root::new();
    let mut config = config();
    config.execution.limits.context_tokens = 65536.try_into().unwrap();
    let input = "é".repeat(3000);
    let mut turn = Session::create(&source.0, config.clone())
        .unwrap()
        .begin(input.clone(), SequentialIds, 0)
        .unwrap();
    turn.advance(0, Input::Cancel).unwrap();
    let mut now = 0;
    complete(&mut turn, &mut now, Outcome::Cleaned(vec![]));
    drop(turn);
    let report = Session::inspect_interrupted(&source.0, &config).unwrap();
    assert_eq!(report.pending_input.text.len(), 4096);
    assert_eq!(report.pending_input.omitted_bytes, input.len() - 4096);
    assert!(report.context().unwrap().contains("omitted_bytes"));
}

#[test]
fn streaming_model_chunks_batch_on_disk_and_flush_on_interval_or_completion() {
    let root = Root::new();
    let config = config();
    let mut turn = Session::create(&root.0, config.clone())
        .unwrap()
        .begin("Summarize the repo.".into(), SequentialIds, 0)
        .unwrap();
    let mut now = 0;
    complete(&mut turn, &mut now, Outcome::WorkspaceStarted);
    let effect_id = turn.pending().unwrap().id;
    turn.advance(now, Input::Dispatched { effect_id }).unwrap();
    let event_files = || {
        fs::read_dir(&root.0)
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| {
                let name = e.file_name().to_string_lossy().into_owned();
                name.starts_with("events-") && name.ends_with(".jsonl")
            })
            .count()
    };
    let before_chunks = event_files();
    // 50 rapid streaming chunks within <1s stay buffered in RAM instead of creating 50 synced files.
    for i in 0..50 {
        now += 5;
        turn.advance(
            now,
            Input::Chunk {
                effect_id,
                chunk: json!({"thinking": format!("tok-{i} ")}),
            },
        )
        .unwrap();
    }
    assert_eq!(event_files(), before_chunks);
    // Crossing the 1s batch window flushes all 51 accumulated chunks into a single batch file.
    now += 1000;
    turn.advance(
        now,
        Input::Chunk {
            effect_id,
            chunk: json!({"thinking": "flush-tick"}),
        },
    )
    .unwrap();
    assert_eq!(event_files(), before_chunks + 1);
    // Additional chunks flush together with the Model completion into one more batch file.
    for i in 0..10 {
        now += 5;
        turn.advance(
            now,
            Input::Chunk {
                effect_id,
                chunk: json!({"text": format!("out-{i} ")}),
            },
        )
        .unwrap();
    }
    assert_eq!(event_files(), before_chunks + 1);
    now += 5;
    turn.advance(
        now,
        Input::Complete {
            effect_id,
            outcome: Outcome::ModelCompleted {
                response: ModelResponse {
                    message: json!({"role": "assistant", "content": "Done."}),
                    done: true,
                    generated_tokens: Some(61),
                    prompt_tokens: Some(100),
                },
                finish_reason: "stop".into(),
            },
        },
    )
    .unwrap();
    complete(&mut turn, &mut now, Outcome::Cleaned(vec![]));
    let session = turn.finish().unwrap();
    assert!(session.checkpoint().is_some());
    // Every single chunk record is still present in exact contiguous sequence order.
    let records = read_records(&root);
    let chunk_count = records.iter().filter(|r| r.kind == "model_chunk").count();
    assert_eq!(chunk_count, 61);
    for (idx, record) in records.iter().enumerate() {
        assert_eq!(record.sequence, (idx + 1) as u64);
    }
    // Pair-record extraction reads batched multi-chunk files cleanly without write locks.
    let bundle = playtime_harness::pair_records::extract_session(&root.0).unwrap();
    assert_eq!(bundle.records.len(), 0);
}
