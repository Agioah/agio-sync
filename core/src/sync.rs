use crate::api::{
    ApiError, ExtrasFetch, HistoryOut, HouseOut, PricebookClient, PricebookFetch, PricebookOut,
    PricebookQuery, HISTORY_BATCH_LIMIT,
};
use crate::config::{ResolvedCommand, ResolvedConfig, ScheduleMode, SyncTarget, TokenSource};
use crate::download_choice::HouseChoice;
use crate::history_bundle::{history_bundle_file_name, merge_bundle, render_bundle};
use crate::layout::{AddonFile, OutputLayout};
use crate::logging::{Logger, TraceContext};
use crate::price_files::convert_price_files;
use crate::writer::{
    active_file_has_data, active_file_series, atomic_write, ensure_extras_stub,
    houses_file_has_data, houses_file_name, houses_state_key, latest_sync_unix, load_etag_state,
    output_stem, read_house_cache, remove_house_cache, rerender_houses_from_cache,
    rerender_series_lua, series_state_key, write_active_houses_lua, write_client_status,
    write_etag_state, write_extras_lua, write_house_cache, write_houses_lua,
    write_pricebook_outputs, ClientStatus, EtagStateFile, HouseEntry, SeriesOutputTarget,
    WriterError, ADDON_LUA_FORMAT, HOUSE_FACTIONS,
};
use chrono::{SecondsFormat, Utc};
use serde_json::json;
use std::collections::BTreeMap;
use std::fs;
use std::io::Write;
use std::path::Path;
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};
use thiserror::Error;

#[derive(Debug, Error)]
pub enum SyncError {
    #[error(transparent)]
    Api(#[from] ApiError),

    #[error(transparent)]
    Writer(#[from] WriterError),

    #[error(transparent)]
    AddonMismatch(#[from] crate::manifest::AddonMismatch),
}

#[derive(Debug, Clone, Default)]
pub struct StopSignal {
    inner: Arc<(Mutex<bool>, Condvar)>,
}

impl StopSignal {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn trigger(&self) {
        let (lock, cvar) = &*self.inner;
        if let Ok(mut stopped) = lock.lock() {
            *stopped = true;
            cvar.notify_all();
        }
    }

    pub fn is_stopped(&self) -> bool {
        let (lock, _) = &*self.inner;
        lock.lock().map(|guard| *guard).unwrap_or(true)
    }

    /// Sleeps for up to `duration`, waking immediately if `trigger` is called.
    pub fn wait_timeout(&self, duration: Duration) -> bool {
        let (lock, cvar) = &*self.inner;
        let Ok(guard) = lock.lock() else {
            return true;
        };
        if *guard {
            return true;
        }
        let result = cvar.wait_timeout(guard, duration);
        match result {
            Ok((guard, _)) => *guard,
            Err(_) => true,
        }
    }
}

pub fn execute_command(
    cfg: &ResolvedConfig,
    logger: &Logger,
    out: &mut dyn Write,
    stop: &StopSignal,
) -> Result<(), SyncError> {
    logger.register_secret(cfg.api_token.expose());
    if cfg.api_token_source != TokenSource::Env {
        logger.warn(
            "config",
            "api_token_from_visible_source",
            &TraceContext::new(),
            0,
            json!({
                "source": cfg.api_token_source.as_str(),
                "hint": "set AGIO_SYNC_API_TOKEN in the environment instead",
            }),
        );
    }
    let client = PricebookClient::new(cfg.server_url.clone(), cfg.api_token.clone())?;

    match &cfg.command {
        ResolvedCommand::Houses { region, ruleset } => {
            run_houses(&client, region, ruleset, logger, out)
        }
        ResolvedCommand::Sync {
            output_dir,
            target,
            schedule,
        } => run_sync(
            &client,
            output_dir,
            target,
            HouseChoice::ALL,
            *schedule,
            logger,
            stop,
        ),
        ResolvedCommand::History {
            output_dir,
            region,
            ruleset,
        } => {
            let trace = TraceContext::new();
            let counts = sync_history(&client, output_dir, region, ruleset, &trace, logger);
            logger.info(
                "history",
                "history_step_done",
                &trace,
                0,
                json!({
                    "region": region,
                    "ruleset": ruleset,
                    "built": counts.built,
                    "up_to_date": counts.up_to_date,
                    "skipped": counts.skipped,
                    "failed": counts.failed,
                }),
            );
            Ok(())
        }
    }
}

pub fn run_houses(
    client: &PricebookClient,
    region: &str,
    ruleset: &str,
    logger: &Logger,
    out: &mut dyn Write,
) -> Result<(), SyncError> {
    let trace = TraceContext::new();
    let started = Instant::now();

    match client.get_houses(region, ruleset, &trace) {
        Ok(houses) => {
            let duration_ms = elapsed_ms(started);
            logger.info(
                "sync",
                "houses_listed",
                &trace,
                duration_ms,
                json!({
                    "region": region,
                    "ruleset": ruleset,
                    "count": houses.len(),
                }),
            );
            write_houses_table(&houses, out);
            Ok(())
        }
        Err(err) => {
            let duration_ms = elapsed_ms(started);
            log_api_error(
                logger,
                "houses_failed",
                &trace,
                duration_ms,
                &err,
                json!({
                    "region": region,
                    "ruleset": ruleset,
                }),
            );
            Err(SyncError::Api(err))
        }
    }
}

fn write_houses_table(houses: &[HouseOut], out: &mut dyn Write) {
    for house in houses {
        let key_display = house
            .house_key
            .map(|k| k.to_string())
            .unwrap_or_else(|| "-".to_owned());
        let label = house.label.as_deref().unwrap_or("-");
        let _ = writeln!(
            out,
            "{}\t{}\t{}\t{}",
            house.faction, house.external_key, key_display, label
        );
    }
    let _ = out.flush();
}

/// What one pass did: series written (`200`), series unchanged (`304`), and series that failed.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct PassCounts {
    pub synced: usize,
    pub not_modified: usize,
    pub failed: usize,
}

#[derive(Debug, Clone, Copy)]
enum HouseSyncOutcome {
    Synced,
    NotModified,
}

fn persist_status(
    output_dir: &Path,
    state: &'static str,
    schedule: ScheduleMode,
    counts: PassCounts,
    last_result: &'static str,
    trace: &TraceContext,
    logger: &Logger,
) {
    let now = Utc::now();
    let (mode, interval_seconds) = match schedule {
        ScheduleMode::Once => ("once", 0),
        ScheduleMode::Interval(d) => ("interval", d.as_secs()),
    };
    let status = ClientStatus {
        state,
        mode,
        interval_seconds,
        last_check_unix: now.timestamp(),
        last_check_utc: now.to_rfc3339_opts(SecondsFormat::Secs, true),
        last_sync_unix: latest_sync_unix(output_dir, logger, trace),
        last_result,
        houses_synced: counts.synced,
        houses_not_modified: counts.not_modified,
        houses_failed: counts.failed,
    };
    if let Err(err) = write_client_status(&OutputLayout::detect(output_dir), &status, logger, trace)
    {
        logger.warn(
            "writer",
            "client_status_write_failed",
            trace,
            0,
            json!({ "error": err.to_string() }),
        );
    }
}

pub fn run_sync(
    client: &PricebookClient,
    output_dir: &Path,
    target: &SyncTarget,
    houses: HouseChoice,
    schedule: ScheduleMode,
    logger: &Logger,
    stop: &StopSignal,
) -> Result<(), SyncError> {
    match schedule {
        ScheduleMode::Once => {
            sync_pass_with_schedule(client, output_dir, target, houses, schedule, logger)
                .map(|_| ())
        }
        ScheduleMode::Interval(interval) => {
            let mut last_counts = PassCounts::default();
            let mut last_result = "not_modified";
            while !stop.is_stopped() {
                let pass_trace = TraceContext::new();
                let started = Instant::now();
                match run_pass_counts(client, output_dir, target, houses, &pass_trace, logger) {
                    Ok(counts) => {
                        last_counts = counts;
                        last_result = if counts.synced > 0 {
                            "ok"
                        } else {
                            "not_modified"
                        };
                        persist_status(
                            output_dir,
                            "running",
                            schedule,
                            counts,
                            last_result,
                            &pass_trace,
                            logger,
                        );
                    }
                    Err((counts, err)) => {
                        last_counts = counts;
                        last_result = "error";
                        persist_status(
                            output_dir,
                            "error",
                            schedule,
                            counts,
                            last_result,
                            &pass_trace,
                            logger,
                        );
                        logger.error(
                            "sync",
                            "sync_pass_failed",
                            &pass_trace,
                            elapsed_ms(started),
                            json!({ "error": err.to_string() }),
                        );
                    }
                }
                if stop.wait_timeout(interval) {
                    break;
                }
            }
            let done_trace = TraceContext::new();
            persist_status(
                output_dir,
                "stopped",
                schedule,
                last_counts,
                last_result,
                &done_trace,
                logger,
            );
            logger.info("sync", "sync_stopped", &done_trace, 0, json!({}));
            Ok(())
        }
    }
}

pub fn sync_pass(
    client: &PricebookClient,
    output_dir: &Path,
    target: &SyncTarget,
    houses: HouseChoice,
    logger: &Logger,
) -> Result<(), SyncError> {
    sync_pass_with_schedule(
        client,
        output_dir,
        target,
        houses,
        ScheduleMode::Once,
        logger,
    )
    .map(|_| ())
}

/// One pass that also writes `pricebook_status.lua` for the given schedule, and returns what it did.
///
/// Only the bridge path (`BridgeClient::sync_realms_from_manifest_traced`) serves several realms because the Worker
/// serves `/v1/manifest` and `/v1/download/*`, not `/v1/exports/*`.
pub fn sync_pass_scheduled(
    client: &PricebookClient,
    output_dir: &Path,
    target: &SyncTarget,
    houses: HouseChoice,
    schedule: ScheduleMode,
    logger: &Logger,
) -> Result<PassCounts, SyncError> {
    sync_pass_with_schedule(client, output_dir, target, houses, schedule, logger)
}

fn sync_pass_with_schedule(
    client: &PricebookClient,
    output_dir: &Path,
    target: &SyncTarget,
    houses: HouseChoice,
    schedule: ScheduleMode,
    logger: &Logger,
) -> Result<PassCounts, SyncError> {
    let trace = TraceContext::new();
    match run_pass_counts(client, output_dir, target, houses, &trace, logger) {
        Ok(counts) => {
            let last_result = if counts.synced > 0 {
                "ok"
            } else {
                "not_modified"
            };
            persist_status(
                output_dir,
                "running",
                schedule,
                counts,
                last_result,
                &trace,
                logger,
            );
            Ok(counts)
        }
        Err((counts, err)) => {
            persist_status(
                output_dir, "error", schedule, counts, "error", &trace, logger,
            );
            Err(err)
        }
    }
}

fn run_pass_counts(
    client: &PricebookClient,
    output_dir: &Path,
    target: &SyncTarget,
    houses: HouseChoice,
    trace: &TraceContext,
    logger: &Logger,
) -> Result<PassCounts, (PassCounts, SyncError)> {
    if let Err(mismatch) = crate::manifest::check_addon_compat(output_dir, ADDON_LUA_FORMAT, true) {
        logger.error(
            "sync",
            "addon_version_mismatch",
            trace,
            0,
            json!({
                "addon_version": mismatch.addon_version(),
                "sync_version": env!("CARGO_PKG_VERSION"),
                "target_format": ADDON_LUA_FORMAT,
                "reason": mismatch.reason(),
                "detail": mismatch.to_string(),
            }),
        );
        return Err((PassCounts::default(), SyncError::AddonMismatch(mismatch)));
    }
    // The layout is decided once per pass, and logged here.
    let layout = OutputLayout::detect_logged(output_dir, logger, trace);
    convert_price_files(&layout, None, logger, trace);
    upgrade_addon_format(&layout, target, houses, trace, logger);
    let counts = run_pricebook_pass(client, &layout, target, trace, logger)?;
    sync_extras(client, &layout, trace, logger);
    sync_houses(
        client,
        &layout,
        target.region(),
        target.ruleset(),
        active_faction(target),
        houses,
        trace,
        logger,
    );
    layout.remove_legacy_copies(logger, trace);
    Ok(counts)
}

/// The house of `pricebook_active.lua` for a target: the faction of a single house, none for all houses.
fn active_faction(target: &SyncTarget) -> Option<&str> {
    match target {
        SyncTarget::Single { faction, .. } => Some(faction.as_str()),
        SyncTarget::AllHouses { .. } => None,
    }
}

/// Brings the addon-facing Lua files to the current format without waiting for a `200`. A `304` writes nothing, so a file
/// written in an older format would stay that way until the Vault publishes new prices. When the stored format
/// (`addon_format` of `.etag-state.json`) differs, or the active file is missing, this re-renders the files from what Sync
/// already has on disk: the houses from the house cache, and the active file from the saved JSON of its series. A series
/// with no saved JSON gets its ETag cleared, so its next request is a `200`. The new format is stored once the files are
/// done. Never fails the pass: every problem is logged, and the pass goes on.
fn upgrade_addon_format(
    layout: &OutputLayout,
    target: &SyncTarget,
    houses: HouseChoice,
    trace: &TraceContext,
    logger: &Logger,
) {
    let output_dir = layout.root();
    let mut state = match load_etag_state(output_dir) {
        Ok(state) => state,
        Err(err) => {
            logger.warn(
                "writer",
                "addon_format_state_read_failed",
                trace,
                0,
                json!({ "error": err.to_string() }),
            );
            return;
        }
    };
    let before = state.clone();
    let from = state.addon_format;
    let active_ok = active_file_has_data(&layout.path(AddonFile::Active));
    let houses_ok = houses_file_has_data(&layout.path(AddonFile::Houses));
    if from == ADDON_LUA_FORMAT {
        // Nothing is stale. Missing or stub-only price files are restored only for a scope that was synced (it has an
        // ETag): a scope never synced has nothing to restore.
        let prefix = scope_prefix(target);
        let synced_before = state
            .series
            .iter()
            .any(|(key, entry)| key.starts_with(&prefix) && !entry.etag.is_empty());
        if (active_ok && houses_ok) || !synced_before {
            return;
        }
    }

    let started = Instant::now();
    let region = target.region();
    let ruleset = target.ruleset();
    let mut rewritten: Vec<String> = Vec::new();
    let mut cleared: Vec<String> = Vec::new();
    let mut complete = true;

    if from != ADDON_LUA_FORMAT || !houses_ok {
        match rerender_houses_from_cache(
            layout,
            region,
            ruleset,
            active_faction(target),
            houses,
            logger,
            trace,
        ) {
            Ok(result) => {
                rewritten.extend(result.files);
                for (faction, error) in result.unreadable {
                    logger.warn(
                        "writer",
                        "addon_houses_cache_unreadable",
                        trace,
                        0,
                        json!({ "faction": faction, "error": error }),
                    );
                }
            }
            Err(err) => {
                complete = false;
                logger.warn(
                    "writer",
                    "addon_houses_rerender_failed",
                    trace,
                    elapsed_ms(started),
                    json!({ "error": err.to_string() }),
                );
            }
        }
    }

    if from != ADDON_LUA_FORMAT || !active_ok {
        match active_series(target, layout) {
            Some((faction, external_key)) => {
                let stem = output_stem(region, ruleset, &faction, &external_key);
                match rerender_series_lua(layout, &stem, logger, trace) {
                    Ok(Some(files)) => rewritten.extend(
                        files
                            .iter()
                            .filter_map(|path| path.file_name())
                            .map(|name| name.to_string_lossy().into_owned()),
                    ),
                    Ok(None) => {
                        let key = series_state_key(region, ruleset, &faction, &external_key);
                        let cleared_now =
                            clear_etags_where(&mut state, |candidate| candidate == key);
                        logger.warn(
                            "writer",
                            "addon_series_json_missing",
                            trace,
                            elapsed_ms(started),
                            json!({ "series": key, "etag_cleared": !cleared_now.is_empty() }),
                        );
                        cleared.extend(cleared_now);
                    }
                    Err(err) => {
                        complete = false;
                        logger.warn(
                            "writer",
                            "addon_series_rerender_failed",
                            trace,
                            elapsed_ms(started),
                            json!({ "series": stem, "error": err.to_string() }),
                        );
                    }
                }
            }
            None => {
                let prefix = scope_prefix(target);
                logger.warn(
                    "writer",
                    "addon_series_unknown",
                    trace,
                    elapsed_ms(started),
                    json!({ "scope": prefix }),
                );
                cleared.extend(clear_etags_where(&mut state, |key| {
                    key.starts_with(&prefix)
                }));
            }
        }
    }

    if complete {
        state.addon_format = ADDON_LUA_FORMAT;
    }
    if state != before {
        if let Err(err) = write_etag_state(output_dir, &state, logger, trace) {
            logger.warn(
                "writer",
                "addon_format_state_write_failed",
                trace,
                elapsed_ms(started),
                json!({ "error": err.to_string() }),
            );
        }
    }
    if from != ADDON_LUA_FORMAT || !rewritten.is_empty() || !cleared.is_empty() {
        logger.info(
            "writer",
            "addon_files_rewritten",
            trace,
            elapsed_ms(started),
            json!({
                "from": from,
                "to": ADDON_LUA_FORMAT,
                "files": rewritten,
                "etags_cleared": cleared,
                "complete": complete,
            }),
        );
    }
}

/// The series whose addon-facing file the upgrade re-renders: the series of a single-house target, or else the house the
/// active file holds. `None` when neither is known.
fn active_series(target: &SyncTarget, layout: &OutputLayout) -> Option<(String, String)> {
    match target {
        SyncTarget::Single {
            faction,
            external_key,
            ..
        } if !external_key.is_empty() => Some((faction.clone(), external_key.clone())),
        _ => fs::read_to_string(layout.path(AddonFile::Active))
            .ok()
            .and_then(|text| active_file_series(&text)),
    }
}

/// The state key prefix of every series of a target's scope: `region/ruleset/` for all houses, the house's own otherwise.
fn scope_prefix(target: &SyncTarget) -> String {
    match target {
        SyncTarget::Single {
            region,
            ruleset,
            faction,
            ..
        } => format!("{region}/{ruleset}/{faction}/"),
        SyncTarget::AllHouses { region, ruleset } => format!("{region}/{ruleset}/"),
    }
}

/// Clears the ETag of every series whose key matches `wanted`, and returns the keys cleared. A series without an ETag
/// is not counted: it already asks for a `200`.
fn clear_etags_where(state: &mut EtagStateFile, wanted: impl Fn(&str) -> bool) -> Vec<String> {
    state
        .series
        .iter_mut()
        .filter(|(key, entry)| wanted(key.as_str()) && !entry.etag.is_empty())
        .map(|(key, entry)| {
            entry.etag.clear();
            key.clone()
        })
        .collect()
}

fn run_pricebook_pass(
    client: &PricebookClient,
    layout: &OutputLayout,
    target: &SyncTarget,
    trace: &TraceContext,
    logger: &Logger,
) -> Result<PassCounts, (PassCounts, SyncError)> {
    let mut counts = PassCounts::default();

    match target {
        SyncTarget::Single {
            region,
            ruleset,
            faction,
            external_key,
        } => match sync_one_house(
            client,
            layout,
            region,
            ruleset,
            faction,
            external_key,
            trace,
            logger,
        ) {
            Ok(HouseSyncOutcome::Synced) => {
                counts.synced = 1;
                Ok(counts)
            }
            Ok(HouseSyncOutcome::NotModified) => {
                counts.not_modified = 1;
                Ok(counts)
            }
            Err(err) => {
                counts.failed = 1;
                Err((counts, err))
            }
        },
        SyncTarget::AllHouses { region, ruleset } => {
            let started = Instant::now();
            let houses_span = trace.child_span();
            let houses = match client.get_houses(region, ruleset, &houses_span) {
                Ok(list) => list,
                Err(err) => {
                    log_api_error(
                        logger,
                        "houses_failed",
                        &houses_span,
                        elapsed_ms(started),
                        &err,
                        json!({ "region": region, "ruleset": ruleset }),
                    );
                    counts.failed = 1;
                    return Err((counts, SyncError::Api(err)));
                }
            };

            if houses.is_empty() {
                logger.warn(
                    "sync",
                    "no_houses_found",
                    trace,
                    elapsed_ms(started),
                    json!({ "region": region, "ruleset": ruleset }),
                );
                return Ok(counts);
            }

            // One failing house does not stop the others: every house is tried, each failure is logged where it
            // happens, and the pass reports the first error together with the counts of what did succeed.
            let mut first_error: Option<SyncError> = None;
            for house in &houses {
                let item_span = trace.child_span();
                match sync_one_house(
                    client,
                    layout,
                    &house.region,
                    &house.ruleset,
                    &house.faction,
                    &house.external_key,
                    &item_span,
                    logger,
                ) {
                    Ok(HouseSyncOutcome::Synced) => counts.synced += 1,
                    Ok(HouseSyncOutcome::NotModified) => counts.not_modified += 1,
                    Err(err) => {
                        counts.failed += 1;
                        first_error.get_or_insert(err);
                    }
                }
            }

            if let Some(err) = first_error {
                logger.error(
                    "sync",
                    "all_houses_partly_failed",
                    trace,
                    elapsed_ms(started),
                    json!({
                        "region": region,
                        "ruleset": ruleset,
                        "house_count": houses.len(),
                        "houses_synced": counts.synced,
                        "houses_failed": counts.failed,
                    }),
                );
                return Err((counts, err));
            }

            logger.info(
                "sync",
                "all_houses_synced",
                trace,
                elapsed_ms(started),
                json!({
                    "region": region,
                    "ruleset": ruleset,
                    "house_count": houses.len(),
                }),
            );
            Ok(counts)
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn sync_one_house(
    client: &PricebookClient,
    layout: &OutputLayout,
    region: &str,
    ruleset: &str,
    faction: &str,
    external_key: &str,
    trace: &TraceContext,
    logger: &Logger,
) -> Result<HouseSyncOutcome, SyncError> {
    let output_dir = layout.root();
    let started = Instant::now();
    let state = match load_etag_state(output_dir) {
        Ok(state) => state,
        Err(err) => {
            logger.error(
                "writer",
                "etag_state_load_failed",
                trace,
                elapsed_ms(started),
                json!({
                    "region": region,
                    "ruleset": ruleset,
                    "faction": faction,
                    "external_key": external_key,
                    "error": err.to_string(),
                }),
            );
            return Err(err.into());
        }
    };
    let saved_etag = saved_etag_for(&state, region, ruleset, faction, external_key);

    let query = PricebookQuery {
        region,
        ruleset,
        faction,
        external_key,
    };

    let fetch = match client.get_pricebook(&query, saved_etag, trace) {
        Ok(res) => res,
        Err(err) => {
            log_api_error(
                logger,
                "sync_failed",
                trace,
                elapsed_ms(started),
                &err,
                json!({
                    "region": region,
                    "ruleset": ruleset,
                    "faction": faction,
                    "external_key": external_key,
                }),
            );
            return Err(SyncError::Api(err));
        }
    };

    match fetch {
        PricebookFetch::NotModified { etag } => {
            logger.info(
                "sync",
                "not_modified",
                trace,
                elapsed_ms(started),
                json!({
                    "region": region,
                    "ruleset": ruleset,
                    "faction": faction,
                    "external_key": external_key,
                    "etag": etag,
                }),
            );
            Ok(HouseSyncOutcome::NotModified)
        }
        PricebookFetch::Modified {
            raw_json,
            parsed,
            etag,
        } => {
            // With no external_key requested, the house the server resolved names the output files.
            let resolved_key = if external_key.is_empty() {
                parsed.series.external_key.as_str()
            } else {
                external_key
            };
            let written = match write_pricebook_outputs(
                layout,
                SeriesOutputTarget {
                    region,
                    ruleset,
                    faction,
                    external_key: resolved_key,
                },
                &raw_json,
                &parsed,
                etag.as_deref(),
                logger,
                trace,
            ) {
                Ok(written) => written,
                Err(err) => {
                    logger.error(
                        "writer",
                        "pricebook_write_failed",
                        trace,
                        elapsed_ms(started),
                        json!({
                            "region": region,
                            "ruleset": ruleset,
                            "faction": faction,
                            "external_key": resolved_key,
                            "error": err.to_string(),
                        }),
                    );
                    return Err(err.into());
                }
            };
            logger.info(
                "sync",
                "pricebook_synced",
                trace,
                elapsed_ms(started),
                json!({
                    "region": region,
                    "ruleset": ruleset,
                    "faction": faction,
                    "external_key": external_key,
                    "as_of_date": parsed.as_of_date,
                    "etag": etag,
                    "bytes": written.bytes,
                    "item_count": written.item_count,
                    "json_path": written.json_path.display().to_string(),
                    "lua_path": written.lua_path.as_ref().map(|path| path.display().to_string()),
                }),
            );
            Ok(HouseSyncOutcome::Synced)
        }
    }
}

/// The ETag saved for a series. With no external_key the series is found by region, ruleset and faction.
fn saved_etag_for<'a>(
    state: &'a EtagStateFile,
    region: &str,
    ruleset: &str,
    faction: &str,
    external_key: &str,
) -> Option<&'a str> {
    let entry = if external_key.is_empty() {
        let prefix = format!("{region}/{ruleset}/{faction}/");
        state
            .series
            .iter()
            .find(|(key, _)| key.starts_with(&prefix))
            .map(|(_, entry)| entry)
    } else {
        state
            .series
            .get(&series_state_key(region, ruleset, faction, external_key))
    };
    entry
        .map(|entry| entry.etag.as_str())
        .filter(|etag| !etag.is_empty())
}

fn log_api_error(
    logger: &Logger,
    message: &str,
    trace: &TraceContext,
    duration_ms: u64,
    err: &ApiError,
    mut context: serde_json::Value,
) {
    if let Some(map) = context.as_object_mut() {
        map.insert("error".to_owned(), json!(err.to_string()));
        if let Some(status) = err.status_code() {
            map.insert("status".to_owned(), json!(status));
        }
        if let Some(code) = err.error_code() {
            map.insert("error_code".to_owned(), json!(code));
        }
    }
    logger.error("api", message, trace, duration_ms, context);
}

fn elapsed_ms(started: Instant) -> u64 {
    u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX)
}

/// Syncs `/v1/exports/extras` into `pricebook_extras.lua` using `.etag-state.json`.
/// Never fails the surrounding pricebook pass: any error is logged as a structured `warn`.
pub fn sync_extras(
    client: &PricebookClient,
    layout: &OutputLayout,
    trace: &TraceContext,
    logger: &Logger,
) {
    let output_dir = layout.root();
    if let Err(err) = ensure_extras_stub(layout, logger, trace) {
        logger.warn(
            "writer",
            "extras_stub_write_failed",
            trace,
            0,
            json!({ "error": err.to_string() }),
        );
    }

    let saved_etag = match load_etag_state(output_dir) {
        Ok(state) => state.extras_etag.filter(|s| !s.trim().is_empty()),
        Err(err) => {
            logger.warn(
                "writer",
                "extras_state_read_failed",
                trace,
                0,
                json!({ "error": err.to_string() }),
            );
            None
        }
    };

    let span = trace.child_span();
    let started = Instant::now();
    match client.get_extras(saved_etag.as_deref(), &span) {
        Ok(ExtrasFetch::NotAvailable) => {
            logger.info(
                "sync",
                "extras_not_available",
                &span,
                elapsed_ms(started),
                json!({ "status": 404 }),
            );
        }
        Ok(ExtrasFetch::NotModified { etag }) => {
            logger.info(
                "sync",
                "extras_not_modified",
                &span,
                elapsed_ms(started),
                json!({ "etag": etag }),
            );
        }
        Ok(ExtrasFetch::Modified { parsed, etag, .. }) => {
            match write_extras_lua(layout, &parsed, etag.as_deref(), logger, trace) {
                Ok(written) => {
                    logger.info(
                        "sync",
                        "extras_synced",
                        &span,
                        elapsed_ms(started),
                        json!({
                            "datasets": parsed.datasets.len(),
                            "written": written,
                            "etag": etag,
                        }),
                    );
                }
                Err(err) => {
                    logger.warn(
                        "writer",
                        "extras_write_failed",
                        &span,
                        elapsed_ms(started),
                        json!({ "error": err.to_string() }),
                    );
                }
            }
        }
        Err(err) => {
            let mut ctx = json!({ "error": err.to_string() });
            if let Some(map) = ctx.as_object_mut() {
                if let Some(status) = err.status_code() {
                    map.insert("status".to_owned(), json!(status));
                }
                if let Some(code) = err.error_code() {
                    map.insert("error_code".to_owned(), json!(code));
                }
            }
            logger.warn(
                "sync",
                "extras_sync_failed",
                &span,
                elapsed_ms(started),
                ctx,
            );
        }
    }
}

/// Syncs the three houses of the region and ruleset (`horde`, `alliance`, `neutral`) into `pricebook_houses.lua`.
/// Each house is the server's single house of its faction, fetched without an external key. A house with no data
/// is left out of the file; a house that fails for another reason keeps its last cached copy. Never fails the
/// surrounding pass: every problem is a structured log entry.
#[allow(clippy::too_many_arguments)]
pub fn sync_houses(
    client: &PricebookClient,
    layout: &OutputLayout,
    region: &str,
    ruleset: &str,
    active_faction: Option<&str>,
    houses_choice: HouseChoice,
    trace: &TraceContext,
    logger: &Logger,
) {
    let output_dir = layout.root();
    let started = Instant::now();
    let mut state = match load_etag_state(output_dir) {
        Ok(state) => state,
        Err(err) => {
            logger.warn(
                "writer",
                "houses_state_read_failed",
                trace,
                elapsed_ms(started),
                json!({ "error": err.to_string() }),
            );
            return;
        }
    };
    let etags_before = state.houses_etags.clone();

    let mut houses: BTreeMap<String, HouseEntry> = BTreeMap::new();
    for faction in HOUSE_FACTIONS {
        let span = trace.child_span();
        if let Some(entry) = sync_house(
            client, output_dir, region, ruleset, faction, &mut state, &span, logger,
        ) {
            houses.insert(faction.to_owned(), entry);
        }
    }

    if state.houses_etags != etags_before {
        if let Err(err) = write_etag_state(output_dir, &state, logger, trace) {
            logger.warn(
                "writer",
                "houses_state_write_failed",
                trace,
                elapsed_ms(started),
                json!({ "error": err.to_string() }),
            );
        }
    }

    let listed: Vec<&str> = houses.keys().map(String::as_str).collect();
    let scoped_file = houses_file_name(region, ruleset);
    let scoped = write_houses_lua(output_dir, region, ruleset, &houses, logger, trace);
    // The addon's file follows the scope of the last sync that had houses. An empty scope leaves it as it is.
    let active = if houses.is_empty() {
        Ok(false)
    } else {
        write_active_houses_lua(
            layout,
            region,
            ruleset,
            &houses,
            active_faction,
            houses_choice,
            logger,
            trace,
        )
    };
    match (scoped, active) {
        (Ok(written), Ok(active_written)) => logger.info(
            "sync",
            "houses_written",
            trace,
            elapsed_ms(started),
            json!({
                "region": region,
                "ruleset": ruleset,
                "houses": listed,
                "file": scoped_file,
                "written": written,
                "active_written": active_written,
            }),
        ),
        (Err(err), _) | (_, Err(err)) => logger.warn(
            "writer",
            "houses_write_failed",
            trace,
            elapsed_ms(started),
            json!({ "error": err.to_string() }),
        ),
    }
}

/// What one history step did, per house of the region and ruleset.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct HistoryCounts {
    pub built: usize,
    pub up_to_date: usize,
    pub skipped: usize,
    pub failed: usize,
}

/// Builds the history bundle of each house of the region and ruleset (see [`crate::history_bundle`]) for today's UTC
/// day. Runs after [`sync_houses`], because the item ids come from the houses' cached bodies.
pub fn sync_history(
    client: &PricebookClient,
    output_dir: &Path,
    region: &str,
    ruleset: &str,
    trace: &TraceContext,
    logger: &Logger,
) -> HistoryCounts {
    let day = Utc::now().format("%Y-%m-%d").to_string();
    sync_history_for_day(client, output_dir, region, ruleset, &day, trace, logger)
}

/// The history step for one UTC day `day` (`YYYY-MM-DD`). Every house is rebuilt on every run: the server's history
/// changes with each hourly ingest, so the bundle is published after every pass. A house with any failed batch keeps
/// its previous bundle: a bundle is never partial.
pub fn sync_history_for_day(
    client: &PricebookClient,
    output_dir: &Path,
    region: &str,
    ruleset: &str,
    day: &str,
    trace: &TraceContext,
    logger: &Logger,
) -> HistoryCounts {
    let mut counts = HistoryCounts::default();
    for faction in HOUSE_FACTIONS {
        let span = trace.child_span();
        let started = Instant::now();
        let path = output_dir.join(history_bundle_file_name(region, ruleset, faction));
        // Rebuilt on every run: the server's history changes with each hourly ingest, and the bundle is published
        // after every pass so the app gets the new points. The file bytes only change when the data changes.

        let ids = match read_house_cache(output_dir, region, ruleset, faction) {
            Ok(Some(raw)) => match serde_json::from_slice::<PricebookOut>(&raw) {
                Ok(book) => {
                    let mut ids: Vec<u64> = book
                        .items
                        .data
                        .keys()
                        .filter_map(|id| id.parse::<u64>().ok())
                        .collect();
                    ids.sort_unstable();
                    ids
                }
                Err(err) => {
                    counts.skipped += 1;
                    logger.warn(
                        "history",
                        "history_house_cache_invalid",
                        &span,
                        elapsed_ms(started),
                        json!({ "faction": faction, "error": err.to_string() }),
                    );
                    continue;
                }
            },
            Ok(None) => {
                counts.skipped += 1;
                logger.info(
                    "history",
                    "history_house_not_cached",
                    &span,
                    elapsed_ms(started),
                    json!({ "region": region, "ruleset": ruleset, "faction": faction }),
                );
                continue;
            }
            Err(err) => {
                counts.skipped += 1;
                logger.warn(
                    "history",
                    "history_house_cache_read_failed",
                    &span,
                    elapsed_ms(started),
                    json!({ "faction": faction, "error": err.to_string() }),
                );
                continue;
            }
        };

        let mut answers: Vec<HistoryOut> = Vec::new();
        let mut failed_batches = 0usize;
        let mut house_missing = false;
        for batch in ids.chunks(HISTORY_BATCH_LIMIT) {
            let batch_span = trace.child_span();
            match client.post_history(region, ruleset, faction, batch, &batch_span) {
                Ok(answer) => answers.push(answer),
                Err(ApiError::NotFound { .. }) => {
                    house_missing = true;
                    break;
                }
                Err(err) => {
                    failed_batches += 1;
                    logger.warn(
                        "history",
                        "history_batch_failed",
                        &batch_span,
                        elapsed_ms(started),
                        json!({
                            "faction": faction,
                            "ids": batch.len(),
                            "error": err.to_string(),
                            "status": err.status_code(),
                        }),
                    );
                }
            }
        }
        if house_missing {
            counts.skipped += 1;
            logger.info(
                "history",
                "history_house_not_found",
                &span,
                elapsed_ms(started),
                json!({ "region": region, "ruleset": ruleset, "faction": faction, "status": 404 }),
            );
            continue;
        }
        if failed_batches > 0 {
            counts.failed += 1;
            logger.warn(
                "history",
                "history_bundle_kept_previous",
                &span,
                elapsed_ms(started),
                json!({ "faction": faction, "failed_batches": failed_batches, "ids": ids.len() }),
            );
            continue;
        }
        let Some(bundle) = merge_bundle(day, &answers) else {
            counts.skipped += 1;
            logger.info(
                "history",
                "history_no_answer",
                &span,
                elapsed_ms(started),
                json!({ "faction": faction, "ids": ids.len() }),
            );
            continue;
        };
        let bytes = match render_bundle(&bundle) {
            Ok(bytes) => bytes,
            Err(err) => {
                counts.failed += 1;
                logger.warn(
                    "history",
                    "history_bundle_render_failed",
                    &span,
                    elapsed_ms(started),
                    json!({ "faction": faction, "error": err.to_string() }),
                );
                continue;
            }
        };
        match atomic_write(&path, &bytes, logger, &span) {
            Ok(()) => {
                counts.built += 1;
                logger.info(
                    "history",
                    "history_bundle_written",
                    &span,
                    elapsed_ms(started),
                    json!({
                        "region": region,
                        "ruleset": ruleset,
                        "faction": faction,
                        "built_utc_day": day,
                        "ids": ids.len(),
                        "points": bundle.history.points.len(),
                        "missing": bundle.history.missing.len(),
                        "bytes": bytes.len(),
                        "batches": answers.len(),
                    }),
                );
            }
            Err(err) => {
                counts.failed += 1;
                logger.warn(
                    "writer",
                    "history_bundle_write_failed",
                    &span,
                    elapsed_ms(started),
                    json!({ "faction": faction, "error": err.to_string() }),
                );
            }
        }
    }
    counts
}

/// Fetches one house for `pricebook_houses.lua`. Returns the house, or `None` when it is left out. Updates the
/// house's ETag in `state` and its cached body on disk.
#[allow(clippy::too_many_arguments)]
fn sync_house(
    client: &PricebookClient,
    output_dir: &Path,
    region: &str,
    ruleset: &str,
    faction: &str,
    state: &mut EtagStateFile,
    trace: &TraceContext,
    logger: &Logger,
) -> Option<HouseEntry> {
    let started = Instant::now();
    let key = houses_state_key(region, ruleset, faction);
    let cached = match read_house_cache(output_dir, region, ruleset, faction) {
        Ok(cached) => cached,
        Err(err) => {
            logger.warn(
                "writer",
                "house_cache_read_failed",
                trace,
                elapsed_ms(started),
                json!({ "faction": faction, "error": err.to_string() }),
            );
            None
        }
    };
    // Only a house with a cached body can answer `304`: without one the house is fetched in full.
    let saved_etag = cached
        .as_ref()
        .and_then(|_| state.houses_etags.get(&key))
        .filter(|etag| !etag.trim().is_empty())
        .cloned();

    let query = PricebookQuery {
        region,
        ruleset,
        faction,
        external_key: "",
    };
    let fetch = client.get_pricebook(&query, saved_etag.as_deref(), trace);

    match fetch {
        Ok(PricebookFetch::Modified {
            raw_json,
            parsed,
            etag,
        }) => {
            if parsed.items.data.is_empty() {
                // The server has no data for this house: it is left out, and its cached copy is dropped.
                if let Err(err) = remove_house_cache(output_dir, region, ruleset, faction) {
                    logger.warn(
                        "writer",
                        "house_cache_remove_failed",
                        trace,
                        elapsed_ms(started),
                        json!({ "faction": faction, "error": err.to_string() }),
                    );
                }
                set_house_etag(state, &key, None);
                logger.info(
                    "sync",
                    "house_no_data",
                    trace,
                    elapsed_ms(started),
                    json!({
                        "faction": faction,
                        "external_key": parsed.series.external_key,
                    }),
                );
                return None;
            }
            match write_house_cache(
                output_dir, region, ruleset, faction, &raw_json, logger, trace,
            ) {
                Ok(()) => set_house_etag(state, &key, etag.as_deref()),
                Err(err) => {
                    // Without the body on disk the ETag must not be kept: the next pass fetches the house in full.
                    set_house_etag(state, &key, None);
                    logger.warn(
                        "writer",
                        "house_cache_write_failed",
                        trace,
                        elapsed_ms(started),
                        json!({ "faction": faction, "error": err.to_string() }),
                    );
                }
            }
            logger.info(
                "sync",
                "house_synced",
                trace,
                elapsed_ms(started),
                json!({
                    "faction": faction,
                    "external_key": parsed.series.external_key,
                    "as_of_date": parsed.as_of_date,
                    "item_count": parsed.items.data.len(),
                    "bytes": raw_json.len(),
                    "etag": etag,
                }),
            );
            Some(HouseEntry::from_pricebook(&parsed))
        }
        Ok(PricebookFetch::NotModified { etag }) => {
            let Some(raw) = cached else {
                set_house_etag(state, &key, None);
                logger.warn(
                    "sync",
                    "house_cache_missing",
                    trace,
                    elapsed_ms(started),
                    json!({ "faction": faction }),
                );
                return None;
            };
            set_house_etag(state, &key, etag.as_deref().or(saved_etag.as_deref()));
            match serde_json::from_slice::<PricebookOut>(&raw) {
                Ok(book) => {
                    logger.info(
                        "sync",
                        "house_not_modified",
                        trace,
                        elapsed_ms(started),
                        json!({ "faction": faction, "external_key": book.series.external_key }),
                    );
                    Some(HouseEntry::from_pricebook(&book))
                }
                Err(err) => {
                    set_house_etag(state, &key, None);
                    logger.warn(
                        "writer",
                        "house_cache_invalid",
                        trace,
                        elapsed_ms(started),
                        json!({ "faction": faction, "error": err.to_string() }),
                    );
                    None
                }
            }
        }
        Err(ApiError::NotFound { .. }) => {
            // The server has no house of this faction: it is left out, as is its cached copy.
            if let Err(err) = remove_house_cache(output_dir, region, ruleset, faction) {
                logger.warn(
                    "writer",
                    "house_cache_remove_failed",
                    trace,
                    elapsed_ms(started),
                    json!({ "faction": faction, "error": err.to_string() }),
                );
            }
            set_house_etag(state, &key, None);
            logger.info(
                "sync",
                "house_not_found",
                trace,
                elapsed_ms(started),
                json!({ "faction": faction, "status": 404 }),
            );
            None
        }
        Err(err) => {
            // Any other failure keeps the last copy the house had, so one outage does not drop it from the file.
            logger.warn(
                "sync",
                "house_sync_failed",
                trace,
                elapsed_ms(started),
                json!({
                    "faction": faction,
                    "error": err.to_string(),
                    "status": err.status_code(),
                    "error_code": err.error_code(),
                    "kept_cached": cached.is_some(),
                }),
            );
            let raw = cached?;
            match serde_json::from_slice::<PricebookOut>(&raw) {
                Ok(book) => Some(HouseEntry::from_pricebook(&book)),
                Err(err) => {
                    logger.warn(
                        "sync",
                        "house_cache_unreadable",
                        trace,
                        elapsed_ms(started),
                        json!({ "faction": faction, "error": err.to_string() }),
                    );
                    None
                }
            }
        }
    }
}

/// Stores a house's ETag, or forgets it when there is none.
fn set_house_etag(state: &mut EtagStateFile, key: &str, etag: Option<&str>) {
    match etag.map(str::trim).filter(|etag| !etag.is_empty()) {
        Some(etag) => {
            state.houses_etags.insert(key.to_owned(), etag.to_owned());
        }
        None => {
            state.houses_etags.remove(key);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::writer::EtagEntry;
    use std::collections::BTreeMap;

    fn state_with(key: &str, etag: &str) -> EtagStateFile {
        let mut series = BTreeMap::new();
        series.insert(
            key.to_owned(),
            EtagEntry {
                etag: etag.to_owned(),
                as_of_date: None,
                synced_at_utc: "2026-12-02T10:00:00Z".to_owned(),
                bytes: 1,
                item_count: 1,
            },
        );
        EtagStateFile {
            version: 1,
            series,
            extras_etag: None,
            houses_etags: BTreeMap::new(),
            addon_format: ADDON_LUA_FORMAT,
        }
    }

    #[test]
    fn empty_external_key_finds_the_series_by_region_ruleset_and_faction() {
        let state = state_with("us/normal/horde/blizzard:2:114", "\"abc\"");
        assert_eq!(
            saved_etag_for(&state, "us", "normal", "horde", ""),
            Some("\"abc\"")
        );
        assert_eq!(saved_etag_for(&state, "us", "normal", "alliance", ""), None);
    }

    #[test]
    fn explicit_external_key_matches_only_its_own_entry() {
        let state = state_with("us/normal/horde/blizzard:2:114", "\"abc\"");
        assert_eq!(
            saved_etag_for(&state, "us", "normal", "horde", "blizzard:2:114"),
            Some("\"abc\"")
        );
        assert_eq!(
            saved_etag_for(&state, "us", "normal", "horde", "forever_ah:5"),
            None
        );
    }
}
