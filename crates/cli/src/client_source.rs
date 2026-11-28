//! A harness that shares its own conversation over the MCP connection, for
//! harnesses tma cannot read from outside: the pi extension
//! (`assets/pi/tma.ts`) runs `tma mcp` as its child and is its MCP client.
//!
//! The client declares `experimental["tma/source"]` in `initialize`. It
//! then sends its conversation as `notifications/tma/conversation`, a
//! whole snapshot each time (`{ items, status }`), which tma renders like
//! every other conversation source (`conversation`), and it takes approved
//! guest prompts as `tma/prompt` requests, answering `{ "delivered": true }`
//! once the harness has queued the prompt. The client is the host's own
//! harness, but its snapshots are still bounded and cleaned here.
//!
//! This is a delivery path only: guest prompts reach it after the person
//! saw or approved them on a surface (see `surface`).

use std::time::Duration;

use serde::Deserialize;
use serde_json::{Value, json};
use tokio::sync::watch;

use crate::{
    conversation::{self, Conversation, Item, Rendered, Status, ToolStatus},
    mcp_peer::Peer,
    sink::frame_guest_prompt,
};

/// The client capability that says it feeds tma its conversation.
pub(crate) const CAPABILITY: &str = "tma/source";

/// The notification that carries a conversation snapshot.
pub(crate) const CONVERSATION: &str = "notifications/tma/conversation";

/// The request that hands the client an approved guest prompt.
const PROMPT: &str = "tma/prompt";

/// How long the client has to take a prompt.
const PROMPT_TIMEOUT: Duration = Duration::from_secs(10);

/// One conversation entry as the client sends it.
#[derive(Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum WireItem {
    Person {
        text: String,
    },
    Guest {
        name: String,
        text: String,
    },
    Agent {
        text: String,
    },
    Tool {
        #[serde(default)]
        id: Option<String>,
        status: WireToolStatus,
        title: String,
    },
    Notice {
        text: String,
    },
}

#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
enum WireToolStatus {
    Pending,
    Running,
    Done,
    Failed,
}

#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
enum WireStatus {
    Starting,
    Idle,
    Working,
    Failed,
    Exited,
}

impl From<WireItem> for Item {
    fn from(item: WireItem) -> Self {
        match item {
            WireItem::Person { text } => Self::Person(text),
            WireItem::Guest { name, text } => Self::Guest { name, text },
            WireItem::Agent { text } => Self::Agent(text),
            WireItem::Tool { id, status, title } => Self::Tool {
                id,
                status: match status {
                    WireToolStatus::Pending => ToolStatus::Pending,
                    WireToolStatus::Running => ToolStatus::Running,
                    WireToolStatus::Done => ToolStatus::Done,
                    WireToolStatus::Failed => ToolStatus::Failed,
                },
                title,
            },
            WireItem::Notice { text } => Self::Notice(text),
        }
    }
}

impl From<WireStatus> for Status {
    fn from(status: WireStatus) -> Self {
        match status {
            WireStatus::Starting => Self::Starting,
            WireStatus::Idle => Self::Idle,
            WireStatus::Working => Self::Working,
            WireStatus::Failed => Self::Failed,
            WireStatus::Exited => Self::Exited,
        }
    }
}

/// The conversation the client sent last, rendered.
pub(crate) struct Feed {
    updates: watch::Sender<Rendered>,
}

impl Default for Feed {
    fn default() -> Self {
        Self {
            updates: watch::channel(Rendered::default()).0,
        }
    }
}

impl Feed {
    /// Take a snapshot from the client. Entries tma does not know are
    /// skipped; only the newest `conversation::MAX_ITEMS` are read.
    pub(crate) fn apply(&self, agent: &str, params: &Value) {
        let mut conversation = Conversation::new(agent);
        let items = params["items"]
            .as_array()
            .map(Vec::as_slice)
            .unwrap_or_default();
        let newest = items.len().saturating_sub(conversation::MAX_ITEMS);
        for item in &items[newest..] {
            if let Ok(item) = WireItem::deserialize(item) {
                conversation.push(item.into());
            }
        }
        conversation.status = WireStatus::deserialize(&params["status"])
            .ok()
            .map(Into::into);
        let text = conversation.rendered();
        self.updates.send_if_modified(|current| {
            let changed = *current != text;
            if changed {
                *current = text;
            }
            changed
        });
    }

    /// The share side of this feed: its conversation and its prompt sink.
    pub(crate) fn connect(&self, peer: Peer, label: String) -> Connected {
        Connected {
            label,
            conversation: self.updates.subscribe(),
            prompts: ClientPrompts(peer),
        }
    }
}

/// A client feeding tma its conversation, ready to share.
#[derive(Clone)]
pub(crate) struct Connected {
    pub(crate) label: String,
    pub(crate) conversation: watch::Receiver<Rendered>,
    pub(crate) prompts: ClientPrompts,
}

/// Approved guest prompts, handed to the client to queue in its session.
#[derive(Clone)]
pub(crate) struct ClientPrompts(Peer);

impl ClientPrompts {
    pub(crate) async fn prompt(&self, text: &str) -> anyhow::Result<()> {
        let params = json!({ "text": frame_guest_prompt(text) });
        let reply = self.0.request(PROMPT, params, PROMPT_TIMEOUT).await?;
        if reply["delivered"] != true {
            anyhow::bail!("the harness did not take the prompt");
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mcp_peer::tests::pair;

    #[test]
    fn snapshots_render_like_every_conversation() {
        let feed = Feed::default();
        let rendered = feed.updates.subscribe();
        let params = json!({
            "status": "working",
            "items": [
                { "type": "person", "text": "fix the test" },
                { "type": "agent", "text": "Looking.\u{1b}[2J" },
                { "type": "tool", "id": "t1", "status": "failed", "title": "bash: cargo test" },
                { "type": "guest", "name": "via tma", "text": "try again" },
                { "type": "reasoning", "text": "private" },
                { "type": "notice", "text": "compacted" },
                "not an object",
            ],
        });
        feed.apply("pi", &params);
        let text = rendered.borrow().text.clone();
        assert_eq!(rendered.borrow().idle(), Some(false));
        assert_eq!(
            text,
            "### Person\nfix the test\n\n### pi\nLooking.[2J\n\n- [failed] bash: cargo test\n\
             ### Guest via tma\ntry again\n\n> compacted\n\n(agent is working)\n"
        );
        assert!(!text.contains("private"));
    }

    #[test]
    fn only_the_newest_items_are_read() {
        let feed = Feed::default();
        let rendered = feed.updates.subscribe();
        let items: Vec<Value> = (0..conversation::MAX_ITEMS + 10)
            .map(|i| json!({ "type": "person", "text": format!("prompt {i}") }))
            .collect();
        feed.apply("pi", &json!({ "items": items, "status": "bogus" }));
        let text = rendered.borrow().text.clone();
        assert!(!text.contains("prompt 9\n"), "{text}");
        assert!(text.contains("prompt 10\n"), "{text}");
        assert!(!text.contains("(agent is"), "{text}");
        feed.apply("pi", &json!({ "items": "nope" }));
        assert_eq!(rendered.borrow().text, "");
    }

    #[tokio::test]
    async fn prompts_count_only_once_the_client_took_them() -> anyhow::Result<()> {
        for (result, delivered) in [
            (json!({ "delivered": true }), true),
            (json!({}), false),
            (json!({ "delivered": "yes" }), false),
        ] {
            let (peer, _requests, mut client) = pair();
            let prompts = Feed::default().connect(peer, "pi".into()).prompts;
            let sending = tokio::spawn(async move { prompts.prompt("run the tests").await });
            let request = client.next().await?;
            assert_eq!(request["method"], PROMPT);
            let text = request["params"]["text"].as_str().unwrap_or_default();
            assert!(
                text.starts_with("[A guest of this shared session"),
                "{text}"
            );
            assert!(text.ends_with("run the tests"), "{text}");
            client
                .send(json!({ "jsonrpc": "2.0", "id": request["id"], "result": result }))
                .await?;
            assert_eq!(sending.await?.is_ok(), delivered, "{result}");
        }
        Ok(())
    }
}
