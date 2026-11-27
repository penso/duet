//! Messages between a host and the relay on the `/host` WebSocket.
//!
//! Control messages travel as JSON text frames. Terminal output travels as
//! binary frames carrying the raw bytes the host's PTY produced.

use serde::{Deserialize, Serialize};

use crate::{Input, Mode};

/// Path of the host WebSocket on a relay.
pub const HOST_PATH: &str = "/host";

/// Largest frame either side accepts.
pub const MAX_FRAME_BYTES: usize = 1 << 20;

/// Largest conversation text a host sends; the relay keeps its end.
pub const MAX_CONVERSATION_BYTES: usize = 64 * 1024;

/// What a session shows its guests.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum View {
    /// A terminal screen, from a PTY or a multiplexer pane.
    #[default]
    Screen,
    /// The agent's conversation as text: messages and tool calls. Guests
    /// can only send prompts, never keys.
    Conversation,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TermSize {
    pub cols: u16,
    pub rows: u16,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum HostMessage {
    /// First message: open a session.
    Open {
        mode: Mode,
        ttl_secs: u64,
        size: TermSize,
        /// What is being shared, such as `claude`, shown to guests.
        label: String,
        #[serde(default)]
        view: View,
    },
    Resize {
        size: TermSize,
    },
    /// The whole conversation so far, for [`View::Conversation`] sessions.
    Conversation {
        text: String,
    },
    /// The supervisor changed the guests' mode.
    SetMode {
        mode: Mode,
    },
    /// Answer to [`RelayMessage::Input`] or [`RelayMessage::ModeRequest`].
    Done {
        request_id: u64,
        outcome: Outcome,
    },
}

/// What happened to a guest request. The host decides; the relay relays.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Outcome {
    /// Typed into the session, or the mode was granted.
    Done,
    /// The host's mode forbids it.
    NotAllowed,
    /// The supervisor said no.
    Denied,
    /// No supervisor is watching to approve it.
    NoSupervisor,
    /// The host could not deliver it to the terminal.
    Failed,
    /// Too long for the supervisor to review in full, so refused unseen.
    TooLong,
    /// This session cannot take that kind of input (keys in a conversation).
    Unsupported,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum RelayMessage {
    Opened {
        session_id: String,
        /// Path of the join link, relative to the relay. It embeds the
        /// guest token, so it is a secret: whoever holds it can join.
        join_path: String,
    },
    Error {
        message: String,
    },
    /// A guest wants to type. The host checks its own mode before acting:
    /// it never trusts the relay's opinion about what is allowed.
    Input {
        request_id: u64,
        input: Input,
    },
    /// A guest asks for a higher mode.
    ModeRequest {
        request_id: u64,
        mode: Mode,
    },
    /// A side message from a guest to the supervisor.
    GuestNote {
        text: String,
    },
}

/// Path of a session's join link. `GET` returns instructions for humans
/// and agents; the same path plus [`MCP_SUFFIX`] is the guest MCP endpoint.
#[must_use]
pub fn join_path(session_id: &str, guest_token: &str) -> String {
    format!("/j/{session_id}/{guest_token}")
}

/// Appended to a join link to get its MCP endpoint.
pub const MCP_SUFFIX: &str = "/mcp";

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn host_open_is_tagged_json() -> Result<(), serde_json::Error> {
        let open = HostMessage::Open {
            mode: Mode::Auto,
            ttl_secs: 60,
            size: TermSize { cols: 80, rows: 24 },
            label: "claude".into(),
            view: View::Conversation,
        };
        let json = serde_json::to_string(&open)?;
        assert!(json.contains("\"type\":\"open\""));
        assert!(json.contains("\"mode\":\"auto\""));
        assert_eq!(serde_json::from_str::<HostMessage>(&json)?, open);
        Ok(())
    }
}
