//! Messages between a host and the relay on the `/host` WebSocket.
//!
//! Control messages travel as JSON text frames. Terminal output travels as
//! binary frames carrying the raw bytes the host's PTY produced.

use serde::{Deserialize, Serialize};

use crate::Mode;

/// Path of the host WebSocket on a relay.
pub const HOST_PATH: &str = "/host";

/// Largest frame either side accepts.
pub const MAX_FRAME_BYTES: usize = 1 << 20;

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
    },
    Resize {
        size: TermSize,
    },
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
        };
        let json = serde_json::to_string(&open)?;
        assert!(json.contains("\"type\":\"open\""));
        assert!(json.contains("\"mode\":\"auto\""));
        assert_eq!(serde_json::from_str::<HostMessage>(&json)?, open);
        Ok(())
    }
}
