//! The upload of the player's Full Scan prices to the Vault (`POST /v1/scans`). Only the prices that changed since the
//! last accepted upload are sent, gzip-compressed and signed with the device token.

use std::collections::BTreeMap;
use std::io::Write;
use std::path::Path;
use std::time::{Duration, Instant};

use chrono::Utc;
use flate2::{write::GzEncoder, Compression};
use rand::Rng;
use reqwest::blocking::Client;
use reqwest::StatusCode;
use serde::{Deserialize, Serialize};
use serde_json::json;
use sha2::{Digest, Sha256};
use thiserror::Error;

use crate::bridge::MACHINE_ID_HEADER;
use crate::config::SecretToken;
use crate::http::{self, MAX_JSON_BYTES};
use crate::logging::{LogLevel, Logger, TraceContext};
use crate::writer::atomic_write;

pub const SCANS_PATH: &str = "/v1/scans";
pub const SCAN_SCHEMA: &str = "agio_vault.scan";
pub const SCAN_SCHEMA_VERSION: u32 = 1;
/// The Worker's limit of the compressed body.
pub const MAX_BODY_BYTES: usize = 512 * 1024;
pub const MAX_ITEMS_PER_UPLOAD: usize = 20_000;
pub const MAX_ITEM_PRICE_COPPER: u64 = 99_999_999_999;

const SHA256_BLOCK_SIZE: usize = 64;
const REQUEST_TIMEOUT: Duration = Duration::from_secs(30);
const LOG_MODULE: &str = "scans";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScanItem {
    pub item_id: u32,
    pub price: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScanPayload {
    pub schema: String,
    pub version: u32,
    pub region: String,
    pub ruleset: String,
    pub faction: String,
    pub scan_started_at: String,
    pub scan_ended_at: String,
    pub app_version: String,
    pub addon_version: String,
    pub items: Vec<ScanItem>,
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct ScanHouseKey {
    pub region: String,
    pub ruleset: String,
    pub faction: String,
}

impl ScanHouseKey {
    pub fn as_key(&self) -> String {
        format!("{}:{}:{}", self.region, self.ruleset, self.faction)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScanUploadAccepted {
    pub ok: bool,
    pub upload_id: String,
}

#[derive(Debug, Error)]
pub enum ScanError {
    #[error("invalid server URL: {0}")]
    InvalidUrl(String),
    #[error("invalid scan payload: {0}")]
    InvalidPayload(String),
    #[error("scan payload too large: {size} bytes (limit {limit} bytes)")]
    PayloadTooLarge { size: usize, limit: usize },
    #[error("unauthorized scan upload")]
    Unauthorized,
    #[error("scan uploads are banned for this device")]
    Banned,
    #[error("scan upload rate limited")]
    RateLimited,
    #[error("HTTP {status}: {message}")]
    Http { status: u16, message: String },
    #[error("transport error: {0}")]
    Transport(String),
    #[error("writer error: {0}")]
    Writer(String),
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
    #[error("JSON error: {0}")]
    Json(#[from] serde_json::Error),
}

impl ScanError {
    /// Whether sending the same scan again can never work: the server refused its content or the sender. Any other
    /// failure (network, rate limit, credentials, server error) is tried again on a later pass.
    pub fn is_permanent(&self) -> bool {
        match self {
            Self::Banned | Self::InvalidPayload(_) | Self::PayloadTooLarge { .. } => true,
            Self::Http { status, .. } => matches!(status, 400 | 413),
            _ => false,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScanSignatureHeaders {
    pub timestamp: String,
    pub nonce: String,
    pub signature: String,
}

/// What was already sent for one house: the last Full Scan handled and the last accepted price of each item.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct HouseUploadState {
    pub last_scan_unix: i64,
    pub prices: BTreeMap<u32, u64>,
}

/// The upload state of every house, by [`ScanHouseKey::as_key`]. Kept in the app's local data folder.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScanDeltaState {
    pub houses: BTreeMap<String, HouseUploadState>,
}

impl ScanDeltaState {
    /// Whether a Full Scan of the house made at `scan_unix` was already handled.
    pub fn is_handled(&self, house_key: &str, scan_unix: i64) -> bool {
        self.houses
            .get(house_key)
            .is_some_and(|house| scan_unix <= house.last_scan_unix)
    }

    /// The items whose price is new or differs from the last accepted one.
    pub fn compute_delta(&self, house_key: &str, items: &[ScanItem]) -> Vec<ScanItem> {
        let previous = self.houses.get(house_key);
        items
            .iter()
            .filter(|item| {
                previous.and_then(|house| house.prices.get(&item.item_id)) != Some(&item.price)
            })
            .cloned()
            .collect()
    }

    pub fn record_accepted(&mut self, house_key: &str, accepted_items: &[ScanItem]) {
        let house = self.houses.entry(house_key.to_string()).or_default();
        for item in accepted_items {
            house.prices.insert(item.item_id, item.price);
        }
    }

    /// Marks a Full Scan as handled, so it is never compared or sent again.
    pub fn mark_handled(&mut self, house_key: &str, scan_unix: i64) {
        let house = self.houses.entry(house_key.to_string()).or_default();
        house.last_scan_unix = house.last_scan_unix.max(scan_unix);
    }

    pub fn load_from_path(path: &Path) -> Result<Self, ScanError> {
        match std::fs::read_to_string(path) {
            Ok(raw) => Ok(serde_json::from_str(&raw)?),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(Self::default()),
            Err(err) => Err(ScanError::Io(err)),
        }
    }

    pub fn save_to_path(
        &self,
        path: &Path,
        logger: &Logger,
        trace: &TraceContext,
    ) -> Result<(), ScanError> {
        let json = serde_json::to_vec(self)?;
        atomic_write(path, &json, logger, trace)
            .map_err(|err| ScanError::Writer(err.to_string()))?;
        Ok(())
    }
}

pub fn sha256_hex(bytes: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    bytes_to_hex(&hasher.finalize())
}

/// RFC 2104 HMAC-SHA256 using `sha2::Sha256`.
pub fn hmac_sha256_hex(secret: &[u8], message: &[u8]) -> String {
    let mut key_block = [0u8; SHA256_BLOCK_SIZE];
    if secret.len() > SHA256_BLOCK_SIZE {
        let mut hasher = Sha256::new();
        hasher.update(secret);
        let digest = hasher.finalize();
        key_block[..digest.len()].copy_from_slice(&digest);
    } else {
        key_block[..secret.len()].copy_from_slice(secret);
    }

    let mut ipad = [0x36u8; SHA256_BLOCK_SIZE];
    let mut opad = [0x5cu8; SHA256_BLOCK_SIZE];
    for i in 0..SHA256_BLOCK_SIZE {
        ipad[i] ^= key_block[i];
        opad[i] ^= key_block[i];
    }

    let mut inner = Sha256::new();
    inner.update(ipad);
    inner.update(message);
    let inner_hash = inner.finalize();

    let mut outer = Sha256::new();
    outer.update(opad);
    outer.update(inner_hash);
    bytes_to_hex(&outer.finalize())
}

pub fn generate_nonce() -> String {
    let mut bytes = [0u8; 16];
    rand::rng().fill_bytes(&mut bytes);
    bytes_to_hex(&bytes)
}

pub fn sign_scan_request(
    token: &SecretToken,
    body: &[u8],
    timestamp_secs: i64,
    nonce: &str,
) -> ScanSignatureHeaders {
    let body_hash = sha256_hex(body);
    let canonical = format!("POST\n{SCANS_PATH}\n{timestamp_secs}\n{nonce}\n{body_hash}");
    let signature = hmac_sha256_hex(token.expose().as_bytes(), canonical.as_bytes());
    ScanSignatureHeaders {
        timestamp: timestamp_secs.to_string(),
        nonce: nonce.to_string(),
        signature,
    }
}

fn bytes_to_hex(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        out.push(hex_nibble(byte >> 4));
        out.push(hex_nibble(byte & 0x0f));
    }
    out
}

fn hex_nibble(value: u8) -> char {
    match value {
        0..=9 => (b'0' + value) as char,
        10..=15 => (b'a' + (value - 10)) as char,
        _ => '0',
    }
}

fn gzip(bytes: &[u8]) -> Result<Vec<u8>, ScanError> {
    let mut encoder = GzEncoder::new(Vec::new(), Compression::default());
    encoder.write_all(bytes)?;
    Ok(encoder.finish()?)
}

fn normalize_base_url(raw: &str) -> Result<String, ScanError> {
    let trimmed = raw.trim().trim_end_matches('/');
    http::check_server_url(trimmed, cfg!(debug_assertions))
        .map_err(|err| ScanError::InvalidUrl(err.to_string()))?;
    Ok(trimmed.to_string())
}

fn validate_payload(payload: &ScanPayload) -> Result<(), ScanError> {
    if payload.items.is_empty() {
        return Err(ScanError::InvalidPayload("no items".to_string()));
    }
    if payload.items.len() > MAX_ITEMS_PER_UPLOAD {
        return Err(ScanError::InvalidPayload(format!(
            "item count {} exceeds limit {}",
            payload.items.len(),
            MAX_ITEMS_PER_UPLOAD
        )));
    }
    for item in &payload.items {
        if item.price == 0 || item.price > MAX_ITEM_PRICE_COPPER {
            return Err(ScanError::InvalidPayload(format!(
                "item {} price {} is out of range",
                item.item_id, item.price
            )));
        }
    }
    Ok(())
}

pub struct ScanClient {
    base_url: String,
    http: Client,
}

impl ScanClient {
    pub fn new(base_url: &str) -> Result<Self, ScanError> {
        let base_url = normalize_base_url(base_url)?;
        let http = http::vault_client_builder(&base_url, REQUEST_TIMEOUT)
            .map_err(|err| ScanError::Transport(err.to_string()))?
            .build()
            .map_err(|err| ScanError::Transport(err.without_url().to_string()))?;
        Ok(Self { base_url, http })
    }

    pub fn upload_scan(
        &self,
        token: &SecretToken,
        machine_id: &str,
        payload: &ScanPayload,
        trace: &TraceContext,
        logger: Option<&Logger>,
    ) -> Result<ScanUploadAccepted, ScanError> {
        validate_payload(payload)?;
        let body = gzip(&serde_json::to_vec(payload)?)?;
        if body.len() > MAX_BODY_BYTES {
            return Err(ScanError::PayloadTooLarge {
                size: body.len(),
                limit: MAX_BODY_BYTES,
            });
        }

        let started = Instant::now();
        let timestamp_secs = Utc::now().timestamp();
        let nonce = generate_nonce();
        let sig = sign_scan_request(token, &body, timestamp_secs, &nonce);
        let url = format!("{}{}", self.base_url, SCANS_PATH);

        if let Some(log) = logger {
            log.log(
                LogLevel::Info,
                LOG_MODULE,
                "scan_upload_started",
                trace,
                0,
                json!({
                    "region": payload.region,
                    "ruleset": payload.ruleset,
                    "faction": payload.faction,
                    "item_count": payload.items.len(),
                    "body_bytes": body.len(),
                }),
            );
        }

        let mut response = self
            .http
            .post(&url)
            .header("Authorization", format!("Bearer {}", token.expose()))
            .header(MACHINE_ID_HEADER, machine_id)
            .header("Content-Type", "application/json")
            .header("Content-Encoding", "gzip")
            .header("X-Agio-Timestamp", &sig.timestamp)
            .header("X-Agio-Nonce", &sig.nonce)
            .header("X-Agio-Signature", &sig.signature)
            .header("traceparent", trace.traceparent())
            .body(body)
            .send()
            .map_err(|err| {
                let message = err.without_url().to_string();
                if let Some(log) = logger {
                    log.log(
                        LogLevel::Error,
                        LOG_MODULE,
                        "scan_upload_transport_error",
                        trace,
                        started.elapsed().as_millis() as u64,
                        json!({ "error": message }),
                    );
                }
                ScanError::Transport(message)
            })?;

        let status = response.status();
        let duration_ms = started.elapsed().as_millis() as u64;

        match status {
            StatusCode::ACCEPTED => {
                let body = http::read_limited(&mut response, MAX_JSON_BYTES)
                    .map_err(|err| ScanError::Transport(err.to_string()))?;
                let accepted: ScanUploadAccepted = serde_json::from_slice(&body)?;
                if let Some(log) = logger {
                    log.log(
                        LogLevel::Info,
                        LOG_MODULE,
                        "scan_upload_accepted",
                        trace,
                        duration_ms,
                        json!({
                            "upload_id": accepted.upload_id,
                            "item_count": payload.items.len(),
                        }),
                    );
                }
                Ok(accepted)
            }
            StatusCode::FORBIDDEN => {
                if let Some(log) = logger {
                    log.log(
                        LogLevel::Warn,
                        LOG_MODULE,
                        "scan_upload_banned",
                        trace,
                        duration_ms,
                        json!({ "status": status.as_u16() }),
                    );
                }
                Err(ScanError::Banned)
            }
            StatusCode::UNAUTHORIZED => {
                if let Some(log) = logger {
                    log.log(
                        LogLevel::Warn,
                        LOG_MODULE,
                        "scan_upload_unauthorized",
                        trace,
                        duration_ms,
                        json!({ "status": status.as_u16() }),
                    );
                }
                Err(ScanError::Unauthorized)
            }
            StatusCode::TOO_MANY_REQUESTS => {
                if let Some(log) = logger {
                    log.log(
                        LogLevel::Warn,
                        LOG_MODULE,
                        "scan_upload_rate_limited",
                        trace,
                        duration_ms,
                        json!({ "status": status.as_u16() }),
                    );
                }
                Err(ScanError::RateLimited)
            }
            other => {
                // The answer's text is not logged or kept: the status and its reason are enough for the player.
                if let Some(log) = logger {
                    log.log(
                        LogLevel::Error,
                        LOG_MODULE,
                        "scan_upload_failed",
                        trace,
                        duration_ms,
                        json!({ "status": other.as_u16() }),
                    );
                }
                Err(ScanError::Http {
                    status: other.as_u16(),
                    message: other.canonical_reason().unwrap_or("error").to_owned(),
                })
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_payload(items: Vec<ScanItem>) -> ScanPayload {
        ScanPayload {
            schema: SCAN_SCHEMA.to_string(),
            version: SCAN_SCHEMA_VERSION,
            region: "us".to_string(),
            ruleset: "normal".to_string(),
            faction: "alliance".to_string(),
            scan_started_at: "2026-01-01T00:00:00Z".to_string(),
            scan_ended_at: "2026-01-01T00:01:00Z".to_string(),
            app_version: "1.0.0".to_string(),
            addon_version: "1.0.0".to_string(),
            items,
        }
    }

    #[test]
    fn hmac_sha256_matches_rfc_4231_case_2() {
        let mac = hmac_sha256_hex(b"Jefe", b"what do ya want for nothing?");
        assert_eq!(
            mac,
            "5bdcc146bf60754e6a042426089575c75a003f089d2739839dec58b964ec3843"
        );
    }

    #[test]
    fn sign_scan_request_uses_canonical_format() {
        let token = SecretToken::new("synthetic-token").unwrap();
        let body = br#"{"hello":"world"}"#;
        let ts = 1_700_000_000;
        let nonce = "deadbeef";
        let headers = sign_scan_request(&token, body, ts, nonce);

        let body_hash = sha256_hex(body);
        let expected_canonical = format!("POST\n/v1/scans\n{ts}\n{nonce}\n{body_hash}");
        let expected_sig = hmac_sha256_hex(b"synthetic-token", expected_canonical.as_bytes());

        assert_eq!(headers.timestamp, "1700000000");
        assert_eq!(headers.nonce, nonce);
        assert_eq!(headers.signature, expected_sig);
    }

    fn item(item_id: u32, price: u64) -> ScanItem {
        ScanItem { item_id, price }
    }

    #[test]
    fn delta_state_filters_unchanged_items_and_persists() {
        let mut state = ScanDeltaState::default();
        let house = "us:normal:alliance";
        let initial = vec![item(10, 500), item(20, 1200)];

        assert_eq!(state.compute_delta(house, &initial), initial);
        state.record_accepted(house, &initial);
        state.mark_handled(house, 1_000);
        assert!(state.compute_delta(house, &initial).is_empty());
        assert_eq!(
            state.compute_delta(house, &[item(10, 500), item(20, 1500)]),
            vec![item(20, 1500)]
        );
        assert_eq!(
            state.compute_delta("us:normal:horde", &initial),
            initial,
            "each house has its own prices"
        );

        let path = std::env::temp_dir().join(format!("agio-scan-delta-{}.json", generate_nonce()));
        let logger = Logger::stderr();
        let trace = TraceContext::new();
        state.save_to_path(&path, &logger, &trace).unwrap();
        let loaded = ScanDeltaState::load_from_path(&path).unwrap();
        let _ = std::fs::remove_file(&path);
        assert_eq!(loaded, state);
    }

    #[test]
    fn a_handled_scan_is_not_handled_again_and_never_goes_back() {
        let mut state = ScanDeltaState::default();
        assert!(!state.is_handled("h", 100));
        state.mark_handled("h", 100);
        state.mark_handled("h", 50);
        assert!(state.is_handled("h", 100));
        assert!(!state.is_handled("h", 101));
    }

    #[test]
    fn invalid_payloads_are_refused_before_any_request() {
        let client = ScanClient::new("https://example.invalid").unwrap();
        let token = SecretToken::new("synthetic-token").unwrap();
        let trace = TraceContext::new();
        let too_many = (1..=MAX_ITEMS_PER_UPLOAD as u32 + 1)
            .map(|id| item(id, 100))
            .collect();
        for items in [vec![], vec![item(1, 0)], too_many] {
            let err = client
                .upload_scan(&token, "machine", &sample_payload(items), &trace, None)
                .unwrap_err();
            assert!(matches!(err, ScanError::InvalidPayload(_)));
            assert!(err.is_permanent());
        }
    }

    #[test]
    fn the_largest_upload_fits_the_worker_limit_once_compressed() {
        // Spread prices, so the size is close to a real scan and not to a run of equal values.
        let items: Vec<ScanItem> = (1..=MAX_ITEMS_PER_UPLOAD as u32)
            .map(|id| item(id * 11, (u64::from(id) * 7_919_317) % 9_999_991 + 1))
            .collect();
        let raw = serde_json::to_vec(&sample_payload(items)).unwrap();
        assert!(raw.len() > MAX_BODY_BYTES, "it would not fit uncompressed");
        assert!(gzip(&raw).unwrap().len() < MAX_BODY_BYTES);
    }

    #[test]
    fn only_refusals_of_the_content_or_the_sender_are_permanent() {
        let http = |status| ScanError::Http {
            status,
            message: String::new(),
        };
        assert!(http(400).is_permanent() && http(413).is_permanent());
        assert!(ScanError::Banned.is_permanent());
        assert!(!http(404).is_permanent() && !http(500).is_permanent());
        assert!(!ScanError::RateLimited.is_permanent());
        assert!(!ScanError::Unauthorized.is_permanent());
        assert!(!ScanError::Transport(String::new()).is_permanent());
    }
}
