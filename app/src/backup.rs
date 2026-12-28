//! Copies of Agio's SavedVariables, kept in the app's local data folder under
//! `backups\<opaque account id>\`. Only good copies are stored (non-empty, with a `AgioDB` table). Rotation
//! keeps the newest copy plus the newest copy of each UTC day for the last 30 days.

use crate::data_status::{data_status, DataStatus};
use crate::detect::opaque_account_id;
use crate::fsutil::write_atomic;
use crate::luatable::read_global_table;
use agio_sync_core::logging::{Logger, TraceContext};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::Instant;
use tauri::AppHandle;

pub const BACKUPS_DIR: &str = "backups";
pub const INDEX_FILENAME: &str = "index.json";
pub const RETENTION_DAYS: i64 = 30;
const INDEX_VERSION: u32 = 1;
const SECONDS_PER_DAY: i64 = 86_400;
const DATA_TABLE: &str = "AgioDB";
const FILE_PREFIX: &str = "Agio-";
const FILE_SUFFIX: &str = ".lua";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BackupEntry {
    pub file: String,
    /// UTC day number of the copy (days since 1970-01-01).
    pub utc_day: i64,
    pub created_unix: i64,
    pub size: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BackupIndex {
    pub version: u32,
    pub entries: Vec<BackupEntry>,
    /// The WTF account folder name, for the player's own backups list (local UI only; logs keep the opaque id).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub account_name: Option<String>,
}

impl BackupIndex {
    fn empty() -> Self {
        Self {
            version: INDEX_VERSION,
            entries: Vec::new(),
            account_name: None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RestoreError {
    WowRunning,
    CopyNotFound,
    CopyNotGood,
    Io(String),
}

/// Whether the bytes are a usable Agio file: non-empty and with a `AgioDB` table.
pub fn is_good_copy(raw: &str) -> bool {
    !raw.trim().is_empty() && matches!(read_global_table(raw, DATA_TABLE, None), Ok(Some(_)))
}

/// The copy file name for an instant, `Agio-YYYYMMDD-HHMMSS.lua` (UTC).
pub fn file_name_for(now: DateTime<Utc>) -> String {
    format!("{FILE_PREFIX}{}{FILE_SUFFIX}", now.format("%Y%m%d-%H%M%S"))
}

/// Whether a name is a copy name this module writes (`Agio-YYYYMMDD-HHMMSS.lua` or with `-N` collision suffix).
/// Used before a name from the UI touches the disk.
pub fn is_copy_name(name: &str) -> bool {
    let Some(core) = name
        .strip_prefix(FILE_PREFIX)
        .and_then(|rest| rest.strip_suffix(FILE_SUFFIX))
    else {
        return false;
    };
    let (stamp, suffix) = match core.split_once('-') {
        Some((date, rest)) => match rest.split_once('-') {
            Some((time, seq)) => (format!("{date}-{time}"), Some(seq)),
            None => (core.to_owned(), None),
        },
        None => return false,
    };
    let stamp_ok = stamp.len() == 15
        && stamp.as_bytes()[8] == b'-'
        && stamp
            .char_indices()
            .all(|(i, c)| i == 8 || c.is_ascii_digit());
    let suffix_ok =
        suffix.is_none_or(|seq| !seq.is_empty() && seq.bytes().all(|b| b.is_ascii_digit()));
    stamp_ok && suffix_ok
}

/// Collision sequence number of a copy name (`0` for `Agio-YYYYMMDD-HHMMSS.lua`, `N` for `...-N.lua`).
fn copy_sequence(file: &str) -> u64 {
    file.strip_prefix(FILE_PREFIX)
        .and_then(|rest| rest.strip_suffix(FILE_SUFFIX))
        .and_then(|core| core.get(16..))
        .and_then(|seq| seq.parse::<u64>().ok())
        .unwrap_or(0)
}

fn unique_file_name(account_dir: &Path, index: &BackupIndex, now: DateTime<Utc>) -> String {
    let base = file_name_for(now);
    let exists = |name: &str| {
        account_dir.join(name).exists() || index.entries.iter().any(|entry| entry.file == name)
    };
    if !exists(&base) {
        return base;
    }
    let stem = base.strip_suffix(FILE_SUFFIX).unwrap_or(&base);
    let mut seq = 1u64;
    loop {
        let candidate = format!("{stem}-{seq}{FILE_SUFFIX}");
        if !exists(&candidate) {
            return candidate;
        }
        seq += 1;
    }
}

/// The UTC day number of an instant.
pub fn utc_day(now: DateTime<Utc>) -> i64 {
    now.timestamp().div_euclid(SECONDS_PER_DAY)
}

/// The copy files that rotation keeps: the newest copy, and the newest copy of each UTC day of the last
/// [`RETENTION_DAYS`] days (`today` included).
pub fn keep_set(entries: &[BackupEntry], today: i64) -> BTreeSet<String> {
    let mut keep = BTreeSet::new();
    if let Some(newest) = entries
        .iter()
        .max_by_key(|e| (e.created_unix, copy_sequence(&e.file)))
    {
        keep.insert(newest.file.clone());
    }
    for day in (today - RETENTION_DAYS + 1)..=today {
        let newest_of_day = entries
            .iter()
            .filter(|e| e.utc_day == day)
            .max_by_key(|e| (e.created_unix, copy_sequence(&e.file)));
        if let Some(entry) = newest_of_day {
            keep.insert(entry.file.clone());
        }
    }
    keep
}

/// Reads the index of one account folder. A missing index is empty; a damaged one is an error.
pub fn load_index(account_dir: &Path) -> Result<BackupIndex, String> {
    match fs::read_to_string(account_dir.join(INDEX_FILENAME)) {
        Ok(raw) => {
            let index: BackupIndex = serde_json::from_str(&raw).map_err(|e| e.to_string())?;
            if index.version != INDEX_VERSION {
                return Err(format!("unsupported index version {}", index.version));
            }
            Ok(index)
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(BackupIndex::empty()),
        Err(err) => Err(err.to_string()),
    }
}

fn save_index(account_dir: &Path, index: &BackupIndex) -> Result<(), String> {
    let raw = serde_json::to_string_pretty(index).map_err(|e| e.to_string())?;
    write_atomic(&account_dir.join(INDEX_FILENAME), raw.as_bytes())
}

/// Stores the WTF account folder name in the index of `account_dir`, when it is not stored yet or changed.
pub fn set_account_name(account_dir: &Path, name: &str) -> Result<(), String> {
    let mut index = load_index(account_dir)?;
    if index.account_name.as_deref() == Some(name) {
        return Ok(());
    }
    index.account_name = Some(name.to_owned());
    save_index(account_dir, &index)
}

/// Removes the entries rotation no longer keeps, from the index and from the disk. Returns the removed names.
pub fn rotate(account_dir: &Path, index: &mut BackupIndex, today: i64) -> Vec<String> {
    let keep = keep_set(&index.entries, today);
    let mut removed = Vec::new();
    index.entries.retain(|entry| {
        if keep.contains(&entry.file) {
            return true;
        }
        removed.push(entry.file.clone());
        false
    });
    for file in &removed {
        let _ = fs::remove_file(account_dir.join(file));
    }
    removed
}

/// Stores a copy of `source` when it is good and differs from the newest copy. Returns the new entry, if any.
pub fn save_copy(
    account_dir: &Path,
    source: &[u8],
    now: DateTime<Utc>,
) -> Result<Option<BackupEntry>, String> {
    let Ok(text) = std::str::from_utf8(source) else {
        return Ok(None);
    };
    if !is_good_copy(text) {
        return Ok(None);
    }
    let mut index = load_index(account_dir)?;
    let newest = index
        .entries
        .iter()
        .max_by_key(|e| (e.created_unix, copy_sequence(&e.file)));
    if let Some(newest) = newest {
        if fs::read(account_dir.join(&newest.file)).ok().as_deref() == Some(source) {
            return Ok(None);
        }
    }

    let file = unique_file_name(account_dir, &index, now);
    write_atomic(&account_dir.join(&file), source)?;
    let entry = BackupEntry {
        file,
        utc_day: utc_day(now),
        created_unix: now.timestamp(),
        size: source.len() as u64,
    };
    index.entries.retain(|e| e.file != entry.file);
    index.entries.push(entry.clone());
    index
        .entries
        .sort_by_key(|e| (e.created_unix, copy_sequence(&e.file)));
    rotate(account_dir, &mut index, utc_day(now));
    save_index(account_dir, &index)?;
    Ok(Some(entry))
}

/// Restores `file` (a copy of `account_dir`) into `target`. Refused while WoW runs or when the copy is not good.
/// `is_wow_running` is checked again right before writing `target` to close the TOCTOU window.
/// When the current `target` is good, it is kept as a copy first.
pub fn restore(
    account_dir: &Path,
    file: &str,
    target: &Path,
    now: DateTime<Utc>,
    mut is_wow_running: impl FnMut() -> Result<bool, String>,
) -> Result<bool, RestoreError> {
    if is_wow_running().map_err(RestoreError::Io)? {
        return Err(RestoreError::WowRunning);
    }
    if !is_copy_name(file) {
        return Err(RestoreError::CopyNotFound);
    }
    let source = fs::read(account_dir.join(file)).map_err(|err| {
        if err.kind() == std::io::ErrorKind::NotFound {
            RestoreError::CopyNotFound
        } else {
            RestoreError::Io(err.to_string())
        }
    })?;
    let good = std::str::from_utf8(&source).is_ok_and(is_good_copy);
    if !good {
        return Err(RestoreError::CopyNotGood);
    }
    let mut pre_restore_saved = false;
    if let Ok(current) = fs::read(target) {
        pre_restore_saved = save_copy(account_dir, &current, now)
            .map_err(RestoreError::Io)?
            .is_some();
    }
    if is_wow_running().map_err(RestoreError::Io)? {
        return Err(RestoreError::WowRunning);
    }
    write_atomic(target, &source).map_err(RestoreError::Io)?;
    Ok(pre_restore_saved)
}

/// The `backups` folder of the app's local data folder.
pub fn backups_root(app: &AppHandle) -> Result<PathBuf, String> {
    crate::paths::local_dir(app).map(|dir| dir.join(BACKUPS_DIR))
}

/// Runs when a Agio SavedVariables file has settled: keeps a good copy, and logs a file that is not usable.
/// Only the account id (opaque) is logged, never the folder name or the path.
pub fn after_save(app: &AppHandle, logger: &Logger, saved: &Path) {
    let trace = TraceContext::new();
    let started = Instant::now();
    let Some(account_dir) = saved.parent().and_then(Path::parent) else {
        return;
    };
    let folder = account_dir
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or_default();
    let account = opaque_account_id(folder);
    let status = match data_status(saved) {
        Ok(status) => status,
        Err(err) => {
            logger.error(
                "backup",
                "data_status_failed",
                &trace,
                0,
                serde_json::json!({ "account": account, "error": err }),
            );
            return;
        }
    };
    if status != DataStatus::Ok {
        logger.warn(
            "backup",
            "data_not_usable",
            &trace,
            0,
            serde_json::json!({ "account": account, "status": status }),
        );
        if let Ok(settings) = crate::commands::read_settings(app) {
            crate::notify::show(app, &settings, crate::notify::Kind::DataMissing);
        }
        crate::tray::refresh(app);
    }
    let bytes = match fs::read(saved) {
        Ok(bytes) => bytes,
        Err(err) => {
            logger.warn(
                "backup",
                "copy_source_unreadable",
                &trace,
                0,
                serde_json::json!({ "account": account, "error": err.to_string() }),
            );
            return;
        }
    };
    let dir = match backups_root(app) {
        Ok(root) => root.join(&account),
        Err(err) => {
            logger.error(
                "backup",
                "backups_root_unavailable",
                &trace,
                0,
                serde_json::json!({ "error": err }),
            );
            return;
        }
    };
    if let Err(err) = set_account_name(&dir, folder) {
        logger.warn(
            "backup",
            "account_name_not_saved",
            &trace,
            0,
            serde_json::json!({ "account": account, "error": err }),
        );
    }
    let duration_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
    match save_copy(&dir, &bytes, Utc::now()) {
        Ok(Some(entry)) => logger.info(
            "backup",
            "copy_saved",
            &trace,
            duration_ms,
            serde_json::json!({ "account": account, "size": entry.size }),
        ),
        Ok(None) => logger.info(
            "backup",
            "copy_not_needed",
            &trace,
            duration_ms,
            serde_json::json!({ "account": account, "good": status == DataStatus::Ok }),
        ),
        Err(err) => {
            logger.error(
                "backup",
                "copy_failed",
                &trace,
                duration_ms,
                serde_json::json!({ "account": account, "error": err }),
            );
            if let Ok(settings) = crate::commands::read_settings(app) {
                crate::notify::show(app, &settings, crate::notify::Kind::BackupProblem);
            }
        }
    }
}

/// The copies of every account folder, for the backups list.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct AccountBackups {
    pub account_id: String,
    pub account_name: Option<String>,
    pub entries: Vec<BackupEntry>,
}

pub fn list_all(app: &AppHandle) -> Result<Vec<AccountBackups>, String> {
    let root = backups_root(app)?;
    let Ok(folders) = fs::read_dir(&root) else {
        return Ok(Vec::new());
    };
    let mut out = Vec::new();
    for folder in folders.flatten() {
        let account_id = folder.file_name().to_string_lossy().into_owned();
        if !folder.path().is_dir() {
            continue;
        }
        let index = load_index(&folder.path())?;
        let account_name = index.account_name.clone();
        let mut entries = index.entries;
        entries.sort_by_key(|e| std::cmp::Reverse((e.created_unix, copy_sequence(&e.file))));
        out.push(AccountBackups {
            account_id,
            account_name,
            entries,
        });
    }
    out.sort_by(|a, b| a.account_id.cmp(&b.account_id));
    Ok(out)
}

/// Finds the live SavedVariables file of the account with this opaque id under the `_forever_` install.
pub fn live_file_for(forever: &Path, account_id: &str) -> Option<PathBuf> {
    let accounts = fs::read_dir(forever.join("WTF").join("Account")).ok()?;
    accounts
        .flatten()
        .find(|entry| opaque_account_id(&entry.file_name().to_string_lossy()) == account_id)
        .map(|entry| entry.path().join("SavedVariables").join("Agio.lua"))
}

/// Account ids whose live file is not usable while they have copies, so a file that was never written by Agio
/// is not reported as missing.
pub fn accounts_with_missing_data(forever: &Path, backups: &Path) -> Vec<String> {
    let Ok(accounts) = fs::read_dir(forever.join("WTF").join("Account")) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for account in accounts.flatten() {
        let folder = account.file_name().to_string_lossy().into_owned();
        let id = opaque_account_id(&folder);
        let has_copies = load_index(&backups.join(&id)).is_ok_and(|i| !i.entries.is_empty());
        let live = account.path().join("SavedVariables").join("Agio.lua");
        let usable = matches!(data_status(&live), Ok(DataStatus::Ok));
        if has_copies && !usable {
            out.push(id);
        }
    }
    out.sort();
    out
}

/// Maps a restore result to its text key (see `i18n`).
pub fn restore_message_key(result: &Result<bool, RestoreError>) -> &'static str {
    match result {
        Ok(_) => "restore.done",
        Err(RestoreError::WowRunning) => "restore.wow_running",
        Err(RestoreError::CopyNotFound) => "restore.copy_not_found",
        Err(RestoreError::CopyNotGood) => "restore.copy_not_good",
        Err(RestoreError::Io(_)) => "restore.failed",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;

    const GOOD: &str = include_str!("../tests/fixtures/Agio-account-a.lua");
    const WRONG_TABLE: &str = include_str!("../tests/fixtures/Agio-no-db.lua");

    fn at(y: i32, mo: u32, d: u32, h: u32, mi: u32, s: u32) -> DateTime<Utc> {
        Utc.with_ymd_and_hms(y, mo, d, h, mi, s)
            .single()
            .expect("time")
    }

    fn fresh_dir(name: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("agio-test-backup-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("dir");
        dir
    }

    fn entry(file: &str, day: i64, created: i64) -> BackupEntry {
        BackupEntry {
            file: file.to_owned(),
            utc_day: day,
            created_unix: created,
            size: 1,
        }
    }

    #[test]
    fn only_non_empty_files_with_a_agiodb_table_are_good() {
        assert!(is_good_copy(GOOD));
        assert!(!is_good_copy(""));
        assert!(!is_good_copy("   \n"));
        assert!(!is_good_copy(WRONG_TABLE));
    }

    #[test]
    fn copy_names_are_utc_timestamps_and_only_those_are_accepted() {
        let name = file_name_for(at(2026, 12, 2, 9, 5, 7));
        assert_eq!(name, "Agio-20261202-090507.lua");
        assert!(is_copy_name(&name));
        assert!(!is_copy_name("..\\..\\Config.wtf"));
        assert!(!is_copy_name("Agio-2026120X-090507.lua"));
        assert!(!is_copy_name("Agio-20261202-090507.lua.bak"));
    }

    #[test]
    fn rotation_keeps_the_newest_and_the_newest_per_day_for_thirty_days() {
        let today = 1000;
        let entries = vec![
            entry("a.lua", 1000, 100),
            entry("b.lua", 1000, 200), // newest of today, and the newest overall
            entry("c.lua", 990, 50),   // only copy of day 990
            entry("d.lua", 970, 10),   // day 970 is 30 days back: outside the window
            entry("e.lua", 960, 5),    // outside the window
        ];
        let keep = keep_set(&entries, today);
        assert!(keep.contains("b.lua"));
        assert!(!keep.contains("a.lua"), "older copy of the same day");
        assert!(keep.contains("c.lua"));
        assert!(!keep.contains("d.lua"));
        assert!(!keep.contains("e.lua"));
    }

    #[test]
    fn rotation_never_drops_the_newest_copy_even_when_it_is_old() {
        let entries = vec![entry("old.lua", 100, 1)];
        assert!(keep_set(&entries, 1000).contains("old.lua"));
    }

    #[test]
    fn save_copy_stores_good_copies_once_and_skips_identical_ones() {
        let dir = fresh_dir("save");
        let now = at(2026, 12, 2, 10, 0, 0);
        let first = save_copy(&dir, GOOD.as_bytes(), now).expect("saves");
        assert!(first.is_some());
        let again = save_copy(&dir, GOOD.as_bytes(), now + chrono::Duration::hours(1)).expect("ok");
        assert!(again.is_none(), "identical content is not copied twice");
        let index = load_index(&dir).expect("index");
        assert_eq!(index.entries.len(), 1);
        assert!(dir.join(&index.entries[0].file).exists());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn save_copy_refuses_bad_copies() {
        let dir = fresh_dir("bad");
        let now = at(2026, 12, 2, 10, 0, 0);
        assert!(save_copy(&dir, b"", now).expect("ok").is_none());
        assert!(save_copy(&dir, WRONG_TABLE.as_bytes(), now)
            .expect("ok")
            .is_none());
        assert!(load_index(&dir).expect("index").entries.is_empty());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn restore_is_refused_while_wow_runs_and_leaves_the_target_alone() {
        let dir = fresh_dir("wow");
        let now = at(2026, 12, 2, 10, 0, 0);
        save_copy(&dir, GOOD.as_bytes(), now).expect("saves");
        let file = load_index(&dir).expect("index").entries[0].file.clone();
        let target = dir.join("Agio.lua");
        fs::write(&target, "current").expect("write");
        assert_eq!(
            restore(&dir, &file, &target, now, || Ok(true)),
            Err(RestoreError::WowRunning)
        );
        assert_eq!(fs::read_to_string(&target).expect("read"), "current");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn restore_rechecks_wow_running_right_before_writing_target() {
        let dir = fresh_dir("wow-toctou");
        let now = at(2026, 12, 2, 10, 0, 0);
        save_copy(&dir, GOOD.as_bytes(), now).expect("saves");
        let file = load_index(&dir).expect("index").entries[0].file.clone();
        let target = dir.join("Agio.lua");
        fs::write(&target, "current").expect("write");

        let mut checks = 0usize;
        let res = restore(&dir, &file, &target, now, || {
            checks += 1;
            Ok(checks > 1)
        });
        assert_eq!(res, Err(RestoreError::WowRunning));
        assert_eq!(checks, 2);
        assert_eq!(fs::read_to_string(&target).expect("read"), "current");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn save_copy_avoids_overwriting_same_second_backup_files() {
        let dir = fresh_dir("same-sec");
        let now = at(2026, 12, 2, 10, 0, 0);
        let first = save_copy(&dir, GOOD.as_bytes(), now)
            .expect("saves")
            .expect("first");
        let second_content = GOOD.replace("Alpha", "Beta");
        let second = save_copy(&dir, second_content.as_bytes(), now)
            .expect("saves")
            .expect("second");
        assert_eq!(first.file, "Agio-20261202-100000.lua");
        assert_eq!(second.file, "Agio-20261202-100000-1.lua");
        assert!(is_copy_name(&second.file));
        assert_eq!(
            fs::read_to_string(dir.join(&second.file)).expect("second saved"),
            second_content
        );
        // A third unique name in the same second increments the suffix when earlier files still exist.
        fs::write(dir.join(&first.file), GOOD).expect("recreate base");
        let index = load_index(&dir).expect("index");
        assert_eq!(
            unique_file_name(&dir, &index, now),
            "Agio-20261202-100000-2.lua"
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn restore_keeps_a_good_current_file_as_a_copy_first() {
        let dir = fresh_dir("restore");
        let target = dir.join("Agio.lua");
        let before = at(2026, 12, 2, 9, 0, 0);
        save_copy(&dir, GOOD.as_bytes(), before).expect("saves");
        let file = load_index(&dir).expect("index").entries[0].file.clone();
        // The current file is different and good: it must be copied before it is overwritten.
        let current = GOOD.replace("Alpha", "Omega");
        fs::write(&target, &current).expect("write");
        let now = at(2026, 12, 2, 11, 0, 0);
        let pre = restore(&dir, &file, &target, now, || Ok(false)).expect("restores");
        assert!(pre, "the current good file was kept");
        assert_eq!(fs::read_to_string(&target).expect("read"), GOOD);
        // Both copies are on the same UTC day, so rotation keeps only the newest of that day: the pre-restore copy.
        let index = load_index(&dir).expect("index");
        assert_eq!(index.entries.len(), 1);
        let kept = fs::read_to_string(dir.join(&index.entries[0].file)).expect("read");
        assert_eq!(kept, current);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn restore_refuses_a_copy_that_is_not_good_and_unknown_names() {
        let dir = fresh_dir("refuse");
        let target = dir.join("Agio.lua");
        fs::write(dir.join("Agio-20261202-090000.lua"), "").expect("write");
        assert_eq!(
            restore(
                &dir,
                "Agio-20261202-090000.lua",
                &target,
                at(2026, 12, 2, 12, 0, 0),
                || Ok(false)
            ),
            Err(RestoreError::CopyNotGood)
        );
        assert_eq!(
            restore(&dir, "../x.lua", &target, at(2026, 12, 2, 12, 0, 0), || Ok(
                false
            )),
            Err(RestoreError::CopyNotFound)
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_account_folder_name_is_kept_in_the_index_and_survives_saves() {
        let dir =
            std::env::temp_dir().join(format!("agio-test-account-name-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("create folder");
        set_account_name(&dir, "ACCOUNT#1234").expect("saves the name");
        let now = at(2026, 12, 2, 12, 0, 0);
        save_copy(&dir, GOOD.as_bytes(), now).expect("saves a copy");
        let index = load_index(&dir).expect("reads the index");
        assert_eq!(index.account_name.as_deref(), Some("ACCOUNT#1234"));
        assert_eq!(index.entries.len(), 1);
        let _ = fs::remove_dir_all(&dir);
    }
}
