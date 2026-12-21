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
mod core;
mod docker;
mod health;
mod logs;
mod memory;
mod mcp;
mod proc;
mod session;
mod text;

use config::Config;
use std::path::PathBuf;
use std::process::ExitCode;

const USAGE: &str = "\
PortKeep: start, stop and watch your local dev servers.

Usage:
  portkeep [serve]                 Run the core and web UI
  portkeep status [NAME]           One line per service (all, or a service or group)
  portkeep start NAME              Start a service or group and what it needs; waits until ready
  portkeep stop NAME               Stop a service or group
  portkeep restart NAME            Restart a service or group; waits until ready
  portkeep logs NAME [-n N] [--grep REGEX]
                                   Recent log lines (default 20)
  portkeep restore                 Start what was running before the last quit, reboot or crash
  portkeep mcp                     MCP server on stdio, for AI agents
  portkeep check                   Validate the config and print start order

Options:
  --config PATH   Config file (default: $PORTKEEP_CONFIG or ~/.config/portkeep/config.toml)
  --port N        Core API port (default: api_port from the config, else 7717)
  --json          Raw JSON instead of text (status, start, stop, restart, logs, restore)

Exit codes: 0 ok, 1 failed or PortKeep not running, 2 bad usage.";

const COMMANDS: &[&str] = &["serve", "check", "mcp", "status", "start", "stop", "restart", "logs", "restore"];

struct Args {
    command: String,
    positional: Vec<String>,
    config: PathBuf,
    port: Option<u16>,
    json: bool,
    lines: Option<usize>,
    grep: Option<String>,
}

fn parse_args() -> Result<Args, String> {
    let mut args = Args {
        command: String::new(),
        positional: Vec::new(),
        config: config::default_config_path(),
        port: None,
        json: false,
        lines: None,
        grep: None,
    };
    let mut it = std::env::args().skip(1);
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
    let ok = match args.command.as_str() {
        "status" => n <= 1,
        "start" | "stop" | "restart" | "logs" => n == 1,
        _ => n == 0,
    };
    if !ok {
        return Err(match args.command.as_str() {
            "status" => "status takes at most one name".into(),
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
async fn shutdown_signal() {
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

async fn serve(args: Args) -> ExitCode {
    let cfg = match load(&args.config) {
        Ok(c) => c,
        Err(e) => {
            say!("error: {e}");
            return ExitCode::FAILURE;
        }
    };
    let port = args.port.unwrap_or(cfg.settings.api_port);
    let listener = match tokio::net::TcpListener::bind(("127.0.0.1", port)).await {
        Ok(l) => l,
        Err(e) if e.kind() == std::io::ErrorKind::AddrInUse => {
            say!("error: port {port} is in use (is PortKeep already running?)");
            return ExitCode::FAILURE;
        }
        Err(e) => {
            say!("error: cannot listen on 127.0.0.1:{port}: {e}");
            return ExitCode::FAILURE;
        }
    };
    if !args.config.exists() {
        say!("note: no config at {}; starting with no services", args.config.display());
    }
    // Locked only once the port is ours: a second PortKeep on the same port has exited by now.
    let session = match session::Session::open(&args.config) {
        Ok(s) => s,
        Err(e) => {
            say!("error: {e}");
            return ExitCode::FAILURE;
        }
    };
    let core = core::Core::with_session(cfg, session);
    let launch = core.launch().await;
    core.spawn_monitor();
    out!("PortKeep running at http://127.0.0.1:{port}  (config: {})", args.config.display());
    report_launch(&core, launch);

    let app = api::router(core.clone(), port);
    // No graceful drain: a blocking start could hold the exit for minutes.
    // In-flight operations notice the shutdown flag and back out.
    let served = tokio::select! {
        r = axum::serve(listener, app) => r,
        _ = shutdown_signal() => Ok(()),
    };
    say!("stopping services… (press Ctrl-C again to quit at once)");
    tokio::spawn(async {
        shutdown_signal().await;
        say!("forced quit: services may still be running");
        std::process::exit(130);
    });
    core.shutdown().await;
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
        config::Restore::Ask => out!("previous session: {list}. Restore it from the web UI or with: portkeep restore"),
        config::Restore::Never => {}
    }
}

#[tokio::main]
async fn main() -> ExitCode {
    #[cfg(unix)]
    HUP_IGNORED.store(sighup_ignored(), std::sync::atomic::Ordering::Relaxed);
    let args = match parse_args() {
        Ok(a) => a,
        Err(e) => {
            if e.is_empty() {
                out!("{USAGE}");
                return ExitCode::SUCCESS;
            }
            say!("error: {e}\n\n{USAGE}");
            return ExitCode::from(2);
        }
    };
    match args.command.as_str() {
        "check" => check(&args.config),
        "serve" => serve(args).await,
        "mcp" => {
            let port = client::resolve_port(&args.config, args.port);
            mcp::serve(client::Client { port, agent: true }).await;
            ExitCode::SUCCESS
        }
        _ => cli(&args).await,
    }
}
