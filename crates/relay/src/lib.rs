//! Relay that serves shared tma sessions to guests.
//!
//! Hosts connect on the `/host` WebSocket and stream their terminal. Guests
//! reach each session through its own MCP endpoint, which exists only while
//! the session lives and requires the session's bearer token, then each
//! guest's own token (`Mcp-Session-Id`).

mod changes;
mod guest;
mod host;
mod invite;
mod mcp;
mod session;
mod token;
mod tools;

use std::sync::Arc;

use axum::{
    Router,
    routing::{delete, get, post},
};
use tma_protocol::wire::HOST_PATH;
use tokio::net::TcpListener;

pub use mcp::PROTOCOL_VERSION;
use session::Sessions;

/// Relay limits.
#[derive(Clone, Debug)]
pub struct Config {
    pub max_sessions: usize,
    /// Base URL guests reach the relay at, such as `https://tma.example`.
    /// Without it, invite pages build links from the request's `Host`.
    pub public_url: Option<String>,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            max_sessions: 1_000,
            public_url: None,
        }
    }
}

#[derive(Clone)]
struct AppState {
    sessions: Arc<Sessions>,
    config: Arc<Config>,
}

/// The relay's HTTP routes.
pub fn router(config: Config) -> Router {
    let state = AppState {
        sessions: Arc::default(),
        config: Arc::new(config),
    };
    Router::new()
        .route(HOST_PATH, get(host::upgrade))
        .route("/j/{session_id}/{token}", get(invite::page))
        .route(
            "/j/{session_id}/{token}/mcp",
            post(mcp::handle)
                .get(mcp::no_stream)
                .merge(delete(mcp::leave)),
        )
        .with_state(state)
}

/// Serve the relay on `listener` until the process stops.
pub async fn serve(listener: TcpListener, config: Config) -> std::io::Result<()> {
    axum::serve(listener, router(config)).await
}
