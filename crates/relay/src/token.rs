//! Random identifiers and bearer tokens. The relay keeps only token hashes.

use sha2::{Digest, Sha256};

/// `bytes` random bytes, hex encoded. Sessions use 64 bits, tokens 128.
pub(crate) fn random_hex(bytes: usize) -> Result<String, getrandom::Error> {
    let mut buf = vec![0_u8; bytes];
    getrandom::fill(&mut buf)?;
    Ok(hex::encode(buf))
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) struct TokenHash([u8; 32]);

impl TokenHash {
    pub(crate) fn of(token: &str) -> Self {
        Self(Sha256::digest(token.as_bytes()).into())
    }

    /// Constant-time comparison, so response timing reveals nothing.
    pub(crate) fn matches(&self, token: &str) -> bool {
        let other = Self::of(token);
        self.0
            .iter()
            .zip(other.0.iter())
            .fold(0_u8, |acc, (a, b)| acc | (a ^ b))
            == 0
    }
}

impl std::fmt::Debug for TokenHash {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("TokenHash([REDACTED])")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hash_matches_only_its_token() -> Result<(), getrandom::Error> {
        let token = random_hex(32)?;
        assert_eq!(token.len(), 64);
        let hash = TokenHash::of(&token);
        assert!(hash.matches(&token));
        assert!(!hash.matches("guess"));
        assert_ne!(random_hex(32)?, token);
        Ok(())
    }
}
