//! Bridge requests against a local stub server: the version and channel headers, the parsed app release, the W3C
//! `traceparent` of every request, and the sha256 check of the pricebook downloads. Only fake values are used.

mod common;

use agio_sync_core::bridge::{sha256_hex, BridgeClient};
use agio_sync_core::download_choice::HouseChoice;
use agio_sync_core::logging::{Logger, TraceContext};
use agio_sync_core::writer::{load_etag_state, ADDON_LUA_FORMAT};
use common::{spawn_stub, Canned, Captured};
use std::fs;
use std::io::{self, Write};
use std::path::PathBuf;
use std::sync::mpsc::Receiver;
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

const MANIFEST_WITH_APP: &str = r#"{"schema":"agio_vault.manifest","schema_version":1,"updated_at":"2026-12-11T10:00:00Z","files":[],"app":{"version":"0.12.2","notes":"Notes","pub_date":"2026-12-11T10:00:00Z"}}"#;

const PRICEBOOK_NAME: &str = "pricebook_us_normal_horde_blizzard_2_114.lua";
const PRICEBOOK_BODY: &str = "-- synthetic pricebook\nreturn {}\n";

#[derive(Clone)]
struct SharedBuffer(Arc<Mutex<Vec<u8>>>);

impl Write for SharedBuffer {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.0
            .lock()
            .map_err(|_| io::Error::other("mutex poisoned"))?
            .extend_from_slice(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

fn temp_test_dir(label: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("clock")
        .as_nanos();
    let dir = std::env::temp_dir().join(format!(
        "agio_sync_core_bridge_{label}_{}_{nanos}",
        std::process::id()
    ));
    let _ = fs::remove_dir_all(&dir);
    dir
}

/// A manifest with one pricebook entry whose sha256 is `sha`. The body is leaked to get the `'static` the stub needs.
fn manifest_with_pricebook(sha: &str) -> &'static str {
    Box::leak(
        format!(
            r#"{{"schema":"agio_vault.manifest","schema_version":1,"updated_at":"2026-12-11T10:00:00Z","files":[{{"name":"{PRICEBOOK_NAME}","sha256":"{sha}","size":{}}}]}}"#,
            PRICEBOOK_BODY.len()
        )
        .into_boxed_str(),
    )
}

/// Asserts that `value` is a W3C `traceparent` (`00-<32 hex>-<16 hex>-01`, lower case, not all zeros).
fn assert_w3c_traceparent(value: &str) {
    let parts: Vec<&str> = value.split('-').collect();
    assert_eq!(parts.len(), 4, "{value}");
    assert_eq!(parts[0], "00");
    assert_eq!(parts[1].len(), 32);
    assert_eq!(parts[2].len(), 16);
    assert_eq!(parts[3], "01");
    for part in &parts[1..3] {
        assert!(part
            .chars()
            .all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase()));
        assert!(part.chars().any(|c| c != '0'), "all-zero id in {value}");
    }
}

fn next_request(rx: &Receiver<Captured>) -> Captured {
    rx.recv().expect("captured request")
}

#[test]
fn manifest_request_sends_version_and_channel_headers() {
    let (base, rx) = spawn_stub(vec![Canned {
        status: 200,
        body: MANIFEST_WITH_APP,
    }]);
    let client = BridgeClient::new(base)
        .expect("client")
        .with_app_version("0.12.1")
        .with_channel("dev");
    let manifest = client
        .fetch_manifest("tok", "machine-01")
        .expect("manifest");

    let seen = rx.recv().expect("captured");
    assert_eq!(seen.request_line, "GET /v1/manifest HTTP/1.1");
    assert_eq!(seen.header("x-agio-sync-version"), Some("0.12.1"));
    assert_eq!(seen.header("x-agio-sync-channel"), Some("dev"));
    assert_eq!(
        manifest.app.map(|app| app.version),
        Some("0.12.2".to_owned())
    );
}

#[test]
fn manifest_request_without_app_info_sends_no_version_headers() {
    let (base, rx) = spawn_stub(vec![Canned {
        status: 200,
        body: r#"{"schema":"agio_vault.manifest","schema_version":1,"updated_at":"x","files":[]}"#,
    }]);
    let client = BridgeClient::new(base).expect("client");
    let manifest = client
        .fetch_manifest("tok", "machine-01")
        .expect("manifest");

    let seen = rx.recv().expect("captured");
    assert!(seen.header("x-agio-sync-version").is_none());
    assert!(seen.header("x-agio-sync-channel").is_none());
    assert_eq!(manifest.app, None);
}

#[test]
fn a_traced_manifest_request_sends_the_given_traceparent() {
    let (base, rx) = spawn_stub(vec![Canned {
        status: 200,
        body: MANIFEST_WITH_APP,
    }]);
    let client = BridgeClient::new(base).expect("client");
    let trace = TraceContext {
        trace_id: "4bf92f3577b34da6a3ce929d0e0e4736".to_owned(),
        span_id: "00f067aa0ba902b7".to_owned(),
    };
    client
        .fetch_manifest_traced("synthetic-token", "synthetic-machine", &trace)
        .expect("manifest");

    let seen = next_request(&rx);
    assert_eq!(
        seen.header("traceparent"),
        Some("00-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7-01")
    );
}

#[test]
fn an_untraced_request_still_sends_a_fresh_w3c_traceparent() {
    let (base, rx) = spawn_stub(vec![Canned {
        status: 200,
        body: MANIFEST_WITH_APP,
    }]);
    let client = BridgeClient::new(base).expect("client");
    client
        .fetch_manifest("synthetic-token", "synthetic-machine")
        .expect("manifest");

    let seen = next_request(&rx);
    assert_w3c_traceparent(seen.header("traceparent").expect("traceparent header"));
}

#[test]
fn register_request_carries_a_traceparent() {
    let (base, rx) = spawn_stub(vec![Canned {
        status: 200,
        body: r#"{"token":"synthetic-new","device_id":"dev-1","license_id":"lic-1"}"#,
    }]);
    let client = BridgeClient::new(base).expect("client");
    client
        .register_license("AG-1234", "synthetic-machine", Some("agio-sync"), None)
        .expect("register");

    let seen = next_request(&rx);
    assert_eq!(seen.request_line, "POST /v1/register HTTP/1.1");
    assert_w3c_traceparent(seen.header("traceparent").expect("traceparent header"));
}

#[test]
fn a_sync_pass_sends_every_request_within_its_trace() {
    let (base, rx) = spawn_stub(vec![
        Canned {
            status: 200,
            body: manifest_with_pricebook(&sha256_hex(PRICEBOOK_BODY.as_bytes())),
        },
        Canned {
            status: 200,
            body: PRICEBOOK_BODY,
        },
    ]);
    let out_dir = temp_test_dir("trace");
    let client = BridgeClient::new(base).expect("client");
    let trace = TraceContext {
        trace_id: "0af7651916cd43dd8448eb211c80319c".to_owned(),
        span_id: "b7ad6b7169203331".to_owned(),
    };
    client
        .sync_target_to_dir_traced(
            "synthetic-token",
            "synthetic-machine",
            &out_dir,
            "us",
            "normal",
            "horde",
            HouseChoice::ALL,
            &trace,
        )
        .expect("pass");

    let manifest_request = next_request(&rx);
    let download_request = next_request(&rx);
    assert_eq!(manifest_request.request_line, "GET /v1/manifest HTTP/1.1");
    assert!(download_request
        .request_line
        .starts_with("GET /v1/download/"));
    for seen in [&manifest_request, &download_request] {
        let header = seen.header("traceparent").expect("traceparent header");
        assert_w3c_traceparent(header);
        assert!(
            header.starts_with("00-0af7651916cd43dd8448eb211c80319c-"),
            "request left the pass trace: {header}"
        );
    }
    let _ = fs::remove_dir_all(&out_dir);
}

#[test]
fn a_pricebook_download_whose_sha256_matches_the_manifest_is_written() {
    let (base, _rx) = spawn_stub(vec![
        Canned {
            status: 200,
            body: manifest_with_pricebook(&sha256_hex(PRICEBOOK_BODY.as_bytes())),
        },
        Canned {
            status: 200,
            body: PRICEBOOK_BODY,
        },
    ]);
    let out_dir = temp_test_dir("sha_match");
    let client = BridgeClient::new(base).expect("client");
    let report = client
        .sync_target_to_dir(
            "synthetic-token",
            "synthetic-machine",
            &out_dir,
            "us",
            "normal",
            "horde",
            HouseChoice::ALL,
        )
        .expect("pass");

    assert_eq!(report.pricebook_downloaded, 1);
    assert_eq!(
        fs::read_to_string(out_dir.join(PRICEBOOK_NAME)).expect("written file"),
        PRICEBOOK_BODY
    );
    let _ = fs::remove_dir_all(&out_dir);
}

#[test]
fn a_pricebook_download_whose_sha256_does_not_match_is_not_written() {
    let (base, _rx) = spawn_stub(vec![
        Canned {
            status: 200,
            body: manifest_with_pricebook(&sha256_hex(b"synthetic-expected")),
        },
        Canned {
            status: 200,
            body: PRICEBOOK_BODY,
        },
    ]);
    let out_dir = temp_test_dir("sha_mismatch");
    let buf = Arc::new(Mutex::new(Vec::new()));
    let client = BridgeClient::new(base)
        .expect("client")
        .with_logger(Logger::with_writer(Box::new(SharedBuffer(Arc::clone(
            &buf,
        )))));

    let result = client.sync_target_to_dir(
        "synthetic-token",
        "synthetic-machine",
        &out_dir,
        "us",
        "normal",
        "horde",
        HouseChoice::ALL,
    );
    assert!(result.is_err(), "a checksum mismatch must fail the pass");
    assert!(
        !out_dir.join(PRICEBOOK_NAME).exists(),
        "the mismatched file was written"
    );
    assert!(!out_dir.join("pricebook_active.lua").exists());
    let leftovers: Vec<String> = fs::read_dir(&out_dir)
        .map(|dir| {
            dir.filter_map(Result::ok)
                .map(|entry| entry.file_name().to_string_lossy().into_owned())
                .collect()
        })
        .unwrap_or_default();
    assert!(leftovers.is_empty(), "unexpected files: {leftovers:?}");

    let logs = String::from_utf8(buf.lock().expect("logs").clone()).expect("utf8");
    assert!(logs.contains(r#""level":"warn""#), "{logs}");
    assert!(logs.contains(r#""message":"checksum_mismatch""#), "{logs}");
    assert!(
        logs.contains(&format!(r#""file":"{PRICEBOOK_NAME}""#)),
        "{logs}"
    );
    assert!(logs.contains(r#""reason":"#), "{logs}");
    let _ = fs::remove_dir_all(&out_dir);
}

#[test]
fn a_stale_addon_format_fetches_the_active_copy_once_and_then_stores_the_format() {
    let out_dir = temp_test_dir("format_refresh");
    fs::create_dir_all(&out_dir).expect("output dir");
    // The copies on disk hold the Vault's bytes of an older format, and the manifest has the same checksum.
    fs::write(out_dir.join(PRICEBOOK_NAME), PRICEBOOK_BODY).expect("copy");
    fs::write(out_dir.join("pricebook_active.lua"), PRICEBOOK_BODY).expect("active");
    fs::write(
        out_dir.join(".etag-state.json"),
        r#"{"version":1,"series":{}}"#,
    )
    .expect("state without addon_format");
    let sha = sha256_hex(PRICEBOOK_BODY.as_bytes());

    // Pass one: the stored format is 1, so the copy is fetched again although its checksum matches.
    let (base, _rx) = spawn_stub(vec![
        Canned {
            status: 200,
            body: manifest_with_pricebook(&sha),
        },
        Canned {
            status: 200,
            body: PRICEBOOK_BODY,
        },
    ]);
    let first = BridgeClient::new(base)
        .expect("client")
        .sync_target_to_dir(
            "synthetic-token",
            "synthetic-machine",
            &out_dir,
            "us",
            "normal",
            "horde",
            HouseChoice::ALL,
        )
        .expect("first pass");
    assert_eq!(
        first.pricebook_downloaded, 1,
        "refreshed although the checksum matched"
    );
    assert_eq!(
        load_etag_state(&out_dir).expect("state").addon_format,
        ADDON_LUA_FORMAT
    );

    // Pass two: the format is current, so the matching checksum is enough and nothing is fetched.
    let (base, _rx) = spawn_stub(vec![Canned {
        status: 200,
        body: manifest_with_pricebook(&sha),
    }]);
    let second = BridgeClient::new(base)
        .expect("client")
        .sync_target_to_dir(
            "synthetic-token",
            "synthetic-machine",
            &out_dir,
            "us",
            "normal",
            "horde",
            HouseChoice::ALL,
        )
        .expect("second pass");
    assert_eq!(second.pricebook_downloaded, 0);
    let _ = fs::remove_dir_all(&out_dir);
}
