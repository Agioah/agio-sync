//! The history pass: which items to fetch, fetching them in batches, the cache, and `pricebook_history.lua`.
//! The planning functions are pure and tested; [`run`] ties them to the device session and the files.

use crate::commands::current_state;
use crate::history_cache::{day_index_of, utc_day, HistoryCache, CACHE_FILENAME};
use crate::history_wanted::{merge, read_wanted_file, Reason, WantedList, WantedRead};
use crate::luatable::{read_local_table, LuaKey, LuaTable, LuaValue};
use crate::price_download;
use crate::wow;
use crate::AppState;
use agio_sync_core::api::{
    ApiError, HistoryOut, PricebookClient, PricebookOut, HISTORY_BATCH_LIMIT,
};
use agio_sync_core::compact::{expand_text, TableKind};
use agio_sync_core::config::SecretToken;
use agio_sync_core::download_choice::{HistoryItems, HistoryRange};
use agio_sync_core::history_bundle::{parse_bundle, HistoryBundle};
use agio_sync_core::layout::{AddonFile, OutputLayout};
use agio_sync_core::logging::{Logger, TraceContext};
use agio_sync_core::writer::{
    load_etag_state, output_stem, safe_key, write_history_lua, HistoryPolicy, HistorySeries,
};
use chrono::Utc;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::time::Instant;
use tauri::{AppHandle, Manager};

/// The house key of the cache and of the logs: `region/ruleset/faction`.
pub fn house_key(region: &str, ruleset: &str, faction: &str) -> String {
    format!("{region}/{ruleset}/{faction}")
}

fn series_matches_table(series: &LuaTable, region: &str, ruleset: &str, faction: &str) -> bool {
    series.get("region").and_then(LuaValue::as_str) == Some(region)
        && series.get("ruleset").and_then(LuaValue::as_str) == Some(ruleset)
        && series.get("faction").and_then(LuaValue::as_str) == Some(faction)
}

fn pricebook_ids_from_json(
    path: &Path,
    region: &str,
    ruleset: &str,
    faction: &str,
    check_series: bool,
) -> Result<Option<BTreeSet<u64>>, String> {
    let raw = match std::fs::read(path) {
        Ok(raw) => raw,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(err.to_string()),
    };
    let book: PricebookOut = serde_json::from_slice(&raw).map_err(|e| e.to_string())?;
    if check_series
        && (book.series.region != region
            || book.series.ruleset != ruleset
            || book.series.faction != faction)
    {
        return Ok(None);
    }
    Ok(Some(
        book.items
            .data
            .keys()
            .filter_map(|id| id.parse::<u64>().ok())
            .collect(),
    ))
}

fn pricebook_ids_from_lua(
    path: &Path,
    region: &str,
    ruleset: &str,
    faction: &str,
) -> Result<Option<BTreeSet<u64>>, String> {
    let raw = match std::fs::read_to_string(path) {
        Ok(raw) => raw,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(err.to_string()),
    };
    let raw = expand_text(&raw, TableKind::Prices).map_err(|e| e.to_string())?;
    let Some(book) =
        read_local_table(&raw, "book", Some(&["series", "items"])).map_err(|e| e.to_string())?
    else {
        return Ok(None);
    };
    let Some(series) = book.get("series").and_then(LuaValue::as_table) else {
        return Ok(None);
    };
    if !series_matches_table(series, region, ruleset, faction) {
        return Ok(None);
    }
    let Some(data) = book
        .get("items")
        .and_then(LuaValue::as_table)
        .and_then(|items| items.get("data"))
        .and_then(LuaValue::as_table)
    else {
        return Ok(None);
    };
    let ids = data
        .entries
        .keys()
        .filter_map(|key| match key {
            LuaKey::Int(id) if *id > 0 => Some(*id as u64),
            LuaKey::Str(s) => s.parse::<u64>().ok(),
            _ => None,
        })
        .collect();
    Ok(Some(ids))
}

fn matching_stem_files(out_dir: &Path, stem_prefix: &str, ext: &str) -> Vec<PathBuf> {
    let Ok(entries) = std::fs::read_dir(out_dir) else {
        return Vec::new();
    };
    let mut matches: Vec<PathBuf> = entries
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| {
            path.is_file()
                && path
                    .file_name()
                    .and_then(|name| name.to_str())
                    .is_some_and(|name| name.starts_with(stem_prefix) && name.ends_with(ext))
        })
        .collect();
    matches.sort();
    matches
}

/// Item ids of this house's price book. Checks `.etag-state.json` first, then falls back to matching
/// `pricebook_<region>_<ruleset>_<faction>_*.json` / `.lua` files and `pricebook_active.lua` (for when
/// an addon update wiped `.etag-state.json` or `.json` while keeping the `.lua` data files).
pub fn pricebook_item_ids(
    layout: &OutputLayout,
    region: &str,
    ruleset: &str,
    faction: &str,
) -> Result<BTreeSet<u64>, String> {
    let out_dir = layout.root();
    let mut last_error: Option<String> = None;

    match load_etag_state(out_dir) {
        Ok(state) => {
            let prefix = format!("{region}/{ruleset}/{faction}/");
            for key in state.series.keys() {
                let Some(external_key) = key.strip_prefix(&prefix) else {
                    continue;
                };
                let stem = output_stem(region, ruleset, faction, external_key);
                match pricebook_ids_from_json(
                    &out_dir.join(format!("{stem}.json")),
                    region,
                    ruleset,
                    faction,
                    false,
                ) {
                    Ok(Some(ids)) if !ids.is_empty() => return Ok(ids),
                    Ok(_) => {}
                    Err(err) => last_error = Some(err),
                }
                match pricebook_ids_from_lua(
                    &out_dir.join(format!("{stem}.lua")),
                    region,
                    ruleset,
                    faction,
                ) {
                    Ok(Some(ids)) if !ids.is_empty() => return Ok(ids),
                    Ok(_) => {}
                    Err(err) => last_error = Some(err),
                }
            }
        }
        Err(err) => last_error = Some(err.to_string()),
    }

    let stem_prefix = format!(
        "pricebook_{}_{}_{}_",
        safe_key(region),
        safe_key(ruleset),
        safe_key(faction)
    );

    for path in matching_stem_files(out_dir, &stem_prefix, ".json") {
        match pricebook_ids_from_json(&path, region, ruleset, faction, true) {
            Ok(Some(ids)) if !ids.is_empty() => return Ok(ids),
            Ok(_) => {}
            Err(err) => last_error = Some(err),
        }
    }

    for path in matching_stem_files(out_dir, &stem_prefix, ".lua") {
        match pricebook_ids_from_lua(&path, region, ruleset, faction) {
            Ok(Some(ids)) if !ids.is_empty() => return Ok(ids),
            Ok(_) => {}
            Err(err) => last_error = Some(err),
        }
    }

    match pricebook_ids_from_lua(&layout.path(AddonFile::Active), region, ruleset, faction) {
        Ok(Some(ids)) if !ids.is_empty() => return Ok(ids),
        Ok(_) => {}
        Err(err) => last_error = Some(err),
    }

    if let Some(err) = last_error {
        return Err(err);
    }
    Ok(BTreeSet::new())
}

/// Reads the existing `pricebook_history.lua` items if it belongs to `(region, ruleset, faction)`.
/// Returns empty when missing, stub-only, or written for a different house.
pub fn read_existing_history_items(
    layout: &OutputLayout,
    region: &str,
    ruleset: &str,
    faction: &str,
) -> Result<BTreeMap<u64, String>, String> {
    let raw = match std::fs::read_to_string(layout.path(AddonFile::History)) {
        Ok(raw) => raw,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(BTreeMap::new()),
        Err(err) => return Err(err.to_string()),
    };
    if raw.trim().is_empty() {
        return Ok(BTreeMap::new());
    }
    let raw = expand_text(&raw, TableKind::History).map_err(|e| e.to_string())?;
    let Some(history) =
        read_local_table(&raw, "history", Some(&["series", "items"])).map_err(|e| e.to_string())?
    else {
        return Err("missing history table".to_owned());
    };
    if let Some(series) = history.get("series").and_then(LuaValue::as_table) {
        if !series_matches_table(series, region, ruleset, faction) {
            return Ok(BTreeMap::new());
        }
    }
    let Some(items) = history.get("items").and_then(LuaValue::as_table) else {
        return Ok(BTreeMap::new());
    };
    let mut out = BTreeMap::new();
    for (key, value) in &items.entries {
        let Some(packed) = value.as_str() else {
            continue;
        };
        let id = match key {
            LuaKey::Int(id) if *id > 0 => *id as u64,
            LuaKey::Str(s) => match s.parse::<u64>() {
                Ok(id) => id,
                Err(_) => continue,
            },
            _ => continue,
        };
        out.insert(id, packed.to_owned());
    }
    Ok(out)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HistoryWritePlan {
    Write(BTreeMap<u64, String>),
    PreserveExisting { reason: &'static str },
}

/// Defensive guard for the all-items choice (`historyItems = "all"`): when the pricebook is empty, never overwrite or shrink
/// `pricebook_history.lua` down to `wanted` only; preserve existing disk items (and previously written
/// cached items) or skip writing if the existing file could not be read.
pub fn guard_all_items_write(
    all_items: bool,
    pricebook_empty: bool,
    desired: BTreeMap<u64, String>,
    existing_disk: Result<BTreeMap<u64, String>, String>,
    cache: &HistoryCache,
) -> HistoryWritePlan {
    if !all_items || !pricebook_empty {
        return HistoryWritePlan::Write(desired);
    }
    let Ok(existing) = existing_disk else {
        return HistoryWritePlan::PreserveExisting {
            reason: "existing_history_unreadable",
        };
    };
    let mut preserved = existing;
    for id in &cache.written {
        if !preserved.contains_key(id) {
            if let Some(entry) = cache.items.get(id) {
                preserved.insert(*id, entry.packed.clone());
            }
        }
    }
    if preserved.is_empty() {
        return HistoryWritePlan::Write(desired);
    }
    preserved.extend(desired);
    HistoryWritePlan::Write(preserved)
}

/// The items this pass keeps in the file: the wanted ones, and with "all items" every price book item.
pub fn scope(
    wanted: &BTreeMap<u64, Reason>,
    pricebook: &BTreeSet<u64>,
    all_items: bool,
) -> BTreeSet<u64> {
    let mut out: BTreeSet<u64> = wanted.keys().copied().collect();
    if all_items {
        out.extend(pricebook.iter().copied());
    }
    out
}

/// What to fetch: every item of the scope on every pass. The pass runs after each sync (every 30
/// minutes) and the server's history changes with its hourly ingest, so a cached entry is refreshed
/// on the next pass.
pub fn plan_fetch(scope: &BTreeSet<u64>, _cache: &HistoryCache, _today: i64) -> Vec<u64> {
    scope.iter().copied().collect()
}

/// The lines of `pricebook_history.lua`: scope items that have a cache entry.
pub fn desired(scope: &BTreeSet<u64>, cache: &HistoryCache) -> BTreeMap<u64, String> {
    scope
        .iter()
        .filter_map(|id| cache.items.get(id).map(|entry| (*id, entry.packed.clone())))
        .collect()
}

/// Ids in the new file that the previous file did not have (a refresh adds none).
pub fn added_ids(desired: &BTreeMap<u64, String>, previously_written: &[u64]) -> Vec<u64> {
    let before: BTreeSet<u64> = previously_written.iter().copied().collect();
    desired
        .keys()
        .copied()
        .filter(|id| !before.contains(id))
        .collect()
}

pub fn batches(ids: &[u64]) -> Vec<Vec<u64>> {
    ids.chunks(HISTORY_BATCH_LIMIT)
        .map(<[u64]>::to_vec)
        .collect()
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct FetchSummary {
    pub requested: usize,
    pub received: usize,
    pub failed_batches: usize,
}

/// Fetches the ids in batches through `fetch` and stores the answers. A failed batch keeps its old entries and the
/// other batches still run. A point is stored only for an id that was asked for in that batch.
pub fn apply_batches(
    cache: &mut HistoryCache,
    ids: &[u64],
    today: i64,
    mut fetch: impl FnMut(&[u64]) -> Result<HistoryOut, ApiError>,
    mut on_error: impl FnMut(&ApiError),
) -> FetchSummary {
    let mut summary = FetchSummary {
        requested: ids.len(),
        ..FetchSummary::default()
    };
    for batch in batches(ids) {
        match fetch(&batch) {
            Ok(answer) => {
                if answer.as_of_date.is_some() {
                    cache.as_of_date = answer.as_of_date.clone();
                }
                for (key, packed) in &answer.points {
                    let Ok(id) = key.parse::<u64>() else {
                        continue;
                    };
                    if batch.contains(&id) {
                        cache.put(id, packed.clone(), today);
                        summary.received += 1;
                    }
                }
            }
            Err(err) => {
                summary.failed_batches += 1;
                on_error(&err);
            }
        }
    }
    summary
}

/// What one run did, for the caller (the toast decision) and the log.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RunReport {
    pub added: usize,
    pub file_written: bool,
    pub fetch: FetchSummary,
    pub written_items: usize,
    /// Items were added to the file while WoW runs: tell the player to `/reload`.
    pub notify_history: bool,
}

/// Runs one history pass for the house of the app. Serialized: a second call waits for the first.
/// Never fails loudly: every problem is logged, and the cache and the file stay as they were.
pub fn run(app: &AppHandle, trigger: &'static str) -> Option<RunReport> {
    // A guest's history bundle is a fetch of its own: a guest downloads it only after a pass that synced new prices,
    // inside that pass's fetch window (see `background::finish`).
    if trigger != "after_sync" && crate::activation::read_guest_flag(app) {
        return None;
    }
    let state = app.state::<AppState>();
    let _guard = match state.history_lock.lock() {
        Ok(guard) => guard,
        Err(_) => {
            state.logger.error(
                "history",
                "history_lock_poisoned",
                &TraceContext::new(),
                0,
                serde_json::json!({ "trigger": trigger }),
            );
            return None;
        }
    };
    let logger: &Logger = &state.logger;
    let trace = TraceContext::new();
    let started = Instant::now();
    logger.info(
        "history",
        "history_pass_started",
        &trace,
        0,
        serde_json::json!({ "trigger": trigger }),
    );

    let report = match pass(app, logger, &state, &trace) {
        Ok(report) => Some(report),
        Err(reason) => {
            logger.warn(
                "history",
                "history_pass_skipped",
                &trace,
                0,
                serde_json::json!({ "reason": reason }),
            );
            None
        }
    };
    let duration_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
    if let Some(r) = &report {
        if r.notify_history {
            match crate::commands::read_settings(app) {
                Ok(settings) => {
                    crate::notify::show(app, &settings, crate::notify::Kind::History);
                }
                Err(err) => logger.warn(
                    "history",
                    "history_notice_skipped",
                    &trace,
                    0,
                    serde_json::json!({ "error": err }),
                ),
            }
        }
    }
    match &report {
        Some(r) => logger.info(
            "history",
            "history_pass_done",
            &trace,
            duration_ms,
            serde_json::json!({
                "trigger": trigger,
                "requested": r.fetch.requested,
                "received": r.fetch.received,
                "failed_batches": r.fetch.failed_batches,
                "written_items": r.written_items,
                "file_written": r.file_written,
                "added": r.added,
            }),
        ),
        None => logger.info(
            "history",
            "history_pass_ended",
            &trace,
            duration_ms,
            serde_json::json!({ "trigger": trigger }),
        ),
    }
    report
}

fn pass(
    app: &AppHandle,
    logger: &Logger,
    state: &AppState,
    trace: &TraceContext,
) -> Result<RunReport, &'static str> {
    let (_, auth, addon) = current_state(app, logger).map_err(|_| "settings_unreadable")?;
    let selection = auth.selection().ok_or("house_not_ready")?;
    let out_dir = addon.dir.ok_or("addon_folder_not_found")?;
    // The layout is decided once per pass, like the sync pass does.
    let layout = OutputLayout::detect(&out_dir);
    ensure_stub(&layout, logger, trace);
    let forever = crate::detect::forever_dir_of(&out_dir).ok_or("addon_folder_not_recognized")?;
    let data = crate::paths::local_dir(app).map_err(|_| "data_dir_unavailable")?;

    let mut last_good = state.wanted.lock().map_err(|_| "wanted_lock_poisoned")?;
    let (wanted, wanted_accounts) = read_all_wanted(&forever, &mut last_good, logger, trace);
    drop(last_good);
    let pricebook = pricebook_item_ids(
        &layout,
        &selection.region,
        &selection.ruleset,
        &selection.faction,
    )
    .unwrap_or_else(|err| {
        logger.warn(
            "history",
            "pricebook_ids_unreadable",
            trace,
            0,
            serde_json::json!({ "error": err }),
        );
        BTreeSet::new()
    });
    let house = house_key(&selection.region, &selection.ruleset, &selection.faction);
    let cache_path = data.join(CACHE_FILENAME);
    let mut cache = HistoryCache::load(&cache_path).unwrap_or_else(|err| {
        logger.warn(
            "history",
            "cache_unreadable",
            trace,
            0,
            serde_json::json!({ "error": err }),
        );
        HistoryCache::default()
    });
    cache.switch_house(&house);

    // The choice the player made in the addon (range and items). The range `none` has no items at all.
    let choice = price_download::for_pass(state, Some(forever.as_path()), trace, "history");
    let all_items = choice.items == HistoryItems::All;
    let no_history = choice.range == HistoryRange::NoHistory;
    let scope = if no_history {
        BTreeSet::new()
    } else {
        scope(&wanted, &pricebook, all_items)
    };
    let today = utc_day(Utc::now());
    let ids = plan_fetch(&scope, &cache, today);
    logger.info(
        "history",
        "history_plan",
        trace,
        0,
        serde_json::json!({
            "wanted": wanted.len(),
            "accounts_with_list": wanted_accounts,
            "history_range": choice.range.code(),
            "all_items": all_items,
            "pricebook_items": pricebook.len(),
            "to_fetch": ids.len(),
        }),
    );

    // Bridge mode: the house's bundle is the source, no `POST /v1/exports/history`. Otherwise the device path.
    // Range `none` fetches nothing.
    let fetch = if no_history {
        FetchSummary::default()
    } else if let Some((token, machine_id)) = crate::activation::bridge_credentials(app) {
        import_bridge_history(
            app,
            trace,
            &data,
            (&selection.region, &selection.ruleset, &selection.faction),
            (&token, &machine_id),
            &scope,
            &mut cache,
        )
    } else if ids.is_empty() {
        FetchSummary::default()
    } else {
        match state.device.as_ref() {
            Err(message) => {
                logger.warn(
                    "history",
                    "history_device_unavailable",
                    trace,
                    0,
                    serde_json::json!({ "error": message }),
                );
                FetchSummary {
                    requested: ids.len(),
                    received: 0,
                    failed_batches: batches(&ids).len(),
                }
            }
            Ok(device) => {
                let base = crate::endpoint::server_url().map_err(|_| "endpoint_invalid")?;
                let mut on_error = |err: &ApiError| {
                    logger.error(
                        "history",
                        "history_batch_failed",
                        trace,
                        0,
                        serde_json::json!({ "error": err.to_string() }),
                    );
                };
                apply_batches(
                    &mut cache,
                    &ids,
                    today,
                    |batch| {
                        device.with_token(trace, |token| {
                            let secret = SecretToken::new(token.to_owned()).map_err(|_| {
                                ApiError::InvalidResponse("empty device token".to_owned())
                            })?;
                            let client = PricebookClient::new(base.clone(), secret)?;
                            client.post_history(
                                &selection.region,
                                &selection.ruleset,
                                &selection.faction,
                                batch,
                                trace,
                            )
                        })
                    },
                    &mut on_error,
                )
            }
        }
    };

    let desired = desired(&scope, &cache);
    let series = HistorySeries {
        region: &selection.region,
        ruleset: &selection.ruleset,
        faction: &selection.faction,
    };
    // Range `none` always writes the empty stub, even when the guard would keep the items already on disk.
    let plan = if all_items && pricebook.is_empty() && !no_history {
        let existing_disk = read_existing_history_items(
            &layout,
            &selection.region,
            &selection.ruleset,
            &selection.faction,
        );
        let existing_count = existing_disk.as_ref().map_or(0, BTreeMap::len);
        logger.warn(
            "history",
            "history_pricebook_empty_all_items",
            trace,
            0,
            serde_json::json!({
                "region": selection.region,
                "ruleset": selection.ruleset,
                "faction": selection.faction,
                "house": house,
                "wanted": wanted.len(),
                "desired_wanted": desired.len(),
                "existing_items": existing_count,
                "existing_readable": existing_disk.is_ok(),
                "previously_written": cache.written.len(),
            }),
        );
        guard_all_items_write(
            all_items,
            pricebook.is_empty(),
            desired,
            existing_disk,
            &cache,
        )
    } else {
        HistoryWritePlan::Write(desired)
    };

    let (added, file_written, written_items) = match plan {
        HistoryWritePlan::PreserveExisting { reason } => {
            logger.warn(
                "history",
                "history_write_skipped_preserve_existing",
                trace,
                0,
                serde_json::json!({
                    "region": selection.region,
                    "ruleset": selection.ruleset,
                    "faction": selection.faction,
                    "house": house,
                    "reason": reason,
                    "previously_written": cache.written.len(),
                }),
            );
            cache.save(&cache_path).map_err(|_| "cache_write_failed")?;
            (0, false, cache.written.len())
        }
        HistoryWritePlan::Write(items_to_write) => {
            let added = added_ids(&items_to_write, &cache.written).len();
            let file_written = write_history_lua(
                &layout,
                Some(series),
                cache.as_of_date.as_deref(),
                HistoryPolicy {
                    range: choice.range,
                    all_items,
                },
                &items_to_write,
                logger,
                trace,
            )
            .map_err(|_| "history_file_write_failed")?;
            layout.remove_legacy_copies(logger, trace);
            let count = items_to_write.len();
            cache.written = items_to_write.keys().copied().collect();
            cache.save(&cache_path).map_err(|_| "cache_write_failed")?;
            (added, file_written, count)
        }
    };

    // The toast only when the file gained items and WoW is open, so the player can act on "/reload" now.
    let wow = match wow::wow_running(&forever) {
        Ok(running) => running,
        Err(err) => {
            logger.warn(
                "history",
                "wow_check_failed",
                trace,
                0,
                serde_json::json!({ "error": err }),
            );
            false
        }
    };
    Ok(RunReport {
        added,
        file_written,
        fetch,
        written_items,
        notify_history: should_notify_history(added, file_written, wow),
    })
}

/// Whether a bundle is the house the app asks for. A bundle of another house is never imported.
pub fn bundle_is_for_house(
    bundle: &HistoryBundle,
    region: &str,
    ruleset: &str,
    faction: &str,
) -> bool {
    bundle.history.series.region == region
        && bundle.history.series.ruleset == ruleset
        && bundle.history.series.faction == faction
}

/// Stores the scope items that the bundle holds in the cache, stamped with the bundle's day. Returns how many.
/// Items outside the scope are not stored: the cache keeps only what the file needs.
pub fn bundle_into_cache(
    cache: &mut HistoryCache,
    scope: &BTreeSet<u64>,
    bundle: &HistoryBundle,
    day: i64,
) -> usize {
    cache.as_of_date = bundle.history.as_of_date.clone();
    let mut stored = 0;
    for id in scope {
        if let Some(packed) = bundle.history.points.get(&id.to_string()) {
            cache.put(*id, packed.clone(), day);
            stored += 1;
        }
    }
    stored
}

/// Bridge mode of the history pass. Downloads the house's bundle when its content changed (the bridge checks the
/// checksum), then keeps the scope items it holds. Never fails the pass: each problem is logged and the cache stays as
/// it was, with the failure counted as a failed batch.
#[allow(clippy::too_many_arguments)]
fn import_bridge_history(
    app: &AppHandle,
    trace: &TraceContext,
    data_dir: &Path,
    house: (&str, &str, &str),
    credentials: (&str, &str),
    scope: &BTreeSet<u64>,
    cache: &mut HistoryCache,
) -> FetchSummary {
    let state = app.state::<AppState>();
    let logger = &state.logger;
    let (region, ruleset, faction) = house;
    let (token, machine_id) = credentials;
    let mut summary = FetchSummary {
        requested: scope.len(),
        ..FetchSummary::default()
    };
    let started = Instant::now();
    let elapsed = || u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
    let failed = |summary: &mut FetchSummary| summary.failed_batches = 1;

    let base = match crate::endpoint::server_url() {
        Ok(base) => base,
        Err(err) => {
            logger.warn(
                "history",
                "endpoint_invalid",
                trace,
                elapsed(),
                serde_json::json!({ "error": err.to_string() }),
            );
            failed(&mut summary);
            return summary;
        }
    };
    let synced = crate::update::bridge_client(base, logger).and_then(|client| {
        client.sync_history_bundle_to_dir(token, machine_id, data_dir, region, ruleset, faction)
    });
    let synced = synced.map(|report| {
        crate::update::on_manifest_release(app, report.app.as_ref());
        report.bundle
    });
    let sync = match synced {
        Ok(Some(sync)) => sync,
        Ok(None) => {
            logger.info(
                "history",
                "history_bundle_not_published",
                trace,
                elapsed(),
                serde_json::json!({ "region": region, "ruleset": ruleset, "faction": faction }),
            );
            return summary;
        }
        Err(err) => {
            if let ApiError::UpdateRequired { latest_version } = &err {
                crate::update::on_update_required(app, latest_version);
            }
            logger.error(
                "history",
                "history_download_failed",
                trace,
                elapsed(),
                serde_json::json!({ "error": err.to_string() }),
            );
            failed(&mut summary);
            return summary;
        }
    };
    logger.info(
        "history",
        "history_downloaded",
        trace,
        elapsed(),
        serde_json::json!({
            "file": sync.file_name,
            "bytes": sync.bytes,
            "downloaded": sync.downloaded,
            "region": region,
            "ruleset": ruleset,
            "faction": faction,
        }),
    );

    let bundle = match std::fs::read(data_dir.join(&sync.file_name))
        .map_err(|err| err.to_string())
        .and_then(|raw| parse_bundle(&raw))
    {
        Ok(bundle) => bundle,
        Err(err) => {
            logger.warn(
                "history",
                "history_bundle_invalid",
                trace,
                elapsed(),
                serde_json::json!({ "error": err }),
            );
            failed(&mut summary);
            return summary;
        }
    };
    if !bundle_is_for_house(&bundle, region, ruleset, faction) {
        logger.warn(
            "history",
            "history_bundle_other_house",
            trace,
            elapsed(),
            serde_json::json!({ "region": region, "ruleset": ruleset, "faction": faction }),
        );
        failed(&mut summary);
        return summary;
    }
    let Some(day) = day_index_of(&bundle.built_utc_day) else {
        logger.warn(
            "history",
            "history_bundle_day_invalid",
            trace,
            elapsed(),
            serde_json::json!({ "built_utc_day": bundle.built_utc_day }),
        );
        failed(&mut summary);
        return summary;
    };
    summary.received = bundle_into_cache(cache, scope, &bundle, day);
    summary
}

/// (Re)starts the watch on the Agio SavedVariables of the addon folder in use. Called at start and after a
/// settings save. A missing `WTF` folder is logged and the watch is left off (passes still read the files).
pub fn start_watching(app: &AppHandle) {
    let state = app.state::<AppState>();
    let logger = &state.logger;
    let trace = TraceContext::new();
    let settings = match crate::commands::read_settings(app) {
        Ok(settings) => settings,
        Err(err) => {
            logger.warn(
                "watch",
                "watch_settings_unreadable",
                &trace,
                0,
                serde_json::json!({ "error": err }),
            );
            return;
        }
    };
    let forever = crate::detect::effective_addon_dir(&settings.output_dir)
        .and_then(|addon| crate::detect::forever_dir_of(&addon));
    let Some(root) = forever.map(|f| f.join("WTF")).filter(|w| w.is_dir()) else {
        logger.info(
            "watch",
            "watch_skipped",
            &trace,
            0,
            serde_json::json!({ "reason": "no_wtf_folder" }),
        );
        match state.watch.lock() {
            Ok(mut handle) => *handle = None,
            Err(_) => logger.error(
                "watch",
                "watch_lock_poisoned",
                &trace,
                0,
                serde_json::json!({}),
            ),
        }
        return;
    };
    let app_for_events = app.clone();
    match crate::watcher::start(&root, logger.clone(), move |path| {
        let app = app_for_events.clone();
        // Offload backup + network passes so the watcher thread stays responsive for other accounts' events.
        tauri::async_runtime::spawn_blocking(move || {
            let state = app.state::<AppState>();
            crate::backup::after_save(&app, &state.logger, &path);
            swap_realm_on_save(&app, &state);
            let _ = run(&app, "saved_variables");
            crate::share_pass::run(&app, "saved_variables");
        });
    }) {
        Ok(handle) => {
            match state.watch.lock() {
                Ok(mut slot) => *slot = Some(handle),
                Err(_) => logger.error(
                    "watch",
                    "watch_lock_poisoned",
                    &trace,
                    0,
                    serde_json::json!({}),
                ),
            }
            logger.info("watch", "watch_started", &trace, 0, serde_json::json!({}));
        }
        Err(err) => logger.warn(
            "watch",
            "watch_failed",
            &trace,
            0,
            serde_json::json!({ "error": err }),
        ),
    }
}

/// Immediately swaps cached realm files into the addon folder (no network) when `Agio.lua` changes to a character
/// whose resolved `(region, ruleset, faction)` differs from `Runtime.last_current_realm`.
fn swap_realm_on_save(app: &AppHandle, state: &AppState) {
    let logger = &state.logger;
    let trace = TraceContext::new();
    let Ok(settings) = crate::commands::read_settings(app) else {
        return;
    };
    if settings.realms.is_empty() {
        return;
    }
    let Some(addon_dir) = crate::detect::addon_choice(&settings.output_dir).dir else {
        return;
    };
    let Some(forever) = crate::detect::forever_dir_of(&addon_dir) else {
        return;
    };
    let detection = crate::detect::scan_forever(&forever);
    let Some(resolved) = crate::state::resolve_current_realm(&settings, &detection) else {
        return;
    };
    let next = (
        resolved.realm.region.clone(),
        resolved.realm.ruleset.clone(),
        resolved.faction.clone(),
    );
    let changed = match state.runtime.lock() {
        Ok(runtime) => runtime.last_current_realm.as_ref() != Some(&next),
        Err(_) => return,
    };
    if !changed {
        return;
    }
    let Some(cache_root) = crate::background::realm_cache_root(app).filter(|p| p.exists()) else {
        return;
    };
    let specs = crate::background::build_realm_specs(&settings, &detection);
    let houses_choice =
        price_download::for_pass(state, Some(forever.as_path()), &trace, "watch_swap").houses;
    let placement = agio_sync_core::realms::place_realm_from_cache(
        &addon_dir,
        &cache_root,
        &specs,
        (&next.0, &next.1),
        &next.2,
        houses_choice,
        logger,
        &trace,
    );
    if !placement.errors.is_empty() {
        logger.error(
            "sync",
            "realm_swap_failed",
            &trace,
            0,
            serde_json::json!({
                "region": next.0,
                "ruleset": next.1,
                "faction": next.2,
                "errors": placement.errors,
            }),
        );
    }
    if placement.any_written {
        logger.info(
            "sync",
            "realm_swapped_from_cache",
            &trace,
            0,
            serde_json::json!({
                "region": next.0,
                "ruleset": next.1,
                "faction": next.2,
                "reason": resolved.reason,
            }),
        );
    }
    if placement.current_ok && placement.errors.is_empty() {
        if let Ok(mut runtime) = state.runtime.lock() {
            runtime.last_current_realm = Some(next);
        }
    }
}

/// Writes the empty `pricebook_history.lua` when the file is missing, so the Agio `.toc` never names a
/// missing file (Q18). An existing file is left for the pass to rewrite.
fn ensure_stub(layout: &OutputLayout, logger: &Logger, trace: &TraceContext) {
    if layout.path(AddonFile::History).exists() {
        return;
    }
    if let Err(err) = write_history_lua(
        layout,
        None,
        None,
        HistoryPolicy {
            range: HistoryRange::NoHistory,
            all_items: false,
        },
        &BTreeMap::new(),
        logger,
        trace,
    ) {
        logger.warn(
            "history",
            "stub_write_failed",
            trace,
            0,
            serde_json::json!({ "error": err.to_string() }),
        );
    }
}

/// Reads `historyWanted` of every account under `<forever>\WTF\Account`. An account whose file cannot be read keeps
/// the list it had before (`last_good`); an account whose file is gone or unsupported drops out. Returns the merged
/// list and the number of accounts that contributed. Logs counts and opaque account ids only.
fn read_all_wanted(
    forever: &Path,
    last_good: &mut HashMap<String, WantedList>,
    logger: &Logger,
    trace: &TraceContext,
) -> (BTreeMap<u64, Reason>, usize) {
    let accounts_dir = forever.join("WTF").join("Account");
    let Ok(entries) = std::fs::read_dir(&accounts_dir) else {
        last_good.clear();
        return (BTreeMap::new(), 0);
    };
    let mut present: BTreeSet<String> = BTreeSet::new();
    for entry in entries.flatten() {
        let folder = entry.file_name().to_string_lossy().into_owned();
        let file: PathBuf = entry.path().join("SavedVariables").join("Agio.lua");
        let account = crate::detect::opaque_account_id(&folder);
        present.insert(account.clone());
        match read_wanted_file(&file) {
            Ok(WantedRead::Found(list)) => {
                if list.skipped > 0 {
                    logger.warn(
                        "history",
                        "wanted_entries_skipped",
                        trace,
                        0,
                        serde_json::json!({ "account": account, "skipped": list.skipped }),
                    );
                }
                last_good.insert(account, list);
            }
            Ok(WantedRead::UnknownVersion(version)) => {
                logger.warn(
                    "history",
                    "wanted_version_ignored",
                    trace,
                    0,
                    serde_json::json!({ "account": account, "version": version }),
                );
                last_good.remove(&account);
            }
            Ok(WantedRead::Absent) => {
                last_good.remove(&account);
            }
            Err(err) => logger.warn(
                "history",
                "wanted_unreadable_kept_previous",
                trace,
                0,
                serde_json::json!({
                    "account": account,
                    "error": err,
                    "kept_previous": last_good.contains_key(&account),
                }),
            ),
        }
    }
    last_good.retain(|account, _| present.contains(account));
    let lists: Vec<WantedList> = last_good.values().cloned().collect();
    let count = lists.len();
    (merge(&lists), count)
}

/// Whether the history toast shows: items were added to the file, and WoW is open to use "/reload".
pub fn should_notify_history(added: usize, file_written: bool, wow_running: bool) -> bool {
    added > 0 && file_written && wow_running
}

#[cfg(test)]
mod tests {
    use super::*;
    use agio_sync_core::api::{ApiError, HistoryOut, HistorySeriesOut};

    fn cache_with(items: &[(u64, i64)], house: &str) -> HistoryCache {
        let mut cache = HistoryCache::default();
        cache.switch_house(house);
        for (id, day) in items {
            cache.put(*id, format!("{id},1,2,3|"), *day);
        }
        cache
    }

    fn answer(ids: &[u64]) -> HistoryOut {
        HistoryOut {
            schema_name: "agio_vault.history".to_owned(),
            schema_version: 1,
            series: HistorySeriesOut {
                region: "us".to_owned(),
                ruleset: "normal".to_owned(),
                faction: "horde".to_owned(),
                external_key: "blizzard:2:114".to_owned(),
            },
            as_of_date: Some("2026-12-02".to_owned()),
            points: ids
                .iter()
                .map(|id| (id.to_string(), format!("{id},1,2,3|")))
                .collect(),
            missing: Vec::new(),
        }
    }

    #[test]
    fn scope_is_wanted_only_unless_all_items_is_on() {
        let mut wanted = BTreeMap::new();
        wanted.insert(1u64, Reason::Requested);
        let pricebook: BTreeSet<u64> = [1, 2, 3].into_iter().collect();
        assert_eq!(scope(&wanted, &pricebook, false), [1].into_iter().collect());
        assert_eq!(
            scope(&wanted, &pricebook, true),
            [1, 2, 3].into_iter().collect()
        );
    }

    #[test]
    fn plan_fetches_every_item_on_every_pass() {
        let scope: BTreeSet<u64> = [1, 2, 3].into_iter().collect();
        let cache = cache_with(&[(1, 100), (2, 99)], "us/normal/horde");
        assert_eq!(plan_fetch(&scope, &cache, 100), vec![1, 2, 3]);
    }

    #[test]
    fn a_refresh_repeats_on_the_next_pass() {
        let scope: BTreeSet<u64> = [2].into_iter().collect();
        let mut cache = cache_with(&[(2, 99)], "us/normal/horde");
        let mut calls = 0;
        let ids = plan_fetch(&scope, &cache, 100);
        apply_batches(
            &mut cache,
            &ids,
            100,
            |b| {
                calls += 1;
                Ok(answer(b))
            },
            |_| {},
        );
        assert_eq!(calls, 1);
        assert_eq!(
            plan_fetch(&scope, &cache, 100),
            vec![2],
            "the next pass refreshes it again"
        );
    }

    #[test]
    fn batches_have_at_most_the_server_limit() {
        let ids: Vec<u64> = (1..=1200).collect();
        let sizes: Vec<usize> = batches(&ids).iter().map(Vec::len).collect();
        assert_eq!(sizes, vec![500, 500, 200]);
    }

    #[test]
    fn a_failed_batch_keeps_its_old_entries_and_the_others_still_run() {
        let ids: Vec<u64> = (1..=600).collect();
        let mut cache = cache_with(&[(1, 90)], "us/normal/horde");
        let mut call = 0;
        let summary = apply_batches(
            &mut cache,
            &ids,
            100,
            |batch| {
                call += 1;
                if call == 1 {
                    Err(ApiError::HttpStatus {
                        status: 503,
                        code: None,
                        message: "busy".to_owned(),
                    })
                } else {
                    Ok(answer(batch))
                }
            },
            |_| {},
        );
        assert_eq!(summary.failed_batches, 1);
        assert_eq!(
            cache.items.get(&1).map(|e| e.fetched_day),
            Some(90),
            "old entry kept"
        );
        assert!(cache.items.contains_key(&501), "second batch stored");
        assert_eq!(cache.as_of_date.as_deref(), Some("2026-12-02"));
    }

    #[test]
    fn a_point_outside_the_batch_is_not_stored() {
        let mut cache = HistoryCache::default();
        let summary = apply_batches(&mut cache, &[7], 100, |_| Ok(answer(&[7, 8])), |_| {});
        assert!(cache.items.contains_key(&7));
        assert!(!cache.items.contains_key(&8));
        assert_eq!(summary.received, 1);
    }

    #[test]
    fn added_ids_are_new_items_only() {
        let mut desired_map = BTreeMap::new();
        desired_map.insert(1u64, "a".to_owned());
        desired_map.insert(2u64, "b".to_owned());
        assert_eq!(added_ids(&desired_map, &[1]), vec![2]);
        assert!(
            added_ids(&desired_map, &[1, 2]).is_empty(),
            "a refresh adds nothing"
        );
    }

    #[test]
    fn desired_keeps_only_scope_items_with_a_cache_entry() {
        let cache = cache_with(&[(1, 100), (2, 100), (3, 100)], "us/normal/horde");
        let scope: BTreeSet<u64> = [1, 3, 9].into_iter().collect();
        let keys: Vec<u64> = desired(&scope, &cache).keys().copied().collect();
        assert_eq!(keys, vec![1, 3], "2 is not in scope, 9 has no entry");
    }

    #[test]
    fn the_history_toast_needs_added_items_a_written_file_and_wow_open() {
        assert!(
            should_notify_history(3, true, true),
            "items added while WoW runs"
        );
        assert!(
            !should_notify_history(0, true, true),
            "a daily refresh adds nothing"
        );
        assert!(
            !should_notify_history(3, true, false),
            "WoW closed: the player cannot /reload"
        );
        assert!(!should_notify_history(3, false, true), "no file written");
    }

    #[test]
    fn house_key_is_region_ruleset_faction() {
        assert_eq!(house_key("us", "normal", "horde"), "us/normal/horde");
    }

    fn temp_dir(label: &str) -> PathBuf {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let dir = std::env::temp_dir().join(format!(
            "agio-test-history-pass-{label}-{}-{nanos}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("create dir");
        dir
    }

    fn sample_book(region: &str, ruleset: &str, faction: &str, ids: &[u64]) -> PricebookOut {
        use agio_sync_core::api::{PricebookItemsOut, PricebookSeriesOut};
        use serde_json::Number;
        let mut data = BTreeMap::new();
        for id in ids {
            data.insert(id.to_string(), vec![Number::from(100)]);
        }
        PricebookOut {
            schema: "agio_vault.pricebook".to_owned(),
            schema_version: 2,
            series: PricebookSeriesOut {
                region: region.to_owned(),
                ruleset: ruleset.to_owned(),
                faction: faction.to_owned(),
                external_key: "blizzard:2:114".to_owned(),
                label: Some("Horde Auction House".to_owned()),
            },
            as_of_date: Some("2026-12-03".to_owned()),
            no_value: 0,
            items: PricebookItemsOut {
                columns: vec!["lowest".to_owned()],
                data,
            },
        }
    }

    #[test]
    fn pricebook_item_ids_resolves_from_etag_json_and_skips_stale_keys() {
        use agio_sync_core::writer::{EtagEntry, EtagStateFile, ETAG_STATE_FILENAME};
        let dir = temp_dir("etag-stale");
        let mut series = BTreeMap::new();
        // Alphabetically earlier key whose JSON is missing on disk.
        series.insert(
            "us/normal/horde/aaa_missing".to_owned(),
            EtagEntry {
                etag: "e1".to_owned(),
                as_of_date: None,
                synced_at_utc: "2026-12-03T00:00:00Z".to_owned(),
                bytes: 1,
                item_count: 1,
            },
        );
        series.insert(
            "us/normal/horde/blizzard:2:114".to_owned(),
            EtagEntry {
                etag: "e2".to_owned(),
                as_of_date: Some("2026-12-03".to_owned()),
                synced_at_utc: "2026-12-03T00:00:00Z".to_owned(),
                bytes: 100,
                item_count: 2,
            },
        );
        let state = EtagStateFile {
            version: 1,
            series,
            extras_etag: None,
            houses_etags: BTreeMap::new(),
            addon_format: agio_sync_core::writer::ADDON_LUA_FORMAT,
        };
        std::fs::write(
            dir.join(ETAG_STATE_FILENAME),
            serde_json::to_vec(&state).expect("json"),
        )
        .expect("write state");
        let stem = output_stem("us", "normal", "horde", "blizzard:2:114");
        let json = serde_json::json!({
            "schema": "agio_vault.pricebook",
            "schema_version": 2,
            "series": {
                "region": "us",
                "ruleset": "normal",
                "faction": "horde",
                "external_key": "blizzard:2:114",
                "label": null
            },
            "as_of_date": "2026-12-03",
            "no_value": 0,
            "items": {
                "columns": ["lowest"],
                "data": { "25": [100], "35": [200] }
            }
        });
        std::fs::write(
            dir.join(format!("{stem}.json")),
            serde_json::to_vec(&json).expect("json"),
        )
        .expect("write book");

        let ids = pricebook_item_ids(&OutputLayout::legacy(&dir), "us", "normal", "horde")
            .expect("resolves");
        assert_eq!(ids, [25, 35].into_iter().collect());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn pricebook_item_ids_falls_back_to_lua_when_etag_and_json_are_removed() {
        use agio_sync_core::writer::{
            write_pricebook_outputs, SeriesOutputTarget, ETAG_STATE_FILENAME,
        };
        let dir = temp_dir("lua-fallback");
        let book = sample_book("us", "normal", "horde", &[25, 35, 19019]);
        let raw_json = b"{}";
        // Write normal outputs, then simulate an addon deploy that keeps only pricebook_*.lua.
        write_pricebook_outputs(
            &OutputLayout::legacy(&dir),
            SeriesOutputTarget {
                region: "us",
                ruleset: "normal",
                faction: "horde",
                external_key: "blizzard:2:114",
            },
            raw_json,
            &book,
            Some("etag"),
            &Logger::with_writer(Box::new(std::io::sink())),
            &TraceContext::new(),
        )
        .expect("write outputs");
        let stem = output_stem("us", "normal", "horde", "blizzard:2:114");
        std::fs::remove_file(dir.join(ETAG_STATE_FILENAME)).expect("remove etag");
        std::fs::remove_file(dir.join(format!("{stem}.json"))).expect("remove json");

        let ids = pricebook_item_ids(&OutputLayout::legacy(&dir), "us", "normal", "horde")
            .expect("resolves from lua");
        assert_eq!(ids, [25, 35, 19019].into_iter().collect());
        // Different faction does not match pricebook_active.lua either.
        let other = pricebook_item_ids(&OutputLayout::legacy(&dir), "us", "normal", "alliance")
            .expect("empty");
        assert!(other.is_empty());

        // Even if only pricebook_active.lua remains, it still resolves for the matching series.
        std::fs::remove_file(dir.join(format!("{stem}.lua"))).expect("remove stem lua");
        let active_ids = pricebook_item_ids(&OutputLayout::legacy(&dir), "us", "normal", "horde")
            .expect("resolves from active lua");
        assert_eq!(active_ids, [25, 35, 19019].into_iter().collect());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn guard_all_items_write_never_shrinks_existing_history_when_pricebook_is_empty() {
        let dir = temp_dir("guard-preserve");
        let series = HistorySeries {
            region: "us",
            ruleset: "normal",
            faction: "horde",
        };
        let mut existing_items = BTreeMap::new();
        for id in [25u64, 35, 36, 37, 38] {
            existing_items.insert(id, format!("{id},1,2,3|"));
        }
        write_history_lua(
            &OutputLayout::legacy(&dir),
            Some(series),
            Some("2026-12-03"),
            HistoryPolicy {
                range: HistoryRange::Days30,
                all_items: true,
            },
            &existing_items,
            &Logger::stdout(),
            &TraceContext::new(),
        )
        .expect("write existing");

        let mut cache = cache_with(
            &[
                (25, 100),
                (35, 100),
                (36, 100),
                (37, 100),
                (38, 100),
                (99, 100),
            ],
            "us/normal/horde",
        );
        cache.written = vec![25, 35, 36, 37, 38];

        // Wanted only has [25, 99], and pricebook is empty.
        let wanted_scope: BTreeSet<u64> = [25, 99].into_iter().collect();
        let wanted_desired = desired(&wanted_scope, &cache);
        assert_eq!(wanted_desired.len(), 2);

        let existing_disk =
            read_existing_history_items(&OutputLayout::legacy(&dir), "us", "normal", "horde");
        let plan = guard_all_items_write(true, true, wanted_desired, existing_disk, &cache);
        let HistoryWritePlan::Write(final_items) = plan else {
            panic!("expected Write plan preserving existing items");
        };
        assert_eq!(
            final_items.len(),
            6,
            "all 5 existing items kept plus new wanted item 99"
        );
        for id in [25u64, 35, 36, 37, 38, 99] {
            assert!(final_items.contains_key(&id), "missing item {id}");
        }

        // Unreadable existing file forces PreserveExisting (skip write completely).
        let plan_err = guard_all_items_write(
            true,
            true,
            BTreeMap::new(),
            Err("corrupt".to_owned()),
            &cache,
        );
        assert_eq!(
            plan_err,
            HistoryWritePlan::PreserveExisting {
                reason: "existing_history_unreadable"
            }
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_partial_fetch_keeps_the_items_of_a_compact_history_and_a_broken_one_is_not_overwritten() {
        use agio_sync_core::compact::has_compact_table;
        use agio_sync_core::layout::PriceForm;
        let dir = temp_dir("guard-compact");
        let series = HistorySeries {
            region: "us",
            ruleset: "normal",
            faction: "horde",
        };
        let policy = HistoryPolicy {
            range: HistoryRange::Days30,
            all_items: true,
        };
        let hour = Utc::now().timestamp() / 3600;
        let items: BTreeMap<u64, String> = (1..=70)
            .map(|id| (id, format!("{hour},{id},,3|{},5,{id},", hour / 24)))
            .collect();
        let raw = OutputLayout::legacy(&dir);
        let compact = raw.clone().with_form(PriceForm::Compact);
        let write = |layout: &OutputLayout, items: &BTreeMap<u64, String>| {
            write_history_lua(
                layout,
                Some(series),
                Some("2026-12-31"),
                policy,
                items,
                &Logger::stdout(),
                &TraceContext::new(),
            )
            .expect("write")
        };
        let read = || read_existing_history_items(&raw, "us", "normal", "horde");

        assert!(write(&raw, &items));
        assert_eq!(read(), Ok(items.clone()), "the present form");
        assert!(write(&compact, &items));
        let path = raw.path(AddonFile::History);
        let text = std::fs::read_to_string(&path).expect("file");
        assert!(has_compact_table(&text));
        assert_eq!(read(), Ok(items.clone()), "the compact form");
        assert_eq!(
            read_existing_history_items(&raw, "us", "normal", "alliance"),
            Ok(BTreeMap::new()),
            "another house is not carried over"
        );

        // Only item 7 is fetched, and the price book is empty: the other items stay.
        let fetched = BTreeMap::from([(7u64, format!("{hour},900,,1|"))]);
        let cache = HistoryCache::default();
        let plan = guard_all_items_write(true, true, fetched.clone(), read(), &cache);
        let HistoryWritePlan::Write(kept) = plan else {
            panic!("the items are written");
        };
        assert!(write(&compact, &kept));
        let mut expected = items;
        expected.extend(fetched.clone());
        assert_eq!(read(), Ok(expected));

        std::fs::write(&path, &text[..text.len() / 2]).expect("broken file");
        assert!(read().is_err());
        assert_eq!(
            guard_all_items_write(true, true, fetched, read(), &cache),
            HistoryWritePlan::PreserveExisting {
                reason: "existing_history_unreadable"
            }
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn read_existing_history_items_ignores_different_series() {
        let dir = temp_dir("guard-series");
        let series = HistorySeries {
            region: "eu",
            ruleset: "pvp",
            faction: "alliance",
        };
        let mut items = BTreeMap::new();
        items.insert(10, "10,1,2,3|".to_owned());
        write_history_lua(
            &OutputLayout::legacy(&dir),
            Some(series),
            Some("2026-12-03"),
            HistoryPolicy {
                range: HistoryRange::Days30,
                all_items: true,
            },
            &items,
            &Logger::stdout(),
            &TraceContext::new(),
        )
        .expect("write");

        let found =
            read_existing_history_items(&OutputLayout::legacy(&dir), "us", "normal", "horde")
                .expect("reads");
        assert!(found.is_empty(), "different house must not be carried over");
        let same =
            read_existing_history_items(&OutputLayout::legacy(&dir), "eu", "pvp", "alliance")
                .expect("reads");
        assert_eq!(same.len(), 1);

        let _ = std::fs::remove_dir_all(&dir);
    }
}

#[cfg(test)]
mod bridge_history_tests {
    use super::*;
    use agio_sync_core::api::{HistoryOut, HistorySeriesOut};
    use agio_sync_core::history_bundle::merge_bundle;

    fn bundle_for(faction: &str, points: &[(&str, &str)]) -> HistoryBundle {
        let answer = HistoryOut {
            schema_name: "agio_vault.history".to_owned(),
            schema_version: 1,
            series: HistorySeriesOut {
                region: "us".to_owned(),
                ruleset: "normal".to_owned(),
                faction: faction.to_owned(),
                external_key: "blizzard:2:114".to_owned(),
            },
            as_of_date: Some("2026-12-09".to_owned()),
            points: points
                .iter()
                .map(|(id, packed)| ((*id).to_owned(), (*packed).to_owned()))
                .collect(),
            missing: Vec::new(),
        };
        merge_bundle("2026-12-10", &[answer]).expect("bundle")
    }

    #[test]
    fn only_the_bundle_of_the_selected_house_is_imported() {
        let bundle = bundle_for("horde", &[("2589", "1,2,3,4|5,6,7,8")]);
        assert!(bundle_is_for_house(&bundle, "us", "normal", "horde"));
        assert!(!bundle_is_for_house(&bundle, "us", "normal", "alliance"));
        assert!(!bundle_is_for_house(&bundle, "us", "pvp", "horde"));
    }

    #[test]
    fn the_scope_items_of_the_bundle_are_cached_with_its_day() {
        let bundle = bundle_for(
            "horde",
            &[("2589", "1,2,3,4|5,6,7,8"), ("9999", "2,2,2,2|4,4,4,4")],
        );
        let scope: BTreeSet<u64> = [2589, 7777].into_iter().collect();
        let mut cache = HistoryCache::default();
        let stored = bundle_into_cache(&mut cache, &scope, &bundle, 20_000);
        assert_eq!(stored, 1, "only the scope item the bundle holds");
        let entry = cache.items.get(&2589).expect("cached");
        assert_eq!(entry.packed, "1,2,3,4|5,6,7,8");
        assert_eq!(entry.fetched_day, 20_000);
        assert!(
            !cache.items.contains_key(&9999),
            "items outside the scope are not kept"
        );
        assert_eq!(cache.as_of_date.as_deref(), Some("2026-12-09"));
    }

    #[test]
    fn the_item_ids_of_a_packed_active_file_are_its_row_keys() {
        // Sync writes the rows of pricebook_active.lua as packed strings; the ids are still the row keys.
        let body = r#"{"schema":"agio_vault.pricebook","schema_version":2,"series":{"region":"us","ruleset":"normal","faction":"horde","external_key":"blizzard:2:114","label":null},"as_of_date":"2026-12-08","no_value":0,"items":{"columns":["lowest","typical","longTerm","salesPerDay","listings","asOfDay","recent"],"data":{"2589":[120,150,140,3.5,12,20795,118],"10000":[0,0,0,0,0,20795,0],"7":[5,0,6,0.0,1,20794,5]}}}"#;
        let book: agio_sync_core::api::PricebookOut =
            serde_json::from_str(body).expect("pricebook fixture");
        let dir = std::env::temp_dir().join(format!(
            "agio-test-packed-active-ids-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("test dir");
        let path = dir.join("pricebook_active.lua");
        std::fs::write(&path, agio_sync_core::writer::render_lua(&book)).expect("write");

        let ids = pricebook_ids_from_lua(&path, "us", "normal", "horde")
            .expect("reads")
            .expect("matches the house");
        assert_eq!(ids, [7, 2589, 10000].into_iter().collect::<BTreeSet<u64>>());

        // The compact form of the same file gives the same ids.
        let compact = agio_sync_core::compact::compact_text(
            &agio_sync_core::writer::render_lua(&book),
            TableKind::Prices,
        );
        assert_eq!(compact.packed.len(), 1);
        std::fs::write(&path, &compact.text).expect("write");
        assert_eq!(
            pricebook_ids_from_lua(&path, "us", "normal", "horde"),
            Ok(Some(ids))
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}
