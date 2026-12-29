//! Discover, running: dev servers and containers that run now outside PortKeep, so the
//! user can adopt them as services. Asks `docker ps`, `lsof` and `ps`, which only
//! report, and reads project files; it stops, starts and saves nothing.

use super::{Ask, Cand, Proposal, canon, clean, detect, detect_as, fnv1a, folder_name, key, label, quote, tilde};
use crate::config::{Config, Kind, file_key};
use crate::config_edit::Edited;
use anyhow::{Result, bail};
use serde::Serialize;
use std::cmp::Reverse;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::time::Duration;

/// A running container, from `docker ps`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Container {
    pub name: String,
    pub image: String,
    /// Published host ports.
    pub ports: Vec<u16>,
    pub project: Option<String>,
    pub service: Option<String>,
    pub files: Vec<PathBuf>,
    pub dir: Option<PathBuf>,
    pub id: String,
    /// Why PortKeep cannot run it by its compose file, if so: by that it would be shown as
    /// stopped, and a start would make a second one.
    pub apart: Option<String>,
}

/// A process listening on TCP ports, from `lsof` and `ps`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Listener {
    pub pid: u32,
    pub pgid: u32,
    /// The program's short name, as lsof prints it.
    pub comm: String,
    pub ports: BTreeSet<u16>,
    /// The full command line, as ps prints it: its words joined by spaces.
    pub command: String,
    /// The words themselves, where the system gives them.
    pub argv: Option<Vec<String>>,
    pub cwd: Option<PathBuf>,
}

/// What is running, as asked of the system.
#[derive(Debug, Default)]
pub struct Seen {
    pub containers: Vec<Container>,
    pub listeners: Vec<Listener>,
    pub notes: Vec<String>,
}

/// The TOML of one service to adopt.
#[derive(Debug, Clone, Default)]
struct Spec {
    kind: Kind,
    dir: Option<PathBuf>,
    cmd: Option<String>,
    env: BTreeMap<String, String>,
    file: Option<PathBuf>,
    service: Option<String>,
    container: Option<String>,
    port: Option<u16>,
    http: bool,
    timeout: Option<u64>,
}

/// Something running that could become a service.
#[derive(Debug, Clone, Serialize)]
pub struct Item {
    pub name: String,
    #[serde(rename = "type")]
    pub kind: Kind,
    /// What it is: `compose project shop, service db (postgres:16)`.
    pub what: String,
    /// What runs there, by name: `Vite`, `node`, `postgres:16`.
    pub app: String,
    pub port: Option<u16>,
    /// Its folder, where known.
    pub dir: Option<String>,
    /// The command it runs; none for a container.
    pub cmd: Option<String>,
    /// Already configured as this service, so not offered.
    pub existing: Option<String>,
    pub checks: Vec<String>,
    /// The TOML adopting it adds to the main config.
    pub toml: String,
    /// Changes when the TOML does, but for its name: a save checks it still matches what
    /// was shown, under the name it was shown with.
    pub fingerprint: String,
    #[serde(skip)]
    thing: Thing,
}

/// Something running, before it has a name.
#[derive(Debug, Clone, Default)]
struct Thing {
    spec: Spec,
    /// The name it gets if that is free.
    want: String,
    /// The name it gets otherwise, before a number.
    or: String,
    what: String,
    app: String,
    /// The comment above it in the TOML, without what changes from run to run (a pid).
    label: String,
    dir: Option<PathBuf>,
    existing: Option<String>,
    checks: Vec<String>,
}

#[derive(Debug, Default, Serialize)]
pub struct Running {
    pub items: Vec<Item>,
    pub notes: Vec<String>,
}

// ---- asking the system ----------------------------------------------------------------

/// Run a reporting command, with a time limit: what it printed. `None` if it cannot run
/// or is too slow. Its exit status is not checked: lsof exits 1 when it finds nothing.
async fn report(program: &str, args: &[&str]) -> Option<String> {
    let mut c = tokio::process::Command::new(program);
    c.args(args).stdin(std::process::Stdio::null()).stderr(std::process::Stdio::null()).kill_on_drop(true);
    let out = tokio::time::timeout(Duration::from_secs(5), c.output()).await.ok()?.ok()?;
    Some(String::from_utf8_lossy(&out.stdout).into_owned())
}

/// Ask Docker, lsof and ps what runs now.
pub async fn look() -> Seen {
    let (docker, listeners) = tokio::join!(crate::docker::running_containers(), listeners());
    let mut seen = Seen::default();
    match docker {
        Ok(text) => {
            seen.containers = parse_docker_ps(&text);
            check_compose_files(&mut seen.containers).await;
        }
        Err(e) => seen.notes.push(format!("containers: {e}")),
    }
    match listeners {
        Some(l) => seen.listeners = l,
        None => seen.notes.push("listening dev servers: needs lsof, which is not available here".into()),
    }
    seen
}

/// Ask Compose which containers each file leads to.
async fn check_compose_files(containers: &mut [Container]) {
    let files: HashSet<PathBuf> = containers.iter().filter_map(|c| c.files.first().cloned()).collect();
    let mut asked = tokio::task::JoinSet::new();
    for file in files {
        asked.spawn(async move { (crate::docker::compose_leads_to(&file).await, file) });
    }
    while let Some(Ok((ids, file))) = asked.join_next().await {
        for c in containers.iter_mut().filter(|c| c.files.first() == Some(&file)) {
            c.apart = why_apart(c, &ids);
        }
    }
}

/// See [`Container::apart`]. `ids`: the containers its file leads to, or why Compose cannot say.
fn why_apart(c: &Container, ids: &Result<Vec<String>, String>) -> Option<String> {
    match ids {
        Ok(ids) if ids.iter().any(|id| c.id.starts_with(id)) => None,
        Ok(_) => Some(format!(
            "it is in the Compose project {}, a name that its Compose file does not give: from that file, PortKeep would start a second copy",
            c.project.as_deref().unwrap_or_default()
        )),
        // Not why: Compose may word that otherwise the next time, and what is offered would
        // look changed.
        Err(_) => Some("Compose cannot load its Compose file as it is, so PortKeep cannot run it by that".into()),
    }
}

async fn listeners() -> Option<Vec<Listener>> {
    let text = report("lsof", &["-nP", "-iTCP", "-sTCP:LISTEN", "-Fpcn"]).await?;
    let mut found = parse_lsof_listen(&text);
    found.retain(|l| l.ports.iter().any(|p| *p >= 1024));
    if found.is_empty() {
        return Some(found);
    }
    let pids = found.iter().map(|l| l.pid.to_string()).collect::<Vec<_>>().join(",");
    let ps_args = ["-o", "pid=,pgid=,command=", "-p", &pids];
    let cwd_args = ["-a", "-p", &pids, "-d", "cwd", "-Fn"];
    let (ps, cwd) = tokio::join!(report("ps", &ps_args), report("lsof", &cwd_args));
    let ps = parse_ps(&ps.unwrap_or_default());
    let cwd = parse_lsof_cwd(&cwd.unwrap_or_default());
    for l in &mut found {
        if let Some((pgid, command)) = ps.get(&l.pid) {
            l.pgid = *pgid;
            l.command = command.clone();
        }
        l.cwd = cwd.get(&l.pid).cloned();
        l.argv = argv(l.pid);
    }
    Some(found)
}

/// The program that listens on `port`, by the name its users know. `None` when that
/// cannot be told: it is another user's, say.
pub async fn listener_on(port: u16) -> Option<String> {
    let text = report("lsof", &["-nP", &format!("-iTCP:{port}"), "-sTCP:LISTEN", "-Fpcn"]).await?;
    let l = parse_lsof_listen(&text).into_iter().next()?;
    let comm = l.comm.replace("\\x20", " ");
    Some(if comm.starts_with("com.docker") { "Docker".into() } else { comm })
}

/// The arguments of process `pid`, as it was started.
#[cfg(target_os = "linux")]
fn argv(pid: u32) -> Option<Vec<String>> {
    let raw = std::fs::read(format!("/proc/{pid}/cmdline")).ok()?;
    let mut words: Vec<String> = raw.split(|b| *b == 0).map(|w| String::from_utf8(w.to_vec()).ok()).collect::<Option<_>>()?;
    if words.last().is_some_and(|w| w.is_empty()) {
        words.pop();
    }
    (!words.is_empty()).then_some(words)
}

/// The arguments of process `pid`, as it was started (`KERN_PROCARGS2`).
#[cfg(target_os = "macos")]
fn argv(pid: u32) -> Option<Vec<String>> {
    let mut mib = [libc::CTL_KERN, libc::KERN_PROCARGS2, libc::c_int::try_from(pid).ok()?];
    let mut size: libc::size_t = 0;
    // SAFETY: a size query (no buffer), then a read into a buffer of that size; the
    // kernel writes at most `size` bytes and says how many it wrote.
    let buf = unsafe {
        if libc::sysctl(mib.as_mut_ptr(), 3, std::ptr::null_mut(), &mut size, std::ptr::null_mut(), 0) != 0 {
            return None;
        }
        let mut buf = vec![0u8; size];
        if libc::sysctl(mib.as_mut_ptr(), 3, buf.as_mut_ptr().cast(), &mut size, std::ptr::null_mut(), 0) != 0 {
            return None;
        }
        buf.truncate(size);
        buf
    };
    procargs2(&buf)
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn argv(_pid: u32) -> Option<Vec<String>> {
    None
}

/// The arguments in a `KERN_PROCARGS2` buffer: argc (a C int), the executable's path,
/// NUL padding, then argc NUL-terminated words (the environment follows).
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
fn procargs2(buf: &[u8]) -> Option<Vec<String>> {
    let argc = usize::try_from(i32::from_ne_bytes(buf.get(..4)?.try_into().ok()?)).ok().filter(|n| *n > 0)?;
    let rest = &buf[4..];
    let rest = &rest[rest.iter().position(|b| *b == 0)?..];
    let rest = &rest[rest.iter().position(|b| *b != 0)?..];
    let words: Vec<String> =
        rest.split(|b| *b == 0).take(argc).map(|w| String::from_utf8(w.to_vec()).ok()).collect::<Option<_>>()?;
    (words.len() == argc).then_some(words)
}

/// `words` as a command line for `sh -c` that gives the same words back: each one
/// quoted unless it is plain.
fn shell_join(words: &[String]) -> String {
    words
        .iter()
        .enumerate()
        .map(|(i, w)| {
            // `=` in the first word would make it a variable assignment.
            let plain = !w.is_empty() && w.chars().all(|c| c.is_ascii_alphanumeric() || "/._-+,:@%".contains(c) || (c == '=' && i > 0));
            if plain { w.clone() } else { format!("'{}'", w.replace('\'', "'\\''")) }
        })
        .collect::<Vec<_>>()
        .join(" ")
}

/// Whether `words` look like a title the process wrote over its arguments, as Node's
/// `process.title` and Postgres do: blank words at the end, or a first word that names
/// no program, such as `next-server (v15.1.0)`.
fn rewritten(words: &[String], cwd: Option<&Path>) -> bool {
    let Some(program) = words.first() else { return true };
    let odd = program.is_empty() || program.chars().any(|c| c.is_whitespace() || "()[]{}<>;|&$`'\"\\*?!#".contains(c));
    let a_file = || program.contains('/') && cwd.map_or_else(|| PathBuf::from(program), |d| d.join(program)).is_file();
    (words.len() > 1 && words.last().is_some_and(|w| w.is_empty())) || (odd && !a_file())
}

/// The command that starts `l` again: its own words, quoted where needed. Without
/// them, the line ps prints, but only when a shell cannot read it differently.
fn command_of(l: &Listener) -> Option<String> {
    match &l.argv {
        // `ps` reads the same words, so it cannot do better.
        Some(words) if rewritten(words, l.cwd.as_deref()) => None,
        Some(words) => Some(shell_join(words)),
        None => {
            let plain = l.command.chars().all(|c| c.is_ascii_alphanumeric() || " /._-+,:@%=".contains(c));
            (plain && !l.command.trim().is_empty()).then(|| l.command.trim().to_string())
        }
    }
}

/// The port of `addr:port`, `*:port` or `[::1]:port`.
fn port_of(addr: &str) -> Option<u16> {
    addr.rsplit_once(':')?.1.parse().ok()
}

/// Host ports a container publishes, from `0.0.0.0:5433->5432/tcp, [::]:5433->5432/tcp`.
fn published(ports: &str) -> Vec<u16> {
    let mut out: Vec<u16> = ports
        .split(", ")
        .filter(|p| p.ends_with("/tcp"))
        .filter_map(|p| p.split_once("->"))
        .filter_map(|(host, _)| port_of(host.split('-').next().unwrap_or(host)))
        .collect();
    out.sort();
    out.dedup();
    out
}

pub(crate) fn parse_docker_ps(text: &str) -> Vec<Container> {
    text.lines()
        .filter_map(|l| {
            let f: Vec<&str> = l.split('\t').collect();
            let get = |i: usize| f.get(i).map(|s| s.trim()).filter(|s| !s.is_empty());
            Some(Container {
                // Links to it are listed too, as `other/alias`.
                name: get(0)?.split(',').find(|n| !n.contains('/'))?.to_string(),
                image: get(1).unwrap_or("").to_string(),
                ports: published(get(2).unwrap_or("")),
                project: get(3).map(String::from),
                service: get(4).map(String::from),
                files: get(5).map(|s| s.split(',').map(|f| PathBuf::from(f.trim())).collect()).unwrap_or_default(),
                dir: get(6).map(PathBuf::from),
                id: get(7).unwrap_or("").to_string(),
                apart: None,
            })
        })
        .collect()
}

/// `lsof -Fpcn`: a `p` line per process, then its `c` name and `n` addresses.
pub(crate) fn parse_lsof_listen(text: &str) -> Vec<Listener> {
    let mut out: Vec<Listener> = Vec::new();
    for line in text.lines() {
        let (tag, rest) = line.split_at(line.len().min(1));
        match tag {
            "p" => out.push(Listener { pid: rest.parse().unwrap_or(0), ..Default::default() }),
            "c" => {
                if let Some(l) = out.last_mut() {
                    l.comm = rest.to_string();
                }
            }
            "n" => {
                if let (Some(l), Some(p)) = (out.last_mut(), port_of(rest)) {
                    l.ports.insert(p);
                }
            }
            _ => {}
        }
    }
    out.retain(|l| l.pid != 0 && !l.ports.is_empty());
    out
}

/// `lsof -d cwd -Fn`: each process's working folder.
pub(crate) fn parse_lsof_cwd(text: &str) -> HashMap<u32, PathBuf> {
    let mut out = HashMap::new();
    let mut pid = 0;
    for line in text.lines() {
        if let Some(p) = line.strip_prefix('p') {
            pid = p.parse().unwrap_or(0);
        } else if let Some(n) = line.strip_prefix('n')
            && pid != 0
        {
            out.insert(pid, PathBuf::from(n));
        }
    }
    out
}

/// `ps -o pid=,pgid=,command=`.
pub(crate) fn parse_ps(text: &str) -> HashMap<u32, (u32, String)> {
    text.lines()
        .filter_map(|l| {
            let mut it = l.trim_start().splitn(2, char::is_whitespace);
            let pid = it.next()?.parse().ok()?;
            let rest = it.next()?.trim_start();
            let mut it = rest.splitn(2, char::is_whitespace);
            let pgid = it.next()?.parse().ok()?;
            Some((pid, (pgid, it.next().unwrap_or("").trim().to_string())))
        })
        .collect()
}

// ---- proposing ------------------------------------------------------------------------

/// Programs a dev server runs on; others count only when they run in a project folder.
const RUNTIMES: &[&str] = &[
    "node", "nodejs", "bun", "deno", "python", "python3", "Python", "ruby", "php", "java", "go", "dotnet", "beam.smp",
    "uvicorn", "gunicorn", "hypercorn", "daphne", "puma", "rails", "hugo", "caddy",
];

/// Port forwarders of container runtimes: their ports belong to containers.
fn forwarder(comm: &str) -> bool {
    let c = comm.to_ascii_lowercase();
    c.starts_with("com.docker") || c.contains("vpnkit") || c.starts_with("docker") || c.contains("orbstack") || c == "limactl" || c == "colima" || c == "ssh" || c.starts_with("portkeep")
}

fn runtime(l: &Listener) -> bool {
    let program = l.command.split_whitespace().next().unwrap_or(&l.comm);
    let base = Path::new(program).file_name().and_then(|n| n.to_str()).unwrap_or(program);
    let base = base.strip_suffix(".exe").unwrap_or(base);
    RUNTIMES.iter().any(|r| base == *r || base.starts_with(&format!("{r}3.")) || l.comm == *r)
}

fn project_folder(dir: &Path) -> bool {
    ["package.json", "manage.py", "pyproject.toml", "go.mod", "Cargo.toml", "Gemfile", "Procfile", "composer.json", "mix.exs"]
        .iter()
        .any(|m| dir.join(m).is_file())
}

struct Namer {
    taken: BTreeSet<String>,
}

impl Namer {
    fn name(&mut self, want: &str, or: &str) -> String {
        let or = if or.is_empty() { "service" } else { or };
        let mut name = if want.is_empty() { or.to_string() } else { want.to_string() };
        if self.taken.contains(&name) {
            name = or.to_string();
        }
        let mut n = 2;
        while self.taken.contains(&name) {
            name = format!("{or}-{n}");
            n += 1;
        }
        self.taken.insert(name.clone());
        name
    }
}

fn slug(s: &str) -> String {
    super::slug(s)
}

/// Ports from here up are the ones systems hand out for a moment (IANA dynamic ports):
/// tools listen there, dev servers do not.
const EPHEMERAL: u16 = 49152;

/// Temporary folders: a server there is a throwaway, not a project's.
fn temp_dirs() -> Vec<PathBuf> {
    let mut out = vec![std::env::temp_dir()];
    out.extend(["/tmp", "/private/tmp", "/var/folders", "/private/var/folders"].map(PathBuf::from));
    out.extend(out.clone().iter().filter_map(|p| p.canonicalize().ok()));
    out
}

/// Whether `l` can be the server that a service in `dir` runs on `port`: it runs in that
/// folder or below. (The port alone does not say: many projects use their framework's
/// default one.) If so, how deep `dir` is: of several such services, it is the one whose
/// folder is the deepest, so the closest to the server's own.
fn serves(l: &Listener, dir: &Path, port: Option<u16>) -> Option<usize> {
    if !port.is_some_and(|p| l.ports.contains(&p)) {
        return None;
    }
    let dir = canon(dir);
    canon(l.cwd.as_deref()?).starts_with(&dir).then(|| dir.components().count())
}

/// Mark the service of `listed` that `fits` best, the first of equals, as running now.
/// Whether there is one.
fn mark(listed: &mut [Proposal], fits: impl Fn(&Path, &Cand) -> Option<usize>) -> bool {
    let best = listed
        .iter_mut()
        .flat_map(|Proposal { root_path, services, .. }| services.iter_mut().map(|f| (&*root_path, f)))
        .filter(|(_, f)| f.existing.is_none() && f.twin.is_none())
        .filter_map(|(root, f)| Some((fits(root, &f.cand)?, f)))
        .min_by_key(|(fit, _)| Reverse(*fit));
    if let Some((_, f)) = best {
        f.running = true;
        return true;
    }
    false
}

/// What runs outside PortKeep and could be adopted. `managed`: process ids of the
/// services PortKeep started, which lead their process groups. `listed`: projects shown in
/// the same list; what runs one of their services is marked there, not offered again.
pub fn propose(seen: &Seen, cfg: &Config, managed: &HashSet<u32>, listed: &mut [Proposal]) -> Running {
    propose_in(seen, cfg, managed, listed, &temp_dirs())
}

/// [`propose`], leaving out servers whose folder is in `ignore`.
fn propose_in(seen: &Seen, cfg: &Config, managed: &HashSet<u32>, listed: &mut [Proposal], ignore: &[PathBuf]) -> Running {
    let mut namer = Namer { taken: cfg.services.keys().chain(cfg.groups.keys()).cloned().collect() };
    for p in listed.iter() {
        namer.taken.insert(p.base.clone());
        namer.taken.extend(p.services.iter().map(|f| f.name.clone()));
    }
    let mut items = Vec::new();
    let mut container_ports = BTreeSet::new();

    let mut compose_seen = BTreeSet::new();
    let mut notes: Vec<String> = Vec::new();
    for c in &seen.containers {
        container_ports.extend(c.ports.iter().copied());
        let mut checks = Vec::new();
        let port = c.ports.first().copied();
        let thing = match (&c.project, &c.service, c.files.first()) {
            (Some(project), Some(service), Some(file)) if c.apart.is_none() => {
                // A scaled service has several containers: one entry.
                if !compose_seen.insert((project.clone(), service.clone())) {
                    continue;
                }
                // It goes to `docker compose` as an argument: `-x` would be an option.
                if !super::plain_word(service) {
                    notes.push(format!("{}: left out, its compose service `{service}` is not a plain word", c.name));
                    continue;
                }
                if c.files.len() > 1 {
                    checks.push(format!("the project uses {} compose files; PortKeep runs it with the first", c.files.len()));
                }
                let existing = cfg.services.values().find(|s| {
                    (s.kind == Kind::Compose
                        && s.compose_file.as_deref().map(canon) == Some(canon(file))
                        && s.compose_service.as_deref() == Some(service))
                        || (s.kind == Kind::Docker && s.container.as_deref() == Some(&c.name))
                });
                let here = |root: &Path, f: &Cand| {
                    let same = f.kind == Kind::Compose
                        && f.service.as_ref() == Some(service)
                        && f.file.as_ref().is_some_and(|own| canon(&root.join(own)) == canon(file));
                    same.then_some(0)
                };
                if existing.is_none() && mark(listed, here) {
                    continue;
                }
                let want = if slug(project) == slug(service) { slug(project) } else { format!("{}-{}", slug(project), slug(service)) };
                let folder = c.dir.as_deref().map(folder_name).filter(|n| !n.is_empty()).unwrap_or(project.clone());
                Thing {
                    spec: Spec { kind: Kind::Compose, file: Some(file.clone()), service: Some(service.clone()), port, ..Default::default() },
                    or: want.clone(),
                    want,
                    what: format!("compose project {project}, service {service} ({})", c.image),
                    app: c.image.clone(),
                    label: label(&folder, &c.image, &format!("compose service {service}, found running")),
                    existing: existing.map(|s| s.name.clone()),
                    ..Default::default()
                }
            }
            _ => {
                let existing = cfg.services.values().find(|s| s.kind == Kind::Docker && s.container.as_deref() == Some(&c.name));
                checks.push("PortKeep starts and stops this container; it does not create it".into());
                checks.extend(c.apart.clone());
                Thing {
                    spec: Spec { kind: Kind::Docker, container: Some(c.name.clone()), port, ..Default::default() },
                    want: slug(&c.name),
                    or: slug(&c.name),
                    what: format!("container {} ({})", c.name, c.image),
                    app: c.image.clone(),
                    label: label(&c.name, &c.image, "container found running"),
                    existing: existing.map(|s| s.name.clone()),
                    ..Default::default()
                }
            }
        };
        items.push(item(&mut namer, Thing { dir: c.dir.clone(), checks, ..thing }));
    }

    let own = std::process::id();
    // Several processes can share one socket (gunicorn's workers, `uvicorn --reload`): they
    // are one server, taken as the process that leads their group, else the oldest.
    let mut listeners: Vec<&Listener> = seen.listeners.iter().collect();
    listeners.sort_by_key(|l| (l.ports.iter().find(|p| **p >= 1024).copied(), l.pid != l.pgid, l.pid));
    let mut servers = HashSet::new();
    for l in listeners {
        let ports: Vec<u16> = l.ports.iter().copied().filter(|p| (1024..EPHEMERAL).contains(p)).collect();
        let Some(&port) = ports.first() else { continue };
        if l.pid == own || managed.contains(&l.pid) || managed.contains(&l.pgid) || forwarder(&l.comm) {
            continue;
        }
        if ports.iter().all(|p| container_ports.contains(p)) {
            continue;
        }
        // A dev server runs in its project: one started from `/`, the home folder or a
        // temporary folder is something else.
        let home = crate::config::home_dir();
        let Some(dir) = l.cwd.clone().filter(|d| {
            d.parent().is_some() && Some(d.as_path()) != home.as_deref() && !ignore.iter().any(|t| d.starts_with(t))
        }) else {
            continue;
        };
        let in_project = project_folder(&dir);
        if (!runtime(l) && !in_project) || !servers.insert((dir.clone(), port)) {
            continue;
        }
        let configured = cfg.services.values().filter(|s| s.kind == Kind::Process);
        let ours = configured.filter_map(|s| Some((serves(l, &s.dir, s.port)?, &s.name))).min_by_key(|(deep, _)| Reverse(*deep));
        // One not configured yet is the server's when its folder is closer still.
        let closer = |deep: &usize| ours.is_none_or(|(our, _)| *deep > our);
        let here = |root: &Path, f: &Cand| match f.kind {
            Kind::Process => serves(l, &root.join(&f.dir), f.port).filter(closer),
            _ => None,
        };
        if mark(listed, here) {
            continue;
        }
        let existing = ours.map(|(_, name)| name.clone());
        let mut checks = Vec::new();
        let also = if ports.len() > 1 {
            format!(", also on {}", ports[1..].iter().map(|p| format!(":{p}")).collect::<Vec<_>>().join(", "))
        } else {
            String::new()
        };
        let program = if l.comm.is_empty() { "process" } else { &l.comm };
        let what = format!("{program} (pid {}){also}", l.pid);
        // A server detection knows, in its folder, on this port: its command (`npm run dev`).
        let known = in_project.then(|| detect(&dir, cfg).ok()).flatten().and_then(|p| {
            let f = p.services.into_iter().find(|f| f.kind == Kind::Process && f.port.is_some_and(|fp| ports.contains(&fp)))?;
            Some((f.name, f.cand))
        });
        let (spec, want, app) = match known {
            Some((name, c)) => {
                let dir = Some(if c.dir.is_empty() { dir.clone() } else { dir.join(&c.dir) });
                checks.extend(c.checks.iter().filter(|k| !k.first && matches!(k.field, super::Field::Cmd | super::Field::Env)).map(|k| k.why.clone()));
                let spec = Spec { kind: Kind::Process, dir, cmd: c.cmd, env: c.env, port: Some(port), http: c.http, timeout: c.timeout, ..Default::default() };
                (spec, name, c.app)
            }
            None => {
                checks.push("cmd is the command line as it runs now: a script such as `npm run dev` may suit better".into());
                let cmd = command_of(l);
                if cmd.is_none() {
                    notes.push(format!("{what}: left out, its command line cannot be read exactly: add it by hand"));
                }
                (Spec { kind: Kind::Process, dir: Some(dir.clone()), cmd, port: Some(port), ..Default::default() }, slug(&folder_name(&dir)), program.to_string())
            }
        };
        if spec.cmd.is_none() {
            continue;
        }
        let or = format!("{}-{port}", if want.is_empty() { slug(program) } else { want.clone() });
        let label = label(&folder_name(&dir), &app, "found running");
        items.push(item(&mut namer, Thing { spec, want, or, what, app, label, dir: Some(dir), existing, checks }));
    }
    notes.splice(0..0, seen.notes.iter().cloned());
    Running { items, notes: notes.iter().map(|n| clean(n)).collect() }
}

fn item(namer: &mut Namer, mut t: Thing) -> Item {
    t.checks = t.checks.iter().map(|c| clean(c)).collect();
    let name = match &t.existing {
        Some(e) => e.clone(),
        None => namer.name(&t.want, &t.or),
    };
    Item {
        fingerprint: format!("{:016x}", fnv1a(render("", &t).as_bytes())),
        toml: render(&name, &t),
        name,
        kind: t.spec.kind,
        what: clean(&t.what),
        app: clean(&t.app),
        port: t.spec.port,
        dir: t.dir.as_deref().map(|d| clean(&tilde(d))),
        cmd: t.spec.cmd.clone(),
        existing: t.existing.clone(),
        checks: t.checks.clone(),
        thing: t,
    }
}

impl Item {
    /// The same item under the name it was shown with. What else runs decides the names, so
    /// the list made for a save may give it another one.
    fn named(&self, name: &str) -> Item {
        Item { name: name.to_string(), toml: render(name, &self.thing), ..self.clone() }
    }
}

fn render(name: &str, t: &Thing) -> String {
    let s = &t.spec;
    let mut out = format!("# {}\n", t.label);
    for c in &t.checks {
        out.push_str(&format!("# check: {c}\n"));
    }
    out.push_str(&format!("[services.{}]\n", key(name)));
    match s.kind {
        Kind::Compose => out.push_str("type = \"compose\"\n"),
        Kind::Docker => out.push_str("type = \"docker\"\n"),
        Kind::Process => {}
    }
    if let Some(d) = &s.dir {
        out.push_str(&format!("dir = {}\n", quote(&tilde(d))));
    }
    if let Some(c) = &s.cmd {
        out.push_str(&format!("cmd = {}\n", quote(c)));
    }
    if let Some(f) = &s.file {
        out.push_str(&format!("file = {}\n", quote(&tilde(f))));
    }
    if let Some(v) = &s.service {
        out.push_str(&format!("service = {}\n", quote(v)));
    }
    if let Some(c) = &s.container {
        out.push_str(&format!("container = {}\n", quote(c)));
    }
    if !s.env.is_empty() {
        let pairs: Vec<String> = s.env.iter().map(|(k, v)| format!("{} = {}", key(k), quote(v))).collect();
        out.push_str(&format!("env = {{ {} }}\n", pairs.join(", ")));
    }
    if let Some(p) = s.port {
        out.push_str(&format!("port = {p}\n"));
    }
    let mut ready = Vec::new();
    if let (true, Some(p)) = (s.http, s.port) {
        ready.push(format!("http = \"http://localhost:{p}/\""));
    }
    if let Some(t) = s.timeout {
        ready.push(format!("timeout = {t}"));
    }
    if !ready.is_empty() {
        out.push_str(&format!("ready = {{ {} }}\n", ready.join(", ")));
    }
    out
}

// ---- adopting ---------------------------------------------------------------------------

/// The items the user picked, by the name and the fingerprint they were shown with. An
/// error says what changed since.
pub fn pick(r: &Running, chosen: &[(String, String)]) -> std::result::Result<Vec<Item>, String> {
    if chosen.is_empty() {
        return Err("nothing chosen".into());
    }
    let mut once = HashSet::new();
    chosen
        .iter()
        .filter(|(name, _)| once.insert(name.clone()))
        .map(|(name, fp)| {
            let i = r.items.iter().find(|i| &i.fingerprint == fp).ok_or_else(|| match r.items.iter().any(|i| &i.name == name) {
                true => format!("'{name}' changed since it was shown: look again"),
                false => format!("'{name}' is no longer running: look again"),
            })?;
            if let Some(e) = &i.existing {
                return Err(format!("'{name}' is already configured as {e}"));
            }
            Ok(i.named(name))
        })
        .collect()
}

/// Add `items` to the main config, as part of `change`, which writes them when committed.
pub fn adopt(change: &mut crate::config_edit::Change, items: &[Item]) -> Result<super::save::Saved> {
    if change.check().is_err() {
        bail!("the config has an error; fix it first");
    }
    let main = change.main().to_path_buf();
    let old = change.text(&main)?.unwrap_or_else(|| crate::config_edit::HEADER.into());
    let block = items.iter().map(|i| i.toml.as_str()).collect::<Vec<_>>().join("\n");
    change.set(&main, crate::config_edit::append(Some(&old), &block))?;
    if let Err(e) = change.check() {
        bail!("these do not fit in the config: {e:#}");
    }
    Ok(super::save::Saved {
        file: tilde(&file_key(&main)),
        added: items.iter().map(|i| i.name.clone()).collect(),
        included_in: None,
        group: None,
        notes: Vec::new(),
    })
}

/// Why a Discover save was refused.
#[derive(Debug)]
pub enum Refused {
    /// What was shown has changed since: look again.
    Changed(String),
    /// It does not fit in the config, or the choice contradicts itself.
    Unfit(String),
}

/// What was ticked of one project.
pub struct Ticked {
    pub path: PathBuf,
    pub services: Vec<String>,
    /// The fingerprint its proposal was shown with, and how that was asked for.
    pub fingerprint: String,
    pub with_parent: bool,
    pub avoid: Vec<String>,
    /// Put them in the project's group ([`super::save::group`]).
    pub group: bool,
}

/// Add what was ticked in the list of services found, all of it or nothing, in one
/// change: `projects`, and `running` as (name, fingerprint shown) from what `seen` gives.
/// Each is checked against the config as the list showed it, so that adding one cannot
/// make another look changed.
pub fn save_ticked(
    change: crate::config_edit::Change,
    projects: &[Ticked],
    running: &[(String, String)],
    seen: Option<&Seen>,
    managed: &HashSet<u32>,
) -> std::result::Result<(Vec<super::save::Saved>, Edited), Refused> {
    save_ticked_in(change, projects, running, seen, managed, &temp_dirs())
}

/// [`save_ticked`], with the running list as [`propose_in`] gives it.
fn save_ticked_in(
    mut change: crate::config_edit::Change,
    projects: &[Ticked],
    running: &[(String, String)],
    seen: Option<&Seen>,
    managed: &HashSet<u32>,
    ignore: &[PathBuf],
) -> std::result::Result<(Vec<super::save::Saved>, Edited), Refused> {
    let unfit = |e: anyhow::Error| Refused::Unfit(format!("{e:#}"));
    if projects.is_empty() && running.is_empty() {
        return Err(Refused::Unfit("nothing chosen".into()));
    }
    let cfg = change.check().map_err(|e| Refused::Unfit(format!("the config has an error; fix it first: {e:#}")))?;
    let mut found = Vec::new();
    for t in projects {
        let ask = Ask { in_main: true, with_parent: t.with_parent, avoid: t.avoid.iter().cloned().collect() };
        let p = detect_as(&t.path, &cfg, &ask).map_err(|e| Refused::Changed(format!("{}: {e:#}: look again", tilde(&t.path))))?;
        if p.fingerprint != t.fingerprint {
            return Err(Refused::Changed(format!("{} changed since it was shown: look again", p.root)));
        }
        found.push((p, t));
    }
    // What runs, when running items are ticked, and those items as shown.
    let (adopting, items) = match seen {
        Some(seen) if !running.is_empty() => {
            let shown = propose_in(seen, &cfg, managed, &mut [], ignore);
            (Some(seen), pick(&shown, running).map_err(Refused::Changed)?)
        }
        None if !running.is_empty() => return Err(Refused::Changed("what runs is not known: look again".into())),
        _ => (None, Vec::new()),
    };
    let mut names = HashSet::new();
    let adding = found
        .iter()
        .flat_map(|(p, t)| p.services.iter().filter(|f| t.services.contains(&f.name) && f.existing.is_none()))
        .map(|f| f.name.as_str())
        .chain(items.iter().map(|i| i.name.as_str()));
    for n in adding {
        if !names.insert(n) {
            return Err(Refused::Unfit(format!("'{n}' is chosen twice: tick only one of them")));
        }
    }
    let mut saved = Vec::new();
    for (p, t) in &found {
        let mut s = super::save::stage(&mut change, p, &t.services, false).map_err(unfit)?;
        if t.group {
            s.group = Some(super::save::group(&mut change, p, &s.added).map_err(unfit)?);
        }
        saved.push(s);
    }
    if let Some(seen) = adopting {
        // A project just added may be what one of these runs: shown again with it
        // configured, such a server is marked as configured.
        if !found.is_empty() {
            let after = change.check().map_err(unfit)?;
            let again = propose_in(seen, &after, managed, &mut [], ignore);
            for i in &items {
                let same = again.items.iter().find(|a| a.kind == i.kind && a.what == i.what).and_then(|a| a.existing.as_ref());
                if let Some(e) = same {
                    return Err(Refused::Unfit(format!("'{}' and '{e}' are the same server: tick only one of them", i.name)));
                }
            }
        }
        saved.push(adopt(&mut change, &items).map_err(unfit)?);
    }
    Ok((saved, change.commit().map_err(unfit)?))
}

#[cfg(test)]
mod tests {
    use super::*;

    const DOCKER: &str = "shop-db-1\tpostgres:16\t0.0.0.0:5433->5432/tcp, [::]:5433->5432/tcp\tshop\tdb\t/w/shop/compose.yaml\t/w/shop\n\
shop-db-2\tpostgres:16\t\tshop\tdb\t/w/shop/compose.yaml\t/w/shop\n\
other-db-1\tpostgres:16\t5432/tcp\tother\tdb\t/w/other/a.yml,/w/other/b.yml\t/w/other\n\
redis\tredis:7\t127.0.0.1:6379->6379/tcp\t\t\t\t\n";

    #[test]
    fn parses_what_the_system_reports() {
        let c = parse_docker_ps(DOCKER);
        assert_eq!(c.len(), 4);
        assert_eq!((c[0].ports.as_slice(), c[0].project.as_deref(), c[0].files.len()), (&[5433][..], Some("shop"), 1));
        assert!(c[2].ports.is_empty() && c[2].files.len() == 2);
        assert_eq!((c[3].ports.as_slice(), c[3].project.as_deref()), (&[6379][..], None));
        assert_eq!(published("0.0.0.0:8000-8001->8000-8001/tcp, 0.0.0.0:53->53/udp"), [8000]);

        let l = parse_lsof_listen("p1007\ncrapportd\nf12\nn*:50770\nf13\nn*:50770\np3941\ncpostgres\nf7\nn[::1]:5432\np9\ncnode\nf3\nn127.0.0.1:5173\n");
        assert_eq!(l.len(), 3);
        assert_eq!((l[1].comm.as_str(), l[1].ports.iter().copied().collect::<Vec<_>>()), ("postgres", vec![5432]));
        let cwd = parse_lsof_cwd("p1007\nfcwd\nn/\np9\nfcwd\nn/Users/me/My Code/shop\n");
        assert_eq!(cwd[&9], PathBuf::from("/Users/me/My Code/shop"));
        let ps = parse_ps(" 1007  1007 /usr/libexec/rapportd\n    9     8 node /w/node_modules/.bin/vite --port 5173\n");
        assert_eq!(ps[&9], (8, "node /w/node_modules/.bin/vite --port 5173".to_string()));
    }

    #[test]
    fn an_adopted_command_gives_the_shell_the_same_words() {
        let w = |v: &[&str]| v.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        assert_eq!(
            shell_join(&w(&["node", "/Users/me/My Code/server.js", "--url=http://x/?a=1&b=2", "$(rm -rf ~)", "it's", "--port=3000"])),
            "node '/Users/me/My Code/server.js' '--url=http://x/?a=1&b=2' '$(rm -rf ~)' 'it'\\''s' --port=3000"
        );
        assert_eq!(shell_join(&w(&["A=b", "x", ""])), "'A=b' x ''");
        let mut buf = 2i32.to_ne_bytes().to_vec();
        buf.extend_from_slice(b"/usr/local/bin/node\0\0\0node\0server.js\0PATH=/bin\0");
        assert_eq!(procargs2(&buf), Some(w(&["node", "server.js"])));
        assert_eq!(procargs2(&buf[..10]), None);
        // Without the words, the ps line only when a shell reads it the same way.
        let l = |command: &str, argv: Option<Vec<String>>| Listener { command: command.into(), argv, ..Default::default() };
        assert_eq!(command_of(&l("node server.js --port 3000", None)).as_deref(), Some("node server.js --port 3000"));
        assert_eq!(command_of(&l("node a.js; rm -rf ~", None)), None);
        assert_eq!(command_of(&l("node a.js; rm", Some(w(&["node", "a.js;", "rm"])))).as_deref(), Some("node 'a.js;' rm"));
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        assert!(argv(std::process::id()).is_some_and(|w| !w.is_empty()), "this process's own arguments");
        // A title written over the arguments is no command, and ps shows the same.
        assert!(rewritten(&w(&["next-server (v15.1.0)", "", ""]), None));
        assert!(rewritten(&w(&["my-server", ""]), None));
        assert!(!rewritten(&w(&["node", "server.js"]), None));
        assert_eq!(command_of(&l("next-server (v15.1.0)", Some(w(&["next-server (v15.1.0)", "", ""])))), None);
        let dir = std::env::temp_dir().join(format!("pk-argv-{}", std::process::id()));
        std::fs::create_dir_all(dir.join("My Tools")).unwrap();
        std::fs::write(dir.join("My Tools/serve"), "").unwrap();
        assert!(!rewritten(&w(&["My Tools/serve", "--port", "3000"]), Some(&dir)), "a program whose path has a space");
        assert!(rewritten(&w(&["My Tools/gone"]), Some(&dir)));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_discover_save_adds_everything_ticked_in_one_change_or_nothing() {
        let top = std::env::temp_dir().join(format!("pk-ticked-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&top);
        for (file, text) in [
            ("site/package.json", r#"{"scripts": {"dev": "vite"}}"#),
            ("shop/compose.yaml", "services:\n  db:\n    image: postgres:16\n    ports: [\"5433:5432\"]\n"),
            ("mono/package.json", r#"{"workspaces": ["apps/*"]}"#),
            ("mono/apps/web/package.json", r#"{"scripts": {"dev": "next dev"}}"#),
        ] {
            std::fs::create_dir_all(top.join(file).parent().unwrap()).unwrap();
            std::fs::write(top.join(file), text).unwrap();
        }
        let top = top.canonicalize().unwrap();
        let main = top.join("config.toml");
        std::fs::write(&main, "# mine\n").unwrap();
        let container = |name: &str, image: &str, port: u16, compose: Option<(&str, &str)>| Container {
            name: name.into(),
            image: image.into(),
            ports: vec![port],
            project: compose.map(|c| c.0.into()),
            service: compose.map(|c| c.1.into()),
            files: compose.map(|c| vec![top.join(c.0).join("compose.yaml")]).unwrap_or_default(),
            dir: compose.map(|c| top.join(c.0)),
            id: String::new(),
            apart: None,
        };
        let node = |pid: u32, port: u16, dir: &str| Listener {
            pid,
            pgid: pid,
            comm: "node".into(),
            ports: [port].into(),
            command: "node dev-server".into(),
            argv: None,
            cwd: Some(top.join(dir)),
        };
        let seen = Seen {
            containers: vec![container("shop-db-1", "postgres:16", 5433, Some(("shop", "db"))), container("cache", "redis:7", 6380, None)],
            listeners: vec![node(30, 3000, "mono/apps/web"), node(31, 5173, "site")],
            notes: vec![],
        };
        let managed = HashSet::new();
        let cfg = Config::load(&main).unwrap();
        let shown = propose_in(&seen, &cfg, &managed, &mut [], &[]);
        let names: Vec<&str> = shown.items.iter().map(|i| i.name.as_str()).collect();
        assert_eq!(names, ["shop-db", "cache", "web", "site"]);
        let run = |n: &str| (n.to_string(), shown.items.iter().find(|i| i.name == n).unwrap().fingerprint.clone());
        let main_ask = Ask { in_main: true, ..Default::default() };
        let project = |dir: &str| {
            let p = detect_as(&top.join(dir), &cfg, &main_ask).unwrap();
            let services = p.services.iter().map(|f| f.name.clone()).collect();
            Ticked { path: top.join(dir), services, fingerprint: p.fingerprint, with_parent: false, avoid: vec![], group: false }
        };
        assert_eq!([project("site").services, project("shop").services, project("mono").services], [["site"], ["shop"], ["mono"]]);
        let save = |projects: &[Ticked], running: &[(String, String)]| {
            save_ticked_in(crate::config_edit::Change::begin(&main).unwrap(), projects, running, Some(&seen), &managed, &[])
        };
        let refused = |r: std::result::Result<(Vec<super::super::save::Saved>, Edited), Refused>| match r {
            Err(Refused::Unfit(m) | Refused::Changed(m)) => m,
            Ok((s, _)) => panic!("saved {s:?}"),
        };

        // The same server twice, under two names: as a project's Compose service or on
        // its port, and as the running container or server.
        let m = refused(save(&[project("shop")], &[run("shop-db")]));
        assert_eq!(m, "'shop-db' and 'shop' are the same server: tick only one of them");
        let m = refused(save(&[project("mono")], &[run("web")]));
        assert_eq!(m, "'web' and 'mono' are the same server: tick only one of them");
        // A project and the server it runs, under one name.
        assert_eq!(refused(save(&[project("site")], &[run("site")])), "'site' is chosen twice: tick only one of them");
        // Shown before a change.
        let mut stale = project("site");
        stale.fingerprint = "0".into();
        assert!(matches!(save(&[stale], &[]), Err(Refused::Changed(m)) if m.ends_with("changed since it was shown: look again")));
        assert_eq!(std::fs::read_to_string(&main).unwrap(), "# mine\n", "nothing written");

        // A project and a container: one change, both added to the main config.
        let (saved, _) = save(&[project("site")], &[run("cache")]).unwrap();
        assert_eq!(saved.iter().map(|s| s.added.clone()).collect::<Vec<_>>(), [["site"], ["cache"]]);
        let cfg = Config::load(&main).unwrap();
        assert_eq!(cfg.services.keys().collect::<Vec<_>>(), ["cache", "site"]);
        let text = std::fs::read_to_string(&main).unwrap();
        assert!(text.starts_with("# mine\n\n# site: Vite, from package.json scripts.dev\n[services.site]\n"), "{text}");
        assert!(text.contains("\n\n# cache: redis:7, container found running\n# check: "), "{text}");
        assert!(!text.contains("include") && !top.join("site/portkeep.toml").exists(), "{text}");
        std::fs::remove_dir_all(&top).unwrap();
    }

    #[test]
    fn what_runs_a_listed_service_is_marked_there_and_the_rest_keeps_its_shown_name() {
        let top = std::env::temp_dir().join(format!("pk-marked-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&top);
        for (file, text) in [
            ("a/web/package.json", r#"{"scripts": {"dev": "vite"}}"#),
            ("a/web/compose.yaml", "services:\n  db:\n    image: postgres:16\n    ports: [\"5433:5432\"]\n"),
            ("b/web/server.js", ""),
        ] {
            std::fs::create_dir_all(top.join(file).parent().unwrap()).unwrap();
            std::fs::write(top.join(file), text).unwrap();
        }
        let top = top.canonicalize().unwrap();
        let main = top.join("config.toml");
        let cfg = Config::empty(&main);
        let node = |pid: u32, port: u16, dir: &str| Listener {
            pid,
            pgid: pid,
            comm: "node".into(),
            ports: [port].into(),
            command: "node server.js".into(),
            argv: None,
            cwd: Some(top.join(dir)),
        };
        let db = Container {
            name: "web-db-1".into(),
            image: "postgres:16".into(),
            ports: vec![5433],
            project: Some("web".into()),
            service: Some("db".into()),
            files: vec![top.join("a/web/compose.yaml")],
            dir: Some(top.join("a/web")),
            id: String::new(),
            apart: None,
        };
        // Two servers on Vite's port, one per address: only the one in its folder is the project's.
        let seen = Seen { containers: vec![db], listeners: vec![node(40, 5173, "a/web"), node(41, 5173, "b/web")], notes: vec![] };
        let mut listed = crate::detect::discover::listed(&cfg, Some(&[top.join("a")])).projects;
        let managed = HashSet::new();
        let r = propose_in(&seen, &cfg, &managed, &mut listed, &[]);
        let marked: Vec<(&str, bool)> = listed[0].services.iter().map(|f| (f.name.as_str(), f.running)).collect();
        assert_eq!(marked, [("web-db", true), ("web-vite", true)]);
        // `web` is the listed project's name, which its group gets.
        assert_eq!(r.items.iter().map(|i| i.name.as_str()).collect::<Vec<_>>(), ["web-5173"]);
        assert!(r.items[0].toml.starts_with("# web: node, found running\n# check: "), "{}", r.items[0].toml);

        // Saved without the project, it would be named `web`: it keeps the name shown.
        let chosen = [("web-5173".to_string(), r.items[0].fingerprint.clone())];
        let change = crate::config_edit::Change::begin(&main).unwrap();
        let (saved, _) = save_ticked_in(change, &[], &chosen, Some(&seen), &managed, &[]).unwrap();
        assert_eq!(saved[0].added, ["web-5173"]);
        let text = std::fs::read_to_string(&main).unwrap();
        assert!(text.starts_with(&format!("{}\n# web: node, found running\n", crate::config_edit::HEADER)), "{text}");
        assert_eq!(Config::load(&main).unwrap().services["web-5173"].dir, top.join("b/web"));
        std::fs::remove_dir_all(&top).unwrap();
    }

    #[test]
    fn a_container_that_its_compose_file_does_not_lead_to_is_offered_as_itself() {
        let top = std::env::temp_dir().join(format!("pk-elsewhere-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&top);
        std::fs::create_dir_all(top.join("shop")).unwrap();
        std::fs::write(top.join("shop/compose.yaml"), "services:\n  db:\n    image: postgres:16\n    ports: [\"5433:5432\"]\n").unwrap();
        let top = top.canonicalize().unwrap();
        // Also when its file's service is in the config already: that one is another container.
        let main = top.join("config.toml");
        std::fs::write(&main, "[services.mine]\ntype = \"compose\"\nfile = \"shop/compose.yaml\"\nservice = \"db\"\n").unwrap();
        let db = |id: &str| Container {
            name: "blue-db-1".into(),
            image: "postgres:16".into(),
            ports: vec![5433],
            project: Some("blue".into()),
            service: Some("db".into()),
            files: vec![top.join("shop/compose.yaml")],
            dir: Some(top.join("shop")),
            id: id.into(),
            apart: None,
        };
        // Compose gives the start of the ids.
        let look = |cfg: &Config, leads_to: Result<Vec<String>, String>| {
            let mut c = db("abc123def456789");
            c.apart = why_apart(&c, &leads_to);
            let mut listed = crate::detect::discover::listed(cfg, Some(&[top.join("shop")])).projects;
            let seen = Seen { containers: vec![c], ..Default::default() };
            let r = propose_in(&seen, cfg, &HashSet::new(), &mut listed, &[]);
            (r.items, listed.iter().flat_map(|p| &p.services).any(|f| f.running))
        };
        let (other, unset) = (|| Ok(vec!["999123def456".to_string()]), || Err("required variable PASSWORD is missing a value".to_string()));
        let (empty, mine) = (Config::empty(&main), Config::load(&main).unwrap());
        for (cfg, leads_to, why) in [(&empty, other(), "the Compose project blue"), (&mine, other(), "the Compose project blue"), (&empty, unset(), "Compose cannot load its Compose file")] {
            let (items, marked) = look(cfg, leads_to);
            assert!(!marked, "the service in the file does not run");
            assert_eq!((items.len(), items[0].kind, &items[0].existing), (1, Kind::Docker, &None));
            assert!(items[0].toml.contains("container = \"blue-db-1\"") && !items[0].toml.contains("file ="), "{}", items[0].toml);
            assert!(items[0].checks.iter().any(|c| c.contains(why)), "{:?}", items[0].checks);
        }
        let this = || Ok(vec!["999123def456".to_string(), "abc123def456".to_string()]);
        assert!(look(&empty, this()).1, "one that its file leads to is that service");
        assert_eq!(look(&mine, this()).0[0].existing.as_deref(), Some("mine"));
        let linked = parse_docker_ps("shop-web-1/db,shop-db-1\tpostgres:16\t\tshop\tdb\t/x/compose.yaml\t/x\tabc123\n");
        assert_eq!((linked[0].name.as_str(), linked[0].id.as_str()), ("shop-db-1", "abc123"));
        std::fs::remove_dir_all(&top).unwrap();
    }

    #[test]
    fn a_server_is_the_service_of_the_closest_folder_and_is_listed_once() {
        let top = std::env::temp_dir().join(format!("pk-closest-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&top);
        for (file, text) in [
            ("shop/manage.py", ""),
            ("shop/api/requirements.txt", ""),
            ("shop/api/main.py", "app = FastAPI()\n"),
            ("tool/notes.txt", ""),
        ] {
            std::fs::create_dir_all(top.join(file).parent().unwrap()).unwrap();
            std::fs::write(top.join(file), text).unwrap();
        }
        let top = top.canonicalize().unwrap();
        let main = top.join("config.toml");
        let python = |pid: u32, pgid: u32, port: u16, dir: &str, command: &str| Listener {
            pid,
            pgid,
            comm: "python3".into(),
            ports: [port].into(),
            command: command.into(),
            argv: None,
            cwd: Some(top.join(dir)),
        };
        // Both use port 8000; uvicorn runs, in shop/api. In tool/, a server and its worker,
        // which has the socket too, seen first.
        let seen = Seen {
            containers: vec![],
            listeners: vec![
                python(61, 60, 9100, "tool", "python3 -c spawn_main"),
                python(60, 60, 9100, "tool", "python3 serve.py"),
                python(50, 50, 8000, "shop/api", "python3 -m uvicorn main:app"),
            ],
            notes: vec![],
        };
        let look = |cfg: &Config| {
            let mut listed = crate::detect::discover::listed(cfg, Some(&[top.join("shop")])).projects;
            let r = propose_in(&seen, cfg, &HashSet::new(), &mut listed, &[]);
            let marked: Vec<(String, bool)> = listed[0].services.iter().map(|f| (f.name.clone(), f.running)).collect();
            (marked, r.items)
        };
        let (marked, items) = look(&Config::empty(&main));
        assert_eq!(marked, [("shop-django".into(), false), ("shop-api".into(), true)]);
        assert_eq!(items.iter().map(|i| (i.name.as_str(), i.cmd.as_deref().unwrap())).collect::<Vec<_>>(), [("tool", "python3 serve.py")]);

        // The outer one is configured already: the server still is not its own.
        let shop = quote(&top.join("shop").display().to_string());
        std::fs::write(&main, format!("[services.django]\ndir = {shop}\ncmd = \"python3 manage.py runserver\"\nport = 8000\n")).unwrap();
        let cfg = Config::load(&main).unwrap();
        let (marked, items) = look(&cfg);
        assert_eq!(marked, [("django".into(), false), ("shop-api".into(), true)]);
        assert_eq!(items.len(), 1);
        // With nothing closer listed, it is the outer one's.
        let r = propose_in(&seen, &cfg, &HashSet::new(), &mut [], &[]);
        assert_eq!(r.items.iter().map(|i| i.existing.as_deref()).collect::<Vec<_>>(), [Some("django"), None]);
        std::fs::remove_dir_all(&top).unwrap();
    }

    #[test]
    fn proposes_what_runs_outside_portkeep_and_skips_the_rest() {
        let top = std::env::temp_dir().join(format!("pk-running-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&top);
        let shop = top.join("shop");
        std::fs::create_dir_all(shop.join("web")).unwrap();
        std::fs::write(shop.join("web/package.json"), r#"{"scripts": {"dev": "vite"}}"#).unwrap();
        std::fs::create_dir_all(top.join("tool")).unwrap();
        std::fs::write(top.join("tool/go.mod"), "module tool\n").unwrap();
        let shop = shop.canonicalize().unwrap();
        let main = top.join("config.toml");
        std::fs::write(&main, "[services.redis]\ntype = \"docker\"\ncontainer = \"redis\"\nport = 6379\n").unwrap();
        let cfg = Config::load(&main).unwrap();
        let listener = |pid: u32, comm: &str, port: u16, command: &str, cwd: Option<PathBuf>| Listener {
            pid,
            pgid: pid,
            comm: comm.into(),
            ports: [port].into(),
            command: command.into(),
            argv: None,
            cwd,
        };
        let mut containers = parse_docker_ps(DOCKER);
        // A compose service named like an option is left out.
        containers.push(Container {
            name: "evil-x-1".into(),
            image: "nginx".into(),
            ports: vec![8090],
            project: Some("evil".into()),
            service: Some("--remove-orphans".into()),
            files: vec![top.join("evil/compose.yaml")],
            dir: Some(top.join("evil")),
            id: String::new(),
            apart: None,
        });
        let seen = Seen {
            containers,
            listeners: vec![
                listener(10, "node", 5173, "node /x/vite", Some(shop.join("web"))),
                listener(11, "ControlCenter", 5000, "/System/ControlCenter", Some("/".into())),
                listener(12, "postgres", 5432, "postgres -D /data", Some(top.clone())),
                listener(13, "node", 4000, "node server.js", Some(top.join("nowhere"))),
                listener(14, "node", 3000, "node managed.js", Some(shop.clone())),
                listener(15, "com.docker.backend", 5433, "", None),
                listener(16, "tool", 9000, "./tool serve", Some(top.join("tool"))),
                listener(17, "claude", 50123, "claude", Some(shop.clone())),
                listener(18, "node", 4100, "node x.js", None),
                listener(19, "python3", 8765, "python3 -m http.server", Some(top.join("scratch"))),
            ],
            notes: vec![],
        };
        let r = propose_in(&seen, &cfg, &[14].into(), &mut [], &[top.join("scratch")]);
        let names: Vec<&str> = r.items.iter().map(|i| i.name.as_str()).collect();
        assert_eq!(names, ["shop-db", "other-db", "redis", "nowhere", "web", "tool"]);
        assert!(r.notes.iter().any(|n| n.contains("evil-x-1: left out")), "{:?}", r.notes);
        let get = |n: &str| r.items.iter().find(|i| i.name == n).unwrap();
        assert_eq!(get("redis").existing.as_deref(), Some("redis"));
        assert!(get("shop-db").toml.contains("type = \"compose\"\nfile = \"/w/shop/compose.yaml\"\nservice = \"db\"\nport = 5433\n"), "{}", get("shop-db").toml);
        assert!(get("other-db").checks[0].contains("2 compose files"));
        // A server detection knows gets its command; others the one that runs now.
        let web = get("web");
        assert!(web.toml.contains(&format!("dir = {}\ncmd = \"npm run dev\"\n", quote(&tilde(&shop.join("web"))))), "{}", web.toml);
        assert!(web.toml.contains("port = 5173\nready = { http = \"http://localhost:5173/\" }"), "{}", web.toml);
        assert!(get("nowhere").toml.contains("cmd = \"node server.js\""));
        assert!(get("tool").toml.contains("cmd = \"./tool serve\"\nport = 9000"));
        for i in &r.items {
            let cfg = Config::parse_str(&i.toml, &top);
            assert!(cfg.is_ok(), "{}: {:?}", i.toml, cfg.err());
        }

        // Adopting: only items shown, unchanged, not configured.
        let fp = |n: &str| get(n).fingerprint.clone();
        assert!(pick(&r, &[("gone".into(), "x".into())]).unwrap_err().contains("no longer running"));
        assert!(pick(&r, &[("web".into(), "x".into())]).unwrap_err().contains("changed"));
        assert!(pick(&r, &[("redis".into(), fp("redis"))]).unwrap_err().contains("already configured"));
        let chosen = pick(&r, &[("web".into(), fp("web")), ("shop-db".into(), fp("shop-db"))]).unwrap();
        let mut change = crate::config_edit::Change::begin(&main).unwrap();
        let saved = adopt(&mut change, &chosen).unwrap();
        change.commit().unwrap();
        assert_eq!(saved.added, ["web", "shop-db"]);
        let cfg = Config::load(&main).unwrap();
        assert_eq!(cfg.services["web"].dir, shop.join("web"));
        assert_eq!(cfg.services["shop-db"].compose_service.as_deref(), Some("db"));
        assert!(std::fs::read_to_string(&main).unwrap().starts_with("[services.redis]\ntype = \"docker\""));
        std::fs::remove_dir_all(&top).unwrap();
    }
}
