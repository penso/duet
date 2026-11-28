//! The host WebSocket: opens a session and feeds its screen.

use std::time::Duration;

use axum::{
    extract::{
        State, WebSocketUpgrade,
        ws::{Message, WebSocket},
    },
    response::Response,
};
use tma_protocol::wire::{HostMessage, MAX_FRAME_BYTES, RelayMessage, join_path};
use tokio::sync::mpsc;
use tracing::debug;

/// Messages from guests waiting to go out to the host.
const TO_HOST_QUEUE: usize = 32;

use crate::{
    AppState,
    changes::Change,
    session::{Session, dims, lock},
    token::{TokenHash, random_hex},
};

pub(crate) async fn upgrade(State(state): State<AppState>, ws: WebSocketUpgrade) -> Response {
    ws.max_message_size(MAX_FRAME_BYTES)
        .on_upgrade(move |socket| run(state, socket))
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

async fn run(state: AppState, mut socket: WebSocket) {
    let Some(Ok(Message::Text(first))) = socket.recv().await else {
        return;
    };
    let Ok(HostMessage::Open {
        mode,
        ttl_secs,
        size,
        label,
        view,
    }) = serde_json::from_str(&first)
    else {
        return refuse(socket, "expected an open message").await;
    };
    let (Ok(session_id), Ok(guest_token)) = (random_hex(8), random_hex(16)) else {
        return refuse(socket, "relay could not generate a token").await;
    };
    let ttl = Duration::from_secs(ttl_secs);
    let (to_host, mut from_guests) = mpsc::channel(TO_HOST_QUEUE);
    let session = Session::new(
        label,
        mode,
        ttl,
        size,
        view,
        TokenHash::of(&guest_token),
        to_host,
    );
    let expires_at = session.expires_at;
    let Ok(session) = state
        .sessions
        .insert(session_id.clone(), session, state.config.max_sessions)
    else {
        return refuse(socket, "relay is full, try again later").await;
    };
    let opened = RelayMessage::Opened {
        join_path: join_path(&session_id, &guest_token),
        session_id: session_id.clone(),
    };
    if send(&mut socket, &opened).await {
        debug!(%session_id, ?mode, "session opened");
        let expiry = tokio::time::sleep_until(expires_at.into());
        tokio::pin!(expiry);
        loop {
            let message = tokio::select! {
                () = &mut expiry => break,
                Some(outgoing) = from_guests.recv() => {
                    if send(&mut socket, &outgoing).await {
                        continue;
                    }
                    break;
                },
                message = socket.recv() => message,
            };
            match message {
                Some(Ok(Message::Binary(bytes))) => {
                    let mut guard = lock(&session);
                    guard.screen.process(&bytes);
                    guard.changes.bump(Change::Screen);
                },
                Some(Ok(Message::Text(text))) => match serde_json::from_str(&text) {
                    Ok(HostMessage::Resize { size }) => {
                        let (rows, cols) = dims(size);
                        let mut guard = lock(&session);
                        guard.screen.screen_mut().set_size(rows, cols);
                        guard.changes.bump(Change::Size);
                    },
                    Ok(HostMessage::SetMode { mode }) => {
                        let mut guard = lock(&session);
                        guard.mode = mode;
                        guard.changes.bump(Change::Mode);
                    },
                    Ok(HostMessage::Conversation { text }) => {
                        let mut guard = lock(&session);
                        guard.set_conversation(text);
                        guard.changes.bump(Change::Conversation);
                    },
                    Ok(HostMessage::Done {
                        request_id,
                        outcome,
                    }) => lock(&session).resolve(request_id, outcome),
                    Ok(HostMessage::ListGuests) => {
                        let guests = lock(&session).guests.list();
                        if !send(&mut socket, &RelayMessage::Guests { guests }).await {
                            break;
                        }
                    },
                    Ok(HostMessage::Kick { guest }) => {
                        let removed = lock(&session).guests.remove(&guest);
                        debug!(%session_id, %guest, removed, "guest kicked");
                    },
                    Ok(HostMessage::Lock { locked }) => lock(&session).guests.locked = locked,
                    Ok(HostMessage::Open { .. }) => break,
                    // A newer host's message: ignore it rather than end the share.
                    Err(error) => debug!(%session_id, %error, "unknown host message"),
                },
                Some(Ok(Message::Ping(_) | Message::Pong(_))) => {},
                Some(Ok(Message::Close(_)) | Err(_)) | None => break,
            }
        }
    }
    state.sessions.remove(&session_id);
    // Wake guests waiting on it: nothing will change again.
    lock(&session).changes.bump(Change::Ended);
    debug!(%session_id, "session closed");
}
