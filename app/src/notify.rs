//! Desktop notifications, gated by the five switches in the settings. Texts come from `i18n`.

use crate::commands::{read_settings, settings_path};
use crate::settings::AppSettings;
use crate::AppState;
use agio_sync_core::logging::TraceContext;
use tauri::{AppHandle, Manager};
use tauri_plugin_notification::{NotificationExt, PermissionState};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    NewPrices,
    SyncProblem,
    History,
    DataMissing,
    BackupProblem,
    StillInTray,
    UpdateFailed,
    UpdateRequired,
    UpdateAvailable,
}

impl Kind {
    pub fn text_key(self) -> &'static str {
        match self {
            Self::NewPrices => "notify.new_prices",
            Self::SyncProblem => "notify.sync_problem",
            Self::History => "notify.history_ready",
            Self::DataMissing => "notify.data_missing",
            Self::BackupProblem => "notify.backup_problem",
            Self::StillInTray => "notify.still_in_tray",
            Self::UpdateFailed => "notify.update_failed",
            Self::UpdateRequired => "notify.update_required",
            Self::UpdateAvailable => "notify.update_available",
        }
    }

    pub fn enabled_in(self, settings: &AppSettings) -> bool {
        match self {
            Self::NewPrices => settings.notify_new_prices,
            Self::SyncProblem => settings.notify_sync_problems,
            Self::History => settings.notify_history,
            Self::DataMissing | Self::BackupProblem => settings.notify_backup,
            Self::StillInTray => settings.notify_still_in_tray,
            // The update notices follow the sync switch, as the failed update check and install always did.
            Self::UpdateFailed | Self::UpdateRequired | Self::UpdateAvailable => {
                settings.notify_sync_problems
            }
        }
    }
}

/// "New prices ready" is raised only after a pass that wrote new data (not after `304`), and only while WoW runs:
/// the addon reads the new prices at login or `/reload`, so the hint is useful only then (Q7).
pub fn should_notify_new_prices(ok: bool, synced: usize, wow_running: bool) -> bool {
    ok && synced > 0 && wow_running
}

/// Shows a notification when its switch is on. Returns whether it was shown. A denied permission is logged, not
/// retried.
pub fn show(app: &AppHandle, settings: &AppSettings, kind: Kind) -> bool {
    let state = app.state::<AppState>();
    let logger = &state.logger;
    let trace = TraceContext::new();
    let name = format!("{kind:?}");
    if !kind.enabled_in(settings) {
        logger.debug(
            "notify",
            "notification_off",
            &trace,
            0,
            serde_json::json!({ "kind": name }),
        );
        return false;
    }
    let notifier = app.notification();
    let granted = match notifier.permission_state() {
        Ok(PermissionState::Granted) => true,
        Ok(_) => matches!(notifier.request_permission(), Ok(PermissionState::Granted)),
        Err(err) => {
            logger.warn(
                "notify",
                "permission_unavailable",
                &trace,
                0,
                serde_json::json!({ "error": err.to_string() }),
            );
            false
        }
    };
    if !granted {
        logger.warn(
            "notify",
            "notification_not_granted",
            &trace,
            0,
            serde_json::json!({ "kind": name }),
        );
        return false;
    }
    let lang = crate::i18n::language_of(app, &settings.language);
    let body = crate::i18n::text(lang, kind.text_key());
    match notifier
        .builder()
        .title(crate::product_name(app))
        .body(body)
        .show()
    {
        Ok(()) => {
            logger.info(
                "notify",
                "notification_shown",
                &trace,
                0,
                serde_json::json!({ "kind": name }),
            );
            true
        }
        Err(err) => {
            logger.error(
                "notify",
                "notification_failed",
                &trace,
                0,
                serde_json::json!({ "kind": name, "error": err.to_string() }),
            );
            false
        }
    }
}

/// Shows "Still in the tray" once, the first time the window is hidden to the tray.
pub fn still_in_tray_once(app: &AppHandle) {
    let state = app.state::<AppState>();
    let logger = &state.logger;
    let trace = TraceContext::new();
    let mut settings = match read_settings(app) {
        Ok(settings) => settings,
        Err(err) => {
            logger.warn(
                "notify",
                "settings_unreadable",
                &trace,
                0,
                serde_json::json!({ "error": err }),
            );
            return;
        }
    };
    if settings.still_in_tray_shown || !Kind::StillInTray.enabled_in(&settings) {
        return;
    }
    if !show(app, &settings, Kind::StillInTray) {
        return;
    }
    settings.still_in_tray_shown = true;
    let saved = settings_path(app).and_then(|path| settings.save(&path).map_err(|e| e.to_string()));
    if let Err(err) = saved {
        logger.warn(
            "notify",
            "still_in_tray_not_saved",
            &trace,
            0,
            serde_json::json!({ "error": err }),
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn new_prices_need_new_data_and_a_running_wow() {
        assert!(should_notify_new_prices(true, 1, true));
        assert!(
            !should_notify_new_prices(true, 0, true),
            "304 is not new data"
        );
        assert!(!should_notify_new_prices(true, 1, false), "WoW closed");
        assert!(!should_notify_new_prices(false, 1, true), "failed pass");
    }

    #[test]
    fn backup_problem_follows_the_backup_switch() {
        let mut settings = AppSettings::default();
        assert!(Kind::BackupProblem.enabled_in(&settings));
        settings.notify_backup = false;
        assert!(!Kind::BackupProblem.enabled_in(&settings));
        assert!(!Kind::DataMissing.enabled_in(&settings));
    }
}
