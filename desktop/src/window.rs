//! The window's two sizes and its theme. Compact shows the list or what is open from it;
//! full shows both, side by side.

use crate::{Shared, WINDOW};
use portkeep::Appearance;
use std::path::PathBuf;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;
use tauri::{AppHandle, LogicalPosition, LogicalSize, Manager, Theme, WebviewWindow};

type Size = LogicalSize<f64>;
type Position = LogicalPosition<f64>;

const FULL: Size = Size { width: 1100.0, height: 720.0 };
const COMPACT: Size = Size { width: 380.0, height: 660.0 };
pub const SMALLEST: Size = Size { width: 340.0, height: 400.0 };
/// Up to this width the page shows one pane at a time: its style sheet has it too.
const ONE_PANE: f64 = 820.0;

pub struct Sizes {
    /// Remembers whether the window was compact.
    file: Mutex<Option<PathBuf>>,
    /// The full size to go back to: the last one the user gave it.
    full: Mutex<Size>,
    resizing: AtomicBool,
}

impl Sizes {
    pub fn new() -> Sizes {
        Sizes { file: Mutex::default(), full: Mutex::new(FULL), resizing: AtomicBool::new(false) }
    }

    /// The size to open with. `file` holds which one it was.
    pub fn first(&self, file: Option<PathBuf>) -> Size {
        let compact = file.as_deref().and_then(|f| std::fs::read_to_string(f).ok()).is_some_and(|t| t.trim() == "true");
        *self.file.lock().unwrap() = file;
        if compact { COMPACT } else { FULL }
    }

    fn save(&self, compact: bool) {
        let Some(file) = self.file.lock().unwrap().clone() else { return };
        let made = file.parent().map_or(Ok(()), std::fs::create_dir_all);
        if let Err(e) = made.and_then(|()| std::fs::write(&file, format!("{compact}\n"))) {
            say!("note: cannot save the window's size: {e}");
        }
    }
}

/// Make the window compact, or as large as it was before.
pub async fn resize(app: &AppHandle, shared: &Shared, compact: bool) -> Result<(), String> {
    let window = app.get_webview_window(WINDOW).ok_or("there is no window")?;
    let sizes = &shared.sizes;
    if sizes.resizing.swap(true, Ordering::SeqCst) {
        return Ok(());
    }
    let done = change(&window, sizes, compact).await.map_err(|e| e.to_string());
    sizes.resizing.store(false, Ordering::SeqCst);
    if done.is_ok() {
        sizes.save(compact);
    }
    done
}

async fn change(window: &WebviewWindow, sizes: &Sizes, compact: bool) -> tauri::Result<()> {
    if window.is_fullscreen()? {
        window.set_fullscreen(false)?;
        // Leaving full screen is an animation, during which a new size is lost.
        for _ in 0..30 {
            tokio::time::sleep(Duration::from_millis(100)).await;
            if !window.is_fullscreen()? {
                break;
            }
        }
    }
    let scale = window.scale_factor()?;
    let (outer, inner) = (window.outer_size()?.to_logical::<f64>(scale), window.inner_size()?.to_logical::<f64>(scale));
    if compact && inner.width > ONE_PANE {
        *sizes.full.lock().unwrap() = inner;
    }
    if window.is_maximized()? {
        window.unmaximize()?;
    }
    let mut size = if compact { COMPACT } else { *sizes.full.lock().unwrap() };
    let mut at = window.outer_position()?.to_logical::<f64>(scale);
    if let Some(screen) = window.current_monitor()? {
        let area = screen.work_area();
        let frame = Size::new(outer.width - inner.width, outer.height - inner.height);
        let (corner, room) = (area.position.to_logical(scale), area.size.to_logical(scale));
        (at, size) = fit(at, size, frame, corner, room);
    }
    window.set_size(size)?;
    window.set_position(at)
}

/// The window keeps its top left corner, where its list is, unless it would not fit on
/// the screen's `room` then, which starts at `corner`. `frame` is what the title bar and
/// borders add to `size`.
fn fit(at: Position, size: Size, frame: Size, corner: Position, room: Size) -> (Position, Size) {
    let axis = |at: f64, size: f64, frame: f64, start: f64, room: f64| {
        let size = size.min(room - frame);
        (at.min(start + room - size - frame).max(start), size)
    };
    let (x, width) = axis(at.x, size.width, frame.width, corner.x, room.width);
    let (y, height) = axis(at.y, size.height, frame.height, corner.y, room.height);
    (Position::new(x, y), Size::new(width, height))
}

pub fn theme(appearance: Appearance) -> Option<Theme> {
    match appearance {
        Appearance::System => None,
        Appearance::Light => Some(Theme::Light),
        Appearance::Dark => Some(Theme::Dark),
    }
}

/// The title bar and the menus follow the appearance chosen in Settings, as the page does.
pub fn follow_appearance(app: &AppHandle, shared: &Shared) {
    let (Some(server), Some(window)) = (shared.server.get(), app.get_webview_window(WINDOW)) else { return };
    let appearance = server.core.config().settings.appearance;
    if std::mem::replace(&mut *shared.appearance.lock().unwrap(), appearance) != appearance {
        let _ = window.set_theme(theme(appearance));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_window_that_grows_stays_on_its_screen() {
        let (corner, room, frame) = (Position::new(0.0, 25.0), Size::new(1440.0, 800.0), Size::new(0.0, 28.0));
        let grow = |x: f64, y: f64| fit(Position::new(x, y), FULL, frame, corner, room);
        assert_eq!(grow(100.0, 40.0), (Position::new(100.0, 40.0), FULL));
        assert_eq!(grow(1000.0, 400.0), (Position::new(340.0, 77.0), FULL), "from the bottom right");
        // A screen that is too small: as large as it goes.
        let (at, size) = fit(Position::new(300.0, 100.0), FULL, frame, corner, Size::new(1024.0, 600.0));
        assert_eq!((at, size), (Position::new(0.0, 25.0), Size::new(1024.0, 572.0)));
        // A screen left of the first one.
        let (at, _) = fit(Position::new(-1500.0, 0.0), COMPACT, frame, Position::new(-1440.0, 0.0), room);
        assert_eq!(at, Position::new(-1440.0, 0.0));
    }

    #[test]
    fn the_window_opens_as_it_was() {
        let file = std::env::temp_dir().join(format!("pk-window-{}/compact", std::process::id()));
        let _ = std::fs::remove_file(&file);
        let sizes = Sizes::new();
        assert_eq!(sizes.first(Some(file.clone())), FULL);
        sizes.save(true);
        assert_eq!(sizes.first(Some(file.clone())), COMPACT);
        sizes.save(false);
        assert_eq!(sizes.first(Some(file.clone())), FULL);
        std::fs::remove_dir_all(file.parent().unwrap()).unwrap();
    }
}
