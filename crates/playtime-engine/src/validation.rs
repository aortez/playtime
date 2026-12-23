//! Common response/tool schema validation, independent of conversation policy.
use serde_json::Value;

pub(crate) fn validate_call(tools: &[Value], name: &str, arguments: &Value) -> Option<String> {
    let schema = tools.iter().find(|tool| tool["function"]["name"] == name);
    let (Some(tool), Some(arguments)) = (schema, arguments.as_object()) else {
        return Some("Unknown tool or invalid arguments object".into());
    };
    validate_object(&tool["function"]["parameters"], arguments)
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
        assert!(validate_call(&tools, "goto", &json!({"x_m":"bad"})).is_some());
        assert!(validate_call(&tools, "goto", &json!({"unknown_key":1})).is_some());
        assert!(
            validate_call(
                &tools,
                "orbit_landmark",
                &json!({"landmark":"bottle","radius_m":0.32,"clockwise":true,"dry_run":false})
            )
            .is_none()
        );
        assert!(validate_call(&tools, "orbit_landmark", &json!({"clockwise":"yes"})).is_some());
    }
}
