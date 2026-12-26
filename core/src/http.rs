//! The HTTP rules of every Agio Vault client: the server address, the redirects and the size of each body read from
//! the network. A release build talks to an `https://` address only. Plain `http://` is allowed for a loopback address
//! in a debug build (the developer's own server) and nowhere else. A redirect is followed only to the same address, so
//! a bearer token never leaves for another host or for a plain connection.

use crate::api::ApiError;
use reqwest::blocking::{ClientBuilder, Response};
use reqwest::redirect::{Attempt, Policy};
use reqwest::Url;
use std::io::Read;
use std::net::IpAddr;
use std::time::Duration;
use thiserror::Error;

/// Largest body of a manifest answer. The manifest lists one entry per file of the Vault's data.
pub const MAX_MANIFEST_BYTES: u64 = 8 * 1024 * 1024;
/// Largest body of a data answer or file: pricebooks, history, extras, the houses file, history bundles and downloads.
pub const MAX_DATA_BYTES: u64 = 64 * 1024 * 1024;
/// Largest body of any other answer: small JSON answers (register, token, link, houses list, upload) and error bodies.
pub const MAX_JSON_BYTES: u64 = 1024 * 1024;
/// How many redirects one request may follow. Every one of them must stay on the same address.
pub const MAX_REDIRECTS: usize = 3;

// The limits keep their order: a small answer never gets a bigger cap than a data file.
const _: () = assert!(MAX_JSON_BYTES < MAX_MANIFEST_BYTES && MAX_MANIFEST_BYTES < MAX_DATA_BYTES);

/// Why a server address is refused.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum ServerUrlError {
    #[error("the server address must start with https:// (http:// is only for a loopback address in a debug build)")]
    InsecureScheme,
    #[error("the server address must start with http:// or https://")]
    InvalidScheme,
    #[error("the server address has no host")]
    NoHost,
}

/// Checks a server address. `https://` with a host is always accepted. `http://` is accepted only when
/// `allow_loopback_http` is set (debug builds) and the host is a loopback address (`localhost`, `127.0.0.0/8`, `::1`).
pub fn check_server_url(raw: &str, allow_loopback_http: bool) -> Result<(), ServerUrlError> {
    let url = Url::parse(raw).map_err(|_| ServerUrlError::InvalidScheme)?;
    let host = url.host_str().ok_or(ServerUrlError::NoHost)?;
    match url.scheme() {
        "https" => Ok(()),
        "http" if allow_loopback_http && is_loopback_host(host) => Ok(()),
        "http" => Err(ServerUrlError::InsecureScheme),
        _ => Err(ServerUrlError::InvalidScheme),
    }
}

/// Whether a host name or address is this machine. `host_str` keeps the brackets of an IPv6 address.
pub fn is_loopback_host(host: &str) -> bool {
    if host.eq_ignore_ascii_case("localhost") {
        return true;
    }
    let bare = host.trim_start_matches('[').trim_end_matches(']');
    bare.parse::<IpAddr>().is_ok_and(|ip| ip.is_loopback())
}

/// The redirect rule: a redirect is followed only when it keeps the scheme, the host and the port of the first address,
/// and at most [`MAX_REDIRECTS`] are followed. Anything else is an error, so no token is sent to it.
pub fn same_origin_redirects(origin: &Url) -> Policy {
    let origin = origin.clone();
    Policy::custom(move |attempt: Attempt<'_>| {
        if attempt.previous().len() >= MAX_REDIRECTS {
            return attempt.error("too many redirects");
        }
        if same_origin(&origin, attempt.url()) {
            attempt.follow()
        } else {
            attempt.error("redirect to another address refused")
        }
    })
}

fn same_origin(origin: &Url, next: &Url) -> bool {
    origin.scheme() == next.scheme()
        && origin.host_str() == next.host_str()
        && origin.port_or_known_default() == next.port_or_known_default()
}

/// A blocking client builder for the Vault at `base_url`, with the timeout and the redirect rule of the Vault clients.
/// `base_url` must be a valid address; the scheme rule is checked where the address is read (see [`check_server_url`]).
pub fn vault_client_builder(base_url: &str, timeout: Duration) -> Result<ClientBuilder, ApiError> {
    let origin = Url::parse(base_url)
        .map_err(|_| ApiError::Transport("the server address is not a valid URL".to_owned()))?;
    Ok(reqwest::blocking::Client::builder()
        .timeout(timeout)
        .redirect(same_origin_redirects(&origin)))
}

/// Reads the whole body of `response`, at most `limit` bytes of what the reader yields. The response decodes gzip
/// itself, so the limit counts the decompressed bytes. A longer body is an error, and the bytes read so far are dropped.
pub fn read_limited(response: &mut Response, limit: u64) -> Result<Vec<u8>, ApiError> {
    read_capped(response, limit)
}

/// The body of an error answer, kept for its code only. A failed or oversized error body gives no text.
pub fn read_error_body(response: &mut Response) -> Vec<u8> {
    read_capped(response, MAX_JSON_BYTES).unwrap_or_default()
}

fn read_capped<R: Read>(reader: R, limit: u64) -> Result<Vec<u8>, ApiError> {
    let mut body = Vec::new();
    reader
        .take(limit.saturating_add(1))
        .read_to_end(&mut body)
        .map_err(|err| ApiError::Transport(err.to_string()))?;
    if u64::try_from(body.len()).unwrap_or(u64::MAX) > limit {
        return Err(ApiError::TooLarge { limit });
    }
    Ok(body)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn https_is_always_accepted_with_a_host() {
        assert_eq!(
            check_server_url("https://vault.example.test", false),
            Ok(())
        );
        assert_eq!(check_server_url("https://vault.example.test", true), Ok(()));
        assert_eq!(check_server_url("https://127.0.0.1:8443", false), Ok(()));
    }

    #[test]
    fn plain_http_to_a_real_host_is_refused_even_in_debug() {
        assert_eq!(
            check_server_url("http://vault.example.test", true),
            Err(ServerUrlError::InsecureScheme)
        );
        assert_eq!(
            check_server_url("http://vault.example.test", false),
            Err(ServerUrlError::InsecureScheme)
        );
    }

    #[test]
    fn plain_http_to_loopback_is_only_for_debug_builds() {
        assert_eq!(check_server_url("http://127.0.0.1:8000", true), Ok(()));
        assert_eq!(check_server_url("http://localhost:8000", true), Ok(()));
        assert_eq!(check_server_url("http://[::1]:8000", true), Ok(()));
        assert_eq!(
            check_server_url("http://127.0.0.1:8000", false),
            Err(ServerUrlError::InsecureScheme)
        );
    }

    #[test]
    fn other_schemes_and_missing_hosts_are_refused() {
        assert_eq!(
            check_server_url("ftp://vault.example.test", true),
            Err(ServerUrlError::InvalidScheme)
        );
        assert_eq!(
            check_server_url("not a url", true),
            Err(ServerUrlError::InvalidScheme)
        );
        assert_eq!(
            check_server_url("https://", false),
            Err(ServerUrlError::InvalidScheme)
        );
    }

    #[test]
    fn loopback_names_are_recognised() {
        assert!(is_loopback_host("127.0.0.1"));
        assert!(is_loopback_host("127.10.0.7"));
        assert!(is_loopback_host("LOCALHOST"));
        assert!(is_loopback_host("[::1]"));
        assert!(!is_loopback_host("203.0.113.5"));
        assert!(!is_loopback_host("localhost.example.test"));
        assert!(!is_loopback_host("example.test"));
    }

    #[test]
    fn a_redirect_stays_on_the_same_address_only() {
        let origin = Url::parse("http://127.0.0.1:8000/v1/manifest").expect("url");
        let same = |raw: &str| same_origin(&origin, &Url::parse(raw).expect("url"));
        assert!(same("http://127.0.0.1:8000/v1/other"));
        assert!(!same("http://localhost:8000/v1/other"), "another host");
        assert!(!same("http://127.0.0.1:9000/v1/other"), "another port");
        assert!(!same("https://127.0.0.1:8000/v1/other"), "another scheme");
    }

    #[test]
    fn the_read_stops_one_byte_past_the_limit() {
        assert_eq!(read_capped(&b"abcd"[..], 4).expect("fits"), b"abcd");
        assert_eq!(read_capped(&b""[..], 0).expect("empty fits"), b"");
        let err = read_capped(&b"abcde"[..], 4).expect_err("too large");
        assert!(matches!(err, ApiError::TooLarge { limit: 4 }));
        assert_eq!(err.to_string(), "response is larger than 4 bytes");
    }
}
