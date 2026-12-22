//! Back pressure and recovery of the write-ahead log, end to end in process: a full disk
//! (injected) during ingest and then freed, the size limit reached and then drained, and a
//! large request split into several log records. Every check ends by counting the stored
//! spans: each acknowledged span exactly once, no refused span, also after a restart.

#![allow(
    clippy::expect_used,
    clippy::unwrap_used,
    clippy::panic,
    reason = "test code fails loudly"
)]

use std::net::SocketAddr;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

use bytes::Bytes;
use http::{HeaderMap, Request, StatusCode};
use http_body_util::{BodyExt, Full};
use hyper_util::client::legacy::Client;
use hyper_util::client::legacy::connect::HttpConnector;
use hyper_util::rt::TokioExecutor;
use opentelemetry_proto::tonic::collector::trace::v1::ExportTraceServiceRequest;
use opentelemetry_proto::tonic::common::v1::{AnyValue, KeyValue, any_value};
use opentelemetry_proto::tonic::trace::v1::{ResourceSpans, ScopeSpans, Span};
use prost::Message;
use qulight_catalog::Catalog;
use qulight_ingest::{BacklogLimit, Config, Running};
use qulight_store::SpanStore;
use qulight_wal::{Position, WalFaults, WalReader};
use serde_json::Value;

const PROTOBUF: &str = "application/x-protobuf";

fn config(dir: &Path) -> Config {
    Config {
        data_dir: dir.to_path_buf(),
        http_listen: Some("127.0.0.1:0".parse().unwrap()),
        grpc_listen: None,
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

/// `n` spans of trace `trace`, each with `text` bytes of prompt.
fn batch(trace: u8, n: u32, text: usize) -> Vec<u8> {
    let start = now_ns();
    ExportTraceServiceRequest {
        resource_spans: vec![ResourceSpans {
            scope_spans: vec![ScopeSpans {
                spans: (0..n)
                    .map(|i| Span {
                        trace_id: vec![trace; 16],
                        span_id: [i.to_be_bytes(), [trace, 0, 0, 1]].concat(),
                        name: "chat".to_owned(),
                        start_time_unix_nano: start,
                        end_time_unix_nano: start + 1_000_000,
                        attributes: vec![KeyValue {
                            key: "gen_ai.prompt".to_owned(),
                            value: Some(AnyValue {
                                value: Some(any_value::Value::StringValue(format!(
                                    "{i} {}",
                                    "p".repeat(text)
                                ))),
                            }),
                            ..KeyValue::default()
                        }],
                        ..Span::default()
                    })
                    .collect(),
                ..ScopeSpans::default()
            }],
            ..ResourceSpans::default()
        }],
    }
    .encode_to_vec()
}

struct Reply {
    status: StatusCode,
    headers: HeaderMap,
    body: Bytes,
}

async fn send(addr: SocketAddr, method: &str, path: &str, ct: &str, body: Vec<u8>) -> Reply {
    let client: Client<HttpConnector, Full<Bytes>> =
        Client::builder(TokioExecutor::new()).build_http();
    let req = Request::builder()
        .method(method)
        .uri(format!("http://{addr}{path}"))
        .header("content-type", ct)
        .body(Full::new(Bytes::from(body)))
        .unwrap();
    let resp = client.request(req).await.expect("request");
    let status = resp.status();
    let headers = resp.headers().clone();
    Reply {
        status,
        headers,
        body: resp.into_body().collect().await.unwrap().to_bytes(),
    }
}

async fn post(addr: SocketAddr, body: Vec<u8>) -> Reply {
    send(addr, "POST", "/v1/traces", PROTOBUF, body).await
}

async fn health(addr: SocketAddr) -> (StatusCode, String) {
    let r = send(addr, "GET", "/health", "text/plain", Vec::new()).await;
    (r.status, String::from_utf8(r.body.to_vec()).unwrap())
}

async fn storage_wal(addr: SocketAddr) -> Value {
    let r = send(addr, "GET", "/v1/storage", "text/plain", Vec::new()).await;
    assert_eq!(r.status, StatusCode::OK);
    serde_json::from_slice::<Value>(&r.body).unwrap()["wal"].clone()
}

fn count(server: &Running, project: i64, trace: u8) -> usize {
    let mut n = 0;
    server
        .store()
        .trace(project, &[trace; 16], &mut |_| {
            n += 1;
            Ok(())
        })
        .unwrap();
    n
}

fn project(dir: &Path) -> i64 {
    Catalog::open(&dir.join("catalog.db"))
        .unwrap()
        .project("default")
        .unwrap()
        .unwrap()
        .id
}

/// Waits until `/health` shows `state`.
async fn wait_state(addr: SocketAddr, state: &str, secs: u64) -> String {
    let start = Instant::now();
    loop {
        let (_, body) = health(addr).await;
        if body.contains(&format!("wal_state: {state}\n")) {
            return body;
        }
        assert!(
            start.elapsed() < Duration::from_secs(secs),
            "no '{state}' after {secs} s: {body}"
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn full_disk_during_ingest_then_freed() {
    let tmp = tempfile::tempdir().unwrap();
    let faults = Arc::new(WalFaults::default());
    let server = qulight_ingest::start_with_faults(config(tmp.path()), Some(Arc::clone(&faults)))
        .await
        .unwrap();
    let addr = server.http_addr().unwrap();
    let (status, body) = health(addr).await;
    assert_eq!(status, StatusCode::OK);
    assert!(body.starts_with("ok\nwal_state: ok\n"), "{body}");

    assert_eq!(post(addr, batch(1, 5, 100)).await.status, StatusCode::OK);

    // The disk fills up: the request that hits it is refused (never acknowledged).
    faults.disk_full.store(true, Ordering::SeqCst);
    let r = post(addr, batch(2, 5, 100)).await;
    assert_eq!(r.status, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(r.headers["retry-after"], "10");
    // Later requests are refused before they are read, health says so, and so does the
    // storage report.
    let r = post(addr, batch(3, 5, 100)).await;
    assert_eq!(r.status, StatusCode::SERVICE_UNAVAILABLE);
    let (status, body) = health(addr).await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    assert!(body.contains("wal_state: stopped-disk-full"), "{body}");
    assert_eq!(storage_wal(addr).await["state"], "stopped-disk-full");

    // Space is back: the server takes data again by itself, no restart.
    faults.disk_full.store(false, Ordering::SeqCst);
    wait_state(addr, "ok", 15).await;
    assert_eq!(post(addr, batch(4, 5, 100)).await.status, StatusCode::OK);

    let p = project(tmp.path());
    assert_eq!(count(&server, p, 1), 5);
    assert_eq!(count(&server, p, 2), 0, "refused, must not be stored");
    assert_eq!(count(&server, p, 3), 0);
    assert_eq!(count(&server, p, 4), 5);
    server.shutdown().await;

    // After a restart (replay from the log and the files): the same, nothing doubled.
    let server = qulight_ingest::start(config(tmp.path())).await.unwrap();
    assert_eq!([1, 2, 3, 4].map(|t| count(&server, p, t)), [5, 0, 0, 5]);
    server.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn failed_sync_is_never_stored() {
    let tmp = tempfile::tempdir().unwrap();
    let faults = Arc::new(WalFaults::default());
    let server = qulight_ingest::start_with_faults(config(tmp.path()), Some(Arc::clone(&faults)))
        .await
        .unwrap();
    let addr = server.http_addr().unwrap();
    faults.sync_error.store(true, Ordering::SeqCst);
    // The frame reaches the file, its sync fails: refused, and the store must not take
    // it in even though it sat in the file for a moment.
    assert_eq!(
        post(addr, batch(7, 3, 10)).await.status,
        StatusCode::SERVICE_UNAVAILABLE
    );
    let (status, body) = health(addr).await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    assert!(body.contains("wal_state: stopped-error"), "{body}");
    faults.sync_error.store(false, Ordering::SeqCst);
    wait_state(addr, "ok", 15).await;
    assert_eq!(post(addr, batch(8, 3, 10)).await.status, StatusCode::OK);
    let p = project(tmp.path());
    assert_eq!(count(&server, p, 7), 0);
    assert_eq!(count(&server, p, 8), 3);
    server.shutdown().await;
}

/// gRPC export of `body` on the HTTP listener (it takes both).
async fn grpc_export(addr: SocketAddr, body: &[u8]) -> HeaderMap {
    grpc_export_as(addr, body, None).await
}

/// A gRPC export; with `gzip` the message is sent compressed with that grpc-encoding.
async fn grpc_export_as(addr: SocketAddr, body: &[u8], gzip: Option<&str>) -> HeaderMap {
    let client: Client<HttpConnector, Full<Bytes>> = Client::builder(TokioExecutor::new())
        .http2_only(true)
        .build_http();
    let mut framed = vec![u8::from(gzip.is_some())];
    framed.extend_from_slice(&u32::try_from(body.len()).unwrap().to_be_bytes());
    framed.extend_from_slice(body);
    let mut req = Request::post(format!(
        "http://{addr}/opentelemetry.proto.collector.trace.v1.TraceService/Export"
    ))
    .header("content-type", "application/grpc")
    .header("te", "trailers");
    if let Some(enc) = gzip {
        req = req.header("grpc-encoding", enc);
    }
    let req = req.body(Full::new(Bytes::from(framed))).unwrap();
    let resp = client.request(req).await.unwrap();
    let mut headers = resp.headers().clone();
    let collected = resp.into_body().collect().await.unwrap();
    if let Some(t) = collected.trailers() {
        headers.extend(t.clone());
    }
    headers
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn backlog_limit_reached_then_drained() {
    let tmp = tempfile::tempdir().unwrap();
    let mut cfg = config(tmp.path());
    cfg.wal_segment_bytes = 64 * 1024;
    cfg.wal_max_backlog = BacklogLimit::Bytes(256 * 1024);
    let server = qulight_ingest::start(cfg).await.unwrap();
    let addr = server.http_addr().unwrap();
    let p = project(tmp.path());

    // About 20 KB a request: the log passes 256 KiB long before the store flushes on its
    // own (4 MiB buffer), so the server has to push back.
    let mut accepted: Vec<u8> = Vec::new();
    let mut refused: Vec<u8> = Vec::new();
    let mut trace = 0u8;
    let start = Instant::now();
    while refused.is_empty() {
        trace += 1;
        assert!(trace < 200, "never pushed back");
        let r = post(addr, batch(trace, 4, 5000)).await;
        match r.status {
            StatusCode::OK => accepted.push(trace),
            StatusCode::TOO_MANY_REQUESTS => {
                assert_eq!(r.headers["retry-after"], "5");
                refused.push(trace);
            }
            s => panic!("unexpected {s}"),
        }
        // Give the once-a-second check a chance to see the growth.
        if accepted.len().is_multiple_of(8) {
            tokio::time::sleep(Duration::from_millis(300)).await;
        }
    }
    assert!(start.elapsed() < Duration::from_secs(60));
    let wal = storage_wal(addr).await;
    assert_eq!(wal["backlog_limit_bytes"], 256 * 1024);

    // gRPC gets RESOURCE_EXHAUSTED with retry info while the state lasts (it may already
    // have ended, the store flushes within a second or two).
    let h = grpc_export(addr, &batch(250, 1, 10)).await;
    let code = h["grpc-status"].to_str().unwrap().to_owned();
    if code == "8" {
        use base64_otlp::Engine as _;
        let details = base64_otlp::engine::general_purpose::STANDARD_NO_PAD
            .decode(h["grpc-status-details-bin"].as_bytes())
            .unwrap();
        let text = String::from_utf8_lossy(&details);
        assert!(
            text.contains("type.googleapis.com/google.rpc.RetryInfo"),
            "{text}"
        );
    } else {
        assert_eq!(code, "0", "{h:?}");
        accepted.push(250);
    }

    // The store flushes, the old log goes, and requests are taken again.
    wait_state(addr, "ok", 30).await;
    for t in 200..205u8 {
        assert_eq!(post(addr, batch(t, 4, 5000)).await.status, StatusCode::OK);
        accepted.push(t);
    }
    for &t in &accepted {
        let want = if t == 250 { 1 } else { 4 };
        assert_eq!(count(&server, p, t), want, "trace {t}");
    }
    for &t in &refused {
        assert_eq!(count(&server, p, t), 0, "refused trace {t} was stored");
    }
    server.shutdown().await;
    let server = qulight_ingest::start(config(tmp.path())).await.unwrap();
    for &t in &accepted {
        let want = if t == 250 { 1 } else { 4 };
        assert_eq!(count(&server, p, t), want, "trace {t} after restart");
    }
    server.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn requests_admitted_together_keep_the_log_near_its_limit() {
    let tmp = tempfile::tempdir().unwrap();
    let mut cfg = config(tmp.path());
    cfg.wal_segment_bytes = 64 * 1024;
    cfg.wal_max_backlog = BacklogLimit::Bytes(256 * 1024);
    let server = qulight_ingest::start(cfg).await.unwrap();
    let addr = server.http_addr().unwrap();
    let p = project(tmp.path());
    // 40 requests of about 20 KB at once: all admitted while the log is small, together
    // about three times the limit. Those that would take the log past it are refused
    // right before they are written.
    let body = batch(1, 4, 5000);
    let one = body.len() as u64;
    let sends: Vec<_> = (1..=40u8)
        .map(|t| tokio::spawn(post(addr, batch(t, 4, 5000))))
        .collect();
    let mut accepted = Vec::new();
    let mut refused = Vec::new();
    for (i, s) in sends.into_iter().enumerate() {
        let t = u8::try_from(i + 1).unwrap();
        match s.await.unwrap().status {
            StatusCode::OK => accepted.push(t),
            StatusCode::TOO_MANY_REQUESTS => refused.push(t),
            s => panic!("unexpected {s}"),
        }
    }
    let wal = storage_wal(addr).await;
    let backlog = wal["backlog_bytes"].as_u64().unwrap();
    assert!(
        backlog <= 256 * 1024 + 2 * one,
        "log at {backlog} bytes, limit 262144, request {one}"
    );
    assert!(!refused.is_empty(), "nothing refused");
    for &t in &accepted {
        assert_eq!(count(&server, p, t), 4, "trace {t}");
    }
    for &t in &refused {
        assert_eq!(count(&server, p, t), 0, "refused trace {t} was stored");
    }
    server.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_large_batch_goes_to_the_log_in_pieces() {
    let tmp = tempfile::tempdir().unwrap();
    let server = qulight_ingest::start(config(tmp.path())).await.unwrap();
    let addr = server.http_addr().unwrap();
    // 200 spans of 50 KB: about 10 MB, over the old 8 MiB default.
    let body = batch(9, 200, 50_000);
    assert!(body.len() > 9 << 20);
    assert_eq!(post(addr, body).await.status, StatusCode::OK);
    let p = project(tmp.path());
    assert_eq!(count(&server, p, 9), 200);
    let records = WalReader::new(tmp.path().join("wal"), u32::MAX)
        .read_from(Position::START)
        .unwrap();
    assert!(records.len() >= 3, "{} records", records.len());
    assert!(
        records.iter().all(|r| r.payload.len() < 5 << 20),
        "a record over 5 MiB"
    );
    server.shutdown().await;
    let server = qulight_ingest::start(config(tmp.path())).await.unwrap();
    assert_eq!(count(&server, p, 9), 200);
    server.shutdown().await;
}

/// `batch` with its prompt text made of hex noise, so gzip only about halves it.
fn noisy_batch(trace: u8, n: u32, text: usize) -> Vec<u8> {
    let mut body = batch(trace, n, text);
    let mut x: u64 = u64::from(trace);
    let mut i = 0;
    while i < body.len() {
        // Only long runs of the prompt text: a lone `p` byte may be part of an id.
        let run = body[i..].iter().take_while(|&&b| b == b'p').count();
        if run >= 1000 {
            for b in &mut body[i..i + run] {
                x = x
                    .wrapping_mul(6_364_136_223_846_793_005)
                    .wrapping_add(1_442_695_040_888_963_407);
                *b = b"0123456789abcdef"[usize::try_from(x >> 60).unwrap()];
            }
        }
        i += run.max(1);
    }
    body
}

async fn post_with(addr: SocketAddr, ct: &str, encoding: &str, body: Vec<u8>) -> Reply {
    let client: Client<HttpConnector, Full<Bytes>> =
        Client::builder(TokioExecutor::new()).build_http();
    let req = Request::post(format!("http://{addr}/v1/traces"))
        .header("content-type", ct)
        .header("content-encoding", encoding)
        .body(Full::new(Bytes::from(body)))
        .unwrap();
    let resp = client.request(req).await.expect("request");
    let status = resp.status();
    let headers = resp.headers().clone();
    Reply {
        status,
        headers,
        body: resp.into_body().collect().await.unwrap().to_bytes(),
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn gzip_whose_two_sizes_add_up_past_the_budget_is_taken() {
    use std::io::Write;
    let tmp = tempfile::tempdir().unwrap();
    let server = qulight_ingest::start(config(tmp.path())).await.unwrap();
    let addr = server.http_addr().unwrap();
    // About 20 MB decoded and 11 MB of gzip: each under its 28 MiB limit, together over
    // the 28 MiB in-flight budget. This used to get 429 on every try.
    let body = noisy_batch(11, 400, 50_000);
    let mut enc = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
    enc.write_all(&body).unwrap();
    let gz = enc.finish().unwrap();
    let budget = 28 << 20;
    assert!(body.len() < budget && gz.len() < budget);
    assert!(
        body.len() + gz.len() > budget,
        "{} + {}",
        body.len(),
        gz.len()
    );
    let r = post_with(addr, PROTOBUF, "gzip", gz.clone()).await;
    assert_eq!(
        r.status,
        StatusCode::OK,
        "{}",
        String::from_utf8_lossy(&r.body)
    );
    assert_eq!(server.inflight_bytes(), 0);
    let p = project(tmp.path());
    assert_eq!(count(&server, p, 11), 400);
    server.shutdown().await;

    // The same over gRPC, on a fresh data folder.
    let tmp = tempfile::tempdir().unwrap();
    let mut c = config(tmp.path());
    c.grpc_listen = Some("127.0.0.1:0".parse().unwrap());
    let server = qulight_ingest::start(c).await.unwrap();
    let headers = grpc_export_as(server.grpc_addr().unwrap(), &gz, Some("gzip")).await;
    assert_eq!(
        headers.get("grpc-status").map(|v| v.to_str().unwrap()),
        Some("0"),
        "{headers:?}"
    );
    assert_eq!(server.inflight_bytes(), 0);
    assert_eq!(count(&server, project(tmp.path()), 11), 400);
    server.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_large_json_batch_goes_to_the_log_in_pieces() {
    let tmp = tempfile::tempdir().unwrap();
    let server = qulight_ingest::start(config(tmp.path())).await.unwrap();
    let addr = server.http_addr().unwrap();
    let start = now_ns();
    let spans: Vec<Value> = (0..200u32)
        .map(|i| {
            serde_json::json!({
                "traceId": "0c0c0c0c0c0c0c0c0c0c0c0c0c0c0c0c",
                "spanId": format!("{:016x}", u64::from(i) + 1),
                "name": "chat",
                "startTimeUnixNano": start.to_string(),
                "endTimeUnixNano": (start + 1_000_000).to_string(),
                "attributes": [{"key": "gen_ai.prompt",
                    "value": {"stringValue": format!("{i} {}", "j".repeat(50_000))}}]
            })
        })
        .collect();
    let body = serde_json::to_vec(&serde_json::json!({
        "resourceSpans": [{"resource": {"attributes": [{"key": "service.name",
            "value": {"stringValue": "json-svc"}}]},
            "scopeSpans": [{"scope": {"name": "s"}, "spans": spans}]}]
    }))
    .unwrap();
    assert!(body.len() > 9 << 20);
    let r = post_with(addr, "application/json", "identity", body).await;
    assert_eq!(
        r.status,
        StatusCode::OK,
        "{}",
        String::from_utf8_lossy(&r.body)
    );
    let p = project(tmp.path());
    assert_eq!(count(&server, p, 12), 200);
    let records = WalReader::new(tmp.path().join("wal"), u32::MAX)
        .read_from(Position::START)
        .unwrap();
    assert!(records.len() >= 3, "{} records", records.len());
    assert!(
        records.iter().all(|r| r.payload.len() < 5 << 20),
        "a record over 5 MiB"
    );
    server.shutdown().await;
    let server = qulight_ingest::start(config(tmp.path())).await.unwrap();
    assert_eq!(count(&server, p, 12), 200);
    server.shutdown().await;
}
