#![cfg_attr(not(test), deny(clippy::unwrap_used))]

pub mod api;
pub mod bridge;
pub mod compact;
pub mod config;
pub mod device;
pub mod download_choice;
pub mod history_bundle;
pub mod http;
pub mod layout;
pub mod link;
pub mod logging;
pub mod manifest;
pub mod price_files;
pub mod realms;
pub mod scans;
pub mod sync;
pub mod writer;
