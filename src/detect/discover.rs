//! Discover, projects: look for project folders in the usual places (`[settings]
//! discover_roots`) or in folders the user chose, at most two levels below each, and
//! detect their services. Reads folder listings and project files only, with caps on
//! entries and time, and saves nothing: the user picks what to add.

use super::{Ask, Proposal, clean, detect_as, folder_name, slug, tilde};
use crate::config::Config;
use serde::Serialize;
use std::collections::{BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

/// Files that make a folder a project.
const MARKERS: &[&str] = &[
    "package.json",
    "compose.yaml",
    "compose.yml",
    "docker-compose.yml",
    "docker-compose.yaml",
    "manage.py",
    "pyproject.toml",
    "requirements.txt",
    "Procfile",
    "go.mod",
    "Cargo.toml",
    "Gemfile",
    super::PROJECT_FILE,
];

/// Caps on the walk: folder entries read, and time.
const MAX_ENTRIES: usize = 20_000;
const WALK_TIME: Duration = Duration::from_secs(3);
/// Caps on detection: projects looked at, and time.
const MAX_PROJECTS: usize = 100;
const DETECT_TIME: Duration = Duration::from_secs(5);

#[derive(Debug, Serialize)]
pub struct Root {
    pub path: String,
    pub missing: bool,
}

#[derive(Debug, Default, Serialize)]
pub struct Projects {
    /// Projects with at least one service to add.
    pub projects: Vec<Proposal>,
    /// Projects whose services are all configured.
    pub configured: Vec<String>,
    /// Folders the user chose where no service was found, and why where that is known.
    pub nothing: Vec<Nothing>,
    /// Projects found but not looked at: over the caps. They can be chosen by folder.
    pub unread: Vec<String>,
    pub roots: Vec<Root>,
    /// The walk stopped at a cap, so some folders were not seen.
    pub truncated: bool,
}

#[derive(Debug, Serialize)]
pub struct Nothing {
    pub path: String,
    pub notes: Vec<String>,
}

struct Listing {
    files: Vec<String>,
    dirs: Vec<String>,
}

/// What a walk may still read: entries and time. `cut` says it ran out.
struct Budget {
    left: usize,
    until: Instant,
    cut: bool,
}

/// One folder: its files and the subfolders worth a look (no hidden, dependency or
/// build folders, no symlinks). Each entry read comes out of `b`; once it is spent,
/// the listing stops where it is.
fn list(dir: &Path, b: &mut Budget) -> Listing {
    let mut l = Listing { files: Vec::new(), dirs: Vec::new() };
    if b.cut {
        return l;
    }
    let Ok(entries) = std::fs::read_dir(dir) else { return l };
    for e in entries.flatten() {
        if b.left == 0 || Instant::now() >= b.until {
            b.cut = true;
            break;
        }
        b.left -= 1;
        let (Ok(t), Ok(name)) = (e.file_type(), e.file_name().into_string()) else { continue };
        if t.is_file() {
            l.files.push(name);
        } else if t.is_dir() && !name.starts_with('.') && !super::fs::SKIP.contains(&name.as_str()) {
            l.dirs.push(name);
        }
    }
    l.dirs.sort();
    l
}

fn is_project(l: &Listing) -> bool {
    l.files.iter().any(|f| MARKERS.contains(&f.as_str()))
}

/// The projects in `dir`, whose own listing is `top`: its subfolders that are, else
/// theirs. A project's own subfolders are detection's business.
fn below(dir: &Path, top: &Listing, b: &mut Budget) -> Vec<PathBuf> {
    let mut found = Vec::new();
    for d1 in &top.dirs {
        let p1 = dir.join(d1);
        let l1 = list(&p1, b);
        if is_project(&l1) {
            found.push(p1);
            continue;
        }
        for d2 in &l1.dirs {
            let p2 = p1.join(d2);
            if is_project(&list(&p2, b)) {
                found.push(p2);
            }
        }
    }
    found
}

/// Project folders under `roots`: a root that is a project, else those in it.
///
/// `chosen`: the user picked these folders, so a repository counts as a project even
/// with no project file at its top, and a folder with no project inside is kept, to say
/// what detection makes of it.
fn walk(roots: &[PathBuf], chosen: bool, max_entries: usize, limit: Duration) -> (Vec<PathBuf>, bool) {
    let mut b = Budget { left: max_entries, until: Instant::now() + limit, cut: false };
    let mut found = Vec::new();
    for root in roots {
        let top = list(root, &mut b);
        if is_project(&top) || (chosen && root.join(".git").exists()) {
            found.push(root.clone());
            continue;
        }
        let inside = below(root, &top, &mut b);
        if chosen && inside.is_empty() {
            found.push(root.clone());
        }
        found.extend(inside);
    }
    (found, b.cut)
}

/// The projects in `dir`, relative to it and `/`-separated, when it is a git repository
/// with no project file at its top: detection takes them as parts of one project. (Its
/// `portkeep.toml` does not count: saving makes one.) Also whether there were too many
/// folders to see them all.
pub(super) fn parts(dir: &Path) -> (Vec<String>, bool) {
    if !dir.join(".git").exists() {
        return (Vec::new(), false);
    }
    let mut b = Budget { left: MAX_ENTRIES, until: Instant::now() + WALK_TIME, cut: false };
    let mut top = list(dir, &mut b);
    top.files.retain(|f| f != super::PROJECT_FILE);
    if is_project(&top) {
        return (Vec::new(), false);
    }
    let relative = |p: PathBuf| {
        let rel = p.strip_prefix(dir).unwrap_or(&p);
        rel.iter().map(|c| c.to_string_lossy()).collect::<Vec<_>>().join("/")
    };
    (below(dir, &top, &mut b).into_iter().map(relative).collect(), b.cut)
}

/// Look for projects in the config's discover roots and detect each one's services, as
/// `portkeep detect` would add them, one project at a time.
pub fn projects(cfg: &Config) -> Projects {
    projects_in(&cfg.discover_roots(), false, cfg, &Ask::default(), MAX_ENTRIES, WALK_TIME)
}

/// The projects the app offers to add from: those in `folders`, which the user chose, or
/// in the config's discover roots. Together they make one list of services: each is there
/// once, no two have the same name, and all are saved to the main config.
pub fn listed(cfg: &Config, folders: Option<&[PathBuf]>) -> Projects {
    let ask = Ask { in_main: true, ..Default::default() };
    let mut out = match folders {
        Some(f) => projects_in(f, true, cfg, &ask, MAX_ENTRIES, WALK_TIME),
        None => projects_in(&cfg.discover_roots(), false, cfg, &ask, MAX_ENTRIES, WALK_TIME),
    };
    one_list(&mut out.projects, cfg);
    out
}

/// Make `projects` one list. Projects whose folders have the same name are told apart by
/// their parent folders' names, and a service found in two of them (the user chose a
/// folder and one inside it) is marked in the second.
fn one_list(projects: &mut Vec<Proposal>, cfg: &Config) {
    let mut named: HashMap<String, usize> = HashMap::new();
    for p in projects.iter() {
        *named.entry(slug(&folder_name(&p.root_path))).or_default() += 1;
    }
    let mut avoid: BTreeSet<String> = BTreeSet::new();
    let mut seen: HashMap<PathBuf, String> = HashMap::new();
    projects.retain_mut(|p| {
        let with_parent = named[&slug(&folder_name(&p.root_path))] > 1;
        // Named again only when it has to be: most projects keep what they have.
        if with_parent || avoid.contains(&p.base) || p.services.iter().any(|f| avoid.contains(&f.name)) {
            let ask = Ask { in_main: true, with_parent, avoid: avoid.clone() };
            match detect_as(&p.root_path, cfg, &ask) {
                Ok(again) => *p = again,
                Err(_) => return false,
            }
        }
        // Where a service was found says which one it is. Its command does not: that depends
        // on the folder detection started from, which may have the lockfile.
        let mut here = Vec::new();
        for f in p.services.iter_mut().filter(|f| f.existing.is_none()) {
            let place = p.root_path.join(&f.from);
            match seen.get(&place) {
                Some(first) => f.twin = Some(first.clone()),
                None => here.push((place, f.name.clone())),
            }
        }
        seen.extend(here);
        avoid.insert(p.base.clone());
        avoid.extend(p.services.iter().map(|f| f.name.clone()));
        p.services.iter().any(|f| f.existing.is_none() && f.twin.is_none())
    });
}

fn projects_in(roots: &[PathBuf], chosen: bool, cfg: &Config, ask: &Ask, max_entries: usize, walk_time: Duration) -> Projects {
    let mut out = Projects::default();
    let mut seen: Vec<PathBuf> = Vec::new();
    for r in roots {
        let missing = !r.is_dir();
        out.roots.push(Root { path: clean(&tilde(r)), missing });
        let Ok(c) = r.canonicalize() else { continue };
        // A root inside another one, or listed twice, is walked once. A folder the user
        // chose inside another one counts: the walk may not go that deep.
        if chosen {
            if !seen.contains(&c) {
                seen.push(c);
            }
        } else if !seen.iter().any(|s| c.starts_with(s)) {
            seen.retain(|s| !s.starts_with(&c));
            seen.push(c);
        }
    }
    let (mut found, truncated) = walk(&seen, chosen, max_entries, walk_time);
    if chosen {
        // An outer folder first, so that a service found twice keeps the name it has there.
        found.sort();
        found.dedup();
    }
    out.truncated = truncated;
    let until = Instant::now() + DETECT_TIME;
    for (i, path) in found.iter().enumerate() {
        if i >= MAX_PROJECTS || Instant::now() >= until {
            out.unread.extend(found[i..].iter().map(|p| clean(&tilde(p))));
            break;
        }
        let Ok(p) = detect_as(path, cfg, ask) else { continue };
        if p.services.is_empty() {
            if chosen {
                out.nothing.push(Nothing { path: p.root, notes: p.notes });
            }
            continue;
        }
        if p.services.iter().all(|f| f.existing.is_some()) {
            out.configured.push(p.root.clone());
        } else {
            out.projects.push(p);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn walks_two_levels_skips_hidden_and_dependency_folders_and_stops_at_caps() {
        let top = std::env::temp_dir().join(format!("pk-discover-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&top);
        let file = |p: &str, text: &str| {
            let p = top.join(p);
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::write(p, text).unwrap();
        };
        file("code/shop/package.json", r#"{"scripts": {"dev": "vite"}}"#);
        file("code/shop/api/manage.py", "");
        file("code/clients/blog/manage.py", "");
        file("code/clients/acme/deep/manage.py", "");
        file("code/.hidden/manage.py", "");
        file("code/node_modules/x/package.json", r#"{"scripts": {"dev": "vite"}}"#);
        file("code/docs/README.md", "");
        file("code/done/manage.py", "");
        let code = top.join("code").canonicalize().unwrap();
        let main = top.join("config.toml");
        std::fs::write(&main, format!("[services.done]\ndir = {:?}\ncmd = \"python3 manage.py runserver\"\n", code.join("done").display().to_string()))
            .unwrap();
        let cfg = Config::load(&main).unwrap();

        let (found, truncated) = walk(std::slice::from_ref(&code), false, MAX_ENTRIES, WALK_TIME);
        let rel: Vec<String> = found.iter().map(|p| p.strip_prefix(&code).unwrap().display().to_string()).collect();
        assert_eq!(rel, ["clients/blog", "done", "shop"]);
        assert!(!truncated);

        let roots = [code.clone(), code.join("clients"), top.join("missing")];
        let r = projects_in(&roots, false, &cfg, &Ask::default(), MAX_ENTRIES, WALK_TIME);
        assert_eq!(r.roots.iter().map(|x| x.missing).collect::<Vec<_>>(), [false, false, true]);
        let names: Vec<&str> = r.projects.iter().map(|p| p.root.rsplit('/').next().unwrap()).collect();
        assert_eq!(names, ["blog", "shop"], "a nested root is walked once");
        assert_eq!(r.configured.len(), 1);
        assert!(r.configured[0].ends_with("/done"));
        assert!(!main.with_file_name("portkeep.toml").exists() && !code.join("shop/portkeep.toml").exists());

        let (found, truncated) = walk(&[code], false, 3, WALK_TIME);
        assert!(truncated && found.len() < 3);
        // The cap holds inside one big folder too.
        let big = top.join("big");
        std::fs::create_dir(&big).unwrap();
        for i in 0..30 {
            std::fs::write(big.join(format!("f{i}")), "").unwrap();
        }
        assert_eq!(walk(std::slice::from_ref(&big), false, 10, WALK_TIME), (vec![], true));
        assert_eq!(walk(&[big], false, 100, WALK_TIME), (vec![], false));
        std::fs::remove_dir_all(&top).unwrap();
    }

    const VITE: &str = r#"{"scripts": {"dev": "vite"}}"#;

    /// A temporary folder with these files, by its real path.
    fn tree(test: &str, files: &[(&str, &str)]) -> PathBuf {
        let top = std::env::temp_dir().join(format!("pk-discover-{}-{test}", std::process::id()));
        let _ = std::fs::remove_dir_all(&top);
        for (path, text) in files {
            let p = top.join(path);
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::write(p, text).unwrap();
        }
        top.canonicalize().unwrap()
    }

    fn names(r: &Projects) -> Vec<Vec<&str>> {
        r.projects.iter().map(|p| p.services.iter().map(|f| f.name.as_str()).collect()).collect()
    }

    #[test]
    fn folders_the_user_chose_are_looked_at_even_where_a_walk_would_not() {
        let top = tree(
            "chosen",
            &[
                ("mono/.git/HEAD", ""),
                ("mono/web/package.json", VITE),
                ("mono/api/manage.py", ""),
                ("many/a/manage.py", ""),
                ("many/b/c/manage.py", ""),
                ("notes/todo.txt", ""),
                ("bare/portkeep.toml", "[services.x]\ncmd = \"make\"\n"),
            ],
        );
        let cfg = Config::empty(&top.join("config.toml"));
        let folders = ["mono", "many", "notes", "bare", "gone"].map(|f| top.join(f));
        let r = listed(&cfg, Some(&folders));
        // A repository is one project, though nothing at its top says so.
        assert_eq!(names(&r), [vec!["a"], vec!["c"], vec!["mono-api", "mono-web"]]);
        let nothing: Vec<(&str, usize)> = r.nothing.iter().map(|n| (n.path.rsplit('/').next().unwrap(), n.notes.len())).collect();
        assert_eq!(nothing, [("bare", 1), ("notes", 0)]);
        assert!(r.nothing[0].notes[0].contains("is not used: your config does not include it (it defines: x)"), "{:?}", r.nothing);
        assert_eq!(r.roots.iter().filter(|x| x.missing).count(), 1);
        std::fs::remove_dir_all(&top).unwrap();
    }

    #[test]
    fn a_repository_with_no_project_file_at_its_top_is_one_project_with_all_that_is_in_it() {
        let top = tree(
            "repository",
            &[
                ("mono/.git/HEAD", ""),
                ("mono/apps/api/manage.py", ""),
                ("mono/back/.venv/bin/python", ""),
                ("mono/back/mail/requirements.txt", ""),
                ("mono/back/mail/main.py", "app = FastAPI()\n"),
                // A workspace of its own: its packages instead of the script that starts them.
                ("mono/front/package.json", r#"{"workspaces": ["apps/*"], "scripts": {"dev": "turbo dev"}}"#),
                ("mono/front/pnpm-lock.yaml", ""),
                ("mono/front/apps/docs/package.json", r#"{"scripts": {"dev": "next dev"}}"#),
                ("mono/front/apps/web/package.json", VITE),
                // Not a repository: the projects in it are looked at one by one.
                ("plain/apps/web/package.json", VITE),
            ],
        );
        let cfg = Config::empty(&top.join("config.toml"));
        let r = listed(&cfg, Some(&[top.join("mono"), top.join("plain")]));
        assert_eq!(names(&r), [vec!["mono-api", "mono-mail", "mono-docs", "mono-web"], vec!["web"]]);
        let cmds: Vec<&str> = r.projects[0].services.iter().map(|f| f.cmd.as_deref().unwrap()).collect();
        // Each with the lockfile or virtualenv closest above it.
        assert_eq!(cmds[1], "../.venv/bin/python -m uvicorn main:app --reload");
        assert_eq!(cmds[2..], ["pnpm run dev", "pnpm run dev"]);
        assert!(r.projects[0].services[3].toml.starts_with("# mono/front/apps/web: Vite, from front/apps/web/package.json scripts.dev\n"));
        assert!(r.nothing.is_empty(), "{:?}", r.nothing);
        let again = detect_as(&top.join("mono"), &cfg, &Ask { in_main: true, ..Default::default() }).unwrap();
        assert_eq!(again.fingerprint, r.projects[0].fingerprint);
        // Its own portkeep.toml, which `detect --write` makes, does not change that.
        std::fs::write(top.join("mono/portkeep.toml"), "").unwrap();
        assert_eq!(detect_as(&top.join("mono"), &cfg, &Ask::default()).unwrap().services.len(), 4);
        // With a project file at its top it is a project like any other: one level down.
        std::fs::write(top.join("mono/Procfile"), "web: ./serve\n").unwrap();
        assert_eq!(names(&listed(&cfg, Some(&[top.join("mono")]))), [["mono-web", "mono-front"]]);
        std::fs::remove_dir_all(&top).unwrap();
    }

    #[test]
    fn a_list_has_each_service_once_and_no_name_twice() {
        let top = tree(
            "list",
            &[
                ("acme/web/package.json", VITE),
                ("beta/web/package.json", VITE),
                ("beta-web/package.json", VITE),
                ("shop/manage.py", ""),
                // Its command is another one when `shop/web` is looked at alone.
                ("shop/pnpm-lock.yaml", ""),
                ("shop/web/package.json", VITE),
            ],
        );
        let main = top.join("config.toml");
        let cfg = Config::empty(&main);
        // The top folder, and one inside a project it holds.
        let r = listed(&cfg, Some(&[top.clone(), top.join("shop/web")]));
        assert_eq!(names(&r), [vec!["acme-web"], vec!["beta-web"], vec!["beta-web-2"], vec!["shop-django", "shop-web"]]);
        assert!(r.projects[0].services[0].toml.starts_with("# acme/web: Vite, from package.json scripts.dev\n[services.acme-web]\n"));
        // Asked again as it was, a project is the same: that is how a save checks it.
        for p in &r.projects {
            let ask = Ask { in_main: true, with_parent: p.with_parent, avoid: p.avoid.iter().cloned().collect() };
            assert_eq!(detect_as(&p.root_path, &cfg, &ask).unwrap().fingerprint, p.fingerprint, "{}", p.root);
        }
        // Chosen from inside out, a service still belongs to the outer folder.
        let r = listed(&cfg, Some(&[top.join("shop/web"), top.join("shop")]));
        assert_eq!(names(&r), [["shop-django", "shop-web"]]);
        // A service of its own keeps a project that shares the others.
        std::fs::write(top.join("shop/web/Procfile"), "worker: node worker.js\n").unwrap();
        std::fs::create_dir_all(top.join("shop/web/deep")).unwrap();
        std::fs::write(top.join("shop/web/deep/manage.py"), "").unwrap();
        let r = listed(&cfg, Some(&[top.join("shop"), top.join("shop/web")]));
        let twins: Vec<Option<&str>> = r.projects[1].services.iter().map(|f| f.twin.as_deref()).collect();
        assert_eq!(twins, [Some("shop-web-vite"), Some("shop-web-worker"), None]);
        assert!(!main.exists(), "looking saves nothing");
        // Once added, it is not offered again from the inner folder either.
        let web = r.projects[0].services.iter().find(|f| f.name == "shop-web-vite").unwrap();
        assert_eq!(web.cmd.as_deref(), Some("pnpm run dev"));
        std::fs::write(&main, &web.toml).unwrap();
        let r = listed(&Config::load(&main).unwrap(), Some(&[top.join("shop/web")]));
        let services: Vec<(&str, Option<&str>)> = r.projects[0].services.iter().map(|f| (f.name.as_str(), f.existing.as_deref())).collect();
        assert_eq!(services, [("shop-web-vite", Some("shop-web-vite")), ("web-worker", None), ("web-deep", None)]);
        std::fs::remove_dir_all(&top).unwrap();
    }
}
