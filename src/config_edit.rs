//! Changes to config files, made the way a person would make them: what a change does
//! not touch keeps its comments and layout (toml_edit), the whole config is loaded with
//! the change before anything is written, and changes are written one at a time, across
//! PortKeep processes too (the CLI and a running core).
//!
//! Used by detection and discovery (adding services and includes), by the web UI's
//! group editor, and by its service editor.

use crate::config::{Config, file_key, parse_http_url};
use crate::session::write_atomic;
use anyhow::{Context, Result, anyhow, bail};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard};
use std::time::{Duration, Instant};
use toml_edit::{Array, DocumentMut, InlineTable, Item, Key, Table, TableLike, Value};

/// One change at a time in this process; a lock file in the state folder does the same
/// across processes.
static HERE: Mutex<()> = Mutex::new(());

struct Lock {
    _file: Option<std::fs::File>,
    _here: MutexGuard<'static, ()>,
}

fn lock(main: &Path) -> Result<Lock> {
    let here = HERE.lock().unwrap_or_else(|e| e.into_inner());
    // Tests leave the user's state folder alone.
    let path = if cfg!(test) { None } else { crate::session::state_path(main, "config", "lock") };
    let file = match path {
        Some(p) => lock_file(&p, Duration::from_secs(10))?,
        None => None,
    };
    Ok(Lock { _file: file, _here: here })
}

/// Lock `path`, waiting up to `wait` for another process to let go. `None` when the file
/// cannot be made (no state folder): this process alone is covered then.
fn lock_file(path: &Path, wait: Duration) -> Result<Option<std::fs::File>> {
    let Some(f) = path.parent().and_then(|d| std::fs::create_dir_all(d).ok()).and_then(|_| {
        std::fs::File::options().create(true).truncate(false).write(true).open(path).ok()
    }) else {
        return Ok(None);
    };
    let until = Instant::now() + wait;
    loop {
        match f.try_lock() {
            Ok(()) => return Ok(Some(f)),
            Err(std::fs::TryLockError::WouldBlock) if Instant::now() < until => std::thread::sleep(Duration::from_millis(50)),
            Err(std::fs::TryLockError::WouldBlock) => bail!("another PortKeep is changing the config; try again"),
            Err(std::fs::TryLockError::Error(e)) => return Err(e).context("cannot lock the config"),
        }
    }
}

pub fn read_if_exists(path: &Path) -> Result<Option<String>> {
    match std::fs::read_to_string(path) {
        Ok(t) => Ok(Some(t)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e).with_context(|| format!("cannot read {}", path.display())),
    }
}

struct Pending {
    path: PathBuf,
    key: PathBuf,
    before: Option<String>,
    after: Option<String>,
}

/// A change to the config whose main file is `main`: new texts for some of its files,
/// read and written under the write lock.
pub struct Change {
    main: PathBuf,
    files: Vec<Pending>,
    _lock: Lock,
}

impl Change {
    /// Take the write lock. Read files through the change from here on, so a text is
    /// never older than the lock.
    pub fn begin(main: &Path) -> Result<Change> {
        Ok(Change { main: main.to_path_buf(), files: Vec::new(), _lock: lock(main)? })
    }

    pub fn main(&self) -> &Path {
        &self.main
    }

    fn entry(&mut self, file: &Path) -> Result<&mut Pending> {
        let key = file_key(file);
        let i = match self.files.iter().position(|p| p.key == key) {
            Some(i) => i,
            None => {
                let before = read_if_exists(file)?;
                self.files.push(Pending { path: file.to_path_buf(), key, after: before.clone(), before });
                self.files.len() - 1
            }
        };
        Ok(&mut self.files[i])
    }

    /// The text of `file` with this change so far; `None` if it does not exist.
    pub fn text(&mut self, file: &Path) -> Result<Option<String>> {
        Ok(self.entry(file)?.after.clone())
    }

    pub fn set(&mut self, file: &Path, text: String) -> Result<()> {
        self.entry(file)?.after = Some(text);
        Ok(())
    }

    /// The config as it loads with this change. A main config that does not exist
    /// yet loads as empty.
    pub fn check(&self) -> Result<Config> {
        let mut overlay: Vec<(PathBuf, String)> =
            self.files.iter().filter_map(|p| Some((p.path.clone(), p.after.clone()?))).collect();
        let main_key = file_key(&self.main);
        if !self.main.exists() && !overlay.iter().any(|(p, _)| file_key(p) == main_key) {
            overlay.push((self.main.clone(), String::new()));
        }
        Config::load_with(&self.main, &overlay)
    }

    /// Check the change, then write each changed file, the main config last. If a write
    /// fails, the files already written are put back. Returns the config as it now loads.
    pub fn commit(mut self) -> Result<Config> {
        let after = self.check().context("the config would not load with this change")?;
        let main_key = file_key(&self.main);
        self.files.sort_by_key(|p| p.key == main_key);
        let mut done: Vec<&Pending> = Vec::new();
        for p in &self.files {
            let Some(text) = &p.after else { continue };
            if p.before.as_deref() == Some(text.as_str()) {
                continue;
            }
            if let Err(e) = write_atomic(&p.path, text.as_bytes()) {
                for d in done.iter().rev() {
                    let _ = match &d.before {
                        Some(old) => write_atomic(&d.path, old.as_bytes()),
                        None => std::fs::remove_file(&d.path),
                    };
                }
                return Err(e).with_context(|| format!("cannot write {}", p.path.display()));
            }
            done.push(p);
        }
        Ok(after)
    }
}

/// What a main config that PortKeep makes starts with.
pub const HEADER: &str = "\
# PortKeep's config: one [services.NAME] table per service. The app adds the ones you
# pick. You can write them here too, then select Reload config in Settings.
# \"check:\" marks a guess: confirm it before you rely on it.
";

/// What follows it in one made with no service to add, so that the user can open it.
const EXAMPLE: &str = "\
#
# For example:
#
# [services.web]
# dir = \"~/code/my-app\"
# cmd = \"npm run dev\"
# port = 3000
";

/// Make the main config if there is none yet, so that its folder has it to show.
pub fn create_if_missing(main: &Path) -> Result<()> {
    let mut change = Change::begin(main)?;
    if change.text(main)?.is_none() {
        change.set(main, format!("{HEADER}{EXAMPLE}"))?;
        change.commit()?;
    }
    Ok(())
}

fn parse(text: &str) -> Result<DocumentMut> {
    text.parse().map_err(|e| anyhow!("cannot read it as TOML: {e}"))
}

// ---- includes and new services --------------------------------------------------

/// The `include` entry for a file: `~/...` in the home folder, else its full path.
pub fn include_entry(file: &Path) -> String {
    crate::detect::tilde(file)
}

/// `text` with `entry` added to its top-level `include` list (created if missing),
/// keeping the rest of the file as it was.
pub fn add_include(text: &str, entry: &str) -> Result<String> {
    let mut doc = parse(text)?;
    match doc.get_mut("include") {
        Some(item) => {
            let list = item.as_array_mut().ok_or_else(|| anyhow!("`include` in the config is not a list"))?;
            let last_prefix = list.iter().last().and_then(|v| v.decor().prefix()?.as_str().map(String::from));
            match last_prefix.filter(|p| p.contains('\n')) {
                // One entry per line: add one more line with the same indent.
                Some(prefix) => {
                    let indent = prefix.rsplit('\n').next().unwrap_or("").to_string();
                    // A comment after the last entry stays on that entry's line. Without a
                    // trailing comma, what follows the last entry is that entry's suffix.
                    let mut trailing = list.trailing().as_str().unwrap_or("").to_string();
                    if !list.trailing_comma()
                        && let Some(last) = list.get_mut(list.len() - 1)
                    {
                        let suffix = last.decor().suffix().and_then(|s| s.as_str()).unwrap_or("").to_string();
                        last.decor_mut().set_suffix("");
                        trailing = suffix + &trailing;
                    }
                    let (same_line, after) = trailing.split_once('\n').unwrap_or((&trailing, ""));
                    let same_line = if same_line.trim().is_empty() { "" } else { same_line };
                    let value = Value::from(entry).decorated(format!("{same_line}\n{indent}"), "");
                    list.push_formatted(value);
                    list.set_trailing_comma(true);
                    list.set_trailing(format!("\n{after}"));
                }
                None => list.push(entry),
            }
        }
        None => {
            let mut list = Array::new();
            list.push(entry);
            let mut line = DocumentMut::new();
            line.insert("include", toml_edit::value(list));
            return Ok(insert_after_opening_comment(text, &line.to_string()));
        }
    }
    Ok(doc.to_string())
}

/// `text` with `line` added after the file's opening comment: the comment lines up to
/// its last blank line, which describe the file. Comment lines right above the first
/// table or key belong to it and stay there, below `line`.
fn insert_after_opening_comment(text: &str, line: &str) -> String {
    let (mut at, mut pos) = (0, 0);
    for l in text.split_inclusive('\n') {
        let t = l.trim();
        if t.is_empty() {
            at = pos + l.len();
        } else if !t.starts_with('#') {
            break;
        }
        pos += l.len();
    }
    let (head, rest) = text.split_at(at);
    let gap = if rest.is_empty() { "" } else { "\n" };
    format!("{head}{line}{gap}{rest}")
}

/// `old` with `block` added at its end, after a blank line.
pub fn append(old: Option<&str>, block: &str) -> String {
    let block = block.trim_start_matches('\n');
    match old {
        Some(o) if !o.trim().is_empty() => format!("{}\n\n{block}", o.trim_end_matches('\n')),
        _ => block.to_string(),
    }
}

// ---- groups --------------------------------------------------------------------

fn groups_mut(doc: &mut DocumentMut, create: bool) -> Result<Option<&mut dyn TableLike>> {
    if doc.get("groups").is_none() {
        if !create {
            return Ok(None);
        }
        doc.insert("groups", Item::Table(Table::new()));
    }
    let item = doc.get_mut("groups").expect("just checked");
    item.as_table_like_mut().map(Some).ok_or_else(|| anyhow!("`groups` in this file is not a table"))
}

fn members_value(members: &[String]) -> Value {
    Value::Array(members.iter().map(String::as_str).collect::<Array>())
}

/// `text` with group `name` holding `members`: its list replaced where it is, or the
/// group added at the end of `[groups]` (the table added if missing).
pub fn set_group(text: &str, name: &str, members: &[String]) -> Result<String> {
    let mut doc = parse(text)?;
    let groups = groups_mut(&mut doc, true)?.expect("created");
    let mut value = members_value(members);
    match groups.get_mut(name) {
        Some(item) => {
            if let Some(old) = item.as_value() {
                *value.decor_mut() = old.decor().clone();
            }
            *item = Item::Value(value);
        }
        None => {
            groups.insert(name, Item::Value(value));
        }
    }
    Ok(doc.to_string())
}

/// `text` with group `old` renamed `new`, in the same place and with its comments.
pub fn rename_group(text: &str, old: &str, new: &str) -> Result<String> {
    let mut doc = parse(text)?;
    let missing = || anyhow!("group '{old}' is not in this file");
    let item = doc.get_mut("groups").ok_or_else(missing)?;
    let rekey = |k: &Key| Key::new(new).with_leaf_decor(k.leaf_decor().clone());
    match item {
        Item::Table(t) => {
            let order: Vec<String> = t.iter().map(|(k, _)| if k == old { new.to_string() } else { k.to_string() }).collect();
            let (k, v) = t.remove_entry(old).ok_or_else(missing)?;
            if t.contains_key(new) {
                bail!("there is already a group '{new}'");
            }
            t.insert_formatted(&rekey(&k), v);
            let pos = |k: &Key| order.iter().position(|o| o == k.get()).unwrap_or(usize::MAX);
            t.sort_values_by(|a, _, b, _| pos(a).cmp(&pos(b)));
        }
        Item::Value(Value::InlineTable(t)) => {
            let order: Vec<String> = t.iter().map(|(k, _)| if k == old { new.to_string() } else { k.to_string() }).collect();
            let (k, v) = t.remove_entry(old).ok_or_else(missing)?;
            if t.contains_key(new) {
                bail!("there is already a group '{new}'");
            }
            t.insert_formatted(&rekey(&k), v);
            let pos = |k: &Key| order.iter().position(|o| o == k.get()).unwrap_or(usize::MAX);
            t.sort_values_by(|a, _, b, _| pos(a).cmp(&pos(b)));
        }
        _ => bail!("`groups` in this file is not a table"),
    }
    Ok(doc.to_string())
}

/// `text` without group `name`; an empty `[groups]` table left behind goes too.
pub fn remove_group(text: &str, name: &str) -> Result<String> {
    let mut doc = parse(text)?;
    let groups = groups_mut(&mut doc, false)?.ok_or_else(|| anyhow!("group '{name}' is not in this file"))?;
    groups.remove(name).ok_or_else(|| anyhow!("group '{name}' is not in this file"))?;
    let empty = groups.is_empty();
    let commented = doc.get("groups").and_then(Item::as_table).is_some_and(|t| {
        t.decor().prefix().and_then(|p| p.as_str()).is_some_and(|p| p.contains('#'))
    });
    if empty && !commented {
        doc.remove("groups");
    }
    Ok(doc.to_string())
}

// ---- one service's fields ----------------------------------------------------------

/// The fields of a process service the web UI edits, as written in its file.
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(default)]
pub struct ServiceFields {
    pub cmd: String,
    /// As written: relative to the file's folder, or starting with `~`. Empty: the file's folder.
    pub dir: String,
    pub port: Option<u16>,
    pub env: BTreeMap<String, String>,
}

fn service<'a>(doc: &'a DocumentMut, name: &str) -> Result<&'a dyn TableLike> {
    doc.get("services")
        .and_then(Item::as_table_like)
        .and_then(|s| s.get(name))
        .and_then(Item::as_table_like)
        .ok_or_else(|| anyhow!("service '{name}' is not in this file"))
}

fn service_mut<'a>(doc: &'a mut DocumentMut, name: &str) -> Result<&'a mut dyn TableLike> {
    doc.get_mut("services")
        .and_then(Item::as_table_like_mut)
        .and_then(|s| s.get_mut(name))
        .and_then(Item::as_table_like_mut)
        .ok_or_else(|| anyhow!("service '{name}' is not in this file"))
}

/// What an edit changes: a field left out stays as it is, and `"port": null` removes
/// the port.
#[derive(Debug, Clone, Default, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ServicePatch {
    pub cmd: Option<String>,
    pub dir: Option<String>,
    #[serde(default, deserialize_with = "present")]
    pub port: Option<Option<u16>>,
    pub env: Option<BTreeMap<String, String>>,
}

/// A field that is there, even as `null`: `Some`, its value inside.
fn present<'de, D: serde::Deserializer<'de>, T: serde::Deserialize<'de>>(d: D) -> Result<Option<T>, D::Error> {
    T::deserialize(d).map(Some)
}

fn env_of(item: Option<&Item>) -> BTreeMap<String, String> {
    let Some(t) = item.and_then(Item::as_table_like) else { return BTreeMap::new() };
    t.iter().filter_map(|(k, v)| Some((k.to_string(), v.as_str()?.to_string()))).collect()
}

/// The fields of service `name` as `text` writes them.
pub fn service_fields(text: &str, name: &str) -> Result<ServiceFields> {
    let doc = parse(text)?;
    let t = service(&doc, name)?;
    let s = |k: &str| t.get(k).and_then(Item::as_str).unwrap_or("").to_string();
    Ok(ServiceFields {
        cmd: s("cmd"),
        dir: s("dir"),
        port: t.get("port").and_then(Item::as_integer).and_then(|p| u16::try_from(p).ok()),
        env: env_of(t.get("env")),
    })
}

/// Set `key` to `value` (remove it for `None`), in place: a comment on its line stays,
/// unless it is a `# check:` guess, which the user has now answered.
fn put(t: &mut dyn TableLike, key: &str, value: Option<Value>) {
    match (t.get_mut(key), value) {
        (Some(item), Some(mut v)) => {
            if let Some(old) = item.as_value() {
                let mut decor = old.decor().clone();
                if decor.suffix().and_then(|s| s.as_str()).is_some_and(|s| s.trim_start().starts_with("# check:")) {
                    decor.set_suffix("");
                }
                *v.decor_mut() = decor;
            }
            *item = Item::Value(v);
        }
        (None, Some(v)) => {
            t.insert(key, Item::Value(v));
        }
        (Some(_), None) => {
            t.remove(key);
        }
        (None, None) => {}
    }
}

/// `text` with the edited fields of service `name`; fields that did not change are left
/// as they are. An empty `dir`, no `port` or no `env` removes the key. A `ready` check on
/// the old port follows the new one. Returns notes on what else changed.
pub fn set_service_fields(text: &str, name: &str, f: &ServiceFields) -> Result<(String, Vec<String>)> {
    let mut doc = parse(text)?;
    let old = service_fields(text, name)?;
    let t = service_mut(&mut doc, name)?;
    let mut notes = Vec::new();
    if f.cmd != old.cmd {
        put(t, "cmd", Some(Value::from(f.cmd.as_str())));
    }
    if f.dir != old.dir {
        put(t, "dir", (!f.dir.is_empty()).then(|| Value::from(f.dir.as_str())));
    }
    if f.env != old.env {
        match t.get_mut("env").and_then(Item::as_table_like_mut) {
            // A table already, inline or not: changed key by key, so that its comments
            // and layout stay.
            Some(env) if !f.env.is_empty() => {
                let gone: Vec<String> = env.iter().map(|(k, _)| k.to_string()).filter(|k| !f.env.contains_key(k)).collect();
                for k in gone {
                    env.remove(&k);
                }
                for (k, v) in &f.env {
                    if old.env.get(k) != Some(v) {
                        put(env, k, Some(Value::from(v.as_str())));
                    }
                }
            }
            _ => {
                let value = (!f.env.is_empty()).then(|| {
                    let mut env = InlineTable::new();
                    for (k, v) in &f.env {
                        env.insert(k.as_str(), Value::from(v.as_str()));
                    }
                    env.fmt();
                    Value::InlineTable(env)
                });
                put(t, "env", value);
            }
        }
    }
    if f.port != old.port {
        put(t, "port", f.port.map(|p| Value::from(i64::from(p))));
        if let (Some(from), Some(to)) = (old.port, f.port)
            && let Some(ready) = t.get_mut("ready").and_then(Item::as_table_like_mut)
        {
            if let Some(url) = ready.get("http").and_then(Item::as_str)
                && let Ok((host, port, path)) = parse_http_url(url)
                && port == from
            {
                let host = if host.contains(':') { format!("[{host}]") } else { host };
                let url = format!("http://{host}:{to}{path}");
                notes.push(format!("ready.http is now {url}"));
                put(ready, "http", Some(Value::from(url)));
            }
            if ready.get("port").and_then(Item::as_integer) == Some(i64::from(from)) {
                put(ready, "port", Some(Value::from(i64::from(to))));
                notes.push(format!("ready.port is now {to}"));
            }
        }
    }
    Ok((doc.to_string(), notes))
}

// ---- changes the web UI makes -----------------------------------------------------

fn loaded(change: &Change) -> Result<Config> {
    change.check().map_err(|e| anyhow!("the config has an error; fix it first: {e:#}"))
}

/// Create a group (`old` is `None`), or change one: its members, and its name when
/// `name` differs from `old`. A new group goes in the main config; a group is changed in
/// the file that defines it, and no other file is touched.
pub fn save_group(main: &Path, old: Option<&str>, name: &str, members: &[String]) -> Result<Config> {
    crate::config::check_name(name).with_context(|| format!("group name '{name}'"))?;
    if members.is_empty() {
        bail!("a group needs at least one service");
    }
    let mut change = Change::begin(main)?;
    let cfg = loaded(&change)?;
    if let Some(m) = members.iter().find(|m| !cfg.services.contains_key(*m)) {
        bail!("unknown service '{m}'");
    }
    let taken = |n: &str| cfg.groups.contains_key(n) || cfg.services.contains_key(n);
    match old {
        None => {
            if taken(name) {
                bail!("there is already a service or group named '{name}'");
            }
            let text = change.text(main)?.unwrap_or_default();
            change.set(main, set_group(&text, name, members)?)?;
        }
        Some(old) => {
            let file = cfg.group_sources.get(old).ok_or_else(|| anyhow!("unknown group '{old}'"))?.clone();
            let mut text = change.text(&file)?.ok_or_else(|| anyhow!("{} is gone", file.display()))?;
            if old != name {
                if taken(name) {
                    bail!("there is already a service or group named '{name}'");
                }
                text = rename_group(&text, old, name)?;
            }
            change.set(&file, set_group(&text, name, members)?)?;
        }
    }
    change.commit()
}

/// Delete a group from the file that defines it. Its services stay.
pub fn delete_group(main: &Path, name: &str) -> Result<Config> {
    let mut change = Change::begin(main)?;
    let cfg = loaded(&change)?;
    let file = cfg.group_sources.get(name).ok_or_else(|| anyhow!("unknown group '{name}'"))?.clone();
    let text = change.text(&file)?.ok_or_else(|| anyhow!("{} is gone", file.display()))?;
    change.set(&file, remove_group(&text, name)?)?;
    change.commit()
}

/// A service as the editor shows it.
#[derive(Debug, serde::Serialize)]
pub struct ServiceView {
    pub name: String,
    #[serde(rename = "type")]
    pub kind: crate::config::Kind,
    /// The file that defines it, `~` for the home folder.
    pub file: String,
    /// Where `dir` points, `~` for the home folder.
    pub resolved_dir: String,
    pub fields: ServiceFields,
    /// Only process services are edited here; for the others, why not.
    pub editable: bool,
    pub note: Option<String>,
}

/// What the editor shows for service `name`, read from the file that defines it.
pub fn view_service(main: &Path, name: &str) -> Result<ServiceView> {
    let change = Change::begin(main)?;
    let cfg = loaded(&change)?;
    let svc = cfg.services.get(name).ok_or_else(|| anyhow!("unknown service '{name}'"))?;
    let text = read_if_exists(&svc.source)?.ok_or_else(|| anyhow!("{} is gone", svc.source.display()))?;
    let file = crate::detect::tilde(&svc.source);
    let editable = svc.kind == crate::config::Kind::Process;
    // An included file is somewhere else: say where. The main one opens from Settings.
    let place = if file_key(&svc.source) == file_key(main) { "the config file: open it from Settings" } else { &file };
    let note = (!editable).then(|| format!("Docker and Compose services are edited in {place}."));
    Ok(ServiceView {
        name: name.to_string(),
        kind: svc.kind,
        resolved_dir: crate::detect::tilde(&svc.dir),
        fields: if editable { service_fields(&text, name)? } else { ServiceFields::default() },
        file,
        editable,
        note,
    })
}

/// Change the command, folder, port and environment of process service `name`, in
/// the file that defines it. Returns the config as it now loads, and notes on what
/// else changed.
pub fn edit_service(main: &Path, name: &str, patch: &ServicePatch) -> Result<(Config, Vec<String>)> {
    let mut change = Change::begin(main)?;
    let cfg = loaded(&change)?;
    let svc = cfg.services.get(name).ok_or_else(|| anyhow!("unknown service '{name}'"))?;
    if svc.kind != crate::config::Kind::Process {
        bail!("only process services are edited here: change '{name}' in {}", crate::detect::tilde(&svc.source));
    }
    let file = svc.source.clone();
    let text = change.text(&file)?.ok_or_else(|| anyhow!("{} is gone", file.display()))?;
    let old = service_fields(&text, name)?;
    let f = ServiceFields {
        cmd: patch.cmd.clone().unwrap_or(old.cmd),
        dir: patch.dir.clone().unwrap_or(old.dir),
        port: patch.port.unwrap_or(old.port),
        env: patch.env.clone().unwrap_or(old.env),
    };
    if f.cmd.trim().is_empty() {
        bail!("cmd cannot be empty");
    }
    let env_name = |k: &str| {
        k.chars().next().is_some_and(|c| c.is_ascii_alphabetic() || c == '_') && k.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
    };
    if let Some(k) = f.env.keys().find(|k| !env_name(k)) {
        bail!("'{k}' is not a valid environment variable name");
    }
    let (text, notes) = set_service_fields(&text, name, &f)?;
    change.set(&file, text)?;
    Ok((change.commit()?, notes))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn include_is_added_without_touching_the_rest() {
        let t = add_include("# mine\n[settings]\napi_port = 9000 # keep\n", "~/a/portkeep.toml").unwrap();
        assert_eq!(t, "include = [\"~/a/portkeep.toml\"]\n\n# mine\n[settings]\napi_port = 9000 # keep\n");
        // The file's opening comment stays at the top.
        let t = add_include("# My config.\n# Second line.\n\n# the api\n[settings]\n", "a.toml").unwrap();
        assert_eq!(t, "# My config.\n# Second line.\n\ninclude = [\"a.toml\"]\n\n# the api\n[settings]\n");
        let t = add_include("# only a comment\n\n", "a.toml").unwrap();
        assert_eq!(t, "# only a comment\n\ninclude = [\"a.toml\"]\n");
        let t = add_include("include = [\"x.toml\"]   # projects\n", "y.toml").unwrap();
        assert_eq!(t, "include = [\"x.toml\", \"y.toml\"]   # projects\n");
        let t = add_include("include = [\n  \"x.toml\", # first\n]\n", "y.toml").unwrap();
        assert_eq!(t, "include = [\n  \"x.toml\", # first\n  \"y.toml\",\n]\n");
        let t = add_include("include = [\n  \"x.toml\"\n]\n", "y.toml").unwrap();
        assert_eq!(t, "include = [\n  \"x.toml\",\n  \"y.toml\",\n]\n");
        let t = add_include("include = [\n  \"x.toml\" # first\n  ]\n", "y.toml").unwrap();
        assert_eq!(t, "include = [\n  \"x.toml\", # first\n  \"y.toml\",\n  ]\n");
        let t = add_include("include = [\n    \"x.toml\",\n    # \"old.toml\",\n]\n", "y.toml").unwrap();
        assert_eq!(t, "include = [\n    \"x.toml\",\n    \"y.toml\",\n    # \"old.toml\",\n]\n");
        assert_eq!(add_include("", "a b.toml").unwrap(), "include = [\"a b.toml\"]\n");
        assert!(add_include("include = \"x\"\n", "y").is_err());
    }

    #[test]
    fn groups_are_set_renamed_and_removed_in_place() {
        let text = "[services.a]\ncmd = \"x\"\n\n# my stacks\n[groups]\n# the shop\nshop = [\"a\"]  # mine\nother = [\"a\"]\n";
        let t = set_group(text, "shop", &["a".into(), "b".into()]).unwrap();
        assert!(t.contains("# the shop\nshop = [\"a\", \"b\"]  # mine\nother"), "{t}");
        let t = set_group(&t, "new", &["a".into()]).unwrap();
        assert!(t.ends_with("other = [\"a\"]\nnew = [\"a\"]\n"), "{t}");
        let t = rename_group(&t, "shop", "store").unwrap();
        assert!(t.contains("# the shop\nstore = [\"a\", \"b\"]  # mine\nother = [\"a\"]\nnew"), "{t}");
        assert!(rename_group(&t, "store", "other").unwrap_err().to_string().contains("already a group"));
        let t = remove_group(&t, "store").unwrap();
        assert!(!t.contains("store") && t.contains("# my stacks\n[groups]\nother"), "{t}");
        // An empty table without comments goes with its last group.
        let t = remove_group("[groups]\nx = [\"a\"]\n", "x").unwrap();
        assert_eq!(t, "");
        // No [groups] yet: one is added at the end.
        let t = set_group("[services.a]\ncmd = \"x\"\n", "g", &["a".into()]).unwrap();
        assert_eq!(t, "[services.a]\ncmd = \"x\"\n\n[groups]\ng = [\"a\"]\n");
        // Inline tables work too.
        let t = rename_group("groups = { a = [\"x\"], b = [\"y\"] }\n", "a", "c").unwrap();
        assert_eq!(t, "groups = { c = [\"x\"], b = [\"y\"] }\n");
    }

    #[test]
    fn service_fields_change_in_place_and_drop_answered_guesses() {
        let text = "# the shop\n[services.web]\ndir = \"web\"\ncmd = \"npm run dev\"  # check: no lockfile found, so npm\nport = 5173          # check: Vite's default port\nready = { http = \"http://localhost:5173/\", timeout = 120 }\nkeep_alive = true # mine\n";
        let f = service_fields(text, "web").unwrap();
        assert_eq!((f.cmd.as_str(), f.dir.as_str(), f.port), ("npm run dev", "web", Some(5173)));
        let edit = ServiceFields { cmd: "pnpm dev".into(), dir: "web".into(), port: Some(5180), env: [("A".into(), "1".into())].into() };
        let (t, notes) = set_service_fields(text, "web", &edit).unwrap();
        assert_eq!(
            t,
            "# the shop\n[services.web]\ndir = \"web\"\ncmd = \"pnpm dev\"\nport = 5180\nready = { http = \"http://localhost:5180/\", timeout = 120 }\nkeep_alive = true # mine\nenv = { A = \"1\" }\n"
        );
        assert_eq!(notes, ["ready.http is now http://localhost:5180/"]);
        // Unchanged fields keep their comments; cleared ones go.
        let edit = ServiceFields { cmd: "npm run dev".into(), dir: String::new(), port: Some(5173), env: BTreeMap::new() };
        let (t, _) = set_service_fields(text, "web", &edit).unwrap();
        assert!(t.contains("cmd = \"npm run dev\"  # check: no lockfile") && !t.contains("dir ="), "{t}");
        assert!(set_service_fields(text, "api", &edit).is_err());
        // Services written as inline tables too.
        let (t, _) = set_service_fields("[services]\nweb = { cmd = \"a\" }\n", "web", &ServiceFields { cmd: "b".into(), ..Default::default() }).unwrap();
        assert_eq!(t, "[services]\nweb = { cmd = \"b\" }\n");
    }

    #[test]
    fn env_tables_change_key_by_key_and_keep_their_comments() {
        let with = |env: &[(&str, &str)]| ServiceFields {
            cmd: "x".into(),
            env: env.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect(),
            ..Default::default()
        };
        let text = "[services.web]\ncmd = \"x\"\n\n# env for web\n[services.web.env]\n# the mode\nMODE = \"dev\" # keep\nOLD = \"1\"\n";
        let (t, _) = set_service_fields(text, "web", &with(&[("MODE", "prod"), ("NEW", "2")])).unwrap();
        assert_eq!(t, "[services.web]\ncmd = \"x\"\n\n# env for web\n[services.web.env]\n# the mode\nMODE = \"prod\" # keep\nNEW = \"2\"\n");
        let text = "[services.web]\ncmd = \"x\"\nenv = { A = \"1\", B = \"2\" }  # mine\n";
        let (t, _) = set_service_fields(text, "web", &with(&[("A", "1"), ("B", "3")])).unwrap();
        assert_eq!(t, "[services.web]\ncmd = \"x\"\nenv = { A = \"1\", B = \"3\" }  # mine\n");
        let (t, _) = set_service_fields(text, "web", &with(&[])).unwrap();
        assert_eq!(t, "[services.web]\ncmd = \"x\"\n");
    }

    #[test]
    fn an_edit_changes_only_the_fields_it_names() {
        let p: ServicePatch = serde_json::from_str(r#"{"port": null}"#).unwrap();
        assert_eq!((p.cmd, p.port), (None, Some(None)));
        let p: ServicePatch = serde_json::from_str("{}").unwrap();
        assert_eq!(p.port, None);
        assert!(serde_json::from_str::<ServicePatch>(r#"{"comand": "x"}"#).is_err());

        let dir = std::env::temp_dir().join(format!("pk-patch-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let main = dir.join("config.toml");
        std::fs::write(&main, "[services.web]\ndir = \"web\"\ncmd = \"a\"\nport = 3000\nenv = { A = \"1\" }\n").unwrap();
        let patch = ServicePatch { cmd: Some("b".into()), ..Default::default() };
        edit_service(&main, "web", &patch).unwrap();
        let text = std::fs::read_to_string(&main).unwrap();
        assert_eq!(text, "[services.web]\ndir = \"web\"\ncmd = \"b\"\nport = 3000\nenv = { A = \"1\" }\n");
        edit_service(&main, "web", &ServicePatch { port: Some(None), ..Default::default() }).unwrap();
        assert!(!std::fs::read_to_string(&main).unwrap().contains("port"));
        let e = edit_service(&main, "web", &ServicePatch { cmd: Some(" ".into()), ..Default::default() }).unwrap_err();
        assert!(e.to_string().contains("cmd cannot be empty"), "{e}");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn the_lock_file_keeps_a_second_writer_out() {
        let dir = std::env::temp_dir().join(format!("pk-lock-{}", std::process::id()));
        let path = dir.join("config-x.lock");
        let first = lock_file(&path, Duration::from_millis(100)).unwrap().unwrap();
        let e = lock_file(&path, Duration::from_millis(100)).unwrap_err();
        assert!(e.to_string().contains("another PortKeep"), "{e}");
        drop(first);
        assert!(lock_file(&path, Duration::from_millis(100)).unwrap().is_some());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_change_is_checked_before_it_is_written_and_files_come_back_on_failure() {
        let dir = std::env::temp_dir().join(format!("pk-edit-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let main = dir.join("config.toml");
        std::fs::write(&main, "[services.a]\ncmd = \"x\"\n").unwrap();
        // A group with an unknown member: refused, nothing written.
        let mut c = Change::begin(&main).unwrap();
        let t = set_group(&c.text(&main).unwrap().unwrap(), "g", &["nope".into()]).unwrap();
        c.set(&main, t).unwrap();
        let e = c.commit().unwrap_err();
        assert!(format!("{e:#}").contains("unknown service 'nope'"), "{e:#}");
        assert_eq!(std::fs::read_to_string(&main).unwrap(), "[services.a]\ncmd = \"x\"\n");
        // A good one is written, and the config it returns has it.
        let mut c = Change::begin(&main).unwrap();
        let t = set_group(&c.text(&main).unwrap().unwrap(), "g", &["a".into()]).unwrap();
        c.set(&main, t).unwrap();
        assert_eq!(c.commit().unwrap().groups["g"], ["a"]);
        // A main config that does not exist yet is created.
        let fresh = dir.join("new").join("config.toml");
        let mut c = Change::begin(&fresh).unwrap();
        c.set(&fresh, "[services.b]\ncmd = \"y\"\n".into()).unwrap();
        assert!(c.commit().unwrap().services.contains_key("b"));
        // The main config cannot be written: the file written before it is taken back.
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let ro = dir.join("ro");
            std::fs::create_dir_all(&ro).unwrap();
            let main = ro.join("config.toml");
            std::fs::write(&main, "").unwrap();
            let project = dir.join("project.toml");
            std::fs::set_permissions(&ro, std::fs::Permissions::from_mode(0o555)).unwrap();
            // Root writes anyway: nothing to check then.
            if std::fs::write(ro.join("probe"), "").is_err() {
                let mut c = Change::begin(&main).unwrap();
                c.set(&project, "[services.p]\ncmd = \"x\"\n".into()).unwrap();
                c.set(&main, format!("include = [{:?}]\n", project.display().to_string())).unwrap();
                assert!(c.commit().is_err());
                assert!(!project.exists(), "the project file is taken back");
                assert_eq!(std::fs::read_to_string(&main).unwrap(), "");
            }
            std::fs::set_permissions(&ro, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
