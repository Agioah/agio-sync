//! Addon manifest and file-hash compatibility check.
//!
//! Before Agio Sync writes pricebook, houses, or history Lua files into the
//! WoW `Interface/AddOns` directory, it reads `Agio/manifest.json` (if present)
//! to verify that the installed addon supports `ADDON_LUA_FORMAT` and that the
//! installed module files match their expected SHA-256 hashes.

use serde::Deserialize;
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::fmt;
use std::fs;
use std::io::Read;
use std::path::{Component, Path};

pub const MANIFEST_FILENAME: &str = "manifest.json";
const CORE_TOC_FILENAME: &str = "Agio.toc";
const LEGACY_MAX_FORMAT: u32 = 1;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
pub struct FormatRange {
    pub min: u32,
    pub max: u32,
}

impl FormatRange {
    pub fn contains(self, version: u32) -> bool {
        version >= self.min && version <= self.max
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
pub struct AddonFormats {
    pub pricebook: FormatRange,
    pub houses: FormatRange,
    pub history: FormatRange,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct AddonManifest {
    pub schema_version: u32,
    pub addon_version: String,
    #[serde(default)]
    pub min_sync_version: Option<String>,
    #[serde(default)]
    pub supported_until: Option<String>,
    pub formats: AddonFormats,
    #[serde(default)]
    pub files: BTreeMap<String, String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AddonMismatch {
    UpdateAddon {
        addon_version: Option<String>,
        required_format: u32,
        supported_max: u32,
    },
    UpdateSync {
        addon_version: String,
        sync_format: u32,
        supported_min: u32,
    },
    MixedInstall {
        addon_version: String,
        mismatched_files: Vec<String>,
    },
    InvalidManifest {
        error: String,
    },
}

impl AddonMismatch {
    pub fn reason(&self) -> &'static str {
        match self {
            Self::UpdateAddon { .. } => "update_addon",
            Self::UpdateSync { .. } => "update_sync",
            Self::MixedInstall { .. } => "mixed_install",
            Self::InvalidManifest { .. } => "invalid_manifest",
        }
    }

    pub fn addon_version(&self) -> Option<&str> {
        match self {
            Self::UpdateAddon { addon_version, .. } => addon_version.as_deref(),
            Self::UpdateSync { addon_version, .. } | Self::MixedInstall { addon_version, .. } => {
                Some(addon_version.as_str())
            }
            Self::InvalidManifest { .. } => None,
        }
    }
}

impl fmt::Display for AddonMismatch {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::UpdateAddon {
                addon_version,
                required_format,
                supported_max,
            } => write!(
                f,
                "addon_version_mismatch:update_addon:installed={}:required_format={}:supported_max={}",
                addon_version.as_deref().unwrap_or("legacy"),
                required_format,
                supported_max
            ),
            Self::UpdateSync {
                addon_version,
                sync_format,
                supported_min,
            } => write!(
                f,
                "addon_version_mismatch:update_sync:installed={}:sync_format={}:supported_min={}",
                addon_version, sync_format, supported_min
            ),
            Self::MixedInstall {
                addon_version,
                mismatched_files,
            } => write!(
                f,
                "addon_version_mismatch:mixed_install:installed={}:files={}",
                addon_version,
                mismatched_files.len()
            ),
            Self::InvalidManifest { error } => {
                write!(f, "addon_version_mismatch:invalid_manifest:{error}")
            }
        }
    }
}

impl std::error::Error for AddonMismatch {}

/// Resolves the `Interface/AddOns/Agio` directory from `output_dir`, which may
/// point to `Agio`, `AddOns`, or a sibling module such as `Agio_Prices`.
pub fn resolve_addon_dir(output_dir: &Path) -> std::path::PathBuf {
    if output_dir.join(MANIFEST_FILENAME).exists()
        || output_dir.join(CORE_TOC_FILENAME).exists()
        || output_dir
            .file_name()
            .is_some_and(|n| n.eq_ignore_ascii_case("Agio"))
    {
        return output_dir.to_path_buf();
    }
    let child = output_dir.join("Agio");
    if child.is_dir() {
        return child;
    }
    if let Some(parent) = output_dir.parent() {
        let sibling = parent.join("Agio");
        if sibling.is_dir() {
            return sibling;
        }
    }
    output_dir.to_path_buf()
}

/// The compact price format the installed addon reads (`packed_format` of its manifest). `None` when there is no manifest,
/// when it cannot be read or when it does not have the field: the addon then reads the present files only.
pub fn declared_packed_format(addon_dir: &Path) -> Option<u64> {
    let raw = fs::read(resolve_addon_dir(addon_dir).join(MANIFEST_FILENAME)).ok()?;
    serde_json::from_slice::<serde_json::Value>(&raw)
        .ok()?
        .get("packed_format")?
        .as_u64()
}

/// Checks whether the addon installed in `addon_dir` (`Interface/AddOns/Agio`,
/// or a sibling/parent path resolved via [`resolve_addon_dir`]) is compatible
/// with `target_format`, `min_sync_version`, `supported_until`, and optionally
/// verifies SHA-256 hashes of all files listed in `manifest.json`.
///
/// If neither `manifest.json` nor `Agio.toc` exists (for example in an empty
/// temp directory used by offline unit tests), returns `Ok(None)`.
pub fn check_addon_compat(
    addon_dir: &Path,
    target_format: u32,
    verify_hashes: bool,
) -> Result<Option<AddonManifest>, AddonMismatch> {
    let resolved = resolve_addon_dir(addon_dir);
    let manifest_path = resolved.join(MANIFEST_FILENAME);
    if !manifest_path.exists() {
        if !resolved.join(CORE_TOC_FILENAME).exists() {
            return Ok(None);
        }
        if target_format > LEGACY_MAX_FORMAT {
            return Err(AddonMismatch::UpdateAddon {
                addon_version: None,
                required_format: target_format,
                supported_max: LEGACY_MAX_FORMAT,
            });
        }
        return Ok(None);
    }

    let raw = fs::read_to_string(&manifest_path).map_err(|e| AddonMismatch::InvalidManifest {
        error: e.to_string(),
    })?;
    let manifest: AddonManifest =
        serde_json::from_str(&raw).map_err(|e| AddonMismatch::InvalidManifest {
            error: e.to_string(),
        })?;

    if let Some(ref min_ver) = manifest.min_sync_version {
        let min_trimmed = min_ver.trim();
        if !min_trimmed.is_empty() {
            let current = env!("CARGO_PKG_VERSION");
            if let Some(ord) = compare_semver(current, min_trimmed) {
                if ord == std::cmp::Ordering::Less {
                    return Err(AddonMismatch::UpdateSync {
                        addon_version: manifest.addon_version,
                        sync_format: target_format,
                        supported_min: manifest.formats.pricebook.min,
                    });
                }
            }
        }
    }

    if let Some(ref until_str) = manifest.supported_until {
        let until_trimmed = until_str.trim();
        if !until_trimmed.is_empty() {
            let until_date =
                chrono::NaiveDate::parse_from_str(until_trimmed, "%Y-%m-%d").map_err(|e| {
                    AddonMismatch::InvalidManifest {
                        error: format!("invalid supported_until '{until_trimmed}': {e}"),
                    }
                })?;
            let today = chrono::Utc::now().date_naive();
            if today > until_date {
                return Err(AddonMismatch::UpdateAddon {
                    addon_version: Some(manifest.addon_version),
                    required_format: target_format,
                    supported_max: manifest.formats.pricebook.max,
                });
            }
        }
    }

    for range in [
        manifest.formats.pricebook,
        manifest.formats.houses,
        manifest.formats.history,
    ] {
        if target_format > range.max {
            return Err(AddonMismatch::UpdateAddon {
                addon_version: Some(manifest.addon_version),
                required_format: target_format,
                supported_max: range.max,
            });
        }
        if target_format < range.min {
            return Err(AddonMismatch::UpdateSync {
                addon_version: manifest.addon_version,
                sync_format: target_format,
                supported_min: range.min,
            });
        }
    }

    if verify_hashes && !manifest.files.is_empty() {
        let base_dir = resolved.parent().unwrap_or(&resolved);
        let mut mismatched = Vec::new();
        for (rel_path, expected_sha) in &manifest.files {
            if !is_safe_relative_path(rel_path) {
                mismatched.push(rel_path.clone());
                continue;
            }
            let full_path = base_dir.join(rel_path);
            match sha256_file(&full_path) {
                Ok(actual) if actual.eq_ignore_ascii_case(expected_sha) => {}
                _ => mismatched.push(rel_path.clone()),
            }
        }
        if !mismatched.is_empty() {
            return Err(AddonMismatch::MixedInstall {
                addon_version: manifest.addon_version,
                mismatched_files: mismatched,
            });
        }
    }

    Ok(Some(manifest))
}

fn compare_semver(a: &str, b: &str) -> Option<std::cmp::Ordering> {
    fn parse(v: &str) -> Option<(u32, u32, u32)> {
        let core = v.split('-').next()?.trim();
        let mut parts = core.split('.');
        let major = parts.next()?.parse().ok()?;
        let minor = parts.next().unwrap_or("0").parse().ok()?;
        let patch = parts.next().unwrap_or("0").parse().ok()?;
        Some((major, minor, patch))
    }
    Some(parse(a)?.cmp(&parse(b)?))
}

fn is_safe_relative_path(rel: &str) -> bool {
    let path = Path::new(rel);
    if path.is_absolute() {
        return false;
    }
    path.components().all(|c| matches!(c, Component::Normal(_)))
}

fn sha256_file(path: &Path) -> std::io::Result<String> {
    let mut file = fs::File::open(path)?;
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 8192];
    loop {
        let n = file.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(crate::logging::encode_lower_hex(&hasher.finalize()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn temp_addons_dir(tag: &str) -> std::path::PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("clock")
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("agio-manifest-{tag}-{nanos}"));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join("Agio")).expect("create Agio dir");
        dir
    }

    fn sha256_bytes(bytes: &[u8]) -> String {
        let mut h = Sha256::new();
        h.update(bytes);
        crate::logging::encode_lower_hex(&h.finalize())
    }

    fn write_manifest(addon_dir: &Path, min: u32, max: u32, files: &[(&str, &str)]) {
        let files_json: Vec<String> = files
            .iter()
            .map(|(k, v)| format!("\"{k}\": \"{v}\""))
            .collect();
        let json = format!(
            r#"{{
  "schema_version": 1,
  "addon_version": "0.18.0",
  "formats": {{
    "pricebook": {{ "min": {min}, "max": {max} }},
    "houses": {{ "min": {min}, "max": {max} }},
    "history": {{ "min": {min}, "max": {max} }}
  }},
  "files": {{ {} }}
}}"#,
            files_json.join(", ")
        );
        fs::write(addon_dir.join(MANIFEST_FILENAME), json).expect("write manifest");
    }

    #[test]
    fn valid_manifest_and_matching_hashes_pass() {
        let root = temp_addons_dir("valid");
        let addon_dir = root.join("Agio");
        let toc_bytes = b"## Title: Agio\n## Version: 0.18.0\n";
        fs::write(addon_dir.join("Agio.toc"), toc_bytes).expect("write toc");
        let toc_hash = sha256_bytes(toc_bytes);
        write_manifest(&addon_dir, 1, 2, &[("Agio/Agio.toc", &toc_hash)]);

        let res = check_addon_compat(&addon_dir, 2, true).expect("compatible");
        let manifest = res.expect("manifest present");
        assert_eq!(manifest.addon_version, "0.18.0");
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn incompatible_ranges_return_update_addon_or_update_sync() {
        let root = temp_addons_dir("ranges");
        let addon_dir = root.join("Agio");
        write_manifest(&addon_dir, 2, 3, &[]);

        let err_old_sync = check_addon_compat(&addon_dir, 1, false).unwrap_err();
        assert!(matches!(
            err_old_sync,
            AddonMismatch::UpdateSync {
                sync_format: 1,
                supported_min: 2,
                ..
            }
        ));

        let err_old_addon = check_addon_compat(&addon_dir, 4, false).unwrap_err();
        assert!(matches!(
            err_old_addon,
            AddonMismatch::UpdateAddon {
                required_format: 4,
                supported_max: 3,
                ..
            }
        ));
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn mixed_install_detects_modified_and_missing_files() {
        let root = temp_addons_dir("mixed");
        let addon_dir = root.join("Agio");
        fs::write(addon_dir.join("Agio.toc"), b"modified").expect("write toc");
        let expected_hash = sha256_bytes(b"original");
        write_manifest(
            &addon_dir,
            1,
            2,
            &[
                ("Agio/Agio.toc", &expected_hash),
                ("Agio/Missing.lua", &expected_hash),
            ],
        );

        let err = check_addon_compat(&addon_dir, 2, true).unwrap_err();
        match err {
            AddonMismatch::MixedInstall {
                mismatched_files, ..
            } => {
                assert_eq!(mismatched_files.len(), 2);
                assert!(mismatched_files.contains(&"Agio/Agio.toc".to_string()));
                assert!(mismatched_files.contains(&"Agio/Missing.lua".to_string()));
            }
            other => panic!("expected MixedInstall, got {other:?}"),
        }
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn missing_manifest_with_toc_is_treated_as_legacy_format_1() {
        let root = temp_addons_dir("legacy");
        let addon_dir = root.join("Agio");
        fs::write(addon_dir.join("Agio.toc"), b"## Title: Agio\n").expect("write toc");

        assert!(check_addon_compat(&addon_dir, 1, true)
            .expect("f1 ok")
            .is_none());
        let err = check_addon_compat(&addon_dir, 2, true).unwrap_err();
        assert!(matches!(
            err,
            AddonMismatch::UpdateAddon {
                addon_version: None,
                required_format: 2,
                supported_max: 1
            }
        ));
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn missing_manifest_without_toc_returns_ok_none() {
        let root = temp_addons_dir("empty");
        let addon_dir = root.join("Agio");
        assert!(check_addon_compat(&addon_dir, 2, true)
            .expect("empty ok")
            .is_none());
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn resolves_addon_dir_from_addons_root_and_sibling_module() {
        let root = temp_addons_dir("resolve");
        let addon_dir = root.join("Agio");
        let prices_dir = root.join("Agio_Prices");
        fs::create_dir_all(&prices_dir).expect("create Agio_Prices");
        let toc_bytes = b"## Title: Agio\n## Version: 0.18.0\n";
        fs::write(addon_dir.join("Agio.toc"), toc_bytes).expect("write toc");
        let toc_hash = sha256_bytes(toc_bytes);
        write_manifest(&addon_dir, 1, 2, &[("Agio/Agio.toc", &toc_hash)]);

        assert!(check_addon_compat(&root, 2, true).expect("root").is_some());
        assert!(check_addon_compat(&addon_dir, 2, true)
            .expect("agio")
            .is_some());
        assert!(check_addon_compat(&prices_dir, 2, true)
            .expect("prices")
            .is_some());
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn min_sync_version_and_supported_until_are_enforced() {
        let root = temp_addons_dir("limits");
        let addon_dir = root.join("Agio");

        let future_min = r#"{
  "schema_version": 1,
  "addon_version": "0.19.0",
  "min_sync_version": "99.0.0",
  "formats": {
    "pricebook": { "min": 1, "max": 2 },
    "houses": { "min": 1, "max": 2 },
    "history": { "min": 1, "max": 2 }
  }
}"#;
        fs::write(addon_dir.join(MANIFEST_FILENAME), future_min).expect("write future_min");
        let err = check_addon_compat(&addon_dir, 2, false).unwrap_err();
        assert!(matches!(err, AddonMismatch::UpdateSync { .. }));

        let expired = r#"{
  "schema_version": 1,
  "addon_version": "0.18.0",
  "min_sync_version": "0.1.0",
  "supported_until": "2020-01-01",
  "formats": {
    "pricebook": { "min": 1, "max": 2 },
    "houses": { "min": 1, "max": 2 },
    "history": { "min": 1, "max": 2 }
  }
}"#;
        fs::write(addon_dir.join(MANIFEST_FILENAME), expired).expect("write expired");
        let err = check_addon_compat(&addon_dir, 2, false).unwrap_err();
        assert!(matches!(err, AddonMismatch::UpdateAddon { .. }));

        let valid = r#"{
  "schema_version": 1,
  "addon_version": "0.18.0",
  "min_sync_version": "0.1.0",
  "supported_until": "2099-12-31",
  "formats": {
    "pricebook": { "min": 1, "max": 2 },
    "houses": { "min": 1, "max": 2 },
    "history": { "min": 1, "max": 2 }
  }
}"#;
        fs::write(addon_dir.join(MANIFEST_FILENAME), valid).expect("write valid");
        assert!(check_addon_compat(&addon_dir, 2, false)
            .expect("valid")
            .is_some());
        let _ = fs::remove_dir_all(&root);
    }
}
