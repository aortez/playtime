//! Common response/tool schema validation, independent of conversation policy.
use serde_json::Value;

pub(crate) fn validate_call(tools: &[Value], name: &str, arguments: &Value) -> Option<String> {
    let schema = tools.iter().find(|tool| tool["function"]["name"] == name);
    let (Some(tool), Some(arguments)) = (schema, arguments.as_object()) else {
        return Some("Unknown tool or invalid arguments object".into());
    };
    if let Some(err) = validate_object(&tool["function"]["parameters"], arguments) {
        return Some(err);
    }
    match name {
        "goto" => {
            let has_x = arguments.contains_key("x_m");
            let has_y = arguments.contains_key("y_m");
            let has_dx = arguments.contains_key("dx_m");
            let has_dy = arguments.contains_key("dy_m");
            let has_lm = arguments.contains_key("landmark");
            let has_target = arguments.contains_key("target");
            if has_x != has_y || has_dx != has_dy {
                return Some("Incomplete coordinate pair for goto".into());
            }
            let targets = usize::from(has_x)
                + usize::from(has_dx)
                + usize::from(has_lm)
                + usize::from(has_target);
            if targets != 1 {
                return Some("goto requires exactly one target".into());
            }
            if has_lm
                && arguments["landmark"]
                    .as_str()
                    .is_none_or(|s| s.trim().is_empty() || s.trim().len() > 80)
            {
                return Some("Invalid landmark name for goto".into());
            }
        }
        "orbit_landmark" => {
            let has_x = arguments.contains_key("x_m");
            let has_y = arguments.contains_key("y_m");
            let has_lm = arguments.contains_key("landmark");
            if has_x != has_y {
                return Some("Incomplete coordinate pair for orbit_landmark".into());
            }
            if usize::from(has_x) + usize::from(has_lm) != 1 {
                return Some("orbit_landmark requires either landmark or (x_m, y_m)".into());
            }
            if has_lm
                && arguments["landmark"]
                    .as_str()
                    .is_none_or(|s| s.trim().is_empty() || s.trim().len() > 80)
            {
                return Some("Invalid landmark name for orbit_landmark".into());
            }
        }
        "survey_from_here" => {
            if let Some(angles) = arguments.get("angles_deg").and_then(Value::as_array) {
                if arguments.contains_key("stops") || arguments.contains_key("clockwise") {
                    return Some(
                        "survey_from_here angles_deg cannot be combined with stops or clockwise"
                            .into(),
                    );
                }
                if angles.iter().any(|v| {
                    v.as_f64()
                        .is_none_or(|a| !a.is_finite() || !(-180.0..=180.0).contains(&a))
                }) {
                    return Some(
                        "survey_from_here angles_deg entries must be finite numbers in -180..=180"
                            .into(),
                    );
                }
            }
        }
        "recall_view" => {
            if arguments.contains_key("view_id") && arguments.contains_key("landmark") {
                return Some("recall_view accepts either view_id or landmark, not both".into());
            }
            if let Some(v) = arguments.get("view_id").and_then(Value::as_str)
                && (v.trim().is_empty() || v.len() > 32)
            {
                return Some("Invalid recall_view view_id".into());
            }
            if let Some(l) = arguments.get("landmark").and_then(Value::as_str)
                && (l.trim().is_empty() || l.len() > 80)
            {
                return Some("Invalid recall_view landmark".into());
            }
        }
        "memory" => {
            let valid_slug = |s: &str| {
                (2..=48).contains(&s.len())
                    && s.bytes().all(|b| {
                        b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'_' | b'-')
                    })
            };
            match arguments.get("action").and_then(Value::as_str) {
                Some("list") => {
                    if arguments.len() > 1 {
                        return Some("memory list takes no additional arguments".into());
                    }
                }
                Some("remember") => {
                    if arguments
                        .get("key")
                        .and_then(Value::as_str)
                        .is_none_or(|s| !valid_slug(s.trim()))
                    {
                        return Some(
                            "memory remember requires lowercase slug key (2..=48 of a-z0-9_-)"
                                .into(),
                        );
                    }
                    if arguments.get("topic").and_then(Value::as_str).is_none() {
                        return Some("memory remember requires topic".into());
                    }
                    if arguments
                        .get("summary")
                        .and_then(Value::as_str)
                        .is_none_or(|s| s.trim().is_empty() || s.trim().len() > 280)
                    {
                        return Some(
                            "memory remember requires non-empty summary (<= 280 chars)".into(),
                        );
                    }
                }
                Some("forget") => {
                    if arguments
                        .get("key")
                        .and_then(Value::as_str)
                        .is_none_or(|s| !valid_slug(s.trim()))
                    {
                        return Some("memory forget requires valid slug key".into());
                    }
                    if arguments.contains_key("summary")
                        || arguments.contains_key("topic")
                        || arguments.contains_key("pinned")
                    {
                        return Some("memory forget only accepts action and key".into());
                    }
                }
                _ => return Some("Invalid memory action".into()),
            }
        }
        "set_display" => {
            let has_text_or_mood = arguments.contains_key("text")
                || arguments.contains_key("lines")
                || arguments.contains_key("mood");
            let has_bitmap_file = arguments.contains_key("bitmap_file");
            let has_bitmap_files = arguments.contains_key("bitmap_files");
            let has_bitmap = has_bitmap_file || has_bitmap_files;
            let has_oled = has_text_or_mood || has_bitmap;
            let has_led =
                arguments.contains_key("led_chassis") || arguments.contains_key("led_head");
            if !has_oled && !has_led {
                return Some(
                    "set_display requires at least one of text, lines, mood, bitmap_file, bitmap_files, led_chassis, or led_head"
                        .into(),
                );
            }
            if has_bitmap_file && has_bitmap_files {
                return Some("set_display cannot combine bitmap_file and bitmap_files".into());
            }
            if has_bitmap && has_text_or_mood {
                return Some(
                    "set_display bitmap_file/bitmap_files cannot be combined with text, lines, or mood"
                        .into(),
                );
            }
            if (arguments.contains_key("invert")
                || arguments.contains_key("fps")
                || arguments.contains_key("loop"))
                && !has_bitmap
            {
                return Some(
                    "set_display invert, fps, and loop require bitmap_file or bitmap_files".into(),
                );
            }
            if let Some(bf) = arguments.get("bitmap_file").and_then(Value::as_str)
                && let Err(err) = playtime_protocol::scratchpad::validate_relative_path(bf, false)
            {
                return Some(format!("Invalid set_display bitmap_file: {err}"));
            }
            if let Some(files) = arguments.get("bitmap_files").and_then(Value::as_array) {
                for item in files {
                    let Some(p) = item.as_str() else {
                        return Some("Invalid set_display bitmap_files entry".into());
                    };
                    if let Err(err) =
                        playtime_protocol::scratchpad::validate_relative_path(p, false)
                    {
                        return Some(format!("Invalid set_display bitmap_files path: {err}"));
                    }
                }
            }
            if let Some(t) = arguments.get("text").and_then(Value::as_str)
                && t.chars().count() > 84
            {
                return Some("set_display text exceeds 84 characters".into());
            }
            if let Some(lines) = arguments.get("lines").and_then(Value::as_array)
                && lines
                    .iter()
                    .any(|v| v.as_str().is_none_or(|s| s.chars().count() > 20))
            {
                return Some("set_display lines entries must be <= 20 characters".into());
            }
        }
        "power_off" => {
            if let Some(reason) = arguments.get("reason") {
                let Some(s) = reason.as_str() else {
                    return Some("power_off reason must be a string".into());
                };
                if s.chars().count() > 120 || s.chars().any(char::is_control) {
                    return Some("power_off reason must be <= 120 printable characters".into());
                }
            }
        }
        "scratch_run" => {
            use playtime_protocol::scratchpad::{MAX_SCRATCH_CODE_BYTES, validate_relative_path};
            let has_code = arguments.contains_key("code");
            let has_script = arguments.contains_key("script");
            if has_code == has_script {
                return Some("scratch_run requires exactly one of code or script".into());
            }
            if let Some(code) = arguments.get("code").and_then(Value::as_str) {
                if code.trim().is_empty() {
                    return Some("scratch_run code must be non-empty".into());
                }
                if code.len() > MAX_SCRATCH_CODE_BYTES {
                    return Some("scratch_run code exceeds 64 KiB".into());
                }
            }
            if let Some(script) = arguments.get("script").and_then(Value::as_str)
                && let Err(err) = validate_relative_path(script, false)
            {
                return Some(format!("Invalid scratch_run script: {err}"));
            }
            if let Some(images) = arguments.get("preview_images").and_then(Value::as_array) {
                for item in images {
                    let Some(path) = item.as_str() else {
                        return Some("Invalid preview_images entry".into());
                    };
                    if let Err(err) = validate_relative_path(path, false) {
                        return Some(format!("Invalid preview_images path: {err}"));
                    }
                }
            }
        }
        "scratch_files" => {
            use playtime_protocol::scratchpad::{
                MAX_SCRATCH_FILE_CONTENT_BYTES, validate_relative_path,
            };
            let root = arguments
                .get("root")
                .and_then(Value::as_str)
                .unwrap_or("scratch");
            let path = arguments.get("path").and_then(Value::as_str);
            match arguments.get("action").and_then(Value::as_str) {
                Some("list") => {
                    if arguments.contains_key("content") {
                        return Some("scratch_files list does not accept content".into());
                    }
                    if let Some(p) = path
                        && let Err(err) = validate_relative_path(p, true)
                    {
                        return Some(format!("Invalid scratch_files path: {err}"));
                    }
                }
                Some("read") => {
                    if arguments.contains_key("content") {
                        return Some("scratch_files read does not accept content".into());
                    }
                    let Some(p) = path else {
                        return Some("scratch_files read requires path".into());
                    };
                    if let Err(err) = validate_relative_path(p, false) {
                        return Some(format!("Invalid scratch_files path: {err}"));
                    }
                }
                Some("write") => {
                    if root == "in" {
                        return Some("scratch_files root='in' is read-only".into());
                    }
                    let Some(p) = path else {
                        return Some("scratch_files write requires path".into());
                    };
                    if let Err(err) = validate_relative_path(p, false) {
                        return Some(format!("Invalid scratch_files path: {err}"));
                    }
                    let Some(content) = arguments.get("content").and_then(Value::as_str) else {
                        return Some("scratch_files write requires content".into());
                    };
                    if content.len() > MAX_SCRATCH_FILE_CONTENT_BYTES {
                        return Some("scratch_files content exceeds 128 KiB".into());
                    }
                }
                Some("delete") => {
                    if root == "in" {
                        return Some("scratch_files root='in' is read-only".into());
                    }
                    if arguments.contains_key("content") {
                        return Some("scratch_files delete does not accept content".into());
                    }
                    let Some(p) = path else {
                        return Some("scratch_files delete requires path".into());
                    };
                    if let Err(err) = validate_relative_path(p, false) {
                        return Some(format!("Invalid scratch_files path: {err}"));
                    }
                }
                _ => return Some("Invalid scratch_files action".into()),
            }
        }
        _ => {}
    }
    None
}

fn validate_object(schema: &Value, arguments: &serde_json::Map<String, Value>) -> Option<String> {
    let Some(properties) = schema["properties"].as_object() else {
        return Some("Missing object schema".into());
    };
    if arguments.keys().any(|key| !properties.contains_key(key))
        || schema
            .get("required")
            .and_then(Value::as_array)
            .is_some_and(|req| {
                req.iter()
                    .any(|key| !arguments.contains_key(key.as_str().unwrap()))
            })
    {
        return Some("Unexpected or missing tool arguments".into());
    }
    for (key, value) in arguments {
        let property = &properties[key];
        let valid = match property["type"].as_str().unwrap() {
            "string" => value.is_string(),
            "boolean" => value.is_boolean(),
            "integer" => value.is_i64() || value.is_u64(),
            "number" => value.is_number(),
            "array" => value.as_array().is_some_and(|items| {
                let count = items.len() as u64;
                if property["minItems"].as_u64().is_some_and(|min| count < min)
                    || property["maxItems"].as_u64().is_some_and(|max| count > max)
                {
                    return false;
                }
                property
                    .get("items")
                    .and_then(|item| item.get("type"))
                    .and_then(Value::as_str)
                    .is_none_or(|kind| match kind {
                        "string" => items.iter().all(Value::is_string),
                        "boolean" => items.iter().all(Value::is_boolean),
                        "integer" => items.iter().all(|v| v.is_i64() || v.is_u64()),
                        "number" => items.iter().all(Value::is_number),
                        "object" => items.iter().all(|item| {
                            item.as_object().is_some_and(|object| {
                                validate_object(&property["items"], object).is_none()
                            })
                        }),
                        _ => false,
                    })
            }),
            _ => false,
        };
        if !valid {
            return Some(format!("Invalid type for {key}"));
        }
        if matches!(property["type"].as_str(), Some("integer" | "number"))
            && let Some(num) = value.as_f64()
            && (!num.is_finite()
                || property["minimum"].as_f64().is_some_and(|min| num < min)
                || property["maximum"].as_f64().is_some_and(|max| num > max))
        {
            return Some(format!("Out-of-range value for {key}"));
        }
        if let Some(allowed) = property.get("enum").and_then(Value::as_array)
            && !allowed.contains(value)
        {
            return Some(format!("Invalid value for {key}"));
        }
    }
    None
}

pub(crate) fn valid_message(message: &Value) -> bool {
    message.is_object()
        && message["role"] == "assistant"
        && ["content", "thinking"]
            .iter()
            .all(|key| message.get(key).is_none_or(Value::is_string))
        && message.get("tool_calls").is_none_or(Value::is_array)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::execution::ToolProfile;
    use serde_json::json;

    #[test]
    fn mouse_paths_require_one_to_twelve_complete_numeric_points() {
        let tools = ToolProfile::MouseV1.tools(false);
        let accepts = |points: Value| {
            validate_call(&tools, "move_path", &json!({"waypoints": points})).is_none()
        };
        // This proposal from the simulated Glimmer trial was incorrectly
        // rejected by the controller before the rover could check clearance.
        let first = json!({"dx_m":0.2, "dy_m":-0.35});
        assert!(accepts(json!([first, {"dx_m":0.9,"dy_m":-0.35}])));
        assert!(accepts(json!(vec![first.clone(); 12])));
        assert!(!accepts(json!(vec![first.clone(); 13])));
        assert!(!accepts(json!([])));
        assert!(!accepts(json!([first, null])));
        assert!(!accepts(json!([{"dx_m":0.3}])));
        assert!(!accepts(json!([{"dx_m":"0.3","dy_m":0.1}])));
        assert!(!accepts(json!([{"dx_m":0.3,"dy_m":0.1,"speed":1}])));

        // New Pi-side clearance planner and orbit tools validate cleanly.
        assert!(
            validate_call(
                &tools,
                "goto",
                &json!({"landmark":"bottle","standoff_m":0.35,"dry_run":true})
            )
            .is_none()
        );
        assert!(
            validate_call(
                &tools,
                "goto",
                &json!({"x_m":0.5,"y_m":0.8,"replan_on_veto":false})
            )
            .is_none()
        );
        assert!(
            validate_call(
                &tools,
                "goto",
                &json!({"target":"start","follow_trail":true,"max_legs":4,"dry_run":true})
            )
            .is_none()
        );
        assert!(validate_call(&tools, "goto", &json!({"target":"start","landmark":"a"})).is_some());
        assert!(validate_call(&tools, "goto", &json!({"x_m":"bad"})).is_some());
        assert!(validate_call(&tools, "get_vitals", &json!({})).is_none());
        assert!(validate_call(&tools, "get_vitals", &json!({"include_terrain": true})).is_none());
        assert!(validate_call(&tools, "get_vitals", &json!({"include_terrain": "yes"})).is_some());
        assert!(validate_call(&tools, "get_vitals", &json!({"extra": 1})).is_some());
        assert!(validate_call(&tools, "goto", &json!({"unknown_key":1})).is_some());
        assert!(validate_call(&tools, "goto", &json!({})).is_some());
        assert!(validate_call(&tools, "goto", &json!({"x_m":1.0})).is_some());
        assert!(
            validate_call(
                &tools,
                "goto",
                &json!({"landmark":"a","dx_m":0.1,"dy_m":0.1})
            )
            .is_some()
        );
        assert!(validate_call(&tools, "goto", &json!({"landmark":"a","standoff_m":1.5})).is_some());
        assert!(
            validate_call(
                &tools,
                "orbit_landmark",
                &json!({"landmark":"bottle","radius_m":0.32,"clockwise":true,"dry_run":false})
            )
            .is_none()
        );
        assert!(validate_call(&tools, "orbit_landmark", &json!({"clockwise":"yes"})).is_some());
        assert!(validate_call(&tools, "orbit_landmark", &json!({})).is_some());
        assert!(
            validate_call(
                &tools,
                "orbit_landmark",
                &json!({"landmark":"bottle","radius_m":1.0})
            )
            .is_some()
        );
        assert!(
            validate_call(
                &tools,
                "orbit_landmark",
                &json!({"landmark":"bottle","x_m":0.2,"y_m":0.2})
            )
            .is_some()
        );
        assert!(validate_call(&tools, "memory", &json!({"action":"list"})).is_none());
        assert!(
            validate_call(
                &tools,
                "memory",
                &json!({"action":"remember","key":"green_totoro","topic":"object","summary":"Sits by front wall.","pinned":true})
            )
            .is_none()
        );
        assert!(
            validate_call(
                &tools,
                "memory",
                &json!({"action":"remember","key":"Bad Key!","topic":"object","summary":"x"})
            )
            .is_some()
        );
        assert!(
            validate_call(
                &tools,
                "memory",
                &json!({"action":"forget","key":"green_totoro"})
            )
            .is_none()
        );
        assert!(validate_call(&tools, "memory", &json!({"action":"forget"})).is_some());
        assert!(validate_call(&tools, "drive_around", &json!({})).is_none());
        assert!(
            validate_call(
                &tools,
                "drive_around",
                &json!({"mode":"cruise","duration_s":25,"max_distance_m":4.0,"speed_mps":0.16,"home_radius_m":2.5})
            )
            .is_none()
        );
        assert!(
            validate_call(
                &tools,
                "drive_around",
                &json!({"mode":"explore","duration_s":30})
            )
            .is_none()
        );
        assert!(validate_call(&tools, "drive_around", &json!({"mode":"turbo"})).is_some());
        assert!(validate_call(&tools, "drive_around", &json!({"duration_s":90})).is_some());
        assert!(validate_call(&tools, "drive_around", &json!({"speed_mps":0.5})).is_some());
        assert!(validate_call(&tools, "drive_around", &json!({"unknown_key":1})).is_some());
        assert!(validate_call(&tools, "survey_from_here", &json!({})).is_none());
        assert!(
            validate_call(
                &tools,
                "survey_from_here",
                &json!({"stops":6,"clockwise":true,"include_depth":true,"return_to_start":true})
            )
            .is_none()
        );
        assert!(validate_call(&tools, "survey_from_here", &json!({"stops":1})).is_some());
        assert!(validate_call(&tools, "survey_from_here", &json!({"stops":9})).is_some());
        assert!(
            validate_call(
                &tools,
                "survey_from_here",
                &json!({"angles_deg":[-45,0,45],"include_depth":true})
            )
            .is_none()
        );
        assert!(
            validate_call(
                &tools,
                "survey_from_here",
                &json!({"angles_deg":[-45,0,45],"stops":3})
            )
            .is_some()
        );
        assert!(
            validate_call(&tools, "survey_from_here", &json!({"angles_deg":[-200,0]})).is_some()
        );
        assert!(validate_call(&tools, "recall_view", &json!({})).is_none());
        assert!(validate_call(&tools, "recall_view", &json!({"view_id":"v1"})).is_none());
        assert!(validate_call(&tools, "recall_view", &json!({"landmark":"totoro"})).is_none());
        assert!(
            validate_call(
                &tools,
                "recall_view",
                &json!({"view_id":"v1","landmark":"totoro"})
            )
            .is_some()
        );
        assert!(
            validate_call(
                &tools,
                "step",
                &json!({"kind":"forward","distance_m":0.15,"look_after":true})
            )
            .is_none()
        );
        assert!(validate_call(&tools, "survey_from_here", &json!({"unknown_key":1})).is_some());
        assert!(validate_call(&tools, "set_display", &json!({})).is_some());
        assert!(
            validate_call(
                &tools,
                "set_display",
                &json!({"text":"Found Totoro!","mood":"happy","ttl_s":60,"led_chassis":128})
            )
            .is_none()
        );
        assert!(validate_call(&tools, "set_display", &json!({"mood":"clear"})).is_none());
        assert!(validate_call(&tools, "set_display", &json!({"mood":"angry"})).is_some());
        assert!(validate_call(&tools, "set_display", &json!({"led_head":300})).is_some());
        assert!(
            validate_call(
                &tools,
                "set_display",
                &json!({"bitmap_file":"oled.png","invert":true,"ttl_s":30})
            )
            .is_none()
        );
        assert!(
            validate_call(
                &tools,
                "set_display",
                &json!({"bitmap_file":"oled.png","text":"conflict"})
            )
            .is_some()
        );
        assert!(validate_call(&tools, "set_display", &json!({"invert":true})).is_some());
        assert!(
            validate_call(
                &tools,
                "set_display",
                &json!({"bitmap_file":"../escape.png"})
            )
            .is_some()
        );
        assert!(
            validate_call(
                &tools,
                "set_display",
                &json!({"bitmap_files":["f0.png","f1.png"],"fps":6,"loop":true,"ttl_s":60})
            )
            .is_none()
        );
        assert!(
            validate_call(
                &tools,
                "set_display",
                &json!({"bitmap_file":"a.gif","bitmap_files":["f0.png","f1.png"]})
            )
            .is_some()
        );
        assert!(validate_call(&tools, "set_display", &json!({"fps":5})).is_some());
        assert!(
            validate_call(
                &tools,
                "set_display",
                &json!({"bitmap_files":["f0.png","../bad.png"]})
            )
            .is_some()
        );
        assert!(validate_call(&tools, "power_off", &json!({})).is_none());
        assert!(
            validate_call(
                &tools,
                "power_off",
                &json!({"reason":"operator requested shutdown"})
            )
            .is_none()
        );
        assert!(validate_call(&tools, "power_off", &json!({"reason":"bad\nline"})).is_some());

        let scratch_tools = playtime_protocol::scratchpad::scratchpad_tool_schemas();
        assert!(
            validate_call(
                &scratch_tools,
                "scratch_run",
                &json!({"code":"print(1+1)","preview_images":["out.png"],"timeout_s":5})
            )
            .is_none()
        );
        assert!(
            validate_call(
                &scratch_tools,
                "scratch_run",
                &json!({"script":"helper.py","args":["--fast"]})
            )
            .is_none()
        );
        assert!(validate_call(&scratch_tools, "scratch_run", &json!({})).is_some());
        assert!(
            validate_call(
                &scratch_tools,
                "scratch_run",
                &json!({"code":"print(1)","script":"a.py"})
            )
            .is_some()
        );
        assert!(
            validate_call(
                &scratch_tools,
                "scratch_run",
                &json!({"code":"print(1)","preview_images":["../bad.png"]})
            )
            .is_some()
        );
        assert!(
            validate_call(
                &scratch_tools,
                "scratch_files",
                &json!({"action":"list","root":"in"})
            )
            .is_none()
        );
        assert!(
            validate_call(
                &scratch_tools,
                "scratch_files",
                &json!({"action":"write","path":"a.py","content":"x=1"})
            )
            .is_none()
        );
        assert!(
            validate_call(
                &scratch_tools,
                "scratch_files",
                &json!({"action":"write","root":"in","path":"a.py","content":"x=1"})
            )
            .is_some()
        );
        assert!(
            validate_call(
                &scratch_tools,
                "scratch_files",
                &json!({"action":"read","path":"../secret"})
            )
            .is_some()
        );
    }
}
