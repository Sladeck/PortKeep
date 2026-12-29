//! Session restore: the services the user wants running, saved on every start and
//! stop so a quit, reboot or crash can bring them back.
//!
//! The file records intent, not observation: a service that crashed stays wanted,
//! one stopped on purpose does not. It also records the processes this core spawned,
//! so the next launch can stop the ones a crashed core left behind.

use crate::config::{Config, home_dir};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::fs::File;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};

/// A process spawned by a core. `started` is its start time as `ps` prints it, so a
/// pid reused by an unrelated process after a reboot is never mistaken for ours.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Spawned {
    pub pid: u32,
    pub started: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct SessionFile {
    /// The config this session belongs to, for whoever reads the file.
    pub config: String,
    pub wanted: BTreeSet<String>,
    pub processes: BTreeMap<String, Spawned>,
}

/// `$XDG_STATE_HOME/portkeep`, else `~/.local/state/portkeep` (`%LOCALAPPDATA%\portkeep` on Windows).
pub fn state_dir() -> Option<PathBuf> {
    if cfg!(windows) {
        return std::env::var_os("LOCALAPPDATA").filter(|v| !v.is_empty()).map(|d| PathBuf::from(d).join("portkeep"));
    }
    let xdg = std::env::var_os("XDG_STATE_HOME").map(PathBuf::from).filter(|p| p.is_absolute());
    Some(xdg.or_else(|| home_dir().map(|h| h.join(".local").join("state")))?.join("portkeep"))
}

/// FNV-1a: stable across Rust versions, unlike `DefaultHasher`.
fn fnv1a(bytes: &[u8]) -> u64 {
    bytes.iter().fold(0xcbf2_9ce4_8422_2325, |h, &b| (h ^ b as u64).wrapping_mul(0x0000_0100_0000_01b3))
}

/// One file per config file, so two configs never share a session.
pub fn path_for(config: &Path) -> Option<PathBuf> {
    state_path(config, "session", "json")
}

/// A file of PortKeep's state folder that belongs to one config file:
/// `{kind}-{hash of the config's path}.{ext}`.
pub fn state_path(config: &Path, kind: &str, ext: &str) -> Option<PathBuf> {
    let canon = config.canonicalize().unwrap_or_else(|_| config.to_path_buf());
    Some(state_dir()?.join(format!("{kind}-{:016x}.{ext}", fnv1a(canon.as_os_str().as_encoded_bytes()))))
}

/// A missing file is an empty session; an unreadable one is an error.
pub fn load(path: &Path) -> Result<SessionFile, String> {
    match std::fs::read_to_string(path) {
        Ok(text) => serde_json::from_str(&text).map_err(|e| format!("{}: {e}", path.display())),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(SessionFile::default()),
        Err(e) => Err(format!("cannot read {}: {e}", path.display())),
    }
}

pub fn save(path: &Path, data: &SessionFile) -> std::io::Result<()> {
    let mut text = serde_json::to_string_pretty(data)?;
    text.push('\n');
    write_atomic(path, text.as_bytes())
}

/// Write to a temporary file in the same directory, flush it to disk, then rename
/// it over the old one: a crash leaves either the old file or the new one. A symlink
/// is written through (the link stays), and an existing file keeps its permissions.
pub fn write_atomic(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    let path = &std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    let dir = path.parent().filter(|d| !d.as_os_str().is_empty()).unwrap_or(Path::new("."));
    std::fs::create_dir_all(dir)?;
    let name = path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    let tmp = dir.join(format!(".{name}.{}.tmp", std::process::id()));
    let write = || -> std::io::Result<()> {
        let mut f = create_like(&tmp, path)?;
        f.write_all(bytes)?;
        f.sync_all()?;
        std::fs::rename(&tmp, path)?;
        // Make the rename itself durable (not possible on Windows, nor needed there).
        // Best effort: the new file is in place, so this write has happened either way.
        #[cfg(unix)]
        let _ = File::open(dir).and_then(|d| d.sync_all());
        Ok(())
    };
    write().inspect_err(|_| {
        let _ = std::fs::remove_file(&tmp);
    })
}

/// Create `new`, empty, with the permissions of `like` if that exists. No one else can open
/// it before it has them: what is saved may hold secrets, in a service's `env`. What a crash
/// left there is not written to, since someone may have it open.
fn create_like(new: &Path, like: &Path) -> std::io::Result<File> {
    let kept = std::fs::metadata(like).ok().map(|m| m.permissions());
    let _ = std::fs::remove_file(new);
    let mut options = File::options();
    options.write(true).create_new(true);
    #[cfg(unix)]
    if kept.is_some() {
        std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    }
    let f = options.open(new)?;
    if let Some(p) = kept {
        f.set_permissions(p)?;
    }
    Ok(f)
}

/// Saved services still in the config, in start order, and the names that are gone.
pub fn plan(cfg: &Config, wanted: &BTreeSet<String>) -> (Vec<String>, Vec<String>) {
    let (known, gone): (Vec<String>, Vec<String>) = wanted.iter().cloned().partition(|n| cfg.services.contains_key(n));
    let order = cfg.start_order(&known).into_iter().filter(|n| wanted.contains(n)).collect();
    (order, gone)
}

/// When `pid` started, or `None` if no such process.
#[cfg(unix)]
pub async fn started_at(pid: u32) -> Option<String> {
    let out = tokio::process::Command::new("ps")
        .args(["-o", "lstart=", "-p", &pid.to_string()])
        // Fixed locale and zone: a relaunch under another TZ must print the same text.
        .env("LC_ALL", "C")
        .env("TZ", "UTC")
        .stdin(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .output()
        .await
        .ok()?;
    let s = String::from_utf8_lossy(&out.stdout).trim().to_string();
    (!s.is_empty()).then_some(s)
}

/// Not tracked off Unix yet: leftovers are never identified, so never stopped.
#[cfg(not(unix))]
pub async fn started_at(_pid: u32) -> Option<String> {
    None
}

/// The live session of one core.
pub struct Session {
    path: Option<PathBuf>,
    /// Held until the core has shut down, so two cores never share a session file.
    lock: Mutex<Option<File>>,
    data: Mutex<SessionFile>,
    /// Saved services offered for restore and not yet started, stopped or dismissed.
    offer: Mutex<Vec<String>>,
    restoring: AtomicBool,
    warned: AtomicBool,
}

impl Session {
    /// A session that is never written (tests, or no state directory).
    pub fn none() -> Session {
        Session {
            path: None,
            lock: Mutex::default(),
            data: Mutex::default(),
            offer: Mutex::default(),
            restoring: AtomicBool::new(false),
            warned: AtomicBool::new(false),
        }
    }

    /// Lock and load the session of `config`. Fails only when another PortKeep holds it.
    pub fn open(config: &Path) -> Result<Session, String> {
        let Some(path) = path_for(config) else {
            say!("note: no home directory; session restore is off");
            return Ok(Session::none());
        };
        Session::open_at(&path, config)
    }

    pub fn open_at(path: &Path, config: &Path) -> Result<Session, String> {
        let lock = match Self::lock(path) {
            Ok(l) => l,
            Err(LockError::Held) => {
                return Err(format!("another PortKeep is already running with {}", config.display()));
            }
            Err(LockError::Io(e)) => {
                say!("note: cannot lock {}: {e}; session restore is off", path.display());
                return Ok(Session::none());
            }
        };
        let mut data = load(path).unwrap_or_else(|e| {
            say!("note: ignoring the saved session: {e}");
            SessionFile::default()
        });
        data.config = config.display().to_string();
        Ok(Session { path: Some(path.to_path_buf()), lock: Mutex::new(Some(lock)), data: Mutex::new(data), ..Session::none() })
    }

    fn lock(path: &Path) -> Result<File, LockError> {
        let lock_path = path.with_extension("lock");
        if let Some(dir) = lock_path.parent() {
            std::fs::create_dir_all(dir).map_err(LockError::Io)?;
        }
        let f = File::options().create(true).truncate(false).write(true).open(&lock_path).map_err(LockError::Io)?;
        match f.try_lock() {
            Ok(()) => Ok(f),
            Err(std::fs::TryLockError::WouldBlock) => Err(LockError::Held),
            Err(std::fs::TryLockError::Error(e)) => Err(LockError::Io(e)),
        }
    }

    /// The session file, when this session is saved.
    pub fn file_path(&self) -> Option<&Path> {
        self.path.as_deref()
    }

    pub fn enabled(&self) -> bool {
        self.path.is_some()
    }

    pub fn file(&self) -> SessionFile {
        self.data.lock().unwrap().clone()
    }

    /// Change the saved data and write it if anything changed. A failed write is
    /// reported once and otherwise ignored: losing restore must not break control.
    pub fn update(&self, f: impl FnOnce(&mut SessionFile)) {
        let mut data = self.data.lock().unwrap();
        let before = data.clone();
        f(&mut data);
        if *data == before {
            return;
        }
        let Some(path) = &self.path else { return };
        if self.lock.lock().unwrap().is_none() {
            return;
        }
        // Written under the lock, so writes land in the order the changes were made.
        if let Err(e) = save(path, &data)
            && !self.warned.swap(true, Ordering::Relaxed)
        {
            say!("warning: cannot save the session to {}: {e}", path.display());
        }
    }

    /// Let another PortKeep have the file. This one writes nothing to it from here on.
    pub fn release(&self) {
        let _no_write_under_way = self.data.lock().unwrap();
        *self.lock.lock().unwrap() = None;
    }

    /// The user asked for these to run (a start, restart or restore).
    pub fn want(&self, names: &[String]) {
        self.offer.lock().unwrap().retain(|n| !names.contains(n));
        self.update(|d| d.wanted.extend(names.iter().cloned()));
    }

    /// The user stopped these on purpose.
    pub fn unwant(&self, names: &[String]) {
        self.offer.lock().unwrap().retain(|n| !names.contains(n));
        self.update(|d| d.wanted.retain(|n| !names.contains(n)));
    }

    pub fn spawned(&self, name: &str, pid: u32, started: String) {
        self.update(|d| {
            d.processes.insert(name.to_string(), Spawned { pid, started });
        });
    }

    /// The process group led by `pid` is gone.
    pub fn gone(&self, pid: u32) {
        self.update(|d| d.processes.retain(|_, p| p.pid != pid));
    }

    /// Service `old` is called `new` now.
    pub fn rename(&self, old: &str, new: &str) {
        let mut offer = self.offer.lock().unwrap();
        // One that was removed may have had the new name.
        offer.retain(|n| n != new);
        offer.iter_mut().filter(|n| *n == old).for_each(|n| *n = new.to_string());
        drop(offer);
        self.update(|d| {
            d.wanted.remove(new);
            if d.wanted.remove(old) {
                d.wanted.insert(new.to_string());
            }
            if let Some(p) = d.processes.remove(old) {
                d.processes.insert(new.to_string(), p);
            }
        });
    }

    pub fn is_wanted(&self, name: &str) -> bool {
        self.data.lock().unwrap().wanted.contains(name)
    }

    pub fn set_offer(&self, names: Vec<String>) {
        *self.offer.lock().unwrap() = names;
    }

    pub fn offer(&self) -> Vec<String> {
        self.offer.lock().unwrap().clone()
    }

    pub fn take_offer(&self) -> Vec<String> {
        std::mem::take(&mut *self.offer.lock().unwrap())
    }

    /// Mark a restore as running; false if one already is.
    pub fn begin_restore(&self) -> bool {
        !self.restoring.swap(true, Ordering::SeqCst)
    }

    pub fn end_restore(&self) {
        self.restoring.store(false, Ordering::SeqCst);
    }

    pub fn restoring(&self) -> bool {
        self.restoring.load(Ordering::SeqCst)
    }
}

enum LockError {
    Held,
    Io(std::io::Error),
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("pk-session-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn save_then_load_round_trips_and_leaves_no_temp_files() {
        let dir = tmp("roundtrip");
        let path = dir.join("nested").join("session.json");
        let mut data = SessionFile { config: "/x/config.toml".into(), ..Default::default() };
        data.wanted.insert("api".into());
        data.processes.insert("api".into(), Spawned { pid: 42, started: "Mon Dec 21 10:00:00 2026".into() });
        save(&path, &data).unwrap();
        data.wanted.insert("web".into());
        save(&path, &data).unwrap();
        assert_eq!(load(&path).unwrap(), data);
        let names: Vec<_> = std::fs::read_dir(path.parent().unwrap()).unwrap().map(|e| e.unwrap().file_name()).collect();
        assert_eq!(names, ["session.json"]);
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn missing_file_is_empty_and_corrupt_file_is_an_error() {
        let dir = tmp("corrupt");
        assert_eq!(load(&dir.join("none.json")).unwrap(), SessionFile::default());
        std::fs::write(dir.join("bad.json"), "{\"wanted\": [").unwrap();
        assert!(load(&dir.join("bad.json")).is_err());
        // Unknown fields and missing ones are tolerated, so older and newer files still load.
        std::fs::write(dir.join("old.json"), "{\"wanted\": [\"a\"], \"later\": 1}").unwrap();
        assert_eq!(load(&dir.join("old.json")).unwrap().wanted.len(), 1);
        std::fs::remove_dir_all(&dir).ok();
    }

    #[cfg(unix)]
    #[test]
    fn a_private_file_is_private_before_it_has_content_and_stays_so() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tmp("private");
        let (path, new) = (dir.join("config.toml"), dir.join("new"));
        let mode = |p: &Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
        for m in [0o600, 0o640, 0o644] {
            std::fs::write(&path, "old").unwrap();
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(m)).unwrap();
            // Also over what a crash left, open to all and still held open by someone.
            std::fs::write(&new, "left").unwrap();
            std::fs::set_permissions(&new, std::fs::Permissions::from_mode(0o666)).unwrap();
            let held = File::open(&new).unwrap();
            let mut f = create_like(&new, &path).unwrap();
            assert_eq!((mode(&new), f.metadata().unwrap().len()), (m, 0));
            f.write_all(b"secret").unwrap();
            assert_eq!(std::io::read_to_string(held).unwrap(), "left");
            write_atomic(&path, b"saved").unwrap();
            assert_eq!((mode(&path), std::fs::read(&path).unwrap().as_slice()), (m, &b"saved"[..]));
        }
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn one_file_per_config() {
        let a = path_for(Path::new("/nope/a/config.toml")).unwrap();
        let b = path_for(Path::new("/nope/b/config.toml")).unwrap();
        assert_ne!(a, b);
        assert_eq!(a, path_for(Path::new("/nope/a/config.toml")).unwrap());
        assert!(a.file_name().unwrap().to_str().unwrap().starts_with("session-"));
    }

    #[test]
    fn a_second_session_on_the_same_file_is_refused() {
        let dir = tmp("lock");
        let path = dir.join("session.json");
        let first = Session::open_at(&path, Path::new("/c.toml")).unwrap();
        let second = Session::open_at(&path, Path::new("/c.toml"));
        assert!(second.err().unwrap().contains("already running"));
        first.want(&["db".into()]);
        first.release();
        let next = Session::open_at(&path, Path::new("/c.toml")).unwrap();
        next.want(&["web".into()]);
        first.unwant(&["db".into()]);
        assert_eq!(load(&path).unwrap().wanted.into_iter().collect::<Vec<_>>(), ["db", "web"], "the first writes no more");
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn want_and_unwant_are_saved_and_clear_the_offer() {
        let dir = tmp("want");
        let path = dir.join("session.json");
        let s = Session::open_at(&path, Path::new("/c.toml")).unwrap();
        s.set_offer(vec!["db".into(), "api".into(), "web".into()]);
        s.want(&["db".into(), "api".into()]);
        assert_eq!(s.offer(), ["web"]);
        s.unwant(&["api".into()]);
        let saved = load(&path).unwrap();
        assert_eq!(saved.wanted.into_iter().collect::<Vec<_>>(), ["db"]);
        assert_eq!(saved.config, "/c.toml");
        s.spawned("db", 7, "t".into());
        s.gone(8); // another pid: not ours
        s.rename("db", "store");
        assert_eq!(load(&path).unwrap().processes["store"].pid, 7);
        assert!(s.is_wanted("store") && !s.is_wanted("db"));
        // A service that is removed leaves nothing to another that gets its name.
        s.rename("idle", "store");
        s.set_offer(vec!["old".into(), "web".into()]);
        s.rename("web", "old");
        assert!(!s.is_wanted("store") && s.offer() == ["old"]);
        s.gone(7);
        assert!(load(&path).unwrap().processes.is_empty());
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn plan_skips_removed_services_and_orders_by_dependency() {
        let cfg = Config::parse_str(
            "[services.db]\ncmd = \"x\"\n[services.api]\ncmd = \"x\"\nneeds = [\"db\"]\n[services.web]\ncmd = \"x\"\nneeds = [\"api\"]\n",
            Path::new("/tmp"),
        )
        .unwrap();
        let wanted: BTreeSet<String> = ["web", "db", "old"].iter().map(|s| s.to_string()).collect();
        let (order, gone) = plan(&cfg, &wanted);
        assert_eq!(order, ["db", "web"]);
        assert_eq!(gone, ["old"]);
    }
}
