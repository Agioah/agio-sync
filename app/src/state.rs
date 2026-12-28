//! The auction-house state of the main window, derived from detection and the saved choices.
//! `detected` when a Agio character and its ruleset are known; `needs-ruleset` when the character is known
//! but its ruleset is not; `missing` when no usable character exists and nothing was chosen by hand; `manual`
//! when the player chose the house. Detection wins as soon as a character appears.

use crate::detect::{parse_ruleset, CharRecord, Detection};
use crate::settings::{AppSettings, ManualSelection, SavedRealm, SAVED_FACTIONS};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MissingReason {
    /// Detection is off and no house was chosen by hand.
    NoSelection,
    /// No addon folder could be found (no `_forever_` install to read).
    NoAddonFolder,
    /// No Agio character in any account.
    NoCharacter,
    /// `Config.wtf` has no allowlisted portal.
    RegionNotDetected,
    /// The character's faction is not one of the three known values.
    FactionNotDetected,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AuthState {
    Detected {
        region: String,
        ruleset: String,
        faction: String,
        character: CharRecord,
    },
    NeedsRuleset {
        region: String,
        faction: String,
        character: CharRecord,
    },
    Missing {
        reason: MissingReason,
    },
    Manual(ManualSelection),
}

impl AuthState {
    /// The state name the UI shows and the log records.
    pub fn name(&self) -> &'static str {
        match self {
            Self::Detected { .. } => "detected",
            Self::NeedsRuleset { .. } => "needs-ruleset",
            Self::Missing { .. } => "missing",
            Self::Manual(_) => "manual",
        }
    }

    /// The house a sync uses, when the state has one.
    pub fn selection(&self) -> Option<ManualSelection> {
        match self {
            Self::Detected {
                region,
                ruleset,
                faction,
                ..
            } => Some(ManualSelection {
                region: region.clone(),
                ruleset: ruleset.clone(),
                faction: faction.clone(),
            }),
            Self::Manual(selection) => Some(selection.clone()),
            Self::NeedsRuleset { .. } | Self::Missing { .. } => None,
        }
    }
}

/// The key under which a ruleset is remembered: the region and the saved `Name@realm`.
pub fn remembered_key(region: &str, character_key: &str) -> String {
    format!("{region}/{character_key}")
}

/// The resolved realm to show as active, along with its faction and diagnostic reasons.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CurrentRealmResolution {
    pub realm: SavedRealm,
    pub faction: String,
    pub faction_source: &'static str,
    pub reason: &'static str,
}

fn usable_faction(raw: Option<&str>) -> Option<String> {
    let folded = raw?.trim().to_ascii_lowercase();
    SAVED_FACTIONS.contains(&folded.as_str()).then_some(folded)
}

fn character_ruleset(
    character: &CharRecord,
    region: &str,
    settings: &AppSettings,
) -> Option<&'static str> {
    character.ruleset.or_else(|| {
        settings
            .remembered_rulesets
            .get(&remembered_key(region, &character.key))
            .and_then(|raw| parse_ruleset(raw))
    })
}

fn latest_matching(
    characters: &[CharRecord],
    predicate: impl Fn(&CharRecord) -> bool,
) -> Option<&CharRecord> {
    characters
        .iter()
        .filter(|ch| predicate(ch))
        .max_by(|a, b| a.seen.cmp(&b.seen).then_with(|| a.key.cmp(&b.key)))
}

/// Resolves the faction (`"alliance"` or `"horde"`) for `realm` using:
/// 1. Latest character matching `(region, ruleset)` with `alliance`/`horde` -> `"realm_character"`
/// 2. `realm.faction` if `alliance`/`horde` -> `"saved_faction"`
/// 3. Latest character in `region` with `alliance`/`horde` -> `"region_character"`
/// 4. `"alliance"` -> `"default"`
pub fn resolve_realm_faction(
    realm: &SavedRealm,
    settings: &AppSettings,
    detection: &Detection,
) -> (String, &'static str) {
    let characters: &[CharRecord] = if detection.all_characters.is_empty() {
        detection.character.as_slice()
    } else {
        &detection.all_characters
    };
    let detected_region = detection
        .region
        .filter(|reg| reg.eq_ignore_ascii_case(&realm.region));
    let realm_ruleset = parse_ruleset(&realm.ruleset);

    if let (Some(reg), Some(rs)) = (detected_region, realm_ruleset) {
        if let Some(ch) = latest_matching(characters, |ch| {
            character_ruleset(ch, reg, settings) == Some(rs) && usable_faction(ch.faction).is_some()
        }) {
            if let Some(faction) = usable_faction(ch.faction) {
                return (faction, "realm_character");
            }
        }
    }

    if let Some(faction) = usable_faction(realm.faction.as_deref()) {
        return (faction, "saved_faction");
    }

    if detected_region.is_some() {
        if let Some(ch) = latest_matching(characters, |ch| usable_faction(ch.faction).is_some()) {
            if let Some(faction) = usable_faction(ch.faction) {
                return (faction, "region_character");
            }
        }
    }

    ("alliance".to_owned(), "default")
}

/// Resolves the active realm and its faction from `settings.realms` and local game `detection`.
/// Returns `None` when `settings.realms` is empty.
pub fn resolve_current_realm(
    settings: &AppSettings,
    detection: &Detection,
) -> Option<CurrentRealmResolution> {
    if settings.realms.is_empty() {
        return None;
    }
    let main = settings
        .realms
        .iter()
        .find(|r| r.primary)
        .unwrap_or(&settings.realms[0]);

    let (chosen, reason) = match (&detection.character, detection.region) {
        (None, _) => (main, "main_fallback_no_character"),
        (Some(_), None) => (main, "main_fallback_no_region"),
        (Some(character), Some(region)) => match character_ruleset(character, region, settings) {
            None => (main, "main_fallback_unknown_ruleset"),
            Some(ruleset) => match settings.realms.iter().find(|r| {
                r.region.eq_ignore_ascii_case(region) && r.ruleset.eq_ignore_ascii_case(ruleset)
            }) {
                Some(matched) => (matched, "last_character"),
                None => (main, "main_fallback_not_in_list"),
            },
        },
    };

    let (faction, faction_source) = resolve_realm_faction(chosen, settings, detection);
    Some(CurrentRealmResolution {
        realm: chosen.clone(),
        faction,
        faction_source,
        reason,
    })
}

fn manual_or(settings: &AppSettings, reason: MissingReason) -> AuthState {
    match &settings.manual_selection {
        Some(selection) => AuthState::Manual(selection.clone()),
        None => AuthState::Missing { reason },
    }
}

/// Derives the state. `addon_found` is false when no addon folder was found, so nothing was detected.
pub fn derive_state(detection: &Detection, addon_found: bool, settings: &AppSettings) -> AuthState {
    if let Some(resolved) = resolve_current_realm(settings, detection) {
        if addon_found {
            if let Some(character) = detection.character.clone() {
                return AuthState::Detected {
                    region: resolved.realm.region,
                    ruleset: resolved.realm.ruleset,
                    faction: resolved.faction,
                    character,
                };
            }
        }
        return AuthState::Manual(ManualSelection {
            region: resolved.realm.region,
            ruleset: resolved.realm.ruleset,
            faction: resolved.faction,
        });
    }
    if !settings.detect_from_game {
        return manual_or(settings, MissingReason::NoSelection);
    }
    if !addon_found {
        return manual_or(settings, MissingReason::NoAddonFolder);
    }
    let Some(character) = detection.character.clone() else {
        return manual_or(settings, MissingReason::NoCharacter);
    };
    let Some(faction) = character.faction else {
        return manual_or(settings, MissingReason::FactionNotDetected);
    };
    let Some(region) = detection.region else {
        return manual_or(settings, MissingReason::RegionNotDetected);
    };
    match settings
        .remembered_rulesets
        .get(&remembered_key(region, &character.key))
    {
        Some(ruleset) => AuthState::Detected {
            region: region.to_owned(),
            ruleset: ruleset.clone(),
            faction: faction.to_owned(),
            character,
        },
        None => AuthState::NeedsRuleset {
            region: region.to_owned(),
            faction: faction.to_owned(),
            character,
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn character(key: &str, faction: Option<&'static str>) -> CharRecord {
        CharRecord {
            key: key.to_owned(),
            name: key.split_once('@').map_or(key, |(n, _)| n).to_owned(),
            faction,
            ruleset: None,
            seen: 100,
        }
    }

    fn char_full(
        key: &str,
        faction: Option<&'static str>,
        ruleset: Option<&'static str>,
        seen: i64,
    ) -> CharRecord {
        CharRecord {
            key: key.to_owned(),
            name: key.split_once('@').map_or(key, |(n, _)| n).to_owned(),
            faction,
            ruleset,
            seen,
        }
    }

    fn found(region: Option<&'static str>, record: Option<CharRecord>) -> Detection {
        Detection {
            region,
            all_characters: record.iter().cloned().collect(),
            character: record,
            accounts_read: 1,
            failed_accounts: Vec::new(),
            config_found: true,
        }
    }

    fn realm(region: &str, ruleset: &str, faction: Option<&str>, primary: bool) -> SavedRealm {
        SavedRealm {
            region: region.to_owned(),
            ruleset: ruleset.to_owned(),
            faction: faction.map(str::to_owned),
            primary,
        }
    }

    fn selection() -> ManualSelection {
        ManualSelection {
            region: "us".to_owned(),
            ruleset: "pvp".to_owned(),
            faction: "neutral".to_owned(),
        }
    }

    #[test]
    fn character_with_remembered_ruleset_is_detected() {
        let mut settings = AppSettings::default();
        settings
            .remembered_rulesets
            .insert("eu/Alpha@testrealm".to_owned(), "normal".to_owned());
        let state = derive_state(
            &found(
                Some("eu"),
                Some(character("Alpha@testrealm", Some("horde"))),
            ),
            true,
            &settings,
        );
        assert_eq!(state.name(), "detected");
        assert_eq!(
            state.selection(),
            Some(ManualSelection {
                region: "eu".to_owned(),
                ruleset: "normal".to_owned(),
                faction: "horde".to_owned(),
            })
        );
    }

    #[test]
    fn character_without_remembered_ruleset_needs_one() {
        let state = derive_state(
            &found(
                Some("eu"),
                Some(character("Alpha@testrealm", Some("horde"))),
            ),
            true,
            &AppSettings::default(),
        );
        assert_eq!(state.name(), "needs-ruleset");
        assert_eq!(
            state.selection(),
            None,
            "sync is disabled until a ruleset is chosen"
        );
    }

    #[test]
    fn ruleset_is_remembered_per_character_and_region() {
        let mut settings = AppSettings::default();
        settings
            .remembered_rulesets
            .insert("us/Alpha@testrealm".to_owned(), "hardcore".to_owned());
        // Same character on another region is a different entry.
        let state = derive_state(
            &found(
                Some("eu"),
                Some(character("Alpha@testrealm", Some("horde"))),
            ),
            true,
            &settings,
        );
        assert_eq!(state.name(), "needs-ruleset");
    }

    #[test]
    fn no_character_without_a_choice_is_missing() {
        let state = derive_state(&found(Some("eu"), None), true, &AppSettings::default());
        assert_eq!(
            state,
            AuthState::Missing {
                reason: MissingReason::NoCharacter
            }
        );
    }

    #[test]
    fn no_character_with_a_saved_choice_is_manual() {
        let settings = AppSettings {
            manual_selection: Some(selection()),
            ..AppSettings::default()
        };
        let state = derive_state(&found(None, None), true, &settings);
        assert_eq!(state.name(), "manual");
        assert_eq!(state.selection(), Some(selection()));
    }

    #[test]
    fn manual_switches_back_to_detected_when_a_character_appears() {
        let mut settings = AppSettings {
            manual_selection: Some(selection()),
            ..AppSettings::default()
        };
        settings
            .remembered_rulesets
            .insert("eu/Alpha@testrealm".to_owned(), "normal".to_owned());
        let before = derive_state(&found(None, None), true, &settings);
        assert_eq!(before.name(), "manual");
        let after = derive_state(
            &found(
                Some("eu"),
                Some(character("Alpha@testrealm", Some("horde"))),
            ),
            true,
            &settings,
        );
        assert_eq!(
            after.name(),
            "detected",
            "the choice is kept but detection wins"
        );
    }

    #[test]
    fn unknown_faction_or_region_is_not_detected() {
        let settings = AppSettings::default();
        assert_eq!(
            derive_state(
                &found(Some("eu"), Some(character("A@r", None))),
                true,
                &settings
            ),
            AuthState::Missing {
                reason: MissingReason::FactionNotDetected
            }
        );
        assert_eq!(
            derive_state(
                &found(None, Some(character("A@r", Some("horde")))),
                true,
                &settings
            ),
            AuthState::Missing {
                reason: MissingReason::RegionNotDetected
            }
        );
    }

    #[test]
    fn missing_addon_folder_is_reported_as_such() {
        let state = derive_state(&Detection::default(), false, &AppSettings::default());
        assert_eq!(
            state,
            AuthState::Missing {
                reason: MissingReason::NoAddonFolder
            }
        );
    }

    #[test]
    fn detection_off_uses_only_the_saved_choice() {
        let mut settings = AppSettings {
            detect_from_game: false,
            ..AppSettings::default()
        };
        assert_eq!(
            derive_state(
                &found(Some("eu"), Some(character("A@r", Some("horde")))),
                true,
                &settings
            ),
            AuthState::Missing {
                reason: MissingReason::NoSelection
            }
        );
        settings.manual_selection = Some(selection());
        assert_eq!(
            derive_state(
                &found(Some("eu"), Some(character("A@r", Some("horde")))),
                true,
                &settings
            )
            .name(),
            "manual"
        );
    }

    #[test]
    fn resolve_current_realm_handles_multiple_characters_rulesets_and_regions() {
        let settings = AppSettings {
            realms: vec![
                realm("us", "normal", Some("horde"), true),
                realm("eu", "pvp", Some("alliance"), false),
                realm("eu", "hardcore", None, false),
            ],
            ..AppSettings::default()
        };

        let c_pvp = char_full("PvpChar@r1", Some("horde"), Some("pvp"), 100);
        let c_hc = char_full("HcChar@r2", Some("alliance"), Some("hardcore"), 200);
        let detection = Detection {
            region: Some("eu"),
            character: Some(c_hc.clone()),
            all_characters: vec![c_pvp, c_hc],
            accounts_read: 1,
            failed_accounts: Vec::new(),
            config_found: true,
        };

        let res = resolve_current_realm(&settings, &detection).expect("resolved");
        assert_eq!(res.realm.region, "eu");
        assert_eq!(res.realm.ruleset, "hardcore");
        assert_eq!(res.faction, "alliance");
        assert_eq!(res.faction_source, "realm_character");
        assert_eq!(res.reason, "last_character");

        // Character on unknown ruleset falls back to primary (us/normal).
        let c_unknown = char_full("Mystery@r3", Some("alliance"), None, 300);
        let det_unknown = Detection {
            region: Some("eu"),
            character: Some(c_unknown.clone()),
            all_characters: vec![c_unknown],
            accounts_read: 1,
            failed_accounts: Vec::new(),
            config_found: true,
        };
        let fallback = resolve_current_realm(&settings, &det_unknown).expect("fallback");
        assert_eq!(fallback.realm.region, "us");
        assert_eq!(fallback.realm.ruleset, "normal");
        assert_eq!(fallback.reason, "main_fallback_unknown_ruleset");
        assert_eq!(fallback.faction, "horde");
        assert_eq!(fallback.faction_source, "saved_faction");

        // Character on ruleset not in list falls back to primary.
        let c_rp = char_full("Rp@r4", Some("alliance"), Some("roleplay"), 300);
        let det_rp = found(Some("eu"), Some(c_rp));
        let fallback_list = resolve_current_realm(&settings, &det_rp).expect("fallback");
        assert_eq!(fallback_list.reason, "main_fallback_not_in_list");
    }

    #[test]
    fn resolve_realm_faction_follows_four_step_priority() {
        let mut settings = AppSettings {
            realms: vec![
                realm("eu", "normal", Some("horde"), true),
                realm("eu", "pvp", None, false),
            ],
            ..AppSettings::default()
        };
        let neutral_normal = char_full("Panda@r1", Some("neutral"), Some("normal"), 300);
        let pvp_ally = char_full("Fighter@r2", Some("alliance"), Some("pvp"), 200);
        let det = Detection {
            region: Some("eu"),
            character: Some(neutral_normal.clone()),
            all_characters: vec![neutral_normal, pvp_ally],
            accounts_read: 1,
            failed_accounts: Vec::new(),
            config_found: true,
        };

        // 1. Realm character matches (eu, pvp) -> "alliance" ("realm_character").
        let (f1, s1) = resolve_realm_faction(&settings.realms[1], &settings, &det);
        assert_eq!((f1.as_str(), s1), ("alliance", "realm_character"));

        // 2. Normal char is neutral (ignored), saved_faction on normal is "horde" -> "saved_faction".
        let (f2, s2) = resolve_realm_faction(&settings.realms[0], &settings, &det);
        assert_eq!((f2.as_str(), s2), ("horde", "saved_faction"));

        // 3. Without saved_faction on normal, falls back to region_character ("alliance" from pvp_ally).
        settings.realms[0].faction = None;
        let (f3, s3) = resolve_realm_faction(&settings.realms[0], &settings, &det);
        assert_eq!((f3.as_str(), s3), ("alliance", "region_character"));

        // 4. Different region (us) with no saved_faction -> "alliance" ("default").
        let us_realm = realm("us", "normal", None, false);
        let (f4, s4) = resolve_realm_faction(&us_realm, &settings, &det);
        assert_eq!((f4.as_str(), s4), ("alliance", "default"));
    }

    #[test]
    fn derive_state_ignores_detect_from_game_false_and_never_returns_needs_ruleset_when_realms_set()
    {
        let settings = AppSettings {
            detect_from_game: false,
            manual_selection: Some(selection()),
            realms: vec![realm("eu", "normal", Some("horde"), true)],
            ..AppSettings::default()
        };
        let unknown_rs = char_full("Alpha@r", Some("neutral"), None, 100);
        let state = derive_state(&found(Some("eu"), Some(unknown_rs)), true, &settings);
        assert_eq!(state.name(), "detected");
        assert_eq!(
            state.selection(),
            Some(ManualSelection {
                region: "eu".to_owned(),
                ruleset: "normal".to_owned(),
                faction: "horde".to_owned(),
            })
        );

        let no_char = derive_state(&found(Some("eu"), None), true, &settings);
        assert_eq!(no_char.name(), "manual");
        assert_eq!(
            no_char.selection(),
            Some(ManualSelection {
                region: "eu".to_owned(),
                ruleset: "normal".to_owned(),
                faction: "horde".to_owned(),
            })
        );
    }
}
