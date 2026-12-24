//! Whether Agio's SavedVariables file is usable: the file can vanish, be emptied, or lose its `AgioDB`
//! table. Any of these shows "Agio data missing" in the app.

use crate::luatable::read_global_table;
use serde::Serialize;
use std::fs;
use std::path::Path;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum DataStatus {
    Ok,
    Missing,
    Empty,
    NoAgioDb,
}

/// Reads the status of one SavedVariables file. Only a read error other than "not found" is an `Err`.
pub fn data_status(path: &Path) -> Result<DataStatus, String> {
    let raw = match fs::read_to_string(path) {
        Ok(raw) => raw,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(DataStatus::Missing),
        Err(err) => return Err(err.to_string()),
    };
    if raw.trim().is_empty() {
        return Ok(DataStatus::Empty);
    }
    match read_global_table(&raw, "AgioDB", None) {
        Ok(Some(_)) => Ok(DataStatus::Ok),
        Ok(None) | Err(_) => Ok(DataStatus::NoAgioDb),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    fn write_case(name: &str, content: Option<&str>) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("agio-test-status-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("dir");
        let path = dir.join("Agio.lua");
        if let Some(content) = content {
            fs::write(&path, content).expect("write");
        }
        path
    }

    #[test]
    fn a_vanished_file_is_missing() {
        let path = write_case("missing", None);
        assert_eq!(data_status(&path), Ok(DataStatus::Missing));
    }

    #[test]
    fn an_emptied_file_is_empty() {
        let path = write_case("empty", Some("  \n"));
        assert_eq!(data_status(&path), Ok(DataStatus::Empty));
    }

    #[test]
    fn a_file_without_the_agiodb_table_is_flagged() {
        let path = write_case(
            "no-table",
            Some(include_str!("../tests/fixtures/Agio-no-db.lua")),
        );
        assert_eq!(data_status(&path), Ok(DataStatus::NoAgioDb));
    }

    #[test]
    fn a_good_file_is_ok() {
        let path = write_case(
            "good",
            Some(include_str!("../tests/fixtures/Agio-account-a.lua")),
        );
        assert_eq!(data_status(&path), Ok(DataStatus::Ok));
    }
}
