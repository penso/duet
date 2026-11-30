//! What the proxy knows about the ACP connection it sits in: which
//! session is shared, whose prompt turns are running, and the shared
//! session's conversation as guests read it.
//!
//! Everything here is pure: the proxy feeds it every JSON-RPC message it
//! passes along, in order, and reads back what it needs.

use std::{
    collections::{HashMap, HashSet, VecDeque},
    path::{Path, PathBuf},
};

use agent_client_protocol::v1::schema::{
    AGENT_METHOD_NAMES, CLIENT_METHOD_NAMES, ContentBlock, LoadSessionRequest, NewSessionResponse,
    PromptRequest, SessionNotification, SessionUpdate, ToolCallStatus,
};
use serde_json::Value;

use crate::{
    conversation::{self, Conversation, Item, ToolStatus},
    framing,
};

/// Sessions whose conversations are kept; the oldest is dropped first.
const MAX_SESSIONS: usize = 16;

/// The most of one replayed tagged block kept while it is read; past it,
/// the rest is hidden without being kept.
const REPLAY_LIMIT: usize = 64 * 1024;

/// A JSON-RPC id as a map key: its JSON text, so `1` and `"1"` differ.
pub(crate) fn id_key(id: &Value) -> String {
    id.to_string()
}

/// The absolute working directory a `session/new` or `session/load` names.
fn cwd(params: &Value) -> Option<PathBuf> {
    let dir = PathBuf::from(params.get("cwd")?.as_str()?);
    dir.is_absolute().then_some(dir)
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

/// The shared session as it was at one moment. A guest request is bound
/// to the moment it arrived: it may reach that session only while it is
/// still the shared one, never one the person switched to since.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Pin {
    session: String,
    generation: u64,
}

impl Pin {
    pub(crate) fn session(&self) -> &str {
        &self.session
    }
}

#[derive(Default)]
pub(crate) struct State {
    agent: String,
    /// The session guests see: the one the client used last.
    shared: Option<String>,
    /// Counts changes of the shared session.
    generation: u64,
    conversations: HashMap<String, Conversation>,
    /// Sessions in the order they were last used, oldest first.
    order: VecDeque<String>,
    /// `session/new` requests waiting for their session id, with the
    /// working directory each asked for.
    new_sessions: HashMap<String, Option<PathBuf>>,
    /// Each session's working directory, as the client opened it: the
    /// repository guests may read code from (`shared_cwd`).
    cwds: HashMap<String, PathBuf>,
    /// `session/load` requests waiting for their answer: the session of each.
    loads: HashMap<String, String>,
    /// Sessions the agent sent its command list for.
    listed: HashSet<String>,
    /// Sessions replaying a tagged block over several chunks.
    replaying: HashMap<String, Replaying>,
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

    pub(crate) fn agent(&self) -> &str {
        &self.agent
    }

    pub(crate) fn shared(&self) -> Option<&str> {
        self.shared.as_deref()
    }

    pub(crate) fn pin(&self) -> Option<Pin> {
        let session = self.shared.clone()?;
        Some(Pin {
            session,
            generation: self.generation,
        })
    }

    /// The shared session's working directory, as the client opened it:
    /// `None` before a session, or for one opened without an absolute one.
    pub(crate) fn shared_cwd(&self) -> Option<&Path> {
        self.cwds.get(self.shared.as_ref()?).map(PathBuf::as_path)
    }

    /// The pinned session, if it has stayed the shared one since.
    pub(crate) fn pinned<'a>(&self, pin: &'a Pin) -> Option<&'a str> {
        (pin.generation == self.generation && self.shared.as_ref() == Some(&pin.session))
            .then_some(pin.session.as_str())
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
            self.new_sessions.insert(id_key(id), cwd(params));
        } else if method == AGENT_METHOD_NAMES.session_load {
            if let Ok(load) = serde_json::from_value::<LoadSessionRequest>(params.clone()) {
                // The agent replays the session as updates: start afresh.
                let session = load.session_id.0.to_string();
                self.conversations.remove(&session);
                self.share(&session);
                match cwd(params) {
                    Some(dir) => self.cwds.insert(session.clone(), dir),
                    None => self.cwds.remove(&session),
                };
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
    /// it: the client then offers no commands, `/duet` included, unless
    /// duet sends a list of its own.
    pub(crate) fn agent_sent(&mut self, value: &Value) -> Option<String> {
        match classify(value) {
            Message::Response { id } => {
                let key = id_key(id);
                self.turns.remove(&key);
                let loaded = self.loads.remove(&key);
                let result = value.get("result")?;
                let opened = if let Some(dir) = self.new_sessions.remove(&key) {
                    let new = serde_json::from_value::<NewSessionResponse>(result.clone()).ok()?;
                    let session = new.session_id.0.to_string();
                    self.share(&session);
                    if let Some(dir) = dir {
                        self.cwds.insert(session.clone(), dir);
                    }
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

    /// A guest prompt duet sends the agent, as request `id`.
    /// A guest prompt duet sends the agent, as request `id`, framed as the
    /// guest's (`framing::block`).
    pub(crate) fn guest_turn(&mut self, id: &Value, framed: &str) {
        let Some(session) = self.shared.clone() else {
            return;
        };
        self.conversation(&session).push(guest_item(framed));
        self.turns.insert(id_key(id), session);
    }

    /// The end of a turn duet started, whether or not the agent answered.
    pub(crate) fn end_turn(&mut self, id: &Value) {
        self.turns.remove(&id_key(id));
    }

    /// The shared session's conversation as guests read it.
    #[cfg(test)]
    pub(crate) fn render(&self) -> String {
        self.rendered().text
    }

    /// The shared session's conversation, with whether its agent is in a
    /// turn: a turn's end is how reviewers waiting for one wake (#19).
    pub(crate) fn rendered(&self) -> conversation::Rendered {
        let status = if self.busy() {
            conversation::Status::Working
        } else {
            conversation::Status::Idle
        };
        let (text, status) = match self.shared.as_ref().and_then(|s| self.conversations.get(s)) {
            Some(conversation) => (
                conversation::render(&self.agent, conversation.items.iter(), Some(status)),
                Some(status),
            ),
            None => (
                conversation::render(&self.agent, std::iter::empty(), None),
                None,
            ),
        };
        conversation::Rendered { text, status }
    }

    fn share(&mut self, session: &str) {
        if self.shared.as_deref() != Some(session) {
            self.generation += 1;
        }
        self.shared = Some(session.to_owned());
        self.order.retain(|s| s != session);
        self.order.push_back(session.to_owned());
        while self.order.len() > MAX_SESSIONS {
            if let Some(old) = self.order.pop_front() {
                self.conversations.remove(&old);
                self.cwds.remove(&old);
                self.listed.remove(&old);
                self.replaying.remove(&old);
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
        if let SessionUpdate::UserMessageChunk(chunk) = &note.update {
            if !in_turn {
                self.replayed(&session, &block_text(&chunk.content));
            }
            return;
        }
        self.replaying.remove(&session);
        let conversation = self.conversation(&session);
        match &note.update {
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

    /// A prompt the agent replays as it loads a session, block by block.
    /// The live path leaves a client's context out of the person's words
    /// (see [`prompt_text`]); here the blocks come one chunk at a time, so
    /// a chunk opening with a tag is read up to its closing tag, however
    /// many chunks that takes. A guest's framed prompt (`framing::block`)
    /// shows as the guest's; any other tagged block is the client's
    /// context and is hidden (a person's own text that opens with a tag
    /// too: hiding is the safe side).
    fn replayed(&mut self, session: &str, chunk: &str) {
        let block = match self.replaying.remove(session) {
            Some(mut open) => {
                if open.text.len() + chunk.len() <= REPLAY_LIMIT {
                    open.text.push_str(chunk);
                } else {
                    open.whole = false;
                }
                // The closing tag may itself be split over chunks.
                let tail = if open.whole {
                    open.text.as_str()
                } else {
                    chunk
                };
                if !tail.trim_end().ends_with(&open.close) {
                    self.replaying.insert(session.to_owned(), open);
                    return;
                }
                if !open.whole {
                    return;
                }
                open.text
            },
            None => {
                let Some(close) = closing_tag(chunk) else {
                    append(self.conversation(session), Kind::Person, chunk);
                    return;
                };
                if !chunk.trim_end().ends_with(&close) {
                    let open = Replaying {
                        close,
                        text: chunk.chars().take(REPLAY_LIMIT).collect(),
                        whole: chunk.len() <= REPLAY_LIMIT,
                    };
                    self.replaying.insert(session.to_owned(), open);
                    return;
                }
                chunk.to_owned()
            },
        };
        if framing::unblock(block.trim()).is_some() {
            self.conversation(session).push(guest_item(block.trim()));
        }
    }
}

/// A tagged block replayed over several chunks: its closing tag and what
/// came so far, unless it grew past [`REPLAY_LIMIT`].
struct Replaying {
    close: String,
    text: String,
    whole: bool,
}

/// A framed guest prompt as the conversation shows it: named as other
/// relaying paths name guests (`Bob (codex, g2) via duet`), never as the
/// person's words.
fn guest_item(framed: &str) -> Item {
    match framing::unblock(framed) {
        Some((who, text)) => Item::Guest {
            name: format!("{who} via duet"),
            text: text.to_owned(),
        },
        None => Item::Guest {
            name: "via duet".to_owned(),
            text: framed.to_owned(),
        },
    }
}

/// `</tag>` for text that opens with `<tag`.
fn closing_tag(text: &str) -> Option<String> {
    let rest = text.trim_start().strip_prefix('<')?;
    let name: String = rest
        .chars()
        .take_while(|c| c.is_ascii_alphanumeric() || *c == '-' || *c == '_')
        .collect();
    let first = name.chars().next()?;
    first.is_ascii_alphabetic().then(|| format!("</{name}>"))
}

#[derive(Clone, Copy)]
enum Kind {
    Person,
    Agent,
}

/// Streamed chunks join the entry they continue.
fn append(conversation: &mut Conversation, kind: Kind, text: &str) {
    match (conversation.items.back_mut(), kind) {
        (Some(Item::Agent(last)), Kind::Agent)
        | (Some(Item::Person(last) | Item::Guest { text: last, .. }), Kind::Person) => {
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
    fn a_replayed_session_hides_the_clients_context_too() {
        let mut state = started();
        state.client_sent(
            &json!({ "jsonrpc": "2.0", "id": 2, "method": "session/prompt",
            "params": { "sessionId": "s1", "prompt": [
                { "type": "text", "text": "<sheprd>private memory</sheprd>" },
                { "type": "text", "text": "fix it" }] } }),
        );
        state.agent_sent(
            &json!({ "jsonrpc": "2.0", "id": 2, "result": { "stopReason": "end_turn" } }),
        );
        assert!(!state.render().contains("private memory"));
        state.client_sent(
            &json!({ "jsonrpc": "2.0", "id": 5, "method": "session/load",
            "params": { "sessionId": "s1", "cwd": "/w", "mcpServers": [] } }),
        );
        // One block per chunk, and a block over several chunks.
        for text in ["<sheprd>private memory</sheprd>", "fix it", ""] {
            state.agent_sent(&update("s1", chunk("user_message_chunk", text)));
        }
        state.agent_sent(&update("s1", chunk("agent_message_chunk", "Done.")));
        for text in [
            "<sheprd paths=\"x\">\nmore ",
            "private</sheprd>",
            "and test it",
        ] {
            state.agent_sent(&update("s1", chunk("user_message_chunk", text)));
        }
        // A guest's framed prompt is the guest's, not the person's.
        state.agent_sent(&update("s1", chunk("agent_message_chunk", "Ok.")));
        let framed = framing::block("guest Bob (codex, g2)", "add a test");
        let (head, tail) = framed.split_at(framed.len() - 4);
        for text in [head, tail] {
            state.agent_sent(&update("s1", chunk("user_message_chunk", text)));
        }
        let text = state.render();
        assert!(!text.contains("private"), "{text}");
        assert!(text.contains("### Person\nfix it"), "{text}");
        assert!(text.contains("### Person\nand test it"), "{text}");
        assert!(
            text.contains("### Guest Bob (codex, g2) via duet\nadd a test"),
            "{text}"
        );
        assert!(!text.contains("not written by the person"), "{text}");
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
        let id = json!("duet-1");
        state.guest_turn(&id, &framing::block("guest Bob (codex, g2)", "add a test"));
        assert!(state.busy());
        let text = state.render();
        assert!(
            text.contains("### Guest Bob (codex, g2) via duet\nadd a test\n"),
            "{text}"
        );
        assert!(!text.contains("duet-guest-prompt"), "{text}");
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

    /// The shared session's working directory is the one the client
    /// opened it with, new or loaded; a relative one counts as none.
    #[test]
    fn the_shared_session_keeps_its_working_directory() {
        let mut state = State::new("agent");
        assert_eq!(state.shared_cwd(), None);
        state.client_sent(&json!({ "jsonrpc": "2.0", "id": 1, "method": "session/new",
                                   "params": { "cwd": "/repo/b", "mcpServers": [] } }));
        state.agent_sent(&json!({ "jsonrpc": "2.0", "id": 1, "result": { "sessionId": "s1" } }));
        assert_eq!(state.shared_cwd(), Some(Path::new("/repo/b")));
        state.client_sent(
            &json!({ "jsonrpc": "2.0", "id": 2, "method": "session/load",
            "params": { "sessionId": "s2", "cwd": "/repo/c", "mcpServers": [] } }),
        );
        assert_eq!(state.shared_cwd(), Some(Path::new("/repo/c")));
        state.client_sent(
            &json!({ "jsonrpc": "2.0", "id": 3, "method": "session/load",
            "params": { "sessionId": "s3", "cwd": "relative", "mcpServers": [] } }),
        );
        assert_eq!(state.shared_cwd(), None, "a relative directory is none");
    }
}
