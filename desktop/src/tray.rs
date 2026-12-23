//! The tray icon and its menu: a status line, Open, Start group, Stop all,
//! Launch at login and Quit.

use crate::Shared;
use portkeep::{Caller, Core, State};
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;
use tauri::image::Image;
use tauri::menu::{CheckMenuItem, Menu, MenuItem, PredefinedMenuItem, Submenu};
use tauri::tray::TrayIconBuilder;
use tauri::{AppHandle, Wry};
use tauri_plugin_autostart::ManagerExt;

// Menu item ids. The app menu's Quit uses QUIT too.
pub const OPEN: &str = "open";
pub const STOP_ALL: &str = "stop-all";
pub const LOGIN: &str = "launch-at-login";
pub const QUIT: &str = "quit";
/// Prefix of the Start group items: `group:<name>`.
pub const GROUP: &str = "group:";

const TRAY: &str = "main";

/// The parts of the menu that change after it is built.
pub struct Items {
    status: MenuItem<Wry>,
    start: Submenu<Wry>,
    groups: Vec<String>,
    login: CheckMenuItem<Wry>,
}

/// Build the tray icon, then keep its status line and groups current.
pub fn create(app: &AppHandle, shared: &Arc<Shared>, core: Arc<Core>) -> tauri::Result<()> {
    let snap = core.snapshot_as(Caller::User);
    let line = summary(&states(&snap));
    let status = MenuItem::with_id(app, "status", &line, false, None::<&str>)?;
    let groups: Vec<String> = snap.groups.keys().cloned().collect();
    let start = Submenu::with_items(app, "Start group", false, &[])?;
    set_groups(app, &start, &groups)?;
    let login = CheckMenuItem::with_id(app, LOGIN, "Launch at login", true, login_enabled(app), None::<&str>)?;
    let menu = Menu::with_items(
        app,
        &[
            &status,
            &PredefinedMenuItem::separator(app)?,
            &MenuItem::with_id(app, OPEN, "Open PortKeep", true, None::<&str>)?,
            &start,
            &MenuItem::with_id(app, STOP_ALL, "Stop all", true, None::<&str>)?,
            &PredefinedMenuItem::separator(app)?,
            &login,
            &PredefinedMenuItem::separator(app)?,
            &MenuItem::with_id(app, QUIT, "Quit PortKeep", true, None::<&str>)?,
        ],
    )?;
    TrayIconBuilder::with_id(TRAY)
        .icon_templated(Image::from_bytes(include_bytes!("../icons/tray.png"))?)
        .tooltip(tooltip(&line))
        .menu(&menu)
        .show_menu_on_left_click(true)
        .build(app)?;
    *shared.tray.lock().unwrap() = Some(Items { status, start, groups, login });
    let (app, shared) = (app.clone(), shared.clone());
    // A plain thread: menu updates wait for the main thread, which must not hold up the runtime.
    std::thread::spawn(move || refresh(&app, &shared, &core, line));
    Ok(())
}

/// Every second: the status line, the tooltip and the groups. Stops once a quit begins.
fn refresh(app: &AppHandle, shared: &Shared, core: &Core, mut last: String) {
    loop {
        std::thread::sleep(Duration::from_secs(1));
        // Clone out of the lock: the calls below wait for the main thread, which may want it.
        let Some((status, start, groups)) =
            shared.tray.lock().unwrap().as_ref().map(|t| (t.status.clone(), t.start.clone(), t.groups.clone()))
        else {
            return;
        };
        let snap = (!shared.quitting.load(Ordering::SeqCst)).then(|| core.snapshot_as(Caller::User));
        let line = match &snap {
            Some(snap) => summary(&states(snap)),
            None => "Stopping services…".to_string(),
        };
        if line != last {
            let _ = status.set_text(&line);
            if let Some(tray) = app.tray_by_id(TRAY) {
                let _ = tray.set_tooltip(Some(tooltip(&line)));
            }
            last = line;
        }
        let Some(snap) = snap else {
            return;
        };
        let now: Vec<String> = snap.groups.into_keys().collect();
        if now != groups
            && set_groups(app, &start, &now).is_ok()
            && let Some(t) = shared.tray.lock().unwrap().as_mut()
        {
            t.groups = now;
        }
    }
}

/// Replace the Start group entries; the submenu is disabled when there are none.
fn set_groups(app: &AppHandle, start: &Submenu<Wry>, groups: &[String]) -> tauri::Result<()> {
    for _ in 0..start.items()?.len() {
        start.remove_at(0)?;
    }
    for g in groups {
        // `&` marks a keyboard mnemonic in menu text; `&&` is a literal one.
        start.append(&MenuItem::with_id(app, format!("{GROUP}{g}"), g.replace('&', "&&"), true, None::<&str>)?)?;
    }
    start.set_enabled(!groups.is_empty())
}

/// Turn Launch at login on or off, then show in the menu what actually happened.
pub fn set_login(app: &AppHandle, shared: &Shared, on: bool) -> Result<(), String> {
    let launcher = app.autolaunch();
    let done = match (on, login_enabled(app)) {
        (true, false) => launcher.enable(),
        (false, true) => launcher.disable(),
        _ => Ok(()),
    };
    let item = shared.tray.lock().unwrap().as_ref().map(|t| t.login.clone());
    if let Some(item) = item {
        let _ = item.set_checked(login_enabled(app));
    }
    done.map_err(|e| e.to_string())
}

pub fn login_enabled(app: &AppHandle) -> bool {
    app.autolaunch().is_enabled().unwrap_or(false)
}

fn states(snap: &portkeep::Snapshot) -> Vec<State> {
    snap.services.iter().map(|s| s.state).collect()
}

fn tooltip(line: &str) -> String {
    format!("PortKeep: {line}")
}

/// "2 of 5 running, 1 starting, 1 failed", leaving out the counts that are zero.
fn summary(states: &[State]) -> String {
    if states.is_empty() {
        return "No services".into();
    }
    let count = |state: State| states.iter().filter(|&&s| s == state).count();
    let mut line = format!("{} of {} running", count(State::Running), states.len());
    for (state, word) in [(State::Starting, "starting"), (State::Stopping, "stopping"), (State::Failed, "failed")] {
        let n = count(state);
        if n > 0 {
            line.push_str(&format!(", {n} {word}"));
        }
    }
    line
}

#[cfg(test)]
mod tests {
    use super::*;
    use State::*;

    #[test]
    fn summary_counts_states_and_skips_zeros() {
        assert_eq!(summary(&[]), "No services");
        assert_eq!(summary(&[Stopped, Stopped]), "0 of 2 running");
        assert_eq!(summary(&[Running, Stopped, Failed, Starting, Running]), "2 of 5 running, 1 starting, 1 failed");
        assert_eq!(summary(&[Stopping, Running]), "1 of 2 running, 1 stopping");
    }
}
