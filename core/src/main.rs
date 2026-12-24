#![cfg_attr(not(test), deny(clippy::unwrap_used))]

use agio_sync_core::config::{Cli, ResolvedCommand, ResolvedConfig, ScheduleMode};
use agio_sync_core::logging::{Logger, TraceContext};
use agio_sync_core::sync::{execute_command, StopSignal};
use clap::Parser;
use serde_json::json;
use std::process::ExitCode;

fn main() -> ExitCode {
    let cli = Cli::parse();
    let logger = Logger::stdout();

    let cfg = match ResolvedConfig::from_cli(cli) {
        Ok(resolved) => resolved,
        Err(err) => {
            let trace = TraceContext::new();
            logger.error(
                "config",
                "invalid_config",
                &trace,
                0,
                json!({ "error": err.to_string() }),
            );
            return ExitCode::from(2);
        }
    };

    let stop = StopSignal::new();
    if matches!(
        cfg.command,
        ResolvedCommand::Sync {
            schedule: ScheduleMode::Interval(_),
            ..
        }
    ) {
        let stop_handle = stop.clone();
        if let Err(err) = ctrlc::set_handler(move || {
            stop_handle.trigger();
        }) {
            let trace = TraceContext::new();
            logger.warn(
                "sync",
                "ctrlc_handler_failed",
                &trace,
                0,
                json!({ "error": err.to_string() }),
            );
        }
    }

    let mut stdout = std::io::stdout();
    match execute_command(&cfg, &logger, &mut stdout, &stop) {
        Ok(()) => ExitCode::SUCCESS,
        Err(_) => ExitCode::from(1),
    }
}
