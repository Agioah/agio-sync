//! Multi-realm cache management and addon file placement (`Agio_Realms` slots 1..=3).

use crate::download_choice::HouseChoice;
use crate::layout::{AddonFile, OutputLayout, PriceForm};
use crate::logging::{Logger, TraceContext};
use crate::price_files::write_price_file;
use crate::writer::{houses_file_name, houses_left_out, houses_text_without};
use serde_json::json;
use std::fs;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};

/// Maximum number of configured realms (1 current + up to [`MAX_REALM_SLOTS`] other realms).
pub const MAX_REALMS: usize = 4;
/// Number of secondary realm slots provided by the `Agio_Realms` addon.
pub const MAX_REALM_SLOTS: usize = 3;
/// Sibling folder name for the multi-realm addon.
pub const REALMS_FOLDER: &str = "Agio_Realms";
/// Table of contents file marking an installed `Agio_Realms` addon.
pub const REALMS_TOC: &str = "Agio_Realms.toc";
/// Placeholder written into unused `Agio_Realms` slot files.
pub const SLOT_PLACEHOLDER: &str = "-- Placeholder overwritten by agio-sync\n";
/// Stub written into `pricebook_active.lua` when the current faction's cache is missing and the existing file belongs to another realm or faction.
pub const EMPTY_ACTIVE_STUB: &str =
    "-- Placeholder overwritten by agio-sync\nlocal _, ns = ...\nns.PricebookData = nil\n";

/// A realm configured by the user for multi-realm syncing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RealmSpec {
    pub region: String,
    pub ruleset: String,
    pub faction: String,
    pub factions: Vec<String>,
    pub primary: bool,
}

/// Outcome of placing cached realm files into the addon folders.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RealmPlacementReport {
    pub any_written: bool,
    pub current_ok: bool,
    pub errors: Vec<String>,
}

/// Outcome of syncing one realm during a multi-realm pass.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RealmSyncStatus {
    Ok,
    Missing,
    Failed,
}

/// Sync details for a single realm in a multi-realm pass.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RealmSyncResult {
    pub region: String,
    pub ruleset: String,
    pub status: RealmSyncStatus,
    pub changed: bool,
    pub bytes: usize,
    pub duration_ms: u64,
    pub error: Option<String>,
}

/// Aggregated report returned by a multi-realm bridge pass.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct MultiRealmSyncReport {
    pub results: Vec<RealmSyncResult>,
    pub app: Option<crate::bridge::AppRelease>,
    pub total_changed: usize,
    pub placement: RealmPlacementReport,
    pub current_houses: Option<crate::bridge::HousesSyncReport>,
}

/// Returns `true` only when the sibling `Agio_Realms/Agio_Realms.toc` file exists beside `addon_dir`.
/// Never creates `Agio_Realms`.
pub fn has_realms_addon(addon_dir: &Path) -> bool {
    addon_dir
        .parent()
        .is_some_and(|addons| addons.join(REALMS_FOLDER).join(REALMS_TOC).is_file())
}

/// Returns the Lua file name for 1-based realm `slot`.
pub fn slot_file_name(slot: usize) -> String {
    format!("pricebook_realm_{slot}.lua")
}

/// Returns the cache subdirectory for `(region, ruleset)` under `cache_root`.
pub fn realm_cache_dir(cache_root: &Path, region: &str, ruleset: &str) -> PathBuf {
    cache_root.join(format!("{region}_{ruleset}"))
}

/// Returns the cached active pricebook path for `(region, ruleset, faction)`.
pub fn realm_active_cache_path(
    cache_root: &Path,
    region: &str,
    ruleset: &str,
    faction: &str,
) -> PathBuf {
    realm_cache_dir(cache_root, region, ruleset).join(format!("pricebook_active_{faction}.lua"))
}

/// Returns the cached whole houses Lua path for `(region, ruleset)`.
pub fn realm_houses_cache_path(cache_root: &Path, region: &str, ruleset: &str) -> PathBuf {
    realm_cache_dir(cache_root, region, ruleset).join("pricebook_houses.lua")
}

/// Rewrites the trailing `ns.PricebookHouses = book` assignment into `ns.PricebookRealms[slot] = book`.
pub fn rewrite_houses_for_slot(houses_lua: &str, slot: usize) -> Result<String, String> {
    if !(1..=MAX_REALM_SLOTS).contains(&slot) {
        return Err(format!(
            "invalid realm slot {slot}: expected 1..={MAX_REALM_SLOTS}"
        ));
    }

    let mut offset = 0usize;
    let mut last_non_empty: Option<(usize, &str)> = None;
    for line in houses_lua.split_inclusive('\n') {
        if !line.trim().is_empty() {
            last_non_empty = Some((offset, line));
        }
        offset += line.len();
    }

    let Some((start, line)) = last_non_empty else {
        return Err("houses Lua has no non-empty lines".to_owned());
    };
    if line.trim() != "ns.PricebookHouses = book" {
        return Err(format!(
            "unexpected final statement: expected \"ns.PricebookHouses = book\", found {:?}",
            line.trim()
        ));
    }

    let trailing = if line.ends_with("\r\n") {
        "\r\n"
    } else if line.ends_with('\n') {
        "\n"
    } else {
        ""
    };

    let mut out = String::with_capacity(houses_lua.len() + 64);
    out.push_str(&houses_lua[..start]);
    out.push_str(&format!(
        "ns.PricebookRealms = ns.PricebookRealms or {{}}\nns.PricebookRealms[{slot}] = book{trailing}"
    ));
    out.push_str(&houses_lua[start + line.len()..]);
    Ok(out)
}

/// Orders non-current realms for `Agio_Realms` slots `1..=MAX_REALM_SLOTS`, placing the primary realm first
/// when it is not `current`, followed by the remaining realms in list order.
pub fn slot_order<'a>(realms: &'a [RealmSpec], current: (&str, &str)) -> Vec<(&'a str, &'a str)> {
    let mut slots: Vec<(&'a str, &'a str)> = Vec::new();
    if let Some(primary) = realms
        .iter()
        .find(|realm| realm.primary && (realm.region.as_str(), realm.ruleset.as_str()) != current)
    {
        slots.push((primary.region.as_str(), primary.ruleset.as_str()));
    }

    for realm in realms {
        let pair = (realm.region.as_str(), realm.ruleset.as_str());
        if pair == current || slots.contains(&pair) {
            continue;
        }
        slots.push(pair);
    }

    slots.truncate(MAX_REALM_SLOTS);
    slots
}

/// Removes subdirectories in `cache_root` whose names do not match any `(region, ruleset)` in `keep`.
pub fn prune_realm_caches(
    cache_root: &Path,
    keep: &[(&str, &str)],
    logger: &Logger,
    trace: &TraceContext,
) {
    let entries = match fs::read_dir(cache_root) {
        Ok(entries) => entries,
        Err(err) if err.kind() == ErrorKind::NotFound => return,
        Err(err) => {
            logger.warn(
                "realms",
                "realm_cache_read_failed",
                trace,
                0,
                json!({ "error": err.to_string() }),
            );
            return;
        }
    };

    let keep_names: Vec<String> = keep
        .iter()
        .map(|(region, ruleset)| format!("{region}_{ruleset}"))
        .collect();

    for entry in entries {
        let entry = match entry {
            Ok(entry) => entry,
            Err(err) => {
                logger.warn(
                    "realms",
                    "realm_cache_entry_failed",
                    trace,
                    0,
                    json!({ "error": err.to_string() }),
                );
                continue;
            }
        };
        if !entry.file_type().is_ok_and(|ft| ft.is_dir()) {
            continue;
        }
        let file_name = entry.file_name();
        let Some(name) = file_name.to_str() else {
            continue;
        };
        if keep_names.iter().any(|kept| kept == name) {
            continue;
        }
        match fs::remove_dir_all(entry.path()) {
            Ok(()) => logger.info(
                "realms",
                "realm_cache_removed",
                trace,
                0,
                json!({ "dir": name }),
            ),
            Err(err) => logger.warn(
                "realms",
                "realm_cache_remove_failed",
                trace,
                0,
                json!({ "dir": name, "error": err.to_string() }),
            ),
        }
    }
}

/// Returns `true` when `slot_text` contains the Lua header entries for `(region, ruleset)`.
pub fn slot_matches_realm(slot_text: &str, region: &str, ruleset: &str) -> bool {
    slot_text.contains(&format!("region = \"{region}\""))
        && slot_text.contains(&format!("ruleset = \"{ruleset}\""))
}

/// Returns `true` when `active_text` contains the Lua header entries for `(region, ruleset, faction)`.
pub fn active_matches_realm_faction(
    active_text: &str,
    region: &str,
    ruleset: &str,
    faction: &str,
) -> bool {
    active_text.contains(&format!("region = \"{region}\""))
        && active_text.contains(&format!("ruleset = \"{ruleset}\""))
        && active_text.contains(&format!("faction = \"{faction}\""))
}

/// Places addon-facing files for the `current` realm and any installed `Agio_Realms` slots from `cache_root`.
/// Only writes files whose byte contents changed; reports whether any file was written, whether current-realm
/// writes succeeded, and any write errors encountered.
#[allow(clippy::too_many_arguments)]
pub fn place_realm_from_cache(
    addon_dir: &Path,
    cache_root: &Path,
    realms: &[RealmSpec],
    current: (&str, &str),
    current_faction: &str,
    houses_choice: HouseChoice,
    logger: &Logger,
    trace: &TraceContext,
) -> RealmPlacementReport {
    let layout = OutputLayout::detect(addon_dir);
    let form = layout.form();
    let active_faction = (!current_faction.is_empty()).then_some(current_faction);
    let mut report = RealmPlacementReport {
        current_ok: true,
        ..Default::default()
    };

    if !current_faction.is_empty() {
        let active_target = layout.path(AddonFile::Active);
        let active_cache =
            realm_active_cache_path(cache_root, current.0, current.1, current_faction);
        if let Ok(active_bytes) = fs::read(&active_cache) {
            record_current_write(
                &mut report,
                write_if_bytes_changed(form, &active_target, &active_bytes, logger, trace),
            );
        } else if let Ok(existing_text) = fs::read_to_string(&active_target) {
            if !active_matches_realm_faction(&existing_text, current.0, current.1, current_faction)
            {
                record_current_write(
                    &mut report,
                    write_if_bytes_changed(
                        form,
                        &active_target,
                        EMPTY_ACTIVE_STUB.as_bytes(),
                        logger,
                        trace,
                    ),
                );
            }
        }
    }

    let houses_cache = realm_houses_cache_path(cache_root, current.0, current.1);
    if let Ok(whole_bytes) = fs::read(&houses_cache) {
        let whole_text = String::from_utf8_lossy(&whole_bytes);
        let left_out = houses_left_out(&layout, active_faction, houses_choice);
        let filtered = houses_text_without(&whole_text, &left_out).into_bytes();
        record_current_write(
            &mut report,
            write_if_bytes_changed(
                form,
                &layout.path(AddonFile::Houses),
                &filtered,
                logger,
                trace,
            ),
        );
        let whole_target = layout.root().join(houses_file_name(current.0, current.1));
        record_current_write(
            &mut report,
            write_if_bytes_changed(PriceForm::Raw, &whole_target, &whole_bytes, logger, trace),
        );
    }

    if has_realms_addon(addon_dir) {
        if let Some(realms_dir) = addon_dir.parent().map(|addons| addons.join(REALMS_FOLDER)) {
            let slots = slot_order(realms, current);
            for slot in 1..=MAX_REALM_SLOTS {
                let slot_path = realms_dir.join(slot_file_name(slot));
                match slots.get(slot - 1) {
                    Some(&(region, ruleset)) => {
                        write_realm_slot(
                            form,
                            &slot_path,
                            cache_root,
                            region,
                            ruleset,
                            slot,
                            &mut report,
                            logger,
                            trace,
                        );
                    }
                    None => {
                        record_slot_write(
                            &mut report,
                            write_if_bytes_changed(
                                form,
                                &slot_path,
                                SLOT_PLACEHOLDER.as_bytes(),
                                logger,
                                trace,
                            ),
                        );
                    }
                }
            }
        }
    }

    report
}

fn record_current_write(report: &mut RealmPlacementReport, outcome: Result<bool, String>) {
    match outcome {
        Ok(written) => report.any_written |= written,
        Err(err) => {
            report.current_ok = false;
            report.errors.push(err);
        }
    }
}

fn record_slot_write(report: &mut RealmPlacementReport, outcome: Result<bool, String>) {
    match outcome {
        Ok(written) => report.any_written |= written,
        Err(err) => report.errors.push(err),
    }
}

#[allow(clippy::too_many_arguments)]
fn write_realm_slot(
    form: PriceForm,
    slot_path: &Path,
    cache_root: &Path,
    region: &str,
    ruleset: &str,
    slot: usize,
    report: &mut RealmPlacementReport,
    logger: &Logger,
    trace: &TraceContext,
) {
    let cache_path = realm_houses_cache_path(cache_root, region, ruleset);
    match read_and_rewrite_slot(&cache_path, region, ruleset, slot, logger, trace) {
        Ok(rewritten) => {
            record_slot_write(
                report,
                write_if_bytes_changed(form, slot_path, rewritten.as_bytes(), logger, trace),
            );
        }
        Err(()) => {
            let keep_existing = fs::read_to_string(slot_path)
                .ok()
                .is_some_and(|existing| slot_matches_realm(&existing, region, ruleset));
            if !keep_existing {
                record_slot_write(
                    report,
                    write_if_bytes_changed(
                        form,
                        slot_path,
                        SLOT_PLACEHOLDER.as_bytes(),
                        logger,
                        trace,
                    ),
                );
            }
        }
    }
}

fn read_and_rewrite_slot(
    cache_path: &Path,
    region: &str,
    ruleset: &str,
    slot: usize,
    logger: &Logger,
    trace: &TraceContext,
) -> Result<String, ()> {
    let bytes = match fs::read(cache_path) {
        Ok(bytes) => bytes,
        Err(err) => {
            logger.debug(
                "realms",
                "realm_slot_cache_missing",
                trace,
                0,
                json!({
                    "slot": slot,
                    "region": region,
                    "ruleset": ruleset,
                    "error": err.to_string(),
                }),
            );
            return Err(());
        }
    };

    let text = match String::from_utf8(bytes) {
        Ok(text) => text,
        Err(err) => {
            logger.error(
                "realms",
                "realm_slot_rewrite_failed",
                trace,
                0,
                json!({
                    "slot": slot,
                    "region": region,
                    "ruleset": ruleset,
                    "error": err.to_string(),
                }),
            );
            return Err(());
        }
    };

    match rewrite_houses_for_slot(&text, slot) {
        Ok(rewritten) => Ok(rewritten),
        Err(err) => {
            logger.error(
                "realms",
                "realm_slot_rewrite_failed",
                trace,
                0,
                json!({
                    "slot": slot,
                    "region": region,
                    "ruleset": ruleset,
                    "error": err,
                }),
            );
            Err(())
        }
    }
}

/// Writes a present file (raw bytes) in the form the addon reads, unless the file already holds exactly that.
fn write_if_bytes_changed(
    form: PriceForm,
    target: &Path,
    bytes: &[u8],
    logger: &Logger,
    trace: &TraceContext,
) -> Result<bool, String> {
    write_price_file(form, target, bytes, logger, trace).map_err(|err| {
        logger.warn(
            "realms",
            "addon_file_write_failed",
            trace,
            0,
            json!({ "path": target.display().to_string(), "error": err.to_string() }),
        );
        format!("{}: {err}", target.display())
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::layout::{HOUSES_FOLDER, PRICES_FOLDER, PRICES_TOC};
    use std::time::{SystemTime, UNIX_EPOCH};

    fn temp_root(label: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("clock")
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "agio_realms_{label}_{}_{nanos}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        dir
    }

    fn realm(region: &str, ruleset: &str, faction: &str, primary: bool) -> RealmSpec {
        RealmSpec {
            region: region.to_owned(),
            ruleset: ruleset.to_owned(),
            faction: faction.to_owned(),
            factions: if faction.is_empty() {
                Vec::new()
            } else {
                vec![faction.to_owned()]
            },
            primary,
        }
    }

    fn sample_houses(region: &str, ruleset: &str) -> String {
        format!(
            "-- Generated by agio-sync.\nlocal _, ns = ...\nlocal book = {{\n  region = \"{region}\",\n  ruleset = \"{ruleset}\",\n  houses = {{\n    horde = {{\n      data = {{ [2589] = \"100\" }},\n    }},\n    alliance = {{\n      data = {{ [2589] = \"90\" }},\n    }},\n  }},\n}}\nns.PricebookHouses = book\n"
        )
    }

    #[test]
    fn rewrite_houses_for_slot_accepts_valid_input_and_preserves_newline() {
        let src = sample_houses("eu", "pvp");
        let rewritten = rewrite_houses_for_slot(&src, 2).expect("rewrites");
        assert!(rewritten.ends_with(
            "ns.PricebookRealms = ns.PricebookRealms or {}\nns.PricebookRealms[2] = book\n"
        ));
        assert!(!rewritten.contains("ns.PricebookHouses = book"));

        let no_nl = src.trim_end_matches('\n');
        let rewritten_no_nl = rewrite_houses_for_slot(no_nl, 1).expect("rewrites without nl");
        assert!(rewritten_no_nl.ends_with(
            "ns.PricebookRealms = ns.PricebookRealms or {}\nns.PricebookRealms[1] = book"
        ));
    }

    #[test]
    fn rewrite_houses_for_slot_refuses_missing_statement_or_bad_slot() {
        let missing = "-- stub\nlocal _, ns = ...\nreturn book\n";
        assert!(rewrite_houses_for_slot(missing, 1).is_err());
        assert!(rewrite_houses_for_slot("", 1).is_err());

        let valid = sample_houses("us", "normal");
        assert!(rewrite_houses_for_slot(&valid, 0).is_err());
        assert!(rewrite_houses_for_slot(&valid, MAX_REALM_SLOTS + 1).is_err());
    }

    #[test]
    fn slot_order_places_main_first_excludes_current_and_caps_at_three() {
        let realms = vec![
            realm("us", "normal", "horde", false),
            realm("eu", "normal", "alliance", false),
            realm("us", "pvp", "horde", true),
            realm("eu", "pvp", "horde", false),
            realm("us", "roleplay", "alliance", false),
        ];

        assert_eq!(
            slot_order(&realms, ("us", "normal")),
            vec![("us", "pvp"), ("eu", "normal"), ("eu", "pvp")]
        );
        assert_eq!(
            slot_order(&realms, ("us", "pvp")),
            vec![("us", "normal"), ("eu", "normal"), ("eu", "pvp")]
        );
    }

    #[test]
    fn place_realm_from_cache_never_creates_realms_folder_without_toc() {
        let root = temp_root("no_realms_addon");
        let addons = root.join("AddOns");
        let agio = addons.join("Agio");
        let cache = root.join("cache");
        fs::create_dir_all(&agio).expect("agio");
        fs::create_dir_all(realm_cache_dir(&cache, "us", "normal")).expect("us cache");
        fs::create_dir_all(realm_cache_dir(&cache, "eu", "pvp")).expect("eu cache");

        fs::write(
            realm_active_cache_path(&cache, "us", "normal", "horde"),
            "-- active us\n",
        )
        .expect("active");
        fs::write(
            realm_houses_cache_path(&cache, "us", "normal"),
            sample_houses("us", "normal"),
        )
        .expect("us houses");
        fs::write(
            realm_houses_cache_path(&cache, "eu", "pvp"),
            sample_houses("eu", "pvp"),
        )
        .expect("eu houses");

        let realms = vec![
            realm("us", "normal", "horde", true),
            realm("eu", "pvp", "alliance", false),
        ];
        let logger = Logger::with_writer(Box::new(std::io::sink()));
        let trace = TraceContext::new();

        let report = place_realm_from_cache(
            &agio,
            &cache,
            &realms,
            ("us", "normal"),
            "horde",
            HouseChoice::ALL,
            &logger,
            &trace,
        );
        assert!(report.any_written);
        assert!(report.current_ok);
        assert!(report.errors.is_empty());
        assert!(!addons.join(REALMS_FOLDER).exists());
        assert!(agio.join("pricebook_active.lua").is_file());
        assert!(agio.join("pricebook_houses.lua").is_file());
        assert!(agio.join("pricebook_houses_us_normal.lua").is_file());

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn place_realm_from_cache_writes_slots_resets_removed_and_swaps_from_cache() {
        let root = temp_root("with_realms_addon");
        let addons = root.join("AddOns");
        let agio = addons.join("Agio");
        let prices = addons.join(PRICES_FOLDER);
        let houses_addon = addons.join(HOUSES_FOLDER);
        let realms_addon = addons.join(REALMS_FOLDER);
        let cache = root.join("cache");

        fs::create_dir_all(&agio).expect("agio");
        fs::create_dir_all(&prices).expect("prices");
        fs::create_dir_all(&houses_addon).expect("houses");
        fs::create_dir_all(&realms_addon).expect("realms");
        fs::write(prices.join(PRICES_TOC), "").expect("prices toc");
        fs::write(realms_addon.join(REALMS_TOC), "").expect("realms toc");

        fs::create_dir_all(realm_cache_dir(&cache, "us", "normal")).expect("us cache");
        fs::create_dir_all(realm_cache_dir(&cache, "eu", "pvp")).expect("eu cache");
        fs::write(
            realm_active_cache_path(&cache, "us", "normal", "horde"),
            "-- active us horde\n",
        )
        .expect("us active");
        fs::write(
            realm_active_cache_path(&cache, "eu", "pvp", "alliance"),
            "-- active eu alliance\n",
        )
        .expect("eu active");
        fs::write(
            realm_houses_cache_path(&cache, "us", "normal"),
            sample_houses("us", "normal"),
        )
        .expect("us houses");
        fs::write(
            realm_houses_cache_path(&cache, "eu", "pvp"),
            sample_houses("eu", "pvp"),
        )
        .expect("eu houses");

        let realms = vec![
            realm("us", "normal", "horde", true),
            realm("eu", "pvp", "alliance", false),
        ];
        let logger = Logger::with_writer(Box::new(std::io::sink()));
        let trace = TraceContext::new();

        // First placement writes active, houses, slot 1 (eu_pvp), and placeholders for slots 2 & 3.
        let report1 = place_realm_from_cache(
            &agio,
            &cache,
            &realms,
            ("us", "normal"),
            "horde",
            HouseChoice::ALL,
            &logger,
            &trace,
        );
        assert!(report1.any_written);
        assert!(report1.current_ok);
        assert!(report1.errors.is_empty());
        assert_eq!(
            fs::read_to_string(prices.join("pricebook_active.lua")).expect("active"),
            "-- active us horde\n"
        );
        let current_houses =
            fs::read_to_string(houses_addon.join("pricebook_houses.lua")).expect("houses");
        assert!(!current_houses.contains("horde = {"));
        assert!(current_houses.contains("alliance = {"));

        let slot1 = fs::read_to_string(realms_addon.join("pricebook_realm_1.lua")).expect("slot1");
        assert!(slot1.contains("ns.PricebookRealms[1] = book"));
        assert!(slot1.contains("region = \"eu\""));
        assert_eq!(
            fs::read_to_string(realms_addon.join("pricebook_realm_2.lua")).expect("slot2"),
            SLOT_PLACEHOLDER
        );
        assert_eq!(
            fs::read_to_string(realms_addon.join("pricebook_realm_3.lua")).expect("slot3"),
            SLOT_PLACEHOLDER
        );

        // Second identical call writes nothing.
        let report2 = place_realm_from_cache(
            &agio,
            &cache,
            &realms,
            ("us", "normal"),
            "horde",
            HouseChoice::ALL,
            &logger,
            &trace,
        );
        assert!(!report2.any_written);
        assert!(report2.current_ok);
        assert!(report2.errors.is_empty());

        // Swap current realm from cache without network: eu_pvp becomes active, us_normal moves to slot 1.
        let report3 = place_realm_from_cache(
            &agio,
            &cache,
            &realms,
            ("eu", "pvp"),
            "alliance",
            HouseChoice::ALL,
            &logger,
            &trace,
        );
        assert!(report3.any_written);
        assert!(report3.current_ok);
        assert!(report3.errors.is_empty());
        assert_eq!(
            fs::read_to_string(prices.join("pricebook_active.lua")).expect("swapped active"),
            "-- active eu alliance\n"
        );
        let swapped_slot1 =
            fs::read_to_string(realms_addon.join("pricebook_realm_1.lua")).expect("swapped slot1");
        assert!(swapped_slot1.contains("region = \"us\""));
        assert!(swapped_slot1.contains("ns.PricebookRealms[1] = book"));

        // Removing eu_pvp resets slot 1 back to placeholder when us_normal is current.
        let one_realm = vec![realm("us", "normal", "horde", true)];
        let report4 = place_realm_from_cache(
            &agio,
            &cache,
            &one_realm,
            ("us", "normal"),
            "horde",
            HouseChoice::ALL,
            &logger,
            &trace,
        );
        assert!(report4.any_written);
        assert!(report4.current_ok);
        assert!(report4.errors.is_empty());
        assert_eq!(
            fs::read_to_string(realms_addon.join("pricebook_realm_1.lua")).expect("reset slot1"),
            SLOT_PLACEHOLDER
        );

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn prune_realm_caches_deletes_unlisted_dirs_and_keeps_active() {
        let root = temp_root("prune");
        let kept = realm_cache_dir(&root, "us", "normal");
        let removed = realm_cache_dir(&root, "eu", "pvp");
        fs::create_dir_all(&kept).expect("kept");
        fs::create_dir_all(&removed).expect("removed");
        fs::write(kept.join("pricebook_houses.lua"), "keep").expect("kept file");
        fs::write(removed.join("pricebook_houses.lua"), "drop").expect("removed file");

        let logger = Logger::with_writer(Box::new(std::io::sink()));
        prune_realm_caches(&root, &[("us", "normal")], &logger, &TraceContext::new());

        assert!(kept.is_dir());
        assert!(!removed.exists());
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn slot_order_deduplicates_duplicates_and_never_overlaps_current() {
        let realms = vec![
            realm("us", "normal", "horde", true),
            realm("us", "normal", "alliance", false),
            realm("eu", "pvp", "alliance", false),
            realm("eu", "pvp", "horde", false),
            realm("tw", "normal", "horde", false),
        ];

        assert_eq!(
            slot_order(&realms, ("us", "normal")),
            vec![("eu", "pvp"), ("tw", "normal")]
        );
        assert_eq!(
            slot_order(&realms, ("eu", "pvp")),
            vec![("us", "normal"), ("tw", "normal")]
        );
    }

    #[test]
    fn place_realm_from_cache_resets_stale_slot_without_cache_and_keeps_matching_slot() {
        let root = temp_root("stale_slot");
        let addons = root.join("AddOns");
        let agio = addons.join("Agio");
        let realms_addon = addons.join(REALMS_FOLDER);
        let cache = root.join("cache");
        fs::create_dir_all(&agio).expect("agio");
        fs::create_dir_all(&realms_addon).expect("realms");
        fs::write(realms_addon.join(REALMS_TOC), "").expect("toc");

        // Slot 1 holds kr_normal, but configured slot 1 is eu_pvp (whose cache is missing).
        let stale_slot1 = "-- stale\nlocal book = {\n  region = \"kr\",\n  ruleset = \"normal\",\n}\nns.PricebookRealms[1] = book\n";
        fs::write(realms_addon.join("pricebook_realm_1.lua"), stale_slot1).expect("slot1");

        // Slot 2 already holds tw_normal and matches configured slot 2 (whose cache is also missing).
        let matching_slot2 = "-- existing\nlocal book = {\n  region = \"tw\",\n  ruleset = \"normal\",\n}\nns.PricebookRealms[2] = book\n";
        fs::write(realms_addon.join("pricebook_realm_2.lua"), matching_slot2).expect("slot2");

        let realms = vec![
            realm("us", "normal", "horde", true),
            realm("eu", "pvp", "alliance", false),
            realm("tw", "normal", "horde", false),
        ];
        let logger = Logger::with_writer(Box::new(std::io::sink()));
        let report = place_realm_from_cache(
            &agio,
            &cache,
            &realms,
            ("us", "normal"),
            "horde",
            HouseChoice::ALL,
            &logger,
            &TraceContext::new(),
        );

        assert!(report.any_written);
        assert!(report.current_ok);
        assert!(report.errors.is_empty());
        assert_eq!(
            fs::read_to_string(realms_addon.join("pricebook_realm_1.lua")).expect("slot1"),
            SLOT_PLACEHOLDER
        );
        assert_eq!(
            fs::read_to_string(realms_addon.join("pricebook_realm_2.lua")).expect("slot2"),
            matching_slot2
        );
        assert_eq!(
            fs::read_to_string(realms_addon.join("pricebook_realm_3.lua")).expect("slot3"),
            SLOT_PLACEHOLDER
        );

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn place_realm_from_cache_replaces_wrong_faction_active_with_empty_stub_when_uncached() {
        let root = temp_root("wrong_faction");
        let addons = root.join("AddOns");
        let agio = addons.join("Agio");
        let prices = addons.join(PRICES_FOLDER);
        let cache = root.join("cache");
        fs::create_dir_all(&agio).expect("agio");
        fs::create_dir_all(&prices).expect("prices");
        fs::write(prices.join(PRICES_TOC), "").expect("toc");

        let horde_active = "-- Generated\nlocal book = {\n  series = {\n    region = \"us\",\n    ruleset = \"normal\",\n    faction = \"horde\",\n  },\n}\nns.PricebookData = book\n";
        fs::write(prices.join("pricebook_active.lua"), horde_active).expect("active");

        let realms = vec![realm("us", "normal", "alliance", true)];
        let logger = Logger::with_writer(Box::new(std::io::sink()));

        // Switched to alliance on us_normal without alliance cache -> horde active file is replaced with EMPTY_ACTIVE_STUB.
        let report = place_realm_from_cache(
            &agio,
            &cache,
            &realms,
            ("us", "normal"),
            "alliance",
            HouseChoice::ALL,
            &logger,
            &TraceContext::new(),
        );
        assert!(report.any_written);
        assert!(report.current_ok);
        assert!(report.errors.is_empty());
        assert_eq!(
            fs::read_to_string(prices.join("pricebook_active.lua")).expect("active"),
            EMPTY_ACTIVE_STUB
        );

        // Matching existing active file is preserved when cache is absent.
        fs::write(prices.join("pricebook_active.lua"), horde_active).expect("active horde");
        let report_match = place_realm_from_cache(
            &agio,
            &cache,
            &realms,
            ("us", "normal"),
            "horde",
            HouseChoice::ALL,
            &logger,
            &TraceContext::new(),
        );
        assert!(!report_match.any_written);
        assert!(report_match.current_ok);
        assert_eq!(
            fs::read_to_string(prices.join("pricebook_active.lua")).expect("active"),
            horde_active
        );

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn place_realm_from_cache_records_failed_addon_write_as_not_current_ok() {
        let root = temp_root("write_failure");
        let addons = root.join("AddOns");
        let agio = addons.join("Agio");
        let prices = addons.join(PRICES_FOLDER);
        let cache = root.join("cache");
        fs::create_dir_all(&agio).expect("agio");
        fs::create_dir_all(&prices).expect("prices");
        fs::write(prices.join(PRICES_TOC), "").expect("toc");
        // Block active file write by placing a directory at its target path.
        fs::create_dir_all(prices.join("pricebook_active.lua")).expect("blocking dir");

        fs::create_dir_all(realm_cache_dir(&cache, "us", "normal")).expect("us cache");
        fs::write(
            realm_active_cache_path(&cache, "us", "normal", "horde"),
            "-- active us horde\n",
        )
        .expect("active");

        let realms = vec![realm("us", "normal", "horde", true)];
        let logger = Logger::with_writer(Box::new(std::io::sink()));
        let report = place_realm_from_cache(
            &agio,
            &cache,
            &realms,
            ("us", "normal"),
            "horde",
            HouseChoice::ALL,
            &logger,
            &TraceContext::new(),
        );

        assert!(!report.current_ok);
        assert!(!report.errors.is_empty());

        let _ = fs::remove_dir_all(&root);
    }
}
