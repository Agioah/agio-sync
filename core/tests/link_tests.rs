//! Link routes against a local stub server: request shape, the bearer token, `traceparent`, every state, the refusals
//! and an offline Vault. The token used here is a synthetic value, and no test prints it.

mod common;

use agio_sync_core::api::ApiError;
use agio_sync_core::config::SecretToken;
use agio_sync_core::link::{LinkClient, LinkState, UnlinkOutcome};
use agio_sync_core::logging::TraceContext;
use common::{spawn_raw_stub, spawn_stub, Canned};

const TOKEN: &str = "agd.synthetic-token";
const MACHINE_ID: &str = "machine-synthetic-1";

fn client(base: String) -> LinkClient {
    LinkClient::new(base, SecretToken::new(TOKEN).expect("token"), MACHINE_ID).expect("client")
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
    assert_eq!(seen.header("x-machine-id"), Some(MACHINE_ID));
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
    assert_eq!(seen.header("x-machine-id"), Some(MACHINE_ID));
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
    // Port 1 is outside the ephemeral range, so a stub of a parallel test can never take it.
    let err = client("http://127.0.0.1:1".to_owned())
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
    assert_eq!(seen.header("x-machine-id"), Some(MACHINE_ID));
    assert!(seen.header("traceparent").is_some());
}

#[test]
fn a_device_the_vault_removed_is_already_removed_on_unlink() {
    let (base, _rx) = spawn_stub(vec![Canned {
        status: 403,
        body: r#"{"error":"device_revoked"}"#,
    }]);
    let outcome = client(base)
        .unlink(&trace())
        .expect("the PC is not linked any more");
    assert_eq!(outcome, UnlinkOutcome::AlreadyRemoved);
}

#[test]
fn a_token_the_vault_no_longer_knows_is_already_removed_on_unlink() {
    let (base, _rx) = spawn_stub(vec![Canned {
        status: 401,
        body: r#"{"error":{"code":"unauthorized","message":"Unauthorized."}}"#,
    }]);
    let outcome = client(base)
        .unlink(&trace())
        .expect("the PC is not linked any more");
    assert_eq!(outcome, UnlinkOutcome::AlreadyRemoved);
}

#[test]
fn a_403_that_is_not_a_revocation_stays_an_error_on_unlink() {
    let (base, _rx) = spawn_stub(vec![Canned {
        status: 403,
        body: r#"{"error":"forbidden_something"}"#,
    }]);
    let err = client(base).unlink(&trace()).expect_err("still an error");
    assert_eq!(err.status_code(), Some(403));
}

#[test]
fn a_removed_device_is_named_by_its_status_answer() {
    let (base, _rx) = spawn_stub(vec![Canned {
        status: 403,
        body: r#"{"error":"device_revoked"}"#,
    }]);
    let err = client(base).status(&trace()).expect_err("refused");
    assert_eq!(err.error_code(), Some("device_revoked"));
}

#[test]
fn a_status_of_max_devices_reached_is_read_as_such() {
    let (base, _rx) = spawn_stub(vec![Canned {
        status: 200,
        body: r#"{"state":"max_devices_reached"}"#,
    }]);
    let status = client(base).status(&trace()).expect("status");
    assert_eq!(status.state, LinkState::MaxDevicesReached);
}

#[test]
fn a_state_this_build_does_not_know_reads_as_unknown_not_as_an_error() {
    let (base, _rx) = spawn_stub(vec![Canned {
        status: 200,
        body: r#"{"state":"something_new"}"#,
    }]);
    let status = client(base).status(&trace()).expect("status still reads");
    assert_eq!(status.state, LinkState::Unknown);
}

#[test]
fn a_redirect_to_another_host_is_not_followed_and_no_token_is_sent_there() {
    use common::RawCanned;
    use std::time::Duration;
    // The second stub is the other host: nothing may reach it.
    let (other, other_rx) = spawn_stub(vec![Canned {
        status: 200,
        body: r#"{"state":"pending"}"#,
    }]);
    let other_port = other.rsplit(':').next().expect("port").to_owned();
    let (base, _rx) = spawn_raw_stub(vec![RawCanned {
        head: format!(
            "HTTP/1.1 302 Found\r\nLocation: http://localhost:{other_port}/v1/link/status\r\n"
        ),
        body: Vec::new(),
    }]);
    let err = client(base)
        .status(&trace())
        .expect_err("the redirect is refused");
    assert!(matches!(err, ApiError::Transport(_)), "{err:?}");
    assert!(!err.to_string().contains("synthetic-token"));
    assert!(
        other_rx.recv_timeout(Duration::from_millis(300)).is_err(),
        "the other host got a request"
    );
}

#[test]
fn a_redirect_on_the_same_address_is_followed() {
    use common::RawCanned;
    let (base, rx) = spawn_raw_stub(vec![
        RawCanned {
            head: "HTTP/1.1 302 Found\r\nLocation: /v1/link/status\r\n".to_owned(),
            body: Vec::new(),
        },
        RawCanned {
            head: "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\n".to_owned(),
            body: br#"{"state":"pending"}"#.to_vec(),
        },
    ]);
    let status = client(base).status(&trace()).expect("followed");
    assert_eq!(status.state, LinkState::Pending);
    let first = rx.recv().expect("first request");
    let second = rx.recv().expect("second request");
    assert_eq!(second.request_line, "GET /v1/link/status HTTP/1.1");
    assert_eq!(
        first.header("authorization"),
        second.header("authorization")
    );
}

#[test]
fn an_oversized_status_answer_is_refused() {
    let body = format!(r#"{{"state":"pending","pad":"{}"}}"#, "x".repeat(1_100_000));
    let (base, _rx) = spawn_raw_stub(vec![common::RawCanned {
        head: "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\n".to_owned(),
        body: body.into_bytes(),
    }]);
    let err = client(base).status(&trace()).expect_err("too large");
    assert!(matches!(err, ApiError::TooLarge { .. }), "{err:?}");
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

#[test]
fn a_new_install_registers_as_a_guest_and_the_link_start_uses_the_token_it_got() {
    let (base, rx) = spawn_stub(vec![
        Canned {
            status: 200,
            body: r#"{"token":"agd.registered-token","device_id":"dev-1","license_id":"lic-1","access":{"plan":"free","kind":"guest","fetches_limit":2,"fetches_left":2}}"#,
        },
        Canned {
            status: 200,
            body: r#"{"code":"ABCD-2345","url":"https://example.test/account?link=ABCD-2345","expires_in":600,"poll_seconds":3}"#,
        },
    ]);
    let bridge = agio_sync_core::bridge::BridgeClient::new(base.clone()).expect("client");
    let registered = bridge
        .register_guest_traced("machine-1", Some("agio-sync"), None, &trace())
        .expect("registers");
    assert_eq!(registered.token, "agd.registered-token");
    let secret = SecretToken::new(registered.token.clone()).expect("token");
    let start = LinkClient::new(base, secret, "machine-1")
        .expect("client")
        .start(&trace())
        .expect("starts");
    assert_eq!(start.code, "ABCD-2345");

    let register_seen = rx.recv().expect("registration captured");
    assert_eq!(register_seen.request_line, "POST /v1/register HTTP/1.1");
    let start_seen = rx.recv().expect("start captured");
    assert_eq!(start_seen.request_line, "POST /v1/link/start HTTP/1.1");
    assert_eq!(
        start_seen.header("authorization"),
        Some("Bearer agd.registered-token")
    );
    assert_eq!(start_seen.header("x-machine-id"), Some("machine-1"));
}

#[test]
fn link_client_rejects_blank_machine_id() {
    let err = LinkClient::new(
        "https://example.test",
        SecretToken::new(TOKEN).expect("token"),
        "   ",
    )
    .err()
    .expect("blank machine id must fail");
    assert!(matches!(err, ApiError::Local(_)), "{err:?}");
}
