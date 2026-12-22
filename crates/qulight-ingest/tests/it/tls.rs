//! Built-in TLS on `qulight serve`: OTLP/HTTP, OTLP/gRPC, the query API and the web UI on
//! both listeners, the post-quantum group negotiated, the TLS version policy, bad
//! certificate files, reload, plain HTTP refused and `qulight health` over TLS.

#![allow(
    clippy::expect_used,
    clippy::unwrap_used,
    clippy::panic,
    reason = "test code fails loudly"
)]

use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use bytes::Bytes;
use http::{HeaderMap, Request, StatusCode};
use http_body_util::{BodyExt, Full};
use hyper_util::rt::{TokioExecutor, TokioIo};
use opentelemetry_proto::tonic::collector::trace::v1::ExportTraceServiceRequest;
use opentelemetry_proto::tonic::trace::v1::{ResourceSpans, ScopeSpans, Span};
use prost::Message;
use qulight_ingest::config::TlsMinVersion;
use qulight_ingest::{Config, StartError};
use tokio::net::TcpStream;
use tokio_rustls::TlsConnector;
use tokio_rustls::rustls::pki_types::pem::PemObject;
use tokio_rustls::rustls::pki_types::{CertificateDer, ServerName};
use tokio_rustls::rustls::{
    self, ClientConfig, NamedGroup, ProtocolVersion, RootCertStore, SupportedProtocolVersion,
};

fn testdata(name: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../qulight-tls/testdata")
        .join(name)
}

fn tls_config(dir: &Path, cert: PathBuf, key: PathBuf) -> Config {
    Config {
        data_dir: dir.to_path_buf(),
        http_listen: Some("127.0.0.1:0".parse().unwrap()),
        grpc_listen: Some("127.0.0.1:0".parse().unwrap()),
        tls_cert: Some(cert),
        tls_key: Some(key),
        ..Config::default()
    }
}

fn localhost_config(dir: &Path) -> Config {
    tls_config(
        dir,
        testdata("localhost.cert.pem"),
        testdata("localhost.key.pem"),
    )
}

/// A client that trusts both test certificates, with the given versions and ALPN.
fn client(versions: &[&'static SupportedProtocolVersion], alpn: &[&[u8]]) -> Arc<ClientConfig> {
    let mut roots = RootCertStore::empty();
    for name in ["localhost.cert.pem", "second.cert.pem"] {
        roots
            .add(CertificateDer::from_pem_file(testdata(name)).unwrap())
            .unwrap();
    }
    let mut config = ClientConfig::builder_with_provider(qulight_tls::provider())
        .with_protocol_versions(versions)
        .unwrap()
        .with_root_certificates(roots)
        .with_no_client_auth();
    config.alpn_protocols = alpn.iter().map(|p| p.to_vec()).collect();
    Arc::new(config)
}

const BOTH: &[&SupportedProtocolVersion] = &[&rustls::version::TLS13, &rustls::version::TLS12];

type Tls = tokio_rustls::client::TlsStream<TcpStream>;

async fn connect(addr: SocketAddr, config: Arc<ClientConfig>) -> std::io::Result<Tls> {
    let tcp = TcpStream::connect(addr).await?;
    TlsConnector::from(config)
        .connect(ServerName::try_from("localhost").unwrap(), tcp)
        .await
}

struct Reply {
    status: StatusCode,
    headers: HeaderMap,
    body: Bytes,
    trailers: Option<HeaderMap>,
    group: NamedGroup,
    version: ProtocolVersion,
    leaf: CertificateDer<'static>,
}

/// One request on a new TLS connection: HTTP/2 (ALPN h2) or HTTP/1.1.
async fn request(
    addr: SocketAddr,
    h2: bool,
    method: &str,
    path: &str,
    headers: &[(&str, &str)],
    body: Vec<u8>,
) -> Reply {
    let alpn: &[&[u8]] = if h2 { &[b"h2"] } else { &[b"http/1.1"] };
    let tls = connect(addr, client(BOTH, alpn)).await.expect("handshake");
    let (_, conn) = tls.get_ref();
    let group = conn.negotiated_key_exchange_group().unwrap().name();
    let version = conn.protocol_version().unwrap();
    let leaf = conn.peer_certificates().unwrap()[0].clone().into_owned();
    assert_eq!(
        conn.alpn_protocol(),
        Some(if h2 { &b"h2"[..] } else { &b"http/1.1"[..] })
    );
    let mut req = Request::builder()
        .method(method)
        .uri(format!("https://localhost:{}{path}", addr.port()))
        .header("host", format!("localhost:{}", addr.port()));
    for (k, v) in headers {
        req = req.header(*k, *v);
    }
    let req = req.body(Full::new(Bytes::from(body))).unwrap();
    let io = TokioIo::new(tls);
    let resp = if h2 {
        let (mut sender, conn) = hyper::client::conn::http2::handshake(TokioExecutor::new(), io)
            .await
            .unwrap();
        tokio::spawn(conn);
        sender.send_request(req).await.unwrap()
    } else {
        let (mut sender, conn) = hyper::client::conn::http1::handshake(io).await.unwrap();
        tokio::spawn(conn);
        sender.send_request(req).await.unwrap()
    };
    let status = resp.status();
    let headers = resp.headers().clone();
    let collected = resp.into_body().collect().await.unwrap();
    Reply {
        status,
        headers,
        trailers: collected.trailers().cloned(),
        body: collected.to_bytes(),
        group,
        version,
        leaf,
    }
}

fn traces() -> Vec<u8> {
    ExportTraceServiceRequest {
        resource_spans: vec![ResourceSpans {
            scope_spans: vec![ScopeSpans {
                spans: vec![Span {
                    trace_id: vec![7; 16],
                    span_id: vec![7; 8],
                    name: "llm".to_owned(),
                    start_time_unix_nano: 1_733_300_000_000_000_000,
                    end_time_unix_nano: 1_733_300_001_000_000_000,
                    ..Span::default()
                }],
                ..ScopeSpans::default()
            }],
            ..ResourceSpans::default()
        }],
    }
    .encode_to_vec()
}

fn grpc_frame(message: &[u8]) -> Vec<u8> {
    let mut out = vec![0];
    out.extend_from_slice(&u32::try_from(message.len()).unwrap().to_be_bytes());
    out.extend_from_slice(message);
    out
}

#[tokio::test]
async fn every_route_on_both_listeners_over_post_quantum_tls() {
    let tmp = tempfile::tempdir().unwrap();
    let server = qulight_ingest::start(localhost_config(tmp.path()))
        .await
        .unwrap();
    assert!(server.tls().is_some());
    let grpc_headers = [("content-type", "application/grpc"), ("te", "trailers")];
    for addr in [server.http_addr().unwrap(), server.grpc_addr().unwrap()] {
        // OTLP/HTTP, over HTTP/1.1 and HTTP/2.
        for h2 in [false, true] {
            let r = request(
                addr,
                h2,
                "POST",
                "/v1/traces",
                &[("content-type", "application/x-protobuf")],
                traces(),
            )
            .await;
            assert_eq!(r.status, StatusCode::OK, "{addr} h2={h2}");
            assert_eq!(r.group, NamedGroup::X25519MLKEM768);
            assert_eq!(r.version, ProtocolVersion::TLSv1_3);
        }
        // OTLP/gRPC.
        let r = request(
            addr,
            true,
            "POST",
            "/opentelemetry.proto.collector.trace.v1.TraceService/Export",
            &grpc_headers,
            grpc_frame(&traces()),
        )
        .await;
        assert_eq!(r.status, StatusCode::OK);
        assert_eq!(r.trailers.unwrap()["grpc-status"], "0");
        assert_eq!(r.group, NamedGroup::X25519MLKEM768);
        // The query API (keyless reads on loopback in auto mode).
        let path = "/api/v1/traces?from=2024-12-04&to=2024-12-05";
        let r = request(addr, false, "GET", path, &[], Vec::new()).await;
        assert_eq!(r.status, StatusCode::OK);
        let text = String::from_utf8_lossy(&r.body).into_owned();
        assert!(text.contains("0707070707070707"), "{text}");
        // The web UI.
        #[cfg(feature = "ui")]
        {
            let r = request(addr, false, "GET", "/", &[], Vec::new()).await;
            assert_eq!(r.status, StatusCode::OK);
            assert!(r.headers["content-type"].to_str().unwrap().contains("html"));
        }
    }
    server.shutdown().await;
}

#[tokio::test]
async fn plain_http_is_not_answered_on_a_tls_listener() {
    let tmp = tempfile::tempdir().unwrap();
    let server = qulight_ingest::start(localhost_config(tmp.path()))
        .await
        .unwrap();
    let addr = server.http_addr().unwrap();
    let tcp = TcpStream::connect(addr).await.unwrap();
    let (mut sender, conn) = hyper::client::conn::http1::handshake(TokioIo::new(tcp))
        .await
        .unwrap();
    tokio::spawn(conn);
    let req = Request::get("/health")
        .header("host", "localhost")
        .body(Full::new(Bytes::new()))
        .unwrap();
    assert!(sender.send_request(req).await.is_err());
    // The server is still fine afterwards.
    let r = request(addr, false, "GET", "/health", &[], Vec::new()).await;
    assert_eq!(r.status, StatusCode::OK);
    server.shutdown().await;
}

#[tokio::test]
async fn tls12_is_refused_by_default_and_taken_when_allowed() {
    let tls12: &[&SupportedProtocolVersion] = &[&rustls::version::TLS12];
    let tmp = tempfile::tempdir().unwrap();
    let server = qulight_ingest::start(localhost_config(tmp.path()))
        .await
        .unwrap();
    let addr = server.http_addr().unwrap();
    assert!(connect(addr, client(tls12, &[])).await.is_err());
    server.shutdown().await;

    let tmp = tempfile::tempdir().unwrap();
    let server = qulight_ingest::start(Config {
        tls_min_version: TlsMinVersion::Tls12,
        ..localhost_config(tmp.path())
    })
    .await
    .unwrap();
    let addr = server.http_addr().unwrap();
    let tls = connect(addr, client(tls12, &[])).await.unwrap();
    let (_, conn) = tls.get_ref();
    assert_eq!(conn.protocol_version(), Some(ProtocolVersion::TLSv1_2));
    assert_eq!(
        conn.negotiated_key_exchange_group().unwrap().name(),
        NamedGroup::X25519
    );
    // A TLS 1.3 client still gets the hybrid group.
    let r = request(addr, false, "GET", "/health", &[], Vec::new()).await;
    assert_eq!(r.group, NamedGroup::X25519MLKEM768);
    server.shutdown().await;
}

#[tokio::test]
async fn bad_certificate_files_stop_the_start_with_a_clear_message() {
    let tmp = tempfile::tempdir().unwrap();
    let garbage = tmp.path().join("garbage.pem");
    std::fs::write(&garbage, "not a certificate\n").unwrap();
    let cases = [
        (
            testdata("localhost.cert.pem"),
            testdata("second.key.pem"),
            "does not match the certificate",
        ),
        (
            garbage.clone(),
            testdata("localhost.key.pem"),
            "no certificate found",
        ),
        (
            testdata("localhost.cert.pem"),
            garbage,
            "no usable private key",
        ),
        (
            tmp.path().join("missing.pem"),
            testdata("localhost.key.pem"),
            "cannot read TLS certificate",
        ),
    ];
    for (cert, key, want) in cases {
        let data = tempfile::tempdir().unwrap();
        let e = qulight_ingest::start(tls_config(data.path(), cert, key))
            .await
            .unwrap_err();
        assert!(matches!(e, StartError::Tls(_)), "{e:?}");
        assert!(e.to_string().contains(want), "{e}");
    }
}

#[tokio::test]
async fn reload_presents_the_new_certificate_to_new_connections() {
    let tmp = tempfile::tempdir().unwrap();
    let (cert, key) = (tmp.path().join("cert.pem"), tmp.path().join("key.pem"));
    std::fs::copy(testdata("localhost.cert.pem"), &cert).unwrap();
    std::fs::copy(testdata("localhost.key.pem"), &key).unwrap();
    let data = tmp.path().join("data");
    let server = qulight_ingest::start(tls_config(&data, cert.clone(), key.clone()))
        .await
        .unwrap();
    let addr = server.http_addr().unwrap();
    let first = request(addr, false, "GET", "/health", &[], Vec::new())
        .await
        .leaf;
    assert_eq!(
        first,
        CertificateDer::from_pem_file(testdata("localhost.cert.pem")).unwrap()
    );

    std::fs::copy(testdata("second.cert.pem"), &cert).unwrap();
    std::fs::copy(testdata("second.key.pem"), &key).unwrap();
    server.tls().unwrap().reload().unwrap();
    let second = request(addr, false, "GET", "/health", &[], Vec::new())
        .await
        .leaf;
    assert_eq!(
        second,
        CertificateDer::from_pem_file(testdata("second.cert.pem")).unwrap()
    );

    // A broken file is refused and the certificate in use stays.
    std::fs::write(&key, "broken").unwrap();
    assert!(server.tls().unwrap().reload().is_err());
    let still = request(addr, false, "GET", "/health", &[], Vec::new())
        .await
        .leaf;
    assert_eq!(still, second);
    server.shutdown().await;
}

#[tokio::test]
async fn health_command_checks_a_tls_server() {
    let tmp = tempfile::tempdir().unwrap();
    let server = qulight_ingest::start(localhost_config(tmp.path()))
        .await
        .unwrap();
    let port = server.http_addr().unwrap().port();
    let run = move |args: Vec<String>, cert: Option<&'static str>| {
        tokio::task::spawn_blocking(move || {
            let (mut out, mut err) = (Vec::new(), Vec::new());
            let listen = format!("127.0.0.1:{port}");
            let code = qulight_ingest::health::health(
                &args,
                |k| match k {
                    "QULIGHT_HTTP_LISTEN" => Some(listen.clone()),
                    "QULIGHT_TLS_CERT" => cert.map(str::to_owned),
                    _ => None,
                },
                &mut out,
                &mut err,
            );
            (code, String::from_utf8(err).unwrap())
        })
    };
    let (code, err) = run(vec![format!("--url=https://127.0.0.1:{port}")], None)
        .await
        .unwrap();
    assert_eq!(code, std::process::ExitCode::SUCCESS, "{err}");
    // With QULIGHT_TLS_CERT set (as in a container), https is the default.
    let (code, err) = run(Vec::new(), Some("/certs/cert.pem")).await.unwrap();
    assert_eq!(code, std::process::ExitCode::SUCCESS, "{err}");
    // Plain http against the TLS port fails.
    let (code, _) = run(vec![format!("--url=http://127.0.0.1:{port}")], None)
        .await
        .unwrap();
    assert_eq!(code, std::process::ExitCode::FAILURE);
    server.shutdown().await;
}
