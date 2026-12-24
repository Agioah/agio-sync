//! Device identity and token: an Ed25519 key pair made on first run, registered with the server, and
//! exchanged for a short-lived bearer token. The private key never leaves this process and is never logged.

use crate::fsutil::write_atomic;
use crate::secrets::{from_keyring, read_secret, write_secret, StoreError};
use agio_sync_core::api::ApiError;
use agio_sync_core::device::{challenge_message, DeviceClient};
use agio_sync_core::logging::{Logger, TraceContext};
use base64::engine::general_purpose::STANDARD as BASE64;
use base64::Engine;
use chrono::{DateTime, Duration, SecondsFormat, Utc};
use ed25519_dalek::{Signer, SigningKey};
use rand::RngCore;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

/// The keyring service of the device key. Shared by both channels: the dev build has the same device identity.
pub const KEYRING_SERVICE: &str = "app.agio.sync";
pub const KEYRING_USER: &str = "device-signing-key";
pub const DEVICE_CACHE_FILENAME: &str = "device.json";
/// A token is renewed this long before it expires, so a pass never starts with a token about to die.
const REFRESH_MARGIN_SECONDS: i64 = 300;

/// Pause before the one retry of a failed read of the primary key store.
const KEY_STORE_RETRY_DELAY_MS: u64 = 200;

/// Where the 32-byte private seed is kept. The primary store is the OS credential store; the fallback is a file in
/// the user's local data folder, encrypted with DPAPI (Q5, see `secrets`).
pub trait SeedStore: Send + Sync {
    /// The name of the store in the logs ("keyring" or "file").
    fn name(&self) -> &'static str;
    fn load(&self) -> Result<Option<[u8; 32]>, StoreError>;
    fn save(&self, seed: &[u8; 32]) -> Result<(), StoreError>;
}

pub struct KeyringStore;

impl SeedStore for KeyringStore {
    fn name(&self) -> &'static str {
        "keyring"
    }

    fn load(&self) -> Result<Option<[u8; 32]>, StoreError> {
        let entry = keyring::Entry::new(KEYRING_SERVICE, KEYRING_USER).map_err(from_keyring)?;
        match entry.get_secret() {
            Ok(bytes) => seed_from_bytes(&bytes).map(Some),
            Err(keyring::Error::NoEntry) => Ok(None),
            Err(err) => Err(from_keyring(err)),
        }
    }

    fn save(&self, seed: &[u8; 32]) -> Result<(), StoreError> {
        let entry = keyring::Entry::new(KEYRING_SERVICE, KEYRING_USER).map_err(from_keyring)?;
        entry.set_secret(seed).map_err(from_keyring)
    }
}

pub struct FileStore {
    pub path: PathBuf,
    pub logger: Logger,
}

impl SeedStore for FileStore {
    fn name(&self) -> &'static str {
        "file"
    }

    fn load(&self) -> Result<Option<[u8; 32]>, StoreError> {
        let Some(stored) =
            read_secret(&self.path, |raw| raw.len() == 32).map_err(fallback_error)?
        else {
            return Ok(None);
        };
        let seed = seed_from_bytes(&stored.plain)?;
        if stored.legacy {
            // A plain-text seed written by an older build: protect it now. If that fails, the plain copy stays
            // and the failure is logged; the key still works.
            match self.save(&seed) {
                Ok(()) => self.logger.info(
                    "device",
                    "device_key_file_protected",
                    &TraceContext::new(),
                    0,
                    serde_json::json!({}),
                ),
                Err(err) => self.logger.warn(
                    "device",
                    "device_key_file_not_protected",
                    &TraceContext::new(),
                    0,
                    serde_json::json!({ "error_kind": err.kind, "error": err.message }),
                ),
            }
        }
        Ok(Some(seed))
    }

    fn save(&self, seed: &[u8; 32]) -> Result<(), StoreError> {
        write_secret(&self.path, seed).map_err(fallback_error)
    }
}

fn fallback_error(message: String) -> StoreError {
    StoreError {
        kind: "fallback_file",
        message,
    }
}

fn seed_from_bytes(bytes: &[u8]) -> Result<[u8; 32], StoreError> {
    <[u8; 32]>::try_from(bytes).map_err(|_| StoreError {
        kind: "invalid_seed",
        message: "stored device key has the wrong length".to_owned(),
    })
}

/// Which store the key came from (logged by name only).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KeySource {
    Primary,
    Fallback,
    Generated,
}

/// Reads the primary store. A failed read is retried once; a second failure is logged and returned.
fn read_primary(
    primary: &dyn SeedStore,
    logger: &Logger,
    trace: &TraceContext,
) -> Result<Option<[u8; 32]>, StoreError> {
    match primary.load() {
        Ok(seed) => Ok(seed),
        Err(first) => {
            logger.warn(
                "device",
                "device_key_read_retry",
                trace,
                0,
                serde_json::json!({ "store": primary.name(), "error_kind": first.kind }),
            );
            std::thread::sleep(std::time::Duration::from_millis(KEY_STORE_RETRY_DELAY_MS));
            primary.load().inspect_err(|err| {
                logger.error(
                    "device",
                    "device_key_read_failed",
                    trace,
                    0,
                    serde_json::json!({
                        "store": primary.name(),
                        "error_kind": err.kind,
                        "error": err.message,
                    }),
                );
            })
        }
    }
}

/// Reads the fallback file. A failure is logged and returned.
fn read_fallback(
    fallback: &dyn SeedStore,
    logger: &Logger,
    trace: &TraceContext,
) -> Result<Option<[u8; 32]>, String> {
    fallback.load().map_err(|err| {
        logger.error(
            "device",
            "device_key_fallback_read_failed",
            trace,
            0,
            serde_json::json!({ "store": fallback.name(), "error_kind": err.kind, "error": err.message }),
        );
        err.message
    })
}

/// Loads the signing key, or makes one and stores it.
///
/// A new key is made only when the primary store reports that there is no entry and the fallback holds none. A failed
/// read never makes a key: that would replace the key the device is registered with. The failed read is retried once;
/// if it still fails and the fallback holds no key, the operation fails and the stored key is left untouched.
pub fn load_or_create_key(
    primary: &dyn SeedStore,
    fallback: &dyn SeedStore,
    new_seed: impl FnOnce() -> [u8; 32],
    logger: &Logger,
) -> Result<(SigningKey, KeySource), String> {
    let trace = TraceContext::new();
    match read_primary(primary, logger, &trace) {
        Ok(Some(seed)) => return Ok((SigningKey::from_bytes(&seed), KeySource::Primary)),
        Ok(None) => {
            // No entry in the primary store. A key in the fallback file still counts: it is the key that was
            // stored while the primary store was failing.
            if let Some(seed) = read_fallback(fallback, logger, &trace)? {
                return Ok((SigningKey::from_bytes(&seed), KeySource::Fallback));
            }
        }
        Err(err) => {
            // The store failed, so a key may exist there. Use the fallback copy if there is one; otherwise fail.
            return match read_fallback(fallback, logger, &trace)? {
                Some(seed) => Ok((SigningKey::from_bytes(&seed), KeySource::Fallback)),
                None => Err(format!(
                    "device key unavailable ({}); no new key was made",
                    err.kind
                )),
            };
        }
    }
    // The key is truly absent: the first run on this machine.
    let seed = new_seed();
    match primary.save(&seed) {
        Ok(()) => {
            logger.info(
                "device",
                "device_key_generated",
                &trace,
                0,
                serde_json::json!({ "store": primary.name() }),
            );
            Ok((SigningKey::from_bytes(&seed), KeySource::Generated))
        }
        Err(err) => {
            logger.warn(
                "device",
                "device_key_save_failed",
                &trace,
                0,
                serde_json::json!({ "store": primary.name(), "error_kind": err.kind, "error": err.message }),
            );
            fallback.save(&seed).map_err(|save_err| {
                logger.error(
                    "device",
                    "device_key_fallback_save_failed",
                    &trace,
                    0,
                    serde_json::json!({ "store": fallback.name(), "error_kind": save_err.kind, "error": save_err.message }),
                );
                save_err.message
            })?;
            Ok((SigningKey::from_bytes(&seed), KeySource::Fallback))
        }
    }
}

pub fn random_seed() -> [u8; 32] {
    let mut seed = [0u8; 32];
    rand::thread_rng().fill_bytes(&mut seed);
    seed
}

pub fn public_key_b64(key: &SigningKey) -> String {
    BASE64.encode(key.verifying_key().to_bytes())
}

/// Ed25519 over `device_id` + newline + timestamp, base64. This is the rule the server checks.
pub fn sign_challenge(key: &SigningKey, device_id: &str, timestamp: &str) -> String {
    let signature = key.sign(challenge_message(device_id, timestamp).as_bytes());
    BASE64.encode(signature.to_bytes())
}

pub fn timestamp_at(now: DateTime<Utc>) -> String {
    now.to_rfc3339_opts(SecondsFormat::Secs, true)
}

/// First 16 hex characters of the SHA-256 of the public key: identifies the key without revealing it.
pub fn key_fingerprint(key: &SigningKey) -> String {
    let digest = Sha256::digest(key.verifying_key().to_bytes());
    digest.iter().take(8).map(|b| format!("{b:02x}")).collect()
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
struct DeviceCache {
    key_fingerprint: String,
    device_id: String,
}

/// The cached device id for `fingerprint`. `Ok(None)` when there is no cache or it belongs to another key.
fn read_device_cache(path: &Path, fingerprint: &str) -> Result<Option<String>, String> {
    let raw = match fs::read_to_string(path) {
        Ok(raw) => raw,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(format!("read device cache: {err}")),
    };
    let cache: DeviceCache =
        serde_json::from_str(&raw).map_err(|e| format!("parse device cache: {e}"))?;
    Ok((cache.key_fingerprint == fingerprint).then_some(cache.device_id))
}

fn write_device_cache(path: &Path, fingerprint: &str, device_id: &str) -> Result<(), String> {
    let cache = DeviceCache {
        key_fingerprint: fingerprint.to_owned(),
        device_id: device_id.to_owned(),
    };
    let raw = serde_json::to_string(&cache).map_err(|e| e.to_string())?;
    write_atomic(path, raw.as_bytes())
}

#[derive(Debug, Clone)]
struct CachedToken {
    token: String,
    expires_at: DateTime<Utc>,
}

/// The token cache: a token is reused until it is within the refresh margin of its expiry.
#[derive(Debug, Default)]
pub struct TokenCache {
    current: Option<CachedToken>,
}

impl TokenCache {
    pub fn valid_token(&self, now: DateTime<Utc>) -> Option<String> {
        self.current
            .as_ref()
            .filter(|c| c.expires_at - Duration::seconds(REFRESH_MARGIN_SECONDS) > now)
            .map(|c| c.token.clone())
    }

    pub fn store(&mut self, token: String, expires_at: DateTime<Utc>) {
        self.current = Some(CachedToken { token, expires_at });
    }

    pub fn clear(&mut self) {
        self.current = None;
    }
}

/// Tells whether an error is the server refusing the bearer token (`401`).
pub trait AuthFailure {
    fn is_unauthorized(&self) -> bool;
}

impl AuthFailure for ApiError {
    fn is_unauthorized(&self) -> bool {
        matches!(self, ApiError::Unauthorized { .. })
    }
}

/// Runs `call` with a bearer token. A cached token is used while it is valid; on `401` the token is dropped,
/// fetched again once, and the call is retried once. A second `401` is returned to the caller (offline).
pub fn call_with_token<T, E>(
    cache: &mut TokenCache,
    now: DateTime<Utc>,
    mut fetch: impl FnMut() -> Result<(String, DateTime<Utc>), ApiError>,
    mut call: impl FnMut(&str) -> Result<T, E>,
) -> Result<T, E>
where
    E: From<ApiError> + AuthFailure,
{
    let token = match cache.valid_token(now) {
        Some(token) => token,
        None => {
            let (token, expires_at) = fetch()?;
            cache.store(token.clone(), expires_at);
            token
        }
    };
    match call(&token) {
        Err(err) if err.is_unauthorized() => {
            cache.clear();
            let (fresh, expires_at) = fetch()?;
            cache.store(fresh.clone(), expires_at);
            call(&fresh)
        }
        other => other,
    }
}

/// The device session of the app: identity, registration (once per key) and the token cache.
pub struct DeviceAuth {
    client: DeviceClient,
    key: SigningKey,
    device_cache_path: PathBuf,
    device_id: Mutex<Option<String>>,
    tokens: Mutex<TokenCache>,
    label: Option<String>,
    logger: Logger,
}

impl DeviceAuth {
    pub fn new(
        base_url: &str,
        key: SigningKey,
        device_cache_path: PathBuf,
        label: Option<String>,
        logger: Logger,
    ) -> Result<Self, ApiError> {
        Ok(Self {
            client: DeviceClient::new(base_url)?,
            key,
            device_cache_path,
            device_id: Mutex::new(None),
            tokens: Mutex::new(TokenCache::default()),
            label,
            logger,
        })
    }

    /// Registers the public key once. The answer is cached next to the key fingerprint.
    fn device_id(&self, trace: &TraceContext) -> Result<String, ApiError> {
        if let Ok(guard) = self.device_id.lock() {
            if let Some(id) = guard.as_ref() {
                return Ok(id.clone());
            }
        }
        let fingerprint = key_fingerprint(&self.key);
        let cached = match read_device_cache(&self.device_cache_path, &fingerprint) {
            Ok(cached) => cached,
            Err(err) => {
                self.logger.warn(
                    "device",
                    "device_cache_unreadable",
                    trace,
                    0,
                    serde_json::json!({ "error": err }),
                );
                None
            }
        };
        let id = match cached {
            Some(id) => id,
            None => {
                let registration = self.client.register(
                    &public_key_b64(&self.key),
                    self.label.as_deref(),
                    trace,
                )?;
                if let Err(err) = write_device_cache(
                    &self.device_cache_path,
                    &fingerprint,
                    &registration.device_id,
                ) {
                    self.logger.warn(
                        "device",
                        "device_cache_write_failed",
                        trace,
                        0,
                        serde_json::json!({ "error": err }),
                    );
                }
                self.logger.info(
                    "device",
                    "device_registered",
                    trace,
                    0,
                    serde_json::json!({ "created": registration.created }),
                );
                registration.device_id
            }
        };
        if let Ok(mut guard) = self.device_id.lock() {
            *guard = Some(id.clone());
        }
        Ok(id)
    }

    fn fetch_token(&self, trace: &TraceContext) -> Result<(String, DateTime<Utc>), ApiError> {
        let device_id = self.device_id(trace)?;
        let now = Utc::now();
        let timestamp = timestamp_at(now);
        let signature = sign_challenge(&self.key, &device_id, &timestamp);
        let out = self
            .client
            .request_token(&device_id, &timestamp, &signature, trace)?;
        self.logger.info(
            "device",
            "token_issued",
            trace,
            0,
            serde_json::json!({ "expires_in": out.expires_in }),
        );
        let expires_at = now + Duration::seconds(i64::try_from(out.expires_in).unwrap_or(3600));
        Ok((out.access_token, expires_at))
    }

    /// Runs `call` with a valid device token, refreshing it as described in [`call_with_token`].
    pub fn with_token<T, E>(
        &self,
        trace: &TraceContext,
        call: impl FnMut(&str) -> Result<T, E>,
    ) -> Result<T, E>
    where
        E: From<ApiError> + AuthFailure,
    {
        let mut cache = self
            .tokens
            .lock()
            .map_err(|_| E::from(ApiError::Transport("token cache lock poisoned".to_owned())))?;
        call_with_token(&mut cache, Utc::now(), || self.fetch_token(trace), call)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::{fresh_dir, LogCapture};
    use ed25519_dalek::{Signature, Verifier, VerifyingKey};
    use std::cell::Cell;
    use std::sync::atomic::{AtomicUsize, Ordering};

    /// A key store in memory. The first `failing_loads` reads fail (`usize::MAX` fails every read).
    #[derive(Default)]
    struct MemoryStore {
        seed: Mutex<Option<[u8; 32]>>,
        failing_loads: usize,
        fail_save: bool,
        loads: AtomicUsize,
    }

    fn store_error() -> StoreError {
        StoreError {
            kind: "platform_failure",
            message: "credential store unavailable".to_owned(),
        }
    }

    impl SeedStore for MemoryStore {
        fn name(&self) -> &'static str {
            "memory"
        }

        fn load(&self) -> Result<Option<[u8; 32]>, StoreError> {
            let attempt = self.loads.fetch_add(1, Ordering::SeqCst);
            if attempt < self.failing_loads {
                return Err(store_error());
            }
            Ok(*self.seed.lock().expect("lock"))
        }

        fn save(&self, seed: &[u8; 32]) -> Result<(), StoreError> {
            if self.fail_save {
                return Err(store_error());
            }
            *self.seed.lock().expect("lock") = Some(*seed);
            Ok(())
        }
    }

    fn fixed_key() -> SigningKey {
        SigningKey::from_bytes(&[7u8; 32])
    }

    fn with_seed(seed: [u8; 32]) -> MemoryStore {
        MemoryStore {
            seed: Mutex::new(Some(seed)),
            ..MemoryStore::default()
        }
    }

    #[test]
    fn signature_verifies_against_the_server_rule() {
        let key = fixed_key();
        let timestamp = "2026-12-02T10:00:00Z";
        let sig_b64 = sign_challenge(&key, "42", timestamp);
        let raw = BASE64.decode(sig_b64).expect("base64");
        let signature = Signature::from_slice(&raw).expect("64 bytes");
        let verifying: VerifyingKey = key.verifying_key();
        verifying
            .verify(b"42\n2026-12-02T10:00:00Z", &signature)
            .expect("verifies over device_id + newline + timestamp");
        assert!(verifying
            .verify(b"43\n2026-12-02T10:00:00Z", &signature)
            .is_err());
    }

    #[test]
    fn public_key_is_32_bytes_base64() {
        let decoded = BASE64.decode(public_key_b64(&fixed_key())).expect("base64");
        assert_eq!(decoded.len(), 32);
    }

    #[test]
    fn first_run_creates_and_stores_the_key_then_reuses_it() {
        let logs = LogCapture::default();
        let primary = MemoryStore::default();
        let fallback = MemoryStore::default();
        let (key_a, source_a) =
            load_or_create_key(&primary, &fallback, || [9u8; 32], &logs.logger()).expect("creates");
        assert_eq!(source_a, KeySource::Generated);
        let (key_b, source_b) = load_or_create_key(
            &primary,
            &fallback,
            || panic!("must not regenerate"),
            &logs.logger(),
        )
        .expect("reuses");
        assert_eq!(source_b, KeySource::Primary);
        assert_eq!(key_a.to_bytes(), key_b.to_bytes());
    }

    #[test]
    fn a_transient_read_error_is_retried_and_the_key_is_kept() {
        let logs = LogCapture::default();
        let primary = MemoryStore {
            failing_loads: 1,
            ..with_seed([4u8; 32])
        };
        let fallback = MemoryStore::default();
        let (key, source) = load_or_create_key(
            &primary,
            &fallback,
            || panic!("must not regenerate"),
            &logs.logger(),
        )
        .expect("the retry succeeds");
        assert_eq!(source, KeySource::Primary);
        assert_eq!(key.to_bytes(), [4u8; 32]);
        assert_eq!(primary.loads.load(Ordering::SeqCst), 2, "one retry");
        assert!(logs.text().contains("device_key_read_retry"));
    }

    #[test]
    fn a_failed_read_never_makes_a_new_key() {
        let logs = LogCapture::default();
        let primary = MemoryStore {
            failing_loads: usize::MAX,
            ..MemoryStore::default()
        };
        let fallback = MemoryStore::default();
        let result = load_or_create_key(
            &primary,
            &fallback,
            || panic!("a read error must not generate a key"),
            &logs.logger(),
        );
        assert!(result.is_err());
        assert_eq!(
            primary.loads.load(Ordering::SeqCst),
            2,
            "one retry, then fail"
        );
        assert_eq!(*primary.seed.lock().expect("lock"), None, "nothing stored");
        let text = logs.text();
        assert!(text.contains("device_key_read_failed"), "{text}");
        assert!(
            text.contains("\"error_kind\":\"platform_failure\""),
            "{text}"
        );
    }

    #[test]
    fn a_failed_read_uses_the_fallback_key_when_there_is_one() {
        let logs = LogCapture::default();
        let primary = MemoryStore {
            failing_loads: usize::MAX,
            ..MemoryStore::default()
        };
        let fallback = with_seed([3u8; 32]);
        let (key, source) = load_or_create_key(
            &primary,
            &fallback,
            || panic!("must not regenerate"),
            &logs.logger(),
        )
        .expect("uses the fallback");
        assert_eq!(source, KeySource::Fallback);
        assert_eq!(key.to_bytes(), [3u8; 32]);
    }

    #[test]
    fn a_failed_primary_save_moves_the_new_key_to_the_fallback() {
        let logs = LogCapture::default();
        let primary = MemoryStore {
            fail_save: true,
            ..MemoryStore::default()
        };
        let fallback = MemoryStore::default();
        let (_, source) =
            load_or_create_key(&primary, &fallback, || [3u8; 32], &logs.logger()).expect("creates");
        assert_eq!(source, KeySource::Fallback);
        assert_eq!(*fallback.seed.lock().expect("lock"), Some([3u8; 32]));
        assert!(logs.text().contains("device_key_save_failed"));
    }

    #[test]
    fn file_store_round_trips_and_missing_file_is_none() {
        let dir = fresh_dir("device-store");
        let store = FileStore {
            path: dir.join("device.bin"),
            logger: LogCapture::default().logger(),
        };
        assert_eq!(store.load().expect("ok"), None);
        store.save(&[5u8; 32]).expect("saves");
        assert_eq!(store.load().expect("ok"), Some([5u8; 32]));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_plain_text_seed_from_an_older_build_is_protected_on_read() {
        let dir = fresh_dir("device-legacy");
        fs::create_dir_all(&dir).expect("creates folder");
        let path = dir.join("device.bin");
        fs::write(&path, [6u8; 32]).expect("writes the legacy file");
        let store = FileStore {
            path: path.clone(),
            logger: LogCapture::default().logger(),
        };
        assert_eq!(store.load().expect("reads legacy"), Some([6u8; 32]));
        let raw = fs::read(&path).expect("reads raw");
        assert_ne!(raw.as_slice(), [6u8; 32].as_slice(), "rewritten protected");
        assert_eq!(store.load().expect("reads protected"), Some([6u8; 32]));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn device_cache_is_ignored_for_another_key() {
        let dir = fresh_dir("device-cache");
        let path = dir.join(DEVICE_CACHE_FILENAME);
        let fingerprint = key_fingerprint(&fixed_key());
        write_device_cache(&path, &fingerprint, "7").expect("writes");
        assert_eq!(
            read_device_cache(&path, &fingerprint)
                .expect("reads")
                .as_deref(),
            Some("7")
        );
        assert_eq!(
            read_device_cache(&path, "0000000000000000").expect("reads"),
            None
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn valid_token_is_reused_until_the_refresh_margin() {
        let now = Utc::now();
        let mut cache = TokenCache::default();
        cache.store("old".to_owned(), now + Duration::minutes(10));
        assert_eq!(cache.valid_token(now).as_deref(), Some("old"));
        assert_eq!(
            cache.valid_token(now + Duration::minutes(6)),
            None,
            "inside the five-minute margin the token is renewed"
        );
    }

    #[test]
    fn unauthorized_refreshes_the_token_once_then_retries() {
        let now = Utc::now();
        let mut cache = TokenCache::default();
        cache.store("revoked-or-expired".to_owned(), now + Duration::hours(1));
        let fetches = Cell::new(0);
        let calls = Cell::new(0);
        let result = call_with_token(
            &mut cache,
            now,
            || {
                fetches.set(fetches.get() + 1);
                Ok(("fresh".to_owned(), now + Duration::hours(1)))
            },
            |token| {
                calls.set(calls.get() + 1);
                if token == "revoked-or-expired" {
                    Err(ApiError::Unauthorized {
                        status: 401,
                        code: None,
                        message: "expired".to_owned(),
                    })
                } else {
                    Ok(token.to_owned())
                }
            },
        );
        assert_eq!(result.expect("retry succeeds"), "fresh");
        assert_eq!(fetches.get(), 1, "one refresh");
        assert_eq!(calls.get(), 2, "one retry");
    }

    #[test]
    fn second_unauthorized_is_returned_so_the_caller_goes_offline() {
        let now = Utc::now();
        let mut cache = TokenCache::default();
        let calls = Cell::new(0);
        let result: Result<(), ApiError> = call_with_token(
            &mut cache,
            now,
            || Ok(("token".to_owned(), now + Duration::hours(1))),
            |_| {
                calls.set(calls.get() + 1);
                Err(ApiError::Unauthorized {
                    status: 401,
                    code: Some("unauthorized".to_owned()),
                    message: "no".to_owned(),
                })
            },
        );
        assert!(matches!(result, Err(ApiError::Unauthorized { .. })));
        assert_eq!(calls.get(), 2, "exactly one retry, no loop");
    }

    #[test]
    fn key_fingerprint_is_16_hex_characters() {
        let fp = key_fingerprint(&fixed_key());
        assert_eq!(fp.len(), 16);
        assert!(fp.chars().all(|c| c.is_ascii_hexdigit()));
    }
}
