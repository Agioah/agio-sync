//! Activation of this device: the machine id, the license activation and the activation token. The state file
//! (`activation.json`) holds ids only. The token lives in the OS credential store or, when that store fails, in a
//! DPAPI-protected fallback file (see `secrets`). Every state write is atomic. A damaged state file is kept as a copy
//! before anything else happens, so the machine id is never silently replaced.

use crate::fsutil::write_atomic;
use crate::secrets::{from_keyring, read_secret, write_secret, StoreError};
use crate::{endpoint, paths, AppState};
use agio_sync_core::api::ApiError;
use agio_sync_core::bridge::GuestAccess;
use agio_sync_core::logging::{Logger, TraceContext};
use chrono::Utc;
use serde::{Deserialize, Serialize};
use std::fs;
use std::io::{ErrorKind, Write};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, PoisonError};
use std::time::Instant;
use tauri::{AppHandle, Manager};

/// Why an activation failed, as the screen needs it. The UI maps each code to a locale key; the server's English
/// error text never reaches the screen. Serialized as a snake_case string (`"key_refused"`).
#[derive(Debug, Clone, Copy, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum ActivationError {
    /// The key field was empty.
    MissingKey,
    /// The Vault refused the key (unknown, used up or revoked).
    KeyRefused,
    /// The Vault refuses this app build; it must be updated first.
    UpdateRequired,
    /// The Vault could not be reached.
    Network,
    /// The Vault failed or answered something the app does not understand.
    Server,
    /// This device could not keep the activation (machine id, state file or token store).
    Storage,
    /// Anything else; the log holds the detail.
    Unknown,
}

impl ActivationError {
    /// The code for a failed registration request.
    fn from_api(err: &ApiError) -> Self {
        match err {
            ApiError::UpdateRequired { .. } => Self::UpdateRequired,
            ApiError::Unauthorized { .. } | ApiError::NotFound { .. } => Self::KeyRefused,
            ApiError::HttpStatus { status, .. } if (400..500).contains(status) => Self::KeyRefused,
            ApiError::HttpStatus { .. }
            | ApiError::InvalidResponse(_)
            | ApiError::AddonMismatch(_)
            | ApiError::TooLarge { .. }
            | ApiError::GuestLimit { .. } => Self::Server,
            ApiError::Transport(_) => Self::Network,
            ApiError::Local(_) => Self::Storage,
        }
    }
}

/// The keyring service of the activation token. Shared by both channels, like the activation files.
const KEYRING_SERVICE: &str = "app.agio.sync";
const KEYRING_USER: &str = "activation-token";
const STATE_FILENAME: &str = "activation.json";
const TOKEN_FALLBACK_FILENAME: &str = "activation.bin";
/// Prefix of the copies of a damaged state file: `activation.json.corrupt-<UTC time>`.
const DAMAGED_COPY_PREFIX: &str = "activation.json.corrupt-";
const MAX_MACHINE_ID_LEN: usize = 64;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ActivationState {
    pub machine_id: String,
    pub device_id: Option<String>,
    pub license_id: Option<String>,
    /// The token is a guest token (no key): see `ensure_guest_token`. Absent in older state files, so `false`.
    #[serde(default)]
    pub guest: bool,
    /// The guest token is linked to a player's account (see `link`). Absent in older state files, so `false`.
    #[serde(default)]
    pub account: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct ActivationStatusOut {
    /// A token is stored: a guest or an activated key.
    pub activated: bool,
    pub machine_id: String,
    pub device_id: Option<String>,
    /// The stored token is a guest token; the player may still activate a key.
    pub guest: bool,
}

fn logger_of(app: &AppHandle) -> Logger {
    match app.try_state::<AppState>() {
        Some(state) => state.logger.clone(),
        // Before the app state exists there is no log file yet: the line goes to stderr.
        None => Logger::stderr(),
    }
}

fn state_path(app: &AppHandle) -> Result<PathBuf, String> {
    Ok(paths::shared_dir(app)?.join(STATE_FILENAME))
}

fn fallback_token_path(app: &AppHandle) -> Result<PathBuf, String> {
    Ok(paths::shared_dir(app)?.join(TOKEN_FALLBACK_FILENAME))
}

/// A machine id this app makes: a short alphanumeric text. Anything else in the file is damage.
fn usable_machine_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= MAX_MACHINE_ID_LEN
        && id.bytes().all(|b| b.is_ascii_alphanumeric())
}

/// The state file, when it is well formed and has a usable machine id.
fn parse_state(raw: &[u8]) -> Option<ActivationState> {
    serde_json::from_slice::<ActivationState>(raw)
        .ok()
        .filter(|state| usable_machine_id(&state.machine_id))
}

/// What can still be read from a damaged state file: the machine id, and the device and license ids when they are
/// text. `None` when there is no usable machine id.
fn lenient_state(raw: &[u8]) -> Option<ActivationState> {
    let value: serde_json::Value = serde_json::from_slice(raw).ok()?;
    let text = |key: &str| value.get(key).and_then(serde_json::Value::as_str);
    let machine_id = text("machine_id")
        .filter(|id| usable_machine_id(id))?
        .to_owned();
    Some(ActivationState {
        machine_id,
        device_id: text("device_id").map(str::to_owned),
        license_id: text("license_id").map(str::to_owned),
        guest: value
            .get("guest")
            .and_then(serde_json::Value::as_bool)
            .unwrap_or(false),
        account: value
            .get("account")
            .and_then(serde_json::Value::as_bool)
            .unwrap_or(false),
    })
}

fn write_state(path: &Path, state: &ActivationState) -> Result<(), String> {
    let json = serde_json::to_string_pretty(state).map_err(|e| e.to_string())?;
    write_atomic(path, json.as_bytes())
}

/// The machine id of this device, stored in the state file. A missing file gets a new id. A damaged file is kept as a
/// copy first; its id is then recovered from it or from an earlier copy, and a new id is made only when nothing usable
/// is left. A file that cannot be read is an error, and it is never replaced.
pub fn load_or_create_machine_id(app: &AppHandle) -> Result<String, String> {
    let path = state_path(app)?;
    machine_id_at(&path, &logger_of(app))
}

fn machine_id_at(path: &Path, logger: &Logger) -> Result<String, String> {
    let trace = TraceContext::new();
    let raw = match fs::read(path) {
        Ok(raw) => raw,
        Err(err) if err.kind() == ErrorKind::NotFound => {
            return create_machine_id(path, logger, &trace, None)
        }
        Err(err) => {
            logger.error(
                "activation",
                "activation_state_unreadable",
                &trace,
                0,
                serde_json::json!({ "error": err.to_string() }),
            );
            return Err(format!("activation state unreadable: {err}"));
        }
    };
    if let Some(state) = parse_state(&raw) {
        return Ok(state.machine_id);
    }
    recover_state(path, &raw, logger, &trace)
}

fn recover_state(
    path: &Path,
    damaged: &[u8],
    logger: &Logger,
    trace: &TraceContext,
) -> Result<String, String> {
    let copy = keep_damaged_copy(path, damaged).map_err(|err| {
        logger.error(
            "activation",
            "activation_state_copy_failed",
            trace,
            0,
            serde_json::json!({ "error": err }),
        );
        format!("activation state is damaged and could not be kept: {err}")
    })?;
    logger.error(
        "activation",
        "activation_state_damaged",
        trace,
        0,
        serde_json::json!({ "copy_kept": copy.is_file() }),
    );
    let recovered = lenient_state(damaged)
        .into_iter()
        .chain(earlier_damaged_copies(path, logger, trace))
        .next();
    match recovered {
        Some(state) => {
            let id = state.machine_id.clone();
            if let Err(err) = write_state(path, &state) {
                logger.error(
                    "activation",
                    "activation_state_rewrite_failed",
                    trace,
                    0,
                    serde_json::json!({ "error": err }),
                );
            }
            logger.error(
                "activation",
                "machine_id_recovered",
                trace,
                0,
                serde_json::json!({}),
            );
            Ok(id)
        }
        None => create_machine_id(path, logger, trace, Some("no_usable_copy")),
    }
}

/// Makes a machine id and stores it. `damaged_reason` is set when the old state was damaged and nothing could be
/// recovered from it.
fn create_machine_id(
    path: &Path,
    logger: &Logger,
    trace: &TraceContext,
    damaged_reason: Option<&str>,
) -> Result<String, String> {
    let machine_id = format!("{:032x}", rand::random::<u128>());
    let state = ActivationState {
        machine_id: machine_id.clone(),
        device_id: None,
        license_id: None,
        guest: false,
        account: false,
    };
    write_state(path, &state).map_err(|err| {
        logger.error(
            "activation",
            "machine_id_not_saved",
            trace,
            0,
            serde_json::json!({ "error": err }),
        );
        err
    })?;
    match damaged_reason {
        None => logger.info(
            "activation",
            "machine_id_created",
            trace,
            0,
            serde_json::json!({ "reason": "first_run" }),
        ),
        Some(reason) => logger.error(
            "activation",
            "machine_id_regenerated",
            trace,
            0,
            serde_json::json!({ "reason": reason }),
        ),
    }
    Ok(machine_id)
}

/// Copies the damaged bytes to a new file next to the state file. A copy is never written over an existing one.
fn keep_damaged_copy(path: &Path, damaged: &[u8]) -> Result<PathBuf, String> {
    let dir = path
        .parent()
        .ok_or_else(|| "activation state has no folder".to_owned())?;
    fs::create_dir_all(dir).map_err(|err| format!("create folder: {err}"))?;
    let name = format!(
        "{DAMAGED_COPY_PREFIX}{}",
        Utc::now().format("%Y%m%dT%H%M%S%3fZ")
    );
    let target = dir.join(name);
    let mut file = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&target)
        .map_err(|err| format!("create copy: {err}"))?;
    let written = file
        .write_all(damaged)
        .and_then(|()| file.sync_all())
        .map_err(|err| format!("write copy: {err}"));
    match written {
        Ok(()) => Ok(target),
        Err(err) => match fs::remove_file(&target) {
            Ok(()) => Err(err),
            Err(cleanup) => Err(format!("{err}; partial copy not removed: {cleanup}")),
        },
    }
}

/// The states in the damaged copies of earlier runs, newest first. A copy that cannot be read is logged and skipped.
fn earlier_damaged_copies(
    path: &Path,
    logger: &Logger,
    trace: &TraceContext,
) -> Vec<ActivationState> {
    let Some(dir) = path.parent() else {
        return Vec::new();
    };
    let entries = match fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(err) => {
            logger.warn(
                "activation",
                "activation_copies_unreadable",
                trace,
                0,
                serde_json::json!({ "error": err.to_string() }),
            );
            return Vec::new();
        }
    };
    let mut copies: Vec<PathBuf> = entries
        .filter_map(Result::ok)
        .map(|entry| entry.path())
        .filter(|p| {
            p.file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.starts_with(DAMAGED_COPY_PREFIX))
        })
        .collect();
    copies.sort();
    copies.reverse();
    copies
        .iter()
        .filter_map(|copy| match fs::read(copy) {
            Ok(raw) => lenient_state(&raw),
            Err(err) => {
                logger.warn(
                    "activation",
                    "activation_copy_unreadable",
                    trace,
                    0,
                    serde_json::json!({ "error": err.to_string() }),
                );
                None
            }
        })
        .collect()
}

/// Whether the token lives in the OS credential store. An isolated run (see `paths::ISOLATED_DATA_ENV`) keeps it in its
/// own folder: the entry of the credential store belongs to the installed app of this Windows user.
fn uses_keyring(isolated: bool) -> bool {
    !isolated
}

fn token_entry() -> Result<keyring::Entry, StoreError> {
    keyring::Entry::new(KEYRING_SERVICE, KEYRING_USER).map_err(from_keyring)
}

/// Stores the activation token. The OS credential store is tried first. A failure there is logged, and the token goes
/// to the DPAPI-protected fallback file. An isolated run uses only that file.
fn store_token(app: &AppHandle, token: &str) -> Result<(), String> {
    if !uses_keyring(crate::paths::isolated_root().is_some()) {
        return write_secret(&fallback_token_path(app)?, token.as_bytes());
    }
    let logger = logger_of(app);
    let trace = TraceContext::new();
    let Err(err) = token_entry().and_then(|entry| entry.set_password(token).map_err(from_keyring))
    else {
        return Ok(());
    };
    logger.warn(
        "activation",
        "token_keyring_store_failed",
        &trace,
        0,
        serde_json::json!({ "error_kind": err.kind, "error": err.message }),
    );
    let path = fallback_token_path(app)?;
    write_secret(&path, token.as_bytes()).map_err(|err| {
        logger.error(
            "activation",
            "token_fallback_store_failed",
            &trace,
            0,
            serde_json::json!({ "error": err }),
        );
        err
    })?;
    logger.warn(
        "activation",
        "token_stored_in_fallback",
        &trace,
        0,
        serde_json::json!({}),
    );
    Ok(())
}

/// The activation token and the machine id when the app runs in bridge mode (the bridge is the source of the
/// data), else `None`. Bridge mode never calls the Vault API directly.
pub fn bridge_credentials(app: &AppHandle) -> Option<(String, String)> {
    let token = load_token(app)?;
    match load_or_create_machine_id(app) {
        Ok(machine_id) => Some((token, machine_id)),
        Err(err) => {
            logger_of(app).error(
                "activation",
                "machine_id_unavailable",
                &TraceContext::new(),
                0,
                serde_json::json!({ "error": err }),
            );
            None
        }
    }
}

/// The activation token, or `None` when there is none or it cannot be read. The reason is logged.
pub fn load_token(app: &AppHandle) -> Option<String> {
    let logger = logger_of(app);
    let trace = TraceContext::new();
    let from_store = if uses_keyring(crate::paths::isolated_root().is_some()) {
        token_entry().and_then(|entry| entry.get_password().map_err(from_keyring))
    } else {
        Ok(String::new())
    };
    match from_store {
        Ok(token) if !token.trim().is_empty() => return Some(token),
        Ok(_) => {}
        Err(err) if err.kind == "no_entry" => {}
        Err(err) => logger.warn(
            "activation",
            "token_keyring_read_failed",
            &trace,
            0,
            serde_json::json!({ "error_kind": err.kind, "error": err.message }),
        ),
    }
    let path = match fallback_token_path(app) {
        Ok(path) => path,
        Err(err) => {
            logger.error(
                "activation",
                "token_fallback_path_failed",
                &trace,
                0,
                serde_json::json!({ "error": err }),
            );
            return None;
        }
    };
    let stored = match read_secret(&path, |raw| std::str::from_utf8(raw).is_ok()) {
        Ok(Some(stored)) => stored,
        Ok(None) => return None,
        Err(err) => {
            logger.error(
                "activation",
                "token_fallback_unreadable",
                &trace,
                0,
                serde_json::json!({ "error": err }),
            );
            return None;
        }
    };
    if stored.legacy {
        settle_legacy_fallback(&path, &stored.plain, write_secret, &logger, &trace);
    }
    let token = match String::from_utf8(stored.plain) {
        Ok(token) => token,
        Err(_) => {
            logger.error(
                "activation",
                "token_fallback_not_text",
                &trace,
                0,
                serde_json::json!({}),
            );
            return None;
        }
    };
    let trimmed = token.trim();
    (!trimmed.is_empty()).then(|| trimmed.to_owned())
}

/// Makes a plain-text fallback token protected, as an older build left it. When DPAPI refuses, the plain file is removed:
/// a token never stays in clear on disk. The token is still used for this run, and the failure is logged.
fn settle_legacy_fallback(
    path: &Path,
    plain: &[u8],
    protect: impl Fn(&Path, &[u8]) -> Result<(), String>,
    logger: &Logger,
    trace: &TraceContext,
) {
    match protect(path, plain) {
        Ok(()) => logger.info(
            "activation",
            "token_fallback_protected",
            trace,
            0,
            serde_json::json!({}),
        ),
        Err(err) => match fs::remove_file(path) {
            Ok(()) => logger.error(
                "activation",
                "token_fallback_plain_removed",
                trace,
                0,
                serde_json::json!({ "error": err }),
            ),
            Err(remove) => logger.error(
                "activation",
                "token_fallback_plain_not_removed",
                trace,
                0,
                serde_json::json!({ "error": err, "remove_error": remove.to_string() }),
            ),
        },
    }
}

/// The device id in the state file, when the file can be read.
fn read_device_id(app: &AppHandle) -> Option<String> {
    let path = match state_path(app) {
        Ok(path) => path,
        Err(err) => {
            logger_of(app).warn(
                "activation",
                "device_id_path_unavailable",
                &TraceContext::new(),
                0,
                serde_json::json!({ "error": err }),
            );
            return None;
        }
    };
    let raw = match fs::read(&path) {
        Ok(raw) => raw,
        // Before the first activation there is no state file: that is not a failure.
        Err(err) if err.kind() == ErrorKind::NotFound => return None,
        Err(err) => {
            logger_of(app).warn(
                "activation",
                "state_read_failed",
                &TraceContext::new(),
                0,
                serde_json::json!({ "error": err.to_string() }),
            );
            return None;
        }
    };
    let Some(state) = parse_state(&raw) else {
        logger_of(app).warn(
            "activation",
            "state_unparsable",
            &TraceContext::new(),
            0,
            serde_json::json!({}),
        );
        return None;
    };
    state.device_id
}

#[tauri::command]
pub fn get_activation_status(app: AppHandle) -> Result<ActivationStatusOut, String> {
    let machine_id = load_or_create_machine_id(&app)?;
    let activated = load_token(&app).is_some();
    Ok(ActivationStatusOut {
        activated,
        machine_id,
        device_id: read_device_id(&app),
        guest: read_guest_flag(&app),
    })
}

/// The state file, when it can be read and is well formed. `None` before the first activation and when it is damaged.
fn read_state_file(app: &AppHandle) -> Option<ActivationState> {
    let path = state_path(app).ok()?;
    fs::read(path).ok().and_then(|raw| parse_state(&raw))
}

/// Whether the stored state marks the token as linked to an account. `false` when the state cannot be read.
pub fn read_account_flag(app: &AppHandle) -> bool {
    read_state_file(app).is_some_and(|state| state.account)
}

/// What the window calls this PC's licence: `account` (linked to a player's account), `guest` (no key, the default) or
/// `license` (an activation key). A PC with no readable state is a guest.
pub fn access_kind(app: &AppHandle) -> &'static str {
    match read_state_file(app) {
        Some(state) if state.account => "account",
        Some(state) if !state.guest && state.device_id.is_some() => "license",
        _ => "guest",
    }
}

/// Writes the linked-account flag of the state file, when it differs. The Vault's answer decides it: a link made or
/// undone on the website is seen at the next pass. A state file that cannot be read or written is logged, not replaced.
pub fn record_account(app: &AppHandle, account: bool) {
    let logger = logger_of(app);
    let trace = TraceContext::new();
    let Some(mut state) = read_state_file(app) else {
        logger.warn(
            "activation",
            "account_flag_not_recorded",
            &trace,
            0,
            serde_json::json!({ "reason": "state_unreadable" }),
        );
        return;
    };
    if state.account == account {
        return;
    }
    state.account = account;
    let written = state_path(app).and_then(|path| write_state(&path, &state));
    match written {
        Ok(()) => logger.info(
            "activation",
            "account_flag_recorded",
            &trace,
            0,
            serde_json::json!({ "account": account }),
        ),
        Err(err) => logger.error(
            "activation",
            "account_flag_not_saved",
            &trace,
            0,
            serde_json::json!({ "error": err }),
        ),
    }
}

/// Whether the stored state marks the token as a guest token. `false` when the state cannot be read (logged).
pub fn read_guest_flag(app: &AppHandle) -> bool {
    let Ok(path) = state_path(app) else {
        return false;
    };
    fs::read(path)
        .ok()
        .and_then(|raw| parse_state(&raw))
        .is_some_and(|state| state.guest)
}

/// Whether a guest registration may run when the stored token cannot be read. A PC with no stored device registers as a
/// guest; a stored device registers again only when its state says guest. A key device is never replaced.
fn guest_may_register_again(device_stored: bool, stored_guest: bool) -> bool {
    !device_stored || stored_guest
}

/// Serialises every guest registration of the app: the sync pass and the sign in both register through
/// `ensure_guest_token`, so a PC that starts both at once registers once and keeps the token it got.
static REGISTRATION: Mutex<()> = Mutex::new(());

/// Runs `register` only when `holds_token` says the PC has no token yet, with `gate` held for both. Returns `Ok(None)`
/// when a token was already there, and `Ok(Some(_))` with the result of `register` otherwise. Every caller that needs a
/// token goes through here, so two of them cannot both register.
pub fn register_once<T>(
    gate: &Mutex<()>,
    holds_token: impl FnOnce() -> bool,
    register: impl FnOnce() -> Result<T, ApiError>,
) -> Result<Option<T>, ApiError> {
    let _guard = gate.lock().unwrap_or_else(PoisonError::into_inner);
    if holds_token() {
        return Ok(None);
    }
    register().map(Some)
}

/// Registers this PC as a guest when it holds no token, so the app works with no activation key. A PC that already
/// holds a token keeps it and returns `Ok(None)`. Returns the access block of a new guest registration. A refused
/// registration is the `ApiError` of the Vault; a local failure is `ApiError::Local`, and the log holds the detail.
pub fn ensure_guest_token(
    app: &AppHandle,
    logger: &Logger,
) -> Result<Option<GuestAccess>, ApiError> {
    register_once(
        &REGISTRATION,
        || load_token(app).is_some(),
        || register_new_guest(app, logger),
    )
    .map(Option::flatten)
}

/// Whether a rejected (401) token may be cleared so the device can register as a guest again.
/// Paid license key devices (`device_stored && !is_guest`) are never silently wiped.
fn may_clear_stale_token(device_stored: bool, is_guest: bool) -> bool {
    !device_stored || is_guest
}

/// Clears a rejected (401) guest token and its device/account flags while keeping `machine_id`, so the caller can
/// register a fresh guest token and reopen sign-in cleanly. Never clears a paid license key device.
pub fn clear_stale_guest_token(app: &AppHandle, logger: &Logger) -> bool {
    let trace = TraceContext::new();
    let device_stored = read_device_id(app).is_some();
    if !may_clear_stale_token(device_stored, read_guest_flag(app)) {
        logger.warn(
            "activation",
            "stale_key_token_kept",
            &trace,
            0,
            serde_json::json!({}),
        );
        return false;
    }
    if uses_keyring(crate::paths::isolated_root().is_some()) {
        match token_entry().and_then(|entry| entry.delete_credential().map_err(from_keyring)) {
            Ok(()) => {}
            Err(err) if err.kind == "no_entry" => {}
            Err(err) => logger.warn(
                "activation",
                "token_keyring_delete_failed",
                &trace,
                0,
                serde_json::json!({ "error_kind": err.kind, "error": err.message }),
            ),
        }
    }
    match fallback_token_path(app) {
        Ok(path) => match fs::remove_file(&path) {
            Ok(()) => {}
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
            Err(err) => logger.warn(
                "activation",
                "token_fallback_delete_failed",
                &trace,
                0,
                serde_json::json!({ "error": err.to_string() }),
            ),
        },
        Err(err) => logger.warn(
            "activation",
            "token_fallback_path_failed",
            &trace,
            0,
            serde_json::json!({ "error": err }),
        ),
    }
    if let Ok(path) = state_path(app) {
        if let Ok(raw) = fs::read(&path) {
            if let Some(mut state) = parse_state(&raw).or_else(|| lenient_state(&raw)) {
                state.device_id = None;
                state.guest = false;
                state.account = false;
                if let Err(err) = write_state(&path, &state) {
                    logger.warn(
                        "activation",
                        "guest_state_reset_failed",
                        &trace,
                        0,
                        serde_json::json!({ "error": err }),
                    );
                }
            }
        }
    }
    logger.warn(
        "activation",
        "guest_token_cleared",
        &trace,
        0,
        serde_json::json!({}),
    );
    true
}

/// The registration itself, with the gate already held by `ensure_guest_token`.
fn register_new_guest(app: &AppHandle, logger: &Logger) -> Result<Option<GuestAccess>, ApiError> {
    let trace = TraceContext::new();
    // A stored device whose token cannot be read (logged by `load_token`) is only registered again when it is a guest:
    // the Vault recovers a guest device by its machine id. A key device keeps its token, so nothing is registered.
    let device_stored = read_device_id(app).is_some();
    // A linked account keeps its device row on the Vault: it is never registered again as a new guest.
    let recovering_guest = device_stored && read_guest_flag(app) && !read_account_flag(app);
    if !guest_may_register_again(device_stored, recovering_guest) {
        logger.error(
            "activation",
            "stored_token_unreadable",
            &trace,
            0,
            serde_json::json!({}),
        );
        return Err(ApiError::Local(
            "the stored token cannot be read".to_owned(),
        ));
    }
    if recovering_guest {
        logger.info(
            "activation",
            "guest_token_recovering",
            &trace,
            0,
            serde_json::json!({}),
        );
    }
    let local = |event: &str, detail: String| {
        logger.error(
            "activation",
            event,
            &trace,
            0,
            serde_json::json!({ "error": detail }),
        );
        ApiError::Local(detail)
    };
    let machine_id =
        load_or_create_machine_id(app).map_err(|err| local("machine_id_unavailable", err))?;
    let base_url =
        endpoint::server_url().map_err(|err| local("server_url_invalid", err.to_string()))?;
    let client = crate::update::bridge_client(base_url, logger)?;
    let registered = client.register_guest_traced(&machine_id, Some("agio-sync"), None, &trace)?;

    store_token(app, &registered.token).map_err(|err| local("token_store_failed", err))?;
    let state = ActivationState {
        machine_id,
        device_id: Some(registered.device_id),
        license_id: Some(registered.license_id),
        guest: true,
        account: false,
    };
    let state_file = state_path(app).map_err(|err| local("state_path_unavailable", err))?;
    write_state(&state_file, &state).map_err(|err| local("activation_state_not_saved", err))?;
    logger.info(
        "activation",
        "guest_registered",
        &trace,
        0,
        serde_json::json!({}),
    );
    Ok(registered.access)
}

/// The first contact with the Vault of a PC with no key: the player pressed "Empezar" in the welcome step. A PC with no
/// token registers now as a guest; a PC that already has one gets what the Vault said last. `None` when there is nothing
/// to say (an activation key, or a guest the app has not heard from since it started). A failed registration is an error.
#[tauri::command]
pub async fn register_guest(app: AppHandle) -> Result<Option<crate::guest::GuestView>, String> {
    tauri::async_runtime::spawn_blocking(move || {
        let logger = logger_of(&app);
        match ensure_guest_token(&app, &logger) {
            Ok(Some(access)) => {
                let state = crate::guest::state_from_access(Some(&access));
                crate::background::set_guest(&app, state.clone());
                Ok(state.map(|s| crate::guest::GuestView::from_state(&s, Utc::now())))
            }
            Ok(None) => Ok(crate::background::guest_view(&app)),
            Err(err) => Err(err.to_string()),
        }
    })
    .await
    .map_err(|err| err.to_string())?
}

#[tauri::command]
pub async fn activate_license(
    app: AppHandle,
    activation_key: String,
) -> Result<ActivationStatusOut, ActivationError> {
    let app_for_task = app.clone();
    tauri::async_runtime::spawn_blocking(move || {
        activate_license_blocking(&app_for_task, &activation_key)
    })
    .await
    .map_err(|err| {
        logger_of(&app).error(
            "activation",
            "activation_task_failed",
            &TraceContext::new(),
            0,
            serde_json::json!({ "error": err.to_string() }),
        );
        ActivationError::Unknown
    })?
}

fn activate_license_blocking(
    app: &AppHandle,
    activation_key: &str,
) -> Result<ActivationStatusOut, ActivationError> {
    let logger = logger_of(app);
    let trace = TraceContext::new();
    let key = activation_key.trim();
    if key.is_empty() {
        logger.warn(
            "activation",
            "activation_rejected",
            &trace,
            0,
            serde_json::json!({ "reason": "missing_key" }),
        );
        return Err(ActivationError::MissingKey);
    }
    let started = Instant::now();
    logger.info(
        "activation",
        "activation_started",
        &trace,
        0,
        serde_json::json!({}),
    );
    let result = activate(app, key, &logger, &trace);
    let duration_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
    match &result {
        Ok(_) => {
            // The PC now uses this key's licence: a guest wait of the old token no longer applies.
            crate::background::forget_guest(app);
            logger.info(
                "activation",
                "activation_succeeded",
                &trace,
                duration_ms,
                serde_json::json!({}),
            );
        }
        Err(err) => logger.error(
            "activation",
            "activation_failed",
            &trace,
            duration_ms,
            serde_json::json!({ "code": err }),
        ),
    }
    result
}

/// The registration itself. The key and the token never reach the log. A refused registration is logged with its
/// HTTP status and error code only. Every failure is logged here with its detail, then returned as its code.
fn activate(
    app: &AppHandle,
    key: &str,
    logger: &Logger,
    trace: &TraceContext,
) -> Result<ActivationStatusOut, ActivationError> {
    let machine_id = load_or_create_machine_id(app).map_err(|err| {
        logger.error(
            "activation",
            "machine_id_unavailable",
            trace,
            0,
            serde_json::json!({ "error": err }),
        );
        ActivationError::Storage
    })?;
    let base_url = endpoint::server_url().map_err(|err| {
        logger.error(
            "activation",
            "server_url_invalid",
            trace,
            0,
            serde_json::json!({ "error": err.to_string() }),
        );
        ActivationError::Unknown
    })?;
    let client = crate::update::bridge_client(base_url, logger).map_err(|err| {
        logger.error(
            "activation",
            "bridge_client_failed",
            trace,
            0,
            serde_json::json!({ "error": err.to_string() }),
        );
        ActivationError::from_api(&err)
    })?;
    let res = client
        .register_license(
            key,
            &machine_id,
            Some("agio-sync"),
            load_token(app).as_deref(),
        )
        .map_err(|err| {
            logger.warn(
                "activation",
                "register_license_refused",
                trace,
                0,
                serde_json::json!({ "status": err.status_code(), "code": err.error_code() }),
            );
            ActivationError::from_api(&err)
        })?;

    store_token(app, &res.token).map_err(|err| {
        logger.error(
            "activation",
            "token_store_failed",
            trace,
            0,
            serde_json::json!({ "error": err }),
        );
        ActivationError::Storage
    })?;
    let state = ActivationState {
        machine_id: machine_id.clone(),
        device_id: Some(res.device_id.clone()),
        license_id: Some(res.license_id),
        guest: false,
        account: false,
    };
    let state_file = state_path(app).map_err(|err| {
        logger.error(
            "activation",
            "state_path_unavailable",
            trace,
            0,
            serde_json::json!({ "error": err }),
        );
        ActivationError::Storage
    })?;
    write_state(&state_file, &state).map_err(|err| {
        logger.error(
            "activation",
            "activation_state_not_saved",
            trace,
            0,
            serde_json::json!({ "error": err }),
        );
        ActivationError::Storage
    })?;

    Ok(ActivationStatusOut {
        activated: true,
        machine_id,
        device_id: Some(res.device_id),
        guest: false,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::{fresh_dir, LogCapture};

    fn state_file(dir: &Path) -> PathBuf {
        dir.join(STATE_FILENAME)
    }

    fn copies_in(dir: &Path) -> Vec<PathBuf> {
        fs::read_dir(dir)
            .expect("reads folder")
            .filter_map(Result::ok)
            .map(|e| e.path())
            .filter(|p| {
                p.file_name()
                    .and_then(|n| n.to_str())
                    .is_some_and(|n| n.starts_with(DAMAGED_COPY_PREFIX))
            })
            .collect()
    }

    #[test]
    fn a_plain_fallback_token_is_protected_or_removed_never_left_in_clear() {
        let dir = fresh_dir("activation-legacy");
        fs::create_dir_all(&dir).expect("creates folder");
        let path = dir.join(TOKEN_FALLBACK_FILENAME);
        let plain = b"synthetic-legacy-token";

        // Protected: the file is handed to the protector and kept.
        fs::write(&path, plain).expect("writes legacy");
        let logs = LogCapture::default();
        settle_legacy_fallback(
            &path,
            plain,
            |_, _| Ok(()),
            &logs.logger(),
            &TraceContext::new(),
        );
        assert!(path.is_file(), "a protected file is kept");
        assert!(logs.text().contains("token_fallback_protected"));

        // Refused: the plain file goes, and the log says so without the token.
        let logs = LogCapture::default();
        settle_legacy_fallback(
            &path,
            plain,
            |_, _| Err("CryptProtectData failed (os error 5)".to_owned()),
            &logs.logger(),
            &TraceContext::new(),
        );
        assert!(!path.exists(), "the plain token is removed");
        let text = logs.text();
        assert!(text.contains("token_fallback_plain_removed"), "{text}");
        assert!(
            !text.contains("synthetic-legacy-token"),
            "the token is never logged"
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn concurrent_registrations_register_once_and_every_caller_keeps_the_token() {
        use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
        use std::sync::Arc;
        use std::time::Duration;
        let gate = Arc::new(Mutex::new(()));
        let has_token = Arc::new(AtomicBool::new(false));
        let registrations = Arc::new(AtomicUsize::new(0));
        let handles: Vec<_> = (0..6)
            .map(|_| {
                let (gate, has_token, registrations) =
                    (gate.clone(), has_token.clone(), registrations.clone());
                std::thread::spawn(move || {
                    register_once(
                        &gate,
                        || has_token.load(Ordering::SeqCst),
                        || {
                            registrations.fetch_add(1, Ordering::SeqCst);
                            std::thread::sleep(Duration::from_millis(30));
                            has_token.store(true, Ordering::SeqCst);
                            Ok::<_, ApiError>("token")
                        },
                    )
                })
            })
            .collect();
        let outcomes: Vec<_> = handles
            .into_iter()
            .map(|h| h.join().expect("the thread finishes"))
            .collect();
        assert_eq!(
            registrations.load(Ordering::SeqCst),
            1,
            "one registration for all callers"
        );
        assert_eq!(
            outcomes.iter().filter(|o| matches!(o, Ok(Some(_)))).count(),
            1
        );
        assert_eq!(outcomes.iter().filter(|o| matches!(o, Ok(None))).count(), 5);
    }

    #[test]
    fn a_refused_registration_leaves_no_token_and_the_next_caller_registers() {
        let gate = Mutex::new(());
        let refused = register_once(
            &gate,
            || false,
            || Err::<&str, _>(ApiError::Transport("down".to_owned())),
        );
        assert!(refused.is_err());
        let next = register_once(&gate, || false, || Ok::<_, ApiError>("token"));
        assert_eq!(next.expect("registers"), Some("token"));
    }

    #[test]
    fn a_guest_device_registers_again_when_its_token_is_unreadable() {
        assert!(guest_may_register_again(true, true));
    }

    #[test]
    fn a_key_device_is_never_replaced_when_its_token_is_unreadable() {
        assert!(!guest_may_register_again(true, false));
    }

    #[test]
    fn an_isolated_run_never_opens_the_credential_store_of_the_installed_app() {
        assert!(uses_keyring(false));
        assert!(!uses_keyring(true));
    }

    #[test]
    fn a_pc_with_no_stored_device_registers_as_a_guest() {
        assert!(guest_may_register_again(false, false));
    }

    #[test]
    fn first_run_makes_an_id_that_is_kept() {
        let dir = fresh_dir("activation-first");
        let logs = LogCapture::default();
        let first = machine_id_at(&state_file(&dir), &logs.logger()).expect("creates");
        let again = machine_id_at(&state_file(&dir), &logs.logger()).expect("reads");
        assert_eq!(first, again);
        assert!(usable_machine_id(&first));
        assert!(logs.text().contains("machine_id_created"));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_damaged_file_is_kept_and_its_id_is_recovered() {
        let dir = fresh_dir("activation-recover");
        fs::create_dir_all(&dir).expect("creates folder");
        let damaged = br#"{"machine_id":"abc123","device_id":5}"#;
        fs::write(state_file(&dir), damaged).expect("writes damaged state");
        let logs = LogCapture::default();
        let id = machine_id_at(&state_file(&dir), &logs.logger()).expect("recovers");
        assert_eq!(id, "abc123", "the id is not replaced");
        let copies = copies_in(&dir);
        assert_eq!(copies.len(), 1, "the damaged file is kept once");
        assert_eq!(fs::read(&copies[0]).expect("reads copy"), damaged);
        let text = logs.text();
        assert!(text.contains("activation_state_damaged"), "{text}");
        assert!(text.contains("machine_id_recovered"), "{text}");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_damaged_file_with_no_usable_id_is_kept_and_a_new_id_is_logged() {
        let dir = fresh_dir("activation-regenerate");
        fs::create_dir_all(&dir).expect("creates folder");
        fs::write(state_file(&dir), b"not json at all").expect("writes damaged state");
        let logs = LogCapture::default();
        let id = machine_id_at(&state_file(&dir), &logs.logger()).expect("creates");
        assert!(usable_machine_id(&id));
        let copies = copies_in(&dir);
        assert_eq!(copies.len(), 1);
        assert_eq!(
            fs::read(&copies[0]).expect("reads copy"),
            b"not json at all"
        );
        assert!(logs.text().contains("machine_id_regenerated"));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn an_earlier_copy_can_give_the_id_back() {
        let dir = fresh_dir("activation-earlier");
        fs::create_dir_all(&dir).expect("creates folder");
        fs::write(
            dir.join(format!("{DAMAGED_COPY_PREFIX}20260101T000000000Z")),
            br#"{"machine_id":"fedcba98"}"#,
        )
        .expect("writes earlier copy");
        fs::write(state_file(&dir), b"{broken").expect("writes damaged state");
        let logs = LogCapture::default();
        let id = machine_id_at(&state_file(&dir), &logs.logger()).expect("recovers");
        assert_eq!(id, "fedcba98");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn an_unreadable_state_is_an_error_and_is_not_replaced() {
        let dir = fresh_dir("activation-unreadable");
        let path = state_file(&dir);
        // A folder where the state file should be: it cannot be read as a file.
        fs::create_dir_all(&path).expect("creates the blocking folder");
        let logs = LogCapture::default();
        assert!(machine_id_at(&path, &logs.logger()).is_err());
        assert!(path.is_dir(), "the folder is left as it is");
        assert!(logs.text().contains("activation_state_unreadable"));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn lenient_state_needs_a_usable_machine_id() {
        assert!(lenient_state(br#"{"device_id":"d1"}"#).is_none());
        assert!(lenient_state(br#"{"machine_id":"bad id!"}"#).is_none());
        let state = lenient_state(br#"{"machine_id":"ab12","license_id":"l9"}"#).expect("usable");
        assert_eq!(state.machine_id, "ab12");
        assert_eq!(state.license_id.as_deref(), Some("l9"));
        assert_eq!(state.device_id, None);
    }

    #[test]
    fn activation_errors_map_to_stable_codes() {
        let code =
            |err: ApiError| serde_json::to_value(ActivationError::from_api(&err)).expect("json");
        assert_eq!(code(ApiError::Transport("timeout".into())), "network");
        assert_eq!(code(ApiError::InvalidResponse("not json".into())), "server");
        assert_eq!(
            code(ApiError::Unauthorized {
                status: 401,
                code: None,
                message: "x".into()
            }),
            "key_refused"
        );
        assert_eq!(
            code(ApiError::HttpStatus {
                status: 422,
                code: None,
                message: "x".into()
            }),
            "key_refused"
        );
        assert_eq!(
            code(ApiError::HttpStatus {
                status: 503,
                code: None,
                message: "x".into()
            }),
            "server"
        );
        assert_eq!(
            code(ApiError::UpdateRequired {
                latest_version: "0.13.0".into()
            }),
            "update_required"
        );
        assert_eq!(
            serde_json::to_value(ActivationError::MissingKey).expect("json"),
            "missing_key"
        );
    }

    #[test]
    fn stale_401_clears_guest_or_missing_device_but_never_a_key_device() {
        assert!(may_clear_stale_token(false, false));
        assert!(may_clear_stale_token(false, true));
        assert!(may_clear_stale_token(true, true));
        assert!(!may_clear_stale_token(true, false));
    }
}
