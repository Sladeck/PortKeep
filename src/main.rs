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
mod config;
mod core;
mod docker;
mod health;
mod logs;
mod proc;

use config::Config;
use std::path::PathBuf;
use std::process::ExitCode;

const USAGE: &str = "\
PortKeep: start, stop and watch your local dev servers.

Usage:
  portkeep [serve] [--config PATH] [--port N]   Run the core and web UI
  portkeep check [--config PATH]                Validate the config and print start order

Config defaults to $PORTKEEP_CONFIG or ~/.config/portkeep/config.toml.";

struct Args {
    command: String,
    config: PathBuf,
    port: Option<u16>,
}

fn parse_args() -> Result<Args, String> {
    let mut args = Args { command: "serve".into(), config: config::default_config_path(), port: None };
    let mut it = std::env::args().skip(1);
    let mut saw_command = false;
    while let Some(a) = it.next() {
        match a.as_str() {
            "-h" | "--help" | "help" => return Err(String::new()),
            "--config" | "-c" => args.config = it.next().ok_or("--config needs a path")?.into(),
            "--port" | "-p" => {
                let v = it.next().ok_or("--port needs a number")?;
                args.port = Some(v.parse().map_err(|_| format!("invalid port '{v}'"))?);
            }
            "serve" | "check" if !saw_command => {
                args.command = a;
                saw_command = true;
            }
            other => return Err(format!("unknown argument '{other}'")),
        }
    }
    args.config = std::path::absolute(&args.config).unwrap_or(args.config);
    Ok(args)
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
    let core = core::Core::new(cfg);
    core.spawn_monitor();
    out!("PortKeep running at http://127.0.0.1:{port}  (config: {})", args.config.display());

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
        _ => serve(args).await,
    }
}
