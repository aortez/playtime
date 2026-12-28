//! Bounded multimodal image attachments shared across engine, compaction, and
//! transport adapters. Plain string message content remains unchanged for all
//! text-only conversations and archives.

use playtime_core::InvalidValue;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

/// Maximum decoded byte size of one image attachment (1 MiB).
pub const MAX_IMAGE_BYTES: usize = 1024 * 1024;
/// Maximum RFC 4648 base64 length matching [`MAX_IMAGE_BYTES`].
pub const MAX_IMAGE_BASE64_BYTES: usize = MAX_IMAGE_BYTES.div_ceil(3) * 4;
/// Maximum image attachments carried on a single user or tool message.
pub const MAX_IMAGES_PER_MESSAGE: usize = 4;
/// Conservative default prompt token allowance per attached image when the
/// caller does not supply an explicit model-calibrated bound.
pub const DEFAULT_IMAGE_TOKEN_BUDGET: u64 = 1024;
/// Maximum pixel area covered by [`DEFAULT_IMAGE_TOKEN_BUDGET`]. Includes both
/// 4:3 VGA (`640x480`), 16:9 wide frames (`768x432`), and `560x560` plots while
/// reserving the higher tier for larger high-resolution map sheets.
const STANDARD_IMAGE_MAX_PIXELS: u64 = 768 * 480;
/// Upper bound on any single image's declared token budget.
pub const MAX_IMAGE_TOKEN_BUDGET: u64 = 16384;
/// Maximum UTF-8 byte length of an optional human-readable image label.
pub const MAX_IMAGE_LABEL_BYTES: usize = 256;

const ALLOWED_MEDIA_TYPES: [&str; 3] = ["image/jpeg", "image/png", "image/webp"];

fn default_token_budget() -> u64 {
    DEFAULT_IMAGE_TOKEN_BUDGET
}

/// One validated, content-hashed image attachment for multimodal model turns
/// and vision-capable tool results.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ImageAttachment {
    pub media_type: String,
    pub data_base64: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub width: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub height: Option<u32>,
    pub sha256: String,
    #[serde(default = "default_token_budget")]
    pub token_budget: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
}

impl ImageAttachment {
    /// Construct and validate an image attachment from raw encoded bytes
    /// (JPEG, PNG, or WebP).
    pub fn from_bytes(
        media_type: impl Into<String>,
        bytes: &[u8],
        width: Option<u32>,
        height: Option<u32>,
        label: Option<String>,
    ) -> Result<Self, InvalidValue> {
        let media_type = media_type.into();
        if !ALLOWED_MEDIA_TYPES.contains(&media_type.as_str()) {
            return Err(InvalidValue(
                "unsupported image media_type; use image/jpeg, image/png, or image/webp",
            ));
        }
        if bytes.is_empty() || bytes.len() > MAX_IMAGE_BYTES {
            return Err(InvalidValue("image attachment must be 1 byte to 1 MiB"));
        }
        let sha256 = Sha256::digest(bytes)
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect::<String>();
        let token_budget = match (width, height) {
            (Some(w), Some(h))
                if w > 0 && h > 0 && u64::from(w) * u64::from(h) <= STANDARD_IMAGE_MAX_PIXELS =>
            {
                DEFAULT_IMAGE_TOKEN_BUDGET
            }
            (Some(w), Some(h)) if w > 0 && h > 0 => 2116,
            _ => DEFAULT_IMAGE_TOKEN_BUDGET,
        };
        let attachment = Self {
            media_type,
            data_base64: base64_encode(bytes),
            width,
            height,
            sha256,
            token_budget,
            label,
        };
        attachment.validate()?;
        Ok(attachment)
    }

    /// Override the conservative per-image token allowance.
    pub fn with_token_budget(mut self, tokens: u64) -> Result<Self, InvalidValue> {
        self.token_budget = tokens;
        self.validate()?;
        Ok(self)
    }

    pub fn validate(&self) -> Result<(), InvalidValue> {
        if !ALLOWED_MEDIA_TYPES.contains(&self.media_type.as_str()) {
            return Err(InvalidValue(
                "unsupported image media_type; use image/jpeg, image/png, or image/webp",
            ));
        }
        if self.data_base64.is_empty()
            || self.data_base64.len() > MAX_IMAGE_BASE64_BYTES
            || !is_valid_base64(&self.data_base64)
        {
            return Err(InvalidValue("invalid or oversized base64 image payload"));
        }
        if self.sha256.len() != 64
            || !self
                .sha256
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
        {
            return Err(InvalidValue("image attachment requires 64-hex sha256"));
        }
        if self.token_budget == 0 || self.token_budget > MAX_IMAGE_TOKEN_BUDGET {
            return Err(InvalidValue("image token_budget must be within 1..=16384"));
        }
        if self.width == Some(0) || self.height == Some(0) {
            return Err(InvalidValue("image dimensions must be positive when set"));
        }
        if self
            .label
            .as_ref()
            .is_some_and(|l| l.len() > MAX_IMAGE_LABEL_BYTES)
        {
            return Err(InvalidValue("image label exceeds 256 bytes"));
        }
        Ok(())
    }

    /// Normalized content part stored inside a multimodal message's `content` array.
    pub fn to_content_part(&self) -> Value {
        let mut part = json!({
            "type": "image",
            "media_type": self.media_type,
            "data_base64": self.data_base64,
            "sha256": self.sha256,
            "token_budget": self.token_budget,
        });
        if let Some(w) = self.width {
            part["width"] = json!(w);
        }
        if let Some(h) = self.height {
            part["height"] = json!(h);
        }
        if let Some(label) = &self.label {
            part["label"] = json!(label);
        }
        part
    }

    /// Compact metadata without raw base64, suitable for event records.
    pub fn metadata_json(&self) -> Value {
        let mut meta = json!({
            "media_type": self.media_type,
            "sha256": self.sha256,
            "token_budget": self.token_budget,
            "base64_bytes": self.data_base64.len(),
        });
        if let Some(w) = self.width {
            meta["width"] = json!(w);
        }
        if let Some(h) = self.height {
            meta["height"] = json!(h);
        }
        if let Some(label) = &self.label {
            meta["label"] = json!(label);
        }
        meta
    }
}

/// Replace raw `data_base64` image payloads inside recorded `model_request`
/// messages with `base64_bytes`, matching [`ImageAttachment::metadata_json`]
/// so multimodal conversations do not grow event logs quadratically.
pub fn redact_recorded_messages(messages: &mut Value) {
    let Some(list) = messages.as_array_mut() else {
        return;
    };
    for msg in list {
        let Some(parts) = msg.get_mut("content").and_then(Value::as_array_mut) else {
            continue;
        };
        for part in parts {
            let Some(obj) = part.as_object_mut() else {
                continue;
            };
            if obj.get("type").and_then(Value::as_str) == Some("image")
                && let Some(Value::String(raw)) = obj.remove("data_base64")
            {
                obj.insert("base64_bytes".into(), json!(raw.len()));
            }
        }
    }
}

pub fn validate_images(images: &[ImageAttachment]) -> Result<(), InvalidValue> {
    if images.len() > MAX_IMAGES_PER_MESSAGE {
        return Err(InvalidValue("message exceeds maximum image attachments"));
    }
    for image in images {
        image.validate()?;
    }
    Ok(())
}

/// Validate a normalized `content` field that may be either a plain string or
/// a bounded array of `text` and `image` parts.
pub(crate) fn valid_content(content: &Value, require_nonempty_text: bool) -> bool {
    match content {
        Value::String(text) => !require_nonempty_text || !text.trim().is_empty(),
        Value::Array(parts) => {
            if parts.is_empty() {
                return false;
            }
            let mut images = 0usize;
            let mut has_text = false;
            for part in parts {
                match part["type"].as_str() {
                    Some("text") => {
                        let Some(text) = part["text"].as_str() else {
                            return false;
                        };
                        if !text.trim().is_empty() {
                            has_text = true;
                        }
                    }
                    Some("image") => {
                        images += 1;
                        if images > MAX_IMAGES_PER_MESSAGE {
                            return false;
                        }
                        if validate_image_part(part).is_err() {
                            return false;
                        }
                    }
                    _ => return false,
                }
            }
            !require_nonempty_text || has_text
        }
        _ => false,
    }
}

fn validate_image_part(part: &Value) -> Result<(), InvalidValue> {
    let media_type = part["media_type"]
        .as_str()
        .ok_or(InvalidValue("missing image media_type"))?;
    let data_base64 = part["data_base64"]
        .as_str()
        .ok_or(InvalidValue("missing image data_base64"))?;
    let sha256 = part["sha256"]
        .as_str()
        .ok_or(InvalidValue("missing image sha256"))?;
    let token_budget = part
        .get("token_budget")
        .and_then(Value::as_u64)
        .unwrap_or(DEFAULT_IMAGE_TOKEN_BUDGET);
    let width = match part.get("width") {
        None | Some(Value::Null) => None,
        Some(v) => Some(
            u32::try_from(v.as_u64().ok_or(InvalidValue("invalid image width"))?)
                .map_err(|_| InvalidValue("invalid image width"))?,
        ),
    };
    let height = match part.get("height") {
        None | Some(Value::Null) => None,
        Some(v) => Some(
            u32::try_from(v.as_u64().ok_or(InvalidValue("invalid image height"))?)
                .map_err(|_| InvalidValue("invalid image height"))?,
        ),
    };
    let label = match part.get("label") {
        None | Some(Value::Null) => None,
        Some(v) => Some(
            v.as_str()
                .ok_or(InvalidValue("invalid image label"))?
                .to_owned(),
        ),
    };
    ImageAttachment {
        media_type: media_type.to_owned(),
        data_base64: data_base64.to_owned(),
        width,
        height,
        sha256: sha256.to_owned(),
        token_budget,
        label,
    }
    .validate()
}

/// Extract the text-only view of a message `content` field for compaction
/// transcripts and summaries, turning image parts into compact deterministic
/// markers so raw base64 is never copied into summary prompts.
pub(crate) fn render_content_for_summary(content: &Value) -> String {
    match content {
        Value::String(text) => text.clone(),
        Value::Array(parts) => {
            let mut out = String::new();
            for part in parts {
                match part["type"].as_str() {
                    Some("text") => {
                        if let Some(text) = part["text"].as_str()
                            && !text.is_empty()
                        {
                            if !out.is_empty() {
                                out.push('\n');
                            }
                            out.push_str(text);
                        }
                    }
                    Some("image") => {
                        if !out.is_empty() {
                            out.push('\n');
                        }
                        out.push_str(&format_image_marker(part));
                    }
                    _ => {}
                }
            }
            out
        }
        _ => String::new(),
    }
}

fn format_image_marker(part: &Value) -> String {
    let media_type = part["media_type"].as_str().unwrap_or("image/unknown");
    let dims = match (part["width"].as_u64(), part["height"].as_u64()) {
        (Some(w), Some(h)) => format!(" {w}x{h}"),
        _ => String::new(),
    };
    let sha = part["sha256"]
        .as_str()
        .map(|s| &s[..s.len().min(12)])
        .unwrap_or("unknown");
    let label = part["label"]
        .as_str()
        .filter(|l| !l.is_empty())
        .map(|l| format!(" label={l:?}"))
        .unwrap_or_default();
    format!("[image: {media_type}{dims} sha256={sha}{label}]")
}

/// Pure-Rust RFC 4648 base64 encoder (keeps `playtime-engine` free of extra crates).
pub fn base64_encode(input: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(input.len().div_ceil(3) * 4);
    let mut chunks = input.chunks_exact(3);
    for chunk in &mut chunks {
        let n = ((chunk[0] as u32) << 16) | ((chunk[1] as u32) << 8) | (chunk[2] as u32);
        out.push(TABLE[((n >> 18) & 63) as usize] as char);
        out.push(TABLE[((n >> 12) & 63) as usize] as char);
        out.push(TABLE[((n >> 6) & 63) as usize] as char);
        out.push(TABLE[(n & 63) as usize] as char);
    }
    match chunks.remainder() {
        [a] => {
            let n = (*a as u32) << 16;
            out.push(TABLE[((n >> 18) & 63) as usize] as char);
            out.push(TABLE[((n >> 12) & 63) as usize] as char);
            out.push('=');
            out.push('=');
        }
        [a, b] => {
            let n = ((*a as u32) << 16) | ((*b as u32) << 8);
            out.push(TABLE[((n >> 18) & 63) as usize] as char);
            out.push(TABLE[((n >> 12) & 63) as usize] as char);
            out.push(TABLE[((n >> 6) & 63) as usize] as char);
            out.push('=');
        }
        _ => {}
    }
    out
}

fn is_valid_base64(input: &str) -> bool {
    let bytes = input.as_bytes();
    if bytes.is_empty() || !bytes.len().is_multiple_of(4) {
        return false;
    }
    let pad = bytes.iter().rev().take_while(|&&b| b == b'=').count();
    if pad > 2 {
        return false;
    }
    bytes[..bytes.len() - pad]
        .iter()
        .all(|&b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'/'))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn encodes_and_validates_image_attachment_and_summary_marker() {
        let img = ImageAttachment::from_bytes(
            "image/jpeg",
            b"\xff\xd8\xff\xe0test-jpeg",
            Some(640),
            Some(480),
            Some("pan=+0deg".into()),
        )
        .unwrap();
        assert_eq!(img.token_budget, DEFAULT_IMAGE_TOKEN_BUDGET);
        let part = img.to_content_part();
        assert!(valid_content(
            &json!([{"type": "text", "text": "Look"}, part.clone()]),
            true
        ));
        let rendered = render_content_for_summary(&json!([
            {"type": "text", "text": "Captured view"},
            part
        ]));
        assert!(rendered.contains("Captured view"));
        assert!(rendered.contains("[image: image/jpeg 640x480 sha256="));
        assert!(rendered.contains("label=\"pan=+0deg\""));
        assert!(!rendered.contains(&img.data_base64));

        // 16:9 wide frames and 560x560 depth rings stay in the 1024-token tier;
        // larger map sheets use the higher 2116-token tier.
        let wide = ImageAttachment::from_bytes(
            "image/jpeg",
            b"\xff\xd8\xff\xe0wide",
            Some(768),
            Some(432),
            None,
        )
        .unwrap();
        assert_eq!(wide.token_budget, DEFAULT_IMAGE_TOKEN_BUDGET);
        let ring = ImageAttachment::from_bytes(
            "image/png",
            b"\x89PNG\r\n\x1a\nring",
            Some(560),
            Some(560),
            None,
        )
        .unwrap();
        assert_eq!(ring.token_budget, DEFAULT_IMAGE_TOKEN_BUDGET);
        let map = ImageAttachment::from_bytes(
            "image/png",
            b"\x89PNG\r\n\x1a\nmap",
            Some(1024),
            Some(800),
            None,
        )
        .unwrap();
        assert_eq!(map.token_budget, 2116);
    }

    #[test]
    fn rejects_unsupported_mime_and_oversized_images() {
        assert!(ImageAttachment::from_bytes("image/gif", b"GIF89a", None, None, None).is_err());
        assert!(ImageAttachment::from_bytes("image/png", &[], None, None, None).is_err());
        assert!(
            ImageAttachment::from_bytes(
                "image/png",
                &vec![0u8; MAX_IMAGE_BYTES + 1],
                None,
                None,
                None
            )
            .is_err()
        );
    }

    #[test]
    fn redact_recorded_messages_strips_base64_and_keeps_metadata() {
        let img = ImageAttachment::from_bytes(
            "image/png",
            b"\x89PNG\r\n\x1a\ntest-map",
            Some(1024),
            Some(800),
            Some("Mouse map".into()),
        )
        .unwrap();
        let expected_b64_len = img.data_base64.len();
        let mut msgs = json!([
            {"role": "system", "content": "You are Mouse."},
            {"role": "tool", "content": [
                {"type": "text", "text": "{\"ok\":true}"},
                img.to_content_part()
            ]}
        ]);
        redact_recorded_messages(&mut msgs);
        let part = &msgs[1]["content"][1];
        assert_eq!(part["type"], "image");
        assert!(part.get("data_base64").is_none());
        assert_eq!(part["base64_bytes"], expected_b64_len);
        assert_eq!(part["sha256"], img.sha256);
        assert_eq!(part["width"], 1024);
        assert_eq!(part["height"], 800);
        assert_eq!(part["label"], "Mouse map");
        assert_eq!(msgs[0]["content"], "You are Mouse.");
    }
}
