//! Rails, Go and Rust servers.

use super::command::{GO, RAILS, RUST, Role};
use super::{Cand, Dir, Field, Origin, Scan, dotenv_port, fs};
use regex::Regex;
use std::sync::LazyLock;

/// A Go main package that serves HTTP.
static GO_HTTP: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"net/http|gin-gonic/gin|labstack/echo|gofiber/fiber|go-chi/chi|gorilla/mux|ListenAndServe").unwrap()
});
static GO_PORT: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"(?:ListenAndServe(?:TLS)?|\.Run|\.Listen|\.Start)\(\s*"[^"]*:(\d{2,5})"|Addr:\s*"[^"]*:(\d{2,5})"|(?i:\bport\s*:?=\s*"(\d{2,5})")"#)
        .unwrap()
});
static GO_READS_PORT: LazyLock<Regex> = LazyLock::new(|| Regex::new(r#"Getenv\(\s*"PORT"\s*\)|LookupEnv\(\s*"PORT"\s*\)"#).unwrap());

/// Rust web frameworks: a binary depending on one is a server.
const RUST_WEB: &[&str] = &["axum", "actix-web", "rocket", "warp", "poem", "salvo", "tide", "loco-rs", "ntex"];
static RUST_PORT: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#""(?:0\.0\.0\.0|127\.0\.0\.1|localhost|\[::\]|\[::1\])?:(\d{2,5})"|\(\s*"[^"]*"\s*,\s*(\d{2,5})\s*\)|\[\s*\d+\s*,\s*\d+\s*,\s*\d+\s*,\s*\d+\s*\]\s*,\s*(\d{2,5})\s*\)"#)
        .unwrap()
});
static RUST_READS_PORT: LazyLock<Regex> = LazyLock::new(|| Regex::new(r#"var(?:_os)?\(\s*"PORT"\s*\)"#).unwrap());

/// `cargo run` compiles first: the first build can take minutes.
const RUST_READY: u64 = 600;

pub fn detect(d: &Dir, scan: &mut Scan) {
    rails(d, scan);
    go(d, scan);
    rust(d, scan);
}

fn first_port(re: &Regex, text: &str) -> Option<u16> {
    let m = re.captures(text)?;
    m.iter().skip(1).flatten().next()?.as_str().parse().ok()
}

fn rails(d: &Dir, scan: &mut Scan) {
    if !d.has("config/application.rb") {
        return;
    }
    let bin = d.has("bin/rails");
    if !bin && !d.read("Gemfile").is_some_and(|g| g.contains("rails")) {
        return;
    }
    let mut c = Cand::new(Origin::Native, d, "rails", "Rails", d.show("config/application.rb"), Role::Backend);
    c.cmd = Some(if bin { "bin/rails server" } else { "bundle exec rails server" }.into());
    match dotenv_port(d, &[".env.development.local", ".env.local", ".env.development", ".env"]) {
        Some((p, why)) => {
            c.port = Some(p);
            c.env.insert("PORT".into(), p.to_string());
            c.check(Field::Port, why);
        }
        None => {
            c.port = RAILS.port;
            c.check(Field::Port, "Rails' default port");
        }
    }
    if d.has("config/credentials.yml.enc") && !d.has("config/master.key") {
        c.first(Field::Service, "set RAILS_MASTER_KEY before you start it");
    }
    c.ready_for(Some(&RAILS));
    scan.cands.push(c);
}

fn go(d: &Dir, scan: &mut Scan) {
    if !d.has("go.mod") {
        return;
    }
    let mut mains = vec![("main.go".to_string(), ".".to_string(), "go".to_string())];
    for sub in fs::subdirs(&d.file("cmd")).into_iter().take(20) {
        mains.push((format!("cmd/{sub}/main.go"), format!("./cmd/{sub}"), sub));
    }
    for (file, target, suffix) in mains {
        let Some(text) = d.read(&file) else { continue };
        if !text.contains("package main") || !GO_HTTP.is_match(&text) {
            continue;
        }
        if !super::plain_word(&suffix) {
            scan.notes.push(format!("{}: a Go server, left out: its folder name would need quoting in `go run`", d.show(&file)));
            continue;
        }
        let mut c = Cand::new(Origin::Native, d, &suffix, "Go", d.show(&file), Role::Backend);
        c.cmd = Some(format!("go run {target}"));
        let env = GO_READS_PORT.is_match(&text).then(|| dotenv_port(d, &[".env"])).flatten();
        if let Some((p, why)) = env {
            c.port = Some(p);
            c.env.insert("PORT".into(), p.to_string());
            c.check(Field::Port, why);
        } else if let Some(p) = first_port(&GO_PORT, &text) {
            c.port = Some(p);
            c.check(Field::Port, format!("from {}", d.show(&file)));
        } else {
            c.check(Field::Service, "no port found: it counts as ready after 1 s alive");
        }
        c.ready_for(Some(&GO));
        scan.cands.push(c);
    }
}

fn rust(d: &Dir, scan: &mut Scan) {
    let Some(manifest) = d.read("Cargo.toml").and_then(|t| t.parse::<toml::Table>().ok()) else { return };
    if manifest.get("package").is_none() || !d.has("src/main.rs") {
        return;
    }
    let deps = manifest.get("dependencies").and_then(|v| v.as_table());
    let Some(framework) = RUST_WEB.iter().find(|w| deps.is_some_and(|t| t.contains_key(**w))) else { return };
    let mut c = Cand::new(Origin::Native, d, "rust", &format!("Rust ({framework})"), d.show("Cargo.toml"), Role::Backend);
    c.cmd = Some("cargo run".into());
    let bins = manifest.get("bin").and_then(|b| b.as_array()).map_or(0, |a| a.len());
    if bins > 1 && manifest["package"].get("default-run").is_none() {
        c.first(Field::Cmd, "the package has several binaries: add --bin NAME");
    }
    let text = d.read("src/main.rs").unwrap_or_default();
    let rocket = (*framework == "rocket").then(|| {
        let conf = d.read("Rocket.toml").unwrap_or_default();
        let re = Regex::new(r"(?m)^\s*port\s*=\s*(\d{2,5})").unwrap();
        match first_port(&re, &conf) {
            Some(p) => (p, format!("from {}", d.show("Rocket.toml"))),
            None => (8000, "Rocket's default port".to_string()),
        }
    });
    let env = RUST_READS_PORT.is_match(&text).then(|| dotenv_port(d, &[".env"])).flatten();
    if let Some((p, why)) = env {
        c.port = Some(p);
        c.env.insert("PORT".into(), p.to_string());
        c.check(Field::Port, why);
    } else if let Some(p) = first_port(&RUST_PORT, &text) {
        c.port = Some(p);
        c.check(Field::Port, format!("from {}", d.show("src/main.rs")));
    } else if let Some((p, why)) = rocket {
        c.port = Some(p);
        c.check(Field::Port, why);
    } else {
        c.check(Field::Service, "no port found: it counts as ready after 1 s alive");
    }
    c.ready_for(Some(&RUST));
    c.timeout = Some(RUST_READY);
    scan.cands.push(c);
}
