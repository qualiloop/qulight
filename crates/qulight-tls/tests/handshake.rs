//! Full TLS handshakes with the Qulight client provider against local servers: one that
//! offers the hybrid group, ones that only know classical groups (fallback), and, when
//! asked for, an OpenSSL 3.5+ server (an independent ML-KEM implementation).

#![allow(
    clippy::expect_used,
    clippy::unwrap_used,
    clippy::panic,
    reason = "test code fails loudly"
)]

use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::process::{Child, Command, Stdio};
use std::sync::Arc;
use std::time::{Duration, Instant};

use rustls::crypto::{CryptoProvider, SupportedKxGroup, ring};
use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer, ServerName};
use rustls::{ClientConfig, ClientConnection, NamedGroup, RootCertStore, ServerConfig};
use rustls::{ProtocolVersion, ServerConnection, StreamOwned};

const CERT: &[u8] = include_bytes!("../testdata/localhost.cert.der");
const KEY: &[u8] = include_bytes!("../testdata/localhost.key.der");

fn client(versions: &[&'static rustls::SupportedProtocolVersion]) -> Arc<ClientConfig> {
    let mut roots = RootCertStore::empty();
    roots.add(CertificateDer::from(CERT)).unwrap();
    Arc::new(
        ClientConfig::builder_with_provider(qulight_tls::provider())
            .with_protocol_versions(versions)
            .unwrap()
            .with_root_certificates(roots)
            .with_no_client_auth(),
    )
}

fn server(groups: &[&'static dyn SupportedKxGroup]) -> Arc<ServerConfig> {
    let provider = CryptoProvider {
        kx_groups: groups.to_vec(),
        ..CryptoProvider::clone(&qulight_tls::provider())
    };
    Arc::new(
        ServerConfig::builder_with_provider(Arc::new(provider))
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_no_client_auth()
            .with_single_cert(
                vec![CertificateDer::from(CERT)],
                PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(KEY)),
            )
            .unwrap(),
    )
}

/// Runs a handshake in memory and sends one message each way. Returns the group the
/// client negotiated, the server's view of it, and the protocol version.
fn handshake(
    client_cfg: Arc<ClientConfig>,
    server_cfg: Arc<ServerConfig>,
) -> (NamedGroup, NamedGroup, ProtocolVersion, usize) {
    let name = ServerName::try_from("localhost").unwrap();
    let mut c = ClientConnection::new(client_cfg, name).unwrap();
    let mut s = ServerConnection::new(server_cfg).unwrap();
    let mut flights = 0;
    while c.is_handshaking() || s.is_handshaking() {
        let mut buf = Vec::new();
        while c.wants_write() {
            c.write_tls(&mut buf).unwrap();
        }
        if !buf.is_empty() {
            flights += 1;
            s.read_tls(&mut buf.as_slice()).unwrap();
            s.process_new_packets().unwrap();
        }
        let mut buf = Vec::new();
        while s.wants_write() {
            s.write_tls(&mut buf).unwrap();
        }
        if !buf.is_empty() {
            c.read_tls(&mut buf.as_slice()).unwrap();
            c.process_new_packets().unwrap();
        }
    }
    c.writer().write_all(b"ping").unwrap();
    let mut buf = Vec::new();
    c.write_tls(&mut buf).unwrap();
    s.read_tls(&mut buf.as_slice()).unwrap();
    s.process_new_packets().unwrap();
    let mut got = [0u8; 4];
    s.reader().read_exact(&mut got).unwrap();
    assert_eq!(&got, b"ping");
    (
        c.negotiated_key_exchange_group().unwrap().name(),
        s.negotiated_key_exchange_group().unwrap().name(),
        c.protocol_version().unwrap(),
        flights,
    )
}

const BOTH: &[&rustls::SupportedProtocolVersion] =
    &[&rustls::version::TLS13, &rustls::version::TLS12];

#[test]
fn hybrid_is_chosen_when_the_server_has_it() {
    let (c, s, v, flights) = handshake(client(BOTH), server(qulight_tls::KX_GROUPS));
    assert_eq!(
        (c, s),
        (NamedGroup::X25519MLKEM768, NamedGroup::X25519MLKEM768)
    );
    assert_eq!(v, ProtocolVersion::TLSv1_3);
    // ClientHello, then client Finished: no HelloRetryRequest.
    assert_eq!(flights, 2);
}

#[test]
fn x25519_only_server_falls_back_without_a_retry() {
    let (c, s, _, flights) = handshake(client(BOTH), server(&[ring::kx_group::X25519]));
    assert_eq!((c, s), (NamedGroup::X25519, NamedGroup::X25519));
    // The X25519 share sent next to the hybrid one is used directly.
    assert_eq!(flights, 2);
}

#[test]
fn p256_only_server_falls_back_with_a_retry() {
    let (c, _, _, flights) = handshake(client(BOTH), server(&[ring::kx_group::SECP256R1]));
    assert_eq!(c, NamedGroup::secp256r1);
    assert_eq!(flights, 3, "HelloRetryRequest, then a second ClientHello");
}

#[test]
fn tls12_server_uses_a_classical_group() {
    let tls12 = client(&[&rustls::version::TLS12]);
    let (c, _, v, _) = handshake(tls12, server(qulight_tls::KX_GROUPS));
    assert_eq!(v, ProtocolVersion::TLSv1_2);
    assert_eq!(c, NamedGroup::X25519);
}

/// The configuration `qulight serve` uses, from the PEM test files.
fn serve_config(min: qulight_tls::server::MinVersion) -> Arc<ServerConfig> {
    let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("testdata");
    let files = qulight_tls::server::CertFiles::load(
        &dir.join("localhost.cert.pem"),
        &dir.join("localhost.key.pem"),
        qulight_tls::server::DEFAULT_CHECK_EVERY,
        Box::new(|_| {}),
    )
    .unwrap();
    qulight_tls::server::server_config(Arc::new(files), min).unwrap()
}

/// Runs a handshake in memory and returns the first error either side reports.
fn handshake_error(client_cfg: Arc<ClientConfig>, server_cfg: Arc<ServerConfig>) -> rustls::Error {
    let name = ServerName::try_from("localhost").unwrap();
    let mut c = ClientConnection::new(client_cfg, name).unwrap();
    let mut s = ServerConnection::new(server_cfg).unwrap();
    for _ in 0..10 {
        let mut buf = Vec::new();
        while c.wants_write() {
            c.write_tls(&mut buf).unwrap();
        }
        s.read_tls(&mut buf.as_slice()).unwrap();
        if let Err(e) = s.process_new_packets() {
            return e;
        }
        let mut buf = Vec::new();
        while s.wants_write() {
            s.write_tls(&mut buf).unwrap();
        }
        c.read_tls(&mut buf.as_slice()).unwrap();
        if let Err(e) = c.process_new_packets() {
            return e;
        }
    }
    panic!("the handshake did not fail");
}

#[test]
fn serve_negotiates_the_hybrid_group_over_tls13() {
    use qulight_tls::server::MinVersion;
    for min in [MinVersion::Tls13, MinVersion::Tls12] {
        let (c, s, v, flights) = handshake(client(BOTH), serve_config(min));
        assert_eq!(
            (c, s),
            (NamedGroup::X25519MLKEM768, NamedGroup::X25519MLKEM768)
        );
        assert_eq!(v, ProtocolVersion::TLSv1_3);
        assert_eq!(flights, 2);
    }
}

#[test]
fn serve_refuses_tls12_by_default_and_takes_it_when_allowed() {
    use qulight_tls::server::MinVersion;
    let tls12 = || client(&[&rustls::version::TLS12]);
    let e = handshake_error(tls12(), serve_config(MinVersion::Tls13));
    assert!(
        matches!(
            e,
            rustls::Error::PeerIncompatible(_) | rustls::Error::AlertReceived(_)
        ),
        "{e:?}"
    );
    let (c, _, v, _) = handshake(tls12(), serve_config(MinVersion::Tls12));
    assert_eq!(v, ProtocolVersion::TLSv1_2);
    assert_eq!(c, NamedGroup::X25519, "TLS 1.2 has no post-quantum group");
}

#[test]
fn serve_offers_h2_for_grpc() {
    use qulight_tls::server::MinVersion;
    let mut cfg = ClientConfig::clone(&client(BOTH));
    cfg.alpn_protocols = vec![b"h2".to_vec()];
    let name = ServerName::try_from("localhost").unwrap();
    let mut c = ClientConnection::new(Arc::new(cfg), name).unwrap();
    let mut s = ServerConnection::new(serve_config(MinVersion::Tls13)).unwrap();
    while c.is_handshaking() || s.is_handshaking() {
        let mut buf = Vec::new();
        while c.wants_write() {
            c.write_tls(&mut buf).unwrap();
        }
        s.read_tls(&mut buf.as_slice()).unwrap();
        s.process_new_packets().unwrap();
        let mut buf = Vec::new();
        while s.wants_write() {
            s.write_tls(&mut buf).unwrap();
        }
        c.read_tls(&mut buf.as_slice()).unwrap();
        c.process_new_packets().unwrap();
    }
    assert_eq!(c.alpn_protocol(), Some(&b"h2"[..]));
}

#[test]
fn health_check_client_connects_without_trusting_the_certificate() {
    use qulight_tls::server::MinVersion;
    let (c, _, v, _) = handshake(
        qulight_tls::health_check_client().unwrap(),
        serve_config(MinVersion::Tls13),
    );
    assert_eq!(c, NamedGroup::X25519MLKEM768);
    assert_eq!(v, ProtocolVersion::TLSv1_3);
}

/// Kills the server process when dropped, so a failed test leaves nothing running.
struct Server(Child);

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// Starts `openssl s_server` offering only `groups` and connects to it.
fn against_openssl(groups: &str) -> NamedGroup {
    let dir = tempfile_dir();
    let cert = dir.join("cert.der");
    let key = dir.join("key.der");
    std::fs::write(&cert, CERT).unwrap();
    std::fs::write(&key, KEY).unwrap();
    let port = TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    let _server = Server(
        Command::new(std::env::var("QULIGHT_TLS_OPENSSL").unwrap_or_else(|_| "openssl".into()))
            .args(["s_server", "-accept"])
            .arg(format!("127.0.0.1:{port}"))
            .args(["-certform", "DER", "-cert"])
            .arg(&cert)
            .args(["-keyform", "DER", "-key"])
            .arg(&key)
            .args(["-groups", groups, "-www", "-naccept", "1", "-quiet"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .spawn()
            .expect("openssl on PATH (or QULIGHT_TLS_OPENSSL)"),
    );
    let start = Instant::now();
    let tcp = loop {
        match TcpStream::connect(("127.0.0.1", port)) {
            Ok(t) => break t,
            Err(e) if start.elapsed() < Duration::from_secs(10) => {
                let _ = e;
                std::thread::sleep(Duration::from_millis(50));
            }
            Err(e) => panic!("openssl s_server did not start: {e}"),
        }
    };
    let name = ServerName::try_from("localhost").unwrap();
    let conn = ClientConnection::new(client(BOTH), name).unwrap();
    let mut tls = StreamOwned::new(conn, tcp);
    tls.write_all(b"GET / HTTP/1.0\r\n\r\n").unwrap();
    let mut page = Vec::new();
    let _ = tls.read_to_end(&mut page);
    assert!(
        page.starts_with(b"HTTP/1.0 200"),
        "{}",
        String::from_utf8_lossy(&page)
    );
    let _ = std::fs::remove_dir_all(&dir);
    tls.conn.negotiated_key_exchange_group().unwrap().name()
}

fn tempfile_dir() -> std::path::PathBuf {
    let dir = std::env::temp_dir().join(format!("qulight-tls-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

/// Needs OpenSSL 3.5 or newer (its own ML-KEM) on PATH:
/// `cargo test -p qulight-tls -- --ignored`.
#[test]
#[ignore = "needs OpenSSL 3.5+ on PATH"]
fn interop_with_openssl() {
    assert_eq!(
        against_openssl("X25519MLKEM768"),
        NamedGroup::X25519MLKEM768
    );
    assert_eq!(against_openssl("X25519"), NamedGroup::X25519);
}
