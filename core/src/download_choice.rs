//! What the player chose in the addon for Agio Sync to download. The addon writes it into its SavedVariables file as
//! `AgioDB.priceDownload` (version 1). The app reads it (`app/src/price_download.rs`) and applies it:
//! the range and the items to `pricebook_history.lua`, the houses to the addon's `pricebook_houses.lua`. These are the
//! values, their defaults (used when the addon has no choice) and the merge across accounts.

/// How far back the price history goes (`historyRange`). The order is the reach: a larger value goes further back, so
/// the widest choice of several accounts is the largest one.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum HistoryRange {
    NoHistory,
    Day1,
    Days7,
    Days14,
    Days30,
    Days60,
    Days90,
}

impl HistoryRange {
    /// The range of a player who chose nothing.
    pub const DEFAULT: Self = Self::Days30;

    /// The contract value of a range, or `None` for any other text (the match is exact).
    pub fn from_code(code: &str) -> Option<Self> {
        match code {
            "none" => Some(Self::NoHistory),
            "1D" => Some(Self::Day1),
            "7D" => Some(Self::Days7),
            "14D" => Some(Self::Days14),
            "30D" => Some(Self::Days30),
            "60D" => Some(Self::Days60),
            "90D" => Some(Self::Days90),
            _ => None,
        }
    }

    pub fn code(self) -> &'static str {
        match self {
            Self::NoHistory => "none",
            Self::Day1 => "1D",
            Self::Days7 => "7D",
            Self::Days14 => "14D",
            Self::Days30 => "30D",
            Self::Days60 => "60D",
            Self::Days90 => "90D",
        }
    }

    /// The UTC days of the daily part that are kept, today included. Zero for `none` and `1D`, which have no daily part.
    pub fn daily_days(self) -> i64 {
        match self {
            Self::NoHistory | Self::Day1 => 0,
            Self::Days7 => 7,
            Self::Days14 => 14,
            Self::Days30 => 30,
            Self::Days60 => 60,
            Self::Days90 => 90,
        }
    }
}

/// Which items get their history: the ones Agio asks for, or every item of the pricebook (`historyItems`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum HistoryItems {
    Own,
    All,
}

impl HistoryItems {
    pub const DEFAULT: Self = Self::Own;

    pub fn from_code(code: &str) -> Option<Self> {
        match code {
            "own" => Some(Self::Own),
            "all" => Some(Self::All),
            _ => None,
        }
    }

    pub fn code(self) -> &'static str {
        match self {
            Self::Own => "own",
            Self::All => "all",
        }
    }
}

/// The other houses the addon shows: Blackwater (`neutral`) and the other faction's house (`other`). The active house
/// is always shown and is not part of this choice.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HouseChoice {
    pub neutral: bool,
    pub other: bool,
}

impl HouseChoice {
    /// Every house: what the CLI and the cached whole file have.
    pub const ALL: Self = Self {
        neutral: true,
        other: true,
    };
}

impl Default for HouseChoice {
    fn default() -> Self {
        Self {
            neutral: true,
            other: false,
        }
    }
}

/// Whether the addon shows the house of `faction` (`horde`, `alliance` or `neutral`). The active house is always shown.
/// `other` covers the horde and alliance houses that are not the active one. A faction this module does not know is shown.
pub fn house_shown(faction: &str, active_faction: Option<&str>, houses: HouseChoice) -> bool {
    if active_faction == Some(faction) {
        return true;
    }
    match faction {
        "neutral" => houses.neutral,
        "horde" | "alliance" => houses.other,
        _ => true,
    }
}

/// The whole choice of a pass, as the addon wrote it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DownloadChoice {
    pub range: HistoryRange,
    pub items: HistoryItems,
    pub houses: HouseChoice,
}

impl Default for DownloadChoice {
    fn default() -> Self {
        Self {
            range: HistoryRange::DEFAULT,
            items: HistoryItems::DEFAULT,
            houses: HouseChoice::default(),
        }
    }
}

/// The widest choice of several accounts: the longest range, `all` over `own`, and each house on if any account has it
/// on. No account gives the default choice.
pub fn merge(choices: &[DownloadChoice]) -> DownloadChoice {
    choices
        .iter()
        .copied()
        .reduce(|a, b| DownloadChoice {
            range: a.range.max(b.range),
            items: a.items.max(b.items),
            houses: HouseChoice {
                neutral: a.houses.neutral || b.houses.neutral,
                other: a.houses.other || b.houses.other,
            },
        })
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_are_thirty_days_own_items_blackwater_and_no_other_faction() {
        let choice = DownloadChoice::default();
        assert_eq!(choice.range, HistoryRange::Days30);
        assert_eq!(choice.items, HistoryItems::Own);
        assert_eq!(
            choice.houses,
            HouseChoice {
                neutral: true,
                other: false
            }
        );
    }

    #[test]
    fn range_and_items_codes_are_exact() {
        for code in ["none", "1D", "7D", "14D", "30D", "60D", "90D"] {
            let range = HistoryRange::from_code(code).expect("known range");
            assert_eq!(range.code(), code);
        }
        for bad in ["", "1d", "30", "1A", "365D", " 30D"] {
            assert_eq!(HistoryRange::from_code(bad), None, "{bad:?} is not a range");
        }
        assert_eq!(HistoryItems::from_code("own"), Some(HistoryItems::Own));
        assert_eq!(HistoryItems::from_code("all"), Some(HistoryItems::All));
        assert_eq!(HistoryItems::from_code("ALL"), None);
    }

    #[test]
    fn daily_days_keep_the_range_and_one_day_and_none_have_no_daily_part() {
        assert_eq!(HistoryRange::NoHistory.daily_days(), 0);
        assert_eq!(HistoryRange::Day1.daily_days(), 0);
        assert_eq!(HistoryRange::Days7.daily_days(), 7);
        assert_eq!(HistoryRange::Days90.daily_days(), 90);
    }

    #[test]
    fn the_ranges_are_ordered_by_reach() {
        assert!(HistoryRange::NoHistory < HistoryRange::Day1);
        assert!(HistoryRange::Days7 < HistoryRange::Days14);
        assert!(HistoryRange::Days60 < HistoryRange::Days90);
    }

    #[test]
    fn merge_takes_the_widest_choice_of_each_field() {
        let one = DownloadChoice {
            range: HistoryRange::Days7,
            items: HistoryItems::All,
            houses: HouseChoice {
                neutral: false,
                other: true,
            },
        };
        let two = DownloadChoice {
            range: HistoryRange::Days60,
            items: HistoryItems::Own,
            houses: HouseChoice {
                neutral: true,
                other: false,
            },
        };
        let merged = merge(&[one, two]);
        assert_eq!(merged.range, HistoryRange::Days60, "the longest range");
        assert_eq!(merged.items, HistoryItems::All, "all over own");
        assert_eq!(
            merged.houses,
            HouseChoice {
                neutral: true,
                other: true
            },
            "each house on if any account has it on"
        );
    }

    #[test]
    fn merge_of_no_account_is_the_default() {
        assert_eq!(merge(&[]), DownloadChoice::default());
    }

    #[test]
    fn the_active_house_is_always_shown_and_the_others_follow_the_choice() {
        let none = HouseChoice {
            neutral: false,
            other: false,
        };
        assert!(house_shown("alliance", Some("alliance"), none));
        assert!(!house_shown("neutral", Some("alliance"), none));
        assert!(!house_shown("horde", Some("alliance"), none));
        assert!(house_shown(
            "neutral",
            Some("alliance"),
            HouseChoice::default()
        ));
        assert!(
            !house_shown("horde", Some("alliance"), HouseChoice::default()),
            "the other faction is off by default"
        );
        assert!(house_shown("horde", Some("alliance"), HouseChoice::ALL));
    }

    #[test]
    fn without_an_active_house_both_factions_follow_the_other_switch() {
        let off = HouseChoice {
            neutral: true,
            other: false,
        };
        assert!(!house_shown("horde", None, off));
        assert!(!house_shown("alliance", None, off));
        assert!(house_shown("neutral", None, off));
    }
}
