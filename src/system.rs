//! What the app's window asks of the computer PortKeep runs on. A web view can do neither:
//! it hides the paths of what the user picks.

use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::Pin;

/// The folders picked, none if the user cancelled; or why there is no dialog.
pub type Picked = Pin<Box<dyn Future<Output = Result<Vec<PathBuf>, String>> + Send>>;

pub trait System: Send + Sync + 'static {
    /// Let the user pick folders, several at once.
    fn pick_folders(&self) -> Picked;
    /// Show `file`, which exists, in its folder.
    fn reveal(&self, file: &Path) -> Result<(), String>;
}
