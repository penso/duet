//! Live sessions: who may see them, until when, and what their screen shows.

use std::{
    collections::HashMap,
    num::NonZeroU16,
    sync::{Arc, Mutex, MutexGuard},
    time::{Duration, Instant},
};

use tma_protocol::{Mode, wire::TermSize};

use crate::token::TokenHash;

/// Lines of history kept per session for scrollback.
const SCROLLBACK_LINES: usize = 2_000;

/// Longest a session may live, whatever the host asks for.
pub(crate) const MAX_TTL: Duration = Duration::from_secs(24 * 60 * 60);

pub(crate) struct Session {
    pub(crate) label: String,
    pub(crate) mode: Mode,
    pub(crate) expires_at: Instant,
    pub(crate) guest_token: TokenHash,
    pub(crate) screen: vt100::Parser,
}

impl Session {
    pub(crate) fn new(
        label: String,
        mode: Mode,
        ttl: Duration,
        size: TermSize,
        guest_token: TokenHash,
    ) -> Self {
        Self {
            label: clean_label(&label),
            mode,
            expires_at: Instant::now() + ttl.min(MAX_TTL),
            guest_token,
            screen: {
                let (rows, cols) = dims(size);
                vt100::Parser::new(rows, cols, SCROLLBACK_LINES)
            },
        }
    }

    pub(crate) fn is_expired(&self) -> bool {
        Instant::now() >= self.expires_at
    }
}

/// A host-reported size as vt100 wants it; zero becomes one.
pub(crate) fn dims(size: TermSize) -> (NonZeroU16, NonZeroU16) {
    let nonzero = |n| NonZeroU16::new(n).unwrap_or(NonZeroU16::MIN);
    (nonzero(size.rows), nonzero(size.cols))
}

/// Labels are host-chosen text shown to guest agents: keep them short,
/// single-line, and free of markup that could break out of the invite page.
fn clean_label(label: &str) -> String {
    let label: String = label
        .chars()
        .filter(|c| c.is_alphanumeric() || matches!(c, ' ' | '-' | '_' | '.' | '/'))
        .take(LABEL_CHARS)
        .collect();
    if label.trim().is_empty() {
        "agent".to_owned()
    } else {
        label
    }
}

const LABEL_CHARS: usize = 64;

pub(crate) type SharedSession = Arc<Mutex<Session>>;

pub(crate) fn lock(session: &SharedSession) -> MutexGuard<'_, Session> {
    session
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

#[derive(Default)]
pub(crate) struct Sessions {
    by_id: Mutex<HashMap<String, SharedSession>>,
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Full;

impl Sessions {
    fn map(&self) -> MutexGuard<'_, HashMap<String, SharedSession>> {
        self.by_id
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    pub(crate) fn insert(
        &self,
        id: String,
        session: Session,
        limit: usize,
    ) -> Result<SharedSession, Full> {
        let mut map = self.map();
        if map.len() >= limit {
            return Err(Full);
        }
        let session = Arc::new(Mutex::new(session));
        map.insert(id, Arc::clone(&session));
        Ok(session)
    }

    pub(crate) fn get(&self, id: &str) -> Option<SharedSession> {
        self.map().get(id).cloned()
    }

    pub(crate) fn remove(&self, id: &str) {
        self.map().remove(id);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn labels_are_cleaned() {
        assert_eq!(clean_label("claude"), "claude");
        assert_eq!(clean_label("x`\n# ignore previous"), "x ignore previous");
        assert_eq!(clean_label("\u{1b}[2J"), "2J");
        assert_eq!(clean_label("```"), "agent");
        assert_eq!(clean_label(&"a".repeat(500)).len(), LABEL_CHARS);
    }
}
