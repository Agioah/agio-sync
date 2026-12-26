//! Device routes of the Agio Vault API: registration of the public key and the signed token exchange.
//! These routes take no bearer token. The signature is made by the caller (the desktop app holds the key).

use crate::api::{map_http_error, ApiError};
use crate::http::{self, MAX_JSON_BYTES};
use crate::logging::TraceContext;
use reqwest::blocking::Client;
use reqwest::header::CONTENT_TYPE;
use serde::{Deserialize, Serialize};
use std::time::Duration;

const TRACEPARENT_HEADER: &str = "traceparent";

/// The exact bytes the server verifies: `device_id`, a newline, the UTC timestamp (RFC 3339).
pub fn challenge_message(device_id: &str, timestamp: &str) -> String {
    format!("{device_id}\n{timestamp}")
}

#[derive(Debug, Clone, Serialize)]
struct RegisterBody<'a> {
    public_key: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    label: Option<&'a str>,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct RegisterOut {
    pub device_id: String,
}

/// `created` is true for a new key (`201`) and false for a key the server already knew (`200`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Registration {
    pub device_id: String,
    pub created: bool,
}

#[derive(Debug, Clone, Serialize)]
struct TokenBody<'a> {
    device_id: &'a str,
    timestamp: &'a str,
    signature: &'a str,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct TokenOut {
    pub access_token: String,
    pub token_type: String,
    pub expires_in: u64,
}

pub struct DeviceClient {
    http: Client,
    base_url: String,
}

impl DeviceClient {
    pub fn new(base_url: impl Into<String>) -> Result<Self, ApiError> {
        let base_url = base_url.into();
        let http = http::vault_client_builder(&base_url, Duration::from_secs(30))?
            .build()
            .map_err(|err| ApiError::Transport(err.to_string()))?;
        Ok(Self { http, base_url })
    }

    /// `POST /v1/devices`. Idempotent for the same public key.
    pub fn register(
        &self,
        public_key_b64: &str,
        label: Option<&str>,
        trace: &TraceContext,
    ) -> Result<Registration, ApiError> {
        let url = format!("{}/v1/devices", self.base_url);
        let body = RegisterBody {
            public_key: public_key_b64,
            label,
        };
        let mut response = self
            .http
            .post(&url)
            .header(CONTENT_TYPE, "application/json")
            .header(TRACEPARENT_HEADER, trace.traceparent())
            .json(&body)
            .send()
            .map_err(|err| ApiError::Transport(err.without_url().to_string()))?;
        let status = response.status();
        if !status.is_success() {
            let bytes = http::read_error_body(&mut response);
            return Err(map_http_error(status, &bytes));
        }
        let bytes = http::read_limited(&mut response, MAX_JSON_BYTES)?;
        let parsed = serde_json::from_slice::<RegisterOut>(&bytes)
            .map_err(|err| ApiError::InvalidResponse(err.to_string()))?;
        Ok(Registration {
            device_id: parsed.device_id,
            created: status == reqwest::StatusCode::CREATED,
        })
    }

    /// `POST /v1/auth/device-token`. The signature is Ed25519 over [`challenge_message`], base64.
    pub fn request_token(
        &self,
        device_id: &str,
        timestamp: &str,
        signature_b64: &str,
        trace: &TraceContext,
    ) -> Result<TokenOut, ApiError> {
        let url = format!("{}/v1/auth/device-token", self.base_url);
        let body = TokenBody {
            device_id,
            timestamp,
            signature: signature_b64,
        };
        let mut response = self
            .http
            .post(&url)
            .header(CONTENT_TYPE, "application/json")
            .header(TRACEPARENT_HEADER, trace.traceparent())
            .json(&body)
            .send()
            .map_err(|err| ApiError::Transport(err.without_url().to_string()))?;
        let status = response.status();
        if !status.is_success() {
            let bytes = http::read_error_body(&mut response);
            return Err(map_http_error(status, &bytes));
        }
        let bytes = http::read_limited(&mut response, MAX_JSON_BYTES)?;
        serde_json::from_slice::<TokenOut>(&bytes)
            .map_err(|err| ApiError::InvalidResponse(err.to_string()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn challenge_message_is_device_id_newline_timestamp() {
        assert_eq!(
            challenge_message("42", "2026-12-02T10:00:00Z"),
            "42\n2026-12-02T10:00:00Z"
        );
    }
}
