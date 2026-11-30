//! Proof that a relay started on demand is its user's own. The default
//! relay is a loopback address that any local process could be listening
//! on first, and a relay sees the session in plain text: so the host sends
//! a fresh nonce with its `/host` upgrade, and a relay started with the
//! user's owner key answers with an HMAC of it. Only a process that can
//! read the key, kept where only its user can, can answer; the host sends
//! nothing to one that does not.
//!
//! The proof covers the address the relay listens on, and the host checks
//! it against the address it dialled: a relay of the user's on another
//! port proves only that port, so a process holding the default address
//! cannot hand a host's nonce on to it and pass its answer back.

use std::{net::SocketAddr, sync::Arc};

use hmac::{Hmac, KeyInit, Mac};
use secrecy::{ExposeSecret, SecretSlice};
use sha2::Sha256;

/// The host's fresh nonce, on its `/host` upgrade request.
pub const NONCE_HEADER: &str = "x-duet-host-nonce";
/// The relay's proof, on its upgrade response.
pub const PROOF_HEADER: &str = "x-duet-relay-proof";
/// Longest nonce a relay answers, in bytes.
const MAX_NONCE: usize = 128;
/// What the MAC is for, so it is never valid as anything else.
const CONTEXT: &[u8] = b"duet relay owner proof v2\0";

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

    fn mac(&self, address: SocketAddr, nonce: &str) -> Option<Hmac<Sha256>> {
        if nonce.is_empty() || nonce.len() > MAX_NONCE {
            return None;
        }
        let mut mac = Hmac::<Sha256>::new_from_slice(self.0.expose_secret()).ok()?;
        mac.update(CONTEXT);
        mac.update(address.to_string().as_bytes());
        mac.update(b"\0");
        mac.update(nonce.as_bytes());
        Some(mac)
    }

    /// The proof for `nonce` by the relay listening on `address`, in hex;
    /// `None` for a nonce no host sends.
    #[must_use]
    pub fn proof(&self, address: SocketAddr, nonce: &str) -> Option<String> {
        Some(hex::encode(
            self.mac(address, nonce)?.finalize().into_bytes(),
        ))
    }

    /// Whether `proof` is this key's for `nonce` from the relay at
    /// `address` (the one the host dialled), compared in constant time.
    #[must_use]
    pub fn verifies(&self, address: SocketAddr, nonce: &str, proof: &str) -> bool {
        let (Some(mac), Ok(proof)) = (self.mac(address, nonce), hex::decode(proof)) else {
            return false;
        };
        mac.verify_slice(&proof).is_ok()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const AT: SocketAddr = SocketAddr::V4(std::net::SocketAddrV4::new(
        std::net::Ipv4Addr::LOCALHOST,
        7878,
    ));

    #[test]
    fn only_the_same_key_proves_a_nonce() {
        let key = OwnerKey::new(b"one".to_vec());
        let proof = key.proof(AT, "nonce-1");
        assert!(
            proof
                .as_deref()
                .is_some_and(|p| key.verifies(AT, "nonce-1", p))
        );
        let proof = proof.unwrap_or_default();
        assert!(!key.verifies(AT, "nonce-2", &proof), "another nonce");
        assert!(!OwnerKey::new(b"two".to_vec()).verifies(AT, "nonce-1", &proof));
        assert!(!key.verifies(AT, "nonce-1", "zz"), "not hex");
        assert_eq!(key.proof(AT, ""), None);
        assert_eq!(key.proof(AT, &"n".repeat(MAX_NONCE + 1)), None);
        assert_eq!(format!("{key:?}"), "OwnerKey(..)");
    }

    /// A relay of the user's on another port, or another loopback
    /// address, proves only itself: its answer is no proof for the
    /// address the host dialled.
    #[test]
    fn a_proof_holds_only_for_the_relay_address() {
        let key = OwnerKey::new(b"one".to_vec());
        let other = SocketAddr::from(([127, 0, 0, 1], 47923));
        let v6 = SocketAddr::from((std::net::Ipv6Addr::LOCALHOST, 7878));
        let proof = key.proof(other, "nonce-1").unwrap_or_default();
        assert!(key.verifies(other, "nonce-1", &proof));
        assert!(!key.verifies(AT, "nonce-1", &proof), "another port");
        assert!(!key.verifies(v6, "nonce-1", &proof), "another address");
        // Nor is it the MAC of the nonce alone, as relays before the
        // address was bound answered.
        let Ok(mut bare) = Hmac::<Sha256>::new_from_slice(b"one") else {
            panic!("no HMAC");
        };
        bare.update(b"nonce-1");
        let bare = hex::encode(bare.finalize().into_bytes());
        assert!(!key.verifies(AT, "nonce-1", &bare));
    }
}
