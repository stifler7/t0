pub mod assets;
pub mod bridge;
pub mod mcp;
pub mod qr;
pub mod security;

use anyhow::{Context, Result};
use axum::body::Bytes;
use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
use axum::extract::{ConnectInfo, DefaultBodyLimit, Path, Query, Request, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use serde::Deserialize;
use serde_json::{Value, json};
use std::net::SocketAddr;
use std::str::FromStr;
use std::sync::Arc;
use t0_core::AccessMode;
use tokio::net::TcpListener;
use tokio::sync::broadcast;

pub use assets::{WebAssets, sanitize_asset_path, serve_embedded_asset};
pub use bridge::{DaemonBridge, TerminalDaemonBridge, cwd_project_leaf, profiles_to_json};
pub use mcp::handle_mcp_jsonrpc;
pub use qr::{pairing_url, render_pairing_qr};
pub use security::{
    constant_time_token_eq, extract_bearer_token, load_or_create_token, resolve_bind_addr,
    validate_bind_ip, validate_safe_id, validate_ws_origin,
};

pub const CONTENT_SECURITY_POLICY: &str = "default-src 'self'; script-src 'self'; style-src 'self'; img-src 'self' data:; connect-src 'self' ws: wss:; font-src 'self'; object-src 'none'; frame-ancestors 'none'; base-uri 'self'";

pub struct ServerState {
    pub bridge: Arc<dyn DaemonBridge>,
    pub auth_token: String,
    pub events_tx: broadcast::Sender<Value>,
    pub mcp_ceiling: AccessMode,
}

impl ServerState {
    pub fn new(bridge: Arc<dyn DaemonBridge>, auth_token: String) -> Self {
        let (events_tx, _) = broadcast::channel(256);
        Self {
            bridge,
            auth_token,
            events_tx,
            mcp_ceiling: AccessMode::Supervised,
        }
    }

    pub fn with_mcp_ceiling(mut self, ceiling: AccessMode) -> Self {
        self.mcp_ceiling = ceiling;
        self
    }
}

/// Builds the full `t0-server` Axum router with:
/// - Bearer-authenticated `/api/*` endpoints (`Cache-Control: no-store`)
/// - Bearer-authenticated `/mcp` JSON-RPC 2.0 endpoint (`Cache-Control: no-store`)
/// - Origin + token validated `/ws/state` live stream
/// - Loopback-only `/internal/hook` ingest endpoint
/// - Embedded Mobile PWA static assets at `/` and `/{*path}`
/// - Strict security headers on every response
pub fn build_router(state: Arc<ServerState>) -> Router {
    let api_routes = Router::new()
        .route("/health", get(api_health))
        .route("/panes", get(api_list_panes))
        .route("/panes/{id}/text", get(api_get_pane_text))
        .route(
            "/panes/{id}/send",
            post(api_send_pane_text).layer(DefaultBodyLimit::max(64 * 1024)),
        )
        .route("/panes/{id}/approve", post(api_approve_pane))
        .route(
            "/panes/{id}/deny",
            post(api_deny_pane).layer(DefaultBodyLimit::max(16 * 1024)),
        )
        .route("/profiles", get(api_list_profiles))
        .route("/spawn", post(api_spawn_profile))
        .route("/chat/{pane_id}", get(api_get_chat))
        .route("/usage", get(api_get_usage))
        .route("/orch", get(api_get_orch))
        .route("/orch/diff/{dispatch_id}", get(api_orch_diff))
        .route(
            "/orch/comment",
            post(api_orch_comment).layer(DefaultBodyLimit::max(16 * 1024)),
        )
        .route(
            "/orch/workers/{dispatch_id}/stop",
            post(api_orch_stop_worker),
        )
        .route(
            "/orch/fanout",
            post(api_orch_fanout).layer(DefaultBodyLimit::max(16 * 1024)),
        )
        .route(
            "/orch/reply",
            post(api_orch_reply).layer(DefaultBodyLimit::max(64 * 1024)),
        )
        .route(
            "/orch/gates/{id}/resolve",
            post(api_resolve_gate).layer(DefaultBodyLimit::max(16 * 1024)),
        )
        .route(
            "/orch/spawn",
            post(api_orch_spawn).layer(DefaultBodyLimit::max(16 * 1024)),
        )
        .route(
            "/orch/review-loop",
            post(api_orch_review_loop).layer(DefaultBodyLimit::max(64 * 1024)),
        )
        .route("/bots", get(api_get_bots))
        .route("/bots/{name}/run", post(api_trigger_bot))
        .route("/hosts", get(api_list_hosts))
        .route_layer(middleware::from_fn_with_state(
            state.clone(),
            require_bearer_auth,
        ));

    let mcp_route = Router::new()
        .route(
            "/mcp",
            post(mcp_http_handler).layer(DefaultBodyLimit::max(64 * 1024)),
        )
        .route_layer(middleware::from_fn_with_state(
            state.clone(),
            require_bearer_auth,
        ));

    Router::new()
        .nest("/api", api_routes)
        .merge(mcp_route)
        .route("/ws/state", get(ws_state_handler))
        .route(
            "/internal/hook",
            post(internal_hook_handler).layer(DefaultBodyLimit::max(256 * 1024)),
        )
        .route("/", get(static_index_handler))
        .route("/{*path}", get(static_asset_handler))
        .layer(middleware::from_fn(apply_security_headers))
        .with_state(state)
}

/// Validates the bind IP against the hard loopback/Tailscale guard and starts the server.
pub async fn serve(bind_addr: SocketAddr, state: Arc<ServerState>) -> Result<()> {
    validate_bind_ip(bind_addr.ip())?;
    let listener = TcpListener::bind(bind_addr)
        .await
        .with_context(|| format!("binding t0-server to {bind_addr}"))?;
    let router = build_router(state);
    axum::serve(
        listener,
        router.into_make_service_with_connect_info::<SocketAddr>(),
    )
    .await
    .context("running t0-server")
}

async fn apply_security_headers(req: Request, next: Next) -> Response {
    let query_has_token = req
        .uri()
        .query()
        .map(|q| q.split('&').any(|kv| kv.starts_with("token=")))
        .unwrap_or(false);
    let is_sensitive = query_has_token
        || req.uri().path().starts_with("/api/")
        || req.uri().path().starts_with("/internal/")
        || req.uri().path() == "/mcp";
    let mut res = next.run(req).await;
    let headers = res.headers_mut();

    headers.insert(
        header::CONTENT_SECURITY_POLICY,
        HeaderValue::from_static(CONTENT_SECURITY_POLICY),
    );
    headers.insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    headers.insert(header::X_FRAME_OPTIONS, HeaderValue::from_static("DENY"));
    headers.insert(
        header::REFERRER_POLICY,
        HeaderValue::from_static("no-referrer"),
    );
    if is_sensitive {
        headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    }
    res
}

async fn require_bearer_auth(
    State(state): State<Arc<ServerState>>,
    req: Request,
    next: Next,
) -> Response {
    let Some(provided) = extract_bearer_token(req.headers()) else {
        return json_error(StatusCode::UNAUTHORIZED, "missing bearer token");
    };
    if !constant_time_token_eq(&state.auth_token, provided) {
        return json_error(StatusCode::UNAUTHORIZED, "invalid bearer token");
    }
    next.run(req).await
}

fn json_error(status: StatusCode, message: impl Into<String>) -> Response {
    (status, Json(json!({ "error": message.into() }))).into_response()
}

fn validate_orch_identifier(id: &str) -> anyhow::Result<()> {
    t0_orch::validate_safe_identifier(id)?;
    if id.bytes().all(|b| b.is_ascii_digit()) {
        anyhow::bail!("identifier '{id}' must not be numeric-only");
    }
    Ok(())
}

fn map_bridge_error(err: anyhow::Error) -> Response {
    let msg = err.to_string();
    let chain_lower = format!("{err:#}").to_ascii_lowercase();
    let msg_lower = msg.to_ascii_lowercase();
    if chain_lower.contains("quota paused")
        || chain_lower.contains("budget paused")
        || chain_lower.contains("guardrail pause")
        || chain_lower.contains("too many requests")
    {
        json_error(StatusCode::TOO_MANY_REQUESTS, msg)
    } else if chain_lower.contains("already resolved")
        || chain_lower.contains("conflicting")
        || chain_lower.contains("could not be leased")
        || chain_lower.contains("unique constraint")
        || chain_lower.contains("already exists")
    {
        json_error(StatusCode::CONFLICT, msg)
    } else if chain_lower.contains("invalid ")
        || chain_lower.contains("identifier ")
        || chain_lower.contains("must not be empty")
        || chain_lower.contains("not one of the declared options")
    {
        json_error(StatusCode::BAD_REQUEST, msg)
    } else if chain_lower.contains("unknown") || chain_lower.contains("not found") {
        json_error(StatusCode::NOT_FOUND, msg)
    } else if chain_lower.starts_with("unsupported:")
        || chain_lower.contains(": unsupported:")
        || msg_lower.starts_with("unsupported")
        || chain_lower.contains("not supported")
        || chain_lower.contains("does not support")
    {
        json_error(StatusCode::NOT_IMPLEMENTED, msg)
    } else {
        eprintln!("t0-server bridge error: {err:#}");
        json_error(StatusCode::INTERNAL_SERVER_ERROR, "internal server error")
    }
}

// --- Static PWA handlers ---

async fn static_index_handler() -> Response {
    serve_embedded_asset("index.html")
}

async fn static_asset_handler(Path(path): Path<String>) -> Response {
    // Never fall through to static assets for reserved namespaces
    if path.starts_with("api/")
        || path == "api"
        || path.starts_with("mcp/")
        || path == "mcp"
        || path.starts_with("ws/")
        || path == "ws"
        || path.starts_with("internal/")
        || path == "internal"
    {
        return json_error(StatusCode::NOT_FOUND, "endpoint not found");
    }
    serve_embedded_asset(&path)
}

// --- Authenticated API handlers ---

async fn api_health() -> impl IntoResponse {
    Json(json!({ "ok": true }))
}

async fn api_list_panes(State(state): State<Arc<ServerState>>) -> Response {
    let bridge = state.bridge.clone();
    match tokio::task::spawn_blocking(move || bridge.list_panes()).await {
        Ok(Ok(panes)) => Json(json!({ "panes": panes })).into_response(),
        Ok(Err(err)) => map_bridge_error(err),
        Err(err) => map_bridge_error(anyhow::anyhow!("blocking task failed: {err}")),
    }
}

#[derive(Debug, Deserialize)]
struct PaneTextQuery {
    lines: Option<i32>,
    #[serde(default)]
    escapes: bool,
}

async fn api_get_pane_text(
    State(state): State<Arc<ServerState>>,
    Path(id): Path<String>,
    Query(query): Query<PaneTextQuery>,
) -> Response {
    if let Err(err) = validate_safe_id(&id) {
        return json_error(StatusCode::BAD_REQUEST, err.to_string());
    }
    let safe_lines = query.lines.map(|n| n.clamp(1, 5000));
    let bridge = state.bridge.clone();
    let id_clone = id.clone();
    let escapes = query.escapes;
    match tokio::task::spawn_blocking(move || bridge.get_pane_text(&id_clone, safe_lines, escapes))
        .await
    {
        Ok(Ok(text)) => {
            Json(json!({ "pane_id": id, "supported": true, "text": text })).into_response()
        }
        Ok(Err(err)) => {
            let msg = err.to_string();
            if msg.to_ascii_lowercase().contains("unsupported")
                || msg.to_ascii_lowercase().contains("not supported")
            {
                Json(json!({
                    "pane_id": id,
                    "supported": false,
                    "notice": msg,
                    "text": ""
                }))
                .into_response()
            } else {
                map_bridge_error(err)
            }
        }
        Err(err) => map_bridge_error(anyhow::anyhow!("blocking task failed: {err}")),
    }
}

#[derive(Debug, Deserialize)]
struct SendTextBody {
    text: String,
}

async fn api_send_pane_text(
    State(state): State<Arc<ServerState>>,
    Path(id): Path<String>,
    Json(body): Json<SendTextBody>,
) -> Response {
    if let Err(err) = validate_safe_id(&id) {
        return json_error(StatusCode::BAD_REQUEST, err.to_string());
    }
    let bridge = state.bridge.clone();
    let text = body.text;
    match tokio::task::spawn_blocking(move || bridge.send_pane_text(&id, &text)).await {
        Ok(Ok(())) => Json(json!({ "ok": true })).into_response(),
        Ok(Err(err)) => map_bridge_error(err),
        Err(err) => map_bridge_error(anyhow::anyhow!("blocking task failed: {err}")),
    }
}

async fn api_approve_pane(
    State(state): State<Arc<ServerState>>,
    Path(id): Path<String>,
) -> Response {
    if let Err(err) = validate_safe_id(&id) {
        return json_error(StatusCode::BAD_REQUEST, err.to_string());
    }
    let bridge = state.bridge.clone();
    let id_clone = id.clone();
    match tokio::task::spawn_blocking(move || bridge.approve_pane(&id_clone, true)).await {
        Ok(Ok(())) => {
            let _ = state.events_tx.send(json!({
                "type": "approval",
                "pane_id": id,
                "allowed": true
            }));
            Json(json!({ "ok": true, "allowed": true })).into_response()
        }
        Ok(Err(err)) => map_bridge_error(err),
        Err(err) => map_bridge_error(anyhow::anyhow!("blocking task failed: {err}")),
    }
}

#[derive(Debug, Default, Deserialize)]
struct DenyBody {
    #[serde(default)]
    reason: Option<String>,
}

async fn api_deny_pane(
    State(state): State<Arc<ServerState>>,
    Path(id): Path<String>,
    body: Bytes,
) -> Response {
    if let Err(err) = validate_safe_id(&id) {
        return json_error(StatusCode::BAD_REQUEST, err.to_string());
    }
    let reason = if body.iter().all(|b| b.is_ascii_whitespace()) {
        None
    } else {
        match serde_json::from_slice::<DenyBody>(&body) {
            Ok(parsed) => parsed
                .reason
                .map(|r| r.trim().to_string())
                .filter(|r| !r.is_empty()),
            Err(err) => {
                return json_error(StatusCode::BAD_REQUEST, format!("invalid JSON body: {err}"));
            }
        }
    };
    let bridge = state.bridge.clone();
    let id_clone = id.clone();
    let reason_clone = reason.clone();
    match tokio::task::spawn_blocking(move || {
        bridge.deny_pane_with_reason(&id_clone, reason_clone.as_deref())
    })
    .await
    {
        Ok(Ok(())) => {
            let _ = state.events_tx.send(json!({
                "type": "approval",
                "pane_id": id,
                "allowed": false,
                "reason": reason,
            }));
            Json(json!({ "ok": true, "allowed": false, "reason": reason })).into_response()
        }
        Ok(Err(err)) => map_bridge_error(err),
        Err(err) => map_bridge_error(anyhow::anyhow!("blocking task failed: {err}")),
    }
}

#[derive(Debug, Deserialize)]
struct SpawnBody {
    profile: String,
    #[serde(default)]
    workdir: Option<String>,
    #[serde(default)]
    prompt: Option<String>,
    #[serde(default)]
    access_mode: Option<String>,
    #[serde(default)]
    model: Option<String>,
}

async fn api_spawn_profile(
    State(state): State<Arc<ServerState>>,
    Json(body): Json<SpawnBody>,
) -> Response {
    if let Err(err) = validate_safe_id(&body.profile) {
        return json_error(StatusCode::BAD_REQUEST, format!("invalid profile: {err}"));
    }
    let access_mode = match body
        .access_mode
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        Some(raw) => match AccessMode::from_str(raw) {
            Ok(m) => Some(m),
            Err(err) => {
                return json_error(
                    StatusCode::BAD_REQUEST,
                    format!("invalid access_mode: {err}"),
                );
            }
        },
        None => None,
    };
    let model = body
        .model
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let bridge = state.bridge.clone();
    let events_tx = state.events_tx.clone();
    let result = tokio::task::spawn_blocking(move || {
        let res = bridge.spawn_profile_with_options(
            &body.profile,
            body.workdir.as_deref(),
            access_mode,
            model.as_deref(),
        )?;
        if let (Some(prompt), Some(pane_id)) = (
            body.prompt.as_deref().filter(|p| !p.trim().is_empty()),
            res.get("pane_id").and_then(|v| v.as_str()),
        ) {
            let _ = bridge.send_pane_text(pane_id, &format!("{prompt}\n"));
        }
        if let Ok(panes) = bridge.list_panes() {
            let _ = events_tx.send(json!({ "type": "panes", "panes": panes }));
        }
        Ok::<_, anyhow::Error>(res)
    })
    .await;
    match result {
        Ok(Ok(res)) => Json(res).into_response(),
        Ok(Err(err)) => map_bridge_error(err),
        Err(err) => map_bridge_error(anyhow::anyhow!("blocking task failed: {err}")),
    }
}

async fn api_get_chat(
    State(state): State<Arc<ServerState>>,
    Path(pane_id): Path<String>,
) -> Response {
    if let Err(err) = validate_safe_id(&pane_id) {
        return json_error(StatusCode::BAD_REQUEST, err.to_string());
    }
    let bridge = state.bridge.clone();
    match tokio::task::spawn_blocking(move || bridge.get_chat(&pane_id)).await {
        Ok(Ok(val)) => Json(val).into_response(),
        Ok(Err(err)) => map_bridge_error(err),
        Err(err) => map_bridge_error(anyhow::anyhow!("blocking task failed: {err}")),
    }
}

async fn api_get_usage(State(state): State<Arc<ServerState>>) -> Response {
    let bridge = state.bridge.clone();
    match tokio::task::spawn_blocking(move || bridge.get_usage()).await {
        Ok(Ok(val)) => Json(val).into_response(),
        Ok(Err(err)) => map_bridge_error(err),
        Err(err) => map_bridge_error(anyhow::anyhow!("blocking task failed: {err}")),
    }
}

async fn api_get_orch(State(state): State<Arc<ServerState>>) -> Response {
    let bridge = state.bridge.clone();
    match tokio::task::spawn_blocking(move || bridge.get_orch()).await {
        Ok(Ok(val)) => Json(val).into_response(),
        Ok(Err(err)) => map_bridge_error(err),
        Err(err) => map_bridge_error(anyhow::anyhow!("blocking task failed: {err}")),
    }
}

async fn api_list_profiles(State(state): State<Arc<ServerState>>) -> Response {
    let bridge = state.bridge.clone();
    match tokio::task::spawn_blocking(move || bridge.list_profiles()).await {
        Ok(Ok(val)) => Json(val).into_response(),
        Ok(Err(err)) => map_bridge_error(err),
        Err(err) => map_bridge_error(anyhow::anyhow!("blocking task failed: {err}")),
    }
}

#[derive(Debug, Deserialize)]
struct OrchReplyBody {
    run_id: String,
    #[serde(default)]
    task_id: Option<String>,
    reply_to: i64,
    body: String,
}

async fn api_orch_reply(
    State(state): State<Arc<ServerState>>,
    Json(body): Json<OrchReplyBody>,
) -> Response {
    if let Err(err) = validate_safe_id(&body.run_id) {
        return json_error(StatusCode::BAD_REQUEST, format!("invalid run_id: {err}"));
    }
    if let Some(ref tid) = body.task_id
        && let Err(err) = validate_safe_id(tid)
    {
        return json_error(StatusCode::BAD_REQUEST, format!("invalid task_id: {err}"));
    }
    if body.reply_to <= 0 {
        return json_error(StatusCode::BAD_REQUEST, "reply_to must be positive");
    }
    let trimmed = body.body.trim().to_string();
    if trimmed.is_empty() || trimmed.len() > 8192 {
        return json_error(StatusCode::BAD_REQUEST, "reply body must be 1..=8192 bytes");
    }
    let bridge = state.bridge.clone();
    let run_id = body.run_id;
    let task_id = body.task_id;
    let reply_to = body.reply_to;
    match tokio::task::spawn_blocking(move || {
        bridge.reply_orch(&run_id, task_id.as_deref(), reply_to, &trimmed)
    })
    .await
    {
        Ok(Ok(val)) => {
            let _ = state.events_tx.send(json!({ "type": "orch" }));
            Json(val).into_response()
        }
        Ok(Err(err)) => map_bridge_error(err),
        Err(err) => map_bridge_error(anyhow::anyhow!("blocking task failed: {err}")),
    }
}

#[derive(Debug, Deserialize)]
struct ResolveGateBody {
    resolution: String,
}

async fn api_resolve_gate(
    State(state): State<Arc<ServerState>>,
    Path(id): Path<String>,
    Json(body): Json<ResolveGateBody>,
) -> Response {
    if let Err(err) = validate_safe_id(&id) {
        return json_error(StatusCode::BAD_REQUEST, format!("invalid gate id: {err}"));
    }
    let resolution = body.resolution.trim().to_string();
    if resolution.is_empty() || resolution.len() > 256 {
        return json_error(StatusCode::BAD_REQUEST, "resolution must be 1..=256 bytes");
    }
    let bridge = state.bridge.clone();
    match tokio::task::spawn_blocking(move || bridge.resolve_gate(&id, &resolution)).await {
        Ok(Ok(val)) => {
            let _ = state.events_tx.send(json!({ "type": "orch" }));
            Json(val).into_response()
        }
        Ok(Err(err)) => map_bridge_error(err),
        Err(err) => map_bridge_error(anyhow::anyhow!("blocking task failed: {err}")),
    }
}

#[derive(Debug, Deserialize)]
struct OrchSpawnBody {
    task_id: String,
    profile: String,
    #[serde(default)]
    repo: Option<String>,
    #[serde(default)]
    worktree: bool,
    #[serde(default)]
    access_mode: Option<String>,
    #[serde(default)]
    model: Option<String>,
    #[serde(default)]
    effort: Option<String>,
}

async fn api_orch_spawn(
    State(state): State<Arc<ServerState>>,
    Json(body): Json<OrchSpawnBody>,
) -> Response {
    if let Err(err) = validate_safe_id(&body.task_id) {
        return json_error(StatusCode::BAD_REQUEST, format!("invalid task_id: {err}"));
    }
    if let Err(err) = validate_safe_id(&body.profile) {
        return json_error(StatusCode::BAD_REQUEST, format!("invalid profile: {err}"));
    }
    let access_mode = match body
        .access_mode
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        Some(raw) => match AccessMode::from_str(raw) {
            Ok(m) => Some(m),
            Err(err) => {
                return json_error(
                    StatusCode::BAD_REQUEST,
                    format!("invalid access_mode: {err}"),
                );
            }
        },
        None => None,
    };
    let model = body
        .model
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let effort = body
        .effort
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let bridge = state.bridge.clone();
    let events_tx = state.events_tx.clone();
    let repo = body.repo.filter(|s| !s.trim().is_empty());
    let result = tokio::task::spawn_blocking(move || {
        let res = bridge.spawn_orch_worker_with_options(
            &body.task_id,
            &body.profile,
            repo.as_deref(),
            body.worktree,
            access_mode,
            model.as_deref(),
            effort.as_deref(),
        )?;
        let _ = events_tx.send(json!({ "type": "orch" }));
        if let Ok(panes) = bridge.list_panes() {
            let _ = events_tx.send(json!({ "type": "panes", "panes": panes }));
        }
        Ok::<_, anyhow::Error>(res)
    })
    .await;
    match result {
        Ok(Ok(val)) => Json(val).into_response(),
        Ok(Err(err)) => map_bridge_error(err),
        Err(err) => map_bridge_error(anyhow::anyhow!("blocking task failed: {err}")),
    }
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct OrchReviewLoopBody {
    run_id: String,
    name: String,
    spec: String,
    #[serde(default)]
    rounds: Option<u32>,
}

async fn api_orch_review_loop(
    State(state): State<Arc<ServerState>>,
    Json(body): Json<OrchReviewLoopBody>,
) -> Response {
    if let Err(err) = validate_orch_identifier(&body.run_id) {
        return json_error(StatusCode::BAD_REQUEST, format!("invalid run_id: {err}"));
    }
    if let Err(err) = validate_orch_identifier(&body.name) {
        return json_error(StatusCode::BAD_REQUEST, format!("invalid name: {err}"));
    }
    if body.name.len() > 55 {
        return json_error(
            StatusCode::BAD_REQUEST,
            format!(
                "invalid name: length {} exceeds maximum 55 characters",
                body.name.len()
            ),
        );
    }
    let spec = body.spec.trim().to_string();
    if spec.is_empty() {
        return json_error(StatusCode::BAD_REQUEST, "spec must not be empty");
    }
    let rounds = body.rounds.unwrap_or(1);
    if !(1..=3).contains(&rounds) {
        return json_error(
            StatusCode::BAD_REQUEST,
            format!("invalid rounds {rounds}: must be between 1 and 3"),
        );
    }
    let bridge = state.bridge.clone();
    let run_id = body.run_id;
    let name = body.name;
    match tokio::task::spawn_blocking(move || {
        bridge.create_review_loop(&run_id, &name, &spec, rounds)
    })
    .await
    {
        Ok(Ok(val)) => {
            let _ = state.events_tx.send(json!({ "type": "orch" }));
            (StatusCode::CREATED, Json(val)).into_response()
        }
        Ok(Err(err)) => map_bridge_error(err),
        Err(err) => map_bridge_error(anyhow::anyhow!("blocking task failed: {err}")),
    }
}

async fn api_orch_diff(
    State(state): State<Arc<ServerState>>,
    Path(dispatch_id): Path<String>,
) -> Response {
    if let Err(err) = validate_safe_id(&dispatch_id) {
        return json_error(
            StatusCode::BAD_REQUEST,
            format!("invalid dispatch_id: {err}"),
        );
    }
    let bridge = state.bridge.clone();
    match tokio::task::spawn_blocking(move || bridge.get_orch_diff(&dispatch_id)).await {
        Ok(Ok(val)) => Json(val).into_response(),
        Ok(Err(err)) => map_bridge_error(err),
        Err(err) => map_bridge_error(anyhow::anyhow!("blocking task failed: {err}")),
    }
}

#[derive(Debug, Deserialize)]
struct OrchCommentBody {
    dispatch_id: String,
    file_path: String,
    #[serde(default)]
    line_num: Option<i64>,
    #[serde(default)]
    severity: Option<String>,
    body: String,
    #[serde(default)]
    send_to_pane: bool,
}

async fn api_orch_comment(
    State(state): State<Arc<ServerState>>,
    Json(body): Json<OrchCommentBody>,
) -> Response {
    if let Err(err) = validate_safe_id(&body.dispatch_id) {
        return json_error(
            StatusCode::BAD_REQUEST,
            format!("invalid dispatch_id: {err}"),
        );
    }
    let file_path = body.file_path.trim().to_string();
    if file_path.is_empty() || file_path.contains('\0') {
        return json_error(StatusCode::BAD_REQUEST, "invalid file_path");
    }
    let comment_body = body.body.trim().to_string();
    if comment_body.is_empty() || comment_body.len() > 8192 {
        return json_error(
            StatusCode::BAD_REQUEST,
            "comment body must be 1..=8192 bytes",
        );
    }
    let severity = body
        .severity
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("note")
        .to_string();
    let bridge = state.bridge.clone();
    let dispatch_id = body.dispatch_id;
    let line_num = body.line_num;
    let send_to_pane = body.send_to_pane;
    match tokio::task::spawn_blocking(move || {
        bridge.comment_orch_dispatch(
            &dispatch_id,
            &file_path,
            line_num,
            &severity,
            &comment_body,
            send_to_pane,
        )
    })
    .await
    {
        Ok(Ok(val)) => {
            let _ = state.events_tx.send(json!({ "type": "orch" }));
            Json(val).into_response()
        }
        Ok(Err(err)) => map_bridge_error(err),
        Err(err) => map_bridge_error(anyhow::anyhow!("blocking task failed: {err}")),
    }
}

async fn api_orch_stop_worker(
    State(state): State<Arc<ServerState>>,
    Path(dispatch_id): Path<String>,
) -> Response {
    if let Err(err) = validate_safe_id(&dispatch_id) {
        return json_error(
            StatusCode::BAD_REQUEST,
            format!("invalid dispatch_id: {err}"),
        );
    }
    let bridge = state.bridge.clone();
    let events_tx = state.events_tx.clone();
    let result = tokio::task::spawn_blocking(move || {
        let res = bridge.stop_orch_worker(&dispatch_id)?;
        let _ = events_tx.send(json!({ "type": "orch" }));
        if let Ok(panes) = bridge.list_panes() {
            let _ = events_tx.send(json!({ "type": "panes", "panes": panes }));
        }
        Ok::<_, anyhow::Error>(res)
    })
    .await;
    match result {
        Ok(Ok(val)) => Json(val).into_response(),
        Ok(Err(err)) => map_bridge_error(err),
        Err(err) => map_bridge_error(anyhow::anyhow!("blocking task failed: {err}")),
    }
}

#[derive(Debug, Deserialize)]
struct OrchFanoutBody {
    run_id: String,
    profile: String,
    #[serde(default)]
    repo: Option<String>,
    #[serde(default)]
    worktree: bool,
    #[serde(default)]
    max_workers: Option<usize>,
    #[serde(default)]
    access_mode: Option<String>,
}

async fn api_orch_fanout(
    State(state): State<Arc<ServerState>>,
    Json(body): Json<OrchFanoutBody>,
) -> Response {
    if let Err(err) = validate_safe_id(&body.run_id) {
        return json_error(StatusCode::BAD_REQUEST, format!("invalid run_id: {err}"));
    }
    if let Err(err) = validate_safe_id(&body.profile) {
        return json_error(StatusCode::BAD_REQUEST, format!("invalid profile: {err}"));
    }
    let access_mode = match body
        .access_mode
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        Some(raw) => match AccessMode::from_str(raw) {
            Ok(m) => Some(m),
            Err(err) => {
                return json_error(
                    StatusCode::BAD_REQUEST,
                    format!("invalid access_mode: {err}"),
                );
            }
        },
        None => None,
    };
    let max_workers = body.max_workers.unwrap_or(4).clamp(1, 8);
    let repo = body.repo.filter(|s| !s.trim().is_empty());
    let bridge = state.bridge.clone();
    let events_tx = state.events_tx.clone();
    let result = tokio::task::spawn_blocking(move || {
        let res = bridge.fanout_orch(
            &body.run_id,
            &body.profile,
            repo.as_deref(),
            body.worktree,
            max_workers,
            access_mode,
        )?;
        let _ = events_tx.send(json!({ "type": "orch" }));
        if let Ok(panes) = bridge.list_panes() {
            let _ = events_tx.send(json!({ "type": "panes", "panes": panes }));
        }
        Ok::<_, anyhow::Error>(res)
    })
    .await;
    match result {
        Ok(Ok(val)) => Json(val).into_response(),
        Ok(Err(err)) => map_bridge_error(err),
        Err(err) => map_bridge_error(anyhow::anyhow!("blocking task failed: {err}")),
    }
}

async fn api_get_bots(State(state): State<Arc<ServerState>>) -> Response {
    let bridge = state.bridge.clone();
    match tokio::task::spawn_blocking(move || bridge.get_bots()).await {
        Ok(Ok(val)) => Json(val).into_response(),
        Ok(Err(err)) => map_bridge_error(err),
        Err(err) => map_bridge_error(anyhow::anyhow!("blocking task failed: {err}")),
    }
}

async fn api_trigger_bot(
    State(state): State<Arc<ServerState>>,
    Path(name): Path<String>,
) -> Response {
    if let Err(err) = validate_safe_id(&name) {
        return json_error(StatusCode::BAD_REQUEST, format!("invalid bot name: {err}"));
    }
    if name.contains('.') || name.contains(':') || name.starts_with('%') {
        return json_error(StatusCode::BAD_REQUEST, "invalid bot name");
    }
    let bridge = state.bridge.clone();
    let events_tx = state.events_tx.clone();
    match tokio::task::spawn_blocking(move || bridge.trigger_bot(&name)).await {
        Ok(Ok(val)) => {
            let _ = events_tx.send(json!({ "type": "bots" }));
            Json(val).into_response()
        }
        Ok(Err(err)) => map_bridge_error(err),
        Err(err) => map_bridge_error(anyhow::anyhow!("blocking task failed: {err}")),
    }
}

async fn api_list_hosts(State(state): State<Arc<ServerState>>) -> Response {
    let bridge = state.bridge.clone();
    match tokio::task::spawn_blocking(move || bridge.list_hosts()).await {
        Ok(Ok(val)) => Json(val).into_response(),
        Ok(Err(err)) => map_bridge_error(err),
        Err(err) => map_bridge_error(anyhow::anyhow!("blocking task failed: {err}")),
    }
}

async fn mcp_http_handler(
    State(state): State<Arc<ServerState>>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let requested = match headers.get("x-t0-access-mode") {
        Some(hdr) => {
            let Ok(raw) = hdr.to_str() else {
                return json_error(
                    StatusCode::BAD_REQUEST,
                    "invalid X-T0-Access-Mode header encoding",
                );
            };
            match AccessMode::from_str(raw) {
                Ok(mode) => mode,
                Err(err) => {
                    return json_error(
                        StatusCode::BAD_REQUEST,
                        format!("invalid X-T0-Access-Mode: {err}"),
                    );
                }
            }
        }
        None => AccessMode::Supervised,
    };
    let req: Value = match serde_json::from_slice(&body) {
        Ok(v) => v,
        Err(err) => {
            return (
                StatusCode::OK,
                Json(json!({
                    "jsonrpc": "2.0",
                    "id": Value::Null,
                    "error": {
                        "code": -32700,
                        "message": format!("Parse error: {err}"),
                    }
                })),
            )
                .into_response();
        }
    };
    let effective_scope = requested.cap(state.mcp_ceiling);
    let bridge = state.bridge.clone();
    match tokio::task::spawn_blocking(move || handle_mcp_jsonrpc(&*bridge, effective_scope, req))
        .await
    {
        Ok(Some(resp)) => Json(resp).into_response(),
        Ok(None) => StatusCode::NO_CONTENT.into_response(),
        Err(err) => map_bridge_error(anyhow::anyhow!("blocking task failed: {err}")),
    }
}

// --- Loopback-only internal hook ingestion ---

async fn internal_hook_handler(
    State(state): State<Arc<ServerState>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    Json(payload): Json<Value>,
) -> Response {
    if !peer.ip().is_loopback() {
        return json_error(
            StatusCode::FORBIDDEN,
            "internal hook endpoint only accepts loopback peers",
        );
    }
    let bridge = state.bridge.clone();
    let payload_clone = payload.clone();
    match tokio::task::spawn_blocking(move || bridge.ingest_hook(payload_clone)).await {
        Ok(Ok(())) => {
            let _ = state.events_tx.send(json!({
                "type": "hook",
                "event": payload
            }));
            Json(json!({ "ok": true })).into_response()
        }
        Ok(Err(err)) => map_bridge_error(err),
        Err(err) => map_bridge_error(anyhow::anyhow!("blocking task failed: {err}")),
    }
}

// --- Authenticated + Origin-checked WebSocket live state ---

fn extract_ws_token(headers: &HeaderMap) -> Option<String> {
    if let Some(bearer) = extract_bearer_token(headers) {
        return Some(bearer.to_string());
    }
    if let Some(proto_hdr) = headers.get(header::SEC_WEBSOCKET_PROTOCOL)
        && let Ok(proto_str) = proto_hdr.to_str()
    {
        for part in proto_str.split(',').map(str::trim) {
            if let Some(tok) = part.strip_prefix("t0-auth.")
                && !tok.is_empty()
            {
                return Some(tok.to_string());
            }
        }
    }
    None
}

async fn ws_state_handler(
    State(state): State<Arc<ServerState>>,
    headers: HeaderMap,
    ws: WebSocketUpgrade,
) -> Response {
    if !validate_ws_origin(&headers) {
        return json_error(StatusCode::FORBIDDEN, "cross-origin WebSocket rejected");
    }

    let Some(provided) = extract_ws_token(&headers) else {
        return json_error(StatusCode::UNAUTHORIZED, "missing WebSocket auth token");
    };
    if !constant_time_token_eq(&state.auth_token, &provided) {
        return json_error(StatusCode::UNAUTHORIZED, "invalid WebSocket auth token");
    }

    ws.protocols(["t0.v1"])
        .on_upgrade(move |socket| handle_ws_socket(socket, state))
}

async fn handle_ws_socket(mut socket: WebSocket, state: Arc<ServerState>) {
    let bridge = state.bridge.clone();
    if let Ok(Ok(panes)) = tokio::task::spawn_blocking(move || bridge.list_panes()).await {
        let snap = json!({ "type": "snapshot", "panes": panes });
        if socket
            .send(Message::Text(snap.to_string().into()))
            .await
            .is_err()
        {
            return;
        }
    }

    let mut rx = state.events_tx.subscribe();
    let mut ticker = tokio::time::interval(std::time::Duration::from_secs(5));

    loop {
        tokio::select! {
            evt = rx.recv() => {
                match evt {
                    Ok(val) => {
                        if socket.send(Message::Text(val.to_string().into())).await.is_err() {
                            break;
                        }
                    }
                    Err(broadcast::error::RecvError::Lagged(_)) => {
                        let bridge = state.bridge.clone();
                        if let Ok(Ok(panes)) = tokio::task::spawn_blocking(move || bridge.list_panes()).await {
                            let snap = json!({ "type": "snapshot", "panes": panes });
                            if socket.send(Message::Text(snap.to_string().into())).await.is_err() {
                                break;
                            }
                        }
                    }
                    Err(broadcast::error::RecvError::Closed) => break,
                }
            }
            _ = ticker.tick() => {
                let bridge = state.bridge.clone();
                if let Ok(Ok(panes)) = tokio::task::spawn_blocking(move || bridge.list_panes()).await {
                    let msg = json!({ "type": "panes", "panes": panes });
                    if socket.send(Message::Text(msg.to_string().into())).await.is_err() {
                        break;
                    }
                }
            }
            incoming = socket.recv() => {
                match incoming {
                    Some(Ok(Message::Close(_))) | None => break,
                    Some(Ok(Message::Ping(payload))) => {
                        if socket.send(Message::Pong(payload)).await.is_err() {
                            break;
                        }
                    }
                    Some(Ok(_)) => {}
                    Some(Err(_)) => break,
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::Body;
    use axum::http::Method;
    use http_body_util::BodyExt;
    use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
    use std::sync::Mutex;
    use tower::ServiceExt;

    struct MockBridge {
        hooks: Mutex<Vec<Value>>,
        denied_reasons: Mutex<Vec<(String, Option<String>)>>,
    }

    impl MockBridge {
        fn new() -> Self {
            Self {
                hooks: Mutex::new(Vec::new()),
                denied_reasons: Mutex::new(Vec::new()),
            }
        }
    }

    impl DaemonBridge for MockBridge {
        fn list_panes(&self) -> Result<Vec<Value>> {
            Ok(vec![json!({
                "pane_id": "1",
                "title": "claude",
                "status": "WORK",
                "cwd": "/repo",
                "project": "repo"
            })])
        }

        fn list_profiles(&self) -> Result<Value> {
            Ok(json!({
                "profiles": [
                    { "key": "1", "group": "CLAUDE", "name": "claude-work", "provider": "claude" },
                    { "key": "2", "group": "CODEX", "name": "codex-plus", "provider": "codex" }
                ],
                "default_workdir": "/repo"
            }))
        }

        fn get_pane_text(
            &self,
            _pane_id: &str,
            _lines: Option<i32>,
            _escapes: bool,
        ) -> Result<String> {
            Ok("output".into())
        }

        fn send_pane_text(&self, _pane_id: &str, _text: &str) -> Result<()> {
            Ok(())
        }

        fn approve_pane(&self, _pane_id: &str, _allow: bool) -> Result<()> {
            Ok(())
        }

        fn spawn_profile(&self, profile: &str, workdir: Option<&str>) -> Result<Value> {
            Ok(json!({ "profile": profile, "workdir": workdir, "pane_id": "2" }))
        }

        fn get_chat(&self, pane_id: &str) -> Result<Value> {
            Ok(json!({ "pane_id": pane_id, "messages": [] }))
        }

        fn get_usage(&self) -> Result<Value> {
            Ok(json!({ "profiles": [], "daily": [] }))
        }

        fn get_orch(&self) -> Result<Value> {
            Ok(json!({
                "runs": [],
                "tasks": [],
                "dispatches": [],
                "messages": [],
                "gates": []
            }))
        }

        fn reply_orch(
            &self,
            run_id: &str,
            task_id: Option<&str>,
            reply_to: i64,
            body: &str,
        ) -> Result<Value> {
            Ok(json!({
                "ok": true,
                "message_id": 99,
                "run_id": run_id,
                "task_id": task_id,
                "reply_to": reply_to,
                "body": body,
            }))
        }

        fn resolve_gate(&self, gate_id: &str, resolution: &str) -> Result<Value> {
            if resolution == "conflict" {
                anyhow::bail!(
                    "decision gate '{gate_id}' already resolved with 'approve', conflicting resolution 'conflict' rejected"
                );
            }
            Ok(json!({
                "ok": true,
                "gate": { "id": gate_id, "resolution": resolution }
            }))
        }

        fn spawn_orch_worker(
            &self,
            task_id: &str,
            profile: &str,
            repo: Option<&str>,
            worktree: bool,
        ) -> Result<Value> {
            if profile == "paused-profile" {
                anyhow::bail!("guardrail pause: daily token budget exhausted (1000/1000)");
            }
            Ok(json!({
                "dispatch_id": format!("d-{task_id}"),
                "task_id": task_id,
                "profile": profile,
                "repo": repo,
                "worktree": worktree,
                "pane_id": "3"
            }))
        }

        fn create_review_loop(
            &self,
            run_id: &str,
            name: &str,
            spec: &str,
            rounds: u32,
        ) -> Result<Value> {
            if name == "dup" {
                return Err(anyhow::anyhow!("UNIQUE constraint failed: tasks.id")
                    .context("creating task 'dup-build' in run 'run-1'"));
            }
            Ok(json!({
                "run_id": run_id,
                "name": name,
                "spec": spec,
                "rounds": rounds,
                "created": 1 + (rounds as usize) * 2,
                "tasks": []
            }))
        }

        fn get_bots(&self) -> Result<Value> {
            Ok(json!({ "bots": [], "asks": [] }))
        }

        fn trigger_bot(&self, name: &str) -> Result<Value> {
            Ok(json!({ "triggered": name }))
        }

        fn ingest_hook(&self, payload: Value) -> Result<()> {
            self.hooks
                .lock()
                .map_err(|_| anyhow::anyhow!("poisoned lock"))?
                .push(payload);
            Ok(())
        }

        fn deny_pane_with_reason(&self, pane_id: &str, reason: Option<&str>) -> Result<()> {
            self.denied_reasons
                .lock()
                .map_err(|_| anyhow::anyhow!("poisoned lock"))?
                .push((pane_id.to_string(), reason.map(str::to_string)));
            Ok(())
        }

        fn get_orch_diff(&self, dispatch_id: &str) -> Result<Value> {
            Ok(json!({
                "dispatch_id": dispatch_id,
                "status_short": " M src/main.rs",
                "diff": "diff --git a/src/main.rs b/src/main.rs",
                "truncated": false,
                "comments": []
            }))
        }

        fn fanout_orch(
            &self,
            run_id: &str,
            profile: &str,
            repo: Option<&str>,
            worktree: bool,
            max_workers: usize,
            access_mode: Option<AccessMode>,
        ) -> Result<Value> {
            Ok(json!({
                "run_id": run_id,
                "profile": profile,
                "repo": repo,
                "worktree": worktree,
                "max_workers": max_workers,
                "access_mode": access_mode.map(|m| m.as_str()),
                "spawned": [
                    { "dispatch_id": "d-1", "task_id": "t-1", "pane_id": "5" }
                ]
            }))
        }
    }

    fn test_state() -> (Arc<ServerState>, Arc<MockBridge>) {
        let bridge = Arc::new(MockBridge::new());
        let token = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef".to_string();
        let state = Arc::new(ServerState::new(bridge.clone(), token));
        (state, bridge)
    }

    #[test]
    fn test_validate_safe_id_blocks_flags_spaces_and_match_operators() {
        assert!(validate_safe_id("18").is_ok());
        assert!(validate_safe_id("%42").is_ok());
        assert!(validate_safe_id("ci-watcher_2").is_ok());
        for bad in [
            "-help",
            "1 or all",
            "1;wt",
            "../escape",
            "a/b",
            "",
            "%notdigits",
        ] {
            assert!(validate_safe_id(bad).is_err(), "expected rejection: {bad}");
        }
    }

    #[test]
    fn test_bind_guard_rejects_wildcard_and_public_ips_allows_loopback_and_tailscale() {
        // Allowed: IPv4/IPv6 loopback
        assert!(validate_bind_ip(IpAddr::V4(Ipv4Addr::LOCALHOST)).is_ok());
        assert!(validate_bind_ip(IpAddr::V6(Ipv6Addr::LOCALHOST)).is_ok());

        // Allowed: Tailscale IPv4 CGNAT 100.64.0.0/10
        assert!(validate_bind_ip(IpAddr::V4(Ipv4Addr::new(100, 64, 0, 1))).is_ok());
        assert!(validate_bind_ip(IpAddr::V4(Ipv4Addr::new(100, 100, 42, 7))).is_ok());
        assert!(validate_bind_ip(IpAddr::V4(Ipv4Addr::new(100, 127, 255, 254))).is_ok());

        // Allowed: Tailscale IPv6 ULA fd7a:115c:a1e0::/48
        assert!(validate_bind_ip("fd7a:115c:a1e0::1234:5678".parse::<IpAddr>().unwrap()).is_ok());

        // Rejected: Wildcards 0.0.0.0 and ::
        assert!(validate_bind_ip(IpAddr::V4(Ipv4Addr::UNSPECIFIED)).is_err());
        assert!(validate_bind_ip(IpAddr::V6(Ipv6Addr::UNSPECIFIED)).is_err());

        // Rejected: Public IPs, LAN RFC1918, and outside 100.64.0.0/10 boundaries
        assert!(validate_bind_ip(IpAddr::V4(Ipv4Addr::new(8, 8, 8, 8))).is_err());
        assert!(validate_bind_ip(IpAddr::V4(Ipv4Addr::new(192, 168, 1, 10))).is_err());
        assert!(validate_bind_ip(IpAddr::V4(Ipv4Addr::new(100, 63, 255, 255))).is_err());
        assert!(validate_bind_ip(IpAddr::V4(Ipv4Addr::new(100, 128, 0, 1))).is_err());
        assert!(validate_bind_ip("2001:db8::1".parse::<IpAddr>().unwrap()).is_err());
        assert!(validate_bind_ip("fd7a:115c:a1e1::1".parse::<IpAddr>().unwrap()).is_err());
    }

    #[tokio::test]
    async fn test_api_rejects_missing_and_invalid_bearer_token_and_accepts_valid() {
        let (state, _) = test_state();
        let app = build_router(state.clone());

        // Missing token -> 401
        let req_missing = Request::builder()
            .method(Method::GET)
            .uri("/api/panes")
            .body(Body::empty())
            .unwrap();
        let res = app.clone().oneshot(req_missing).await.unwrap();
        assert_eq!(res.status(), StatusCode::UNAUTHORIZED);
        assert_eq!(
            res.headers().get(header::CACHE_CONTROL).unwrap(),
            "no-store"
        );

        // Wrong token -> 401
        let req_invalid = Request::builder()
            .method(Method::GET)
            .uri("/api/panes")
            .header(header::AUTHORIZATION, "Bearer wrong-token")
            .body(Body::empty())
            .unwrap();
        let res = app.clone().oneshot(req_invalid).await.unwrap();
        assert_eq!(res.status(), StatusCode::UNAUTHORIZED);

        // Valid token -> 200 with panes JSON and strict no-store header
        let req_valid = Request::builder()
            .method(Method::GET)
            .uri("/api/panes")
            .header(
                header::AUTHORIZATION,
                format!("Bearer {}", state.auth_token),
            )
            .body(Body::empty())
            .unwrap();
        let res = app.oneshot(req_valid).await.unwrap();
        assert_eq!(res.status(), StatusCode::OK);
        assert_eq!(
            res.headers().get(header::CACHE_CONTROL).unwrap(),
            "no-store"
        );
        let bytes = res.into_body().collect().await.unwrap().to_bytes();
        let body: Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(body["panes"][0]["pane_id"], "1");
    }

    #[tokio::test]
    async fn test_internal_hook_rejects_non_loopback_peer() {
        let (state, bridge) = test_state();
        let app = build_router(state);

        // Remote Tailscale peer MUST be rejected with 403 Forbidden
        let mut req_remote = Request::builder()
            .method(Method::POST)
            .uri("/internal/hook")
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(r#"{"event":"PreToolUse","pane_id":"1"}"#))
            .unwrap();
        req_remote
            .extensions_mut()
            .insert(ConnectInfo(SocketAddr::new(
                IpAddr::V4(Ipv4Addr::new(100, 64, 0, 42)),
                51234,
            )));
        let res = app.clone().oneshot(req_remote).await.unwrap();
        assert_eq!(res.status(), StatusCode::FORBIDDEN);
        assert!(bridge.hooks.lock().unwrap().is_empty());

        // Loopback peer MUST be accepted with 200 OK
        let mut req_local = Request::builder()
            .method(Method::POST)
            .uri("/internal/hook")
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(r#"{"event":"PreToolUse","pane_id":"1"}"#))
            .unwrap();
        req_local
            .extensions_mut()
            .insert(ConnectInfo(SocketAddr::new(
                IpAddr::V4(Ipv4Addr::LOCALHOST),
                51235,
            )));
        let res = app.oneshot(req_local).await.unwrap();
        assert_eq!(res.status(), StatusCode::OK);
        assert_eq!(bridge.hooks.lock().unwrap().len(), 1);
    }

    #[tokio::test]
    async fn test_static_pwa_headers_and_no_path_traversal() {
        let (state, _) = test_state();
        let app = build_router(state);

        // Index returns embedded PWA with strict security headers
        let req_index = Request::builder()
            .method(Method::GET)
            .uri("/")
            .body(Body::empty())
            .unwrap();
        let res = app.clone().oneshot(req_index).await.unwrap();
        assert_eq!(res.status(), StatusCode::OK);
        assert_eq!(
            res.headers().get(header::X_CONTENT_TYPE_OPTIONS).unwrap(),
            "nosniff"
        );
        assert_eq!(res.headers().get(header::X_FRAME_OPTIONS).unwrap(), "DENY");
        assert_eq!(
            res.headers().get(header::REFERRER_POLICY).unwrap(),
            "no-referrer"
        );
        let csp = res
            .headers()
            .get(header::CONTENT_SECURITY_POLICY)
            .unwrap()
            .to_str()
            .unwrap();
        assert!(csp.contains("default-src 'self'"));
        assert!(csp.contains("frame-ancestors 'none'"));

        // Direct and encoded path traversal attempts MUST return 404
        for bad_uri in [
            "/../Cargo.toml",
            "/%2e%2e/Cargo.toml",
            "/..%5cCargo.toml",
            "/web/../../Cargo.toml",
        ] {
            let req = Request::builder()
                .method(Method::GET)
                .uri(bad_uri)
                .body(Body::empty())
                .unwrap();
            let res = app.clone().oneshot(req).await.unwrap();
            assert_eq!(
                res.status(),
                StatusCode::NOT_FOUND,
                "expected 404 for traversal URI {bad_uri}"
            );
        }
    }

    #[tokio::test]
    async fn test_api_profiles_and_orch_mutations_validate_and_broadcast() {
        let (state, _) = test_state();
        let mut rx = state.events_tx.subscribe();
        let app = build_router(state.clone());
        let auth = format!("Bearer {}", state.auth_token);

        // 1. GET /api/profiles
        let req_profiles = Request::builder()
            .method(Method::GET)
            .uri("/api/profiles")
            .header(header::AUTHORIZATION, &auth)
            .body(Body::empty())
            .unwrap();
        let res = app.clone().oneshot(req_profiles).await.unwrap();
        assert_eq!(res.status(), StatusCode::OK);
        let bytes = res.into_body().collect().await.unwrap().to_bytes();
        let body: Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(body["profiles"][0]["name"], "claude-work");
        assert_eq!(body["default_workdir"], "/repo");

        // 2. POST /api/orch/reply (invalid run_id rejected with 400)
        let req_bad_reply = Request::builder()
            .method(Method::POST)
            .uri("/api/orch/reply")
            .header(header::AUTHORIZATION, &auth)
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(
                r#"{"run_id":"../bad","reply_to":1,"body":"use sqlite"}"#,
            ))
            .unwrap();
        let res = app.clone().oneshot(req_bad_reply).await.unwrap();
        assert_eq!(res.status(), StatusCode::BAD_REQUEST);

        // 3. POST /api/orch/reply (valid request succeeds and broadcasts orch event)
        let req_good_reply = Request::builder()
            .method(Method::POST)
            .uri("/api/orch/reply")
            .header(header::AUTHORIZATION, &auth)
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(
                r#"{"run_id":"run-a2a","task_id":"t-impl","reply_to":7,"body":"proceed"}"#,
            ))
            .unwrap();
        let res = app.clone().oneshot(req_good_reply).await.unwrap();
        assert_eq!(res.status(), StatusCode::OK);
        let bytes = res.into_body().collect().await.unwrap().to_bytes();
        let reply_json: Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(reply_json["ok"], true);
        assert_eq!(reply_json["message_id"], 99);
        assert_eq!(rx.try_recv().unwrap()["type"], "orch");

        // 4. POST /api/orch/gates/{id}/resolve (empty resolution rejected with 400)
        let req_empty_gate = Request::builder()
            .method(Method::POST)
            .uri("/api/orch/gates/g-1/resolve")
            .header(header::AUTHORIZATION, &auth)
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(r#"{"resolution":"   "}"#))
            .unwrap();
        let res = app.clone().oneshot(req_empty_gate).await.unwrap();
        assert_eq!(res.status(), StatusCode::BAD_REQUEST);

        // 5. POST /api/orch/gates/{id}/resolve (conflicting resolution returns 409)
        let req_conflict_gate = Request::builder()
            .method(Method::POST)
            .uri("/api/orch/gates/g-1/resolve")
            .header(header::AUTHORIZATION, &auth)
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(r#"{"resolution":"conflict"}"#))
            .unwrap();
        let res = app.clone().oneshot(req_conflict_gate).await.unwrap();
        assert_eq!(res.status(), StatusCode::CONFLICT);

        // 6. POST /api/orch/gates/{id}/resolve (valid resolution succeeds and broadcasts)
        let req_good_gate = Request::builder()
            .method(Method::POST)
            .uri("/api/orch/gates/g-1/resolve")
            .header(header::AUTHORIZATION, &auth)
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(r#"{"resolution":"approve"}"#))
            .unwrap();
        let res = app.clone().oneshot(req_good_gate).await.unwrap();
        assert_eq!(res.status(), StatusCode::OK);
        let bytes = res.into_body().collect().await.unwrap().to_bytes();
        let gate_json: Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(gate_json["ok"], true);
        assert_eq!(gate_json["gate"]["resolution"], "approve");
        assert_eq!(rx.try_recv().unwrap()["type"], "orch");

        // 7. POST /api/orch/spawn (broadcasts orch + panes)
        let req_spawn = Request::builder()
            .method(Method::POST)
            .uri("/api/orch/spawn")
            .header(header::AUTHORIZATION, &auth)
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(
                r#"{"task_id":"t-impl","profile":"claude-work","worktree":false}"#,
            ))
            .unwrap();
        let res = app.oneshot(req_spawn).await.unwrap();
        assert_eq!(res.status(), StatusCode::OK);
        assert_eq!(rx.try_recv().unwrap()["type"], "orch");
        assert_eq!(rx.try_recv().unwrap()["type"], "panes");
    }

    #[tokio::test]
    async fn test_mcp_endpoint_auth_capability_guard_and_tool_dispatch() {
        let (state, _) = test_state();
        let app = build_router(state.clone());
        let auth = format!("Bearer {}", state.auth_token);

        // Unauthenticated POST /mcp -> 401
        let unauth_req = Request::builder()
            .method(Method::POST)
            .uri("/mcp")
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(
                r#"{"jsonrpc":"2.0","id":1,"method":"initialize"}"#,
            ))
            .unwrap();
        let res = app.clone().oneshot(unauth_req).await.unwrap();
        assert_eq!(res.status(), StatusCode::UNAUTHORIZED);

        // initialize
        let init_req = Request::builder()
            .method(Method::POST)
            .uri("/mcp")
            .header(header::AUTHORIZATION, &auth)
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(
                r#"{"jsonrpc":"2.0","id":1,"method":"initialize"}"#,
            ))
            .unwrap();
        let res = app.clone().oneshot(init_req).await.unwrap();
        assert_eq!(res.status(), StatusCode::OK);
        assert_eq!(
            res.headers().get(header::CACHE_CONTROL).unwrap(),
            "no-store"
        );
        let init_json: Value =
            serde_json::from_slice(&res.into_body().collect().await.unwrap().to_bytes()).unwrap();
        assert_eq!(init_json["result"]["protocolVersion"], "2024-11-05");
        assert_eq!(init_json["result"]["serverInfo"]["name"], "t0-mcp");

        // tools/list returns all 11 tools
        let list_req = Request::builder()
            .method(Method::POST)
            .uri("/mcp")
            .header(header::AUTHORIZATION, &auth)
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(
                r#"{"jsonrpc":"2.0","id":2,"method":"tools/list"}"#,
            ))
            .unwrap();
        let res = app.clone().oneshot(list_req).await.unwrap();
        let list_json: Value =
            serde_json::from_slice(&res.into_body().collect().await.unwrap().to_bytes()).unwrap();
        assert_eq!(list_json["result"]["tools"].as_array().unwrap().len(), 11);

        // read_only session MUST block mutating tool t0_orch_spawn with -32001 capability_denied
        let ro_spawn_req = Request::builder()
            .method(Method::POST)
            .uri("/mcp")
            .header(header::AUTHORIZATION, &auth)
            .header("X-T0-Access-Mode", "read_only")
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(
                r#"{"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"t0_orch_spawn","arguments":{"task_id":"t-1","profile":"claude-work"}}}"#,
            ))
            .unwrap();
        let res = app.clone().oneshot(ro_spawn_req).await.unwrap();
        assert_eq!(res.status(), StatusCode::OK);
        let ro_spawn_json: Value =
            serde_json::from_slice(&res.into_body().collect().await.unwrap().to_bytes()).unwrap();
        assert_eq!(ro_spawn_json["error"]["code"], -32001);
        assert!(
            ro_spawn_json["error"]["message"]
                .as_str()
                .unwrap()
                .contains("capability_denied")
        );

        // read_only session allows read-safe t0_list_panes
        let ro_panes_req = Request::builder()
            .method(Method::POST)
            .uri("/mcp")
            .header(header::AUTHORIZATION, &auth)
            .header("X-T0-Access-Mode", "read_only")
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(
                r#"{"jsonrpc":"2.0","id":4,"method":"tools/call","params":{"name":"t0_list_panes","arguments":{}}}"#,
            ))
            .unwrap();
        let res = app.clone().oneshot(ro_panes_req).await.unwrap();
        assert_eq!(res.status(), StatusCode::OK);
        let ro_panes_json: Value =
            serde_json::from_slice(&res.into_body().collect().await.unwrap().to_bytes()).unwrap();
        assert!(ro_panes_json.get("error").is_none());
        let text = ro_panes_json["result"]["content"][0]["text"]
            .as_str()
            .unwrap();
        assert!(text.contains("\"pane_id\":\"1\""));

        // Server ceiling ReadOnly cannot be escalated by X-T0-Access-Mode: full_access
        let ro_state = Arc::new(
            ServerState::new(state.bridge.clone(), state.auth_token.clone())
                .with_mcp_ceiling(AccessMode::ReadOnly),
        );
        let ro_app = build_router(ro_state);
        let escalate_req = Request::builder()
            .method(Method::POST)
            .uri("/mcp")
            .header(header::AUTHORIZATION, &auth)
            .header("X-T0-Access-Mode", "full_access")
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(
                r#"{"jsonrpc":"2.0","id":5,"method":"tools/call","params":{"name":"t0_bot_run","arguments":{"name":"triage"}}}"#,
            ))
            .unwrap();
        let res = ro_app.oneshot(escalate_req).await.unwrap();
        let esc_json: Value =
            serde_json::from_slice(&res.into_body().collect().await.unwrap().to_bytes()).unwrap();
        assert_eq!(esc_json["error"]["code"], -32001);

        // Malformed JSON body -> JSON-RPC -32700 Parse error
        let bad_json_req = Request::builder()
            .method(Method::POST)
            .uri("/mcp")
            .header(header::AUTHORIZATION, &auth)
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from("{not-valid-json"))
            .unwrap();
        let res = app.clone().oneshot(bad_json_req).await.unwrap();
        assert_eq!(res.status(), StatusCode::OK);
        let bad_json: Value =
            serde_json::from_slice(&res.into_body().collect().await.unwrap().to_bytes()).unwrap();
        assert_eq!(bad_json["error"]["code"], -32700);

        // Missing "jsonrpc": "2.0" (even without id) and invalid id types -> -32600 Invalid Request
        for invalid_rpc in [
            r#"{"method":"tools/list"}"#,
            r#"{"jsonrpc":"1.0","id":1,"method":"tools/list"}"#,
            r#"{"jsonrpc":"2.0","id":true,"method":"tools/list"}"#,
            r#"{"jsonrpc":"2.0","id":[1],"method":"tools/list"}"#,
        ] {
            let req = Request::builder()
                .method(Method::POST)
                .uri("/mcp")
                .header(header::AUTHORIZATION, &auth)
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(invalid_rpc))
                .unwrap();
            let res = app.clone().oneshot(req).await.unwrap();
            assert_eq!(res.status(), StatusCode::OK);
            let rpc_err: Value =
                serde_json::from_slice(&res.into_body().collect().await.unwrap().to_bytes())
                    .unwrap();
            assert_eq!(
                rpc_err["error"]["code"], -32600,
                "expected -32600 for {invalid_rpc}"
            );
        }
    }

    #[tokio::test]
    async fn test_v3_bot_run_diff_fanout_and_deny_with_and_without_body() {
        let (state, bridge) = test_state();
        let mut rx = state.events_tx.subscribe();
        let app = build_router(state.clone());
        let auth = format!("Bearer {}", state.auth_token);

        // 1. Live POST /api/bots/{name}/run triggers bridge and broadcasts "bots"
        let bot_req = Request::builder()
            .method(Method::POST)
            .uri("/api/bots/ci-watcher/run")
            .header(header::AUTHORIZATION, &auth)
            .body(Body::empty())
            .unwrap();
        let res = app.clone().oneshot(bot_req).await.unwrap();
        assert_eq!(res.status(), StatusCode::OK);
        let bot_json: Value =
            serde_json::from_slice(&res.into_body().collect().await.unwrap().to_bytes()).unwrap();
        assert_eq!(bot_json["triggered"], "ci-watcher");
        assert_eq!(rx.try_recv().unwrap()["type"], "bots");

        // 2. GET /api/orch/diff/{dispatch_id}
        let diff_req = Request::builder()
            .method(Method::GET)
            .uri("/api/orch/diff/d-123")
            .header(header::AUTHORIZATION, &auth)
            .body(Body::empty())
            .unwrap();
        let res = app.clone().oneshot(diff_req).await.unwrap();
        assert_eq!(res.status(), StatusCode::OK);
        let diff_json: Value =
            serde_json::from_slice(&res.into_body().collect().await.unwrap().to_bytes()).unwrap();
        assert_eq!(diff_json["dispatch_id"], "d-123");
        assert_eq!(diff_json["status_short"], " M src/main.rs");

        // 3. POST /api/orch/fanout validates access_mode and broadcasts orch + panes
        let bad_fanout = Request::builder()
            .method(Method::POST)
            .uri("/api/orch/fanout")
            .header(header::AUTHORIZATION, &auth)
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(
                r#"{"run_id":"run-1","profile":"claude-work","access_mode":"invalid_mode"}"#,
            ))
            .unwrap();
        let res = app.clone().oneshot(bad_fanout).await.unwrap();
        assert_eq!(res.status(), StatusCode::BAD_REQUEST);

        let good_fanout = Request::builder()
            .method(Method::POST)
            .uri("/api/orch/fanout")
            .header(header::AUTHORIZATION, &auth)
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(
                r#"{"run_id":"run-1","profile":"claude-work","worktree":true,"max_workers":2,"access_mode":"read_only"}"#,
            ))
            .unwrap();
        let res = app.clone().oneshot(good_fanout).await.unwrap();
        assert_eq!(res.status(), StatusCode::OK);
        let fanout_json: Value =
            serde_json::from_slice(&res.into_body().collect().await.unwrap().to_bytes()).unwrap();
        assert_eq!(fanout_json["access_mode"], "read_only");
        assert_eq!(fanout_json["max_workers"], 2);
        assert_eq!(rx.try_recv().unwrap()["type"], "orch");
        assert_eq!(rx.try_recv().unwrap()["type"], "panes");

        // 4. POST /api/panes/{id}/deny works with empty body AND with { reason }
        let deny_empty = Request::builder()
            .method(Method::POST)
            .uri("/api/panes/1/deny")
            .header(header::AUTHORIZATION, &auth)
            .body(Body::empty())
            .unwrap();
        let res = app.clone().oneshot(deny_empty).await.unwrap();
        assert_eq!(res.status(), StatusCode::OK);

        let deny_reason = Request::builder()
            .method(Method::POST)
            .uri("/api/panes/1/deny")
            .header(header::AUTHORIZATION, &auth)
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(r#"{"reason":"use read-only first"}"#))
            .unwrap();
        let res = app.oneshot(deny_reason).await.unwrap();
        assert_eq!(res.status(), StatusCode::OK);

        let recorded = bridge.denied_reasons.lock().unwrap();
        assert_eq!(recorded.len(), 2);
        assert_eq!(recorded[0], ("1".to_string(), None));
        assert_eq!(
            recorded[1],
            ("1".to_string(), Some("use read-only first".to_string()))
        );
    }

    #[tokio::test]
    async fn test_orch_review_loop_validation_created_and_429_mapping() {
        let (state, _) = test_state();
        let mut rx = state.events_tx.subscribe();
        let app = build_router(state.clone());
        let auth = format!("Bearer {}", state.auth_token);

        // 1. Overlong name (> 55 chars) -> 400
        let overlong_name = "a".repeat(56);
        let req_long = Request::builder()
            .method(Method::POST)
            .uri("/api/orch/review-loop")
            .header(header::AUTHORIZATION, &auth)
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(format!(
                r#"{{"run_id":"run-1","name":"{overlong_name}","spec":"Check"}}"#
            )))
            .unwrap();
        let res = app.clone().oneshot(req_long).await.unwrap();
        assert_eq!(res.status(), StatusCode::BAD_REQUEST);

        // 2. Empty spec -> 400
        let req_empty_spec = Request::builder()
            .method(Method::POST)
            .uri("/api/orch/review-loop")
            .header(header::AUTHORIZATION, &auth)
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(
                r#"{"run_id":"run-1","name":"auth","spec":"   "}"#,
            ))
            .unwrap();
        let res = app.clone().oneshot(req_empty_spec).await.unwrap();
        assert_eq!(res.status(), StatusCode::BAD_REQUEST);

        // 3. Out-of-range rounds (0 and 4) -> 400
        for bad_rounds in [0, 4] {
            let req_bad_rounds = Request::builder()
                .method(Method::POST)
                .uri("/api/orch/review-loop")
                .header(header::AUTHORIZATION, &auth)
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(format!(
                    r#"{{"run_id":"run-1","name":"auth","spec":"Do review","rounds":{bad_rounds}}}"#
                )))
                .unwrap();
            let res = app.clone().oneshot(req_bad_rounds).await.unwrap();
            assert_eq!(res.status(), StatusCode::BAD_REQUEST);
        }

        // 4. Unknown field rejected by deny_unknown_fields
        let req_unknown = Request::builder()
            .method(Method::POST)
            .uri("/api/orch/review-loop")
            .header(header::AUTHORIZATION, &auth)
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(
                r#"{"run_id":"run-1","name":"auth","spec":"Do review","extra":1}"#,
            ))
            .unwrap();
        let res = app.clone().oneshot(req_unknown).await.unwrap();
        assert!(res.status().is_client_error());

        // 5. Valid request -> 201 Created, defaults rounds=1, broadcasts orch ONCE
        let req_ok = Request::builder()
            .method(Method::POST)
            .uri("/api/orch/review-loop")
            .header(header::AUTHORIZATION, &auth)
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(
                r#"{"run_id":"run-1","name":"auth","spec":"Review auth"}"#,
            ))
            .unwrap();
        let res = app.clone().oneshot(req_ok).await.unwrap();
        assert_eq!(res.status(), StatusCode::CREATED);
        let created_json: Value =
            serde_json::from_slice(&res.into_body().collect().await.unwrap().to_bytes()).unwrap();
        assert_eq!(created_json["rounds"], 1);
        assert_eq!(created_json["created"], 3);
        assert_eq!(rx.try_recv().unwrap()["type"], "orch");
        assert!(rx.try_recv().is_err());

        // 6. Wrapped SQLite UNIQUE constraint error -> 409 Conflict
        let req_dup = Request::builder()
            .method(Method::POST)
            .uri("/api/orch/review-loop")
            .header(header::AUTHORIZATION, &auth)
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(
                r#"{"run_id":"run-1","name":"dup","spec":"Review dup"}"#,
            ))
            .unwrap();
        let res = app.clone().oneshot(req_dup).await.unwrap();
        assert_eq!(res.status(), StatusCode::CONFLICT);

        // 7. Guardrail pause on spawn -> 429 Too Many Requests
        let req_429 = Request::builder()
            .method(Method::POST)
            .uri("/api/orch/spawn")
            .header(header::AUTHORIZATION, &auth)
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(
                r#"{"task_id":"t-1","profile":"paused-profile","worktree":false}"#,
            ))
            .unwrap();
        let res = app.oneshot(req_429).await.unwrap();
        assert_eq!(res.status(), StatusCode::TOO_MANY_REQUESTS);

        // 8. Direct map_bridge_error checks for 429, 409, 404, 400, and 501 phrases
        for phrase in [
            "quota paused: 5h at 96%",
            "budget paused: daily limit hit",
            "guardrail pause: exhausted",
            "too many requests from upstream",
        ] {
            assert_eq!(
                map_bridge_error(anyhow::anyhow!(phrase)).status(),
                StatusCode::TOO_MANY_REQUESTS
            );
        }
        assert_eq!(
            map_bridge_error(anyhow::anyhow!("task already exists")).status(),
            StatusCode::CONFLICT
        );
        assert_eq!(
            map_bridge_error(
                anyhow::anyhow!("UNIQUE constraint failed: tasks.id")
                    .context("creating task 'unsupported-build' in run 'run-1'")
            )
            .status(),
            StatusCode::CONFLICT
        );
        assert_eq!(
            map_bridge_error(anyhow::anyhow!("run 'unsupported' not found")).status(),
            StatusCode::NOT_FOUND
        );
        assert_eq!(
            map_bridge_error(anyhow::anyhow!("unsupported: orchestration diff not wired")).status(),
            StatusCode::NOT_IMPLEMENTED
        );
    }

    #[tokio::test]
    async fn test_orch_review_loop_rejects_colon_percent_and_numeric_only_ids() {
        let (state, _) = test_state();
        let app = build_router(state.clone());
        let auth = format!("Bearer {}", state.auth_token);

        for (run_id, name) in [
            ("run:1", "auth"),
            ("run-1", "feat:1"),
            ("%42", "auth"),
            ("run-1", "%42"),
            ("12345", "auth"),
            ("run-1", "98765"),
        ] {
            let req = Request::builder()
                .method(Method::POST)
                .uri("/api/orch/review-loop")
                .header(header::AUTHORIZATION, &auth)
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(format!(
                    r#"{{"run_id":"{run_id}","name":"{name}","spec":"Review"}}"#
                )))
                .unwrap();
            let res = app.clone().oneshot(req).await.unwrap();
            assert_eq!(
                res.status(),
                StatusCode::BAD_REQUEST,
                "expected 400 for run_id='{run_id}' name='{name}'"
            );
        }
    }
}
