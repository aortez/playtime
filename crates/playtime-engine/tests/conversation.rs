use playtime_core::{CommonLimits, StopReason};
use playtime_engine::{
    compaction::{CompactionSettings, summary_transcript},
    conversation::{Budget, ContextPolicy, ContextWindow, DeferralReason, History, Plan},
};
use serde_json::{Value, json};

/// A standalone caller's history, with no experiment configuration or archive.
#[derive(Clone)]
struct Chat {
    root: Vec<Value>,
    exchanges: Vec<Vec<Value>>,
    summary: Option<String>,
    follow_up: String,
}

impl History for Chat {
    fn complete_exchanges(&self) -> usize {
        self.exchanges.len()
    }

    fn work_messages(&self) -> Vec<Value> {
        let mut messages = self.root.clone();
        if let Some(summary) = &self.summary {
            messages.push(json!({"role":"assistant", "content":summary}));
        }
        messages.extend(self.exchanges.iter().flatten().cloned());
        messages.push(json!({"role":"user", "content":self.follow_up}));
        messages
    }

    fn summary_messages(&self, older: usize) -> Vec<Value> {
        summary_transcript(
            self.root[1]["content"].as_str().unwrap(),
            self.summary.as_deref(),
            &self.exchanges[..older]
                .iter()
                .flatten()
                .cloned()
                .collect::<Vec<_>>(),
            "Keep task constraints and distinguish checked results from guesses.",
        )
    }
}

fn policy() -> ContextPolicy {
    ContextPolicy::new(
        CommonLimits {
            wall_seconds: 120.try_into().unwrap(),
            generated_tokens: 4096.try_into().unwrap(),
            tokens_per_call: 512.try_into().unwrap(),
            context_tokens: 16384.try_into().unwrap(),
            model_seconds: 30.try_into().unwrap(),
            command_seconds: 10.try_into().unwrap(),
            output_bytes: 1024.try_into().unwrap(),
            log_bytes: 65536.try_into().unwrap(),
        },
        CompactionSettings {
            trigger_percent: 50,
            recent_exchanges: 1,
            summary_tokens: 128.try_into().unwrap(),
            ..CompactionSettings::default()
        },
        vec![json!({"type":"function", "function":{"name":"read_file"}})],
    )
    .unwrap()
}

fn budget() -> Budget {
    Budget {
        remaining_tokens: 4096,
        remaining_ms: 120000,
        model_ms: 0,
        known_generated_tokens: 0,
        prefill_ms: 0,
        prefill_tokens: 0,
        decode_ms: 0,
        decode_tokens: 0,
    }
}

fn chat() -> Chat {
    Chat {
        root: vec![
            json!({"role":"system", "content":"Use only the selected workspace."}),
            json!({"role":"user", "content":"Fix the parser without changing its public API."}),
        ],
        exchanges: (0..3).map(|index| vec![
            json!({"role":"assistant", "tool_calls":[{
                "function":{"name":"read_file", "arguments":{"path":format!("part-{index}")}}
            }]}),
            json!({"role":"tool", "tool_name":"read_file", "content":"x".repeat(2800)}),
        ]).collect(),
        summary: None,
        follow_up: "Preserve the existing error messages too.".into(),
    }
}

#[test]
fn the_initial_context_fits_only_under_its_limit() {
    let policy = policy();
    let root = |bytes: usize| {
        vec![
            json!({"role":"system", "content":"Use only the selected workspace."}),
            json!({"role":"user", "content":"x".repeat(bytes)}),
        ]
    };
    let limit = policy.initial_limit();
    // Half of the 16,384-token context, less one 512-token reply, is tighter here
    // than the work reserve.
    assert_eq!(limit, 16384 / 2 - 512);
    let largest = (limit - 1 - policy.initial_size(&root(0))) as usize;
    assert_eq!(policy.initial_size(&root(largest)), limit - 1);
    assert!(policy.initial_fits(&root(largest)));
    assert!(!policy.initial_fits(&root(largest + 1)));
}

#[test]
fn a_standalone_caller_compacts_then_continues_the_same_conversation() {
    let policy = policy();
    let mut chat = chat();
    let context = ContextWindow::default();
    assert!(policy.initial_fits(&chat.root));
    let Plan::Summarize(plan) = policy.plan(&chat, &context, budget()) else {
        panic!("expected a summary of the older complete exchanges");
    };
    assert_eq!(plan.older_exchanges, 2);
    assert_eq!(plan.before_messages, chat.work_messages());
    let transcript = plan.messages[1]["content"].as_str().unwrap();
    assert!(transcript.contains("part-0"));
    assert!(transcript.contains("part-1"));
    assert!(!transcript.contains("part-2"));
    assert!(!transcript.contains(&chat.follow_up));

    // Validate before accepting the summary or discarding any exchange.
    assert!(
        policy
            .replacement(plan.before_bytes, &plan.before_messages, None)
            .is_err()
    );
    let retained = chat.exchanges[plan.older_exchanges..].to_vec();
    let candidate = Chat {
        root: chat.root.clone(),
        exchanges: retained.clone(),
        summary: Some("Read the first two parts; keep the parser's public API.".into()),
        follow_up: chat.follow_up.clone(),
    };
    let replacement = candidate.work_messages();
    policy
        .replacement(plan.before_bytes, &replacement, None)
        .unwrap();
    chat = candidate;
    let Plan::Work {
        messages,
        deferred: None,
    } = policy.plan(&chat, &context, budget())
    else {
        panic!("the compacted conversation must have room to continue");
    };
    assert_eq!(messages, replacement);
    assert_eq!(&messages[..2], chat.root);
    assert_eq!(&messages[3..5], retained[0]);
    assert_eq!(messages.last().unwrap()["content"], chat.follow_up);
}

#[test]
fn a_caller_cannot_plan_a_summary_without_budget_for_continued_work() {
    let chat = chat();
    let before = chat.work_messages();
    let mut remaining = budget();
    remaining.remaining_tokens = 128 + 512 - 1;
    // Past only the preference trigger with context headroom left, work defers
    // compaction so the caller can wrap up instead of stopping early.
    assert!(matches!(
        policy().plan(&chat, &ContextWindow::default(), remaining),
        Plan::Work {
            deferred: Some(deferred),
            ..
        } if deferred.reason == DeferralReason::TokenBudget
    ));
    // Once context reaches the hard fit boundary, a summary is mandatory and
    // must stop with TokenLimit when budget cannot cover summary + continued work.
    let mut full_chat = chat.clone();
    full_chat.exchanges.extend((3..6).map(|index| {
        vec![
            json!({"role":"assistant", "tool_calls":[{
                "function":{"name":"read_file", "arguments":{"path":format!("part-{index}")}}
            }]}),
            json!({"role":"tool", "tool_name":"read_file", "content":"x".repeat(2800)}),
        ]
    }));
    assert!(matches!(
        policy().plan(&full_chat, &ContextWindow::default(), remaining),
        Plan::Stop {
            reason: StopReason::TokenLimit,
            detail: Some(_)
        }
    ));
    assert_eq!(chat.work_messages(), before);
}

#[test]
fn prefix_compaction_summarizes_largest_fitting_prefix_when_full_older_exceeds_window() {
    let policy = policy();
    let long_chat = Chat {
        root: vec![
            json!({"role":"system", "content":"Use only the selected workspace."}),
            json!({"role":"user", "content":"Fix the parser without changing its public API."}),
        ],
        exchanges: (0..8)
            .map(|index| {
                vec![
                    json!({"role":"assistant", "tool_calls":[{
                        "function":{"name":"read_file", "arguments":{"path":format!("part-{index}")}}
                    }]}),
                    json!({"role":"tool", "tool_name":"read_file", "content":"x".repeat(2600)}),
                ]
            })
            .collect(),
        summary: None,
        follow_up: "Finish cleanly.".into(),
    };
    let context = ContextWindow::default();
    let Plan::Summarize(plan) = policy.plan(&long_chat, &context, budget()) else {
        panic!("expected a prefix summary plan instead of immediate ContextLimit");
    };
    assert!(
        (1..7).contains(&plan.older_exchanges),
        "expected strict prefix 1..7, got {}",
        plan.older_exchanges
    );
    let transcript = plan.messages[1]["content"].as_str().unwrap();
    assert!(transcript.contains("part-0"));
    assert!(!transcript.contains("part-6"));

    // A single exchange that exceeds the entire summary window still stops cleanly.
    let single_huge = Chat {
        root: long_chat.root.clone(),
        exchanges: vec![
            vec![json!({"role":"assistant", "content":"a".repeat(20_000)})],
            vec![json!({"role":"assistant", "content":"recent"})],
        ],
        summary: None,
        follow_up: "Finish cleanly.".into(),
    };
    assert!(matches!(
        policy.plan(&single_huge, &context, budget()),
        Plan::Stop {
            reason: StopReason::ContextLimit,
            detail: Some(_)
        }
    ));
}

#[test]
fn separate_prefill_and_decode_timing_avoids_false_wall_deferral() {
    let policy = ContextPolicy::new(
        CommonLimits {
            wall_seconds: 1200.try_into().unwrap(),
            generated_tokens: 163_840.try_into().unwrap(),
            tokens_per_call: 8_192.try_into().unwrap(),
            context_tokens: 262_144.try_into().unwrap(),
            model_seconds: 300.try_into().unwrap(),
            command_seconds: 60.try_into().unwrap(),
            output_bytes: 4096.try_into().unwrap(),
            log_bytes: 1_048_576.try_into().unwrap(),
        },
        CompactionSettings {
            trigger_percent: 75,
            recent_exchanges: 1,
            summary_tokens: 8_192.try_into().unwrap(),
            ..CompactionSettings::default()
        },
        vec![json!({"type":"function", "function":{"name":"read_file"}})],
    )
    .unwrap();
    // Build a chat past the 75% trigger (~200K uncalibrated bytes -> ~200K input tokens)
    // but safely below the mandatory hard boundary.
    let big_chat = Chat {
        root: vec![
            json!({"role":"system", "content":"Review the candidate."}),
            json!({"role":"user", "content":"Check every claim."}),
        ],
        exchanges: (0..4)
            .map(|index| {
                vec![
                    json!({"role":"assistant", "tool_calls":[{
                        "function":{"name":"read_file", "arguments":{"path":format!("part-{index}")}}
                    }]}),
                    json!({"role":"tool", "tool_name":"read_file", "content":"x".repeat(49_500)}),
                ]
            })
            .collect(),
        summary: None,
        follow_up: "Finish review.".into(),
    };
    let context = ContextWindow::default();
    // Reproduce Review 3's blended pace: 650s model_ms across 22K tokens (~30 ms/tok),
    // with 360s remaining. Without separate prefill/decode timings, blended PROMPT_SPEEDUP=10
    // estimates ~150K*3ms + 8K*30ms ≈ 690s and falsely defers compaction.
    let blended_only = Budget {
        remaining_tokens: 140_000,
        remaining_ms: 360_000,
        model_ms: 650_000,
        known_generated_tokens: 22_000,
        prefill_ms: 0,
        prefill_tokens: 0,
        decode_ms: 0,
        decode_tokens: 0,
    };
    assert!(matches!(
        policy.plan(&big_chat, &context, blended_only),
        Plan::Work {
            deferred: Some(deferred),
            ..
        } if deferred.reason == DeferralReason::WallBudget
    ));
    // With observed streamed timings (prefill ~2000 tok/s, decode ~50 tok/s):
    // ~150K / 2000 = 75s prefill + 8192 / 50 = 164s decode ≈ 239s < 360s -> summarizes!
    let split_timings = Budget {
        prefill_ms: 50_000,
        prefill_tokens: 100_000,
        decode_ms: 440_000,
        decode_tokens: 22_000,
        ..blended_only
    };
    assert!(matches!(
        policy.plan(&big_chat, &context, split_timings),
        Plan::Summarize(_)
    ));
    // When remaining_ms truly is below the split estimate (e.g. 180s < ~239s),
    // preference compaction still defers on WallBudget.
    let genuinely_tight = Budget {
        remaining_ms: 180_000,
        ..split_timings
    };
    assert!(matches!(
        policy.plan(&big_chat, &context, genuinely_tight),
        Plan::Work {
            deferred: Some(deferred),
            ..
        } if deferred.reason == DeferralReason::WallBudget
    ));
}
