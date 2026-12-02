//! Chat Completions → Responses request translation.
//!
//! Decision D1 in `docs/plans/2026-12-01-m0-agent-integration.md`: the chat
//! entry point does not get its own routing state machine. It produces a
//! Responses-shaped request, hands it to `gateway::execute`, and translates the
//! resulting event stream back on the way out.
//!
//! Two rules matter for correctness:
//!
//! 1. Parameters the gateway cannot honour are rejected with
//!    `400 unsupported_parameter` instead of being dropped. Silently dropping
//!    makes a client believe `seed`/`logprobs` took effect.
//! 2. The internal request always sets `stream: true`. The adapter layer for
//!    `wire_api = chat` and `wire_api = messages` only emits streaming Responses
//!    events, so a non-streaming client is served by aggregating internally and
//!    returning one JSON body.

use serde_json::{Map, Value, json};

use crate::error::GatewayError;

/// Chat-only parameters that have no Responses equivalent in v1.0.0.
const UNSUPPORTED_PARAMS: &[&str] = &[
    "logprobs",
    "top_logprobs",
    "seed",
    "presence_penalty",
    "frequency_penalty",
    "user",
];

/// A validated chat request, already converted to the Responses shape.
pub struct ChatIngress {
    /// Responses-shaped request handed to `gateway::execute`.
    pub request: Value,
    /// Client-facing model name (not the upstream model).
    pub model: String,
    /// Whether the client asked for `text/event-stream`.
    pub stream: bool,
}

pub fn to_responses_request(body: &Value) -> Result<ChatIngress, GatewayError> {
    let object = body
        .as_object()
        .ok_or_else(|| GatewayError::bad_request("request body must be a JSON object"))?;

    let model = object
        .get("model")
        .and_then(Value::as_str)
        .filter(|model| !model.is_empty())
        .map(str::to_string)
        .ok_or_else(|| GatewayError::bad_request("missing `model`"))?;

    reject_unsupported_params(object)?;

    // The gateway is stateless by contract; the chat entry must not be a hole in
    // that contract. `gateway::execute` also checks this, but rejecting here
    // keeps the error tied to the entry point the client actually called.
    if object.get("previous_response_id").is_some() {
        return Err(GatewayError::bad_request(
            "`previous_response_id` is not supported by this stateless gateway; send the full \
             message history instead",
        ));
    }

    let stream = object
        .get("stream")
        .and_then(Value::as_bool)
        .unwrap_or(false);

    let mut input = Vec::new();
    let mut instructions = Vec::new();
    let messages = object
        .get("messages")
        .and_then(Value::as_array)
        .ok_or_else(|| GatewayError::bad_request("`messages` must be an array"))?;
    if messages.is_empty() {
        return Err(GatewayError::bad_request("`messages` must not be empty"));
    }

    for (position, message) in messages.iter().enumerate() {
        translate_message(message, position, &mut instructions, &mut input)?;
    }

    let mut request = Map::new();
    request.insert("model".to_string(), Value::String(model.clone()));
    if !instructions.is_empty() {
        request.insert(
            "instructions".to_string(),
            Value::String(instructions.join("\n\n")),
        );
    }
    request.insert("input".to_string(), Value::Array(input));
    // Internal transport is always streaming; `stream` above decides encoding.
    request.insert("stream".to_string(), Value::Bool(true));
    // Router never stores responses upstream, so the request is replayable.
    request.insert("store".to_string(), Value::Bool(false));

    if let Some(tools) = translate_tools(object.get("tools"))? {
        request.insert("tools".to_string(), tools);
    }
    if let Some(tool_choice) = translate_tool_choice(object.get("tool_choice"))? {
        request.insert("tool_choice".to_string(), tool_choice);
    }
    if let Some(max_output_tokens) = max_output_tokens(object) {
        request.insert(
            "max_output_tokens".to_string(),
            Value::Number(max_output_tokens.into()),
        );
    }
    for name in ["temperature", "top_p", "stop", "parallel_tool_calls"] {
        if let Some(value) = object.get(name)
            && !value.is_null()
        {
            request.insert(name.to_string(), value.clone());
        }
    }
    if let Some(text) = translate_response_format(object.get("response_format"))? {
        request.insert("text".to_string(), text);
    }

    Ok(ChatIngress {
        request: Value::Object(request),
        model,
        stream,
    })
}

fn reject_unsupported_params(object: &Map<String, Value>) -> Result<(), GatewayError> {
    for name in UNSUPPORTED_PARAMS {
        if let Some(value) = object.get(*name)
            && !value.is_null()
        {
            return Err(GatewayError::unsupported_parameter(
                *name,
                format!("`{name}` is not supported by this gateway and will not be forwarded"),
            ));
        }
    }
    if let Some(n) = object.get("n").and_then(Value::as_u64)
        && n > 1
    {
        return Err(GatewayError::unsupported_parameter(
            "n",
            "only `n = 1` is supported",
        ));
    }
    Ok(())
}

fn max_output_tokens(object: &Map<String, Value>) -> Option<u64> {
    object
        .get("max_completion_tokens")
        .and_then(Value::as_u64)
        .or_else(|| object.get("max_tokens").and_then(Value::as_u64))
}

fn translate_message(
    message: &Value,
    position: usize,
    instructions: &mut Vec<String>,
    input: &mut Vec<Value>,
) -> Result<(), GatewayError> {
    let role = message.get("role").and_then(Value::as_str).ok_or_else(|| {
        GatewayError::bad_request(format!("messages[{position}] is missing `role`"))
    })?;
    let param = format!("messages[{position}]");

    match role {
        "system" | "developer" => {
            if let Some(text) = content_text(message.get("content"), &param)? {
                instructions.push(text);
            }
        }
        "user" => {
            let content = content_parts(message.get("content"), &param, "input_text")?;
            if content.is_empty() {
                return Err(GatewayError::bad_request(format!(
                    "`{param}.content` must not be empty"
                )));
            }
            input.push(json!({
                "type": "message",
                "role": "user",
                "content": content,
            }));
        }
        "assistant" => {
            if let Some(text) = content_text(message.get("content"), &param)?
                && !text.is_empty()
            {
                input.push(json!({
                    "type": "message",
                    "role": "assistant",
                    "content": [{"type": "output_text", "text": text}],
                }));
            }
            if let Some(tool_calls) = message.get("tool_calls").and_then(Value::as_array) {
                for (index, call) in tool_calls.iter().enumerate() {
                    let call_id = call
                        .get("id")
                        .and_then(Value::as_str)
                        .filter(|id| !id.is_empty())
                        .ok_or_else(|| {
                            GatewayError::bad_request(format!(
                                "`{param}.tool_calls[{index}].id` is required"
                            ))
                        })?;
                    let name = call
                        .pointer("/function/name")
                        .and_then(Value::as_str)
                        .filter(|name| !name.is_empty())
                        .ok_or_else(|| {
                            GatewayError::bad_request(format!(
                                "`{param}.tool_calls[{index}].function.name` is required"
                            ))
                        })?;
                    let arguments = call
                        .pointer("/function/arguments")
                        .and_then(Value::as_str)
                        .unwrap_or("{}");
                    input.push(json!({
                        "type": "function_call",
                        "call_id": call_id,
                        "name": name,
                        "arguments": arguments,
                    }));
                }
            }
        }
        "tool" | "function" => {
            let call_id = message
                .get("tool_call_id")
                .and_then(Value::as_str)
                .filter(|id| !id.is_empty())
                .ok_or_else(|| {
                    GatewayError::bad_request(format!("`{param}.tool_call_id` is required"))
                })?;
            let output = content_text(message.get("content"), &param)?.unwrap_or_default();
            input.push(json!({
                "type": "function_call_output",
                "call_id": call_id,
                "output": output,
            }));
        }
        other => {
            return Err(GatewayError::bad_request(format!(
                "`{param}.role` = `{other}` is not supported"
            )));
        }
    }
    Ok(())
}

/// Flatten message content into plain text, rejecting media inputs.
fn content_text(content: Option<&Value>, param: &str) -> Result<Option<String>, GatewayError> {
    let Some(content) = content else {
        return Ok(None);
    };
    match content {
        Value::Null => Ok(None),
        Value::String(text) => Ok(Some(text.clone())),
        Value::Array(parts) => {
            let mut out = Vec::new();
            for (index, part) in parts.iter().enumerate() {
                match part.get("type").and_then(Value::as_str) {
                    Some("text" | "input_text" | "output_text") => {
                        if let Some(text) = part.get("text").and_then(Value::as_str) {
                            out.push(text.to_string());
                        }
                    }
                    Some("image_url" | "input_image") => {
                        return Err(GatewayError::unsupported_content(
                            format!("{param}.content[{index}]"),
                            "image input is not supported by this gateway yet",
                        ));
                    }
                    Some("input_audio" | "audio") => {
                        return Err(GatewayError::unsupported_content(
                            format!("{param}.content[{index}]"),
                            "audio input is not supported by this gateway yet",
                        ));
                    }
                    Some(_) | None => {}
                }
            }
            if out.is_empty() {
                Ok(None)
            } else {
                Ok(Some(out.join("\n")))
            }
        }
        other => Ok(Some(other.to_string())),
    }
}

/// Convert content into Responses content parts of `text_type`.
fn content_parts(
    content: Option<&Value>,
    param: &str,
    text_type: &str,
) -> Result<Vec<Value>, GatewayError> {
    let Some(content) = content else {
        return Ok(Vec::new());
    };
    match content {
        Value::Null => Ok(Vec::new()),
        Value::String(text) => Ok(vec![json!({"type": text_type, "text": text})]),
        Value::Array(parts) => {
            let mut out = Vec::new();
            for (index, part) in parts.iter().enumerate() {
                match part.get("type").and_then(Value::as_str) {
                    Some("text" | "input_text" | "output_text") => {
                        if let Some(text) = part.get("text").and_then(Value::as_str) {
                            out.push(json!({"type": text_type, "text": text}));
                        }
                    }
                    Some("image_url" | "input_image") => {
                        return Err(GatewayError::unsupported_content(
                            format!("{param}.content[{index}]"),
                            "image input is not supported by this gateway yet",
                        ));
                    }
                    Some("input_audio" | "audio") => {
                        return Err(GatewayError::unsupported_content(
                            format!("{param}.content[{index}]"),
                            "audio input is not supported by this gateway yet",
                        ));
                    }
                    Some(_) | None => {}
                }
            }
            Ok(out)
        }
        other => Ok(vec![json!({"type": text_type, "text": other.to_string()})]),
    }
}

fn translate_tools(tools: Option<&Value>) -> Result<Option<Value>, GatewayError> {
    let Some(tools) = tools else {
        return Ok(None);
    };
    let Some(tools) = tools.as_array() else {
        return Err(GatewayError::bad_request("`tools` must be an array"));
    };
    if tools.is_empty() {
        return Ok(None);
    }

    let mut out = Vec::with_capacity(tools.len());
    for (index, tool) in tools.iter().enumerate() {
        match tool.get("type").and_then(Value::as_str) {
            Some("function") => {
                let function = tool.get("function").ok_or_else(|| {
                    GatewayError::bad_request(format!("`tools[{index}].function` is required"))
                })?;
                let name = function
                    .get("name")
                    .and_then(Value::as_str)
                    .filter(|name| !name.is_empty())
                    .ok_or_else(|| {
                        GatewayError::bad_request(format!(
                            "`tools[{index}].function.name` is required"
                        ))
                    })?;
                let mut translated = Map::new();
                translated.insert("type".to_string(), Value::String("function".to_string()));
                translated.insert("name".to_string(), Value::String(name.to_string()));
                for field in ["description", "parameters", "strict"] {
                    if let Some(value) = function.get(field)
                        && !value.is_null()
                    {
                        translated.insert(field.to_string(), value.clone());
                    }
                }
                out.push(Value::Object(translated));
            }
            other => {
                return Err(GatewayError::unsupported_parameter(
                    format!("tools[{index}]"),
                    format!(
                        "tool type `{}` is not supported; only `function` tools are accepted",
                        other.unwrap_or("<missing>")
                    ),
                ));
            }
        }
    }
    Ok(Some(Value::Array(out)))
}

fn translate_tool_choice(choice: Option<&Value>) -> Result<Option<Value>, GatewayError> {
    let Some(choice) = choice else {
        return Ok(None);
    };
    match choice {
        Value::Null => Ok(None),
        Value::String(mode) => match mode.as_str() {
            "auto" | "none" | "required" => Ok(Some(Value::String(mode.clone()))),
            other => Err(GatewayError::unsupported_parameter(
                "tool_choice",
                format!("`tool_choice` = `{other}` is not supported"),
            )),
        },
        Value::Object(object) => {
            let name = object
                .get("function")
                .and_then(Value::as_object)
                .and_then(|function| function.get("name"))
                .and_then(Value::as_str)
                .or_else(|| object.get("name").and_then(Value::as_str))
                .ok_or_else(|| {
                    GatewayError::unsupported_parameter(
                        "tool_choice",
                        "`tool_choice` object must name a function",
                    )
                })?;
            Ok(Some(json!({"type": "function", "name": name})))
        }
        _ => Err(GatewayError::unsupported_parameter(
            "tool_choice",
            "`tool_choice` must be a string or an object",
        )),
    }
}

fn translate_response_format(format: Option<&Value>) -> Result<Option<Value>, GatewayError> {
    let Some(format) = format else {
        return Ok(None);
    };
    let Some(kind) = format.get("type").and_then(Value::as_str) else {
        return Ok(None);
    };
    match kind {
        "text" => Ok(None),
        "json_object" => Ok(Some(json!({"format": {"type": "json_object"}}))),
        "json_schema" => {
            let schema = format.get("json_schema").ok_or_else(|| {
                GatewayError::bad_request("`response_format.json_schema` is required")
            })?;
            let name = schema
                .get("name")
                .and_then(Value::as_str)
                .unwrap_or("response");
            let mut translated = Map::new();
            translated.insert("type".to_string(), Value::String("json_schema".to_string()));
            translated.insert("name".to_string(), Value::String(name.to_string()));
            if let Some(value) = schema.get("schema") {
                translated.insert("schema".to_string(), value.clone());
            }
            if let Some(strict) = schema.get("strict") {
                translated.insert("strict".to_string(), strict.clone());
            }
            Ok(Some(json!({"format": Value::Object(translated)})))
        }
        other => Err(GatewayError::unsupported_parameter(
            "response_format.type",
            format!("`response_format.type` = `{other}` is not supported"),
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn translate(value: Value) -> ChatIngress {
        to_responses_request(&value).expect("request should translate")
    }

    #[test]
    fn maps_roles_history_and_tool_calls_in_order() {
        let ingress = translate(json!({
            "model": "tomato-chat",
            "messages": [
                {"role": "system", "content": "You are Codex."},
                {"role": "developer", "content": [{"type": "text", "text": "Be brief."}]},
                {"role": "user", "content": "list files"},
                {"role": "assistant", "content": null, "tool_calls": [
                    {"id": "call_1", "type": "function", "function": {"name": "exec_command", "arguments": "{\"cmd\":\"ls\"}"}}
                ]},
                {"role": "tool", "tool_call_id": "call_1", "content": "a.txt"},
                {"role": "assistant", "content": "done"},
                {"role": "user", "content": [{"type": "text", "text": "thanks"}]}
            ]
        }));

        assert_eq!(ingress.model, "tomato-chat");
        assert!(!ingress.stream);
        let request = &ingress.request;
        assert_eq!(request["instructions"], "You are Codex.\n\nBe brief.");
        assert_eq!(request["stream"], true);
        assert_eq!(request["store"], false);

        let input = request["input"].as_array().unwrap();
        assert_eq!(input.len(), 5);
        assert_eq!(input[0]["type"], "message");
        assert_eq!(input[0]["role"], "user");
        assert_eq!(input[0]["content"][0]["type"], "input_text");
        assert_eq!(input[1]["type"], "function_call");
        assert_eq!(input[1]["call_id"], "call_1");
        assert_eq!(input[1]["name"], "exec_command");
        assert_eq!(input[2]["type"], "function_call_output");
        assert_eq!(input[2]["call_id"], "call_1");
        assert_eq!(input[2]["output"], "a.txt");
        assert_eq!(input[3]["type"], "message");
        assert_eq!(input[3]["role"], "assistant");
        assert_eq!(input[3]["content"][0]["type"], "output_text");
        assert_eq!(input[4]["role"], "user");
    }

    #[test]
    fn maps_parameters_and_flattens_function_tools() {
        let ingress = translate(json!({
            "model": "tomato-chat",
            "stream": true,
            "messages": [{"role": "user", "content": "hi"}],
            "max_tokens": 256,
            "temperature": 0.2,
            "top_p": 0.9,
            "stop": ["END"],
            "parallel_tool_calls": false,
            "tools": [{
                "type": "function",
                "function": {
                    "name": "exec_command",
                    "description": "run",
                    "parameters": {"type": "object", "properties": {"cmd": {"type": "string"}}},
                    "strict": true
                }
            }],
            "tool_choice": {"type": "function", "function": {"name": "exec_command"}},
            "response_format": {
                "type": "json_schema",
                "json_schema": {"name": "answer", "schema": {"type": "object"}, "strict": true}
            }
        }));

        assert!(ingress.stream);
        let request = &ingress.request;
        assert_eq!(request["max_output_tokens"], 256);
        assert_eq!(request["temperature"], 0.2);
        assert_eq!(request["top_p"], 0.9);
        assert_eq!(request["stop"][0], "END");
        assert_eq!(request["parallel_tool_calls"], false);
        assert_eq!(request["tools"][0]["type"], "function");
        assert_eq!(request["tools"][0]["name"], "exec_command");
        assert_eq!(request["tools"][0]["parameters"]["type"], "object");
        assert_eq!(request["tools"][0]["strict"], true);
        assert_eq!(
            request["tool_choice"],
            json!({"type": "function", "name": "exec_command"})
        );
        assert_eq!(request["text"]["format"]["type"], "json_schema");
        assert_eq!(request["text"]["format"]["name"], "answer");
    }

    #[test]
    fn prefers_max_completion_tokens_over_max_tokens() {
        let ingress = translate(json!({
            "model": "m",
            "messages": [{"role": "user", "content": "hi"}],
            "max_tokens": 10,
            "max_completion_tokens": 20
        }));
        assert_eq!(ingress.request["max_output_tokens"], 20);
    }

    #[test]
    fn rejects_image_content() {
        let error = to_responses_request(&json!({
            "model": "m",
            "messages": [{"role": "user", "content": [
                {"type": "text", "text": "what is this"},
                {"type": "image_url", "image_url": {"url": "https://example/x.png"}}
            ]}]
        }))
        .err()
        .expect("image input must be rejected");
        assert_eq!(error.status, axum::http::StatusCode::BAD_REQUEST);
        assert_eq!(error.code, "unsupported_content");
        assert_eq!(error.param.as_deref(), Some("messages[0].content[1]"));
    }

    #[test]
    fn rejects_whitelisted_out_parameters_instead_of_dropping_them() {
        for param in [
            "logprobs",
            "seed",
            "presence_penalty",
            "frequency_penalty",
            "user",
        ] {
            let mut body = json!({
                "model": "m",
                "messages": [{"role": "user", "content": "hi"}]
            });
            body[param] = json!(1);
            let error = to_responses_request(&body)
                .err()
                .unwrap_or_else(|| panic!("`{param}` must be rejected"));
            assert_eq!(error.code, "unsupported_parameter", "param={param}");
            assert_eq!(error.param.as_deref(), Some(param));
        }

        let error = to_responses_request(&json!({
            "model": "m",
            "n": 2,
            "messages": [{"role": "user", "content": "hi"}]
        }))
        .err()
        .expect("n > 1 must be rejected");
        assert_eq!(error.code, "unsupported_parameter");
        assert_eq!(error.param.as_deref(), Some("n"));
    }

    #[test]
    fn rejects_previous_response_id() {
        let error = to_responses_request(&json!({
            "model": "m",
            "previous_response_id": "resp_1",
            "messages": [{"role": "user", "content": "hi"}]
        }))
        .err()
        .expect("previous_response_id must be rejected");
        assert_eq!(error.code, "invalid_request");
    }

    #[test]
    fn rejects_empty_messages_and_unknown_roles() {
        assert!(
            to_responses_request(&json!({"model": "m", "messages": []})).is_err(),
            "empty messages"
        );
        assert!(
            to_responses_request(&json!({
                "model": "m",
                "messages": [{"role": "critic", "content": "hi"}]
            }))
            .is_err(),
            "unknown role"
        );
    }
}
