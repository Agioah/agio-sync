use crate::config::SecretToken;
use crate::http::{self, MAX_DATA_BYTES, MAX_JSON_BYTES};
use crate::logging::TraceContext;
use reqwest::blocking::Client;
use reqwest::header::{ACCEPT_ENCODING, AUTHORIZATION, ETAG, IF_NONE_MATCH};
use reqwest::StatusCode;
use serde::{Deserialize, Serialize};
use serde_json::Number;
use std::collections::BTreeMap;
use std::time::Duration;
use thiserror::Error;

const TRACEPARENT_HEADER: &str = "traceparent";
/// The pricebook layout this client reads: our own column names and `salesPerDay` as a decimal.
pub const PRICEBOOK_SCHEMA_VERSION: u32 = 2;
/// The extras bundle layout this client reads (`GET /v1/exports/extras`).
pub const EXTRAS_SCHEMA_VERSION: u32 = 1;

#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
pub struct HouseOut {
    pub region: String,
    pub ruleset: String,
    pub faction: String,
    pub external_key: String,
    pub label: Option<String>,
    pub house_key: Option<i64>,
}

#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
pub struct PricebookSeriesOut {
    pub region: String,
    pub ruleset: String,
    pub faction: String,
    pub external_key: String,
    pub label: Option<String>,
}

/// Per item id: one value per column, in `columns` order. Copper values are integers and
/// `salesPerDay` is a decimal; each value keeps its JSON form (integer or float) for the Lua output.
#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
pub struct PricebookItemsOut {
    pub columns: Vec<String>,
    pub data: BTreeMap<String, Vec<Number>>,
}

/// The most item ids one `POST /v1/exports/history` request may carry (server limit).
pub const HISTORY_BATCH_LIMIT: usize = 500;

#[derive(Debug, Serialize)]
struct HistoryRequest<'a> {
    region: &'a str,
    ruleset: &'a str,
    faction: &'a str,
    item_ids: &'a [u64],
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct HistorySeriesOut {
    pub region: String,
    pub ruleset: String,
    pub faction: String,
    pub external_key: String,
}

/// The packed history of the requested items. `points` maps each item id (decimal string) with at least one
/// point to `<hourly>|<daily>`; `missing` lists the requested ids with no point (ascending).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct HistoryOut {
    #[serde(rename = "schema")]
    pub schema_name: String,
    pub schema_version: u32,
    pub series: HistorySeriesOut,
    pub as_of_date: Option<String>,
    pub points: BTreeMap<String, String>,
    pub missing: Vec<u64>,
}

#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
pub struct PricebookOut {
    pub schema: String,
    pub schema_version: u32,
    pub series: PricebookSeriesOut,
    pub as_of_date: Option<String>,
    pub no_value: i64,
    pub items: PricebookItemsOut,
}

#[derive(Debug, Clone)]
pub struct PricebookQuery<'a> {
    pub region: &'a str,
    pub ruleset: &'a str,
    pub faction: &'a str,
    /// Empty means "the server resolves the Blizzard house" (the desktop app); the response names it.
    pub external_key: &'a str,
}

#[derive(Debug)]
pub enum PricebookFetch {
    Modified {
        raw_json: Vec<u8>,
        parsed: Box<PricebookOut>,
        etag: Option<String>,
    },
    NotModified {
        etag: Option<String>,
    },
}

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
pub struct ExtraDatasetOut {
    pub version: u32,
    pub updated_at: String,
    #[serde(default)]
    pub item_ids: Option<Vec<u64>>,
    #[serde(flatten)]
    pub extra_fields: BTreeMap<String, serde_json::Value>,
}

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
pub struct ExtrasOut {
    pub schema: String,
    pub schema_version: u32,
    pub updated_at: Option<String>,
    pub datasets: BTreeMap<String, ExtraDatasetOut>,
}

#[derive(Debug)]
pub enum ExtrasFetch {
    Modified {
        raw_json: Vec<u8>,
        parsed: ExtrasOut,
        etag: Option<String>,
    },
    NotModified {
        etag: Option<String>,
    },
    NotAvailable,
}

#[derive(Debug, Deserialize)]
struct ErrorEnvelope {
    error: Option<ErrorField>,
}

/// The Vault answers an error in two shapes: `{"error":{"code":..,"message":..}}` on the device and export routes, and
/// `{"error":"code"}` on the link, guest and update routes. Both carry the same code.
#[derive(Debug, Deserialize)]
#[serde(untagged)]
enum ErrorField {
    Text(String),
    Body(ErrorBody),
}

#[derive(Debug, Deserialize)]
struct ErrorBody {
    code: Option<String>,
    message: Option<String>,
}

#[derive(Debug, Error)]
pub enum ApiError {
    #[error("unauthorized ({status}): {message}")]
    Unauthorized {
        status: u16,
        code: Option<String>,
        message: String,
    },

    #[error("not found ({status}): {message}")]
    NotFound {
        status: u16,
        code: Option<String>,
        message: String,
    },

    #[error("unexpected HTTP status {status}: {message}")]
    HttpStatus {
        status: u16,
        code: Option<String>,
        message: String,
    },

    #[error("{0}")]
    AddonMismatch(String),

    /// The Vault refuses this app build (HTTP 426, `error = "update_required"`): it is older than the latest release
    /// published more than three days ago. Prices stay paused until the app is updated.
    #[error("update required: the latest version is {latest_version}")]
    UpdateRequired { latest_version: String },

    /// A guest is over its price-fetch limit (HTTP 429). `code` is `guest_limit_reached` (the fetch limit),
    /// `guest_ip_limit_reached` (the cap on new guest licences of the address) or `limit_reached` (a linked account's
    /// window). It is not an error for the player: the app waits. `next_fetch_at` is the RFC 3339 time the Vault names, `retry_after_secs` the Retry-After header.
    #[error("guest limit reached ({code})")]
    GuestLimit {
        code: String,
        next_fetch_at: Option<String>,
        retry_after_secs: Option<u64>,
    },

    /// This PC could not keep what the Vault answered (machine id, token or state file).
    #[error("local storage: {0}")]
    Local(String),

    #[error("HTTP transport error: {0}")]
    Transport(String),

    #[error("invalid JSON response: {0}")]
    InvalidResponse(String),

    /// The Vault's answer, or the data it sent, is longer than the app reads (see `http::MAX_*_BYTES`). Nothing from it is
    /// used, and nothing is written.
    #[error("response is larger than {limit} bytes")]
    TooLarge { limit: u64 },
}

impl ApiError {
    pub fn status_code(&self) -> Option<u16> {
        match self {
            Self::Unauthorized { status, .. }
            | Self::NotFound { status, .. }
            | Self::HttpStatus { status, .. } => Some(*status),
            Self::UpdateRequired { .. } => Some(UPDATE_REQUIRED_STATUS),
            Self::GuestLimit { .. } => Some(429),
            Self::Transport(_)
            | Self::InvalidResponse(_)
            | Self::AddonMismatch(_)
            | Self::TooLarge { .. }
            | Self::Local(_) => None,
        }
    }

    /// The Vault removed this device (`403 device_revoked`): the PC is not linked to anything any more.
    pub fn is_device_revoked(&self) -> bool {
        self.status_code() == Some(403) && self.error_code() == Some(crate::link::DEVICE_REVOKED)
    }

    pub fn error_code(&self) -> Option<&str> {
        match self {
            Self::Unauthorized { code, .. }
            | Self::NotFound { code, .. }
            | Self::HttpStatus { code, .. } => code.as_deref(),
            Self::UpdateRequired { .. } => Some(UPDATE_REQUIRED_CODE),
            Self::GuestLimit { code, .. } => Some(code.as_str()),
            Self::Transport(_)
            | Self::InvalidResponse(_)
            | Self::AddonMismatch(_)
            | Self::TooLarge { .. }
            | Self::Local(_) => None,
        }
    }
}

pub struct PricebookClient {
    http: Client,
    base_url: String,
    token: SecretToken,
}

impl PricebookClient {
    pub fn new(base_url: impl Into<String>, token: SecretToken) -> Result<Self, ApiError> {
        let base_url = base_url.into();
        let http = http::vault_client_builder(&base_url, Duration::from_secs(60))?
            .gzip(true)
            .build()
            .map_err(|err| ApiError::Transport(err.to_string()))?;
        Ok(Self {
            http,
            base_url,
            token,
        })
    }

    pub fn get_houses(
        &self,
        region: &str,
        ruleset: &str,
        trace: &TraceContext,
    ) -> Result<Vec<HouseOut>, ApiError> {
        let url = format!("{}/v1/exports/houses", self.base_url);
        let auth_value = format!("Bearer {}", self.token.expose());

        let mut response = self
            .http
            .get(&url)
            .query(&[("region", region), ("ruleset", ruleset)])
            .header(AUTHORIZATION, auth_value)
            .header(TRACEPARENT_HEADER, trace.traceparent())
            .send()
            .map_err(|err| ApiError::Transport(err.without_url().to_string()))?;

        let status = response.status();
        if !status.is_success() {
            let body = http::read_error_body(&mut response);
            return Err(map_http_error(status, &body));
        }
        let body = http::read_limited(&mut response, MAX_JSON_BYTES)?;

        serde_json::from_slice::<Vec<HouseOut>>(&body)
            .map_err(|err| ApiError::InvalidResponse(err.to_string()))
    }

    pub fn get_pricebook(
        &self,
        query: &PricebookQuery<'_>,
        if_none_match: Option<&str>,
        trace: &TraceContext,
    ) -> Result<PricebookFetch, ApiError> {
        let url = format!("{}/v1/exports/pricebook", self.base_url);
        let auth_value = format!("Bearer {}", self.token.expose());

        // An empty external_key is not sent: the server then resolves the Blizzard house of the series.
        let mut params = vec![
            ("region", query.region),
            ("ruleset", query.ruleset),
            ("faction", query.faction),
        ];
        if !query.external_key.is_empty() {
            params.push(("external_key", query.external_key));
        }

        let mut request = self
            .http
            .get(&url)
            .query(&params)
            .header(AUTHORIZATION, auth_value)
            .header(ACCEPT_ENCODING, "gzip")
            .header(TRACEPARENT_HEADER, trace.traceparent());

        if let Some(etag) = if_none_match.map(str::trim).filter(|s| !s.is_empty()) {
            request = request.header(IF_NONE_MATCH, etag);
        }

        let mut response = request
            .send()
            .map_err(|err| ApiError::Transport(err.without_url().to_string()))?;

        let status = response.status();
        let etag = response
            .headers()
            .get(ETAG)
            .and_then(|val| val.to_str().ok())
            .map(ToOwned::to_owned);

        if status == StatusCode::NOT_MODIFIED {
            return Ok(PricebookFetch::NotModified { etag });
        }

        if !status.is_success() {
            let body = http::read_error_body(&mut response);
            return Err(map_http_error(status, &body));
        }
        let body = http::read_limited(&mut response, MAX_DATA_BYTES)?;

        let parsed = serde_json::from_slice::<PricebookOut>(&body)
            .map_err(|err| ApiError::InvalidResponse(err.to_string()))?;
        if parsed.schema_version != PRICEBOOK_SCHEMA_VERSION {
            return Err(ApiError::InvalidResponse(format!(
                "unsupported pricebook schema_version {} (expected {})",
                parsed.schema_version, PRICEBOOK_SCHEMA_VERSION
            )));
        }

        Ok(PricebookFetch::Modified {
            raw_json: body.to_vec(),
            parsed: Box::new(parsed),
            etag,
        })
    }

    /// `GET /v1/exports/extras`: app-unlocked datasets (`bis_leveling`, etc.) with ETag and gzip.
    /// Returns [`ExtrasFetch::NotAvailable`] on HTTP 404 so older servers never break pricebook sync.
    pub fn get_extras(
        &self,
        if_none_match: Option<&str>,
        trace: &TraceContext,
    ) -> Result<ExtrasFetch, ApiError> {
        let url = format!("{}/v1/exports/extras", self.base_url);
        let auth_value = format!("Bearer {}", self.token.expose());

        let mut request = self
            .http
            .get(&url)
            .header(AUTHORIZATION, auth_value)
            .header(ACCEPT_ENCODING, "gzip")
            .header(TRACEPARENT_HEADER, trace.traceparent());

        if let Some(etag) = if_none_match.map(str::trim).filter(|s| !s.is_empty()) {
            request = request.header(IF_NONE_MATCH, etag);
        }

        let mut response = request
            .send()
            .map_err(|err| ApiError::Transport(err.without_url().to_string()))?;

        let status = response.status();
        let etag = response
            .headers()
            .get(ETAG)
            .and_then(|val| val.to_str().ok())
            .map(ToOwned::to_owned);

        if status == StatusCode::NOT_MODIFIED {
            return Ok(ExtrasFetch::NotModified { etag });
        }
        if status == StatusCode::NOT_FOUND {
            return Ok(ExtrasFetch::NotAvailable);
        }

        if !status.is_success() {
            let body = http::read_error_body(&mut response);
            return Err(map_http_error(status, &body));
        }
        let body = http::read_limited(&mut response, MAX_DATA_BYTES)?;

        let parsed = serde_json::from_slice::<ExtrasOut>(&body)
            .map_err(|err| ApiError::InvalidResponse(err.to_string()))?;
        if parsed.schema_version != EXTRAS_SCHEMA_VERSION {
            return Err(ApiError::InvalidResponse(format!(
                "unsupported extras schema_version {} (expected {})",
                parsed.schema_version, EXTRAS_SCHEMA_VERSION
            )));
        }

        Ok(ExtrasFetch::Modified {
            raw_json: body.to_vec(),
            parsed,
            etag,
        })
    }
}

impl PricebookClient {
    /// `POST /v1/exports/history`: the packed history of up to [`HISTORY_BATCH_LIMIT`] item ids. Never sends
    /// `If-None-Match`: POST is not cached by HTTP (the once-a-day rule of the app is the cache).
    pub fn post_history(
        &self,
        region: &str,
        ruleset: &str,
        faction: &str,
        item_ids: &[u64],
        trace: &TraceContext,
    ) -> Result<HistoryOut, ApiError> {
        if item_ids.is_empty() || item_ids.len() > HISTORY_BATCH_LIMIT {
            return Err(ApiError::InvalidResponse(format!(
                "a history request carries 1 to {HISTORY_BATCH_LIMIT} ids, not {}",
                item_ids.len()
            )));
        }
        let url = format!("{}/v1/exports/history", self.base_url);
        let auth_value = format!("Bearer {}", self.token.expose());
        let body = HistoryRequest {
            region,
            ruleset,
            faction,
            item_ids,
        };
        let mut response = self
            .http
            .post(&url)
            .header(AUTHORIZATION, auth_value)
            .header(TRACEPARENT_HEADER, trace.traceparent())
            .json(&body)
            .send()
            .map_err(|err| ApiError::Transport(err.without_url().to_string()))?;
        let status = response.status();
        if !status.is_success() {
            let bytes = http::read_error_body(&mut response);
            return Err(map_http_error(status, &bytes));
        }
        let bytes = http::read_limited(&mut response, MAX_DATA_BYTES)?;
        serde_json::from_slice::<HistoryOut>(&bytes)
            .map_err(|err| ApiError::InvalidResponse(err.to_string()))
    }
}

/// The HTTP status the Vault answers with when the app build is too old to receive prices.
pub const UPDATE_REQUIRED_STATUS: u16 = 426;
/// The `error` value of that answer.
pub const UPDATE_REQUIRED_CODE: &str = "update_required";

/// The latest version of a `426 update_required` body, or `None` when the body is another error.
/// Its shape is `{"error": "update_required", "latest_version": "...", "published_at": "..."}`.
pub(crate) fn update_required_version(body: &[u8]) -> Option<String> {
    let value = serde_json::from_slice::<serde_json::Value>(body).ok()?;
    if value.get("error")?.as_str()? != UPDATE_REQUIRED_CODE {
        return None;
    }
    Some(
        value
            .get("latest_version")
            .and_then(serde_json::Value::as_str)
            .unwrap_or_default()
            .to_owned(),
    )
}

/// The `error` values of a guest's 429 (see `ApiError::GuestLimit`).
pub const GUEST_LIMIT_CODE: &str = "guest_limit_reached";
pub const GUEST_IP_LIMIT_CODE: &str = "guest_ip_limit_reached";
/// The `error` of a linked account's 429: its fetch window (two an hour) is full. It is a fetch limit like a guest's.
pub const ACCOUNT_LIMIT_CODE: &str = "limit_reached";

/// The guest limit of a 429 answer: its `error` is one of the guest codes. The time comes from `access.next_fetch_at`
/// when the body has it. Any other 429 is a generic status error.
pub(crate) fn guest_limit_error(
    status: StatusCode,
    body: &[u8],
    retry_after_secs: Option<u64>,
) -> Option<ApiError> {
    if status.as_u16() != 429 {
        return None;
    }
    let value = serde_json::from_slice::<serde_json::Value>(body).ok()?;
    let code = value.get("error")?.as_str()?;
    if ![GUEST_LIMIT_CODE, GUEST_IP_LIMIT_CODE, ACCOUNT_LIMIT_CODE].contains(&code) {
        return None;
    }
    let next_fetch_at = value
        .get("access")
        .and_then(|access| access.get("next_fetch_at"))
        .and_then(serde_json::Value::as_str)
        .map(str::to_owned);
    Some(ApiError::GuestLimit {
        code: code.to_owned(),
        next_fetch_at,
        retry_after_secs,
    })
}

pub(crate) fn map_http_error(status: StatusCode, body: &[u8]) -> ApiError {
    map_http_error_with(status, body, None)
}

/// [`map_http_error`] with the `Retry-After` seconds of the answer, which a guest limit reports.
pub(crate) fn map_http_error_with(
    status: StatusCode,
    body: &[u8],
    retry_after_secs: Option<u64>,
) -> ApiError {
    if let Some(limit) = guest_limit_error(status, body, retry_after_secs) {
        return limit;
    }
    if status.as_u16() == UPDATE_REQUIRED_STATUS {
        if let Some(latest_version) = update_required_version(body) {
            return ApiError::UpdateRequired { latest_version };
        }
    }
    let envelope = serde_json::from_slice::<ErrorEnvelope>(body).ok();
    let reason = || status.canonical_reason().unwrap_or("http error").to_owned();
    let (code, message) = match envelope.and_then(|e| e.error) {
        Some(ErrorField::Body(err)) => (err.code, err.message.unwrap_or_else(reason)),
        Some(ErrorField::Text(code)) => (Some(code), reason()),
        None => (None, reason()),
    };

    let code_num = status.as_u16();
    match status {
        StatusCode::UNAUTHORIZED => ApiError::Unauthorized {
            status: code_num,
            code,
            message,
        },
        StatusCode::NOT_FOUND => ApiError::NotFound {
            status: code_num,
            code,
            message,
        },
        _ => ApiError::HttpStatus {
            status: code_num,
            code,
            message,
        },
    }
}

#[cfg(test)]
mod guest_limit_tests {
    use super::*;

    #[test]
    fn a_guest_fetch_limit_429_reads_the_time_the_vault_names() {
        let body = br#"{"error":"guest_limit_reached","access":{"plan":"free","kind":"guest","fetches_left":0,"last_fetch_at":"2026-12-23T10:00:00Z","next_fetch_at":"2026-12-24T10:00:00Z"}}"#;
        let err = map_http_error_with(StatusCode::TOO_MANY_REQUESTS, body, Some(3600));
        assert!(matches!(
            &err,
            ApiError::GuestLimit { code, next_fetch_at, retry_after_secs }
                if code == "guest_limit_reached"
                    && next_fetch_at.as_deref() == Some("2026-12-24T10:00:00Z")
                    && *retry_after_secs == Some(3600)
        ));
        assert_eq!(err.status_code(), Some(429));
        assert_eq!(err.error_code(), Some("guest_limit_reached"));
    }

    #[test]
    fn the_guest_ip_cap_keeps_only_the_retry_after_seconds() {
        let body = br#"{"error":"guest_ip_limit_reached"}"#;
        let err = map_http_error_with(StatusCode::TOO_MANY_REQUESTS, body, Some(86_400));
        assert!(matches!(
            &err,
            ApiError::GuestLimit { code, next_fetch_at: None, retry_after_secs: Some(86_400) }
                if code == "guest_ip_limit_reached"
        ));
    }

    #[test]
    fn a_generic_rate_limit_stays_a_status_error() {
        let body = br#"{"error":"rate_limited"}"#;
        let err = map_http_error_with(StatusCode::TOO_MANY_REQUESTS, body, Some(60));
        assert!(matches!(err, ApiError::HttpStatus { status: 429, .. }));
    }
}

#[cfg(test)]
mod error_shape_tests {
    use super::*;

    #[test]
    fn a_string_error_keeps_its_code_on_the_link_routes() {
        let body = br#"{"error":"max_devices_reached"}"#;
        let err = map_http_error(StatusCode::FORBIDDEN, body);
        assert!(matches!(
            &err,
            ApiError::HttpStatus { status: 403, code: Some(code), .. } if code == "max_devices_reached"
        ));
    }

    #[test]
    fn an_object_error_keeps_its_code_and_message() {
        let body = br#"{"error":{"code":"unauthorized","message":"Unauthorized."}}"#;
        let err = map_http_error(StatusCode::UNAUTHORIZED, body);
        assert!(matches!(
            &err,
            ApiError::Unauthorized { status: 401, code: Some(code), message }
                if code == "unauthorized" && message == "Unauthorized."
        ));
    }

    #[test]
    fn a_null_or_missing_error_has_no_code() {
        let err = map_http_error(StatusCode::BAD_GATEWAY, br#"{"error":null}"#);
        assert!(matches!(err, ApiError::HttpStatus { code: None, .. }));
        let err = map_http_error(StatusCode::BAD_GATEWAY, b"not json");
        assert!(matches!(err, ApiError::HttpStatus { code: None, .. }));
    }
}

#[cfg(test)]
mod account_limit_tests {
    use super::*;

    #[test]
    fn an_account_window_429_is_a_fetch_limit_with_its_time() {
        let body = br#"{"error":"limit_reached","access":{"plan":"free","kind":"account","fetches_left":0,"next_fetch_at":"2026-12-25T11:00:00Z"}}"#;
        let err = map_http_error_with(StatusCode::TOO_MANY_REQUESTS, body, Some(600));
        assert!(matches!(
            &err,
            ApiError::GuestLimit { code, next_fetch_at, retry_after_secs }
                if code == "limit_reached"
                    && next_fetch_at.as_deref() == Some("2026-12-25T11:00:00Z")
                    && *retry_after_secs == Some(600)
        ));
    }
}

#[cfg(test)]
mod update_required_tests {
    use super::*;

    #[test]
    fn a_426_update_required_body_maps_to_update_required() {
        let body = br#"{"error":"update_required","latest_version":"0.13.0","published_at":"2026-12-01T10:00:00Z"}"#;
        let err = map_http_error(StatusCode::from_u16(426).expect("426"), body);
        assert!(matches!(
            &err,
            ApiError::UpdateRequired { latest_version } if latest_version == "0.13.0"
        ));
        assert_eq!(err.status_code(), Some(426));
        assert_eq!(err.error_code(), Some("update_required"));
    }

    #[test]
    fn a_426_without_the_update_required_code_stays_a_generic_status_error() {
        let body = br#"{"error":"upgrade_something_else"}"#;
        let err = map_http_error(StatusCode::from_u16(426).expect("426"), body);
        assert!(matches!(err, ApiError::HttpStatus { status: 426, .. }));
    }

    #[test]
    fn update_required_text_under_another_status_is_not_an_update_request() {
        let body = br#"{"error":"update_required","latest_version":"0.13.0"}"#;
        let err = map_http_error(StatusCode::INTERNAL_SERVER_ERROR, body);
        assert!(matches!(err, ApiError::HttpStatus { status: 500, .. }));
    }

    #[test]
    fn a_missing_latest_version_is_empty_not_a_failure_to_map() {
        assert_eq!(
            update_required_version(br#"{"error":"update_required"}"#),
            Some(String::new())
        );
        assert_eq!(update_required_version(b"not json"), None);
    }
}
