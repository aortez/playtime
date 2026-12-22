//! Context planning shared by experiment policies and future interactive callers.
//!
//! This component has no workspace, archive or inference-server dependency. It
//! decides when complete exchanges need a summary and validates the replacement.
//! The caller still owns dispatch, usage settlement, deadlines and tool execution.

use playtime_core::{CommonLimits, InvalidValue, StopReason};
use serde_json::{Value, json};

use crate::{
    compaction::{CompactionSettings, work_reserve},
    context::{calibrated_tokens, context_size, context_weight, encoded_size},
};

pub use crate::context::{Calibration, ContextWindow};

const PROMPT_SPEEDUP: u64 = 10;
/// Conservative prompt-to-decode throughput ratio used from pure observed
/// decode pace before a bulk/compaction prefill has been measured directly.
const BULK_PROMPT_SPEEDUP: u64 = 20;
/// Minimal follow-up reply decode margin reserved when deciding whether enough
/// wall time remains to retry a truncated compaction summary.
const RETRY_FOLLOWUP_TOKENS: u64 = 1024;
const PACE_MINIMUM_MS: u64 = 10_000;

/// A caller-owned transcript. An exchange includes an assistant response and
/// all its tool results; a pending tool batch must never appear in this view.
/// System/task instructions and pending user input remain in `work_messages`.
pub trait History {
    fn complete_exchanges(&self) -> usize;
    fn work_messages(&self) -> Vec<Value>;
    /// Summarize the oldest `older` complete exchanges, with the original task,
    /// previous summary and summary instructions included by the caller.
    fn summary_messages(&self, older: usize) -> Vec<Value>;
}

/// Runtime observations, not grants to spend tokens or execute effects.
#[derive(Clone, Copy, Debug)]
pub struct Budget {
    pub remaining_tokens: u64,
    pub remaining_ms: u64,
    pub model_ms: u64,
    pub known_generated_tokens: u64,
    /// Observed prefill milliseconds on streamed uncached prompt segments.
    pub prefill_ms: u64,
    /// Observed uncached prompt tokens corresponding to `prefill_ms`.
    pub prefill_tokens: u64,
    /// Observed decode milliseconds (first chunk to completion) on streamed responses.
    pub decode_ms: u64,
    /// Observed generated tokens corresponding to `decode_ms`.
    pub decode_tokens: u64,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Estimate {
    pub input_tokens: u64,
    pub basis: &'static str,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DeferralReason {
    WallBudget,
    TokenBudget,
}

impl DeferralReason {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::WallBudget => "wall_budget",
            Self::TokenBudget => "token_budget",
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct DeferredSummary {
    pub reason: DeferralReason,
    pub expected_ms: u64,
    pub work: Estimate,
    pub projected_tokens: u64,
    pub summary: Estimate,
}

#[derive(Clone, Debug, PartialEq)]
pub struct SummaryPlan {
    pub older_exchanges: usize,
    pub before_messages: Vec<Value>,
    pub messages: Vec<Value>,
    pub work: Estimate,
    pub projected_tokens: u64,
    pub summary: Estimate,
    pub before_bytes: u64,
}

#[derive(Clone, Debug, PartialEq)]
pub enum Plan {
    Work {
        messages: Vec<Value>,
        deferred: Option<DeferredSummary>,
    },
    Summarize(SummaryPlan),
    Stop {
        reason: StopReason,
        /// Token exhaustion alone needs no compaction rejection observation.
        detail: Option<&'static str>,
    },
}

#[derive(Clone, Debug, PartialEq)]
pub struct Replacement {
    pub input_bytes: u64,
    pub input_tokens: u64,
    pub basis: &'static str,
    pub projected_tokens: u64,
}

/// Frozen context configuration. Both input estimation and progress validation
/// use these exact tools and allowances; the caller must not swap them mid-plan.
pub struct ContextPolicy {
    limits: CommonLimits,
    settings: CompactionSettings,
    tools: Vec<Value>,
}

impl ContextPolicy {
    pub fn new(
        limits: CommonLimits,
        settings: CompactionSettings,
        tools: Vec<Value>,
    ) -> Result<Self, InvalidValue> {
        settings.validate_limits(&limits)?;
        Ok(Self {
            limits,
            settings,
            tools,
        })
    }

    pub fn tools(&self) -> &[Value] {
        &self.tools
    }

    pub(crate) fn summary_tokens(&self) -> u64 {
        self.settings.summary_tokens.get()
    }

    pub(crate) fn recent_exchanges(&self) -> u8 {
        self.settings.recent_exchanges
    }

    /// Remaining generated-token threshold below which long conversation turns
    /// receive a one-shot wind-down notice before hitting the compaction token
    /// cliff (`summary_tokens + tokens_per_call`) or exhausting the turn budget.
    pub(crate) fn token_wind_down_threshold(&self) -> u64 {
        let per_call = self.limits.tokens_per_call.get();
        let total = self.limits.generated_tokens.get();
        if total < per_call.saturating_mul(4) {
            return per_call;
        }
        let reserve = self
            .settings
            .summary_tokens
            .get()
            .saturating_add(per_call.saturating_mul(2));
        let pct = total / 10;
        reserve.max(pct).min(total / 4).max(per_call)
    }

    pub(crate) fn summary_messages_fit(
        &self,
        messages: &[Value],
        calibration: Option<Calibration>,
    ) -> bool {
        let input = calibrated_tokens(
            encoded_size(&json!({"messages":messages,"tools":[]})),
            calibration,
        )
        .0;
        self.summary_fits(input)
    }

    /// Encoded size of these initial messages with the tools. Until a model reply
    /// calibrates the context, `initial_fits` counts each text byte as a token and
    /// each image at its declared token budget.
    pub fn initial_size(&self, messages: &[Value]) -> u64 {
        context_weight(&json!({"messages":messages, "tools":self.tools}))
    }

    /// `initial_fits` admits an initial size under this bound, which leaves room for
    /// one reply below the compaction trigger and beside the work reserve.
    pub fn initial_limit(&self) -> u64 {
        let context = self.limits.context_tokens.get();
        let reply = self.limits.tokens_per_call.get();
        let trigger = self.settings.threshold(context).saturating_sub(reply);
        let reserve = context
            .saturating_sub(reply)
            .saturating_sub(work_reserve(&self.limits, &self.settings));
        trigger.min(reserve)
    }

    pub fn initial_fits(&self, messages: &[Value]) -> bool {
        self.initial_size(messages) < self.initial_limit()
    }

    pub fn plan(&self, history: &impl History, context: &ContextWindow, budget: Budget) -> Plan {
        if budget.remaining_tokens == 0 {
            return Plan::Stop {
                reason: StopReason::TokenLimit,
                detail: None,
            };
        }
        let messages = history.work_messages();
        let work = estimate(context, &messages, &self.tools);
        let allowance = self
            .limits
            .tokens_per_call
            .get()
            .min(budget.remaining_tokens);
        let projected = work.input_tokens.saturating_add(allowance);
        let fits_reserve = self.fits_reserve(projected);
        let fits_now =
            projected < self.settings.threshold(self.limits.context_tokens.get()) && fits_reserve;
        let summary_fits_after_work =
            self.summary_fits_after_next_work(history, context.calibration());
        if fits_now && summary_fits_after_work {
            return Plan::Work {
                messages,
                deferred: None,
            };
        }
        let older = history
            .complete_exchanges()
            .saturating_sub(usize::from(self.settings.recent_exchanges));
        // Only the preference trigger can be deferred. Deferring a hard fit
        // boundary could make the next exchange too large to summarize at all.
        if older > 0 && fits_reserve && summary_fits_after_work {
            let summary = estimate(context, &history.summary_messages(older), &[]);
            if let Some(expected_ms) = self.summary_cannot_finish(budget, summary.input_tokens) {
                return Plan::Work {
                    messages,
                    deferred: Some(DeferredSummary {
                        reason: DeferralReason::WallBudget,
                        expected_ms,
                        work,
                        projected_tokens: projected,
                        summary,
                    }),
                };
            }
            if budget.remaining_tokens
                < self
                    .settings
                    .summary_tokens
                    .get()
                    .saturating_add(self.limits.tokens_per_call.get())
            {
                return Plan::Work {
                    messages,
                    deferred: Some(DeferredSummary {
                        reason: DeferralReason::TokenBudget,
                        expected_ms: 0,
                        work,
                        projected_tokens: projected,
                        summary,
                    }),
                };
            }
        }
        if older == 0 {
            return rejected(
                StopReason::ContextLimit,
                "preserved context leaves no older complete exchange to compact",
            );
        }
        if budget.remaining_tokens
            < self
                .settings
                .summary_tokens
                .get()
                .saturating_add(self.limits.tokens_per_call.get())
        {
            return rejected(
                StopReason::TokenLimit,
                "insufficient budget for summary and continued work",
            );
        }
        let Some((chosen_older, summary_messages, summary)) =
            self.fitting_summary_prefix(history, context, older)
        else {
            return rejected(
                StopReason::ContextLimit,
                "summary request cannot fit with its allowance and safety margin",
            );
        };
        Plan::Summarize(SummaryPlan {
            older_exchanges: chosen_older,
            before_bytes: context_weight(&json!({"messages":messages,"tools":self.tools})),
            before_messages: messages,
            messages: summary_messages,
            work,
            projected_tokens: projected,
            summary,
        })
    }

    /// Check the caller's proposed replacement before it removes any history.
    /// The caller must retain the root instructions, complete recent exchanges
    /// and recorded failure facts, and accept only a normally completed summary.
    pub fn replacement(
        &self,
        before_bytes: u64,
        messages: &[Value],
        calibration: Option<Calibration>,
    ) -> Result<Replacement, InvalidValue> {
        self.replacement_with_remaining(before_bytes, messages, calibration, false)
    }

    pub(crate) fn replacement_with_remaining(
        &self,
        before_bytes: u64,
        messages: &[Value],
        calibration: Option<Calibration>,
        has_more_older: bool,
    ) -> Result<Replacement, InvalidValue> {
        let (text_bytes, image_tokens) =
            context_size(&json!({"messages":messages,"tools":self.tools}));
        let input_bytes = text_bytes.saturating_add(image_tokens);
        let (text_tokens, basis) = calibrated_tokens(text_bytes, calibration);
        let input_tokens = text_tokens.saturating_add(image_tokens);
        let projected_tokens = input_tokens.saturating_add(self.limits.tokens_per_call.get());
        if input_bytes >= before_bytes
            || (!has_more_older
                && (projected_tokens >= self.settings.threshold(self.limits.context_tokens.get())
                    || !self.fits_reserve(projected_tokens)))
        {
            return Err(InvalidValue(
                "replacement does not shrink below the trigger with room for continued work",
            ));
        }
        Ok(Replacement {
            input_bytes,
            input_tokens,
            basis,
            projected_tokens,
        })
    }

    fn fitting_summary_prefix(
        &self,
        history: &impl History,
        context: &ContextWindow,
        older: usize,
    ) -> Option<(usize, Vec<Value>, Estimate)> {
        let full_messages = history.summary_messages(older);
        let full = estimate(context, &full_messages, &[]);
        if self.summary_fits(full.input_tokens) {
            return Some((older, full_messages, full));
        }
        if older <= 1 {
            return None;
        }
        // When an uncalibrated resume or long transcript exceeds one summary window,
        // summarize the largest fitting older prefix so compaction makes progress
        // and acquires server token calibration instead of failing immediately.
        let mut lo = 1usize;
        let mut hi = older - 1;
        let mut best: Option<(usize, Vec<Value>, Estimate)> = None;
        while lo <= hi {
            let mid = lo + (hi - lo) / 2;
            let messages = history.summary_messages(mid);
            let est = estimate(context, &messages, &[]);
            if self.summary_fits(est.input_tokens) {
                best = Some((mid, messages, est));
                lo = mid + 1;
            } else {
                hi = mid - 1;
            }
        }
        best
    }

    fn fits_reserve(&self, projected: u64) -> bool {
        projected.saturating_add(work_reserve(&self.limits, &self.settings))
            < self.limits.context_tokens.get()
    }

    fn summary_fits(&self, input: u64) -> bool {
        input
            .saturating_add(self.settings.summary_tokens.get())
            .saturating_add(CompactionSettings::safety_margin(
                self.limits.context_tokens.get(),
            ))
            < self.limits.context_tokens.get()
    }

    fn summary_fits_after_next_work(
        &self,
        history: &impl History,
        calibration: Option<Calibration>,
    ) -> bool {
        let retained = usize::from(self.settings.recent_exchanges);
        if retained == 0 {
            return true; // The work reserve covers the measured prefix continuation.
        }
        // The next response stays in the retained suffix. The older prefix is
        // known now, but dropping that suffix invalidates its measured anchor.
        let older = history
            .complete_exchanges()
            .saturating_add(1)
            .saturating_sub(retained);
        let messages = history.summary_messages(older);
        let input = calibrated_tokens(
            encoded_size(&json!({"messages":messages,"tools":[]})),
            calibration,
        )
        .0;
        self.summary_fits(input)
    }

    pub(crate) fn summary_retry_has_wall_budget(&self, budget: Budget, input: u64) -> bool {
        if budget.remaining_ms == 0 {
            return false;
        }
        let Some(summary_ms) = self.expected_summary_ms(budget, input) else {
            return true;
        };
        let followup_tokens = self.limits.tokens_per_call.get().min(RETRY_FOLLOWUP_TOKENS);
        let followup_ms = if budget.decode_tokens > 0 && budget.decode_ms > 0 {
            followup_tokens
                .saturating_mul(budget.decode_ms)
                .div_ceil(budget.decode_tokens)
        } else if budget.known_generated_tokens > 0 {
            followup_tokens.saturating_mul(budget.model_ms.div_ceil(budget.known_generated_tokens))
        } else {
            0
        };
        budget.remaining_ms >= summary_ms.saturating_add(followup_ms)
    }

    fn expected_summary_ms(&self, budget: Budget, input: u64) -> Option<u64> {
        if budget.model_ms < PACE_MINIMUM_MS {
            return None;
        }
        // When streamed chunk timings have been observed, estimate prefill and
        // decode separately instead of deriving prefill from blended model_ms.
        if budget.decode_tokens > 0 && budget.decode_ms > 0 {
            let decode_expected_ms = self
                .settings
                .summary_tokens
                .get()
                .saturating_mul(budget.decode_ms)
                .div_ceil(budget.decode_tokens);
            let prefill_expected_ms = if budget.prefill_tokens > 0 && budget.prefill_ms > 0 {
                input
                    .saturating_mul(budget.prefill_ms)
                    .div_ceil(budget.prefill_tokens)
            } else {
                input
                    .saturating_mul(budget.decode_ms)
                    .div_ceil(budget.decode_tokens.saturating_mul(BULK_PROMPT_SPEEDUP))
            };
            Some(prefill_expected_ms.saturating_add(decode_expected_ms))
        } else if budget.known_generated_tokens > 0 {
            // Fallback for non-streaming runs without first-chunk timings: use
            // the whole summary cap and conservative prompt throughput.
            let ms_per_token = budget.model_ms.div_ceil(budget.known_generated_tokens);
            Some(
                input
                    .saturating_mul(ms_per_token)
                    .div_ceil(PROMPT_SPEEDUP)
                    .saturating_add(
                        self.settings
                            .summary_tokens
                            .get()
                            .saturating_mul(ms_per_token),
                    ),
            )
        } else {
            None
        }
    }

    fn summary_cannot_finish(&self, budget: Budget, input: u64) -> Option<u64> {
        let expected_ms = self.expected_summary_ms(budget, input)?;
        (budget.remaining_ms < expected_ms).then_some(expected_ms)
    }
}

fn estimate(context: &ContextWindow, messages: &[Value], tools: &[Value]) -> Estimate {
    let (input_tokens, basis) = context.estimate(messages, tools);
    Estimate {
        input_tokens,
        basis,
    }
}

fn rejected(reason: StopReason, detail: &'static str) -> Plan {
    Plan::Stop {
        reason,
        detail: Some(detail),
    }
}
