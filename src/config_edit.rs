//! Changes to config files, made the way a person would make them: what a change does
//! not touch keeps its comments and layout (toml_edit), the whole config is loaded with
//! the change before anything is written, and changes are written one at a time, across
//! PortKeep processes too (the CLI and a running core).
//!
//! Every change gives back what it takes to undo it ([`Written`]).
//!
//! Used by detection and discovery (adding services and includes), and by the app: its
//! groups and settings here, its services in [`crate::service_edit`].

use crate::config::{Appearance, Config, Restore, file_key};
use crate::detect::{key as quoted_key, quote};
use crate::session::write_atomic;
use anyhow::{Context, Result, anyhow, bail};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard};
use std::time::{Duration, Instant};
use toml_edit::{Array, Decor, DocumentMut, InlineTable, Item, Key, KeyMut, RawString, Table, TableLike, Value};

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
    /// Its text before and after the change; `None`: no such file.
    before: Option<String>,
    after: Option<String>,
}

/// The files a change wrote, with their text before and after it (`None`: no such file):
/// what [`undo`] needs.
#[derive(Debug, Clone, Default)]
pub struct Written(Vec<(PathBuf, Option<String>, Option<String>)>);

/// A change that was made.
#[derive(Debug)]
pub struct Edited {
    /// The config as it now loads.
    pub config: Config,
    pub written: Written,
    /// What else changed, one line each, for the user.
    pub notes: Vec<String>,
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

    /// Change the text of `file`, which a loaded config names.
    pub fn edit(&mut self, file: &Path, f: impl FnOnce(&str) -> Result<String>) -> Result<()> {
        let text = self.text(file)?.ok_or_else(|| anyhow!("{} is gone", crate::detect::tilde(file)))?;
        self.set(file, f(&text)?)
    }

    /// The config as it loads with this change. A main config that does not exist
    /// yet loads as empty.
    pub fn check(&self) -> Result<Config> {
        let main_key = file_key(&self.main);
        let mut overlay: Vec<(PathBuf, Option<String>)> = self
            .files
            .iter()
            .map(|p| (p.path.clone(), p.after.clone().or_else(|| (p.key == main_key).then(String::new))))
            .collect();
        if !self.main.exists() && !self.files.iter().any(|p| p.key == main_key) {
            overlay.push((self.main.clone(), Some(String::new())));
        }
        Config::load_with(&self.main, &overlay)
    }

    /// Check the change, then write each changed file, the main config last. If a write
    /// fails, the files already written are put back.
    pub fn commit(mut self) -> Result<Edited> {
        let config = self.check().context("the config would not load with this change")?;
        let main_key = file_key(&self.main);
        self.files.sort_by_key(|p| p.key == main_key);
        self.files.retain(|p| p.before != p.after);
        let write = |path: &Path, text: &Option<String>| match text {
            Some(t) => write_atomic(path, t.as_bytes()),
            None => std::fs::remove_file(path),
        };
        for (i, p) in self.files.iter().enumerate() {
            if let Err(e) = write(&p.path, &p.after) {
                for d in self.files[..i].iter().rev() {
                    let _ = write(&d.path, &d.before);
                }
                return Err(e).with_context(|| format!("cannot write {}", p.path.display()));
            }
        }
        let written = Written(self.files.drain(..).map(|p| (p.path, p.before, p.after)).collect());
        Ok(Edited { config, written, notes: Vec::new() })
    }
}

/// Put the files of a change back as they were, unless one has changed since. A file
/// that the change made goes away again.
pub fn undo(main: &Path, written: &Written) -> Result<Edited> {
    let mut change = Change::begin(main)?;
    for (path, before, after) in &written.0 {
        let p = change.entry(path)?;
        if p.after != *after {
            bail!("{} has changed since, so this cannot be undone", crate::detect::tilde(path));
        }
        p.after = before.clone();
    }
    change.commit()
}

/// What a main config that PortKeep makes starts with.
pub const HEADER: &str = "\
# PortKeep's config: one [services.NAME] table per service. The app writes what you add
# and change there. You can edit this file too, then select Reload in Settings.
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

/// Read `text` to change it. A line that [`clear`] has made a comment is an entry there that
/// is off: so it belongs to its table, and moves, stays or goes with it.
pub(crate) fn parse(text: &str) -> Result<DocumentMut> {
    let mut doc: DocumentMut = text.parse().map_err(|e| anyhow!("cannot read it as TOML: {e}"))?;
    let (mut text, mut at, mut off) = (text.to_string(), 0, Vec::new());
    while let Some(found) = text[at..].find(WAS) {
        at += found;
        let starts_line = text[..at].rsplit('\n').next().is_some_and(|l| l.trim().is_empty());
        let on = format!("{}{}", &text[..at], &text[at + WAS.len()..]);
        let now = on.parse().ok().filter(|_| starts_line);
        match now.and_then(|now| Some((one_more(&doc, &now).filter(|path| cleared_there(&doc, path))?, now))) {
            Some((path, now)) => {
                off.push(path);
                (text, doc) = (on, now);
            }
            // Text in a string, say, or what is there again, or is of a service that is gone.
            None => at += WAS.len(),
        }
    }
    for path in &off {
        let (key, tables) = path.split_last().expect("not empty");
        let table = tables.iter().try_fold(doc.as_item_mut(), |item, k| item.get_mut(k.as_str()));
        if let Some(t) = table.and_then(Item::as_table_like_mut) {
            switch_off(t, key);
        }
    }
    Ok(doc)
}

/// Whether [`clear`] can have left the value at `path`: in the settings, or in a service that
/// `doc` has.
fn cleared_there(doc: &DocumentMut, path: &[String]) -> bool {
    match path {
        [table, _] => table == "settings",
        [table, name, ..] => table == "services" && doc.get(table).is_some_and(|t| t.get(name.as_str()).is_some()),
        _ => false,
    }
}

/// The path of the one value that `now` has and `was` does not, on a line of its own, when
/// all the others are the same.
fn one_more(was: &DocumentMut, now: &DocumentMut) -> Option<Vec<String>> {
    fn collect(t: &dyn TableLike, at: &[String], out: &mut BTreeMap<Vec<String>, String>) {
        for (k, item) in t.iter() {
            let path = [at, &[k.to_string()]].concat();
            match item {
                Item::Table(t) => collect(t, &path, out),
                Item::Value(Value::InlineTable(t)) if t.is_dotted() || between(t).contains('\n') => collect(t, &path, out),
                item => drop(out.insert(path, item.to_string())),
            }
        }
    }
    let values = |doc: &DocumentMut| {
        let mut out = BTreeMap::new();
        collect(doc.as_table(), &[], &mut out);
        out
    };
    let (was, now) = (values(was), values(now));
    let mut new = now.iter().filter(|(path, v)| was.get(*path) != Some(*v));
    let (path, _) = new.next()?;
    (new.next().is_none() && now.len() == was.len() + 1).then(|| path.clone())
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
        Some(item) => push_entry(item.as_array_mut().ok_or_else(|| anyhow!("`include` in the config is not a list"))?, entry),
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

// ---- lists of names ------------------------------------------------------------

/// What stands between the entry before `v` and `v` itself.
fn before(v: Option<&Value>) -> String {
    v.and_then(|v| v.decor().prefix()?.as_str()).unwrap_or("").to_string()
}

/// `entry` added at the end of `list`: on a line of its own when the last one has one.
fn push_entry(list: &mut Array, entry: &str) {
    let last_prefix = before(list.iter().last());
    if !last_prefix.contains('\n') {
        list.push(entry);
        return;
    }
    // One entry per line: add one more line with the same indent.
    let indent = last_prefix.rsplit('\n').next().unwrap_or("").to_string();
    // A comment after the last entry stays on that entry's line. Without a trailing
    // comma, what follows the last entry is that entry's suffix.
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

/// `list` without its entry `i`, the comment on that entry's line and those right above it.
fn drop_entry(list: &mut Array, i: usize) {
    // What stands before an entry starts with the rest of the line above, which belongs
    // to the entry there, and goes on with the entry's own lines.
    let join = |gone: &str, next: &str| match (gone.split_once('\n'), next.split_once('\n')) {
        (Some((line, _)), Some((_, own))) => Some(format!("{line}\n{own}")),
        _ => None,
    };
    let last = i + 1 == list.len();
    let gone = list.remove(i);
    let prefix = before(Some(&gone));
    if last {
        let suffix = gone.decor().suffix().and_then(|s| s.as_str()).unwrap_or("");
        let tail = format!("{suffix}{}", list.trailing().as_str().unwrap_or(""));
        let tail = join(&prefix, &tail).unwrap_or(tail);
        list.set_trailing(tail);
    } else if let Some(next) = list.get_mut(i) {
        let own = before(Some(next));
        match join(&prefix, &own) {
            Some(p) => next.decor_mut().set_prefix(p),
            None if i == 0 && !own.contains('\n') => next.decor_mut().set_prefix(prefix),
            None => {}
        }
    }
}

/// `list` holding exactly `names`: an entry that stays keeps its line, new ones are
/// added at the end.
fn set_entries(list: &mut Array, names: &[String]) {
    let mut i = 0;
    while i < list.len() {
        let name = list.get(i).and_then(Value::as_str);
        let again = list.iter().take(i).any(|v| v.as_str() == name);
        if again || !names.iter().any(|n| Some(n.as_str()) == name) {
            drop_entry(list, i);
        } else {
            i += 1;
        }
    }
    for n in names {
        if !list.iter().any(|v| v.as_str() == Some(n)) {
            push_entry(list, n);
        }
    }
    if !list.iter().map(Value::as_str).eq(names.iter().map(|n| Some(n.as_str()))) {
        // In another order. An entry with a comment stays where that stands.
        let commented = |s: Option<&RawString>| s.and_then(|s| s.as_str()).is_some_and(|s| s.contains('#'));
        if commented(Some(list.trailing())) || list.iter().any(|v| commented(v.decor().prefix()) || commented(v.decor().suffix())) {
            return;
        }
        let around = list.decor().clone();
        *list = names.iter().map(String::as_str).collect();
        *list.decor_mut() = around;
    }
}

/// Set `key` to the list `names`, in place when there is one. An empty list removes it.
pub(crate) fn put_list(t: &mut dyn TableLike, key: &str, names: &[String]) {
    if names.is_empty() {
        clear(t, key);
    } else if let Some(list) = live_mut(t, key).and_then(Item::as_array_mut) {
        set_entries(list, names);
    } else {
        put(t, key, Some(Value::Array(names.iter().map(String::as_str).collect())));
    }
}

/// `text` without service `name` in any `needs` or group of the file, or, given `new`,
/// with that name in its place. A list left empty goes, and so does its group.
pub(crate) fn replace_name(text: &str, name: &str, new: Option<&str>) -> Result<String> {
    let mut doc = parse(text)?;
    let mut found = false;
    // `false`: nothing is left of the list.
    let swap = |item: &mut Item| {
        let Some(list) = item.as_array_mut() else { return true };
        loop {
            let found = list.iter().position(|v| v.as_str() == Some(name));
            let Some(i) = found else { break };
            match new {
                Some(new) => {
                    let v = list.get_mut(i).expect("just found");
                    let decor = v.decor().clone();
                    *v = Value::from(new);
                    *v.decor_mut() = decor;
                }
                None => drop_entry(list, i),
            }
        }
        !list.is_empty()
    };
    if let Some(services) = doc.get_mut("services").and_then(Item::as_table_like_mut) {
        for (_, s) in services.iter_mut() {
            if !s.is_table_like() {
                continue;
            }
            tidied(s, |s| {
                if let Some(needs) = s.get_mut("needs").filter(|n| names_in(n).any(|n| n == name)) {
                    found = true;
                    if !swap(needs) {
                        clear(s, "needs");
                    }
                }
            });
        }
    }
    let mut empty = Vec::new();
    if let Some(groups) = doc.get_mut("groups").and_then(Item::as_table_like_mut) {
        for (g, list) in groups.iter_mut() {
            if names_in(list).any(|n| n == name) {
                found = true;
                if !swap(list) {
                    empty.push(g.get().to_string());
                }
            }
        }
    }
    if !found {
        return Ok(text.to_string());
    }
    let mut text = doc.to_string();
    for g in empty {
        text = remove_group(&text, &g)?;
    }
    Ok(text)
}

fn names_in(item: &Item) -> impl Iterator<Item = &str> {
    item.as_array().into_iter().flatten().filter_map(Value::as_str)
}

// ---- groups --------------------------------------------------------------------

fn groups_mut(doc: &mut DocumentMut) -> Result<Option<&mut Item>> {
    match doc.get_mut("groups") {
        Some(item) if !item.is_table_like() => bail!("`groups` in this file is not a table"),
        item => Ok(item),
    }
}

/// `text` with group `name` holding `members`: its list changed where it is, or the
/// group added at the end of `[groups]` (the table added if missing).
pub fn set_group(text: &str, name: &str, members: &[String]) -> Result<String> {
    let mut doc = parse(text)?;
    match groups_mut(&mut doc)? {
        Some(groups) => tidied(groups, |groups| put_list(groups, name, members)),
        None => {
            let mut groups = Table::new();
            put_list(&mut groups, name, members);
            return Ok(append(Some(text), &format!("[groups]\n{groups}")));
        }
    }
    Ok(doc.to_string())
}

/// `text` with group `old` renamed `new`, in the same place and with its comments.
pub fn rename_group(text: &str, old: &str, new: &str) -> Result<String> {
    rename_key(text, "groups", old, new)
}

/// `text` with the entry `old` of the table `table` renamed `new`, in the same place and
/// with its comments.
pub(crate) fn rename_key(text: &str, table: &str, old: &str, new: &str) -> Result<String> {
    let mut doc = parse(text)?;
    let missing = || anyhow!("'{old}' is not in this file");
    let item = doc.get_mut(table).ok_or_else(missing)?;
    let rekey = |k: &Key| Key::new(new).with_leaf_decor(k.leaf_decor().clone());
    match item {
        Item::Table(t) => {
            let order: Vec<String> = t.iter().map(|(k, _)| if k == old { new.to_string() } else { k.to_string() }).collect();
            let (k, v) = t.remove_entry(old).ok_or_else(missing)?;
            if t.contains_key(new) {
                bail!("there is already a '{new}' in this file");
            }
            t.insert_formatted(&rekey(&k), v);
            let pos = |k: &Key| order.iter().position(|o| o == k.get()).unwrap_or(usize::MAX);
            t.sort_values_by(|a, _, b, _| pos(a).cmp(&pos(b)));
        }
        Item::Value(Value::InlineTable(t)) => {
            let order: Vec<String> = t.iter().map(|(k, _)| if k == old { new.to_string() } else { k.to_string() }).collect();
            let (k, v) = t.remove_entry(old).ok_or_else(missing)?;
            if t.contains_key(new) {
                bail!("there is already a '{new}' in this file");
            }
            t.insert_formatted(&rekey(&k), v);
            let pos = |k: &Key| order.iter().position(|o| o == k.get()).unwrap_or(usize::MAX);
            t.sort_values_by(|a, _, b, _| pos(a).cmp(&pos(b)));
        }
        _ => bail!("`{table}` in this file is not a table"),
    }
    Ok(doc.to_string())
}

/// `text` without group `name`; an empty `[groups]` table left behind goes too.
pub fn remove_group(text: &str, name: &str) -> Result<String> {
    let mut doc = parse(text)?;
    groups_mut(&mut doc)?;
    if !take_out(&mut doc, "groups", name) {
        bail!("group '{name}' is not in this file");
    }
    drop_if_empty(&mut doc, "groups");
    Ok(doc.to_string())
}

/// Remove the table `name` when nothing is left in it, unless a comment describes it.
fn drop_if_empty(doc: &mut DocumentMut, name: &str) {
    match doc.get(name) {
        Some(Item::Table(t)) if t.is_empty() => {
            let (at, before) = (t.position().unwrap_or(-1), above(t.decor()));
            if !beside_header(t) && !before[own_comment(&before)..].contains('#') {
                doc.remove(name);
                close_gap(doc, at, &before);
            }
        }
        Some(Item::Value(v)) if v.as_inline_table().is_some_and(|t| t.is_empty() && !between(t).contains('#')) => {
            let above_key = doc.key(name).map(|k| above(k.leaf_decor())).unwrap_or_default();
            if beside(v).is_empty() && !above_key.contains('#') {
                doc.remove(name);
            }
        }
        _ => {}
    }
}

/// Whether a comment stands on the line of the header of `t`.
fn beside_header(t: &Table) -> bool {
    t.decor().suffix().and_then(|s| s.as_str()).is_some_and(|s| s.contains('#'))
}

/// What stands before the header of a table, or before a key: comments, blank lines and
/// the indent.
fn above(decor: &Decor) -> String {
    decor.prefix().and_then(|p| p.as_str()).unwrap_or("").to_string()
}

/// Where a table's own comment starts in what stands above it: after the last blank line.
fn own_comment(above: &str) -> usize {
    let mut end = 0;
    let blank = above.split_inclusive('\n').filter_map(|line| {
        end += line.len();
        (line.trim().is_empty() && line.ends_with('\n')).then_some(end)
    });
    blank.last().unwrap_or(0)
}

/// Remove the entry `name` of the table `of`, with the comment right above it. Whether
/// there was one.
pub(crate) fn take_out(doc: &mut DocumentMut, of: &str, name: &str) -> bool {
    let Some(table) = doc.get_mut(of) else { return false };
    if table.is_inline_table() {
        return tidied(table, |entries| entries.remove(name).is_some());
    }
    let at = table.as_table().and_then(Table::position).unwrap_or(-1);
    let Some(entries) = table.as_table_like_mut() else { return false };
    let next = entries.iter().map(|(k, _)| k).skip_while(|k| *k != name).nth(1).map(str::to_string);
    let first_line = first_key(entries, name).map(|k| above(k.leaf_decor())).unwrap_or_default();
    let Some(gone) = entries.remove(name) else { return false };
    if let Some(t) = gone.as_table().filter(|t| !t.is_dotted()) {
        close_gap(doc, t.position().unwrap_or(-1), &above(t.decor()));
    } else if let Some(mut next) = next.and_then(|n| first_key(entries, &n)) {
        let prefix = gap(&first_line, &above(next.leaf_decor()));
        next.leaf_decor_mut().set_prefix(prefix);
    } else {
        close_gap(doc, at, &first_line);
    }
    true
}

/// The key that the first line of the entry `name` of `t` starts with. `None` for a table
/// with a header of its own.
fn first_key<'a>(t: &'a mut dyn TableLike, name: &str) -> Option<KeyMut<'a>> {
    let (key, item) = t.get_key_value_mut(name)?;
    match item {
        Item::Value(_) => Some(key),
        Item::Table(t) if t.is_dotted() => {
            let first = t.iter().next()?.0.to_string();
            first_key(t, &first)
        }
        _ => None,
    }
}

/// What stands between the lines around an entry that is removed, with `before` above it and
/// `after` below it. Its own comment goes with it. Comments further up, before a blank line,
/// are not about it (they describe the file, say): they stay, for what comes next.
fn gap(before: &str, after: &str) -> String {
    let kept = &before[..own_comment(before)];
    if kept.contains('#') { format!("{kept}{}", after.trim_start_matches('\n')) } else { after.to_string() }
}

/// Set the [`gap`] after the table at `at`, up to the next one or the end.
fn close_gap(doc: &mut DocumentMut, at: isize, before: &str) {
    match following(doc, at) {
        Some(next) => {
            let prefix = gap(before, &above(next.decor()));
            next.decor_mut().set_prefix(prefix);
        }
        None => {
            let end = gap(before, doc.trailing().as_str().unwrap_or(""));
            doc.set_trailing(if end.ends_with("\n\n") { format!("{}\n", end.trim_end()) } else { end });
        }
    }
}

/// The first table written after the one at `at`.
fn following(doc: &mut DocumentMut, at: isize) -> Option<&mut Table> {
    let next = next_position(doc.as_table(), at)?;
    table_at(doc.as_table_mut(), next)
}

/// The place of the first table written after the one at `after`.
fn next_position(t: &Table, after: isize) -> Option<isize> {
    t.iter()
        .filter_map(|(_, item)| item.as_table())
        .flat_map(|t| [t.position().filter(|p| *p > after), next_position(t, after)])
        .flatten()
        .min()
}

fn table_at(t: &mut Table, at: isize) -> Option<&mut Table> {
    if t.position() == Some(at) {
        return Some(t);
    }
    t.iter_mut().filter_map(|(_, item)| item.as_table_mut()).find_map(|t| table_at(t, at))
}

// ---- values --------------------------------------------------------------------

/// Before a key, it makes the line a comment that says what the setting was: it is off.
const WAS: &str = "# was: ";

fn is_off(t: &dyn TableLike, key: &str) -> bool {
    t.key(key).is_some_and(|k| above(k.leaf_decor()).ends_with(WAS))
}

fn switch_off(t: &mut dyn TableLike, key: &str) {
    if let Some(mut k) = t.key_mut(key) {
        let prefix = above(k.leaf_decor()) + WAS;
        k.leaf_decor_mut().set_prefix(prefix);
    }
}

/// The entry `key` of `t`, unless it is off.
pub(crate) fn live<'a>(t: &'a dyn TableLike, key: &str) -> Option<&'a Item> {
    if is_off(t, key) { None } else { t.get(key) }
}

pub(crate) fn live_mut<'a>(t: &'a mut dyn TableLike, key: &str) -> Option<&'a mut Item> {
    if is_off(t, key) { None } else { t.get_mut(key) }
}

/// Set `key` to `value` ([`clear`] it for `None`), in place: a comment on its line stays,
/// unless it is a `# check:` guess, which the user has now answered. One that is off is on
/// again, and so back with its comments.
pub(crate) fn put(t: &mut dyn TableLike, key: &str, value: Option<Value>) {
    let Some(mut v) = value else { return clear(t, key) };
    if let Some(mut k) = t.key_mut(key) {
        let prefix = above(k.leaf_decor());
        if let Some(prefix) = prefix.strip_suffix(WAS) {
            k.leaf_decor_mut().set_prefix(prefix);
        }
    }
    match t.get_mut(key) {
        Some(item) => {
            if let Some(old) = item.as_value_mut() {
                drop_guess(old);
                *v.decor_mut() = old.decor().clone();
            }
            *item = Item::Value(v);
        }
        None => drop(t.insert(key, Item::Value(v))),
    }
}

/// The comment on the line of `v`.
pub(crate) fn beside(v: &Value) -> &str {
    v.decor().suffix().and_then(|s| s.as_str()).filter(|s| s.contains('#')).unwrap_or("")
}

fn drop_guess(v: &mut Value) {
    if beside(v).trim_start().starts_with("# check:") {
        v.decor_mut().set_suffix("");
    }
}

/// Take `key` out of `t`, which [`tidied`] gives. If the user wrote a comment above it or
/// on its line, the line stays as a comment too, like `# was: port = 3000 # fixed`, so that
/// theirs still stands by what it is about.
pub(crate) fn clear(t: &mut dyn TableLike, key: &str) {
    if is_off(t, key) {
        return;
    }
    if let Some(item) = t.get_mut(key)
        && item.as_inline_table().is_some_and(|t| t.is_dotted() || between(t).contains('#'))
    {
        // Entry by entry, so that each comment in it stays with what it is about.
        let was = item.clone();
        tidied(item, |t| names(t).iter().for_each(|k| clear(t, k)));
        if item.as_inline_table().is_some_and(|t| !t.is_empty() || between(t).contains('#')) {
            return;
        }
        *item = was;
    }
    let above_key = t.key(key).map(|k| above(k.leaf_decor())).unwrap_or_default();
    match t.get_mut(key) {
        Some(Item::Value(v)) => {
            drop_guess(v);
            let noted = above_key.contains('#') || !beside(v).is_empty();
            if v.to_string().contains('\n') {
                if let Some(list) = v.as_array_mut() {
                    // A comment about an entry goes with it. Others stay, in the empty list.
                    set_entries(list, &[]);
                    if noted || list.trailing().as_str().is_some_and(|s| s.contains('#')) {
                        return;
                    }
                } else if let Ok(mut line) = on_one_line(v).parse::<Value>() {
                    *line.decor_mut() = v.decor().clone();
                    *v = line;
                }
            }
            if noted {
                return switch_off(t, key);
            }
        }
        Some(Item::Table(inner)) => {
            names(inner).iter().for_each(|k| clear(inner, k));
            if !inner.is_empty() || above(inner.decor()).contains('#') || beside_header(inner) {
                return;
            }
        }
        _ => {}
    }
    t.remove(key);
}

fn on_one_line(v: &Value) -> String {
    match v {
        Value::String(s) => quote(s.value()),
        Value::Array(l) => format!("[{}]", l.iter().map(on_one_line).collect::<Vec<_>>().join(", ")),
        Value::InlineTable(t) => {
            format!("{{ {} }}", t.iter().map(|(k, v)| format!("{} = {}", quoted_key(k), on_one_line(v))).collect::<Vec<_>>().join(", "))
        }
        v => v.clone().decorated("", "").to_string(),
    }
}

pub(crate) fn names(t: &dyn TableLike) -> Vec<String> {
    t.iter().map(|(k, _)| k.to_string()).collect()
}

/// Change the table `item` with `f`. One in braces is written so that its layout stays, and
/// its comments with what they are about.
pub(crate) fn tidied<R>(item: &mut Item, f: impl FnOnce(&mut dyn TableLike) -> R) -> R {
    match item.as_inline_table_mut() {
        // One like `ready.log = ...` is part of the table it stands in.
        Some(t) if !t.is_dotted() => in_braces(t, f),
        _ => f(item.as_table_like_mut().expect("a table")),
    }
}

/// An entry of a table in braces, with what stands before its key (`None`: it is new) and
/// after its value: spaces, line breaks and comments.
struct Entry {
    path: Vec<String>,
    above: Option<String>,
    beside: String,
}

fn entries(line: &InlineTable) -> Vec<Entry> {
    let entry = |(path, v): (Vec<&Key>, &Value)| Entry {
        path: path.iter().map(|k| k.get().to_string()).collect(),
        above: path.last().and_then(|k| k.leaf_decor().prefix()).map(text_of),
        beside: v.decor().suffix().map(text_of).unwrap_or_default(),
    };
    line.get_values().into_iter().map(entry).collect()
}

fn text_of(s: &RawString) -> String {
    // It is written without them anyway.
    s.as_str().unwrap_or("").replace('\r', "")
}

/// All that stands between the entries of `line`.
fn between(line: &InlineTable) -> String {
    let around = entries(line).into_iter().map(|e| e.above.unwrap_or_default() + &e.beside);
    around.chain([text_of(line.trailing())]).collect()
}

/// Write what stands around the entries of `line`, and before its closing brace.
fn lay_out(line: &mut InlineTable, entries: &[Entry], end: &str) {
    fn leaf<'a>(t: &'a mut InlineTable, path: &[String]) -> Option<(KeyMut<'a>, &'a mut Value)> {
        let (first, rest) = path.split_first()?;
        let (key, item) = t.get_key_value_mut(first)?;
        if rest.is_empty() { Some((key, item.as_value_mut()?)) } else { leaf(item.as_inline_table_mut()?, rest) }
    }
    for e in entries {
        if let Some((mut key, v)) = leaf(line, &e.path) {
            key.leaf_decor_mut().set_prefix(e.above.as_deref().unwrap_or(""));
            v.decor_mut().set_suffix(e.beside.as_str());
        }
    }
    line.set_trailing(end);
}

/// Change with `f` a table in braces, which may go over several lines. The comment on the line
/// of an entry stands behind the comma there, so before the next key. `f` finds it beside the
/// value, as in other tables, and then each goes back.
fn in_braces<R>(line: &mut InlineTable, f: impl FnOnce(&mut dyn TableLike) -> R) -> R {
    let lines = between(line).contains('\n');
    let (comma, mut had, mut end) = (line.trailing_comma(), entries(line), text_of(line.trailing()));
    if let Some(last) = had.last_mut().filter(|_| !comma) {
        end = std::mem::take(&mut last.beside);
    }
    let before_comma: Vec<String> = had.iter().map(|e| e.beside.clone()).collect();
    let mut open = String::new();
    for i in 0..=had.len() {
        let text = if i < had.len() { had[i].above.get_or_insert_default() } else { &mut end };
        if let Some(at) = text.find('\n') {
            let rest = text.split_off(at);
            let beside = std::mem::replace(text, rest);
            *(if i == 0 { &mut open } else { &mut had[i - 1].beside }) += &beside;
        }
    }
    let indent = had.iter().rev().find_map(|e| Some(e.above.as_ref()?.rsplit_once('\n')?.1.trim_end_matches(WAS).to_string()));
    let on_its_line = |above: &str| format!("\n{}{}", indent.as_deref().unwrap_or("  "), above.trim_start());
    lay_out(line, &had, &end);

    let out = f(line);

    let mut has = entries(line);
    for (i, gone) in had.iter().enumerate().rev().filter(|(_, e)| !has.iter().any(|h| h.path == e.path)).collect::<Vec<_>>() {
        // Its own comment goes with it. What stands further up stays, before what is next.
        let text = gone.above.as_deref().unwrap_or("");
        let kept = Some(text[..own_comment(text)].trim_end()).filter(|t| t.contains('#'));
        match had[i + 1..].iter().find_map(|e| has.iter().position(|h| h.path == e.path)) {
            Some(next) => {
                let above = has[next].above.get_or_insert_default();
                if !above.contains('\n') {
                    // On the same line, where it takes the place.
                    *above = text[text.rfind('\n').unwrap_or(0)..].trim_end_matches(WAS).into();
                }
                above.insert_str(0, &kept.map(|t| format!("{t}\n")).unwrap_or_default());
            }
            None => end.insert_str(0, kept.unwrap_or("")),
        }
    }
    // What stands behind the last comma, and whether that line ends with it.
    let (mut left, mut full) = (open.clone(), open.contains('#'));
    for e in &mut has {
        let off = e.above.as_ref().is_some_and(|a| a.ends_with(WAS));
        let alone = off || full || (lines && e.above.is_none());
        let above = e.above.take().unwrap_or(" ".into());
        let above = if alone && !above.contains('\n') { on_its_line(&above) } else { above };
        e.above = Some(std::mem::take(&mut left) + &above);
        let own = had.iter().position(|h| h.path == e.path).map_or("", |i| before_comma[i].as_str());
        left = e.beside.split_off(if !off && e.beside.starts_with(own) { own.len() } else { 0 });
        full = (off || left.contains('#')) && !left.contains('\n');
    }
    // The closing brace stands in no comment.
    if (full && !end.contains('\n')) || end.rsplit('\n').next().is_some_and(|l| l.contains('#')) {
        end.truncate(end.trim_end().len());
        end.push('\n');
    } else if had.is_empty() && !has.is_empty() && end.is_empty() {
        end.push(' ');
    }
    end.insert_str(0, &left);
    if let Some(last) = has.last_mut().filter(|_| !comma) {
        last.beside += &std::mem::take(&mut end);
    }
    lay_out(line, &has, &end);
    out
}

// ---- changes the app makes -----------------------------------------------------

pub(crate) fn loaded(change: &Change) -> Result<Config> {
    change.check().map_err(|e| anyhow!("the config has an error; fix it first: {e:#}"))
}

/// Whether a new service or group may be called `name`: both share one set of names.
/// The text of the error is for the user.
pub(crate) fn free_name(cfg: &Config, name: &str) -> Result<()> {
    if crate::config::check_name(name).is_err() {
        bail!("A name has letters, digits, - _ and . only, and starts with a letter or digit.");
    }
    if cfg.services.contains_key(name) {
        bail!("Another service is called {name}.");
    }
    if cfg.groups.contains_key(name) {
        bail!("Another group is called {name}.");
    }
    Ok(())
}

/// Create a group (`old` is `None`), or change one: its members, and its name when
/// `name` differs from `old`. A new group goes in the main config; a group is changed in
/// the file that defines it, and no other file is touched.
pub fn save_group(main: &Path, old: Option<&str>, name: &str, members: &[String]) -> Result<Edited> {
    if members.is_empty() {
        bail!("a group needs at least one service");
    }
    let mut change = Change::begin(main)?;
    let cfg = loaded(&change)?;
    if let Some(m) = members.iter().find(|m| !cfg.services.contains_key(*m)) {
        bail!("unknown service '{m}'");
    }
    if old != Some(name) {
        free_name(&cfg, name)?;
    }
    match old {
        None => {
            let text = change.text(main)?.unwrap_or_default();
            change.set(main, set_group(&text, name, members)?)?;
        }
        Some(old) => {
            let file = cfg.group_sources.get(old).ok_or_else(|| anyhow!("unknown group '{old}'"))?;
            change.edit(file, |text| {
                let text = if old == name { text.to_string() } else { rename_group(text, old, name)? };
                set_group(&text, name, members)
            })?;
        }
    }
    change.commit()
}

/// Delete a group from the file that defines it. Its services stay.
pub fn delete_group(main: &Path, name: &str) -> Result<Edited> {
    let mut change = Change::begin(main)?;
    let cfg = loaded(&change)?;
    let file = cfg.group_sources.get(name).ok_or_else(|| anyhow!("unknown group '{name}'"))?;
    change.edit(file, |text| remove_group(text, name))?;
    change.commit()
}

// ---- settings ------------------------------------------------------------------

/// What an edit of the settings changes: a field left out stays as it is, and
/// `"memory_budget_mb": null` removes the limit.
#[derive(Debug, Clone, Default, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SettingsPatch {
    #[serde(default, deserialize_with = "present")]
    pub memory_budget_mb: Option<Option<u64>>,
    pub restore_on_launch: Option<Restore>,
    pub api_port: Option<u16>,
    pub discover_roots: Option<Vec<String>>,
    pub appearance: Option<Appearance>,
}

/// A field that is there, even as `null`: `Some`, its value inside.
pub(crate) fn present<'de, D: serde::Deserializer<'de>, T: serde::Deserialize<'de>>(d: D) -> Result<Option<T>, D::Error> {
    T::deserialize(d).map(Some)
}

/// A word of the config: how `Restore` and `Appearance` are written.
fn word(v: impl serde::Serialize) -> Value {
    Value::from(serde_json::to_value(v).ok().and_then(|v| v.as_str().map(String::from)).unwrap_or_default())
}

/// `text` with the settings of `p`, in place where they are written already, else in
/// `[settings]`, which is added at the end when there is none.
pub fn set_settings(text: &str, p: &SettingsPatch) -> Result<String> {
    let mut doc = parse(text)?;
    let change = |t: &mut dyn TableLike| {
        if let Some(mb) = p.memory_budget_mb {
            put(t, "memory_budget_mb", mb.map(|mb| Value::from(i64::try_from(mb).unwrap_or(i64::MAX))));
        }
        if let Some(r) = p.restore_on_launch {
            put(t, "restore_on_launch", Some(word(r)));
        }
        if let Some(port) = p.api_port {
            put(t, "api_port", Some(Value::from(i64::from(port))));
        }
        if let Some(roots) = &p.discover_roots {
            // An empty list is a setting too: no folder is looked in.
            match live_mut(t, "discover_roots").and_then(Item::as_array_mut) {
                Some(list) => set_entries(list, roots),
                None => put(t, "discover_roots", Some(Value::Array(roots.iter().map(String::as_str).collect()))),
            }
        }
        if let Some(a) = p.appearance {
            put(t, "appearance", Some(word(a)));
        }
    };
    match doc.get_mut("settings") {
        Some(item) if item.is_table_like() => {
            let empty = item.as_table_like().is_some_and(|t| t.is_empty());
            tidied(item, change);
            if empty {
                return Ok(doc.to_string());
            }
        }
        Some(_) => bail!("`settings` in the config is not a table"),
        None => {
            let mut t = Table::new();
            change(&mut t);
            return Ok(if t.is_empty() { text.to_string() } else { append(Some(text), &format!("[settings]\n{t}")) });
        }
    }
    drop_if_empty(&mut doc, "settings");
    Ok(doc.to_string())
}

/// A port that the user gives a service, or the tools when `name` is empty, is not another
/// service's. Two that share one already may go on: only one of them can run at a time.
pub(crate) fn free_port(cfg: &Config, name: &str, port: u16) -> Result<()> {
    match cfg.services.values().find(|s| s.name != name && s.port == Some(port)) {
        Some(other) => bail!("{} already uses port {port}.", other.name),
        None => Ok(()),
    }
}

/// Change the settings in the main config, which is made if there is none yet.
pub fn edit_settings(main: &Path, p: &SettingsPatch) -> Result<Edited> {
    let mut change = Change::begin(main)?;
    let cfg = loaded(&change)?;
    if let Some(port) = p.api_port {
        free_port(&cfg, "", port)?;
    }
    let text = change.text(main)?.unwrap_or_else(|| HEADER.into());
    change.set(main, set_settings(&text, p)?)?;
    change.commit()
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
        assert!(rename_group(&t, "store", "other").unwrap_err().to_string().contains("already a 'other'"));
        let t = remove_group(&t, "store").unwrap();
        assert!(!t.contains("store") && t.contains("# my stacks\n[groups]\nother"), "{t}");
        // What is said about all of them stays with the next one.
        let t = remove_group("[groups]\n# Work.\n\n# the shop\nshop = [\"a\"]\nother = [\"a\"]\n", "shop").unwrap();
        assert_eq!(t, "[groups]\n# Work.\n\nother = [\"a\"]\n");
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
    fn lists_keep_the_lines_and_comments_of_what_stays() {
        let set = |list: &str, names: &[&str]| {
            let names: Vec<String> = names.iter().map(|n| n.to_string()).collect();
            let t = set_group(&format!("[groups]\ng = {list}\n"), "g", &names).unwrap();
            t.strip_prefix("[groups]\ng = ").unwrap().trim_end().to_string()
        };
        assert_eq!(set("[\"a\", \"b\", \"c\"] # mine", &["b", "c"]), "[\"b\", \"c\"] # mine");
        assert_eq!(set("[\"a\", \"b\", \"c\"]", &["a", "c"]), "[\"a\", \"c\"]");
        assert_eq!(set("[\"a\", \"b\"]", &["a"]), "[\"a\"]");
        assert_eq!(set("[\"a\", \"a\"]", &["a", "b"]), "[\"a\", \"b\"]");
        let lines = "[\n  \"a\", # about a\n  \"b\", # about b\n  # above c\n  \"c\", # about c\n]";
        assert_eq!(set(lines, &["b", "c"]), "[\n  \"b\", # about b\n  # above c\n  \"c\", # about c\n]");
        assert_eq!(set(lines, &["a", "c"]), "[\n  \"a\", # about a\n  # above c\n  \"c\", # about c\n]");
        assert_eq!(set(lines, &["a", "b"]), "[\n  \"a\", # about a\n  \"b\", # about b\n]");
        assert_eq!(set(lines, &["a", "b", "d"]), "[\n  \"a\", # about a\n  \"b\", # about b\n  \"d\",\n]");
        // No comma after the last one.
        let lines = "[\n  \"a\", # about a\n  \"b\" # about b\n]";
        assert_eq!(set(lines, &["a"]), "[\n  \"a\" # about a\n]");
        assert_eq!(set(lines, &["b", "c"]), "[\n  \"b\", # about b\n  \"c\",\n]");
        // Another order is written as asked.
        assert_eq!(set("[\"a\", \"b\"] # mine", &["b", "a"]), "[\"b\", \"a\"] # mine");
        let lines = "[\n  \"a\", # about a\n  \"b\",\n]";
        assert_eq!(set(lines, &["b", "a"]), lines, "but not away from its comment");
    }

    #[test]
    fn a_name_is_replaced_or_dropped_wherever_the_file_has_it() {
        let text = "[services.web]\ncmd = \"x\"\nneeds = [\"db\", \"api\"] # both\n\n[services.api]\ncmd = \"y\"\nneeds = [\"db\"]\n\n[groups]\nshop = [\"web\", \"db\"]\ndata = [\"db\"]\n";
        let t = replace_name(text, "db", Some("shop-db")).unwrap();
        assert_eq!(t, text.replace("\"db\"", "\"shop-db\""));
        let t = replace_name(text, "db", None).unwrap();
        assert_eq!(t, "[services.web]\ncmd = \"x\"\nneeds = [\"api\"] # both\n\n[services.api]\ncmd = \"y\"\n\n[groups]\nshop = [\"web\"]\n");
        // A file that does not have it stays as it is, to the byte.
        let odd = "[services.web]\r\ncmd = \"x\"\r\n";
        assert_eq!(replace_name(odd, "db", None).unwrap(), odd);
    }

    #[test]
    fn settings_change_in_place_and_are_added_at_the_end() {
        let patch = |json: &str| serde_json::from_str::<SettingsPatch>(json).unwrap();
        let text = "[settings]\nmemory_budget_mb = 4096 # my limit\n# where I keep code\ndiscover_roots = [\"~/code\"]\n\n[services.a]\ncmd = \"x\"\n";
        let t = set_settings(text, &patch(r#"{"memory_budget_mb": 3072, "appearance": "dark", "discover_roots": ["~/code", "~/dev"]}"#)).unwrap();
        assert_eq!(
            t,
            "[settings]\nmemory_budget_mb = 3072 # my limit\n# where I keep code\ndiscover_roots = [\"~/code\", \"~/dev\"]\nappearance = \"dark\"\n\n[services.a]\ncmd = \"x\"\n"
        );
        // Without a limit, what the user wrote about it stays, and comes back with the next one.
        let t = set_settings(text, &patch(r#"{"memory_budget_mb": null, "discover_roots": []}"#)).unwrap();
        assert_eq!(t, text.replace("memory", "# was: memory").replace("[\"~/code\"]", "[]"));
        let t = set_settings(&t, &patch(r#"{"memory_budget_mb": 2048, "discover_roots": ["~/code"]}"#)).unwrap();
        assert_eq!(t, text.replace("4096", "2048"));
        let (off, one) = (patch(r#"{"memory_budget_mb": null}"#), "[settings]\n# half of what I have\nmemory_budget_mb = 4096\n");
        let t = set_settings(one, &off).unwrap();
        assert_eq!(t, one.replace("memory", "# was: memory"));
        assert_eq!(set_settings(&t, &off).unwrap(), t);
        assert_eq!(set_settings(&t, &patch(r#"{"memory_budget_mb": 4096}"#)).unwrap(), one);
        assert_eq!(set_settings("[settings]\nmemory_budget_mb = 4096\n", &off).unwrap(), "");
        assert_eq!(set_settings("[settings] # mine\nmemory_budget_mb = 4096\n", &off).unwrap(), "[settings] # mine\n");
        // One of another table stays as it is, and so does what the user commented out.
        for line in ["# was: memory_budget_mb = 1\n\n[settings]\n", "[settings]\n#memory_budget_mb = 1\n"] {
            let text = format!("{line}api_port = 1\n");
            let t = set_settings(&text, &patch(r#"{"memory_budget_mb": 2}"#)).unwrap();
            assert_eq!(t, text + "memory_budget_mb = 2\n");
        }
        let t = set_settings("# mine\n", &patch(r#"{"restore_on_launch": "always", "api_port": 7718}"#)).unwrap();
        assert_eq!(t, "# mine\n\n[settings]\nrestore_on_launch = \"always\"\napi_port = 7718\n");
        // Nothing to say: nothing is added.
        assert_eq!(set_settings("# mine\n", &patch(r#"{"memory_budget_mb": null}"#)).unwrap(), "# mine\n");
        assert!(serde_json::from_str::<SettingsPatch>(r#"{"budget": 1}"#).is_err());
    }

    #[test]
    fn a_change_is_undone_unless_a_file_has_changed_since() {
        let dir = std::env::temp_dir().join(format!("pk-undo-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let (main, project) = (dir.join("config.toml"), dir.join("project.toml"));
        let read = |p: &Path| std::fs::read_to_string(p).ok();
        // A first change makes both files: undoing it removes them.
        let mut c = Change::begin(&main).unwrap();
        c.set(&project, "[services.a]\ncmd = \"x\"\n".into()).unwrap();
        c.set(&main, format!("include = [{:?}]\n", project.display().to_string())).unwrap();
        let first = c.commit().unwrap();
        assert!(first.config.services.contains_key("a"));
        let back = undo(&main, &first.written).unwrap();
        assert!(back.config.services.is_empty() && !main.exists() && !project.exists());
        // An undo can be undone.
        assert!(undo(&main, &back.written).unwrap().config.services.contains_key("a"));

        let edit = edit_settings(&main, &SettingsPatch { api_port: Some(7800), ..Default::default() }).unwrap();
        assert_eq!(edit.config.settings.api_port, 7800);
        let saved = read(&main).unwrap();
        std::fs::write(&main, format!("{saved}# a line of mine\n")).unwrap();
        let e = undo(&main, &edit.written).unwrap_err();
        assert!(e.to_string().contains("has changed since"), "{e}");
        assert!(read(&main).unwrap().ends_with("# a line of mine\n"));
        std::fs::write(&main, saved).unwrap();
        assert_eq!(undo(&main, &edit.written).unwrap().config.settings.api_port, crate::config::DEFAULT_API_PORT);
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
        assert_eq!(c.commit().unwrap().config.groups["g"], ["a"]);
        // A main config that does not exist yet is created.
        let fresh = dir.join("new").join("config.toml");
        let mut c = Change::begin(&fresh).unwrap();
        c.set(&fresh, "[services.b]\ncmd = \"y\"\n".into()).unwrap();
        assert!(c.commit().unwrap().config.services.contains_key("b"));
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
