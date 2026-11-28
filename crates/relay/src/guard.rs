//! Limits as HTTP answers: `429 Too Many Requests` with `Retry-After`,
//! checked before authentication so a refusal says nothing about sessions.

use std::time::Instant;

use axum::{
    extract::{Request, State},
    http::{StatusCode, header},
    middleware::Next,
    response::{IntoResponse, Response},
};
use tracing::debug;

use crate::{
    AppState,
    client::Client,
    limits::{Limits, PerIp, RateLimiter, Slot},
    metrics::Refusal,
};

pub(crate) struct Guards {
    session_rate: RateLimiter,
    guest_rate: RateLimiter,
    per_ip: PerIp,
}

impl Guards {
    pub(crate) fn new(limits: &Limits) -> Self {
        Self {
            session_rate: RateLimiter::per_minute(limits.sessions_per_minute),
            guest_rate: RateLimiter::per_minute(limits.guest_calls_per_minute),
            per_ip: PerIp::default(),
        }
    }
}

/// Seconds a client is asked to wait when no better estimate exists.
const RETRY_LATER_SECS: u64 = 60;

/// A request a limit refused: answered `429` with `Retry-After`.
pub(crate) struct TooMany {
    retry_secs: u64,
    message: String,
}

impl IntoResponse for TooMany {
    fn into_response(self) -> Response {
        let Self {
            retry_secs,
            message,
        } = self;
        (
            StatusCode::TOO_MANY_REQUESTS,
            [(header::RETRY_AFTER, retry_secs.to_string())],
            format!("{message}; retry in {retry_secs} s\n"),
        )
            .into_response()
    }
}

fn too_many(retry_secs: u64, message: impl Into<String>) -> TooMany {
    TooMany {
        retry_secs,
        message: message.into(),
    }
}

/// Guest requests per address, for invite pages and MCP calls alike.
pub(crate) async fn guest_rate(
    State(state): State<AppState>,
    client: Client,
    request: Request,
    next: Next,
) -> Response {
    if let Err(retry) = state.guards.guest_rate.check(client.key(), Instant::now()) {
        state.metrics.refused(Refusal::GuestRate);
        debug!(ip = %client.ip, "guest rate limited");
        return too_many(retry.secs(), "too many requests from your address").into_response();
    }
    state.metrics.guest_call();
    next.run(request).await
}

/// Whether `client` may open one more session; the slot holds its place
/// among the address's live sessions until dropped.
pub(crate) fn open_session(state: &AppState, client: Client) -> Result<Slot, TooMany> {
    let limits = &state.config.limits;
    if let Err(retry) = state
        .guards
        .session_rate
        .check(client.key(), Instant::now())
    {
        state.metrics.refused(Refusal::SessionRate);
        debug!(ip = %client.ip, "session rate limited");
        return Err(too_many(
            retry.secs(),
            "too many sessions opened from your address",
        ));
    }
    if state.sessions.len() >= limits.max_sessions {
        state.metrics.refused(Refusal::RelayFull);
        return Err(too_many(RETRY_LATER_SECS, "the relay is full"));
    }
    state
        .guards
        .per_ip
        .acquire(client.key(), limits.max_sessions_per_ip)
        .ok_or_else(|| {
            state.metrics.refused(Refusal::TooManySessionsFromIp);
            too_many(
                RETRY_LATER_SECS,
                format!(
                    "your address already has {} live sessions",
                    limits.max_sessions_per_ip
                ),
            )
        })
}
