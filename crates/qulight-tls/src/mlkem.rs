//! ML-KEM-768 (FIPS 203) as a rustls key exchange group, over the `ml-kem` crate.
//!
//! Randomness comes from the operating system and is passed in as seeds (64 bytes for a
//! key pair, 32 for an encapsulation), the deterministic forms FIPS 203 defines
//! (`ML-KEM.KeyGen_internal`, `ML-KEM.Encaps_internal`). That keeps this module free of a
//! second random number API and lets the known-answer tests drive the same code paths.

use ml_kem::kem::{Decapsulate, KeyExport};
use ml_kem::{B32, MlKem768, Seed};
use rustls::crypto::{ActiveKeyExchange, CompletedKeyExchange, SharedSecret, SupportedKxGroup};
use rustls::{Error, NamedGroup, PeerMisbehaved, ProtocolVersion};
use zeroize::Zeroize;

type DecapsulationKey = ml_kem::DecapsulationKey<MlKem768>;
type EncapsulationKey = ml_kem::EncapsulationKey<MlKem768>;
type Ciphertext = ml_kem::Ciphertext<MlKem768>;

/// Bytes of an ML-KEM-768 encapsulation key (the client's key share).
pub(crate) const ENCAPSULATION_KEY_LEN: usize = 1184;
/// Bytes of an ML-KEM-768 ciphertext (the server's key share).
pub(crate) const CIPHERTEXT_LEN: usize = 1088;

pub(crate) const INVALID_KEY_SHARE: Error = Error::PeerMisbehaved(PeerMisbehaved::InvalidKeyShare);

/// ML-KEM-768 on its own. Only used inside [`crate::X25519MLKEM768`]; not offered alone.
#[derive(Debug)]
pub(crate) struct MlKem768Group;

impl SupportedKxGroup for MlKem768Group {
    fn start(&self) -> Result<Box<dyn ActiveKeyExchange>, Error> {
        let mut seed = [0u8; 64];
        crate::random(&mut seed)?;
        let active = KeyPair::from_seed(&seed);
        seed.zeroize();
        Ok(Box::new(active))
    }

    fn start_and_complete(&self, client_share: &[u8]) -> Result<CompletedKeyExchange, Error> {
        let mut m = [0u8; 32];
        crate::random(&mut m)?;
        let done = encapsulate(client_share, &m);
        m.zeroize();
        let (ciphertext, secret) = done?;
        Ok(CompletedKeyExchange {
            group: self.name(),
            pub_key: ciphertext,
            secret,
        })
    }

    fn name(&self) -> NamedGroup {
        NamedGroup::MLKEM768
    }

    fn usable_for_version(&self, version: ProtocolVersion) -> bool {
        version == ProtocolVersion::TLSv1_3
    }
}

/// A client's key pair waiting for the server's ciphertext.
pub(crate) struct KeyPair {
    dk: Box<DecapsulationKey>,
    ek: Vec<u8>,
}

impl KeyPair {
    /// `ML-KEM.KeyGen_internal(d, z)` with `seed = d || z`.
    pub(crate) fn from_seed(seed: &[u8; 64]) -> Self {
        let dk = DecapsulationKey::from_seed(Seed::from(*seed));
        let ek = dk.encapsulation_key().to_bytes().to_vec();
        Self {
            dk: Box::new(dk),
            ek,
        }
    }

    /// `ML-KEM.Decaps`. A ciphertext of the wrong length is refused; any other ciphertext
    /// gives a secret (implicit rejection, as FIPS 203 requires).
    pub(crate) fn decapsulate(&self, ciphertext: &[u8]) -> Result<SharedSecret, Error> {
        let ct = Ciphertext::try_from(ciphertext).map_err(|_| INVALID_KEY_SHARE)?;
        let mut k = self.dk.decapsulate(&ct);
        let secret = SharedSecret::from(k.as_slice());
        k.as_mut_slice().zeroize();
        Ok(secret)
    }
}

impl ActiveKeyExchange for KeyPair {
    fn complete(self: Box<Self>, peer_pub_key: &[u8]) -> Result<SharedSecret, Error> {
        self.decapsulate(peer_pub_key)
    }

    fn pub_key(&self) -> &[u8] {
        &self.ek
    }

    fn group(&self) -> NamedGroup {
        NamedGroup::MLKEM768
    }
}

/// `ML-KEM.Encaps_internal(ek, m)` after the encapsulation key check of FIPS 203 7.2
/// (length and modulus). Returns the ciphertext and the shared secret.
pub(crate) fn encapsulate(ek: &[u8], m: &[u8; 32]) -> Result<(Vec<u8>, SharedSecret), Error> {
    let key = ek.try_into().map_err(|_| INVALID_KEY_SHARE)?;
    let ek = EncapsulationKey::new(key).map_err(|_| INVALID_KEY_SHARE)?;
    let (ct, mut k) = ek.encapsulate_deterministic(&B32::from(*m));
    let secret = SharedSecret::from(k.as_slice());
    k.as_mut_slice().zeroize();
    Ok((ct.to_vec(), secret))
}

#[cfg(test)]
mod tests {
    //! Known-answer tests from NIST's ACVP server (see `testdata/mlkem768-acvp.json`).

    use super::*;
    use serde_json::Value;

    fn vectors() -> Value {
        serde_json::from_str(include_str!("../testdata/mlkem768-acvp.json")).unwrap()
    }

    fn hex(v: &Value) -> Vec<u8> {
        let s = v.as_str().unwrap();
        (0..s.len())
            .step_by(2)
            .map(|i| u8::from_str_radix(&s[i..i + 2], 16).unwrap())
            .collect()
    }

    fn cases<'a>(all: &'a Value, group: &str) -> &'a [Value] {
        let list = all[group].as_array().unwrap();
        assert_eq!(list.len(), 10, "{group}");
        list
    }

    #[test]
    fn key_generation() {
        let all = vectors();
        for t in cases(&all, "keyGen") {
            let mut seed = [0u8; 64];
            seed[..32].copy_from_slice(&hex(&t["d"]));
            seed[32..].copy_from_slice(&hex(&t["z"]));
            let pair = KeyPair::from_seed(&seed);
            assert_eq!(pair.ek, hex(&t["ek"]), "keyGen tcId {}", t["tcId"]);
            assert_eq!(pair.ek.len(), ENCAPSULATION_KEY_LEN);
            // The pair decapsulates what is encapsulated to it.
            let (ct, k) = encapsulate(&pair.ek, &[7; 32]).unwrap();
            assert_eq!(ct.len(), CIPHERTEXT_LEN);
            let back = pair.decapsulate(&ct).unwrap();
            assert_eq!(back.secret_bytes(), k.secret_bytes());
        }
    }

    #[test]
    fn encapsulation() {
        let all = vectors();
        for t in cases(&all, "encapsulation") {
            let m: [u8; 32] = hex(&t["m"]).try_into().unwrap();
            let (ct, k) = encapsulate(&hex(&t["ek"]), &m).unwrap();
            assert_eq!(ct, hex(&t["c"]), "encapsulation tcId {}", t["tcId"]);
            assert_eq!(k.secret_bytes(), hex(&t["k"]), "tcId {}", t["tcId"]);
        }
    }

    #[test]
    fn decapsulation_with_implicit_rejection() {
        let all = vectors();
        let mut modified = 0;
        for t in cases(&all, "decapsulation") {
            let dk = hex(&t["dk"]);
            #[allow(deprecated, reason = "ACVP gives the expanded key form, not a seed")]
            let dk = {
                use ml_kem::ExpandedKeyEncoding as _;
                DecapsulationKey::from_expanded_bytes(dk.as_slice().try_into().unwrap()).unwrap()
            };
            let pair = KeyPair {
                ek: dk.encapsulation_key().to_bytes().to_vec(),
                dk: Box::new(dk),
            };
            let k = pair.decapsulate(&hex(&t["c"])).unwrap();
            assert_eq!(
                k.secret_bytes(),
                hex(&t["k"]),
                "decapsulation tcId {}",
                t["tcId"]
            );
            modified += usize::from(t["reason"] == "modified ciphertext");
        }
        assert!(modified > 0, "the vectors include rejected ciphertexts");
    }

    #[test]
    fn encapsulation_key_check() {
        let all = vectors();
        let mut refused = 0;
        for t in cases(&all, "encapsulationKeyCheck") {
            let ok = encapsulate(&hex(&t["ek"]), &[1; 32]).is_ok();
            assert_eq!(ok, t["testPassed"].as_bool().unwrap(), "tcId {}", t["tcId"]);
            refused += usize::from(!ok);
        }
        assert!(refused > 0);
    }

    #[test]
    fn wrong_lengths_are_refused() {
        let pair = KeyPair::from_seed(&[3; 64]);
        assert!(pair.decapsulate(&[0; CIPHERTEXT_LEN - 1]).is_err());
        assert!(encapsulate(&pair.ek[1..], &[0; 32]).is_err());
    }
}
