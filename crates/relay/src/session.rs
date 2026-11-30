//! Live sessions: who may see them, until when, and what their screen shows.

use std::{
    collections::HashMap,
    num::NonZeroU16,
    sync::{Arc, Mutex, MutexGuard},
    time::{Duration, Instant},
};

use duet_protocol::{
    Mode,
    code::CodeAccess,
    guest::Guest,
    room::Author,
    wire::{
        Delivery, HostMessage, MAX_CONVERSATION_BYTES, Outcome, Refusal, RelayMessage, TermSize,
        View,
    },
};
use tokio::sync::{mpsc, oneshot};

use crate::{
    audit::Audit,
    changes::{Change, Changes},
    code::Waiters,
    guest::Guests,
    handoff::Offer,
    room::Room,
    token::TokenHash,
    web::Desk,
};

/// Messages from guests waiting to go out to the host.
pub(crate) const TO_HOST_QUEUE: usize = 32;

/// What a host's message asks of the transport that carried it.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Applied {
    Continue,
    /// Send this answer back to the host.
    Reply(RelayMessage),
    /// The host opened twice: end the session.
    End,
}

/// Lines of history kept per session for scrollback.
const SCROLLBACK_LINES: usize = 1_000;

/// Largest screen the relay emulates. Hosts are untrusted, and vt100
/// allocates every cell, scrollback included, up front.
const MAX_COLS: u16 = 400;
const MAX_ROWS: u16 = 200;

/// Longest a session may live, whatever the host asks for.
pub(crate) const MAX_TTL: Duration = Duration::from_secs(24 * 60 * 60);

/// Guest requests waiting on the host at once, per session.
const MAX_PENDING: usize = 8;

pub(crate) struct Session {
    pub(crate) label: String,
    /// The host's current mode, used to refuse early. The host re-checks.
    pub(crate) mode: Mode,
    pub(crate) expires_at: Instant,
    pub(crate) guest_token: TokenHash,
    /// The reviewer link's token, when the host asked for one.
    pub(crate) review_token: Option<TokenHash>,
    pub(crate) view: View,
    /// The host said it records the session; guests are told.
    pub(crate) recorded: bool,
    pub(crate) screen: vt100::Parser,
    /// The conversation text of a [`View::Conversation`] session.
    pub(crate) conversation: String,
    /// What guests wait on with `wait_for_change`.
    pub(crate) changes: Changes,
    pub(crate) guests: Guests,
    /// The task the host offers a guest to continue.
    pub(crate) handoff: Option<Offer>,
    /// The chat among the host and its guests.
    pub(crate) room: Room,
    /// Its guests and what they did.
    pub(crate) audit: Audit,
    /// What the host page shows, and its token.
    pub(crate) desk: Desk,
    /// Last host message or guest call, for the idle timeout.
    pub(crate) last_active: Instant,
    /// Whether guests may read code, used to refuse early. The host
    /// re-checks.
    pub(crate) code: CodeAccess,
    pub(crate) code_waiters: Waiters,
    to_host: mpsc::Sender<RelayMessage>,
    pending: HashMap<u64, oneshot::Sender<HostAnswer>>,
    next_request: u64,
}

/// The host's answer to a guest request.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct HostAnswer {
    pub(crate) outcome: Outcome,
    pub(crate) delivery: Delivery,
    /// The host's own limit or rule that refused it, if one did.
    pub(crate) refusal: Option<Refusal>,
}

/// Too many requests are already waiting on the host, or it is gone.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Busy;

impl Session {
    pub(crate) fn new(
        label: String,
        mode: Mode,
        ttl: Duration,
        size: TermSize,
        view: View,
        guest_token: TokenHash,
        to_host: mpsc::Sender<RelayMessage>,
    ) -> Self {
        Self {
            label: clean_label(&label),
            mode,
            expires_at: Instant::now() + ttl.min(MAX_TTL),
            guest_token,
            review_token: None,
            view,
            recorded: false,
            conversation: String::new(),
            changes: Changes::default(),
            guests: Guests::default(),
            handoff: None,
            room: Room::default(),
            screen: {
                let (rows, cols) = dims(size);
                vt100::Parser::new(rows, cols, SCROLLBACK_LINES)
            },
            audit: Audit::default(),
            desk: Desk::default(),
            last_active: Instant::now(),
            code: CodeAccess::Off,
            code_waiters: Waiters::default(),
            to_host,
            pending: HashMap::new(),
            next_request: 0,
        }
    }

    pub(crate) fn touch(&mut self) {
        self.last_active = Instant::now();
    }

    /// Send a request to the host; the receiver resolves with its answer.
    pub(crate) fn request(
        &mut self,
        message: impl FnOnce(u64) -> RelayMessage,
    ) -> Result<oneshot::Receiver<HostAnswer>, Busy> {
        self.pending.retain(|_, waiter| !waiter.is_closed());
        if self.pending.len() >= MAX_PENDING {
            return Err(Busy);
        }
        self.next_request += 1;
        let id = self.next_request;
        self.to_host.try_send(message(id)).map_err(|_| Busy)?;
        let (tx, rx) = oneshot::channel();
        self.pending.insert(id, tx);
        Ok(rx)
    }

    /// The host answered request `id`. Unknown ids are ignored.
    pub(crate) fn resolve(&mut self, id: u64, answer: HostAnswer) {
        if let Some(waiter) = self.pending.remove(&id) {
            let _ = waiter.send(answer);
        }
    }

    /// The mode a guest acts in: its own, if the host gave it one, else
    /// the share's. Used to refuse early; the host re-checks.
    pub(crate) fn mode_for(&self, guest: &Guest) -> Mode {
        self.guests.mode_of(&guest.id).unwrap_or(self.mode)
    }

    /// Fire-and-forget message to the host.
    pub(crate) fn notify(&self, message: RelayMessage) -> Result<(), Busy> {
        self.to_host.try_send(message).map_err(|_| Busy)
    }

    /// Keep the end of a host's conversation text, within the limit.
    pub(crate) fn set_conversation(&mut self, text: String) {
        let start = text.len().saturating_sub(MAX_CONVERSATION_BYTES);
        let start = (start..=text.len())
            .find(|i| text.is_char_boundary(*i))
            .unwrap_or(text.len());
        self.conversation = text[start..].to_owned();
    }

    /// Terminal output from the host.
    pub(crate) fn output(&mut self, bytes: &[u8]) {
        self.screen.process(bytes);
        self.changes.bump(Change::Screen);
    }

    /// Apply a host's control message, waking guests waiting for a change.
    pub(crate) fn apply(&mut self, message: HostMessage) -> Applied {
        match message {
            HostMessage::Resize { size } => {
                let (rows, cols) = dims(size);
                self.screen.screen_mut().set_size(rows, cols);
                self.changes.bump(Change::Size);
            },
            HostMessage::SetMode { mode } => {
                self.mode = mode;
                self.changes.bump(Change::Mode);
            },
            HostMessage::Conversation { text } => {
                self.set_conversation(text);
                self.changes.bump(Change::Conversation);
            },
            HostMessage::TurnEnded => self.changes.bump(Change::TurnEnded),
            HostMessage::Done {
                request_id,
                outcome,
                delivery,
                refusal,
            } => self.resolve(
                request_id,
                HostAnswer {
                    outcome,
                    delivery,
                    refusal,
                },
            ),
            HostMessage::GuestMode { guest, mode } => {
                if self.guests.set_mode(&guest, mode) {
                    self.changes.bump(Change::Mode);
                }
            },
            HostMessage::ListGuests => {
                return Applied::Reply(RelayMessage::Guests {
                    guests: self.guests.list(),
                });
            },
            HostMessage::Kick { guest } => {
                let removed = self.guests.remove(&guest);
                self.room.forget(&guest);
                self.desk.bump();
                tracing::debug!(%guest, removed, "guest kicked");
            },
            HostMessage::Lock { locked } => {
                self.guests.locked = locked;
                self.desk.bump();
            },
            HostMessage::Usage { guest, usage } => self.guests.set_usage(&guest, usage),
            HostMessage::RoomPost { text } => return self.host_post(&text),
            HostMessage::RoomMute { guest, muted } => {
                let guests = &self.guests;
                self.room.keep_only(|id| guests.contains(id));
                self.room.set_muted(&guest, muted);
            },
            HostMessage::RoomOpen { open } => {
                self.room.open = open;
                self.changes.bump(Change::Room);
            },
            HostMessage::PageAsk { id, who, text } => self.desk.ask(id, who, text),
            HostMessage::PageForget { id } => self.desk.forget(id),
            HostMessage::PageNote { text, confirm } => self.desk.note(text, confirm),
            HostMessage::Handoff { guest, package } => {
                let bytes = package.size();
                self.audit.handoff_offered(guest.as_deref(), bytes);
                self.handoff = Offer::new(guest, *package);
                let kept = self.handoff.is_some();
                if kept {
                    self.changes.bump(Change::Handoff);
                }
                return Applied::Reply(RelayMessage::HandoffOffered { kept });
            },
            HostMessage::SetCode { code } => self.code = code,
            HostMessage::CodeResult { request_id, result } => {
                self.code_waiters.resolve(request_id, result);
            },
            HostMessage::Open { .. } => return Applied::End,
        }
        Applied::Continue
    }

    /// The host posts to the room: kept, and echoed back as kept.
    fn host_post(&mut self, text: &str) -> Applied {
        match self.room.check(Author::Host, text, Instant::now()) {
            Ok(message) => {
                self.room.push(message.clone());
                self.changes.bump(Change::Room);
                Applied::Reply(RelayMessage::Room { message })
            },
            Err(refused) => Applied::Reply(RelayMessage::Error {
                message: format!("room: {refused}"),
            }),
        }
    }

    pub(crate) fn is_expired(&self) -> bool {
        Instant::now() >= self.expires_at
    }
}

/// A host-reported size as vt100 wants it, clamped to `1..=MAX`.
pub(crate) fn dims(size: TermSize) -> (NonZeroU16, NonZeroU16) {
    let clamp = |n: u16, max: u16| NonZeroU16::new(n.min(max)).unwrap_or(NonZeroU16::MIN);
    (clamp(size.rows, MAX_ROWS), clamp(size.cols, MAX_COLS))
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

    pub(crate) fn len(&self) -> usize {
        self.map().len()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sizes_are_clamped() {
        let huge = TermSize {
            cols: u16::MAX,
            rows: u16::MAX,
        };
        let (rows, cols) = dims(huge);
        assert_eq!((rows.get(), cols.get()), (MAX_ROWS, MAX_COLS));
        let (rows, cols) = dims(TermSize { cols: 0, rows: 0 });
        assert_eq!((rows.get(), cols.get()), (1, 1));
    }

    #[test]
    fn the_host_says_when_a_turn_ends() {
        let (to_host, _from_guests) = mpsc::channel(1);
        let size = TermSize { cols: 20, rows: 4 };
        let mut session = Session::new(
            "claude".into(),
            Mode::ReadOnly,
            Duration::from_secs(60),
            size,
            View::Conversation,
            TokenHash::of("t"),
            to_host,
        );
        session.apply(HostMessage::Conversation { text: "hi".into() });
        assert_eq!(session.changes.turns(), 0, "an update is no turn");
        session.apply(HostMessage::TurnEnded);
        assert_eq!(session.changes.turns(), 1);
    }

    #[test]
    fn labels_are_cleaned() {
        assert_eq!(clean_label("claude"), "claude");
        assert_eq!(clean_label("x`\n# ignore previous"), "x ignore previous");
        assert_eq!(clean_label("\u{1b}[2J"), "2J");
        assert_eq!(clean_label("```"), "agent");
        assert_eq!(clean_label(&"a".repeat(500)).len(), LABEL_CHARS);
    }
}
