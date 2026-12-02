//! Responses SSE → Chat Completions translation.
//!
//! This layer only ever sees bytes *after* `gateway::execute` has committed the
//! request to a provider. That ordering is deliberate: the first chat frame
//! (`{"role":"assistant"}`) must not reach the client before the upstream is
//! committed, otherwise "nothing started yet, retry is safe" and "broke
//! mid-stream, do not retry" become indistinguishable (spec §3.2).
//!
//! Two output modes share one event state machine:
//!
//! * `stream: true`  → `chat.completion.chunk` frames terminated by one `[DONE]`.
//! * `stream: false` → the frames are folded into a single `chat.completion`
//!   object. The gateway still talks to the upstream in streaming mode, because
//!   the Chat and Messages adapters only emit streaming Responses events.

use std::collections::BTreeMap;
use std::convert::Infallible;
use std::time::Duration;

use axum::http::{HeaderMap, HeaderValue};
use axum::response::sse::{Event, KeepAlive, Sse};
use axum::response::{IntoResponse, Response};
use futures_util::StreamExt;
use serde_json::{Value, json};

use crate::protocol::sse::{SseEvent, SseParser};

/// Maximum aggregated body for a non-streaming chat request (risk R-10).
const MAX_AGGREGATE_BYTES: usize = 8 * 1024 * 1024;

pub struct ChatMeta {
    /// Client-facing model name, echoed back on every frame.
    pub model: String,
    /// Whether the client asked for a stream.
    pub stream: bool,
    /// Field name used for reasoning deltas. Configurable per provider.
    pub reasoning_field: String,
}

/// One translated unit of output.
enum Frame {
    Chunk {
        delta: Value,
        finish_reason: Option<String>,
    },
    Usage(Value),
    Error {
        code: String,
        message: String,
    },
    Done,
}

/// Translates the Responses event stream produced by the gateway.
struct ChatStream {
    id: String,
    created: i64,
    model: String,
    reasoning_field: String,
    started: bool,
    finished: bool,
    done_emitted: bool,
    saw_tool_call: bool,
    /// Set once a text delta has been emitted. Used to decide whether a
    /// terminal-only upstream still needs its output replayed as deltas.
    saw_text: bool,
    /// upstream `output_index` → dense chat `tool_calls[].index`.
    ///
    /// OpenAI numbers tool calls from 0 and clients use the value as an array
    /// index. The upstream `output_index` also counts text items, so a reply
    /// that starts with prose would produce a gap at index 0. Remapping keeps
    /// the mapping stable *and* dense.
    tool_indices: BTreeMap<u64, u64>,
    next_tool_index: u64,
}

impl ChatStream {
    fn new(meta: ChatMeta) -> Self {
        Self {
            id: format!("chatcmpl-{}", uuid::Uuid::new_v4().simple()),
            created: now_unix(),
            model: meta.model,
            reasoning_field: meta.reasoning_field,
            started: false,
            finished: false,
            done_emitted: false,
            saw_tool_call: false,
            saw_text: false,
            tool_indices: BTreeMap::new(),
            next_tool_index: 0,
        }
    }

    fn assign_index(&mut self, output_index: u64) -> u64 {
        if let Some(index) = self.tool_indices.get(&output_index) {
            return *index;
        }
        let index = self.next_tool_index;
        self.next_tool_index += 1;
        self.tool_indices.insert(output_index, index);
        index
    }

    fn role_frame(&mut self, out: &mut Vec<Frame>) {
        if self.started {
            return;
        }
        self.started = true;
        out.push(Frame::Chunk {
            delta: json!({"role": "assistant", "content": ""}),
            finish_reason: None,
        });
    }

    fn apply(&mut self, event: &SseEvent) -> Vec<Frame> {
        if self.finished {
            return Vec::new();
        }
        // The upstream `[DONE]` sentinel carries no information for chat
        // clients; the gateway emits its own exactly once.
        if event.is_done() {
            return Vec::new();
        }
        let Ok(value) = serde_json::from_str::<Value>(&event.data) else {
            return Vec::new();
        };
        let Some(kind) = event.event_type() else {
            return Vec::new();
        };

        let mut out = Vec::new();
        match kind.as_str() {
            "response.created" => {
                if let Some(id) = value
                    .pointer("/response/id")
                    .and_then(Value::as_str)
                    .filter(|id| !id.is_empty())
                {
                    self.id = id.to_string();
                }
                if let Some(created) = value
                    .pointer("/response/created_at")
                    .and_then(Value::as_i64)
                {
                    self.created = created;
                }
                self.role_frame(&mut out);
            }
            "response.output_item.added" => {
                let item = &value["item"];
                let item_type = item.get("type").and_then(Value::as_str).unwrap_or("");
                if item_type == "function_call" || item_type == "custom_tool_call" {
                    self.role_frame(&mut out);
                    let output_index = value
                        .get("output_index")
                        .and_then(Value::as_u64)
                        .unwrap_or(0);
                    let index = self.assign_index(output_index);
                    self.saw_tool_call = true;
                    let call_id = item.get("call_id").and_then(Value::as_str).unwrap_or("");
                    let name = item.get("name").and_then(Value::as_str).unwrap_or("");
                    out.push(Frame::Chunk {
                        delta: json!({
                            "tool_calls": [{
                                "index": index,
                                "id": call_id,
                                "type": "function",
                                "function": {"name": name, "arguments": ""},
                            }]
                        }),
                        finish_reason: None,
                    });
                }
            }
            "response.function_call_arguments.delta" | "response.custom_tool_call_input.delta" => {
                let delta = value.get("delta").and_then(Value::as_str).unwrap_or("");
                if !delta.is_empty() {
                    self.role_frame(&mut out);
                    let output_index = value
                        .get("output_index")
                        .and_then(Value::as_u64)
                        .unwrap_or(0);
                    let index = self.assign_index(output_index);
                    self.saw_tool_call = true;
                    out.push(Frame::Chunk {
                        delta: json!({
                            "tool_calls": [{
                                "index": index,
                                "function": {"arguments": delta},
                            }]
                        }),
                        finish_reason: None,
                    });
                }
            }
            "response.output_text.delta" => {
                let delta = value.get("delta").and_then(Value::as_str).unwrap_or("");
                if !delta.is_empty() {
                    self.role_frame(&mut out);
                    self.saw_text = true;
                    out.push(Frame::Chunk {
                        delta: json!({"content": delta}),
                        finish_reason: None,
                    });
                }
            }
            "response.reasoning_summary_text.delta" | "response.reasoning_text.delta" => {
                let delta = value.get("delta").and_then(Value::as_str).unwrap_or("");
                if !delta.is_empty() {
                    self.role_frame(&mut out);
                    let mut delta_object = serde_json::Map::new();
                    delta_object.insert(
                        self.reasoning_field.clone(),
                        Value::String(delta.to_string()),
                    );
                    out.push(Frame::Chunk {
                        delta: Value::Object(delta_object),
                        finish_reason: None,
                    });
                }
            }
            "response.completed" | "response.incomplete" => {
                self.role_frame(&mut out);
                let response = &value["response"];
                // A Responses upstream that answered with plain JSON is
                // replayed by the gateway as `response.created` +
                // `response.completed` only. Without this fallback a chat
                // client would see an empty message.
                if !self.saw_text && !self.saw_tool_call {
                    self.replay_full_output(response, &mut out);
                }
                let finish_reason = self.finish_reason(response);
                out.push(Frame::Chunk {
                    delta: json!({}),
                    finish_reason: Some(finish_reason),
                });
                if let Some(usage) = chat_usage(&response["usage"]) {
                    out.push(Frame::Usage(usage));
                }
                self.finished = true;
                self.done_emitted = true;
                out.push(Frame::Done);
            }
            "response.failed" | "error" => {
                self.finished = true;
                self.done_emitted = true;
                out.push(Frame::Error {
                    code: error_code(&value),
                    message: error_message(&value),
                });
                out.push(Frame::Done);
            }
            _ => {}
        }
        out
    }

    /// Replay a terminal `response.output` array as chat deltas.
    ///
    /// Only used when the upstream produced no incremental events at all, which
    /// happens when the gateway synthesizes SSE from a non-streaming JSON
    /// Responses reply.
    fn replay_full_output(&mut self, response: &Value, out: &mut Vec<Frame>) {
        let Some(items) = response.get("output").and_then(Value::as_array) else {
            return;
        };
        for item in items {
            match item.get("type").and_then(Value::as_str) {
                Some("message") => {
                    let Some(parts) = item.get("content").and_then(Value::as_array) else {
                        continue;
                    };
                    for part in parts {
                        if part.get("type").and_then(Value::as_str) != Some("output_text") {
                            continue;
                        }
                        let Some(text) = part.get("text").and_then(Value::as_str) else {
                            continue;
                        };
                        if text.is_empty() {
                            continue;
                        }
                        self.saw_text = true;
                        out.push(Frame::Chunk {
                            delta: json!({"content": text}),
                            finish_reason: None,
                        });
                    }
                }
                Some("function_call") | Some("custom_tool_call") => {
                    let index = self.next_tool_index;
                    self.next_tool_index += 1;
                    self.saw_tool_call = true;
                    let arguments = item
                        .get("arguments")
                        .and_then(Value::as_str)
                        .or_else(|| item.get("input").and_then(Value::as_str))
                        .unwrap_or("{}");
                    out.push(Frame::Chunk {
                        delta: json!({
                            "tool_calls": [{
                                "index": index,
                                "id": item.get("call_id").and_then(Value::as_str).unwrap_or(""),
                                "type": "function",
                                "function": {
                                    "name": item.get("name").and_then(Value::as_str).unwrap_or(""),
                                    "arguments": arguments,
                                },
                            }]
                        }),
                        finish_reason: None,
                    });
                }
                _ => {}
            }
        }
    }

    fn finish_reason(&self, response: &Value) -> String {
        if self.saw_tool_call {
            return "tool_calls".to_string();
        }
        let status = response
            .get("status")
            .and_then(Value::as_str)
            .unwrap_or("completed");
        if status == "incomplete" {
            let reason = response
                .pointer("/incomplete_details/reason")
                .and_then(Value::as_str)
                .unwrap_or("");
            return match reason {
                "max_output_tokens" => "length".to_string(),
                "content_filter" => "content_filter".to_string(),
                _ => "stop".to_string(),
            };
        }
        "stop".to_string()
    }

    fn render(&self, frame: Frame) -> Event {
        match frame {
            Frame::Chunk {
                delta,
                finish_reason,
            } => Event::default().data(
                json!({
                    "id": self.id,
                    "object": "chat.completion.chunk",
                    "created": self.created,
                    "model": self.model,
                    "choices": [{
                        "index": 0,
                        "delta": delta,
                        "finish_reason": finish_reason,
                    }],
                })
                .to_string(),
            ),
            Frame::Usage(usage) => Event::default().data(
                json!({
                    "id": self.id,
                    "object": "chat.completion.chunk",
                    "created": self.created,
                    "model": self.model,
                    "choices": [],
                    "usage": usage,
                })
                .to_string(),
            ),
            Frame::Error { code, message } => Event::default().data(
                json!({
                    "error": {
                        "message": message,
                        "type": "gateway_error",
                        "param": null,
                        "code": code,
                    }
                })
                .to_string(),
            ),
            Frame::Done => Event::default().data("[DONE]"),
        }
    }
}

/// Convert an already-committed Responses response into the chat encoding.
pub async fn convert(response: Response, meta: ChatMeta) -> Response {
    // Errors raised before commit are already OpenAI-compatible JSON and are
    // passed through untouched, with their original status code.
    if !response.status().is_success() {
        return response;
    }

    let mut headers = HeaderMap::new();
    for name in ["x-tomato-provider", "x-tomato-upstream-model"] {
        if let Some(value) = response.headers().get(name)
            && let Ok(value) = HeaderValue::from_bytes(value.as_bytes())
        {
            headers.insert(name, value);
        }
    }

    let mut translated = if meta.stream {
        stream_response(response, meta)
    } else {
        aggregate_response(response, meta).await
    };
    translated.headers_mut().extend(headers);
    translated
}

fn stream_response(response: Response, meta: ChatMeta) -> Response {
    let mut upstream = response.into_body().into_data_stream();
    let stream = async_stream::stream! {
        let mut parser = SseParser::new();
        let mut state = ChatStream::new(meta);

        'outer: loop {
            match upstream.next().await {
                Some(Ok(bytes)) => {
                    for event in parser.push(&bytes) {
                        for frame in state.apply(&event) {
                            yield Ok::<Event, Infallible>(state.render(frame));
                        }
                        if state.finished {
                            break 'outer;
                        }
                    }
                }
                Some(Err(error)) => {
                    yield Ok(state.render(Frame::Error {
                        code: "upstream_stream_error".to_string(),
                        message: format!("upstream stream failed: {error}"),
                    }));
                    break;
                }
                None => {
                    for event in parser.finish() {
                        for frame in state.apply(&event) {
                            yield Ok(state.render(frame));
                        }
                    }
                    if !state.finished {
                        yield Ok(state.render(Frame::Error {
                            code: "upstream_protocol_error".to_string(),
                            message: "upstream stream ended before response.completed".to_string(),
                        }));
                    }
                    break;
                }
            }
        }

        if !state.done_emitted {
            state.done_emitted = true;
            yield Ok(state.render(Frame::Done));
        }
    };

    Sse::new(stream)
        .keep_alive(
            KeepAlive::new()
                .interval(Duration::from_secs(10))
                .text("keepalive"),
        )
        .into_response()
}

#[derive(Default)]
struct Aggregated {
    content: String,
    reasoning: String,
    tool_calls: BTreeMap<u64, ToolCall>,
    finish_reason: Option<String>,
    usage: Option<Value>,
    error: Option<(String, String)>,
    bytes: usize,
}

#[derive(Default)]
struct ToolCall {
    id: String,
    name: String,
    arguments: String,
}

impl Aggregated {
    fn apply(&mut self, frame: Frame) {
        match frame {
            Frame::Chunk {
                delta,
                finish_reason,
            } => {
                if let Some(text) = delta.get("content").and_then(Value::as_str) {
                    self.content.push_str(text);
                    self.bytes += text.len();
                }
                if let Some(calls) = delta.get("tool_calls").and_then(Value::as_array) {
                    for call in calls {
                        let index = call.get("index").and_then(Value::as_u64).unwrap_or(0);
                        let entry = self.tool_calls.entry(index).or_default();
                        if let Some(id) = call.get("id").and_then(Value::as_str)
                            && !id.is_empty()
                        {
                            entry.id = id.to_string();
                        }
                        if let Some(name) = call.pointer("/function/name").and_then(Value::as_str)
                            && !name.is_empty()
                        {
                            entry.name = name.to_string();
                        }
                        if let Some(arguments) =
                            call.pointer("/function/arguments").and_then(Value::as_str)
                        {
                            entry.arguments.push_str(arguments);
                            self.bytes += arguments.len();
                        }
                    }
                }
                if let Some(delta_object) = delta.as_object() {
                    for (key, value) in delta_object {
                        if key != "content"
                            && key != "tool_calls"
                            && key != "role"
                            && let Some(text) = value.as_str()
                        {
                            self.reasoning.push_str(text);
                            self.bytes += text.len();
                        }
                    }
                }
                if finish_reason.is_some() {
                    self.finish_reason = finish_reason;
                }
            }
            Frame::Usage(usage) => self.usage = Some(usage),
            Frame::Error { code, message } => self.error = Some((code, message)),
            Frame::Done => {}
        }
    }

    fn into_completion(self, meta: &ChatMeta, id: &str, created: i64) -> Value {
        let mut message = serde_json::Map::new();
        message.insert("role".to_string(), Value::String("assistant".to_string()));
        message.insert(
            "content".to_string(),
            if self.content.is_empty() && !self.tool_calls.is_empty() {
                Value::Null
            } else {
                Value::String(self.content)
            },
        );
        if !self.reasoning.is_empty() {
            message.insert(meta.reasoning_field.clone(), Value::String(self.reasoning));
        }
        if !self.tool_calls.is_empty() {
            let calls: Vec<Value> = self
                .tool_calls
                .into_iter()
                .map(|(index, call)| {
                    json!({
                        "index": index,
                        "id": call.id,
                        "type": "function",
                        "function": {"name": call.name, "arguments": call.arguments},
                    })
                })
                .collect();
            message.insert("tool_calls".to_string(), Value::Array(calls));
        }

        let mut body = json!({
            "id": id,
            "object": "chat.completion",
            "created": created,
            "model": meta.model,
            "choices": [{
                "index": 0,
                "message": Value::Object(message),
                "finish_reason": self.finish_reason.unwrap_or_else(|| "stop".to_string()),
            }],
        });
        if let Some(usage) = self.usage {
            body["usage"] = usage;
        }
        body
    }
}

async fn aggregate_response(response: Response, meta: ChatMeta) -> Response {
    let mut upstream = response.into_body().into_data_stream();
    let mut parser = SseParser::new();
    let mut state = ChatStream::new(ChatMeta {
        model: meta.model.clone(),
        stream: meta.stream,
        reasoning_field: meta.reasoning_field.clone(),
    });
    let mut aggregated = Aggregated::default();

    'outer: loop {
        match upstream.next().await {
            Some(Ok(bytes)) => {
                for event in parser.push(&bytes) {
                    for frame in state.apply(&event) {
                        aggregated.apply(frame);
                    }
                    if state.finished {
                        break 'outer;
                    }
                }
                if aggregated.bytes > MAX_AGGREGATE_BYTES {
                    return crate::error::GatewayError::payload_too_large().into_response();
                }
            }
            Some(Err(error)) => {
                aggregated.error = Some((
                    "upstream_stream_error".to_string(),
                    format!("upstream stream failed: {error}"),
                ));
                break;
            }
            None => {
                for event in parser.finish() {
                    for frame in state.apply(&event) {
                        aggregated.apply(frame);
                    }
                }
                if !state.finished && aggregated.error.is_none() {
                    aggregated.error = Some((
                        "upstream_protocol_error".to_string(),
                        "upstream stream ended before response.completed".to_string(),
                    ));
                }
                break;
            }
        }
    }

    if let Some((code, message)) = aggregated.error.take() {
        // Nothing has been sent to the client yet, so a real status code is
        // still possible here.
        let error = crate::error::GatewayError::upstream_failed(crate::error::AttemptError::new(
            "upstream",
            crate::error::ErrorKind::Protocol,
            message,
        ));
        let mut response = error.into_response();
        response.headers_mut().insert(
            "x-tomato-chat-error-code",
            HeaderValue::from_str(&code).unwrap_or(HeaderValue::from_static("error")),
        );
        return response;
    }

    let id = state.id.clone();
    let created = state.created;
    axum::Json(aggregated.into_completion(&meta, &id, created)).into_response()
}

fn chat_usage(usage: &Value) -> Option<Value> {
    if usage.is_null() {
        return None;
    }
    let prompt = usage
        .get("input_tokens")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let completion = usage
        .get("output_tokens")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let total = usage
        .get("total_tokens")
        .and_then(Value::as_u64)
        .unwrap_or(prompt + completion);
    let mut out = json!({
        "prompt_tokens": prompt,
        "completion_tokens": completion,
        "total_tokens": total,
    });
    if let Some(cached) = usage
        .pointer("/input_tokens_details/cached_tokens")
        .and_then(Value::as_u64)
    {
        out["prompt_tokens_details"] = json!({"cached_tokens": cached});
    }
    Some(out)
}

fn error_code(value: &Value) -> String {
    value
        .get("code")
        .and_then(Value::as_str)
        .or_else(|| {
            value
                .pointer("/response/error/code")
                .and_then(Value::as_str)
        })
        .or_else(|| value.pointer("/error/code").and_then(Value::as_str))
        .unwrap_or("upstream_error")
        .to_string()
}

fn error_message(value: &Value) -> String {
    value
        .get("message")
        .and_then(Value::as_str)
        .or_else(|| {
            value
                .pointer("/response/error/message")
                .and_then(Value::as_str)
        })
        .or_else(|| value.pointer("/error/message").and_then(Value::as_str))
        .unwrap_or("upstream failed")
        .to_string()
}

fn now_unix() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_secs() as i64)
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn meta() -> ChatMeta {
        ChatMeta {
            model: "tomato-chat".to_string(),
            stream: true,
            reasoning_field: "reasoning_content".to_string(),
        }
    }

    fn event(kind: &str, payload: Value) -> SseEvent {
        SseEvent {
            event: Some(kind.to_string()),
            data: payload.to_string(),
            id: None,
        }
    }

    /// Frame view used by assertions: `(delta, finish_reason)` for chunks.
    #[derive(Debug)]
    struct Seen {
        chunks: Vec<(Value, Option<String>)>,
        usage: Option<Value>,
        errors: Vec<(String, String)>,
        done: usize,
    }

    fn collect(events: &[SseEvent]) -> Seen {
        collect_with(events, meta())
    }

    fn collect_with(events: &[SseEvent], meta: ChatMeta) -> Seen {
        let mut state = ChatStream::new(meta);
        let mut seen = Seen {
            chunks: Vec::new(),
            usage: None,
            errors: Vec::new(),
            done: 0,
        };
        for event in events {
            for frame in state.apply(event) {
                match frame {
                    Frame::Chunk {
                        delta,
                        finish_reason,
                    } => seen.chunks.push((delta, finish_reason)),
                    Frame::Usage(usage) => seen.usage = Some(usage),
                    Frame::Error { code, message } => seen.errors.push((code, message)),
                    Frame::Done => seen.done += 1,
                }
            }
        }
        seen
    }

    fn finish_reason(seen: &Seen) -> Option<String> {
        seen.chunks.iter().find_map(|(_, reason)| reason.clone())
    }

    #[test]
    fn emits_role_first_then_text_deltas_then_done_once() {
        let seen = collect(&[
            event(
                "response.created",
                json!({"type": "response.created", "response": {"id": "resp_1", "created_at": 11, "status": "in_progress"}}),
            ),
            event(
                "response.output_text.delta",
                json!({"type": "response.output_text.delta", "delta": "Hello"}),
            ),
            event(
                "response.output_text.delta",
                json!({"type": "response.output_text.delta", "delta": "!"}),
            ),
            event(
                "response.completed",
                json!({"type": "response.completed", "response": {"id": "resp_1", "status": "completed", "usage": {"input_tokens": 5, "output_tokens": 2, "total_tokens": 7}}}),
            ),
        ]);

        assert_eq!(seen.chunks[0].0["role"], "assistant");
        assert_eq!(seen.chunks[0].0["content"], "");
        let text: String = seen
            .chunks
            .iter()
            .filter_map(|(delta, _)| delta["content"].as_str())
            .collect();
        assert_eq!(text, "Hello!");
        assert_eq!(finish_reason(&seen).as_deref(), Some("stop"));
        assert_eq!(seen.usage.as_ref().unwrap()["prompt_tokens"], 5);
        assert_eq!(seen.usage.as_ref().unwrap()["completion_tokens"], 2);
        assert_eq!(seen.done, 1, "[DONE] must appear exactly once");
    }

    #[test]
    fn tool_call_indices_are_dense_and_stable_across_interleaving() {
        let seen = collect(&[
            event(
                "response.created",
                json!({"type": "response.created", "response": {"id": "resp_1", "status": "in_progress"}}),
            ),
            event(
                "response.output_text.delta",
                json!({"type": "response.output_text.delta", "delta": "thinking out loud"}),
            ),
            event(
                "response.output_item.added",
                json!({"type": "response.output_item.added", "output_index": 1, "item": {"type": "function_call", "call_id": "call_a", "name": "exec_command"}}),
            ),
            event(
                "response.function_call_arguments.delta",
                json!({"type": "response.function_call_arguments.delta", "output_index": 1, "delta": "{\"cmd\":"}),
            ),
            event(
                "response.output_item.added",
                json!({"type": "response.output_item.added", "output_index": 2, "item": {"type": "function_call", "call_id": "call_b", "name": "apply_patch"}}),
            ),
            event(
                "response.function_call_arguments.delta",
                json!({"type": "response.function_call_arguments.delta", "output_index": 2, "delta": "{}"}),
            ),
            event(
                "response.function_call_arguments.delta",
                json!({"type": "response.function_call_arguments.delta", "output_index": 1, "delta": "\"ls\"}"}),
            ),
            event(
                "response.completed",
                json!({"type": "response.completed", "response": {"id": "resp_1", "status": "completed"}}),
            ),
        ]);

        let calls: Vec<&Value> = seen
            .chunks
            .iter()
            .filter_map(|(delta, _)| delta["tool_calls"].as_array())
            .flatten()
            .collect();
        assert!(!calls.is_empty());

        let first = calls
            .iter()
            .find(|call| call["id"] == "call_a")
            .expect("call_a frame");
        assert_eq!(first["index"], 0, "first tool must be index 0");
        let second = calls
            .iter()
            .find(|call| call["id"] == "call_b")
            .expect("call_b frame");
        assert_eq!(second["index"], 1, "second tool must be index 1");
        assert_eq!(finish_reason(&seen).as_deref(), Some("tool_calls"));
    }

    #[test]
    fn maps_incomplete_reasons_to_finish_reasons() {
        for (reason, expected) in [
            ("max_output_tokens", "length"),
            ("content_filter", "content_filter"),
            ("other", "stop"),
        ] {
            let seen = collect(&[
                event(
                    "response.created",
                    json!({"type": "response.created", "response": {"id": "r", "status": "in_progress"}}),
                ),
                event(
                    "response.incomplete",
                    json!({"type": "response.incomplete", "response": {"status": "incomplete", "incomplete_details": {"reason": reason}}}),
                ),
            ]);
            assert_eq!(
                finish_reason(&seen).as_deref(),
                Some(expected),
                "reason={reason}"
            );
        }
    }

    #[test]
    fn emits_reasoning_into_the_configured_field() {
        let seen = collect_with(
            &[event(
                "response.reasoning_summary_text.delta",
                json!({"type": "response.reasoning_summary_text.delta", "delta": "inspect"}),
            )],
            ChatMeta {
                model: "m".to_string(),
                stream: true,
                reasoning_field: "thinking".to_string(),
            },
        );
        let reasoning = seen
            .chunks
            .iter()
            .find_map(|(delta, _)| delta["thinking"].as_str())
            .expect("reasoning delta");
        assert_eq!(reasoning, "inspect");
    }

    #[test]
    fn failure_emits_error_then_done() {
        let seen = collect(&[
            event(
                "response.created",
                json!({"type": "response.created", "response": {"id": "r", "status": "in_progress"}}),
            ),
            event(
                "response.failed",
                json!({"type": "response.failed", "response": {"status": "failed", "error": {"code": "server_error", "message": "boom"}}}),
            ),
        ]);
        assert_eq!(seen.errors.len(), 1);
        assert_eq!(seen.errors[0].1, "boom");
        assert_eq!(seen.done, 1);
    }

    #[test]
    fn replays_terminal_only_output_as_deltas() {
        // This is what a non-streaming JSON Responses upstream looks like after
        // the gateway synthesizes SSE: created + completed, no deltas.
        let seen = collect(&[
            event(
                "response.created",
                json!({"type": "response.created", "response": {"id": "resp_json", "status": "in_progress"}}),
            ),
            event(
                "response.completed",
                json!({"type": "response.completed", "response": {
                    "id": "resp_json",
                    "status": "completed",
                    "output": [{
                        "type": "message",
                        "role": "assistant",
                        "content": [{"type": "output_text", "text": "from json"}]
                    }],
                    "usage": {"input_tokens": 1, "output_tokens": 2, "total_tokens": 3}
                }}),
            ),
        ]);

        let text: String = seen
            .chunks
            .iter()
            .filter_map(|(delta, _)| delta["content"].as_str())
            .collect();
        assert_eq!(text, "from json");
        assert_eq!(finish_reason(&seen).as_deref(), Some("stop"));
        assert_eq!(seen.done, 1);
    }

    #[test]
    fn aggregation_folds_text_tools_and_usage() {
        let mut aggregated = Aggregated::default();
        let seen = collect(&[
            event(
                "response.created",
                json!({"type": "response.created", "response": {"id": "r", "status": "in_progress"}}),
            ),
            event(
                "response.output_text.delta",
                json!({"type": "response.output_text.delta", "delta": "hi"}),
            ),
            event(
                "response.output_item.added",
                json!({"type": "response.output_item.added", "output_index": 1, "item": {"type": "function_call", "call_id": "call_a", "name": "exec"}}),
            ),
            event(
                "response.function_call_arguments.delta",
                json!({"type": "response.function_call_arguments.delta", "output_index": 1, "delta": "{}"}),
            ),
            event(
                "response.completed",
                json!({"type": "response.completed", "response": {"status": "completed", "usage": {"input_tokens": 1, "output_tokens": 2, "total_tokens": 3}}}),
            ),
        ]);

        for (delta, reason) in &seen.chunks {
            aggregated.apply(Frame::Chunk {
                delta: delta.clone(),
                finish_reason: reason.clone(),
            });
        }
        if let Some(usage) = seen.usage.clone() {
            aggregated.apply(Frame::Usage(usage));
        }

        let completion = aggregated.into_completion(&meta(), "chatcmpl-1", 7);
        assert_eq!(completion["object"], "chat.completion");
        assert_eq!(completion["choices"][0]["message"]["content"], "hi");
        assert_eq!(
            completion["choices"][0]["message"]["tool_calls"][0]["function"]["name"],
            "exec"
        );
        assert_eq!(completion["choices"][0]["finish_reason"], "tool_calls");
        assert_eq!(completion["usage"]["total_tokens"], 3);
    }
}
