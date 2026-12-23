//! PortKeep: the core, its API, the page of the app's window, the CLI and the MCP server.
//! `src/main.rs` (the `portkeep` binary) and the desktop app (`desktop/`) are
//! thin wrappers around [`parse`], [`run`] and [`Server`].

/// Print without panicking when the terminal is gone (after SIGHUP the tty
/// returns EIO and `eprintln!` would panic before shutdown runs).
macro_rules! say {
    ($($t:tt)*) => {{
        use std::io::Write;
        let _ = writeln!(std::io::stderr(), $($t)*);
    }};
}
macro_rules! out {
    ($($t:tt)*) => {{
        use std::io::Write;
        let _ = writeln!(std::io::stdout(), $($t)*);
    }};
}

mod api;
mod client;
mod config;
mod config_edit;
mod core;
mod detect;
mod docker;
mod health;
mod listing;
mod logs;
mod memory;
mod mcp;
mod proc;
mod service_edit;
mod session;
mod system;
mod text;

pub use api::Ui;
pub use config::Appearance;
pub use core::{Caller, Core, OpResult, Snapshot, State};
pub use system::{Picked, System};

use config::Config;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::Arc;

const USAGE: &str = "\
PortKeep: start, stop and watch your local dev servers.

Usage:
  portkeep [serve]                 Run without the app, for the CLI and AI agents; it has no window
  portkeep status [NAME]           One line per service (all, or a service or group)
  portkeep start NAME              Start a service or group and what it needs; waits until ready
  portkeep start --all             Start every service, in dependency order
  portkeep stop NAME               Stop a service or group
  portkeep stop --all              Stop every service
  portkeep restart NAME            Restart a service or group; waits until ready
  portkeep logs NAME [-n N] [--grep REGEX]
                                   Recent log lines (default 20)
  portkeep restore                 Start what was running before the last quit, reboot or crash
  portkeep detect [PATH] [--write] Propose services for a project folder (default: the current
                                   one) as TOML; --write adds them to the config
  portkeep discover                List projects in the usual folders, and dev servers and
                                   containers running outside PortKeep; adds nothing
  portkeep mcp                     MCP server on stdio, for AI agents
  portkeep check                   Validate the config and print start order

Options:
  --config PATH   Config file (default: $PORTKEEP_CONFIG or ~/.config/portkeep/config.toml)
  --port N        Core API port (default: api_port from the config, else 7717)
  --json          Raw JSON instead of text (status, start, stop, restart, logs, restore, detect,
                  discover)

Exit codes: 0 ok, 1 failed or PortKeep not running, 2 bad usage.";

const COMMANDS: &[&str] =
    &["serve", "check", "mcp", "status", "start", "stop", "restart", "logs", "restore", "detect", "discover"];

pub struct Args {
    /// `serve` when none was given.
    pub command: String,
    positional: Vec<String>,
    pub config: PathBuf,
    pub port: Option<u16>,
    json: bool,
    lines: Option<usize>,
    grep: Option<String>,
    write: bool,
    all: bool,
}

fn parse_args(argv: impl IntoIterator<Item = String>) -> Result<Args, String> {
    let mut args = Args {
        command: String::new(),
        positional: Vec::new(),
        config: config::default_config_path(),
        port: None,
        json: false,
        lines: None,
        grep: None,
        write: false,
        all: false,
    };
    let mut it = argv.into_iter();
    while let Some(a) = it.next() {
        match a.as_str() {
            "-h" | "--help" | "help" => return Err(String::new()),
            "--config" | "-c" => args.config = it.next().ok_or("--config needs a path")?.into(),
            "--port" | "-p" => {
                let v = it.next().ok_or("--port needs a number")?;
                args.port = Some(v.parse().map_err(|_| format!("invalid port '{v}'"))?);
            }
            "--json" => args.json = true,
            "--lines" | "-n" => {
                let v = it.next().ok_or("--lines needs a number")?;
                args.lines = Some(v.parse().map_err(|_| format!("invalid line count '{v}'"))?);
            }
            "--grep" | "-g" => args.grep = Some(it.next().ok_or("--grep needs a pattern")?),
            "--write" => args.write = true,
            "--all" => args.all = true,
            flag if flag.starts_with('-') => return Err(format!("unknown option '{flag}'")),
            word if args.command.is_empty() => {
                if !COMMANDS.contains(&word) {
                    return Err(format!("unknown command '{word}'"));
                }
                args.command = a;
            }
            _ => args.positional.push(a),
        }
    }
    if args.command.is_empty() {
        args.command = "serve".into();
    }
    let n = args.positional.len();
    if args.write && args.command != "detect" {
        return Err("--write only goes with detect".into());
    }
    if args.all && !matches!(args.command.as_str(), "start" | "stop") {
        return Err("--all only goes with start or stop".into());
    }
    let ok = match args.command.as_str() {
        "start" | "stop" if args.all => n == 0,
        "status" | "detect" => n <= 1,
        "start" | "stop" | "restart" | "logs" => n == 1,
        _ => n == 0,
    };
    if !ok {
        return Err(match args.command.as_str() {
            "status" => "status takes at most one name".into(),
            "detect" => "detect takes at most one folder".into(),
            "start" | "stop" if args.all => format!("{} --all takes no name", args.command),
            "start" | "stop" | "restart" | "logs" => format!("{} needs exactly one service or group name", args.command),
            c => format!("{c} takes no arguments"),
        });
    }
    args.config = std::path::absolute(&args.config).unwrap_or(args.config);
    Ok(args)
}

/// status / start / stop / restart / logs: talk to the running core and print its answer.
async fn cli(args: &Args) -> ExitCode {
    let c = client::Client { port: client::resolve_port(&args.config, args.port), agent: false };
    let name = args.positional.first().map(String::as_str).unwrap_or("");
    let lines = args.lines.unwrap_or(20).clamp(1, 5000);
    let grep = args.grep.as_deref();
    let res = match (args.command.as_str(), args.json) {
        ("status", true) => c.status_json(args.positional.first().map(String::as_str)).await,
        ("status", false) => c.status(args.positional.first().map(String::as_str)).await,
        ("logs", true) => c.raw("GET", &client::logs_path(name, lines, grep)).await,
        ("logs", false) => c.logs(name, lines, grep, usize::MAX).await,
        ("restore", true) => c.raw("POST", "/api/restore").await,
        ("restore", false) => c.restore().await,
        (verb, true) if args.all => c.raw("POST", &format!("/api/{verb}-all")).await,
        (verb, false) if args.all => c.all(verb, usize::MAX).await,
        (verb, true) => c.raw("POST", &format!("/api/{verb}/{}", client::escape(name))).await,
        (verb, false) => c.action(verb, name, usize::MAX).await,
    };
    match res {
        Ok(text) => {
            out!("{text}");
            ExitCode::SUCCESS
        }
        Err(text) => {
            say!("{text}");
            ExitCode::FAILURE
        }
    }
}

fn load(path: &std::path::Path) -> Result<Config, String> {
    if !path.exists() {
        return Ok(Config::empty(path));
    }
    Config::load(path).map_err(|e| format!("{e:#}"))
}

fn check(path: &std::path::Path) -> ExitCode {
    if !path.exists() {
        say!("no config at {}", path.display());
        return ExitCode::FAILURE;
    }
    match load(path) {
        Ok(cfg) => {
            let all: Vec<String> = cfg.services.keys().cloned().collect();
            out!("ok {} services, {} groups", cfg.services.len(), cfg.groups.len());
            out!("start order: {}", cfg.start_order(&all).join(" -> "));
            ExitCode::SUCCESS
        }
        Err(e) => {
            say!("error: {e}");
            ExitCode::FAILURE
        }
    }
}

/// `detect [PATH] [--write]`: print the services found in a project folder as TOML, or
/// add them to the config and reload the running core.
/// A path for a command line to copy: quoted when it has to be, `~/` kept outside the quotes.
fn shell_path(p: &str) -> String {
    let plain = |s: &str| s.chars().all(|c| c.is_ascii_alphanumeric() || "/._-+,:@".contains(c));
    let (home, rest) = match p.strip_prefix("~/") {
        Some(r) => ("~/", r),
        None => ("", p),
    };
    if plain(rest) { format!("{home}{rest}") } else { format!("{home}'{}'", rest.replace('\'', "'\\''")) }
}

/// What Discover finds: read-only, prints only.
async fn discover_cmd(args: &Args) -> ExitCode {
    let cfg = match load(&args.config) {
        Ok(c) => c,
        Err(e) => {
            say!("note: the config has an error, so what it has is not recognized: {e}");
            Config::empty(&args.config)
        }
    };
    // The processes a core of this config started are not offered.
    let managed: std::collections::HashSet<u32> = session::path_for(&args.config)
        .and_then(|p| session::load(&p).ok())
        .map(|f| f.processes.values().map(|s| s.pid).collect())
        .unwrap_or_default();
    let walk = {
        let cfg = cfg.clone();
        tokio::task::spawn_blocking(move || detect::discover::projects(&cfg))
    };
    let seen = detect::running::look().await;
    let projects = walk.await.unwrap_or_default();
    let running = detect::running::propose(&seen, &cfg, &managed, &mut []);
    if args.json {
        out!("{}", serde_json::json!({ "projects": projects, "running": running }));
        return ExitCode::SUCCESS;
    }
    let roots: Vec<&str> = projects.roots.iter().filter(|r| !r.missing).map(|r| r.path.as_str()).collect();
    if projects.projects.is_empty() {
        out!("No projects with services to add in {}", roots.join(", "));
    } else {
        out!("Projects with services to add:");
        for p in &projects.projects {
            let new: Vec<String> = p
                .services
                .iter()
                .filter(|f| f.existing.is_none())
                .map(|f| f.port.map_or(f.name.clone(), |port| format!("{} :{port}", f.name)))
                .collect();
            out!("  {}  {}", p.root, new.join(", "));
            out!("    portkeep detect {} --write", shell_path(&p.root));
        }
    }
    if !projects.configured.is_empty() {
        out!("Already configured: {}", projects.configured.join(", "));
    }
    if !projects.unread.is_empty() {
        out!("Not looked at, over the limits: {}", projects.unread.join(", "));
    }
    if projects.truncated {
        out!("note: the folder scan stopped at its limit; set [settings] discover_roots to look elsewhere");
    }
    let offered: Vec<&detect::running::Item> = running.items.iter().filter(|i| i.existing.is_none()).collect();
    out!("");
    if offered.is_empty() {
        out!("Nothing running outside PortKeep that it could adopt.");
    } else {
        out!("Running outside PortKeep:");
        for i in &offered {
            let port = i.port.map(|p| format!("  :{p}")).unwrap_or_default();
            let dir = i.dir.as_deref().map(|d| format!("  in {d}")).unwrap_or_default();
            out!("  {}  {}{port}{dir}", i.name, i.what);
        }
        out!("Add them with Add in the app, or copy their TOML from `portkeep discover --json`.");
    }
    for i in running.items.iter().filter(|i| i.existing.is_some()) {
        out!("  ({} runs outside PortKeep, already configured as {})", i.what, i.existing.as_deref().unwrap_or(""));
    }
    for n in &running.notes {
        out!("note: {n}");
    }
    ExitCode::SUCCESS
}

async fn detect_cmd(args: &Args) -> ExitCode {
    let cwd = std::env::current_dir().unwrap_or_default();
    let path = config::resolve_path(&cwd, args.positional.first().map(String::as_str).unwrap_or("."));
    // Writing detects under the config's write lock, so what it saves is what it found.
    let change = match args.write.then(|| config_edit::Change::begin(&args.config)).transpose() {
        Ok(c) => c,
        Err(e) => {
            say!("error: {e:#}");
            return ExitCode::FAILURE;
        }
    };
    let cfg = match change.as_ref().map(|c| c.check()) {
        Some(Ok(c)) => c,
        Some(Err(e)) => {
            say!("error: the config has an error; fix it first: {e:#}");
            return ExitCode::FAILURE;
        }
        None => match load(&args.config) {
            Ok(c) => c,
            Err(e) => {
                say!("note: the config has an error, so names already in it are not avoided: {e}");
                Config::empty(&args.config)
            }
        },
    };
    let found = match detect::detect(&path, &cfg) {
        Ok(p) => p,
        Err(e) => {
            say!("error: {e:#}");
            return ExitCode::FAILURE;
        }
    };
    if found.services.is_empty() {
        say!("no services found in {}", found.root);
        for n in &found.notes {
            say!("note: {n}");
        }
        return ExitCode::FAILURE;
    }
    if !args.write {
        match args.json {
            true => out!("{}", serde_json::to_string_pretty(&found).unwrap_or_default()),
            false => out!("{}", found.preview().trim_end()),
        }
        return ExitCode::SUCCESS;
    }
    let names = found.default_selection();
    if names.is_empty() {
        out!("nothing to add: each service found is already configured");
        return ExitCode::SUCCESS;
    }
    let Some(change) = change else { return ExitCode::FAILURE };
    let saved = match detect::save::save(change, &found, &names) {
        Ok(s) => s,
        Err(e) => {
            say!("error: {e:#}");
            return ExitCode::FAILURE;
        }
    };
    let c = client::Client { port: client::resolve_port(&args.config, args.port), agent: false };
    let reload = c.reload_if_running(&args.config).await;
    if args.json {
        out!("{}", serde_json::json!({ "saved": saved, "reload": reload }));
        return ExitCode::SUCCESS;
    }
    out!("added {} to {}", saved.added.join(", "), saved.file);
    if let Some(m) = &saved.included_in {
        out!("included {} in {m}", saved.file);
    }
    for n in &saved.notes {
        out!("note: {n}");
    }
    out!("{reload}");
    ExitCode::SUCCESS
}

/// Whether SIGHUP was ignored when we started (`nohup`). Read before any handler is installed.
static HUP_IGNORED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

#[cfg(unix)]
fn sighup_ignored() -> bool {
    // SAFETY: querying the current disposition with a null new action changes nothing.
    unsafe {
        let mut old: libc::sigaction = std::mem::zeroed();
        libc::sigaction(libc::SIGHUP, std::ptr::null(), &mut old) == 0 && old.sa_sigaction == libc::SIG_IGN
    }
}

/// Ctrl-C, SIGTERM, or SIGHUP (terminal closed). Services live in their own
/// process groups, so a closing terminal would otherwise orphan them.
pub async fn shutdown_signal() {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{SignalKind, signal};
        let mut term = signal(SignalKind::terminate()).expect("SIGTERM handler");
        let hangup = async {
            if HUP_IGNORED.load(std::sync::atomic::Ordering::Relaxed) {
                std::future::pending::<()>().await;
            }
            signal(SignalKind::hangup()).expect("SIGHUP handler").recv().await;
        };
        tokio::select! {
            _ = tokio::signal::ctrl_c() => {}
            _ = term.recv() => {}
            _ = hangup => {}
        }
    }
    #[cfg(not(unix))]
    {
        let _ = tokio::signal::ctrl_c().await;
    }
}

/// Parse a command line (without the program name). On `--help` or bad usage,
/// prints what it should and returns the exit code instead.
///
/// Call it first thing: it also notes whether SIGHUP was ignored at launch,
/// before [`shutdown_signal`] installs a handler.
pub fn parse(argv: impl IntoIterator<Item = String>) -> Result<Args, ExitCode> {
    #[cfg(unix)]
    HUP_IGNORED.store(sighup_ignored(), std::sync::atomic::Ordering::Relaxed);
    match parse_args(argv) {
        Ok(a) => Ok(a),
        Err(e) if e.is_empty() => {
            out!("{USAGE}");
            Err(ExitCode::SUCCESS)
        }
        Err(e) => {
            say!("error: {e}\n\n{USAGE}");
            Err(ExitCode::from(2))
        }
    }
}

/// Run a parsed command line. Must be called inside a Tokio runtime.
pub async fn run(args: Args) -> ExitCode {
    match args.command.as_str() {
        "check" => check(&args.config),
        "detect" => detect_cmd(&args).await,
        "discover" => discover_cmd(&args).await,
        "serve" => serve(args).await,
        "mcp" => {
            let port = client::resolve_port(&args.config, args.port);
            mcp::serve(client::Client { port, agent: true }).await;
            ExitCode::SUCCESS
        }
        _ => cli(&args).await,
    }
}

/// A running core with its API on loopback.
pub struct Server {
    pub core: Arc<Core>,
    pub port: u16,
    pub config: PathBuf,
    api: tokio::task::JoinHandle<std::io::Result<()>>,
    ports: Arc<api::Ports>,
}

impl Server {
    /// Load the config, take the port and the session lock, launch the core and
    /// serve the API. Fails, with a message fit to show as is, when the config is
    /// invalid, the port is taken, or another PortKeep already runs with this
    /// config. Must be called inside a Tokio runtime.
    pub async fn start(config: &Path, port: Option<u16>) -> Result<Server, String> {
        let cfg = load(config)?;
        let port = port.unwrap_or(cfg.settings.api_port);
        let listener = match tokio::net::TcpListener::bind(("127.0.0.1", port)).await {
            Ok(l) => l,
            Err(e) if e.kind() == std::io::ErrorKind::AddrInUse => {
                return Err(format!("port {port} is in use (is PortKeep already running?)"));
            }
            Err(e) => return Err(format!("cannot listen on 127.0.0.1:{port}: {e}")),
        };
        if !config.exists() {
            say!("note: no config at {}; starting with no services", config.display());
        }
        // Locked only once the port is ours: a second PortKeep on the same port has exited by now.
        let session = session::Session::open(config)?;
        let core = Core::with_session(cfg, session);
        let launch = core.launch().await;
        core.spawn_monitor();
        out!("PortKeep running on 127.0.0.1:{port}  (config: {})", config.display());
        report_launch(&core, launch);

        let app = api::router(core.clone(), port);
        let api = tokio::spawn(async move { axum::serve(listener, app).await });
        let ports = Arc::new(api::Ports::new(core.clone(), port));
        Ok(Server { core, port, config: config.to_path_buf(), api, ports })
    }

    /// What the app's window shows and asks. `system` does its part natively.
    pub fn ui(&self, system: Arc<dyn System>) -> Ui {
        Ui::new(self.core.clone(), system, self.ports.clone())
    }

    /// A file in PortKeep's state folder for this config, to keep `kind` in.
    pub fn state_file(&self, kind: &str) -> Option<PathBuf> {
        session::state_path(&self.config, kind, "json")
    }

    /// Stop serving and stop every process the core started; Docker containers
    /// are left running. The one way PortKeep quits, whatever asked for it. The port and
    /// the config are free afterwards: after an update, the next PortKeep may start before
    /// this process is gone.
    pub async fn shutdown(&self) {
        // No graceful drain: a blocking start could hold the exit for minutes.
        // In-flight operations notice the shutdown flag and back out.
        self.api.abort();
        while !self.api.is_finished() {
            tokio::task::yield_now().await;
        }
        self.ports.close_all().await;
        self.core.shutdown().await;
    }
}

async fn serve(args: Args) -> ExitCode {
    let mut server = match Server::start(&args.config, args.port).await {
        Ok(s) => s,
        Err(e) => {
            say!("error: {e}");
            return ExitCode::FAILURE;
        }
    };
    let served = tokio::select! {
        r = &mut server.api => match r {
            Ok(r) => r.map_err(|e| e.to_string()),
            Err(e) => Err(e.to_string()),
        },
        _ = shutdown_signal() => Ok(()),
    };
    say!("stopping services… (press Ctrl-C again to quit at once)");
    tokio::spawn(async {
        shutdown_signal().await;
        say!("forced quit: services may still be running");
        std::process::exit(130);
    });
    server.shutdown().await;
    match served {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            say!("error: {e}");
            ExitCode::FAILURE
        }
    }
}

/// Say what the launch found and, with `restore_on_launch = "always"`, restore in the background.
fn report_launch(core: &std::sync::Arc<core::Core>, launch: core::Launch) {
    for name in &launch.leftovers {
        say!("stopping {name}: left running by an earlier PortKeep");
    }
    for name in &launch.skipped {
        say!("not restoring {name}: no longer in the config");
    }
    if launch.restore.is_empty() {
        return;
    }
    let list = launch.restore.join(", ");
    match launch.mode {
        config::Restore::Always => {
            out!("restoring the previous session: {list}");
            let core = core.clone();
            tokio::spawn(async move {
                if let Ok(results) = core.restore().await {
                    for r in results {
                        out!("{}", r.line);
                    }
                }
            });
        }
        config::Restore::Ask => out!("previous session: {list}. Restore it from the app or with: portkeep restore"),
        config::Restore::Never => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(line: &str) -> Result<Args, String> {
        parse_args(line.split_whitespace().map(String::from))
    }

    #[test]
    fn detect_takes_a_folder_and_write() {
        let a = args("detect ~/code/shop --write --json").unwrap();
        assert_eq!((a.command.as_str(), a.positional.as_slice(), a.write, a.json), ("detect", &["~/code/shop".to_string()][..], true, true));
        let a = args("detect").unwrap();
        assert!(a.positional.is_empty() && !a.write);
        assert_eq!(args("detect a b").err().unwrap(), "detect takes at most one folder");
        assert_eq!(args("start web --write").err().unwrap(), "--write only goes with detect");
        assert_eq!(args("--write").err().unwrap(), "--write only goes with detect");
    }

    #[test]
    fn start_and_stop_take_all_and_discover_takes_nothing() {
        assert!(args("start --all").unwrap().all);
        assert!(args("stop --all --json").unwrap().all);
        assert_eq!(args("start web --all").err().unwrap(), "start --all takes no name");
        assert_eq!(args("restart --all").err().unwrap(), "--all only goes with start or stop");
        assert_eq!(args("start").err().unwrap(), "start needs exactly one service or group name");
        assert_eq!(args("discover --json").unwrap().command, "discover");
        assert_eq!(args("discover ~/code").err().unwrap(), "discover takes no arguments");
        assert_eq!(shell_path("~/code/shop"), "~/code/shop");
        assert_eq!(shell_path("~/My Code/it's"), "~/'My Code/it'\\''s'");
    }
}
