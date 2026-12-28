//! The one window of the app: the dashboard, the first-run wizard and the Options view (a view inside the same window,
//! same size). It is created on demand and destroyed when it is closed or minimized to the tray, so its WebView2
//! processes do not stay in memory while the app runs in the tray. The Rust core (sync loop, watcher, tray) keeps
//! running without it. Creating a window blocks until the main thread builds it, so creation runs on an async task:
//! these functions are called from the tray menu and the single-instance callback, which run on the main thread.

use crate::paths;
use crate::window_state::{self, Rect, Saved};
use crate::AppState;
use agio_sync_core::logging::TraceContext;
use tauri::{AppHandle, Emitter, Manager, WebviewUrl, WebviewWindow, WebviewWindowBuilder, Window};

pub const MAIN_LABEL: &str = "main";
/// Default size when nothing is remembered (logical pixels).
pub const DEFAULT_SIZE: (f64, f64) = (460.0, 560.0);
/// Smallest and largest size the owner can resize to (logical pixels). The window never maximizes.
pub const MIN_SIZE: (f64, f64) = (460.0, 560.0);
pub const MAX_SIZE: (f64, f64) = (460.0, 560.0);
/// Event sent to a window that is already open when another entry point asks for the Options view.
pub const OPTIONS_EVENT: &str = "options-open";
const STATE_FILE: &str = "window-state.json";

/// The view the window opens on.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum View {
    Main,
    Options(Option<String>),
}

/// The tab the Options view opens on. Unknown or missing values open `general`.
pub fn tab_from(raw: Option<&str>) -> &'static str {
    match raw.map(str::trim) {
        Some("houses") | Some("auction") => "houses",
        Some("account") | Some("backups") => "account",
        _ => "general",
    }
}

/// Shows the main window on the dashboard, creating it when it does not exist. Never blocks.
pub fn show(app: &AppHandle, origin: &'static str) {
    present(app, View::Main, origin);
}

/// Shows the main window on the Options view (tray "Options..."), creating the window when needed. Never blocks.
pub fn show_options(app: &AppHandle, tab: Option<String>, origin: &'static str) {
    present(app, View::Options(tab), origin);
}

fn present(app: &AppHandle, view: View, origin: &'static str) {
    let logger = app.state::<AppState>().logger.clone();
    let existing = app.get_webview_window(MAIN_LABEL);
    let existed = existing.is_some();
    logger.info(
        "app",
        "main_window_present",
        &TraceContext::new(),
        0,
        serde_json::json!({
            "origin": origin,
            "existed": existed,
            "options": matches!(view, View::Options(_)),
        }),
    );
    if let Some(window) = existing {
        let _ = window.unminimize();
        let _ = window.show();
        let _ = window.set_focus();
        if let View::Options(tab) = &view {
            let tab = tab_from(tab.as_deref());
            let _ = window.emit(OPTIONS_EVENT, serde_json::json!({ "tab": tab }));
            logger.info(
                "app",
                "options_requested",
                &TraceContext::new(),
                0,
                serde_json::json!({ "tab": tab, "created": false, "origin": origin }),
            );
        }
        return;
    }
    let app = app.clone();
    tauri::async_runtime::spawn(async move {
        if app.get_webview_window(MAIN_LABEL).is_some() {
            return;
        }
        let logger = app.state::<AppState>().logger.clone();
        match build(&app, &view) {
            Ok(window) => {
                let _ = window.set_focus();
                logger.info(
                    "app",
                    "main_window_created",
                    &TraceContext::new(),
                    0,
                    serde_json::json!({
                        "origin": origin,
                        "options": matches!(view, View::Options(_)),
                    }),
                );
            }
            Err(err) => logger.error(
                "app",
                "main_window_not_created",
                &TraceContext::new(),
                0,
                serde_json::json!({ "origin": origin, "error": err.to_string() }),
            ),
        }
    });
}

fn build(app: &AppHandle, view: &View) -> tauri::Result<WebviewWindow> {
    // The page reads this once at start: the view to open on. Only fixed values reach the script.
    let initial = match view {
        View::Main => serde_json::json!({ "view": "main" }),
        View::Options(tab) => {
            serde_json::json!({ "view": "options", "tab": tab_from(tab.as_deref()) })
        }
    };
    let logger = app.state::<AppState>().logger.clone();
    let saved = match state_path(app) {
        Ok(path) => window_state::load(&path, &logger),
        Err(err) => {
            logger.warn(
                "app",
                "window_state_path_unavailable",
                &TraceContext::new(),
                0,
                serde_json::json!({ "error": err }),
            );
            None
        }
    };
    let mut builder = WebviewWindowBuilder::new(app, MAIN_LABEL, WebviewUrl::default())
        .title(crate::product_name(app))
        .min_inner_size(MIN_SIZE.0, MIN_SIZE.1)
        .max_inner_size(MAX_SIZE.0, MAX_SIZE.1)
        .resizable(false)
        .maximizable(false)
        .decorations(false)
        .initialization_script(format!(
            "window.AGIO_INITIAL_VIEW = {initial}; window.AGIO_CHANNEL = {};",
            serde_json::json!(crate::channel::CHANNEL)
        ));
    let mut placed = false;
    match &saved {
        Some(saved) => {
            let size = window_state::fit_size(saved, MIN_SIZE, MAX_SIZE);
            builder = builder.inner_size(size.0, size.1);
            match window_state::fit_position(saved, size, &screens(app)) {
                Some((x, y)) => {
                    builder = builder.position(x, y);
                    placed = true;
                }
                None => builder = builder.center(),
            }
        }
        None => builder = builder.inner_size(DEFAULT_SIZE.0, DEFAULT_SIZE.1).center(),
    }
    app.state::<AppState>().logger.info(
        "app",
        "main_window_placement",
        &TraceContext::new(),
        0,
        serde_json::json!({ "restored": saved.is_some(), "placed": placed }),
    );
    if let Some(dir) = paths::webview_data_dir() {
        builder = builder.data_directory(dir);
    }
    builder.build()
}

/// Remembers the size and position of the main window. Minimized windows are not remembered.
pub fn remember(window: &Window) {
    if window.is_minimized().unwrap_or(false) {
        return;
    }
    let (Ok(inner), Ok(position), Ok(scale)) = (
        window.inner_size(),
        window.outer_position(),
        window.scale_factor(),
    ) else {
        return;
    };
    let saved = Saved {
        width: inner.width as f64 / scale,
        height: inner.height as f64 / scale,
        x: position.x as f64 / scale,
        y: position.y as f64 / scale,
    };
    let app = window.app_handle();
    let result = state_path(app)
        .and_then(|path| window_state::save(&path, &saved).map_err(|e| e.to_string()));
    if let Err(err) = result {
        app.state::<AppState>().logger.warn(
            "app",
            "window_state_not_saved",
            &TraceContext::new(),
            0,
            serde_json::json!({ "error": err }),
        );
    }
}

fn state_path(app: &AppHandle) -> Result<std::path::PathBuf, String> {
    Ok(paths::local_dir(app)?.join(STATE_FILE))
}

/// The monitors in logical pixels, for keeping the saved position on a screen.
fn screens(app: &AppHandle) -> Vec<Rect> {
    let monitors = app.available_monitors().unwrap_or_else(|err| {
        app.state::<AppState>().logger.warn(
            "app",
            "monitors_unavailable",
            &TraceContext::new(),
            0,
            serde_json::json!({ "error": err.to_string() }),
        );
        Vec::new()
    });
    monitors
        .iter()
        .map(|monitor| {
            let scale = monitor.scale_factor();
            let position = monitor.position();
            let size = monitor.size();
            Rect {
                x: position.x as f64 / scale,
                y: position.y as f64 / scale,
                width: size.width as f64 / scale,
                height: size.height as f64 / scale,
            }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_and_min_size_match_compact_window() {
        assert_eq!(DEFAULT_SIZE, (460.0, 560.0));
        assert_eq!(MIN_SIZE, (460.0, 560.0));
        assert_eq!(MAX_SIZE, (460.0, 560.0));
    }

    #[test]
    fn tabs_are_the_three_of_the_options_view() {
        assert_eq!(tab_from(Some("general")), "general");
        assert_eq!(tab_from(Some("houses")), "houses");
        assert_eq!(tab_from(Some("auction")), "houses");
        assert_eq!(tab_from(Some("account")), "account");
        assert_eq!(tab_from(Some(" backups ")), "account");
    }

    #[test]
    fn unknown_or_missing_tab_opens_general() {
        assert_eq!(tab_from(None), "general");
        assert_eq!(tab_from(Some("<script>")), "general");
        assert_eq!(tab_from(Some("")), "general");
    }
}
