//! The scan upload against an HTTP stub: what goes over the wire and how each answer is read.

mod common;

use agio_sync_core::config::SecretToken;
use agio_sync_core::logging::TraceContext;
use agio_sync_core::scans::{
    hmac_sha256_hex, sha256_hex, ScanClient, ScanError, ScanItem, ScanPayload, SCAN_SCHEMA,
};
use common::{spawn_stub, Canned};
use std::io::Read;

fn payload() -> ScanPayload {
    ScanPayload {
        schema: SCAN_SCHEMA.to_owned(),
        version: 1,
        region: "us".to_owned(),
        ruleset: "roleplay_pvp".to_owned(),
        faction: "horde".to_owned(),
        scan_started_at: "2026-01-01T00:00:00Z".to_owned(),
        scan_ended_at: "2026-01-01T00:00:00Z".to_owned(),
        app_version: "1.0.0".to_owned(),
        addon_version: "1.0.0".to_owned(),
        items: vec![ScanItem {
            item_id: 2589,
            price: 150,
        }],
    }
}

#[test]
fn an_upload_is_compressed_signed_and_names_its_machine() {
    let (url, received) = spawn_stub(vec![Canned {
        status: 202,
        body: r#"{"ok":true,"upload_id":"up-1"}"#,
    }]);
    let token = SecretToken::new("synthetic-token").expect("token");
    let trace = TraceContext::new();
    let accepted = ScanClient::new(&url)
        .expect("client")
        .upload_scan(&token, "machine-1", &payload(), &trace, None)
        .expect("accepted");
    assert_eq!(accepted.upload_id, "up-1");

    let request = received.recv().expect("request");
    assert!(request.request_line.starts_with("POST /v1/scans "));
    assert_eq!(
        request.header("authorization"),
        Some("Bearer synthetic-token")
    );
    assert_eq!(request.header("x-machine-id"), Some("machine-1"));
    assert_eq!(request.header("content-encoding"), Some("gzip"));
    assert_eq!(
        request.header("traceparent"),
        Some(trace.traceparent().as_str())
    );

    let canonical = format!(
        "POST\n/v1/scans\n{}\n{}\n{}",
        request.header("x-agio-timestamp").expect("timestamp"),
        request.header("x-agio-nonce").expect("nonce"),
        sha256_hex(&request.raw_body)
    );
    assert_eq!(
        request.header("x-agio-signature"),
        Some(hmac_sha256_hex(b"synthetic-token", canonical.as_bytes()).as_str()),
        "the signature covers the compressed bytes"
    );
    let mut json = String::new();
    flate2::read::GzDecoder::new(request.raw_body.as_slice())
        .read_to_string(&mut json)
        .expect("gzip body");
    assert_eq!(
        serde_json::from_str::<ScanPayload>(&json).expect("json"),
        payload()
    );
}

#[test]
fn a_ban_is_permanent_and_a_rate_limit_is_not() {
    let (url, _received) = spawn_stub(vec![
        Canned {
            status: 403,
            body: r#"{"error":"upload_banned"}"#,
        },
        Canned {
            status: 429,
            body: r#"{"error":"rate_limited"}"#,
        },
    ]);
    let client = ScanClient::new(&url).expect("client");
    let token = SecretToken::new("synthetic-token").expect("token");
    let trace = TraceContext::new();
    let send = || client.upload_scan(&token, "machine-1", &payload(), &trace, None);
    assert!(matches!(send(), Err(ScanError::Banned)));
    let limited = send().expect_err("limited");
    assert!(matches!(limited, ScanError::RateLimited) && !limited.is_permanent());
}
