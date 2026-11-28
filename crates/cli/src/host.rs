//! The host's link to the relay, shared by `tma share` and `tma mcp`.
//!
//! The host is the authority on what guests may do: every request from the
//! relay is checked against the host's own mode, and anything that needs a
//! human goes to the supervisor (the overlay or the `tma approve` pane).

use std::{collections::VecDeque, time::Duration};

use anyhow::{Context, bail};
use futures_util::{SinkExt, StreamExt};
use tma_protocol::{
    Action, Decision, Input, Mode,
    guest::{Guest, GuestStatus},
    wire::{
        GuestChange, HOST_PATH, HostMessage, MAX_FRAME_BYTES, Outcome, RelayMessage, TermSize, View,
    },
};
use tokio::{
    net::TcpStream,
    sync::{mpsc, oneshot},
};
use tokio_tungstenite::{
    MaybeTlsStream, WebSocketStream,
    tungstenite::{Message, protocol::WebSocketConfig},
};

use crate::{
    audit::AuditLog,
    conn::Conn,
    e2e,
    guests::{self, Kicked},
    sink::Sink,
};

pub(crate) type Socket = WebSocketStream<MaybeTlsStream<TcpStream>>;

/// How long guests stay in bypass mode once the supervisor picks it.
pub(crate) const BYPASS_LEASE: Duration = Duration::from_secs(10 * 60);

/// What the supervisor answered.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Answer {
    Once,
    Deny,
    /// Deny and end the share.
    Revoke,
    /// Nobody is watching.
    Unavailable,
}

/// A request waiting for the supervisor. `text` is safe to print.
pub(crate) struct Question {
    pub(crate) text: String,
    pub(crate) reply: oneshot::Sender<Answer>,
}

/// Things the local side and spawned tasks tell the link.
pub(crate) enum Event {
    Output(Vec<u8>),
    /// The whole conversation, for conversation shares.
    Conversation(String),
    Resize(TermSize),
    CycleMode,
    SetMode(Mode),
    /// A bypass lease ran out; go back to `restore` if still in bypass.
    LeaseEnd {
        restore: Mode,
    },
    Done {
        request_id: u64,
        outcome: Outcome,
    },
    /// Ask the relay who is connected.
    ListGuests(oneshot::Sender<Vec<GuestStatus>>),
    /// End one guest's access, by id.
    Kick(String),
    /// Close the share to new guests, or open it again.
    Lock(bool),
    Stop,
}

/// The channels a link reports to.
pub(crate) struct Supervisor {
    pub(crate) questions: mpsc::Sender<Question>,
    pub(crate) notes: mpsc::Sender<String>,
}

/// Where a share's guests reach it.
#[derive(Clone, Debug)]
pub(crate) enum Via {
    /// A tma relay at this URL, which sees the session in plain text.
    Relay(String),
    /// Sheprd's relays, end to end encrypted: these endpoints, or Sheprd's
    /// own list when there are none.
    Sheprd(Vec<String>),
}

pub(crate) struct Link {
    conn: Conn,
    pub(crate) join_link: String,
    /// What guests did, as the relay reports it.
    pub(crate) audit: AuditLog,
    mode: Mode,
    /// Guest list requests, answered by the relay in order.
    lists: VecDeque<oneshot::Sender<Vec<GuestStatus>>>,
    kicked: Kicked,
}

/// What a guest request handled in its own task needs from the link.
#[derive(Clone)]
struct Route {
    sink: Sink,
    events: mpsc::Sender<Event>,
    questions: mpsc::Sender<Question>,
    kicked: Kicked,
}

/// Open a session where guests can reach it.
pub(crate) async fn open(
    via: &Via,
    mode: Mode,
    ttl: Duration,
    size: TermSize,
    label: &str,
    view: View,
) -> anyhow::Result<Link> {
    let relay = match via {
        Via::Relay(relay) => relay.trim_end_matches('/'),
        Via::Sheprd(endpoints) => {
            let relays = e2e::choose_relays(endpoints).await?;
            let opened = tma_relay::local::open(mode, ttl, size, label, view);
            let (hosted, invite) = e2e::host(opened.session.clone(), relays).await?;
            return Ok(Link {
                conn: Conn::Local {
                    session: opened.session,
                    from_guests: opened.from_guests,
                    _hosted: hosted,
                },
                join_link: invite.to_string(),
                mode,
                lists: VecDeque::new(),
                kicked: Kicked::default(),
                audit: AuditLog::default(),
            });
        },
    };
    let mut socket = connect(relay).await?;
    let open = HostMessage::Open {
        mode,
        ttl_secs: ttl.as_secs(),
        size,
        label: label.to_owned(),
        view,
    };
    send(&mut socket, &open).await?;
    let join_path = match socket.next().await {
        Some(Ok(Message::Text(text))) => match serde_json::from_str(&text)? {
            RelayMessage::Opened { join_path, .. } => join_path,
            RelayMessage::Error { message } => bail!("relay refused the session: {message}"),
            other => bail!("unexpected first message from relay: {other:?}"),
        },
        other => bail!("relay closed before opening the session: {other:?}"),
    };
    Ok(Link {
        conn: Conn::Relay(Box::new(socket)),
        join_link: format!("{relay}{join_path}"),
        audit: AuditLog::default(),
        mode,
        lists: VecDeque::new(),
        kicked: Kicked::default(),
    })
}

/// Reach the relay. With nothing listening on a loopback relay address,
/// start a relay there first: sharing on this machine needs no setup.
async fn connect(relay: &str) -> anyhow::Result<Socket> {
    let ws_url = websocket_url(relay)?;
    let config = WebSocketConfig::default().max_message_size(Some(MAX_FRAME_BYTES));
    let attempt = || tokio_tungstenite::connect_async_with_config(&ws_url, Some(config), false);
    match attempt().await {
        Ok((socket, _)) => return Ok(socket),
        // The relay answered, and said no: a limit, most likely.
        Err(tokio_tungstenite::tungstenite::Error::Http(response)) => {
            bail!("{}", refusal(&response))
        },
        Err(error) if loopback_listen_address(relay).is_none() => {
            return Err(error).with_context(|| format!("could not reach the relay at {relay}"));
        },
        Err(_) => {},
    }
    let listen = loopback_listen_address(relay).context("not a loopback relay")?;
    std::process::Command::new(std::env::current_exe()?)
        .args(["relay", "--listen", &listen])
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .context("could not start a local relay")?;
    for _ in 0..50 {
        tokio::time::sleep(Duration::from_millis(100)).await;
        if let Ok((socket, _)) = attempt().await {
            return Ok(socket);
        }
    }
    bail!("started a local relay on {listen}, but it did not answer")
}

/// Check that a relay answers on its host WebSocket, without opening a
/// session or starting a local relay.
pub(crate) async fn probe(relay: &str) -> anyhow::Result<()> {
    let ws_url = websocket_url(relay.trim_end_matches('/'))?;
    let (mut socket, _) = tokio_tungstenite::connect_async(&ws_url).await?;
    let _ = socket.close(None).await;
    Ok(())
}

/// Whether a relay URL is one `tma share` and `tma mcp` start on demand.
pub(crate) fn starts_on_demand(relay: &str) -> bool {
    loopback_listen_address(relay.trim_end_matches('/')).is_some()
}

/// What a relay that refused the connection said, safe to print.
fn refusal(response: &tokio_tungstenite::tungstenite::http::Response<Option<Vec<u8>>>) -> String {
    let body = response
        .body()
        .as_deref()
        .map(|body| printable(String::from_utf8_lossy(body).trim(), 200))
        .unwrap_or_default();
    let retry = response
        .headers()
        .get("retry-after")
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.parse::<u64>().ok())
        .map(|secs| format!(", retry in {secs} s"))
        .unwrap_or_default();
    format!(
        "the relay refused the session ({}{retry}): {body}",
        response.status()
    )
}

/// `host:port` for an `http://` relay on this machine.
fn loopback_listen_address(relay: &str) -> Option<String> {
    let rest = relay.strip_prefix("http://")?;
    let authority = rest.split('/').next()?;
    let (host, port) = authority.rsplit_once(':')?;
    port.parse::<u16>().ok()?;
    matches!(host, "127.0.0.1" | "localhost" | "[::1]").then(|| authority.to_owned())
}

async fn send(socket: &mut Socket, message: &HostMessage) -> anyhow::Result<()> {
    socket
        .send(Message::Text(serde_json::to_string(message)?.into()))
        .await?;
    Ok(())
}

impl Link {
    /// Serve the session until `Event::Stop`, the relay closes, or a revoke.
    pub(crate) async fn run(
        mut self,
        mut events: mpsc::Receiver<Event>,
        events_tx: mpsc::Sender<Event>,
        sink: Sink,
        supervisor: Supervisor,
    ) -> anyhow::Result<()> {
        loop {
            tokio::select! {
                event = events.recv() => {
                    let Some(event) = event else { break };
                    if !self.on_event(event, &events_tx, &supervisor).await? {
                        break;
                    }
                },
                incoming = self.conn.recv() => match incoming {
                    Some(message) => {
                        self.on_relay(message, &events_tx, &sink, &supervisor).await?;
                    },
                    None => {
                        let _ = supervisor.notes.try_send(self.conn.ended().into());
                        break;
                    },
                },
            }
        }
        self.conn.close().await;
        Ok(())
    }

    async fn set_mode(&mut self, mode: Mode, supervisor: &Supervisor) -> anyhow::Result<()> {
        self.mode = mode;
        self.conn.send(&HostMessage::SetMode { mode }).await?;
        let _ = supervisor
            .notes
            .try_send(format!("guests are now in mode {mode}"));
        Ok(())
    }

    /// Returns `false` when the share should end.
    async fn on_event(
        &mut self,
        event: Event,
        events_tx: &mpsc::Sender<Event>,
        supervisor: &Supervisor,
    ) -> anyhow::Result<bool> {
        match event {
            Event::Output(bytes) => self.conn.output(bytes).await?,
            Event::Conversation(text) => {
                self.conn.send(&HostMessage::Conversation { text }).await?;
            },
            Event::Resize(size) => self.conn.send(&HostMessage::Resize { size }).await?,
            Event::CycleMode => self.set_mode(self.mode.next(), supervisor).await?,
            Event::SetMode(mode) => {
                if mode == Mode::Bypass && self.mode != Mode::Bypass {
                    let restore = self.mode;
                    let events_tx = events_tx.clone();
                    tokio::spawn(async move {
                        tokio::time::sleep(BYPASS_LEASE).await;
                        let _ = events_tx.send(Event::LeaseEnd { restore }).await;
                    });
                }
                self.set_mode(mode, supervisor).await?;
            },
            Event::LeaseEnd { restore } => {
                if self.mode == Mode::Bypass {
                    self.set_mode(restore, supervisor).await?;
                }
            },
            Event::Done {
                request_id,
                outcome,
            } => {
                self.conn
                    .send(&HostMessage::Done {
                        request_id,
                        outcome,
                    })
                    .await?;
            },
            Event::ListGuests(reply) => {
                self.lists.push_back(reply);
                self.conn.send(&HostMessage::ListGuests).await?;
            },
            Event::Kick(guest) => {
                self.kicked.insert(guest.clone());
                self.conn.send(&HostMessage::Kick { guest }).await?;
            },
            Event::Lock(locked) => {
                self.conn.send(&HostMessage::Lock { locked }).await?;
                let note = if locked {
                    "the share is closed to new guests"
                } else {
                    "the share is open to new guests again"
                };
                let _ = supervisor.notes.try_send(note.into());
            },
            Event::Stop => return Ok(false),
        }
        Ok(true)
    }

    async fn on_relay(
        &mut self,
        message: RelayMessage,
        events_tx: &mpsc::Sender<Event>,
        sink: &Sink,
        supervisor: &Supervisor,
    ) -> anyhow::Result<()> {
        match message {
            RelayMessage::Input {
                request_id,
                input,
                guest,
            } => {
                if !sink.accepts(&input) {
                    return self.done(request_id, Outcome::Unsupported).await;
                }
                let action = Action::SendInput {
                    input: input.clone(),
                };
                let decision = self.mode.decide(&action);
                if decision == Decision::Deny {
                    return self.done(request_id, Outcome::NotAllowed).await;
                }
                let route = Route {
                    sink: sink.clone(),
                    events: events_tx.clone(),
                    questions: supervisor.questions.clone(),
                    kicked: self.kicked.clone(),
                };
                tokio::spawn(route.run(request_id, decision, guest, input));
            },
            RelayMessage::ModeRequest {
                request_id,
                mode,
                guest,
            } => {
                if mode <= self.mode {
                    return self.done(request_id, Outcome::Done).await;
                }
                let who = guests::who(guest.as_ref());
                let answer = ask(&supervisor.questions, format!("{who} asks for mode {mode}"));
                let events_tx = events_tx.clone();
                let kicked = self.kicked.clone();
                tokio::spawn(async move {
                    match unless_kicked(answer.await, &kicked, guest.as_ref()) {
                        Answer::Once => {
                            let _ = events_tx.send(Event::SetMode(mode)).await;
                            let _ = events_tx
                                .send(Event::Done {
                                    request_id,
                                    outcome: Outcome::Done,
                                })
                                .await;
                        },
                        other => finish(request_id, other, &events_tx).await,
                    }
                });
            },
            RelayMessage::GuestNote { text, guest } => {
                let who = guests::who(guest.as_ref());
                let _ = supervisor
                    .notes
                    .try_send(format!("{who} says: {}", printable(&text, 200)));
            },
            RelayMessage::GuestChanged { guest, change } => {
                let who = guests::who(Some(&guest));
                let what = match change {
                    GuestChange::Joined => "joined",
                    GuestChange::Renamed => "renamed itself",
                    GuestChange::Left => "left",
                };
                let _ = supervisor.notes.try_send(format!("{who} {what}"));
            },
            RelayMessage::Guests { guests } => {
                if let Some(reply) = self.lists.pop_front() {
                    let _ = reply.send(guests);
                }
            },
            RelayMessage::Audit { entry } => {
                if let Some(note) = self.audit.push(entry) {
                    let _ = supervisor.notes.try_send(note);
                }
            },
            RelayMessage::Error { message } => {
                let _ = supervisor
                    .notes
                    .try_send(format!("relay says: {}", printable(&message, 200)));
            },
            RelayMessage::Opened { .. } => {},
        }
        Ok(())
    }

    async fn done(&mut self, request_id: u64, outcome: Outcome) -> anyhow::Result<()> {
        self.conn
            .send(&HostMessage::Done {
                request_id,
                outcome,
            })
            .await
    }
}

/// Ask the supervisor; resolves to `Unavailable` if nobody can answer.
fn ask(questions: &mpsc::Sender<Question>, text: String) -> impl Future<Output = Answer> + use<> {
    let (reply, answer) = oneshot::channel();
    let sent = questions.try_send(Question { text, reply }).is_ok();
    async move {
        if !sent {
            return Answer::Unavailable;
        }
        answer.await.unwrap_or(Answer::Unavailable)
    }
}

/// A yes to a guest kicked while the question waited becomes a no: the
/// mode applies to every guest, so a kicked guest's request must not
/// raise it.
fn unless_kicked(answer: Answer, kicked: &Kicked, guest: Option<&Guest>) -> Answer {
    if answer == Answer::Once && kicked.contains(guest) {
        Answer::Deny
    } else {
        answer
    }
}

async fn finish(request_id: u64, answer: Answer, events_tx: &mpsc::Sender<Event>) {
    let outcome = match answer {
        Answer::Unavailable => Outcome::NoSupervisor,
        _ => Outcome::Denied,
    };
    let _ = events_tx
        .send(Event::Done {
            request_id,
            outcome,
        })
        .await;
    if answer == Answer::Revoke {
        let _ = events_tx.send(Event::Stop).await;
    }
}

impl Route {
    /// Decide where a guest's input goes, wait for whoever approves it,
    /// and deliver it. `decision` is the host's, already not `Deny`.
    async fn run(self, request_id: u64, decision: Decision, guest: Option<Guest>, input: Input) {
        // A Sheprd chat asks the person itself, on desktop and phone, for
        // every guest prompt: its approval stands in for tma's supervisor.
        // An older chat answers `unsupported`, and tma's own approval runs.
        if let (Sink::Sheprd(chat), Input::Prompt { text }) = (&self.sink, &input)
            && chat.takes_guests()
            && let Some(outcome) = guests::to_sheprd(chat, guest.as_ref(), text, &self.kicked).await
        {
            return self.done(request_id, outcome).await;
        }
        if decision == Decision::AskSupervisor {
            // The supervisor must see exactly what they approve: never a
            // shortened version.
            let Some(description) = describe(&guests::who(guest.as_ref()), &input) else {
                return self.done(request_id, Outcome::TooLong).await;
            };
            let answer = ask(&self.questions, description).await;
            if answer != Answer::Once {
                return finish(request_id, answer, &self.events).await;
            }
        }
        let outcome = if self.kicked.contains(guest.as_ref()) {
            Outcome::Denied
        } else if self.sink.deliver(&input).await.is_ok() {
            Outcome::Done
        } else {
            Outcome::Failed
        };
        self.done(request_id, outcome).await;
    }

    async fn done(&self, request_id: u64, outcome: Outcome) {
        let _ = self
            .events
            .send(Event::Done {
                request_id,
                outcome,
            })
            .await;
    }
}

/// Longest description the supervisor is asked to review, in characters.
/// It wraps over a few rows of the approval bar.
pub(crate) const REVIEW_LIMIT: usize = 300;

/// A terminal-safe description of guest input, complete or not at all:
/// input too long to show in full is never described in part.
pub(crate) fn describe(who: &str, input: &Input) -> Option<String> {
    let text = match input {
        Input::Prompt { text } => format!("send prompt \"{}\"", escaped(text)),
        Input::Interrupt => "interrupt the agent (Escape)".into(),
        Input::Keys { keys } => {
            let keys: Vec<String> = keys.iter().map(ToString::to_string).collect();
            format!("press keys {}", escaped(&keys.join(" ")))
        },
    };
    let question = format!("{who} wants to {text}");
    (question.len() <= REVIEW_LIMIT).then_some(question)
}

/// Guest-controlled text made safe to print in the host's terminal, cut
/// to `max_chars` with a mark. For notes only: questions use [`escaped`]
/// whole, after [`describe`] checked their length.
pub(crate) fn printable(text: &str, max_chars: usize) -> String {
    let mut out: String = escaped(text).chars().take(max_chars).collect();
    if out.len() < escaped(text).len() {
        out.push('…');
    }
    out
}

/// Only printable ASCII is shown as is; every other character is escaped
/// (`\n`, `\u{202e}`). So what the supervisor reads is exactly what the
/// guest sent, one column per character: no invisible, combining, wide,
/// or text-direction character can hide or reorder anything.
pub(crate) fn escaped(text: &str) -> String {
    let mut out = String::new();
    for c in text.chars() {
        match c {
            ' '..='~' => out.push(c),
            '\n' | '\r' | '\t' => out.extend(c.escape_default()),
            _ => out.extend(c.escape_unicode()),
        }
    }
    out
}

fn websocket_url(relay: &str) -> anyhow::Result<String> {
    let rest = if let Some(rest) = relay.strip_prefix("https://") {
        format!("wss://{rest}")
    } else if let Some(rest) = relay.strip_prefix("http://") {
        format!("ws://{rest}")
    } else {
        bail!("relay must be an http:// or https:// URL, got `{relay}`");
    };
    Ok(format!("{rest}{HOST_PATH}"))
}

#[cfg(test)]
mod tests {
    use tma_protocol::Key;

    use super::*;

    #[test]
    fn relay_urls_map_to_websockets() -> anyhow::Result<()> {
        assert_eq!(
            websocket_url("http://127.0.0.1:7878")?,
            "ws://127.0.0.1:7878/host"
        );
        assert_eq!(
            websocket_url("https://tma.example")?,
            "wss://tma.example/host"
        );
        assert!(websocket_url("tma.example").is_err());
        Ok(())
    }

    #[test]
    fn refusals_show_status_and_retry() -> anyhow::Result<()> {
        let response = tokio_tungstenite::tungstenite::http::Response::builder()
            .status(429)
            .header("retry-after", "20")
            .body(Some(
                b"too many sessions opened from your address\x1b[2J".to_vec(),
            ))?;
        assert_eq!(
            refusal(&response),
            "the relay refused the session (429 Too Many Requests, retry in 20 s): \
             too many sessions opened from your address\\u{1b}[2J"
        );
        Ok(())
    }

    #[test]
    fn only_loopback_relays_start_on_demand() {
        assert_eq!(
            loopback_listen_address("http://127.0.0.1:7878").as_deref(),
            Some("127.0.0.1:7878")
        );
        assert_eq!(
            loopback_listen_address("http://localhost:9000/").as_deref(),
            Some("localhost:9000")
        );
        assert_eq!(loopback_listen_address("https://127.0.0.1:7878"), None);
        assert_eq!(loopback_listen_address("http://relay.example:7878"), None);
    }

    #[test]
    fn guest_text_cannot_drive_the_host_terminal() {
        let shown = printable("hi\x1b[2J\r\u{9b}31m\u{202e}cba", 100);
        assert!(!shown.chars().any(char::is_control), "{shown:?}");
        assert!(shown.contains("\\u{202e}"), "{shown:?}");
        // Wide, combining, and tag characters are escaped too.
        let shown = printable("ｗ\u{301}\u{e0041}é", 100);
        assert!(shown.is_ascii(), "{shown:?}");
        assert_eq!(printable("abcdef", 3), "abc…");
        assert_eq!(printable("abc", 3), "abc");
    }

    #[test]
    fn long_input_is_refused_not_shortened() {
        let short = Input::Prompt {
            text: "a".repeat(200),
        };
        assert!(describe("guest", &short).is_some_and(|text| text.contains(&"a".repeat(200))));
        let long = Input::Prompt {
            text: format!("{}; rm -rf ~", "a".repeat(400)),
        };
        assert_eq!(describe("guest", &long), None);
    }

    /// A route to a fake Sheprd chat answering `answer`, with the
    /// supervisor's questions and the outcomes it reports.
    fn sheprd_route(
        answer: Option<sheprd_chat_protocol::Rejection>,
    ) -> anyhow::Result<(
        Route,
        mpsc::Receiver<Question>,
        mpsc::Receiver<Event>,
        std::sync::mpsc::Receiver<sheprd_chat_protocol::Command>,
    )> {
        let (chat, commands) = crate::sheprd::fake_chat(answer)?;
        let (questions, asked) = mpsc::channel(4);
        let (events, reported) = mpsc::channel(4);
        let route = Route {
            sink: Sink::Sheprd(chat),
            events,
            questions,
            kicked: Kicked::default(),
        };
        Ok((route, asked, reported, commands))
    }

    fn alex() -> Guest {
        Guest {
            id: "g1".into(),
            name: "Alex".into(),
            client: "codex".into(),
        }
    }

    fn prompt(text: &str) -> Input {
        Input::Prompt { text: text.into() }
    }

    async fn outcome(reported: &mut mpsc::Receiver<Event>) -> Option<Outcome> {
        match reported.recv().await {
            Some(Event::Done { outcome, .. }) => Some(outcome),
            _ => None,
        }
    }

    #[tokio::test]
    async fn sheprd_approves_guest_prompts_instead_of_tma() -> anyhow::Result<()> {
        let (route, mut asked, mut reported, commands) = sheprd_route(None)?;
        let ask = Decision::AskSupervisor;
        route.run(1, ask, Some(alex()), prompt("add a test")).await;
        assert_eq!(outcome(&mut reported).await, Some(Outcome::Done));
        assert!(asked.try_recv().is_err(), "tma's supervisor was asked too");
        assert!(matches!(
            commands.try_recv(),
            Ok(sheprd_chat_protocol::Command::GuestPrompt { .. })
        ));
        Ok(())
    }

    #[tokio::test]
    async fn kicked_guests_prompts_never_reach_sheprd() -> anyhow::Result<()> {
        let (route, _asked, mut reported, commands) = sheprd_route(None)?;
        route.kicked.insert("g1".into());
        route
            .run(1, Decision::Allow, Some(alex()), prompt("hi"))
            .await;
        assert_eq!(outcome(&mut reported).await, Some(Outcome::Denied));
        assert!(commands.try_recv().is_err());
        Ok(())
    }

    #[tokio::test]
    async fn older_sheprd_falls_back_to_tma_approval() -> anyhow::Result<()> {
        use sheprd_chat_protocol::Rejection;
        let (route, mut asked, mut reported, _commands) =
            sheprd_route(Some(Rejection::Unsupported))?;
        let run = tokio::spawn(route.run(1, Decision::AskSupervisor, Some(alex()), prompt("hi")));
        let question = asked
            .recv()
            .await
            .context("tma's supervisor was not asked")?;
        assert_eq!(
            question.text,
            "guest Alex (codex, g1) wants to send prompt \"hi\""
        );
        let _ = question.reply.send(Answer::Deny);
        run.await?;
        assert_eq!(outcome(&mut reported).await, Some(Outcome::Denied));
        Ok(())
    }

    #[test]
    fn kicked_guests_cannot_be_granted_a_mode() {
        let kicked = Kicked::default();
        let alex = alex();
        assert_eq!(
            unless_kicked(Answer::Once, &kicked, Some(&alex)),
            Answer::Once
        );
        kicked.insert("g1".into());
        assert_eq!(
            unless_kicked(Answer::Once, &kicked, Some(&alex)),
            Answer::Deny
        );
        assert_eq!(
            unless_kicked(Answer::Revoke, &kicked, Some(&alex)),
            Answer::Revoke
        );
    }

    #[test]
    fn descriptions_name_the_keys() {
        let input = Input::Keys {
            keys: vec![Key::Char('1'), Key::Enter],
        };
        assert_eq!(
            describe("guest", &input).as_deref(),
            Some("guest wants to press keys '1' enter")
        );
    }
}
