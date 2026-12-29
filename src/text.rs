//! Plain-text output shared by the CLI and the MCP server. Kept terse on purpose:
//! every line an agent reads costs tokens.

use crate::core::{OpResult, ServiceStatus, Snapshot, State};
use crate::memory;

fn state_word(s: State) -> &'static str {
    match s {
        State::Stopped => "stopped",
        State::Starting => "starting",
        State::Running => "running",
        State::Stopping => "stopping",
        State::Failed => "failed",
    }
}

/// `shop-api running :8000 42 MB`, `shop-web failed :3000: exited with code 1`.
pub fn service_line(s: &ServiceStatus) -> String {
    let mut line = format!("{} {}", s.name, state_word(s.state));
    if let Some(p) = s.port {
        line.push_str(&format!(" :{p}"));
        if s.state == State::Running && !s.port_open {
            line.push_str(" (not answering)");
        }
    }
    if let Some(m) = s.memory_bytes.filter(|m| *m > 0) {
        line.push_str(&format!(" {}", memory::fmt(m)));
    }
    if let Some(e) = &s.error {
        line.push_str(&format!(": {e}"));
    } else if let Some(n) = &s.note {
        line.push_str(&format!(" ({n})"));
    }
    line
}

/// One line per service, for all services or for one service or group.
pub fn status(snap: &Snapshot, name: Option<&str>) -> Result<String, String> {
    let list: Vec<&ServiceStatus> = match name {
        None => snap.services.iter().collect(),
        Some(n) => {
            if let Some(s) = snap.services.iter().find(|s| s.name == n) {
                vec![s]
            } else if let Some(members) = snap.groups.get(n) {
                snap.services.iter().filter(|s| members.contains(&s.name)).collect()
            } else {
                return Err(format!("unknown service or group '{n}'"));
            }
        }
    };
    if list.is_empty() {
        return Ok("no services configured".into());
    }
    let mut lines: Vec<String> = list.iter().map(|s| service_line(s)).collect();
    if name.is_none()
        && let Some(mb) = snap.memory.budget_mb
    {
        lines.push(match &snap.memory.over {
            Some(why) => format!("memory: {why}"),
            None => format!("memory: {} of {} budget", memory::fmt(snap.memory.used_bytes), memory::fmt(mb.saturating_mul(memory::MIB))),
        });
    }
    // Only users get a restore offer; agents' snapshots carry none.
    if name.is_none() {
        if snap.restore.restoring {
            lines.push("restoring the previous session…".into());
        } else if !snap.restore.offer.is_empty() {
            lines.push(format!("previous session not restored: {} (portkeep restore)", snap.restore.offer.join(", ")));
        }
    }
    Ok(lines.join("\n"))
}

fn cut(line: &str, max: usize) -> String {
    match line.char_indices().nth(max) {
        Some((i, _)) => format!("{} …", &line[..i]),
        None => line.to_string(),
    }
}

/// Result lines of start/stop/restart; a failure is followed by its log tail,
/// each line cut to `max_line` characters.
pub fn ops(results: &[OpResult], max_line: usize) -> String {
    let mut out = Vec::new();
    for r in results {
        out.push(r.line.clone());
        // PortKeep's own markers ("── start …") repeat what the line already says.
        out.extend(r.log_tail.iter().filter(|l| !l.starts_with("── ")).map(|l| format!("  {}", cut(l, max_line))));
    }
    out.join("\n")
}

/// Log lines, each cut to `max_line` characters.
pub fn logs(lines: &[String], max_line: usize) -> String {
    if lines.is_empty() {
        return "(no output)".into();
    }
    lines.iter().map(|l| cut(l, max_line)).collect::<Vec<_>>().join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Kind;
    use std::collections::BTreeMap;

    fn svc(name: &str, state: State, port: Option<u16>, port_open: bool, error: Option<&str>) -> ServiceStatus {
        ServiceStatus {
            name: name.into(),
            kind: Kind::Process,
            state,
            port,
            port_open,
            pid: None,
            uptime_secs: None,
            error: error.map(String::from),
            cause: None,
            note: None,
            quiet: false,
            held_by: None,
            changed: false,
            freed: false,
            needs: vec![],
            groups: vec![],
            keep_alive: false,
            source: String::new(),
            memory_bytes: None,
            last_used_secs: None,
        }
    }

    fn snap() -> Snapshot {
        let mut groups = BTreeMap::new();
        groups.insert("shop".to_string(), vec!["shop-api".to_string(), "shop-web".to_string()]);
        Snapshot {
            services: vec![
                svc("db", State::Stopped, None, false, None),
                svc("shop-api", State::Running, Some(8000), true, None),
                svc("shop-web", State::Failed, Some(3000), false, Some("exited with code 1")),
            ],
            groups,
            ..Default::default()
        }
    }

    #[test]
    fn restore_offer_is_listed_after_all_services_only() {
        let mut s = snap();
        s.restore.offer = vec!["db".into(), "shop-web".into()];
        let all = status(&s, None).unwrap();
        assert_eq!(all.lines().last().unwrap(), "previous session not restored: db, shop-web (portkeep restore)");
        assert_eq!(status(&s, Some("db")).unwrap(), "db stopped");
    }

    #[test]
    fn status_lines() {
        assert_eq!(
            status(&snap(), None).unwrap(),
            "db stopped\nshop-api running :8000\nshop-web failed :3000: exited with code 1"
        );
        assert_eq!(status(&snap(), Some("shop")).unwrap().lines().count(), 2);
        assert_eq!(status(&snap(), Some("db")).unwrap(), "db stopped");
        assert!(status(&snap(), Some("nope")).is_err());
    }

    #[test]
    fn memory_on_service_lines_and_budget_after_all() {
        let mut s = snap();
        s.services[1].memory_bytes = Some(42 * memory::MIB);
        assert_eq!(status(&s, Some("shop-api")).unwrap(), "shop-api running :8000 42 MB");
        // No budget: no memory line.
        assert_eq!(status(&s, None).unwrap().lines().count(), 3);
        s.memory.budget_mb = Some(512);
        s.memory.used_bytes = 42 * memory::MIB;
        assert_eq!(status(&s, None).unwrap().lines().last().unwrap(), "memory: 42 MB of 512 MB budget");
        s.memory.over = Some("over the 512 MB budget: 700 MB in use, 600 MB of it can't be stopped; nothing was stopped".into());
        assert!(status(&s, None).unwrap().lines().last().unwrap().starts_with("memory: over the 512 MB budget"));
        assert_eq!(status(&s, Some("shop")).unwrap().lines().count(), 2, "no memory line for one service or group");
    }

    #[test]
    fn running_but_silent_port_is_flagged() {
        let s = svc("api", State::Running, Some(8000), false, None);
        assert_eq!(service_line(&s), "api running :8000 (not answering)");
    }

    #[test]
    fn failure_shows_log_tail_without_markers() {
        let r = OpResult {
            name: "api".into(),
            ok: false,
            line: "failed api: exited with code 1 during startup".into(),
            log_tail: vec!["── start: npm run dev (pid 1) ──".into(), "Error: no DB".into(), "── exited with code 1 ──".into()],
            budget: false,
            kept_for: vec![],
        };
        assert_eq!(ops(std::slice::from_ref(&r), 300), "failed api: exited with code 1 during startup\n  Error: no DB");
        assert_eq!(ops(&[r], 5), "failed api: exited with code 1 during startup\n  Error …");
    }

    #[test]
    fn long_log_lines_are_cut() {
        assert_eq!(logs(&["abcdef".into()], 3), "abc …");
        assert_eq!(logs(&[], 3), "(no output)");
    }
}
