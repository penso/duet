//! The host's link to the relay, shared by `tma share` and `tma mcp`.
//!
//! The host is the authority on what guests may do: every request from the
//! relay is checked against the host's own mode, and anything that needs a
//! human goes to the supervisor (the overlay or the `tma approve` pane).

use std::time::Duration;

use anyhow::{Context, bail};
use futures_util::{SinkExt, StreamExt};
use tma_protocol::{
    Action, Decision, Input, Mode,
    wire::{HOST_PATH, HostMessage, MAX_FRAME_BYTES, Outcome, RelayMessage, TermSize, View},
};
use tokio::{
    net::TcpStream,
    sync::{mpsc, oneshot},
};
use tokio_tungstenite::{
    MaybeTlsStream, WebSocketStream,
    tungstenite::{Message, protocol::WebSocketConfig},
};

use crate::sink::Sink;

type Socket = WebSocketStream<MaybeTlsStream<TcpStream>>;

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
    Stop,
}

/// The channels a link reports to.
pub(crate) struct Supervisor {
    pub(crate) questions: mpsc::Sender<Question>,
    pub(crate) notes: mpsc::Sender<String>,
}

pub(crate) struct Link {
    socket: Socket,
    pub(crate) join_link: String,
    mode: Mode,
}

/// Open a session on the relay.
pub(crate) async fn open(
    relay: &str,
    mode: Mode,
    ttl: Duration,
    size: TermSize,
    label: &str,
    view: View,
) -> anyhow::Result<Link> {
    let relay = relay.trim_end_matches('/');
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
        socket,
        join_link: format!("{relay}{join_path}"),
        mode,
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
                incoming = self.socket.next() => match incoming {
                    Some(Ok(Message::Text(text))) => {
                        let Ok(message) = serde_json::from_str::<RelayMessage>(&text) else {
                            continue;
                        };
                        self.on_relay(message, &events_tx, &sink, &supervisor).await?;
                    },
                    Some(Ok(_)) => {},
                    Some(Err(_)) | None => {
                        let _ = supervisor.notes.try_send("relay connection lost; the share ended".into());
                        break;
                    },
                },
            }
        }
        let _ = self.socket.close(None).await;
        Ok(())
    }

    async fn set_mode(&mut self, mode: Mode, supervisor: &Supervisor) -> anyhow::Result<()> {
        self.mode = mode;
        send(&mut self.socket, &HostMessage::SetMode { mode }).await?;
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
            Event::Output(bytes) => self.socket.send(Message::Binary(bytes.into())).await?,
            Event::Conversation(text) => {
                send(&mut self.socket, &HostMessage::Conversation { text }).await?;
            },
            Event::Resize(size) => send(&mut self.socket, &HostMessage::Resize { size }).await?,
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
                send(
                    &mut self.socket,
                    &HostMessage::Done {
                        request_id,
                        outcome,
                    },
                )
                .await?;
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
            RelayMessage::Input { request_id, input } => {
                let action = Action::SendInput {
                    input: input.clone(),
                };
                if !sink.accepts(&input) {
                    return self.done(request_id, Outcome::Unsupported).await;
                }
                match self.mode.decide(&action) {
                    Decision::Deny => self.done(request_id, Outcome::NotAllowed).await?,
                    Decision::Allow => {
                        spawn_delivery(request_id, input, sink.clone(), events_tx.clone());
                    },
                    Decision::AskSupervisor => {
                        // The supervisor must see exactly what they approve:
                        // never a shortened version.
                        let Some(description) = describe(&input) else {
                            return self.done(request_id, Outcome::TooLong).await;
                        };
                        let answer = ask(supervisor, description);
                        let sink = sink.clone();
                        let events_tx = events_tx.clone();
                        tokio::spawn(async move {
                            match answer.await {
                                Answer::Once => {
                                    deliver(request_id, &input, &sink, &events_tx).await
                                },
                                other => finish(request_id, other, &events_tx).await,
                            }
                        });
                    },
                }
            },
            RelayMessage::ModeRequest { request_id, mode } => {
                if mode <= self.mode {
                    return self.done(request_id, Outcome::Done).await;
                }
                let answer = ask(supervisor, format!("guest asks for mode {mode}"));
                let events_tx = events_tx.clone();
                tokio::spawn(async move {
                    match answer.await {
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
            RelayMessage::GuestNote { text } => {
                let _ = supervisor
                    .notes
                    .try_send(format!("guest says: {}", printable(&text, 200)));
            },
            RelayMessage::Opened { .. } | RelayMessage::Error { .. } => {},
        }
        Ok(())
    }

    async fn done(&mut self, request_id: u64, outcome: Outcome) -> anyhow::Result<()> {
        send(
            &mut self.socket,
            &HostMessage::Done {
                request_id,
                outcome,
            },
        )
        .await
    }
}

/// Ask the supervisor; resolves to `Unavailable` if nobody can answer.
fn ask(supervisor: &Supervisor, text: String) -> impl Future<Output = Answer> + use<> {
    let (reply, answer) = oneshot::channel();
    let sent = supervisor
        .questions
        .try_send(Question { text, reply })
        .is_ok();
    async move {
        if !sent {
            return Answer::Unavailable;
        }
        answer.await.unwrap_or(Answer::Unavailable)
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

fn spawn_delivery(request_id: u64, input: Input, sink: Sink, events_tx: mpsc::Sender<Event>) {
    tokio::spawn(async move { deliver(request_id, &input, &sink, &events_tx).await });
}

async fn deliver(request_id: u64, input: &Input, sink: &Sink, events_tx: &mpsc::Sender<Event>) {
    let outcome = match sink.deliver(input).await {
        Ok(()) => Outcome::Done,
        Err(_) => Outcome::Failed,
    };
    let _ = events_tx
        .send(Event::Done {
            request_id,
            outcome,
        })
        .await;
}

/// Longest description the supervisor is asked to review, in characters.
/// It wraps over a few rows of the approval bar.
pub(crate) const REVIEW_LIMIT: usize = 300;

/// A terminal-safe description of guest input, complete or not at all:
/// input too long to show in full is never described in part.
pub(crate) fn describe(input: &Input) -> Option<String> {
    let text = match input {
        Input::Prompt { text } => format!("send prompt \"{}\"", escaped(text)),
        Input::Interrupt => "interrupt the agent (Escape)".into(),
        Input::Keys { keys } => {
            let keys: Vec<String> = keys.iter().map(ToString::to_string).collect();
            format!("press keys {}", escaped(&keys.join(" ")))
        },
    };
    let question = format!("guest wants to {text}");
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
        assert!(describe(&short).is_some_and(|text| text.contains(&"a".repeat(200))));
        let long = Input::Prompt {
            text: format!("{}; rm -rf ~", "a".repeat(400)),
        };
        assert_eq!(describe(&long), None);
    }

    #[test]
    fn descriptions_name_the_keys() {
        let input = Input::Keys {
            keys: vec![Key::Char('1'), Key::Enter],
        };
        assert_eq!(
            describe(&input).as_deref(),
            Some("guest wants to press keys '1' enter")
        );
    }
}
