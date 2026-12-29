//! The supervisor: owns service state, starts and stops services, keeps status current.

use crate::config::{Config, DEFAULT_STOP_TIMEOUT, Kind, Restore, Service};
use crate::config_edit::Edited;
use crate::listing::Listing;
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
/// How long a poll waits for Docker, which may hang, before it goes on with the ports.
const DOCKER_PATIENCE: Duration = Duration::from_secs(1);
/// Memory is sampled less often than state: `docker stats` alone takes two seconds.
const MEM_EVERY: Duration = Duration::from_secs(10);
/// Memory is also measured this long after a start, for what is shown.
const MEASURE_AFTER: Duration = Duration::from_secs(1);
/// Budget lines kept for `/api/status`.
const MAX_EVENTS: usize = 50;
const MAX_PENDING_LINE: usize = 16 * 1024;
/// How long a port of a running service may stay closed before the app says so: a dev
/// server that reloads itself is back sooner.
const QUIET_AFTER: Duration = Duration::from_secs(5);
/// How long who holds a port is remembered before it is looked up again.
const HOLDER_FOR: Duration = Duration::from_secs(10);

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
    /// The service's name now. What outlives a rename (the task that reads a process's
    /// output, say) holds this rather than the name it began with.
    name: Arc<Mutex<String>>,
    /// The definition it was last started with. Before its first start, the one it had
    /// before the app changed it; `None`: the config's.
    ran: Option<Service>,
    state: State,
    /// About to be started, after what it needs.
    waiting: bool,
    /// Bumped on every start so late events from an old process are ignored.
    generation: u64,
    pid: Option<u32>,
    started_at: Option<SystemTime>,
    error: Option<String>,
    note: Option<String>,
    port_open: bool,
    /// Since when its port is closed although it runs.
    closed_since: Option<Instant>,
    /// Stopped to stay within the memory budget, and not started since.
    freed: Option<Freed>,
    /// Set by an explicit stop, so an exit is not reported as a failure.
    stop_requested: bool,
    /// That stop is a restart's: a start that it cuts short goes on after it.
    again: bool,
    /// Stops under way.
    stops: u32,
    /// Bumped whenever an operation changes state; a status poll sampled before the
    /// change is discarded instead of overwriting it.
    op_epoch: u64,
    exited: Option<watch::Receiver<bool>>,
    logs: LogBuf,
    /// The first line of `logs` that its latest start may have written.
    logs_from: u64,
    /// It failed because the process ended with an exit code.
    died: bool,
    /// Bytes at the last memory sample; `None` when not active or not measured.
    mem: Option<u64>,
    /// Last non-zero sample, kept after a stop: the estimate for the next start.
    last_mem: Option<u64>,
    /// Last start, restart, log view, or connection seen on its port.
    last_used: Option<Instant>,
}

#[derive(Clone, Copy)]
struct Freed {
    bytes: u64,
    /// The user has been told, and said so.
    seen: bool,
}

impl Runtime {
    /// The definition that counts now: while it is active, the one it was started with.
    fn live<'a>(&'a self, svc: &'a Service) -> &'a Service {
        self.ran.as_ref().filter(|_| is_active(self.state)).unwrap_or(svc)
    }

    /// Before a look at the service from outside: which one it is, and in which epoch.
    fn look(&self) -> (Arc<Mutex<String>>, u64) {
        (self.name.clone(), self.op_epoch)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OpResult {
    pub name: String,
    pub ok: bool,
    pub line: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub log_tail: Vec<String>,
    /// A memory budget line (a stop to make room, or why none was possible).
    /// It is also in the budget events.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub budget: bool,
    /// Not stopped with its group: the groups with something still running that use it.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub kept_for: Vec<String>,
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
    fn new(name: &str, ok: bool, line: String) -> Self {
        OpResult { name: name.into(), ok, line, log_tail: vec![], budget: false, kept_for: vec![] }
    }
    fn ok(svc: &Service, suffix: &str) -> Self {
        let port = svc.port.map(|p| format!(" :{p}")).unwrap_or_default();
        Self::new(&svc.name, true, format!("ok {}{port}{suffix}", svc.name))
    }
    fn failed(name: &str, reason: &str, log_tail: Vec<String>) -> Self {
        OpResult { log_tail, ..Self::new(name, false, format!("failed {name}: {reason}")) }
    }
    fn budget(name: &str, line: String) -> Self {
        OpResult { budget: true, ..Self::new(name, true, line) }
    }
    /// `by`: the groups that keep it, as far as the caller may know them.
    fn kept(name: &str, by: Vec<String>) -> Self {
        let line = match by.as_slice() {
            [] => format!("kept {name}: still in use"),
            [one] => format!("kept {name}: {one} uses it"),
            _ => format!("kept {name}: {} use it", by.join(", ")),
        };
        OpResult { kept_for: by, ..Self::new(name, true, line) }
    }
}

/// Who listens on a port that a stopped service wants.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct Holder {
    /// Empty when it cannot be told.
    pub name: String,
    /// It is one of the services here, not another program.
    pub service: bool,
}

impl std::fmt::Display for Holder {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        match (self.service, self.name.as_str()) {
            (true, name) => f.write_str(name),
            (false, "") => f.write_str("another program"),
            (false, name) => write!(f, "another program ({name})"),
        }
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
    /// The process ended by itself, and its last output names this error.
    #[serde(default)]
    pub cause: Option<String>,
    pub note: Option<String>,
    /// Its port has not answered for a while, although it runs.
    #[serde(default)]
    pub quiet: bool,
    /// It is not running, and something else listens on its port.
    #[serde(default)]
    pub held_by: Option<Holder>,
    /// Its settings have changed since it was last started, or, if it was not started,
    /// since the app read them: the next start uses them.
    #[serde(default)]
    pub changed: bool,
    /// Stopped to stay within the memory budget, and not started since.
    #[serde(default)]
    pub freed: bool,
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

#[derive(Debug, Default, Serialize, Deserialize)]
pub struct Snapshot {
    pub config_path: String,
    /// Goes up each time the config is read again or changed.
    #[serde(default)]
    pub revision: u64,
    pub services: Vec<ServiceStatus>,
    pub groups: BTreeMap<String, Vec<String>>,
    /// What stopping a group would leave running, for the groups that share something.
    /// Empty for agents.
    #[serde(default)]
    pub keeps: BTreeMap<String, Vec<Kept>>,
    /// The group that each service in more than one is listed under. Empty for agents.
    #[serde(default)]
    pub listed: BTreeMap<String, String>,
    /// Empty for agents: restoring is the user's call.
    #[serde(default)]
    pub restore: RestoreStatus,
    #[serde(default)]
    pub memory: MemoryStatus,
    /// Starred services, in the config. Empty for agents.
    #[serde(default)]
    pub favourites: Vec<String>,
}

/// A service that stays up when its group is stopped, and the groups it is kept for.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Kept {
    pub name: String,
    pub by: Vec<String>,
}

#[derive(Debug, Default, Serialize, Deserialize)]
pub struct MemoryStatus {
    pub budget_mb: Option<u64>,
    /// All active services, hidden ones included.
    pub used_bytes: u64,
    /// Set while the budget cannot be met even after stopping everything allowed.
    #[serde(default)]
    pub over: Option<String>,
    /// What was stopped to stay within the budget, until the user has seen it or started
    /// it again. Empty for agents.
    #[serde(default)]
    pub freed: Vec<String>,
    #[serde(default)]
    pub freed_bytes: u64,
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

/// What reading the config again did.
#[derive(Debug, Default)]
pub struct Reloaded {
    /// One line each, for the user.
    pub notes: Vec<String>,
    /// Services whose process was stopped, because they are not in the config any more.
    pub stopped: Vec<String>,
}

pub struct Core {
    /// The config, and which one it is, by which the page sees that there is a new one.
    cfg: RwLock<(Arc<Config>, u64)>,
    rt: Mutex<HashMap<String, Runtime>>,
    starts: Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>,
    shutting_down: AtomicBool,
    session: Session,
    /// Held while planning and carrying out budget stops, so two plans never overlap.
    budget_lock: tokio::sync::Mutex<()>,
    budget: Mutex<Budget>,
    /// Held to read while an operation looks up its services and claims them, and to write
    /// during a rename: which so finds all that is under way, and what comes meanwhile
    /// finds the new names.
    names: tokio::sync::RwLock<()>,
    /// Held from reading the config until it is in place, so that what is read last stays.
    loading: tokio::sync::Mutex<()>,
    /// Services in a start or restore under way, with how many starts hold them.
    in_flight: Mutex<HashMap<String, usize>>,
    /// Services in a stop under way, also those whose turn is yet to come.
    stopping: Mutex<HashMap<String, usize>>,
    /// Set once the connection table has been read: before that, every service looks unused.
    traffic_seen: AtomicBool,
    /// A service was started: measure memory again soon.
    measure: tokio::sync::Notify,
    listing: Listing,
    /// Who holds a port that a service wants, and when that was looked up.
    holders: Mutex<HashMap<u16, (Holder, Instant)>>,
    /// Held to read while a process group is being ended, and to write by a shutdown, which so
    /// waits for all of them. Its own sweep goes by pid, and a group whose leader has ended
    /// has none here any more.
    ending: tokio::sync::RwLock<()>,
    /// Held while Docker is asked for the state of the containers, by one poll at a time.
    asking_docker: Arc<tokio::sync::Mutex<()>>,
}

/// Marks services as part of a start, or a stop, in progress until dropped. None of them is
/// renamed before that.
struct Flight<'a> {
    of: &'a Mutex<HashMap<String, usize>>,
    names: Vec<String>,
}

impl<'a> Flight<'a> {
    fn new(of: &'a Mutex<HashMap<String, usize>>, names: &[String]) -> Self {
        let mut m = of.lock().unwrap();
        for n in names {
            *m.entry(n.clone()).or_default() += 1;
        }
        Flight { of, names: names.to_vec() }
    }
}

impl Drop for Flight<'_> {
    fn drop(&mut self) {
        let mut m = self.of.lock().unwrap();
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

/// Services that wait for their turn to start.
struct Queue<'a> {
    core: &'a Core,
    names: &'a [String],
}

impl Queue<'_> {
    fn leave(&self, name: &str) {
        self.core.with_rt(name, |r| r.waiting = false);
    }
}

impl Drop for Queue<'_> {
    fn drop(&mut self) {
        self.names.iter().for_each(|n| self.leave(n));
    }
}

fn is_active(s: State) -> bool {
    matches!(s, State::Running | State::Starting | State::Stopping)
}

fn is_up(s: State) -> bool {
    matches!(s, State::Running | State::Starting)
}

/// Those of `targets`, the services that a stop of `names` is for, that stay up: each is
/// up and in another group too, where something else is up and stays so. What such a
/// service needs is kept with it.
fn keeps(cfg: &Config, names: &[String], targets: &[String], up: impl Fn(&str) -> bool) -> Vec<Kept> {
    let stopped: BTreeSet<&String> = targets.iter().collect();
    let mut kept: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for (g, members) in cfg.groups.iter().filter(|(g, _)| !names.contains(g)) {
        if !members.iter().any(|m| !stopped.contains(m) && up(m)) {
            continue;
        }
        let shared: Vec<String> = members.iter().filter(|m| stopped.contains(m) && up(m)).cloned().collect();
        for n in cfg.start_order(&shared).into_iter().filter(|n| stopped.contains(n) && up(n)) {
            kept.entry(n).or_default().push(g.clone());
        }
    }
    kept.into_iter().map(|(name, by)| Kept { name, by }).collect()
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
            // Beside the session file; a core that saves no session saves no stars either.
            listing: Listing::beside(session.file_path()),
            holders: Mutex::default(),
            ending: tokio::sync::RwLock::default(),
            asking_docker: Arc::default(),
            cfg: RwLock::new((Arc::new(cfg), 0)),
            rt: Mutex::default(),
            starts: Mutex::default(),
            shutting_down: AtomicBool::new(false),
            session,
            budget_lock: tokio::sync::Mutex::new(()),
            budget: Mutex::default(),
            names: Default::default(),
            loading: Default::default(),
            in_flight: Mutex::default(),
            stopping: Mutex::default(),
            traffic_seen: AtomicBool::new(false),
            measure: Default::default(),
        })
    }

    pub fn config(&self) -> Arc<Config> {
        self.cfg.read().unwrap().0.clone()
    }

    fn set_config(&self, new: Config) {
        let mut cfg = self.cfg.write().unwrap();
        *cfg = (Arc::new(new), cfg.1 + 1);
    }

    pub fn state(&self, name: &str) -> State {
        self.state_of(name)
    }

    /// Star or unstar a service, for the app.
    pub fn set_favourite(&self, name: &str, on: bool) -> Result<()> {
        if !self.config().services.contains_key(name) {
            bail!("unknown service '{name}'");
        }
        self.listing.star(name, on).map_err(|e| anyhow!("cannot save favourites: {e}"))
    }

    /// List a service that is in several groups under `group`, for the app.
    pub fn list_under(&self, name: &str, group: &str) -> Result<()> {
        if !self.config().groups.get(group).is_some_and(|m| m.iter().any(|m| m == name)) {
            bail!("'{name}' is not in a group '{group}'");
        }
        self.listing.list_under(name, group).map_err(|e| anyhow!("cannot save where it is listed: {e}"))
    }

    /// A group has a new name: what is listed under it stays there.
    pub fn group_renamed(&self, old: &str, new: &str) {
        if let Err(e) = self.listing.rename_group(old, new) {
            say!("warning: cannot save what is listed under {new}: {e}");
        }
    }

    /// The definition that Undo in the app goes back to, when the service has another now:
    /// the one it was last started with, or had before the app changed it.
    pub fn before_changes(&self, name: &str) -> Option<Service> {
        let cfg = self.config();
        let svc = cfg.services.get(name)?;
        self.rt.lock().unwrap().get(name)?.ran.clone().filter(|r| r.kind == svc.kind && !r.starts_like(svc))
    }

    /// Process ids of the services this core started; each leads its process group.
    pub fn managed_pids(&self) -> std::collections::HashSet<u32> {
        self.rt.lock().unwrap().values().filter_map(|r| r.pid).collect()
    }

    fn with_rt<R>(&self, name: &str, f: impl FnOnce(&mut Runtime) -> R) -> R {
        f(Self::entry(&mut self.rt.lock().unwrap(), name))
    }

    fn entry<'a>(map: &'a mut HashMap<String, Runtime>, name: &str) -> &'a mut Runtime {
        map.entry(name.to_string()).or_insert_with(|| Runtime { name: Arc::new(Mutex::new(name.into())), ..Default::default() })
    }

    /// [`Core::with_rt`] for a task that goes on through a rename: `name` is its service's own.
    /// `None` once that is removed, also when another has its name by now.
    fn with_named<R>(&self, name: &Arc<Mutex<String>>, f: impl FnOnce(&mut Runtime) -> R) -> Option<R> {
        let mut map = self.rt.lock().unwrap();
        // Read under the map's lock, which a rename holds.
        let now = name.lock().unwrap().clone();
        map.get_mut(&now).filter(|r| Arc::ptr_eq(&r.name, name)).map(f)
    }

    /// The definition of `svc` that counts now (see [`Runtime::live`]).
    fn live(&self, svc: &Service) -> Service {
        self.with_rt(&svc.name, |r| r.live(svc).clone())
    }

    fn state_of(&self, name: &str) -> State {
        self.rt.lock().unwrap().get(name).map(|r| r.state).unwrap_or_default()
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
        let (cfg, targets, _flight) = self.claim(|cfg| expand_for(cfg, name, caller)).await?;
        Ok(self.start_targets(&cfg, name, &targets, caller).await)
    }

    /// What `pick` chooses from the config to start. It is wanted from now on, with all that
    /// it needs, and keeps its name until the start is over.
    async fn claim(&self, pick: impl FnOnce(&Config) -> Result<Vec<String>>) -> Result<(Arc<Config>, Vec<String>, Flight<'_>)> {
        let _names = self.names.read().await;
        let cfg = self.config();
        let targets = pick(&cfg)?;
        let chain = cfg.start_order(&targets);
        self.want(&chain);
        let flight = self.fly(&chain);
        Ok((cfg, targets, flight))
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
        let queue = self.queue(&chain);
        let (mut out, _) = self.make_room(cfg, &chain, name, caller, true).await;
        for (i, s) in chain.iter().enumerate() {
            let was_running = self.state_of(s) == State::Running;
            let r = match self.blocked(cfg, s, &BTreeSet::new(), caller) {
                Some(why) => OpResult::failed(s, &why, vec![]),
                None => self.start_one(s).await,
            };
            queue.leave(s);
            let ok = r.ok;
            // A dependency nobody asked for that was already up is not news.
            let quiet = ok && was_running && !targets.contains(s);
            if visible(cfg, s, caller) && !quiet {
                out.push(r);
            } else if !ok {
                // A hidden dependency failed: say so without naming it.
                out.push(OpResult::failed(name, "a service it needs failed to start", vec![]));
            }
            if !ok {
                let needs_it = |n: &&String| cfg.start_order(std::slice::from_ref(*n)).contains(s);
                chain[i + 1..].iter().filter(needs_it).for_each(|n| self.not_its_own_failure(n));
                break;
            }
        }
        out
    }

    /// Why `name` is not to be started: a service it needs is in `failed`, or has been
    /// stopped since the start was asked for, which made it a wanted one.
    fn blocked(&self, cfg: &Config, name: &str, failed: &BTreeSet<String>, caller: Caller) -> Option<String> {
        let stopped = |n: &String| !self.session.is_wanted(n);
        let dep = cfg.services[name].needs.iter().find(|n| failed.contains(*n) || stopped(n))?;
        let who = if visible(cfg, dep, caller) { dep } else { "a service it needs" };
        Some(format!("not started: {who} {}", if stopped(dep) { "was stopped" } else { "failed" }))
    }

    /// `name` is not started because something it needs failed. If it failed by itself
    /// before, that is not why it does not run now.
    fn not_its_own_failure(&self, name: &str) {
        self.with_rt(name, |r| {
            if r.state == State::Failed && r.pid.is_none() {
                (r.state, r.error) = (State::Stopped, None);
                r.op_epoch += 1;
            }
        });
    }

    /// Stop a service, or a group in reverse dependency order.
    #[cfg(test)]
    pub async fn stop(self: &Arc<Self>, name: &str) -> Result<Vec<OpResult>> {
        self.stop_as(name, Caller::User).await
    }

    pub async fn stop_as(self: &Arc<Self>, name: &str, caller: Caller) -> Result<Vec<OpResult>> {
        self.stop_many_as(&[name.to_string()], caller).await
    }

    /// Stop every service that is not stopped, or is about to start, dependents first: the
    /// desktop tray's Stop all. Like any stop by the user, they are no longer wanted.
    pub async fn stop_all(self: &Arc<Self>) -> Vec<OpResult> {
        let names = self.names.read().await;
        let cfg = self.config();
        let targets: Vec<String> = {
            let rt = self.rt.lock().unwrap();
            cfg.services.keys().filter(|n| self.shown(n, rt.get(*n)) != State::Stopped).cloned().collect()
        };
        let _claim = self.give_up(&targets);
        drop(names);
        self.stop_targets(&cfg, &targets, Caller::User, false).await
    }

    /// `targets` are to be stopped on purpose: no longer wanted, whether or not that succeeds.
    fn give_up(&self, targets: &[String]) -> Flight<'_> {
        self.session.unwant(targets);
        Flight::new(&self.stopping, targets)
    }

    /// `again`: to start them again.
    async fn stop_targets(self: &Arc<Self>, cfg: &Config, targets: &[String], caller: Caller, again: bool) -> Vec<OpResult> {
        let mut out = Vec::new();
        for s in cfg.stop_order(targets) {
            out.push(if !again && self.session.is_wanted(&s) {
                // By a start that came after the stop, before this one's turn.
                OpResult::new(&s, true, format!("kept {s}: it was started again"))
            } else {
                self.stop_one(cfg, &s, caller, again).await
            });
        }
        out
    }

    pub async fn restart_as(self: &Arc<Self>, name: &str, caller: Caller) -> Result<Vec<OpResult>> {
        // Claimed, so that nothing of it is stopped for room before it runs again.
        let (cfg, targets, _flight) = self.claim(|cfg| expand_for(cfg, name, caller)).await?;
        let _queue = self.queue(&targets);
        let stopped = self.stop_targets(&cfg, &targets, caller, true).await;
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
            core.end_group(pid, grace).await;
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
                core.session.gone(pid);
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
        let offered = |cfg: &Config| self.session.take_offer().into_iter().filter(|n| cfg.services.contains_key(n)).collect();
        let (cfg, targets, _flight) = self.claim(|cfg| Ok(offered(cfg))).await?;
        Ok(self.start_batch(&cfg, &targets, Caller::User, false).await)
    }

    /// Start several services and groups at once, dependencies first. Unlike a single
    /// start, a failure skips only what depends on it: the others still start.
    pub async fn start_many_as(self: &Arc<Self>, names: &[String], caller: Caller) -> Result<Vec<OpResult>> {
        let (cfg, targets, _flight) = self.claim(|cfg| expand_all(cfg, names, caller)).await?;
        Ok(self.start_batch(&cfg, &targets, caller, true).await)
    }

    /// Start every service, dependencies first and within the memory budget.
    pub async fn start_all_as(self: &Arc<Self>, caller: Caller) -> Result<Vec<OpResult>> {
        let all = |cfg: &Config| cfg.services.keys().filter(|n| visible(cfg, n, caller)).cloned().collect::<Vec<_>>();
        let (cfg, targets, _flight) = self.claim(|cfg| expand_all(cfg, &all(cfg), caller)).await?;
        Ok(self.start_batch(&cfg, &targets, caller, true).await)
    }

    /// Stop several services and groups at once, dependents first. A service that is
    /// not named itself, only through its group, stays up while another group uses it.
    pub async fn stop_many_as(self: &Arc<Self>, names: &[String], caller: Caller) -> Result<Vec<OpResult>> {
        let held = self.names.read().await;
        let cfg = self.config();
        let mut targets = expand_all(&cfg, names, caller)?;
        let mut kept = {
            let rt = self.rt.lock().unwrap();
            keeps(&cfg, names, &targets, |n| is_up(self.shown(n, rt.get(n))))
        };
        kept.retain(|k| !names.contains(&k.name));
        targets.retain(|t| !kept.iter().any(|k| k.name == *t));
        let _claim = self.give_up(&targets);
        drop(held);
        let mut out = self.stop_targets(&cfg, &targets, caller, false).await;
        let known = |g: &String| cfg.groups[g].iter().any(|m| visible(&cfg, m, caller));
        out.extend(kept.into_iter().map(|k| OpResult::kept(&k.name, k.by.into_iter().filter(known).collect())));
        Ok(out)
    }

    /// Start `targets` and what they need, all of them wanted, target by target in dependency
    /// order. A failure skips only what depends on it. The batch counts as one start for the
    /// budget: making room for a later target never stops what an earlier one just
    /// started. A target the user stops meanwhile is skipped. `loud`: report targets
    /// that were already running too.
    async fn start_batch(self: &Arc<Self>, cfg: &Config, targets: &[String], caller: Caller, loud: bool) -> Vec<OpResult> {
        let mut done = BTreeSet::new();
        let mut failed = BTreeSet::new();
        let mut out = Vec::new();
        // Where the batch said the budget can't be met: said once, with the latest figures.
        let mut over_at: Option<usize> = None;
        let order = cfg.start_order(targets);
        let queue = self.queue(&order);
        for t in order.iter().filter(|n| targets.contains(n)) {
            if self.shutting_down.load(Ordering::SeqCst) {
                break;
            }
            if !self.session.is_wanted(t) {
                queue.leave(t);
                continue;
            }
            let chain = cfg.start_order(std::slice::from_ref(t));
            let (room, over) = self.make_room(cfg, &chain, t, caller, over_at.is_none()).await;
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
                if let Some(why) = self.blocked(cfg, &s, &failed, caller) {
                    if shown {
                        out.push(OpResult::failed(&s, &why, vec![]));
                    }
                    self.not_its_own_failure(&s);
                    queue.leave(&s);
                    failed.insert(s);
                    continue;
                }
                let was_running = self.state_of(&s) == State::Running;
                let r = self.start_one(&s).await;
                queue.leave(&s);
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
        self.logs_as(name, lines, grep, Caller::User, false).await
    }

    /// `again`: read once more by what shows them already, so not a use.
    pub async fn logs_as(&self, name: &str, lines: usize, grep: Option<&str>, caller: Caller, again: bool) -> Result<Vec<String>> {
        let cfg = self.config();
        let Some(svc) = cfg.services.get(name).filter(|_| visible(&cfg, name, caller)) else {
            // A group: say so and name its services, rather than claiming it does not exist.
            if let Ok(members) = expand_for(&cfg, name, caller) {
                bail!("'{name}' is a group; logs takes one service: {}", members.join(", "));
            }
            bail!("unknown service '{name}'");
        };
        let re = grep.filter(|g| !g.is_empty()).map(logs::grep_regex);
        if !again {
            self.touch(name);
        }
        Ok(self.tail(svc, lines, re.as_ref()).await)
    }

    #[cfg(test)]
    pub fn snapshot(&self) -> Snapshot {
        self.snapshot_as(Caller::User)
    }

    /// The state a service shows: one that waits for its start is starting, unless it has
    /// been stopped since.
    fn shown(&self, name: &str, r: Option<&Runtime>) -> State {
        let state = r.map(|r| r.state).unwrap_or_default();
        let waits = r.is_some_and(|r| r.waiting) && !is_active(state) && self.session.is_wanted(name);
        if waits { State::Starting } else { state }
    }

    pub fn snapshot_as(&self, caller: Caller) -> Snapshot {
        // In this order: a rename changes the config while it holds the services.
        let rt = self.rt.lock().unwrap();
        let (cfg, revision) = self.cfg.read().unwrap().clone();
        let now = SystemTime::now();
        let services = cfg
            .services
            .values()
            .filter(|s| visible(&cfg, &s.name, caller))
            .map(|s| {
                let r = rt.get(&s.name);
                let state = self.shown(&s.name, r);
                let port = r.map_or(s, |r| r.live(s)).port;
                let port_open = r.is_some_and(|r| r.port_open);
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
                    port,
                    port_open,
                    pid: r.and_then(|r| r.pid),
                    uptime_secs: uptime,
                    error: r.and_then(|r| r.error.clone()).filter(|_| state != State::Starting),
                    cause: r.filter(|r| state == State::Failed && r.died).and_then(|r| r.logs.cause(r.logs_from)),
                    note: r.and_then(|r| r.note.clone()),
                    quiet: state == State::Running && r.and_then(|r| r.closed_since).is_some_and(|t| t.elapsed() >= QUIET_AFTER),
                    held_by: port.filter(|_| port_open && !is_active(state)).map(|p| self.holder_in(&cfg, &rt, p, caller)),
                    changed: r.and_then(|r| r.ran.as_ref()).is_some_and(|ran| !ran.starts_like(s)),
                    freed: r.is_some_and(|r| r.freed.is_some()),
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
        let keeps = match caller {
            Caller::User => cfg
                .groups
                .iter()
                .map(|(g, m)| (g.clone(), keeps(&cfg, std::slice::from_ref(g), m, |n| is_up(self.shown(n, rt.get(n))))))
                .filter(|(_, kept)| !kept.is_empty())
                .collect(),
            Caller::Agent => BTreeMap::new(),
        };
        let freed: BTreeMap<&String, u64> = rt
            .iter()
            .filter(|(n, _)| caller == Caller::User && cfg.services.contains_key(*n))
            .filter_map(|(n, r)| Some((n, r.freed.filter(|f| !f.seen)?.bytes)))
            .collect();
        let budget = self.budget.lock().unwrap();
        let memory = MemoryStatus {
            budget_mb: cfg.settings.memory_budget_mb,
            used_bytes,
            over: budget.over.clone(),
            freed: freed.keys().map(|n| n.to_string()).collect(),
            freed_bytes: freed.values().sum(),
            events: if caller == Caller::User { budget.events.iter().cloned().collect() } else { vec![] },
        };
        let (mut favourites, mut listed) = (vec![], BTreeMap::new());
        if caller == Caller::User {
            favourites.extend(self.listing.starred().into_iter().filter(|n| cfg.services.contains_key(n)));
            let under = self.listing.under();
            for name in cfg.services.keys() {
                let mut of = cfg.groups.iter().filter(|(_, m)| m.contains(name)).map(|(g, _)| g);
                if let (Some(first), Some(_)) = (of.next(), of.next()) {
                    let chosen = under.get(name).filter(|g| cfg.groups.get(*g).is_some_and(|m| m.contains(name)));
                    listed.insert(name.clone(), chosen.unwrap_or(first).clone());
                }
            }
        }
        Snapshot {
            config_path: cfg.path.display().to_string(),
            revision,
            services,
            groups,
            keeps,
            listed,
            restore,
            memory,
            favourites,
        }
    }

    /// Who listens on `port`, as `caller` may know it: a service that runs with it, or
    /// what was found when it was last looked up.
    fn holder_in(&self, cfg: &Config, rt: &HashMap<String, Runtime>, port: u16, caller: Caller) -> Holder {
        let ours = cfg.services.values().find(|s| rt.get(&s.name).is_some_and(|r| is_active(r.state) && r.live(s).port == Some(port)));
        match ours {
            Some(s) if visible(cfg, &s.name, caller) => Holder { name: s.name.clone(), service: true },
            Some(_) => Holder::default(),
            None => self.holders.lock().unwrap().get(&port).map(|(h, _)| h.clone()).unwrap_or_default(),
        }
    }

    /// Who listens on `port` now, as `caller` may know it; `None` when nothing does.
    pub async fn port_holder(&self, port: u16, caller: Caller) -> Option<Holder> {
        if !health::port_open(port).await {
            return None;
        }
        self.look_up_holders(&[port]).await;
        Some(self.holder_in(&self.config(), &self.rt.lock().unwrap(), port, caller))
    }

    /// Find out which programs hold `ports`, unless that is known since a moment ago.
    async fn look_up_holders(&self, ports: &[u16]) {
        for p in ports {
            let known = self.holders.lock().unwrap().get(p).is_some_and(|(_, at)| at.elapsed() < HOLDER_FOR);
            if !known {
                let name = crate::detect::running::listener_on(*p).await.unwrap_or_default();
                self.holders.lock().unwrap().insert(*p, (Holder { name, service: false }, Instant::now()));
            }
        }
    }

    /// Read the config again, at the user's request. Running processes whose service was
    /// removed, or whose type changed, are stopped.
    pub async fn reload(self: &Arc<Self>) -> Result<Reloaded> {
        let _loading = self.loading.lock().await;
        self.read_config(false).await
    }

    /// Read the config again after a change made in the app, which can take it back: a
    /// service that does not run keeps in mind what it had before.
    pub async fn reload_edited(self: &Arc<Self>) -> Result<Reloaded> {
        let _loading = self.loading.lock().await;
        self.read_config(true).await
    }

    /// The caller holds `loading`.
    async fn read_config(self: &Arc<Self>, edited: bool) -> Result<Reloaded> {
        let old = self.config();
        let new = if old.path.exists() { Config::load(&old.path)? } else { Config::empty(&old.path) };
        let mut done = Reloaded::default();
        let affected: Vec<(&String, &Service, &str)> = old
            .services
            .iter()
            .filter_map(|(name, svc)| match new.services.get(name) {
                None => Some((name, svc, "removed from config")),
                Some(n) if n.kind != svc.kind => Some((name, svc, "its type changed")),
                Some(_) => None,
            })
            .collect();
        // Hold the start locks of affected services until the new config is in place, so
        // that no start begins from the old definition in between: starts read the config
        // under this lock. A start already under way is cancelled first, as by a stop.
        // What cannot be cut short, `docker compose up`, is not waited for: that start
        // backs out when it gets there.
        let locks: Vec<_> = affected.iter().map(|(name, _, _)| self.start_lock(name)).collect();
        let mut guards = Vec::new();
        for ((name, svc, _), l) in affected.iter().zip(&locks) {
            let busy = l.try_lock().is_err();
            if self.state_of(name) == State::Starting || (busy && svc.kind == Kind::Process) {
                self.stop_one(&old, name, Caller::User, false).await;
                done.stopped.push(name.to_string());
            }
        }
        for l in &locks {
            guards.push(tokio::time::timeout(Duration::from_secs(5), l.lock()).await.ok());
        }
        for ((name, svc, why), guard) in affected.iter().zip(&guards) {
            if svc.kind == Kind::Process && matches!(self.state_of(name), State::Running | State::Starting) {
                self.stop_one(&old, name, Caller::User, false).await;
                done.stopped.push(name.to_string());
            }
            if done.stopped.contains(name) {
                done.notes.push(format!("stopped {name}: {why}"));
            }
            // Keep the entry while a process is still alive, so shutdown can still find it,
            // and while a start has still to see that it is cancelled.
            let mut rt = self.rt.lock().unwrap();
            if guard.is_some() && rt.get(*name).is_some_and(|r| r.pid.is_none()) {
                rt.remove(*name);
            }
        }
        for (name, was) in &old.services {
            let Some(now) = new.services.get(name) else { continue };
            self.with_rt(name, |r| {
                if edited && !was.starts_like(now) {
                    r.ran.get_or_insert_with(|| was.clone());
                } else if !edited && !is_active(r.state) {
                    r.ran = None;
                }
            });
        }
        self.set_config(new);
        drop(guards);
        Ok(done)
    }

    /// Rename a service, which goes on running: `write` changes the config.
    pub async fn rename(self: &Arc<Self>, old: &str, new: &str, write: impl FnOnce() -> Result<Edited> + Send + 'static) -> Result<Edited> {
        let _loading = self.loading.lock().await;
        // One of that name may just have been removed from the file: it ends first.
        if self.config().services.contains_key(new) {
            self.read_config(true).await?;
        }
        let names = self.names.write().await;
        let claimed = |name: &str| [&self.in_flight, &self.stopping].iter().any(|m| m.lock().unwrap().contains_key(name));
        if claimed(old) || matches!(self.state_of(old), State::Starting | State::Stopping) {
            bail!("{old} is starting or stopping. Rename it when that is done.");
        }
        let runs = || self.rt.lock().unwrap().get(new).is_some_and(|r| r.pid.is_some());
        if !self.config().services.contains_key(new) && (claimed(new) || runs()) {
            bail!("The {new} that was removed has not stopped yet. Try again when it has.");
        }
        let edited = tokio::task::spawn_blocking(write).await??;
        {
            // Under this lock, so that a status shows all of it or nothing.
            let mut rt = self.rt.lock().unwrap();
            let mut cfg = (*self.config()).clone();
            if let Some(svc) = cfg.services.remove(old) {
                cfg.services.insert(new.into(), Service { name: new.into(), ..svc });
            }
            let lists = cfg.services.values_mut().map(|s| &mut s.needs).chain(cfg.groups.values_mut());
            lists.flatten().filter(|n| *n == old).for_each(|n| *n = new.into());
            if let Some(mut r) = rt.remove(old) {
                *r.name.lock().unwrap() = new.into();
                if let Some(ran) = &mut r.ran {
                    ran.name = new.into();
                }
                rt.insert(new.into(), r);
            }
            self.starts.lock().unwrap().remove(old);
            self.session.rename(old, new);
            let mut budget = self.budget.lock().unwrap();
            // One of the new name may have been removed since.
            budget.failed.remove(new);
            if budget.failed.remove(old) {
                budget.failed.insert(new.into());
            }
            drop(budget);
            if let Err(e) = self.listing.rename_service(old, new) {
                say!("warning: cannot save the star or place of {new}: {e}");
            }
            self.set_config(cfg);
        }
        drop(names);
        // For what else has changed in the files since they were read.
        self.read_config(true).await?;
        Ok(edited)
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
        drop(self.ending.write().await);
        self.session.update(|d| d.processes.retain(|_, p| proc::group_alive(p.pid)));
        self.session.release();
    }

    /// Stop a process group, so that a shutdown meanwhile waits for it.
    async fn end_group(&self, pid: u32, grace: Duration) {
        let _ending = self.ending.read().await;
        proc::terminate_group(pid, grace).await;
    }

    // ---- start -------------------------------------------------------------

    /// Start a service that is wanted. One that has been stopped since its start was asked
    /// for, while it waited for room or for what it needs, is not wanted any more.
    async fn start_one(self: &Arc<Self>, name: &str) -> OpResult {
        let lock = self.start_lock(name);
        let _guard = lock.lock().await;
        loop {
            if let Some(r) = self.start_locked(name).await {
                return r;
            }
        }
    }

    /// One try, under the start lock. `None`: a restart has cut it short, and wants it to run.
    async fn start_locked(self: &Arc<Self>, name: &str) -> Option<OpResult> {
        let quitting = || self.shutting_down.load(Ordering::SeqCst);
        let refused = || Some(OpResult::failed(name, "PortKeep is shutting down", vec![]));
        if quitting() {
            return refused();
        }
        // Read the definition under the lock, so a reload that happened meanwhile counts.
        let cfg = self.config();
        let Some(svc) = cfg.services.get(name) else {
            return Some(OpResult::failed(name, "not in config", vec![]));
        };

        // Let a stop in progress finish before starting again. A shutdown does not wait as
        // long for this start as that stop may take: what it launched then would be left.
        let wait_until = Instant::now() + svc.stop_timeout + Duration::from_secs(5);
        while self.with_rt(name, |r| r.state == State::Stopping || r.stops > 0) && Instant::now() < wait_until && !quitting() {
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        if quitting() {
            return refused();
        }
        if svc.kind != Kind::Process {
            let (live, look) = self.with_rt(name, |r| (r.live(svc).clone(), r.look()));
            let st = Self::container_state(&live).await;
            self.apply_container_state(&live, st, look, false);
        }
        if self.state_of(name) == State::Running {
            self.touch(name);
            return Some(OpResult::ok(svc, " (already running)"));
        }

        // A stop that arrives from here on cancels this start: it sets this again, after the
        // service has left the wanted set.
        let cancelled = self.with_rt(name, |r| {
            if !self.session.is_wanted(name) {
                return true;
            }
            r.stop_requested = false;
            r.op_epoch += 1;
            r.ran = Some(svc.clone());
            r.freed = None;
            r.closed_since = None;
            r.logs_from = r.logs.begin_run();
            r.died = false;
            false
        });
        if cancelled {
            return Some(OpResult::failed(name, "stopped before it was ready", vec![]));
        }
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
                self.measure.notify_one();
                Some(OpResult::ok(svc, ""))
            }
            Err(e) => {
                let reason = e.to_string();
                let tail = self.tail(svc, 10, None).await;
                let (stopped, again) = self.with_rt(name, |r| {
                    r.op_epoch += 1;
                    if r.stop_requested {
                        r.state = State::Stopped;
                    } else {
                        r.state = State::Failed;
                        r.error = Some(reason.clone());
                    }
                    r.pid = None;
                    r.logs.push(&format!("── failed: {reason} ──"));
                    (r.stop_requested, r.again)
                });
                if stopped && again && self.session.is_wanted(name) {
                    return None;
                }
                let reason = if stopped { "stopped before it was ready".into() } else { reason };
                Some(OpResult::failed(name, &reason, tail))
            }
        }
    }

    async fn start_process(self: &Arc<Self>, svc: &Service) -> Result<()> {
        if !svc.dir.is_dir() {
            bail!("directory not found: {}", svc.dir.display());
        }
        // Agents can read this error, in the status and in the log of a service they see.
        let reader = if svc.ai { Caller::Agent } else { Caller::User };
        if let Some(p) = svc.port
            && let Some(holder) = self.port_holder(p, reader).await
        {
            // Who has it is known at once, not from the next poll on.
            self.with_rt(&svc.name, |r| r.port_open = true);
            bail!("port {p} is in use by {holder}");
        }
        let (mut child, outputs) = proc::spawn(svc).map_err(|e| anyhow!("could not launch: {e}"))?;
        let pid = child.id().ok_or_else(|| anyhow!("process exited immediately"))?;
        let (tx, rx) = watch::channel(false);
        let name = svc.name.clone();
        let (generation, seq, named) = self.with_rt(&name, |r| {
            r.generation += 1;
            r.state = State::Starting;
            r.pid = Some(pid);
            r.started_at = Some(SystemTime::now());
            r.error = None;
            r.note = None;
            r.exited = Some(rx.clone());
            r.logs.push(&format!("── start (pid {pid}) ──"));
            (r.generation, r.logs.next_seq(), r.name.clone())
        });
        for (i, out) in outputs.into_iter().enumerate() {
            self.pipe_logs(named.clone(), (pid, i), out);
        }
        let core = self.clone();
        tokio::spawn(async move {
            let status = child.wait().await;
            let leftover = core.on_exit(&named, generation, pid, &status);
            let _ = tx.send(true);
            // The leader died on its own: clean up anything it left in its group.
            if leftover {
                core.end_group(pid, Duration::from_secs(5)).await;
            }
            if !proc::group_alive(pid) {
                core.session.gone(pid);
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
                    self.end_group(pid, svc.stop_timeout).await;
                }
                Err(e)
            }
        }
    }

    /// Returns whether the leader died on its own and left members in its group.
    fn on_exit(&self, name: &Arc<Mutex<String>>, generation: u64, pid: u32, status: &std::io::Result<std::process::ExitStatus>) -> bool {
        let (success, desc) = describe_exit(status);
        let unexpected = self.with_named(name, |r| {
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
                r.died = status.as_ref().is_ok_and(|s| s.code().is_some());
            }
            true
        });
        unexpected == Some(true) && proc::group_alive(pid)
    }

    fn pipe_logs(self: &Arc<Self>, name: Arc<Mutex<String>>, stream: logs::Stream, mut reader: Box<dyn AsyncRead + Unpin + Send>) {
        let core = self.clone();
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
                if !lines.is_empty() || !pending.is_empty() {
                    // The last character may be cut in half: the rest of it comes next.
                    let open = String::from_utf8_lossy(&pending);
                    core.with_named(&name, |r| {
                        lines.iter().for_each(|l| r.logs.push(l));
                        r.logs.set_open(stream, open.trim_end_matches('\u{fffd}'));
                    });
                }
            }
            if !pending.is_empty() {
                core.with_named(&name, |r| {
                    r.logs.set_open(stream, "");
                    r.logs.push(&String::from_utf8_lossy(&pending));
                });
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
            if let Some(rx) = &exited
                && *rx.borrow()
            {
                let why = self.with_rt(&svc.name, |r| r.error.clone()).unwrap_or_else(|| "exited".into());
                bail!("{why} during startup");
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
            if ok && let Some(p) = port {
                ok = if svc.kind == Kind::Process { health::port_open(p).await } else { health::port_serving(p).await };
            }
            if ok && let Some(url) = &ready.http {
                ok = health::http_ok(url).await;
            }
            if ok && let Some(re) = &log_re {
                ok = match svc.kind {
                    Kind::Process => self.with_rt(&svc.name, |r| r.logs.any_since(log_seq, re)),
                    _ => docker::logs(svc, 2000, Some(since_unix))
                        .await
                        .is_ok_and(|t| t.lines().any(|l| re.is_match(&logs::strip_ansi(l)))),
                };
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

    async fn stop_one(self: &Arc<Self>, cfg: &Config, name: &str, caller: Caller, again: bool) -> OpResult {
        let Some(svc) = cfg.services.get(name).map(|s| self.live(s)) else {
            return OpResult::failed(name, "not in config", vec![]);
        };
        self.with_rt(name, |r| (r.again, r.stops) = (again, r.stops + 1));
        let res = match svc.kind {
            Kind::Process => self.stop_process(&svc).await,
            Kind::Docker | Kind::Compose => self.stop_container(&svc).await,
        };
        self.with_rt(name, |r| r.stops = r.stops.saturating_sub(1));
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
                OpResult::new(name, true, line)
            }
            Err(e) => OpResult::failed(name, &e.to_string(), vec![]),
        }
    }

    /// Returns whether there was something to stop.
    async fn stop_process(&self, svc: &Service) -> Result<bool> {
        let target = self.with_rt(&svc.name, |r| {
            r.stop_requested = true;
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
        self.end_group(pid, svc.stop_timeout).await;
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
        self.session.gone(pid);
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
            r.op_epoch += 1;
            if running {
                r.state = State::Stopping;
            }
        });
        if running
            && let Err(e) = docker::stop(svc).await
            && !starting
        {
            self.with_rt(&svc.name, |r| r.state = State::Running);
            bail!(e);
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
        Flight::new(&self.in_flight, names)
    }

    /// Show those of `names` that do not run, or stop now, as starting, until each leaves or
    /// the queue ends.
    fn queue<'a>(&'a self, names: &'a [String]) -> Queue<'a> {
        for n in names {
            self.with_rt(n, |r| (r.waiting, r.freed) = (true, None));
        }
        Queue { core: self, names }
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

    /// Log a budget line and keep it for [`MemoryStatus`].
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
        let (still, over): (BTreeSet<String>, BTreeSet<String>) = failed.into_iter().partition(|n| self.state_of(n) == State::Running);
        // Only those: a name may have come in meanwhile.
        self.budget.lock().unwrap().failed.retain(|n| !over.contains(n));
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
            // To write: no start claims it between this look and the stop's own claim.
            let held = self.names.write().await;
            // A start may have claimed it, or shutdown begun, or it was renamed, since the plan was made.
            if self.shutting_down.load(Ordering::SeqCst)
                || self.in_flight.lock().unwrap().contains_key(name)
                || self.state_of(name) != State::Running
            {
                continue;
            }
            let _claim = self.give_up(std::slice::from_ref(name));
            drop(held);
            let (mem, used) = self.with_rt(name, |r| (r.mem.filter(|m| *m > 0).or(r.last_mem).unwrap_or(0), r.last_used));
            let ago = used.map_or("not used yet".to_string(), |t| format!("last used {} ago", memory::fmt_ago(t.elapsed().as_secs())));
            let detail = format!("{}, {ago}", memory::fmt(mem));
            self.with_rt(name, |r| r.logs.push(&format!("── stopping: memory budget ({detail}) ──")));
            let r = self.stop_one(cfg, name, Caller::User, false).await;
            if r.ok {
                self.with_rt(name, |r| r.freed = Some(Freed { bytes: mem, seen: false }));
            }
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

    /// The user has seen that `names` were stopped for the budget. Others may have followed.
    pub fn freed_seen(&self, names: &[String]) {
        let mut rt = self.rt.lock().unwrap();
        for name in names {
            if let Some(freed) = rt.get_mut(name).and_then(|r| r.freed.as_mut()) {
                freed.seen = true;
            }
        }
    }

    /// Measure memory and enforce the budget now, not at the next sample: it has changed.
    pub async fn check_memory(self: &Arc<Self>) {
        self.rt.lock().unwrap().values_mut().filter_map(|r| r.freed.as_mut()).for_each(|f| f.seen = true);
        self.sample_memory().await;
        self.enforce_budget().await;
    }

    /// Mark services with an established connection on their port as used. A container also
    /// while it is not known to run: Docker may be late to say so, and the budget would stop
    /// it as the least recently used.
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
            if let Some(r) = rt.get_mut(&svc.name)
                && r.live(svc).port.is_some_and(|p| ports.contains(&p))
                && (svc.kind != Kind::Process || matches!(r.state, State::Running | State::Starting))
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
        let active: Vec<(Service, Option<u32>)> = {
            let rt = self.rt.lock().unwrap();
            cfg.services
                .values()
                .filter_map(|s| rt.get(&s.name).filter(|r| is_active(r.state)).map(|r| (r.live(s).clone(), r.pid)))
                .collect()
        };
        let mut measured: HashMap<String, u64> = HashMap::new();
        if active.iter().any(|(s, pid)| s.kind == Kind::Process && pid.is_some())
            && let Some(rows) = memory::process_table().await
        {
            for (svc, pid) in &active {
                if let Some(pid) = pid {
                    measured.insert(svc.name.clone(), memory::tree_bytes(&rows, *pid));
                }
            }
        }
        if active.iter().any(|(s, _)| s.kind != Kind::Process)
            && let Ok(stats) = docker::stats().await
        {
            let mut ids: HashMap<std::path::PathBuf, Option<HashMap<String, Vec<String>>>> = HashMap::new();
            for (svc, _) in &active {
                let bytes = match svc.kind {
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
                    measured.insert(svc.name.clone(), b);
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
                match docker::logs(&self.live(svc), fetch, None).await {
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
            let mut tick = tokio::time::interval(MEM_EVERY);
            tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            loop {
                tokio::select! {
                    _ = tick.tick() => {
                        core.sample_memory().await;
                        core.enforce_budget().await;
                    }
                    _ = core.measure.notified() => {
                        tokio::time::sleep(MEASURE_AFTER).await;
                        core.sample_memory().await;
                    }
                }
            }
        });
    }

    async fn poll(self: &Arc<Self>) {
        let cfg = self.config();
        let live: Vec<Service> = cfg.services.values().map(|s| self.live(s)).collect();
        let mut set = JoinSet::new();
        for svc in &live {
            if let Some(p) = svc.port {
                let container = svc.kind != Kind::Process;
                let look = self.with_rt(&svc.name, |r| r.look());
                set.spawn(async move {
                    let open = if container { health::port_serving(p).await } else { health::port_open(p).await };
                    (look, p, open)
                });
            }
        }
        // Before the ports, so that a container found running is not taken for another
        // program on its port. One that Docker is slow to tell of is seen by a later poll.
        if live.iter().any(|s| s.kind != Kind::Process)
            && let Ok(asking) = self.asking_docker.clone().try_lock_owned()
        {
            let core = self.clone();
            let asked = tokio::spawn(async move {
                core.refresh_containers(&live).await;
                drop(asking);
            });
            let _ = tokio::time::timeout(DOCKER_PATIENCE, asked).await;
        }
        let mut held = Vec::new();
        while let Some(Ok(((name, epoch), port, open))) = set.join_next().await {
            let idle = self.with_named(&name, |r| {
                if r.op_epoch == epoch {
                    r.port_open = open;
                    if open || r.state != State::Running {
                        r.closed_since = None;
                    } else {
                        r.closed_since.get_or_insert_with(Instant::now);
                    }
                }
                open && !is_active(r.state)
            });
            held.extend((idle == Some(true)).then_some(port));
        }
        self.look_up_holders(&held).await;
    }

    async fn refresh_containers(&self, live: &[Service]) {
        let mut compose_files = BTreeMap::new();
        for svc in live {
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
            let looks: Vec<_> = svcs.iter().map(|s| self.with_rt(&s.name, |r| r.look())).collect();
            let states = docker::compose_ps(&file).await;
            for (svc, look) in svcs.into_iter().zip(looks) {
                let st = states.as_ref().map(|m| m.get(svc.compose_service.as_deref().unwrap_or_default()).cloned());
                self.apply_container_state(svc, st.map_err(Clone::clone), look, true);
            }
        }
    }

    async fn refresh_container(&self, svc: &Service) {
        let look = self.with_rt(&svc.name, |r| r.look());
        let st = Self::container_state(svc).await;
        self.apply_container_state(svc, st, look, true);
    }

    /// Apply a sampled container state. Skipped while a start holds the service's
    /// lock (`from_poll`), or when an operation changed the state since the [`Runtime::look`].
    fn apply_container_state(&self, svc: &Service, st: Result<Option<docker::CState>, String>, look: (Arc<Mutex<String>>, u64), from_poll: bool) {
        if from_poll && self.start_lock(&svc.name).try_lock().is_err() {
            return;
        }
        self.with_named(&look.0, |r| {
            if r.op_epoch != look.1 || matches!(r.state, State::Starting | State::Stopping) {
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
                        r.ran = Some(svc.clone());
                        r.freed = None;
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

    /// A web server to run as a service: `python3 WEB PORT`.
    const WEB: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/src/testdata/web.py");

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
            cmd = "exec python3 '{WEB}' {p1}"
            port = {p1}
            [services.api]
            cmd = "exec python3 '{WEB}' {p2}"
            port = {p2}
            needs = ["db"]
            ready = {{ http = "http://127.0.0.1:{p2}/", timeout = 20 }}
            [groups]
            all = ["api", "db"]
        "#
        ));
        let r = c.start("api").await.unwrap();
        if r.iter().any(|x| x.line.contains("is in use by")) {
            panic!("{:?}\n{}\n{}", r, who_listens(p1), who_listens(p2));
        }
        let lines: Vec<&str> = r.iter().map(|x| x.line.as_str()).collect();
        assert_eq!(lines, [format!("ok db :{p1}"), format!("ok api :{p2}")], "{r:?}");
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
    async fn a_stop_counts_while_a_service_waits_to_start() {
        let c = core(
            "[services.db]\ncmd = \"sleep 0.5; echo up; exec sleep 300\"\nready = { log = \"up\" }\nstop_timeout = 1\n\
             [services.web]\ncmd = \"exec sleep 300\"\nneeds = [\"db\"]\nstop_timeout = 1\n",
        );
        for one in [true, false] {
            let start = {
                let c = c.clone();
                let web = ["web".to_string()];
                tokio::spawn(async move { if one { c.start_as("web", Caller::User).await } else { c.start_many_as(&web, Caller::User).await } })
            };
            until("db", 5, || c.state_of("db") == State::Starting).await;
            let shown = || c.snapshot().services.into_iter().find(|s| s.name == "web").unwrap().state;
            assert_eq!((shown(), c.state_of("web")), (State::Starting, State::Stopped));
            c.stop("web").await.unwrap();
            assert_eq!(shown(), State::Stopped);
            let r = start.await.unwrap().unwrap();
            assert_eq!(r.last().unwrap().line, "failed web: stopped before it was ready");
            assert_eq!((c.state_of("db"), shown()), (State::Running, State::Stopped));
            c.stop("db").await.unwrap();
        }
        // Stop all is for what waits too.
        let start = {
            let c = c.clone();
            tokio::spawn(async move { c.start_all_as(Caller::User).await })
        };
        until("db", 5, || c.state_of("db") == State::Starting).await;
        assert_eq!(c.stop_all().await.len(), 2);
        start.await.unwrap().unwrap();
        assert!(c.snapshot().services.iter().all(|s| s.state == State::Stopped));
    }

    #[tokio::test]
    async fn a_restart_does_not_cancel_a_start_that_waits_for_the_service() {
        let c = core(
            "[services.a]\ncmd = \"sleep 2; echo up; exec sleep 300\"\nready = { log = \"up\" }\nstop_timeout = 1\n\
             [services.db]\ncmd = \"exec sleep 300\"\nstop_timeout = 1\n\
             [services.web]\ncmd = \"exec sleep 300\"\nneeds = [\"a\", \"db\"]\nstop_timeout = 1\n",
        );
        let start = {
            let c = c.clone();
            tokio::spawn(async move { c.start_as("web", Caller::User).await })
        };
        until("a", 5, || c.state_of("a") == State::Starting).await;
        assert!(c.restart_as("db", Caller::User).await.unwrap()[0].ok);
        assert_eq!(c.state_of("a"), State::Starting, "web still waits");
        // Nor one that waits for the service to be ready.
        assert!(c.restart_as("a", Caller::User).await.unwrap()[0].ok);
        let r = start.await.unwrap().unwrap();
        assert!(r.iter().all(|r| r.ok), "{:?}", lines(&r));
        assert_eq!(c.state_of("web"), State::Running);
        assert_eq!(c.with_rt("a", |r| r.logs.tail(50, None).iter().filter(|l| l.contains("── start (")).count()), 2);
    }

    #[tokio::test]
    async fn a_stop_of_what_a_batch_needs_is_not_undone_by_the_batch() {
        let c = core(
            "[services.a]\ncmd = \"sleep 1; echo up; exec sleep 300\"\nready = { log = \"up\" }\nstop_timeout = 1\n\
             [services.db]\ncmd = \"exec sleep 300\"\nstop_timeout = 1\n\
             [services.web]\ncmd = \"exec sleep 300\"\nneeds = [\"db\"]\n",
        );
        // It has not started yet, or it runs already.
        for running in [false, true] {
            if running {
                assert!(c.start("db").await.unwrap()[0].ok);
            }
            let batch = {
                let c = c.clone();
                tokio::spawn(async move { c.start_all_as(Caller::User).await })
            };
            until("a", 5, || c.state_of("a") == State::Starting).await;
            c.stop("db").await.unwrap();
            let r = lines(&batch.await.unwrap().unwrap());
            assert_eq!(r, ["ok a", "failed db: stopped before it was ready", "failed web: not started: db was stopped"]);
            assert_eq!(["a", "db", "web"].map(|n| c.state_of(n)), [State::Running, State::Stopped, State::Stopped]);
            c.stop("a").await.unwrap();
        }
    }

    #[tokio::test]
    async fn a_restart_never_shows_as_stopped_and_can_be_stopped() {
        let c = core("[services.web]\ncmd = \"exec sleep 300\"\nstop_timeout = 1\n[services.stubborn]\ncmd = \"trap '' TERM; echo up; while true; do sleep 1; done\"\nready = { log = \"up\" }\nstop_timeout = 1\n[groups]\nall = [\"stubborn\", \"web\"]\n");
        assert!(c.start("web").await.unwrap()[0].ok);
        let restart = {
            let c = c.clone();
            tokio::spawn(async move { c.restart_as("web", Caller::User).await })
        };
        let shown = |name: &str| c.snapshot().services.into_iter().find(|s| s.name == name).unwrap().state;
        let mut seen = Vec::new();
        while !restart.is_finished() {
            seen.push(shown("web"));
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
        seen.dedup();
        assert!(restart.await.unwrap().unwrap()[0].ok);
        assert!(seen.contains(&State::Stopping) && !seen.contains(&State::Stopped), "{seen:?}");
        // Two at once do not cancel each other.
        let _ = tokio::join!(c.restart_as("web", Caller::User), c.restart_as("web", Caller::User));
        assert_eq!(shown("web"), State::Running);
        c.stop("web").await.unwrap();
        assert_eq!(shown("web"), State::Stopped);
        // One that is stopped while its restart stops it stays stopped.
        assert!(c.start("stubborn").await.unwrap()[0].ok);
        let restart = |name: &'static str| {
            let c = c.clone();
            tokio::spawn(async move { c.restart_as(name, Caller::User).await })
        };
        let r = restart("stubborn");
        until("the stop", 5, || c.state_of("stubborn") == State::Stopping).await;
        c.stop("stubborn").await.unwrap();
        assert_eq!(r.await.unwrap().unwrap()[0].line, "failed stubborn: stopped before it was ready");
        assert_eq!(shown("stubborn"), State::Stopped);
        // So does one in a group while another one is stopped, and it shows that all the time.
        assert!(c.start("all").await.unwrap().iter().all(|r| r.ok));
        let r = restart("all");
        until("the stop", 5, || c.state_of("stubborn") == State::Stopping).await;
        let e = c.rename("web", "site", || unreachable!()).await.unwrap_err();
        assert!(e.to_string().contains("Rename it when that is done"), "{e}");
        c.stop("web").await.unwrap();
        while !r.is_finished() {
            assert_eq!(shown("web"), State::Stopped);
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
        assert_eq!((shown("stubborn"), shown("web")), (State::Running, State::Stopped));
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
    async fn what_was_seen_before_a_start_failed_does_not_undo_the_failure() {
        let c = core("[services.a]\ncmd = \"sleep 1; exit 3\"\nready = { log = \"never printed\" }\n");
        let c2 = c.clone();
        let start = tokio::spawn(async move { c2.start("a").await.unwrap() });
        let until = Instant::now() + Duration::from_secs(10);
        while c.state_of("a") != State::Starting && Instant::now() < until {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        // A poll asks Docker while the container is up, and has the answer once it is not.
        let look = c.with_rt("a", |r| r.look());
        assert!(!start.await.unwrap()[0].ok);
        let up = docker::CState { running: true, exit_code: 0, health: None };
        c.apply_container_state(&c.config().services["a"], Ok(Some(up)), look, true);
        assert_eq!(c.state_of("a"), State::Failed);
    }

    #[tokio::test]
    async fn failure_after_an_earlier_stop_is_still_a_failure() {
        let port = free_port();
        let c = core(&format!("[services.web]\ncmd = \"exec python3 '{WEB}' {port}\"\nport = {port}\n"));
        assert!(c.start("web").await.unwrap()[0].ok);
        assert!(c.stop("web").await.unwrap()[0].ok);
        let _taken = std::net::TcpListener::bind(("127.0.0.1", port)).unwrap();
        let r = c.start("web").await.unwrap();
        assert!(r[0].line.contains("is in use by"), "{}", r[0].line);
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
    async fn shutdown_waits_for_what_a_stop_under_way_has_yet_to_end() {
        // The leader ends when asked, its child does not: only the stop knows of it then.
        let marker = format!("pk-stubborn-{}", std::process::id());
        let c = core(&format!(
            "[services.a]\ncmd = \"sh -c 'trap \\\"\\\" TERM; while :; do sleep 0.2; done; echo {marker}' & exec sleep 308\"\nstop_timeout = 2\n"
        ));
        assert!(c.start("a").await.unwrap()[0].ok);
        let c2 = c.clone();
        let stop = tokio::spawn(async move { c2.stop("a").await.unwrap() });
        let until = Instant::now() + Duration::from_secs(10);
        while c.with_rt("a", |r| r.pid.is_some()) && Instant::now() < until {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert!(!pids_matching(&marker).is_empty(), "the child outlives its leader");
        c.shutdown().await;
        assert!(pids_matching(&marker).is_empty());
        assert!(stop.await.unwrap()[0].ok);
    }

    #[tokio::test]
    async fn a_start_that_waits_for_a_stop_gives_up_when_portkeep_quits() {
        let c = core("[services.a]\ncmd = \"exec sleep 307\"\nstop_timeout = 60\n");
        c.with_rt("a", |r| r.stops = 1); // a stop under way, that takes its time
        let c2 = c.clone();
        let start = tokio::spawn(async move { c2.start("a").await.unwrap() });
        let until = Instant::now() + Duration::from_secs(10);
        while c.start_lock("a").try_lock().is_ok() && Instant::now() < until {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        tokio::time::timeout(Duration::from_secs(5), c.shutdown()).await.expect("the start does not hold it up");
        c.with_rt("a", |r| r.stops = 0);
        let r = start.await.unwrap();
        assert!(r[0].line.contains("shutting down"), "{}", r[0].line);
        assert_eq!(c.with_rt("a", |r| (r.pid, r.generation)), (None, 0), "nothing was launched");
    }

    #[tokio::test]
    async fn reload_stops_removed_services_and_clears_port() {
        let port = free_port();
        let dir = std::env::temp_dir().join(format!("pk-reload-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("config.toml");
        std::fs::write(&path, format!("[services.web]\ncmd = \"exec python3 '{WEB}' {port}\"\nport = {port}\n")).unwrap();
        let c = Reaper(Core::new(Config::load(&path).unwrap()));
        assert!(c.start("web").await.unwrap()[0].ok);
        c.with_rt("web", |r| r.port_open = true);
        assert!(c.stop("web").await.unwrap()[0].ok);
        assert!(!c.snapshot().services[0].port_open, "port_open should clear on stop");
        let r = c.start("web").await.unwrap();
        assert!(r[0].ok, "{:?}", r);
        std::fs::write(&path, "[services.other]\ncmd = \"true\"\n").unwrap();
        let done = c.reload().await.unwrap();
        assert_eq!(done.notes, ["stopped web: removed from config"]);
        assert_eq!(done.stopped, ["web"]);
        assert!(!health::port_open(port).await);
        std::fs::remove_dir_all(&dir).ok();
    }

    #[tokio::test]
    async fn removing_a_service_cancels_its_start() {
        let dir = std::env::temp_dir().join(format!("pk-cancel-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("config.toml");
        let other = "[services.other]\ncmd = \"true\"\n";
        let slow = format!("{other}[services.slow]\ncmd = \"exec sleep 300\"\nready = {{ log = \"never\", timeout = 30 }}\n");
        std::fs::write(&path, &slow).unwrap();
        let c = Reaper(Core::new(Config::load(&path).unwrap()));
        let start = {
            let c = c.0.clone();
            tokio::spawn(async move { c.start_as("slow", Caller::User).await })
        };
        until("the start", 5, || c.state_of("slow") == State::Starting).await;
        std::fs::write(&path, other).unwrap();
        let begun = Instant::now();
        let done = c.reload().await.unwrap();
        assert!(begun.elapsed() < Duration::from_secs(5), "it waited for the start: {:?}", begun.elapsed());
        assert_eq!((done.notes, done.stopped), (vec!["stopped slow: removed from config".to_string()], vec!["slow".to_string()]));
        assert_eq!(lines(&start.await.unwrap().unwrap()), ["failed slow: stopped before it was ready"]);
        assert!(c.rt.lock().unwrap().get("slow").is_none(), "nothing of it is left");
        std::fs::remove_dir_all(&dir).ok();
    }

    #[tokio::test]
    async fn agents_cannot_see_or_control_hidden_services() {
        let (p1, p2) = (free_port(), free_port());
        let c = core(&format!(
            r#"
            [services.secret-db]
            cmd = "exec python3 '{WEB}' {p1}"
            port = {p1}
            ai = false
            [services.api]
            cmd = "exec python3 '{WEB}' {p2}"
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
        assert!(c.logs_as("secret-db", 5, None, a, false).await.is_err());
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
        assert!(r[0].line.contains("is in use by"), "{}", r[0].line);
    }

    // ---- what the app shows and changes --------------------------------------------

    #[tokio::test]
    async fn a_group_stop_keeps_what_a_running_group_uses() {
        let quick = "cmd = \"echo up; exec sleep 300\"\nready = { log = \"up\" }\n";
        let services = ["blog", "cms", "db", "redis", "shop", "mock"].map(|n| format!("[services.{n}]\n{quick}")).concat();
        let c = core(&format!(
            "{services}[services.api]\n{quick}needs = [\"db\", \"redis\"]\n\
             [groups]\nblogs = [\"blog\", \"cms\", \"db\"]\nshops = [\"shop\", \"api\", \"db\", \"redis\"]\npay = [\"api\", \"mock\"]\n",
        ));
        let kept = |g: &str| {
            let keeps = c.snapshot().keeps;
            keeps.get(g).into_iter().flatten().map(|k| format!("{}: {}", k.name, k.by.join(", "))).collect::<Vec<_>>()
        };
        c.start("shops").await.unwrap();
        assert!(kept("shops").is_empty(), "nothing outside the group runs");
        assert_eq!(kept("blogs"), ["db: shops"]);
        c.start("blog").await.unwrap();
        assert_eq!(kept("shops"), ["db: blogs"]);
        c.start("mock").await.unwrap();
        // The api is kept for pay, and so is what it needs.
        assert_eq!(kept("shops"), ["api: pay", "db: blogs, pay", "redis: pay"]);
        let r = c.stop("shops").await.unwrap();
        assert_eq!(lines(&r), ["ok shop", "kept api: pay uses it", "kept db: blogs, pay use it", "kept redis: pay uses it"]);
        assert_eq!(r[2].kept_for, ["blogs", "pay"]);
        assert_eq!(c.state_of("db"), State::Running);

        // Groups stopped together do not keep anything for each other.
        let names = |n: &[&str]| n.iter().map(|n| n.to_string()).collect::<Vec<_>>();
        c.start("shop").await.unwrap();
        let r = c.stop_many_as(&names(&["shops", "pay"]), Caller::User).await.unwrap();
        assert_eq!(lines(&r).last().unwrap(), "kept db: blogs uses it");
        assert_eq!(c.state_of("api"), State::Stopped);
        // A service that is named is stopped, whoever uses it.
        let r = c.stop_many_as(&names(&["shops", "db"]), Caller::User).await.unwrap();
        assert!(r.iter().all(|r| r.kept_for.is_empty()));
        assert_eq!(c.state_of("db"), State::Stopped);
        // One stopped with the group no longer uses anything.
        c.start_many_as(&names(&["blogs", "api"]), Caller::User).await.unwrap();
        let r = c.stop_many_as(&names(&["blogs", "api", "redis"]), Caller::User).await.unwrap();
        assert!(r.iter().all(|r| r.kept_for.is_empty()), "{:?}", lines(&r));
        assert_eq!(c.state_of("db"), State::Stopped);
    }

    #[tokio::test]
    async fn an_agent_that_stops_a_group_leaves_what_a_hidden_service_still_uses() {
        let c = core(
            "[services.db]\ncmd = \"exec sleep 300\"\n[services.worker]\ncmd = \"exec sleep 300\"\nneeds = [\"db\"]\nai = false\n\
             [groups]\na = [\"db\", \"worker\"]\nb = [\"db\", \"worker\"]\n",
        );
        c.start("a").await.unwrap();
        // The worker, which the agent cannot stop, goes on in the other group.
        assert_eq!(lines(&c.stop_as("a", Caller::Agent).await.unwrap()), ["kept db: b uses it"]);
        assert_eq!((c.state_of("db"), c.state_of("worker")), (State::Running, State::Running));
        assert!(c.stop("a").await.unwrap().iter().all(|r| r.kept_for.is_empty()), "nothing else of b runs");
        assert_eq!(c.state_of("db"), State::Stopped);
    }

    #[tokio::test]
    async fn a_hidden_service_that_has_the_port_is_not_named_where_agents_read() {
        let port = free_port();
        let c = core(&format!(
            "[services.vault]\ncmd = \"exec python3 '{WEB}' {port}\"\nport = {port}\nai = false\n\
             [services.web]\ncmd = \"true\"\nport = {port}\n",
        ));
        c.start("vault").await.unwrap();
        for caller in [Caller::Agent, Caller::User] {
            let r = c.start_as("web", caller).await.unwrap();
            assert_eq!(r[0].line, format!("failed web: port {port} is in use by another program"));
        }
        assert!(!c.logs("web", 50, None).await.unwrap().concat().contains("vault"));
        // At once, not from the next poll on.
        let holder = |caller| c.snapshot_as(caller).services.into_iter().find(|s| s.name == "web").unwrap().held_by.unwrap();
        assert_eq!((holder(Caller::User).name.as_str(), holder(Caller::Agent).name.as_str()), ("vault", ""));
    }

    #[tokio::test]
    async fn a_line_that_has_not_ended_is_in_the_log_already() {
        let c = core("[services.a]\ncmd = \"echo hello; printf 'Continue? '; sleep 1; echo yes; exec sleep 300\"\nready = { log = \"Continue\" }\n");
        assert!(c.start("a").await.unwrap()[0].ok, "a prompt can say that it is ready");
        let logs = || c.with_rt("a", |r| r.logs.tail(2, None));
        assert_eq!(logs(), ["hello", "Continue? "]);
        until("the rest of the line", 5, || logs() == ["hello", "Continue? yes"]).await;
    }

    /// A core of a config file in a folder of its own, with a saved session.
    fn core_of_file(test: &str, toml: &str) -> (Reaper, std::path::PathBuf) {
        let session = session_path(test);
        let path = session.with_file_name("config.toml");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, toml).unwrap();
        let s = Session::open_at(&session, &path).unwrap();
        (Reaper(Core::with_session(Config::load(&path).unwrap(), s)), path)
    }

    #[tokio::test]
    async fn a_running_service_is_renamed_without_a_restart() {
        let (c, path) = core_of_file(
            "rename",
            "[services.api]\ncmd = \"echo first; sleep 1; echo second; exec sleep 300\"\nready = { log = \"first\" }\n\
             [services.web]\ncmd = \"exec sleep 300\"\nneeds = [\"api\"]\n[groups]\ng = [\"api\", \"web\"]\nh = [\"api\"]\n",
        );
        c.start("api").await.unwrap();
        c.set_favourite("api", true).unwrap();
        c.list_under("api", "h").unwrap();
        c.budget.lock().unwrap().failed.insert("api".into());
        let pid = c.with_rt("api", |r| r.pid).unwrap();
        let rename = async |old: &str, new: &str| {
            let (main, o, n) = (path.clone(), old.to_string(), new.to_string());
            c.rename(old, new, move || crate::service_edit::rename_service(&main, &o, &n)).await
        };
        rename("api", "shop-api").await.unwrap();
        let snap = c.snapshot();
        let of = |n: &str| snap.services.iter().find(|s| s.name == n).unwrap();
        assert_eq!((of("shop-api").state, of("shop-api").pid, of("shop-api").changed), (State::Running, Some(pid), false));
        assert_eq!(of("web").needs, ["shop-api"]);
        assert_eq!(c.failed_stops(), BTreeSet::from(["shop-api".to_string()]), "not tried again under the new name");
        assert_eq!((snap.favourites, snap.listed.get("shop-api").map(String::as_str)), (vec!["shop-api".to_string()], Some("h")));
        assert_eq!(wanted(c.session.file_path().unwrap()), ["shop-api"]);
        assert_eq!(saved(c.session.file_path().unwrap()).processes["shop-api"].pid, pid);
        // What the process says later, and its end, are found under the new name.
        let logs = || c.with_rt("shop-api", |r| r.logs.tail(10, None));
        until("the second line", 5, || logs().iter().any(|l| l == "second")).await;
        assert!(c.stop("shop-api").await.unwrap()[0].ok);
        assert!(!proc::group_alive(pid));
        assert_eq!(c.state_of("shop-api"), State::Stopped);
        assert!(!c.rt.lock().unwrap().contains_key("api"), "nothing is left under the old name");

        // A name that is taken, and a service that is starting.
        assert!(rename("shop-api", "web").await.unwrap_err().to_string().contains("Another service is called web."));
        let _start = c.fly(&["web".to_string()]);
        assert!(rename("web", "site").await.unwrap_err().to_string().contains("Rename it when that is done"));
        std::fs::remove_dir_all(path.parent().unwrap()).ok();
    }

    /// Rename `old` in the config file at `path`, which takes a while.
    fn renaming(c: &Arc<Core>, path: &std::path::Path, old: &'static str, new: &'static str) -> tokio::task::JoinHandle<Result<Edited>> {
        let (c, path) = (c.clone(), path.to_path_buf());
        let write = move || {
            std::thread::sleep(Duration::from_millis(300));
            crate::service_edit::rename_service(&path, old, new)
        };
        tokio::spawn(async move { c.rename(old, new, write).await })
    }

    #[tokio::test]
    async fn a_stop_of_several_finds_each_by_its_name_and_leaves_one_started_since() {
        let (c, path) = core_of_file(
            "stop-order",
            "[services.app]\ncmd = \"trap 'sleep 1; exit 0' TERM; echo up; while true; do sleep 0.1; done\"\nready = { log = \"up\" }\n\
             needs = [\"web\"]\n[services.web]\ncmd = \"exec sleep 300\"\n[groups]\ng = [\"app\", \"web\"]\n",
        );
        for all in [true, false] {
            for again in [false, true] {
                assert!(c.start("app").await.unwrap().iter().all(|r| r.ok));
                let pid = c.with_rt("web", |r| r.pid);
                let stop = {
                    let c = c.clone();
                    tokio::spawn(async move { if all { c.stop_all().await } else { c.stop("g").await.unwrap() } })
                };
                until("the first stop", 5, || c.state_of("app") == State::Stopping).await;
                if again {
                    assert_eq!(lines(&c.start("web").await.unwrap()), ["ok web (already running)"]);
                    assert_eq!(lines(&stop.await.unwrap()), ["ok app", "kept web: it was started again"]);
                    assert_eq!((c.state_of("web"), c.with_rt("web", |r| r.pid)), (State::Running, pid));
                } else {
                    let e = renaming(&c, &path, "web", "site").await.unwrap().unwrap_err();
                    assert!(e.to_string().contains("Rename it when that is done"), "{e}");
                    assert_eq!(lines(&stop.await.unwrap()), ["ok app", "ok web"]);
                    assert_eq!(c.state_of("web"), State::Stopped);
                }
                assert_eq!(c.session.is_wanted("web"), again);
            }
        }
        std::fs::remove_dir_all(path.parent().unwrap()).ok();
    }

    #[tokio::test]
    async fn what_comes_during_a_rename_finds_the_new_name() {
        let (c, path) = core_of_file("rename-meanwhile", "[services.a]\ncmd = \"exec sleep 300\"\n[groups]\ng = [\"a\"]\n");
        let shown = || c.snapshot().services.into_iter().map(|s| (s.name, s.state)).collect::<Vec<_>>();
        for (op, old, new, state) in
            [("start", "a", "b", State::Running), ("restart", "b", "c", State::Running), ("stop", "c", "a", State::Stopped)]
        {
            let (before, pid) = (c.snapshot().revision, c.with_rt(old, |r| r.pid));
            let rename = renaming(&c, &path, old, new);
            tokio::time::sleep(Duration::from_millis(100)).await;
            assert_eq!(shown()[0].0, old, "{op}");
            let done = match op {
                "start" => c.start("g").await,
                "restart" => c.restart_as("g", Caller::User).await,
                _ => c.stop("g").await,
            };
            assert!(done.unwrap().iter().all(|r| r.ok && r.name == new), "{op}");
            rename.await.unwrap().unwrap();
            assert_eq!(shown(), [(new.to_string(), state)], "{op}");
            assert_eq!(c.session.is_wanted(new), state == State::Running, "{op}");
            assert!(c.snapshot().revision > before && c.with_rt(new, |r| r.pid) != pid, "{op}");
            assert_eq!(c.rt.lock().unwrap().keys().collect::<Vec<_>>(), [new], "{op}");
        }
        // By the old name there is nothing to start now, and nothing that seems to.
        let rename = renaming(&c, &path, "a", "b");
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert_eq!(c.start("a").await.unwrap_err().to_string(), "unknown service or group 'a'");
        rename.await.unwrap().unwrap();
        assert_eq!(shown(), [("b".to_string(), State::Stopped)]);
        std::fs::remove_dir_all(path.parent().unwrap()).ok();
    }

    #[tokio::test]
    async fn a_name_that_was_removed_is_free_once_its_service_has_ended() {
        let text = "[services.a]\ncmd = \"exec sleep 300\"\n[services.b]\nready = { log = \"up\" }\n\
                    cmd = \"trap 'sleep 0.5; exit 0' TERM; echo up; while true; do sleep 0.1; done\"\n";
        let (c, path) = core_of_file("rename-removed", text);
        assert!(c.start_all_as(Caller::User).await.unwrap().iter().all(|r| r.ok));
        let (pid, old_pid) = (c.with_rt("a", |r| r.pid).unwrap(), c.with_rt("b", |r| r.pid).unwrap());
        let (old, whole) = (c.with_rt("b", |r| r.name.clone()), c.config());
        c.set_favourite("b", true).unwrap();
        // Gone from the config, but not ended: as when it survives its stop, or a start of
        // it is still to back out.
        let mut without = (*whole).clone();
        without.services.remove("b");
        c.set_config(without.clone());
        std::fs::write(&path, &text[..text.find("[services.b]").unwrap()]).unwrap();
        let refused = |r: Result<Edited>| assert!(r.unwrap_err().to_string().contains("b that was removed has not stopped yet"));
        refused(renaming(&c, &path, "a", "b").await.unwrap());
        // Gone from the file, which has not been read again: it ends first.
        c.set_config((*whole).clone());
        renaming(&c, &path, "a", "b").await.unwrap().unwrap();
        assert!(!proc::group_alive(old_pid) && proc::group_alive(pid));
        assert_eq!(c.config().services.keys().collect::<Vec<_>>(), ["b"]);
        assert_eq!(saved(c.session.file_path().unwrap()).processes.into_iter().map(|(n, p)| (n, p.pid)).collect::<Vec<_>>(), [("b".to_string(), pid)]);
        // What comes late from the old one is not about the new one, nor is its star.
        assert!(c.with_named(&old, |r| r.state).is_none() && c.listing.starred().is_empty());
        assert_eq!(c.with_rt("b", |r| (r.state, r.pid)), (State::Running, Some(pid)));
        let _start = c.fly(&["a".to_string()]);
        let r = renaming(&c, &path, "b", "a").await.unwrap();
        assert!(r.unwrap_err().to_string().contains("a that was removed has not stopped yet"));
        std::fs::remove_dir_all(path.parent().unwrap()).ok();
    }

    #[tokio::test]
    async fn the_config_that_is_read_last_stays() {
        let text = "[services.db]\ncmd = \"trap '' TERM; echo up; while true; do sleep 0.1; done\"\nready = { log = \"up\" }\nstop_timeout = 1\n\
                    [services.web]\ncmd = \"exec sleep 300\"\n";
        let (c, path) = core_of_file("reload-order", text);
        let names = || c.config().services.keys().cloned().collect::<Vec<_>>();
        for rename in [false, true] {
            assert!(c.start_all_as(Caller::User).await.unwrap().iter().all(|r| r.ok));
            // A reload that takes a while, as it stops what is gone from the file.
            std::fs::write(&path, &text[text.find("[services.web]").unwrap()..]).unwrap();
            let slow = {
                let c = c.clone();
                tokio::spawn(async move { c.reload().await })
            };
            until("the stop", 5, || c.state_of("db") == State::Stopping).await;
            if rename {
                let pid = c.with_rt("web", |r| r.pid);
                renaming(&c, &path, "web", "site").await.unwrap().unwrap();
                assert_eq!((names(), c.with_rt("site", |r| r.pid)), (vec!["site".to_string()], pid));
            } else {
                std::fs::write(&path, text).unwrap();
                c.reload().await.unwrap();
                assert_eq!(names(), ["db", "web"]);
            }
            assert_eq!(slow.await.unwrap().unwrap().stopped, ["db"]);
            assert_eq!(names().len(), if rename { 1 } else { 2 });
        }
        std::fs::remove_dir_all(path.parent().unwrap()).ok();
    }

    #[tokio::test]
    async fn a_failure_says_what_the_program_said() {
        let c = core(
            "[services.a]\ncmd = \"echo 'Error: no key' >&2; exit 1\"\n[services.b]\ncmd = \"echo 'Error: no key'; exec sleep 300\"\nready = { log = \"up\", timeout = 1 }\n",
        );
        let said = |n: &str| c.snapshot().services.into_iter().find(|s| s.name == n).map(|s| (s.error, s.cause)).unwrap();
        c.start("a").await.unwrap();
        assert_eq!(said("a"), (Some("exited with code 1 during startup".into()), Some("no key".into())));
        // It did not end by itself: what it logged is not why.
        c.start("b").await.unwrap();
        let (error, cause) = said("b");
        assert!(error.unwrap().starts_with("not ready after 1s"));
        assert_eq!(cause, None);
        // Nor when a later start does not get as far as running it.
        c.with_rt("a", |r| (r.logs_from, r.died) = (r.logs.next_seq(), false));
        assert_eq!(said("a").1, None);
    }

    #[tokio::test]
    async fn what_waits_for_its_turn_is_shown_as_starting_and_can_be_stopped() {
        let c = core(
            "[services.db]\ncmd = \"sleep 0.6; echo up; exec sleep 300\"\nready = { log = \"up\" }\n\
             [services.api]\ncmd = \"exec sleep 300\"\nneeds = [\"db\"]\n[services.web]\ncmd = \"exec sleep 300\"\nneeds = [\"db\"]\n",
        );
        // In the order of their names: api, db, web.
        let states = || c.snapshot().services.iter().map(|s| s.state).collect::<Vec<_>>();
        let batch = {
            let c = c.0.clone();
            tokio::spawn(async move { c.start_many_as(&["api".into(), "web".into()], Caller::User).await })
        };
        until("all three starting", 5, || states() == [State::Starting; 3]).await;
        assert_eq!(c.state_of("web"), State::Stopped, "its turn has not come");
        c.stop("web").await.unwrap();
        assert_eq!(states(), [State::Starting, State::Starting, State::Stopped]);
        batch.await.unwrap().unwrap();
        assert_eq!(states(), [State::Running, State::Running, State::Stopped]);
        // What is not started, because of a failure say, does not wait for ever.
        c.stop_all().await;
        let names = ["web".to_string()];
        c.want(&names);
        let queue = c.queue(&names);
        assert_eq!(states(), [State::Stopped, State::Stopped, State::Starting]);
        drop(queue);
        assert_eq!(states(), [State::Stopped; 3]);
    }

    #[tokio::test]
    async fn an_old_failure_is_not_shown_once_what_it_needs_is_what_failed() {
        let flag = session_path("old-failure");
        std::fs::create_dir_all(flag.parent().unwrap()).unwrap();
        let c = core(&format!(
            "[services.db]\ncmd = \"[ -e '{}' ] && exit 1; exec sleep 300\"\n[services.web]\ncmd = \"exit 1\"\nneeds = [\"db\"]\n",
            flag.display()
        ));
        assert!(!c.start("web").await.unwrap().last().unwrap().ok);
        assert_eq!((c.state_of("db"), c.state_of("web")), (State::Running, State::Failed));
        c.stop("db").await.unwrap();
        std::fs::write(&flag, "").unwrap();
        for alone in [true, false] {
            // Stopping what it needs stopped it too, so it fails by itself once more.
            c.with_rt("web", |r| (r.state, r.error) = (State::Failed, Some("exited with code 1".into())));
            let r = if alone { c.start("web").await } else { c.start_many_as(&["web".into()], Caller::User).await };
            assert!(!r.unwrap().last().unwrap().ok);
            let web = &c.snapshot().services[1];
            assert_eq!((c.state_of("db"), web.state, web.error.as_deref()), (State::Failed, State::Stopped, None));
        }
        std::fs::remove_dir_all(flag.parent().unwrap()).ok();
    }

    #[tokio::test]
    async fn a_changed_service_says_so_until_its_next_start() {
        let (p1, p2) = (free_port(), free_port());
        let toml = |port: u16, idle: &str| {
            format!("[services.web]\ncmd = \"exec python3 '{WEB}' {port}\"\nport = {port}\n[services.idle]\ncmd = \"{idle}\"\n")
        };
        let (c, path) = core_of_file("changed", &toml(p1, "true"));
        let changed = || c.snapshot().services.iter().filter(|s| s.changed).map(|s| s.name.clone()).collect::<Vec<_>>();
        c.start("web").await.unwrap();
        assert!(changed().is_empty());
        let before = c.snapshot().revision;
        std::fs::write(&path, toml(p2, "false")).unwrap();
        c.reload_edited().await.unwrap();
        assert!(c.snapshot().revision > before);
        assert_eq!(changed(), ["idle", "web"]);
        // It still runs on the port it was started with.
        assert_eq!(c.snapshot().services[1].port, Some(p1));
        assert_eq!(c.before_changes("web").unwrap().port, Some(p1));
        assert_eq!(c.before_changes("idle").unwrap().cmd.as_deref(), Some("true"));
        // Another change: Undo still goes back to what was there first.
        std::fs::write(&path, toml(p2, "echo")).unwrap();
        c.reload_edited().await.unwrap();
        assert_eq!(c.before_changes("idle").unwrap().cmd.as_deref(), Some("true"));
        // Read again by the user: what does not run has nothing to go back to.
        c.reload().await.unwrap();
        assert_eq!(changed(), ["web"]);
        assert!(c.before_changes("idle").is_none());
        let r = c.restart_as("web", Caller::User).await.unwrap();
        assert!(r[0].ok, "{r:?}");
        assert!(changed().is_empty());
        assert_eq!(c.snapshot().services[1].port, Some(p2));
        c.stop("web").await.unwrap();
        std::fs::remove_dir_all(path.parent().unwrap()).ok();
    }

    #[tokio::test]
    async fn a_port_that_is_taken_says_by_whom() {
        let (l, shared) = (std::net::TcpListener::bind("127.0.0.1:0").unwrap(), free_port());
        let taken = l.local_addr().unwrap().port();
        let c = core(&format!(
            "[services.a]\ncmd = \"exec python3 '{WEB}' {shared}\"\nport = {shared}\n\
             [services.b]\ncmd = \"true\"\nport = {shared}\n[services.c]\ncmd = \"true\"\nport = {taken}\n[services.d]\ncmd = \"true\"\nport = {}\n",
            free_port()
        ));
        c.start("a").await.unwrap();
        c.poll().await;
        let held = |caller| c.snapshot_as(caller).services.into_iter().map(|s| s.held_by).collect::<Vec<_>>();
        let of = held(Caller::User);
        assert_eq!(of[1], Some(Holder { name: "a".into(), service: true }));
        assert!(of[2].as_ref().is_some_and(|h| !h.service), "{of:?}");
        assert_eq!((&of[0], &of[3]), (&None, &None));
        let r = c.start("b").await.unwrap();
        assert_eq!(r[0].line, format!("failed b: port {shared} is in use by a"));
        assert_eq!(c.port_holder(shared, Caller::User).await.unwrap().to_string(), "a");
        c.stop("a").await.unwrap();
        assert_eq!(c.port_holder(shared, Caller::User).await, None);
        assert_eq!(Holder { name: "node".into(), service: false }.to_string(), "another program (node)");
        assert_eq!(Holder::default().to_string(), "another program");
    }

    #[tokio::test]
    async fn ports_are_told_while_docker_has_yet_to_answer() {
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let c = core(&format!(
            "[services.db]\ntype = \"docker\"\ncontainer = \"portkeep-test-none\"\n[services.web]\ncmd = \"true\"\nport = {}\n",
            l.local_addr().unwrap().port()
        ));
        let _asking = c.asking_docker.clone().try_lock_owned().unwrap();
        tokio::time::timeout(Duration::from_secs(10), c.poll()).await.expect("does not wait for Docker");
        let s = c.snapshot().services;
        assert!(s.iter().any(|s| s.name == "web" && s.port_open && s.held_by.is_some()), "{s:?}");
    }

    #[tokio::test]
    async fn a_port_is_quiet_once_it_has_been_closed_for_a_while() {
        let c = core(&format!("[services.a]\ncmd = \"exec sleep 300\"\nport = {}\nready = {{ log = \"\" }}\n", free_port()));
        c.with_rt("a", |r| r.state = State::Running);
        c.poll().await;
        assert!(!c.snapshot().services[0].quiet, "not on the first look");
        c.with_rt("a", |r| r.closed_since = Some(Instant::now() - QUIET_AFTER));
        c.poll().await;
        assert!(c.snapshot().services[0].quiet);
    }

    #[tokio::test]
    async fn what_was_stopped_for_the_budget_is_told_until_it_is_seen_or_started() {
        let c = core(&sleepers(&["a", "b", "c"], "[settings]\nmemory_budget_mb = 100\n"));
        for (n, mb, ago) in [("a", 60, 300), ("b", 30, 100)] {
            c.start(n).await.unwrap();
            fake_use(&c, n, mb, ago);
        }
        c.with_rt("c", |r| r.last_mem = Some(40 * MIB));
        c.start("c").await.unwrap();
        let snap = c.snapshot();
        assert_eq!((snap.memory.freed, snap.memory.freed_bytes), (vec!["a".to_string()], 60 * MIB));
        assert!(snap.services[0].freed && !snap.services[1].freed);
        assert!(c.snapshot_as(Caller::Agent).memory.freed.is_empty());
        c.freed_seen(&["b".to_string()]);
        assert_eq!(c.snapshot().memory.freed, ["a"], "another one was seen");
        c.freed_seen(&["a".to_string()]);
        let snap = c.snapshot();
        assert!(snap.memory.freed.is_empty() && snap.services[0].freed, "the service still says why it is stopped");
        c.start("a").await.unwrap();
        assert!(!c.snapshot().services[0].freed);
        c.stop_all().await;
        c.with_rt("a", |r| r.freed = Some(Freed { bytes: MIB, seen: false }));
        let names = ["a".to_string()];
        let _queue = c.queue(&names);
        assert!(!c.snapshot().services[0].freed, "started again, though its turn has not come");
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
            cmd = "exec python3 '{WEB}' {p1}"
            port = {p1}
            stop_timeout = 1
            [services.api]
            cmd = "exec python3 '{WEB}' {p2}"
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
            "[services.web]\ncmd = \"exec python3 '{WEB}' {port}\"\nport = {port}\nstop_timeout = 1\n[settings]\nrestore_on_launch = \"always\"\n"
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
        let c = core(&format!("[services.web]\ncmd = \"exec python3 '{WEB}' {port}\"\nport = {port}\nstop_timeout = 1\n"));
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
    async fn a_container_in_use_is_marked_before_docker_says_that_it_runs() {
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = l.local_addr().unwrap().port();
        let c = core(&format!(
            "[services.db]\ntype = \"docker\"\ncontainer = \"portkeep-test-none\"\nport = {port}\n[services.web]\ncmd = \"true\"\nport = {port}\n"
        ));
        let _conn = std::net::TcpStream::connect(("127.0.0.1", port)).unwrap();
        c.with_rt("db", |r| r.state = State::Stopped);
        c.with_rt("web", |r| r.state = State::Stopped);
        tokio::time::sleep(Duration::from_millis(100)).await;
        c.mark_traffic().await;
        assert!(c.with_rt("db", |r| r.last_used).is_some());
        assert!(c.with_rt("web", |r| r.last_used).is_none(), "a process that does not run is not in use");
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
