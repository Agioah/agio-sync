//! The history bundle of one house: `pricebook_history_<region>_<ruleset>_<faction>.json`.
//!
//! The Vault sync builds one bundle per house on every publish pass, from `POST /v1/exports/history` (the same
//! packed format the app's history pass reads), and the bridge publishes it. The file is rebuilt after every pass so
//! its content follows the server's hourly history; the bridge downloads it when its bytes change. Its `history`
//! field is the server's `HistoryOut` body, merged over every batch of the house.

use crate::api::HistoryOut;
use crate::writer::safe_key;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

pub const HISTORY_BUNDLE_SCHEMA: &str = "agio_vault.pricebook_history_bundle";
pub const HISTORY_BUNDLE_SCHEMA_VERSION: u32 = 1;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct HistoryBundle {
    pub schema: String,
    pub schema_version: u32,
    /// The UTC day the bundle was built, `YYYY-MM-DD`. A bundle of an earlier day is rebuilt.
    pub built_utc_day: String,
    pub history: HistoryOut,
}

/// The file name of one house's bundle. Matches the bridge's manifest entry for the house.
pub fn history_bundle_file_name(region: &str, ruleset: &str, faction: &str) -> String {
    format!(
        "pricebook_history_{}_{}_{}.json",
        safe_key(region),
        safe_key(ruleset),
        safe_key(faction)
    )
}

/// Merges the answers of every batch of one house into one bundle built on `day`. `None` when there is no answer.
/// Points and missing ids are the union of the batches; `as_of_date` is the newest of them.
pub fn merge_bundle(day: &str, answers: &[HistoryOut]) -> Option<HistoryBundle> {
    let first = answers.first()?;
    let mut points: BTreeMap<String, String> = BTreeMap::new();
    let mut missing: Vec<u64> = Vec::new();
    for answer in answers {
        for (id, packed) in &answer.points {
            points.insert(id.clone(), packed.clone());
        }
        missing.extend(answer.missing.iter().copied());
    }
    missing.sort_unstable();
    missing.dedup();
    let as_of_date = answers
        .iter()
        .filter_map(|answer| answer.as_of_date.as_deref())
        .max()
        .map(str::to_owned);
    Some(HistoryBundle {
        schema: HISTORY_BUNDLE_SCHEMA.to_owned(),
        schema_version: HISTORY_BUNDLE_SCHEMA_VERSION,
        built_utc_day: day.to_owned(),
        history: HistoryOut {
            schema_name: first.schema_name.clone(),
            schema_version: first.schema_version,
            series: first.series.clone(),
            as_of_date,
            points,
            missing,
        },
    })
}

/// The bytes of a bundle: compact JSON with a trailing newline. Deterministic: the same bundle gives the same bytes.
pub fn render_bundle(bundle: &HistoryBundle) -> Result<Vec<u8>, serde_json::Error> {
    let mut bytes = serde_json::to_vec(bundle)?;
    bytes.push(b'\n');
    Ok(bytes)
}

/// Parses a bundle file and checks its schema. The error text names the problem, never the content.
pub fn parse_bundle(bytes: &[u8]) -> Result<HistoryBundle, String> {
    let bundle: HistoryBundle =
        serde_json::from_slice(bytes).map_err(|err| format!("invalid history bundle: {err}"))?;
    if bundle.schema != HISTORY_BUNDLE_SCHEMA {
        return Err(format!(
            "unexpected history bundle schema {}",
            bundle.schema
        ));
    }
    if bundle.schema_version != HISTORY_BUNDLE_SCHEMA_VERSION {
        return Err(format!(
            "unsupported history bundle schema_version {}",
            bundle.schema_version
        ));
    }
    Ok(bundle)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api::HistorySeriesOut;

    fn answer(points: &[(&str, &str)], missing: &[u64], as_of: Option<&str>) -> HistoryOut {
        HistoryOut {
            schema_name: "agio_vault.history".to_owned(),
            schema_version: 1,
            series: HistorySeriesOut {
                region: "us".to_owned(),
                ruleset: "normal".to_owned(),
                faction: "horde".to_owned(),
                external_key: "blizzard:2:114".to_owned(),
            },
            as_of_date: as_of.map(str::to_owned),
            points: points
                .iter()
                .map(|(id, packed)| ((*id).to_owned(), (*packed).to_owned()))
                .collect(),
            missing: missing.to_vec(),
        }
    }

    #[test]
    fn file_name_is_region_ruleset_faction() {
        assert_eq!(
            history_bundle_file_name("us", "normal", "horde"),
            "pricebook_history_us_normal_horde.json"
        );
    }

    #[test]
    fn merge_unions_points_and_missing_and_keeps_the_newest_day() {
        let merged = merge_bundle(
            "2026-12-10",
            &[
                answer(&[("2589", "1,2,3,4|5,6,7,8")], &[7], Some("2026-12-08")),
                answer(&[("2590", "|9,9,9,9")], &[7, 8], Some("2026-12-09")),
            ],
        )
        .expect("a bundle");
        assert_eq!(merged.built_utc_day, "2026-12-10");
        assert_eq!(merged.history.points.len(), 2);
        assert_eq!(merged.history.missing, vec![7, 8]);
        assert_eq!(merged.history.as_of_date.as_deref(), Some("2026-12-09"));
        assert_eq!(merged.history.series.external_key, "blizzard:2:114");
    }

    #[test]
    fn merge_of_no_answer_is_none() {
        assert_eq!(merge_bundle("2026-12-10", &[]), None);
    }

    #[test]
    fn a_bundle_round_trips_and_renders_the_same_bytes() {
        let bundle = merge_bundle(
            "2026-12-10",
            &[answer(
                &[("2589", "1,2,3,4|5,6,7,8")],
                &[],
                Some("2026-12-09"),
            )],
        )
        .expect("a bundle");
        let first = render_bundle(&bundle).expect("render");
        let second = render_bundle(&bundle).expect("render again");
        assert_eq!(first, second);
        assert!(first.ends_with(b"\n"));
        let parsed = parse_bundle(&first).expect("parse");
        assert_eq!(parsed, bundle);
    }

    #[test]
    fn a_bundle_of_another_schema_or_version_is_refused() {
        let other = br#"{"schema":"x","schema_version":1,"built_utc_day":"2026-12-10","history":{"schema":"agio_vault.history","schema_version":1,"series":{"region":"us","ruleset":"normal","faction":"horde","external_key":"k"},"as_of_date":null,"points":{},"missing":[]}}"#;
        assert!(parse_bundle(other).is_err());
        assert!(parse_bundle(b"not json").is_err());
    }
}
