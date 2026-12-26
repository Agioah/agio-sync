//! Device link routes of the Agio Vault API: a PC asks for a link code, the browser confirms it with the same code, and
//! the PC follows the state until the link is confirmed, the code expires, or the player cancels. Every route takes the
//! device's bearer token. The client sends no state of its own: the Vault decides, and the caller polls.

use crate::api::{map_http_error, ApiError};
use crate::bridge::GuestAccess;
use crate::config::SecretToken;
use crate::logging::TraceContext;
use reqwest::blocking::Client;
use reqwest::header::AUTHORIZATION;
use reqwest::Method;
use serde::Deserialize;
use std::time::Duration;

const TRACEPARENT_HEADER: &str = "traceparent";
const LINK_START_PATH: &str = "/v1/link/start";
const LINK_STATUS_PATH: &str = "/v1/link/status";
const LINK_UNLINK_PATH: &str = "/v1/link/unlink";

/// The answer of `POST /v1/link/start`: the code to show, how long it lives, and how often to ask for its state.
/// The address of the account page is not read from the answer: the caller builds it from its own constant host.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct LinkStart {
    pub code: String,
    pub expires_in: u64,
    pub poll_seconds: u64,
}

/// The state of a link code. `Pending` is a code still waiting for the browser; `Linked` is a confirmed link; `Expired`
/// is a code that ran out or was never confirmed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum LinkState {
    Pending,
    Linked,
    Expired,
}

/// The answer of `GET /v1/link/status`: the state of the newest code of this device, and the access the Vault gives now.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct LinkStatus {
    pub state: LinkState,
    #[serde(default)]
    pub access: Option<GuestAccess>,
}

#[derive(Debug, Deserialize)]
struct OkOut {
    ok: bool,
}

pub struct LinkClient {
    http: Client,
    base_url: String,
    token: SecretToken,
}

impl LinkClient {
    pub fn new(base_url: impl Into<String>, token: SecretToken) -> Result<Self, ApiError> {
        let http = Client::builder()
            .timeout(Duration::from_secs(30))
            .build()
            .map_err(|err| ApiError::Transport(err.to_string()))?;
        Ok(Self {
            http,
            base_url: base_url.into(),
            token,
        })
    }

    /// `POST /v1/link/start`. A device that already has a key is refused by the Vault (`has_key`).
    pub fn start(&self, trace: &TraceContext) -> Result<LinkStart, ApiError> {
        let bytes = self.call(Method::POST, LINK_START_PATH, trace)?;
        let start = serde_json::from_slice::<LinkStart>(&bytes)
            .map_err(|err| ApiError::InvalidResponse(err.to_string()))?;
        if start.code.trim().is_empty() {
            return Err(ApiError::InvalidResponse("empty link code".to_owned()));
        }
        Ok(start)
    }

    /// `GET /v1/link/status`. Asks the Vault for the newest code of this device, and the access it has now.
    pub fn status(&self, trace: &TraceContext) -> Result<LinkStatus, ApiError> {
        let bytes = self.call(Method::GET, LINK_STATUS_PATH, trace)?;
        serde_json::from_slice::<LinkStatus>(&bytes)
            .map_err(|err| ApiError::InvalidResponse(err.to_string()))
    }

    /// `POST /v1/link/unlink`. Moves this device back to a guest licence. A device the Vault has revoked is refused
    /// with `device_revoked`.
    pub fn unlink(&self, trace: &TraceContext) -> Result<(), ApiError> {
        let bytes = self.call(Method::POST, LINK_UNLINK_PATH, trace)?;
        let answer = serde_json::from_slice::<OkOut>(&bytes)
            .map_err(|err| ApiError::InvalidResponse(err.to_string()))?;
        if answer.ok {
            Ok(())
        } else {
            Err(ApiError::InvalidResponse(
                "unlink answered without ok".to_owned(),
            ))
        }
    }

    /// One request with the device's bearer token and the trace context. The body of a failed answer is only mapped to
    /// its status and code; it is never kept or logged here.
    fn call(&self, method: Method, path: &str, trace: &TraceContext) -> Result<Vec<u8>, ApiError> {
        let url = format!("{}{path}", self.base_url);
        let response = self
            .http
            .request(method, &url)
            .header(AUTHORIZATION, format!("Bearer {}", self.token.expose()))
            .header(TRACEPARENT_HEADER, trace.traceparent())
            .send()
            .map_err(|err| ApiError::Transport(err.without_url().to_string()))?;
        let status = response.status();
        let bytes = response
            .bytes()
            .map_err(|err| ApiError::Transport(err.to_string()))?;
        if !status.is_success() {
            return Err(map_http_error(status, &bytes));
        }
        Ok(bytes.to_vec())
    }
}
