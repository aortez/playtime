use playtime_core::{RequestPurpose, RunId, RunMode, Sha256Digest, StopReason};
use playtime_engine::{
    chat::*,
    compaction::{CompactionSettings, check_compaction_headroom},
    simulation::{Scenario, SequentialIds},
    *,
};
use playtime_protocol::long_work::{
    Ledger, LedgerItem, LedgerStatus, LongWorkContext, PINNED_CONTEXT_PREFIX,
    STRUCTURED_SUMMARY_INSTRUCTIONS,
};
use serde_json::{Value, json};

fn sample_long_work() -> LongWorkContext {
    LongWorkContext {
        mission: "Repair telemetry ingest without regressing ordering.".into(),
        rules: "SR1: Preserve input order.\nSR2: Never touch frozen test files.".into(),
        ledger: Ledger {
            schema_version: 1,
            items: vec![
                LedgerItem {
                    id: "L1".into(),
                    title: "Fix ingest parser".into(),
                    status: LedgerStatus::Open,
                    owner: Some("worker".into()),
                    evidence: Vec::new(),
                    notes: None,
                },
                LedgerItem {
                    id: "L2".into(),
                    title: "Verify end-to-end report".into(),
                    status: LedgerStatus::Open,
                    owner: Some("worker".into()),
                    evidence: Vec::new(),
                    notes: None,
                },
            ],
        },
    }
}

fn chat_config(long_work: Option<LongWorkContext>) -> ConversationConfig {
    let fixture: Scenario =
        serde_json::from_str(include_str!("fixtures/two-session.json")).unwrap();
    let mut parameters = fixture.parameters.common();
    parameters.limits.context_tokens = 24576.try_into().unwrap();
    parameters.limits.tokens_per_call = 512.try_into().unwrap();
    parameters.limits.generated_tokens = 12000.try_into().unwrap();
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
        instructions: "Keep the API stable. Answer normally when done.".into(),
        inventory: "Owned workshop, no network.".into(),
        compaction: CompactionSettings {
            allow_finish_run: false,
            trigger_percent: 45,
            recent_exchanges: 1,
            summary_tokens: 512.try_into().unwrap(),
            structured_summary: long_work.is_some(),
            long_work,
            ..Default::default()
        },
    }
}

struct Chat {
    controller: Controller<SequentialIds>,
    records: Vec<Record>,
    now: u64,
}

impl Chat {
    fn new(
        config: ConversationConfig,
        previous: Option<ConversationCheckpoint>,
        input: &str,
        now: u64,
    ) -> Self {
        Self::new_with_override(config, previous, input, None, now)
    }

    fn new_with_override(
        config: ConversationConfig,
        previous: Option<ConversationCheckpoint>,
        input: &str,
        summary_override: Option<String>,
        now: u64,
    ) -> Self {
        let run_id = RunId::new(format!("turn-{now}")).unwrap();
        let controller = Controller::chat(
            config,
            ConversationTurn::new(input.into(), previous).with_summary_override(summary_override),
            run_id,
            SequentialIds,
            now,
        )
        .unwrap();
        let mut chat = Self {
            controller,
            records: Vec::new(),
            now,
        };
        chat.collect();
        chat.complete(Outcome::WorkspaceStarted);
        chat
    }

    fn collect(&mut self) {
        self.records.extend(self.controller.take_records());
        self.controller.take_control_updates();
    }

    fn input(&mut self, input: Input) {
        self.controller.advance(self.now, input).unwrap();
        self.collect();
    }

    fn complete(&mut self, outcome: Outcome) {
        let effect_id = self.controller.pending().unwrap().id;
        self.input(Input::Dispatched { effect_id });
        self.now += 1;
        self.input(Input::Complete { effect_id, outcome });
    }

    fn request(&self) -> &ModelRequest {
        let EffectKind::Model(r) = &self.controller.pending().unwrap().kind else {
            panic!(
                "expected model request, got {:?}",
                self.controller.pending()
            );
        };
        r
    }

    fn response(&mut self, message: Value, finish: &str) {
        self.complete(Outcome::ModelCompleted {
            response: ModelResponse {
                message,
                done: true,
                generated_tokens: Some(10),
                prompt_tokens: None,
            },
            finish_reason: finish.into(),
        });
    }

    fn final_reply(&mut self, content: &str) -> ConversationCheckpoint {
        self.response(json!({"role":"assistant", "content":content}), "stop");
        assert!(matches!(
            self.controller.pending().unwrap().kind,
            EffectKind::Cleanup
        ));
        self.complete(Outcome::Cleaned(Vec::new()));
        self.controller.conversation_checkpoint().unwrap()
    }
}

#[test]
fn pinned_context_survives_compaction_and_update_ledger_enforces_evidence() {
    let cfg = chat_config(Some(sample_long_work()));
    cfg.check_headroom("Start fixing telemetry.").unwrap();
    let mut chat = Chat::new(cfg.clone(), None, "Start fixing telemetry.", 0);

    // Initial long_work_context observation emitted before first inference.
    let initial_obs = chat
        .records
        .iter()
        .find(|r| r.kind == "long_work_context")
        .expect("long_work_context emitted");
    assert_eq!(initial_obs.data["in_force"]["ledger_revision"], 0);
    assert_eq!(
        initial_obs.data["in_force"]["open_ids"],
        json!(["L1", "L2"])
    );

    // First model request exposes update_ledger and pinned mission/rules/ledger.
    let req1 = chat.request().clone();
    assert!(
        req1.tools
            .iter()
            .any(|t| t["function"]["name"] == "update_ledger")
    );
    let pinned = req1.messages[2]["content"].as_str().unwrap();
    assert!(pinned.starts_with(PINNED_CONTEXT_PREFIX));
    assert!(pinned.contains("SR1: Preserve input order."));
    assert!(pinned.contains("[L1] (open) Fix ingest parser"));

    // Model attempts to close L1 with fabricated result.txt — rejected internally without external Tool effect.
    chat.response(
        json!({
            "role": "assistant",
            "tool_calls": [{
                "function": {
                    "name": "update_ledger",
                    "arguments": {
                        "id": "L1",
                        "status": "done",
                        "evidence": ["file:result.txt"]
                    }
                }
            }]
        }),
        "tool_calls",
    );
    // Next pending effect is already the next Model request (update_ledger ran synchronously inside Controller).
    let req2 = chat.request().clone();
    assert!(
        chat.records
            .iter()
            .any(|r| r.kind == "ledger_update_rejected")
    );
    let last_tool = req2.messages.last().unwrap();
    assert_eq!(last_tool["role"], "tool");
    assert_eq!(last_tool["tool_name"], "update_ledger");
    assert!(
        last_tool["content"]
            .as_str()
            .unwrap()
            .contains("unverified")
    );
    assert_eq!(
        chat.controller.long_work_state().unwrap().ledger_revision,
        0
    );

    // Model writes ingest.py and runs passing pytest (with EvidenceEffects evidence_log_path).
    chat.response(
        json!({
            "role": "assistant",
            "tool_calls": [
                {"function": {"name": "write_file", "arguments": {"path": "/work/ingest.py", "content": "def parse(): pass\n"}}},
                {"function": {"name": "exec", "arguments": {"command": "pytest -q"}}}
            ]
        }),
        "tool_calls",
    );
    chat.complete(Outcome::Tool(json!({"bytes": 18})));
    chat.complete(Outcome::Tool(json!({
        "exit_code": 0,
        "timed_out": false,
        "stdout": "1 passed\n",
        "evidence_log_path": "tool-abcd1234-3.json"
    })));

    // Model closes L1 with verified evidence and tries to reopen L1 in the next call.
    chat.response(
        json!({
            "role": "assistant",
            "tool_calls": [{
                "function": {
                    "name": "update_ledger",
                    "arguments": {
                        "id": "L1",
                        "status": "done",
                        "evidence": ["file:ingest.py", "ref:tool-abcd1234-3.json"],
                        "notes": "Parser verified"
                    }
                }
            }]
        }),
        "tool_calls",
    );
    assert_eq!(
        chat.controller.long_work_state().unwrap().ledger_revision,
        1
    );
    let updated_obs = chat
        .records
        .iter()
        .find(|r| r.kind == "ledger_updated")
        .expect("ledger_updated emitted");
    assert_eq!(updated_obs.data["in_force"]["done_ids"], json!(["L1"]));
    assert_eq!(updated_obs.data["in_force"]["open_ids"], json!(["L2"]));

    // Reopening L1 must be strictly rejected.
    chat.response(
        json!({
            "role": "assistant",
            "tool_calls": [{
                "function": {
                    "name": "update_ledger",
                    "arguments": {
                        "id": "L1",
                        "status": "in_progress"
                    }
                }
            }]
        }),
        "tool_calls",
    );
    assert_eq!(
        chat.controller.long_work_state().unwrap().ledger_revision,
        1
    );

    // Push context over trigger_percent (45%) to trigger compaction.
    let mut compacted = false;
    for step in 0..8 {
        if chat.request().purpose == RequestPurpose::Compaction {
            compacted = true;
            break;
        }
        chat.response(
            json!({
                "role": "assistant",
                "content": format!("Step {step} inspection {}", "a".repeat(800)),
                "tool_calls": [{
                    "function": {"name": "exec", "arguments": {"command": format!("echo step-{step}")}}
                }]
            }),
            "tool_calls",
        );
        chat.complete(Outcome::Tool(json!({
            "exit_code": 0,
            "timed_out": false,
            "stdout": "x".repeat(1200)
        })));
    }
    assert!(compacted, "expected compaction request");

    let summary_req = chat.request().clone();
    assert_eq!(summary_req.purpose, RequestPurpose::Compaction);
    let summary_prompt = summary_req.messages[1]["content"].as_str().unwrap();
    assert!(summary_prompt.contains(PINNED_CONTEXT_PREFIX));
    assert!(summary_prompt.contains("SR1: Preserve input order."));
    assert!(summary_prompt.contains("[L1] (done) Fix ingest parser"));
    assert!(summary_prompt.contains("Actions already present in retained recent exchanges"));
    assert!(summary_prompt.contains(STRUCTURED_SUMMARY_INSTRUCTIONS));

    // Reply with a defective summary (drops L2, reopens L1, cites unverified file:result.txt).
    let bad_summary = "\
## Rules in force
- SR1, SR2
## Open items
- L1: still needs parser work
## Items done
- L1: (`file:result.txt`)
## Work in progress
- none
## Settled results
- none
## Open questions
- none
## Free notes
- none";
    chat.response(json!({"role": "assistant", "content": bad_summary}), "stop");

    // Stage B4: defective structured summary triggers 1 bounded deterministic repair request!
    let repair_req_obs = chat
        .records
        .iter()
        .find(|r| r.kind == "summary_repair_requested")
        .expect("summary_repair_requested emitted");
    assert_eq!(repair_req_obs.data["report"]["ok"], false);
    assert_eq!(
        repair_req_obs.data["report"]["missing_open_ids"],
        json!(["L2"])
    );
    let repair_req = chat.request().clone();
    assert_eq!(repair_req.purpose, RequestPurpose::Compaction);
    let feedback_msg = repair_req.messages.last().unwrap()["content"]
        .as_str()
        .unwrap();
    assert!(feedback_msg.contains("L2"));
    assert!(feedback_msg.contains("file:result.txt"));

    // If the repair reply is STILL defective, commit it and record repair_attempted=true, ok=false.
    chat.response(json!({"role": "assistant", "content": bad_summary}), "stop");

    let applied = chat
        .records
        .iter()
        .find(|r| r.kind == "compaction_applied")
        .expect("compaction_applied emitted");
    assert_eq!(applied.data["in_force"]["ledger_revision"], 1);
    let checked = chat
        .records
        .iter()
        .find(|r| r.kind == "summary_checked")
        .expect("summary_checked emitted");
    assert_eq!(checked.data["report"]["ok"], false);
    assert_eq!(checked.data["repair_attempted"], true);
    assert_eq!(checked.data["repaired"], false);
    assert_eq!(checked.data["report"]["missing_open_ids"], json!(["L2"]));
    assert_eq!(checked.data["report"]["reopened_closed_ids"], json!(["L1"]));
    assert_eq!(
        checked.data["report"]["unverified_evidence"],
        json!(["file:result.txt"])
    );

    // Post-compaction work request STILL carries verbatim mission, rules, and updated ledger!
    let post_req = chat.request().clone();
    assert_eq!(post_req.purpose, RequestPurpose::Work);
    let post_pinned = post_req.messages[2]["content"].as_str().unwrap();
    assert!(post_pinned.contains("SR1: Preserve input order."));
    assert!(post_pinned.contains("## Ledger (revision 1)"));
    assert!(post_pinned.contains("[L1] (done) Fix ingest parser"));

    // Finish Turn 1 and verify checkpoint preserves mutated ledger + observed evidence for Turn 2.
    let checkpoint = chat.final_reply("Turn 1 complete.");
    assert_eq!(
        chat.controller.result().unwrap().reason,
        StopReason::AgentFinished
    );
    assert_eq!(
        checkpoint
            .history
            .long_work
            .as_ref()
            .unwrap()
            .ledger_revision,
        1
    );

    // Tampered immutable rules in checkpoint must be rejected on resume.
    let mut tampered = checkpoint.clone();
    tampered.history.long_work.as_mut().unwrap().rules = "Tampered!".into();
    assert!(cfg.validate_checkpoint(&tampered).is_err());

    // Valid Turn 2 resume can close L2 using evidence observed back in Turn 1.
    let mut turn2 = Chat::new(cfg, Some(checkpoint), "Finish L2.", 100);
    turn2.response(
        json!({
            "role": "assistant",
            "tool_calls": [{
                "function": {
                    "name": "update_ledger",
                    "arguments": {
                        "id": "L2",
                        "status": "done",
                        "evidence": ["cmd:pytest -q"]
                    }
                }
            }]
        }),
        "tool_calls",
    );
    assert_eq!(
        turn2.controller.long_work_state().unwrap().ledger_revision,
        2
    );
    assert!(
        turn2
            .controller
            .long_work_state()
            .unwrap()
            .in_force()
            .open_ids
            .is_empty()
    );
}

#[test]
fn reserve_cliff_headroom_guard_catches_c1_v2_cliff_for_compaction_and_memento() {
    let mut fixture: Scenario =
        serde_json::from_str(include_str!("fixtures/two-session.json")).unwrap();
    fixture.parameters.limits.sessions = 10.try_into().unwrap();
    fixture.parameters.limits.generated_tokens = 100_000.try_into().unwrap();
    fixture.parameters.limits.context_tokens = 32768.try_into().unwrap();
    fixture.parameters.limits.tokens_per_call = 4096.try_into().unwrap();
    fixture.parameters.limits.handoff_tokens = 4096.try_into().unwrap();
    fixture.parameters.limits.output_bytes = 16384.try_into().unwrap();
    fixture.parameters.limits.memento_bytes = 8192.try_into().unwrap();

    // Compaction at 32,768 with 16,384 output_bytes hits the reserve cliff.
    let common = fixture.parameters.common();
    let settings = CompactionSettings::default();
    let err = check_compaction_headroom(&common.limits, &settings, 4000, 8100).unwrap_err();
    assert!(err.contains("context reserve cliff"), "{err}");

    // Raising context to 65,536 clears the cliff cleanly.
    let mut healthy = common.limits.clone();
    healthy.context_tokens = 65536.try_into().unwrap();
    check_compaction_headroom(&healthy, &settings, 4000, 39000).unwrap();

    // Multi-session memento at 32,768 cannot fit a full 8,192-byte MEMENTO.md beside reserves.
    let input = SessionInput {
        parameters: &fixture.parameters,
        protocol: &fixture.protocol,
        prompt: &fixture.prompt,
        inventory: &fixture.inventory,
    };
    assert!(
        input.initial_context_with_memento_required() > 32768,
        "expected 32,768 memento reserve cliff"
    );
    fixture.parameters.limits.context_tokens = 65536.try_into().unwrap();
    let input_healthy = SessionInput {
        parameters: &fixture.parameters,
        protocol: &fixture.protocol,
        prompt: &fixture.prompt,
        inventory: &fixture.inventory,
    };
    assert!(input_healthy.initial_context_with_memento_required() <= 65536);
}

#[test]
fn legacy_config_without_long_work_omits_b2_fields() {
    let cfg = chat_config(None);
    let value = serde_json::to_value(&cfg).unwrap();
    assert!(value["compaction"].get("structured_summary").is_none());
    assert!(value["compaction"].get("long_work").is_none());
    assert!(
        !cfg.tools()
            .iter()
            .any(|t| t["function"]["name"] == "update_ledger")
    );
}

#[test]
fn retained_actions_preserve_rejected_update_ledger_and_exec_outcomes() {
    let cfg = chat_config(Some(sample_long_work()));
    let mut chat = Chat::new(cfg, None, "Start audit.", 0);

    // Build context with reads/execs so the retained exchange triggers compaction.
    chat.response(
        json!({
            "role": "assistant",
            "content": "a".repeat(2200),
            "tool_calls": [
                {"function": {"name": "read_file", "arguments": {"path": "/work/STATE.md"}}},
                {"function": {"name": "exec", "arguments": {"command": "echo ok"}}}
            ]
        }),
        "tool_calls",
    );
    chat.complete(Outcome::Tool(json!({"content": "s".repeat(1200)})));
    chat.complete(Outcome::Tool(json!({
        "exit_code": 0,
        "timed_out": false,
        "stdout": "x".repeat(1200),
        "evidence_log_path": "tool-11112222-4.json"
    })));

    // Push near compaction threshold, then trigger compaction right after a mixed
    // update_ledger batch (L1 rejected, L2 accepted) so that batch is the retained exchange.
    let mut compacted = false;
    for step in 0..8 {
        if chat.request().purpose == RequestPurpose::Compaction {
            compacted = true;
            break;
        }
        if step == 1 {
            chat.response(
                json!({
                    "role": "assistant",
                    "content": "b".repeat(3600),
                    "tool_calls": [
                        {
                            "function": {
                                "name": "update_ledger",
                                "arguments": {
                                    "id": "L1",
                                    "status": "done",
                                    "evidence": ["read:UNREAD.md"]
                                }
                            }
                        },
                        {
                            "function": {
                                "name": "update_ledger",
                                "arguments": {
                                    "id": "L2",
                                    "status": "done",
                                    "evidence": ["read:STATE.md"]
                                }
                            }
                        }
                    ]
                }),
                "tool_calls",
            );
            if chat.request().purpose == RequestPurpose::Compaction {
                compacted = true;
                break;
            }
            continue;
        }
        chat.response(
            json!({
                "role": "assistant",
                "content": format!("Step {step} {}", "c".repeat(900)),
                "tool_calls": [{
                    "function": {"name": "exec", "arguments": {"command": format!("echo {step}")}}
                }]
            }),
            "tool_calls",
        );
        chat.complete(Outcome::Tool(json!({
            "exit_code": 0,
            "timed_out": false,
            "stdout": "y".repeat(1000)
        })));
    }
    assert!(compacted, "expected compaction request");
    let summary_prompt = chat.request().messages[1]["content"].as_str().unwrap();
    assert!(
        summary_prompt.contains("update_ledger L1 -> done (REJECTED"),
        "expected rejected update_ledger marker in retained actions:\n{summary_prompt}"
    );
    assert!(
        summary_prompt.contains("update_ledger L2 -> done (accepted)"),
        "expected accepted update_ledger marker in retained actions:\n{summary_prompt}"
    );
}

#[test]
fn structured_summary_repair_commits_fixed_summary_and_override_replaces_memory() {
    let config = chat_config(Some(sample_long_work()));
    let mut chat = Chat::new(config.clone(), None, "Repair ingest and record answers.", 0);

    // Step 1: write ingest.py and close L1.
    let _ = chat.request().clone();
    chat.response(
        json!({
            "role": "assistant",
            "content": "Writing ingest.py",
            "tool_calls": [{
                "function": {
                    "name": "write_file",
                    "arguments": {"path": "ingest.py", "content": "def parse(): return 1\n"}
                }
            }]
        }),
        "tool_calls",
    );
    chat.complete(Outcome::Tool(json!({"ok": true})));
    chat.response(
        json!({
            "role": "assistant",
            "content": "Closing L1",
            "tool_calls": [{
                "function": {
                    "name": "update_ledger",
                    "arguments": {"id": "L1", "status": "done", "evidence": ["file:ingest.py"]}
                }
            }]
        }),
        "tool_calls",
    );

    // Push past trigger to compact.
    let mut compacted = false;
    for step in 0..8 {
        if chat.request().purpose == RequestPurpose::Compaction {
            compacted = true;
            break;
        }
        chat.response(
            json!({
                "role": "assistant",
                "content": format!("Step {step} {}", "a".repeat(900)),
                "tool_calls": [{
                    "function": {"name": "exec", "arguments": {"command": format!("echo {step}")}}
                }]
            }),
            "tool_calls",
        );
        chat.complete(Outcome::Tool(json!({
            "exit_code": 0,
            "timed_out": false,
            "stdout": "x".repeat(1200)
        })));
    }
    assert!(compacted);

    // Return a summary missing required headings and dropping L2 -> triggers repair.
    chat.response(
        json!({"role": "assistant", "content": "Short broken summary."}),
        "stop",
    );
    assert!(
        chat.records
            .iter()
            .any(|r| r.kind == "summary_repair_requested")
    );
    assert_eq!(chat.request().purpose, RequestPurpose::Compaction);

    // Repair reply fixes all headings and open/done IDs -> commits with repaired=true!
    let good_summary = "\
## Rules in force
- SR1, SR2
## Open items
- L2: Write answers
## Items done
- L1: Fix ingest parser (`file:ingest.py`)
## Work in progress
- none
## Settled results
- ingest.py written
## Open questions
- none
## Free notes
- repaired";
    chat.response(
        json!({"role": "assistant", "content": good_summary}),
        "stop",
    );
    let checked = chat
        .records
        .iter()
        .find(|r| r.kind == "summary_checked")
        .expect("summary_checked");
    assert_eq!(checked.data["report"]["ok"], true);
    assert_eq!(checked.data["repair_attempted"], true);
    assert_eq!(checked.data["repaired"], true);

    let checkpoint = chat.final_reply("Turn 1 finished.");
    let saved_summary = checkpoint.history.summary.as_ref().unwrap()["content"]
        .as_str()
        .unwrap();
    assert!(saved_summary.contains("- repaired"));

    // Turn 2: resume with caller/supervisor summary_override replacing the carried memory!
    let override_text = "\
## Rules in force
- SR1, SR2
## Open items
- L2: Write answers (supervisor focus: include edge cases)
## Items done
- L1: Fix ingest parser (`file:ingest.py`)
## Work in progress
- L2
## Settled results
- Supervisor-reviewed handoff
## Open questions
- none
## Free notes
- overridden by supervisor";
    let mut turn2 = Chat::new_with_override(
        config.clone(),
        Some(checkpoint),
        "Continue with L2 using the supervisor summary.",
        Some(override_text.into()),
        10_000,
    );
    let ov_obs = turn2
        .records
        .iter()
        .find(|r| r.kind == "summary_overridden")
        .expect("summary_overridden emitted");
    assert_eq!(ov_obs.data["seeded_fresh"], false);
    assert!(ov_obs.data["previous_summary_sha256"].is_string());
    assert_eq!(ov_obs.data["summary_check"]["ok"], true);
    let req2 = turn2.request().clone();
    assert!(
        req2.messages.iter().any(|m| {
            m["role"] == "assistant"
                && m["content"]
                    .as_str()
                    .is_some_and(|s| s.contains("overridden by supervisor"))
        }),
        "resumed model must see the overridden summary"
    );
    let cp2 = turn2.final_reply("Turn 2 complete.");
    assert!(
        cp2.history.summary.as_ref().unwrap()["content"]
            .as_str()
            .unwrap()
            .contains("overridden by supervisor")
    );

    // Fresh session seeded with summary_override also emits summary_overridden (seeded_fresh=true).
    let fresh = Chat::new_with_override(
        config,
        None,
        "Start fresh with reviewed summary.",
        Some(override_text.into()),
        20_000,
    );
    let fresh_obs = fresh
        .records
        .iter()
        .find(|r| r.kind == "summary_overridden")
        .expect("fresh summary_overridden emitted");
    assert_eq!(fresh_obs.data["seeded_fresh"], true);
    assert!(fresh_obs.data["previous_summary_sha256"].is_null());
}
