//! Docker adapter. Shells out to the `docker` CLI so it works with Docker Desktop,
//! Colima, OrbStack and Linux daemons alike. Failures come back as one-line messages.

use crate::config::{Kind, Service};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;
use tokio::process::Command;

const QUICK: Duration = Duration::from_secs(20);
/// `compose up` may build or pull images.
const SLOW: Duration = Duration::from_secs(600);

pub struct Output {
    pub stdout: String,
    pub stderr: String,
}

async fn exec(args: &[String], cwd: Option<&Path>, limit: Duration) -> Result<Output, String> {
    let mut c = Command::new("docker");
    c.args(args).stdin(Stdio::null()).kill_on_drop(true);
    #[cfg(windows)]
    c.creation_flags(crate::proc::CREATE_NO_WINDOW);
    if let Some(d) = cwd {
        c.current_dir(d);
    }
    let verb = args.iter().find(|a| !a.starts_with('-') && *a != "compose").cloned().unwrap_or_default();
    let out = match tokio::time::timeout(limit, c.output()).await {
        Err(_) => return Err(format!("docker {verb} timed out after {}s", limit.as_secs())),
        Ok(Err(e)) if e.kind() == std::io::ErrorKind::NotFound => return Err("Docker is not installed".into()),
        Ok(Err(e)) => return Err(format!("could not run docker: {e}")),
        Ok(Ok(o)) => o,
    };
    let stdout = String::from_utf8_lossy(&out.stdout).into_owned();
    let stderr = String::from_utf8_lossy(&out.stderr).into_owned();
    if out.status.success() { Ok(Output { stdout, stderr }) } else { Err(clean_error(&stderr, &stdout)) }
}

/// Messages the docker CLI prints when the daemon is unreachable, across versions.
const DAEMON_DOWN: &[&str] = &[
    "cannot connect to the docker daemon",
    "is the docker daemon running",
    "docker daemon is not running",
    "error during connect",
    "failed to connect to the docker api",
    "check if the path is correct and if the daemon is running",
];

fn clean_error(stderr: &str, stdout: &str) -> String {
    let all = format!("{stderr}\n{stdout}");
    let lower = all.to_lowercase();
    if DAEMON_DOWN.iter().any(|p| lower.contains(p)) {
        return "Docker is not running".into();
    }
    let line = all.lines().rev().map(str::trim).find(|l| !l.is_empty()).unwrap_or("docker failed");
    let mut line = line;
    for prefix in ["Error response from daemon: ", "Error: ", "error: "] {
        line = line.strip_prefix(prefix).unwrap_or(line);
    }
    line.to_string()
}

fn is_missing(err: &str) -> bool {
    let e = err.to_lowercase();
    e.contains("no such object") || e.contains("no such container")
}

fn compose_base(file: &Path) -> (Vec<String>, PathBuf) {
    let dir = file.parent().map(Path::to_path_buf).unwrap_or_default();
    (vec!["compose".into(), "-f".into(), file.display().to_string()], dir)
}

fn s(v: &[&str]) -> Vec<String> {
    v.iter().map(|x| x.to_string()).collect()
}

pub async fn start(svc: &Service) -> Result<(), String> {
    match svc.kind {
        Kind::Docker => exec(&s(&["start", svc.container.as_deref().unwrap_or_default()]), None, QUICK).await.map(|_| ()),
        Kind::Compose => {
            let (mut a, dir) = compose_base(svc.compose_file.as_deref().unwrap_or(Path::new("")));
            a.extend(s(&["up", "-d", svc.compose_service.as_deref().unwrap_or_default()]));
            exec(&a, Some(&dir), SLOW).await.map(|_| ())
        }
        Kind::Process => Err("not a docker service".into()),
    }
}

pub async fn stop(svc: &Service) -> Result<(), String> {
    let t = svc.stop_timeout.as_secs().to_string();
    let limit = svc.stop_timeout + QUICK;
    match svc.kind {
        Kind::Docker => exec(&s(&["stop", "-t", &t, svc.container.as_deref().unwrap_or_default()]), None, limit).await.map(|_| ()),
        Kind::Compose => {
            let (mut a, dir) = compose_base(svc.compose_file.as_deref().unwrap_or(Path::new("")));
            a.extend(s(&["stop", "-t", &t, svc.compose_service.as_deref().unwrap_or_default()]));
            exec(&a, Some(&dir), limit).await.map(|_| ())
        }
        Kind::Process => Err("not a docker service".into()),
    }
}

/// Recent logs, stdout and stderr merged in time order. `since` is a unix timestamp in seconds.
pub async fn logs(svc: &Service, tail: usize, since: Option<u64>) -> Result<String, String> {
    let mut extra = vec!["--timestamps".to_string(), "--tail".to_string(), tail.to_string()];
    if let Some(ts) = since {
        extra.push("--since".into());
        extra.push(ts.to_string());
    }
    let out = match svc.kind {
        Kind::Docker => {
            let mut a = s(&["logs"]);
            a.extend(extra);
            a.push(svc.container.clone().unwrap_or_default());
            exec(&a, None, QUICK).await?
        }
        Kind::Compose => {
            let (mut a, dir) = compose_base(svc.compose_file.as_deref().unwrap_or(Path::new("")));
            a.extend(s(&["logs", "--no-color", "--no-log-prefix"]));
            a.extend(extra);
            a.push(svc.compose_service.clone().unwrap_or_default());
            exec(&a, Some(&dir), QUICK).await?
        }
        Kind::Process => return Err("not a docker service".into()),
    };
    Ok(merge_by_timestamp(&out.stdout, &out.stderr))
}

/// Sort key for an RFC 3339 timestamp with a variable-length fraction
/// ("…:42.12Z" sorts before "…:42.123Z").
fn ts_key(ts: &str) -> String {
    let ts = ts.trim_end_matches('Z');
    match ts.split_once('.') {
        Some((secs, frac)) => format!("{secs}.{frac:0<9}"),
        None => format!("{ts}.000000000"),
    }
}

/// Interleave the two streams by their `--timestamps` prefix, then drop the prefix.
fn merge_by_timestamp(stdout: &str, stderr: &str) -> String {
    let mut lines: Vec<(String, &str)> = stdout
        .lines()
        .chain(stderr.lines())
        .map(|l| match l.split_once(' ') {
            Some((ts, rest)) if ts.len() >= 20 && ts.as_bytes()[4] == b'-' => (ts_key(ts), rest),
            _ => (String::new(), l),
        })
        .collect();
    lines.sort_by(|a, b| a.0.cmp(&b.0));
    let mut out = String::new();
    for (_, l) in lines {
        out.push_str(l);
        out.push('\n');
    }
    out
}

#[derive(Debug, Clone)]
pub struct CState {
    pub running: bool,
    pub exit_code: i64,
    /// "starting" | "healthy" | "unhealthy" when the image defines a HEALTHCHECK.
    pub health: Option<String>,
}

impl CState {
    fn parse(running: bool, code: &str, health: &str) -> CState {
        let health = health.trim();
        CState {
            running,
            exit_code: code.trim().parse().unwrap_or(0),
            health: (!health.is_empty()).then(|| health.to_string()),
        }
    }

    /// Higher is better: down, unhealthy, still starting, up.
    fn fitness(&self) -> u8 {
        match self.health.as_deref() {
            _ if !self.running => 0,
            Some("unhealthy") => 1,
            Some("starting") => 2,
            _ => 3,
        }
    }
}

/// State of a single container; `Ok(None)` when it does not exist.
pub async fn inspect(container: &str) -> Result<Option<CState>, String> {
    let format = "{{.State.Running}}|{{.State.ExitCode}}|{{if .State.Health}}{{.State.Health.Status}}{{end}}";
    // --type container: never match an image, network or volume with the same name.
    let a = s(&["inspect", "--type", "container", "--format", format, container]);
    match exec(&a, None, QUICK).await {
        Ok(o) => Ok(parse_state(o.stdout.trim())),
        Err(e) if is_missing(&e) => Ok(None),
        Err(e) => Err(e),
    }
}

fn parse_state(line: &str) -> Option<CState> {
    let mut p = line.splitn(3, '|');
    let (running, code) = (p.next()?, p.next()?);
    Some(CState::parse(running == "true", code, p.next().unwrap_or("")))
}

/// States of all services in a compose file, keyed by compose service name.
pub async fn compose_ps(file: &Path) -> Result<HashMap<String, CState>, String> {
    let (mut a, dir) = compose_base(file);
    let format = "{{.Service}}|{{.State}}|{{.ExitCode}}|{{.Health}}|{{.Label \"com.docker.compose.oneoff\"}}";
    a.extend(s(&["ps", "-a", "--format", format]));
    Ok(parse_compose_ps(&exec(&a, Some(&dir), QUICK).await?.stdout))
}

/// `SERVICE|STATE|EXIT CODE|HEALTH|ONE-OFF`, one line per container. `ps -a` also lists what
/// `docker compose run` left behind, under the name of the service: those say nothing about
/// the service itself. Of several containers (a scaled service), the fittest speaks for it.
fn parse_compose_ps(text: &str) -> HashMap<String, CState> {
    let mut map: HashMap<String, CState> = HashMap::new();
    for line in text.lines() {
        let mut p = line.trim().splitn(5, '|');
        let (Some(svc), Some(state), Some(code)) = (p.next(), p.next(), p.next()) else { continue };
        let (health, oneoff) = (p.next().unwrap_or(""), p.next().unwrap_or(""));
        let st = CState::parse(state == "running", code, health);
        if oneoff.eq_ignore_ascii_case("true") || map.get(svc).is_some_and(|c| c.fitness() >= st.fitness()) {
            continue;
        }
        map.insert(svc.to_string(), st);
    }
    map
}

/// Memory use of every running container: `(full id, name, bytes)`. Takes about two
/// seconds (the CLI waits for a second sample). All containers at once, because a
/// single missing name makes `docker stats NAME…` fail for every name.
pub async fn stats() -> Result<Vec<(String, String, u64)>, String> {
    let a = s(&["stats", "--no-stream", "--no-trunc", "--format", "{{.ID}}|{{.Name}}|{{.MemUsage}}"]);
    Ok(parse_stats(&exec(&a, None, QUICK).await?.stdout))
}

/// `ID|NAME|USED / LIMIT` (Linux and macOS); Windows prints only the used size.
fn parse_stats(text: &str) -> Vec<(String, String, u64)> {
    text.lines()
        .filter_map(|l| {
            let mut p = l.trim().splitn(3, '|');
            let (id, name, usage) = (p.next()?, p.next()?, p.next()?);
            let used = crate::memory::parse_size(usage.split(" / ").next()?)?;
            Some((id.to_string(), name.to_string(), used))
        })
        .collect()
}

/// Running containers, one per line, tab-separated: names, image, published ports, then
/// the compose project, service, config files and folder (empty outside compose), and the id.
pub async fn running_containers() -> Result<String, String> {
    let format = [
        "{{.Names}}",
        "{{.Image}}",
        "{{.Ports}}",
        "{{.Label \"com.docker.compose.project\"}}",
        "{{.Label \"com.docker.compose.service\"}}",
        "{{.Label \"com.docker.compose.project.config_files\"}}",
        "{{.Label \"com.docker.compose.project.working_dir\"}}",
        "{{.ID}}",
    ]
    .join("\t");
    Ok(exec(&s(&["ps", "--no-trunc", "--format", &format]), None, Duration::from_secs(5)).await?.stdout)
}

/// Short ids of all containers that a compose file leads to when it is all that Compose is
/// given, as PortKeep does.
pub async fn compose_leads_to(file: &Path) -> Result<Vec<String>, String> {
    let (mut a, dir) = compose_base(file);
    a.extend(s(&["ps", "-a", "--format", "{{.ID}}"]));
    let out = exec(&a, Some(&dir), QUICK).await?;
    Ok(out.stdout.lines().map(|l| l.trim().to_string()).filter(|l| !l.is_empty()).collect())
}

/// Ids of the running containers of each service in a compose file (several when scaled).
pub async fn compose_ids(file: &Path) -> Result<HashMap<String, Vec<String>>, String> {
    let (mut a, dir) = compose_base(file);
    a.extend(s(&["ps", "--format", "{{.Service}}|{{.ID}}"]));
    let out = exec(&a, Some(&dir), QUICK).await?;
    let mut map: HashMap<String, Vec<String>> = HashMap::new();
    for line in out.stdout.lines() {
        if let Some((svc, id)) = line.trim().split_once('|') {
            map.entry(svc.to_string()).or_default().push(id.to_string());
        }
    }
    Ok(map)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_stats_lines() {
        let rows = parse_stats("abc123|shop-db|28.44MiB / 7.75GiB\ndef456|idle|0B / 0B\ngarbage\nx|y|--\n");
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].0, "abc123");
        assert_eq!(rows[0].1, "shop-db");
        assert_eq!(rows[0].2, (28.44 * 1024.0 * 1024.0_f64).round() as u64);
        assert_eq!(rows[1].2, 0);
    }

    #[test]
    fn daemon_down_is_one_clear_line() {
        let e = clean_error("Cannot connect to the Docker daemon at unix:///var/run/docker.sock. Is the docker daemon running?\n", "");
        assert_eq!(e, "Docker is not running");
    }

    #[test]
    fn docker_29_daemon_down_is_recognised() {
        let e = clean_error("failed to connect to the docker API at unix:///x.sock; check if the path is correct and if the daemon is running: dial unix /x.sock: connect: no such file or directory\n", "");
        assert_eq!(e, "Docker is not running");
    }

    #[test]
    fn missing_container_in_any_case() {
        assert!(is_missing(&clean_error("error: no such object: ghost\n", "")));
        assert!(is_missing("No such container: ghost"));
    }

    #[test]
    fn merges_streams_by_time() {
        let out = "2026-12-21T09:40:42.5Z access 2\n2026-12-21T09:40:42.12Z access 1\n";
        let err = "2026-12-21T09:40:42.123Z error A\n";
        assert_eq!(merge_by_timestamp(out, err), "access 1\nerror A\naccess 2\n");
    }

    #[test]
    fn daemon_errors_are_trimmed() {
        let e = clean_error("Error response from daemon: No such container: shop-db\nError: failed to start containers: shop-db\n", "");
        assert_eq!(e, "failed to start containers: shop-db");
    }

    #[test]
    fn parses_inspect_line() {
        let st = parse_state("true|0|").unwrap();
        assert!(st.running && st.health.is_none());
        let st = parse_state("false|137|unhealthy").unwrap();
        assert!(!st.running && st.exit_code == 137 && st.health.as_deref() == Some("unhealthy"));
    }

    #[test]
    fn compose_run_leftovers_do_not_speak_for_the_service() {
        let map = parse_compose_ps("web|running|0|healthy|False\nweb|exited|3||True\nshell|exited|1||True\n");
        assert!(map["web"].running && map["web"].health.as_deref() == Some("healthy"));
        assert!(!map.contains_key("shell"));
    }

    #[test]
    fn the_fittest_container_of_a_scaled_service_speaks_for_it_in_any_order() {
        let worst_first = ["web|exited|1||False", "web|running|0|unhealthy|False", "web|running|0|starting|False", "web|running|0|healthy|False"];
        for pair in worst_first.windows(2) {
            let (a, b) = (parse_compose_ps(&pair.join("\n")), parse_compose_ps(&format!("{}\n{}", pair[1], pair[0])));
            let best = pair[1].split('|').nth(3);
            assert!(a["web"].running && a["web"].health.as_deref() == best, "{pair:?}");
            assert!(b["web"].running && b["web"].health.as_deref() == best, "{pair:?}");
        }
        let map = parse_compose_ps("web|exited|137||False\n\ngarbage\n");
        assert!(map.len() == 1 && !map["web"].running && map["web"].exit_code == 137);
    }
}
