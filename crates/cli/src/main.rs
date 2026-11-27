use std::{ffi::OsString, time::Duration};

use anyhow::bail;
use clap::{Parser, Subcommand};
use tma_protocol::Mode;

/// Share a live agent session with humans and other agents.
#[derive(Parser)]
#[command(version)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Run an agent in a shared terminal and print invites for it.
    Share {
        /// Guest permission mode: read-only, ask, auto (asks only for
        /// critical input), or bypass. Change it live while sharing.
        #[arg(long, default_value = "read-only")]
        mode: Mode,
        /// How long invites stay valid, in minutes.
        #[arg(long, default_value_t = 30)]
        ttl_minutes: u64,
        /// The agent command, such as `claude` or `codex`.
        #[arg(last = true, required = true)]
        agent: Vec<OsString>,
    },
    /// Watch or join a shared session from a terminal.
    Join { invite: String },
    /// Serve the stdio MCP a host agent uses to create and revoke shares.
    Mcp,
    /// Run a self-hosted relay. Without one, `share` uses the public relay.
    Relay {
        #[arg(long, default_value = "127.0.0.1:7878")]
        listen: String,
    },
}

fn main() -> anyhow::Result<()> {
    match Cli::parse().command {
        Command::Share {
            mode,
            ttl_minutes,
            agent,
        } => {
            let ttl = Duration::from_secs(ttl_minutes.saturating_mul(60));
            bail!("share is not implemented yet (mode {mode:?}, ttl {ttl:?}, agent {agent:?})")
        },
        Command::Join { .. } => bail!("join is not implemented yet"),
        Command::Mcp => bail!("mcp is not implemented yet"),
        Command::Relay { .. } => bail!("relay is not implemented yet"),
    }
}
