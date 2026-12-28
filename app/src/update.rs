//! Updates of Agio Sync. A sync pass reads the latest app release from the manifest (`app.version`), and the Vault can
//! refuse this build (`426 update_required`). Neither opens a dialog. The state is kept here and shown in three places:
//! a slim message in the main window, an install item in the tray menu, and one OS notification per new version and app
//! run. The player starts the install from one of them: [`install`] asks the Vault's Tauri updater endpoint for the
//! installer, downloads and verifies it, installs it and restarts the app. The updater is asked only then, never by a
//! pass.

use crate::channel;
use crate::commands::read_settings;
use crate::endpoint;
use crate::notify;
use crate::tray;
use crate::AppState;
use agio_sync_core::api::ApiError;
use agio_sync_core::bridge::{AppRelease, BridgeClient};
use agio_sync_core::logging::{Logger, TraceContext};
use serde::Serialize;
use serde_json::json;
use std::path::Path;
use std::sync::PoisonError;
use std::time::Instant;
use tauri::{AppHandle, Emitter, Manager, Url};
use tauri_plugin_updater::UpdaterExt;

/// The version of the running app (`Cargo.toml`). The manifest's app release is compared with it.
pub const RUNNING_VERSION: &str = env!("CARGO_PKG_VERSION");

/// The `error` value the pass report carries when the Vault refuses this build (`426 update_required`).
pub const UPDATE_REQUIRED_ERROR: &str = "update_required";

/// The event the main window listens to: the update state changed, so it asks for the runtime status again.
pub const UPDATE_CHANGED_EVENT: &str = "update-changed";

/// The Vault route the Tauri updater calls. Public: the answer is a static JSON or `204` when there is no update.
const UPDATE_PATH: &str = "/v1/app/update";

/// What the app shows about updates. `None`: nothing. `Available`: a newer prod version is announced. `Required`: the
/// Vault refuses this build, so prices are paused until it is updated.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Status {
    None,
    Available,
    Required,
}

/// The status from the facts. A dev build never shows an update. A refused build is `Required`, whatever the manifest
/// says. Otherwise a newer `latest` version is `Available`.
pub fn decide_status(is_dev: bool, blocked: bool, latest: Option<&str>, current: &str) -> Status {
    if is_dev {
        Status::None
    } else if blocked {
        Status::Required
    } else if latest.is_some_and(|latest| is_newer(latest, current)) {
        Status::Available
    } else {
        Status::None
    }
}

/// Whether the one OS notice for the available version is due: the version is available and this app run has not
/// announced it yet. A new version is announced again.
pub fn notice_due(status: Status, latest: Option<&str>, notified: Option<&str>) -> bool {
    status == Status::Available && latest.is_some() && latest != notified
}

/// The update state of this app run.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct UpdateState {
    /// The newest version the Vault announced: the manifest's app release, or the version a `426` names.
    pub latest: Option<String>,
    /// The Vault refused this build (`426`). Cleared by the first successful pass.
    pub blocked: bool,
    /// The version whose OS notice was sent in this app run.
    pub notified: Option<String>,
    /// An install is running. One at a time: a double click or the tray and the window at once are refused.
    pub installing: bool,
    /// The last install attempt failed. Cleared when the next one starts.
    pub install_failed: bool,
}

impl UpdateState {
    /// Marks an install as running. `false` when one already runs.
    pub fn begin_install(&mut self) -> bool {
        if self.installing {
            return false;
        }
        self.installing = true;
        self.install_failed = false;
        true
    }

    /// Marks the install as finished, with its outcome.
    pub fn end_install(&mut self, failed: bool) {
        self.installing = false;
        self.install_failed = failed;
    }
}

/// What the window and the tray read: the status, the version it is about, and the install progress.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct UpdateView {
    pub status: Status,
    /// The version to install. Empty when there is no update to show.
    pub version: Option<String>,
    pub installing: bool,
    pub install_failed: bool,
}

/// The view of a state for a build (dev or prod) running `current`.
pub fn view_of(update: &UpdateState, is_dev: bool, current: &str) -> UpdateView {
    let status = decide_status(is_dev, update.blocked, update.latest.as_deref(), current);
    UpdateView {
        status,
        version: match status {
            Status::None => None,
            _ => update.latest.clone(),
        },
        installing: update.installing,
        install_failed: update.install_failed && status != Status::None,
    }
}

/// The `x.y.z` numbers of a version, or `None` when it is not exactly three numeric parts (pre-release and build
/// suffixes are not accepted).
pub fn parse_version(version: &str) -> Option<(u64, u64, u64)> {
    let mut parts = version.split('.');
    let triple = (
        numeric_part(parts.next())?,
        numeric_part(parts.next())?,
        numeric_part(parts.next())?,
    );
    if parts.next().is_some() {
        return None;
    }
    Some(triple)
}

fn numeric_part(part: Option<&str>) -> Option<u64> {
    let digits = part?;
    if digits.is_empty() || !digits.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    digits.parse().ok()
}

/// Whether `latest` is a newer `x.y.z` than `current`. An invalid version on either side is never newer.
pub fn is_newer(latest: &str, current: &str) -> bool {
    match (parse_version(latest), parse_version(current)) {
        (Some(latest), Some(current)) => latest > current,
        _ => false,
    }
}

/// Whether an update the Vault offers may be installed over this build: it must be a newer version. An older, equal or
/// unreadable version is refused.
pub fn offer_is_installable(offered: &str, current: &str) -> bool {
    is_newer(offered, current)
}

/// The updater endpoint on the Vault base URL, with the current version left for the updater to fill in.
pub fn update_url(base: &str) -> String {
    format!("{base}{UPDATE_PATH}?current={{{{current_version}}}}")
}

/// A bridge client for the Vault that announces the running version and the channel on manifest requests. Every
/// bridge client the app creates goes through here.
/// The Vault client of the app: it sends the running version and channel, and logs every request to the app's log.
pub fn bridge_client(base: impl Into<String>, logger: &Logger) -> Result<BridgeClient, ApiError> {
    Ok(BridgeClient::new(base)?
        .with_app_version(RUNNING_VERSION)
        .with_channel(channel::CHANNEL)
        .with_logger(logger.clone()))
}

/// Runs `f` on the update state. A lock poisoned by a panic still holds plain data, so its value is used.
fn with_state<T>(app: &AppHandle, f: impl FnOnce(&mut UpdateState) -> T) -> T {
    let state = app.state::<AppState>();
    let mut update = state.update.lock().unwrap_or_else(PoisonError::into_inner);
    f(&mut update)
}

/// The update state of this app run, as the window and the tray show it.
pub fn current_view(app: &AppHandle) -> UpdateView {
    with_state(app, |update| {
        view_of(update, channel::is_dev(), RUNNING_VERSION)
    })
}

/// Called by a bridge pass with the manifest's app release. Records the newest version. Never blocks the caller.
pub fn on_manifest_release(app: &AppHandle, release: Option<&AppRelease>) {
    let state = app.state::<AppState>();
    // Only the prod channel updates itself. A dev build ignores the release the manifest announces.
    if channel::is_dev() {
        state.logger.debug(
            "update",
            "update_skipped_dev_channel",
            &TraceContext::new(),
            0,
            json!({ "latest": release.map(|release| release.version.as_str()) }),
        );
        return;
    }
    let latest = release.map(|release| release.version.clone());
    let status = with_state(app, |update| {
        update.latest = latest;
        view_of(update, false, RUNNING_VERSION).status
    });
    state.logger.debug(
        "update",
        "update_checked",
        &TraceContext::new(),
        0,
        json!({ "status": format!("{status:?}") }),
    );
    publish(app);
}

/// The Vault refused this build (`426 update_required`): the app is blocked until it is updated. The blocked state
/// notifies once, when it is entered. Dev builds never notify.
pub fn on_update_required(app: &AppHandle, latest_version: &str) {
    let entering = with_state(app, |update| {
        let entering = !update.blocked;
        update.blocked = true;
        update.latest = Some(latest_version.to_owned());
        entering
    });
    let state = app.state::<AppState>();
    state.logger.warn(
        "update",
        "update_required",
        &TraceContext::new(),
        0,
        json!({
            "current": RUNNING_VERSION,
            "latest": latest_version,
            "entering": entering,
            "channel": channel::CHANNEL,
        }),
    );
    if entering && !channel::is_dev() {
        match read_settings(app) {
            Ok(settings) => {
                notify::show(app, &settings, notify::Kind::UpdateRequired);
            }
            Err(err) => state.logger.warn(
                "update",
                "settings_unreadable",
                &TraceContext::new(),
                0,
                json!({ "error": err }),
            ),
        }
    }
    publish(app);
}

/// A successful pass means the Vault accepts this build again: the blocked state ends.
pub fn clear_blocked(app: &AppHandle) {
    let was_blocked = with_state(app, |update| std::mem::replace(&mut update.blocked, false));
    if was_blocked {
        app.state::<AppState>().logger.info(
            "update",
            "update_block_cleared",
            &TraceContext::new(),
            0,
            json!({ "current": RUNNING_VERSION }),
        );
        publish(app);
    }
}

/// After a change of the state: sends the one notice of a newly available version, redraws the tray and tells the
/// window to read the state again. Called without the state lock held.
fn publish(app: &AppHandle) {
    let notice = with_state(app, |update| {
        let status = view_of(update, channel::is_dev(), RUNNING_VERSION).status;
        if notice_due(status, update.latest.as_deref(), update.notified.as_deref()) {
            update.notified = update.latest.clone();
            true
        } else {
            false
        }
    });
    if notice {
        match read_settings(app) {
            Ok(settings) => {
                notify::show(app, &settings, notify::Kind::UpdateAvailable);
            }
            Err(err) => app.state::<AppState>().logger.warn(
                "update",
                "settings_unreadable",
                &TraceContext::new(),
                0,
                json!({ "error": err }),
            ),
        }
    }
    tray::refresh(app);
    if let Err(err) = app.emit(UPDATE_CHANGED_EVENT, ()) {
        app.state::<AppState>().logger.warn(
            "update",
            "state_event_not_sent",
            &TraceContext::new(),
            0,
            json!({ "error": err.to_string() }),
        );
    }
}

/// Minimum time between automatic startup update checks (24 hours).
pub const STARTUP_CHECK_INTERVAL_SECS: u64 = 24 * 60 * 60;
const LAST_CHECK_FILENAME: &str = "last-update-check";
const POST_UPDATE_TRAY_FILENAME: &str = "post-update-tray";

/// Records that the app was hidden in the tray right before installing an update so the restarted process stays in the
/// tray instead of popping open and stealing focus.
fn mark_post_update_tray_at(data_dir: &Path, logger: &Logger, trace: &TraceContext) {
    let path = data_dir.join(POST_UPDATE_TRAY_FILENAME);
    if let Err(err) = crate::fsutil::write_atomic(&path, b"1") {
        logger.warn(
            "update",
            "post_update_tray_mark_failed",
            trace,
            0,
            json!({ "error": err }),
        );
    }
}

fn clear_post_update_tray_at(data_dir: &Path) {
    let _ = std::fs::remove_file(data_dir.join(POST_UPDATE_TRAY_FILENAME));
}

/// Consumes the post-update tray marker written before an update restart, returning whether the previous instance was
/// in the tray.
pub fn take_post_update_tray(data_dir: &Path) -> bool {
    let path = data_dir.join(POST_UPDATE_TRAY_FILENAME);
    if !path.is_file() {
        return false;
    }
    let _ = std::fs::remove_file(&path);
    true
}

/// Whether the startup update check should run given the last recorded Unix timestamp (seconds).
pub fn should_check_on_startup(last_unix: Option<u64>, now_unix: u64) -> bool {
    last_unix.is_none_or(|last| now_unix.saturating_sub(last) >= STARTUP_CHECK_INTERVAL_SECS)
}

fn unix_now_secs() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn last_check_path(app: &AppHandle) -> Result<std::path::PathBuf, String> {
    Ok(crate::paths::local_dir(app)?.join(LAST_CHECK_FILENAME))
}

fn read_last_check(app: &AppHandle) -> Option<u64> {
    let path = last_check_path(app).ok()?;
    std::fs::read_to_string(path).ok()?.trim().parse().ok()
}

fn write_last_check(app: &AppHandle, unix_secs: u64, logger: &Logger, trace: &TraceContext) {
    let result = last_check_path(app).and_then(|path| {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
        }
        std::fs::write(&path, unix_secs.to_string()).map_err(|e| e.to_string())
    });
    if let Err(err) = result {
        logger.warn(
            "update",
            "update_last_check_write_failed",
            trace,
            0,
            json!({ "error": err }),
        );
    }
}

/// Checks for an update once per day on app startup without blocking the UI or affecting the normal sync/426 flow.
pub fn start_daily_check(app: AppHandle) {
    if channel::is_dev() {
        return;
    }
    tauri::async_runtime::spawn(async move {
        let logger = app.state::<AppState>().logger.clone();
        let trace = TraceContext::new();
        let now = unix_now_secs();
        let last = read_last_check(&app);
        if !should_check_on_startup(last, now) {
            logger.debug(
                "update",
                "update_startup_check_skipped",
                &trace,
                0,
                json!({ "reason": "checked_today" }),
            );
            return;
        }
        let base = match endpoint::server_url() {
            Ok(base) => base,
            Err(err) => {
                logger.warn(
                    "update",
                    "update_startup_check_failed",
                    &trace,
                    0,
                    json!({ "error": err.to_string() }),
                );
                return;
            }
        };
        let started = Instant::now();
        match check(&app, &base, &trace).await {
            Ok(Some(found)) => {
                let version = found.version.clone();
                with_state(&app, |update| {
                    update.latest = Some(version.clone());
                });
                write_last_check(&app, now, &logger, &trace);
                logger.info(
                    "update",
                    "update_startup_check_found",
                    &trace,
                    elapsed_ms(started),
                    json!({ "latest": version }),
                );
                publish(&app);
            }
            Ok(None) => {
                write_last_check(&app, now, &logger, &trace);
                logger.debug(
                    "update",
                    "update_startup_check_none",
                    &trace,
                    elapsed_ms(started),
                    json!({}),
                );
            }
            Err(err) => {
                logger.warn(
                    "update",
                    "update_startup_check_failed",
                    &trace,
                    elapsed_ms(started),
                    json!({ "error": err }),
                );
            }
        }
    });
}

/// Starts the install on its own task, from the tray menu. The outcome is logged and shown in the window.
pub fn start_install(app: &AppHandle) {
    let app = app.clone();
    tauri::async_runtime::spawn(async move {
        // The failure is already logged and shown by `install`; nothing is left to report here.
        let _ = install(&app).await;
    });
}

/// Installs the newest update the Vault offers: asks the updater endpoint, downloads and verifies the installer,
/// installs it and restarts the app. One install at a time: a call while one runs is refused. A failure is logged,
/// shown in the window and returned as its text.
pub async fn install(app: &AppHandle) -> Result<(), String> {
    let logger = app.state::<AppState>().logger.clone();
    let trace = TraceContext::new();
    if channel::is_dev() {
        logger.warn(
            "update",
            "install_refused_dev_channel",
            &trace,
            0,
            json!({}),
        );
        return Err("updates are off on the dev channel".to_owned());
    }
    if !with_state(app, |update| update.begin_install()) {
        logger.info("update", "install_already_running", &trace, 0, json!({}));
        return Err("an install is already running".to_owned());
    }
    publish(app);
    let started = Instant::now();
    let result = run_install(app, &logger, &trace).await;
    logger.info(
        "update",
        "install_finished",
        &trace,
        elapsed_ms(started),
        json!({ "ok": result.is_ok() }),
    );
    with_state(app, |update| update.end_install(result.is_err()));
    publish(app);
    result
}

/// The check and the install of [`install`]. On success the app restarts and this does not return.
async fn run_install(app: &AppHandle, logger: &Logger, trace: &TraceContext) -> Result<(), String> {
    let base = match endpoint::server_url() {
        Ok(base) => base,
        Err(err) => {
            return Err(fail(
                app,
                logger,
                trace,
                "endpoint",
                &err.to_string(),
                Instant::now(),
            ))
        }
    };
    let check_started = Instant::now();
    logger.info(
        "update",
        "update_check_started",
        trace,
        0,
        json!({ "current": RUNNING_VERSION }),
    );
    let update = match check(app, &base, trace).await {
        Ok(Some(update)) => update,
        Ok(None) => {
            logger.info(
                "update",
                "update_check_done",
                trace,
                elapsed_ms(check_started),
                json!({ "result": "no_update" }),
            );
            // The updater has nothing newer: the offer goes away, unless the Vault still refuses this build.
            with_state(app, |update| {
                if !update.blocked {
                    update.latest = None;
                }
            });
            publish(app);
            return Ok(());
        }
        Err(err) => return Err(fail(app, logger, trace, "check", &err, check_started)),
    };
    logger.info(
        "update",
        "update_check_done",
        trace,
        elapsed_ms(check_started),
        json!({ "result": "update_available", "version": update.version }),
    );
    // The installer must be newer than this build: an older or equal version is never installed. The updater also
    // checks the version and the signature of the installer before it runs it.
    if !offer_is_installable(&update.version, &update.current_version) {
        return Err(fail(
            app,
            logger,
            trace,
            "version",
            "the offered version is not newer than this build",
            check_started,
        ));
    }

    let install_started = Instant::now();
    let stay_in_tray = app
        .get_webview_window(crate::main_window::MAIN_LABEL)
        .is_none();
    let local_dir = crate::paths::local_dir(app).ok();
    if stay_in_tray {
        if let Some(dir) = local_dir.as_deref() {
            mark_post_update_tray_at(dir, logger, trace);
        }
    }
    logger.info(
        "update",
        "update_install_started",
        trace,
        0,
        json!({ "version": update.version, "stay_in_tray": stay_in_tray }),
    );
    match update.download_and_install(|_, _| {}, || {}).await {
        Ok(()) => {
            // On Windows the updater starts the installer and ends this process itself, so this line is reached on the
            // other platforms only.
            logger.info(
                "update",
                "update_install_done",
                trace,
                elapsed_ms(install_started),
                json!({ "version": update.version }),
            );
            app.restart()
        }
        Err(err) => {
            if stay_in_tray {
                if let Some(dir) = local_dir.as_deref() {
                    clear_post_update_tray_at(dir);
                }
            }
            Err(fail(
                app,
                logger,
                trace,
                "install",
                &err.to_string(),
                install_started,
            ))
        }
    }
}

/// Asks the Vault's updater endpoint for the newest installer. `None` when there is no update.
async fn check(
    app: &AppHandle,
    base: &str,
    trace: &TraceContext,
) -> Result<Option<tauri_plugin_updater::Update>, String> {
    let url = Url::parse(&update_url(base)).map_err(|err| err.to_string())?;
    let updater = app
        .updater_builder()
        .endpoints(vec![url])
        .map_err(|err| err.to_string())?
        .header("traceparent", trace.traceparent())
        .map_err(|err| err.to_string())?
        .build()
        .map_err(|err| err.to_string())?;
    updater.check().await.map_err(|err| err.to_string())
}

/// Logs a failed step with its error and shows the failure notification. Returns the error text for the caller.
fn fail(
    app: &AppHandle,
    logger: &Logger,
    trace: &TraceContext,
    stage: &str,
    error: &str,
    started: Instant,
) -> String {
    logger.error(
        "update",
        "update_failed",
        trace,
        elapsed_ms(started),
        json!({ "stage": stage, "error": error }),
    );
    match read_settings(app) {
        Ok(settings) => {
            notify::show(app, &settings, notify::Kind::UpdateFailed);
        }
        Err(err) => logger.warn(
            "update",
            "settings_unreadable",
            trace,
            0,
            json!({ "error": err }),
        ),
    }
    error.to_owned()
}

fn elapsed_ms(started: Instant) -> u64 {
    u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn newer_means_a_higher_x_y_z() {
        assert!(is_newer("0.12.2", "0.12.1"));
        assert!(is_newer("0.13.0", "0.12.9"));
        assert!(is_newer("1.0.0", "0.99.99"));
        assert!(!is_newer("0.12.1", "0.12.1"));
        assert!(!is_newer("0.12.0", "0.12.1"));
    }

    #[test]
    fn numbers_are_compared_as_numbers_not_as_text() {
        assert!(is_newer("0.12.10", "0.12.9"));
        assert!(!is_newer("0.12.9", "0.12.10"));
    }

    #[test]
    fn invalid_versions_are_never_newer() {
        assert!(!is_newer("", "0.12.1"));
        assert!(!is_newer("0.12", "0.12.1"));
        assert!(!is_newer("0.12.1.1", "0.12.1"));
        assert!(!is_newer("0.12.x", "0.12.1"));
        assert!(!is_newer("0.12.2-beta.1", "0.12.1"));
        assert!(!is_newer("v0.12.2", "0.12.1"));
        assert!(!is_newer("0.12.2", "garbage"));
        assert!(!is_newer("0.12.2", ""));
    }

    #[test]
    fn an_older_or_equal_offer_is_never_installed() {
        assert!(offer_is_installable("0.12.12", "0.12.11"));
        assert!(!offer_is_installable("0.12.10", "0.12.11"), "a downgrade");
        assert!(
            !offer_is_installable("0.12.11", "0.12.11"),
            "the same version"
        );
        assert!(
            !offer_is_installable("v0.12.12", "0.12.11"),
            "an unreadable version"
        );
    }

    #[test]
    fn a_newer_prod_version_is_available() {
        assert_eq!(
            decide_status(false, false, Some("0.12.2"), "0.12.1"),
            Status::Available
        );
    }

    #[test]
    fn the_same_or_an_older_version_is_none() {
        assert_eq!(
            decide_status(false, false, Some("0.12.1"), "0.12.1"),
            Status::None
        );
        assert_eq!(
            decide_status(false, false, Some("0.12.0"), "0.12.1"),
            Status::None
        );
        assert_eq!(decide_status(false, false, None, "0.12.1"), Status::None);
    }

    #[test]
    fn a_refused_build_is_required_whatever_the_manifest_says() {
        assert_eq!(decide_status(false, true, None, "0.12.1"), Status::Required);
        assert_eq!(
            decide_status(false, true, Some("0.12.1"), "0.12.1"),
            Status::Required
        );
    }

    #[test]
    fn a_dev_build_never_shows_an_update() {
        assert_eq!(
            decide_status(true, false, Some("0.13.0"), "0.12.1"),
            Status::None
        );
        assert_eq!(
            decide_status(true, true, Some("0.13.0"), "0.12.1"),
            Status::None
        );
    }

    #[test]
    fn one_notice_per_available_version_per_run() {
        // First time the version is available: notify.
        assert!(notice_due(Status::Available, Some("0.12.2"), None));
        // Already announced in this run: no second notice.
        assert!(!notice_due(
            Status::Available,
            Some("0.12.2"),
            Some("0.12.2")
        ));
        // A newer version later in the same run: notify once for it.
        assert!(notice_due(
            Status::Available,
            Some("0.12.3"),
            Some("0.12.2")
        ));
    }

    #[test]
    fn the_available_notice_is_not_due_for_other_states() {
        assert!(!notice_due(Status::Required, Some("0.12.2"), None));
        assert!(!notice_due(Status::None, Some("0.12.2"), None));
        assert!(!notice_due(Status::Available, None, None));
    }

    #[test]
    fn the_view_shows_the_version_only_while_there_is_an_update() {
        let mut state = UpdateState {
            latest: Some("0.12.2".to_owned()),
            ..UpdateState::default()
        };
        let available = view_of(&state, false, "0.12.1");
        assert_eq!(available.status, Status::Available);
        assert_eq!(available.version.as_deref(), Some("0.12.2"));

        state.latest = Some("0.12.1".to_owned());
        let none = view_of(&state, false, "0.12.1");
        assert_eq!(none.status, Status::None);
        assert_eq!(none.version, None);
    }

    #[test]
    fn a_failed_install_is_not_shown_without_an_update() {
        let state = UpdateState {
            install_failed: true,
            ..UpdateState::default()
        };
        assert!(!view_of(&state, false, "0.12.1").install_failed);
    }

    #[test]
    fn one_install_at_a_time() {
        let mut state = UpdateState::default();
        assert!(state.begin_install());
        assert!(!state.begin_install(), "a double click is refused");
        assert!(state.installing);
        state.end_install(true);
        assert!(!state.installing);
        assert!(state.install_failed);
        assert!(
            state.begin_install(),
            "a new install starts and clears the failure"
        );
        assert!(!state.install_failed);
    }

    #[test]
    fn update_url_keeps_the_current_version_template_for_the_updater() {
        let url = update_url("http://127.0.0.1:28185");
        assert_eq!(
            url,
            "http://127.0.0.1:28185/v1/app/update?current={{current_version}}"
        );
        assert!(Url::parse(&url).is_ok());
    }

    #[test]
    fn daily_update_check_runs_once_per_day() {
        assert!(should_check_on_startup(None, 1_000_000));
        assert!(!should_check_on_startup(Some(1_000_000), 1_000_000 + 3600));
        assert!(!should_check_on_startup(
            Some(1_000_000),
            1_000_000 + STARTUP_CHECK_INTERVAL_SECS - 1
        ));
        assert!(should_check_on_startup(
            Some(1_000_000),
            1_000_000 + STARTUP_CHECK_INTERVAL_SECS
        ));
        assert!(!should_check_on_startup(Some(2_000_000), 1_000_000));
    }

    #[test]
    fn post_update_tray_marker_is_consumed_once() {
        let dir =
            std::env::temp_dir().join(format!("agio-test-post-update-tray-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("dir");
        assert!(!take_post_update_tray(&dir));
        mark_post_update_tray_at(&dir, &Logger::stdout(), &TraceContext::new());
        assert!(take_post_update_tray(&dir));
        assert!(!take_post_update_tray(&dir), "consumed on first read");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
