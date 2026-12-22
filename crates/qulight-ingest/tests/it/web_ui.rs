//! The built-in web UI on the ingest server: the page and its assets with their caching and
//! security headers, and the live tail over HTTP with keys.

#![cfg(feature = "ui")]
#![allow(
    clippy::expect_used,
    clippy::unwrap_used,
    clippy::panic,
    reason = "test code fails loudly"
)]

use std::io::Read as _;
use std::net::SocketAddr;
use std::time::Duration;

use bytes::Bytes;
use http::{Request, StatusCode};
use http_body_util::{BodyExt, Full};
use hyper_util::client::legacy::Client;
use hyper_util::rt::TokioExecutor;
use qulight_catalog::{Catalog, Scope};
use qulight_ingest::{AuthMode, Config};
use serde_json::json;

async fn call(
    addr: SocketAddr,
    method: &str,
    path: &str,
    headers: &[(&str, &str)],
) -> (StatusCode, http::HeaderMap, Bytes) {
    let client = Client::builder(TokioExecutor::new()).build_http::<Full<Bytes>>();
    let mut req = Request::builder()
        .method(method)
        .uri(format!("http://{addr}{path}"));
    for (k, v) in headers {
        req = req.header(*k, *v);
    }
    let resp = client
        .request(req.body(Full::new(Bytes::new())).unwrap())
        .await
        .unwrap();
    let status = resp.status();
    let headers = resp.headers().clone();
    let body = resp.into_body().collect().await.unwrap().to_bytes();
    (status, headers, body)
}

fn gunzip(b: &[u8]) -> String {
    let mut s = String::new();
    flate2::read::GzDecoder::new(b)
        .read_to_string(&mut s)
        .unwrap();
    s
}

#[tokio::test]
async fn page_and_assets_are_served_with_strict_headers() {
    let tmp = tempfile::tempdir().unwrap();
    let server = qulight_ingest::start(Config {
        data_dir: tmp.path().to_path_buf(),
        http_listen: Some("127.0.0.1:0".parse().unwrap()),
        grpc_listen: None,
        ..Config::default()
    })
    .await
    .unwrap();
    let addr = server.http_addr().unwrap();

    let (s, h, body) = call(addr, "GET", "/", &[("accept-encoding", "gzip, br")]).await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(h["content-encoding"], "gzip");
    assert_eq!(h["content-type"], "text/html; charset=utf-8");
    assert_eq!(h["cache-control"], "no-cache");
    assert_eq!(h["x-frame-options"], "DENY");
    let csp = h["content-security-policy"].to_str().unwrap();
    assert!(
        csp.contains("script-src 'self'") && !csp.contains("unsafe"),
        "{csp}"
    );
    let page = gunzip(&body);
    assert!(page.contains("Qulight Observability"));
    assert!(!page.contains("<script>"), "no inline script");

    // The page names hashed assets; they are cached for good.
    // The icon is named twice: as the tab icon and as the logo.
    let assets: std::collections::BTreeSet<&str> = page
        .split('"')
        .filter(|p| p.starts_with("/assets/"))
        .collect();
    assert_eq!(assets.len(), 3, "{page}");
    for a in &assets {
        let (s, h, gz) = call(addr, "GET", a, &[("accept-encoding", "gzip")]).await;
        assert_eq!(s, StatusCode::OK, "{a}");
        assert_eq!(h["cache-control"], "public, max-age=31536000, immutable");
        assert_eq!(h["x-content-type-options"], "nosniff");
        // Without gzip the same bytes come uncompressed.
        let (s, h2, plain) = call(addr, "GET", a, &[]).await;
        assert_eq!(s, StatusCode::OK);
        assert!(h2.get("content-encoding").is_none());
        assert_eq!(gunzip(&gz).as_bytes(), &plain[..]);
        // Revalidation answers 304 without a body.
        let etag = h["etag"].to_str().unwrap().to_owned();
        let (s, _, b) = call(addr, "GET", a, &[("if-none-match", &etag)]).await;
        assert_eq!((s, b.len()), (StatusCode::NOT_MODIFIED, 0));
    }
    let (s, _, _) = call(addr, "GET", "/ui", &[]).await;
    assert_eq!(s, StatusCode::OK);
    let (s, _, b) = call(addr, "HEAD", "/", &[]).await;
    assert_eq!((s, b.len()), (StatusCode::OK, 0));
    let (s, _, _) = call(addr, "POST", "/", &[]).await;
    assert_eq!(s, StatusCode::METHOD_NOT_ALLOWED);
    let (s, _, _) = call(addr, "GET", "/assets/app.js", &[]).await;
    assert_eq!(s, StatusCode::NOT_FOUND);

    // API answers the page reads are gzipped when the client takes it.
    let (s, h, gz) = call(
        addr,
        "GET",
        "/api/v1/openapi.json",
        &[("accept-encoding", "gzip, deflate")],
    )
    .await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(h["content-encoding"], "gzip");
    assert_eq!(h["vary"], "accept-encoding");
    let doc: serde_json::Value = serde_json::from_str(&gunzip(&gz)).unwrap();
    assert_eq!(doc["openapi"], "3.1.0");
    for refuse in ["gzip;q=0", "br", "identity"] {
        let (_, h, plain) = call(
            addr,
            "GET",
            "/api/v1/openapi.json",
            &[("accept-encoding", refuse)],
        )
        .await;
        assert!(h.get("content-encoding").is_none(), "{refuse}");
        assert!(serde_json::from_slice::<serde_json::Value>(&plain).is_ok());
    }
    server.shutdown().await;
}

#[tokio::test]
async fn ui_off_answers_404_and_sends_no_asset() {
    let tmp = tempfile::tempdir().unwrap();
    let server = qulight_ingest::start(Config {
        data_dir: tmp.path().to_path_buf(),
        http_listen: Some("127.0.0.1:0".parse().unwrap()),
        grpc_listen: None,
        ui: false,
        ..Config::default()
    })
    .await
    .unwrap();
    let addr = server.http_addr().unwrap();
    let mut paths = vec!["/", "/ui", "/ui/", "/index.html"];
    paths.extend(qulight_ui::ASSETS.iter().map(|a| a.path));
    assert!(paths.len() > 4, "the build has assets");
    for path in paths {
        for method in ["GET", "HEAD"] {
            let (s, h, body) = call(addr, method, path, &[("accept-encoding", "gzip")]).await;
            assert_eq!(s, StatusCode::NOT_FOUND, "{method} {path}");
            assert!(h.get("content-encoding").is_none(), "{path}");
            assert!(h.get("content-security-policy").is_none(), "{path}");
            assert!(body.len() < 32, "{path}: {} bytes", body.len());
        }
    }
    // The query API and ingest stay on.
    let (s, _, _) = call(addr, "GET", "/api/v1/me", &[]).await;
    assert_eq!(s, StatusCode::OK);
    let (s, _, _) = call(addr, "GET", "/health", &[]).await;
    assert_eq!(s, StatusCode::OK);
    server.shutdown().await;
}

#[tokio::test]
async fn live_tail_over_http_needs_a_read_key() {
    let tmp = tempfile::tempdir().unwrap();
    let catalog = Catalog::open(&tmp.path().join("catalog.db")).unwrap();
    let ingest = catalog.create_key("shop", "app").unwrap();
    let read = catalog
        .create_scoped_key("shop", "ui", Scope::Read)
        .unwrap();
    drop(catalog);
    let server = qulight_ingest::start(Config {
        data_dir: tmp.path().to_path_buf(),
        http_listen: Some("127.0.0.1:0".parse().unwrap()),
        grpc_listen: None,
        auth: AuthMode::Required,
        ..Config::default()
    })
    .await
    .unwrap();
    let addr = server.http_addr().unwrap();
    let bearer = format!("Bearer {}", read.secret);
    server.api().set_update_info(serde_json::json!({
        "status": "available", "latest": "1.2.3"
    }));

    let (s, _, _) = call(addr, "GET", "/api/v1/tail", &[]).await;
    assert_eq!(s, StatusCode::UNAUTHORIZED);
    let (s, _, b) = call(addr, "GET", "/api/v1/me", &[("authorization", &bearer)]).await;
    assert_eq!(s, StatusCode::OK);
    let me: serde_json::Value = serde_json::from_slice(&b).unwrap();
    assert_eq!(me["project"], "shop");
    assert_eq!(me["update"]["latest"], "1.2.3");

    let client = Client::builder(TokioExecutor::new()).build_http::<Full<Bytes>>();
    let resp = client
        .request(
            Request::get(format!("http://{addr}/api/v1/tail?kind=llm"))
                .header("authorization", &bearer)
                .body(Full::new(Bytes::new()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(resp.headers()["content-type"], "text/event-stream");
    assert_eq!(resp.headers()["cache-control"], "no-store");
    let mut body = resp.into_body();

    let s = |k: &str, v: &str| json!({"key": k, "value": {"stringValue": v}});
    let otlp = serde_json::to_vec(&json!({"resourceSpans": [{"scopeSpans": [{"spans": [{
        "traceId": "5b8efff798038103d269b633813fc60c",
        "spanId": "0000000000000001",
        "name": "chat tail-model",
        "kind": 3,
        "startTimeUnixNano": "1796090400000000000",
        "endTimeUnixNano": "1796090401000000000",
        "attributes": [s("gen_ai.operation.name", "chat"), s("gen_ai.request.model", "tail-model")],
    }]}]}]}))
    .unwrap();
    let sent = client
        .request(
            Request::post(format!("http://{addr}/v1/traces"))
                .header("content-type", "application/json")
                .header("x-api-key", &ingest.secret)
                .body(Full::new(Bytes::from(otlp)))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(sent.status(), StatusCode::OK);

    let mut text = String::new();
    let read_all = async {
        while !text.contains("chat tail-model") {
            let Some(frame) = body.frame().await else {
                break;
            };
            if let Ok(d) = frame.unwrap().into_data() {
                text.push_str(&String::from_utf8_lossy(&d));
            }
        }
    };
    tokio::time::timeout(Duration::from_secs(10), read_all)
        .await
        .expect("the span arrives on the tail");
    assert!(text.contains("event: spans"), "{text}");
    assert!(text.contains("\"model\":\"tail-model\""), "{text}");
    drop(body);
    server.shutdown().await;
}

/// Coding agents split a turn over several trace ids (spans in one, log events in others).
/// The session view of each fixture goes through the UI's own turn grouping (app.js, run by
/// Node): two turns each, every prompt found, totals unchanged. Skipped without Node.
#[tokio::test]
async fn coding_agent_turns_join_across_trace_ids() {
    let node = std::env::var("NODE").unwrap_or_else(|_| "node".to_owned());
    if std::process::Command::new(&node)
        .arg("--version")
        .output()
        .is_err()
    {
        eprintln!("skipped: Node is not installed");
        return;
    }
    let tmp = tempfile::tempdir().unwrap();
    let server = qulight_ingest::start(Config {
        data_dir: tmp.path().join("data"),
        http_listen: Some("127.0.0.1:0".parse().unwrap()),
        grpc_listen: None,
        ..Config::default()
    })
    .await
    .unwrap();
    let addr = server.http_addr().unwrap();
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let corpus = root.join("testdata/corpus");
    let client = Client::builder(TokioExecutor::new()).build_http::<Full<Bytes>>();
    let fixtures = [
        ("27-codex", "47619535-408f-46b9-b110-fbf27bf2cc59"),
        (
            "25-claude-code-full",
            "4b3db5b2-ed07-459c-aedc-b01136addb16",
        ),
        ("28-gemini-cli", "b36e12dc-999b-489e-9ea4-14a7a0ac3823"),
    ];
    let mut cases = Vec::new();
    for (dir, session) in fixtures {
        for signal in ["traces", "logs"] {
            let body = std::fs::read(corpus.join(dir).join(format!("{signal}.json"))).unwrap();
            let req = Request::post(format!("http://{addr}/v1/{signal}"))
                .header("content-type", "application/json")
                .body(Full::new(Bytes::from(body)))
                .unwrap();
            let resp = client.request(req).await.unwrap();
            assert_eq!(resp.status(), StatusCode::OK, "{dir} {signal}");
        }
        let (s, _, body) = call(addr, "GET", &format!("/api/v1/sessions/{session}"), &[]).await;
        assert_eq!(s, StatusCode::OK, "{dir}");
        let view: serde_json::Value = serde_json::from_slice(&body).unwrap();
        cases.push(json!({ "name": dir, "turns": 2, "view": view }));
    }
    server.shutdown().await;
    let file = tmp.path().join("views.json");
    std::fs::write(&file, serde_json::to_vec(&cases).unwrap()).unwrap();
    let out = std::process::Command::new(&node)
        .arg(root.join("crates/qulight-ui/tests/turns.test.mjs"))
        .arg(&file)
        .output()
        .unwrap();
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(out.status.success(), "{text}");
    println!("{text}");
}
