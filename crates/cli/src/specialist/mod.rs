//! Ask a specialist: the host's agent, when stuck, asks an expert agent
//! from the person's own directory (`directory`), always with the person's
//! approval (`ask`).
//!
//! - `duet specialist add|list|remove` keeps the directory.
//! - `duet mcp` offers `specialists` and `ask_specialist`.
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

/// `duet specialist …`
#[derive(Debug, Subcommand)]
pub(crate) enum Command {
    /// Add a specialist: `--link <join link>` for a long-lived shared
    /// session, or a command after `--`, started for each question with it
    /// on stdin (`{mcp_config}` in its arguments becomes an MCP config file
    /// for the read-only share; its link is in `DUET_SPECIALIST_LINK`).
    Add {
        name: String,
        /// One line: what it knows, so the agent picks the right one.
        #[arg(long)]
        description: String,
        /// A duet join link to the specialist's shared session; `-` reads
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

/// The tools `duet mcp` adds for specialists.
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

/// The ask running in the background, if any: `ask_specialist` takes
/// minutes, so it runs in its own task and `duet mcp` keeps serving other
/// calls (`share_stop` among them) meanwhile.
#[derive(Default)]
pub(crate) struct Asks {
    running: Option<(Value, tokio::task::JoinHandle<()>)>,
}

impl Asks {
    /// Start `ask_specialist` for request `id`; it replies on its own. One
    /// ask at a time: another is refused while one runs.
    pub(crate) fn start(
        &mut self,
        id: Value,
        route: Route,
        peer: Peer,
        context: Context,
        arguments: Value,
    ) {
        if self
            .running
            .as_ref()
            .is_some_and(|(_, task)| !task.is_finished())
        {
            let peer = peer.clone();
            tokio::spawn(async move {
                let busy = result(Err(
                    "Another ask_specialist is still running: wait for its answer first.".into(),
                ));
                peer.reply(id, Ok(busy)).await;
            });
            return;
        }
        let task = tokio::spawn({
            let id = id.clone();
            async move {
                let reply = match serde_json::from_value(arguments) {
                    Ok(args) => ask::ask(&route, &peer, context, args).await,
                    Err(error) => Err(format!("bad arguments: {error}")),
                };
                peer.reply(id, Ok(result(reply))).await;
            }
        });
        self.running = Some((id, task));
    }

    /// The client gave up on request `id` (`notifications/cancelled`):
    /// end that ask now. Its shares stop and its command is killed as the
    /// task is dropped.
    pub(crate) fn cancel(&mut self, id: &Value) {
        if let Some((running, task)) = &self.running
            && running == id
        {
            task.abort();
            self.running = None;
        }
    }
}

impl Drop for Asks {
    fn drop(&mut self) {
        if let Some((_, task)) = &self.running {
            task.abort();
        }
    }
}

/// Run `specialists`; the tool result. (`ask_specialist` runs through
/// [`Asks`].)
pub(crate) fn list() -> Value {
    result(
        directory::path()
            .and_then(|path| directory::load_from(&path))
            .map(|known| {
                format!(
                    "{}\nAsk one with ask_specialist; the user approves what is sent.",
                    known.describe()
                )
            })
            .map_err(|error| format!("{error:#}")),
    )
}

fn result(reply: Result<String, String>) -> Value {
    let (text, is_error) = match reply {
        Ok(text) => (text, false),
        Err(text) => (text, true),
    };
    json!({ "content": [{ "type": "text", "text": text }], "isError": is_error })
}
