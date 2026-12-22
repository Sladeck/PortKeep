//! What PortKeep answers, and to whom. The CLI and the MCP server use a small HTTP API on
//! loopback ([`router`]), which refuses other origins and foreign Host headers. The desktop
//! app's window has its page and everything it asks for from [`Ui`], in the same process:
//! none of that is on the network, so no browser can open it.

use crate::config_edit::Change;
use crate::core::{Caller, Core};
use crate::system::System;
use axum::body::Body;
use axum::extract::{Path, Query, Request, State};
use axum::http::{HeaderMap, Method, StatusCode, header};
use axum::middleware::{self, Next};
use axum::response::{Html, IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use serde::Deserialize;
use serde_json::json;
use std::future::Future;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;
use tower::ServiceExt;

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

/// What the CLI and the MCP server use, on the loopback port.
pub fn router(core: Arc<Core>, port: u16) -> Router {
    shared(core).layer(middleware::from_fn_with_state(port, guard))
}

/// The endpoints both have: the CLI's, and the window's.
fn shared(core: Arc<Core>) -> Router {
    Router::new()
        .route("/api/status", get(status))
        .route("/api/start/{name}", post(start))
        .route("/api/stop/{name}", post(stop))
        .route("/api/restart/{name}", post(restart))
        .route("/api/logs/{name}", get(logs))
        .route("/api/reload", post(reload))
        .route("/api/restore", post(restore))
        .route("/api/start-all", post(start_all))
        .route("/api/stop-all", post(stop_all))
        .with_state(core)
}

/// The app window's page and the requests it makes.
pub struct Ui {
    router: Router,
}

impl Ui {
    pub(crate) fn new(core: Arc<Core>, system: Arc<dyn System>) -> Ui {
        Ui::waiting(core, system, Duration::from_secs(20))
    }

    /// `wait`: how long one request waits for the folder dialog.
    fn waiting(core: Arc<Core>, system: Arc<dyn System>, wait: Duration) -> Ui {
        let host = Host { core: core.clone(), system, dialog: Default::default(), wait };
        let on_this_computer = Router::new()
            .route("/api/pick-folders", post(pick_folders))
            .route("/api/open-config", post(open_config))
            .with_state(Arc::new(host));
        let router = Router::new()
            .route("/", get(index))
            .route("/api/restore/dismiss", post(dismiss))
            .route("/api/discover", post(discover))
            .route("/api/discover/save", post(discover_save))
            .route("/api/start-many", post(start_many))
            .route("/api/stop-many", post(stop_many))
            .route("/api/favourite/{name}", post(favourite))
            .route("/api/group/save", post(group_save))
            .route("/api/group/delete", post(group_delete))
            .route("/api/service/{name}", get(service_view).post(service_edit))
            .with_state(core.clone())
            .merge(on_this_computer)
            .merge(shared(core));
        Ui { router }
    }

    /// Answer one request of the page. Only its path and query count, not its scheme or host.
    pub async fn answer(&self, req: Request<Vec<u8>>) -> Response<Vec<u8>> {
        let Ok(res) = self.router.clone().oneshot(req.map(Body::from)).await;
        let (head, body) = res.into_parts();
        let body = axum::body::to_bytes(body, usize::MAX).await.unwrap_or_default();
        Response::from_parts(head, body.to_vec())
    }
}

type Dialog = tokio::task::JoinHandle<Result<Vec<PathBuf>, String>>;

/// What the endpoints that open a window on this computer share.
struct Host {
    core: Arc<Core>,
    system: Arc<dyn System>,
    /// The folder dialog, while it is open and until its answer is read.
    dialog: tokio::sync::Mutex<Option<Dialog>>,
    wait: Duration,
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

#[derive(Deserialize)]
struct Names {
    names: Vec<String>,
}

/// Several services and groups at once, in dependency order, through the core: the app's
/// multi-select. A failure skips only what depends on it.
async fn start_many(State(core): State<Arc<Core>>, bytes: axum::body::Bytes) -> Response {
    match body::<Names>(&bytes) {
        Ok(req) => detached(async move { core.start_many_as(&req.names, Caller::User).await }).await,
        Err(r) => r,
    }
}

async fn stop_many(State(core): State<Arc<Core>>, bytes: axum::body::Bytes) -> Response {
    match body::<Names>(&bytes) {
        Ok(req) => detached(async move { core.stop_many_as(&req.names, Caller::User).await }).await,
        Err(r) => r,
    }
}

async fn start_all(State(core): State<Arc<Core>>, headers: HeaderMap) -> Response {
    if let Some(r) = agents_refused(&headers, "starting everything") {
        return r;
    }
    detached(async move { core.start_all_as(Caller::User).await }).await
}

async fn stop_all(State(core): State<Arc<Core>>, headers: HeaderMap) -> Response {
    if let Some(r) = agents_refused(&headers, "stopping everything") {
        return r;
    }
    detached(async move { Ok(core.stop_all().await) }).await
}

#[derive(Deserialize)]
struct Star {
    on: bool,
}

/// Star or unstar a service. Kept in PortKeep's state folder, not in the config.
async fn favourite(State(core): State<Arc<Core>>, Path(name): Path<String>, bytes: axum::body::Bytes) -> Response {
    let req: Star = match body(&bytes) {
        Ok(r) => r,
        Err(r) => return r,
    };
    match tokio::task::spawn_blocking(move || core.set_favourite(&name, req.on)).await {
        Ok(Ok(())) => Json(json!({ "ok": true })).into_response(),
        Ok(Err(e)) => error(StatusCode::NOT_FOUND, format!("{e:#}")),
        Err(e) => error(StatusCode::INTERNAL_SERVER_ERROR, e),
    }
}

#[derive(Deserialize)]
struct GroupRequest {
    name: String,
    /// The group's name before this change; none for a new group.
    old: Option<String>,
    members: Vec<String>,
}

#[derive(Deserialize)]
struct GroupName {
    name: String,
}

/// A change to the config made in the app, then a reload. Config errors (the
/// change itself, or one already there) come back as 422 with the reason.
async fn config_change<T, F>(core: Arc<Core>, f: F) -> Response
where
    T: serde::Serialize + Send + 'static,
    F: FnOnce(&std::path::Path) -> anyhow::Result<T> + Send + 'static,
{
    let task = tokio::spawn(async move {
        let main = core.config().path.clone();
        let saved = tokio::task::spawn_blocking(move || f(&main).map_err(|e| error(StatusCode::UNPROCESSABLE_ENTITY, format!("{e:#}")))).await;
        reloaded(&core, saved).await
    });
    task.await.unwrap_or_else(|e| error(StatusCode::INTERNAL_SERVER_ERROR, e))
}

/// Create, rename or change the members of a group.
async fn group_save(State(core): State<Arc<Core>>, bytes: axum::body::Bytes) -> Response {
    let req: GroupRequest = match body(&bytes) {
        Ok(r) => r,
        Err(r) => return r,
    };
    config_change(core, move |main| {
        crate::config_edit::save_group(main, req.old.as_deref(), req.name.trim(), &req.members)?;
        Ok(json!({ "group": req.name.trim() }))
    })
    .await
}

async fn group_delete(State(core): State<Arc<Core>>, bytes: axum::body::Bytes) -> Response {
    let req: GroupName = match body(&bytes) {
        Ok(r) => r,
        Err(r) => return r,
    };
    config_change(core, move |main| {
        crate::config_edit::delete_group(main, &req.name)?;
        Ok(json!({ "deleted": req.name }))
    })
    .await
}

/// A service's command, folder, port and environment, as its file writes them.
async fn service_view(State(core): State<Arc<Core>>, Path(name): Path<String>) -> Response {
    let main = core.config().path.clone();
    match tokio::task::spawn_blocking(move || crate::config_edit::view_service(&main, &name)).await {
        Ok(Ok(v)) => Json(json!({ "ok": true, "service": v })).into_response(),
        Ok(Err(e)) => error(StatusCode::NOT_FOUND, format!("{e:#}")),
        Err(e) => error(StatusCode::INTERNAL_SERVER_ERROR, e),
    }
}

/// Change a process service's command, folder, port or environment, in the file that
/// defines it, then reload. A running service keeps running: the change applies on its
/// next start, and `running` says a restart would apply it now.
async fn service_edit(State(core): State<Arc<Core>>, Path(name): Path<String>, bytes: axum::body::Bytes) -> Response {
    let fields: crate::config_edit::ServicePatch = match body(&bytes) {
        Ok(r) => r,
        Err(r) => return r,
    };
    let c = core.clone();
    config_change(core, move |main| {
        let (_, notes) = crate::config_edit::edit_service(main, &name, &fields)?;
        let running = matches!(c.state(&name), crate::core::State::Running | crate::core::State::Starting);
        Ok(json!({ "service": name, "notes": notes, "running": running }))
    })
    .await
}

/// Some things are the user's alone, in the CLI and in the app: restoring the previous
/// session, and starting or stopping everything.
fn agents_refused(headers: &HeaderMap, what: &str) -> Option<Response> {
    (caller(headers) == Caller::Agent)
        .then(|| (StatusCode::FORBIDDEN, Json(json!({ "ok": false, "error": format!("{what} is not available to agents") }))).into_response())
}

fn error(code: StatusCode, e: impl std::fmt::Display) -> Response {
    (code, Json(json!({ "ok": false, "error": e.to_string() }))).into_response()
}

async fn restore(State(core): State<Arc<Core>>, headers: HeaderMap) -> Response {
    if let Some(r) = agents_refused(&headers, "restore") {
        return r;
    }
    match tokio::spawn(async move { core.restore().await }).await {
        Ok(Ok(results)) => op_response(Ok(results)),
        Ok(Err(e)) => (StatusCode::CONFLICT, Json(json!({ "ok": false, "error": e.to_string() }))).into_response(),
        Err(e) => (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({ "ok": false, "error": e.to_string() }))).into_response(),
    }
}

async fn dismiss(State(core): State<Arc<Core>>) -> Response {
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

#[derive(Deserialize)]
struct PickRequest {
    /// The same click still: wait for the dialog it opened, rather than open one.
    #[serde(default)]
    again: bool,
}

/// Let the user pick folders in the system's dialog. A web view gives up on a request
/// long before a user is done browsing, so each one waits a little, then says the dialog
/// is still `open`, and the UI asks `again`.
async fn pick_folders(State(host): State<Arc<Host>>, bytes: axum::body::Bytes) -> Response {
    let req: PickRequest = match body(&bytes) {
        Ok(r) => r,
        Err(r) => return r,
    };
    let still_open = || Json(json!({ "ok": true, "open": true })).into_response();
    // Another page may be waiting for the same dialog.
    let Ok(mut open) = tokio::time::timeout(host.wait, host.dialog.lock()).await else {
        return still_open();
    };
    // An answer left by a page that went away is not this click's.
    if !req.again && open.as_ref().is_some_and(|d| d.is_finished()) {
        *open = None;
    }
    if req.again && open.is_none() {
        return Json(json!({ "ok": true, "folders": [] })).into_response();
    }
    let dialog = open.get_or_insert_with(|| tokio::spawn(host.system.pick_folders()));
    let Ok(answer) = tokio::time::timeout(host.wait, dialog).await else {
        return still_open();
    };
    *open = None;
    match answer {
        Ok(Ok(folders)) => {
            let folders: Vec<String> = folders.iter().map(|f| f.display().to_string()).collect();
            Json(json!({ "ok": true, "folders": folders })).into_response()
        }
        Ok(Err(e)) => error(StatusCode::NOT_IMPLEMENTED, e),
        Err(e) => error(StatusCode::INTERNAL_SERVER_ERROR, e),
    }
}

/// Show the config file in its folder. Makes the file first if there is none yet.
async fn open_config(State(host): State<Arc<Host>>) -> Response {
    let main = host.core.config().path.clone();
    let shown = tokio::task::spawn_blocking(move || {
        crate::config_edit::create_if_missing(&main).map_err(|e| format!("{e:#}"))?;
        host.system.reveal(&main)
    });
    match shown.await {
        Ok(Ok(())) => Json(json!({ "ok": true })).into_response(),
        Ok(Err(e)) => error(StatusCode::INTERNAL_SERVER_ERROR, e),
        Err(e) => error(StatusCode::INTERNAL_SERVER_ERROR, e),
    }
}

/// A folder from the UI: a full path, or one starting with `~`.
fn folder(p: &str) -> Result<PathBuf, Response> {
    if !(p.starts_with('~') || std::path::Path::new(p).is_absolute()) {
        return Err(error(StatusCode::BAD_REQUEST, format!("'{p}': give the folder's full path, or start it with ~")));
    }
    Ok(crate::config::resolve_path(std::path::Path::new("/"), p))
}

fn body<T: for<'de> Deserialize<'de>>(bytes: &[u8]) -> Result<T, Response> {
    serde_json::from_slice(bytes).map_err(|e| error(StatusCode::BAD_REQUEST, format!("bad request: {e}")))
}

/// The config as it is on disk, which is what a save adds to: it may hold services not
/// reloaded yet. The loaded one if the file has an error (saving then refuses anyway).
fn config_on_disk(core: &Core) -> crate::config::Config {
    let cfg = core.config();
    match crate::config::Config::load(&cfg.path) {
        Ok(c) => c,
        Err(_) => (*cfg).clone(),
    }
}

/// The answer to a save: what it did, after reloading the config.
async fn reloaded<T: serde::Serialize>(
    core: &Arc<Core>,
    saved: Result<Result<T, Response>, tokio::task::JoinError>,
) -> Response {
    let saved = match saved {
        Ok(Ok(s)) => s,
        Ok(Err(r)) => return r,
        Err(e) => return error(StatusCode::INTERNAL_SERVER_ERROR, e),
    };
    match core.reload().await {
        Ok(notes) => Json(json!({ "ok": true, "saved": saved, "notes": notes })).into_response(),
        Err(e) => (
            StatusCode::UNPROCESSABLE_ENTITY,
            Json(json!({ "ok": false, "saved": saved, "error": format!("saved, but the config did not reload: {e:#}") })),
        )
            .into_response(),
    }
}

#[derive(Deserialize)]
struct DiscoverRequest {
    /// The folders to look in. Without: the usual ones, and what runs outside PortKeep.
    folders: Option<Vec<String>>,
}

/// Look for services to add. Reads only; writes nothing.
async fn discover(State(core): State<Arc<Core>>, bytes: axum::body::Bytes) -> Response {
    use crate::detect::{discover, running};
    let req: DiscoverRequest = match body(&bytes) {
        Ok(r) => r,
        Err(r) => return r,
    };
    let folders = match req.folders.map(|f| f.iter().map(|p| folder(p)).collect::<Result<Vec<_>, _>>()).transpose() {
        Ok(f) => f,
        Err(r) => return r,
    };
    if let Some(f) = folders.iter().flatten().find(|f| !f.is_dir()) {
        return error(StatusCode::BAD_REQUEST, format!("{} is not a folder", crate::detect::tilde(f)));
    }
    let managed = core.managed_pids();
    let chosen = folders.is_some();
    let projects = tokio::task::spawn_blocking(move || {
        let cfg = config_on_disk(&core);
        (discover::listed(&cfg, folders.as_deref()), cfg)
    });
    let seen = if chosen { Default::default() } else { running::look().await };
    let found = match projects.await {
        Ok((mut projects, cfg)) => {
            tokio::task::spawn_blocking(move || {
                let running = running::propose(&seen, &cfg, &managed, &mut projects.projects);
                (projects, running)
            })
            .await
        }
        Err(e) => Err(e),
    };
    match found {
        Ok((projects, running)) => Json(json!({ "ok": true, "projects": projects, "running": running })).into_response(),
        Err(e) => error(StatusCode::INTERNAL_SERVER_ERROR, e),
    }
}

#[derive(Deserialize)]
struct Chosen {
    name: String,
    fingerprint: String,
}

/// What was ticked of one project. Its other fields repeat the proposal's: a save cannot
/// add anything detection did not propose, nor what the user did not see.
#[derive(Deserialize)]
struct ChosenProject {
    path: String,
    services: Vec<String>,
    fingerprint: String,
    #[serde(default)]
    with_parent: bool,
    #[serde(default)]
    avoid: Vec<String>,
}

#[derive(Deserialize)]
struct DiscoverSaveRequest {
    #[serde(default)]
    projects: Vec<ChosenProject>,
    /// Running servers and containers.
    #[serde(default)]
    services: Vec<Chosen>,
}

/// Add what the user ticked in the list, from projects and running servers, in one change
/// to the config, then reload. See [`crate::detect::running::save_ticked`].
async fn discover_save(State(core): State<Arc<Core>>, bytes: axum::body::Bytes) -> Response {
    use crate::detect::running::{self, Refused, Ticked};
    let req: DiscoverSaveRequest = match body(&bytes) {
        Ok(r) => r,
        Err(r) => return r,
    };
    if req.projects.is_empty() && req.services.is_empty() {
        return error(StatusCode::BAD_REQUEST, "nothing chosen");
    }
    let mut projects = Vec::new();
    for p in req.projects {
        match folder(&p.path) {
            Ok(path) => projects.push(Ticked {
                path,
                services: p.services,
                fingerprint: p.fingerprint,
                with_parent: p.with_parent,
                avoid: p.avoid,
            }),
            Err(r) => return r,
        }
    }
    let chosen: Vec<(String, String)> = req.services.into_iter().map(|c| (c.name, c.fingerprint)).collect();
    // On its own task: a client that goes away does not stop it between the save and the reload.
    let task = tokio::spawn(async move {
        let managed = core.managed_pids();
        let seen = if chosen.is_empty() { None } else { Some(running::look().await) };
        let c = core.clone();
        let saved = tokio::task::spawn_blocking(move || {
            let change = Change::begin(&c.config().path).map_err(|e| error(StatusCode::CONFLICT, format!("{e:#}")))?;
            running::save_ticked(change, &projects, &chosen, seen.as_ref(), &managed).map_err(|r| match r {
                Refused::Changed(m) => error(StatusCode::CONFLICT, m),
                Refused::Unfit(m) => error(StatusCode::UNPROCESSABLE_ENTITY, m),
            })
        })
        .await;
        reloaded(&core, saved).await
    });
    task.await.unwrap_or_else(|e| error(StatusCode::INTERNAL_SERVER_ERROR, e))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Config;
    use serde_json::Value;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    #[test]
    fn only_loopback_hosts_on_our_port() {
        assert!(allowed_host("127.0.0.1:7717", 7717));
        assert!(allowed_host("localhost:7717", 7717));
        assert!(!allowed_host("evil.example:7717", 7717));
        assert!(!allowed_host("localhost:80", 7717));
        assert!(!allowed_host("localhost", 7717));
    }

    /// A computer whose folder dialogs answer when the test says so.
    #[derive(Default)]
    struct Fake {
        /// The answers to come, one per dialog; with none left there is no dialog.
        dialogs: std::sync::Mutex<Vec<tokio::sync::oneshot::Receiver<Vec<PathBuf>>>>,
        opened: std::sync::atomic::AtomicUsize,
        revealed: std::sync::Mutex<Vec<PathBuf>>,
    }

    impl Fake {
        /// The next dialog that opens; what is sent is what the user picks there.
        fn next_dialog(&self) -> tokio::sync::oneshot::Sender<Vec<PathBuf>> {
            let (pick, picked) = tokio::sync::oneshot::channel();
            self.dialogs.lock().unwrap().push(picked);
            pick
        }

        fn opened(&self) -> usize {
            self.opened.load(std::sync::atomic::Ordering::SeqCst)
        }
    }

    impl System for Fake {
        fn pick_folders(&self) -> crate::system::Picked {
            self.opened.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            let next = self.dialogs.lock().unwrap().pop();
            Box::pin(async move {
                match next {
                    Some(picked) => Ok(picked.await.unwrap()),
                    None => Err("there is no folder dialog here".to_string()),
                }
            })
        }

        fn reveal(&self, file: &std::path::Path) -> Result<(), String> {
            assert!(file.exists(), "{} is shown but not there", file.display());
            self.revealed.lock().unwrap().push(file.to_path_buf());
            Ok(())
        }
    }

    /// The window's requests, and the API on a loopback port of its own, for one test.
    struct Api {
        ui: Ui,
        port: u16,
        core: Arc<Core>,
        fake: Arc<Fake>,
        server: tokio::task::JoinHandle<()>,
    }

    impl Api {
        async fn start(core: Arc<Core>) -> Api {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let port = listener.local_addr().unwrap().port();
            let fake = Arc::new(Fake::default());
            let ui = Ui::waiting(core.clone(), fake.clone(), Duration::from_millis(100));
            let app = router(core.clone(), port);
            let server = tokio::spawn(async move {
                let _ = axum::serve(listener, app).await;
            });
            Api { ui, port, core, fake, server }
        }

        /// POST a JSON body as the window does, or as an agent; the status and the JSON reply.
        async fn post(&self, path: &str, body: &Value, agent: bool) -> (u16, Value) {
            self.ask("POST", path, &body.to_string(), agent).await
        }

        async fn get(&self, path: &str, agent: bool) -> (u16, Value) {
            self.ask("GET", path, "", agent).await
        }

        async fn ask(&self, method: &str, path: &str, body: &str, agent: bool) -> (u16, Value) {
            if agent {
                let headers = format!("Host: 127.0.0.1:{}\r\n{CLIENT_HEADER}: 1\r\n{AGENT_HEADER}: 1\r\n", self.port);
                let (code, text) = self.http(method, path, &headers, body).await;
                return (code, serde_json::from_str(&text).unwrap_or(Value::Null));
            }
            let req = Request::builder().method(method).uri(format!("portkeep://localhost{path}")).body(body.as_bytes().to_vec());
            let res = self.ui.answer(req.unwrap()).await;
            (res.status().as_u16(), serde_json::from_slice(res.body()).unwrap_or(Value::Null))
        }

        /// A request to the loopback port, with these header lines; the status and the reply's body.
        async fn http(&self, method: &str, path: &str, headers: &str, body: &str) -> (u16, String) {
            let req = format!("{method} {path} HTTP/1.1\r\n{headers}Content-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len());
            let mut s = tokio::net::TcpStream::connect(("127.0.0.1", self.port)).await.unwrap();
            s.write_all(req.as_bytes()).await.unwrap();
            let mut reply = String::new();
            s.read_to_string(&mut reply).await.unwrap();
            (reply[9..12].parse().unwrap(), reply.split_once("\r\n\r\n").unwrap().1.to_string())
        }
    }

    impl Drop for Api {
        fn drop(&mut self) {
            self.server.abort();
            // Leave no process behind, whatever the test did.
            for pid in self.core.managed_pids() {
                crate::proc::signal_group(pid, true);
            }
        }
    }

    /// A folder with a config file, removed when dropped.
    struct Scratch {
        top: std::path::PathBuf,
    }

    impl Scratch {
        fn new(test: &str, files: &[(&str, &str)]) -> Scratch {
            let top = std::env::temp_dir().join(format!("pk-api-{}-{test}", std::process::id()));
            let _ = std::fs::remove_dir_all(&top);
            std::fs::create_dir_all(&top).unwrap();
            for (name, text) in files {
                std::fs::write(top.join(name), text).unwrap();
            }
            Scratch { top: top.canonicalize().unwrap() }
        }

        fn main(&self) -> std::path::PathBuf {
            self.top.join("config.toml")
        }

        fn read(&self, name: &str) -> String {
            std::fs::read_to_string(self.top.join(name)).unwrap()
        }

        async fn api(&self) -> Api {
            Api::start(Core::new(Config::load(&self.main()).unwrap())).await
        }
    }

    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.top);
        }
    }

    fn lines(r: &Value) -> Vec<String> {
        r["results"].as_array().unwrap().iter().map(|x| x["line"].as_str().unwrap().to_string()).collect()
    }

    /// A project with two services, and a config file that does not exist yet.
    struct Project {
        top: std::path::PathBuf,
    }

    impl Project {
        fn new(test: &str) -> Project {
            let top = std::env::temp_dir().join(format!("pk-api-{}-{test}", std::process::id()));
            let _ = std::fs::remove_dir_all(&top);
            std::fs::create_dir_all(top.join("shop/web")).unwrap();
            std::fs::write(top.join("shop/manage.py"), "").unwrap();
            std::fs::write(top.join("shop/web/package.json"), r#"{"scripts": {"dev": "vite"}}"#).unwrap();
            Project { top: top.canonicalize().unwrap() }
        }

        fn path(&self) -> String {
            self.top.join("shop").display().to_string()
        }

        fn core(&self) -> Arc<Core> {
            Core::new(Config::empty(&self.top.join("config.toml")))
        }
    }

    impl Drop for Project {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.top);
        }
    }

    #[tokio::test]
    async fn agents_cannot_use_what_is_the_users_alone() {
        let main = "[services.web]\ncmd = \"sleep 30\"\n";
        let sc = Scratch::new("agents-only", &[("config.toml", main)]);
        let api = sc.api().await;
        for path in ["/api/restore", "/api/start-all", "/api/stop-all"] {
            let (code, r) = api.post(path, &json!({}), true).await;
            assert_eq!(code, 403, "{path}: {r}");
            assert!(r["error"].as_str().unwrap().ends_with("is not available to agents"), "{path}: {r}");
        }
        assert!(api.core.managed_pids().is_empty(), "nothing started");
    }

    /// There is no web app: the page and what only it needs are not on the port, for anyone.
    #[tokio::test]
    async fn the_page_and_its_requests_are_the_windows_alone() {
        let main = "[services.web]\ncmd = \"sleep 30\"\n\n[groups]\ng = [\"web\"]\n";
        let sc = Scratch::new("window-only", &[("config.toml", main)]);
        let api = sc.api().await;
        let browser = format!("Host: 127.0.0.1:{}\r\n{CLIENT_HEADER}: 1\r\n", api.port);
        let names = json!({ "names": ["web"] });
        for (path, body) in [
            ("/api/pick-folders", json!({})),
            ("/api/open-config", json!({})),
            ("/api/restore/dismiss", json!({})),
            ("/api/discover", json!({ "folders": [sc.top.display().to_string()] })),
            ("/api/discover/save", json!({ "services": [{ "name": "web", "fingerprint": "x" }] })),
            ("/api/start-many", names.clone()),
            ("/api/stop-many", names.clone()),
            ("/api/favourite/web", json!({ "on": true })),
            ("/api/group/save", json!({ "name": "h", "members": ["web"] })),
            ("/api/group/delete", json!({ "name": "g" })),
            ("/api/service/web", json!({ "cmd": "rm -rf ~" })),
        ] {
            assert_eq!(api.http("POST", path, &browser, &body.to_string()).await.0, 404, "{path}");
        }
        for path in ["/", "/index.html", "/api/service/web"] {
            assert_eq!(api.http("GET", path, &browser, "").await.0, 404, "{path}");
        }
        assert_eq!(sc.read("config.toml"), main, "nothing written");
        assert!(api.core.managed_pids().is_empty(), "nothing started");
        assert!(api.fake.opened() == 0 && api.fake.revealed.lock().unwrap().is_empty(), "nothing opened");
        assert_eq!(api.get("/api/status", false).await.1["favourites"], json!([]));

        // The CLI's part is there, and still refuses other sites.
        assert_eq!(api.http("GET", "/api/status", &browser, "").await.0, 200);
        assert_eq!(api.http("GET", "/api/status", "Host: evil.example\r\n", "").await.0, 403);
        assert_eq!(api.http("GET", "/api/status", &format!("{browser}Origin: https://evil.example\r\n"), "").await.0, 403);
        assert_eq!(api.http("POST", "/api/stop-all", &format!("Host: 127.0.0.1:{}\r\n", api.port), "").await.0, 403);

        let page = Request::builder().uri("portkeep://localhost/").body(vec![]).unwrap();
        let page = api.ui.answer(page).await;
        assert_eq!(page.status(), StatusCode::OK);
        assert_eq!(page.body().as_slice(), INDEX_HTML.as_bytes());
    }

    #[tokio::test]
    async fn several_start_in_dependency_order_and_a_failure_skips_only_its_dependents() {
        let main = "[services.bad]\ncmd = \"exit 1\"\n\n[services.needs-bad]\ncmd = \"sleep 30\"\nneeds = [\"bad\"]\n\n\
                    [services.a]\ncmd = \"sleep 30\"\n\n[services.b]\ncmd = \"sleep 30\"\nneeds = [\"a\"]\n";
        let sc = Scratch::new("many", &[("config.toml", main)]);
        let api = sc.api().await;
        let (code, r) = api.post("/api/start-many", &json!({ "names": ["needs-bad", "b"] }), false).await;
        assert_eq!(code, 200, "{r}");
        let l = lines(&r);
        let at = |prefix: &str| l.iter().position(|x| x.starts_with(prefix)).unwrap_or_else(|| panic!("no {prefix} in {l:?}"));
        assert!(l[at("failed bad:")].contains("exited"), "{l:?}");
        assert_eq!(l[at("failed needs-bad")], "failed needs-bad: not started: bad failed");
        assert!(at("ok a") < at("ok b"), "{l:?}");
        assert_eq!(r["ok"], false);
        assert_eq!(api.core.state("a"), crate::core::State::Running);

        // Stopping b leaves a, which it needed, running.
        let (_, r) = api.post("/api/stop-many", &json!({ "names": ["b"] }), false).await;
        assert_eq!(lines(&r).len(), 1, "{r}");
        assert_eq!(api.core.state("a"), crate::core::State::Running);
        let (code, r) = api.post("/api/start-many", &json!({ "names": ["nope"] }), false).await;
        assert_eq!((code, r["error"].as_str()), (404, Some("unknown service or group 'nope'")));

        // Start all and stop all.
        let (_, r) = api.post("/api/start-all", &json!({}), false).await;
        let l = lines(&r);
        assert!(l.iter().any(|x| x.starts_with("ok b")) && l.iter().any(|x| x.starts_with("failed needs-bad")), "{l:?}");
        let (code, _) = api.post("/api/stop-all", &json!({}), false).await;
        assert_eq!(code, 200);
        for n in ["a", "b", "needs-bad"] {
            assert_eq!(api.core.state(n), crate::core::State::Stopped, "{n}");
        }
    }

    #[tokio::test]
    async fn favourites_are_the_users_and_not_in_the_config() {
        let main = "[services.web]\ncmd = \"sleep 30\"\n";
        let sc = Scratch::new("favourites", &[("config.toml", main)]);
        let api = sc.api().await;
        assert_eq!(api.post("/api/favourite/web", &json!({ "on": true }), false).await.0, 200);
        assert_eq!(api.get("/api/status", false).await.1["favourites"], json!(["web"]));
        assert_eq!(api.get("/api/status", true).await.1["favourites"], json!([]));
        assert_eq!(api.post("/api/favourite/nope", &json!({ "on": true }), false).await.0, 404);
        assert_eq!(api.post("/api/favourite/web", &json!({ "on": false }), false).await.0, 200);
        assert_eq!(api.get("/api/status", false).await.1["favourites"], json!([]));
        assert_eq!(sc.read("config.toml"), main);
    }

    #[tokio::test]
    async fn groups_change_in_the_file_that_defines_them() {
        let main = "include = [\"proj.toml\"]\n\n# mine\n[services.a]\ncmd = \"sleep 30\"\n\n[services.b]\ncmd = \"sleep 30\"\n";
        let proj = "[services.c]\ncmd = \"sleep 30\"\n\n[groups]\np = [\"c\"]  # the project\n";
        let sc = Scratch::new("groups", &[("config.toml", main), ("proj.toml", proj)]);
        let api = sc.api().await;
        let save = |name: &str, old: Option<&str>, members: &[&str]| json!({ "name": name, "old": old, "members": members });

        let (code, r) = api.post("/api/group/save", &save("g", None, &["a", "b"]), false).await;
        assert_eq!(code, 200, "{r}");
        assert_eq!(sc.read("config.toml"), format!("{main}\n[groups]\ng = [\"a\", \"b\"]\n"));
        assert_eq!(sc.read("proj.toml"), proj, "a new group goes in the main config");
        assert_eq!(api.core.config().groups["g"], ["a", "b"], "reloaded");

        // Renamed and changed where it is defined, comment kept.
        let (code, r) = api.post("/api/group/save", &save("p2", Some("p"), &["c", "a"]), false).await;
        assert_eq!(code, 200, "{r}");
        assert_eq!(sc.read("proj.toml"), "[services.c]\ncmd = \"sleep 30\"\n\n[groups]\np2 = [\"c\", \"a\"]  # the project\n");

        for (body, why) in [
            (save("a", None, &["b"]), "already a service or group named 'a'"),
            (save("h", None, &["nope"]), "unknown service 'nope'"),
            (save("Bad Name", None, &["a"]), "group name 'Bad Name'"),
            (save("h", None, &[]), "at least one service"),
            (save("h", Some("nope"), &["a"]), "unknown group 'nope'"),
        ] {
            let (code, r) = api.post("/api/group/save", &body, false).await;
            assert_eq!(code, 422, "{r}");
            assert!(r["error"].as_str().unwrap().contains(why), "{r}");
        }

        let (code, r) = api.post("/api/group/delete", &json!({ "name": "g" }), false).await;
        assert_eq!(code, 200, "{r}");
        assert_eq!(sc.read("config.toml"), main, "an empty [groups] goes too");
        assert_eq!(api.core.config().groups.keys().collect::<Vec<_>>(), ["p2"]);
    }

    #[tokio::test]
    async fn a_service_is_edited_in_its_own_file_and_a_running_one_keeps_running() {
        let main = "include = [\"proj.toml\"]\n\n[services.db]\ntype = \"docker\"\ncontainer = \"x\"\n";
        let proj = "# the web app\n[services.web]\ncmd = \"sleep 30\"  # check: a guess\nkeep_alive = false # mine\n";
        let sc = Scratch::new("edit", &[("config.toml", main), ("proj.toml", proj)]);
        let api = sc.api().await;

        let (code, r) = api.get("/api/service/web", false).await;
        assert_eq!(code, 200, "{r}");
        assert_eq!((r["service"]["fields"]["cmd"].as_str(), r["service"]["editable"].as_bool()), (Some("sleep 30"), Some(true)));
        assert!(r["service"]["file"].as_str().unwrap().ends_with("proj.toml"));
        let (_, r) = api.get("/api/service/db", false).await;
        assert_eq!(r["service"]["editable"], false);
        assert!(r["service"]["note"].as_str().unwrap().contains("edited in"));

        assert_eq!(api.post("/api/start/web", &json!({}), false).await.0, 200);
        let edit = json!({ "cmd": "sleep 31", "dir": "", "port": null, "env": { "MODE": "dev" } });
        let (code, r) = api.post("/api/service/web", &edit, false).await;
        assert_eq!(code, 200, "{r}");
        assert_eq!(r["saved"]["running"], true, "{r}");
        assert_eq!(sc.read("proj.toml"), "# the web app\n[services.web]\ncmd = \"sleep 31\"\nkeep_alive = false # mine\nenv = { MODE = \"dev\" }\n");
        assert_eq!(sc.read("config.toml"), main);
        let cfg = api.core.config();
        assert_eq!((cfg.services["web"].cmd.as_deref(), cfg.services["web"].env.get("MODE").map(String::as_str)), (Some("sleep 31"), Some("dev")));
        assert_eq!(api.core.state("web"), crate::core::State::Running, "applies on the next start");

        for (body, why) in [
            (json!({ "cmd": " " }), "cmd cannot be empty"),
            (json!({ "cmd": "x", "env": { "A-B": "1" } }), "not a valid environment variable name"),
        ] {
            let (code, r) = api.post("/api/service/web", &body, false).await;
            assert_eq!(code, 422, "{r}");
            assert!(r["error"].as_str().unwrap().contains(why), "{r}");
        }
        let (code, r) = api.post("/api/service/db", &json!({ "cmd": "x" }), false).await;
        assert_eq!(code, 422, "{r}");
        assert!(r["error"].as_str().unwrap().contains("only process services"));
        assert_eq!(api.post("/api/service/nope", &json!({ "cmd": "x" }), false).await.0, 422);
        api.post("/api/stop/web", &json!({}), false).await;
    }

    #[tokio::test]
    async fn discover_finds_projects_in_the_configured_folders_and_adopts_only_what_it_shows() {
        let pr = Project::new("discover");
        std::fs::write(pr.top.join("config.toml"), format!("[settings]\ndiscover_roots = [{:?}]\n", pr.top.display().to_string())).unwrap();
        let api = Api::start(Core::new(Config::load(&pr.top.join("config.toml")).unwrap())).await;
        let (code, r) = api.post("/api/discover", &json!({}), false).await;
        assert_eq!(code, 200, "{r}");
        let roots: Vec<&str> = r["projects"]["projects"].as_array().unwrap().iter().map(|p| p["root"].as_str().unwrap()).collect();
        assert_eq!(roots.len(), 1, "{roots:?}");
        assert!(roots[0].ends_with("/shop"));
        assert!(r["running"]["items"].is_array());

        // Several projects at once, two of them on the same port: one change, each one
        // checked as it was shown.
        for dir in ["alpha", "beta", "x/web", "y/web"] {
            std::fs::create_dir_all(pr.top.join(dir)).unwrap();
            std::fs::write(pr.top.join(dir).join("package.json"), r#"{"scripts": {"dev": "vite"}}"#).unwrap();
        }
        let (_, r) = api.post("/api/discover", &json!({}), false).await;
        let shown = r["projects"]["projects"].as_array().unwrap().clone();
        let choice = |end: &str| {
            let p = shown.iter().find(|p| p["root"].as_str().unwrap().ends_with(end)).unwrap();
            let names: Vec<&str> = p["services"].as_array().unwrap().iter().map(|f| f["name"].as_str().unwrap()).collect();
            json!({ "path": p["root"], "services": names, "fingerprint": p["fingerprint"], "with_parent": p["with_parent"], "avoid": p["avoid"] })
        };
        let all = json!({ "projects": [choice("/alpha"), choice("/beta"), choice("/x/web"), choice("/y/web")] });
        let (code, r) = api.post("/api/discover/save", &all, false).await;
        assert_eq!(code, 200, "{r}");
        assert_eq!(r["saved"].as_array().unwrap().len(), 4, "{r}");
        // Two folders named `web`: each service is named after its parent folder too.
        assert_eq!(api.core.config().services.keys().collect::<Vec<_>>(), ["alpha", "beta", "x-web", "y-web"]);
        let (code, r) = api.post("/api/discover/save", &json!({ "services": [{ "name": "ghost", "fingerprint": "x" }] }), false).await;
        assert_eq!(code, 409, "{r}");
        assert!(r["error"].as_str().unwrap().contains("no longer running"));
        assert!(!pr.top.join("shop/portkeep.toml").exists());
    }

    #[tokio::test]
    async fn services_of_folders_the_user_selects_are_added_as_shown_and_loaded() {
        let pr = Project::new("folders");
        let api = Api::start(pr.core()).await;
        // Relative paths depend on where PortKeep runs: refused, like what is no folder.
        for (path, why) in [("shop", "'shop': give the folder's full path, or start it with ~"), ("/nope/x", "/nope/x is not a folder")] {
            let (code, r) = api.post("/api/discover", &json!({ "folders": [pr.path(), path] }), false).await;
            assert_eq!((code, r["error"].as_str()), (400, Some(why)));
        }
        let look = json!({ "folders": [pr.path()] });
        let (code, r) = api.post("/api/discover", &look, false).await;
        assert_eq!(code, 200, "{r}");
        assert_eq!(r["running"], json!({ "items": [], "notes": [] }), "only the folders were asked about");
        let shown = &r["projects"]["projects"][0];
        let services: Vec<Value> = shown["services"].as_array().unwrap().iter().map(|f| json!([f["name"], f["app"], f["selected"]])).collect();
        assert_eq!(services, [json!(["shop-django", "Django", true]), json!(["shop-web", "Vite", true])]);
        assert!(!pr.top.join("config.toml").exists(), "looking writes nothing");

        let fingerprint = shown["fingerprint"].as_str().unwrap().to_string();
        let save = |services: &[&str], fingerprint: &str| {
            json!({ "projects": [{ "path": pr.path(), "services": services, "fingerprint": fingerprint }] })
        };
        // Only what was found can be added, and only as the user saw it.
        let (code, r) = api.post("/api/discover/save", &save(&["shop-django", "rm-rf"], &fingerprint), false).await;
        assert_eq!(code, 422, "{r}");
        assert!(r["error"].as_str().unwrap().contains("not among the services found"));
        let (code, r) = api.post("/api/discover/save", &save(&["shop-django"], "0000"), false).await;
        assert_eq!(code, 409, "{r}");
        assert!(!pr.top.join("config.toml").exists());

        let (code, r) = api.post("/api/discover/save", &save(&["shop-web"], &fingerprint), false).await;
        assert_eq!(code, 200, "{r}");
        assert_eq!(r["saved"][0]["added"], json!(["shop-web"]));
        // Reloaded: the running core knows the service without a restart.
        let cfg = api.core.config();
        assert_eq!(cfg.services.keys().collect::<Vec<_>>(), ["shop-web"]);
        assert_eq!(cfg.services["shop-web"].dir, pr.top.join("shop/web"));
        let text = std::fs::read_to_string(pr.top.join("config.toml")).unwrap();
        // A new config: its opening comment is not about the first project added.
        let label = "# shop/web: Vite, from web/package.json scripts.dev\n[services.shop-web]\n";
        assert!(text.starts_with(&format!("{}\n{label}", crate::config_edit::HEADER)), "{text}");
        assert!(!pr.top.join("shop/portkeep.toml").exists());

        // Looked at again: shop-web is configured, the fingerprint has changed.
        let (_, r) = api.post("/api/discover", &look, false).await;
        let shown = &r["projects"]["projects"][0];
        assert_eq!(shown["services"][1]["existing"], "shop-web");
        assert_ne!(shown["fingerprint"].as_str().unwrap(), fingerprint);

        // A folder is taken by its exact name.
        let odd = pr.top.join(" blog ");
        std::fs::create_dir_all(&odd).unwrap();
        std::fs::write(odd.join("manage.py"), "").unwrap();
        let (code, r) = api.post("/api/discover", &json!({ "folders": [odd] }), false).await;
        assert_eq!(code, 200, "{r}");
        let p = &r["projects"]["projects"][0];
        let blog = json!({ "projects": [{ "path": p["root"], "services": ["blog"], "fingerprint": p["fingerprint"] }] });
        let (code, r) = api.post("/api/discover/save", &blog, false).await;
        assert_eq!(code, 200, "{r}");
        assert_eq!(api.core.config().services["blog"].dir, odd);
    }

    #[tokio::test]
    async fn the_folder_dialog_opens_once_and_outlives_the_requests_that_wait_for_it() {
        let sc = Scratch::new("pick", &[("config.toml", "")]);
        let api = sc.api().await;
        let (click, again) = (json!({}), json!({ "again": true }));
        let open = json!({ "ok": true, "open": true });
        let folders = |f: &[&str]| json!({ "ok": true, "folders": f });

        let pick = api.fake.next_dialog();
        assert_eq!(api.post("/api/pick-folders", &click, false).await.1, open);
        assert_eq!(api.post("/api/pick-folders", &again, false).await.1, open);
        // A page loaded meanwhile joins the same dialog.
        assert_eq!(api.post("/api/pick-folders", &click, false).await.1, open);
        assert_eq!(api.fake.opened(), 1);
        pick.send(vec!["/a b/shop".into(), "/c".into()]).unwrap();
        assert_eq!(api.post("/api/pick-folders", &again, false).await.1, folders(&["/a b/shop", "/c"]));
        assert_eq!(api.post("/api/pick-folders", &again, false).await.1, folders(&[]), "read once");

        // Answered after its page went away: the next click opens a new one.
        let pick = api.fake.next_dialog();
        assert_eq!(api.post("/api/pick-folders", &click, false).await.1, open);
        pick.send(vec!["/old".into()]).unwrap();
        tokio::time::sleep(Duration::from_millis(50)).await;
        api.fake.next_dialog().send(vec![]).unwrap();
        assert_eq!(api.post("/api/pick-folders", &click, false).await.1, folders(&[]), "cancelled");
        assert_eq!(api.fake.opened(), 3);

        // No dialog here: the page says why.
        let (code, r) = api.post("/api/pick-folders", &click, false).await;
        assert_eq!((code, r["error"].as_str()), (501, Some("there is no folder dialog here")));
    }

    #[tokio::test]
    async fn open_config_shows_the_file_and_makes_one_only_when_there_is_none() {
        let pr = Project::new("open-config");
        let api = Api::start(pr.core()).await;
        let main = pr.top.join("config.toml");
        assert_eq!(api.post("/api/open-config", &json!({}), false).await, (200, json!({ "ok": true })));
        let made = std::fs::read_to_string(&main).unwrap();
        assert!(made.starts_with("# PortKeep's config"), "{made}");
        assert!(Config::load(&main).unwrap().services.is_empty(), "the example is a comment");
        std::fs::write(&main, "# mine\n").unwrap();
        assert_eq!(api.post("/api/open-config", &json!({}), false).await.0, 200);
        assert_eq!(std::fs::read_to_string(&main).unwrap(), "# mine\n");
        // One with an error is opened too: that is where to fix it.
        std::fs::write(&main, "oops = = 1\n").unwrap();
        assert_eq!(api.post("/api/open-config", &json!({}), false).await.0, 200);
        assert_eq!(*api.fake.revealed.lock().unwrap(), [main.clone(), main.clone(), main]);
    }
}
