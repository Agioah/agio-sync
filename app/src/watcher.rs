//! Watches the Agio SavedVariables files (`WTF\Account\<account>\SavedVariables\Agio.lua`). WoW writes the
//! file at logout and `/reload`; a file is handed on only when its size has not changed for two seconds, so a
//! partial write is never read. The `notify` crate gives the events; [`Settle`] holds the rule and is tested apart.

use agio_sync_core::logging::{Logger, TraceContext};
use notify::{RecommendedWatcher, RecursiveMode, Watcher};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::thread;
use std::time::{Duration, Instant};

pub const SETTLE: Duration = Duration::from_secs(2);
const TICK: Duration = Duration::from_millis(500);
const FILE_NAME: &str = "Agio.lua";
const FOLDER_NAME: &str = "SavedVariables";

/// Files seen recently, with the size they had and the instant that size was first seen.
#[derive(Debug, Default)]
pub struct Settle {
    pending: HashMap<PathBuf, (u64, Instant)>,
}

impl Settle {
    /// Records that `path` was reported with `size` at `now`.
    pub fn observe(&mut self, path: PathBuf, size: u64, now: Instant) {
        match self.pending.get_mut(&path) {
            Some((known, _)) if *known == size => {}
            Some(entry) => *entry = (size, now),
            None => {
                self.pending.insert(path, (size, now));
            }
        }
    }

    /// The files whose size has been the same for [`SETTLE`]. They leave the set; a file that vanished is dropped.
    pub fn due(&mut self, now: Instant, size_of: impl Fn(&Path) -> Option<u64>) -> Vec<PathBuf> {
        let mut ready = Vec::new();
        self.pending.retain(|path, (known, since)| {
            let Some(size) = size_of(path) else {
                return false;
            };
            if size != *known {
                *known = size;
                *since = now;
                return true;
            }
            if now.saturating_duration_since(*since) >= SETTLE {
                ready.push(path.clone());
                return false;
            }
            true
        });
        ready.sort();
        ready
    }
}

/// Whether a path is a Agio SavedVariables file.
pub fn is_saved_variables(path: &Path) -> bool {
    let name_ok = path.file_name().and_then(|n| n.to_str()) == Some(FILE_NAME);
    let folder_ok = path
        .parent()
        .and_then(Path::file_name)
        .and_then(|n| n.to_str())
        == Some(FOLDER_NAME);
    name_ok && folder_ok
}

/// Keeps the notify watcher alive. Dropping it stops the thread too.
pub struct WatchHandle {
    _watcher: RecommendedWatcher,
}

/// Watches `root` recursively and calls `on_settled` with each Agio SavedVariables file once it is settled. Event
/// errors and a closed channel are logged; the watch keeps running after an event error.
pub fn start(
    root: &Path,
    logger: Logger,
    on_settled: impl Fn(PathBuf) + Send + 'static,
) -> Result<WatchHandle, String> {
    let (tx, rx) = mpsc::channel::<PathBuf>();
    let mut watcher =
        notify::recommended_watcher(move |result: notify::Result<notify::Event>| match result {
            Ok(event) => {
                for path in event.paths {
                    if !is_saved_variables(&path) {
                        continue;
                    }
                    if tx.send(path).is_err() {
                        logger.warn(
                            "watch",
                            "watch_channel_closed",
                            &TraceContext::new(),
                            0,
                            serde_json::json!({}),
                        );
                        return;
                    }
                }
            }
            Err(err) => logger.warn(
                "watch",
                "watch_event_failed",
                &TraceContext::new(),
                0,
                serde_json::json!({ "error": err.to_string() }),
            ),
        })
        .map_err(|e| e.to_string())?;
    watcher
        .watch(root, RecursiveMode::Recursive)
        .map_err(|e| e.to_string())?;

    thread::Builder::new()
        .name("saved-variables-watch".to_owned())
        .spawn(move || {
            let mut settle = Settle::default();
            loop {
                match rx.recv_timeout(TICK) {
                    Ok(path) => {
                        let size = size_of(&path).unwrap_or(0);
                        settle.observe(path, size, Instant::now());
                    }
                    Err(RecvTimeoutError::Timeout) => {}
                    Err(RecvTimeoutError::Disconnected) => break,
                }
                for path in settle.due(Instant::now(), size_of) {
                    on_settled(path);
                }
            }
        })
        .map_err(|e| e.to_string())?;

    Ok(WatchHandle { _watcher: watcher })
}

fn size_of(path: &Path) -> Option<u64> {
    std::fs::metadata(path).ok().map(|m| m.len())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_file_is_settled_only_after_two_seconds_of_the_same_size() {
        let start = Instant::now();
        let path = PathBuf::from("WTF/Account/A/SavedVariables/Agio.lua");
        let mut settle = Settle::default();
        settle.observe(path.clone(), 100, start);
        assert!(settle
            .due(start + Duration::from_secs(1), |_| Some(100))
            .is_empty());
        assert_eq!(
            settle.due(start + Duration::from_secs(2), |_| Some(100)),
            vec![path],
            "two seconds with the same size"
        );
        assert!(settle.pending.is_empty());
    }

    #[test]
    fn a_growing_file_is_not_read_while_it_is_written() {
        let start = Instant::now();
        let path = PathBuf::from("a/SavedVariables/Agio.lua");
        let mut settle = Settle::default();
        settle.observe(path.clone(), 100, start);
        // The size changes at 1.5 s: the two-second window restarts from there.
        let mid = start + Duration::from_millis(1500);
        assert!(settle.due(mid, |_| Some(200)).is_empty());
        assert!(settle
            .due(start + Duration::from_millis(2500), |_| Some(200))
            .is_empty());
        assert_eq!(
            settle.due(mid + Duration::from_secs(2), |_| Some(200)),
            vec![path]
        );
    }

    #[test]
    fn a_vanished_file_is_dropped_without_a_read() {
        let start = Instant::now();
        let path = PathBuf::from("a/SavedVariables/Agio.lua");
        let mut settle = Settle::default();
        settle.observe(path, 10, start);
        assert!(settle
            .due(start + Duration::from_secs(5), |_| None)
            .is_empty());
        assert!(settle.pending.is_empty());
    }

    #[test]
    fn only_saved_variables_of_agio_are_watched() {
        assert!(is_saved_variables(Path::new(
            r"C:\wow\_forever_\WTF\Account\ACC\SavedVariables\Agio.lua"
        )));
        assert!(!is_saved_variables(Path::new(
            r"C:\wow\_forever_\WTF\Account\ACC\SavedVariables\Other.lua"
        )));
        assert!(!is_saved_variables(Path::new(r"C:\x\Agio.lua")));
    }
}
