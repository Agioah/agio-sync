use clap::{Args, Parser, Subcommand};
use serde::Deserialize;
use std::collections::HashMap;
use std::fmt;
use std::fs;
use std::path::{Path, PathBuf};
use thiserror::Error;

pub const DEFAULT_EXTERNAL_KEY: &str = "primary";

pub const ENV_SERVER_URL: &str = "AGIO_SYNC_SERVER_URL";
pub const ENV_API_TOKEN: &str = "AGIO_SYNC_API_TOKEN";
pub const ENV_OUTPUT_DIR: &str = "AGIO_SYNC_OUTPUT_DIR";
pub const ENV_REGION: &str = "AGIO_SYNC_REGION";
pub const ENV_RULESET: &str = "AGIO_SYNC_RULESET";
pub const ENV_FACTION: &str = "AGIO_SYNC_FACTION";
pub const ENV_EXTERNAL_KEY: &str = "AGIO_SYNC_EXTERNAL_KEY";

/// Wrapper that prevents accidental printing or logging of the API token.
#[derive(Clone, PartialEq, Eq)]
pub struct SecretToken(String);

impl SecretToken {
    pub fn new(raw: impl Into<String>) -> Result<Self, ConfigError> {
        let value = raw.into();
        let trimmed = value.trim();
        if trimmed.is_empty() {
            return Err(ConfigError::MissingField("api_token (AGIO_SYNC_API_TOKEN)"));
        }
        Ok(Self(trimmed.to_owned()))
    }

    pub fn expose(&self) -> &str {
        &self.0
    }
}

impl fmt::Debug for SecretToken {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("[REDACTED]")
    }
}

impl fmt::Display for SecretToken {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("[REDACTED]")
    }
}

#[derive(Debug, Error)]
pub enum ConfigError {
    #[error("missing required configuration: {0}")]
    MissingField(&'static str),

    #[error("invalid server URL '{0}': expected https:// (http:// only for a loopback address in a debug build)")]
    InvalidServerUrl(String),

    #[error("invalid --interval value {0}: must be >= 1 second")]
    InvalidInterval(u64),

    #[error("failed to read config file {path}: {source}")]
    ReadConfig {
        path: PathBuf,
        source: std::io::Error,
    },

    #[error("failed to parse TOML config file {path}: {source}")]
    ParseConfig {
        path: PathBuf,
        source: Box<toml::de::Error>,
    },
}

#[derive(Debug, Parser)]
#[command(
    name = "agio-sync-cli",
    version,
    about = "List auction houses and sync precomputed price books to local JSON and Lua files."
)]
pub struct Cli {
    /// Optional path to a TOML configuration file.
    #[arg(long, global = true, value_name = "PATH")]
    pub config: Option<PathBuf>,

    /// Base URL of the export server (overrides AGIO_SYNC_SERVER_URL).
    #[arg(long, global = true, value_name = "URL")]
    pub server_url: Option<String>,

    /// Per-device bearer token. Prefer AGIO_SYNC_API_TOKEN: the environment wins over this flag, and a token given
    /// here is logged as a warning because other users of the machine can see it in the process list.
    #[arg(long, global = true, value_name = "TOKEN")]
    pub api_token: Option<String>,

    /// Output directory for JSON, Lua, and .etag-state.json (overrides AGIO_SYNC_OUTPUT_DIR).
    #[arg(long, global = true, value_name = "DIR")]
    pub output_dir: Option<PathBuf>,

    #[command(subcommand)]
    pub command: Command,
}

#[derive(Debug, Subcommand)]
pub enum Command {
    /// List available auction houses for a region and ruleset.
    Houses(HousesArgs),
    /// Synchronize one house or all houses in a region/ruleset.
    Sync(SyncArgs),
    /// Build the once-a-day history bundle of each house of a region/ruleset from its cached house (run after `sync`).
    History(HistoryArgs),
}

#[derive(Debug, Args)]
pub struct HistoryArgs {
    /// Region code (e.g., us). Overrides AGIO_SYNC_REGION.
    #[arg(long)]
    pub region: Option<String>,

    /// Ruleset code (e.g., normal). Overrides AGIO_SYNC_RULESET.
    #[arg(long)]
    pub ruleset: Option<String>,
}

#[derive(Debug, Args)]
pub struct HousesArgs {
    /// Region code (e.g., us, eu). Overrides AGIO_SYNC_REGION.
    #[arg(long)]
    pub region: Option<String>,

    /// Ruleset code (e.g., normal, hardcore). Overrides AGIO_SYNC_RULESET.
    #[arg(long)]
    pub ruleset: Option<String>,
}

#[derive(Debug, Args)]
pub struct SyncArgs {
    /// Region code (e.g., us). Overrides AGIO_SYNC_REGION.
    #[arg(long)]
    pub region: Option<String>,

    /// Ruleset code (e.g., normal). Overrides AGIO_SYNC_RULESET.
    #[arg(long)]
    pub ruleset: Option<String>,

    /// Faction code (e.g., horde, alliance). Overrides AGIO_SYNC_FACTION.
    #[arg(long)]
    pub faction: Option<String>,

    /// Realm external key (e.g., forever_ah:5 or primary). Overrides AGIO_SYNC_EXTERNAL_KEY.
    #[arg(long)]
    pub external_key: Option<String>,

    /// Sync every house returned by /v1/exports/houses for region + ruleset.
    #[arg(long, conflicts_with_all = ["faction", "external_key"])]
    pub all_houses: bool,

    /// Run a single sync pass and exit (default).
    #[arg(long, conflicts_with = "interval")]
    pub once: bool,

    /// Poll continuously every N seconds until Ctrl+C.
    #[arg(long, value_name = "SECONDS")]
    pub interval: Option<u64>,
}

#[derive(Debug, Default, Deserialize)]
pub struct TomlConfig {
    pub server_url: Option<String>,
    pub api_token: Option<String>,
    pub output_dir: Option<PathBuf>,
    pub region: Option<String>,
    pub ruleset: Option<String>,
    pub faction: Option<String>,
    pub external_key: Option<String>,
}

/// Environment lookup abstraction so unit tests do not mutate process-global env vars.
pub trait EnvLookup {
    fn get(&self, key: &str) -> Option<String>;
}

pub struct ProcessEnv;

impl EnvLookup for ProcessEnv {
    fn get(&self, key: &str) -> Option<String> {
        std::env::var(key).ok()
    }
}

impl EnvLookup for HashMap<String, String> {
    fn get(&self, key: &str) -> Option<String> {
        self.get(key).cloned()
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SyncTarget {
    Single {
        region: String,
        ruleset: String,
        faction: String,
        external_key: String,
    },
    AllHouses {
        region: String,
        ruleset: String,
    },
}

impl SyncTarget {
    /// The region of the target. Every house of one sync shares the region and the ruleset.
    pub fn region(&self) -> &str {
        match self {
            Self::Single { region, .. } | Self::AllHouses { region, .. } => region,
        }
    }

    /// The ruleset of the target.
    pub fn ruleset(&self) -> &str {
        match self {
            Self::Single { ruleset, .. } | Self::AllHouses { ruleset, .. } => ruleset,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ScheduleMode {
    Once,
    Interval(std::time::Duration),
}

#[derive(Debug, Clone)]
pub enum ResolvedCommand {
    Houses {
        region: String,
        ruleset: String,
    },
    Sync {
        output_dir: PathBuf,
        target: SyncTarget,
        schedule: ScheduleMode,
    },
    History {
        output_dir: PathBuf,
        region: String,
        ruleset: String,
    },
}

/// Where the API token came from. Only the environment keeps it out of the process list and out of a file on disk.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TokenSource {
    Env,
    Cli,
    Toml,
}

impl TokenSource {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Env => "env",
            Self::Cli => "cli",
            Self::Toml => "toml",
        }
    }
}

#[derive(Debug, Clone)]
pub struct ResolvedConfig {
    pub server_url: String,
    pub api_token: SecretToken,
    pub api_token_source: TokenSource,
    pub command: ResolvedCommand,
}

impl ResolvedConfig {
    pub fn from_cli(cli: Cli) -> Result<Self, ConfigError> {
        Self::resolve(cli, &ProcessEnv)
    }

    pub fn resolve<E: EnvLookup>(cli: Cli, env: &E) -> Result<Self, ConfigError> {
        let toml_cfg = match cli.config.as_deref() {
            Some(path) => load_toml_config(path)?,
            None => TomlConfig::default(),
        };

        let server_url_raw = pick_str(
            cli.server_url.as_deref(),
            env.get(ENV_SERVER_URL).as_deref(),
            toml_cfg.server_url.as_deref(),
        )
        .ok_or(ConfigError::MissingField(
            "server_url (AGIO_SYNC_SERVER_URL)",
        ))?;
        let server_url = normalize_server_url(&server_url_raw)?;

        // The environment is preferred over the command line and the TOML file, so a token can stay out of both.
        let (token_raw, api_token_source) =
            if let Some(token) = pick_str(None, env.get(ENV_API_TOKEN).as_deref(), None) {
                (token, TokenSource::Env)
            } else if let Some(token) = pick_str(cli.api_token.as_deref(), None, None) {
                (token, TokenSource::Cli)
            } else {
                let token = pick_str(None, None, toml_cfg.api_token.as_deref())
                    .ok_or(ConfigError::MissingField("api_token (AGIO_SYNC_API_TOKEN)"))?;
                (token, TokenSource::Toml)
            };
        let api_token = SecretToken::new(token_raw)?;

        let command = match cli.command {
            Command::Houses(args) => {
                let region = pick_str(
                    args.region.as_deref(),
                    env.get(ENV_REGION).as_deref(),
                    toml_cfg.region.as_deref(),
                )
                .ok_or(ConfigError::MissingField("region (AGIO_SYNC_REGION)"))?;
                let ruleset = pick_str(
                    args.ruleset.as_deref(),
                    env.get(ENV_RULESET).as_deref(),
                    toml_cfg.ruleset.as_deref(),
                )
                .ok_or(ConfigError::MissingField("ruleset (AGIO_SYNC_RULESET)"))?;

                ResolvedCommand::Houses { region, ruleset }
            }
            Command::History(args) => {
                let output_dir = pick_path(
                    cli.output_dir.as_deref(),
                    env.get(ENV_OUTPUT_DIR).as_deref().map(Path::new),
                    toml_cfg.output_dir.as_deref(),
                )
                .unwrap_or_else(|| PathBuf::from("."));
                let region = pick_str(
                    args.region.as_deref(),
                    env.get(ENV_REGION).as_deref(),
                    toml_cfg.region.as_deref(),
                )
                .ok_or(ConfigError::MissingField("region (AGIO_SYNC_REGION)"))?;
                let ruleset = pick_str(
                    args.ruleset.as_deref(),
                    env.get(ENV_RULESET).as_deref(),
                    toml_cfg.ruleset.as_deref(),
                )
                .ok_or(ConfigError::MissingField("ruleset (AGIO_SYNC_RULESET)"))?;
                ResolvedCommand::History {
                    output_dir,
                    region,
                    ruleset,
                }
            }
            Command::Sync(args) => {
                let output_dir = pick_path(
                    cli.output_dir.as_deref(),
                    env.get(ENV_OUTPUT_DIR).as_deref().map(Path::new),
                    toml_cfg.output_dir.as_deref(),
                )
                .unwrap_or_else(|| PathBuf::from("."));

                let region = pick_str(
                    args.region.as_deref(),
                    env.get(ENV_REGION).as_deref(),
                    toml_cfg.region.as_deref(),
                )
                .ok_or(ConfigError::MissingField("region (AGIO_SYNC_REGION)"))?;

                let ruleset = pick_str(
                    args.ruleset.as_deref(),
                    env.get(ENV_RULESET).as_deref(),
                    toml_cfg.ruleset.as_deref(),
                )
                .ok_or(ConfigError::MissingField("ruleset (AGIO_SYNC_RULESET)"))?;

                let target = if args.all_houses {
                    SyncTarget::AllHouses { region, ruleset }
                } else {
                    let faction = pick_str(
                        args.faction.as_deref(),
                        env.get(ENV_FACTION).as_deref(),
                        toml_cfg.faction.as_deref(),
                    )
                    .ok_or(ConfigError::MissingField("faction (AGIO_SYNC_FACTION)"))?;

                    let external_key = pick_str(
                        args.external_key.as_deref(),
                        env.get(ENV_EXTERNAL_KEY).as_deref(),
                        toml_cfg.external_key.as_deref(),
                    )
                    .unwrap_or_else(|| DEFAULT_EXTERNAL_KEY.to_owned());

                    SyncTarget::Single {
                        region,
                        ruleset,
                        faction,
                        external_key,
                    }
                };

                let schedule = match args.interval {
                    Some(0) => return Err(ConfigError::InvalidInterval(0)),
                    Some(secs) => ScheduleMode::Interval(std::time::Duration::from_secs(secs)),
                    None => ScheduleMode::Once,
                };

                ResolvedCommand::Sync {
                    output_dir,
                    target,
                    schedule,
                }
            }
        };

        Ok(Self {
            server_url,
            api_token,
            api_token_source,
            command,
        })
    }
}

fn load_toml_config(path: &Path) -> Result<TomlConfig, ConfigError> {
    let content = fs::read_to_string(path).map_err(|source| ConfigError::ReadConfig {
        path: path.to_path_buf(),
        source,
    })?;
    toml::from_str::<TomlConfig>(&content).map_err(|source| ConfigError::ParseConfig {
        path: path.to_path_buf(),
        source: Box::new(source),
    })
}

fn pick_str(cli: Option<&str>, env: Option<&str>, toml: Option<&str>) -> Option<String> {
    [cli, env, toml]
        .into_iter()
        .flatten()
        .map(str::trim)
        .find(|s| !s.is_empty())
        .map(ToOwned::to_owned)
}

fn pick_path(cli: Option<&Path>, env: Option<&Path>, toml: Option<&Path>) -> Option<PathBuf> {
    [cli, env, toml]
        .into_iter()
        .flatten()
        .find(|p| !p.as_os_str().is_empty())
        .map(Path::to_path_buf)
}

fn normalize_server_url(raw: &str) -> Result<String, ConfigError> {
    let trimmed = raw.trim().trim_end_matches('/');
    crate::http::check_server_url(trimmed, cfg!(debug_assertions))
        .map_err(|_| ConfigError::InvalidServerUrl(raw.to_owned()))?;
    Ok(trimmed.to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn secret_token_redacts_display_and_debug() {
        let token = SecretToken::new("my-secret-value").expect("valid token");
        assert_eq!(format!("{token}"), "[REDACTED]");
        assert_eq!(format!("{token:?}"), "[REDACTED]");
        assert_eq!(token.expose(), "my-secret-value");
    }

    #[test]
    fn precedence_prefers_cli_over_env_over_toml() {
        let dir = std::env::temp_dir().join("agio_sync_core_cfg_test");
        let _ = fs::create_dir_all(&dir);
        let toml_path = dir.join("config.toml");
        fs::write(
            &toml_path,
            r#"
server_url = "https://toml.example.com/"
api_token = "toml-token"
output_dir = "C:\\toml-out"
region = "eu"
ruleset = "hardcore"
faction = "alliance"
external_key = "forever_ah:9"
"#,
        )
        .expect("write toml");

        let mut env = HashMap::new();
        env.insert(
            ENV_SERVER_URL.to_owned(),
            "https://env.example.com/".to_owned(),
        );
        env.insert(ENV_API_TOKEN.to_owned(), "env-token".to_owned());
        env.insert(ENV_REGION.to_owned(), "us".to_owned());

        let cli = Cli::try_parse_from([
            "agio-sync-cli",
            "--config",
            toml_path.to_str().expect("utf8 path"),
            "--server-url",
            "https://cli.example.com/",
            "sync",
            "--faction",
            "horde",
            "--once",
        ])
        .expect("parse cli");

        let resolved = ResolvedConfig::resolve(cli, &env).expect("resolve config");
        assert_eq!(resolved.server_url, "https://cli.example.com");
        assert_eq!(resolved.api_token.expose(), "env-token");

        match resolved.command {
            ResolvedCommand::Sync {
                output_dir,
                target:
                    SyncTarget::Single {
                        region,
                        ruleset,
                        faction,
                        external_key,
                    },
                schedule,
            } => {
                assert_eq!(output_dir, PathBuf::from(r"C:\toml-out"));
                assert_eq!(region, "us");
                assert_eq!(ruleset, "hardcore");
                assert_eq!(faction, "horde");
                assert_eq!(external_key, "forever_ah:9");
                assert_eq!(schedule, ScheduleMode::Once);
            }
            other => panic!("unexpected resolved command: {other:?}"),
        }

        let _ = fs::remove_file(&toml_path);
    }

    #[test]
    fn the_api_token_prefers_the_environment_then_the_command_line_then_the_toml_file() {
        let dir = std::env::temp_dir().join("agio_sync_core_token_source_test");
        let _ = fs::create_dir_all(&dir);
        let toml_path = dir.join("config.toml");
        fs::write(
            &toml_path,
            "server_url = \"http://127.0.0.1:8000\"\napi_token = \"synthetic-toml\"\n",
        )
        .expect("write toml");
        let config_arg = toml_path.to_str().expect("utf8 path").to_owned();
        let resolve = |extra: &[&str], env: &HashMap<String, String>| {
            let mut argv = vec!["agio-sync-cli", "--config", config_arg.as_str()];
            argv.extend_from_slice(extra);
            argv.extend_from_slice(&[
                "sync",
                "--region",
                "us",
                "--ruleset",
                "normal",
                "--all-houses",
            ]);
            let cli = Cli::try_parse_from(argv).expect("parse cli");
            ResolvedConfig::resolve(cli, env).expect("resolve")
        };

        let no_env = HashMap::new();
        let mut env = HashMap::new();
        env.insert(ENV_API_TOKEN.to_owned(), "synthetic-env".to_owned());

        let from_toml = resolve(&[], &no_env);
        assert_eq!(from_toml.api_token.expose(), "synthetic-toml");
        assert_eq!(from_toml.api_token_source, TokenSource::Toml);

        let from_cli = resolve(&["--api-token", "synthetic-cli"], &no_env);
        assert_eq!(from_cli.api_token.expose(), "synthetic-cli");
        assert_eq!(from_cli.api_token_source, TokenSource::Cli);

        let from_env = resolve(&["--api-token", "synthetic-cli"], &env);
        assert_eq!(from_env.api_token.expose(), "synthetic-env");
        assert_eq!(from_env.api_token_source, TokenSource::Env);
        assert_eq!(from_env.api_token_source.as_str(), "env");

        let _ = fs::remove_file(&toml_path);
    }

    #[test]
    fn single_sync_defaults_external_key_to_primary() {
        let mut env = HashMap::new();
        env.insert(
            ENV_SERVER_URL.to_owned(),
            "http://127.0.0.1:8000".to_owned(),
        );
        env.insert(ENV_API_TOKEN.to_owned(), "tok-123".to_owned());

        let cli = Cli::try_parse_from([
            "agio-sync-cli",
            "sync",
            "--region",
            "us",
            "--ruleset",
            "normal",
            "--faction",
            "horde",
        ])
        .expect("parse cli");

        let resolved = ResolvedConfig::resolve(cli, &env).expect("resolve");
        match resolved.command {
            ResolvedCommand::Sync {
                target: SyncTarget::Single { external_key, .. },
                schedule,
                ..
            } => {
                assert_eq!(external_key, "primary");
                assert_eq!(schedule, ScheduleMode::Once);
            }
            other => panic!("unexpected command: {other:?}"),
        }
    }
}
