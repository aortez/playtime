//! Standalone chat inputs and completed-turn continuation. The same controller
//! still owns inference, tool admission, compaction, deadlines and cleanup.

use playtime_core::{InvalidValue, RunMode, Sha256Digest};
pub use playtime_protocol::conversation::{ContextCalibration, ConversationCheckpoint};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::{
    RuntimeConfig, ToolPolicy,
    compaction::{CompactionSettings, PolicyConfig},
    execution::ExecutionConfig,
};

pub const MAX_CHECKPOINT_BYTES: usize = 16 * 1024 * 1024;
pub const MAX_USER_BYTES: usize = 256 * 1024;
pub const MAX_SUMMARY_OVERRIDE_BYTES: usize = 32 * 1024;
pub const HARNESS: &str = "compacting_chat_v1";

pub struct ConversationTurn {
    pub input: String,
    pub previous: Option<ConversationCheckpoint>,
    pub summary_override: Option<String>,
    pub images: Vec<crate::ImageAttachment>,
}

impl ConversationTurn {
    pub fn new(input: String, previous: Option<ConversationCheckpoint>) -> Self {
        Self {
            input,
            previous,
            summary_override: None,
            images: Vec::new(),
        }
    }

    pub fn with_summary_override(mut self, summary_override: Option<String>) -> Self {
        self.summary_override = summary_override;
        self
    }

    pub fn with_images(mut self, images: Vec<crate::ImageAttachment>) -> Self {
        self.images = images;
        self
    }
}

/// `model` binds the exact backend/model/template/options; `workspace` binds
/// the workspace identity and tool access policy. Adapters verify these frozen
/// identities before execution. A display name is not an identity lock.
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(try_from = "crate::chat_wire::Wire", into = "crate::chat_wire::Wire")]
pub struct ConversationConfig {
    pub schema_version: u32,
    pub model: Sha256Digest,
    pub workspace: Sha256Digest,
    pub instructions: String,
    pub inventory: String,
    pub mode: RunMode,
    pub execution: ExecutionConfig,
    pub compaction: CompactionSettings,
}

pub(crate) struct Boundary {
    pub configuration: Sha256Digest,
    pub next_sequence: u64,
    pub request_offset: u64,
    pub calibration: Option<crate::context::Calibration>,
}

impl ConversationConfig {
    pub fn tools(&self) -> Vec<serde_json::Value> {
        let mut tools = self
            .execution
            .tool_profile
            .tools(self.compaction.allow_finish_run);
        if self.execution.scratchpad {
            tools.extend(playtime_protocol::scratchpad::scratchpad_tool_schemas());
        }
        if self.compaction.long_work.is_some() {
            tools.push(playtime_protocol::long_work::update_ledger_tool_schema());
        }
        tools
    }
    pub fn recorded_compaction(&self) -> serde_json::Value {
        if self.schema_version == 1 {
            serde_json::to_value(crate::chat_wire::LegacyCompaction::new(
                &self.compaction,
                self.execution.tool_profile,
            ))
            .unwrap()
        } else {
            serde_json::to_value(&self.compaction).unwrap()
        }
    }

    pub fn validate(&self) -> Result<(), InvalidValue> {
        self.execution.validate()?;
        self.compaction.validate_limits(&self.execution.limits)?;
        if !matches!(self.schema_version, 1 | 2)
            || (self.schema_version == 1
                && (self.execution.workshop.is_none() || self.execution.scratchpad))
            || (self.schema_version == 2
                && matches!(
                    self.execution.tool_profile,
                    crate::execution::ToolProfile::HostV1
                        | crate::execution::ToolProfile::MouseV1
                        | crate::execution::ToolProfile::SpacewarsV1
                        | crate::execution::ToolProfile::PmttmV1
                        | crate::execution::ToolProfile::DevbotV1
                )
                && self.execution.workshop.is_some())
            || self.instructions.trim().is_empty()
            || self.instructions.len() > MAX_USER_BYTES
            || self.inventory.len() > MAX_USER_BYTES
            || self.compaction.allow_finish_run
            || (self.mode == RunMode::Simulation)
                != (self.execution.tool_policy == ToolPolicy::Simulation)
        {
            return Err(InvalidValue(
                "invalid chat configuration; use plain final replies and a tool policy matching the execution mode",
            ));
        }
        Ok(())
    }

    pub fn fingerprint(&self) -> Result<Sha256Digest, InvalidValue> {
        self.validate()?;
        // Include the tool contract so an implementation update cannot silently
        // resume an older conversation with different capabilities.
        let bytes = serde_json::to_vec(&(HARNESS, self, self.tools()))
            .map_err(|_| InvalidValue("chat configuration serialization failed"))?;
        Sha256Digest::new(
            Sha256::digest(bytes)
                .iter()
                .map(|b| format!("{b:02x}"))
                .collect::<String>(),
        )
    }

    pub fn validate_checkpoint(&self, saved: &ConversationCheckpoint) -> Result<(), InvalidValue> {
        if saved.schema_version != 1
            || saved.configuration != self.fingerprint()?
            || saved.next_sequence == 0
            || saved.next_request == 0
            || saved.next_request > saved.next_sequence
            || saved
                .calibration
                .is_some_and(|c| c.tokens == 0 || c.bytes == 0)
            || saved.history.compactions >= saved.next_sequence
            || saved
                .calibration
                .is_some_and(|c| c.tokens == 0 || c.bytes == 0)
            || saved
                .next_sequence
                .checked_add(self.execution.limits.log_bytes.get())
                .and_then(|n| n.checked_add(65536))
                .is_none()
            || serde_json::to_vec(saved)
                .map_err(|_| InvalidValue("invalid chat checkpoint"))?
                .len()
                > MAX_CHECKPOINT_BYTES
        {
            return Err(InvalidValue("incompatible or oversized chat checkpoint"));
        }
        crate::policy::validate_chat_history(self, &saved.history)
    }

    /// A new conversation's first context as `Controller::chat` checks it: its size
    /// in encoded bytes, which count as tokens until the model has replied once,
    /// and the bound that size must stay under. Callers use it to refuse an input
    /// before acquiring a model.
    pub fn initial_context(&self, input: &str) -> Result<(u64, u64), InvalidValue> {
        let runtime = self.runtime(input, None)?;
        crate::policy::Policy::initial_context(runtime.compaction.as_ref().unwrap())
    }

    /// Preflight check for new conversations that catches both oversized initial
    /// input and reserve-cliff budgets where `context_tokens - work_reserve`
    /// cannot hold one `output_bytes` tool result.
    pub fn check_headroom(&self, input: &str) -> Result<(u64, u64), String> {
        let (size, limit) = self.initial_context(input).map_err(|e| e.0.to_owned())?;
        crate::compaction::check_compaction_headroom(
            &self.execution.limits,
            &self.compaction,
            size,
            limit,
        )?;
        Ok((size, limit))
    }

    pub(crate) fn runtime(
        &self,
        input: &str,
        saved: Option<&ConversationCheckpoint>,
    ) -> Result<RuntimeConfig, InvalidValue> {
        self.validate()?;
        if input.trim().is_empty() || input.len() > MAX_USER_BYTES {
            return Err(InvalidValue(
                "chat input must be nonempty and at most 256 KiB",
            ));
        }
        if let Some(saved) = saved {
            self.validate_checkpoint(saved)?;
        }
        Ok(RuntimeConfig {
            parameters: self.execution.controller_parameters(),
            initial_workspace: None,
            memento: None,
            workspace: None,
            compaction: Some(PolicyConfig {
                tool_profile: self.execution.tool_profile,
                scratchpad: self.execution.scratchpad,
                legacy_host_settings: self.schema_version == 1
                    && !self.execution.tool_profile.is_workshop(),
                parameters: self.execution.controller_parameters(),
                protocol: self.instructions.clone(),
                prompt: saved.map_or_else(
                    || input.to_owned(),
                    |s| crate::media::render_content_for_summary(&s.history.root[1]["content"]),
                ),
                inventory: self.inventory.clone(),
                settings: self.compaction.clone(),
            }),
            conversation: Some(Boundary {
                configuration: self.fingerprint()?,
                next_sequence: saved.map_or(1, |s| s.next_sequence),
                request_offset: saved.map_or(0, |s| s.next_request - 1),
                calibration: saved.and_then(|s| s.calibration).map(|c| {
                    crate::context::Calibration {
                        tokens: c.tokens,
                        bytes: c.bytes,
                    }
                }),
            }),
        })
    }
}
