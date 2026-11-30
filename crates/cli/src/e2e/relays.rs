//! Which Sheprd relays a share listens on: the ones the user names, or
//! Sheprd's own, from its signed list at `https://sheprd.org/relays.json`.

use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{Context, bail};
use sheprd_relay::{
    Endpoint,
    directory::{
        self, Directory, MAX_BYTES,
        signed::{ED25519_URL, MAX_SIGNATURE, OPENPGP_URL, Signatures},
    },
    pin::Pin,
};

use super::link::MAX_RELAYS;

const FETCH_TIMEOUT: Duration = Duration::from_secs(10);

/// A relay to listen on, with the certificate pin a signed list gives it.
#[derive(Clone, Debug)]
pub(crate) struct Relay {
    pub(crate) endpoint: Endpoint,
    pub(crate) pin: Option<Pin>,
    /// From Sheprd's list: it must resolve to public addresses only.
    pub(crate) listed: bool,
}

impl Relay {
    /// Refuses a listed relay whose name resolves to this machine or its
    /// network: the list is signed, but where its names point is not.
    pub(crate) async fn check_address(&self) -> anyhow::Result<()> {
        if !self.listed {
            return Ok(());
        }
        let host = self.endpoint.hostname();
        let private = tokio::net::lookup_host((host.as_str(), 443))
            .await
            .with_context(|| format!("could not resolve {host}"))?
            .any(|address| !sheprd_relay::endpoint::public(address.ip()));
        if private {
            bail!("{host} resolves to a private address; not using it");
        }
        Ok(())
    }
}

/// The relays named by the user (`--sheprd-relay`), or else Sheprd's.
pub(crate) async fn choose(named: &[String]) -> anyhow::Result<Vec<Relay>> {
    if !named.is_empty() {
        return named
            .iter()
            .take(MAX_RELAYS)
            .map(|text| {
                Ok(Relay {
                    endpoint: Endpoint::parse(text)
                        .with_context(|| format!("`{text}` is not a relay endpoint"))?,
                    pin: None,
                    listed: false,
                })
            })
            .collect();
    }
    let signed = tokio::task::spawn_blocking(fetch_signed).await??;
    let relays: Vec<Relay> = signed
        .relays
        .into_iter()
        .take(MAX_RELAYS)
        .map(|relay| Relay {
            endpoint: relay.endpoint,
            pin: relay.quic_pin,
            listed: true,
        })
        .collect();
    if relays.is_empty() {
        bail!(
            "Sheprd lists no relays for now; run your own (see {}) and pass --sheprd-relay",
            directory::SETUP_URL
        );
    }
    Ok(relays)
}

/// Sheprd's list, taken only when one of its compiled-in signers signed it
/// and it has not expired. Blocking.
fn fetch_signed() -> anyhow::Result<Directory> {
    let agent: ureq::Agent = ureq::Agent::config_builder()
        .timeout_global(Some(FETCH_TIMEOUT))
        .max_redirects(0)
        .build()
        .into();
    let get = |url: &str, limit: usize| -> anyhow::Result<Vec<u8>> {
        Ok(agent
            .get(url)
            .call()?
            .body_mut()
            .with_config()
            .limit(u64::try_from(limit)?)
            .read_to_vec()?)
    };
    let list = get(directory::URL, MAX_BYTES)
        .with_context(|| format!("could not load Sheprd's relay list at {}", directory::URL))?;
    let openpgp = get(OPENPGP_URL, MAX_SIGNATURE).ok();
    let ed25519 = get(ED25519_URL, MAX_SIGNATURE).ok();
    let now = SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs();
    let signed = Directory::verify(
        &list,
        Signatures {
            openpgp: openpgp.as_deref(),
            ed25519: ed25519.as_deref(),
        },
        now,
        None,
    )
    .context("Sheprd's relay list is not signed by a key duet trusts")?;
    Ok(signed.directory)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn named_relays_are_used_as_given() -> anyhow::Result<()> {
        let relays = choose(&["relay.example.org".into()]).await?;
        assert_eq!(relays.len(), 1);
        assert_eq!(
            relays[0].endpoint,
            Endpoint::parse("https://relay.example.org")?
        );
        assert!(choose(&["http://relay.example.org".into()]).await.is_err());
        Ok(())
    }

    #[tokio::test]
    async fn listed_relays_must_resolve_to_public_addresses() -> anyhow::Result<()> {
        let relay = Relay {
            endpoint: Endpoint::parse("https://localhost")?,
            pin: None,
            listed: true,
        };
        assert!(relay.check_address().await.is_err());
        let named = Relay {
            listed: false,
            ..relay
        };
        named.check_address().await?;
        Ok(())
    }
}
