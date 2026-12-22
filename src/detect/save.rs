//! Saving detected services, through [`crate::config_edit`]: append them to the target
//! file (the project's `portkeep.toml`, or the main config), include a new project file
//! from the main config, and group the project's services. The result is loaded and
//! validated before anything is written, and no service already configured is changed.

use super::{Proposal, Target, tilde};
use crate::config::file_key;
use crate::config_edit::{self as edit, Change};
use anyhow::{Result, bail};

/// What a save did.
#[derive(Debug, serde::Serialize)]
pub struct Saved {
    /// The file written, `~` for the home folder.
    pub file: String,
    pub added: Vec<String>,
    /// The main config, when it got a new `include` line.
    pub included_in: Option<String>,
    /// What was left out or also changed, one line each.
    pub notes: Vec<String>,
}

/// Save `names`, services of the proposal `p`, as part of `change`, which detected `p`
/// under its lock. Names not in the proposal are refused; services already configured
/// are skipped.
pub fn save(mut change: Change, p: &Proposal, names: &[String]) -> Result<Saved> {
    let saved = stage(&mut change, p, names)?;
    change.commit()?;
    Ok(saved)
}

/// [`save`] without writing: the services are added to `change`, which writes them
/// with the rest of what it holds when committed.
pub fn stage(change: &mut Change, p: &Proposal, names: &[String]) -> Result<Saved> {
    if let Some(n) = names.iter().find(|n| !p.services.iter().any(|f| &f.name == *n)) {
        bail!("'{n}' is not among the services found in {}", p.root);
    }
    let names: Vec<String> =
        p.services.iter().filter(|f| names.contains(&f.name) && f.existing.is_none()).map(|f| f.name.clone()).collect();
    if names.is_empty() {
        bail!("nothing to add: no service chosen, or each one is already configured");
    }
    let current = match change.check() {
        Ok(c) => c,
        Err(e) => bail!("the config has an error; fix it first: {e:#}"),
    };
    let main = change.main().to_path_buf();
    let file = p.file_path.clone();
    let old = change.text(&file)?;
    let (text, notes) = p.render_into(old.as_deref(), &names)?;
    change.set(&file, text)?;

    let key = file_key(&file);
    let included = p.target == Target::Main || key == file_key(&main) || current.files.contains(&key);
    if !included {
        let m = change.text(&main)?.unwrap_or_else(|| format!("{}\n", edit::HEADER));
        change.set(&main, edit::add_include(&m, &edit::include_entry(&file))?)?;
    }
    let after = match change.check() {
        Ok(c) => c,
        Err(e) => bail!("the services found do not fit in the config: {e:#}"),
    };
    if let Some(n) = names.iter().find(|n| !after.services.contains_key(*n)) {
        bail!("'{n}' would not be loaded from {}", tilde(&file));
    }
    Ok(Saved { file: tilde(&file), added: names, included_in: (!included).then(|| tilde(&file_key(&main))), notes })
}
