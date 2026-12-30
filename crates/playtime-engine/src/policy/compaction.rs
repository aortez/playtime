//! Complete-exchange compaction policy. It proposes work; the controller alone
//! admits requests, settles usage, dispatches tools and accepts publication.

use std::collections::VecDeque;

use playtime_core::{RequestId, RequestPurpose, StopReason};
use playtime_protocol::{
    long_work::{
        LongWorkState, check_structured_summary, format_summary_repair_feedback,
        parse_ledger_update_arguments,
    },
    pair_record::PLAYTIME_SUMMARY_PREFIX,
};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use super::failures::{Failures, ModelErrorSource, ToolResultSource};
use super::{Inference, Proposal, View, parse_retry_notice};
use crate::{
    ModelFailure, ModelResponse, ToolRequest,
    compaction::{PolicyConfig, structured_summary_transcript, summary_transcript},
    context::{
        ContextWindow, context_size, fit_tool_result_with_notice, message,
        tool_message_with_images, user_message_with_images,
    },
    conversation::{Budget, ContextPolicy, History, Plan},
};

/// Follows a response that called no tool. Otherwise the next request would end
/// with the model's own message and leave it nothing to answer.
const CONTINUE_NOTICE: &str = "Your last response did not call a tool, so the run continues. Continue independently, or call finish_run alone if the task is finished; ordinary prose does not finish the run.";
/// The same notice for a run that offers no finish_run.
const CONTINUE_TO_LIMIT_NOTICE: &str = "Your last response did not call a tool, so the run continues. Continue independently; the run ends when its time or token budget runs out.";

/// Tells a chat/task turn that its remaining generated-token budget has entered
/// wind-down (or dropped below one full per-call allowance) so the model can
/// save progress and emit a clean final report instead of hitting `token_limit`.
fn low_token_budget_notice(remaining: u64, limit: u64, below_single_call: bool) -> String {
    if below_single_call {
        format!(
            "Turn token budget notice: {remaining} of {limit} generated tokens remain in this turn (below one full call allowance). Stop calling tools and return your final response now."
        )
    } else {
        format!(
            "Turn token budget notice: {remaining} of {limit} generated tokens remain in this turn. Stop starting new exploratory checks, long commands, or helper dispatches, save any required progress, and return your final response now with the evidence already verified."
        )
    }
}

/// Wind-down threshold in milliseconds for long conversation turns (`>= 120s`),
/// giving helpers, reviewers, and workers time to emit a clean final report
/// before hitting `wall_limit`.
fn wall_wind_down_ms(wall_seconds: u64) -> Option<u64> {
    if wall_seconds < 120 {
        return None;
    }
    let warn_seconds = (wall_seconds / 10).clamp(60, 240);
    Some(warn_seconds.saturating_mul(1000))
}

/// Appended to summary instructions on a bounded retry after a summary hit
/// `finish_reason == "length"`.
const SUMMARY_LENGTH_RETRY_ADDENDUM: &str = "RETRY — PREVIOUS SUMMARY TRUNCATED AT THE OUTPUT TOKEN LIMIT: Rewrite the summary from scratch in at most half the length. Use strictly terse bullets, exact file:line paths, and verified numbers/refs only — omit prose explanations, raw diffs, and transcripts — so it finishes well under the output token limit.";

fn wall_deferral_wrap_up_notice(remaining_seconds: u64, wall_seconds: u64) -> String {
    format!(
        "Turn wall-time notice: about {remaining_seconds}s of {wall_seconds}s remain, which is too short to afford another context compaction. Stop starting new exploratory checks or long commands, save any required progress, and return your final response now (use your schema's checkpoint or incomplete/blocked status if required work or verification cannot finish in time)."
    )
}

fn low_wall_budget_notice(remaining_seconds: u64, wall_seconds: u64) -> String {
    format!(
        "Turn wall-time notice: about {remaining_seconds}s of {wall_seconds}s remain in this turn. Stop starting new exploratory checks or long commands, save any required progress, and return your final response now with the evidence already verified."
    )
}

/// Controller notices, then a response and its tool results.
#[derive(Clone)]
struct Exchange {
    request_id: RequestId,
    messages: Vec<Value>,
    failures: Failures,
}

enum Stage {
    Starting,
    Ready,
    Calls,
    Summary {
        older: usize,
        before_bytes: u64,
        input_tokens: u64,
        repair_attempts: u8,
        original_messages: Vec<Value>,
    },
    SummaryRepair {
        older: usize,
        before_bytes: u64,
        input_tokens: u64,
        messages: Vec<Value>,
    },
    Failed(StopReason),
    Published,
}

fn sha256_hex(text: &str) -> String {
    Sha256::digest(text.as_bytes())
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

fn strip_summary_prefix(content: &str) -> &str {
    content
        .strip_prefix(PLAYTIME_SUMMARY_PREFIX)
        .unwrap_or(content)
}

pub(crate) struct Compaction {
    context_policy: ContextPolicy,
    stage: Stage,
    root: Vec<Value>,
    summary: Option<Value>,
    /// Only failures from exchanges already replaced by a summary. Pending
    /// exchanges retain their own bounded observations until that transition.
    failures: Failures,
    exchanges: Vec<Exchange>,
    /// Failed attempts have no response exchange. They travel with the next
    /// successful work exchange, like retry notices, even across compaction.
    pending_failures: Failures,
    current: Option<Exchange>,
    retry_attempt: Option<Value>,
    /// Notices for the next work request. They open its exchange.
    notices: Vec<Value>,
    calls: VecDeque<Value>,
    ordinal: u64,
    observations: VecDeque<(&'static str, Value)>,
    budget_warned: bool,
    wall_warned: bool,
    summary_length_retries: u8,
    long_work: Option<LongWorkState>,
}

impl Compaction {
    pub fn resume(
        &mut self,
        saved: &playtime_protocol::conversation::History,
        input: &str,
        images: &[crate::ImageAttachment],
    ) -> Result<(), playtime_core::InvalidValue> {
        self.root = saved.root.clone();
        self.summary = saved.summary.clone();
        self.failures = Failures::restore(&saved.failures)?;
        self.exchanges = saved
            .exchanges
            .iter()
            .map(|e| {
                Ok(Exchange {
                    request_id: e.request_id.clone(),
                    messages: e.messages.clone(),
                    failures: Failures::restore(&e.failures)?,
                })
            })
            .collect::<Result<_, playtime_core::InvalidValue>>()?;
        self.ordinal = saved.compactions;
        if let Some(long_work) = &saved.long_work {
            self.long_work = Some(long_work.clone());
        }
        self.notices.push(user_message_with_images(input, images));
        Ok(())
    }

    /// Replace (on resume) or seed (on a fresh session) the carried compaction
    /// summary with a caller/supervisor-approved summary.
    pub fn apply_summary_override(
        &mut self,
        override_text: &str,
        fresh: bool,
        structured: bool,
    ) -> Result<(), playtime_core::InvalidValue> {
        let trimmed = override_text.trim();
        if trimmed.is_empty() || override_text.len() > crate::chat::MAX_SUMMARY_OVERRIDE_BYTES {
            return Err(playtime_core::InvalidValue(
                "summary override must be nonempty UTF-8 of at most 32 KiB",
            ));
        }
        let previous_sha256 = self
            .summary
            .as_ref()
            .and_then(|msg| msg["content"].as_str())
            .map(strip_summary_prefix)
            .map(sha256_hex);
        let candidate = message("assistant", format!("{PLAYTIME_SUMMARY_PREFIX}{trimmed}"));
        let fresh_notice = fresh.then(|| {
            message(
                "user",
                "Carry out the task above using the reviewed summary above.",
            )
        });
        if fresh {
            let mut initial = self.work_messages(&self.exchanges, Some(&candidate), &self.failures);
            if let Some(notice) = &fresh_notice {
                initial.push(notice.clone());
            }
            if !self.context_policy.initial_fits(&initial) {
                return Err(playtime_core::InvalidValue(
                    "seeded summary override cannot fit below the compaction trigger with its required reserves",
                ));
            }
        }
        let summary_check =
            structured.then(|| check_structured_summary(trimmed, self.long_work.as_ref()));
        self.summary = Some(candidate);
        if let Some(notice) = fresh_notice {
            self.notices.push(notice);
        }
        self.observations.push_back((
            "summary_overridden",
            json!({
                "previous_summary_sha256": previous_sha256,
                "summary": trimmed,
                "summary_sha256": sha256_hex(trimmed),
                "summary_chars": trimmed.chars().count(),
                "seeded_fresh": fresh,
                "summary_check": summary_check,
            }),
        ));
        Ok(())
    }

    pub fn saved(&self) -> Option<playtime_protocol::conversation::History> {
        if self.current.is_some()
            || !self.calls.is_empty()
            || !self.notices.is_empty()
            || self.pending_failures.message().is_some()
        {
            return None;
        }
        Some(playtime_protocol::conversation::History {
            root: self.root.clone(),
            summary: self.summary.clone(),
            failures: self.failures.saved(),
            exchanges: self
                .exchanges
                .iter()
                .map(|e| playtime_protocol::conversation::Exchange {
                    request_id: e.request_id.clone(),
                    messages: e.messages.clone(),
                    failures: e.failures.saved(),
                })
                .collect(),
            compactions: self.ordinal,
            long_work: self.long_work.clone(),
        })
    }

    pub fn new(config: &PolicyConfig) -> Result<Self, playtime_core::InvalidValue> {
        Self::new_with_images(config, &[])
    }

    pub fn new_with_images(
        config: &PolicyConfig,
        images: &[crate::ImageAttachment],
    ) -> Result<Self, playtime_core::InvalidValue> {
        let long_work = config
            .settings
            .long_work
            .as_ref()
            .map(LongWorkState::from_context);
        Ok(Self {
            context_policy: ContextPolicy::new(
                config.parameters.limits.clone(),
                config.settings.clone(),
                config.tools(),
            )?,
            stage: Stage::Starting,
            root: vec![
                message(
                    "system",
                    format!("{}\n\n{}", config.protocol, config.inventory),
                ),
                user_message_with_images(&config.prompt, images),
            ],
            summary: None,
            failures: Failures::default(),
            exchanges: Vec::new(),
            pending_failures: Failures::default(),
            current: None,
            retry_attempt: None,
            notices: Vec::new(),
            calls: VecDeque::new(),
            ordinal: 0,
            observations: VecDeque::new(),
            budget_warned: false,
            wall_warned: false,
            summary_length_retries: 0,
            long_work,
        })
    }

    pub fn long_work_state(&self) -> Option<&LongWorkState> {
        self.long_work.as_ref()
    }

    pub fn compaction_count(&self) -> u64 {
        self.ordinal
    }

    pub fn push_user_notice(&mut self, text: impl Into<String>) {
        self.notices.push(message("user", text));
    }

    pub fn apply_ledger_update(&mut self, arguments: &Value) -> Value {
        let Some(long_work) = self.long_work.as_mut() else {
            return json!({"ok": false, "error": "long-work ledger is not configured for this run"});
        };
        let request = match parse_ledger_update_arguments(arguments) {
            Ok(req) => req,
            Err(error) => {
                self.observations.push_back((
                    "ledger_update_rejected",
                    json!({"arguments": arguments, "error": error}),
                ));
                return json!({"ok": false, "error": error});
            }
        };
        match long_work.apply_update(&request) {
            Ok(outcome) => {
                self.observations.push_back((
                    "ledger_updated",
                    json!({
                        "id": outcome.item.id,
                        "previous_status": outcome.previous_status,
                        "status": outcome.item.status,
                        "item": outcome.item,
                        "verified_evidence": outcome.verified_evidence,
                        "in_force": outcome.in_force,
                    }),
                ));
                json!({
                    "ok": true,
                    "ledger_revision": outcome.in_force.ledger_revision,
                    "item": outcome.item,
                    "in_force": outcome.in_force,
                })
            }
            Err(error) => {
                self.observations.push_back((
                    "ledger_update_rejected",
                    json!({"arguments": arguments, "error": error}),
                ));
                json!({"ok": false, "error": error})
            }
        }
    }

    fn initial_messages(&self) -> Vec<Value> {
        let mut messages = self.root.clone();
        if let Some(long_work) = &self.long_work {
            messages.push(message("user", long_work.render_pinned_message()));
        }
        messages
    }

    fn messages(
        &self,
        exchanges: &[Exchange],
        summary: Option<&Value>,
        failures: &Failures,
    ) -> Vec<Value> {
        let mut messages = self.initial_messages();
        messages.extend(summary.cloned());
        messages.extend(failures.message());
        messages.extend(
            exchanges
                .iter()
                .flat_map(|exchange| exchange.messages.clone()),
        );
        messages
    }

    /// The next work input. Pending notices belong to the next exchange, so a
    /// summary never covers them.
    fn work_messages(
        &self,
        exchanges: &[Exchange],
        summary: Option<&Value>,
        failures: &Failures,
    ) -> Vec<Value> {
        let mut messages = self.messages(exchanges, summary, failures);
        messages.extend(self.notices.iter().cloned());
        messages
    }

    fn summary_messages(
        &self,
        older: usize,
        config: &PolicyConfig,
        interactive: bool,
    ) -> Vec<Value> {
        let base_instructions = config.settings.effective_summary_instructions();
        let retry_instructions;
        let instructions = if self.summary_length_retries > 0 {
            retry_instructions = format!("{base_instructions}\n\n{SUMMARY_LENGTH_RETRY_ADDENDUM}");
            retry_instructions.as_str()
        } else {
            base_instructions
        };
        if config.settings.recent_exchanges == 0 {
            // Nothing bounds the bytes of the next response, which joins this
            // summary. Extending the measured work prefix lets server usage
            // bound the request instead.
            let mut messages = self.messages(
                &self.exchanges[..older],
                self.summary.as_ref(),
                &self.failures,
            );
            messages.push(message("user", instructions));
            return messages;
        }
        let conversation: Vec<Value> = self
            .failures
            .message()
            .into_iter()
            .chain(
                self.exchanges[..older]
                    .iter()
                    .flat_map(|exchange| exchange.messages.clone()),
            )
            .collect();
        if config.settings.is_structured_summary() {
            let pinned = self
                .long_work
                .as_ref()
                .map(LongWorkState::render_pinned_message);
            let retained = summarize_retained_actions(&self.exchanges[older..]);
            return structured_summary_transcript(
                &config.prompt,
                pinned.as_deref(),
                self.summary
                    .as_ref()
                    .and_then(|summary| summary["content"].as_str()),
                &conversation,
                &retained,
                instructions,
                interactive,
            );
        }
        let render = if interactive {
            crate::compaction::chat_summary_transcript
        } else {
            summary_transcript
        };
        render(
            &config.prompt,
            self.summary
                .as_ref()
                .and_then(|summary| summary["content"].as_str()),
            &conversation,
            instructions,
        )
    }

    pub fn initial_fits(&self) -> bool {
        self.context_policy.initial_fits(&self.initial_messages())
    }

    /// The initial context's uncalibrated size and the bound `initial_fits` keeps
    /// it under.
    pub fn initial_context(&self) -> (u64, u64) {
        let initial = self.initial_messages();
        (
            self.context_policy.initial_size(&initial),
            self.context_policy.initial_limit(),
        )
    }

    pub fn propose(&mut self, view: View<'_>, context: &ContextWindow) -> Proposal {
        match &self.stage {
            Stage::Starting => Proposal::StartWorkspace,
            Stage::Ready => self.next_request(view, context),
            Stage::Calls => self
                .calls
                .pop_front()
                .map_or(Proposal::ResponseComplete, |call| {
                    Proposal::Tool(ToolRequest {
                        name: call["function"]["name"].as_str().unwrap().into(),
                        arguments: call["function"]["arguments"].clone(),
                    })
                }),
            Stage::SummaryRepair { .. } => {
                let Stage::SummaryRepair {
                    older,
                    before_bytes,
                    input_tokens,
                    messages,
                } = std::mem::replace(&mut self.stage, Stage::Ready)
                else {
                    unreachable!();
                };
                self.stage = Stage::Summary {
                    older,
                    before_bytes,
                    input_tokens,
                    repair_attempts: 1,
                    original_messages: Vec::new(),
                };
                Proposal::Infer(Inference {
                    purpose: RequestPurpose::Compaction,
                    messages,
                    tools: Vec::new(),
                })
            }
            Stage::Summary { .. } => unreachable!("summary has a pending model effect"),
            Stage::Failed(reason) => Proposal::Stop(*reason),
            Stage::Published => Proposal::Finish(StopReason::AgentFinished),
        }
    }

    fn next_request(&mut self, view: View<'_>, context: &ContextWindow) -> Proposal {
        let history = CompactionHistory {
            policy: self,
            config: view.config.compaction.as_ref().unwrap(),
            interactive: view.config.conversation.is_some(),
        };
        let facts = view.facts;
        let budget = Budget {
            remaining_tokens: facts.remaining_tokens,
            remaining_ms: facts.remaining_ms,
            model_ms: facts.model_ms,
            known_generated_tokens: facts.known_generated_tokens,
            prefill_ms: facts.prefill_ms,
            prefill_tokens: facts.prefill_tokens,
            decode_ms: facts.decode_ms,
            decode_tokens: facts.decode_tokens,
        };
        match self.context_policy.plan(&history, context, budget) {
            Plan::Work {
                mut messages,
                deferred,
            } => {
                self.summary_length_retries = 0;
                if let Some(deferred) = deferred {
                    let is_wall_deferral =
                        deferred.reason == crate::conversation::DeferralReason::WallBudget;
                    self.observations.push_back((
                        "compaction_deferred",
                        json!({
                            "ordinal":self.ordinal + 1, "reason":deferred.reason.as_str(),
                            "remaining_tokens":facts.remaining_tokens,
                            "remaining_ms":facts.remaining_ms,
                            "expected_summary_ms":deferred.expected_ms,
                            "summary_input_bound":deferred.summary.input_tokens,
                            "summary_estimate_basis":deferred.summary.basis,
                            "input_bound":deferred.work.input_tokens,
                            "estimate_basis":deferred.work.basis,
                            "projected_tokens":deferred.projected_tokens,
                            "model_ms":facts.model_ms,
                            "known_generated_tokens":facts.known_generated_tokens
                        }),
                    ));
                    if is_wall_deferral && !self.wall_warned && view.config.conversation.is_some() {
                        let notice = message(
                            "user",
                            wall_deferral_wrap_up_notice(
                                facts.remaining_ms.div_ceil(1000),
                                facts.wall_budget_ms / 1000,
                            ),
                        );
                        self.notices.push(notice.clone());
                        messages.push(notice);
                        self.wall_warned = true;
                    }
                }
                Proposal::Infer(Inference {
                    purpose: RequestPurpose::Work,
                    messages,
                    tools: self.context_policy.tools().to_vec(),
                })
            }
            Plan::Summarize(plan) => {
                self.ordinal += 1;
                let older = plan.older_exchanges;
                self.observations.push_back(("compaction_planned", json!({
                    "ordinal":self.ordinal,
                    "source_requests":self.exchanges[..older].iter().map(|e| &e.request_id).collect::<Vec<_>>(),
                    "retained_requests":self.exchanges[older..].iter().map(|e| &e.request_id).collect::<Vec<_>>(),
                    "previous_summary":self.summary,
                    "before_messages":plan.before_messages,
                    "input_bound":plan.work.input_tokens,
                    "estimate_basis":plan.work.basis,
                    "projected_tokens":plan.projected_tokens,
                    "summary_input_bound":plan.summary.input_tokens,
                    "summary_estimate_basis":plan.summary.basis,
                    "progress_input_bytes":plan.before_bytes,
                    "calibration":facts.calibration
                })));
                let structured = view
                    .config
                    .compaction
                    .as_ref()
                    .is_some_and(|c| c.settings.is_structured_summary());
                self.stage = Stage::Summary {
                    older,
                    before_bytes: plan.before_bytes,
                    input_tokens: plan.summary.input_tokens,
                    repair_attempts: 0,
                    original_messages: if structured {
                        plan.messages.clone()
                    } else {
                        Vec::new()
                    },
                };
                Proposal::Infer(Inference {
                    purpose: RequestPurpose::Compaction,
                    messages: plan.messages,
                    tools: Vec::new(),
                })
            }
            Plan::Stop {
                reason,
                detail: Some(detail),
            } => self.reject(reason, detail),
            Plan::Stop {
                reason,
                detail: None,
            } => Proposal::Stop(reason),
        }
    }

    fn reject(&mut self, reason: StopReason, detail: &'static str) -> Proposal {
        self.observations.push_back((
            "compaction_rejected",
            json!({"ordinal":self.ordinal,"reason":reason,"detail":detail}),
        ));
        self.stage = Stage::Failed(reason);
        Proposal::Stop(reason)
    }

    pub fn model_response(
        &mut self,
        view: View<'_>,
        request_id: RequestId,
        response: ModelResponse,
    ) {
        if matches!(self.stage, Stage::Summary { .. }) {
            let Stage::Summary {
                older,
                before_bytes,
                input_tokens,
                repair_attempts,
                original_messages,
            } = std::mem::replace(&mut self.stage, Stage::Ready)
            else {
                unreachable!();
            };
            let summary = response.message["content"].as_str().unwrap_or("");
            let structured = view
                .config
                .compaction
                .as_ref()
                .is_some_and(|c| c.settings.is_structured_summary());
            let empty = summary.trim().is_empty();
            let mut repair_skipped: Option<&'static str> = None;
            let structured_eval = if structured {
                let report = check_structured_summary(summary, self.long_work.as_ref());
                let previous_body = self
                    .summary
                    .as_ref()
                    .and_then(|msg| msg["content"].as_str())
                    .map(strip_summary_prefix);
                let span_had_work = self.exchanges[..older].iter().any(|exchange| {
                    exchange.messages.iter().any(|msg| {
                        msg["role"] == "tool"
                            && matches!(
                                msg["tool_name"].as_str(),
                                Some(
                                    "write_file"
                                        | "exec"
                                        | "update_ledger"
                                        | "assign_helper"
                                        | "wait_events"
                                        | "read_helper_report"
                                        | "diff_helper_claims"
                                        | "cancel_helper"
                                )
                            )
                    })
                });
                let stale_unchanged = !empty
                    && span_had_work
                    && previous_body.is_some_and(|prev| prev.trim() == summary.trim());
                let needs_repair = empty || !report.ok || stale_unchanged;
                if needs_repair && repair_attempts == 0 {
                    let feedback = format_summary_repair_feedback(&report, empty, stale_unchanged);
                    let mut repair_messages = original_messages;
                    repair_messages.push(message("assistant", summary));
                    repair_messages.push(message("user", feedback));
                    if view.facts.remaining_tokens >= self.context_policy.summary_tokens()
                        && self
                            .context_policy
                            .summary_messages_fit(&repair_messages, view.facts.calibration)
                    {
                        self.observations.push_back((
                            "summary_repair_requested",
                            json!({
                                "ordinal": self.ordinal,
                                "summary_request_id": request_id,
                                "empty": empty,
                                "stale_unchanged": stale_unchanged,
                                "rejected_summary_chars": summary.chars().count(),
                                "report": report,
                            }),
                        ));
                        self.stage = Stage::SummaryRepair {
                            older,
                            before_bytes,
                            input_tokens,
                            messages: repair_messages,
                        };
                        return;
                    }
                    repair_skipped = Some("budget_or_fit");
                }
                Some((report, stale_unchanged))
            } else {
                None
            };
            if empty {
                self.reject(
                    StopReason::CompactionFailed,
                    "summary has no final-answer content",
                );
                return;
            }
            let candidate = message("assistant", format!("{PLAYTIME_SUMMARY_PREFIX}{summary}"));
            let mut failures = self.failures.clone();
            for exchange in &self.exchanges[..older] {
                failures.extend(&exchange.failures);
            }
            let after = self.work_messages(&self.exchanges[older..], Some(&candidate), &failures);
            let has_more_older = self.exchanges.len().saturating_sub(older)
                > usize::from(self.context_policy.recent_exchanges());
            let replacement = match self.context_policy.replacement_with_remaining(
                before_bytes,
                &after,
                view.facts.calibration,
                has_more_older,
            ) {
                Ok(replacement) => replacement,
                Err(error) => {
                    self.reject(StopReason::CompactionNoProgress, error.0);
                    return;
                }
            };
            let mut applied = json!({
                "ordinal":self.ordinal, "summary_request_id":request_id,
                "summary":summary, "messages":after, "input_bound":replacement.input_tokens,
                "estimate_basis":replacement.basis, "input_bytes":replacement.input_bytes,
                "projected_tokens":replacement.projected_tokens, "before_progress_input_bytes":before_bytes
            });
            if let Some(long_work) = &self.long_work {
                applied["in_force"] = json!(long_work.in_force());
            }
            self.observations.push_back(("compaction_applied", applied));
            if let Some((report, stale_unchanged)) = structured_eval {
                let mut checked = json!({
                    "ordinal": self.ordinal,
                    "summary_request_id": request_id,
                    "report": report,
                    "in_force": self.long_work.as_ref().map(LongWorkState::in_force),
                    "repair_attempted": repair_attempts > 0,
                    "repaired": repair_attempts > 0 && report.ok && !stale_unchanged,
                });
                if stale_unchanged {
                    checked["stale_unchanged"] = json!(true);
                }
                if let Some(reason) = repair_skipped {
                    checked["repair_skipped"] = json!(reason);
                }
                self.observations.push_back(("summary_checked", checked));
            }
            self.exchanges.drain(..older);
            self.summary = Some(candidate);
            self.failures = failures;
            self.summary_length_retries = 0;
            self.stage = Stage::Ready;
            if view.config.conversation.is_some() {
                self.maybe_warn_budgets(view);
            }
        } else {
            self.calls = response.message["tool_calls"]
                .as_array()
                .cloned()
                .unwrap_or_default()
                .into();
            self.current = Some(Exchange {
                request_id,
                messages: self.notices.drain(..).chain([response.message]).collect(),
                failures: std::mem::take(&mut self.pending_failures),
            });
            self.stage = Stage::Calls;
        }
    }

    pub fn fit_result(
        &self,
        view: View<'_>,
        name: &str,
        original: &Value,
        images: &[crate::ImageAttachment],
    ) -> Value {
        let used: u64 = self
            .current
            .as_ref()
            .unwrap()
            .messages
            .iter()
            .filter(|message| message["role"] == "tool")
            .map(|message| context_size(message).0)
            .sum();
        let available = view
            .config
            .parameters
            .limits
            .output_bytes
            .get()
            .saturating_sub(used);
        let quota = available / (self.calls.len() as u64 + 1);
        let image_overhead = crate::context::tool_message_image_overhead(name, images);
        let plain_quota = quota.saturating_sub(image_overhead);
        fit_tool_result_with_notice(
            name,
            original.clone(),
            plain_quota,
            "Tool output shortened to fit the exchange allowance.",
        )
    }
    pub fn tool_result(
        &mut self,
        tool: &ToolRequest,
        original: &Value,
        result: &Value,
        images: &[crate::ImageAttachment],
        source: ToolResultSource,
    ) {
        if let Some(long_work) = &mut self.long_work {
            long_work
                .observed
                .observe_tool_result(&tool.name, &tool.arguments, original);
        }
        let exchange = self.current.as_mut().unwrap();
        exchange
            .failures
            .observe(&exchange.request_id, tool, original, source);
        exchange
            .messages
            .push(tool_message_with_images(&tool.name, result, images));
    }
    /// A parse failure is retried, as in memento, for a work request or a
    /// summary. A summary answered with tool calls is retried the same way:
    /// parsed or not, the model took the summary request for a work turn.
    /// Other summary failures still stop.
    pub fn retries(&self, view: View<'_>, error: &ModelFailure) -> bool {
        let recoverable = match error {
            ModelFailure::Parse(_) => matches!(self.stage, Stage::Ready | Stage::Summary { .. }),
            ModelFailure::SummaryTools(_) => matches!(self.stage, Stage::Summary { .. }),
            ModelFailure::SummaryTruncated(_) => {
                let Stage::Summary { input_tokens, .. } = self.stage else {
                    return false;
                };
                let facts = view.facts;
                let budget = Budget {
                    remaining_tokens: facts.remaining_tokens,
                    remaining_ms: facts.remaining_ms,
                    model_ms: facts.model_ms,
                    known_generated_tokens: facts.known_generated_tokens,
                    prefill_ms: facts.prefill_ms,
                    prefill_tokens: facts.prefill_tokens,
                    decode_ms: facts.decode_ms,
                    decode_tokens: facts.decode_tokens,
                };
                self.summary_length_retries == 0
                    && facts.remaining_tokens
                        >= self
                            .context_policy
                            .summary_tokens()
                            .saturating_add(view.config.parameters.limits.tokens_per_call.get())
                    && self
                        .context_policy
                        .summary_retry_has_wall_budget(budget, input_tokens)
            }
            ModelFailure::ToolBatchLimit(_) => matches!(self.stage, Stage::Ready),
            _ => false,
        };
        recoverable && view.facts.parse_streak <= crate::compaction::TOOL_PARSE_RETRIES
    }
    /// Work retries include bounded rejected-attempt data. Summary retries
    /// preserve their tool-free input and compaction ordinal.
    pub fn retry(&mut self, error: &ModelFailure) {
        if let Stage::Summary { .. } = self.stage {
            // The compaction is planned again, so its checks see the failed
            // attempt's charge, and keeps its ordinal. The work notice would
            // describe a response the next exchange never had.
            self.ordinal -= 1;
            if matches!(error, ModelFailure::SummaryTruncated(_)) {
                self.summary_length_retries = self.summary_length_retries.saturating_add(1);
            }
        } else {
            self.notices.push(
                self.retry_attempt
                    .take()
                    .unwrap_or_else(|| message("user", parse_retry_notice(error))),
            );
        }
    }
    pub fn model_error(
        &mut self,
        request: &crate::RequestContext,
        error: &ModelFailure,
        source: ModelErrorSource,
    ) {
        self.pending_failures.observe_model(request, error, source);
        if request.purpose == RequestPurpose::Work {
            self.retry_attempt = super::retry_attempt::message(request, error);
        }
    }
    fn maybe_warn_budgets(&mut self, view: View<'_>) {
        let limits = &view.config.parameters.limits;
        let remaining = view.facts.remaining_tokens;
        let threshold = self.context_policy.token_wind_down_threshold();
        if !self.budget_warned && remaining > 0 && remaining < threshold {
            self.notices.push(message(
                "user",
                low_token_budget_notice(
                    remaining,
                    limits.generated_tokens.get(),
                    remaining < limits.tokens_per_call.get(),
                ),
            ));
            self.budget_warned = true;
        }
        let wall_budget_seconds = view.facts.wall_budget_ms / 1000;
        if !self.wall_warned
            && let Some(threshold_ms) = wall_wind_down_ms(wall_budget_seconds)
            && view.facts.remaining_ms > 0
            && view.facts.remaining_ms <= threshold_ms
        {
            self.notices.push(message(
                "user",
                low_wall_budget_notice(view.facts.remaining_ms.div_ceil(1000), wall_budget_seconds),
            ));
            self.wall_warned = true;
        }
    }
    pub fn after_response(&mut self, view: View<'_>) {
        // A retried request left no response, so it adds no exchange.
        if let Some(exchange) = self.current.take() {
            let last_role = exchange.messages.last().unwrap()["role"].as_str();
            if last_role == Some("assistant") && view.config.conversation.is_none() {
                let config = view.config.compaction.as_ref().unwrap();
                self.notices.push(message(
                    "user",
                    if config.settings.allow_finish_run {
                        CONTINUE_NOTICE
                    } else {
                        CONTINUE_TO_LIMIT_NOTICE
                    },
                ));
            } else if last_role == Some("tool") && view.config.conversation.is_some() {
                self.maybe_warn_budgets(view);
            }
            self.exchanges.push(exchange);
        }
        self.stage = Stage::Ready;
    }
    pub fn started(&mut self) {
        self.stage = Stage::Ready;
    }
    pub fn published(&mut self) {
        self.stage = Stage::Published;
    }
    pub fn stopped(&mut self) {
        self.calls.clear();
    }
    pub fn take_observations(&mut self) -> Vec<(&'static str, Value)> {
        self.observations.drain(..).collect()
    }
}

pub(crate) fn validate_chat_history(
    config: &crate::chat::ConversationConfig,
    history: &playtime_protocol::conversation::History,
) -> Result<(), playtime_core::InvalidValue> {
    use playtime_core::InvalidValue;
    let invalid = || InvalidValue("saved chat history contains an invalid or incomplete exchange");
    let text = |m: &Value, role: &str| {
        m["role"] == role && m["content"].is_string() && m.get("tool_calls").is_none()
    };
    let multimodal = |m: &Value, role: &str, nonempty_text: bool| {
        m["role"] == role
            && crate::media::valid_content(&m["content"], nonempty_text)
            && m.get("tool_calls").is_none()
    };
    if history.root.len() != 2
        || history.root[0]
            != message(
                "system",
                format!("{}\n\n{}", config.instructions, config.inventory),
            )
        || !multimodal(&history.root[1], "user", true)
        || history
            .summary
            .as_ref()
            .is_some_and(|s| !text(s, "assistant"))
        || history.exchanges.is_empty()
    {
        return Err(invalid());
    }
    Failures::restore(&history.failures)?;
    match (&config.compaction.long_work, &history.long_work) {
        (None, None) => {}
        (Some(expected), Some(saved)) => {
            saved.validate()?;
            if saved.mission != expected.mission || saved.rules != expected.rules {
                return Err(invalid());
            }
        }
        _ => return Err(invalid()),
    }
    let mut ids = std::collections::BTreeSet::new();
    for exchange in &history.exchanges {
        if !ids.insert(&exchange.request_id) {
            return Err(invalid());
        }
        Failures::restore(&exchange.failures)?;
        let mut messages = exchange.messages.iter().peekable();
        while messages
            .peek()
            .is_some_and(|m| multimodal(m, "user", false))
        {
            messages.next();
        }
        let response = messages.next().ok_or_else(invalid)?;
        if !crate::validation::valid_message(response) {
            return Err(invalid());
        }
        let calls = response["tool_calls"]
            .as_array()
            .map_or(&[][..], Vec::as_slice);
        if calls.len() > 8 {
            return Err(invalid());
        }
        for call in calls {
            let result = messages.next().ok_or_else(invalid)?;
            if !multimodal(result, "tool", false)
                || !call["function"]["name"].is_string()
                || result["tool_name"] != call["function"]["name"]
            {
                return Err(invalid());
            }
        }
        if messages.next().is_some() {
            return Err(invalid());
        }
    }
    let final_message = history
        .exchanges
        .last()
        .unwrap()
        .messages
        .last()
        .ok_or_else(invalid)?;
    if final_message["role"] != "assistant"
        || final_message["content"]
            .as_str()
            .is_none_or(|c| c.trim().is_empty())
        || final_message["tool_calls"]
            .as_array()
            .is_some_and(|c| !c.is_empty())
    {
        return Err(invalid());
    }
    Ok(())
}

/// Supplies complete exchanges and preserved facts to the shared planner.
struct CompactionHistory<'a> {
    policy: &'a Compaction,
    config: &'a PolicyConfig,
    interactive: bool,
}

impl History for CompactionHistory<'_> {
    fn complete_exchanges(&self) -> usize {
        self.policy.exchanges.len()
    }

    fn work_messages(&self) -> Vec<Value> {
        self.policy.work_messages(
            &self.policy.exchanges,
            self.policy.summary.as_ref(),
            &self.policy.failures,
        )
    }

    fn summary_messages(&self, older: usize) -> Vec<Value> {
        self.policy
            .summary_messages(older, self.config, self.interactive)
    }
}

fn summarize_retained_actions(retained: &[Exchange]) -> Vec<String> {
    const MAX_ACTIONS: usize = 16;
    const MAX_CMD_CHARS: usize = 120;
    const MAX_ERR_CHARS: usize = 120;
    let mut actions = Vec::new();
    for exchange in retained {
        for (msg_idx, msg) in exchange.messages.iter().enumerate() {
            let Some(calls) = msg["tool_calls"].as_array() else {
                continue;
            };
            let tool_results = &exchange.messages[msg_idx + 1..];
            for (call_idx, call) in calls.iter().enumerate() {
                if actions.len() >= MAX_ACTIONS {
                    return actions;
                }
                let name = call["function"]["name"].as_str().unwrap_or("unknown");
                let args = &call["function"]["arguments"];
                let parsed_result: Option<Value> = tool_results
                    .get(call_idx)
                    .filter(|m| m["role"] == "tool")
                    .and_then(|m| m["content"].as_str())
                    .and_then(|s| serde_json::from_str(s).ok());
                let summary = match name {
                    "write_file" => {
                        let path = args["path"].as_str().unwrap_or("(unknown path)");
                        if parsed_result
                            .as_ref()
                            .is_some_and(|r| r.get("error").is_some())
                        {
                            format!("write_file {path} (ERROR)")
                        } else {
                            format!("write_file {path} (ok)")
                        }
                    }
                    "read_file" => {
                        let path = args["path"].as_str().unwrap_or("(unknown path)");
                        if parsed_result
                            .as_ref()
                            .is_some_and(|r| r.get("error").is_some())
                        {
                            format!("read_file {path} (ERROR)")
                        } else {
                            format!("read_file {path} (ok)")
                        }
                    }
                    "update_ledger" => {
                        let id = args["id"].as_str().unwrap_or("?");
                        let status = args["status"].as_str().unwrap_or("?");
                        match parsed_result.as_ref() {
                            Some(res) if res["ok"] == true => {
                                format!("update_ledger {id} -> {status} (accepted)")
                            }
                            Some(res) => {
                                let err = res["error"].as_str().unwrap_or("rejected");
                                let clipped: String = err.chars().take(MAX_ERR_CHARS).collect();
                                if err.chars().count() > MAX_ERR_CHARS {
                                    format!(
                                        "update_ledger {id} -> {status} (REJECTED — NOT applied: {clipped}…)"
                                    )
                                } else {
                                    format!(
                                        "update_ledger {id} -> {status} (REJECTED — NOT applied: {clipped})"
                                    )
                                }
                            }
                            None => format!("update_ledger {id} -> {status}"),
                        }
                    }
                    "exec" => {
                        let cmd = args["command"]
                            .as_str()
                            .unwrap_or("")
                            .split_whitespace()
                            .collect::<Vec<_>>()
                            .join(" ");
                        let clipped: String = cmd.chars().take(MAX_CMD_CHARS).collect();
                        let base = if cmd.chars().count() > MAX_CMD_CHARS {
                            format!("exec {clipped}…")
                        } else {
                            format!("exec {clipped}")
                        };
                        match parsed_result.as_ref() {
                            Some(res) if res.get("error").is_some() => format!("{base} (ERROR)"),
                            Some(res) if res["exit_code"].as_i64() == Some(0) => {
                                if let Some(ev) = res["evidence_log_path"].as_str() {
                                    format!("{base} (exit 0, ref:{ev})")
                                } else {
                                    format!("{base} (exit 0)")
                                }
                            }
                            Some(res) if res["exit_code"].as_i64().is_some() => format!(
                                "{base} (FAILED exit {})",
                                res["exit_code"].as_i64().unwrap()
                            ),
                            _ => base,
                        }
                    }
                    other => other.to_owned(),
                };
                actions.push(summary);
            }
        }
    }
    actions
}
