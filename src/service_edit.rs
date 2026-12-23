//! The app's edits of one service, in the file that defines it: its settings, its name,
//! a new one, its removal. Each is one change to the config (see [`crate::config_edit`]).
//!
//! Errors that a user can cause are sentences: the app shows them under the form.

use crate::config::{Config, DEFAULT_STOP_TIMEOUT, Kind, Ready, Service, file_key, parse_http_url, resolve_path};
use crate::config_edit::{
    Change, Edited, HEADER, append, beside, clear, free_name, free_port, live, live_mut, loaded, names, parse,
    present, put, put_list, rename_key, replace_name, set_group, take_out, tidied,
};
use crate::detect::{key, services_in, tilde};
use anyhow::{Result, anyhow, bail};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use toml_edit::{InlineTable, Item, TableLike, Value};

/// What a start waits for, as the app offers it: one of three.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "on", content = "value", rename_all = "lowercase")]
pub enum ReadyOn {
    /// Its port answers. Without a port, it stays up.
    Port,
    /// A page loads.
    Http(String),
    /// Its log says this: plain text, or a regular expression between slashes.
    Log(String),
}

impl ReadyOn {
    /// A config can ask for several at once: the app shows the one that says the most.
    fn of(ready: &Ready) -> ReadyOn {
        match (&ready.log, &ready.http) {
            (Some(re), _) => ReadyOn::Log(plain(re).unwrap_or_else(|| format!("/{re}/"))),
            (None, Some(url)) => ReadyOn::Http(url.clone()),
            (None, None) => ReadyOn::Port,
        }
    }
}

const SPECIAL: &str = r"\.+*?()|[]{}^$";

/// The text that the regular expression `re` stands for, when it is just that.
fn plain(re: &str) -> Option<String> {
    let mut out = String::new();
    let mut chars = re.chars();
    while let Some(c) = chars.next() {
        match c {
            '\\' => out.push(chars.next().filter(char::is_ascii_punctuation)?),
            c if SPECIAL.contains(c) => return None,
            c => out.push(c),
        }
    }
    // Text between slashes would read as a regular expression.
    (!(out.len() > 2 && out.starts_with('/') && out.ends_with('/'))).then_some(out)
}

/// What the user typed as a regular expression.
fn as_regex(typed: &str) -> String {
    match typed.strip_prefix('/').and_then(|t| t.strip_suffix('/')).filter(|t| !t.is_empty()) {
        Some(re) => re.to_string(),
        None => typed.chars().flat_map(|c| SPECIAL.contains(c).then_some('\\').into_iter().chain([c])).collect(),
    }
}

/// A service as the app's form shows it. Paths start with `~` in the home folder.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct ServiceView {
    pub name: String,
    #[serde(rename = "type")]
    pub kind: Kind,
    /// The file that defines it.
    pub source: String,
    pub cmd: String,
    /// Empty when the main config leaves it out.
    pub dir: String,
    pub container: String,
    /// The Compose file, and the service in it.
    pub file: String,
    pub service: String,
    pub port: Option<u16>,
    pub env: BTreeMap<String, String>,
    pub needs: Vec<String>,
    pub keep_alive: bool,
    pub ai: bool,
    pub ready: ReadyOn,
    /// Seconds; `None` for the default.
    pub ready_timeout: Option<u64>,
    pub stop_timeout: Option<u64>,
}

pub fn view_service(cfg: &Config, svc: &Service) -> ServiceView {
    let text = |s: &Option<String>| s.clone().unwrap_or_default();
    ServiceView {
        name: svc.name.clone(),
        kind: svc.kind,
        source: tilde(&svc.source),
        cmd: text(&svc.cmd),
        dir: if svc.has_dir || !Place::of(&cfg.path, svc).main { tilde(&svc.dir) } else { String::new() },
        container: text(&svc.container),
        file: svc.compose_file.as_deref().map(tilde).unwrap_or_default(),
        service: text(&svc.compose_service),
        port: svc.port,
        env: svc.env.clone(),
        needs: svc.needs.clone(),
        keep_alive: svc.keep_alive,
        ai: svc.ai,
        ready: ReadyOn::of(&svc.ready),
        ready_timeout: svc.ready.timeout,
        stop_timeout: Some(svc.stop_timeout.as_secs()).filter(|s| *s != DEFAULT_STOP_TIMEOUT),
    }
}

/// What an edit changes, by the names of [`ServiceView`]: a field left out stays as it
/// is, and `null` removes one that can be left out.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ServicePatch {
    pub cmd: Option<String>,
    pub dir: Option<String>,
    pub container: Option<String>,
    pub file: Option<String>,
    pub service: Option<String>,
    #[serde(default, deserialize_with = "present")]
    pub port: Option<Option<u16>>,
    pub env: Option<BTreeMap<String, String>>,
    pub needs: Option<Vec<String>>,
    pub keep_alive: Option<bool>,
    pub ai: Option<bool>,
    pub ready: Option<ReadyOn>,
    #[serde(default, deserialize_with = "present")]
    pub ready_timeout: Option<Option<u64>>,
    #[serde(default, deserialize_with = "present")]
    pub stop_timeout: Option<Option<u64>>,
    /// `ready` as a config had it, to put back.
    #[serde(skip)]
    exact_ready: Option<Ready>,
}

impl ServicePatch {
    /// Makes a service start the way `svc` does (see [`Service::starts_like`]).
    pub fn back_to(svc: &Service) -> ServicePatch {
        let kind = |k: Kind| svc.kind == k;
        ServicePatch {
            cmd: svc.cmd.clone(),
            dir: kind(Kind::Process).then(|| if svc.has_dir { tilde(&svc.dir) } else { String::new() }),
            container: svc.container.clone(),
            file: svc.compose_file.as_deref().map(tilde),
            service: svc.compose_service.clone(),
            port: Some(svc.port),
            env: kind(Kind::Process).then(|| svc.env.clone()),
            stop_timeout: Some(Some(svc.stop_timeout.as_secs()).filter(|s| *s != DEFAULT_STOP_TIMEOUT)),
            exact_ready: Some(svc.ready.clone()),
            ..Default::default()
        }
    }
}

/// The file that defines a service, for the paths written in it.
#[derive(Debug, Clone)]
struct Place {
    /// Its folder, where its relative paths start.
    base: PathBuf,
    /// The main config: a user's own file, unlike one that lives in a project.
    main: bool,
}

impl Place {
    fn new(main: &Path, file: &Path) -> Place {
        let key = file_key(file);
        Place { base: key.parent().map(Path::to_path_buf).unwrap_or_default(), main: key == file_key(main) }
    }

    fn of(main: &Path, svc: &Service) -> Place {
        Place::new(main, &svc.source)
    }

    /// `path` as the file writes it. In a project's file, what is inside the project is
    /// relative, so that the file goes along with it; empty: the file's own folder.
    fn written(&self, path: &Path) -> String {
        let real = path.canonicalize().unwrap_or_else(|_| path.to_path_buf());
        match real.strip_prefix(&self.base) {
            Ok(inside) if !self.main => inside.to_string_lossy().replace('\\', "/"),
            _ => tilde(path),
        }
    }
}

/// `path` without the slash a user may type at its end.
fn unslashed(path: &str) -> &str {
    let p = path.trim();
    if p.len() > 1 { p.trim_end_matches(['/', '\\']) } else { p }
}

fn text_at<'a>(t: &'a dyn TableLike, k: &str) -> Option<&'a str> {
    live(t, k).and_then(Item::as_str)
}

fn put_text(t: &mut dyn TableLike, k: &str, v: &str) {
    if text_at(t, k).unwrap_or("") != v {
        put(t, k, (!v.is_empty()).then(|| Value::from(v)));
    }
}

fn put_number(t: &mut dyn TableLike, k: &str, v: Option<u64>) {
    let v = v.map(|v| i64::try_from(v).unwrap_or(i64::MAX));
    if live(t, k).and_then(Item::as_integer) != v {
        put(t, k, v.map(Value::from));
    }
}

/// Set a yes or no. One that is the default goes, unless a comment stands on its line.
fn put_flag(t: &mut dyn TableLike, k: &str, v: bool, default: bool) {
    let commented = live(t, k).and_then(Item::as_value).is_some_and(|v| !beside(v).is_empty());
    if live(t, k).and_then(Item::as_bool).unwrap_or(default) != v {
        put(t, k, (v != default || commented).then(|| Value::from(v)));
    }
}

fn put_env(t: &mut dyn TableLike, env: &BTreeMap<String, String>) -> Result<()> {
    if env.keys().any(|k| k.is_empty() || k.contains(|c: char| c.is_whitespace() || c == '=' || c.is_control())) {
        bail!("A variable name has no spaces or =.");
    }
    // Changed one by one, so that their comments and layout stay.
    with_table(t, "env", |old| {
        for k in names(old).iter().filter(|k| !env.contains_key(*k)) {
            clear(old, k);
        }
        for (k, v) in env {
            if text_at(old, k) != Some(v) {
                put(old, k, Some(Value::from(v.as_str())));
            }
        }
    });
    Ok(())
}

/// Change the table `key` of a service with `f`, or make it. One left empty goes.
fn with_table(t: &mut dyn TableLike, key: &str, f: impl FnOnce(&mut dyn TableLike)) {
    let empty = |i: &Item| i.as_table_like().is_some_and(|t| t.is_empty());
    match live_mut(t, key).filter(|i| i.is_table_like()) {
        Some(item) => {
            let was = item.clone();
            tidied(item, f);
            if empty(item) && !empty(&was) {
                *item = was;
                clear(t, key);
            }
        }
        None => {
            let mut new = toml_edit::value(InlineTable::new());
            tidied(&mut new, f);
            if !empty(&new) {
                put(t, key, new.into_value().ok());
            }
        }
    }
}

/// A `ready` check on the old port follows the new one.
fn move_ready(t: &mut dyn TableLike, from: u16, to: u16, notes: &mut Vec<String>) {
    with_table(t, "ready", |ready| {
        if let Some(url) = text_at(ready, "http")
            && let Ok((host, port, path)) = parse_http_url(url)
            && port == from
        {
            let host = if host.contains(':') { format!("[{host}]") } else { host };
            let url = format!("http://{host}:{to}{path}");
            notes.push(format!("ready.http is now {url}"));
            put(ready, "http", Some(Value::from(url)));
        }
        if live(ready, "port").and_then(Item::as_integer) == Some(i64::from(from)) {
            put(ready, "port", Some(Value::from(i64::from(to))));
            notes.push(format!("ready.port is now {to}"));
        }
    });
}

fn put_ready(t: &mut dyn TableLike, on: &ReadyOn) -> Result<()> {
    let (key, value) = match on {
        ReadyOn::Port => ("port", None),
        ReadyOn::Http(url) if url.trim().is_empty() => bail!("Enter the page to load."),
        ReadyOn::Http(url) => {
            if parse_http_url(url.trim()).is_err() {
                bail!("Enter a page that starts with http://, like http://localhost:3000/health.");
            }
            ("http", Some(url.trim().to_string()))
        }
        ReadyOn::Log(text) if text.trim().is_empty() => bail!("Enter the text to look for in the log."),
        ReadyOn::Log(text) => {
            let re = as_regex(text.trim());
            if regex::Regex::new(&re).is_err() {
                bail!("{} is not a regular expression.", text.trim());
            }
            ("log", Some(re))
        }
    };
    let now = |ready: Option<&dyn TableLike>| {
        let has = |k| ready.is_some_and(|r| live(r, k).is_some());
        if has("log") { "log" } else if has("http") { "http" } else { "port" }
    };
    let was = now(live(t, "ready").and_then(Item::as_table_like));
    with_table(t, "ready", |ready| {
        // Another kind of check takes the place of what was there; the same kind only
        // gets its new value.
        if was != key {
            for k in ["port", "http", "log"] {
                if k != key {
                    clear(ready, k);
                }
            }
        }
        if let Some(v) = value {
            put_text(ready, key, &v);
        }
    });
    Ok(())
}

/// `text` with the changes of `p` to service `name`, which `text` defines. Returns notes
/// on what else changed.
fn patch_service(text: &str, name: &str, place: &Place, p: &ServicePatch) -> Result<(String, Vec<String>)> {
    let mut doc = parse(text)?;
    let item = doc
        .get_mut("services")
        .and_then(Item::as_table_like_mut)
        .and_then(|s| s.get_mut(name))
        .filter(|s| s.is_table_like())
        .ok_or_else(|| anyhow!("service '{name}' is not in this file"))?;
    let notes = tidied(item, |t| patch_table(t, name, place, p))?;
    Ok((doc.to_string(), notes))
}

fn patch_table(t: &mut dyn TableLike, name: &str, place: &Place, p: &ServicePatch) -> Result<Vec<String>> {
    let mut notes = Vec::new();
    let kind = match text_at(t, "type") {
        Some("docker") => Kind::Docker,
        Some("compose") => Kind::Compose,
        _ => Kind::Process,
    };
    let odd = match kind {
        Kind::Process => p.container.is_some() || p.file.is_some() || p.service.is_some(),
        Kind::Docker => p.cmd.is_some() || p.dir.is_some() || p.env.is_some() || p.file.is_some() || p.service.is_some(),
        Kind::Compose => p.cmd.is_some() || p.dir.is_some() || p.env.is_some() || p.container.is_some(),
    };
    if odd {
        bail!("'{name}' is another type of service now");
    }

    if let Some(dir) = p.dir.as_deref().map(unslashed) {
        let to = resolve_path(&place.base, dir);
        if dir.is_empty() {
            put_text(t, "dir", "");
        } else if !to.is_dir() {
            bail!("There is no folder {dir}.");
        } else if resolve_path(&place.base, text_at(t, "dir").unwrap_or("")) != to {
            put_text(t, "dir", &place.written(&to));
        }
    }
    if let Some(cmd) = p.cmd.as_deref() {
        put_text(t, "cmd", cmd.trim());
    }
    if let Some(container) = p.container.as_deref().map(str::trim) {
        if container.is_empty() {
            bail!("Enter the container to run.");
        }
        put_text(t, "container", container);
    }
    if p.file.is_some() || p.service.is_some() {
        put_compose(t, place, p)?;
    }
    if kind == Kind::Process && text_at(t, "cmd").is_none_or(|c| c.trim().is_empty()) {
        bail!("Enter the command to run.");
    }
    if let Some(port) = p.port {
        if port == Some(0) {
            bail!("Use a port from 1 to 65535, or leave it empty.");
        }
        let was = live(t, "port").and_then(Item::as_integer).and_then(|p| u16::try_from(p).ok());
        put_number(t, "port", port.map(u64::from));
        if let (Some(from), Some(to)) = (was, port)
            && from != to
            && p.exact_ready.is_none()
        {
            move_ready(t, from, to, &mut notes);
        }
    }
    if let Some(needs) = &p.needs {
        put_list(t, "needs", needs);
    }
    if let Some(env) = &p.env {
        put_env(t, env)?;
    }
    if let Some(on) = &p.ready {
        put_ready(t, on)?;
    }
    if let Some(s) = p.ready_timeout {
        with_table(t, "ready", |ready| put_number(ready, "timeout", s));
    }
    if let Some(r) = &p.exact_ready {
        with_table(t, "ready", |ready| {
            put_number(ready, "port", r.port.map(u64::from));
            put_text(ready, "http", r.http.as_deref().unwrap_or(""));
            put_text(ready, "log", r.log.as_deref().unwrap_or(""));
            put_number(ready, "timeout", r.timeout);
        });
    }
    if let Some(s) = p.stop_timeout {
        put_number(t, "stop_timeout", s);
    }
    if let Some(on) = p.keep_alive {
        put_flag(t, "keep_alive", on, false);
    }
    if let Some(on) = p.ai {
        put_flag(t, "ai", on, true);
    }
    Ok(notes)
}

/// Set the Compose file and the service in it, once the file is there and defines it.
fn put_compose(t: &mut dyn TableLike, place: &Place, p: &ServicePatch) -> Result<()> {
    // A path in `file` starts from `dir`, when there is one.
    let dir = text_at(t, "dir").map(str::to_string);
    let at = resolve_path(&place.base, dir.as_deref().unwrap_or(""));
    let now = resolve_path(&at, text_at(t, "file").unwrap_or(""));
    let typed = p.file.as_deref().map(unslashed);
    if typed == Some("") {
        bail!("Enter the Compose file.");
    }
    let file = typed.map_or_else(|| now.clone(), |f| resolve_path(&at, f));
    let shown = typed.map_or_else(|| tilde(&now), str::to_string);
    let service = p.service.as_deref().map(str::trim).or_else(|| text_at(t, "service")).unwrap_or("").to_string();
    if service.is_empty() {
        bail!("Enter the service in the Compose file.");
    }
    if !file.is_file() {
        bail!("There is no file {shown}.");
    }
    let defined = services_in(&file).map_err(|e| anyhow!("{shown}: {e}."))?;
    if defined.is_some_and(|names| !names.contains(&service)) {
        bail!("{shown} has no service called {service}.");
    }
    if file != now {
        put_text(t, "file", &if dir.is_none() { place.written(&file) } else { tilde(&file) });
    }
    put_text(t, "service", &service);
    Ok(())
}

fn known<'a>(cfg: &'a Config, name: &str) -> Result<&'a Service> {
    cfg.services.get(name).ok_or_else(|| anyhow!("unknown service '{name}'"))
}

/// Change service `name` in the file that defines it.
pub fn edit_service(main: &Path, name: &str, p: &ServicePatch) -> Result<Edited> {
    let mut change = Change::begin(main)?;
    let cfg = loaded(&change)?;
    let svc = known(&cfg, name)?;
    // What a service had before may be put back, whoever uses the port now.
    if let Some(Some(port)) = p.port
        && svc.port != Some(port)
        && p.exact_ready.is_none()
    {
        free_port(&cfg, name, port)?;
    }
    let mut notes = Vec::new();
    change.edit(&svc.source, |text| {
        let (text, n) = patch_service(text, name, &Place::of(main, svc), p)?;
        notes = n;
        Ok(text)
    })?;
    Ok(Edited { notes, ..change.commit()? })
}

/// A service written in the app: its settings by the names of [`ServicePatch`], and the
/// groups it joins.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NewService {
    pub name: String,
    pub fields: ServicePatch,
    #[serde(default)]
    pub groups: Vec<String>,
}

/// Add a process service at the end of the main config, which is made if there is none.
pub fn add_service(main: &Path, new: &NewService) -> Result<Edited> {
    let name = new.name.trim();
    let mut change = Change::begin(main)?;
    let cfg = loaded(&change)?;
    if name.is_empty() {
        bail!("Give it a name.");
    }
    free_name(&cfg, name)?;
    if let Some(Some(port)) = new.fields.port {
        free_port(&cfg, name, port)?;
    }
    let text = change.text(main)?.unwrap_or_else(|| HEADER.into());
    let text = append(Some(&text), &format!("[services.{}]\n", key(name)));
    change.set(main, patch_service(&text, name, &Place::new(main, main), &new.fields)?.0)?;
    for g in &new.groups {
        let file = cfg.group_sources.get(g).ok_or_else(|| anyhow!("unknown group '{g}'"))?;
        let members: Vec<String> = cfg.groups[g].iter().cloned().chain([name.to_string()]).collect();
        change.edit(file, |text| set_group(text, g, &members))?;
    }
    change.commit()
}

/// Rename a service wherever the config names it.
pub fn rename_service(main: &Path, old: &str, new: &str) -> Result<Edited> {
    let mut change = Change::begin(main)?;
    let cfg = loaded(&change)?;
    let source = &known(&cfg, old)?.source;
    if new.is_empty() {
        bail!("Give it a name.");
    }
    free_name(&cfg, new)?;
    change.edit(source, |text| rename_key(text, "services", old, new))?;
    for file in &cfg.files {
        change.edit(file, |text| replace_name(text, old, Some(new)))?;
    }
    change.commit()
}

/// Remove a service from the file that defines it, and from every group and `needs`.
/// A group left without services goes too.
pub fn remove_service(main: &Path, name: &str) -> Result<Edited> {
    let mut change = Change::begin(main)?;
    let cfg = loaded(&change)?;
    let source = &known(&cfg, name)?.source;
    change.edit(source, |text| cut_service(text, name))?;
    for file in &cfg.files {
        change.edit(file, |text| replace_name(text, name, None))?;
    }
    change.commit()
}

/// `text` without the table of service `name` and the comment right above it.
fn cut_service(text: &str, name: &str) -> Result<String> {
    let mut doc = parse(text)?;
    if !take_out(&mut doc, "services", name) {
        bail!("service '{name}' is not in this file");
    }
    let out = doc.to_string();
    Ok(if text.starts_with('\n') { out } else { out.trim_start_matches('\n').to_string() })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn patch(json: serde_json::Value) -> ServicePatch {
        serde_json::from_value(json).unwrap()
    }

    /// `text` with `json` applied to service `web`, as the main config of a folder that
    /// has the folders `web` and `api`.
    fn web(text: &str, json: serde_json::Value) -> Result<(String, Vec<String>)> {
        let base = std::env::temp_dir().join("pk-patch-text").canonicalize().unwrap_or_else(|_| {
            let d = std::env::temp_dir().join("pk-patch-text");
            std::fs::create_dir_all(d.join("web")).unwrap();
            std::fs::create_dir_all(d.join("api")).unwrap();
            d.canonicalize().unwrap()
        });
        patch_service(text, "web", &Place { base, main: false }, &patch(json))
    }

    #[test]
    fn fields_change_in_place_and_drop_answered_guesses() {
        use serde_json::json;
        let text = "# the shop\n[services.web]\ndir = \"web\"\ncmd = \"npm run dev\"  # check: no lockfile found, so npm\nport = 5173          # check: Vite's default port\nready = { http = \"http://localhost:5173/\", timeout = 120 }\nkeep_alive = true # mine\n";
        let (t, notes) = web(text, json!({ "cmd": " pnpm dev ", "port": 5180, "env": { "A": "1" } })).unwrap();
        assert_eq!(
            t,
            "# the shop\n[services.web]\ndir = \"web\"\ncmd = \"pnpm dev\"\nport = 5180\nready = { http = \"http://localhost:5180/\", timeout = 120 }\nkeep_alive = true # mine\nenv = { A = \"1\" }\n"
        );
        assert_eq!(notes, ["ready.http is now http://localhost:5180/"]);
        // What is the same keeps its comment; what is cleared goes.
        let (t, _) = web(text, json!({ "cmd": "npm run dev", "dir": "", "port": 5173 })).unwrap();
        assert!(t.contains("cmd = \"npm run dev\"  # check: no lockfile") && !t.contains("dir ="), "{t}");
        let (t, _) = web(text, json!({ "port": null })).unwrap();
        assert!(!t.contains("port = ") && t.contains("5173/"), "{t}");
        // Yes and no: the default is left out, but not a line with a comment.
        let (t, _) = web(text, json!({ "keep_alive": false, "ai": false, "stop_timeout": 20 })).unwrap();
        assert!(t.contains("keep_alive = false # mine\n") && t.ends_with("stop_timeout = 20\nai = false\n"), "{t}");
        let (t, _) = web(&t, json!({ "ai": true, "stop_timeout": null })).unwrap();
        assert!(!t.contains("ai =") && !t.contains("stop_timeout"), "{t}");
        // A service written as an inline table, and one that is not there.
        let (t, _) = web("[services]\nweb = { cmd = \"a\" }\n", json!({ "cmd": "b", "needs": ["api"] })).unwrap();
        assert_eq!(t, "[services]\nweb = { cmd = \"b\", needs = [\"api\"] }\n");
        assert!(web("[services.api]\ncmd = \"x\"\n", json!({ "cmd": "b" })).is_err());
    }

    #[test]
    fn env_tables_change_key_by_key_and_keep_their_comments() {
        use serde_json::json;
        let text = "[services.web]\ncmd = \"x\"\n\n# env for web\n[services.web.env]\n# the mode\nMODE = \"dev\" # keep\nOLD = \"1\"\n";
        let (t, _) = web(text, json!({ "env": { "MODE": "prod", "NEW": "2" } })).unwrap();
        assert_eq!(t, "[services.web]\ncmd = \"x\"\n\n# env for web\n[services.web.env]\n# the mode\nMODE = \"prod\" # keep\nNEW = \"2\"\n");
        let text = "[services.web]\ncmd = \"x\"\nenv = { A = \"1\", B = \"2\" }  # mine\n";
        let (t, _) = web(text, json!({ "env": { "A": "1", "B": "3" } })).unwrap();
        assert_eq!(t, "[services.web]\ncmd = \"x\"\nenv = { A = \"1\", B = \"3\" }  # mine\n");
        let (t, _) = web(text, json!({ "env": { "A": "1", "B": "2", "C": "3" } })).unwrap();
        assert_eq!(t, "[services.web]\ncmd = \"x\"\nenv = { A = \"1\", B = \"2\", C = \"3\" }  # mine\n");
        let (t, _) = web(text, json!({ "env": { "A": "1" } })).unwrap();
        assert_eq!(t, "[services.web]\ncmd = \"x\"\nenv = { A = \"1\" }  # mine\n");
        assert_eq!(web(text, json!({ "env": {} })).unwrap().0, text.replace("env", "# was: env"));
        let text = "[services.web]\ncmd = \"x\"\nenv = { A = \"1\" }\n";
        assert_eq!(web(text, json!({ "env": {} })).unwrap().0, "[services.web]\ncmd = \"x\"\n");
        for bad in ["A B", "A=B", ""] {
            assert!(web(text, json!({ "env": { bad: "1" } })).unwrap_err().to_string().contains("no spaces or ="), "{bad}");
        }
    }

    #[test]
    fn a_cleared_value_keeps_its_comments_and_comes_back_with_them() {
        use serde_json::json;
        let text = "[services.web]\ncmd = \"x\"\n# the proxy expects this one\nport = 3000 # fixed\n# cmd = \"y\"\nkeep_alive = true\n\
                    needs = [\"db\"] # or it stops\nready = { http = \"http://localhost:3000/up\" } # slow\nstop_timeout = 9\n\n\
                    [services.web.env]\n# for the tests\nA = \"1\"\nB = \"2\"\n\n[services.api]\ncmd = \"z\"\n";
        // What clears it, where its line starts, and what sets it again.
        for (off, was, on) in [
            (json!({ "port": null }), "port = 3000", json!({ "port": 3000 })),
            (json!({ "keep_alive": false }), "keep_alive", json!({ "keep_alive": true })),
            (json!({ "needs": [] }), "needs", json!({ "needs": ["db"] })),
            (json!({ "env": { "B": "2" } }), "A = ", json!({ "env": { "A": "1", "B": "2" } })),
        ] {
            let (t, _) = web(text, off).unwrap();
            assert_eq!(t, text.replace(was, &format!("# was: {was}")));
            assert_eq!(web(&t, on).unwrap().0, text);
        }
        // One goes and another comes back, in one change.
        let (t, _) = web(text, json!({ "env": { "A": "1" } })).unwrap();
        let (t, _) = web(&t.replace("A = \"1\"\n", "A = \"1\"\n# was: B = \"2\" # b\n"), json!({ "env": { "B": "3" } })).unwrap();
        assert_eq!(t, text.replace("A = \"1\"\nB = \"2\"\n", "# was: A = \"1\"\nB = \"3\" # b\n"));
        // Another value has the comments of the one before.
        let (t, _) = web(text, json!({ "port": null })).unwrap();
        assert_eq!(web(&t, json!({ "port": 4000 })).unwrap().0, text.replace("port = 3000", "port = 4000"));
        // Only what is set comes back: not the page to wait for with a time limit.
        let (t, _) = web(text, json!({ "ready": { "on": "port" } })).unwrap();
        assert_eq!(t, text.replace("ready", "# was: ready"));
        assert_eq!(web(&t, json!({ "ready_timeout": 30 })).unwrap().0, text.replace("http = \"http://localhost:3000/up\"", "timeout = 30"));
        // Nobody wrote about this one.
        assert_eq!(web(text, json!({ "stop_timeout": null })).unwrap().0, text.replace("stop_timeout = 9\n", ""));
        // On one line there is nothing to keep in the middle.
        let (t, _) = web(text, json!({ "ready": { "on": "log", "value": "up" } })).unwrap();
        assert_eq!(t, text.replace("http = \"http://localhost:3000/up\"", "log = \"up\""));
        // A table of its own keeps its place too, also when another field changes later.
        let table = "[services.web]\ncmd = \"x\"\nport = 3000\n[services.web.ready] # up\n# the page\nhttp = \"http://localhost:3000/\"\n";
        let (t, _) = web(table, json!({ "ready": { "on": "port" } })).unwrap();
        assert_eq!(t, table.replace("http =", "# was: http ="));
        assert_eq!(web(&t, json!({ "port": 4000 })).unwrap().0, t.replace("port = 3000", "port = 4000"));
        // A list over several lines is left empty in its place.
        let text = "[services.web]\ncmd = \"x\"\nneeds = [\n  \"db\", # main\n] # both\n";
        let (t, _) = web(text, json!({ "needs": [] })).unwrap();
        assert!(t.starts_with("[services.web]\ncmd = \"x\"\nneeds = [") && t.ends_with("] # both\n") && !t.contains("db"), "{t}");
        // So is one with a comment in it that is not about an entry.
        let text = "[services.web]\ncmd = \"x\"\nneeds = [\n  \"db\",\n  # \"queue\", some day\n]\n";
        assert_eq!(web(text, json!({ "needs": [] })).unwrap().0, text.replace("  \"db\",\n", ""));
        // Text over several lines goes on one, which a comment has to be.
        let text = "[services.web]\ncmd = \"x\"\nenv.KEY = \"\"\"\na\n\"b\"\"\"\" # mine\nenv.B = \"1\"\n";
        let (t, _) = web(text, json!({ "env": { "B": "1" } })).unwrap();
        assert_eq!(t, "[services.web]\ncmd = \"x\"\n# was: env.KEY = \"a\\n\\\"b\\\"\" # mine\nenv.B = \"1\"\n");
        assert_eq!(web(&t, json!({ "env": { "KEY": "k", "B": "1" } })).unwrap().0, "[services.web]\ncmd = \"x\"\nenv.KEY = \"k\" # mine\nenv.B = \"1\"\n");
    }

    #[test]
    fn comments_in_braces_stay_by_what_they_are_about() {
        use serde_json::json;
        let off = |t: &str, line: &str| t.replacen(line, &format!("# was: {line}"), 1);
        let edit = |t: &str, p: serde_json::Value| {
            let t = web(t, p).unwrap().0;
            Config::parse_str(&t, Path::new("/tmp")).unwrap_or_else(|e| panic!("{e:#}\n{t}"));
            t
        };
        let head = "[services.web]\ncmd = \"x\"\n";
        // The comment on an entry's line follows the comma.
        let env = format!("{head}env = {{ # all\n  A = \"1\", # mine\n  B = \"2\",\n}} # end\n");
        let a = edit(&env, json!({ "env": { "B": "2" } }));
        assert_eq!(a, off(&env, "A = "));
        let none = edit(&a, json!({ "env": {} }));
        assert_eq!(none, off(&env, "A = ").replace("  B = \"2\",\n", ""));
        assert_eq!(edit(&none, json!({ "env": { "A": "1", "B": "2" } })), env);
        assert_eq!(edit(&env, json!({ "env": { "A": "1" } })), env.replace("  B = \"2\",\n", ""));
        let ready = format!("{head}ready = {{\n  # the slow one\n  log = \"up\", # said by vite\n  timeout = 30, # slow disk\n}}\n");
        let port = edit(&ready, json!({ "ready": { "on": "port" } }));
        assert_eq!(port, off(&ready, "log = "));
        assert_eq!(edit(&port, json!({ "ready": { "on": "log", "value": "up" } })), ready);
        let http = edit(&ready, json!({ "ready": { "on": "http", "value": "http://localhost:1" } }));
        assert_eq!(http, off(&ready, "log = ").replace("disk\n", "disk\n  http = \"http://localhost:1\",\n"));
        // Without a last comma, with the comma first, and with more than one on a line.
        let last = format!("{head}env = {{\n    A = \"1\", # one\n    B = \"2\" # two\n    # more\n}}\n");
        assert_eq!(edit(&last, json!({ "env": { "A": "1" } })), off(&last, "B = "));
        assert_eq!(edit(&last, json!({ "env": { "B": "2" } })), off(&last, "A = "));
        let more = edit(&last, json!({ "env": { "A": "1", "B": "2", "C": "3" } }));
        assert_eq!(more, last.replace("\"2\" # two\n", "\"2\", # two\n    C = \"3\"\n"));
        let first = format!("{head}env = {{\n    A = \"1\" # one\n  , B = \"2\" # two\n}}\n");
        assert_eq!(edit(&first, json!({ "env": { "A": "4", "B": "2" } })), first.replace("\"1\"", "\"4\""));
        let b = edit(&first, json!({ "env": { "B": "2" } }));
        assert_eq!(b, off(&first, "A = ").replace("\"1\" # one\n  , B", "\"1\", # one\n   B"));
        let line = format!("{head}env = {{ A = \"1\", B = \"2\", # both\n  C = \"3\", D = \"4\" }}\n");
        assert_eq!(edit(&line, json!({ "env": { "A": "1", "B": "2", "D": "4" } })), line.replace("C = \"3\", ", ""));
        let a = edit(&line, json!({ "env": { "A": "1", "C": "3", "D": "4" } }));
        assert_eq!(a, line.replace(" B = ", "\n  # was: B = "));
        // A guess that is answered goes, and a new entry gets a line.
        let service = "[services]\nweb = { # mine\n  cmd = \"x\", port = 3000, # check: from the folder's name\n  ready.log = \"up\", # said by vite\n}\n";
        let t = edit(service, json!({ "port": 4000, "ready": { "on": "port" }, "ai": false }));
        assert_eq!(t, "[services]\nweb = { # mine\n  cmd = \"x\", port = 4000,\n  # was: ready.log = \"up\", # said by vite\n  ai = false,\n}\n");
        assert_eq!(edit(&t, json!({ "port": 4000, "ready": { "on": "log", "value": "up" }, "ai": true })), service.replace("3000, # check: from the folder's name", "4000,"));
        // On one line, what was there stays as it is spaced.
        for (line, new) in [("{cmd=\"x\",port=1}", ", ai = false}"), ("{ cmd = \"x\", ready.log = \"up\" }", ", ai = false }"), ("{ cmd = \"x\", }", ", ai = false, }")] {
            let t = edit(&format!("[services]\nweb = {line} # w\n"), json!({ "ai": false }));
            assert_eq!(t, format!("[services]\nweb = {}{new} # w\n", line.trim_end_matches([' ', ',', '}'])));
        }
        // What goes takes its own comment along, and leaves those of the others.
        let all = "services = {\n  # all of them\n\n  # the site\n  web = { cmd = \"x\" }, # w\n  # the data\n  db = { cmd = \"d\", needs = [\"web\"] }, # d\n}\n";
        assert_eq!(cut_service(all, "web").unwrap(), all.replace("  # the site\n  web = { cmd = \"x\" }, # w\n", ""));
        assert_eq!(cut_service(all, "db").unwrap(), all.replace("  # the data\n  db = { cmd = \"d\", needs = [\"web\"] }, # d\n", ""));
        let none = cut_service(&cut_service(all, "db").unwrap(), "web").unwrap();
        assert_eq!(none, "services = {\n  # all of them\n}\n");
        assert_eq!(rename_key(all, "services", "web", "site").unwrap(), all.replace("  web", "  site"));
        for (comma, end) in [("", " }"), (",", " }"), ("", "\n}")] {
            let tight = format!("services = {{\n  web = {{ cmd = \"x\" }}, # w\n  # for the tests\n\n  db = {{ cmd = \"d\" }}{comma}{end}\n\n[settings]\napi_port = 7000\n");
            let t = cut_service(&tight, "db").unwrap();
            assert_eq!(t, tight.replace(&format!("\n\n  db = {{ cmd = \"d\" }}{comma}{end}"), "\n}").replace("}, # w", &format!("}}{comma} # w")));
            Config::parse_str(&t, Path::new("/tmp")).unwrap();
        }
        let groups = "# file\n\ngroups = {\n  a = [\"web\"], # one\n  b = [\"web\"], # two\n}\n";
        assert_eq!(set_group(groups, "c", &["web".into()]).unwrap(), groups.replace("two\n", "two\n  c = [\"web\"],\n"));
        assert_eq!(crate::config_edit::remove_group(groups, "a").unwrap(), groups.replace("  a = [\"web\"], # one\n", ""));
        let none = replace_name(groups, "web", None).unwrap();
        assert_eq!(none, "# file\n\ngroups = {\n}\n");
        let short = "groups = { a = [\"web\"] }\n";
        assert_eq!(set_group(short, "b", &["web".into()]).unwrap(), "groups = { a = [\"web\"], b = [\"web\"] }\n");
        assert_eq!(replace_name(short, "web", None).unwrap(), "");
    }

    #[test]
    fn a_line_that_a_cleared_value_left_belongs_to_its_service() {
        use serde_json::json;
        let off = |t: &str, line: &str| t.replacen(line, &format!("# was: {line}"), 1);
        // The lines of the others stay when one service is removed or renamed.
        let dotted = "[services]\nweb.cmd = \"x\"\nweb.port = 3000 # fixed\napi.port = 5000 # for the app\napi.cmd = \"y\"\n";
        let t = off(&off(dotted, "web.port"), "api.port");
        assert_eq!(cut_service(&t, "api").unwrap(), "[services]\nweb.cmd = \"x\"\n# was: web.port = 3000 # fixed\n");
        assert_eq!(cut_service(&t, "web").unwrap(), "[services]\n# was: api.port = 5000 # for the app\napi.cmd = \"y\"\n");
        assert_eq!(rename_key(&t, "services", "web", "site").unwrap(), t.replace("web.", "site."));
        let tables = "[services.web]\ncmd = \"x\"\n# was: port = 3000 # fixed\n[services.api]\ncmd = \"y\"\n";
        assert_eq!(cut_service(tables, "api").unwrap(), tables.replace("[services.api]\ncmd = \"y\"\n", ""));
        assert_eq!(cut_service(tables, "web").unwrap(), "[services.api]\ncmd = \"y\"\n");
        // The last variable goes and comes back, with a header or without.
        let one = "[services.web]\ncmd = \"x\"\nenv.KEY = \"a\" # mine\n";
        let (t, _) = web(one, json!({ "env": {} })).unwrap();
        assert_eq!(t, off(one, "env.KEY"));
        assert_eq!(web(&t, json!({ "env": { "KEY": "a" } })).unwrap().0, one);
        let table = "[services.web]\ncmd = \"x\"\n\n[services.web.env]\nA = \"1\" # mine\nB = \"2\"\n\n[services.api]\ncmd = \"y\"\n";
        let (t, _) = web(table, json!({ "env": { "B": "2" } })).unwrap();
        let (t, _) = web(&t, json!({ "env": {} })).unwrap();
        assert_eq!(t, off(table, "A = ").replace("B = \"2\"\n", ""));
        assert_eq!(web(&t, json!({ "env": { "A": "1", "B": "2" } })).unwrap().0, table);
        // What is set together with it is in force.
        let slow = "[services.web]\ncmd = \"x\"\nready = { log = \"up\" } # slow\n";
        let (t, _) = web(slow, json!({ "ready": { "on": "port" }, "ready_timeout": 30 })).unwrap();
        assert_eq!(t, slow.replace("log = \"up\"", "timeout = 30"));
        // Not everything that begins like one is one.
        for text in [
            "cmd = \"\"\"\n# was: port = 1\nnpm run dev\"\"\"\n",
            "cmd = \"x\"\nneeds = [\n  # was: port = 1\n  \"db\",\n]\n",
            "cmd = \"x\" # was: port = 1\n",
            "cmd = \"x\"\n# was: port = 1, and before that 2\n",
            "cmd = \"x\"\n# was: [services.old]\n",
        ] {
            let text = format!("[services.web]\n{text}ai = false\n");
            assert_eq!(web(&text, json!({ "port": 2 })).unwrap().0, format!("{text}port = 2\n"));
        }
        // Neither is one of a service that is gone: its name is free.
        let gone = "[services]\n# was: web.port = 3000 # fixed\napi.cmd = \"y\"\n";
        assert_eq!(rename_key(gone, "services", "api", "web").unwrap(), gone.replace("api", "web"));
        let list = "# mine\n\n# was: include = [\"a.toml\"]\n[services.web]\ncmd = \"x\"\n";
        let t = crate::config_edit::add_include(list, "b.toml").unwrap();
        assert_eq!(t, list.replace("# mine\n\n", "# mine\n\ninclude = [\"b.toml\"]\n\n"));
        let again = "[services.web]\ncmd = \"x\"\n# was: port = 1 # old\nport = 2\n";
        assert_eq!(web(again, json!({ "port": 3 })).unwrap().0, again.replace("port = 2", "port = 3"));
    }

    #[test]
    fn what_the_user_commented_out_stays() {
        use serde_json::json;
        let old = "\n#[services.old]\n#cmd = \"y\"\n#port = 4000\n";
        let text = format!("[services.web]\ncmd = \"x\"\n#dir = \"~/a\"\n{old}\n# The api. Before:\n#port = 5000\n[services.api]\ncmd = \"z\"\n");
        for (key, value) in [("port", json!(4000)), ("dir", json!("/"))] {
            let (t, _) = web(&text, json!({ key: value })).unwrap();
            assert_eq!(t, text.replacen("\"x\"\n", &format!("\"x\"\n{key} = {value}\n"), 1));
        }
        assert_eq!(cut_service(&text, "web").unwrap(), text.replacen("[services.web]\ncmd = \"x\"\n", "", 1));
        // Lines that the app left of a service go with it, but no others.
        let own = text.replacen("\"x\"\n", "\"x\"\n# for the proxy\n# was: port = 1 # fixed\n", 1);
        assert_eq!(cut_service(&own, "web").unwrap(), cut_service(&text, "web").unwrap());
    }

    #[test]
    fn a_start_waits_for_one_thing_picked_in_the_app() {
        use serde_json::json;
        let text = "[services.web]\ncmd = \"x\"\nport = 3000\n";
        let (t, _) = web(text, json!({ "ready": { "on": "http", "value": "http://localhost:3000/health" }, "ready_timeout": 90 })).unwrap();
        assert!(t.ends_with("ready = { http = \"http://localhost:3000/health\", timeout = 90 }\n"), "{t}");
        // Text is looked for as it is typed, and a regular expression between slashes.
        let (t, _) = web(&t, json!({ "ready": { "on": "log", "value": "ready (in 3 ms)." } })).unwrap();
        assert!(t.ends_with("ready = { timeout = 90, log = 'ready \\(in 3 ms\\)\\.' }\n"), "{t}");
        let (t, _) = web(&t, json!({ "ready": { "on": "log", "value": "/ready in \\d+/" }, "ready_timeout": null })).unwrap();
        assert!(t.ends_with("ready = { log = 'ready in \\d+' }\n"), "{t}");
        assert_eq!(web(&t, json!({ "ready": { "on": "port" } })).unwrap().0, text);
        // The same kind of check keeps what else the config asks for.
        let both = "[services.web]\ncmd = \"x\"\nready = { port = 9, log = \"up\" }\n";
        assert!(web(both, json!({ "ready": { "on": "log", "value": "on" } })).unwrap().0.ends_with("{ port = 9, log = \"on\" }\n"));
        for (bad, why) in [
            (json!({ "on": "http", "value": " " }), "Enter the page"),
            (json!({ "on": "http", "value": "localhost:3000" }), "starts with http://"),
            (json!({ "on": "log", "value": "" }), "Enter the text"),
            (json!({ "on": "log", "value": "/(/" }), "not a regular expression"),
        ] {
            let e = web(text, json!({ "ready": bad })).unwrap_err().to_string();
            assert!(e.contains(why), "{e}");
        }
        let shown = |re: &str| match ReadyOn::of(&Ready { log: Some(re.into()), ..Default::default() }) {
            ReadyOn::Log(t) => t,
            other => panic!("{other:?}"),
        };
        for (re, text) in [("ready-to-go", "ready-to-go"), (r"up \(ok\)\.", "up (ok)."), (r"\d+ ms", r"/\d+ ms/"), ("a|b", "/a|b/"), ("/a/", "//a//")] {
            assert_eq!(shown(re), text);
            assert!(regex::Regex::new(&as_regex(text)).is_ok());
        }
        assert_eq!(as_regex("up (ok)."), r"up \(ok\)\.");
        assert_eq!(as_regex("//a//"), "/a/");
    }

    /// A folder with a main config that includes one project's file.
    struct Files(PathBuf);

    impl Files {
        fn new(name: &str, main: &str, project: &str) -> Files {
            let dir = std::env::temp_dir().join(format!("pk-svc-{name}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(dir.join("shop/web")).unwrap();
            let dir = dir.canonicalize().unwrap();
            std::fs::write(dir.join("config.toml"), main).unwrap();
            std::fs::write(dir.join("shop/portkeep.toml"), project).unwrap();
            Files(dir)
        }

        fn main(&self) -> PathBuf {
            self.0.join("config.toml")
        }

        fn read(&self, file: &str) -> String {
            std::fs::read_to_string(self.0.join(file)).unwrap()
        }
    }

    impl Drop for Files {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    const MAIN: &str = "# My config.\n\ninclude = [\"shop/portkeep.toml\"]\n\n[services.db]\ntype = \"docker\"\ncontainer = \"pg\"\nport = 5432\n\n[groups]\nall = [\"api\", \"db\"]\n";
    const SHOP: &str = "# The shop.\n\n# the api\n[services.api]\ndir = \"web\"\ncmd = \"serve\"\nport = 8000\nneeds = [\"db\"]\n\n# the site\n[services.web]\ncmd = \"npm run dev\"\nneeds = [\"api\", \"db\"]\n\n[groups]\nshop = [\"web\", \"api\"]\n";

    #[test]
    fn a_rename_follows_the_name_through_every_file() {
        let f = Files::new("rename", MAIN, SHOP);
        let done = rename_service(&f.main(), "api", "shop-api").unwrap();
        assert_eq!(f.read("shop/portkeep.toml"), SHOP.replace("[services.api]", "[services.shop-api]").replace("\"api\"", "\"shop-api\""));
        assert_eq!(f.read("config.toml"), MAIN.replace("\"api\"", "\"shop-api\""));
        assert_eq!(done.config.services["web"].needs, ["shop-api", "db"]);
        for (to, why) in [("db", "Another service is called db."), ("shop", "Another group is called shop."), ("a b", "letters, digits"), ("", "Give it a name.")] {
            let e = rename_service(&f.main(), "web", to).unwrap_err().to_string();
            assert!(e.contains(why), "{e}");
        }
        // Back again: the same files as before, to the byte. A name with a dot is quoted.
        rename_service(&f.main(), "shop-api", "api").unwrap();
        assert_eq!((f.read("config.toml").as_str(), f.read("shop/portkeep.toml").as_str()), (MAIN, SHOP));
        rename_service(&f.main(), "api", "api.v2").unwrap();
        assert!(f.read("shop/portkeep.toml").contains("[services.\"api.v2\"]\ndir"));
    }

    #[test]
    fn a_removed_service_leaves_nothing_behind_and_comes_back_on_undo() {
        let f = Files::new("remove", MAIN, SHOP);
        let done = remove_service(&f.main(), "api").unwrap();
        // The file's own comment stays, the service's goes with it.
        assert_eq!(
            f.read("shop/portkeep.toml"),
            "# The shop.\n\n# the site\n[services.web]\ncmd = \"npm run dev\"\nneeds = [\"db\"]\n\n[groups]\nshop = [\"web\"]\n"
        );
        assert_eq!(f.read("config.toml"), MAIN.replace("\"api\", ", ""));
        crate::config_edit::undo(&f.main(), &done.written).unwrap();
        assert_eq!((f.read("config.toml").as_str(), f.read("shop/portkeep.toml").as_str()), (MAIN, SHOP));

        // The last one of a group takes the group with it.
        let one = Files::new("last", "# Mine.\n\n[services.a]\ncmd = \"x\"\n\n[services.a.env]\nA = \"1\"\n\n[groups]\ng = [\"a\"]\n", "");
        assert!(remove_service(&one.main(), "a").unwrap().config.groups.is_empty());
        assert_eq!(one.read("config.toml"), "# Mine.\n");
        assert_eq!(cut_service("[services.a]\ncmd = \"x\"\n\n[services.b]\ncmd = \"y\"\n", "a").unwrap(), "[services.b]\ncmd = \"y\"\n");
        assert_eq!(cut_service("[services]\na = { cmd = \"x\" }\nb = { cmd = \"y\" }\n", "a").unwrap(), "[services]\nb = { cmd = \"y\" }\n");
        // However it is written, what is said about the file stays.
        let dotted = "# Mine.\n\n# the site\nservices.a.cmd = \"x\"\nservices.a.port = 1\nservices.b.cmd = \"y\"\n";
        assert_eq!(cut_service(dotted, "a").unwrap(), "# Mine.\n\nservices.b.cmd = \"y\"\n");
        assert_eq!(cut_service(dotted, "b").unwrap(), dotted.replace("services.b.cmd = \"y\"\n", ""));
        let inline = "[services]\n# Mine.\n\n# the site\na = { cmd = \"x\" }\n\n[settings]\napi_port = 1\n";
        assert_eq!(cut_service(inline, "a").unwrap(), "[services]\n# Mine.\n\n[settings]\napi_port = 1\n");
        // A line that was a value of its own goes with it.
        let off = "[services.a]\ncmd = \"x\"\n# for the proxy\n# was: port = 1 # fixed\n\n# b\n[services.b]\ncmd = \"y\"\n";
        assert_eq!(cut_service(off, "a").unwrap(), "# b\n[services.b]\ncmd = \"y\"\n");
        assert_eq!(cut_service(&off[..off.find("\n# b").unwrap()], "a").unwrap(), "");
    }

    #[test]
    fn a_new_service_joins_its_groups_in_their_files() {
        let f = Files::new("new", MAIN, SHOP);
        std::fs::create_dir_all(f.0.join("docs")).unwrap();
        let new = |json| serde_json::from_value::<NewService>(json).unwrap();
        let dir = f.0.join("docs").display().to_string();
        let done = add_service(
            &f.main(),
            &new(serde_json::json!({
                "name": " docs ", "groups": ["shop", "all"],
                "fields": { "cmd": "npm \"x\"", "dir": dir, "port": 7701, "needs": ["db"], "env": { "A": "1" }, "keep_alive": true, "ai": true }
            })),
        )
        .unwrap();
        assert_eq!(
            f.read("config.toml"),
            format!(
                "{}\n[services.docs]\ndir = {}\ncmd = 'npm \"x\"'\nport = 7701\nneeds = [\"db\"]\nenv = {{ A = \"1\" }}\nkeep_alive = true\n",
                MAIN.replace("\"db\"]", "\"db\", \"docs\"]"),
                Value::from(tilde(&f.0.join("docs"))).to_string().trim()
            )
        );
        assert!(f.read("shop/portkeep.toml").ends_with("shop = [\"web\", \"api\", \"docs\"]\n"));
        assert_eq!(done.config.groups["all"], ["api", "db", "docs"]);
        for (json, why) in [
            (serde_json::json!({ "name": "x", "fields": {} }), "Enter the command"),
            (serde_json::json!({ "name": "db", "fields": { "cmd": "x" } }), "Another service is called db."),
            (serde_json::json!({ "name": "x", "fields": { "cmd": "x", "port": 8000 } }), "api already uses port 8000."),
            (serde_json::json!({ "name": "x", "fields": { "cmd": "x", "dir": "~/no such folder" } }), "There is no folder ~/no such folder."),
            (serde_json::json!({ "name": "x", "fields": { "cmd": "x", "needs": ["nope"] } }), "unknown service 'nope'"),
        ] {
            let e = format!("{:#}", add_service(&f.main(), &new(json)).unwrap_err());
            assert!(e.contains(why), "{e}");
        }
        // The first service makes the config.
        let first = f.0.join("fresh/config.toml");
        add_service(&first, &new(serde_json::json!({ "name": "x", "fields": { "cmd": "x" } }))).unwrap();
        assert_eq!(std::fs::read_to_string(first).unwrap(), format!("{HEADER}\n[services.x]\ncmd = \"x\"\n"));
    }

    #[test]
    fn a_project_keeps_relative_paths_and_a_service_goes_back_to_what_it_was() {
        let f = Files::new("paths", MAIN, SHOP);
        std::fs::create_dir_all(f.0.join("shop/api")).unwrap();
        std::fs::write(f.0.join("shop/compose.yaml"), "services:\n  db:\n    image: postgres\n").unwrap();
        let cfg = Config::load(&f.main()).unwrap();
        let was = cfg.services["api"].clone();
        let shown = view_service(&cfg, &was);
        assert_eq!((shown.dir, shown.source), (tilde(&f.0.join("shop/web")), tilde(&f.0.join("shop/portkeep.toml"))));
        assert_eq!(view_service(&cfg, &cfg.services["web"]).dir, tilde(&f.0.join("shop")));
        let edit = |name: &str, json| edit_service(&f.main(), name, &patch(json));
        let dir = |d: &str| f.0.join(d).display().to_string();

        // The folder it has already is no change; another one in the project is relative.
        edit("api", serde_json::json!({ "dir": dir("shop/web/") })).unwrap();
        assert_eq!(f.read("shop/portkeep.toml"), SHOP);
        let now = edit("api", serde_json::json!({ "dir": dir("shop/api"), "cmd": "run", "port": 8001, "ready": { "on": "log", "value": "up" } })).unwrap();
        assert!(f.read("shop/portkeep.toml").contains("[services.api]\ndir = \"api\"\ncmd = \"run\"\nport = 8001\n"));
        assert!(!now.config.services["api"].starts_like(&was));
        let back = edit_service(&f.main(), "api", &ServicePatch::back_to(&was)).unwrap();
        assert!(back.config.services["api"].starts_like(&was));
        assert_eq!(f.read("shop/portkeep.toml"), SHOP);

        // Outside the project, a path is written from the home folder or in full.
        edit("web", serde_json::json!({ "dir": f.0.display().to_string() })).unwrap();
        assert!(f.read("shop/portkeep.toml").contains(&format!("dir = \"{}\"", tilde(&f.0))));
        // Docker and Compose services take their own fields only.
        assert!(edit("db", serde_json::json!({ "cmd": "x" })).is_err());
        assert!(edit("db", serde_json::json!({ "container": " " })).unwrap_err().to_string().contains("Enter the container"));
        edit("db", serde_json::json!({ "container": "pg17", "port": 5433 })).unwrap();
        assert!(f.read("config.toml").contains("container = \"pg17\"\nport = 5433\n"));
        assert!(edit("db", serde_json::json!({ "port": 8000 })).unwrap_err().to_string().contains("api already uses port 8000."));

        std::fs::write(f.main(), format!("{MAIN}\n[services.pg]\ntype = \"compose\"\nfile = \"shop/compose.yaml\"\nservice = \"db\"\n")).unwrap();
        for (json, why) in [
            (serde_json::json!({ "service": "nope" }), "has no service called nope."),
            (serde_json::json!({ "file": dir("shop/none.yaml") }), "There is no file"),
            (serde_json::json!({ "file": "" }), "Enter the Compose file."),
            (serde_json::json!({ "service": "" }), "Enter the service"),
        ] {
            let e = edit("pg", json).unwrap_err().to_string();
            assert!(e.contains(why), "{e}");
        }
        edit("pg", serde_json::json!({ "file": dir("shop/compose.yaml"), "service": "db" })).unwrap();
        assert!(f.read("config.toml").contains("file = \"shop/compose.yaml\"\n"), "the file it has already is left as written");
    }

    #[test]
    fn an_edit_names_only_known_fields() {
        let p = patch(serde_json::json!({ "port": null }));
        assert_eq!((p.cmd, p.port), (None, Some(None)));
        assert_eq!(patch(serde_json::json!({})).port, None);
        assert!(serde_json::from_str::<ServicePatch>(r#"{"comand": "x"}"#).is_err());
        assert!(serde_json::from_str::<ServicePatch>(r#"{"exact_ready": null}"#).is_err());
    }
}
