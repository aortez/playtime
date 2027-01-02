use serde::Serialize;
use serde_json::{Value, json};

use crate::media::{DEFAULT_IMAGE_TOKEN_BUDGET, ImageAttachment};

struct PythonFloats;

impl serde_json::ser::Formatter for PythonFloats {
    fn write_f64<W: ?Sized + std::io::Write>(
        &mut self,
        writer: &mut W,
        value: f64,
    ) -> std::io::Result<()> {
        // Rust Debug and Python repr use shortest round-trippable digits and
        // the same scientific-notation thresholds. Python additionally keeps
        // the exponent sign and at least two exponent digits.
        let text = format!("{value:?}");
        if let Some((mantissa, exponent)) = text.split_once('e') {
            let exponent: i32 = exponent.parse().expect("formatted finite exponent");
            write!(writer, "{mantissa}e{exponent:+03}")
        } else {
            writer.write_all(text.as_bytes())
        }
    }
}

/// Match Python's canonical ensure_ascii=True representation for context sizing
/// and exact tool-message content. JSON object keys are sorted by serde_json.
pub(crate) fn canonical(value: &Value) -> String {
    let mut bytes = Vec::new();
    value
        .serialize(&mut serde_json::Serializer::with_formatter(
            &mut bytes,
            PythonFloats,
        ))
        .expect("JSON values are serializable");
    let encoded = String::from_utf8(bytes).expect("JSON is UTF-8");
    let mut output = String::with_capacity(encoded.len());
    for character in encoded.chars() {
        if character >= '\u{7f}' {
            for unit in character.encode_utf16(&mut [0; 2]) {
                use std::fmt::Write;
                write!(output, "\\u{unit:04x}").expect("string writing");
            }
        } else {
            output.push(character);
        }
    }
    output
}

pub(crate) fn encoded_size(value: &Value) -> u64 {
    canonical(value).len() as u64
}

pub(crate) fn contains_image_parts(value: &Value) -> bool {
    match value {
        Value::Array(items) => items.iter().any(contains_image_parts),
        Value::Object(map) => {
            if map.get("type").and_then(Value::as_str) == Some("image")
                && map.get("data_base64").is_some()
            {
                return true;
            }
            map.values().any(contains_image_parts)
        }
        _ => false,
    }
}

fn strip_image_payloads(value: &Value, image_tokens: &mut u64) -> Value {
    match value {
        Value::Array(items) => Value::Array(
            items
                .iter()
                .map(|v| strip_image_payloads(v, image_tokens))
                .collect(),
        ),
        Value::Object(map) => {
            if map.get("type").and_then(Value::as_str) == Some("image")
                && map.get("data_base64").is_some()
            {
                let budget = map
                    .get("token_budget")
                    .and_then(Value::as_u64)
                    .unwrap_or(DEFAULT_IMAGE_TOKEN_BUDGET);
                *image_tokens = image_tokens.saturating_add(budget);
                let mut stripped = serde_json::Map::with_capacity(map.len());
                for (k, v) in map {
                    if k == "data_base64" {
                        stripped.insert(k.clone(), Value::String(String::new()));
                    } else {
                        stripped.insert(k.clone(), v.clone());
                    }
                }
                return Value::Object(stripped);
            }
            Value::Object(
                map.iter()
                    .map(|(k, v)| (k.clone(), strip_image_payloads(v, image_tokens)))
                    .collect(),
            )
        }
        _ => value.clone(),
    }
}

/// Measure text canonical bytes and declared multimodal image token budgets
/// separately so raw base64 payloads never masquerade as text tokens. For
/// values with no image parts, this returns `(encoded_size(value), 0)`.
pub(crate) fn context_size(value: &Value) -> (u64, u64) {
    if !contains_image_parts(value) {
        return (encoded_size(value), 0);
    }
    let mut image_tokens = 0u64;
    let stripped = strip_image_payloads(value, &mut image_tokens);
    (encoded_size(&stripped), image_tokens)
}

pub(crate) fn context_weight(value: &Value) -> u64 {
    let (bytes, image_tokens) = context_size(value);
    bytes.saturating_add(image_tokens)
}

/// The densest server measurement of this run: a request's prompt tokens and
/// the canonical bytes of the same messages and tools. Unmeasured input is
/// estimated from this rate instead of counting every byte as a token.
#[derive(Clone, Copy, Debug, Eq, PartialEq, serde::Serialize)]
pub struct Calibration {
    pub tokens: u64,
    pub bytes: u64,
}

/// Unmeasured text is assumed this much denser than the densest measured
/// prompt, as a fraction: 3/2. Summary transcripts leave out thinking, so they
/// pack more tokens per byte than the work prompts they come from; the
/// 30-minute Framework runs measured up to 1.47x. This is a heuristic, not a
/// bound: content denser than the measured prompts, such as base64, hex or
/// minified code, is underestimated until the server measures it, and capping
/// the estimate at the byte count only stops it exceeding bytes; it does not
/// keep the byte bound's conservatism. Requests add their new bytes one to
/// one to a measured prefix or, when a response brought no measurement, to
/// the admitted estimate of the request before them, so the estimate only
/// ever covers the summary transcript and the replacement, and the summary
/// request measures the transcript before the replacement check.
const DENSITY_NUMERATOR: u64 = 3;
const DENSITY_DENOMINATOR: u64 = 2;

/// The basis of an estimate that extends a server-measured prefix.
const MEASURED_PREFIX: &str = "server_usage_plus_new_bytes";
/// The basis of an estimate that extends an admitted calibrated estimate
/// whose response brought no measurement.
const ESTIMATED_PREFIX: &str = "calibrated_prefix_plus_new_bytes";

/// Tokens for `bytes` of unmeasured input and the basis that produced them.
pub(crate) fn calibrated_tokens(
    bytes: u64,
    calibration: Option<Calibration>,
) -> (u64, &'static str) {
    match calibration {
        Some(Calibration {
            tokens,
            bytes: measured,
        }) if measured > 0 && tokens > 0 => {
            let scaled = u128::from(bytes) * u128::from(tokens) * u128::from(DENSITY_NUMERATOR);
            let estimate = scaled.div_ceil(u128::from(measured) * u128::from(DENSITY_DENOMINATOR));
            (
                u64::try_from(estimate).unwrap_or(u64::MAX).min(bytes),
                "calibrated_bytes",
            )
        }
        _ => (bytes, "input_bytes"),
    }
}

#[derive(Default)]
pub struct ContextWindow {
    messages: Vec<Value>,
    tools: Vec<Value>,
    tokens: Option<u64>,
    /// The basis later estimates report when they extend the anchor.
    basis: &'static str,
    calibration: Option<Calibration>,
}

impl ContextWindow {
    /// Start a window seeded with a validated server byte-density calibration
    /// carried across turns for the same frozen model.
    pub fn with_calibration(calibration: Option<Calibration>) -> Self {
        Self {
            calibration: calibration.filter(|c| c.tokens > 0 && c.bytes > 0),
            ..Self::default()
        }
    }

    /// Anchor the window on a request and its response. A server prompt
    /// measurement anchors the exact input. Without one, a request that
    /// extended an anchor keeps it, so its tail stays counted in bytes, and a
    /// request estimated whole at the calibrated rate, such as the replacement
    /// after a compaction, anchors the window at its admitted estimate: the
    /// requests after it add their new bytes one to one instead of being
    /// rescaled whole, new tool output included. Byte-counted input needs no
    /// anchor; its bytes already bound every later request.
    pub fn observe(
        &mut self,
        messages: &[Value],
        tools: &[Value],
        prompt: Option<u64>,
        tokens: u64,
        admitted: u64,
        admitted_basis: &str,
    ) {
        let (anchor, basis) = match prompt.filter(|n| *n > 0) {
            Some(prompt) => (prompt, MEASURED_PREFIX),
            None if admitted_basis == "calibrated_bytes" || admitted_basis == ESTIMATED_PREFIX => {
                (admitted, ESTIMATED_PREFIX)
            }
            None => return,
        };
        self.messages = messages.to_vec();
        self.tools = tools.to_vec();
        self.tokens = Some(anchor.saturating_add(tokens));
        self.basis = basis;
    }

    /// Record the server's prompt measurement of a request's exact input. The
    /// densest measurement wins, so content that tokenizes badly, such as
    /// base64, only makes later estimates more conservative. Requests carrying
    /// multimodal image attachments are excluded so vision patch tokens do not
    /// skew the text byte-density calibration.
    pub fn calibrate(&mut self, messages: &[Value], tools: &[Value], prompt: Option<u64>) {
        let Some(tokens) = prompt.filter(|n| *n > 0) else {
            return;
        };
        if messages.iter().any(contains_image_parts) {
            return;
        }
        let bytes = encoded_size(&json!({"messages": messages, "tools": tools}));
        if bytes == 0 {
            return;
        }
        let candidate = Calibration { tokens, bytes };
        let denser = self.calibration.is_none_or(|current| {
            u128::from(candidate.tokens) * u128::from(current.bytes)
                > u128::from(current.tokens) * u128::from(candidate.bytes)
        });
        if denser {
            self.calibration = Some(candidate);
        }
    }

    pub fn calibration(&self) -> Option<Calibration> {
        self.calibration
    }

    pub fn estimate(&self, messages: &[Value], tools: &[Value]) -> (u64, &'static str) {
        if let Some(tokens) = self.tokens
            && messages.starts_with(&self.messages)
        {
            let (extra_text, extra_images) = context_size(&json!(&messages[self.messages.len()..]));
            let changed_tools = if tools == self.tools {
                0
            } else {
                encoded_size(&json!(tools))
            };
            return (
                tokens
                    .saturating_add(extra_text)
                    .saturating_add(extra_images)
                    .saturating_add(changed_tools),
                self.basis,
            );
        }
        let (text_bytes, image_tokens) =
            context_size(&json!({"messages": messages, "tools": tools}));
        let (text_tokens, basis) = calibrated_tokens(text_bytes, self.calibration);
        (text_tokens.saturating_add(image_tokens), basis)
    }
}

pub(crate) fn message(role: &str, content: impl Into<String>) -> Value {
    json!({"role": role, "content": content.into()})
}

pub(crate) fn user_message_with_images(
    content: impl Into<String>,
    images: &[ImageAttachment],
) -> Value {
    if images.is_empty() {
        return message("user", content);
    }
    let mut parts = Vec::with_capacity(images.len() + 1);
    parts.push(json!({"type": "text", "text": content.into()}));
    for image in images {
        parts.push(image.to_content_part());
    }
    json!({"role": "user", "content": parts})
}

pub(crate) fn tool_message(name: &str, result: &Value) -> Value {
    let name = if name.is_empty() { "unknown" } else { name };
    json!({"role": "tool", "tool_name": name, "content": canonical(result)})
}

pub(crate) fn tool_message_with_images(
    name: &str,
    result: &Value,
    images: &[ImageAttachment],
) -> Value {
    if images.is_empty() {
        return tool_message(name, result);
    }
    let name = if name.is_empty() { "unknown" } else { name };
    let mut parts = Vec::with_capacity(images.len() + 1);
    parts.push(json!({"type": "text", "text": canonical(result)}));
    for image in images {
        parts.push(image.to_content_part());
    }
    json!({"role": "tool", "tool_name": name, "content": parts})
}

/// Retained text byte count for a serialized model message (excluding base64
/// image payloads, which are accounted for separately as image tokens).
pub fn message_context_text_bytes(message: &Value) -> u64 {
    context_size(message).0
}

/// Additional retained text bytes introduced by wrapping a tool message as a
/// multimodal content array with `images` (excluding base64 payloads, which
/// `context_size` accounts for separately via image tokens).
pub(crate) fn tool_message_image_overhead(name: &str, images: &[ImageAttachment]) -> u64 {
    if images.is_empty() {
        return 0;
    }
    let empty = json!({});
    let plain = context_size(&tool_message(name, &empty)).0;
    let with_images = context_size(&tool_message_with_images(name, &empty, images)).0;
    with_images.saturating_sub(plain)
}

/// The least that runs of base64 must total in a `read_file` slice before
/// they are withheld.
const BASE64_GUARD_BYTES: usize = 1024;
/// A run of base64 characters this long is base64.
const BASE64_RUN: usize = 64;
const BASE64_NOTE: &str = "Runs of base64 in this slice were replaced by markers that say their size. Use exec to read, decode or summarize the file as is, or offset_bytes past slice_bytes to read on.";

/// A `read_file` result as the model receives it. Runs of `BASE64_RUN` or more
/// base64 characters, when one of them holds a `+` or `/` (hex, digits and
/// letters alone never do) and they total `BASE64_GUARD_BYTES` or more, teach
/// the model nothing at a high price in context: embedded images in an HTML
/// page cost run 8 a compaction. Each such run becomes a marker with its byte
/// count, the rest of the slice stays, and `base64` says what was withheld.
/// The archive keeps the whole slice as the unabridged result.
pub(crate) fn withhold_base64(mut result: Value) -> Value {
    let Some(content) = result["content"].as_str() else {
        return result;
    };
    let runs = base64_runs(content);
    let withheld: usize = runs.iter().map(|(start, end)| end - start).sum();
    if withheld < BASE64_GUARD_BYTES {
        return result;
    }
    let mut shown = String::with_capacity(content.len() - withheld + runs.len() * 40);
    let mut last = 0;
    for &(start, end) in &runs {
        shown.push_str(&content[last..start]);
        shown.push_str(&format!("[… {} bytes of base64 withheld …]", end - start));
        last = end;
    }
    shown.push_str(&content[last..]);
    let slice_bytes = content.len();
    result["content"] = json!(shown);
    result["base64"] = json!({
        "withheld_bytes": withheld,
        "slice_bytes": slice_bytes,
        "note": BASE64_NOTE,
    });
    result
}

/// The byte ranges of the runs of `BASE64_RUN` or more base64 characters in
/// `content`, when at least one of them holds a `+` or `/`; otherwise none.
/// Base64 characters are ASCII, so every range ends on a character boundary.
fn base64_runs(content: &str) -> Vec<(usize, usize)> {
    let bytes = content.as_bytes();
    let mut runs = Vec::new();
    let mut symbols = false;
    let mut run: Option<(usize, bool)> = None;
    for (i, &byte) in bytes
        .iter()
        .enumerate()
        .chain(std::iter::once((bytes.len(), &b'\n')))
    {
        let is_base64 = byte.is_ascii_alphanumeric() || matches!(byte, b'+' | b'/' | b'=');
        match (run, is_base64) {
            (None, true) => run = Some((i, matches!(byte, b'+' | b'/'))),
            (Some((start, symbol)), true) => {
                run = Some((start, symbol || matches!(byte, b'+' | b'/')));
            }
            (Some((start, symbol)), false) => {
                if i - start >= BASE64_RUN {
                    runs.push((start, i));
                    symbols |= symbol;
                }
                run = None;
            }
            (None, false) => {}
        }
    }
    if symbols { runs } else { Vec::new() }
}

/// Returns the exact canonical encoded byte size that the controller uses when
/// fitting a tool result message against an exchange's `output_bytes` budget.
pub fn tool_message_encoded_size(name: &str, result: &Value) -> u64 {
    encoded_size(&tool_message(name, result))
}

/// Returns the exact retained text byte size charged by the controller for a
/// multimodal tool message carrying `images` (excluding base64 image payloads,
/// which are accounted for separately as image tokens).
pub fn tool_message_with_images_text_bytes(
    name: &str,
    result: &Value,
    images: &[ImageAttachment],
) -> u64 {
    message_context_text_bytes(&tool_message_with_images(name, result, images))
}

pub(crate) fn fit_tool_result(name: &str, result: Value, maximum: u64) -> Value {
    fit_tool_result_with_notice(
        name,
        result,
        maximum,
        "Tool output shortened to reserve space for the session handoff.",
    )
}

pub(crate) fn fit_tool_result_with_notice(
    name: &str,
    result: Value,
    maximum: u64,
    notice: &str,
) -> Value {
    if encoded_size(&tool_message(name, &result)) <= maximum {
        return result;
    }
    if result.get("pending_confirmation").and_then(Value::as_bool) == Some(true) {
        return fit_pending_confirmation_result(name, result, maximum, notice);
    }
    if name == "spacewars_stage_session" {
        return fit_stage_session_result(name, result, maximum, notice);
    }
    if matches!(
        name,
        "spacewars_scene_wait"
            | "spacewars_scene_cue"
            | "spacewars_scene_state"
            | "spacewars_scene_direct"
            | "spacewars_scene_say"
            | "spacewars_scene_brain"
            | "spacewars_scene_clear"
    ) {
        return fit_spacewars_scene_result(name, result, maximum, notice);
    }
    let mut limited = json!({
        "context_truncated": true,
        "context_omitted_bytes": {},
        "notice": notice
    });
    for key in [
        "exit_code",
        "timed_out",
        "duration_seconds",
        "evidence_log_path",
        "output_truncated",
        "truncated",
        "bytes_written",
        "offset_bytes",
        "size_bytes",
        "base64",
    ] {
        if let Some(value) = result.get(key) {
            limited[key] = value.clone();
        }
    }
    let fields: Vec<_> = ["error", "stderr", "stdout", "content", "path"]
        .into_iter()
        .filter_map(|key| result.get(key).and_then(Value::as_str).map(|s| (key, s)))
        .collect();
    // Reserve every field before allocating text. An empty stderr must remain
    // distinguishable from one whose diagnostics were omitted.
    for &(key, text) in &fields {
        set_context_text(&mut limited, key, "", text.len());
        if encoded_size(&json!(text)) <= encoded_size(&limited[key]) {
            set_context_text(&mut limited, key, text, 0);
        }
    }
    if encoded_size(&tool_message(name, &limited)) > maximum {
        // The inline markers already explain the loss; status takes priority
        // over the redundant policy notice at the minimum result allowance.
        limited.as_object_mut().unwrap().remove("notice");
    }
    // If mandatory metadata alone cannot fit, leave it intact. Admission's
    // minimum covers workshop results; the controller rejects an oversized
    // envelope instead of delivering it beyond the frozen allowance.
    for (key, text) in fields {
        set_context_text(&mut limited, key, text, 0);
        if encoded_size(&tool_message(name, &limited)) <= maximum {
            continue;
        }
        let boundaries: Vec<usize> = text.char_indices().map(|(i, _)| i).collect();
        if boundaries.is_empty() {
            continue;
        }
        let (mut low, mut high) = (0, boundaries.len() - 1);
        while low < high {
            let middle = (low + high).div_ceil(2);
            // Reserve the original count's digits while searching. Updating
            // the actual count here can shrink both marker and metadata at a
            // power of ten, making the encoded size non-monotonic.
            set_context_text(&mut limited, key, &text[..boundaries[middle]], text.len());
            if encoded_size(&tool_message(name, &limited)) <= maximum {
                low = middle;
            } else {
                high = middle - 1;
            }
        }
        let retained = boundaries[low];
        set_context_text(&mut limited, key, &text[..retained], text.len() - retained);
    }
    limited
}

fn truncate_chars_owned(text: &str, max_chars: usize) -> String {
    let mut iter = text.char_indices();
    match iter.nth(max_chars) {
        Some((idx, _)) => format!("{}…", &text[..idx]),
        None => text.to_owned(),
    }
}

fn fit_string_field_to_budget(name: &str, out: &mut Value, key: &str, text: &str, maximum: u64) {
    let Some(obj) = out.as_object_mut() else {
        return;
    };
    obj.insert(key.into(), json!(text));
    if encoded_size(&tool_message(name, out)) <= maximum {
        return;
    }
    let boundaries: Vec<usize> = text.char_indices().map(|(i, _)| i).collect();
    if boundaries.is_empty() {
        out.as_object_mut().unwrap().remove(key);
        return;
    }
    let (mut low, mut high) = (0usize, boundaries.len() - 1);
    while low < high {
        let mid = (low + high).div_ceil(2);
        let candidate = format!("{}…", &text[..boundaries[mid]]);
        out.as_object_mut()
            .unwrap()
            .insert(key.into(), json!(candidate));
        if encoded_size(&tool_message(name, out)) <= maximum {
            low = mid;
        } else {
            high = mid - 1;
        }
    }
    let candidate = if low == 0 {
        String::new()
    } else {
        format!("{}…", &text[..boundaries[low]])
    };
    out.as_object_mut()
        .unwrap()
        .insert(key.into(), json!(candidate));
    if encoded_size(&tool_message(name, out)) > maximum {
        out.as_object_mut().unwrap().remove(key);
    }
}

fn compact_stage_schema_data(
    data: &serde_json::Map<String, Value>,
    slim_constraints: bool,
) -> Value {
    let mut compact = serde_json::Map::new();
    if let Some(v) = data.get("schema_version").and_then(Value::as_u64) {
        compact.insert("schema_version".into(), json!(v));
    }
    // Preserve operation names without lengthy schema prose/examples.
    for ops_key in ["operations", "ops"] {
        if let Some(val) = data.get(ops_key) {
            let names: Vec<Value> = match val {
                Value::Object(map) => map.keys().take(32).map(|k| json!(k)).collect(),
                Value::Array(arr) => arr
                    .iter()
                    .take(32)
                    .filter_map(|item| {
                        item.as_str()
                            .or_else(|| item.get("op").and_then(Value::as_str))
                            .or_else(|| item.get("name").and_then(Value::as_str))
                            .map(|s| json!(truncate_chars_owned(s, 32)))
                    })
                    .collect(),
                _ => Vec::new(),
            };
            if !names.is_empty() {
                compact.insert(ops_key.into(), Value::Array(names));
            }
        }
    }
    if !slim_constraints {
        for key in ["directives", "emotes", "director_targets"] {
            if let Some(arr) = data.get(key).and_then(Value::as_array) {
                let items: Vec<Value> = arr
                    .iter()
                    .take(16)
                    .filter_map(|v| v.as_str().map(|s| json!(truncate_chars_owned(s, 96))))
                    .collect();
                if !items.is_empty() {
                    compact.insert(key.into(), Value::Array(items));
                }
            }
        }
    }
    if let Some(pc) = data.get("playtime_constraints").and_then(Value::as_object) {
        let mut pc_out = serde_json::Map::new();
        for arr_key in ["disallowed_fields", "empty_ops_disallow_extra_fields"] {
            if let Some(arr) = pc.get(arr_key).and_then(Value::as_array) {
                let items: Vec<Value> = arr
                    .iter()
                    .take(16)
                    .filter_map(|v| v.as_str().map(|s| json!(truncate_chars_owned(s, 48))))
                    .collect();
                pc_out.insert(arr_key.into(), Value::Array(items));
            }
        }
        if !slim_constraints && let Some(life) = pc.get("lifecycle").and_then(Value::as_str) {
            pc_out.insert("lifecycle".into(), json!(truncate_chars_owned(life, 180)));
        }
        compact.insert("playtime_constraints".into(), Value::Object(pc_out));
    }
    compact.insert("compacted".into(), json!(true));
    Value::Object(compact)
}

fn round_stage_f64_1(val: &Value) -> Option<Value> {
    let n = val.as_f64().filter(|v| v.is_finite())?;
    let rounded = (n * 10.0).round() / 10.0;
    rounded.is_finite().then(|| json!(rounded))
}

fn round_stage_f64_exact_len_1(val: &Value, expected_len: usize) -> Option<Value> {
    let arr = val.as_array()?;
    if arr.len() != expected_len {
        return None;
    }
    let mut out = Vec::with_capacity(expected_len);
    for item in arr {
        out.push(round_stage_f64_1(item)?);
    }
    Some(Value::Array(out))
}

fn compact_stage_scene_director_summary(scene: &serde_json::Map<String, Value>) -> Value {
    compact_stage_scene_director_summary_limited(scene, 12)
}

fn compact_stage_scene_director_summary_limited(
    scene: &serde_json::Map<String, Value>,
    max_actors: usize,
) -> Value {
    let mut slim = serde_json::Map::new();
    for key in ["scenario", "phase", "lifecycle", "event"] {
        if let Some(s) = scene.get(key).and_then(Value::as_str) {
            slim.insert(key.into(), json!(truncate_chars_owned(s, 48)));
        }
    }
    if let Some(tick) = scene.get("tick").and_then(Value::as_u64) {
        slim.insert("tick".into(), json!(tick));
    }
    if let Some(clock) = scene.get("clock").and_then(Value::as_object) {
        let mut c = serde_json::Map::new();
        for key in ["time_label", "lifecycle"] {
            if let Some(s) = clock.get(key).and_then(Value::as_str) {
                c.insert(key.into(), json!(truncate_chars_owned(s, 32)));
            }
        }
        if let Some(floor_y) = clock.get("floor_y").and_then(round_stage_f64_1) {
            c.insert("floor_y".into(), floor_y);
        }
        if let Some(bounds) = clock
            .get("arena_bounds")
            .and_then(|v| round_stage_f64_exact_len_1(v, 4))
        {
            c.insert("arena_bounds".into(), bounds);
        }
        if !c.is_empty() {
            slim.insert("clock".into(), Value::Object(c));
        }
    }
    if let Some(actors) = scene.get("actors").and_then(Value::as_array) {
        let prior_omitted = scene
            .get("actors_omitted")
            .and_then(Value::as_u64)
            .unwrap_or(0);
        let keep = actors.len().min(max_actors);
        let mut compact_actors = Vec::with_capacity(keep);
        for actor in actors.iter().take(keep) {
            if let Some(aobj) = actor.as_object() {
                let mut item = serde_json::Map::new();
                for key in ["id", "posture", "facing", "detail"] {
                    if let Some(s) = aobj.get(key).and_then(Value::as_str) {
                        item.insert(key.into(), json!(truncate_chars_owned(s, 48)));
                    }
                }
                if let Some(pos) = aobj
                    .get("pos")
                    .and_then(|v| round_stage_f64_exact_len_1(v, 2))
                {
                    item.insert("pos".into(), pos);
                }
                if let Some(lease) = aobj.get("lease").and_then(Value::as_object)
                    && let Some(dir) = lease.get("directive").and_then(Value::as_str)
                {
                    let mut l = serde_json::Map::new();
                    l.insert("directive".into(), json!(truncate_chars_owned(dir, 24)));
                    if let Some(st) = lease.get("status").and_then(Value::as_str) {
                        l.insert("status".into(), json!(truncate_chars_owned(st, 24)));
                    }
                    item.insert("lease".into(), Value::Object(l));
                }
                compact_actors.push(Value::Object(item));
            }
        }
        let total = (actors.len() as u64).saturating_add(prior_omitted);
        let omitted = total.saturating_sub(compact_actors.len() as u64);
        slim.insert("actors".into(), Value::Array(compact_actors));
        if omitted > 0 {
            slim.insert("actors_omitted".into(), json!(omitted));
        }
    } else if let Some(n) = scene.get("actor_count").and_then(Value::as_u64) {
        slim.insert("actor_count".into(), json!(n));
    }
    slim.insert("compacted".into(), json!(true));
    Value::Object(slim)
}

fn compact_stage_scene_summary(scene: &serde_json::Map<String, Value>) -> Value {
    let mut slim = serde_json::Map::new();
    for key in ["scenario", "phase", "lifecycle", "event"] {
        if let Some(s) = scene.get(key).and_then(Value::as_str) {
            slim.insert(key.into(), json!(truncate_chars_owned(s, 48)));
        }
    }
    if let Some(tick) = scene.get("tick").and_then(Value::as_u64) {
        slim.insert("tick".into(), json!(tick));
    }
    if let Some(actors) = scene.get("actors").and_then(Value::as_array) {
        let prior_omitted = scene
            .get("actors_omitted")
            .and_then(Value::as_u64)
            .unwrap_or(0);
        let total = (actors.len() as u64).saturating_add(prior_omitted);
        slim.insert("actor_count".into(), json!(total));
    } else if let Some(n) = scene.get("actor_count").and_then(Value::as_u64) {
        slim.insert("actor_count".into(), json!(n));
    }
    slim.insert("compacted".into(), json!(true));
    Value::Object(slim)
}

fn compact_stage_film_result(fr: &serde_json::Map<String, Value>) -> Value {
    let mut slim = serde_json::Map::new();
    if let Some(ok) = fr.get("ok").and_then(Value::as_bool) {
        slim.insert("ok".into(), json!(ok));
    }
    if let Some(path) = fr.get("output_path").and_then(Value::as_str) {
        slim.insert("output_path".into(), json!(truncate_chars_owned(path, 120)));
    } else if fr.get("output_path").is_some_and(Value::is_null) {
        slim.insert("output_path".into(), Value::Null);
    }
    if let Some(err) = fr.get("error").and_then(Value::as_str) {
        slim.insert("error".into(), json!(truncate_chars_owned(err, 96)));
    }
    Value::Object(slim)
}

fn compact_stage_snapshot_image(img: &serde_json::Map<String, Value>) -> Value {
    let mut slim = serde_json::Map::new();
    for k in ["width", "height", "bytes"] {
        if let Some(n) = img.get(k).and_then(Value::as_u64) {
            slim.insert(k.into(), json!(n));
        }
    }
    if let Some(sha) = img.get("sha256").and_then(Value::as_str) {
        slim.insert("sha256".into(), json!(truncate_chars_owned(sha, 64)));
    }
    Value::Object(slim)
}

/// Quota-aware compaction for gated `pending_confirmation: true` proposals so
/// bulky `args` / `cli_args` never cause generic truncation to hide confirmation
/// status, target tool, or summary from the model.
fn fit_pending_confirmation_result(name: &str, result: Value, maximum: u64, notice: &str) -> Value {
    let fits = |v: &Value| encoded_size(&tool_message(name, v)) <= maximum;
    let Some(orig) = result.as_object() else {
        return json!({
            "ok": false,
            "pending_confirmation": true,
            "context_truncated": true,
        });
    };

    let mut out = serde_json::Map::new();
    out.insert(
        "ok".into(),
        json!(orig.get("ok").and_then(Value::as_bool).unwrap_or(false)),
    );
    out.insert("pending_confirmation".into(), json!(true));
    if let Some(vetoed) = orig.get("vetoed").and_then(Value::as_bool) {
        out.insert("vetoed".into(), json!(vetoed));
    }
    for key in [
        "category",
        "reason",
        "tool",
        "action",
        "cli_program",
        "training_remote",
    ] {
        if let Some(s) = orig.get(key).and_then(Value::as_str) {
            out.insert(key.into(), json!(truncate_chars_owned(s, 64)));
        }
    }
    out.insert("context_truncated".into(), json!(true));
    let mut val = Value::Object(out);

    if let Some(summary) = orig.get("summary").and_then(Value::as_str) {
        fit_string_field_to_budget(name, &mut val, "summary", summary, maximum);
    }
    if let Some(rationale) = orig.get("rationale").and_then(Value::as_str) {
        fit_string_field_to_budget(name, &mut val, "rationale", rationale, maximum);
    }
    if let Some(cmd) = orig.get("display_command").and_then(Value::as_str) {
        let preview = truncate_chars_owned(cmd, 240);
        fit_string_field_to_budget(name, &mut val, "display_command", &preview, maximum);
    }
    val.as_object_mut()
        .unwrap()
        .insert("notice".into(), json!(notice));
    if !fits(&val) {
        val.as_object_mut().unwrap().remove("notice");
    }

    for drop_key in [
        "notice",
        "display_command",
        "rationale",
        "training_remote",
        "cli_program",
        "category",
        "vetoed",
        "context_truncated",
    ] {
        if fits(&val) {
            break;
        }
        val.as_object_mut().unwrap().remove(drop_key);
    }
    val
}

fn compact_scene_leases_map(leases: &serde_json::Map<String, Value>) -> Value {
    let mut out = serde_json::Map::new();
    for (alias, binding) in leases.iter().take(16) {
        if let Some(obj) = binding.as_object() {
            let mut item = serde_json::Map::new();
            if let Some(actor) = obj.get("actor").and_then(Value::as_str) {
                item.insert("actor".into(), json!(truncate_chars_owned(actor, 48)));
            }
            if let Some(id) = obj.get("lease_id").and_then(Value::as_u64) {
                item.insert("lease_id".into(), json!(id));
            }
            if !item.is_empty() {
                out.insert(truncate_chars_owned(alias, 40), Value::Object(item));
            }
        }
    }
    Value::Object(out)
}

/// Quota-aware compaction for live `spacewars_scene_*` responses so winning wait
/// metadata (`matched_index`, `matched_name`, `matched_description`), lease IDs,
/// applied beat counts, and errors survive multi-call exchange quotas before
/// retaining optional scene state.
fn fit_spacewars_scene_result(name: &str, result: Value, maximum: u64, notice: &str) -> Value {
    let fits = |v: &Value| encoded_size(&tool_message(name, v)) <= maximum;
    let Some(orig) = result.as_object() else {
        return json!({
            "ok": false,
            "context_truncated": true,
        });
    };

    let mut out = serde_json::Map::new();
    if let Some(ok) = orig.get("ok").and_then(Value::as_bool) {
        out.insert("ok".into(), json!(ok));
    }
    if let Some(src) = orig.get("source").and_then(Value::as_str) {
        out.insert("source".into(), json!(truncate_chars_owned(src, 24)));
    }
    for bool_key in ["authoritative", "matched", "timed_out"] {
        if let Some(b) = orig.get(bool_key).and_then(Value::as_bool) {
            out.insert(bool_key.into(), json!(b));
        }
    }
    if let Some(code) = orig.get("exit_code").and_then(Value::as_i64) {
        out.insert("exit_code".into(), json!(code));
    }
    out.insert("context_truncated".into(), json!(true));

    let mut data_out = serde_json::Map::new();
    let orig_data = orig.get("data").and_then(Value::as_object);
    if let Some(data) = orig_data {
        for u64_key in [
            "schema_version",
            "matched_index",
            "elapsed_ms",
            "applied_beats",
            "ttl_ms",
        ] {
            if let Some(n) = data.get(u64_key).and_then(Value::as_u64) {
                data_out.insert(u64_key.into(), json!(n));
            }
        }
        for str_key in [
            "matched_name",
            "matched_description",
            "actor",
            "controller",
            "brain",
            "style",
            "note",
        ] {
            if let Some(s) = data.get(str_key).and_then(Value::as_str) {
                data_out.insert(str_key.into(), json!(truncate_chars_owned(s, 96)));
            }
        }
        if let Some(voiced) = data.get("voiced").and_then(Value::as_bool) {
            data_out.insert("voiced".into(), json!(voiced));
        }
        if let Some(lease) = data.get("lease").and_then(Value::as_object) {
            let mut l = serde_json::Map::new();
            if let Some(id) = lease.get("lease_id").and_then(Value::as_u64) {
                l.insert("lease_id".into(), json!(id));
            }
            for k in ["directive", "target", "status"] {
                if let Some(s) = lease.get(k).and_then(Value::as_str) {
                    l.insert(k.into(), json!(truncate_chars_owned(s, 48)));
                }
            }
            if !l.is_empty() {
                data_out.insert("lease".into(), Value::Object(l));
            }
        }
        if let Some(leases) = data.get("leases").and_then(Value::as_object)
            && !leases.is_empty()
        {
            data_out.insert("leases".into(), compact_scene_leases_map(leases));
        }
        if let Some(cleared) = data.get("cleared").and_then(Value::as_array) {
            let ids: Vec<Value> = cleared
                .iter()
                .take(16)
                .filter_map(|v| v.as_str().map(|s| json!(truncate_chars_owned(s, 48))))
                .collect();
            data_out.insert("cleared".into(), Value::Array(ids));
        }
    }
    if !data_out.is_empty() {
        out.insert("data".into(), Value::Object(data_out));
    }
    let mut val = Value::Object(out);

    // Reserve error diagnostics before optional scene state.
    if let Some(err) = orig.get("error").and_then(Value::as_str) {
        fit_string_field_to_budget(name, &mut val, "error", err, maximum);
    }
    if let Some(stderr) = orig.get("stderr").and_then(Value::as_str)
        && !stderr.is_empty()
    {
        fit_string_field_to_budget(name, &mut val, "stderr", stderr, maximum);
    }

    // Attach compacted scene state opportunistically (prefer director summary with detail).
    let state_obj = orig_data.and_then(|d| {
        d.get("state")
            .and_then(Value::as_object)
            .or_else(|| d.get("actors").is_some().then_some(d))
    });
    if let Some(scene) = state_obj {
        let is_nested = orig_data.is_some_and(|d| d.get("state").is_some());
        let minimal = compact_stage_scene_summary(scene);
        let try_attach = |target: &mut Value, candidate: Value| -> bool {
            if is_nested {
                let data_map = target
                    .as_object_mut()
                    .unwrap()
                    .entry("data")
                    .or_insert_with(|| Value::Object(serde_json::Map::new()))
                    .as_object_mut()
                    .unwrap();
                data_map.insert("state".into(), candidate);
                if fits(target) {
                    true
                } else {
                    target
                        .as_object_mut()
                        .unwrap()
                        .get_mut("data")
                        .and_then(Value::as_object_mut)
                        .unwrap()
                        .remove("state");
                    false
                }
            } else {
                target
                    .as_object_mut()
                    .unwrap()
                    .insert("data".into(), candidate);
                if fits(target) {
                    true
                } else {
                    target.as_object_mut().unwrap().remove("data");
                    false
                }
            }
        };
        let mut attached = false;
        for limit in [12usize, 6, 3] {
            if try_attach(
                &mut val,
                compact_stage_scene_director_summary_limited(scene, limit),
            ) {
                attached = true;
                break;
            }
        }
        if !attached {
            let _ = try_attach(&mut val, minimal);
        }
    }

    val.as_object_mut()
        .unwrap()
        .insert("notice".into(), json!(notice));
    if !fits(&val) {
        val.as_object_mut().unwrap().remove("notice");
    }

    // Hard-bound drop order preserves `ok`, `matched_index`, `matched_name`,
    // `applied_beats`, `leases`, `lease`, and `error`.
    for key in [
        "state",
        "note",
        "matched_description",
        "elapsed_ms",
        "schema_version",
        "style",
        "ttl_ms",
    ] {
        if fits(&val) {
            break;
        }
        if let Some(data_map) = val.get_mut("data").and_then(Value::as_object_mut) {
            data_map.remove(key);
        }
    }
    for drop_key in [
        "notice",
        "stderr",
        "source",
        "authoritative",
        "matched",
        "exit_code",
        "timed_out",
        "context_truncated",
    ] {
        if fits(&val) {
            break;
        }
        val.as_object_mut().unwrap().remove(drop_key);
    }
    val
}

/// Quota-aware compaction for `spacewars_stage_session` responses (including
/// multi-call batches and schema queries). Validates scalar types and drops
/// bulky diagnostic fields progressively so critical status fields (`ok`, `op`,
/// `sim_tick`, `export_outcome`, `cleanup_uncertain`, `session_closed`,
/// `snapshot_image`, `film_result`, and schema metadata) are preserved within
/// `maximum` instead of being stripped by generic truncation.
fn fit_stage_session_result(name: &str, result: Value, maximum: u64, notice: &str) -> Value {
    let fits = |v: &Value| encoded_size(&tool_message(name, v)) <= maximum;
    let Some(orig) = result.as_object() else {
        let mut fallback = json!({
            "ok": false,
            "context_truncated": true,
        });
        if fits(&fallback) {
            return fallback;
        }
        fallback
            .as_object_mut()
            .unwrap()
            .remove("context_truncated");
        return fallback;
    };

    // Build a validated envelope containing only well-typed scalar metadata.
    let mut out = serde_json::Map::new();
    if let Some(ok) = orig.get("ok").and_then(Value::as_bool) {
        out.insert("ok".into(), json!(ok));
    }
    if let Some(op) = orig.get("op").and_then(Value::as_str) {
        out.insert("op".into(), json!(truncate_chars_owned(op, 32)));
    }
    if let Some(v) = orig.get("schema_version").and_then(Value::as_u64) {
        out.insert("schema_version".into(), json!(v));
    }
    if let Some(src) = orig.get("source").and_then(Value::as_str) {
        out.insert("source".into(), json!(truncate_chars_owned(src, 16)));
    }
    if let Some(tick) = orig.get("sim_tick").and_then(Value::as_u64) {
        out.insert("sim_tick".into(), json!(tick));
    }
    if let Some(secs) = orig
        .get("sim_seconds")
        .and_then(Value::as_f64)
        .filter(|v| v.is_finite())
    {
        out.insert("sim_seconds".into(), json!(secs));
    }
    for u64_key in [
        "history_len",
        "steps_taken",
        "matched_tick",
        "rewound_from_tick",
        "entries_removed",
    ] {
        if let Some(n) = orig.get(u64_key).and_then(Value::as_u64) {
            out.insert(u64_key.into(), json!(n));
        }
    }
    if let Some(code) = orig.get("exit_code").and_then(Value::as_i64) {
        out.insert("exit_code".into(), json!(code));
    }
    for bool_key in [
        "timed_out",
        "session_closed",
        "cleanup_uncertain",
        "authoritative",
        "truncated",
    ] {
        if let Some(b) = orig.get(bool_key).and_then(Value::as_bool) {
            out.insert(bool_key.into(), json!(b));
        }
    }
    if let Some(cm) = orig.get("condition_matched") {
        if let Some(b) = cm.as_bool() {
            out.insert("condition_matched".into(), json!(b));
        } else if cm.is_null() {
            out.insert("condition_matched".into(), Value::Null);
        }
    }
    if let Some(eo) = orig.get("export_outcome").and_then(Value::as_str) {
        out.insert("export_outcome".into(), json!(truncate_chars_owned(eo, 32)));
    }
    out.insert("context_truncated".into(), json!(true));
    let mut val = Value::Object(out);

    // Opportunistically attach structured summaries in priority order while within `maximum`.
    let try_insert = |target: &mut Value, key: &str, candidate: Value| {
        target
            .as_object_mut()
            .unwrap()
            .insert(key.into(), candidate);
        if !fits(target) {
            target.as_object_mut().unwrap().remove(key);
            false
        } else {
            true
        }
    };

    if let Some(data) = orig.get("data").and_then(Value::as_object) {
        // Schema query response: preserve full data if compact enough, else compact schema metadata.
        let full_compact = compact_stage_schema_data(data, false);
        if !try_insert(&mut val, "data", full_compact) {
            let slim_compact = compact_stage_schema_data(data, true);
            if !try_insert(&mut val, "data", slim_compact)
                && let Some(sv) = data.get("schema_version").and_then(Value::as_u64)
            {
                let _ = try_insert(
                    &mut val,
                    "data",
                    json!({"schema_version": sv, "compacted": true}),
                );
            }
        }
    }
    if let Some(fr) = orig.get("film_result").and_then(Value::as_object) {
        let _ = try_insert(&mut val, "film_result", compact_stage_film_result(fr));
    }
    if let Some(img) = orig.get("snapshot_image").and_then(Value::as_object) {
        let _ = try_insert(
            &mut val,
            "snapshot_image",
            compact_stage_snapshot_image(img),
        );
    }
    // B5 / N1: Reserve validated `bookmarks_total` BEFORE optional scene
    // details so a director actor list can never displace the authoritative
    // bookmark count under tight multi-call quotas.
    if let Some(total) = orig.get("bookmarks_total").and_then(Value::as_u64) {
        let _ = try_insert(&mut val, "bookmarks_total", json!(total));
    } else if let Some(bms) = orig.get("bookmarks").and_then(Value::as_array) {
        let _ = try_insert(&mut val, "bookmarks_total", json!(bms.len()));
    }
    if let Some(scene) = orig.get("scene").and_then(Value::as_object)
        && !try_insert(
            &mut val,
            "scene",
            compact_stage_scene_director_summary(scene),
        )
    {
        let _ = try_insert(&mut val, "scene", compact_stage_scene_summary(scene));
    }
    if let Some(err) = orig.get("error").and_then(Value::as_str) {
        fit_string_field_to_budget(name, &mut val, "error", err, maximum);
    }
    if let Some(attach_err) = orig.get("snapshot_attach_error").and_then(Value::as_str) {
        fit_string_field_to_budget(name, &mut val, "snapshot_attach_error", attach_err, maximum);
    }
    if let Some(note_str) = orig.get("note").and_then(Value::as_str) {
        let _ = try_insert(&mut val, "note", json!(truncate_chars_owned(note_str, 160)));
    } else {
        let _ = try_insert(&mut val, "notice", json!(notice));
    }

    // Final hard-bound guarantee even under extreme quotas.
    for drop_key in [
        "notice",
        "note",
        "snapshot_attach_error",
        "scene",
        "bookmarks_total",
        "snapshot_image",
        "film_result",
        "data",
        "error",
        "history_len",
        "sim_seconds",
        "source",
        "authoritative",
        "truncated",
        "schema_version",
        "exit_code",
        "matched_tick",
        "rewound_from_tick",
        "entries_removed",
        "steps_taken",
        "condition_matched",
        "sim_tick",
        "timed_out",
        "session_closed",
        "op",
    ] {
        if fits(&val) {
            break;
        }
        val.as_object_mut().unwrap().remove(drop_key);
    }
    val
}

fn set_context_text(result: &mut Value, key: &str, prefix: &str, omitted: usize) {
    result["context_omitted_bytes"][key] = json!(omitted);
    result[key] = if omitted == 0 {
        json!(prefix)
    } else {
        json!(format!(
            "{prefix}\n[... {omitted} UTF-8 bytes omitted from context; tail dropped]"
        ))
    };
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::policy::memento_contract::TOOLS;

    #[test]
    fn base64_runs_are_withheld_as_markers_and_the_rest_of_the_slice_stays() {
        // A PNG's base64, with the `+` and `/` that binary data brings.
        let png = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mNk+M9QDwADhgGAWjR9awAAAABJRU5ErkJggg==";
        let base64 = |n: usize| png.repeat(n);
        let result =
            |content: String| json!({"content": content, "offset_bytes": 0, "truncated": true});
        // A gallery page: the markup stays, each image becomes a marker.
        let page = format!(
            "<figure><img src=\"data:image/png;base64,{}\"><figcaption>Voronoi</figcaption></figure>\n<figure><img src=\"data:image/png;base64,{}\"><figcaption>Mandelbrot</figcaption></figure>\n",
            base64(30),
            base64(40)
        );
        let kept = withhold_base64(result(page.clone()));
        let shown = kept["content"].as_str().unwrap();
        assert_eq!(
            shown,
            format!(
                "<figure><img src=\"data:image/png;base64,[… {} bytes of base64 withheld …]\"><figcaption>Voronoi</figcaption></figure>\n<figure><img src=\"data:image/png;base64,[… {} bytes of base64 withheld …]\"><figcaption>Mandelbrot</figcaption></figure>\n",
                png.len() * 30,
                png.len() * 40
            )
        );
        assert_eq!(kept["base64"]["withheld_bytes"], png.len() * 70);
        assert_eq!(kept["base64"]["slice_bytes"], page.len());
        assert_eq!(kept["base64"]["note"], BASE64_NOTE);
        assert_eq!(kept["offset_bytes"], 0);
        assert_eq!(kept["truncated"], true);
        // Markup beyond a tenth of the slice changes nothing.
        let heavy = format!(
            "{}{}",
            "<div class=\"card\">caption text</div>\n".repeat(50),
            base64(160)
        );
        assert!(withhold_base64(result(heavy)).get("base64").is_some());
        // Under a kilobyte of base64, nothing is withheld: prose with a long
        // token, or a short file.
        let prose = format!(
            "{} {}\n",
            "The quick brown fox jumps over the lazy dog.".repeat(40),
            base64(2)
        );
        assert_eq!(withhold_base64(result(prose.clone()))["content"], prose);
        let short = base64(10);
        assert!(short.len() < BASE64_GUARD_BYTES);
        assert_eq!(withhold_base64(result(short.clone()))["content"], short);
        // Base64 in lines of 76 is withheld, and a line without a symbol with
        // it, since another line has one; a short last line stays.
        let body = base64(40);
        let chunks: Vec<&str> = body
            .as_bytes()
            .chunks(76)
            .map(|c| std::str::from_utf8(c).unwrap())
            .collect();
        let lines = format!("{}\n{}\n", chunks.join("\n"), "A".repeat(76));
        let cut = withhold_base64(result(lines.clone()));
        assert!(!cut["content"].as_str().unwrap().contains(&"A".repeat(76)));
        let long: usize = chunks.iter().map(|c| c.len()).filter(|n| *n >= 64).sum();
        assert_eq!(cut["base64"]["withheld_bytes"], long + 76);
        // Hex digests, nucleotides, digits and short base64 fields stay.
        let digests =
            "9f86d081884c7d659a2feaa0c55ad015a3bf4f1b2b0b822cd15d6c15b0f00a08  file\n".repeat(20);
        assert_eq!(withhold_base64(result(digests.clone()))["content"], digests);
        let fasta = format!(">seq\n{}", "ACGTACGTACGTACGTACGT".repeat(4).repeat(20));
        assert_eq!(withhold_base64(result(fasta.clone()))["content"], fasta);
        let digits =
            "3141592653589793238462643383279502884197169399375105820974944592\n".repeat(20);
        assert_eq!(withhold_base64(result(digits.clone()))["content"], digits);
        let fields = (0..40)
            .map(|i| format!("{{\"id\": {i}, \"icon\": \"{}\"}}", &base64(1)[..40]))
            .collect::<Vec<_>>()
            .join(",\n");
        assert!(fields.len() >= BASE64_GUARD_BYTES);
        assert_eq!(withhold_base64(result(fields.clone()))["content"], fields);
        // A run ending at a multibyte character ends on its boundary.
        let wide = format!("{}é{}", base64(15), base64(15));
        let cut = withhold_base64(result(wide));
        assert_eq!(
            cut["content"],
            format!(
                "[… {0} bytes of base64 withheld …]é[… {0} bytes of base64 withheld …]",
                png.len() * 15
            )
        );
        // Without a result text, nothing happens.
        assert_eq!(
            withhold_base64(json!({"error": "missing file"})),
            json!({"error": "missing file"})
        );
    }

    #[test]
    fn numeric_spelling_and_unicode_match_the_python_context_oracle() {
        let fixture: Value =
            serde_json::from_str(include_str!("../tests/fixtures/canonical.json")).unwrap();
        assert_eq!(canonical(&fixture["value"]), fixture["expected"]);
    }

    fn assert_context_excerpt(original: &Value, fitted: &Value, key: &str) {
        let before = original[key].as_str().unwrap();
        let after = fitted[key].as_str().unwrap();
        let omitted = fitted["context_omitted_bytes"][key].as_u64().unwrap() as usize;
        if omitted == 0 {
            assert_eq!(after, before);
        } else {
            let marker =
                format!("\n[... {omitted} UTF-8 bytes omitted from context; tail dropped]");
            let retained = after.strip_suffix(&marker).expect("visible tail marker");
            assert!(before.starts_with(retained));
            assert_eq!(retained.len() + omitted, before.len());
        }
    }

    #[test]
    fn fitting_keeps_complete_results_unchanged() {
        let original = json!({"exit_code":0,"stdout":"ok\n","stderr":"",
            "timed_out":false,"duration_seconds":0.001,"output_truncated":false});
        let maximum = encoded_size(&tool_message("exec", &original));
        assert_eq!(fit_tool_result("exec", original.clone(), maximum), original);
    }

    #[test]
    fn context_cut_preserves_upstream_truncation_timing_and_empty_stderr() {
        // The workshop already capped this output; its boolean cannot tell us
        // how many bytes it discarded. Our count describes only the next cut.
        let original = json!({"exit_code":0,"stdout":"x".repeat(16384),"stderr":"",
            "timed_out":false,"duration_seconds":0.001,"output_truncated":true,"evidence_log_path":"tool-7.json"});
        let fitted = fit_tool_result_with_notice(
            "exec",
            original.clone(),
            16384,
            "Tool output shortened to fit the exchange allowance.",
        );
        assert!(encoded_size(&tool_message("exec", &fitted)) <= 16384);
        assert_eq!(fitted["context_truncated"], true);
        for key in [
            "exit_code",
            "timed_out",
            "duration_seconds",
            "evidence_log_path",
            "output_truncated",
            "stderr",
        ] {
            assert_eq!(fitted[key], original[key]);
        }
        assert_context_excerpt(&original, &fitted, "stdout");
        assert_context_excerpt(&original, &fitted, "stderr");
        assert!(fitted["context_omitted_bytes"]["stdout"].as_u64().unwrap() > 0);
        assert_eq!(fitted["context_omitted_bytes"]["stderr"], 0);
    }

    #[test]
    fn stderr_diagnostics_take_priority_over_stdout() {
        let original = json!({"exit_code":1,"stdout":"x".repeat(16384),
            "stderr":"fatal: missing input\n","timed_out":false,
            "duration_seconds":0.125,"output_truncated":true});
        let fitted = fit_tool_result("exec", original.clone(), 512);
        assert!(encoded_size(&tool_message("exec", &fitted)) <= 512);
        assert_eq!(fitted["stderr"], original["stderr"]);
        assert_context_excerpt(&original, &fitted, "stderr");
        assert_context_excerpt(&original, &fitted, "stdout");
    }

    #[test]
    fn context_cut_preserves_read_slice_and_base64_provenance() {
        let original = json!({"content":format!("{}\n{}", "a+/b".repeat(1000), "é😀".repeat(1000)),
            "offset_bytes":400,"truncated":true});
        let guarded = withhold_base64(original);
        for maximum in [512, 1024] {
            let fitted = fit_tool_result("read_file", guarded.clone(), maximum);
            assert!(encoded_size(&tool_message("read_file", &fitted)) <= maximum);
            for key in ["offset_bytes", "truncated", "base64"] {
                assert_eq!(fitted[key], guarded[key]);
            }
            assert_context_excerpt(&guarded, &fitted, "content");
        }
    }

    #[test]
    fn unicode_and_nested_tool_output_keep_the_python_byte_bound() {
        assert_eq!(
            canonical(&json!({"😀": "é\u{7f}"})),
            "{\"\\ud83d\\ude00\":\"\\u00e9\\u007f\"}"
        );
        let original = json!({"stdout": "\"\\\n\0😀".repeat(1000), "stderr": "failure ".repeat(1000),
            "exit_code": 1, "timed_out": true, "duration_seconds": 30.001, "output_truncated": true});
        for maximum in (512..768).chain([1024, 12000]) {
            let fitted = fit_tool_result("exec", original.clone(), maximum);
            assert!(encoded_size(&tool_message("exec", &fitted)) <= maximum);
            assert_eq!(fitted["exit_code"], 1);
            assert_eq!(fitted["timed_out"], true);
            assert_eq!(fitted["duration_seconds"], 30.001);
            assert_eq!(fitted["output_truncated"], true);
            assert_context_excerpt(&original, &fitted, "stdout");
            assert_context_excerpt(&original, &fitted, "stderr");
        }
    }

    #[test]
    fn measured_context_requires_the_same_prefix() {
        let mut window = ContextWindow::default();
        let initial = vec![
            message("user", "Explore"),
            message("assistant", "Look around"),
        ];
        window.observe(&initial, &TOOLS, Some(100), 20, 0, "input_bytes");
        let mut current = initial.clone();
        current.push(message("tool", "Evidence"));
        assert_eq!(
            window.estimate(&current, &TOOLS),
            (
                120 + encoded_size(&json!(&current[2..])),
                "server_usage_plus_new_bytes"
            )
        );
        current[0] = message("user", "New session");
        assert_eq!(window.estimate(&current, &TOOLS).1, "input_bytes");
    }

    #[test]
    fn a_response_without_a_measurement_anchors_the_admitted_estimate() {
        let mut window = ContextWindow::default();
        let measured = vec![message("user", "Explore"), message("assistant", "Look")];
        window.observe(&measured, &TOOLS, Some(100), 20, 0, "input_bytes");
        window.calibrate(&measured, &TOOLS, Some(100));
        // A request extending the measured prefix keeps it when its response
        // brings no measurement: its tail stays counted in bytes.
        let mut extended = measured.clone();
        extended.push(message("tool", "Evidence"));
        let (admitted, basis) = window.estimate(&extended, &TOOLS);
        assert_eq!(basis, "server_usage_plus_new_bytes");
        let mut answered = extended.clone();
        answered.push(message("assistant", "Noted"));
        window.observe(&answered, &TOOLS, None, 7, admitted, basis);
        let mut next = answered.clone();
        next.push(message("tool", "More evidence"));
        assert_eq!(
            window.estimate(&next, &TOOLS),
            (
                120 + encoded_size(&json!(&next[2..])),
                "server_usage_plus_new_bytes"
            )
        );
        // A replacement matches no measured prefix and is estimated whole at
        // the calibrated rate. When its response brings no measurement, it
        // anchors that estimate, and later requests add their bytes to it.
        let replacement = vec![message("user", "Explore"), message("assistant", "Summary")];
        let (admitted, basis) = window.estimate(&replacement, &TOOLS);
        assert_eq!(basis, "calibrated_bytes");
        let mut answered = replacement.clone();
        answered.push(message("assistant", "Continuing"));
        window.observe(&answered, &TOOLS, None, 9, admitted, basis);
        let mut next = answered.clone();
        next.push(message("tool", "x".repeat(1716)));
        assert_eq!(
            window.estimate(&next, &TOOLS),
            (
                admitted + 9 + encoded_size(&json!(&next[3..])),
                "calibrated_prefix_plus_new_bytes"
            )
        );
        // The anchor moves forward with each unmeasured response, and a
        // measured one restores the server basis.
        let (admitted, basis) = window.estimate(&next, &TOOLS);
        let mut answered = next.clone();
        answered.push(message("assistant", "Still going"));
        window.observe(&answered, &TOOLS, None, 4, admitted, basis);
        let mut after = answered.clone();
        after.push(message("tool", "y".repeat(500)));
        assert_eq!(
            window.estimate(&after, &TOOLS),
            (
                admitted + 4 + encoded_size(&json!(&after[5..])),
                "calibrated_prefix_plus_new_bytes"
            )
        );
        let (admitted, basis) = window.estimate(&after, &TOOLS);
        let mut answered = after.clone();
        answered.push(message("assistant", "Measured"));
        window.observe(&answered, &TOOLS, Some(900), 3, admitted, basis);
        let mut last = answered.clone();
        last.push(message("tool", "z"));
        assert_eq!(
            window.estimate(&last, &TOOLS),
            (
                903 + encoded_size(&json!(&last[7..])),
                "server_usage_plus_new_bytes"
            )
        );
    }

    #[test]
    fn denser_content_is_underestimated_until_the_server_measures_it() {
        let mut window = ContextWindow::default();
        let prose = vec![message("user", "words ".repeat(800))];
        let bytes = encoded_size(&json!({"messages": prose, "tools": &*TOOLS}));
        // Prose at five bytes per token.
        window.calibrate(&prose, &TOOLS, Some(bytes / 5));
        // A base64 dump at two bytes per token is estimated at three tokens
        // per ten bytes, below its real five per ten, until it is measured.
        let dense_bytes = 10_000;
        let real = dense_bytes / 2;
        let (estimate, basis) = calibrated_tokens(dense_bytes, window.calibration());
        assert_eq!(
            (estimate, basis),
            ((dense_bytes * 3).div_ceil(10), "calibrated_bytes")
        );
        assert!(estimate < real);
        // The server measures such a prompt; the densest measurement wins and
        // later estimates cover it, at three tokens per four bytes.
        let dense = vec![message("tool", "A".repeat(10_000))];
        let dense_total = encoded_size(&json!({"messages": dense, "tools": &*TOOLS}));
        window.calibrate(&dense, &TOOLS, Some(dense_total / 2));
        assert_eq!(
            window.calibration(),
            Some(Calibration {
                tokens: dense_total / 2,
                bytes: dense_total
            })
        );
        let (after, _) = calibrated_tokens(dense_bytes, window.calibration());
        assert_eq!(after, (dense_bytes * 3).div_ceil(4));
        assert!(after >= real && after < dense_bytes);
        // A later sparse prompt does not loosen it.
        window.calibrate(&prose, &TOOLS, Some(bytes / 5));
        assert_eq!(window.calibration().unwrap().bytes, dense_total);
    }

    #[test]
    fn calibration_keeps_the_densest_measurement_and_never_exceeds_bytes() {
        let mut window = ContextWindow::default();
        let messages = vec![message("user", "x".repeat(4000))];
        assert_eq!(
            calibrated_tokens(900, window.calibration()),
            (900, "input_bytes")
        );
        // Four bytes per token, then a denser prompt at two, then a sparser one
        // that must not replace it.
        let bytes = encoded_size(&json!({"messages": messages, "tools": &*TOOLS}));
        window.calibrate(&messages, &TOOLS, Some(bytes / 4));
        assert_eq!(
            window.calibration(),
            Some(Calibration {
                tokens: bytes / 4,
                bytes
            })
        );
        window.calibrate(&messages, &TOOLS, Some(bytes / 2));
        window.calibrate(&messages, &TOOLS, Some(bytes / 8));
        window.calibrate(&messages, &TOOLS, None);
        window.calibrate(&messages, &TOOLS, Some(0));
        let calibration = window.calibration().unwrap();
        assert_eq!(calibration.tokens, bytes / 2);
        // Two bytes per token, assumed half again as dense: three tokens per
        // four bytes, rounded up, and never more than one per byte.
        assert_eq!(
            calibrated_tokens(4000, Some(calibration)).0,
            (4000 * 3_u64).div_ceil(4)
        );
        assert_eq!(
            calibrated_tokens(4000, Some(calibration)).1,
            "calibrated_bytes"
        );
        assert_eq!(
            calibrated_tokens(
                10,
                Some(Calibration {
                    tokens: 10,
                    bytes: 10
                })
            ),
            (10, "calibrated_bytes")
        );
        assert_eq!(
            calibrated_tokens(
                10,
                Some(Calibration {
                    tokens: 0,
                    bytes: 10
                })
            )
            .1,
            "input_bytes"
        );
        let other = vec![message("user", "New session")];
        assert_eq!(window.estimate(&other, &TOOLS).1, "calibrated_bytes");
        assert!(
            window.estimate(&other, &TOOLS).0
                < encoded_size(&json!({"messages": other, "tools": &*TOOLS}))
        );
    }

    #[test]
    fn multimodal_images_use_declared_token_budget_and_do_not_skew_text_calibration() {
        let large_jpeg = vec![0xABu8; 45_000]; // ~60 KB base64
        let img = ImageAttachment::from_bytes(
            "image/jpeg",
            &large_jpeg,
            Some(640),
            Some(480),
            Some("front".into()),
        )
        .unwrap();
        let msg = user_message_with_images("Describe the room", std::slice::from_ref(&img));
        let raw_bytes = encoded_size(&msg);
        assert!(raw_bytes > 55_000);
        let (text_bytes, img_tokens) = context_size(&msg);
        assert!(text_bytes < 500);
        assert_eq!(img_tokens, 1024);

        let mut window = ContextWindow::default();
        let text_only = vec![message("user", "Hello world ".repeat(40))];
        let text_only_bytes = encoded_size(&json!({"messages": text_only, "tools": []}));
        window.calibrate(&text_only, &[], Some(text_only_bytes / 4));
        let before = window.calibration();
        // Image-bearing prompt must not overwrite text calibration.
        window.calibrate(std::slice::from_ref(&msg), &[], Some(2500));
        assert_eq!(window.calibration(), before);
        let (est, basis) = window.estimate(std::slice::from_ref(&msg), &[]);
        assert_eq!(basis, "calibrated_bytes");
        assert!((1024..2000).contains(&est));
    }

    #[test]
    fn stage_session_quota_aware_fitting_preserves_status_schema_and_sanitizes_malformed_fields() {
        // 1. Bulky successful step payload already partially compacted by workspace
        //    (`bookmarks_total: 64` with 8 kept bookmarks, `condition_matched: false`,
        //    `steps_taken: 900`) under an 8-call batch quota (1024 B).
        let state_resp = json!({
            "schema_version": 1,
            "ok": true,
            "op": "step",
            "source": "live",
            "sim_tick": 180,
            "sim_seconds": 3.0,
            "condition_matched": false,
            "steps_taken": 900,
            "history_len": 25,
            "bookmarks_total": 64,
            "bookmarks_omitted": 56,
            "history": (0..25).map(|i| json!({"tick": i * 6, "label": format!("step({i})")})).collect::<Vec<_>>(),
            "bookmarks": (0..8).map(|i| json!({"name": format!("bm-{i}"), "sim_tick": i * 10})).collect::<Vec<_>>(),
            "scene": {
                "scenario": "clock",
                "tick": 180,
                "phase": "active",
                "event": "duck",
                "actors": (0..10).map(|i| json!({"id": format!("actor.{i}"), "x": i, "y": i})).collect::<Vec<_>>(),
            },
        });
        assert!(tool_message_encoded_size("spacewars_stage_session", &state_resp) > 1024);
        let fitted = fit_tool_result_with_notice(
            "spacewars_stage_session",
            state_resp,
            1024,
            "Tool output shortened to fit the exchange allowance.",
        );
        assert!(
            tool_message_encoded_size("spacewars_stage_session", &fitted) <= 1024,
            "fitted state exceeded 1024 B: {}",
            tool_message_encoded_size("spacewars_stage_session", &fitted)
        );
        assert_eq!(fitted["ok"], true);
        assert_eq!(fitted["op"], "step");
        assert_eq!(fitted["sim_tick"], 180);
        assert_eq!(fitted["condition_matched"], false);
        assert_eq!(fitted["steps_taken"], 900);
        assert_eq!(fitted["bookmarks_total"], 64);
        assert_eq!(fitted["context_truncated"], true);

        // 1b. With a 2048 B quota, actor IDs/positions & Clock bounds survive quota compaction.
        let stage_state = json!({
            "schema_version": 1,
            "ok": true,
            "op": "state",
            "source": "live",
            "sim_tick": 180,
            "sim_seconds": 3.0,
            "history": (0..80).map(|i| json!({"tick": i * 6, "label": format!("step({i})")})).collect::<Vec<_>>(),
            "scene": {
                "scenario": "clock",
                "tick": 180,
                "clock": {"time_label": "00:00", "floor_y": -32.2159, "arena_bounds": [-68.18, -32.21, 68.18, 32.21]},
                "actors": [
                    {"id": "clock.duck", "pos": [12.34, -30.85], "posture": "grounded", "facing": "left"},
                    {"id": "clock.crow:0", "pos": [-18.0, 17.6], "posture": "perched", "facing": "right"}
                ]
            }
        });
        assert!(tool_message_encoded_size("spacewars_stage_session", &stage_state) > 2048);
        let fitted_2k = fit_tool_result_with_notice(
            "spacewars_stage_session",
            stage_state,
            2048,
            "Tool output shortened to fit the exchange allowance.",
        );
        assert!(tool_message_encoded_size("spacewars_stage_session", &fitted_2k) <= 2048);
        assert_eq!(fitted_2k["scene"]["actors"][0]["id"], "clock.duck");
        assert_eq!(fitted_2k["scene"]["actors"][0]["pos"], json!([12.3, -30.9]));
        assert_eq!(fitted_2k["scene"]["clock"]["floor_y"], json!(-32.2));

        // 1c. B2: Repeated compaction preserves prior `actors_omitted` and `actor_count`.
        let pre_trimmed = json!({
            "schema_version": 1,
            "ok": true,
            "op": "state",
            "sim_tick": 240,
            "history": (0..80).map(|i| json!({"tick": i, "label": "step"})).collect::<Vec<_>>(),
            "scene": {
                "scenario": "clock",
                "tick": 240,
                "actors": (0..16).map(|i| json!({"id": format!("clock.actor:{i}"), "pos": [i as f64, 0.0], "posture": "grounded"})).collect::<Vec<_>>(),
                "actors_omitted": 4,
            }
        });
        let fitted_4call = fit_tool_result_with_notice(
            "spacewars_stage_session",
            pre_trimmed.clone(),
            2048,
            "Tool output shortened to fit the exchange allowance.",
        );
        assert!(tool_message_encoded_size("spacewars_stage_session", &fitted_4call) <= 2048);
        assert_eq!(
            fitted_4call["scene"]["actors"].as_array().unwrap().len(),
            12
        );
        assert_eq!(fitted_4call["scene"]["actors_omitted"], 8);

        let fitted_8call = fit_tool_result_with_notice(
            "spacewars_stage_session",
            pre_trimmed,
            1024,
            "Tool output shortened to fit the exchange allowance.",
        );
        assert!(tool_message_encoded_size("spacewars_stage_session", &fitted_8call) <= 1024);
        assert_eq!(fitted_8call["scene"]["actor_count"], 20);

        let stub_scene = json!({
            "schema_version": 1,
            "ok": true,
            "op": "state",
            "sim_tick": 240,
            "history": (0..80).map(|i| json!({"tick": i, "label": "step"})).collect::<Vec<_>>(),
            "scene": {"scenario": "clock", "tick": 240, "actor_count": 20, "compacted": true}
        });
        let fitted_stub = fit_tool_result_with_notice(
            "spacewars_stage_session",
            stub_scene,
            2048,
            "Tool output shortened to fit the exchange allowance.",
        );
        assert_eq!(fitted_stub["scene"]["actor_count"], 20);

        // 1d. N1: `bookmarks_total` is never displaced by director scene details under 1024 B.
        let crowded_bookmarks = json!({
            "schema_version": 1,
            "ok": true,
            "op": "state",
            "sim_tick": 300,
            "bookmarks_total": 64,
            "history": (0..80).map(|i| json!({"tick": i, "label": "step"})).collect::<Vec<_>>(),
            "scene": {
                "scenario": "clock",
                "tick": 300,
                "clock": {"time_label": "00:00", "floor_y": -32.2, "arena_bounds": [-68.2, -32.2, 68.2, 32.2]},
                "actors": (0..5).map(|i| json!({
                    "id": format!("clock.crow:{i}"),
                    "pos": [i as f64 * 10.0, 17.6],
                    "posture": "perched",
                    "facing": "right",
                    "lease": {"directive": "perch", "status": "active"}
                })).collect::<Vec<_>>()
            }
        });
        let fitted_bm = fit_tool_result_with_notice(
            "spacewars_stage_session",
            crowded_bookmarks,
            1024,
            "Tool output shortened to fit the exchange allowance.",
        );
        assert!(tool_message_encoded_size("spacewars_stage_session", &fitted_bm) <= 1024);
        assert_eq!(fitted_bm["bookmarks_total"], 64);

        // 1e. N2: Malformed coordinates (overflowing 1e308, wrong-length pos/bounds) are dropped.
        let malformed_scene = json!({
            "schema_version": 1,
            "ok": true,
            "op": "state",
            "sim_tick": 12,
            "history": (0..80).map(|i| json!({"tick": i, "label": "step"})).collect::<Vec<_>>(),
            "scene": {
                "scenario": "clock",
                "tick": 12,
                "clock": {"floor_y": 1e308, "arena_bounds": [-1.0, -2.0, 3.0]},
                "actors": [
                    {"id": {"bad": 1}, "pos": [1e308, 0.0], "posture": 123},
                    {"id": "clock.duck", "pos": [1.0], "posture": "grounded"}
                ]
            }
        });
        let fitted_mal = fit_tool_result_with_notice(
            "spacewars_stage_session",
            malformed_scene,
            2048,
            "Tool output shortened to fit the exchange allowance.",
        );
        assert!(fitted_mal["scene"]["clock"].is_null());
        assert!(fitted_mal["scene"]["actors"][0].get("id").is_none());
        assert!(fitted_mal["scene"]["actors"][0].get("pos").is_none());
        assert!(fitted_mal["scene"]["actors"][1].get("pos").is_none());

        // 2. Oversized schema payload under 1-call (8192 B) and 2-call (4096 B) quotas.
        let schema_resp = json!({
            "ok": true,
            "exit_code": 0,
            "data": {
                "schema_version": 1,
                "directives": ["go_to", "hold", "perch"],
                "emotes": ["hop", "flap"],
                "director_targets": ["{ kind: \"floor\", x }", "{ kind: \"self\" }"],
                "operations": {
                    "start": {"description": "x".repeat(3000)},
                    "step": {"description": "y".repeat(3000)},
                    "rewind": {"description": "z".repeat(3000)},
                },
                "playtime_constraints": {
                    "disallowed_fields": ["request_id", "finish.output"],
                    "empty_ops_disallow_extra_fields": ["close", "state", "snapshot"],
                    "lifecycle": "Managed by Playtime.",
                }
            }
        });
        assert!(tool_message_encoded_size("spacewars_stage_session", &schema_resp) > 8192);
        for quota in [8192u64, 4096u64] {
            let fitted = fit_tool_result_with_notice(
                "spacewars_stage_session",
                schema_resp.clone(),
                quota,
                "Tool output shortened to fit the exchange allowance.",
            );
            assert!(
                tool_message_encoded_size("spacewars_stage_session", &fitted) <= quota,
                "fitted schema exceeded {quota} B"
            );
            assert_eq!(fitted["ok"], true);
            assert_eq!(fitted["data"]["schema_version"], 1);
            assert!(fitted["data"]["playtime_constraints"].is_object());
            assert_eq!(
                fitted["data"]["directives"],
                json!(["go_to", "hold", "perch"])
            );
            assert_eq!(fitted["data"]["emotes"], json!(["hop", "flap"]));
            assert_eq!(
                fitted["data"]["director_targets"].as_array().unwrap().len(),
                2
            );
        }

        // 3. Malformed payload with a 3,000-character string `sim_tick` and Unicode error.
        let malformed = json!({
            "ok": false,
            "op": "finish",
            "sim_tick": "T".repeat(3000),
            "export_outcome": "uncertain",
            "cleanup_uncertain": true,
            "session_closed": true,
            "error": "é".repeat(400),
        });
        let fitted = fit_tool_result_with_notice(
            "spacewars_stage_session",
            malformed,
            960,
            "Tool output shortened to fit the exchange allowance.",
        );
        assert!(
            tool_message_encoded_size("spacewars_stage_session", &fitted) <= 960,
            "malformed stage error exceeded 960 B: {}",
            tool_message_encoded_size("spacewars_stage_session", &fitted)
        );
        assert_eq!(fitted["ok"], false);
        assert_eq!(fitted["op"], "finish");
        assert_eq!(fitted["export_outcome"], "uncertain");
        assert_eq!(fitted["cleanup_uncertain"], true);
        assert!(fitted.get("sim_tick").is_none());
    }

    #[test]
    fn live_scene_and_pending_confirmation_fitting_preserves_outcomes_and_actor_detail() {
        // B2a: Oversized `spacewars_scene_wait(any)` under 2,048 B quota retains
        // `matched_index`, `matched_name`, and actor `detail` (N4).
        let wait_resp = json!({
            "ok": true,
            "data": {
                "schema_version": 1,
                "matched_index": 2,
                "matched_name": "duck_human_takeover",
                "matched_description": "actor=clock.duck, human-takeover",
                "elapsed_ms": 345,
                "state": {
                    "scenario": "clock",
                    "scenario_revision": 4,
                    "tick": 880,
                    "actors": (0..10).map(|i| json!({
                        "id": format!("clock.tank:{i}"),
                        "posture": "aiming",
                        "facing": "right",
                        "brain": "scripted",
                        "detail": "reload=0.4s turret=+25deg",
                        "pos": [-20.0 + i as f64, -32.0],
                        "vel": [0.12345678, -0.98765432],
                        "lease": {
                            "lease_id": 10 + i,
                            "directive": "engage",
                            "target": "actor(clock.duck)",
                            "status": "active",
                            "remaining_ms": 4200
                        }
                    })).collect::<Vec<_>>()
                }
            }
        });
        assert!(tool_message_encoded_size("spacewars_scene_wait", &wait_resp) > 2048);
        let fitted_wait = fit_tool_result_with_notice(
            "spacewars_scene_wait",
            wait_resp,
            2048,
            "Tool output shortened to fit the exchange allowance.",
        );
        assert!(tool_message_encoded_size("spacewars_scene_wait", &fitted_wait) <= 2048);
        assert_eq!(fitted_wait["ok"], true);
        assert_eq!(fitted_wait["data"]["matched_index"], 2);
        assert_eq!(fitted_wait["data"]["matched_name"], "duck_human_takeover");
        assert_eq!(
            fitted_wait["data"]["state"]["actors"][0]["detail"],
            "reload=0.4s turret=+25deg"
        );
        assert_eq!(
            fitted_wait["data"]["state"]["actors"][0]["lease"]["directive"],
            "engage"
        );

        // B2b: Oversized gated `spacewars_scene_cue` proposal under 4,096 B and 1,024 B
        // quotas preserves `pending_confirmation`, `tool`, `reason`, and `summary`.
        let gated_cue = json!({
            "ok": false,
            "pending_confirmation": true,
            "vetoed": true,
            "category": "app_control",
            "reason": "app_control_disabled",
            "tool": "spacewars_scene_cue",
            "summary": "Apply live scene cue (7 beats: say, say, say...) [INTERRUPT SPEECH]",
            "cli_program": "spacewars-cli",
            "cli_args": ["scene", "cue", "--json", "--json-input", "x".repeat(5000)],
            "display_command": format!("spacewars-cli scene cue --json-input {}", "x".repeat(5000)),
            "args": {"cue": {"beats": (0..7).map(|_| json!({"type": "say", "actor": "clock.duck", "text": "a".repeat(120)})).collect::<Vec<_>>()}}
        });
        assert!(tool_message_encoded_size("spacewars_scene_cue", &gated_cue) > 4096);
        for quota in [4096u64, 1024u64] {
            let fitted = fit_tool_result_with_notice(
                "spacewars_scene_cue",
                gated_cue.clone(),
                quota,
                "Tool output shortened to fit the exchange allowance.",
            );
            assert!(tool_message_encoded_size("spacewars_scene_cue", &fitted) <= quota);
            assert_eq!(fitted["ok"], false);
            assert_eq!(fitted["pending_confirmation"], true);
            assert_eq!(fitted["tool"], "spacewars_scene_cue");
            assert_eq!(fitted["reason"], "app_control_disabled");
            assert!(
                fitted["summary"]
                    .as_str()
                    .is_some_and(|s| s.contains("INTERRUPT SPEECH"))
            );
        }

        // N4: `spacewars_stage_session` engine-side director summary also preserves `detail`.
        let stage_tank = json!({
            "ok": true,
            "op": "state",
            "sim_tick": 120,
            "history": (0..80).map(|i| json!({"tick": i, "label": "step"})).collect::<Vec<_>>(),
            "scene": {
                "scenario": "clock",
                "tick": 120,
                "actors": [
                    {
                        "id": "clock.tank:0",
                        "posture": "aiming",
                        "facing": "right",
                        "brain": "scripted",
                        "detail": "reload=0.4s turret=+25deg",
                        "pos": [-20.0, -32.0]
                    }
                ]
            }
        });
        let fitted_stage = fit_tool_result_with_notice(
            "spacewars_stage_session",
            stage_tank,
            2048,
            "Tool output shortened to fit the exchange allowance.",
        );
        assert!(tool_message_encoded_size("spacewars_stage_session", &fitted_stage) <= 2048);
        assert_eq!(
            fitted_stage["scene"]["actors"][0]["detail"],
            "reload=0.4s turret=+25deg"
        );
    }
}
