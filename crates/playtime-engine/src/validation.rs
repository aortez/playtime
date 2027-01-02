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
        "set_console" => {
            let has_clear = arguments.get("clear").and_then(Value::as_bool) == Some(true);
            let has_clear_canvas =
                arguments.get("clear_canvas").and_then(Value::as_bool) == Some(true);
            let has_image = arguments.contains_key("image_file");
            let has_action = has_clear
                || has_clear_canvas
                || has_image
                || [
                    "mood", "pill", "thought", "gaze", "page", "voice", "speak", "song", "bl",
                    "vol",
                ]
                .iter()
                .any(|k| arguments.contains_key(*k));
            if !has_action {
                return Some(
                    "set_console requires at least one of mood, pill, thought, gaze, page, voice, speak, song, bl, vol, image_file, clear=true, or clear_canvas=true"
                        .into(),
                );
            }
            if has_image && has_clear_canvas {
                return Some("set_console cannot combine image_file and clear_canvas=true".into());
            }
            if !has_image && (arguments.contains_key("title") || arguments.contains_key("subtitle"))
            {
                return Some("set_console title/subtitle require image_file".into());
            }
            if let Some(val) = arguments.get("image_file") {
                let Some(s) = val.as_str() else {
                    return Some("set_console image_file must be a string".into());
                };
                let trimmed = s.trim();
                if trimmed.is_empty() || trimmed.chars().count() > 160 {
                    return Some("set_console image_file must be 1..=160 characters".into());
                }
                if let Err(err) =
                    playtime_protocol::scratchpad::validate_relative_path(trimmed, false)
                {
                    return Some(format!("Invalid set_console image_file: {err}"));
                }
            }
            let audio_triggers = ["voice", "speak", "song"]
                .iter()
                .filter(|k| arguments.contains_key(**k))
                .count();
            if audio_triggers > 1 {
                return Some("set_console accepts at most one of voice, speak, or song".into());
            }
            for (field, max_len) in [
                ("pill", 19usize),
                ("thought", 127),
                ("speak", 95),
                ("title", 23),
                ("subtitle", 27),
            ] {
                if let Some(val) = arguments.get(field) {
                    let Some(s) = val.as_str() else {
                        return Some(format!("set_console {field} must be a string"));
                    };
                    let trimmed = s.trim();
                    if trimmed.is_empty()
                        || trimmed.chars().count() > max_len
                        || !trimmed
                            .chars()
                            .all(|c| c.is_ascii() && !c.is_ascii_control())
                    {
                        return Some(format!(
                            "set_console {field} must be 1..={max_len} printable ASCII characters"
                        ));
                    }
                }
            }
            if let Some(gaze) = arguments.get("gaze") {
                let Some(arr) = gaze.as_array().filter(|a| a.len() == 2) else {
                    return Some("set_console gaze must be [gx, gy] in -100..=100".into());
                };
                if arr
                    .iter()
                    .any(|v| v.as_i64().is_none_or(|n| !(-100..=100).contains(&n)))
                {
                    return Some("set_console gaze entries must be integers in -100..=100".into());
                }
            }
        }
        "spacewars_ui_wait" => {
            if !arguments.contains_key("screen")
                && !arguments.contains_key("scenario")
                && !arguments.contains_key("revision_after")
            {
                return Some(
                    "spacewars_ui_wait requires at least one of screen, scenario, or revision_after"
                        .into(),
                );
            }
        }
        "spacewars_clock_wait" => {
            if !arguments.contains_key("lifecycle")
                && !arguments.contains_key("phase")
                && !arguments.contains_key("event")
                && !arguments.contains_key("event_id")
            {
                return Some(
                    "spacewars_clock_wait requires at least one of lifecycle, phase, event, or event_id"
                        .into(),
                );
            }
        }
        "spacewars_scene_wait" => {
            const SINGLE_KEYS: &[&str] = &[
                "scenario",
                "actor",
                "actor_absent",
                "posture",
                "controller",
                "human_takeover",
                "brain",
                "event",
                "event_idle",
                "speech_idle",
                "planet_owner",
                "match_over",
                "lease_id",
                "lease_status",
                "lease_terminal",
                "tick_after",
                "ticks",
            ];
            if let Some(any_val) = arguments.get("any") {
                if SINGLE_KEYS.iter().any(|k| arguments.contains_key(*k)) {
                    return Some(
                        "spacewars_scene_wait `any` cannot be combined with single-condition fields"
                            .into(),
                    );
                }
                let Some(items) = any_val.as_array() else {
                    return Some("spacewars_scene_wait `any` must be an array".into());
                };
                if items.is_empty() || items.len() > 16 || !items.iter().all(Value::is_object) {
                    return Some(
                        "spacewars_scene_wait `any` must contain 1..=16 condition objects".into(),
                    );
                }
                for (idx, item) in items.iter().enumerate() {
                    let obj = item.as_object().expect("checked object");
                    if let Some(err) = validate_scene_wait_any_predicate(obj) {
                        return Some(format!("spacewars_scene_wait any[{idx}]: {err}"));
                    }
                }
                if serde_json::to_vec(any_val).is_ok_and(|bytes| bytes.len() > 64 * 1024) {
                    return Some(
                        "spacewars_scene_wait `any` exceeds maximum 64 KiB JSON payload".into(),
                    );
                }
                return None;
            }
            let has_condition = arguments.contains_key("scenario")
                || arguments.contains_key("actor")
                || arguments.contains_key("actor_absent")
                || arguments.contains_key("posture")
                || arguments.contains_key("controller")
                || arguments.get("human_takeover").and_then(Value::as_bool) == Some(true)
                || arguments.contains_key("brain")
                || arguments.contains_key("event")
                || arguments.get("event_idle").and_then(Value::as_bool) == Some(true)
                || arguments.get("speech_idle").and_then(Value::as_bool) == Some(true)
                || arguments.contains_key("planet_owner")
                || arguments.contains_key("match_over")
                || arguments.contains_key("lease_id")
                || arguments.contains_key("lease_status")
                || arguments.get("lease_terminal").and_then(Value::as_bool) == Some(true)
                || arguments.contains_key("tick_after")
                || arguments.contains_key("ticks");
            if !has_condition {
                return Some(
                    "spacewars_scene_wait requires `any` or at least one wait condition (e.g. actor, actor_absent, lease_id, lease_terminal, lease_status, human_takeover, speech_idle, posture, event, event_idle=true, planet_owner, match_over, tick_after, or ticks)"
                        .into(),
                );
            }
            if arguments.get("lease_terminal").and_then(Value::as_bool) == Some(true) {
                if !arguments.contains_key("lease_id") {
                    return Some(
                        "spacewars_scene_wait lease_terminal=true requires lease_id".into(),
                    );
                }
                if arguments.contains_key("lease_status") {
                    return Some(
                        "spacewars_scene_wait lease_terminal=true and lease_status are mutually exclusive"
                            .into(),
                    );
                }
            }
            if let Some(raw) = arguments.get("planet_owner").and_then(Value::as_str) {
                let valid = raw.split_once(':').is_some_and(|(p, o)| {
                    p.parse::<usize>().is_ok()
                        && (o.eq_ignore_ascii_case("neutral")
                            || o.eq_ignore_ascii_case("none")
                            || o.parse::<usize>().is_ok())
                });
                if !valid {
                    return Some(
                        "spacewars_scene_wait planet_owner must be formatted as '<planet_id>:<seat|neutral>'"
                            .into(),
                    );
                }
            }
            for key in [
                "scenario",
                "actor",
                "actor_absent",
                "posture",
                "brain",
                "event",
            ] {
                if let Some(val) = arguments.get(key)
                    && val.as_str().is_none_or(|s| s.trim().is_empty())
                {
                    return Some(format!(
                        "spacewars_scene_wait {key} must be a non-empty string"
                    ));
                }
            }
        }
        "spacewars_scene_brain" => {
            if arguments
                .get("actor")
                .and_then(Value::as_str)
                .is_none_or(|s| s.trim().is_empty())
            {
                return Some("spacewars_scene_brain requires a non-empty actor ID".into());
            }
            if arguments
                .get("brain")
                .and_then(Value::as_str)
                .is_none_or(|s| s.trim().is_empty())
            {
                return Some("spacewars_scene_brain requires a non-empty brain specifier".into());
            }
        }
        "spacewars_clock_trigger" => {
            let event = arguments.get("event").and_then(Value::as_str).unwrap_or("");
            if arguments.contains_key("crow_count") && event != "crow" {
                return Some(format!(
                    "spacewars_clock_trigger crow_count is only valid for event='crow', not '{event}'"
                ));
            }
            if (arguments.contains_key("flat_stage") || arguments.contains_key("entry_side"))
                && event != "duck"
            {
                return Some(format!(
                    "spacewars_clock_trigger flat_stage and entry_side are only valid for event='duck', not '{event}'"
                ));
            }
        }
        "spacewars_scene_direct" => {
            if arguments
                .get("actor")
                .and_then(Value::as_str)
                .is_none_or(|s| s.trim().is_empty())
            {
                return Some("spacewars_scene_direct requires a non-empty actor ID".into());
            }
            let directive = arguments
                .get("directive")
                .and_then(Value::as_str)
                .unwrap_or("");
            let has_default_target = matches!(
                directive,
                "hold" | "board_ship" | "exit_ship" | "land_on" | "exit" | "emote"
            );
            match arguments.get("target") {
                Some(v) if v.as_str().is_none_or(|s| s.trim().is_empty()) => {
                    return Some(
                        "spacewars_scene_direct target must be a non-empty string when supplied"
                            .into(),
                    );
                }
                None if !has_default_target => {
                    return Some(format!(
                        "spacewars_scene_direct directive '{directive}' requires an explicit target (e.g. point(x,y), floor(x), actor(id), planet(id), digit(slot), or self)"
                    ));
                }
                _ => {}
            }
            if let Some(face) = arguments.get("face")
                && face.as_str().is_none_or(|s| s.trim().is_empty())
            {
                return Some(
                    "spacewars_scene_direct face must be a non-empty string when supplied".into(),
                );
            }
            if arguments.contains_key("emote") && directive != "emote" {
                return Some(
                    "spacewars_scene_direct emote option is only valid with directive='emote'"
                        .into(),
                );
            }
        }
        "spacewars_scene_say" => {
            if arguments
                .get("actor")
                .and_then(Value::as_str)
                .is_none_or(|s| s.trim().is_empty())
            {
                return Some("spacewars_scene_say requires a non-empty actor ID".into());
            }
            let clear = arguments
                .get("clear")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let text = arguments.get("text").and_then(Value::as_str).map(str::trim);
            let voice = arguments
                .get("voice")
                .and_then(Value::as_str)
                .map(str::trim);
            if let Some(v) = voice
                && v.is_empty()
            {
                return Some("spacewars_scene_say voice must be non-empty when supplied".into());
            }
            if clear {
                if text.is_some_and(|s| !s.is_empty()) {
                    return Some(
                        "spacewars_scene_say cannot combine clear=true with non-empty text".into(),
                    );
                }
                if arguments.contains_key("voice") || arguments.contains_key("rate_wpm") {
                    return Some(
                        "spacewars_scene_say clear=true cannot set voice or rate_wpm".into(),
                    );
                }
            } else {
                if arguments.contains_key("rate_wpm") && voice.is_none() {
                    return Some("spacewars_scene_say rate_wpm requires voice".into());
                }
                match text {
                    Some(s) if !s.is_empty() && s.chars().count() <= 120 => {}
                    Some(s) if s.chars().count() > 120 => {
                        return Some(
                            "spacewars_scene_say text must be at most 120 characters".into(),
                        );
                    }
                    _ => {
                        return Some(
                            "spacewars_scene_say requires non-empty text (<= 120 chars) unless clear=true"
                                .into(),
                        );
                    }
                }
            }
        }
        "spacewars_scene_cue" => {
            let Some(cue) = arguments.get("cue").and_then(Value::as_object) else {
                return Some("spacewars_scene_cue requires a `cue` JSON object".into());
            };
            let has_beat_key = cue.contains_key("beat");
            let has_beats_key = cue.contains_key("beats");
            if has_beat_key == has_beats_key {
                return Some(
                    "spacewars_scene_cue `cue` requires either `beat` or `beats`, not both".into(),
                );
            }
            if has_beat_key && !cue["beat"].is_object() {
                return Some("spacewars_scene_cue `cue.beat` must be a JSON object".into());
            }
            if has_beats_key {
                let valid_beats = cue["beats"]
                    .as_array()
                    .is_some_and(|arr| !arr.is_empty() && arr.iter().all(Value::is_object));
                if !valid_beats {
                    return Some(
                        "spacewars_scene_cue `cue.beats` must be a non-empty array of beat objects"
                            .into(),
                    );
                }
            }
            if let Some(interrupt) = cue.get("interrupt_speech")
                && !interrupt.is_boolean()
            {
                return Some("spacewars_scene_cue `cue.interrupt_speech` must be a boolean".into());
            }
            if serde_json::to_vec(cue).is_ok_and(|bytes| bytes.len() > 64 * 1024) {
                return Some(
                    "spacewars_scene_cue `cue` exceeds maximum 64 KiB JSON payload".into(),
                );
            }
        }
        "spacewars_film_play" => {
            let get_schema = arguments
                .get("get_schema")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            if get_schema {
                if arguments.contains_key("script")
                    || arguments.contains_key("validate_only")
                    || arguments.contains_key("no_narration")
                    || arguments.contains_key("fps")
                {
                    return Some(
                        "spacewars_film_play get_schema=true cannot be combined with script, validate_only, no_narration, or fps"
                            .into(),
                    );
                }
            } else {
                let Some(script) = arguments.get("script").and_then(Value::as_object) else {
                    return Some(
                        "spacewars_film_play requires either get_schema=true or a `script` cue-sheet object"
                            .into(),
                    );
                };
                if script
                    .get("title")
                    .and_then(Value::as_str)
                    .is_none_or(|s| s.trim().is_empty())
                {
                    return Some(
                        "spacewars_film_play script.title must be a non-empty string".into(),
                    );
                }
                if script
                    .get("beats")
                    .and_then(Value::as_array)
                    .is_none_or(Vec::is_empty)
                {
                    return Some(
                        "spacewars_film_play script.beats must be a non-empty array".into(),
                    );
                }
                if serde_json::to_vec(script).is_ok_and(|bytes| bytes.len() > 64 * 1024) {
                    return Some(
                        "spacewars_film_play script exceeds maximum 64 KiB JSON payload".into(),
                    );
                }
                if arguments.get("validate_only").and_then(Value::as_bool) == Some(true)
                    && (arguments.contains_key("fps") || arguments.contains_key("no_narration"))
                {
                    return Some(
                        "spacewars_film_play validate_only=true cannot be combined with export overrides fps or no_narration"
                            .into(),
                    );
                }
            }
        }
        "spacewars_stage_session" => {
            let get_schema = arguments
                .get("get_schema")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            if get_schema {
                if arguments.contains_key("request") || arguments.contains_key("no_narration") {
                    return Some(
                        "spacewars_stage_session get_schema=true cannot be combined with request or no_narration"
                            .into(),
                    );
                }
            } else {
                let Some(request) = arguments.get("request").and_then(Value::as_object) else {
                    return Some(
                        "spacewars_stage_session requires either get_schema=true or a `request` object"
                            .into(),
                    );
                };
                let Some(op) = request.get("op").and_then(Value::as_str) else {
                    return Some(
                        "spacewars_stage_session request.op must be a string (start, cue, step, snapshot, state, bookmark, rewind, finish, close)"
                            .into(),
                    );
                };
                if !matches!(
                    op,
                    "start"
                        | "cue"
                        | "step"
                        | "snapshot"
                        | "state"
                        | "bookmark"
                        | "rewind"
                        | "finish"
                        | "close"
                ) {
                    return Some(format!(
                        "spacewars_stage_session unsupported request.op {op:?}"
                    ));
                }
                if arguments.contains_key("no_narration") && op != "start" {
                    return Some(
                        "spacewars_stage_session no_narration is only valid when request.op == \"start\""
                            .into(),
                    );
                }
                if serde_json::to_vec(request).is_ok_and(|bytes| bytes.len() > 64 * 1024) {
                    return Some(
                        "spacewars_stage_session request exceeds maximum 64 KiB JSON payload"
                            .into(),
                    );
                }
                if request.contains_key("request_id") {
                    return Some(
                        "spacewars_stage_session request_id is managed internally by Playtime"
                            .into(),
                    );
                }
                match op {
                    "start" => {
                        if request
                            .get("title")
                            .and_then(Value::as_str)
                            .is_none_or(|s| s.trim().is_empty())
                        {
                            return Some(
                                "spacewars_stage_session start requires a non-empty string `title`"
                                    .into(),
                            );
                        }
                        if request.contains_key("snapshot_dir") {
                            return Some(
                                "spacewars_stage_session start does not accept host `snapshot_dir`; snapshots are managed privately by Playtime"
                                    .into(),
                            );
                        }
                    }
                    "bookmark" => {
                        if request
                            .get("name")
                            .and_then(Value::as_str)
                            .is_none_or(|s| s.trim().is_empty())
                        {
                            return Some(
                                "spacewars_stage_session bookmark requires a non-empty string `name`"
                                    .into(),
                            );
                        }
                    }
                    "finish" => {
                        for forbidden in ["output", "film_dir", "save_script", "overwrite"] {
                            if request.contains_key(forbidden) {
                                return Some(format!(
                                    "spacewars_stage_session finish does not accept `{forbidden}`; output is managed inside Playtime's configured film directory"
                                ));
                            }
                        }
                    }
                    "close" | "state" | "snapshot" => {
                        if request.len() > 1 {
                            return Some(format!(
                                "spacewars_stage_session op {op:?} does not accept additional fields"
                            ));
                        }
                    }
                    _ => {}
                }
            }
        }
        "spacewars_scene_clear" => {
            if let Some(actor) = arguments.get("actor")
                && actor.as_str().is_none_or(|s| s.trim().is_empty())
            {
                return Some(
                    "spacewars_scene_clear actor must be a non-empty string when supplied".into(),
                );
            }
        }
        "spacewars_clock_message" => {
            let valid = arguments
                .get("text")
                .and_then(Value::as_str)
                .is_some_and(|s| {
                    (1..=32).contains(&s.len())
                        && !s.bytes().all(|b| b == b' ')
                        && s.bytes().all(|b| {
                            b.is_ascii_alphanumeric()
                                || matches!(
                                    b,
                                    b' ' | b'.' | b',' | b':' | b'-' | b'!' | b'?' | b'/' | b'\''
                                )
                        })
                });
            if !valid {
                return Some(
                    "spacewars_clock_message requires 1-32 valid ASCII characters and cannot be all spaces"
                        .into(),
                );
            }
        }
        "spacewars_host_training" => {
            if let Some(run) = arguments.get("run")
                && run.as_str().is_none_or(|s| s.trim().is_empty())
            {
                return Some("spacewars_host_training run must be a non-empty string".into());
            }
        }
        "spacewars_host_launch" => {
            if arguments
                .get("scenario")
                .and_then(Value::as_str)
                .is_none_or(|s| s.trim().is_empty())
            {
                return Some("spacewars_host_launch requires a non-empty scenario ID".into());
            }
        }
        "training_queue_enqueue" => {
            const RECIPES: &[&str] = &[
                "duck-clock",
                "crow-clock",
                "tank-clock",
                "spaceling",
                "ship-spacewars",
                "nes-falling",
                "nes-smb",
                "nes-contra",
                "nes-smb2",
                "nes-bubble-bobble",
                "nes-smb3",
                "nes-life-force",
            ];
            let target = arguments
                .get("recipe_or_run")
                .and_then(Value::as_str)
                .map(str::trim)
                .unwrap_or("");
            if target.is_empty() {
                return Some("training_queue_enqueue requires non-empty recipe_or_run".into());
            }
            match arguments.get("kind").and_then(Value::as_str) {
                Some("train") => {
                    if !RECIPES.contains(&target) {
                        return Some("Unknown Space Wars training recipe for kind=train".into());
                    }
                    if arguments.contains_key("add_generations") {
                        return Some("add_generations is only valid when kind=resume".into());
                    }
                }
                Some("resume") => {
                    if arguments.contains_key("generations")
                        && arguments.contains_key("add_generations")
                    {
                        return Some(
                            "generations and add_generations are mutually exclusive".into(),
                        );
                    }
                }
                _ => return Some("Invalid training_queue_enqueue kind".into()),
            }
        }
        "training_queue_schedule" => {
            if !arguments.contains_key("slots")
                && !arguments.contains_key("slice_minutes")
                && !arguments.contains_key("slice_seconds")
                && !arguments.contains_key("mode")
            {
                return Some(
                    "training_queue_schedule requires at least one of slots, slice_minutes, slice_seconds, or mode"
                        .into(),
                );
            }
            if arguments.contains_key("slice_minutes") && arguments.contains_key("slice_seconds") {
                return Some("slice_minutes and slice_seconds are mutually exclusive".into());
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

fn validate_scene_wait_any_predicate(obj: &serde_json::Map<String, Value>) -> Option<String> {
    if obj.is_empty() {
        return Some("condition must not be empty".into());
    }
    if let Some(name_val) = obj.get("name") {
        let Some(name) = name_val.as_str() else {
            return Some("`name` must be a string".into());
        };
        if name.is_empty()
            || name != name.trim()
            || name.chars().count() > 64
            || name.chars().any(char::is_control)
        {
            return Some(
                "`name` must be 1..=64 printable characters without leading or trailing whitespace"
                    .into(),
            );
        }
    }
    for str_key in [
        "scenario",
        "actor",
        "actor_absent",
        "posture",
        "brain",
        "event_kind",
        "event",
    ] {
        if let Some(val) = obj.get(str_key)
            && val.as_str().is_none_or(|s| s.trim().is_empty())
        {
            return Some(format!("`{str_key}` must be a non-empty string"));
        }
    }
    if let Some(ctrl) = obj.get("controller")
        && !matches!(ctrl.as_str(), Some("human" | "c3" | "scripted"))
    {
        return Some("`controller` must be 'human', 'c3', or 'scripted'".into());
    }
    for bool_key in [
        "human_takeover",
        "event_idle",
        "speech_idle",
        "match_over",
        "lease_terminal",
    ] {
        if let Some(val) = obj.get(bool_key)
            && !val.is_boolean()
        {
            return Some(format!("`{bool_key}` must be a boolean"));
        }
    }
    if let Some(id_val) = obj.get("lease_id")
        && id_val.as_u64().is_none_or(|n| n < 1)
    {
        return Some("`lease_id` must be an integer >= 1".into());
    }
    if let Some(status_val) = obj.get("lease_status")
        && !matches!(
            status_val.as_str(),
            Some("active" | "arrived" | "blocked" | "target_lost" | "human_override")
        )
    {
        return Some(
            "`lease_status` must be active, arrived, blocked, target_lost, or human_override"
                .into(),
        );
    }
    if obj.get("lease_terminal").and_then(Value::as_bool) == Some(true) {
        if !obj.contains_key("lease_id") {
            return Some("`lease_terminal` requires `lease_id`".into());
        }
        if obj.contains_key("lease_status") {
            return Some("`lease_terminal` and `lease_status` are mutually exclusive".into());
        }
    }
    for nonneg_key in ["tick_after", "scenario_revision"] {
        if let Some(val) = obj.get(nonneg_key)
            && val.as_u64().is_none()
        {
            return Some(format!("`{nonneg_key}` must be a non-negative integer"));
        }
    }
    for delta_key in ["tick_delta", "ticks"] {
        if let Some(val) = obj.get(delta_key)
            && val.as_u64().is_none_or(|n| !(1..=36_000).contains(&n))
        {
            return Some(format!("`{delta_key}` must be an integer in 1..=36000"));
        }
    }
    // Check that at least one active predicate (or forward-compatible extension key) is set.
    const KNOWN_META_OR_FLAGS: &[&str] = &[
        "name",
        "human_takeover",
        "event_idle",
        "speech_idle",
        "lease_terminal",
    ];
    let has_active_predicate = obj.iter().any(|(k, v)| match k.as_str() {
        "name" => false,
        "human_takeover" | "event_idle" | "speech_idle" | "lease_terminal" => {
            v.as_bool() == Some(true)
        }
        _ if !KNOWN_META_OR_FLAGS.contains(&k.as_str()) => true,
        _ => false,
    });
    if !has_active_predicate {
        return Some("condition must specify at least one active predicate".into());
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
            "object" => value.as_object().is_some_and(|object| {
                property
                    .get("properties")
                    .is_none_or(|_| validate_object(property, object).is_none())
            }),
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
                                property["items"].get("properties").is_none_or(|_| {
                                    validate_object(&property["items"], object).is_none()
                                })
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
        assert!(validate_call(&tools, "look_arena", &json!({})).is_none());
        assert!(validate_call(&tools, "look_arena", &json!({"extra": 1})).is_some());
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
        assert!(validate_call(&tools, "set_console", &json!({})).is_some());
        assert!(validate_call(&tools, "set_console", &json!({"ttl_s":30})).is_some());
        assert!(validate_call(&tools, "set_console", &json!({"clear":false})).is_some());
        assert!(validate_call(&tools, "set_console", &json!({"clear":true})).is_none());
        assert!(
            validate_call(
                &tools,
                "set_console",
                &json!({"mood":"petted","pill":"THANKS!","thought":"That felt nice!","gaze":[20,-10],"voice":"happy","ttl_s":30})
            )
            .is_none()
        );
        assert!(
            validate_call(
                &tools,
                "set_console",
                &json!({"voice":"happy","speak":"hi"})
            )
            .is_some()
        );
        assert!(validate_call(&tools, "set_console", &json!({"mood":"angry"})).is_some());
        assert!(validate_call(&tools, "set_console", &json!({"bl":5})).is_some());
        assert!(validate_call(&tools, "set_console", &json!({"pill":"   "})).is_some());
        assert!(validate_call(&tools, "set_console", &json!({"thought":"爱你"})).is_some());
        assert!(validate_call(&tools, "set_console", &json!({"speak":"hi 你好"})).is_some());
        assert!(validate_call(&tools, "set_console", &json!({"gaze":[120,0]})).is_some());
        assert!(
            validate_call(
                &tools,
                "set_console",
                &json!({"image_file":"room_sketch.png","title":"ROOM MAP","subtitle":"FRONT VIEW","ttl_s":60})
            )
            .is_none()
        );
        assert!(validate_call(&tools, "set_console", &json!({"page":"canvas"})).is_none());
        assert!(validate_call(&tools, "set_console", &json!({"clear_canvas":true})).is_none());
        assert!(validate_call(&tools, "set_console", &json!({"clear_canvas":false})).is_some());
        assert!(
            validate_call(
                &tools,
                "set_console",
                &json!({"image_file":"a.png","clear_canvas":true})
            )
            .is_some()
        );
        assert!(validate_call(&tools, "set_console", &json!({"title":"ORPHAN"})).is_some());
        assert!(
            validate_call(
                &tools,
                "set_console",
                &json!({"image_file":"a.png","title":"日本語"})
            )
            .is_some()
        );
        assert!(
            validate_call(
                &tools,
                "set_console",
                &json!({"image_file":"/scratch/room.png"})
            )
            .is_some()
        );
        assert!(
            validate_call(
                &tools,
                "set_console",
                &json!({"image_file":"../secret.png"})
            )
            .is_some()
        );
        assert!(validate_call(&tools, "reset_map", &json!({})).is_none());
        assert!(validate_call(&tools, "reset_map", &json!({"keep_landmarks":false})).is_some());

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

    #[test]
    fn spacewars_tools_validate_live_and_training_contracts() {
        let tools = ToolProfile::SpacewarsV1.tools(false);
        assert_eq!(tools.len(), 38);
        assert!(validate_call(&tools, "spacewars_status", &json!({})).is_none());
        assert!(validate_call(&tools, "spacewars_screenshot", &json!({})).is_none());
        assert!(validate_call(&tools, "training_runs_list", &json!({})).is_none());
        assert!(
            validate_call(
                &tools,
                "training_run_inspect",
                &json!({"run": "smb-v1", "last": 15})
            )
            .is_none()
        );
        assert!(
            validate_call(
                &tools,
                "training_analyze",
                &json!({"runs": ["smb-v1"], "no_lesions": true})
            )
            .is_none()
        );
        assert!(validate_call(&tools, "spacewars_ui_wait", &json!({})).is_some());
        assert!(
            validate_call(
                &tools,
                "spacewars_ui_wait",
                &json!({"screen": "gameplay", "timeout_secs": 5})
            )
            .is_none()
        );
        assert!(validate_call(&tools, "spacewars_ui_wait", &json!({"screen": "clock"})).is_some());
        assert!(validate_call(&tools, "spacewars_host_scenarios", &json!({})).is_none());
        assert!(
            validate_call(
                &tools,
                "spacewars_host_launch",
                &json!({"scenario": "clock", "timeout_secs": 15})
            )
            .is_none()
        );
        assert!(
            validate_call(&tools, "spacewars_host_launch", &json!({"scenario": "   "})).is_some()
        );
        assert!(
            validate_call(
                &tools,
                "spacewars_host_training",
                &json!({"view": "split", "panel": "replay", "run": "live"})
            )
            .is_none()
        );
        assert!(validate_call(&tools, "spacewars_host_training", &json!({})).is_none());
        assert!(
            validate_call(&tools, "spacewars_host_training", &json!({"view": "quad"})).is_some()
        );
        assert!(validate_call(&tools, "spacewars_host_training", &json!({"run": "  "})).is_some());
        assert!(
            validate_call(&tools, "spacewars_input_press", &json!({"button": "south"})).is_none()
        );
        assert!(validate_call(&tools, "spacewars_input_press", &json!({"button": "a"})).is_some());
        assert!(
            validate_call(
                &tools,
                "spacewars_clock_trigger",
                &json!({"event": "santa"})
            )
            .is_none()
        );
        assert!(
            validate_call(
                &tools,
                "training_queue_enqueue",
                &json!({"kind": "train", "recipe_or_run": "nes-smb3", "name": "smb3-v1"})
            )
            .is_none()
        );
        assert!(validate_call(&tools, "spacewars_clock_wait", &json!({})).is_some());
        assert!(
            validate_call(
                &tools,
                "spacewars_clock_wait",
                &json!({"lifecycle": "idle", "event": "duck"})
            )
            .is_none()
        );
        assert!(
            validate_call(&tools, "spacewars_clock_trigger", &json!({"event": "duck"})).is_none()
        );
        assert!(
            validate_call(
                &tools,
                "spacewars_clock_trigger",
                &json!({"event": "invalid-event"})
            )
            .is_some()
        );
        assert!(
            validate_call(
                &tools,
                "spacewars_clock_message",
                &json!({"text": "HELLO SPACEWARS!"})
            )
            .is_none()
        );
        assert!(
            validate_call(&tools, "spacewars_clock_message", &json!({"text": "   "})).is_some()
        );
        assert!(
            validate_call(
                &tools,
                "training_queue_enqueue",
                &json!({"kind": "train", "recipe_or_run": "nes-contra", "name": "contra-v1", "generations": 8000})
            )
            .is_none()
        );
        assert!(
            validate_call(
                &tools,
                "training_queue_enqueue",
                &json!({"kind": "train", "recipe_or_run": "not-a-recipe"})
            )
            .is_some()
        );
        assert!(
            validate_call(
                &tools,
                "training_queue_enqueue",
                &json!({"kind": "resume", "recipe_or_run": "smb-v1", "generations": 10000, "add_generations": 2000})
            )
            .is_some()
        );
        assert!(
            validate_call(
                &tools,
                "training_queue_schedule",
                &json!({"slots": 4, "slice_minutes": 15, "mode": "priority"})
            )
            .is_none()
        );
        assert!(
            validate_call(
                &tools,
                "training_queue_schedule",
                &json!({"slice_minutes": 15, "slice_seconds": 900})
            )
            .is_some()
        );
        assert!(validate_call(&tools, "training_queue_schedule", &json!({})).is_some());

        // Live scene inspection, wait, brain hot-swap, and director leases.
        assert!(validate_call(&tools, "spacewars_scene_state", &json!({})).is_none());
        assert!(validate_call(&tools, "spacewars_scene_wait", &json!({})).is_some());
        assert!(
            validate_call(
                &tools,
                "spacewars_scene_wait",
                &json!({"event_idle": false})
            )
            .is_some()
        );
        assert!(
            validate_call(
                &tools,
                "spacewars_scene_wait",
                &json!({"actor": "spacewars.ship:0", "lease_id": 2, "lease_status": "arrived", "planet_owner": "1:neutral"})
            )
            .is_none()
        );
        assert!(
            validate_call(
                &tools,
                "spacewars_scene_wait",
                &json!({"planet_owner": "bad-owner"})
            )
            .is_some()
        );
        assert!(
            validate_call(
                &tools,
                "spacewars_scene_brain",
                &json!({"actor": "clock.duck", "brain": "duck-champion"})
            )
            .is_none()
        );
        assert!(
            validate_call(
                &tools,
                "spacewars_scene_brain",
                &json!({"actor": " ", "brain": "scripted"})
            )
            .is_some()
        );
        assert!(
            validate_call(
                &tools,
                "spacewars_scene_direct",
                &json!({"actor": "spacewars.ship:0", "directive": "land_on", "ttl_ms": 8000, "weapons_free": false})
            )
            .is_none()
        );
        assert!(
            validate_call(
                &tools,
                "spacewars_scene_direct",
                &json!({"actor": "clock.duck", "directive": "go_to"})
            )
            .is_some()
        );
        assert!(
            validate_call(
                &tools,
                "spacewars_scene_direct",
                &json!({"actor": "clock.duck", "directive": "go_to", "target": "point(12,-30)", "ttl_ms": 50})
            )
            .is_some()
        );
        assert!(validate_call(&tools, "spacewars_scene_clear", &json!({})).is_none());
        assert!(
            validate_call(
                &tools,
                "spacewars_scene_clear",
                &json!({"actor": "clock.crow"})
            )
            .is_none()
        );
        assert!(validate_call(&tools, "spacewars_scene_clear", &json!({"actor": "  "})).is_some());

        // Stage director additions: staged Clock trigger args, emote/spotlight direct args, say, and film_play.
        assert!(
            validate_call(
                &tools,
                "spacewars_clock_trigger",
                &json!({"event": "duck", "flat_stage": true, "entry_side": "left"})
            )
            .is_none()
        );
        assert!(
            validate_call(
                &tools,
                "spacewars_clock_trigger",
                &json!({"event": "crow", "crow_count": 2})
            )
            .is_none()
        );
        assert!(
            validate_call(
                &tools,
                "spacewars_clock_trigger",
                &json!({"event": "duck", "crow_count": 2})
            )
            .is_some()
        );
        assert!(
            validate_call(
                &tools,
                "spacewars_clock_trigger",
                &json!({"event": "crow", "flat_stage": true})
            )
            .is_some()
        );
        assert!(
            validate_call(
                &tools,
                "spacewars_scene_direct",
                &json!({"actor": "clock.duck", "directive": "emote", "emote": "hop", "face": "actor(clock.crow:0)"})
            )
            .is_none()
        );
        assert!(
            validate_call(
                &tools,
                "spacewars_scene_direct",
                &json!({"actor": "clock.lamp:left", "directive": "follow", "target": "actor(clock.duck)", "narrow": 0.7, "brightness": 1.1})
            )
            .is_none()
        );
        assert!(
            validate_call(
                &tools,
                "spacewars_scene_direct",
                &json!({"actor": "clock.duck", "directive": "hold", "emote": "hop"})
            )
            .is_some()
        );
        assert!(
            validate_call(
                &tools,
                "spacewars_scene_say",
                &json!({"actor": "clock.duck", "text": "Good evening!", "style": "speech", "ttl_ms": 3000})
            )
            .is_none()
        );
        assert!(
            validate_call(
                &tools,
                "spacewars_scene_say",
                &json!({"actor": "clock.duck", "clear": true})
            )
            .is_none()
        );
        assert!(
            validate_call(
                &tools,
                "spacewars_scene_say",
                &json!({"actor": "clock.duck"})
            )
            .is_some()
        );
        assert!(
            validate_call(
                &tools,
                "spacewars_scene_say",
                &json!({"actor": "clock.duck", "clear": true, "text": "Nope"})
            )
            .is_some()
        );
        assert!(
            validate_call(
                &tools,
                "spacewars_scene_say",
                &json!({"actor": "clock.duck", "text": "Quack!", "voice": "espeak:en-us", "rate_wpm": 180, "interrupt": true})
            )
            .is_none()
        );
        assert!(
            validate_call(
                &tools,
                "spacewars_scene_say",
                &json!({"actor": "clock.duck", "text": "Quack!", "rate_wpm": 180})
            )
            .is_some()
        );
        assert!(
            validate_call(
                &tools,
                "spacewars_scene_cue",
                &json!({"cue": {"beats": [{"type": "sfx", "sound": "rimshot"}], "interrupt_speech": true}})
            )
            .is_none()
        );
        assert!(validate_call(&tools, "spacewars_scene_cue", &json!({"cue": {}})).is_some());
        assert!(
            validate_call(
                &tools,
                "spacewars_scene_wait",
                &json!({"any": [{"name": "human", "human_takeover": true}, {"name": "done", "speech_idle": true}]})
            )
            .is_none()
        );
        assert!(
            validate_call(
                &tools,
                "spacewars_scene_wait",
                &json!({"any": [{"speech_idle": true}], "speech_idle": true})
            )
            .is_some()
        );
        assert!(
            validate_call(
                &tools,
                "spacewars_scene_wait",
                &json!({"lease_id": 4, "lease_terminal": true})
            )
            .is_none()
        );
        assert!(
            validate_call(
                &tools,
                "spacewars_scene_wait",
                &json!({"lease_terminal": true})
            )
            .is_some()
        );
        assert!(
            validate_call(&tools, "spacewars_film_play", &json!({"get_schema": true})).is_none()
        );
        assert!(
            validate_call(
                &tools,
                "spacewars_film_play",
                &json!({"script": {"title": "Show", "beats": [{"type": "hold", "seconds": 1.0}]}, "fps": 30})
            )
            .is_none()
        );
        assert!(validate_call(&tools, "spacewars_film_play", &json!({})).is_some());
        assert!(
            validate_call(
                &tools,
                "spacewars_film_play",
                &json!({"get_schema": true, "fps": 30})
            )
            .is_some()
        );
        assert!(
            validate_call(
                &tools,
                "spacewars_film_play",
                &json!({
                    "script": {"title": "Show", "beats": [{"type": "hold", "seconds": 1.0}]},
                    "validate_only": true,
                    "fps": 20
                })
            )
            .is_some()
        );
        assert!(
            validate_call(
                &tools,
                "spacewars_film_play",
                &json!({
                    "script": {"title": "Show", "beats": [{"type": "hold", "seconds": 1.0}]},
                    "validate_only": true
                })
            )
            .is_none()
        );
        assert!(
            validate_call(
                &tools,
                "spacewars_stage_session",
                &json!({"get_schema": true})
            )
            .is_none()
        );
        assert!(
            validate_call(
                &tools,
                "spacewars_stage_session",
                &json!({"request": {"op": "start", "title": "Take One", "snapshot": true}, "no_narration": true})
            )
            .is_none()
        );
        assert!(
            validate_call(
                &tools,
                "spacewars_stage_session",
                &json!({"request": {"op": "rewind", "to_bookmark": "intro", "snapshot": true}})
            )
            .is_none()
        );
        assert!(
            validate_call(
                &tools,
                "spacewars_stage_session",
                &json!({"request": {"op": "finish"}})
            )
            .is_none()
        );
        assert!(validate_call(&tools, "spacewars_stage_session", &json!({})).is_some());
        assert!(
            validate_call(
                &tools,
                "spacewars_stage_session",
                &json!({"get_schema": true, "request": {"op": "state"}})
            )
            .is_some()
        );
        assert!(
            validate_call(
                &tools,
                "spacewars_stage_session",
                &json!({"request": {"op": "state"}, "no_narration": true})
            )
            .is_some()
        );
        assert!(
            validate_call(
                &tools,
                "spacewars_stage_session",
                &json!({"request": {"op": "start", "title": "Bad", "snapshot_dir": "/tmp/escape"}})
            )
            .is_some()
        );
        assert!(
            validate_call(
                &tools,
                "spacewars_stage_session",
                &json!({"request": {"op": "finish", "output": "/tmp/escape.mp4"}})
            )
            .is_some()
        );
        assert!(
            validate_call(
                &tools,
                "spacewars_stage_session",
                &json!({"request": {"op": "finish", "save_script": "/tmp/escape.json"}})
            )
            .is_some()
        );
        assert!(
            validate_call(
                &tools,
                "spacewars_stage_session",
                &json!({"request": {"op": "bogus"}})
            )
            .is_some()
        );
        assert!(
            validate_call(
                &tools,
                "spacewars_stage_session",
                &json!({"request": {"op": "close", "snapshot": true}})
            )
            .is_some()
        );
        assert!(
            validate_call(
                &tools,
                "spacewars_stage_session",
                &json!({"request": {"op": "state", "extra": 1}})
            )
            .is_some()
        );
        assert!(
            validate_call(
                &tools,
                "spacewars_stage_session",
                &json!({"request": {"op": "snapshot", "extra": 1}})
            )
            .is_some()
        );
        assert!(
            validate_call(
                &tools,
                "spacewars_stage_session",
                &json!({"request": {"op": "close"}})
            )
            .is_none()
        );
        assert!(
            validate_call(
                &tools,
                "spacewars_stage_session",
                &json!({"request": {"op": "state", "request_id": 7}})
            )
            .is_some()
        );

        // N2: spacewars_scene_cue rejects non-object elements and beat+beats key collisions.
        assert!(
            validate_call(
                &tools,
                "spacewars_scene_cue",
                &json!({"cue": {"beat": {"type": "sfx", "sound": "rimshot"}}})
            )
            .is_none()
        );
        for bad_cue in [
            json!({"cue": {"beats": [1, false]}}),
            json!({"cue": {"beat": null, "beats": [{"type": "sfx"}]}}),
            json!({"cue": {"beat": "not-an-object"}}),
            json!({"cue": {"beats": []}}),
            json!({"cue": {"beat": {"type": "sfx"}, "interrupt_speech": "yes"}}),
        ] {
            assert!(
                validate_call(&tools, "spacewars_scene_cue", &bad_cue).is_some(),
                "expected invalid scene cue to fail validation: {bad_cue}"
            );
        }

        // N3: spacewars_scene_wait `any` validates recognized predicate fields & rejects empties.
        assert!(
            validate_call(
                &tools,
                "spacewars_scene_wait",
                &json!({"any": [{"name": "done", "speech_idle": true}, {"name": "ext", "future_flag": true}]})
            )
            .is_none()
        );
        for bad_wait in [
            json!({"any": [{}]}),
            json!({"any": [{"name": "only_name"}]}),
            json!({"any": [{"speech_idle": 42}]}),
            json!({"any": [{"lease_terminal": true}]}),
            json!({"any": [{"lease_id": 7, "lease_terminal": true, "lease_status": "arrived"}]}),
            json!({"any": [{"tick_delta": 0}]}),
            json!({"any": [{"name": "\nbad\r", "speech_idle": true}]}),
        ] {
            assert!(
                validate_call(&tools, "spacewars_scene_wait", &bad_wait).is_some(),
                "expected invalid scene_wait.any to fail validation: {bad_wait}"
            );
        }
    }

    #[test]
    fn devbot_tools_validate_read_and_proposal_arguments() {
        let tools = ToolProfile::DevbotV1.tools(false);
        assert_eq!(tools.len(), 12);
        assert!(validate_call(&tools, "devbot_overview", &json!({})).is_none());
        assert!(validate_call(&tools, "devbot_goals", &json!({"include_all": true})).is_none());
        assert!(
            validate_call(
                &tools,
                "devbot_goals",
                &json!({"goal_id": "cedf0981-0000-0000-0000-000000000000"})
            )
            .is_none()
        );
        assert!(
            validate_call(
                &tools,
                "devbot_findings",
                &json!({"finding_id": "44444444-4444-4444-8444-444444444444"})
            )
            .is_none()
        );
        assert!(
            validate_call(
                &tools,
                "devbot_findings",
                &json!({"task_id": "11111111-1111-4111-8111-111111111111", "limit": 6})
            )
            .is_none()
        );
        assert!(
            validate_call(
                &tools,
                "devbot_read_file",
                &json!({"path": "docs/smb-mission.md", "start_line": 1, "end_line": 80})
            )
            .is_none()
        );
        assert!(
            validate_call(
                &tools,
                "devbot_search_files",
                &json!({"query": "cadence", "path_prefix": "docs", "max_matches": 20})
            )
            .is_none()
        );
        assert!(
            validate_call(
                &tools,
                "devbot_propose_action",
                &json!({
                    "action": "goal_approve",
                    "input": {"goal_id": "cedf0981-0000-0000-0000-000000000000", "priority": 1},
                    "rationale": "Promote Goal 3 to top priority."
                })
            )
            .is_none()
        );
        assert!(
            validate_call(
                &tools,
                "devbot_propose_action",
                &json!({
                    "action": "work",
                    "task_id": "cedf0981-0000-0000-0000-000000000001",
                    "input": {"instruction": "Revert ONLY out-of-scope edits."},
                    "rationale": "Clean up out-of-scope file edits without manual checkout changes."
                })
            )
            .is_none()
        );
        assert!(
            validate_call(
                &tools,
                "devbot_propose_action",
                &json!({
                    "action": "archive_released",
                    "input": {"keep_recent": 10},
                    "rationale": "Delete older released local execution journals to free inventory slots."
                })
            )
            .is_none()
        );
        assert!(
            validate_call(
                &tools,
                "devbot_propose_action",
                &json!({
                    "action": "shell_exec",
                    "input": {},
                    "rationale": "invalid action"
                })
            )
            .is_some()
        );
        assert!(
            validate_call(
                &tools,
                "devbot_propose_action",
                &json!({
                    "action": "queue_note",
                    "input": "not-an-object",
                    "rationale": "bad input type"
                })
            )
            .is_some()
        );
    }
}
