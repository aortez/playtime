//! Claim-first helper report contracts, deterministic claim diffing, and Lead
//! orchestration tool schemas.
//!
//! Pure, I/O-free types shared across `playtime-protocol`, `playtime-engine`,
//! `playtime-chat`, and Devbot integration.

use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

pub const HELPER_PROTOCOL_VERSION: u32 = 1;
pub const HELPER_CAPABILITY: &str = "playtime-helper-v1";
pub const LEAD_CAPABILITY: &str = "playtime-lead-v1";

pub const MAX_CLAIMS: usize = 128;
pub const MAX_CLAIM_ID_BYTES: usize = 64;
pub const MAX_CLAIM_TEXT_BYTES: usize = 4096;
pub const MAX_EVIDENCE_REFS_PER_CLAIM: usize = 16;
pub const MAX_ARTIFACTS: usize = 128;
pub const MAX_HELPER_SUMMARY_BYTES: usize = 16 * 1024;
pub const MAX_HELPER_REPORT_BYTES: usize = 1024 * 1024;
pub const MAX_EXPECTED_CLAIM_IDS: usize = 64;
pub const MAX_HELPER_BRIEF_BYTES: usize = 64 * 1024;
pub const MAX_HELPER_LABEL_BYTES: usize = 64;

pub fn is_valid_identifier(value: &str, max_bytes: usize) -> bool {
    !value.is_empty()
        && value.len() <= max_bytes
        && value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
        && value
            .bytes()
            .next()
            .is_some_and(|b| b.is_ascii_alphanumeric())
}

pub fn is_valid_sha256_hex(value: &str) -> bool {
    value.len() == 64
        && value
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

/// Whether a declared unit represents a ratio, fraction, rate, or percentage
/// that must carry an explicit non-empty `denominator`.
pub fn unit_requires_denominator(unit: &str) -> bool {
    let lower = unit.trim().to_ascii_lowercase();
    lower.contains('%')
        || lower.contains('/')
        || lower.contains("percent")
        || lower.contains("ratio")
        || lower.contains("rate")
        || lower.contains("fraction")
        || lower.contains("proportion")
        || lower.contains("share")
        || lower.starts_with("per ")
        || lower.contains(" per ")
        || lower.contains("_per_")
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum HelperStatus {
    Done,
    Blocked,
    NeedsInput,
}

impl HelperStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Done => "done",
            Self::Blocked => "blocked",
            Self::NeedsInput => "needs_input",
        }
    }
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ClaimStatus {
    Verified,
    Refuted,
    Blocked,
    Unobserved,
}

impl ClaimStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Verified => "verified",
            Self::Refuted => "refuted",
            Self::Blocked => "blocked",
            Self::Unobserved => "unobserved",
        }
    }

    pub fn requires_evidence(self) -> bool {
        matches!(self, Self::Verified | Self::Refuted)
    }
}

/// Model-authored claim-first entry before harness evidence resolution.
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ModelHelperClaim {
    pub id: String,
    pub statement: String,
    pub status: ClaimStatus,
    pub value: Value,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unit: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub denominator: Option<String>,
    #[serde(default)]
    pub evidence_refs: Vec<String>,
}

/// Model-authored scratch artifact declaration checked against disk SHA-256.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ModelHelperArtifact {
    pub path: String,
    pub sha256: String,
    pub description: String,
}

/// Raw claim-first helper report submitted by the helper model.
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ModelHelperReport {
    pub status: HelperStatus,
    pub claims: Vec<ModelHelperClaim>,
    pub summary: String,
    #[serde(default)]
    pub artifacts: Vec<ModelHelperArtifact>,
    #[serde(default)]
    pub not_checked: Vec<String>,
    #[serde(default)]
    pub questions: Vec<String>,
    #[serde(default)]
    pub blockers: Vec<String>,
}

/// Harness-resolved evidence entry bound to a committed tool log from the
/// same invocation.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ResolvedClaimEvidence {
    pub evidence_ref: String,
    pub tool: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub command: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exit_code: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
}

/// Plain-code verified claim with resolved tool evidence.
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct VerifiedClaim {
    pub id: String,
    pub statement: String,
    pub status: ClaimStatus,
    pub value: Value,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unit: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub denominator: Option<String>,
    pub evidence: Vec<ResolvedClaimEvidence>,
}

/// Plain-code verified scratch artifact checked against on-disk SHA-256.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct VerifiedHelperArtifact {
    pub path: String,
    pub sha256: String,
    pub size_bytes: u64,
    pub description: String,
}

/// Canonical verified helper report stored on disk and surfaced to the Lead.
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct VerifiedHelperReport {
    pub schema_version: u32,
    pub status: HelperStatus,
    pub claims: Vec<VerifiedClaim>,
    pub summary: String,
    pub artifacts: Vec<VerifiedHelperArtifact>,
    pub not_checked: Vec<String>,
    pub questions: Vec<String>,
    pub blockers: Vec<String>,
}

impl VerifiedHelperReport {
    /// Compact claim-first projection delivered in `wait_events` so the Lead
    /// inspects structured claims first and drills into full logs only on demand.
    pub fn compact_summary(&self) -> Value {
        let claims: Vec<Value> = self
            .claims
            .iter()
            .map(|c| {
                let mut item = json!({
                    "id": c.id,
                    "status": c.status,
                    "value": c.value,
                    "statement": c.statement,
                    "evidence_count": c.evidence.len(),
                });
                if let Some(unit) = &c.unit {
                    item["unit"] = unit.clone().into();
                }
                if let Some(denom) = &c.denominator {
                    item["denominator"] = denom.clone().into();
                }
                let non_zero: Vec<i64> = c
                    .evidence
                    .iter()
                    .filter_map(|e| e.exit_code.filter(|&code| code != 0))
                    .collect();
                if !non_zero.is_empty() {
                    item["non_zero_exit_codes"] = non_zero.into();
                }
                item
            })
            .collect();
        let artifacts: Vec<Value> = self
            .artifacts
            .iter()
            .map(|a| {
                json!({
                    "path": a.path,
                    "sha256": a.sha256,
                    "size_bytes": a.size_bytes,
                })
            })
            .collect();
        json!({
            "status": self.status,
            "claims": claims,
            "summary": self.summary,
            "artifacts": artifacts,
            "not_checked": self.not_checked,
            "questions": self.questions,
            "blockers": self.blockers,
        })
    }
}

/// Pure structural validation of a `ModelHelperReport` before filesystem/tool
/// evidence resolution. Returns all violations found so repair prompts can fix
/// every issue in a single repair turn.
pub fn validate_model_report_structure(
    report: &ModelHelperReport,
    expected_claim_ids: &[String],
) -> Vec<String> {
    let mut errors = Vec::new();
    if report.summary.trim().is_empty() {
        errors.push("summary must be a non-empty string".into());
    } else if report.summary.len() > MAX_HELPER_SUMMARY_BYTES {
        errors.push(format!(
            "summary exceeds maximum size of {MAX_HELPER_SUMMARY_BYTES} bytes"
        ));
    }
    if report.claims.len() > MAX_CLAIMS {
        errors.push(format!("claims exceeds maximum of {MAX_CLAIMS} entries"));
    }
    if report.artifacts.len() > MAX_ARTIFACTS {
        errors.push(format!(
            "artifacts exceeds maximum of {MAX_ARTIFACTS} entries"
        ));
    }

    let mut seen_claims = BTreeSet::new();
    let mut active_verified_or_refuted = 0usize;
    for claim in &report.claims {
        if !is_valid_identifier(&claim.id, MAX_CLAIM_ID_BYTES) {
            errors.push(format!(
                "claim id {:?} must match [A-Za-z0-9][A-Za-z0-9._-]{{0,63}}",
                claim.id
            ));
        } else if !seen_claims.insert(claim.id.clone()) {
            errors.push(format!("duplicate claim id {:?}", claim.id));
        }
        if claim.statement.trim().is_empty() || claim.statement.len() > MAX_CLAIM_TEXT_BYTES {
            errors.push(format!(
                "claim {:?} statement must be 1..={MAX_CLAIM_TEXT_BYTES} non-whitespace bytes",
                claim.id
            ));
        }
        if claim.status.requires_evidence() {
            active_verified_or_refuted += 1;
            if claim.evidence_refs.is_empty() {
                errors.push(format!(
                    "claim {:?} has status {:?} and requires at least one evidence_ref from this invocation",
                    claim.id, claim.status
                ));
            }
            if claim.value.is_null() {
                errors.push(format!(
                    "claim {:?} has status {:?} and must provide a non-null value",
                    claim.id, claim.status
                ));
            }
            if claim.value.as_str().is_some_and(|s| s.trim().is_empty()) {
                errors.push(format!(
                    "claim {:?} has status {:?} and must not have an empty string value",
                    claim.id, claim.status
                ));
            }
        }
        if claim.evidence_refs.len() > MAX_EVIDENCE_REFS_PER_CLAIM {
            errors.push(format!(
                "claim {:?} exceeds maximum of {MAX_EVIDENCE_REFS_PER_CLAIM} evidence_refs",
                claim.id
            ));
        }
        let mut seen_refs = BTreeSet::new();
        for ev_ref in &claim.evidence_refs {
            if ev_ref.trim().is_empty() {
                errors.push(format!("claim {:?} contains empty evidence_ref", claim.id));
            } else if !seen_refs.insert(ev_ref.as_str()) {
                errors.push(format!(
                    "claim {:?} duplicates evidence_ref {:?}",
                    claim.id, ev_ref
                ));
            }
        }
        if let Some(unit) = &claim.unit {
            if unit.trim().is_empty() || unit.len() > 128 {
                errors.push(format!(
                    "claim {:?} unit must be 1..=128 non-whitespace bytes when present",
                    claim.id
                ));
            } else if (claim.value.is_number() || claim.value.is_string())
                && unit_requires_denominator(unit)
                && claim
                    .denominator
                    .as_deref()
                    .is_none_or(|d| d.trim().is_empty())
            {
                errors.push(format!(
                    "claim {:?} uses ratio/rate/percent unit {:?} and requires a non-empty denominator",
                    claim.id, unit
                ));
            }
        } else if claim.value.is_number() {
            errors.push(format!(
                "claim {:?} has numeric value {} and requires a non-empty unit",
                claim.id, claim.value
            ));
        }
        if let Some(denom) = &claim.denominator
            && (denom.trim().is_empty() || denom.len() > 256)
        {
            errors.push(format!(
                "claim {:?} denominator must be 1..=256 non-whitespace bytes when present",
                claim.id
            ));
        }
    }

    for expected in expected_claim_ids {
        if !seen_claims.contains(expected) {
            errors.push(format!(
                "missing required claim id {:?} requested by the brief",
                expected
            ));
        }
    }

    let mut seen_artifacts = BTreeSet::new();
    for artifact in &report.artifacts {
        if artifact.path.trim().is_empty()
            || artifact.path.starts_with('/')
            || artifact.path.contains('\0')
            || artifact
                .path
                .split('/')
                .any(|seg| seg.is_empty() || seg == "." || seg == "..")
        {
            errors.push(format!(
                "artifact path {:?} must be a normalized relative path inside the scratch directory",
                artifact.path
            ));
        } else if !seen_artifacts.insert(artifact.path.clone()) {
            errors.push(format!("duplicate artifact path {:?}", artifact.path));
        }
        if !is_valid_sha256_hex(&artifact.sha256) {
            errors.push(format!(
                "artifact {:?} sha256 {:?} must be exactly 64 lowercase hex characters",
                artifact.path, artifact.sha256
            ));
        }
        if artifact.description.trim().is_empty() || artifact.description.len() > 512 {
            errors.push(format!(
                "artifact {:?} description must be 1..=512 non-whitespace bytes",
                artifact.path
            ));
        }
    }

    for (field, items) in [
        ("not_checked", &report.not_checked),
        ("questions", &report.questions),
        ("blockers", &report.blockers),
    ] {
        for item in items {
            if item.trim().is_empty() || item.len() > MAX_CLAIM_TEXT_BYTES {
                errors.push(format!(
                    "{field} entries must be 1..={MAX_CLAIM_TEXT_BYTES} non-whitespace bytes"
                ));
            }
        }
    }

    match report.status {
        HelperStatus::Done => {
            if report.claims.is_empty() {
                errors.push("status \"done\" requires at least one claim".into());
            } else if active_verified_or_refuted == 0 && expected_claim_ids.is_empty() {
                errors
                    .push("status \"done\" requires at least one verified or refuted claim".into());
            }
            if !report.questions.is_empty() {
                errors.push("status \"done\" must have empty questions".into());
            }
            if !report.blockers.is_empty() {
                errors.push("status \"done\" must have empty blockers".into());
            }
        }
        HelperStatus::Blocked => {
            if report.blockers.is_empty() {
                errors.push("status \"blocked\" requires at least one blocker".into());
            }
        }
        HelperStatus::NeedsInput => {
            if report.questions.is_empty() {
                errors.push("status \"needs_input\" requires at least one question".into());
            }
        }
    }

    errors
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct FieldDifference {
    pub field: String,
    pub left: Value,
    pub right: Value,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ClaimDifference {
    pub id: String,
    pub fields: Vec<FieldDifference>,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ArtifactDifference {
    pub path: String,
    pub left_sha256: Option<String>,
    pub right_sha256: Option<String>,
    pub left_size_bytes: Option<u64>,
    pub right_size_bytes: Option<u64>,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ClaimDiffReport {
    pub left_helper_id: String,
    pub right_helper_id: String,
    pub matched_claim_ids: Vec<String>,
    pub only_in_left: Vec<String>,
    pub only_in_right: Vec<String>,
    pub differences: Vec<ClaimDifference>,
    pub artifact_differences: Vec<ArtifactDifference>,
    pub total_claim_discrepancies: usize,
    pub summary: String,
}

/// Deterministic comparison of two verified helper reports by claim ID and
/// artifact path, built for blind replication and independent auditing.
pub fn diff_verified_reports(
    left_id: &str,
    left: &VerifiedHelperReport,
    right_id: &str,
    right: &VerifiedHelperReport,
) -> ClaimDiffReport {
    let left_claims: BTreeMap<&str, &VerifiedClaim> =
        left.claims.iter().map(|c| (c.id.as_str(), c)).collect();
    let right_claims: BTreeMap<&str, &VerifiedClaim> =
        right.claims.iter().map(|c| (c.id.as_str(), c)).collect();
    let all_ids: BTreeSet<&str> = left_claims
        .keys()
        .chain(right_claims.keys())
        .copied()
        .collect();

    let mut matched_claim_ids = Vec::new();
    let mut only_in_left = Vec::new();
    let mut only_in_right = Vec::new();
    let mut differences = Vec::new();

    for id in all_ids {
        match (left_claims.get(id), right_claims.get(id)) {
            (Some(l), Some(r)) => {
                let mut fields = Vec::new();
                if l.status != r.status {
                    fields.push(FieldDifference {
                        field: "status".into(),
                        left: json!(l.status),
                        right: json!(r.status),
                    });
                }
                if l.value != r.value {
                    fields.push(FieldDifference {
                        field: "value".into(),
                        left: l.value.clone(),
                        right: r.value.clone(),
                    });
                }
                if l.unit != r.unit {
                    fields.push(FieldDifference {
                        field: "unit".into(),
                        left: json!(l.unit),
                        right: json!(r.unit),
                    });
                }
                if l.denominator != r.denominator {
                    fields.push(FieldDifference {
                        field: "denominator".into(),
                        left: json!(l.denominator),
                        right: json!(r.denominator),
                    });
                }
                if fields.is_empty() {
                    matched_claim_ids.push(id.to_owned());
                } else {
                    differences.push(ClaimDifference {
                        id: id.to_owned(),
                        fields,
                    });
                }
            }
            (Some(_), None) => only_in_left.push(id.to_owned()),
            (None, Some(_)) => only_in_right.push(id.to_owned()),
            (None, None) => unreachable!(),
        }
    }

    let left_artifacts: BTreeMap<&str, &VerifiedHelperArtifact> = left
        .artifacts
        .iter()
        .map(|a| (a.path.as_str(), a))
        .collect();
    let right_artifacts: BTreeMap<&str, &VerifiedHelperArtifact> = right
        .artifacts
        .iter()
        .map(|a| (a.path.as_str(), a))
        .collect();
    let all_artifacts: BTreeSet<&str> = left_artifacts
        .keys()
        .chain(right_artifacts.keys())
        .copied()
        .collect();
    let mut artifact_differences = Vec::new();
    for path in all_artifacts {
        let l = left_artifacts.get(path);
        let r = right_artifacts.get(path);
        if l.map(|a| (&a.sha256, a.size_bytes)) != r.map(|a| (&a.sha256, a.size_bytes)) {
            artifact_differences.push(ArtifactDifference {
                path: path.to_owned(),
                left_sha256: l.map(|a| a.sha256.clone()),
                right_sha256: r.map(|a| a.sha256.clone()),
                left_size_bytes: l.map(|a| a.size_bytes),
                right_size_bytes: r.map(|a| a.size_bytes),
            });
        }
    }

    let total_claim_discrepancies = only_in_left.len() + only_in_right.len() + differences.len();
    let summary = if total_claim_discrepancies == 0 {
        format!(
            "0 claim discrepancies across {} matched claims ({} artifact differences)",
            matched_claim_ids.len(),
            artifact_differences.len()
        )
    } else {
        format!(
            "{} claim discrepancies ({} mismatched, {} only in {}, {} only in {}; {} matched; {} artifact differences)",
            total_claim_discrepancies,
            differences.len(),
            only_in_left.len(),
            left_id,
            only_in_right.len(),
            right_id,
            matched_claim_ids.len(),
            artifact_differences.len()
        )
    };

    ClaimDiffReport {
        left_helper_id: left_id.to_owned(),
        right_helper_id: right_id.to_owned(),
        matched_claim_ids,
        only_in_left,
        only_in_right,
        differences,
        artifact_differences,
        total_claim_discrepancies,
        summary,
    }
}

/// Lead-only orchestration tool schemas for `ToolProfile::InPlaceLeadV1`.
pub fn lead_tool_schemas() -> Vec<Value> {
    vec![
        json!({
            "type": "function",
            "function": {
                "name": "assign_helper",
                "description": "Dispatch a bounded helper on a configured seat to investigate, audit, or prototype in its own writable scratch directory while reading the project checkout read-only. Returns immediately with helper_id; use wait_events to sleep at zero tokens until helpers finish.",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "seat": {
                            "type": "string",
                            "description": "Configured helper seat name (as listed in the environment inventory)."
                        },
                        "brief": {
                            "type": "string",
                            "description": "Complete, self-contained task brief for the helper, including exact questions, bounds, and what to check."
                        },
                        "label": {
                            "type": "string",
                            "description": "Optional short identifier label (e.g. T01-audit-slot1)."
                        },
                        "wall_seconds": {
                            "type": "integer",
                            "minimum": 10,
                            "description": "Optional wall-clock budget in seconds for this helper (clamped to seat and remaining lead limits)."
                        },
                        "expected_claim_ids": {
                            "type": "array",
                            "items": { "type": "string" },
                            "description": "Optional list of claim IDs the helper's structured report MUST include; enforced by plain code before waking you."
                        }
                    },
                    "required": ["seat", "brief"],
                    "additionalProperties": false
                }
            }
        }),
        json!({
            "type": "function",
            "function": {
                "name": "wait_events",
                "description": "Block at zero inference tokens until one or all active helpers finish, fail, or timeout_seconds expires. Returns structured completion events with plain-code-verified claim summaries.",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "helper_ids": {
                            "type": "array",
                            "items": { "type": "string" },
                            "description": "Optional subset of active helper IDs to wait for; defaults to all currently running helpers."
                        },
                        "wait_all": {
                            "type": "boolean",
                            "description": "When true, wait until every targeted running helper finishes; when false (default), wake as soon as any targeted helper finishes."
                        },
                        "timeout_seconds": {
                            "type": "integer",
                            "minimum": 1,
                            "description": "Maximum seconds to sleep before returning (clamped to remaining turn wall budget)."
                        }
                    },
                    "required": [],
                    "additionalProperties": false
                }
            }
        }),
        json!({
            "type": "function",
            "function": {
                "name": "read_helper_report",
                "description": "Inspect a helper's verified claims, artifacts, diagnostics, raw report, or a specific captured tool evidence log in bounded slices.",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "helper_id": {
                            "type": "string",
                            "description": "Helper ID returned by assign_helper."
                        },
                        "section": {
                            "type": "string",
                            "enum": ["summary", "claims", "artifacts", "diagnostics", "raw_report", "evidence_log"],
                            "description": "Which section to inspect (default: claims)."
                        },
                        "evidence_ref": {
                            "type": "string",
                            "description": "Exact evidence_ref name when section is evidence_log."
                        },
                        "offset_bytes": {
                            "type": "integer",
                            "minimum": 0,
                            "description": "Optional byte offset for paging raw_report or evidence_log."
                        }
                    },
                    "required": ["helper_id"],
                    "additionalProperties": false
                }
            }
        }),
        json!({
            "type": "function",
            "function": {
                "name": "diff_helper_claims",
                "description": "Deterministically compare two helpers' plain-code-verified claims and artifact SHA-256 digests by ID/path. Built for blind replication and independent audits.",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "left_helper_id": {
                            "type": "string",
                            "description": "First helper ID."
                        },
                        "right_helper_id": {
                            "type": "string",
                            "description": "Second helper ID."
                        }
                    },
                    "required": ["left_helper_id", "right_helper_id"],
                    "additionalProperties": false
                }
            }
        }),
        json!({
            "type": "function",
            "function": {
                "name": "cancel_helper",
                "description": "Cancel a running helper, stop its process tree, and wait for confirmed cleanup.",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "helper_id": {
                            "type": "string",
                            "description": "Active helper ID to cancel."
                        },
                        "reason": {
                            "type": "string",
                            "description": "Short reason recorded in the helper receipt."
                        }
                    },
                    "required": ["helper_id", "reason"],
                    "additionalProperties": false
                }
            }
        }),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    fn valid_claim(
        id: &str,
        value: Value,
        unit: Option<&str>,
        denominator: Option<&str>,
    ) -> ModelHelperClaim {
        ModelHelperClaim {
            id: id.into(),
            statement: format!("verified claim {id}"),
            status: ClaimStatus::Verified,
            value,
            unit: unit.map(str::to_owned),
            denominator: denominator.map(str::to_owned),
            evidence_refs: vec!["tool-abc12345-1.json".into()],
        }
    }

    #[test]
    fn validates_claim_units_denominators_expected_ids_and_artifact_hashes() {
        let valid = ModelHelperReport {
            status: HelperStatus::Done,
            claims: vec![
                valid_claim("cols", json!(58), Some("columns"), None),
                valid_claim("hit_rate", json!(99.5), Some("percent"), Some("200 probes")),
            ],
            summary: "Verified columns and hit rate.".into(),
            artifacts: vec![ModelHelperArtifact {
                path: "out/canonical.json".into(),
                sha256: "a".repeat(64),
                description: "canonical metrics table".into(),
            }],
            not_checked: vec!["native replay".into()],
            questions: vec![],
            blockers: vec![],
        };
        assert!(
            validate_model_report_structure(&valid, &["cols".into(), "hit_rate".into()]).is_empty()
        );

        // Missing unit on number, missing denominator on percent, missing expected ID,
        // malformed 92-char sha256, and path traversal are all caught deterministically.
        let mut bad = valid.clone();
        bad.claims[0].unit = None;
        bad.claims[1].denominator = None;
        bad.artifacts[0].sha256 = "a".repeat(92);
        bad.artifacts.push(ModelHelperArtifact {
            path: "../escape.json".into(),
            sha256: "b".repeat(64),
            description: "escape".into(),
        });
        let errs = validate_model_report_structure(&bad, &["cols".into(), "missing_id".into()]);
        assert!(errs.iter().any(|e| e.contains("requires a non-empty unit")));
        assert!(
            errs.iter()
                .any(|e| e.contains("requires a non-empty denominator"))
        );
        assert!(
            errs.iter()
                .any(|e| e.contains("missing required claim id \"missing_id\""))
        );
        assert!(errs.iter().any(|e| e.contains("64 lowercase hex")));
        assert!(errs.iter().any(|e| e.contains("normalized relative path")));
    }

    #[test]
    fn diff_verified_reports_detects_value_unit_denominator_and_artifact_mismatches() {
        let make_claim =
            |id: &str, status: ClaimStatus, val: Value, unit: Option<&str>, denom: Option<&str>| {
                VerifiedClaim {
                    id: id.into(),
                    statement: format!("claim {id}"),
                    status,
                    value: val,
                    unit: unit.map(str::to_owned),
                    denominator: denom.map(str::to_owned),
                    evidence: vec![ResolvedClaimEvidence {
                        evidence_ref: "tool-1.json".into(),
                        tool: "exec".into(),
                        command: Some("true".into()),
                        exit_code: Some(0),
                        path: None,
                    }],
                }
            };
        let left = VerifiedHelperReport {
            schema_version: HELPER_PROTOCOL_VERSION,
            status: HelperStatus::Done,
            claims: vec![
                make_claim(
                    "same",
                    ClaimStatus::Verified,
                    json!(58),
                    Some("columns"),
                    None,
                ),
                make_claim(
                    "diff_val",
                    ClaimStatus::Verified,
                    json!(58),
                    Some("columns"),
                    Some("58 columns"),
                ),
                make_claim("left_only", ClaimStatus::Verified, json!(true), None, None),
            ],
            summary: "left".into(),
            artifacts: vec![VerifiedHelperArtifact {
                path: "canonical.json".into(),
                sha256: "1".repeat(64),
                size_bytes: 100,
                description: "left".into(),
            }],
            not_checked: vec![],
            questions: vec![],
            blockers: vec![],
        };
        let right = VerifiedHelperReport {
            schema_version: HELPER_PROTOCOL_VERSION,
            status: HelperStatus::Done,
            claims: vec![
                make_claim(
                    "same",
                    ClaimStatus::Verified,
                    json!(58),
                    Some("columns"),
                    None,
                ),
                make_claim(
                    "diff_val",
                    ClaimStatus::Verified,
                    json!(6554),
                    Some("cells"),
                    Some("6554 cells"),
                ),
                make_claim(
                    "right_only",
                    ClaimStatus::Unobserved,
                    Value::Null,
                    None,
                    None,
                ),
            ],
            summary: "right".into(),
            artifacts: vec![VerifiedHelperArtifact {
                path: "canonical.json".into(),
                sha256: "2".repeat(64),
                size_bytes: 120,
                description: "right".into(),
            }],
            not_checked: vec![],
            questions: vec![],
            blockers: vec![],
        };

        let diff = diff_verified_reports("h1", &left, "h2", &right);
        assert_eq!(diff.matched_claim_ids, vec!["same"]);
        assert_eq!(diff.only_in_left, vec!["left_only"]);
        assert_eq!(diff.only_in_right, vec!["right_only"]);
        assert_eq!(diff.differences.len(), 1);
        assert_eq!(diff.differences[0].id, "diff_val");
        assert_eq!(diff.differences[0].fields.len(), 3);
        assert_eq!(diff.artifact_differences.len(), 1);
        assert_eq!(diff.total_claim_discrepancies, 3);
    }
}
