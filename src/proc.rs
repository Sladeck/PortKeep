//! Platform-specific process spawning and whole-tree termination.

use crate::config::Service;
use std::process::Stdio;
use std::time::Duration;
use tokio::process::Command;

/// Output readers for a spawned service, in the order lines should be read.
pub type Outputs = Vec<Box<dyn tokio::io::AsyncRead + Unpin + Send>>;

/// Spawn a process service in its own process group, with its output readers.
/// On Unix, stdout and stderr share one pipe so lines keep their real order.
pub fn spawn(svc: &Service) -> std::io::Result<(tokio::process::Child, Outputs)> {
    let mut cmd = command(svc);
    #[cfg(unix)]
    {
        let (reader, writer) = std::io::pipe()?;
        let writer2 = writer.try_clone()?;
        cmd.stdout(Stdio::from(writer)).stderr(Stdio::from(writer2));
        let child = cmd.spawn()?;
        // Drop our copies of the write end, or the reader never sees end-of-file.
        drop(cmd);
        let rx = tokio::net::unix::pipe::Receiver::from_owned_fd(std::os::fd::OwnedFd::from(reader))?;
        Ok((child, vec![Box::new(rx)]))
    }
    #[cfg(not(unix))]
    {
        cmd.stdout(Stdio::piped()).stderr(Stdio::piped());
        let mut child = cmd.spawn()?;
        let mut outs: Outputs = Vec::new();
        if let Some(o) = child.stdout.take() {
            outs.push(Box::new(o));
        }
        if let Some(e) = child.stderr.take() {
            outs.push(Box::new(e));
        }
        Ok((child, outs))
    }
}

/// Windows: open no console window for a program the app runs, which has no console itself.
#[cfg(windows)]
pub const CREATE_NO_WINDOW: u32 = 0x0800_0000;

/// What to undo in the environment that an AppImage mounted at `appdir` gave us, for a program
/// that is not in it: the image puts its own Python, libraries and tools before the system's.
/// `None` removes the variable.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
fn outside_app_image(
    vars: impl Iterator<Item = (String, String)>,
    appdir: &str,
) -> Vec<(String, Option<String>)> {
    let inside = |part: &str| part.strip_prefix(appdir).is_some_and(|rest| rest.is_empty() || rest.starts_with('/'));
    vars.filter_map(|(name, value)| {
        if matches!(name.as_str(), "APPDIR" | "APPIMAGE" | "ARGV0" | "OWD" | "PYTHONDONTWRITEBYTECODE") {
            return Some((name, None));
        }
        if !value.split(':').any(inside) {
            return None;
        }
        let kept: Vec<&str> = value.split(':').filter(|part| !part.is_empty() && !inside(part)).collect();
        Some((name, (!kept.is_empty()).then(|| kept.join(":"))))
    })
    .collect()
}

/// The shell command for a process service, in its own process group.
fn command(svc: &Service) -> Command {
    let cmd = svc.cmd.as_deref().unwrap_or_default();
    #[cfg(unix)]
    let mut c = {
        let mut c = Command::new("/bin/sh");
        c.arg("-c").arg(cmd);
        // New process group with pgid == pid, so the whole tree can be signalled at once.
        c.process_group(0);
        c
    };
    #[cfg(windows)]
    let mut c = {
        const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
        let mut c = Command::new("cmd.exe");
        // cmd.exe resolves npm.cmd / yarn.cmd and other batch shims.
        // /S takes off the outer quotes and leaves the rest as written; `arg` would escape
        // the quotes inside in a way that cmd.exe does not read.
        c.args(["/D", "/S", "/C"]).raw_arg(format!("\"{cmd}\""));
        c.creation_flags(CREATE_NEW_PROCESS_GROUP | CREATE_NO_WINDOW);
        c
    };
    #[cfg(target_os = "linux")]
    if let Ok(appdir) = std::env::var("APPDIR") {
        let vars = std::env::vars_os().filter_map(|(k, v)| Some((k.into_string().ok()?, v.into_string().ok()?)));
        for (name, value) in outside_app_image(vars, &appdir) {
            match value {
                Some(value) => c.env(name, value),
                None => c.env_remove(name),
            };
        }
    }
    c.current_dir(&svc.dir)
        .envs(&svc.env)
        .stdin(Stdio::null())
        .kill_on_drop(false);
    c
}

/// Send a polite (`force == false`) or hard stop to the process group led by `pgid`.
pub fn signal_group(pgid: u32, force: bool) {
    #[cfg(unix)]
    {
        let sig = if force { libc::SIGKILL } else { libc::SIGTERM };
        // SAFETY: killpg has no memory-safety preconditions.
        unsafe {
            libc::killpg(pgid as libc::pid_t, sig);
        }
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        let pid = pgid.to_string();
        let mut args = vec!["/PID", pid.as_str(), "/T"];
        if force {
            args.push("/F");
        }
        let _ = std::process::Command::new("taskkill")
            .args(&args)
            .creation_flags(CREATE_NO_WINDOW)
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    }
}

/// Whether any process in the group led by `pgid` is still alive.
pub fn group_alive(pgid: u32) -> bool {
    #[cfg(unix)]
    {
        // SAFETY: signal 0 only checks existence and permission.
        let r = unsafe { libc::killpg(pgid as libc::pid_t, 0) };
        r == 0 || std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM)
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        // Without a Job Object only the leader can be tracked; check it is still listed.
        let out = std::process::Command::new("tasklist")
            .args(["/FI", &format!("PID eq {pgid}"), "/NH", "/FO", "CSV"])
            .creation_flags(CREATE_NO_WINDOW)
            .stderr(Stdio::null())
            .output();
        match out {
            Ok(o) => String::from_utf8_lossy(&o.stdout).contains(&format!("\"{pgid}\"")),
            Err(_) => false,
        }
    }
}

async fn wait_gone(pgid: u32, limit: Duration) -> bool {
    let deadline = tokio::time::Instant::now() + limit;
    while group_alive(pgid) {
        if tokio::time::Instant::now() >= deadline {
            return false;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    true
}

/// Descendants of `root` that moved to another process group (setsid, detached
/// spawns), so `killpg` alone would miss them. Each comes with its own group id.
#[cfg(unix)]
async fn escaped_descendants(root: u32) -> Vec<(u32, u32)> {
    // However long it takes: without it, those processes would be left running.
    let Ok(out) = Command::new("ps").args(["-A", "-o", "pid=,ppid="]).stdin(Stdio::null()).output().await else {
        return Vec::new();
    };
    let pairs: Vec<(u32, u32)> = String::from_utf8_lossy(&out.stdout)
        .lines()
        .filter_map(|l| {
            let mut it = l.split_whitespace();
            Some((it.next()?.parse().ok()?, it.next()?.parse().ok()?))
        })
        .collect();
    let mut tree = vec![root];
    let mut i = 0;
    while i < tree.len() {
        let parent = tree[i];
        tree.extend(pairs.iter().filter(|(_, pp)| *pp == parent).map(|(p, _)| *p));
        i += 1;
    }
    tree.into_iter()
        .skip(1)
        .filter_map(|pid| {
            // SAFETY: getpgid has no memory-safety preconditions.
            let g = unsafe { libc::getpgid(pid as libc::pid_t) };
            (g > 0 && g as u32 != root).then_some((pid, g as u32))
        })
        .collect()
}

#[cfg(unix)]
fn signal_escaped(list: &[(u32, u32)], force: bool) {
    let sig = if force { libc::SIGKILL } else { libc::SIGTERM };
    for &(pid, pgid) in list {
        // SAFETY: kill/killpg have no memory-safety preconditions.
        unsafe {
            if pid == pgid {
                libc::killpg(pgid as libc::pid_t, sig); // it leads its own group: take that group too
            } else {
                libc::kill(pid as libc::pid_t, sig);
            }
        }
    }
}

#[cfg(unix)]
fn any_alive(list: &[(u32, u32)]) -> bool {
    // SAFETY: signal 0 only checks existence.
    list.iter().any(|&(pid, _)| unsafe { libc::kill(pid as libc::pid_t, 0) } == 0)
}

// taskkill /T already walks the tree on Windows.
#[cfg(not(unix))]
async fn escaped_descendants(_root: u32) -> Vec<(u32, u32)> {
    Vec::new()
}
#[cfg(not(unix))]
fn signal_escaped(_list: &[(u32, u32)], _force: bool) {}
#[cfg(not(unix))]
fn any_alive(_list: &[(u32, u32)]) -> bool {
    false
}

/// Stop the whole tree: polite signal, wait up to `grace`, then force.
/// On Unix this covers the process group plus descendants that left it, as long as
/// the group leader is still alive when the stop begins (they are found through it).
pub async fn terminate_group(pgid: u32, grace: Duration) {
    let escaped = escaped_descendants(pgid).await;
    let all_gone = || !group_alive(pgid) && !any_alive(&escaped);

    signal_group(pgid, false);
    signal_escaped(&escaped, false);
    let deadline = tokio::time::Instant::now() + grace;
    while !all_gone() && tokio::time::Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    if !all_gone() {
        signal_group(pgid, true);
        signal_escaped(&escaped, true);
        wait_gone(pgid, Duration::from_secs(2)).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    #[tokio::test]
    async fn other_work_goes_on_while_a_stop_looks_for_processes() {
        let mut child = Command::new("true").spawn().unwrap();
        let gone = child.id().unwrap();
        child.wait().await.unwrap();
        // On this one thread, it only gets a turn when the stop waits.
        let other = tokio::spawn(async {});
        terminate_group(gone, Duration::ZERO).await;
        assert!(other.is_finished());
    }

    #[test]
    fn services_leave_the_app_image() {
        let app = "/tmp/.mount_PortKeAb12";
        let vars = [
            ("PATH", "/tmp/.mount_PortKeAb12/usr/bin/:/tmp/.mount_PortKeAb12/bin/:/home/me/.local/bin:/usr/bin"),
            ("PYTHONHOME", "/tmp/.mount_PortKeAb12/usr/"),
            ("LD_LIBRARY_PATH", "/tmp/.mount_PortKeAb12/usr/lib/:"),
            ("APPDIR", app),
            ("APPIMAGE", "/home/me/PortKeep.AppImage"),
            ("NEAR", "/tmp/.mount_PortKeAb123/x"),
            ("API_URL", "http://localhost:8000"),
        ];
        let got = outside_app_image(vars.iter().map(|(k, v)| (k.to_string(), v.to_string())), app);
        let want = [
            ("PATH", Some("/home/me/.local/bin:/usr/bin")),
            ("PYTHONHOME", None),
            ("LD_LIBRARY_PATH", None),
            ("APPDIR", None),
            ("APPIMAGE", None),
        ];
        assert_eq!(got, want.map(|(k, v)| (k.to_string(), v.map(String::from))));
    }
}
