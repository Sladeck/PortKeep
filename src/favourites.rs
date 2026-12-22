//! Favourite services, starred in the web UI. Kept in PortKeep's state folder beside the
//! session, one file per config (`favourites-<hash>.json`), not in the config: a star is
//! a view setting of this machine's user, and starring never rewrites a file the user
//! may share.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

pub struct Favourites {
    /// `None`: kept in memory only (tests, or no state folder).
    path: Option<PathBuf>,
    names: Mutex<BTreeSet<String>>,
}

impl Favourites {
    pub fn none() -> Favourites {
        Favourites { path: None, names: Mutex::default() }
    }

    /// The favourites kept beside the session file `session` (`session-<hash>.json`
    /// gives `favourites-<hash>.json`). A missing or unreadable file is no favourites.
    pub fn beside(session: &Path) -> Favourites {
        let name = session.file_name().and_then(|n| n.to_str()).unwrap_or("session.json");
        let name = match name.strip_prefix("session-") {
            Some(rest) => format!("favourites-{rest}"),
            None => format!("favourites-{name}"),
        };
        Self::open_at(Some(session.with_file_name(name)))
    }

    fn open_at(path: Option<PathBuf>) -> Favourites {
        let names = path
            .as_deref()
            .and_then(|p| std::fs::read_to_string(p).ok())
            .and_then(|t| serde_json::from_str::<BTreeSet<String>>(&t).ok())
            .unwrap_or_default();
        Favourites { path, names: Mutex::new(names) }
    }

    pub fn list(&self) -> BTreeSet<String> {
        self.names.lock().unwrap().clone()
    }

    /// Star or unstar `name`, and save. A service that leaves the config keeps its star,
    /// for when it comes back.
    pub fn set(&self, name: &str, on: bool) -> std::io::Result<()> {
        let mut names = self.names.lock().unwrap();
        let mut next = names.clone();
        if on {
            next.insert(name.to_string());
        } else {
            next.remove(name);
        }
        if let Some(p) = &self.path {
            if let Some(dir) = p.parent() {
                std::fs::create_dir_all(dir)?;
            }
            let mut text = serde_json::to_string_pretty(&next)?;
            text.push('\n');
            crate::session::write_atomic(p, text.as_bytes())?;
        }
        *names = next;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stars_are_saved_and_read_back() {
        let dir = std::env::temp_dir().join(format!("pk-fav-{}", std::process::id()));
        let path = dir.join("favourites-x.json");
        let f = Favourites::open_at(Some(path.clone()));
        assert!(f.list().is_empty());
        f.set("web", true).unwrap();
        f.set("db", true).unwrap();
        f.set("db", false).unwrap();
        assert_eq!(Favourites::open_at(Some(path.clone())).list(), BTreeSet::from(["web".to_string()]));
        std::fs::write(&path, "not json").unwrap();
        assert!(Favourites::open_at(Some(path)).list().is_empty());
        let f = Favourites::beside(&dir.join("session-0123.json"));
        f.set("api", true).unwrap();
        assert!(dir.join("favourites-0123.json").is_file());
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
