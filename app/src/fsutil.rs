//! Atomic file writes. The bytes go to a unique temporary file in the same folder, which then replaces the target.
//! A failed write or rename removes the temporary file, so no half-written copy is left behind.

use std::fs;
use std::io::{ErrorKind, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

/// A temporary path next to `path`, unique per process, time and call: `<name>.<pid>-<nanos>-<n>.tmp`.
fn temp_path(path: &Path) -> PathBuf {
    let name = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "file".to_owned());
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|age| age.as_nanos())
        .unwrap_or(0);
    let counter = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
    path.with_file_name(format!(
        "{name}.{}-{nanos}-{counter}.tmp",
        std::process::id()
    ))
}

/// Writes `bytes` to `path` atomically: creates the folder, writes a new temporary file, flushes it to disk and
/// renames it over `path`. On failure the temporary file is removed. A failed removal is added to the message, so
/// the caller can log both. The error text never includes the path or the bytes.
pub fn write_atomic(path: &Path, bytes: &[u8]) -> Result<(), String> {
    let parent = path
        .parent()
        .ok_or_else(|| "target path has no folder".to_owned())?;
    fs::create_dir_all(parent).map_err(|err| format!("create folder: {err}"))?;
    let tmp = temp_path(path);
    let Err(err) = write_then_rename(&tmp, path, bytes) else {
        return Ok(());
    };
    match fs::remove_file(&tmp) {
        Ok(()) => Err(err),
        Err(cleanup) if cleanup.kind() == ErrorKind::NotFound => Err(err),
        Err(cleanup) => Err(format!("{err}; temporary file not removed: {cleanup}")),
    }
}

fn write_then_rename(tmp: &Path, path: &Path, bytes: &[u8]) -> Result<(), String> {
    let mut file = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(tmp)
        .map_err(|err| format!("create temporary file: {err}"))?;
    file.write_all(bytes)
        .and_then(|()| file.sync_all())
        .map_err(|err| format!("write temporary file: {err}"))?;
    drop(file);
    fs::rename(tmp, path).map_err(|err| format!("rename temporary file: {err}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fresh_dir(name: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("agio-test-fsutil-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        dir
    }

    fn temp_files_in(dir: &Path) -> usize {
        fs::read_dir(dir)
            .map(|entries| {
                entries
                    .filter_map(Result::ok)
                    .filter(|e| e.file_name().to_string_lossy().ends_with(".tmp"))
                    .count()
            })
            .unwrap_or(0)
    }

    #[test]
    fn replaces_the_file_and_leaves_no_temporary_file() {
        let dir = fresh_dir("replace");
        let path = dir.join("state.json");
        write_atomic(&path, b"first").expect("writes");
        write_atomic(&path, b"second").expect("replaces");
        assert_eq!(fs::read(&path).expect("reads"), b"second");
        assert_eq!(temp_files_in(&dir), 0);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_failed_rename_removes_the_temporary_file() {
        let dir = fresh_dir("rename-fails");
        let path = dir.join("state.json");
        // A folder where the file should be: the rename cannot replace it.
        fs::create_dir_all(&path).expect("creates the blocking folder");
        let result = write_atomic(&path, b"data");
        assert!(result.is_err());
        assert_eq!(temp_files_in(&dir), 0, "the temporary file is removed");
        let _ = fs::remove_dir_all(&dir);
    }
}
