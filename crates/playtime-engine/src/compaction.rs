//! Frozen configuration for the first continuous conversation policy.
//! Native preparation freezes this configuration before worker admission.

use std::num::NonZeroU64;

use playtime_core::{CommonLimits, CommonParameters, InvalidValue};
use playtime_protocol::{
    archive::ContentRef,
    long_work::{LongWorkContext, STRUCTURED_SUMMARY_INSTRUCTIONS, update_ledger_tool_schema},
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::{
    FileIndex,
    context::{encoded_size, message},
};

pub const HARNESS: &str = "continuous_compaction_v1";
pub const FINISH_SUMMARY_BYTES: usize = 8192;
pub const DEFAULT_INSTRUCTIONS: &str = playtime_protocol::api::DEFAULT_COMPACTION_INSTRUCTIONS;
/// Consecutive parse or batch-limit failures that are retried;
/// one more stops the run.
pub const TOOL_PARSE_RETRIES: u32 = 5;
pub(crate) const MIN_TOOL_RESULT_BYTES: u64 = 512;
/// The system message of a transcript summary request. It replaces the agent's
/// protocol, so nothing in the request asks the model to keep working.
pub const SUMMARY_SYSTEM: &str = "You summarize an agent's earlier work so it can continue from your summary. The user message gives the agent's task, its previous summary if any, and the older conversation as text. You have no tools. Keep the summary concise and well within the output token limit: use terse bullets, exact file:line paths, and artifact or evidence references instead of pasting raw diffs, logs, or transcripts. Reply with the summary only.";

/// A summary request that gives the conversation as text: the task, the
/// message holding any previous summary, each message of the older
/// conversation, then the instructions. It carries no tool-call history to
/// continue and no thinking, which gpt-oss's template drops from these turns
/// anyway.
pub fn summary_transcript(
    prompt: &str,
    summary: Option<&str>,
    conversation: &[Value],
    instructions: &str,
) -> Vec<Value> {
    transcript(
        prompt,
        None,
        summary,
        conversation,
        &[],
        instructions,
        "controller",
    )
}

pub(crate) fn chat_summary_transcript(
    prompt: &str,
    summary: Option<&str>,
    conversation: &[Value],
    instructions: &str,
) -> Vec<Value> {
    transcript(
        prompt,
        None,
        summary,
        conversation,
        &[],
        instructions,
        "user or controller notice",
    )
}

pub(crate) fn structured_summary_transcript(
    prompt: &str,
    pinned_context: Option<&str>,
    summary: Option<&str>,
    conversation: &[Value],
    retained_actions: &[String],
    instructions: &str,
    interactive: bool,
) -> Vec<Value> {
    transcript(
        prompt,
        pinned_context,
        summary,
        conversation,
        retained_actions,
        instructions,
        if interactive {
            "user or controller notice"
        } else {
            "controller"
        },
    )
}

fn transcript(
    prompt: &str,
    pinned_context: Option<&str>,
    summary: Option<&str>,
    conversation: &[Value],
    retained_actions: &[String],
    instructions: &str,
    user_label: &str,
) -> Vec<Value> {
    let mut text = format!("The agent's task:\n{prompt}");
    if let Some(pinned) = pinned_context {
        text.push_str(&format!("\n\n{pinned}"));
    }
    if let Some(summary) = summary {
        text.push_str(&format!("\n\n{summary}"));
    }
    text.push_str("\n\nThe older conversation, oldest first:");
    for message in conversation {
        let content = crate::media::render_content_for_summary(&message["content"]);
        match message["role"].as_str() {
            Some("assistant") => {
                let calls = message["tool_calls"]
                    .as_array()
                    .map_or(&[][..], Vec::as_slice);
                if !content.is_empty() || calls.is_empty() {
                    text.push_str(&format!("\n\n[agent]\n{content}"));
                }
                for call in calls {
                    let function = &call["function"];
                    text.push_str(&format!(
                        "\n\n[agent calls {}]\n{}",
                        function["name"].as_str().unwrap_or("unknown"),
                        function["arguments"]
                    ));
                }
            }
            Some("tool") => text.push_str(&format!(
                "\n\n[{} result]\n{content}",
                message["tool_name"].as_str().unwrap_or("unknown")
            )),
            _ => text.push_str(&format!("\n\n[{user_label}]\n{content}")),
        }
    }
    if !retained_actions.is_empty() {
        text.push_str("\n\nActions already present in retained recent exchanges (kept verbatim after this summary; respect accepted vs REJECTED/FAILED outcomes and do not list completed ones as still pending):");
        for action in retained_actions {
            text.push_str(&format!("\n- {action}"));
        }
    }
    text.push_str(&format!("\n\n{instructions}"));
    vec![message("system", SUMMARY_SYSTEM), message("user", text)]
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct CompactionSettings {
    pub schema_version: u32,
    pub trigger_percent: u8,
    pub recent_exchanges: u8,
    pub summary_tokens: NonZeroU64,
    pub instructions: String,
    /// Without finish_run, the run lasts until its time or token limit. Omitted
    /// when true, so configurations frozen before this setting keep their bytes.
    #[serde(
        default = "default_allow_finish_run",
        skip_serializing_if = "is_default_allow_finish_run"
    )]
    pub allow_finish_run: bool,
    /// Use the 7-section structured summary template and emit `summary_checked`.
    /// Omitted when false so existing frozen configs keep their exact bytes.
    #[serde(default, skip_serializing_if = "is_false")]
    pub structured_summary: bool,
    /// Pinned verbatim mission, standing rules, and structured ledger kept
    /// across compactions with controller-verified `update_ledger` transitions.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub long_work: Option<LongWorkContext>,
}

fn default_allow_finish_run() -> bool {
    true
}
fn is_default_allow_finish_run(allow: &bool) -> bool {
    *allow
}
fn is_false(value: &bool) -> bool {
    !*value
}

impl Default for CompactionSettings {
    fn default() -> Self {
        Self {
            schema_version: 1,
            trigger_percent: 75,
            recent_exchanges: 2,
            summary_tokens: NonZeroU64::new(2048).unwrap(),
            instructions: DEFAULT_INSTRUCTIONS.into(),
            allow_finish_run: true,
            structured_summary: false,
            long_work: None,
        }
    }
}

/// The authored API settings. `validate` still checks them against the run.
impl TryFrom<&playtime_protocol::api::CompactionSettings> for CompactionSettings {
    type Error = InvalidValue;
    fn try_from(
        settings: &playtime_protocol::api::CompactionSettings,
    ) -> Result<Self, InvalidValue> {
        Ok(Self {
            schema_version: settings.schema_version,
            trigger_percent: settings.trigger_percent,
            recent_exchanges: settings.recent_exchanges,
            summary_tokens: NonZeroU64::new(settings.summary_tokens)
                .ok_or(InvalidValue("summary cap must be positive"))?,
            instructions: settings.instructions.clone(),
            allow_finish_run: settings.allow_finish_run,
            structured_summary: false,
            long_work: None,
        })
    }
}

impl CompactionSettings {
    pub fn validate(&self, parameters: &CommonParameters) -> Result<(), InvalidValue> {
        parameters.validate()?;
        self.validate_limits(&parameters.limits)
    }

    /// Validate conversation settings without requiring a workshop or archive.
    pub fn validate_limits(&self, limits: &CommonLimits) -> Result<(), InvalidValue> {
        limits.validate()?;
        if self.schema_version != 1 {
            return Err(InvalidValue("unsupported compaction settings version"));
        }
        if !(1..=99).contains(&self.trigger_percent) || self.recent_exchanges > 32 {
            return Err(InvalidValue(
                "compaction requires trigger 1..99 and retention 0..32",
            ));
        }
        if self.summary_tokens > limits.tokens_per_call {
            return Err(InvalidValue(
                "summary cap exceeds the accepted per-call allocation",
            ));
        }
        if self.instructions.trim().is_empty() || self.instructions.len() > 65536 {
            return Err(InvalidValue(
                "compaction instructions must contain 1..65536 UTF-8 bytes",
            ));
        }
        if let Some(long_work) = &self.long_work {
            long_work.validate()?;
        }
        Ok(())
    }

    pub fn is_structured_summary(&self) -> bool {
        self.structured_summary || self.long_work.is_some()
    }

    pub fn effective_summary_instructions(&self) -> &str {
        if self.is_structured_summary() && self.instructions == DEFAULT_INSTRUCTIONS {
            STRUCTURED_SUMMARY_INSTRUCTIONS
        } else {
            &self.instructions
        }
    }

    pub fn safety_margin(context_tokens: u64) -> u64 {
        context_tokens.div_ceil(20).max(1024)
    }

    pub(crate) fn threshold(&self, context_tokens: u64) -> u64 {
        ((u128::from(context_tokens) * u128::from(self.trigger_percent)).div_ceil(100)) as u64
    }
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct CompactionConfig {
    pub parameters: CommonParameters,
    pub protocol: String,
    pub prompt: String,
    pub inventory: String,
    pub settings: CompactionSettings,
    pub initial_workspace: ContentRef,
    pub initial_files: FileIndex,
}

/// Policy inputs shared by archived runs and standalone chat turns. Archive
/// references belong to the lifecycle adapter, not to conversation planning.
pub(crate) struct PolicyConfig {
    pub tool_profile: crate::execution::ToolProfile,
    pub scratchpad: bool,
    pub legacy_host_settings: bool,
    pub parameters: CommonParameters,
    pub protocol: String,
    pub prompt: String,
    pub inventory: String,
    pub settings: CompactionSettings,
}

impl From<&CompactionConfig> for PolicyConfig {
    fn from(config: &CompactionConfig) -> Self {
        Self {
            tool_profile: crate::execution::ToolProfile::Workshop,
            scratchpad: false,
            legacy_host_settings: false,
            parameters: config.parameters.clone(),
            protocol: config.protocol.clone(),
            prompt: config.prompt.clone(),
            inventory: config.inventory.clone(),
            settings: config.settings.clone(),
        }
    }
}

impl CompactionConfig {
    /// Preflight guard against the reserve cliff: ensures `context_tokens` minus
    /// work reserves leaves room for a full `output_bytes` tool result and initial
    /// context headroom before acquiring a model.
    pub fn check_headroom(&self) -> Result<(u64, u64), String> {
        let policy: PolicyConfig = self.into();
        let (size, limit) =
            crate::policy::Policy::initial_context(&policy).map_err(|e| e.0.to_owned())?;
        check_compaction_headroom(&self.parameters.limits, &self.settings, size, limit)?;
        Ok((size, limit))
    }
}

impl PolicyConfig {
    pub(crate) fn tools(&self) -> Vec<Value> {
        let mut tools = self.tool_profile.tools(self.settings.allow_finish_run);
        if self.scratchpad {
            tools.extend(playtime_protocol::scratchpad::scratchpad_tool_schemas());
        }
        if self.settings.long_work.is_some() {
            tools.push(update_ledger_tool_schema());
        }
        tools
    }
    pub(crate) fn recorded_settings(&self) -> Value {
        if self.legacy_host_settings {
            serde_json::to_value(crate::chat_wire::LegacyCompaction::new(
                &self.settings,
                self.tool_profile,
            ))
            .unwrap()
        } else {
            serde_json::to_value(&self.settings).unwrap()
        }
    }

    pub(crate) fn work_reserve(&self) -> u64 {
        work_reserve(&self.parameters.limits, &self.settings)
    }
}

pub(crate) fn work_reserve(limits: &CommonLimits, settings: &CompactionSettings) -> u64 {
    CompactionSettings::safety_margin(limits.context_tokens.get())
        .saturating_add(settings.summary_tokens.get())
        .saturating_add(encoded_size(&json!({
            "role": "user",
            "content": settings.effective_summary_instructions()
        })))
        .saturating_add(limits.output_bytes.get())
}

/// Preflight guard against the reserve cliff for continuous compaction and
/// standalone chat/task sessions.
pub fn check_compaction_headroom(
    limits: &CommonLimits,
    settings: &CompactionSettings,
    initial_size: u64,
    initial_limit: u64,
) -> Result<(), String> {
    let context = limits.context_tokens.get();
    let reply = limits.tokens_per_call.get();
    let reserve = work_reserve(limits, settings);
    let reserve_headroom = context.saturating_sub(reply).saturating_sub(reserve);
    let output_bytes = limits.output_bytes.get();
    if reserve_headroom < output_bytes {
        return Err(format!(
            "context reserve cliff: context_tokens ({context}) minus work reserve ({reserve}) and tokens_per_call ({reply}) leaves only {reserve_headroom} tokens, fewer than one output_bytes tool result ({output_bytes}); increase context_tokens or reduce output_bytes/summary_tokens"
        ));
    }
    if initial_size >= initial_limit {
        return Err(format!(
            "initial context is {initial_size} encoded bytes of instructions, request and tools, and must be under {initial_limit}: until the model has replied once, each byte counts as a token, and one reply must still fit below the compaction trigger and inside the context's reserves"
        ));
    }
    let min_initial_slack = output_bytes.min(4096);
    let slack = initial_limit.saturating_sub(initial_size);
    if slack < min_initial_slack {
        return Err(format!(
            "initial context leaves only {slack} bytes of headroom before the initial limit ({initial_size}/{initial_limit}); need at least {min_initial_slack} bytes so the first tool exchange can fit without immediate compaction thrashing"
        ));
    }
    Ok(())
}

pub(crate) fn tools(allow_finish_run: bool) -> Vec<Value> {
    let mut tools = crate::policy::memento_contract::TOOLS[..3].to_vec();
    tools[0]["function"]["description"] = json!(
        "Execute a bounded Bash command in the owned workshop. Processes continue through conversation compaction and stop when the run ends."
    );
    if !allow_finish_run {
        return tools;
    }
    tools.push(json!({
        "type":"function",
        "function": {
            "name":"finish_run",
            "description":"Declare the experiment finished. Call this alone, with a nonempty summary of at most 8192 UTF-8 bytes. The controller then stops, captures and cleans up the workshop.",
            "parameters": {
                "type":"object",
                "properties":{"summary":{"type":"string"}},
                "required":["summary"],
                "additionalProperties":false
            }
        }
    }));
    tools
}

pub(crate) enum Batch {
    /// Every call may run. A finish declaration carries its summary.
    Valid(Option<String>),
    /// An ordinary call is invalid, so no call runs and each gets an error result.
    Rejected,
    /// No call may run; the model can retry within the existing retry budget.
    TooLarge { received: usize, limit: usize },
}

pub(crate) fn validate_tools(
    message: &Value,
    finish_reason: Option<&str>,
    result_allowance: u64,
    settings: &CompactionSettings,
    tools: &[Value],
) -> Result<Batch, (playtime_core::StopReason, String)> {
    use playtime_core::StopReason;
    let Some(calls) = message["tool_calls"].as_array() else {
        return Ok(Batch::Valid(None));
    };
    // Without the tool, a finish_run call is an ordinary invalid call.
    let has_finish = settings.allow_finish_run
        && calls
            .iter()
            .any(|call| call["function"]["name"] == "finish_run");
    if has_finish && (calls.len() != 1 || !matches!(finish_reason, Some("stop" | "tool_calls"))) {
        return Err((
            StopReason::InvalidCompletion,
            "finish_run requires a normally completed response containing only that call".into(),
        ));
    }
    let limit = (result_allowance / MIN_TOOL_RESULT_BYTES).min(8) as usize;
    if !has_finish && calls.len() > limit {
        return Ok(Batch::TooLarge {
            received: calls.len(),
            limit,
        });
    }
    for call in calls {
        let name = call["function"]["name"].as_str().unwrap_or("");
        let arguments = &call["function"]["arguments"];
        if let Some(error) = crate::validation::validate_call(tools, name, arguments) {
            if !has_finish {
                return Ok(Batch::Rejected);
            }
            return Err((StopReason::InvalidCompletion, error));
        }
        if name == "finish_run" {
            let summary = arguments["summary"].as_str().unwrap();
            if summary.trim().is_empty() || summary.len() > FINISH_SUMMARY_BYTES {
                return Err((
                    StopReason::InvalidCompletion,
                    "finish summary must contain non-whitespace text and fit 8192 UTF-8 bytes"
                        .into(),
                ));
            }
            return Ok(Batch::Valid(Some(summary.into())));
        }
    }
    Ok(Batch::Valid(None))
}
