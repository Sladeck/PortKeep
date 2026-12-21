//! Memory use of services, port traffic, and the memory budget's stop plan.
//!
//! Measuring shells out to `ps` (process trees) and reads the TCP table (`netstat`
//! on macOS and BSD, `/proc/net/tcp*` on Linux). Container memory comes from
//! `docker stats`, in `docker.rs`. The plan itself is a pure function, so the stop
//! order and the exclusions can be tested without starting anything.

use crate::config::Config;
use std::collections::BTreeSet;
use std::time::Instant;

pub const MIB: u64 = 1024 * 1024;

/// One row of the process table.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ProcRow {
    pub pid: u32,
    pub ppid: u32,
    pub pgid: u32,
    /// Resident set size in bytes.
    pub rss: u64,
}

/// Every process with its parent, group and resident size. `None` where `ps` is
/// unavailable (Windows) or fails.
#[cfg(unix)]
pub async fn process_table() -> Option<Vec<ProcRow>> {
    let out = tokio::process::Command::new("ps")
        .args(["-A", "-o", "pid=,ppid=,pgid=,rss="])
        .stdin(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .output()
        .await
        .ok()?;
    out.status.success().then(|| parse_ps(&String::from_utf8_lossy(&out.stdout)))
}

#[cfg(not(unix))]
pub async fn process_table() -> Option<Vec<ProcRow>> {
    None
}

/// `ps -o pid=,ppid=,pgid=,rss=`: four numbers per line, rss in KiB (macOS and Linux).
fn parse_ps(text: &str) -> Vec<ProcRow> {
    text.lines()
        .filter_map(|l| {
            let mut it = l.split_whitespace().map(|f| f.parse::<u64>().ok());
            let (pid, ppid, pgid, rss) = (it.next()??, it.next()??, it.next()??, it.next()??);
            Some(ProcRow { pid: pid as u32, ppid: ppid as u32, pgid: pgid as u32, rss: rss * 1024 })
        })
        .collect()
}

/// Resident memory of a service's process tree: the members of the group `root`
/// leads, plus descendants of `root` that left the group (the same set a stop reaches).
/// Shared pages are counted once per process, so this overstates what the tree costs.
pub fn tree_bytes(rows: &[ProcRow], root: u32) -> u64 {
    let mut tree: BTreeSet<u32> = rows.iter().filter(|r| r.pgid == root || r.pid == root).map(|r| r.pid).collect();
    let mut frontier: Vec<u32> = tree.iter().copied().collect();
    while let Some(parent) = frontier.pop() {
        for r in rows.iter().filter(|r| r.ppid == parent) {
            if tree.insert(r.pid) {
                frontier.push(r.pid);
            }
        }
    }
    rows.iter().filter(|r| tree.contains(&r.pid)).map(|r| r.rss).sum()
}

/// A size as `docker stats` prints it: "28.44MiB", "512KiB", "0B", or decimal "1.2GB".
pub fn parse_size(s: &str) -> Option<u64> {
    let s = s.trim();
    let split = s.find(|c: char| !(c.is_ascii_digit() || c == '.')).unwrap_or(s.len());
    let (num, unit) = s.split_at(split);
    let num: f64 = num.parse().ok()?;
    let factor: f64 = match unit.trim() {
        "B" | "" => 1.0,
        "KiB" => 1024.0,
        "MiB" => 1024f64.powi(2),
        "GiB" => 1024f64.powi(3),
        "TiB" => 1024f64.powi(4),
        "kB" | "KB" => 1e3,
        "MB" => 1e6,
        "GB" => 1e9,
        "TB" => 1e12,
        _ => return None,
    };
    Some((num * factor).round() as u64)
}

/// "820 KB", "4.2 MB", "42 MB", "1.5 GB". Binary units, named the way people read them.
pub fn fmt(bytes: u64) -> String {
    let mb = bytes as f64 / MIB as f64;
    if mb < 1.0 {
        format!("{} KB", bytes / 1024)
    } else if mb < 10.0 {
        format!("{mb:.1} MB")
    } else if mb < 1024.0 {
        format!("{mb:.0} MB")
    } else {
        format!("{:.1} GB", mb / 1024.0)
    }
}

/// "12s", "5m", "3h", "2d".
pub fn fmt_ago(secs: u64) -> String {
    match secs {
        0..60 => format!("{secs}s"),
        60..3600 => format!("{}m", secs / 60),
        3600..86400 => format!("{}h", secs / 3600),
        _ => format!("{}d", secs / 86400),
    }
}

/// Local ports with an established TCP connection, so a service whose port has one
/// is in use. `None` where the table cannot be read.
pub async fn busy_ports() -> Option<BTreeSet<u16>> {
    #[cfg(target_os = "linux")]
    {
        let mut ports = BTreeSet::new();
        let mut read_any = false;
        for f in ["/proc/net/tcp", "/proc/net/tcp6"] {
            if let Ok(text) = tokio::fs::read_to_string(f).await {
                read_any = true;
                ports.extend(parse_proc_net_tcp(&text));
            }
        }
        read_any.then_some(ports)
    }
    #[cfg(all(unix, not(target_os = "linux")))]
    {
        let out = tokio::process::Command::new("netstat")
            .args(["-an", "-p", "tcp"])
            .stdin(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .output()
            .await
            .ok()?;
        out.status.success().then(|| parse_netstat(&String::from_utf8_lossy(&out.stdout)))
    }
    #[cfg(not(unix))]
    {
        None
    }
}

/// BSD `netstat -an -p tcp`: local address is the 4th column, port after the last dot.
#[cfg_attr(target_os = "linux", allow(dead_code))]
fn parse_netstat(text: &str) -> BTreeSet<u16> {
    text.lines()
        .filter_map(|l| {
            let f: Vec<&str> = l.split_whitespace().collect();
            if f.len() < 6 || !f[0].starts_with("tcp") || f[5] != "ESTABLISHED" {
                return None;
            }
            f[3].rsplit_once('.')?.1.parse().ok()
        })
        .collect()
}

/// Linux `/proc/net/tcp`: `sl local rem st …`, local as `HEXIP:HEXPORT`, state 01 = established.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
fn parse_proc_net_tcp(text: &str) -> BTreeSet<u16> {
    text.lines()
        .skip(1)
        .filter_map(|l| {
            let f: Vec<&str> = l.split_whitespace().collect();
            if f.len() < 4 || f[3] != "01" {
                return None;
            }
            u16::from_str_radix(f[1].rsplit_once(':')?.1, 16).ok()
        })
        .collect()
}

// ---- the budget plan ---------------------------------------------------------

/// A service as the budget sees it.
#[derive(Debug, Clone)]
pub struct Entry {
    pub name: String,
    /// Holds memory: running, starting or stopping.
    pub active: bool,
    /// Running, so the budget may stop it.
    pub running: bool,
    /// Last measured bytes; 0 when not measured yet.
    pub mem: u64,
    /// `None`: not used since PortKeep started, which counts as least recently used.
    pub last_used: Option<Instant>,
}

#[derive(Debug, PartialEq, Eq)]
pub enum Plan {
    /// Within budget: nothing to stop.
    Fits,
    /// Stop these, in this order (dependents before what they need).
    Stop(Vec<String>),
    /// Stopping everything allowed would still leave `floor` bytes of `total`: stop nothing.
    Impossible { total: u64, floor: u64 },
}

/// What to stop so that the active services, plus `extra` bytes about to start,
/// fit in `budget`. Least recently used first; among equals the larger one first,
/// then by name. Never stops:
/// - a `keep_alive` service, or one in `protect` (the service being started and
///   what it needs, starts in progress, the most recently used service);
/// - a service that an active service not being stopped needs, directly or not;
/// - a service that is not running (starting, stopping, failed) or not measured.
pub fn plan(cfg: &Config, entries: &[Entry], budget: u64, extra: u64, protect: &BTreeSet<String>) -> Plan {
    let total: u64 = entries.iter().filter(|e| e.active).map(|e| e.mem).sum::<u64>() + extra;
    if total <= budget {
        return Plan::Fits;
    }
    let keep_alive = |n: &str| cfg.services.get(n).is_some_and(|s| s.keep_alive);
    let mut left = total;
    let mut order: Vec<String> = Vec::new();
    while left > budget {
        let needed: BTreeSet<String> = entries
            .iter()
            .filter(|e| e.active && !order.contains(&e.name))
            .flat_map(|e| cfg.start_order(std::slice::from_ref(&e.name)).into_iter().filter(move |n| *n != e.name))
            .collect();
        let pick = entries
            .iter()
            .filter(|e| {
                e.running
                    && e.mem > 0
                    && !order.contains(&e.name)
                    && !protect.contains(&e.name)
                    && !keep_alive(&e.name)
                    && !needed.contains(&e.name)
            })
            .min_by(|a, b| a.last_used.cmp(&b.last_used).then(b.mem.cmp(&a.mem)).then(a.name.cmp(&b.name)));
        let Some(e) = pick else {
            return Plan::Impossible { total, floor: left };
        };
        order.push(e.name.clone());
        left -= e.mem;
    }
    Plan::Stop(order)
}

/// Bytes of a docker service's container, matched in `docker stats` rows by name or
/// by an id prefix of at least 12 characters.
pub fn container_bytes(stats: &[(String, String, u64)], container: &str) -> Option<u64> {
    stats.iter().find(|(id, name, _)| name == container || (container.len() >= 12 && id.starts_with(container))).map(|s| s.2)
}

/// Total bytes of the containers with these (short) ids; `None` if none is running.
pub fn ids_bytes(stats: &[(String, String, u64)], ids: &[String]) -> Option<u64> {
    let hits: Vec<u64> =
        stats.iter().filter(|(id, _, _)| ids.iter().any(|i| !i.is_empty() && id.starts_with(i.as_str()))).map(|s| s.2).collect();
    (!hits.is_empty()).then(|| hits.iter().sum())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    fn cfg(toml: &str) -> Config {
        Config::parse_str(toml, &std::env::temp_dir()).unwrap()
    }

    /// Running service with `mb` MiB, last used `ago` seconds before `now` (None = never).
    fn run(name: &str, mb: u64, ago: Option<u64>, now: Instant) -> Entry {
        Entry { name: name.into(), active: true, running: true, mem: mb * MIB, last_used: ago.map(|a| now - Duration::from_secs(a)) }
    }

    const FOUR: &str = r#"
        [services.a]
        cmd = "x"
        [services.b]
        cmd = "x"
        [services.c]
        cmd = "x"
        [services.d]
        cmd = "x"
    "#;

    fn none() -> BTreeSet<String> {
        BTreeSet::new()
    }

    #[test]
    fn within_budget_stops_nothing() {
        let now = Instant::now();
        let e = [run("a", 100, Some(5), now), run("b", 100, Some(1), now)];
        assert_eq!(plan(&cfg(FOUR), &e, 200 * MIB, 0, &none()), Plan::Fits);
    }

    #[test]
    fn least_recently_used_goes_first_and_only_until_it_fits() {
        let now = Instant::now();
        let e = [run("a", 100, Some(10), now), run("b", 100, Some(300), now), run("c", 100, Some(60), now), run("d", 100, Some(1), now)];
        // 400 used, budget 250: two must go, the two least recently used.
        assert_eq!(plan(&cfg(FOUR), &e, 250 * MIB, 0, &none()), Plan::Stop(vec!["b".into(), "c".into()]));
    }

    #[test]
    fn never_used_counts_as_oldest_and_ties_stop_the_larger_first() {
        let now = Instant::now();
        let e = [run("a", 50, None, now), run("b", 200, None, now), run("c", 100, Some(1), now)];
        assert_eq!(plan(&cfg(FOUR), &e, 200 * MIB, 0, &none()), Plan::Stop(vec!["b".into()]));
    }

    #[test]
    fn extra_memory_of_a_start_makes_room_for_it() {
        let now = Instant::now();
        let e = [run("a", 100, Some(10), now), run("b", 100, Some(5), now)];
        assert_eq!(plan(&cfg(FOUR), &e, 250 * MIB, 0, &none()), Plan::Fits);
        assert_eq!(plan(&cfg(FOUR), &e, 250 * MIB, 100 * MIB, &none()), Plan::Stop(vec!["a".into()]));
    }

    #[test]
    fn keep_alive_and_protected_services_are_never_stopped() {
        let c = cfg(r#"
            [services.a]
            cmd = "x"
            keep_alive = true
            [services.b]
            cmd = "x"
            [services.c]
            cmd = "x"
        "#);
        let now = Instant::now();
        let e = [run("a", 100, None, now), run("b", 100, Some(100), now), run("c", 100, Some(50), now)];
        let protect: BTreeSet<String> = ["b".to_string()].into();
        assert_eq!(plan(&c, &e, 200 * MIB, 0, &protect), Plan::Stop(vec!["c".into()]));
    }

    #[test]
    fn what_a_running_service_needs_is_stopped_only_after_it() {
        // web needs api needs db; db is the least recently used but web still runs.
        let c = cfg(r#"
            [services.db]
            cmd = "x"
            [services.api]
            cmd = "x"
            needs = ["db"]
            [services.web]
            cmd = "x"
            needs = ["api"]
            [services.other]
            cmd = "x"
        "#);
        let now = Instant::now();
        let e = [run("db", 100, None, now), run("api", 100, Some(200), now), run("web", 100, Some(100), now), run("other", 100, Some(10), now)];
        // Over by 50: db and api are needed, so web (the oldest free one) goes.
        assert_eq!(plan(&c, &e, 350 * MIB, 0, &none()), Plan::Stop(vec!["web".into()]));
        // Over by 250: once web is out, api and then db become free, oldest first.
        assert_eq!(plan(&c, &e, 150 * MIB, 0, &none()), Plan::Stop(vec!["web".into(), "api".into(), "db".into()]));
        // A starting service protects what it needs too, even without memory yet:
        // only `other` may go, which is not enough, so nothing is stopped.
        let mut e2 = e.to_vec();
        e2[2] = Entry { running: false, mem: 0, ..e2[2].clone() };
        assert_eq!(plan(&c, &e2, 150 * MIB, 0, &none()), Plan::Impossible { total: 300 * MIB, floor: 200 * MIB });
    }

    #[test]
    fn protecting_a_starting_chain_protects_its_needs() {
        let c = cfg(r#"
            [services.db]
            cmd = "x"
            [services.web]
            cmd = "x"
            needs = ["db"]
            [services.old]
            cmd = "x"
        "#);
        let now = Instant::now();
        let e = [run("db", 100, None, now), run("old", 100, Some(500), now)];
        let chain: BTreeSet<String> = c.start_order(&["web".into()]).into_iter().collect();
        assert_eq!(plan(&c, &e, 150 * MIB, 50 * MIB, &chain), Plan::Stop(vec!["old".into()]));
    }

    #[test]
    fn impossible_budget_stops_nothing() {
        let c = cfg(r#"
            [services.big]
            cmd = "x"
            keep_alive = true
            [services.small]
            cmd = "x"
        "#);
        let now = Instant::now();
        let e = [run("big", 600, None, now), run("small", 100, Some(900), now)];
        assert_eq!(plan(&c, &e, 512 * MIB, 0, &none()), Plan::Impossible { total: 700 * MIB, floor: 600 * MIB });
    }

    #[test]
    fn unmeasured_starting_and_stopped_services_are_left_alone() {
        let now = Instant::now();
        let e = [
            Entry { mem: 0, ..run("a", 0, None, now) },
            Entry { running: false, ..run("b", 300, None, now) },
            Entry { active: false, running: false, ..run("c", 900, None, now) },
            run("d", 100, Some(1), now),
        ];
        // 400 active (c is stopped and not counted); only d can go and that is enough.
        assert_eq!(plan(&cfg(FOUR), &e, 350 * MIB, 0, &none()), Plan::Stop(vec!["d".into()]));
    }

    #[test]
    fn process_tree_includes_group_and_escaped_descendants_only() {
        let rows = parse_ps("  10   1  10  1000\n  11  10  10  2000\n  12  11  12   500\n  13   1  10   100\n  20   1  20  9999\n bad line\n");
        // 10 leads group 10 (10, 11, 13); 12 left the group but descends from 11.
        assert_eq!(tree_bytes(&rows, 10), (1000 + 2000 + 500 + 100) * 1024);
        assert_eq!(tree_bytes(&rows, 20), 9999 * 1024);
        assert_eq!(tree_bytes(&rows, 99), 0);
    }

    #[test]
    fn docker_sizes() {
        assert_eq!(parse_size("28.44MiB"), Some((28.44 * MIB as f64).round() as u64));
        assert_eq!(parse_size("0B"), Some(0));
        assert_eq!(parse_size("512KiB"), Some(512 * 1024));
        assert_eq!(parse_size("1.5GiB"), Some(1536 * MIB));
        assert_eq!(parse_size("2MB"), Some(2_000_000));
        assert_eq!(parse_size("--"), None);
        assert_eq!(parse_size("3 parsecs"), None);
    }

    #[test]
    fn formats() {
        assert_eq!(fmt(512 * 1024), "512 KB");
        assert_eq!(fmt(4 * MIB + MIB / 5), "4.2 MB");
        assert_eq!(fmt(420 * MIB), "420 MB");
        assert_eq!(fmt(1536 * MIB), "1.5 GB");
        assert_eq!(fmt_ago(59), "59s");
        assert_eq!(fmt_ago(61), "1m");
        assert_eq!(fmt_ago(7200), "2h");
    }

    #[test]
    fn netstat_established_local_ports() {
        let text = "Active Internet connections (including servers)\n\
            Proto Recv-Q Send-Q  Local Address          Foreign Address        (state)\n\
            tcp4       0      0  127.0.0.1.18001        127.0.0.1.55012        ESTABLISHED\n\
            tcp4       0      0  127.0.0.1.55012        127.0.0.1.18001        ESTABLISHED\n\
            tcp6       0      0  ::1.18002              ::1.55013              ESTABLISHED\n\
            tcp4       0      0  *.18003                *.*                    LISTEN\n\
            tcp4       0      0  127.0.0.1.18004        127.0.0.1.55014        TIME_WAIT\n";
        assert_eq!(parse_netstat(text), [18001, 18002, 55012].into());
    }

    #[test]
    fn proc_net_tcp_established_local_ports() {
        let text = "  sl  local_address rem_address   st tx_queue rx_queue\n\
            0: 0100007F:4651 0100007F:D6E4 01 00000000:00000000\n\
            1: 0100007F:4652 00000000:0000 0A 00000000:00000000\n";
        assert_eq!(parse_proc_net_tcp(text), [0x4651].into());
    }

    #[test]
    fn container_matching() {
        let stats = vec![
            ("1466c2c5a3c116dc".to_string(), "shop-db".to_string(), 10),
            ("f63a9b2c9f4ada60".to_string(), "shop-web-1".to_string(), 20),
            ("aaaabbbbccccdddd".to_string(), "shop-web-2".to_string(), 5),
        ];
        assert_eq!(container_bytes(&stats, "shop-db"), Some(10));
        assert_eq!(container_bytes(&stats, "1466c2c5a3c1"), Some(10));
        assert_eq!(container_bytes(&stats, "1466"), None, "short prefixes are too ambiguous");
        assert_eq!(ids_bytes(&stats, &["f63a9b2c9f4a".to_string(), "aaaabbbbcccc".to_string()]), Some(25));
        assert_eq!(ids_bytes(&stats, &["000000000000".to_string()]), None);
    }
}
