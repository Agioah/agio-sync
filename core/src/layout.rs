//! Where the addon-facing price files go. The addon is split into sibling folders (`Agio_Prices`, `Agio_History`,
//! `Agio_Houses`) next to the legacy `Agio` folder. The new layout is used when `Agio_Prices\Agio_Prices.toc` exists
//! beside the addon folder; otherwise every file stays in the addon folder, as the legacy addon expects.
//!
//! This module is the one place that decides the layout. Every writer and reader of the addon-facing files goes
//! through [`OutputLayout::path`]. The state files (`.etag-state.json`, the per-series JSON and the houses cache) stay
//! in the addon folder, the root, in both layouts.

use crate::compact::COMPACT_FORMAT;
use crate::logging::{Logger, TraceContext};
use crate::manifest::declared_packed_format;
use serde_json::json;
use std::fs;
use std::path::{Path, PathBuf};

/// The folder of the split price addon, a sibling of the legacy `Agio` folder.
pub const PRICES_FOLDER: &str = "Agio_Prices";
/// The table of contents that marks an installed split price addon.
pub const PRICES_TOC: &str = "Agio_Prices.toc";
/// The folder of the split history addon.
pub const HISTORY_FOLDER: &str = "Agio_History";
/// The folder of the split houses addon.
pub const HOUSES_FOLDER: &str = "Agio_Houses";

/// The addon-facing files that move with the layout. The file names are the same in both layouts.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AddonFile {
    /// `pricebook_status.lua`, in the prices folder.
    Status,
    /// `pricebook_active.lua`, in the prices folder.
    Active,
    /// `pricebook_extras.lua`, in the prices folder.
    Extras,
    /// `pricebook_history.lua`, in the history folder.
    History,
    /// `pricebook_houses.lua`, in the houses folder.
    Houses,
}

impl AddonFile {
    /// The file name, the same in both layouts.
    pub fn file_name(self) -> &'static str {
        match self {
            AddonFile::Status => "pricebook_status.lua",
            AddonFile::Active => "pricebook_active.lua",
            AddonFile::Extras => "pricebook_extras.lua",
            AddonFile::History => "pricebook_history.lua",
            AddonFile::Houses => "pricebook_houses.lua",
        }
    }
}

/// The form of the price rows and of the history in the addon-facing files.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PriceForm {
    /// One text per item: the form every addon reads.
    Raw,
    /// The compact form (see [`crate::compact`]), for an addon that declares it.
    Compact,
}

impl PriceForm {
    /// The form for the format that an addon declares. A format this app does not know gets the raw files.
    pub fn for_declared(packed_format: Option<u64>) -> Self {
        if packed_format == Some(COMPACT_FORMAT) {
            Self::Compact
        } else {
            Self::Raw
        }
    }

    /// `"compact"` or `"raw"`, for the logs.
    pub fn name(self) -> &'static str {
        match self {
            Self::Raw => "raw",
            Self::Compact => "compact",
        }
    }
}

/// The folder and the form of the addon files for one addon folder, decided once per sync pass.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OutputLayout {
    root: PathBuf,
    split: bool,
    form: PriceForm,
}

impl OutputLayout {
    /// Decides the layout of `addon_dir` (the legacy `Agio` folder): split when `Agio_Prices\Agio_Prices.toc` exists
    /// beside it, and compact when the addon's manifest declares the compact format.
    pub fn detect(addon_dir: &Path) -> Self {
        let split = addon_dir
            .parent()
            .is_some_and(|addons| addons.join(PRICES_FOLDER).join(PRICES_TOC).is_file());
        Self {
            root: addon_dir.to_path_buf(),
            split,
            form: PriceForm::for_declared(declared_packed_format(addon_dir)),
        }
    }

    /// [`OutputLayout::detect`], logging the layout chosen. A sync pass calls it once.
    pub fn detect_logged(addon_dir: &Path, logger: &Logger, trace: &TraceContext) -> Self {
        let layout = Self::detect(addon_dir);
        logger.info(
            "layout",
            "addon_layout_chosen",
            trace,
            0,
            json!({ "layout": layout.name(), "price_form": layout.form().name() }),
        );
        layout
    }

    /// The legacy layout with raw files: every file in `root`.
    pub fn legacy(root: &Path) -> Self {
        Self {
            root: root.to_path_buf(),
            split: false,
            form: PriceForm::Raw,
        }
    }

    /// The same folders with another form of the price files.
    pub fn with_form(mut self, form: PriceForm) -> Self {
        self.form = form;
        self
    }

    /// The form of the price rows and of the history in the addon-facing files.
    pub fn form(&self) -> PriceForm {
        self.form
    }

    /// The addon folder (`Agio`). The state files live here in both layouts.
    pub fn root(&self) -> &Path {
        &self.root
    }

    /// Whether the split addons are installed, so the addon-facing files go to their folders.
    pub fn is_split(&self) -> bool {
        self.split
    }

    /// `"split"` or `"legacy"`, for the logs.
    pub fn name(&self) -> &'static str {
        if self.split {
            "split"
        } else {
            "legacy"
        }
    }

    /// The folder of one addon-facing file in the chosen layout.
    pub fn folder(&self, file: AddonFile) -> PathBuf {
        if !self.split {
            return self.root.clone();
        }
        let addons = self.root.parent().unwrap_or(&self.root);
        match file {
            AddonFile::Status | AddonFile::Active | AddonFile::Extras => addons.join(PRICES_FOLDER),
            AddonFile::History => addons.join(HISTORY_FOLDER),
            AddonFile::Houses => addons.join(HOUSES_FOLDER),
        }
    }

    /// The full path of one addon-facing file in the chosen layout.
    pub fn path(&self, file: AddonFile) -> PathBuf {
        self.folder(file).join(file.file_name())
    }

    /// Removes the copies the legacy layout left in the addon folder, once the split files exist:
    /// the five addon-facing files, and any other `pricebook_*.lua` (for example `pricebook_us_normal_horde_*.lua`),
    /// except the per-scope houses files `pricebook_houses_<region>_<ruleset>.lua`, which the bridge keeps with all
    /// three houses. Nothing else is touched. Every removal is logged; a failed removal is a warning.
    pub fn remove_legacy_copies(&self, logger: &Logger, trace: &TraceContext) {
        if !self.split {
            return;
        }
        let entries = match fs::read_dir(&self.root) {
            Ok(entries) => entries,
            Err(err) => {
                logger.warn(
                    "layout",
                    "legacy_copies_read_failed",
                    trace,
                    0,
                    json!({ "error": err.to_string() }),
                );
                return;
            }
        };
        for entry in entries {
            let entry = match entry {
                Ok(entry) => entry,
                Err(err) => {
                    logger.warn(
                        "layout",
                        "legacy_copies_entry_failed",
                        trace,
                        0,
                        json!({ "error": err.to_string() }),
                    );
                    continue;
                }
            };
            let file_name = entry.file_name();
            let Some(name) = file_name.to_str() else {
                continue;
            };
            if !is_legacy_pricebook_file(name) || !self.has_new_home(name) {
                continue;
            }
            let path = entry.path();
            match fs::remove_file(&path) {
                Ok(()) => logger.info(
                    "layout",
                    "legacy_copy_removed",
                    trace,
                    0,
                    json!({ "file": name }),
                ),
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
                Err(err) => logger.warn(
                    "layout",
                    "legacy_copy_remove_failed",
                    trace,
                    0,
                    json!({ "file": name, "error": err.to_string() }),
                ),
            }
        }
    }

    /// Whether the new copy of a legacy file exists. A legacy file is removed only then, so no data is ever lost.
    /// The orphans (`pricebook_*.lua` that no longer have a home) need the active file of the split layout.
    fn has_new_home(&self, name: &str) -> bool {
        let named = [
            AddonFile::Status,
            AddonFile::Active,
            AddonFile::Extras,
            AddonFile::History,
            AddonFile::Houses,
        ]
        .into_iter()
        .find(|file| file.file_name() == name);
        match named {
            Some(file) => self.path(file).is_file(),
            None => self.path(AddonFile::Active).is_file(),
        }
    }
}

/// Whether a file name in the addon folder is a legacy price file this module may remove.
fn is_legacy_pricebook_file(name: &str) -> bool {
    name.starts_with("pricebook_")
        && name.ends_with(".lua")
        && !name.starts_with("pricebook_houses_")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_addons(label: &str) -> PathBuf {
        let base = std::env::temp_dir().join(format!(
            "agio-layout-{label}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |d| d.as_nanos())
        ));
        let _ = fs::remove_dir_all(&base);
        fs::create_dir_all(base.join("AddOns").join("Agio")).expect("addon folder");
        base.join("AddOns")
    }

    #[test]
    fn split_layout_is_chosen_only_when_the_prices_toc_exists() {
        let addons = temp_addons("detect");
        let addon_dir = addons.join("Agio");
        assert!(
            !OutputLayout::detect(&addon_dir).is_split(),
            "no Agio_Prices folder"
        );

        fs::create_dir_all(addons.join(PRICES_FOLDER)).expect("prices folder");
        assert!(
            !OutputLayout::detect(&addon_dir).is_split(),
            "a folder without its toc is not the new addon"
        );

        fs::write(
            addons.join(PRICES_FOLDER).join(PRICES_TOC),
            "## Interface: 1\n",
        )
        .expect("toc");
        let layout = OutputLayout::detect(&addon_dir);
        assert!(layout.is_split());
        assert_eq!(layout.name(), "split");
        let _ = fs::remove_dir_all(addons.parent().unwrap_or(&addons));
    }

    #[test]
    fn split_layout_maps_each_file_to_its_sibling_folder() {
        let addons = temp_addons("paths");
        let addon_dir = addons.join("Agio");
        let legacy = OutputLayout::legacy(&addon_dir);
        assert_eq!(
            legacy.path(AddonFile::Active),
            addon_dir.join("pricebook_active.lua")
        );
        assert_eq!(
            legacy.path(AddonFile::Houses),
            addon_dir.join("pricebook_houses.lua")
        );
        assert_eq!(legacy.root(), addon_dir.as_path());

        fs::create_dir_all(addons.join(PRICES_FOLDER)).expect("prices folder");
        fs::write(addons.join(PRICES_FOLDER).join(PRICES_TOC), "").expect("toc");
        let split = OutputLayout::detect(&addon_dir);
        assert_eq!(
            split.path(AddonFile::Status),
            addons.join(PRICES_FOLDER).join("pricebook_status.lua")
        );
        assert_eq!(
            split.path(AddonFile::Extras),
            addons.join(PRICES_FOLDER).join("pricebook_extras.lua")
        );
        assert_eq!(
            split.path(AddonFile::History),
            addons.join(HISTORY_FOLDER).join("pricebook_history.lua")
        );
        assert_eq!(
            split.path(AddonFile::Houses),
            addons.join(HOUSES_FOLDER).join("pricebook_houses.lua")
        );
        assert_eq!(
            split.root(),
            addon_dir.as_path(),
            "state stays in the addon folder"
        );
        let _ = fs::remove_dir_all(addons.parent().unwrap_or(&addons));
    }

    #[test]
    fn split_layout_removes_legacy_copies_only_when_the_new_file_exists() {
        let addons = temp_addons("cleanup");
        let addon_dir = addons.join("Agio");
        let prices = addons.join(PRICES_FOLDER);
        fs::create_dir_all(&prices).expect("prices");
        fs::write(prices.join(PRICES_TOC), "").expect("toc");
        fs::write(prices.join("pricebook_active.lua"), "new").expect("new active");

        for name in [
            "pricebook_active.lua",
            "pricebook_status.lua",
            "pricebook_us_normal_horde_blizzard_2_114.lua",
            "Agio.toc",
            "pricebook_houses_us_normal.lua",
            ".etag-state.json",
        ] {
            fs::write(addon_dir.join(name), "legacy").expect("legacy file");
        }

        let layout = OutputLayout::detect(&addon_dir);
        let logger = Logger::stdout();
        layout.remove_legacy_copies(&logger, &TraceContext::new());

        assert!(
            !addon_dir.join("pricebook_active.lua").exists(),
            "new copy exists"
        );
        assert!(
            addon_dir.join("pricebook_status.lua").exists(),
            "no new status file yet, so the legacy copy stays"
        );
        assert!(
            !addon_dir
                .join("pricebook_us_normal_horde_blizzard_2_114.lua")
                .exists(),
            "orphan removed"
        );
        assert!(addon_dir.join("Agio.toc").exists());
        assert!(addon_dir.join("pricebook_houses_us_normal.lua").exists());
        assert!(addon_dir.join(".etag-state.json").exists());
        let _ = fs::remove_dir_all(addons.parent().unwrap_or(&addons));
    }

    #[test]
    fn split_layout_legacy_never_removes_anything() {
        let addons = temp_addons("legacy-noop");
        let addon_dir = addons.join("Agio");
        fs::write(addon_dir.join("pricebook_active.lua"), "legacy").expect("legacy file");
        OutputLayout::legacy(&addon_dir)
            .remove_legacy_copies(&Logger::stdout(), &TraceContext::new());
        assert!(addon_dir.join("pricebook_active.lua").exists());
        let _ = fs::remove_dir_all(addons.parent().unwrap_or(&addons));
    }
}
