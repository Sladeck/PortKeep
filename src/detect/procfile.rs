//! Procfile and Procfile.dev: one service per process type.

use super::command::Role;
use super::{Cand, Dir, Field, Origin, Scan, command, command_port, server_command};

/// `Procfile.dev` (what `bin/dev` runs with foreman) describes the folder's dev processes:
/// when there is one, the folder's other detectors are skipped. Returns whether there was.
pub fn detect_dev(d: &Dir, scan: &mut Scan) -> bool {
    if !d.has("Procfile.dev") {
        return false;
    }
    entries(d, scan, "Procfile.dev", false);
    true
}

/// `Procfile`, usually for production. Its `web` process is left out when the folder's
/// own dev server (`server_found`) runs the same app.
pub fn detect(d: &Dir, scan: &mut Scan, server_found: bool) {
    if d.has("Procfile") {
        entries(d, scan, "Procfile", server_found);
    }
}

/// `type: command` lines.
fn parse(text: &str) -> Vec<(&str, &str)> {
    text.lines()
        .filter_map(|l| {
            let l = l.trim();
            if l.starts_with('#') {
                return None;
            }
            let (ty, cmd) = l.split_once(':')?;
            let ok = !ty.is_empty() && ty.chars().all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-');
            (ok && !cmd.trim().is_empty()).then_some((ty, cmd.trim()))
        })
        .collect()
}

fn entries(d: &Dir, scan: &mut Scan, file: &str, skip_web: bool) {
    let Some(text) = d.read(file) else { return };
    let shown = d.show(file);
    // foreman gives each process type a PORT: 5000, 5100, ... in file order; Rails'
    // `bin/dev` starts it at 3000.
    let base: u16 = if file == "Procfile.dev" && d.has("config/application.rb") { 3000 } else { 5000 };
    let mut i: u16 = 0;
    for (ty, line) in parse(&text) {
        if ty == "release" {
            scan.notes.push(format!("{shown} {ty} not proposed: it is a one-off task, not a server"));
            continue;
        }
        if ty == "web" && skip_web {
            scan.notes.push(format!("{shown} {ty} not proposed: the dev server found in that folder runs the same app"));
            continue;
        }
        let index = i;
        i = i.saturating_add(1);
        let words = command::commands(line);
        let found = server_command(&words);
        let tool = found.as_ref().and_then(|(_, t)| *t);
        let role = tool.map(|t| t.role).unwrap_or(if ty == "web" { Role::Backend } else { Role::Worker });
        let app = tool.map_or(ty, |t| t.label);
        let mut c = Cand::new(Origin::Procfile, d, ty, app, format!("{shown} {ty}"), role);
        c.cmd = Some(line.to_string());
        if let Some((prog, tool)) = &found {
            let port = base.saturating_add(index.saturating_mul(100));
            let fallback = (port, format!("set as PORT, as foreman would ({port})"));
            command_port(d, &mut c, prog, tool.as_ref(), &[".env"], Some(fallback));
        }
        if c.port.is_none() && matches!(role, Role::Backend | Role::Fullstack | Role::Frontend) {
            c.check(Field::Service, "no port found: it counts as ready after 1 s alive");
        }
        c.ready_for(tool.as_ref());
        scan.cands.push(c);
    }
}
