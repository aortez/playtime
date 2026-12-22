//! Verbatim long-work context (mission, standing rules, structured ledger),
//! plain-code evidence verification, and structured summary checking.
//!
//! Pure, I/O-free contracts shared by `playtime-engine`, `playtime-protocol`,
//! `playtime-harness`, `playtime-storage`, and `playtime-chat`.

use std::collections::{BTreeMap, BTreeSet};

use playtime_core::{InvalidValue, Sha256Digest};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

pub const LEDGER_SCHEMA_VERSION: u32 = 1;
pub const MAX_MISSION_BYTES: usize = 16 * 1024;
pub const MAX_RULES_BYTES: usize = 32 * 1024;
pub const MAX_LEDGER_ITEMS: usize = 256;
pub const MAX_LEDGER_ID_BYTES: usize = 64;
pub const MAX_LEDGER_TEXT_BYTES: usize = 2048;
pub const MAX_EVIDENCE_PER_ITEM: usize = 32;
pub const MAX_OBSERVED_ENTRIES: usize = 2048;
pub const MAX_OBSERVED_ENTRY_BYTES: usize = 4096;

pub const PINNED_CONTEXT_PREFIX: &str = "Pinned long-work context (in force verbatim across compactions; ledger updates only via verified update_ledger):";

pub const STRUCTURED_SUMMARY_SECTIONS: [&str; 7] = [
    "Rules in force",
    "Open items",
    "Items done",
    "Work in progress",
    "Settled results",
    "Open questions",
    "Free notes",
];

pub const STRUCTURED_SUMMARY_INSTRUCTIONS: &str = "\
Summarize the older conversation above so the agent can continue accurately from this summary plus the pinned mission, rules, and ledger.
Reply with Markdown using these exact seven `## ` headings, keyed to ledger IDs:
## Rules in force
## Open items
## Items done
## Work in progress
## Settled results
## Open questions
## Free notes

Requirements:
- The pinned `## Ledger` is authoritative: if any previous summary or rejected `update_ledger` call disagrees with the pinned Ledger status, follow the pinned Ledger.
- Keep every `open`, `in_progress`, or `blocked` ledger ID listed under `## Open items` or `## Work in progress`.
- Only list a ledger ID under `## Items done` if its status in the pinned `## Ledger` is already `done`; never move an `open`, `in_progress`, or `blocked` ledger ID into `## Items done`.
- Never list or mention a `done` ledger ID under `## Open items` or `## Work in progress` (not even in a parenthetical note saying it is closed; write simply `none` when a section is empty); closed items stay only under `## Items done`.
- Under `## Work in progress`, include the owner when known, do not mark actions already completed in retained recent exchanges as still pending, and preserve exact observed evidence citations (`ref:...`, `read:...`, `file:...`, `commit:...`) already obtained so the agent can close the item via `update_ledger` without repeating reads or commands.
- Under `## Items done`, cite only verified evidence already on the pinned Ledger or observed in this session (`ref:<exit_0_tool_log>`, `ref:<verified_helper_id>`, `read:<path_from_read_file>`, `file:<path_from_write_file>`, `commit:<sha>`). Never cite a `ref:tool-...json` from a non-zero `exec` (such as `grep` exit 1), never put `file:` or `read:` prefixes on helper scratch files or files inspected only via `exec` (write plain filenames without `file:`/`read:` prefix instead), and do not invent files, tests, or commits.
- Keep `## Settled results` and `## Open questions` concrete and concise; use `none` when a section has no entries.
- Do not call tools. Reply with the structured summary only.";

fn sha256_digest(bytes: &[u8]) -> Sha256Digest {
    let hex: String = Sha256::digest(bytes)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    Sha256Digest::new(hex).expect("valid sha256 hex")
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum LedgerStatus {
    Open,
    InProgress,
    Done,
    Blocked,
}

impl LedgerStatus {
    pub fn is_open(self) -> bool {
        !matches!(self, Self::Done)
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Open => "open",
            Self::InProgress => "in_progress",
            Self::Done => "done",
            Self::Blocked => "blocked",
        }
    }

    pub fn parse(value: &str) -> Result<Self, String> {
        match value {
            "open" => Ok(Self::Open),
            "in_progress" => Ok(Self::InProgress),
            "done" => Ok(Self::Done),
            "blocked" => Ok(Self::Blocked),
            other => Err(format!(
                "invalid ledger status {other:?}; expected open, in_progress, done, or blocked"
            )),
        }
    }
}

pub fn is_valid_ledger_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= MAX_LEDGER_ID_BYTES
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
        && id.bytes().next().is_some_and(|b| b.is_ascii_alphanumeric())
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct LedgerItem {
    pub id: String,
    pub title: String,
    pub status: LedgerStatus,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub owner: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub evidence: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub notes: Option<String>,
}

impl LedgerItem {
    pub fn validate(&self) -> Result<(), InvalidValue> {
        if !is_valid_ledger_id(&self.id) {
            return Err(InvalidValue(
                "ledger item id must be 1..64 ASCII letters, digits, '.', '_' or '-', starting with a letter or digit",
            ));
        }
        if self.title.trim().is_empty() || self.title.len() > MAX_LEDGER_TEXT_BYTES {
            return Err(InvalidValue(
                "ledger item title must be nonempty and at most 2048 bytes",
            ));
        }
        if let Some(owner) = &self.owner
            && (owner.trim().is_empty() || owner.len() > MAX_LEDGER_TEXT_BYTES)
        {
            return Err(InvalidValue(
                "ledger item owner must be nonempty and at most 2048 bytes",
            ));
        }
        if let Some(notes) = &self.notes
            && (notes.trim().is_empty() || notes.len() > MAX_LEDGER_TEXT_BYTES)
        {
            return Err(InvalidValue(
                "ledger item notes must be nonempty and at most 2048 bytes",
            ));
        }
        if self.evidence.len() > MAX_EVIDENCE_PER_ITEM
            || self
                .evidence
                .iter()
                .any(|e| e.trim().is_empty() || e.len() > MAX_LEDGER_TEXT_BYTES)
        {
            return Err(InvalidValue(
                "ledger item evidence entries must be nonempty, at most 2048 bytes each, and at most 32 per item",
            ));
        }
        Ok(())
    }
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Ledger {
    pub schema_version: u32,
    #[serde(default)]
    pub items: Vec<LedgerItem>,
}

impl Default for Ledger {
    fn default() -> Self {
        Self {
            schema_version: LEDGER_SCHEMA_VERSION,
            items: Vec::new(),
        }
    }
}

impl Ledger {
    pub fn validate(&self) -> Result<(), InvalidValue> {
        if self.schema_version != LEDGER_SCHEMA_VERSION {
            return Err(InvalidValue("unsupported ledger schema version"));
        }
        if self.items.len() > MAX_LEDGER_ITEMS {
            return Err(InvalidValue("ledger exceeds 256 items"));
        }
        let mut seen = BTreeSet::new();
        for item in &self.items {
            item.validate()?;
            if !seen.insert(item.id.as_str()) {
                return Err(InvalidValue("duplicate ledger item id"));
            }
        }
        Ok(())
    }

    pub fn sha256(&self) -> Sha256Digest {
        let bytes = serde_json::to_vec(self).expect("ledger serializes");
        sha256_digest(&bytes)
    }

    pub fn find(&self, id: &str) -> Option<&LedgerItem> {
        self.items.iter().find(|item| item.id == id)
    }

    pub fn open_ids(&self) -> Vec<String> {
        self.items
            .iter()
            .filter(|item| item.status.is_open())
            .map(|item| item.id.clone())
            .collect()
    }

    pub fn done_ids(&self) -> Vec<String> {
        self.items
            .iter()
            .filter(|item| !item.status.is_open())
            .map(|item| item.id.clone())
            .collect()
    }
}

/// Frozen starting long-work context bound into a run or session configuration.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct LongWorkContext {
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub mission: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub rules: String,
    #[serde(default)]
    pub ledger: Ledger,
}

impl LongWorkContext {
    pub fn validate(&self) -> Result<(), InvalidValue> {
        if self.mission.len() > MAX_MISSION_BYTES {
            return Err(InvalidValue("long-work mission exceeds 16 KiB"));
        }
        if self.rules.len() > MAX_RULES_BYTES {
            return Err(InvalidValue("long-work rules exceed 32 KiB"));
        }
        self.ledger.validate()?;
        if self.mission.trim().is_empty()
            && self.rules.trim().is_empty()
            && self.ledger.items.is_empty()
        {
            return Err(InvalidValue(
                "long-work context requires mission, rules, or at least one ledger item",
            ));
        }
        Ok(())
    }

    pub fn in_force(&self, ledger_revision: u64) -> InForceDigests {
        InForceDigests {
            mission_sha256: (!self.mission.trim().is_empty())
                .then(|| sha256_digest(self.mission.as_bytes())),
            rules_sha256: (!self.rules.trim().is_empty())
                .then(|| sha256_digest(self.rules.as_bytes())),
            ledger_sha256: self.ledger.sha256(),
            ledger_revision,
            open_ids: self.ledger.open_ids(),
            done_ids: self.ledger.done_ids(),
        }
    }
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct InForceDigests {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mission_sha256: Option<Sha256Digest>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rules_sha256: Option<Sha256Digest>,
    pub ledger_sha256: Sha256Digest,
    pub ledger_revision: u64,
    pub open_ids: Vec<String>,
    pub done_ids: Vec<String>,
}

/// Verified facts accumulated from controller-observed tool results within a
/// run or resumable conversation. Used by plain-code evidence checks.
#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ObservedEvidence {
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub evidence_refs: BTreeSet<String>,
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub files_read: BTreeSet<String>,
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub files_written: BTreeSet<String>,
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub passed_commands: BTreeSet<String>,
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub commits: BTreeSet<String>,
}

fn insert_bounded(set: &mut BTreeSet<String>, value: String) {
    if !value.is_empty()
        && value.len() <= MAX_OBSERVED_ENTRY_BYTES
        && set.len() < MAX_OBSERVED_ENTRIES
    {
        set.insert(value);
    }
}

pub fn normalize_file_path(path: &str) -> String {
    let mut normalized = path.trim();
    if let Some(rest) = normalized
        .strip_prefix("file:")
        .or_else(|| normalized.strip_prefix("read:"))
    {
        normalized = rest.trim();
    }
    if let Some(rest) = normalized.strip_prefix("/work/") {
        normalized = rest;
    }
    while let Some(rest) = normalized.strip_prefix("./") {
        normalized = rest;
    }
    normalized.to_owned()
}

fn normalize_command(command: &str) -> String {
    command.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn is_hex_commit(token: &str) -> bool {
    (7..=40).contains(&token.len()) && token.bytes().all(|b| b.is_ascii_hexdigit())
}

fn extract_commits_from_output(text: &str) -> Vec<String> {
    let mut commits = Vec::new();
    for line in text.lines() {
        let trimmed = line.trim();
        if let Some(rest) = trimmed.strip_prefix('[')
            && let Some((head, _)) = rest.split_once(']')
            && let Some(sha) = head.split_whitespace().last()
            && is_hex_commit(sha)
        {
            commits.push(sha.to_ascii_lowercase());
        }
    }
    commits
}

impl ObservedEvidence {
    pub fn validate(&self) -> Result<(), InvalidValue> {
        let valid_set = |set: &BTreeSet<String>| {
            set.len() <= MAX_OBSERVED_ENTRIES
                && set
                    .iter()
                    .all(|s| !s.is_empty() && s.len() <= MAX_OBSERVED_ENTRY_BYTES)
        };
        if !valid_set(&self.evidence_refs)
            || !valid_set(&self.files_read)
            || !valid_set(&self.files_written)
            || !valid_set(&self.passed_commands)
            || !valid_set(&self.commits)
        {
            return Err(InvalidValue("observed evidence exceeds allowed bounds"));
        }
        Ok(())
    }

    pub fn observe_tool_result(&mut self, tool_name: &str, arguments: &Value, original: &Value) {
        if original.get("error").is_some() {
            return;
        }
        let record_ev_ref = |refs: &mut BTreeSet<String>| {
            if let Some(ev_ref) = original.get("evidence_log_path").and_then(Value::as_str) {
                insert_bounded(refs, ev_ref.trim().to_owned());
            }
        };
        match tool_name {
            "read_file" => {
                if let Some(path) = arguments.get("path").and_then(Value::as_str) {
                    let norm = normalize_file_path(path);
                    insert_bounded(&mut self.files_read, norm);
                }
                record_ev_ref(&mut self.evidence_refs);
            }
            "write_file" => {
                if let Some(path) = arguments.get("path").and_then(Value::as_str) {
                    let norm = normalize_file_path(path);
                    insert_bounded(&mut self.files_written, norm);
                }
                record_ev_ref(&mut self.evidence_refs);
            }
            "exec" => {
                let exit_code = original.get("exit_code").and_then(Value::as_i64);
                let timed_out = original
                    .get("timed_out")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                if exit_code == Some(0) && !timed_out {
                    if let Some(cmd) = arguments.get("command").and_then(Value::as_str) {
                        let norm = normalize_command(cmd);
                        insert_bounded(&mut self.passed_commands, norm);
                    }
                    record_ev_ref(&mut self.evidence_refs);
                    for key in ["stdout", "stderr", "output"] {
                        if let Some(out) = original.get(key).and_then(Value::as_str) {
                            for sha in extract_commits_from_output(out) {
                                insert_bounded(&mut self.commits, sha);
                            }
                        }
                    }
                }
            }
            "wait_events" => {
                record_ev_ref(&mut self.evidence_refs);
                if let Some(events) = original.get("events").and_then(Value::as_array) {
                    for ev in events {
                        if ev.get("verified").and_then(Value::as_bool) == Some(true)
                            && let Some(id) = ev.get("helper_id").and_then(Value::as_str)
                            && !id.trim().is_empty()
                        {
                            insert_bounded(&mut self.evidence_refs, id.trim().to_owned());
                        }
                    }
                }
            }
            "read_helper_report" => {
                record_ev_ref(&mut self.evidence_refs);
                if original.get("verified").and_then(Value::as_bool) == Some(true)
                    && let Some(id) = original.get("helper_id").and_then(Value::as_str)
                    && !id.trim().is_empty()
                {
                    insert_bounded(&mut self.evidence_refs, id.trim().to_owned());
                }
            }
            "diff_helper_claims" => {
                record_ev_ref(&mut self.evidence_refs);
            }
            _ => {}
        }
    }

    fn matches_commit(&self, sha: &str) -> bool {
        let lower = sha.to_ascii_lowercase();
        is_hex_commit(&lower)
            && self
                .commits
                .iter()
                .any(|known| known.starts_with(&lower) || lower.starts_with(known.as_str()))
    }

    pub fn verify_citation(
        &self,
        citation: &str,
        already_verified: &BTreeSet<String>,
    ) -> Result<&'static str, String> {
        let trimmed = citation.trim();
        if trimmed.is_empty() {
            return Err("evidence entry must be nonempty".into());
        }
        if already_verified.contains(trimmed) {
            return Ok("existing");
        }
        if let Some(rest) = trimmed.strip_prefix("ref:") {
            let key = rest.trim();
            return if self.evidence_refs.contains(key) {
                Ok("ref")
            } else {
                Err(format!(
                    "unverified evidence reference {trimmed:?}: not an exit-0 evidence_log_path from this session"
                ))
            };
        }
        if let Some(rest) = trimmed.strip_prefix("read:") {
            let norm = normalize_file_path(rest);
            return if !norm.is_empty() && self.files_read.contains(&norm) {
                Ok("read")
            } else {
                Err(format!(
                    "unverified read evidence {trimmed:?}: path was not successfully read via read_file in this session (if inspected via exec such as sed/grep/tail, cite its exit-0 evidence_log_path as `ref:<evidence_log_path>` instead)"
                ))
            };
        }
        if let Some(rest) = trimmed.strip_prefix("file:") {
            let norm = normalize_file_path(rest);
            return if !norm.is_empty() && self.files_written.contains(&norm) {
                Ok("file")
            } else if !norm.is_empty() && self.files_read.contains(&norm) {
                Err(format!(
                    "unverified file evidence {trimmed:?}: path was read via read_file, not written via write_file (use `read:{norm}` for read-only inspection evidence)"
                ))
            } else {
                Err(format!(
                    "unverified file evidence {trimmed:?}: path was not successfully written via write_file in this session"
                ))
            };
        }
        if let Some(rest) = trimmed.strip_prefix("cmd:") {
            let norm = normalize_command(rest);
            return if !norm.is_empty() && self.passed_commands.contains(&norm) {
                Ok("cmd")
            } else {
                Err(format!(
                    "unverified command evidence {trimmed:?}: exact command string did not exit 0 in this session (prefer citing `ref:<evidence_log_path>` from an exit-0 exec result)"
                ))
            };
        }
        if let Some(rest) = trimmed.strip_prefix("commit:") {
            let sha = rest.trim();
            return if self.matches_commit(sha) {
                Ok("commit")
            } else {
                Err(format!(
                    "unverified commit evidence {trimmed:?}: commit SHA not observed in exit-0 command output in this session"
                ))
            };
        }
        // Unprefixed citation: exact match against observed refs, written files, passed commands, or commits.
        if self.evidence_refs.contains(trimmed) {
            return Ok("ref");
        }
        let norm_file = normalize_file_path(trimmed);
        if !norm_file.is_empty() && self.files_written.contains(&norm_file) {
            return Ok("file");
        }
        let norm_cmd = normalize_command(trimmed);
        if !norm_cmd.is_empty() && self.passed_commands.contains(&norm_cmd) {
            return Ok("cmd");
        }
        if self.matches_commit(trimmed) {
            return Ok("commit");
        }
        Err(format!(
            "unverified evidence {trimmed:?}: cite an exit-0 evidence_log_path (`ref:...`), a read_file path (`read:...`), a write_file path (`file:...`), an exit-0 command (`cmd:...`), or an observed commit (`commit:...`)"
        ))
    }
}

/// Live mutable long-work state persisted across compactions and conversation turns.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct LongWorkState {
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub mission: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub rules: String,
    pub ledger: Ledger,
    pub ledger_revision: u64,
    #[serde(default)]
    pub observed: ObservedEvidence,
}

#[derive(Clone, Debug, PartialEq)]
pub struct LedgerUpdateRequest {
    pub id: String,
    pub status: LedgerStatus,
    pub title: Option<String>,
    pub owner: Option<String>,
    pub evidence: Vec<String>,
    pub notes: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct LedgerUpdateOutcome {
    pub previous_status: Option<LedgerStatus>,
    pub item: LedgerItem,
    pub verified_evidence: Vec<Value>,
    pub in_force: InForceDigests,
}

impl LongWorkState {
    pub fn from_context(context: &LongWorkContext) -> Self {
        Self {
            mission: context.mission.clone(),
            rules: context.rules.clone(),
            ledger: context.ledger.clone(),
            ledger_revision: 0,
            observed: ObservedEvidence::default(),
        }
    }

    pub fn validate(&self) -> Result<(), InvalidValue> {
        LongWorkContext {
            mission: self.mission.clone(),
            rules: self.rules.clone(),
            ledger: self.ledger.clone(),
        }
        .validate()?;
        self.observed.validate()
    }

    pub fn in_force(&self) -> InForceDigests {
        InForceDigests {
            mission_sha256: (!self.mission.trim().is_empty())
                .then(|| sha256_digest(self.mission.as_bytes())),
            rules_sha256: (!self.rules.trim().is_empty())
                .then(|| sha256_digest(self.rules.as_bytes())),
            ledger_sha256: self.ledger.sha256(),
            ledger_revision: self.ledger_revision,
            open_ids: self.ledger.open_ids(),
            done_ids: self.ledger.done_ids(),
        }
    }

    pub fn all_ledger_evidence(&self) -> BTreeSet<String> {
        self.ledger
            .items
            .iter()
            .flat_map(|item| item.evidence.iter().cloned())
            .collect()
    }

    pub fn render_pinned_message(&self) -> String {
        let mut out = String::from(PINNED_CONTEXT_PREFIX);
        if !self.mission.trim().is_empty() {
            out.push_str("\n\n## Mission\n");
            out.push_str(self.mission.trim_end());
        }
        if !self.rules.trim().is_empty() {
            out.push_str("\n\n## Standing Rules\n");
            out.push_str(self.rules.trim_end());
        }
        out.push_str(&format!(
            "\n\n## Ledger (revision {})\n",
            self.ledger_revision
        ));
        if self.ledger.items.is_empty() {
            out.push_str("(no ledger items yet; use update_ledger to add and track work items)");
        } else {
            for item in &self.ledger.items {
                out.push_str(&format!(
                    "- [{}] ({}) {}",
                    item.id,
                    item.status.as_str(),
                    item.title
                ));
                if let Some(owner) = &item.owner {
                    out.push_str(&format!(" | owner: {owner}"));
                }
                if !item.evidence.is_empty() {
                    out.push_str(&format!(" | evidence: {}", item.evidence.join(", ")));
                }
                if let Some(notes) = &item.notes {
                    out.push_str(&format!(" | notes: {notes}"));
                }
                out.push('\n');
            }
            if out.ends_with('\n') {
                out.pop();
            }
        }
        out
    }

    pub fn apply_update(
        &mut self,
        request: &LedgerUpdateRequest,
    ) -> Result<LedgerUpdateOutcome, String> {
        if !is_valid_ledger_id(&request.id) {
            return Err(
                "invalid ledger id: use 1..64 ASCII letters, digits, '.', '_' or '-', starting with a letter or digit"
                    .into(),
            );
        }
        let existing_index = self
            .ledger
            .items
            .iter()
            .position(|item| item.id == request.id);
        let existing = existing_index.map(|idx| &self.ledger.items[idx]);

        // Strict append-only closure rule: closed (`done`) items cannot be reopened or modified by the worker.
        if let Some(prev) = existing
            && prev.status == LedgerStatus::Done
        {
            return Err(format!(
                "ledger item '{}' is already done and cannot be reopened or altered by the worker; create a new follow-up ID referencing '{}' in notes instead",
                request.id, request.id
            ));
        }

        let already_verified: BTreeSet<String> = existing
            .map(|item| item.evidence.iter().cloned().collect())
            .unwrap_or_default();

        let mut verified_evidence = Vec::new();
        let mut merged_evidence: Vec<String> = existing
            .map(|item| item.evidence.clone())
            .unwrap_or_default();
        for entry in &request.evidence {
            let trimmed = entry.trim();
            if trimmed.is_empty() || trimmed.len() > MAX_LEDGER_TEXT_BYTES {
                return Err("evidence entry must be nonempty and at most 2048 bytes".into());
            }
            let kind = self.observed.verify_citation(trimmed, &already_verified)?;
            verified_evidence.push(json!({"citation": trimmed, "verified_as": kind}));
            if !merged_evidence.iter().any(|existing| existing == trimmed) {
                merged_evidence.push(trimmed.to_owned());
            }
        }
        if merged_evidence.len() > MAX_EVIDENCE_PER_ITEM {
            return Err(format!(
                "ledger item '{}' would exceed {} evidence entries",
                request.id, MAX_EVIDENCE_PER_ITEM
            ));
        }
        if request.status == LedgerStatus::Done && merged_evidence.is_empty() {
            return Err(format!(
                "closing ledger item '{}' as done requires at least one verified evidence citation from this session",
                request.id
            ));
        }

        let title = match (&request.title, existing) {
            (Some(title), _) => {
                let trimmed = title.trim();
                if trimmed.is_empty() || trimmed.len() > MAX_LEDGER_TEXT_BYTES {
                    return Err("ledger title must be nonempty and at most 2048 bytes".into());
                }
                trimmed.to_owned()
            }
            (None, Some(prev)) => prev.title.clone(),
            (None, None) => {
                return Err(format!(
                    "adding new ledger item '{}' requires a nonempty title",
                    request.id
                ));
            }
        };
        let owner = match (&request.owner, existing) {
            (Some(owner), _) => {
                let trimmed = owner.trim();
                if trimmed.is_empty() || trimmed.len() > MAX_LEDGER_TEXT_BYTES {
                    return Err("ledger owner must be nonempty and at most 2048 bytes".into());
                }
                Some(trimmed.to_owned())
            }
            (None, Some(prev)) => prev.owner.clone(),
            (None, None) => None,
        };
        let notes = match (&request.notes, existing) {
            (Some(notes), _) => {
                let trimmed = notes.trim();
                if trimmed.is_empty() || trimmed.len() > MAX_LEDGER_TEXT_BYTES {
                    return Err("ledger notes must be nonempty and at most 2048 bytes".into());
                }
                Some(trimmed.to_owned())
            }
            (None, Some(prev)) => prev.notes.clone(),
            (None, None) => None,
        };

        if existing_index.is_none() && self.ledger.items.len() >= MAX_LEDGER_ITEMS {
            return Err(format!(
                "ledger already has maximum {MAX_LEDGER_ITEMS} items"
            ));
        }

        let previous_status = existing.map(|item| item.status);
        let updated = LedgerItem {
            id: request.id.clone(),
            title,
            status: request.status,
            owner,
            evidence: merged_evidence,
            notes,
        };
        if let Some(idx) = existing_index {
            self.ledger.items[idx] = updated.clone();
        } else {
            self.ledger.items.push(updated.clone());
        }
        self.ledger_revision += 1;
        let in_force = self.in_force();
        Ok(LedgerUpdateOutcome {
            previous_status,
            item: updated,
            verified_evidence,
            in_force,
        })
    }
}

/// JSON schema definition for the controller-owned `update_ledger` tool.
pub fn update_ledger_tool_schema() -> Value {
    json!({
        "type": "function",
        "function": {
            "name": "update_ledger",
            "description": "Add or update a tracked item in the pinned long-work ledger. Closing an item (`status: \"done\"`) requires verified evidence citations from this session: `ref:<evidence_log_path>` from an exit-0 exec result, `read:<path>` for paths read via read_file (if inspected via exec such as sed/grep/tail, cite `ref:<evidence_log_path>` instead), `file:<path>` for paths written via write_file, `cmd:<exact_exit_0_command>`, or `commit:<sha>`. Closed items cannot be reopened; add a new follow-up ID instead.",
            "parameters": {
                "type": "object",
                "properties": {
                    "id": {"type": "string"},
                    "status": {"type": "string", "enum": ["open", "in_progress", "done", "blocked"]},
                    "title": {"type": "string"},
                    "owner": {"type": "string"},
                    "evidence": {"type": "array", "items": {"type": "string"}},
                    "notes": {"type": "string"}
                },
                "required": ["id", "status"],
                "additionalProperties": false
            }
        }
    })
}

pub fn parse_ledger_update_arguments(arguments: &Value) -> Result<LedgerUpdateRequest, String> {
    let obj = arguments
        .as_object()
        .ok_or_else(|| "update_ledger arguments must be a JSON object".to_owned())?;
    let id = obj
        .get("id")
        .and_then(Value::as_str)
        .ok_or_else(|| "update_ledger requires string id".to_owned())?
        .trim()
        .to_owned();
    let status = LedgerStatus::parse(
        obj.get("status")
            .and_then(Value::as_str)
            .ok_or_else(|| "update_ledger requires string status".to_owned())?,
    )?;
    let title = obj.get("title").and_then(Value::as_str).map(str::to_owned);
    let owner = obj.get("owner").and_then(Value::as_str).map(str::to_owned);
    let notes = obj.get("notes").and_then(Value::as_str).map(str::to_owned);
    let evidence = match obj.get("evidence") {
        None => Vec::new(),
        Some(Value::Array(items)) => items
            .iter()
            .map(|v| {
                v.as_str()
                    .map(str::to_owned)
                    .ok_or_else(|| "update_ledger evidence entries must be strings".to_owned())
            })
            .collect::<Result<Vec<_>, _>>()?,
        Some(_) => return Err("update_ledger evidence must be an array of strings".into()),
    };
    Ok(LedgerUpdateRequest {
        id,
        status,
        title,
        owner,
        evidence,
        notes,
    })
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct SummaryCheckReport {
    pub ok: bool,
    pub missing_sections: Vec<String>,
    pub missing_open_ids: Vec<String>,
    pub reopened_closed_ids: Vec<String>,
    #[serde(default)]
    pub prematurely_closed_ids: Vec<String>,
    pub unverified_evidence: Vec<String>,
}

fn is_id_byte(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.')
}

fn contains_whole_id(haystack: &str, id: &str) -> bool {
    if id.is_empty() {
        return false;
    }
    let bytes = haystack.as_bytes();
    let id_bytes = id.as_bytes();
    let mut start = 0;
    while let Some(offset) = haystack[start..].find(id) {
        let pos = start + offset;
        let end = pos + id_bytes.len();
        let left_ok = pos == 0 || !is_id_byte(bytes[pos - 1]);
        let right_ok = end == bytes.len() || !is_id_byte(bytes[end]);
        if left_ok && right_ok {
            return true;
        }
        start = pos + 1;
    }
    false
}

fn contains_id_outside_reference(
    section_body: &str,
    id: &str,
    reference_prefixes: &[&str],
) -> bool {
    for line in section_body.lines() {
        let lower = line.to_ascii_lowercase();
        let id_lower = id.to_ascii_lowercase();
        let mut start = 0;
        let bytes = line.as_bytes();
        while let Some(offset) = lower[start..].find(&id_lower) {
            let pos = start + offset;
            let end = pos + id.len();
            let left_ok = pos == 0 || !is_id_byte(bytes[pos - 1]);
            let right_ok = end == bytes.len() || !is_id_byte(bytes[end]);
            if left_ok && right_ok {
                let prefix = lower[..pos].trim_end_matches(['`', '[', '(']);
                let is_reference = reference_prefixes
                    .iter()
                    .any(|marker| prefix.ends_with(marker));
                if !is_reference {
                    return true;
                }
            }
            start = pos + 1;
        }
    }
    false
}

fn contains_reopened_closed_id(section_body: &str, id: &str) -> bool {
    const REFERENCE_PREFIXES: [&str; 6] = [
        "follow-up to ",
        "followup to ",
        "after ",
        "replaces ",
        "supersedes ",
        "from ",
    ];
    contains_id_outside_reference(section_body, id, &REFERENCE_PREFIXES)
}

fn contains_prematurely_closed_id(section_body: &str, id: &str) -> bool {
    const REFERENCE_PREFIXES: [&str; 8] = [
        "for ",
        "blocks ",
        "unblocks ",
        "before ",
        "towards ",
        "toward ",
        "needed by ",
        "enables ",
    ];
    contains_id_outside_reference(section_body, id, &REFERENCE_PREFIXES)
}

fn canonical_section_name(heading: &str) -> Option<&'static str> {
    let cleaned = heading
        .trim()
        .trim_start_matches('#')
        .trim()
        .trim_end_matches(':')
        .trim();
    STRUCTURED_SUMMARY_SECTIONS
        .iter()
        .copied()
        .find(|expected| expected.eq_ignore_ascii_case(cleaned))
}

fn parse_summary_sections(summary: &str) -> BTreeMap<&'static str, String> {
    let mut sections: BTreeMap<&'static str, String> = BTreeMap::new();
    let mut current: Option<&'static str> = None;
    for line in summary.lines() {
        let trimmed = line.trim();
        if trimmed.starts_with('#')
            && let Some(name) = canonical_section_name(trimmed)
        {
            current = Some(name);
            sections.entry(name).or_default();
            continue;
        }
        if let Some(name) = current {
            let entry = sections.entry(name).or_default();
            if !entry.is_empty() {
                entry.push('\n');
            }
            entry.push_str(line);
        }
    }
    sections
}

fn extract_explicit_evidence_tokens(text: &str) -> Vec<String> {
    let mut tokens = Vec::new();
    let mut seen = BTreeSet::new();
    for raw in text.split_whitespace() {
        let mut cleaned = raw;
        loop {
            let next = cleaned
                .trim_matches(|c: char| {
                    matches!(
                        c,
                        '`' | ',' | ';' | '(' | ')' | '[' | ']' | '{' | '}' | '"' | '\'' | '*'
                    )
                })
                .trim_end_matches(['.', ':']);
            if next.len() == cleaned.len() {
                break;
            }
            cleaned = next;
        }
        if cleaned.is_empty() {
            continue;
        }
        let is_prefixed = cleaned.starts_with("ref:")
            || cleaned.starts_with("read:")
            || cleaned.starts_with("file:")
            || cleaned.starts_with("commit:");
        let is_tool_ref = cleaned.starts_with("tool-") && cleaned.ends_with(".json");
        if (is_prefixed || is_tool_ref) && seen.insert(cleaned.to_owned()) {
            tokens.push(cleaned.to_owned());
        }
    }
    tokens
}

/// Deterministic plain-code check of a structured compaction summary against
/// the live pinned ledger and session-observed facts.
pub fn check_structured_summary(
    summary: &str,
    state: Option<&LongWorkState>,
) -> SummaryCheckReport {
    let sections = parse_summary_sections(summary);
    let missing_sections: Vec<String> = STRUCTURED_SUMMARY_SECTIONS
        .iter()
        .filter(|name| !sections.contains_key(*name))
        .map(|name| (*name).to_owned())
        .collect();

    let mut missing_open_ids = Vec::new();
    let mut reopened_closed_ids = Vec::new();
    let mut prematurely_closed_ids = Vec::new();
    let mut unverified_evidence = Vec::new();

    if let Some(state) = state {
        let active_bodies: Vec<&str> = ["Open items", "Work in progress"]
            .iter()
            .filter_map(|name| sections.get(name).map(String::as_str))
            .collect();
        let done_body = sections.get("Items done").map(String::as_str);

        for item in &state.ledger.items {
            if item.status.is_open() {
                let present_in_active = if active_bodies.is_empty() {
                    contains_whole_id(summary, &item.id)
                } else {
                    active_bodies
                        .iter()
                        .any(|body| contains_whole_id(body, &item.id))
                };
                if !present_in_active {
                    missing_open_ids.push(item.id.clone());
                }
                if let Some(done) = done_body
                    && contains_prematurely_closed_id(done, &item.id)
                {
                    prematurely_closed_ids.push(item.id.clone());
                }
            }
        }

        for item in &state.ledger.items {
            if item.status == LedgerStatus::Done
                && active_bodies
                    .iter()
                    .any(|body| contains_reopened_closed_id(body, &item.id))
            {
                reopened_closed_ids.push(item.id.clone());
            }
        }

        if let Some(done_body) = done_body {
            let verified_on_ledger = state.all_ledger_evidence();
            for token in extract_explicit_evidence_tokens(done_body) {
                if state
                    .observed
                    .verify_citation(&token, &verified_on_ledger)
                    .is_err()
                {
                    unverified_evidence.push(token);
                }
            }
        }
    }

    let ok = missing_sections.is_empty()
        && missing_open_ids.is_empty()
        && reopened_closed_ids.is_empty()
        && prematurely_closed_ids.is_empty()
        && unverified_evidence.is_empty();
    SummaryCheckReport {
        ok,
        missing_sections,
        missing_open_ids,
        reopened_closed_ids,
        prematurely_closed_ids,
        unverified_evidence,
    }
}

/// Format deterministic controller feedback for a single bounded structured-summary
/// repair retry when plain-code checks catch missing sections, ledger drift,
/// unverified citations, empty text, or an unchanged stale summary.
pub fn format_summary_repair_feedback(
    report: &SummaryCheckReport,
    empty: bool,
    stale_unchanged: bool,
) -> String {
    let mut problems = Vec::new();
    if empty {
        problems.push(
            "Your summary response had empty final text. Write the complete 7-section structured summary directly in your final response.".to_owned(),
        );
    }
    if stale_unchanged {
        problems.push(
            "Your summary was identical to the previous summary even though this span ran commands, edited files, or updated the ledger. Update the summary to reflect what actually happened in the folded exchanges.".to_owned(),
        );
    }
    if !report.missing_sections.is_empty() {
        problems.push(format!(
            "Missing required section headings (include every heading verbatim): {}.",
            report.missing_sections.join(", ")
        ));
    }
    if !report.missing_open_ids.is_empty() {
        problems.push(format!(
            "Open ledger item IDs dropped from `## Open items` / `## Work in progress`: {}. List every open ID under `## Open items` or `## Work in progress`.",
            report.missing_open_ids.join(", ")
        ));
    }
    if !report.reopened_closed_ids.is_empty() {
        problems.push(format!(
            "Closed (`done`) ledger item IDs appeared under `## Open items` / `## Work in progress`: {}. Remove all mentions of closed IDs from `## Open items` and `## Work in progress` (even in notes saying they are closed—write simply `none` when a section is empty), and keep them only under `## Items done`.",
            report.reopened_closed_ids.join(", ")
        ));
    }
    if !report.prematurely_closed_ids.is_empty() {
        problems.push(format!(
            "Still-open ledger item IDs were listed under `## Items done`: {}. Move them back to `## Open items` or `## Work in progress` until `update_ledger` accepts closing them.",
            report.prematurely_closed_ids.join(", ")
        ));
    }
    if !report.unverified_evidence.is_empty() {
        problems.push(format!(
            "Unverified evidence citations under `## Items done`: {}. Delete or rewrite every listed token: `ref:tool-...json` is valid only for exit-0 `exec` or successful controller tool logs (never non-zero `exec` such as `grep` exit 1); `file:<path>` is valid only for files written via `write_file` in this session; `read:<path>` is valid only for files read via `read_file` in this session. For helper scratch files or `exec`-inspected files, remove the `file:`/`read:` prefix (write the plain filename alongside `ref:<helper_id>` or an exit-0 `ref:...`), or keep only the verified citations already on the pinned Ledger.",
            report.unverified_evidence.join(", ")
        ));
    }
    format!(
        "Your compaction summary failed deterministic verification and was not applied:\n- {}\n\nRewrite the complete 7-section structured summary now, fixing every issue above. Do not call any tools.",
        problems.join("\n- ")
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_state() -> LongWorkState {
        let ctx = LongWorkContext {
            mission: "Ship telemetry repair safely.".into(),
            rules: "SR1: Preserve input order.\nSR2: Do not touch frozen tests.".into(),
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
                        title: "Write answers".into(),
                        status: LedgerStatus::Open,
                        owner: None,
                        evidence: Vec::new(),
                        notes: None,
                    },
                ],
            },
        };
        ctx.validate().unwrap();
        LongWorkState::from_context(&ctx)
    }

    #[test]
    fn closing_requires_observed_evidence_and_closed_items_stay_closed() {
        let mut state = sample_state();
        // Fabricated result.txt must be rejected (2026-10-22 failure mode).
        let err = state
            .apply_update(&LedgerUpdateRequest {
                id: "L1".into(),
                status: LedgerStatus::Done,
                title: None,
                owner: None,
                evidence: vec!["file:result.txt".into()],
                notes: None,
            })
            .unwrap_err();
        assert!(err.contains("unverified file evidence"), "{err}");

        // Failed command does not count as evidence.
        state.observed.observe_tool_result(
            "exec",
            &json!({"command": "pytest -q"}),
            &json!({"exit_code": 1, "timed_out": false, "evidence_log_path": "tool-aaa-1.json"}),
        );
        let err = state
            .apply_update(&LedgerUpdateRequest {
                id: "L1".into(),
                status: LedgerStatus::Done,
                title: None,
                owner: None,
                evidence: vec!["ref:tool-aaa-1.json".into()],
                notes: None,
            })
            .unwrap_err();
        assert!(err.contains("unverified"), "{err}");

        // Passing write_file and exit-0 exec verify closure.
        state.observed.observe_tool_result(
            "write_file",
            &json!({"path": "/work/ingest.py", "content": "ok"}),
            &json!({"bytes": 2}),
        );
        state.observed.observe_tool_result(
            "exec",
            &json!({"command": "pytest -q"}),
            &json!({"exit_code": 0, "timed_out": false, "stdout": "[main 9f17b10] fix", "evidence_log_path": "tool-aaa-2.json"}),
        );
        let out = state
            .apply_update(&LedgerUpdateRequest {
                id: "L1".into(),
                status: LedgerStatus::Done,
                title: None,
                owner: None,
                evidence: vec![
                    "file:ingest.py".into(),
                    "ref:tool-aaa-2.json".into(),
                    "commit:9f17b10".into(),
                ],
                notes: Some("verified".into()),
            })
            .unwrap();
        assert_eq!(out.in_force.ledger_revision, 1);
        assert_eq!(out.in_force.done_ids, vec!["L1"]);
        assert_eq!(out.in_force.open_ids, vec!["L2"]);

        // Reopening a done item is strictly rejected.
        let err = state
            .apply_update(&LedgerUpdateRequest {
                id: "L1".into(),
                status: LedgerStatus::InProgress,
                title: None,
                owner: None,
                evidence: Vec::new(),
                notes: None,
            })
            .unwrap_err();
        assert!(err.contains("cannot be reopened"), "{err}");
    }

    #[test]
    fn structured_summary_check_catches_dropped_came_back_and_invented() {
        let mut state = sample_state();
        state.observed.observe_tool_result(
            "write_file",
            &json!({"path": "ingest.py", "content": "ok"}),
            &json!({"bytes": 2}),
        );
        state
            .apply_update(&LedgerUpdateRequest {
                id: "L1".into(),
                status: LedgerStatus::Done,
                title: None,
                owner: None,
                evidence: vec!["file:ingest.py".into()],
                notes: None,
            })
            .unwrap();

        let good = "\
## Rules in force
- SR1, SR2
## Open items
- L2: Write answers
## Items done
- L1: Fix ingest parser (`file:ingest.py`)
## Work in progress
- none
## Settled results
- ingest.py fixed
## Open questions
- none
## Free notes
- none";
        let report = check_structured_summary(good, Some(&state));
        assert!(report.ok, "{report:?}");

        let bad = "\
## Rules in force
- SR1
## Open items
- L1: redo ingest parser
## Items done
- L1: (`file:result.txt`, `ref:tool-deadbeef-9.json`)
## Work in progress
- none
## Settled results
- none
## Open questions
- none";
        let report = check_structured_summary(bad, Some(&state));
        assert!(!report.ok);
        assert_eq!(report.missing_sections, vec!["Free notes"]);
        assert_eq!(report.missing_open_ids, vec!["L2"]);
        assert_eq!(report.reopened_closed_ids, vec!["L1"]);
        assert!(report.prematurely_closed_ids.is_empty());
        assert_eq!(
            report.unverified_evidence,
            vec!["file:result.txt", "ref:tool-deadbeef-9.json"]
        );
    }

    #[test]
    fn read_file_evidence_verifies_read_prefix_and_premature_closure_is_caught() {
        let mut state = sample_state();
        state.observed.observe_tool_result(
            "read_file",
            &json!({"path": "/work/STATE.md"}),
            &json!({"content": "pinned state", "offset_bytes": 0, "truncated": false}),
        );
        // Read-only file must NOT satisfy `file:` (write_file), and error hints `read:`.
        let err = state
            .apply_update(&LedgerUpdateRequest {
                id: "L1".into(),
                status: LedgerStatus::Done,
                title: None,
                owner: None,
                evidence: vec!["file:STATE.md".into()],
                notes: None,
            })
            .unwrap_err();
        assert!(err.contains("use `read:STATE.md`"), "{err}");

        // Unread file must fail `read:`.
        let err = state
            .apply_update(&LedgerUpdateRequest {
                id: "L1".into(),
                status: LedgerStatus::Done,
                title: None,
                owner: None,
                evidence: vec!["read:MISSING.md".into()],
                notes: None,
            })
            .unwrap_err();
        assert!(err.contains("unverified read evidence"), "{err}");

        // While L1 is still open, listing L1 under `## Items done` triggers prematurely_closed_ids
        // and missing_open_ids, and unverified `read:MISSING.md` triggers unverified_evidence.
        let premature = "\
## Rules in force
- SR1, SR2
## Open items
- L2: Write answers
## Items done
- L1: Read audit (`read:STATE.md`, `read:MISSING.md`)
## Work in progress
- none
## Settled results
- none
## Open questions
- none
## Free notes
- none";
        let report = check_structured_summary(premature, Some(&state));
        assert!(!report.ok);
        assert_eq!(report.missing_open_ids, vec!["L1"]);
        assert_eq!(report.prematurely_closed_ids, vec!["L1"]);
        assert_eq!(report.unverified_evidence, vec!["read:MISSING.md"]);

        // Closing L1 with verified `read:STATE.md` succeeds cleanly.
        let out = state
            .apply_update(&LedgerUpdateRequest {
                id: "L1".into(),
                status: LedgerStatus::Done,
                title: None,
                owner: None,
                evidence: vec!["read:STATE.md".into()],
                notes: Some("audited".into()),
            })
            .unwrap();
        assert_eq!(out.verified_evidence[0]["verified_as"], "read");
        assert_eq!(out.in_force.done_ids, vec!["L1"]);

        // Reference to open L2 inside a done item's note ("unblocks L2") is not a false positive.
        let clean = "\
## Rules in force
- SR1, SR2
## Open items
- L2: Write answers
## Items done
- L1: Audited (`read:STATE.md`; unblocks L2)
## Work in progress
- none
## Settled results
- none
## Open questions
- none
## Free notes
- none";
        let report = check_structured_summary(clean, Some(&state));
        assert!(report.ok, "{report:?}");
    }

    #[test]
    fn oversized_exec_command_does_not_violate_observed_evidence_bounds() {
        let mut observed = ObservedEvidence::default();
        let long_cmd = format!(
            "python3 - <<'EOF'\n{}\nEOF",
            "x".repeat(MAX_OBSERVED_ENTRY_BYTES + 256)
        );
        observed.observe_tool_result(
            "exec",
            &json!({"command": long_cmd}),
            &json!({
                "exit_code": 0,
                "timed_out": false,
                "evidence_log_path": "tool-abc12345-33.json",
                "stdout": "ok\n",
            }),
        );
        // Oversized command text is skipped while its short evidence_ref stays citable and valid.
        assert!(observed.passed_commands.is_empty());
        assert!(observed.evidence_refs.contains("tool-abc12345-33.json"));
        observed.validate().unwrap();
    }

    #[test]
    fn extract_evidence_tokens_strips_nested_markdown_and_sentence_punctuation() {
        let mut state = sample_state();
        state.observed.observe_tool_result(
            "exec",
            &json!({"command": "pytest"}),
            &json!({"exit_code": 0, "timed_out": false, "evidence_log_path": "tool-0811c199-170.json"}),
        );
        state.observed.observe_tool_result(
            "read_file",
            &json!({"path": "pipeline/rules.py"}),
            &json!({"content": "ok"}),
        );
        state
            .apply_update(&LedgerUpdateRequest {
                id: "L1".into(),
                status: LedgerStatus::Done,
                title: None,
                owner: None,
                evidence: vec!["ref:tool-0811c199-170.json".into()],
                notes: None,
            })
            .unwrap();
        let summary = "\
## Rules in force
- SR1, SR2
## Open items
- L2: pending
## Items done
- L1: done via (`ref:tool-0811c199-170.json`). Also checked **`read:pipeline/rules.py`**.
## Work in progress
- none
## Settled results
- none
## Open questions
- none
## Free notes
- none";
        let report = check_structured_summary(summary, Some(&state));
        assert!(report.ok, "{report:?}");
    }

    #[test]
    fn successful_non_exec_tool_logs_are_citable_while_nonzero_exec_stays_rejected() {
        let mut state = sample_state();
        state.observed.observe_tool_result(
            "read_file",
            &json!({"path": "src/lib.rs"}),
            &json!({"content": "ok", "evidence_log_path": "tool-aaa11111-05.json"}),
        );
        state.observed.observe_tool_result(
            "diff_helper_claims",
            &json!({"left_helper_id": "helper-001", "right_helper_id": "helper-002"}),
            &json!({"matched_claim_ids": ["C1"], "evidence_log_path": "tool-aaa11111-12.json"}),
        );
        state.observed.observe_tool_result(
            "exec",
            &json!({"command": "grep missing file.txt"}),
            &json!({"exit_code": 1, "timed_out": false, "evidence_log_path": "tool-aaa11111-29.json"}),
        );
        assert!(
            state
                .observed
                .evidence_refs
                .contains("tool-aaa11111-05.json")
        );
        assert!(
            state
                .observed
                .evidence_refs
                .contains("tool-aaa11111-12.json")
        );
        assert!(
            !state
                .observed
                .evidence_refs
                .contains("tool-aaa11111-29.json")
        );
        state
            .apply_update(&LedgerUpdateRequest {
                id: "L1".into(),
                status: LedgerStatus::Done,
                title: None,
                owner: None,
                evidence: vec![
                    "ref:tool-aaa11111-05.json".into(),
                    "ref:tool-aaa11111-12.json".into(),
                ],
                notes: None,
            })
            .unwrap();
        let bad_summary = "\
## Rules in force
- SR1, SR2
## Open items
- L2: pending
## Items done
- L1: ref:tool-aaa11111-05.json ref:tool-aaa11111-12.json ref:tool-aaa11111-29.json file:helper-scratch.txt
## Work in progress
- none
## Settled results
- none
## Open questions
- none
## Free notes
- none";
        let report = check_structured_summary(bad_summary, Some(&state));
        assert!(!report.ok);
        assert_eq!(
            report.unverified_evidence,
            vec!["ref:tool-aaa11111-29.json", "file:helper-scratch.txt"]
        );
        let feedback = format_summary_repair_feedback(&report, false, false);
        assert!(feedback.contains("non-zero `exec`"));
        assert!(feedback.contains("remove the `file:`/`read:` prefix"));
    }
}
