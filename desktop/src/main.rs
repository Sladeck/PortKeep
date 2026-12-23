//! PortKeep desktop app: the core, its page in a native window, and a
//! tray menu. Closing the window keeps it running in the tray; Quit stops
//! every service it started, like Ctrl-C on `portkeep serve`.
//!
//! Given any command but `serve` (`status`, `start`, `mcp`…), the binary is the
//! CLI and MCP server instead, exactly like `portkeep`.

// No console window on Windows. That also hides CLI output there: use `portkeep.exe`.
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

/// Print without panicking when the terminal is gone (after SIGHUP, `eprintln!` would).
macro_rules! say {
    ($($t:tt)*) => {{
        use std::io::Write;
        let _ = writeln!(std::io::stderr(), $($t)*);
    }};
}

#[cfg(target_os = "macos")]
mod login_path;
mod tray;
mod update;
mod window;

use portkeep::{Appearance, Caller, OpResult, Picked, Server, System, Ui};
use std::path::Path;
use std::process::ExitCode;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use tauri::http::{Request, Response, StatusCode};
use tauri::webview::NewWindowResponse;
use tauri::{AppHandle, LogicalSize, Manager, RunEvent, Url, WebviewUrl, WebviewWindowBuilder, WindowEvent};
use tauri_plugin_dialog::{DialogExt, MessageDialogKind};

const WINDOW: &str = "main";
/// The window's page and its requests: `portkeep://localhost/…`, answered in this process.
/// The scheme exists only in this window, not in a browser.
const SCHEME: &str = "portkeep";
/// Given by Launch at login: start in the tray, without the window.
const HIDDEN: &str = "--hidden";
/// Id of the app menu's Settings item.
#[cfg(target_os = "macos")]
const SETTINGS: &str = "settings";

fn main() -> ExitCode {
    let argv: Vec<String> = std::env::args().skip(1).collect();
    let (rest, hidden) = app_args(&argv);
    let args = match portkeep::parse(rest.clone()) {
        Ok(args) => args,
        Err(code) => return code,
    };
    if args.command != "serve" {
        if hidden {
            // An option of the app only: refuse it as `portkeep` would.
            return portkeep::parse(argv).err().unwrap_or(ExitCode::from(2));
        }
        return match tokio::runtime::Runtime::new() {
            Ok(rt) => rt.block_on(portkeep::run(args)),
            Err(e) => {
                say!("error: {e}");
                ExitCode::FAILURE
            }
        };
    }
    #[cfg(target_os = "macos")]
    let args = {
        login_path::apply();
        // PORTKEEP_CONFIG may come from the login shell: resolve the default config again.
        match portkeep::parse(rest) {
            Ok(args) => args,
            Err(code) => return code,
        }
    };
    let rt = match tokio::runtime::Runtime::new() {
        Ok(rt) => rt,
        Err(e) => {
            say!("error: {e}");
            return ExitCode::FAILURE;
        }
    };
    // Tauri, the core and the API share this runtime.
    tauri::async_runtime::set(rt.handle().clone());
    run_app(&args.config, args.port, hidden)
}

/// Take out what only the app reads, from the front only, so that a CLI
/// argument is never touched: the `-psn_…` that older macOS versions pass to
/// apps opened from Finder, then `--hidden`.
fn app_args(argv: &[String]) -> (Vec<String>, bool) {
    let mut rest = argv;
    if rest.first().is_some_and(|a| a.starts_with("-psn_")) {
        rest = &rest[1..];
    }
    let hidden = rest.first().is_some_and(|a| a == HIDDEN);
    if hidden {
        rest = &rest[1..];
    }
    (rest.to_vec(), hidden)
}

/// This config (and port) again, wherever the app is started from.
fn same_args(config: &Path, port: Option<u16>) -> Vec<String> {
    let mut args = vec!["--config".into(), config.display().to_string()];
    if let Some(port) = port {
        args.extend(["--port".into(), port.to_string()]);
    }
    args
}

/// What Launch at login runs: this binary, in the tray, with this config (and port).
fn login_args(config: &Path, port: Option<u16>) -> Vec<String> {
    [vec![HIDDEN.to_string()], same_args(config, port)].concat()
}

/// What the event loop, the menus, the tray and the signal task share.
pub struct Shared {
    /// The core and its API, once started.
    server: OnceLock<Server>,
    /// What answers the window, once the core has started.
    ui: OnceLock<Ui>,
    updates: update::Updates,
    sizes: window::Sizes,
    /// What the window's theme is set to.
    appearance: Mutex<Appearance>,
    /// A quit has begun: later ones are ignored and the tray stops updating.
    pub quitting: AtomicBool,
    /// Services are stopped: the app may exit now.
    done: AtomicBool,
    /// Open the app again once this one has ended: an update was installed.
    reopen: AtomicBool,
    /// Held while services stop, so that a second shutdown waits for the first.
    stopping: tokio::sync::Mutex<()>,
    pub tray: Mutex<Option<tray::Items>>,
}

impl Shared {
    async fn stop_services(&self) {
        let _one_at_a_time = self.stopping.lock().await;
        if self.done.load(Ordering::SeqCst) {
            return;
        }
        if let Some(server) = self.server.get() {
            server.shutdown().await;
        }
        self.done.store(true, Ordering::SeqCst);
    }
}

fn run_app(config: &Path, port: Option<u16>, hidden: bool) -> ExitCode {
    let context = tauri::generate_context!();
    let updates = context.config().plugins.0.contains_key("updater");
    let shared = Arc::new(Shared {
        server: OnceLock::new(),
        ui: OnceLock::new(),
        updates: update::Updates::new(updates),
        sizes: window::Sizes::new(),
        appearance: Mutex::default(),
        quitting: AtomicBool::new(false),
        done: AtomicBool::new(false),
        reopen: AtomicBool::new(false),
        stopping: tokio::sync::Mutex::new(()),
        tray: Mutex::new(None),
    });
    let builder = tauri::Builder::default()
        // First: a second launch hands its arguments to this one and exits
        // before any other setup runs, so no second core ever starts.
        .plugin(tauri_plugin_single_instance::init({
            let shared = shared.clone();
            move |app, argv, _cwd| {
                // `argv[0]` is the program. Other options are ignored: this app keeps its config.
                if !app_args(argv.get(1..).unwrap_or_default()).1 {
                    show_window(app, &shared);
                }
            }
        }))
        // Off until the user turns it on, in the tray's menu or in Settings.
        .plugin(tauri_plugin_autostart::Builder::new().args(login_args(config, port)).build())
        .plugin(tauri_plugin_dialog::init())
        .register_asynchronous_uri_scheme_protocol(SCHEME, {
            let shared = shared.clone();
            move |ctx, req, responder| {
                let (app, shared) = (ctx.app_handle().clone(), shared.clone());
                tauri::async_runtime::spawn(async move { responder.respond(answer(&app, &shared, req).await) });
            }
        })
        .on_menu_event({
            let shared = shared.clone();
            move |app, event| on_menu(app, &shared, event.id().as_ref())
        })
        .on_window_event(|window, event| {
            if let WindowEvent::CloseRequested { api, .. } = event {
                // Closing the window keeps PortKeep running in the tray.
                api.prevent_close();
                let _ = window.hide();
            }
        })
        .setup({
            let (shared, config) = (shared.clone(), config.to_path_buf());
            move |app| {
                start(app.handle(), &shared, &config, port, hidden);
                Ok(())
            }
        });
    #[cfg(target_os = "macos")]
    let builder = builder.menu(app_menu);
    let builder = if updates { builder.plugin(tauri_plugin_updater::Builder::new().build()) } else { builder };
    let app = match builder.build(context) {
        Ok(app) => app,
        Err(e) => {
            say!("error: {e}");
            return ExitCode::FAILURE;
        }
    };
    let reopen_args = same_args(config, port);
    app.run(move |app, event| match event {
        // Quit from the tray or app menu, a signal, or `exit()`: stop services first.
        RunEvent::ExitRequested { api, .. } if !shared.done.load(Ordering::SeqCst) => {
            api.prevent_exit();
            quit(app, &shared);
        }
        // Quit from the Dock, logout and shutdown end the app without asking
        // (macOS `terminate:`). Nothing can delay that, so stop services here.
        RunEvent::Exit if !shared.done.load(Ordering::SeqCst) => {
            shared.quitting.store(true, Ordering::SeqCst);
            say!("stopping services…");
            tauri::async_runtime::block_on(shared.stop_services());
        }
        RunEvent::Exit if shared.reopen.load(Ordering::SeqCst) => {
            // Lets go of the single-instance lock, or the new app would hand over to this one.
            app.cleanup_before_exit();
            let mut env = app.env();
            // Not the arguments given: they may hide the window, or name the config from
            // the folder this app was started in.
            env.args_os.truncate(1);
            env.args_os.extend(reopen_args.iter().map(Into::into));
            #[cfg(target_os = "macos")]
            reopen_in_front(&env);
            tauri::process::restart(&env);
        }
        #[cfg(target_os = "macos")]
        RunEvent::Reopen { .. } => show_window(app, &shared),
        _ => {}
    });
    ExitCode::SUCCESS
}

/// Start the core, then the window, the tray and the signal handler. On failure,
/// say why in a dialog and exit.
fn start(app: &AppHandle, shared: &Arc<Shared>, config: &Path, port: Option<u16>, hidden: bool) {
    let server = match tauri::async_runtime::block_on(Server::start(config, port)) {
        Ok(server) => server,
        Err(e) => return startup_failed(app, shared, e),
    };
    let core = server.core.clone();
    let _ = shared.ui.set(server.ui(Arc::new(Native { app: app.clone() })));
    let (size, appearance) = (shared.sizes.first(server.state_file("compact")), core.config().settings.appearance);
    *shared.appearance.lock().unwrap() = appearance;
    let _ = shared.server.set(server);
    if let Err(e) = open_window(app, size, appearance, !hidden) {
        tauri::async_runtime::block_on(shared.stop_services());
        return startup_failed(app, shared, format!("cannot open the window: {e}"));
    }
    if let Err(e) = tray::create(app, shared, core) {
        say!("note: no tray icon: {e}");
    }
    watch_signals(app.clone(), shared.clone());
    update::watch(app.clone(), shared.clone());
}

/// Answer a request of the window's page: the core's part, and what is the app's own,
/// which is updates, Launch at login and the size of the window.
async fn answer(app: &AppHandle, shared: &Arc<Shared>, req: Request<Vec<u8>>) -> Response<Vec<u8>> {
    let on = || serde_json::from_slice::<serde_json::Value>(req.body()).is_ok_and(|b| b["on"] == true);
    let login = || serde_json::json!({ "on": tray::login_enabled(app) });
    let done = match (req.method().as_str(), req.uri().path()) {
        ("GET", "/api/update") => Ok(shared.updates.view(app)),
        ("POST", "/api/update/check") => update::check(app, shared).await.map(|()| shared.updates.view(app)),
        ("POST", "/api/update/install") => update::install(app, shared).map(|()| shared.updates.view(app)),
        ("GET", "/api/login") => Ok(login()),
        ("POST", "/api/login") => tray::set_login(app, shared, on()).map(|()| login()),
        ("POST", "/api/compact") => window::resize(app, shared, on()).await.map(|()| serde_json::json!({ "ok": true })),
        (_, path) => {
            // The page asks for the settings whenever they may have changed.
            let settings = path == "/api/settings";
            let Some(ui) = shared.ui.get() else {
                return reply(StatusCode::SERVICE_UNAVAILABLE, "PortKeep is starting".into());
            };
            let res = ui.answer(req).await;
            if settings {
                window::follow_appearance(app, shared);
            }
            return res;
        }
    };
    match done {
        Ok(view) => reply(StatusCode::OK, view),
        Err(e) => reply(StatusCode::CONFLICT, serde_json::json!({ "error": e })),
    }
}

fn reply(code: StatusCode, body: serde_json::Value) -> Response<Vec<u8>> {
    let mut res = Response::new(body.to_string().into_bytes());
    *res.status_mut() = code;
    res.headers_mut().insert("content-type", tauri::http::HeaderValue::from_static("application/json"));
    res
}

fn startup_failed(app: &AppHandle, shared: &Arc<Shared>, error: String) {
    say!("error: {error}");
    let mut text = error.clone();
    if error.contains("already running") {
        text.push_str("\n\nIf another PortKeep is running (the app, or \"portkeep serve\" in a terminal), quit it first.");
    }
    let (handle, shared) = (app.clone(), shared.clone());
    // Not `blocking_show`: this runs on the main thread, which the dialog needs.
    app.dialog().message(text).title("PortKeep could not start").kind(MessageDialogKind::Error).show(move |_| {
        shared.done.store(true, Ordering::SeqCst);
        handle.exit(1);
    });
}

fn open_window(app: &AppHandle, size: LogicalSize<f64>, appearance: Appearance, visible: bool) -> Result<(), String> {
    let url: Url = format!("{SCHEME}://localhost/").parse().map_err(|e| format!("{e}"))?;
    WebviewWindowBuilder::new(app, WINDOW, WebviewUrl::CustomProtocol(url))
        .title("PortKeep")
        .inner_size(size.width, size.height)
        .min_inner_size(window::SMALLEST.width, window::SMALLEST.height)
        .theme(window::theme(appearance))
        .visible(visible)
        // The window shows only PortKeep's own UI; other links open in the browser.
        .on_navigation(|u| {
            if is_ui(u) {
                return true;
            }
            open_in_browser(u);
            false
        })
        // The UI's port links use target=_blank.
        .on_new_window(|u, _| {
            open_in_browser(&u);
            NewWindowResponse::Deny
        })
        .build()
        .map(drop)
        .map_err(|e| e.to_string())
}

/// On Windows, web views have custom schemes as `http://portkeep.localhost/`.
fn is_ui(url: &Url) -> bool {
    url.scheme() == SCHEME || (cfg!(windows) && url.host_str() == Some("portkeep.localhost"))
}

fn open_in_browser(url: &Url) {
    if !matches!(url.scheme(), "http" | "https") {
        return;
    }
    if let Err(e) = tauri_plugin_opener::open_url(url.as_str(), None::<&str>) {
        say!("cannot open {url}: {e}");
    }
}

fn show_window(app: &AppHandle, shared: &Shared) {
    if shared.quitting.load(Ordering::SeqCst) {
        return;
    }
    if let Some(window) = app.get_webview_window(WINDOW) {
        let _ = window.unminimize();
        let _ = window.show();
        let _ = window.set_focus();
    }
}

/// What the window's page asks of this computer, done natively.
struct Native {
    app: AppHandle,
}

impl System for Native {
    fn pick_folders(&self) -> Picked {
        let mut dialog = self.app.dialog().file().set_title("Select the folders of your projects");
        if let Some(window) = self.app.get_webview_window(WINDOW) {
            dialog = dialog.set_parent(&window);
        }
        let (answer, picked) = tokio::sync::oneshot::channel();
        dialog.pick_folders(move |folders| {
            let _ = answer.send(folders);
        });
        Box::pin(async move {
            let folders = picked.await.map_err(|_| "the folder dialog closed without an answer")?;
            folders.unwrap_or_default().into_iter().map(|f| f.into_path().map_err(|e| e.to_string())).collect()
        })
    }

    fn reveal(&self, file: &Path) -> Result<(), String> {
        tauri_plugin_opener::reveal_item_in_dir(file).map_err(|e| format!("cannot open the folder of {}: {e}", file.display()))
    }
}

/// Settings, from the app menu.
#[cfg(target_os = "macos")]
fn show_settings(app: &AppHandle, shared: &Shared) {
    show_window(app, shared);
    if let Some(window) = app.get_webview_window(WINDOW)
        && let Err(e) = window.eval("openSettings()")
    {
        say!("cannot open the settings: {e}");
    }
}

fn on_menu(app: &AppHandle, shared: &Arc<Shared>, id: &str) {
    let core = shared.server.get().map(|s| s.core.clone());
    match id {
        tray::OPEN => show_window(app, shared),
        tray::QUIT => quit(app, shared),
        tray::LOGIN => {
            if let Err(e) = tray::set_login(app, shared, !tray::login_enabled(app)) {
                say!("launch at login: {e}");
            }
        }
        #[cfg(target_os = "macos")]
        SETTINGS => show_settings(app, shared),
        tray::STOP_ALL => {
            if let Some(core) = core {
                tauri::async_runtime::spawn(async move { report(&core.stop_all().await) });
            }
        }
        _ => {
            if let (Some(core), Some(group)) = (core, id.strip_prefix(tray::GROUP)) {
                let group = group.to_string();
                tauri::async_runtime::spawn(async move {
                    match core.start_as(&group, Caller::User).await {
                        Ok(results) => report(&results),
                        Err(e) => say!("start {group}: {e:#}"),
                    }
                });
            }
        }
    }
}

/// The result lines, as `portkeep start` prints them. Failures also show in the window.
fn report(results: &[OpResult]) {
    use std::io::Write;
    for r in results {
        let _ = writeln!(std::io::stdout(), "{}", r.line);
    }
}

/// Stop every service PortKeep started, then exit. Runs once; the window
/// hides at once and the tray says so while services stop.
fn quit(app: &AppHandle, shared: &Arc<Shared>) {
    if shared.quitting.swap(true, Ordering::SeqCst) {
        return;
    }
    if let Some(window) = app.get_webview_window(WINDOW) {
        let _ = window.hide();
    }
    let (app, shared) = (app.clone(), shared.clone());
    tauri::async_runtime::spawn(async move {
        shared.stop_services().await;
        app.exit(0);
    });
}

/// Stop every service, then end this app and open it again, for the version just installed.
/// The window stays, saying so. If a quit is under way, that version opens next time.
async fn restart(app: &AppHandle, shared: &Shared) {
    if shared.quitting.swap(true, Ordering::SeqCst) {
        return;
    }
    shared.stop_services().await;
    shared.reopen.store(true, Ordering::SeqCst);
    app.exit(0);
}

/// Open the app again through LaunchServices, as Tauri's `restart` does, which leaves it
/// behind the other apps, though: the user has just asked for it. Returns if it cannot.
#[cfg(target_os = "macos")]
fn reopen_in_front(env: &tauri::Env) {
    let Ok(exe) = tauri::process::current_binary(env) else { return };
    // PortKeep.app/Contents/MacOS/portkeep-desktop
    let Some(bundle) = exe.ancestors().nth(3).filter(|p| p.extension().is_some_and(|e| e == "app")) else { return };
    let mut open = std::process::Command::new("/usr/bin/open");
    open.arg("-n").arg(bundle).arg("--args").args(env.args_os.iter().skip(1));
    if open.stdin(std::process::Stdio::null()).status().is_ok_and(|s| s.success()) {
        std::process::exit(0);
    }
}

/// Ctrl-C, SIGTERM or SIGHUP quit like the Quit item, or join a quit already
/// under way; a second one exits at once, as with `portkeep serve`.
fn watch_signals(app: AppHandle, shared: Arc<Shared>) {
    tauri::async_runtime::spawn(async move {
        portkeep::shutdown_signal().await;
        say!("stopping services… (press Ctrl-C again to quit at once)");
        quit(&app, &shared);
        portkeep::shutdown_signal().await;
        say!("forced quit: services may still be running");
        // `exit` skips Tauri's cleanup, which would remove the single-instance socket.
        tauri_plugin_single_instance::destroy(&app);
        std::process::exit(130);
    });
}

/// The macOS app menu. Its Quit is ours: the standard item ends the app at
/// once, before services are stopped.
#[cfg(target_os = "macos")]
fn app_menu(app: &AppHandle) -> tauri::Result<tauri::menu::Menu<tauri::Wry>> {
    use tauri::menu::{AboutMetadata, Menu, MenuItem, PredefinedMenuItem as Item, Submenu};
    let about = AboutMetadata {
        name: Some(app.package_info().name.clone()),
        version: Some(app.package_info().version.to_string()),
        ..Default::default()
    };
    let settings = MenuItem::with_id(app, SETTINGS, "Settings…", true, Some("CmdOrCtrl+,"))?;
    let quit = MenuItem::with_id(app, tray::QUIT, "Quit PortKeep", true, Some("CmdOrCtrl+Q"))?;
    Menu::with_items(
        app,
        &[
            &Submenu::with_items(
                app,
                "PortKeep",
                true,
                &[
                    &Item::about(app, None, Some(about))?,
                    &Item::separator(app)?,
                    &settings,
                    &Item::separator(app)?,
                    &Item::hide(app, None)?,
                    &Item::hide_others(app, None)?,
                    &Item::show_all(app, None)?,
                    &Item::separator(app)?,
                    &quit,
                ],
            )?,
            &Submenu::with_items(
                app,
                "Edit",
                true,
                &[
                    &Item::undo(app, None)?,
                    &Item::redo(app, None)?,
                    &Item::separator(app)?,
                    &Item::cut(app, None)?,
                    &Item::copy(app, None)?,
                    &Item::paste(app, None)?,
                    &Item::select_all(app, None)?,
                ],
            )?,
            &Submenu::with_items(
                app,
                "Window",
                true,
                &[&Item::minimize(app, None)?, &Item::separator(app)?, &Item::close_window(app, None)?],
            )?,
        ],
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn strings(v: &[&str]) -> Vec<String> {
        v.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn app_args_takes_out_psn_and_hidden_from_the_front_only() {
        let (rest, hidden) = app_args(&strings(&["-psn_0_12345", "--hidden", "--config", "/a.toml"]));
        assert_eq!(rest, ["--config", "/a.toml"]);
        assert!(hidden);
        let (rest, hidden) = app_args(&strings(&["status", "--port", "17717"]));
        assert_eq!(rest, ["status", "--port", "17717"]);
        assert!(!hidden);
        // A CLI argument that happens to look like ours stays.
        let (rest, hidden) = app_args(&strings(&["logs", "x", "--grep", "--hidden"]));
        assert_eq!(rest, ["logs", "x", "--grep", "--hidden"]);
        assert!(!hidden);
    }

    #[test]
    fn only_the_apps_own_page_opens_in_the_window() {
        let ui = |u: &str| is_ui(&u.parse().unwrap());
        assert!(ui("portkeep://localhost/"));
        assert!(!ui("http://127.0.0.1:7717/"));
        assert!(!ui("https://example.com/portkeep://localhost/"));
    }

    #[test]
    fn login_args_start_hidden_with_the_same_config_and_port() {
        assert_eq!(login_args(Path::new("/c/p.toml"), None), ["--hidden", "--config", "/c/p.toml"]);
        assert_eq!(
            login_args(Path::new("/c/p.toml"), Some(17717)),
            ["--hidden", "--config", "/c/p.toml", "--port", "17717"]
        );
        // After an update: the same, with the window.
        assert_eq!(same_args(Path::new("/c/p.toml"), Some(17717)), ["--config", "/c/p.toml", "--port", "17717"]);
        // What the login item runs must parse back to the same command line.
        let args = portkeep::parse(app_args(&login_args(Path::new("/c/p.toml"), Some(17717))).0).ok().unwrap();
        assert_eq!((args.command.as_str(), args.config.as_path(), args.port), ("serve", Path::new("/c/p.toml"), Some(17717)));
    }
}
