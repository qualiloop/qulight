//! Handshakes between the Qulight client provider (ring + pure-Rust ML-KEM) and rustls
//! with the aws-lc-rs provider, in both directions.

#![allow(clippy::unwrap_used, reason = "test code fails loudly")]

use std::sync::Arc;

use rustls::ServerConnection;
use rustls::crypto::{CryptoProvider, SupportedKxGroup, aws_lc_rs};
use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer, ServerName};
use rustls::{ClientConfig, ClientConnection, NamedGroup, RootCertStore, ServerConfig};

const CERT: &[u8] = include_bytes!("../../testdata/localhost.cert.der");
const KEY: &[u8] = include_bytes!("../../testdata/localhost.key.der");

fn client(provider: Arc<CryptoProvider>) -> Arc<ClientConfig> {
    let mut roots = RootCertStore::empty();
    roots.add(CertificateDer::from(CERT)).unwrap();
    Arc::new(
        ClientConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_root_certificates(roots)
            .with_no_client_auth(),
    )
}

fn server(provider: Arc<CryptoProvider>) -> Arc<ServerConfig> {
    Arc::new(
        ServerConfig::builder_with_provider(provider)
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

fn aws(groups: Option<&[&'static dyn SupportedKxGroup]>) -> Arc<CryptoProvider> {
    let mut p = aws_lc_rs::default_provider();
    if let Some(g) = groups {
        p.kx_groups = g.to_vec();
    }
    Arc::new(p)
}

/// In-memory handshake plus one message; returns (client group, server group, flights).
fn handshake(c: Arc<ClientConfig>, s: Arc<ServerConfig>) -> (NamedGroup, NamedGroup, usize) {
    let mut c = ClientConnection::new(c, ServerName::try_from("localhost").unwrap()).unwrap();
    let mut s = ServerConnection::new(s).unwrap();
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
    use std::io::{Read, Write};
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
        flights,
    )
}

#[test]
fn qulight_client_aws_lc_rs_server_hybrid() {
    let (c, s, flights) = handshake(client(qulight_tls::provider()), server(aws(None)));
    assert_eq!(
        (c, s),
        (NamedGroup::X25519MLKEM768, NamedGroup::X25519MLKEM768)
    );
    assert_eq!(flights, 2, "no HelloRetryRequest");
}

#[test]
fn qulight_client_aws_lc_rs_server_x25519_only() {
    let only = aws(Some(&[aws_lc_rs::kx_group::X25519]));
    let (c, s, flights) = handshake(client(qulight_tls::provider()), server(only));
    assert_eq!((c, s), (NamedGroup::X25519, NamedGroup::X25519));
    assert_eq!(flights, 2, "no HelloRetryRequest");
}

#[test]
fn aws_lc_rs_client_qulight_hybrid_server() {
    let ours = Arc::new(CryptoProvider {
        kx_groups: vec![qulight_tls::X25519MLKEM768],
        ..CryptoProvider::clone(&qulight_tls::provider())
    });
    let (c, s, _) = handshake(client(aws(None)), server(ours));
    assert_eq!(
        (c, s),
        (NamedGroup::X25519MLKEM768, NamedGroup::X25519MLKEM768)
    );
}

#[test]
fn many_handshakes_agree() {
    // Fresh keys each time: catches a rare encoding bug a single run could miss.
    for _ in 0..200 {
        let (c, _, _) = handshake(client(qulight_tls::provider()), server(aws(None)));
        assert_eq!(c, NamedGroup::X25519MLKEM768);
    }
}
