mod activation;
mod background;
mod backup;
mod channel;
mod commands;
mod data_status;
mod detect;
mod device;
mod endpoint;
mod fsutil;
mod guest;
mod history_cache;
mod history_pass;
mod history_wanted;
mod i18n;
mod instance;
mod link;
mod logs;
mod luatable;
mod main_window;
mod notify;
mod paths;
mod price_download;
mod secrets;
mod settings;
mod share_pass;
mod state;
#[cfg(test)]
mod testing;
mod tray;
mod update;
mod watcher;
mod window_state;
mod wow;

use agio_sync_core::api::ApiError;
use agio_sync_core::logging::{Logger, TraceContext};
use agio_sync_core::sync::SyncError;
use device::{DeviceAuth, FileStore, KeyringStore, DEVICE_CACHE_FILENAME};
use i18n::DEFAULT_LANGUAGE;
use settings::CloseBehavior;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use tauri::{AppHandle, Manager, RunEvent};
use tauri_plugin_dialog::{DialogExt, MessageDialogButtons, MessageDialogKind};

/// Shared state: the logger, and the device session (or why it could not start).
/// The product name the player sees: window title, tray, toasts. It comes from the build's `productName`, so the dev
/// build reads "Agio Sync Dev". The Agio addon keeps its own name.
pub fn product_name(app: &AppHandle) -> String {
    app.package_info().name.clone()
}

pub struct AppState {
    pub logger: Logger,
    pub device: Result<DeviceAuth, String>,
    pub runtime: Mutex<background::Runtime>,
    /// Serializes history passes (the cache and the file are written by one pass at a time).
    pub history_lock: Mutex<()>,
    /// The watch on the Agio SavedVariables; replaced when the addon folder changes.
    pub watch: Mutex<Option<watcher::WatchHandle>>,
    /// Serializes the sync passes (auto-sync, "Sync now", the tray). The tray shows "Syncing" while it is held.
    pub pass_gate: background::PassGate,
    /// The last good `historyWanted` list per account (opaque id), kept when a file cannot be read.
    pub wanted: Mutex<std::collections::HashMap<String, history_wanted::WantedList>>,
    /// The last good `AgioDB.priceDownload` choice per account (opaque id), kept when a file cannot be read.
    pub download_choice:
        Mutex<std::collections::HashMap<String, agio_sync_core::download_choice::DownloadChoice>>,
    /// The SavedVariables files whose Full Scans were already shared. Its lock serializes the share passes.
    pub share: Mutex<share_pass::ShareMemory>,
    /// The update state of this run: the newest version announced, a refused build, and the install in progress.
    pub update: Mutex<update::UpdateState>,
    /// The sign in of this run (see `link`): its memory and the gate of its requests to the Vault.
    pub link: link::LinkShared,
}

impl device::AuthFailure for SyncError {
    fn is_unauthorized(&self) -> bool {
        matches!(self, SyncError::Api(ApiError::Unauthorized { .. }))
    }
}

/// The settings for window events. A settings file that cannot be read is logged and treated as "no change".
fn window_settings(app: &AppHandle) -> Option<settings::AppSettings> {
    match commands::read_settings(app) {
        Ok(settings) => Some(settings),
        Err(err) => {
            app.state::<AppState>().logger.warn(
                "app",
                "window_settings_unreadable",
                &TraceContext::new(),
                0,
                serde_json::json!({ "error": err }),
            );
            None
        }
    }
}

fn data_dir(app: &AppHandle) -> Result<PathBuf, String> {
    crate::paths::local_dir(app)
}

/// The other channel is running. Logs it. A manual launch asks the player to close it (a native dialog on its own
/// thread, since it blocks); a sign-in launch exits without a word. Either way this process ends, and setup returns
/// early, so no window, tray or sync starts here.
fn announce_already_open(app: &AppHandle, autostart: bool) {
    let trace = TraceContext::new();
    let logger = match data_dir(app)
        .and_then(|dir| logs::open_logger(&dir.join("logs")).map_err(|err| err.to_string()))
    {
        Ok((logger, _)) => logger,
        Err(err) => {
            // The log folder is unavailable: no file log exists, so this line goes to stderr.
            let fallback = Logger::stderr();
            fallback.warn(
                "app",
                "logs_unavailable",
                &trace,
                0,
                serde_json::json!({ "error": err }),
            );
            fallback
        }
    };
    logger.info(
        "app",
        "other_channel_running",
        &trace,
        0,
        serde_json::json!({ "channel": channel::CHANNEL, "autostart": autostart }),
    );
    if instance::already_open_action(autostart) == instance::AlreadyOpenAction::Silent {
        app.exit(0);
        return;
    }
    let language = match commands::read_settings(app) {
        Ok(settings) => match i18n::resolve(&settings.language, i18n::windows_language()) {
            Some(code) => code.to_owned(),
            None => {
                logger.error(
                    "i18n",
                    "language_unknown",
                    &trace,
                    0,
                    serde_json::json!({ "setting": settings.language, "fallback": i18n::FALLBACK }),
                );
                i18n::FALLBACK.to_owned()
            }
        },
        Err(err) => {
            logger.warn(
                "app",
                "settings_unreadable",
                &trace,
                0,
                serde_json::json!({ "error": err }),
            );
            DEFAULT_LANGUAGE.to_owned()
        }
    };
    let message = i18n::text(&language, "instance.already_open");
    let title = product_name(app);
    let dialog_app = app.clone();
    std::thread::spawn(move || {
        // The plugin reports only whether the dialog was acknowledged, not why it was not: that is logged as it is.
        let acknowledged = dialog_app
            .dialog()
            .message(message)
            .title(title)
            .kind(MessageDialogKind::Warning)
            .buttons(MessageDialogButtons::Ok)
            .blocking_show();
        logger.info(
            "app",
            "other_channel_dialog_closed",
            &trace,
            0,
            serde_json::json!({ "acknowledged": acknowledged }),
        );
        dialog_app.exit(0);
    });
}

fn start_device(logger: &Logger, base_url: &str, data: &Path) -> Result<DeviceAuth, String> {
    let fallback = FileStore {
        path: data.join("device.bin"),
        logger: logger.clone(),
    };
    // An isolated test build keeps its key in its own folder: the OS credential store is shared by every build.
    let (key, source) = if crate::paths::isolated_root().is_some() {
        device::load_or_create_key(&fallback, &fallback, device::random_seed, logger)?
    } else {
        device::load_or_create_key(&KeyringStore, &fallback, device::random_seed, logger)?
    };
    logger.info(
        "device",
        "device_key_ready",
        &TraceContext::new(),
        0,
        serde_json::json!({ "source": format!("{source:?}") }),
    );
    // Test builds register their device with the label "e2e", so test devices can be told apart and removed later.
    let label = crate::paths::isolated_root().map(|_| "e2e".to_owned());
    DeviceAuth::new(
        base_url,
        key,
        data.join(DEVICE_CACHE_FILENAME),
        label,
        logger.clone(),
    )
    .map_err(|e| e.to_string())
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    tauri::Builder::default()
        // The single-instance plugin must be registered first: a second launch hands over to the first one.
        .plugin(tauri_plugin_single_instance::init(|app, args, _cwd| {
            // Test builds only: a second launch with `--e2e-tray <action>` runs that tray menu item in the first instance.
            if let Some(action) = tray::e2e_action(&args) {
                let app = app.clone();
                let _ = app
                    .clone()
                    .run_on_main_thread(move || tray::on_menu(&app, action));
                return;
            }
            main_window::show(app, "second_launch");
        }))
        .plugin(tauri_plugin_notification::init())
        .plugin(tauri_plugin_dialog::init())
        .plugin(tauri_plugin_updater::Builder::new().build())
        // The entry name is per channel (prod keeps "Agio Sync", the name existing entries use). The sign-in launch
        // carries `--autostart`, so the other-channel case can exit silently.
        .plugin(
            tauri_plugin_autostart::Builder::new()
                .app_name(channel::product_name())
                .args([channel::AUTOSTART_ARG])
                .build(),
        )
        .on_window_event(|window, event| {
            let app = window.app_handle();
            if window.label() != main_window::MAIN_LABEL {
                return;
            }
            if let tauri::WindowEvent::Resized(_) | tauri::WindowEvent::Moved(_) = event {
                main_window::remember(window);
            }
            match event {
                tauri::WindowEvent::CloseRequested { api, .. } => {
                    let settings = window_settings(app);
                    let to_tray = settings
                        .as_ref()
                        .is_some_and(|s| s.close_behavior == CloseBehavior::MinimizeToTray);
                    if to_tray {
                        // Not prevented: the window closes and is destroyed; the app keeps running from the tray.
                        notify::still_in_tray_once(app);
                    } else if settings.is_some() {
                        // "Quit the app" runs the same shutdown as the tray Quit item.
                        api.prevent_close();
                        app.exit(0);
                    }
                }
                tauri::WindowEvent::Resized(_)
                    if window.is_minimized().unwrap_or(false)
                        && window_settings(app).is_some_and(|s| s.always_minimize_to_tray) =>
                {
                    // Minimized to the tray: destroy the window so WebView2 frees its memory. "Open" recreates it.
                    let _ = window.destroy();
                    notify::still_in_tray_once(app);
                }
                _ => {}
            }
        })
        .setup(|app| {
            // Isolated test builds never take the shared mutex: they run beside the real app on purpose.
            if paths::isolated_root().is_none() {
                match instance::acquire()? {
                    instance::Start::First(guard) => {
                        app.manage(guard);
                    }
                    instance::Start::AlreadyOpen => {
                        announce_already_open(app.handle(), instance::launched_by_autostart());
                        return Ok(());
                    }
                }
            }
            let data = data_dir(app.handle())?;
            let shared = paths::shared_dir(app.handle())?;
            let (logger, removed) = logs::open_logger(&data.join("logs"))?;
            i18n::check_locales(&logger);
            let trace = TraceContext::new();
            logger.info(
                "app",
                "app_start",
                &trace,
                0,
                serde_json::json!({
                    "version": env!("CARGO_PKG_VERSION"),
                    "channel": channel::CHANNEL,
                    "identifier": app.config().identifier.clone(),
                    "pruned_logs": removed,
                }),
            );
            let device = match endpoint::server_url() {
                Ok(base) => start_device(&logger, &base, &shared),
                Err(err) => Err(err.to_string()),
            };
            if let Err(message) = &device {
                logger.error(
                    "device",
                    "device_start_failed",
                    &trace,
                    0,
                    serde_json::json!({ "error": message }),
                );
            }
            app.manage(AppState {
                logger,
                device,
                runtime: Mutex::new(background::Runtime::default()),
                history_lock: Mutex::new(()),
                watch: Mutex::new(None),
                pass_gate: background::PassGate::default(),
                wanted: Mutex::new(std::collections::HashMap::new()),
                download_choice: Mutex::new(std::collections::HashMap::new()),
                share: Mutex::new(share_pass::ShareMemory::default()),
                update: Mutex::new(update::UpdateState::default()),
                link: link::LinkShared::default(),
            });
            let settings = commands::load_settings(app.handle().clone())?;
            if let Err(message) =
                commands::apply_autostart(app.handle(), settings.start_with_windows)
            {
                app.state::<AppState>().logger.warn(
                    "app",
                    "autostart_not_applied",
                    &TraceContext::new(),
                    0,
                    serde_json::json!({ "error": message }),
                );
            }
            tray::install(app.handle())?;
            let autostart = instance::launched_by_autostart();
            let show_flag = instance::launched_with_show();
            let post_update_tray = update::take_post_update_tray(&data);
            if instance::should_start_in_tray(
                settings.start_minimized,
                autostart,
                show_flag,
                post_update_tray,
            ) {
                app.state::<AppState>().logger.info(
                    "app",
                    "start_in_tray",
                    &TraceContext::new(),
                    0,
                    serde_json::json!({
                        "start_minimized": settings.start_minimized,
                        "autostart": autostart,
                        "post_update_tray": post_update_tray,
                    }),
                );
            } else {
                main_window::show(app.handle(), "start");
            }
            if settings.auto_sync {
                background::start(app.handle())?;
            }
            tray::refresh(app.handle());
            update::start_daily_check(app.handle().clone());
            history_pass::start_watching(app.handle());
            let startup = app.handle().clone();
            std::thread::spawn(move || {
                let _ = history_pass::run(&startup, "app_start");
            });
            Ok(())
        })
        .invoke_handler(tauri::generate_handler![
            commands::load_settings,
            commands::save_settings,
            commands::save_realms,
            commands::detect_state,
            commands::set_ruleset,
            commands::set_manual_selection,
            commands::set_setup_done,
            commands::set_price_sharing,
            commands::sync_now,
            commands::get_runtime_status,
            commands::install_update,
            commands::get_app_info,
            commands::start_background_sync,
            commands::stop_background_sync,
            commands::list_backups,
            commands::restore_backup,
            commands::open_backups_folder,
            commands::get_missing_data_accounts,
            commands::get_price_download,
            commands::pick_addon_folder,
            commands::wow_running,
            commands::report_ui_error,
            commands::get_language,
            activation::get_activation_status,
            activation::activate_license,
            activation::register_guest,
            link::start_link,
            link::poll_link_status,
            link::cancel_link,
            link::get_account_status,
            link::unlink_account,
            link::open_account_page,
            link::reopen_link_browser
        ])
        .build(tauri::generate_context!())
        .expect("error while building Agio Sync desktop application")
        .run(|app, event| match event {
            // The last window closed (to the tray): keep running. An explicit exit (tray Quit, or the close button
            // with "quit") carries an exit code and is not prevented.
            RunEvent::ExitRequested { api, code, .. } if code.is_none() => api.prevent_exit(),
            // An early exit (the other channel is open) never built the app state, so there is nothing to stop.
            RunEvent::Exit if app.try_state::<AppState>().is_some() => {
                background::stop_and_wait(app)
            }
            _ => {}
        });
}
