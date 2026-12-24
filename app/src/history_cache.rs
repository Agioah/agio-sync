//! The history cache: per item, the packed history string, the UTC day it was fetched, and the house it is for.
//! It lives in the app's local data folder, never in the addon folder. Entries are not removed by age; an item
//! that leaves the wanted list only leaves `pricebook_history.lua` (Q15).

use chrono::{DateTime, NaiveDate, Utc};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fs;
use std::path::Path;

pub const CACHE_FILENAME: &str = "history_cache.json";
const CACHE_VERSION: u32 = 1;
const SECONDS_PER_DAY: i64 = 86_400;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CachedItem {
    /// The packed string of the server: `<hourly>|<daily>`.
    pub packed: String,
    /// The UTC day (days since 1970-01-01) the entry was fetched.
    pub fetched_day: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HistoryCache {
    pub version: u32,
    /// The house the entries are for, `region/ruleset/faction`.
    pub house: String,
    pub items: BTreeMap<u64, CachedItem>,
    /// The item ids that the last written `pricebook_history.lua` contained. Used to tell a new item from a refresh.
    pub written: Vec<u64>,
    /// The newest day of the last server answer, for the file header.
    #[serde(default)]
    pub as_of_date: Option<String>,
}

impl Default for HistoryCache {
    fn default() -> Self {
        Self {
            version: CACHE_VERSION,
            house: String::new(),
            items: BTreeMap::new(),
            written: Vec::new(),
            as_of_date: None,
        }
    }
}

/// The UTC day number of an instant.
pub fn utc_day(now: DateTime<Utc>) -> i64 {
    now.timestamp().div_euclid(SECONDS_PER_DAY)
}

/// The UTC day number of a `YYYY-MM-DD` date (a bundle's `built_utc_day`), or `None` when it is not one.
pub fn day_index_of(date: &str) -> Option<i64> {
    let day = NaiveDate::parse_from_str(date, "%Y-%m-%d").ok()?;
    let epoch = NaiveDate::from_ymd_opt(1970, 1, 1)?;
    Some((day - epoch).num_days())
}

impl HistoryCache {
    /// Reads the cache. A missing file is an empty cache; a damaged one is an error the caller logs.
    pub fn load(path: &Path) -> Result<Self, String> {
        match fs::read_to_string(path) {
            Ok(raw) => {
                let cache: Self = serde_json::from_str(&raw).map_err(|e| e.to_string())?;
                if cache.version != CACHE_VERSION {
                    return Err(format!("unsupported cache version {}", cache.version));
                }
                Ok(cache)
            }
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(Self::default()),
            Err(err) => Err(err.to_string()),
        }
    }

    /// Writes the cache atomically (temporary file, then rename).
    pub fn save(&self, path: &Path) -> Result<(), String> {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).map_err(|e| e.to_string())?;
        }
        let raw = serde_json::to_string(self).map_err(|e| e.to_string())?;
        crate::fsutil::write_atomic(path, raw.as_bytes())
    }

    /// Makes the cache belong to `house`. A different house drops the old entries; returns whether it did.
    pub fn switch_house(&mut self, house: &str) -> bool {
        if self.house == house {
            return false;
        }
        self.items.clear();
        self.house = house.to_owned();
        true
    }

    pub fn put(&mut self, id: u64, packed: String, day: i64) {
        self.items.insert(
            id,
            CachedItem {
                packed,
                fetched_day: day,
            },
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;

    #[test]
    fn utc_day_changes_at_utc_midnight() {
        let before = Utc
            .with_ymd_and_hms(2026, 12, 2, 23, 59, 59)
            .single()
            .expect("time");
        let after = Utc
            .with_ymd_and_hms(2026, 12, 3, 0, 0, 0)
            .single()
            .expect("time");
        assert_eq!(utc_day(after) - utc_day(before), 1);
    }

    #[test]
    fn a_house_change_drops_the_old_entries() {
        let mut cache = HistoryCache::default();
        assert!(cache.switch_house("us/normal/horde"));
        cache.put(2589, "1,2,3,4|".to_owned(), 10);
        assert!(
            !cache.switch_house("us/normal/horde"),
            "same house keeps its entries"
        );
        assert_eq!(cache.items.len(), 1);
        assert!(cache.switch_house("us/normal/alliance"));
        assert!(cache.items.is_empty());
    }

    #[test]
    fn save_then_load_round_trips_and_a_missing_file_is_empty() {
        let dir = std::env::temp_dir().join(format!("agio-test-cache-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let path = dir.join(CACHE_FILENAME);
        assert_eq!(
            HistoryCache::load(&path).expect("missing is empty"),
            HistoryCache::default()
        );
        let mut cache = HistoryCache::default();
        cache.switch_house("eu/pvp/alliance");
        cache.put(19019, "5,6,7,8|9,10,11,12".to_owned(), 20_000);
        cache.written = vec![19019];
        cache.save(&path).expect("saves");
        assert_eq!(HistoryCache::load(&path).expect("loads"), cache);
        assert!(!dir.join("history_cache.json.tmp").exists());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_damaged_cache_is_an_error_not_a_silent_empty_one() {
        let dir = std::env::temp_dir().join(format!("agio-test-cache-bad-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("dir");
        let path = dir.join(CACHE_FILENAME);
        fs::write(&path, "{not json").expect("write");
        assert!(HistoryCache::load(&path).is_err());
        let _ = fs::remove_dir_all(&dir);
    }
}

#[cfg(test)]
mod bundle_day_tests {
    use super::*;

    #[test]
    fn a_bundle_date_is_the_utc_day_number() {
        assert_eq!(day_index_of("1970-01-01"), Some(0));
        assert_eq!(day_index_of("1970-01-02"), Some(1));
        assert_eq!(
            day_index_of("2026-12-10").map(|day| day + 1),
            day_index_of("2026-12-11")
        );
        assert_eq!(day_index_of("2026-13-01"), None);
        assert_eq!(day_index_of("10/12/2026"), None);
    }
}
