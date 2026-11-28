//! A Sheprd chat as a share source: its live transcript, read over the
//! chat's own socket, and guest prompts delivered through it.
//!
//! `tma mcp` runs as the chat agent's child, so it inherits
//! `SHEPRD_CHAT_ENDPOINT`, the id of the chat it serves.

use std::{
    collections::HashMap,
    os::unix::net::UnixStream,
    sync::{Arc, Mutex, MutexGuard},
    time::Duration,
};

use anyhow::{Context, bail};
use sheprd_chat_protocol::{
    AGENT_CHAT_ENV, ClientKind, ClientMessage, Command, CommandId, EndpointId, EntryKind, REVISION,
    Rejection, ServerMessage, Status, ToolStatus, Transcript, VERSION, endpoint_address,
    read_frame, write_frame,
};
use tokio::sync::{oneshot, watch};

use crate::{
    conversation::{self, Item},
    sink::frame_guest_prompt,
};

/// How long a prompt waits for the chat's acknowledgement.
const ACK_TIMEOUT: Duration = Duration::from_secs(30);

type Waiting = Arc<Mutex<HashMap<CommandId, oneshot::Sender<Option<Rejection>>>>>;

/// A connection to the chat this process serves.
#[derive(Clone)]
pub(crate) struct SheprdChat {
    writer: Arc<Mutex<UnixStream>>,
    waiting: Waiting,
}

/// What connecting returns: the chat, its agent's name, and its
/// conversation as text, updated as it changes.
pub(crate) struct Connected {
    pub(crate) chat: SheprdChat,
    pub(crate) agent: String,
    pub(crate) conversation: watch::Receiver<String>,
}

/// The chat this process runs under, if any.
pub(crate) fn endpoint() -> Option<EndpointId> {
    std::env::var(AGENT_CHAT_ENV).ok()?.parse().ok()
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

impl SheprdChat {
    pub(crate) fn connect(id: &EndpointId) -> anyhow::Result<Connected> {
        let path = endpoint_address(id).context("no directory for Sheprd chat sockets")?;
        let mut stream = UnixStream::connect(&path)
            .with_context(|| format!("could not reach the Sheprd chat at {}", path.display()))?;
        let hello = ClientMessage::Hello {
            client: ClientKind::Cli,
            revision: REVISION,
            since: None,
            version: VERSION,
        };
        write_frame(&mut stream, &hello)?;
        let mut reader = stream.try_clone()?;
        let agent = match read_frame::<_, ServerMessage>(&mut reader)? {
            Some(ServerMessage::Welcome { agent, .. }) => agent,
            Some(ServerMessage::Bye { reason }) => bail!("the chat refused tma: {reason:?}"),
            other => bail!("unexpected first message from the chat: {other:?}"),
        };
        let (updates, conversation) = watch::channel(String::new());
        let waiting: Waiting = Arc::default();
        let reader_waiting = Arc::clone(&waiting);
        std::thread::spawn(move || follow(reader, &updates, &reader_waiting));
        Ok(Connected {
            chat: Self {
                writer: Arc::new(Mutex::new(stream)),
                waiting,
            },
            agent,
            conversation,
        })
    }

    /// Send `text` to the chat as a prompt, queued behind a running turn.
    pub(crate) async fn prompt(&self, text: &str) -> anyhow::Result<()> {
        let id = CommandId::random();
        let (tx, rx) = oneshot::channel();
        lock(&self.waiting).insert(id, tx);
        let message = ClientMessage::Command {
            command: Command::Prompt {
                text: frame_guest_prompt(text),
                attachments: Vec::new(),
                origin: None,
            },
            id,
        };
        let writer = Arc::clone(&self.writer);
        tokio::task::spawn_blocking(move || write_frame(&mut *lock(&writer), &message)).await??;
        match tokio::time::timeout(ACK_TIMEOUT, rx).await {
            Ok(Ok(None)) => Ok(()),
            Ok(Ok(Some(rejection))) => bail!("the chat refused the prompt: {rejection:?}"),
            Ok(Err(_)) => bail!("the chat closed"),
            Err(_) => bail!("the chat did not acknowledge the prompt"),
        }
    }
}

/// Keep the transcript current and publish it as text until the chat closes.
fn follow(mut reader: UnixStream, updates: &watch::Sender<String>, waiting: &Waiting) {
    let mut transcript: Option<Transcript> = None;
    while let Ok(Some(message)) = read_frame::<_, ServerMessage>(&mut reader) {
        match message {
            ServerMessage::Snapshot {
                transcript: snapshot,
                ..
            } => transcript = Some(*snapshot),
            ServerMessage::Change { change, .. } => {
                let applied = transcript.as_mut().map(|t| t.apply(&change));
                if matches!(applied, Some(Err(_))) {
                    break;
                }
            },
            ServerMessage::Ack { id, rejected } => {
                if let Some(waiter) = lock(waiting).remove(&id) {
                    let _ = waiter.send(rejected);
                }
                continue;
            },
            ServerMessage::Bye { .. } => break,
            _ => continue,
        }
        if let Some(transcript) = &transcript {
            let text = render(transcript);
            updates.send_if_modified(|current| {
                let changed = *current != text;
                if changed {
                    *current = text;
                }
                changed
            });
        }
    }
    lock(waiting).clear();
}

/// The conversation as plain text for guests: what was asked, answered,
/// and done, without the agent's private reasoning.
pub(crate) fn render(transcript: &Transcript) -> String {
    let skip = transcript
        .entries
        .len()
        .saturating_sub(conversation::MAX_ITEMS);
    let items: Vec<Item> = transcript.entries[skip..]
        .iter()
        .filter_map(|entry| match &entry.kind {
            EntryKind::User { text, .. } => Some(Item::Person(text.clone())),
            EntryKind::Agent { text } => Some(Item::Agent(text.clone())),
            EntryKind::Tool(tool) => Some(Item::Tool {
                id: None,
                status: match tool.status {
                    ToolStatus::Pending => conversation::ToolStatus::Pending,
                    ToolStatus::InProgress => conversation::ToolStatus::Running,
                    ToolStatus::Completed => conversation::ToolStatus::Done,
                    ToolStatus::Failed => conversation::ToolStatus::Failed,
                },
                title: tool.title.clone(),
            }),
            EntryKind::Notice { text, .. } => Some(Item::Notice(text.clone())),
            _ => None,
        })
        .collect();
    let status = match &transcript.status {
        Status::Starting => conversation::Status::Starting,
        Status::Idle => conversation::Status::Idle,
        Status::Working => conversation::Status::Working,
        Status::Failed { .. } => conversation::Status::Failed,
        Status::Exited { .. } => conversation::Status::Exited,
    };
    conversation::render(&transcript.agent, items.iter(), Some(status))
}

#[cfg(test)]
mod tests {
    use sheprd_chat_protocol::{Entry, EntryId};

    use super::*;

    #[test]
    fn renders_prompts_answers_and_tools_but_not_thoughts() -> Result<(), serde_json::Error> {
        let mut transcript: Transcript = serde_json::from_value(serde_json::json!({
            "agent": "Claude",
        }))?;
        let entry = |id, kind| Entry {
            id: EntryId(id),
            kind,
        };
        transcript.entries = vec![
            entry(
                1,
                EntryKind::User {
                    text: "fix the test, café".into(),
                    files: 0,
                    note: None,
                },
            ),
            entry(
                2,
                EntryKind::Thought {
                    text: "secret reasoning".into(),
                },
            ),
            entry(
                3,
                EntryKind::Agent {
                    text: "Done.\x1b[2J".into(),
                },
            ),
        ];
        let text = render(&transcript);
        assert!(text.contains("### Person\nfix the test, café"), "{text}");
        assert!(text.contains("### Claude\nDone.[2J\n"), "{text}");
        assert!(!text.contains("secret reasoning"), "{text}");
        Ok(())
    }
}
