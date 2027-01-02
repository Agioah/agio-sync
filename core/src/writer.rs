use crate::api::{ExtrasOut, PricebookOut};
use crate::compact::{compact_row_count, has_compact_table, TableKind};
use crate::download_choice::{house_shown, HistoryRange, HouseChoice};
use crate::layout::{AddonFile, OutputLayout};
use crate::logging::{Logger, TraceContext};
use crate::price_files::{price_file_bytes, write_price_file};
use chrono::{DateTime, Local, NaiveDate, SecondsFormat, TimeZone, Timelike, Utc};
use serde::{Deserialize, Serialize};
use serde_json::{json, Number, Value as JsonValue};
use std::collections::BTreeMap;
use std::fmt::Write as FmtWrite;
use std::fs::{self, File};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::Instant;
use thiserror::Error;

pub const ETAG_STATE_FILENAME: &str = ".etag-state.json";
pub const CLIENT_STATUS_FILENAME: &str = "pricebook_status.lua";
pub const ACTIVE_PRICEBOOK_FILENAME: &str = "pricebook_active.lua";
pub const HOUSES_FILENAME: &str = "pricebook_houses.lua";
pub const HOUSES_SCHEMA: &str = "agio_vault.pricebook_houses";
pub const HOUSES_SCHEMA_VERSION: u32 = 1;
/// The three houses of a region and ruleset, in the order `pricebook_houses.lua` lists them.
pub const HOUSE_FACTIONS: [&str; 3] = ["horde", "alliance", "neutral"];
/// Raw bodies of the houses, kept beside the output so a `304` can still rebuild `pricebook_houses.lua`.
pub const HOUSES_CACHE_DIR: &str = ".houses";
/// The format of the addon-facing price Lua files this writer renders: packed rows (`packed = true`, one string per
/// row). A state file without the `addon_format` field was written in format 1 (table rows), see [`EtagStateFile`].
pub const ADDON_LUA_FORMAT: u32 = 2;
/// The format a state file without `addon_format` was written in.
const LEGACY_ADDON_LUA_FORMAT: u32 = 1;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClientStatus {
    pub state: &'static str,
    pub mode: &'static str,
    pub interval_seconds: u64,
    pub last_check_unix: i64,
    pub last_check_utc: String,
    pub last_sync_unix: i64,
    pub last_result: &'static str,
    pub houses_synced: usize,
    pub houses_not_modified: usize,
    pub houses_failed: usize,
}

#[derive(Debug, Error)]
pub enum WriterError {
    #[error("I/O error writing {path}: {source}")]
    Io {
        path: PathBuf,
        source: std::io::Error,
    },

    #[error("failed to serialize state JSON for {path}: {source}")]
    Json {
        path: PathBuf,
        source: serde_json::Error,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct EtagEntry {
    pub etag: String,
    pub as_of_date: Option<String>,
    pub synced_at_utc: String,
    pub bytes: usize,
    pub item_count: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct EtagStateFile {
    pub version: u32,
    pub series: BTreeMap<String, EtagEntry>,
    #[serde(default)]
    pub extras_etag: Option<String>,
    /// ETag of each house of `pricebook_houses.lua`, keyed by `region/ruleset/faction` (see `houses_state_key`).
    #[serde(default)]
    pub houses_etags: BTreeMap<String, String>,
    /// The [`ADDON_LUA_FORMAT`] the addon-facing Lua files were last written in. A file without it is format 1.
    #[serde(default = "legacy_addon_lua_format")]
    pub addon_format: u32,
}

fn legacy_addon_lua_format() -> u32 {
    LEGACY_ADDON_LUA_FORMAT
}

impl Default for EtagStateFile {
    fn default() -> Self {
        Self {
            version: 1,
            series: BTreeMap::new(),
            extras_etag: None,
            houses_etags: BTreeMap::new(),
            addon_format: ADDON_LUA_FORMAT,
        }
    }
}

#[derive(Debug, Clone)]
pub struct WrittenFiles {
    pub json_path: PathBuf,
    /// The per-series Lua copy. Only the legacy layout writes it: the split layout has `pricebook_active.lua` alone.
    pub lua_path: Option<PathBuf>,
    pub state_path: PathBuf,
    pub bytes: usize,
    pub item_count: usize,
}

/// Sanitizes an identifier for safe cross-platform/Windows filenames (e.g., `forever_ah:5` -> `forever_ah_5`).
pub fn safe_key(raw: &str) -> String {
    raw.chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '_' || c == '.' || c == '-' {
                c
            } else {
                '_'
            }
        })
        .collect()
}

pub fn output_stem(region: &str, ruleset: &str, faction: &str, external_key: &str) -> String {
    format!(
        "pricebook_{}_{}_{}_{}",
        safe_key(region),
        safe_key(ruleset),
        safe_key(faction),
        safe_key(external_key)
    )
}

pub fn series_state_key(region: &str, ruleset: &str, faction: &str, external_key: &str) -> String {
    format!("{region}/{ruleset}/{faction}/{external_key}")
}

pub fn load_etag_state(output_dir: &Path) -> Result<EtagStateFile, WriterError> {
    let path = output_dir.join(ETAG_STATE_FILENAME);
    let content = match fs::read_to_string(&path) {
        Ok(text) => text,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            return Ok(EtagStateFile::default());
        }
        Err(source) => return Err(WriterError::Io { path, source }),
    };

    serde_json::from_str::<EtagStateFile>(&content)
        .map_err(|source| WriterError::Json { path, source })
}

#[derive(Debug, Clone, Copy)]
pub struct SeriesOutputTarget<'a> {
    pub region: &'a str,
    pub ruleset: &'a str,
    pub faction: &'a str,
    pub external_key: &'a str,
}

pub fn write_pricebook_outputs(
    layout: &OutputLayout,
    series: SeriesOutputTarget<'_>,
    raw_json: &[u8],
    parsed: &PricebookOut,
    etag: Option<&str>,
    logger: &Logger,
    trace: &TraceContext,
) -> Result<WrittenFiles, WriterError> {
    let output_dir = layout.root();
    fs::create_dir_all(output_dir).map_err(|source| WriterError::Io {
        path: output_dir.to_path_buf(),
        source,
    })?;

    let stem = output_stem(
        series.region,
        series.ruleset,
        series.faction,
        series.external_key,
    );
    let json_path = output_dir.join(format!("{stem}.json"));
    let lua_path = (!layout.is_split()).then(|| output_dir.join(format!("{stem}.lua")));
    let active_lua_path = layout.path(AddonFile::Active);
    let state_path = output_dir.join(ETAG_STATE_FILENAME);

    let lua_text = render_lua(parsed);
    atomic_write(&json_path, raw_json, logger, trace)?;
    if let Some(path) = &lua_path {
        atomic_write(path, lua_text.as_bytes(), logger, trace)?;
    }
    let active = price_file_bytes(
        layout.form(),
        AddonFile::Active.file_name(),
        lua_text.as_bytes(),
        logger,
        trace,
    );
    atomic_write(&active_lua_path, &active, logger, trace)?;

    let mut state = load_etag_state(output_dir)?;
    let key = series_state_key(
        series.region,
        series.ruleset,
        series.faction,
        series.external_key,
    );
    let item_count = parsed.items.data.len();
    let bytes = raw_json.len();
    // The active file was just rendered by this writer, so the stored format is the current one.
    state.addon_format = ADDON_LUA_FORMAT;

    state.series.insert(
        key,
        EtagEntry {
            etag: etag.unwrap_or_default().to_owned(),
            as_of_date: parsed.as_of_date.clone(),
            synced_at_utc: Utc::now().to_rfc3339_opts(SecondsFormat::Secs, true),
            bytes,
            item_count,
        },
    );

    let state_bytes = serde_json::to_vec_pretty(&state).map_err(|source| WriterError::Json {
        path: state_path.clone(),
        source,
    })?;
    atomic_write(&state_path, &state_bytes, logger, trace)?;

    Ok(WrittenFiles {
        json_path,
        lua_path,
        state_path,
        bytes,
        item_count,
    })
}

/// Writes `bytes` to `target` through a temporary file in the same folder, then renames it into place. The temporary
/// file name is unique per process and call (pid and a random nonce), so two processes writing the same target never
/// share one. A failed removal of the temporary file is logged with `logger`.
pub fn atomic_write(
    target: &Path,
    bytes: &[u8],
    logger: &Logger,
    trace: &TraceContext,
) -> Result<(), WriterError> {
    let parent = target.parent().unwrap_or_else(|| Path::new("."));
    fs::create_dir_all(parent).map_err(|source| WriterError::Io {
        path: parent.to_path_buf(),
        source,
    })?;

    let file_name = target
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("output");
    let nonce: u32 = rand::random();
    let tmp_name = format!(".{file_name}.{}.{nonce:08x}.tmp", std::process::id());
    let tmp_path = parent.join(&tmp_name);

    let write_result = (|| -> std::io::Result<()> {
        let mut file = File::create(&tmp_path)?;
        file.write_all(bytes)?;
        file.sync_all()?;
        drop(file);
        fs::rename(&tmp_path, target)?;
        Ok(())
    })();

    if let Err(source) = write_result {
        if let Err(remove_err) = fs::remove_file(&tmp_path) {
            if remove_err.kind() != std::io::ErrorKind::NotFound {
                logger.warn(
                    "writer",
                    "tmp_file_remove_failed",
                    trace,
                    0,
                    json!({ "file": tmp_name, "error": remove_err.to_string() }),
                );
            }
        }
        return Err(WriterError::Io {
            path: target.to_path_buf(),
            source,
        });
    }

    Ok(())
}

/// Renders a deterministic, clean Lua table for comparison against TSM or addon inspection.
pub fn render_lua(book: &PricebookOut) -> String {
    let mut out = String::with_capacity(1024);
    out.push_str("-- Generated by agio-sync. Deterministic export; do not edit manually.\n");
    out.push_str("local _, ns = ...\n");
    out.push_str("local book = {\n");
    let _ = writeln!(out, "  schema = {},", lua_string(&book.schema));
    let _ = writeln!(out, "  schema_version = {},", book.schema_version);
    match &book.as_of_date {
        Some(date) => {
            let _ = writeln!(out, "  as_of_date = {},", lua_string(date));
        }
        None => out.push_str("  as_of_date = nil,\n"),
    }
    let _ = writeln!(out, "  no_value = {},", book.no_value);

    out.push_str("  series = {\n");
    let _ = writeln!(out, "    region = {},", lua_string(&book.series.region));
    let _ = writeln!(out, "    ruleset = {},", lua_string(&book.series.ruleset));
    let _ = writeln!(out, "    faction = {},", lua_string(&book.series.faction));
    let _ = writeln!(
        out,
        "    external_key = {},",
        lua_string(&book.series.external_key)
    );
    match &book.series.label {
        Some(label) => {
            let _ = writeln!(out, "    label = {},", lua_string(label));
        }
        None => out.push_str("    label = nil,\n"),
    }
    out.push_str("  },\n");

    out.push_str("  items = {\n");
    out.push_str("    packed = true,\n");
    write_lua_string_array(&mut out, "    ", "columns", &book.items.columns);
    out.push_str("    data = {\n");
    write_lua_item_map(&mut out, "      ", &book.items.data);
    out.push_str("    },\n");
    out.push_str("  },\n");

    out.push_str("}\n");
    out.push_str("if type(ns) == \"table\" then\n");
    out.push_str("  ns.PricebookData = book\n");
    out.push_str("end\n");
    out.push_str("return book\n");
    out
}

fn write_lua_string_array(out: &mut String, indent: &str, name: &str, values: &[String]) {
    let _ = write!(out, "{indent}{name} = {{ ");
    for (idx, val) in values.iter().enumerate() {
        if idx > 0 {
            out.push_str(", ");
        }
        out.push_str(&lua_string(val));
    }
    out.push_str(" },\n");
}

/// Writes the item rows as packed strings: `[id] = "v1,v2,...",`, the values in column order. The addon reads each
/// string as a row, which cuts its memory against one Lua table per row. A value is written as [`Number`] renders it
/// (`3.25`, `0.0`, `12345`). A row shorter than the columns has fewer fields, so the missing trailing values are absent.
fn write_lua_item_map(out: &mut String, indent: &str, data: &BTreeMap<String, Vec<Number>>) {
    let mut keys: Vec<&String> = data.keys().collect();
    keys.sort_by(|a, b| match (a.parse::<u64>(), b.parse::<u64>()) {
        (Ok(na), Ok(nb)) => na.cmp(&nb),
        (Ok(_), Err(_)) => std::cmp::Ordering::Less,
        (Err(_), Ok(_)) => std::cmp::Ordering::Greater,
        (Err(_), Err(_)) => a.cmp(b),
    });

    for key in keys {
        let Some(values) = data.get(key) else {
            continue;
        };
        let packed = values
            .iter()
            .map(Number::to_string)
            .collect::<Vec<String>>()
            .join(",");
        if let Ok(num_id) = key.parse::<u64>() {
            let _ = write!(out, "{indent}[{num_id}] = {},", lua_string(&packed));
        } else {
            let _ = write!(
                out,
                "{indent}[{}] = {},",
                lua_string(key),
                lua_string(&packed)
            );
        }
        out.push('\n');
    }
}

fn lua_string(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len() + 2);
    out.push('"');
    for ch in raw.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if c.is_ascii_control() => {
                let _ = write!(out, "\\{:03}", c as u32);
            }
            c if c.is_control() => {
                // U+0080..U+009F: a Lua 5.1 string is a byte string, so write the character's UTF-8 bytes.
                let mut utf8 = [0u8; 4];
                for byte in c.encode_utf8(&mut utf8).as_bytes() {
                    let _ = write!(out, "\\{:03}", byte);
                }
            }
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

pub fn render_status_lua(status: &ClientStatus) -> String {
    let mut out = String::with_capacity(512);
    out.push_str("-- Generated by agio-sync. Client status file for addon detection.\n");
    out.push_str("local _, ns = ...\n");
    out.push_str("local status = {\n");
    let _ = writeln!(out, "  schema = \"pricebook.client_status\",");
    let _ = writeln!(out, "  schema_version = 1,");
    let _ = writeln!(out, "  client = \"agio-sync\",");
    let _ = writeln!(
        out,
        "  client_version = {},",
        lua_string(env!("CARGO_PKG_VERSION"))
    );
    let _ = writeln!(out, "  addon_format = {ADDON_LUA_FORMAT},");
    let _ = writeln!(out, "  state = {},", lua_string(status.state));
    let _ = writeln!(out, "  mode = {},", lua_string(status.mode));
    let _ = writeln!(out, "  interval_seconds = {},", status.interval_seconds);
    let _ = writeln!(out, "  last_check_unix = {},", status.last_check_unix);
    let _ = writeln!(
        out,
        "  last_check_utc = {},",
        lua_string(&status.last_check_utc)
    );
    let _ = writeln!(out, "  last_sync_unix = {},", status.last_sync_unix);
    let _ = writeln!(out, "  last_result = {},", lua_string(status.last_result));
    let _ = writeln!(out, "  houses_synced = {},", status.houses_synced);
    let _ = writeln!(
        out,
        "  houses_not_modified = {},",
        status.houses_not_modified
    );
    let _ = writeln!(out, "  houses_failed = {},", status.houses_failed);
    out.push_str("}\n");
    out.push_str("if type(ns) == \"table\" then\n");
    out.push_str("  ns.PricebookClientStatus = status\n");
    out.push_str("end\n");
    out.push_str("return status\n");
    out
}

pub fn write_client_status(
    layout: &OutputLayout,
    status: &ClientStatus,
    logger: &Logger,
    trace: &TraceContext,
) -> Result<PathBuf, WriterError> {
    let status_path = layout.path(AddonFile::Status);
    let lua = render_status_lua(status);
    atomic_write(&status_path, lua.as_bytes(), logger, trace)?;
    Ok(status_path)
}

/// The newest `synced_at_utc` of the saved series, as Unix seconds; 0 when there is none or the state cannot be read.
/// A state file that cannot be read is logged as a warning with `logger`, then reads as 0.
pub fn latest_sync_unix(output_dir: &Path, logger: &Logger, trace: &TraceContext) -> i64 {
    let started = Instant::now();
    let state = match load_etag_state(output_dir) {
        Ok(state) => state,
        Err(err) => {
            logger.warn(
                "writer",
                "etag_state_load_failed",
                trace,
                u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX),
                json!({ "error": err.to_string() }),
            );
            return 0;
        }
    };
    state
        .series
        .values()
        .filter_map(|entry| DateTime::parse_from_rfc3339(&entry.synced_at_utc).ok())
        .map(|dt| dt.timestamp())
        .max()
        .unwrap_or(0)
}

pub const HISTORY_FILENAME: &str = "pricebook_history.lua";
pub const HISTORY_SCHEMA_VERSION: u32 = 1;

/// The house a history file is for: the same header fields as `pricebook_active.lua`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HistorySeries<'a> {
    pub region: &'a str,
    pub ruleset: &'a str,
    pub faction: &'a str,
}

/// Renders `pricebook_history.lua`: one packed string per item id, sorted by id, under `ns.PricebookHistory`.
/// With no items (or no house) it is the empty stub that Agio ships, so the `.toc` never names a missing file.
pub fn render_history_lua(
    series: Option<HistorySeries<'_>>,
    as_of_date: Option<&str>,
    all_items: bool,
    items: &BTreeMap<u64, String>,
) -> String {
    let mut out = String::with_capacity(256 + items.len() * 64);
    out.push_str(
        "-- Generated by agio-sync. Packed price history on request; do not edit manually.
",
    );
    out.push_str(
        "local _, ns = ...
",
    );
    out.push_str(
        "local history = {
",
    );
    let _ = writeln!(out, "  schema = \"agio_vault.history\",");
    let _ = writeln!(out, "  schema_version = {HISTORY_SCHEMA_VERSION},");
    match as_of_date {
        Some(date) => {
            let _ = writeln!(out, "  as_of_date = {},", lua_string(date));
        }
        None => out.push_str(
            "  as_of_date = nil,
",
        ),
    }
    let _ = writeln!(out, "  all_items = {all_items},");
    match series {
        Some(series) => {
            out.push_str(
                "  series = {
",
            );
            let _ = writeln!(out, "    region = {},", lua_string(series.region));
            let _ = writeln!(out, "    ruleset = {},", lua_string(series.ruleset));
            let _ = writeln!(out, "    faction = {},", lua_string(series.faction));
            out.push_str(
                "  },
",
            );
        }
        None => out.push_str(
            "  series = nil,
",
        ),
    }
    out.push_str(
        "  items = {
",
    );
    for (id, packed) in items {
        let _ = writeln!(out, "    [{id}] = {},", lua_string(packed));
    }
    out.push_str(
        "  },
",
    );
    out.push_str(
        "}
",
    );
    out.push_str(
        "if type(ns) == \"table\" then
",
    );
    out.push_str(
        "  ns.PricebookHistory = history
",
    );
    out.push_str(
        "end
",
    );
    out.push_str(
        "return history
",
    );
    out
}

/// Hourly points of the last this many hours are kept as they are: the price charts show `1D` hour by hour.
pub const HISTORY_HOURLY_KEEP_HOURS: f64 = 24.0;
/// Hourly points older than this many hours are dropped: the daily part covers them.
pub const HISTORY_HOURLY_MAX_HOURS: f64 = 168.0;
/// Hour buckets of the local clock for the older hourly points: `7D` shows four points per day.
pub const HISTORY_BUCKET_HOURS: u32 = 6;

/// The unix hour key (unix seconds / 3600) of a time: the key the packed history strings use.
pub fn unix_hour_key(unix_seconds: i64) -> i64 {
    unix_seconds.div_euclid(3600)
}

/// One point of a packed history string (`<key>,<lowest>,<typical>,<listings>`), read the way the addon's
/// `DecodePoint` reads it: exactly four fields, a numeric key, and at least one of lowest, typical or listings.
/// A lowest or typical that is not above zero counts as empty.
struct PackedPoint<'a> {
    key: f64,
    lowest: Option<f64>,
    typical: Option<f64>,
    listings_text: &'a str,
}

fn parse_number(text: &str) -> Option<f64> {
    text.trim()
        .parse::<f64>()
        .ok()
        .filter(|value| value.is_finite())
}

fn decode_point(text: &str) -> Option<PackedPoint<'_>> {
    let fields: Vec<&str> = text.split(',').collect();
    let [key, lowest, typical, listings] = fields.as_slice() else {
        return None;
    };
    let key = parse_number(key)?;
    let lowest = parse_number(lowest).filter(|value| *value > 0.0);
    let typical = parse_number(typical).filter(|value| *value > 0.0);
    if lowest.is_none() && typical.is_none() && parse_number(listings).is_none() {
        return None;
    }
    Some(PackedPoint {
        key,
        lowest,
        typical,
        listings_text: listings,
    })
}

/// The points of one local 6-hour bucket, merged into one point: the newest key, the lowest of the lowest prices,
/// the typical averaged and rounded to the copper, and the listings of the newest point.
struct HourBucket<'a> {
    newest_key: f64,
    newest_listings: &'a str,
    lowest: Option<f64>,
    typical_sum: f64,
    typical_count: usize,
}

impl<'a> HourBucket<'a> {
    fn from_point(point: &PackedPoint<'a>) -> Self {
        let mut bucket = Self {
            newest_key: point.key,
            newest_listings: point.listings_text,
            lowest: None,
            typical_sum: 0.0,
            typical_count: 0,
        };
        bucket.add(point);
        bucket
    }

    fn add(&mut self, point: &PackedPoint<'a>) {
        if point.key > self.newest_key {
            self.newest_key = point.key;
            self.newest_listings = point.listings_text;
        }
        if let Some(lowest) = point.lowest {
            self.lowest = Some(self.lowest.map_or(lowest, |current| current.min(lowest)));
        }
        if let Some(typical) = point.typical {
            self.typical_sum += typical;
            self.typical_count += 1;
        }
    }

    /// The merged point as packed text. An empty field stays empty.
    fn to_text(&self) -> (f64, String) {
        let lowest = self
            .lowest
            .map(|value| value.to_string())
            .unwrap_or_default();
        let typical = if self.typical_count == 0 {
            String::new()
        } else {
            let average = (self.typical_sum / self.typical_count as f64).round();
            if average >= 1.0 {
                average.to_string()
            } else {
                String::new()
            }
        };
        (
            self.newest_key,
            format!(
                "{},{},{},{}",
                self.newest_key, lowest, typical, self.newest_listings
            ),
        )
    }
}

/// The local 6-hour bucket of an hour key: the local date and the block (0 = 00-05, 1 = 06-11, 2 = 12-17, 3 = 18-23).
/// `None` when the clock cannot place the hour.
fn local_hour_bucket<Tz: TimeZone>(hour_key: f64, zone: &Tz) -> Option<(NaiveDate, u32)> {
    let seconds = (hour_key.floor() as i64).checked_mul(3600)?;
    let local = zone.timestamp_opt(seconds, 0).earliest()?;
    Some((local.date_naive(), local.hour() / HISTORY_BUCKET_HOURS))
}

/// Reduces the hourly part of one packed history string (`<hourly>|<daily>`) before it is written:
/// every hourly point of the last 24 hours is kept; the older ones down to 168 hours keep one point per local 6-hour
/// bucket (see [`HourBucket`]); the older ones are dropped. Malformed points are dropped, as the addon drops them. The
/// daily part is kept as it is. A string without `|` is returned unchanged, as the addon cannot read it either way.
pub fn reduce_packed_history<Tz: TimeZone>(packed: &str, newest_hour: i64, zone: &Tz) -> String {
    let Some(separator) = packed.find('|') else {
        return packed.to_owned();
    };
    let (hourly, daily) = (&packed[..separator], &packed[separator + 1..]);
    let newest = newest_hour as f64;

    let mut kept: Vec<(f64, String)> = Vec::new();
    let mut buckets: BTreeMap<(NaiveDate, u32), HourBucket<'_>> = BTreeMap::new();
    for text in hourly.split(';').filter(|text| !text.is_empty()) {
        let Some(point) = decode_point(text) else {
            continue;
        };
        let age = newest - point.key;
        if age < HISTORY_HOURLY_KEEP_HOURS {
            kept.push((point.key, text.to_owned()));
        } else if age <= HISTORY_HOURLY_MAX_HOURS {
            match local_hour_bucket(point.key, zone) {
                Some(id) => {
                    buckets
                        .entry(id)
                        .and_modify(|bucket| bucket.add(&point))
                        .or_insert_with(|| HourBucket::from_point(&point));
                }
                None => kept.push((point.key, text.to_owned())),
            }
        }
    }
    kept.extend(buckets.values().map(HourBucket::to_text));
    kept.sort_by(|a, b| a.0.total_cmp(&b.0));

    let hourly_text = kept
        .iter()
        .map(|(_, text)| text.as_str())
        .collect::<Vec<_>>()
        .join(";");
    format!("{hourly_text}|{daily}")
}

/// [`reduce_packed_history`] for every item of the history file.
pub fn reduce_history_items<Tz: TimeZone>(
    items: &BTreeMap<u64, String>,
    newest_hour: i64,
    zone: &Tz,
) -> BTreeMap<u64, String> {
    items
        .iter()
        .map(|(id, packed)| (*id, reduce_packed_history(packed, newest_hour, zone)))
        .collect()
}

/// Drops what the range leaves out of one packed history string, after [`reduce_packed_history`]. `1D` keeps the
/// hourly points of the last 24 hours and no daily points. The other ranges keep the hourly part as it is and the
/// daily points of the last [`HistoryRange::daily_days`] UTC days, today included. A string without `|` is returned
/// unchanged, as the addon cannot read it either way. `none` writes no items at all: the caller handles it.
pub fn limit_packed_history(packed: &str, range: HistoryRange, now_unix: i64) -> String {
    let Some(separator) = packed.find('|') else {
        return packed.to_owned();
    };
    let (hourly, daily) = (&packed[..separator], &packed[separator + 1..]);
    let newest_hour = unix_hour_key(now_unix) as f64;

    let hourly_kept: Vec<&str> = hourly
        .split(';')
        .filter(|text| !text.is_empty())
        .filter(|text| {
            range != HistoryRange::Day1
                || decode_point(text)
                    .is_some_and(|point| newest_hour - point.key < HISTORY_HOURLY_KEEP_HOURS)
        })
        .collect();

    let days = range.daily_days();
    let today = now_unix.div_euclid(86_400) as f64;
    let daily_kept: Vec<&str> = if days == 0 {
        Vec::new()
    } else {
        daily
            .split(';')
            .filter(|text| !text.is_empty())
            .filter(|text| decode_point(text).is_some_and(|point| today - point.key < days as f64))
            .collect()
    };
    format!("{}|{}", hourly_kept.join(";"), daily_kept.join(";"))
}

/// [`limit_packed_history`] for every item of the history file.
pub fn limit_history_items(
    items: &BTreeMap<u64, String>,
    range: HistoryRange,
    now_unix: i64,
) -> BTreeMap<u64, String> {
    items
        .iter()
        .map(|(id, packed)| (*id, limit_packed_history(packed, range, now_unix)))
        .collect()
}

/// What the player chose for the history file: how far back it goes, and whether it holds every item or only the
/// wanted ones (the header's `all_items`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HistoryPolicy {
    pub range: HistoryRange,
    pub all_items: bool,
}

/// Writes `pricebook_history.lua` atomically when its content changes. The items are reduced to the hourly rule (see
/// [`reduce_packed_history`]) and then limited to the range (see [`limit_packed_history`]). The range `none` writes the
/// empty stub instead, whatever the items. Logs the range, the item count and the packed bytes before and after.
/// Returns whether the file was written.
pub fn write_history_lua(
    layout: &OutputLayout,
    series: Option<HistorySeries<'_>>,
    as_of_date: Option<&str>,
    policy: HistoryPolicy,
    items: &BTreeMap<u64, String>,
    logger: &Logger,
    trace: &TraceContext,
) -> Result<bool, WriterError> {
    let path = layout.path(AddonFile::History);
    let now = Utc::now().timestamp();
    let bytes_before: usize = items.values().map(String::len).sum();
    let (text, written_items, bytes_after) = if policy.range == HistoryRange::NoHistory {
        (
            render_history_lua(None, None, false, &BTreeMap::new()),
            0,
            0,
        )
    } else {
        let reduced = reduce_history_items(items, unix_hour_key(now), &Local);
        let limited = limit_history_items(&reduced, policy.range, now);
        let bytes_after: usize = limited.values().map(String::len).sum();
        (
            render_history_lua(series, as_of_date, policy.all_items, &limited),
            limited.len(),
            bytes_after,
        )
    };
    logger.info(
        "writer",
        "history_range_applied",
        trace,
        0,
        json!({
            "range": policy.range.code(),
            "all_items": policy.all_items,
            "items": items.len(),
            "written_items": written_items,
            "packed_bytes_before": bytes_before,
            "packed_bytes_after": bytes_after,
        }),
    );
    write_price_file(layout.form(), &path, text.as_bytes(), logger, trace)
}

pub const EXTRAS_FILENAME: &str = "pricebook_extras.lua";
pub const EXTRAS_SCHEMA_VERSION: u32 = 1;
pub const EXTRAS_STUB_MARKER: &str = "-- Placeholder overwritten by agio-sync";

const LUA_KEYWORDS: &[&str] = &[
    "and", "break", "do", "else", "elseif", "end", "false", "for", "function", "goto", "if", "in",
    "local", "nil", "not", "or", "repeat", "return", "then", "true", "until", "while",
];

fn is_lua_identifier(key: &str) -> bool {
    let mut chars = key.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    if !(first.is_ascii_alphabetic() || first == '_') {
        return false;
    }
    if !chars.all(|c| c.is_ascii_alphanumeric() || c == '_') {
        return false;
    }
    !LUA_KEYWORDS.contains(&key)
}

fn write_lua_table_key(out: &mut String, indent: &str, key: &str) {
    if is_lua_identifier(key) {
        let _ = write!(out, "{indent}{key} = ");
    } else {
        let _ = write!(out, "{indent}[{}] = ", lua_string(key));
    }
}

fn write_lua_json_value(out: &mut String, indent: &str, value: &JsonValue) {
    match value {
        JsonValue::Null => out.push_str("nil"),
        JsonValue::Bool(b) => out.push_str(if *b { "true" } else { "false" }),
        JsonValue::Number(n) => {
            let _ = write!(out, "{n}");
        }
        JsonValue::String(s) => out.push_str(&lua_string(s)),
        JsonValue::Array(items) => {
            if items.is_empty() {
                out.push_str("{}");
                return;
            }
            out.push_str("{ ");
            for (idx, item) in items.iter().enumerate() {
                if idx > 0 {
                    out.push_str(", ");
                }
                write_lua_json_value(out, indent, item);
            }
            out.push_str(" }");
        }
        JsonValue::Object(map) => {
            if map.is_empty() {
                out.push_str("{}");
                return;
            }
            let child_indent = format!("{indent}  ");
            let sorted: BTreeMap<&str, &JsonValue> =
                map.iter().map(|(k, v)| (k.as_str(), v)).collect();
            out.push_str("{\n");
            for (k, v) in sorted {
                write_lua_table_key(out, &child_indent, k);
                write_lua_json_value(out, &child_indent, v);
                out.push_str(",\n");
            }
            let _ = write!(out, "{indent}}}");
        }
    }
}

fn render_extras_lua_with_header(header: &str, extras: &ExtrasOut) -> String {
    let mut out = String::with_capacity(512);
    out.push_str(header);
    out.push('\n');
    out.push_str("local _, ns = ...\n");
    out.push_str("local extras = {\n");
    let _ = writeln!(out, "  schema = {},", lua_string(&extras.schema));
    let _ = writeln!(out, "  schema_version = {},", extras.schema_version);
    match &extras.updated_at {
        Some(ts) => {
            let _ = writeln!(out, "  updated_at = {},", lua_string(ts));
        }
        None => out.push_str("  updated_at = nil,\n"),
    }
    out.push_str("  datasets = {\n");
    for (key, dataset) in &extras.datasets {
        write_lua_table_key(&mut out, "    ", key);
        out.push_str("{\n");
        let _ = writeln!(out, "      version = {},", dataset.version);
        let _ = writeln!(
            out,
            "      updated_at = {},",
            lua_string(&dataset.updated_at)
        );
        if let Some(raw_ids) = &dataset.item_ids {
            let mut ids = raw_ids.clone();
            ids.sort_unstable();
            ids.dedup();
            if ids.is_empty() {
                out.push_str("      item_ids = {},\n");
            } else {
                out.push_str("      item_ids = { ");
                for (idx, id) in ids.iter().enumerate() {
                    if idx > 0 {
                        out.push_str(", ");
                    }
                    let _ = write!(out, "{id}");
                }
                out.push_str(" },\n");
            }
        }
        for (field, value) in &dataset.extra_fields {
            write_lua_table_key(&mut out, "      ", field);
            write_lua_json_value(&mut out, "      ", value);
            out.push_str(",\n");
        }
        out.push_str("    },\n");
    }
    out.push_str("  },\n");
    out.push_str("}\n");
    out.push_str("if type(ns) == \"table\" then\n");
    out.push_str("  ns.PricebookExtras = extras\n");
    out.push_str("end\n");
    out.push_str("return extras\n");
    out
}

/// Renders `pricebook_extras.lua` deterministically (datasets sorted by key, `item_ids` sorted & deduplicated).
pub fn render_extras_lua(extras: &ExtrasOut) -> String {
    render_extras_lua_with_header(
        "-- Generated by agio-sync. Deterministic export; do not edit manually.",
        extras,
    )
}

/// Renders the empty placeholder `pricebook_extras.lua` stub for when the file does not exist yet.
pub fn render_extras_stub() -> String {
    let stub = ExtrasOut {
        schema: "agio_vault.extras".to_owned(),
        schema_version: EXTRAS_SCHEMA_VERSION,
        updated_at: None,
        datasets: BTreeMap::new(),
    };
    render_extras_lua_with_header(EXTRAS_STUB_MARKER, &stub)
}

/// Writes `pricebook_extras.lua` atomically when its content changes, and persists `extras_etag` in `.etag-state.json`.
pub fn write_extras_lua(
    layout: &OutputLayout,
    extras: &ExtrasOut,
    etag: Option<&str>,
    logger: &Logger,
    trace: &TraceContext,
) -> Result<bool, WriterError> {
    let output_dir = layout.root();
    let path = layout.path(AddonFile::Extras);
    let text = render_extras_lua(extras);
    let file_written = if fs::read_to_string(&path).is_ok_and(|current| current == text) {
        false
    } else {
        atomic_write(&path, text.as_bytes(), logger, trace)?;
        true
    };

    let clean_etag = etag
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned);
    let mut state = load_etag_state(output_dir)?;
    if state.extras_etag != clean_etag {
        state.extras_etag = clean_etag;
        let state_path = output_dir.join(ETAG_STATE_FILENAME);
        let state_bytes =
            serde_json::to_vec_pretty(&state).map_err(|source| WriterError::Json {
                path: state_path.clone(),
                source,
            })?;
        atomic_write(&state_path, &state_bytes, logger, trace)?;
    }

    Ok(file_written)
}

/// Creates the placeholder `pricebook_extras.lua` stub only if the file does not already exist.
pub fn ensure_extras_stub(
    layout: &OutputLayout,
    logger: &Logger,
    trace: &TraceContext,
) -> Result<bool, WriterError> {
    let path = layout.path(AddonFile::Extras);
    if path.exists() {
        return Ok(false);
    }
    atomic_write(&path, render_extras_stub().as_bytes(), logger, trace)?;
    Ok(true)
}

/// The state key of one house in `houses_etags`: the house is the server's single house of the faction.
pub fn houses_state_key(region: &str, ruleset: &str, faction: &str) -> String {
    format!("{region}/{ruleset}/{faction}")
}

/// One house of `pricebook_houses.lua`: the pricebook body of that house, as the server sent it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HouseEntry {
    pub as_of_date: Option<String>,
    pub external_key: String,
    pub label: Option<String>,
    pub columns: Vec<String>,
    pub data: BTreeMap<String, Vec<Number>>,
}

impl HouseEntry {
    pub fn from_pricebook(book: &PricebookOut) -> Self {
        Self {
            as_of_date: book.as_of_date.clone(),
            external_key: book.series.external_key.clone(),
            label: book.series.label.clone(),
            columns: book.items.columns.clone(),
            data: book.items.data.clone(),
        }
    }
}

/// Renders `pricebook_houses.lua`: the houses that have data, in the order of [`HOUSE_FACTIONS`]. A house with no
/// data is absent from `houses` and therefore from the table. Values are written as the server sent them, `0` included.
/// Each house is marked `packed = true` and its rows are packed strings (see [`write_lua_item_map`]). The whole file
/// and the addon-facing copy share this renderer: the bridge cuts the addon's copy out of the whole file as text.
pub fn render_houses_lua(
    region: &str,
    ruleset: &str,
    houses: &BTreeMap<String, HouseEntry>,
) -> String {
    let mut out = String::with_capacity(512);
    out.push_str("-- Generated by agio-sync. Deterministic export; do not edit manually.\n");
    out.push_str("local _, ns = ...\n");
    out.push_str("local book = {\n");
    let _ = writeln!(out, "  schema = {},", lua_string(HOUSES_SCHEMA));
    let _ = writeln!(out, "  schema_version = {HOUSES_SCHEMA_VERSION},");
    let _ = writeln!(out, "  region = {},", lua_string(region));
    let _ = writeln!(out, "  ruleset = {},", lua_string(ruleset));
    out.push_str("  houses = {\n");
    for faction in HOUSE_FACTIONS {
        let Some(house) = houses.get(faction) else {
            continue;
        };
        let _ = writeln!(out, "    {faction} = {{");
        match &house.as_of_date {
            Some(date) => {
                let _ = writeln!(out, "      as_of_date = {},", lua_string(date));
            }
            None => out.push_str("      as_of_date = nil,\n"),
        }
        let _ = writeln!(
            out,
            "      external_key = {},",
            lua_string(&house.external_key)
        );
        match &house.label {
            Some(label) => {
                let _ = writeln!(out, "      label = {},", lua_string(label));
            }
            None => out.push_str("      label = nil,\n"),
        }
        out.push_str("      packed = true,\n");
        write_lua_string_array(&mut out, "      ", "columns", &house.columns);
        out.push_str("      data = {\n");
        write_lua_item_map(&mut out, "        ", &house.data);
        out.push_str("      },\n");
        out.push_str("    },\n");
    }
    out.push_str("  },\n");
    out.push_str("}\n");
    out.push_str("if type(ns) == \"table\" then\n");
    out.push_str("  ns.PricebookHouses = book\n");
    out.push_str("end\n");
    out.push_str("return book\n");
    out
}

/// The houses file of one region and ruleset: `pricebook_houses_<region>_<ruleset>.lua`. Every ruleset has its own
/// file, so a sync of one ruleset never overwrites the houses of another (the bug that left the published houses empty).
/// The bridge publishes these files and the app writes the one of its own scope as [`HOUSES_FILENAME`].
pub fn houses_file_name(region: &str, ruleset: &str) -> String {
    format!(
        "pricebook_houses_{}_{}.lua",
        safe_key(region),
        safe_key(ruleset)
    )
}

/// Writes `pricebook_houses_<region>_<ruleset>.lua` atomically when its content changes. Returns whether it was written.
pub fn write_houses_lua(
    output_dir: &Path,
    region: &str,
    ruleset: &str,
    houses: &BTreeMap<String, HouseEntry>,
    logger: &Logger,
    trace: &TraceContext,
) -> Result<bool, WriterError> {
    let path = output_dir.join(houses_file_name(region, ruleset));
    write_if_changed(
        &path,
        &render_houses_lua(region, ruleset, houses),
        logger,
        trace,
    )
}

/// The factions the addon-facing houses file leaves out. In the split layout the active house is one of them: the addon
/// answers that house from `pricebook_active.lua`. The others are the houses the player unticked in the addon (see
/// [`house_shown`]). The legacy layout keeps the active house in the file, as the legacy addon reads it from there.
pub fn houses_left_out(
    layout: &OutputLayout,
    active_faction: Option<&str>,
    choice: HouseChoice,
) -> Vec<&'static str> {
    HOUSE_FACTIONS
        .into_iter()
        .filter(|&faction| {
            let hidden_active = layout.is_split() && active_faction == Some(faction);
            hidden_active || !house_shown(faction, active_faction, choice)
        })
        .collect()
}

/// The houses the addon-facing houses file lists: every house except [`houses_left_out`].
pub fn addon_houses(
    houses: &BTreeMap<String, HouseEntry>,
    layout: &OutputLayout,
    active_faction: Option<&str>,
    choice: HouseChoice,
) -> BTreeMap<String, HouseEntry> {
    let left_out = houses_left_out(layout, active_faction, choice);
    houses
        .iter()
        .filter(|(key, _)| !left_out.contains(&key.as_str()))
        .map(|(key, house)| (key.clone(), house.clone()))
        .collect()
}

/// The text of a houses file without the blocks of the given factions (`    horde = {` up to its `    },`). Text
/// without those blocks, or with an unclosed block, comes back unchanged. The bridge uses it on the houses file it
/// downloads.
pub fn houses_text_without(text: &str, factions: &[&str]) -> String {
    let headers: Vec<String> = factions
        .iter()
        .map(|faction| format!("    {faction} = {{"))
        .collect();
    let mut out = String::with_capacity(text.len());
    let mut skipping = false;
    for line in text.split_inclusive('\n') {
        let trimmed = line.trim_end_matches(['\r', '\n']);
        if skipping {
            if trimmed == "    }," {
                skipping = false;
            }
        } else if headers.iter().any(|header| header == trimmed) {
            skipping = true;
        } else {
            out.push_str(line);
        }
    }
    if skipping {
        text.to_owned()
    } else {
        out
    }
}

/// Writes [`HOUSES_FILENAME`] (`pricebook_houses.lua`), the file the addon reads, for the scope of the sync that ran.
/// Called only when that scope has houses: an empty scope never replaces the houses of the scope the addon uses.
/// `active_faction` is the house of `pricebook_active.lua`; `choice` is what the player chose in the addon. See
/// [`addon_houses`].
#[allow(clippy::too_many_arguments)]
pub fn write_active_houses_lua(
    layout: &OutputLayout,
    region: &str,
    ruleset: &str,
    houses: &BTreeMap<String, HouseEntry>,
    active_faction: Option<&str>,
    choice: HouseChoice,
    logger: &Logger,
    trace: &TraceContext,
) -> Result<bool, WriterError> {
    let path = layout.path(AddonFile::Houses);
    let shown = addon_houses(houses, layout, active_faction, choice);
    write_price_file(
        layout.form(),
        &path,
        render_houses_lua(region, ruleset, &shown).as_bytes(),
        logger,
        trace,
    )
}

/// Writes `text` to `path` atomically, unless the file already holds exactly that text. Returns whether it was written.
fn write_if_changed(
    path: &Path,
    text: &str,
    logger: &Logger,
    trace: &TraceContext,
) -> Result<bool, WriterError> {
    if fs::read_to_string(path).is_ok_and(|current| current == text) {
        return Ok(false);
    }
    atomic_write(path, text.as_bytes(), logger, trace)?;
    Ok(true)
}

fn house_cache_path(output_dir: &Path, region: &str, ruleset: &str, faction: &str) -> PathBuf {
    output_dir.join(HOUSES_CACHE_DIR).join(format!(
        "{}_{}_{}.json",
        safe_key(region),
        safe_key(ruleset),
        safe_key(faction)
    ))
}

/// The raw body last received for a house, or `None` when nothing is cached for it.
pub fn read_house_cache(
    output_dir: &Path,
    region: &str,
    ruleset: &str,
    faction: &str,
) -> Result<Option<Vec<u8>>, WriterError> {
    let path = house_cache_path(output_dir, region, ruleset, faction);
    match fs::read(&path) {
        Ok(bytes) => Ok(Some(bytes)),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(source) => Err(WriterError::Io { path, source }),
    }
}

pub fn write_house_cache(
    output_dir: &Path,
    region: &str,
    ruleset: &str,
    faction: &str,
    raw_json: &[u8],
    logger: &Logger,
    trace: &TraceContext,
) -> Result<(), WriterError> {
    atomic_write(
        &house_cache_path(output_dir, region, ruleset, faction),
        raw_json,
        logger,
        trace,
    )
}

/// Removes the cached body of a house. A missing file is not an error.
pub fn remove_house_cache(
    output_dir: &Path,
    region: &str,
    ruleset: &str,
    faction: &str,
) -> Result<(), WriterError> {
    let path = house_cache_path(output_dir, region, ruleset, faction);
    match fs::remove_file(&path) {
        Ok(()) => Ok(()),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(source) => Err(WriterError::Io { path, source }),
    }
}

/// The series of a rendered active file, read from the header of its series table (`faction` and `external_key`).
/// `None` when the text has no such header.
pub fn active_file_series(text: &str) -> Option<(String, String)> {
    let faction = lua_header_string(text, "faction")?;
    let external_key = lua_header_string(text, "external_key")?;
    Some((faction, external_key))
}

/// Whether `path` holds a rendered active pricebook with at least one item row (and is not missing or an empty
/// placeholder stub such as those shipped in addon packages).
pub fn active_file_has_data(path: &Path) -> bool {
    let Ok(text) = fs::read_to_string(path) else {
        return false;
    };
    active_text_has_data(&text)
}

/// Pure check on the contents of `pricebook_active.lua` (see [`active_file_has_data`]).
pub fn active_text_has_data(text: &str) -> bool {
    if active_file_series(text).is_none() || !text.contains("ns.PricebookData") {
        return false;
    }
    if has_compact_table(text) {
        // A broken compact table has no data that the addon can read.
        return compact_row_count(text, TableKind::Prices).is_ok_and(|rows| rows > 0);
    }
    let mut in_data = false;
    for line in text.lines() {
        let trimmed = line.trim();
        if !in_data {
            if trimmed == "data = {" {
                in_data = true;
            }
            continue;
        }
        if trimmed == "}," || trimmed == "}" {
            return false;
        }
        if trimmed.starts_with('[') {
            return true;
        }
    }
    false
}

/// Whether `path` holds a rendered houses file written by Agio Sync (and is not missing or an empty placeholder stub).
pub fn houses_file_has_data(path: &Path) -> bool {
    let Ok(text) = fs::read_to_string(path) else {
        return false;
    };
    houses_text_has_data(&text)
}

/// Pure check on the contents of `pricebook_houses.lua` (see [`houses_file_has_data`]).
pub fn houses_text_has_data(text: &str) -> bool {
    text.contains("ns.PricebookHouses")
        && text.contains(&format!("schema = \"{HOUSES_SCHEMA}\""))
        && text.contains("region =")
        && (!has_compact_table(text) || compact_row_count(text, TableKind::Prices).is_ok())
}

/// The value of a string field of the series table, as [`render_lua`] writes it (`    field = "value",`). The value is
/// taken as it is, without unescaping: the series keys of the server are plain text.
pub(crate) fn lua_header_string(text: &str, field: &str) -> Option<String> {
    let prefix = format!("    {field} = \"");
    let line = text
        .lines()
        .find_map(|line| line.strip_prefix(prefix.as_str()))?;
    line.strip_suffix("\",").map(str::to_owned)
}

/// The raw Lua of a saved series body. `None` when the body is not a price book.
pub(crate) fn render_series_json(raw_json: &[u8]) -> Option<String> {
    serde_json::from_slice::<PricebookOut>(raw_json)
        .ok()
        .map(|book| render_lua(&book))
}

/// Re-renders the addon-facing copies of one saved series from its raw JSON (`<stem>.json`) in the current format. Only the
/// files whose content changes are written, and their paths are returned: the active file, and in the legacy layout the
/// per-series `.lua` copy when it exists. `Ok(None)` when the JSON is missing or is not a price book: the caller then asks
/// the Vault for the series again.
pub fn rerender_series_lua(
    layout: &OutputLayout,
    stem: &str,
    logger: &Logger,
    trace: &TraceContext,
) -> Result<Option<Vec<PathBuf>>, WriterError> {
    let json_path = layout.root().join(format!("{stem}.json"));
    let raw = match fs::read(&json_path) {
        Ok(raw) => raw,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(source) => {
            return Err(WriterError::Io {
                path: json_path,
                source,
            })
        }
    };
    let Ok(book) = serde_json::from_slice::<PricebookOut>(&raw) else {
        return Ok(None);
    };

    let text = render_lua(&book);
    let mut written = Vec::new();
    let active = layout.path(AddonFile::Active);
    if write_price_file(layout.form(), &active, text.as_bytes(), logger, trace)? {
        written.push(active);
    }
    if !layout.is_split() {
        let copy = layout.root().join(format!("{stem}.lua"));
        if copy.is_file() && write_if_changed(&copy, &text, logger, trace)? {
            written.push(copy);
        }
    }
    Ok(Some(written))
}

/// What re-rendering the houses files from the house cache did.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct HousesRerender {
    /// The houses files whose content changed: the whole file of the scope and `pricebook_houses.lua`.
    pub files: Vec<String>,
    /// The houses whose cached body is not a price book, as `(faction, error)`. They are left out of the files.
    pub unreadable: Vec<(String, String)>,
}

/// Re-renders the houses files of one region and ruleset from the house cache (`.houses`) in the current format: the whole
/// file `pricebook_houses_<region>_<ruleset>.lua` and the addon-facing `pricebook_houses.lua`. It needs no request. A house
/// with no cached body is left out, as a sync leaves it out.
pub fn rerender_houses_from_cache(
    layout: &OutputLayout,
    region: &str,
    ruleset: &str,
    active_faction: Option<&str>,
    choice: HouseChoice,
    logger: &Logger,
    trace: &TraceContext,
) -> Result<HousesRerender, WriterError> {
    let mut out = HousesRerender::default();
    let mut houses = BTreeMap::new();
    for faction in HOUSE_FACTIONS {
        let Some(raw) = read_house_cache(layout.root(), region, ruleset, faction)? else {
            continue;
        };
        match serde_json::from_slice::<PricebookOut>(&raw) {
            Ok(book) => {
                houses.insert(faction.to_owned(), HouseEntry::from_pricebook(&book));
            }
            Err(err) => out.unreadable.push((faction.to_owned(), err.to_string())),
        }
    }
    if houses.is_empty() {
        return Ok(out);
    }

    if write_houses_lua(layout.root(), region, ruleset, &houses, logger, trace)? {
        out.files.push(houses_file_name(region, ruleset));
    }
    if write_active_houses_lua(
        layout,
        region,
        ruleset,
        &houses,
        active_faction,
        choice,
        logger,
        trace,
    )? {
        out.files.push(HOUSES_FILENAME.to_owned());
    }
    Ok(out)
}

/// Writes `.etag-state.json` atomically. Used where a sync changes only the state, not a series file.
pub fn write_etag_state(
    output_dir: &Path,
    state: &EtagStateFile,
    logger: &Logger,
    trace: &TraceContext,
) -> Result<(), WriterError> {
    let path = output_dir.join(ETAG_STATE_FILENAME);
    let bytes = serde_json::to_vec_pretty(state).map_err(|source| WriterError::Json {
        path: path.clone(),
        source,
    })?;
    atomic_write(&path, &bytes, logger, trace)
}

/// A logger that discards its lines, for the unit tests of the writers.
#[cfg(test)]
fn quiet_logger() -> Logger {
    Logger::with_writer(Box::new(std::io::sink()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api::{PricebookItemsOut, PricebookSeriesOut};
    use std::io;
    use std::sync::{Arc, Mutex};

    /// Decodes the `\\ddd` decimal escapes of a rendered Lua string literal into the bytes it denotes.
    fn lua_string_bytes(literal: &str) -> Vec<u8> {
        let inner = literal
            .strip_prefix('"')
            .and_then(|s| s.strip_suffix('"'))
            .expect("quoted");
        let mut out = Vec::new();
        let mut chars = inner.chars().peekable();
        while let Some(c) = chars.next() {
            if c != '\\' {
                let mut buf = [0u8; 4];
                out.extend_from_slice(c.encode_utf8(&mut buf).as_bytes());
                continue;
            }
            let digits: String = (0..3).filter_map(|_| chars.next()).collect();
            out.push(digits.parse::<u8>().expect("decimal escape"));
        }
        out
    }

    #[test]
    fn control_characters_above_ascii_are_escaped_as_their_utf8_bytes() {
        // U+0085 is the two bytes C2 85 in UTF-8. The Lua string must hold those bytes, not the lone byte 0x85.
        let rendered = lua_string("a\u{0085}b\u{009F}");
        assert_eq!(rendered, "\"a\\194\\133b\\194\\159\"");
        assert_eq!(lua_string_bytes(&rendered), "a\u{0085}b\u{009F}".as_bytes());
        // ASCII control characters keep their one-byte decimal escape.
        assert_eq!(lua_string("\u{0001}\u{007F}"), "\"\\001\\127\"");
        // Ordinary non-ASCII text is written as it is.
        assert_eq!(lua_string("\u{00E9}"), "\"\u{00E9}\"");
    }

    #[derive(Clone)]
    struct SharedBuffer(Arc<Mutex<Vec<u8>>>);

    impl io::Write for SharedBuffer {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            self.0
                .lock()
                .map_err(|_| io::Error::other("mutex poisoned"))?
                .extend_from_slice(buf);
            Ok(buf.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn a_failed_atomic_write_leaves_no_temporary_file_behind() {
        let dir =
            std::env::temp_dir().join(format!("agio_sync_core_atomic_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("output dir");
        // A directory at the target makes the final rename fail.
        let target = dir.join("pricebook_active.lua");
        fs::create_dir_all(&target).expect("blocking directory");

        let logger = Logger::with_writer(Box::new(io::sink()));
        let result = atomic_write(&target, b"synthetic", &logger, &TraceContext::new());
        assert!(result.is_err(), "a rename onto a directory must fail");

        let leftovers: Vec<String> = fs::read_dir(&dir)
            .expect("read dir")
            .filter_map(Result::ok)
            .map(|entry| entry.file_name().to_string_lossy().into_owned())
            .filter(|name| name.ends_with(".tmp"))
            .collect();
        assert!(
            leftovers.is_empty(),
            "temporary files left behind: {leftovers:?}"
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn an_unreadable_etag_state_is_logged_and_reads_as_no_sync() {
        let dir = std::env::temp_dir().join(format!("agio_sync_core_state_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("output dir");
        fs::write(dir.join(ETAG_STATE_FILENAME), b"{ not json").expect("corrupt state");

        let buf = Arc::new(Mutex::new(Vec::new()));
        let logger = Logger::with_writer(Box::new(SharedBuffer(Arc::clone(&buf))));
        let trace = TraceContext::new();
        assert_eq!(latest_sync_unix(&dir, &logger, &trace), 0);

        let raw = String::from_utf8(buf.lock().expect("lock").clone()).expect("utf8");
        assert!(raw.contains(r#""level":"warn""#), "{raw}");
        assert!(
            raw.contains(r#""message":"etag_state_load_failed""#),
            "{raw}"
        );
        assert!(
            raw.contains(&format!(r#""trace_id":"{}""#, trace.trace_id)),
            "{raw}"
        );
        let _ = fs::remove_dir_all(&dir);
    }

    fn int(value: i64) -> Number {
        Number::from(value)
    }

    fn decimal(value: f64) -> Number {
        Number::from_f64(value).expect("finite decimal")
    }

    /// Reads the packed item rows of a rendered file back: `[key] = "a,b,c",` becomes `key -> ["a", "b", "c"]`. An empty
    /// string is one empty field of zero length, read back as no fields.
    fn read_packed_rows(lua: &str) -> BTreeMap<String, Vec<String>> {
        let mut rows = BTreeMap::new();
        for line in lua.lines() {
            let Some(rest) = line.trim_start().strip_prefix('[') else {
                continue;
            };
            let Some((key, value)) = rest.split_once("] = ") else {
                continue;
            };
            let Some(packed) = value.strip_suffix(',').and_then(|v| v.strip_prefix('"')) else {
                continue;
            };
            let packed = packed.strip_suffix('"').expect("closing quote");
            let key = key.trim_matches('"').to_owned();
            let fields = if packed.is_empty() {
                Vec::new()
            } else {
                packed.split(',').map(str::to_owned).collect()
            };
            rows.insert(key, fields);
        }
        rows
    }

    #[test]
    fn packed_active_rows_keep_decimals_empty_rows_and_short_rows() {
        let mut items_data = BTreeMap::new();
        items_data.insert("1".to_owned(), vec![int(5), decimal(3.25), int(12345)]);
        items_data.insert("2".to_owned(), vec![decimal(0.0)]);
        items_data.insert("3".to_owned(), Vec::new());
        items_data.insert("abc".to_owned(), vec![int(7), decimal(0.5)]);
        let book = PricebookOut {
            schema: "agio_vault.pricebook".to_owned(),
            schema_version: 2,
            series: PricebookSeriesOut {
                region: "us".to_owned(),
                ruleset: "normal".to_owned(),
                faction: "horde".to_owned(),
                external_key: "blizzard:2:114".to_owned(),
                label: None,
            },
            as_of_date: None,
            no_value: 0,
            items: PricebookItemsOut {
                columns: vec![
                    "lowest".to_owned(),
                    "typical".to_owned(),
                    "salesPerDay".to_owned(),
                ],
                data: items_data,
            },
        };

        let lua = render_lua(&book);
        assert!(lua.contains("  items = {\n    packed = true,\n    columns = {"));
        assert!(lua.contains("    data = {\n      [1] = \"5,3.25,12345\",\n"));
        assert!(lua.contains("      [2] = \"0.0\",\n"));
        assert!(lua.contains("      [3] = \"\",\n"));
        assert!(lua.contains("      [\"abc\"] = \"7,0.5\",\n"));
        assert!(!lua.contains("] = {"), "no row is a table any more");

        let rows = read_packed_rows(&lua);
        assert_eq!(
            rows.get("1"),
            Some(&vec!["5".to_owned(), "3.25".to_owned(), "12345".to_owned()])
        );
        assert_eq!(rows.get("2"), Some(&vec!["0.0".to_owned()]));
        assert_eq!(rows.get("3"), Some(&Vec::new()));
        assert_eq!(
            rows.get("abc"),
            Some(&vec!["7".to_owned(), "0.5".to_owned()])
        );
    }

    #[test]
    fn safe_key_replaces_windows_unsafe_chars() {
        assert_eq!(safe_key("forever_ah:5"), "forever_ah_5");
        assert_eq!(safe_key("primary"), "primary");
        assert_eq!(
            output_stem("us", "normal", "horde", "forever_ah:5"),
            "pricebook_us_normal_horde_forever_ah_5"
        );
    }

    #[test]
    fn render_lua_is_deterministic_and_sorted_numerically() {
        let mut items_data = BTreeMap::new();
        items_data.insert(
            "10000".to_owned(),
            vec![
                int(500),
                int(600),
                int(550),
                decimal(0.0),
                int(0),
                int(20790),
                int(600),
            ],
        );
        items_data.insert(
            "2589".to_owned(),
            vec![
                int(1234),
                int(1300),
                int(1250),
                decimal(4.5),
                int(0),
                int(20790),
                int(1300),
            ],
        );

        let book = PricebookOut {
            schema: "agio_vault.pricebook".to_owned(),
            schema_version: 2,
            series: PricebookSeriesOut {
                region: "us".to_owned(),
                ruleset: "normal".to_owned(),
                faction: "horde".to_owned(),
                external_key: "forever_ah:5".to_owned(),
                label: Some("Horde \"Main\" House".to_owned()),
            },
            as_of_date: Some("2026-11-23".to_owned()),
            no_value: 0,
            items: PricebookItemsOut {
                columns: vec![
                    "lowest".to_owned(),
                    "typical".to_owned(),
                    "longTerm".to_owned(),
                    "salesPerDay".to_owned(),
                    "listings".to_owned(),
                    "asOfDay".to_owned(),
                    "recent".to_owned(),
                ],
                data: items_data,
            },
        };

        let lua_a = render_lua(&book);
        let lua_b = render_lua(&book);
        assert_eq!(lua_a, lua_b);

        let pos_2589 = lua_a.find("[2589] =").expect("2589 present");
        let pos_10000 = lua_a.find("[10000] =").expect("10000 present");
        assert!(
            pos_2589 < pos_10000,
            "2589 must sort numerically before 10000"
        );
        assert!(lua_a.contains(r#"label = "Horde \"Main\" House","#));
        assert!(lua_a.contains("    packed = true,\n    columns = {"));
        assert!(lua_a.contains("[2589] = \"1234,1300,1250,4.5,0,20790,1300\","));
        assert!(lua_a.contains("[10000] = \"500,600,550,0.0,0,20790,600\","));
        assert!(
            !lua_a.contains("= { 1234"),
            "rows are packed strings, not tables"
        );
        assert!(!lua_a.contains("history"));
        assert!(lua_a.contains("schema_version = 2,"));
        assert!(lua_a.starts_with("-- Generated by agio-sync."));
    }

    #[test]
    fn render_status_lua_exposes_addon_namespace_and_return_table() {
        let status = ClientStatus {
            state: "running",
            mode: "interval",
            interval_seconds: 900,
            last_check_unix: 1_796_178_000,
            last_check_utc: "2026-12-02T03:00:00Z".to_owned(),
            last_sync_unix: 1_796_177_100,
            last_result: "not_modified",
            houses_synced: 0,
            houses_not_modified: 1,
            houses_failed: 0,
        };
        let lua = render_status_lua(&status);
        assert!(lua.contains("local _, ns = ..."));
        assert!(lua.contains("schema = \"pricebook.client_status\""));
        assert!(lua.contains("state = \"running\""));
        assert!(lua.contains("mode = \"interval\""));
        assert!(lua.contains("interval_seconds = 900"));
        assert!(lua.contains("last_check_unix = 1796178000"));
        assert!(lua.contains("last_sync_unix = 1796177100"));
        assert!(lua.contains("last_result = \"not_modified\""));
        assert!(lua.contains("ns.PricebookClientStatus = status"));
        assert!(lua.ends_with("return status\n"));
    }
}

#[cfg(test)]
mod history_tests {
    use super::*;

    fn packed(hour: i64, lowest: i64) -> String {
        format!("{hour},{lowest},{},3|{},{lowest},2", lowest + 1, hour / 24)
    }

    fn read_back(lua: &str) -> BTreeMap<u64, String> {
        let mut out = BTreeMap::new();
        for line in lua.lines() {
            let Some(rest) = line.trim_start().strip_prefix('[') else {
                continue;
            };
            let Some((id, value)) = rest.split_once("] = ") else {
                continue;
            };
            let Ok(id) = id.parse::<u64>() else {
                continue;
            };
            let value = value.trim_end_matches(',');
            let value = value.trim_start_matches('"').trim_end_matches('"');
            out.insert(id, value.to_owned());
        }
        out
    }

    #[test]
    fn same_data_gives_the_same_bytes_sorted_by_item_id() {
        let mut items = BTreeMap::new();
        items.insert(10000, packed(480_000, 5));
        items.insert(2589, packed(480_001, 7));
        let series = HistorySeries {
            region: "us",
            ruleset: "normal",
            faction: "horde",
        };
        let a = render_history_lua(Some(series), Some("2026-12-02"), true, &items);
        let b = render_history_lua(Some(series), Some("2026-12-02"), true, &items);
        assert_eq!(a, b);
        assert!(a.find("[2589] =").expect("present") < a.find("[10000] =").expect("present"));
        assert!(a.contains("ns.PricebookHistory = history"));
        assert!(a.contains("schema = \"agio_vault.history\""));
        assert!(a.contains("all_items = true,"));
        assert!(a.contains("region = \"us\""));
    }

    #[test]
    fn all_items_flag_is_written_as_false_and_true() {
        let items = BTreeMap::new();
        let off = render_history_lua(None, None, false, &items);
        let on = render_history_lua(None, None, true, &items);
        assert!(off.contains("  all_items = false,\n"));
        assert!(on.contains("  all_items = true,\n"));
    }

    #[test]
    fn file_reads_back_as_the_packed_strings() {
        let mut items = BTreeMap::new();
        let first = packed(480_000, 5);
        items.insert(2589, first.clone());
        let lua = render_history_lua(None, None, false, &items);
        let back = read_back(&lua);
        assert_eq!(back.get(&2589), Some(&first));
    }

    #[test]
    fn empty_cache_writes_the_stub_with_no_items() {
        let lua = render_history_lua(None, None, false, &BTreeMap::new());
        assert!(lua.contains("all_items = false,"));
        assert!(lua.contains(
            "items = {
  },"
        ));
        assert!(lua.contains("series = nil"));
        assert!(read_back(&lua).is_empty());
        assert!(lua.ends_with(
            "return history
"
        ));
    }

    #[test]
    fn write_is_skipped_when_the_content_is_unchanged() {
        let dir =
            std::env::temp_dir().join(format!("agio-test-history-lua-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let mut items = BTreeMap::new();
        items.insert(1, packed(1, 1));
        assert!(write_history_lua(
            &OutputLayout::legacy(&dir),
            None,
            None,
            HistoryPolicy {
                range: HistoryRange::Days30,
                all_items: false
            },
            &items,
            &quiet_logger(),
            &TraceContext::new()
        )
        .expect("first write"));
        assert!(!write_history_lua(
            &OutputLayout::legacy(&dir),
            None,
            None,
            HistoryPolicy {
                range: HistoryRange::Days30,
                all_items: false
            },
            &items,
            &quiet_logger(),
            &TraceContext::new()
        )
        .expect("same content"));
        assert!(write_history_lua(
            &OutputLayout::legacy(&dir),
            None,
            None,
            HistoryPolicy {
                range: HistoryRange::Days30,
                all_items: true
            },
            &items,
            &quiet_logger(),
            &TraceContext::new()
        )
        .expect("all_items changed"));
        items.insert(2, packed(2, 2));
        assert!(write_history_lua(
            &OutputLayout::legacy(&dir),
            None,
            None,
            HistoryPolicy {
                range: HistoryRange::Days30,
                all_items: true
            },
            &items,
            &quiet_logger(),
            &TraceContext::new()
        )
        .expect("changed"));
        let on_disk = fs::read_to_string(dir.join(HISTORY_FILENAME)).expect("file");
        assert!(on_disk.contains("all_items = true,"));
        assert_eq!(read_back(&on_disk).len(), 2);
        let _ = fs::remove_dir_all(&dir);
    }
}

#[cfg(test)]
mod houses_tests {
    use super::*;

    const HORDE_BODY: &str = r#"{"schema":"agio_vault.pricebook","schema_version":2,"series":{"region":"us","ruleset":"normal","faction":"horde","external_key":"blizzard:2:114","label":"Horde \"Main\" House"},"as_of_date":"2026-12-08","no_value":0,"items":{"columns":["lowest","typical","longTerm","salesPerDay","listings","asOfDay","recent"],"data":{"2589":[120,150,140,3.5,12,20795,118],"10000":[0,0,0,0,0,20795,0],"7":[5,0,6,0.0,1,20794,5]}}}"#;

    const NEUTRAL_BODY: &str = r#"{"schema":"agio_vault.pricebook","schema_version":2,"series":{"region":"us","ruleset":"normal","faction":"neutral","external_key":"blizzard:2:115","label":null},"as_of_date":"2026-12-07","no_value":0,"items":{"columns":["lowest","typical","longTerm","salesPerDay","listings","asOfDay","recent"],"data":{"2589":[130,160,150,1.25,4,20794,131]}}}"#;

    fn house(body: &str) -> HouseEntry {
        let book: PricebookOut = serde_json::from_str(body).expect("pricebook fixture");
        HouseEntry::from_pricebook(&book)
    }

    fn houses_of(entries: &[(&str, HouseEntry)]) -> BTreeMap<String, HouseEntry> {
        entries
            .iter()
            .map(|(faction, entry)| ((*faction).to_owned(), entry.clone()))
            .collect()
    }

    #[test]
    fn houses_file_has_the_contract_shape_in_faction_order() {
        let houses = houses_of(&[
            ("neutral", house(NEUTRAL_BODY)),
            ("horde", house(HORDE_BODY)),
        ]);
        let lua = render_houses_lua("us", "normal", &houses);

        assert!(lua.starts_with("-- Generated by agio-sync."));
        assert!(lua.contains("local _, ns = ...\nlocal book = {\n"));
        assert!(lua.contains("  schema = \"agio_vault.pricebook_houses\",\n"));
        assert!(lua.contains("  schema_version = 1,\n"));
        assert!(lua.contains("  region = \"us\",\n  ruleset = \"normal\",\n"));
        assert!(lua.contains(concat!(
            "    horde = {\n",
            "      as_of_date = \"2026-12-08\",\n",
            "      external_key = \"blizzard:2:114\",\n",
            "      label = \"Horde \\\"Main\\\" House\",\n",
            "      packed = true,\n",
            "      columns = { \"lowest\", \"typical\", \"longTerm\", \"salesPerDay\", \"listings\", \"asOfDay\", \"recent\" },\n",
            "      data = {\n",
            "        [7] = \"5,0,6,0.0,1,20794,5\",\n",
            "        [2589] = \"120,150,140,3.5,12,20795,118\",\n",
            "        [10000] = \"0,0,0,0,0,20795,0\",\n",
            "      },\n",
            "    },\n",
        )));
        assert!(lua.contains("    neutral = {\n      as_of_date = \"2026-12-07\",\n"));
        assert!(lua.contains("      label = nil,\n"));
        assert!(!lua.contains("alliance"));
        assert!(lua.find("horde = {").expect("horde") < lua.find("neutral = {").expect("neutral"));
        assert!(lua.ends_with(concat!(
            "  },\n",
            "}\n",
            "if type(ns) == \"table\" then\n",
            "  ns.PricebookHouses = book\n",
            "end\n",
            "return book\n",
        )));
    }

    #[test]
    fn a_house_without_data_is_left_out_of_the_table() {
        let only_horde = houses_of(&[("horde", house(HORDE_BODY))]);
        let lua = render_houses_lua("us", "normal", &only_horde);
        assert!(lua.contains("    horde = {\n"));
        assert!(!lua.contains("alliance = {"));
        assert!(!lua.contains("neutral = {"));

        let none = render_houses_lua("us", "normal", &BTreeMap::new());
        assert!(none.contains("  houses = {\n  },\n"));
        assert!(none.ends_with("return book\n"));
    }

    #[test]
    fn zero_is_the_no_value_marker_and_is_written_as_zero() {
        let mut entry = house(HORDE_BODY);
        entry.as_of_date = None;
        let lua = render_houses_lua("us", "normal", &houses_of(&[("horde", entry)]));
        assert!(lua.contains("      as_of_date = nil,\n"));
        assert!(lua.contains("        [10000] = \"0,0,0,0,0,20795,0\",\n"));
        assert!(
            lua.lines()
                .filter(|line| line.starts_with("        ["))
                .all(|line| !line.contains("nil")),
            "no data value becomes nil"
        );
    }

    #[test]
    fn every_house_is_packed_and_its_rows_read_back_as_the_values() {
        let houses = houses_of(&[
            ("horde", house(HORDE_BODY)),
            ("neutral", house(NEUTRAL_BODY)),
        ]);
        let lua = render_houses_lua("us", "normal", &houses);

        assert_eq!(lua.matches("      packed = true,\n").count(), 2);
        assert!(!lua.contains("] = {"), "no row is a table any more");
        assert!(lua.contains("      data = {\n        [7] = \"5,0,6,0.0,1,20794,5\",\n"));
        assert!(lua.contains("        [2589] = \"130,160,150,1.25,4,20794,131\",\n"));

        // The horde house keeps its rows in numeric id order, each one a packed string of its seven columns.
        let horde = lua.split("    neutral = {").next().expect("horde part");
        assert!(horde.contains(concat!(
            "        [7] = \"5,0,6,0.0,1,20794,5\",\n",
            "        [2589] = \"120,150,140,3.5,12,20795,118\",\n",
            "        [10000] = \"0,0,0,0,0,20795,0\",\n",
        )));
    }

    #[test]
    fn strings_are_escaped_as_lua_string_literals() {
        let mut entry = house(NEUTRAL_BODY);
        entry.label = Some("Horde \"Main\" \\ House\nLine\u{1}".to_owned());
        let lua = render_houses_lua("us", "normal", &houses_of(&[("neutral", entry)]));
        assert!(lua.contains(r#"      label = "Horde \"Main\" \\ House\nLine\001","#));
        assert!(!lua.contains('\u{1}'));
    }

    #[test]
    fn houses_file_is_written_only_when_its_content_changes() {
        let dir = std::env::temp_dir().join(format!("agio-test-houses-lua-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let mut houses = houses_of(&[("horde", house(HORDE_BODY))]);
        assert!(write_houses_lua(
            &dir,
            "us",
            "normal",
            &houses,
            &quiet_logger(),
            &TraceContext::new()
        )
        .expect("first write"));
        assert!(!write_houses_lua(
            &dir,
            "us",
            "normal",
            &houses,
            &quiet_logger(),
            &TraceContext::new()
        )
        .expect("same content"));
        houses.insert("neutral".to_owned(), house(NEUTRAL_BODY));
        assert!(write_houses_lua(
            &dir,
            "us",
            "normal",
            &houses,
            &quiet_logger(),
            &TraceContext::new()
        )
        .expect("changed"));
        let on_disk = fs::read_to_string(dir.join(houses_file_name("us", "normal"))).expect("file");
        assert!(on_disk.contains("    neutral = {\n"));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn house_cache_round_trips_and_removal_is_idempotent() {
        let dir =
            std::env::temp_dir().join(format!("agio-test-houses-cache-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        assert_eq!(
            read_house_cache(&dir, "us", "normal", "horde").expect("read empty"),
            None
        );
        write_house_cache(
            &dir,
            "us",
            "normal",
            "horde",
            HORDE_BODY.as_bytes(),
            &quiet_logger(),
            &TraceContext::new(),
        )
        .expect("write");
        assert_eq!(
            read_house_cache(&dir, "us", "normal", "horde").expect("read"),
            Some(HORDE_BODY.as_bytes().to_vec())
        );
        assert_eq!(
            read_house_cache(&dir, "us", "normal", "alliance").expect("other house"),
            None
        );
        remove_house_cache(&dir, "us", "normal", "horde").expect("remove");
        remove_house_cache(&dir, "us", "normal", "horde").expect("remove again");
        assert_eq!(
            read_house_cache(&dir, "us", "normal", "horde").expect("read removed"),
            None
        );
        assert_eq!(houses_state_key("us", "normal", "horde"), "us/normal/horde");
        let _ = fs::remove_dir_all(&dir);
    }
}

#[cfg(test)]
mod extras_tests {
    use super::*;
    use crate::api::ExtraDatasetOut;

    fn sample_extras() -> ExtrasOut {
        let mut datasets = BTreeMap::new();
        datasets.insert(
            "z_later".to_owned(),
            ExtraDatasetOut {
                version: 1,
                updated_at: "2026-12-03T18:00:00Z".to_owned(),
                item_ids: Some(vec![777]),
                extra_fields: BTreeMap::new(),
            },
        );
        datasets.insert(
            "bis_leveling".to_owned(),
            ExtraDatasetOut {
                version: 1,
                updated_at: "2026-12-03T19:00:00Z".to_owned(),
                item_ids: Some(vec![456, 123, 456]),
                extra_fields: BTreeMap::new(),
            },
        );
        ExtrasOut {
            schema: "agio_vault.extras".to_owned(),
            schema_version: 1,
            updated_at: Some("2026-12-03T19:00:00Z".to_owned()),
            datasets,
        }
    }

    #[test]
    fn render_extras_lua_is_deterministic_and_sorts_keys_and_item_ids() {
        let extras = sample_extras();
        let a = render_extras_lua(&extras);
        let b = render_extras_lua(&extras);
        assert_eq!(a, b);
        assert!(a.contains("schema = \"agio_vault.extras\","));
        assert!(a.contains("schema_version = 1,"));
        assert!(a.contains("updated_at = \"2026-12-03T19:00:00Z\","));
        assert!(a.contains("item_ids = { 123, 456 },"));
        assert!(a.contains("ns.PricebookExtras = extras"));
        assert!(a.ends_with("return extras\n"));
        assert!(
            a.find("bis_leveling =").expect("bis_leveling") < a.find("z_later =").expect("z_later")
        );
    }

    #[test]
    fn ensure_extras_stub_creates_placeholder_only_when_missing() {
        let dir =
            std::env::temp_dir().join(format!("agio-test-extras-stub-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);

        assert!(ensure_extras_stub(
            &OutputLayout::legacy(&dir),
            &quiet_logger(),
            &TraceContext::new()
        )
        .expect("creates stub"));
        let stub = fs::read_to_string(dir.join(EXTRAS_FILENAME)).expect("read stub");
        assert!(stub.starts_with(EXTRAS_STUB_MARKER));
        assert!(stub.contains("updated_at = nil,"));
        assert!(stub.contains("ns.PricebookExtras = extras"));

        assert!(!ensure_extras_stub(
            &OutputLayout::legacy(&dir),
            &quiet_logger(),
            &TraceContext::new()
        )
        .expect("does not overwrite existing"));

        let extras = sample_extras();
        assert!(write_extras_lua(
            &OutputLayout::legacy(&dir),
            &extras,
            Some("W/\"abc\""),
            &quiet_logger(),
            &TraceContext::new()
        )
        .expect("writes real data"));
        assert!(!ensure_extras_stub(
            &OutputLayout::legacy(&dir),
            &quiet_logger(),
            &TraceContext::new()
        )
        .expect("never overwrites real data with stub"));

        let on_disk = fs::read_to_string(dir.join(EXTRAS_FILENAME)).expect("read real");
        assert!(on_disk.contains("item_ids = { 123, 456 },"));
        assert!(!on_disk.contains(EXTRAS_STUB_MARKER));

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn write_extras_lua_persists_etag_and_preserves_existing_series_etags() {
        let dir =
            std::env::temp_dir().join(format!("agio-test-extras-etag-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("mkdir");

        // Pre-existing .etag-state.json without extras_etag must deserialize cleanly.
        fs::write(
            dir.join(ETAG_STATE_FILENAME),
            r#"{"version":1,"series":{"us/normal/horde/primary":{"etag":"W/\"p1\"","as_of_date":null,"synced_at_utc":"2026-12-03T00:00:00Z","bytes":10,"item_count":1}}}"#,
        )
        .expect("seed state");

        let extras = sample_extras();
        assert!(write_extras_lua(
            &OutputLayout::legacy(&dir),
            &extras,
            Some("W/\"ex1\""),
            &quiet_logger(),
            &TraceContext::new()
        )
        .expect("first write"));
        assert!(!write_extras_lua(
            &OutputLayout::legacy(&dir),
            &extras,
            Some("W/\"ex1\""),
            &quiet_logger(),
            &TraceContext::new()
        )
        .expect("same content"));

        let state = load_etag_state(&dir).expect("load state");
        assert_eq!(state.extras_etag.as_deref(), Some("W/\"ex1\""));
        assert_eq!(
            state
                .series
                .get("us/normal/horde/primary")
                .map(|e| e.etag.as_str()),
            Some("W/\"p1\"")
        );

        let _ = fs::remove_dir_all(&dir);
    }
}

#[cfg(test)]
mod split_layout_tests {
    use super::*;
    use chrono::FixedOffset;

    /// Hour key of 1970-04-11 00:00 UTC. The hours of that day are `DAY + h`, all 72 to 49 hours old at `NEWEST`.
    const DAY: i64 = 2_400;
    const NEWEST: i64 = DAY + 72;

    fn utc() -> FixedOffset {
        FixedOffset::east_opt(0).expect("UTC offset")
    }

    fn point(key: i64, lowest: &str, typical: &str, listings: &str) -> String {
        format!("{key},{lowest},{typical},{listings}")
    }

    fn house_entry(item: u64) -> HouseEntry {
        HouseEntry {
            as_of_date: Some("2026-12-16".to_owned()),
            external_key: format!("house-{item}"),
            label: None,
            columns: vec!["lowest".to_owned()],
            data: BTreeMap::from([(item.to_string(), vec![Number::from(item)])]),
        }
    }

    #[test]
    fn split_history_keeps_every_hourly_point_of_the_last_24_hours() {
        let recent: Vec<String> = (NEWEST - 23..=NEWEST)
            .map(|key| point(key, "100", "120", "5"))
            .collect();
        let packed = format!("{}|d1", recent.join(";"));
        assert_eq!(reduce_packed_history(&packed, NEWEST, &utc()), packed);
    }

    #[test]
    fn split_history_merges_older_hours_into_one_point_per_local_6_hour_bucket() {
        // Hours DAY+0 .. DAY+23 are 72 down to 49 hours old: every one is bucketed. Lowest is the minimum, typical is
        // the average rounded to the copper (202.5 -> 203), the key and the listings are the newest of the bucket.
        let hourly: Vec<String> = (0..24)
            .map(|h| {
                point(
                    DAY + h,
                    &(100 + h).to_string(),
                    &(200 + h).to_string(),
                    &h.to_string(),
                )
            })
            .collect();
        let packed = format!("{}|d1", hourly.join(";"));
        let reduced = reduce_packed_history(&packed, NEWEST, &utc());
        assert_eq!(
            reduced,
            format!(
                "{},100,203,5;{},106,209,11;{},112,215,17;{},118,221,23|d1",
                DAY + 5,
                DAY + 11,
                DAY + 17,
                DAY + 23
            )
        );
    }

    #[test]
    fn split_history_buckets_follow_the_local_clock() {
        // UTC hours 3 and 4 share the bucket 00-05 in UTC, but with UTC+02:00 they are local 05:00 and 06:00.
        let packed = format!(
            "{};{}|d",
            point(DAY + 3, "10", "10", "1"),
            point(DAY + 4, "20", "20", "2")
        );
        let in_utc = reduce_packed_history(&packed, NEWEST, &utc());
        let local = FixedOffset::east_opt(2 * 3600).expect("offset");
        let in_plus_two = reduce_packed_history(&packed, NEWEST, &local);
        assert_eq!(in_utc, format!("{},10,15,2|d", DAY + 4));
        assert_eq!(
            in_plus_two,
            format!("{},10,10,1;{},20,20,2|d", DAY + 3, DAY + 4)
        );
    }

    #[test]
    fn split_history_bucket_keeps_empty_fields_empty() {
        let packed = format!(
            "{};{}|d",
            point(DAY, "", "", "7"),
            point(DAY + 1, "", "", "8")
        );
        assert_eq!(
            reduce_packed_history(&packed, NEWEST, &utc()),
            format!("{},,,8|d", DAY + 1)
        );
        let partly = format!(
            "{};{}|d",
            point(DAY, "", "50", "7"),
            point(DAY + 1, "30", "", "8")
        );
        assert_eq!(
            reduce_packed_history(&partly, NEWEST, &utc()),
            format!("{},30,50,8|d", DAY + 1)
        );
    }

    #[test]
    fn split_history_drops_hourly_points_older_than_168_hours_and_keeps_168_exactly() {
        let packed = format!(
            "{};{}|d",
            point(NEWEST - 169, "50", "60", "2"),
            point(NEWEST - 168, "50", "60", "2")
        );
        assert_eq!(
            reduce_packed_history(&packed, NEWEST, &utc()),
            format!("{},50,60,2|d", NEWEST - 168)
        );
    }

    #[test]
    fn split_history_drops_malformed_points_as_the_addon_does() {
        let packed = format!(
            "abc,1,2,3;{};5,1,2;5,1,2,3,4;{};{}|d",
            point(NEWEST - 2, "x", "y", "z"),
            point(NEWEST - 1, "0", "0", ""),
            point(NEWEST - 1, "0", "0", "0"),
        );
        let expected_kept = point(NEWEST - 1, "0", "0", "0");
        assert_eq!(
            reduce_packed_history(&packed, NEWEST, &utc()),
            format!("{expected_kept}|d")
        );
    }

    #[test]
    fn split_history_string_without_a_separator_is_returned_unchanged() {
        assert_eq!(reduce_packed_history("1,2,3,4", NEWEST, &utc()), "1,2,3,4");
    }

    #[test]
    fn split_history_reduces_every_item_of_the_file() {
        let items = BTreeMap::from([(
            7_u64,
            format!(
                "{};{}|d",
                point(NEWEST - 1, "5", "6", "1"),
                point(NEWEST - 30, "9", "9", "1")
            ),
        )]);
        let reduced = reduce_history_items(&items, NEWEST, &utc());
        assert_eq!(reduced.len(), 1);
        let packed = reduced.get(&7).expect("item kept");
        assert!(packed.contains(&point(NEWEST - 1, "5", "6", "1")));
        assert!(packed.ends_with("|d"));
    }

    #[test]
    fn split_houses_addon_file_leaves_out_the_active_house() {
        let addons = std::env::temp_dir().join(format!("agio-split-houses-{}", std::process::id()));
        let _ = fs::remove_dir_all(&addons);
        let addon = addons.join("AddOns").join("Agio");
        fs::create_dir_all(&addon).expect("addon folder");
        fs::create_dir_all(addons.join("AddOns").join(crate::layout::PRICES_FOLDER))
            .expect("prices folder");
        fs::write(
            addons
                .join("AddOns")
                .join(crate::layout::PRICES_FOLDER)
                .join(crate::layout::PRICES_TOC),
            "",
        )
        .expect("toc");
        let layout = OutputLayout::detect(&addon);
        let houses = BTreeMap::from([
            ("horde".to_owned(), house_entry(1)),
            ("alliance".to_owned(), house_entry(2)),
            ("neutral".to_owned(), house_entry(3)),
        ]);

        write_active_houses_lua(
            &layout,
            "us",
            "normal",
            &houses,
            Some("horde"),
            HouseChoice::ALL,
            &quiet_logger(),
            &TraceContext::new(),
        )
        .expect("split");
        let split_file = addons
            .join("AddOns")
            .join(crate::layout::HOUSES_FOLDER)
            .join(HOUSES_FILENAME);
        let text = fs::read_to_string(&split_file).expect("addon houses file");
        assert!(
            !text.contains("    horde = {\n"),
            "the active house is answered by the active file"
        );
        assert!(text.contains("    alliance = {\n"));
        assert!(text.contains("    neutral = {\n"));

        write_active_houses_lua(
            &OutputLayout::legacy(&addon),
            "us",
            "normal",
            &houses,
            Some("horde"),
            HouseChoice::ALL,
            &quiet_logger(),
            &TraceContext::new(),
        )
        .expect("legacy");
        let legacy = fs::read_to_string(addon.join(HOUSES_FILENAME)).expect("legacy houses");
        assert!(
            legacy.contains("    horde = {\n"),
            "the legacy addon reads all three houses"
        );

        let _ = fs::remove_dir_all(&addons);
    }

    #[test]
    fn split_houses_text_without_a_faction_matches_rendering_the_rest() {
        let houses = BTreeMap::from([
            ("horde".to_owned(), house_entry(1)),
            ("alliance".to_owned(), house_entry(2)),
            ("neutral".to_owned(), house_entry(3)),
        ]);
        let rest = BTreeMap::from([
            ("alliance".to_owned(), house_entry(2)),
            ("neutral".to_owned(), house_entry(3)),
        ]);
        let whole = render_houses_lua("us", "normal", &houses);
        assert_eq!(
            houses_text_without(&whole, &["horde"]),
            render_houses_lua("us", "normal", &rest)
        );
        assert_eq!(houses_text_without(&whole, &["pandaren"]), whole);
        let unclosed = "  houses = {\n    horde = {\n      data = {\n";
        assert_eq!(houses_text_without(unclosed, &["horde"]), unclosed);
    }
}

#[cfg(test)]
mod download_tests {
    use super::*;

    const NOW: i64 = 1_800_000_000;
    const NOW_HOUR: i64 = 500_000;
    const TODAY: i64 = 20_833;

    fn pt(key: i64, lowest: i64) -> String {
        format!("{key},{lowest},{},3", lowest + 1)
    }

    fn daily_count(packed: &str) -> usize {
        let (_, daily) = packed.split_once('|').expect("separator");
        daily.split(';').filter(|text| !text.is_empty()).count()
    }

    #[test]
    fn one_day_keeps_the_hourly_points_of_the_last_24_hours_and_no_daily_points() {
        let packed = format!(
            "{};{};{}|{};{}",
            pt(NOW_HOUR, 10),
            pt(NOW_HOUR - 23, 11),
            pt(NOW_HOUR - 50, 9),
            pt(TODAY, 9),
            pt(TODAY - 1, 8)
        );
        assert_eq!(
            limit_packed_history(&packed, HistoryRange::Day1, NOW),
            format!("{};{}|", pt(NOW_HOUR, 10), pt(NOW_HOUR - 23, 11))
        );
    }

    #[test]
    fn seven_days_keeps_the_hourly_part_and_the_daily_points_of_seven_utc_days() {
        let hourly = format!("{};{}", pt(NOW_HOUR, 10), pt(NOW_HOUR - 100, 9));
        let packed = format!(
            "{hourly}|{};{};{}",
            pt(TODAY, 9),
            pt(TODAY - 6, 8),
            pt(TODAY - 7, 7)
        );
        assert_eq!(
            limit_packed_history(&packed, HistoryRange::Days7, NOW),
            format!("{hourly}|{};{}", pt(TODAY, 9), pt(TODAY - 6, 8))
        );
    }

    #[test]
    fn each_longer_range_keeps_its_own_number_of_daily_days() {
        let daily: Vec<String> = (0..90).map(|age| pt(TODAY - age, 5)).collect();
        let packed = format!("{}|{}", pt(NOW_HOUR, 10), daily.join(";"));
        for (range, days) in [
            (HistoryRange::Days14, 14),
            (HistoryRange::Days30, 30),
            (HistoryRange::Days60, 60),
            (HistoryRange::Days90, 90),
        ] {
            let kept = limit_packed_history(&packed, range, NOW);
            assert_eq!(daily_count(&kept), days, "{}", range.code());
            assert!(kept.starts_with(&format!("{}|", pt(NOW_HOUR, 10))));
        }
    }

    #[test]
    fn malformed_daily_points_are_dropped_and_text_without_a_separator_is_unchanged() {
        let packed = format!("{}|x,1,2,3;{}", pt(NOW_HOUR, 10), pt(TODAY, 9));
        assert_eq!(
            limit_packed_history(&packed, HistoryRange::Days30, NOW),
            format!("{}|{}", pt(NOW_HOUR, 10), pt(TODAY, 9))
        );
        assert_eq!(
            limit_packed_history("1,2,3,4", HistoryRange::Day1, NOW),
            "1,2,3,4"
        );
    }

    /// A split addon folder (with the prices folder and its `.toc`) and the legacy layout of the same folder.
    fn layouts(name: &str) -> (PathBuf, OutputLayout, OutputLayout) {
        let root =
            std::env::temp_dir().join(format!("agio-download-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let addon = root.join("AddOns").join("Agio");
        fs::create_dir_all(&addon).expect("addon folder");
        let prices = root.join("AddOns").join(crate::layout::PRICES_FOLDER);
        fs::create_dir_all(&prices).expect("prices folder");
        fs::write(prices.join(crate::layout::PRICES_TOC), "").expect("toc");
        (
            root,
            OutputLayout::detect(&addon),
            OutputLayout::legacy(&addon),
        )
    }

    fn house(item: u64) -> HouseEntry {
        HouseEntry {
            as_of_date: Some("2026-12-16".to_owned()),
            external_key: format!("house-{item}"),
            label: None,
            columns: vec!["lowest".to_owned()],
            data: BTreeMap::from([("1".to_owned(), vec![Number::from(item)])]),
        }
    }

    fn all_houses() -> BTreeMap<String, HouseEntry> {
        BTreeMap::from([
            ("horde".to_owned(), house(1)),
            ("alliance".to_owned(), house(2)),
            ("neutral".to_owned(), house(3)),
        ])
    }

    #[test]
    fn the_houses_left_out_are_the_active_house_in_split_and_the_unticked_ones() {
        let (root, split, legacy) = layouts("left-out");
        assert_eq!(
            houses_left_out(&split, Some("horde"), HouseChoice::default()),
            vec!["horde", "alliance"],
            "the active house, and the other faction off by default"
        );
        assert_eq!(
            houses_left_out(&split, Some("horde"), HouseChoice::ALL),
            vec!["horde"]
        );
        assert_eq!(
            houses_left_out(&legacy, Some("horde"), HouseChoice::default()),
            vec!["alliance"],
            "the legacy file keeps the active house"
        );
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn the_addon_houses_file_drops_the_unticked_houses_and_the_whole_file_keeps_them() {
        let (root, split, _) = layouts("file");
        let none_else = HouseChoice {
            neutral: false,
            other: false,
        };
        let shown = addon_houses(&all_houses(), &split, Some("horde"), none_else);
        assert_eq!(
            shown.keys().map(String::as_str).collect::<Vec<_>>(),
            Vec::<&str>::new()
        );

        write_active_houses_lua(
            &split,
            "us",
            "normal",
            &all_houses(),
            Some("horde"),
            HouseChoice::ALL,
            &quiet_logger(),
            &TraceContext::new(),
        )
        .expect("write");
        let text = fs::read_to_string(split.path(AddonFile::Houses)).expect("addon houses file");
        assert!(text.contains("    alliance = {\n"));
        assert!(text.contains("    neutral = {\n"));
        assert!(!text.contains("    horde = {\n"));

        write_active_houses_lua(
            &split,
            "us",
            "normal",
            &all_houses(),
            Some("horde"),
            HouseChoice::default(),
            &quiet_logger(),
            &TraceContext::new(),
        )
        .expect("rewrite");
        let text = fs::read_to_string(split.path(AddonFile::Houses)).expect("addon houses file");
        assert!(
            !text.contains("    alliance = {\n"),
            "the other faction is off"
        );
        assert!(text.contains("    neutral = {\n"));
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn houses_text_without_several_factions_matches_rendering_the_rest() {
        let whole = render_houses_lua("us", "normal", &all_houses());
        let only_horde = BTreeMap::from([("horde".to_owned(), house(1))]);
        assert_eq!(
            houses_text_without(&whole, &["alliance", "neutral"]),
            render_houses_lua("us", "normal", &only_horde)
        );
        assert_eq!(houses_text_without(&whole, &[]), whole);
    }
}

#[cfg(test)]
mod addon_format_tests {
    use super::*;

    const SAMPLE_JSON: &str = r#"{"schema":"agio_vault.pricebook","schema_version":2,"series":{"region":"us","ruleset":"normal","faction":"horde","external_key":"forever_ah:5","label":null},"as_of_date":"2026-11-23","no_value":0,"items":{"columns":["lowest","typical"],"data":{"2589":[1234,1300],"10000":[500,600]}}}"#;

    fn temp_dir(label: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "agio-test-addon-format-{label}-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("output dir");
        dir
    }

    #[test]
    fn a_state_file_without_addon_format_is_format_1_and_a_new_one_is_current() {
        let legacy: EtagStateFile =
            serde_json::from_str(r#"{"version":1,"series":{}}"#).expect("old state");
        assert_eq!(legacy.addon_format, 1);
        assert_eq!(EtagStateFile::default().addon_format, ADDON_LUA_FORMAT);

        let stored = serde_json::to_string(&EtagStateFile::default()).expect("serialize");
        assert!(stored.contains("\"addon_format\":2"), "{stored}");
    }

    #[test]
    fn the_series_of_a_rendered_active_file_is_read_from_its_header() {
        let book: PricebookOut = serde_json::from_str(SAMPLE_JSON).expect("book");
        let text = render_lua(&book);
        assert_eq!(
            active_file_series(&text),
            Some(("horde".to_owned(), "forever_ah:5".to_owned()))
        );
        assert_eq!(active_file_series("local book = {}\n"), None);
    }

    #[test]
    fn rerender_series_lua_writes_the_packed_active_file_from_the_saved_json() {
        let dir = temp_dir("series");
        fs::write(
            dir.join("pricebook_us_normal_horde_forever_ah_5.json"),
            SAMPLE_JSON,
        )
        .expect("saved json");
        fs::write(dir.join("pricebook_active.lua"), "old table rows\n").expect("old active");
        let layout = OutputLayout::legacy(&dir);

        let written = rerender_series_lua(
            &layout,
            "pricebook_us_normal_horde_forever_ah_5",
            &quiet_logger(),
            &TraceContext::new(),
        )
        .expect("rerender")
        .expect("saved json present");
        assert_eq!(written, vec![dir.join("pricebook_active.lua")]);
        let text = fs::read_to_string(dir.join("pricebook_active.lua")).expect("active");
        assert!(text.contains("    packed = true,\n"));
        assert!(text.contains("[2589] = \"1234,1300\","));

        let again = rerender_series_lua(
            &layout,
            "pricebook_us_normal_horde_forever_ah_5",
            &quiet_logger(),
            &TraceContext::new(),
        )
        .expect("second rerender")
        .expect("saved json present");
        assert!(again.is_empty(), "unchanged content is not written again");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn rerender_series_lua_reports_a_missing_or_unreadable_json_as_none() {
        let dir = temp_dir("series-missing");
        let layout = OutputLayout::legacy(&dir);
        assert_eq!(
            rerender_series_lua(
                &layout,
                "pricebook_absent",
                &quiet_logger(),
                &TraceContext::new()
            )
            .expect("ok"),
            None
        );

        fs::write(dir.join("pricebook_broken.json"), b"{ not a book").expect("broken");
        assert_eq!(
            rerender_series_lua(
                &layout,
                "pricebook_broken",
                &quiet_logger(),
                &TraceContext::new()
            )
            .expect("ok"),
            None
        );
        assert!(
            !dir.join("pricebook_active.lua").exists(),
            "nothing written"
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn active_and_houses_data_checks_reject_empty_addon_stubs() {
        let stub = "-- Placeholder shipped with the addon\nlocal _, ns = ...\nns.PricebookData = { items = { data = {} } }\n";
        assert!(!active_text_has_data(stub));
        assert!(!active_text_has_data(""));

        let houses_stub = "-- Placeholder\nlocal _, ns = ...\nns.PricebookHouses = {}\n";
        assert!(!houses_text_has_data(houses_stub));

        let book: PricebookOut = serde_json::from_str(SAMPLE_JSON).expect("sample");
        let rendered = render_lua(&book);
        assert!(active_text_has_data(&rendered));

        let mut empty_book = book;
        empty_book.items.data.clear();
        assert!(!active_text_has_data(&render_lua(&empty_book)));

        let houses_rendered = render_houses_lua("us", "normal", &BTreeMap::new());
        assert!(houses_text_has_data(&houses_rendered));
    }
}
