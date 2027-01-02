//! Writes the addon-facing price files in the form that the installed addon reads, and converts the files on disk when the
//! addon starts or stops declaring the compact form.
//!
//! The renderers, the Vault's files and the caches of the app are always in the present (raw) form, so checksums and `304`
//! answers work as before. [`write_price_file`] is the last step: it packs the raw bytes when the addon declares the compact
//! form, and compares the result with the file before it writes. A table that does not fit stays raw, with a warning.
//!
//! [`convert_price_files`] needs no request: a raw file is packed from its own text, and a compact file gets back the raw
//! bytes it was made from, or the same values when those bytes are no longer on this computer.

use crate::compact::{compact_text, expand_text, has_compact_table, has_raw_table, TableKind};
use crate::layout::{AddonFile, OutputLayout, PriceForm};
use crate::logging::{Logger, TraceContext};
use crate::manifest::check_addon_compat;
use crate::realms::{
    has_realms_addon, realm_active_cache_path, realm_houses_cache_path, rewrite_houses_for_slot,
    slot_file_name, MAX_REALM_SLOTS, REALMS_FOLDER,
};
use crate::writer::{
    atomic_write, houses_file_name, houses_text_without, lua_header_string, output_stem,
    render_series_json, WriterError, ADDON_LUA_FORMAT, HOUSE_FACTIONS,
};
use serde_json::json;
use std::borrow::Cow;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Instant, SystemTime};

/// Where the raw bytes of the active file are kept, in the addon folder, when nothing else on this computer has them (the
/// split layout has no per-series copy). With them, an addon that goes back to the raw files needs no download.
const RAW_COPY_DIR: &str = ".raw";

fn elapsed_ms(started: Instant) -> u64 {
    u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX)
}

fn kind_of(file_name: &str) -> TableKind {
    if file_name == AddonFile::History.file_name() {
        TableKind::History
    } else {
        TableKind::Prices
    }
}

fn name_of(path: &Path) -> String {
    path.file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_default()
}

/// The bytes to write for a price file: the raw ones, or their compact form. A table with no safe compact form stays raw
/// and is logged.
pub fn price_file_bytes<'a>(
    form: PriceForm,
    file_name: &str,
    raw: &'a [u8],
    logger: &Logger,
    trace: &TraceContext,
) -> Cow<'a, [u8]> {
    if form == PriceForm::Raw {
        return Cow::Borrowed(raw);
    }
    let started = Instant::now();
    let text = match std::str::from_utf8(raw) {
        Ok(text) => text,
        Err(err) => {
            logger.warn(
                "writer",
                "price_table_left_raw",
                trace,
                elapsed_ms(started),
                json!({ "file": file_name, "reason": "encoding", "error": err.to_string() }),
            );
            return Cow::Borrowed(raw);
        }
    };
    let compacted = compact_text(text, kind_of(file_name));
    for table in &compacted.left_raw {
        logger.warn(
            "writer",
            "price_table_left_raw",
            trace,
            elapsed_ms(started),
            json!({ "file": file_name, "table": table.name, "reason": table.reason.as_str() }),
        );
    }
    if compacted.packed.is_empty() {
        return Cow::Borrowed(raw);
    }
    logger.debug(
        "writer",
        "price_file_packed",
        trace,
        elapsed_ms(started),
        json!({
            "file": file_name,
            "tables": compacted.packed.len(),
            "rows": compacted.packed.iter().map(|table| table.rows).sum::<usize>(),
            "bytes_before": raw.len(),
            "bytes_after": compacted.text.len(),
        }),
    );
    Cow::Owned(compacted.text.into_bytes())
}

/// Whether `packed` is what `raw` becomes in the compact form: the same data in the other form.
fn is_packed_form_of(packed: &[u8], raw: &[u8], kind: TableKind) -> bool {
    let (Ok(packed), Ok(raw)) = (std::str::from_utf8(packed), std::str::from_utf8(raw)) else {
        return false;
    };
    has_compact_table(packed) && compact_text(raw, kind).text == packed
}

/// Writes the raw bytes of a price file in the given form, atomically, unless the file already holds exactly that. Returns
/// whether it was written. When only the form changes the file keeps its time, because the app shows the time of the active
/// file as the time of the last sync.
pub fn write_price_file(
    form: PriceForm,
    path: &Path,
    raw: &[u8],
    logger: &Logger,
    trace: &TraceContext,
) -> Result<bool, WriterError> {
    let file_name = name_of(path);
    let bytes = price_file_bytes(form, &file_name, raw, logger, trace);
    let current = fs::read(path).ok();
    if current.as_deref() == Some(bytes.as_ref()) {
        return Ok(false);
    }
    let same_data = current.is_some_and(|current| match form {
        PriceForm::Compact => current == raw,
        PriceForm::Raw => is_packed_form_of(&current, raw, kind_of(&file_name)),
    });
    replace_file(path, &bytes, same_data, logger, trace)?;
    Ok(true)
}

/// Swaps the whole file, and keeps its time when `keep_time` is set.
fn replace_file(
    path: &Path,
    bytes: &[u8],
    keep_time: bool,
    logger: &Logger,
    trace: &TraceContext,
) -> Result<(), WriterError> {
    let modified = if keep_time { modified_time(path) } else { None };
    atomic_write(path, bytes, logger, trace)?;
    if let Some(modified) = modified {
        if let Err(err) = set_modified_time(path, modified) {
            logger.warn(
                "writer",
                "price_file_time_not_kept",
                trace,
                0,
                json!({ "file": name_of(path), "error": err.to_string() }),
            );
        }
    }
    Ok(())
}

fn modified_time(path: &Path) -> Option<SystemTime> {
    fs::metadata(path).and_then(|meta| meta.modified()).ok()
}

fn set_modified_time(path: &Path, time: SystemTime) -> std::io::Result<()> {
    fs::File::options()
        .write(true)
        .open(path)?
        .set_modified(time)
}

/// The kept raw copy of the active file of the split layout (see [`RAW_COPY_DIR`]).
pub(crate) fn raw_active_copy_path(layout: &OutputLayout) -> PathBuf {
    layout
        .root()
        .join(RAW_COPY_DIR)
        .join(AddonFile::Active.file_name())
}

/// Removes the raw copy of the active file, once the active file itself is raw again. A missing copy is not an error.
fn remove_raw_active_copy(layout: &OutputLayout, logger: &Logger, trace: &TraceContext) {
    match fs::remove_file(raw_active_copy_path(layout)) {
        Ok(()) => {}
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
        Err(err) => logger.warn(
            "writer",
            "raw_copy_remove_failed",
            trace,
            0,
            json!({ "error": err.to_string() }),
        ),
    }
}

/// What [`convert_price_files`] did.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ConvertReport {
    /// The files that changed form.
    pub converted: Vec<String>,
    /// The files that keep their old form, because they could not be read or written.
    pub failed: Vec<String>,
}

/// One file to bring to the form of the layout.
struct Target {
    path: PathBuf,
    /// The slot of a realm file, counted from 1.
    slot: Option<usize>,
}

fn price_targets(layout: &OutputLayout) -> Vec<Target> {
    let mut targets: Vec<Target> = [AddonFile::Active, AddonFile::Houses]
        .into_iter()
        .map(|file| Target {
            path: layout.path(file),
            slot: None,
        })
        .collect();
    if has_realms_addon(layout.root()) {
        if let Some(addons) = layout.root().parent() {
            targets.extend((1..=MAX_REALM_SLOTS).map(|slot| Target {
                path: addons.join(REALMS_FOLDER).join(slot_file_name(slot)),
                slot: Some(slot),
            }));
        }
    }
    targets
}

/// Whether a file on disk has a table that is not in the form of the layout.
fn needs_conversion(path: &Path, form: PriceForm) -> bool {
    let Ok(text) = fs::read_to_string(path) else {
        return false;
    };
    match form {
        PriceForm::Compact => has_raw_table(&text, kind_of(&name_of(path))),
        PriceForm::Raw => has_compact_table(&text),
    }
}

/// Brings the active file, the houses file and the realm slots on disk to the form of the layout, with no request. It does
/// nothing when they already have it. `cache_root` is the folder of the per-realm caches, when the app has one. A file that
/// cannot be converted stays as it is, with a warning.
pub fn convert_price_files(
    layout: &OutputLayout,
    cache_root: Option<&Path>,
    logger: &Logger,
    trace: &TraceContext,
) -> ConvertReport {
    convert_targets(layout, &price_targets(layout), cache_root, logger, trace)
}

/// [`convert_price_files`] for the history file.
pub fn convert_history_file(
    layout: &OutputLayout,
    logger: &Logger,
    trace: &TraceContext,
) -> ConvertReport {
    let target = Target {
        path: layout.path(AddonFile::History),
        slot: None,
    };
    convert_targets(layout, &[target], None, logger, trace)
}

/// The conversion at the start of a pass of the app, before any request and before a guest's wait. The addon is checked
/// first, as every pass does: a half-installed addon gets nothing. `with_history` is false while something else writes the
/// history file.
pub fn convert_installed_files(
    addon_dir: &Path,
    cache_root: Option<&Path>,
    with_history: bool,
    logger: &Logger,
    trace: &TraceContext,
) -> ConvertReport {
    let layout = OutputLayout::detect(addon_dir);
    let history = layout.path(AddonFile::History);
    let pending = price_targets(&layout)
        .iter()
        .any(|target| needs_conversion(&target.path, layout.form()))
        || (with_history && needs_conversion(&history, layout.form()));
    if !pending {
        return ConvertReport::default();
    }
    if let Err(mismatch) = check_addon_compat(addon_dir, ADDON_LUA_FORMAT, true) {
        logger.warn(
            "writer",
            "price_files_conversion_skipped",
            trace,
            0,
            json!({ "reason": mismatch.reason(), "detail": mismatch.to_string() }),
        );
        return ConvertReport::default();
    }
    let mut report = convert_price_files(&layout, cache_root, logger, trace);
    if with_history {
        let history = convert_history_file(&layout, logger, trace);
        report.converted.extend(history.converted);
        report.failed.extend(history.failed);
    }
    report
}

fn convert_targets(
    layout: &OutputLayout,
    targets: &[Target],
    cache_root: Option<&Path>,
    logger: &Logger,
    trace: &TraceContext,
) -> ConvertReport {
    let started = Instant::now();
    let mut report = ConvertReport::default();
    for target in targets {
        if !needs_conversion(&target.path, layout.form()) {
            continue;
        }
        let file_name = name_of(&target.path);
        match convert_one(layout, target, cache_root, logger, trace) {
            Ok(true) => report.converted.push(file_name),
            // A table that does not fit: the file is already what a write would give.
            Ok(false) => {}
            Err(error) => {
                logger.warn(
                    "writer",
                    "price_file_conversion_failed",
                    trace,
                    elapsed_ms(started),
                    json!({ "file": file_name, "to": layout.form().name(), "error": error }),
                );
                report.failed.push(file_name);
            }
        }
    }
    if layout.form() == PriceForm::Raw && !report.failed.contains(&name_of(&targets[0].path)) {
        remove_raw_active_copy(layout, logger, trace);
    }
    if !report.converted.is_empty() {
        logger.info(
            "writer",
            "price_files_converted",
            trace,
            elapsed_ms(started),
            json!({ "to": layout.form().name(), "files": report.converted }),
        );
    }
    report
}

fn convert_one(
    layout: &OutputLayout,
    target: &Target,
    cache_root: Option<&Path>,
    logger: &Logger,
    trace: &TraceContext,
) -> Result<bool, String> {
    let kind = kind_of(&name_of(&target.path));
    let current = fs::read_to_string(&target.path).map_err(|err| err.to_string())?;
    let sources = raw_sources(layout, target, &current, cache_root);
    let is_active = target.path == layout.path(AddonFile::Active);

    let raw: Cow<'_, str> = match layout.form() {
        PriceForm::Compact => {
            // The bytes of the Vault are about to leave the split layout: keep them when nothing else has them.
            if is_active && layout.is_split() && !has_compact_table(&current) {
                let kept = sources
                    .iter()
                    .any(|source| source().is_some_and(|text| text == current));
                if !kept {
                    atomic_write(
                        &raw_active_copy_path(layout),
                        current.as_bytes(),
                        logger,
                        trace,
                    )
                    .map_err(|err| err.to_string())?;
                }
            }
            Cow::Borrowed(current.as_str())
        }
        PriceForm::Raw => {
            let original = sources
                .iter()
                .filter_map(|source| source())
                .find(|text| compact_text(text, kind).text == current);
            match original {
                Some(text) => Cow::Owned(text),
                None => {
                    logger.info(
                        "writer",
                        "price_file_unpacked",
                        trace,
                        0,
                        json!({ "file": name_of(&target.path) }),
                    );
                    expand_text(&current, kind).map_err(|err| err.to_string())?
                }
            }
        }
    };
    let file_name = name_of(&target.path);
    let bytes = price_file_bytes(layout.form(), &file_name, raw.as_bytes(), logger, trace);
    if bytes.as_ref() == current.as_bytes() {
        return Ok(false);
    }
    // A change of character can place other prices meanwhile: those are newer than the ones read above.
    if !fs::read(&target.path).is_ok_and(|now| now == current.as_bytes()) {
        return Err("the file changed during the conversion".to_owned());
    }
    replace_file(&target.path, &bytes, true, logger, trace).map_err(|err| err.to_string())?;
    Ok(true)
}

type RawSource<'a> = Box<dyn Fn() -> Option<String> + 'a>;

/// The places on this computer that may have the raw text of a file, in the order to try them. The caller proves that a
/// text is the right one by its content, so a source of another day or another house is never used.
fn raw_sources<'a>(
    layout: &'a OutputLayout,
    target: &'a Target,
    current: &'a str,
    cache_root: Option<&'a Path>,
) -> Vec<RawSource<'a>> {
    let mut sources: Vec<RawSource<'a>> = Vec::new();
    if target.path == layout.path(AddonFile::Active) {
        sources.push(Box::new(move || {
            fs::read_to_string(raw_active_copy_path(layout)).ok()
        }));
        let field = |name: &str| lua_header_string(current, name).unwrap_or_default();
        let (region, ruleset, faction) = (field("region"), field("ruleset"), field("faction"));
        let stem = output_stem(&region, &ruleset, &faction, &field("external_key"));
        let copy = layout.root().join(format!("{stem}.lua"));
        sources.push(Box::new(move || fs::read_to_string(&copy).ok()));
        let json_path = layout.root().join(format!("{stem}.json"));
        sources.push(Box::new(move || {
            render_series_json(&fs::read(&json_path).ok()?)
        }));
        if let Some(cache_root) = cache_root {
            sources.push(Box::new(move || {
                fs::read_to_string(realm_active_cache_path(
                    cache_root, &region, &ruleset, &faction,
                ))
                .ok()
            }));
        }
        return sources;
    }
    if kind_of(&name_of(&target.path)) == TableKind::History {
        return sources;
    }
    let field = |name: &str| top_level_string(current, name).unwrap_or_default();
    let (region, ruleset) = (field("region"), field("ruleset"));
    let left_out: Vec<&'static str> = HOUSE_FACTIONS
        .into_iter()
        .filter(|faction| !current.contains(&format!("\n    {faction} = {{")))
        .collect();
    let mut whole_files = vec![layout.root().join(houses_file_name(&region, &ruleset))];
    if let Some(cache_root) = cache_root {
        whole_files.push(realm_houses_cache_path(cache_root, &region, &ruleset));
    }
    for whole in whole_files {
        let left_out = left_out.clone();
        sources.push(Box::new(move || {
            let text = houses_text_without(&fs::read_to_string(&whole).ok()?, &left_out);
            match target.slot {
                Some(slot) => rewrite_houses_for_slot(&text, slot).ok(),
                None => Some(text),
            }
        }));
    }
    sources
}

/// The value of a string field of the book itself (`  field = "value",`).
fn top_level_string(text: &str, field: &str) -> Option<String> {
    let prefix = format!("  {field} = \"");
    let line = text
        .lines()
        .find_map(|line| line.strip_prefix(prefix.as_str()))?;
    line.strip_suffix("\",").map(str::to_owned)
}
