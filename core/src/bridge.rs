use crate::api::{map_http_error_with, ApiError};
use crate::download_choice::HouseChoice;
use crate::history_bundle::history_bundle_file_name;
use crate::http::{self, MAX_DATA_BYTES, MAX_JSON_BYTES, MAX_MANIFEST_BYTES};
use crate::layout::{AddonFile, OutputLayout, PriceForm};
use crate::logging::{Logger, TraceContext};
use crate::price_files::{convert_price_files, raw_active_copy_path, write_price_file};
use crate::realms::{
    place_realm_from_cache, prune_realm_caches, realm_active_cache_path, realm_cache_dir,
    realm_houses_cache_path, MultiRealmSyncReport, RealmPlacementReport, RealmSpec,
    RealmSyncResult, RealmSyncStatus,
};
use crate::writer::{
    active_file_has_data, atomic_write, houses_file_has_data, houses_file_name, houses_left_out,
    houses_text_without, load_etag_state, rerender_houses_from_cache, rerender_series_lua,
    write_etag_state, ADDON_LUA_FORMAT, HOUSES_FILENAME, HOUSE_FACTIONS,
};
use reqwest::blocking::{Client, RequestBuilder};
use reqwest::header::AUTHORIZATION;
use serde::{Deserialize, Serialize};
use serde_json::json;
use sha2::{Digest, Sha256};
use std::fs;
use std::path::Path;
use std::time::{Duration, Instant};

pub const MACHINE_ID_HEADER: &str = "X-Machine-Id";
/// The running Agio Sync version, sent on manifest requests so the Vault can answer with the latest app release.
pub const APP_VERSION_HEADER: &str = "X-Agio-Sync-Version";
/// The release channel of the running build (`prod` or `dev`), sent on manifest requests next to the version.
pub const CHANNEL_HEADER: &str = "X-Agio-Sync-Channel";
/// The W3C Trace Context header. Every bridge request carries it, so the Vault's logs join the app's.
const TRACEPARENT_HEADER: &str = "traceparent";

#[derive(Debug, Clone, Serialize)]
struct LicenseRegisterBody<'a> {
    /// Absent for a guest: the machine registers with no key.
    #[serde(skip_serializing_if = "Option::is_none")]
    activation_key: Option<&'a str>,
    machine_id: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    label: Option<&'a str>,
}

/// The plan, kind and fetches of this device, as the Vault reports them (`access` of the register and manifest answers).
/// `fetches_left` is `None` for a licence with no fetch limit (an activation key).
#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
pub struct GuestAccess {
    pub plan: String,
    pub kind: String,
    /// Fetches a guest gets in a rolling day, as the Vault sets it. `None` for a licence with no limit.
    #[serde(default)]
    pub fetches_limit: Option<u32>,
    #[serde(default)]
    pub fetches_left: Option<u32>,
    #[serde(default)]
    pub last_fetch_at: Option<String>,
    #[serde(default)]
    pub next_fetch_at: Option<String>,
    /// The length of the rolling window of `fetches_limit`, in seconds: a day for a guest, an hour for a linked account.
    #[serde(default)]
    pub period_seconds: Option<u64>,
}

#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
pub struct LicenseRegisterOut {
    pub token: String,
    pub device_id: String,
    pub license_id: String,
    /// Absent for servers that predate guest mode.
    #[serde(default)]
    pub access: Option<GuestAccess>,
}

#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
pub struct ManifestFile {
    pub name: String,
    pub sha256: String,
    pub size: u64,
}

/// The latest published Agio Sync release (top-level `app` of the manifest).
#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
pub struct AppRelease {
    pub version: String,
    #[serde(default)]
    pub notes: Option<String>,
    #[serde(default)]
    pub pub_date: Option<String>,
}

#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
pub struct ManifestOut {
    pub schema: String,
    pub schema_version: u32,
    pub updated_at: String,
    pub files: Vec<ManifestFile>,
    /// The latest Agio Sync release, when the Vault publishes one. Absent for older servers.
    #[serde(default)]
    pub app: Option<AppRelease>,
    /// The plan and the fetches of this device. Absent for older servers, and when the manifest is served unchanged.
    #[serde(default)]
    pub access: Option<GuestAccess>,
}

pub struct BridgeClient {
    http: Client,
    base_url: String,
    app_version: Option<String>,
    channel: Option<String>,
    logger: Logger,
}

impl BridgeClient {
    /// A client that logs to stdout. The app passes its own logger with [`BridgeClient::with_logger`].
    pub fn new(base_url: impl Into<String>) -> Result<Self, ApiError> {
        let base_url = base_url.into().trim_end_matches('/').to_string();
        let http = http::vault_client_builder(&base_url, Duration::from_secs(30))?
            .build()
            .map_err(|err| ApiError::Transport(err.without_url().to_string()))?;
        Ok(Self {
            http,
            base_url,
            app_version: None,
            channel: None,
            logger: Logger::stdout(),
        })
    }

    /// Sends the running app version (`X-Agio-Sync-Version`) on manifest requests.
    pub fn with_app_version(mut self, version: impl Into<String>) -> Self {
        self.app_version = Some(version.into());
        self
    }

    /// Sends the release channel (`X-Agio-Sync-Channel`) on manifest requests.
    pub fn with_channel(mut self, channel: impl Into<String>) -> Self {
        self.channel = Some(channel.into());
        self
    }

    /// Logs the requests and the checksum failures of this client to `logger` instead of stdout.
    pub fn with_logger(mut self, logger: Logger) -> Self {
        self.logger = logger;
        self
    }

    /// Registers this machine for a licence. `current_token` is the device token already stored on this machine, if any:
    /// it is sent as `Authorization: Bearer`, so the Vault can tell the real device from someone who only holds the key
    /// (re-registering an active device may require it).
    pub fn register_license(
        &self,
        activation_key: &str,
        machine_id: &str,
        label: Option<&str>,
        current_token: Option<&str>,
    ) -> Result<LicenseRegisterOut, ApiError> {
        self.register_license_traced(
            activation_key,
            machine_id,
            label,
            current_token,
            &TraceContext::new(),
        )
    }

    /// [`BridgeClient::register_license`] within `trace`: the request sends `trace` as its `traceparent`.
    pub fn register_license_traced(
        &self,
        activation_key: &str,
        machine_id: &str,
        label: Option<&str>,
        current_token: Option<&str>,
        trace: &TraceContext,
    ) -> Result<LicenseRegisterOut, ApiError> {
        self.register_traced(
            Some(activation_key),
            machine_id,
            label,
            current_token,
            trace,
        )
    }

    /// Registers this machine as a guest: no key, the Vault gives it a guest licence of one device (see the api spec).
    /// `current_token` works as in [`BridgeClient::register_license`].
    pub fn register_guest_traced(
        &self,
        machine_id: &str,
        label: Option<&str>,
        current_token: Option<&str>,
        trace: &TraceContext,
    ) -> Result<LicenseRegisterOut, ApiError> {
        self.register_traced(None, machine_id, label, current_token, trace)
    }

    fn register_traced(
        &self,
        activation_key: Option<&str>,
        machine_id: &str,
        label: Option<&str>,
        current_token: Option<&str>,
        trace: &TraceContext,
    ) -> Result<LicenseRegisterOut, ApiError> {
        let url = format!("{}/v1/register", self.base_url);
        let mut request = self.http.post(&url).json(&LicenseRegisterBody {
            activation_key,
            machine_id,
            label,
        });
        if let Some(token) = current_token.map(str::trim).filter(|t| !t.is_empty()) {
            request = request.header(AUTHORIZATION, format!("Bearer {token}"));
        }
        let bytes = self.send(request, "register", trace, MAX_JSON_BYTES)?;
        serde_json::from_slice::<LicenseRegisterOut>(&bytes)
            .map_err(|err| ApiError::InvalidResponse(err.to_string()))
    }

    pub fn fetch_manifest(&self, token: &str, machine_id: &str) -> Result<ManifestOut, ApiError> {
        self.fetch_manifest_traced(token, machine_id, &TraceContext::new())
    }

    /// [`BridgeClient::fetch_manifest`] within `trace`.
    pub fn fetch_manifest_traced(
        &self,
        token: &str,
        machine_id: &str,
        trace: &TraceContext,
    ) -> Result<ManifestOut, ApiError> {
        let url = format!("{}/v1/manifest", self.base_url);
        let mut request = self
            .http
            .get(&url)
            .header(AUTHORIZATION, format!("Bearer {token}"))
            .header(MACHINE_ID_HEADER, machine_id);
        if let Some(version) = &self.app_version {
            request = request.header(APP_VERSION_HEADER, version);
        }
        if let Some(channel) = &self.channel {
            request = request.header(CHANNEL_HEADER, channel);
        }
        let bytes = self.send(request, "manifest", trace, MAX_MANIFEST_BYTES)?;
        serde_json::from_slice::<ManifestOut>(&bytes)
            .map_err(|err| ApiError::InvalidResponse(err.to_string()))
    }

    pub fn download_file(
        &self,
        token: &str,
        machine_id: &str,
        file_name: &str,
    ) -> Result<Vec<u8>, ApiError> {
        self.download_file_traced(token, machine_id, file_name, &TraceContext::new())
    }

    /// [`BridgeClient::download_file`] within `trace`. The bytes are not checked here: the caller checks them against
    /// the manifest before it writes them.
    pub fn download_file_traced(
        &self,
        token: &str,
        machine_id: &str,
        file_name: &str,
        trace: &TraceContext,
    ) -> Result<Vec<u8>, ApiError> {
        if !is_safe_file_name(file_name) {
            return Err(ApiError::InvalidResponse(format!(
                "unsafe file name in manifest: {file_name}"
            )));
        }
        let url = format!("{}/v1/download/{file_name}", self.base_url);
        let request = self
            .http
            .get(&url)
            .header(AUTHORIZATION, format!("Bearer {token}"))
            .header(MACHINE_ID_HEADER, machine_id);
        self.send(request, "download", trace, MAX_DATA_BYTES)
    }

    /// Downloads every file of the manifest whose content changed into `output_dir`, each checked against its sha256.
    pub fn sync_to_dir(
        &self,
        token: &str,
        machine_id: &str,
        output_dir: &Path,
    ) -> Result<usize, ApiError> {
        let trace = TraceContext::new();
        fs::create_dir_all(output_dir)
            .map_err(|err| ApiError::InvalidResponse(format!("create output_dir: {err}")))?;

        let manifest = self.fetch_manifest_traced(token, machine_id, &trace.child_span())?;
        let mut downloaded = 0usize;

        for entry in &manifest.files {
            if !is_safe_file_name(&entry.name) {
                return Err(ApiError::InvalidResponse(format!(
                    "unsafe file name in manifest: {}",
                    entry.name
                )));
            }
            let target = output_dir.join(&entry.name);
            if let Ok(existing) = fs::read(&target) {
                if sha256_hex(&existing) == entry.sha256 {
                    continue;
                }
            }
            let span = trace.child_span();
            let bytes = self.download_file_traced(token, machine_id, &entry.name, &span)?;
            verify_sha(&self.logger, &span, &bytes, &entry.sha256, &entry.name)?;
            write_atomic(&self.logger, &span, &target, &bytes, &entry.name)?;
            downloaded += 1;
        }

        Ok(downloaded)
    }

    /// One bridge pass for the target scope: the pricebook files of the house (`matches_target`), the houses file of the
    /// region and ruleset (written as `pricebook_houses.lua`, the file the addon reads) and `pricebook_active.lua`.
    /// The history bundle is not part of this pass: see [`BridgeClient::sync_history_bundle_to_dir`].
    #[allow(clippy::too_many_arguments)]
    pub fn sync_target_to_dir(
        &self,
        token: &str,
        machine_id: &str,
        output_dir: &Path,
        region: &str,
        ruleset: &str,
        faction: &str,
        houses: HouseChoice,
    ) -> Result<BridgeSyncReport, ApiError> {
        self.sync_target_to_dir_traced(
            token,
            machine_id,
            output_dir,
            region,
            ruleset,
            faction,
            houses,
            &TraceContext::new(),
        )
    }

    /// [`BridgeClient::sync_target_to_dir`] within `trace`: every request of the pass is a child span of `trace`.
    /// `houses` is what the player chose in the addon: the houses it leaves out of the addon's houses file.
    #[allow(clippy::too_many_arguments)]
    pub fn sync_target_to_dir_traced(
        &self,
        token: &str,
        machine_id: &str,
        output_dir: &Path,
        region: &str,
        ruleset: &str,
        faction: &str,
        houses: HouseChoice,
        trace: &TraceContext,
    ) -> Result<BridgeSyncReport, ApiError> {
        let manifest = self.fetch_manifest_traced(token, machine_id, &trace.child_span())?;
        self.sync_target_from_manifest_traced(
            token, machine_id, output_dir, region, ruleset, faction, houses, &manifest, trace,
        )
    }

    /// The pass for a manifest that is already fetched. The app reads the manifest first, to see the guest's access
    /// before it downloads anything, then calls this with the same manifest. The downloads are the same as
    /// [`BridgeClient::sync_target_to_dir_traced`].
    #[allow(clippy::too_many_arguments)]
    pub fn sync_target_from_manifest_traced(
        &self,
        token: &str,
        machine_id: &str,
        output_dir: &Path,
        region: &str,
        ruleset: &str,
        faction: &str,
        houses: HouseChoice,
        manifest: &ManifestOut,
        trace: &TraceContext,
    ) -> Result<BridgeSyncReport, ApiError> {
        if let Err(mismatch) =
            crate::manifest::check_addon_compat(output_dir, ADDON_LUA_FORMAT, true)
        {
            self.logger.error(
                "bridge",
                "addon_version_mismatch",
                trace,
                0,
                json!({
                    "addon_version": mismatch.addon_version(),
                    "sync_version": env!("CARGO_PKG_VERSION"),
                    "target_format": ADDON_LUA_FORMAT,
                    "reason": mismatch.reason(),
                    "detail": mismatch.to_string(),
                }),
            );
            return Err(ApiError::AddonMismatch(mismatch.to_string()));
        }
        fs::create_dir_all(output_dir)
            .map_err(|err| ApiError::InvalidResponse(format!("create output_dir: {err}")))?;
        let layout = OutputLayout::detect_logged(output_dir, &self.logger, trace);
        convert_price_files(&layout, None, &self.logger, trace);
        // The house of `pricebook_active.lua`: an empty faction (all houses) has none.
        let active_faction = (!faction.is_empty()).then_some(faction);
        // A stored addon format other than the current one makes the bridge fetch the addon-facing copies again, whatever
        // their checksum says (see `store_addon_format`).
        let stale_from = self.stale_addon_format(output_dir, trace);
        let mut refreshed: Vec<&str> = Vec::new();

        // Every name of the manifest is checked before the first write: one bad name stops the whole pass.
        if let Some(bad) = manifest
            .files
            .iter()
            .find(|entry| !is_safe_file_name(&entry.name))
        {
            return Err(ApiError::InvalidResponse(format!(
                "unsafe file name in manifest: {}",
                bad.name
            )));
        }

        let houses_name = houses_file_name(region, ruleset);
        let mut report = BridgeSyncReport {
            app: manifest.app.clone(),
            ..BridgeSyncReport::default()
        };

        let mut scope: Vec<&ManifestFile> = Vec::new();
        for entry in &manifest.files {
            if !is_safe_file_name(&entry.name) {
                return Err(ApiError::InvalidResponse(format!(
                    "unsafe file name in manifest: {}",
                    entry.name
                )));
            }
            if entry.name == houses_name {
                let houses_report = self.sync_houses_file(
                    token,
                    machine_id,
                    &layout,
                    entry,
                    active_faction,
                    houses,
                    stale_from.is_some(),
                    &trace.child_span(),
                )?;
                if stale_from.is_some() && houses_report.changed {
                    refreshed.push(HOUSES_FILENAME);
                }
                report.houses = Some(houses_report);
                continue;
            }
            if matches_target(&entry.name, region, ruleset, faction) {
                scope.push(entry);
            }
        }

        let primary = primary_candidate(&scope);
        for entry in &scope {
            let is_primary = primary.is_some_and(|candidate| candidate.name == entry.name);
            let target = if entry.name == EXTRAS_NAME {
                layout.path(AddonFile::Extras)
            } else if layout.is_split() {
                // The split layout writes no per-series Lua copy: the primary of the scope is the active file.
                if !is_primary {
                    continue;
                }
                layout.path(AddonFile::Active)
            } else {
                output_dir.join(&entry.name)
            };
            let refresh_primary = stale_from.is_some() && is_primary;
            if layout.is_split() && entry.name != EXTRAS_NAME {
                if self.sync_split_active(
                    token,
                    machine_id,
                    &layout,
                    entry,
                    refresh_primary,
                    trace,
                )? {
                    report.pricebook_downloaded += 1;
                    if refresh_primary {
                        refreshed.push(AddonFile::Active.file_name());
                    }
                }
                continue;
            }
            let needs_download = match fs::read(&target) {
                Ok(existing) => sha256_hex(&existing) != entry.sha256 || refresh_primary,
                Err(_) => true,
            };
            if needs_download {
                let span = trace.child_span();
                let bytes = self.download_file_traced(token, machine_id, &entry.name, &span)?;
                verify_sha(&self.logger, &span, &bytes, &entry.sha256, &entry.name)?;
                write_atomic(&self.logger, &span, &target, &bytes, &entry.name)?;
                report.pricebook_downloaded += 1;
                if refresh_primary {
                    refreshed.push(AddonFile::Active.file_name());
                }
            }
        }

        if let (false, Some(primary)) = (layout.is_split(), primary) {
            let src = output_dir.join(&primary.name);
            if let Ok(bytes) = fs::read(&src) {
                self.write_price(&layout, AddonFile::Active, &bytes, trace)?;
            }
        }
        layout.remove_legacy_copies(&self.logger, trace);
        if let Some(from) = stale_from {
            self.store_addon_format(output_dir, from, &refreshed, trace);
        }

        Ok(report)
    }

    /// Multi-realm bridge pass using an already fetched manifest: caches per-realm files under `cache_root`,
    /// prunes removed realms, places the current realm and `Agio_Realms` slots into `output_dir`, and cleans legacy copies.
    #[allow(clippy::too_many_arguments)]
    pub fn sync_realms_from_manifest_traced(
        &self,
        token: &str,
        machine_id: &str,
        output_dir: &Path,
        cache_root: &Path,
        realms: &[RealmSpec],
        current: (&str, &str),
        current_faction: &str,
        houses: HouseChoice,
        manifest: &ManifestOut,
        trace: &TraceContext,
    ) -> Result<MultiRealmSyncReport, ApiError> {
        if let Err(mismatch) =
            crate::manifest::check_addon_compat(output_dir, ADDON_LUA_FORMAT, true)
        {
            self.logger.error(
                "bridge",
                "addon_version_mismatch",
                trace,
                0,
                json!({
                    "addon_version": mismatch.addon_version(),
                    "sync_version": env!("CARGO_PKG_VERSION"),
                    "target_format": ADDON_LUA_FORMAT,
                    "reason": mismatch.reason(),
                    "detail": mismatch.to_string(),
                }),
            );
            return Err(ApiError::AddonMismatch(mismatch.to_string()));
        }

        // Every manifest name is validated before creating directories or writing any file.
        if let Some(bad) = manifest
            .files
            .iter()
            .find(|entry| !is_safe_file_name(&entry.name))
        {
            return Err(ApiError::InvalidResponse(format!(
                "unsafe file name in manifest: {}",
                bad.name
            )));
        }

        fs::create_dir_all(output_dir)
            .map_err(|err| ApiError::InvalidResponse(format!("create output_dir: {err}")))?;
        fs::create_dir_all(cache_root)
            .map_err(|err| ApiError::InvalidResponse(format!("create cache_root: {err}")))?;

        let layout = OutputLayout::detect_logged(output_dir, &self.logger, trace);
        convert_price_files(&layout, Some(cache_root), &self.logger, trace);
        let stale_from = self.stale_addon_format(output_dir, trace);

        let extras_changed = match self.sync_extras_file(
            token,
            machine_id,
            &layout,
            manifest,
            stale_from.is_some(),
            trace,
        ) {
            Ok(changed) => changed,
            Err(err) if is_pass_level_error(&err) => {
                self.finalize_realms_placement(
                    output_dir,
                    cache_root,
                    realms,
                    current,
                    current_faction,
                    houses,
                    &layout,
                    trace,
                );
                return Err(err);
            }
            Err(err) => {
                self.logger.warn(
                    "bridge",
                    "extras_sync_failed",
                    trace,
                    0,
                    json!({ "error": err.to_string() }),
                );
                false
            }
        };

        let mut results = Vec::with_capacity(realms.len());
        let mut current_houses_changed = false;
        for realm in realms {
            let started = Instant::now();
            let houses_name = houses_file_name(&realm.region, &realm.ruleset);
            let houses_entry = manifest
                .files
                .iter()
                .find(|entry| entry.name == houses_name);
            let factions = effective_factions(realm);
            let faction_entries: Vec<(&str, Option<&ManifestFile>)> = factions
                .iter()
                .map(|&faction| {
                    let scope: Vec<&ManifestFile> = manifest
                        .files
                        .iter()
                        .filter(|entry| {
                            entry.name != EXTRAS_NAME
                                && matches_target(
                                    &entry.name,
                                    &realm.region,
                                    &realm.ruleset,
                                    faction,
                                )
                        })
                        .collect();
                    (faction, primary_candidate(&scope))
                })
                .collect();

            if houses_entry.is_none() && faction_entries.iter().all(|(_, entry)| entry.is_none()) {
                results.push(RealmSyncResult {
                    region: realm.region.clone(),
                    ruleset: realm.ruleset.clone(),
                    status: RealmSyncStatus::Missing,
                    changed: false,
                    bytes: 0,
                    duration_ms: elapsed_ms(started),
                    error: None,
                });
                continue;
            }

            match self.sync_one_realm_to_cache(
                token,
                machine_id,
                cache_root,
                realm,
                houses_entry,
                &faction_entries,
                stale_from.is_some(),
                trace,
            ) {
                Ok(sync) => {
                    if (realm.region.as_str(), realm.ruleset.as_str()) == current {
                        current_houses_changed |= sync.houses_changed;
                    }
                    let duration_ms = elapsed_ms(started);
                    self.logger.info(
                        "bridge",
                        "realm_sync_done",
                        trace,
                        duration_ms,
                        json!({
                            "region": realm.region,
                            "ruleset": realm.ruleset,
                            "changed": sync.changed,
                            "bytes": sync.bytes,
                            "duration_ms": duration_ms,
                        }),
                    );
                    results.push(RealmSyncResult {
                        region: realm.region.clone(),
                        ruleset: realm.ruleset.clone(),
                        status: RealmSyncStatus::Ok,
                        changed: sync.changed,
                        bytes: sync.bytes,
                        duration_ms,
                        error: None,
                    });
                }
                Err(err) => {
                    let duration_ms = elapsed_ms(started);
                    let error_text = err.to_string();
                    self.logger.error(
                        "bridge",
                        "realm_sync_failed",
                        trace,
                        duration_ms,
                        json!({
                            "region": realm.region,
                            "ruleset": realm.ruleset,
                            "error": error_text,
                        }),
                    );
                    if is_pass_level_error(&err) {
                        self.finalize_realms_placement(
                            output_dir,
                            cache_root,
                            realms,
                            current,
                            current_faction,
                            houses,
                            &layout,
                            trace,
                        );
                        return Err(err);
                    }
                    results.push(RealmSyncResult {
                        region: realm.region.clone(),
                        ruleset: realm.ruleset.clone(),
                        status: RealmSyncStatus::Failed,
                        changed: false,
                        bytes: 0,
                        duration_ms,
                        error: Some(error_text),
                    });
                }
            }
        }

        let prev_addon_houses = fs::read(layout.path(AddonFile::Houses)).ok();
        let placement = self.finalize_realms_placement(
            output_dir,
            cache_root,
            realms,
            current,
            current_faction,
            houses,
            &layout,
            trace,
        );

        if let Some(from) = stale_from {
            if placement.current_ok {
                let mut refreshed = Vec::new();
                if placement.any_written {
                    if layout.path(AddonFile::Houses).is_file() {
                        refreshed.push(HOUSES_FILENAME);
                    }
                    if layout.path(AddonFile::Active).is_file() {
                        refreshed.push(AddonFile::Active.file_name());
                    }
                }
                self.store_addon_format(output_dir, from, &refreshed, trace);
            }
        }

        let current_houses = fs::read(realm_houses_cache_path(cache_root, current.0, current.1))
            .ok()
            .map(|cached| {
                let addon_rewritten = placement.current_ok
                    && fs::read(layout.path(AddonFile::Houses)).ok() != prev_addon_houses;
                HousesSyncReport {
                    changed: current_houses_changed || addon_rewritten,
                    bytes: cached.len(),
                    houses: houses_in_file(&cached),
                }
            });

        let total_changed =
            results.iter().filter(|result| result.changed).count() + usize::from(extras_changed);

        Ok(MultiRealmSyncReport {
            results,
            app: manifest.app.clone(),
            total_changed,
            placement,
            current_houses,
        })
    }

    /// The active file of the split layout, from the primary file of the scope. The Vault's bytes are on this computer in
    /// the active file itself while it is raw, or in the raw copy while it is compact; they are downloaded only when
    /// neither has the checksum of the manifest. Returns whether they were downloaded.
    fn sync_split_active(
        &self,
        token: &str,
        machine_id: &str,
        layout: &OutputLayout,
        entry: &ManifestFile,
        refresh: bool,
        trace: &TraceContext,
    ) -> Result<bool, ApiError> {
        let copy = raw_active_copy_path(layout);
        let local = [layout.path(AddonFile::Active), copy.clone()]
            .into_iter()
            .filter(|_| !refresh)
            .filter_map(|path| fs::read(path).ok())
            .find(|bytes| sha256_hex(bytes) == entry.sha256);
        let downloaded = local.is_none();
        let bytes = match local {
            Some(bytes) => bytes,
            None => {
                let span = trace.child_span();
                let bytes = self.download_file_traced(token, machine_id, &entry.name, &span)?;
                verify_sha(&self.logger, &span, &bytes, &entry.sha256, &entry.name)?;
                bytes
            }
        };
        if layout.form() == PriceForm::Compact
            && !fs::read(&copy).is_ok_and(|current| current == bytes)
        {
            write_atomic(&self.logger, trace, &copy, &bytes, &entry.name)?;
        }
        self.write_price(layout, AddonFile::Active, &bytes, trace)?;
        Ok(downloaded)
    }

    /// Writes the raw bytes of an addon-facing price file in the form of the layout, when they change it.
    fn write_price(
        &self,
        layout: &OutputLayout,
        file: AddonFile,
        raw: &[u8],
        trace: &TraceContext,
    ) -> Result<bool, ApiError> {
        write_price_file(layout.form(), &layout.path(file), raw, &self.logger, trace)
            .map_err(|err| ApiError::InvalidResponse(format!("write {}: {err}", file.file_name())))
    }

    fn sync_extras_file(
        &self,
        token: &str,
        machine_id: &str,
        layout: &OutputLayout,
        manifest: &ManifestOut,
        force_refresh: bool,
        trace: &TraceContext,
    ) -> Result<bool, ApiError> {
        let Some(entry) = manifest
            .files
            .iter()
            .find(|entry| entry.name == EXTRAS_NAME)
        else {
            return Ok(false);
        };
        let target = layout.path(AddonFile::Extras);
        let needs_download = force_refresh
            || match fs::read(&target) {
                Ok(existing) => sha256_hex(&existing) != entry.sha256,
                Err(_) => true,
            };
        if !needs_download {
            return Ok(false);
        }
        let span = trace.child_span();
        let bytes = self.download_file_traced(token, machine_id, &entry.name, &span)?;
        verify_sha(&self.logger, &span, &bytes, &entry.sha256, &entry.name)?;
        write_atomic(&self.logger, &span, &target, &bytes, &entry.name)?;
        Ok(true)
    }

    #[allow(clippy::too_many_arguments)]
    fn finalize_realms_placement(
        &self,
        output_dir: &Path,
        cache_root: &Path,
        realms: &[RealmSpec],
        current: (&str, &str),
        current_faction: &str,
        houses: HouseChoice,
        layout: &OutputLayout,
        trace: &TraceContext,
    ) -> RealmPlacementReport {
        let keep: Vec<(&str, &str)> = realms
            .iter()
            .map(|realm| (realm.region.as_str(), realm.ruleset.as_str()))
            .collect();
        prune_realm_caches(cache_root, &keep, &self.logger, trace);

        let placement = place_realm_from_cache(
            output_dir,
            cache_root,
            realms,
            current,
            current_faction,
            houses,
            &self.logger,
            trace,
        );
        layout.remove_legacy_copies(&self.logger, trace);
        placement
    }

    #[allow(clippy::too_many_arguments)]
    fn sync_one_realm_to_cache(
        &self,
        token: &str,
        machine_id: &str,
        cache_root: &Path,
        realm: &RealmSpec,
        houses_entry: Option<&ManifestFile>,
        faction_entries: &[(&str, Option<&ManifestFile>)],
        force_refresh: bool,
        trace: &TraceContext,
    ) -> Result<RealmCacheSync, ApiError> {
        let dir = realm_cache_dir(cache_root, &realm.region, &realm.ruleset);
        let houses_cache = realm_houses_cache_path(cache_root, &realm.region, &realm.ruleset);
        let mut changed = false;
        let mut houses_changed = false;
        let mut total_bytes = 0usize;

        let houses_plan = self.prepare_cached_download(
            token,
            machine_id,
            houses_entry,
            &houses_cache,
            force_refresh,
            trace,
        )?;
        total_bytes += houses_plan.bytes;
        if let Some((entry, bytes)) = houses_plan.downloaded {
            fs::create_dir_all(&dir)
                .map_err(|err| ApiError::InvalidResponse(format!("create realm cache: {err}")))?;
            write_atomic(&self.logger, trace, &houses_cache, &bytes, &entry.name)?;
            changed = true;
            houses_changed = true;
        }

        for &(faction, primary_entry) in faction_entries {
            let active_cache =
                realm_active_cache_path(cache_root, &realm.region, &realm.ruleset, faction);
            let active_plan = self.prepare_cached_download(
                token,
                machine_id,
                primary_entry,
                &active_cache,
                force_refresh,
                trace,
            )?;
            total_bytes += active_plan.bytes;
            if let Some((entry, bytes)) = active_plan.downloaded {
                fs::create_dir_all(&dir).map_err(|err| {
                    ApiError::InvalidResponse(format!("create realm cache: {err}"))
                })?;
                write_atomic(&self.logger, trace, &active_cache, &bytes, &entry.name)?;
                changed = true;
            }
        }

        Ok(RealmCacheSync {
            changed,
            houses_changed,
            bytes: total_bytes,
        })
    }

    fn prepare_cached_download<'a>(
        &self,
        token: &str,
        machine_id: &str,
        entry: Option<&'a ManifestFile>,
        cache_path: &Path,
        force_refresh: bool,
        trace: &TraceContext,
    ) -> Result<CachedDownload<'a>, ApiError> {
        let Some(entry) = entry else {
            return Ok(CachedDownload {
                downloaded: None,
                bytes: 0,
            });
        };
        if !force_refresh {
            if let Ok(existing) = fs::read(cache_path) {
                if sha256_hex(&existing) == entry.sha256 {
                    return Ok(CachedDownload {
                        downloaded: None,
                        bytes: existing.len(),
                    });
                }
            }
        }
        let span = trace.child_span();
        let bytes = self.download_file_traced(token, machine_id, &entry.name, &span)?;
        verify_sha(&self.logger, &span, &bytes, &entry.sha256, &entry.name)?;
        let len = bytes.len();
        Ok(CachedDownload {
            downloaded: Some((entry, bytes)),
            bytes: len,
        })
    }

    /// The stored addon format when it is not the current one, `None` when it is. `Some(0)` when the state file cannot be
    /// read: the format is then unknown, and the failure is logged.
    fn stale_addon_format(&self, output_dir: &Path, trace: &TraceContext) -> Option<u32> {
        match load_etag_state(output_dir) {
            Ok(state) => (state.addon_format != ADDON_LUA_FORMAT).then_some(state.addon_format),
            Err(err) => {
                self.logger.warn(
                    "writer",
                    "addon_format_state_read_failed",
                    trace,
                    0,
                    json!({ "error": err.to_string() }),
                );
                Some(0)
            }
        }
    }

    /// Stores the current addon format once a stale pass has fetched its addon-facing copies. The bridge has no renderer of
    /// its own: the Vault publishes the bytes, so the refresh asks for them again. A state file that cannot be read is left
    /// as it is, and the next pass refreshes again.
    fn store_addon_format(
        &self,
        output_dir: &Path,
        from: u32,
        files: &[&str],
        trace: &TraceContext,
    ) {
        let mut state = match load_etag_state(output_dir) {
            Ok(state) => state,
            Err(err) => {
                self.logger.warn(
                    "writer",
                    "addon_format_state_write_skipped",
                    trace,
                    0,
                    json!({ "error": err.to_string() }),
                );
                return;
            }
        };
        state.addon_format = ADDON_LUA_FORMAT;
        if let Err(err) = write_etag_state(output_dir, &state, &self.logger, trace) {
            self.logger.warn(
                "writer",
                "addon_format_state_write_failed",
                trace,
                0,
                json!({ "error": err.to_string() }),
            );
            return;
        }
        self.logger.info(
            "writer",
            "addon_files_rewritten",
            trace,
            0,
            json!({ "from": from, "to": ADDON_LUA_FORMAT, "files": files, "source": "bridge" }),
        );
    }

    /// The houses file of the scope. The published whole file is cached in the Agio folder, in both layouts, and is
    /// downloaded only when its bytes change. The addon-facing `pricebook_houses.lua` is that file without the houses of
    /// [`houses_left_out`]: the active house in the split layout, and the houses the player unticked in the addon. It is
    /// written only when its content changes.
    #[allow(clippy::too_many_arguments)]
    fn sync_houses_file(
        &self,
        token: &str,
        machine_id: &str,
        layout: &OutputLayout,
        entry: &ManifestFile,
        active_faction: Option<&str>,
        choice: HouseChoice,
        refresh: bool,
        trace: &TraceContext,
    ) -> Result<HousesSyncReport, ApiError> {
        let cache = layout.root().join(&entry.name);
        let (whole, downloaded) = match fs::read(&cache) {
            Ok(bytes) if !refresh && sha256_hex(&bytes) == entry.sha256 => (bytes, false),
            _ => {
                let bytes = self.download_file_traced(token, machine_id, &entry.name, trace)?;
                verify_sha(&self.logger, trace, &bytes, &entry.sha256, &entry.name)?;
                write_atomic(&self.logger, trace, &cache, &bytes, &entry.name)?;
                (bytes, true)
            }
        };
        let left_out = houses_left_out(layout, active_faction, choice);
        let shown: Vec<u8> =
            houses_text_without(&String::from_utf8_lossy(&whole), &left_out).into_bytes();
        let written = self.write_price(layout, AddonFile::Houses, &shown, trace)?;
        Ok(HousesSyncReport {
            changed: downloaded || written,
            bytes: shown.len(),
            houses: houses_in_file(&shown),
        })
    }

    /// The history bundle of one house (`pricebook_history_<region>_<ruleset>_<faction>.json`), written into `output_dir`
    /// when its content changed. `bundle` is `None` when the manifest has no bundle for the house yet. `app` is the
    /// manifest's latest app release, whether or not there is a bundle.
    pub fn sync_history_bundle_to_dir(
        &self,
        token: &str,
        machine_id: &str,
        output_dir: &Path,
        region: &str,
        ruleset: &str,
        faction: &str,
    ) -> Result<HistoryBundleReport, ApiError> {
        self.sync_history_bundle_to_dir_traced(
            token,
            machine_id,
            output_dir,
            region,
            ruleset,
            faction,
            &TraceContext::new(),
        )
    }

    /// [`BridgeClient::sync_history_bundle_to_dir`] within `trace`.
    #[allow(clippy::too_many_arguments)]
    pub fn sync_history_bundle_to_dir_traced(
        &self,
        token: &str,
        machine_id: &str,
        output_dir: &Path,
        region: &str,
        ruleset: &str,
        faction: &str,
        trace: &TraceContext,
    ) -> Result<HistoryBundleReport, ApiError> {
        fs::create_dir_all(output_dir)
            .map_err(|err| ApiError::InvalidResponse(format!("create output_dir: {err}")))?;
        let name = history_bundle_file_name(region, ruleset, faction);
        let manifest = self.fetch_manifest_traced(token, machine_id, &trace.child_span())?;
        let app = manifest.app.clone();
        let Some(entry) = manifest.files.iter().find(|entry| entry.name == name) else {
            return Ok(HistoryBundleReport { app, bundle: None });
        };
        if !is_safe_file_name(&entry.name) {
            return Err(ApiError::InvalidResponse(format!(
                "unsafe file name in manifest: {}",
                entry.name
            )));
        }
        let target = output_dir.join(&entry.name);
        if let Ok(existing) = fs::read(&target) {
            if sha256_hex(&existing) == entry.sha256 {
                return Ok(HistoryBundleReport {
                    app,
                    bundle: Some(HistoryBundleSync {
                        file_name: entry.name.clone(),
                        bytes: existing.len(),
                        downloaded: false,
                    }),
                });
            }
        }
        let span = trace.child_span();
        let bytes = self.download_file_traced(token, machine_id, &entry.name, &span)?;
        verify_sha(&self.logger, &span, &bytes, &entry.sha256, &entry.name)?;
        write_atomic(&self.logger, &span, &target, &bytes, &entry.name)?;
        Ok(HistoryBundleReport {
            app,
            bundle: Some(HistoryBundleSync {
                file_name: entry.name.clone(),
                bytes: bytes.len(),
                downloaded: true,
            }),
        })
    }

    /// Sends one bridge request with its `traceparent` and returns the body of a success, at most `limit` bytes. The
    /// request is logged with its operation, status and duration; a failure is logged as well, with its reason (a body
    /// over the limit included). The token and the URL never reach a log.
    fn send(
        &self,
        request: RequestBuilder,
        operation: &str,
        trace: &TraceContext,
        limit: u64,
    ) -> Result<Vec<u8>, ApiError> {
        let started = Instant::now();
        let outcome = match request
            .header(TRACEPARENT_HEADER, trace.traceparent())
            .send()
        {
            Ok(mut resp) => {
                let status = resp.status();
                let retry_after = resp
                    .headers()
                    .get(reqwest::header::RETRY_AFTER)
                    .and_then(|value| value.to_str().ok())
                    .and_then(|value| value.trim().parse::<u64>().ok());
                let body = if status.is_success() {
                    http::read_limited(&mut resp, limit)
                } else {
                    Ok(http::read_error_body(&mut resp))
                };
                body.map(|body| (status, body, retry_after))
            }
            Err(err) => Err(ApiError::Transport(err.without_url().to_string())),
        };
        let duration_ms = elapsed_ms(started);
        let (status, body, retry_after) = match outcome {
            Ok(done) => done,
            Err(err) => {
                self.logger.error(
                    "bridge",
                    "request_failed",
                    trace,
                    duration_ms,
                    json!({ "operation": operation, "error": err.to_string() }),
                );
                return Err(err);
            }
        };
        if status.is_success() {
            self.logger.debug(
                "bridge",
                "request_done",
                trace,
                duration_ms,
                json!({ "operation": operation, "status": status.as_u16(), "bytes": body.len() }),
            );
            return Ok(body);
        }
        self.logger.warn(
            "bridge",
            "request_rejected",
            trace,
            duration_ms,
            json!({ "operation": operation, "status": status.as_u16() }),
        );
        Err(map_http_error_with(status, &body, retry_after))
    }
}

struct CachedDownload<'a> {
    downloaded: Option<(&'a ManifestFile, Vec<u8>)>,
    bytes: usize,
}

struct RealmCacheSync {
    changed: bool,
    houses_changed: bool,
    bytes: usize,
}

fn is_pass_level_error(err: &ApiError) -> bool {
    matches!(
        err,
        ApiError::GuestLimit { .. } | ApiError::UpdateRequired { .. } | ApiError::AddonMismatch(_)
    ) || err.is_device_revoked()
        || err.status_code() == Some(401)
}

fn effective_factions(realm: &RealmSpec) -> Vec<&str> {
    let mut out: Vec<&str> = Vec::new();
    for faction in &realm.factions {
        let trimmed = faction.as_str();
        if !trimmed.is_empty() && !out.contains(&trimmed) {
            out.push(trimmed);
        }
    }
    if out.is_empty() && !realm.faction.is_empty() {
        out.push(realm.faction.as_str());
    }
    out
}

/// What one bridge pass wrote: the pricebook files that changed, and the houses file of the scope when the manifest has one.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct BridgeSyncReport {
    pub pricebook_downloaded: usize,
    pub houses: Option<HousesSyncReport>,
    /// The latest app release the manifest announced (`None` when the server does not announce one).
    pub app: Option<AppRelease>,
}

/// What one history-bundle request returned: the manifest's app release, and the bundle when the manifest has one.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HistoryBundleReport {
    pub app: Option<AppRelease>,
    pub bundle: Option<HistoryBundleSync>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HousesSyncReport {
    /// Whether the houses content changed in this pass (the file was written).
    pub changed: bool,
    pub bytes: usize,
    /// How many of the three houses the file holds (0 to 3).
    pub houses: usize,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HistoryBundleSync {
    pub file_name: String,
    pub bytes: usize,
    /// Whether the bundle was downloaded in this call (its content changed).
    pub downloaded: bool,
}

/// How many houses a houses file holds: the faction tables of the generated file (`    horde = {`, one per house).
pub fn houses_in_file(bytes: &[u8]) -> usize {
    let text = String::from_utf8_lossy(bytes);
    HOUSE_FACTIONS
        .iter()
        .filter(|faction| text.contains(&format!("\n    {faction} = {{\n")))
        .count()
}

/// Checks downloaded bytes against the sha256 of their manifest entry. A mismatch is logged as a warning with the file
/// name and the reason, and returned as an error: the caller then writes nothing.
fn verify_sha(
    logger: &Logger,
    trace: &TraceContext,
    bytes: &[u8],
    expected: &str,
    name: &str,
) -> Result<(), ApiError> {
    if sha256_hex(bytes) == expected {
        return Ok(());
    }
    logger.warn(
        "bridge",
        "checksum_mismatch",
        trace,
        0,
        json!({
            "file": name,
            "reason": "sha256 of the download does not match the manifest entry",
            "bytes": bytes.len(),
        }),
    );
    Err(ApiError::InvalidResponse(format!(
        "checksum of {name} does not match the manifest"
    )))
}

/// Writes `bytes` to `target` through a unique temporary file in the same folder (see `atomic_write`). A failed
/// write leaves no temporary file behind.
fn write_atomic(
    logger: &Logger,
    trace: &TraceContext,
    target: &Path,
    bytes: &[u8],
    name: &str,
) -> Result<(), ApiError> {
    atomic_write(target, bytes, logger, trace)
        .map_err(|err| ApiError::InvalidResponse(format!("write {name}: {err}")))
}

fn elapsed_ms(started: Instant) -> u64 {
    u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX)
}

/// The extras file of the manifest: it belongs to every scope.
const EXTRAS_NAME: &str = "pricebook_extras.lua";

/// The primary file of a scope: the Blizzard one, else the largest. The extras file is never primary.
fn primary_candidate<'a>(scope: &[&'a ManifestFile]) -> Option<&'a ManifestFile> {
    let mut primary: Option<&ManifestFile> = None;
    for entry in scope
        .iter()
        .copied()
        .filter(|entry| entry.name != EXTRAS_NAME)
    {
        let is_better = match primary {
            None => true,
            Some(prev) => {
                let cur_blizz = entry.name.contains("_blizzard_");
                let prev_blizz = prev.name.contains("_blizzard_");
                (cur_blizz && !prev_blizz) || (cur_blizz == prev_blizz && entry.size > prev.size)
            }
        };
        if is_better {
            primary = Some(entry);
        }
    }
    primary
}

/// Whether a manifest file belongs to the scope of a region, a ruleset and a faction (an empty faction is every house of
/// the ruleset). The ruleset is a whole segment of the name, so `roleplay` never matches `roleplay_pvp`: after the
/// ruleset comes the faction, and with no faction one of the known houses (`HOUSE_FACTIONS`) must follow.
pub fn matches_target(file_name: &str, region: &str, ruleset: &str, faction: &str) -> bool {
    if file_name == EXTRAS_NAME {
        return true;
    }
    if !file_name.ends_with(".lua") {
        return false;
    }
    let Some(rest) = file_name.strip_prefix(&format!("pricebook_{region}_{ruleset}_")) else {
        return false;
    };
    if faction.is_empty() {
        HOUSE_FACTIONS
            .iter()
            .any(|known| rest.starts_with(&format!("{known}_")))
    } else {
        rest.starts_with(&format!("{faction}_"))
    }
}

/// The longest file name the bridge takes from the manifest.
const MAX_FILE_NAME_LEN: usize = 128;

/// Whether a manifest file name can be written as a file directly in the output folder. Only letters, digits, `.`, `_`
/// and `-` pass; no `..`, no leading or trailing dot, and no Windows device name (`CON`, `NUL`, `COM1`... with or without
/// an extension). A drive, a folder or a UNC path cannot pass, since it needs a separator or a colon.
pub fn is_safe_file_name(name: &str) -> bool {
    if name.is_empty() || name.len() > MAX_FILE_NAME_LEN || name.contains("..") {
        return false;
    }
    if name.starts_with('.') || name.ends_with('.') {
        return false;
    }
    if !name
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || c == '.' || c == '_' || c == '-')
    {
        return false;
    }
    let stem = name.split('.').next().unwrap_or_default();
    !is_reserved_windows_name(stem)
}

/// The device names Windows keeps for itself: they name a device, not a file, whatever their extension.
fn is_reserved_windows_name(stem: &str) -> bool {
    let upper = stem.to_ascii_uppercase();
    if matches!(upper.as_str(), "CON" | "PRN" | "AUX" | "NUL") {
        return true;
    }
    let number = upper
        .strip_prefix("COM")
        .or_else(|| upper.strip_prefix("LPT"));
    number.is_some_and(|digit| digit.len() == 1 && digit.bytes().all(|b| b.is_ascii_digit()))
}

pub fn sha256_hex(bytes: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    crate::logging::encode_lower_hex(&hasher.finalize())
}
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn safe_file_name_rejects_traversal() {
        assert!(is_safe_file_name("pricebook_active.lua"));
        assert!(!is_safe_file_name("../secret.lua"));
        assert!(!is_safe_file_name("sub/file.lua"));
        assert!(!is_safe_file_name(""));
    }

    #[test]
    fn a_manifest_name_cannot_leave_the_output_folder_by_any_form() {
        // A drive, a rooted path, a UNC path and a folder all need a colon or a separator: refused.
        for name in [
            "C:evil.lua",
            "C:\\Windows\\evil.lua",
            "\\\\server\\share\\evil.lua",
            "/etc/evil.lua",
            "sub\\evil.lua",
            "..\\evil.lua",
            ".",
            "..",
            ".hidden.lua",
            "pricebook.lua.",
            "pricebook.lua ",
        ] {
            assert!(!is_safe_file_name(name), "{name:?} must be refused");
        }
    }

    #[test]
    fn a_windows_device_name_is_refused_with_or_without_an_extension() {
        for name in [
            "CON", "con", "PRN", "AUX", "NUL", "CON.lua", "nul.json", "COM1", "com9.lua", "LPT1",
            "lpt5.txt",
        ] {
            assert!(!is_safe_file_name(name), "{name:?} must be refused");
        }
        // Names that only start like a device are ordinary files.
        for name in [
            "CONSOLE.lua",
            "COM10.lua",
            "NULLABLE.lua",
            "pricebook_us_normal_horde_blizzard_2_111.lua",
        ] {
            assert!(is_safe_file_name(name), "{name:?} must pass");
        }
    }

    #[test]
    fn a_name_longer_than_the_limit_is_refused() {
        let long = format!("{}.lua", "a".repeat(MAX_FILE_NAME_LEN));
        assert!(!is_safe_file_name(&long));
        assert!(is_safe_file_name(&format!(
            "{}.lua",
            "a".repeat(MAX_FILE_NAME_LEN - 4)
        )));
    }

    #[test]
    fn sha256_hex_matches_known_vector() {
        assert_eq!(
            sha256_hex(b"abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
    }

    #[test]
    fn matches_target_filters_by_region_ruleset_faction() {
        assert!(matches_target(
            "pricebook_extras.lua",
            "us",
            "normal",
            "alliance"
        ));
        assert!(matches_target(
            "pricebook_us_normal_alliance_blizzard_2_111.lua",
            "us",
            "normal",
            "alliance"
        ));
        assert!(!matches_target(
            "pricebook_us_pvp_alliance_blizzard_1_110.lua",
            "us",
            "normal",
            "alliance"
        ));
        assert!(!matches_target(
            "pricebook_us_normal_horde_blizzard_2_114.lua",
            "us",
            "normal",
            "alliance"
        ));
    }

    #[test]
    fn roleplay_scope_without_faction_skips_roleplay_pvp_files() {
        let files = [
            "pricebook_us_roleplay_horde_blizzard_2_111.lua",
            "pricebook_us_roleplay_alliance_blizzard_2_111.lua",
            "pricebook_us_roleplay_pvp_horde_blizzard_2_111.lua",
            "pricebook_us_roleplay_pvp_neutral_blizzard_2_111.lua",
        ];
        let picked: Vec<&str> = files
            .into_iter()
            .filter(|name| matches_target(name, "us", "roleplay", ""))
            .collect();
        assert_eq!(
            picked,
            [
                "pricebook_us_roleplay_horde_blizzard_2_111.lua",
                "pricebook_us_roleplay_alliance_blizzard_2_111.lua",
            ]
        );
    }

    #[test]
    fn roleplay_pvp_scope_without_faction_picks_only_its_own_files() {
        let files = [
            "pricebook_us_roleplay_horde_blizzard_2_111.lua",
            "pricebook_us_roleplay_pvp_horde_blizzard_2_111.lua",
            "pricebook_us_roleplay_pvp_alliance_blizzard_2_111.lua",
        ];
        let picked: Vec<&str> = files
            .into_iter()
            .filter(|name| matches_target(name, "us", "roleplay_pvp", ""))
            .collect();
        assert_eq!(
            picked,
            [
                "pricebook_us_roleplay_pvp_horde_blizzard_2_111.lua",
                "pricebook_us_roleplay_pvp_alliance_blizzard_2_111.lua",
            ]
        );
    }

    #[test]
    fn scope_with_faction_is_unchanged_by_the_ruleset_names() {
        let roleplay = "pricebook_us_roleplay_horde_blizzard_2_111.lua";
        let roleplay_pvp = "pricebook_us_roleplay_pvp_horde_blizzard_2_111.lua";
        assert!(matches_target(roleplay, "us", "roleplay", "horde"));
        assert!(!matches_target(roleplay_pvp, "us", "roleplay", "horde"));
        assert!(matches_target(roleplay_pvp, "us", "roleplay_pvp", "horde"));
        assert!(!matches_target(roleplay, "us", "roleplay_pvp", "horde"));
        assert!(!matches_target(
            "pricebook_us_roleplay_pvp_alliance_blizzard_2_111.lua",
            "us",
            "roleplay",
            "horde"
        ));
    }

    #[test]
    fn roleplay_scope_without_faction_matches_nothing_when_only_pvp_files_are_present() {
        let files = [
            "pricebook_us_roleplay_pvp_horde_blizzard_2_111.lua",
            "pricebook_us_roleplay_pvp_alliance_blizzard_2_111.lua",
            "pricebook_us_roleplay_pvp_neutral_blizzard_2_111.lua",
        ];
        assert!(files
            .iter()
            .all(|name| !matches_target(name, "us", "roleplay", "")));
    }

    #[test]
    fn the_houses_file_and_the_history_bundle_are_not_pricebook_files() {
        assert!(!matches_target(
            "pricebook_houses_us_normal.lua",
            "us",
            "normal",
            "horde"
        ));
        assert!(!matches_target(
            "pricebook_history_us_normal_horde.json",
            "us",
            "normal",
            "horde"
        ));
        assert!(!matches_target(
            "pricebook_houses.lua",
            "us",
            "normal",
            "horde"
        ));
    }

    #[test]
    fn houses_are_counted_by_their_faction_tables() {
        let body = |factions: &[&str]| {
            let mut text = String::from("local book = {\n  houses = {\n");
            for faction in factions {
                text.push_str(&format!(
                    "    {faction} = {{\n      as_of_date = nil,\n    }},\n"
                ));
            }
            text.push_str("  },\n}\n");
            text.into_bytes()
        };
        assert_eq!(houses_in_file(&body(&[])), 0);
        assert_eq!(houses_in_file(&body(&["horde"])), 1);
        assert_eq!(houses_in_file(&body(&["horde", "alliance", "neutral"])), 3);
        assert_eq!(houses_in_file(b"not a houses file"), 0);
    }

    #[test]
    fn a_checksum_that_does_not_match_the_manifest_is_refused() {
        let logger = Logger::with_writer(Box::new(std::io::sink()));
        let trace = TraceContext::new();
        let expected = sha256_hex(b"abc");
        assert!(verify_sha(&logger, &trace, b"abc", &expected, "file.lua").is_ok());
        assert!(verify_sha(&logger, &trace, b"abd", &expected, "file.lua").is_err());
    }

    const MANIFEST_BASE: &str = r#""schema":"agio_vault.manifest","schema_version":1,"updated_at":"2026-12-11T10:00:00Z","files":[]"#;

    #[test]
    fn manifest_with_app_release_parses_it() {
        let body = format!(
            r#"{{{MANIFEST_BASE},"app":{{"version":"0.12.2","notes":"Fixes","pub_date":"2026-12-11T10:00:00Z"}}}}"#
        );
        let manifest: ManifestOut = serde_json::from_str(&body).expect("parses");
        assert_eq!(
            manifest.app,
            Some(AppRelease {
                version: "0.12.2".to_owned(),
                notes: Some("Fixes".to_owned()),
                pub_date: Some("2026-12-11T10:00:00Z".to_owned()),
            })
        );
    }

    #[test]
    fn manifest_without_app_release_parses_with_none() {
        let body = format!("{{{MANIFEST_BASE}}}");
        let manifest: ManifestOut = serde_json::from_str(&body).expect("parses");
        assert_eq!(manifest.app, None);
    }

    #[test]
    fn app_release_notes_and_pub_date_are_optional() {
        let body = format!(r#"{{{MANIFEST_BASE},"app":{{"version":"0.12.2-dev.1"}}}}"#);
        let manifest: ManifestOut = serde_json::from_str(&body).expect("parses");
        let app = manifest.app.expect("app present");
        assert_eq!(app.version, "0.12.2-dev.1");
        assert_eq!(app.notes, None);
        assert_eq!(app.pub_date, None);
    }

    #[test]
    fn register_body_serializes_without_label_when_none() {
        let body = LicenseRegisterBody {
            activation_key: Some("AG-1234-5678-90AB-CDEF"),
            machine_id: "machine-01",
            label: None,
        };
        let json = serde_json::to_string(&body).expect("serialize");
        assert!(json.contains("activation_key"));
        assert!(json.contains("machine_id"));
        assert!(!json.contains("label"));
    }
}

#[cfg(test)]
mod guest_access_tests {
    use super::*;

    #[test]
    fn the_manifest_reads_the_access_block_of_a_guest() {
        let body = br#"{"schema":"agio_vault.manifest","schema_version":1,"updated_at":"2026-12-23T10:00:00Z","files":[],
            "access":{"plan":"free","kind":"guest","fetches_limit":2,"fetches_left":1,"last_fetch_at":"2026-12-23T09:00:00Z","next_fetch_at":null}}"#;
        let manifest: ManifestOut = serde_json::from_slice(body).expect("manifest");
        assert_eq!(
            manifest.access,
            Some(GuestAccess {
                plan: "free".to_owned(),
                kind: "guest".to_owned(),
                fetches_limit: Some(2),
                fetches_left: Some(1),
                last_fetch_at: Some("2026-12-23T09:00:00Z".to_owned()),
                next_fetch_at: None,
                period_seconds: None,
            })
        );
    }

    #[test]
    fn an_older_manifest_without_access_still_reads() {
        let body = br#"{"schema":"agio_vault.manifest","schema_version":1,"updated_at":"2026-12-23T10:00:00Z","files":[]}"#;
        let manifest: ManifestOut = serde_json::from_slice(body).expect("manifest");
        assert_eq!(manifest.access, None);
    }

    #[test]
    fn a_key_licence_has_no_fetch_limit() {
        let body = br#"{"token":"t","device_id":"d","license_id":"l","access":{"plan":"free","kind":"key","fetches_left":null}}"#;
        let out: LicenseRegisterOut = serde_json::from_slice(body).expect("register");
        assert_eq!(out.access.and_then(|a| a.fetches_left), None);
    }

    #[test]
    fn a_guest_registration_sends_no_activation_key() {
        let body = LicenseRegisterBody {
            activation_key: None,
            machine_id: "synthetic-machine",
            label: Some("agio-sync"),
        };
        let json = serde_json::to_value(&body).expect("json");
        assert!(json.get("activation_key").is_none());
        assert_eq!(json["machine_id"], "synthetic-machine");
    }

    #[test]
    fn ensure_local_addon_files_restores_stubbed_active_and_houses_from_local_cache() {
        let root =
            std::env::temp_dir().join(format!("agio-bridge-local-repair-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let addons = root.join("Interface").join("AddOns");
        let agio_dir = addons.join("Agio");
        let prices_dir = addons.join(crate::layout::PRICES_FOLDER);
        let houses_dir = addons.join(crate::layout::HOUSES_FOLDER);
        fs::create_dir_all(&agio_dir).expect("agio");
        fs::create_dir_all(&prices_dir).expect("prices");
        fs::create_dir_all(&houses_dir).expect("houses");
        fs::write(prices_dir.join(crate::layout::PRICES_TOC), "").expect("toc");

        // Empty CurseForge-style stubs in split folders.
        fs::write(
            prices_dir.join("pricebook_active.lua"),
            "-- Placeholder\nlocal _, ns = ...\nns.PricebookData = { items = { data = {} } }\n",
        )
        .expect("stub active");
        fs::write(
            houses_dir.join("pricebook_houses.lua"),
            "-- Placeholder\nlocal _, ns = ...\nns.PricebookHouses = {}\n",
        )
        .expect("stub houses");

        // Cached per-series Lua and whole houses file in Agio/.
        let real_active = "-- Generated by agio-sync.\nlocal _, ns = ...\nlocal book = {\n  schema = \"agio_vault.pricebook\",\n  series = {\n    region = \"us\",\n    ruleset = \"normal\",\n    faction = \"horde\",\n    external_key = \"blizzard:2:114\",\n  },\n  items = {\n    data = {\n      [2589] = \"100\",\n    },\n  },\n}\nns.PricebookData = book\n";
        fs::write(
            agio_dir.join("pricebook_us_normal_horde_blizzard_2_114.lua"),
            real_active,
        )
        .expect("cached series");
        let real_houses = "-- Generated\nlocal _, ns = ...\nlocal book = {\n  schema = \"agio_vault.pricebook_houses\",\n  schema_version = 1,\n  region = \"us\",\n  ruleset = \"normal\",\n  houses = {\n    alliance = {\n      data = { [2589] = \"90\" },\n    },\n    horde = {\n      data = { [2589] = \"100\" },\n    },\n  },\n}\nns.PricebookHouses = book\n";
        fs::write(agio_dir.join("pricebook_houses_us_normal.lua"), real_houses)
            .expect("cached houses");

        let ok = ensure_local_addon_files(
            &agio_dir,
            "us",
            "normal",
            "horde",
            HouseChoice::default(),
            &Logger::with_writer(Box::new(std::io::sink())),
            &TraceContext::new(),
        );
        assert!(ok, "active pricebook was repaired from local cache");
        assert!(active_file_has_data(
            &prices_dir.join("pricebook_active.lua")
        ));
        assert!(houses_file_has_data(
            &houses_dir.join("pricebook_houses.lua")
        ));
        let _ = fs::remove_dir_all(&root);
    }
}

/// Ensures the addon-facing price files contain real data (not missing or empty addon package stubs) using any cached
/// files already on disk. Called even when a guest pass waits on `Turn::Waiting` so an addon update that overwrote
/// files with stubs is repaired locally when possible, and returns whether the active file now has data.
#[allow(clippy::too_many_arguments)]
pub fn ensure_local_addon_files(
    output_dir: &Path,
    region: &str,
    ruleset: &str,
    faction: &str,
    houses: HouseChoice,
    logger: &Logger,
    trace: &TraceContext,
) -> bool {
    let layout = OutputLayout::detect(output_dir);
    let active_path = layout.path(AddonFile::Active);
    if !active_file_has_data(&active_path) {
        restore_active_from_local(&layout, region, ruleset, faction, logger, trace);
    }
    let houses_path = layout.path(AddonFile::Houses);
    if !houses_file_has_data(&houses_path) {
        restore_houses_from_local(&layout, region, ruleset, faction, houses, logger, trace);
    }
    layout.remove_legacy_copies(logger, trace);
    active_file_has_data(&active_path)
}

fn restore_active_from_local(
    layout: &OutputLayout,
    region: &str,
    ruleset: &str,
    faction: &str,
    logger: &Logger,
    trace: &TraceContext,
) {
    if faction.is_empty() {
        return;
    }
    let prefix = format!(
        "pricebook_{}_{}_{}_",
        crate::writer::safe_key(region),
        crate::writer::safe_key(ruleset),
        crate::writer::safe_key(faction)
    );
    let Ok(entries) = fs::read_dir(layout.root()) else {
        return;
    };
    let mut names: Vec<String> = entries
        .flatten()
        .filter_map(|e| e.file_name().to_str().map(str::to_owned))
        .filter(|name| name.starts_with(&prefix))
        .collect();
    names.sort();
    for name in &names {
        if let Some(stem) = name.strip_suffix(".json") {
            if let Ok(Some(_)) = rerender_series_lua(layout, stem, logger, trace) {
                if active_file_has_data(&layout.path(AddonFile::Active)) {
                    return;
                }
            }
        }
    }
    for name in &names {
        if name.ends_with(".lua") {
            let candidate = layout.root().join(name);
            if active_file_has_data(&candidate) {
                if let Ok(bytes) = fs::read(&candidate) {
                    let active = layout.path(AddonFile::Active);
                    let _ = write_price_file(layout.form(), &active, &bytes, logger, trace);
                    return;
                }
            }
        }
    }
}

fn restore_houses_from_local(
    layout: &OutputLayout,
    region: &str,
    ruleset: &str,
    faction: &str,
    houses: HouseChoice,
    logger: &Logger,
    trace: &TraceContext,
) {
    let active_faction = (!faction.is_empty()).then_some(faction);
    let whole_path = layout.root().join(houses_file_name(region, ruleset));
    if houses_file_has_data(&whole_path) {
        if let Ok(whole) = fs::read(&whole_path) {
            let left_out = houses_left_out(layout, active_faction, houses);
            let shown =
                houses_text_without(&String::from_utf8_lossy(&whole), &left_out).into_bytes();
            let target = layout.path(AddonFile::Houses);
            let _ = write_price_file(layout.form(), &target, &shown, logger, trace);
            return;
        }
    }
    let _ = rerender_houses_from_cache(
        layout,
        region,
        ruleset,
        active_faction,
        houses,
        logger,
        trace,
    );
}
