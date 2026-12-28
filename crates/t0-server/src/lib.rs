pub mod assets;
pub mod bridge;
pub mod qr;
pub mod security;

use anyhow::{Context, Result};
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
use std::sync::Arc;
use tokio::net::TcpListener;
use tokio::sync::broadcast;

pub use assets::{WebAssets, sanitize_asset_path, serve_embedded_asset};
pub use bridge::{DaemonBridge, TerminalDaemonBridge, cwd_project_leaf, profiles_to_json};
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
}

impl ServerState {
    pub fn new(bridge: Arc<dyn DaemonBridge>, auth_token: String) -> Self {
        let (events_tx, _) = broadcast::channel(256);
        Self {
            bridge,
            auth_token,
            events_tx,
        }
    }
}

/// Builds the full `t0-server` Axum router with:
/// - Bearer-authenticated `/api/*` endpoints (`Cache-Control: no-store`)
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
        .route("/panes/{id}/deny", post(api_deny_pane))
        .route("/profiles", get(api_list_profiles))
        .route("/spawn", post(api_spawn_profile))
        .route("/chat/{pane_id}", get(api_get_chat))
        .route("/usage", get(api_get_usage))
        .route("/orch", get(api_get_orch))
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
        .route("/bots", get(api_get_bots))
        .route("/bots/{name}/run", post(api_trigger_bot))
        .route_layer(middleware::from_fn_with_state(
            state.clone(),
            require_bearer_auth,
        ));

    Router::new()
        .nest("/api", api_routes)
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
        || req.uri().path().starts_with("/internal/");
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

fn map_bridge_error(err: anyhow::Error) -> Response {
    let msg = err.to_string();
    let lower = msg.to_ascii_lowercase();
    if lower.contains("unsupported") || lower.contains("not supported") {
        json_error(StatusCode::NOT_IMPLEMENTED, msg)
    } else if lower.contains("invalid ")
        || lower.contains("must not be empty")
        || lower.contains("not one of the declared options")
    {
        json_error(StatusCode::BAD_REQUEST, msg)
    } else if lower.contains("already resolved")
        || lower.contains("conflicting")
        || lower.contains("could not be leased")
    {
        json_error(StatusCode::CONFLICT, msg)
    } else if lower.contains("unknown") || lower.contains("not found") {
        json_error(StatusCode::NOT_FOUND, msg)
    } else {
        eprintln!("t0-server bridge error: {msg}");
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

async fn api_deny_pane(State(state): State<Arc<ServerState>>, Path(id): Path<String>) -> Response {
    if let Err(err) = validate_safe_id(&id) {
        return json_error(StatusCode::BAD_REQUEST, err.to_string());
    }
    let bridge = state.bridge.clone();
    let id_clone = id.clone();
    match tokio::task::spawn_blocking(move || bridge.approve_pane(&id_clone, false)).await {
        Ok(Ok(())) => {
            let _ = state.events_tx.send(json!({
                "type": "approval",
                "pane_id": id,
                "allowed": false
            }));
            Json(json!({ "ok": true, "allowed": false })).into_response()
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
}

async fn api_spawn_profile(
    State(state): State<Arc<ServerState>>,
    Json(body): Json<SpawnBody>,
) -> Response {
    if let Err(err) = validate_safe_id(&body.profile) {
        return json_error(StatusCode::BAD_REQUEST, format!("invalid profile: {err}"));
    }
    let bridge = state.bridge.clone();
    let events_tx = state.events_tx.clone();
    let result = tokio::task::spawn_blocking(move || {
        let res = bridge.spawn_profile(&body.profile, body.workdir.as_deref())?;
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
    let bridge = state.bridge.clone();
    let events_tx = state.events_tx.clone();
    let repo = body.repo.filter(|s| !s.trim().is_empty());
    let result = tokio::task::spawn_blocking(move || {
        let res = bridge.spawn_orch_worker(
            &body.task_id,
            &body.profile,
            repo.as_deref(),
            body.worktree,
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
    State(_state): State<Arc<ServerState>>,
    Path(name): Path<String>,
) -> Response {
    if let Err(err) = validate_safe_id(&name) {
        return json_error(StatusCode::BAD_REQUEST, format!("invalid bot name: {err}"));
    }
    if name.contains('.') || name.contains(':') || name.starts_with('%') {
        return json_error(StatusCode::BAD_REQUEST, "invalid bot name");
    }
    json_error(
        StatusCode::NOT_IMPLEMENTED,
        "bot execution runner is not yet enabled in t0 daemon",
    )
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
    }

    impl MockBridge {
        fn new() -> Self {
            Self {
                hooks: Mutex::new(Vec::new()),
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
            Ok(json!({
                "dispatch_id": format!("d-{task_id}"),
                "task_id": task_id,
                "profile": profile,
                "repo": repo,
                "worktree": worktree,
                "pane_id": "3"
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
}
