//! The compact form of the price files: the vectors shared with the addon, invented data as large as a real install, and
//! the files on disk while the addon starts, keeps or stops declaring the format. All the data is invented.

mod common;

use agio_sync_core::api::PricebookClient;
use agio_sync_core::bridge::{sha256_hex, BridgeClient};
use agio_sync_core::compact::{
    compact_row_count, compact_text, expand_text, has_compact_table, pack_history, pack_rows,
    unpack_history, TableKind, Unfit,
};
use agio_sync_core::config::{ScheduleMode, SecretToken, SyncTarget};
use agio_sync_core::download_choice::{HistoryRange, HouseChoice};
use agio_sync_core::layout::{AddonFile, OutputLayout, PriceForm};
use agio_sync_core::logging::{Logger, TraceContext};
use agio_sync_core::price_files::{convert_installed_files, write_price_file};
use agio_sync_core::realms::{
    place_realm_from_cache, realm_active_cache_path, realm_houses_cache_path, RealmSpec,
};
use agio_sync_core::sync::sync_pass_scheduled;
use agio_sync_core::writer::{
    active_text_has_data, houses_text_has_data, render_history_lua, write_history_lua,
    HistoryPolicy, HistorySeries,
};
use common::{spawn_raw_stub, RawCanned};
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::fs;
use std::io;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime};

const VECTORS: &str = include_str!("fixtures/compact_format.json");
const COLUMNS: [&str; 8] = [
    "lowest",
    "typical",
    "longTerm",
    "salesPerDay",
    "listings",
    "asOfDay",
    "recent",
    "asOfHour",
];

// ---------------------------------------------------------------------------
// Vectors
// ---------------------------------------------------------------------------

fn vectors(kind: &str) -> Vec<Value> {
    let all: Value = serde_json::from_str(VECTORS).expect("vectors");
    all[kind].as_array().expect("cases").clone()
}

/// The rows of a vector as text rows. A vector may give a row as a list: `null` is an empty field.
fn vector_rows(case: &Value) -> Vec<(String, String)> {
    let rows = case["rows"].as_object().expect("rows");
    rows.iter()
        .map(|(key, row)| {
            let text = match row {
                Value::Array(fields) => fields
                    .iter()
                    .map(|field| match field {
                        Value::Null => String::new(),
                        other => other.to_string(),
                    })
                    .collect::<Vec<_>>()
                    .join(","),
                other => other.as_str().expect("text row").to_owned(),
            };
            (key.clone(), text)
        })
        .collect()
}

fn borrowed(rows: &[(String, String)]) -> Vec<(&str, &str)> {
    rows.iter()
        .map(|(key, text)| (key.as_str(), text.as_str()))
        .collect()
}

/// A row as numbers, for a comparison of values and not of text.
fn numbers(text: &str, columns: usize) -> Vec<Option<f64>> {
    let mut fields: Vec<Option<f64>> = text
        .split(',')
        .map(|field| (!field.is_empty()).then(|| field.parse().expect("number")))
        .collect();
    fields.resize(columns, None);
    fields
}

fn assert_same_rows(raw: &[(String, String)], read: &[(String, String)], columns: usize) {
    assert_eq!(raw.len(), read.len());
    let read: BTreeMap<&str, &str> = borrowed(read).into_iter().collect();
    for (key, text) in raw {
        let got = read.get(key.as_str()).unwrap_or_else(|| panic!("{key}"));
        assert_eq!(numbers(got, columns), numbers(text, columns), "row {key}");
    }
}

#[test]
fn the_price_vectors_give_the_same_bytes_and_read_back_the_same() {
    let cases = vectors("prices");
    assert!(cases.len() > 20);
    for case in cases {
        let name = case["name"].as_str().expect("name");
        let columns = case["columns"].as_array().expect("columns").len();
        let rows = vector_rows(&case);
        let packed = pack_rows(&borrowed(&rows), columns);
        let expected = &case["expected"];
        if expected.is_null() {
            assert!(packed.is_err(), "{name} must not fit");
            continue;
        }
        let packed = packed.unwrap_or_else(|reason| panic!("{name}: {reason:?}"));
        assert_eq!(json!(packed.count), expected["count"], "{name}");
        assert_eq!(json!(packed.columns), expected["columns"], "{name}");
        for (section, want) in [(&packed.base, "base"), (&packed.variants, "variants")] {
            assert_eq!(json!(section.first), expected[want]["first"], "{name}");
            assert_eq!(json!(section.blocks), expected[want]["blocks"], "{name}");
        }
        assert_same_rows(&rows, &packed.unpack().expect(name), columns);
    }
}

/// The points of a present history text as the addon reads them.
fn addon_points(text: &str) -> Vec<Vec<(i64, [Option<i64>; 3])>> {
    text.splitn(2, '|')
        .map(|list| {
            let mut points: Vec<(i64, [Option<i64>; 3])> = list
                .split(';')
                .filter_map(|point| {
                    let fields: Vec<&str> = point.split(',').collect();
                    let [key, lowest, typical, listings] = fields[..] else {
                        return None;
                    };
                    let price = |text: &str| text.parse::<i64>().ok().filter(|value| *value > 0);
                    let values = [price(lowest), price(typical), listings.parse().ok()];
                    let any = values.iter().any(Option::is_some);
                    Some((key.parse().ok()?, values)).filter(|_| any)
                })
                .collect();
            points.sort_by_key(|point| point.0);
            points
        })
        .collect()
}

#[test]
fn the_history_vectors_give_the_same_bytes_and_read_back_the_same() {
    let cases = vectors("history");
    assert!(cases.len() > 8);
    for case in cases {
        let name = case["name"].as_str().expect("name");
        for (id, text) in case["items"].as_object().expect("items") {
            let text = text.as_str().expect("text");
            let packed = pack_history(text);
            if case["expected"].is_null() {
                assert_eq!(packed, Err(Unfit::Value), "{name}");
                continue;
            }
            let packed = packed.unwrap_or_else(|reason| panic!("{name}: {reason:?}"));
            assert_eq!(json!(packed), case["expected"]["points"][id], "{name}");
            if text.contains('|') {
                let read = unpack_history(&packed).expect(name);
                assert_eq!(addon_points(&read), addon_points(text), "{name}");
            }
        }
    }
}

#[test]
fn a_key_twice_or_a_word_does_not_fit() {
    assert_eq!(
        pack_rows(&[("5", "1"), ("5", "2")], 1),
        Err(Unfit::DuplicateKey)
    );
    assert_eq!(pack_history("|7,1,1,1;7,2,2,2"), Err(Unfit::DuplicateKey));
    for bad in ["05", "+5", "5:", "5:07", "5:-0", "5:1:2", "", " 5"] {
        assert_eq!(pack_rows(&[(bad, "1")], 1), Err(Unfit::Key), "{bad}");
    }
    for bad in ["nan", "inf", "0x10", " 1", "1.", ".5", "1e", "1e400", "--1"] {
        assert_eq!(pack_rows(&[("5", bad)], 1), Err(Unfit::Value), "{bad}");
    }
    assert_eq!(pack_history("|7,x,1,1"), Err(Unfit::Value));
    // The way the present files write a very small and a very large number.
    let rows = pack_rows(&[("5", "1e-6"), ("6", "0.0"), ("7", "1.5e3")], 1).expect("fits");
    let read = rows.unpack().expect("reads");
    assert_eq!(read[0].1, "0.000001");
    assert_eq!(read[1].1, "0");
    assert_eq!(read[2].1, "1500");
}

#[test]
fn the_example_files_of_the_addon_are_read_and_written_the_same() {
    let files = [
        (
            include_str!("fixtures/compact/pricebook_active.lua"),
            TableKind::Prices,
            5,
        ),
        (
            include_str!("fixtures/compact/pricebook_houses.lua"),
            TableKind::Prices,
            2,
        ),
        (
            include_str!("fixtures/compact/pricebook_realm_1.lua"),
            TableKind::Prices,
            3,
        ),
        (
            include_str!("fixtures/compact/pricebook_history.lua"),
            TableKind::History,
            1,
        ),
    ];
    for (text, kind, rows) in files {
        assert_eq!(compact_row_count(text, kind), Ok(rows), "{text}");
        let raw = expand_text(text, kind).expect("reads");
        assert!(!has_compact_table(&raw));
        let again = compact_text(&raw, kind);
        assert!(again.left_raw.is_empty());
        assert_eq!(again.text, text);
    }
    let active = expand_text(files[0].0, TableKind::Prices).expect("reads");
    assert!(active.contains("    packed = true,\n    columns = {"));
    assert!(active.contains("      [765] = \"12345,13000,12000,0.5,7,20818,12400,499650\",\n"));
    assert!(active.contains("      [\"10057:1204\"] = \"4100,4300,,,1,20817,,499630\",\n"));
}

// ---------------------------------------------------------------------------
// Invented data
// ---------------------------------------------------------------------------

struct Random(u64);

impl Random {
    fn below(&mut self, limit: u64) -> u64 {
        self.0 = (self.0 * 48_271) % 2_147_483_647;
        self.0 % limit
    }
}

/// Rows like those of a house: some items, and many variants of a part of them, with prices near those of their item.
fn sample_rows(seed: u64, items: u64, variants: u64) -> Vec<(String, String)> {
    let mut random = Random(seed);
    let mut rows = BTreeMap::new();
    let row = |random: &mut Random, price: u64| {
        let price = price * (80 + random.below(41)) / 100 + 1;
        let recent = match random.below(12) {
            0 => String::new(),
            _ => (price + random.below(price / 9 + 2)).to_string(),
        };
        format!(
            "{price},{},{},{}.{},{},{},{recent},{}",
            price + random.below(price / 4 + 2),
            price + random.below(price / 3 + 2),
            random.below(3),
            random.below(100),
            1 + random.below(9),
            20_818 - random.below(12) / 11,
            499_650 - random.below(4),
        )
    };
    for index in 0..items {
        let price = 1 + random.below(10) * random.below(50_000);
        let id = 25 + index * 29 + random.below(29);
        rows.insert(id.to_string(), row(&mut random, price));
    }
    let mut item = 0;
    while rows.len() < (items + variants) as usize {
        item += 1;
        let price = 1 + random.below(10) * random.below(50_000);
        for _ in 0..random.below(200) {
            if rows.len() < (items + variants) as usize {
                let suffix = random.below(2_200) as i64 - 60;
                rows.insert(
                    format!("{}:{suffix}", 7_000 + item * 31),
                    row(&mut random, price),
                );
            }
        }
    }
    // The order of the present files: the items by id, then the variants by text.
    let (mut sorted, variants): (Vec<_>, Vec<_>) =
        rows.into_iter().partition(|(key, _)| !key.contains(':'));
    sorted.sort_by_key(|(key, _)| key.parse::<u64>().expect("id"));
    sorted.extend(variants);
    sorted
}

fn rows_lua(rows: &[(String, String)], indent: &str) -> String {
    let mut out = String::new();
    for (key, text) in rows {
        let _ = if key.contains(':') {
            writeln!(out, "{indent}[\"{key}\"] = \"{text}\",")
        } else {
            writeln!(out, "{indent}[{key}] = \"{text}\",")
        };
    }
    out
}

fn columns_line() -> String {
    format!("columns = {{ \"{}\" }},", COLUMNS.join("\", \""))
}

fn active_lua(region: &str, ruleset: &str, faction: &str, rows: &[(String, String)]) -> String {
    format!(
        "-- Generated by agio-sync. Deterministic export; do not edit manually.\nlocal _, ns = ...\nlocal book = {{\n  schema = \"agio_vault.pricebook\",\n  schema_version = 2,\n  as_of_date = \"2026-12-31\",\n  no_value = 0,\n  series = {{\n    region = \"{region}\",\n    ruleset = \"{ruleset}\",\n    faction = \"{faction}\",\n    external_key = \"blizzard:2:114\",\n    label = nil,\n  }},\n  items = {{\n    packed = true,\n    {}\n    data = {{\n{}    }},\n  }},\n}}\nif type(ns) == \"table\" then\n  ns.PricebookData = book\nend\nreturn book\n",
        columns_line(),
        rows_lua(rows, "      ")
    )
}

fn houses_lua(region: &str, ruleset: &str, houses: &[(&str, Vec<(String, String)>)]) -> String {
    let mut out = format!(
        "-- Generated by agio-sync. Deterministic export; do not edit manually.\nlocal _, ns = ...\nlocal book = {{\n  schema = \"agio_vault.pricebook_houses\",\n  schema_version = 1,\n  region = \"{region}\",\n  ruleset = \"{ruleset}\",\n  houses = {{\n"
    );
    for (faction, rows) in houses {
        let _ = write!(
            out,
            "    {faction} = {{\n      as_of_date = \"2026-12-31\",\n      external_key = \"blizzard:2:114\",\n      label = nil,\n      packed = true,\n      {}\n      data = {{\n{}      }},\n    }},\n",
            columns_line(),
            rows_lua(rows, "        ")
        );
    }
    // The last line is the one that the realm slots replace.
    out.push_str("  },\n}\nns.PricebookHouses = book\n");
    out
}

fn sample_history(seed: u64, items: u64, hours: u64, days: u64) -> BTreeMap<u64, String> {
    let mut random = Random(seed);
    (0..items)
        .map(|index| {
            let mut price = 100 + random.below(2_000_000);
            let lists: Vec<String> = [(499_650 - hours, hours), (20_818 - days, days)]
                .iter()
                .map(|(first, count)| {
                    (0..*count)
                        .map(|step| {
                            price = price * (95 + random.below(11)) / 100 + 1;
                            let typical = match random.below(9) {
                                0 => String::new(),
                                _ => (price + random.below(500)).to_string(),
                            };
                            format!("{},{price},{typical},{}", first + step, random.below(300))
                        })
                        .collect::<Vec<_>>()
                        .join(";")
                })
                .collect();
            (25 + index * 29, lists.join("|"))
        })
        .collect()
}

fn history_lua(items: &BTreeMap<u64, String>) -> String {
    let series = HistorySeries {
        region: "us",
        ruleset: "normal",
        faction: "horde",
    };
    render_history_lua(Some(series), Some("2026-12-31"), true, items)
}

/// The rows of a raw file, read line by line.
fn read_rows(text: &str) -> Vec<(String, String)> {
    text.lines()
        .filter_map(|line| line.trim().strip_prefix('[')?.split_once("] = \""))
        .map(|(key, value)| {
            (
                key.trim_matches('"').to_owned(),
                value.trim_end_matches("\",").to_owned(),
            )
        })
        .collect()
}

/// As many rows and points as a real install has. The test also prints the sizes and the times, and writes the files to
/// the folder of `AGIO_SYNC_COMPACT_SAMPLES` when it is set, to load them with the Lua reader of the addon.
#[test]
fn every_row_and_point_of_a_whole_install_reads_back_the_same() {
    let own = sample_rows(7, 7_918, 49_736);
    let houses = [
        ("alliance", sample_rows(11, 7_500, 45_000)),
        ("neutral", sample_rows(13, 7_000, 43_786)),
    ];
    let history = sample_history(17, 7_918, 30, 30);
    let files = [
        (
            "pricebook_active.lua",
            TableKind::Prices,
            active_lua("us", "normal", "horde", &own),
        ),
        (
            "pricebook_houses.lua",
            TableKind::Prices,
            houses_lua("us", "normal", &houses),
        ),
        (
            "pricebook_history.lua",
            TableKind::History,
            history_lua(&history),
        ),
    ];
    let samples = std::env::var_os("AGIO_SYNC_COMPACT_SAMPLES").map(PathBuf::from);
    for (name, kind, raw) in &files {
        let started = Instant::now();
        let compacted = compact_text(raw, *kind);
        let packing = started.elapsed();
        assert!(compacted.left_raw.is_empty(), "{:?}", compacted.left_raw);
        assert_eq!(compact_text(raw, *kind).text, compacted.text, "same bytes");
        let started = Instant::now();
        let read = expand_text(&compacted.text, *kind).expect("reads");
        println!(
            "{name}: {} -> {} bytes, packed in {packing:?}, read in {:?}",
            raw.len(),
            compacted.text.len(),
            started.elapsed()
        );
        if let Some(dir) = &samples {
            fs::create_dir_all(dir.join("raw")).expect("samples");
            fs::create_dir_all(dir.join("compact")).expect("samples");
            fs::write(dir.join("raw").join(name), raw).expect("raw sample");
            fs::write(dir.join("compact").join(name), &compacted.text).expect("compact sample");
        }
        let (raw_rows, rows) = (read_rows(raw), read_rows(&read));
        assert_eq!(raw_rows.len(), rows.len());
        match kind {
            TableKind::Prices => {
                assert!(compacted.text.len() * 3 < raw.len(), "{name} is not small");
                for (want, got) in raw_rows.iter().zip(&rows) {
                    assert_eq!(want.0, got.0, "the same keys in the same order");
                    assert_eq!(numbers(&want.1, 8), numbers(&got.1, 8), "{}", want.0);
                }
            }
            TableKind::History => assert_eq!(raw_rows, rows, "the same text"),
        }
    }
}

// ---------------------------------------------------------------------------
// Files on disk
// ---------------------------------------------------------------------------

#[derive(Clone, Default)]
struct Logs(Arc<Mutex<Vec<u8>>>);

impl io::Write for Logs {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.0.lock().expect("logs").extend_from_slice(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl Logs {
    fn text(&self) -> String {
        String::from_utf8(self.0.lock().expect("logs").clone()).expect("utf8")
    }
}

/// A split install in a temporary folder, with its caches.
struct Install {
    root: PathBuf,
    logs: Logs,
    trace: TraceContext,
}

impl Install {
    fn new(label: &str, split: bool) -> Self {
        let root = std::env::temp_dir().join(format!(
            "agio-compact-{label}-{}-{:08x}",
            std::process::id(),
            rand::random::<u32>()
        ));
        let install = Self {
            root,
            logs: Logs::default(),
            trace: TraceContext::new(),
        };
        fs::create_dir_all(install.agio()).expect("addon");
        fs::create_dir_all(install.cache()).expect("cache");
        if split {
            for (folder, toc) in [
                ("Agio_Prices", "Agio_Prices.toc"),
                ("Agio_Realms", "Agio_Realms.toc"),
            ] {
                let folder = install.root.join("AddOns").join(folder);
                fs::create_dir_all(&folder).expect("addon");
                fs::write(folder.join(toc), "").expect("toc");
            }
        }
        install.declare(None);
        install
    }

    fn agio(&self) -> PathBuf {
        self.root.join("AddOns").join("Agio")
    }

    fn cache(&self) -> PathBuf {
        self.root.join("cache")
    }

    fn slot(&self, slot: usize) -> PathBuf {
        self.root
            .join("AddOns/Agio_Realms")
            .join(format!("pricebook_realm_{slot}.lua"))
    }

    fn file(&self, file: AddonFile) -> PathBuf {
        OutputLayout::detect(&self.agio()).path(file)
    }

    fn read(&self, file: AddonFile) -> String {
        fs::read_to_string(self.file(file)).expect("addon file")
    }

    fn logger(&self) -> Logger {
        Logger::with_writer(Box::new(self.logs.clone()))
    }

    /// The manifest of an addon: the one of an older version has no `packed_format`.
    fn declare(&self, packed_format: Option<Value>) {
        let range = json!({ "min": 1, "max": 2 });
        let mut manifest = json!({
            "schema_version": 1,
            "addon_version": "0.19.0",
            "formats": { "pricebook": range, "houses": range, "history": range },
        });
        if let Some(format) = packed_format {
            manifest["packed_format"] = format;
        }
        fs::write(self.agio().join("manifest.json"), manifest.to_string()).expect("manifest");
    }

    fn convert(&self) -> Vec<String> {
        let report = convert_installed_files(
            &self.agio(),
            Some(&self.cache()),
            true,
            &self.logger(),
            &self.trace,
        );
        assert!(report.failed.is_empty(), "{:?}", report.failed);
        report.converted
    }

    fn place(&self) -> bool {
        let report = place_realm_from_cache(
            &self.agio(),
            &self.cache(),
            &realms(),
            ("us", "normal"),
            "horde",
            HouseChoice::ALL,
            &self.logger(),
            &self.trace,
        );
        assert!(report.errors.is_empty(), "{:?}", report.errors);
        report.any_written
    }

    fn fill_cache(&self) {
        for (region, ruleset, seed) in [("us", "normal", 3), ("eu", "pvp", 5)] {
            let active = realm_active_cache_path(&self.cache(), region, ruleset, "horde");
            fs::create_dir_all(active.parent().expect("realm cache")).expect("realm cache");
            let own = small_rows(seed);
            fs::write(&active, active_lua(region, ruleset, "horde", &own)).expect("active");
            fs::write(
                realm_houses_cache_path(&self.cache(), region, ruleset),
                small_houses(region, ruleset, seed),
            )
            .expect("houses");
        }
    }

    fn price_files(&self) -> Vec<PathBuf> {
        vec![
            self.file(AddonFile::Active),
            self.file(AddonFile::Houses),
            self.slot(1),
        ]
    }

    fn write_history(&self, items: &BTreeMap<u64, String>) -> bool {
        let series = HistorySeries {
            region: "us",
            ruleset: "normal",
            faction: "horde",
        };
        let policy = HistoryPolicy {
            range: HistoryRange::Days90,
            all_items: true,
        };
        write_history_lua(
            &OutputLayout::detect(&self.agio()),
            Some(series),
            Some("2026-12-31"),
            policy,
            items,
            &self.logger(),
            &self.trace,
        )
        .expect("history written")
    }
}

impl Drop for Install {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

fn realms() -> Vec<RealmSpec> {
    [("us", "normal", true), ("eu", "pvp", false)]
        .into_iter()
        .map(|(region, ruleset, primary)| RealmSpec {
            region: region.to_owned(),
            ruleset: ruleset.to_owned(),
            faction: "horde".to_owned(),
            factions: vec!["horde".to_owned()],
            primary,
        })
        .collect()
}

/// Small rows with what a round trip through the values alone would lose: `3.0`, and an empty field at the end.
fn small_rows(seed: u64) -> Vec<(String, String)> {
    let mut rows = sample_rows(seed, 150, 100);
    rows.push(("9000001".to_owned(), "5,6,7,3.0,1,20818,,".to_owned()));
    rows
}

fn small_houses(region: &str, ruleset: &str, seed: u64) -> String {
    let houses = [
        ("horde", small_rows(seed)),
        ("alliance", small_rows(seed + 1)),
        ("neutral", small_rows(seed + 2)),
    ];
    houses_lua(region, ruleset, &houses)
}

fn read_all(paths: &[PathBuf]) -> Vec<String> {
    paths
        .iter()
        .map(|path| fs::read_to_string(path).expect("file"))
        .collect()
}

fn recent_history() -> BTreeMap<u64, String> {
    // Points of today, so the range and the hourly rule keep them.
    let hour = chrono::Utc::now().timestamp() / 3_600;
    let day = hour / 24;
    (1..=40)
        .map(|id| {
            let text = format!(
                "{},{id}00,{id}10,3;{hour},{id}01,,4|{},90,95,2;{day},120,95,0",
                hour - 1,
                day - 1
            );
            (id, text)
        })
        .collect()
}

#[test]
fn only_the_format_this_app_knows_selects_the_compact_form() {
    let install = Install::new("declare", true);
    let form = || OutputLayout::detect(&install.agio()).form();
    assert_eq!(form(), PriceForm::Raw, "an older addon");
    install.declare(Some(json!(1)));
    assert_eq!(form(), PriceForm::Compact);
    for other in [json!(0), json!(2), json!("1"), json!(1.5), json!(null)] {
        install.declare(Some(other.clone()));
        assert_eq!(form(), PriceForm::Raw, "{other}");
    }
    fs::write(install.agio().join("manifest.json"), "{ broken").expect("manifest");
    assert_eq!(form(), PriceForm::Raw, "a broken manifest");
}

#[test]
fn the_files_follow_the_addon_in_both_directions_with_the_exact_bytes() {
    let install = Install::new("both", true);
    install.fill_cache();
    assert!(install.place());
    assert!(install.write_history(&recent_history()));
    let raw = read_all(&install.price_files());
    let raw_history = install.read(AddonFile::History);
    assert!(raw.iter().all(|text| !has_compact_table(text)));
    let old = SystemTime::now() - Duration::from_secs(7_200);
    let active = install.file(AddonFile::Active);
    fs::File::options()
        .write(true)
        .open(&active)
        .and_then(|file| file.set_modified(old))
        .expect("old time");
    let active_time = || {
        fs::metadata(&active)
            .and_then(|meta| meta.modified())
            .expect("time")
    };
    let before = active_time();
    assert!(install.convert().is_empty(), "an older addon: no change");

    install.declare(Some(json!(1)));
    assert_eq!(install.convert().len(), 4, "active, houses, slot, history");
    let packed = read_all(&install.price_files());
    for (packed, raw) in packed.iter().zip(&raw) {
        assert!(has_compact_table(packed));
        assert!(!packed.contains("packed = true"));
        assert_eq!(packed, &compact_text(raw, TableKind::Prices).text);
        assert!(
            compact_row_count(packed, TableKind::Prices).is_ok_and(|rows| rows > 0),
            "it reads back"
        );
    }
    assert!(has_compact_table(&install.read(AddonFile::History)));
    assert_eq!(active_time(), before, "the last sync did not move");
    assert_eq!(
        fs::read_to_string(install.slot(2)).expect("slot 2"),
        agio_sync_core::realms::SLOT_PLACEHOLDER
    );

    // The same data again writes nothing, by any way.
    assert!(install.convert().is_empty());
    assert!(!install.place());
    assert!(!install.write_history(&recent_history()));

    install.declare(None);
    assert_eq!(install.convert().len(), 4);
    assert_eq!(read_all(&install.price_files()), raw, "the bytes of before");
    assert_eq!(install.read(AddonFile::History), raw_history);
    assert_eq!(active_time(), before, "the last sync did not move");
    assert!(!install.place());
    assert!(!install.agio().join(".raw").exists());
}

#[test]
fn without_a_source_the_values_come_back_from_the_compact_file() {
    let install = Install::new("unpack", true);
    install.fill_cache();
    install.place();
    let raw = install.read(AddonFile::Active);
    install.declare(Some(json!(1)));
    install.convert();
    fs::remove_dir_all(install.cache()).expect("cache");
    install.declare(None);
    install.convert();
    let back = install.read(AddonFile::Active);
    assert!(back.contains("    packed = true,\n"));
    assert_ne!(back, raw, "3.0 comes back as 3");
    assert_same_rows(&read_rows(&raw), &read_rows(&back), 8);
}

#[test]
fn a_half_installed_addon_changes_nothing() {
    let install = Install::new("mixed", true);
    install.fill_cache();
    install.place();
    let raw = read_all(&install.price_files());
    let manifest = json!({
        "schema_version": 1,
        "addon_version": "0.19.0",
        "formats": {
            "pricebook": { "min": 1, "max": 2 },
            "houses": { "min": 1, "max": 2 },
            "history": { "min": 1, "max": 2 },
        },
        "packed_format": 1,
        "files": { "Agio/Core.lua": "00" },
    });
    fs::write(install.agio().join("manifest.json"), manifest.to_string()).expect("manifest");
    assert!(install.convert().is_empty());
    assert_eq!(read_all(&install.price_files()), raw);
    assert!(install
        .logs
        .text()
        .contains("price_files_conversion_skipped"));
}

#[test]
fn a_house_that_does_not_fit_stays_raw_and_is_logged() {
    let install = Install::new("unfit", true);
    install.declare(Some(json!(1)));
    let mut bad = small_rows(4);
    bad.push(("77".to_owned(), "1,2,3,0.1234567,5,6,7,8".to_owned()));
    let raw = houses_lua(
        "us",
        "normal",
        &[("alliance", bad), ("neutral", small_rows(9))],
    );
    let path = install.file(AddonFile::Houses);
    let write = || {
        write_price_file(
            PriceForm::Compact,
            &path,
            raw.as_bytes(),
            &install.logger(),
            &install.trace,
        )
        .expect("written")
    };
    assert!(write());
    let text = install.read(AddonFile::Houses);
    let cut = |text: &str| {
        let at = text.find("    neutral = {").expect("neutral");
        (text[..at].to_owned(), text[at..].to_owned())
    };
    assert_eq!(cut(&text).0, cut(&raw).0, "alliance has its present bytes");
    assert!(has_compact_table(&cut(&text).1));
    assert_eq!(
        read_rows(&expand_text(&text, TableKind::Prices).expect("reads")).len(),
        read_rows(&raw).len()
    );
    let line = install
        .logs
        .text()
        .lines()
        .map(|line| serde_json::from_str::<Value>(line).expect("json log"))
        .find(|line| line["message"] == "price_table_left_raw")
        .expect("logged");
    assert_eq!(line["level"], "warn");
    assert_eq!(line["trace_id"], json!(install.trace.trace_id));
    assert_eq!(line["context"]["table"], "alliance");
    assert_eq!(line["context"]["reason"], "value");
    // A house that never fits is not a change in each pass.
    assert!(!write());
    assert!(install.convert().is_empty());
    install.declare(None);
    install.convert();
    assert_eq!(
        read_rows(&install.read(AddonFile::Houses)).len(),
        read_rows(&raw).len()
    );
}

#[test]
fn a_broken_compact_file_has_no_data_and_is_replaced_from_the_cache() {
    let install = Install::new("broken", true);
    install.fill_cache();
    install.declare(Some(json!(1)));
    install.place();
    let good = read_all(&install.price_files());
    assert!(active_text_has_data(&good[0]));
    assert!(houses_text_has_data(&good[1]));
    for path in install.price_files() {
        let text = fs::read_to_string(&path).expect("file");
        // One character less in the middle of a block.
        let block = text.find("blocks = {\n").expect("a block") + 40;
        let broken = format!("{}{}", &text[..block], &text[block + 1..]);
        assert!(expand_text(&broken, TableKind::Prices).is_err());
        assert!(!active_text_has_data(&broken));
        assert!(!houses_text_has_data(&broken));
        fs::write(&path, &broken).expect("broken file");
        let cut = &text[..text.len() / 2];
        assert!(expand_text(cut, TableKind::Prices).is_err());
        assert!(!active_text_has_data(cut));
    }
    let other = good[0].replace("compact = 1,", "compact = 2,");
    assert!(expand_text(&other, TableKind::Prices).is_err());

    assert!(install.place());
    assert_eq!(read_all(&install.price_files()), good);
}

// ---------------------------------------------------------------------------
// Whole passes
// ---------------------------------------------------------------------------

fn answer(status: &str, etag: &str, body: impl Into<Vec<u8>>) -> RawCanned {
    RawCanned {
        head: format!(
            "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nETag: \"{etag}\"\r\n"
        ),
        body: body.into(),
    }
}

const ACTIVE_NAME: &str = "pricebook_us_normal_horde_blizzard_2_114.lua";
const HOUSES_NAME: &str = "pricebook_houses_us_normal.lua";

fn vault_manifest(files: &[(&str, &str)]) -> RawCanned {
    let files: Vec<Value> = files
        .iter()
        .map(|(name, text)| {
            json!({ "name": name, "sha256": sha256_hex(text.as_bytes()), "size": text.len() })
        })
        .collect();
    let body = json!({
        "schema": "agio_vault.bridge_manifest",
        "schema_version": 1,
        "updated_at": "2026-12-31T00:00:00Z",
        "files": files,
    });
    answer("200 OK", "manifest", body.to_string())
}

/// One bridge pass of one house. The stub gives only `answers`: a request more than them fails the pass.
fn bridge_pass(install: &Install, answers: Vec<RawCanned>) -> (usize, bool) {
    let (base, _requests) = spawn_raw_stub(answers);
    let report = BridgeClient::new(base)
        .expect("client")
        .with_logger(install.logger())
        .sync_target_to_dir(
            "synthetic-token",
            "synthetic-machine",
            &install.agio(),
            "us",
            "normal",
            "horde",
            HouseChoice::ALL,
        )
        .expect("pass");
    (
        report.pricebook_downloaded,
        report.houses.expect("houses").changed,
    )
}

fn bridge_follows_the_addon_with_no_download(split: bool) {
    let install = Install::new("bridge", split);
    let active = active_lua("us", "normal", "horde", &small_rows(3));
    let houses = small_houses("us", "normal", 3);
    let files = [
        (ACTIVE_NAME, active.as_str()),
        (HOUSES_NAME, houses.as_str()),
    ];
    let manifest = || vec![vault_manifest(&files)];
    let mut first = manifest();
    // A pass asks for the houses first.
    first.push(answer("200 OK", "h", houses.as_str()));
    first.push(answer("200 OK", "a", active.as_str()));
    assert_eq!(bridge_pass(&install, first), (1, true));
    let raw_houses = install.read(AddonFile::Houses);
    assert_eq!(install.read(AddonFile::Active), active);

    install.declare(Some(json!(1)));
    // The addon starts to read the format: the manifest is the only request, and nothing counts as new prices.
    assert_eq!(bridge_pass(&install, manifest()), (0, false));
    let packed = install.read(AddonFile::Active);
    assert_eq!(packed, compact_text(&active, TableKind::Prices).text);
    assert!(has_compact_table(&install.read(AddonFile::Houses)));
    assert_eq!(bridge_pass(&install, manifest()), (0, false), "again");

    // A broken active file is repaired from this computer too.
    fs::write(install.file(AddonFile::Active), &packed[..packed.len() / 2]).expect("broken");
    assert_eq!(bridge_pass(&install, manifest()), (0, false));
    assert_eq!(install.read(AddonFile::Active), packed);

    install.declare(None);
    assert_eq!(bridge_pass(&install, manifest()), (0, false));
    assert_eq!(install.read(AddonFile::Active), active, "the exact bytes");
    assert_eq!(install.read(AddonFile::Houses), raw_houses);
    assert_eq!(bridge_pass(&install, manifest()), (0, false), "again");
}

#[test]
fn a_bridge_pass_follows_the_addon_with_no_download_in_the_split_layout() {
    bridge_follows_the_addon_with_no_download(true);
}

#[test]
fn a_bridge_pass_follows_the_addon_with_no_download_in_the_legacy_layout() {
    bridge_follows_the_addon_with_no_download(false);
}

#[test]
fn new_prices_are_downloaded_and_written_compact() {
    let install = Install::new("fresh", true);
    install.declare(Some(json!(1)));
    let houses = small_houses("us", "normal", 3);
    for seed in [3, 8] {
        let active = active_lua("us", "normal", "horde", &small_rows(seed));
        let mut answers = vec![vault_manifest(&[
            (ACTIVE_NAME, &active),
            (HOUSES_NAME, &houses),
        ])];
        if seed == 3 {
            answers.push(answer("200 OK", "h", houses.as_str()));
        }
        answers.push(answer("200 OK", "a", active.as_str()));
        assert_eq!(bridge_pass(&install, answers), (1, seed == 3));
        assert_eq!(
            install.read(AddonFile::Active),
            compact_text(&active, TableKind::Prices).text
        );
    }
    // The downloaded bytes are kept: neither the next pass nor an older addon asks for them again.
    let active = active_lua("us", "normal", "horde", &small_rows(8));
    let manifest = || {
        vec![vault_manifest(&[
            (ACTIVE_NAME, &active),
            (HOUSES_NAME, &houses),
        ])]
    };
    assert_eq!(bridge_pass(&install, manifest()), (0, false));
    install.declare(None);
    assert_eq!(bridge_pass(&install, manifest()), (0, false));
    assert_eq!(install.read(AddonFile::Active), active);
}

#[test]
fn a_pass_of_several_realms_follows_the_addon_with_no_download() {
    let install = Install::new("realms", true);
    install.fill_cache();
    let names = [
        ("us", "normal", ACTIVE_NAME, HOUSES_NAME),
        (
            "eu",
            "pvp",
            "pricebook_eu_pvp_horde_blizzard_2_114.lua",
            "pricebook_houses_eu_pvp.lua",
        ),
    ];
    let mut files = Vec::new();
    for (region, ruleset, active, houses) in names {
        let active_path = realm_active_cache_path(&install.cache(), region, ruleset, "horde");
        let houses_path = realm_houses_cache_path(&install.cache(), region, ruleset);
        files.push((active, fs::read_to_string(active_path).expect("active")));
        files.push((houses, fs::read_to_string(houses_path).expect("houses")));
    }
    let files: Vec<(&str, &str)> = files
        .iter()
        .map(|(name, text)| (*name, text.as_str()))
        .collect();
    let pass = || {
        let (base, _requests) = spawn_raw_stub(vec![vault_manifest(&files)]);
        let client = BridgeClient::new(base)
            .expect("client")
            .with_logger(install.logger());
        let manifest = client
            .fetch_manifest("synthetic-token", "synthetic-machine")
            .expect("manifest");
        let report = client
            .sync_realms_from_manifest_traced(
                "synthetic-token",
                "synthetic-machine",
                &install.agio(),
                &install.cache(),
                &realms(),
                ("us", "normal"),
                "horde",
                HouseChoice::ALL,
                &manifest,
                &install.trace,
            )
            .expect("pass");
        (
            report.total_changed,
            report.placement.any_written,
            report.current_houses.expect("houses").changed,
        )
    };
    pass();
    let raw = read_all(&install.price_files());
    install.declare(Some(json!(1)));
    assert_eq!(pass(), (0, false, false), "a new form is not a new price");
    assert!(read_all(&install.price_files())
        .iter()
        .all(|text| has_compact_table(text)));
    assert_eq!(pass(), (0, false, false));
    install.declare(None);
    assert_eq!(pass(), (0, false, false));
    assert_eq!(read_all(&install.price_files()), raw);
}

fn pricebook_json(faction: &str) -> String {
    json!({
        "schema": "agio_vault.pricebook",
        "schema_version": 2,
        "series": {
            "region": "us", "ruleset": "normal", "faction": faction,
            "external_key": "blizzard:2:114", "label": null,
        },
        "as_of_date": "2026-12-31",
        "no_value": 0,
        "items": {
            "columns": COLUMNS,
            "data": {
                "2589": [1234, 1300, 1250, 4.0, 0, 20790, 1300],
                "10057:1204": [5200, 5300, 5100, 0.1, 2, 20818, 5200, 499650],
            },
        },
    })
    .to_string()
}

#[test]
fn a_pass_of_304_answers_follows_the_addon() {
    let install = Install::new("exports", true);
    let target = SyncTarget::Single {
        region: "us".to_owned(),
        ruleset: "normal".to_owned(),
        faction: "horde".to_owned(),
        external_key: "blizzard:2:114".to_owned(),
    };
    let extras =
        r#"{"schema":"agio_vault.extras","schema_version":1,"updated_at":null,"datasets":{}}"#;
    // The pricebook, the extras and the three houses, in the order of the pass.
    let pass = |status: &str| {
        let full = status == "200 OK";
        let bodies = [
            pricebook_json("horde"),
            extras.to_owned(),
            pricebook_json("horde"),
            pricebook_json("alliance"),
            pricebook_json("neutral"),
        ];
        let answers = bodies
            .into_iter()
            .enumerate()
            .map(|(index, body)| {
                let body = if full { body } else { String::new() };
                answer(status, &format!("etag-{index}"), body)
            })
            .collect();
        let (base, requests) = spawn_raw_stub(answers);
        let secret = SecretToken::new("synthetic-token".to_owned()).expect("token");
        let client = PricebookClient::new(base, secret).expect("client");
        let counts = sync_pass_scheduled(
            &client,
            &install.agio(),
            &target,
            HouseChoice::ALL,
            ScheduleMode::Once,
            &install.logger(),
        )
        .expect("pass");
        let conditional = requests
            .try_iter()
            .filter(|request| request.header("if-none-match").is_some())
            .count();
        (counts.synced, conditional)
    };
    let files = [
        install.file(AddonFile::Active),
        install.file(AddonFile::Houses),
    ];
    assert_eq!(pass("200 OK"), (1, 0));
    let raw = read_all(&files);
    assert!(raw[0].contains("[2589] = \"1234,1300,1250,4.0,0,20790,1300\","));
    install.declare(Some(json!(1)));
    assert_eq!(pass("304 Not Modified"), (0, 5));
    let packed = read_all(&files);
    assert!(packed.iter().all(|text| has_compact_table(text)));
    assert_eq!(pass("304 Not Modified"), (0, 5));
    assert_eq!(read_all(&files), packed);
    install.declare(None);
    assert_eq!(pass("304 Not Modified"), (0, 5));
    assert_eq!(read_all(&files), raw);
}
