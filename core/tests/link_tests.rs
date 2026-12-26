//! Link routes against a local stub server: request shape, the bearer token, `traceparent`, every state, the refusals
//! and an offline Vault. The token used here is a synthetic value, and no test prints it.

mod common;

use agio_sync_core::api::ApiError;
use agio_sync_core::config::SecretToken;
use agio_sync_core::link::{LinkClient, LinkState};
use agio_sync_core::logging::TraceContext;
use common::{spawn_stub, Canned};
use std::net::TcpListener;

const TOKEN: &str = "agd.synthetic-token";

fn client(base: String) -> LinkClient {
    LinkClient::new(base, SecretToken::new(TOKEN).expect("token")).expect("client")
}

fn trace() -> TraceContext {
    TraceContext::new()
}

#[test]
fn start_posts_with_the_bearer_token_and_reads_the_code_and_the_poll_interval() {
    let (base, rx) = spawn_stub(vec![Canned {
        status: 200,
        body: r#"{"code":"ABCD-2345","url":"https://example.test/account?link=ABCD-2345","expires_in":600,"poll_seconds":3}"#,
    }]);
    let start = client(base).start(&trace()).expect("starts");
    assert_eq!(start.code, "ABCD-2345");
    assert_eq!(start.expires_in, 600);
    assert_eq!(start.poll_seconds, 3);

    let seen = rx.recv().expect("captured");
    assert_eq!(seen.request_line, "POST /v1/link/start HTTP/1.1");
    assert_eq!(
        seen.header("authorization"),
        Some("Bearer agd.synthetic-token")
    );
    let traceparent = seen.header("traceparent").expect("traceparent sent");
    assert!(traceparent.starts_with("00-") && traceparent.ends_with("-01"));
}

#[test]
fn a_pending_code_reads_as_waiting_with_the_access_of_the_device() {
    let (base, rx) = spawn_stub(vec![Canned {
        status: 200,
        body: r#"{"state":"pending","access":{"plan":"free","kind":"guest","fetches_limit":2,"fetches_left":1,"period_seconds":86400}}"#,
    }]);
    let status = client(base).status(&trace()).expect("status");
    assert_eq!(status.state, LinkState::Pending);
    assert_eq!(status.access.expect("access").kind, "guest");

    let seen = rx.recv().expect("captured");
    assert_eq!(seen.request_line, "GET /v1/link/status HTTP/1.1");
    assert_eq!(
        seen.header("authorization"),
        Some("Bearer agd.synthetic-token")
    );
    assert!(seen.header("traceparent").is_some());
}

#[test]
fn a_confirmed_link_reads_as_linked_with_the_account_limits() {
    let (base, _rx) = spawn_stub(vec![Canned {
        status: 200,
        body: r#"{"state":"linked","access":{"plan":"free","kind":"account","fetches_limit":2,"fetches_left":2,"period_seconds":3600,"last_fetch_at":null,"next_fetch_at":null}}"#,
    }]);
    let status = client(base).status(&trace()).expect("status");
    assert_eq!(status.state, LinkState::Linked);
    let access = status.access.expect("access");
    assert_eq!(access.kind, "account");
    assert_eq!(access.fetches_limit, Some(2));
}

#[test]
fn an_expired_code_reads_as_expired() {
    let (base, _rx) = spawn_stub(vec![Canned {
        status: 200,
        body: r#"{"state":"expired","access":null}"#,
    }]);
    let status = client(base).status(&trace()).expect("status");
    assert_eq!(status.state, LinkState::Expired);
    assert!(status.access.is_none());
}

#[test]
fn a_state_the_app_does_not_know_is_an_invalid_answer() {
    let (base, _rx) = spawn_stub(vec![Canned {
        status: 200,
        body: r#"{"state":"maybe"}"#,
    }]);
    let err = client(base).status(&trace()).expect_err("refused");
    assert!(matches!(err, ApiError::InvalidResponse(_)), "{err:?}");
}

#[test]
fn a_start_without_a_code_is_an_invalid_answer() {
    let (base, _rx) = spawn_stub(vec![Canned {
        status: 200,
        body: r#"{"code":" ","expires_in":600,"poll_seconds":3}"#,
    }]);
    let err = client(base).start(&trace()).expect_err("refused");
    assert!(matches!(err, ApiError::InvalidResponse(_)), "{err:?}");
}

#[test]
fn a_device_that_has_a_key_is_refused_with_its_code() {
    let (base, _rx) = spawn_stub(vec![Canned {
        status: 409,
        body: r#"{"error":"has_key"}"#,
    }]);
    let err = client(base).start(&trace()).expect_err("refused");
    assert_eq!(err.status_code(), Some(409));
    assert_eq!(err.error_code(), Some("has_key"));
}

#[test]
fn a_too_many_devices_refusal_keeps_the_code_the_vault_names() {
    let (base, _rx) = spawn_stub(vec![Canned {
        status: 403,
        body: r#"{"error":"max_devices_reached"}"#,
    }]);
    let err = client(base).start(&trace()).expect_err("refused");
    assert_eq!(err.status_code(), Some(403));
    assert_eq!(err.error_code(), Some("max_devices_reached"));
}

#[test]
fn a_rate_limited_start_keeps_the_code_too() {
    let (base, _rx) = spawn_stub(vec![Canned {
        status: 429,
        body: r#"{"error":"rate_limited"}"#,
    }]);
    let err = client(base).start(&trace()).expect_err("refused");
    assert_eq!(err.error_code(), Some("rate_limited"));
}

#[test]
fn an_offline_vault_is_a_transport_error_without_the_token() {
    let closed = TcpListener::bind("127.0.0.1:0")
        .expect("bind")
        .local_addr()
        .expect("addr");
    let err = client(format!("http://{closed}"))
        .status(&trace())
        .expect_err("offline");
    assert!(matches!(err, ApiError::Transport(_)), "{err:?}");
    assert!(!err.to_string().contains("synthetic-token"));
}

#[test]
fn unlink_posts_with_the_bearer_token_and_accepts_ok() {
    let (base, rx) = spawn_stub(vec![Canned {
        status: 200,
        body: r#"{"ok":true}"#,
    }]);
    client(base).unlink(&trace()).expect("unlinks");

    let seen = rx.recv().expect("captured");
    assert_eq!(seen.request_line, "POST /v1/link/unlink HTTP/1.1");
    assert_eq!(
        seen.header("authorization"),
        Some("Bearer agd.synthetic-token")
    );
    assert!(seen.header("traceparent").is_some());
}

#[test]
fn a_revoked_device_cannot_unlink() {
    let (base, _rx) = spawn_stub(vec![Canned {
        status: 403,
        body: r#"{"error":"device_revoked"}"#,
    }]);
    let err = client(base).unlink(&trace()).expect_err("refused");
    assert_eq!(err.error_code(), Some("device_revoked"));
}

#[test]
fn a_token_the_vault_does_not_know_is_unauthorized() {
    let (base, _rx) = spawn_stub(vec![Canned {
        status: 401,
        body: r#"{"error":{"code":"unauthorized","message":"Unauthorized."}}"#,
    }]);
    let err = client(base).status(&trace()).expect_err("refused");
    assert!(
        matches!(err, ApiError::Unauthorized { status: 401, .. }),
        "{err:?}"
    );
}
