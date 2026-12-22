mod support;
use playtime_core::RequestPurpose;
use playtime_engine::Outcome;
use playtime_strata::*;
use serde_json::{Value, json};
use support::*;

fn decode(stream: &Stream) -> Result<Completion> {
    let mut decoder = Decoder::new(MODEL, Limits::default()).unwrap();
    decoder.push(&stream.bytes())?;
    decoder.finish()
}

#[test]
fn fragmented_reasoning_and_multiple_calls_round_trip_into_stateless_followup() {
    let mut stream = Stream::new();
    stream.item("reasoning", "Check café 🐦.", "completed");
    stream.item("function_call", r#"{"path":"a"}"#, "completed");
    stream.item("function_call", r#"{"path":"b"}"#, "completed");
    stream.terminal("completed");
    for size in [1, 2, 3, 7, 1024, usize::MAX] {
        let mut d = Decoder::new(MODEL, Limits::default()).unwrap();
        let mut chunks = Vec::new();
        for chunk in stream.bytes().chunks(size) {
            d.push(chunk).unwrap();
            chunks.extend(
                d.take_events()
                    .into_iter()
                    .filter_map(|e| e.controller_chunk()),
            );
        }
        assert!(!chunks.is_empty());
        let done = d.finish().unwrap();
        assert_eq!(done.response.generated_tokens, Some(40));
        assert_eq!(done.response.prompt_tokens, Some(200));
        assert_eq!(done.cached_input_tokens, Some(12));
        assert_eq!(done.reasoning_tokens, Some(20));
        assert_eq!(done.finish_reason, "tool_calls");
        let mut req = request();
        req.messages.push(done.response.message);
        req.messages
            .push(json!({"role":"tool","tool_name":"read_file","content":"first"}));
        req.messages
            .push(json!({"role":"tool","tool_name":"read_file","content":"second"}));
        let body: Value =
            serde_json::from_slice(&encode_request(&req, &lock(), &Limits::default()).unwrap())
                .unwrap();
        assert_eq!(body["input"][1]["content"][0]["text"], "Check café 🐦.");
        assert_eq!(body["input"][3]["call_id"], "call_1");
        assert_eq!(body["input"][5]["call_id"], "call_1");
        assert_eq!(body["input"][6]["call_id"], "call_2");
        assert_eq!(body["input"][3]["arguments"], r#"{"path":"a"}"#);
        assert_eq!(body["tools"][0]["name"], "read_file");
        assert_eq!(body["store"], false);
        assert!(body.get("previous_response_id").is_none());
    }
}

#[test]
fn responses_tools_keep_sorted_keys() {
    // Only llama-server requests reorder their tools.
    let sent = encode_request(&request(), &lock(), &Limits::default()).unwrap();
    let sent = String::from_utf8(sent).unwrap();
    let expected = concat!(
        r#""tools":[{"description":"Read file","name":"read_file","parameters":{"#,
        r#""properties":{"path":{"type":"string"}},"required":["path"],"type":"object"},"#,
        r#""type":"function"}]"#,
    );
    assert!(sent.contains(expected), "{sent}");
}

#[test]
fn only_terminal_usage_settles_a_parser_rejection_and_incomplete_calls_never_execute() {
    for (args, status) in [
        ("{", "completed"),
        ("[]", "completed"),
        (r#"{"path":"a"}"#, "incomplete"),
    ] {
        let mut stream = Stream::new();
        stream.item("function_call", args, status);
        stream.terminal("completed");
        let error = decode(&stream).unwrap_err();
        assert_eq!(error.kind, FailureKind::ToolParse);
        assert_eq!(error.generated_tokens, Some(40));
        let result = CallResult {
            completion: Err(error),
            remote: RemoteState::TerminalObserved,
            partial: Value::Null,
            received_bytes: 0,
        };
        assert!(matches!(
            result.into_outcome(),
            Outcome::ModelParseError {
                generated_tokens: 40,
                ..
            }
        ));
        stream.events.last_mut().unwrap()["response"]["usage"] = Value::Null;
        assert_eq!(decode(&stream).unwrap_err().generated_tokens, None);
    }
    let mut stream = Stream::new();
    stream.item("function_call", "{", "incomplete");
    stream.terminal("incomplete");
    let done = decode(&stream).unwrap();
    assert_eq!(done.finish_reason, "length");
    assert_eq!(done.response.message["tool_calls"], json!([]));
    assert_eq!(done.response.generated_tokens, Some(40));
}

#[test]
fn unknown_usage_stays_unknown_and_contradictory_usage_is_rejected() {
    let mut stream = answer();
    stream.events.last_mut().unwrap()["response"]["usage"] = Value::Null;
    let done = decode(&stream).unwrap();
    assert_eq!(done.response.generated_tokens, None);
    assert_eq!(done.response.prompt_tokens, None);
    for (key, value) in [
        ("output_tokens", json!(-1)),
        ("total_tokens", json!(999)),
        ("output_tokens_details", json!({"reasoning_tokens":"40"})),
        ("input_tokens_details", json!({"cached_tokens":201})),
    ] {
        let mut stream = answer();
        stream.events.last_mut().unwrap()["response"]["usage"][key] = value;
        assert_eq!(decode(&stream).unwrap_err().kind, FailureKind::Protocol);
    }
}

#[test]
fn malformed_identity_order_or_terminal_snapshot_cannot_authorize_tools() {
    for case in 0..8 {
        let mut stream = answer();
        match case {
            0 => stream.events[1]["sequence_number"] = json!(0),
            1 => stream.events[1]["response"]["model"] = json!("other"),
            2 => stream.events[4]["item_id"] = json!("other"),
            3 => {
                stream.events.last_mut().unwrap()["response"]["output"][0]["content"][0]["text"] =
                    json!("changed")
            }
            4 => stream.events[2]["item"]["type"] = json!("custom_tool_call"),
            5 => stream.events[2]["output_index"] = json!(2),
            6 => {
                let last = stream.events.last().unwrap().clone();
                stream.events.push(last);
            }
            _ => {
                stream.events.pop();
            }
        }
        assert!(decode(&stream).is_err(), "case {case}");
    }
}

#[test]
fn partial_evidence_survives_a_bad_frame_in_the_same_read_and_decoder_stays_failed() {
    let mut stream = answer();
    stream.events.truncate(5);
    let mut bytes = stream.bytes();
    bytes.extend_from_slice(b"event: broken\ndata: {\n\n");
    let mut decoder = Decoder::new(MODEL, Limits::default()).unwrap();
    assert!(decoder.push(&bytes).is_err());
    assert_eq!(decoder.take_events().len(), 5);
    assert_eq!(decoder.partial()["items"][0]["text"], "h");
    assert!(decoder.push(&[]).is_err());
    assert!(decoder.finish().is_err());
}

#[test]
fn keepalives_multiline_data_and_all_transport_bounds_are_enforced() {
    let bytes = answer().bytes();
    let text = String::from_utf8(bytes)
        .unwrap()
        .replace("data: {", "data: {\ndata: ");
    let mut d = Decoder::new(MODEL, Limits::default()).unwrap();
    d.push(b": keep-alive\r\n\r\n").unwrap();
    d.push(text.as_bytes()).unwrap();
    assert_eq!(d.finish().unwrap().response.message["content"], "héllo");
    for limits in [
        Limits {
            event_bytes: 10,
            ..Limits::default()
        },
        Limits {
            response_bytes: 10,
            ..Limits::default()
        },
        Limits {
            assembled_bytes: 3,
            ..Limits::default()
        },
        Limits {
            events: 3,
            ..Limits::default()
        },
    ] {
        let mut d = Decoder::new(MODEL, limits).unwrap();
        assert_eq!(
            d.push(&answer().bytes()).unwrap_err().kind,
            FailureKind::ByteLimit
        );
    }
    let mut d = Decoder::new(MODEL, Limits::default()).unwrap();
    d.push(&answer().bytes()).unwrap();
    d.push(b"data: {").unwrap();
    assert!(d.finish().is_err());
}

#[test]
fn a_memento_handoff_offers_only_end_session_and_its_call_round_trips() {
    // The handoff turn offers only the contract's last tool, at the work level of thinking.
    let tools: Vec<Value> =
        serde_json::from_str(include_str!("../../playtime-engine/src/tools.json")).unwrap();
    let mut req = request();
    req.purpose = RequestPurpose::Handoff;
    req.maximum_tokens = 2048;
    req.context_reserve = 4096;
    req.tools = vec![tools.last().unwrap().clone()];
    req.messages = vec![
        json!({"role":"system","content":"Work in the owned workshop."}),
        json!({"role":"user","content":"Inspect the file."}),
        json!({"role":"assistant","content":"","thinking":"Read it first.",
            "tool_calls":[{"function":{"name":"read_file","arguments":{"path":"/work/a"}}}]}),
        json!({"role":"tool","tool_name":"read_file","content":"contents"}),
        json!({"role":"user","content":"The session is ending. Call end_session with your memento."}),
    ];
    let mut high = lock();
    high.settings.thinking = Thinking::High;
    let body: Value =
        serde_json::from_slice(&encode_request(&req, &high, &Limits::default()).unwrap()).unwrap();
    assert_eq!(body["reasoning"]["effort"], "high");
    assert_eq!(body["max_output_tokens"], 2048);
    assert_eq!(body["tools"].as_array().unwrap().len(), 1);
    assert_eq!(
        (&body["tools"][0]["type"], &body["tools"][0]["name"]),
        (&json!("function"), &json!("end_session"))
    );
    let kinds: Vec<_> = body["input"]
        .as_array()
        .unwrap()
        .iter()
        .map(|item| item["type"].as_str().unwrap())
        .collect();
    assert_eq!(
        kinds,
        [
            "message",
            "message",
            "reasoning",
            "message",
            "function_call",
            "function_call_output",
            "message"
        ]
    );
    assert_eq!(body["input"][4]["call_id"], "playtime_2_0");
    assert_eq!(body["input"][5]["call_id"], "playtime_2_0");
    // The reply is one end_session call that carries the memento.
    let mut stream = Stream::new();
    stream.item("reasoning", "Summarize.", "completed");
    stream.named(
        "function_call",
        "end_session",
        r#"{"memento":"Read /work/a; next, fix it."}"#,
        "completed",
    );
    stream.terminal("completed");
    let done = decode(&stream).unwrap();
    assert_eq!(done.finish_reason, "tool_calls");
    let call = &done.response.message["tool_calls"][0]["function"];
    assert_eq!(call["name"], "end_session");
    assert_eq!(call["arguments"]["memento"], "Read /work/a; next, fix it.");
    assert_eq!(done.response.generated_tokens, Some(40));
    // A memento cut off at its token cap ends with "length" and no call.
    let mut stream = Stream::new();
    stream.named(
        "function_call",
        "end_session",
        r#"{"memento":"Read"#,
        "incomplete",
    );
    stream.terminal("incomplete");
    let done = decode(&stream).unwrap();
    assert_eq!(done.finish_reason, "length");
    assert_eq!(done.response.message["tool_calls"], json!([]));
}

#[test]
fn requests_freeze_thinking_and_reject_unbounded_or_broken_tool_history() {
    let mut req = request();
    req.purpose = RequestPurpose::Compaction;
    let body: Value =
        serde_json::from_slice(&encode_request(&req, &lock(), &Limits::default()).unwrap())
            .unwrap();
    assert_eq!(body["reasoning"]["effort"], "none");
    assert_eq!(body["seed"], 42);
    for maximum in [0, u64::MAX, 163840] {
        req.maximum_tokens = maximum;
        assert!(encode_request(&req, &lock(), &Limits::default()).is_err());
    }
    let mut req = request();
    req.messages
        .push(json!({"role":"tool","tool_name":"read_file","content":"orphan"}));
    assert!(encode_request(&req, &lock(), &Limits::default()).is_err());
    let mut req = request();
    req.messages.push(json!({"role":"assistant","tool_calls":[{"id":"a","function":{"name":"read_file","arguments":{}}}]}));
    assert!(encode_request(&req, &lock(), &Limits::default()).is_err());
    req.messages
        .push(json!({"role":"tool","tool_name":"exec","content":"wrong"}));
    assert!(encode_request(&req, &lock(), &Limits::default()).is_err());
    let mut changed = lock();
    changed.settings.thinking = Thinking::High;
    assert_ne!(
        lock().fingerprint().unwrap(),
        changed.fingerprint().unwrap()
    );
    changed.host.quantization = "different".into();
    assert_ne!(
        lock().fingerprint().unwrap(),
        changed.fingerprint().unwrap()
    );
    assert!(
        encode_request(
            &request(),
            &lock(),
            &Limits {
                request_bytes: 2,
                ..Limits::default()
            }
        )
        .is_err()
    );
}

#[test]
fn basalt_080_requests_suppress_duplicate_summary_channel_and_decoder_accepts_summary_events() {
    let deepseek: ModelLock = serde_json::from_str(include_str!(
        "../../../models/bird-basalt-deepseek-1214-v1.lock.json"
    ))
    .unwrap();
    deepseek.validate().unwrap();
    let body: Value =
        serde_json::from_slice(&encode_request(&request(), &deepseek, &Limits::default()).unwrap())
            .unwrap();
    assert_eq!(body["reasoning"]["effort"], "low");
    assert_eq!(body["reasoning"]["summary"], "none");
    assert_eq!(body["relaxed_drafting"], false);

    // Even if a server emits the Basalt 0.8.0 reasoning summary channel, the
    // strict decoder validates and accepts those events cleanly.
    let mut stream = Stream::new();
    stream.event(json!({
        "type": "response.output_item.added",
        "output_index": 0,
        "item": {
            "id": "rs_1",
            "type": "reasoning",
            "status": "in_progress",
            "summary": [{"type": "summary_text", "text": ""}],
            "content": [{"type": "reasoning_text", "text": ""}]
        }
    }));
    stream.event(json!({
        "type": "response.reasoning_summary_part.added",
        "item_id": "rs_1",
        "output_index": 0,
        "summary_index": 0,
        "part": {"type": "summary_text", "text": ""}
    }));
    stream.event(json!({
        "type": "response.reasoning_text.delta",
        "item_id": "rs_1",
        "output_index": 0,
        "content_index": 0,
        "delta": "step 1"
    }));
    stream.event(json!({
        "type": "response.reasoning_summary_text.delta",
        "item_id": "rs_1",
        "output_index": 0,
        "summary_index": 0,
        "delta": "step 1"
    }));
    stream.event(json!({
        "type": "response.reasoning_text.done",
        "item_id": "rs_1",
        "output_index": 0,
        "content_index": 0,
        "text": "step 1"
    }));
    stream.event(json!({
        "type": "response.reasoning_summary_text.done",
        "item_id": "rs_1",
        "output_index": 0,
        "summary_index": 0,
        "text": "step 1"
    }));
    stream.event(json!({
        "type": "response.reasoning_summary_part.done",
        "item_id": "rs_1",
        "output_index": 0,
        "summary_index": 0,
        "part": {"type": "summary_text", "text": "step 1"}
    }));
    let rs_done = json!({
        "id": "rs_1",
        "type": "reasoning",
        "status": "completed",
        "summary": [{"type": "summary_text", "text": "step 1"}],
        "content": [{"type": "reasoning_text", "text": "step 1"}]
    });
    stream.event(json!({
        "type": "response.output_item.done",
        "output_index": 0,
        "item": rs_done
    }));
    stream.output.push(rs_done);
    stream.item("message", "ok", "completed");
    stream.terminal("completed");
    let done = decode(&stream).unwrap();
    assert_eq!(done.response.message["thinking"], "step 1");
    assert_eq!(done.response.message["content"], "ok");
}

#[test]
fn multimodal_messages_encode_for_vision_llama_and_basalt_and_reject_text_only_llama() {
    let img_part = json!({
        "type": "image",
        "media_type": "image/jpeg",
        "data_base64": "/9j/4AAQ",
        "sha256": "0".repeat(64),
        "token_budget": 1024,
        "width": 640,
        "height": 480
    });
    let mut req = request();
    req.messages = vec![
        json!({"role": "system", "content": "Be concise."}),
        json!({
            "role": "user",
            "content": [
                {"type": "text", "text": "What do you see?"},
                img_part.clone()
            ]
        }),
        json!({
            "role": "assistant",
            "content": "",
            "tool_calls": [{
                "id": "call_1",
                "type": "function",
                "function": {"name": "look", "arguments": {}}
            }]
        }),
        json!({
            "role": "tool",
            "tool_name": "look",
            "content": [
                {"type": "text", "text": "{\"pan_deg\":0}"},
                img_part
            ]
        }),
    ];
    req.tools = vec![json!({
        "type": "function",
        "function": {
            "name": "look",
            "description": "Capture a view",
            "parameters": {"type": "object", "properties": {}}
        }
    })];

    // Text-only llama-server lock rejects image inputs.
    let text_llama: ModelLock = serde_json::from_str(include_str!(
        "../../../models/mario-llama-glimmer15-q4xl-v1.lock.json"
    ))
    .unwrap();
    assert!(!text_llama.identity.vision);
    let err = encode_request(&req, &text_llama, &Limits::default()).unwrap_err();
    assert_eq!(err.kind, FailureKind::Request);

    // Vision-enabled llama-server lock encodes Chat Completions image_url parts
    // on both user and tool messages.
    let mut vision_llama = text_llama.clone();
    vision_llama.identity.vision = true;
    let body: Value =
        serde_json::from_slice(&encode_request(&req, &vision_llama, &Limits::default()).unwrap())
            .unwrap();
    assert_eq!(
        body["messages"][1]["content"][1],
        json!({"type": "image_url", "image_url": {"url": "data:image/jpeg;base64,/9j/4AAQ"}})
    );
    assert_eq!(
        body["messages"][3]["content"][1],
        json!({"type": "image_url", "image_url": {"url": "data:image/jpeg;base64,/9j/4AAQ"}})
    );

    // Basalt Responses API encodes input_text / input_image parts.
    let basalt: ModelLock = serde_json::from_str(include_str!(
        "../../../models/bird-basalt-glimmer15-v1.lock.json"
    ))
    .unwrap();
    let resp_body: Value =
        serde_json::from_slice(&encode_request(&req, &basalt, &Limits::default()).unwrap())
            .unwrap();
    assert_eq!(
        resp_body["input"][1]["content"][1],
        json!({"type": "input_image", "image_url": "data:image/jpeg;base64,/9j/4AAQ"})
    );
    assert_eq!(
        resp_body["input"][4]["output"][1],
        json!({"type": "input_image", "image_url": "data:image/jpeg;base64,/9j/4AAQ"})
    );
}
