//! Where the app keeps its files.
//!
//! Release builds always use the per-user folders of the app. Debug builds and builds with the `e2e` feature can move
//! every file (settings, logs, device key file, backups, WebView2 profile) under the folder named by the
//! `AGIO_SYNC_DATA_DIR` environment variable, so tests never touch a real profile. In that mode the OS credential store
//! is not used and autostart is not changed.

use std::path::{Path, PathBuf};

use tauri::{AppHandle, Manager};

/// Environment variable that moves all app data under one folder. Honoured only in debug and `e2e` builds.
pub const ISOLATED_DATA_ENV: &str = "AGIO_SYNC_DATA_DIR";

/// The isolated data root, when this build allows it and the variable is set.
pub fn isolated_root() -> Option<PathBuf> {
    if !cfg!(any(debug_assertions, feature = "e2e")) {
        return None;
    }
    std::env::var_os(ISOLATED_DATA_ENV)
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
}

/// The folder of the settings file (the roaming config folder normally).
pub fn config_dir(app: &AppHandle) -> Result<PathBuf, String> {
    match isolated_root() {
        Some(root) => Ok(root.join("config")),
        None => app
            .path()
            .app_config_dir()
            .map_err(|e| format!("failed to resolve app config dir: {e}")),
    }
}

/// The folder of logs, the device key file, the history cache and the backups (the local data folder normally).
pub fn local_dir(app: &AppHandle) -> Result<PathBuf, String> {
    match isolated_root() {
        Some(root) => Ok(root.join("local")),
        None => app
            .path()
            .app_local_data_dir()
            .map_err(|e| format!("failed to resolve app data dir: {e}")),
    }
}

/// The identifier of the prod app. Activation and device identity are shared by both channels: their folder is named
/// after it, so the dev build uses the same activation and the same device slot as the prod app.
pub const SHARED_IDENTIFIER: &str = "app.agio.sync";

/// The folder of the activation, the device identity and the machine id: the prod app's local data folder, shared by
/// the prod and dev builds. An isolated build keeps it under its own root.
pub fn shared_dir(app: &AppHandle) -> Result<PathBuf, String> {
    match isolated_root() {
        Some(root) => Ok(root.join("local")),
        None => app
            .path()
            .local_data_dir()
            .map(|dir| shared_under(&dir))
            .map_err(|e| format!("failed to resolve app data dir: {e}")),
    }
}

/// The shared folder under a local data root (`<root>\app.agio.sync`).
pub fn shared_under(local_root: &Path) -> PathBuf {
    local_root.join(SHARED_IDENTIFIER)
}

/// The WebView2 profile folder for an isolated build. `None` keeps the default profile of the real app.
pub fn webview_data_dir() -> Option<PathBuf> {
    isolated_root().map(|root| root.join("webview"))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The identifier of a Tauri config file, read at compile time.
    fn identifier_of(config: &str) -> String {
        let value: serde_json::Value = serde_json::from_str(config).expect("valid config JSON");
        value["identifier"].as_str().expect("identifier").to_owned()
    }

    #[test]
    fn the_shared_folder_is_the_prod_app_folder() {
        let local = Path::new("C:/Users/player/AppData/Local");
        assert_eq!(
            shared_under(local),
            local.join(identifier_of(include_str!("../tauri.conf.json")))
        );
        assert_eq!(
            SHARED_IDENTIFIER,
            identifier_of(include_str!("../tauri.conf.json"))
        );
    }

    #[test]
    fn the_dev_build_keeps_its_own_data_but_shares_the_activation_folder() {
        let dev = identifier_of(include_str!("../tauri.dev.conf.json"));
        assert_eq!(dev, "app.agio.sync.dev");
        let local = Path::new("C:/Users/player/AppData/Local");
        assert_ne!(local.join(&dev), shared_under(local));
        assert_eq!(shared_under(local), local.join(SHARED_IDENTIFIER));
    }

    #[test]
    fn the_dev_build_is_named_apart_from_prod() {
        let dev: serde_json::Value =
            serde_json::from_str(include_str!("../tauri.dev.conf.json")).expect("valid JSON");
        assert_eq!(dev["productName"], "Agio Sync Dev");
    }
}
