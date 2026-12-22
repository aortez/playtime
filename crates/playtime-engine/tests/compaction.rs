#![cfg(feature = "test-harness")]

use playtime_core::{RequestPurpose, RunId, StopReason};
use playtime_engine::{
    compaction::{CompactionConfig, CompactionSettings},
    simulation::{Scenario, SequentialIds},
    *,
};
use playtime_protocol::events::CleanupOutcome;
use serde_json::{Value, json};

fn config() -> CompactionConfig {
    let scenario: Scenario =
        serde_json::from_str(include_str!("fixtures/two-session.json")).unwrap();
    let mut parameters = scenario.parameters.common();
    parameters.limits.context_tokens = 16384.try_into().unwrap();
    parameters.limits.tokens_per_call = 512.try_into().unwrap();
    parameters.limits.generated_tokens = 10000.try_into().unwrap();
    parameters.limits.output_bytes = 2048.try_into().unwrap();
    CompactionConfig {
        parameters,
        protocol: "Keep the original instructions.".into(),
        prompt: "Investigate and report checked results.".into(),
        inventory: "Owned workshop; no network.".into(),
        settings: CompactionSettings {
            summary_tokens: 256.try_into().unwrap(),
            ..CompactionSettings::default()
        },
        initial_workspace: serde_json::from_value(json!({
            "path":"inputs/workspace.json", "size_bytes":2,
            "sha256":"44136fa355b3678a1146ad16f7e8649e94fb4fc21fe77e8310c060f61caaff8a"
        }))
        .unwrap(),
        initial_files: Default::default(),
    }
}

struct Run {
    controller: Controller<SequentialIds>,
    config: CompactionConfig,
    now: u64,
    records: Vec<Record>,
    observations: Vec<BoundRecord>,
    dispatches: Vec<Effect>,
}
impl Run {
    fn new(config: CompactionConfig) -> Self {
        let controller = Controller::test_compaction(
            config.clone(),
            RunId::new("compaction-test").unwrap(),
            SequentialIds,
            0,
        )
        .unwrap();
        let mut run = Self {
            controller,
            config,
            now: 0,
            records: Vec::new(),
            observations: Vec::new(),
            dispatches: Vec::new(),
        };
        run.collect();
        run.complete(Outcome::WorkspaceStarted);
        run
    }
    fn collect(&mut self) {
        let observations = self.controller.take_observations();
        self.records
            .extend(observations.iter().map(|entry| entry.record.clone()));
        self.observations.extend(observations);
        self.controller.take_control_updates();
    }
    fn input(&mut self, input: Input) {
        self.controller.advance(self.now, input).unwrap();
        self.collect();
    }
    fn dispatch(&mut self) -> Effect {
        let effect = self.controller.pending().unwrap().clone();
        self.input(Input::Dispatched {
            effect_id: effect.id,
        });
        self.dispatches.push(effect.clone());
        effect
    }
    fn complete(&mut self, outcome: Outcome) {
        let effect = self.dispatch();
        self.now += 1;
        self.input(Input::Complete {
            effect_id: effect.id,
            outcome,
        });
    }
    fn request(&self) -> &ModelRequest {
        let EffectKind::Model(request) = &self.controller.pending().expect("pending model").kind
        else {
            panic!(
                "expected inference, stopped {:?}",
                self.controller.terminal_decision()
            )
        };
        request
    }
    fn response(&mut self, message: Value) {
        self.complete(Outcome::ModelCompleted {
            response: ModelResponse {
                done: true,
                generated_tokens: Some(10),
                prompt_tokens: None,
                message,
            },
            finish_reason: "stop".into(),
        });
    }
    /// A response the server measured: its prompt counts the request's bytes,
    /// so a later estimate can extend a measured prefix.
    fn measured(&mut self, message: Value) {
        let request = self.request();
        let prompt = serde_json::to_vec(&json!({"messages":request.messages,"tools":request.tools}))
            .unwrap()
            .len() as u64;
        self.complete(Outcome::ModelCompleted {
            response: ModelResponse {
                done: true,
                generated_tokens: Some(10),
                prompt_tokens: Some(prompt),
                message,
            },
            finish_reason: "stop".into(),
        });
    }
    fn until_summary(&mut self) {
        for n in 0..20 {
            if self.request().purpose == RequestPurpose::Compaction {
                return;
            }
            self.response(
                json!({"role":"assistant","content":format!("Exchange {n}: {}", "x".repeat(3000))}),
            );
        }
        panic!("no summary request");
    }
    fn finalize(&mut self) -> RunResult {
        for _ in 0..4 {
            if let Some(result) = self.controller.result() {
                return result.clone();
            }
            match &self.controller.pending().unwrap().kind {
                EffectKind::CaptureWorkspace => {
                    self.complete(Outcome::WorkspaceCaptured(WorkspaceSnapshot {
                        workspace: self.config.initial_workspace.clone(),
                        files: Default::default(),
                    }))
                }
                EffectKind::PublishCapture(_) => {
                    let effect = self.dispatch();
                    // Explicit simulated writer acknowledgment, never an adapter
                    // completion or proof of real storage/native cleanup.
                    self.input(Input::PublicationCommitted {
                        effect_id: effect.id,
                    });
                }
                EffectKind::Cleanup => self.complete(Outcome::Cleaned(Vec::new())),
                other => panic!("unexpected finalization effect: {other:?}"),
            }
        }
        self.controller.result().unwrap().clone()
    }
}

fn call(name: &str, arguments: Value) -> Value {
    json!({"function":{"name":name,"arguments":arguments}})
}
fn finish(summary: Value) -> Value {
    json!({"role":"assistant","tool_calls":[call("finish_run",json!({"summary":summary}))]})
}

fn contract_projection(run: &Run) -> Value {
    use sha2::{Digest, Sha256};
    let digest = |value: &Value| {
        Sha256::digest(serde_json::to_vec(value).unwrap())
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect::<String>()
    };
    let requests:Vec<_> = run.dispatches.iter().filter_map(|effect| {
        let EffectKind::Model(request) = &effect.kind else {return None};
        Some(json!({
            "request_id":request.request_id,"purpose":request.purpose,"call":request.call,
            "sampling_seed":request.sampling_seed,"maximum_tokens":request.maximum_tokens,
            "context_input_bound":request.context_input_bound,"context_reserve":request.context_reserve,
            "context_basis":request.context_basis,"messages_sha256":digest(&json!(request.messages)),
            "tools_sha256":digest(&json!(request.tools))
        }))
    }).collect();
    let transitions: Vec<_> = run
        .records
        .iter()
        .filter(|r| r.kind.starts_with("compaction_") || r.kind == "completion_declared")
        .map(|record| {
            let mut data = record.data.clone();
            for field in ["before_messages", "messages"] {
                if let Some(messages) = data.as_object_mut().unwrap().remove(field) {
                    data[format!("{field}_sha256")] = json!(digest(&messages));
                }
            }
            json!({"sequence":record.sequence,"kind":record.kind,"data":data})
        })
        .collect();
    json!({"default_settings":CompactionSettings::default(),"requests":requests,"transitions":transitions,
        "tools":run.dispatches.iter().find_map(|effect|if let EffectKind::Model(r)=&effect.kind {Some(&r.tools)} else {None}),
        "result":run.controller.result()})
}

/// A fabricated repair must not replace the controller's observation, even
/// after another compaction or a later successful call. Exercise both summary
/// request formats and match references against actual controller records.
#[test]
fn failed_tool_evidence_survives_false_repair_summaries_and_successful_calls() {
    for retained in [0, 2] {
        let mut cfg = config();
        cfg.settings.recent_exchanges = retained;
        let mut run = Run::new(cfg);
        let id = run.request().request_id.clone();
        let arguments = json!({"command":"tar -tzf output.tar.gz", "cwd":"/work"});
        run.response(json!({"role":"assistant","tool_calls":[call("exec",arguments.clone())]}));
        // Fitting drops the end of stderr from the ordinary result. The
        // failure history still gets its bounded excerpt from the original.
        let stderr = format!("{}Unexpected EOF in archive", "x".repeat(10000));
        run.complete(Outcome::Tool(
            json!({"exit_code":2,"stderr":stderr,"stdout":"","timed_out":false}),
        ));
        let result = run
            .records
            .iter()
            .find(|r| r.kind == "tool_result")
            .unwrap()
            .clone();
        assert!(
            !result.data["result"]["stderr"]
                .as_str()
                .unwrap()
                .contains("Unexpected EOF")
        );
        assert_eq!(result.data["unabridged_result"]["stderr"], stderr);
        run.response(json!({"role":"assistant","tool_calls":[call("exec",arguments.clone())]}));
        run.complete(Outcome::Tool(json!({"exit_code":0,"stdout":"ok"})));
        let mut previous = None;
        for ordinal in 0..2 {
            run.until_summary();
            if ordinal > 0 {
                assert!(
                    serde_json::to_string(&run.request().messages)
                        .unwrap()
                        .contains("failure_history_v3")
                );
            }
            run.response(json!({"role":"assistant","content":"The archive was repaired and verified successfully."}));
            let next = run.request();
            assert_eq!(next.purpose, RequestPurpose::Work);
            let message = next
                .messages
                .iter()
                .find(|m| {
                    m["content"]
                        .as_str()
                        .is_some_and(|s| s.starts_with("Historical failure observations"))
                })
                .unwrap();
            assert!(serde_json::to_vec(message).unwrap().len() <= 4096);
            let content = message["content"].as_str().unwrap();
            let data: Value = serde_json::from_str(content.split_once('\n').unwrap().1).unwrap();
            let facts = data["records"].as_array().unwrap();
            assert_eq!(facts.len(), 1);
            assert_eq!(facts[0]["request_id"], json!(id));
            assert_eq!(facts[0]["tool_result_controller_sequence"], result.sequence);
            assert_eq!(
                facts[0]["tool_request_controller_sequence"],
                result.data["request_sequence"]
            );
            assert_eq!(facts[0]["elapsed_ms"], result.elapsed_ms);
            assert_eq!(facts[0]["result"]["exit_code"], 2);
            assert!(
                facts[0]["result"]["stderr"]["text"]
                    .as_str()
                    .unwrap()
                    .ends_with("Unexpected EOF in archive")
            );
            if let Some(before) = previous {
                assert_eq!(message, &before);
            }
            previous = Some(message.clone());
            // The fully admitted replacement, including retained failures,
            // is exactly the message list recorded by compaction_applied.
            let applied = run
                .records
                .iter()
                .rev()
                .find(|r| r.kind == "compaction_applied")
                .unwrap();
            assert_eq!(applied.data["messages"], json!(next.messages));
            let bytes = serde_json::to_vec(&json!({"messages":next.messages,"tools":next.tools}))
                .unwrap()
                .len() as u64;
            assert_eq!(applied.data["input_bytes"], bytes);
            assert_eq!(next.context_input_bound, bytes);
        }
        run.response(finish(json!("done")));
        assert_eq!(run.finalize().cleanup, CleanupOutcome::Complete);
    }
}

/// Replay the captured backend failure without executing its malformed text.
/// Both failed work and failed summaries must survive later accepted compaction.
#[test]
fn captured_parse_failure_survives_recovery_and_repeated_compaction() {
    let fixture: Value =
        serde_json::from_str(include_str!("fixtures/framework-parse-failure-v1.json")).unwrap();
    let failure: ModelFailure = serde_json::from_value(fixture["error"].clone()).unwrap();
    for measured in [None, Some(0), Some(405)] {
        for retained in [0, 2] {
            for purpose in [RequestPurpose::Work, RequestPurpose::Compaction] {
                let mut cfg = config();
                cfg.settings.recent_exchanges = retained;
                cfg.settings.summary_tokens = 512.try_into().unwrap();
                let mut run = Run::new(cfg);
                if purpose == RequestPurpose::Compaction {
                    run.until_summary();
                }
                let failed = run.request().clone();
                assert_eq!(failed.purpose, purpose);
                run.complete(match measured {
                    None => Outcome::ModelError(failure.clone()),
                    Some(generated_tokens) => Outcome::ModelParseError {
                        detail: fixture["error"]["message"].as_str().unwrap().into(),
                        generated_tokens,
                    },
                });
                assert!(
                    run.dispatches
                        .iter()
                        .all(|e| !matches!(e.kind, EffectKind::Tool(_)))
                );
                let source = run
                    .records
                    .iter()
                    .find(|r| r.kind == "model_error")
                    .unwrap()
                    .clone();
                assert_eq!(source.data["error"], fixture["error"]);
                assert_eq!(
                    source.data["token_budget_charge"],
                    measured.unwrap_or(failed.maximum_tokens)
                );
                assert_eq!(
                    source.data["usage"]["unknown_requests"],
                    u64::from(measured.is_none())
                );
                if let Some(tokens) = measured {
                    assert_eq!(
                        source.data["request_usage"],
                        json!({"status":"known", "generated_tokens":tokens})
                    );
                }
                if purpose == RequestPurpose::Compaction {
                    assert_eq!(run.request().messages, failed.messages);
                    run.response(
                        json!({"role":"assistant","content":"Continue the checked work."}),
                    );
                } else {
                    assert!(
                        run.request().messages.last().unwrap()["content"]
                            .as_str()
                            .unwrap()
                            .contains("could not be parsed")
                    );
                }
                // A real successful exchange follows the failed attempt. Its success
                // does not erase the failure or turn unknown usage into zero.
                let recovered_request = run.request().request_id.clone();
                run.response(json!({"role":"assistant","tool_calls":[call("exec",json!({"command":"echo recovered"}))]}));
                run.complete(Outcome::Tool(json!({"exit_code":0,"stdout":"recovered\n"})));
                let mut previous = None;
                let mut preserved = 0;
                for _ in 0..4 {
                    run.until_summary();
                    if previous.is_some() {
                        assert!(
                            serde_json::to_string(&run.request().messages)
                                .unwrap()
                                .contains("model_parse_error")
                        );
                    }
                    run.response(json!({"role":"assistant","content":"All tool calls succeeded."}));
                    let next = run.request();
                    let message = next.messages.iter().find(|m| {
                        m["content"]
                            .as_str()
                            .is_some_and(|s| s.starts_with("Historical failure observations"))
                    });
                    let Some(message) = message else {
                        // A summary error joins the next work exchange. If that
                        // exchange remains in the suffix, promotion is still pending.
                        assert_eq!(preserved, 0);
                        let plan = &run
                            .records
                            .iter()
                            .rev()
                            .find(|r| r.kind == "compaction_planned")
                            .unwrap()
                            .data;
                        assert!(
                            plan["retained_requests"]
                                .as_array()
                                .unwrap()
                                .contains(&json!(recovered_request))
                        );
                        continue;
                    };
                    assert!(serde_json::to_vec(message).unwrap().len() <= 4096);
                    let history: Value = serde_json::from_str(
                        message["content"]
                            .as_str()
                            .unwrap()
                            .split_once('\n')
                            .unwrap()
                            .1,
                    )
                    .unwrap();
                    assert_eq!(history["schema_version"], 3);
                    let records = history["records"].as_array().unwrap();
                    assert_eq!(records.len(), 1);
                    let record = &records[0];
                    assert_eq!(record["kind"], "model_parse_error");
                    assert_eq!(record["request_id"], json!(failed.request_id));
                    assert_eq!(record["purpose"], json!(purpose));
                    assert_eq!(record["model_error_controller_sequence"], source.sequence);
                    assert_eq!(record["elapsed_ms"], source.elapsed_ms);
                    assert_eq!(
                        record["usage"],
                        match measured {
                            Some(tokens) => json!({"status":"known", "generated_tokens":tokens}),
                            None =>
                                json!({"status":"unknown","reserved_tokens":failed.maximum_tokens}),
                        }
                    );
                    assert_eq!(record["tools_executed"], false);
                    assert_eq!(record["recovery_allowed"], true);
                    assert!(record["diagnostic"]["omitted_bytes"].as_u64().unwrap() > 0);
                    assert!(
                        record["diagnostic"]["text"]
                            .as_str()
                            .unwrap()
                            .ends_with("in string literal")
                    );
                    if let Some(old) = previous {
                        assert_eq!(message, &old);
                    }
                    previous = Some(message.clone());
                    let bytes =
                        serde_json::to_vec(&json!({"messages":next.messages,"tools":next.tools}))
                            .unwrap()
                            .len() as u64;
                    assert_eq!(next.context_input_bound, bytes);
                    preserved += 1;
                    if preserved == 2 {
                        break;
                    }
                }
                assert_eq!(preserved, 2);
                run.response(finish(json!("done")));
                let result = run.finalize();
                assert_eq!(result.reason, StopReason::AgentFinished);
                assert_eq!(result.usage.unknown_requests, u64::from(measured.is_none()));
                assert_eq!(
                    result.usage.unknown_reserved_tokens,
                    if measured.is_none() {
                        failed.maximum_tokens
                    } else {
                        0
                    }
                );
                assert_eq!(result.usage.usage_complete, measured.is_some());
            }
        }
    }
}

#[test]
fn repeated_compaction_preserves_root_recent_exchanges_previous_summary_and_global_accounting() {
    let mut run = Run::new(config());
    let root = run.request().messages[..2].to_vec();
    for ordinal in 1..=3 {
        run.until_summary();
        let request = run.request().clone();
        assert!(request.tools.is_empty());
        // The conversation arrives as text under the summarizer's own system
        // message, with the task but not the agent's protocol.
        let [system, transcript] = &request.messages[..] else {
            panic!("a summary request is one transcript")
        };
        assert_eq!(
            *system,
            json!({"role":"system","content":compaction::SUMMARY_SYSTEM})
        );
        let transcript = transcript["content"].as_str().unwrap();
        assert!(transcript.starts_with(&format!("The agent's task:\n{}", run.config.prompt)));
        assert!(transcript.ends_with(&format!("\n\n{}", run.config.settings.instructions)));
        assert!(!transcript.contains(&run.config.protocol));
        assert_eq!(request.maximum_tokens, 256);
        assert_eq!(request.context_reserve, 1024);
        let started = &run
            .records
            .iter()
            .rev()
            .find(|r| r.kind == "compaction_planned")
            .unwrap()
            .data;
        assert_eq!(started["ordinal"], ordinal);
        assert_eq!(started["retained_requests"].as_array().unwrap().len(), 2);
        let before = started["before_messages"].as_array().unwrap().clone();
        let recent = before[before.len() - 2..].to_vec();
        if ordinal > 1 {
            assert!(
                serde_json::to_string(&request.messages)
                    .unwrap()
                    .contains(&format!("Summary {}", ordinal - 1))
            );
        }
        run.response(json!({"role":"assistant","thinking":"private reasoning is retained only in evidence","content":format!("Summary {ordinal}: checked results, next action.")}));
        let next = run.request();
        assert_eq!(next.purpose, RequestPurpose::Work);
        assert_eq!(next.context_basis, "input_bytes");
        assert_eq!(next.messages[..2], root);
        assert_eq!(&next.messages[next.messages.len() - 2..], recent);
        assert!(
            !serde_json::to_string(&next.messages)
                .unwrap()
                .contains("private reasoning")
        );
    }
    run.response(finish(json!("Done; evidence is in the workshop.")));
    assert!(
        run.controller.terminal_decision().is_none(),
        "declaration is not a publication receipt"
    );
    let result = run.finalize();
    assert_eq!(result.reason, StopReason::AgentFinished);
    assert_eq!(result.cleanup, CleanupOutcome::Complete);
    assert!(result.last_capture.is_some());
    assert!(result.last_checkpoint.is_none());
    assert_eq!(result.sessions_started, 0);
    let requests: Vec<_> = run
        .dispatches
        .iter()
        .filter_map(|effect| {
            if let EffectKind::Model(request) = &effect.kind {
                Some(request)
            } else {
                None
            }
        })
        .collect();
    assert_eq!(requests.len() as u64, result.model_calls);
    assert_eq!(result.usage.known_generated_tokens, 10 * result.model_calls);
    assert_eq!(
        requests
            .iter()
            .filter(|r| r.purpose == RequestPurpose::Compaction)
            .count(),
        3
    );
    for (index, request) in requests.iter().enumerate() {
        assert_eq!(request.call, index as u64 + 1);
        assert_eq!(
            request.sampling_seed,
            run.config.parameters.sampling_seed + index as u32
        );
    }
    assert_eq!(
        run.dispatches
            .iter()
            .filter(|e| matches!(e.kind, EffectKind::StartWorkspace))
            .count(),
        1
    );
    assert_eq!(
        run.dispatches
            .iter()
            .filter(|e| matches!(e.kind, EffectKind::CaptureWorkspace))
            .count(),
        1
    );
    assert!(run.records.iter().all(|r| r.session_id.is_none()));
    for entry in &run.observations {
        match entry.record.kind.as_str() {
            "compaction_planned" => {
                assert!(entry.request.is_none());
                assert!(entry.identity.request_id.is_none());
            }
            "compaction_applied" => assert_eq!(
                entry.request.as_ref().unwrap().purpose,
                RequestPurpose::Compaction
            ),
            "completion_declared" => assert_eq!(
                entry.request.as_ref().unwrap().purpose,
                RequestPurpose::Work
            ),
            _ => {}
        }
    }
    let expected: Value =
        serde_json::from_str(include_str!("fixtures/compaction-policy-v1.json")).unwrap();
    assert_eq!(
        contract_projection(&run),
        expected,
        "review this separate compaction contract; never rewrite memento goldens"
    );
}

#[test]
fn reported_usage_compacts_before_the_next_summary_outgrows_context() {
    for retained in [1, 2] {
        let mut config = config();
        config.settings.recent_exchanges = retained;
        config.parameters.limits.generated_tokens = 50000.try_into().unwrap();
        config.parameters.limits.log_bytes = 8000000.try_into().unwrap();
        let context = config.parameters.limits.context_tokens.get();
        let threshold = (context * u64::from(config.settings.trigger_percent)).div_ceil(100);
        let mut run = Run::new(config);
        let root = run.request().messages.clone();
        let reserve = run.request().context_reserve;
        let mut work_calls = 0;
        let mut summaries = 0;
        for _ in 0..120 {
            assert_eq!(run.controller.terminal_decision(), None);
            let request = run.request().clone();
            let prompt_tokens =
                (serde_json::to_vec(&json!({"messages":request.messages,"tools":request.tools}))
                    .unwrap()
                    .len() as u64)
                    .div_ceil(8);
            let (message, generated_tokens) = if request.purpose == RequestPurpose::Work {
                work_calls += 1;
                (
                    json!({"role":"assistant","content":format!("Exchange {work_calls}: {}", "x".repeat(3000))}),
                    400,
                )
            } else {
                assert_eq!(request.purpose, RequestPurpose::Compaction);
                assert_eq!(request.context_basis, "calibrated_bytes");
                assert!(
                    request.context_input_bound + request.maximum_tokens + request.context_reserve
                        < context
                );
                let plan = &run
                    .records
                    .iter()
                    .rev()
                    .find(|r| r.kind == "compaction_planned")
                    .unwrap()
                    .data;
                // Measured work occupancy still permits more work; the summary
                // fit, not the ordinary work trigger or reserve, must stop it.
                assert_eq!(plan["estimate_basis"], "server_usage_plus_new_bytes");
                let projected = plan["projected_tokens"].as_u64().unwrap();
                assert!(projected < threshold && projected + reserve < context);
                assert_eq!(
                    plan["retained_requests"].as_array().unwrap().len(),
                    usize::from(retained)
                );
                // One more response would move the oldest retained exchange
                // into the summary and make its byte estimate exceed the bound.
                // With retention one this is the entire current prefix, which
                // must not borrow today's measurement for tomorrow's summary.
                // The plan's work input is the root, any earlier summary, the
                // exchanges and the next request's notice. Each exchange but
                // the run's first is a continue notice and a reply.
                let before = plan["before_messages"].as_array().unwrap();
                let earlier = before[root.len()]["content"]
                    .as_str()
                    .filter(|s| s.starts_with("Derived memory"));
                let start = root.len() + usize::from(earlier.is_some());
                let mut deferred = before[start..before.len() - 1].to_vec();
                deferred.truncate(deferred.len() - 2 * (usize::from(retained) - 1));
                let deferred = compaction::summary_transcript(
                    &run.config.prompt,
                    earlier,
                    &deferred,
                    &run.config.settings.instructions,
                );
                let deferred_bytes = serde_json::to_vec(&json!({"messages":deferred,"tools":[]}))
                    .unwrap()
                    .len() as u64;
                // Estimated at the measured eight bytes per token, assumed
                // half again as dense: three tokens per sixteen bytes.
                let calibration = &plan["calibration"];
                let (rate_tokens, rate_bytes) = (
                    calibration["tokens"].as_u64().unwrap(),
                    calibration["bytes"].as_u64().unwrap(),
                );
                assert!((rate_tokens * 8).abs_diff(rate_bytes) * 100 <= rate_bytes);
                let deferred_tokens = (deferred_bytes * rate_tokens * 3)
                    .div_ceil(rate_bytes * 2)
                    .min(deferred_bytes);
                assert!(
                    deferred_tokens + request.maximum_tokens + request.context_reserve >= context
                );
                assert!(
                    deferred_bytes + request.maximum_tokens + request.context_reserve >= context
                );
                let transcript = serde_json::to_string(&request.messages).unwrap();
                assert!(transcript.contains(&run.config.prompt));
                for n in work_calls - u64::from(retained) + 1..=work_calls {
                    assert!(!transcript.contains(&format!("Exchange {n}:")));
                }
                if summaries > 0 {
                    assert!(request.messages.iter().any(|m| {
                        m["content"]
                            .as_str()
                            .is_some_and(|s| s.contains(&format!("Summary {summaries}")))
                    }));
                }
                summaries += 1;
                (
                    json!({"role":"assistant","content":format!("Summary {summaries}: preserve the checked findings.")}),
                    10,
                )
            };
            run.complete(Outcome::ModelCompleted {
                response: ModelResponse {
                    done: true,
                    generated_tokens: Some(generated_tokens),
                    prompt_tokens: Some(prompt_tokens),
                    message,
                },
                finish_reason: "stop".into(),
            });
            if summaries == 3 {
                break;
            }
        }
        assert_eq!(summaries, 3);
        assert_eq!(run.request().purpose, RequestPurpose::Work);
        assert_eq!(
            run.records
                .iter()
                .filter(|r| r.kind == "compaction_applied")
                .count(),
            3
        );
        assert!(!run.records.iter().any(|r| r.kind == "compaction_rejected"));
        run.response(finish(json!("done after repeated measured compaction")));
        assert_eq!(run.finalize().reason, StopReason::AgentFinished);
    }
}

impl Run {
    /// A measured response that took `ms` of model time and generated
    /// `generated` tokens, as the controller's pace facts will see it.
    fn measured_slow(&mut self, message: Value, ms: u64, generated: u64) {
        let request = self.request().clone();
        let prompt = serde_json::to_vec(&json!({"messages":request.messages,"tools":request.tools}))
            .unwrap()
            .len() as u64;
        let effect = self.dispatch();
        self.now += ms;
        self.input(Input::Complete {
            effect_id: effect.id,
            outcome: Outcome::ModelCompleted {
                response: ModelResponse {
                    done: true,
                    generated_tokens: Some(generated),
                    prompt_tokens: Some(prompt.div_ceil(8)),
                    message,
                },
                finish_reason: "stop".into(),
            },
        });
    }
}

/// The Framework's second 120B run died here: the summary succeeded, but the
/// replacement's bytes, counted as tokens, left no room for continued work,
/// although its real size was a small fraction of the context.
#[test]
fn calibrated_replacement_keeps_working_where_bytes_would_stop() {
    let mut config = config();
    config.parameters.limits.generated_tokens = 50000.try_into().unwrap();
    config.parameters.limits.log_bytes = 8000000.try_into().unwrap();
    let context = config.parameters.limits.context_tokens.get();
    let threshold = (context * u64::from(config.settings.trigger_percent)).div_ceil(100);
    let allowance = config.parameters.limits.tokens_per_call.get();
    let mut run = Run::new(config);
    let reserve = run.request().context_reserve;
    // Sparse prose measured at eight bytes per token; two retained exchanges
    // alone outweigh the room the byte basis would leave.
    let mut calls = 0;
    while run.request().purpose == RequestPurpose::Work {
        calls += 1;
        assert!(calls < 60, "no compaction was planned");
        run.measured_slow(
            json!({"role":"assistant","content":format!("Exchange {calls}: {}", "x".repeat(6000))}),
            1,
            10,
        );
    }
    run.measured_slow(
        json!({"role":"assistant","content":"Summary 1: checked results, next action."}),
        1,
        10,
    );
    let applied = run
        .records
        .iter()
        .find(|r| r.kind == "compaction_applied")
        .expect("compaction applied")
        .data
        .clone();
    assert_eq!(applied["estimate_basis"], "calibrated_bytes");
    let bytes = applied["input_bytes"].as_u64().unwrap();
    let tokens = applied["input_bound"].as_u64().unwrap();
    assert!(
        bytes + allowance >= threshold,
        "bytes {bytes} would have failed the trigger"
    );
    assert!(tokens + allowance < threshold && tokens + allowance + reserve < context);
    let expected = (bytes * 3).div_ceil(16);
    assert!(
        tokens.abs_diff(expected) * 100 <= expected,
        "{tokens} vs {expected}"
    );
    assert!(!run.records.iter().any(|r| r.kind == "compaction_rejected"));
    assert_eq!(run.controller.terminal_decision(), None);
    assert_eq!(run.request().purpose, RequestPurpose::Work);
    assert_eq!(run.request().context_basis, "calibrated_bytes");
    run.response(finish(json!("done after a calibrated compaction")));
    assert_eq!(run.finalize().reason, StopReason::AgentFinished);
}

/// The calibrated estimate is a heuristic. A summary transcript the server
/// measures denser than estimated re-calibrates the window before the
/// replacement check, so the replacement and later estimates follow the
/// measured density instead of the stale one.
#[test]
fn a_denser_summary_measurement_recalibrates_the_replacement_check() {
    let mut config = config();
    config.parameters.limits.generated_tokens = 50000.try_into().unwrap();
    config.parameters.limits.log_bytes = 8000000.try_into().unwrap();
    let mut run = Run::new(config);
    let mut calls = 0;
    while run.request().purpose == RequestPurpose::Work {
        calls += 1;
        assert!(calls < 60, "no compaction was planned");
        // Work prompts measured at eight bytes per token.
        run.measured_slow(
            json!({"role":"assistant","content":format!("Exchange {calls}: {}", "x".repeat(3000))}),
            1,
            10,
        );
    }
    let planned = run
        .records
        .iter()
        .find(|r| r.kind == "compaction_planned")
        .expect("compaction planned")
        .data
        .clone();
    assert_eq!(planned["summary_estimate_basis"], "calibrated_bytes");
    let estimated = planned["summary_input_bound"].as_u64().unwrap();
    // The server counts the transcript at two bytes per token, four times
    // denser than the work prompts and beyond the 3/2 allowance.
    let request = run.request().clone();
    let summary_bytes =
        serde_json::to_vec(&json!({"messages":request.messages,"tools":request.tools}))
            .unwrap()
            .len() as u64;
    let measured = summary_bytes / 2;
    assert!(
        measured > estimated,
        "{measured} measured, {estimated} estimated"
    );
    let effect = run.dispatch();
    run.now += 1;
    run.input(Input::Complete {
        effect_id: effect.id,
        outcome: Outcome::ModelCompleted {
            response: ModelResponse {
                done: true,
                generated_tokens: Some(10),
                prompt_tokens: Some(measured),
                message: json!({"role":"assistant","content":"Summary 1: checked results, next action."}),
            },
            finish_reason: "stop".into(),
        },
    });
    let applied = run
        .records
        .iter()
        .find(|r| r.kind == "compaction_applied")
        .expect("compaction applied")
        .data
        .clone();
    assert_eq!(applied["estimate_basis"], "calibrated_bytes");
    let bytes = applied["input_bytes"].as_u64().unwrap();
    let tokens = applied["input_bound"].as_u64().unwrap();
    // Three tokens per four bytes now, not three per sixteen.
    let expected = (bytes * 3).div_ceil(4);
    assert!(
        tokens.abs_diff(expected) * 100 <= expected,
        "{tokens} vs {expected}"
    );
    assert_eq!(run.controller.terminal_decision(), None);
    assert_eq!(run.request().purpose, RequestPurpose::Work);
    assert_eq!(run.request().context_basis, "calibrated_bytes");
    assert_eq!(run.request().context_input_bound, tokens);
    run.response(finish(json!("done after a re-measured summary")));
    assert_eq!(run.finalize().reason, StopReason::AgentFinished);
}

/// After a compaction the replacement matches no measured prefix. A work
/// response without a prompt count once left every later request rescaled
/// whole at the calibrated rate, new tool output included: 1,716 new bytes
/// raised the estimate by 342 tokens. The request anchors the window at its
/// admitted estimate instead, so the requests after it add their new bytes
/// one to one until a measurement arrives.
#[test]
fn unmeasured_work_after_compaction_counts_its_new_bytes() {
    let mut config = config();
    config.parameters.limits.generated_tokens = 50000.try_into().unwrap();
    config.parameters.limits.log_bytes = 8000000.try_into().unwrap();
    let mut run = Run::new(config);
    let mut calls = 0;
    while run.request().purpose == RequestPurpose::Work {
        calls += 1;
        assert!(calls < 60, "no compaction was planned");
        run.measured_slow(
            json!({"role":"assistant","content":format!("Exchange {calls}: {}", "x".repeat(3000))}),
            1,
            10,
        );
    }
    run.measured_slow(
        json!({"role":"assistant","content":"Summary 1: checked results, next action."}),
        1,
        10,
    );
    let first = run.request().clone();
    assert_eq!(first.context_basis, "calibrated_bytes");
    // A tool call answered without a prompt count, then 1,716 bytes of output.
    run.response(
        json!({"role":"assistant","tool_calls":[call("exec",json!({"command":"inspect"}))]}),
    );
    run.complete(Outcome::Tool(
        json!({"exit_code":0,"stdout":"y".repeat(1716),"stderr":"","timed_out":false}),
    ));
    let second = run.request().clone();
    assert_eq!(second.context_basis, "calibrated_prefix_plus_new_bytes");
    assert!(
        second.context_input_bound >= first.context_input_bound + 10 + 1716,
        "{} after {}",
        second.context_input_bound,
        first.context_input_bound
    );
    run.response(
        json!({"role":"assistant","tool_calls":[call("exec",json!({"command":"again"}))]}),
    );
    run.complete(Outcome::Tool(
        json!({"exit_code":0,"stdout":"z".repeat(1000),"stderr":"","timed_out":false}),
    ));
    let third = run.request().clone();
    assert_eq!(third.context_basis, "calibrated_prefix_plus_new_bytes");
    assert!(third.context_input_bound >= second.context_input_bound + 10 + 1000);
    // A measured response restores the server basis.
    run.measured_slow(
        json!({"role":"assistant","content":"Exchange measured again."}),
        1,
        10,
    );
    assert_eq!(run.request().purpose, RequestPurpose::Work);
    assert_eq!(run.request().context_basis, "server_usage_plus_new_bytes");
    run.response(finish(json!("done with unmeasured work counted in bytes")));
    assert_eq!(run.finalize().reason, StopReason::AgentFinished);
}

/// The Framework's hour-long run lost its last 64 s to a summary planned at
/// the percentage trigger. Past the trigger, work that still fits with its
/// reserve continues while a summary could not finish.
#[test]
fn late_summaries_are_deferred_past_the_percentage_trigger_too() {
    let mut config = config();
    config.parameters.limits.generated_tokens = 50000.try_into().unwrap();
    config.parameters.limits.log_bytes = 8000000.try_into().unwrap();
    config.parameters.limits.wall_seconds = 100.try_into().unwrap();
    // The trigger comes early; the reserve bound is far away.
    config.settings.trigger_percent = 20;
    let context = config.parameters.limits.context_tokens.get();
    let threshold = (context * 20).div_ceil(100);
    let mut run = Run::new(config);
    let reserve = run.request().context_reserve;
    let mut calls = 0;
    let deferred = loop {
        calls += 1;
        assert!(calls < 40, "neither a compaction nor a deferral happened");
        if let Some(record) = run.records.iter().find(|r| r.kind == "compaction_deferred") {
            break record.data.clone();
        }
        assert_eq!(
            run.request().purpose,
            RequestPurpose::Work,
            "compaction was planned"
        );
        // Four seconds for twenty tokens: a slow model near its deadline.
        run.measured_slow(
            json!({"role":"assistant","content":format!("Exchange {calls}: {}", "x".repeat(3000))}),
            4000,
            20,
        );
    };
    let projected = deferred["projected_tokens"].as_u64().unwrap();
    assert!(projected >= threshold, "{deferred}");
    assert!(projected + reserve < context);
    assert_eq!(deferred["estimate_basis"], "server_usage_plus_new_bytes");
    assert!(
        deferred["expected_summary_ms"].as_u64().unwrap()
            > deferred["remaining_ms"].as_u64().unwrap()
    );
    assert_eq!(run.request().purpose, RequestPurpose::Work);
    assert!(!run.records.iter().any(|r| r.kind == "compaction_planned"));
    run.response(finish(json!("done past the trigger")));
    assert_eq!(run.finalize().reason, StopReason::AgentFinished);
}

/// The summary-fit check starts compaction in this 16K context well before
/// the trigger. Such a compaction is planned even when the run's pace says
/// the summary cannot finish before the wall deadline, since deferring it
/// would let the next exchange outgrow the summary. Only the trigger defers,
/// as the two tests below show.
#[test]
fn summary_fit_compactions_are_planned_whatever_the_time_left() {
    for late in [false, true] {
        let mut config = config();
        config.parameters.limits.generated_tokens = 50000.try_into().unwrap();
        config.parameters.limits.log_bytes = 8000000.try_into().unwrap();
        if late {
            // A 100 s run. Every call below takes 2 s for 20 tokens, so by the
            // time the summary check fires, a summary of the transcript at ten
            // times that pace, plus its whole cap, no longer fits the rest.
            config.parameters.limits.wall_seconds = 100.try_into().unwrap();
        }
        let context = config.parameters.limits.context_tokens.get();
        let summary_cap = config.settings.summary_tokens.get();
        let threshold = (context * u64::from(config.settings.trigger_percent)).div_ceil(100);
        let mut run = Run::new(config);
        let mut calls = 0;
        while run.request().purpose == RequestPurpose::Work {
            calls += 1;
            assert!(calls < 60, "no compaction was planned");
            run.measured_slow(
                json!({"role":"assistant","content":format!("Exchange {calls}: {}", "x".repeat(3000))}),
                2000,
                20,
            );
        }
        assert_eq!(run.controller.terminal_decision(), None);
        assert!(!run.records.iter().any(|r| r.kind == "compaction_deferred"));
        let planned = run
            .records
            .iter()
            .find(|r| r.kind == "compaction_planned")
            .expect("compaction planned")
            .data
            .clone();
        // The summary-fit check fired, not the trigger.
        assert!(
            planned["projected_tokens"].as_u64().unwrap() < threshold,
            "{planned}"
        );
        if late {
            // At 100 ms per token the summary needs more than the time left,
            // and it is planned anyway.
            let summary_input = planned["summary_input_bound"].as_u64().unwrap();
            let expected_ms = summary_input * 100 / 10 + summary_cap * 100;
            assert!(
                expected_ms > 100_000 - run.now,
                "{planned} at {} ms",
                run.now
            );
        }
        run.measured_slow(
            json!({"role":"assistant","content":"Summary 1: checked results, next action."}),
            2000,
            20,
        );
        assert_eq!(run.request().purpose, RequestPurpose::Work);
        run.response(finish(json!("done")));
        assert_eq!(run.finalize().reason, StopReason::AgentFinished);
    }
}

/// Deferral never gives up the next summary. Extending the late case above
/// past its first deferral once stopped the run with `ContextLimit` at 60 s
/// of 100 s: deferred work outgrew the summary, and the reserve then forced
/// one that could not fit. Deferral applies to the percentage trigger alone;
/// the reserve and the summary-fit checks compact whatever the time left, so
/// the run reaches the wall with a summary always within reach.
#[test]
fn deferral_keeps_the_next_summary_within_reach() {
    for early_trigger in [false, true] {
        let mut config = config();
        config.parameters.limits.generated_tokens = 50000.try_into().unwrap();
        config.parameters.limits.log_bytes = 8000000.try_into().unwrap();
        config.parameters.limits.wall_seconds = 100.try_into().unwrap();
        let (bytes, generated) = if early_trigger {
            // The trigger fires first, far from the reserve, and five tokens
            // per 2 s call says no summary can finish, so work is deferred
            // from the first trigger until the summary-fit check fires.
            config.settings.trigger_percent = 20;
            (2000, 5)
        } else {
            (3000, 20)
        };
        let mut run = Run::new(config);
        let mut calls = 0;
        while run.controller.terminal_decision().is_none() {
            calls += 1;
            assert!(calls < 80, "the run never reached the wall");
            if run.now >= 100_000 {
                run.input(Input::Tick);
                continue;
            }
            let message = if run.request().purpose == RequestPurpose::Compaction {
                json!({"role":"assistant","content":format!("Summary at {} ms: checked results, next action.", run.now)})
            } else {
                json!({"role":"assistant","content":format!("Exchange {calls}: {}", "x".repeat(bytes))})
            };
            run.measured_slow(message, 2000, generated);
        }
        let kinds: Vec<String> = run
            .records
            .iter()
            .filter(|r| r.kind.starts_with("compaction_"))
            .map(|r| r.kind.clone())
            .collect();
        let result = run.finalize();
        assert_eq!(result.reason, StopReason::WallLimit, "{kinds:?}");
        assert!(
            !kinds.iter().any(|k| k == "compaction_rejected"),
            "{kinds:?}"
        );
        assert!(kinds.iter().any(|k| k == "compaction_applied"), "{kinds:?}");
        if early_trigger {
            let deferred = kinds
                .iter()
                .position(|k| k == "compaction_deferred")
                .expect("work was deferred");
            assert!(
                kinds[deferred..].iter().any(|k| k == "compaction_planned"),
                "{kinds:?}"
            );
        }
    }
}

#[test]
fn summary_requires_normal_completion_final_content_and_progress() {
    for case in 0..8 {
        let mut run = Run::new(config());
        run.until_summary();
        let mut response = ModelResponse {
            done: true,
            generated_tokens: Some(10),
            prompt_tokens: None,
            message: json!({"role":"assistant","content":"summary"}),
        };
        let outcome = match case {
            0 => Outcome::Model(response),
            1 => Outcome::ModelCompleted {
                response,
                finish_reason: "length".into(),
            },
            2 => {
                response.message = json!({"role":"assistant","thinking":"thinking only"});
                Outcome::ModelCompleted {
                    response,
                    finish_reason: "stop".into(),
                }
            }
            3 => {
                response.message["content"] = json!("x".repeat(20000));
                Outcome::ModelCompleted {
                    response,
                    finish_reason: "stop".into(),
                }
            }
            4 => {
                response.generated_tokens = None;
                Outcome::ModelCompleted {
                    response,
                    finish_reason: "stop".into(),
                }
            }
            5 => {
                response.done = false;
                Outcome::ModelCompleted {
                    response,
                    finish_reason: "stop".into(),
                }
            }
            6 => {
                response.message["tool_calls"] =
                    json!([call("exec", json!({"command":"must not execute"}))]);
                Outcome::ModelCompleted {
                    response,
                    finish_reason: "stop".into(),
                }
            }
            _ => {
                response.generated_tokens = Some(run.request().maximum_tokens + 1);
                Outcome::ModelCompleted {
                    response,
                    finish_reason: "stop".into(),
                }
            }
        };
        let allowance = run.request().maximum_tokens;
        let summary = run.request().clone();
        let second_truncation = (case == 1).then(|| outcome.clone());
        run.complete(outcome);
        if let Some(retry) = second_truncation {
            // The first length stop allows one shorter, tool-free retry.
            // Neither partial answer may replace the active history.
            assert!(!run.records.iter().any(|r| r.kind == "compaction_applied"));
            assert_eq!(run.request().purpose, RequestPurpose::Compaction);
            assert!(run.request().tools.is_empty());
            assert_eq!(run.request().maximum_tokens, allowance);
            assert!(
                run.request().messages.last().unwrap()["content"]
                    .as_str()
                    .unwrap()
                    .contains("PREVIOUS SUMMARY TRUNCATED")
            );
            run.complete(retry);
        }
        if case == 6 {
            // A summary's tool calls never execute; the compaction is planned
            // again instead of stopping.
            assert!(
                !run.dispatches
                    .iter()
                    .any(|e| matches!(e.kind, EffectKind::Tool(_)))
            );
            assert_eq!(run.request().purpose, RequestPurpose::Compaction);
            assert_eq!(run.request().messages, summary.messages);
            assert!(!run.records.iter().any(|r| r.kind == "compaction_applied"));
            continue;
        }
        let result = run.finalize();
        assert_eq!(
            result.reason,
            match case {
                0..=2 => StopReason::CompactionFailed,
                3 => StopReason::CompactionNoProgress,
                4 => StopReason::MissingTokenUsage,
                5 => StopReason::IncompleteModelResponse,
                _ => StopReason::TokenLimitExceededByServer,
            }
        );
        assert!(!run.records.iter().any(|r| r.kind == "compaction_applied"));
        if matches!(case, 4 | 5) {
            assert_eq!(result.usage.unknown_reserved_tokens, allowance);
        }
        let expected_attempts = if case == 1 { 2 } else { 1 };
        let attempts = run
            .dispatches
            .iter()
            .filter(|e| matches!(&e.kind, EffectKind::Model(r) if r.purpose == RequestPurpose::Compaction))
            .count();
        assert_eq!(attempts, expected_attempts);
    }
}

#[test]
fn invalid_or_mixed_finish_calls_are_rejected_before_any_tool_side_effect() {
    let exec = call("exec", json!({"command":"never execute"}));
    for message in [
        finish(json!("")),
        finish(json!(" \n\t")),
        finish(json!("é".repeat(4097))),
        finish(json!(42)),
        json!({"role":"assistant","tool_calls":[call("finish_run",json!({}))]}),
        json!({"role":"assistant","tool_calls":[call("finish_run",json!({"summary":"done","extra":true}))]}),
        json!({"role":"assistant","tool_calls":[exec.clone(),call("finish_run",json!({"summary":"done"}))]}),
        json!({"role":"assistant","tool_calls":[call("finish_run",json!({"summary":"done"})),exec]}),
    ] {
        let mut run = Run::new(config());
        run.response(message);
        assert_eq!(run.finalize().reason, StopReason::InvalidCompletion);
        assert!(
            !run.dispatches
                .iter()
                .any(|e| matches!(e.kind, EffectKind::Tool(_)))
        );
        assert!(!run.records.iter().any(|r| r.kind == "completion_declared"));
    }
    let mut run = Run::new(config());
    run.response(finish(json!("é".repeat(4096))));
    assert_eq!(run.finalize().reason, StopReason::AgentFinished);
}

#[test]
fn tool_pairs_share_an_aggregate_allowance_and_plain_text_does_not_finish() {
    let mut run = Run::new(config());
    run.response(json!({"role":"assistant","content":"I am done."}));
    assert_eq!(run.request().purpose, RequestPurpose::Work);
    // Four calls consume the minimum 512-byte allocation apiece. Metadata and
    // visible loss markers must fit inside that aggregate, not be added after it.
    let calls: Vec<_> = (0..4)
        .map(|n| call("exec", json!({"command":format!("echo {n}")})))
        .collect();
    run.response(json!({"role":"assistant","tool_calls":calls}));
    let original = json!({"exit_code":0,"stdout":"é".repeat(10000),"stderr":"",
        "timed_out":false,"duration_seconds":0.001,"output_truncated":true});
    for _ in 0..4 {
        run.complete(Outcome::Tool(original.clone()));
    }
    let request = run.request();
    let results: Vec<_> = request
        .messages
        .iter()
        .filter(|m| m["role"] == "tool")
        .collect();
    assert_eq!(results.len(), 4);
    // ASCII output after canonical escaping makes these serialized lengths exact.
    assert!(
        results
            .iter()
            .map(|m| serde_json::to_vec(m).unwrap().len())
            .sum::<usize>()
            <= 2048
    );
    for message in results {
        let delivered: Value = serde_json::from_str(message["content"].as_str().unwrap()).unwrap();
        assert_eq!(delivered["context_truncated"], true);
        for key in [
            "exit_code",
            "timed_out",
            "duration_seconds",
            "output_truncated",
            "stderr",
        ] {
            assert_eq!(delivered[key], original[key]);
        }
        let omitted = delivered["context_omitted_bytes"]["stdout"]
            .as_u64()
            .unwrap() as usize;
        let marker = format!("\n[... {omitted} UTF-8 bytes omitted from context; tail dropped]");
        let retained = delivered["stdout"]
            .as_str()
            .unwrap()
            .strip_suffix(&marker)
            .unwrap();
        assert!(original["stdout"].as_str().unwrap().starts_with(retained));
        assert_eq!(retained.len() + omitted, 20000);
        assert_eq!(delivered["context_omitted_bytes"]["stderr"], 0);
    }
    assert_eq!(
        run.records
            .iter()
            .filter(|r| r.kind == "tool_result" && r.data["unabridged_result"] == original)
            .count(),
        4
    );
    run.response(finish(json!("done")));
    assert_eq!(run.finalize().reason, StopReason::AgentFinished);
}

#[test]
fn cancellation_deadline_and_publication_failure_keep_the_first_stop() {
    for (dispatched, cause) in [(false, 0), (true, 0), (true, 1), (true, 2)] {
        let mut run = Run::new(config());
        run.until_summary();
        let allowance = run.request().maximum_tokens;
        if dispatched {
            run.dispatch();
            run.input(Input::Chunk {
                effect_id: run.controller.pending().unwrap().id,
                chunk: json!({"message":{"content":"partial summary"}}),
            });
        }
        let input = if cause == 0 {
            Input::Cancel
        } else {
            run.now = if cause == 1 {
                run.config.parameters.limits.wall_seconds.get() * 1000
            } else {
                run.controller.pending().unwrap().deadline_ms
            };
            Input::Tick
        };
        run.input(input);
        let expected = match cause {
            0 => StopReason::Interrupted,
            1 => StopReason::WallLimit,
            _ => StopReason::ModelTimeout,
        };
        let result = run.finalize();
        assert_eq!(result.reason, expected);
        assert_eq!(
            result.usage.unknown_reserved_tokens,
            if dispatched { allowance } else { 0 }
        );
        assert!(!run.records.iter().any(|r| r.kind == "compaction_applied"));
        if dispatched {
            assert!(run.records.iter().any(|r| r.kind == "model_chunk"
                && r.data["chunk"]["message"]["content"] == "partial summary"));
        }
    }
    let mut run = Run::new(config());
    run.response(finish(json!("done")));
    run.complete(Outcome::WorkspaceCaptured(WorkspaceSnapshot {
        workspace: run.config.initial_workspace.clone(),
        files: Default::default(),
    }));
    run.complete(Outcome::Failed("publication failed".into()));
    let result = run.finalize();
    assert_eq!(result.reason, StopReason::InfrastructureFailure);
    assert!(result.last_capture.is_none());
}

#[test]
fn settings_reject_impossible_or_unsupported_values_without_changing_allocations() {
    let defaults = CompactionSettings::default();
    assert_eq!(defaults.trigger_percent, 75);
    assert_eq!(defaults.recent_exchanges, 2);
    assert_eq!(defaults.summary_tokens.get(), 2048);
    assert_eq!(CompactionSettings::safety_margin(20480), 1024);
    assert_eq!(CompactionSettings::safety_margin(20481), 1025);
    for case in 0..9 {
        let mut config = config();
        match case {
            0 => config.settings.schema_version = 2,
            1 => config.settings.trigger_percent = 0,
            2 => config.settings.trigger_percent = 100,
            3 => config.settings.recent_exchanges = 33,
            4 => config.settings.summary_tokens = 513.try_into().unwrap(),
            5 => config.settings.instructions = " \n".into(),
            6 => config.settings.instructions = "x".repeat(65537),
            7 => config.prompt = "large".repeat(5000),
            _ => config.settings.trigger_percent = 1,
        }
        assert!(
            Controller::test_compaction(config, RunId::new("invalid").unwrap(), SequentialIds, 0)
                .is_err(),
            "case {case}"
        );
    }
    let mut value = json!(defaults);
    value["summary_tokens"] = json!(0);
    assert!(serde_json::from_value::<CompactionSettings>(value).is_err());
}

#[test]
fn exact_trigger_and_earlier_reserve_edges_use_the_next_request_allowance() {
    // Retain zero only for this boundary test, so even one small exchange may
    // be compacted. Server usage determines this exact unchanged-prefix bound.
    for trigger in [50, 99] {
        let mut config = config();
        config.settings.trigger_percent = trigger;
        config.settings.recent_exchanges = 0;
        let context = config.parameters.limits.context_tokens.get();
        let mut initial = Run::new(config.clone());
        let reserve = initial.request().context_reserve;
        let cap = initial.request().maximum_tokens;
        let threshold = (context * u64::from(trigger)).div_ceil(100);
        let boundary = threshold.min(context - reserve);
        initial.input(Input::Cancel);
        // ContextWindow adds the appended continue notice's bytes.
        let appended = serde_json::to_vec(&json!([continue_notice()]))
            .unwrap()
            .len() as u64;
        for delta in [-1_i64, 0, 1] {
            let mut run = Run::new(config.clone());
            let projected = boundary.checked_add_signed(delta).unwrap();
            let prompt = projected - cap - 10 - appended;
            run.complete(Outcome::ModelCompleted {
                response: ModelResponse {
                    done: true,
                    generated_tokens: Some(10),
                    prompt_tokens: Some(prompt),
                    message: json!({"role":"assistant","content":"one complete exchange"}),
                },
                finish_reason: "stop".into(),
            });
            assert_eq!(
                run.request().purpose,
                if delta < 0 {
                    RequestPurpose::Work
                } else {
                    RequestPurpose::Compaction
                },
                "trigger {trigger}, delta {delta}"
            );
            if delta >= 0 {
                let decision = &run
                    .records
                    .iter()
                    .find(|r| r.kind == "compaction_planned")
                    .unwrap()
                    .data;
                assert_eq!(decision["estimate_basis"], "server_usage_plus_new_bytes");
                assert_eq!(decision["projected_tokens"], projected);
            }
        }
    }
}

#[test]
fn retained_tool_exchange_stays_paired_and_older_tools_enter_the_summary_together() {
    let mut run = Run::new(config());
    let mut completed = Vec::new();
    for n in 0..20 {
        if run.request().purpose == RequestPurpose::Compaction {
            break;
        }
        run.response(json!({"role":"assistant","content":format!("Exchange {n}: {}", "x".repeat(1800)),"tool_calls":[call("exec",json!({"command":format!("command-{n}")}))]}));
        run.complete(Outcome::Tool(
            json!({"exit_code":0,"stdout":format!("result-{n}"),"stderr":"","timed_out":false}),
        ));
        completed.push(n);
    }
    let summary = run.request().clone();
    assert_eq!(summary.purpose, RequestPurpose::Compaction);
    let old = &completed[..completed.len() - 2];
    let recent = &completed[completed.len() - 2..];
    let summary_text = serde_json::to_string(&summary.messages).unwrap();
    for n in old {
        assert!(summary_text.contains(&format!("command-{n}")));
        assert!(summary_text.contains(&format!("result-{n}")));
    }
    for n in recent {
        assert!(!summary_text.contains(&format!("command-{n}")));
        assert!(!summary_text.contains(&format!("result-{n}")));
    }
    run.response(
        json!({"role":"assistant","content":"Older commands and their results were checked."}),
    );
    let next = run.request();
    for (offset, n) in recent.iter().enumerate() {
        let index = next.messages.len() - 4 + offset * 2;
        assert_eq!(
            next.messages[index]["tool_calls"][0]["function"]["arguments"]["command"],
            format!("command-{n}")
        );
        assert_eq!(next.messages[index + 1]["role"], "tool");
        assert!(
            next.messages[index + 1]["content"]
                .as_str()
                .unwrap()
                .contains(&format!("result-{n}"))
        );
    }
}

#[test]
fn impossible_preserved_input_and_budget_stop_without_maintenance() {
    for case in 0..2 {
        let mut config = config();
        if case == 1 {
            config.parameters.limits.generated_tokens = 700.try_into().unwrap();
        }
        let mut run = Run::new(config);
        match case {
            0 => run.response(json!({"role":"assistant","content":"huge".repeat(4000)})),
            1 => {
                for _ in 0..10 {
                    if run.controller.terminal_decision().is_some() {
                        break;
                    }
                    run.response(json!({"role":"assistant","content":"growing".repeat(450)}));
                }
            }
            _ => unreachable!(),
        }
        let result = run.finalize();
        assert_eq!(
            result.reason,
            match case {
                1 => StopReason::TokenLimit,
                _ => StopReason::ContextLimit,
            }
        );
        assert!(!run.dispatches.iter().any(
            |e| matches!(&e.kind,EffectKind::Model(r) if r.purpose==RequestPurpose::Compaction)
        ));
        assert!(
            !run.dispatches
                .iter()
                .any(|e| matches!(e.kind, EffectKind::Tool(_)))
        );
    }
}

fn tool_batch(count: usize) -> Value {
    json!({"role":"assistant","tool_calls":(0..count)
        .map(|n| call("exec",json!({"command":format!("fixture {n}")})))
        .collect::<Vec<_>>()})
}

#[test]
fn oversized_batches_retry_without_dispatch_or_double_charging() {
    for (output_bytes, limit) in [(2048, 4), (16384, 8)] {
        let mut config = config();
        config.parameters.limits.output_bytes = output_bytes.try_into().unwrap();
        // Leave room for the larger ordinary work-result reserve.
        config.parameters.limits.context_tokens = 65536.try_into().unwrap();
        let mut run = Run::new(config);
        let root = run.request().messages.clone();
        let rejected = tool_batch(limit + 1);
        run.response(rejected.clone());
        let retry = run.request();
        assert_eq!(retry.messages[..root.len()], root);
        assert_eq!(retry.messages.len(), root.len() + 1);
        let notice = retry.messages.last().unwrap().clone();
        assert!(!run.records.iter().any(|r| r.kind == "tool_request"));
        assert!(
            run.records
                .iter()
                .any(|r| r.kind == "model_response" && r.data["response"]["message"] == rejected)
        );
        let error = run
            .records
            .iter()
            .find(|r| r.kind == "model_error")
            .unwrap()
            .data
            .clone();
        assert_eq!(
            error["request_usage"],
            json!({"status":"known","generated_tokens":10})
        );
        assert_eq!(error["token_budget_charge"], 10);
        assert_eq!(error["consecutive_errors"], 1);
        assert_eq!(error["recovery_allowed"], true);
        assert_eq!(error["tool_parse_errors"], 0);
        // A corrected batch at the exact bound executes normally.
        run.response(tool_batch(limit));
        for _ in 0..limit {
            run.complete(Outcome::Tool(
                json!({"exit_code":0,"stdout":"ok","stderr":"","timed_out":false}),
            ));
        }
        run.response(finish(json!("Checked the corrected batch.")));
        let result = run.finalize();
        assert_eq!(result.reason, StopReason::AgentFinished);
        assert_eq!(result.usage.known_generated_tokens, 30);
        assert_eq!(result.usage.unknown_requests, 0);
        assert_eq!(
            run.records
                .iter()
                .filter(|r| r.kind == "request_settled")
                .count(),
            3
        );
        assert_eq!(
            run.dispatches
                .iter()
                .filter(|e| matches!(e.kind, EffectKind::Tool(_)))
                .count(),
            limit
        );
        if limit == 8 {
            let actual = json!({"notice":notice,"error":error["error"],
                "request_usage":error["request_usage"],"reason":result.reason,
                "known_generated_tokens":result.usage.known_generated_tokens,
                "unknown_requests":result.usage.unknown_requests});
            let golden: Value =
                serde_json::from_str(include_str!("fixtures/oversized-tool-batch-v1.json"))
                    .unwrap();
            assert_eq!(actual, golden);
        }
    }
}

#[test]
fn batch_limits_and_parse_failures_share_the_consecutive_retry_bound() {
    for offset in 0..2 {
        let mut run = Run::new(config());
        for n in 0..=compaction::TOOL_PARSE_RETRIES {
            if (n + offset) % 2 == 0 {
                run.complete(parse_failure());
            } else {
                run.response(tool_batch(5));
            }
            if n < compaction::TOOL_PARSE_RETRIES {
                assert_eq!(run.request().purpose, RequestPurpose::Work);
            }
        }
        let result = run.finalize();
        assert_eq!(
            result.reason,
            if offset == 0 {
                StopReason::TooManyToolsInOneResponse
            } else {
                StopReason::ToolParseRetryLimit
            }
        );
        assert_eq!(result.usage.known_generated_tokens, 30);
        assert_eq!(result.usage.unknown_requests, 3);
        assert_eq!(result.usage.unknown_reserved_tokens, 3 * 512);
        let errors: Vec<_> = run
            .records
            .iter()
            .filter(|r| r.kind == "model_error")
            .collect();
        assert_eq!(errors.len(), 6);
        for (n, error) in errors.iter().enumerate() {
            assert_eq!(error.data["consecutive_errors"], n + 1);
            assert_eq!(error.data["recovery_allowed"], n < 5);
        }
        assert!(!run.records.iter().any(|r| r.kind == "tool_request"));
    }
}

#[test]
fn accepted_work_resets_batch_retries_and_compaction_retains_the_failure() {
    let mut run = Run::new(config());
    for _ in 0..2 {
        for _ in 0..compaction::TOOL_PARSE_RETRIES {
            run.response(tool_batch(5));
        }
        run.response(json!({"role":"assistant","content":"I will split the batch."}));
    }
    run.until_summary();
    run.response(json!({"role":"assistant","content":"Continue with smaller batches."}));
    assert!(run.request().messages.iter().any(|m| {
        m["content"]
            .as_str()
            .is_some_and(|text| text.contains("model_tool_batch_error"))
    }));
    run.response(finish(json!("Done.")));
    assert_eq!(run.finalize().reason, StopReason::AgentFinished);
}

#[test]
fn oversized_batches_do_not_recover_invalid_completion_or_server_overruns() {
    for case in 0..2 {
        let mut run = Run::new(config());
        let mut response = tool_batch(9);
        if case == 0 {
            response["tool_calls"][0] = call(
                "finish_run",
                json!({"summary":"Do not accept a mixed finish."}),
            );
        }
        run.complete(Outcome::ModelCompleted {
            response: ModelResponse {
                done: true,
                generated_tokens: Some(if case == 0 { 10 } else { 513 }),
                prompt_tokens: None,
                message: response,
            },
            finish_reason: "stop".into(),
        });
        let result = run.finalize();
        assert_eq!(
            result.reason,
            if case == 0 {
                StopReason::InvalidCompletion
            } else {
                StopReason::TokenLimitExceededByServer
            }
        );
        assert!(
            !run.records
                .iter()
                .any(|r| r.kind == "model_error" || r.kind == "tool_request")
        );
        assert_eq!(result.usage.unknown_requests, 0);
    }
}

#[test]
fn invalid_tool_batches_return_errors_without_running_any_call() {
    let mut run = Run::new(config());
    run.response(json!({"role":"assistant","tool_calls":[
        call("exec",json!({"command":"never execute"})),
        call("write_file",json!({"path":"notes.txt","patch":"@@ -1 +1 @@"})),
        call("python",json!({"code":"print(1)"})),
    ]}));
    let request = run.request();
    assert_eq!(request.purpose, RequestPurpose::Work);
    let results: Vec<Value> = request
        .messages
        .iter()
        .filter(|m| m["role"] == "tool")
        .map(|m| serde_json::from_str(m["content"].as_str().unwrap()).unwrap())
        .collect();
    assert_eq!(
        results,
        [
            json!({"error":"Not run because another call in this response was invalid"}),
            json!({"error":"Unexpected or missing tool arguments"}),
            json!({"error":"Tool is unavailable for this request purpose"}),
        ]
    );
    assert!(
        !run.dispatches
            .iter()
            .any(|e| matches!(e.kind, EffectKind::Tool(_)))
    );
    assert!(
        !run.records
            .iter()
            .any(|r| r.kind == "tool_dispatch" || r.kind == "tool_batch_rejected")
    );
    run.response(
        json!({"role":"assistant","tool_calls":[call("exec",json!({"command":"echo fixed"}))]}),
    );
    run.complete(Outcome::Tool(
        json!({"exit_code":0,"stdout":"fixed\n","stderr":"","timed_out":false}),
    ));
    run.response(finish(json!("Corrected the call and checked its output.")));
    assert_eq!(run.finalize().reason, StopReason::AgentFinished);
    assert_eq!(
        run.dispatches
            .iter()
            .filter(|e| matches!(e.kind, EffectKind::Tool(_)))
            .count(),
        1
    );
}

fn notice() -> Value {
    json!({"role":"user","content":"The server rejected your last response because a tool call could not be parsed: invalid character ']' after object key:value pair. None of that response's tools ran. Try again with valid JSON object arguments."})
}
fn is_retry_notice(value: &Value) -> bool {
    value["content"]
        .as_str()
        .is_some_and(|s| s.starts_with(notice()["content"].as_str().unwrap()))
}
fn continue_notice() -> Value {
    json!({"role":"user","content":"Your last response did not call a tool, so the run continues. Continue independently, or call finish_run alone if the task is finished; ordinary prose does not finish the run."})
}
fn parse_failure() -> Outcome {
    Outcome::ModelError(ModelFailure::Parse(
        "error parsing tool call: raw='{\"command\":\"echo ok\"]', err=invalid character ']' after object key:value pair".into(),
    ))
}

#[test]
fn tool_free_responses_are_followed_by_a_continue_notice() {
    let mut run = Run::new(config());
    let empty = json!({"role":"assistant","content":""});
    run.response(empty.clone());
    let request = run.request().clone();
    assert_eq!(
        request.messages[request.messages.len() - 2..],
        [empty, continue_notice()]
    );
    run.response(
        json!({"role":"assistant","tool_calls":[call("exec",json!({"command":"echo ok"}))]}),
    );
    run.complete(Outcome::Tool(
        json!({"exit_code":0,"stdout":"ok\n","stderr":"","timed_out":false}),
    ));
    let request = run.request();
    assert_eq!(request.messages.last().unwrap()["role"], "tool");
    let notices = request.messages.iter().filter(|m| **m == continue_notice());
    assert_eq!(notices.count(), 1);
}

#[test]
fn work_parse_failures_retry_with_a_notice_until_the_consecutive_limit() {
    let mut run = Run::new(config());
    let root = run.request().messages.clone();
    run.complete(parse_failure());
    let retry = run.request().clone();
    assert_eq!(retry.purpose, RequestPurpose::Work);
    assert_eq!(retry.messages[..root.len()], root);
    let retry_notice = retry.messages.last().unwrap();
    assert!(is_retry_notice(retry_notice));
    let record: Value = serde_json::from_str(
        retry_notice["content"]
            .as_str()
            .unwrap()
            .rsplit_once('\n')
            .unwrap()
            .1,
    )
    .unwrap();
    assert_eq!(
        record,
        json!({"schema_version":1,"failed_request_id":"r1","tools_executed":false,
        "complete_raw_arguments":true,"additional_omitted_bytes":0,"raw_arguments":"{\"command\":\"echo ok\"]"})
    );
    assert!(
        run.dispatches
            .iter()
            .all(|e| !matches!(e.kind, EffectKind::Tool(_)))
    );
    // The notice opens the exchange of the response that follows it.
    let prose = json!({"role":"assistant","content":"Retrying with valid arguments."});
    run.response(prose.clone());
    let next = run.request();
    assert_eq!(next.messages[..retry.messages.len()], retry.messages[..]);
    assert_eq!(
        next.messages[retry.messages.len()..],
        [prose, continue_notice()]
    );
    for n in 1..=compaction::TOOL_PARSE_RETRIES + 1 {
        run.complete(parse_failure());
        if n <= compaction::TOOL_PARSE_RETRIES {
            let notices = run.request().messages.iter().filter(|m| is_retry_notice(m));
            assert_eq!(notices.count() as u32, n + 1);
        }
    }
    let result = run.finalize();
    assert_eq!(result.reason, StopReason::ToolParseRetryLimit);
    assert_eq!(result.usage.unknown_requests, 7);
    assert_eq!(result.usage.unknown_reserved_tokens, 7 * 512);
    assert!(!result.usage.usage_complete);
    let errors: Vec<_> = run
        .records
        .iter()
        .filter(|r| r.kind == "model_error")
        .map(|r| {
            (
                r.data["recovery_allowed"].clone(),
                r.data["consecutive_errors"].clone(),
            )
        })
        .collect();
    let expected: Vec<_> = [1, 1, 2, 3, 4, 5, 6]
        .into_iter()
        .map(|streak| (json!(streak <= 5), json!(streak)))
        .collect();
    assert_eq!(errors, expected);
}

#[test]
fn a_retried_exchange_fits_its_tool_results_like_any_other() {
    let results = |retried: bool| {
        let mut run = Run::new(config());
        if retried {
            run.complete(parse_failure());
        }
        run.response(json!({"role":"assistant","tool_calls":[call("exec",json!({"command":"first"})),call("exec",json!({"command":"second"}))]}));
        for _ in 0..2 {
            run.complete(Outcome::Tool(
                json!({"exit_code":0,"stdout":"é".repeat(10000),"stderr":"","timed_out":false}),
            ));
        }
        let request = run.request();
        request
            .messages
            .iter()
            .filter(|m| m["role"] == "tool")
            .cloned()
            .collect::<Vec<_>>()
    };
    assert_eq!(results(true), results(false));
}

/// Steers the context to just below the compaction trigger with tool-free
/// responses, then fails a parse, so that the retry notice crosses the
/// trigger: compaction is planned while the notice waits for its exchange.
/// The engine's own measure of a reply and of a notice is taken at the start,
/// so the steering follows the notice texts. Each failure charges a full call
/// and each request logs the whole conversation, so both budgets are raised.
fn compaction_with_pending_notice() -> Run {
    let mut config = config();
    config.parameters.limits.generated_tokens = 100_000.try_into().unwrap();
    config.parameters.limits.log_bytes = (8 << 20).try_into().unwrap();
    let mut run = Run::new(config);
    // The trigger as the engine rounds it, at the default 75%.
    let trigger = (16384u64 * 75).div_ceil(100);
    let projected = |run: &Run| {
        let request = run.request();
        assert_eq!(request.purpose, RequestPurpose::Work);
        request.context_input_bound + request.maximum_tokens
    };
    let reply = |n: usize, filler: u64| json!({"role":"assistant","content":format!("Exchange {n}: {}", "x".repeat(filler as usize))});
    // What a reply with the longest filler adds, its continue notice included,
    // and what a retry notice adds.
    let before = projected(&run);
    run.response(reply(0, 150));
    let full_reply = projected(&run) - before;
    let before = projected(&run);
    run.complete(parse_failure());
    let notice = projected(&run) - before;
    let overhead = full_reply - 150;
    for n in 1..400 {
        // Tokens left below the trigger. A margin covers the digits of `n`.
        let left = trigger.saturating_sub(projected(&run));
        if left <= notice + 4 || left < overhead + 4 {
            run.complete(parse_failure());
            if run.request().purpose == RequestPurpose::Compaction {
                return run;
            }
        } else {
            // Stop about half a notice short of the trigger.
            let filler = (left - overhead).saturating_sub(notice / 2).min(150);
            run.response(reply(n, filler));
            if run.request().purpose == RequestPurpose::Compaction {
                run.response(json!({"role":"assistant","content":format!("Summary {n}.")}));
            }
        }
    }
    panic!("no compaction while a notice was pending");
}

#[test]
fn a_pending_retry_notice_stays_out_of_the_summary_and_opens_the_next_exchange() {
    let mut run = compaction_with_pending_notice();
    let summary = run.request().clone();
    let transcript = summary.messages[1]["content"].as_str().unwrap();
    // The summary ends with the agent's last older reply, not the notice.
    let last = transcript.rsplit("\n\n[").next().unwrap();
    assert!(last.starts_with("agent]\n"), "{last}");
    let plan = run
        .records
        .iter()
        .rev()
        .find(|r| r.kind == "compaction_planned")
        .unwrap()
        .data
        .clone();
    let pending_notice = plan["before_messages"]
        .as_array()
        .unwrap()
        .last()
        .unwrap()
        .clone();
    assert!(is_retry_notice(&pending_notice));
    run.response(json!({"role":"assistant","content":"Summary: checked results."}));
    let applied = &run
        .records
        .iter()
        .rev()
        .find(|r| r.kind == "compaction_applied")
        .unwrap()
        .data;
    assert_eq!(applied["ordinal"], plan["ordinal"]);
    assert_eq!(
        applied["messages"].as_array().unwrap().last(),
        Some(&pending_notice)
    );
    let work = run.request().clone();
    assert_eq!(work.purpose, RequestPurpose::Work);
    assert_eq!(work.messages.last(), Some(&pending_notice));
    run.response(json!({"role":"assistant","content":"Retried after compaction."}));
    assert_eq!(
        run.request().messages[..work.messages.len()],
        work.messages[..]
    );

    // A retried summary leaves the pending notice where it was and adds none,
    // so the next work request is the same as without the retry.
    let mut run = compaction_with_pending_notice();
    let summary = run.request().clone();
    run.complete(parse_failure());
    assert_eq!(run.request().messages, summary.messages);
    run.response(json!({"role":"assistant","content":"Summary: checked results."}));
    assert_eq!(run.request().messages, work.messages);
}

#[test]
fn summary_parse_failures_plan_the_same_compaction_again_until_the_consecutive_limit() {
    let plans = |run: &Run| {
        run.records
            .iter()
            .filter(|r| r.kind == "compaction_planned")
            .map(|r| r.data.clone())
            .collect::<Vec<_>>()
    };
    let mut run = Run::new(config());
    run.until_summary();
    let summary = run.request().clone();
    run.complete(parse_failure());
    let retry = run.request().clone();
    assert_eq!(retry.purpose, RequestPurpose::Compaction);
    assert_eq!(retry.messages, summary.messages);
    let [first, again] = &plans(&run)[..] else {
        panic!("the retry plans the compaction once more")
    };
    assert_eq!(again["ordinal"], first["ordinal"]);
    assert_eq!(again["before_messages"], first["before_messages"]);
    run.response(json!({"role":"assistant","content":"Summary: checked results."}));
    let applied = &run
        .records
        .iter()
        .rev()
        .find(|r| r.kind == "compaction_applied")
        .unwrap()
        .data;
    assert_eq!(applied["ordinal"], first["ordinal"]);
    let work = run.request();
    assert_eq!(work.purpose, RequestPurpose::Work);
    assert!(!work.messages.iter().any(is_retry_notice));

    // Summaries stop after as many consecutive failures as work requests.
    let mut run = Run::new(config());
    run.until_summary();
    for _ in 0..=compaction::TOOL_PARSE_RETRIES {
        assert_eq!(run.request().purpose, RequestPurpose::Compaction);
        run.complete(parse_failure());
    }
    let result = run.finalize();
    assert_eq!(result.reason, StopReason::ToolParseRetryLimit);
    assert_eq!(result.usage.unknown_requests, 6);
    let allowed: Vec<_> = run
        .records
        .iter()
        .filter(|r| r.kind == "model_error")
        .map(|r| r.data["recovery_allowed"].clone())
        .collect();
    assert_eq!(allowed, [vec![json!(true); 5], vec![json!(false)]].concat());
    assert_eq!(plans(&run).len(), 6);
    assert!(
        plans(&run)
            .iter()
            .all(|plan| plan["ordinal"] == plans(&run)[0]["ordinal"])
    );
}

#[test]
fn summary_requests_carry_the_older_conversation_as_text_without_thinking_or_tools() {
    let mut run = Run::new(config());
    // A prose reply is followed by a continue notice, which opens the next
    // exchange.
    run.response(json!({"role":"assistant","thinking":"hidden plan","content":"Looking around."}));
    for n in 1..20 {
        if run.request().purpose == RequestPurpose::Compaction {
            break;
        }
        run.response(
            json!({"role":"assistant","thinking":format!("hidden plan {n} {}", "y".repeat(1500)),
            "tool_calls":[call("exec",json!({"command":format!("echo \"step {n}\"")}))]}),
        );
        run.complete(Outcome::Tool(
            json!({"exit_code":0,"stdout":format!("step {n}\n"),"stderr":"","timed_out":false}),
        ));
    }
    let request = run.request().clone();
    assert_eq!(request.purpose, RequestPurpose::Compaction);
    assert!(request.tools.is_empty());
    let [system, transcript] = &request.messages[..] else {
        panic!("a summary request is one transcript")
    };
    assert_eq!(
        *system,
        json!({"role":"system","content":compaction::SUMMARY_SYSTEM})
    );
    assert_eq!(transcript.as_object().unwrap().len(), 2);
    let text = transcript["content"].as_str().unwrap();
    assert!(!text.contains("hidden plan"));
    assert!(!text.contains(&run.config.protocol) && !text.contains(&run.config.inventory));
    let plan = &run
        .records
        .iter()
        .find(|r| r.kind == "compaction_planned")
        .unwrap()
        .data;
    let before = plan["before_messages"].as_array().unwrap();
    let result = before.iter().find(|m| m["role"] == "tool").unwrap();
    let opening = format!(
        "The agent's task:\n{}\n\nThe older conversation, oldest first:\n\n[agent]\nLooking around.\n\n[controller]\n{}\n\n[agent calls exec]\n{{\"command\":\"echo \\\"step 1\\\"\"}}\n\n[exec result]\n{}\n\n[agent calls exec]\n",
        run.config.prompt,
        continue_notice()["content"].as_str().unwrap(),
        result["content"].as_str().unwrap()
    );
    assert!(text.starts_with(&opening), "{text}");

    // The next summary carries the previous one in the message that replaced
    // it.
    run.response(json!({"role":"assistant","content":"Summary one."}));
    for n in 20..40 {
        if run.request().purpose == RequestPurpose::Compaction {
            break;
        }
        run.response(
            json!({"role":"assistant","content":format!("Exchange {n}: {}", "x".repeat(1500))}),
        );
    }
    let request = run.request();
    assert_eq!(request.purpose, RequestPurpose::Compaction);
    let text = request.messages[1]["content"].as_str().unwrap();
    assert!(text.starts_with(&format!(
        "The agent's task:\n{}\n\nDerived memory from earlier exchanges; retain uncertainty and verify claims:\nSummary one.\n\nThe older conversation, oldest first:\n\n",
        run.config.prompt
    )));
    assert!(text.ends_with(&format!("\n\n{}", run.config.settings.instructions)));
}

#[test]
fn without_retained_exchanges_a_summary_extends_the_measured_work_prefix() {
    let mut config = config();
    config.settings.recent_exchanges = 0;
    let mut run = Run::new(config);
    let work = run.request().clone();
    let reply = json!({"role":"assistant","thinking":"plan","content":"tiny"});
    run.complete(Outcome::ModelCompleted {
        response: ModelResponse {
            done: true,
            generated_tokens: Some(10),
            prompt_tokens: Some(12000),
            message: reply.clone(),
        },
        finish_reason: "stop".into(),
    });
    let summary = run.request();
    assert_eq!(summary.purpose, RequestPurpose::Compaction);
    let instructions = json!({"role":"user","content":run.config.settings.instructions});
    assert_eq!(
        summary.messages,
        [work.messages, vec![reply, instructions]].concat()
    );
    let plan = &run
        .records
        .iter()
        .find(|r| r.kind == "compaction_planned")
        .unwrap()
        .data;
    assert_eq!(
        plan["summary_estimate_basis"],
        "server_usage_plus_new_bytes"
    );
}

#[test]
fn finish_receipt_races_preserve_cancellation_and_failed_cleanup_evidence() {
    for cause in 0..4 {
        let mut run = Run::new(config());
        run.response(finish(json!("done")));
        run.complete(Outcome::WorkspaceCaptured(WorkspaceSnapshot {
            workspace: run.config.initial_workspace.clone(),
            files: Default::default(),
        }));
        let publication = run.dispatch();
        match cause {
            0 => run.input(Input::Cancel),
            1 => {
                run.now = publication.deadline_ms;
                run.input(Input::Tick);
            }
            2 => {
                run.now = run.config.parameters.limits.wall_seconds.get() * 1000;
                run.input(Input::Tick);
            }
            _ => {}
        }
        run.input(Input::PublicationCommitted {
            effect_id: publication.id,
        });
        if cause == 3 {
            run.complete(Outcome::Cleaned(vec!["cleanup failed".into()]));
        }
        let result = run.finalize();
        assert_eq!(
            result.reason,
            match cause {
                0 => StopReason::Interrupted,
                1 => StopReason::InfrastructureFailure,
                2 => StopReason::WallLimit,
                _ => StopReason::AgentFinished,
            }
        );
        assert!(
            result.last_capture.is_some(),
            "late receipt remains evidence"
        );
        if cause == 3 {
            assert!(matches!(result.cleanup, CleanupOutcome::Failed { .. }));
        }
        assert_eq!(result.model_calls, 1);
    }
}

#[test]
fn fitting_summary_still_must_reduce_input_on_the_same_estimation_basis() {
    let mut config = config();
    config.settings.recent_exchanges = 0;
    let mut run = Run::new(config);
    run.complete(Outcome::ModelCompleted {
        response: ModelResponse {
            done: true,
            generated_tokens: Some(10),
            prompt_tokens: Some(12000),
            message: json!({"role":"assistant","content":"tiny"}),
        },
        finish_reason: "stop".into(),
    });
    assert_eq!(run.request().purpose, RequestPurpose::Compaction);
    run.response(json!({"role":"assistant","content":"This summary is larger than the original tiny exchange."}));
    assert_eq!(run.finalize().reason, StopReason::CompactionNoProgress);
    assert!(!run.records.iter().any(|r| r.kind == "compaction_applied"));
}

#[test]
fn invalid_summary_fit_never_dispatches_a_maintenance_request() {
    let mut config = config();
    config.settings.recent_exchanges = 0;
    let mut run = Run::new(config);
    run.response(json!({"role":"assistant","content":"x".repeat(20000)}));
    assert_eq!(run.finalize().reason, StopReason::ContextLimit);
    assert_eq!(run.controller.result().unwrap().model_calls, 1);
    assert!(run.records.iter().any(|r| r.kind == "compaction_rejected"
        && r.data["detail"] == "summary request cannot fit with its allowance and safety margin"));
}

#[test]
fn completion_requires_explicit_normal_termination_metadata() {
    for reason in [None, Some("length"), Some("unknown")] {
        let mut run = Run::new(config());
        let response = ModelResponse {
            done: true,
            generated_tokens: Some(10),
            prompt_tokens: None,
            message: finish(json!("done")),
        };
        let outcome = match reason {
            Some(reason) => Outcome::ModelCompleted {
                response,
                finish_reason: reason.into(),
            },
            None => Outcome::Model(response),
        };
        run.complete(outcome);
        assert_eq!(run.finalize().reason, StopReason::InvalidCompletion);
    }
}

fn continue_to_limit_notice() -> Value {
    json!({"role":"user","content":"Your last response did not call a tool, so the run continues. Continue independently; the run ends when its time or token budget runs out."})
}

#[test]
fn without_finish_run_a_run_continues_until_its_budget_runs_out() {
    let mut config = config();
    config.settings.allow_finish_run = false;
    config.parameters.limits.generated_tokens = 40.try_into().unwrap();
    let mut run = Run::new(config);
    let names: Vec<&str> = run
        .request()
        .tools
        .iter()
        .map(|t| t["function"]["name"].as_str().unwrap())
        .collect();
    assert_eq!(names, ["exec", "read_file", "write_file"]);
    // finish_run is then an ordinary unavailable tool. Even beside a valid
    // call it doesn't stop the run, and nothing runs.
    run.response(json!({"role":"assistant","tool_calls":[
        call("exec",json!({"command":"never execute"})),
        call("finish_run",json!({"summary":"Done."})),
    ]}));
    let results: Vec<Value> = run
        .request()
        .messages
        .iter()
        .filter(|m| m["role"] == "tool")
        .map(|m| serde_json::from_str(m["content"].as_str().unwrap()).unwrap())
        .collect();
    assert_eq!(
        results,
        [
            json!({"error":"Not run because another call in this response was invalid"}),
            json!({"error":"Tool is unavailable for this request purpose"}),
        ]
    );
    assert!(
        !run.dispatches
            .iter()
            .any(|e| matches!(e.kind, EffectKind::Tool(_)))
    );
    assert!(
        !run.records
            .iter()
            .any(|r| r.kind == "completion_declared" || r.kind == "tool_batch_rejected")
    );
    let prose = json!({"role":"assistant","content":"I am done."});
    run.response(prose.clone());
    let messages = run.request().messages.clone();
    assert_eq!(
        messages[messages.len() - 2..],
        [prose, continue_to_limit_notice()]
    );
    run.response(json!({"role":"assistant","content":"Still done."}));
    run.response(json!({"role":"assistant","content":"Nothing more."}));
    let result = run.finalize();
    assert_eq!(result.reason, StopReason::TokenLimit);
    assert_eq!(result.usage.known_generated_tokens, 40);
    assert!(run.records.iter().any(|r| r.kind == "workspace_captured"));
}

fn tool_call_summary() -> Value {
    json!({"role":"assistant","content":"","tool_calls":[{"function":{"name":"exec","arguments":{"command":"ls -lh random_walk.png"}}}]})
}

#[test]
fn tool_call_summaries_plan_the_same_compaction_again_until_the_consecutive_limit() {
    let plans = |run: &Run| {
        run.records
            .iter()
            .filter(|r| r.kind == "compaction_planned")
            .map(|r| r.data.clone())
            .collect::<Vec<_>>()
    };
    let errors = |run: &Run| {
        run.records
            .iter()
            .filter(|r| r.kind == "model_error")
            .map(|r| r.data.clone())
            .collect::<Vec<_>>()
    };
    let mut run = Run::new(config());
    for n in 0..20 {
        if run.request().purpose == RequestPurpose::Compaction {
            break;
        }
        run.measured(
            json!({"role":"assistant","content":format!("Exchange {n}: {}", "x".repeat(3000))}),
        );
    }
    let summary = run.request().clone();
    assert_eq!(summary.purpose, RequestPurpose::Compaction);
    run.measured(tool_call_summary());
    // The settled attempt is charged its known usage, not an allowance, and
    // the failure is not a tool parse error.
    let error = errors(&run).pop().unwrap();
    assert_eq!(error["error"]["kind"], "summary_tools");
    assert_eq!(error["recovery_allowed"], true);
    assert_eq!(error["token_budget_charge"], 0);
    assert_eq!(error["consecutive_errors"], 1);
    assert_eq!(error["tool_parse_errors"], 0);
    assert!(
        run.records
            .iter()
            .filter(|r| r.kind == "request_settled")
            .all(|r| r.data["usage"]["status"] == "known")
    );
    let retry = run.request().clone();
    assert_eq!(retry.purpose, RequestPurpose::Compaction);
    assert_eq!(retry.messages, summary.messages);
    let [first, again] = &plans(&run)[..] else {
        panic!("the retry plans the compaction once more")
    };
    assert_eq!(again["ordinal"], first["ordinal"]);
    assert_eq!(again["before_messages"], first["before_messages"]);
    // The attempt leaves the measured context alone, so the retry is planned
    // from the basis the first attempt had.
    assert_eq!(first["estimate_basis"], "server_usage_plus_new_bytes");
    for field in [
        "estimate_basis",
        "input_bound",
        "summary_estimate_basis",
        "summary_input_bound",
    ] {
        assert_eq!(again[field], first[field], "{field}");
    }
    run.response(json!({"role":"assistant","content":"Summary: checked results."}));
    let applied = &run
        .records
        .iter()
        .rev()
        .find(|r| r.kind == "compaction_applied")
        .unwrap()
        .data;
    assert_eq!(applied["ordinal"], first["ordinal"]);
    let work = run.request();
    assert_eq!(work.purpose, RequestPurpose::Work);
    assert!(!work.messages.iter().any(is_retry_notice));
    // An accepted summary ends the streak: a work request's parse failure
    // right after it, and the next compaction's failure, each open a new one.
    run.complete(parse_failure());
    let error = errors(&run).pop().unwrap();
    assert_eq!(error["error"]["kind"], "parse");
    assert_eq!(error["consecutive_errors"], 1);
    assert_eq!(error["recovery_allowed"], true);
    run.until_summary();
    run.response(tool_call_summary());
    let error = errors(&run).pop().unwrap();
    assert_eq!(error["consecutive_errors"], 1);
    assert_eq!(error["recovery_allowed"], true);
    assert_eq!(run.request().purpose, RequestPurpose::Compaction);

    // Unparseable and tool-call summaries share one streak, and a sixth
    // consecutive failure stops the run with the last failure's reason.
    let mut run = Run::new(config());
    run.until_summary();
    for n in 0..=compaction::TOOL_PARSE_RETRIES {
        assert_eq!(run.request().purpose, RequestPurpose::Compaction);
        if n % 2 == 0 {
            run.complete(parse_failure());
        } else {
            run.response(tool_call_summary());
        }
    }
    let result = run.finalize();
    assert_eq!(result.reason, StopReason::CompactionFailed);
    assert_eq!(result.usage.unknown_requests, 3);
    let errors = errors(&run);
    assert_eq!(
        errors
            .iter()
            .map(|e| e["recovery_allowed"].clone())
            .collect::<Vec<_>>(),
        [vec![json!(true); 5], vec![json!(false)]].concat()
    );
    assert_eq!(
        errors
            .iter()
            .map(|e| e["consecutive_errors"].clone())
            .collect::<Vec<_>>(),
        (1..=6).map(|n| json!(n)).collect::<Vec<_>>()
    );
    assert_eq!(
        errors
            .iter()
            .map(|e| e["error"]["kind"].clone())
            .collect::<Vec<_>>(),
        ["parse", "summary_tools"].repeat(3)
    );
    assert_eq!(plans(&run).len(), 6);
    assert!(
        plans(&run)
            .iter()
            .all(|plan| plan["ordinal"] == plans(&run)[0]["ordinal"])
    );
}

#[test]
fn a_delayed_publication_is_recorded_and_changes_nothing() {
    let mut run = Run::new(config());
    let request = run.request().clone();
    let records = run.records.len();
    run.input(Input::PublicationDelayed {
        waited_ms: 6_200,
        events: 3,
        bytes: 47_827,
    });
    let delayed: Vec<&Record> = run
        .records
        .iter()
        .filter(|r| r.kind == "publication_delayed")
        .collect();
    assert_eq!(delayed.len(), 1);
    assert_eq!(
        delayed[0].data,
        json!({"waited_ms": 6200, "events": 3, "bytes": 47827})
    );
    assert_eq!(run.records.len(), records + 1);
    // The same request is still pending, and the run goes on as before.
    assert_eq!(run.request(), &request);
    run.response(
        json!({"role":"assistant","tool_calls":[call("exec",json!({"command":"echo ok"}))]}),
    );
    run.complete(Outcome::Tool(
        json!({"exit_code":0,"stdout":"ok\n","stderr":"","timed_out":false}),
    ));
    assert_eq!(run.request().purpose, RequestPurpose::Work);
}

#[test]
fn a_read_of_base64_reaches_the_model_as_markers_and_the_archive_whole() {
    let png = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mNk+M9QDwADhgGAWjR9awAAAABJRU5ErkJggg==";
    let page = format!(
        "<h1>Gallery</h1>\n<img src=\"data:image/png;base64,{}\">\n<p>Made with Pillow.</p>\n",
        png.repeat(60)
    );
    let mut run = Run::new(config());
    run.response(json!({"role":"assistant","tool_calls":[call("read_file", json!({"path": "/work/gallery.html"}))]}));
    run.complete(Outcome::Tool(
        json!({"content": page, "offset_bytes": 0, "truncated": true}),
    ));
    let request = run.request().clone();
    let message = request.messages.last().unwrap();
    assert_eq!(message["role"], "tool");
    let content = message["content"].as_str().unwrap();
    // The markup and the note, with the image as a marker.
    assert!(content.contains("<h1>Gallery</h1>"), "{content}");
    assert!(content.contains("Made with Pillow."), "{content}");
    assert!(content.contains("replaced by markers"), "{content}");
    assert!(!content.contains(png), "{content}");
    assert!(content.len() < 1024, "{}", content.len());
    // The record keeps the whole slice as the unabridged result.
    let record = &run
        .records
        .iter()
        .rev()
        .find(|r| r.kind == "tool_result")
        .unwrap()
        .data;
    assert_eq!(record["result"]["base64"]["withheld_bytes"], png.len() * 60);
    assert_eq!(record["result"]["base64"]["slice_bytes"], page.len());
    assert_eq!(record["unabridged_result"]["content"], page);
    assert_eq!(run.request().purpose, RequestPurpose::Work);
}

#[test]
fn counted_parse_errors_enforce_the_admitted_work_and_summary_allowances() {
    for purpose in [RequestPurpose::Work, RequestPurpose::Compaction] {
        for excess in [0, 1] {
            let mut run = Run::new(config());
            if purpose == RequestPurpose::Compaction {
                run.until_summary();
            }
            let request = run.request().clone();
            assert_eq!(request.purpose, purpose);
            let previous_tokens: u64 = run
                .records
                .iter()
                .filter(|r| r.kind == "request_settled")
                .map(|r| r.data["usage"]["generated_tokens"].as_u64().unwrap())
                .sum();
            let generated_tokens = request.maximum_tokens + excess;
            // Isolate the per-request bound from the total run allocation.
            assert!(previous_tokens + generated_tokens < 10000);
            run.complete(Outcome::ModelParseError {
                detail: "error parsing tool call: invalid JSON".into(),
                generated_tokens,
            });
            let record = run
                .records
                .iter()
                .find(|r| r.kind == "model_error")
                .unwrap();
            assert_eq!(record.data["recovery_allowed"], excess == 0);
            assert_eq!(record.data["token_budget_charge"], generated_tokens);
            assert_eq!(
                record.data["request_usage"],
                json!({"status":"known","generated_tokens":generated_tokens})
            );
            if excess == 0 {
                // An exact-cap failure can still be corrected by another call.
                assert_eq!(run.request().purpose, purpose);
                run.input(Input::Cancel);
            }
            let result = run.finalize();
            assert_eq!(
                result.reason,
                if excess == 0 {
                    StopReason::Interrupted
                } else {
                    StopReason::TokenLimitExceededByServer
                }
            );
            assert_eq!(
                result.usage.known_generated_tokens,
                previous_tokens + generated_tokens
            );
            assert_eq!(result.usage.unknown_requests, 0);
            assert!(
                run.dispatches
                    .iter()
                    .all(|e| !matches!(e.kind, EffectKind::Tool(_)))
            );
            assert_eq!(
                run.records
                    .iter()
                    .filter(|r| r.kind == "model_error")
                    .count(),
                1
            );
        }
    }
}

#[test]
fn counted_parse_errors_preserve_limits_overflow_and_cancellation_settlement() {
    let error = |generated_tokens| Outcome::ModelParseError {
        detail: "error parsing tool call: invalid JSON".into(),
        generated_tokens,
    };
    let mut over = Run::new(config());
    over.complete(error(10001));
    let record = over
        .records
        .iter()
        .find(|r| r.kind == "model_error")
        .unwrap();
    assert_eq!(record.data["recovery_allowed"], false);
    let result = over.finalize();
    assert_eq!(result.reason, StopReason::TokenLimitExceededByServer);
    assert_eq!(result.usage.known_generated_tokens, 10001);
    assert_eq!(result.usage.unknown_requests, 0);
    assert!(
        !over
            .dispatches
            .iter()
            .any(|e| matches!(e.kind, EffectKind::Tool(_)))
    );

    let mut overflow = Run::new(config());
    overflow.response(json!({"role":"assistant","content":"first"}));
    let reserved = overflow.request().maximum_tokens;
    overflow.complete(error(u64::MAX));
    let result = overflow.finalize();
    assert_eq!(result.reason, StopReason::TokenLimitExceededByServer);
    assert_eq!(result.usage.known_generated_tokens, 10);
    assert_eq!(result.usage.unknown_reserved_tokens, reserved);
    assert_eq!(result.usage.unknown_requests, 1);

    let mut late = Run::new(config());
    let reserved = late.request().maximum_tokens;
    let effect = late.dispatch();
    late.input(Input::Cancel);
    assert!(
        late.controller
            .advance(
                late.now,
                Input::Complete {
                    effect_id: effect.id,
                    outcome: error(405),
                }
            )
            .is_err()
    );
    late.collect();
    let result = late.finalize();
    assert_eq!(result.reason, StopReason::Interrupted);
    assert_eq!(result.usage.known_generated_tokens, 0);
    assert_eq!(result.usage.unknown_reserved_tokens, reserved);
    assert_eq!(
        late.records
            .iter()
            .filter(|r| r.kind == "request_settled")
            .count(),
        1
    );
}

#[test]
fn tool_calls_finish_reason_accepts_finish_run_and_retries_tool_summaries() {
    let mut cfg = config();
    cfg.settings.trigger_percent = 30;
    cfg.settings.recent_exchanges = 1;
    let mut run = Run::new(cfg);
    // Two work calls to populate an older exchange and trigger compaction.
    run.complete(Outcome::ModelCompleted {
        response: ModelResponse {
            message: json!({"role":"assistant","tool_calls":[{"function":{"name":"exec","arguments":{"command":"echo a"}}}]}),
            done: true,
            generated_tokens: Some(16),
            prompt_tokens: Some(600),
        },
        finish_reason: "tool_calls".into(),
    });
    run.complete(Outcome::Tool(json!({"exit_code":0,"stdout":"a\n"})));
    run.complete(Outcome::ModelCompleted {
        response: ModelResponse {
            message: json!({"role":"assistant","tool_calls":[{"function":{"name":"exec","arguments":{"command":"echo b"}}}]}),
            done: true,
            generated_tokens: Some(16),
            prompt_tokens: Some(6_000),
        },
        finish_reason: "tool_calls".into(),
    });
    run.complete(Outcome::Tool(json!({"exit_code":0,"stdout":"b\n"})));
    // Summary request: Strata returns finish_reason="tool_calls" when a summary emits a tool call.
    assert_eq!(run.request().purpose, RequestPurpose::Compaction);
    run.complete(Outcome::ModelCompleted {
        response: ModelResponse {
            message: json!({"role":"assistant","tool_calls":[{"function":{"name":"exec","arguments":{"command":"ls"}}}]}),
            done: true,
            generated_tokens: Some(20),
            prompt_tokens: Some(800),
        },
        finish_reason: "tool_calls".into(),
    });
    // Retries compaction cleanly instead of aborting as CompactionFailed.
    assert_eq!(run.request().purpose, RequestPurpose::Compaction);
    run.complete(Outcome::ModelCompleted {
        response: ModelResponse {
            message: json!({"role":"assistant","content":"Ran echo a; continuing."}),
            done: true,
            generated_tokens: Some(16),
            prompt_tokens: Some(800),
        },
        finish_reason: "stop".into(),
    });
    // Work request: finish_run with finish_reason="tool_calls" completes normally.
    assert_eq!(run.request().purpose, RequestPurpose::Work);
    run.complete(Outcome::ModelCompleted {
        response: ModelResponse {
            message: json!({"role":"assistant","tool_calls":[{"function":{"name":"finish_run","arguments":{"summary":"Done."}}}]}),
            done: true,
            generated_tokens: Some(16),
            prompt_tokens: Some(1_000),
        },
        finish_reason: "tool_calls".into(),
    });
    let result = run.finalize();
    assert_eq!(result.reason, StopReason::AgentFinished);
}
