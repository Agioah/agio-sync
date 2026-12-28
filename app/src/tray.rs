//! The tray icon: a status dot on the app icon, a status header, and the menu. The status is decided from facts by
//! [`decide`]; [`refresh`] reads the facts and redraws the icon, tooltip and menu.

use crate::backup::{accounts_with_missing_data, backups_root};
use crate::commands::{read_settings, set_auto_sync};
use crate::detect::{effective_addon_dir, forever_dir_of};
use crate::i18n;
use crate::settings::AppSettings;
use crate::update::{self, Status, UpdateView};
use crate::AppState;
use agio_sync_core::config::ScheduleMode;
use agio_sync_core::logging::TraceContext;
use tauri::image::Image;
use tauri::menu::{IsMenuItem, Menu, MenuItem, PredefinedMenuItem};
use tauri::tray::{MouseButton, MouseButtonState, TrayIcon, TrayIconBuilder, TrayIconEvent};
use tauri::{AppHandle, Manager};

pub const TRAY_ID: &str = "agio-sync-tray";
const DOT_RADIUS_MIN: u32 = 3;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrayStatus {
    Syncing,
    MissingData,
    Offline,
    AddonOutdated,
    SetupPending,
    Paused,
    UpToDate,
}

impl TrayStatus {
    pub fn text_key(self) -> &'static str {
        match self {
            Self::Syncing => "tray.status_syncing",
            Self::MissingData => "tray.status_missing_data",
            Self::Offline => "tray.status_offline",
            Self::AddonOutdated => "tray.status_addon_outdated",
            Self::SetupPending => "tray.status_setup_pending",
            Self::Paused => "tray.status_paused",
            Self::UpToDate => "tray.status_up_to_date",
        }
    }

    /// The colour of the status dot, RGBA.
    pub fn dot(self) -> [u8; 4] {
        match self {
            Self::UpToDate => [46, 160, 67, 255],
            Self::Syncing => [30, 136, 229, 255],
            Self::MissingData => [229, 57, 53, 255],
            Self::SetupPending => [242, 184, 75, 255],
            Self::Offline | Self::AddonOutdated | Self::Paused => [128, 128, 128, 255],
        }
    }
}

/// The status from the facts. Order: syncing, then missing data, then a failed last pass (the addon when the addon is
/// the cause, else offline), then paused, then up to date.
pub fn decide(
    syncing: bool,
    missing_data: bool,
    setup_pending: bool,
    last_ok: Option<bool>,
    addon_cause: bool,
    auto_sync: bool,
) -> TrayStatus {
    if syncing {
        TrayStatus::Syncing
    } else if missing_data {
        TrayStatus::MissingData
    } else if setup_pending {
        TrayStatus::SetupPending
    } else if last_ok == Some(false) {
        if addon_cause {
            TrayStatus::AddonOutdated
        } else {
            TrayStatus::Offline
        }
    } else if !auto_sync {
        TrayStatus::Paused
    } else {
        TrayStatus::UpToDate
    }
}

/// The error codes of a failed pass that say the addon is the cause: it is old, mixed or incomplete. The same codes as
/// the window (`ui/js/main.js`, `isAddonCause`); `update_sync` is the app that is too old for the addon, not the addon.
const ADDON_CAUSE_PREFIXES: [&str; 3] = [
    "addon_version_mismatch:update_addon",
    "addon_version_mismatch:mixed_install",
    "addon_version_mismatch:invalid_manifest",
];

/// True when the error of a failed pass says the addon is the cause (see [`ADDON_CAUSE_PREFIXES`]).
pub fn is_addon_cause(error: Option<&str>) -> bool {
    error.is_some_and(|error| {
        ADDON_CAUSE_PREFIXES
            .iter()
            .any(|prefix| error.starts_with(prefix))
    })
}

/// Paints a filled dot in the bottom-right corner of an RGBA image. Pixels outside the image are left alone; a buffer
/// of the wrong size is returned unchanged.
pub fn with_status_dot(rgba: &[u8], width: u32, height: u32, color: [u8; 4]) -> Vec<u8> {
    let mut out = rgba.to_vec();
    if width == 0 || height == 0 || rgba.len() != (width as usize) * (height as usize) * 4 {
        return out;
    }
    let radius = (width.min(height) / 4).max(DOT_RADIUS_MIN) as i64;
    let cx = width as i64 - radius - 1;
    let cy = height as i64 - radius - 1;
    for y in 0..height as i64 {
        for x in 0..width as i64 {
            let (dx, dy) = (x - cx, y - cy);
            if dx * dx + dy * dy > radius * radius {
                continue;
            }
            let index = ((y as usize) * (width as usize) + x as usize) * 4;
            out[index..index + 4].copy_from_slice(&color);
        }
    }
    out
}

fn status_icon(app: &AppHandle, status: TrayStatus) -> Option<Image<'static>> {
    let base = app.default_window_icon()?;
    let rgba = with_status_dot(base.rgba(), base.width(), base.height(), status.dot());
    Some(Image::new_owned(rgba, base.width(), base.height()))
}

fn gather(app: &AppHandle, settings: &AppSettings) -> (bool, bool, bool, Option<bool>, bool) {
    let state = app.state::<AppState>();
    let syncing = state.pass_gate.is_running();
    let (last_ok, setup_pending, addon_cause) = state
        .runtime
        .lock()
        .ok()
        .and_then(|runtime| {
            runtime.last.as_ref().map(|report| {
                (
                    Some(report.ok),
                    report.setup_pending.is_some(),
                    !report.ok && is_addon_cause(report.error.as_deref()),
                )
            })
        })
        .unwrap_or((None, false, false));
    let addon = effective_addon_dir(&settings.output_dir);
    let missing = match (addon.as_deref().and_then(forever_dir_of), backups_root(app)) {
        (Some(forever), Ok(root)) => !accounts_with_missing_data(&forever, &root).is_empty(),
        _ => false,
    };
    (syncing, missing, setup_pending, last_ok, addon_cause)
}

/// Redraws the tray: icon, tooltip and menu. Called at start, when a pass starts and ends, and when data changes.
pub fn refresh(app: &AppHandle) {
    let state = app.state::<AppState>();
    let trace = TraceContext::new();
    let settings = match read_settings(app) {
        Ok(settings) => settings,
        Err(err) => {
            state.logger.warn(
                "tray",
                "settings_unreadable",
                &trace,
                0,
                serde_json::json!({ "error": err }),
            );
            return;
        }
    };
    let (syncing, missing, setup_pending, last_ok, addon_cause) = gather(app, &settings);
    let status = decide(
        syncing,
        missing,
        setup_pending,
        last_ok,
        addon_cause,
        settings.auto_sync,
    );
    let Some(tray) = app.tray_by_id(TRAY_ID) else {
        return;
    };
    let lang = i18n::language_of(app, &settings.language).to_owned();
    let text = i18n::text(&lang, status.text_key());
    let update = update::current_view(app);
    if let Some(icon) = status_icon(app, status) {
        if let Err(err) = tray.set_icon(Some(icon)) {
            state.logger.warn(
                "tray",
                "icon_not_set",
                &trace,
                0,
                serde_json::json!({ "error": err.to_string() }),
            );
        }
    }
    let _ = tray.set_tooltip(Some(format!("{}: {text}", crate::product_name(app))));
    match build_menu(app, &lang, &text, settings.auto_sync, &update) {
        Ok(menu) => {
            let _ = tray.set_menu(Some(menu));
        }
        Err(err) => state.logger.warn(
            "tray",
            "menu_not_built",
            &trace,
            0,
            serde_json::json!({ "error": err.to_string() }),
        ),
    }
    state.logger.debug(
        "tray",
        "tray_refreshed",
        &trace,
        0,
        serde_json::json!({ "status": format!("{status:?}") }),
    );
}

fn build_menu(
    app: &AppHandle,
    lang: &str,
    status_text: &str,
    auto_sync: bool,
    update: &UpdateView,
) -> tauri::Result<Menu<tauri::Wry>> {
    let header = MenuItem::with_id(app, "status", status_text, false, None::<&str>)?;
    // The install item exists only while an update is offered; it is greyed out while the install runs.
    let install = match (&update.version, update.status) {
        (Some(version), status) if status != Status::None => {
            let (key, args) = if update.installing {
                ("tray.installing_update", Vec::new())
            } else {
                ("tray.install_update", vec![("version", version.as_str())])
            };
            Some(MenuItem::with_id(
                app,
                "install_update",
                i18n::text_with(lang, key, &args),
                !update.installing,
                None::<&str>,
            )?)
        }
        _ => None,
    };
    let open = MenuItem::with_id(
        app,
        "open",
        i18n::text(lang, "tray.open"),
        true,
        None::<&str>,
    )?;
    let sync = MenuItem::with_id(
        app,
        "sync_now",
        i18n::text(lang, "tray.sync_now"),
        true,
        None::<&str>,
    )?;
    let toggle_key = if auto_sync {
        "tray.pause"
    } else {
        "tray.resume"
    };
    let toggle = MenuItem::with_id(
        app,
        "toggle_auto",
        i18n::text(lang, toggle_key),
        true,
        None::<&str>,
    )?;
    let options = MenuItem::with_id(
        app,
        "options",
        i18n::text(lang, "tray.options"),
        true,
        None::<&str>,
    )?;
    let quit = MenuItem::with_id(
        app,
        "quit",
        i18n::text(lang, "tray.quit"),
        true,
        None::<&str>,
    )?;
    let separator_a = PredefinedMenuItem::separator(app)?;
    let separator_b = PredefinedMenuItem::separator(app)?;
    let separator_u = PredefinedMenuItem::separator(app)?;
    let mut items: Vec<&dyn IsMenuItem<tauri::Wry>> = vec![&header, &separator_a];
    if let Some(install) = &install {
        items.push(install);
        items.push(&separator_u);
    }
    items.push(&open);
    items.push(&sync);
    items.push(&toggle);
    items.push(&options);
    items.push(&separator_b);
    items.push(&quit);
    Menu::with_items(app, &items)
}

/// The tray menu id for a test trigger (`--e2e-tray <action>`). Only isolated test builds honour it.
pub fn e2e_action(args: &[String]) -> Option<&'static str> {
    crate::paths::isolated_root()?;
    parse_e2e_action(args)
}

fn parse_e2e_action(args: &[String]) -> Option<&'static str> {
    let position = args.iter().position(|arg| arg == "--e2e-tray")?;
    match args.get(position + 1)?.as_str() {
        "open" => Some("open"),
        "sync" => Some("sync_now"),
        "pause" => Some("toggle_auto"),
        "options" => Some("options"),
        "quit" => Some("quit"),
        _ => None,
    }
}

pub fn on_menu(app: &AppHandle, id: &str) {
    let state = app.state::<AppState>();
    let trace = TraceContext::new();
    state.logger.info(
        "tray",
        "menu_clicked",
        &trace,
        0,
        serde_json::json!({ "item": id }),
    );
    match id {
        "open" => crate::main_window::show(app, "tray_menu"),
        // Runs on the main thread; the window is built on an async task (see main_window::show_options).
        "options" => crate::main_window::show_options(app, None, "tray_menu"),
        "sync_now" => {
            let app = app.clone();
            std::thread::spawn(move || {
                // `None`: a pass is already running. run_pass logs the refusal.
                let _ = crate::background::run_pass(&app, ScheduleMode::Once);
            });
        }
        "install_update" => update::start_install(app),
        "toggle_auto" => {
            let enabled = read_settings(app).map(|s| !s.auto_sync).unwrap_or(true);
            if let Err(err) = set_auto_sync(app, enabled) {
                state.logger.error(
                    "tray",
                    "toggle_failed",
                    &trace,
                    0,
                    serde_json::json!({ "error": err }),
                );
            }
            refresh(app);
        }
        "quit" => app.exit(0),
        _ => {}
    }
}

/// Creates the tray icon with its menu. A left click opens the window.
pub fn install(app: &AppHandle) -> tauri::Result<()> {
    let settings = read_settings(app).unwrap_or_else(|err| {
        app.state::<AppState>().logger.warn(
            "tray",
            "settings_unreadable",
            &TraceContext::new(),
            0,
            serde_json::json!({ "error": err }),
        );
        AppSettings::default()
    });
    let lang = i18n::language_of(app, &settings.language);
    let text = i18n::text(lang, TrayStatus::UpToDate.text_key());
    let menu = build_menu(
        app,
        lang,
        &text,
        settings.auto_sync,
        &update::current_view(app),
    )?;
    let mut builder = TrayIconBuilder::with_id(TRAY_ID)
        .tooltip(crate::product_name(app))
        .menu(&menu)
        .show_menu_on_left_click(false)
        .on_menu_event(|app, event| on_menu(app, event.id().as_ref()))
        .on_tray_icon_event(|tray: &TrayIcon, event| {
            if let TrayIconEvent::Click {
                button: MouseButton::Left,
                button_state: MouseButtonState::Up,
                ..
            } = event
            {
                crate::main_window::show(tray.app_handle(), "tray_click");
            }
        });
    if let Some(icon) = status_icon(app, TrayStatus::UpToDate) {
        builder = builder.icon(icon);
    }
    builder.build(app)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    #[test]
    fn e2e_tray_arguments_map_to_menu_items() {
        let args = |list: &[&str]| list.iter().map(|s| s.to_string()).collect::<Vec<String>>();
        assert_eq!(
            parse_e2e_action(&args(&["app.exe", "--e2e-tray", "options"])),
            Some("options")
        );
        assert_eq!(
            parse_e2e_action(&args(&["app.exe", "--e2e-tray", "sync"])),
            Some("sync_now")
        );
        assert_eq!(
            parse_e2e_action(&args(&["app.exe", "--e2e-tray", "pause"])),
            Some("toggle_auto")
        );
        assert_eq!(
            parse_e2e_action(&args(&["app.exe", "--e2e-tray", "nope"])),
            None
        );
        assert_eq!(parse_e2e_action(&args(&["app.exe"])), None);
    }

    use super::*;

    #[test]
    fn decide_prefers_syncing_then_missing_then_setup_then_offline_then_paused() {
        assert_eq!(
            decide(true, true, true, Some(false), false, false),
            TrayStatus::Syncing
        );
        assert_eq!(
            decide(false, true, true, Some(false), false, false),
            TrayStatus::MissingData
        );
        assert_eq!(
            decide(false, false, true, Some(false), false, false),
            TrayStatus::SetupPending
        );
        assert_eq!(
            decide(false, false, false, Some(false), false, true),
            TrayStatus::Offline
        );
        assert_eq!(
            decide(false, false, false, Some(true), false, false),
            TrayStatus::Paused
        );
        assert_eq!(
            decide(false, false, false, None, false, true),
            TrayStatus::UpToDate
        );
        assert_eq!(
            decide(false, false, false, Some(true), false, true),
            TrayStatus::UpToDate
        );
    }

    #[test]
    fn a_pending_setup_is_not_offline() {
        // The house is not ready yet: that is a state to finish, not a connection problem.
        assert_ne!(
            decide(false, false, true, Some(true), false, true),
            TrayStatus::Offline
        );
        assert_eq!(
            decide(false, false, true, Some(true), false, true),
            TrayStatus::SetupPending
        );
    }

    #[test]
    fn a_failed_pass_caused_by_the_addon_says_the_addon_is_out_of_date() {
        // The same failure as the window: the addon is old or incomplete, so the tray says so, not "offline".
        assert_eq!(
            decide(false, false, false, Some(false), true, true),
            TrayStatus::AddonOutdated
        );
        assert_eq!(
            decide(false, false, false, Some(false), false, true),
            TrayStatus::Offline
        );
        // A pass that is still running says so first.
        assert_eq!(
            decide(true, false, false, Some(false), true, true),
            TrayStatus::Syncing
        );
    }

    #[test]
    fn only_the_addon_codes_that_are_the_addons_fault_count_as_addon_causes() {
        assert!(is_addon_cause(Some(
            "addon_version_mismatch:update_addon:installed=1:required_format=2:supported_max=1"
        )));
        assert!(is_addon_cause(Some(
            "addon_version_mismatch:mixed_install:installed=1:files=2"
        )));
        assert!(is_addon_cause(Some(
            "addon_version_mismatch:invalid_manifest:sample"
        )));
        // The app is too old for the addon: that is not the addon's fault.
        assert!(!is_addon_cause(Some(
            "addon_version_mismatch:update_sync:installed=1:sync_format=2:supported_min=3"
        )));
        assert!(!is_addon_cause(Some("HTTP transport error: sample")));
        assert!(!is_addon_cause(None));
    }

    #[test]
    fn the_dot_is_painted_in_the_bottom_right_and_nowhere_else() {
        let (w, h) = (16u32, 16u32);
        let blank = vec![0u8; (w * h * 4) as usize];
        let out = with_status_dot(&blank, w, h, [1, 2, 3, 255]);
        let pixel = |x: u32, y: u32| {
            let i = ((y * w + x) * 4) as usize;
            [out[i], out[i + 1], out[i + 2], out[i + 3]]
        };
        // A 16 px icon gets a radius-4 dot centred at (11, 11).
        assert_eq!(pixel(11, 11), [1, 2, 3, 255]);
        assert_eq!(pixel(14, 14), [0, 0, 0, 0]);
        assert_eq!(pixel(0, 0), [0, 0, 0, 0]);
    }

    #[test]
    fn a_buffer_of_the_wrong_size_is_returned_unchanged() {
        let bad = vec![9u8; 10];
        assert_eq!(with_status_dot(&bad, 16, 16, [1, 2, 3, 255]), bad);
    }

    #[test]
    fn every_status_has_a_text_in_every_language() {
        for status in [
            TrayStatus::Syncing,
            TrayStatus::MissingData,
            TrayStatus::Offline,
            TrayStatus::AddonOutdated,
            TrayStatus::SetupPending,
            TrayStatus::Paused,
            TrayStatus::UpToDate,
        ] {
            for lang in i18n::LANGUAGES {
                assert_ne!(
                    i18n::text(lang.code, status.text_key()),
                    status.text_key(),
                    "{} missing {}",
                    lang.code,
                    status.text_key()
                );
            }
        }
    }
}
