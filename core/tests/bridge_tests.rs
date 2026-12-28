//! Bridge requests against a local stub server: the version and channel headers, the parsed app release, the W3C
//! `traceparent` of every request, and the sha256 check of the pricebook downloads. Only fake values are used.

mod common;

use agio_sync_core::api::ApiError;
use agio_sync_core::bridge::{
    sha256_hex, BridgeClient, HousesSyncReport, ManifestFile, ManifestOut,
};
use agio_sync_core::download_choice::HouseChoice;
use agio_sync_core::layout::{HOUSES_FOLDER, PRICES_FOLDER, PRICES_TOC};
use agio_sync_core::logging::{Logger, TraceContext};
use agio_sync_core::realms::{
    realm_active_cache_path, realm_cache_dir, slot_file_name, RealmSpec, RealmSyncStatus,
    REALMS_FOLDER, REALMS_TOC, SLOT_PLACEHOLDER,
};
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

#[test]
fn sync_realms_downloads_caches_places_slots_and_handles_missing_and_failed_realms() {
    let us_houses: &'static str = "-- generated\nlocal _, ns = ...\nlocal book = {\n  region = \"us\",\n  houses = {\n    horde = {\n      data = { [1] = \"10\" },\n    },\n    alliance = {\n      data = { [1] = \"20\" },\n    },\n  },\n}\nns.PricebookHouses = book\n";
    let us_active: &'static str = "-- active us horde\n";
    let eu_houses: &'static str = "-- generated\nlocal _, ns = ...\nlocal book = {\n  region = \"eu\",\n  houses = {\n    alliance = {\n      data = { [2] = \"30\" },\n    },\n  },\n}\nns.PricebookHouses = book\n";
    let eu_active: &'static str = "-- active eu alliance\n";
    let extras: &'static str = "-- extras\n";

    let root = temp_test_dir("multi_realm");
    let addons = root.join("AddOns");
    let agio = addons.join("Agio");
    let prices = addons.join(PRICES_FOLDER);
    let houses_dir = addons.join(HOUSES_FOLDER);
    let realms_dir = addons.join(REALMS_FOLDER);
    let cache = root.join("cache");

    fs::create_dir_all(&agio).expect("agio");
    fs::create_dir_all(&prices).expect("prices");
    fs::create_dir_all(&houses_dir).expect("houses");
    fs::create_dir_all(&realms_dir).expect("realms");
    fs::write(prices.join(PRICES_TOC), "").expect("prices toc");
    fs::write(realms_dir.join(REALMS_TOC), "").expect("realms toc");
    // Stale realm directory that should be pruned.
    fs::create_dir_all(realm_cache_dir(&cache, "kr", "normal")).expect("stale cache");

    let manifest = ManifestOut {
        schema: "agio_vault.manifest".to_owned(),
        schema_version: 1,
        updated_at: "2026-12-28T10:00:00Z".to_owned(),
        files: vec![
            ManifestFile {
                name: "pricebook_extras.lua".to_owned(),
                sha256: sha256_hex(extras.as_bytes()),
                size: extras.len() as u64,
            },
            ManifestFile {
                name: "pricebook_houses_us_normal.lua".to_owned(),
                sha256: sha256_hex(us_houses.as_bytes()),
                size: us_houses.len() as u64,
            },
            ManifestFile {
                name: "pricebook_us_normal_horde_blizzard_2_114.lua".to_owned(),
                sha256: sha256_hex(us_active.as_bytes()),
                size: us_active.len() as u64,
            },
            ManifestFile {
                name: "pricebook_houses_eu_pvp.lua".to_owned(),
                sha256: sha256_hex(eu_houses.as_bytes()),
                size: eu_houses.len() as u64,
            },
            ManifestFile {
                name: "pricebook_eu_pvp_alliance_blizzard_1_110.lua".to_owned(),
                sha256: sha256_hex(eu_active.as_bytes()),
                size: eu_active.len() as u64,
            },
            ManifestFile {
                name: "pricebook_houses_tw_normal.lua".to_owned(),
                sha256: sha256_hex(b"expected"),
                size: 8,
            },
        ],
        app: None,
        access: None,
    };

    // Order: extras, us_houses, us_active, eu_houses, eu_active, tw_houses (500 error).
    let (base, _rx) = spawn_stub(vec![
        Canned {
            status: 200,
            body: extras,
        },
        Canned {
            status: 200,
            body: us_houses,
        },
        Canned {
            status: 200,
            body: us_active,
        },
        Canned {
            status: 200,
            body: eu_houses,
        },
        Canned {
            status: 200,
            body: eu_active,
        },
        Canned {
            status: 500,
            body: "boom",
        },
    ]);

    let realms = vec![
        RealmSpec {
            region: "us".to_owned(),
            ruleset: "normal".to_owned(),
            faction: "horde".to_owned(),
            factions: vec!["horde".to_owned()],
            primary: true,
        },
        RealmSpec {
            region: "eu".to_owned(),
            ruleset: "pvp".to_owned(),
            faction: "alliance".to_owned(),
            factions: vec!["alliance".to_owned()],
            primary: false,
        },
        RealmSpec {
            region: "tw".to_owned(),
            ruleset: "normal".to_owned(),
            faction: "horde".to_owned(),
            factions: vec!["horde".to_owned()],
            primary: false,
        },
        RealmSpec {
            region: "au".to_owned(),
            ruleset: "normal".to_owned(),
            faction: "alliance".to_owned(),
            factions: vec!["alliance".to_owned()],
            primary: false,
        },
    ];

    let client = BridgeClient::new(base)
        .expect("client")
        .with_logger(Logger::with_writer(Box::new(std::io::sink())));
    let report = client
        .sync_realms_from_manifest_traced(
            "synthetic-token",
            "synthetic-machine",
            &agio,
            &cache,
            &realms,
            ("us", "normal"),
            "horde",
            HouseChoice::ALL,
            &manifest,
            &TraceContext::new(),
        )
        .expect("multi-realm sync");

    assert_eq!(report.results.len(), 4);
    assert_eq!(report.results[0].status, RealmSyncStatus::Ok);
    assert!(report.results[0].changed);
    assert_eq!(report.results[1].status, RealmSyncStatus::Ok);
    assert!(report.results[1].changed);
    assert_eq!(report.results[2].status, RealmSyncStatus::Failed);
    assert!(!report.results[2].changed);
    assert!(report.results[2].error.is_some());
    assert_eq!(report.results[3].status, RealmSyncStatus::Missing);
    assert!(!report.results[3].changed);
    assert_eq!(report.total_changed, 3);
    assert!(report.placement.current_ok);
    assert!(report.placement.any_written);
    assert!(report.placement.errors.is_empty());
    assert_eq!(
        report.current_houses,
        Some(HousesSyncReport {
            changed: true,
            bytes: us_houses.len(),
            houses: 2,
        })
    );

    assert!(!realm_cache_dir(&cache, "kr", "normal").exists());
    assert_eq!(
        fs::read_to_string(prices.join("pricebook_extras.lua")).expect("extras"),
        extras
    );
    assert_eq!(
        fs::read_to_string(prices.join("pricebook_active.lua")).expect("active"),
        us_active
    );
    let slot1 = fs::read_to_string(realms_dir.join(slot_file_name(1))).expect("slot1");
    assert!(slot1.contains("ns.PricebookRealms[1] = book"));
    assert_eq!(
        fs::read_to_string(realms_dir.join(slot_file_name(2))).expect("slot2"),
        SLOT_PLACEHOLDER
    );
    assert_eq!(
        fs::read_to_string(realms_dir.join(slot_file_name(3))).expect("slot3"),
        SLOT_PLACEHOLDER
    );

    // Second pass with 2 realms (unchanged checksums) downloads zero files and keeps placeholders in slots 2 & 3.
    let (base2, rx2) = spawn_stub(vec![]);
    let client2 = BridgeClient::new(base2)
        .expect("client2")
        .with_logger(Logger::with_writer(Box::new(std::io::sink())));
    let two_realms = realms[..2].to_vec();
    let report2 = client2
        .sync_realms_from_manifest_traced(
            "synthetic-token",
            "synthetic-machine",
            &agio,
            &cache,
            &two_realms,
            ("us", "normal"),
            "horde",
            HouseChoice::ALL,
            &manifest,
            &TraceContext::new(),
        )
        .expect("second pass");
    assert_eq!(report2.total_changed, 0);
    assert!(report2.results.iter().all(|r| !r.changed));
    assert!(report2.placement.current_ok);
    assert!(!report2.placement.any_written);
    assert_eq!(
        report2.current_houses,
        Some(HousesSyncReport {
            changed: false,
            bytes: us_houses.len(),
            houses: 2,
        })
    );
    assert!(rx2.try_recv().is_err(), "no HTTP requests on cached pass");
    assert_eq!(
        fs::read_to_string(realms_dir.join(slot_file_name(2))).expect("slot2"),
        SLOT_PLACEHOLDER
    );
    assert_eq!(
        fs::read_to_string(realms_dir.join(slot_file_name(3))).expect("slot3"),
        SLOT_PLACEHOLDER
    );

    let _ = fs::remove_dir_all(&root);
}

#[test]
fn sync_realms_pass_level_errors_stop_loop_and_place_cached_realms() {
    let us_houses: &'static str = "-- generated\nlocal _, ns = ...\nlocal book = {\n  region = \"us\",\n  ruleset = \"normal\",\n  houses = {\n    horde = {\n      data = { [1] = \"10\" },\n    },\n  },\n}\nns.PricebookHouses = book\n";
    let us_active: &'static str = "-- active us horde\n";
    let eu_houses: &'static str = "-- eu\n";
    let tw_houses: &'static str = "-- tw\n";

    let manifest = ManifestOut {
        schema: "agio_vault.manifest".to_owned(),
        schema_version: 1,
        updated_at: "2026-12-28T10:00:00Z".to_owned(),
        files: vec![
            ManifestFile {
                name: "pricebook_houses_us_normal.lua".to_owned(),
                sha256: sha256_hex(us_houses.as_bytes()),
                size: us_houses.len() as u64,
            },
            ManifestFile {
                name: "pricebook_us_normal_horde_blizzard_2_114.lua".to_owned(),
                sha256: sha256_hex(us_active.as_bytes()),
                size: us_active.len() as u64,
            },
            ManifestFile {
                name: "pricebook_houses_eu_pvp.lua".to_owned(),
                sha256: sha256_hex(eu_houses.as_bytes()),
                size: eu_houses.len() as u64,
            },
            ManifestFile {
                name: "pricebook_houses_tw_normal.lua".to_owned(),
                sha256: sha256_hex(tw_houses.as_bytes()),
                size: tw_houses.len() as u64,
            },
        ],
        app: None,
        access: None,
    };

    let realms = vec![
        RealmSpec {
            region: "us".to_owned(),
            ruleset: "normal".to_owned(),
            faction: "horde".to_owned(),
            factions: vec!["horde".to_owned()],
            primary: true,
        },
        RealmSpec {
            region: "eu".to_owned(),
            ruleset: "pvp".to_owned(),
            faction: "alliance".to_owned(),
            factions: vec!["alliance".to_owned()],
            primary: false,
        },
        RealmSpec {
            region: "tw".to_owned(),
            ruleset: "normal".to_owned(),
            faction: "horde".to_owned(),
            factions: vec!["horde".to_owned()],
            primary: false,
        },
    ];

    let cases: [(&str, Canned); 4] = [
        (
            "guest_limit",
            Canned {
                status: 429,
                body: r#"{"error":"guest_limit_reached","access":{"next_fetch_at":"2026-12-28T12:00:00Z"}}"#,
            },
        ),
        (
            "update_required",
            Canned {
                status: 426,
                body: r#"{"error":"update_required","latest_version":"0.13.0"}"#,
            },
        ),
        (
            "unauthorized",
            Canned {
                status: 401,
                body: r#"{"error":{"code":"unauthorized","message":"Unauthorized."}}"#,
            },
        ),
        (
            "device_revoked",
            Canned {
                status: 403,
                body: r#"{"error":"device_revoked"}"#,
            },
        ),
    ];

    for (label, err_canned) in cases {
        let root = temp_test_dir(&format!("pass_err_{label}"));
        let agio = root.join("AddOns").join("Agio");
        let cache = root.join("cache");
        fs::create_dir_all(&agio).expect("agio");

        let (base, rx) = spawn_stub(vec![
            Canned {
                status: 200,
                body: us_houses,
            },
            Canned {
                status: 200,
                body: us_active,
            },
            err_canned,
        ]);

        let client = BridgeClient::new(base)
            .expect("client")
            .with_logger(Logger::with_writer(Box::new(std::io::sink())));
        let err = client
            .sync_realms_from_manifest_traced(
                "synthetic-token",
                "synthetic-machine",
                &agio,
                &cache,
                &realms,
                ("us", "normal"),
                "horde",
                HouseChoice::ALL,
                &manifest,
                &TraceContext::new(),
            )
            .expect_err("pass-level error must return Err");

        match label {
            "guest_limit" => assert!(matches!(err, ApiError::GuestLimit { .. }), "{err:?}"),
            "update_required" => {
                assert!(matches!(err, ApiError::UpdateRequired { .. }), "{err:?}")
            }
            "unauthorized" => assert_eq!(err.status_code(), Some(401), "{err:?}"),
            "device_revoked" => assert!(err.is_device_revoked(), "{err:?}"),
            _ => unreachable!(),
        }

        // Only 3 HTTP requests happened (us_houses, us_active, eu_houses); tw_houses was never requested.
        assert!(rx.try_recv().is_ok());
        assert!(rx.try_recv().is_ok());
        assert!(rx.try_recv().is_ok());
        assert!(
            rx.try_recv().is_err(),
            "{label}: loop must stop after error"
        );

        // Realm cached before the error was still placed into the addon folder.
        assert_eq!(
            fs::read_to_string(agio.join("pricebook_active.lua")).expect("placed active"),
            us_active
        );
        assert!(agio.join("pricebook_houses.lua").is_file());

        let _ = fs::remove_dir_all(&root);
    }
}

#[test]
fn sync_realms_extras_failure_logs_warning_and_continues_realms() {
    let us_houses: &'static str = "-- generated\nlocal _, ns = ...\nlocal book = {\n  region = \"us\",\n  ruleset = \"normal\",\n  houses = {\n    horde = {\n      data = { [1] = \"10\" },\n    },\n  },\n}\nns.PricebookHouses = book\n";
    let us_active: &'static str = "-- active us horde\n";
    let old_extras = "-- previous extras\n";

    let root = temp_test_dir("extras_warn");
    let agio = root.join("AddOns").join("Agio");
    let cache = root.join("cache");
    fs::create_dir_all(&agio).expect("agio");
    fs::write(agio.join("pricebook_extras.lua"), old_extras).expect("old extras");

    let manifest = ManifestOut {
        schema: "agio_vault.manifest".to_owned(),
        schema_version: 1,
        updated_at: "2026-12-28T10:00:00Z".to_owned(),
        files: vec![
            ManifestFile {
                name: "pricebook_extras.lua".to_owned(),
                sha256: sha256_hex(b"-- new extras\n"),
                size: 14,
            },
            ManifestFile {
                name: "pricebook_houses_us_normal.lua".to_owned(),
                sha256: sha256_hex(us_houses.as_bytes()),
                size: us_houses.len() as u64,
            },
            ManifestFile {
                name: "pricebook_us_normal_horde_blizzard_2_114.lua".to_owned(),
                sha256: sha256_hex(us_active.as_bytes()),
                size: us_active.len() as u64,
            },
        ],
        app: None,
        access: None,
    };

    let (base, _rx) = spawn_stub(vec![
        Canned {
            status: 500,
            body: "extras down",
        },
        Canned {
            status: 200,
            body: us_houses,
        },
        Canned {
            status: 200,
            body: us_active,
        },
    ]);

    let buf = Arc::new(Mutex::new(Vec::new()));
    let client = BridgeClient::new(base)
        .expect("client")
        .with_logger(Logger::with_writer(Box::new(SharedBuffer(Arc::clone(
            &buf,
        )))));
    let realms = vec![RealmSpec {
        region: "us".to_owned(),
        ruleset: "normal".to_owned(),
        faction: "horde".to_owned(),
        factions: vec!["horde".to_owned()],
        primary: true,
    }];

    let report = client
        .sync_realms_from_manifest_traced(
            "synthetic-token",
            "synthetic-machine",
            &agio,
            &cache,
            &realms,
            ("us", "normal"),
            "horde",
            HouseChoice::ALL,
            &manifest,
            &TraceContext::new(),
        )
        .expect("extras 500 must not fail realms");

    assert_eq!(report.results.len(), 1);
    assert_eq!(report.results[0].status, RealmSyncStatus::Ok);
    assert!(report.results[0].changed);
    assert_eq!(report.total_changed, 1);
    assert_eq!(
        fs::read_to_string(agio.join("pricebook_extras.lua")).expect("kept extras"),
        old_extras
    );
    assert_eq!(
        fs::read_to_string(agio.join("pricebook_active.lua")).expect("active"),
        us_active
    );

    let logs = String::from_utf8(buf.lock().expect("logs").clone()).expect("utf8");
    assert!(logs.contains(r#""level":"warn""#), "{logs}");
    assert!(logs.contains(r#""message":"extras_sync_failed""#), "{logs}");

    let _ = fs::remove_dir_all(&root);
}

#[test]
fn sync_realms_caches_all_configured_factions_for_realm() {
    let us_houses: &'static str = "-- generated\nlocal _, ns = ...\nlocal book = {\n  region = \"us\",\n  ruleset = \"normal\",\n  houses = {\n    horde = {\n      data = { [1] = \"10\" },\n    },\n    alliance = {\n      data = { [1] = \"20\" },\n    },\n  },\n}\nns.PricebookHouses = book\n";
    let us_horde: &'static str = "-- active us horde\n";
    let us_alliance: &'static str = "-- active us alliance\n";

    let root = temp_test_dir("multi_faction");
    let agio = root.join("AddOns").join("Agio");
    let cache = root.join("cache");
    fs::create_dir_all(&agio).expect("agio");

    let manifest = ManifestOut {
        schema: "agio_vault.manifest".to_owned(),
        schema_version: 1,
        updated_at: "2026-12-28T10:00:00Z".to_owned(),
        files: vec![
            ManifestFile {
                name: "pricebook_houses_us_normal.lua".to_owned(),
                sha256: sha256_hex(us_houses.as_bytes()),
                size: us_houses.len() as u64,
            },
            ManifestFile {
                name: "pricebook_us_normal_horde_blizzard_2_114.lua".to_owned(),
                sha256: sha256_hex(us_horde.as_bytes()),
                size: us_horde.len() as u64,
            },
            ManifestFile {
                name: "pricebook_us_normal_alliance_blizzard_1_110.lua".to_owned(),
                sha256: sha256_hex(us_alliance.as_bytes()),
                size: us_alliance.len() as u64,
            },
        ],
        app: None,
        access: None,
    };

    let (base, _rx) = spawn_stub(vec![
        Canned {
            status: 200,
            body: us_houses,
        },
        Canned {
            status: 200,
            body: us_horde,
        },
        Canned {
            status: 200,
            body: us_alliance,
        },
    ]);

    let realms = vec![RealmSpec {
        region: "us".to_owned(),
        ruleset: "normal".to_owned(),
        faction: "horde".to_owned(),
        factions: vec![
            "horde".to_owned(),
            "alliance".to_owned(),
            "horde".to_owned(),
        ],
        primary: true,
    }];

    let client = BridgeClient::new(base)
        .expect("client")
        .with_logger(Logger::with_writer(Box::new(std::io::sink())));
    let report = client
        .sync_realms_from_manifest_traced(
            "synthetic-token",
            "synthetic-machine",
            &agio,
            &cache,
            &realms,
            ("us", "normal"),
            "horde",
            HouseChoice::ALL,
            &manifest,
            &TraceContext::new(),
        )
        .expect("multi-faction sync");

    assert_eq!(report.results[0].status, RealmSyncStatus::Ok);
    assert!(report.results[0].changed);
    assert_eq!(
        fs::read_to_string(realm_active_cache_path(&cache, "us", "normal", "horde"))
            .expect("horde cache"),
        us_horde
    );
    assert_eq!(
        fs::read_to_string(realm_active_cache_path(&cache, "us", "normal", "alliance"))
            .expect("alliance cache"),
        us_alliance
    );
    assert_eq!(
        fs::read_to_string(agio.join("pricebook_active.lua")).expect("active"),
        us_horde
    );

    // Second pass with alliance active uses cache without any HTTP calls.
    let (base2, rx2) = spawn_stub(vec![]);
    let client2 = BridgeClient::new(base2)
        .expect("client2")
        .with_logger(Logger::with_writer(Box::new(std::io::sink())));
    let report2 = client2
        .sync_realms_from_manifest_traced(
            "synthetic-token",
            "synthetic-machine",
            &agio,
            &cache,
            &realms,
            ("us", "normal"),
            "alliance",
            HouseChoice::ALL,
            &manifest,
            &TraceContext::new(),
        )
        .expect("cached alliance swap");

    assert!(!report2.results[0].changed);
    assert!(report2.placement.any_written);
    assert!(rx2.try_recv().is_err(), "no HTTP requests on cached swap");
    assert_eq!(
        fs::read_to_string(agio.join("pricebook_active.lua")).expect("swapped active"),
        us_alliance
    );

    let _ = fs::remove_dir_all(&root);
}
