//! Reads the wanted list Agio writes for "History on request" (contract `historyWanted`, version 1). Only
//! `AgioDB.historyWanted` is read; the rest of the SavedVariables file is skipped by the Lua reader.

use crate::luatable::{read_global_table, LuaError, LuaKey, LuaValue};
use std::collections::BTreeMap;
use std::path::Path;

pub const SAVED_VARIABLES_GLOBAL: &str = "AgioDB";
pub const WANTED_TABLE: &str = "historyWanted";
pub const SUPPORTED_VERSION: i64 = 1;

/// Why an item wants history. The ordering is the precedence: a larger value wins when accounts disagree.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Reason {
    Viewed,
    Relevant,
    Requested,
}

impl Reason {
    pub fn from_code(code: &str) -> Option<Self> {
        match code {
            "viewed" => Some(Self::Viewed),
            "relevant" => Some(Self::Relevant),
            "requested" => Some(Self::Requested),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct WantedList {
    pub items: BTreeMap<u64, Reason>,
    /// Entries skipped because the key or the code was not valid (counts only, never the values).
    pub skipped: usize,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WantedRead {
    /// No `historyWanted` table: an account whose Agio is older than 0.10.0.
    Absent,
    /// A version this app does not read. The whole list is ignored.
    UnknownVersion(Option<i64>),
    Found(WantedList),
}

/// Parses the `historyWanted` table of one SavedVariables file.
pub fn parse_wanted(src: &str) -> Result<WantedRead, LuaError> {
    let Some(db) = read_global_table(src, SAVED_VARIABLES_GLOBAL, Some(&[WANTED_TABLE]))? else {
        return Ok(WantedRead::Absent);
    };
    let Some(table) = db.get(WANTED_TABLE).and_then(LuaValue::as_table) else {
        return Ok(WantedRead::Absent);
    };
    let version = table.get("version").and_then(LuaValue::as_number);
    let version_int = version.and_then(|v| (v.fract() == 0.0).then_some(v as i64));
    if version_int != Some(SUPPORTED_VERSION) {
        return Ok(WantedRead::UnknownVersion(version_int));
    }

    let mut list = WantedList::default();
    let Some(items) = table.get("items").and_then(LuaValue::as_table) else {
        return Ok(WantedRead::Found(list));
    };
    for (key, value) in &items.entries {
        let id = match key {
            LuaKey::Int(id) if *id > 0 => *id as u64,
            _ => {
                list.skipped += 1;
                continue;
            }
        };
        match value.as_str().and_then(Reason::from_code) {
            Some(reason) => {
                list.items.insert(id, reason);
            }
            None => list.skipped += 1,
        }
    }
    Ok(WantedRead::Found(list))
}

/// Reads one account's SavedVariables file. A missing file is `Absent`.
pub fn read_wanted_file(path: &Path) -> Result<WantedRead, String> {
    match std::fs::read_to_string(path) {
        Ok(raw) => parse_wanted(&raw).map_err(|e| e.to_string()),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(WantedRead::Absent),
        Err(err) => Err(err.to_string()),
    }
}

/// The union of the wanted lists of all accounts, with the highest precedence per item.
pub fn merge(lists: &[WantedList]) -> BTreeMap<u64, Reason> {
    let mut merged: BTreeMap<u64, Reason> = BTreeMap::new();
    for list in lists {
        for (id, reason) in &list.items {
            merged
                .entry(*id)
                .and_modify(|current| {
                    if *reason > *current {
                        *current = *reason;
                    }
                })
                .or_insert(*reason);
        }
    }
    merged
}

#[cfg(test)]
mod tests {
    use super::*;

    const ACCOUNT_ONE: &str = include_str!("../tests/fixtures/historyWanted-account-one.lua");
    const ACCOUNT_TWO: &str = include_str!("../tests/fixtures/historyWanted-account-two.lua");
    const UNKNOWN_VERSION: &str =
        include_str!("../tests/fixtures/historyWanted-unknown-version.lua");
    const NO_TABLE: &str = include_str!("../tests/fixtures/historyWanted-no-table.lua");
    const BAD_ENTRIES: &str = include_str!("../tests/fixtures/historyWanted-bad-entries.lua");

    fn found(read: WantedRead) -> WantedList {
        match read {
            WantedRead::Found(list) => list,
            other => panic!("expected a list, got {other:?}"),
        }
    }

    #[test]
    fn reads_the_items_with_their_reasons() {
        let list = found(parse_wanted(ACCOUNT_ONE).expect("parses"));
        assert_eq!(list.items.get(&2589), Some(&Reason::Requested));
        assert_eq!(list.items.get(&6532), Some(&Reason::Relevant));
        assert_eq!(list.items.get(&19019), Some(&Reason::Viewed));
        assert_eq!(list.skipped, 0);
    }

    #[test]
    fn other_tables_before_and_after_do_not_leak_into_the_list() {
        let list = found(parse_wanted(ACCOUNT_ONE).expect("parses"));
        assert_eq!(
            list.items.len(),
            3,
            "the sample tables of the file are not wanted items"
        );
    }

    #[test]
    fn an_unknown_version_is_ignored_as_a_whole() {
        assert_eq!(
            parse_wanted(UNKNOWN_VERSION).expect("parses"),
            WantedRead::UnknownVersion(Some(2))
        );
    }

    #[test]
    fn a_missing_table_means_an_older_addon_not_an_error() {
        assert_eq!(parse_wanted(NO_TABLE).expect("parses"), WantedRead::Absent);
        assert_eq!(parse_wanted("").expect("parses"), WantedRead::Absent);
    }

    #[test]
    fn bad_keys_and_codes_are_skipped_and_counted_and_the_rest_is_kept() {
        let list = found(parse_wanted(BAD_ENTRIES).expect("parses"));
        assert_eq!(list.items.len(), 1, "only the valid entry remains");
        assert_eq!(list.items.get(&2589), Some(&Reason::Requested));
        assert_eq!(list.skipped, 4);
    }

    #[test]
    fn an_empty_items_table_is_a_list_with_no_items() {
        let src = "AgioDB = { [\"historyWanted\"] = { version = 1, writtenAt = 1, items = {} } }";
        let list = found(parse_wanted(src).expect("parses"));
        assert!(list.items.is_empty());
    }

    #[test]
    fn merge_keeps_the_highest_reason_across_accounts() {
        let one = found(parse_wanted(ACCOUNT_ONE).expect("one"));
        let two = found(parse_wanted(ACCOUNT_TWO).expect("two"));
        let merged = merge(&[one, two]);
        assert_eq!(
            merged.get(&2589),
            Some(&Reason::Requested),
            "requested beats relevant"
        );
        assert_eq!(merged.get(&6532), Some(&Reason::Relevant));
        assert_eq!(merged.get(&19019), Some(&Reason::Viewed));
        assert_eq!(
            merged.get(&44444),
            Some(&Reason::Viewed),
            "an item from account two only"
        );
        assert_eq!(merged.len(), 4, "one item in both accounts counts once");
    }

    #[test]
    fn precedence_is_requested_then_relevant_then_viewed() {
        assert!(Reason::Requested > Reason::Relevant);
        assert!(Reason::Relevant > Reason::Viewed);
    }
}
