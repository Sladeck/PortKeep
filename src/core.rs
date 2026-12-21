//! The supervisor: owns service state, starts and stops services, keeps status current.

use crate::config::{Config, DEFAULT_STOP_TIMEOUT, Kind, Restore, Service};
use crate::logs::{self, LogBuf};
use crate::session::{self, Session};
use crate::{docker, health, proc};
use anyhow::{Result, anyhow, bail};
use regex::Regex;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tokio::io::{AsyncRead, AsyncReadExt};
use tokio::sync::watch;
use tokio::task::JoinSet;

const POLL_EVERY: Duration = Duration::from_secs(2);
const MAX_PENDING_LINE: usize = 16 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum State {
    #[default]
    Stopped,
    Starting,
    Running,
    Stopping,
    Failed,
}

#[derive(Default)]
struct Runtime {
    state: State,
    /// Bumped on every start so late events from an old process are ignored.
    generation: u64,
    pid: Option<u32>,
    started_at: Option<SystemTime>,
    error: Option<String>,
    note: Option<String>,
    port_open: bool,
    /// Set by an explicit stop, so an exit is not reported as a failure.
    stop_requested: bool,
    /// Counts stops, so a start still queued behind the start lock can tell it was cancelled.
    stop_seq: u64,
    /// Bumped whenever an operation changes state; a status poll sampled before the
    /// change is discarded instead of overwriting it.
    op_epoch: u64,
    exited: Option<watch::Receiver<bool>>,
    logs: LogBuf,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OpResult {
    pub name: String,
    pub ok: bool,
    pub line: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub log_tail: Vec<String>,
}

/// Who is asking. Agents (MCP) never see or control services with `ai = false`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Caller {
    User,
    Agent,
}

fn visible(cfg: &Config, name: &str, caller: Caller) -> bool {
    caller == Caller::User || cfg.services.get(name).is_some_and(|s| s.ai)
}

/// Like `Config::expand`, but hidden services behave as if they did not exist.
fn expand_for(cfg: &Config, name: &str, caller: Caller) -> Result<Vec<String>> {
    if caller == Caller::User {
        return cfg.expand(name);
    }
    let unknown = || anyhow!("unknown service or group '{name}'");
    if let Some(s) = cfg.services.get(name) {
        return if s.ai { Ok(vec![name.to_string()]) } else { Err(unknown()) };
    }
    let members: Vec<String> =
        cfg.groups.get(name).ok_or_else(unknown)?.iter().filter(|m| visible(cfg, m, caller)).cloned().collect();
    if members.is_empty() { Err(unknown()) } else { Ok(members) }
}

impl OpResult {
    fn ok(svc: &Service, suffix: &str) -> Self {
        let port = svc.port.map(|p| format!(" :{p}")).unwrap_or_default();
        OpResult { name: svc.name.clone(), ok: true, line: format!("ok {}{port}{suffix}", svc.name), log_tail: vec![] }
    }
    fn failed(name: &str, reason: &str, log_tail: Vec<String>) -> Self {
        OpResult { name: name.into(), ok: false, line: format!("failed {name}: {reason}"), log_tail }
    }
}

#[derive(Debug, Serialize, Deserialize)]
pub struct ServiceStatus {
    pub name: String,
    pub kind: Kind,
    pub state: State,
    pub port: Option<u16>,
    pub port_open: bool,
    pub pid: Option<u32>,
    pub uptime_secs: Option<u64>,
    pub error: Option<String>,
    pub note: Option<String>,
    pub needs: Vec<String>,
    pub groups: Vec<String>,
    pub keep_alive: bool,
    pub source: String,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct Snapshot {
    pub config_path: String,
    pub services: Vec<ServiceStatus>,
    pub groups: BTreeMap<String, Vec<String>>,
    /// Empty for agents: restoring is the user's call.
    #[serde(default)]
    pub restore: RestoreStatus,
}

/// The previous session, as offered for restore.
#[derive(Debug, Default, Serialize, Deserialize)]
pub struct RestoreStatus {
    /// Saved services that are not running yet, in start order.
    pub offer: Vec<String>,
    pub restoring: bool,
}

/// What `Core::launch` found.
#[derive(Debug, Default)]
pub struct Launch {
    pub mode: Restore,
    /// Saved services still in the config, in start order.
    pub restore: Vec<String>,
    /// Saved services no longer in the config.
    pub skipped: Vec<String>,
    /// Processes an earlier core left running, being stopped.
    pub leftovers: Vec<String>,
}

pub struct Core {
    cfg: RwLock<Arc<Config>>,
    rt: Mutex<HashMap<String, Runtime>>,
    starts: Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>,
    shutting_down: AtomicBool,
    session: Session,
}

fn unix_now() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0)
}

fn describe_exit(status: &std::io::Result<std::process::ExitStatus>) -> (bool, String) {
    match status {
        Err(e) => (false, format!("lost track of process: {e}")),
        Ok(s) => {
            #[cfg(unix)]
            {
                use std::os::unix::process::ExitStatusExt;
                if let Some(sig) = s.signal() {
                    return (false, format!("killed by signal {sig}"));
                }
            }
            match s.code() {
                Some(0) => (true, "exited with code 0".into()),
                Some(c) => (false, format!("exited with code {c}")),
                None => (false, "exited".into()),
            }
        }
    }
}

impl Core {
    /// A core that saves no session.
    #[cfg(test)]
    pub fn new(cfg: Config) -> Arc<Core> {
        Self::with_session(cfg, Session::none())
    }

    pub fn with_session(cfg: Config, session: Session) -> Arc<Core> {
        Arc::new(Core {
            cfg: RwLock::new(Arc::new(cfg)),
            rt: Mutex::default(),
            starts: Mutex::default(),
            shutting_down: AtomicBool::new(false),
            session,
        })
    }

    pub fn config(&self) -> Arc<Config> {
        self.cfg.read().unwrap().clone()
    }

    fn with_rt<R>(&self, name: &str, f: impl FnOnce(&mut Runtime) -> R) -> R {
        let mut map = self.rt.lock().unwrap();
        f(map.entry(name.to_string()).or_default())
    }

    fn state_of(&self, name: &str) -> State {
        self.rt.lock().unwrap().get(name).map(|r| r.state).unwrap_or_default()
    }

    fn log(&self, name: &str, line: &str) {
        self.with_rt(name, |r| r.logs.push(line));
    }

    fn start_lock(&self, name: &str) -> Arc<tokio::sync::Mutex<()>> {
        self.starts.lock().unwrap().entry(name.to_string()).or_default().clone()
    }

    // ---- public operations -------------------------------------------------

    /// Start a service or group, dependencies first. Blocks until each is ready.
    /// Stops at the first failure.
    #[cfg(test)]
    pub async fn start(self: &Arc<Self>, name: &str) -> Result<Vec<OpResult>> {
        self.start_as(name, Caller::User).await
    }

    pub async fn start_as(self: &Arc<Self>, name: &str, caller: Caller) -> Result<Vec<OpResult>> {
        let cfg = self.config();
        let targets = expand_for(&cfg, name, caller)?;
        self.want(&cfg.start_order(&targets));
        Ok(self.start_targets(&cfg, name, &targets, caller).await)
    }

    /// Record that the user wants these running. Dependencies count too: they keep
    /// running after the service that needed them stops.
    fn want(&self, names: &[String]) {
        if !self.shutting_down.load(Ordering::SeqCst) {
            self.session.want(names);
        }
    }

    async fn start_targets(self: &Arc<Self>, cfg: &Config, name: &str, targets: &[String], caller: Caller) -> Vec<OpResult> {
        let mut out = Vec::new();
        for s in cfg.start_order(targets) {
            let was_running = self.state_of(&s) == State::Running;
            let r = self.start_one(&s).await;
            let ok = r.ok;
            // A dependency nobody asked for that was already up is not news.
            let quiet = ok && was_running && !targets.contains(&s);
            if visible(cfg, &s, caller) && !quiet {
                out.push(r);
            } else if !ok {
                // A hidden dependency failed: say so without naming it.
                out.push(OpResult::failed(name, "a service it needs failed to start", vec![]));
            }
            if !ok {
                break;
            }
        }
        out
    }

    /// Stop a service, or a group in reverse dependency order.
    #[cfg(test)]
    pub async fn stop(self: &Arc<Self>, name: &str) -> Result<Vec<OpResult>> {
        self.stop_as(name, Caller::User).await
    }

    pub async fn stop_as(self: &Arc<Self>, name: &str, caller: Caller) -> Result<Vec<OpResult>> {
        let cfg = self.config();
        let targets = expand_for(&cfg, name, caller)?;
        // Stopped on purpose: no longer wanted, whether or not the stop succeeds.
        self.session.unwant(&cfg.stop_order(&targets));
        Ok(self.stop_targets(&cfg, &targets, caller).await)
    }

    async fn stop_targets(self: &Arc<Self>, cfg: &Config, targets: &[String], caller: Caller) -> Vec<OpResult> {
        let mut out = Vec::new();
        for s in cfg.stop_order(targets) {
            out.push(self.stop_one(cfg, &s, caller).await);
        }
        out
    }

    pub async fn restart_as(self: &Arc<Self>, name: &str, caller: Caller) -> Result<Vec<OpResult>> {
        let cfg = self.config();
        let targets = expand_for(&cfg, name, caller)?;
        self.want(&cfg.start_order(&targets));
        let stopped = self.stop_targets(&cfg, &targets, caller).await;
        if stopped.iter().any(|r| !r.ok) {
            return Ok(stopped);
        }
        Ok(self.start_targets(&cfg, name, &targets, caller).await)
    }

    // ---- session restore ---------------------------------------------------

    /// Once at launch, before serving: stop processes a crashed core left behind,
    /// then follow `restore_on_launch`. With `always`, the caller runs `restore`.
    pub async fn launch(self: &Arc<Self>) -> Launch {
        let cfg = self.config();
        let saved = self.session.file();
        let mut leftovers = Vec::new();
        for (name, p) in &saved.processes {
            // Only a live process with the recorded start time is ours; a pid alone may be reused.
            if session::started_at(p.pid).await.as_deref() == Some(p.started.as_str()) {
                self.stop_leftover(name, p.pid, &cfg);
                leftovers.push(name.clone());
            }
        }
        self.session.update(|d| d.processes.retain(|n, _| leftovers.contains(n)));
        let mode = cfg.settings.restore_on_launch;
        let (restore, skipped) = session::plan(&cfg, &saved.wanted);
        match mode {
            Restore::Always | Restore::Ask => {
                self.session.update(|d| d.wanted = restore.iter().cloned().collect());
                self.session.set_offer(restore.clone());
            }
            Restore::Never => self.session.update(|d| d.wanted.clear()),
        }
        Launch { mode, restore, skipped, leftovers }
    }

    /// Show a leftover process as stopping and stop its tree. A start of the same
    /// service waits for this, as it does for any stop in progress.
    fn stop_leftover(self: &Arc<Self>, name: &str, pid: u32, cfg: &Config) {
        let grace = cfg.services.get(name).map_or(Duration::from_secs(DEFAULT_STOP_TIMEOUT), |s| s.stop_timeout);
        self.with_rt(name, |r| {
            r.state = State::Stopping;
            r.pid = Some(pid);
            r.op_epoch += 1;
            r.logs.push(&format!("── stopping pid {pid}, left running by an earlier PortKeep ──"));
        });
        let core = self.clone();
        let name = name.to_string();
        tokio::spawn(async move {
            proc::terminate_group(pid, grace).await;
            let gone = !proc::group_alive(pid);
            core.with_rt(&name, |r| {
                if r.pid == Some(pid) && r.state == State::Stopping {
                    r.op_epoch += 1;
                    if gone {
                        r.state = State::Stopped;
                        r.pid = None;
                        r.port_open = false;
                    } else {
                        r.state = State::Failed;
                        r.error = Some(format!("process group {pid} did not exit"));
                    }
                }
            });
            if gone {
                core.session.gone(&name, pid);
            }
        });
    }

    /// Start the services offered for restore, dependencies first. Unlike `start`,
    /// a failure skips only the services that need the failed one.
    pub async fn restore(self: &Arc<Self>) -> Result<Vec<OpResult>> {
        if !self.session.begin_restore() {
            bail!("a restore is already running");
        }
        // Cleared also if the restore panics, or every later restore would be refused.
        struct Done<'a>(&'a Session);
        impl Drop for Done<'_> {
            fn drop(&mut self) {
                self.0.end_restore();
            }
        }
        let _done = Done(&self.session);
        let names = self.session.take_offer();
        Ok(self.restore_names(&names).await)
    }

    async fn restore_names(self: &Arc<Self>, names: &[String]) -> Vec<OpResult> {
        let cfg = self.config();
        let targets: Vec<String> = names.iter().filter(|n| cfg.services.contains_key(*n)).cloned().collect();
        let mut done = BTreeSet::new();
        let mut failed = BTreeSet::new();
        let mut out = Vec::new();
        // Target by target, so one the user stops while an earlier one is starting is skipped.
        for t in cfg.start_order(&targets).into_iter().filter(|n| targets.contains(n)) {
            if self.shutting_down.load(Ordering::SeqCst) {
                break;
            }
            if !self.session.is_wanted(&t) {
                continue;
            }
            let chain = cfg.start_order(std::slice::from_ref(&t));
            self.want(&chain);
            for s in chain {
                if !done.insert(s.clone()) {
                    continue;
                }
                if let Some(dep) = cfg.services[&s].needs.iter().find(|n| failed.contains(*n)) {
                    out.push(OpResult::failed(&s, &format!("not started: {dep} failed"), vec![]));
                    failed.insert(s);
                    continue;
                }
                let was_running = self.state_of(&s) == State::Running;
                let r = self.start_one(&s).await;
                if !r.ok {
                    failed.insert(s);
                    out.push(r);
                } else if !was_running {
                    out.push(r);
                }
            }
        }
        out
    }

    /// Drop the restore offer. Saved services that are not running stop being wanted.
    pub fn dismiss_restore(&self) -> Vec<String> {
        let offer = self.session.take_offer();
        let idle: Vec<String> =
            offer.into_iter().filter(|n| !matches!(self.state_of(n), State::Running | State::Starting)).collect();
        self.session.unwant(&idle);
        idle
    }

    #[cfg(test)]
    pub async fn logs(&self, name: &str, lines: usize, grep: Option<&str>) -> Result<Vec<String>> {
        self.logs_as(name, lines, grep, Caller::User).await
    }

    pub async fn logs_as(&self, name: &str, lines: usize, grep: Option<&str>, caller: Caller) -> Result<Vec<String>> {
        let cfg = self.config();
        let Some(svc) = cfg.services.get(name).filter(|_| visible(&cfg, name, caller)) else {
            // A group: say so and name its services, rather than claiming it does not exist.
            if let Ok(members) = expand_for(&cfg, name, caller) {
                bail!("'{name}' is a group; logs takes one service: {}", members.join(", "));
            }
            bail!("unknown service '{name}'");
        };
        let re = grep.filter(|g| !g.is_empty()).map(logs::grep_regex);
        Ok(self.tail(svc, lines, re.as_ref()).await)
    }

    #[cfg(test)]
    pub fn snapshot(&self) -> Snapshot {
        self.snapshot_as(Caller::User)
    }

    pub fn snapshot_as(&self, caller: Caller) -> Snapshot {
        let cfg = self.config();
        let rt = self.rt.lock().unwrap();
        let now = SystemTime::now();
        let services = cfg
            .services
            .values()
            .filter(|s| visible(&cfg, &s.name, caller))
            .map(|s| {
                let r = rt.get(&s.name);
                let state = r.map(|r| r.state).unwrap_or_default();
                let uptime = match state {
                    State::Running | State::Starting | State::Stopping => r
                        .and_then(|r| r.started_at)
                        .and_then(|t| now.duration_since(t).ok())
                        .map(|d| d.as_secs()),
                    _ => None,
                };
                ServiceStatus {
                    name: s.name.clone(),
                    kind: s.kind,
                    state,
                    port: s.port,
                    port_open: r.is_some_and(|r| r.port_open),
                    pid: r.and_then(|r| r.pid),
                    uptime_secs: uptime,
                    error: r.and_then(|r| r.error.clone()),
                    note: r.and_then(|r| r.note.clone()),
                    groups: cfg.groups.iter().filter(|(_, m)| m.contains(&s.name)).map(|(g, _)| g.clone()).collect(),
                    needs: s.needs.iter().filter(|n| visible(&cfg, n, caller)).cloned().collect(),
                    keep_alive: s.keep_alive,
                    source: s.source.display().to_string(),
                }
            })
            .collect();
        let groups = cfg
            .groups
            .iter()
            .map(|(g, m)| (g.clone(), m.iter().filter(|n| visible(&cfg, n, caller)).cloned().collect::<Vec<_>>()))
            .filter(|(_, m)| !m.is_empty())
            .collect();
        let restore = if caller == Caller::User {
            let offer = self
                .session
                .offer()
                .into_iter()
                .filter(|n| {
                    cfg.services.contains_key(n)
                        && !matches!(rt.get(n).map(|r| r.state).unwrap_or_default(), State::Running | State::Starting)
                })
                .collect();
            RestoreStatus { offer, restoring: self.session.restoring() }
        } else {
            RestoreStatus::default()
        };
        Snapshot { config_path: cfg.path.display().to_string(), services, groups, restore }
    }

    /// Re-read the config file. Running processes whose service was removed, or whose
    /// type changed, are stopped.
    pub async fn reload(self: &Arc<Self>) -> Result<Vec<String>> {
        let old = self.config();
        let new = if old.path.exists() { Config::load(&old.path)? } else { Config::empty(&old.path) };
        let mut notes = Vec::new();
        let affected: Vec<(&String, &Service, &str)> = old
            .services
            .iter()
            .filter_map(|(name, svc)| match new.services.get(name) {
                None => Some((name, svc, "removed from config")),
                Some(n) if n.kind != svc.kind => Some((name, svc, "its type changed")),
                Some(_) => None,
            })
            .collect();
        // Hold the start locks of affected services until the new config is in place:
        // a start already under way finishes (and is stopped below), and none can begin
        // from the old definition in between. Starts read the config under this lock.
        let locks: Vec<_> = affected.iter().map(|(name, _, _)| self.start_lock(name)).collect();
        let mut guards = Vec::new();
        for l in &locks {
            guards.push(l.lock().await);
        }
        for (name, svc, why) in &affected {
            if svc.kind == Kind::Process && matches!(self.state_of(name), State::Running | State::Starting) {
                self.stop_one(&old, name, Caller::User).await;
                notes.push(format!("stopped {name}: {why}"));
            }
            // Keep the entry while a process is still alive, so shutdown can still find it.
            let mut rt = self.rt.lock().unwrap();
            if rt.get(*name).is_some_and(|r| r.pid.is_none()) {
                rt.remove(*name);
            }
        }
        *self.cfg.write().unwrap() = Arc::new(new);
        drop(guards);
        Ok(notes)
    }

    /// Stop every process this core started. Docker containers are left as they are.
    pub async fn shutdown(self: &Arc<Self>) {
        self.shutting_down.store(true, Ordering::SeqCst);
        // In-flight starts see the flag within one readiness step and back out, so no
        // process gets spawned after the sweep below. Bounded: `compose up` cannot be cut short.
        let locks: Vec<_> = self.starts.lock().unwrap().values().cloned().collect();
        let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
        for l in locks {
            let _ = tokio::time::timeout_at(deadline, l.lock()).await;
        }
        let cfg = self.config();
        let default_grace = Duration::from_secs(DEFAULT_STOP_TIMEOUT);
        // Only processes carry a pid, whatever the config says now.
        let targets: Vec<(u32, Duration)> = self
            .rt
            .lock()
            .unwrap()
            .iter()
            .filter_map(|(name, r)| {
                let grace = cfg.services.get(name).map_or(default_grace, |s| s.stop_timeout);
                r.pid.map(|pid| (pid, grace))
            })
            .collect();
        let mut set = JoinSet::new();
        for (pid, grace) in targets {
            set.spawn(proc::terminate_group(pid, grace));
        }
        while set.join_next().await.is_some() {}
        self.session.update(|d| d.processes.retain(|_, p| proc::group_alive(p.pid)));
    }

    // ---- start -------------------------------------------------------------

    async fn start_one(self: &Arc<Self>, name: &str) -> OpResult {
        let stops_before = self.with_rt(name, |r| r.stop_seq);
        let lock = self.start_lock(name);
        let _guard = lock.lock().await;
        if self.shutting_down.load(Ordering::SeqCst) {
            return OpResult::failed(name, "PortKeep is shutting down", vec![]);
        }
        // Read the definition under the lock, so a reload that happened meanwhile counts.
        let cfg = self.config();
        let Some(svc) = cfg.services.get(name) else {
            return OpResult::failed(name, "not in config", vec![]);
        };

        // Let a stop in progress finish before starting again.
        let wait_until = Instant::now() + svc.stop_timeout + Duration::from_secs(5);
        while self.state_of(name) == State::Stopping && Instant::now() < wait_until {
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        if self.with_rt(name, |r| r.stop_seq) != stops_before {
            return OpResult::failed(name, "stopped before it was ready", vec![]);
        }
        if svc.kind != Kind::Process {
            let epoch = self.with_rt(name, |r| r.op_epoch);
            let st = Self::container_state(svc).await;
            self.apply_container_state(svc, st, epoch, false);
        }
        if self.state_of(name) == State::Running {
            return OpResult::ok(svc, " (already running)");
        }

        // A stop that arrives from here on cancels this start.
        self.with_rt(name, |r| {
            r.stop_requested = false;
            r.op_epoch += 1;
        });
        let res = match svc.kind {
            Kind::Process => self.start_process(svc).await,
            Kind::Docker | Kind::Compose => self.start_container(svc).await,
        };
        match res {
            Ok(()) => {
                // Report the port right away instead of waiting for the next poll.
                if let Some(p) = svc.port {
                    let open = if svc.kind == Kind::Process { health::port_open(p).await } else { health::port_serving(p).await };
                    self.with_rt(name, |r| {
                        r.port_open = open;
                        r.op_epoch += 1;
                    });
                }
                OpResult::ok(svc, "")
            }
            Err(e) => {
                let reason = e.to_string();
                let tail = self.tail(svc, 10, None).await;
                let stopped_by_user = self.with_rt(name, |r| {
                    if r.stop_requested {
                        r.state = State::Stopped;
                    } else {
                        r.state = State::Failed;
                        r.error = Some(reason.clone());
                    }
                    r.pid = None;
                    r.logs.push(&format!("── failed: {reason} ──"));
                    r.stop_requested
                });
                let reason = if stopped_by_user { "stopped before it was ready".into() } else { reason };
                OpResult::failed(name, &reason, tail)
            }
        }
    }

    async fn start_process(self: &Arc<Self>, svc: &Service) -> Result<()> {
        if !svc.dir.is_dir() {
            bail!("directory not found: {}", svc.dir.display());
        }
        if let Some(p) = svc.port {
            if health::port_open(p).await {
                bail!("port {p} is already in use by another program");
            }
        }
        let (mut child, outputs) = proc::spawn(svc).map_err(|e| anyhow!("could not launch: {e}"))?;
        let pid = child.id().ok_or_else(|| anyhow!("process exited immediately"))?;
        let (tx, rx) = watch::channel(false);
        let name = svc.name.clone();
        let (generation, seq) = self.with_rt(&name, |r| {
            r.generation += 1;
            r.state = State::Starting;
            r.pid = Some(pid);
            r.started_at = Some(SystemTime::now());
            r.error = None;
            r.note = None;
            r.exited = Some(rx.clone());
            r.logs.push(&format!("── start (pid {pid}) ──"));
            (r.generation, r.logs.next_seq())
        });
        for out in outputs {
            self.pipe_logs(&name, out);
        }
        let core = self.clone();
        let watch_name = name.clone();
        tokio::spawn(async move {
            let status = child.wait().await;
            let leftover = core.on_exit(&watch_name, generation, pid, &status);
            let _ = tx.send(true);
            // The leader died on its own: clean up anything it left in its group.
            if leftover {
                proc::terminate_group(pid, Duration::from_secs(5)).await;
            }
            if !proc::group_alive(pid) {
                core.session.gone(&watch_name, pid);
            }
        });
        // Recorded so a later launch can stop it if this core dies without cleaning up.
        if self.session.enabled()
            && let Some(started) = session::started_at(pid).await
            && self.with_rt(&name, |r| r.generation == generation && r.pid == Some(pid))
        {
            self.session.spawned(&name, pid, started);
        }

        match self.wait_ready(svc, Some(rx), seq, unix_now()).await {
            Ok(()) => {
                self.with_rt(&name, |r| {
                    if r.generation == generation && r.state == State::Starting {
                        r.state = State::Running;
                    }
                });
                Ok(())
            }
            Err(e) => {
                if proc::group_alive(pid) {
                    self.with_rt(&name, |r| {
                        if r.generation == generation {
                            r.state = State::Stopping;
                        }
                    });
                    proc::terminate_group(pid, svc.stop_timeout).await;
                }
                Err(e)
            }
        }
    }

    /// Returns whether the leader died on its own and left members in its group.
    fn on_exit(&self, name: &str, generation: u64, pid: u32, status: &std::io::Result<std::process::ExitStatus>) -> bool {
        let (success, desc) = describe_exit(status);
        let unexpected = self.with_rt(name, |r| {
            if r.generation != generation {
                return false;
            }
            r.pid = None;
            if r.state == State::Stopping || r.stop_requested {
                r.state = State::Stopped;
                r.logs.push("── stopped ──");
                return false;
            }
            r.logs.push(&format!("── {desc} ──"));
            if success && r.state == State::Running {
                r.state = State::Stopped;
                r.note = Some(desc.clone());
            } else {
                r.state = State::Failed;
                r.error = Some(desc.clone());
            }
            true
        });
        unexpected && proc::group_alive(pid)
    }

    fn pipe_logs(self: &Arc<Self>, name: &str, mut reader: Box<dyn AsyncRead + Unpin + Send>) {
        let core = self.clone();
        let name = name.to_string();
        tokio::spawn(async move {
            let mut chunk = [0u8; 8192];
            let mut pending: Vec<u8> = Vec::new();
            let mut after_cr = false;
            loop {
                let n = match reader.read(&mut chunk).await {
                    Ok(0) | Err(_) => break,
                    Ok(n) => n,
                };
                let mut lines = Vec::new();
                for &b in &chunk[..n] {
                    match b {
                        b'\n' => {
                            lines.push(String::from_utf8_lossy(&pending).into_owned());
                            pending.clear();
                            after_cr = false;
                        }
                        // A bare \r redraws the line (progress bars): keep only the last frame.
                        b'\r' => after_cr = true,
                        _ => {
                            if after_cr {
                                pending.clear();
                                after_cr = false;
                            }
                            if pending.len() < MAX_PENDING_LINE {
                                pending.push(b);
                            }
                        }
                    }
                }
                if !lines.is_empty() {
                    core.with_rt(&name, |r| lines.iter().for_each(|l| r.logs.push(l)));
                }
            }
            if !pending.is_empty() {
                core.log(&name, &String::from_utf8_lossy(&pending));
            }
        });
    }

    async fn start_container(self: &Arc<Self>, svc: &Service) -> Result<()> {
        let since = unix_now();
        self.with_rt(&svc.name, |r| {
            r.generation += 1;
            r.state = State::Starting;
            r.started_at = Some(SystemTime::now());
            r.error = None;
            r.note = None;
        });
        docker::start(svc).await.map_err(|e| anyhow!(e))?;
        match self.wait_ready(svc, None, 0, since).await {
            Ok(()) => {
                self.with_rt(&svc.name, |r| {
                    if r.state == State::Starting {
                        r.state = State::Running;
                    }
                });
                Ok(())
            }
            Err(e) => {
                let _ = docker::stop(svc).await;
                Err(e)
            }
        }
    }

    async fn container_state(svc: &Service) -> Result<Option<docker::CState>, String> {
        match svc.kind {
            Kind::Docker => docker::inspect(svc.container.as_deref().unwrap_or_default()).await,
            Kind::Compose => {
                let file = svc.compose_file.as_deref().unwrap_or(std::path::Path::new(""));
                let mut all = docker::compose_ps(file).await?;
                Ok(all.remove(svc.compose_service.as_deref().unwrap_or_default()))
            }
            Kind::Process => Ok(None),
        }
    }

    async fn wait_ready(
        &self,
        svc: &Service,
        exited: Option<watch::Receiver<bool>>,
        log_seq: u64,
        since_unix: u64,
    ) -> Result<()> {
        let ready = &svc.ready;
        let explicit = ready.port.is_some() || ready.http.is_some() || ready.log.is_some();
        let port = ready.port.or(if explicit { None } else { svc.port });
        let log_re = ready.log.as_deref().map(Regex::new).transpose()?;
        // With nothing to probe, a process counts as ready once it has stayed up briefly.
        let min_alive = if port.is_none() && ready.http.is_none() && log_re.is_none() && svc.kind == Kind::Process {
            Duration::from_secs(1)
        } else {
            Duration::ZERO
        };
        let timeout = svc.ready_timeout();
        let begin = Instant::now();
        let step = if svc.kind == Kind::Process { Duration::from_millis(250) } else { Duration::from_millis(1000) };

        let mut last_health: Option<String> = None;
        loop {
            if self.shutting_down.load(Ordering::SeqCst) {
                bail!("PortKeep is shutting down");
            }
            if self.with_rt(&svc.name, |r| r.stop_requested) {
                bail!("stopped before it was ready");
            }
            if let Some(rx) = &exited {
                if *rx.borrow() {
                    let why = self.with_rt(&svc.name, |r| r.error.clone()).unwrap_or_else(|| "exited".into());
                    bail!("{why} during startup");
                }
            }
            let mut healthy = true;
            if svc.kind != Kind::Process {
                match Self::container_state(svc).await {
                    Ok(Some(st)) if !st.running => bail!("container exited with code {} during startup", st.exit_code),
                    Ok(Some(st)) if st.health.as_deref() == Some("unhealthy") => bail!("container health check failed"),
                    Ok(Some(st)) => {
                        // An image HEALTHCHECK, when there is one, must pass too.
                        healthy = st.health.as_deref().is_none_or(|h| h == "healthy");
                        last_health = st.health;
                    }
                    Ok(None) => bail!("container not found"),
                    Err(e) => bail!(e),
                }
            }
            let mut ok = healthy && begin.elapsed() >= min_alive;
            if ok {
                if let Some(p) = port {
                    ok = if svc.kind == Kind::Process { health::port_open(p).await } else { health::port_serving(p).await };
                }
            }
            if ok {
                if let Some(url) = &ready.http {
                    ok = health::http_ok(url).await;
                }
            }
            if ok {
                if let Some(re) = &log_re {
                    ok = match svc.kind {
                        Kind::Process => self.with_rt(&svc.name, |r| r.logs.any_since(log_seq, re)),
                        _ => docker::logs(svc, 2000, Some(since_unix))
                            .await
                            .is_ok_and(|t| t.lines().any(|l| re.is_match(&logs::strip_ansi(l)))),
                    };
                }
            }
            if ok {
                return Ok(());
            }
            if begin.elapsed() >= timeout {
                let mut what = Vec::new();
                if let Some(p) = port {
                    what.push(format!("port {p}"));
                }
                if let Some(u) = &ready.http {
                    what.push(u.clone());
                }
                if let Some(l) = &ready.log {
                    what.push(format!("log /{l}/"));
                }
                if last_health.as_deref().is_some_and(|h| h != "healthy") {
                    what.push("container health check".into());
                }
                let what = if what.is_empty() { String::new() } else { format!(" (waiting for {})", what.join(", ")) };
                bail!("not ready after {}s{what}", timeout.as_secs());
            }
            tokio::time::sleep(step).await;
        }
    }

    // ---- stop --------------------------------------------------------------

    async fn stop_one(self: &Arc<Self>, cfg: &Config, name: &str, caller: Caller) -> OpResult {
        let Some(svc) = cfg.services.get(name) else {
            return OpResult::failed(name, "not in config", vec![]);
        };
        let res = match svc.kind {
            Kind::Process => self.stop_process(svc).await,
            Kind::Docker | Kind::Compose => self.stop_container(svc).await,
        };
        match res {
            Ok(was_running) => {
                let mut line = format!("ok {name}");
                if !was_running {
                    line.push_str(" (was not running)");
                }
                let still: Vec<String> = cfg
                    .dependents_of(name)
                    .into_iter()
                    .filter(|d| visible(cfg, d, caller) && matches!(self.state_of(d), State::Running | State::Starting))
                    .collect();
                if !still.is_empty() {
                    line.push_str(&format!(" (still running and needs it: {})", still.join(", ")));
                }
                OpResult { name: name.into(), ok: true, line, log_tail: vec![] }
            }
            Err(e) => OpResult::failed(name, &e.to_string(), vec![]),
        }
    }

    /// Returns whether there was something to stop.
    async fn stop_process(&self, svc: &Service) -> Result<bool> {
        let target = self.with_rt(&svc.name, |r| {
            r.stop_requested = true;
            r.stop_seq += 1;
            r.op_epoch += 1;
            // Any live pid gets stopped, including a Failed service whose group survived.
            match r.pid {
                Some(pid) => {
                    r.state = State::Stopping;
                    r.logs.push("── stopping ──");
                    Some((pid, r.exited.clone()))
                }
                _ => {
                    // Clear a failure once acknowledged by a stop.
                    r.state = State::Stopped;
                    r.error = None;
                    None
                }
            }
        });
        let Some((pid, exited)) = target else { return Ok(false) };
        proc::terminate_group(pid, svc.stop_timeout).await;
        if let Some(mut rx) = exited {
            let _ = tokio::time::timeout(Duration::from_secs(3), rx.wait_for(|v| *v)).await;
        }
        let survived = proc::group_alive(pid);
        self.with_rt(&svc.name, |r| {
            r.op_epoch += 1;
            if !survived {
                r.port_open = false;
            }
            if r.state == State::Stopping {
                r.state = if survived { State::Failed } else { State::Stopped };
                if survived {
                    r.error = Some(format!("process group {pid} did not exit"));
                } else {
                    r.pid = None;
                }
            }
        });
        if survived {
            bail!("process group {pid} did not exit");
        }
        self.session.gone(&svc.name, pid);
        Ok(true)
    }

    async fn stop_container(&self, svc: &Service) -> Result<bool> {
        // A start in progress may not have a running container yet; stop it anyway,
        // and the start sees `stop_requested` and backs out.
        let starting = self.state_of(&svc.name) == State::Starting;
        let running = match Self::container_state(svc).await {
            Ok(st) => starting || st.is_some_and(|s| s.running),
            Err(e) => bail!(e),
        };
        self.with_rt(&svc.name, |r| {
            r.stop_requested = true;
            r.stop_seq += 1;
            r.op_epoch += 1;
            if running {
                r.state = State::Stopping;
            }
        });
        if running {
            if let Err(e) = docker::stop(svc).await {
                if !starting {
                    self.with_rt(&svc.name, |r| r.state = State::Running);
                    bail!(e);
                }
            }
        }
        self.with_rt(&svc.name, |r| {
            r.op_epoch += 1;
            r.state = State::Stopped;
            r.error = None;
            r.started_at = None;
            r.port_open = false;
        });
        Ok(running)
    }

    // ---- logs and status polling ---------------------------------------------

    async fn tail(&self, svc: &Service, n: usize, re: Option<&Regex>) -> Vec<String> {
        match svc.kind {
            Kind::Process => self.with_rt(&svc.name, |r| r.logs.tail(n, re)),
            Kind::Docker | Kind::Compose => {
                let fetch = if re.is_some() { 5000 } else { n };
                match docker::logs(svc, fetch, None).await {
                    Ok(text) => logs::tail_text(&text, n, re),
                    Err(e) => vec![format!("(could not read docker logs: {e})")],
                }
            }
        }
    }

    pub fn spawn_monitor(self: &Arc<Self>) {
        let core = self.clone();
        tokio::spawn(async move {
            loop {
                core.poll().await;
                tokio::time::sleep(POLL_EVERY).await;
            }
        });
    }

    async fn poll(self: &Arc<Self>) {
        let cfg = self.config();
        let mut set = JoinSet::new();
        for svc in cfg.services.values() {
            if let Some(p) = svc.port {
                let name = svc.name.clone();
                let container = svc.kind != Kind::Process;
                let epoch = self.with_rt(&name, |r| r.op_epoch);
                set.spawn(async move {
                    let open = if container { health::port_serving(p).await } else { health::port_open(p).await };
                    (name, open, epoch)
                });
            }
        }
        let mut compose_files = BTreeMap::new();
        for svc in cfg.services.values() {
            match svc.kind {
                Kind::Docker => self.refresh_container(svc).await,
                Kind::Compose => {
                    if let Some(f) = &svc.compose_file {
                        compose_files.entry(f.clone()).or_insert_with(Vec::new).push(svc);
                    }
                }
                Kind::Process => {}
            }
        }
        for (file, svcs) in compose_files {
            let epochs: Vec<u64> = svcs.iter().map(|s| self.with_rt(&s.name, |r| r.op_epoch)).collect();
            let states = docker::compose_ps(&file).await;
            for (svc, epoch) in svcs.into_iter().zip(epochs) {
                let st = states.as_ref().map(|m| m.get(svc.compose_service.as_deref().unwrap_or_default()).cloned());
                self.apply_container_state(svc, st.map_err(Clone::clone), epoch, true);
            }
        }
        while let Some(Ok((name, open, epoch))) = set.join_next().await {
            self.with_rt(&name, |r| {
                if r.op_epoch == epoch {
                    r.port_open = open;
                }
            });
        }
    }

    async fn refresh_container(&self, svc: &Service) {
        let epoch = self.with_rt(&svc.name, |r| r.op_epoch);
        let st = Self::container_state(svc).await;
        self.apply_container_state(svc, st, epoch, true);
    }

    /// Apply a sampled container state. Skipped while a start holds the service's
    /// lock (`from_poll`), or when an operation changed the state since `epoch`.
    fn apply_container_state(&self, svc: &Service, st: Result<Option<docker::CState>, String>, epoch: u64, from_poll: bool) {
        if from_poll && self.start_lock(&svc.name).try_lock().is_err() {
            return;
        }
        self.with_rt(&svc.name, |r| {
            if r.op_epoch != epoch || matches!(r.state, State::Starting | State::Stopping) {
                return;
            }
            match st {
                Err(e) => {
                    r.note = Some(e);
                    if r.state == State::Running {
                        r.state = State::Stopped;
                    }
                }
                Ok(None) => {
                    r.note = (svc.kind == Kind::Docker).then(|| "container not found".into());
                    if r.state == State::Running {
                        r.state = State::Stopped;
                    }
                }
                Ok(Some(c)) if c.running => {
                    r.note = match c.health.as_deref() {
                        Some("unhealthy") => Some("health check failing".into()),
                        Some("starting") => Some("health check starting".into()),
                        _ => None,
                    };
                    if r.state != State::Running {
                        r.state = State::Running;
                        r.error = None;
                        r.stop_requested = false;
                        r.started_at.get_or_insert_with(SystemTime::now);
                    }
                }
                Ok(Some(c)) => {
                    r.note = None;
                    if r.state == State::Running {
                        if r.stop_requested || c.exit_code == 0 {
                            r.state = State::Stopped;
                        } else {
                            r.state = State::Failed;
                            r.error = Some(format!("container exited with code {}", c.exit_code));
                        }
                        r.started_at = None;
                    }
                }
            }
        });
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    /// Kills whatever a test started when it ends, also when it panics.
    struct Reaper(Arc<Core>);

    impl std::ops::Deref for Reaper {
        type Target = Arc<Core>;
        fn deref(&self) -> &Arc<Core> {
            &self.0
        }
    }

    impl Drop for Reaper {
        fn drop(&mut self) {
            for pid in self.0.rt.lock().unwrap().values().filter_map(|r| r.pid) {
                proc::signal_group(pid, true);
            }
        }
    }

    fn core(toml: &str) -> Reaper {
        let dir = std::env::temp_dir();
        Reaper(Core::new(Config::parse_str(toml, &dir).unwrap()))
    }

    /// What is listening on `port`, for diagnosing a collision.
    fn who_listens(port: u16) -> String {
        let out = std::process::Command::new("lsof").args(["-nP", &format!("-iTCP:{port}"), "-sTCP:LISTEN"]).output().unwrap();
        String::from_utf8_lossy(&out.stdout).into_owned()
    }

    /// A free port below the OS's ephemeral range, never given twice in a run, so
    /// it cannot collide with ports other tests get from `bind(0)`. Checked by
    /// connecting, not binding: on macOS a fresh listener can leak into a process
    /// another test spawns at that moment (close-on-exec is set after creation).
    fn free_port() -> u16 {
        static NEXT: std::sync::atomic::AtomicU16 = std::sync::atomic::AtomicU16::new(0);
        let base = 21000 + (std::process::id() % 200) as u16 * 50;
        let t = Duration::from_millis(200);
        loop {
            let p = base + NEXT.fetch_add(1, Ordering::SeqCst);
            let busy = |ip: std::net::IpAddr| std::net::TcpStream::connect_timeout(&(ip, p).into(), t).is_ok();
            if !busy([127, 0, 0, 1].into()) && !busy(std::net::Ipv6Addr::LOCALHOST.into()) {
                return p;
            }
        }
    }

    fn pids_matching(marker: &str) -> Vec<String> {
        let out = std::process::Command::new("pgrep").args(["-f", marker]).output().unwrap();
        String::from_utf8_lossy(&out.stdout).lines().map(String::from).collect()
    }

    #[tokio::test]
    async fn stop_kills_the_whole_process_tree() {
        // A shell that spawns two background children which would be orphaned by a plain kill.
        let marker = format!("pk-tree-{}", std::process::id());
        let c = core(&format!(
            "[services.tree]\ncmd = \"sh -c 'sleep 300; echo {marker}' & sh -c 'sleep 301; echo {marker}' & wait\"\n"
        ));
        let r = c.start("tree").await.unwrap();
        assert!(r[0].ok, "{:?}", r);
        // Two children plus the parent shell, whose command line also holds the marker.
        assert!(pids_matching(&marker).len() >= 2, "children should be running");
        let r = c.stop("tree").await.unwrap();
        assert!(r[0].ok, "{:?}", r);
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert!(pids_matching(&marker).is_empty(), "children survived the stop");
        assert_eq!(c.state_of("tree"), State::Stopped);
    }

    #[tokio::test]
    async fn start_waits_for_port_and_respects_dependencies() {
        let (p1, p2) = (free_port(), free_port());
        let c = core(&format!(
            r#"
            [services.db]
            cmd = "exec python3 -m http.server {p1} --bind 127.0.0.1"
            port = {p1}
            [services.api]
            cmd = "exec python3 -m http.server {p2} --bind 127.0.0.1"
            port = {p2}
            needs = ["db"]
            ready = {{ http = "http://127.0.0.1:{p2}/", timeout = 20 }}
            [groups]
            all = ["api", "db"]
        "#
        ));
        let r = c.start("api").await.unwrap();
        if r.iter().any(|x| x.line.contains("already in use")) {
            panic!("{:?}\n{}\n{}", r, who_listens(p1), who_listens(p2));
        }
        let lines: Vec<&str> = r.iter().map(|x| x.line.as_str()).collect();
        assert_eq!(lines, [format!("ok db :{p1}"), format!("ok api :{p2}")]);
        assert!(health::port_open(p2).await);

        let r = c.start("all").await.unwrap();
        assert!(r.iter().all(|x| x.line.contains("already running")), "{:?}", r);

        let r = c.stop("all").await.unwrap();
        let names: Vec<&str> = r.iter().map(|x| x.name.as_str()).collect();
        assert_eq!(names, ["api", "db"]);
        assert!(!health::port_open(p1).await && !health::port_open(p2).await);
    }

    #[tokio::test]
    async fn crash_during_startup_reports_log_tail() {
        let c = core("[services.bad]\ncmd = \"echo booting; echo 'Error: missing DATABASE_URL' >&2; exit 3\"\nport = 1\n");
        let r = c.start("bad").await.unwrap();
        assert!(!r[0].ok);
        assert!(r[0].line.contains("exited with code 3"), "{}", r[0].line);
        let boot = r[0].log_tail.iter().position(|l| l == "booting");
        let err = r[0].log_tail.iter().position(|l| l == "Error: missing DATABASE_URL");
        assert!(boot.is_some() && err.is_some() && boot < err, "stdout/stderr order lost: {:?}", r[0].log_tail);
        assert_eq!(c.state_of("bad"), State::Failed);
    }

    #[tokio::test]
    async fn readiness_timeout_kills_the_process() {
        let marker = format!("pk-slow-{}", std::process::id());
        let port = free_port();
        let c = core(&format!(
            "[services.slow]\ncmd = \"sh -c 'sleep 302; echo {marker}'\"\nport = {port}\nready = {{ timeout = 1 }}\nstop_timeout = 1\n"
        ));
        let r = c.start("slow").await.unwrap();
        assert!(!r[0].ok);
        assert!(r[0].line.contains("not ready after 1s"), "{}", r[0].line);
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert!(pids_matching(&marker).is_empty());
    }

    #[tokio::test]
    async fn log_readiness_and_grep() {
        let c = core("[services.chatty]\ncmd = \"echo warming; sleep 0.3; echo '\\u001b[32mREADY\\u001b[0m on 4000'; sleep 30\"\nready = { log = \"READY on\", timeout = 10 }\nstop_timeout = 1\n");
        let r = c.start("chatty").await.unwrap();
        assert!(r[0].ok, "{:?}", r);
        let lines = c.logs("chatty", 5, Some("^ready on")).await.unwrap();
        assert_eq!(lines, ["READY on 4000"]);
        c.stop("chatty").await.unwrap();
    }

    #[tokio::test]
    async fn stop_during_start_cancels_it() {
        let marker = format!("pk-cancel-{}", std::process::id());
        let c = core(&format!(
            "[services.slow]\ncmd = \"sh -c 'sleep 304; echo {marker}'\"\nready = {{ log = \"never printed\", timeout = 30 }}\nstop_timeout = 1\n"
        ));
        let c2 = c.clone();
        let start = tokio::spawn(async move { c2.start("slow").await.unwrap() });
        let until = Instant::now() + Duration::from_secs(10);
        while c.state_of("slow") != State::Starting && Instant::now() < until {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert_eq!(c.state_of("slow"), State::Starting);
        let r = c.stop("slow").await.unwrap();
        assert!(r[0].ok, "{:?}", r);
        let r = start.await.unwrap();
        assert!(r[0].line.contains("stopped before it was ready"), "{}", r[0].line);
        assert_eq!(c.state_of("slow"), State::Stopped);
        assert!(pids_matching(&marker).is_empty());
    }

    #[tokio::test]
    async fn failure_after_an_earlier_stop_is_still_a_failure() {
        let port = free_port();
        let c = core(&format!("[services.web]\ncmd = \"exec python3 -m http.server {port} --bind 127.0.0.1\"\nport = {port}\n"));
        assert!(c.start("web").await.unwrap()[0].ok);
        assert!(c.stop("web").await.unwrap()[0].ok);
        let _taken = std::net::TcpListener::bind(("127.0.0.1", port)).unwrap();
        let r = c.start("web").await.unwrap();
        assert!(r[0].line.contains("already in use"), "{}", r[0].line);
        assert_eq!(c.state_of("web"), State::Failed);
    }

    #[tokio::test]
    async fn stop_also_kills_children_that_left_the_group() {
        // A child that calls setsid() escapes killpg; the descendant sweep must catch it.
        let marker = format!("pk-setsid-{}", std::process::id());
        let c = core(&format!(
            "[services.esc]\ncmd = \"python3 -c \\\"import subprocess,time; subprocess.Popen(['sh','-c','sleep 305; echo {marker}'], start_new_session=True); time.sleep(60)\\\"\"\nstop_timeout = 1\n"
        ));
        assert!(c.start("esc").await.unwrap()[0].ok);
        assert!(!pids_matching(&marker).is_empty(), "escaped child should be running");
        assert!(c.stop("esc").await.unwrap()[0].ok);
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert!(pids_matching(&marker).is_empty(), "escaped child survived the stop");
    }

    #[tokio::test]
    async fn shutdown_stops_processes_and_blocks_new_starts() {
        let marker = format!("pk-shutdown-{}", std::process::id());
        let c = core(&format!("[services.a]\ncmd = \"sh -c 'sleep 306; echo {marker}'\"\nstop_timeout = 1\n"));
        assert!(c.start("a").await.unwrap()[0].ok);
        c.shutdown().await;
        assert!(pids_matching(&marker).is_empty());
        let r = c.start("a").await.unwrap();
        assert!(r[0].line.contains("shutting down"), "{}", r[0].line);
    }

    #[tokio::test]
    async fn reload_stops_removed_services_and_clears_port() {
        let port = free_port();
        let dir = std::env::temp_dir().join(format!("pk-reload-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("config.toml");
        std::fs::write(&path, format!("[services.web]\ncmd = \"exec python3 -m http.server {port} --bind 127.0.0.1\"\nport = {port}\n")).unwrap();
        let c = Reaper(Core::new(Config::load(&path).unwrap()));
        assert!(c.start("web").await.unwrap()[0].ok);
        c.with_rt("web", |r| r.port_open = true);
        assert!(c.stop("web").await.unwrap()[0].ok);
        assert!(!c.snapshot().services[0].port_open, "port_open should clear on stop");
        let r = c.start("web").await.unwrap();
        assert!(r[0].ok, "{:?}", r);
        std::fs::write(&path, "[services.other]\ncmd = \"true\"\n").unwrap();
        let notes = c.reload().await.unwrap();
        assert_eq!(notes, ["stopped web: removed from config"]);
        assert!(!health::port_open(port).await);
        std::fs::remove_dir_all(&dir).ok();
    }

    #[tokio::test]
    async fn agents_cannot_see_or_control_hidden_services() {
        let (p1, p2) = (free_port(), free_port());
        let c = core(&format!(
            r#"
            [services.secret-db]
            cmd = "exec python3 -m http.server {p1} --bind 127.0.0.1"
            port = {p1}
            ai = false
            [services.api]
            cmd = "exec python3 -m http.server {p2} --bind 127.0.0.1"
            port = {p2}
            needs = ["secret-db"]
            [groups]
            all = ["api", "secret-db"]
            hidden = ["secret-db"]
        "#
        ));
        let a = Caller::Agent;
        let snap = c.snapshot_as(a);
        assert_eq!(snap.services.iter().map(|s| s.name.as_str()).collect::<Vec<_>>(), ["api"]);
        assert!(snap.services[0].needs.is_empty());
        assert_eq!(snap.groups.keys().collect::<Vec<_>>(), ["all"]);
        assert!(c.start_as("secret-db", a).await.is_err());
        assert!(c.start_as("hidden", a).await.is_err());
        assert!(c.logs_as("secret-db", 5, None, a).await.is_err());
        // Starting a visible service still starts what it needs, without naming it.
        let r = c.start_as("api", a).await.unwrap();
        assert_eq!(r.iter().map(|x| x.line.as_str()).collect::<Vec<_>>(), [format!("ok api :{p2}")]);
        assert_eq!(c.state_of("secret-db"), State::Running);
        // Stopping the group as an agent leaves the hidden member alone.
        let r = c.stop_as("all", a).await.unwrap();
        assert_eq!(r.len(), 1);
        assert_eq!(c.state_of("secret-db"), State::Running);
        c.stop("all").await.unwrap();
    }

    #[tokio::test]
    async fn port_conflict_is_reported() {
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = l.local_addr().unwrap().port();
        let c = core(&format!("[services.web]\ncmd = \"sleep 5\"\nport = {port}\n"));
        let r = c.start("web").await.unwrap();
        assert!(r[0].line.contains("already in use"), "{}", r[0].line);
    }

    // ---- session restore -------------------------------------------------------

    fn session_path(test: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("pk-restore-{}-{test}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir.join("session.json")
    }

    fn core_saving(toml: &str, path: &std::path::Path) -> Reaper {
        let cfg = Config::parse_str(toml, &std::env::temp_dir()).unwrap();
        Reaper(Core::with_session(cfg, Session::open_at(path, std::path::Path::new("/test.toml")).unwrap()))
    }

    fn saved(path: &std::path::Path) -> session::SessionFile {
        session::load(path).unwrap()
    }

    fn wanted(path: &std::path::Path) -> Vec<String> {
        saved(path).wanted.into_iter().collect()
    }

    fn write_wanted(path: &std::path::Path, names: &[&str]) {
        let data = session::SessionFile { wanted: names.iter().map(|s| s.to_string()).collect(), ..Default::default() };
        session::save(path, &data).unwrap();
    }

    async fn until(what: &str, secs: u64, mut f: impl FnMut() -> bool) {
        let end = Instant::now() + Duration::from_secs(secs);
        while !f() {
            assert!(Instant::now() < end, "timed out waiting for {what}");
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }

    fn two_servers(p1: u16, p2: u16, mode: &str) -> String {
        format!(
            r#"
            [services.db]
            cmd = "exec python3 -m http.server {p1} --bind 127.0.0.1"
            port = {p1}
            stop_timeout = 1
            [services.api]
            cmd = "exec python3 -m http.server {p2} --bind 127.0.0.1"
            port = {p2}
            needs = ["db"]
            stop_timeout = 1
            [settings]
            restore_on_launch = "{mode}"
        "#
        )
    }

    #[tokio::test]
    async fn saved_session_records_intent_not_observation() {
        let path = session_path("intent");
        let (p1, p2) = (free_port(), free_port());
        let toml = format!(
            "{}\n[services.idle]\ncmd = \"sleep 300\"\nstop_timeout = 1\n[services.bad]\ncmd = \"exit 1\"\n",
            two_servers(p1, p2, "ask")
        );
        let c = core_saving(&toml, &path);
        // Dependencies count as wanted: they keep running after what needed them stops.
        assert!(c.start("api").await.unwrap().iter().all(|r| r.ok));
        assert_eq!(wanted(&path), ["api", "db"]);
        assert!(c.start("idle").await.unwrap()[0].ok);
        assert_eq!(saved(&path).processes.keys().collect::<Vec<_>>(), ["api", "db", "idle"]);

        // A crash is not a stop: still wanted, and its process is no longer tracked.
        let pid = c.with_rt("idle", |r| r.pid).unwrap();
        proc::signal_group(pid, true);
        until("idle to fail", 5, || c.state_of("idle") == State::Failed).await;
        until("idle to be forgotten", 5, || !saved(&path).processes.contains_key("idle")).await;
        assert_eq!(wanted(&path), ["api", "db", "idle"]);

        // A start that fails still says what the user asked for.
        assert!(!c.start("bad").await.unwrap()[0].ok);
        assert!(wanted(&path).contains(&"bad".to_string()));

        // Stopping on purpose drops it, also when acknowledging a failure.
        c.stop("api").await.unwrap();
        c.stop("bad").await.unwrap();
        assert_eq!(wanted(&path), ["db", "idle"]);
        assert_eq!(saved(&path).processes.keys().collect::<Vec<_>>(), ["db"]);

        // Quitting stops the processes but keeps the wanted set for the next launch.
        c.shutdown().await;
        assert_eq!(wanted(&path), ["db", "idle"]);
        assert!(saved(&path).processes.is_empty());
        std::fs::remove_dir_all(path.parent().unwrap()).ok();
    }

    #[tokio::test]
    async fn launch_always_restores_in_dependency_order_and_skips_removed_services() {
        let path = session_path("always");
        write_wanted(&path, &["api", "db", "removed"]);
        let (p1, p2) = (free_port(), free_port());
        let c = core_saving(&two_servers(p1, p2, "always"), &path);
        let launch = c.launch().await;
        assert_eq!((launch.mode, launch.restore.clone(), launch.skipped.clone()), (Restore::Always, vec!["db".into(), "api".into()], vec!["removed".into()]));
        assert_eq!(wanted(&path), ["api", "db"]);
        let r = c.restore().await.unwrap();
        assert_eq!(r.iter().map(|x| x.line.as_str()).collect::<Vec<_>>(), [format!("ok db :{p1}"), format!("ok api :{p2}")]);
        assert!(c.snapshot().restore.offer.is_empty());
        assert!(c.restore().await.unwrap().is_empty(), "a second restore has nothing left to do");
        c.stop("api").await.unwrap();
        c.stop("db").await.unwrap();
        std::fs::remove_dir_all(path.parent().unwrap()).ok();
    }

    #[tokio::test]
    async fn launch_ask_offers_until_restored_started_or_dismissed() {
        let path = session_path("ask");
        write_wanted(&path, &["api", "db"]);
        let (p1, p2) = (free_port(), free_port());
        let c = core_saving(&two_servers(p1, p2, "ask"), &path);
        c.launch().await;
        assert_eq!(c.state_of("db"), State::Stopped);
        assert_eq!(c.snapshot().restore.offer, ["db", "api"]);
        assert!(c.snapshot_as(Caller::Agent).restore.offer.is_empty(), "agents are not offered a restore");
        // Starting a saved service by hand takes it out of the offer.
        assert!(c.start("db").await.unwrap()[0].ok);
        assert_eq!(c.snapshot().restore.offer, ["api"]);
        // Dismissing forgets what is not running, and keeps what is.
        assert_eq!(c.dismiss_restore(), ["api"]);
        assert!(c.snapshot().restore.offer.is_empty());
        assert_eq!(wanted(&path), ["db"]);
        c.stop("db").await.unwrap();

        // Unanswered, the offer survives another launch; restoring it starts everything.
        write_wanted(&path, &["api", "db"]);
        drop(c);
        let c = core_saving(&two_servers(p1, p2, "ask"), &path);
        c.launch().await;
        let r = c.restore().await.unwrap();
        assert!(r.iter().all(|x| x.ok) && r.len() == 2, "{r:?}");
        assert_eq!(c.state_of("api"), State::Running);
        c.stop("api").await.unwrap();
        c.stop("db").await.unwrap();
        std::fs::remove_dir_all(path.parent().unwrap()).ok();
    }

    #[tokio::test]
    async fn launch_never_starts_nothing_and_forgets_the_session() {
        let path = session_path("never");
        write_wanted(&path, &["api", "db"]);
        let c = core_saving(&two_servers(free_port(), free_port(), "never"), &path);
        let launch = c.launch().await;
        assert_eq!(launch.mode, Restore::Never);
        assert!(c.snapshot().restore.offer.is_empty());
        assert!(c.restore().await.unwrap().is_empty());
        assert_eq!(c.state_of("db"), State::Stopped);
        assert!(wanted(&path).is_empty());
        std::fs::remove_dir_all(path.parent().unwrap()).ok();
    }

    #[tokio::test]
    async fn restore_skips_only_what_needs_a_failed_service() {
        let path = session_path("deps");
        write_wanted(&path, &["bad", "needs-bad", "fine"]);
        let toml = "[services.bad]\ncmd = \"exit 1\"\n[services.needs-bad]\ncmd = \"sleep 300\"\nneeds = [\"bad\"]\n[services.fine]\ncmd = \"sleep 300\"\nstop_timeout = 1\n[settings]\nrestore_on_launch = \"always\"\n";
        let c = core_saving(toml, &path);
        c.launch().await;
        let r = c.restore().await.unwrap();
        let lines: Vec<&str> = r.iter().map(|x| x.line.as_str()).collect();
        assert!(lines[0].starts_with("failed bad:"), "{lines:?}");
        assert_eq!(&lines[1..], ["ok fine", "failed needs-bad: not started: bad failed"]);
        assert_eq!(c.state_of("needs-bad"), State::Stopped);
        // Still wanted: a failure is not a stop.
        assert_eq!(wanted(&path), ["bad", "fine", "needs-bad"]);
        c.stop("fine").await.unwrap();
        std::fs::remove_dir_all(path.parent().unwrap()).ok();
    }

    #[tokio::test]
    async fn a_service_stopped_during_a_restore_is_not_started_by_it() {
        let path = session_path("stop-during");
        write_wanted(&path, &["slow", "web"]);
        let toml = "[services.slow]\ncmd = \"sleep 1; echo up; sleep 300\"\nready = { log = \"up\", timeout = 10 }\nstop_timeout = 1\n[services.web]\ncmd = \"sleep 300\"\nstop_timeout = 1\n[settings]\nrestore_on_launch = \"always\"\n";
        let c = core_saving(toml, &path);
        c.launch().await;
        let c2 = c.clone();
        let restore = tokio::spawn(async move { c2.restore().await.unwrap() });
        until("slow to start", 5, || c.state_of("slow") == State::Starting).await;
        assert!(c.stop("web").await.unwrap()[0].line.contains("was not running"));
        let r = restore.await.unwrap();
        assert_eq!(r.iter().map(|x| x.line.as_str()).collect::<Vec<_>>(), ["ok slow"]);
        assert_eq!(c.state_of("web"), State::Stopped);
        assert_eq!(wanted(&path), ["slow"]);
        c.stop("slow").await.unwrap();
        std::fs::remove_dir_all(path.parent().unwrap()).ok();
    }

    #[tokio::test]
    async fn launch_stops_processes_a_crashed_core_left_behind() {
        let path_a = session_path("crash-a");
        let path_b = session_path("crash-b");
        let port = free_port();
        let toml = format!(
            "[services.web]\ncmd = \"exec python3 -m http.server {port} --bind 127.0.0.1\"\nport = {port}\nstop_timeout = 1\n[settings]\nrestore_on_launch = \"always\"\n"
        );
        let a = core_saving(&toml, &path_a);
        assert!(a.start("web").await.unwrap()[0].ok);
        let old_pid = a.with_rt("web", |r| r.pid).unwrap();
        // Core A "crashes": no shutdown. Core B finds its file, plus an entry whose pid
        // is alive (this test process) but whose start time does not match.
        let mut file = saved(&path_a);
        file.processes.insert("other".into(), session::Spawned { pid: std::process::id(), started: "not ours".into() });
        session::save(&path_b, &file).unwrap();
        let b = core_saving(&toml, &path_b);
        let launch = b.launch().await;
        assert_eq!(launch.leftovers, ["web"]);
        assert_eq!(b.state_of("web"), State::Stopping);
        // The restore waits for the leftover to go, then starts a fresh one on the same port.
        let r = b.restore().await.unwrap();
        assert!(r[0].ok, "{r:?}");
        let new_pid = b.with_rt("web", |r| r.pid).unwrap();
        assert_ne!(new_pid, old_pid);
        assert!(!proc::group_alive(old_pid));
        assert_eq!(saved(&path_b).processes.keys().collect::<Vec<_>>(), ["web"]);
        b.stop("web").await.unwrap();
        std::fs::remove_dir_all(path_a.parent().unwrap()).ok();
        std::fs::remove_dir_all(path_b.parent().unwrap()).ok();
    }

    #[tokio::test]
    async fn missing_dir_is_reported() {
        let c = core("[services.x]\ncmd = \"true\"\ndir = \"/definitely/not/here\"\n");
        let r = c.start("x").await.unwrap();
        assert!(r[0].line.contains("directory not found"));
    }
}
