//! Size and position of the main window, remembered between runs. This is incidental window state, not a preference:
//! it lives in its own file in the local data folder and is never shown in the settings.
//!
//! Sizes and positions are stored in logical pixels. On start the size is kept inside the minimum and maximum size,
//! and the position is kept on a monitor: when the saved spot is no longer on any monitor the window is centred.

use agio_sync_core::logging::{Logger, TraceContext};
use serde::{Deserialize, Serialize};
use std::fs;
use std::io;
use std::path::Path;

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct Saved {
    pub width: f64,
    pub height: f64,
    pub x: f64,
    pub y: f64,
}

/// A monitor in logical pixels.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Rect {
    pub x: f64,
    pub y: f64,
    pub width: f64,
    pub height: f64,
}

/// The saved state, or `None` when there is none or it cannot be used. A missing file is the first run; a file that
/// cannot be read or parsed is logged as a warning and the window opens at its default size.
pub fn load(path: &Path, logger: &Logger) -> Option<Saved> {
    let text = match fs::read_to_string(path) {
        Ok(text) => text,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return None,
        Err(err) => {
            logger.warn(
                "app",
                "window_state_unreadable",
                &TraceContext::new(),
                0,
                serde_json::json!({ "error": err.to_string() }),
            );
            return None;
        }
    };
    match serde_json::from_str(&text) {
        Ok(saved) => Some(saved),
        Err(err) => {
            logger.warn(
                "app",
                "window_state_unparsable",
                &TraceContext::new(),
                0,
                serde_json::json!({ "error": err.to_string() }),
            );
            None
        }
    }
}

pub fn save(path: &Path, saved: &Saved) -> io::Result<()> {
    if let Some(dir) = path.parent() {
        fs::create_dir_all(dir)?;
    }
    let text = serde_json::to_string_pretty(saved).map_err(io::Error::other)?;
    fs::write(path, text)
}

/// The saved size, kept between the minimum and the maximum.
pub fn fit_size(saved: &Saved, min: (f64, f64), max: (f64, f64)) -> (f64, f64) {
    (
        saved.width.clamp(min.0, max.0),
        saved.height.clamp(min.1, max.1),
    )
}

/// The saved position when a window of this size fits fully on the monitor that holds its centre; `None` when no
/// monitor holds it (the caller centres the window).
pub fn fit_position(saved: &Saved, size: (f64, f64), monitors: &[Rect]) -> Option<(f64, f64)> {
    let centre = (saved.x + size.0 / 2.0, saved.y + size.1 / 2.0);
    let monitor = monitors.iter().find(|m| {
        centre.0 >= m.x
            && centre.0 <= m.x + m.width
            && centre.1 >= m.y
            && centre.1 <= m.y + m.height
    })?;
    let x = saved
        .x
        .min(monitor.x + monitor.width - size.0)
        .max(monitor.x);
    let y = saved
        .y
        .min(monitor.y + monitor.height - size.1)
        .max(monitor.y);
    Some((x, y))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn quiet() -> Logger {
        Logger::with_writer(Box::new(io::sink()))
    }

    fn saved(width: f64, height: f64, x: f64, y: f64) -> Saved {
        Saved {
            width,
            height,
            x,
            y,
        }
    }

    fn screen(x: f64, y: f64, width: f64, height: f64) -> Rect {
        Rect {
            x,
            y,
            width,
            height,
        }
    }

    #[test]
    fn size_is_kept_between_the_minimum_and_the_maximum() {
        let min = (760.0, 560.0);
        let max = (1280.0, 860.0);
        assert_eq!(
            fit_size(&saved(400.0, 300.0, 0.0, 0.0), min, max),
            (760.0, 560.0)
        );
        assert_eq!(
            fit_size(&saved(2000.0, 1200.0, 0.0, 0.0), min, max),
            (1280.0, 860.0)
        );
        assert_eq!(
            fit_size(&saved(900.0, 640.0, 0.0, 0.0), min, max),
            (900.0, 640.0)
        );
    }

    #[test]
    fn a_position_on_a_monitor_is_kept_and_one_off_the_screen_is_moved_inside() {
        let monitors = [screen(0.0, 0.0, 1920.0, 1080.0)];
        assert_eq!(
            fit_position(&saved(900.0, 640.0, 100.0, 80.0), (900.0, 640.0), &monitors),
            Some((100.0, 80.0))
        );
        assert_eq!(
            fit_position(
                &saved(900.0, 640.0, 1300.0, 700.0),
                (900.0, 640.0),
                &monitors
            ),
            Some((1020.0, 440.0))
        );
    }

    #[test]
    fn a_position_on_a_monitor_that_is_gone_is_not_used() {
        let monitors = [screen(0.0, 0.0, 1920.0, 1080.0)];
        assert_eq!(
            fit_position(
                &saved(900.0, 640.0, 4000.0, 100.0),
                (900.0, 640.0),
                &monitors
            ),
            None
        );
    }

    #[test]
    fn saved_state_round_trips_through_its_file() {
        let dir =
            std::env::temp_dir().join(format!("agio-sync-window-state-{}", std::process::id()));
        let path = dir.join("window-state.json");
        let original = saved(1000.0, 700.0, 12.0, 34.0);
        save(&path, &original).expect("saved");
        assert_eq!(load(&path, &quiet()), Some(original));
        fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn a_missing_or_broken_file_means_no_saved_state() {
        let path = std::env::temp_dir().join("agio-sync-window-state-missing.json");
        assert_eq!(load(&path, &quiet()), None);
    }
}
