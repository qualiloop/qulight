//! `qulight-demo`: the server starts with made-up data that the query API reads back, in
//! its own folder.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    reason = "test code fails loudly"
)]

use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;

use bytes::Bytes;
use http::{Request, StatusCode};
use http_body_util::{BodyExt, Empty};
use hyper_util::client::legacy::Client;
use hyper_util::rt::TokioExecutor;
use qulight_demo::{self as demo, DemoOpts, MARKER_FILE, Mode};
use serde_json::Value as Json;

async fn get(addr: SocketAddr, path: &str) -> Json {
    let client = Client::builder(TokioExecutor::new()).build_http::<Empty<Bytes>>();
    let req = Request::get(format!("http://{addr}{path}"))
        .body(Empty::new())
        .unwrap();
    let resp = client.request(req).await.unwrap();
    assert_eq!(resp.status(), StatusCode::OK, "{path}");
    let body = resp.into_body().collect().await.unwrap().to_bytes();
    serde_json::from_slice(&body).unwrap()
}

fn rows(v: &Json) -> &Vec<Json> {
    v["data"].as_array().expect("data array")
}

fn groups(v: &Json) -> &Vec<Json> {
    v["groups"].as_array().expect("groups array")
}

fn opts(dir: &std::path::Path) -> DemoOpts {
    DemoOpts {
        mode: Mode::Own {
            data_dir: dir.to_path_buf(),
            listen: "127.0.0.1:0".parse().unwrap(),
            port_fallback: false,
            keep: false,
        },
        spans: 3_000,
        days: 3,
        text_scale: 25,
    }
}

/// Codex prompts read as prompts in most sessions (Codex sends "[REDACTED]" for them when
/// it is not told to log prompts).
async fn check_codex_prompts(addr: SocketAddr) {
    let codex = get(addr, "/api/v1/sessions?limit=200&source=codex-cli").await;
    let (mut shown, mut hidden) = (0, 0);
    for s in rows(&codex) {
        let id = s["session_id"].as_str().unwrap();
        let view = get(addr, &format!("/api/v1/sessions/{id}"))
            .await
            .to_string();
        if view.contains("[REDACTED]") {
            hidden += 1;
        } else {
            shown += 1;
        }
    }
    assert!(shown > 4 * hidden, "{shown} shown, {hidden} hidden");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn demo_fills_every_list_in_its_own_folder() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path().join("qulight-demo");
    let stop = Arc::new(AtomicBool::new(false));
    let o = opts(&dir);
    let d = demo::start(&o).await.unwrap();
    assert!(!d.kept);
    let addr = d.running.http_addr().unwrap();
    assert!(addr.ip().is_loopback());
    let f = tokio::task::spawn_blocking(d.fill_job(&o, Arc::clone(&stop)))
        .await
        .unwrap()
        .unwrap();
    assert!(f.spans + f.log_records >= 3_000, "{f:?}");
    assert!(f.sessions > 20, "{f:?}");
    assert!(f.metric_points > 0, "{f:?}");

    let traces = get(addr, "/api/v1/traces?limit=500").await;
    assert!(rows(&traces).len() > 50, "{traces}");
    let sessions = get(addr, "/api/v1/sessions?limit=500").await;
    assert!(rows(&sessions).len() > 20, "{sessions}");
    let errors = get(addr, "/api/v1/traces?status=error").await;
    assert!(!rows(&errors).is_empty(), "no failed traces");

    // Usage across days, models and sources, coding agents included.
    let by_day = get(addr, "/api/v1/usage?group_by=day").await;
    assert!(groups(&by_day).len() >= 3, "{by_day}");
    let by_model = get(addr, "/api/v1/usage?group_by=model").await;
    let models: Vec<&str> = groups(&by_model)
        .iter()
        .filter_map(|r| r["key"].as_str())
        .collect();
    // Codex CLI, Gemini CLI, Claude Code or the Anthropic SDK, the OpenAI SDK.
    assert!(models.contains(&"gpt-5-codex"), "{models:?}");
    for prefix in ["gemini-", "claude-", "gpt-4"] {
        assert!(
            models.iter().any(|m| m.starts_with(prefix)),
            "no {prefix} model in {models:?}"
        );
    }
    let by_source = get(addr, "/api/v1/usage?group_by=source").await;
    let sources: Vec<&str> = groups(&by_source)
        .iter()
        .filter_map(|r| r["key"].as_str())
        .filter(|k| !k.is_empty())
        .collect();
    assert!(sources.len() >= 4, "{sources:?}");
    assert!(
        by_model["total"]["cost_usd"].as_f64().unwrap() > 0.0,
        "{by_model}"
    );
    // Gemini calls use models the bundled price table knows, so they cost something.
    for g in groups(&by_model) {
        let key = g["key"].as_str().unwrap_or("");
        if key.starts_with("gemini-") {
            assert!(g["cost_usd"].as_f64().unwrap_or(0.0) > 0.0, "{g}");
        }
    }

    check_codex_prompts(addr).await;

    // The newest traces are not all from one session.
    let newest = get(addr, "/api/v1/traces?limit=25").await;
    let sessions: std::collections::BTreeSet<&str> = rows(&newest)
        .iter()
        .map(|r| {
            r["session_id"]
                .as_str()
                .unwrap_or(r["trace_id"].as_str().unwrap())
        })
        .collect();
    assert!(sessions.len() >= 8, "{sessions:?}");

    // Days before today get sealed (three days back from now cover three or four UTC
    // days), and the lists answer the same from the day digests.
    let (sealed, _) = tokio::task::spawn_blocking(d.seal_job(f.first_day, Arc::clone(&stop)))
        .await
        .unwrap()
        .unwrap();
    assert!(sealed >= 2, "{sealed}");
    let after = get(addr, "/api/v1/traces?limit=500").await;
    assert_eq!(rows(&after).len(), rows(&traces).len());
    let usage_after = get(addr, "/api/v1/usage?group_by=model").await;
    assert_eq!(usage_after["total"], by_model["total"]);

    // Everything is in the demo folder, which is marked as one.
    assert!(dir.join(MARKER_FILE).is_file());
    assert!(dir.join("catalog.db").is_file());
    assert!(dir.join("wal").is_dir());
    assert!(dir.join("store").is_dir());
    let outside: Vec<_> = std::fs::read_dir(tmp.path())
        .unwrap()
        .map(|e| e.unwrap().file_name())
        .collect();
    assert_eq!(outside, vec![std::ffi::OsString::from("qulight-demo")]);
    d.running.shutdown().await;

    // --keep reuses the data and makes nothing new.
    let mut keep = opts(&dir);
    if let Mode::Own { keep: k, .. } = &mut keep.mode {
        *k = true;
    }
    let d = demo::start(&keep).await.unwrap();
    assert!(d.kept);
    let addr = d.running.http_addr().unwrap();
    let again = get(addr, "/api/v1/traces?limit=500").await;
    assert_eq!(rows(&again).len(), rows(&traces).len());
    d.running.shutdown().await;
}

#[tokio::test]
async fn demo_refuses_a_folder_with_other_data() {
    let tmp = tempfile::tempdir().unwrap();
    // A group-writable folder is refused first on Unix, whatever the umask: make it private.
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::set_permissions(tmp.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
    }
    std::fs::write(tmp.path().join("catalog.db"), b"real").unwrap();
    let e = demo::start(&opts(tmp.path())).await.unwrap_err();
    assert!(e.contains("not a demo folder"), "{e}");
    assert_eq!(
        std::fs::read(tmp.path().join("catalog.db")).unwrap(),
        b"real"
    );
    assert!(!tmp.path().join(MARKER_FILE).exists());
}
