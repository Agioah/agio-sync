//! Server endpoint: embedded at build time, with a hidden developer override by environment variable.

use agio_sync_core::http::{check_server_url, ServerUrlError};

/// Environment variable read at run time to point a build at another server (developers only; not in the UI).
pub const DEV_OVERRIDE_ENV: &str = "AGIO_SYNC_DEV_SERVER_URL";

/// The endpoint embedded by `build.rs` (`AGIO_VAULT_URL` at build time).
pub const BUILD_SERVER_URL: &str = env!("AGIO_VAULT_URL");

/// Why the server address is refused: the scheme or the host (see `agio_sync_core::http::check_server_url`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EndpointError(pub ServerUrlError);

impl std::fmt::Display for EndpointError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.0.fmt(f)
    }
}

/// Chooses the endpoint: the developer override when it is set and not blank, otherwise the build-time value. The
/// address must be `https://`; `http://` is accepted only for a loopback host and only when `allow_loopback_http` is set
/// (debug builds and `e2e`). Pure, so the rule is testable without touching the environment.
pub fn resolve_server_url(
    build_value: &str,
    dev_override: Option<&str>,
    allow_loopback_http: bool,
) -> Result<String, EndpointError> {
    let chosen = dev_override
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .unwrap_or(build_value.trim());
    let normalized = chosen.trim_end_matches('/');
    check_server_url(normalized, allow_loopback_http).map_err(EndpointError)?;
    Ok(normalized.to_owned())
}

/// The override as this build may use it: only debug and `e2e` builds read the variable, the same gate as the isolated
/// data folder (`paths::isolated_root`). A release build ignores it, so the device token and the activation key can
/// never be sent to another server because of a variable in the environment.
pub fn override_from_env(allowed: bool, value: Option<String>) -> Option<String> {
    allowed.then_some(value).flatten()
}

/// The endpoint this process talks to. Reads the override variable at run time, in the builds that allow it.
pub fn server_url() -> Result<String, EndpointError> {
    let allowed = cfg!(any(debug_assertions, feature = "e2e"));
    let override_value = override_from_env(allowed, std::env::var(DEV_OVERRIDE_ENV).ok());
    resolve_server_url(BUILD_SERVER_URL, override_value.as_deref(), allowed)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn build_value_is_used_without_override() {
        let url = resolve_server_url("http://127.0.0.1:28185", None, true).expect("valid");
        assert_eq!(url, "http://127.0.0.1:28185");
    }

    #[test]
    fn blank_override_is_ignored() {
        let url = resolve_server_url("http://127.0.0.1:28185", Some("   "), true).expect("valid");
        assert_eq!(url, "http://127.0.0.1:28185");
    }

    #[test]
    fn override_wins_and_trailing_slash_is_removed() {
        let url = resolve_server_url(
            "https://vault.example.test",
            Some("http://127.0.0.1:8000/"),
            true,
        )
        .expect("valid");
        assert_eq!(url, "http://127.0.0.1:8000");
    }

    #[test]
    fn a_release_address_is_https() {
        let url = resolve_server_url("https://vault.example.test/", None, false).expect("valid");
        assert_eq!(url, "https://vault.example.test");
    }

    #[test]
    fn a_release_build_refuses_plain_http_even_to_loopback() {
        assert!(resolve_server_url("http://127.0.0.1:28185", None, false).is_err());
        assert!(resolve_server_url("http://localhost:8000", None, false).is_err());
    }

    #[test]
    fn plain_http_to_a_real_host_is_refused_even_in_debug() {
        assert!(resolve_server_url("http://vault.example.test", None, true).is_err());
    }

    #[test]
    fn other_schemes_are_refused() {
        assert!(resolve_server_url("ftp://example.test", None, true).is_err());
    }

    #[test]
    fn a_refused_override_is_not_replaced_by_the_build_value() {
        assert!(
            resolve_server_url("https://vault.example.test", Some("http://evil.test"), true)
                .is_err()
        );
    }

    #[test]
    fn a_build_that_does_not_allow_the_override_ignores_the_variable() {
        assert_eq!(
            override_from_env(false, Some("http://evil.test".to_owned())),
            None
        );
        assert_eq!(
            override_from_env(true, Some("http://127.0.0.1:8000".to_owned())).as_deref(),
            Some("http://127.0.0.1:8000")
        );
        let url = resolve_server_url(
            "https://vault.example.test",
            override_from_env(false, Some("http://evil.test".to_owned())).as_deref(),
            false,
        )
        .expect("valid");
        assert_eq!(url, "https://vault.example.test", "the build value is used");
    }

    #[test]
    fn build_constant_has_a_valid_scheme_for_this_build() {
        let allowed = cfg!(any(debug_assertions, feature = "e2e"));
        assert!(resolve_server_url(BUILD_SERVER_URL, None, allowed).is_ok());
    }
}
