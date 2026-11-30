//! Keys a share makes or derives from its secret.
//!
//! The host makes a fresh relay key (its route) and fresh tunnel keys for
//! every share. A guest's relay dial key and tunnel keys both derive from
//! the link's secret, so the host knows in advance the one dial key to
//! name on the relays and the one tunnel key to accept: holding the link
//! is what lets a guest in, and nothing else does.

use p256::ecdsa::SigningKey;
use sha2::{Digest, Sha256};
use sheprd_tunnel::Keys;

use super::link::Secret;

/// A 32-byte key for `purpose`, from the share's secret.
fn derive(secret: &Secret, purpose: &str) -> [u8; 32] {
    Sha256::new()
        .chain_update(b"duet/sheprd/")
        .chain_update(purpose.as_bytes())
        .chain_update([0])
        .chain_update(secret.0)
        .finalize()
        .into()
}

/// The key a guest dials the host's relays with.
pub(crate) fn dial_key(secret: &Secret) -> SigningKey {
    sheprd_relay::route::pairing_dial_key(&derive(secret, "dial/v1"))
}

/// The guest's static tunnel keys.
pub(crate) fn guest_keys(secret: &Secret) -> Keys {
    let x25519 = derive(secret, "guest/x25519/v1");
    let mut seed = [0; 64];
    seed[..32].copy_from_slice(&derive(secret, "guest/mlkem/a/v1"));
    seed[32..].copy_from_slice(&derive(secret, "guest/mlkem/b/v1"));
    Keys::from_secrets(x25519, seed)
}

/// A fresh relay key: the share's route on every relay.
pub(crate) fn relay_key() -> anyhow::Result<SigningKey> {
    loop {
        let mut bytes = [0; 32];
        getrandom::fill(&mut bytes)
            .map_err(|error| anyhow::anyhow!("no randomness for the relay key: {error}"))?;
        // Out of the curve's range about once in 2^32 tries.
        if let Ok(key) = SigningKey::from_slice(&bytes) {
            return Ok(key);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keys_derive_from_the_secret_alone() {
        let one = Secret([1; 32]);
        let two = Secret([2; 32]);
        assert_eq!(dial_key(&one), dial_key(&one));
        assert_ne!(dial_key(&one), dial_key(&two));
        assert_eq!(
            guest_keys(&one).identity(),
            guest_keys(&one).identity(),
            "a guest's tunnel key is the one the host expects"
        );
        assert_ne!(guest_keys(&one).identity(), guest_keys(&two).identity());
        // The dial key and the tunnel key are not the same secret.
        assert_ne!(derive(&one, "dial/v1"), derive(&one, "guest/x25519/v1"));
    }

    #[test]
    fn relay_keys_are_fresh() -> anyhow::Result<()> {
        assert_ne!(relay_key()?, relay_key()?);
        Ok(())
    }
}
