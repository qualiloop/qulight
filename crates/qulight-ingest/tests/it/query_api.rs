//! The query and export API on the ingest server: send OTLP, read it back over HTTP with
//! read keys, ingest-only keys, Langfuse-style Basic auth and no key on loopback.

#![allow(
    clippy::too_many_lines,
    clippy::many_single_char_names,
    clippy::items_after_statements,
    clippy::naive_bytecount,
    clippy::expect_used,
    clippy::unwrap_used,
    clippy::panic,
    reason = "test code fails loudly"
)]

use std::net::SocketAddr;
use std::path::Path;

use bytes::Bytes;
use http::{Request, StatusCode};
use http_body_util::{BodyExt, Empty, Full};
use hyper_util::client::legacy::Client;
use hyper_util::rt::TokioExecutor;
use qulight_catalog::{Catalog, Scope};
use qulight_ingest::{AuthMode, Config};
use serde_json::{Value as Json, json};

fn config(dir: &Path) -> Config {
    Config {
        data_dir: dir.to_path_buf(),
        http_listen: Some("127.0.0.1:0".parse().unwrap()),
        grpc_listen: None,
        ..Config::default()
    }
}

/// An OTLP/JSON trace: a chat call with input and output messages in a session.
fn otlp_body(trace: &str, session: &str) -> Vec<u8> {
    let s = |k: &str, v: &str| json!({"key": k, "value": {"stringValue": v}});
    let i = |k: &str, v: i64| json!({"key": k, "value": {"intValue": v.to_string()}});
    serde_json::to_vec(&json!({"resourceSpans": [{
        "resource": {"attributes": [s("service.name", "shop")]},
        "scopeSpans": [{"spans": [{
            "traceId": trace,
            "spanId": "0000000000000001",
            "name": "chat gpt-4o",
            "kind": 3,
            "startTimeUnixNano": "1796090400000000000",
            "endTimeUnixNano": "1796090401000000000",
            "attributes": [
                s("gen_ai.operation.name", "chat"),
                s("gen_ai.provider.name", "openai"),
                s("gen_ai.request.model", "gpt-4o"),
                s("gen_ai.conversation.id", session),
                i("gen_ai.usage.input_tokens", 12),
                i("gen_ai.usage.output_tokens", 5),
                s("gen_ai.input.messages", r#"[{"role":"user","parts":[{"type":"text","content":"where is my order?"}]}]"#),
                s("gen_ai.output.messages", r#"[{"role":"assistant","parts":[{"type":"text","content":"It ships today."}],"finish_reason":"stop"}]"#),
            ],
        }]}],
    }]}))
    .unwrap()
}

async fn call(
    addr: SocketAddr,
    method: &str,
    path: &str,
    headers: &[(&str, &str)],
    body: Option<Vec<u8>>,
) -> (StatusCode, http::HeaderMap, Bytes) {
    let client = Client::builder(TokioExecutor::new()).build_http::<Full<Bytes>>();
    let mut req = Request::builder()
        .method(method)
        .uri(format!("http://{addr}{path}"));
    for (k, v) in headers {
        req = req.header(*k, *v);
    }
    let resp = client
        .request(
            req.body(Full::new(Bytes::from(body.unwrap_or_default())))
                .unwrap(),
        )
        .await
        .unwrap();
    let status = resp.status();
    let headers = resp.headers().clone();
    let body = resp.into_body().collect().await.unwrap().to_bytes();
    (status, headers, body)
}

async fn get(addr: SocketAddr, path: &str, headers: &[(&str, &str)]) -> (StatusCode, Json) {
    let (s, _, b) = call(addr, "GET", path, headers, None).await;
    (s, serde_json::from_slice(&b).unwrap_or(Json::Null))
}

const TRACE: &str = "5b8efff798038103d269b633813fc60c";

#[tokio::test]
async fn read_keys_read_and_ingest_keys_do_not() {
    let tmp = tempfile::tempdir().unwrap();
    let catalog = Catalog::open(&tmp.path().join("catalog.db")).unwrap();
    let ingest = catalog.create_key("shop", "app").unwrap();
    let read = catalog
        .create_scoped_key("shop", "ui", Scope::Read)
        .unwrap();
    let full = catalog
        .create_scoped_key("shop", "ci", Scope::Full)
        .unwrap();
    let other = catalog.create_scoped_key("other", "", Scope::Read).unwrap();
    let mut cfg = config(tmp.path());
    cfg.auth = AuthMode::Required;
    let server = qulight_ingest::start(cfg).await.unwrap();
    let addr = server.http_addr().unwrap();

    // Read-only keys cannot send data; ingest and full keys can.
    let send = |key: String| async move {
        call(
            addr,
            "POST",
            "/v1/traces",
            &[("content-type", "application/json"), ("x-api-key", &key)],
            Some(otlp_body(TRACE, "conv-7")),
        )
        .await
        .0
    };
    assert_eq!(send(read.secret.clone()).await, StatusCode::UNAUTHORIZED);
    assert_eq!(send(ingest.secret.clone()).await, StatusCode::OK);
    assert_eq!(send(full.secret.clone()).await, StatusCode::OK);

    let bearer = |k: &str| format!("Bearer {k}");
    let path = "/api/v1/traces?from=2026-12-01&to=2026-12-02";
    let (s, v) = get(addr, path, &[]).await;
    assert_eq!(s, StatusCode::UNAUTHORIZED);
    assert!(v["error"]["message"].is_string());
    let (s, v) = get(addr, path, &[("authorization", &bearer(&ingest.secret))]).await;
    assert_eq!(s, StatusCode::FORBIDDEN, "{v}");
    let (s, v) = get(addr, path, &[("authorization", &bearer(&read.secret))]).await;
    assert_eq!(s, StatusCode::OK, "{v}");
    let data = v["data"].as_array().unwrap();
    assert_eq!(data.len(), 1);
    assert_eq!(data[0]["trace_id"], TRACE);
    assert_eq!(data[0]["session_id"], "conv-7");
    assert_eq!(data[0]["models"], json!(["gpt-4o"]));
    // Sent twice (two keys): the same span ids, merged into one span, counted once.
    assert_eq!(data[0]["usage"]["input_tokens"], 12);
    let (s, _) = get(addr, path, &[("x-api-key", &full.secret)]).await;
    assert_eq!(s, StatusCode::OK);
    // Another project's read key sees nothing of this project.
    let (s, v) = get(addr, path, &[("x-api-key", &other.secret)]).await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(v["data"].as_array().unwrap().len(), 0);

    // The session reads back with its messages.
    let (s, v) = get(
        addr,
        "/api/v1/sessions/conv-7",
        &[("x-api-key", &read.secret)],
    )
    .await;
    assert_eq!(s, StatusCode::OK);
    let texts: Vec<&str> = v["content"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|c| c["parts"][0]["text"].as_str())
        .collect();
    assert_eq!(texts, ["where is my order?", "It ships today."]);

    // Langfuse clients send Basic auth: public key as user, secret key as password.
    use base64_otlp::Engine as _;
    let basic = format!(
        "Basic {}",
        base64_otlp::engine::general_purpose::STANDARD.encode(format!("pk-lf-x:{}", read.secret))
    );
    let (s, v) = get(
        addr,
        &format!("/api/public/traces/{TRACE}"),
        &[("authorization", &basic)],
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!(v["observations"][0]["type"], "GENERATION");
    assert_eq!(v["observations"][0]["output"]["content"], "It ships today.");
    let (s, v) = get(
        addr,
        "/api/public/sessions/conv-7",
        &[("authorization", &basic)],
    )
    .await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(v["projectId"], "shop");

    // Streamed export over HTTP.
    let (s, h, body) = call(
        addr,
        "GET",
        "/api/v1/export?session_id=conv-7&format=jsonl",
        &[("x-api-key", &read.secret)],
        None,
    )
    .await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(h["content-type"], "application/x-ndjson");
    assert!(
        h["content-disposition"]
            .to_str()
            .unwrap()
            .contains("qulight-export.jsonl")
    );
    // One line: the span sent twice is one span.
    assert_eq!(body.iter().filter(|b| **b == b'\n').count(), 1);

    // The OTLP export sends back into another project and reads the same.
    let (s, _, otlp) = call(
        addr,
        "GET",
        "/api/v1/export?session_id=conv-7&format=otlp",
        &[("x-api-key", &read.secret)],
        None,
    )
    .await;
    assert_eq!(s, StatusCode::OK);
    let copy = catalog.create_scoped_key("copy", "", Scope::Full).unwrap();
    let (s, _, _) = call(
        addr,
        "POST",
        "/v1/traces",
        &[
            ("content-type", "application/json"),
            ("x-api-key", &copy.secret),
        ],
        Some(otlp.to_vec()),
    )
    .await;
    assert_eq!(s, StatusCode::OK);
    let (s, a) = get(
        addr,
        "/api/v1/sessions/conv-7",
        &[("x-api-key", &read.secret)],
    )
    .await;
    assert_eq!(s, StatusCode::OK);
    let (s, b) = get(
        addr,
        "/api/v1/sessions/conv-7",
        &[("x-api-key", &copy.secret)],
    )
    .await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(a["content"], b["content"]);
    assert_eq!(a["threads"], b["threads"]);
    // The call was sent twice with the same ids: one span in both projects.
    assert_eq!(a["session"]["usage"]["input_tokens"], 12);
    assert_eq!(b["session"]["usage"]["input_tokens"], 12);
    assert_eq!(a["session"]["models"], b["session"]["models"]);

    // No key needed for the spec and the health check; only GET is allowed.
    let (s, v) = get(addr, "/api/v1/openapi.json", &[]).await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(v["openapi"], "3.1.0");
    let (s, _) = get(addr, "/api/public/health", &[]).await;
    assert_eq!(s, StatusCode::OK);
    let (s, h, _) = call(addr, "POST", "/api/v1/traces", &[], Some(vec![])).await;
    assert_eq!(s, StatusCode::METHOD_NOT_ALLOWED);
    assert_eq!(h["allow"], "GET, DELETE");
    let (s, h, _) = call(addr, "PUT", "/api/v1/usage", &[], Some(vec![])).await;
    assert_eq!(s, StatusCode::METHOD_NOT_ALLOWED);
    assert_eq!(h["allow"], "GET");
    server.shutdown().await;
}

/// Whether any write-ahead log segment holds `text`.
fn log_has(dir: &Path, text: &[u8]) -> bool {
    std::fs::read_dir(dir.join("wal"))
        .unwrap()
        .filter_map(Result::ok)
        .filter_map(|e| std::fs::read(e.path()).ok())
        .any(|b| b.windows(text.len()).any(|w| w == text))
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn deletes_need_an_admin_key_and_are_audited() {
    let tmp = tempfile::tempdir().unwrap();
    let catalog = Catalog::open(&tmp.path().join("catalog.db")).unwrap();
    let full = catalog
        .create_scoped_key("shop", "ci", Scope::Full)
        .unwrap();
    let admin = catalog
        .create_scoped_key("shop", "dpo", Scope::Admin)
        .unwrap();
    let mut cfg = config(tmp.path());
    cfg.auth = AuthMode::Required;
    let server = qulight_ingest::start(cfg).await.unwrap();
    let addr = server.http_addr().unwrap();
    let (s, _, _) = call(
        addr,
        "POST",
        "/v1/traces",
        &[
            ("content-type", "application/json"),
            ("x-api-key", &full.secret),
        ],
        Some(otlp_body(TRACE, "conv-7")),
    )
    .await;
    assert_eq!(s, StatusCode::OK);
    let secret = b"where is my order?";
    assert!(log_has(tmp.path(), secret));

    let path = format!("/api/v1/traces?trace_id={TRACE}");
    let del = |key: Option<String>, path: String| async move {
        let h: Vec<(&str, String)> = key.map(|k| ("x-api-key", k)).into_iter().collect();
        let h: Vec<(&str, &str)> = h.iter().map(|(a, b)| (*a, b.as_str())).collect();
        let (s, _, b) = call(addr, "DELETE", &path, &h, None).await;
        (s, serde_json::from_slice::<Json>(&b).unwrap_or(Json::Null))
    };
    let (s, _) = del(None, path.clone()).await;
    assert_eq!(s, StatusCode::UNAUTHORIZED);
    let (s, v) = del(Some(full.secret.clone()), path.clone()).await;
    assert_eq!(s, StatusCode::FORBIDDEN, "{v}");
    assert!(
        v["error"]["message"]
            .as_str()
            .unwrap()
            .contains("--scope admin"),
        "{v}"
    );
    let (s, v) = del(Some(admin.secret.clone()), format!("{path}&dry_run=true")).await;
    assert_eq!((s, &v["traces"]), (StatusCode::OK, &json!(1)), "{v}");
    assert!(!tmp.path().join("audit.log").exists());
    let (s, v) = del(Some(admin.secret.clone()), path.clone()).await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!(v["traces"], 1);
    assert_eq!(v["days"], json!(["2026-12-01"]));

    // Gone from reads, and from the write-ahead log.
    let list = "/api/v1/traces?from=2026-12-01&to=2026-12-02";
    let (s, v) = get(addr, list, &[("x-api-key", &full.secret)]).await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(v["data"].as_array().unwrap().len(), 0, "{v}");
    assert!(!log_has(tmp.path(), secret));

    // One audit line: who (the key's listed prefix only), what, how many.
    let audit = std::fs::read_to_string(tmp.path().join("audit.log")).unwrap();
    let lines: Vec<Json> = audit
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    assert_eq!(lines.len(), 1, "{audit}");
    assert_eq!(lines[0]["who"], format!("key {}", &admin.secret[..11]));
    assert_eq!(lines[0]["project"], "shop");
    assert_eq!(lines[0]["asked"]["trace_id"], TRACE);
    assert_eq!(lines[0]["traces"], 1);
    assert!(!audit.contains(&admin.secret));

    // A forced purge, then the content is gone from disk too.
    let (s, _, b) = call(
        addr,
        "POST",
        "/api/v1/purge",
        &[("x-api-key", &admin.secret)],
        None,
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{}", String::from_utf8_lossy(&b));
    let day = 1_796_090_400_000_000_000u64 / (86_400 * 1_000_000_000);
    let day = u32::try_from(day).unwrap();
    let project = catalog.ensure_project("shop").unwrap().id;
    assert!(
        !server
            .store()
            .day_content_has(project, day, secret)
            .unwrap()
    );
    server.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn deletes_without_a_key_only_from_this_machine() {
    let tmp = tempfile::tempdir().unwrap();
    let server = qulight_ingest::start(config(tmp.path())).await.unwrap();
    let addr = server.http_addr().unwrap();
    let (s, _, _) = call(
        addr,
        "POST",
        "/v1/traces",
        &[("content-type", "application/json")],
        Some(otlp_body(TRACE, "local")),
    )
    .await;
    assert_eq!(s, StatusCode::OK);
    let path = "/api/v1/traces?session_id=local";
    // A page of another site, or a request through a proxy: refused.
    for h in [
        ("origin", "https://evil.example"),
        ("sec-fetch-site", "cross-site"),
        ("x-forwarded-for", "203.0.113.9"),
    ] {
        let (s, _, b) = call(addr, "DELETE", path, &[h], None).await;
        assert_eq!(
            s,
            StatusCode::FORBIDDEN,
            "{h:?}: {}",
            String::from_utf8_lossy(&b)
        );
        let (s, _, _) = call(addr, "POST", "/api/v1/purge", &[h], None).await;
        assert_eq!(s, StatusCode::FORBIDDEN, "{h:?}");
    }
    let (s, v) = get(addr, &format!("/api/v1/traces/{TRACE}"), &[]).await;
    assert_eq!(s, StatusCode::OK, "{v}");
    // The web UI of this server, or a terminal: deleted.
    let origin = format!("http://{addr}");
    let (s, _, b) = call(addr, "DELETE", path, &[("origin", &origin)], None).await;
    let v: Json = serde_json::from_slice(&b).unwrap();
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!(v["traces"], 1);
    let (s, _) = get(addr, &format!("/api/v1/traces/{TRACE}"), &[]).await;
    assert_eq!(s, StatusCode::NOT_FOUND);
    let audit = std::fs::read_to_string(tmp.path().join("audit.log")).unwrap();
    assert!(audit.contains("this machine, without a key"), "{audit}");
    assert!(audit.contains("\"session_id\":\"local\""), "{audit}");
    server.shutdown().await;

    // With auth = "none" keyless requests may come from anywhere: no keyless deletes.
    let tmp = tempfile::tempdir().unwrap();
    let mut cfg = config(tmp.path());
    cfg.auth = AuthMode::None;
    let server = qulight_ingest::start(cfg).await.unwrap();
    let addr = server.http_addr().unwrap();
    let (s, _, b) = call(addr, "DELETE", path, &[], None).await;
    assert_eq!(s, StatusCode::FORBIDDEN);
    assert!(String::from_utf8_lossy(&b).contains("auth = \\\"none\\\""));
    server.shutdown().await;
}

#[tokio::test]
async fn without_a_key_on_loopback_reads_the_default_project() {
    let tmp = tempfile::tempdir().unwrap();
    let server = qulight_ingest::start(config(tmp.path())).await.unwrap();
    assert!(server.anonymous_allowed());
    let addr = server.http_addr().unwrap();
    let (s, _, _) = call(
        addr,
        "POST",
        "/v1/traces",
        &[("content-type", "application/json")],
        Some(otlp_body(TRACE, "local")),
    )
    .await;
    assert_eq!(s, StatusCode::OK);
    let (s, v) = get(addr, &format!("/api/v1/traces/{TRACE}?format=json"), &[]).await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!(v["trace"]["span_count"], 1);
    // Through a proxy it is not local any more.
    let (s, _) = get(
        addr,
        &format!("/api/v1/traces/{TRACE}"),
        &[("x-forwarded-for", "203.0.113.9")],
    )
    .await;
    assert_eq!(s, StatusCode::UNAUTHORIZED);
    // A HEAD or empty-body client still gets a clear answer.
    let client = Client::builder(TokioExecutor::new()).build_http::<Empty<Bytes>>();
    let resp = client
        .request(
            Request::get(format!(
                "http://{addr}/api/v1/sessions/local?format=markdown"
            ))
            .body(Empty::new())
            .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let md = resp.into_body().collect().await.unwrap().to_bytes();
    assert!(String::from_utf8_lossy(&md).contains("where is my order?"));
    server.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_query_whose_client_goes_away_is_dropped() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let tmp = tempfile::tempdir().unwrap();
    let server = qulight_ingest::start(config(tmp.path())).await.unwrap();
    let addr = server.http_addr().unwrap();
    // Two days not sealed yet.
    let next_day = String::from_utf8(otlp_body("0af7651916cd43dd8448eb211c80319d", "two"))
        .unwrap()
        .replace("17960904", "17961768");
    for body in [otlp_body(TRACE, "one"), next_day.into_bytes()] {
        let (s, _, _) = call(
            addr,
            "POST",
            "/v1/traces",
            &[("content-type", "application/json")],
            Some(body),
        )
        .await;
        assert_eq!(s, StatusCode::OK);
    }
    // On disk as part files, not sealed yet (buffered spans are in memory, not read).
    let store = std::sync::Arc::clone(server.store());
    tokio::task::spawn_blocking(move || store.flush())
        .await
        .unwrap()
        .unwrap();
    // Another query holds the slot for reads of several days not sealed: a usage query
    // over both days waits for it.
    let mut other = server.api().clone();
    let slot = other
        .take_row_read_slot(std::time::Duration::from_secs(5))
        .await
        .unwrap();
    let request = b"GET /api/v1/usage?from=2026-11-30T00:00:00Z&to=2026-12-04T00:00:00Z HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n";
    // A client that waits gets 503 with Retry-After after the wait.
    let mut c = tokio::net::TcpStream::connect(addr).await.unwrap();
    c.write_all(request).await.unwrap();
    let mut head = vec![0u8; 512];
    let n = c.read(&mut head).await.unwrap();
    let head = String::from_utf8_lossy(&head[..n]).to_ascii_lowercase();
    assert!(head.starts_with("http/1.1 503"), "{head}");
    assert!(head.contains("retry-after: 5"), "{head}");
    assert_eq!(server.api().query_counts(), (0, 1));
    // A client that goes away while waiting: the server drops its request, so it is not
    // refused later (nothing left to refuse).
    let mut c = tokio::net::TcpStream::connect(addr).await.unwrap();
    c.write_all(request).await.unwrap();
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    drop(c);
    tokio::time::sleep(std::time::Duration::from_secs(6)).await;
    assert_eq!(server.api().query_counts(), (0, 1));
    drop(slot);
    // With the slot free it answers.
    let (s, v) = get(
        addr,
        "/api/v1/usage?from=2026-11-30T00:00:00Z&to=2026-12-04T00:00:00Z",
        &[],
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!(v["total"]["span_count"], 2, "{v}");
    server.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_failed_export_is_a_failed_download() {
    let tmp = tempfile::tempdir().unwrap();
    let server = qulight_ingest::start(config(tmp.path())).await.unwrap();
    let addr = server.http_addr().unwrap();
    let (s, _, _) = call(
        addr,
        "POST",
        "/v1/traces",
        &[("content-type", "application/json")],
        Some(otlp_body(TRACE, "one")),
    )
    .await;
    assert_eq!(s, StatusCode::OK);
    let store = std::sync::Arc::clone(server.store());
    tokio::task::spawn_blocking(move || store.flush())
        .await
        .unwrap()
        .unwrap();
    // Damage the part file, so the export fails after its 200 went out.
    let mut damaged = 0;
    let mut stack = vec![tmp.path().to_path_buf()];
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
                for x in &mut b[mid - 16..mid + 16] {
                    *x ^= 0x5a;
                }
                std::fs::write(&p, b).unwrap();
                damaged += 1;
            }
        }
    }
    assert!(damaged > 0);
    let client = Client::builder(TokioExecutor::new()).build_http::<Empty<Bytes>>();
    let resp = client
        .request(
            Request::get(format!("http://{addr}/api/v1/export?trace_id={TRACE}"))
                .body(Empty::new())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    // The connection is aborted: the client sees an error, not an empty file.
    assert!(
        resp.into_body().collect().await.is_err(),
        "a failed export ended like a complete one"
    );
    server.shutdown().await;
}
