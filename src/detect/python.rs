//! Python: Django (manage.py), pyproject task scripts, FastAPI and Flask apps, and
//! pyproject entry points. At most one server per folder, in that order.

use super::command::{self, DJANGO, FLASK, Role, Tool, UVICORN};
use super::{Cand, Dir, Field, Origin, Scan, command_port, dotenv_port, fs, server_command};
use regex::Regex;
use std::sync::LazyLock;

/// Below the project folder, a folder is a Python project only with one of these;
/// a bare package belongs to the project above it.
const MANIFESTS: &[&str] = &["pyproject.toml", "requirements.txt", "setup.py", "setup.cfg", "Pipfile", "manage.py"];

/// Where a project keeps its virtualenv.
pub(super) const VENVS: &[&str] = &[".venv", "venv", ".virtualenv", "virtualenv", "env"];

/// Script names that start a server.
const SCRIPTS: &[&str] = &["dev", "start", "serve", "server", "runserver"];

/// Entry files looked at in each package: `app/main.py`, `src/app/main.py`.
const PACKAGE_FILES: &[&str] = &["main.py", "app.py", "server.py", "asgi.py", "wsgi.py", "__init__.py"];

static FASTAPI: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?m)^(\w+)\s*(?::[^=\n]+)?=\s*(?:fastapi\.)?FastAPI\s*\(").unwrap());
static FLASK_APP: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?m)^(?:(\w+)\s*(?::[^=\n]+)?=\s*(?:flask\.)?Flask\s*\(|def\s+(create_app|make_app)\s*\()").unwrap());
static RUN_PORT: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\.run\s*\([^)]*?\bport\s*=\s*(\d{2,5})\b").unwrap());
static READS_PORT: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r#"(?:getenv|environ\.get)\(\s*["']PORT["']|environ\[\s*["']PORT["']"#).unwrap());

/// Lockfiles and how each one's manager runs a program.
const LOCKS: &[(&str, &str)] =
    &[("uv.lock", "uv run"), ("poetry.lock", "poetry run"), ("pdm.lock", "pdm run"), ("Pipfile", "pipenv run")];

/// How to run Python and the project's tools: its virtualenv, else its environment manager,
/// from the closest folder that has one.
struct Py {
    python: String,
    /// Prefix for a tool installed in the environment: `.venv/bin/` or `uv run `.
    tools: String,
    check: Option<String>,
}

impl Py {
    fn find(d: &Dir) -> Py {
        let venv = |dir: &std::path::Path| {
            VENVS.iter().find_map(|v| {
                if fs::exists(&dir.join(v).join("bin/python")) {
                    Some(format!("{v}/bin/"))
                } else if fs::exists(&dir.join(v).join("Scripts").join("python.exe")) {
                    Some(format!("{v}\\Scripts\\"))
                } else {
                    None
                }
            })
        };
        for (dir, up) in d.upwards() {
            if let Some(bin) = venv(dir) {
                return Py { python: format!("{up}{bin}python"), tools: format!("{up}{bin}"), check: None };
            }
            if let Some((_, runner)) = LOCKS.iter().find(|(f, _)| fs::exists(&dir.join(f))) {
                return Py { python: format!("{runner} python"), tools: format!("{runner} "), check: None };
            }
        }
        Py {
            python: "python3".into(),
            tools: String::new(),
            check: Some("no virtualenv or lockfile found, so python3 from PATH".into()),
        }
    }
}

pub fn detect(d: &Dir, scan: &mut Scan) {
    let project = MANIFESTS.iter().any(|m| d.has(m)) || d.file("requirements").is_dir();
    if !d.is_root() && !project {
        return;
    }
    let py = Py::find(d);
    let pyproject = d.read("pyproject.toml").and_then(|t| t.parse::<toml::Table>().ok());
    if d.has("manage.py") {
        let mut c = server(d, "django", "Django", d.show("manage.py"), &py);
        c.cmd = Some(format!("{} manage.py runserver", py.python));
        set_port(d, &mut c, &DJANGO, None, &[]);
        scan.cands.push(c);
        return;
    }
    if let Some(t) = &pyproject
        && let Some(c) = task_script(d, t, &py)
    {
        scan.cands.push(c);
        return;
    }
    let files = source_files(d, project);
    for (file, text) in &files {
        if let Some(m) = FASTAPI.captures(text) {
            let (module, app_dir) = module_of(file);
            if !python_module(&module) {
                scan.notes.push(format!("{}: a FastAPI app, left out: `{module}` is not a plain module name", d.show(file)));
                continue;
            }
            let mut c = server(d, "fastapi", "FastAPI", d.show(file), &py);
            let app_dir = app_dir.map(|a| format!(" --app-dir {a}")).unwrap_or_default();
            c.cmd = Some(format!("{} -m uvicorn {module}:{}{app_dir} --reload", py.python, &m[1]));
            set_port(d, &mut c, &UVICORN, Some((file, text)), &[".env"]);
            scan.cands.push(c);
            return;
        }
    }
    for (file, text) in &files {
        if FLASK_APP.is_match(text) {
            let (module, app_dir) = module_of(file);
            if !python_module(&module) {
                scan.notes.push(format!("{}: a Flask app, left out: `{module}` is not a plain module name", d.show(file)));
                continue;
            }
            // `flask --app` takes a module, or the file of one outside the import path.
            let target = if app_dir.is_some() { file.clone() } else { module };
            let mut c = server(d, "flask", "Flask", d.show(file), &py);
            c.cmd = Some(format!("{} -m flask --app {target} run --debug", py.python));
            set_port(d, &mut c, &FLASK, Some((file, text)), &[".flaskenv", ".env"]);
            scan.cands.push(c);
            return;
        }
    }
    if let Some(t) = &pyproject
        && let Some(c) = entry_point(d, t, &py, &mut scan.notes)
    {
        scan.cands.push(c);
    }
}

fn server(d: &Dir, suffix: &str, app: &str, from: String, py: &Py) -> Cand {
    let mut c = Cand::new(Origin::Python, d, suffix, app, from, Role::Backend);
    if let Some(k) = &py.check {
        c.check(Field::Cmd, k.clone());
    }
    c
}

/// Port for a framework run by its own CLI: `FLASK_RUN_PORT` or `PORT` from a dotenv file
/// when the app reads it, else a `run(port=...)` in its source, else the default. A port
/// other than the default is added to the command so the two agree.
fn set_port(d: &Dir, c: &mut Cand, tool: &Tool, source: Option<(&str, &str)>, dotenvs: &[&str]) {
    let text = source.map(|(_, t)| t).unwrap_or("");
    let flask_env = (tool.id == "flask")
        .then(|| {
            dotenvs.iter().find_map(|f| {
                let v = fs::dotenv(&d.file(f));
                Some((fs::port_value(v.get("FLASK_RUN_PORT")?)?, format!("FLASK_RUN_PORT in {}", d.show(f))))
            })
        })
        .flatten();
    let env = flask_env.or_else(|| if READS_PORT.is_match(text) { dotenv_port(d, dotenvs) } else { None });
    let from_source = || {
        let (file, text) = source?;
        let p = RUN_PORT.captures(text)?[1].parse().ok()?;
        Some((p, format!("from {}", d.show(file))))
    };
    let (port, why) = env
        .or_else(from_source)
        .unwrap_or_else(|| (tool.port.unwrap_or(8000), format!("{}'s default port", tool.label)));
    if Some(port) != tool.port
        && matches!(tool.id, "uvicorn" | "flask")
        && let Some(cmd) = &mut c.cmd
    {
        cmd.push_str(&format!(" --port {port}"));
    }
    c.port = Some(port);
    c.check(Field::Port, why);
    c.ready_for(Some(tool));
}

/// Python files that may hold the app: the folder's own, then, in a Python project, those
/// of its packages (`app/main.py`, `src/app/main.py`) that are not projects of their own.
/// A project folder without a manifest (a JS monorepo, say) is not searched below.
fn source_files(d: &Dir, project: bool) -> Vec<(String, String)> {
    let mut names: Vec<String> = fs::files_with(&d.path, ".py", 40);
    let read = |names: Vec<String>| -> Vec<(String, String)> {
        names.into_iter().filter_map(|n| Some((n.clone(), d.read(&n)?))).collect()
    };
    if !project {
        return read(names);
    }
    let packages = |prefix: &str| -> Vec<String> {
        let dir = if prefix.is_empty() { d.path.clone() } else { d.file(prefix) };
        fs::subdirs(&dir)
            .into_iter()
            .take(20)
            .filter(|p| {
                let pkg = dir.join(p);
                fs::exists(&pkg.join("__init__.py")) && !MANIFESTS.iter().any(|m| fs::exists(&pkg.join(m)))
            })
            .flat_map(|p| PACKAGE_FILES.iter().map(move |f| if prefix.is_empty() { format!("{p}/{f}") } else { format!("{prefix}/{p}/{f}") }))
            .collect()
    };
    names.extend(packages(""));
    if d.file("src").is_dir() {
        names.extend(packages("src"));
    }
    read(names)
}

/// A dotted module name of plain Python identifiers, safe in a command line.
fn python_module(m: &str) -> bool {
    let ident = |p: &str| {
        p.chars().next().is_some_and(|c| c.is_ascii_alphabetic() || c == '_') && p.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
    };
    m.split('.').all(ident)
}

/// `app/main.py` is module `app.main`; `src/app/main.py` is `app.main` with `src` as the app folder.
fn module_of(file: &str) -> (String, Option<&'static str>) {
    let (path, app_dir) = match file.strip_prefix("src/") {
        Some(rest) => (rest, Some("src")),
        None => (file, None),
    };
    let path = path.strip_suffix(".py").unwrap_or(path);
    let path = path.strip_suffix("/__init__").unwrap_or(path);
    (path.replace('/', "."), app_dir)
}

fn section<'a>(t: &'a toml::Table, path: &[&str]) -> Option<&'a toml::Table> {
    let mut cur = t;
    for p in path {
        cur = cur.get(*p)?.as_table()?;
    }
    Some(cur)
}

/// The command line of a task-runner entry: a string, `{ cmd = ... }`, `{ shell = ... }`, or a list.
fn task_line(v: &toml::Value) -> Option<String> {
    let join = |a: &Vec<toml::Value>, sep: &str| a.iter().filter_map(|x| x.as_str()).collect::<Vec<_>>().join(sep);
    match v {
        toml::Value::String(s) => Some(s.clone()),
        toml::Value::Array(a) => Some(join(a, " && ")),
        toml::Value::Table(t) => match t.get("cmd").or_else(|| t.get("shell"))? {
            toml::Value::String(s) => Some(s.clone()),
            toml::Value::Array(a) => Some(join(a, " ")),
            _ => None,
        },
        _ => None,
    }
}

/// A `dev`, `start` or `serve` script of a task runner (PDM, Poe, Rye, Hatch, Taskipy).
fn task_script(d: &Dir, t: &toml::Table, py: &Py) -> Option<Cand> {
    let runners: [(&[&str], String); 5] = [
        (&["tool", "pdm", "scripts"], "pdm run ".into()),
        (&["tool", "poe", "tasks"], format!("{}poe ", py.tools)),
        (&["tool", "rye", "scripts"], "rye run ".into()),
        (&["tool", "hatch", "envs", "default", "scripts"], "hatch run ".into()),
        (&["tool", "taskipy", "tasks"], format!("{}task ", py.tools)),
    ];
    for (path, runner) in runners {
        let Some(tasks) = section(t, path) else { continue };
        let Some((name, v)) = SCRIPTS.iter().find_map(|s| Some((*s, tasks.get(*s)?))) else { continue };
        let line = task_line(v).unwrap_or_default();
        let words = command::commands(&line);
        let found = server_command(&words);
        let tool = found.as_ref().and_then(|(_, t)| *t);
        let role = tool.map(|t| t.role).unwrap_or(Role::Backend);
        let from = format!("{} [{}] {name}", d.show("pyproject.toml"), path.join("."));
        let mut c = Cand::new(Origin::Python, d, name, tool.map_or("Python", |t| t.label), from, role);
        c.cmd = Some(format!("{runner}{name}"));
        if py.tools.is_empty() && matches!(path[1], "poe" | "taskipy") {
            c.check(Field::Cmd, "no virtualenv found, so from PATH");
        }
        if let Some((prog, tool)) = &found {
            command_port(d, &mut c, prog, tool.as_ref(), &[".env"], None);
        }
        if c.port.is_none() && role == Role::Backend {
            c.check(Field::Service, "no port found: it counts as ready after 1 s alive");
        }
        c.ready_for(tool.as_ref());
        return Some(c);
    }
    None
}

/// An installed script (`[project.scripts]`, `[tool.poetry.scripts]`) whose name or
/// function says it serves: `serve = "app.cli:serve"`.
fn entry_point(d: &Dir, t: &toml::Table, py: &Py, notes: &mut Vec<String>) -> Option<Cand> {
    let words = ["dev", "serve", "server", "start", "runserver", "web", "api"];
    let server_like = |s: &str| s.split(['-', '_', ':', '.']).any(|w| words.contains(&w));
    for path in [&["project", "scripts"][..], &["tool", "poetry", "scripts"][..]] {
        let Some(scripts) = section(t, path) else { continue };
        for (name, target) in scripts {
            let Some(target) = target.as_str() else { continue };
            if !server_like(name) && !server_like(target.rsplit(':').next().unwrap_or("")) {
                continue;
            }
            if !super::plain_word(name) {
                notes.push(format!("{} script `{name}`: left out, the name would need quoting", d.show("pyproject.toml")));
                continue;
            }
            let from = format!("{} [{}] {name}", d.show("pyproject.toml"), path.join("."));
            let mut c = server(d, name, "Python", from, py);
            c.cmd = Some(format!("{}{name}", py.tools));
            // The module it calls may name its port: `uvicorn.run(app, port=8001)`.
            let module = target.split(':').next().unwrap_or("").replace('.', "/");
            let source = [format!("{module}.py"), format!("src/{module}.py"), format!("{module}/__init__.py")]
                .into_iter()
                .find_map(|f| Some((f.clone(), d.read(&f)?)));
            if let Some((file, text)) = source
                && let Some(p) = RUN_PORT.captures(&text).and_then(|m| m[1].parse::<u16>().ok())
            {
                c.port = Some(p);
                c.check(Field::Port, format!("from {}", d.show(&file)));
            } else {
                c.check(Field::Service, "no port found: it counts as ready after 1 s alive");
            }
            return Some(c);
        }
    }
    None
}
