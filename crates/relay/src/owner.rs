//! Proof that a relay started on demand is its user's own. The default
//! relay is a loopback address that any local process could be listening
//! on first, and a relay sees the session in plain text: so the host sends
//! a fresh nonce with its `/host` upgrade, and a relay started with the
//! user's owner key answers with an HMAC of it. Only a process that can
//! read the key, kept where only its user can, can answer; the host sends
//! nothing to one that does not.

use std::sync::Arc;

use hmac::{Hmac, KeyInit, Mac};
use secrecy::{ExposeSecret, SecretSlice};
use sha2::Sha256;

/// The host's fresh nonce, on its `/host` upgrade request.
pub const NONCE_HEADER: &str = "x-duet-host-nonce";
/// The relay's proof, on its upgrade response.
pub const PROOF_HEADER: &str = "x-duet-relay-proof";
/// Longest nonce a relay answers, in bytes.
const MAX_NONCE: usize = 128;

/// A user's owner key. Cheap to clone; never printed.
#[derive(Clone)]
pub struct OwnerKey(Arc<SecretSlice<u8>>);

impl std::fmt::Debug for OwnerKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("OwnerKey(..)")
    }
}

impl OwnerKey {
    #[must_use]
    pub fn new(key: Vec<u8>) -> Self {
        Self(Arc::new(SecretSlice::from(key)))
    }

    fn mac(&self, nonce: &str) -> Option<Hmac<Sha256>> {
        if nonce.is_empty() || nonce.len() > MAX_NONCE {
            return None;
        }
        let mut mac = Hmac::<Sha256>::new_from_slice(self.0.expose_secret()).ok()?;
        mac.update(nonce.as_bytes());
        Some(mac)
    }

    /// The proof for `nonce`, in hex; `None` for a nonce no host sends.
    #[must_use]
    pub fn proof(&self, nonce: &str) -> Option<String> {
        Some(hex::encode(self.mac(nonce)?.finalize().into_bytes()))
    }

    /// Whether `proof` is this key's for `nonce`, compared in constant
    /// time.
    #[must_use]
    pub fn verifies(&self, nonce: &str, proof: &str) -> bool {
        let (Some(mac), Ok(proof)) = (self.mac(nonce), hex::decode(proof)) else {
            return false;
        };
        mac.verify_slice(&proof).is_ok()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_same_key_proves_a_nonce() {
        let key = OwnerKey::new(b"one".to_vec());
        let proof = key.proof("nonce-1");
        assert!(proof.as_deref().is_some_and(|p| key.verifies("nonce-1", p)));
        let proof = proof.unwrap_or_default();
        assert!(!key.verifies("nonce-2", &proof), "another nonce");
        assert!(!OwnerKey::new(b"two".to_vec()).verifies("nonce-1", &proof));
        assert!(!key.verifies("nonce-1", "zz"), "not hex");
        assert_eq!(key.proof(""), None);
        assert_eq!(key.proof(&"n".repeat(MAX_NONCE + 1)), None);
        assert_eq!(format!("{key:?}"), "OwnerKey(..)");
    }
}
