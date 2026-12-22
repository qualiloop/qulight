//! The TLS crypto provider every Qulight Observability TLS connection uses: the clients
//! (the hook and importer sender, S3 tiering, `qulight health`) and, when it is given a
//! certificate, `qulight serve` (see [`server`]).
//!
//! It is rustls's `ring` provider with one change: the key exchange groups. The first
//! group offered is the hybrid post-quantum [`X25519MLKEM768`] (ML-KEM-768 from FIPS 203
//! plus X25519, as defined for TLS 1.3), so a recorded session cannot be decrypted later
//! by someone with a large quantum computer ("harvest now, decrypt later"). Prompts and
//! responses are exactly that kind of long-lived secret.
//!
//! The classical groups follow, so a server without ML-KEM still connects: X25519, then
//! P-256 and P-384. The client sends an X25519 key share next to the hybrid one, so an
//! X25519-only server answers in the same round trip.
//!
//! ML-KEM-768 comes from the pure-Rust `ml-kem` crate (from `RustCrypto`); X25519 is ring's. No C
//! build tools beyond what ring already needs. See `docs/security/cryptography.md` for why
//! this and not the aws-lc-rs provider.

use std::sync::{Arc, OnceLock};

use rustls::crypto::{CryptoProvider, SupportedKxGroup, ring};

mod hybrid;
mod mlkem;
pub mod server;

/// The hybrid X25519MLKEM768 key exchange (TLS group 0x11EC): ML-KEM-768 and X25519, both
/// shared secrets fed to the key schedule, so the session stays safe while either holds.
pub static X25519MLKEM768: &dyn SupportedKxGroup = &hybrid::Hybrid {
    classical: ring::kx_group::X25519,
    post_quantum: &mlkem::MlKem768Group,
};

/// The key exchange groups offered, in order of preference.
pub static KX_GROUPS: &[&dyn SupportedKxGroup] = &[
    X25519MLKEM768,
    ring::kx_group::X25519,
    ring::kx_group::SECP256R1,
    ring::kx_group::SECP384R1,
];

/// The crypto provider for TLS clients and the server: ring's cipher suites, signature checks and random
/// numbers, with [`KX_GROUPS`] as key exchange groups. Built once, then shared.
#[must_use]
pub fn provider() -> Arc<CryptoProvider> {
    static PROVIDER: OnceLock<Arc<CryptoProvider>> = OnceLock::new();
    PROVIDER
        .get_or_init(|| {
            Arc::new(CryptoProvider {
                kx_groups: KX_GROUPS.to_vec(),
                ..ring_provider()
            })
        })
        .clone()
}

/// rustls's ring provider, which rustls 0.23.48 marks deprecated because its own key
/// exchange groups are classical only. [`provider`] replaces exactly that part.
#[expect(
    deprecated,
    reason = "the missing post-quantum key exchange is added by this crate"
)]
fn ring_provider() -> CryptoProvider {
    ring::default_provider()
}

/// A client configuration that does not check the server's certificate, for
/// `qulight health` only: it sends no secret and reads only a status line, and a local
/// health check usually reaches the server by an address its certificate does not name.
/// Handshake signatures are still checked, and X25519MLKEM768 is still offered first.
///
/// # Errors
///
/// When rustls refuses the provider and version combination (not expected).
pub fn health_check_client() -> Result<Arc<rustls::ClientConfig>, rustls::Error> {
    Ok(Arc::new(
        rustls::ClientConfig::builder_with_provider(provider())
            .with_safe_default_protocol_versions()?
            .dangerous()
            .with_custom_certificate_verifier(Arc::new(AnyCertificate))
            .with_no_client_auth(),
    ))
}

/// Accepts any server certificate, but checks the handshake signatures made with it.
#[derive(Debug)]
struct AnyCertificate;

impl rustls::client::danger::ServerCertVerifier for AnyCertificate {
    fn verify_server_cert(
        &self,
        _end_entity: &rustls::pki_types::CertificateDer<'_>,
        _intermediates: &[rustls::pki_types::CertificateDer<'_>],
        _server_name: &rustls::pki_types::ServerName<'_>,
        _ocsp_response: &[u8],
        _now: rustls::pki_types::UnixTime,
    ) -> Result<rustls::client::danger::ServerCertVerified, rustls::Error> {
        Ok(rustls::client::danger::ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &rustls::pki_types::CertificateDer<'_>,
        dss: &rustls::DigitallySignedStruct,
    ) -> Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls12_signature(
            message,
            cert,
            dss,
            &provider().signature_verification_algorithms,
        )
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &rustls::pki_types::CertificateDer<'_>,
        dss: &rustls::DigitallySignedStruct,
    ) -> Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls13_signature(
            message,
            cert,
            dss,
            &provider().signature_verification_algorithms,
        )
    }

    fn supported_verify_schemes(&self) -> Vec<rustls::SignatureScheme> {
        provider()
            .signature_verification_algorithms
            .supported_schemes()
    }
}

/// Fills `buf` from the operating system's random source (ring's `SystemRandom`).
fn random(buf: &mut [u8]) -> Result<(), rustls::Error> {
    provider()
        .secure_random
        .fill(buf)
        .map_err(|_| rustls::Error::FailedToGetRandomBytes)
}

#[cfg(test)]
mod tests {
    use super::*;
    use rustls::NamedGroup;

    #[test]
    fn hybrid_is_offered_first_then_classical() {
        let names: Vec<NamedGroup> = provider().kx_groups.iter().map(|g| g.name()).collect();
        assert_eq!(
            names,
            [
                NamedGroup::X25519MLKEM768,
                NamedGroup::X25519,
                NamedGroup::secp256r1,
                NamedGroup::secp384r1
            ]
        );
        assert_eq!(u16::from(NamedGroup::X25519MLKEM768), 0x11ec);
    }

    #[test]
    fn hybrid_only_for_tls13() {
        assert!(X25519MLKEM768.usable_for_version(rustls::ProtocolVersion::TLSv1_3));
        assert!(!X25519MLKEM768.usable_for_version(rustls::ProtocolVersion::TLSv1_2));
    }
}
