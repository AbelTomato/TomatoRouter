use std::sync::{Arc, Mutex};

use axum::body::Bytes;
use axum::extract::State;
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::post;
use axum::{Json, Router};
use serde_json::{Value, json};
use tomato_router::{AppState, Config, build_app};

#[derive(Default)]
struct MessagesCaptured {
    bodies: Vec<Value>,
    api_keys: Vec<Option<String>>,
    versions: Vec<Option<String>>,
}

type MessagesCapture = Arc<Mutex<MessagesCaptured>>;

#[derive(Default)]
struct Captured {
    bodies: Vec<Value>,
    session_ids: Vec<Option<String>>,
}

type Capture = Arc<Mutex<Captured>>;

const MESSAGES_SSE: &str = concat!(
    "event: message_start\n",
    "data: {\"type\":\"message_start\",\"message\":{\"id\":\"msg_1\",\"model\":\"mock-messages\",\"usage\":{\"input_tokens\":10,\"output_tokens\":0,\"cache_creation_input_tokens\":0,\"cache_read_input_tokens\":100}}}\n\n",
    "event: content_block_start\n",
    "data: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"thinking\",\"thinking\":\"\"}}\n\n",
    "event: content_block_delta\n",
    "data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"thinking_delta\",\"thinking\":\"inspect first\"}}\n\n",
    "event: content_block_delta\n",
    "data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"signature_delta\",\"signature\":\"sig-integration\"}}\n\n",
    "event: content_block_stop\n",
    "data: {\"type\":\"content_block_stop\",\"index\":0}\n\n",
    "event: content_block_start\n",
    "data: {\"type\":\"content_block_start\",\"index\":1,\"content_block\":{\"type\":\"text\",\"text\":\"\"}}\n\n",
    "event: content_block_delta\n",
    "data: {\"type\":\"content_block_delta\",\"index\":1,\"delta\":{\"type\":\"text_delta\",\"text\":\"checking\"}}\n\n",
    "event: content_block_stop\n",
    "data: {\"type\":\"content_block_stop\",\"index\":1}\n\n",
    "event: content_block_start\n",
    "data: {\"type\":\"content_block_start\",\"index\":2,\"content_block\":{\"type\":\"tool_use\",\"id\":\"tooluse_1\",\"name\":\"exec_command\",\"input\":{}}}\n\n",
    "event: content_block_delta\n",
    "data: {\"type\":\"content_block_delta\",\"index\":2,\"delta\":{\"type\":\"input_json_delta\",\"partial_json\":\"{\\\"cmd\\\":\"}}\n\n",
    "event: content_block_delta\n",
    "data: {\"type\":\"content_block_delta\",\"index\":2,\"delta\":{\"type\":\"input_json_delta\",\"partial_json\":\"\\\"ls\\\"}\"}}\n\n",
    "event: content_block_stop\n",
    "data: {\"type\":\"content_block_stop\",\"index\":2}\n\n",
    "event: message_delta\n",
    "data: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"tool_use\",\"stop_sequence\":null},\"usage\":{\"output_tokens\":20}}\n\n",
    "event: message_stop\n",
    "data: {\"type\":\"message_stop\"}\n\n",
);

async fn messages_mock(
    State(capture): State<MessagesCapture>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let body: Value = serde_json::from_slice(&body).unwrap();
    let mut captured = capture.lock().unwrap();
    captured.bodies.push(body);
    captured.api_keys.push(
        headers
            .get("x-api-key")
            .and_then(|value| value.to_str().ok())
            .map(str::to_string),
    );
    captured.versions.push(
        headers
            .get("anthropic-version")
            .and_then(|value| value.to_str().ok())
            .map(str::to_string),
    );
    drop(captured);
    ([(header::CONTENT_TYPE, "text/event-stream")], MESSAGES_SSE).into_response()
}

#[tokio::test]
async fn messages_adapter_streams_thinking_and_tool_calls() {
    let capture: MessagesCapture = Arc::default();
    let mock = spawn(
        Router::new()
            .route("/v1/messages", post(messages_mock))
            .with_state(capture.clone()),
    )
    .await;

    let config = parse_config(
        &format!(
            r#"
            [[providers]]
            id = "claude"
            base_url = "{mock}"
            wire_api = "messages"
            api_key = "sk-test"
            max_concurrency = 4

            [providers.auth]
            type = "header"
            header = "x-api-key"
            prefix = ""

            [providers.models]
            "tomato-codex" = "mock-messages"
            "#
        ),
        "",
    );
    let gateway = spawn_gateway(config).await;

    let response = reqwest::Client::new()
        .post(format!("{gateway}/v1/responses"))
        .json(&json!({
            "model": "tomato-codex",
            "stream": true,
            "instructions": "be brief",
            "reasoning": {"effort": "high"},
            "max_output_tokens": 2048,
            "tools": [
                {"type":"function","name":"exec_command","parameters":{"type":"object","properties":{"cmd":{"type":"string"}}}},
                {"type":"custom","name":"apply_patch","description":"Apply a patch"}
            ],
            "input": [{
                "type": "message",
                "role": "user",
                "content": [{"type":"input_text","text":"list files"}]
            }]
        }))
        .send()
        .await
        .unwrap();

    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(response.headers()["x-tomato-provider"], "claude");
    assert_eq!(
        response.headers()["x-tomato-upstream-model"],
        "mock-messages"
    );

    let body = response.text().await.unwrap();
    assert!(body.contains("response.created"), "{body}");
    assert!(
        body.contains("response.reasoning_summary_text.delta"),
        "{body}"
    );
    assert!(body.contains("response.completed"), "{body}");

    let completed = body
        .lines()
        .filter_map(|line| line.strip_prefix("data: "))
        .filter_map(|data| serde_json::from_str::<Value>(data).ok())
        .find(|event| event["type"] == "response.completed")
        .expect("response.completed event");
    let output = completed["response"]["output"].as_array().unwrap();
    assert_eq!(output.len(), 3);
    assert_eq!(output[0]["type"], "reasoning");
    assert!(output[0]["encrypted_content"].as_str().unwrap().len() > 20);
    assert_eq!(output[0]["summary"][0]["text"], "inspect first");
    assert_eq!(output[1]["type"], "message");
    assert_eq!(output[2]["type"], "function_call");
    assert_eq!(output[2]["name"], "exec_command");
    assert_eq!(output[2]["call_id"], "tooluse_1");
    assert_eq!(output[2]["arguments"], "{\"cmd\":\"ls\"}");
    assert_eq!(completed["response"]["usage"]["input_tokens"], 110);
    assert_eq!(
        completed["response"]["usage"]["input_tokens_details"]["cached_tokens"],
        100
    );

    let captured = capture.lock().unwrap();
    assert_eq!(captured.api_keys[0].as_deref(), Some("sk-test"));
    assert_eq!(captured.versions[0].as_deref(), Some("2023-06-01"));
    let sent = &captured.bodies[0];
    assert_eq!(sent["model"], "mock-messages");
    assert_eq!(sent["system"], "be brief");
    assert_eq!(sent["max_tokens"], 2048);
    assert_eq!(sent["stream"], true);
    assert_eq!(sent["thinking"], json!({"type":"adaptive"}));
    assert_eq!(sent["output_config"], json!({"effort":"high"}));
    assert_eq!(sent["messages"][0]["role"], "user");
    assert_eq!(sent["tools"][0]["input_schema"]["type"], "object");
    assert_eq!(sent["tools"][1]["input_schema"]["required"][0], "input");
}

async fn spawn(app: Router) -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    format!("http://{address}")
}

async fn spawn_gateway(config: Config) -> String {
    spawn_gateway_at(config, "").await
}

/// Spawn the gateway with connect info enabled, which the lifecycle endpoints
/// need in order to see the peer address.
async fn spawn_gateway_at(config: Config, config_path: &str) -> String {
    let state = AppState::new(config, config_path).unwrap();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(
            listener,
            build_app(state).into_make_service_with_connect_info::<std::net::SocketAddr>(),
        )
        .await
        .unwrap();
    });
    format!("http://{address}")
}

fn parse_config(providers: &str, extra: &str) -> Config {
    let text = format!(
        r#"
        [server]
        listen = "127.0.0.1:0"
        require_auth = false
        max_body_bytes = 4194304
        first_byte_timeout_ms = 5000
        stream_idle_timeout_ms = 5000

        {providers}
        {extra}
        "#
    );
    let config: Config = toml::from_str(&text).unwrap();
    config.validate().unwrap();
    config
}

async fn chat_mock(State(capture): State<Capture>, headers: HeaderMap, body: Bytes) -> Response {
    let body: Value = serde_json::from_slice(&body).unwrap();
    capture.lock().unwrap().bodies.push(body);
    capture.lock().unwrap().session_ids.push(
        headers
            .get("session-id")
            .and_then(|value| value.to_str().ok())
            .map(str::to_string),
    );

    let stream = concat!(
        "data: {\"id\":\"chatcmpl-1\",\"object\":\"chat.completion.chunk\",\"created\":1,\"model\":\"mock-chat\",\"choices\":[{\"index\":0,\"delta\":{\"role\":\"assistant\",\"content\":\"Hello\"},\"finish_reason\":null}]}\n\n",
        "data: {\"id\":\"chatcmpl-1\",\"object\":\"chat.completion.chunk\",\"created\":1,\"model\":\"mock-chat\",\"choices\":[{\"index\":0,\"delta\":{\"content\":\"!\"},\"finish_reason\":null}]}\n\n",
        "data: {\"id\":\"chatcmpl-1\",\"object\":\"chat.completion.chunk\",\"created\":1,\"model\":\"mock-chat\",\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}],\"usage\":{\"prompt_tokens\":5,\"completion_tokens\":2,\"total_tokens\":7}}\n\n",
        "data: [DONE]\n\n",
    );
    ([(header::CONTENT_TYPE, "text/event-stream")], stream).into_response()
}

async fn lite_chat_mock(State(capture): State<Capture>, body: Bytes) -> Response {
    let body: Value = serde_json::from_slice(&body).unwrap();
    capture.lock().unwrap().bodies.push(body);

    let stream = concat!(
        "data: {\"id\":\"chatcmpl-lite\",\"object\":\"chat.completion.chunk\",\"created\":1,\"model\":\"mock-chat\",\"choices\":[{\"index\":0,\"delta\":{\"role\":\"assistant\",\"tool_calls\":[{\"index\":0,\"id\":\"call_lite_exec\",\"type\":\"function\",\"function\":{\"name\":\"functions__exec\",\"arguments\":\"{\\\"input\\\":\\\"text(1)\\\"}\"}}]},\"finish_reason\":null}]}\n\n",
        "data: {\"id\":\"chatcmpl-lite\",\"object\":\"chat.completion.chunk\",\"created\":1,\"model\":\"mock-chat\",\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"tool_calls\"}],\"usage\":{\"prompt_tokens\":5,\"completion_tokens\":2,\"total_tokens\":7}}\n\n",
        "data: [DONE]\n\n",
    );
    ([(header::CONTENT_TYPE, "text/event-stream")], stream).into_response()
}

const RESPONSES_SSE: &str = concat!(
    "event: response.created\n",
    "data: {\"type\":\"response.created\",\"response\":{\"id\":\"resp_1\",\"object\":\"response\",\"status\":\"in_progress\",\"model\":\"mock-responses\",\"output\":[]}}\n\n",
    "event: response.completed\n",
    "data: {\"type\":\"response.completed\",\"response\":{\"id\":\"resp_1\",\"object\":\"response\",\"status\":\"completed\",\"model\":\"mock-responses\",\"output\":[{\"id\":\"msg_1\",\"type\":\"message\",\"status\":\"completed\",\"role\":\"assistant\",\"content\":[{\"type\":\"output_text\",\"text\":\"from secondary\",\"annotations\":[]}]}],\"usage\":{\"input_tokens\":5,\"output_tokens\":2,\"total_tokens\":7}}}\n\n",
);

async fn responses_mock(
    State(capture): State<Capture>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let body: Value = serde_json::from_slice(&body).unwrap();
    capture.lock().unwrap().bodies.push(body);
    capture.lock().unwrap().session_ids.push(
        headers
            .get("session-id")
            .and_then(|value| value.to_str().ok())
            .map(str::to_string),
    );
    ([(header::CONTENT_TYPE, "text/event-stream")], RESPONSES_SSE).into_response()
}

async fn responses_json_mock(State(capture): State<Capture>, body: Bytes) -> Json<Value> {
    let body: Value = serde_json::from_slice(&body).unwrap();
    capture.lock().unwrap().bodies.push(body);
    Json(json!({
        "id": "resp_json",
        "object": "response",
        "created_at": 1,
        "status": "completed",
        "model": "mock-responses",
        "output": [{
            "id": "msg_json",
            "type": "message",
            "status": "completed",
            "role": "assistant",
            "content": [{"type": "output_text", "text": "from json", "annotations": []}]
        }],
        "usage": {"input_tokens": 1, "output_tokens": 2, "total_tokens": 3}
    }))
}

async fn primary_failure() -> Response {
    (
        StatusCode::INTERNAL_SERVER_ERROR,
        Json(json!({"error": {"message": "primary is down", "type": "server_error"}})),
    )
        .into_response()
}

fn provider(id: &str, base_url: &str, wire_api: &str) -> String {
    format!(
        r#"
        [[providers]]
        id = "{id}"
        base_url = "{base_url}"
        wire_api = "{wire_api}"
        api_key = "sk-test"
        max_concurrency = 4

        [providers.models]
        "tomato-codex" = "{id}-upstream"
        "#
    )
}

#[tokio::test]
async fn chat_adapter_streams_responses_events_and_translates_tools() {
    let capture: Capture = Arc::default();
    let mock = spawn(
        Router::new()
            .route("/v1/chat/completions", post(chat_mock))
            .with_state(capture.clone()),
    )
    .await;

    let config = parse_config(
        &format!(
            r#"
            [[providers]]
            id = "chat"
            base_url = "{mock}/v1"
            wire_api = "chat"
            api_key = "sk-test"
            max_concurrency = 4

            [providers.models]
            "tomato-codex" = "mock-chat"
            "#
        ),
        "",
    );
    let gateway = spawn_gateway(config).await;

    let response = reqwest::Client::new()
        .post(format!("{gateway}/v1/responses"))
        .header("session-id", "session-123")
        .json(&json!({
            "model": "tomato-codex",
            "stream": true,
            "instructions": "be brief",
            "input": "hello"
        }))
        .send()
        .await
        .unwrap();

    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(response.headers()["x-tomato-provider"], "chat");
    assert_eq!(response.headers()["content-type"], "text/event-stream");

    let body = response.text().await.unwrap();
    assert!(body.contains("response.created"), "{body}");
    assert!(body.contains("Hello!"), "{body}");
    assert!(body.contains("response.completed"), "{body}");

    let completed = body
        .lines()
        .filter_map(|line| line.strip_prefix("data: "))
        .filter_map(|data| serde_json::from_str::<Value>(data).ok())
        .find(|event| event["type"] == "response.completed")
        .expect("response.completed event");
    assert!(completed["response"]["error"].is_null(), "{completed}");
    assert_eq!(completed["response"]["usage"]["total_tokens"], 7);
    assert_eq!(
        completed["response"]["output"][0]["content"][0]["text"],
        "Hello!"
    );

    let captured = capture.lock().unwrap();
    assert_eq!(captured.bodies.len(), 1);
    assert_eq!(captured.bodies[0]["model"], "mock-chat");
    assert_eq!(captured.bodies[0]["messages"][0]["role"], "system");
    assert_eq!(captured.bodies[0]["messages"][1]["role"], "user");
    assert_eq!(captured.bodies[0]["messages"][1]["content"], "hello");
    assert_eq!(captured.bodies[0]["stream"], true);
    assert_eq!(captured.session_ids[0], None);
}

#[tokio::test]
async fn responses_provider_fails_over_before_commit() {
    let primary_capture: Capture = Arc::default();
    let primary = spawn(
        Router::new()
            .route("/v1/responses", post(primary_failure))
            .with_state(primary_capture.clone()),
    )
    .await;
    let secondary_capture: Capture = Arc::default();
    let secondary = spawn(
        Router::new()
            .route("/v1/responses", post(responses_mock))
            .with_state(secondary_capture.clone()),
    )
    .await;

    let config = parse_config(
        &format!(
            "{}{}",
            provider("primary", &format!("{primary}/v1"), "responses"),
            provider("secondary", &format!("{secondary}/v1"), "responses")
        ),
        "",
    );
    let gateway = spawn_gateway(config).await;

    let response = reqwest::Client::new()
        .post(format!("{gateway}/v1/responses"))
        .header("session-id", "session-abc")
        .json(&json!({
            "model": "tomato-codex",
            "stream": true,
            "input": "hello",
            "store": false
        }))
        .send()
        .await
        .unwrap();

    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(response.headers()["x-tomato-provider"], "secondary");
    assert_eq!(
        response.headers()["x-tomato-upstream-model"],
        "secondary-upstream"
    );
    let body = response.text().await.unwrap();
    assert!(body.contains("from secondary"), "{body}");

    assert_eq!(
        secondary_capture.lock().unwrap().session_ids[0].as_deref(),
        Some("session-abc")
    );
}

#[tokio::test]
async fn responses_provider_supports_non_streaming_json() {
    let capture: Capture = Arc::default();
    let mock = spawn(
        Router::new()
            .route("/v1/responses", post(responses_json_mock))
            .with_state(capture.clone()),
    )
    .await;

    let config = parse_config(
        &provider("responses", &format!("{mock}/v1"), "responses"),
        "",
    );
    let gateway = spawn_gateway(config).await;

    let response = reqwest::Client::new()
        .post(format!("{gateway}/v1/responses"))
        .json(&json!({
            "model": "tomato-codex",
            "input": "hello",
            "store": false
        }))
        .send()
        .await
        .unwrap();

    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(response.headers()["x-tomato-provider"], "responses");
    let body: Value = response.json().await.unwrap();
    assert_eq!(body["object"], "response");
    assert_eq!(body["output"][0]["content"][0]["text"], "from json");
    assert_eq!(capture.lock().unwrap().bodies[0]["stream"], false);
}

#[tokio::test]
async fn local_auth_is_enforced() {
    let capture: Capture = Arc::default();
    let mock = spawn(
        Router::new()
            .route("/v1/chat/completions", post(chat_mock))
            .with_state(capture.clone()),
    )
    .await;

    let config_text = format!(
        r#"
        [server]
        listen = "127.0.0.1:0"
        require_auth = true
        api_keys = ["local-test-key"]
        first_byte_timeout_ms = 5000
        stream_idle_timeout_ms = 5000

        [[providers]]
        id = "chat"
        base_url = "{mock}/v1"
        wire_api = "chat"
        api_key = "sk-test"
        "#
    );
    let config: Config = toml::from_str(&config_text).unwrap();
    config.validate().unwrap();
    let gateway = spawn_gateway(config).await;

    let client = reqwest::Client::new();
    let unauthorized = client
        .post(format!("{gateway}/v1/responses"))
        .json(&json!({"model": "tomato-codex", "stream": true, "input": "hello"}))
        .send()
        .await
        .unwrap();
    assert_eq!(unauthorized.status(), StatusCode::UNAUTHORIZED);

    let authorized = client
        .post(format!("{gateway}/v1/responses"))
        .bearer_auth("local-test-key")
        .json(&json!({"model": "tomato-codex", "stream": true, "input": "hello"}))
        .send()
        .await
        .unwrap();
    assert_eq!(authorized.status(), StatusCode::OK);

    // `/admin/status` sat in the protected group before the M0 route split and
    // must keep requiring the token.
    let admin_unauthorized = client
        .get(format!("{gateway}/admin/status"))
        .send()
        .await
        .unwrap();
    assert_eq!(admin_unauthorized.status(), StatusCode::UNAUTHORIZED);
    let admin_authorized = client
        .get(format!("{gateway}/admin/status"))
        .bearer_auth("local-test-key")
        .send()
        .await
        .unwrap();
    assert_eq!(admin_authorized.status(), StatusCode::OK);

    // Probes stay open so external supervisors can see liveness.
    assert_eq!(
        client
            .get(format!("{gateway}/healthz"))
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::OK
    );
}

#[tokio::test]
async fn chat_adapter_reconstructs_namespaced_custom_exec_call() {
    let capture: Capture = Arc::default();
    let mock = spawn(
        Router::new()
            .route("/v1/chat/completions", post(lite_chat_mock))
            .with_state(capture.clone()),
    )
    .await;

    let config = parse_config(
        &format!(
            r#"
            [[providers]]
            id = "chat"
            base_url = "{mock}/v1"
            wire_api = "chat"
            api_key = "sk-test"
            max_concurrency = 4

            [providers.models]
            "tomato-codex" = "mock-chat"
            "#
        ),
        "",
    );
    let gateway = spawn_gateway(config).await;

    let response = reqwest::Client::new()
        .post(format!("{gateway}/v1/responses"))
        .json(&json!({
            "model": "tomato-codex",
            "stream": true,
            "input": [
                {
                    "type": "additional_tools",
                    "id": "at_test",
                    "role": "developer",
                    "tools": [{
                        "type": "namespace",
                        "name": "functions",
                        "description": "",
                        "tools": [{
                            "type": "custom",
                            "name": "exec",
                            "description": "Run JavaScript code to orchestrate tool calls"
                        }]
                    }]
                },
                {
                    "type": "message",
                    "role": "user",
                    "content": [{"type": "input_text", "text": "run"}]
                }
            ],
            "store": false
        }))
        .send()
        .await
        .unwrap();

    assert_eq!(response.status(), StatusCode::OK);
    let body = response.text().await.unwrap();

    {
        let captured = capture.lock().unwrap();
        let tools = captured.bodies[0]["tools"].as_array().unwrap();
        let exec = tools
            .iter()
            .find(|tool| tool["function"]["name"] == "functions__exec")
            .expect("namespaced custom exec should be flattened into a Chat function");
        assert_eq!(exec["type"], "function");
        assert_eq!(
            exec["function"]["parameters"]["properties"]["input"]["type"],
            "string"
        );
    }

    let events: Vec<Value> = body
        .lines()
        .filter_map(|line| line.strip_prefix("data: "))
        .filter_map(|data| serde_json::from_str::<Value>(data).ok())
        .collect();

    assert!(
        events
            .iter()
            .any(|event| event["type"] == "response.custom_tool_call_input.delta"),
        "{body}"
    );

    let item = events
        .iter()
        .find(|event| {
            event["type"] == "response.output_item.done"
                && event["item"]["type"] == "custom_tool_call"
        })
        .expect("custom_tool_call output item");
    assert_eq!(item["item"]["name"], "exec");
    assert_eq!(item["item"]["namespace"], "functions");
    assert_eq!(item["item"]["call_id"], "call_lite_exec");
    assert_eq!(item["item"]["input"], "text(1)");
}

// ---------------------------------------------------------------------------
// R1 · Chat Completions entry point
// ---------------------------------------------------------------------------

fn chat_body(stream: bool) -> Value {
    json!({
        "model": "tomato-codex",
        "stream": stream,
        "messages": [
            {"role": "system", "content": "be brief"},
            {"role": "user", "content": "hello"}
        ]
    })
}

fn chat_chunks(body: &str) -> Vec<Value> {
    body.lines()
        .filter_map(|line| line.strip_prefix("data: "))
        .filter_map(|data| serde_json::from_str::<Value>(data).ok())
        .collect()
}

fn done_frames(body: &str) -> usize {
    body.lines()
        .filter(|line| line.trim() == "data: [DONE]")
        .count()
}

fn collected_text(chunks: &[Value]) -> String {
    chunks
        .iter()
        .filter_map(|chunk| chunk["choices"][0]["delta"]["content"].as_str())
        .collect()
}

#[tokio::test]
async fn chat_entry_streams_chunks_on_chat_upstream() {
    let capture: Capture = Arc::default();
    let mock = spawn(
        Router::new()
            .route("/v1/chat/completions", post(chat_mock))
            .with_state(capture.clone()),
    )
    .await;

    let config = parse_config(
        &format!(
            r#"
            [[providers]]
            id = "chat"
            base_url = "{mock}/v1"
            wire_api = "chat"
            api_key = "sk-test"
            max_concurrency = 4

            [providers.models]
            "tomato-codex" = "mock-chat"
            "#
        ),
        "",
    );
    let gateway = spawn_gateway(config).await;

    let response = reqwest::Client::new()
        .post(format!("{gateway}/v1/chat/completions"))
        .json(&chat_body(true))
        .send()
        .await
        .unwrap();

    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(response.headers()["x-tomato-provider"], "chat");
    assert_eq!(response.headers()["content-type"], "text/event-stream");

    let body = response.text().await.unwrap();
    let chunks = chat_chunks(&body);
    assert_eq!(chunks[0]["object"], "chat.completion.chunk");
    assert_eq!(chunks[0]["choices"][0]["delta"]["role"], "assistant");
    assert_eq!(collected_text(&chunks), "Hello!");
    assert!(
        chunks
            .iter()
            .any(|chunk| chunk["choices"][0]["finish_reason"] == "stop"),
        "{body}"
    );
    assert_eq!(done_frames(&body), 1, "exactly one [DONE]");

    // The chat entry must reach the upstream as a normal chat request.
    let captured = capture.lock().unwrap();
    assert_eq!(captured.bodies[0]["model"], "mock-chat");
    assert_eq!(captured.bodies[0]["messages"][0]["role"], "system");
    assert_eq!(captured.bodies[0]["messages"][1]["content"], "hello");
}

#[tokio::test]
async fn chat_entry_streams_chunks_on_responses_upstream() {
    let capture: Capture = Arc::default();
    let mock = spawn(
        Router::new()
            .route("/v1/responses", post(responses_mock))
            .with_state(capture.clone()),
    )
    .await;

    let config = parse_config(
        &provider("responses", &format!("{mock}/v1"), "responses"),
        "",
    );
    let gateway = spawn_gateway(config).await;

    let response = reqwest::Client::new()
        .post(format!("{gateway}/v1/chat/completions"))
        .json(&chat_body(true))
        .send()
        .await
        .unwrap();

    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(response.headers()["x-tomato-provider"], "responses");
    let body = response.text().await.unwrap();
    let chunks = chat_chunks(&body);
    assert_eq!(collected_text(&chunks), "from secondary");
    assert_eq!(done_frames(&body), 1);

    // Internally the request stays a Responses request with `stream: true`.
    let captured = capture.lock().unwrap();
    assert_eq!(captured.bodies[0]["stream"], true);
    assert!(captured.bodies[0].get("messages").is_none());
}

#[tokio::test]
async fn chat_entry_streams_chunks_on_messages_upstream() {
    let capture: MessagesCapture = Arc::default();
    let mock = spawn(
        Router::new()
            .route("/v1/messages", post(messages_mock))
            .with_state(capture.clone()),
    )
    .await;

    let config = parse_config(
        &format!(
            r#"
            [[providers]]
            id = "claude"
            base_url = "{mock}"
            wire_api = "messages"
            api_key = "sk-test"
            max_concurrency = 4

            [providers.auth]
            type = "header"
            header = "x-api-key"
            prefix = ""

            [providers.models]
            "tomato-codex" = "mock-messages"
            "#
        ),
        "",
    );
    let gateway = spawn_gateway(config).await;

    let response = reqwest::Client::new()
        .post(format!("{gateway}/v1/chat/completions"))
        .json(&chat_body(true))
        .send()
        .await
        .unwrap();

    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(response.headers()["x-tomato-provider"], "claude");
    let body = response.text().await.unwrap();
    let chunks = chat_chunks(&body);
    assert_eq!(collected_text(&chunks), "checking");
    assert!(
        chunks
            .iter()
            .any(|chunk| chunk["choices"][0]["finish_reason"] == "tool_calls"),
        "{body}"
    );
    let tool_name = chunks
        .iter()
        .filter_map(|chunk| chunk["choices"][0]["delta"]["tool_calls"].as_array())
        .flatten()
        .find_map(|call| call["function"]["name"].as_str())
        .expect("tool call frame");
    assert_eq!(tool_name, "exec_command");
    assert_eq!(done_frames(&body), 1);
}

#[tokio::test]
async fn chat_entry_fails_over_without_visible_seam() {
    let primary = spawn(Router::new().route("/v1/responses", post(primary_failure))).await;
    let secondary_capture: Capture = Arc::default();
    let secondary = spawn(
        Router::new()
            .route("/v1/responses", post(responses_mock))
            .with_state(secondary_capture.clone()),
    )
    .await;

    let config = parse_config(
        &format!(
            "{}{}",
            provider("primary", &format!("{primary}/v1"), "responses"),
            provider("secondary", &format!("{secondary}/v1"), "responses")
        ),
        "",
    );
    let gateway = spawn_gateway(config).await;

    let response = reqwest::Client::new()
        .post(format!("{gateway}/v1/chat/completions"))
        .json(&chat_body(true))
        .send()
        .await
        .unwrap();

    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(response.headers()["x-tomato-provider"], "secondary");
    let body = response.text().await.unwrap();
    let chunks = chat_chunks(&body);
    assert_eq!(collected_text(&chunks), "from secondary");
    assert_eq!(done_frames(&body), 1, "one continuous stream, one [DONE]");
    assert_eq!(secondary_capture.lock().unwrap().bodies.len(), 1);
}

#[tokio::test]
async fn chat_entry_aggregates_when_client_asks_for_json() {
    let capture: Capture = Arc::default();
    let mock = spawn(
        Router::new()
            .route("/v1/chat/completions", post(chat_mock))
            .with_state(capture.clone()),
    )
    .await;

    let config = parse_config(
        &format!(
            r#"
            [[providers]]
            id = "chat"
            base_url = "{mock}/v1"
            wire_api = "chat"
            api_key = "sk-test"
            max_concurrency = 4

            [providers.models]
            "tomato-codex" = "mock-chat"
            "#
        ),
        "",
    );
    let gateway = spawn_gateway(config).await;

    let response = reqwest::Client::new()
        .post(format!("{gateway}/v1/chat/completions"))
        .json(&chat_body(false))
        .send()
        .await
        .unwrap();

    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(response.headers()["content-type"], "application/json");
    let body: Value = response.json().await.unwrap();
    assert_eq!(body["object"], "chat.completion");
    assert_eq!(body["choices"][0]["message"]["role"], "assistant");
    assert_eq!(body["choices"][0]["message"]["content"], "Hello!");
    assert_eq!(body["choices"][0]["finish_reason"], "stop");
    assert_eq!(body["usage"]["total_tokens"], 7);

    // Internally the upstream is still driven in streaming mode.
    assert_eq!(capture.lock().unwrap().bodies[0]["stream"], true);
}

#[tokio::test]
async fn chat_entry_rejects_unsupported_parameters() {
    let config = parse_config(
        &provider("responses", "http://127.0.0.1:9/v1", "responses"),
        "",
    );
    let gateway = spawn_gateway(config).await;

    let mut body = chat_body(true);
    body["seed"] = json!(42);
    let response = reqwest::Client::new()
        .post(format!("{gateway}/v1/chat/completions"))
        .json(&body)
        .send()
        .await
        .unwrap();

    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    let body: Value = response.json().await.unwrap();
    assert_eq!(body["error"]["code"], "unsupported_parameter");
    assert_eq!(body["error"]["param"], "seed");
}

// ---------------------------------------------------------------------------
// R2 · Lifecycle
// ---------------------------------------------------------------------------

async fn spawn_gateway_with_state(config: Config, config_path: &str) -> (String, AppState) {
    let state = AppState::new(config, config_path).unwrap();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let served = state.clone();
    tokio::spawn(async move {
        axum::serve(
            listener,
            build_app(served).into_make_service_with_connect_info::<std::net::SocketAddr>(),
        )
        .await
        .unwrap();
    });
    (format!("http://{address}"), state)
}

#[tokio::test]
async fn admin_shutdown_answers_then_triggers_drain() {
    let config = parse_config(
        &provider("responses", "http://127.0.0.1:9/v1", "responses"),
        "",
    );
    let (gateway, state) = spawn_gateway_with_state(config, "").await;
    assert!(!state.shutdown.is_triggered());

    let response = reqwest::Client::new()
        .post(format!("{gateway}/admin/shutdown"))
        .send()
        .await
        .unwrap();

    assert_eq!(response.status(), StatusCode::ACCEPTED);
    let body: Value = response.json().await.unwrap();
    assert_eq!(body["status"], "draining");
    assert!(state.shutdown.is_triggered(), "shutdown must be triggered");
}

#[tokio::test]
async fn admin_reload_applies_the_new_provider_chain() {
    let first_capture: Capture = Arc::default();
    let first = spawn(
        Router::new()
            .route("/v1/responses", post(responses_mock))
            .with_state(first_capture.clone()),
    )
    .await;
    let second = spawn(Router::new().route("/v1/responses", post(responses_mock_b))).await;

    let config_path =
        std::env::temp_dir().join(format!("tomato_router-reload-{}.toml", std::process::id()));
    let write = |provider_id: &str, base_url: &str| {
        std::fs::write(
            &config_path,
            format!(
                r#"
                [server]
                listen = "127.0.0.1:0"
                first_byte_timeout_ms = 5000
                stream_idle_timeout_ms = 5000

                [[providers]]
                id = "{provider_id}"
                base_url = "{base_url}"
                wire_api = "responses"
                api_key = "sk-test"

                [providers.models]
                "tomato-codex" = "{provider_id}-upstream"
                "#
            ),
        )
        .unwrap();
    };

    write("before", &format!("{first}/v1"));
    let config: Config = toml::from_str(&std::fs::read_to_string(&config_path).unwrap()).unwrap();
    let (gateway, state) = spawn_gateway_with_state(config, &config_path.to_string_lossy()).await;

    let client = reqwest::Client::new();
    let before = client
        .post(format!("{gateway}/v1/chat/completions"))
        .json(&chat_body(true))
        .send()
        .await
        .unwrap();
    assert_eq!(before.headers()["x-tomato-provider"], "before");

    write("after", &format!("{second}/v1"));
    let reload = client
        .post(format!("{gateway}/admin/reload"))
        .send()
        .await
        .unwrap();
    assert_eq!(reload.status(), StatusCode::OK);
    let summary: Value = reload.json().await.unwrap();
    assert_eq!(summary["status"], "reloaded");
    assert_eq!(summary["providers"], 1);
    assert_eq!(summary["breakers_reset"], true);

    let after = client
        .post(format!("{gateway}/v1/chat/completions"))
        .json(&chat_body(true))
        .send()
        .await
        .unwrap();
    assert_eq!(after.status(), StatusCode::OK);
    assert_eq!(after.headers()["x-tomato-provider"], "after");
    assert_eq!(state.runtime().config.providers[0].id, "after");

    let _ = std::fs::remove_file(&config_path);
}

#[tokio::test]
async fn admin_reload_keeps_the_old_snapshot_when_the_file_is_invalid() {
    let mock_capture: Capture = Arc::default();
    let mock = spawn(
        Router::new()
            .route("/v1/responses", post(responses_mock))
            .with_state(mock_capture.clone()),
    )
    .await;
    let config_path = std::env::temp_dir().join(format!(
        "tomato_router-reload-bad-{}.toml",
        std::process::id()
    ));
    std::fs::write(
        &config_path,
        format!(
            r#"
            [server]
            listen = "127.0.0.1:0"
            first_byte_timeout_ms = 5000
            stream_idle_timeout_ms = 5000

            [[providers]]
            id = "good"
            base_url = "{mock}/v1"
            wire_api = "responses"
            api_key = "sk-test"

            [providers.models]
            "tomato-codex" = "good-upstream"
            "#
        ),
    )
    .unwrap();
    let config: Config = toml::from_str(&std::fs::read_to_string(&config_path).unwrap()).unwrap();
    let (gateway, state) = spawn_gateway_with_state(config, &config_path.to_string_lossy()).await;

    std::fs::write(
        &config_path,
        r#"
        [server]
        listen = "127.0.0.1:0"

        [[providers]]
        id = "broken"
        base_url = "not a url"
        api_key = "sk-test"
        "#,
    )
    .unwrap();

    let response = reqwest::Client::new()
        .post(format!("{gateway}/admin/reload"))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    let body: Value = response.json().await.unwrap();
    assert!(
        body["error"]["message"]
            .as_str()
            .unwrap()
            .contains("invalid base_url"),
        "{body}"
    );
    assert_eq!(
        state.runtime().config.providers[0].id,
        "good",
        "the previous snapshot must survive a failed reload"
    );

    let _ = std::fs::remove_file(&config_path);
}

async fn responses_mock_b(body: Bytes) -> Json<Value> {
    let _: Value = serde_json::from_slice(&body).unwrap();
    Json(json!({
        "id": "resp_b",
        "object": "response",
        "status": "completed",
        "output": [{
            "type": "message",
            "role": "assistant",
            "content": [{"type": "output_text", "text": "from reloaded", "annotations": []}]
        }]
    }))
}

/// R5.5 · second instance on a taken port exits with code 3 and a readable
/// message. Uses the fixed development port so it never touches 8787.
#[tokio::test]
async fn second_instance_on_the_same_port_exits_with_code_three() {
    use std::process::{Command, Stdio};
    use std::time::Duration;

    let config_path =
        std::env::temp_dir().join(format!("tomato_router-port-{}.toml", std::process::id()));
    std::fs::write(
        &config_path,
        r#"
        [server]
        listen = "127.0.0.1:18787"
        first_byte_timeout_ms = 5000
        stream_idle_timeout_ms = 5000

        [[providers]]
        id = "relay"
        base_url = "http://127.0.0.1:9/v1"
        api_key = "sk-test"
        "#,
    )
    .unwrap();

    let binary = env!("CARGO_BIN_EXE_tomato_router");
    let mut first = Command::new(binary)
        .arg("--config")
        .arg(&config_path)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn first instance");

    let client = reqwest::Client::new();
    let mut ready = false;
    for _ in 0..100 {
        if client
            .get("http://127.0.0.1:18787/healthz")
            .send()
            .await
            .is_ok()
        {
            ready = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }

    if !ready {
        let _ = first.kill();
        let _ = first.wait();
        let _ = std::fs::remove_file(&config_path);
        panic!("first instance never became ready on 127.0.0.1:18787");
    }

    let second = Command::new(binary)
        .arg("--config")
        .arg(&config_path)
        .output()
        .expect("spawn second instance");
    let code = second.status.code();
    let stderr = String::from_utf8_lossy(&second.stderr).to_string();

    let _ = first.kill();
    let _ = first.wait();
    let _ = std::fs::remove_file(&config_path);

    assert_eq!(code, Some(3), "stderr: {stderr}");
    assert!(
        stderr.contains("already running"),
        "stderr must name the running instance: {stderr}"
    );
    assert!(stderr.contains("18787"), "stderr: {stderr}");
}
