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
pub const MAX_REALMS: usize = 4;
pub const SAVED_FACTIONS: [&str; 2] = ["alliance", "horde"];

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

/// One auction house configured in the Options list (region + ruleset, with optional preferred faction and one marked primary).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SavedRealm {
    pub region: String,
    pub ruleset: String,
    #[serde(default)]
    pub faction: Option<String>,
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

fn normalize_allowed(raw: &str, allowed: &[&'static str]) -> Option<String> {
    let folded = raw.trim().to_ascii_lowercase();
    allowed.contains(&folded.as_str()).then_some(folded)
}

fn normalize_saved_faction(raw: Option<&str>) -> Result<Option<String>, String> {
    let Some(raw) = raw else {
        return Ok(None);
    };
    let folded = raw.trim().to_ascii_lowercase();
    if folded.is_empty() {
        return Ok(None);
    }
    if SAVED_FACTIONS.contains(&folded.as_str()) {
        Ok(Some(folded))
    } else {
        Err(format!("unsupported realm faction: {folded}"))
    }
}

/// Validates and normalizes the Options realm list (max 4, unique `(region, ruleset)`, valid fields, exactly one primary).
pub fn validate_realms(realms: &[SavedRealm]) -> Result<Vec<SavedRealm>, String> {
    if realms.is_empty() {
        return Ok(Vec::new());
    }
    if realms.len() > MAX_REALMS {
        return Err(format!("at most {MAX_REALMS} realms may be configured"));
    }
    let mut normalized = Vec::with_capacity(realms.len());
    let mut seen = std::collections::BTreeSet::new();
    let mut primaries = 0usize;
    for realm in realms {
        let region = normalize_allowed(&realm.region, &crate::detect::REGIONS)
            .ok_or_else(|| format!("unknown realm region: {}", realm.region))?;
        let ruleset = normalize_allowed(&realm.ruleset, &crate::detect::RULESETS)
            .ok_or_else(|| format!("unknown realm ruleset: {}", realm.ruleset))?;
        let faction = normalize_saved_faction(realm.faction.as_deref())?;
        if !seen.insert((region.clone(), ruleset.clone())) {
            return Err(format!("duplicate realm ({region}, {ruleset})"));
        }
        if realm.primary {
            primaries += 1;
        }
        normalized.push(SavedRealm {
            region,
            ruleset,
            faction,
            primary: realm.primary,
        });
    }
    if primaries != 1 {
        return Err("exactly one realm must be marked primary".to_owned());
    }
    Ok(normalized)
}

/// Details of an automatic migration into `AppSettings::realms` (for structured logging).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RealmMigration {
    pub reason: &'static str,
    pub region: String,
    pub ruleset: String,
    pub faction: Option<String>,
}

/// Migrates an empty `settings.realms` list from older single-realm settings without erasing `manual_selection` or
/// `remembered_rulesets`. Returns `None` if `realms` is already populated or no rule yields a valid realm.
pub fn migrate_realms(
    settings: &mut AppSettings,
    detected_region: Option<&str>,
    last_char_key: Option<&str>,
) -> Option<RealmMigration> {
    if !settings.realms.is_empty() {
        return None;
    }

    let valid_detected_region =
        detected_region.and_then(|r| normalize_allowed(r, &crate::detect::REGIONS));

    // Rule 1: manual selection.
    if let Some(manual) = &settings.manual_selection {
        if let (Some(region), Some(ruleset)) = (
            normalize_allowed(&manual.region, &crate::detect::REGIONS),
            normalize_allowed(&manual.ruleset, &crate::detect::RULESETS),
        ) {
            let faction = normalize_allowed(&manual.faction, &SAVED_FACTIONS);
            settings.realms = vec![SavedRealm {
                region: region.clone(),
                ruleset: ruleset.clone(),
                faction: faction.clone(),
                primary: true,
            }];
            return Some(RealmMigration {
                reason: "manual_selection",
                region,
                ruleset,
                faction,
            });
        }
    }

    // Rule 2: last character's remembered ruleset in the detected region.
    if let (Some(region), Some(char_key)) = (&valid_detected_region, last_char_key) {
        let key = format!("{region}/{char_key}");
        if let Some(ruleset) = settings
            .remembered_rulesets
            .get(&key)
            .and_then(|r| normalize_allowed(r, &crate::detect::RULESETS))
        {
            settings.realms = vec![SavedRealm {
                region: region.clone(),
                ruleset: ruleset.clone(),
                faction: None,
                primary: true,
            }];
            return Some(RealmMigration {
                reason: "last_character_ruleset",
                region: region.clone(),
                ruleset,
                faction: None,
            });
        }
    }

    // Rule 3: all remembered_rulesets entries agree on a single valid ruleset and a valid region is known.
    if !settings.remembered_rulesets.is_empty() {
        let mut distinct_rulesets = std::collections::BTreeSet::new();
        let mut all_valid = true;
        for raw_ruleset in settings.remembered_rulesets.values() {
            match normalize_allowed(raw_ruleset, &crate::detect::RULESETS) {
                Some(rs) => {
                    distinct_rulesets.insert(rs);
                }
                None => {
                    all_valid = false;
                    break;
                }
            }
        }
        if all_valid && distinct_rulesets.len() == 1 {
            let ruleset = distinct_rulesets.into_iter().next()?;
            let region = valid_detected_region.or_else(|| {
                let mut key_regions = std::collections::BTreeSet::new();
                for k in settings.remembered_rulesets.keys() {
                    let prefix = k.split_once('/').map(|(reg, _)| reg)?;
                    let reg = normalize_allowed(prefix, &crate::detect::REGIONS)?;
                    key_regions.insert(reg);
                }
                (key_regions.len() == 1)
                    .then(|| key_regions.into_iter().next())
                    .flatten()
            });
            if let Some(region) = region {
                settings.realms = vec![SavedRealm {
                    region: region.clone(),
                    ruleset: ruleset.clone(),
                    faction: None,
                    primary: true,
                }];
                return Some(RealmMigration {
                    reason: "remembered_rulesets_agreed",
                    region,
                    ruleset,
                    faction: None,
                });
            }
        }
    }

    None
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
                    faction: Some("horde".to_owned()),
                    primary: true,
                },
                SavedRealm {
                    region: "us".to_owned(),
                    ruleset: "pvp".to_owned(),
                    faction: None,
                    primary: false,
                },
            ],
            ..AppSettings::default()
        };
        let raw = serde_json::to_string(&settings).expect("serializes");
        let (back, _) = AppSettings::from_json_str(&raw).expect("parses");
        assert_eq!(back.realms, settings.realms);
    }

    fn realm(region: &str, ruleset: &str, faction: Option<&str>, primary: bool) -> SavedRealm {
        SavedRealm {
            region: region.to_owned(),
            ruleset: ruleset.to_owned(),
            faction: faction.map(str::to_owned),
            primary,
        }
    }

    #[test]
    fn validate_realms_accepts_empty_and_normalizes_valid_list() {
        assert_eq!(validate_realms(&[]), Ok(Vec::new()));
        let input = vec![
            realm(" EU ", " Normal ", Some(" Horde "), true),
            realm("us", "PVP", None, false),
        ];
        let out = validate_realms(&input).expect("valid");
        assert_eq!(
            out,
            vec![
                realm("eu", "normal", Some("horde"), true),
                realm("us", "pvp", None, false),
            ]
        );
    }

    #[test]
    fn validate_realms_rejects_over_limit_duplicates_bad_primaries_and_unknown_values() {
        let too_many = vec![
            realm("us", "normal", None, true),
            realm("us", "pvp", None, false),
            realm("eu", "normal", None, false),
            realm("eu", "pvp", None, false),
            realm("kr", "normal", None, false),
        ];
        assert!(validate_realms(&too_many).is_err());

        let dup = vec![
            realm("EU", "Normal", None, true),
            realm("eu", "normal", Some("alliance"), false),
        ];
        assert!(validate_realms(&dup).is_err());

        let zero_primary = vec![realm("us", "normal", None, false)];
        assert!(validate_realms(&zero_primary).is_err());

        let two_primaries = vec![
            realm("us", "normal", None, true),
            realm("eu", "normal", None, true),
        ];
        assert!(validate_realms(&two_primaries).is_err());

        assert!(validate_realms(&[realm("cn", "normal", None, true)]).is_err());
        assert!(validate_realms(&[realm("us", "mythic", None, true)]).is_err());
        assert!(validate_realms(&[realm("us", "normal", Some("neutral"), true)]).is_err());
        assert!(validate_realms(&[realm("us", "normal", Some("other"), true)]).is_err());
    }

    #[test]
    fn migrate_realms_uses_all_three_fallback_rules_and_skips_when_non_empty() {
        // Non-empty realms: no-op.
        let mut already = AppSettings {
            realms: vec![realm("us", "normal", None, true)],
            manual_selection: Some(ManualSelection {
                region: "eu".to_owned(),
                ruleset: "pvp".to_owned(),
                faction: "horde".to_owned(),
            }),
            ..AppSettings::default()
        };
        assert_eq!(migrate_realms(&mut already, Some("eu"), Some("A@r")), None);
        assert_eq!(already.realms, vec![realm("us", "normal", None, true)]);

        // Rule 1: manual_selection (drops neutral faction, keeps alliance/horde, retains manual_selection).
        let mut s1 = AppSettings {
            manual_selection: Some(ManualSelection {
                region: "EU".to_owned(),
                ruleset: "PVP".to_owned(),
                faction: "neutral".to_owned(),
            }),
            ..AppSettings::default()
        };
        let m1 = migrate_realms(&mut s1, None, None).expect("rule 1");
        assert_eq!(m1.reason, "manual_selection");
        assert_eq!(m1.faction, None);
        assert_eq!(s1.realms, vec![realm("eu", "pvp", None, true)]);
        assert!(s1.manual_selection.is_some());

        // Rule 2: last_character_ruleset.
        let mut s2 = AppSettings::default();
        s2.remembered_rulesets
            .insert("us/Alpha@r".to_owned(), "hardcore".to_owned());
        s2.remembered_rulesets
            .insert("us/Beta@r".to_owned(), "pvp".to_owned());
        let m2 = migrate_realms(&mut s2, Some("us"), Some("Alpha@r")).expect("rule 2");
        assert_eq!(m2.reason, "last_character_ruleset");
        assert_eq!(s2.realms, vec![realm("us", "hardcore", None, true)]);
        assert_eq!(s2.remembered_rulesets.len(), 2);

        // Rule 3: remembered_rulesets_agreed (with region from keys when detected_region is None).
        let mut s3 = AppSettings::default();
        s3.remembered_rulesets
            .insert("eu/One@r".to_owned(), "roleplay".to_owned());
        s3.remembered_rulesets
            .insert("eu/Two@r".to_owned(), "ROLEPLAY".to_owned());
        let m3 = migrate_realms(&mut s3, None, None).expect("rule 3");
        assert_eq!(m3.reason, "remembered_rulesets_agreed");
        assert_eq!(s3.realms, vec![realm("eu", "roleplay", None, true)]);

        // Rule 3 does not fire when remembered_rulesets disagree.
        let mut disagree = AppSettings::default();
        disagree
            .remembered_rulesets
            .insert("eu/One@r".to_owned(), "normal".to_owned());
        disagree
            .remembered_rulesets
            .insert("eu/Two@r".to_owned(), "pvp".to_owned());
        assert_eq!(migrate_realms(&mut disagree, Some("eu"), None), None);
        assert!(disagree.realms.is_empty());
    }
}
