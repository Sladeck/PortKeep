//! Updates of the app. A release build looks for a newer release shortly after launch and
//! every six hours, and installs one only when the user asks. A build from source has no
//! updater: `tauri.release.conf.json`, used for releases only, is what configures it.

use crate::Shared;
use serde_json::{Value, json};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tauri::AppHandle;
use tauri_plugin_updater::{Error, Update, UpdaterExt};

/// Let the launch, and what it restores, go first.
const FIRST_CHECK: Duration = Duration::from_secs(5);
const CHECK_EVERY: Duration = Duration::from_secs(6 * 60 * 60);
const CHECK_TIMEOUT: Duration = Duration::from_secs(20);
const DOWNLOAD_TIMEOUT: Duration = Duration::from_secs(15 * 60);

/// An install under way.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Step {
    Downloading,
    Installing,
    Restarting,
}

pub struct Updates {
    /// This build updates itself.
    on: bool,
    now: Mutex<Now>,
    /// Held during a check, so that one asked for meanwhile waits for its own answer.
    checking: tokio::sync::Mutex<()>,
}

#[derive(Default)]
struct Now {
    /// The newer release, once a check found one.
    found: Option<Update>,
    step: Option<Step>,
    percent: Option<u8>,
    /// Why the last install failed.
    error: Option<String>,
}

impl Updates {
    pub fn new(on: bool) -> Updates {
        Updates { on, now: Mutex::default(), checking: Default::default() }
    }

    /// What the window shows.
    pub fn view(&self, app: &AppHandle) -> Value {
        let now = self.now.lock().unwrap();
        json!({
            "on": self.on,
            "current": app.package_info().version.to_string(),
            "version": now.found.as_ref().map(|u| &u.version),
            "step": now.step.map(|s| match s {
                Step::Downloading => "downloading",
                Step::Installing => "installing",
                Step::Restarting => "restarting",
            }),
            "percent": now.percent,
            "error": now.error,
        })
    }

    fn set(&self, step: Step, percent: Option<u8>) {
        let mut now = self.now.lock().unwrap();
        (now.step, now.percent) = (Some(step), percent);
    }
}

/// Look for a newer release now and then, for as long as the app runs.
pub fn watch(app: AppHandle, shared: Arc<Shared>) {
    if !shared.updates.on {
        return;
    }
    tauri::async_runtime::spawn(async move {
        tokio::time::sleep(FIRST_CHECK).await;
        loop {
            // Being offline is no news: only a check the user asked for says so in the window.
            if let Err(e) = check(&app, &shared).await {
                say!("note: cannot check for updates: {e}");
            }
            tokio::time::sleep(CHECK_EVERY).await;
        }
    });
}

/// Ask for the latest release. What it finds shows in [`Updates::view`].
pub async fn check(app: &AppHandle, shared: &Arc<Shared>) -> Result<(), String> {
    let updates = &shared.updates;
    if !updates.on {
        return Err("this PortKeep was built from source and does not update itself".into());
    }
    let _one_at_a_time = updates.checking.lock().await;
    let (handle, stopping) = (app.clone(), shared.clone());
    let updater = app
        .updater_builder()
        .timeout(CHECK_TIMEOUT)
        // Windows only: its installer ends the app, so services have to stop before.
        .on_before_exit(move || {
            tauri::async_runtime::block_on(stopping.stop_services());
            handle.cleanup_before_exit();
        })
        .build()
        .map_err(|e| e.to_string())?;
    let found = updater.check().await.map_err(|e| e.to_string())?;
    let mut now = updates.now.lock().unwrap();
    // An install that began meanwhile keeps the release it is installing.
    if now.step.is_none() {
        (now.found, now.error) = (found, None);
    }
    Ok(())
}

/// Download the release found, put it in place of this app and restart. Returns at once;
/// [`Updates::view`] says how far it is.
pub fn install(app: &AppHandle, shared: &Arc<Shared>) -> Result<(), String> {
    let update = {
        let mut now = shared.updates.now.lock().unwrap();
        if now.step.is_some() {
            return Ok(());
        }
        let update = now.found.clone().ok_or("there is no update to install")?;
        (now.step, now.percent, now.error) = (Some(Step::Downloading), None, None);
        update
    };
    let (app, shared) = (app.clone(), shared.clone());
    tauri::async_runtime::spawn(async move {
        match replace(&shared.updates, update).await {
            Ok(()) => {
                shared.updates.set(Step::Restarting, None);
                crate::restart(&app, &shared).await;
            }
            Err(e) => {
                say!("update not installed: {e}");
                let mut now = shared.updates.now.lock().unwrap();
                (now.step, now.percent, now.error) = (None, None, Some(e));
            }
        }
    });
    Ok(())
}

/// Services keep running until the new version is in place.
async fn replace(updates: &Updates, mut update: Update) -> Result<(), String> {
    update.timeout = Some(DOWNLOAD_TIMEOUT);
    let mut done = 0;
    // The signature is checked here, and again by `install`.
    let bytes = update
        .download(
            |chunk, total| {
                done += chunk as u64;
                updates.set(Step::Downloading, percent(done, total));
            },
            || {},
        )
        .await
        .map_err(why)?;
    updates.set(Step::Installing, None);
    // It may wait for the main thread, to ask for an administrator's password.
    let installed = tokio::task::spawn_blocking(move || update.install(bytes)).await;
    installed.map_err(|e| e.to_string())?.map_err(why)
}

fn percent(done: u64, total: Option<u64>) -> Option<u8> {
    let total = total.filter(|t| *t > 0)?;
    Some((done.min(total) * 100 / total) as u8)
}

/// Opened from its disk image, or straight from Downloads on macOS, the app is on a
/// read-only volume.
fn why(e: Error) -> String {
    let read_only = match &e {
        Error::TempDirNotOnSameMountPoint => true,
        Error::Io(e) => e.kind() == std::io::ErrorKind::ReadOnlyFilesystem,
        _ => false,
    };
    if read_only {
        return "PortKeep cannot be replaced where it is. Move it to the Applications folder, open it from there and try again".into();
    }
    e.to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn percent_needs_a_size_and_stops_at_100() {
        assert_eq!(percent(0, Some(200)), Some(0));
        assert_eq!(percent(99, Some(200)), Some(49));
        assert_eq!(percent(300, Some(200)), Some(100));
        assert_eq!(percent(10, None), None);
        assert_eq!(percent(10, Some(0)), None);
    }

    #[test]
    fn a_read_only_place_says_to_move_the_app() {
        let e = std::io::Error::from(std::io::ErrorKind::ReadOnlyFilesystem);
        assert!(why(Error::Io(e)).contains("Move it to the Applications folder"));
        assert!(why(Error::TempDirNotOnSameMountPoint).contains("Move it to the Applications folder"));
        let e = std::io::Error::from(std::io::ErrorKind::PermissionDenied);
        assert!(!why(Error::Io(e)).contains("Applications"));
    }
}
