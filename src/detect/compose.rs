//! Compose files: each compose service becomes a `type = "compose"` service.

use super::command::Role;
use super::{Cand, Dir, Field, Origin, Scan, fs};
use crate::config::Kind;
use std::collections::{BTreeMap, HashMap};
use yaml_rust2::parser::{Event, EventReceiver, Parser};
use yaml_rust2::{Yaml, YamlLoader};

/// Most nodes, and bytes of text, a YAML file may hold once its aliases are expanded,
/// and how deep it may nest. A YAML alias copies the node it names, so a file of a few
/// lines can otherwise expand into gigabytes as it loads.
const MAX_NODES: u64 = 200_000;
const MAX_BYTES: u64 = 16 * 1024 * 1024;
const MAX_DEPTH: usize = 64;

/// Nodes and bytes of text.
#[derive(Debug, Clone, Copy, Default)]
struct Cost {
    nodes: u64,
    bytes: u64,
}

impl Cost {
    fn plus(self, o: Cost) -> Cost {
        Cost { nodes: self.nodes.saturating_add(o.nodes), bytes: self.bytes.saturating_add(o.bytes) }
    }

    fn within(self) -> bool {
        self.nodes <= MAX_NODES && self.bytes <= MAX_BYTES
    }
}

/// Whether `text` stays within MAX_NODES, MAX_BYTES and MAX_DEPTH once loaded, counted
/// from the parser's events: nothing is expanded.
pub(crate) fn small_enough(text: &str) -> bool {
    #[derive(Default)]
    struct Size {
        open: Vec<(usize, Cost)>,
        anchors: HashMap<usize, Cost>,
        total: Cost,
        deep: bool,
    }
    impl Size {
        fn add(&mut self, n: Cost) {
            match self.open.last_mut() {
                Some((_, c)) => *c = c.plus(n),
                None => self.total = self.total.plus(n),
            }
        }
    }
    impl EventReceiver for Size {
        fn on_event(&mut self, ev: Event) {
            match ev {
                Event::Scalar(text, _, anchor, _) => {
                    let n = Cost { nodes: 1, bytes: text.len() as u64 };
                    if anchor > 0 {
                        self.anchors.insert(anchor, n);
                    }
                    self.add(n);
                }
                Event::Alias(id) => self.add(self.anchors.get(&id).copied().unwrap_or_default()),
                Event::SequenceStart(anchor, _) | Event::MappingStart(anchor, _) => {
                    self.open.push((anchor, Cost { nodes: 1, bytes: 0 }));
                    self.deep |= self.open.len() > MAX_DEPTH;
                }
                Event::SequenceEnd | Event::MappingEnd => {
                    if let Some((anchor, n)) = self.open.pop() {
                        if anchor > 0 {
                            self.anchors.insert(anchor, n);
                        }
                        self.add(n);
                    }
                }
                _ => {}
            }
        }
    }
    let mut size = Size::default();
    // A syntax error is left for the loader to report.
    let _ = Parser::new_from_str(text).load(&mut size, true);
    !size.deep && size.total.within() && size.open.iter().all(|(_, n)| n.within())
}

/// The names `docker compose` looks for, in its order.
const FILES: &[&str] = &["compose.yaml", "compose.yml", "docker-compose.yaml", "docker-compose.yml"];

/// Images (or service names) of databases, caches, queues and search engines: what an
/// app server needs running before it starts.
const BACKING: &[&str] = &[
    "postgres", "postgis", "pgvector", "timescale", "mysql", "mariadb", "percona", "mongo", "redis", "valkey",
    "keydb", "dragonfly", "memcached", "rabbitmq", "kafka", "redpanda", "zookeeper", "nats", "elasticsearch",
    "opensearch", "meilisearch", "typesense", "clickhouse", "cassandra", "scylla", "cockroach", "neo4j",
    "couchdb", "couchbase", "minio", "localstack", "mssql", "surrealdb", "influxdb", "qdrant", "weaviate",
    "milvus",
];

/// The names of the services that the Compose file `path` defines, or `None` when it
/// includes other files, which may define more. The error reads after the file's name.
pub(crate) fn services_in(path: &std::path::Path) -> Result<Option<Vec<String>>, String> {
    let text = std::fs::read_to_string(path).map_err(|e| format!("cannot read it ({e})"))?;
    let docs = match small_enough(&text).then(|| YamlLoader::load_from_str(&text)) {
        Some(Ok(docs)) => docs,
        _ => return Err("cannot read it as YAML".into()),
    };
    let root = docs.first().unwrap_or(&Yaml::BadValue);
    if !root["include"].is_badvalue() {
        return Ok(None);
    }
    let services = root["services"].as_hash().ok_or("it has no `services`")?;
    Ok(Some(services.keys().filter_map(|k| k.as_str().map(String::from)).collect()))
}

pub fn detect(d: &Dir, scan: &mut Scan) {
    let Some(file) = FILES.iter().find(|f| d.has(f)) else { return };
    let shown = d.show(file);
    for other in compose_like(d).into_iter().filter(|o| o != file) {
        scan.notes.push(format!(
            "{} not used: PortKeep runs compose with {shown} alone (-f), so it does not apply",
            d.show(&other)
        ));
    }
    let Some(text) = d.read(file) else {
        scan.notes.push(format!("{shown}: cannot read it"));
        return;
    };
    if !small_enough(&text) {
        scan.notes.push(format!("{shown}: left out, it is too large or nested too deep once its aliases are expanded"));
        return;
    }
    let doc = match YamlLoader::load_from_str(&text) {
        Ok(docs) => docs.into_iter().next().unwrap_or(Yaml::Null),
        Err(e) => {
            scan.notes.push(format!("{shown}: not valid YAML ({e})"));
            return;
        }
    };
    let Some(services) = doc["services"].as_hash() else {
        scan.notes.push(format!("{shown}: no services"));
        return;
    };
    if !doc["include"].is_badvalue() {
        scan.notes.push(format!("{shown}: services from its `include` files are not listed"));
    }
    let vars = fs::dotenv(&d.file(".env"));
    for (name, svc) in services {
        let Some(name) = name.as_str() else { continue };
        // It goes to `docker compose` as an argument: `-x` would be an option.
        if !super::plain_word(name) {
            scan.notes.push(format!("{shown}: service `{name}` left out: its name is not a plain word"));
            continue;
        }
        let svc = merged(svc);
        let image = svc["image"].as_str().unwrap_or("");
        let app = if image.is_empty() { name } else { image };
        let mut c = Cand::new(Origin::Compose, d, name, app, format!("{shown} service {name}"), Role::Backend);
        c.kind = Kind::Compose;
        c.file = Some(shown.clone());
        c.service = Some(name.to_string());
        c.backing = backing(image, name);
        c.build = build_dir(d, &svc["build"]);
        c.depends_on = match &svc["depends_on"] {
            Yaml::Array(a) => a.iter().filter_map(|v| v.as_str().map(String::from)).collect(),
            Yaml::Hash(h) => h.keys().filter_map(|k| k.as_str().map(String::from)).collect(),
            _ => vec![],
        };
        let ports = host_ports(&svc["ports"], &vars);
        if let Some((port, raw)) = ports.first() {
            c.port = Some(*port);
            if let Some(raw) = raw {
                c.check(Field::Port, format!("from \"{raw}\" in {shown}, with .env"));
            }
            if ports.len() > 1 {
                let rest: Vec<String> = ports[1..].iter().map(|(p, _)| p.to_string()).collect();
                c.check(Field::Port, format!("the first of its ports (also {})", rest.join(", ")));
            }
        }
        scan.cands.push(c);
    }
}

/// Other compose files next to the one used: overrides and variants.
fn compose_like(d: &Dir) -> Vec<String> {
    let Ok(entries) = std::fs::read_dir(&d.path) else { return vec![] };
    let mut out: Vec<String> = entries
        .filter_map(|e| e.ok()?.file_name().into_string().ok())
        .filter(|n| {
            (n.starts_with("compose.") || n.starts_with("docker-compose."))
                && (n.ends_with(".yaml") || n.ends_with(".yml"))
        })
        .collect();
    out.sort();
    out
}

/// The service with `<<: *anchor` merge keys applied (keys of its own win).
fn merged(svc: &Yaml) -> Yaml {
    let Some(h) = svc.as_hash() else { return svc.clone() };
    let merge_key = Yaml::String("<<".into());
    let Some(m) = h.get(&merge_key) else { return svc.clone() };
    let mut out = h.clone();
    out.remove(&merge_key);
    let sources: Vec<&Yaml> = match m {
        Yaml::Array(a) => a.iter().collect(),
        other => vec![other],
    };
    for src in sources {
        if let Some(sh) = src.as_hash() {
            for (k, v) in sh {
                if !out.contains_key(k) {
                    out.insert(k.clone(), v.clone());
                }
            }
        }
    }
    Yaml::Hash(out)
}

fn backing(image: &str, name: &str) -> bool {
    // `docker.io/bitnami/postgresql:16@sha256:...` -> `docker.io/bitnami/postgresql`
    let repo = image.split('@').next().unwrap_or("");
    let repo = match repo.rsplit_once(':') {
        Some((r, tag)) if !tag.contains('/') => r,
        _ => repo,
    }
    .to_ascii_lowercase();
    let name = name.to_ascii_lowercase();
    BACKING.iter().any(|b| repo.contains(b) || name.contains(b)) || matches!(name.as_str(), "db" | "database" | "cache")
}

/// The folder a `build:` uses, relative to the project folder; `None` outside it.
fn build_dir(d: &Dir, build: &Yaml) -> Option<String> {
    let ctx = match build {
        Yaml::String(s) => s.as_str(),
        Yaml::Hash(_) => build["context"].as_str().unwrap_or("."),
        _ => return None,
    };
    if ctx.contains("://") || ctx.starts_with('/') {
        return None;
    }
    let mut parts: Vec<&str> = d.rel.split('/').filter(|s| !s.is_empty()).collect();
    for p in ctx.split(['/', '\\']) {
        match p {
            "" | "." => {}
            ".." => {
                parts.pop()?;
            }
            p => parts.push(p),
        }
    }
    Some(parts.join("/"))
}

/// `${VAR}`, `${VAR:-default}`, `${VAR-default}` and `$VAR` from the `.env` file.
fn interpolate(s: &str, vars: &BTreeMap<String, String>) -> String {
    let mut out = String::new();
    let mut rest = s;
    while let Some(i) = rest.find('$') {
        out.push_str(&rest[..i]);
        rest = &rest[i + 1..];
        if let Some(r) = rest.strip_prefix('$') {
            out.push('$');
            rest = r;
        } else if let Some(r) = rest.strip_prefix('{') {
            let Some(end) = r.find('}') else { break };
            let expr = &r[..end];
            rest = &r[end + 1..];
            let (name, default) = match expr.find([':', '-', '?', '+']) {
                Some(j) => {
                    let op = expr[j..].trim_start_matches(':');
                    let d = op.strip_prefix('-').unwrap_or("");
                    (&expr[..j], d)
                }
                None => (expr, ""),
            };
            match vars.get(name).filter(|v| !v.is_empty()) {
                Some(v) => out.push_str(v),
                None => out.push_str(default),
            }
        } else {
            let end = rest.find(|c: char| !(c.is_ascii_alphanumeric() || c == '_')).unwrap_or(rest.len());
            out.push_str(vars.get(&rest[..end]).map(String::as_str).unwrap_or(""));
            rest = &rest[end..];
        }
    }
    out.push_str(rest);
    out
}

/// Published TCP ports on the host, in order, each with its text when it came from a variable.
fn host_ports(ports: &Yaml, vars: &BTreeMap<String, String>) -> Vec<(u16, Option<String>)> {
    let Some(list) = ports.as_vec() else { return vec![] };
    let mut out: Vec<(u16, Option<String>)> = Vec::new();
    for p in list {
        let (raw, published) = match p {
            Yaml::String(s) => (s.clone(), short_syntax(&interpolate(s, vars))),
            Yaml::Hash(_) => {
                if p["protocol"].as_str().is_some_and(|x| x != "tcp") {
                    continue;
                }
                match &p["published"] {
                    Yaml::Integer(n) => (n.to_string(), u16::try_from(*n).ok()),
                    Yaml::String(s) => (s.clone(), first_of_range(&interpolate(s, vars))),
                    _ => continue,
                }
            }
            // A bare number is a container port published on a random host port.
            _ => continue,
        };
        if let Some(port) = published.filter(|p| *p > 0)
            && !out.iter().any(|(q, _)| *q == port)
        {
            out.push((port, raw.contains('$').then_some(raw)));
        }
    }
    out
}

/// `8080:80`, `127.0.0.1:8080:80`, `[::1]:8080:80/tcp`, `8000-8001:8000-8001`; `None` for
/// `80` alone (random host port) and UDP.
fn short_syntax(s: &str) -> Option<u16> {
    let (s, proto) = s.split_once('/').unwrap_or((s, "tcp"));
    if proto != "tcp" {
        return None;
    }
    let s = match s.strip_prefix('[') {
        Some(r) => r.split_once("]:")?.1,
        None => s,
    };
    let parts: Vec<&str> = s.split(':').collect();
    let host = match parts.len() {
        2 => parts[0],
        3 => parts[1],
        _ => return None,
    };
    first_of_range(host)
}

fn first_of_range(s: &str) -> Option<u16> {
    s.split('-').next()?.trim().parse().ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_short_and_long_port_syntax() {
        let vars = BTreeMap::from([("WEB_PORT".to_string(), "8088".to_string())]);
        let y = &YamlLoader::load_from_str(
            "- \"5432:5432\"\n- 127.0.0.1:6380:6379\n- \"[::1]:9000:9000/tcp\"\n- \"53:53/udp\"\n- 3000\n\
             - \"${WEB_PORT:-8080}:80\"\n- \"${NOPE:-7000}:80\"\n- target: 80\n  published: \"8443\"\n",
        )
        .unwrap()[0];
        let ports: Vec<u16> = host_ports(y, &vars).into_iter().map(|(p, _)| p).collect();
        assert_eq!(ports, [5432, 6380, 9000, 8088, 7000, 8443]);
        assert_eq!(short_syntax("8000-8005:8000-8005"), Some(8000));
        assert_eq!(short_syntax("127.0.0.1::80"), None);
    }

    #[test]
    fn interpolation_follows_compose_rules() {
        let vars = BTreeMap::from([("A".to_string(), "1".to_string()), ("E".to_string(), String::new())]);
        assert_eq!(interpolate("${A}-${B:-2}-${E:-3}-$A-$$A", &vars), "1-2-3-1-$A");
    }

    #[test]
    fn backing_images_and_names() {
        assert!(backing("postgres:16-alpine", "x"));
        assert!(backing("docker.io/bitnami/postgresql:16", "x"));
        assert!(backing("", "db"));
        assert!(backing("registry.local:5000/redis", "cache2"));
        assert!(!backing("node:22", "web"));
    }

    #[test]
    fn a_file_that_expands_past_the_limits_is_refused_before_loading() {
        // Nine aliases nine levels deep: 9^9 nodes once loaded.
        let mut laughs = String::from("a: &a [x, x, x, x, x, x, x, x, x]\n");
        for (i, prev) in ('b'..='i').zip('a'..) {
            laughs += &format!("{i}: &{i} [{}]\n", vec![format!("*{prev}"); 9].join(", "));
        }
        assert!(!small_enough(&laughs));
        assert!(!small_enough(&format!("{}{}", "[".repeat(100), "]".repeat(100))));
        // Few aliases of a long text: counted by its bytes.
        let long = |aliases: usize| format!("x-big: &a \"{}\"\nservices:\n  web:\n    command: [{}]\n", "y".repeat(50_000), vec!["*a"; aliases].join(","));
        assert!(!small_enough(&long(400)), "20 MB of text");
        assert!(small_enough(&long(100)), "5 MB of text");
        // Anchors and merge keys as Compose files use them are fine.
        let usual = "x-base: &base\n  image: node:22\n  env_file: .env\nservices:\n  web:\n    <<: *base\n    ports: [\"3000:3000\"]\n  worker:\n    <<: *base\n";
        assert!(small_enough(usual));
        assert!(small_enough("services: {}\n"));
    }
}
