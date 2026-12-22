//! package.json: the dev script, run with the package manager its lockfile names.

use super::command::{self, PortIn, Prog, Role, Tool};
use super::{Cand, Dir, Field, Origin, Scan, fs};
use regex::Regex;
use serde_json::{Map, Value};
use std::collections::HashSet;
use std::path::Path;
use std::sync::LazyLock;

/// The script that runs the dev server, in order of preference.
const SCRIPTS: &[&str] = &["dev", "start", "serve"];

/// Lockfiles and the package manager each belongs to.
const LOCKS: &[(&str, &str)] = &[
    ("pnpm-lock.yaml", "pnpm"),
    ("yarn.lock", "yarn"),
    ("bun.lock", "bun"),
    ("bun.lockb", "bun"),
    ("package-lock.json", "npm"),
    ("npm-shrinkwrap.json", "npm"),
];

/// Packages that talk to a database or queue.
const DB_CLIENTS: &[&str] = &[
    "pg", "postgres", "mysql", "mysql2", "mongodb", "mongoose", "redis", "ioredis", "@prisma/client", "prisma",
    "drizzle-orm", "typeorm", "sequelize", "knex", "kysely", "@mikro-orm/core", "bullmq", "amqplib",
];

/// Server frameworks: a script PortKeep does not recognise is a backend when one is a dependency.
const SERVERS: &[&str] = &["express", "fastify", "koa", "hono", "@hapi/hapi", "@nestjs/core", "restify", "@adonisjs/core"];

/// Dev server configs that can set a port or proxy to another server.
const CONFIGS: &[&str] = &[
    "vite.config.ts", "vite.config.js", "vite.config.mts", "vite.config.mjs", "vite.config.cjs",
    "astro.config.mjs", "astro.config.ts", "nuxt.config.ts", "nuxt.config.js", "next.config.js",
    "next.config.mjs", "next.config.ts", "vue.config.js", "webpack.config.js", "angular.json",
    "proxy.conf.json", "svelte.config.js",
];

/// Places a Node server's entry file usually is, when the command does not say.
const ENTRIES: &[&str] = &[
    "server.js", "server.ts", "index.js", "index.ts", "app.js", "app.ts", "main.js", "main.ts", "src/server.ts",
    "src/server.js", "src/index.ts", "src/index.js", "src/main.ts", "src/main.js", "src/app.ts", "src/app.js",
];

static SERVER_PORT: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?s)\b(?:server|devServer)\s*:\s*\{[^{}]*?\bport\s*:\s*(\d{2,5})\b").unwrap());
static JSON_PORT: LazyLock<Regex> = LazyLock::new(|| Regex::new(r#""port"\s*:\s*(\d{2,5})\b"#).unwrap());
static LOCAL_URL: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"https?://(?:localhost|127\.0\.0\.1|0\.0\.0\.0|\[::1\]):(\d{2,5})\b").unwrap());
static ENV_PORT: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r#"process\.env\.PORT|env\.get\(\s*["']PORT["']|Bun\.env\.PORT|\$env\.PORT"#).unwrap());
static PORT_DEFAULT: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r#"PORT\b[^\n;|?]{0,30}(?:\|\||\?\?)\s*["']?(\d{2,5})\b"#).unwrap());
static LISTEN: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r#"(?:\.listen\(\s*|\bport\s*:\s*)["']?(\d{2,5})\b"#).unwrap());

pub fn detect(d: &Dir, scan: &mut Scan) {
    let Some(text) = d.read("package.json") else { return };
    let shown = d.show("package.json");
    let pkg: Value = match serde_json::from_str(&text) {
        Ok(v) => v,
        Err(e) => {
            scan.notes.push(format!("{shown}: not valid JSON ({e})"));
            return;
        }
    };
    let empty = Map::new();
    let scripts = pkg["scripts"].as_object().unwrap_or(&empty);
    let Some((script, body)) = SCRIPTS.iter().find_map(|s| Some((*s, scripts.get(*s)?.as_str()?))) else {
        return;
    };
    let commands = expand(body, scripts);
    let servers: Vec<(Prog, Tool)> = commands
        .iter()
        .filter_map(|c| {
            let p = command::program(c);
            let t = command::classify(p.args)?;
            (!matches!(t.role, Role::Worker | Role::Watcher)).then_some((p, t))
        })
        .collect();
    let deps = |list: &[&str]| {
        ["dependencies", "devDependencies"].iter().any(|k| pkg[k].as_object().is_some_and(|m| list.iter().any(|d| m.contains_key(*d))))
    };
    let tool = servers.first().map(|(_, t)| *t);
    let role = tool.map(|t| t.role).unwrap_or(if deps(SERVERS) || deps(DB_CLIENTS) { Role::Backend } else { Role::Frontend });
    let app = tool.map_or("Node.js", |t| t.label);
    let suffix = match (tool, role) {
        (Some(t), _) => t.id,
        (None, Role::Frontend) => "web",
        (None, _) => "server",
    };
    let mut c = Cand::new(Origin::Node, d, suffix, app, format!("{shown} scripts.{script}"), role);
    let (pm, guessed) = package_manager(d, &pkg);
    c.cmd = Some(format!("{pm} run {script}"));
    if let Some(why) = guessed {
        c.check(Field::Cmd, why);
    }
    c.db_client = deps(DB_CLIENTS);
    if servers.len() > 1 {
        let all: Vec<&str> = servers.iter().map(|(_, t)| t.label).collect();
        c.check(Field::Service, format!("the script starts several servers ({}); only the first is watched", all.join(", ")));
    }
    if tool.is_some_and(|t| t.label.contains("production")) {
        c.check(Field::Cmd, "it serves a production build: build it first");
    }
    let configs: Vec<(String, String)> =
        CONFIGS.iter().filter_map(|f| Some((d.show(f), d.read(f)?))).collect();
    port(d, &mut c, servers.first(), &configs, &pkg);
    if c.port.is_none() && !matches!(role, Role::Worker | Role::Watcher) {
        c.check(Field::Service, "no port found: it counts as ready after 1 s alive");
    }
    c.ready_for(tool.as_ref());
    // Where its dev server proxies API calls: CRA's `proxy` field, or URLs in its config.
    let mut proxies: Vec<(u16, String)> = Vec::new();
    if let Some(u) = pkg["proxy"].as_str() {
        proxies.extend(LOCAL_URL.captures_iter(u).filter_map(|m| Some((m[1].parse().ok()?, shown.clone()))));
    }
    for (name, text) in &configs {
        proxies.extend(LOCAL_URL.captures_iter(text).filter_map(|m| Some((m[1].parse().ok()?, name.clone()))));
    }
    proxies.retain(|(p, _)| Some(*p) != c.port);
    proxies.sort_by_key(|(p, _)| *p);
    proxies.dedup_by_key(|(p, _)| *p);
    c.proxies = proxies;
    scan.cands.push(c);
}

/// Most commands a script expands to: what a dev server needs is in the first few.
const MAX_COMMANDS: usize = 64;

/// The commands of a script, with `npm run x` (and the like) replaced by script `x`:
/// each script once, at most 3 calls deep and MAX_COMMANDS in all, so that scripts
/// calling each other many times cannot make it grow without bound.
fn expand(line: &str, scripts: &Map<String, Value>) -> Vec<Vec<String>> {
    fn walk(line: &str, scripts: &Map<String, Value>, depth: usize, seen: &mut HashSet<String>, out: &mut Vec<Vec<String>>) {
        for c in command::commands(line) {
            if out.len() >= MAX_COMMANDS {
                return;
            }
            match command::script_call(&c).and_then(|s| Some((s, scripts.get(s)?.as_str()?))) {
                Some((name, target)) if depth < 3 => {
                    // A script called again adds nothing new.
                    if seen.insert(name.to_string()) {
                        walk(target, scripts, depth + 1, seen, out);
                    }
                }
                _ => out.push(c),
            }
        }
    }
    let mut out = Vec::new();
    walk(line, scripts, 0, &mut HashSet::new(), &mut out);
    out
}

/// The package manager, from the closest lockfile, here or above it in the project, else
/// from `packageManager`. The second value says what was assumed.
fn package_manager(d: &Dir, pkg: &Value) -> (&'static str, Option<String>) {
    let locked = d.upwards().find_map(|(dir, _)| LOCKS.iter().find(|(f, _)| fs::exists(&dir.join(f))));
    if let Some((_, pm)) = locked {
        return (pm, None);
    }
    let named = |p: &Value| {
        let name = p["packageManager"].as_str()?.split('@').next()?;
        ["npm", "pnpm", "yarn", "bun"].into_iter().find(|pm| *pm == name)
    };
    let above = |dir: &Path| named(&serde_json::from_str(&fs::read(&dir.join("package.json"))?).ok()?);
    match named(pkg).or_else(|| d.upwards().skip(1).find_map(|(dir, _)| above(dir))) {
        Some(pm) => (pm, None),
        None => ("npm", Some("no lockfile found, so npm".into())),
    }
}

/// `PORT` from the dotenv files a Node dev server reads, most specific first.
fn env_port(d: &Dir) -> Option<(u16, String)> {
    [".env.development.local", ".env.local", ".env.development", ".env"]
        .iter()
        .find_map(|f| Some((fs::port_value(fs::dotenv(&d.file(f)).get("PORT")?)?, d.show(f))))
}

/// Port, in order of trust: the command line, the dev server's config, `PORT` in a
/// dotenv file (passed on in `env`, as PortKeep does not read dotenv files), the
/// server's source, the framework's default.
fn port(d: &Dir, c: &mut Cand, server: Option<&(Prog, Tool)>, configs: &[(String, String)], pkg: &Value) {
    let Some((prog, tool)) = server else {
        if let Some((p, file)) = env_port(d) {
            c.port = Some(p);
            c.env.insert("PORT".into(), p.to_string());
            c.check(Field::Port, format!("PORT in {file}"));
        }
        return;
    };
    match command::port_in(prog, Some(tool)) {
        PortIn::Fixed(p) => {
            c.port = Some(p);
            return;
        }
        PortIn::FromEnv => {
            let (p, why) = match env_port(d) {
                Some((p, file)) => (p, format!("PORT in {file}")),
                None => (tool.port.unwrap_or(3000), "the script reads $PORT; PortKeep sets it".into()),
            };
            c.port = Some(p);
            c.env.insert("PORT".into(), p.to_string());
            c.check(Field::Port, why);
            return;
        }
        PortIn::Unknown => {}
    }
    if tool.port.is_some() {
        let re: &Regex = if tool.id == "angular" { &JSON_PORT } else { &SERVER_PORT };
        let own = match tool.id {
            "vite" => "vite.config",
            "astro" => "astro.config",
            "nuxt" => "nuxt.config",
            "vue" => "vue.config",
            "webpack" => "webpack.config",
            "angular" => "angular.json",
            _ => "\0",
        };
        let found = configs.iter().filter(|(name, _)| name.rsplit('/').next().unwrap_or(name).starts_with(own));
        if let Some((p, name)) = found.filter_map(|(name, text)| Some((re.captures(text)?[1].parse::<u16>().ok()?, name))).next() {
            c.port = Some(p);
            c.check(Field::Port, format!("from {name}"));
            return;
        }
    }
    let source = matches!(tool.id, "node" | "nest").then(|| entry_source(d, prog, pkg)).flatten();
    let reads_env = tool.port_env || source.as_ref().is_some_and(|(_, text)| ENV_PORT.is_match(text));
    if reads_env && let Some((p, file)) = env_port(d) {
        c.port = Some(p);
        c.env.insert("PORT".into(), p.to_string());
        c.check(Field::Port, format!("PORT in {file}"));
        return;
    }
    if let Some((file, text)) = &source
        && let Some(p) = PORT_DEFAULT.captures(text).or_else(|| LISTEN.captures(text)).and_then(|m| m[1].parse().ok())
    {
        c.port = Some(p);
        c.check(Field::Port, format!("from {file}"));
        return;
    }
    if let Some(p) = tool.port {
        c.port = Some(p);
        c.check(Field::Port, format!("{}'s default port", tool.label));
    }
}

/// The source file a Node server starts from, and its text.
fn entry_source(d: &Dir, prog: &Prog, pkg: &Value) -> Option<(String, String)> {
    let named = command::node_entry(prog.args).map(String::from).or_else(|| pkg["main"].as_str().map(String::from));
    named
        .into_iter()
        .chain(ENTRIES.iter().map(|s| s.to_string()))
        .filter(|f| !f.contains("..") && !Path::new(f).is_absolute())
        .find_map(|f| Some((d.show(&f), d.read(&f)?)))
}

/// Package folders a JavaScript workspace declares (`apps/*`, `packages/web`), at most
/// two levels down, relative to the project folder.
pub fn workspace_dirs(root: &Path) -> Vec<String> {
    let mut patterns: Vec<String> = Vec::new();
    if let Some(pkg) = fs::read(&root.join("package.json")).and_then(|t| serde_json::from_str::<Value>(&t).ok()) {
        let ws = &pkg["workspaces"];
        let list = ws.as_array().or_else(|| ws["packages"].as_array());
        patterns.extend(list.into_iter().flatten().filter_map(|v| v.as_str().map(String::from)));
    }
    if let Some(text) = fs::read(&root.join("pnpm-workspace.yaml"))
        && super::compose::small_enough(&text)
        && let Ok(docs) = yaml_rust2::YamlLoader::load_from_str(&text)
        && let Some(list) = docs.first().and_then(|d| d["packages"].as_vec())
    {
        patterns.extend(list.iter().filter_map(|v| v.as_str().map(String::from)));
    }
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    for pat in &patterns {
        if out.len() > fs::MAX_DIRS * 2 {
            break;
        }
        if pat.starts_with('!') || !seen.insert(pat) {
            continue;
        }
        let pat = pat.trim_start_matches("./").trim_end_matches('/');
        let (prefix, glob) = match pat.strip_suffix("/**").or_else(|| pat.strip_suffix("/*")) {
            Some(p) => (p, true),
            None => (pat, false),
        };
        let parts: Vec<&str> = prefix.split('/').collect();
        let plain = |s: &&str| !s.is_empty() && *s != ".." && *s != "." && !s.contains('*');
        if !parts.iter().all(plain) || parts.len() + usize::from(glob) > 2 {
            continue;
        }
        // No links on the way: a linked folder could point anywhere.
        let mut at = root.to_path_buf();
        if !parts.iter().all(|p| {
            at.push(p);
            std::fs::symlink_metadata(&at).is_ok_and(|m| m.is_dir())
        }) {
            continue;
        }
        if glob {
            out.extend(fs::subdirs(&root.join(prefix)).into_iter().map(|s| format!("{prefix}/{s}")));
        } else {
            out.push(prefix.to_string());
        }
    }
    out
}

fn is_workspace_root(root: &Path) -> bool {
    let pkg = fs::read(&root.join("package.json")).and_then(|t| serde_json::from_str::<Value>(&t).ok());
    pkg.is_some_and(|p| !p["workspaces"].is_null())
        || ["pnpm-workspace.yaml", "turbo.json", "nx.json", "lerna.json"].iter().any(|f| fs::exists(&root.join(f)))
}

/// A workspace's top-level dev script starts its packages, which are proposed one by
/// one: drop it rather than start them twice.
pub fn drop_workspace_roots(scan: &mut Scan, root: &Path) {
    let Scan { cands, notes } = scan;
    let dirs: Vec<String> = cands.iter().filter(|c| c.origin == Origin::Node).map(|c| c.dir.clone()).collect();
    let has_packages = |dir: &str| dirs.iter().any(|d| d != dir && (dir.is_empty() || Path::new(d).starts_with(dir)));
    cands.retain(|c| {
        let starts_them = c.origin == Origin::Node && has_packages(&c.dir) && is_workspace_root(&root.join(&c.dir));
        if starts_them {
            notes.push(format!("{} not proposed: in a workspace it starts the packages, which are proposed one by one", c.from));
        }
        !starts_them
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scripts_calling_each_other_many_times_expand_to_a_bounded_list() {
        let calls = |to: &str| vec![format!("npm run {to}"); 300].join(" && ");
        let pkg = serde_json::json!({ "dev": calls("a"), "a": calls("b"), "b": calls("c"), "c": "vite --port 5180" });
        let scripts = pkg.as_object().unwrap();
        let out = expand(scripts["dev"].as_str().unwrap(), scripts);
        assert_eq!(out, [["vite", "--port", "5180"]]);
        // Each call still counts once in order, up to the cap.
        let many = serde_json::json!({ "dev": (0..100).map(|i| format!("tool{i}")).collect::<Vec<_>>().join(" && ") });
        assert_eq!(expand(many["dev"].as_str().unwrap(), many.as_object().unwrap()).len(), MAX_COMMANDS);
    }
}
