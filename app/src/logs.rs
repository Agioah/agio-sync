//! Structured JSON logs in the app's local data folder: one file per UTC day, seven days kept (Q4).
//! The line format and redaction come from `agio-sync-core` (`Logger`), so the CLI and the app log alike.

use agio_sync_core::logging::{Logger, TraceContext};
use chrono::{NaiveDate, Utc};
use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;

pub const LOG_RETENTION_DAYS: i64 = 7;
const FILE_PREFIX: &str = "agio-sync-";
const FILE_SUFFIX: &str = ".jsonl";

pub fn file_name_for(day: NaiveDate) -> String {
    format!("{FILE_PREFIX}{}{FILE_SUFFIX}", day.format("%Y-%m-%d"))
}

/// The day a log file name stands for, or `None` for any other file in the folder.
pub fn day_of_file_name(name: &str) -> Option<NaiveDate> {
    let stem = name.strip_prefix(FILE_PREFIX)?.strip_suffix(FILE_SUFFIX)?;
    NaiveDate::parse_from_str(stem, "%Y-%m-%d").ok()
}

/// Outcome of pruning expired log files.
#[derive(Debug, Default)]
pub struct PruneReport {
    pub removed: Vec<String>,
    pub failed: Vec<(String, String)>,
}

/// Deletes log files older than the retention window, returning the names removed and any `(file, error)` pairs that
/// could not be deleted (never aborts on an individual locked file).
pub fn prune(dir: &Path, today: NaiveDate) -> io::Result<PruneReport> {
    let mut report = PruneReport::default();
    let entries = match fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(report),
        Err(err) => return Err(err),
    };
    for entry in entries {
        let entry = match entry {
            Ok(entry) => entry,
            Err(err) => {
                report.failed.push(("<entry>".to_owned(), err.to_string()));
                continue;
            }
        };
        let name = entry.file_name().to_string_lossy().into_owned();
        let Some(day) = day_of_file_name(&name) else {
            continue;
        };
        if (today - day).num_days() > LOG_RETENTION_DAYS {
            match fs::remove_file(entry.path()) {
                Ok(()) => report.removed.push(name),
                Err(err) => report.failed.push((name, err.to_string())),
            }
        }
    }
    report.removed.sort();
    Ok(report)
}

type Clock = Arc<dyn Fn() -> NaiveDate + Send + Sync>;

/// A `Write` sink that appends to the file of the current UTC day and switches file at midnight.
pub struct DailyFileWriter {
    dir: PathBuf,
    clock: Clock,
    current: Option<(NaiveDate, File)>,
}

impl DailyFileWriter {
    pub fn new(dir: impl Into<PathBuf>) -> Self {
        Self::with_clock(dir, Arc::new(|| Utc::now().date_naive()))
    }

    pub fn with_clock(dir: impl Into<PathBuf>, clock: Clock) -> Self {
        Self {
            dir: dir.into(),
            clock,
            current: None,
        }
    }

    fn file_for_today(&mut self) -> io::Result<&mut File> {
        let today = (self.clock)();
        let stale = match &self.current {
            Some((day, _)) => *day != today,
            None => true,
        };
        if stale {
            fs::create_dir_all(&self.dir)?;
            let file = OpenOptions::new()
                .create(true)
                .append(true)
                .open(self.dir.join(file_name_for(today)))?;
            self.current = Some((today, file));
        }
        match self.current.as_mut() {
            Some((_, file)) => Ok(file),
            None => Err(io::Error::other("log file not open")),
        }
    }
}

impl Write for DailyFileWriter {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.file_for_today()?.write(buf)
    }

    fn flush(&mut self) -> io::Result<()> {
        match self.current.as_mut() {
            Some((_, file)) => file.flush(),
            None => Ok(()),
        }
    }
}

/// Opens the app logger on the given folder: prunes old files (logging any locked-file failures as warnings instead of
/// aborting startup), then logs to the daily file.
pub fn open_logger(dir: &Path) -> io::Result<(Logger, Vec<String>)> {
    let report = prune(dir, Utc::now().date_naive())?;
    let logger = Logger::with_writer(Box::new(DailyFileWriter::new(dir)));
    for (file, error) in report.failed {
        logger.warn(
            "logs",
            "log_prune_failed",
            &TraceContext::new(),
            0,
            serde_json::json!({ "file": file, "error": error }),
        );
    }
    Ok((logger, report.removed))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    fn day(text: &str) -> NaiveDate {
        NaiveDate::parse_from_str(text, "%Y-%m-%d").expect("valid date")
    }

    fn temp_dir(label: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("agio-test-logs-{label}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        dir
    }

    #[test]
    fn file_names_round_trip_and_foreign_files_are_ignored() {
        let name = file_name_for(day("2026-12-02"));
        assert_eq!(name, "agio-sync-2026-12-02.jsonl");
        assert_eq!(day_of_file_name(&name), Some(day("2026-12-02")));
        assert_eq!(day_of_file_name("pricebook_status.lua"), None);
        assert_eq!(day_of_file_name("agio-sync-notadate.jsonl"), None);
    }

    #[test]
    fn prune_keeps_seven_days_and_removes_older_files() {
        let dir = temp_dir("prune");
        fs::create_dir_all(&dir).expect("dir");
        for name in [
            "agio-sync-2026-11-24.jsonl", // 8 days before 2026-12-02: removed
            "agio-sync-2026-11-25.jsonl", // 7 days: kept
            "agio-sync-2026-12-02.jsonl",
            "unrelated.txt",
        ] {
            fs::write(dir.join(name), "{}\n").expect("write");
        }
        let report = prune(&dir, day("2026-12-02")).expect("prune");
        assert_eq!(
            report.removed,
            vec!["agio-sync-2026-11-24.jsonl".to_owned()]
        );
        assert!(report.failed.is_empty());
        assert!(dir.join("agio-sync-2026-11-25.jsonl").exists());
        assert!(dir.join("unrelated.txt").exists());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn prune_collects_removal_failures_and_continues_with_remaining_files() {
        let dir = temp_dir("prune-error");
        fs::create_dir_all(&dir).expect("dir");
        // A non-empty directory with an expired log name causes remove_file to fail without aborting prune.
        let unremovable = dir.join("agio-sync-2026-11-20.jsonl");
        fs::create_dir_all(&unremovable).expect("dir entry");
        fs::write(unremovable.join("locked.txt"), "x").expect("inner");
        fs::write(dir.join("agio-sync-2026-11-24.jsonl"), "{}\n").expect("expired");

        let report = prune(&dir, day("2026-12-02")).expect("does not err");
        assert_eq!(
            report.removed,
            vec!["agio-sync-2026-11-24.jsonl".to_owned()]
        );
        assert_eq!(report.failed.len(), 1);
        assert_eq!(report.failed[0].0, "agio-sync-2026-11-20.jsonl");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn writer_switches_file_when_the_day_changes() {
        let dir = temp_dir("rotate");
        let current = Arc::new(Mutex::new(day("2026-12-01")));
        let clock_source = Arc::clone(&current);
        let mut writer = DailyFileWriter::with_clock(
            dir.clone(),
            Arc::new(move || *clock_source.lock().expect("lock")),
        );
        writer.write_all(b"{\"a\":1}\n").expect("write day one");
        *current.lock().expect("lock") = day("2026-12-02");
        writer.write_all(b"{\"b\":2}\n").expect("write day two");
        writer.flush().expect("flush");
        let first = fs::read_to_string(dir.join("agio-sync-2026-12-01.jsonl")).expect("day one");
        let second = fs::read_to_string(dir.join("agio-sync-2026-12-02.jsonl")).expect("day two");
        assert_eq!(first, "{\"a\":1}\n");
        assert_eq!(second, "{\"b\":2}\n");
        let _ = fs::remove_dir_all(&dir);
    }
}
