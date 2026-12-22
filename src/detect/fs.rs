//! Read-only, bounded file access for detection. Nothing here writes or runs anything.

use std::collections::BTreeMap;
use std::io::Read;
use std::path::Path;

/// Larger files are skipped: no manifest or entry file a detector needs comes close.
const MAX_FILE: u64 = 1024 * 1024;
/// At most this many folders are looked at below one folder.
pub const MAX_DIRS: usize = 200;

/// Dependency, build, cache and virtualenv folders: never a project of their own.
pub(crate) const SKIP: &[&str] = &[
    "node_modules", "bower_components", "vendor", "target", "dist", "build", "out", "coverage",
    "venv", "env", "__pycache__", "site-packages", "tmp", "temp", "log", "logs", "Pods", "DerivedData",
];

/// A regular file's text. `None` when it is missing, not a regular file (a FIFO would
/// block), over 1 MiB, or not UTF-8.
pub fn read(path: &Path) -> Option<String> {
    let meta = std::fs::metadata(path).ok()?;
    if !meta.is_file() || meta.len() > MAX_FILE {
        return None;
    }
    let mut text = String::new();
    std::fs::File::open(path).ok()?.take(MAX_FILE).read_to_string(&mut text).ok()?;
    Some(text)
}

pub fn exists(path: &Path) -> bool {
    std::fs::metadata(path).is_ok_and(|m| m.is_file())
}

/// Subfolders worth a look, sorted by name: no hidden, dependency or build folders,
/// and no symlinks (they could point anywhere).
pub fn subdirs(dir: &Path) -> Vec<String> {
    let Ok(entries) = std::fs::read_dir(dir) else { return vec![] };
    let mut out: Vec<String> = entries
        .filter_map(|e| {
            let e = e.ok()?;
            if !e.file_type().ok()?.is_dir() {
                return None;
            }
            let name = e.file_name().into_string().ok()?;
            (!name.starts_with('.') && !SKIP.contains(&name.as_str())).then_some(name)
        })
        .collect();
    out.sort();
    out.truncate(MAX_DIRS);
    out
}

/// Names of regular files in `dir` with this extension, sorted, at most `max`.
pub fn files_with(dir: &Path, ext: &str, max: usize) -> Vec<String> {
    let Ok(entries) = std::fs::read_dir(dir) else { return vec![] };
    let mut out: Vec<String> = entries
        .filter_map(|e| {
            let name = e.ok()?.file_name().into_string().ok()?;
            name.strip_suffix(ext).is_some_and(|s| !s.is_empty()).then_some(name)
        })
        .filter(|n| exists(&dir.join(n)))
        .collect();
    out.sort();
    out.truncate(max);
    out
}

/// `KEY=value` lines of a dotenv file. Handles `export`, quotes and comments; expands
/// nothing. Callers read single keys from it (PORT and the like), never pass it on.
pub fn dotenv(path: &Path) -> BTreeMap<String, String> {
    let mut vars = BTreeMap::new();
    let Some(text) = read(path) else { return vars };
    for line in text.lines() {
        let line = line.trim();
        let line = line.strip_prefix("export ").unwrap_or(line);
        let Some((k, v)) = line.split_once('=') else { continue };
        let k = k.trim();
        if k.is_empty() || k.starts_with('#') || !k.chars().all(|c| c.is_ascii_alphanumeric() || c == '_') {
            continue;
        }
        let v = v.trim();
        let v = if let Some(q) = v.strip_prefix('"').and_then(|r| r.split_once('"')) {
            q.0
        } else if let Some(q) = v.strip_prefix('\'').and_then(|r| r.split_once('\'')) {
            q.0
        } else {
            v.split(" #").next().unwrap_or("").trim()
        };
        vars.insert(k.to_string(), v.to_string());
    }
    vars
}

/// A port number from a variable's value.
pub fn port_value(v: &str) -> Option<u16> {
    v.trim().parse::<u16>().ok().filter(|p| *p > 0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dotenv_reads_plain_quoted_and_exported_values() {
        let dir = std::env::temp_dir().join(format!("pk-dotenv-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join(".env"),
            "# comment\nPORT=4000 # the web port\nexport API_PORT=\"8001\"\nNAME='a # b'\nbad line\n",
        )
        .unwrap();
        let v = dotenv(&dir.join(".env"));
        assert_eq!(v["PORT"], "4000");
        assert_eq!(v["API_PORT"], "8001");
        assert_eq!(v["NAME"], "a # b");
        assert_eq!(v.len(), 3);
        std::fs::remove_dir_all(&dir).ok();
    }
}
