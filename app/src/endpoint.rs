//! Server endpoint: embedded at build time, with a hidden developer override by environment variable.

/// Environment variable read at run time to point a build at another server (developers only; not in the UI).
pub const DEV_OVERRIDE_ENV: &str = "AGIO_SYNC_DEV_SERVER_URL";

/// The endpoint embedded by `build.rs` (`AGIO_VAULT_URL` at build time).
pub const BUILD_SERVER_URL: &str = env!("AGIO_VAULT_URL");

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EndpointError {
    InvalidScheme,
}

impl std::fmt::Display for EndpointError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::InvalidScheme => write!(f, "server URL must start with http:// or https://"),
        }
    }
}

/// Chooses the endpoint: the developer override when it is set and not blank, otherwise the build-time value.
/// Pure, so the rule is testable without touching the environment.
pub fn resolve_server_url(
    build_value: &str,
    dev_override: Option<&str>,
) -> Result<String, EndpointError> {
    let chosen = dev_override
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .unwrap_or(build_value.trim());
    let normalized = chosen.trim_end_matches('/');
    if !(normalized.starts_with("http://") || normalized.starts_with("https://")) {
        return Err(EndpointError::InvalidScheme);
    }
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
    resolve_server_url(BUILD_SERVER_URL, override_value.as_deref())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn build_value_is_used_without_override() {
        let url = resolve_server_url("http://127.0.0.1:28185", None).expect("valid");
        assert_eq!(url, "http://127.0.0.1:28185");
    }

    #[test]
    fn blank_override_is_ignored() {
        let url = resolve_server_url("http://127.0.0.1:28185", Some("   ")).expect("valid");
        assert_eq!(url, "http://127.0.0.1:28185");
    }

    #[test]
    fn override_wins_and_trailing_slash_is_removed() {
        let url = resolve_server_url("http://127.0.0.1:28185", Some("http://127.0.0.1:8000/"))
            .expect("valid");
        assert_eq!(url, "http://127.0.0.1:8000");
    }

    #[test]
    fn other_schemes_are_refused() {
        assert_eq!(
            resolve_server_url("ftp://example.test", None),
            Err(EndpointError::InvalidScheme)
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
            "http://127.0.0.1:28185",
            override_from_env(false, Some("http://evil.test".to_owned())).as_deref(),
        )
        .expect("valid");
        assert_eq!(url, "http://127.0.0.1:28185", "the build value is used");
    }

    #[test]
    fn build_constant_has_a_valid_scheme() {
        assert!(BUILD_SERVER_URL.starts_with("http"));
    }
}
