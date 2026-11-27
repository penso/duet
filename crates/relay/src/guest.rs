//! Guest authentication shared by the invite page and the MCP endpoint.

use std::time::{Duration, Instant};

use axum::http::StatusCode;
use tma_protocol::Mode;

use crate::{
    AppState,
    session::{SharedSession, lock},
};

/// What a guest may know about the session it joined.
pub(crate) struct Summary {
    pub(crate) label: String,
    pub(crate) mode: Mode,
    pub(crate) expires_in: Duration,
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
    }
}
