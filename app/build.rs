use std::env;

/// Build-time environment variable with the Agio Vault URL. A release build cannot be produced without it.
const VAULT_URL_ENV: &str = "AGIO_VAULT_URL";

/// Debug builds that do not set `AGIO_VAULT_URL` talk to a server on this machine (developer default only).
const DEV_FALLBACK_URL: &str = "http://127.0.0.1:8000";

/// Build-time environment variable with the release channel: `prod` (the default) or `dev`. Any other value fails the build.
const CHANNEL_ENV: &str = "AGIO_SYNC_CHANNEL";
const CHANNELS: [&str; 2] = ["prod", "dev"];

fn main() {
    println!("cargo:rerun-if-env-changed={VAULT_URL_ENV}");
    println!("cargo:rerun-if-env-changed={CHANNEL_ENV}");
    let profile = env::var("PROFILE").unwrap_or_default();
    let configured = env::var(VAULT_URL_ENV)
        .ok()
        .map(|value| value.trim().trim_end_matches('/').to_owned())
        .filter(|value| !value.is_empty());

    let url = match configured {
        Some(url) => url,
        None if profile == "release" => panic!(
            "{VAULT_URL_ENV} is not set. A release build embeds the Agio Vault URL at build time: \
             set {VAULT_URL_ENV} to the address of your Agio Vault (http:// or https://) and build again."
        ),
        None => {
            println!(
                "cargo:warning={VAULT_URL_ENV} is not set; this debug build uses {DEV_FALLBACK_URL}"
            );
            DEV_FALLBACK_URL.to_owned()
        }
    };

    if !(url.starts_with("http://") || url.starts_with("https://")) {
        panic!("{VAULT_URL_ENV} must start with http:// or https://");
    }
    println!("cargo:rustc-env={VAULT_URL_ENV}={url}");

    let channel = match env::var(CHANNEL_ENV)
        .ok()
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty())
    {
        None => "prod".to_owned(),
        Some(value) if CHANNELS.contains(&value.as_str()) => value,
        Some(value) => panic!("{CHANNEL_ENV} must be one of prod or dev, not {value:?}"),
    };
    println!("cargo:rustc-env={CHANNEL_ENV}={channel}");
    tauri_build::build()
}
