use playtime_core::{RequestPurpose, RunId, RunMode, Sha256Digest, StopReason};
use playtime_engine::{
    chat::*,
    compaction::CompactionSettings,
    simulation::{Scenario, SequentialIds},
    *,
};
use serde_json::{Value, json};

fn config() -> ConversationConfig {
    let fixture: Scenario =
        serde_json::from_str(include_str!("fixtures/two-session.json")).unwrap();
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
        instructions: "Keep the API stable. Answer normally when done.".into(),
        inventory: "Owned workshop, no network.".into(),
        compaction: CompactionSettings {
            allow_finish_run: false,
            summary_tokens: 256.try_into().unwrap(),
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
        Self::new_with_images(config, previous, input, Vec::new(), now)
    }

    fn new_with_images(
        config: ConversationConfig,
        previous: Option<ConversationCheckpoint>,
        input: &str,
        images: Vec<ImageAttachment>,
        now: u64,
    ) -> Self {
        let run_id = RunId::new(format!("turn-{now}")).unwrap();
        let controller = Controller::chat(
            config,
            ConversationTurn::new(input.into(), previous).with_images(images),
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
            panic!("expected model")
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
        assert!(self.controller.conversation_checkpoint().is_none());
        assert!(matches!(
            self.controller.pending().unwrap().kind,
            EffectKind::Cleanup
        ));
        self.complete(Outcome::Cleaned(Vec::new()));
        self.controller.conversation_checkpoint().unwrap()
    }
}

#[test]
fn final_reply_cleans_up_then_follow_up_gets_history_and_fresh_limits() {
    let config = config();
    let mut first = Chat::new(config.clone(), None, "Fix the parser.", 0);
    let first_id = first.request().request_id.clone();
    first.response(json!({"role":"assistant", "tool_calls":[{"function":{"name":"exec", "arguments":{"command":"test-parser"}}}]}), "tool_calls");
    first.complete(Outcome::Tool(
        json!({"exit_code":1,"stderr":"missing delimiter"}),
    ));
    let saved = first.final_reply("The failing parser test needs a delimiter fix.");
    assert_eq!(saved.history.exchanges.len(), 2);
    assert_eq!(
        saved.history.exchanges[0].failures.records[0]["result"]["exit_code"],
        1
    );
    config.validate_checkpoint(&saved).unwrap();
    let saved: ConversationCheckpoint =
        serde_json::from_slice(&serde_json::to_vec(&saved).unwrap()).unwrap();
    let next_sequence = saved.next_sequence;
    let next_request = saved.next_request;
    let mut next = Chat::new(
        config.clone(),
        Some(saved),
        "Fix that while preserving error messages.",
        1_000_000,
    );
    assert_eq!(next.records[0].sequence, next_sequence);
    assert_ne!(next.request().request_id, first_id);
    assert_eq!(
        next.request().request_id,
        SequentialIds.request(next_request)
    );
    assert_eq!(next.controller.usage().budget_charged_tokens(), 0);
    assert!(next.controller.pending().unwrap().deadline_ms > 1_000_000);
    let messages = &next.request().messages;
    assert_eq!(messages[1]["content"], "Fix the parser.");
    assert_eq!(
        messages.last().unwrap()["content"],
        "Fix that while preserving error messages."
    );
    assert!(messages.iter().any(
        |m| m["role"] == "tool" && m["content"].as_str().unwrap().contains("missing delimiter")
    ));
    let saved = next.final_reply("Fixed; the parser tests pass.");
    config.validate_checkpoint(&saved).unwrap();
    assert!(next.records.iter().all(|r| !matches!(
        r.kind.as_str(),
        "controller_checkpoint" | "workspace_captured"
    )));
    assert!(next.controller.result().unwrap().last_capture.is_none());
}

#[test]
fn a_follow_up_can_compact_the_saved_prefix_without_summarizing_new_input() {
    let mut config = config();
    config.compaction.trigger_percent = 60;
    config.compaction.recent_exchanges = 0;
    let mut first = Chat::new(config.clone(), None, "Investigate the parser.", 0);
    let saved = first.final_reply(&"checked details ".repeat(600));
    let mut next = Chat::new(config.clone(), Some(saved), "Now fix the bug.", 1_000_000);
    assert_eq!(next.request().purpose, RequestPurpose::Compaction);
    assert!(
        !serde_json::to_string(&next.request().messages)
            .unwrap()
            .contains("Now fix the bug.")
    );
    next.response(
        json!({"role":"assistant", "content":"The parser rejects the missing delimiter."}),
        "stop",
    );
    assert_eq!(next.request().purpose, RequestPurpose::Work);
    assert_eq!(
        next.request().messages.last().unwrap()["content"],
        "Now fix the bug."
    );
    let saved = next.final_reply("Fixed and checked.");
    assert_eq!(saved.history.compactions, 1);
    assert!(saved.history.summary.is_some());
    config.validate_checkpoint(&saved).unwrap();
}

#[test]
fn earlier_follow_up_constraints_are_included_when_they_eventually_compact() {
    let mut config = config();
    config.execution.limits.context_tokens = 32768.try_into().unwrap();
    config.compaction.recent_exchanges = 1;
    let mut first = Chat::new(config.clone(), None, "Investigate.", 0);
    let saved = first.final_reply(&"a".repeat(5000));
    let mut second = Chat::new(
        config.clone(),
        Some(saved),
        "Keep all error strings unchanged.",
        100_000,
    );
    assert_eq!(second.request().purpose, RequestPurpose::Work);
    let saved = second.final_reply(&"b".repeat(5000));
    let mut third = Chat::new(config.clone(), Some(saved), "Check the callers.", 200_000);
    assert_eq!(third.request().purpose, RequestPurpose::Work);
    let saved = third.final_reply(&"c".repeat(14000));
    let mut fourth = Chat::new(config.clone(), Some(saved), "Now finish the fix.", 300_000);
    assert_eq!(fourth.request().purpose, RequestPurpose::Compaction);
    let transcript = fourth.request().messages[1]["content"].as_str().unwrap();
    assert!(transcript.contains("[user or controller notice]\nKeep all error strings unchanged."));
    assert!(!transcript.contains("Now finish the fix."));
    fourth.response(
        json!({"role":"assistant", "content":"Preserve all existing error strings."}),
        "stop",
    );
    assert_eq!(fourth.request().purpose, RequestPurpose::Work);
    config
        .validate_checkpoint(&fourth.final_reply("Fixed; error strings are unchanged."))
        .unwrap();
}

#[test]
fn partial_or_empty_replies_and_uncertain_cleanup_are_not_resumable() {
    for (message, finish, reason, repeat) in [
        (
            json!({"role":"assistant", "content":"partial"}),
            "length",
            StopReason::IncompleteModelResponse,
            3,
        ),
        (
            json!({"role":"assistant", "content":""}),
            "stop",
            StopReason::InvalidCompletion,
            1,
        ),
        (
            json!({"role":"assistant", "tool_calls":[{"function":{"name":"exec", "arguments":{"command":"must-not-run"}}}]}),
            "length",
            StopReason::IncompleteModelResponse,
            3,
        ),
    ] {
        let mut chat = Chat::new(config(), None, "Fix it.", 0);
        for attempt in 0..repeat {
            chat.response(message.clone(), finish);
            if attempt + 1 < repeat {
                // Bounded length-truncation recovery never executes partial tool calls
                // and asks the model for a smaller/concise response.
                assert_eq!(chat.controller.terminal_decision(), None);
                assert!(matches!(
                    chat.controller.pending().unwrap().kind,
                    EffectKind::Model(_)
                ));
                let last_user = chat
                    .request()
                    .messages
                    .last()
                    .and_then(|m| m["content"].as_str())
                    .unwrap_or("");
                assert!(last_user.contains("per-call token limit (`length`)"));
            }
        }
        assert_eq!(chat.controller.terminal_decision(), Some(reason));
        assert!(matches!(
            chat.controller.pending().unwrap().kind,
            EffectKind::Cleanup
        ));
        chat.complete(Outcome::Cleaned(vec![]));
        assert!(chat.controller.conversation_checkpoint().is_none());
        assert_eq!(
            chat.controller.usage().known_generated_tokens(),
            10 * repeat as u64
        );
    }
    let mut chat = Chat::new(config(), None, "Fix it.", 0);
    chat.response(json!({"role":"assistant", "content":"Done."}), "stop");
    chat.complete(Outcome::Cleaned(vec!["process still running".into()]));
    assert!(chat.controller.conversation_checkpoint().is_none());
}

#[test]
fn length_truncated_response_recovers_via_bounded_nudge_without_running_partial_tools() {
    let mut chat = Chat::new(config(), None, "Write report.", 0);
    // Truncated tool call must be discarded, never executed.
    chat.response(
        json!({"role":"assistant", "tool_calls":[{"id":"t1","function":{"name":"exec", "arguments":{"command":"must-not-run"}}}]}),
        "length",
    );
    assert_eq!(chat.controller.terminal_decision(), None);
    assert!(matches!(
        chat.controller.pending().unwrap().kind,
        EffectKind::Model(_)
    ));
    assert!(
        chat.records
            .iter()
            .any(|r| r.kind == "incomplete_response_nudge")
    );
    let checkpoint = chat.final_reply("Recovered with a concise answer.");
    config().validate_checkpoint(&checkpoint).unwrap();
}

#[test]
fn interruption_keeps_unknown_usage_and_never_exports_pending_tools() {
    let mut chat = Chat::new(config(), None, "Fix it.", 0);
    let effect_id = chat.controller.pending().unwrap().id;
    chat.input(Input::Dispatched { effect_id });
    chat.input(Input::Cancel);
    chat.complete(Outcome::Cleaned(vec![]));
    assert_eq!(
        chat.controller.result().unwrap().reason,
        StopReason::Interrupted
    );
    assert_eq!(chat.controller.usage().unknown_requests(), 1);
    assert!(chat.controller.conversation_checkpoint().is_none());
}

#[test]
fn resume_rejects_configuration_changes_and_incomplete_saved_exchanges() {
    let config = config();
    let mut chat = Chat::new(config.clone(), None, "Fix it.", 0);
    let saved = chat.final_reply("Done.");
    let mut changed = config.clone();
    changed.model = Sha256Digest::new("3".repeat(64)).unwrap();
    assert!(changed.validate_checkpoint(&saved).is_err());
    changed = config.clone();
    changed.execution.limits.generated_tokens = 4000.try_into().unwrap();
    assert!(changed.validate_checkpoint(&saved).is_err());
    changed = config.clone();
    changed.mode = RunMode::LiveSmoke;
    assert!(changed.validate().is_err());
    changed.execution.tool_policy = ToolPolicy::ConfirmedExternal {
        return_overhead_ms: 100,
    };
    changed.validate().unwrap();
    assert!(changed.validate_checkpoint(&saved).is_err());
    changed.execution.tool_policy = ToolPolicy::ConfirmedExternal {
        return_overhead_ms: 0,
    };
    assert!(changed.validate().is_err());
    let mut invalid = saved.clone();
    invalid.history.exchanges[0].messages[0] = json!({"role":"assistant","tool_calls":[{"function":{"name":"exec","arguments":{"command":"uncertain"}}}]});
    assert!(config.validate_checkpoint(&invalid).is_err());
    invalid = saved;
    invalid.schema_version = 2;
    assert!(config.validate_checkpoint(&invalid).is_err());
}

#[test]
fn legacy_configuration_bytes_and_host_profiles_round_trip() {
    use playtime_engine::execution::ToolProfile;
    // The field order and omitted workshop profile are the schema-one wire
    // contract: changing them would invalidate saved checkpoint fingerprints.
    let mut cfg = config();
    for profile in [
        ToolProfile::Workshop,
        ToolProfile::HostV1,
        ToolProfile::NativeV1,
        ToolProfile::InPlaceV1,
        ToolProfile::InPlaceLeadV1,
    ] {
        cfg.execution.tool_profile = profile;
        let suffix = match profile {
            ToolProfile::Workshop => "",
            ToolProfile::HostV1 => ",\"tool_profile\":\"host_v1\"",
            ToolProfile::NativeV1 => ",\"tool_profile\":\"native_v1\"",
            ToolProfile::InPlaceV1 => ",\"tool_profile\":\"in_place_v1\"",
            ToolProfile::InPlaceLeadV1 => ",\"tool_profile\":\"in_place_lead_v1\"",
            ToolProfile::MouseV1 => ",\"tool_profile\":\"mouse_v1\"",
            ToolProfile::SpacewarsV1 => ",\"tool_profile\":\"spacewars_v1\"",
            ToolProfile::PmttmV1 => ",\"tool_profile\":\"pmttm_v1\"",
            ToolProfile::DevbotV1 => ",\"tool_profile\":\"devbot_v1\"",
        };
        let expected = format!(
            "{{\"schema_version\":1,\"model\":{},\"workspace\":{},\"instructions\":{},\"inventory\":{},\"mode\":\"simulation\",\"tool_policy\":{},\"parameters\":{},\"compaction\":{{\"schema_version\":1,\"trigger_percent\":75,\"recent_exchanges\":2,\"summary_tokens\":256,\"instructions\":{},\"allow_finish_run\":false{suffix}}}}}",
            json!(cfg.model),
            json!(cfg.workspace),
            json!(cfg.instructions),
            json!(cfg.inventory),
            serde_json::to_string(&ToolPolicy::Simulation).unwrap(),
            serde_json::to_string(&cfg.execution.controller_parameters()).unwrap(),
            json!(playtime_engine::compaction::DEFAULT_INSTRUCTIONS),
        );
        let loaded: ConversationConfig = serde_json::from_str(&expected).unwrap();
        assert_eq!(loaded, cfg);
        assert_eq!(serde_json::to_string(&loaded).unwrap(), expected);
        assert_eq!(loaded.fingerprint().unwrap(), cfg.fingerprint().unwrap());
        assert_eq!(
            loaded.tools().len(),
            match profile {
                ToolProfile::HostV1 => 7,
                ToolProfile::InPlaceLeadV1 => 8,
                _ => 3,
            }
        );
    }
}

#[test]
fn native_tools_describe_the_sandbox_with_the_workshop_vocabulary() {
    use playtime_engine::execution::ToolProfile;
    let workshop = ToolProfile::Workshop.tools(false);
    let native = ToolProfile::NativeV1.tools(false);
    // Same names and argument schemas, so validation and the bridges agree.
    for (workshop, native) in workshop.iter().zip(&native) {
        assert_eq!(workshop["function"]["name"], native["function"]["name"]);
        assert_eq!(
            workshop["function"]["parameters"],
            native["function"]["parameters"]
        );
    }
    assert_eq!(workshop.len(), native.len());
    let text = serde_json::to_string(&native).unwrap();
    assert!(!text.contains("/work") && !text.contains("workshop"));
    assert!(text.contains("background processes stop when it returns"));
}

#[test]
fn in_place_tools_promise_no_sandbox_with_the_workshop_vocabulary() {
    use playtime_engine::execution::ToolProfile;
    let workshop = ToolProfile::Workshop.tools(false);
    let in_place = ToolProfile::InPlaceV1.tools(false);
    for (workshop, in_place) in workshop.iter().zip(&in_place) {
        assert_eq!(workshop["function"]["name"], in_place["function"]["name"]);
        assert_eq!(
            workshop["function"]["parameters"],
            in_place["function"]["parameters"]
        );
    }
    assert_eq!(workshop.len(), in_place.len());
    let text = serde_json::to_string(&in_place).unwrap();
    assert!(!text.contains("/work") && !text.contains("workshop"));
    assert!(text.contains("no sandbox") && !text.contains("namespace"));
    assert!(text.contains("keep running until this turn ends"));
}

#[test]
fn host_execution_is_separate_from_compaction_and_workshop_allocations() {
    use playtime_engine::execution::ToolProfile;
    let mut cfg = config();
    cfg.schema_version = 2;
    cfg.execution.tool_profile = ToolProfile::HostV1;
    cfg.execution.workshop = None;
    cfg.validate().unwrap();
    let wire = serde_json::to_value(&cfg).unwrap();
    assert!(wire.get("parameters").is_none());
    assert!(wire["execution"].get("workshop").is_none());
    assert!(wire["compaction"].get("tool_profile").is_none());
    assert_eq!(wire["execution"]["tool_profile"], "host_v1");
    let loaded: ConversationConfig = serde_json::from_value(wire).unwrap();
    assert_eq!(cfg, loaded);
    assert_eq!(cfg.fingerprint().unwrap(), loaded.fingerprint().unwrap());
    let chat = Chat::new(loaded, None, "Inspect the host workspace", 0);
    assert_eq!(chat.request().tools.len(), 7);
    assert!(
        chat.request()
            .tools
            .iter()
            .any(|tool| tool["function"]["name"] == "start_process")
    );
}

#[test]
fn low_token_budget_notice_warns_once_and_allows_clean_final_reply() {
    let mut cfg = config();
    cfg.execution.limits.tokens_per_call = 512.try_into().unwrap();
    cfg.execution.limits.generated_tokens = 900.try_into().unwrap();
    let mut chat = Chat::new(cfg.clone(), None, "Inspect the logs.", 0);
    assert_eq!(chat.request().maximum_tokens, 512);
    // Spend 450 tokens on a tool call, leaving 450 (< 512 per-call allowance).
    chat.complete(Outcome::ModelCompleted {
        response: ModelResponse {
            message: json!({"role":"assistant","content":"","tool_calls":[
                {"id":"c1","function":{"name":"read_file","arguments":{"path":"a.txt"}}}]}),
            done: true,
            generated_tokens: Some(450),
            prompt_tokens: Some(200),
        },
        finish_reason: "tool_calls".into(),
    });
    chat.complete(Outcome::Tool(json!({"content":"ok"})));
    let second = chat.request();
    assert_eq!(second.maximum_tokens, 450);
    let notice = second.messages.last().unwrap();
    assert_eq!(notice["role"], "user");
    let text = notice["content"].as_str().unwrap();
    assert!(
        text.contains("450 of 900 generated tokens remain"),
        "{text}"
    );
    // One more tool call stays below the per-call allowance, but the notice is
    // sent only once per turn.
    chat.complete(Outcome::ModelCompleted {
        response: ModelResponse {
            message: json!({"role":"assistant","content":"","tool_calls":[
                {"id":"c2","function":{"name":"read_file","arguments":{"path":"b.txt"}}}]}),
            done: true,
            generated_tokens: Some(100),
            prompt_tokens: Some(260),
        },
        finish_reason: "tool_calls".into(),
    });
    chat.complete(Outcome::Tool(json!({"content":"done"})));
    let third = chat.request();
    assert_eq!(third.maximum_tokens, 350);
    assert_eq!(third.messages.last().unwrap()["role"], "tool");
    let warnings = third
        .messages
        .iter()
        .filter(|m| {
            m["content"]
                .as_str()
                .is_some_and(|c| c.contains("Turn token budget notice:"))
        })
        .count();
    assert_eq!(warnings, 1);
    let saved = chat.final_reply("Wrapped up cleanly.");
    cfg.validate_checkpoint(&saved).unwrap();
}

#[test]
fn exhausted_turn_token_budget_reports_token_limit_instead_of_incomplete() {
    let mut cfg = config();
    cfg.execution.limits.tokens_per_call = 512.try_into().unwrap();
    cfg.execution.limits.generated_tokens = 600.try_into().unwrap();
    let mut chat = Chat::new(cfg, None, "Inspect the logs.", 0);
    chat.complete(Outcome::ModelCompleted {
        response: ModelResponse {
            message: json!({"role":"assistant","content":"","tool_calls":[
                {"id":"c1","function":{"name":"read_file","arguments":{"path":"a.txt"}}}]}),
            done: true,
            generated_tokens: Some(500),
            prompt_tokens: Some(200),
        },
        finish_reason: "tool_calls".into(),
    });
    chat.complete(Outcome::Tool(json!({"content":"ok"})));
    assert_eq!(chat.request().maximum_tokens, 100);
    // Truncating after consuming the last 100 tokens exhausts the turn budget.
    chat.complete(Outcome::ModelCompleted {
        response: ModelResponse {
            message: json!({"role":"assistant","content":"partial"}),
            done: true,
            generated_tokens: Some(100),
            prompt_tokens: Some(260),
        },
        finish_reason: "length".into(),
    });
    assert_eq!(
        chat.controller.terminal_decision(),
        Some(StopReason::TokenLimit)
    );
    assert!(matches!(
        chat.controller.pending().unwrap().kind,
        EffectKind::Cleanup
    ));
    chat.complete(Outcome::Cleaned(vec![]));
    assert!(chat.controller.conversation_checkpoint().is_none());
    assert_eq!(chat.controller.usage().known_generated_tokens(), 600);
}

#[test]
fn lead_wait_events_uses_remaining_turn_wall_deadline_not_command_cap() {
    let mut cfg = config();
    cfg.execution.tool_profile = playtime_engine::execution::ToolProfile::InPlaceLeadV1;
    cfg.execution.limits.wall_seconds = 600.try_into().unwrap();
    cfg.execution.limits.command_seconds = 90.try_into().unwrap();
    let mut chat = Chat::new(cfg, None, "Wait for helpers.", 0);
    chat.complete(Outcome::ModelCompleted {
        response: ModelResponse {
            message: json!({"role":"assistant","content":"","tool_calls":[
                {"id":"w1","function":{"name":"wait_events","arguments":{"timeout_seconds":300}}}]}),
            done: true,
            generated_tokens: Some(20),
            prompt_tokens: Some(200),
        },
        finish_reason: "tool_calls".into(),
    });
    let pending = chat.controller.pending().expect("wait_events effect");
    assert!(matches!(pending.kind, EffectKind::Tool(ref r) if r.name == "wait_events"));
    // wait_events gets the full remaining turn wall deadline (600s) rather than
    // the 90s command cap or a shorter timeout_seconds hint, so lead.rs can
    // still honor timeout_seconds for dedicated helpers without prematurely
    // cancelling a shared-endpoint helper that must finish before Lead resumes.
    assert!(
        (599_000..=600_500).contains(&pending.deadline_ms),
        "unexpected wait_events deadline_ms: {}",
        pending.deadline_ms
    );
    // Pair-record polling detector must not flag event-driven wait_events as busy polling.
    assert!(
        playtime_protocol::pair_record::wait_ms("wait_events", &json!({"timeout_seconds": 300}))
            .is_none()
    );
}

#[test]
fn low_wall_budget_notice_warns_once_and_skips_short_turns() {
    let mut cfg = config();
    cfg.execution.limits.wall_seconds = 600.try_into().unwrap();
    cfg.execution.limits.model_seconds = 300.try_into().unwrap();
    let mut chat = Chat::new(cfg.clone(), None, "Run bounded investigation.", 0);
    // Advance in normal exchanges so no individual model call exceeds model_seconds.
    for (idx, at_ms) in [(1, 200_000), (2, 400_000)] {
        chat.now = at_ms;
        chat.response(
            json!({"role":"assistant","content":"","tool_calls":[
                {"id":format!("p{idx}"),"function":{"name":"read_file","arguments":{"path":"a.txt"}}}]}),
            "tool_calls",
        );
        chat.complete(Outcome::Tool(json!({"content":"ok"})));
        assert_eq!(chat.request().messages.last().unwrap()["role"], "tool");
    }
    // Enter the 60s wind-down window (50s left out of 600s).
    chat.now = 550_000;
    chat.response(
        json!({"role":"assistant","content":"","tool_calls":[
            {"id":"c1","function":{"name":"read_file","arguments":{"path":"a.txt"}}}]}),
        "tool_calls",
    );
    chat.complete(Outcome::Tool(json!({"content":"ok"})));
    let second = chat.request();
    let notice = second.messages.last().unwrap();
    assert_eq!(notice["role"], "user");
    let text = notice["content"].as_str().unwrap();
    assert!(
        text.contains("Turn wall-time notice:") && text.contains("of 600s remain"),
        "{text}"
    );
    // One more tool call still inside the wind-down window does not repeat the notice.
    chat.now = 560_000;
    chat.response(
        json!({"role":"assistant","content":"","tool_calls":[
            {"id":"c2","function":{"name":"read_file","arguments":{"path":"b.txt"}}}]}),
        "tool_calls",
    );
    chat.complete(Outcome::Tool(json!({"content":"done"})));
    let third = chat.request();
    assert_eq!(third.messages.last().unwrap()["role"], "tool");
    let warnings = third
        .messages
        .iter()
        .filter(|m| {
            m["content"]
                .as_str()
                .is_some_and(|c| c.contains("Turn wall-time notice:"))
        })
        .count();
    assert_eq!(warnings, 1);
    let saved = chat.final_reply("Final verified report.");
    cfg.validate_checkpoint(&saved).unwrap();

    // Short turns (< 120s) do not emit wall-time wind-down notices.
    let mut short_cfg = config();
    short_cfg.execution.limits.wall_seconds = 60.try_into().unwrap();
    short_cfg.execution.limits.model_seconds = 60.try_into().unwrap();
    let mut short_chat = Chat::new(short_cfg, None, "Quick check.", 0);
    short_chat.now = 45_000;
    short_chat.response(
        json!({"role":"assistant","content":"","tool_calls":[
            {"id":"s1","function":{"name":"read_file","arguments":{"path":"a.txt"}}}]}),
        "tool_calls",
    );
    short_chat.complete(Outcome::Tool(json!({"content":"ok"})));
    assert_eq!(
        short_chat.request().messages.last().unwrap()["role"],
        "tool"
    );
}

#[test]
fn runtime_wall_cap_triggers_wind_down_and_preserves_checkpoint_fingerprint() {
    let mut cfg = config();
    cfg.execution.limits.wall_seconds = 2400.try_into().unwrap();
    cfg.execution.limits.model_seconds = 300.try_into().unwrap();
    let mut chat = Chat::new(cfg.clone(), None, "Continue from checkpoint.", 0);
    // Clamp runtime wall budget to 600s without changing config.execution.limits.wall_seconds.
    chat.controller.cap_wall_seconds(600);
    for (idx, at_ms) in [(1, 200_000), (2, 400_000)] {
        chat.now = at_ms;
        chat.response(
            json!({"role":"assistant","content":"","tool_calls":[
                {"id":format!("r{idx}"),"function":{"name":"read_file","arguments":{"path":"a.txt"}}}]}),
            "tool_calls",
        );
        chat.complete(Outcome::Tool(json!({"content":"ok"})));
    }
    chat.now = 550_000;
    chat.response(
        json!({"role":"assistant","content":"","tool_calls":[
            {"id":"r3","function":{"name":"read_file","arguments":{"path":"a.txt"}}}]}),
        "tool_calls",
    );
    chat.complete(Outcome::Tool(json!({"content":"ok"})));
    let notice = chat.request().messages.last().unwrap().clone();
    assert_eq!(notice["role"], "user");
    let text = notice["content"].as_str().unwrap();
    assert!(
        text.contains("Turn wall-time notice:") && text.contains("of 600s remain"),
        "expected capped 600s wind-down notice, got: {text}"
    );
    let saved = chat.final_reply("Clean checkpoint before window expiry.");
    // Saved checkpoint must remain 100% compatible with the original 2400s session config.
    cfg.validate_checkpoint(&saved).unwrap();
}

#[test]
fn long_turn_wall_wind_down_scales_up_to_240s() {
    let mut cfg = config();
    cfg.execution.limits.wall_seconds = 2400.try_into().unwrap();
    cfg.execution.limits.model_seconds = 300.try_into().unwrap();
    let mut chat = Chat::new(cfg.clone(), None, "Run long work.", 0);
    // Advance without tripping model_seconds, stopping at 300s remaining (outside 240s window).
    for (idx, at_ms) in (1..=10).map(|i| (i, i * 210_000)) {
        chat.now = at_ms;
        chat.response(
            json!({"role":"assistant","content":"","tool_calls":[
                {"id":format!("l{idx}"),"function":{"name":"read_file","arguments":{"path":"a.txt"}}}]}),
            "tool_calls",
        );
        chat.complete(Outcome::Tool(json!({"content":"ok"})));
        assert_eq!(chat.request().messages.last().unwrap()["role"], "tool");
    }
    // At 220s remaining (inside the 240s wind-down window for 2400s), the notice fires once.
    chat.now = 2_180_000;
    chat.response(
        json!({"role":"assistant","content":"","tool_calls":[
            {"id":"l11","function":{"name":"read_file","arguments":{"path":"a.txt"}}}]}),
        "tool_calls",
    );
    chat.complete(Outcome::Tool(json!({"content":"ok"})));
    let notice = chat.request().messages.last().unwrap().clone();
    assert_eq!(notice["role"], "user");
    let text = notice["content"].as_str().unwrap();
    assert!(
        text.contains("Turn wall-time notice:") && text.contains("220s of 2400s remain"),
        "expected 240s wind-down notice at 220s remaining, got: {text}"
    );
    let saved = chat.final_reply("Wrapped up with 220s left.");
    cfg.validate_checkpoint(&saved).unwrap();
}

#[test]
fn uncalibrated_resumed_turn_compacts_large_calibrated_history_by_prefix() {
    let mut cfg = config();
    cfg.execution.limits.context_tokens = 16_384.try_into().unwrap();
    cfg.execution.limits.tokens_per_call = 512.try_into().unwrap();
    cfg.execution.limits.generated_tokens = 16_384.try_into().unwrap();
    cfg.compaction = CompactionSettings {
        allow_finish_run: false,
        trigger_percent: 75,
        recent_exchanges: 1,
        summary_tokens: 512.try_into().unwrap(),
        ..CompactionSettings::default()
    };
    // Turn 1 builds 8 calibrated exchanges (~22 KiB raw JSON, ~5.5K real tokens),
    // staying below the 75% threshold (12,288) so Turn 1 finishes without compacting.
    let mut turn1 = Chat::new(cfg.clone(), None, "Inspect the candidate.", 0);
    for idx in 0..8 {
        turn1.complete(Outcome::ModelCompleted {
            response: ModelResponse {
                message: json!({"role":"assistant","content":"","tool_calls":[
                    {"id":format!("r{idx}"),"function":{"name":"read_file","arguments":{"path":format!("f{idx}.txt")}}}]}),
                done: true,
                generated_tokens: Some(40),
                prompt_tokens: Some(700 + idx * 650),
            },
            finish_reason: "tool_calls".into(),
        });
        turn1.complete(Outcome::Tool(json!({"content":"y".repeat(2500)})));
        assert_eq!(turn1.request().purpose, RequestPurpose::Work);
    }
    let mut checkpoint = turn1.final_reply("Prose answer needing JSON repair.");
    cfg.validate_checkpoint(&checkpoint).unwrap();
    // Turn 1 observed real server prompt_tokens, so the checkpoint persists calibration.
    assert!(checkpoint.calibration.is_some());

    // Simulate a legacy or uncalibrated checkpoint (calibration = None):
    // Turn 2 starts uncalibrated (1 byte = 1 token): full summary_messages(7)
    // exceeds summary_fits (~14,234), so Turn 2 must compact a fitting prefix,
    // acquire server calibration, and complete cleanly.
    checkpoint.calibration = None;
    let mut turn2 = Chat::new(
        cfg.clone(),
        Some(checkpoint),
        "Reformat your answer as JSON matching the schema.",
        10,
    );
    let first = turn2.request();
    assert_eq!(first.purpose, RequestPurpose::Compaction);
    // Return a concise summary with realistic prompt_tokens (~4 bytes/token).
    turn2.complete(Outcome::ModelCompleted {
        response: ModelResponse {
            message: json!({"role":"assistant","content":"Inspected f0..f4; verified files."}),
            done: true,
            generated_tokens: Some(30),
            prompt_tokens: Some(3_000),
        },
        finish_reason: "stop".into(),
    });
    // With calibration acquired and prefix compacted, the remaining history now fits Work.
    assert_eq!(turn2.request().purpose, RequestPurpose::Work);
    let saved = turn2.final_reply("{\"decision\":\"verify\"}");
    cfg.validate_checkpoint(&saved).unwrap();
    assert_eq!(
        turn2.controller.terminal_decision(),
        Some(StopReason::AgentFinished)
    );
}

#[test]
fn calibrated_resumed_turn_reuses_persisted_calibration_without_spurious_compaction() {
    let mut cfg = config();
    cfg.execution.limits.context_tokens = 16_384.try_into().unwrap();
    cfg.execution.limits.tokens_per_call = 512.try_into().unwrap();
    cfg.execution.limits.generated_tokens = 16_384.try_into().unwrap();
    cfg.compaction = CompactionSettings {
        allow_finish_run: false,
        trigger_percent: 75,
        recent_exchanges: 1,
        summary_tokens: 512.try_into().unwrap(),
        ..CompactionSettings::default()
    };
    // Turn 1 builds 8 exchanges (~22 KiB raw JSON) at realistic ~4 bytes/token
    // (~5.5K real tokens), staying well below the 75% threshold (12,288).
    let mut turn1 = Chat::new(cfg.clone(), None, "Inspect the candidate.", 0);
    for idx in 0..8 {
        turn1.complete(Outcome::ModelCompleted {
            response: ModelResponse {
                message: json!({"role":"assistant","content":"","tool_calls":[
                    {"id":format!("r{idx}"),"function":{"name":"read_file","arguments":{"path":format!("f{idx}.txt")}}}]}),
                done: true,
                generated_tokens: Some(40),
                prompt_tokens: Some(350 + idx * 625),
            },
            finish_reason: "tool_calls".into(),
        });
        turn1.complete(Outcome::Tool(json!({"content":"y".repeat(2500)})));
        assert_eq!(turn1.request().purpose, RequestPurpose::Work);
    }
    let checkpoint = turn1.final_reply("Finished first inspection.");
    cfg.validate_checkpoint(&checkpoint).unwrap();
    let cal = checkpoint.calibration.expect("persisted calibration");
    assert!(cal.tokens > 0 && cal.bytes > 0);

    // Zero calibration values must be rejected by checkpoint validation.
    let mut invalid = checkpoint.clone();
    invalid.calibration = Some(playtime_protocol::conversation::ContextCalibration {
        tokens: 0,
        bytes: 100,
    });
    assert!(cfg.validate_checkpoint(&invalid).is_err());

    // Legacy checkpoint JSON omitting `calibration` still deserializes cleanly
    // and would trigger uncalibrated compaction on this ~22 KiB history.
    let mut legacy_json = serde_json::to_value(&checkpoint).unwrap();
    legacy_json.as_object_mut().unwrap().remove("calibration");
    let legacy_decoded: ConversationCheckpoint = serde_json::from_value(legacy_json).unwrap();
    assert_eq!(legacy_decoded.calibration, None);
    cfg.validate_checkpoint(&legacy_decoded).unwrap();
    let uncalibrated = Chat::new(
        cfg.clone(),
        Some(legacy_decoded),
        "Follow up with one short question.",
        10,
    );
    assert_eq!(uncalibrated.request().purpose, RequestPurpose::Compaction);

    // Resuming with the persisted calibration estimates history from real density
    // (~5.5K tokens * 1.5 <= 12,288) and dispatches Work directly without compacting.
    let mut turn2 = Chat::new(
        cfg.clone(),
        Some(checkpoint),
        "Follow up with one short question.",
        10,
    );
    assert_eq!(turn2.request().purpose, RequestPurpose::Work);
    let saved = turn2.final_reply("Answered directly without spurious compaction.");
    assert_eq!(saved.history.compactions, 0);
    assert!(saved.calibration.is_some());
    cfg.validate_checkpoint(&saved).unwrap();
}

#[test]
fn token_wind_down_warns_before_compaction_cliff_and_allows_checkpoint() {
    let mut cfg = config();
    cfg.execution.limits.context_tokens = 163_840.try_into().unwrap();
    cfg.execution.limits.tokens_per_call = 8_192.try_into().unwrap();
    cfg.execution.limits.generated_tokens = 163_840.try_into().unwrap();
    cfg.compaction = CompactionSettings {
        allow_finish_run: false,
        trigger_percent: 50,
        recent_exchanges: 2,
        summary_tokens: 4_096.try_into().unwrap(),
        ..CompactionSettings::default()
    };
    let mut chat = Chat::new(cfg.clone(), None, "Run long bounded investigation.", 0);
    // Spend 136,000 tokens over 17 calls (remaining 27,840 > wind-down 20,480),
    // then 8,000 more on call 18 -> remaining 19,840 (above compaction cliff
    // 12,288, below wind-down threshold 20,480).
    for idx in 0..18 {
        chat.complete(Outcome::ModelCompleted {
            response: ModelResponse {
                message: json!({"role":"assistant","content":"","tool_calls":[
                    {"id":format!("c{idx}"),"function":{"name":"read_file","arguments":{"path":"a.txt"}}}]}),
                done: true,
                generated_tokens: Some(8_000),
                prompt_tokens: Some(4_000 + idx * 400),
            },
            finish_reason: "tool_calls".into(),
        });
        chat.complete(Outcome::Tool(json!({"content":"ok"})));
        if idx < 17 {
            let next = chat.request();
            assert_eq!(next.messages.last().unwrap()["role"], "tool");
        }
    }
    let warned = chat.request();
    assert_eq!(warned.purpose, RequestPurpose::Work);
    assert_eq!(warned.maximum_tokens, 8_192);
    let notice = warned.messages.last().unwrap();
    assert_eq!(notice["role"], "user");
    let text = notice["content"].as_str().unwrap();
    assert!(
        text.contains("Turn token budget notice: 19840 of 163840 generated tokens remain")
            && text.contains("Stop starting new exploratory checks"),
        "{text}"
    );
    // One wrap-up tool call (e.g. update_ledger) does not duplicate the notice.
    chat.complete(Outcome::ModelCompleted {
        response: ModelResponse {
            message: json!({"role":"assistant","content":"","tool_calls":[
                {"id":"wrap","function":{"name":"read_file","arguments":{"path":"ledger.json"}}}]}),
            done: true,
            generated_tokens: Some(1_000),
            prompt_tokens: Some(14_000),
        },
        finish_reason: "tool_calls".into(),
    });
    chat.complete(Outcome::Tool(json!({"content":"saved"})));
    let after_wrap = chat.request();
    assert_eq!(after_wrap.messages.last().unwrap()["role"], "tool");
    let warnings = after_wrap
        .messages
        .iter()
        .filter(|m| {
            m["content"]
                .as_str()
                .is_some_and(|c| c.contains("Turn token budget notice:"))
        })
        .count();
    assert_eq!(warnings, 1);
    let saved = chat.final_reply("{\"status\":\"checkpoint\",\"summary\":\"Clean wind-down.\"}");
    cfg.validate_checkpoint(&saved).unwrap();
    assert_eq!(
        chat.controller.terminal_decision(),
        Some(StopReason::AgentFinished)
    );
}

#[test]
fn preference_compaction_defers_past_trigger_when_token_budget_is_tight() {
    let mut cfg = config();
    cfg.execution.limits.context_tokens = 163_840.try_into().unwrap();
    cfg.execution.limits.tokens_per_call = 8_192.try_into().unwrap();
    cfg.execution.limits.generated_tokens = 163_840.try_into().unwrap();
    cfg.compaction = CompactionSettings {
        allow_finish_run: false,
        trigger_percent: 20,
        recent_exchanges: 1,
        summary_tokens: 4_096.try_into().unwrap(),
        ..CompactionSettings::default()
    };
    let mut chat = Chat::new(
        cfg.clone(),
        None,
        "Investigate with tight remaining budget.",
        0,
    );
    // Spend 153,232 tokens over 20 calls while staying below the 20% trigger
    // (32,768) until the final call pushes projected context past 32,768 with
    // exactly 10,608 tokens remaining (< summary_tokens 4,096 + tokens_per_call 8,192).
    for idx in 0..20 {
        let spent = if idx < 19 { 8_000 } else { 1_232 };
        let prompt = if idx < 19 { 4_000 + idx * 500 } else { 26_000 };
        chat.complete(Outcome::ModelCompleted {
            response: ModelResponse {
                message: json!({"role":"assistant","content":"","tool_calls":[
                    {"id":format!("t{idx}"),"function":{"name":"read_file","arguments":{"path":format!("f{idx}.txt")}}}]}),
                done: true,
                generated_tokens: Some(spent),
                prompt_tokens: Some(prompt),
            },
            finish_reason: "tool_calls".into(),
        });
        let payload = if idx < 19 {
            "ok".into()
        } else {
            "z".repeat(8_000)
        };
        chat.complete(Outcome::Tool(json!({"content": payload})));
    }
    // Must defer preference compaction instead of stopping on TokenLimit.
    let next = chat.request();
    assert_eq!(next.purpose, RequestPurpose::Work);
    assert_eq!(chat.controller.terminal_decision(), None);
    let deferred = chat
        .records
        .iter()
        .find(|r| r.kind == "compaction_deferred")
        .expect("expected token_budget compaction deferral");
    assert_eq!(deferred.data["reason"], "token_budget");
    assert_eq!(deferred.data["remaining_tokens"], 10_608);
    let saved = chat
        .final_reply("{\"status\":\"checkpoint\",\"summary\":\"Deferred compaction cleanly.\"}");
    cfg.validate_checkpoint(&saved).unwrap();
    assert_eq!(
        chat.controller.terminal_decision(),
        Some(StopReason::AgentFinished)
    );
}

#[test]
fn wall_budget_deferral_sends_wrap_up_notice_once_while_keeping_tools() {
    let mut cfg = config();
    cfg.execution.limits.wall_seconds = 600.try_into().unwrap();
    cfg.execution.limits.model_seconds = 300.try_into().unwrap();
    cfg.execution.limits.context_tokens = 16_384.try_into().unwrap();
    cfg.execution.limits.tokens_per_call = 512.try_into().unwrap();
    cfg.execution.limits.generated_tokens = 16_384.try_into().unwrap();
    cfg.compaction = CompactionSettings {
        allow_finish_run: false,
        trigger_percent: 50,
        recent_exchanges: 1,
        summary_tokens: 256.try_into().unwrap(),
        ..CompactionSettings::default()
    };
    let mut chat = Chat::new(cfg.clone(), None, "Review the candidate.", 0);
    // Run 3 slow tool exchanges (~100s model_ms each for 100 generated tokens -> ~1000 ms/tok),
    // leaving 300s of 600s (> 60s wind-down threshold) while pushing context past the 50% trigger
    // so summary_cannot_finish (~256s decode + prefill > 300s) defers on WallBudget.
    for idx in 0..3 {
        let effect_id = chat.controller.pending().unwrap().id;
        chat.input(Input::Dispatched { effect_id });
        chat.now += 100_000;
        chat.input(Input::Complete {
            effect_id,
            outcome: Outcome::ModelCompleted {
                response: ModelResponse {
                    message: json!({"role":"assistant","content":"","tool_calls":[
                        {"id":format!("w{idx}"),"function":{"name":"read_file","arguments":{"path":format!("f{idx}.txt")}}}]}),
                    done: true,
                    generated_tokens: Some(100),
                    prompt_tokens: None,
                },
                finish_reason: "tool_calls".into(),
            },
        });
        chat.complete(Outcome::Tool(json!({"content":"x".repeat(2800)})));
    }
    let next = chat.request();
    assert_eq!(next.purpose, RequestPurpose::Work);
    // Tools remain available so the model can finish or update its ledger cleanly.
    assert!(!next.tools.is_empty());
    let notice = next.messages.last().unwrap();
    assert_eq!(notice["role"], "user");
    let text = notice["content"].as_str().unwrap();
    assert!(
        text.contains("too short to afford another context compaction")
            && text.contains("return your final response now"),
        "{text}"
    );
    assert!(
        chat.records
            .iter()
            .any(|r| { r.kind == "compaction_deferred" && r.data["reason"] == "wall_budget" })
    );
    // One more quick tool call keeps the wrap-up notice deduplicated (only emitted once).
    let effect_id = chat.controller.pending().unwrap().id;
    chat.input(Input::Dispatched { effect_id });
    chat.now += 1_000;
    chat.input(Input::Complete {
        effect_id,
        outcome: Outcome::ModelCompleted {
            response: ModelResponse {
                message: json!({"role":"assistant","content":"","tool_calls":[
                    {"id":"w3","function":{"name":"read_file","arguments":{"path":"ledger.json"}}}]}),
                done: true,
                generated_tokens: Some(50),
                prompt_tokens: None,
            },
            finish_reason: "tool_calls".into(),
        },
    });
    chat.complete(Outcome::Tool(json!({"content":"saved"})));
    let after = chat.request();
    assert_eq!(after.purpose, RequestPurpose::Work);
    assert_eq!(after.messages.last().unwrap()["role"], "tool");
    let count = after
        .messages
        .iter()
        .filter(|m| {
            m["content"]
                .as_str()
                .is_some_and(|c| c.contains("too short to afford another context compaction"))
        })
        .count();
    assert_eq!(count, 1);
    let saved = chat.final_reply("Wrapped up cleanly before mandatory compaction.");
    cfg.validate_checkpoint(&saved).unwrap();
}

#[test]
fn summary_length_truncation_retries_once_concisely_then_fails_if_still_truncated() {
    let mut cfg = config();
    cfg.compaction.trigger_percent = 60;
    cfg.compaction.recent_exchanges = 0;
    cfg.compaction.summary_tokens = 256.try_into().unwrap();
    let mut first = Chat::new(cfg.clone(), None, "Investigate the parser.", 0);
    let saved = first.final_reply(&"checked details ".repeat(600));

    // Case 1: first summary hits `length`, retries once with terse retry directive, then succeeds.
    let mut recovered = Chat::new(
        cfg.clone(),
        Some(saved.clone()),
        "Now fix the bug.",
        1_000_000,
    );
    assert_eq!(recovered.request().purpose, RequestPurpose::Compaction);
    assert!(
        !recovered.request().messages.last().unwrap()["content"]
            .as_str()
            .unwrap()
            .contains("PREVIOUS SUMMARY TRUNCATED")
    );
    recovered.response(
        json!({"role":"assistant","content":"truncated verbose summary..."}),
        "length",
    );
    assert_eq!(recovered.controller.terminal_decision(), None);
    let retry_req = recovered.request();
    assert_eq!(retry_req.purpose, RequestPurpose::Compaction);
    assert!(
        retry_req.messages.last().unwrap()["content"]
            .as_str()
            .unwrap()
            .contains("PREVIOUS SUMMARY TRUNCATED")
    );
    recovered.response(
        json!({"role":"assistant","content":"Terse summary: delimiter missing in parser.rs:12."}),
        "stop",
    );
    assert_eq!(recovered.request().purpose, RequestPurpose::Work);
    let done = recovered.final_reply("Fixed concisely.");
    cfg.validate_checkpoint(&done).unwrap();

    // Case 2: if the single concise retry ALSO hits `length`, fail cleanly with CompactionFailed.
    let mut failed = Chat::new(cfg.clone(), Some(saved), "Now fix the bug.", 2_000_000);
    assert_eq!(failed.request().purpose, RequestPurpose::Compaction);
    failed.response(
        json!({"role":"assistant","content":"first truncation"}),
        "length",
    );
    assert_eq!(failed.request().purpose, RequestPurpose::Compaction);
    failed.response(
        json!({"role":"assistant","content":"second truncation"}),
        "length",
    );
    assert_eq!(
        failed.controller.terminal_decision(),
        Some(StopReason::CompactionFailed)
    );
    failed.complete(Outcome::Cleaned(vec![]));
    assert!(failed.controller.conversation_checkpoint().is_none());
    let result = failed.controller.result().unwrap();
    assert!(
        result
            .diagnostics
            .iter()
            .any(|d| d.contains("summary requires explicit normal completion")),
        "{:?}",
        result.diagnostics
    );
}

#[test]
fn incremental_turn_ttft_overhead_does_not_corrupt_compaction_prefill_estimate() {
    let mut cfg = config();
    cfg.execution.limits.wall_seconds = 1200.try_into().unwrap();
    cfg.execution.limits.model_seconds = 300.try_into().unwrap();
    cfg.execution.limits.context_tokens = 262_144.try_into().unwrap();
    cfg.execution.limits.tokens_per_call = 8_192.try_into().unwrap();
    cfg.execution.limits.generated_tokens = 163_840.try_into().unwrap();
    cfg.execution.limits.output_bytes = 4_096.try_into().unwrap();
    cfg.execution.limits.log_bytes = (16 * 1024 * 1024).try_into().unwrap();
    cfg.compaction = CompactionSettings {
        allow_finish_run: false,
        trigger_percent: 75,
        recent_exchanges: 1,
        summary_tokens: 8_192.try_into().unwrap(),
        ..CompactionSettings::default()
    };
    let mut chat = Chat::new(cfg.clone(), None, "Review the candidate.", 0);
    // Drive 60 incremental streamed turns modeled directly on Review 3:
    // ~3,200 uncached prompt tokens each with 5,000 ms TTFT (~640 tok/s
    // apparent rate from fixed per-call overhead) and 600 generated tokens
    // decoded in 8,000 ms (75 tok/s). Total elapsed ~780 s -> ~420 s remaining.
    // Under the old incremental-TTFT prefill calibration, ~200K / 640 ≈ 312 s
    // + 109 s decode ≈ 421 s+ falsely deferred compaction. Ignoring small
    // incremental turns (< 16K) keeps pure decode pace (75 tok/s -> 20x = 1500
    // tok/s bulk prefill -> ~242 s total < 420 s), so compaction starts!
    let mut prompt_tokens = 3_200u64;
    for idx in 0..60 {
        let effect_id = chat.controller.pending().unwrap().id;
        chat.input(Input::Dispatched { effect_id });
        chat.now += 5_000;
        chat.input(Input::Chunk {
            effect_id,
            chunk: json!({"content": "a"}),
        });
        chat.now += 8_000;
        chat.input(Input::Complete {
            effect_id,
            outcome: Outcome::ModelCompleted {
                response: ModelResponse {
                    message: json!({"role":"assistant","content":"","tool_calls":[
                        {"id":format!("r{idx}"),"function":{"name":"read_file","arguments":{"path":format!("f{idx}.rs")}}}]}),
                    done: true,
                    generated_tokens: Some(600),
                    prompt_tokens: Some(prompt_tokens),
                },
                finish_reason: "tool_calls".into(),
            },
        });
        chat.complete(Outcome::Tool(json!({"content": "x".repeat(3_500)})));
        prompt_tokens += 3_250;
        if chat.request().purpose == RequestPurpose::Compaction {
            break;
        }
    }
    assert_eq!(
        chat.request().purpose,
        RequestPurpose::Compaction,
        "expected compaction to start instead of falsely deferring on incremental TTFT overhead"
    );
    assert!(
        !chat.records.iter().any(|r| r.kind == "compaction_deferred"),
        "should not have deferred compaction on incremental TTFT"
    );
}

#[test]
fn summary_length_retry_refused_when_wall_budget_cannot_cover_prefill_and_followup() {
    let mut cfg = config();
    cfg.execution.limits.wall_seconds = 60.try_into().unwrap();
    cfg.execution.limits.model_seconds = 60.try_into().unwrap();
    cfg.compaction.trigger_percent = 60;
    cfg.compaction.recent_exchanges = 0;
    cfg.compaction.summary_tokens = 256.try_into().unwrap();
    let mut first = Chat::new(cfg.clone(), None, "Investigate the parser.", 0);
    let saved = first.final_reply(&"checked details ".repeat(600));

    // Turn 2 starts mandatory/first-call compaction with 60s wall budget.
    // The summary request takes 36s TTFT + 10s decode = 46s total and hits
    // `length`, leaving only 14s remaining (< 36s prefill + 10s decode +
    // follow-up margin). Retry must be refused cleanly -> CompactionFailed.
    let mut turn2 = Chat::new(cfg, Some(saved), "Now fix the bug.", 1_000_000);
    assert_eq!(turn2.request().purpose, RequestPurpose::Compaction);
    let effect_id = turn2.controller.pending().unwrap().id;
    turn2.input(Input::Dispatched { effect_id });
    turn2.now += 36_000;
    turn2.input(Input::Chunk {
        effect_id,
        chunk: json!({"content": "verbose..."}),
    });
    turn2.now += 10_000;
    turn2.input(Input::Complete {
        effect_id,
        outcome: Outcome::ModelCompleted {
            response: ModelResponse {
                message: json!({"role":"assistant","content":"truncated verbose summary"}),
                done: true,
                generated_tokens: Some(256),
                prompt_tokens: Some(10_000),
            },
            finish_reason: "length".into(),
        },
    });
    assert_eq!(
        turn2.controller.terminal_decision(),
        Some(StopReason::CompactionFailed)
    );
    assert!(matches!(
        turn2.controller.pending().unwrap().kind,
        EffectKind::Cleanup
    ));
    turn2.complete(Outcome::Cleaned(vec![]));
    assert!(turn2.controller.conversation_checkpoint().is_none());
}

#[test]
fn multimodal_user_and_tool_images_survive_resume_and_compact_to_markers() {
    let mut cfg = config();
    cfg.compaction.trigger_percent = 50;
    cfg.compaction.recent_exchanges = 1;
    let img = ImageAttachment::from_bytes(
        "image/jpeg",
        &vec![0xD8u8; 4_000],
        Some(640),
        Some(480),
        Some("front".into()),
    )
    .unwrap();
    let mut first = Chat::new_with_images(cfg.clone(), None, "Look ahead.", vec![img.clone()], 0);
    let req1 = first.request();
    assert!(req1.messages[1]["content"].is_array());
    assert_eq!(req1.messages[1]["content"][1]["type"], "image");
    assert!(req1.context_input_bound < 5_000);

    first.response(
        json!({"role":"assistant", "tool_calls":[{"function":{"name":"read_file", "arguments":{"path":"snap.jpg"}}}]}),
        "tool_calls",
    );
    first.complete(Outcome::ToolWithImages {
        result: json!({"ok": true, "pan_deg": 0}),
        images: vec![img.clone()],
    });
    let tool_msg = first.request().messages.last().unwrap();
    assert_eq!(tool_msg["role"], "tool");
    assert_eq!(tool_msg["content"][1]["type"], "image");
    assert_eq!(tool_msg["content"][1]["data_base64"], img.data_base64);

    // Every emitted model_request event must redact raw base64 to metadata so
    // multimodal tool loops do not bloat event logs quadratically.
    let model_requests: Vec<_> = first
        .records
        .iter()
        .filter(|r| r.kind == "model_request")
        .collect();
    assert_eq!(model_requests.len(), 2);
    for rec in &model_requests {
        let serialized = serde_json::to_string(&rec.data).unwrap();
        assert!(!serialized.contains(&img.data_base64));
    }
    let logged_tool_part = &model_requests[1].data["messages"]
        .as_array()
        .unwrap()
        .last()
        .unwrap()["content"][1];
    assert_eq!(logged_tool_part["base64_bytes"], img.data_base64.len());
    assert_eq!(logged_tool_part["sha256"], img.sha256);

    let saved = first.final_reply("I see a hallway ahead.");
    cfg.validate_checkpoint(&saved).unwrap();

    // Force compaction on turn 2 (exchange 0 with the tool image is older than
    // recent_exchanges = 1) and confirm the summary transcript strips raw
    // base64 into deterministic [image: ...] markers.
    let turn2 = Chat::new(cfg, Some(saved), &"check ".repeat(1800), 1000);
    assert_eq!(turn2.request().purpose, RequestPurpose::Compaction);
    let summary_user = turn2.request().messages[1]["content"].as_str().unwrap();
    assert!(summary_user.contains("[image: image/jpeg 640x480 sha256="));
    assert!(!summary_user.contains(&img.data_base64));
}

#[test]
fn persisted_calibration_survives_multimodal_resume_and_avoids_premature_compaction() {
    let mut cfg = config();
    cfg.execution.limits.context_tokens = 16_384.try_into().unwrap();
    cfg.execution.limits.tokens_per_call = 512.try_into().unwrap();
    cfg.execution.limits.output_bytes = 2_048.try_into().unwrap();
    cfg.compaction.trigger_percent = 75;
    cfg.compaction.recent_exchanges = 1;
    cfg.compaction.summary_tokens = 512.try_into().unwrap();

    let img = ImageAttachment::from_bytes(
        "image/jpeg",
        &vec![0xABu8; 4_000],
        Some(768),
        Some(432),
        Some("front".into()),
    )
    .unwrap();
    assert_eq!(
        img.token_budget,
        playtime_engine::media::DEFAULT_IMAGE_TOKEN_BUDGET
    );

    // Turn 1 starts text-only so Call 1 acquires a server calibration (~4 bytes/token).
    let mut turn1 = Chat::new(cfg.clone(), None, "Start patrolling the room.", 0);
    let call1_bytes = turn1.request().context_input_bound;
    assert_eq!(turn1.request().context_basis, "input_bytes");
    turn1.complete(Outcome::ModelCompleted {
        response: ModelResponse {
            message: json!({
                "role": "assistant",
                "content": "",
                "tool_calls": [{"function": {"name": "read_file", "arguments": {"path": "snap.jpg"}}}]
            }),
            done: true,
            generated_tokens: Some(40),
            prompt_tokens: Some((call1_bytes / 4).max(1)),
        },
        finish_reason: "tool_calls".into(),
    });
    // Tool result attaches a 768x432 image plus substantial text payload.
    turn1.complete(Outcome::ToolWithImages {
        result: json!({"ok": true, "notes": "detailed status ".repeat(120)}),
        images: vec![img.clone()],
    });
    turn1.complete(Outcome::ModelCompleted {
        response: ModelResponse {
            message: json!({"role": "assistant", "content": "Survey complete. ".repeat(140)}),
            done: true,
            generated_tokens: Some(120),
            prompt_tokens: Some(3_000),
        },
        finish_reason: "stop".into(),
    });
    turn1.complete(Outcome::Cleaned(Vec::new()));
    let saved = turn1.controller.conversation_checkpoint().unwrap();
    let cal = saved
        .calibration
        .expect("checkpoint should persist text calibration");
    assert_eq!(cal.tokens, (call1_bytes / 4).max(1));
    assert!(cal.bytes >= call1_bytes);
    cfg.validate_checkpoint(&saved).unwrap();

    // Turn 2 resumes with images already in history and a large follow-up payload:
    // raw bytes would exceed the work reserve (~11.5K), but persisted calibration
    // estimates ~4.5K + 1024 image tokens and proceeds directly to Work without
    // premature compaction.
    let followup = "check next corridor ".repeat(350);
    let turn2 = Chat::new(cfg.clone(), Some(saved.clone()), &followup, 10_000);
    assert_eq!(turn2.request().purpose, RequestPurpose::Work);
    assert_eq!(turn2.request().context_basis, "calibrated_bytes");

    // Without persisted calibration on the exact same checkpoint, uncalibrated
    // byte counting trips Compaction immediately.
    let mut uncalibrated = saved;
    uncalibrated.calibration = None;
    let uncalibrated_turn2 = Chat::new(cfg, Some(uncalibrated), &followup, 20_000);
    assert_eq!(
        uncalibrated_turn2.request().purpose,
        RequestPurpose::Compaction
    );
}

#[test]
fn checkpoint_calibration_is_backward_compatible_and_validates_nonzero() {
    let cfg = config();
    let mut first = Chat::new(cfg.clone(), None, "Check status.", 0);
    let saved = first.final_reply("All clear.");
    assert!(saved.calibration.is_none());

    // Legacy checkpoint JSON lacking the optional `calibration` field deserializes cleanly.
    let mut legacy_val = serde_json::to_value(&saved).unwrap();
    legacy_val.as_object_mut().unwrap().remove("calibration");
    let legacy: ConversationCheckpoint = serde_json::from_value(legacy_val).unwrap();
    assert!(legacy.calibration.is_none());
    cfg.validate_checkpoint(&legacy).unwrap();

    // Zero tokens or zero bytes must be rejected by validate_checkpoint.
    let mut bad_tokens = saved.clone();
    bad_tokens.calibration = Some(ContextCalibration {
        tokens: 0,
        bytes: 1000,
    });
    assert!(cfg.validate_checkpoint(&bad_tokens).is_err());

    let mut bad_bytes = saved;
    bad_bytes.calibration = Some(ContextCalibration {
        tokens: 250,
        bytes: 0,
    });
    assert!(cfg.validate_checkpoint(&bad_bytes).is_err());
}
