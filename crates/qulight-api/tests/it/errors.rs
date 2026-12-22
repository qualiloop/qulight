//! Store failures: the client learns that something failed, not the server's file paths
//! or object store messages; a failed export does not look complete.

#![allow(
    clippy::expect_used,
    clippy::unwrap_used,
    clippy::panic,
    clippy::cast_precision_loss,
    reason = "test code fails loudly"
)]

use crate::common;

use std::path::Path;

use common::{Conv, T0, conversation, engine, get, id16};
use qulight_api::Api;
use qulight_store::record::to_hex;

/// Flips bytes in the middle of every part file under `dir`, so reading them fails its
/// checksum. The store keeps the files open; they stay writable for others.
fn damage_parts(dir: &Path) -> usize {
    let mut n = 0;
    let mut stack = vec![dir.to_path_buf()];
    while let Some(d) = stack.pop() {
        for e in std::fs::read_dir(&d).unwrap() {
            let p = e.unwrap().path();
            if p.is_dir() {
                stack.push(p);
            } else if p
                .file_stem()
                .and_then(|s| s.to_str())
                .is_some_and(|s| s.starts_with("part-"))
                && p.extension().is_some_and(|e| e == "pls")
            {
                let mut b = std::fs::read(&p).unwrap();
                let mid = b.len() / 2;
                for x in &mut b[mid - 64..mid + 64] {
                    *x ^= 0x5a;
                }
                std::fs::write(&p, b).unwrap();
                n += 1;
            }
        }
    }
    n
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_store_error_does_not_show_server_details() {
    let dir = tempfile::tempdir().unwrap();
    let engine = engine(dir.path());
    engine
        .append(
            1,
            T0,
            conversation(&Conv {
                turns: 4,
                pad: 4_000,
                ..Conv::default()
            }),
        )
        .unwrap();
    engine.flush().unwrap();
    assert!(damage_parts(dir.path()) > 0);
    let api = Api::new(engine);
    let tid = to_hex(&id16(1, 7));
    let (status, _, body) = get(&api, &format!("/api/v1/traces/{tid}")).await;
    let text = String::from_utf8_lossy(&body);
    assert_eq!(status, 500, "{text}");
    let store_dir = dir.path().join("store");
    for secret in [store_dir.to_string_lossy().as_ref(), "part-", ".pls", "CRC"] {
        assert!(
            !text.contains(secret),
            "the answer shows '{secret}': {text}"
        );
    }
    let v: serde_json::Value = serde_json::from_slice(&body).unwrap();
    let message = v["error"]["message"].as_str().unwrap();
    assert!(message.contains("error id "), "{message}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_failed_export_does_not_look_complete() {
    let dir = tempfile::tempdir().unwrap();
    let engine = engine(dir.path());
    // Two days: the older one exports first and is fine, the newer one is damaged.
    for (trace, day) in [(2, 1), (1, 0)] {
        let start = T0 + day * 86_400 * common::SEC + 3600 * common::SEC;
        engine
            .append(
                1,
                start,
                conversation(&Conv {
                    trace,
                    start,
                    pad: 20_000,
                    ..Conv::default()
                }),
            )
            .unwrap();
        engine.flush().unwrap();
        if day == 1 {
            assert!(damage_parts(dir.path()) > 0);
        }
    }
    let api = Api::new(engine);
    let r = api
        .handle(
            Some(&common::caller()),
            "/api/v1/export",
            "from=2026-12-01&to=2026-12-03",
        )
        .await;
    assert_eq!(r.status, 200);
    let qulight_api::Body::Stream(mut s) = r.body else {
        panic!("an export streams")
    };
    let mut bytes = 0;
    let mut cut = false;
    while let Some(c) = s.next().await {
        match c {
            Ok(b) => bytes += b.len(),
            Err(_) => cut = true,
        }
    }
    assert!(bytes > 0, "the older day was sent");
    assert!(cut, "the export ended as if complete");

    // A whole export ends cleanly.
    let r = api
        .handle(
            Some(&common::caller()),
            "/api/v1/export",
            "from=2026-12-01&to=2026-12-02",
        )
        .await;
    let qulight_api::Body::Stream(mut s) = r.body else {
        panic!("an export streams")
    };
    while let Some(c) = s.next().await {
        c.expect("a whole export has no error");
    }
}
