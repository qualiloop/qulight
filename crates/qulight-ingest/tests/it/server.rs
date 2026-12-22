//! OTLP ingest end to end, in process: HTTP protobuf and JSON, gzip and zstd, gRPC,
//! auth, limits, backpressure, partial success and concurrent writers.

#![allow(
    clippy::expect_used,
    clippy::unwrap_used,
    clippy::panic,
    reason = "test code fails loudly"
)]

use std::io::Write;
use std::net::SocketAddr;
use std::path::Path;

use bytes::Bytes;
use http::{HeaderMap, Request, StatusCode};
use http_body_util::{BodyExt, Full};
use hyper_util::client::legacy::Client;
use hyper_util::client::legacy::connect::HttpConnector;
use hyper_util::rt::TokioExecutor;
use opentelemetry_proto::tonic::collector::logs::v1::ExportLogsServiceRequest;
use opentelemetry_proto::tonic::collector::metrics::v1::ExportMetricsServiceRequest;
use opentelemetry_proto::tonic::collector::trace::v1::{
    ExportTraceServiceRequest, ExportTraceServiceResponse,
};
use opentelemetry_proto::tonic::logs::v1::{LogRecord, ResourceLogs, ScopeLogs};
use opentelemetry_proto::tonic::metrics::v1::{
    Gauge, Metric, NumberDataPoint, ResourceMetrics, ScopeMetrics, metric,
};
use opentelemetry_proto::tonic::trace::v1::{ResourceSpans, ScopeSpans, Span};
use prost::Message;
use qulight_catalog::Catalog;
use qulight_ingest::{AuthMode, Config, Running};
use qulight_wal::record::{Encoding, RecordHeader, Signal};
use qulight_wal::{Position, WalReader};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

const PROTOBUF: &str = "application/x-protobuf";
const JSON: &str = "application/json";

fn test_config(dir: &Path) -> Config {
    Config {
        data_dir: dir.to_path_buf(),
        http_listen: Some("127.0.0.1:0".parse().unwrap()),
        grpc_listen: Some("127.0.0.1:0".parse().unwrap()),
        ..Config::default()
    }
}

async fn start(config: Config) -> Running {
    qulight_ingest::start(config).await.expect("server starts")
}

fn span(trace: u8, id: u8, name: &str) -> Span {
    Span {
        trace_id: vec![trace; 16],
        span_id: vec![id; 8],
        name: name.to_owned(),
        start_time_unix_nano: 1_733_300_000_000_000_000,
        end_time_unix_nano: 1_733_300_001_000_000_000,
        ..Span::default()
    }
}

fn traces(spans: Vec<Span>) -> ExportTraceServiceRequest {
    ExportTraceServiceRequest {
        resource_spans: vec![ResourceSpans {
            scope_spans: vec![ScopeSpans {
                spans,
                ..ScopeSpans::default()
            }],
            ..ResourceSpans::default()
        }],
    }
}

fn logs(n: usize) -> ExportLogsServiceRequest {
    ExportLogsServiceRequest {
        resource_logs: vec![ResourceLogs {
            scope_logs: vec![ScopeLogs {
                log_records: (0..n)
                    .map(|i| LogRecord {
                        event_name: format!("claude_code.user_prompt.{i}"),
                        ..LogRecord::default()
                    })
                    .collect(),
                ..ScopeLogs::default()
            }],
            ..ResourceLogs::default()
        }],
    }
}

fn metrics() -> ExportMetricsServiceRequest {
    ExportMetricsServiceRequest {
        resource_metrics: vec![ResourceMetrics {
            scope_metrics: vec![ScopeMetrics {
                metrics: vec![Metric {
                    name: "gen_ai.client.token.usage".to_owned(),
                    data: Some(metric::Data::Gauge(Gauge {
                        data_points: vec![NumberDataPoint::default(); 4],
                    })),
                    ..Metric::default()
                }],
                ..ScopeMetrics::default()
            }],
            ..ResourceMetrics::default()
        }],
    }
}

fn gzip(data: &[u8]) -> Vec<u8> {
    let mut enc = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
    enc.write_all(data).unwrap();
    enc.finish().unwrap()
}

struct Reply {
    status: StatusCode,
    headers: HeaderMap,
    body: Bytes,
    trailers: Option<HeaderMap>,
}

async fn send(
    addr: SocketAddr,
    http2: bool,
    path: &str,
    headers: &[(&str, &str)],
    body: Vec<u8>,
) -> Reply {
    let client: Client<HttpConnector, Full<Bytes>> = Client::builder(TokioExecutor::new())
        .http2_only(http2)
        .build_http();
    let mut req = Request::post(format!("http://{addr}{path}"));
    for (k, v) in headers {
        req = req.header(*k, *v);
    }
    let resp = client
        .request(req.body(Full::new(Bytes::from(body))).unwrap())
        .await
        .expect("request");
    let status = resp.status();
    let headers = resp.headers().clone();
    let collected = resp.into_body().collect().await.unwrap();
    let trailers = collected.trailers().cloned();
    Reply {
        status,
        headers,
        body: collected.to_bytes(),
        trailers,
    }
}

async fn post(addr: SocketAddr, path: &str, headers: &[(&str, &str)], body: Vec<u8>) -> Reply {
    send(addr, false, path, headers, body).await
}

fn records(dir: &Path) -> Vec<(RecordHeader, Vec<u8>)> {
    WalReader::new(dir.join("wal"), u32::MAX)
        .read_from(Position::START)
        .unwrap()
        .into_iter()
        .map(|e| {
            let (h, body) = RecordHeader::decode(&e.payload).unwrap();
            (h, body.to_vec())
        })
        .collect()
}

#[tokio::test]
async fn protobuf_traces_are_logged_raw_and_readable_at_once() {
    let tmp = tempfile::tempdir().unwrap();
    let server = start(test_config(tmp.path())).await;
    let addr = server.http_addr().unwrap();
    let body = traces(vec![span(1, 1, "chat"), span(1, 2, "execute_tool")]).encode_to_vec();

    let r = post(
        addr,
        "/v1/traces",
        &[("content-type", PROTOBUF)],
        body.clone(),
    )
    .await;
    assert_eq!(r.status, StatusCode::OK);
    assert_eq!(r.headers["content-type"], PROTOBUF);
    let resp = ExportTraceServiceResponse::decode(r.body).unwrap();
    assert_eq!(resp.partial_success, None);

    // Read while the server is still running: acknowledged means on disk and readable.
    let recs = records(tmp.path());
    assert_eq!(recs.len(), 1);
    let (h, stored) = &recs[0];
    assert_eq!(h.signal, Signal::Traces);
    assert_eq!(h.encoding, Encoding::Protobuf);
    assert!(h.received_unix_nanos > 0);
    assert_eq!(stored, &body);

    let default = Catalog::open(&tmp.path().join("catalog.db"))
        .unwrap()
        .project("default")
        .unwrap()
        .unwrap();
    assert_eq!(h.project_id, default.id);
    server.shutdown().await;
}

#[tokio::test]
async fn acknowledged_spans_are_in_the_store_at_once_and_after_restart() {
    use opentelemetry_proto::tonic::common::v1::{AnyValue, KeyValue, any_value};
    use qulight_store::SpanStore;
    let attr = |k: &str, v: &str| KeyValue {
        key: k.to_owned(),
        value: Some(AnyValue {
            value: Some(any_value::Value::StringValue(v.to_owned())),
        }),
        ..KeyValue::default()
    };
    let tmp = tempfile::tempdir().unwrap();
    let server = start(test_config(tmp.path())).await;
    let addr = server.http_addr().unwrap();
    let mut chat = span(9, 1, "chat gpt-4o");
    chat.attributes = vec![
        attr("gen_ai.operation.name", "chat"),
        attr("gen_ai.request.model", "gpt-4o"),
        attr("gen_ai.conversation.id", "conv-1"),
        attr(
            "gen_ai.input.messages",
            r#"[{"role":"user","parts":[{"type":"text","content":"hello there"}]}]"#,
        ),
    ];
    let body = traces(vec![chat, span(9, 2, "execute_tool")]).encode_to_vec();
    let r = post(addr, "/v1/traces", &[("content-type", PROTOBUF)], body).await;
    assert_eq!(r.status, StatusCode::OK);
    let project = Catalog::open(&tmp.path().join("catalog.db"))
        .unwrap()
        .project("default")
        .unwrap()
        .unwrap()
        .id;
    let lookup = |store: &qulight_store::Engine| {
        let mut got = Vec::new();
        store
            .trace(project, &[9; 16], &mut |r| {
                got.push(r);
                Ok(())
            })
            .unwrap();
        got.sort_by_key(|r| r.span_id);
        got
    };
    // Right after the 200 OK, without waiting for any flush.
    let got = lookup(server.store());
    assert_eq!(got.len(), 2);
    assert_eq!(got[0].model, "gpt-4o");
    assert_eq!(got[0].session, "conv-1");
    assert!(String::from_utf8_lossy(&got[0].items[0]).contains("hello there"));
    let mut by_session = 0;
    server
        .store()
        .session(project, "conv-1", &mut |_| {
            by_session += 1;
            Ok(())
        })
        .unwrap();
    // The normaliser shares the session id with every span of the trace.
    assert_eq!(by_session, 2);
    server.shutdown().await;

    let server = start(test_config(tmp.path())).await;
    assert_eq!(lookup(server.store()), got);
    assert!(tmp.path().join("store").join("CHECKPOINT").is_file());
    server.shutdown().await;
}

#[tokio::test]
async fn json_gzip_and_zstd_for_all_three_signals() {
    let tmp = tempfile::tempdir().unwrap();
    let server = start(test_config(tmp.path())).await;
    let addr = server.http_addr().unwrap();

    let json_logs = br#"{"resourceLogs":[{"scopeLogs":[{"logRecords":[
        {"timeUnixNano":"1733300000000000000","eventName":"claude_code.api_request",
         "body":{"stringValue":"hi"},
         "attributes":[{"key":"session.id","value":{"stringValue":"s1"}}]}]}]}]}"#
        .to_vec();
    let r = post(
        addr,
        "/v1/logs",
        &[("content-type", "application/json; charset=utf-8")],
        json_logs.clone(),
    )
    .await;
    assert_eq!(r.status, StatusCode::OK);
    assert_eq!(r.headers["content-type"], JSON);
    assert_eq!(&r.body[..], b"{}");

    let metrics_body = metrics().encode_to_vec();
    let r = post(
        addr,
        "/v1/metrics",
        &[("content-type", PROTOBUF), ("content-encoding", "gzip")],
        gzip(&metrics_body),
    )
    .await;
    assert_eq!(r.status, StatusCode::OK);

    let trace_body = traces(vec![span(9, 9, "invoke_agent")]).encode_to_vec();
    let r = post(
        addr,
        "/v1/traces",
        &[("content-type", PROTOBUF), ("content-encoding", "zstd")],
        zstd::encode_all(&trace_body[..], 3).unwrap(),
    )
    .await;
    assert_eq!(r.status, StatusCode::OK);

    let recs = records(tmp.path());
    assert_eq!(recs.len(), 3);
    assert_eq!(
        (recs[0].0.signal, recs[0].0.encoding),
        (Signal::Logs, Encoding::Json)
    );
    assert_eq!(recs[0].1, json_logs);
    assert_eq!(
        (recs[1].0.signal, recs[1].0.encoding),
        (Signal::Metrics, Encoding::Protobuf)
    );
    assert_eq!(recs[1].1, metrics_body, "stored decompressed");
    assert_eq!(recs[2].0.signal, Signal::Traces);
    assert_eq!(recs[2].1, trace_body);
    server.shutdown().await;
}

#[tokio::test]
async fn partial_success_reports_and_drops_rejected_items() {
    let tmp = tempfile::tempdir().unwrap();
    let server = start(test_config(tmp.path())).await;
    let addr = server.http_addr().unwrap();

    let mut bad = span(0, 1, "no trace id");
    bad.trace_id = vec![0; 16];
    let req = traces(vec![span(1, 1, "good"), bad]);
    let r = post(
        addr,
        "/v1/traces",
        &[("content-type", PROTOBUF)],
        req.encode_to_vec(),
    )
    .await;
    assert_eq!(r.status, StatusCode::OK);
    let partial = ExportTraceServiceResponse::decode(r.body)
        .unwrap()
        .partial_success
        .unwrap();
    assert_eq!(partial.rejected_spans, 1);
    assert_ne!(partial.error_message, "");

    // JSON in, JSON partial success out; stored as the filtered protobuf.
    let json = br#"{"resourceSpans":[{"scopeSpans":[{"spans":[
        {"traceId":"5b8efff798038103d269b633813fc60c","spanId":"eee19b7ec3c1b174","name":"ok"},
        {"traceId":"5b8e","spanId":"eee19b7ec3c1b174","name":"short id"}]}]}]}"#;
    let r = post(addr, "/v1/traces", &[("content-type", JSON)], json.to_vec()).await;
    assert_eq!(r.status, StatusCode::OK);
    let v: serde_json::Value = serde_json::from_slice(&r.body).unwrap();
    assert_eq!(v["partialSuccess"]["rejectedSpans"], "1");

    // Everything rejected: 200 with partial success, nothing stored.
    let r = post(
        addr,
        "/v1/traces",
        &[("content-type", PROTOBUF)],
        traces(vec![Span::default()]).encode_to_vec(),
    )
    .await;
    assert_eq!(r.status, StatusCode::OK);
    assert_eq!(
        ExportTraceServiceResponse::decode(r.body)
            .unwrap()
            .partial_success
            .unwrap()
            .rejected_spans,
        1
    );

    let recs = records(tmp.path());
    assert_eq!(recs.len(), 2);
    let kept = ExportTraceServiceRequest::decode(&recs[0].1[..]).unwrap();
    assert_eq!(kept, traces(vec![span(1, 1, "good")]));
    assert_eq!(recs[1].0.encoding, Encoding::Protobuf);
    let kept = ExportTraceServiceRequest::decode(&recs[1].1[..]).unwrap();
    assert_eq!(kept.resource_spans[0].scope_spans[0].spans.len(), 1);
    assert_eq!(kept.resource_spans[0].scope_spans[0].spans[0].name, "ok");
    server.shutdown().await;
}

#[tokio::test]
async fn keys_are_required_off_loopback_or_when_configured() {
    let tmp = tempfile::tempdir().unwrap();
    let catalog = Catalog::open(&tmp.path().join("catalog.db")).unwrap();
    let key = catalog.create_key("team-a", "test").unwrap();
    let other = catalog.create_key("team-b", "test").unwrap();
    let mut config = test_config(tmp.path());
    config.auth = AuthMode::Required;
    let server = start(config).await;
    assert!(!server.anonymous_allowed());
    let addr = server.http_addr().unwrap();
    let body = || logs(1).encode_to_vec();

    let r = post(addr, "/v1/logs", &[("content-type", PROTOBUF)], body()).await;
    assert_eq!(r.status, StatusCode::UNAUTHORIZED);
    assert_eq!(r.headers["www-authenticate"], "Bearer");
    let status = qulight_status(&r.body);
    assert_eq!(status.0, 16);
    assert!(status.1.contains("missing API key"));

    let r = post(
        addr,
        "/v1/logs",
        &[
            ("content-type", PROTOBUF),
            ("authorization", "Bearer ql_wrong"),
        ],
        body(),
    )
    .await;
    assert_eq!(r.status, StatusCode::UNAUTHORIZED);

    let bearer = format!("Bearer {}", key.secret);
    let r = post(
        addr,
        "/v1/logs",
        &[("content-type", PROTOBUF), ("authorization", &bearer)],
        body(),
    )
    .await;
    assert_eq!(r.status, StatusCode::OK);
    let r = post(
        addr,
        "/v1/logs",
        &[("content-type", PROTOBUF), ("x-api-key", &other.secret)],
        body(),
    )
    .await;
    assert_eq!(r.status, StatusCode::OK);

    // Revocation applies to the running server at once.
    catalog.revoke_key(key.id).unwrap();
    let r = post(
        addr,
        "/v1/logs",
        &[("content-type", PROTOBUF), ("authorization", &bearer)],
        body(),
    )
    .await;
    assert_eq!(r.status, StatusCode::UNAUTHORIZED);

    let recs = records(tmp.path());
    assert_eq!(recs.len(), 2);
    assert_eq!(recs[0].0.project_id, key.project.id);
    assert_eq!(recs[1].0.project_id, other.project.id);
    server.shutdown().await;
}

#[tokio::test]
async fn grpc_takes_the_key_from_metadata() {
    let tmp = tempfile::tempdir().unwrap();
    let catalog = Catalog::open(&tmp.path().join("catalog.db")).unwrap();
    let key = catalog.create_key("team-a", "test").unwrap();
    let mut config = test_config(tmp.path());
    config.auth = AuthMode::Required;
    let server = start(config).await;
    let addr = server.grpc_addr().unwrap();
    let body = grpc_frame(&traces(vec![span(7, 7, "llm")]).encode_to_vec(), false);

    // No key in the metadata: refused as unauthenticated, nothing written.
    let grpc = [("content-type", "application/grpc"), ("te", "trailers")];
    let r = send(addr, true, TRACE_EXPORT, &grpc, body.clone()).await;
    assert_eq!(r.status, StatusCode::OK);
    assert_eq!(r.headers["grpc-status"], "16");
    assert_eq!(records(tmp.path()).len(), 0);

    // The same request with the key as metadata, either form, is taken.
    let bearer = format!("Bearer {}", key.secret);
    for (name, value) in [
        ("x-api-key", key.secret.as_str()),
        ("authorization", &bearer),
    ] {
        let headers = [
            ("content-type", "application/grpc"),
            ("te", "trailers"),
            (name, value),
        ];
        let r = send(addr, true, TRACE_EXPORT, &headers, body.clone()).await;
        assert_eq!(r.trailers.unwrap()["grpc-status"], "0", "{name}");
    }
    let recs = records(tmp.path());
    assert_eq!(recs.len(), 2);
    assert!(recs.iter().all(|r| r.0.project_id == key.project.id));
    server.shutdown().await;
}

#[tokio::test]
async fn a_wrong_key_is_refused_even_on_loopback() {
    let tmp = tempfile::tempdir().unwrap();
    let server = start(test_config(tmp.path())).await;
    assert!(server.anonymous_allowed());
    let r = post(
        server.http_addr().unwrap(),
        "/v1/traces",
        &[("content-type", PROTOBUF), ("x-api-key", "ql_guess")],
        traces(vec![span(1, 1, "x")]).encode_to_vec(),
    )
    .await;
    assert_eq!(r.status, StatusCode::UNAUTHORIZED);
    server.shutdown().await;
}

/// (code, message) from a protobuf google.rpc.Status body.
fn qulight_status(body: &[u8]) -> (i32, String) {
    #[derive(Clone, PartialEq, Message)]
    struct Status {
        #[prost(int32, tag = "1")]
        code: i32,
        #[prost(string, tag = "2")]
        message: String,
    }
    let s = Status::decode(body).unwrap();
    (s.code, s.message)
}

#[tokio::test]
async fn bad_requests_get_the_right_status() {
    let tmp = tempfile::tempdir().unwrap();
    let mut config = test_config(tmp.path());
    config.max_body_bytes = 4096;
    config.max_decoded_bytes = 8192;
    let server = start(config).await;
    let addr = server.http_addr().unwrap();
    let pb = [("content-type", PROTOBUF)];

    let r = post(
        addr,
        "/v1/traces",
        &[("content-type", "text/plain")],
        b"x".to_vec(),
    )
    .await;
    assert_eq!(r.status, StatusCode::UNSUPPORTED_MEDIA_TYPE);
    let r = post(
        addr,
        "/v1/traces",
        &[("content-type", PROTOBUF), ("content-encoding", "br")],
        b"x".to_vec(),
    )
    .await;
    assert_eq!(r.status, StatusCode::UNSUPPORTED_MEDIA_TYPE);

    let r = post(addr, "/v1/traces", &pb, vec![0xff, 0xff, 0xff, 0xff]).await;
    assert_eq!(r.status, StatusCode::BAD_REQUEST);
    assert_eq!(qulight_status(&r.body).0, 3);
    let r = post(
        addr,
        "/v1/traces",
        &[("content-type", JSON)],
        b"{oops".to_vec(),
    )
    .await;
    assert_eq!(r.status, StatusCode::BAD_REQUEST);
    let v: serde_json::Value = serde_json::from_slice(&r.body).unwrap();
    assert_eq!(v["code"], 3);
    let r = post(
        addr,
        "/v1/traces",
        &[("content-type", PROTOBUF), ("content-encoding", "gzip")],
        b"not gzip at all".to_vec(),
    )
    .await;
    assert_eq!(r.status, StatusCode::BAD_REQUEST);

    // Over the size as sent, and a small gzip that inflates past the decoded limit.
    let r = post(addr, "/v1/traces", &pb, vec![0u8; 5000]).await;
    assert_eq!(r.status, StatusCode::PAYLOAD_TOO_LARGE);
    let bomb = gzip(&vec![0u8; 100_000]);
    assert!(bomb.len() < 4096);
    let r = post(
        addr,
        "/v1/traces",
        &[("content-type", PROTOBUF), ("content-encoding", "gzip")],
        bomb,
    )
    .await;
    assert_eq!(r.status, StatusCode::PAYLOAD_TOO_LARGE);

    let client: Client<HttpConnector, Full<Bytes>> =
        Client::builder(TokioExecutor::new()).build_http();
    let get = |path: &str| {
        Request::get(format!("http://{addr}{path}"))
            .body(Full::new(Bytes::new()))
            .unwrap()
    };
    let r = client.request(get("/v1/traces")).await.unwrap();
    assert_eq!(r.status(), StatusCode::METHOD_NOT_ALLOWED);
    let r = client.request(get("/nope")).await.unwrap();
    assert_eq!(r.status(), StatusCode::NOT_FOUND);
    let r = client.request(get("/health")).await.unwrap();
    assert_eq!(r.status(), StatusCode::OK);

    assert_eq!(records(tmp.path()).len(), 0);
    server.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn backpressure_answers_429_while_the_budget_is_used() {
    let tmp = tempfile::tempdir().unwrap();
    let mut config = test_config(tmp.path());
    config.max_body_bytes = 64 * 1024;
    config.max_decoded_bytes = 64 * 1024;
    config.max_inflight_bytes = 128 * 1024;
    let server = start(config).await;
    let addr = server.http_addr().unwrap();
    assert_eq!(server.inflight_bytes(), 0);

    // Two requests sent all but their last bytes hold about 80 KiB of the 128 KiB budget
    // (the server reserves the declared length when it starts reading a body). Plain
    // sockets, so nothing but the server decides when the bytes are read.
    let mut held = Vec::new();
    let mut held_bytes = 0;
    for n in 0..2u8 {
        let full = traces(vec![span(3, n + 1, &"x".repeat(40 * 1024))]).encode_to_vec();
        let (first, rest) = full.split_at(full.len() - 10);
        let mut stream = tokio::net::TcpStream::connect(addr).await.unwrap();
        let request_head = format!(
            "POST /v1/traces HTTP/1.1\r\nhost: localhost\r\ncontent-type: {PROTOBUF}\r\ncontent-length: {}\r\n\r\n",
            full.len()
        );
        stream.write_all(request_head.as_bytes()).await.unwrap();
        stream.write_all(first).await.unwrap();
        held_bytes += full.len();
        held.push((stream, rest.to_vec()));
    }
    // Wait (as long as a loaded machine needs) until the server has started both bodies.
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(120);
    while server.inflight_bytes() < held_bytes {
        assert!(
            std::time::Instant::now() < deadline,
            "server reserved only {} of {held_bytes} held bytes",
            server.inflight_bytes()
        );
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
    }

    // A valid 28 KiB request is checked in place, with no decoded form: it fits in the
    // 48 KiB left.
    let valid = traces(vec![span(4, 4, &"v".repeat(28 * 1024))]).encode_to_vec();
    let r = post(addr, "/v1/traces", &[("content-type", PROTOBUF)], valid).await;
    assert_eq!(r.status, StatusCode::OK);
    assert_eq!(server.inflight_bytes(), held_bytes);

    // With a span to reject it is decoded: 28 KiB as sent plus its 28 KiB decoded form do
    // not fit in the 48 KiB left.
    let small = traces(vec![span(4, 4, &"y".repeat(28 * 1024)), span(0, 1, "bad")]).encode_to_vec();
    let r = post(
        addr,
        "/v1/traces",
        &[("content-type", PROTOBUF)],
        small.clone(),
    )
    .await;
    assert_eq!(r.status, StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(r.headers["retry-after"], "1");
    // A refused request gives back everything it reserved.
    assert_eq!(server.inflight_bytes(), held_bytes);

    // Finish the held requests one by one; the budget frees up and the retry succeeds.
    for (mut stream, rest) in held {
        stream.write_all(&rest).await.unwrap();
        let mut response = Vec::new();
        let mut buf = [0u8; 1024];
        while !response.windows(4).any(|w| w == b"\r\n\r\n") {
            let n = stream.read(&mut buf).await.unwrap();
            assert!(n > 0, "connection closed without a response");
            response.extend_from_slice(&buf[..n]);
        }
        let status_line = String::from_utf8_lossy(&response);
        assert!(status_line.starts_with("HTTP/1.1 200"), "{status_line}");
    }
    let r = post(addr, "/v1/traces", &[("content-type", PROTOBUF)], small).await;
    assert_eq!(r.status, StatusCode::OK);
    assert_eq!(records(tmp.path()).len(), 4);
    assert_eq!(server.inflight_bytes(), 0);
    server.shutdown().await;
}

#[tokio::test]
async fn decoded_data_counts_against_the_budget() {
    let tmp = tempfile::tempdir().unwrap();
    let mut config = test_config(tmp.path());
    config.max_body_bytes = 64 * 1024;
    config.max_decoded_bytes = 64 * 1024;
    config.max_inflight_bytes = 128 * 1024;
    let server = start(config).await;
    let addr = server.http_addr().unwrap();

    // 20 KB on the wire (two bytes per empty attribute), far more once decoded: it can
    // never fit the 128 KiB budget, so it is refused as too large rather than busy.
    let mut wide = span(5, 5, "wide");
    wide.attributes = vec![opentelemetry_proto::tonic::common::v1::KeyValue::default(); 10_000];
    let body = traces(vec![wide]).encode_to_vec();
    assert!(body.len() < 32 * 1024);
    let r = post(addr, "/v1/traces", &[("content-type", PROTOBUF)], body).await;
    assert_eq!(r.status, StatusCode::PAYLOAD_TOO_LARGE);
    assert_eq!(server.inflight_bytes(), 0);

    let ok = traces(vec![span(5, 6, "narrow")]).encode_to_vec();
    let r = post(addr, "/v1/traces", &[("content-type", PROTOBUF)], ok).await;
    assert_eq!(r.status, StatusCode::OK);
    assert_eq!(records(tmp.path()).len(), 1);
    server.shutdown().await;
}

fn grpc_frame(message: &[u8], compressed: bool) -> Vec<u8> {
    let mut out = vec![u8::from(compressed)];
    out.extend_from_slice(&u32::try_from(message.len()).unwrap().to_be_bytes());
    out.extend_from_slice(message);
    out
}

const TRACE_EXPORT: &str = "/opentelemetry.proto.collector.trace.v1.TraceService/Export";
const LOGS_EXPORT: &str = "/opentelemetry.proto.collector.logs.v1.LogsService/Export";

#[tokio::test]
async fn grpc_export_on_both_ports() {
    let tmp = tempfile::tempdir().unwrap();
    let server = start(test_config(tmp.path())).await;
    let grpc = [("content-type", "application/grpc"), ("te", "trailers")];
    let body = traces(vec![span(5, 5, "llm")]).encode_to_vec();

    for addr in [server.grpc_addr().unwrap(), server.http_addr().unwrap()] {
        let r = send(addr, true, TRACE_EXPORT, &grpc, grpc_frame(&body, false)).await;
        assert_eq!(r.status, StatusCode::OK);
        assert_eq!(r.headers["content-type"], "application/grpc");
        assert_eq!(r.trailers.unwrap()["grpc-status"], "0");
        assert_eq!(r.body[0], 0);
        let resp = ExportTraceServiceResponse::decode(&r.body[5..]).unwrap();
        assert_eq!(resp.partial_success, None);
    }

    // Compressed message.
    let logs_body = logs(3).encode_to_vec();
    let r = send(
        server.grpc_addr().unwrap(),
        true,
        LOGS_EXPORT,
        &[
            ("content-type", "application/grpc+proto"),
            ("grpc-encoding", "gzip"),
        ],
        grpc_frame(&gzip(&logs_body), true),
    )
    .await;
    assert_eq!(r.trailers.unwrap()["grpc-status"], "0");

    // Partial success travels in the response message.
    let r = send(
        server.grpc_addr().unwrap(),
        true,
        TRACE_EXPORT,
        &grpc,
        grpc_frame(
            &traces(vec![span(5, 6, "ok"), Span::default()]).encode_to_vec(),
            false,
        ),
    )
    .await;
    let resp = ExportTraceServiceResponse::decode(&r.body[5..]).unwrap();
    assert_eq!(resp.partial_success.unwrap().rejected_spans, 1);

    // Errors are trailers-only responses.
    let r = send(
        server.grpc_addr().unwrap(),
        true,
        TRACE_EXPORT,
        &[
            ("content-type", "application/grpc"),
            ("x-api-key", "ql_bad"),
        ],
        grpc_frame(&body, false),
    )
    .await;
    assert_eq!(r.status, StatusCode::OK);
    assert_eq!(r.headers["grpc-status"], "16");
    let r = send(
        server.grpc_addr().unwrap(),
        true,
        "/some.Other/Method",
        &grpc,
        grpc_frame(&body, false),
    )
    .await;
    assert_eq!(r.headers["grpc-status"], "12");
    // OTel Arrow (OTAP) streams get UNIMPLEMENTED too: the Collector's `otelarrow`
    // exporter takes that as its cue to fall back to plain OTLP/gRPC (docs/send-data.md).
    for path in [
        "/opentelemetry.proto.experimental.arrow.v1.ArrowTracesService/ArrowTraces",
        "/opentelemetry.proto.experimental.arrow.v1.ArrowLogsService/ArrowLogs",
        "/opentelemetry.proto.experimental.arrow.v1.ArrowMetricsService/ArrowMetrics",
    ] {
        let r = send(
            server.grpc_addr().unwrap(),
            true,
            path,
            &grpc,
            grpc_frame(&body, false),
        )
        .await;
        assert_eq!(r.headers["grpc-status"], "12", "{path}");
    }
    let r = send(
        server.grpc_addr().unwrap(),
        true,
        TRACE_EXPORT,
        &grpc,
        vec![0, 0, 0, 0, 9, 1],
    )
    .await;
    assert_eq!(r.headers["grpc-status"], "3");

    let recs = records(tmp.path());
    assert_eq!(recs.len(), 4);
    assert_eq!(recs[0].1, body);
    assert_eq!(recs[2].0.signal, Signal::Logs);
    assert_eq!(recs[2].1, logs_body, "stored decompressed");
    server.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn concurrent_writers_over_http1_http2_and_grpc() {
    let tmp = tempfile::tempdir().unwrap();
    let server = start(test_config(tmp.path())).await;
    let http = server.http_addr().unwrap();
    let grpc = server.grpc_addr().unwrap();
    let clients = 24;
    let per_client = 25;
    let mut tasks = Vec::new();
    for c in 0..clients {
        tasks.push(tokio::spawn(async move {
            let mut sent = Vec::new();
            for i in 0..per_client {
                let name = format!("client {c} request {i}");
                let body = traces(vec![span(7, 7, &name)]).encode_to_vec();
                let r = match c % 3 {
                    0 => {
                        post(
                            http,
                            "/v1/traces",
                            &[("content-type", PROTOBUF)],
                            body.clone(),
                        )
                        .await
                    }
                    1 => {
                        send(
                            http,
                            true,
                            "/v1/traces",
                            &[("content-type", PROTOBUF)],
                            body.clone(),
                        )
                        .await
                    }
                    _ => {
                        send(
                            grpc,
                            true,
                            TRACE_EXPORT,
                            &[("content-type", "application/grpc")],
                            grpc_frame(&body, false),
                        )
                        .await
                    }
                };
                assert_eq!(r.status, StatusCode::OK);
                if let Some(t) = r.trailers {
                    assert_eq!(t["grpc-status"], "0");
                }
                sent.push(body);
            }
            sent
        }));
    }
    let mut expected = Vec::new();
    for t in tasks {
        expected.extend(t.await.unwrap());
    }
    let mut stored: Vec<Vec<u8>> = records(tmp.path()).into_iter().map(|(_, b)| b).collect();
    assert_eq!(stored.len(), clients * per_client);
    expected.sort();
    stored.sort();
    assert_eq!(stored, expected);
    server.shutdown().await;
}

#[tokio::test]
async fn restart_recovers_a_torn_tail_and_keeps_acknowledged_data() {
    let tmp = tempfile::tempdir().unwrap();
    let server = start(test_config(tmp.path())).await;
    let addr = server.http_addr().unwrap();
    for i in 0..5u8 {
        let r = post(
            addr,
            "/v1/traces",
            &[("content-type", PROTOBUF)],
            traces(vec![span(i + 1, 1, "before crash")]).encode_to_vec(),
        )
        .await;
        assert_eq!(r.status, StatusCode::OK);
    }
    server.shutdown().await;

    // A write the crash cut short: a frame header promising more bytes than follow.
    let segment = tmp.path().join("wal").join("00000000000000000001.wal");
    let mut f = std::fs::OpenOptions::new()
        .append(true)
        .open(&segment)
        .unwrap();
    f.write_all(&500u32.to_le_bytes()).unwrap();
    f.write_all(&[0xab; 40]).unwrap();
    drop(f);

    let server = start(test_config(tmp.path())).await;
    assert_eq!(server.recovery().truncated_bytes, 44);
    assert_eq!(server.recovery().records_in_active_segment, 5);
    let r = post(
        server.http_addr().unwrap(),
        "/v1/traces",
        &[("content-type", PROTOBUF)],
        traces(vec![span(9, 1, "after crash")]).encode_to_vec(),
    )
    .await;
    assert_eq!(r.status, StatusCode::OK);
    let recs = records(tmp.path());
    assert_eq!(recs.len(), 6);
    server.shutdown().await;
}

#[tokio::test]
async fn a_second_server_on_the_same_data_folder_is_refused() {
    let tmp = tempfile::tempdir().unwrap();
    let server = start(test_config(tmp.path())).await;
    let err = qulight_ingest::start(test_config(tmp.path()))
        .await
        .unwrap_err();
    assert!(
        err.to_string().contains("in use by another process"),
        "{err}"
    );
    server.shutdown().await;
}

#[tokio::test]
async fn keyless_requests_must_name_a_loopback_host_and_not_come_through_a_proxy() {
    let tmp = tempfile::tempdir().unwrap();
    let server = start(test_config(tmp.path())).await;
    assert!(server.anonymous_allowed());
    let addr = server.http_addr().unwrap();
    let body = || traces(vec![span(1, 1, "x")]).encode_to_vec();

    for host in ["localhost:4318", "127.0.0.1", "[::1]:4318", "app.localhost"] {
        let r = post(
            addr,
            "/v1/traces",
            &[("content-type", PROTOBUF), ("host", host)],
            body(),
        )
        .await;
        assert_eq!(r.status, StatusCode::OK, "{host}");
    }
    // DNS rebinding: a web page's own name pointed at 127.0.0.1.
    for host in ["evil.example:4318", "localhost.evil.example", "10.0.0.1"] {
        let r = post(
            addr,
            "/v1/traces",
            &[("content-type", PROTOBUF), ("host", host)],
            body(),
        )
        .await;
        assert_eq!(r.status, StatusCode::UNAUTHORIZED, "{host}");
        assert!(
            qulight_status(&r.body)
                .1
                .contains("only taken from this machine")
        );
    }
    // A reverse proxy on the same machine forwarding outside traffic.
    for header in [
        "x-forwarded-for",
        "forwarded",
        "x-real-ip",
        "x-forwarded-host",
    ] {
        let r = post(
            addr,
            "/v1/traces",
            &[("content-type", PROTOBUF), (header, "203.0.113.9")],
            body(),
        )
        .await;
        assert_eq!(r.status, StatusCode::UNAUTHORIZED, "{header}");
    }
    // gRPC goes through the same check.
    let r = send(
        server.grpc_addr().unwrap(),
        true,
        "/opentelemetry.proto.collector.trace.v1.TraceService/Export",
        &[
            ("content-type", "application/grpc"),
            ("x-forwarded-for", "203.0.113.9"),
        ],
        grpc_frame(&body(), false),
    )
    .await;
    assert_eq!(r.headers["grpc-status"], "16");
    // auth = none keeps taking everything.
    server.shutdown().await;
    let mut config = test_config(tmp.path());
    config.auth = AuthMode::None;
    let server = start(config).await;
    let r = post(
        server.http_addr().unwrap(),
        "/v1/traces",
        &[("content-type", PROTOBUF), ("host", "evil.example")],
        body(),
    )
    .await;
    assert_eq!(r.status, StatusCode::OK);
    server.shutdown().await;
}

/// Many empty items: a small body that would decode into gigabytes of structs.
#[tokio::test]
async fn decode_amplification_is_refused_before_decoding() {
    let tmp = tempfile::tempdir().unwrap();
    let server = start(test_config(tmp.path())).await;
    let addr = server.http_addr().unwrap();

    let spans: Vec<u8> = [0x12u8, 0x00].repeat(2_000_000);
    let mut scope = vec![0x12];
    prost::encoding::encode_varint(spans.len() as u64, &mut scope);
    scope.extend_from_slice(&spans);
    let mut bomb = vec![0x0a];
    prost::encoding::encode_varint(scope.len() as u64, &mut bomb);
    bomb.extend_from_slice(&scope);
    assert!(bomb.len() < 5 << 20);
    let r = post(
        addr,
        "/v1/traces",
        &[("content-type", PROTOBUF), ("content-encoding", "gzip")],
        gzip(&bomb),
    )
    .await;
    assert_eq!(r.status, StatusCode::PAYLOAD_TOO_LARGE);
    assert!(qulight_status(&r.body).1.contains("memory to decode"));

    let json = format!(
        r#"{{"resourceSpans":[{{"scopeSpans":[{{"spans":[{}]}}]}}]}}"#,
        vec!["{}"; 1_000_000].join(",")
    );
    let r = post(
        addr,
        "/v1/traces",
        &[("content-type", JSON)],
        json.into_bytes(),
    )
    .await;
    assert_eq!(r.status, StatusCode::PAYLOAD_TOO_LARGE);

    // A normal batch is still taken, and the budget is whole again afterwards.
    let ok = traces(
        (0..512u16)
            .map(|i| span(1, u8::try_from(i % 250 + 1).unwrap(), "chat"))
            .collect(),
    );
    let r = post(
        addr,
        "/v1/traces",
        &[("content-type", PROTOBUF)],
        ok.encode_to_vec(),
    )
    .await;
    assert_eq!(r.status, StatusCode::OK);
    assert_eq!(records(tmp.path()).len(), 1);
    server.shutdown().await;
}

#[cfg(unix)]
#[tokio::test]
async fn data_folder_is_private() {
    use std::os::unix::fs::PermissionsExt;
    let tmp = tempfile::tempdir().unwrap();
    let data = tmp.path().join("data");
    let server = start(test_config(&data)).await;
    server.shutdown().await;
    let mode = |p: &Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode(&data), 0o700);
    assert_eq!(mode(&data.join("wal")), 0o700);
    assert_eq!(mode(&data.join("catalog.db")), 0o600);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn update_readiness_confirms_the_expected_version() {
    let temp = tempfile::tempdir().unwrap();
    let server = start(test_config(temp.path())).await;
    let url = format!("http://{}", server.http_addr().unwrap());
    let version = env!("CARGO_PKG_VERSION");
    let mut ready = false;
    for _ in 0..100 {
        if qulight_ingest::health::ready(&url, version) {
            ready = true;
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    assert!(ready);
    assert!(!qulight_ingest::health::ready(&url, "0.0.0-wrong"));
    server.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn failed_day_open_is_not_ready_for_upgrade() {
    let temp = tempfile::tempdir().unwrap();
    let store = temp.path().join("store");
    std::fs::create_dir_all(&store).unwrap();
    // A project file where a directory is required fails asynchronous opening.
    std::fs::write(store.join("p1"), b"bad").unwrap();
    let server = start(test_config(temp.path())).await;
    let url = format!("http://{}", server.http_addr().unwrap());
    let _ = server.store().recovery();
    assert!(!server.store().ready());
    assert!(!qulight_ingest::health::ready(
        &url,
        env!("CARGO_PKG_VERSION")
    ));
    server.shutdown().await;
}
