//! Device link routes of the Agio Vault API: a PC asks for a link code, the browser confirms it with the same code, and
//! the PC follows the state until the link is confirmed, the code expires, or the player cancels. Every route takes the
//! device's bearer token and machine id (`X-Machine-Id`). The client sends no state of its own: the Vault decides, and
//! the caller polls.

use crate::api::{map_http_error, ApiError};
use crate::bridge::{GuestAccess, MACHINE_ID_HEADER};
use crate::config::SecretToken;
use crate::http::{self, MAX_JSON_BYTES};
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
/// The `error` of a device the Vault has removed (`403`).
pub const DEVICE_REVOKED: &str = "device_revoked";

/// The answer of `POST /v1/link/start`: the code to show, how long it lives, and how often to ask for its state.
/// The address of the account page is not read from the answer: the caller builds it from its own constant host.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct LinkStart {
    pub code: String,
    pub expires_in: u64,
    pub poll_seconds: u64,
}

/// The state of a link code. `Pending` is a code still waiting for the browser; `Linked` is a confirmed link; `Expired`
/// is a code that ran out or was never confirmed; `MaxDevicesReached` is an account whose PCs are all taken, so this one
/// cannot be linked. A state this build does not know is `Unknown`: the caller keeps waiting and logs it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LinkState {
    Pending,
    Linked,
    Expired,
    MaxDevicesReached,
    #[serde(other)]
    Unknown,
}

/// What `POST /v1/link/unlink` changed on the Vault. `AlreadyRemoved` is a PC the Vault no longer has (removed on the
/// website: `403 device_revoked`) or no longer knows (`401`). Either way the PC is not linked any more.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UnlinkOutcome {
    Unlinked,
    AlreadyRemoved,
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
    machine_id: String,
}

impl LinkClient {
    pub fn new(
        base_url: impl Into<String>,
        token: SecretToken,
        machine_id: impl Into<String>,
    ) -> Result<Self, ApiError> {
        let base_url = base_url.into();
        let machine_id = machine_id.into();
        let machine_id = machine_id.trim();
        if machine_id.is_empty() {
            return Err(ApiError::Local("machine_id is empty".to_owned()));
        }
        let http = http::vault_client_builder(&base_url, Duration::from_secs(30))?
            .build()
            .map_err(|err| ApiError::Transport(err.to_string()))?;
        Ok(Self {
            http,
            base_url,
            token,
            machine_id: machine_id.to_owned(),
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

    /// `POST /v1/link/unlink`. Moves this device back to a guest licence. A device the Vault has already removed is
    /// answered `403 device_revoked`, and a token it no longer knows is `401`: both mean the PC is not linked any more,
    /// so they are an outcome, not an error.
    pub fn unlink(&self, trace: &TraceContext) -> Result<UnlinkOutcome, ApiError> {
        match self.call(Method::POST, LINK_UNLINK_PATH, trace) {
            Ok(bytes) => {
                let answer = serde_json::from_slice::<OkOut>(&bytes)
                    .map_err(|err| ApiError::InvalidResponse(err.to_string()))?;
                if answer.ok {
                    Ok(UnlinkOutcome::Unlinked)
                } else {
                    Err(ApiError::InvalidResponse(
                        "unlink answered without ok".to_owned(),
                    ))
                }
            }
            Err(ApiError::Unauthorized { .. }) => Ok(UnlinkOutcome::AlreadyRemoved),
            Err(err) if err.is_device_revoked() => Ok(UnlinkOutcome::AlreadyRemoved),
            Err(err) => Err(err),
        }
    }

    /// One request with the device's bearer token and the trace context. The body of a failed answer is only mapped to
    /// its status and code; it is never kept or logged here.
    fn call(&self, method: Method, path: &str, trace: &TraceContext) -> Result<Vec<u8>, ApiError> {
        let url = format!("{}{path}", self.base_url);
        let mut response = self
            .http
            .request(method, &url)
            .header(AUTHORIZATION, format!("Bearer {}", self.token.expose()))
            .header(MACHINE_ID_HEADER, &self.machine_id)
            .header(TRACEPARENT_HEADER, trace.traceparent())
            .send()
            .map_err(|err| ApiError::Transport(err.without_url().to_string()))?;
        let status = response.status();
        if !status.is_success() {
            let bytes = http::read_error_body(&mut response);
            return Err(map_http_error(status, &bytes));
        }
        http::read_limited(&mut response, MAX_JSON_BYTES)
    }
}
