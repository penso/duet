//! A session served in the host's own process, for transports whose relay
//! only carries ciphertext (Sheprd's): the host answers its guests' MCP
//! itself, with the same session and tools code this relay runs.
//!
//! The caller authenticates guests (the end-to-end handshake does), feeds
//! the session what a host would send on the `/host` WebSocket, and reads
//! guest requests from [`Opened::from_guests`] as it would read
//! [`RelayMessage`]s from a relay.

use std::{
    sync::{Arc, Mutex},
    time::Duration,
};

use duet_protocol::{
    Mode,
    guest::{Guest, Role},
    wire::{HostMessage, RelayMessage, TermSize, View},
};
use serde_json::Value;
use tokio::{sync::mpsc, time::Instant};

use crate::{
    audit::Audit,
    changes::Change,
    client::Client,
    mcp,
    session::{Applied, Session, SharedSession, TO_HOST_QUEUE, lock},
    token::TokenHash,
};

/// A session living in this process. Cheap to clone: every clone is the
/// same session.
#[derive(Clone)]
pub struct LocalSession {
    session: SharedSession,
}

/// A newly opened session, and the guest requests its host must answer.
pub struct Opened {
    pub session: LocalSession,
    pub from_guests: mpsc::Receiver<RelayMessage>,
}

/// Open a session as [`HostMessage::Open`] would on a relay.
#[must_use]
pub fn open(mode: Mode, ttl: Duration, size: TermSize, label: &str, view: View) -> Opened {
    let (to_host, from_guests) = mpsc::channel(TO_HOST_QUEUE);
    // No link token here: the transport let the guest in. The hash is of
    // nothing anyone holds.
    let mut session = Session::new(
        label.to_owned(),
        mode,
        ttl,
        size,
        view,
        TokenHash::of(""),
        to_host.clone(),
    );
    // The host keeps the audit log, as a relay would send it: who joined
    // and every tool call, never content.
    session.audit = Audit::new("local".to_owned(), to_host);
    Opened {
        session: LocalSession {
            session: Arc::new(Mutex::new(session)),
        },
        from_guests,
    }
}

impl LocalSession {
    /// Let at most `count` guests ever join, as `HostMessage::Open`'s
    /// `admit` does on a relay.
    pub fn admit_at_most(&self, count: u32) {
        lock(&self.session).guests.admit = Some(count);
    }

    /// Terminal output from the host, as a binary frame carries it.
    pub fn output(&self, bytes: &[u8]) {
        lock(&self.session).output(bytes);
    }

    /// A host control message. Answers for the host (its guest list) come
    /// back with the guests' requests. Returns `false` when it ends the
    /// session.
    pub fn apply(&self, message: HostMessage) -> bool {
        let mut guard = lock(&self.session);
        match guard.apply(message) {
            Applied::Continue => true,
            Applied::Reply(reply) => {
                let _ = guard.notify(reply);
                true
            },
            Applied::End => false,
        }
    }

    /// The host records the session: guests are told in `session_info`.
    pub fn set_recorded(&self, recorded: bool) {
        lock(&self.session).recorded = recorded;
    }

    /// The host stopped sharing: wake guests waiting for a change, since
    /// nothing will change again.
    pub fn end(&self) {
        lock(&self.session).changes.bump(Change::Ended);
    }

    /// When the session stops serving guests.
    #[must_use]
    pub fn expires_at(&self) -> Instant {
        lock(&self.session).expires_at.into()
    }

    #[must_use]
    pub fn is_expired(&self) -> bool {
        lock(&self.session).is_expired()
    }

    /// One guest's connection, already authenticated by its transport. It
    /// joins on `initialize`, as on the relay's MCP endpoint, and leaves
    /// when the last clone is dropped.
    #[must_use]
    pub fn guest(&self) -> LocalGuest {
        LocalGuest {
            inner: Arc::new(Connection {
                session: Arc::clone(&self.session),
                joined: Mutex::new(None),
            }),
        }
    }
}

/// A guest connection to a [`LocalSession`]. Clones are the same guest.
#[derive(Clone)]
pub struct LocalGuest {
    inner: Arc<Connection>,
}

struct Connection {
    session: SharedSession,
    /// The guest and its token once it initialized.
    joined: Mutex<Option<(Guest, String)>>,
}

impl Connection {
    fn joined(&self) -> std::sync::MutexGuard<'_, Option<(Guest, String)>> {
        self.joined
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }
}

impl Drop for Connection {
    fn drop(&mut self) {
        if let Some((guest, _)) = self.joined().take() {
            mcp::leave_guest(&self.session, guest);
        }
    }
}

impl LocalGuest {
    /// Answer one JSON-RPC message, as the relay's MCP endpoint would:
    /// `None` for a notification, or once the session expired.
    pub async fn mcp(&self, body: &[u8]) -> Option<String> {
        let session = &self.inner.session;
        if lock(session).is_expired() {
            return None;
        }
        let request = match mcp::parse(body) {
            Ok(request) => request,
            Err(error) => return Some(error.to_string()),
        };
        let initialize = request.is_initialize();
        let (id, method, params) = request.into_parts();
        if initialize {
            let (reply, joined) = match mcp::join_guest(
                session,
                Client::TUNNEL,
                Role::Guest,
                id.unwrap_or(Value::Null),
                &params,
            ) {
                Ok((reply, guest, token)) => (reply, Some((guest, token))),
                Err((reply, _)) => (reply, None),
            };
            // A second initialize starts over as a new guest.
            let previous = std::mem::replace(&mut *self.inner.joined(), joined);
            if let Some((guest, _)) = previous {
                mcp::leave_guest(session, guest);
            }
            return Some(reply.to_string());
        }
        let token = self.inner.joined().as_ref().map(|(_, token)| token.clone());
        let guest = token.and_then(|token| mcp::guest_with(session, &token));
        let id = id?;
        let Some(guest) = guest else {
            let message = "Not a guest of this share: initialize first, or the host removed you.";
            return Some(mcp::reply_body(id, Err((mcp::REFUSED, message.into()))).to_string());
        };
        let call = mcp::Call {
            id,
            method: &method,
            params,
            size: body.len(),
        };
        Some(mcp::answer(session, &guest, Client::TUNNEL, call).await)
    }
}

#[cfg(test)]
mod tests {
    use duet_protocol::{
        Input,
        wire::{GuestChange, Outcome},
    };
    use serde_json::Value;

    use super::*;

    const SIZE: TermSize = TermSize { cols: 20, rows: 4 };
    const INIT: &str = r#"{"jsonrpc":"2.0","id":0,"method":"initialize","params":{"clientInfo":{"name":"claude-code"}}}"#;

    async fn call(guest: &LocalGuest, body: &str) -> Value {
        let reply = guest.mcp(body.as_bytes()).await.unwrap_or_default();
        serde_json::from_str(&reply).unwrap_or_default()
    }

    /// The next message for the host that is not an audit entry.
    async fn next(from_guests: &mut mpsc::Receiver<RelayMessage>) -> Option<RelayMessage> {
        loop {
            match from_guests.recv().await? {
                RelayMessage::Audit { .. } => {},
                other => return Some(other),
            }
        }
    }

    fn opened(mode: Mode, ttl: Duration) -> Opened {
        open(mode, ttl, SIZE, "claude", View::Screen)
    }

    #[tokio::test]
    async fn guests_join_then_read_the_screen() {
        let Opened {
            session,
            mut from_guests,
        } = opened(Mode::ReadOnly, Duration::from_secs(60));
        session.output(b"hello there");
        let guest = session.guest();
        let before = call(
            &guest,
            r#"{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"read_screen"}}"#,
        )
        .await;
        assert!(
            before.get("error").is_some(),
            "joined without initialize: {before}"
        );
        let init = call(&guest, INIT).await;
        let instructions = init["result"]["instructions"].as_str().unwrap_or_default();
        assert!(
            instructions.contains("inside <duet-untrusted> blocks"),
            "a standing reminder: {init}"
        );
        assert!(matches!(
            next(&mut from_guests).await,
            Some(RelayMessage::GuestChanged {
                change: GuestChange::Joined,
                ..
            })
        ));
        let reply = call(
            &guest,
            r#"{"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"read_screen"}}"#,
        )
        .await;
        let text = reply["result"]["content"][0]["text"]
            .as_str()
            .unwrap_or_default();
        assert!(text.contains("hello there"), "{reply}");
        // Notifications get no answer.
        let none = guest
            .mcp(br#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#)
            .await;
        assert_eq!(none, None);
        // The host sees who is there, and the guest leaves with its tunnel.
        assert!(session.apply(HostMessage::ListGuests));
        let Some(RelayMessage::Guests { guests }) = next(&mut from_guests).await else {
            panic!("expected the guest list");
        };
        assert_eq!(guests.len(), 1);
        drop(guest);
        assert!(matches!(
            next(&mut from_guests).await,
            Some(RelayMessage::GuestChanged {
                change: GuestChange::Left,
                ..
            })
        ));
    }

    #[tokio::test]
    async fn tool_calls_are_audited_for_the_host() {
        let Opened {
            session,
            mut from_guests,
        } = opened(Mode::ReadOnly, Duration::from_secs(60));
        let guest = session.guest();
        call(&guest, INIT).await;
        call(
            &guest,
            r#"{"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"read_screen"}}"#,
        )
        .await;
        let mut audited = Vec::new();
        while let Ok(message) = from_guests.try_recv() {
            if let RelayMessage::Audit { entry } = message {
                audited.push(entry);
            }
        }
        assert_eq!(audited.len(), 2, "a join and a call: {audited:?}");
        assert!(
            audited
                .iter()
                .all(|entry| entry.from == "end-to-end tunnel")
        );
    }

    #[tokio::test]
    async fn a_kicked_guest_is_refused() {
        let Opened {
            session,
            from_guests: _from_guests,
        } = opened(Mode::ReadOnly, Duration::from_secs(60));
        let guest = session.guest();
        call(&guest, INIT).await;
        assert!(session.apply(HostMessage::Kick { guest: "g1".into() }));
        let reply = call(&guest, r#"{"jsonrpc":"2.0","id":3,"method":"ping"}"#).await;
        assert!(reply.get("error").is_some(), "{reply}");
        // Locked: nobody new gets in.
        assert!(session.apply(HostMessage::Lock { locked: true }));
        let other = session.guest();
        let init = call(&other, INIT).await;
        assert!(init.get("error").is_some(), "{init}");
    }

    #[tokio::test]
    async fn a_session_for_one_guest_takes_no_second() {
        let Opened {
            session,
            from_guests: _from_guests,
        } = opened(Mode::ReadOnly, Duration::from_secs(60));
        session.admit_at_most(1);
        let first = call(&session.guest(), INIT).await;
        assert!(first.get("result").is_some(), "{first}");
        let second = call(&session.guest(), INIT).await;
        assert!(second.get("error").is_some(), "{second}");
    }

    #[tokio::test]
    async fn input_goes_to_the_host_and_waits_for_its_answer() {
        let Opened {
            session,
            mut from_guests,
        } = opened(Mode::Auto, Duration::from_secs(60));
        let guest = session.guest();
        call(&guest, INIT).await;
        let _joined = next(&mut from_guests).await;
        let task = {
            let guest = guest.clone();
            tokio::spawn(async move {
                call(
                    &guest,
                    r#"{"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"send_prompt","arguments":{"text":"hi"}}}"#,
                )
                .await
            })
        };
        let Some(RelayMessage::Input {
            request_id, input, ..
        }) = next(&mut from_guests).await
        else {
            panic!("expected guest input");
        };
        assert_eq!(input, Input::Prompt { text: "hi".into() });
        assert!(session.apply(HostMessage::Done {
            request_id,
            outcome: Outcome::Denied,
            delivery: Default::default(),
            refusal: None,
        }));
        let reply = task.await.unwrap_or_default();
        assert_eq!(reply["result"]["isError"], true, "{reply}");
        assert!(!session.apply(HostMessage::Open {
            mode: Mode::Auto,
            ttl_secs: 1,
            size: SIZE,
            label: String::new(),
            view: View::Screen,
            admit: None,
            recorded: false,
            reviewers: false,
            host_page: false,
        }));
    }

    #[tokio::test]
    async fn the_room_works_over_the_tunnel() {
        let Opened {
            session,
            mut from_guests,
        } = opened(Mode::ReadOnly, Duration::from_secs(60));
        let guest = session.guest();
        call(&guest, INIT).await;
        let _joined = next(&mut from_guests).await;
        let posted = call(
            &guest,
            r#"{"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"room_post","arguments":{"text":"hello room"}}}"#,
        )
        .await;
        assert_eq!(posted["result"]["isError"], false, "{posted}");
        let Some(RelayMessage::Room { message }) = next(&mut from_guests).await else {
            panic!("expected the room message");
        };
        assert_eq!(message.text, "hello room");
        assert!(session.apply(HostMessage::RoomPost {
            text: "hi from the host".into(),
        }));
        let Some(RelayMessage::Room { message }) = next(&mut from_guests).await else {
            panic!("expected the host's post echoed");
        };
        assert_eq!(message.author, duet_protocol::room::Author::Host);
        let read = call(
            &guest,
            r#"{"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"room_read","arguments":{"since":1}}}"#,
        )
        .await;
        let text = read["result"]["content"][0]["text"]
            .as_str()
            .unwrap_or_default();
        assert!(
            text.contains("hi from the host") && !text.contains("hello room"),
            "{read}"
        );
        assert!(text.contains("<duet-untrusted source=\"room\">"), "{read}");
    }

    #[tokio::test]
    async fn an_expired_session_answers_nothing() {
        let opened = opened(Mode::Auto, Duration::ZERO);
        let reply = opened.session.guest().mcp(INIT.as_bytes()).await;
        assert_eq!(reply, None);
    }
}
