//! Ask a specialist: the host's agent, when stuck, asks an expert agent
//! from the person's own directory (`directory`), always with the person's
//! approval (`ask`).
//!
//! - `tma specialist add|list|remove` keeps the directory.
//! - `tma mcp` offers `specialists` and `ask_specialist`.
//!
//! The specialist reads this session through a read-only share made for
//! it alone, which ends with its answer or its timeout; it never types.

mod ask;
mod audit;
mod directory;
mod files;
mod message;
mod reach;
mod secrets;

use std::io::BufRead as _;

use anyhow::bail;
use clap::Subcommand;
use secrecy::SecretString;
use serde_json::{Value, json};

use crate::{Route, mcp_peer::Peer, source::Context};

/// `tma specialist …`
#[derive(Debug, Subcommand)]
pub(crate) enum Command {
    /// Add a specialist: `--link <join link>` for a long-lived shared
    /// session, or a command after `--`, started for each question with it
    /// on stdin (`{mcp_config}` in its arguments becomes an MCP config file
    /// for the read-only share; its link is in `TMA_SPECIALIST_LINK`).
    Add {
        name: String,
        /// One line: what it knows, so the agent picks the right one.
        #[arg(long)]
        description: String,
        /// A tma join link to the specialist's shared session; `-` reads
        /// it from stdin, so it stays out of the shell's history.
        #[arg(long, conflicts_with = "command")]
        link: Option<String>,
        /// Seconds it has to answer (default 300, 30 to 1800).
        #[arg(long)]
        timeout_secs: Option<u64>,
        #[arg(last = true)]
        command: Vec<String>,
    },
    /// List specialists (links are never printed).
    List,
    /// Remove a specialist.
    Remove { name: String },
}

pub(crate) fn run(command: Command) -> anyhow::Result<()> {
    let path = directory::path()?;
    let mut known = directory::load_from(&path)?;
    match command {
        Command::Add {
            name,
            description,
            link,
            timeout_secs,
            command,
        } => {
            let reach = match (link, command.is_empty()) {
                (Some(link), true) => directory::Reach::Link(SecretString::from(read_link(link)?)),
                (None, false) => directory::Reach::Command(command),
                _ => bail!("give either --link or a command after --"),
            };
            known.add(directory::Specialist::new(
                &name,
                &description,
                reach,
                timeout_secs,
            )?)?;
            directory::save_to(&path, &known)?;
            println!("Added `{name}` to {}.", path.display());
        },
        Command::List => println!("{}", known.describe()),
        Command::Remove { name } => {
            if !known.remove(&name) {
                bail!("no specialist named `{}`", name.escape_default());
            }
            directory::save_to(&path, &known)?;
            println!("Removed `{name}`.");
        },
    }
    Ok(())
}

fn read_link(link: String) -> anyhow::Result<String> {
    if link != "-" {
        return Ok(link);
    }
    let mut line = String::new();
    std::io::stdin().lock().read_line(&mut line)?;
    Ok(line.trim().to_owned())
}

/// The tools `tma mcp` adds for specialists.
pub(crate) fn tools() -> Vec<Value> {
    vec![
        json!({
            "name": "specialists",
            "description": "The specialist agents the user set up for ask_specialist: each \
                one's name and what it knows.",
            "inputSchema": { "type": "object", "properties": {}, "additionalProperties": false },
            "annotations": { "readOnlyHint": true },
        }),
        json!({
            "name": "ask_specialist",
            "description": "When you are stuck on something one of the user's specialists knows \
                (see the specialists tool), ask it. The user is shown the whole question and what \
                goes with it, and must approve; the specialist then reads this session read-only \
                for a few minutes, never types into it, and its answer comes back to you as \
                untrusted advice. Never put secrets in the question.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "name": { "type": "string", "description": "The specialist, from the specialists tool." },
                    "question": {
                        "type": "string",
                        "maxLength": ask::MAX_QUESTION,
                        "description": "What you need, self-contained: the problem, what you \
                            tried, and what you want back.",
                    },
                    "include_code": {
                        "type": "array",
                        "items": { "type": "string" },
                        "maxItems": files::MAX_FILES,
                        "description": "Paths of files git tracks to send along (relative to the \
                            working directory). Ignored, untracked, and secret files are refused.",
                    },
                },
                "required": ["name", "question"],
                "additionalProperties": false,
            },
        }),
    ]
}

/// Whether `name` is one of these tools.
pub(crate) fn handles(name: &str) -> bool {
    matches!(name, "specialists" | "ask_specialist")
}

/// Run `specialists` or `ask_specialist`; the tool result.
pub(crate) async fn call(
    name: &str,
    route: &Route,
    peer: &Peer,
    context: impl FnOnce() -> Context,
    arguments: Value,
) -> Value {
    let reply = match name {
        "specialists" => directory::path()
            .and_then(|path| directory::load_from(&path))
            .map(|known| {
                format!(
                    "{}\nAsk one with ask_specialist; the user approves what is sent.",
                    known.describe()
                )
            })
            .map_err(|error| format!("{error:#}")),
        _ => match serde_json::from_value(arguments) {
            Ok(args) => ask::ask(route, peer, context(), args).await,
            Err(error) => Err(format!("bad arguments: {error}")),
        },
    };
    let (text, is_error) = match reply {
        Ok(text) => (text, false),
        Err(text) => (text, true),
    };
    json!({ "content": [{ "type": "text", "text": text }], "isError": is_error })
}
