//! A share's room: a chat among everyone in it, the host and every guest,
//! separate from prompts. Room messages are never typed into the host's
//! agent; they are shown to the host's person and read by guests.
//!
//! The relay keeps the room and enforces its limits; the host keeps its own
//! copy and checks every message again, since it trusts no relay.

use serde::{Deserialize, Serialize};

use crate::{guest::Guest, is_invisible};

/// Longest room message, in columns as the host's surfaces show it:
/// printable ASCII is one column, and every other character is shown
/// escaped (`\n`, `\u{e9}`), as the host escapes all guest text. So the
/// host's person sees every message whole in one note: every character a
/// guest can read.
pub const MAX_ROOM_CHARS: usize = 280;

/// Most lines in one room message.
pub const MAX_ROOM_LINES: usize = 8;

/// Messages a room keeps; older ones are dropped.
pub const ROOM_HISTORY: usize = 100;

/// Messages one read returns at most.
pub const ROOM_READ_MAX: usize = 50;

/// Who wrote a room message.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Author {
    /// The host's person or agent.
    Host,
    Guest(Guest),
}

impl Author {
    /// The author with a guest's name cleaned, as shown to anyone.
    #[must_use]
    pub fn cleaned(&self) -> Self {
        match self {
            Self::Host => Self::Host,
            Self::Guest(guest) => Self::Guest(guest.cleaned()),
        }
    }

    /// The guest's id, or `None` for the host.
    #[must_use]
    pub fn guest_id(&self) -> Option<&str> {
        match self {
            Self::Host => None,
            Self::Guest(guest) => Some(&guest.id),
        }
    }
}

/// One message in a room.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RoomMessage {
    /// Counts up from 1 per room; reads ask for messages after an id.
    pub id: u64,
    /// Seconds since the session opened.
    pub secs: u64,
    pub author: Author,
    /// Checked with [`check_text`].
    pub text: String,
}

/// Why a room message was refused.
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
pub enum TextError {
    #[error("the message is empty")]
    Empty,
    #[error(
        "room messages are limited to {MAX_ROOM_CHARS} characters (each one not plain ASCII counts as its escape, such as \\u{{e9}}) and {MAX_ROOM_LINES} lines"
    )]
    TooLong,
    #[error(
        "the message holds control, invisible, or direction-changing characters; send plain text"
    )]
    HiddenText,
}

/// A room message as kept: trimmed, bounded, and free of characters that
/// could hide or reorder text. Line breaks and tabs are the only control
/// characters allowed; `\r\n` becomes `\n`.
pub fn check_text(text: &str) -> Result<String, TextError> {
    let text = text.replace("\r\n", "\n");
    let text = text.trim();
    if text.is_empty() {
        return Err(TextError::Empty);
    }
    if shown_len(text) > MAX_ROOM_CHARS || text.lines().count() > MAX_ROOM_LINES {
        return Err(TextError::TooLong);
    }
    let hidden = |c: char| (c.is_control() && !matches!(c, '\n' | '\t')) || is_invisible(c);
    if text.chars().any(hidden) {
        return Err(TextError::HiddenText);
    }
    Ok(text.to_owned())
}

/// How many columns `text` takes once escaped for the host's surfaces.
#[must_use]
pub fn shown_len(text: &str) -> usize {
    text.chars()
        .map(|c| match c {
            ' '..='~' => 1,
            '\n' | '\r' | '\t' => 2,
            _ => c.escape_unicode().count(),
        })
        .sum()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn room_text_is_plain_and_bounded() {
        assert_eq!(check_text("  hi there \r\nok "), Ok("hi there \nok".into()));
        assert_eq!(check_text(" \n\t "), Err(TextError::Empty));
        assert_eq!(
            check_text(&"a".repeat(MAX_ROOM_CHARS)).map(|t| t.len()),
            Ok(MAX_ROOM_CHARS)
        );
        assert_eq!(
            check_text(&"a".repeat(MAX_ROOM_CHARS + 1)),
            Err(TextError::TooLong)
        );
        assert_eq!(
            check_text(&"a\n".repeat(MAX_ROOM_LINES + 1)),
            Err(TextError::TooLong)
        );
        // Bounded as shown: an escaped character takes its escape's room.
        assert_eq!(shown_len("é\n"), r"\u{e9}\n".len());
        assert_eq!(
            check_text(&"é".repeat(MAX_ROOM_CHARS / 6 + 1)),
            Err(TextError::TooLong)
        );
        for hidden in ["a\u{1b}[2J", "a\rb", "a\u{202e}b", "a\u{200b}b", "a\u{9b}b"] {
            assert_eq!(check_text(hidden), Err(TextError::HiddenText), "{hidden:?}");
        }
        assert_eq!(check_text("tab\tok, é ✓"), Ok("tab\tok, é ✓".into()));
    }

    #[test]
    fn messages_name_their_author_on_the_wire() -> Result<(), serde_json::Error> {
        let guest = RoomMessage {
            id: 2,
            secs: 5,
            author: Author::Guest(Guest {
                id: "g1".into(),
                name: "Alex".into(),
                client: "codex".into(),
                role: crate::guest::Role::Guest,
            }),
            text: "hi".into(),
        };
        let json = serde_json::to_string(&guest)?;
        assert!(
            json.contains(r#""author":{"kind":"guest","id":"g1""#),
            "{json}"
        );
        assert_eq!(serde_json::from_str::<RoomMessage>(&json)?, guest);
        let host = RoomMessage {
            author: Author::Host,
            ..guest
        };
        let json = serde_json::to_string(&host)?;
        assert!(json.contains(r#""author":{"kind":"host"}"#), "{json}");
        assert_eq!(serde_json::from_str::<RoomMessage>(&json)?, host);
        Ok(())
    }
}
