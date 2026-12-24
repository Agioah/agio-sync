//! `POST /v1/exports/history` against a local stub server: request shape, batch limit, response mapping.

mod common;

use agio_sync_core::api::{ApiError, PricebookClient, HISTORY_BATCH_LIMIT};
use agio_sync_core::config::SecretToken;
use agio_sync_core::logging::TraceContext;
use common::{spawn_stub, Canned};

const HISTORY_BODY: &str = r#"{"schema":"agio_vault.history","schema_version":1,
  "series":{"region":"us","ruleset":"normal","faction":"horde","external_key":"blizzard:2:114"},
  "as_of_date":"2026-12-02","points":{"2589":"1,2,3,4|5,2,3,4"},"missing":[10000]}"#;

fn client(base: String) -> PricebookClient {
    PricebookClient::new(base, SecretToken::new("agd.test.token").expect("token")).expect("client")
}

#[test]
fn history_post_sends_house_and_ids_with_bearer_and_traceparent() {
    let (base, rx) = spawn_stub(vec![Canned {
        status: 200,
        body: HISTORY_BODY,
    }]);
    let out = client(base)
        .post_history(
            "us",
            "normal",
            "horde",
            &[2589, 10000],
            &TraceContext::new(),
        )
        .expect("history");
    assert_eq!(
        out.points.get("2589").map(String::as_str),
        Some("1,2,3,4|5,2,3,4")
    );
    assert_eq!(out.missing, vec![10000]);
    assert_eq!(out.series.external_key, "blizzard:2:114");
    assert_eq!(out.as_of_date.as_deref(), Some("2026-12-02"));

    let seen = rx.recv().expect("captured");
    assert_eq!(seen.request_line, "POST /v1/exports/history HTTP/1.1");
    let body: serde_json::Value = serde_json::from_str(&seen.body).expect("json");
    assert_eq!(body["region"], "us");
    assert_eq!(body["item_ids"], serde_json::json!([2589, 10000]));
    assert_eq!(seen.header("authorization"), Some("Bearer agd.test.token"));
    assert!(seen.header("traceparent").is_some());
    assert!(
        seen.header("if-none-match").is_none(),
        "history is never conditional"
    );
}

#[test]
fn more_than_the_batch_limit_is_refused_before_any_request() {
    let (base, _rx) = spawn_stub(vec![]);
    let ids: Vec<u64> = (1..=(HISTORY_BATCH_LIMIT as u64 + 1)).collect();
    let err = client(base)
        .post_history("us", "normal", "horde", &ids, &TraceContext::new())
        .expect_err("too many");
    assert!(matches!(err, ApiError::InvalidResponse(_)));
}

#[test]
fn an_empty_list_is_refused_before_any_request() {
    let (base, _rx) = spawn_stub(vec![]);
    let err = client(base)
        .post_history("us", "normal", "horde", &[], &TraceContext::new())
        .expect_err("empty");
    assert!(matches!(err, ApiError::InvalidResponse(_)));
}

#[test]
fn unauthorized_is_reported_for_the_caller_to_refresh() {
    let (base, _rx) = spawn_stub(vec![Canned {
        status: 401,
        body: r#"{"error":{"code":"unauthorized","message":"Unauthorized."}}"#,
    }]);
    let err = client(base)
        .post_history("us", "normal", "horde", &[1], &TraceContext::new())
        .expect_err("401");
    assert!(matches!(err, ApiError::Unauthorized { .. }));
}
