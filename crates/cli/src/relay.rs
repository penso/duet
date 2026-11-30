//! `duet relay`: run a relay, on this machine or in public.

use std::{io::IsTerminal, time::Duration};

use anyhow::Context;
use clap::Args;
use tokio::net::TcpListener;

fn defaults() -> duet_relay::Limits {
    duet_relay::Limits::default()
}

#[derive(Args)]
pub(crate) struct RelayArgs {
    #[arg(long, env = "DUET_LISTEN", default_value = "127.0.0.1:7878")]
    listen: String,
    /// Base URL guests use to reach this relay, for invite pages, such as
    /// `https://duet.example.com`. Set it whenever the relay is public.
    #[arg(long, env = "DUET_PUBLIC_URL")]
    public_url: Option<String>,
    /// Header a trusted reverse proxy sets to the client address, such as
    /// `x-forwarded-for` or `fly-client-ip`. Only set it when clients cannot
    /// reach the relay except through that proxy.
    #[arg(long, env = "DUET_CLIENT_IP_HEADER")]
    client_ip_header: Option<String>,
    /// Serve Prometheus metrics at `/metrics` on this address; keep it
    /// private.
    #[arg(long, env = "DUET_METRICS_LISTEN")]
    metrics_listen: Option<String>,
    /// Live sessions on the whole relay.
    #[arg(long, env = "DUET_MAX_SESSIONS", default_value_t = defaults().max_sessions)]
    max_sessions: usize,
    /// Live sessions opened from one address (one IPv6 /64).
    #[arg(long, env = "DUET_MAX_SESSIONS_PER_IP", default_value_t = defaults().max_sessions_per_ip)]
    max_sessions_per_ip: usize,
    /// Sessions one address may open per minute.
    #[arg(long, env = "DUET_SESSIONS_PER_MINUTE", default_value_t = defaults().sessions_per_minute,
          value_parser = clap::value_parser!(u32).range(1..))]
    sessions_per_minute: u32,
    /// Guest requests (invite pages, MCP calls) per address per minute.
    #[arg(long, env = "DUET_GUEST_CALLS_PER_MINUTE", default_value_t = defaults().guest_calls_per_minute,
          value_parser = clap::value_parser!(u32).range(1..))]
    guest_calls_per_minute: u32,
    /// Guests connected to one session at once.
    #[arg(long, env = "DUET_MAX_GUESTS", default_value_t = defaults().max_guests)]
    max_guests: usize,
    /// Largest guest request, in bytes.
    #[arg(long, env = "DUET_MAX_BODY_BYTES", default_value_t = defaults().max_body_bytes)]
    max_body_bytes: usize,
    /// Host output per session, in bytes per second; faster hosts are slowed.
    #[arg(long, env = "DUET_HOST_BYTES_PER_SEC", default_value_t = defaults().host_bytes_per_sec)]
    host_bytes_per_sec: u64,
    /// Close a session after this many minutes with no host output and no
    /// guest call.
    #[arg(long, env = "DUET_IDLE_TIMEOUT_MINUTES", default_value_t = defaults().idle_timeout.as_secs() / 60,
          value_parser = clap::value_parser!(u64).range(1..))]
    idle_timeout_minutes: u64,
    /// Memory all sessions may hold together, in MiB (screens, handoffs,
    /// queues, the frame being read); a share that does not fit is refused.
    /// Default: 256.
    #[arg(long, env = "DUET_MAX_SESSION_MIB")]
    max_session_mib: Option<usize>,
    /// The name `--max-session-mib` had when it counted screens only;
    /// still read, so an older deployment keeps its setting.
    #[arg(long, env = "DUET_MAX_SCREEN_MIB", hide = true)]
    max_screen_mib: Option<usize>,
    /// Set by `duet share` and `duet mcp` when they start this relay on
    /// demand: the file with the user's owner key, so the relay can prove
    /// to them that it is theirs (`duet_relay::owner`).
    #[arg(long, hide = true)]
    owner_key_file: Option<std::path::PathBuf>,
}

impl RelayArgs {
    fn config(self) -> anyhow::Result<duet_relay::Config> {
        let owner_key = match &self.owner_key_file {
            Some(path) => Some(duet_relay::owner::OwnerKey::new(
                std::fs::read(path)
                    .with_context(|| format!("could not read the owner key {}", path.display()))?,
            )),
            None => None,
        };
        Ok(duet_relay::Config {
            public_url: self.public_url,
            client_ip_header: self.client_ip_header,
            limits: duet_relay::Limits {
                max_sessions: self.max_sessions,
                max_sessions_per_ip: self.max_sessions_per_ip,
                sessions_per_minute: self.sessions_per_minute,
                guest_calls_per_minute: self.guest_calls_per_minute,
                max_guests: self.max_guests,
                max_body_bytes: self.max_body_bytes,
                host_bytes_per_sec: self.host_bytes_per_sec,
                idle_timeout: Duration::from_secs(self.idle_timeout_minutes.saturating_mul(60)),
                max_session_mib: self
                    .max_session_mib
                    .or(self.max_screen_mib)
                    .unwrap_or(defaults().max_session_mib),
            },
            owner_key,
        })
    }
}

pub(crate) async fn run(args: RelayArgs) -> anyhow::Result<()> {
    // Colors only on a terminal, so service logs stay plain text.
    tracing_subscriber::fmt()
        .with_env_filter(tracing_subscriber::EnvFilter::from_default_env())
        .with_ansi(std::io::stderr().is_terminal())
        .with_writer(std::io::stderr)
        .init();
    let listen = args.listen.clone();
    let listener = TcpListener::bind(&listen)
        .await
        .with_context(|| format!("could not listen on {listen}"))?;
    eprintln!("duet relay listening on http://{}", listener.local_addr()?);
    let metrics = match &args.metrics_listen {
        Some(address) => {
            let listener = TcpListener::bind(address)
                .await
                .with_context(|| format!("could not listen on {address} for metrics"))?;
            eprintln!("metrics on http://{}/metrics", listener.local_addr()?);
            Some(listener)
        },
        None => None,
    };
    Ok(duet_relay::serve_with_metrics(listener, metrics, args.config()?).await?)
}

#[cfg(test)]
mod tests {
    use clap::Parser;

    use super::*;

    #[derive(Parser)]
    struct Cli {
        #[command(flatten)]
        relay: RelayArgs,
    }

    #[test]
    fn flags_reach_the_relay_config() -> anyhow::Result<()> {
        let cli = Cli::try_parse_from([
            "duet",
            "--max-guests",
            "2",
            "--idle-timeout-minutes",
            "5",
            "--client-ip-header",
            "fly-client-ip",
            "--max-screen-mib",
            "64",
        ])?;
        let config = cli.relay.config()?;
        assert_eq!(config.limits.max_guests, 2);
        assert_eq!(config.limits.idle_timeout, Duration::from_secs(300));
        assert_eq!(config.client_ip_header.as_deref(), Some("fly-client-ip"));
        assert_eq!(
            config.limits.max_session_mib, 64,
            "the old name still works"
        );
        assert_eq!(
            config.limits.max_sessions_per_ip,
            defaults().max_sessions_per_ip
        );
        assert!(Cli::try_parse_from(["duet", "--sessions-per-minute", "0"]).is_err());
        let both =
            Cli::try_parse_from(["duet", "--max-screen-mib", "64", "--max-session-mib", "300"])?;
        assert_eq!(both.relay.config()?.limits.max_session_mib, 300);
        Ok(())
    }
}
