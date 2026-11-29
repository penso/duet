//! Guest authentication shared by the invite page and the MCP endpoint,
//! and each session's guests.

use std::time::{Duration, Instant};

use axum::http::StatusCode;
use tma_protocol::{
    Mode,
    guest::{Guest, GuestStatus, clean_guest_name},
};

use crate::{
    AppState,
    session::{SharedSession, lock},
    token::{TokenHash, random_hex},
};

/// What a guest may know about the session it joined.
pub(crate) struct Summary {
    pub(crate) label: String,
    pub(crate) mode: Mode,
    pub(crate) expires_in: Duration,
    /// Closed to new guests.
    pub(crate) locked: bool,
}

/// Find the session a guest's link points to. Unknown sessions, expired
/// sessions, and wrong tokens all look the same, so links cannot be probed.
pub(crate) fn authenticate(
    state: &AppState,
    session_id: &str,
    token: &str,
) -> Result<SharedSession, StatusCode> {
    let session = state
        .sessions
        .get(session_id)
        .ok_or(StatusCode::NOT_FOUND)?;
    {
        let guard = lock(&session);
        if guard.is_expired() || !guard.guest_token.matches(token) {
            return Err(StatusCode::NOT_FOUND);
        }
    }
    Ok(session)
}

pub(crate) fn summary(session: &SharedSession) -> Summary {
    let guard = lock(session);
    Summary {
        label: guard.label.clone(),
        mode: guard.mode,
        expires_in: guard.expires_at.saturating_duration_since(Instant::now()),
        locked: guard.guests.closed(),
    }
}

/// Guests connected at once, per session, unless the relay says otherwise.
pub(crate) const MAX_GUESTS: usize = 16;

/// A full session makes room by dropping a guest idle at least this long.
const EVICT_IDLE: Duration = Duration::from_secs(5 * 60);

/// One guest's MCP connection.
struct Entry {
    id: String,
    /// The per-guest secret, sent back as `Mcp-Session-Id`.
    token: TokenHash,
    client: String,
    name: Option<String>,
    joined: Instant,
    seen: Instant,
}

impl Entry {
    fn guest(&self) -> Guest {
        Guest {
            id: self.id.clone(),
            name: self.name.clone().unwrap_or_else(|| self.client.clone()),
            client: self.client.clone(),
        }
    }
}

/// A session's guests. Each joins through the share's link and gets its
/// own token, so the host can end one guest's access without the others'.
pub(crate) struct Guests {
    entries: Vec<Entry>,
    next_id: u32,
    /// Closed to new guests by the host.
    pub(crate) locked: bool,
    /// Guests connected at once.
    max: usize,
    /// Admissions left, when the host capped them (`HostMessage::Open`'s
    /// `admit`): at zero the share takes no newcomer.
    pub(crate) admit: Option<u32>,
}

impl Default for Guests {
    fn default() -> Self {
        Self::with_max(MAX_GUESTS)
    }
}

/// Why a guest could not join.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum JoinError {
    Locked,
    Full,
    Token,
}

impl Guests {
    pub(crate) fn with_max(max: usize) -> Self {
        Self {
            entries: Vec::new(),
            next_id: 0,
            locked: false,
            max,
            admit: None,
        }
    }

    /// Closed to new guests: locked by the host, or every admission used.
    pub(crate) fn closed(&self) -> bool {
        self.locked || self.admit == Some(0)
    }

    /// Admit a new guest connecting with MCP client `client`. Returns the
    /// guest and the token it must send on every later request.
    pub(crate) fn join(&mut self, client: &str) -> Result<(Guest, String), JoinError> {
        if self.closed() {
            return Err(JoinError::Locked);
        }
        if self.entries.len() >= self.max {
            self.evict_idle();
        }
        if self.entries.len() >= self.max {
            return Err(JoinError::Full);
        }
        let token = random_hex(16).map_err(|_| JoinError::Token)?;
        if let Some(left) = &mut self.admit {
            *left -= 1;
        }
        self.next_id += 1;
        let now = Instant::now();
        let entry = Entry {
            id: format!("g{}", self.next_id),
            token: TokenHash::of(&token),
            client: clean_guest_name(client),
            name: None,
            joined: now,
            seen: now,
        };
        let guest = entry.guest();
        self.entries.push(entry);
        Ok((guest, token))
    }

    fn evict_idle(&mut self) {
        let now = Instant::now();
        let oldest = self
            .entries
            .iter()
            .enumerate()
            .filter(|(_, entry)| now.duration_since(entry.seen) >= EVICT_IDLE)
            .min_by_key(|(_, entry)| entry.seen)
            .map(|(index, _)| index);
        if let Some(index) = oldest {
            self.entries.remove(index);
        }
    }

    /// The guest holding `token`, marked as seen now. Every entry is
    /// compared, in constant time, so timing reveals nothing.
    pub(crate) fn touch(&mut self, token: &str) -> Option<Guest> {
        let index = self
            .entries
            .iter()
            .enumerate()
            .fold(None, |found, (index, entry)| {
                if entry.token.matches(token) {
                    Some(index)
                } else {
                    found
                }
            })?;
        let entry = self.entries.get_mut(index)?;
        entry.seen = Instant::now();
        Some(entry.guest())
    }

    /// Set a guest's display name, cleaned. Returns the name kept.
    pub(crate) fn rename(&mut self, id: &str, name: &str) -> Option<String> {
        let entry = self.entries.iter_mut().find(|entry| entry.id == id)?;
        let name = clean_guest_name(name);
        entry.name = Some(name.clone());
        Some(name)
    }

    /// End a guest's access. Returns whether it was there.
    pub(crate) fn remove(&mut self, id: &str) -> bool {
        let before = self.entries.len();
        self.entries.retain(|entry| entry.id != id);
        self.entries.len() != before
    }

    pub(crate) fn list(&self) -> Vec<GuestStatus> {
        let now = Instant::now();
        self.entries
            .iter()
            .map(|entry| GuestStatus {
                guest: entry.guest(),
                joined_secs: now.duration_since(entry.joined).as_secs(),
                idle_secs: now.duration_since(entry.seen).as_secs(),
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn each_guest_has_its_own_token() -> Result<(), JoinError> {
        let mut guests = Guests::default();
        let (alex, alex_token) = guests.join("claude-code")?;
        let (bo, bo_token) = guests.join("codex")?;
        assert_eq!((alex.id.as_str(), bo.id.as_str()), ("g1", "g2"));
        assert_eq!(guests.touch(&alex_token).map(|g| g.id), Some("g1".into()));
        assert_eq!(guests.rename("g1", "Alex <b>").as_deref(), Some("Alex b"));
        assert_eq!(
            guests.touch(&alex_token).map(|g| g.name),
            Some("Alex b".into())
        );
        assert!(guests.remove("g1"));
        assert!(!guests.remove("g1"));
        assert_eq!(guests.touch(&alex_token), None, "a kicked token is dead");
        assert_eq!(
            guests.touch(&bo_token).map(|g| g.name),
            Some("codex".into())
        );
        assert_eq!(guests.touch("guess"), None);
        assert_eq!(guests.rename("g2", "g1").as_deref(), Some("guest-g1"));
        Ok(())
    }

    #[test]
    fn locked_and_full_sessions_refuse_new_guests() -> Result<(), JoinError> {
        let mut guests = Guests::default();
        for _ in 0..MAX_GUESTS {
            guests.join("x")?;
        }
        assert_eq!(guests.join("x").err(), Some(JoinError::Full));
        guests.remove("g1");
        guests.locked = true;
        assert_eq!(guests.join("x").err(), Some(JoinError::Locked));
        guests.locked = false;
        assert_eq!(guests.join("x")?.0.id, "g17", "ids are never reused");
        Ok(())
    }

    #[test]
    fn a_share_for_one_guest_closes_as_it_admits_it() -> Result<(), JoinError> {
        let mut guests = Guests {
            admit: Some(1),
            ..Guests::default()
        };
        assert!(!guests.closed());
        assert_eq!(guests.join("specialist")?.0.id, "g1");
        assert!(guests.closed(), "reported closed, as a locked share is");
        assert_eq!(guests.join("onlooker").err(), Some(JoinError::Locked));
        guests.remove("g1");
        assert_eq!(
            guests.join("onlooker").err(),
            Some(JoinError::Locked),
            "leaving does not give the place back"
        );
        guests.locked = false;
        assert_eq!(
            guests.join("x").err(),
            Some(JoinError::Locked),
            "nor does unlocking"
        );
        Ok(())
    }
}
