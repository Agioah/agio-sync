use agio_sync_core::api::{ApiError, PricebookClient};
use agio_sync_core::config::{Cli, ResolvedConfig, SecretToken};
use agio_sync_core::history_bundle::{history_bundle_file_name, parse_bundle};
use agio_sync_core::logging::{Logger, TraceContext};
use agio_sync_core::sync::{execute_command, sync_history_for_day, StopSignal, SyncError};
use agio_sync_core::writer::{
    houses_file_name, load_etag_state, write_house_cache, ETAG_STATE_FILENAME, EXTRAS_FILENAME,
    EXTRAS_STUB_MARKER, HOUSES_FILENAME,
};
use clap::Parser;
use serde_json::Value;
use std::collections::HashMap;
use std::fs;
use std::io::{self, BufRead, BufReader, Read, Write};
use std::net::TcpListener;
use std::path::PathBuf;
use std::process::Command;
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

struct RecordedRequest {
    method_path: String,
    headers: HashMap<String, String>,
    body: Vec<u8>,
}

struct MockResponse {
    status_line: String,
    headers: Vec<(String, String)>,
    body: Vec<u8>,
}

struct SharedLogBuffer(Arc<Mutex<Vec<u8>>>);

impl Write for SharedLogBuffer {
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

/// The JSON log line of the CLI output with the given message. The CLI may log more than one line per run.
fn log_line(output: &str, message: &str) -> Value {
    output
        .lines()
        .map(|line| serde_json::from_str::<Value>(line).expect("json log line"))
        .find(|line| line["message"] == message)
        .unwrap_or_else(|| panic!("no {message} log in: {output}"))
}

fn temp_test_dir(label: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("clock")
        .as_nanos();
    let dir = std::env::temp_dir().join(format!(
        "agio_sync_core_{label}_{}_{}",
        std::process::id(),
        nanos
    ));
    let _ = fs::remove_dir_all(&dir);
    dir
}

fn spawn_mock_server<F>(
    expected_requests: usize,
    handler: F,
) -> (
    String,
    Arc<Mutex<Vec<RecordedRequest>>>,
    thread::JoinHandle<()>,
)
where
    F: Fn(usize, &RecordedRequest) -> MockResponse + Send + Sync + 'static,
{
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind ephemeral port");
    let addr = listener.local_addr().expect("local addr");
    let recorded = Arc::new(Mutex::new(Vec::new()));
    let recorded_ref = Arc::clone(&recorded);

    let handle = thread::spawn(move || {
        for index in 0..expected_requests {
            let (mut stream, _) = listener.accept().expect("accept");
            let mut reader = BufReader::new(stream.try_clone().expect("clone stream"));

            let mut request_line = String::new();
            reader
                .read_line(&mut request_line)
                .expect("read request line");
            let method_path = request_line
                .split_whitespace()
                .take(2)
                .collect::<Vec<_>>()
                .join(" ");

            let mut headers = HashMap::new();
            loop {
                let mut line = String::new();
                reader.read_line(&mut line).expect("read header line");
                let trimmed = line.trim_end_matches(&['\r', '\n'][..]);
                if trimmed.is_empty() {
                    break;
                }
                if let Some((name, value)) = trimmed.split_once(':') {
                    headers.insert(name.trim().to_ascii_lowercase(), value.trim().to_owned());
                }
            }

            let content_length = headers
                .get("content-length")
                .and_then(|value| value.parse::<usize>().ok())
                .unwrap_or(0);
            let mut body = vec![0u8; content_length];
            if content_length > 0 {
                reader.read_exact(&mut body).expect("read request body");
            }

            let req = RecordedRequest {
                method_path,
                headers,
                body,
            };
            let resp = handler(index, &req);
            recorded_ref.lock().expect("lock recorded").push(req);

            let mut raw = format!(
                "HTTP/1.1 {}\r\nContent-Length: {}\r\nConnection: close\r\n",
                resp.status_line,
                resp.body.len()
            );
            for (k, v) in &resp.headers {
                raw.push_str(&format!("{k}: {v}\r\n"));
            }
            raw.push_str("\r\n");
            stream
                .write_all(raw.as_bytes())
                .expect("write response headers");
            stream.write_all(&resp.body).expect("write response body");
            stream.flush().expect("flush");
        }
    });

    (format!("http://{addr}"), recorded, handle)
}

fn sample_pricebook_json() -> Vec<u8> {
    br#"{"schema":"agio_vault.pricebook","schema_version":2,"series":{"region":"us","ruleset":"normal","faction":"horde","external_key":"forever_ah:5","label":"Horde Auction House"},"as_of_date":"2026-11-23","no_value":0,"items":{"columns":["lowest","typical","longTerm","salesPerDay","listings","asOfDay","recent"],"data":{"10000":[500,600,550,0.1,0,20790,600],"2589":[1234,1300,1250,4.5,0,20790,1300]}}}"#.to_vec()
}

fn assert_valid_traceparent(value: &str) {
    let parts: Vec<&str> = value.split('-').collect();
    assert_eq!(parts.len(), 4, "invalid traceparent: {value}");
    assert_eq!(parts[0], "00");
    assert_eq!(parts[1].len(), 32);
    assert_eq!(parts[2].len(), 16);
    assert_eq!(parts[3], "01");
    assert!(parts[1]
        .chars()
        .all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase()));
    assert!(parts[2]
        .chars()
        .all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase()));
}

fn sample_extras_json() -> Vec<u8> {
    br#"{"schema":"agio_vault.extras","schema_version":1,"updated_at":"2026-12-03T19:00:00Z","datasets":{"bis_leveling":{"version":1,"updated_at":"2026-12-03T19:00:00Z","item_ids":[456,123]}}}"#.to_vec()
}

/// The houses of the sync are fetched without an external key. These tests have no house for them: `404`.
fn house_not_found(req: &RecordedRequest) -> Option<MockResponse> {
    if req.method_path.starts_with("GET /v1/exports/pricebook")
        && !req.method_path.contains("external_key")
    {
        Some(MockResponse {
            status_line: "404 Not Found".to_owned(),
            headers: vec![("Content-Type".to_owned(), "application/json".to_owned())],
            body: br#"{"error":{"code":"series_not_found","message":"No series matches this region, ruleset, faction and external_key."}}"#.to_vec(),
        })
    } else {
        None
    }
}

#[test]
fn sync_200_then_304_writes_atomically_and_preserves_files_on_not_modified() {
    let token = "tok-secret-alpha-987654";
    let etag = r#"W/"deadbeef01""#;
    let extras_etag = r#"W/"extras01""#;
    let payload = sample_pricebook_json();
    let payload_for_server = payload.clone();
    let extras_payload = sample_extras_json();

    // Per pass: the pricebook, the extras, then the three houses. Two passes make ten requests.
    let (base_url, recorded, handle) = spawn_mock_server(10, move |_idx, req| {
        if let Some(resp) = house_not_found(req) {
            return resp;
        }
        if req.method_path.starts_with("GET /v1/exports/extras") {
            if req.headers.contains_key("if-none-match") {
                MockResponse {
                    status_line: "304 Not Modified".to_owned(),
                    headers: vec![("ETag".to_owned(), extras_etag.to_owned())],
                    body: Vec::new(),
                }
            } else {
                MockResponse {
                    status_line: "200 OK".to_owned(),
                    headers: vec![
                        ("Content-Type".to_owned(), "application/json".to_owned()),
                        ("ETag".to_owned(), extras_etag.to_owned()),
                    ],
                    body: extras_payload.clone(),
                }
            }
        } else if req.headers.contains_key("if-none-match") {
            MockResponse {
                status_line: "304 Not Modified".to_owned(),
                headers: vec![("ETag".to_owned(), etag.to_owned())],
                body: Vec::new(),
            }
        } else {
            MockResponse {
                status_line: "200 OK".to_owned(),
                headers: vec![
                    ("Content-Type".to_owned(), "application/json".to_owned()),
                    ("ETag".to_owned(), etag.to_owned()),
                ],
                body: payload_for_server.clone(),
            }
        }
    });

    let out_dir = temp_test_dir("200_304").join("nested");
    let log_buf = Arc::new(Mutex::new(Vec::new()));
    let logger = Logger::with_writer(Box::new(SharedLogBuffer(Arc::clone(&log_buf))));
    let stop = StopSignal::new();

    let cli_first = Cli::try_parse_from([
        "agio-sync-cli",
        "--server-url",
        &base_url,
        "--api-token",
        token,
        "--output-dir",
        out_dir.to_str().expect("utf8"),
        "sync",
        "--region",
        "us",
        "--ruleset",
        "normal",
        "--faction",
        "horde",
        "--external-key",
        "forever_ah:5",
        "--once",
    ])
    .expect("parse first");
    let cfg_first = ResolvedConfig::from_cli(cli_first).expect("resolve first");
    let mut out = Vec::new();
    execute_command(&cfg_first, &logger, &mut out, &stop).expect("first sync succeeds");

    let json_path = out_dir.join("pricebook_us_normal_horde_forever_ah_5.json");
    let lua_path = out_dir.join("pricebook_us_normal_horde_forever_ah_5.lua");
    let extras_path = out_dir.join(EXTRAS_FILENAME);
    let state_path = out_dir.join(ETAG_STATE_FILENAME);

    assert_eq!(fs::read(&json_path).expect("read json"), payload);
    let lua_text = fs::read_to_string(&lua_path).expect("read lua");
    assert!(lua_text.contains(r#"schema = "agio_vault.pricebook","#));
    assert!(lua_text.contains(r#"as_of_date = "2026-11-23","#));
    assert!(lua_text.contains("    packed = true,\n"));
    assert!(lua_text.contains("[2589] = \"1234,1300,1250,4.5,0,20790,1300\","));
    assert!(lua_text.find("[2589]").expect("2589") < lua_text.find("[10000]").expect("10000"));

    let extras_text = fs::read_to_string(&extras_path).expect("read extras lua");
    assert!(extras_text.contains(r#"schema = "agio_vault.extras","#));
    assert!(extras_text.contains("bis_leveling = {"));
    assert!(extras_text.contains("item_ids = { 123, 456 },"));
    assert!(extras_text.contains("ns.PricebookExtras = extras"));

    let state = load_etag_state(&out_dir).expect("load state");
    let entry = state
        .series
        .get("us/normal/horde/forever_ah:5")
        .expect("series entry");
    assert_eq!(entry.etag, etag);
    assert_eq!(entry.as_of_date.as_deref(), Some("2026-11-23"));
    assert_eq!(entry.bytes, payload.len());
    assert_eq!(entry.item_count, 2);
    assert!(!entry.synced_at_utc.is_empty());
    assert_eq!(state.extras_etag.as_deref(), Some(extras_etag));
    assert!(state_path.exists());

    // Ensure no temp files remain.
    for dir_entry in fs::read_dir(&out_dir).expect("read_dir") {
        let name = dir_entry
            .expect("entry")
            .file_name()
            .to_string_lossy()
            .into_owned();
        assert!(!name.ends_with(".tmp"), "unexpected tmp file: {name}");
    }

    let json_mtime_before = fs::metadata(&json_path)
        .expect("meta")
        .modified()
        .expect("mtime");
    let lua_mtime_before = fs::metadata(&lua_path)
        .expect("meta")
        .modified()
        .expect("mtime");
    let extras_mtime_before = fs::metadata(&extras_path)
        .expect("meta")
        .modified()
        .expect("mtime");
    thread::sleep(Duration::from_millis(25));

    // Second run -> 304 Not Modified
    let cli_second = Cli::try_parse_from([
        "agio-sync-cli",
        "--server-url",
        &base_url,
        "--api-token",
        token,
        "--output-dir",
        out_dir.to_str().expect("utf8"),
        "sync",
        "--region",
        "us",
        "--ruleset",
        "normal",
        "--faction",
        "horde",
        "--external-key",
        "forever_ah:5",
    ])
    .expect("parse second");
    let cfg_second = ResolvedConfig::from_cli(cli_second).expect("resolve second");
    execute_command(&cfg_second, &logger, &mut out, &stop).expect("second sync succeeds");

    handle.join().expect("server thread");

    let json_mtime_after = fs::metadata(&json_path)
        .expect("meta")
        .modified()
        .expect("mtime");
    let lua_mtime_after = fs::metadata(&lua_path)
        .expect("meta")
        .modified()
        .expect("mtime");
    let extras_mtime_after = fs::metadata(&extras_path)
        .expect("meta")
        .modified()
        .expect("mtime");
    assert_eq!(json_mtime_before, json_mtime_after);
    assert_eq!(lua_mtime_before, lua_mtime_after);
    assert_eq!(extras_mtime_before, extras_mtime_after);

    let status_lua =
        fs::read_to_string(out_dir.join("pricebook_status.lua")).expect("status lua present");
    assert!(status_lua.contains("schema = \"pricebook.client_status\""));
    assert!(status_lua.contains("state = \"running\""));
    assert!(status_lua.contains("last_result = \"not_modified\""));
    assert!(status_lua.contains("houses_not_modified = 1"));
    assert!(status_lua.contains("ns.PricebookClientStatus = status"));
    assert!(!status_lua.contains(token), "token leaked into status lua!");

    let reqs = recorded.lock().expect("reqs");
    assert_eq!(reqs.len(), 10);
    assert_eq!(
        reqs[0].method_path,
        "GET /v1/exports/pricebook?region=us&ruleset=normal&faction=horde&external_key=forever_ah%3A5"
    );
    assert_eq!(
        reqs[0].headers.get("authorization").map(String::as_str),
        Some("Bearer tok-secret-alpha-987654")
    );
    assert_eq!(
        reqs[0].headers.get("accept-encoding").map(String::as_str),
        Some("gzip")
    );
    assert_valid_traceparent(reqs[0].headers.get("traceparent").expect("traceparent 0"));
    assert!(!reqs[0].headers.contains_key("if-none-match"));

    assert_eq!(reqs[1].method_path, "GET /v1/exports/extras");
    assert!(!reqs[1].headers.contains_key("if-none-match"));
    assert_valid_traceparent(reqs[1].headers.get("traceparent").expect("traceparent 1"));

    for (idx, faction) in [(2, "horde"), (3, "alliance"), (4, "neutral")] {
        assert_eq!(
            reqs[idx].method_path,
            format!("GET /v1/exports/pricebook?region=us&ruleset=normal&faction={faction}")
        );
        assert!(!reqs[idx].headers.contains_key("if-none-match"));
    }

    assert_eq!(
        reqs[5].headers.get("if-none-match").map(String::as_str),
        Some(etag)
    );
    assert_valid_traceparent(reqs[5].headers.get("traceparent").expect("traceparent 5"));

    assert_eq!(reqs[6].method_path, "GET /v1/exports/extras");
    assert_eq!(
        reqs[6].headers.get("if-none-match").map(String::as_str),
        Some(extras_etag)
    );

    let houses_lua = fs::read_to_string(out_dir.join(houses_file_name("us", "normal")))
        .expect("houses file of the scope written");
    assert!(houses_lua.contains("  houses = {\n  },\n"));
    assert!(
        !out_dir.join(HOUSES_FILENAME).exists(),
        "an empty scope never writes the addon's houses file"
    );

    let logs_raw = String::from_utf8(log_buf.lock().expect("logs").clone()).expect("utf8");
    assert!(!logs_raw.contains(token), "token leaked into logs!");
    let lines: Vec<Value> = logs_raw
        .lines()
        .map(|l| serde_json::from_str::<Value>(l).expect("valid json log"))
        .collect();
    let messages: Vec<&str> = lines
        .iter()
        .map(|l| l["message"].as_str().unwrap_or_default())
        .collect();
    // Each run starts with the warning that its token came from the command line.
    assert_eq!(
        messages,
        [
            "api_token_from_visible_source",
            "addon_layout_chosen",
            "pricebook_synced",
            "extras_synced",
            "house_not_found",
            "house_not_found",
            "house_not_found",
            "houses_written",
            "api_token_from_visible_source",
            "addon_layout_chosen",
            "not_modified",
            "extras_not_modified",
            "house_not_found",
            "house_not_found",
            "house_not_found",
            "houses_written",
        ]
    );
    assert_eq!(lines[7]["context"]["written"], true);
    assert_eq!(lines[15]["context"]["written"], false);

    let _ = fs::remove_dir_all(out_dir.parent().expect("parent"));
}

#[test]
fn houses_and_all_houses_sync_work_and_redact_token() {
    let token = "tok-all-houses-secret-000";
    let houses_json = br#"[{"region":"us","ruleset":"normal","faction":"horde","external_key":"forever_ah:5","label":"Horde AH","house_key":5}]"#.to_vec();
    let pricebook_json = sample_pricebook_json();

    // houses, houses (all-houses sync), pricebook, extras, then the three houses of the pricebook sync.
    let (base_url, recorded, handle) = spawn_mock_server(7, move |idx, req| {
        if let Some(resp) = house_not_found(req) {
            return resp;
        }
        if req.method_path.starts_with("GET /v1/exports/extras") {
            MockResponse {
                status_line: "404 Not Found".to_owned(),
                headers: vec![("Content-Type".to_owned(), "application/json".to_owned())],
                body: br#"{"error":{"code":"not_found","message":"Not found"}}"#.to_vec(),
            }
        } else if idx == 0 || idx == 1 {
            MockResponse {
                status_line: "200 OK".to_owned(),
                headers: vec![("Content-Type".to_owned(), "application/json".to_owned())],
                body: houses_json.clone(),
            }
        } else {
            MockResponse {
                status_line: "200 OK".to_owned(),
                headers: vec![
                    ("Content-Type".to_owned(), "application/json".to_owned()),
                    ("ETag".to_owned(), r#"W/"h5""#.to_owned()),
                ],
                body: pricebook_json.clone(),
            }
        }
    });

    let out_dir = temp_test_dir("all_houses");
    let log_buf = Arc::new(Mutex::new(Vec::new()));
    let logger = Logger::with_writer(Box::new(SharedLogBuffer(Arc::clone(&log_buf))));
    let stop = StopSignal::new();

    let cli_houses = Cli::try_parse_from([
        "agio-sync-cli",
        "--server-url",
        &base_url,
        "--api-token",
        token,
        "houses",
        "--region",
        "us",
        "--ruleset",
        "normal",
    ])
    .expect("parse houses");
    let cfg_houses = ResolvedConfig::from_cli(cli_houses).expect("resolve houses");
    let mut stdout_buf = Vec::new();
    execute_command(&cfg_houses, &logger, &mut stdout_buf, &stop).expect("houses ok");

    let houses_text = String::from_utf8(stdout_buf).expect("utf8");
    assert!(houses_text.contains("horde\tforever_ah:5\t5\tHorde AH"));

    let cli_sync = Cli::try_parse_from([
        "agio-sync-cli",
        "--server-url",
        &base_url,
        "--api-token",
        token,
        "--output-dir",
        out_dir.to_str().expect("utf8"),
        "sync",
        "--region",
        "us",
        "--ruleset",
        "normal",
        "--all-houses",
    ])
    .expect("parse all-houses");
    let cfg_sync = ResolvedConfig::from_cli(cli_sync).expect("resolve all-houses");
    let mut sink = Vec::new();
    execute_command(&cfg_sync, &logger, &mut sink, &stop).expect("all-houses sync ok");

    handle.join().expect("server");
    assert!(out_dir
        .join("pricebook_us_normal_horde_forever_ah_5.json")
        .exists());
    assert!(out_dir
        .join("pricebook_us_normal_horde_forever_ah_5.lua")
        .exists());

    let reqs = recorded.lock().expect("reqs");
    assert_eq!(
        reqs[0].method_path,
        "GET /v1/exports/houses?region=us&ruleset=normal"
    );
    assert_valid_traceparent(reqs[0].headers.get("traceparent").expect("traceparent"));

    let logs_raw = String::from_utf8(log_buf.lock().expect("logs").clone()).expect("utf8");
    assert!(!logs_raw.contains(token));

    let _ = fs::remove_dir_all(&out_dir);
}

#[test]
fn binary_exits_nonzero_on_401_and_404_without_leaking_token() {
    let token = "very-sensitive-token-do-not-leak";
    let (base_url, _recorded, handle) = spawn_mock_server(2, move |idx, _req| {
        if idx == 0 {
            MockResponse {
                status_line: "401 Unauthorized".to_owned(),
                headers: vec![("Content-Type".to_owned(), "application/json".to_owned())],
                body: br#"{"error":{"code":"unauthorized","message":"A valid bearer token is required."}}"#.to_vec(),
            }
        } else {
            MockResponse {
                status_line: "404 Not Found".to_owned(),
                headers: vec![("Content-Type".to_owned(), "application/json".to_owned())],
                body: br#"{"error":{"code":"series_not_found","message":"No matching series."}}"#
                    .to_vec(),
            }
        }
    });

    let exe = env!("CARGO_BIN_EXE_agio-sync-cli");
    let out_dir = temp_test_dir("errors");

    let run_401 = Command::new(exe)
        .args([
            "--server-url",
            &base_url,
            "--api-token",
            token,
            "--output-dir",
            out_dir.to_str().expect("utf8"),
            "sync",
            "--region",
            "us",
            "--ruleset",
            "normal",
            "--faction",
            "horde",
        ])
        .output()
        .expect("run binary 401");

    assert!(!run_401.status.success(), "401 must exit non-zero");
    let out_401 = String::from_utf8_lossy(&run_401.stdout);
    let err_401 = String::from_utf8_lossy(&run_401.stderr);
    assert!(!out_401.contains(token), "token leaked in 401 stdout");
    assert!(!err_401.contains(token), "token leaked in 401 stderr");
    assert!(out_401.contains("api_token_from_visible_source"));
    let log_401 = log_line(&out_401, "sync_failed");
    assert_eq!(log_401["level"], "error");
    assert_eq!(log_401["context"]["status"], 401);
    assert_eq!(log_401["context"]["error_code"], "unauthorized");

    let run_404 = Command::new(exe)
        .args([
            "--server-url",
            &base_url,
            "--api-token",
            token,
            "--output-dir",
            out_dir.to_str().expect("utf8"),
            "sync",
            "--region",
            "zz",
            "--ruleset",
            "normal",
            "--faction",
            "horde",
        ])
        .output()
        .expect("run binary 404");

    assert!(!run_404.status.success(), "404 must exit non-zero");
    let out_404 = String::from_utf8_lossy(&run_404.stdout);
    let err_404 = String::from_utf8_lossy(&run_404.stderr);
    assert!(!out_404.contains(token), "token leaked in 404 stdout");
    assert!(!err_404.contains(token), "token leaked in 404 stderr");
    let log_404 = log_line(&out_404, "sync_failed");
    assert_eq!(log_404["level"], "error");
    assert_eq!(log_404["context"]["status"], 404);
    assert_eq!(log_404["context"]["error_code"], "series_not_found");

    handle.join().expect("server");
    let _ = fs::remove_dir_all(&out_dir);
}

#[test]
fn api_errors_map_cleanly_in_library_api() {
    let token = "lib-test-token";
    let (base_url, _recorded, handle) = spawn_mock_server(1, move |_, _| MockResponse {
        status_line: "401 Unauthorized".to_owned(),
        headers: vec![("Content-Type".to_owned(), "application/json".to_owned())],
        body: br#"{"error":{"code":"unauthorized","message":"bad token"}}"#.to_vec(),
    });

    let out_dir = temp_test_dir("lib_401");
    let logger = Logger::with_writer(Box::new(io::sink()));
    let stop = StopSignal::new();
    let cli = Cli::try_parse_from([
        "agio-sync-cli",
        "--server-url",
        &base_url,
        "--api-token",
        token,
        "--output-dir",
        out_dir.to_str().expect("utf8"),
        "sync",
        "--region",
        "us",
        "--ruleset",
        "normal",
        "--faction",
        "horde",
    ])
    .expect("parse");
    let cfg = ResolvedConfig::from_cli(cli).expect("resolve");
    let mut out = Vec::new();
    let err = execute_command(&cfg, &logger, &mut out, &stop).expect_err("must fail");
    assert!(matches!(
        err,
        SyncError::Api(ApiError::Unauthorized { status: 401, .. })
    ));

    handle.join().expect("server");
    let _ = fs::remove_dir_all(&out_dir);
}

#[test]
fn a_pricebook_with_another_schema_version_is_rejected_not_written() {
    let token = "lib-test-token";
    let (base_url, _recorded, handle) = spawn_mock_server(1, move |_, _| {
        MockResponse {
        status_line: "200 OK".to_owned(),
        headers: vec![("Content-Type".to_owned(), "application/json".to_owned())],
        body: br#"{"schema":"agio_vault.pricebook","schema_version":1,"series":{"region":"us","ruleset":"normal","faction":"horde","external_key":"forever_ah:5","label":null},"as_of_date":"2026-11-23","no_value":0,"items":{"columns":["minBuyout"],"data":{"10000":[500]}}}"#.to_vec(),
    }
    });

    let out_dir = temp_test_dir("schema_1");
    let logger = Logger::with_writer(Box::new(io::sink()));
    let stop = StopSignal::new();
    let cli = Cli::try_parse_from([
        "agio-sync-cli",
        "--server-url",
        &base_url,
        "--api-token",
        token,
        "--output-dir",
        out_dir.to_str().expect("utf8"),
        "sync",
        "--region",
        "us",
        "--ruleset",
        "normal",
        "--faction",
        "horde",
    ])
    .expect("parse");
    let cfg = ResolvedConfig::from_cli(cli).expect("resolve");
    let mut out = Vec::new();
    let err = execute_command(&cfg, &logger, &mut out, &stop).expect_err("schema 1 must fail");
    assert!(matches!(
        err,
        SyncError::Api(ApiError::InvalidResponse(ref msg)) if msg.contains("schema_version 1")
    ));
    assert!(!out_dir
        .join("pricebook_us_normal_horde_forever_ah_5.json")
        .exists());

    handle.join().expect("server");
    let _ = fs::remove_dir_all(&out_dir);
}

#[test]
fn extras_failure_logs_warning_without_failing_agio_sync_core() {
    let token = "tok-extras-warn-only";
    let pricebook_json = sample_pricebook_json();

    // pricebook, extras (500), then the three houses (none has data here).
    let (base_url, _recorded, handle) = spawn_mock_server(5, move |_idx, req| {
        if let Some(resp) = house_not_found(req) {
            return resp;
        }
        if req.method_path.starts_with("GET /v1/exports/extras") {
            MockResponse {
                status_line: "500 Internal Server Error".to_owned(),
                headers: vec![("Content-Type".to_owned(), "application/json".to_owned())],
                body: br#"{"error":{"code":"internal_error","message":"boom"}}"#.to_vec(),
            }
        } else {
            MockResponse {
                status_line: "200 OK".to_owned(),
                headers: vec![
                    ("Content-Type".to_owned(), "application/json".to_owned()),
                    ("ETag".to_owned(), r#"W/"pb-ok""#.to_owned()),
                ],
                body: pricebook_json.clone(),
            }
        }
    });

    let out_dir = temp_test_dir("extras_warn");
    let log_buf = Arc::new(Mutex::new(Vec::new()));
    let logger = Logger::with_writer(Box::new(SharedLogBuffer(Arc::clone(&log_buf))));
    let stop = StopSignal::new();

    let cli = Cli::try_parse_from([
        "agio-sync-cli",
        "--server-url",
        &base_url,
        "--api-token",
        token,
        "--output-dir",
        out_dir.to_str().expect("utf8"),
        "sync",
        "--region",
        "us",
        "--ruleset",
        "normal",
        "--faction",
        "horde",
        "--external-key",
        "forever_ah:5",
    ])
    .expect("parse");
    let cfg = ResolvedConfig::from_cli(cli).expect("resolve");
    let mut out = Vec::new();
    execute_command(&cfg, &logger, &mut out, &stop).expect("pricebook sync must succeed");

    handle.join().expect("server");
    assert!(out_dir
        .join("pricebook_us_normal_horde_forever_ah_5.lua")
        .exists());
    let stub = fs::read_to_string(out_dir.join(EXTRAS_FILENAME)).expect("extras stub created");
    assert!(stub.starts_with(EXTRAS_STUB_MARKER));

    let logs_raw = String::from_utf8(log_buf.lock().expect("logs").clone()).expect("utf8");
    assert!(!logs_raw.contains(token));
    let lines: Vec<Value> = logs_raw
        .lines()
        .map(|l| serde_json::from_str::<Value>(l).expect("json log"))
        .collect();
    let warn_line = lines
        .iter()
        .find(|v| v["message"] == "extras_sync_failed")
        .expect("extras_sync_failed warning logged");
    assert_eq!(warn_line["level"], "warn");
    assert_eq!(warn_line["context"]["status"], 500);

    let _ = fs::remove_dir_all(&out_dir);
}

fn mock_json(status_line: &str, etag: Option<&str>, body: Vec<u8>) -> MockResponse {
    let mut headers = vec![("Content-Type".to_owned(), "application/json".to_owned())];
    if let Some(etag) = etag {
        headers.push(("ETag".to_owned(), etag.to_owned()));
    }
    MockResponse {
        status_line: status_line.to_owned(),
        headers,
        body,
    }
}

/// One house as the server returns it when asked for a faction without an external key.
fn house_body(faction: &str, lowest: u64, with_data: bool) -> Vec<u8> {
    let (as_of, data) = if with_data {
        (
            "\"2026-12-08\"",
            format!(r#"{{"2589":[{lowest},150,140,3.5,12,20795,118]}}"#),
        )
    } else {
        ("null", "{}".to_owned())
    };
    format!(
        r#"{{"schema":"agio_vault.pricebook","schema_version":2,"series":{{"region":"us","ruleset":"normal","faction":"{faction}","external_key":"blizzard:2:114","label":null}},"as_of_date":{as_of},"no_value":0,"items":{{"columns":["lowest","typical","longTerm","salesPerDay","listings","asOfDay","recent"],"data":{data}}}}}"#
    )
    .into_bytes()
}

fn houses_sync_args<'a>(base_url: &'a str, token: &'a str, out_dir: &'a str) -> Vec<&'a str> {
    vec![
        "agio-sync-cli",
        "--server-url",
        base_url,
        "--api-token",
        token,
        "--output-dir",
        out_dir,
        "sync",
        "--region",
        "us",
        "--ruleset",
        "normal",
        "--faction",
        "horde",
        "--external-key",
        "forever_ah:5",
        "--once",
    ]
}

#[test]
fn houses_file_keeps_each_house_across_304_and_a_transient_outage() {
    let token = "tok-houses-keep-001";
    let pricebook_json = sample_pricebook_json();

    // Pass one is requests 0..5, pass two is 5..10. Each pass: pricebook, extras, horde, alliance, neutral.
    let (base_url, recorded, handle) = spawn_mock_server(10, move |idx, req| {
        let path = req.method_path.as_str();
        let pass_two = idx >= 5;
        if path.starts_with("GET /v1/exports/extras") {
            return mock_json(
                "404 Not Found",
                None,
                br#"{"error":{"code":"not_found","message":"Not found"}}"#.to_vec(),
            );
        }
        if path.contains("external_key") {
            return if pass_two {
                mock_json("304 Not Modified", Some(r#"W/"pb""#), Vec::new())
            } else {
                mock_json("200 OK", Some(r#"W/"pb""#), pricebook_json.clone())
            };
        }
        if path.contains("faction=horde") {
            return if pass_two {
                mock_json("304 Not Modified", Some(r#"W/"h-horde""#), Vec::new())
            } else {
                mock_json(
                    "200 OK",
                    Some(r#"W/"h-horde""#),
                    house_body("horde", 120, true),
                )
            };
        }
        if path.contains("faction=alliance") {
            return if pass_two {
                mock_json(
                    "500 Internal Server Error",
                    None,
                    br#"{"error":{"code":"internal_error","message":"boom"}}"#.to_vec(),
                )
            } else {
                mock_json(
                    "200 OK",
                    Some(r#"W/"h-alliance""#),
                    house_body("alliance", 130, true),
                )
            };
        }
        mock_json(
            "404 Not Found",
            None,
            br#"{"error":{"code":"series_not_found","message":"No series matches."}}"#.to_vec(),
        )
    });

    let out_dir = temp_test_dir("houses_keep");
    let out_dir_str = out_dir.to_str().expect("utf8").to_owned();
    let log_buf = Arc::new(Mutex::new(Vec::new()));
    let logger = Logger::with_writer(Box::new(SharedLogBuffer(Arc::clone(&log_buf))));
    let stop = StopSignal::new();

    for _pass in 0..2 {
        let args = houses_sync_args(&base_url, token, &out_dir_str);
        let cli = Cli::try_parse_from(args).expect("parse");
        let cfg = ResolvedConfig::from_cli(cli).expect("resolve");
        let mut out = Vec::new();
        execute_command(&cfg, &logger, &mut out, &stop).expect("pass succeeds");
    }
    handle.join().expect("server");

    let houses_lua = fs::read_to_string(out_dir.join(houses_file_name("us", "normal")))
        .expect("houses file of the scope written");
    assert!(houses_lua.contains("    horde = {\n"));
    assert!(houses_lua.contains("    alliance = {\n"));
    assert!(!houses_lua.contains("    neutral = {\n"));
    assert!(houses_lua.contains("      packed = true,\n"));
    assert!(houses_lua.contains("[2589] = \"120,150,140,3.5,12,20795,118\","));
    assert!(houses_lua.contains("[2589] = \"130,150,140,3.5,12,20795,118\","));
    assert!(
        !houses_lua.contains("] = { "),
        "rows are packed strings, not tables"
    );

    let state = load_etag_state(&out_dir).expect("state");
    assert_eq!(
        state
            .houses_etags
            .get("us/normal/horde")
            .map(String::as_str),
        Some(r#"W/"h-horde""#)
    );
    assert_eq!(
        state
            .houses_etags
            .get("us/normal/alliance")
            .map(String::as_str),
        Some(r#"W/"h-alliance""#)
    );
    assert!(!state.houses_etags.contains_key("us/normal/neutral"));

    let reqs = recorded.lock().expect("reqs");
    assert_eq!(reqs.len(), 10);
    assert_eq!(
        reqs[7].headers.get("if-none-match").map(String::as_str),
        Some(r#"W/"h-horde""#)
    );
    assert_eq!(
        reqs[8].headers.get("if-none-match").map(String::as_str),
        Some(r#"W/"h-alliance""#)
    );
    assert!(
        !reqs[9].headers.contains_key("if-none-match"),
        "neutral has no cached body, so it is fetched in full"
    );
    drop(reqs);

    let logs_raw = String::from_utf8(log_buf.lock().expect("logs").clone()).expect("utf8");
    assert!(!logs_raw.contains(token), "token leaked into logs!");
    let lines: Vec<Value> = logs_raw
        .lines()
        .map(|l| serde_json::from_str::<Value>(l).expect("json log"))
        .collect();
    let failed = lines
        .iter()
        .find(|v| v["message"] == "house_sync_failed")
        .expect("the outage of alliance is logged");
    assert_eq!(failed["level"], "warn");
    assert_eq!(failed["context"]["faction"], "alliance");
    assert_eq!(failed["context"]["status"], 500);
    assert_eq!(failed["context"]["kept_cached"], true);
    let written: Vec<&Value> = lines
        .iter()
        .filter(|v| v["message"] == "houses_written")
        .map(|v| &v["context"]["written"])
        .collect();
    assert_eq!(written, [&Value::Bool(true), &Value::Bool(false)]);

    let _ = fs::remove_dir_all(&out_dir);
}

#[test]
fn a_house_with_no_price_data_is_left_out_of_the_houses_file() {
    let token = "tok-houses-empty-002";
    let pricebook_json = sample_pricebook_json();

    let (base_url, _recorded, handle) = spawn_mock_server(5, move |_idx, req| {
        let path = req.method_path.as_str();
        if path.starts_with("GET /v1/exports/extras") {
            return mock_json(
                "404 Not Found",
                None,
                br#"{"error":{"code":"not_found","message":"Not found"}}"#.to_vec(),
            );
        }
        if path.contains("external_key") {
            return mock_json("200 OK", Some(r#"W/"pb""#), pricebook_json.clone());
        }
        if path.contains("faction=horde") {
            return mock_json(
                "200 OK",
                Some(r#"W/"h-horde""#),
                house_body("horde", 120, true),
            );
        }
        if path.contains("faction=alliance") {
            return mock_json(
                "200 OK",
                Some(r#"W/"h-alliance""#),
                house_body("alliance", 130, false),
            );
        }
        mock_json(
            "404 Not Found",
            None,
            br#"{"error":{"code":"series_not_found","message":"No series matches."}}"#.to_vec(),
        )
    });

    let out_dir = temp_test_dir("houses_empty");
    let out_dir_str = out_dir.to_str().expect("utf8").to_owned();
    let log_buf = Arc::new(Mutex::new(Vec::new()));
    let logger = Logger::with_writer(Box::new(SharedLogBuffer(Arc::clone(&log_buf))));
    let stop = StopSignal::new();
    let args = houses_sync_args(&base_url, token, &out_dir_str);
    let cli = Cli::try_parse_from(args).expect("parse");
    let cfg = ResolvedConfig::from_cli(cli).expect("resolve");
    let mut out = Vec::new();
    execute_command(&cfg, &logger, &mut out, &stop).expect("pass succeeds");
    handle.join().expect("server");

    let houses_lua = fs::read_to_string(out_dir.join(houses_file_name("us", "normal")))
        .expect("houses file of the scope written");
    assert!(houses_lua.contains("    horde = {\n"));
    assert!(!houses_lua.contains("alliance = {"));
    assert!(!houses_lua.contains("neutral = {"));

    let logs_raw = String::from_utf8(log_buf.lock().expect("logs").clone()).expect("utf8");
    assert!(logs_raw.contains(r#""message":"house_no_data""#));
    assert!(logs_raw.contains(r#""faction":"alliance""#));

    let _ = fs::remove_dir_all(&out_dir);
}

fn scope_sync_args<'a>(
    base_url: &'a str,
    token: &'a str,
    out_dir: &'a str,
    ruleset: &'a str,
) -> Vec<&'a str> {
    vec![
        "agio-sync-cli",
        "--server-url",
        base_url,
        "--api-token",
        token,
        "--output-dir",
        out_dir,
        "sync",
        "--region",
        "us",
        "--ruleset",
        ruleset,
        "--faction",
        "horde",
        "--external-key",
        "forever_ah:5",
        "--once",
    ]
}

/// Regression: the houses of two rulesets synced into one folder. The hardcore ruleset has no Blizzard house, so its
/// houses step is empty. It must not replace the houses of normal, in the file the addon reads or in its own file.
#[test]
fn an_empty_ruleset_never_erases_the_houses_of_another_ruleset_in_the_same_folder() {
    let token = "tok-scope-houses-001";
    let pricebook_json = sample_pricebook_json();

    // Each pass: pricebook, extras, then the three houses. The hardcore houses answer 404.
    let (base_url, _recorded, handle) = spawn_mock_server(10, move |_idx, req| {
        let path = req.method_path.as_str();
        if path.starts_with("GET /v1/exports/extras") {
            return mock_json(
                "404 Not Found",
                None,
                br#"{"error":{"code":"not_found","message":"Not found"}}"#.to_vec(),
            );
        }
        if path.contains("external_key=") {
            return mock_json("200 OK", Some(r#"W/"pb-scope""#), pricebook_json.clone());
        }
        if path.contains("ruleset=hardcore") {
            return mock_json(
                "404 Not Found",
                None,
                br#"{"error":{"code":"series_not_found","message":"No series matches this region, ruleset, faction and external_key."}}"#
                    .to_vec(),
            );
        }
        let faction = ["horde", "alliance", "neutral"]
            .into_iter()
            .find(|faction| path.contains(&format!("faction={faction}")))
            .unwrap_or("horde");
        mock_json(
            "200 OK",
            Some(&format!(r#"W/"{faction}-scope""#)),
            house_body(faction, 100, true),
        )
    });

    let out_dir = temp_test_dir("scope_houses");
    let out_dir_str = out_dir.to_string_lossy().into_owned();
    let log_buf = Arc::new(Mutex::new(Vec::new()));
    let logger = Logger::with_writer(Box::new(SharedLogBuffer(Arc::clone(&log_buf))));
    let stop = StopSignal::new();
    for ruleset in ["normal", "hardcore"] {
        let args = scope_sync_args(&base_url, token, &out_dir_str, ruleset);
        let cli = Cli::try_parse_from(args).expect("parse");
        let cfg = ResolvedConfig::from_cli(cli).expect("resolve");
        let mut out = Vec::new();
        execute_command(&cfg, &logger, &mut out, &stop).expect("pass succeeds");
    }
    handle.join().expect("server");

    let normal = fs::read_to_string(out_dir.join(houses_file_name("us", "normal")))
        .expect("normal houses file");
    for faction in ["horde", "alliance", "neutral"] {
        assert!(
            normal.contains(&format!("    {faction} = {{\n")),
            "{faction} kept"
        );
    }
    let hardcore = fs::read_to_string(out_dir.join(houses_file_name("us", "hardcore")))
        .expect("hardcore houses file");
    assert!(hardcore.contains("  houses = {\n  },\n"));

    let active = fs::read_to_string(out_dir.join(HOUSES_FILENAME)).expect("addon houses file");
    assert!(
        active.contains("  ruleset = \"normal\",\n"),
        "scope of the addon file is normal"
    );
    for faction in ["horde", "alliance", "neutral"] {
        assert!(
            active.contains(&format!("    {faction} = {{\n")),
            "{faction} in addon file"
        );
    }
    let _ = fs::remove_dir_all(&out_dir);
}

/// The history bundle of a house: rebuilt on every run, kept when a run fails, never partial.
#[test]
fn history_bundle_is_rebuilt_on_every_run_and_the_previous_one_is_kept_on_failure() {
    let token = "tok-history-bundle-001";
    let out_dir = temp_test_dir("history_bundle");
    write_house_cache(
        &out_dir,
        "us",
        "normal",
        "horde",
        &house_body("horde", 120, true),
        &Logger::with_writer(Box::new(io::sink())),
        &TraceContext::new(),
    )
    .expect("house cache");

    // Call 1 (day one): request 1 succeeds. Call 2 (day two): request 2 fails with 500.
    // Call 3 (day two again): request 3 succeeds.
    let (base_url, recorded, handle) = spawn_mock_server(3, move |idx, req| {
        assert!(req.method_path.starts_with("POST /v1/exports/history"));
        if idx == 1 {
            return mock_json(
                "500 Internal Server Error",
                None,
                br#"{"error":{"code":"internal","message":"boom"}}"#.to_vec(),
            );
        }
        let body: Value = serde_json::from_slice(&req.body).expect("request json");
        let mut points = serde_json::Map::new();
        for id in body["item_ids"].as_array().expect("item ids") {
            if id.as_u64() == Some(2589) {
                points.insert("2589".to_owned(), Value::from("1,2,3,4|5,6,7,8"));
            }
        }
        let answer = serde_json::json!({
            "schema": "agio_vault.history",
            "schema_version": 1,
            "series": {
                "region": "us",
                "ruleset": "normal",
                "faction": "horde",
                "external_key": "blizzard:2:114"
            },
            "as_of_date": "2026-12-09",
            "points": points,
            "missing": [],
        });
        mock_json("200 OK", None, serde_json::to_vec(&answer).expect("answer"))
    });

    let client = PricebookClient::new(base_url, SecretToken::new(token.to_owned()).expect("token"))
        .expect("client");
    let log_buf = Arc::new(Mutex::new(Vec::new()));
    let logger = Logger::with_writer(Box::new(SharedLogBuffer(Arc::clone(&log_buf))));
    let trace = TraceContext::new();
    let bundle_path = out_dir.join(history_bundle_file_name("us", "normal", "horde"));

    let first = sync_history_for_day(
        &client,
        &out_dir,
        "us",
        "normal",
        "2026-12-10",
        &trace,
        &logger,
    );
    assert_eq!(first.built, 1);
    let bundle = parse_bundle(&fs::read(&bundle_path).expect("bundle")).expect("parse");
    assert_eq!(bundle.built_utc_day, "2026-12-10");
    assert_eq!(bundle.history.points.len(), 1);
    assert_eq!(bundle.history.as_of_date.as_deref(), Some("2026-12-09"));

    let failing = sync_history_for_day(
        &client,
        &out_dir,
        "us",
        "normal",
        "2026-12-11",
        &trace,
        &logger,
    );
    assert_eq!(failing.failed, 1);
    let kept = parse_bundle(&fs::read(&bundle_path).expect("kept bundle")).expect("parse");
    assert_eq!(
        kept.built_utc_day, "2026-12-10",
        "a failed day keeps the previous bundle"
    );

    let retry = sync_history_for_day(
        &client,
        &out_dir,
        "us",
        "normal",
        "2026-12-11",
        &trace,
        &logger,
    );
    assert_eq!(retry.built, 1);
    let rebuilt = parse_bundle(&fs::read(&bundle_path).expect("rebuilt")).expect("parse");
    assert_eq!(rebuilt.built_utc_day, "2026-12-11");

    handle.join().expect("server");
    assert_eq!(
        recorded.lock().expect("recorded").len(),
        3,
        "one request per build"
    );
    let logs_raw = String::from_utf8(log_buf.lock().expect("logs").clone()).expect("utf8");
    assert!(!logs_raw.contains(token), "token leaked into logs!");
    assert!(logs_raw.contains(r#""message":"history_bundle_written""#));
    assert!(logs_raw.contains(r#""message":"history_batch_failed""#));
    let _ = fs::remove_dir_all(&out_dir);
}

#[test]
fn register_sends_the_stored_token_only_when_there_is_one() {
    use agio_sync_core::bridge::BridgeClient;
    let body = br#"{"token":"synthetic-new","device_id":"dev-1","license_id":"lic-1"}"#.to_vec();
    let (base, recorded, handle) = spawn_mock_server(2, move |_, _| MockResponse {
        status_line: "200 OK".to_owned(),
        headers: vec![("Content-Type".to_owned(), "application/json".to_owned())],
        body: body.clone(),
    });
    let client = BridgeClient::new(base).expect("client");
    client
        .register_license(
            "AG-1234",
            "synthetic-machine",
            Some("agio-sync"),
            Some("synthetic-old"),
        )
        .expect("register with token");
    client
        .register_license("AG-1234", "synthetic-machine", Some("agio-sync"), None)
        .expect("register without token");
    handle.join().expect("server");
    let requests = recorded.lock().expect("lock");
    assert_eq!(requests[0].method_path, "POST /v1/register");
    assert_eq!(
        requests[0].headers.get("authorization").map(String::as_str),
        Some("Bearer synthetic-old")
    );
    assert!(!requests[1].headers.contains_key("authorization"));
}

#[test]
fn a_failing_house_does_not_stop_the_other_houses_of_the_pass() {
    let token = "synthetic-partial-pass-token";
    let houses_json = br#"[{"region":"us","ruleset":"normal","faction":"horde","external_key":"forever_ah:5","label":"Horde AH","house_key":5},{"region":"us","ruleset":"normal","faction":"alliance","external_key":"forever_ah:6","label":"Alliance AH","house_key":6},{"region":"us","ruleset":"normal","faction":"neutral","external_key":"forever_ah:7","label":"Neutral AH","house_key":7}]"#.to_vec();
    let pricebook_json = sample_pricebook_json();

    // houses, then one pricebook request per house. The horde house fails; the others must still be synced.
    let (base_url, recorded, handle) = spawn_mock_server(4, move |_, req| {
        if req.method_path.starts_with("GET /v1/exports/houses") {
            return mock_json("200 OK", None, houses_json.clone());
        }
        if req.method_path.contains("faction=horde") {
            return MockResponse {
                status_line: "500 Internal Server Error".to_owned(),
                headers: vec![("Content-Type".to_owned(), "application/json".to_owned())],
                body: br#"{"error":{"code":"internal","message":"Synthetic failure"}}"#.to_vec(),
            };
        }
        mock_json("200 OK", Some("\"synthetic-etag\""), pricebook_json.clone())
    });

    let out_dir = temp_test_dir("partial_pass");
    let cli = Cli::try_parse_from([
        "agio-sync-cli",
        "--server-url",
        &base_url,
        "--api-token",
        token,
        "--output-dir",
        out_dir.to_str().expect("utf8"),
        "sync",
        "--region",
        "us",
        "--ruleset",
        "normal",
        "--all-houses",
    ])
    .expect("parse sync");
    let cfg = ResolvedConfig::from_cli(cli).expect("resolve");
    let log_buf = Arc::new(Mutex::new(Vec::new()));
    let logger = Logger::with_writer(Box::new(SharedLogBuffer(Arc::clone(&log_buf))));
    let stop = StopSignal::new();
    let mut out = Vec::new();

    let err =
        execute_command(&cfg, &logger, &mut out, &stop).expect_err("the pass is partly failed");
    assert!(matches!(err, SyncError::Api(_)), "{err}");
    handle.join().expect("server");

    assert_eq!(
        recorded.lock().expect("reqs").len(),
        4,
        "every house is requested"
    );
    assert!(
        out_dir
            .join("pricebook_us_normal_alliance_forever_ah_6.lua")
            .exists(),
        "alliance was not written"
    );
    assert!(
        out_dir
            .join("pricebook_us_normal_neutral_forever_ah_7.lua")
            .exists(),
        "neutral was not written"
    );
    assert!(
        !out_dir
            .join("pricebook_us_normal_horde_forever_ah_5.lua")
            .exists(),
        "the failed house wrote a file"
    );

    let logs_raw = String::from_utf8(log_buf.lock().expect("logs").clone()).expect("utf8");
    assert!(!logs_raw.contains(token), "token leaked into logs!");
    let messages: Vec<String> = logs_raw
        .lines()
        .map(|line| {
            serde_json::from_str::<Value>(line).expect("json log")["message"]
                .as_str()
                .unwrap_or_default()
                .to_owned()
        })
        .collect();
    assert_eq!(
        messages.iter().filter(|m| *m == "pricebook_synced").count(),
        2
    );
    assert!(messages.iter().any(|m| m == "sync_failed"), "{messages:?}");
    assert!(
        messages.iter().any(|m| m == "all_houses_partly_failed"),
        "{messages:?}"
    );
    let _ = fs::remove_dir_all(&out_dir);
}

#[test]
fn an_unreadable_etag_state_is_logged_as_an_error_before_the_pass_fails() {
    let out_dir = temp_test_dir("corrupt_state");
    fs::create_dir_all(&out_dir).expect("output dir");
    fs::write(out_dir.join(ETAG_STATE_FILENAME), b"{ not json").expect("corrupt state");

    // Nothing listens on this port: the pass must fail on the state file before any request is made.
    let cli = Cli::try_parse_from([
        "agio-sync-cli",
        "--server-url",
        "http://127.0.0.1:9",
        "--api-token",
        "synthetic-token",
        "--output-dir",
        out_dir.to_str().expect("utf8"),
        "sync",
        "--region",
        "us",
        "--ruleset",
        "normal",
        "--faction",
        "horde",
    ])
    .expect("parse sync");
    let cfg = ResolvedConfig::from_cli(cli).expect("resolve");
    let log_buf = Arc::new(Mutex::new(Vec::new()));
    let logger = Logger::with_writer(Box::new(SharedLogBuffer(Arc::clone(&log_buf))));
    let stop = StopSignal::new();
    let mut out = Vec::new();

    let err =
        execute_command(&cfg, &logger, &mut out, &stop).expect_err("the state cannot be read");
    assert!(matches!(err, SyncError::Writer(_)), "{err}");

    let logs_raw = String::from_utf8(log_buf.lock().expect("logs").clone()).expect("utf8");
    let line = logs_raw
        .lines()
        .map(|line| serde_json::from_str::<Value>(line).expect("json log"))
        .find(|line| line["message"] == "etag_state_load_failed")
        .expect("etag_state_load_failed is logged");
    assert_eq!(line["level"], "error");
    assert_eq!(line["module"], "writer");
    assert!(line["context"]["error"]
        .as_str()
        .is_some_and(|e| !e.is_empty()));
    let _ = fs::remove_dir_all(&out_dir);
}

const FORMAT_SERIES_KEY: &str = "us/normal/horde/forever_ah:5";
const FORMAT_SERIES_ETAG: &str = r#"W/"deadbeef01""#;
const FORMAT_EXTRAS_ETAG: &str = r#"W/"extras01""#;
const FORMAT_HOUSE_ETAG: &str = r#"W/"h-horde""#;
const FORMAT_SAVED_JSON: &str = "pricebook_us_normal_horde_forever_ah_5.json";

/// A format 1 active file: the table rows the addon read before the packed rows of format 2.
const FORMAT_1_ACTIVE_LUA: &str = "-- Generated by agio-sync. Deterministic export; do not edit manually.
local _, ns = ...
local book = {
  schema = \"agio_vault.pricebook\",
  schema_version = 2,
  as_of_date = \"2026-11-23\",
  no_value = 0,
  series = {
    region = \"us\",
    ruleset = \"normal\",
    faction = \"horde\",
    external_key = \"forever_ah:5\",
    label = nil,
  },
  items = {
    columns = { \"lowest\", \"typical\", \"longTerm\", \"salesPerDay\", \"listings\", \"asOfDay\", \"recent\" },
    data = {
      [2589] = { 1234, 1300, 1250, 4.5, 0, 20790, 1300 },
    },
  },
}
if type(ns) == \"table\" then
  ns.PricebookData = book
end
return book
";

/// The state of a series synced in format 1: no `addon_format`, and the ETag the server last answered.
fn write_format_1_state(out_dir: &std::path::Path) {
    let state = serde_json::json!({
        "version": 1,
        "series": {
            FORMAT_SERIES_KEY: {
                "etag": FORMAT_SERIES_ETAG,
                "as_of_date": "2026-11-23",
                "synced_at_utc": "2026-12-15T10:00:00Z",
                "bytes": 10,
                "item_count": 2
            }
        }
    });
    fs::write(out_dir.join(ETAG_STATE_FILENAME), state.to_string()).expect("write state");
}

/// One `sync --once` pass of the horde house of `forever_ah:5`. Returns the JSON log lines of the pass.
fn run_horde_pass(base_url: &str, out_dir: &std::path::Path) -> String {
    let buf = Arc::new(Mutex::new(Vec::new()));
    let logger = Logger::with_writer(Box::new(SharedLogBuffer(Arc::clone(&buf))));
    let stop = StopSignal::new();
    let cli = Cli::try_parse_from([
        "agio-sync-cli",
        "--server-url",
        base_url,
        "--api-token",
        "tok-format-upgrade-001",
        "--output-dir",
        out_dir.to_str().expect("utf8"),
        "sync",
        "--region",
        "us",
        "--ruleset",
        "normal",
        "--faction",
        "horde",
        "--external-key",
        "forever_ah:5",
        "--once",
    ])
    .expect("parse pass");
    let cfg = ResolvedConfig::from_cli(cli).expect("resolve pass");
    let mut out = Vec::new();
    execute_command(&cfg, &logger, &mut out, &stop).expect("sync pass succeeds");
    let log = buf.lock().expect("lock").clone();
    String::from_utf8(log).expect("utf8 log")
}

/// A stub for the series tests: the pricebook and the extras answer `304` when the request carries an ETag and `200`
/// otherwise, and the houses without data answer `404`.
fn spawn_series_server(
    expected_requests: usize,
) -> (
    String,
    Arc<Mutex<Vec<RecordedRequest>>>,
    thread::JoinHandle<()>,
) {
    let payload = sample_pricebook_json();
    let extras = sample_extras_json();
    spawn_mock_server(expected_requests, move |_idx, req| {
        if let Some(resp) = house_not_found(req) {
            return resp;
        }
        let not_modified = req.headers.contains_key("if-none-match");
        if req.method_path.starts_with("GET /v1/exports/extras") {
            mock_json(
                if not_modified {
                    "304 Not Modified"
                } else {
                    "200 OK"
                },
                Some(FORMAT_EXTRAS_ETAG),
                if not_modified {
                    Vec::new()
                } else {
                    extras.clone()
                },
            )
        } else {
            mock_json(
                if not_modified {
                    "304 Not Modified"
                } else {
                    "200 OK"
                },
                Some(FORMAT_SERIES_ETAG),
                if not_modified {
                    Vec::new()
                } else {
                    payload.clone()
                },
            )
        }
    })
}

#[test]
fn an_active_file_of_format_1_is_rewritten_packed_on_a_304_and_a_second_304_rewrites_nothing() {
    let out_dir = temp_test_dir("format_304").join("Agio");
    fs::create_dir_all(&out_dir).expect("addon folder");
    write_format_1_state(&out_dir);
    fs::write(out_dir.join(FORMAT_SAVED_JSON), sample_pricebook_json()).expect("saved json");
    fs::write(out_dir.join("pricebook_active.lua"), FORMAT_1_ACTIVE_LUA).expect("old active");
    let active = out_dir.join("pricebook_active.lua");
    let (base_url, _recorded, handle) = spawn_series_server(10);

    // The Vault answers 304: nothing is downloaded, but the active file is rendered again from the saved JSON.
    let first = run_horde_pass(&base_url, &out_dir);
    let text = fs::read_to_string(&active).expect("active file");
    assert!(text.contains("    packed = true,\n"), "{text}");
    assert!(text.contains("[2589] = \"1234,1300,1250,4.5,0,20790,1300\","));
    assert!(!text.contains("{ 1234"), "no table row is left");

    let rewritten = log_line(&first, "addon_files_rewritten");
    assert_eq!(rewritten["context"]["from"], 1);
    assert_eq!(rewritten["context"]["to"], 2);
    assert!(rewritten["context"]["files"]
        .to_string()
        .contains("pricebook_active.lua"));
    let state = load_etag_state(&out_dir).expect("state");
    assert_eq!(state.addon_format, 2);
    assert_eq!(
        state.series.get(FORMAT_SERIES_KEY).map(|e| e.etag.as_str()),
        Some(FORMAT_SERIES_ETAG),
        "the ETag is kept: the request was a 304"
    );

    thread::sleep(Duration::from_millis(25));
    let mtime_before = fs::metadata(&active)
        .expect("meta")
        .modified()
        .expect("mtime");
    let second = run_horde_pass(&base_url, &out_dir);
    handle.join().expect("server thread");

    assert!(
        !second.contains("addon_files_rewritten"),
        "a current format is not rewritten: {second}"
    );
    assert_eq!(fs::read_to_string(&active).expect("active file"), text);
    assert_eq!(
        fs::metadata(&active)
            .expect("meta")
            .modified()
            .expect("mtime"),
        mtime_before
    );
    let _ = fs::remove_dir_all(out_dir.parent().expect("parent"));
}

#[test]
fn a_format_1_series_without_its_saved_json_gets_a_200_and_the_active_file_is_packed() {
    let out_dir = temp_test_dir("format_no_json").join("Agio");
    fs::create_dir_all(&out_dir).expect("addon folder");
    write_format_1_state(&out_dir);
    fs::write(out_dir.join("pricebook_active.lua"), FORMAT_1_ACTIVE_LUA).expect("old active");
    // One pass: the ETag is cleared, so the pricebook is requested in full and answers 200.
    let (base_url, _recorded, handle) = spawn_series_server(5);

    let first = run_horde_pass(&base_url, &out_dir);
    handle.join().expect("server thread");

    let text = fs::read_to_string(out_dir.join("pricebook_active.lua")).expect("active");
    assert!(text.contains("    packed = true,\n"), "{text}");
    let rewritten = log_line(&first, "addon_files_rewritten");
    assert!(rewritten["context"]["etags_cleared"]
        .to_string()
        .contains(FORMAT_SERIES_KEY));
    let state = load_etag_state(&out_dir).expect("state");
    assert_eq!(state.addon_format, 2);
    assert_eq!(
        state.series.get(FORMAT_SERIES_KEY).map(|e| e.etag.as_str()),
        Some(FORMAT_SERIES_ETAG),
        "the 200 stores the new ETag"
    );
    let _ = fs::remove_dir_all(out_dir.parent().expect("parent"));
}

#[test]
fn a_format_1_houses_file_is_rebuilt_from_the_house_cache_without_a_request_for_it() {
    let out_dir = temp_test_dir("format_houses").join("Agio");
    fs::create_dir_all(&out_dir).expect("addon folder");
    // The state has the horde ETag only: the pricebook is requested in full, the house answers 304.
    let state = serde_json::json!({
        "version": 1,
        "series": {},
        "houses_etags": { "us/normal/horde": FORMAT_HOUSE_ETAG }
    });
    fs::write(out_dir.join(ETAG_STATE_FILENAME), state.to_string()).expect("state");
    let horde = house_body("horde", 120, true);
    write_house_cache(
        &out_dir,
        "us",
        "normal",
        "horde",
        &horde,
        &Logger::with_writer(Box::new(io::sink())),
        &TraceContext::new(),
    )
    .expect("house cache");
    let old_houses = "-- old houses\nlocal book = {\n  houses = {\n    horde = {\n      data = {\n        [2589] = { 120, 150 },\n      },\n    },\n  },\n}\n";
    fs::write(out_dir.join(HOUSES_FILENAME), old_houses).expect("old addon houses");
    fs::write(out_dir.join(houses_file_name("us", "normal")), old_houses).expect("old whole");

    let payload = sample_pricebook_json();
    let extras = sample_extras_json();
    let horde_for_server = horde.clone();
    // Pass one and two each make five requests: pricebook, extras, and the three houses.
    let (base_url, _recorded, handle) = spawn_mock_server(10, move |_idx, req| {
        let not_modified = req.headers.contains_key("if-none-match");
        if req.method_path.starts_with("GET /v1/exports/extras") {
            return mock_json("200 OK", Some(FORMAT_EXTRAS_ETAG), extras.clone());
        }
        if req.method_path.contains("external_key") {
            return mock_json("200 OK", Some(FORMAT_SERIES_ETAG), payload.clone());
        }
        if req.method_path.contains("faction=horde") {
            return if not_modified {
                mock_json("304 Not Modified", Some(FORMAT_HOUSE_ETAG), Vec::new())
            } else {
                mock_json("200 OK", Some(FORMAT_HOUSE_ETAG), horde_for_server.clone())
            };
        }
        mock_json(
            "404 Not Found",
            None,
            br#"{"error":{"code":"series_not_found","message":"No series."}}"#.to_vec(),
        )
    });

    let first = run_horde_pass(&base_url, &out_dir);
    let whole_path = out_dir.join(houses_file_name("us", "normal"));
    let addon_houses = fs::read_to_string(out_dir.join(HOUSES_FILENAME)).expect("addon houses");
    let whole = fs::read_to_string(&whole_path).expect("whole houses");
    assert!(addon_houses.contains("    horde = {\n"), "{addon_houses}");
    assert!(
        addon_houses.contains("      packed = true,\n"),
        "{addon_houses}"
    );
    assert!(whole.contains("      packed = true,\n"), "{whole}");
    assert!(!whole.contains("[2589] = { 120, 150 }"));
    let rewritten = log_line(&first, "addon_files_rewritten");
    let files = rewritten["context"]["files"].to_string();
    assert!(files.contains(HOUSES_FILENAME), "{files}");
    assert!(files.contains(&houses_file_name("us", "normal")), "{files}");
    assert_eq!(load_etag_state(&out_dir).expect("state").addon_format, 2);

    let second = run_horde_pass(&base_url, &out_dir);
    handle.join().expect("server thread");
    assert!(!second.contains("addon_files_rewritten"), "{second}");
    assert_eq!(
        fs::read_to_string(out_dir.join(HOUSES_FILENAME)).expect("addon houses"),
        addon_houses
    );
    let _ = fs::remove_dir_all(out_dir.parent().expect("parent"));
}
