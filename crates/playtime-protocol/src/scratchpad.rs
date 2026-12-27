//! Shared tool schemas and path/bounds contracts for Playtime's sandboxed
//! per-session Python scratchpad (`scratch_run`, `scratch_files`).
//!
//! Pure, I/O-free contracts shared across `playtime-engine`, `playtime-chat`,
//! and downstream presets (Mouse, Devbot, analyst agents).

use serde_json::{Value, json};

pub const SCRATCH_RUN_TOOL: &str = "scratch_run";
pub const SCRATCH_FILES_TOOL: &str = "scratch_files";

pub const MAX_SCRATCH_CODE_BYTES: usize = 64 * 1024;
pub const MAX_SCRATCH_FILE_CONTENT_BYTES: usize = 128 * 1024;
pub const MAX_SCRATCH_PATH_CHARS: usize = 160;
pub const MAX_SCRATCH_PATH_DEPTH: usize = 6;
pub const MAX_SCRATCH_ARGS: usize = 16;
pub const MAX_SCRATCH_PREVIEW_IMAGES: usize = 4;
pub const DEFAULT_SCRATCH_TIMEOUT_S: f64 = 10.0;
pub const MAX_SCRATCH_TIMEOUT_S: f64 = 20.0;

/// Validate a relative path inside `/scratch` or `/in` without touching the filesystem.
/// Returns the normalized slash-separated relative path (`""` when `allow_empty` is true
/// and the caller asked for root `.` or `""`).
pub fn validate_relative_path(raw: &str, allow_empty: bool) -> Result<String, &'static str> {
    if raw.is_empty() || raw == "." {
        return if allow_empty {
            Ok(String::new())
        } else {
            Err("path must be a non-empty relative path")
        };
    }
    if raw.chars().count() > MAX_SCRATCH_PATH_CHARS {
        return Err("path exceeds 160 characters");
    }
    if raw.starts_with('/') || raw.starts_with('~') {
        return Err("path must be relative (no leading '/' or '~')");
    }
    if raw
        .bytes()
        .any(|b| b == 0 || b == b'\\' || b < 0x20 || b == 0x7f)
    {
        return Err("path contains disallowed control characters or backslash");
    }
    let segments: Vec<&str> = raw.split('/').collect();
    if segments.len() > MAX_SCRATCH_PATH_DEPTH {
        return Err("path exceeds maximum directory depth");
    }
    for seg in &segments {
        if seg.is_empty() || *seg == "." || *seg == ".." {
            return Err("path must not contain empty, '.', or '..' segments");
        }
    }
    Ok(segments.join("/"))
}

/// Canonical OpenAI-style function tool schemas for Playtime's sandboxed
/// scratchpad. Appended to any `ToolProfile` whose `ExecutionConfig::scratchpad`
/// is enabled.
pub fn scratchpad_tool_schemas() -> Vec<Value> {
    vec![
        json!({
            "type": "function",
            "function": {
                "name": SCRATCH_RUN_TOOL,
                "description": "Run sandboxed Python 3 (stdlib, PIL, numpy; no network) in session /scratch. Read-only project snapshots live in /in.",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "code": {
                            "type": "string",
                            "description": "Inline Python 3 source to run in /scratch (mutually exclusive with script)."
                        },
                        "script": {
                            "type": "string",
                            "maxLength": MAX_SCRATCH_PATH_CHARS,
                            "description": "Relative /scratch path to a saved .py script to execute."
                        },
                        "args": {
                            "type": "array",
                            "maxItems": MAX_SCRATCH_ARGS,
                            "items": { "type": "string" },
                            "description": "Optional CLI arguments exposed as sys.argv[1:]."
                        },
                        "timeout_s": {
                            "type": "number",
                            "minimum": 1,
                            "maximum": MAX_SCRATCH_TIMEOUT_S,
                            "description": "Wall-clock timeout in seconds (default 10, max 20)."
                        },
                        "preview_images": {
                            "type": "array",
                            "maxItems": MAX_SCRATCH_PREVIEW_IMAGES,
                            "items": { "type": "string" },
                            "description": "Relative /scratch PNG/JPEG paths to attach visually after the run."
                        }
                    },
                    "additionalProperties": false
                }
            }
        }),
        json!({
            "type": "function",
            "function": {
                "name": SCRATCH_FILES_TOOL,
                "description": "List, read, write, or delete files in session /scratch, or list/read read-only project snapshots in /in.",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "action": {
                            "type": "string",
                            "enum": ["list", "read", "write", "delete"]
                        },
                        "root": {
                            "type": "string",
                            "enum": ["scratch", "in"],
                            "description": "Target root directory (default 'scratch'; 'in' is read-only)."
                        },
                        "path": {
                            "type": "string",
                            "maxLength": MAX_SCRATCH_PATH_CHARS,
                            "description": "Relative file or subdirectory path inside the selected root."
                        },
                        "content": {
                            "type": "string",
                            "description": "UTF-8 file content for action='write' (max 128 KiB)."
                        }
                    },
                    "required": ["action"],
                    "additionalProperties": false
                }
            }
        }),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validates_relative_paths_strictly() {
        assert_eq!(validate_relative_path("", true).unwrap(), "");
        assert_eq!(validate_relative_path(".", true).unwrap(), "");
        assert!(validate_relative_path("", false).is_err());
        assert!(validate_relative_path(".", false).is_err());
        assert_eq!(
            validate_relative_path("art/oled.png", false).unwrap(),
            "art/oled.png"
        );
        for bad in [
            "/etc/passwd",
            "../secret",
            "a/../b",
            "a//b",
            "a/",
            "~root/x",
            "a\\b",
            "bad\nname",
            "a/b/c/d/e/f/g",
        ] {
            assert!(
                validate_relative_path(bad, false).is_err(),
                "expected reject for {bad:?}"
            );
        }
    }

    #[test]
    fn schemas_have_expected_names_and_strict_objects() {
        let schemas = scratchpad_tool_schemas();
        assert_eq!(schemas.len(), 2);
        assert_eq!(schemas[0]["function"]["name"], SCRATCH_RUN_TOOL);
        assert_eq!(schemas[1]["function"]["name"], SCRATCH_FILES_TOOL);
        for s in &schemas {
            assert_eq!(s["function"]["parameters"]["additionalProperties"], false);
        }
    }
}
