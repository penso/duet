//! The host WebSocket: opens a session and feeds its screen.

use std::{
    sync::Arc,
    time::{Duration, Instant},
};

use axum::{
    extract::{
        State, WebSocketUpgrade,
        ws::{Message, WebSocket},
    },
    http::{HeaderMap, HeaderValue},
    response::{IntoResponse, Response},
};
use duet_protocol::wire::{HostMessage, MAX_FRAME_BYTES, RelayMessage, host_path, join_path};
use tokio::sync::mpsc;
use tracing::debug;

/// Audit entries waiting to go out to the host; more are dropped.
pub(crate) const AUDIT_QUEUE: usize = 64;

/// Seconds of host output a session may send in one burst.
const BURST_SECS: u64 = 4;

use crate::{
    AppState,
    audit::Audit,
    budget::NoRoom,
    changes::Change,
    client::Client,
    guard,
    guest::Guests,
    limits::{Bucket, Slot},
    metrics::Refusal,
    owner,
    session::{Applied, Session, Sessions, SharedSession, TO_HOST_QUEUE, dims, lock},
    token::{TokenHash, random_hex},
    web::Desk,
};

/// What the host hears when the relay has no room for its session.
const FULL: &str = "relay is full, try again later";

/// What the host hears when its address holds its share of the relay.
const ADDRESS_FULL: &str =
    "relay is full for your address: it holds its share of the relay's memory, try again later";

/// What the host hears when its output broke the relay's terminal emulator.
const BROKEN: &str = "the relay could not draw this terminal's output; the share ended";

/// A session in the relay's list for as long as its host task runs. The
/// task removes it however it ends, a panic included, so no session is
/// left counted against `max_sessions` with nobody to close it.
struct Listed {
    sessions: Arc<Sessions>,
    id: String,
    session: SharedSession,
}

impl Drop for Listed {
    fn drop(&mut self) {
        self.sessions.remove(&self.id);
        // Wake guests waiting on it: nothing will change again.
        lock(&self.session).changes.bump(Change::Ended);
    }
}

pub(crate) async fn upgrade(
    State(state): State<AppState>,
    client: Client,
    headers: HeaderMap,
    ws: WebSocketUpgrade,
) -> Response {
    // Hosts are programs, which send no `Origin`; browsers always do. A
    // web page that can reach the relay (a loopback one included) gets no
    // session, and takes none of its address's slots.
    if headers.contains_key(axum::http::header::ORIGIN) {
        return (
            axum::http::StatusCode::FORBIDDEN,
            "hosts connect from duet, not from a web page",
        )
            .into_response();
    }
    // Refuse before the upgrade, so the host sees a plain 429.
    let slot = match guard::open_session(&state, client) {
        Ok(slot) => slot,
        Err(refusal) => return refusal.into_response(),
    };
    // A relay started on demand proves it is its user's own, at the
    // address it listens on: never for another one's.
    let proof = state.config.owner_key.as_ref().and_then(|key| {
        let nonce = headers.get(owner::NONCE_HEADER)?.to_str().ok()?;
        HeaderValue::from_str(&key.proof(state.listen, nonce)?).ok()
    });
    let mut response = ws
        .max_message_size(MAX_FRAME_BYTES)
        .on_upgrade(move |socket| run(state, socket, slot));
    if let Some(proof) = proof {
        response.headers_mut().insert(owner::PROOF_HEADER, proof);
    }
    response
}

async fn send(socket: &mut WebSocket, message: &RelayMessage) -> bool {
    let Ok(text) = serde_json::to_string(message) else {
        return false;
    };
    socket.send(Message::Text(text.into())).await.is_ok()
}

async fn refuse(mut socket: WebSocket, message: impl Into<String>) {
    send(
        &mut socket,
        &RelayMessage::Error {
            message: message.into(),
        },
    )
    .await;
}

/// Refuse a session the relay's memory budget has no room for.
async fn refuse_no_room(state: &AppState, socket: WebSocket, no_room: NoRoom) {
    let (why, message) = match no_room {
        NoRoom::Relay => (Refusal::RelayFull, FULL),
        NoRoom::Address => (Refusal::TooManySessionsFromIp, ADDRESS_FULL),
    };
    state.metrics.refused(why);
    refuse(socket, message).await;
}

/// Host output allowance: `rate` bytes a second, a few seconds of burst.
struct Bandwidth {
    bucket: Bucket,
    rate: f64,
    capacity: f64,
}

impl Bandwidth {
    fn new(bytes_per_sec: u64) -> Self {
        let rate = bytes_per_sec.max(1) as f64;
        let capacity = rate * BURST_SECS as f64;
        Self {
            bucket: Bucket::full(capacity, Instant::now()),
            rate,
            capacity,
        }
    }

    /// Spend `bytes`; returns when the host may be read again.
    fn spend(&mut self, bytes: usize) -> Option<tokio::time::Instant> {
        let now = Instant::now();
        let wait = self
            .bucket
            .spend(now, bytes as f64, self.rate, self.capacity);
        (!wait.is_zero()).then(|| (now + wait).into())
    }
}

async fn run(state: AppState, mut socket: WebSocket, slot: Slot) {
    // Reserved before the first frame is read: the frame is memory too.
    let mut memory = match state
        .memory
        .reserve(slot.key(), state.config.limits.session_bytes())
    {
        Ok(memory) => memory,
        Err(no_room) => return refuse_no_room(&state, socket, no_room).await,
    };
    let Some(Ok(Message::Text(first))) = socket.recv().await else {
        return;
    };
    let Ok(HostMessage::Open {
        mode,
        ttl_secs,
        size,
        label,
        view,
        admit,
        recorded,
        reviewers,
        host_page,
    }) = serde_json::from_str(&first)
    else {
        return refuse(socket, "expected an open message").await;
    };
    let (Ok(session_id), Ok(guest_token), Ok(review_token), Ok(host_token)) = (
        random_hex(8),
        random_hex(16),
        random_hex(16),
        random_hex(16),
    ) else {
        return refuse(socket, "relay could not generate a token").await;
    };
    // A reviewer link only when the host asked: it is one more way in.
    let review_token = reviewers.then_some(review_token);
    let limits = state.config.limits.clone();
    let ttl = Duration::from_secs(ttl_secs);
    let (rows, cols) = dims(size);
    if let Err(no_room) = memory.grow_to(rows.get(), cols.get()) {
        return refuse_no_room(&state, socket, no_room).await;
    }
    let (to_host, mut from_guests) = mpsc::channel(TO_HOST_QUEUE);
    let (audit_tx, mut audit_rx) = mpsc::channel(AUDIT_QUEUE);
    let mut session = Session::new(
        label,
        mode,
        ttl,
        size,
        view,
        TokenHash::of(&guest_token),
        to_host,
    );
    session.memory = memory;
    session.review_token = review_token.as_deref().map(TokenHash::of);
    session.audit = Audit::new(session_id.clone(), audit_tx);
    session.recorded = recorded;
    session.guests = Guests::with_max(limits.max_guests);
    session.guests.admit = admit;
    if host_page {
        session.desk = Desk::with_token(TokenHash::of(&host_token));
    }
    let expires_at = session.expires_at;
    let Ok(session) = state
        .sessions
        .insert(session_id.clone(), session, limits.max_sessions)
    else {
        return refuse(socket, FULL).await;
    };
    let listed = Listed {
        sessions: Arc::clone(&state.sessions),
        id: session_id.clone(),
        session: Arc::clone(&session),
    };
    state.metrics.session_opened();
    let opened = RelayMessage::Opened {
        join_path: join_path(&session_id, &guest_token),
        review_path: review_token.map(|token| join_path(&session_id, &token)),
        host_path: host_page.then(|| host_path(&session_id, &host_token)),
        session_id: session_id.clone(),
        recorded,
    };
    if send(&mut socket, &opened).await {
        debug!(%session_id, ?mode, "session opened");
        let expiry = tokio::time::sleep_until(expires_at.into());
        tokio::pin!(expiry);
        let mut bandwidth = Bandwidth::new(limits.host_bytes_per_sec);
        // While set, the host is not read: TCP slows it down for us.
        let mut throttled: Option<tokio::time::Instant> = None;
        loop {
            let idle_at = lock(&session).last_active + limits.idle_timeout;
            let message = tokio::select! {
                () = &mut expiry => break,
                () = tokio::time::sleep_until(idle_at.into()) => {
                    // Guest calls move `last_active` without waking us.
                    if lock(&session).last_active + limits.idle_timeout > Instant::now() {
                        continue;
                    }
                    state.metrics.session_idle_closed();
                    let minutes = limits.idle_timeout.as_secs().div_ceil(60);
                    let message = format!("session closed after {minutes} idle minutes");
                    send(&mut socket, &RelayMessage::Error { message }).await;
                    break;
                },
                () = tokio::time::sleep_until(throttled.unwrap_or_else(tokio::time::Instant::now)),
                    if throttled.is_some() => {
                    throttled = None;
                    continue;
                },
                Some(outgoing) = from_guests.recv() => {
                    if send(&mut socket, &outgoing).await {
                        continue;
                    }
                    break;
                },
                Some(entry) = audit_rx.recv() => {
                    if send(&mut socket, &entry).await {
                        continue;
                    }
                    break;
                },
                message = socket.recv(), if throttled.is_none() => message,
            };
            let len = match &message {
                Some(Ok(Message::Binary(bytes))) => bytes.len(),
                Some(Ok(Message::Text(text))) => text.len(),
                _ => 0,
            };
            if len > 0 {
                state.metrics.host_bytes(len);
                throttled = bandwidth.spend(len);
                lock(&session).touch();
            }
            match message {
                Some(Ok(Message::Binary(bytes))) => {
                    if lock(&session).output(&bytes).is_err() {
                        debug!(%session_id, "host output broke the emulator");
                        let message = BROKEN.to_owned();
                        send(&mut socket, &RelayMessage::Error { message }).await;
                        break;
                    }
                },
                Some(Ok(Message::Text(text))) => match serde_json::from_str(&text) {
                    Ok(message) => {
                        // Messages queued before the reply (a guest's room
                        // post the relay already took) go first, in order,
                        // as they do over the tunnel: a guest list then
                        // confirms everything before it, and a room echo
                        // never overtakes an earlier post. Taken under the
                        // session lock, so nothing queued after is.
                        let (applied, before) = {
                            let mut guard = lock(&session);
                            let applied = guard.apply(message);
                            let mut before = Vec::new();
                            if matches!(applied, Applied::Reply(_)) {
                                while let Ok(queued) = from_guests.try_recv() {
                                    before.push(queued);
                                }
                            }
                            (applied, before)
                        };
                        let mut sent = true;
                        for queued in &before {
                            sent = sent && send(&mut socket, queued).await;
                        }
                        match applied {
                            Applied::Continue if sent => {},
                            Applied::Reply(reply) if sent => {
                                if !send(&mut socket, &reply).await {
                                    break;
                                }
                            },
                            _ => break,
                        }
                    },
                    // A newer host's message: ignore it rather than end the share.
                    Err(error) => debug!(%session_id, %error, "unknown host message"),
                },
                Some(Ok(Message::Ping(_) | Message::Pong(_))) => {},
                Some(Ok(Message::Close(_)) | Err(_)) | None => break,
            }
        }
    }
    drop(listed);
    drop(slot);
    debug!(%session_id, "session closed");
}

#[cfg(test)]
mod tests {
    use duet_protocol::{
        Mode,
        wire::{TermSize, View},
    };

    use super::*;

    #[test]
    fn a_host_task_that_panics_still_unlists_its_session() {
        let sessions = Arc::new(Sessions::default());
        let (to_host, _from_guests) = mpsc::channel(1);
        let session = Session::new(
            "claude".into(),
            Mode::ReadOnly,
            Duration::from_secs(60),
            TermSize { cols: 20, rows: 4 },
            View::Screen,
            TokenHash::of("t"),
            to_host,
        );
        let Ok(session) = sessions.insert("s1".into(), session, 1) else {
            panic!("an empty relay has room");
        };
        let listed = Listed {
            sessions: Arc::clone(&sessions),
            id: "s1".into(),
            session: Arc::clone(&session),
        };
        let task = std::thread::spawn(move || {
            let _listed = listed;
            panic!("a host task dies");
        });
        assert!(task.join().is_err());
        assert_eq!(sessions.len(), 0, "its place on the relay is free");
        assert!(lock(&session).changes.ended(), "and its guests were woken");
    }
}
