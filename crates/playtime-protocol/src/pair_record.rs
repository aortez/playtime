//! `pair-record-v1` extraction from Playtime's exact observation streams.
//!
//! Pure data model and deterministic extractor: no filesystem, clock, or
//! network I/O lives here. Storage and harness adapters feed verified archive
//! or session records into [`PairExtractor`] to emit `pair-record-v1` bundles
//! compatible with `pair-review` tools (`review_packet.py`, `plain_review.py`,
//! `verify_review.py`, `health_report.py`).

use std::collections::{BTreeMap, BTreeSet};

use playtime_core::RequestPurpose;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use crate::observations::RecordedMemory;

pub const SCHEMA: &str = "pair-record-v1";
pub const HARNESS_NAME: &str = "playtime";
pub const PLAYTIME_SUMMARY_PREFIX: &str =
    "Derived memory from earlier exchanges; retain uncertainty and verify claims:\n";

const PROSE_MIN: usize = 200;
const LETTER_MIN: f64 = 0.6;
const FUSED_RUN_MIN: usize = 16;
const FUSED_MIN: f64 = 4.0;
const SPACE_MAX: f64 = 0.12;
const LIST_CAP: usize = 20;
const EXCERPT_CHARS: usize = 400;
const CMD_EXCERPT_CHARS: usize = 300;
const COMMIT_SUBJECT_CHARS: usize = 200;
const FUSED_EXCERPT_CHARS: usize = 160;
const KEPT_CAP: usize = 1000;
const KEPT_EXCERPT_CHARS: usize = 300;
const TOOL_INPUT_CAP: usize = 200_000;

const CONTEXT_BANDS: [(Option<u64>, &str); 5] = [
    (Some(100_000), "under 100K"),
    (Some(150_000), "100-150K"),
    (Some(200_000), "150-200K"),
    (None, "200K and over"),
    (None, "unknown"),
];

const CONTROLLER_USER_NOTICE_PREFIXES: &[&str] = &[
    "Historical failure observations retained by the controller",
    "Your last response did not call a tool, so the run continues.",
    "Your last response did not call a tool, so it did not save a memento.",
    "Turn token budget notice:",
    "The controller rejected your last tool batch.",
    "The server rejected your last response because a tool call could not be parsed",
    "Continue independently. Budget:",
    "This session is ending. Call end_session now",
    "Controller observations from session ",
];

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct Source {
    pub harness: String,
    pub harness_version: Option<String>,
    pub session: String,
    pub agent: Option<String>,
    pub provider: Option<String>,
    pub model: Option<String>,
    pub log: String,
    pub line: u64,
    pub log_sha256: String,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct Span {
    pub from: String,
    pub to: String,
    pub minutes: Option<f64>,
    pub requests: u64,
    pub turns_started: u64,
    pub turns_aborted: u64,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct SummarySnapshot {
    pub status: String,
    pub chars: Option<usize>,
    pub text: Option<String>,
}

impl SummarySnapshot {
    pub fn plain(text: String) -> Self {
        let chars = text.chars().count();
        Self {
            status: "plain".into(),
            chars: Some(chars),
            text: Some(text),
        }
    }

    pub fn missing() -> Self {
        Self {
            status: "missing".into(),
            chars: None,
            text: None,
        }
    }

    pub fn from_recorded_memory(memory: &RecordedMemory) -> Self {
        if memory.status == "loaded" {
            Self::plain(memory.content.clone())
        } else {
            Self::missing()
        }
    }
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct KeptMessage {
    pub sha: String,
    pub from: Option<String>,
    pub chars: usize,
    pub received: Option<String>,
    pub kept_since: u64,
    pub excerpt: String,
}

#[derive(Clone, Debug, Default, Deserialize, PartialEq, Serialize)]
pub struct Kept {
    pub items: usize,
    pub bytes: usize,
    #[serde(flatten)]
    pub counts: BTreeMap<String, usize>,
    pub messages: Vec<KeptMessage>,
}

#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
pub struct SummaryRequest {
    pub input_tokens: Option<u64>,
    pub output_tokens: Option<u64>,
}

#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
pub struct Context {
    pub before_tokens: Option<u64>,
    pub after_tokens: Option<u64>,
    pub window: Option<u64>,
    pub summary_request: SummaryRequest,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct InboundMessage {
    pub at: String,
    pub from: Option<String>,
    pub sha: String,
    pub chars: usize,
    pub excerpt: String,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct OutboundMessage {
    pub at: String,
    pub tool: String,
    pub to: Option<String>,
    pub chars: usize,
    pub excerpt: String,
}

#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
pub struct Replies {
    pub count: usize,
    pub chars: usize,
    pub last: String,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct FailedCommand {
    pub at: String,
    pub exit: Value,
    pub cmd: String,
}

#[derive(Clone, Debug, Default, Deserialize, PartialEq, Serialize)]
pub struct Commands {
    pub count: usize,
    pub failed_count: usize,
    pub failed: Vec<FailedCommand>,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct Commit {
    pub at: String,
    pub branch: String,
    pub sha: String,
    pub subject: String,
}

#[derive(Clone, Debug, Default, Deserialize, PartialEq, Serialize)]
pub struct Waits {
    pub count: usize,
    pub seconds: f64,
    pub wait_only_requests: usize,
}

#[derive(Clone, Debug, Default, Deserialize, PartialEq, Serialize)]
pub struct Facts {
    pub inbound_messages: Vec<InboundMessage>,
    pub inbound_count: usize,
    pub outbound_messages: Vec<OutboundMessage>,
    pub outbound_count: usize,
    pub replies: Replies,
    pub commands: Commands,
    pub files_changed: Vec<String>,
    pub files_changed_count: usize,
    pub commits: Vec<Commit>,
    pub waits: Waits,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct FusedExcerpt {
    pub at: String,
    pub channel: String,
    pub chars: usize,
    pub space_share: f64,
    pub fused_per_1000: f64,
    pub context_tokens: Option<u64>,
    pub excerpt: String,
}

#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
pub struct ContextBandCount {
    pub measured: usize,
    pub fused: usize,
}

#[derive(Clone, Debug, Default, Deserialize, PartialEq, Serialize)]
pub struct Health {
    pub prose_measured: BTreeMap<String, usize>,
    pub fused: Vec<FusedExcerpt>,
    pub fused_count: usize,
    pub by_context: BTreeMap<String, ContextBandCount>,
    pub wait_share: Option<f64>,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct PairRecord {
    pub schema: String,
    pub source: Source,
    pub kind: String,
    pub index: u64,
    pub at: String,
    pub span: Span,
    pub before: Option<SummarySnapshot>,
    pub after: SummarySnapshot,
    pub kept: Kept,
    pub context: Context,
    pub usage: BTreeMap<String, u64>,
    pub facts: Facts,
    pub health: Health,
    pub in_force: Option<Value>,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct MessageEntry {
    pub sha: String,
    pub from: Option<String>,
    pub received: Option<String>,
    pub chars: usize,
    pub text: String,
}

#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
pub struct StatsMeta {
    pub id: String,
    pub parent_thread_id: Option<String>,
    pub agent_nickname: Option<String>,
    pub originator: String,
    pub cli_version: Option<String>,
    pub model_provider: Option<String>,
    pub timestamp: Option<String>,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct Stats {
    pub log: String,
    pub log_sha256: String,
    pub meta: StatsMeta,
    pub models: BTreeMap<String, u64>,
    pub counts: BTreeMap<String, u64>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct PairBundle {
    pub default_stem: String,
    pub records: Vec<PairRecord>,
    pub messages: Vec<MessageEntry>,
    pub stats: Stats,
}

impl PairBundle {
    pub fn pairs_jsonl(&self) -> Result<String, serde_json::Error> {
        let mut out = String::new();
        for record in &self.records {
            out.push_str(&serde_json::to_string(record)?);
            out.push('\n');
        }
        Ok(out)
    }

    pub fn messages_jsonl(&self) -> Result<String, serde_json::Error> {
        let mut out = String::new();
        for message in &self.messages {
            out.push_str(&serde_json::to_string(message)?);
            out.push('\n');
        }
        Ok(out)
    }

    pub fn stats_json(&self) -> Result<String, serde_json::Error> {
        let mut out = serde_json::to_string_pretty(&self.stats)?;
        out.push('\n');
        Ok(out)
    }
}

/// First 16 lowercase hex characters of the UTF-8 SHA-256 digest.
pub fn sha16(text: &str) -> String {
    let digest = Sha256::digest(text.as_bytes());
    let mut out = String::with_capacity(16);
    for byte in &digest[..8] {
        use std::fmt::Write;
        let _ = write!(&mut out, "{byte:02x}");
    }
    out
}

pub fn excerpt(text: &str, max_chars: usize) -> String {
    let mut chars = text.chars();
    let prefix: String = chars.by_ref().take(max_chars).collect();
    if chars.next().is_some() {
        format!("{prefix}…")
    } else {
        prefix
    }
}

pub fn context_band(tokens: Option<u64>) -> &'static str {
    let Some(tokens) = tokens else {
        return "unknown";
    };
    for (limit, name) in &CONTEXT_BANDS[..4] {
        if limit.is_none_or(|cap| tokens < cap) {
            return name;
        }
    }
    "200K and over"
}

/// Returns `(whitespace_share, fused_runs_per_1000_chars)`, or `None` if the
/// text is too short or not prose. Matches `codex_pairs.py`'s thresholds.
pub fn prose_stats(text: &str) -> Option<(f64, f64)> {
    let unescaped = text.replace("\\n", "\n").replace("\\t", "\t");
    let total = unescaped.chars().count();
    if total < PROSE_MIN {
        return None;
    }
    let mut nonspace = 0usize;
    let mut alpha = 0usize;
    let mut fused_runs = 0usize;
    let mut lower_run = 0usize;
    for ch in unescaped.chars() {
        if !ch.is_whitespace() {
            nonspace += 1;
            if ch.is_alphabetic() {
                alpha += 1;
            }
        }
        if ch.is_ascii_lowercase() {
            lower_run += 1;
        } else {
            if lower_run >= FUSED_RUN_MIN {
                fused_runs += 1;
            }
            lower_run = 0;
        }
    }
    if lower_run >= FUSED_RUN_MIN {
        fused_runs += 1;
    }
    if nonspace == 0 || (alpha as f64 / nonspace as f64) < LETTER_MIN {
        return None;
    }
    let space_share = (total - nonspace) as f64 / total as f64;
    let fused_per_1000 = 1000.0 * fused_runs as f64 / total as f64;
    Some((space_share, fused_per_1000))
}

/// Returns milliseconds waited for a sleep or poll tool call, or `None`.
pub fn wait_ms(name: &str, args: &Value) -> Option<f64> {
    let obj = args.as_object()?;
    match name {
        "poll_process" => {
            let secs = obj
                .get("wait_seconds")
                .and_then(Value::as_f64)
                .filter(|v| v.is_finite() && *v >= 0.0)
                .unwrap_or(0.0);
            Some(secs * 1000.0)
        }
        "sleep" | "wait" | "wait_agent" | "wait_threads" => {
            for key in ["duration_ms", "timeout_ms", "yield_time_ms"] {
                if let Some(ms) = obj.get(key).and_then(Value::as_f64)
                    && ms.is_finite()
                    && ms >= 0.0
                {
                    return Some(ms);
                }
            }
            Some(0.0)
        }
        "exec" | "exec_command" => {
            let cmd = obj
                .get("command")
                .or_else(|| obj.get("cmd"))
                .and_then(Value::as_str)?;
            sleep_command_ms(cmd)
        }
        _ => None,
    }
}

fn sleep_command_ms(command: &str) -> Option<f64> {
    let trimmed = command.trim();
    let rest = trimmed.strip_prefix("sleep")?;
    if !rest.starts_with(char::is_whitespace) {
        return None;
    }
    let arg = rest.trim();
    if arg.is_empty()
        || !arg.bytes().all(|b| b.is_ascii_digit() || b == b'.')
        || arg.bytes().filter(|b| *b == b'.').count() > 1
        || !arg.bytes().any(|b| b.is_ascii_digit())
    {
        return None;
    }
    let secs: f64 = arg.parse().ok()?;
    (secs.is_finite() && secs >= 0.0).then_some(secs * 1000.0)
}

/// Long string literals or written prose content in tool call arguments.
pub fn tool_prose(name: &str, args: &Value) -> Vec<String> {
    if name == "write_file" {
        return args
            .get("content")
            .and_then(Value::as_str)
            .filter(|s| s.chars().count() <= TOOL_INPUT_CAP)
            .map(|s| vec![s.to_owned()])
            .unwrap_or_default();
    }
    if !matches!(name, "exec" | "exec_command" | "start_process") {
        return Vec::new();
    }
    let text = if let Some(obj) = args.as_object() {
        obj.get("command")
            .or_else(|| obj.get("cmd"))
            .or_else(|| obj.get("input"))
            .and_then(Value::as_str)
            .unwrap_or("")
    } else {
        args.as_str().unwrap_or("")
    };
    if text.chars().count() > TOOL_INPUT_CAP {
        return Vec::new();
    }
    let mut out = Vec::new();
    for delim in ["'''", "\"\"\""] {
        extract_triple_quoted(text, delim, &mut out);
    }
    for quote in [b'\'', b'"'] {
        extract_single_line_quoted(text, quote, &mut out);
    }
    out
}

fn extract_triple_quoted(text: &str, delim: &str, out: &mut Vec<String>) {
    let mut pos = 0;
    while let Some(rel) = text[pos..].find(delim) {
        let content_start = pos + rel + delim.len();
        let Some(end_rel) = text[content_start..].find(delim) else {
            break;
        };
        let slice = &text[content_start..content_start + end_rel];
        if slice.chars().count() >= PROSE_MIN {
            out.push(slice.to_owned());
        }
        pos = content_start + end_rel + delim.len();
    }
}

fn extract_single_line_quoted(text: &str, quote: u8, out: &mut Vec<String>) {
    let bytes = text.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == quote {
            let start = i + 1;
            let mut j = start;
            let mut closed = false;
            while j < bytes.len() {
                if bytes[j] == b'\\' && j + 1 < bytes.len() {
                    j += 2;
                    continue;
                }
                if bytes[j] == b'\n' {
                    break;
                }
                if bytes[j] == quote {
                    closed = true;
                    break;
                }
                j += 1;
            }
            if closed {
                let slice = &text[start..j];
                if slice.chars().count() >= PROSE_MIN {
                    out.push(slice.to_owned());
                }
                i = j + 1;
                continue;
            }
        }
        i += 1;
    }
}

/// Detect `git ... commit` commands and parse committed `(branch, sha, subject)`
/// tuples from command output (including quiet commits paired with `HEAD ->`).
pub fn extract_commits(
    command: &str,
    output: &str,
    exit_code: Option<i64>,
) -> Vec<(String, String, String)> {
    if !contains_git_commit(command) {
        return Vec::new();
    }
    let mut found = Vec::new();
    for line in output.lines() {
        if let Some(commit) = parse_commit_line(line) {
            found.push(commit);
        }
    }
    if found.is_empty() && exit_code == Some(0) {
        for line in output.lines() {
            if let Some(commit) = parse_head_line(line) {
                found.push(commit);
                break;
            }
        }
    }
    found
}

fn contains_git_commit(command: &str) -> bool {
    for segment in command.split([';', '&', '|', '\n']) {
        let mut saw_git = false;
        for token in segment.split(|c: char| !(c.is_ascii_alphanumeric() || c == '_')) {
            if token == "git" {
                saw_git = true;
            } else if saw_git && token == "commit" {
                return true;
            }
        }
    }
    false
}

fn is_lower_hex(s: &str) -> bool {
    (7..=40).contains(&s.len())
        && s.bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

fn parse_commit_line(line: &str) -> Option<(String, String, String)> {
    let rest = line.strip_prefix('[')?;
    let (inside, after) = rest.split_once("] ")?;
    if after.is_empty() {
        return None;
    }
    let mut parts = inside.split(' ');
    let branch = parts.next()?;
    if branch.is_empty() {
        return None;
    }
    let next = parts.next()?;
    let sha = if next == "(root-commit)" {
        parts.next()?
    } else {
        next
    };
    if parts.next().is_some() || !is_lower_hex(sha) {
        return None;
    }
    Some((branch.to_owned(), sha.to_owned(), after.to_owned()))
}

fn parse_head_line(line: &str) -> Option<(String, String, String)> {
    let (sha, rest) = line.split_once(" (HEAD -> ")?;
    if !is_lower_hex(sha) {
        return None;
    }
    let (decorations, subject) = rest.split_once(") ")?;
    if subject.is_empty() {
        return None;
    }
    let first = decorations
        .split([',', ' ', '\t'])
        .next()
        .unwrap_or("")
        .strip_prefix("refs/heads/")
        .unwrap_or_else(|| decorations.split([',', ' ', '\t']).next().unwrap_or(""));
    if first.is_empty() {
        return None;
    }
    Some((first.to_owned(), sha.to_owned(), subject.to_owned()))
}

/// Parses an RFC 3339 UTC timestamp (`YYYY-MM-DDTHH:MM:SS[.frac]Z`) into Unix
/// milliseconds. Supports optional `+HH:MM`/`-HH:MM` offsets.
pub fn parse_rfc3339_ms(text: &str) -> Option<i128> {
    let (date, time_zone) = text.split_once('T').or_else(|| text.split_once('t'))?;
    let mut d = date.split('-');
    let year: i64 = d.next()?.parse().ok()?;
    let month: u32 = d.next()?.parse().ok()?;
    let day: u32 = d.next()?.parse().ok()?;
    if d.next().is_some() || !(1..=12).contains(&month) || !(1..=31).contains(&day) {
        return None;
    }
    let (time_part, offset_secs): (&str, i64) = if let Some(t) = time_zone
        .strip_suffix('Z')
        .or_else(|| time_zone.strip_suffix('z'))
    {
        (t, 0)
    } else if let Some(pos) = time_zone.rfind(['+', '-']) {
        let sign = if &time_zone[pos..pos + 1] == "+" {
            1
        } else {
            -1
        };
        let (oh, om) = time_zone[pos + 1..].split_once(':')?;
        let hours: i64 = oh.parse().ok()?;
        let mins: i64 = om.parse().ok()?;
        (&time_zone[..pos], sign * (hours * 3600 + mins * 60))
    } else {
        return None;
    };
    let (hms, frac) = match time_part.split_once('.') {
        Some((hms, frac)) => (hms, Some(frac)),
        None => (time_part, None),
    };
    let mut t = hms.split(':');
    let hour: i64 = t.next()?.parse().ok()?;
    let minute: i64 = t.next()?.parse().ok()?;
    let second: i64 = t.next()?.parse().ok()?;
    if t.next().is_some() || hour > 23 || minute > 59 || second > 60 {
        return None;
    }
    let millis: i64 = match frac {
        None => 0,
        Some(f) if f.is_empty() || !f.bytes().all(|b| b.is_ascii_digit()) => return None,
        Some(f) => {
            let mut scaled = String::with_capacity(3);
            for b in f.bytes().take(3) {
                scaled.push(b as char);
            }
            while scaled.len() < 3 {
                scaled.push('0');
            }
            scaled.parse().ok()?
        }
    };
    let days = days_from_civil(year, month, day);
    let total_secs = days * 86_400 + hour * 3600 + minute * 60 + second - offset_secs;
    Some(i128::from(total_secs) * 1000 + i128::from(millis))
}

/// Formats Unix milliseconds as `YYYY-MM-DDTHH:MM:SS.mmmZ` (or without `.mmm`
/// when `millis == 0`).
pub fn format_utc_ms(unix_ms: i128) -> String {
    let secs = unix_ms.div_euclid(1000);
    let millis = unix_ms.rem_euclid(1000);
    let days = secs.div_euclid(86_400) as i64;
    let sod = secs.rem_euclid(86_400);
    let hour = sod / 3600;
    let minute = (sod % 3600) / 60;
    let second = sod % 60;
    let (year, month, day) = civil_from_days(days);
    if millis == 0 {
        format!("{year:04}-{month:02}-{day:02}T{hour:02}:{minute:02}:{second:02}Z")
    } else {
        format!("{year:04}-{month:02}-{day:02}T{hour:02}:{minute:02}:{second:02}.{millis:03}Z")
    }
}

fn days_from_civil(year: i64, month: u32, day: u32) -> i64 {
    let y = year - i64::from(month <= 2);
    let era = y.div_euclid(400);
    let yoe = y.rem_euclid(400);
    let m = i64::from(month);
    let d = i64::from(day);
    let doy = (153 * (m + if m > 2 { -3 } else { 9 }) + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

fn civil_from_days(days: i64) -> (i64, u32, u32) {
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = mp + if mp < 10 { 3 } else { -9 };
    (y + i64::from(m <= 2), m as u32, d as u32)
}

fn round_n(value: f64, decimals: i32) -> f64 {
    let factor = 10_f64.powi(decimals);
    (value * factor).round() / factor
}

fn minutes_between(start: &str, end: &str, start_ms: u64, end_ms: u64) -> Option<f64> {
    if let (Some(a), Some(b)) = (parse_rfc3339_ms(start), parse_rfc3339_ms(end))
        && b >= a
    {
        return Some(round_n((b - a) as f64 / 60_000.0, 2));
    }
    if end_ms >= start_ms {
        return Some(round_n((end_ms - start_ms) as f64 / 60_000.0, 2));
    }
    None
}

pub fn strip_playtime_summary_prefix(text: &str) -> &str {
    text.strip_prefix(PLAYTIME_SUMMARY_PREFIX).unwrap_or(text)
}

fn is_controller_user_notice(text: &str) -> bool {
    let trimmed = text.trim_start();
    CONTROLLER_USER_NOTICE_PREFIXES
        .iter()
        .any(|prefix| trimmed.starts_with(prefix))
}

#[derive(Clone, Debug)]
pub struct SourceConfig {
    pub default_stem: String,
    pub session: String,
    pub log: String,
    pub harness_version: Option<String>,
    pub agent: Option<String>,
    pub provider: Option<String>,
    pub model: Option<String>,
}

struct OpenTool {
    at: String,
    arguments: Value,
    handled: bool,
}

struct RequestMeta {
    purpose: RequestPurpose,
    input_bound: Option<u64>,
    prompt_tokens: Option<u64>,
    generated_tokens: Option<u64>,
}

struct SpanState {
    start_at: String,
    start_elapsed_ms: u64,
    requests: u64,
    turns_started: u64,
    turns_aborted: u64,
    usage: BTreeMap<String, u64>,
    inbound: Vec<InboundMessage>,
    inbound_count: usize,
    outbound: Vec<OutboundMessage>,
    outbound_count: usize,
    replies: Replies,
    commands: Commands,
    files: Vec<String>,
    files_seen: BTreeSet<String>,
    commits: Vec<Commit>,
    waits_count: usize,
    wait_ms: f64,
    wait_only_requests: usize,
    prose: BTreeMap<String, usize>,
    fused: Vec<FusedExcerpt>,
    by_context: BTreeMap<String, ContextBandCount>,
}

impl SpanState {
    fn new(start_at: String, start_elapsed_ms: u64) -> Self {
        Self {
            start_at,
            start_elapsed_ms,
            requests: 0,
            turns_started: 0,
            turns_aborted: 0,
            usage: BTreeMap::new(),
            inbound: Vec::new(),
            inbound_count: 0,
            outbound: Vec::new(),
            outbound_count: 0,
            replies: Replies::default(),
            commands: Commands::default(),
            files: Vec::new(),
            files_seen: BTreeSet::new(),
            commits: Vec::new(),
            waits_count: 0,
            wait_ms: 0.0,
            wait_only_requests: 0,
            prose: BTreeMap::new(),
            fused: Vec::new(),
            by_context: BTreeMap::new(),
        }
    }

    fn record_file(&mut self, path: &str) {
        if !path.is_empty() && self.files_seen.insert(path.to_owned()) {
            self.files.push(path.to_owned());
        }
    }

    fn measure(&mut self, at: &str, channel: &str, text: &str, context_tokens: Option<u64>) {
        let Some((space_share, fused_per_1000)) = prose_stats(text) else {
            return;
        };
        *self.prose.entry(channel.to_owned()).or_default() += 1;
        let is_fused = fused_per_1000 >= FUSED_MIN && space_share < SPACE_MAX;
        let band = context_band(context_tokens).to_owned();
        let entry = self.by_context.entry(band).or_default();
        entry.measured += 1;
        if is_fused {
            *self.prose.entry(format!("{channel}_fused")).or_default() += 1;
            entry.fused += 1;
            self.fused.push(FusedExcerpt {
                at: at.to_owned(),
                channel: channel.to_owned(),
                chars: text.chars().count(),
                space_share: round_n(space_share, 3),
                fused_per_1000: round_n(fused_per_1000, 1),
                context_tokens,
                excerpt: excerpt(text, FUSED_EXCERPT_CHARS),
            });
        }
    }
}

struct StoredMessage {
    from: Option<String>,
    received: Option<String>,
    text: String,
}

struct PendingPair {
    record: PairRecord,
    awaiting_request_id: Option<String>,
    fallback_after_tokens: Option<u64>,
    awaiting_restart_kept: bool,
}

/// Stateful `pair-record-v1` builder over ordered Playtime events.
pub struct PairExtractor {
    config: SourceConfig,
    start_timestamp: Option<String>,
    window: Option<u64>,
    models: BTreeMap<String, u64>,
    index: u64,
    compactions: u64,
    restarts: u64,
    summaries_plain: u64,
    summaries_missing: u64,
    span: Option<SpanState>,
    previous_summary: Option<SummarySnapshot>,
    pending: Option<PendingPair>,
    records: Vec<PairRecord>,
    received: BTreeMap<String, String>,
    first_kept: BTreeMap<String, u64>,
    messages_order: Vec<String>,
    messages: BTreeMap<String, StoredMessage>,
    requests: BTreeMap<String, RequestMeta>,
    call_requests: BTreeMap<u64, String>,
    active_request_id: Option<String>,
    response_usage_recorded: BTreeSet<String>,
    open_tools: BTreeMap<u64, OpenTool>,
    last_work_input_tokens: Option<u64>,
    planned_before_tokens: Option<u64>,
    planned_summary_input_bound: Option<u64>,
    planned_previous_summary: Option<String>,
    summary_request_usage: SummaryRequest,
    initial_prompt: Option<String>,
    current_session_incoming: Option<RecordedMemory>,
    current_session_evidence: Option<String>,
    memento_handoff_usage: SummaryRequest,
    in_force: Option<Value>,
}

impl PairExtractor {
    pub fn new(config: SourceConfig) -> Self {
        let mut models = BTreeMap::new();
        if let Some(model) = &config.model {
            models.insert(model.clone(), 1);
        }
        Self {
            config,
            start_timestamp: None,
            window: None,
            models,
            index: 0,
            compactions: 0,
            restarts: 0,
            summaries_plain: 0,
            summaries_missing: 0,
            span: None,
            previous_summary: None,
            pending: None,
            records: Vec::new(),
            received: BTreeMap::new(),
            first_kept: BTreeMap::new(),
            messages_order: Vec::new(),
            messages: BTreeMap::new(),
            requests: BTreeMap::new(),
            call_requests: BTreeMap::new(),
            active_request_id: None,
            response_usage_recorded: BTreeSet::new(),
            open_tools: BTreeMap::new(),
            last_work_input_tokens: None,
            planned_before_tokens: None,
            planned_summary_input_bound: None,
            planned_previous_summary: None,
            summary_request_usage: SummaryRequest::default(),
            initial_prompt: None,
            current_session_incoming: None,
            current_session_evidence: None,
            memento_handoff_usage: SummaryRequest::default(),
            in_force: None,
        }
    }

    pub fn set_in_force(&mut self, in_force: Value) {
        if !in_force.is_null() {
            self.in_force = Some(in_force);
        }
    }

    pub fn set_model(&mut self, model: impl Into<String>) {
        let model = model.into();
        if !model.is_empty() {
            self.config.model = Some(model.clone());
            self.models.entry(model).or_insert(1);
        }
    }

    pub fn set_provider(&mut self, provider: impl Into<String>) {
        let provider = provider.into();
        if !provider.is_empty() {
            self.config.provider = Some(provider);
        }
    }

    pub fn set_agent(&mut self, agent: impl Into<String>) {
        let agent = agent.into();
        if !agent.is_empty() {
            self.config.agent = Some(agent);
        }
    }

    pub fn set_window(&mut self, window: u64) {
        self.window = Some(window);
    }

    pub fn set_initial_prompt(&mut self, prompt: impl Into<String>) {
        let prompt = prompt.into();
        if !prompt.is_empty() {
            self.initial_prompt = Some(prompt);
        }
    }

    pub fn ensure_span(&mut self, at: &str, elapsed_ms: u64) {
        if self.start_timestamp.is_none() && !at.is_empty() {
            self.start_timestamp = Some(at.to_owned());
        }
        if self.span.is_none() {
            self.span = Some(SpanState::new(at.to_owned(), elapsed_ms));
        }
    }

    /// Record an inbound user or harness-delivered message in the active span.
    pub fn observe_inbound(&mut self, at: &str, elapsed_ms: u64, from: Option<String>, text: &str) {
        self.ensure_span(at, elapsed_ms);
        let sha = sha16(text);
        self.received
            .entry(sha.clone())
            .or_insert_with(|| at.to_owned());
        self.register_message(&sha, from.clone(), Some(at.to_owned()), text);
        let span = self.span.as_mut().unwrap();
        span.inbound_count += 1;
        if span.inbound.len() < LIST_CAP {
            span.inbound.push(InboundMessage {
                at: at.to_owned(),
                from,
                sha,
                chars: text.chars().count(),
                excerpt: excerpt(text, EXCERPT_CHARS),
            });
        }
    }

    /// Record an explicit new user turn (standalone chat/task sessions).
    pub fn observe_user_turn(&mut self, at: &str, elapsed_ms: u64, text: &str) {
        if self.initial_prompt.is_none() && !text.is_empty() {
            self.initial_prompt = Some(text.to_owned());
        }
        self.observe_inbound(at, elapsed_ms, None, text);
        if let Some(span) = self.span.as_mut() {
            span.turns_started += 1;
        }
    }

    /// Record a canonical `request_finished` event (fallback when no detailed
    /// `controller_observation` stream exists, as in minimal archive fixtures).
    pub fn observe_canonical_request_finished(
        &mut self,
        at: &str,
        elapsed_ms: u64,
        request_id: &str,
        usage: &playtime_core::GenerationUsage,
    ) {
        self.ensure_span(at, elapsed_ms);
        if !self.requests.contains_key(request_id) {
            self.span.as_mut().unwrap().requests += 1;
            self.requests.insert(
                request_id.to_owned(),
                RequestMeta {
                    purpose: RequestPurpose::Work,
                    input_bound: None,
                    prompt_tokens: None,
                    generated_tokens: None,
                },
            );
        }
        if self.response_usage_recorded.insert(request_id.to_owned()) {
            let span = self.span.as_mut().unwrap();
            match usage {
                playtime_core::GenerationUsage::Known { generated_tokens } => {
                    *span.usage.entry("output_tokens".into()).or_default() += *generated_tokens;
                }
                playtime_core::GenerationUsage::Unknown { reserved_tokens } => {
                    *span
                        .usage
                        .entry("unknown_reserved_tokens".into())
                        .or_default() += reserved_tokens.get();
                    *span.usage.entry("unknown_requests".into()).or_default() += 1;
                }
            }
        }
    }

    /// Record a canonical `command_finished` event if its `tool_result` was not
    /// already observed.
    pub fn observe_canonical_command_finished(
        &mut self,
        at: &str,
        elapsed_ms: u64,
        tool_request_sequence: Option<u64>,
        outcome: &playtime_core::CommandOutcome,
    ) {
        self.ensure_span(at, elapsed_ms);
        if let Some(seq) = tool_request_sequence
            && self.open_tools.get(&seq).is_some_and(|tool| tool.handled)
        {
            return;
        }
        let span = self.span.as_mut().unwrap();
        let (cmd, count_new) = if let Some(seq) = tool_request_sequence
            && let Some(tool) = self.open_tools.get_mut(&seq)
        {
            tool.handled = true;
            let c = tool
                .arguments
                .get("command")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned();
            (c, false)
        } else {
            (String::new(), true)
        };
        if count_new {
            span.commands.count += 1;
        }
        let failed_exit = match outcome {
            playtime_core::CommandOutcome::Exited { exit_code } if *exit_code != 0 => {
                Some(json!(exit_code))
            }
            playtime_core::CommandOutcome::TimedOut { .. } => Some(json!("timeout")),
            playtime_core::CommandOutcome::Unknown { .. } => Some(json!("error")),
            _ => None,
        };
        if let Some(exit) = failed_exit {
            span.commands.failed_count += 1;
            if span.commands.failed.len() < LIST_CAP {
                span.commands.failed.push(FailedCommand {
                    at: at.to_owned(),
                    exit,
                    cmd: excerpt(&cmd, CMD_EXCERPT_CHARS),
                });
            }
        }
    }

    /// Ingest one controller observation (works uniformly for daemon v1
    /// observations, daemon `execution_v2` observations, and standalone
    /// `playtime-harness` `events-*.jsonl` records).
    #[allow(clippy::too_many_arguments)]
    pub fn observe_record(
        &mut self,
        line: u64,
        at: &str,
        elapsed_ms: u64,
        session_id: Option<&str>,
        kind: &str,
        data: &Value,
        request_purpose: Option<RequestPurpose>,
        request_id: Option<&str>,
        tool_request_sequence: Option<u64>,
    ) {
        self.ensure_span(at, elapsed_ms);
        match kind {
            "controller_started" => {
                // In multi-turn chat sessions, per-turn call counters restart at 1.
                self.call_requests.clear();
                self.active_request_id = None;
                if let Some(ctx) = data["parameters"]["limits"]["context_tokens"].as_u64() {
                    self.window = Some(ctx);
                }
            }
            "compaction_configured" => {
                if let Some(harness) = data["harness"].as_str()
                    && self.config.agent.is_none()
                {
                    self.config.agent = Some(harness.to_owned());
                }
            }
            "memory_received" => {
                let status = data["memory"]["status"]
                    .as_str()
                    .unwrap_or("missing")
                    .to_owned();
                let content = data["memory"]["content"].as_str().unwrap_or("").to_owned();
                self.current_session_incoming = Some(RecordedMemory { status, content });
                self.current_session_evidence = data["evidence"]["content"]
                    .as_str()
                    .map(str::to_owned)
                    .or_else(|| data["evidence"].as_str().map(str::to_owned));
                if let Some(evidence) = self.current_session_evidence.clone()
                    && !evidence.is_empty()
                {
                    self.observe_inbound(at, elapsed_ms, Some("controller".into()), &evidence);
                }
            }
            "model_request" => self.handle_model_request(at, elapsed_ms, data, request_purpose),
            "model_response" => {
                self.handle_model_response(at, data, request_purpose, request_id);
            }
            "request_settled" => {
                self.handle_request_settled(data, request_id);
            }
            "model_error" | "request_not_dispatched" | "compaction_rejected" => {
                if let Some(span) = self.span.as_mut() {
                    span.turns_aborted += 1;
                }
            }
            "tool_request" => {
                let seq = tool_request_sequence.or_else(|| data["sequence"].as_u64());
                self.handle_tool_request(at, data, seq, request_id);
            }
            "tool_result" => {
                let seq = tool_request_sequence.or_else(|| data["request_sequence"].as_u64());
                self.handle_tool_result(at, data, seq);
            }
            "compaction_planned" => {
                self.planned_before_tokens = data["input_bound"].as_u64();
                self.planned_summary_input_bound = data["summary_input_bound"].as_u64();
                self.planned_previous_summary = data["previous_summary"]["content"]
                    .as_str()
                    .map(|s| strip_playtime_summary_prefix(s).to_owned());
            }
            "compaction_applied" => {
                self.handle_compaction_applied(line, at, elapsed_ms, data);
            }
            "long_work_context" | "ledger_updated" => {
                if let Some(in_force) = data.get("in_force").filter(|v| !v.is_null()) {
                    self.in_force = Some(in_force.clone());
                }
            }
            "summary_checked" => {
                if let Some(report) = data.get("report").filter(|v| !v.is_null())
                    && let Some(pending) = self.pending.as_mut()
                {
                    match &mut pending.record.in_force {
                        Some(Value::Object(map)) => {
                            map.insert("summary_check".into(), report.clone());
                        }
                        None => {
                            pending.record.in_force = Some(json!({ "summary_check": report }));
                        }
                        _ => {}
                    }
                }
            }
            "controller_checkpoint" => {
                let sid = session_id.unwrap_or("session");
                let status = data["memory"]["status"]
                    .as_str()
                    .unwrap_or("missing")
                    .to_owned();
                let content = data["memory"]["content"].as_str().unwrap_or("").to_owned();
                let interrupted = data["interrupted"].as_bool().unwrap_or(false);
                self.observe_memento_checkpoint(
                    line,
                    at,
                    elapsed_ms,
                    sid,
                    None,
                    &RecordedMemory { status, content },
                    None,
                    interrupted,
                );
            }
            _ => {}
        }
    }

    fn handle_model_request(
        &mut self,
        at: &str,
        elapsed_ms: u64,
        data: &Value,
        explicit_purpose: Option<RequestPurpose>,
    ) {
        let purpose = explicit_purpose.unwrap_or_else(|| match data["purpose"].as_str() {
            Some("compaction") => RequestPurpose::Compaction,
            Some("handoff") => RequestPurpose::Handoff,
            _ if data["handoff"].as_bool() == Some(true) => RequestPurpose::Handoff,
            _ => RequestPurpose::Work,
        });
        let req_id = data["request_id"].as_str().unwrap_or("").to_owned();
        let input_bound = data["context_input_bound"].as_u64();

        // Capture initial task prompt from the first work request if not set from
        // scenario metadata or chat turn input.
        if self.initial_prompt.is_none()
            && purpose == RequestPurpose::Work
            && let Some(messages) = data["messages"].as_array()
            && let Some(first_user) = messages
                .iter()
                .find(|m| m["role"].as_str() == Some("user"))
                .and_then(|m| m["content"].as_str())
                .filter(|s| !s.is_empty() && !is_controller_user_notice(s))
        {
            self.initial_prompt = Some(first_user.to_owned());
            self.observe_inbound(at, elapsed_ms, None, first_user);
        }

        // If a previous pair record is waiting for the first post-compaction /
        // post-restart work request, bind this request to it.
        let mut restart_kept_index = None;
        if purpose == RequestPurpose::Work
            && let Some(pending) = self.pending.as_mut()
            && pending.awaiting_request_id.is_none()
        {
            pending.awaiting_request_id = Some(req_id.clone());
            pending.fallback_after_tokens = input_bound;
            if pending.awaiting_restart_kept {
                restart_kept_index = Some(pending.record.index);
                pending.awaiting_restart_kept = false;
            }
        }
        if let Some(pair_index) = restart_kept_index
            && let Some(messages) = data["messages"].as_array()
        {
            let kept = self.build_kept(messages, pair_index, true);
            if let Some(pending) = self.pending.as_mut() {
                pending.record.kept = kept;
            }
        }

        if let Some(span) = self.span.as_mut() {
            span.requests += 1;
            if purpose == RequestPurpose::Work {
                span.turns_started += 1;
            }
        }
        if !req_id.is_empty() {
            if let Some(call) = data["call"].as_u64() {
                self.call_requests.insert(call, req_id.clone());
            }
            self.active_request_id = Some(req_id.clone());
            self.requests.insert(
                req_id,
                RequestMeta {
                    purpose,
                    input_bound,
                    prompt_tokens: None,
                    generated_tokens: None,
                },
            );
        }
        match purpose {
            RequestPurpose::Compaction => {
                self.summary_request_usage.input_tokens = input_bound;
            }
            RequestPurpose::Handoff => {
                self.memento_handoff_usage.input_tokens = input_bound;
            }
            RequestPurpose::Work => {}
        }
    }

    fn handle_model_response(
        &mut self,
        at: &str,
        data: &Value,
        explicit_purpose: Option<RequestPurpose>,
        explicit_request_id: Option<&str>,
    ) {
        let response = &data["response"];
        let prompt_tokens = response["prompt_tokens"].as_u64();
        let generated_tokens = response["generated_tokens"].as_u64();
        let req_id = explicit_request_id
            .or_else(|| data["request_id"].as_str())
            .map(str::to_owned)
            .or_else(|| {
                data["call"]
                    .as_u64()
                    .and_then(|call| self.call_requests.get(&call).cloned())
            })
            .or_else(|| self.active_request_id.clone());
        let (purpose, input_bound) = req_id
            .as_deref()
            .and_then(|id| self.requests.get_mut(id))
            .map(|meta| {
                meta.prompt_tokens = prompt_tokens;
                meta.generated_tokens = generated_tokens;
                (meta.purpose, meta.input_bound)
            })
            .unwrap_or((explicit_purpose.unwrap_or(RequestPurpose::Work), None));

        let observed_context = prompt_tokens.or(input_bound);

        // Complete pending pair's `context.after_tokens` if this response is for
        // the first work request after compaction/restart.
        if let Some(pending) = self.pending.as_mut()
            && pending.awaiting_request_id.as_deref() == req_id.as_deref()
            && req_id.is_some()
        {
            pending.record.context.after_tokens = prompt_tokens.or(pending.fallback_after_tokens);
            self.flush_pending();
        }

        if let Some(span) = self.span.as_mut() {
            if let Some(pt) = prompt_tokens {
                *span.usage.entry("input_tokens".into()).or_default() += pt;
            }
            if let Some(gt) = generated_tokens {
                *span.usage.entry("output_tokens".into()).or_default() += gt;
                if let Some(id) = &req_id {
                    self.response_usage_recorded.insert(id.clone());
                }
            }
        }

        match purpose {
            RequestPurpose::Compaction => {
                self.summary_request_usage = SummaryRequest {
                    input_tokens: prompt_tokens.or(self.summary_request_usage.input_tokens),
                    output_tokens: generated_tokens,
                };
            }
            RequestPurpose::Handoff => {
                self.memento_handoff_usage = SummaryRequest {
                    input_tokens: prompt_tokens.or(self.memento_handoff_usage.input_tokens),
                    output_tokens: generated_tokens,
                };
                if let Some(ctx) = observed_context {
                    self.last_work_input_tokens = Some(ctx);
                }
            }
            RequestPurpose::Work => {
                if let Some(ctx) = observed_context {
                    self.last_work_input_tokens = Some(ctx);
                }
                let msg = &response["message"];
                let content = msg["content"].as_str().unwrap_or("");
                let has_reply = !content.trim().is_empty();
                if has_reply {
                    let span = self.span.as_mut().unwrap();
                    span.replies.count += 1;
                    span.replies.chars += content.chars().count();
                    span.replies.last = content.to_owned();
                    span.measure(at, "reply", content, observed_context);
                }
                if let Some(calls) = msg["tool_calls"].as_array()
                    && !calls.is_empty()
                    && !has_reply
                {
                    let all_wait = calls.iter().all(|call| {
                        let name = call["function"]["name"].as_str().unwrap_or("");
                        wait_ms(name, &call["function"]["arguments"]).is_some()
                    });
                    if all_wait {
                        self.span.as_mut().unwrap().wait_only_requests += 1;
                    }
                }
            }
        }
    }

    fn handle_request_settled(&mut self, data: &Value, explicit_request_id: Option<&str>) {
        let resolved_id = explicit_request_id
            .or_else(|| data["request_id"].as_str())
            .map(str::to_owned)
            .or_else(|| {
                data["call"]
                    .as_u64()
                    .and_then(|call| self.call_requests.get(&call).cloned())
            })
            .or_else(|| self.active_request_id.clone());
        let req_id = resolved_id.as_deref();
        if let Some(id) = req_id
            && self.response_usage_recorded.contains(id)
        {
            return;
        }
        let usage = &data["usage"];
        let Some(span) = self.span.as_mut() else {
            return;
        };
        match usage["status"].as_str() {
            Some("known") => {
                if let Some(gt) = usage["generated_tokens"].as_u64() {
                    *span.usage.entry("output_tokens".into()).or_default() += gt;
                    if let Some(id) = req_id {
                        self.response_usage_recorded.insert(id.to_owned());
                    }
                }
            }
            Some("unknown") => {
                if let Some(reserved) = usage["reserved_tokens"].as_u64() {
                    *span
                        .usage
                        .entry("unknown_reserved_tokens".into())
                        .or_default() += reserved;
                }
                *span.usage.entry("unknown_requests".into()).or_default() += 1;
                if let Some(id) = req_id {
                    self.response_usage_recorded.insert(id.to_owned());
                }
            }
            _ => {}
        }
    }

    fn handle_tool_request(
        &mut self,
        at: &str,
        data: &Value,
        sequence: Option<u64>,
        request_id: Option<&str>,
    ) {
        let name = data["name"].as_str().unwrap_or("unknown");
        let args = &data["arguments"];
        let context_tokens = request_id
            .or(self.active_request_id.as_deref())
            .and_then(|id| self.requests.get(id))
            .and_then(|meta| meta.prompt_tokens.or(meta.input_bound))
            .or(self.last_work_input_tokens);

        let span = self.span.as_mut().unwrap();
        if let Some(ms) = wait_ms(name, args) {
            span.waits_count += 1;
            span.wait_ms += ms;
        }
        if matches!(name, "exec" | "exec_command" | "start_process") {
            span.commands.count += 1;
        }
        for prose in tool_prose(name, args) {
            span.measure(at, "tool-input", &prose, context_tokens);
        }
        if let Some(seq) = sequence {
            self.open_tools.insert(
                seq,
                OpenTool {
                    at: at.to_owned(),
                    arguments: args.clone(),
                    handled: false,
                },
            );
        }
    }

    fn handle_tool_result(&mut self, at: &str, data: &Value, sequence: Option<u64>) {
        let name = data["name"].as_str().unwrap_or("unknown");
        let result = &data["result"];
        let unabridged = data.get("unabridged_result").filter(|v| !v.is_null());
        let args = sequence
            .and_then(|seq| self.open_tools.get_mut(&seq))
            .map(|tool| {
                tool.handled = true;
                (tool.at.clone(), tool.arguments.clone())
            });
        let call_at = args.as_ref().map_or(at, |(t, _)| t.as_str());
        let arguments = args.as_ref().map(|(_, a)| a);

        let span = self.span.as_mut().unwrap();
        if matches!(name, "exec" | "exec_command" | "start_process") {
            let command = arguments
                .and_then(|a| a.get("command").or_else(|| a.get("cmd")))
                .and_then(Value::as_str)
                .unwrap_or("");
            let exit_code = result.get("exit_code").and_then(Value::as_i64);
            let timed_out = result.get("timed_out").and_then(Value::as_bool) == Some(true);
            let has_error = result
                .get("error")
                .is_some_and(|e| !e.is_null() && *e != false);
            let failed_exit = if let Some(code) = exit_code.filter(|c| *c != 0) {
                Some(json!(code))
            } else if timed_out {
                Some(json!("timeout"))
            } else if has_error {
                Some(json!("error"))
            } else {
                None
            };
            if let Some(exit) = failed_exit {
                span.commands.failed_count += 1;
                if span.commands.failed.len() < LIST_CAP {
                    span.commands.failed.push(FailedCommand {
                        at: call_at.to_owned(),
                        exit,
                        cmd: excerpt(command, CMD_EXCERPT_CHARS),
                    });
                }
            }
            let effective = unabridged.unwrap_or(result);
            let stdout = effective["stdout"].as_str().unwrap_or("");
            let stderr = effective["stderr"].as_str().unwrap_or("");
            let combined = if stderr.is_empty() {
                stdout.to_owned()
            } else if stdout.is_empty() {
                stderr.to_owned()
            } else {
                format!("{stdout}\n{stderr}")
            };
            for (branch, sha, subject) in extract_commits(command, &combined, exit_code) {
                if span.commits.len() < LIST_CAP {
                    span.commits.push(Commit {
                        at: call_at.to_owned(),
                        branch,
                        sha,
                        subject: excerpt(&subject, COMMIT_SUBJECT_CHARS),
                    });
                }
            }
        } else if name == "write_file" {
            let failed = result
                .get("error")
                .is_some_and(|e| !e.is_null() && *e != false);
            if !failed
                && let Some(path) = arguments
                    .and_then(|a| a.get("path"))
                    .and_then(Value::as_str)
            {
                span.record_file(path);
            }
        }
    }

    fn handle_compaction_applied(&mut self, line: u64, at: &str, elapsed_ms: u64, data: &Value) {
        self.flush_pending();
        self.index += 1;
        self.compactions += 1;

        let summary_text = data["summary"].as_str().unwrap_or("");
        let after = if summary_text.is_empty() {
            self.summaries_missing += 1;
            SummarySnapshot::missing()
        } else {
            self.summaries_plain += 1;
            SummarySnapshot::plain(summary_text.to_owned())
        };
        let before = self.previous_summary.clone().or_else(|| {
            self.planned_previous_summary
                .as_ref()
                .map(|s| SummarySnapshot::plain(s.clone()))
        });

        let messages = data["messages"]
            .as_array()
            .map(Vec::as_slice)
            .unwrap_or(&[]);
        let kept = self.build_kept(messages, self.index, false);

        let before_tokens = self.last_work_input_tokens.or(self.planned_before_tokens);
        let fallback_after = data["input_bound"].as_u64();
        let summary_request = SummaryRequest {
            input_tokens: self
                .summary_request_usage
                .input_tokens
                .or(self.planned_summary_input_bound),
            output_tokens: self.summary_request_usage.output_tokens,
        };

        if let Some(in_force) = data.get("in_force").filter(|v| !v.is_null()) {
            self.in_force = Some(in_force.clone());
        }

        let span = self
            .span
            .take()
            .unwrap_or_else(|| SpanState::new(at.to_owned(), elapsed_ms));
        let record = self.finish_pair_record(
            line,
            "compaction",
            at,
            elapsed_ms,
            span,
            before,
            after.clone(),
            kept,
            Context {
                before_tokens,
                after_tokens: None,
                window: self.window,
                summary_request,
            },
        );
        self.pending = Some(PendingPair {
            record,
            awaiting_request_id: None,
            fallback_after_tokens: fallback_after,
            awaiting_restart_kept: false,
        });
        self.previous_summary = Some(after);
        self.span = Some(SpanState::new(at.to_owned(), elapsed_ms));
        self.last_work_input_tokens = None;
        self.planned_before_tokens = None;
        self.planned_summary_input_bound = None;
        self.planned_previous_summary = None;
        self.summary_request_usage = SummaryRequest::default();
    }

    /// Record a memento session checkpoint handoff (`kind: "restart"`).
    ///
    /// When `changed_files` is `Some`, those verified `CheckpointIndex.changes`
    /// paths are recorded as the session's workspace file changes.
    #[allow(clippy::too_many_arguments)]
    pub fn observe_memento_checkpoint(
        &mut self,
        line: u64,
        at: &str,
        elapsed_ms: u64,
        _session_id: &str,
        incoming_memory: Option<&RecordedMemory>,
        outgoing_memory: &RecordedMemory,
        changed_files: Option<&[String]>,
        interrupted: bool,
    ) {
        self.flush_pending();
        self.index += 1;
        self.restarts += 1;

        let before = if let Some(prev) = self.previous_summary.clone() {
            Some(prev)
        } else if let Some(incoming) = incoming_memory.or(self.current_session_incoming.as_ref()) {
            if incoming.status == "loaded" {
                Some(SummarySnapshot::plain(incoming.content.clone()))
            } else {
                None
            }
        } else {
            None
        };

        let after = SummarySnapshot::from_recorded_memory(outgoing_memory);
        if after.status == "plain" {
            self.summaries_plain += 1;
        } else {
            self.summaries_missing += 1;
        }

        let mut span = self
            .span
            .take()
            .unwrap_or_else(|| SpanState::new(at.to_owned(), elapsed_ms));
        if interrupted {
            span.turns_aborted += 1;
        }
        if let Some(files) = changed_files {
            // Verified CheckpointIndex.changes is the complete workspace diff
            // for this session, superseding per-tool write_file paths (which
            // use container-absolute `/work/...` names).
            span.files.clear();
            span.files_seen.clear();
            for path in files {
                span.record_file(path);
            }
        }

        // Build default `kept` for the fresh restart (updated if a next session's
        // first `model_request` arrives with the exact rendered prompt messages).
        let mut synthetic_messages = Vec::new();
        if let Some(prompt) = &self.initial_prompt {
            synthetic_messages.push(json!({"role": "user", "content": prompt}));
        }
        let kept = self.build_kept(&synthetic_messages, self.index, true);

        let before_tokens = self.last_work_input_tokens;
        let summary_request = std::mem::take(&mut self.memento_handoff_usage);

        let record = self.finish_pair_record(
            line,
            "restart",
            at,
            elapsed_ms,
            span,
            before,
            after.clone(),
            kept,
            Context {
                before_tokens,
                after_tokens: None,
                window: self.window,
                summary_request,
            },
        );
        self.pending = Some(PendingPair {
            record,
            awaiting_request_id: None,
            fallback_after_tokens: None,
            awaiting_restart_kept: true,
        });
        self.previous_summary = Some(after);
        self.span = Some(SpanState::new(at.to_owned(), elapsed_ms));
        self.last_work_input_tokens = None;
        self.current_session_incoming = None;
        self.current_session_evidence = None;
    }

    /// Update the most recently emitted checkpoint's `files_changed` when
    /// `checkpoint_published` (and its `CheckpointIndex`) is read separately
    /// from `controller_checkpoint`.
    pub fn attach_checkpoint_files(&mut self, files: &[String]) {
        if let Some(pending) = self.pending.as_mut() {
            let mut seen = BTreeSet::new();
            let mut all = Vec::new();
            for path in files {
                if !path.is_empty() && seen.insert(path.clone()) {
                    all.push(path.clone());
                }
            }
            pending.record.facts.files_changed_count = all.len();
            all.truncate(LIST_CAP * 2);
            pending.record.facts.files_changed = all;
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn finish_pair_record(
        &self,
        line: u64,
        kind: &str,
        at: &str,
        elapsed_ms: u64,
        mut span: SpanState,
        before: Option<SummarySnapshot>,
        after: SummarySnapshot,
        kept: Kept,
        context: Context,
    ) -> PairRecord {
        let minutes = minutes_between(&span.start_at, at, span.start_elapsed_ms, elapsed_ms);
        let files_changed_count = span.files.len();
        span.files.truncate(LIST_CAP * 2);

        let fused_count = span.fused.len();
        span.fused.sort_by(|a, b| {
            b.fused_per_1000
                .total_cmp(&a.fused_per_1000)
                .then_with(|| a.at.cmp(&b.at))
        });
        span.fused.truncate(5);

        let wait_share = if span.requests > 0 {
            Some(round_n(
                span.wait_only_requests as f64 / span.requests as f64,
                3,
            ))
        } else {
            None
        };

        let mut replies = span.replies;
        replies.last = excerpt(&replies.last, EXCERPT_CHARS);

        PairRecord {
            schema: SCHEMA.into(),
            source: Source {
                harness: HARNESS_NAME.into(),
                harness_version: self.config.harness_version.clone(),
                session: self.config.session.clone(),
                agent: self.config.agent.clone(),
                provider: self.config.provider.clone(),
                model: self.config.model.clone(),
                log: self.config.log.clone(),
                line,
                log_sha256: String::new(),
            },
            kind: kind.into(),
            index: self.index,
            at: at.to_owned(),
            span: Span {
                from: span.start_at,
                to: at.to_owned(),
                minutes,
                requests: span.requests,
                turns_started: span.turns_started,
                turns_aborted: span.turns_aborted,
            },
            before,
            after,
            kept,
            context,
            usage: span.usage,
            facts: Facts {
                inbound_messages: span.inbound,
                inbound_count: span.inbound_count,
                outbound_messages: span.outbound,
                outbound_count: span.outbound_count,
                replies,
                commands: span.commands,
                files_changed: span.files,
                files_changed_count,
                commits: span.commits,
                waits: Waits {
                    count: span.waits_count,
                    seconds: round_n(span.wait_ms / 1000.0, 1),
                    wait_only_requests: span.wait_only_requests,
                },
            },
            health: Health {
                prose_measured: span.prose,
                fused: span.fused,
                fused_count,
                by_context: span.by_context,
                wait_share,
            },
            in_force: self.in_force.clone(),
        }
    }

    fn build_kept(&mut self, messages: &[Value], pair_index: u64, is_restart: bool) -> Kept {
        let mut counts = BTreeMap::<String, usize>::new();
        let mut bytes = 0usize;
        let mut kept_messages = Vec::new();
        for item in messages {
            bytes += serde_json::to_string(item).map_or(0, |s| s.len());
            let role = item["role"].as_str().unwrap_or("unknown");
            let content = item["content"].as_str().unwrap_or("");
            match role {
                "system" => {
                    *counts.entry("injected_messages".into()).or_default() += 1;
                }
                "user" => {
                    if is_controller_user_notice(content) {
                        *counts.entry("injected_messages".into()).or_default() += 1;
                    } else if is_restart && let Some(prompt) = self.initial_prompt.clone() {
                        // Memento session user message embeds the task prompt,
                        // budget, inventory, and incoming memento; record the
                        // clean task prompt as the kept user message.
                        *counts.entry("user_messages".into()).or_default() += 1;
                        let sha = sha16(&prompt);
                        self.register_message(
                            &sha,
                            None,
                            self.received.get(&sha).cloned(),
                            &prompt,
                        );
                        let kept_since = *self.first_kept.entry(sha.clone()).or_insert(pair_index);
                        if kept_messages.len() < KEPT_CAP {
                            kept_messages.push(KeptMessage {
                                sha: sha.clone(),
                                from: None,
                                chars: prompt.chars().count(),
                                received: self.received.get(&sha).cloned(),
                                kept_since,
                                excerpt: excerpt(&prompt, KEPT_EXCERPT_CHARS),
                            });
                        }
                    } else {
                        *counts.entry("user_messages".into()).or_default() += 1;
                        let sha = sha16(content);
                        self.register_message(
                            &sha,
                            None,
                            self.received.get(&sha).cloned(),
                            content,
                        );
                        let kept_since = *self.first_kept.entry(sha.clone()).or_insert(pair_index);
                        if kept_messages.len() < KEPT_CAP {
                            kept_messages.push(KeptMessage {
                                sha: sha.clone(),
                                from: None,
                                chars: content.chars().count(),
                                received: self.received.get(&sha).cloned(),
                                kept_since,
                                excerpt: excerpt(content, KEPT_EXCERPT_CHARS),
                            });
                        }
                    }
                }
                "assistant" => {
                    if content.starts_with(PLAYTIME_SUMMARY_PREFIX) {
                        *counts.entry("summary_messages".into()).or_default() += 1;
                    } else {
                        *counts.entry("assistant_messages".into()).or_default() += 1;
                    }
                    if let Some(calls) = item["tool_calls"].as_array()
                        && !calls.is_empty()
                    {
                        *counts.entry("tool_calls".into()).or_default() += calls.len();
                    }
                }
                "tool" => {
                    *counts.entry("tool_outputs".into()).or_default() += 1;
                }
                other => {
                    *counts.entry(format!("{other}_messages")).or_default() += 1;
                }
            }
        }
        Kept {
            items: messages.len(),
            bytes,
            counts,
            messages: kept_messages,
        }
    }

    fn register_message(
        &mut self,
        sha: &str,
        from: Option<String>,
        received: Option<String>,
        text: &str,
    ) {
        if let Some(existing) = self.messages.get_mut(sha) {
            if existing.received.is_none() && received.is_some() {
                existing.received = received;
            }
            return;
        }
        self.messages_order.push(sha.to_owned());
        self.messages.insert(
            sha.to_owned(),
            StoredMessage {
                from,
                received,
                text: text.to_owned(),
            },
        );
    }

    fn flush_pending(&mut self) {
        if let Some(mut pending) = self.pending.take() {
            if pending.record.context.after_tokens.is_none() {
                pending.record.context.after_tokens = pending.fallback_after_tokens;
            }
            self.records.push(pending.record);
        }
    }

    pub fn finish(
        mut self,
        log_sha256: String,
        total_lines: u64,
        parsed_lines: u64,
        unparsed_lines: u64,
    ) -> PairBundle {
        self.flush_pending();
        for record in &mut self.records {
            record.source.log_sha256 = log_sha256.clone();
            if record.source.agent.is_none() {
                record.source.agent = self.config.agent.clone();
            }
            if record.source.provider.is_none() {
                record.source.provider = self.config.provider.clone();
            }
            if record.source.model.is_none() {
                record.source.model = self.config.model.clone();
            }
        }
        let messages = self
            .messages_order
            .into_iter()
            .filter_map(|sha| {
                let entry = self.messages.remove(&sha)?;
                let chars = entry.text.chars().count();
                let received = self.received.get(&sha).cloned().or(entry.received);
                Some(MessageEntry {
                    sha,
                    from: entry.from,
                    received,
                    chars,
                    text: entry.text,
                })
            })
            .collect();

        let mut counts = BTreeMap::new();
        counts.insert("compactions".into(), self.compactions);
        counts.insert("lines".into(), total_lines);
        counts.insert("pairs".into(), self.records.len() as u64);
        counts.insert("parsed".into(), parsed_lines);
        counts.insert("restarts".into(), self.restarts);
        counts.insert("summaries_missing".into(), self.summaries_missing);
        counts.insert("summaries_plain".into(), self.summaries_plain);
        if unparsed_lines > 0 {
            counts.insert("unparsed".into(), unparsed_lines);
        }

        let stats = Stats {
            log: self.config.log,
            log_sha256,
            meta: StatsMeta {
                id: self.config.session,
                parent_thread_id: None,
                agent_nickname: self.config.agent,
                originator: HARNESS_NAME.into(),
                cli_version: self.config.harness_version,
                model_provider: self.config.provider,
                timestamp: self.start_timestamp,
            },
            models: self.models,
            counts,
        };
        PairBundle {
            default_stem: self.config.default_stem,
            records: self.records,
            messages,
            stats,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn prose_and_fused_word_detection_match_pair_review_thresholds() {
        let normal = "This is ordinary English prose with clear spacing between every single word and sentence, written long enough to cross the two hundred character prose threshold without any fused runs at all. ";
        let long_normal = format!("{normal}{normal}");
        let (share, density) = prose_stats(&long_normal).expect("ordinary prose measured");
        assert!(share >= SPACE_MAX);
        assert!(density < FUSED_MIN);

        let fused = "thisisafusedwordrun andanotherfusedwordrun yetanotherfusedwordrun fourthfusedwordrun fifthfusedwordrun sixthfusedwordrun seventhfusedwordrun eighthfusedwordrun ninthfusedwordrun tenthfusedwordrun eleventhfusedwordrun twelfthfusedwordrun";
        assert!(fused.len() >= PROSE_MIN);
        let (share, density) = prose_stats(fused).expect("fused prose measured");
        assert!(share < SPACE_MAX, "share={share}");
        assert!(density >= FUSED_MIN, "density={density}");

        assert!(prose_stats("too short").is_none());
        let code = "0123456789/+=:{}[]()".repeat(20);
        assert!(prose_stats(&code).is_none());
    }

    #[test]
    fn commit_extraction_handles_standard_and_quiet_commits() {
        let standard = extract_commits(
            "git commit -m 'Fix bug'",
            "[main 4b58fd42] Fix bug\n 1 file changed, 2 insertions(+)\n",
            Some(0),
        );
        assert_eq!(
            standard,
            vec![("main".into(), "4b58fd42".into(), "Fix bug".into())]
        );

        let root = extract_commits(
            "git commit -m 'Initial'",
            "[main (root-commit) abcdef123] Initial\n",
            Some(0),
        );
        assert_eq!(
            root,
            vec![("main".into(), "abcdef123".into(), "Initial".into())]
        );

        let quiet = extract_commits(
            "git commit -q -m 'Quiet' && git log -1 --oneline --decorate",
            "1234567 (HEAD -> refs/heads/feat/b1) Quiet\n",
            Some(0),
        );
        assert_eq!(
            quiet,
            vec![("feat/b1".into(), "1234567".into(), "Quiet".into())]
        );

        assert!(extract_commits("git status", "[main 4b58fd42] nope\n", Some(0)).is_empty());
    }

    #[test]
    fn rfc3339_round_trip_and_wait_detection() {
        let t1 = parse_rfc3339_ms("2026-11-02T17:52:54.014858415Z").unwrap();
        let t2 = parse_rfc3339_ms("2026-11-02T17:53:42.427890048Z").unwrap();
        assert_eq!(t2 - t1, 48_413);
        assert_eq!(format_utc_ms(t1), "2026-11-02T17:52:54.014Z");
        assert_eq!(
            format_utc_ms(parse_rfc3339_ms("2024-02-29T23:59:59Z").unwrap()),
            "2024-02-29T23:59:59Z"
        );

        assert_eq!(
            wait_ms("exec", &json!({"command": "  sleep 2.5  "})),
            Some(2500.0)
        );
        assert_eq!(
            wait_ms("exec", &json!({"command": "sleep 1 && echo hi"})),
            None
        );
        assert_eq!(
            wait_ms(
                "poll_process",
                &json!({"process_id": "p1", "wait_seconds": 3})
            ),
            Some(3000.0)
        );
    }

    #[test]
    fn continuous_compaction_emits_pair_record_with_backfilled_after_tokens() {
        let mut ex = PairExtractor::new(SourceConfig {
            default_stem: "run-1".into(),
            session: "run-1".into(),
            log: "/archives/run-1".into(),
            harness_version: Some("0.1.0".into()),
            agent: Some("continuous_compaction_v1".into()),
            provider: Some("ollama".into()),
            model: Some("gpt-oss:120b".into()),
        });
        ex.observe_record(
            1,
            "2026-11-02T17:00:00Z",
            0,
            None,
            "controller_started",
            &json!({"parameters": {"limits": {"context_tokens": 65536}}}),
            None,
            None,
            None,
        );
        ex.observe_record(
            2,
            "2026-11-02T17:00:01Z",
            1000,
            None,
            "model_request",
            &json!({
                "request_id": "r1",
                "purpose": "work",
                "context_input_bound": 4000,
                "messages": [
                    {"role": "system", "content": "Work inside /work."},
                    {"role": "user", "content": "Build and verify target.txt."}
                ]
            }),
            Some(RequestPurpose::Work),
            Some("r1"),
            None,
        );
        ex.observe_record(
            3,
            "2026-11-02T17:00:05Z",
            5000,
            None,
            "model_response",
            &json!({
                "call": 1,
                "response": {
                    "done": true,
                    "prompt_tokens": 12000,
                    "generated_tokens": 250,
                    "message": {
                        "role": "assistant",
                        "content": "Running checks now.",
                        "tool_calls": [
                            {"id": "c1", "function": {"name": "write_file", "arguments": {"path": "target.txt", "content": "ok\n"}}},
                            {"id": "c2", "function": {"name": "exec", "arguments": {"command": "pytest"}}}
                        ]
                    }
                }
            }),
            Some(RequestPurpose::Work),
            Some("r1"),
            None,
        );
        ex.observe_record(
            4,
            "2026-11-02T17:00:06Z",
            6000,
            None,
            "tool_request",
            &json!({"name": "write_file", "arguments": {"path": "target.txt", "content": "ok\n"}}),
            Some(RequestPurpose::Work),
            Some("r1"),
            Some(10),
        );
        ex.observe_record(
            5,
            "2026-11-02T17:00:07Z",
            7000,
            None,
            "tool_result",
            &json!({"name": "write_file", "request_sequence": 10, "result": {"bytes_written": 3}}),
            Some(RequestPurpose::Work),
            Some("r1"),
            Some(10),
        );
        ex.observe_record(
            6,
            "2026-11-02T17:00:08Z",
            8000,
            None,
            "tool_request",
            &json!({"name": "exec", "arguments": {"command": "pytest"}}),
            Some(RequestPurpose::Work),
            Some("r1"),
            Some(11),
        );
        ex.observe_record(
            7,
            "2026-11-02T17:00:09Z",
            9000,
            None,
            "tool_result",
            &json!({"name": "exec", "request_sequence": 11, "result": {"exit_code": 1, "stderr": "1 failed"}}),
            Some(RequestPurpose::Work),
            Some("r1"),
            Some(11),
        );
        ex.observe_record(
            8,
            "2026-11-02T17:01:00Z",
            60_000,
            None,
            "compaction_planned",
            &json!({
                "ordinal": 1,
                "previous_summary": null,
                "input_bound": 28000,
                "summary_input_bound": 11000
            }),
            None,
            None,
            None,
        );
        ex.observe_record(
            9,
            "2026-11-02T17:01:01Z",
            61_000,
            None,
            "model_request",
            &json!({"request_id": "r2", "purpose": "compaction", "context_input_bound": 11000, "messages": []}),
            Some(RequestPurpose::Compaction),
            Some("r2"),
            None,
        );
        ex.observe_record(
            10,
            "2026-11-02T17:01:10Z",
            70_000,
            None,
            "model_response",
            &json!({
                "call": 2,
                "response": {
                    "done": true,
                    "prompt_tokens": 10500,
                    "generated_tokens": 420,
                    "message": {"role": "assistant", "content": "Wrote target.txt; pytest failed."}
                }
            }),
            Some(RequestPurpose::Compaction),
            Some("r2"),
            None,
        );
        ex.observe_record(
            11,
            "2026-11-02T17:01:10Z",
            70_000,
            None,
            "compaction_applied",
            &json!({
                "ordinal": 1,
                "summary_request_id": "r2",
                "summary": "Wrote target.txt; pytest failed.",
                "input_bound": 6000,
                "messages": [
                    {"role": "system", "content": "Work inside /work."},
                    {"role": "user", "content": "Build and verify target.txt."},
                    {"role": "assistant", "content": format!("{PLAYTIME_SUMMARY_PREFIX}Wrote target.txt; pytest failed.")}
                ]
            }),
            Some(RequestPurpose::Compaction),
            Some("r2"),
            None,
        );
        // First request after compaction backfills `after_tokens`.
        ex.observe_record(
            12,
            "2026-11-02T17:01:11Z",
            71_000,
            None,
            "model_request",
            &json!({"request_id": "r3", "purpose": "work", "context_input_bound": 6000, "messages": []}),
            Some(RequestPurpose::Work),
            Some("r3"),
            None,
        );
        ex.observe_record(
            13,
            "2026-11-02T17:01:15Z",
            75_000,
            None,
            "model_response",
            &json!({
                "call": 3,
                "response": {
                    "done": true,
                    "prompt_tokens": 5800,
                    "generated_tokens": 90,
                    "message": {"role": "assistant", "content": "Done."}
                }
            }),
            Some(RequestPurpose::Work),
            Some("r3"),
            None,
        );

        let bundle = ex.finish("a".repeat(64), 13, 13, 0);
        assert_eq!(bundle.records.len(), 1);
        let rec = &bundle.records[0];
        assert_eq!(rec.schema, SCHEMA);
        assert_eq!(rec.kind, "compaction");
        assert_eq!(rec.index, 1);
        assert_eq!(rec.before, None);
        assert_eq!(
            rec.after.text.as_deref(),
            Some("Wrote target.txt; pytest failed.")
        );
        assert_eq!(rec.context.before_tokens, Some(12000));
        assert_eq!(rec.context.after_tokens, Some(5800));
        assert_eq!(rec.context.window, Some(65536));
        assert_eq!(rec.context.summary_request.input_tokens, Some(10500));
        assert_eq!(rec.context.summary_request.output_tokens, Some(420));
        assert_eq!(rec.facts.files_changed, vec!["target.txt"]);
        assert_eq!(rec.facts.commands.count, 1);
        assert_eq!(rec.facts.commands.failed_count, 1);
        assert_eq!(rec.kept.counts.get("user_messages"), Some(&1));
        assert_eq!(rec.kept.counts.get("summary_messages"), Some(&1));
        assert_eq!(rec.kept.messages.len(), 1);
        assert_eq!(bundle.messages.len(), 1);
        assert_eq!(bundle.messages[0].text, "Build and verify target.txt.");
    }
}
