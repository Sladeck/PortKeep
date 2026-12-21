//! An app started from Finder, the Dock or at login gets launchd's environment:
//! PATH is `/usr/bin:/bin:/usr/sbin:/sbin`, so services could not find `node`,
//! `docker` and the like, and a `PORTKEEP_CONFIG` exported in a shell profile is
//! missing. Take both from the user's login shell, as a terminal would have them.

use std::io::{IsTerminal, Read};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

const MARK: &str = "__PORTKEEP_ENV__";
/// An interactive login shell reads the user's rc files; some are slow.
const TIMEOUT: Duration = Duration::from_secs(10);
/// After printing, the shell still runs its logout files (`.zlogout`, `.bash_logout`).
const LOGOUT: Duration = Duration::from_secs(2);

#[derive(Debug, PartialEq)]
struct LoginEnv {
    path: String,
    /// Empty when not set.
    config: String,
}

/// Set PATH, and PORTKEEP_CONFIG unless already set, from the login shell.
/// Skipped when started from a terminal, whose environment is already the
/// user's. Call it before any other thread starts.
pub fn apply() {
    if std::io::stdin().is_terminal() || std::io::stdout().is_terminal() || std::io::stderr().is_terminal() {
        return;
    }
    let Some(env) = login_shell_env() else {
        say!("note: could not read the login shell's environment; services see PATH={}", std::env::var("PATH").unwrap_or_default());
        return;
    };
    let path = merge(&env.path, &std::env::var("PATH").unwrap_or_default());
    // SAFETY: called from `main` before the runtime or any other thread starts
    // (the reader thread has returned and been joined).
    unsafe { std::env::set_var("PATH", path) };
    if std::env::var_os("PORTKEEP_CONFIG").is_none_or(|v| v.is_empty()) && !env.config.is_empty() {
        // SAFETY: as above.
        unsafe { std::env::set_var("PORTKEEP_CONFIG", env.config) };
    }
}

fn login_shell_env() -> Option<LoginEnv> {
    let shell = std::env::var_os("SHELL").filter(|s| !s.is_empty()).unwrap_or_else(|| "/bin/zsh".into());
    let mut child = Command::new(shell)
        .args(["-ilc", &script()])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    let mut stdout = child.stdout.take()?;
    let (tx, rx) = std::sync::mpsc::channel();
    // Stop at the marked line, not at end of file: a process started by an rc
    // file can hold the pipe open long after the shell has exited.
    let reader = std::thread::spawn(move || {
        let (mut buf, mut chunk) = (Vec::new(), [0u8; 4096]);
        let env = loop {
            match stdout.read(&mut chunk) {
                Ok(0) | Err(_) => break extract(&String::from_utf8_lossy(&buf)),
                Ok(n) => buf.extend_from_slice(&chunk[..n]),
            }
            if let Some(env) = extract(&String::from_utf8_lossy(&buf)) {
                break Some(env);
            }
        };
        let _ = tx.send(env);
    });
    let env = rx.recv_timeout(TIMEOUT);
    // A shell that has printed is on its way out: let it run its logout files.
    // One that is too slow, or never printed, is stopped.
    if env.is_ok() {
        exit_within(&mut child, LOGOUT);
    }
    let _ = child.kill();
    let _ = child.wait();
    // Not joined on a timeout: the thread may be stuck reading for good.
    let env = env.ok()??;
    let _ = reader.join();
    Some(env)
}

/// Print PATH and PORTKEEP_CONFIG between marks. `printenv`, not `"$PATH"`:
/// with nothing to expand, a profile's `set -u` cannot stop the line, and fish
/// runs it too. Only exported values count, as for `portkeep` in a terminal.
fn script() -> String {
    format!("printf '\\n{MARK}'; printenv PATH; printf '{MARK}'; printenv PORTKEEP_CONFIG || true; printf '{MARK}\\n'")
}

/// Wait up to `limit` for the child to exit by itself.
fn exit_within(child: &mut Child, limit: Duration) {
    let deadline = Instant::now() + limit;
    while matches!(child.try_wait(), Ok(None)) && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// The values between the last three marks: rc files may print anything before them.
fn extract(out: &str) -> Option<LoginEnv> {
    let end = out.rfind(MARK)?;
    let mid = out[..end].rfind(MARK)?;
    let start = out[..mid].rfind(MARK)? + MARK.len();
    let path = out[start..mid].trim();
    let config = out[mid + MARK.len()..end].trim();
    path.contains('/').then(|| LoginEnv { path: path.to_string(), config: config.to_string() })
}

/// The login shell's entries first, then any of the current ones it lacks.
fn merge(login: &str, current: &str) -> String {
    let mut out: Vec<&str> = Vec::new();
    for dir in login.split(':').chain(current.split(':')) {
        if !dir.is_empty() && !out.contains(&dir) {
            out.push(dir);
        }
    }
    out.join(":")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn env(path: &str, config: &str) -> Option<LoginEnv> {
        Some(LoginEnv { path: path.into(), config: config.into() })
    }

    #[test]
    fn extract_takes_the_last_marked_values() {
        let out = format!("welcome\n{MARK}x{MARK}y{MARK}\n\n{MARK}/opt/homebrew/bin:/usr/bin\n{MARK}/c/p.toml\n{MARK}\n");
        assert_eq!(extract(&out), env("/opt/homebrew/bin:/usr/bin", "/c/p.toml"));
        assert_eq!(extract(&format!("{MARK}/usr/bin\n{MARK}{MARK}")), env("/usr/bin", ""));
        assert_eq!(extract("no marks here"), None);
        assert_eq!(extract(&format!("{MARK}/usr/bin{MARK}")), None, "incomplete");
        assert_eq!(extract(&format!("{MARK}{MARK}{MARK}")), None, "empty PATH");
    }

    #[test]
    fn merge_keeps_login_order_and_adds_missing_current_entries() {
        assert_eq!(
            merge("/opt/homebrew/bin:/usr/bin:/bin", "/usr/bin:/bin:/usr/sbin::/opt/homebrew/bin"),
            "/opt/homebrew/bin:/usr/bin:/bin:/usr/sbin"
        );
    }

    #[test]
    fn the_script_runs_under_strict_shell_options() {
        let strict = [("/bin/zsh", "-fc", "setopt nounset errexit"), ("/bin/bash", "-c", "set -eu"), ("/bin/sh", "-c", "set -eu")];
        for (shell, flags, options) in strict {
            for config in [None, Some("/c/p.toml")] {
                let mut cmd = Command::new(shell);
                cmd.args([flags, &format!("{options}; {}", script())]).env_remove("PORTKEEP_CONFIG");
                if let Some(c) = config {
                    cmd.env("PORTKEEP_CONFIG", c);
                }
                let out = cmd.output().expect(shell);
                let env = extract(&String::from_utf8_lossy(&out.stdout)).unwrap_or_else(|| panic!("{shell} {config:?}: {out:?}"));
                assert!(env.path.split(':').any(|d| d == "/usr/bin"), "{shell}: {}", env.path);
                assert_eq!(env.config, config.unwrap_or(""), "{shell}");
            }
        }
    }

    #[test]
    fn login_shell_env_reads_a_path() {
        let env = login_shell_env().expect("an environment from the login shell");
        assert!(env.path.split(':').any(|d| d == "/usr/bin"), "{}", env.path);
    }
}
