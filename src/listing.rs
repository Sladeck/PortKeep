//! What the app's list remembers about the services of a config: which are starred, and
//! the group that one in several groups is listed under. Kept in PortKeep's state folder
//! beside the session, a file each per config (`favourites-<hash>.json`,
//! `listed-<hash>.json`), not in the config: this is how one user looks at a list, and
//! changing it never rewrites a file the user may share.

use serde::{Serialize, de::DeserializeOwned};
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::Mutex;

/// A value kept in a file. A missing or unreadable file is an empty value.
struct Store<T> {
    /// `None`: kept in memory only (tests, or no state folder).
    path: Option<PathBuf>,
    value: Mutex<T>,
}

impl<T: Default + Clone + PartialEq + Serialize + DeserializeOwned> Store<T> {
    fn open(path: Option<PathBuf>) -> Store<T> {
        let text = path.as_deref().and_then(|p| std::fs::read_to_string(p).ok());
        Store { path, value: Mutex::new(text.and_then(|t| serde_json::from_str(&t).ok()).unwrap_or_default()) }
    }

    fn get(&self) -> T {
        self.value.lock().unwrap().clone()
    }

    fn change(&self, f: impl FnOnce(&mut T)) -> std::io::Result<()> {
        let mut value = self.value.lock().unwrap();
        let mut next = value.clone();
        f(&mut next);
        if next == *value {
            return Ok(());
        }
        if let Some(p) = &self.path {
            if let Some(dir) = p.parent() {
                std::fs::create_dir_all(dir)?;
            }
            let mut text = serde_json::to_string_pretty(&next)?;
            text.push('\n');
            crate::session::write_atomic(p, text.as_bytes())?;
        }
        *value = next;
        Ok(())
    }
}

pub struct Listing {
    starred: Store<BTreeSet<String>>,
    /// Service to group.
    under: Store<BTreeMap<String, String>>,
}

impl Listing {
    /// The files beside the session file `session`: `session-<hash>.json` goes with
    /// `favourites-<hash>.json`. Without one, nothing is saved.
    pub fn beside(session: Option<&Path>) -> Listing {
        let file = |kind: &str| {
            let name = session?.file_name()?.to_str()?;
            Some(session?.with_file_name(format!("{kind}-{}", name.strip_prefix("session-").unwrap_or(name))))
        };
        Listing { starred: Store::open(file("favourites")), under: Store::open(file("listed")) }
    }

    /// Starred services. One that leaves the config keeps its star, for when it comes back.
    pub fn starred(&self) -> BTreeSet<String> {
        self.starred.get()
    }

    pub fn star(&self, service: &str, on: bool) -> std::io::Result<()> {
        self.starred.change(|s| {
            if on {
                s.insert(service.to_string());
            } else {
                s.remove(service);
            }
        })
    }

    /// The group chosen for each service that is in several, whether it still is or not.
    pub fn under(&self) -> BTreeMap<String, String> {
        self.under.get()
    }

    pub fn list_under(&self, service: &str, group: &str) -> std::io::Result<()> {
        self.under.change(|u| {
            u.insert(service.to_string(), group.to_string());
        })
    }

    pub fn rename_service(&self, old: &str, new: &str) -> std::io::Result<()> {
        // One that was removed may have had the new name.
        self.starred.change(|s| {
            s.remove(new);
            if s.remove(old) {
                s.insert(new.to_string());
            }
        })?;
        self.under.change(|u| {
            u.remove(new);
            if let Some(g) = u.remove(old) {
                u.insert(new.to_string(), g);
            }
        })
    }

    pub fn rename_group(&self, old: &str, new: &str) -> std::io::Result<()> {
        self.under.change(|u| u.values_mut().filter(|g| *g == old).for_each(|g| *g = new.to_string()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stars_and_homes_are_saved_beside_the_session_and_follow_a_rename() {
        let dir = std::env::temp_dir().join(format!("pk-listing-{}", std::process::id()));
        let session = dir.join("session-0123.json");
        let open = || Listing::beside(Some(&session));
        let l = open();
        assert!(l.starred().is_empty() && l.under().is_empty());
        for (name, on) in [("web", true), ("db", true), ("db", false)] {
            l.star(name, on).unwrap();
        }
        l.list_under("web", "shop").unwrap();
        l.list_under("api", "shop").unwrap();
        l.rename_service("web", "site").unwrap();
        // Of one that was removed, nothing goes to another that gets its name.
        l.star("gone", true).unwrap();
        l.list_under("gone", "shop").unwrap();
        l.rename_service("db", "gone").unwrap();
        l.rename_group("shop", "store").unwrap();
        let l = open();
        assert_eq!(l.starred(), BTreeSet::from(["site".to_string()]));
        assert_eq!(l.under(), BTreeMap::from([("api".to_string(), "store".to_string()), ("site".to_string(), "store".to_string())]));
        assert!(dir.join("favourites-0123.json").is_file() && dir.join("listed-0123.json").is_file());
        std::fs::write(dir.join("favourites-0123.json"), "not json").unwrap();
        assert!(open().starred().is_empty() && !open().under().is_empty());
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
