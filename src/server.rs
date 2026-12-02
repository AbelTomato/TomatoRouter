use std::collections::HashMap;
use std::future::Future;
use std::net::SocketAddr;
use std::time::Duration;

use anyhow::{Context, Result};
use axum::extract::connect_info::ConnectInfo;
use axum::extract::{DefaultBodyLimit, Path, Request, State};
use axum::http::{HeaderMap, StatusCode, Uri, header};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use bytes::Bytes;
use serde_json::{Value, json};
use tokio::net::TcpListener;
use tower_http::trace::TraceLayer;

use crate::config::Config;
use crate::error::GatewayError;
use crate::gateway;
use crate::state::{AppState, Runtime};

/// Features advertised by `/healthz`. Desk compares this list to decide whether
/// the running gateway is new enough, so the order is fixed.
pub const FEATURES: &[&str] = &["responses", "chat"];

/// Service identifier advertised on `/healthz`, `/admin/status` and `/`.
///
/// Desk compares this value to decide whether a listening port belongs to a
/// gateway, so it is a cross-process contract and must stay in sync with the
/// client side.
pub const SERVICE_NAME: &str = "tomato_router";

/// Service identifier used before the project was renamed to `TomatoRouter`.
///
/// Only accepted when probing an already-running instance, so that an old
/// binary and a new one can still recognise each other on the same port.
const LEGACY_SERVICE_NAME: &str = "tomato-router";

/// Bind the configured address and return the listener plus the actual address.
pub async fn bind(listen: &str) -> Result<(TcpListener, SocketAddr)> {
    let listener = TcpListener::bind(listen)
        .await
        .with_context(|| format!("failed to bind {listen}"))?;
    let actual = listener
        .local_addr()
        .with_context(|| "failed to read local address")?;
    Ok((listener, actual))
}

/// A TomatoRouter instance that already owns the requested port.
#[derive(Debug, Clone)]
pub struct ExistingInstance {
    pub port: u16,
    pub pid: u64,
    pub instance_id: String,
    pub version: String,
}

/// Ask whatever is listening on `listen` whether it is a TomatoRouter.
///
/// Three outcomes are distinguished, which is what spec §5.5 needs:
/// a Router (attach), something else (report the bind error), and nothing at all
/// (report the bind error). Only the first case produces exit code 3.
pub async fn probe_existing(listen: &str) -> Option<ExistingInstance> {
    let (host, port) = split_listen(listen)?;
    let client = reqwest::Client::builder()
        .timeout(Duration::from_millis(500))
        .build()
        .ok()?;
    let response = client
        .get(format!("http://{host}:{port}/healthz"))
        .send()
        .await
        .ok()?;
    if !response.status().is_success() {
        return None;
    }
    let body: Value = response.json().await.ok()?;
    let service = body.get("service").and_then(Value::as_str);
    if !matches!(service, Some(SERVICE_NAME) | Some(LEGACY_SERVICE_NAME)) {
        return None;
    }
    Some(ExistingInstance {
        port,
        pid: body.get("pid").and_then(Value::as_u64).unwrap_or(0),
        instance_id: body
            .get("instance_id")
            .and_then(Value::as_str)
            .unwrap_or("unknown")
            .to_string(),
        version: body
            .get("version")
            .and_then(Value::as_str)
            .unwrap_or("unknown")
            .to_string(),
    })
}

/// Split `listen` into a probe-able host and port. Wildcard binds are probed on
/// loopback because that is always reachable from the same machine.
fn split_listen(listen: &str) -> Option<(String, u16)> {
    let (host, port) = listen.rsplit_once(':')?;
    let port: u16 = port.trim().parse().ok()?;
    let host = host.trim().trim_matches(['[', ']']);
    let host = match host {
        "0.0.0.0" | "" => "127.0.0.1".to_string(),
        "::" => "[::1]".to_string(),
        other if other.contains(':') => format!("[{other}]"),
        other => other.to_string(),
    };
    Some((host, port))
}

/// Serve an Axum application until the shutdown future resolves.///
/// Connect info is enabled because `/admin/shutdown` and `/admin/reload` only
/// accept loopback peers, and `ConnectInfo` is the only way to see the peer
/// address inside a handler.
pub async fn serve<F>(listener: TcpListener, app: Router, shutdown: F) -> Result<()>
where
    F: Future<Output = ()> + Send + 'static,
{
    axum::serve(
        listener,
        app.into_make_service_with_connect_info::<SocketAddr>(),
    )
    .with_graceful_shutdown(shutdown)
    .await
    .context("HTTP server failed")
}

/// Build the full application.
///
/// Routes are grouped so that the chat entry point (R1) and the lifecycle
/// endpoints (R2) can be developed independently:
///
/// * `v1_routes`      — harness-facing API, behind local auth and the body limit.
/// * `admin_routes`   — read-only introspection plus the two lifecycle verbs.
/// * `lifecycle_routes` — unauthenticated liveness/readiness probes.
pub fn build_app(state: AppState) -> Router {
    let max_body_bytes = state.runtime().config.server.max_body_bytes;

    let auth = middleware::from_fn_with_state(state.clone(), require_auth);

    let protected = v1_routes()
        .route_layer(auth.clone())
        .layer(DefaultBodyLimit::max(max_body_bytes));

    // `/admin/status` used to sit in the protected group and must keep its auth
    // semantics. The two lifecycle verbs additionally require a loopback peer
    // inside their handlers, because the default config has no token at all.
    let admin = admin_routes().route_layer(auth);

    Router::new()
        .merge(lifecycle_routes())
        .merge(admin)
        .merge(protected)
        .fallback(not_found)
        .layer(TraceLayer::new_for_http())
        .with_state(state)
}

/// Harness-facing API surface. Everything here is protected by the local API key
/// when `server.require_auth` is enabled.
fn v1_routes() -> Router<AppState> {
    Router::new()
        .route("/v1/responses", post(responses))
        .route("/v1/chat/completions", post(chat_completions))
        .route("/v1/models", get(list_models))
        .route("/v1/models/{model}", get(get_model))
        .route("/v1/responses/{response_id}", get(get_response))
}

/// Operator-facing routes. `/admin/status` is read-only; the two verbs are
/// guarded by a loopback peer check inside their handlers.
fn admin_routes() -> Router<AppState> {
    Router::new()
        .route("/admin/status", get(admin_status))
        .route("/admin/shutdown", post(admin_shutdown))
        .route("/admin/reload", post(admin_reload))
}

/// Probes that must answer without credentials.
fn lifecycle_routes() -> Router<AppState> {
    Router::new()
        .route("/", get(index))
        .route("/healthz", get(healthz))
        .route("/readyz", get(readyz))
}

async fn responses(
    State(state): State<AppState>,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Response, GatewayError> {
    state.metrics.record_request();
    if body.is_empty() {
        return Err(GatewayError::bad_request("request body is empty"));
    }
    let request: Value = serde_json::from_slice(&body)
        .map_err(|error| GatewayError::bad_request(format!("invalid JSON body: {error}")))?;
    let model = request
        .get("model")
        .and_then(Value::as_str)
        .filter(|model| !model.is_empty())
        .map(str::to_string)
        .ok_or_else(|| GatewayError::bad_request("missing `model`"))?;
    let stream = request
        .get("stream")
        .and_then(Value::as_bool)
        .unwrap_or(false);

    let runtime = state.runtime();
    tracing::info!(
        model,
        stream,
        bytes = body.len(),
        "received Responses request"
    );
    if runtime.config.server.log_request_bodies {
        let preview: String = String::from_utf8_lossy(&body)
            .chars()
            .take(64_000)
            .collect();
        tracing::info!(body = %preview, "request body");
    }

    gateway::execute(&runtime, request, &model, stream, &headers).await
}

/// Chat Completions entry point.
///
/// The request is translated into a Responses request, served by the exact same
/// provider chain as `/v1/responses`, and the resulting Responses event stream
/// is translated back into `chat.completion.chunk` frames.
async fn chat_completions(
    State(state): State<AppState>,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Response, GatewayError> {
    state.metrics.record_request();
    if body.is_empty() {
        return Err(GatewayError::bad_request("request body is empty"));
    }
    let request: Value = serde_json::from_slice(&body)
        .map_err(|error| GatewayError::bad_request(format!("invalid JSON body: {error}")))?;

    let ingress = crate::protocol::chat_ingress::to_responses_request(&request)?;
    let runtime = state.runtime();

    tracing::info!(
        model = %ingress.model,
        stream = ingress.stream,
        bytes = body.len(),
        "received Chat Completions request"
    );
    if runtime.config.server.log_request_bodies {
        let preview: String = String::from_utf8_lossy(&body)
            .chars()
            .take(64_000)
            .collect();
        tracing::info!(body = %preview, "request body");
    }

    gateway::execute_chat_ingress(&runtime, ingress, &headers).await
}

async fn list_models(State(state): State<AppState>) -> Json<Value> {
    let runtime = state.runtime();
    let created = state.started_at_unix();
    let data: Vec<Value> = runtime
        .router
        .model_ids()
        .into_iter()
        .map(|id| model_json(&id, created))
        .collect();
    Json(json!({
        "object": "list",
        "data": data,
    }))
}

async fn get_model(
    State(state): State<AppState>,
    Path(model): Path<String>,
) -> Result<Json<Value>, GatewayError> {
    let runtime = state.runtime();
    if runtime.router.model_ids().iter().any(|id| id == &model) {
        Ok(Json(model_json(&model, state.started_at_unix())))
    } else {
        Err(GatewayError::not_found(format!(
            "model `{model}` is not configured"
        )))
    }
}

async fn get_response(Path(response_id): Path<String>) -> GatewayError {
    GatewayError::not_found(format!(
        "response `{response_id}` is not stored by this stateless gateway; use `store: false` \
         and send full input history"
    ))
}

async fn healthz(State(state): State<AppState>) -> Json<Value> {
    let runtime = state.runtime();
    Json(json!({
        "status": "ok",
        "service": SERVICE_NAME,
        "version": env!("CARGO_PKG_VERSION"),
        "features": FEATURES,
        "pid": std::process::id(),
        "instance_id": state.instance_id,
        "providers": runtime.providers.all().len(),
        "uptime_seconds": state.uptime_seconds(),
        "requests_total": state.metrics.requests_total(),
    }))
}

async fn readyz(State(state): State<AppState>) -> Response {
    let runtime = state.runtime();
    let available = runtime
        .providers
        .all()
        .iter()
        .filter(|provider| provider.breaker_available())
        .count();
    let status = if available > 0 {
        StatusCode::OK
    } else {
        StatusCode::SERVICE_UNAVAILABLE
    };
    (
        status,
        Json(json!({
            "status": if available > 0 { "ready" } else { "unavailable" },
            "available_providers": available,
            "total_providers": runtime.providers.all().len(),
        })),
    )
        .into_response()
}

async fn admin_status(State(state): State<AppState>) -> Json<Value> {
    let runtime = state.runtime();
    let auth: HashMap<String, (bool, String)> = runtime
        .config
        .provider_env_status()
        .into_iter()
        .map(|(id, ok, detail)| (id, (ok, detail)))
        .collect();

    let providers: Vec<Value> = runtime
        .providers
        .all()
        .iter()
        .map(|provider| {
            let mut status = provider.status();
            if let Some((ok, detail)) = auth.get(&provider.config.id) {
                status["auth"] = json!({
                    "ok": ok,
                    "detail": detail,
                });
            }
            status
        })
        .collect();

    let routes: Vec<Value> = runtime
        .config
        .routes
        .iter()
        .map(|route| {
            json!({
                "model": route.model,
                "chain": route.chain,
            })
        })
        .collect();

    Json(json!({
        "service": SERVICE_NAME,
        "version": env!("CARGO_PKG_VERSION"),
        "pid": std::process::id(),
        "instance_id": state.instance_id,
        "uptime_seconds": state.uptime_seconds(),
        "requests_total": state.metrics.requests_total(),
        "listen": runtime.config.server.listen,
        "require_auth": runtime.config.server.require_auth,
        "providers": providers,
        "routes": routes,
    }))
}

async fn index(State(state): State<AppState>) -> Json<Value> {
    let runtime = state.runtime();
    Json(json!({
        "service": SERVICE_NAME,
        "version": env!("CARGO_PKG_VERSION"),
        "description": "Strict-priority OpenAI-compatible gateway (Responses + Chat Completions)",
        "providers": runtime.providers.all().len(),
        "endpoints": {
            "responses": "POST /v1/responses",
            "chat_completions": "POST /v1/chat/completions",
            "models": "GET /v1/models",
            "health": "GET /healthz",
            "readiness": "GET /readyz",
            "status": "GET /admin/status",
            "reload": "POST /admin/reload",
            "shutdown": "POST /admin/shutdown",
        },
    }))
}

async fn admin_shutdown(
    State(state): State<AppState>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
) -> Result<Response, GatewayError> {
    require_local(&state, peer, &headers)?;

    // The response is fully constructed before the trigger fires, and graceful
    // shutdown waits for this request's connection to close, so the client
    // always sees the 202 before the socket goes away.
    state.shutdown.trigger();
    tracing::info!("shutdown requested via /admin/shutdown");
    Ok((StatusCode::ACCEPTED, Json(json!({"status": "draining"}))).into_response())
}

async fn admin_reload(
    State(state): State<AppState>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
) -> Result<Json<Value>, GatewayError> {
    require_local(&state, peer, &headers)?;

    if state.config_path.as_os_str().is_empty() {
        return Err(GatewayError::bad_request(
            "this instance was started without a configuration path; reload is unavailable",
        ));
    }

    let previous = state.runtime();
    let mut config = Config::load(&state.config_path)
        .map_err(|error| GatewayError::bad_request(format!("{error:#}")))?;

    // The listening socket cannot move without a restart, so the snapshot keeps
    // reporting the address that is actually bound. Desk sees `listen_changed`
    // and asks the user to restart.
    let listen_changed = config.server.listen != previous.config.server.listen;
    if listen_changed {
        config.server.listen = previous.config.server.listen.clone();
    }

    let runtime =
        Runtime::build(config).map_err(|error| GatewayError::bad_request(format!("{error:#}")))?;
    let summary = json!({
        "status": "reloaded",
        "providers": runtime.providers.all().len(),
        "routes": runtime.config.routes.len(),
        "listen": runtime.config.server.listen,
        "listen_changed": listen_changed,
        // Rebuilding the registry drops breaker counters and semaphore state.
        // In-flight requests keep their old provider handles and finish.
        "breakers_reset": true,
    });
    let instance_id = state.instance_id.clone();
    state.replace_runtime(runtime);

    tracing::info!(
        instance = %instance_id,
        listen_changed,
        "configuration reloaded"
    );
    Ok(Json(summary))
}

/// Lifecycle verbs are local-only. A loopback peer check is required even when
/// `require_auth` is off, because the default configuration has no token.
fn require_local(
    state: &AppState,
    peer: SocketAddr,
    headers: &HeaderMap,
) -> Result<(), GatewayError> {
    if !peer.ip().is_loopback() {
        return Err(GatewayError::forbidden(
            "lifecycle endpoints only accept loopback connections",
        ));
    }

    let runtime = state.runtime();
    if !runtime.config.server.require_auth {
        return Ok(());
    }
    let authorized = provided_token(headers)
        .map(|token| {
            runtime
                .api_keys
                .iter()
                .any(|key| constant_time_eq(key.as_bytes(), token.as_bytes()))
        })
        .unwrap_or(false);
    if authorized {
        Ok(())
    } else {
        Err(GatewayError::unauthorized())
    }
}

async fn not_found(method: axum::http::Method, uri: Uri) -> GatewayError {
    GatewayError::not_found(format!("no route for {method} {uri}"))
}

async fn require_auth(State(state): State<AppState>, request: Request, next: Next) -> Response {
    let runtime = state.runtime();
    if !runtime.config.server.require_auth {
        return next.run(request).await;
    }

    let provided = provided_token(request.headers());
    let authorized = provided
        .map(|token| {
            runtime
                .api_keys
                .iter()
                .any(|key| constant_time_eq(key.as_bytes(), token.as_bytes()))
        })
        .unwrap_or(false);

    if authorized {
        next.run(request).await
    } else {
        let mut response = GatewayError::unauthorized().into_response();
        response.headers_mut().insert(
            header::WWW_AUTHENTICATE,
            header::HeaderValue::from_static("Bearer"),
        );
        response
    }
}

fn provided_token(headers: &HeaderMap) -> Option<&str> {
    if let Some(value) = headers
        .get(header::AUTHORIZATION)
        .and_then(|value| value.to_str().ok())
        && let Some((scheme, token)) = value.trim().split_once(' ')
        && scheme.eq_ignore_ascii_case("bearer")
    {
        return Some(token.trim());
    }
    headers
        .get("x-api-key")
        .and_then(|value| value.to_str().ok())
        .map(str::trim)
        .filter(|token| !token.is_empty())
}

fn constant_time_eq(left: &[u8], right: &[u8]) -> bool {
    if left.len() != right.len() {
        return false;
    }
    let mut difference = 0u8;
    for (left, right) in left.iter().zip(right) {
        difference |= left ^ right;
    }
    difference == 0
}

fn model_json(id: &str, created: u64) -> Value {
    json!({
        "id": id,
        "object": "model",
        "created": created,
        "owned_by": SERVICE_NAME,
    })
}
