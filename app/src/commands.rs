//! Tauri commands the UI calls. Each one logs what it decided, never the values of tokens or keys.

use crate::background::{self, PassReport};
use crate::backup::{self, AccountBackups, RestoreError};
use crate::detect::{
    self, effective_addon_dir, forever_dir_of, scan_forever, AddonChoice, Detection,
};
use crate::history_pass;
use crate::i18n;
use crate::settings::{AppSettings, ManualSelection, SavedRealm, SETTINGS_FILENAME};
use crate::state::{derive_state, remembered_key, AuthState, MissingReason};
use crate::tray;
use crate::update::{self, UpdateView};
use crate::wow;
use crate::AppState;
use agio_sync_core::config::ScheduleMode;
use agio_sync_core::logging::{Logger, TraceContext};
use agio_sync_core::writer::load_etag_state;
use chrono::Utc;
use chrono::{DateTime, SecondsFormat};
use serde::Serialize;
use std::path::{Path, PathBuf};
use std::time::Instant;
use tauri::{AppHandle, Emitter, Manager, State};
use tauri_plugin_autostart::ManagerExt;
use tauri_plugin_dialog::{DialogExt, FilePath};

#[derive(Debug, Clone, Serialize)]
pub struct SyncNowResult {
    pub ok: bool,
    pub error: Option<String>,
    /// True when another pass was running: this request started nothing, and the page says so.
    pub already_running: bool,
}

/// The addon folder part of the detection state. Flattened into `DetectStateDto`, so the UI reads the same keys.
#[derive(Debug, Clone, Serialize)]
pub struct AddonFolderDto {
    /// The folder in use (the chosen one while valid, otherwise the detected one).
    pub addon_dir: Option<String>,
    /// "chosen", "detected" or "none".
    pub addon_source: &'static str,
    /// A folder was chosen but no longer checks out; the app is using the detected one (or none).
    pub chosen_invalid: bool,
    /// What the automatic probes found, ignoring the chosen folder.
    pub detected_addon_dir: Option<String>,
}

impl AddonFolderDto {
    fn from_choice(choice: &AddonChoice) -> Self {
        Self {
            addon_dir: choice.dir.as_ref().map(|p| p.display().to_string()),
            addon_source: choice.source.as_str(),
            chosen_invalid: choice.chosen_invalid,
            detected_addon_dir: choice.probe.as_ref().map(|p| p.display().to_string()),
        }
    }
}

/// What the main window needs. Never a realm, a token or a URL.
#[derive(Debug, Clone, Serialize)]
pub struct DetectStateDto {
    pub state: &'static str,
    pub region: Option<String>,
    pub ruleset: Option<String>,
    pub faction: Option<String>,
    pub character_name: Option<String>,
    /// The saved `Name@realm`, sent back by the UI to remember a ruleset. Not displayed.
    pub character_key: Option<String>,
    #[serde(flatten)]
    pub addon: AddonFolderDto,
    pub reason: Option<&'static str>,
}

pub fn settings_path(app: &AppHandle) -> Result<PathBuf, String> {
    Ok(crate::paths::config_dir(app)?.join(SETTINGS_FILENAME))
}

pub fn read_settings(app: &AppHandle) -> Result<AppSettings, String> {
    let path = settings_path(app)?;
    AppSettings::load(&path)
        .map(|(settings, _report)| settings)
        .map_err(|e| e.to_string())
}

fn missing_reason_code(auth: &AuthState) -> Option<&'static str> {
    match auth {
        AuthState::Missing { reason } => Some(match reason {
            MissingReason::NoSelection => "no_selection",
            MissingReason::NoAddonFolder => "no_addon_folder",
            MissingReason::NoCharacter => "no_character",
            MissingReason::RegionNotDetected => "region_not_detected",
            MissingReason::FactionNotDetected => "faction_not_detected",
        }),
        _ => None,
    }
}

/// The state now: settings, the derived state, the addon folder, and the game detection.
pub fn scan_current_state(
    app: &AppHandle,
    logger: &Logger,
) -> Result<(AppSettings, AuthState, AddonChoice, Detection), String> {
    let mut settings = read_settings(app)?;
    let addon = detect::addon_choice(&settings.output_dir);
    let forever = addon.dir.as_deref().and_then(forever_dir_of);
    let detection = match &forever {
        Some(dir) => scan_forever(dir),
        None => Detection::default(),
    };
    let trace = TraceContext::new();
    for account in &detection.failed_accounts {
        logger.warn(
            "detect",
            "saved_variables_unreadable",
            &trace,
            0,
            serde_json::json!({ "account": account }),
        );
    }
    if settings.realms.is_empty() {
        let last_char_key = detection.character.as_ref().map(|c| c.key.as_str());
        if let Some(migration) =
            crate::settings::migrate_realms(&mut settings, detection.region, last_char_key)
        {
            settings
                .save(&settings_path(app)?)
                .map_err(|e| e.to_string())?;
            logger.info(
                "settings",
                "realms_migrated",
                &trace,
                0,
                serde_json::json!({
                    "reason": migration.reason,
                    "region": migration.region,
                    "ruleset": migration.ruleset,
                }),
            );
        } else if let (Some(region), Some(ch)) = (detection.region, detection.character.as_ref()) {
            let ruleset = ch.ruleset.or_else(|| {
                settings
                    .remembered_rulesets
                    .get(&remembered_key(region, &ch.key))
                    .and_then(|raw| detect::parse_ruleset(raw))
            });
            if let Some(ruleset) = ruleset {
                let faction = ch
                    .faction
                    .filter(|f| crate::settings::SAVED_FACTIONS.contains(f))
                    .map(str::to_owned);
                settings.realms = vec![SavedRealm {
                    region: region.to_owned(),
                    ruleset: ruleset.to_owned(),
                    faction,
                    primary: true,
                }];
                settings
                    .save(&settings_path(app)?)
                    .map_err(|e| e.to_string())?;
                logger.info(
                    "settings",
                    "realms_migrated",
                    &trace,
                    0,
                    serde_json::json!({
                        "reason": "first_setup_auto",
                        "region": region,
                        "ruleset": ruleset,
                    }),
                );
            }
        }
    }
    let auth = derive_state(&detection, forever.is_some(), &settings);
    if addon.chosen_invalid {
        logger.warn(
            "detect",
            "chosen_addon_folder_invalid",
            &trace,
            0,
            serde_json::json!({ "fallback": addon.dir.is_some() }),
        );
    }
    logger.info(
        "detect",
        "detection_decided",
        &trace,
        0,
        serde_json::json!({
            "state": auth.name(),
            "reason": missing_reason_code(&auth),
            "region_found": detection.region.is_some(),
            "config_found": detection.config_found,
            "accounts_read": detection.accounts_read,
            "accounts_failed": detection.failed_accounts.len(),
            "addon_found": forever.is_some(),
            "addon_source": addon.source.as_str(),
        }),
    );
    Ok((settings, auth, addon, detection))
}

/// The state now: settings, the derived state, and the addon folder when one is found.
pub fn current_state(
    app: &AppHandle,
    logger: &Logger,
) -> Result<(AppSettings, AuthState, AddonChoice), String> {
    let (settings, auth, addon, _detection) = scan_current_state(app, logger)?;
    Ok((settings, auth, addon))
}

#[tauri::command]
pub fn load_settings(app: AppHandle) -> Result<AppSettings, String> {
    read_settings(&app)
}

pub fn merge_settings_preserving_realms(
    mut incoming: AppSettings,
    previous: Option<&AppSettings>,
) -> AppSettings {
    if let Some(prev) = previous {
        incoming.realms = prev.realms.clone();
    }
    incoming
}

#[tauri::command]
pub fn save_settings(app: AppHandle, settings: AppSettings) -> Result<(), String> {
    let path = settings_path(&app)?;
    let folder = settings.output_dir.trim();
    if !folder.is_empty() && !detect::is_addon_folder(std::path::Path::new(folder)) {
        return Err("the addon folder does not hold Agio.toc in the WoW layout".to_owned());
    }
    let previous = read_settings(&app);
    if let Err(err) = &previous {
        app.state::<AppState>().logger.warn(
            "app",
            "previous_settings_unreadable",
            &TraceContext::new(),
            0,
            serde_json::json!({ "error": err }),
        );
    }
    let mut settings = merge_settings_preserving_realms(settings, previous.as_ref().ok());
    settings.realms = crate::settings::validate_realms(&settings.realms)?;
    let realms_changed = previous
        .as_ref()
        .map(|p| p.realms != settings.realms)
        .unwrap_or(!settings.realms.is_empty());
    // The language shown is what changes, not the stored choice: `auto` and the Windows language are the same screen.
    let language_changed = previous
        .as_ref()
        .map(|p| {
            i18n::language_of(&app, &p.language) != i18n::language_of(&app, &settings.language)
        })
        .unwrap_or(false);
    let autostart_changed = previous
        .as_ref()
        .map(|p| p.start_with_windows != settings.start_with_windows)
        .unwrap_or(true);
    settings.save(&path).map_err(|e| e.to_string())?;
    if realms_changed {
        apply_realm_list_change(&app, &settings);
    }
    if autostart_changed {
        apply_autostart(&app, settings.start_with_windows)?;
    }
    history_pass::start_watching(&app);
    if language_changed {
        // Every open window, the tray menu and the next toasts switch language at once.
        if let Err(err) = app.emit("language-changed", language_out(&app)) {
            app.state::<AppState>().logger.warn(
                "app",
                "language_event_not_sent",
                &TraceContext::new(),
                0,
                serde_json::json!({ "error": err.to_string() }),
            );
        }
        tray::refresh(&app);
    }
    Ok(())
}

#[tauri::command]
pub fn save_realms(app: AppHandle, realms: Vec<SavedRealm>) -> Result<AppSettings, String> {
    let validated = crate::settings::validate_realms(&realms)?;
    let path = settings_path(&app)?;
    let mut settings = read_settings(&app)?;
    settings.realms = validated;
    settings.save(&path).map_err(|e| e.to_string())?;
    apply_realm_list_change(&app, &settings);
    if app.state::<AppState>().pass_gate.is_running() {
        background::mark_rerun_pending(&app);
    }
    Ok(settings)
}

fn apply_realm_list_change(app: &AppHandle, settings: &AppSettings) {
    let Some(cache_root) = background::realm_cache_root(app) else {
        return;
    };
    let state = app.state::<AppState>();
    let trace = TraceContext::new();
    let keep: Vec<(&str, &str)> = settings
        .realms
        .iter()
        .map(|r| (r.region.as_str(), r.ruleset.as_str()))
        .collect();
    agio_sync_core::realms::prune_realm_caches(&cache_root, &keep, &state.logger, &trace);
    if settings.realms.is_empty() {
        return;
    }
    let addon = detect::addon_choice(&settings.output_dir);
    let Some(addon_dir) = addon.dir else {
        return;
    };
    let forever = forever_dir_of(&addon_dir);
    let detection = forever.as_deref().map(scan_forever).unwrap_or_default();
    let Some(resolved) = crate::state::resolve_current_realm(settings, &detection) else {
        return;
    };
    let specs = background::build_realm_specs(settings, &detection);
    let houses_choice =
        crate::price_download::for_pass(&state, forever.as_deref(), &trace, "save_settings").houses;
    let placement = agio_sync_core::realms::place_realm_from_cache(
        &addon_dir,
        &cache_root,
        &specs,
        (&resolved.realm.region, &resolved.realm.ruleset),
        &resolved.faction,
        houses_choice,
        &state.logger,
        &trace,
    );
    if !placement.errors.is_empty() {
        state.logger.error(
            "sync",
            "realm_swap_failed",
            &trace,
            0,
            serde_json::json!({
                "region": resolved.realm.region,
                "ruleset": resolved.realm.ruleset,
                "faction": resolved.faction,
                "errors": placement.errors,
            }),
        );
    }
    if placement.current_ok && placement.errors.is_empty() {
        if let Ok(mut runtime) = state.runtime.lock() {
            runtime.last_current_realm = Some((
                resolved.realm.region,
                resolved.realm.ruleset,
                resolved.faction,
            ));
        }
    }
}

#[tauri::command]
pub fn detect_state(app: AppHandle, state: State<'_, AppState>) -> Result<DetectStateDto, String> {
    let (_settings, auth, addon) = current_state(&app, &state.logger)?;
    let addon = AddonFolderDto::from_choice(&addon);
    let reason = missing_reason_code(&auth);
    let dto = match auth {
        AuthState::Detected {
            region,
            ruleset,
            faction,
            character,
        } => DetectStateDto {
            state: "detected",
            region: Some(region),
            ruleset: Some(ruleset),
            faction: Some(faction),
            character_name: Some(character.name),
            character_key: Some(character.key),
            addon: addon.clone(),
            reason,
        },
        AuthState::NeedsRuleset {
            region,
            faction,
            character,
        } => DetectStateDto {
            state: "needs-ruleset",
            region: Some(region),
            ruleset: None,
            faction: Some(faction),
            character_name: Some(character.name),
            character_key: Some(character.key),
            addon: addon.clone(),
            reason,
        },
        AuthState::Missing { .. } => DetectStateDto {
            state: "missing",
            region: None,
            ruleset: None,
            faction: None,
            character_name: None,
            character_key: None,
            addon: addon.clone(),
            reason,
        },
        AuthState::Manual(selection) => DetectStateDto {
            state: "manual",
            region: Some(selection.region),
            ruleset: Some(selection.ruleset),
            faction: Some(selection.faction),
            character_name: None,
            character_key: None,
            addon: addon.clone(),
            reason,
        },
    };
    Ok(dto)
}

fn validated(value: &str, allowed: &[&'static str], field: &str) -> Result<String, String> {
    let folded = value.trim().to_ascii_lowercase();
    if allowed.contains(&folded.as_str()) {
        Ok(folded)
    } else {
        Err(format!("{field} is not one of the allowed values"))
    }
}

/// Remembers the ruleset of one character in one region. The key is the `Name@realm` Agio saved.
#[tauri::command]
pub fn set_ruleset(
    app: AppHandle,
    state: State<'_, AppState>,
    region: String,
    character_key: String,
    ruleset: String,
) -> Result<(), String> {
    let region = validated(&region, &detect::REGIONS, "region")?;
    let ruleset = validated(&ruleset, &detect::RULESETS, "ruleset")?;
    let key = character_key.trim();
    if key.is_empty() || !key.contains('@') {
        return Err("character key is not valid".to_owned());
    }
    let path = settings_path(&app)?;
    let (mut settings, _) = AppSettings::load(&path).map_err(|e| e.to_string())?;
    settings
        .remembered_rulesets
        .insert(remembered_key(&region, key), ruleset.clone());
    if settings.realms.is_empty() {
        settings.realms.push(SavedRealm {
            region: region.clone(),
            ruleset: ruleset.clone(),
            faction: None,
            primary: true,
        });
    }
    settings.save(&path).map_err(|e| e.to_string())?;
    state.logger.info(
        "detect",
        "ruleset_remembered",
        &TraceContext::new(),
        0,
        serde_json::json!({ "region": region, "ruleset": ruleset }),
    );
    Ok(())
}

/// Marks the first-time setup as finished (the wizard's last step). Only this flag changes; the rest is kept.
#[tauri::command]
pub fn set_setup_done(app: AppHandle, state: State<'_, AppState>) -> Result<(), String> {
    let path = settings_path(&app)?;
    let (mut settings, _) = AppSettings::load(&path).map_err(|e| e.to_string())?;
    settings.setup_done = true;
    // The welcome step of the wizard explains the sharing and has its switch.
    settings.share_notice_seen = true;
    settings.save(&path).map_err(|e| e.to_string())?;
    state.logger.info(
        "app",
        "setup_finished",
        &TraceContext::new(),
        0,
        serde_json::json!({}),
    );
    Ok(())
}

/// The player's answer to the sharing notice of the main window: keeps it on or turns it off.
#[tauri::command]
pub fn set_price_sharing(
    app: AppHandle,
    state: State<'_, AppState>,
    enabled: bool,
) -> Result<(), String> {
    let path = settings_path(&app)?;
    let (mut settings, _) = AppSettings::load(&path).map_err(|e| e.to_string())?;
    settings.share_price_updates = enabled;
    settings.share_notice_seen = true;
    settings.save(&path).map_err(|e| e.to_string())?;
    state.logger.info(
        "app",
        "price_sharing_set",
        &TraceContext::new(),
        0,
        serde_json::json!({ "enabled": enabled }),
    );
    Ok(())
}

/// Chooses the house by hand: used when no character is found, or when detection is off.
#[tauri::command]
pub fn set_manual_selection(
    app: AppHandle,
    state: State<'_, AppState>,
    region: String,
    ruleset: String,
    faction: String,
) -> Result<(), String> {
    let selection = ManualSelection {
        region: validated(&region, &detect::REGIONS, "region")?,
        ruleset: validated(&ruleset, &detect::RULESETS, "ruleset")?,
        faction: validated(&faction, &detect::FACTIONS, "faction")?,
    };
    let path = settings_path(&app)?;
    let (mut settings, _) = AppSettings::load(&path).map_err(|e| e.to_string())?;
    settings.manual_selection = Some(selection.clone());
    settings.save(&path).map_err(|e| e.to_string())?;
    state.logger.info(
        "detect",
        "manual_selection_saved",
        &TraceContext::new(),
        0,
        serde_json::json!({
            "region": selection.region,
            "ruleset": selection.ruleset,
            "faction": selection.faction,
        }),
    );
    Ok(())
}

/// One sync pass now, for the house the detection (or the manual choice) gives.
#[tauri::command]
pub async fn sync_now(app: AppHandle) -> Result<SyncNowResult, String> {
    let pass_app = app.clone();
    let report = tauri::async_runtime::spawn_blocking(move || {
        background::run_pass(&pass_app, ScheduleMode::Once)
    })
    .await
    .map_err(|e| e.to_string())?;
    Ok(match report {
        Some(report) => SyncNowResult {
            ok: report.ok,
            error: report.error,
            already_running: false,
        },
        None => {
            background::mark_rerun_pending(&app);
            SyncNowResult {
                ok: true,
                error: None,
                already_running: true,
            }
        }
    })
}

/// Sync outcome of one configured realm in the last pass.
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct RealmSyncStatusDto {
    pub region: String,
    pub ruleset: String,
    pub status: &'static str,
    pub error: Option<String>,
}

/// Derives a configured realm's display status from its last pass outcome and local cache presence.
pub fn derive_realm_status(
    cache_root: Option<&Path>,
    region: &str,
    ruleset: &str,
    last_status: Option<&RealmSyncStatusDto>,
) -> RealmSyncStatusDto {
    if let Some(s) = last_status.filter(|s| s.status == "failed" || s.status == "missing") {
        return s.clone();
    }
    let has_cache = cache_root.is_some_and(|root| {
        agio_sync_core::realms::realm_houses_cache_path(root, region, ruleset).is_file()
    });
    RealmSyncStatusDto {
        region: region.to_owned(),
        ruleset: ruleset.to_owned(),
        status: if has_cache { "ok" } else { "missing" },
        error: None,
    }
}

/// What the main window shows about the auto-sync and the last pass.
#[derive(Debug, Clone, Serialize)]
pub struct RuntimeStatusDto {
    pub running: bool,
    pub interval_minutes: u64,
    pub last: Option<PassReport>,
    pub next_sync_utc: Option<String>,
    pub last_sync_unix: i64,
    /// Items in the pricebook file the app wrote last (0 before the first write).
    pub item_count: usize,
    /// The update message of the main window: an available version, or a refused build. See `update`.
    pub update: UpdateView,
    /// The guest access of this PC (fetches left, next automatic update), `None` for an activation key. See `guest`.
    pub guest: Option<crate::guest::GuestView>,
    pub realm_statuses: Vec<RealmSyncStatusDto>,
}

/// The app's name and version, for the label at the bottom of the settings view.
#[derive(Debug, Clone, Serialize)]
pub struct AppInfoDto {
    pub name: String,
    pub version: &'static str,
}

#[tauri::command]
pub fn get_app_info(app: AppHandle) -> AppInfoDto {
    AppInfoDto {
        name: crate::product_name(&app),
        version: update::RUNNING_VERSION,
    }
}

/// Installs the offered update: the window's Install button. Returns when the install is refused or fails; on success
/// the app restarts.
#[tauri::command]
pub async fn install_update(app: AppHandle) -> Result<(), String> {
    update::install(&app).await
}

/// Items in the addon files, from the sync state: the largest series of the house in use.
fn item_count_in(addon_dir: &std::path::Path) -> usize {
    load_etag_state(addon_dir)
        .map(|state| {
            state
                .series
                .values()
                .map(|e| e.item_count)
                .max()
                .unwrap_or(0)
        })
        .unwrap_or(0)
}

#[tauri::command]
pub fn get_runtime_status(
    app: AppHandle,
    state: State<'_, AppState>,
) -> Result<RuntimeStatusDto, String> {
    // The addon folder of the last pass, or the one detection finds when no pass ran since the start.
    let settings = match read_settings(&app) {
        Ok(settings) => Some(settings),
        Err(err) => {
            state.logger.warn(
                "app",
                "settings_unreadable",
                &TraceContext::new(),
                0,
                serde_json::json!({ "error": err }),
            );
            None
        }
    };
    let detected = settings
        .as_ref()
        .and_then(|s| effective_addon_dir(&s.output_dir));
    let runtime = state
        .runtime
        .lock()
        .map_err(|_| "runtime lock poisoned".to_owned())?;
    let running = runtime.runner.is_some();
    let out_dir = runtime.last_out_dir.clone().or(detected);
    let last_sync_unix = runtime.bridge_last_sync_unix.max(
        out_dir
            .as_deref()
            .map_or(0, |dir| background::last_sync_unix_of(dir, &state.logger)),
    );
    let item_count = out_dir.as_deref().map_or(0, item_count_in);
    let next_sync_utc = match (&runtime.last, running) {
        (Some(last), true) => DateTime::parse_from_rfc3339(&last.at_utc).ok().map(|at| {
            (at.with_timezone(&Utc)
                + chrono::Duration::minutes(background::AUTO_SYNC_MINUTES as i64))
            .to_rfc3339_opts(SecondsFormat::Secs, true)
        }),
        _ => None,
    };
    let cache_root = background::realm_cache_root(&app);
    let realm_statuses = settings
        .as_ref()
        .map(|s| {
            s.realms
                .iter()
                .map(|r| {
                    let last_status = runtime
                        .realm_statuses
                        .iter()
                        .find(|st| st.region == r.region && st.ruleset == r.ruleset);
                    derive_realm_status(cache_root.as_deref(), &r.region, &r.ruleset, last_status)
                })
                .collect()
        })
        .unwrap_or_default();
    Ok(RuntimeStatusDto {
        running,
        interval_minutes: background::AUTO_SYNC_MINUTES,
        last: runtime.last.clone(),
        next_sync_utc,
        last_sync_unix,
        item_count,
        update: update::current_view(&app),
        guest: runtime
            .guest
            .as_ref()
            .map(|state| crate::guest::GuestView::from_state(state, chrono::Utc::now())),
        realm_statuses,
    })
}
/// Turns the auto-sync on or off, persists it, and starts or stops the background thread. Used by the commands and by
/// the tray menu.
pub fn set_auto_sync(app: &AppHandle, enabled: bool) -> Result<(), String> {
    let path = settings_path(app)?;
    let (mut settings, _) = AppSettings::load(&path).map_err(|e| e.to_string())?;
    settings.auto_sync = enabled;
    settings.save(&path).map_err(|e| e.to_string())?;
    if enabled {
        background::start(app)?;
    } else {
        background::request_stop(app);
    }
    app.state::<AppState>().logger.info(
        "sync",
        if enabled {
            "auto_sync_enabled"
        } else {
            "auto_sync_disabled"
        },
        &TraceContext::new(),
        0,
        serde_json::json!({}),
    );
    Ok(())
}

#[tauri::command]
pub fn start_background_sync(app: AppHandle) -> Result<(), String> {
    set_auto_sync(&app, true)
}

/// Turns the auto-sync off (Pause). The thread writes `stopped` before it ends.
#[tauri::command]
pub fn stop_background_sync(app: AppHandle) -> Result<(), String> {
    set_auto_sync(&app, false)
}

/// Applies the start-with-Windows setting to the autostart entry.
pub fn apply_autostart(app: &AppHandle, enabled: bool) -> Result<(), String> {
    if crate::paths::isolated_root().is_some() {
        // An isolated test build must not register itself in the user's Run key.
        return Ok(());
    }
    let manager = app.autolaunch();
    let result = if enabled {
        manager.enable()
    } else {
        manager.disable()
    };
    result.map_err(|e| e.to_string())
}

/// Whether a WoW client from the detected `_forever_` folder is running. False when no folder is known.
pub fn wow_running_now(app: &AppHandle) -> Result<bool, String> {
    let settings = read_settings(app)?;
    let forever = effective_addon_dir(&settings.output_dir)
        .as_deref()
        .and_then(forever_dir_of);
    match forever {
        Some(dir) => wow::wow_running(&dir),
        None => Ok(false),
    }
}

/// Tells the UI whether WoW runs, for the Restore buttons. A process list that cannot be read counts as running.
#[tauri::command]
pub fn wow_running(app: AppHandle, state: State<'_, AppState>) -> bool {
    match wow_running_now(&app) {
        Ok(running) => running,
        Err(err) => {
            state.logger.warn(
                "wow",
                "wow_check_failed",
                &TraceContext::new(),
                0,
                serde_json::json!({ "error": err }),
            );
            true
        }
    }
}

/// Longest context name and message the page may send to the log, in characters.
const UI_CONTEXT_MAX_CHARS: usize = 100;
const UI_MESSAGE_MAX_CHARS: usize = 500;

/// Cuts `text` to `max` characters. A cut text ends with a marker, and the flag says it was cut.
fn cap_text(text: &str, max: usize) -> (String, bool) {
    if text.chars().count() <= max {
        return (text.to_owned(), false);
    }
    let mut capped: String = text.chars().take(max).collect();
    capped.push_str("...[truncated]");
    (capped, true)
}

/// Logs an error the page caught. Only the context name and the message text go in, capped in length. The page never
/// sends secrets.
#[tauri::command]
pub fn report_ui_error(state: State<'_, AppState>, context: String, message: String) {
    let (context, context_cut) = cap_text(&context, UI_CONTEXT_MAX_CHARS);
    let (message, message_cut) = cap_text(&message, UI_MESSAGE_MAX_CHARS);
    state.logger.error(
        "ui",
        "ui_error",
        &TraceContext::new(),
        0,
        serde_json::json!({
            "context": context,
            "message": message,
            "truncated": context_cut || message_cut,
        }),
    );
}

/// Whether `id` can name an account folder of the backups: 1 to 64 letters, digits, `-` or `_`. A separator or `..`
/// cannot pass, so the id stays inside the backups folder.
pub fn valid_account_id(id: &str) -> bool {
    (1..=64).contains(&id.len())
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

/// Whether `name` can name one backup file of an account folder: 1 to 128 characters of the account characters, plus
/// `.`, with no `..`.
pub fn valid_backup_file(name: &str) -> bool {
    (1..=128).contains(&name.len())
        && !name.contains("..")
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
}

/// The download choice the addon wrote, for the settings view (read only: the choice is made in the addon).
#[derive(Debug, Clone, Serialize)]
pub struct PriceDownloadDto {
    pub range: &'static str,
    pub items: &'static str,
    pub neutral: bool,
    pub other: bool,
    /// Accounts the choice comes from. Zero when no account has one yet: the defaults apply.
    pub accounts: usize,
}

/// The choice of the addon as the settings view shows it.
#[tauri::command]
pub fn get_price_download(
    app: AppHandle,
    state: State<'_, AppState>,
) -> Result<PriceDownloadDto, String> {
    let (_, _, addon) = current_state(&app, &state.logger)?;
    let forever = addon.dir.as_deref().and_then(forever_dir_of);
    let read = crate::price_download::for_display(&state, forever.as_deref())?;
    Ok(PriceDownloadDto {
        range: read.choice.range.code(),
        items: read.choice.items.code(),
        neutral: read.choice.houses.neutral,
        other: read.choice.houses.other,
        accounts: read.accounts,
    })
}

#[derive(Debug, Clone, Serialize)]
pub struct RestoreResultDto {
    pub ok: bool,
    pub message: String,
}

#[tauri::command]
pub fn list_backups(app: AppHandle) -> Result<Vec<AccountBackups>, String> {
    backup::list_all(&app)
}

/// Accounts whose Agio file is missing, empty or without data, while they have copies.
#[tauri::command]
pub fn get_missing_data_accounts(
    app: AppHandle,
    state: State<'_, AppState>,
) -> Result<Vec<String>, String> {
    let (_, _, addon) = current_state(&app, &state.logger)?;
    let Some(forever) = addon.dir.as_deref().and_then(forever_dir_of) else {
        return Ok(Vec::new());
    };
    let root = backup::backups_root(&app)?;
    Ok(backup::accounts_with_missing_data(&forever, &root))
}

/// Restores one copy of an account. Refused while WoW runs. Runs off the UI thread because it scans processes.
#[tauri::command]
pub async fn restore_backup(
    app: AppHandle,
    account_id: String,
    file: String,
) -> Result<RestoreResultDto, String> {
    tauri::async_runtime::spawn_blocking(move || restore_now(&app, &account_id, &file))
        .await
        .map_err(|e| e.to_string())
}

fn restore_now(app: &AppHandle, account_id: &str, file: &str) -> RestoreResultDto {
    let state = app.state::<AppState>();
    let logger = &state.logger;
    let trace = TraceContext::new();
    let started = Instant::now();
    if !valid_account_id(account_id) || !valid_backup_file(file) {
        // The values are not logged: the request is refused as a whole.
        logger.warn(
            "backup",
            "restore_refused",
            &trace,
            0,
            serde_json::json!({ "reason": "invalid_request" }),
        );
        let lang = commands_language(app);
        return restore_result(&lang, Err(RestoreError::Io("invalid request".to_owned())));
    }
    let (settings, _auth, addon) = match current_state(app, logger) {
        Ok(parts) => parts,
        Err(err) => {
            logger.error(
                "backup",
                "restore_settings_unreadable",
                &trace,
                0,
                serde_json::json!({ "error": err }),
            );
            return restore_result(
                i18n::DEFAULT_LANGUAGE,
                Err(RestoreError::Io("settings".to_owned())),
            );
        }
    };
    let lang = i18n::language_of(app, &settings.language).to_owned();
    let outcome = (|| -> Result<bool, RestoreError> {
        let forever = addon
            .dir
            .as_deref()
            .and_then(forever_dir_of)
            .ok_or_else(|| RestoreError::Io("no addon folder".to_owned()))?;
        let live = backup::live_file_for(&forever, account_id)
            .ok_or_else(|| RestoreError::Io("no account folder".to_owned()))?;
        let root = backup::backups_root(app).map_err(RestoreError::Io)?;
        backup::restore(&root.join(account_id), file, &live, Utc::now(), || {
            wow::wow_running(&forever)
        })
    })();
    let duration_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
    match &outcome {
        Ok(pre_restore_saved) => logger.info(
            "backup",
            "restore_done",
            &trace,
            duration_ms,
            serde_json::json!({ "account": account_id, "pre_restore_saved": pre_restore_saved }),
        ),
        Err(err) => logger.warn(
            "backup",
            "restore_refused",
            &trace,
            duration_ms,
            serde_json::json!({ "account": account_id, "reason": format!("{err:?}") }),
        ),
    }
    if matches!(outcome, Err(RestoreError::Io(_))) {
        crate::notify::show(app, &settings, crate::notify::Kind::BackupProblem);
    }
    restore_result(&lang, outcome)
}

fn restore_result(lang: &str, outcome: Result<bool, RestoreError>) -> RestoreResultDto {
    RestoreResultDto {
        ok: outcome.is_ok(),
        message: i18n::text(lang, backup::restore_message_key(&outcome)),
    }
}

/// Opens the backups folder in Explorer, creating it first.
#[tauri::command]
pub fn open_backups_folder(app: AppHandle) -> Result<(), String> {
    let root = backup::backups_root(&app)?;
    std::fs::create_dir_all(&root).map_err(|e| e.to_string())?;
    std::process::Command::new("explorer.exe")
        .arg(&root)
        .spawn()
        .map(|_| ())
        .map_err(|e| e.to_string())
}

/// The answer of the folder picker: `chosen` (a valid addon folder), `invalid` (a folder without the addon) or
/// `cancelled`. The path is only returned for `chosen`.
#[derive(Debug, Clone, Serialize)]
pub struct FolderPickDto {
    pub status: &'static str,
    pub path: Option<String>,
}

/// Lets the player point the app at the Agio folder when detection fails. The dialog runs on a blocking thread,
/// never on the main thread. The chosen folder is checked for `Agio.toc` before it is offered.
#[tauri::command]
pub async fn pick_addon_folder(app: AppHandle, title: String) -> Result<FolderPickDto, String> {
    let dialog_app = app.clone();
    let picked = tauri::async_runtime::spawn_blocking(move || {
        dialog_app
            .dialog()
            .file()
            .set_title(title)
            .blocking_pick_folder()
    })
    .await
    .map_err(|e| e.to_string())?;
    let logger = &app.state::<AppState>().logger;
    let trace = TraceContext::new();
    let Some(file_path) = picked else {
        logger.info(
            "options",
            "addon_folder_cancelled",
            &trace,
            0,
            serde_json::json!({}),
        );
        return Ok(FolderPickDto {
            status: "cancelled",
            path: None,
        });
    };
    let path = file_path_to_path(file_path)?;
    if detect::is_addon_folder(&path) {
        logger.info(
            "options",
            "addon_folder_chosen",
            &trace,
            0,
            serde_json::json!({}),
        );
        Ok(FolderPickDto {
            status: "chosen",
            path: Some(path.display().to_string()),
        })
    } else {
        // The path itself is not logged: it can hold the player's user name.
        logger.warn(
            "options",
            "addon_folder_invalid",
            &trace,
            0,
            serde_json::json!({}),
        );
        Ok(FolderPickDto {
            status: "invalid",
            path: None,
        })
    }
}

fn file_path_to_path(file_path: FilePath) -> Result<PathBuf, String> {
    file_path.into_path().map_err(|e| e.to_string())
}

/// The UI language from the settings, or the default when the settings cannot be read (logged by the caller).
fn commands_language(app: &AppHandle) -> String {
    let setting = read_settings(app)
        .map(|settings| settings.language)
        .unwrap_or_else(|_| i18n::DEFAULT_LANGUAGE.to_owned());
    i18n::language_of(app, &setting).to_owned()
}

/// The language the windows show now, the choice the player made, the tag of the language, and the ten languages of the
/// options list (the automatic entry is the window's own).
#[derive(Debug, Clone, Serialize)]
pub struct LanguageOut {
    pub setting: String,
    pub code: &'static str,
    pub tag: &'static str,
    pub choices: Vec<i18n::Language>,
}

pub fn language_out(app: &AppHandle) -> LanguageOut {
    let setting = read_settings(app)
        .map(|settings| settings.language)
        .unwrap_or_else(|_| i18n::DEFAULT_LANGUAGE.to_owned());
    let code = i18n::language_of(app, &setting);
    LanguageOut {
        setting,
        code,
        tag: i18n::language(code).map_or(i18n::FALLBACK_TAG, |lang| lang.tag),
        choices: i18n::LANGUAGES.to_vec(),
    }
}

/// The language the window reads at its start, and the list of the options.
#[tauri::command]
pub fn get_language(app: AppHandle) -> LanguageOut {
    language_out(&app)
}

#[cfg(test)]
mod request_tests {
    use super::*;

    #[test]
    fn account_ids_are_names_without_separators() {
        assert!(valid_account_id("0a1b2c3d"));
        assert!(valid_account_id("acc-1_x"));
        assert!(!valid_account_id(""));
        assert!(!valid_account_id(".."));
        assert!(!valid_account_id("../other"));
        assert!(!valid_account_id("a/b"));
        assert!(!valid_account_id("a\\b"));
        assert!(!valid_account_id("C:stuff"));
        assert!(!valid_account_id(&"a".repeat(65)));
        assert!(valid_account_id(&"a".repeat(64)));
    }

    #[test]
    fn backup_file_names_cannot_climb_out_of_the_folder() {
        assert!(valid_backup_file("Agio-20261211-101010.lua"));
        assert!(!valid_backup_file(""));
        assert!(!valid_backup_file("..\\secret.lua"));
        assert!(!valid_backup_file("../secret.lua"));
        assert!(!valid_backup_file("Agio..lua"));
        assert!(!valid_backup_file("sub/Agio.lua"));
    }

    #[test]
    fn ui_text_is_capped_and_marked_when_cut() {
        assert_eq!(cap_text("short", 500), ("short".to_owned(), false));
        let long = "x".repeat(600);
        let (capped, cut) = cap_text(&long, 500);
        assert!(cut);
        assert!(capped.starts_with(&"x".repeat(500)));
        assert!(capped.ends_with("...[truncated]"));
        assert_eq!(capped.chars().count(), 500 + "...[truncated]".len());
    }

    #[test]
    fn the_cap_counts_characters_not_bytes() {
        let text = "ñ".repeat(10);
        assert_eq!(cap_text(&text, 10), (text.clone(), false));
        let (capped, cut) = cap_text(&text, 4);
        assert!(cut);
        assert_eq!(capped, "ññññ...[truncated]");
    }
}

#[cfg(test)]
mod detect_state_contract_tests {
    use super::*;
    use crate::detect::AddonSource;
    use std::path::PathBuf;

    #[test]
    fn the_addon_folder_fields_are_flat_keys_the_ui_reads() {
        let choice = AddonChoice {
            dir: Some(PathBuf::from("C:/detected/Agio")),
            source: AddonSource::Detected,
            chosen_invalid: true,
            probe: Some(PathBuf::from("C:/detected/Agio")),
        };
        let dto = DetectStateDto {
            state: "missing",
            region: None,
            ruleset: None,
            faction: None,
            character_name: None,
            character_key: None,
            addon: AddonFolderDto::from_choice(&choice),
            reason: None,
        };
        let json = serde_json::to_value(&dto).expect("serializes");
        assert_eq!(json["addon_dir"], "C:/detected/Agio");
        assert_eq!(json["addon_source"], "detected");
        assert_eq!(json["chosen_invalid"], true);
        assert_eq!(json["detected_addon_dir"], "C:/detected/Agio");
        assert!(
            json.get("addon").is_none(),
            "the wrapper must not appear in the JSON"
        );
    }
}

#[cfg(test)]
mod realm_status_and_settings_tests {
    use super::*;

    #[test]
    fn derive_realm_status_uses_cache_and_preserves_failures() {
        let dir =
            std::env::temp_dir().join(format!("agio-test-realm-status-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);

        // No cache -> missing
        assert_eq!(
            derive_realm_status(Some(&dir), "us", "normal", None),
            RealmSyncStatusDto {
                region: "us".to_owned(),
                ruleset: "normal".to_owned(),
                status: "missing",
                error: None,
            }
        );

        // New realm after restart (no cache_root / no file) -> missing
        assert_eq!(
            derive_realm_status(None, "eu", "pvp", None).status,
            "missing"
        );

        // Cache present -> ok
        let cache_file = agio_sync_core::realms::realm_houses_cache_path(&dir, "us", "normal");
        std::fs::create_dir_all(cache_file.parent().expect("parent")).expect("mkdir");
        std::fs::write(&cache_file, b"-- houses").expect("write cache");
        assert_eq!(
            derive_realm_status(Some(&dir), "us", "normal", None),
            RealmSyncStatusDto {
                region: "us".to_owned(),
                ruleset: "normal".to_owned(),
                status: "ok",
                error: None,
            }
        );

        // Failed or missing from last pass preserved even when cache exists
        let failed = RealmSyncStatusDto {
            region: "us".to_owned(),
            ruleset: "normal".to_owned(),
            status: "failed",
            error: Some("503".to_owned()),
        };
        assert_eq!(
            derive_realm_status(Some(&dir), "us", "normal", Some(&failed)),
            failed
        );

        let missing = RealmSyncStatusDto {
            region: "us".to_owned(),
            ruleset: "normal".to_owned(),
            status: "missing",
            error: None,
        };
        assert_eq!(
            derive_realm_status(Some(&dir), "us", "normal", Some(&missing)),
            missing
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn merge_settings_preserving_realms_keeps_existing_realms_on_stale_save() {
        let previous = AppSettings {
            realms: vec![
                SavedRealm {
                    region: "us".to_owned(),
                    ruleset: "normal".to_owned(),
                    faction: Some("horde".to_owned()),
                    primary: true,
                },
                SavedRealm {
                    region: "eu".to_owned(),
                    ruleset: "pvp".to_owned(),
                    faction: None,
                    primary: false,
                },
            ],
            ..Default::default()
        };

        let incoming = AppSettings {
            language: "en".to_owned(),
            realms: Vec::new(),
            ..Default::default()
        };

        let merged = merge_settings_preserving_realms(incoming, Some(&previous));
        assert_eq!(merged.language, "en");
        assert_eq!(merged.realms, previous.realms);
    }
}
