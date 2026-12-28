//! Detection from the game's local files. No server call. Region comes from `Config.wtf`; the character, its
//! faction and the account come from the Agio SavedVariables of every account (the character with the
//! highest `seen` wins). The ruleset is not on disk: the app asks for it once per character.

use crate::luatable::{read_global_table, LuaError, LuaKey, LuaValue};
use sha2::{Digest, Sha256};
use std::fs;
use std::path::{Path, PathBuf};

pub const REGIONS: [&str; 4] = ["us", "eu", "kr", "tw"];
pub const RULESETS: [&str; 5] = ["normal", "pvp", "roleplay", "roleplay_pvp", "hardcore"];
pub const FACTIONS: [&str; 3] = ["alliance", "horde", "neutral"];

/// The Agio table that holds one record per character, keyed `Name@realm`.
/// (The addon saves the table as `accountCharacters`.)
pub const CHARACTERS_TABLE_KEY: &str = "accountCharacters";
pub const SAVED_VARIABLES_GLOBAL: &str = "AgioDB";
pub const ADDON_FOLDER_NAME: &str = "Agio";
pub const ADDON_TOC_FILENAME: &str = "Agio.toc";

/// Known install roots probed on each drive. The first that exists wins.
const PROBE_SUFFIXES: [&str; 5] = [
    r"World of Warcraft\_forever_\Interface\AddOns\Agio",
    r"Games\World of Warcraft\_forever_\Interface\AddOns\Agio",
    r"BattleNet\World of Warcraft\_forever_\Interface\AddOns\Agio",
    r"Program Files (x86)\World of Warcraft\_forever_\Interface\AddOns\Agio",
    r"Program Files\World of Warcraft\_forever_\Interface\AddOns\Agio",
];

/// The allowlisted region of a `Config.wtf` `SET portal "<CODE>"` line, or `None`.
pub fn parse_portal(config_text: &str) -> Option<&'static str> {
    config_text.lines().find_map(|line| {
        let mut parts = line.split_whitespace();
        let set = parts.next()?;
        let key = parts.next()?;
        if !set.eq_ignore_ascii_case("SET") || !key.eq_ignore_ascii_case("portal") {
            return None;
        }
        let value = line.split_once(key)?.1.trim().trim_matches('"').trim();
        let code = value.to_ascii_lowercase();
        REGIONS.iter().copied().find(|region| *region == code)
    })
}

/// Maps the saved faction value to `alliance`, `horde` or `neutral`. Anything else is not detected.
pub fn parse_faction(raw: &str) -> Option<&'static str> {
    let folded = raw.trim().to_ascii_lowercase();
    FACTIONS.iter().copied().find(|faction| *faction == folded)
}

/// Maps the saved ruleset value to one of [`RULESETS`]. Anything else is not detected.
pub fn parse_ruleset(raw: &str) -> Option<&'static str> {
    let folded = raw.trim().to_ascii_lowercase();
    RULESETS.iter().copied().find(|ruleset| *ruleset == folded)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CharRecord {
    /// The saved key, `Name@realm`. The realm is kept for matching the remembered ruleset; it is never shown.
    pub key: String,
    pub name: String,
    pub faction: Option<&'static str>,
    pub ruleset: Option<&'static str>,
    pub seen: i64,
}

/// Reads the character records of one account's Agio SavedVariables. Only `AgioDB.accountCharacters`
/// is read; the rest of the file is skipped.
pub fn characters_from_saved(src: &str) -> Result<Vec<CharRecord>, LuaError> {
    let Some(db) = read_global_table(src, SAVED_VARIABLES_GLOBAL, Some(&[CHARACTERS_TABLE_KEY]))?
    else {
        return Ok(Vec::new());
    };
    let Some(chars) = db.get(CHARACTERS_TABLE_KEY).and_then(LuaValue::as_table) else {
        return Ok(Vec::new());
    };
    let mut out = Vec::new();
    for (key, value) in &chars.entries {
        let LuaKey::Str(key) = key else {
            continue;
        };
        let Some(record) = value.as_table() else {
            continue;
        };
        let name = key
            .split_once('@')
            .map_or(key.as_str(), |(name, _)| name)
            .to_owned();
        let faction = record
            .get("faction")
            .and_then(LuaValue::as_str)
            .and_then(parse_faction);
        let ruleset = record
            .get("ruleset")
            .and_then(LuaValue::as_str)
            .and_then(parse_ruleset);
        let seen = record
            .get("seen")
            .and_then(LuaValue::as_number)
            .map_or(0, |v| v as i64);
        out.push(CharRecord {
            key: key.clone(),
            name,
            faction,
            ruleset,
            seen,
        });
    }
    Ok(out)
}

/// The record with the highest `seen` across accounts. A tie goes to the key that sorts last, so the answer is stable.
pub fn latest_character(records: &[CharRecord]) -> Option<&CharRecord> {
    records
        .iter()
        .max_by(|a, b| a.seen.cmp(&b.seen).then_with(|| a.key.cmp(&b.key)))
}

/// Identifies an account folder without revealing its name: first 8 hex characters of SHA-256.
pub fn opaque_account_id(folder_name: &str) -> String {
    Sha256::digest(folder_name.as_bytes())
        .iter()
        .take(4)
        .map(|b| format!("{b:02x}"))
        .collect()
}

/// The `_forever_` folder of an addon folder `<WoW>\_forever_\Interface\AddOns\Agio`.
pub fn forever_dir_of(addon_dir: &Path) -> Option<PathBuf> {
    let addons = addon_dir.parent()?;
    let interface = addons.parent()?;
    let forever = interface.parent()?;
    let names_match = addon_dir.file_name()?.to_str()? == ADDON_FOLDER_NAME
        && addons.file_name()?.to_str()? == "AddOns"
        && interface.file_name()?.to_str()? == "Interface";
    names_match.then(|| forever.to_path_buf())
}

/// The first probe path that exists (`exists` is injected for tests).
pub fn first_existing(probes: &[PathBuf], exists: impl Fn(&Path) -> bool) -> Option<PathBuf> {
    probes.iter().find(|p| exists(p)).cloned()
}

/// Probe paths on every drive letter from `C` to `Z`.
pub fn default_probe_paths() -> Vec<PathBuf> {
    let mut out = Vec::new();
    for letter in b'C'..=b'Z' {
        for suffix in PROBE_SUFFIXES {
            out.push(PathBuf::from(format!("{}:\\{suffix}", char::from(letter))));
        }
    }
    out
}

/// Whether `path` is a Agio addon folder: it holds `Agio.toc` and sits in the `_forever_` layout that the
/// rest of the app reads (`<WoW>\_forever_\Interface\AddOns\Agio`).
pub fn is_addon_folder(path: &Path) -> bool {
    path.join(ADDON_TOC_FILENAME).is_file() && forever_dir_of(path).is_some()
}

/// Where the addon folder in use comes from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AddonSource {
    /// The folder the player picked, still valid.
    Chosen,
    /// Found by the automatic probes.
    Detected,
    /// No valid folder at all.
    None,
}

impl AddonSource {
    pub fn as_str(self) -> &'static str {
        match self {
            AddonSource::Chosen => "chosen",
            AddonSource::Detected => "detected",
            AddonSource::None => "none",
        }
    }
}

/// The addon folder in use, where it came from, and whether a folder the player chose has stopped being valid.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AddonChoice {
    pub dir: Option<PathBuf>,
    pub source: AddonSource,
    /// True when a folder was chosen but no longer checks out (moved, renamed or without Agio.toc).
    pub chosen_invalid: bool,
    /// What the automatic probes found on their own, whatever the chosen folder says.
    pub probe: Option<PathBuf>,
}

/// A folder the player chose with "Change..." wins while it is valid, because a deliberate choice must win. When it
/// is not valid, the probe result is used and `chosen_invalid` says so. Pure, so the rule is testable without disk.
pub fn resolve_addon_choice(
    chosen: Option<&Path>,
    probe: Option<PathBuf>,
    is_valid: impl Fn(&Path) -> bool,
) -> AddonChoice {
    let chosen_invalid = matches!(chosen, Some(path) if !is_valid(path));
    let (dir, source) = match (chosen, &probe) {
        (Some(path), _) if is_valid(path) => (Some(path.to_path_buf()), AddonSource::Chosen),
        (_, Some(found)) => (Some(found.clone()), AddonSource::Detected),
        _ => (None, AddonSource::None),
    };
    AddonChoice {
        dir,
        source,
        chosen_invalid,
        probe,
    }
}

/// The addon folder choice for the saved `output_dir` (empty when the player never chose one).
pub fn addon_choice(saved: &str) -> AddonChoice {
    let trimmed = saved.trim();
    let chosen = (!trimmed.is_empty()).then(|| PathBuf::from(trimmed));
    resolve_addon_choice(
        chosen.as_deref(),
        first_existing(&default_probe_paths(), |p| p.is_dir()),
        is_addon_folder,
    )
}

/// The addon folder in use: the chosen one while valid, otherwise the first probe that exists.
pub fn effective_addon_dir(saved: &str) -> Option<PathBuf> {
    addon_choice(saved).dir
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Detection {
    pub region: Option<&'static str>,
    pub character: Option<CharRecord>,
    pub all_characters: Vec<CharRecord>,
    pub accounts_read: usize,
    /// Opaque ids (see [`opaque_account_id`]) of the accounts whose file could not be parsed.
    pub failed_accounts: Vec<String>,
    pub config_found: bool,
}

/// Scans `<forever>\WTF`: `Config.wtf` for the region, and every account's Agio SavedVariables for the
/// character. A file that cannot be read or parsed is counted, never fatal.
pub fn scan_forever(forever_dir: &Path) -> Detection {
    let wtf = forever_dir.join("WTF");
    let mut detection = Detection::default();
    if let Ok(config) = fs::read_to_string(wtf.join("Config.wtf")) {
        detection.config_found = true;
        detection.region = parse_portal(&config);
    }
    let mut records = Vec::new();
    let Ok(accounts) = fs::read_dir(wtf.join("Account")) else {
        return detection;
    };
    for entry in accounts.flatten() {
        let folder = entry.file_name().to_string_lossy().into_owned();
        let file = entry.path().join("SavedVariables").join("Agio.lua");
        let Ok(raw) = fs::read_to_string(&file) else {
            continue;
        };
        detection.accounts_read += 1;
        match characters_from_saved(&raw) {
            Ok(found) => records.extend(found),
            Err(_) => detection.failed_accounts.push(opaque_account_id(&folder)),
        }
    }
    detection.character = latest_character(&records).cloned();
    detection.all_characters = records;
    detection
}

#[cfg(test)]
mod tests {
    use super::*;

    const CONFIG_EU: &str = include_str!("../tests/fixtures/Config.wtf");
    const CONFIG_UNKNOWN: &str = include_str!("../tests/fixtures/Config-unknown-portal.wtf");
    const ACCOUNT_A: &str = include_str!("../tests/fixtures/Agio-account-a.lua");
    const ACCOUNT_B: &str = include_str!("../tests/fixtures/Agio-account-b.lua");
    const UNKNOWN_FACTION: &str = include_str!("../tests/fixtures/Agio-unknown-faction.lua");

    #[test]
    fn portal_is_read_case_insensitively_and_allowlisted() {
        assert_eq!(parse_portal(CONFIG_EU), Some("eu"));
        assert_eq!(
            parse_portal(CONFIG_UNKNOWN),
            None,
            "CN is not in the allowlist"
        );
        assert_eq!(parse_portal(""), None);
        assert_eq!(parse_portal("SET portal \"US\"\n"), Some("us"));
        assert_eq!(parse_portal("set PORTAL KR"), Some("kr"));
    }

    #[test]
    fn faction_values_map_to_three_codes() {
        assert_eq!(parse_faction("Horde"), Some("horde"));
        assert_eq!(parse_faction(" ALLIANCE "), Some("alliance"));
        assert_eq!(parse_faction("Neutral"), Some("neutral"));
        assert_eq!(parse_faction("Mystery"), None);
    }

    #[test]
    fn highest_seen_across_two_accounts_wins() {
        let mut records = characters_from_saved(ACCOUNT_A).expect("account a");
        records.extend(characters_from_saved(ACCOUNT_B).expect("account b"));
        let winner = latest_character(&records).expect("a character");
        assert_eq!(winner.name, "Bravo");
        assert_eq!(winner.faction, Some("alliance"));
        assert_eq!(winner.seen, 300);
        assert_eq!(winner.key, "Bravo@testrealm");
    }

    #[test]
    fn only_the_characters_table_is_read_from_the_file() {
        let records = characters_from_saved(ACCOUNT_A).expect("parses");
        assert_eq!(
            records.len(),
            2,
            "the two characters of account a, nothing from other tables"
        );
        assert!(records.iter().all(|r| !r.key.contains("NotACharacter")));
    }

    #[test]
    fn unknown_faction_is_not_detected_but_the_character_is_kept() {
        let records = characters_from_saved(UNKNOWN_FACTION).expect("parses");
        assert_eq!(records.len(), 1);
        assert_eq!(records[0].faction, None);
    }

    #[test]
    fn a_file_without_the_table_has_no_characters() {
        let records = characters_from_saved("AgioLogDB = { x = 1 }").expect("parses");
        assert!(records.is_empty());
    }

    #[test]
    fn ties_on_seen_are_resolved_by_key() {
        let rec = |key: &str| CharRecord {
            key: key.to_owned(),
            name: key.to_owned(),
            faction: Some("horde"),
            ruleset: None,
            seen: 5,
        };
        let records = vec![rec("A@r"), rec("B@r")];
        assert_eq!(
            latest_character(&records).map(|r| r.key.as_str()),
            Some("B@r")
        );
    }

    #[test]
    fn forever_folder_is_derived_from_the_addon_folder_only_when_the_names_match() {
        let addon = Path::new(r"C:\Games\World of Warcraft\_forever_\Interface\AddOns\Agio");
        assert_eq!(
            forever_dir_of(addon),
            Some(PathBuf::from(r"C:\Games\World of Warcraft\_forever_"))
        );
        let wrong = Path::new(r"C:\Games\World of Warcraft\_forever_\Interface\AddOns\Other");
        assert_eq!(forever_dir_of(wrong), None);
    }

    #[test]
    fn first_existing_probe_wins() {
        let probes = vec![
            PathBuf::from("C:\\a"),
            PathBuf::from("D:\\b"),
            PathBuf::from("E:\\c"),
        ];
        let found = first_existing(&probes, |p| p.starts_with("D:"));
        assert_eq!(found, Some(PathBuf::from("D:\\b")));
        assert_eq!(first_existing(&probes, |_| false), None);
    }

    #[test]
    fn account_ids_are_short_and_do_not_contain_the_folder_name() {
        let id = opaque_account_id("ACCOUNTNAME#1");
        assert_eq!(id.len(), 8);
        assert!(!id.contains("ACCOUNT"));
        assert_eq!(id, opaque_account_id("ACCOUNTNAME#1"));
    }

    #[test]
    fn scan_reads_config_and_both_accounts_and_counts_a_broken_file() {
        let root = std::env::temp_dir().join(format!("agio-test-detect-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let wtf = root.join("WTF");
        fs::create_dir_all(wtf.join("Account").join("ACC_A").join("SavedVariables")).expect("dir");
        fs::create_dir_all(wtf.join("Account").join("ACC_B").join("SavedVariables")).expect("dir");
        fs::create_dir_all(wtf.join("Account").join("ACC_C").join("SavedVariables")).expect("dir");
        fs::write(wtf.join("Config.wtf"), CONFIG_EU).expect("config");
        fs::write(
            wtf.join("Account")
                .join("ACC_A")
                .join("SavedVariables")
                .join("Agio.lua"),
            ACCOUNT_A,
        )
        .expect("a");
        fs::write(
            wtf.join("Account")
                .join("ACC_B")
                .join("SavedVariables")
                .join("Agio.lua"),
            ACCOUNT_B,
        )
        .expect("b");
        fs::write(
            wtf.join("Account")
                .join("ACC_C")
                .join("SavedVariables")
                .join("Agio.lua"),
            "AgioDB = { [\"accountCharacters\"] = { [\"Broken@realm\"] = { [\"seen\"] = 1",
        )
        .expect("c");

        let detection = scan_forever(&root);
        assert!(detection.config_found);
        assert_eq!(detection.region, Some("eu"));
        assert_eq!(detection.accounts_read, 3);
        assert_eq!(detection.failed_accounts.len(), 1);
        assert_eq!(
            detection.character.map(|c| c.name),
            Some("Bravo".to_owned())
        );
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn missing_config_and_no_accounts_is_an_empty_detection() {
        let root = std::env::temp_dir().join("agio-test-detect-empty-no-such");
        let detection = scan_forever(&root);
        assert_eq!(detection, Detection::default());
    }

    #[test]
    fn character_records_accept_optional_ruleset_and_old_addon_records_without_it() {
        let src = r#"
AgioDB = {
    ["accountCharacters"] = {
        ["OldChar@realm"] = {
            ["faction"] = "Horde",
            ["seen"] = 100,
        },
        ["NewChar@realm"] = {
            ["faction"] = "Alliance",
            ["ruleset"] = " PvP ",
            ["seen"] = 200,
        },
        ["BadRuleset@realm"] = {
            ["faction"] = "Alliance",
            ["ruleset"] = "custom",
            ["seen"] = 150,
        },
    },
}
"#;
        let records = characters_from_saved(src).expect("parses");
        let old = records.iter().find(|r| r.name == "OldChar").expect("old");
        assert_eq!(old.ruleset, None);
        let new_rec = records.iter().find(|r| r.name == "NewChar").expect("new");
        assert_eq!(new_rec.ruleset, Some("pvp"));
        let bad = records
            .iter()
            .find(|r| r.name == "BadRuleset")
            .expect("bad");
        assert_eq!(bad.ruleset, None);
    }
}

#[cfg(test)]
mod addon_folder_tests {
    use super::*;

    /// A temporary `_forever_` install with a Agio folder; `toc` decides whether the .toc file exists.
    fn install(toc: bool) -> PathBuf {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let root = std::env::temp_dir().join(format!("agio-test-addon-{nanos}"));
        let addon = root
            .join("_forever_")
            .join("Interface")
            .join("AddOns")
            .join(ADDON_FOLDER_NAME);
        fs::create_dir_all(&addon).expect("create addon folder");
        if toc {
            fs::write(
                addon.join(ADDON_TOC_FILENAME),
                "## Title: Agio
",
            )
            .expect("write toc");
        }
        addon
    }

    #[test]
    fn a_folder_with_the_toc_in_the_forever_layout_is_valid() {
        assert!(is_addon_folder(&install(true)));
    }

    #[test]
    fn a_folder_without_the_toc_is_not_an_addon_folder() {
        assert!(!is_addon_folder(&install(false)));
    }

    #[test]
    fn a_toc_outside_the_forever_layout_is_not_an_addon_folder() {
        let root = std::env::temp_dir().join(format!("agio-test-loose-{}", std::process::id()));
        fs::create_dir_all(&root).expect("create folder");
        fs::write(
            root.join(ADDON_TOC_FILENAME),
            "## Title: Agio
",
        )
        .expect("write toc");
        assert!(!is_addon_folder(&root));
    }
}

#[cfg(test)]
mod resolution_tests {
    use super::*;

    fn probe() -> Option<PathBuf> {
        Some(PathBuf::from(
            "C:/World of Warcraft/_forever_/Interface/AddOns/Agio",
        ))
    }

    #[test]
    fn a_valid_chosen_folder_wins_over_detection() {
        let chosen = PathBuf::from("C:/Games/_forever_/Interface/AddOns/Agio");
        let choice = resolve_addon_choice(Some(&chosen), probe(), |_| true);
        assert_eq!(choice.dir, Some(chosen));
        assert_eq!(choice.source, AddonSource::Chosen);
        assert!(!choice.chosen_invalid);
        assert_eq!(choice.probe, probe());
    }

    #[test]
    fn an_invalid_chosen_folder_falls_back_to_detection_and_is_flagged() {
        let chosen = PathBuf::from("D:/moved/Agio");
        let choice = resolve_addon_choice(Some(&chosen), probe(), |_| false);
        assert_eq!(choice.dir, probe());
        assert_eq!(choice.source, AddonSource::Detected);
        assert!(choice.chosen_invalid);
    }

    #[test]
    fn an_invalid_chosen_folder_with_no_detection_leaves_nothing_in_use() {
        let chosen = PathBuf::from("D:/moved/Agio");
        let choice = resolve_addon_choice(Some(&chosen), None, |_| false);
        assert_eq!(choice.dir, None);
        assert_eq!(choice.source, AddonSource::None);
        assert!(choice.chosen_invalid);
    }

    #[test]
    fn without_a_chosen_folder_detection_decides_and_nothing_is_flagged() {
        let choice = resolve_addon_choice(None, probe(), |_| true);
        assert_eq!(choice.dir, probe());
        assert_eq!(choice.source, AddonSource::Detected);
        assert!(!choice.chosen_invalid);

        let none = resolve_addon_choice(None, None, |_| true);
        assert_eq!(none.dir, None);
        assert_eq!(none.source, AddonSource::None);
        assert!(!none.chosen_invalid);
    }
}
