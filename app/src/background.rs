//! Sync passes: the manual "Sync now" and the 30-minute auto-sync runner. Both go through [`run_pass`], which
//! reads the state of the auction house, takes a device token, runs `agio-sync-core`, and records the result.

use crate::commands::{scan_current_state, RealmSyncStatusDto};
use crate::detect::Detection;
use crate::guest::{self, GuestState, GuestView};
use crate::settings::AppSettings;
use crate::state::{resolve_current_realm, resolve_realm_faction};
use crate::AppState;
use agio_sync_core::api::{ApiError, PricebookClient};
use agio_sync_core::bridge::{
    ensure_local_addon_files, BridgeClient, BridgeSyncReport, HousesSyncReport, ManifestOut,
};
use agio_sync_core::config::{ScheduleMode, SecretToken, SyncTarget};
use agio_sync_core::download_choice::HouseChoice;
use agio_sync_core::layout::{AddonFile, OutputLayout};
use agio_sync_core::logging::{Logger, TraceContext};
use agio_sync_core::price_files::convert_installed_files;
use agio_sync_core::realms::{MultiRealmSyncReport, RealmSpec, RealmSyncStatus};
use agio_sync_core::sync::{sync_pass_scheduled, PassCounts, StopSignal, SyncError};
use agio_sync_core::writer::{
    ensure_extras_stub, latest_sync_unix, write_client_status, ClientStatus,
};
use chrono::{DateTime, SecondsFormat, Utc};
use serde::Serialize;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver};
use std::sync::MutexGuard;
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};
use tauri::{AppHandle, Emitter, Manager};

pub const AUTO_SYNC_INTERVAL: Duration = Duration::from_secs(30 * 60);
pub const AUTO_SYNC_MINUTES: u64 = 30;

/// How long quitting waits for a running pass to write its last status.
pub const QUIT_WAIT: Duration = Duration::from_secs(10);

/// The result of one pass, as the UI and the status file need it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct PassReport {
    pub at_utc: String,
    pub ok: bool,
    pub synced: usize,
    pub not_modified: usize,
    pub error: Option<String>,
    /// Why the pass did not run because setup is not finished yet (no house, no addon folder). Not an error: no
    /// sync-problem notice, and the tray says "setup pending".
    #[serde(skip_serializing_if = "Option::is_none")]
    pub setup_pending: Option<String>,
    /// Set when the Vault refused this build (`426 update_required`): the latest version it names. The app is blocked
    /// until it is updated; the UI shows that state instead of a generic error.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub update_required: Option<String>,
    /// Set when the pass did not fetch because a guest may not fetch yet: the time of its next fetch (RFC 3339, UTC).
    /// Not an error: the prices already written stay as they are.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub fetch_wait_until: Option<String>,
}

impl PassReport {
    pub fn from_counts(at: DateTime<Utc>, counts: PassCounts) -> Self {
        Self {
            at_utc: timestamp(at),
            ok: true,
            synced: counts.synced,
            not_modified: counts.not_modified,
            error: None,
            setup_pending: None,
            update_required: None,
            fetch_wait_until: None,
        }
    }

    pub fn failed(at: DateTime<Utc>, message: String) -> Self {
        Self {
            at_utc: timestamp(at),
            ok: false,
            synced: 0,
            not_modified: 0,
            error: Some(message),
            setup_pending: None,
            update_required: None,
            fetch_wait_until: None,
        }
    }

    /// The blocked state: the Vault refuses this build until it is updated to `latest_version`.
    pub fn update_required(at: DateTime<Utc>, latest_version: String) -> Self {
        Self {
            at_utc: timestamp(at),
            ok: false,
            synced: 0,
            not_modified: 0,
            error: Some(crate::update::UPDATE_REQUIRED_ERROR.to_owned()),
            setup_pending: None,
            update_required: Some(latest_version),
            fetch_wait_until: None,
        }
    }

    /// A pass that waits for a guest's next fetch: nothing new, nothing wrong.
    pub fn fetch_waiting(at: DateTime<Utc>, until: DateTime<Utc>) -> Self {
        Self {
            at_utc: timestamp(at),
            ok: true,
            synced: 0,
            not_modified: 0,
            error: None,
            setup_pending: None,
            update_required: None,
            fetch_wait_until: Some(timestamp(until)),
        }
    }

    pub fn setup_pending(at: DateTime<Utc>, reason: &str) -> Self {
        Self {
            at_utc: timestamp(at),
            ok: true,
            synced: 0,
            not_modified: 0,
            error: None,
            setup_pending: Some(reason.to_owned()),
            update_required: None,
            fetch_wait_until: None,
        }
    }

    /// The `last_result` of `pricebook_status.lua`: `ok` (new data), `not_modified`, `waiting`, `setup_pending`, or
    /// `error`.
    pub fn last_result(&self) -> &'static str {
        if !self.ok {
            "error"
        } else if self.setup_pending.is_some() {
            "setup_pending"
        } else if self.fetch_wait_until.is_some() {
            "waiting"
        } else if self.synced > 0 {
            "ok"
        } else {
            "not_modified"
        }
    }

    /// True when the pass actually performed a remote check against the Vault (not skipped for `waiting` or
    /// `setup_pending`).
    pub fn had_remote_check(&self) -> bool {
        self.setup_pending.is_none() && self.fetch_wait_until.is_none()
    }
}

fn timestamp(at: DateTime<Utc>) -> String {
    at.to_rfc3339_opts(SecondsFormat::Secs, true)
}

/// The auto-sync thread: its stop signal and a channel that fires once its last status is written.
pub struct Runner {
    pub stop: StopSignal,
    pub done: Receiver<()>,
    pub handle: Option<JoinHandle<()>>,
}

/// The runtime part of the app state.
#[derive(Default)]
pub struct Runtime {
    pub runner: Option<Runner>,
    pub last: Option<PassReport>,
    /// The addon folder of the last pass, for reading `latest_sync_unix` without scanning the game again.
    pub last_out_dir: Option<PathBuf>,
    /// Unix seconds of the last bridge pass that wrote new content (0 until one did).
    pub bridge_last_sync_unix: i64,
    /// Unix seconds and UTC timestamp of the last bridge pass that actually contacted the Vault.
    pub bridge_last_check_unix: i64,
    pub bridge_last_check_utc: String,
    /// What the Vault said about this PC's guest access, when it is a guest. `None` for an activation key.
    pub guest: Option<GuestState>,
    /// Per-realm outcomes of the last multi-realm sync pass.
    pub realm_statuses: Vec<RealmSyncStatusDto>,
    /// Last active `(region, ruleset, faction)` placed into the addon folder.
    pub last_current_realm: Option<(String, String, String)>,
}

/// Folder holding cached per-realm bridge downloads (`<local_data>/realm-cache`).
pub fn realm_cache_root(app: &AppHandle) -> Option<PathBuf> {
    crate::paths::local_dir(app)
        .ok()
        .map(|d| d.join("realm-cache"))
}

/// Resolves each configured realm's target faction and all cached factions from detection and saved defaults.
pub fn build_realm_specs(settings: &AppSettings, detection: &Detection) -> Vec<RealmSpec> {
    let characters: &[crate::detect::CharRecord] = if detection.all_characters.is_empty() {
        detection.character.as_slice()
    } else {
        &detection.all_characters
    };
    settings
        .realms
        .iter()
        .map(|realm| {
            let (faction, _) = resolve_realm_faction(realm, settings, detection);
            let mut factions = std::collections::BTreeSet::new();
            if let Some(reg) = detection
                .region
                .filter(|reg| reg.eq_ignore_ascii_case(&realm.region))
            {
                let target_ruleset = crate::detect::parse_ruleset(&realm.ruleset);
                for ch in characters {
                    let ch_ruleset = ch.ruleset.or_else(|| {
                        settings
                            .remembered_rulesets
                            .get(&crate::state::remembered_key(reg, &ch.key))
                            .and_then(|raw| crate::detect::parse_ruleset(raw))
                    });
                    if target_ruleset.is_some() && ch_ruleset == target_ruleset {
                        if let Some(f) = ch
                            .faction
                            .map(|s| s.trim().to_ascii_lowercase())
                            .filter(|s| crate::settings::SAVED_FACTIONS.contains(&s.as_str()))
                        {
                            factions.insert(f);
                        }
                    }
                }
            }
            if let Some(f) = realm
                .faction
                .as_deref()
                .map(|s| s.trim().to_ascii_lowercase())
                .filter(|s| crate::settings::SAVED_FACTIONS.contains(&s.as_str()))
            {
                factions.insert(f);
            }
            let factions = if factions.is_empty() {
                vec![faction.clone()]
            } else {
                factions.into_iter().collect()
            };
            RealmSpec {
                region: realm.region.clone(),
                ruleset: realm.ruleset.clone(),
                faction,
                factions,
                primary: realm.primary,
            }
        })
        .collect()
}

/// Sets the guest state of this PC (`None` for an activation key).
pub fn set_guest(app: &AppHandle, guest: Option<GuestState>) {
    let state = app.state::<AppState>();
    let locked = lock_runtime(&state, &state.logger);
    if let Some(mut runtime) = locked {
        runtime.guest = guest;
    }
}

/// The guest state last read, if this PC is a guest.
pub(crate) fn guest_state(app: &AppHandle) -> Option<GuestState> {
    let state = app.state::<AppState>();
    let locked = lock_runtime(&state, &state.logger);
    locked.and_then(|runtime| runtime.guest.clone())
}

/// What the main window shows of this PC as a guest, at this moment. `None` when it is not a guest or was never told.
pub fn guest_view(app: &AppHandle) -> Option<GuestView> {
    guest_state(app).map(|state| GuestView::from_state(&state, Utc::now()))
}

/// Forgets the guest wait of this PC, for example after it activated a key.
pub fn forget_guest(app: &AppHandle) {
    set_guest(app, None);
}

/// What a bridge pass does once it knows the Vault's answer: download, or wait until the given time.
enum Turn<T> {
    Synced(T),
    Waiting(DateTime<Utc>),
}

enum ManifestGate {
    Proceed(BridgeClient, Box<ManifestOut>),
    Waiting(DateTime<Utc>),
}

#[allow(clippy::too_many_arguments)]
fn prepare_manifest_with_guest_gate(
    app: &AppHandle,
    logger: &Logger,
    base: &str,
    token: &str,
    machine_id: &str,
    out_dir: &Path,
    region: &str,
    ruleset: &str,
    faction: &str,
    houses: HouseChoice,
    automatic: bool,
    trace: &TraceContext,
) -> Result<ManifestGate, ApiError> {
    let active_has_data =
        ensure_local_addon_files(out_dir, region, ruleset, faction, houses, logger, trace);
    if let Some(state) = guest_state(app) {
        if let Some(until) = guest::wait_until(Utc::now(), &state, automatic && active_has_data) {
            return Ok(ManifestGate::Waiting(until));
        }
    }
    let client = crate::update::bridge_client(base.to_owned(), logger)?;
    let manifest = client.fetch_manifest_traced(token, machine_id, &trace.child_span())?;
    // The Vault's answer is the truth about the licence: a link made or undone on the website shows up here too.
    if let Some(access) = manifest.access.as_ref() {
        match access.kind.as_str() {
            "account" => crate::activation::record_account(app, true),
            "guest" => crate::activation::record_account(app, false),
            _ => {}
        }
    }
    let state = guest::state_from_access(manifest.access.as_ref());
    set_guest(app, state.clone());
    let active_has_data =
        ensure_local_addon_files(out_dir, region, ruleset, faction, houses, logger, trace);
    if let Some(until) =
        state.and_then(|state| guest::wait_until(Utc::now(), &state, automatic && active_has_data))
    {
        return Ok(ManifestGate::Waiting(until));
    }
    Ok(ManifestGate::Proceed(client, Box::new(manifest)))
}

/// The bridge pass, gated for a guest. The manifest is read first: it costs no fetch. Nothing is downloaded before the
/// guest may fetch, and nothing is requested at all before a time the app already knows to be a wait.
#[allow(clippy::too_many_arguments)]
fn guest_gated_sync(
    app: &AppHandle,
    logger: &Logger,
    base: &str,
    token: &str,
    machine_id: &str,
    out_dir: &Path,
    target: &SyncTarget,
    faction: &str,
    houses: HouseChoice,
    automatic: bool,
    trace: &TraceContext,
) -> Result<Turn<BridgeSyncReport>, ApiError> {
    let (client, manifest) = match prepare_manifest_with_guest_gate(
        app,
        logger,
        base,
        token,
        machine_id,
        out_dir,
        target.region(),
        target.ruleset(),
        faction,
        houses,
        automatic,
        trace,
    )? {
        ManifestGate::Waiting(until) => return Ok(Turn::Waiting(until)),
        ManifestGate::Proceed(client, manifest) => (client, manifest),
    };
    client
        .sync_target_from_manifest_traced(
            token,
            machine_id,
            out_dir,
            target.region(),
            target.ruleset(),
            faction,
            houses,
            &manifest,
            trace,
        )
        .map(Turn::Synced)
}

/// Multi-realm bridge pass gated for a guest, fetching the manifest once for all configured realms.
#[allow(clippy::too_many_arguments)]
fn guest_gated_multi_sync(
    app: &AppHandle,
    logger: &Logger,
    base: &str,
    token: &str,
    machine_id: &str,
    out_dir: &Path,
    cache_root: &Path,
    realms: &[RealmSpec],
    current: (&str, &str),
    current_faction: &str,
    houses: HouseChoice,
    automatic: bool,
    trace: &TraceContext,
) -> Result<Turn<MultiRealmSyncReport>, ApiError> {
    let (client, manifest) = match prepare_manifest_with_guest_gate(
        app,
        logger,
        base,
        token,
        machine_id,
        out_dir,
        current.0,
        current.1,
        current_faction,
        houses,
        automatic,
        trace,
    )? {
        ManifestGate::Waiting(until) => return Ok(Turn::Waiting(until)),
        ManifestGate::Proceed(client, manifest) => (client, manifest),
    };
    client
        .sync_realms_from_manifest_traced(
            token,
            machine_id,
            out_dir,
            cache_root,
            realms,
            current,
            current_faction,
            houses,
            &manifest,
            trace,
        )
        .map(Turn::Synced)
}

/// Lets one sync pass run at a time. Auto-sync, "Sync now" and the tray all go through it. A request that finds a
/// pass running is refused, not queued; callers that need fresh settings or a manual rerun can mark a pending rerun.
#[derive(Debug, Default)]
pub struct PassGate {
    running: AtomicBool,
    pending_rerun: AtomicBool,
}

impl PassGate {
    /// The guard of a new pass, or `None` while another pass runs. Dropping the guard frees the gate.
    pub fn try_enter(&self) -> Option<PassGuard<'_>> {
        self.running
            .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
            .ok()
            .map(|_| PassGuard(&self.running))
    }

    /// True while a pass runs. The tray shows "Syncing" then.
    pub fn is_running(&self) -> bool {
        self.running.load(Ordering::SeqCst)
    }

    /// Marks that another pass should run right after the current pass finishes.
    pub fn mark_pending_rerun(&self) {
        self.pending_rerun.store(true, Ordering::SeqCst);
    }

    /// Returns and clears whether a pending rerun was requested.
    pub fn take_pending_rerun(&self) -> bool {
        self.pending_rerun.swap(false, Ordering::SeqCst)
    }
}

/// Marks a pending rerun on the app's pass gate so the currently running pass loops once more with fresh settings.
pub fn mark_rerun_pending(app: &AppHandle) {
    let state = app.state::<AppState>();
    state.pass_gate.mark_pending_rerun();
    state.logger.info(
        "sync",
        "pass_rerun_marked",
        &TraceContext::new(),
        0,
        serde_json::json!({}),
    );
}

/// Holds the pass gate for the length of one pass.
pub struct PassGuard<'a>(&'a AtomicBool);

impl Drop for PassGuard<'_> {
    fn drop(&mut self) {
        self.0.store(false, Ordering::SeqCst);
    }
}

/// The runtime state, or `None` when its lock is poisoned. The poisoning is logged.
fn lock_runtime<'a>(state: &'a AppState, logger: &Logger) -> Option<MutexGuard<'a, Runtime>> {
    match state.runtime.lock() {
        Ok(guard) => Some(guard),
        Err(_) => {
            logger.error(
                "sync",
                "runtime_lock_poisoned",
                &TraceContext::new(),
                0,
                serde_json::json!({}),
            );
            None
        }
    }
}

/// Runs one pass, updates the tray before and after, and shows the sync notifications. Returns `None` without
/// running anything when another pass is already running; the refusal is logged.
pub fn run_pass(app: &AppHandle, schedule: ScheduleMode) -> Option<PassReport> {
    let report = {
        let state = app.state::<AppState>();
        let Some(_guard) = state.pass_gate.try_enter() else {
            state.logger.info(
                "sync",
                "pass_skipped",
                &TraceContext::new(),
                0,
                serde_json::json!({ "schedule": schedule_name(schedule), "reason": "already_running" }),
            );
            return None;
        };
        let _ = state.pass_gate.take_pending_rerun();
        crate::tray::refresh(app);
        loop {
            let report = run_pass_inner(app, schedule);
            if !state.pass_gate.take_pending_rerun() {
                break report;
            }
            state.logger.info(
                "sync",
                "pass_rerun_pending",
                &TraceContext::new(),
                0,
                serde_json::json!({ "schedule": schedule_name(schedule) }),
            );
        }
    };
    crate::tray::refresh(app);
    notify_outcome(app, &report);
    Some(report)
}

fn notify_outcome(app: &AppHandle, report: &PassReport) {
    let Ok(settings) = crate::commands::read_settings(app) else {
        return;
    };
    if report.update_required.is_some() {
        // The blocked state notifies once, when it is entered (see `update::on_update_required`), not on every pass.
    } else if !report.ok {
        crate::notify::show(app, &settings, crate::notify::Kind::SyncProblem);
    } else if report.synced > 0 {
        let wow_running = crate::commands::wow_running_now(app).unwrap_or(false);
        if crate::notify::should_notify_new_prices(report.ok, report.synced, wow_running) {
            crate::notify::show(app, &settings, crate::notify::Kind::NewPrices);
        }
    }
}

fn bridge_error_report(
    app: &AppHandle,
    logger: &Logger,
    started_at: DateTime<Utc>,
    err: ApiError,
    trace: &TraceContext,
) -> PassReport {
    match err {
        ApiError::UpdateRequired { latest_version } => {
            crate::update::on_update_required(app, &latest_version);
            PassReport::update_required(started_at, latest_version)
        }
        err @ ApiError::GuestLimit { .. } => {
            // Not an error: the Vault refused a fetch of this guest. The prices stay, the time is shown.
            let now = Utc::now();
            let previous = guest_state(app);
            let state = guest::state_after_limit(now, &err, previous.as_ref());
            let until = state.as_ref().and_then(|s| s.next_fetch_at).unwrap_or(now);
            set_guest(app, state);
            PassReport::fetch_waiting(started_at, until)
        }
        err if err.is_device_revoked() => {
            // The account page removed this PC: the Vault says so on the manifest or a file. This PC is no
            // longer linked, so the window shows it as signed out, and the pass reports the refusal.
            logger.warn(
                "link",
                "device_revoked_on_sync",
                trace,
                0,
                serde_json::json!({ "status": err.status_code(), "code": err.error_code() }),
            );
            crate::link::forget_link_here(app);
            PassReport::failed(started_at, err.to_string())
        }
        err => PassReport::failed(started_at, err.to_string()),
    }
}

fn realm_status_code(status: &RealmSyncStatus) -> &'static str {
    match status {
        RealmSyncStatus::Ok => "ok",
        RealmSyncStatus::Missing => "missing",
        RealmSyncStatus::Failed => "failed",
    }
}

fn run_pass_inner(app: &AppHandle, schedule: ScheduleMode) -> PassReport {
    let state = app.state::<AppState>();
    let logger = &state.logger;
    let trace = TraceContext::new();
    let started_at = Utc::now();
    let started = Instant::now();

    let report = match plan(app, logger) {
        Err(PlanStop::SetupPending(reason)) => PassReport::setup_pending(started_at, reason),
        Err(PlanStop::Failed(message)) => PassReport::failed(started_at, message),
        Ok(sync_plan) => {
            let SyncPlan {
                out_dir,
                target,
                base,
                settings,
                detection,
            } = sync_plan;
            if let Some(mut runtime) = lock_runtime(&state, logger) {
                runtime.last_out_dir = Some(out_dir.clone());
            }
            convert_addon_files(app, &out_dir, &trace);
            // No token yet: this PC registers as a guest by itself, with no key.
            match crate::activation::ensure_guest_token(app, logger) {
                Ok(Some(access)) => {
                    set_guest(app, guest::state_from_access(Some(&access)));
                }
                Ok(None) => {}
                Err(err @ ApiError::GuestLimit { .. }) => {
                    let now = Utc::now();
                    let previous = guest_state(app);
                    let state = guest::state_after_limit(now, &err, previous.as_ref());
                    let until = state.as_ref().and_then(|s| s.next_fetch_at).unwrap_or(now);
                    set_guest(app, state);
                    return finish(
                        app,
                        schedule,
                        PassReport::fetch_waiting(started_at, until),
                        started,
                        &trace,
                    );
                }
                Err(err) => {
                    return finish(
                        app,
                        schedule,
                        PassReport::failed(started_at, err.to_string()),
                        started,
                        &trace,
                    );
                }
            }
            // The houses the player kept in the addon. The pass reads them once and logs them.
            let forever = crate::detect::forever_dir_of(&out_dir);
            let houses_choice = crate::price_download::for_pass(
                &state,
                forever.as_deref(),
                &trace,
                schedule_name(schedule),
            )
            .houses;
            if let Some((token, machine_id)) = crate::activation::bridge_credentials(app) {
                let bridge_started = Instant::now();
                let automatic = matches!(schedule, ScheduleMode::Interval(_));
                if !settings.realms.is_empty() {
                    if let Some(resolved) = resolve_current_realm(&settings, &detection) {
                        logger.info(
                            "sync",
                            "current_realm_chosen",
                            &trace,
                            0,
                            serde_json::json!({
                                "region": resolved.realm.region,
                                "ruleset": resolved.realm.ruleset,
                                "faction": resolved.faction,
                                "faction_source": resolved.faction_source,
                                "reason": resolved.reason,
                            }),
                        );
                        let Some(cache_root) = realm_cache_root(app) else {
                            let report = PassReport::failed(
                                started_at,
                                "realm cache directory unavailable".to_owned(),
                            );
                            write_bridge_status(app, &out_dir, &report, None);
                            return finish(app, schedule, report, started, &trace);
                        };
                        let specs = build_realm_specs(&settings, &detection);
                        let result = guest_gated_multi_sync(
                            app,
                            logger,
                            &base,
                            &token,
                            &machine_id,
                            &out_dir,
                            &cache_root,
                            &specs,
                            (&resolved.realm.region, &resolved.realm.ruleset),
                            &resolved.faction,
                            houses_choice,
                            automatic,
                            &trace,
                        );
                        let (report, current_houses) = match result {
                            Ok(Turn::Waiting(until)) => {
                                (PassReport::fetch_waiting(started_at, until), None)
                            }
                            Ok(Turn::Synced(multi)) => {
                                crate::update::on_manifest_release(app, multi.app.as_ref());
                                let statuses: Vec<RealmSyncStatusDto> = multi
                                    .results
                                    .iter()
                                    .map(|r| RealmSyncStatusDto {
                                        region: r.region.clone(),
                                        ruleset: r.ruleset.clone(),
                                        status: realm_status_code(&r.status),
                                        error: r.error.clone(),
                                    })
                                    .collect();
                                if let Some(mut runtime) = lock_runtime(&state, logger) {
                                    runtime.realm_statuses = statuses;
                                    if multi.placement.current_ok {
                                        runtime.last_current_realm = Some((
                                            resolved.realm.region.clone(),
                                            resolved.realm.ruleset.clone(),
                                            resolved.faction.clone(),
                                        ));
                                    }
                                }
                                let current_missing = multi.results.iter().any(|r| {
                                    r.region == resolved.realm.region
                                        && r.ruleset == resolved.realm.ruleset
                                        && matches!(r.status, RealmSyncStatus::Missing)
                                });
                                let all_failed = !multi.results.is_empty()
                                    && multi
                                        .results
                                        .iter()
                                        .all(|r| matches!(r.status, RealmSyncStatus::Failed));
                                let report = if !multi.placement.errors.is_empty() {
                                    PassReport::failed(
                                        started_at,
                                        multi.placement.errors.join("; "),
                                    )
                                } else if current_missing {
                                    PassReport::failed(
                                        started_at,
                                        format!(
                                            "missing from manifest: {}_{}",
                                            resolved.realm.region, resolved.realm.ruleset
                                        ),
                                    )
                                } else if all_failed {
                                    let message = multi
                                        .results
                                        .iter()
                                        .find_map(|r| r.error.clone())
                                        .unwrap_or_else(|| "all realms failed".to_owned());
                                    PassReport::failed(started_at, message)
                                } else {
                                    PassReport::from_counts(
                                        started_at,
                                        PassCounts {
                                            synced: multi.total_changed,
                                            not_modified: 0,
                                            failed: multi
                                                .results
                                                .iter()
                                                .filter(|r| {
                                                    matches!(r.status, RealmSyncStatus::Failed)
                                                })
                                                .count(),
                                        },
                                    )
                                };
                                (report, multi.current_houses)
                            }
                            Err(err) => (
                                bridge_error_report(app, logger, started_at, err, &trace),
                                None,
                            ),
                        };
                        write_bridge_status(app, &out_dir, &report, current_houses.as_ref());
                        return finish(app, schedule, report, started, &trace);
                    }
                }
                if let Some(mut runtime) = lock_runtime(&state, logger) {
                    runtime.realm_statuses.clear();
                }
                let faction = match &target {
                    agio_sync_core::config::SyncTarget::Single { faction, .. } => faction.as_str(),
                    agio_sync_core::config::SyncTarget::AllHouses { .. } => "",
                };
                let result = guest_gated_sync(
                    app,
                    logger,
                    &base,
                    &token,
                    &machine_id,
                    &out_dir,
                    &target,
                    faction,
                    houses_choice,
                    automatic,
                    &trace,
                );
                let (report, houses) = match result {
                    Ok(Turn::Waiting(until)) => {
                        (PassReport::fetch_waiting(started_at, until), None)
                    }
                    Ok(Turn::Synced(bridge)) => {
                        let duration_ms =
                            u64::try_from(bridge_started.elapsed().as_millis()).unwrap_or(u64::MAX);
                        log_houses(
                            logger,
                            &trace,
                            &bridge,
                            target.region(),
                            target.ruleset(),
                            duration_ms,
                        );
                        crate::update::on_manifest_release(app, bridge.app.as_ref());
                        let changed = bridge.pricebook_downloaded
                            + bridge.houses.as_ref().map_or(0, |h| usize::from(h.changed));
                        let report = PassReport::from_counts(
                            started_at,
                            PassCounts {
                                synced: changed,
                                not_modified: 0,
                                failed: 0,
                            },
                        );
                        (report, bridge.houses)
                    }
                    Err(err) => (
                        bridge_error_report(app, logger, started_at, err, &trace),
                        None,
                    ),
                };
                write_bridge_status(app, &out_dir, &report, houses.as_ref());
                return finish(app, schedule, report, started, &trace);
            }
            let device = match state.device.as_ref() {
                Ok(device) => device,
                Err(message) => {
                    return finish(
                        app,
                        schedule,
                        PassReport::failed(started_at, message.clone()),
                        started,
                        &trace,
                    );
                }
            };
            let result = device.with_token(&trace, |token| {
                let secret = SecretToken::new(token.to_owned()).map_err(|_| {
                    SyncError::Api(ApiError::InvalidResponse("empty device token".to_owned()))
                })?;
                let client = PricebookClient::new(base.clone(), secret)?;
                sync_pass_scheduled(&client, &out_dir, &target, houses_choice, schedule, logger)
            });
            match result {
                Ok(counts) => PassReport::from_counts(started_at, counts),
                Err(err) => PassReport::failed(started_at, err.to_string()),
            }
        }
    };

    finish(app, schedule, report, started, &trace)
}

/// Brings the price files on disk to the form that the installed addon reads. It runs before the pass asks the Vault
/// anything, so it needs no connection and a guest who waits gets it too.
fn convert_addon_files(app: &AppHandle, out_dir: &Path, trace: &TraceContext) {
    let state = app.state::<AppState>();
    // A history pass that runs now writes the history file itself, in the right form.
    let history_guard = state.history_lock.try_lock().ok();
    convert_installed_files(
        out_dir,
        realm_cache_root(app).as_deref(),
        history_guard.is_some(),
        &state.logger,
        trace,
    );
}

/// Logs the end of a pass (start and end with duration), records it as the last result, and returns it.
fn finish(
    app: &AppHandle,
    schedule: ScheduleMode,
    report: PassReport,
    started: Instant,
    trace: &TraceContext,
) -> PassReport {
    let state = app.state::<AppState>();
    let logger = &state.logger;
    let duration_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
    if let Some(reason) = &report.setup_pending {
        logger.info(
            "sync",
            "pass_setup_pending",
            trace,
            duration_ms,
            serde_json::json!({ "schedule": schedule_name(schedule), "reason": reason }),
        );
    } else if report.ok {
        logger.info(
            "sync",
            "pass_done",
            trace,
            duration_ms,
            serde_json::json!({
                "schedule": schedule_name(schedule),
                "synced": report.synced,
                "not_modified": report.not_modified,
            }),
        );
    } else {
        logger.error(
            "sync",
            "pass_failed",
            trace,
            duration_ms,
            serde_json::json!({
                "schedule": schedule_name(schedule),
                "error": report.error.clone().unwrap_or_default(),
            }),
        );
    }
    if let Some(mut runtime) = lock_runtime(&state, logger) {
        runtime.last = Some(report.clone());
    }
    let _ = app.emit("sync-finished", serde_json::json!({ "ok": report.ok }));
    if report.ok && report.setup_pending.is_none() {
        crate::update::clear_blocked(app);
        // A guest's history bundle is a fetch of its own. It is downloaded only with new prices, in the same window.
        let guest_without_new_data = crate::activation::read_guest_flag(app) && report.synced == 0;
        if !guest_without_new_data {
            let _ = crate::history_pass::run(app, "after_sync");
        }
        crate::share_pass::run(app, "after_sync");
    }
    report
}

/// Why a pass cannot be planned: setup is pending (not an error), or something failed.
enum PlanStop {
    SetupPending(&'static str),
    Failed(String),
}

struct SyncPlan {
    out_dir: PathBuf,
    target: SyncTarget,
    base: String,
    settings: AppSettings,
    detection: Detection,
}

/// What a pass needs: the addon folder, the house, the server base URL, and the current settings/detection.
fn plan(app: &AppHandle, logger: &Logger) -> Result<SyncPlan, PlanStop> {
    let (settings, auth, addon, detection) =
        scan_current_state(app, logger).map_err(PlanStop::Failed)?;
    if let Some(dir) = &addon.dir {
        ensure_extras_stub_logged(dir, logger);
    }
    let selection = auth
        .selection()
        .ok_or(PlanStop::SetupPending("house_not_ready"))?;
    let out_dir = addon
        .dir
        .ok_or(PlanStop::SetupPending("addon_folder_not_found"))?;
    let target = SyncTarget::Single {
        region: selection.region,
        ruleset: selection.ruleset,
        faction: selection.faction,
        external_key: String::new(),
    };
    let base = crate::endpoint::server_url().map_err(|e| PlanStop::Failed(e.to_string()))?;
    Ok(SyncPlan {
        out_dir,
        target,
        base,
        settings,
        detection,
    })
}

fn ensure_extras_stub_logged(out_dir: &Path, logger: &Logger) {
    if let Err(err) =
        ensure_extras_stub(&OutputLayout::detect(out_dir), logger, &TraceContext::new())
    {
        logger.warn(
            "writer",
            "extras_stub_write_failed",
            &TraceContext::new(),
            0,
            serde_json::json!({ "error": err.to_string() }),
        );
    }
}

fn schedule_name(schedule: ScheduleMode) -> &'static str {
    match schedule {
        ScheduleMode::Once => "once",
        ScheduleMode::Interval(_) => "interval",
    }
}

/// The loop of the auto-sync thread: a pass, then a wait of `interval` (cut short by stop). Returns after stop.
pub fn run_loop(
    stop: &StopSignal,
    interval: Duration,
    mut pass: impl FnMut() -> Option<PassReport>,
    mut on_report: impl FnMut(&PassReport),
) {
    while !stop.is_stopped() {
        // `None`: another pass was running, so this round is skipped and the wait goes on.
        if let Some(report) = pass() {
            on_report(&report);
        }
        if stop.wait_timeout(interval) {
            break;
        }
    }
}

/// Logs the houses file of a bridge pass: `houses_downloaded` when the scope has one, else `houses_not_published`.
fn log_houses(
    logger: &Logger,
    trace: &TraceContext,
    bridge: &BridgeSyncReport,
    region: &str,
    ruleset: &str,
    duration_ms: u64,
) {
    match &bridge.houses {
        Some(houses) => logger.info(
            "sync",
            "houses_downloaded",
            trace,
            duration_ms,
            serde_json::json!({
                "region": region,
                "ruleset": ruleset,
                "changed": houses.changed,
                "bytes": houses.bytes,
                "houses": houses.houses,
            }),
        ),
        None => logger.info(
            "sync",
            "houses_not_published",
            trace,
            duration_ms,
            serde_json::json!({ "region": region, "ruleset": ruleset }),
        ),
    }
}

/// The `pricebook_status.lua` of a bridge pass: `running` while the auto-sync runs, `stopped` otherwise, `error`
/// when the pass failed. `last_sync_unix` is the time of the last pass that wrote new content, and `last_check` is the
/// `(unix, utc)` of the last pass that contacted the Vault (preserved when no remote request occurred).
pub fn bridge_status_with_check(
    report: &PassReport,
    houses: Option<&HousesSyncReport>,
    running: bool,
    last_sync_unix: i64,
    last_check: (i64, String),
) -> ClientStatus {
    let (houses_synced, houses_not_modified) = match houses {
        Some(h) if h.changed => (h.houses, 0),
        Some(h) => (0, h.houses),
        None => (0, 0),
    };
    ClientStatus {
        state: if !report.ok {
            "error"
        } else if running {
            "running"
        } else {
            "stopped"
        },
        mode: if running { "interval" } else { "once" },
        interval_seconds: if running {
            AUTO_SYNC_INTERVAL.as_secs()
        } else {
            0
        },
        last_check_unix: last_check.0,
        last_check_utc: last_check.1,
        last_sync_unix,
        last_result: report.last_result(),
        houses_synced,
        houses_not_modified,
        houses_failed: usize::from(!report.ok),
    }
}

#[cfg(test)]
pub fn bridge_status(
    report: &PassReport,
    houses: Option<&HousesSyncReport>,
    running: bool,
    last_sync_unix: i64,
    now: DateTime<Utc>,
) -> ClientStatus {
    let last_check = if report.had_remote_check() {
        (now.timestamp(), timestamp(now))
    } else {
        (0, String::new())
    };
    bridge_status_with_check(report, houses, running, last_sync_unix, last_check)
}

fn read_existing_last_check(out_dir: &Path) -> (i64, String) {
    let Ok(text) = std::fs::read_to_string(OutputLayout::detect(out_dir).path(AddonFile::Status))
    else {
        return (0, String::new());
    };
    let mut unix = 0i64;
    let mut utc = String::new();
    for line in text.lines() {
        let trimmed = line.trim();
        if let Some(rest) = trimmed.strip_prefix("last_check_unix = ") {
            if let Ok(parsed) = rest.trim_end_matches(',').parse::<i64>() {
                unix = parsed;
            }
        } else if let Some(rest) = trimmed.strip_prefix("last_check_utc = \"") {
            if let Some(val) = rest.strip_suffix("\",") {
                utc = val.to_owned();
            }
        }
    }
    (unix, utc)
}

/// Writes the status after a bridge pass (see [`bridge_status`]). The time of the last new content is kept in the
/// runtime, or read from the files when the app has not seen one yet; `last_check_unix` is preserved when no remote
/// check occurred.
fn write_bridge_status(
    app: &AppHandle,
    out_dir: &Path,
    report: &PassReport,
    houses: Option<&HousesSyncReport>,
) {
    let state = app.state::<AppState>();
    let logger = &state.logger;
    let now = Utc::now();
    let changed = report.ok && (report.synced > 0);
    let remote_checked = report.had_remote_check();
    let (running, last_sync_unix, last_check) = match lock_runtime(&state, logger) {
        Some(mut runtime) => {
            if changed {
                runtime.bridge_last_sync_unix = now.timestamp();
            } else if runtime.bridge_last_sync_unix == 0 {
                runtime.bridge_last_sync_unix = last_sync_unix_of(out_dir, logger);
            }
            if remote_checked {
                runtime.bridge_last_check_unix = now.timestamp();
                runtime.bridge_last_check_utc = timestamp(now);
            } else if runtime.bridge_last_check_unix == 0 {
                let (unix, utc) = read_existing_last_check(out_dir);
                runtime.bridge_last_check_unix = unix;
                runtime.bridge_last_check_utc = utc;
            }
            (
                runtime.runner.is_some(),
                runtime.bridge_last_sync_unix,
                (
                    runtime.bridge_last_check_unix,
                    runtime.bridge_last_check_utc.clone(),
                ),
            )
        }
        None => {
            let check = if remote_checked {
                (now.timestamp(), timestamp(now))
            } else {
                read_existing_last_check(out_dir)
            };
            (false, last_sync_unix_of(out_dir, logger), check)
        }
    };
    let status = bridge_status_with_check(report, houses, running, last_sync_unix, last_check);
    if let Err(err) = write_client_status(
        &OutputLayout::detect(out_dir),
        &status,
        logger,
        &TraceContext::new(),
    ) {
        logger.warn(
            "sync",
            "bridge_status_write_failed",
            &TraceContext::new(),
            0,
            serde_json::json!({ "error": err.to_string() }),
        );
    }
}

/// The unix seconds of the last sync as the files show it: the newest of the etag state and the active pricebook's
/// modification time (a bridge pass writes no etag state). 0 when there is neither.
pub fn last_sync_unix_of(out_dir: &Path, logger: &Logger) -> i64 {
    let from_file = std::fs::metadata(OutputLayout::detect(out_dir).path(AddonFile::Active))
        .and_then(|meta| meta.modified())
        .ok()
        .and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok())
        .and_then(|age| i64::try_from(age.as_secs()).ok())
        .unwrap_or(0);
    latest_sync_unix(out_dir, logger, &TraceContext::new()).max(from_file)
}

/// Writes `pricebook_status.lua` with `state = "stopped"` (Quit or Pause).
pub fn write_stopped_status(out_dir: &Path, last: Option<&PassReport>, logger: &Logger) {
    let now = Utc::now();
    let status = ClientStatus {
        state: "stopped",
        mode: "interval",
        interval_seconds: AUTO_SYNC_INTERVAL.as_secs(),
        last_check_unix: now.timestamp(),
        last_check_utc: timestamp(now),
        last_sync_unix: last_sync_unix_of(out_dir, logger),
        last_result: last.map_or("not_modified", PassReport::last_result),
        houses_synced: last.map_or(0, |r| r.synced),
        houses_not_modified: last.map_or(0, |r| r.not_modified),
        houses_failed: usize::from(last.is_some_and(|r| !r.ok)),
    };
    if let Err(err) = write_client_status(
        &OutputLayout::detect(out_dir),
        &status,
        logger,
        &TraceContext::new(),
    ) {
        logger.warn(
            "sync",
            "stopped_status_write_failed",
            &TraceContext::new(),
            0,
            serde_json::json!({ "error": err.to_string() }),
        );
    }
}

/// Starts the auto-sync thread. A running thread is left as it is.
pub fn start(app: &AppHandle) -> Result<(), String> {
    let state = app.state::<AppState>();
    let mut runtime = state
        .runtime
        .lock()
        .map_err(|_| "runtime lock poisoned".to_owned())?;
    if runtime.runner.is_some() {
        return Ok(());
    }
    let stop = StopSignal::new();
    let thread_stop = stop.clone();
    let (done_tx, done) = mpsc::channel();
    let thread_app = app.clone();
    let handle = thread::Builder::new()
        .name("auto-sync".to_owned())
        .spawn(move || {
            run_loop(
                &thread_stop,
                AUTO_SYNC_INTERVAL,
                || run_pass(&thread_app, ScheduleMode::Interval(AUTO_SYNC_INTERVAL)),
                |_| {},
            );
            let state = thread_app.state::<AppState>();
            let last = lock_runtime(&state, &state.logger).and_then(|r| r.last.clone());
            let out_dir = lock_runtime(&state, &state.logger).and_then(|r| r.last_out_dir.clone());
            if let Some(dir) = out_dir {
                write_stopped_status(&dir, last.as_ref(), &state.logger);
            }
            state.logger.info(
                "sync",
                "auto_sync_stopped",
                &TraceContext::new(),
                0,
                serde_json::json!({}),
            );
            let _ = done_tx.send(());
        })
        .map_err(|e| e.to_string())?;
    app.state::<AppState>().logger.info(
        "sync",
        "auto_sync_started",
        &TraceContext::new(),
        0,
        serde_json::json!({ "interval_minutes": AUTO_SYNC_MINUTES }),
    );
    runtime.runner = Some(Runner {
        stop,
        done,
        handle: Some(handle),
    });
    Ok(())
}

/// Asks the auto-sync thread to stop. Returns at once; the thread writes `stopped` before it ends.
pub fn request_stop(app: &AppHandle) {
    let state = app.state::<AppState>();
    let runtime = lock_runtime(&state, &state.logger);
    if let Some(runtime) = runtime {
        if let Some(runner) = &runtime.runner {
            runner.stop.trigger();
        }
    }
}

/// Stops the thread and waits (bounded) for its last status. Used on Quit.
pub fn stop_and_wait(app: &AppHandle) {
    let state = app.state::<AppState>();
    let runner = lock_runtime(&state, &state.logger).and_then(|mut runtime| runtime.runner.take());
    if let Some(mut runner) = runner {
        runner.stop.trigger();
        if runner.done.recv_timeout(QUIT_WAIT).is_err() {
            state.logger.warn(
                "sync",
                "auto_sync_stop_timeout",
                &TraceContext::new(),
                0,
                serde_json::json!({ "wait_seconds": QUIT_WAIT.as_secs() }),
            );
        }
        if let Some(handle) = runner.handle.take() {
            if handle.is_finished() && handle.join().is_err() {
                state.logger.error(
                    "sync",
                    "auto_sync_thread_panicked",
                    &TraceContext::new(),
                    0,
                    serde_json::json!({}),
                );
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;

    fn counts(synced: usize, not_modified: usize) -> PassCounts {
        PassCounts {
            synced,
            not_modified,
            failed: 0,
        }
    }

    #[test]
    fn last_result_is_ok_only_after_new_data() {
        let at = Utc::now();
        assert_eq!(
            PassReport::from_counts(at, counts(1, 0)).last_result(),
            "ok"
        );
        assert_eq!(
            PassReport::from_counts(at, counts(0, 1)).last_result(),
            "not_modified"
        );
        assert_eq!(
            PassReport::failed(at, "down".to_owned()).last_result(),
            "error"
        );
        assert_eq!(PassReport::fetch_waiting(at, at).last_result(), "waiting");
        assert_eq!(
            PassReport::setup_pending(at, "no_addon_folder").last_result(),
            "setup_pending"
        );
    }

    #[test]
    fn skipped_passes_do_not_overwrite_last_check_unix() {
        let now = Utc::now();
        let waiting = PassReport::fetch_waiting(now, now);
        assert!(!waiting.had_remote_check());
        let status = bridge_status_with_check(
            &waiting,
            None,
            true,
            100,
            (1_700_000_000, "2023-11-14T22:13:20Z".to_owned()),
        );
        assert_eq!(status.last_result, "waiting");
        assert_eq!(status.last_check_unix, 1_700_000_000);

        let default_status = bridge_status(&waiting, None, true, 100, now);
        assert_eq!(default_status.last_check_unix, 0);

        let pending = PassReport::setup_pending(now, "house_not_ready");
        assert!(!pending.had_remote_check());
        assert_eq!(
            bridge_status(&pending, None, true, 0, now).last_result,
            "setup_pending"
        );
    }

    #[test]
    fn loop_runs_until_stop_and_reports_each_pass() {
        let stop = StopSignal::new();
        let passes = Cell::new(0);
        let reports = Cell::new(0);
        let trigger = stop.clone();
        run_loop(
            &stop,
            Duration::from_millis(1),
            || {
                passes.set(passes.get() + 1);
                if passes.get() == 3 {
                    trigger.trigger();
                }
                Some(PassReport::from_counts(Utc::now(), counts(0, 1)))
            },
            |_| reports.set(reports.get() + 1),
        );
        assert_eq!(passes.get(), 3);
        assert_eq!(reports.get(), 3);
    }

    #[test]
    fn a_stopped_signal_runs_no_pass() {
        let stop = StopSignal::new();
        stop.trigger();
        let passes = Cell::new(0);
        run_loop(
            &stop,
            Duration::from_millis(1),
            || {
                passes.set(passes.get() + 1);
                Some(PassReport::failed(Utc::now(), String::new()))
            },
            |_| {},
        );
        assert_eq!(passes.get(), 0);
    }

    #[test]
    fn a_second_pass_is_refused_while_one_runs() {
        let gate = PassGate::default();
        let first = gate.try_enter();
        assert!(first.is_some());
        assert!(gate.is_running());
        assert!(gate.try_enter().is_none(), "refused while a pass runs");
        drop(first);
        assert!(!gate.is_running());
        assert!(gate.try_enter().is_some(), "free again after the pass");
    }

    #[test]
    fn pass_gate_pending_rerun_round_trip() {
        let gate = PassGate::default();
        assert!(!gate.take_pending_rerun());
        gate.mark_pending_rerun();
        assert!(gate.take_pending_rerun());
        assert!(!gate.take_pending_rerun());
    }

    #[test]
    fn build_realm_specs_collects_both_factions_and_saved_faction() {
        use crate::detect::CharRecord;
        use crate::settings::SavedRealm;

        let mut settings = AppSettings {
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
        settings
            .remembered_rulesets
            .insert("us/Thrall@Area 52".to_owned(), "normal".to_owned());

        let detection = Detection {
            region: Some("us"),
            all_characters: vec![
                CharRecord {
                    key: "Jaina@Stormrage".to_owned(),
                    name: "Jaina".to_owned(),
                    faction: Some("alliance"),
                    ruleset: Some("normal"),
                    seen: 100,
                },
                CharRecord {
                    key: "Thrall@Area 52".to_owned(),
                    name: "Thrall".to_owned(),
                    faction: Some("horde"),
                    ruleset: None,
                    seen: 90,
                },
            ],
            ..Detection::default()
        };

        let specs = build_realm_specs(&settings, &detection);
        assert_eq!(specs.len(), 2);
        assert_eq!(specs[0].faction, "alliance");
        assert_eq!(
            specs[0].factions,
            vec!["alliance".to_owned(), "horde".to_owned()]
        );
        assert_eq!(specs[1].faction, "alliance");
        assert_eq!(specs[1].factions, vec!["alliance".to_owned()]);
    }

    #[test]
    fn stopped_status_file_says_stopped() {
        let dir = std::env::temp_dir().join(format!("agio-test-status-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let logger = Logger::with_writer(Box::new(std::io::sink()));
        write_stopped_status(&dir, None, &logger);
        let lua = std::fs::read_to_string(dir.join("pricebook_status.lua")).expect("written");
        assert!(lua.contains("state = \"stopped\""));
        assert!(lua.contains("mode = \"interval\""));
        assert!(lua.contains("interval_seconds = 1800"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn ensure_extras_stub_logged_creates_stub_without_overwriting_existing() {
        let dir =
            std::env::temp_dir().join(format!("agio-test-bg-extras-stub-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let logger = Logger::with_writer(Box::new(std::io::sink()));

        ensure_extras_stub_logged(&dir, &logger);
        let extras_path = dir.join(agio_sync_core::writer::EXTRAS_FILENAME);
        let content = std::fs::read_to_string(&extras_path).expect("stub created");
        assert!(content.starts_with(agio_sync_core::writer::EXTRAS_STUB_MARKER));

        std::fs::write(&extras_path, "-- custom content").expect("overwrite");
        ensure_extras_stub_logged(&dir, &logger);
        assert_eq!(
            std::fs::read_to_string(&extras_path).expect("read back"),
            "-- custom content"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}

#[cfg(test)]
mod bridge_status_tests {
    use super::*;

    fn houses(changed: bool, count: usize) -> HousesSyncReport {
        HousesSyncReport {
            changed,
            bytes: 10,
            houses: count,
        }
    }

    #[test]
    fn a_running_auto_sync_reports_running_with_its_interval() {
        let now = Utc::now();
        let report = PassReport::from_counts(
            now,
            PassCounts {
                synced: 1,
                not_modified: 0,
                failed: 0,
            },
        );
        let status = bridge_status(&report, Some(&houses(true, 3)), true, 42, now);
        assert_eq!(status.state, "running");
        assert_eq!(status.mode, "interval");
        assert_eq!(status.interval_seconds, AUTO_SYNC_INTERVAL.as_secs());
        assert_eq!(status.last_sync_unix, 42);
        assert_eq!(status.last_result, "ok");
        assert_eq!(status.houses_synced, 3);
        assert_eq!(status.houses_not_modified, 0);
        assert_eq!(status.houses_failed, 0);
    }

    #[test]
    fn a_manual_pass_without_auto_sync_is_stopped_and_counts_unchanged_houses() {
        let now = Utc::now();
        let report = PassReport::from_counts(
            now,
            PassCounts {
                synced: 0,
                not_modified: 0,
                failed: 0,
            },
        );
        let status = bridge_status(&report, Some(&houses(false, 2)), false, 7, now);
        assert_eq!(status.state, "stopped");
        assert_eq!(status.mode, "once");
        assert_eq!(status.interval_seconds, 0);
        assert_eq!(status.last_result, "not_modified");
        assert_eq!(status.houses_synced, 0);
        assert_eq!(status.houses_not_modified, 2);
    }

    #[test]
    fn a_failed_pass_reports_error_and_one_failed_house_count() {
        let now = Utc::now();
        let report = PassReport::failed(now, "down".to_owned());
        let status = bridge_status(&report, None, true, 0, now);
        assert_eq!(status.state, "error");
        assert_eq!(status.last_result, "error");
        assert_eq!(status.houses_failed, 1);
        assert_eq!(status.houses_synced, 0);
    }
}

#[cfg(test)]
mod update_required_tests {
    use super::*;

    #[test]
    fn a_refused_build_reports_the_blocked_state_not_a_generic_error() {
        let report = PassReport::update_required(Utc::now(), "0.13.0".to_owned());
        assert!(!report.ok);
        assert_eq!(report.last_result(), "error");
        assert_eq!(report.update_required.as_deref(), Some("0.13.0"));
        assert_eq!(
            report.error.as_deref(),
            Some(crate::update::UPDATE_REQUIRED_ERROR)
        );
    }

    #[test]
    fn the_blocked_state_reaches_the_ui_as_a_field() {
        let report = PassReport::update_required(Utc::now(), "0.13.0".to_owned());
        let json = serde_json::to_value(&report).expect("serializes");
        assert_eq!(json["update_required"], "0.13.0");
    }

    #[test]
    fn an_ordinary_report_has_no_blocked_field() {
        let report = PassReport::failed(Utc::now(), "down".to_owned());
        let json = serde_json::to_value(&report).expect("serializes");
        assert!(json.get("update_required").is_none());
    }
}
