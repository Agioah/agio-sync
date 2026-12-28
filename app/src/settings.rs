//! Local settings, version 2. The file holds no server URL, token or password (the endpoint is built in,
//! and the device key lives in the OS credential store). A version 1 file is migrated on read; its secret
//! fields are dropped and the file is rewritten without them on the next save.

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use std::collections::BTreeMap;
use std::fs;
use std::path::Path;
use thiserror::Error;

pub const SETTINGS_FILENAME: &str = "agio-sync-settings.json";
pub const SETTINGS_VERSION: u32 = 2;

/// Keys of version 1 that never come back: secrets, and values the app no longer chooses.
const DROPPED_V1_KEYS: [&str; 5] = [
    "server_url",
    "api_token",
    "external_key",
    "interval_minutes",
    "region",
];

#[derive(Debug, Error)]
pub enum SettingsError {
    #[error("failed to read settings: {0}")]
    Read(String),
    #[error("invalid settings JSON: {0}")]
    Invalid(String),
    #[error("failed to write settings: {0}")]
    Write(String),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum CloseBehavior {
    Quit,
    #[default]
    MinimizeToTray,
}

/// The auction house chosen by hand (used when detection is off, or when no Agio character is found).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ManualSelection {
    pub region: String,
    pub ruleset: String,
    pub faction: String,
}

/// One auction house configured in the Options list (region + ruleset, with one marked primary).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SavedRealm {
    pub region: String,
    pub ruleset: String,
    #[serde(default)]
    pub primary: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct AppSettings {
    pub version: u32,
    pub output_dir: String,
    pub language: String,
    pub auto_sync: bool,
    pub detect_from_game: bool,
    pub manual_selection: Option<ManualSelection>,
    #[serde(default)]
    pub realms: Vec<SavedRealm>,
    /// Ruleset remembered per character, keyed by `<region>/<Name@realm>`.
    pub remembered_rulesets: BTreeMap<String, String>,
    pub start_with_windows: bool,
    pub start_minimized: bool,
    pub always_minimize_to_tray: bool,
    pub close_behavior: CloseBehavior,
    pub notify_still_in_tray: bool,
    pub still_in_tray_shown: bool,
    /// The first-time setup wizard of the main window is finished. False until the player finishes it.
    pub setup_done: bool,
    pub notify_new_prices: bool,
    pub notify_sync_problems: bool,
    pub notify_history: bool,
    pub notify_backup: bool,
    /// Share the prices that change in the player's Full Scans. On by default; the player can turn it off.
    pub share_price_updates: bool,
    /// The player was told about the sharing (the wizard, the notice of the main window or Options). Nothing is sent
    /// before that, so an update of the app never starts sharing in silence.
    pub share_notice_seen: bool,
}

impl Default for AppSettings {
    fn default() -> Self {
        Self {
            version: SETTINGS_VERSION,
            output_dir: String::new(),
            language: "es".to_owned(),
            auto_sync: true,
            detect_from_game: true,
            manual_selection: None,
            realms: Vec::new(),
            remembered_rulesets: BTreeMap::new(),
            start_with_windows: true,
            start_minimized: false,
            always_minimize_to_tray: true,
            close_behavior: CloseBehavior::MinimizeToTray,
            notify_still_in_tray: true,
            still_in_tray_shown: false,
            setup_done: false,
            notify_new_prices: true,
            notify_sync_problems: true,
            notify_history: true,
            notify_backup: true,
            share_price_updates: true,
            share_notice_seen: false,
        }
    }
}

/// What a read changed, for the log: the version found and the names (never the values) of dropped keys.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct MigrationReport {
    pub from_version: u32,
    pub dropped_keys: Vec<String>,
}

impl AppSettings {
    /// Parses a settings file of any known version. Unknown keys are ignored.
    pub fn from_json_str(raw: &str) -> Result<(Self, MigrationReport), SettingsError> {
        let value: Value =
            serde_json::from_str(raw).map_err(|e| SettingsError::Invalid(e.to_string()))?;
        let Value::Object(map) = value else {
            return Err(SettingsError::Invalid(
                "settings root must be an object".to_owned(),
            ));
        };
        let from_version = map
            .get("version")
            .and_then(Value::as_u64)
            .map(|v| v as u32)
            .unwrap_or(1);
        match from_version {
            1 => Ok(migrate_v1(&map)),
            SETTINGS_VERSION => {
                let settings: Self = serde_json::from_value(Value::Object(map))
                    .map_err(|e| SettingsError::Invalid(e.to_string()))?;
                Ok((
                    settings,
                    MigrationReport {
                        from_version,
                        dropped_keys: Vec::new(),
                    },
                ))
            }
            other => Err(SettingsError::Invalid(format!(
                "unsupported settings version {other}"
            ))),
        }
    }

    /// Reads the settings file. A missing file gives the defaults.
    pub fn load(path: &Path) -> Result<(Self, MigrationReport), SettingsError> {
        match fs::read_to_string(path) {
            Ok(raw) => Self::from_json_str(&raw),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok((
                // First run: the language follows Windows at each start; every other default is in `Default`.
                Self {
                    language: crate::i18n::AUTO.to_owned(),
                    ..Self::default()
                },
                MigrationReport {
                    from_version: SETTINGS_VERSION,
                    dropped_keys: Vec::new(),
                },
            )),
            Err(err) => Err(SettingsError::Read(err.to_string())),
        }
    }

    /// Writes the settings file (version 2, no secrets), replacing the previous file atomically.
    pub fn save(&self, path: &Path) -> Result<(), SettingsError> {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).map_err(|e| SettingsError::Write(e.to_string()))?;
        }
        let mut settings = self.clone();
        settings.version = SETTINGS_VERSION;
        let raw = serde_json::to_string_pretty(&settings)
            .map_err(|e| SettingsError::Write(e.to_string()))?;
        crate::fsutil::write_atomic(path, raw.as_bytes()).map_err(SettingsError::Write)
    }
}

/// Version 1 kept `region`, `ruleset` and `faction` as the chosen house. They become the manual selection, so a
/// player who had one chosen keeps it as the fallback. `external_key`, `server_url`, `api_token` and
/// `interval_minutes` are dropped.
fn migrate_v1(map: &Map<String, Value>) -> (AppSettings, MigrationReport) {
    let mut settings = AppSettings::default();
    let mut dropped = Vec::new();

    if let Some(output) = map.get("output_dir").and_then(Value::as_str) {
        settings.output_dir = output.to_owned();
    }
    if let Some(language) = map.get("language").and_then(Value::as_str) {
        // Kept as stored: `auto`, a shipped code, or a code this build does not know (read as English, and logged).
        if !language.trim().is_empty() {
            settings.language = language.to_owned();
        }
    }
    if let Some(auto_sync) = map.get("auto_sync").and_then(Value::as_bool) {
        settings.auto_sync = auto_sync;
    }

    let text = |key: &str| {
        map.get(key)
            .and_then(Value::as_str)
            .map(|v| v.trim().to_ascii_lowercase())
            .filter(|v| !v.is_empty())
    };
    if let (Some(region), Some(ruleset), Some(faction)) =
        (text("region"), text("ruleset"), text("faction"))
    {
        settings.manual_selection = Some(ManualSelection {
            region,
            ruleset,
            faction,
        });
    }

    for key in DROPPED_V1_KEYS {
        if map.contains_key(key) {
            dropped.push(key.to_owned());
        }
    }

    (
        settings,
        MigrationReport {
            from_version: 1,
            dropped_keys: dropped,
        },
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    const V1_SAMPLE: &str = r#"{
        "server_url": "https://vault.example.invalid",
        "api_token": "secret-token-value",
        "output_dir": "C:\\WoW\\Agio",
        "region": "eu",
        "ruleset": "pvp",
        "faction": "alliance",
        "external_key": "blizzard:2:114",
        "interval_minutes": 15,
        "language": "en",
        "auto_sync": true
    }"#;

    #[test]
    fn v1_migration_keeps_every_other_value_and_drops_secrets() {
        let (settings, report) = AppSettings::from_json_str(V1_SAMPLE).expect("v1 parses");
        assert_eq!(report.from_version, 1);
        assert_eq!(settings.output_dir, "C:\\WoW\\Agio");
        assert_eq!(settings.language, "en");
        assert!(settings.auto_sync);
        assert_eq!(
            settings.manual_selection,
            Some(ManualSelection {
                region: "eu".to_owned(),
                ruleset: "pvp".to_owned(),
                faction: "alliance".to_owned(),
            })
        );
        assert!(settings.start_with_windows, "new keys take their defaults");
        assert!(settings.notify_history);
        let dropped = report.dropped_keys.join(",");
        for name in [
            "server_url",
            "api_token",
            "external_key",
            "interval_minutes",
            "region",
        ] {
            assert!(dropped.contains(name), "{name} is reported as dropped");
        }
    }

    #[test]
    fn migrated_file_never_contains_the_secret_values() {
        let (settings, _) = AppSettings::from_json_str(V1_SAMPLE).expect("v1 parses");
        let saved = serde_json::to_string(&settings).expect("serializes");
        assert!(!saved.contains("secret-token-value"));
        assert!(!saved.contains("server_url"));
        assert!(!saved.contains("api_token"));
        assert!(saved.contains("\"version\":2"));
    }

    #[test]
    fn v1_without_a_chosen_house_leaves_manual_selection_empty() {
        let (settings, _) = AppSettings::from_json_str(r#"{"language":"es"}"#).expect("parses");
        assert_eq!(settings.manual_selection, None);
        assert_eq!(settings.language, "es");
    }

    #[test]
    fn a_stored_history_all_items_key_is_ignored_not_an_error() {
        // The history choice moved to the addon (`AgioDB.priceDownload`); an older settings file still loads.
        let raw = r#"{"version": 2, "history_all_items": true, "language": "en"}"#;
        let (settings, report) = AppSettings::from_json_str(raw).expect("parses");
        assert_eq!(settings.language, "en");
        assert_eq!(report.from_version, 2);
        let saved = serde_json::to_string(&settings).expect("serializes");
        assert!(!saved.contains("history_all_items"));
    }

    #[test]
    fn v2_round_trip_keeps_everything() {
        let mut settings = AppSettings {
            output_dir: "D:\\addon".to_owned(),
            close_behavior: CloseBehavior::Quit,
            ..AppSettings::default()
        };
        settings
            .remembered_rulesets
            .insert("us/Someone@realm".to_owned(), "hardcore".to_owned());
        let raw = serde_json::to_string(&settings).expect("serializes");
        let (back, report) = AppSettings::from_json_str(&raw).expect("parses");
        assert_eq!(back, settings);
        assert_eq!(report.from_version, 2);
        assert!(report.dropped_keys.is_empty());
    }

    #[test]
    fn defaults_follow_the_approved_values() {
        let defaults = AppSettings::default();
        assert!(defaults.start_with_windows, "Start with Windows is on (Q6)");
        assert!(!defaults.start_minimized);
        assert!(defaults.always_minimize_to_tray);
        assert_eq!(defaults.close_behavior, CloseBehavior::MinimizeToTray);
        assert!(defaults.notify_history);
        assert!(defaults.notify_backup);
    }

    #[test]
    fn unknown_version_and_broken_json_are_errors() {
        assert!(AppSettings::from_json_str("{not json").is_err());
        assert!(AppSettings::from_json_str(r#"{"version": 9}"#).is_err());
        assert!(AppSettings::from_json_str("[]").is_err());
    }

    #[test]
    fn save_then_load_writes_version_2_without_temp_file() {
        let dir = std::env::temp_dir().join(format!("agio-test-settings-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let path = dir.join(SETTINGS_FILENAME);
        let settings = AppSettings::default();
        settings.save(&path).expect("saves");
        let (back, _) = AppSettings::load(&path).expect("loads");
        assert_eq!(back, settings);
        assert!(!dir.join("agio-sync-settings.json.tmp").exists());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn missing_file_gives_defaults() {
        let path = std::env::temp_dir().join("agio-test-no-such-settings-file.json");
        let (settings, _) = AppSettings::load(&path).expect("defaults");
        let expected = AppSettings {
            language: crate::i18n::AUTO.to_owned(),
            ..AppSettings::default()
        };
        assert_eq!(settings, expected);
    }

    #[test]
    fn share_price_updates_defaults_to_true_and_respects_explicit_false() {
        assert!(AppSettings::default().share_price_updates);
        let (missing, _) = AppSettings::from_json_str(r#"{"version": 2}"#).expect("parse v2");
        assert!(missing.share_price_updates);
        assert!(
            !missing.share_notice_seen,
            "an older install was not told yet"
        );
        let (disabled, _) =
            AppSettings::from_json_str(r#"{"version": 2, "share_price_updates": false}"#)
                .expect("parse disabled");
        assert!(!disabled.share_price_updates);
    }

    #[test]
    fn a_language_this_build_does_not_know_is_kept_as_stored_for_the_english_fallback() {
        let (settings, _) = AppSettings::from_json_str(r#"{"language":"xx"}"#).expect("parses");
        assert_eq!(settings.language, "xx");
        let (auto, _) = AppSettings::from_json_str(r#"{"language":"auto"}"#).expect("parses");
        assert_eq!(auto.language, crate::i18n::AUTO);
    }

    #[test]
    fn realms_defaults_empty_for_old_files_and_round_trips_through_json() {
        let (old, _) =
            AppSettings::from_json_str(r#"{"version": 2}"#).expect("parse v2 without realms");
        assert!(old.realms.is_empty());

        let settings = AppSettings {
            realms: vec![
                SavedRealm {
                    region: "eu".to_owned(),
                    ruleset: "normal".to_owned(),
                    primary: true,
                },
                SavedRealm {
                    region: "us".to_owned(),
                    ruleset: "pvp".to_owned(),
                    primary: false,
                },
            ],
            ..AppSettings::default()
        };
        let raw = serde_json::to_string(&settings).expect("serializes");
        let (back, _) = AppSettings::from_json_str(&raw).expect("parses");
        assert_eq!(back.realms, settings.realms);
    }
}
