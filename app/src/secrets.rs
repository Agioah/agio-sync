//! Secrets the app keeps outside the OS credential store when that store fails (the fallback files). A fallback file
//! is encrypted with DPAPI for the current Windows user (CryptProtectData, user scope), so another account or another
//! machine cannot read it. Plain-text fallback files written by older builds are read once and rewritten protected.

use crate::fsutil::write_atomic;
use std::fmt;
use std::fs;
use std::io::ErrorKind;
use std::path::Path;

/// A failed read or write of a secret store. `kind` names the class of failure and is the only part logged with a
/// keyring failure; `message` is the detail. Neither holds the secret.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StoreError {
    pub kind: &'static str,
    pub message: String,
}

impl fmt::Display for StoreError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

/// The error of the OS credential store, with its class: the keyring crate's variants, never the stored bytes.
pub fn from_keyring(err: keyring::Error) -> StoreError {
    let kind = match &err {
        keyring::Error::PlatformFailure(_) => "platform_failure",
        keyring::Error::NoStorageAccess(_) => "no_storage_access",
        keyring::Error::NoEntry => "no_entry",
        keyring::Error::BadEncoding(_) => "bad_encoding",
        keyring::Error::TooLong(_, _) => "too_long",
        keyring::Error::Invalid(_, _) => "invalid",
        keyring::Error::Ambiguous(_) => "ambiguous",
        _ => "other",
    };
    StoreError {
        kind,
        message: err.to_string(),
    }
}

/// A secret read from a fallback file. `legacy` is true when the file held the secret in plain text (the format of
/// older builds); the caller rewrites it with [`write_secret`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StoredSecret {
    pub plain: Vec<u8>,
    pub legacy: bool,
}

/// Writes `plain` to `path`, encrypted with DPAPI and written atomically.
pub fn write_secret(path: &Path, plain: &[u8]) -> Result<(), String> {
    let protected = dpapi::protect(plain)?;
    write_atomic(path, &protected)
}

/// Reads the secret of `path`. `Ok(None)` when the file does not exist. A file that DPAPI cannot open is accepted
/// only when `looks_plain` says it has the shape of an old plain-text secret; anything else is an error, never a
/// guess.
pub fn read_secret(
    path: &Path,
    looks_plain: impl Fn(&[u8]) -> bool,
) -> Result<Option<StoredSecret>, String> {
    let raw = match fs::read(path) {
        Ok(raw) => raw,
        Err(err) if err.kind() == ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(format!("read secret file: {err}")),
    };
    match dpapi::unprotect(&raw) {
        Ok(plain) => Ok(Some(StoredSecret {
            plain,
            legacy: false,
        })),
        Err(_) if looks_plain(&raw) => Ok(Some(StoredSecret {
            plain: raw,
            legacy: true,
        })),
        Err(err) => Err(format!("secret file is not readable: {err}")),
    }
}

#[cfg(windows)]
mod dpapi {
    use windows_sys::core::BOOL;
    use windows_sys::Win32::Foundation::{GetLastError, LocalFree};
    use windows_sys::Win32::Security::Cryptography::{
        CryptProtectData, CryptUnprotectData, CRYPTPROTECT_UI_FORBIDDEN, CRYPT_INTEGER_BLOB,
    };

    pub fn protect(plain: &[u8]) -> Result<Vec<u8>, String> {
        let input = blob_of(plain)?;
        let mut output = CRYPT_INTEGER_BLOB {
            cbData: 0,
            pbData: std::ptr::null_mut(),
        };
        // SAFETY: `input` points at `plain`, which outlives the call. The API fills `output` on success, and
        // `take_output` frees it.
        let ok = unsafe {
            CryptProtectData(
                &input,
                std::ptr::null(),
                std::ptr::null(),
                std::ptr::null(),
                std::ptr::null(),
                CRYPTPROTECT_UI_FORBIDDEN,
                &mut output,
            )
        };
        take_output(ok, output, "CryptProtectData")
    }

    pub fn unprotect(cipher: &[u8]) -> Result<Vec<u8>, String> {
        let input = blob_of(cipher)?;
        let mut output = CRYPT_INTEGER_BLOB {
            cbData: 0,
            pbData: std::ptr::null_mut(),
        };
        // SAFETY: as in `protect`. No description and no prompt are requested (UI forbidden).
        let ok = unsafe {
            CryptUnprotectData(
                &input,
                std::ptr::null_mut(),
                std::ptr::null(),
                std::ptr::null(),
                std::ptr::null(),
                CRYPTPROTECT_UI_FORBIDDEN,
                &mut output,
            )
        };
        take_output(ok, output, "CryptUnprotectData")
    }

    fn blob_of(bytes: &[u8]) -> Result<CRYPT_INTEGER_BLOB, String> {
        let cb_data = u32::try_from(bytes.len()).map_err(|_| "secret is too long".to_owned())?;
        Ok(CRYPT_INTEGER_BLOB {
            cbData: cb_data,
            pbData: bytes.as_ptr().cast_mut(),
        })
    }

    /// Copies the output of a DPAPI call and frees the buffer the API allocated.
    fn take_output(ok: BOOL, output: CRYPT_INTEGER_BLOB, api: &str) -> Result<Vec<u8>, String> {
        if ok == 0 {
            // SAFETY: GetLastError reads the calling thread's last error code; it has no other effect.
            let code = unsafe { GetLastError() };
            return Err(format!("{api} failed (os error {code})"));
        }
        if output.pbData.is_null() {
            return Ok(Vec::new());
        }
        let len = usize::try_from(output.cbData).unwrap_or(0);
        // SAFETY: on success the API returns `cbData` readable bytes at `pbData`, allocated with LocalAlloc.
        let bytes = unsafe { std::slice::from_raw_parts(output.pbData, len).to_vec() };
        // SAFETY: the buffer came from the API and is freed exactly once, here.
        unsafe { LocalFree(output.pbData.cast()) };
        Ok(bytes)
    }
}

#[cfg(not(windows))]
mod dpapi {
    pub fn protect(_plain: &[u8]) -> Result<Vec<u8>, String> {
        Err("DPAPI is only available on Windows".to_owned())
    }

    pub fn unprotect(_cipher: &[u8]) -> Result<Vec<u8>, String> {
        Err("DPAPI is only available on Windows".to_owned())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fresh_path(name: &str) -> std::path::PathBuf {
        let dir =
            std::env::temp_dir().join(format!("agio-test-secrets-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        dir.join("secret.bin")
    }

    #[test]
    fn keyring_errors_keep_their_class_only() {
        assert_eq!(from_keyring(keyring::Error::NoEntry).kind, "no_entry");
        assert_eq!(
            from_keyring(keyring::Error::BadEncoding(vec![1, 2, 3])).kind,
            "bad_encoding"
        );
    }

    #[test]
    fn a_missing_file_reads_as_none() {
        let path = fresh_path("missing");
        assert_eq!(read_secret(&path, |_| false).expect("reads"), None);
    }

    #[cfg(windows)]
    #[test]
    fn protected_file_round_trips_and_is_not_plain_text() {
        let path = fresh_path("round-trip");
        let secret = b"synthetic-secret-value";
        write_secret(&path, secret).expect("writes");
        let raw = fs::read(&path).expect("reads raw");
        assert!(!raw.windows(secret.len()).any(|w| w == secret));
        let stored = read_secret(&path, |_| false)
            .expect("reads")
            .expect("present");
        assert_eq!(stored.plain, secret);
        assert!(!stored.legacy);
        let _ = fs::remove_dir_all(path.parent().expect("parent"));
    }

    #[cfg(windows)]
    #[test]
    fn plain_text_file_is_read_as_legacy() {
        let path = fresh_path("legacy");
        let seed = [7u8; 32];
        fs::create_dir_all(path.parent().expect("parent")).expect("creates folder");
        fs::write(&path, seed).expect("writes legacy");
        let stored = read_secret(&path, |raw| raw.len() == 32)
            .expect("reads")
            .expect("present");
        assert!(stored.legacy);
        assert_eq!(stored.plain, seed);
        let _ = fs::remove_dir_all(path.parent().expect("parent"));
    }

    #[cfg(windows)]
    #[test]
    fn unreadable_file_that_is_not_plain_is_an_error() {
        let path = fresh_path("garbage");
        fs::create_dir_all(path.parent().expect("parent")).expect("creates folder");
        fs::write(&path, [0u8, 1, 2, 3, 0, 9]).expect("writes garbage");
        assert!(read_secret(&path, |raw| raw.len() == 32).is_err());
        let _ = fs::remove_dir_all(path.parent().expect("parent"));
    }
}
