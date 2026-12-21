//! Local HTTP API and the web UI. Bound to loopback only; requests from other
//! origins or with a foreign Host header are refused.

use crate::core::{Caller, Core};
use axum::extract::{Path, Query, Request, State};
use axum::http::{HeaderMap, Method, StatusCode, header};
use axum::middleware::{self, Next};
use axum::response::{Html, IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use serde::Deserialize;
use serde_json::json;
use std::future::Future;
use std::sync::Arc;

const INDEX_HTML: &str = include_str!("../ui/index.html");

/// Custom header every mutating request must carry. Browsers cannot add it
/// cross-origin without a CORS preflight, which this server never approves.
pub const CLIENT_HEADER: &str = "x-portkeep";

/// Set by the MCP server: the request comes from an AI agent, so services with
/// `ai = false` are hidden.
pub const AGENT_HEADER: &str = "x-portkeep-agent";

fn caller(headers: &HeaderMap) -> Caller {
    if headers.contains_key(AGENT_HEADER) { Caller::Agent } else { Caller::User }
}

pub fn router(core: Arc<Core>, port: u16) -> Router {
    Router::new()
        .route("/", get(index))
        .route("/api/status", get(status))
        .route("/api/start/{name}", post(start))
        .route("/api/stop/{name}", post(stop))
        .route("/api/restart/{name}", post(restart))
        .route("/api/logs/{name}", get(logs))
        .route("/api/reload", post(reload))
        .route("/api/restore", post(restore))
        .route("/api/restore/dismiss", post(dismiss))
        .layer(middleware::from_fn_with_state(port, guard))
        .with_state(core)
}

fn allowed_host(host: &str, port: u16) -> bool {
    [format!("127.0.0.1:{port}"), format!("localhost:{port}"), format!("[::1]:{port}")].iter().any(|h| h == host)
}

async fn guard(State(port): State<u16>, req: Request, next: Next) -> Response {
    let headers: &HeaderMap = req.headers();
    let host = headers.get(header::HOST).and_then(|h| h.to_str().ok()).unwrap_or("");
    // Blocks DNS-rebinding: a hostile page resolving its own name to 127.0.0.1.
    if !allowed_host(host, port) {
        return (StatusCode::FORBIDDEN, "forbidden host").into_response();
    }
    if let Some(origin) = headers.get(header::ORIGIN) {
        let o = origin.to_str().unwrap_or("");
        let ok = o.strip_prefix("http://").is_some_and(|h| allowed_host(h, port));
        if !ok {
            return (StatusCode::FORBIDDEN, "forbidden origin").into_response();
        }
    }
    if req.method() != Method::GET && !headers.contains_key(CLIENT_HEADER) {
        return (StatusCode::FORBIDDEN, "missing x-portkeep header").into_response();
    }
    next.run(req).await
}

async fn index() -> impl IntoResponse {
    ([(header::CACHE_CONTROL, "no-store")], Html(INDEX_HTML))
}

async fn status(State(core): State<Arc<Core>>, headers: HeaderMap) -> impl IntoResponse {
    Json(core.snapshot_as(caller(&headers)))
}

fn op_response(r: anyhow::Result<Vec<crate::core::OpResult>>) -> Response {
    match r {
        Ok(results) => {
            let ok = results.iter().all(|r| r.ok);
            Json(json!({ "ok": ok, "results": results })).into_response()
        }
        Err(e) => (StatusCode::NOT_FOUND, Json(json!({ "ok": false, "error": e.to_string() }))).into_response(),
    }
}

/// Run an operation on its own task. If the client disconnects, hyper drops this
/// handler, but the operation still runs to completion and leaves a consistent state.
async fn detached<F>(op: F) -> Response
where
    F: Future<Output = anyhow::Result<Vec<crate::core::OpResult>>> + Send + 'static,
{
    match tokio::spawn(op).await {
        Ok(r) => op_response(r),
        Err(e) => (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({ "ok": false, "error": e.to_string() }))).into_response(),
    }
}

async fn start(State(core): State<Arc<Core>>, headers: HeaderMap, Path(name): Path<String>) -> Response {
    let who = caller(&headers);
    detached(async move { core.start_as(&name, who).await }).await
}

async fn stop(State(core): State<Arc<Core>>, headers: HeaderMap, Path(name): Path<String>) -> Response {
    let who = caller(&headers);
    detached(async move { core.stop_as(&name, who).await }).await
}

async fn restart(State(core): State<Arc<Core>>, headers: HeaderMap, Path(name): Path<String>) -> Response {
    let who = caller(&headers);
    detached(async move { core.restart_as(&name, who).await }).await
}

/// Agents never restore: the previous session is the user's to bring back.
fn agents_refused(headers: &HeaderMap) -> Option<Response> {
    (caller(headers) == Caller::Agent)
        .then(|| (StatusCode::FORBIDDEN, Json(json!({ "ok": false, "error": "restore is not available to agents" }))).into_response())
}

async fn restore(State(core): State<Arc<Core>>, headers: HeaderMap) -> Response {
    if let Some(r) = agents_refused(&headers) {
        return r;
    }
    match tokio::spawn(async move { core.restore().await }).await {
        Ok(Ok(results)) => op_response(Ok(results)),
        Ok(Err(e)) => (StatusCode::CONFLICT, Json(json!({ "ok": false, "error": e.to_string() }))).into_response(),
        Err(e) => (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({ "ok": false, "error": e.to_string() }))).into_response(),
    }
}

async fn dismiss(State(core): State<Arc<Core>>, headers: HeaderMap) -> Response {
    if let Some(r) = agents_refused(&headers) {
        return r;
    }
    Json(json!({ "ok": true, "dismissed": core.dismiss_restore() })).into_response()
}

#[derive(Deserialize)]
struct LogQuery {
    lines: Option<usize>,
    grep: Option<String>,
}

async fn logs(
    State(core): State<Arc<Core>>,
    headers: HeaderMap,
    Path(name): Path<String>,
    Query(q): Query<LogQuery>,
) -> Response {
    let lines = q.lines.unwrap_or(200).clamp(1, 5000);
    match core.logs_as(&name, lines, q.grep.as_deref(), caller(&headers)).await {
        Ok(lines) => Json(json!({ "lines": lines })).into_response(),
        Err(e) => (StatusCode::NOT_FOUND, Json(json!({ "error": e.to_string() }))).into_response(),
    }
}

async fn reload(State(core): State<Arc<Core>>) -> Response {
    match tokio::spawn(async move { core.reload().await }).await {
        Ok(Ok(notes)) => Json(json!({ "ok": true, "notes": notes })).into_response(),
        Ok(Err(e)) => (StatusCode::UNPROCESSABLE_ENTITY, Json(json!({ "ok": false, "error": format!("{e:#}") }))).into_response(),
        Err(e) => (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({ "ok": false, "error": e.to_string() }))).into_response(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_loopback_hosts_on_our_port() {
        assert!(allowed_host("127.0.0.1:7717", 7717));
        assert!(allowed_host("localhost:7717", 7717));
        assert!(!allowed_host("evil.example:7717", 7717));
        assert!(!allowed_host("localhost:80", 7717));
        assert!(!allowed_host("localhost", 7717));
    }
}
