//! The release channel of this build: `prod` (the published app) or `dev` (the test build). It is chosen at build time
//! by `AGIO_SYNC_CHANNEL` (see `build.rs`). Only the prod channel checks for updates; a dev build never does.

/// The channel this build was made for. `prod` when the build did not set `AGIO_SYNC_CHANNEL`.
pub const CHANNEL: &str = env!("AGIO_SYNC_CHANNEL");

pub const DEV: &str = "dev";

/// Whether this is the dev channel build.
pub fn is_dev() -> bool {
    CHANNEL == DEV
}

/// The product name of the prod build. Also the autostart entry name: changing it would orphan the entry of every prod
/// user who has start-with-Windows on. Must equal `productName` in `tauri.conf.json`.
pub const PROD_PRODUCT_NAME: &str = "Agio Sync";

/// The product name of the dev build. Must equal `productName` in `tauri.dev.conf.json`.
pub const DEV_PRODUCT_NAME: &str = "Agio Sync Dev";

/// The product name of this build: the autostart entry name, and the name the window and the tray show.
pub fn product_name() -> &'static str {
    if is_dev() {
        DEV_PRODUCT_NAME
    } else {
        PROD_PRODUCT_NAME
    }
}

/// The argument the autostart entry passes at Windows sign-in, so a sign-in launch can be told from a manual one.
pub const AUTOSTART_ARG: &str = "--autostart";
/// The argument that forces showing the main window on startup even when `start_minimized` or `--autostart` is active.
pub const SHOW_ARG: &str = "--show";

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_build_channel_is_a_known_one() {
        assert!(
            CHANNEL == "prod" || CHANNEL == DEV,
            "unknown channel {CHANNEL}"
        );
    }

    #[test]
    fn is_dev_follows_the_channel() {
        assert_eq!(is_dev(), CHANNEL == DEV);
    }

    #[test]
    fn the_product_names_match_the_build_configs() {
        let prod: serde_json::Value =
            serde_json::from_str(include_str!("../tauri.conf.json")).expect("valid JSON");
        let dev: serde_json::Value =
            serde_json::from_str(include_str!("../tauri.dev.conf.json")).expect("valid JSON");
        assert_eq!(prod["productName"], PROD_PRODUCT_NAME);
        assert_eq!(dev["productName"], DEV_PRODUCT_NAME);
    }

    #[test]
    fn the_autostart_name_of_prod_is_unchanged() {
        assert_eq!(PROD_PRODUCT_NAME, "Agio Sync");
    }
}
