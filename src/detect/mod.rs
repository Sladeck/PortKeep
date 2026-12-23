//! Auto-detect: propose services for a project folder by reading its files.
//!
//! Detection only reads files, bounded in size and depth, and never runs anything
//! from the project. It looks at the folder, its subfolders one level down, and the
//! packages a JavaScript workspace declares; in a git repository that is no project
//! itself, at the same of each project in it. Saving is a separate step ([`save`]).

mod command;
mod compose;
pub mod discover;
pub mod running;
mod fs;
mod native;
mod node;
mod procfile;
mod python;
pub mod save;
#[cfg(test)]
mod tests;

use crate::config::{Config, Kind, Service, file_key};
use anyhow::{Context, Result, bail};
use command::Role;
pub(crate) use compose::services_in;
use serde::Serialize;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::path::{Path, PathBuf};

/// The file detected services are saved to, in the project folder.
pub const PROJECT_FILE: &str = "portkeep.toml";

/// Ready timeout for servers whose first start compiles or bundles.
const SLOW_READY: u64 = 120;

/// The config field a guess is about; it decides where its `check:` comment goes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Field {
    /// The service as a whole: the comment goes above it.
    Service,
    Cmd,
    Env,
    Port,
    Needs,
}

impl Field {
    fn word(self) -> &'static str {
        match self {
            Field::Service => "service",
            Field::Cmd => "cmd",
            Field::Env => "env",
            Field::Port => "port",
            Field::Needs => "needs",
        }
    }
}

#[derive(Debug, Clone)]
pub(crate) struct Check {
    field: Field,
    why: String,
    /// To do before the first start, rather than a guess to confirm.
    first: bool,
}

/// Which detector found a service.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Origin {
    Compose,
    Node,
    Python,
    Procfile,
    Native,
}

/// A service as a detector found it, before it is named.
#[derive(Debug, Clone)]
pub(crate) struct Cand {
    pub origin: Origin,
    /// The folder it was found in, relative to the project folder, `/`-separated.
    pub dir: String,
    /// The end of its name: `vite`, `worker` (a Procfile type), `postgres` (a compose service).
    pub suffix: String,
    pub kind: Kind,
    /// What runs there, by name: `Vite`, `Django`, `postgres:16`.
    pub app: String,
    pub cmd: Option<String>,
    pub env: BTreeMap<String, String>,
    pub port: Option<u16>,
    /// Compose: the file, relative to the project folder, and the service in it.
    pub file: Option<String>,
    pub service: Option<String>,
    /// Ready once `GET /` answers, rather than once the port accepts connections.
    pub http: bool,
    pub timeout: Option<u64>,
    /// Where it was found: `web/package.json scripts.dev`.
    pub from: String,
    pub checks: Vec<Check>,
    pub role: Role,
    /// Has a database client among its dependencies.
    pub db_client: bool,
    /// Compose: a database, cache or queue image.
    pub backing: bool,
    /// Compose: the folder it builds, relative to the project folder.
    pub build: Option<String>,
    /// Compose: services of the same file it depends on.
    pub depends_on: Vec<String>,
    /// Ports its dev server proxies to, with the file that says so.
    pub proxies: Vec<(u16, String)>,
    pub needs: Vec<String>,
    pub selected: bool,
}

impl Cand {
    pub(crate) fn new(origin: Origin, dir: &Dir, suffix: &str, app: &str, from: String, role: Role) -> Cand {
        Cand {
            origin,
            dir: dir.rel.clone(),
            suffix: suffix.to_string(),
            kind: Kind::Process,
            app: app.to_string(),
            cmd: None,
            env: BTreeMap::new(),
            port: None,
            file: None,
            service: None,
            http: false,
            timeout: None,
            from,
            checks: Vec::new(),
            role,
            db_client: false,
            backing: false,
            build: None,
            depends_on: Vec::new(),
            proxies: Vec::new(),
            needs: Vec::new(),
            selected: true,
        }
    }

    pub(crate) fn check(&mut self, field: Field, why: impl Into<String>) {
        self.checks.push(Check { field, why: why.into(), first: false });
    }

    /// Something the user has to do before it can start.
    pub(crate) fn first(&mut self, field: Field, what: impl Into<String>) {
        self.checks.push(Check { field, why: what.into(), first: true });
    }

    /// An app that comes with an example of its dotenv file rarely starts without one.
    fn check_dotenv(&mut self, root: &Path) {
        let has = |f: &str| fs::exists(&root.join(&self.dir).join(f));
        if self.kind != Kind::Process || [".env", ".env.local", ".env.development", ".env.development.local"].into_iter().any(has) {
            return;
        }
        if let Some(example) = [".env.example", ".env.sample", ".env.template"].into_iter().find(|f| has(f)) {
            self.first(Field::Service, format!("make a .env from {example} before you start it"));
        }
    }

    /// Readiness for a server on a known port: an HTTP request when it speaks HTTP,
    /// and more time when its first start compiles.
    pub(crate) fn ready_for(&mut self, tool: Option<&command::Tool>) {
        if let Some(t) = tool {
            self.http = self.port.is_some() && t.http();
            if t.slow {
                self.timeout = Some(SLOW_READY);
            }
        }
    }
}

/// `PORT` from the first of these dotenv files that sets it.
pub(crate) fn dotenv_port(d: &Dir, files: &[&str]) -> Option<(u16, String)> {
    files.iter().find_map(|f| Some((fs::port_value(fs::dotenv(&d.file(f)).get("PORT")?)?, format!("PORT in {}", d.show(f)))))
}

/// Port for a command line: given on it, else `$PORT` (which PortKeep then sets: from a
/// dotenv file, else `fallback`, else the tool's default), else the tool's default.
pub(crate) fn command_port(
    d: &Dir,
    c: &mut Cand,
    prog: &command::Prog,
    tool: Option<&command::Tool>,
    dotenvs: &[&str],
    fallback: Option<(u16, String)>,
) {
    match command::port_in(prog, tool) {
        command::PortIn::Fixed(p) => c.port = Some(p),
        command::PortIn::FromEnv => {
            let default = || tool.and_then(|t| Some((t.port?, format!("{}'s default port, passed as PORT", t.label))));
            let (p, why) = dotenv_port(d, dotenvs)
                .or(fallback)
                .or_else(default)
                .unwrap_or((8000, "the command reads $PORT; 8000 picked".into()));
            c.port = Some(p);
            c.env.insert("PORT".into(), p.to_string());
            c.check(Field::Port, why);
        }
        command::PortIn::Unknown => {
            if let Some(t) = tool
                && let Some(p) = t.port
            {
                c.port = Some(p);
                c.check(Field::Port, format!("{}'s default port", t.label));
            }
        }
    }
}

/// The command of a line that runs the server (the last one PortKeep knows), with its tool.
pub(crate) fn server_command(words: &[Vec<String>]) -> Option<(command::Prog<'_>, Option<command::Tool>)> {
    let progs: Vec<command::Prog> = words.iter().map(|w| command::program(w)).filter(|p| !p.args.is_empty()).collect();
    let known = progs.iter().rposition(|p| command::classify(p.args).is_some());
    let i = known.unwrap_or(progs.len().checked_sub(1)?);
    let prog = progs.into_iter().nth(i)?;
    let tool = command::classify(prog.args);
    Some((prog, tool))
}

/// One folder being looked at.
pub(crate) struct Dir {
    /// Relative to the project folder, `/`-separated; empty for the project folder.
    pub rel: String,
    pub path: PathBuf,
}

impl Dir {
    pub fn file(&self, name: &str) -> PathBuf {
        self.path.join(name)
    }
    pub fn read(&self, name: &str) -> Option<String> {
        fs::read(&self.file(name))
    }
    pub fn has(&self, name: &str) -> bool {
        fs::exists(&self.file(name))
    }
    /// A file of this folder, named from the project folder: `web/package.json`.
    pub fn show(&self, name: &str) -> String {
        if self.rel.is_empty() { name.to_string() } else { format!("{}/{name}", self.rel) }
    }
    pub fn is_root(&self) -> bool {
        self.rel.is_empty()
    }
    /// This folder and those above it, up to the project folder, each with the way there
    /// from here: `../` once per level.
    pub fn upwards(&self) -> impl Iterator<Item = (&Path, String)> {
        let levels = self.rel.split('/').filter(|s| !s.is_empty()).count();
        self.path.ancestors().take(levels + 1).enumerate().map(|(n, p)| (p, "../".repeat(n)))
    }
}

#[derive(Default)]
pub(crate) struct Scan {
    pub cands: Vec<Cand>,
    pub notes: Vec<String>,
}

/// A proposed service.
#[derive(Debug, Clone, Serialize)]
pub struct Found {
    pub name: String,
    #[serde(rename = "type")]
    pub kind: Kind,
    /// What runs there, by name: `Vite`, `Django`, `postgres:16`.
    pub app: String,
    /// Where it was found: `web/package.json scripts.dev`.
    pub from: String,
    /// The folder it runs in, `~` for the home folder.
    pub dir: String,
    /// The command it runs; none for a Compose service.
    pub cmd: Option<String>,
    pub port: Option<u16>,
    /// The guesses to confirm, one line each: `port: Vite's default port`.
    pub checks: Vec<String>,
    /// Those of `checks` that are to be done before its first start, without the field.
    pub first: Vec<String>,
    /// Ticked by default: false only for a second way to run a service already proposed.
    pub selected: bool,
    /// Already in the config under this name, so never added again.
    pub existing: Option<String>,
    /// In a list of several projects ([`discover::listed`]): the same service, found in
    /// one listed before, so not offered twice.
    pub twin: Option<String>,
    /// In such a list: it runs now, outside PortKeep.
    pub running: bool,
    /// The TOML saving it adds.
    pub toml: String,
    #[serde(skip)]
    cand: Cand,
}

/// How to propose a project's services.
#[derive(Debug, Clone, Default)]
pub struct Ask {
    /// Save to the main config, as the app does, rather than to a new `portkeep.toml`
    /// in the project folder.
    pub in_main: bool,
    /// Name the project after its parent folder too (`acme-web`): another one in the
    /// same list has a folder of the same name.
    pub with_parent: bool,
    /// Names the other projects of the list have.
    pub avoid: BTreeSet<String>,
}

/// Where saving writes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Target {
    /// The project's own `portkeep.toml`: a new one, or one the config already loads.
    /// Paths in it are relative to the project folder.
    Project,
    /// The main config, with full paths. The project's `portkeep.toml` is one the config
    /// does not load, or a link, and PortKeep leaves it alone.
    Main,
}

/// What detection proposes for one project folder.
#[derive(Debug, Clone, Serialize)]
pub struct Proposal {
    /// The project folder, `~` for the home folder.
    pub root: String,
    /// The file saving writes to.
    pub file: String,
    pub target: Target,
    pub services: Vec<Found>,
    /// What was seen but not proposed, one line each.
    pub notes: Vec<String>,
    /// The group its services can be put in; none when something else has the name.
    pub group: Option<ProjectGroup>,
    /// Changes when anything above does: a save checks it still matches what was shown.
    pub fingerprint: String,
    /// How it was asked for ([`Ask`]): a save repeats it, to get the same names. Of the
    /// names to avoid, only those that matter here.
    pub with_parent: bool,
    pub avoid: Vec<String>,
    #[serde(skip)]
    pub file_path: PathBuf,
    #[serde(skip)]
    root_path: PathBuf,
    /// The project folder's name, as the comment above each service gives it.
    #[serde(skip)]
    folder: String,
    /// Base for names and the project group.
    #[serde(skip)]
    base: String,
    /// Service and group names in the config at detection time.
    #[serde(skip)]
    taken: BTreeSet<String>,
    /// The members of the group named `base`, when the target file defines it.
    #[serde(skip)]
    group_here: Option<Vec<String>>,
}

/// The group of a project, named after its folder.
#[derive(Debug, Clone, Serialize)]
pub struct ProjectGroup {
    pub name: String,
    /// The config has a group of that name, which would get the services added.
    pub exists: bool,
}

/// How saving groups a project's services.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Grouping {
    Nothing,
    /// A new group, named after the project folder.
    New(Vec<String>),
    /// The project's group, already in the target file, with the new services added.
    Extend(Vec<String>),
    /// Two or more services, but the project's name is taken.
    Taken,
}

/// Text from a project's files, safe in a one-line comment: a control character (a
/// newline would end the comment) becomes a space.
pub(crate) fn clean(s: &str) -> String {
    s.chars().map(|c| if c.is_control() { ' ' } else { c }).collect()
}

/// The comment above a service in a config file: its folder's name and what runs there, so
/// that it is easy to recognize. `shop/web: Vite, from web/package.json scripts.dev`.
pub(crate) fn label(folder: &str, app: &str, how: &str) -> String {
    clean(&format!("{folder}: {app}, {how}"))
}

/// The last part of a path: a folder's own name.
pub(crate) fn folder_name(p: &Path) -> String {
    p.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default()
}

/// A name that can go in a command line as it is: letters, digits, `_`, `.` and `-`.
pub(crate) fn plain_word(s: &str) -> bool {
    !s.is_empty() && !s.starts_with('-') && s.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '-'))
}

/// The service and group names a config file defines, read from that file alone.
fn peek(file: &Path) -> Option<Vec<String>> {
    let t: toml::Table = fs::read(file)?.parse().ok()?;
    let names = |k: &str| t.get(k).and_then(|v| v.as_table()).map(|m| m.keys().cloned().collect::<Vec<_>>()).unwrap_or_default();
    Some(names("services").into_iter().chain(names("groups")).collect())
}

/// `~/code/shop` for a path in the home folder.
pub fn tilde(p: &Path) -> String {
    if let Some(home) = crate::config::home_dir()
        && let Ok(rest) = p.strip_prefix(&home)
    {
        let rest = rest.to_string_lossy().replace('\\', "/");
        return if rest.is_empty() { "~".into() } else { format!("~/{rest}") };
    }
    p.display().to_string()
}

/// A valid service name piece: lower case letters, digits and single dashes.
pub(crate) fn slug(s: &str) -> String {
    let mut out = String::new();
    for c in s.chars() {
        if c.is_ascii_alphanumeric() {
            out.push(c.to_ascii_lowercase());
        } else if !out.is_empty() && !out.ends_with('-') {
            out.push('-');
        }
    }
    out.trim_end_matches('-').to_string()
}

/// Folders to look at: the project folder, its subfolders, and the packages its
/// JavaScript workspace declares (one more level, `apps/*`). For a git repository that is
/// no project itself, also the same of each project in it. The second value says whether
/// there were too many to look at them all.
fn folders(root: &Path) -> (Vec<String>, bool) {
    let inside = |rel: &str| {
        let dir = root.join(rel);
        let under = if rel.is_empty() { String::new() } else { format!("{rel}/") };
        fs::subdirs(&dir).into_iter().chain(node::workspace_dirs(&dir)).map(move |d| format!("{under}{d}"))
    };
    let (parts, mut cut) = discover::parts(root);
    // The projects before what is in them: that is what the cap may leave out.
    let all = std::iter::once(String::new()).chain(inside("")).chain(parts.iter().cloned()).chain(parts.iter().flat_map(|p| inside(p)));
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    for d in all {
        if seen.contains(&d) {
            continue;
        }
        if out.len() == fs::MAX_DIRS * 2 {
            cut = true;
            break;
        }
        seen.insert(d.clone());
        out.push(d);
    }
    (out, cut)
}

/// Detect the services of the project in `path`. `cfg` is the current config:
/// services it already has are reported as such, and new names avoid its names.
pub fn detect(path: &Path, cfg: &Config) -> Result<Proposal> {
    detect_as(path, cfg, &Ask::default())
}

/// [`detect`], as one of several projects or for the main config.
pub fn detect_as(path: &Path, cfg: &Config, ask: &Ask) -> Result<Proposal> {
    let root = path.canonicalize().with_context(|| format!("cannot open {}", path.display()))?;
    if !root.is_dir() {
        bail!("{} is not a folder", tilde(&root));
    }
    let mut scan = Scan::default();
    let (folders, cut) = folders(&root);
    if cut {
        scan.notes.push("There are too many folders to look at all of them: look in one of those inside instead".into());
    }
    for rel in folders {
        let d = Dir { path: if rel.is_empty() { root.clone() } else { root.join(&rel) }, rel };
        compose::detect(&d, &mut scan);
        if procfile::detect_dev(&d, &mut scan) {
            continue;
        }
        let before = scan.cands.len();
        node::detect(&d, &mut scan);
        python::detect(&d, &mut scan);
        native::detect(&d, &mut scan);
        let server = scan.cands[before..].iter().any(|c| matches!(c.role, Role::Backend | Role::Fullstack));
        procfile::detect(&d, &mut scan, server);
    }
    node::drop_workspace_roots(&mut scan, &root);

    let parent = root.parent().map(folder_name).filter(|p| ask.with_parent && !slug(p).is_empty());
    let folder = parent.map(|p| format!("{p}/")).unwrap_or_default() + &folder_name(&root);
    let base = Some(slug(&folder)).filter(|s| !s.is_empty()).unwrap_or("project".into());
    let known: Vec<&Service> = cfg.services.values().collect();
    let mut taken: BTreeSet<String> = cfg.services.keys().chain(cfg.groups.keys()).chain(&ask.avoid).cloned().collect();
    // Saving writes the project's own file only when it is new or already loaded, and
    // never through a link, which could point anywhere: otherwise the main config.
    let project_file = root.join(PROJECT_FILE);
    let main = tilde(&cfg.path);
    let (target, file_path) = match std::fs::symlink_metadata(&project_file).map(|m| m.file_type()) {
        Err(_) if ask.in_main => (Target::Main, cfg.path.clone()),
        Err(_) => (Target::Project, project_file.clone()),
        Ok(t) if !t.is_file() => {
            if !ask.in_main {
                scan.notes.push(format!(
                    "{} is a link or not a plain file, so PortKeep does not write to it: saving adds to {main}",
                    tilde(&project_file)
                ));
            }
            (Target::Main, cfg.path.clone())
        }
        Ok(_) if cfg.files.contains(&file_key(&project_file)) => (Target::Project, project_file.clone()),
        Ok(_) => {
            // Never loaded for real: its includes could point anywhere.
            let names = peek(&project_file);
            let defines = match &names {
                Some(n) if !n.is_empty() => format!(" (it defines: {})", n.join(", ")),
                Some(_) => String::new(),
                None => " (it is not valid TOML)".into(),
            };
            let file = tilde(&project_file);
            scan.notes.push(match ask.in_main {
                true => format!("{file} is not used: your config does not include it{defines}"),
                false => format!(
                    "{file} is not in your config, so PortKeep leaves it alone and saving adds to {main}; to use it instead, add it to `include` yourself{defines}"
                ),
            });
            // Its names stay free, so including it later does not clash.
            taken.extend(names.unwrap_or_default());
            (Target::Main, cfg.path.clone())
        }
    };
    let target_key = file_key(&file_path);
    let group_here = cfg.groups.get(&base).filter(|_| cfg.group_sources.get(&base) == Some(&target_key)).cloned();
    let configured = taken.clone();
    let mut cands = scan.cands;
    cands.iter_mut().for_each(|c| c.check_dotenv(&root));
    let pairs = alternatives(&mut cands);
    let existing = configured_as(&root, &cands, &known);
    let names = name_all(&cands, &existing, &base, &mut taken);
    for (i, j) in pairs {
        let why = format!("runs the same app as {} (in Docker); keep one", names[j]);
        cands[i].check(Field::Service, why);
        let why = format!("{} runs the same app in Docker; keep one", names[i]);
        cands[j].check(Field::Service, why);
    }
    infer_needs(&mut cands, &names);
    port_conflicts(&mut cands, &names, &existing, &known);

    let services: Vec<Found> = cands
        .into_iter()
        .zip(names)
        .zip(existing)
        .map(|((mut cand, name), existing)| {
            cand.app = clean(&cand.app);
            cand.from = clean(&cand.from);
            for k in &mut cand.checks {
                k.why = clean(&k.why);
            }
            (cand, name, existing)
        })
        .map(|(cand, name, existing)| Found {
            kind: cand.kind,
            app: cand.app.clone(),
            from: cand.from.clone(),
            dir: clean(&tilde(&if cand.dir.is_empty() { root.clone() } else { root.join(&cand.dir) })),
            cmd: cand.cmd.clone(),
            port: cand.port,
            checks: cand.checks.iter().map(|c| format!("{}: {}", c.field.word(), c.why)).collect(),
            first: cand.checks.iter().filter(|c| c.first).map(|c| c.why.clone()).collect(),
            selected: cand.selected && existing.is_none(),
            existing,
            twin: None,
            running: false,
            toml: String::new(),
            name,
            cand,
        })
        .collect();
    let exists = cfg.groups.contains_key(&base);
    let free = exists || !(configured.contains(&base) || services.iter().any(|f| f.name == base));
    let mut p = Proposal {
        group: free.then(|| ProjectGroup { name: base.clone(), exists }),
        root: clean(&tilde(&root)),
        file: clean(&tilde(&file_path)),
        target,
        services,
        notes: scan.notes.iter().map(|n| clean(n)).collect(),
        fingerprint: String::new(),
        with_parent: ask.with_parent,
        // Every name tried above starts with the project's.
        avoid: ask.avoid.iter().filter(|n| n.starts_with(&base)).cloned().collect(),
        file_path,
        root_path: root,
        folder,
        base,
        taken: configured,
        group_here,
    };
    let keep: BTreeSet<String> = p.services.iter().filter(|f| f.selected).map(|f| f.name.clone()).collect();
    for i in 0..p.services.len() {
        let (toml, _) = p.block(&p.services[i], &keep);
        p.services[i].toml = toml;
    }
    p.fingerprint = format!("{:016x}", fnv1a(p.preview().as_bytes()));
    Ok(p)
}

fn canon(p: &Path) -> PathBuf {
    p.canonicalize().unwrap_or_else(|_| p.to_path_buf())
}

/// The configured service each of `cands` already is, if any ([`same_as`]). Else one in the
/// same folder on the same port that is none of the others: its command was edited. Not
/// when two of `cands` could be that one: hiding the wrong one is worse than offering both.
fn configured_as(root: &Path, cands: &[Cand], known: &[&Service]) -> Vec<Option<String>> {
    let mut out: Vec<Option<String>> = cands.iter().map(|c| same_as(root, c, known)).collect();
    let open: Vec<usize> = (0..cands.len()).filter(|&i| out[i].is_none() && cands[i].kind == Kind::Process && cands[i].port.is_some()).collect();
    for &i in &open {
        let c = &cands[i];
        if open.iter().any(|&j| j != i && cands[j].dir == c.dir && cands[j].port == c.port) {
            continue;
        }
        let dir = canon(&root.join(&c.dir));
        let free = |s: &Service| !out.iter().flatten().any(|n| *n == s.name);
        let same = known.iter().find(|s| s.kind == Kind::Process && s.port == c.port && free(s) && canon(&s.dir) == dir);
        out[i] = same.map(|s| s.name.clone());
    }
    out
}

/// A command without what the lockfile or virtualenv decides, so without what depends on
/// the folder detection started from: `pnpm run dev`, `pnpm dev` and `npm run dev` are the
/// same, and so are `../.venv/bin/python -m x`, `uv run python -m x` and `python3 -m x`.
fn plain_command(cmd: &str) -> String {
    let mut words: Vec<&str> = cmd.split_whitespace().collect();
    match words[..] {
        ["npm" | "pnpm" | "yarn" | "bun", "run", ..] => words[0] = "npm",
        ["npm", "start"] | ["pnpm" | "yarn" | "bun", _] => drop(words.splice(..1, ["npm", "run"])),
        ["uv" | "poetry" | "pdm" | "pipenv", "run", _, ..] => drop(words.drain(..2)),
        _ => {}
    }
    if let Some(first) = words.first_mut() {
        let parts: Vec<&str> = first.split(['/', '\\']).collect();
        if let [.., venv, "bin" | "Scripts", tool] = parts[..]
            && python::VENVS.contains(&venv)
        {
            *first = tool;
        }
        if *first == "python3" {
            *first = "python";
        }
    }
    words.join(" ")
}

/// The configured service this one already is: same folder and command, or same
/// compose file and service.
fn same_as(root: &Path, c: &Cand, known: &[&Service]) -> Option<String> {
    let dir = canon(&root.join(&c.dir));
    known.iter().find_map(|s| {
        let same = match (c.kind, s.kind) {
            (Kind::Process, Kind::Process) => {
                canon(&s.dir) == dir && s.cmd.as_deref().map(plain_command) == c.cmd.as_deref().map(plain_command)
            }
            (Kind::Compose, Kind::Compose) => {
                s.compose_file.as_deref().map(canon) == c.file.as_deref().map(|f| canon(&root.join(f)))
                    && s.compose_service == c.service
            }
            _ => false,
        };
        same.then(|| s.name.clone())
    })
}

/// `shop-web` for the one service of `web/`, `shop-postgres` for a compose service,
/// `shop-vite` at the top of the project, just `shop` when it is the only one.
fn name_all(cands: &[Cand], existing: &[Option<String>], base: &str, taken: &mut BTreeSet<String>) -> Vec<String> {
    let mut per_dir: HashMap<&str, usize> = HashMap::new();
    for c in cands.iter().filter(|c| c.kind != Kind::Compose) {
        *per_dir.entry(c.dir.as_str()).or_default() += 1;
    }
    let mut names = vec![String::new(); cands.len()];
    // Ticked services pick first, so a second way to run one gets the `-2`.
    let mut order: Vec<usize> = (0..cands.len()).collect();
    order.sort_by_key(|&i| !cands[i].selected);
    for i in order {
        let c = &cands[i];
        if let Some(n) = &existing[i] {
            names[i] = n.clone();
            continue;
        }
        let suffix = slug(&c.suffix);
        let want = if cands.len() == 1 {
            base.to_string()
        } else if c.kind == Kind::Compose || c.dir.is_empty() {
            format!("{base}-{suffix}")
        } else {
            let leaf = slug(c.dir.rsplit('/').next().unwrap_or(&c.dir));
            if per_dir[c.dir.as_str()] > 1 { format!("{base}-{leaf}-{suffix}") } else { format!("{base}-{leaf}") }
        };
        let want = want.trim_end_matches('-').to_string();
        let mut name = want.clone();
        let mut n = 2;
        while taken.contains(&name) {
            name = format!("{want}-{n}");
            n += 1;
        }
        taken.insert(name.clone());
        names[i] = name;
    }
    names
}

/// A compose service that builds a folder where a dev server was also found runs the
/// same app in Docker: propose both, but tick only the dev server. Returns the pairs
/// (compose service, dev server).
fn alternatives(cands: &mut [Cand]) -> Vec<(usize, usize)> {
    let mut pairs = Vec::new();
    for i in 0..cands.len() {
        let Some(build) = cands[i].build.clone() else { continue };
        let Some(j) = cands
            .iter()
            .position(|c| c.kind == Kind::Process && c.dir == build && !matches!(c.role, Role::Worker | Role::Watcher))
        else {
            continue;
        };
        cands[i].selected = false;
        pairs.push((i, j));
    }
    pairs
}

fn infer_needs(cands: &mut [Cand], names: &[String]) {
    let backing: Vec<usize> = (0..cands.len()).filter(|&i| cands[i].backing && cands[i].selected).collect();
    let backing_files: BTreeSet<String> = backing.iter().filter_map(|&i| cands[i].file.clone()).collect();
    for i in 0..cands.len() {
        let c = &cands[i];
        let mut needs: Vec<String> = Vec::new();
        let mut checks = Vec::new();
        if c.kind == Kind::Compose {
            for dep in &c.depends_on {
                if let Some(j) = cands.iter().position(|o| o.file == c.file && o.service.as_ref() == Some(dep)) {
                    needs.push(names[j].clone());
                }
            }
        } else {
            let wants_db = matches!(c.role, Role::Backend | Role::Worker) || (c.role == Role::Fullstack && c.db_client);
            if wants_db && !backing.is_empty() {
                needs.extend(backing.iter().map(|&j| names[j].clone()));
                let files: Vec<&str> = backing_files.iter().map(String::as_str).collect();
                checks.push(format!("the databases in {}", files.join(", ")));
            }
            for (port, file) in &c.proxies {
                if let Some(j) = (0..cands.len()).find(|&j| {
                    j != i && cands[j].port == Some(*port) && cands[j].kind == Kind::Process && cands[j].role != Role::Frontend
                }) && !needs.contains(&names[j])
                {
                    needs.push(names[j].clone());
                    checks.push(format!("{file} proxies to :{port}"));
                }
            }
        }
        let c = &mut cands[i];
        c.needs = needs;
        for why in checks {
            c.check(Field::Needs, why);
        }
    }
}

fn port_conflicts(cands: &mut [Cand], names: &[String], existing: &[Option<String>], known: &[&Service]) {
    for i in 0..cands.len() {
        let Some(port) = cands[i].port else { continue };
        if !cands[i].selected || existing[i].is_some() {
            continue;
        }
        let mut also: Vec<String> = (0..cands.len())
            .filter(|&j| j != i && cands[j].port == Some(port) && cands[j].selected)
            .map(|j| names[j].clone())
            .collect();
        also.extend(known.iter().filter(|s| s.port == Some(port) && !names.contains(&s.name)).map(|s| s.name.clone()));
        if !also.is_empty() {
            cands[i].check(Field::Port, format!("{} also uses port {port}", also.join(", ")));
        }
    }
}

pub(crate) fn fnv1a(bytes: &[u8]) -> u64 {
    bytes.iter().fold(0xcbf29ce484222325, |h, b| (h ^ u64::from(*b)).wrapping_mul(0x100000001b3))
}

/// A TOML basic string.
pub(crate) fn quote(s: &str) -> String {
    let mut out = String::from("\"");
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\t' => out.push_str("\\t"),
            '\r' => out.push_str("\\r"),
            c if c.is_control() => out.push_str(&format!("\\u{:04X}", c as u32)),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

/// A TOML key: bare when it can be.
pub(crate) fn key(s: &str) -> String {
    if !s.is_empty() && s.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_') { s.to_string() } else { quote(s) }
}

fn list(items: &[String]) -> String {
    format!("[{}]", items.iter().map(|s| quote(s)).collect::<Vec<_>>().join(", "))
}

impl Proposal {
    /// The services saving adds: ticked by default and not configured yet.
    pub fn default_selection(&self) -> Vec<String> {
        self.services.iter().filter(|f| f.selected).map(|f| f.name.clone()).collect()
    }

    /// One service as TOML, with its `needs` limited to services that will exist.
    /// Also returns the `needs` it dropped.
    /// A path of the project as the target file writes it: relative to the project
    /// folder in its own file, in full in the main config. `None`: the file's folder.
    fn path(&self, rel: &str) -> Option<String> {
        match self.target {
            Target::Project => (!rel.is_empty()).then(|| rel.to_string()),
            Target::Main => Some(tilde(&if rel.is_empty() { self.root_path.clone() } else { self.root_path.join(rel) })),
        }
    }

    fn block(&self, f: &Found, keep: &BTreeSet<String>) -> (String, Vec<String>) {
        let c = &f.cand;
        let (needs, dropped): (Vec<String>, Vec<String>) =
            c.needs.iter().cloned().partition(|n| keep.contains(n) || self.taken.contains(n));
        let checks = |field: Field| {
            let v: Vec<&str> = c.checks.iter().filter(|k| k.field == field).map(|k| k.why.as_str()).collect();
            (!v.is_empty()).then(|| clean(&format!("check: {}", v.join("; "))))
        };
        let mut lines: Vec<(String, Option<String>)> = Vec::new();
        if c.kind == Kind::Compose {
            lines.push(("type = \"compose\"".into(), None));
        }
        // A compose file's path is relative to the project folder: no `dir`, which it would be relative to.
        if c.kind == Kind::Process
            && let Some(dir) = self.path(&c.dir)
        {
            lines.push((format!("dir = {}", quote(&dir)), None));
        }
        if let Some(cmd) = &c.cmd {
            lines.push((format!("cmd = {}", quote(cmd)), checks(Field::Cmd)));
        }
        if let Some(file) = c.file.as_deref().and_then(|f| self.path(f)) {
            lines.push((format!("file = {}", quote(&file)), None));
        }
        if let Some(s) = &c.service {
            lines.push((format!("service = {}", quote(s)), None));
        }
        if !c.env.is_empty() {
            let pairs: Vec<String> = c.env.iter().map(|(k, v)| format!("{} = {}", key(k), quote(v))).collect();
            lines.push((format!("env = {{ {} }}", pairs.join(", ")), checks(Field::Env)));
        }
        if let Some(p) = c.port {
            lines.push((format!("port = {p}"), checks(Field::Port)));
        }
        if !needs.is_empty() {
            lines.push((format!("needs = {}", list(&needs)), checks(Field::Needs)));
        }
        let mut ready = Vec::new();
        if let (true, Some(p)) = (c.http, c.port) {
            ready.push(format!("http = \"http://localhost:{p}/\""));
        }
        if let Some(t) = c.timeout {
            ready.push(format!("timeout = {t}"));
        }
        if !ready.is_empty() {
            lines.push((format!("ready = {{ {} }}", ready.join(", ")), None));
        }
        let width = lines.iter().filter(|(_, k)| k.is_some()).map(|(l, _)| l.len()).max().unwrap_or(0).min(48);
        let folder = if c.dir.is_empty() { self.folder.clone() } else { format!("{}/{}", self.folder, c.dir) };
        let mut out = format!("# {}\n", label(&folder, &c.app, &format!("from {}", c.from)));
        if let Some(k) = checks(Field::Service) {
            out.push_str(&format!("# {k}\n"));
        }
        out.push_str(&format!("[services.{}]\n", key(&f.name)));
        for (line, comment) in lines {
            match comment {
                Some(k) => out.push_str(&format!("{line:width$}  # {k}\n")),
                None => out.push_str(&format!("{line}\n")),
            }
        }
        let dropped = dropped.into_iter().map(|n| format!("{}: left out `needs` {n}, which is not added", f.name)).collect();
        (out, dropped)
    }

    /// The project's group: named after its folder, holding `members` (the services
    /// saved and those already configured). A group of that name in the target file
    /// that holds one of them already is the project's, and gets the others.
    pub(crate) fn grouping(&self, members: &[String]) -> Grouping {
        if let Some(old) = &self.group_here
            && members.iter().any(|m| old.contains(m))
        {
            let mut all = old.clone();
            all.extend(members.iter().filter(|m| !old.contains(m)).cloned());
            return if all.len() == old.len() { Grouping::Nothing } else { Grouping::Extend(all) };
        }
        if members.len() < 2 {
            Grouping::Nothing
        } else if self.taken.contains(&self.base) || members.contains(&self.base) {
            Grouping::Taken
        } else {
            Grouping::New(members.to_vec())
        }
    }

    /// The project's services, saved now (`names`) or already configured.
    pub(crate) fn members(&self, names: &[String]) -> Vec<String> {
        self.services.iter().filter(|f| names.contains(&f.name) || f.existing.is_some()).map(|f| f.name.clone()).collect()
    }

    /// What `portkeep detect` prints: every service, the unticked ones commented out.
    pub fn preview(&self) -> String {
        let mut out = format!(
            "# Services found in {} by `portkeep detect`.\n# \"check:\" marks a guess: confirm it before you rely on it.\n",
            self.root
        );
        for f in &self.services {
            out.push('\n');
            if let Some(e) = &f.existing {
                out.push_str(&clean(&format!("# {} ({}): already configured as {e}", f.name, f.from)));
                out.push('\n');
            } else if f.selected {
                out.push_str(&f.toml);
            } else {
                out.push_str("# Not added unless you choose it:\n");
                out.push_str(&f.toml.lines().map(|l| if l.starts_with('#') { format!("{l}\n") } else { format!("# {l}\n") }).collect::<String>());
            }
        }
        match self.grouping(&self.members(&self.default_selection())) {
            Grouping::New(m) => out.push_str(&format!("\n[groups]\n{} = {}\n", key(&self.base), list(&m))),
            Grouping::Extend(m) => out.push_str(&format!("\n# group {} becomes {}\n", self.base, list(&m))),
            Grouping::Taken | Grouping::Nothing => {}
        }
        for n in &self.notes {
            out.push_str(&format!("\n# note: {}", clean(n)));
        }
        if !self.notes.is_empty() {
            out.push('\n');
        }
        out
    }

    /// The TOML saving `names` adds to the target file, with notes on what was left
    /// out. `new_file`: the file does not exist yet, so it gets a header. The main
    /// config's is not about this project: others are added to it later.
    pub(crate) fn render(&self, names: &[String], new_file: bool) -> (String, Vec<String>) {
        let keep: BTreeSet<String> = names.iter().cloned().collect();
        let mut out = String::new();
        let mut notes = Vec::new();
        if new_file && self.target == Target::Main {
            out.push_str(crate::config_edit::HEADER);
        } else if new_file {
            out.push_str(&clean(&format!("# PortKeep services for {}, found by `portkeep detect`.", self.root)));
            out.push_str("\n# \"check:\" marks a guess: confirm it before you rely on it.\n");
        }
        for f in self.services.iter().filter(|f| keep.contains(&f.name) && f.existing.is_none()) {
            let (toml, dropped) = self.block(f, &keep);
            out.push('\n');
            out.push_str(&toml);
            notes.extend(dropped);
        }
        (out, notes)
    }

    /// The target file's new text: `old` (`None`: it does not exist yet) with `names`
    /// added and, when `grouped`, the project's services in its group. Also returns notes
    /// on what was left out.
    pub(crate) fn render_into(&self, old: Option<&str>, names: &[String], grouped: bool) -> Result<(String, Vec<String>)> {
        let (block, mut notes) = self.render(names, old.is_none());
        let mut text = crate::config_edit::append(old, &block);
        if !grouped {
            return Ok((text, notes));
        }
        let group = &self.base;
        match self.grouping(&self.members(names)) {
            Grouping::New(m) => {
                text = crate::config_edit::set_group(&text, group, &m)?;
                notes.push(format!("grouped the project's services as {group}"));
            }
            Grouping::Extend(m) => {
                text = crate::config_edit::set_group(&text, group, &m)?;
                notes.push(format!("added them to group {group}"));
            }
            Grouping::Taken => notes.push(format!("no group added: the name {group} is taken")),
            Grouping::Nothing => {}
        }
        Ok((text, notes))
    }
}
