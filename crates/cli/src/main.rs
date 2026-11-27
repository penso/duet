mod invite;
mod share;

use std::{ffi::OsString, time::Duration};

use anyhow::{Context, bail};
use clap::{Parser, Subcommand};
use tma_protocol::Mode;
use tokio::net::TcpListener;

/// Share a live agent session with humans and other agents.
#[derive(Parser)]
#[command(version)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Run an agent in a shared terminal and print a join link for it.
    Share {
        /// Guest permission mode: read-only, ask, auto (asks only for
        /// critical input), or bypass.
        #[arg(long, default_value = "read-only")]
        mode: Mode,
        /// How long the link stays valid, in minutes.
        #[arg(long, default_value_t = 30)]
        ttl_minutes: u64,
        /// Relay URL.
        #[arg(long, env = "TMA_RELAY", default_value = "http://127.0.0.1:7878")]
        relay: String,
        /// The agent command, such as `claude`, `codex`, or `opencode`.
        #[arg(last = true, required = true)]
        agent: Vec<OsString>,
    },
    /// Watch or join a shared session from a terminal.
    Join { link: String },
    /// Serve the stdio MCP a host agent uses to create and revoke shares.
    Mcp,
    /// Run a relay.
    Relay {
        #[arg(long, default_value = "127.0.0.1:7878")]
        listen: String,
        /// Base URL guests use to reach this relay, for invite pages.
        #[arg(long, env = "TMA_PUBLIC_URL")]
        public_url: Option<String>,
    },
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    match Cli::parse().command {
        Command::Share {
            mode,
            ttl_minutes,
            relay,
            agent,
        } => {
            let ttl = Duration::from_secs(ttl_minutes.saturating_mul(60));
            let code = share::run(share::ShareArgs {
                relay,
                mode,
                ttl,
                agent,
            })
            .await?;
            std::process::exit(code)
        },
        Command::Join { .. } => bail!("join is not implemented yet"),
        Command::Mcp => bail!("mcp is not implemented yet"),
        Command::Relay { listen, public_url } => {
            tracing_subscriber::fmt()
                .with_env_filter(tracing_subscriber::EnvFilter::from_default_env())
                .init();
            let listener = TcpListener::bind(&listen)
                .await
                .with_context(|| format!("could not listen on {listen}"))?;
            eprintln!("tma relay listening on http://{}", listener.local_addr()?);
            let config = tma_relay::Config {
                public_url,
                ..tma_relay::Config::default()
            };
            Ok(tma_relay::serve(listener, config).await?)
        },
    }
}
