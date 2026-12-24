//! `GET /v1/exports/extras` against a local stub server: 200 (gzip & plain), 304, 404, 401, schema check.

use agio_sync_core::api::{ApiError, ExtrasFetch, PricebookClient};
use agio_sync_core::config::SecretToken;
use agio_sync_core::logging::TraceContext;
use std::io::{Read, Write};
use std::net::TcpListener;
use std::sync::mpsc::{self, Receiver};
use std::thread;

struct CapturedRequest {
    request_line: String,
    headers: Vec<(String, String)>,
}

impl CapturedRequest {
    fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(k, _)| k == name)
            .map(|(_, v)| v.as_str())
    }
}

struct StubResponse {
    status_line: &'static str,
    headers: Vec<(&'static str, &'static str)>,
    body: &'static [u8],
}

fn spawn_extras_stub(responses: Vec<StubResponse>) -> (String, Receiver<CapturedRequest>) {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind stub");
    let addr = listener.local_addr().expect("addr");
    let (tx, rx) = mpsc::channel();
    thread::spawn(move || {
        for resp in responses {
            let Ok((mut stream, _)) = listener.accept() else {
                return;
            };
            let mut buf = Vec::new();
            let mut chunk = [0u8; 1024];
            let header_end = loop {
                let n = stream.read(&mut chunk).expect("read");
                if n == 0 {
                    break buf.len();
                }
                buf.extend_from_slice(&chunk[..n]);
                if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                    break pos + 4;
                }
            };
            let head = String::from_utf8_lossy(&buf[..header_end]).into_owned();
            let mut lines = head.split("\r\n");
            let request_line = lines.next().unwrap_or_default().to_owned();
            let headers = lines
                .filter(|l| !l.is_empty())
                .filter_map(|l| {
                    l.split_once(':')
                        .map(|(k, v)| (k.trim().to_ascii_lowercase(), v.trim().to_owned()))
                })
                .collect();
            let _ = tx.send(CapturedRequest {
                request_line,
                headers,
            });

            let mut raw = format!(
                "HTTP/1.1 {}\r\nContent-Length: {}\r\nConnection: close\r\n",
                resp.status_line,
                resp.body.len()
            );
            for (k, v) in &resp.headers {
                raw.push_str(&format!("{k}: {v}\r\n"));
            }
            raw.push_str("\r\n");
            stream.write_all(raw.as_bytes()).expect("write head");
            stream.write_all(resp.body).expect("write body");
            stream.flush().expect("flush");
        }
    });
    (format!("http://{addr}"), rx)
}

fn client(base: String) -> PricebookClient {
    PricebookClient::new(base, SecretToken::new("agd.extras.token").expect("token"))
        .expect("client")
}

// Gzip-compressed {"schema":"agio_vault.extras","schema_version":1,"updated_at":"2026-12-03T19:00:00Z","datasets":{"bis_leveling":{"version":1,"updated_at":"2026-12-03T19:00:00Z","item_ids":[123,456]}}}
const GZIP_EXTRAS_BODY: &[u8] = &[
    31, 139, 8, 0, 0, 0, 0, 0, 2, 3, 149, 140, 81, 10, 194, 48, 16, 68, 239, 178, 223, 169, 36,
    169, 22, 204, 57, 252, 178, 72, 88, 205, 82, 23, 210, 86, 186, 219, 34, 148, 220, 221, 8, 94,
    64, 152, 159, 97, 230, 189, 29, 228, 241, 164, 17, 33, 0, 14, 60, 199, 13, 215, 172, 7, 122,
    235, 130, 2, 230, 55, 198, 141, 22, 225, 121, 130, 224, 12, 172, 175, 132, 74, 41, 162, 86,
    198, 91, 223, 53, 206, 55, 182, 189, 184, 115, 176, 182, 230, 90, 177, 250, 64, 33, 21, 8, 59,
    220, 89, 98, 166, 141, 50, 79, 195, 183, 255, 235, 98, 165, 49, 114, 170, 174, 222, 249, 214,
    28, 79, 221, 173, 148, 242, 1, 23, 68, 245, 73, 184, 0, 0, 0,
];

#[test]
fn get_extras_decodes_gzip_200_and_sends_auth_and_traceparent() {
    let (base, rx) = spawn_extras_stub(vec![StubResponse {
        status_line: "200 OK",
        headers: vec![
            ("Content-Type", "application/json"),
            ("Content-Encoding", "gzip"),
            ("ETag", r#"W/"ex-gz-1""#),
        ],
        body: GZIP_EXTRAS_BODY,
    }]);

    let fetch = client(base)
        .get_extras(None, &TraceContext::new())
        .expect("get_extras 200");
    match fetch {
        ExtrasFetch::Modified { parsed, etag, .. } => {
            assert_eq!(etag.as_deref(), Some(r#"W/"ex-gz-1""#));
            assert_eq!(parsed.schema, "agio_vault.extras");
            assert_eq!(parsed.schema_version, 1);
            assert_eq!(parsed.updated_at.as_deref(), Some("2026-12-03T19:00:00Z"));
            let bis = parsed.datasets.get("bis_leveling").expect("bis_leveling");
            assert_eq!(bis.version, 1);
            assert_eq!(bis.item_ids.as_deref(), Some(&[123, 456][..]));
        }
        other => panic!("expected Modified, got {other:?}"),
    }

    let seen = rx.recv().expect("captured");
    assert_eq!(seen.request_line, "GET /v1/exports/extras HTTP/1.1");
    assert_eq!(
        seen.header("authorization"),
        Some("Bearer agd.extras.token")
    );
    assert_eq!(seen.header("accept-encoding"), Some("gzip"));
    assert!(seen.header("traceparent").is_some());
    assert!(seen.header("if-none-match").is_none());
}

#[test]
fn get_extras_sends_if_none_match_and_handles_304() {
    let (base, rx) = spawn_extras_stub(vec![StubResponse {
        status_line: "304 Not Modified",
        headers: vec![("ETag", r#"W/"ex-1""#)],
        body: b"",
    }]);

    let fetch = client(base)
        .get_extras(Some(r#"W/"ex-1""#), &TraceContext::new())
        .expect("get_extras 304");
    assert!(matches!(
        fetch,
        ExtrasFetch::NotModified { etag: Some(ref e) } if e == r#"W/"ex-1""#
    ));

    let seen = rx.recv().expect("captured");
    assert_eq!(seen.header("if-none-match"), Some(r#"W/"ex-1""#));
}

#[test]
fn get_extras_returns_not_available_on_404() {
    let (base, _rx) = spawn_extras_stub(vec![StubResponse {
        status_line: "404 Not Found",
        headers: vec![("Content-Type", "application/json")],
        body: br#"{"error":{"code":"not_found","message":"Not found"}}"#,
    }]);

    let fetch = client(base)
        .get_extras(None, &TraceContext::new())
        .expect("404 is tolerated");
    assert!(matches!(fetch, ExtrasFetch::NotAvailable));
}

#[test]
fn get_extras_maps_401_and_rejects_unknown_schema_version() {
    let (base, _rx) = spawn_extras_stub(vec![
        StubResponse {
            status_line: "401 Unauthorized",
            headers: vec![("Content-Type", "application/json")],
            body: br#"{"error":{"code":"unauthorized","message":"Unauthorized."}}"#,
        },
        StubResponse {
            status_line: "200 OK",
            headers: vec![("Content-Type", "application/json")],
            body: br#"{"schema":"agio_vault.extras","schema_version":99,"updated_at":null,"datasets":{}}"#,
        },
    ]);

    let c = client(base);
    let err_401 = c
        .get_extras(None, &TraceContext::new())
        .expect_err("401 must error");
    assert!(matches!(
        err_401,
        ApiError::Unauthorized { status: 401, .. }
    ));

    let err_schema = c
        .get_extras(None, &TraceContext::new())
        .expect_err("schema 99 must fail");
    assert!(matches!(
        err_schema,
        ApiError::InvalidResponse(ref msg) if msg.contains("schema_version 99")
    ));
}
