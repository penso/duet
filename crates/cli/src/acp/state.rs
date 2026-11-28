//! What the proxy knows about the ACP connection it sits in: which
//! session is shared, whose prompt turns are running, and the shared
//! session's conversation as guests read it.
//!
//! Everything here is pure: the proxy feeds it every JSON-RPC message it
//! passes along, in order, and reads back what it needs.

use std::collections::{HashMap, HashSet, VecDeque};

use agent_client_protocol::v1::schema::{
    AGENT_METHOD_NAMES, CLIENT_METHOD_NAMES, ContentBlock, LoadSessionRequest, NewSessionResponse,
    PromptRequest, SessionNotification, SessionUpdate, ToolCallStatus,
};
use serde_json::Value;

use crate::conversation::{self, Conversation, Item, ToolStatus};

/// Sessions whose conversations are kept; the oldest is dropped first.
const MAX_SESSIONS: usize = 16;

/// A JSON-RPC id as a map key: its JSON text, so `1` and `"1"` differ.
pub(crate) fn id_key(id: &Value) -> String {
    id.to_string()
}

/// The shape of one JSON-RPC message.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Message<'a> {
    Request {
        id: &'a Value,
        method: &'a str,
        params: &'a Value,
    },
    Notification {
        method: &'a str,
        params: &'a Value,
    },
    Response {
        id: &'a Value,
    },
    Other,
}

pub(crate) fn classify(value: &Value) -> Message<'_> {
    static NULL: Value = Value::Null;
    let params = value.get("params").unwrap_or(&NULL);
    match (value.get("id"), value.get("method").and_then(Value::as_str)) {
        (Some(id), Some(method)) => Message::Request { id, method, params },
        (None, Some(method)) => Message::Notification { method, params },
        (Some(id), None) if value.get("result").is_some() || value.get("error").is_some() => {
            Message::Response { id }
        },
        _ => Message::Other,
    }
}

/// The person's words in a prompt, as a reader sees them. A client may
/// add context of its own as a tagged text block beside them (Sheprd's
/// `<sheprd ...>...</sheprd>` note): that is not the person's, and is left
/// out.
pub(crate) fn prompt_text(blocks: &[ContentBlock]) -> String {
    let context = |block: &ContentBlock| match block {
        ContentBlock::Text(text) => {
            let text = text.text.trim();
            text.starts_with('<') && text.ends_with('>')
        },
        _ => false,
    };
    blocks
        .iter()
        .filter(|block| blocks.len() == 1 || !context(block))
        .map(block_text)
        .collect::<Vec<_>>()
        .join("\n")
}

fn block_text(block: &ContentBlock) -> String {
    match block {
        ContentBlock::Text(text) => text.text.clone(),
        ContentBlock::ResourceLink(link) => format!("[{}]", link.name),
        ContentBlock::Image(_) => "[image]".into(),
        ContentBlock::Audio(_) => "[audio]".into(),
        ContentBlock::Resource(_) => "[attached file]".into(),
        _ => "[content]".into(),
    }
}

#[derive(Default)]
pub(crate) struct State {
    agent: String,
    /// The session guests see: the one the client used last.
    shared: Option<String>,
    conversations: HashMap<String, Conversation>,
    /// Sessions in the order they were last used, oldest first.
    order: VecDeque<String>,
    /// `session/new` requests waiting for their session id.
    new_sessions: HashSet<String>,
    /// `session/load` requests waiting for their answer: the session of each.
    loads: HashMap<String, String>,
    /// Sessions the agent sent its command list for.
    listed: HashSet<String>,
    /// Prompt turns running, by request id key: the session of each.
    turns: HashMap<String, String>,
}

impl State {
    pub(crate) fn new(agent: &str) -> Self {
        Self {
            agent: agent.to_owned(),
            ..Self::default()
        }
    }

    pub(crate) fn shared(&self) -> Option<&str> {
        self.shared.as_deref()
    }

    /// Whether a prompt turn runs in the shared session.
    pub(crate) fn busy(&self) -> bool {
        let Some(shared) = &self.shared else {
            return false;
        };
        self.turns.values().any(|session| session == shared)
    }

    /// A message the client sent the agent.
    pub(crate) fn client_sent(&mut self, value: &Value) {
        let Message::Request { id, method, params } = classify(value) else {
            return;
        };
        if method == AGENT_METHOD_NAMES.session_new {
            self.new_sessions.insert(id_key(id));
        } else if method == AGENT_METHOD_NAMES.session_load {
            if let Ok(load) = serde_json::from_value::<LoadSessionRequest>(params.clone()) {
                // The agent replays the session as updates: start afresh.
                let session = load.session_id.0.to_string();
                self.conversations.remove(&session);
                self.share(&session);
                self.loads.insert(id_key(id), session);
            }
        } else if method == AGENT_METHOD_NAMES.session_prompt
            && let Ok(prompt) = serde_json::from_value::<PromptRequest>(params.clone())
        {
            let session = prompt.session_id.0.to_string();
            self.share(&session);
            self.conversation(&session)
                .push(Item::Person(prompt_text(&prompt.prompt)));
            self.turns.insert(id_key(id), session);
        }
    }

    /// A message the agent sent the client. Returns a session it just
    /// opened, new or loaded, when the agent has sent no command list for
    /// it: the client then offers no commands, `/tma` included, unless
    /// tma sends a list of its own.
    pub(crate) fn agent_sent(&mut self, value: &Value) -> Option<String> {
        match classify(value) {
            Message::Response { id } => {
                let key = id_key(id);
                self.turns.remove(&key);
                let loaded = self.loads.remove(&key);
                let result = value.get("result")?;
                let opened = if self.new_sessions.remove(&key) {
                    let new = serde_json::from_value::<NewSessionResponse>(result.clone()).ok()?;
                    let session = new.session_id.0.to_string();
                    self.share(&session);
                    session
                } else {
                    loaded?
                };
                (!self.listed.contains(&opened)).then_some(opened)
            },
            Message::Notification { method, params }
                if method == CLIENT_METHOD_NAMES.session_update =>
            {
                if let Ok(note) = serde_json::from_value::<SessionNotification>(params.clone()) {
                    self.update(&note);
                }
                None
            },
            _ => None,
        }
    }

    /// A guest prompt tma sends the agent, as request `id`.
    pub(crate) fn guest_turn(&mut self, id: &Value, name: &str, text: &str) {
        let Some(session) = self.shared.clone() else {
            return;
        };
        self.conversation(&session).push(Item::Guest {
            name: name.to_owned(),
            text: text.to_owned(),
        });
        self.turns.insert(id_key(id), session);
    }

    /// The end of a turn tma started, whether or not the agent answered.
    pub(crate) fn end_turn(&mut self, id: &Value) {
        self.turns.remove(&id_key(id));
    }

    /// The shared session's conversation as guests read it.
    pub(crate) fn render(&self) -> String {
        let status = if self.busy() {
            conversation::Status::Working
        } else {
            conversation::Status::Idle
        };
        match self.shared.as_ref().and_then(|s| self.conversations.get(s)) {
            Some(conversation) => {
                conversation::render(&self.agent, conversation.items.iter(), Some(status))
            },
            None => conversation::render(&self.agent, std::iter::empty(), None),
        }
    }

    fn share(&mut self, session: &str) {
        self.shared = Some(session.to_owned());
        self.order.retain(|s| s != session);
        self.order.push_back(session.to_owned());
        while self.order.len() > MAX_SESSIONS {
            if let Some(old) = self.order.pop_front() {
                self.conversations.remove(&old);
                self.listed.remove(&old);
            }
        }
    }

    fn conversation(&mut self, session: &str) -> &mut Conversation {
        if !self.order.iter().any(|s| s == session) {
            self.share(session);
        }
        self.conversations
            .entry(session.to_owned())
            .or_insert_with(|| Conversation::new(&self.agent))
    }

    fn update(&mut self, note: &SessionNotification) {
        let session = note.session_id.0.to_string();
        // A session the client never used here (another window of the
        // same agent) is not followed.
        if !self.order.iter().any(|s| *s == session) {
            return;
        }
        // During a turn the person's words come from the prompt itself;
        // the agent echoes them only when it replays a loaded session.
        let in_turn = self.turns.values().any(|s| *s == session);
        if matches!(note.update, SessionUpdate::AvailableCommandsUpdate(_)) {
            self.listed.insert(session.clone());
        }
        let conversation = self.conversation(&session);
        match &note.update {
            SessionUpdate::UserMessageChunk(chunk) if !in_turn => {
                append(conversation, Kind::Person, &block_text(&chunk.content));
            },
            SessionUpdate::AgentMessageChunk(chunk) => {
                append(conversation, Kind::Agent, &block_text(&chunk.content));
            },
            SessionUpdate::ToolCall(call) => conversation.push(Item::Tool {
                id: Some(call.tool_call_id.0.to_string()),
                status: status(call.status),
                title: call.title.clone(),
            }),
            SessionUpdate::ToolCallUpdate(update) => {
                let id = update.tool_call_id.0.to_string();
                let found = conversation
                    .items
                    .iter_mut()
                    .rev()
                    .find_map(|item| match item {
                        Item::Tool {
                            id: Some(tool),
                            status,
                            title,
                        } if *tool == id => Some((status, title)),
                        _ => None,
                    });
                if let Some((current, title)) = found {
                    if let Some(new) = update.fields.status {
                        *current = status(new);
                    }
                    if let Some(new) = &update.fields.title {
                        title.clone_from(new);
                    }
                }
            },
            // Thoughts stay private, like every other source's.
            _ => {},
        }
    }
}

#[derive(Clone, Copy)]
enum Kind {
    Person,
    Agent,
}

/// Streamed chunks join the entry they continue.
fn append(conversation: &mut Conversation, kind: Kind, text: &str) {
    match (conversation.items.back_mut(), kind) {
        (Some(Item::Agent(last)), Kind::Agent) | (Some(Item::Person(last)), Kind::Person) => {
            last.push_str(text);
        },
        (_, Kind::Agent) => conversation.push(Item::Agent(text.to_owned())),
        (_, Kind::Person) => conversation.push(Item::Person(text.to_owned())),
    }
}

fn status(status: ToolCallStatus) -> ToolStatus {
    match status {
        ToolCallStatus::InProgress => ToolStatus::Running,
        ToolCallStatus::Completed => ToolStatus::Done,
        ToolCallStatus::Failed => ToolStatus::Failed,
        _ => ToolStatus::Pending,
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn update(session: &str, update: Value) -> Value {
        json!({ "jsonrpc": "2.0", "method": "session/update",
                "params": { "sessionId": session, "update": update } })
    }

    fn chunk(kind: &str, text: &str) -> Value {
        json!({ "sessionUpdate": kind, "content": { "type": "text", "text": text } })
    }

    fn started() -> State {
        let mut state = State::new("opencode");
        state.client_sent(&json!({ "jsonrpc": "2.0", "id": 1, "method": "session/new",
                                   "params": { "cwd": "/w", "mcpServers": [] } }));
        state.agent_sent(&json!({ "jsonrpc": "2.0", "id": 1, "result": { "sessionId": "s1" } }));
        state
    }

    #[test]
    fn a_clients_own_context_is_not_the_persons_words() -> Result<(), serde_json::Error> {
        let blocks: Vec<ContentBlock> = serde_json::from_value(json!([
            { "type": "text", "text": "<sheprd paths=\"here\">\nprivate context\n</sheprd>" },
            { "type": "text", "text": "look at " },
            { "type": "resource_link", "name": "main.rs", "uri": "file:///w/main.rs" },
        ]))?;
        assert_eq!(prompt_text(&blocks), "look at \n[main.rs]");
        let alone: Vec<ContentBlock> =
            serde_json::from_value(json!([{ "type": "text", "text": "<b>" }]))?;
        assert_eq!(prompt_text(&alone), "<b>");
        Ok(())
    }

    #[test]
    fn messages_are_told_apart() {
        let request = json!({ "jsonrpc": "2.0", "id": 3, "method": "x", "params": {} });
        assert!(matches!(
            classify(&request),
            Message::Request { method: "x", .. }
        ));
        let note = json!({ "jsonrpc": "2.0", "method": "x" });
        assert!(matches!(classify(&note), Message::Notification { .. }));
        let error = json!({ "jsonrpc": "2.0", "id": "a", "error": { "code": 1 } });
        assert!(matches!(classify(&error), Message::Response { .. }));
        assert_eq!(classify(&json!({ "id": 1 })), Message::Other);
        assert_ne!(id_key(&json!(1)), id_key(&json!("1")));
    }

    #[test]
    fn a_turn_renders_prompt_answer_and_tools_but_not_thoughts() {
        let mut state = started();
        assert_eq!(state.shared(), Some("s1"));
        state.client_sent(&json!({ "jsonrpc": "2.0", "id": 2, "method": "session/prompt",
            "params": { "sessionId": "s1", "prompt": [{ "type": "text", "text": "fix the test" }] } }));
        assert!(state.busy());
        state.agent_sent(&update("s1", chunk("user_message_chunk", "fix the test")));
        state.agent_sent(&update("s1", chunk("agent_thought_chunk", "secret plan")));
        state.agent_sent(&update("s1", chunk("agent_message_chunk", "On ")));
        state.agent_sent(&update("s1", chunk("agent_message_chunk", "it.")));
        state.agent_sent(&update(
            "s1",
            json!({ "sessionUpdate": "tool_call",
            "toolCallId": "t1", "title": "Run tests", "status": "in_progress" }),
        ));
        state.agent_sent(&update(
            "s1",
            json!({ "sessionUpdate": "tool_call_update",
            "toolCallId": "t1", "status": "failed", "title": "Run cargo test" }),
        ));
        assert!(state.render().contains("(agent is working)"));
        state.agent_sent(
            &json!({ "jsonrpc": "2.0", "id": 2, "result": { "stopReason": "end_turn" } }),
        );
        let text = state.render();
        assert_eq!(text.matches("fix the test").count(), 1, "{text}");
        assert!(text.contains("### Person\nfix the test\n"), "{text}");
        assert!(text.contains("### opencode\nOn it.\n"), "{text}");
        assert!(text.contains("- [failed] Run cargo test\n"), "{text}");
        assert!(!text.contains("secret plan"), "{text}");
        assert!(
            text.ends_with("(agent is idle, waiting for a prompt)\n"),
            "{text}"
        );
    }

    #[test]
    fn a_loaded_session_is_replayed_and_others_are_ignored() {
        let mut state = started();
        state.client_sent(
            &json!({ "jsonrpc": "2.0", "id": 5, "method": "session/load",
            "params": { "sessionId": "old", "cwd": "/w", "mcpServers": [] } }),
        );
        assert_eq!(state.shared(), Some("old"));
        state.agent_sent(&update(
            "old",
            chunk("user_message_chunk", "earlier question"),
        ));
        state.agent_sent(&update(
            "old",
            chunk("agent_message_chunk", "earlier answer"),
        ));
        state.agent_sent(&update(
            "stranger",
            chunk("agent_message_chunk", "not ours"),
        ));
        let text = state.render();
        assert!(text.contains("### Person\nearlier question\n"), "{text}");
        assert!(text.contains("earlier answer"), "{text}");
        assert!(!text.contains("not ours"), "{text}");
    }

    #[test]
    fn guest_turns_are_named_and_end() {
        let mut state = started();
        let id = json!("tma-1");
        state.guest_turn(&id, "via tma", "add a test");
        assert!(state.busy());
        assert!(state.render().contains("### Guest via tma\nadd a test\n"));
        state.end_turn(&id);
        assert!(!state.busy());
    }

    #[test]
    fn only_so_many_sessions_are_kept() {
        let mut state = State::new("a");
        for n in 0..MAX_SESSIONS + 3 {
            state.client_sent(
                &json!({ "jsonrpc": "2.0", "id": n, "method": "session/prompt",
                "params": { "sessionId": format!("s{n}"), "prompt": [] } }),
            );
        }
        assert_eq!(state.order.len(), MAX_SESSIONS);
        assert!(state.conversations.len() <= MAX_SESSIONS);
    }
}
