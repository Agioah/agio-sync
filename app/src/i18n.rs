//! Texts the Rust side shows (tray menu, notifications, restore results). The strings live in the UI locale files
//! `ui/locales/<lang>.json`, the same files the page reads, and every key exists in both languages.

use agio_sync_core::logging::{Logger, TraceContext};
use serde_json::Value;
use std::sync::OnceLock;

const ES: &str = include_str!("../../ui/locales/es.json");
const EN: &str = include_str!("../../ui/locales/en.json");
pub const DEFAULT_LANGUAGE: &str = "es";

/// Both locale files, parsed once. A file that does not parse keeps its error text.
struct Tables {
    es: Result<Value, String>,
    en: Result<Value, String>,
}

/// A locale file: a JSON object of key and text.
fn parse_locale(raw: &str) -> Result<Value, String> {
    let value: Value = serde_json::from_str(raw).map_err(|e| e.to_string())?;
    if value.is_object() {
        Ok(value)
    } else {
        Err("the locale file is not a JSON object".to_owned())
    }
}

fn tables() -> &'static Tables {
    static TABLES: OnceLock<Tables> = OnceLock::new();
    TABLES.get_or_init(|| Tables {
        es: parse_locale(ES),
        en: parse_locale(EN),
    })
}

/// The table to read for `lang`: its own file when that parses, else the other language's. `None` when neither does.
fn pick<'a>(
    lang: &str,
    es: &'a Result<Value, String>,
    en: &'a Result<Value, String>,
) -> Option<&'a Value> {
    let (first, second) = if lang == "en" { (en, es) } else { (es, en) };
    first.as_ref().ok().or_else(|| second.as_ref().ok())
}

fn table(lang: &str) -> Option<&'static Value> {
    let tables = tables();
    pick(lang, &tables.es, &tables.en)
}

/// Logs each locale file that does not parse (error). The other language is shown in its place. Called once at start.
pub fn check_locales(logger: &Logger) {
    let tables = tables();
    for (lang, parsed, fallback) in [("es", &tables.es, "en"), ("en", &tables.en, "es")] {
        if let Err(err) = parsed {
            logger.error(
                "i18n",
                "locale_invalid",
                &TraceContext::new(),
                0,
                serde_json::json!({ "lang": lang, "fallback": fallback, "error": err }),
            );
        }
    }
}

/// The text for `key` in `lang` (`es` or `en`; anything else is Spanish). A missing key returns the key itself,
/// so a gap shows up on screen instead of disappearing.
pub fn text(lang: &str, key: &str) -> String {
    table(lang)
        .and_then(|table| table.get(key))
        .and_then(Value::as_str)
        .unwrap_or(key)
        .to_owned()
}

/// The text for `key` in `lang`, with each `{name}` placeholder replaced by its value.
pub fn text_with(lang: &str, key: &str, args: &[(&str, &str)]) -> String {
    args.iter().fold(text(lang, key), |acc, (name, value)| {
        acc.replace(&format!("{{{name}}}"), value)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The keys of a locale file, sorted.
    fn keys(lang: &str) -> Vec<String> {
        let tables = tables();
        let parsed = if lang == "en" { &tables.en } else { &tables.es };
        let mut keys: Vec<String> = parsed
            .as_ref()
            .ok()
            .and_then(Value::as_object)
            .map(|map| map.keys().cloned().collect())
            .unwrap_or_default();
        keys.sort();
        keys
    }

    #[test]
    fn spanish_and_english_have_the_same_keys() {
        assert!(!keys("es").is_empty());
        assert_eq!(keys("es"), keys("en"));
    }

    #[test]
    fn every_value_is_filled_in_both_languages() {
        for lang in ["es", "en"] {
            for key in keys(lang) {
                let value = text(lang, &key);
                assert!(!value.trim().is_empty(), "{lang} {key} is empty");
                assert_ne!(value, key, "{lang} {key} falls back to its key");
            }
        }
    }

    #[test]
    fn placeholders_are_replaced_in_both_languages() {
        for lang in ["es", "en"] {
            let value = text_with(lang, "update.available", &[("version", "0.12.2")]);
            assert!(value.contains("0.12.2"), "{lang}: {value}");
            assert!(!value.contains("{version}"), "{lang}: {value}");
        }
    }

    #[test]
    fn a_broken_locale_file_is_replaced_by_the_other_language() {
        let good = parse_locale(r#"{"key": "value"}"#);
        let broken = parse_locale("{");
        let shown = pick("es", &broken, &good)
            .and_then(|table| table.get("key"))
            .and_then(Value::as_str);
        assert_eq!(shown, Some("value"));
        let shown_en = pick("en", &good, &broken)
            .and_then(|table| table.get("key"))
            .and_then(Value::as_str);
        assert_eq!(shown_en, Some("value"));
        assert!(pick("es", &broken, &broken).is_none());
    }

    #[test]
    fn a_locale_file_must_be_a_json_object() {
        assert!(parse_locale("[1, 2]").is_err());
        assert!(parse_locale("{\"a\": \"b\"}").is_ok());
    }

    #[test]
    fn unknown_language_is_spanish_and_unknown_key_is_the_key() {
        assert_eq!(text("fr", "restore.done"), text("es", "restore.done"));
        assert_eq!(text("es", "no.such.key"), "no.such.key");
    }

    #[test]
    fn spanish_is_neutral_without_voseo() {
        for key in keys("es") {
            let value = text("es", &key);
            for forbidden in [" podés", " elegí", " tenés", " querés", " escribí"] {
                assert!(!value.contains(forbidden), "{key} uses voseo: {value}");
            }
        }
    }
}
