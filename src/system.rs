//! What the web UI asks of the computer PortKeep runs on: a folder dialog, and the config
//! file shown in its folder. The browser can do neither: it hides the paths of what the
//! user picks. The desktop app has native ones ([`System`]); `portkeep serve` uses the
//! system's own tools ([`Tools`]).

use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::process::{Command, Stdio};

/// The folders picked, none if the user cancelled; or why there is no dialog.
pub type Picked = Pin<Box<dyn Future<Output = Result<Vec<PathBuf>, String>> + Send>>;

pub trait System: Send + Sync + 'static {
    /// Let the user pick folders, several at once.
    fn pick_folders(&self) -> Picked;
    /// Show `file`, which exists, in its folder.
    fn reveal(&self, file: &Path) -> Result<(), String>;
}

/// The system's own tools.
pub struct Tools;

/// One path per line; nothing when the user cancels. `activate` brings the dialog in front
/// of the browser.
#[cfg(target_os = "macos")]
const PICK: &str = r#"
activate
try
    set picked to choose folder with prompt "Select the folders of your projects" with multiple selections allowed
on error number -128
    return ""
end try
set out to ""
repeat with f in picked
    set out to out & POSIX path of f & linefeed
end repeat
return out"#;

#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
fn paths(out: &str) -> Vec<PathBuf> {
    out.lines().filter(|l| l.starts_with('/')).map(PathBuf::from).collect()
}

impl System for Tools {
    #[cfg(target_os = "macos")]
    fn pick_folders(&self) -> Picked {
        Box::pin(async {
            let out = tokio::process::Command::new("osascript")
                .args(["-e", PICK])
                .stdin(Stdio::null())
                .kill_on_drop(true)
                .output()
                .await
                .map_err(|e| format!("cannot open the folder dialog: {e}"))?;
            if !out.status.success() {
                let why = String::from_utf8_lossy(&out.stderr);
                return Err(match why.trim() {
                    "" => "the folder dialog closed without an answer".into(),
                    why => format!("cannot open the folder dialog: {why}"),
                });
            }
            Ok(paths(&String::from_utf8_lossy(&out.stdout)))
        })
    }

    #[cfg(not(target_os = "macos"))]
    fn pick_folders(&self) -> Picked {
        Box::pin(async { Err("there is no folder dialog here".to_string()) })
    }

    fn reveal(&self, file: &Path) -> Result<(), String> {
        let mut c;
        if cfg!(target_os = "macos") {
            c = Command::new("open");
            c.arg("-R").arg(file);
        } else {
            // Neither selects the file, but both open its folder.
            c = Command::new(if cfg!(windows) { "explorer" } else { "xdg-open" });
            c.arg(file.parent().unwrap_or(file));
        }
        let child = c.stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null()).spawn();
        let mut child = child.map_err(|e| format!("cannot open the folder: {e}"))?;
        // Explorer's exit code says nothing, and xdg-open may stay with the file manager.
        if cfg!(target_os = "macos") {
            let status = child.wait().map_err(|e| format!("cannot open the folder: {e}"))?;
            if !status.success() {
                return Err(format!("cannot open the folder of {}", file.display()));
            }
        } else {
            std::thread::spawn(move || child.wait());
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_the_folders_picked() {
        assert_eq!(paths("/Users/me/code/shop/\n/Users/me/My Code/it's/\n\n"), [Path::new("/Users/me/code/shop"), Path::new("/Users/me/My Code/it's")]);
        assert!(paths("\n").is_empty(), "cancelled");
    }

    /// The script compiles: running it would open the dialog.
    #[cfg(target_os = "macos")]
    #[test]
    fn the_dialog_script_is_valid() {
        let out = std::env::temp_dir().join(format!("pk-pick-{}.scpt", std::process::id()));
        let r = Command::new("osacompile").arg("-o").arg(&out).args(["-e", PICK]).output().unwrap();
        let _ = std::fs::remove_file(&out);
        assert!(r.status.success(), "{}", String::from_utf8_lossy(&r.stderr));
    }
}
