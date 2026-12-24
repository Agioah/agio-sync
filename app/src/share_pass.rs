//! Shares the prices of the player's own Full Scans with the Vault (optional, `share_price_updates`). It reads the last
//! Full Scan of each house from `AgioDB.houseLatest` and `AgioDB.houseFullScan`, and uploads only the prices that
//! changed since the last accepted upload. Searches and single readings are never sent, and nothing in a payload names
//! a character or an account.

use crate::luatable::{read_global_table, LuaError, LuaKey, LuaValue};
use crate::settings::AppSettings;
use crate::AppState;
use agio_sync_core::config::SecretToken;
use agio_sync_core::logging::{Logger, TraceContext};
use agio_sync_core::scans::{
    ScanClient, ScanDeltaState, ScanError, ScanHouseKey, ScanItem, ScanPayload,
    MAX_ITEMS_PER_UPLOAD, MAX_ITEM_PRICE_COPPER, SCAN_SCHEMA, SCAN_SCHEMA_VERSION,
};
use chrono::{DateTime, SecondsFormat, Utc};
use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::sync::PoisonError;
use std::time::{Instant, SystemTime};
use tauri::{AppHandle, Manager};

pub const STATE_FILENAME: &str = "scan_upload_state.json";
/// The server gets the prices of Blizzard every hour, so an older scan adds nothing and is not sent.
const MAX_SCAN_AGE_SECS: i64 = 3600;
/// How far ahead of this PC's clock a scan may be.
const MAX_CLOCK_SKEW_SECS: i64 = 5 * 60;

/// The size and the modification time of a SavedVariables file: the same pair means the same content.
pub type FileStamp = (u64, SystemTime);

/// The files already handled in this run of the app, so an unchanged file is not parsed again every 30 minutes.
#[derive(Debug, Default)]
pub struct ShareMemory {
    handled: HashMap<PathBuf, FileStamp>,
}

/// The last Full Scan of one house.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HouseScan {
    pub house: ScanHouseKey,
    pub at_unix: i64,
    pub items: Vec<ScanItem>,
}

/// Sharing runs only when it is on and the player was told about it (the wizard, the notice or Options).
pub fn is_allowed(settings: &AppSettings) -> bool {
    settings.share_price_updates && settings.share_notice_seen
}

/// `<region>.<ruleset>.<house>`, the bucket name of the addon.
fn parse_house(name: &str) -> Option<ScanHouseKey> {
    let mut parts = name.split('.');
    let (region, ruleset, faction) = (parts.next()?, parts.next()?, parts.next()?);
    if parts.next().is_some() || [region, ruleset, faction].contains(&"") {
        return None;
    }
    Some(ScanHouseKey {
        region: region.to_owned(),
        ruleset: ruleset.to_owned(),
        faction: faction.to_owned(),
    })
}

/// The item id of a bucket key. A random-enchant variant (`i:<id>:<suffix>`) is not the price of its base item: `None`.
fn item_id(key: &LuaKey) -> Option<u32> {
    match key {
        LuaKey::Int(id) => u32::try_from(*id).ok(),
        LuaKey::Str(text) => text.strip_prefix("i:")?.parse().ok(),
    }
    .filter(|id| *id > 0)
}

/// The price of an entry (`<copper>:<time>`) that the Full Scan at `scan_unix` wrote. An absence (`-:<time>`) and a
/// reading of another moment are `None`.
fn scanned_price(entry: &str, scan_unix: i64) -> Option<u64> {
    let (copper, at) = entry.split_once(':')?;
    if at.parse::<f64>().ok()? as i64 != scan_unix {
        return None;
    }
    let copper = copper.parse::<f64>().ok()?;
    (copper >= 1.0 && copper <= MAX_ITEM_PRICE_COPPER as f64).then_some(copper as u64)
}

/// The last Full Scan of every house in one SavedVariables file.
pub fn parse_scans(src: &str) -> Result<Vec<HouseScan>, LuaError> {
    let Some(db) = read_global_table(src, "AgioDB", Some(&["houseLatest", "houseFullScan"]))?
    else {
        return Ok(Vec::new());
    };
    let (Some(latest), Some(full_scans)) = (
        db.get("houseLatest").and_then(LuaValue::as_table),
        db.get("houseFullScan").and_then(LuaValue::as_table),
    ) else {
        return Ok(Vec::new());
    };
    let mut scans = Vec::new();
    for (key, at) in &full_scans.entries {
        let LuaKey::Str(name) = key else { continue };
        let (Some(house), Some(at), Some(bucket)) = (
            parse_house(name),
            at.as_number(),
            latest.get(name).and_then(LuaValue::as_table),
        ) else {
            continue;
        };
        let at_unix = at as i64;
        // A map, so an item stored under both key forms counts once.
        let prices: BTreeMap<u32, u64> = bucket
            .entries
            .iter()
            .filter_map(|(key, entry)| {
                Some((item_id(key)?, scanned_price(entry.as_str()?, at_unix)?))
            })
            .collect();
        scans.push(HouseScan {
            house,
            at_unix,
            items: prices
                .into_iter()
                .map(|(item_id, price)| ScanItem { item_id, price })
                .collect(),
        });
    }
    Ok(scans)
}

/// The newest scan of each house across the accounts.
pub fn newest_per_house(scans: Vec<HouseScan>) -> Vec<HouseScan> {
    let mut newest: BTreeMap<ScanHouseKey, HouseScan> = BTreeMap::new();
    for scan in scans {
        match newest.get(&scan.house) {
            Some(known) if known.at_unix >= scan.at_unix => {}
            _ => {
                newest.insert(scan.house.clone(), scan);
            }
        }
    }
    newest.into_values().collect()
}

/// What one pass did, for the log.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ShareReport {
    pub scans: usize,
    pub uploads: usize,
    pub items: usize,
    /// A failure that a later pass tries again: the files must be read again then.
    pub retry: bool,
}

/// Uploads the changed prices of each scan through `upload` and records what was accepted in `state`.
pub fn share_scans(
    scans: &[HouseScan],
    state: &mut ScanDeltaState,
    now_unix: i64,
    mut upload: impl FnMut(&HouseScan, Vec<ScanItem>) -> Result<(), ScanError>,
    mut on_error: impl FnMut(&HouseScan, &ScanError),
) -> ShareReport {
    let mut report = ShareReport::default();
    for scan in scans {
        let key = scan.house.as_key();
        let age = now_unix - scan.at_unix;
        if !(-MAX_CLOCK_SKEW_SECS..=MAX_SCAN_AGE_SECS).contains(&age)
            || state.is_handled(&key, scan.at_unix)
        {
            continue;
        }
        report.scans += 1;
        let delta = state.compute_delta(&key, &scan.items);
        let mut done = true;
        for chunk in delta.chunks(MAX_ITEMS_PER_UPLOAD) {
            match upload(scan, chunk.to_vec()) {
                Ok(()) => {
                    state.record_accepted(&key, chunk);
                    report.uploads += 1;
                    report.items += chunk.len();
                }
                Err(err) => {
                    on_error(scan, &err);
                    done = err.is_permanent();
                    break;
                }
            }
        }
        if done {
            state.mark_handled(&key, scan.at_unix);
        } else {
            // The server or the network is failing: the other houses would fail too.
            report.retry = true;
            break;
        }
    }
    report
}

/// The `## Version:` of the installed addon.
fn addon_version(addon_dir: &Path) -> Option<String> {
    let toc = std::fs::read(addon_dir.join("Agio.toc")).ok()?;
    String::from_utf8_lossy(&toc)
        .lines()
        .find_map(|line| line.trim().strip_prefix("## Version:"))
        .map(|version| version.trim().to_owned())
        .filter(|version| !version.is_empty())
}

fn stamp_of(path: &Path) -> Option<FileStamp> {
    let meta = std::fs::metadata(path).ok()?;
    Some((meta.len(), meta.modified().ok()?))
}

/// The SavedVariables files that changed since they were last handled.
fn changed_files(
    forever: &Path,
    memory: &ShareMemory,
) -> std::io::Result<Vec<(PathBuf, FileStamp)>> {
    Ok(std::fs::read_dir(forever.join("WTF").join("Account"))?
        .flatten()
        .map(|entry| entry.path().join("SavedVariables").join("Agio.lua"))
        .filter_map(|file| stamp_of(&file).map(|stamp| (file, stamp)))
        .filter(|(file, stamp)| memory.handled.get(file) != Some(stamp))
        .collect())
}

/// Runs one share pass. Passes are serialized. Every problem is logged and none reaches the sync result.
pub fn run(app: &AppHandle, trigger: &'static str) {
    let state = app.state::<AppState>();
    let logger = &state.logger;
    let trace = TraceContext::new();
    let started = Instant::now();
    let mut memory = state.share.lock().unwrap_or_else(PoisonError::into_inner);
    let elapsed = || u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
    match pass(app, logger, &trace, &mut memory) {
        Ok(Some(report)) => logger.info(
            "share",
            "share_pass_done",
            &trace,
            elapsed(),
            serde_json::json!({
                "trigger": trigger,
                "scans": report.scans,
                "uploads": report.uploads,
                "items": report.items,
                "retry": report.retry,
            }),
        ),
        Ok(None) => logger.debug(
            "share",
            "share_pass_nothing_new",
            &trace,
            elapsed(),
            serde_json::json!({ "trigger": trigger }),
        ),
        Err(reason) => logger.info(
            "share",
            "share_pass_skipped",
            &trace,
            elapsed(),
            serde_json::json!({ "trigger": trigger, "reason": reason }),
        ),
    }
}

/// `None`: no SavedVariables file changed since the last pass.
fn pass(
    app: &AppHandle,
    logger: &Logger,
    trace: &TraceContext,
    memory: &mut ShareMemory,
) -> Result<Option<ShareReport>, String> {
    let settings = crate::commands::read_settings(app)?;
    // A guest has no account or key, and the Vault takes no scans from a guest: nothing is sent, and it is not an error.
    if crate::activation::read_guest_flag(app) {
        return Err("guest_no_sharing".to_owned());
    }
    if !is_allowed(&settings) {
        return Err("sharing_off".to_owned());
    }
    let addon_dir =
        crate::detect::effective_addon_dir(&settings.output_dir).ok_or("addon_folder_not_found")?;
    let forever = crate::detect::forever_dir_of(&addon_dir).ok_or("addon_folder_not_recognized")?;
    let files = changed_files(&forever, memory).map_err(|e| format!("accounts_unreadable: {e}"))?;
    if files.is_empty() {
        return Ok(None);
    }
    let (token, machine_id) =
        crate::activation::bridge_credentials(app).ok_or("device_not_activated")?;
    let token = SecretToken::new(token).map_err(|e| e.to_string())?;
    let addon_version = addon_version(&addon_dir).ok_or("addon_version_unreadable")?;
    let base = crate::endpoint::server_url().map_err(|e| e.to_string())?;
    let client = ScanClient::new(&base).map_err(|e| e.to_string())?;

    let mut scans = Vec::new();
    let mut read = Vec::new();
    for (file, stamp) in files {
        let parsed = std::fs::read_to_string(&file)
            .map_err(|e| e.to_string())
            .and_then(|src| parse_scans(&src).map_err(|e| e.to_string()));
        match parsed {
            Ok(found) => {
                scans.extend(found);
                read.push((file, stamp));
            }
            Err(err) => logger.warn(
                "share",
                "share_file_unreadable",
                trace,
                0,
                serde_json::json!({ "error": err }),
            ),
        }
    }

    let state_path = crate::paths::local_dir(app)?.join(STATE_FILENAME);
    let mut state = ScanDeltaState::load_from_path(&state_path).unwrap_or_else(|err| {
        logger.warn(
            "share",
            "share_state_unreadable",
            trace,
            0,
            serde_json::json!({ "error": err.to_string(), "effect": "every price is sent again" }),
        );
        ScanDeltaState::default()
    });
    let before = state.clone();
    let report = share_scans(
        &newest_per_house(scans),
        &mut state,
        Utc::now().timestamp(),
        |scan, items| {
            // The addon stores one time per Full Scan, so the scan starts and ends at it.
            let at = DateTime::from_timestamp(scan.at_unix, 0)
                .ok_or_else(|| ScanError::InvalidPayload("scan time".to_owned()))?
                .to_rfc3339_opts(SecondsFormat::Secs, true);
            let payload = ScanPayload {
                schema: SCAN_SCHEMA.to_owned(),
                version: SCAN_SCHEMA_VERSION,
                region: scan.house.region.clone(),
                ruleset: scan.house.ruleset.clone(),
                faction: scan.house.faction.clone(),
                scan_started_at: at.clone(),
                scan_ended_at: at,
                app_version: crate::update::RUNNING_VERSION.to_owned(),
                addon_version: addon_version.clone(),
                items,
            };
            client
                .upload_scan(
                    &token,
                    &machine_id,
                    &payload,
                    &trace.child_span(),
                    Some(logger),
                )
                .map(|_| ())
        },
        |scan, err| {
            logger.warn(
                "share",
                "share_upload_failed",
                trace,
                0,
                serde_json::json!({
                    "house": scan.house.as_key(),
                    "error": err.to_string(),
                    "retry": !err.is_permanent(),
                }),
            );
        },
    );
    if state != before {
        state
            .save_to_path(&state_path, logger, trace)
            .map_err(|e| format!("state_write_failed: {e}"))?;
    }
    if !report.retry {
        memory.handled.extend(read);
    }
    Ok(Some(report))
}

#[cfg(test)]
mod tests {
    use super::*;

    const SAVED: &str = r#"
AgioDB = {
    ["uiLanguage"] = "es",
    ["houseLatest"] = {
        ["us.roleplay_pvp.horde"] = {
            ["i:2589"] = "150:1000",
            [4306] = "420:1000",
            ["i:777:42"] = "9900:1000",
            ["i:858"] = "-:1000",
            ["i:929"] = "80:1005",
        },
        ["us.roleplay_pvp.neutral"] = { ["i:2589"] = "999:900" },
    },
    ["houseFullScan"] = { ["us.roleplay_pvp.horde"] = 1000 },
}
"#;

    fn item(item_id: u32, price: u64) -> ScanItem {
        ScanItem { item_id, price }
    }

    fn scan(faction: &str, at_unix: i64, items: Vec<ScanItem>) -> HouseScan {
        HouseScan {
            house: ScanHouseKey {
                region: "us".to_owned(),
                ruleset: "normal".to_owned(),
                faction: faction.to_owned(),
            },
            at_unix,
            items,
        }
    }

    #[test]
    fn only_the_prices_of_the_full_scan_are_read() {
        let scans = parse_scans(SAVED).expect("parses");
        assert_eq!(scans.len(), 1, "a house with no Full Scan is not shared");
        assert_eq!(scans[0].house.as_key(), "us:roleplay_pvp:horde");
        assert_eq!(scans[0].at_unix, 1000);
        // Not the variant, the absence, nor the search made after the scan.
        assert_eq!(scans[0].items, vec![item(2589, 150), item(4306, 420)]);
    }

    #[test]
    fn a_file_without_scans_has_nothing_to_share() {
        assert!(parse_scans("AgioDB = {}").expect("parses").is_empty());
        assert!(parse_scans("").expect("parses").is_empty());
    }

    #[test]
    fn the_newest_scan_of_a_house_wins_across_accounts() {
        let newest = newest_per_house(vec![
            scan("horde", 10, vec![item(1, 1)]),
            scan("horde", 20, vec![item(1, 2)]),
            scan("alliance", 5, vec![]),
        ]);
        let times: Vec<i64> = newest.iter().map(|s| s.at_unix).collect();
        assert_eq!(times, vec![5, 20]);
    }

    #[test]
    fn a_scan_is_sent_once_and_the_next_one_sends_only_its_changes() {
        let mut state = ScanDeltaState::default();
        let mut sent = Vec::new();
        let mut share = |scans: &[HouseScan], state: &mut ScanDeltaState| {
            share_scans(
                scans,
                state,
                1_100,
                |_, items| {
                    sent.push(items);
                    Ok(())
                },
                |_, err| panic!("unexpected {err}"),
            )
        };
        let first = [scan("horde", 1_000, vec![item(1, 10), item(2, 20)])];
        assert_eq!(share(&first, &mut state).items, 2);
        assert_eq!(share(&first, &mut state), ShareReport::default());
        let second = [scan("horde", 1_050, vec![item(1, 10), item(2, 25)])];
        assert_eq!(share(&second, &mut state).items, 1);
        let same = [scan("horde", 1_090, vec![item(1, 10), item(2, 25)])];
        assert_eq!(share(&same, &mut state).uploads, 0);
        assert_eq!(
            sent,
            vec![vec![item(1, 10), item(2, 20)], vec![item(2, 25)]]
        );
    }

    #[test]
    fn old_and_future_scans_are_not_sent() {
        let now = 10 * MAX_SCAN_AGE_SECS;
        let scans = [
            scan("horde", now - MAX_SCAN_AGE_SECS - 1, vec![item(1, 1)]),
            scan("alliance", now + MAX_CLOCK_SKEW_SECS + 1, vec![item(1, 1)]),
        ];
        let report = share_scans(
            &scans,
            &mut ScanDeltaState::default(),
            now,
            |_, _| panic!("nothing to send"),
            |_, _| {},
        );
        assert_eq!(report, ShareReport::default());
    }

    #[test]
    fn a_passing_failure_is_tried_again_and_a_permanent_one_is_not() {
        let scans = [scan("horde", 1_000, vec![item(1, 10)])];
        let mut state = ScanDeltaState::default();
        let fail = |state: &mut ScanDeltaState, err: fn() -> ScanError| {
            share_scans(&scans, state, 1_000, |_, _| Err(err()), |_, _| {})
        };
        assert!(fail(&mut state, || ScanError::RateLimited).retry);
        assert!(!state.is_handled("us:normal:horde", 1_000));
        assert!(!fail(&mut state, || ScanError::Banned).retry);
        assert!(state.is_handled("us:normal:horde", 1_000));
    }

    #[test]
    fn nothing_is_shared_before_the_player_was_told_or_once_it_is_off() {
        let mut settings = AppSettings::default();
        assert!(settings.share_price_updates, "on by default");
        assert!(!is_allowed(&settings), "not before the notice");
        settings.share_notice_seen = true;
        assert!(is_allowed(&settings));
        settings.share_price_updates = false;
        assert!(!is_allowed(&settings));
    }
}
