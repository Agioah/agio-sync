//! The size of every body the app reads from the Vault is capped, also after gzip decompression. The answers here are
//! synthetic and come from a local stub server; nothing is sent to a real Vault.

mod common;

use agio_sync_core::api::{ApiError, PricebookClient, PricebookQuery};
use agio_sync_core::bridge::BridgeClient;
use agio_sync_core::config::SecretToken;
use agio_sync_core::http::{MAX_DATA_BYTES, MAX_MANIFEST_BYTES};
use agio_sync_core::logging::TraceContext;
use common::{spawn_raw_stub, RawCanned};
use flate2::{write::GzEncoder, Compression};
use std::io::Write;

const TOKEN: &str = "agd.synthetic-token";

fn gzip(bytes: &[u8]) -> Vec<u8> {
    let mut encoder = GzEncoder::new(Vec::new(), Compression::default());
    encoder.write_all(bytes).expect("compresses");
    encoder.finish().expect("finishes")
}

#[test]
fn a_manifest_one_byte_over_its_limit_is_refused_and_nothing_is_used() {
    let body = vec![b' '; MAX_MANIFEST_BYTES as usize + 1];
    let (base, _rx) = spawn_raw_stub(vec![RawCanned {
        head: "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\n".to_owned(),
        body,
    }]);
    let client = BridgeClient::new(base).expect("client");
    let err = client
        .fetch_manifest_traced(TOKEN, "synthetic-machine", &TraceContext::new())
        .expect_err("too large");
    assert!(
        matches!(err, ApiError::TooLarge { limit } if limit == MAX_MANIFEST_BYTES),
        "{err:?}"
    );
    assert!(!err.to_string().contains(TOKEN));
}

#[test]
fn a_pricebook_that_expands_past_its_limit_after_gzip_is_refused() {
    // 64 MiB of zeros plus one byte: a few hundred KiB on the wire, one byte over the data limit once inflated.
    let inflated = vec![0u8; MAX_DATA_BYTES as usize + 1];
    let wire = gzip(&inflated);
    assert!(
        wire.len() < (MAX_DATA_BYTES as usize) / 16,
        "the test must compress well"
    );
    let (base, _rx) = spawn_raw_stub(vec![RawCanned {
        head: "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Encoding: gzip\r\n"
            .to_owned(),
        body: wire,
    }]);
    let client =
        PricebookClient::new(base, SecretToken::new(TOKEN).expect("token")).expect("client");
    let query = PricebookQuery {
        region: "us",
        ruleset: "normal",
        faction: "horde",
        external_key: "",
    };
    let err = client
        .get_pricebook(&query, None, &TraceContext::new())
        .expect_err("too large after gzip");
    assert!(
        matches!(err, ApiError::TooLarge { limit } if limit == MAX_DATA_BYTES),
        "{err:?}"
    );
}

#[test]
fn an_error_answer_with_a_huge_body_keeps_its_status_and_no_text() {
    let body = vec![b'x'; 2 * 1024 * 1024];
    let (base, _rx) = spawn_raw_stub(vec![RawCanned {
        head: "HTTP/1.1 500 Internal Server Error\r\nContent-Type: application/json\r\n".to_owned(),
        body,
    }]);
    let client = BridgeClient::new(base).expect("client");
    let err = client
        .fetch_manifest_traced(TOKEN, "synthetic-machine", &TraceContext::new())
        .expect_err("server error");
    assert!(
        matches!(
            err,
            ApiError::HttpStatus {
                status: 500,
                code: None,
                ..
            }
        ),
        "{err:?}"
    );
}

#[test]
fn one_unsafe_name_in_the_manifest_stops_the_pass_before_any_write() {
    use agio_sync_core::bridge::ManifestOut;
    use agio_sync_core::download_choice::HouseChoice;
    use agio_sync_core::writer::houses_file_name;
    // The houses file comes first in the manifest, the unsafe name after it: the houses file must not be written either.
    let houses = houses_file_name("us", "normal");
    let body = format!(
        r#"{{"schema":"agio_vault.manifest","schema_version":1,"updated_at":"2026-12-25T10:00:00Z","files":[
            {{"name":"{houses}","sha256":"00","size":1}},
            {{"name":"CON.lua","sha256":"00","size":1}}]}}"#
    );
    let manifest: ManifestOut = serde_json::from_str(&body).expect("manifest");
    // No request is made: the names are checked first, and the stub address is never used.
    let client = BridgeClient::new("http://127.0.0.1:9").expect("client");
    let out = std::env::temp_dir().join(format!("agio-limits-names-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&out);
    std::fs::create_dir_all(&out).expect("out dir");
    let err = client
        .sync_target_from_manifest_traced(
            TOKEN,
            "synthetic-machine",
            &out,
            "us",
            "normal",
            "horde",
            HouseChoice::default(),
            &manifest,
            &TraceContext::new(),
        )
        .expect_err("the unsafe name is refused");
    assert!(err.to_string().contains("CON.lua"), "{err:?}");
    let written: Vec<_> = std::fs::read_dir(&out).expect("read").collect();
    assert!(written.is_empty(), "nothing was written: {written:?}");
    let _ = std::fs::remove_dir_all(&out);
}
