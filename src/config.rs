//! Config loading: one main TOML file plus optional included per-project files.

use anyhow::{Context, Result, anyhow, bail};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::time::Duration;

pub const DEFAULT_API_PORT: u16 = 7717;
pub const DEFAULT_READY_TIMEOUT: u64 = 60;
pub const DEFAULT_STOP_TIMEOUT: u64 = 5;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Kind {
    #[default]
    Process,
    Docker,
    Compose,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Ready {
    /// Wait until this TCP port accepts connections.
    pub port: Option<u16>,
    /// Wait until this URL answers with a status below 500.
    pub http: Option<String>,
    /// Wait until a log line matches this regex.
    pub log: Option<String>,
    /// Seconds before giving up.
    pub timeout: Option<u64>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawService {
    #[serde(rename = "type", default)]
    kind: Kind,
    dir: Option<String>,
    cmd: Option<String>,
    #[serde(default)]
    env: BTreeMap<String, String>,
    port: Option<u16>,
    #[serde(default)]
    needs: Vec<String>,
    ready: Option<Ready>,
    #[serde(default)]
    keep_alive: bool,
    ai: Option<bool>,
    container: Option<String>,
    file: Option<String>,
    service: Option<String>,
    stop_timeout: Option<u64>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawFile {
    #[serde(default)]
    include: Vec<String>,
    #[serde(default)]
    services: BTreeMap<String, RawService>,
    #[serde(default)]
    groups: BTreeMap<String, Vec<String>>,
    settings: Option<RawSettings>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawSettings {
    memory_budget_mb: Option<u64>,
    restore_on_launch: Option<Restore>,
    api_port: Option<u16>,
    discover_roots: Option<Vec<String>>,
    appearance: Option<Appearance>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Restore {
    Always,
    #[default]
    Ask,
    Never,
}

/// The colours of the app's window.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Appearance {
    /// Light or dark, as the computer is set.
    #[default]
    System,
    Light,
    Dark,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Service {
    pub name: String,
    pub kind: Kind,
    /// Working directory (process) or the directory of the file that defined it.
    pub dir: PathBuf,
    /// The config file sets `dir`.
    pub has_dir: bool,
    pub cmd: Option<String>,
    pub env: BTreeMap<String, String>,
    pub port: Option<u16>,
    pub needs: Vec<String>,
    pub ready: Ready,
    pub keep_alive: bool,
    /// Visible to AI agents (MCP). `ai = false` hides the service from them.
    pub ai: bool,
    pub container: Option<String>,
    pub compose_file: Option<PathBuf>,
    pub compose_service: Option<String>,
    pub stop_timeout: Duration,
    pub source: PathBuf,
}

impl Service {
    pub fn ready_timeout(&self) -> Duration {
        Duration::from_secs(self.ready.timeout.unwrap_or(DEFAULT_READY_TIMEOUT))
    }

    /// Whether a start of `other` does the same. The name, `needs`, `keep_alive` and `ai`
    /// are not part of it: a change to them counts at once.
    pub fn starts_like(&self, other: &Service) -> bool {
        (self.kind, self.port, &self.dir, &self.cmd, &self.env) == (other.kind, other.port, &other.dir, &other.cmd, &other.env)
            && (&self.container, &self.compose_file, &self.compose_service)
                == (&other.container, &other.compose_file, &other.compose_service)
            && (&self.ready, self.stop_timeout) == (&other.ready, other.stop_timeout)
    }
}

/// 1 PiB: far above any machine, and small enough that bytes never overflow.
const MAX_BUDGET_MB: u64 = 1 << 30;
/// A year: longer than anyone waits, and small enough that a deadline never overflows.
const MAX_STOP_TIMEOUT: u64 = 365 * 24 * 60 * 60;

/// Where Discover looks for projects unless `[settings] discover_roots` says otherwise.
pub const DEFAULT_DISCOVER_ROOTS: &[&str] = &["~/code", "~/dev", "~/Projects", "~/src", "~/Documents", "~/Developer"];

#[derive(Debug, Clone)]
pub struct Settings {
    pub memory_budget_mb: Option<u64>,
    pub restore_on_launch: Restore,
    pub api_port: u16,
    /// Folders Discover scans for projects, as written (`~` allowed).
    pub discover_roots: Vec<String>,
    pub appearance: Appearance,
}

impl Default for Settings {
    fn default() -> Self {
        Settings {
            memory_budget_mb: None,
            restore_on_launch: Restore::Ask,
            api_port: DEFAULT_API_PORT,
            discover_roots: DEFAULT_DISCOVER_ROOTS.iter().map(|r| r.to_string()).collect(),
            appearance: Appearance::System,
        }
    }
}

#[derive(Debug, Clone, Default)]
pub struct Config {
    pub path: PathBuf,
    pub services: BTreeMap<String, Service>,
    pub groups: BTreeMap<String, Vec<String>>,
    pub settings: Settings,
    /// Every file loaded, the main one first, as [`file_key`]s.
    pub files: Vec<PathBuf>,
    /// The file each group is defined in, as a [`file_key`].
    pub group_sources: BTreeMap<String, PathBuf>,
}

pub fn home_dir() -> Option<PathBuf> {
    let var = if cfg!(windows) { "USERPROFILE" } else { "HOME" };
    std::env::var_os(var).filter(|v| !v.is_empty()).map(PathBuf::from)
}

pub fn default_config_path() -> PathBuf {
    if let Some(p) = std::env::var_os("PORTKEEP_CONFIG").filter(|v| !v.is_empty()) {
        return PathBuf::from(p);
    }
    if cfg!(windows) {
        if let Some(appdata) = std::env::var_os("APPDATA") {
            return PathBuf::from(appdata).join("portkeep").join("config.toml");
        }
    }
    home_dir().unwrap_or_default().join(".config").join("portkeep").join("config.toml")
}

/// Expand a leading `~`, then resolve relative paths against `base`.
pub fn resolve_path(base: &Path, p: &str) -> PathBuf {
    let expanded = if p == "~" {
        home_dir().unwrap_or_default()
    } else if let Some(rest) = p.strip_prefix("~/").or_else(|| p.strip_prefix("~\\")) {
        home_dir().unwrap_or_default().join(rest)
    } else {
        PathBuf::from(p)
    };
    if expanded.is_absolute() { expanded } else { base.join(expanded) }
}

impl Config {
    /// An empty config bound to `path`, used when the file does not exist yet.
    pub fn empty(path: &Path) -> Config {
        Config { path: path.to_path_buf(), ..Default::default() }
    }

    pub fn load(path: &Path) -> Result<Config> {
        Self::load_with(path, &[])
    }

    /// Load `path` as if each file in `overlay` held the given text, whether it exists
    /// or not (`None`: as if it did not): checks a change to the config before it is written.
    pub fn load_with(path: &Path, overlay: &[(PathBuf, Option<String>)]) -> Result<Config> {
        let overlay: HashMap<PathBuf, Option<&str>> = overlay.iter().map(|(p, t)| (file_key(p), t.as_deref())).collect();
        let mut cfg = Config::empty(path);
        let mut seen = HashSet::new();
        load_file(path, true, &mut cfg, &mut seen, &overlay)?;
        cfg.validate()?;
        Ok(cfg)
    }

    #[cfg(test)]
    pub fn parse_str(text: &str, base: &Path) -> Result<Config> {
        let mut cfg = Config::empty(&base.join("config.toml"));
        let raw: RawFile = toml::from_str(text).map_err(|e| anyhow!("{e}"))?;
        merge(raw, base, &cfg.path.clone(), true, &mut cfg)?;
        cfg.validate()?;
        Ok(cfg)
    }

    /// A service or group name to the list of services it covers.
    pub fn expand(&self, name: &str) -> Result<Vec<String>> {
        if self.services.contains_key(name) {
            Ok(vec![name.to_string()])
        } else if let Some(members) = self.groups.get(name) {
            Ok(members.clone())
        } else {
            bail!("unknown service or group '{name}'")
        }
    }

    /// Discover's folders, `~` expanded and relative ones read from the main config's folder.
    pub fn discover_roots(&self) -> Vec<PathBuf> {
        let base = self.path.parent().map(Path::to_path_buf).unwrap_or_default();
        self.settings.discover_roots.iter().map(|r| resolve_path(&base, r)).collect()
    }

    /// Targets plus everything they need, dependencies first.
    pub fn start_order(&self, targets: &[String]) -> Vec<String> {
        let mut out = Vec::new();
        let mut seen = BTreeSet::new();
        for t in targets {
            self.visit(t, &mut seen, &mut out);
        }
        out
    }

    fn visit(&self, name: &str, seen: &mut BTreeSet<String>, out: &mut Vec<String>) {
        if !seen.insert(name.to_string()) {
            return;
        }
        if let Some(svc) = self.services.get(name) {
            for n in &svc.needs {
                self.visit(n, seen, out);
            }
        }
        out.push(name.to_string());
    }

    /// Targets only, dependents before the services they need.
    pub fn stop_order(&self, targets: &[String]) -> Vec<String> {
        let wanted: BTreeSet<&String> = targets.iter().collect();
        let mut order: Vec<String> =
            self.start_order(targets).into_iter().filter(|n| wanted.contains(n)).collect();
        order.reverse();
        order
    }

    /// Services that list `name` in `needs`.
    pub fn dependents_of(&self, name: &str) -> Vec<String> {
        self.services
            .values()
            .filter(|s| s.needs.iter().any(|n| n == name))
            .map(|s| s.name.clone())
            .collect()
    }

    fn validate(&self) -> Result<()> {
        if let Some(mb) = self.settings.memory_budget_mb
            && !(1..=MAX_BUDGET_MB).contains(&mb)
        {
            bail!("[settings] memory_budget_mb must be between 1 and {MAX_BUDGET_MB}");
        }
        for (name, svc) in &self.services {
            check_name(name).with_context(|| format!("service '{name}'"))?;
            let ctx = || format!("service '{name}' ({})", svc.source.display());
            match svc.kind {
                Kind::Process => {
                    if svc.cmd.as_deref().is_none_or(|c| c.trim().is_empty()) {
                        bail!("{}: `cmd` is required", ctx());
                    }
                    if svc.container.is_some() || svc.compose_file.is_some() || svc.compose_service.is_some() {
                        bail!("{}: `container`, `file` and `service` need type = \"docker\" or \"compose\"", ctx());
                    }
                }
                Kind::Docker => {
                    if svc.container.is_none() {
                        bail!("{}: type = \"docker\" needs `container`", ctx());
                    }
                    if svc.cmd.is_some() || svc.compose_file.is_some() {
                        bail!("{}: type = \"docker\" takes `container`, not `cmd` or `file`", ctx());
                    }
                }
                Kind::Compose => {
                    if svc.compose_file.is_none() || svc.compose_service.is_none() {
                        bail!("{}: type = \"compose\" needs `file` and `service`", ctx());
                    }
                    if svc.cmd.is_some() || svc.container.is_some() {
                        bail!("{}: type = \"compose\" takes `file` and `service`, not `cmd` or `container`", ctx());
                    }
                }
            }
            if svc.stop_timeout.as_secs() > MAX_STOP_TIMEOUT {
                bail!("{}: `stop_timeout` must be at most {MAX_STOP_TIMEOUT} seconds", ctx());
            }
            for n in &svc.needs {
                if n == name {
                    bail!("{}: a service cannot need itself", ctx());
                }
                if !self.services.contains_key(n) {
                    bail!("{}: needs unknown service '{n}'", ctx());
                }
            }
            if let Some(re) = &svc.ready.log {
                regex::Regex::new(re).with_context(|| format!("{}: invalid ready.log regex", ctx()))?;
            }
            if let Some(url) = &svc.ready.http {
                parse_http_url(url).with_context(|| format!("{}: invalid ready.http", ctx()))?;
            }
        }
        for (g, members) in &self.groups {
            check_name(g).with_context(|| format!("group '{g}'"))?;
            if self.services.contains_key(g) {
                bail!("'{g}' is both a service and a group");
            }
            if members.is_empty() {
                bail!("group '{g}' is empty");
            }
            for m in members {
                if !self.services.contains_key(m) {
                    bail!("group '{g}': unknown service '{m}'");
                }
            }
        }
        self.check_cycles()
    }

    fn check_cycles(&self) -> Result<()> {
        // 0 = unvisited, 1 = on stack, 2 = done
        let mut mark: BTreeMap<&str, u8> = BTreeMap::new();
        let mut stack: Vec<&str> = Vec::new();
        fn dfs<'a>(
            cfg: &'a Config,
            n: &'a str,
            mark: &mut BTreeMap<&'a str, u8>,
            stack: &mut Vec<&'a str>,
        ) -> Result<()> {
            match mark.get(n) {
                Some(2) => return Ok(()),
                Some(1) => {
                    let start = stack.iter().position(|s| *s == n).unwrap_or(0);
                    let mut cycle: Vec<&str> = stack[start..].to_vec();
                    cycle.push(n);
                    bail!("dependency cycle: {}", cycle.join(" -> "));
                }
                _ => {}
            }
            mark.insert(n, 1);
            stack.push(n);
            for d in &cfg.services[n].needs {
                dfs(cfg, d, mark, stack)?;
            }
            stack.pop();
            mark.insert(n, 2);
            Ok(())
        }
        for name in self.services.keys() {
            dfs(self, name, &mut mark, &mut stack)?;
        }
        Ok(())
    }
}

pub fn check_name(name: &str) -> Result<()> {
    let ok = name.chars().next().is_some_and(|c| c.is_ascii_alphanumeric())
        && name.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'));
    if !ok {
        bail!("invalid name: use letters, digits, '-', '_' or '.'");
    }
    Ok(())
}

/// A file's identity: its canonical path, or, for a file not written yet, its folder's
/// canonical path and its name.
pub fn file_key(p: &Path) -> PathBuf {
    if let Ok(c) = p.canonicalize() {
        return c;
    }
    let abs = std::path::absolute(p).unwrap_or_else(|_| p.to_path_buf());
    match (abs.parent().and_then(|d| d.canonicalize().ok()), abs.file_name()) {
        (Some(dir), Some(name)) => dir.join(name),
        _ => abs,
    }
}

fn load_file(
    path: &Path,
    is_main: bool,
    cfg: &mut Config,
    seen: &mut HashSet<PathBuf>,
    overlay: &HashMap<PathBuf, Option<&str>>,
) -> Result<()> {
    let key = file_key(path);
    let text = match overlay.get(&key) {
        Some(Some(text)) => text.to_string(),
        Some(None) => bail!("cannot open config {}", path.display()),
        None => {
            let canon = path.canonicalize().with_context(|| format!("cannot open config {}", path.display()))?;
            std::fs::read_to_string(&canon).with_context(|| format!("cannot read {}", canon.display()))?
        }
    };
    if !seen.insert(key.clone()) {
        return Ok(());
    }
    cfg.files.push(key.clone());
    let raw: RawFile = toml::from_str(&text).map_err(|e| anyhow!("{}: {e}", key.display()))?;
    let base = key.parent().map(Path::to_path_buf).unwrap_or_default();
    let includes: Vec<PathBuf> = raw.include.iter().map(|i| resolve_path(&base, i)).collect();
    merge(raw, &base, &key, is_main, cfg)?;
    for inc in includes {
        load_file(&inc, false, cfg, seen, overlay).with_context(|| format!("included from {}", key.display()))?;
    }
    Ok(())
}

fn merge(raw: RawFile, base: &Path, source: &Path, is_main: bool, cfg: &mut Config) -> Result<()> {
    if let Some(s) = raw.settings {
        if !is_main {
            bail!("{}: [settings] is only allowed in the main config", source.display());
        }
        cfg.settings.memory_budget_mb = s.memory_budget_mb;
        cfg.settings.restore_on_launch = s.restore_on_launch.unwrap_or_default();
        cfg.settings.api_port = s.api_port.unwrap_or(DEFAULT_API_PORT);
        if let Some(roots) = s.discover_roots {
            cfg.settings.discover_roots = roots;
        }
        cfg.settings.appearance = s.appearance.unwrap_or_default();
    }
    for (name, rs) in raw.services {
        if let Some(prev) = cfg.services.get(&name) {
            bail!("service '{name}' is defined twice ({} and {})", prev.source.display(), source.display());
        }
        let dir = rs.dir.as_deref().map(|d| resolve_path(base, d)).unwrap_or_else(|| base.to_path_buf());
        let svc = Service {
            name: name.clone(),
            kind: rs.kind,
            compose_file: rs.file.as_deref().map(|f| resolve_path(&dir, f)),
            dir,
            has_dir: rs.dir.is_some(),
            cmd: rs.cmd,
            env: rs.env,
            port: rs.port,
            needs: rs.needs,
            ready: rs.ready.unwrap_or_default(),
            keep_alive: rs.keep_alive,
            ai: rs.ai.unwrap_or(true),
            container: rs.container,
            compose_service: rs.service,
            stop_timeout: Duration::from_secs(rs.stop_timeout.unwrap_or(DEFAULT_STOP_TIMEOUT)),
            source: source.to_path_buf(),
        };
        cfg.services.insert(name, svc);
    }
    for (g, members) in raw.groups {
        if cfg.groups.contains_key(&g) {
            bail!("group '{g}' is defined twice (second in {})", source.display());
        }
        cfg.group_sources.insert(g.clone(), source.to_path_buf());
        cfg.groups.insert(g, members);
    }
    Ok(())
}

/// Split `http://host:port/path` into (host, port, path). Only plain HTTP.
pub fn parse_http_url(url: &str) -> Result<(String, u16, String)> {
    let rest = url.strip_prefix("http://").ok_or_else(|| anyhow!("only http:// URLs are supported"))?;
    let (hostport, path) = match rest.find('/') {
        Some(i) => (&rest[..i], &rest[i..]),
        None => (rest, "/"),
    };
    let bad_port = || anyhow!("bad port in {url}");
    let (host, port) = if let Some(v6) = hostport.strip_prefix('[') {
        let (h, after) = v6.split_once(']').ok_or_else(|| anyhow!("unclosed [ in {url}"))?;
        let port = match after.strip_prefix(':') {
            Some(p) => p.parse::<u16>().map_err(|_| bad_port())?,
            None if after.is_empty() => 80,
            None => bail!("bad host in {url}"),
        };
        (h.to_string(), port)
    } else {
        match hostport.rsplit_once(':') {
            Some((h, p)) => (h.to_string(), p.parse::<u16>().map_err(|_| bad_port())?),
            None => (hostport.to_string(), 80),
        }
    };
    if host.is_empty() {
        bail!("missing host in {url}");
    }
    Ok((host, port, path.to_string()))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(s: &str) -> Result<Config> {
        Config::parse_str(s, Path::new("/tmp/pk"))
    }

    const SHOP: &str = r#"
        [services.shop-db]
        type = "docker"
        container = "shop-postgres"
        port = 5432
        keep_alive = true

        [services.shop-api]
        dir = "api"
        cmd = "python manage.py runserver 8000"
        port = 8000
        needs = ["shop-db"]
        ready = { port = 8000, timeout = 60 }

        [services.shop-web]
        dir = "~/code/shop/web"
        cmd = "npm run dev"
        port = 3000
        needs = ["shop-api"]

        [groups]
        shop = ["shop-web", "shop-api", "shop-db"]

        [settings]
        memory_budget_mb = 4096
        restore_on_launch = "ask"
    "#;

    #[test]
    fn parses_spec_example() {
        let c = parse(SHOP).unwrap();
        assert_eq!(c.services.len(), 3);
        assert_eq!(c.services["shop-api"].dir, PathBuf::from("/tmp/pk/api"));
        assert!(c.services["shop-web"].dir.ends_with("code/shop/web"));
        assert_eq!(c.settings.memory_budget_mb, Some(4096));
        assert_eq!(c.settings.api_port, DEFAULT_API_PORT);
    }

    #[test]
    fn start_order_puts_dependencies_first() {
        let c = parse(SHOP).unwrap();
        let t = c.expand("shop").unwrap();
        assert_eq!(c.start_order(&t), ["shop-db", "shop-api", "shop-web"]);
        assert_eq!(c.start_order(&["shop-web".into()]), ["shop-db", "shop-api", "shop-web"]);
    }

    #[test]
    fn stop_order_is_reverse_and_limited_to_targets() {
        let c = parse(SHOP).unwrap();
        let t = c.expand("shop").unwrap();
        assert_eq!(c.stop_order(&t), ["shop-web", "shop-api", "shop-db"]);
        assert_eq!(c.stop_order(&["shop-api".into()]), ["shop-api"]);
    }

    #[test]
    fn rejects_cycles() {
        let e = parse(
            r#"
            [services.a]
            cmd = "x"
            needs = ["b"]
            [services.b]
            cmd = "x"
            needs = ["a"]
        "#,
        )
        .unwrap_err();
        assert!(e.to_string().contains("cycle"), "{e}");
    }

    #[test]
    fn rejects_unknown_fields_and_missing_cmd() {
        assert!(parse("[services.a]\ncmd = \"x\"\nprot = 3000\n").is_err());
        assert!(parse("[services.a]\nport = 3000\n").unwrap_err().to_string().contains("cmd"));
        assert!(parse("[services.a]\ntype = \"docker\"\n").unwrap_err().to_string().contains("container"));
    }

    #[test]
    fn rejects_bad_references() {
        assert!(parse("[services.a]\ncmd = \"x\"\nneeds = [\"zzz\"]\n").is_err());
        assert!(parse("[services.a]\ncmd = \"x\"\n[groups]\ng = [\"zzz\"]\n").is_err());
        assert!(parse("[services.a]\ncmd = \"x\"\n[groups]\na = [\"a\"]\n").is_err());
    }

    #[test]
    fn rejects_a_stop_timeout_that_would_overflow_a_deadline() {
        let with = |secs: u64| parse(&format!("[services.a]\ncmd = \"x\"\nstop_timeout = {secs}\n"));
        assert_eq!(with(0).unwrap().services["a"].stop_timeout, Duration::ZERO);
        assert!(with(MAX_STOP_TIMEOUT).is_ok());
        for secs in [MAX_STOP_TIMEOUT + 1, i64::MAX as u64] {
            let e = with(secs).unwrap_err().to_string();
            assert!(e.contains("service 'a'") && e.contains("`stop_timeout` must be at most"), "{e}");
        }
    }

    #[test]
    fn unknown_name_errors() {
        let c = parse(SHOP).unwrap();
        assert!(c.expand("nope").is_err());
    }

    #[test]
    fn http_url_parsing() {
        assert_eq!(parse_http_url("http://localhost:3000/health").unwrap(), ("localhost".into(), 3000, "/health".into()));
        assert_eq!(parse_http_url("http://127.0.0.1").unwrap(), ("127.0.0.1".into(), 80, "/".into()));
        assert!(parse_http_url("https://x").is_err());
        assert_eq!(parse_http_url("http://[::1]/health").unwrap(), ("::1".into(), 80, "/health".into()));
        assert_eq!(parse_http_url("http://[::1]:8080").unwrap(), ("::1".into(), 8080, "/".into()));
    }

    #[test]
    fn includes_resolve_relative_to_their_file() {
        let dir = std::env::temp_dir().join(format!("pk-cfg-test-{}", std::process::id()));
        let proj = dir.join("proj");
        std::fs::create_dir_all(&proj).unwrap();
        std::fs::write(dir.join("config.toml"), "include = [\"proj/portkeep.toml\"]\n[settings]\napi_port = 9999\n").unwrap();
        std::fs::write(proj.join("portkeep.toml"), "[services.web]\ncmd = \"npm run dev\"\n").unwrap();
        let c = Config::load(&dir.join("config.toml")).unwrap();
        assert_eq!(c.settings.api_port, 9999);
        assert_eq!(c.services["web"].dir, proj.canonicalize().unwrap());
        std::fs::remove_dir_all(&dir).ok();
    }
}
