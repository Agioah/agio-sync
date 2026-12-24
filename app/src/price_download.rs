//! Reads what the player chose in the addon for Agio Sync to download: `AgioDB.priceDownload` (contract version 1) in
//! the SavedVariables file of every WoW account. Only that table is read; the rest of the file is skipped by the Lua
//! reader. The choices of the accounts are merged to the widest one (see `download_choice::merge`).
//!
//! An account without the table, or with a version this app does not read, has no choice: it does not take part in the
//! merge. When no account has a choice, the defaults apply. A value that is not valid gives the default for that setting
//! only. The fallbacks are counted and logged once per pass, never per value. An account whose file cannot be read keeps
//! the choice it had before, as the wanted list does.

use crate::detect::opaque_account_id;
use crate::history_wanted::SAVED_VARIABLES_GLOBAL;
use crate::luatable::{read_global_table, LuaError, LuaTable, LuaValue};
use crate::AppState;
use agio_sync_core::download_choice::{
    merge, DownloadChoice, HistoryItems, HistoryRange, HouseChoice,
};
use agio_sync_core::logging::{Logger, TraceContext};
use serde_json::json;
use std::collections::{BTreeSet, HashMap};
use std::path::{Path, PathBuf};

pub const DOWNLOAD_TABLE: &str = "priceDownload";
pub const SUPPORTED_VERSION: i64 = 1;

/// What one account's file says.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AccountChoice {
    /// No `priceDownload` table: the addon has no choice for this account yet (or is older).
    Absent,
    /// A version this app does not read.
    UnknownVersion(Option<i64>),
    /// The choice, and how many of its values were not valid (each one fell back to its default).
    Found {
        choice: DownloadChoice,
        invalid: usize,
    },
}

/// Parses the `priceDownload` table of one SavedVariables file.
pub fn parse_download(src: &str) -> Result<AccountChoice, LuaError> {
    let Some(db) = read_global_table(src, SAVED_VARIABLES_GLOBAL, Some(&[DOWNLOAD_TABLE]))? else {
        return Ok(AccountChoice::Absent);
    };
    let Some(table) = db.get(DOWNLOAD_TABLE).and_then(LuaValue::as_table) else {
        return Ok(AccountChoice::Absent);
    };
    let version = table.get("version").and_then(LuaValue::as_number);
    let version_int = version.and_then(|v| (v.fract() == 0.0).then_some(v as i64));
    if version_int != Some(SUPPORTED_VERSION) {
        return Ok(AccountChoice::UnknownVersion(version_int));
    }

    let defaults = DownloadChoice::default();
    let mut invalid = 0;
    let range = match table.get("historyRange") {
        None => defaults.range,
        Some(value) => value
            .as_str()
            .and_then(HistoryRange::from_code)
            .unwrap_or_else(|| {
                invalid += 1;
                defaults.range
            }),
    };
    let items = match table.get("historyItems") {
        None => defaults.items,
        Some(value) => value
            .as_str()
            .and_then(HistoryItems::from_code)
            .unwrap_or_else(|| {
                invalid += 1;
                defaults.items
            }),
    };
    let houses = match table.get("houses") {
        None => defaults.houses,
        Some(value) => match value.as_table() {
            Some(houses) => HouseChoice {
                neutral: house_flag(houses, "neutral", defaults.houses.neutral, &mut invalid),
                other: house_flag(houses, "other", defaults.houses.other, &mut invalid),
            },
            None => {
                invalid += 1;
                defaults.houses
            }
        },
    };
    Ok(AccountChoice::Found {
        choice: DownloadChoice {
            range,
            items,
            houses,
        },
        invalid,
    })
}

fn house_flag(houses: &LuaTable, key: &str, default: bool, invalid: &mut usize) -> bool {
    match houses.get(key) {
        None => default,
        Some(LuaValue::Bool(on)) => *on,
        Some(_) => {
            *invalid += 1;
            default
        }
    }
}

/// Reads one account's file. A file that does not exist is `Ok(None)`: the account has no Agio and drops out.
fn read_account_file(path: &Path) -> Result<Option<AccountChoice>, String> {
    match std::fs::read_to_string(path) {
        Ok(raw) => parse_download(&raw)
            .map(Some)
            .map_err(|err| err.to_string()),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(err) => Err(err.to_string()),
    }
}

/// What one read found: the merged choice and the counts behind it. Logs carry counts and opaque ids only.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct ChoiceRead {
    pub choice: DownloadChoice,
    /// Accounts whose choice is in the merge (read now, or kept from an earlier read). Zero: the defaults apply.
    pub accounts: usize,
    /// Accounts without the table: no choice, not in the merge.
    pub absent: usize,
    /// Accounts whose version is not read: no choice, not in the merge.
    pub unknown_version: usize,
    /// Accounts whose file could not be read in this pass: their previous choice is kept.
    pub unreadable: usize,
    /// Values that were not valid, across the accounts read in this pass.
    pub invalid_values: usize,
    /// The `WTF\Account` folder could not be read in this pass (the kind of error): the choices read before are kept.
    pub folder_error: Option<std::io::ErrorKind>,
}

/// The merge of the choices kept from earlier reads, for a pass that could not read the accounts.
fn kept_choices(last_good: &HashMap<String, DownloadChoice>, mut read: ChoiceRead) -> ChoiceRead {
    let choices: Vec<DownloadChoice> = last_good.values().copied().collect();
    read.accounts = choices.len();
    read.choice = merge(&choices);
    read
}

/// Reads every account under `<forever>\WTF\Account`. `last_good` keeps each account's effective choice between passes.
/// When the folder cannot be read, nothing is dropped: the choices kept from earlier reads still apply.
pub fn read_all(
    forever: Option<&Path>,
    last_good: &mut HashMap<String, DownloadChoice>,
) -> ChoiceRead {
    let mut read = ChoiceRead::default();
    let Some(folder) = forever.map(|f| f.join("WTF").join("Account")) else {
        return kept_choices(last_good, read);
    };
    let entries = match std::fs::read_dir(&folder) {
        Ok(entries) => entries,
        Err(err) => {
            read.folder_error = Some(err.kind());
            return kept_choices(last_good, read);
        }
    };

    let mut present: BTreeSet<String> = BTreeSet::new();
    for entry in entries.flatten() {
        let folder = entry.file_name().to_string_lossy().into_owned();
        let account = opaque_account_id(&folder);
        let file: PathBuf = entry.path().join("SavedVariables").join("Agio.lua");
        match read_account_file(&file) {
            Ok(None) => {}
            Ok(Some(AccountChoice::Found { choice, invalid })) => {
                read.invalid_values += invalid;
                present.insert(account.clone());
                last_good.insert(account, choice);
            }
            Ok(Some(AccountChoice::Absent)) => {
                read.absent += 1;
                present.insert(account.clone());
                last_good.remove(&account);
            }
            Ok(Some(AccountChoice::UnknownVersion(_))) => {
                read.unknown_version += 1;
                present.insert(account.clone());
                last_good.remove(&account);
            }
            Err(_) => {
                read.unreadable += 1;
                present.insert(account);
            }
        }
    }
    last_good.retain(|account, _| present.contains(account));

    kept_choices(last_good, read)
}

/// Logs one read: one `info` line with the applied values, and one `warn` line when a fallback happened. Called once per
/// pass by the pass that applies the choice.
pub fn log_read(logger: &Logger, trace: &TraceContext, source: &str, read: &ChoiceRead) {
    if let Some(kind) = read.folder_error {
        logger.warn(
            "price_download",
            "download_accounts_unreadable",
            trace,
            0,
            json!({
                "source": source,
                "error_kind": format!("{kind:?}"),
                "kept_accounts": read.accounts,
            }),
        );
    }
    if read.invalid_values > 0 || read.unknown_version > 0 || read.unreadable > 0 {
        logger.warn(
            "price_download",
            "price_download_fallbacks",
            trace,
            0,
            json!({
                "source": source,
                "invalid_values": read.invalid_values,
                "unknown_version_accounts": read.unknown_version,
                "unreadable_accounts": read.unreadable,
            }),
        );
    }
    logger.info(
        "price_download",
        "price_download_applied",
        trace,
        0,
        json!({
            "source": source,
            "history_range": read.choice.range.code(),
            "history_items": read.choice.items.code(),
            "neutral": read.choice.houses.neutral,
            "other": read.choice.houses.other,
            "accounts_read": read.accounts,
            "accounts_without_table": read.absent,
        }),
    );
}

/// The choice one pass applies: reads the accounts, keeps the last good values of the unreadable ones, and logs once.
pub fn for_pass(
    state: &AppState,
    forever: Option<&Path>,
    trace: &TraceContext,
    source: &str,
) -> DownloadChoice {
    let read = match state.download_choice.lock() {
        Ok(mut last_good) => read_all(forever, &mut last_good),
        Err(_) => {
            state.logger.error(
                "price_download",
                "download_choice_lock_poisoned",
                trace,
                0,
                json!({ "source": source }),
            );
            return DownloadChoice::default();
        }
    };
    log_read(&state.logger, trace, source, &read);
    read.choice
}

/// The choice for the settings view: the same read as a pass, without the log lines.
pub fn for_display(state: &AppState, forever: Option<&Path>) -> Result<ChoiceRead, String> {
    let mut last_good = state
        .download_choice
        .lock()
        .map_err(|_| "download_choice_lock_poisoned".to_owned())?;
    Ok(read_all(forever, &mut last_good))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn account(table: &str) -> String {
        format!("AgioDB = {{\n  [\"priceDownload\"] = {{ {table} }},\n}}\n")
    }

    fn found(src: &str) -> (DownloadChoice, usize) {
        match parse_download(src).expect("parses") {
            AccountChoice::Found { choice, invalid } => (choice, invalid),
            other => panic!("expected a choice, got {other:?}"),
        }
    }

    #[test]
    fn reads_every_value_of_the_contract() {
        let src = account(
            "version = 1, historyRange = \"90D\", historyItems = \"all\", houses = { neutral = false, other = true }",
        );
        let (choice, invalid) = found(&src);
        assert_eq!(invalid, 0);
        assert_eq!(choice.range, HistoryRange::Days90);
        assert_eq!(choice.items, HistoryItems::All);
        assert_eq!(
            choice.houses,
            HouseChoice {
                neutral: false,
                other: true
            }
        );
    }

    #[test]
    fn the_example_of_the_contract_is_the_default_choice() {
        let src = account(
            "version = 1, historyRange = \"30D\", historyItems = \"own\", houses = { neutral = true, other = false }",
        );
        assert_eq!(found(&src), (DownloadChoice::default(), 0));
    }

    #[test]
    fn a_missing_table_or_a_file_without_agio_db_is_absent() {
        assert_eq!(
            parse_download("AgioDB = { [\"historyWanted\"] = { version = 1 } }").expect("parses"),
            AccountChoice::Absent
        );
        assert_eq!(parse_download("").expect("parses"), AccountChoice::Absent);
    }

    #[test]
    fn an_unknown_or_missing_version_is_not_read() {
        assert_eq!(
            parse_download(&account("version = 2, historyRange = \"7D\"")).expect("parses"),
            AccountChoice::UnknownVersion(Some(2))
        );
        assert_eq!(
            parse_download(&account("historyRange = \"7D\"")).expect("parses"),
            AccountChoice::UnknownVersion(None)
        );
    }

    #[test]
    fn invalid_values_fall_back_one_by_one_and_are_counted() {
        let src = account(
            "version = 1, historyRange = \"1d\", historyItems = \"all\", houses = { neutral = \"yes\", other = true }",
        );
        let (choice, invalid) = found(&src);
        assert_eq!(invalid, 2, "the range and the neutral flag are not valid");
        assert_eq!(
            choice.range,
            HistoryRange::DEFAULT,
            "range falls back to 30D"
        );
        assert_eq!(
            choice.items,
            HistoryItems::All,
            "the valid items value is kept"
        );
        assert!(choice.houses.neutral, "neutral falls back to on");
        assert!(choice.houses.other, "the valid flag is kept");
    }

    #[test]
    fn houses_that_is_not_a_table_counts_once_and_gives_the_house_defaults() {
        let (choice, invalid) = found(&account("version = 1, houses = true"));
        assert_eq!(invalid, 1);
        assert_eq!(choice.houses, HouseChoice::default());
    }

    #[test]
    fn a_missing_value_is_the_default_and_not_a_fallback() {
        let (choice, invalid) = found(&account("version = 1"));
        assert_eq!(invalid, 0);
        assert_eq!(choice, DownloadChoice::default());
    }

    #[test]
    fn the_widest_choice_of_the_accounts_is_applied() {
        let one = found(&account(
            "version = 1, historyRange = \"7D\", historyItems = \"own\", houses = { neutral = false, other = true }",
        ))
        .0;
        let two = found(&account(
            "version = 1, historyRange = \"60D\", historyItems = \"all\", houses = { neutral = true, other = false }",
        ))
        .0;
        let merged = merge(&[one, two]);
        assert_eq!(merged.range, HistoryRange::Days60);
        assert_eq!(merged.items, HistoryItems::All);
        assert_eq!(
            merged.houses,
            HouseChoice {
                neutral: true,
                other: true
            }
        );
    }

    #[test]
    fn a_read_without_a_folder_is_the_default_choice() {
        let mut last_good = HashMap::new();
        let read = read_all(None, &mut last_good);
        assert_eq!(read.choice, DownloadChoice::default());
        assert_eq!(read.accounts, 0);
    }

    #[test]
    fn an_unreadable_account_folder_keeps_the_last_good_choice() {
        let root =
            std::env::temp_dir().join(format!("agio-download-missing-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let kept = DownloadChoice {
            range: HistoryRange::Days14,
            ..DownloadChoice::default()
        };
        let mut last_good = HashMap::new();
        last_good.insert("ACC1".to_owned(), kept);

        let read = read_all(Some(&root), &mut last_good);
        assert_eq!(read.folder_error, Some(std::io::ErrorKind::NotFound));
        assert_eq!(
            read.choice.range,
            HistoryRange::Days14,
            "the kept choice still applies"
        );
        assert_eq!(read.accounts, 1);
        assert_eq!(last_good.len(), 1, "the kept choice is not dropped");
    }

    #[test]
    fn download_accounts_are_read_from_the_wtf_tree_and_merged() {
        let root = std::env::temp_dir().join(format!("agio-download-read-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let accounts = root.join("WTF").join("Account");
        let one = accounts.join("ACC1").join("SavedVariables");
        let two = accounts.join("ACC2").join("SavedVariables");
        std::fs::create_dir_all(&one).expect("account one");
        std::fs::create_dir_all(&two).expect("account two");
        std::fs::write(
            one.join("Agio.lua"),
            account("version = 1, historyRange = \"14D\", houses = { other = true }"),
        )
        .expect("file one");
        std::fs::write(two.join("Agio.lua"), "AgioDB = {}").expect("file two");

        let mut last_good = HashMap::new();
        let read = read_all(Some(&root), &mut last_good);
        assert_eq!(read.accounts, 1, "only the account with a choice is merged");
        assert_eq!(read.absent, 1, "the account without a table is counted");
        assert_eq!(read.choice.range, HistoryRange::Days14);
        assert!(read.choice.houses.other);
        let _ = std::fs::remove_dir_all(&root);
    }
}
