//! Retention, sealing and tiering inside `qulight serve`, and `GET /v1/storage`.
//!
//! The tiering test runs against a real S3-compatible store when `QULIGHT_TEST_S3_ENDPOINT`,
//! `QULIGHT_TEST_S3_BUCKET` (existing), `QULIGHT_TEST_S3_ACCESS_KEY_ID` and
//! `QULIGHT_TEST_S3_SECRET_ACCESS_KEY` are set (a local `MinIO` in CI and in development),
//! and passes without doing anything otherwise.

#![allow(
    clippy::expect_used,
    clippy::unwrap_used,
    clippy::panic,
    reason = "test code fails loudly"
)]

use std::net::SocketAddr;
use std::path::Path;
use std::time::{Duration, Instant};

use bytes::Bytes;
use http::{Request, StatusCode};
use http_body_util::{BodyExt, Full};
use hyper_util::client::legacy::Client;
use hyper_util::client::legacy::connect::HttpConnector;
use hyper_util::rt::TokioExecutor;
use opentelemetry_proto::tonic::collector::trace::v1::ExportTraceServiceRequest;
use opentelemetry_proto::tonic::common::v1::{AnyValue, KeyValue, any_value};
use opentelemetry_proto::tonic::trace::v1::{ResourceSpans, ScopeSpans, Span};
use prost::Message;
use qulight_catalog::{Catalog, Scope};
use qulight_ingest::{Config, Running};
use qulight_store::{SpanRecord, SpanStore};
use serde_json::Value;

const NS_PER_DAY: u64 = qulight_store::day::NS_PER_DAY;

/// Two days ago: over, so due for sealing at once with the settings below.
fn old() -> (u64, String) {
    let t = now_ns() - 2 * NS_PER_DAY;
    (
        t,
        qulight_store::day::folder(u32::try_from(t / NS_PER_DAY).unwrap()),
    )
}

fn config(dir: &Path) -> Config {
    Config {
        data_dir: dir.to_path_buf(),
        http_listen: Some("127.0.0.1:0".parse().unwrap()),
        grpc_listen: None,
        seal_after: Duration::ZERO,
        seal_idle: Duration::ZERO,
        ..Config::default()
    }
}

fn now_ns() -> u64 {
    u64::try_from(
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos(),
    )
    .unwrap()
}

fn chat(trace: u8, id: u8, start: u64, text: &str) -> Span {
    let attr = |k: &str, v: &str| KeyValue {
        key: k.to_owned(),
        value: Some(AnyValue {
            value: Some(any_value::Value::StringValue(v.to_owned())),
        }),
        ..KeyValue::default()
    };
    Span {
        trace_id: vec![trace; 16],
        span_id: vec![id; 8],
        name: "chat gpt-4o".to_owned(),
        start_time_unix_nano: start,
        end_time_unix_nano: start + 1_000_000_000,
        attributes: vec![
            attr("gen_ai.operation.name", "chat"),
            attr("gen_ai.request.model", "gpt-4o"),
            attr("gen_ai.conversation.id", &format!("conv-{trace}")),
            attr(
                "gen_ai.input.messages",
                &format!(r#"[{{"role":"user","parts":[{{"type":"text","content":"{text}"}}]}}]"#),
            ),
        ],
        ..Span::default()
    }
}

fn traces(spans: Vec<Span>) -> Vec<u8> {
    ExportTraceServiceRequest {
        resource_spans: vec![ResourceSpans {
            scope_spans: vec![ScopeSpans {
                spans,
                ..ScopeSpans::default()
            }],
            ..ResourceSpans::default()
        }],
    }
    .encode_to_vec()
}

async fn request(
    addr: SocketAddr,
    method: &str,
    path: &str,
    key: Option<&str>,
    body: Vec<u8>,
) -> (StatusCode, Bytes) {
    let client: Client<HttpConnector, Full<Bytes>> =
        Client::builder(TokioExecutor::new()).build_http();
    let mut req = Request::builder()
        .method(method)
        .uri(format!("http://{addr}{path}"))
        .header("content-type", "application/x-protobuf");
    if let Some(k) = key {
        req = req.header("authorization", format!("Bearer {k}"));
    }
    let resp = client
        .request(req.body(Full::new(Bytes::from(body))).unwrap())
        .await
        .expect("request");
    let status = resp.status();
    (status, resp.into_body().collect().await.unwrap().to_bytes())
}

async fn storage(addr: SocketAddr, key: Option<&str>) -> Value {
    let (status, body) = request(addr, "GET", "/v1/storage", key, Vec::new()).await;
    assert_eq!(status, StatusCode::OK, "{}", String::from_utf8_lossy(&body));
    serde_json::from_slice(&body).unwrap()
}

/// Polls `/v1/storage` until `done` holds (the background thread works once a second).
async fn wait_for(addr: SocketAddr, what: &str, done: impl Fn(&Value) -> bool) -> Value {
    let start = Instant::now();
    loop {
        let v = storage(addr, None).await;
        if done(&v) {
            return v;
        }
        assert!(
            start.elapsed() < Duration::from_secs(60),
            "timed out waiting for {what}: {v:#}"
        );
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
}

fn lookup(server: &Running, project: i64, trace: u8) -> Vec<SpanRecord> {
    let mut got = Vec::new();
    server
        .store()
        .trace(project, &[trace; 16], &mut |r| {
            got.push(r);
            Ok(())
        })
        .unwrap();
    got.sort_by_key(|r| r.span_id);
    got
}

fn project_id(dir: &Path, name: &str) -> i64 {
    Catalog::open(&dir.join("catalog.db"))
        .unwrap()
        .project(name)
        .unwrap()
        .unwrap()
        .id
}

fn days(v: &Value, project: &str) -> Vec<Value> {
    v["projects"]
        .as_array()
        .unwrap()
        .iter()
        .find(|p| p["project"] == project)
        .map_or_else(Vec::new, |p| p["days"].as_array().unwrap().clone())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn sealing_retention_and_the_storage_endpoint() {
    let tmp = tempfile::tempdir().unwrap();
    let mut cfg = config(tmp.path());
    cfg.project_retention_days.insert("default".to_owned(), 30);
    let server = qulight_ingest::start(cfg.clone()).await.unwrap();
    let addr = server.http_addr().unwrap();
    let today = now_ns();
    let (old, old_date) = old();
    for (start, trace) in [(old, 1), (today, 2)] {
        let body = traces(vec![
            chat(trace, 1, start, "hello"),
            chat(trace, 2, start, "again"),
        ]);
        let (status, _) = request(addr, "POST", "/v1/traces", None, body).await;
        assert_eq!(status, StatusCode::OK);
    }
    let pid = project_id(tmp.path(), "default");
    let before = lookup(&server, pid, 1);
    assert_eq!(before.len(), 2);
    // The old day is flushed, then sealed by the background thread.
    server.store().flush().unwrap();
    let v = wait_for(addr, "the old day to be sealed", |v| {
        days(v, "default")
            .first()
            .is_some_and(|d| d["sealed"] == true)
    })
    .await;
    assert_eq!(v["projects"][0]["retention_days"], 30);
    assert_eq!(v["tiering"]["enabled"], false);
    assert!(v["local_bytes"].as_u64().unwrap() > 0);
    assert_eq!(days(&v, "default")[0]["date"], old_date);
    assert_eq!(lookup(&server, pid, 1), before);

    // A wrong key is refused, so is a key that may only send data; a project's read key
    // sees only its own project.
    let (status, _) = request(addr, "GET", "/v1/storage", Some("plk_nope"), Vec::new()).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    let catalog = Catalog::open(&tmp.path().join("catalog.db")).unwrap();
    let ingest_only = catalog.create_key("default", "send").unwrap().secret;
    let (status, body) = request(addr, "GET", "/v1/storage", Some(&ingest_only), Vec::new()).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert!(String::from_utf8_lossy(&body).contains("--scope read"));
    let key = catalog
        .create_scoped_key("other", "test", Scope::Read)
        .unwrap()
        .secret;
    let full = catalog
        .create_scoped_key("default", "both", Scope::Full)
        .unwrap()
        .secret;
    let mine = storage(addr, Some(&full)).await;
    assert_eq!(mine["projects"].as_array().unwrap().len(), 1);
    assert_eq!(mine["projects"][0]["project"], "default");
    drop(catalog);
    let own = storage(addr, Some(&key)).await;
    assert_eq!(own["projects"].as_array().unwrap().len(), 0);
    let path = "/v1/storage?include_empty=true";
    let (status, body) = request(addr, "GET", path, Some(&key), Vec::new()).await;
    assert_eq!(status, StatusCode::OK);
    let own: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(own["projects"].as_array().unwrap().len(), 1);
    assert_eq!(own["projects"][0]["project"], "other");
    assert_eq!(own["projects"][0]["retention_days"], 0);
    assert_eq!(own["projects"][0]["local_bytes"], 0);
    let (_, body) = request(addr, "GET", path, None, Vec::new()).await;
    let local: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(local["projects"].as_array().unwrap().len(), 2);
    let (status, _) = request(addr, "GET", path, Some(&ingest_only), Vec::new()).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    server.shutdown().await;

    // Restart with 1 day for this project: the day before yesterday goes.
    cfg.project_retention_days.insert("default".to_owned(), 1);
    let server = qulight_ingest::start(cfg).await.unwrap();
    let addr = server.http_addr().unwrap();
    let v = wait_for(addr, "retention", |v| v["days_dropped"] == 1).await;
    let left = days(&v, "default");
    assert_eq!(left.len(), 1, "{v:#}");
    assert_ne!(left[0]["date"], old_date);
    assert_eq!(lookup(&server, pid, 1), Vec::new());
    assert_eq!(lookup(&server, pid, 2).len(), 2);
    assert!(
        !tmp.path()
            .join("store")
            .join(format!("p{pid}"))
            .join(&old_date)
            .exists()
    );
    server.shutdown().await;
}

#[cfg(feature = "s3")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn sealed_days_tier_to_s3_and_read_back() {
    let var = |k: &str| std::env::var(k).ok().filter(|v| !v.is_empty());
    let (Some(endpoint), Some(bucket), Some(id), Some(secret)) = (
        var("QULIGHT_TEST_S3_ENDPOINT"),
        var("QULIGHT_TEST_S3_BUCKET"),
        var("QULIGHT_TEST_S3_ACCESS_KEY_ID"),
        var("QULIGHT_TEST_S3_SECRET_ACCESS_KEY"),
    ) else {
        return;
    };
    let tmp = tempfile::tempdir().unwrap();
    let (old, old_date) = old();
    let prefix = format!("qulight-test-{}/", now_ns());
    let mut cfg = config(tmp.path());
    cfg.s3.endpoint.clone_from(&endpoint);
    cfg.s3.bucket.clone_from(&bucket);
    cfg.s3.prefix.clone_from(&prefix);
    cfg.s3.access_key_id.clone_from(&id);
    cfg.s3.secret_access_key = qulight_ingest::config::Secret(secret.clone());
    cfg.s3.tier_after_days = 0;
    assert!(
        !format!("{cfg:?}").contains(&secret),
        "Debug must hide the secret"
    );
    let server = qulight_ingest::start(cfg.clone()).await.unwrap();
    let addr = server.http_addr().unwrap();
    // Enough distinct text that the day has several content blocks.
    let spans: Vec<Span> = (1..=200u8)
        .map(|i| {
            chat(
                7,
                i,
                old + u64::from(i),
                &format!("message {i} {}", "lorem ipsum ".repeat(usize::from(i))),
            )
        })
        .collect();
    let (status, _) = request(addr, "POST", "/v1/traces", None, traces(spans)).await;
    assert_eq!(status, StatusCode::OK);
    let pid = project_id(tmp.path(), "default");
    let before = lookup(&server, pid, 7);
    assert_eq!(before.len(), 200);
    server.store().flush().unwrap();
    let v = wait_for(addr, "the day to be tiered", |v| {
        days(v, "default")
            .first()
            .is_some_and(|d| d["tiered"] == true)
    })
    .await;
    let day = &days(&v, "default")[0];
    let remote = day["remote_bytes"].as_u64().unwrap();
    let local = day["local_bytes"].as_u64().unwrap();
    assert!(remote > 0 && local < remote, "{day:#}");
    assert_eq!(v["tiering"]["location"], format!("s3://{bucket}/{prefix}"));
    assert_eq!(v["tiering"]["days_tiered"], 1);
    assert!(!v.to_string().contains(&secret));
    // Read back through range requests, before and after a restart.
    assert_eq!(lookup(&server, pid, 7), before);
    server.shutdown().await;
    let server = qulight_ingest::start(cfg.clone()).await.unwrap();
    assert_eq!(lookup(&server, pid, 7), before);
    server.shutdown().await;

    let client = qulight_s3::Client::new(qulight_s3::Config {
        endpoint,
        bucket,
        region: "us-east-1".to_owned(),
        path_style: true,
        credentials: qulight_s3::Credentials::new(id, secret),
    })
    .unwrap();
    let key = format!("{prefix}p{pid}/{old_date}/seal-00000001.pls");
    assert_eq!(client.head(&key).unwrap(), Some(remote));

    // Retention deletes the remote object, then the local stub.
    cfg.retention_days = 1;
    let server = qulight_ingest::start(cfg).await.unwrap();
    let addr = server.http_addr().unwrap();
    let v = wait_for(addr, "retention", |v| v["days_dropped"] == 1).await;
    assert_eq!(v["remote_bytes"], 0);
    assert_eq!(client.head(&key).unwrap(), None);
    assert_eq!(lookup(&server, pid, 7), Vec::new());
    server.shutdown().await;
}

/// The size cap inside `qulight serve`: the default (`auto`) shows a cap, a fixed cap
/// under what the store holds deletes the old day (never today), and `/v1/storage` shows
/// the bytes, the caps and what was deleted for size.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_size_cap_in_the_server_and_the_storage_endpoint() {
    let tmp = tempfile::tempdir().unwrap();
    let mut cfg = config(tmp.path());
    let server = qulight_ingest::start(cfg.clone()).await.unwrap();
    let addr = server.http_addr().unwrap();
    let (old, old_date) = old();
    for (start, trace) in [(old, 1), (now_ns(), 2)] {
        let body = traces(vec![chat(trace, 1, start, "hello")]);
        let (status, _) = request(addr, "POST", "/v1/traces", None, body).await;
        assert_eq!(status, StatusCode::OK);
    }
    server.store().flush().unwrap();
    let v = wait_for(addr, "both days", |v| days(v, "default").len() == 2).await;
    assert_eq!(v["retention_max_bytes_setting"], "auto");
    let held = v["store_local_bytes"].as_u64().unwrap();
    assert!(held > 0);
    // Under auto the cap is at least what the store holds, so nothing went.
    assert!(v["retention_max_bytes"].as_u64().unwrap() >= held, "{v:#}");
    assert_eq!(v["days_dropped_for_size"], 0);
    assert_eq!(v["projects"][0]["retention_max_bytes"], Value::Null);
    server.shutdown().await;

    // A cap of 1 byte for the store and one for the project: the old day goes, today
    // stays.
    cfg.retention_max_bytes = qulight_store::SizeCap::Bytes(1);
    cfg.project_retention_max_bytes
        .insert("default".to_owned(), 1 << 30);
    let server = qulight_ingest::start(cfg).await.unwrap();
    let addr = server.http_addr().unwrap();
    let v = wait_for(addr, "a deletion for size", |v| {
        v["days_dropped_for_size"] == 1
    })
    .await;
    assert_eq!(v["retention_max_bytes"], 1);
    assert_eq!(v["retention_max_bytes_setting"], "1");
    assert!(v["bytes_dropped_for_size"].as_u64().unwrap() > 0);
    assert_eq!(v["projects"][0]["retention_max_bytes"], 1u64 << 30);
    let left = days(&v, "default");
    assert_eq!(left.len(), 1, "{v:#}");
    assert_ne!(left[0]["date"], old_date);
    let pid = project_id(tmp.path(), "default");
    assert_eq!(lookup(&server, pid, 1), Vec::new());
    assert_eq!(lookup(&server, pid, 2).len(), 1);
    // A project key sees its own bytes, not the store's.
    let catalog = Catalog::open(&tmp.path().join("catalog.db")).unwrap();
    let key = catalog
        .create_scoped_key("default", "read", Scope::Read)
        .unwrap()
        .secret;
    drop(catalog);
    let mine = storage(addr, Some(&key)).await;
    assert_eq!(mine["store_local_bytes"], Value::Null);
    assert_eq!(mine["retention_max_bytes"], 1);
    server.shutdown().await;
}
