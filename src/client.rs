//! Thin client of the running core, shared by the CLI and the MCP server.
//! Every command returns the same plain text whichever front end asked:
//! `Ok` for success, `Err` for a failure (one line, plus a log tail where useful).

use crate::api::{AGENT_HEADER, CLIENT_HEADER};
use crate::core::{OpResult, Snapshot};
use crate::text;
use serde::Deserialize;
use std::path::Path;
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

pub const NOT_RUNNING: &str = "PortKeep is not running. Start it with: portkeep serve";

pub struct Client {
    pub port: u16,
    /// Requests are marked as coming from an AI agent (MCP), which hides `ai = false` services.
    pub agent: bool,
}

pub struct Reply {
    pub status: u16,
    pub body: String,
}

/// The core's API port: `--port`, else `[settings] api_port` in the config, else the default.
pub fn resolve_port(config: &Path, flag: Option<u16>) -> u16 {
    #[derive(Deserialize)]
    struct File {
        settings: Option<Settings>,
    }
    #[derive(Deserialize)]
    struct Settings {
        api_port: Option<u16>,
    }
    flag.or_else(|| {
        let text = std::fs::read_to_string(config).ok()?;
        toml::from_str::<File>(&text).ok()?.settings?.api_port
    })
    .unwrap_or(crate::config::DEFAULT_API_PORT)
}

/// Percent-encode everything outside the URL-unreserved set.
pub fn escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

pub fn logs_path(name: &str, lines: usize, grep: Option<&str>) -> String {
    let mut path = format!("/api/logs/{}?lines={lines}", escape(name));
    if let Some(g) = grep.filter(|g| !g.is_empty()) {
        path.push_str(&format!("&grep={}", escape(g)));
    }
    path
}

impl Client {
    async fn request(&self, method: &str, path: &str) -> Result<Reply, String> {
        // Reads are quick; actions block until services are ready (compose up may build images).
        let limit = if method == "GET" { Duration::from_secs(15) } else { Duration::from_secs(15 * 60) };
        let addr = ("127.0.0.1", self.port);
        let mut stream = match tokio::time::timeout(Duration::from_secs(2), TcpStream::connect(addr)).await {
            Ok(Ok(s)) => s,
            _ => return Err(NOT_RUNNING.into()),
        };
        // HTTP/1.0 keeps the reply simple: no chunking, connection closes at the end.
        let mut req = format!(
            "{method} {path} HTTP/1.0\r\nHost: 127.0.0.1:{}\r\n{CLIENT_HEADER}: 1\r\nContent-Length: 0\r\n",
            self.port
        );
        if self.agent {
            req.push_str(&format!("{AGENT_HEADER}: 1\r\n"));
        }
        req.push_str("\r\n");
        let unexpected = || format!("unexpected reply on 127.0.0.1:{} (is another program using that port?)", self.port);
        stream.write_all(req.as_bytes()).await.map_err(|_| unexpected())?;
        let mut buf = Vec::new();
        match tokio::time::timeout(limit, stream.read_to_end(&mut buf)).await {
            Ok(Ok(_)) => {}
            Ok(Err(_)) => return Err(unexpected()),
            Err(_) => return Err(format!("no reply from 127.0.0.1:{} after {}s", self.port, limit.as_secs())),
        }
        let text = String::from_utf8_lossy(&buf);
        let (head, body) = text.split_once("\r\n\r\n").ok_or_else(unexpected)?;
        let status = head.split_whitespace().nth(1).and_then(|c| c.parse().ok()).ok_or_else(unexpected)?;
        Ok(Reply { status, body: body.to_string() })
    }

    pub async fn get(&self, path: &str) -> Result<Reply, String> {
        self.request("GET", path).await
    }

    pub async fn post(&self, path: &str) -> Result<Reply, String> {
        self.request("POST", path).await
    }

    fn parse<T: for<'de> Deserialize<'de>>(&self, r: &Reply) -> Result<T, String> {
        serde_json::from_str(&r.body)
            .map_err(|_| format!("unexpected reply on 127.0.0.1:{} (HTTP {})", self.port, r.status))
    }

    pub async fn status(&self, name: Option<&str>) -> Result<String, String> {
        let r = self.get("/api/status").await?;
        let snap: Snapshot = self.parse(&r)?;
        text::status(&snap, name)
    }

    /// Status as JSON, narrowed to one service or group when `name` is given.
    pub async fn status_json(&self, name: Option<&str>) -> Result<String, String> {
        let r = self.get("/api/status").await?;
        let Some(name) = name else { return Ok(r.body) };
        let mut snap: Snapshot = self.parse(&r)?;
        let keep: Vec<String> = if snap.services.iter().any(|s| s.name == name) {
            vec![name.to_string()]
        } else if let Some(m) = snap.groups.get(name) {
            m.clone()
        } else {
            return Err(format!("unknown service or group '{name}'"));
        };
        snap.services.retain(|s| keep.contains(&s.name));
        snap.groups.retain(|g, _| g == name);
        serde_json::to_string(&snap).map_err(|e| e.to_string())
    }

    /// `verb` is start, stop or restart. Blocks until the core has finished.
    /// Log-tail lines of a failure are cut to `max_line` characters.
    pub async fn action(&self, verb: &str, name: &str, max_line: usize) -> Result<String, String> {
        self.op(&format!("/api/{verb}/{}", escape(name)), max_line).await
    }

    /// `start --all` or `stop --all`.
    pub async fn all(&self, verb: &str, max_line: usize) -> Result<String, String> {
        let out = self.op(&format!("/api/{verb}-all"), max_line).await?;
        Ok(if out.is_empty() { format!("nothing to {verb}") } else { out })
    }

    /// Start the services of the previous session that are not running yet.
    pub async fn restore(&self) -> Result<String, String> {
        let out = self.op("/api/restore", usize::MAX).await?;
        Ok(if out.is_empty() { "nothing to restore".into() } else { out })
    }

    async fn op(&self, path: &str, max_line: usize) -> Result<String, String> {
        #[derive(Deserialize)]
        struct OpReply {
            ok: bool,
            #[serde(default)]
            results: Vec<OpResult>,
            error: Option<String>,
        }
        let r = self.post(path).await?;
        let reply: OpReply = self.parse(&r)?;
        if let Some(e) = reply.error {
            return Err(e);
        }
        let out = text::ops(&reply.results, max_line);
        if reply.ok { Ok(out) } else { Err(out) }
    }

    pub async fn logs(&self, name: &str, lines: usize, grep: Option<&str>, max_line: usize) -> Result<String, String> {
        #[derive(Deserialize)]
        struct LogReply {
            lines: Option<Vec<String>>,
            error: Option<String>,
        }
        let r = self.get(&logs_path(name, lines, grep)).await?;
        let reply: LogReply = self.parse(&r)?;
        match (reply.lines, reply.error) {
            (_, Some(e)) => Err(e),
            (Some(l), None) => Ok(text::logs(&l, max_line)),
            (None, None) => Err(format!("unexpected reply on 127.0.0.1:{}", self.port)),
        }
    }

    /// Reload the running core's config if it runs with `config`, and say what happened.
    pub async fn reload_if_running(&self, config: &Path) -> String {
        #[derive(Deserialize)]
        struct Status {
            config_path: String,
        }
        #[derive(Deserialize)]
        struct Reload {
            ok: bool,
            #[serde(default)]
            notes: Vec<String>,
            error: Option<String>,
        }
        let status: Status = match self.get("/api/status").await.and_then(|r| self.parse(&r)) {
            Ok(s) => s,
            Err(e) if e == NOT_RUNNING => return "PortKeep is not running; it loads them when it starts".into(),
            Err(e) => return format!("not reloaded: {e}"),
        };
        let key = crate::config::file_key;
        if key(Path::new(&status.config_path)) != key(config) {
            return format!("not reloaded: PortKeep on port {} uses {}", self.port, status.config_path);
        }
        match self.post("/api/reload").await.and_then(|r| self.parse::<Reload>(&r)) {
            Ok(r) if r.ok => std::iter::once("PortKeep reloaded its config".to_string()).chain(r.notes).collect::<Vec<_>>().join("\n"),
            Ok(r) => format!("PortKeep did not reload: {}", r.error.unwrap_or_default()),
            Err(e) => format!("not reloaded: {e}"),
        }
    }

    /// The raw JSON body, for `--json`. A failed request or operation is an `Err`.
    pub async fn raw(&self, method: &str, path: &str) -> Result<String, String> {
        let r = self.request(method, path).await?;
        let failed = r.status >= 400
            || serde_json::from_str::<serde_json::Value>(&r.body).is_ok_and(|v| v.get("ok") == Some(&false.into()));
        if failed { Err(r.body) } else { Ok(r.body) }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn escapes_paths_and_queries() {
        assert_eq!(escape("shop-api"), "shop-api");
        assert_eq!(escape("error|warn"), "error%7Cwarn");
        assert_eq!(escape("a/b?c"), "a%2Fb%3Fc");
    }

    #[test]
    fn port_comes_from_flag_then_config_then_default() {
        let dir = std::env::temp_dir().join(format!("pk-port-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let cfg = dir.join("c.toml");
        std::fs::write(&cfg, "[settings]\napi_port = 9123\n[services.x]\ncmd = \"y\"\n").unwrap();
        assert_eq!(resolve_port(&cfg, Some(1)), 1);
        assert_eq!(resolve_port(&cfg, None), 9123);
        assert_eq!(resolve_port(&dir.join("missing.toml"), None), crate::config::DEFAULT_API_PORT);
        std::fs::remove_dir_all(&dir).ok();
    }
}
