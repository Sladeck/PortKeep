//! The supervisor: owns service state, starts and stops services, keeps status current.

use crate::config::{Config, DEFAULT_STOP_TIMEOUT, Kind, Restore, Service};
use crate::logs::{self, LogBuf};
use crate::memory::{self, Entry, MIB, Plan};
use crate::session::{self, Session};
use crate::{docker, health, proc};
use anyhow::{Result, anyhow, bail};
use regex::Regex;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tokio::io::{AsyncRead, AsyncReadExt};
use tokio::sync::watch;
use tokio::task::JoinSet;

const POLL_EVERY: Duration = Duration::from_secs(2);
/// Memory is sampled less often than state: `docker stats` alone takes two seconds.
const MEM_EVERY: Duration = Duration::from_secs(10);
/// Budget lines kept for the app to show as toasts.
const MAX_EVENTS: usize = 50;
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
    /// Bytes at the last memory sample; `None` when not active or not measured.
    mem: Option<u64>,
    /// Last non-zero sample, kept after a stop: the estimate for the next start.
    last_mem: Option<u64>,
    /// Last start, restart, log view, or connection seen on its port.
    last_used: Option<Instant>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OpResult {
    pub name: String,
    pub ok: bool,
    pub line: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub log_tail: Vec<String>,
    /// A memory budget line (a stop to make room, or why none was possible).
    /// It is also in the budget events, which is where the app shows it.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub budget: bool,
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

/// The services of several names, each a service or a group, once each.
fn expand_all(cfg: &Config, names: &[String], caller: Caller) -> Result<Vec<String>> {
    if names.is_empty() {
        bail!("no service chosen");
    }
    let mut out: Vec<String> = Vec::new();
    for n in names {
        for s in expand_for(cfg, n, caller)? {
            if !out.contains(&s) {
                out.push(s);
            }
        }
    }
    Ok(out)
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
        OpResult { name: svc.name.clone(), ok: true, line: format!("ok {}{port}{suffix}", svc.name), log_tail: vec![], budget: false }
    }
    fn failed(name: &str, reason: &str, log_tail: Vec<String>) -> Self {
        OpResult { name: name.into(), ok: false, line: format!("failed {name}: {reason}"), log_tail, budget: false }
    }
    fn budget(name: &str, line: String) -> Self {
        OpResult { name: name.into(), ok: true, line, log_tail: vec![], budget: true }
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
    /// Measured at the last memory sample, while running, starting or stopping.
    #[serde(default)]
    pub memory_bytes: Option<u64>,
    /// Seconds since the last start, restart, log view or connection on its port.
    #[serde(default)]
    pub last_used_secs: Option<u64>,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct Snapshot {
    pub config_path: String,
    pub services: Vec<ServiceStatus>,
    pub groups: BTreeMap<String, Vec<String>>,
    /// Empty for agents: restoring is the user's call.
    #[serde(default)]
    pub restore: RestoreStatus,
    #[serde(default)]
    pub memory: MemoryStatus,
    /// Starred services, in the config. Empty for agents.
    #[serde(default)]
    pub favourites: Vec<String>,
}

#[derive(Debug, Default, Serialize, Deserialize)]
pub struct MemoryStatus {
    pub budget_mb: Option<u64>,
    /// All active services, hidden ones included.
    pub used_bytes: u64,
    /// Set while the budget cannot be met even after stopping everything allowed.
    #[serde(default)]
    pub over: Option<String>,
    /// Recent budget lines, oldest first. Empty for agents.
    #[serde(default)]
    pub events: Vec<BudgetEvent>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BudgetEvent {
    pub seq: u64,
    pub line: String,
}

#[derive(Default)]
struct Budget {
    events: VecDeque<BudgetEvent>,
    next_seq: u64,
    /// Why the budget cannot be met, while that is so.
    over: Option<String>,
    /// Services whose budget stop failed. Not planned again while they keep running,
    /// so a stop that keeps failing is not retried (and reported) every sample.
    failed: BTreeSet<String>,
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
    /// Held while planning and carrying out budget stops, so two plans never overlap.
    budget_lock: tokio::sync::Mutex<()>,
    budget: Mutex<Budget>,
    /// Services in a start or restore under way, with how many starts hold them.
    in_flight: Mutex<HashMap<String, usize>>,
    /// Set once the connection table has been read: before that, every service looks unused.
    traffic_seen: AtomicBool,
    favourites: crate::favourites::Favourites,
}

/// Marks services as part of a start in progress until dropped.
struct Flight<'a> {
    core: &'a Core,
    names: Vec<String>,
}

impl Drop for Flight<'_> {
    fn drop(&mut self) {
        let mut m = self.core.in_flight.lock().unwrap();
        for n in &self.names {
            if let Some(c) = m.get_mut(n) {
                *c -= 1;
                if *c == 0 {
                    m.remove(n);
                }
            }
        }
    }
}

fn is_active(s: State) -> bool {
    matches!(s, State::Running | State::Starting | State::Stopping)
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
        // Beside the session file; a core that saves no session saves no favourites either.
        let favourites = match session.file_path() {
            Some(p) => crate::favourites::Favourites::beside(p),
            None => crate::favourites::Favourites::none(),
        };
        Arc::new(Core {
            favourites,
            cfg: RwLock::new(Arc::new(cfg)),
            rt: Mutex::default(),
            starts: Mutex::default(),
            shutting_down: AtomicBool::new(false),
            session,
            budget_lock: tokio::sync::Mutex::new(()),
            budget: Mutex::default(),
            in_flight: Mutex::default(),
            traffic_seen: AtomicBool::new(false),
        })
    }

    pub fn config(&self) -> Arc<Config> {
        self.cfg.read().unwrap().clone()
    }

    pub fn state(&self, name: &str) -> State {
        self.state_of(name)
    }

    /// Star or unstar a service, for the app.
    pub fn set_favourite(&self, name: &str, on: bool) -> Result<()> {
        if !self.config().services.contains_key(name) {
            bail!("unknown service '{name}'");
        }
        self.favourites.set(name, on).map_err(|e| anyhow!("cannot save favourites: {e}"))
    }

    /// Process ids of the services this core started; each leads its process group.
    pub fn managed_pids(&self) -> std::collections::HashSet<u32> {
        self.rt.lock().unwrap().values().filter_map(|r| r.pid).collect()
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
        let chain = cfg.start_order(targets);
        let _flight = self.fly(&chain);
        let (mut out, _) = self.make_room(cfg, &chain, name, caller, true).await;
        for s in chain {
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

    /// Stop every service that is not stopped, dependents first: the desktop
    /// tray's Stop all. Like any stop by the user, they are no longer wanted.
    pub async fn stop_all(self: &Arc<Self>) -> Vec<OpResult> {
        let cfg = self.config();
        let targets: Vec<String> =
            cfg.services.keys().filter(|n| self.state_of(n) != State::Stopped).cloned().collect();
        self.session.unwant(&cfg.stop_order(&targets));
        self.stop_targets(&cfg, &targets, Caller::User).await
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
        self.start_batch(&cfg, &targets, Caller::User, false).await
    }

    /// Start several services and groups at once, dependencies first. Unlike a single
    /// start, a failure skips only what depends on it: the others still start.
    pub async fn start_many_as(self: &Arc<Self>, names: &[String], caller: Caller) -> Result<Vec<OpResult>> {
        let cfg = self.config();
        let targets = expand_all(&cfg, names, caller)?;
        self.want(&cfg.start_order(&targets));
        Ok(self.start_batch(&cfg, &targets, caller, true).await)
    }

    /// Start every service, dependencies first and within the memory budget.
    pub async fn start_all_as(self: &Arc<Self>, caller: Caller) -> Result<Vec<OpResult>> {
        let cfg = self.config();
        let names: Vec<String> = cfg.services.keys().filter(|n| visible(&cfg, n, caller)).cloned().collect();
        self.start_many_as(&names, caller).await
    }

    /// Stop several services and groups at once, dependents first.
    pub async fn stop_many_as(self: &Arc<Self>, names: &[String], caller: Caller) -> Result<Vec<OpResult>> {
        let cfg = self.config();
        let targets = expand_all(&cfg, names, caller)?;
        self.session.unwant(&cfg.stop_order(&targets));
        Ok(self.stop_targets(&cfg, &targets, caller).await)
    }

    /// Start `targets` and what they need, target by target in dependency order. A
    /// failure skips only what depends on it. The batch counts as one start for the
    /// budget: making room for a later target never stops what an earlier one just
    /// started. A target the user stops meanwhile is skipped. `loud`: report targets
    /// that were already running too.
    async fn start_batch(self: &Arc<Self>, cfg: &Config, targets: &[String], caller: Caller, loud: bool) -> Vec<OpResult> {
        let mut done = BTreeSet::new();
        let mut failed = BTreeSet::new();
        let mut out = Vec::new();
        // Where the batch said the budget can't be met: said once, with the latest figures.
        let mut over_at: Option<usize> = None;
        let _flight = self.fly(&cfg.start_order(targets));
        for t in cfg.start_order(targets).into_iter().filter(|n| targets.contains(n)) {
            if self.shutting_down.load(Ordering::SeqCst) {
                break;
            }
            if !self.session.is_wanted(&t) {
                continue;
            }
            let chain = cfg.start_order(std::slice::from_ref(&t));
            self.want(&chain);
            let (room, over) = self.make_room(cfg, &chain, &t, caller, over_at.is_none()).await;
            match (over, over_at) {
                (true, Some(i)) => out.splice(i..=i, room).for_each(drop),
                (true, None) => {
                    over_at = Some(out.len());
                    out.extend(room);
                }
                (false, _) => out.extend(room),
            }
            for s in chain {
                if !done.insert(s.clone()) {
                    continue;
                }
                let shown = visible(cfg, &s, caller);
                if let Some(dep) = cfg.services[&s].needs.iter().find(|n| failed.contains(*n)) {
                    let dep = if visible(cfg, dep, caller) { dep.as_str() } else { "a service it needs" };
                    if shown {
                        out.push(OpResult::failed(&s, &format!("not started: {dep} failed"), vec![]));
                    }
                    failed.insert(s);
                    continue;
                }
                let was_running = self.state_of(&s) == State::Running;
                let r = self.start_one(&s).await;
                if !r.ok {
                    failed.insert(s);
                    if shown {
                        out.push(r);
                    }
                } else if shown && (!was_running || (loud && targets.contains(&s))) {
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
        self.touch(name);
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
                    memory_bytes: r.filter(|_| is_active(state)).and_then(|r| r.mem),
                    last_used_secs: r.and_then(|r| r.last_used).map(|t| t.elapsed().as_secs()),
                }
            })
            .collect();
        let used_bytes =
            rt.iter().filter(|(n, r)| cfg.services.contains_key(*n) && is_active(r.state)).filter_map(|(_, r)| r.mem).sum();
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
        let budget = self.budget.lock().unwrap();
        let memory = MemoryStatus {
            budget_mb: cfg.settings.memory_budget_mb,
            used_bytes,
            over: budget.over.clone(),
            events: if caller == Caller::User { budget.events.iter().cloned().collect() } else { vec![] },
        };
        let favourites = if caller == Caller::User {
            self.favourites.list().into_iter().filter(|n| cfg.services.contains_key(n)).collect()
        } else {
            vec![]
        };
        Snapshot { config_path: cfg.path.display().to_string(), services, groups, restore, memory, favourites }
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
        self.session.release();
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
            self.touch(name);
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
                self.touch(name);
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
                OpResult { name: name.into(), ok: true, line, log_tail: vec![], budget: false }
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

    // ---- memory budget -----------------------------------------------------

    /// The service was used just now: started, restarted, its logs read, or a
    /// connection seen on its port.
    fn touch(&self, name: &str) {
        self.with_rt(name, |r| r.last_used = Some(Instant::now()));
    }

    fn fly(&self, names: &[String]) -> Flight<'_> {
        let mut m = self.in_flight.lock().unwrap();
        for n in names {
            *m.entry(n.clone()).or_default() += 1;
        }
        Flight { core: self, names: names.to_vec() }
    }

    fn in_flight_names(&self) -> BTreeSet<String> {
        self.in_flight.lock().unwrap().keys().cloned().collect()
    }

    fn entries(cfg: &Config, rt: &HashMap<String, Runtime>) -> Vec<Entry> {
        cfg.services
            .keys()
            .map(|n| {
                let r = rt.get(n);
                let state = r.map(|r| r.state).unwrap_or_default();
                let active = is_active(state);
                Entry {
                    name: n.clone(),
                    active,
                    running: state == State::Running,
                    // Not measured yet (just started): the last sample before is the best guess.
                    mem: if active { r.and_then(|r| r.mem.filter(|m| *m > 0).or(r.last_mem)).unwrap_or(0) } else { 0 },
                    last_used: r.and_then(|r| r.last_used),
                }
            })
            .collect()
    }

    /// Log a budget line and keep it for the app.
    fn budget_event(&self, line: &str) {
        out!("memory budget: {line}");
        let mut b = self.budget.lock().unwrap();
        let seq = b.next_seq;
        b.next_seq += 1;
        b.events.push_back(BudgetEvent { seq, line: line.to_string() });
        if b.events.len() > MAX_EVENTS {
            b.events.pop_front();
        }
    }

    /// Record that the budget cannot be met. Logged when that becomes true, and always
    /// when `force` (a start asked); never once per sample.
    fn budget_over(&self, line: String, force: bool) {
        let was = self.budget.lock().unwrap().over.replace(line.clone()).is_some();
        if force || !was {
            self.budget_event(&line);
        }
    }

    /// Failed budget stops of services still running; the others are forgotten.
    fn failed_stops(&self) -> BTreeSet<String> {
        // Never hold the budget lock while taking the runtime lock: snapshot nests them the other way.
        let failed = self.budget.lock().unwrap().failed.clone();
        let still: BTreeSet<String> = failed.into_iter().filter(|n| self.state_of(n) == State::Running).collect();
        self.budget.lock().unwrap().failed.retain(|n| still.contains(n));
        still
    }

    fn budget_fits(&self) {
        self.budget.lock().unwrap().over = None;
    }

    /// Before a start: stop least recently used services until `chain` (the services
    /// being started and what they need) fits, using what each used when it last ran.
    /// The second value says the budget can't be met: the first is then the one line
    /// that says so. `tell` makes that an event even if it was already said.
    async fn make_room(
        self: &Arc<Self>,
        cfg: &Config,
        chain: &[String],
        target: &str,
        caller: Caller,
        tell: bool,
    ) -> (Vec<OpResult>, bool) {
        let Some(budget) = cfg.settings.memory_budget_mb.map(|mb| mb.saturating_mul(MIB)) else { return (vec![], false) };
        if self.shutting_down.load(Ordering::SeqCst) {
            return (vec![], false);
        }
        let _g = self.budget_lock.lock().await;
        let (entries, extra) = {
            let rt = self.rt.lock().unwrap();
            let entries = Self::entries(cfg, &rt);
            let idle = |n: &String| entries.iter().any(|e| e.name == *n && !e.active);
            let extra: u64 = chain.iter().filter(|n| idle(n)).filter_map(|n| rt.get(n).and_then(|r| r.last_mem)).sum();
            (entries, extra)
        };
        let mut protect = self.in_flight_names();
        protect.extend(chain.iter().cloned());
        protect.extend(self.failed_stops());
        match memory::plan(cfg, &entries, budget, extra, &protect) {
            Plan::Fits => (vec![], false),
            Plan::Stop(names) => (self.budget_stop(cfg, &names, Some(target), caller).await, false),
            Plan::Impossible { total, floor } => {
                let line = format!(
                    "{} budget can't be met: about {} expected, {} of it can't be stopped; nothing was stopped",
                    memory::fmt(budget),
                    memory::fmt(total),
                    memory::fmt(floor)
                );
                self.budget_over(line.clone(), tell);
                (vec![OpResult::budget(target, line)], true)
            }
        }
    }

    /// After a sample: if the budget is exceeded, stop least recently used services
    /// until it fits. The most recently used service, starts in progress and what
    /// they need are kept.
    async fn enforce_budget(self: &Arc<Self>) {
        let cfg = self.config();
        let Some(budget) = cfg.settings.memory_budget_mb.map(|mb| mb.saturating_mul(MIB)) else {
            self.budget_fits();
            return;
        };
        if self.shutting_down.load(Ordering::SeqCst) || !self.traffic_seen.load(Ordering::SeqCst) {
            return;
        }
        let _g = self.budget_lock.lock().await;
        let entries = Self::entries(&cfg, &self.rt.lock().unwrap());
        let mut protect = self.in_flight_names();
        protect.extend(self.failed_stops());
        if let Some(latest) = entries.iter().filter(|e| e.active).filter_map(|e| e.last_used).max() {
            protect.extend(entries.iter().filter(|e| e.active && e.last_used == Some(latest)).map(|e| e.name.clone()));
        }
        match memory::plan(&cfg, &entries, budget, 0, &protect) {
            Plan::Fits => self.budget_fits(),
            Plan::Stop(names) => {
                self.budget_fits();
                self.budget_stop(&cfg, &names, None, Caller::User).await;
            }
            Plan::Impossible { total, floor } => {
                let line = format!(
                    "over the {} budget: {} in use, {} of it can't be stopped; nothing was stopped",
                    memory::fmt(budget),
                    memory::fmt(total),
                    memory::fmt(floor)
                );
                self.budget_over(line, false);
            }
        }
    }

    /// Stop `names` in order for the budget, `for_start` naming the service being
    /// started. Not a stop by the user, but the service leaves the wanted set: the
    /// session to restore is the one that fit. One short line each.
    async fn budget_stop(self: &Arc<Self>, cfg: &Config, names: &[String], for_start: Option<&str>, caller: Caller) -> Vec<OpResult> {
        let mut out = Vec::new();
        let mut hidden = 0;
        for name in names {
            // A start may have claimed it, or shutdown begun, since the plan was made.
            if self.shutting_down.load(Ordering::SeqCst)
                || self.in_flight.lock().unwrap().contains_key(name)
                || self.state_of(name) != State::Running
            {
                continue;
            }
            let (mem, used) = self.with_rt(name, |r| (r.mem.filter(|m| *m > 0).or(r.last_mem).unwrap_or(0), r.last_used));
            let ago = used.map_or("not used yet".to_string(), |t| format!("last used {} ago", memory::fmt_ago(t.elapsed().as_secs())));
            let detail = format!("{}, {ago}", memory::fmt(mem));
            self.session.unwant(std::slice::from_ref(name));
            self.with_rt(name, |r| r.logs.push(&format!("── stopping: memory budget ({detail}) ──")));
            let r = self.stop_one(cfg, name, Caller::User).await;
            let (reply, log) = match (r.ok, for_start) {
                (true, Some(t)) => (format!("stopped {name} to make room ({detail})"), format!("stopped {name} to make room for {t} ({detail})")),
                (true, None) => {
                    let l = format!("stopped {name}: over the memory budget ({detail})");
                    (l.clone(), l)
                }
                (false, _) => {
                    self.budget.lock().unwrap().failed.insert(name.clone());
                    let l = format!("could not stop {name} for the memory budget: {}", r.line.trim_start_matches(&format!("failed {name}: ")));
                    (l.clone(), l)
                }
            };
            self.budget_event(&log);
            if visible(cfg, name, caller) {
                out.push(OpResult::budget(name, reply));
            } else {
                hidden += 1;
            }
        }
        if hidden > 0 {
            let s = if hidden == 1 { "" } else { "s" };
            out.push(OpResult::budget(for_start.unwrap_or_default(), format!("stopped {hidden} other service{s} to make room")));
        }
        out
    }

    /// Mark services with an established connection on their port as used.
    async fn mark_traffic(&self) {
        let Some(ports) = memory::busy_ports().await else {
            // No table on this platform: last used comes from starts and log views only.
            self.traffic_seen.store(true, Ordering::SeqCst);
            return;
        };
        let cfg = self.config();
        let now = Instant::now();
        let mut rt = self.rt.lock().unwrap();
        for svc in cfg.services.values() {
            if let (Some(p), Some(r)) = (svc.port, rt.get_mut(&svc.name))
                && ports.contains(&p)
                && matches!(r.state, State::Running | State::Starting)
            {
                r.last_used = Some(now);
            }
        }
        drop(rt);
        self.traffic_seen.store(true, Ordering::SeqCst);
    }

    /// Measure every active service: process trees with one `ps`, containers with one
    /// `docker stats` (only when one is active) and one `compose ps` per compose file.
    async fn sample_memory(&self) {
        let cfg = self.config();
        let active: Vec<(String, Kind, Option<u32>)> = {
            let rt = self.rt.lock().unwrap();
            cfg.services
                .values()
                .filter_map(|s| rt.get(&s.name).filter(|r| is_active(r.state)).map(|r| (s.name.clone(), s.kind, r.pid)))
                .collect()
        };
        let mut measured: HashMap<String, u64> = HashMap::new();
        if active.iter().any(|(_, k, pid)| *k == Kind::Process && pid.is_some())
            && let Some(rows) = memory::process_table().await
        {
            for (name, _, pid) in &active {
                if let Some(pid) = pid {
                    measured.insert(name.clone(), memory::tree_bytes(&rows, *pid));
                }
            }
        }
        if active.iter().any(|(_, k, _)| *k != Kind::Process)
            && let Ok(stats) = docker::stats().await
        {
            let mut ids: HashMap<std::path::PathBuf, Option<HashMap<String, Vec<String>>>> = HashMap::new();
            for (name, kind, _) in &active {
                let svc = &cfg.services[name];
                let bytes = match kind {
                    Kind::Docker => memory::container_bytes(&stats, svc.container.as_deref().unwrap_or_default()),
                    Kind::Compose => {
                        let Some(file) = &svc.compose_file else { continue };
                        if !ids.contains_key(file) {
                            ids.insert(file.clone(), docker::compose_ids(file).await.ok());
                        }
                        let found = ids[file].as_ref().and_then(|m| m.get(svc.compose_service.as_deref().unwrap_or_default()));
                        found.and_then(|i| memory::ids_bytes(&stats, i))
                    }
                    Kind::Process => continue,
                };
                if let Some(b) = bytes {
                    measured.insert(name.clone(), b);
                }
            }
        }
        let mut rt = self.rt.lock().unwrap();
        for (name, r) in rt.iter_mut() {
            r.mem = if is_active(r.state) { measured.get(name).copied() } else { None };
            if let Some(b) = r.mem.filter(|b| *b > 0) {
                r.last_mem = Some(b);
            }
        }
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
                // After the poll, whose own port probes are closed by now.
                core.mark_traffic().await;
                tokio::time::sleep(POLL_EVERY).await;
            }
        });
        let core = self.clone();
        tokio::spawn(async move {
            loop {
                core.sample_memory().await;
                core.enforce_budget().await;
                tokio::time::sleep(MEM_EVERY).await;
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
    async fn stop_all_stops_dependents_first_and_skips_stopped_services() {
        let c = core(
            "[services.db]\ncmd = \"exec sleep 300\"\n\
             [services.api]\ncmd = \"exec sleep 301\"\nneeds = [\"db\"]\n\
             [services.idle]\ncmd = \"exec sleep 302\"\n",
        );
        let r = c.start("api").await.unwrap();
        assert!(r.iter().all(|r| r.ok), "{r:?}");
        let r = c.stop_all().await;
        let names: Vec<&str> = r.iter().map(|r| r.name.as_str()).collect();
        assert_eq!(names, ["api", "db"], "{r:?}");
        assert!(r.iter().all(|r| r.ok), "{r:?}");
        for s in ["api", "db", "idle"] {
            assert_eq!(c.state_of(s), State::Stopped, "{s}");
        }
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

    // ---- memory budget ---------------------------------------------------------

    /// Pretend a sample measured `mb` MiB, and that the service was last used `ago` seconds ago.
    fn fake_use(c: &Core, name: &str, mb: u64, ago: u64) {
        // As if the connection table had been read once, which enforcing waits for.
        c.traffic_seen.store(true, Ordering::SeqCst);
        c.with_rt(name, |r| {
            r.mem = Some(mb * MIB);
            r.last_mem = Some(mb * MIB);
            r.last_used = Some(Instant::now() - Duration::from_secs(ago));
        });
    }

    fn lines(r: &[OpResult]) -> Vec<String> {
        r.iter().map(|x| x.line.clone()).collect()
    }

    fn sleepers(names: &[&str], extra: &str) -> String {
        let mut t: String = names.iter().map(|n| format!("[services.{n}]\ncmd = \"sleep 300\"\nstop_timeout = 1\n")).collect();
        t.push_str(extra);
        t
    }

    #[tokio::test]
    async fn sampling_measures_a_process_tree() {
        let c = core(&sleepers(&["a"], ""));
        assert!(c.start("a").await.unwrap()[0].ok);
        c.sample_memory().await;
        let mem = c.snapshot().services[0].memory_bytes;
        assert!(mem.is_some_and(|m| m > 0), "{mem:?}");
        c.stop("a").await.unwrap();
        c.sample_memory().await;
        assert_eq!(c.snapshot().services[0].memory_bytes, None);
        assert!(c.with_rt("a", |r| r.last_mem).is_some(), "the last sample is kept as the next start's estimate");
    }

    #[tokio::test]
    async fn a_start_makes_room_by_stopping_the_least_recently_used() {
        let c = core(&sleepers(&["a", "b", "c"], "[settings]\nmemory_budget_mb = 100\n"));
        for n in ["a", "b", "c"] {
            assert!(c.start(n).await.unwrap()[0].ok);
        }
        c.stop("c").await.unwrap();
        fake_use(&c, "a", 60, 300);
        fake_use(&c, "b", 30, 10);
        // c used 30 MB when it last ran: 120 MB expected, so a (least recently used) goes.
        c.with_rt("c", |r| r.last_mem = Some(30 * MIB));
        let r = c.start("c").await.unwrap();
        assert_eq!(lines(&r), ["stopped a to make room (60 MB, last used 5m ago)", "ok c"]);
        assert!(r[0].budget && r[0].ok && !r[1].budget);
        assert_eq!(c.state_of("a"), State::Stopped);
        assert_eq!(c.state_of("b"), State::Running);
        // A budget stop is not the user's, but the service leaves the wanted set.
        assert!(!c.session.is_wanted("a") && c.session.is_wanted("b") && c.session.is_wanted("c"));
        let events = c.snapshot().memory.events;
        assert_eq!(events.iter().map(|e| e.line.as_str()).collect::<Vec<_>>(), ["stopped a to make room for c (60 MB, last used 5m ago)"]);
        assert!(c.snapshot_as(Caller::Agent).memory.events.is_empty());
        assert!(c.logs("a", 5, Some("memory budget")).await.unwrap()[0].contains("stopping: memory budget"));
        c.stop("b").await.unwrap();
        c.stop("c").await.unwrap();
    }

    #[tokio::test]
    async fn sampling_over_budget_keeps_needs_keep_alive_and_the_most_recent() {
        let c = core(&sleepers(
            &["db", "api", "idle", "older"],
            "[services.keeper]\ncmd = \"sleep 300\"\nstop_timeout = 1\nkeep_alive = true\n[services.web]\ncmd = \"sleep 300\"\nstop_timeout = 1\nneeds = [\"api\"]\n[settings]\nmemory_budget_mb = 250\n",
        ));
        for n in ["db", "api", "idle", "older", "keeper", "web"] {
            assert!(c.start(n).await.unwrap().iter().all(|r| r.ok));
        }
        // 350 MB in all. keeper is keep_alive; web is the most recently used; it needs api.
        fake_use(&c, "keeper", 100, 9000);
        fake_use(&c, "db", 50, 8000);
        fake_use(&c, "api", 50, 7000);
        fake_use(&c, "older", 50, 600);
        fake_use(&c, "idle", 50, 60);
        fake_use(&c, "web", 50, 1);
        c.enforce_budget().await;
        // db is the oldest stoppable one; then older. 250 MB left: fits.
        assert_eq!(c.state_of("db"), State::Stopped);
        assert_eq!(c.state_of("older"), State::Stopped);
        for n in ["keeper", "api", "idle", "web"] {
            assert_eq!(c.state_of(n), State::Running, "{n}");
        }
        let events: Vec<String> = c.snapshot().memory.events.into_iter().map(|e| e.line).collect();
        assert_eq!(events, ["stopped db: over the memory budget (50 MB, last used 2h ago)", "stopped older: over the memory budget (50 MB, last used 10m ago)"]);
        assert!(c.snapshot().memory.over.is_none());
        for n in ["keeper", "api", "idle", "web"] {
            c.stop(n).await.unwrap();
        }
    }

    #[tokio::test]
    async fn an_impossible_budget_is_reported_once_and_stops_nothing() {
        let c = core(&sleepers(
            &["small", "next"],
            "[services.big]\ncmd = \"sleep 300\"\nstop_timeout = 1\nkeep_alive = true\n[settings]\nmemory_budget_mb = 100\n",
        ));
        for n in ["big", "small"] {
            assert!(c.start(n).await.unwrap()[0].ok);
        }
        fake_use(&c, "big", 150, 100);
        fake_use(&c, "small", 20, 900);
        c.enforce_budget().await;
        c.enforce_budget().await;
        assert_eq!(c.state_of("small"), State::Running);
        let snap = c.snapshot();
        assert_eq!(snap.memory.events.len(), 1, "said once, not on every sample");
        let said = "over the 100 MB budget: 170 MB in use, 150 MB of it can't be stopped; nothing was stopped";
        assert_eq!(snap.memory.events[0].line, said);
        assert_eq!(snap.memory.over.as_deref(), Some(said), "kept for the UI and status while it lasts");
        // A start says so in its reply, every time, and still starts. The 10 MB it is
        // expected to use count as unstoppable too.
        c.with_rt("next", |r| r.last_mem = Some(10 * MIB));
        let r = c.start("next").await.unwrap();
        assert_eq!(lines(&r), ["100 MB budget can't be met: about 180 MB expected, 160 MB of it can't be stopped; nothing was stopped", "ok next"]);
        assert_eq!(c.state_of("small"), State::Running);
        for n in ["big", "small", "next"] {
            c.stop(n).await.unwrap();
        }
    }

    #[tokio::test]
    async fn a_batch_over_the_budget_says_so_once_and_starts_everything() {
        let c = core(&sleepers(
            &["a", "b"],
            "[services.big]\ncmd = \"sleep 300\"\nstop_timeout = 1\nkeep_alive = true\n[settings]\nmemory_budget_mb = 100\n",
        ));
        assert!(c.start("big").await.unwrap()[0].ok);
        fake_use(&c, "big", 150, 100);
        for n in ["a", "b"] {
            c.with_rt(n, |r| r.last_mem = Some(10 * MIB));
        }
        let r = c.start_many_as(&["a".into(), "b".into()], Caller::User).await.unwrap();
        // One line, with what the whole batch expects.
        assert_eq!(lines(&r), ["100 MB budget can't be met: about 170 MB expected, 170 MB of it can't be stopped; nothing was stopped", "ok a", "ok b"]);
        let events: Vec<String> = c.snapshot().memory.events.into_iter().map(|e| e.line).collect();
        assert_eq!(events.len(), 1, "{events:?}");
        for n in ["big", "a", "b"] {
            c.stop(n).await.unwrap();
        }
    }

    #[tokio::test]
    async fn a_start_keeps_what_it_needs_and_a_plan_skips_what_a_newer_start_claimed() {
        let c = core(&sleepers(&["db", "old"], "[services.web]\ncmd = \"sleep 300\"\nstop_timeout = 1\nneeds = [\"db\"]\n[settings]\nmemory_budget_mb = 100\n"));
        for n in ["db", "old"] {
            assert!(c.start(n).await.unwrap()[0].ok);
        }
        // db is the least recently used, but web needs it: old goes instead.
        fake_use(&c, "db", 60, 900);
        fake_use(&c, "old", 30, 60);
        c.with_rt("web", |r| r.last_mem = Some(20 * MIB));
        let r = c.start("web").await.unwrap();
        assert_eq!(lines(&r)[0], "stopped old to make room (30 MB, last used 1m ago)");
        assert_eq!(c.state_of("db"), State::Running);
        // A plan made before a start claimed db does not stop it afterwards.
        c.stop("web").await.unwrap();
        let cfg = c.config();
        let _start = c.fly(&["db".to_string()]);
        assert!(c.budget_stop(&cfg, &["db".to_string()], None, Caller::User).await.is_empty());
        assert_eq!(c.state_of("db"), State::Running);
        assert!(c.session.is_wanted("db"));
        c.stop("db").await.unwrap();
    }

    #[tokio::test]
    async fn sampling_waits_for_the_connection_table_and_clears_over_once_it_fits() {
        let c = core(&sleepers(&["a", "b"], "[settings]\nmemory_budget_mb = 50\n"));
        for n in ["a", "b"] {
            assert!(c.start(n).await.unwrap()[0].ok);
        }
        c.with_rt("a", |r| r.mem = Some(40 * MIB));
        c.with_rt("b", |r| r.mem = Some(40 * MIB));
        // Before the connection table was read, every service looks unused: no stops yet.
        c.enforce_budget().await;
        assert_eq!((c.state_of("a"), c.state_of("b")), (State::Running, State::Running));
        c.mark_traffic().await;
        // Both were started (used) moments apart: b is the most recent and kept, a goes.
        c.enforce_budget().await;
        assert_eq!((c.state_of("a"), c.state_of("b")), (State::Stopped, State::Running));
        // Over the budget with nothing stoppable, then back within it: the notice clears.
        c.with_rt("b", |r| r.mem = Some(60 * MIB));
        c.enforce_budget().await;
        assert!(c.snapshot().memory.over.is_some());
        c.with_rt("b", |r| r.mem = Some(10 * MIB));
        c.enforce_budget().await;
        assert!(c.snapshot().memory.over.is_none());
        c.stop("b").await.unwrap();
    }

    #[tokio::test]
    async fn an_open_connection_marks_a_service_used() {
        let port = free_port();
        let c = core(&format!("[services.web]\ncmd = \"exec python3 -m http.server {port} --bind 127.0.0.1\"\nport = {port}\nstop_timeout = 1\n"));
        assert!(c.start("web").await.unwrap()[0].ok);
        let before = Instant::now() - Duration::from_secs(600);
        c.with_rt("web", |r| r.last_used = Some(before));
        c.mark_traffic().await;
        assert_eq!(c.with_rt("web", |r| r.last_used), Some(before), "no connection, no use");
        let _conn = std::net::TcpStream::connect(("127.0.0.1", port)).unwrap();
        tokio::time::sleep(Duration::from_millis(100)).await;
        c.mark_traffic().await;
        assert!(c.with_rt("web", |r| r.last_used).unwrap() > before);
        c.stop("web").await.unwrap();
    }

    #[tokio::test]
    async fn a_restore_never_stops_what_it_just_restored() {
        let path = session_path("budget");
        write_wanted(&path, &["first", "second"]);
        let toml = sleepers(&["first", "second", "other"], "[settings]\nrestore_on_launch = \"always\"\nmemory_budget_mb = 100\n");
        let c = core_saving(&toml, &path);
        c.launch().await;
        assert!(c.start("other").await.unwrap()[0].ok);
        // other counts as used after anything the restore starts, so it is the most recent.
        fake_use(&c, "other", 30, 0);
        c.with_rt("other", |r| r.last_used = Some(Instant::now() + Duration::from_secs(60)));
        c.with_rt("first", |r| r.last_mem = Some(40 * MIB));
        c.with_rt("second", |r| r.last_mem = Some(40 * MIB));
        // Restoring first fits (70 MB). second would make 110 MB: first is now the least
        // recently used, but it belongs to the restore, so other goes instead.
        let r = c.restore().await.unwrap();
        assert_eq!(lines(&r), ["ok first", "stopped other to make room (30 MB, last used 0s ago)", "ok second"]);
        assert_eq!(c.state_of("first"), State::Running);
        for n in ["first", "second", "other"] {
            c.stop(n).await.unwrap();
        }
        std::fs::remove_dir_all(path.parent().unwrap()).ok();
    }

    #[tokio::test]
    async fn agents_are_told_about_hidden_budget_stops_without_names() {
        let c = core(&sleepers(&["seen"], "[services.secret]\ncmd = \"sleep 300\"\nstop_timeout = 1\nai = false\n[settings]\nmemory_budget_mb = 50\n"));
        assert!(c.start("secret").await.unwrap()[0].ok);
        c.stop("seen").await.unwrap();
        fake_use(&c, "secret", 40, 100);
        c.with_rt("seen", |r| r.last_mem = Some(20 * MIB));
        let r = c.start_as("seen", Caller::Agent).await.unwrap();
        assert_eq!(lines(&r), ["stopped 1 other service to make room", "ok seen"]);
        assert_eq!(c.state_of("secret"), State::Stopped);
        c.stop("seen").await.unwrap();
    }

    #[tokio::test]
    async fn missing_dir_is_reported() {
        let c = core("[services.x]\ncmd = \"true\"\ndir = \"/definitely/not/here\"\n");
        let r = c.start("x").await.unwrap();
        assert!(r[0].line.contains("directory not found"));
    }
}
