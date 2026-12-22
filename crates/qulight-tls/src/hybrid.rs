//! X25519MLKEM768: one TLS 1.3 key share made of an ML-KEM-768 share and an X25519 share.
//!
//! Layout (draft-ietf-tls-ecdhe-mlkem): ML-KEM first in both shares and in the secret.
//! - client share: ML-KEM-768 encapsulation key (1184 bytes) || X25519 public key (32)
//! - server share: ML-KEM-768 ciphertext (1088 bytes) || X25519 public key (32)
//! - shared secret: ML-KEM-768 secret (32 bytes) || X25519 secret (32)

use rustls::crypto::{ActiveKeyExchange, CompletedKeyExchange, SharedSecret, SupportedKxGroup};
use rustls::{Error, NamedGroup, ProtocolVersion};

use crate::mlkem::{CIPHERTEXT_LEN, ENCAPSULATION_KEY_LEN, INVALID_KEY_SHARE};

const X25519_LEN: usize = 32;

/// The hybrid group: `post_quantum` is ML-KEM-768, `classical` is X25519.
#[derive(Debug)]
pub(crate) struct Hybrid {
    pub(crate) classical: &'static dyn SupportedKxGroup,
    pub(crate) post_quantum: &'static dyn SupportedKxGroup,
}

fn split(share: &[u8], pq_len: usize) -> Result<(&[u8], &[u8]), Error> {
    if share.len() == pq_len + X25519_LEN {
        Ok(share.split_at(pq_len))
    } else {
        Err(INVALID_KEY_SHARE)
    }
}

fn concat(pq: &[u8], classical: &[u8]) -> Vec<u8> {
    [pq, classical].concat()
}

impl SupportedKxGroup for Hybrid {
    fn start(&self) -> Result<Box<dyn ActiveKeyExchange>, Error> {
        let classical = self.classical.start()?;
        let post_quantum = self.post_quantum.start()?;
        let pub_key = concat(post_quantum.pub_key(), classical.pub_key());
        Ok(Box::new(Active {
            classical,
            post_quantum,
            pub_key,
        }))
    }

    /// The server side, used by the tests' local server.
    fn start_and_complete(&self, client_share: &[u8]) -> Result<CompletedKeyExchange, Error> {
        let (pq_share, classical_share) = split(client_share, ENCAPSULATION_KEY_LEN)?;
        let cl = self.classical.start_and_complete(classical_share)?;
        let pq = self.post_quantum.start_and_complete(pq_share)?;
        Ok(CompletedKeyExchange {
            group: self.name(),
            pub_key: concat(&pq.pub_key, &cl.pub_key),
            secret: SharedSecret::from(concat(pq.secret.secret_bytes(), cl.secret.secret_bytes())),
        })
    }

    fn name(&self) -> NamedGroup {
        NamedGroup::X25519MLKEM768
    }

    fn usable_for_version(&self, version: ProtocolVersion) -> bool {
        version == ProtocolVersion::TLSv1_3
    }
}

struct Active {
    classical: Box<dyn ActiveKeyExchange>,
    post_quantum: Box<dyn ActiveKeyExchange>,
    pub_key: Vec<u8>,
}

impl ActiveKeyExchange for Active {
    fn complete(self: Box<Self>, peer_pub_key: &[u8]) -> Result<SharedSecret, Error> {
        let (pq_share, classical_share) = split(peer_pub_key, CIPHERTEXT_LEN)?;
        let cl = self.classical.complete(classical_share)?;
        let pq = self.post_quantum.complete(pq_share)?;
        Ok(SharedSecret::from(concat(
            pq.secret_bytes(),
            cl.secret_bytes(),
        )))
    }

    /// Lets rustls send the X25519 part as its own key share too, so a server without
    /// ML-KEM picks X25519 without an extra round trip.
    fn hybrid_component(&self) -> Option<(NamedGroup, &[u8])> {
        Some((self.classical.group(), self.classical.pub_key()))
    }

    fn complete_hybrid_component(
        self: Box<Self>,
        peer_pub_key: &[u8],
    ) -> Result<SharedSecret, Error> {
        self.classical.complete(peer_pub_key)
    }

    fn pub_key(&self) -> &[u8] {
        &self.pub_key
    }

    fn group(&self) -> NamedGroup {
        NamedGroup::X25519MLKEM768
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn client_and_server_agree() {
        let client = crate::X25519MLKEM768.start().unwrap();
        assert_eq!(client.pub_key().len(), ENCAPSULATION_KEY_LEN + X25519_LEN);
        let (group, x25519) = client.hybrid_component().unwrap();
        assert_eq!(group, NamedGroup::X25519);
        assert_eq!(x25519, &client.pub_key()[ENCAPSULATION_KEY_LEN..]);
        let server = crate::X25519MLKEM768
            .start_and_complete(client.pub_key())
            .unwrap();
        assert_eq!(server.pub_key.len(), CIPHERTEXT_LEN + X25519_LEN);
        let secret = client.complete(&server.pub_key).unwrap();
        assert_eq!(secret.secret_bytes().len(), 64);
        assert_eq!(secret.secret_bytes(), server.secret.secret_bytes());
    }

    #[test]
    fn bad_shares_are_refused() {
        let client = crate::X25519MLKEM768.start().unwrap();
        assert!(crate::X25519MLKEM768.start_and_complete(&[0; 32]).is_err());
        assert!(client.complete(&[0; CIPHERTEXT_LEN]).is_err());
    }
}
