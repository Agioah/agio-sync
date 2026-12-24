//! Device routes against a local stub server: request shape, `traceparent`, status mapping.

mod common;

use agio_sync_core::api::ApiError;
use agio_sync_core::device::{challenge_message, DeviceClient};
use agio_sync_core::logging::TraceContext;
use common::{spawn_stub, Canned};

fn trace() -> TraceContext {
    TraceContext::new()
}

#[test]
fn register_new_key_is_201_and_created() {
    let (base, rx) = spawn_stub(vec![Canned {
        status: 201,
        body: r#"{"device_id":"7"}"#,
    }]);
    let client = DeviceClient::new(base).expect("client");
    let reg = client
        .register("AAAA", Some("my-pc"), &trace())
        .expect("registers");
    assert_eq!(reg.device_id, "7");
    assert!(reg.created);

    let seen = rx.recv().expect("captured");
    assert_eq!(seen.request_line, "POST /v1/devices HTTP/1.1");
    assert!(seen.body.contains("\"public_key\":\"AAAA\""));
    assert!(seen.body.contains("\"label\":\"my-pc\""));
    let traceparent = seen.header("traceparent").expect("traceparent sent");
    assert!(traceparent.starts_with("00-") && traceparent.ends_with("-01"));
}

#[test]
fn register_known_key_is_200_and_not_created() {
    let (base, _rx) = spawn_stub(vec![Canned {
        status: 200,
        body: r#"{"device_id":"7"}"#,
    }]);
    let client = DeviceClient::new(base).expect("client");
    let reg = client.register("AAAA", None, &trace()).expect("registers");
    assert_eq!(reg.device_id, "7");
    assert!(!reg.created);
}

#[test]
fn token_request_sends_device_id_timestamp_and_signature() {
    let (base, rx) = spawn_stub(vec![Canned {
        status: 200,
        body: r#"{"access_token":"agd.x.y","token_type":"Bearer","expires_in":3600}"#,
    }]);
    let client = DeviceClient::new(base).expect("client");
    let token = client
        .request_token("7", "2026-12-02T10:00:00Z", "c2ln", &trace())
        .expect("token");
    assert_eq!(token.access_token, "agd.x.y");
    assert_eq!(token.token_type, "Bearer");
    assert_eq!(token.expires_in, 3600);

    let seen = rx.recv().expect("captured");
    assert_eq!(seen.request_line, "POST /v1/auth/device-token HTTP/1.1");
    let body: serde_json::Value = serde_json::from_str(&seen.body).expect("json body");
    assert_eq!(body["device_id"], "7");
    assert_eq!(body["timestamp"], "2026-12-02T10:00:00Z");
    assert_eq!(body["signature"], "c2ln");
    assert!(seen.header("traceparent").is_some());
}

#[test]
fn revoked_device_gets_unauthorized_without_leaking_details() {
    let (base, _rx) = spawn_stub(vec![Canned {
        status: 401,
        body: r#"{"error":{"code":"unauthorized","message":"Unauthorized."}}"#,
    }]);
    let client = DeviceClient::new(base).expect("client");
    let err = client
        .request_token("7", "2026-12-02T10:00:00Z", "c2ln", &trace())
        .expect_err("refused");
    match err {
        ApiError::Unauthorized { status, code, .. } => {
            assert_eq!(status, 401);
            assert_eq!(code.as_deref(), Some("unauthorized"));
        }
        other => panic!("expected Unauthorized, got {other:?}"),
    }
}

#[test]
fn challenge_message_matches_what_the_server_verifies() {
    let message = challenge_message("7", "2026-12-02T10:00:00Z");
    assert_eq!(message.as_bytes(), b"7\n2026-12-02T10:00:00Z");
}
