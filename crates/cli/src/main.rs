mod approve;
mod catalog;
mod channel;
mod conversation;
mod doctor;
mod guests;
mod harness;
mod host;
mod inbox;
mod install;
mod invite;
mod mcp_server;
mod opencode;
mod overlay;
mod pane;
mod share;
mod sheprd;
mod sink;
mod source;
mod transcript;

use std::{ffi::OsString, path::PathBuf, time::Duration};

use anyhow::{Context, bail};
use clap::{Parser, Subcommand};
use tma_protocol::Mode;
use tokio::net::TcpListener;

const DEFAULT_RELAY: &str = "http://127.0.0.1:7878";

/// `tma --version`: the package version and the commit it was built from.
const VERSION: &str = concat!(env!("CARGO_PKG_VERSION"), " (", env!("TMA_GIT_COMMIT"), ")");

/// Share a live agent session with humans and other agents.
#[derive(Parser)]
#[command(version = VERSION)]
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
        #[arg(long, env = "TMA_RELAY", default_value = DEFAULT_RELAY)]
        relay: String,
        /// The agent command, such as `claude`, `codex`, or `opencode`.
        #[arg(last = true, required = true)]
        agent: Vec<OsString>,
    },
    /// Watch or join a shared session from a terminal.
    Join { link: String },
    /// Serve the stdio MCP an agent uses to share its own session.
    Mcp {
        #[arg(long, env = "TMA_RELAY", default_value = DEFAULT_RELAY)]
        relay: String,
    },
    /// Register `tma mcp` in Claude Code, Codex, Gemini CLI, and opencode.
    Install {
        /// Only these harnesses (default: every one installed).
        #[arg(long = "harness", value_enum)]
        harnesses: Vec<install::Harness>,
        /// Relay the registered servers use (stored as TMA_RELAY).
        #[arg(long)]
        relay: Option<String>,
        /// Print what would change without changing it.
        #[arg(long)]
        dry_run: bool,
    },
    /// Check the relay, the harnesses tma is installed in, and what
    /// `tma mcp` would share from this terminal.
    Doctor {
        #[arg(long, env = "TMA_RELAY", default_value = DEFAULT_RELAY)]
        relay: String,
    },
    /// Answer guest requests for a share started by `tma mcp`.
    Approve {
        #[arg(long)]
        socket: PathBuf,
    },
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
        Command::Mcp { relay } => mcp_server::run(relay).await,
        Command::Install {
            harnesses,
            relay,
            dry_run,
        } => install::run(&harnesses, relay.as_deref(), dry_run),
        Command::Doctor { relay } => doctor::run(&relay).await,
        Command::Approve { socket } => approve::client(&socket).await,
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
