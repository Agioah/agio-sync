//! The auction-house state of the main window, derived from detection and the saved choices.
//! `detected` when a Agio character and its ruleset are known; `needs-ruleset` when the character is known
//! but its ruleset is not; `missing` when no usable character exists and nothing was chosen by hand; `manual`
//! when the player chose the house. Detection wins as soon as a character appears.

use crate::detect::{CharRecord, Detection};
use crate::settings::{AppSettings, ManualSelection};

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

fn manual_or(settings: &AppSettings, reason: MissingReason) -> AuthState {
    match &settings.manual_selection {
        Some(selection) => AuthState::Manual(selection.clone()),
        None => AuthState::Missing { reason },
    }
}

/// Derives the state. `addon_found` is false when no addon folder was found, so nothing was detected.
pub fn derive_state(detection: &Detection, addon_found: bool, settings: &AppSettings) -> AuthState {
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
            seen: 100,
        }
    }

    fn found(region: Option<&'static str>, record: Option<CharRecord>) -> Detection {
        Detection {
            region,
            character: record,
            accounts_read: 1,
            failed_accounts: Vec::new(),
            config_found: true,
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
}
