//! Telling the person's keys from the terminal's own replies on stdin.
//!
//! The terminal answers queries the agent writes (cursor position, modes,
//! colours) on the same stdin as the keyboard, and a read can split such a
//! reply anywhere: its tail (`R`, `y`) would then look like a key. A key
//! answers a question only as a read of its own, one byte long, and never
//! right after a read that ended inside an escape sequence.

use std::time::{Duration, Instant};

/// How long an unfinished escape sequence waits for its tail: a terminal
/// sends a reply at once, a person types slower.
const TAIL_WITHIN: Duration = Duration::from_millis(50);

/// Where the last read left an escape sequence.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum Seq {
    #[default]
    None,
    /// `ESC`, then one more byte.
    Esc,
    /// `ESC [` or `ESC O`, up to a final byte.
    Csi,
    /// `ESC ]` or `ESC P`, up to BEL or `ESC \`.
    String,
}

impl Seq {
    fn after(self, bytes: &[u8]) -> Self {
        bytes.iter().fold(self, |seq, &byte| match (seq, byte) {
            (Self::String, 0x07) => Self::None,
            (_, 0x1b) => Self::Esc,
            (Self::Esc, b'[' | b'O') => Self::Csi,
            (Self::Esc, b']' | b'P') => Self::String,
            (Self::Esc, _) | (Self::Csi, 0x40..=0x7e) => Self::None,
            (seq, _) => seq,
        })
    }
}

/// What the reads so far left behind.
#[derive(Debug, Default)]
pub(super) struct Input {
    seq: Seq,
    /// When the read that left `seq` came.
    at: Option<Instant>,
}

impl Input {
    /// Take one read; whether it can be the person's key.
    pub(super) fn read(&mut self, bytes: &[u8], now: Instant) -> bool {
        let tail = self.seq != Seq::None
            && self
                .at
                .is_some_and(|at| now.saturating_duration_since(at) < TAIL_WITHIN);
        let from = if tail { self.seq } else { Seq::None };
        self.seq = from.after(bytes);
        self.at = Some(now);
        !tail && bytes.len() == 1
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_lone_key_is_a_key() {
        let now = Instant::now();
        let mut input = Input::default();
        assert!(input.read(b"y", now));
        assert!(!input.read(b"yes", now), "several bytes: typed or pasted");
        assert!(!input.read(b"\x1b[24;80R", now));
        // Replies split anywhere: their tails are never keys.
        for (head, tail) in [
            (&b"\x1b[24;80"[..], &b"R"[..]),
            (b"\x1b[?1;2$", b"y"),
            (b"\x1b", b"[24;80R"),
            (b"\x1b]11;rgb:0000/0000/0000", b"\x07"),
        ] {
            let mut input = Input::default();
            assert!(!input.read(head, now) || head == b"\x1b");
            assert!(!input.read(tail, now), "{tail:?} after {head:?}");
        }
        // A person's key after a pause is one, whatever came before.
        let mut input = Input::default();
        input.read(b"\x1b[24;80", now);
        assert!(input.read(b"y", now + TAIL_WITHIN));
    }
}
