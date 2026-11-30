//! The host's private page: guest requests with Allow and Deny, the guest
//! list, kick, lock, and mode, from any browser, a phone included.
//!
//! Its link holds a host token of its own, never the guest token, stored
//! hashed and compared in constant time; it ends with the share or when
//! the page revokes it. The relay passes the page's answers and commands
//! to the host, which decides: an answer only counts for a question the
//! host asked, and the host re-checks it.

use axum::{
    body::Bytes,
    extract::{Path, State},
    http::{HeaderMap, StatusCode, header},
    response::{IntoResponse, Response},
};
use duet_protocol::{
    guest::GuestStatus,
    wire::{PageCommand, RelayMessage},
};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use serde_json::Value;

use super::{
    Snapshot,
    desk::{MAX_PAGES, NoteView, QuestionView},
    html, snapshot,
    stream::{Step, Wakes, sse},
};
use crate::{
    AppState,
    session::{SharedSession, lock},
};

pub(crate) const TEMPLATE: &str = include_str!("assets/host.html");

/// Longest guest id a kick may name.
const MAX_GUEST_ID: usize = 32;

/// The session a host link opens. Unknown sessions, expired ones, wrong
/// tokens (a guest token included), and revoked links all answer 404.
fn authenticate(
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
        if guard.is_expired() || !guard.desk.admits(token) {
            return Err(StatusCode::NOT_FOUND);
        }
    }
    Ok(session)
}

pub(crate) async fn page(
    State(state): State<AppState>,
    Path((session_id, token)): Path<(String, String)>,
) -> Response {
    match authenticate(&state, &session_id, &token) {
        Ok(session) => {
            let label = lock(&session).label.clone();
            html(StatusCode::OK, super::fill(TEMPLATE, &[("label", &label)]))
        },
        Err(status) => status.into_response(),
    }
}

/// Everything the host page draws.
#[derive(Serialize)]
struct HostState {
    session: Snapshot,
    questions: Vec<QuestionView>,
    notes: Vec<NoteView>,
    guests: Vec<GuestStatus>,
}

/// One open host page. While at least one is open the host counts the
/// page as a surface that shows and asks; the page closes its stream
/// while hidden, so an open stream means someone can see it.
struct Slot {
    session: SharedSession,
    token: String,
}

impl Slot {
    fn open(session: SharedSession, token: String) -> Option<Self> {
        {
            let mut guard = lock(&session);
            if guard.desk.pages >= MAX_PAGES {
                return None;
            }
            guard.desk.pages += 1;
            if guard.desk.pages == 1 {
                let _ = guard.notify(RelayMessage::PagePresence { open: true });
            }
        }
        Some(Self { session, token })
    }
}

impl Drop for Slot {
    fn drop(&mut self) {
        let mut guard = lock(&self.session);
        guard.desk.pages = guard.desk.pages.saturating_sub(1);
        if guard.desk.pages == 0 {
            let _ = guard.notify(RelayMessage::PagePresence { open: false });
        }
    }
}

pub(crate) async fn events(
    State(state): State<AppState>,
    Path((session_id, token)): Path<(String, String)>,
) -> Response {
    let session = match authenticate(&state, &session_id, &token) {
        Ok(session) => session,
        Err(status) => return status.into_response(),
    };
    let wakes = {
        let guard = lock(&session);
        Wakes {
            first: guard.changes.feed(),
            second: Some(guard.desk.watch()),
        }
    };
    let Some(slot) = Slot::open(session, token) else {
        return StatusCode::TOO_MANY_REQUESTS.into_response();
    };
    let mut response = sse(slot, wakes, step).into_response();
    super::secure(response.headers_mut());
    response
}

fn step(slot: &mut Slot) -> Step {
    let (questions, notes, guests) = {
        let guard = lock(&slot.session);
        if guard.is_expired() || guard.changes.ended() {
            return Step::End("The share ended.");
        }
        if !guard.desk.admits(&slot.token) {
            return Step::End("This host link was revoked.");
        }
        (
            guard.desk.questions(),
            guard.desk.notes(),
            guard.guests.list(),
        )
    };
    let state = HostState {
        session: snapshot(&slot.session),
        questions,
        notes,
        guests,
    };
    match serde_json::to_string(&state) {
        Ok(json) => Step::State(json),
        Err(_) => Step::End("The relay could not draw the session."),
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct AnswerBody {
    id: u64,
    allow: bool,
}

/// A posted body (bounded by the relay's body limit), parsed only after the
/// link was authenticated. Only JSON
/// is taken, so a cross-site form, which cannot send it, cannot post.
fn body<T: DeserializeOwned>(headers: &HeaderMap, bytes: &[u8]) -> Result<T, StatusCode> {
    let json = headers
        .get(header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.split(';').next())
        .is_some_and(|kind| kind.trim().eq_ignore_ascii_case("application/json"));
    if !json {
        return Err(StatusCode::UNSUPPORTED_MEDIA_TYPE);
    }
    serde_json::from_slice(bytes).map_err(|_| StatusCode::UNPROCESSABLE_ENTITY)
}

/// The session a post is for, and its body.
fn posted<T: DeserializeOwned>(
    state: &AppState,
    (session_id, token): &(String, String),
    headers: &HeaderMap,
    bytes: &[u8],
) -> Result<(SharedSession, T), StatusCode> {
    let session = authenticate(state, session_id, token)?;
    Ok((session, body(headers, bytes)?))
}

/// Pass the page's answer to the host, for a question it still waits on.
pub(crate) async fn answer(
    State(state): State<AppState>,
    Path(link): Path<(String, String)>,
    headers: HeaderMap,
    bytes: Bytes,
) -> StatusCode {
    let (session, body) = match posted::<AnswerBody>(&state, &link, &headers, &bytes) {
        Ok(posted) => posted,
        Err(status) => return status,
    };
    let guard = lock(&session);
    if !guard.desk.has_question(body.id) {
        return StatusCode::CONFLICT;
    }
    let message = RelayMessage::PageAnswer {
        id: body.id,
        allow: body.allow,
    };
    sent(guard.notify(message).is_ok())
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct SeenBody {
    id: u64,
}

/// A visible page drew a note the host asked to confirm.
pub(crate) async fn seen(
    State(state): State<AppState>,
    Path(link): Path<(String, String)>,
    headers: HeaderMap,
    bytes: Bytes,
) -> StatusCode {
    let (session, body) = match posted::<SeenBody>(&state, &link, &headers, &bytes) {
        Ok(posted) => posted,
        Err(status) => return status,
    };
    let mut guard = lock(&session);
    if !guard.desk.seen(body.id) {
        return StatusCode::CONFLICT;
    }
    sent(guard.notify(RelayMessage::PageSeen { id: body.id }).is_ok())
}

pub(crate) async fn command(
    State(state): State<AppState>,
    Path(link): Path<(String, String)>,
    headers: HeaderMap,
    bytes: Bytes,
) -> StatusCode {
    let (session, command) = match posted::<PageCommand>(&state, &link, &headers, &bytes) {
        Ok(posted) => posted,
        Err(status) => return status,
    };
    if let PageCommand::Kick { guest } = &command
        && (guest.is_empty() || guest.len() > MAX_GUEST_ID)
    {
        return StatusCode::UNPROCESSABLE_ENTITY;
    }
    let guard = lock(&session);
    sent(guard.notify(RelayMessage::PageCommand { command }).is_ok())
}

/// End the host link for good; the share goes on.
pub(crate) async fn revoke(
    State(state): State<AppState>,
    Path(link): Path<(String, String)>,
    headers: HeaderMap,
    bytes: Bytes,
) -> StatusCode {
    let (session, _) = match posted::<Value>(&state, &link, &headers, &bytes) {
        Ok(posted) => posted,
        Err(status) => return status,
    };
    lock(&session).desk.revoke();
    StatusCode::NO_CONTENT
}

fn sent(ok: bool) -> StatusCode {
    if ok {
        StatusCode::ACCEPTED
    } else {
        StatusCode::SERVICE_UNAVAILABLE
    }
}
