//! Texts the Rust side shows (tray menu, notifications, restore results), in the ten languages of the website. The strings
//! live in the UI locale files `ui/locales/<code>.json`, the same files the page reads, and every key exists in every
//! language with the same placeholders.
//!
//! The language choice of the player is stored as `auto` (follow Windows at each start) or as one of the codes of
//! `LANGUAGES`. A choice this build does not know, and a text missing from a file, fall back to English; a file that does
//! not parse is logged once at start. Spanish is the language of the defaults of older settings files only.

use agio_sync_core::logging::{Logger, TraceContext};
use serde::Serialize;
use serde_json::Value;
use std::sync::OnceLock;
use tauri::{AppHandle, Manager};

/// The stored choice that follows the Windows display language at each start.
pub const AUTO: &str = "auto";
/// The language of every fallback: an unknown choice, a missing or broken file, a missing text.
pub const FALLBACK: &str = "en";
/// The `lang` of the page when the fallback is shown.
pub const FALLBACK_TAG: &str = "en";
/// The language of the settings of older files, which had no language key.
pub const DEFAULT_LANGUAGE: &str = "es";

/// One language the app ships: its code (also the locale file name), its BCP 47 tag for `<html lang>` and the formatters,
/// and its name in the language itself (the options list shows the names, not the codes).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct Language {
    pub code: &'static str,
    pub tag: &'static str,
    pub name: &'static str,
}

/// The ten languages, in the order of the options list (after the automatic entry).
pub const LANGUAGES: [Language; 10] = [
    Language {
        code: "es",
        tag: "es",
        name: "Español",
    },
    Language {
        code: "en",
        tag: "en",
        name: "English",
    },
    Language {
        code: "de",
        tag: "de",
        name: "Deutsch",
    },
    Language {
        code: "fr",
        tag: "fr",
        name: "Français",
    },
    Language {
        code: "it",
        tag: "it",
        name: "Italiano",
    },
    Language {
        code: "pt",
        tag: "pt",
        name: "Português",
    },
    Language {
        code: "ru",
        tag: "ru",
        name: "Русский",
    },
    Language {
        code: "ko",
        tag: "ko",
        name: "한국어",
    },
    Language {
        code: "zh-cn",
        tag: "zh-CN",
        name: "简体中文",
    },
    Language {
        code: "zh-tw",
        tag: "zh-TW",
        name: "繁體中文",
    },
];

/// The locale file of `code`, built into the app. `None` for a code the app does not ship.
fn source(code: &str) -> Option<&'static str> {
    Some(match code {
        "es" => include_str!("../../ui/locales/es.json"),
        "en" => include_str!("../../ui/locales/en.json"),
        "de" => include_str!("../../ui/locales/de.json"),
        "fr" => include_str!("../../ui/locales/fr.json"),
        "it" => include_str!("../../ui/locales/it.json"),
        "pt" => include_str!("../../ui/locales/pt.json"),
        "ru" => include_str!("../../ui/locales/ru.json"),
        "ko" => include_str!("../../ui/locales/ko.json"),
        "zh-cn" => include_str!("../../ui/locales/zh-cn.json"),
        "zh-tw" => include_str!("../../ui/locales/zh-tw.json"),
        _ => return None,
    })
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

/// Every locale file, parsed once. A file that does not parse keeps its error text.
fn tables() -> &'static [(&'static str, Result<Value, String>)] {
    static TABLES: OnceLock<Vec<(&'static str, Result<Value, String>)>> = OnceLock::new();
    TABLES.get_or_init(|| {
        LANGUAGES
            .iter()
            .map(|lang| {
                let parsed = source(lang.code)
                    .ok_or_else(|| "no locale file is built in".to_owned())
                    .and_then(parse_locale);
                (lang.code, parsed)
            })
            .collect()
    })
}

/// The tables to read for `code`, in order: its own file, then English. Spanish is read only for Spanish.
fn chain<'a>(
    tables: &'a [(&'static str, Result<Value, String>)],
    code: &str,
) -> impl Iterator<Item = &'a Value> {
    let wanted = [code, FALLBACK];
    let mut seen: Vec<&str> = Vec::new();
    let mut order = Vec::new();
    for name in wanted {
        if seen.contains(&name) {
            continue;
        }
        seen.push(name);
        if let Some((_, parsed)) = tables.iter().find(|(c, _)| *c == name) {
            order.push(parsed);
        }
    }
    order.into_iter().filter_map(|parsed| parsed.as_ref().ok())
}

/// The text for `key` in `code`: its own file, else English. `None` when neither has it.
fn lookup<'a>(
    tables: &'a [(&'static str, Result<Value, String>)],
    code: &str,
    key: &str,
) -> Option<&'a str> {
    chain(tables, code)
        .filter_map(|table| table.get(key).and_then(Value::as_str))
        .find(|value| !value.trim().is_empty())
}

/// Logs each locale file that does not parse (error). The text then comes from English. Called once at start.
pub fn check_locales(logger: &Logger) {
    for (code, parsed) in tables() {
        if let Err(err) = parsed {
            logger.error(
                "i18n",
                "locale_invalid",
                &TraceContext::new(),
                0,
                serde_json::json!({ "lang": code, "fallback": FALLBACK, "error": err }),
            );
        }
    }
}

/// The text for `key` in `code` (one of `LANGUAGES`; any other code reads English). A missing key returns the key itself,
/// so a gap shows up on screen instead of disappearing.
pub fn text(code: &str, key: &str) -> String {
    lookup(tables(), code, key).unwrap_or(key).to_owned()
}

/// The text for `key` in `code`, with each `{name}` placeholder replaced by its value.
pub fn text_with(code: &str, key: &str, args: &[(&str, &str)]) -> String {
    args.iter().fold(text(code, key), |acc, (name, value)| {
        acc.replace(&format!("{{{name}}}"), value)
    })
}

/// The language of a Windows UI language id (a LANGID): the primary language decides, Chinese by its sub-language.
/// Any Portuguese is `pt`; any language the app does not ship is English.
pub fn language_for_lang_id(lang_id: u16) -> &'static str {
    // The primary language is the low 10 bits of a LANGID, the sub-language the high 6 bits.
    const LANG_ENGLISH: u16 = 0x09;
    const LANG_GERMAN: u16 = 0x07;
    const LANG_FRENCH: u16 = 0x0C;
    const LANG_ITALIAN: u16 = 0x10;
    const LANG_KOREAN: u16 = 0x12;
    const LANG_PORTUGUESE: u16 = 0x16;
    const LANG_RUSSIAN: u16 = 0x19;
    const LANG_SPANISH: u16 = 0x0A;
    const LANG_CHINESE: u16 = 0x04;
    // Traditional (Taiwan), Hong Kong SAR, Macao SAR, and the neutral Hant of Windows (script only, LANGID 0x7C04).
    const SUBLANG_TRADITIONAL: u16 = 0x01;
    const SUBLANG_HONGKONG: u16 = 0x03;
    const SUBLANG_MACAU: u16 = 0x05;
    const SUBLANG_HANT_NEUTRAL: u16 = 0x1F;
    let primary = lang_id & 0x3FF;
    let sub = lang_id >> 10;
    match primary {
        LANG_SPANISH => "es",
        LANG_ENGLISH => "en",
        LANG_GERMAN => "de",
        LANG_FRENCH => "fr",
        LANG_ITALIAN => "it",
        LANG_PORTUGUESE => "pt",
        LANG_RUSSIAN => "ru",
        LANG_KOREAN => "ko",
        LANG_CHINESE => match sub {
            SUBLANG_TRADITIONAL | SUBLANG_HONGKONG | SUBLANG_MACAU | SUBLANG_HANT_NEUTRAL => {
                "zh-tw"
            }
            _ => "zh-cn",
        },
        _ => FALLBACK,
    }
}

/// The Windows UI language, read once per start (the automatic choice follows it at the next start).
#[cfg(windows)]
pub fn windows_language() -> &'static str {
    static WINDOWS: OnceLock<&'static str> = OnceLock::new();
    WINDOWS.get_or_init(|| {
        // SAFETY: GetUserDefaultUILanguage takes no arguments and only reads the user profile.
        let lang_id = unsafe { windows_sys::Win32::Globalization::GetUserDefaultUILanguage() };
        language_for_lang_id(lang_id)
    })
}

#[cfg(not(windows))]
pub fn windows_language() -> &'static str {
    FALLBACK
}

/// The code a stored choice means: `auto` is the Windows language, a shipped code is itself, and anything else is `None`.
pub fn resolve(setting: &str, windows: &str) -> Option<&'static str> {
    if setting == AUTO {
        return LANGUAGES
            .iter()
            .find(|lang| lang.code == windows)
            .map(|lang| lang.code);
    }
    LANGUAGES
        .iter()
        .find(|lang| lang.code == setting)
        .map(|lang| lang.code)
}

/// The language the app shows for a stored choice. An unknown choice is English and is logged.
pub fn language_of(app: &AppHandle, setting: &str) -> &'static str {
    match resolve(setting, windows_language()) {
        Some(code) => code,
        None => {
            app.state::<crate::AppState>().logger.error(
                "i18n",
                "language_unknown",
                &TraceContext::new(),
                0,
                serde_json::json!({ "setting": setting, "fallback": FALLBACK }),
            );
            FALLBACK
        }
    }
}

/// The `Language` of a code the app ships.
pub fn language(code: &str) -> Option<Language> {
    LANGUAGES.iter().copied().find(|lang| lang.code == code)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The keys of a locale file, sorted.
    fn keys(code: &str) -> Vec<String> {
        let mut keys: Vec<String> = tables()
            .iter()
            .find(|(c, _)| *c == code)
            .and_then(|(_, parsed)| parsed.as_ref().ok())
            .and_then(Value::as_object)
            .map(|map| map.keys().cloned().collect())
            .unwrap_or_default();
        keys.sort();
        keys
    }

    /// The `{name}` placeholders of a text, sorted.
    fn placeholders(text: &str) -> Vec<String> {
        let mut found: Vec<String> = Vec::new();
        let mut rest = text;
        while let Some(start) = rest.find('{') {
            let Some(end) = rest[start..].find('}') else {
                break;
            };
            found.push(rest[start..start + end + 1].to_owned());
            rest = &rest[start + end + 1..];
        }
        found.sort();
        found
    }

    #[test]
    fn the_ten_languages_are_distinct_and_each_has_a_file_and_a_name() {
        let mut codes: Vec<&str> = LANGUAGES.iter().map(|lang| lang.code).collect();
        codes.sort_unstable();
        codes.dedup();
        assert_eq!(codes.len(), 10);
        for lang in LANGUAGES {
            assert!(source(lang.code).is_some(), "{} has no file", lang.code);
            assert!(!lang.name.trim().is_empty(), "{} has no name", lang.code);
            assert!(!lang.tag.trim().is_empty(), "{} has no tag", lang.code);
        }
    }

    #[test]
    fn every_language_has_the_keys_of_spanish() {
        assert!(!keys("es").is_empty());
        for lang in LANGUAGES {
            let parsed = tables()
                .iter()
                .find(|(c, _)| *c == lang.code)
                .map(|(_, p)| p);
            assert!(
                parsed.is_some_and(Result::is_ok),
                "{} does not parse",
                lang.code
            );
            assert_eq!(keys(lang.code), keys("es"), "{} keys differ", lang.code);
        }
    }

    #[test]
    fn every_value_is_filled_in_every_language() {
        for lang in LANGUAGES {
            for key in keys(lang.code) {
                let value = text(lang.code, &key);
                assert!(!value.trim().is_empty(), "{} {key} is empty", lang.code);
                assert_ne!(value, key, "{} {key} falls back to its key", lang.code);
            }
        }
    }

    #[test]
    fn every_language_keeps_the_placeholders_of_spanish() {
        for lang in LANGUAGES {
            for key in keys("es") {
                let expected = placeholders(&text("es", &key));
                let value = text(lang.code, &key);
                assert_eq!(
                    placeholders(&value),
                    expected,
                    "{} {key} placeholders differ: {value}",
                    lang.code
                );
            }
        }
    }

    #[test]
    fn placeholders_are_replaced_in_every_language() {
        for lang in LANGUAGES {
            let value = text_with(lang.code, "update.available", &[("version", "0.12.2")]);
            assert!(value.contains("0.12.2"), "{}: {value}", lang.code);
            assert!(!value.contains("{version}"), "{}: {value}", lang.code);
        }
    }

    #[test]
    fn the_windows_language_maps_to_one_of_the_ten() {
        let cases: [(u16, &str); 19] = [
            (0x0C0A, "es"),    // es-ES
            (0x080A, "es"),    // es-MX
            (0x0409, "en"),    // en-US
            (0x0809, "en"),    // en-GB
            (0x0407, "de"),    // de-DE
            (0x040C, "fr"),    // fr-FR
            (0x0C0C, "fr"),    // fr-CA
            (0x0410, "it"),    // it-IT
            (0x0416, "pt"),    // pt-BR
            (0x0816, "pt"),    // pt-PT
            (0x0419, "ru"),    // ru-RU
            (0x0412, "ko"),    // ko-KR
            (0x0804, "zh-cn"), // zh-CN
            (0x1004, "zh-cn"), // zh-SG
            (0x0004, "zh-cn"), // zh-Hans (neutral)
            (0x0404, "zh-tw"), // zh-TW
            (0x0C04, "zh-tw"), // zh-HK
            (0x1404, "zh-tw"), // zh-MO
            (0x7C04, "zh-tw"), // zh-Hant (neutral)
        ];
        for (lang_id, code) in cases {
            assert_eq!(language_for_lang_id(lang_id), code, "LANGID {lang_id:#06x}");
        }
    }

    #[test]
    fn a_language_the_app_does_not_ship_is_english() {
        for lang_id in [0x0411u16, 0x0401, 0x0C01, 0x0000] {
            assert_eq!(language_for_lang_id(lang_id), "en", "LANGID {lang_id:#06x}");
        }
    }

    #[test]
    fn auto_follows_windows_and_a_chosen_code_is_itself() {
        assert_eq!(resolve(AUTO, "de"), Some("de"));
        assert_eq!(resolve("ru", "de"), Some("ru"));
        assert_eq!(resolve("zh-tw", "en"), Some("zh-tw"));
    }

    #[test]
    fn an_unknown_choice_resolves_to_nothing_and_reads_english() {
        assert_eq!(resolve("xx", "de"), None);
        assert_eq!(resolve("", "de"), None);
        assert_eq!(text("xx", "restore.done"), text(FALLBACK, "restore.done"));
    }

    #[test]
    fn a_missing_text_falls_back_to_english_and_an_unknown_key_is_the_key() {
        let key = "restore.done";
        assert_eq!(text("zh-cn", "no.such.key"), "no.such.key");
        assert_eq!(lookup(tables(), "zh-cn", key), lookup(tables(), "en", key));
    }

    #[test]
    fn a_broken_or_missing_table_is_read_from_english() {
        let good = parse_locale(r#"{"key": "english", "only": "x"}"#);
        let broken = parse_locale("{");
        let tables = [
            ("en", good.clone()),
            ("de", broken.clone()),
            ("fr", Err("no file".to_owned())),
        ];
        assert_eq!(lookup(&tables, "de", "key"), Some("english"));
        assert_eq!(lookup(&tables, "fr", "key"), Some("english"));
        assert_eq!(lookup(&tables, "ko", "key"), Some("english"));
        assert_eq!(lookup(&tables, "en", "missing"), None);
    }

    #[test]
    fn spanish_reads_its_own_table_before_english() {
        let spanish = parse_locale(r#"{"key": "español"}"#);
        let english = parse_locale(r#"{"key": "english", "other": "english only"}"#);
        let tables = [("es", spanish), ("en", english)];
        assert_eq!(lookup(&tables, "es", "key"), Some("español"));
        assert_eq!(lookup(&tables, "es", "other"), Some("english only"));
    }

    #[test]
    fn a_locale_file_must_be_a_json_object() {
        assert!(parse_locale("[1, 2]").is_err());
        assert!(parse_locale("{\"a\": \"b\"}").is_ok());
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
