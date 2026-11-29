//! The host's link to the relay, shared by `tma share` and `tma mcp`.
//!
//! The host is the authority on what guests may do: every request from the
//! relay is checked against the host's own mode, then against what the
//! host's surfaces can show (`tma_protocol::visibility`): nothing reaches
//! the agent unless the person saw it first, on the overlay, the
//! `tma approve` pane, or their harness's own dialog (`surface`).

use std::{collections::VecDeque, path::PathBuf, time::Duration};

use anyhow::{Context, bail};
use futures_util::{SinkExt, StreamExt};
use tma_protocol::{
    Action, Decision, Input, Mode,
    guest::{Guest, GuestStatus},
    visibility::{self, Gate},
    wire::{
        Delivery, GuestChange, HOST_PATH, HostMessage, MAX_FRAME_BYTES, Outcome, RelayMessage,
        TermSize, View,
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
    recording::{Entry, Recorder, Store},
    sink::Sink,
    surface::{Asked, Request, Supervisor},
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

/// A note for a channel surface, safe to print. With `shown`, the surface
/// answers whether it really showed it whole: guest input the mode allows
/// is delivered only on a yes.
pub(crate) struct Note {
    pub(crate) text: String,
    pub(crate) shown: Option<oneshot::Sender<bool>>,
}

impl Note {
    pub(crate) fn plain(text: String) -> Self {
        Self { text, shown: None }
    }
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
        delivery: Delivery,
    },
    /// Ask the relay who is connected.
    ListGuests(oneshot::Sender<Vec<GuestStatus>>),
    /// End one guest's access, by id.
    Kick(String),
    /// Close the share to new guests, or open it again.
    Lock(bool),
    Stop,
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
    /// Where what guests are sent, and what they do, is recorded.
    recorder: Option<Recorder>,
    pub(crate) recording: Option<PathBuf>,
    /// Old recordings removed to make room for this one, to tell the host.
    made_room: Vec<String>,
}

/// What a guest request handled in its own task needs from the link.
#[derive(Clone)]
struct Route {
    sink: Sink,
    events: mpsc::Sender<Event>,
    supervisor: Supervisor,
    kicked: Kicked,
}

/// Open a session where guests can reach it. With `record`, a recording
/// starts there first (a share that cannot record does not open), and the
/// session opens only where guests are told it is recorded.
pub(crate) async fn open(
    via: &Via,
    mode: Mode,
    ttl: Duration,
    size: TermSize,
    label: &str,
    view: View,
    record: Option<Store>,
) -> anyhow::Result<Link> {
    let recorder = match &record {
        Some(store) => Some(
            Recorder::create(store, label, view, size)
                .await
                .context("could not start recording")?,
        ),
        None => None,
    };
    let recording = recorder.as_ref().map(|recorder| recorder.path().to_owned());
    let opened = open_session(via, mode, ttl, size, label, view, recorder.is_some()).await;
    let (conn, join_link) = match opened {
        Ok(opened) => opened,
        Err(error) => {
            if let Some(recorder) = recorder {
                recorder.discard().await;
            }
            return Err(error);
        },
    };
    // Only a share that opened makes room: one that did not records
    // nothing, so it removes nothing either.
    let made_room = match (&record, &recording) {
        (Some(store), Some(path)) => store.make_room(path).unwrap_or_else(|error| {
            tracing::warn!("could not remove old recordings: {error:#}");
            Vec::new()
        }),
        _ => Vec::new(),
    };
    Ok(Link {
        conn,
        join_link,
        audit: AuditLog::default(),
        mode,
        lists: VecDeque::new(),
        kicked: Kicked::default(),
        recorder,
        recording,
        made_room,
    })
}

/// The connection to guests, and the join link.
async fn open_session(
    via: &Via,
    mode: Mode,
    ttl: Duration,
    size: TermSize,
    label: &str,
    view: View,
    record: bool,
) -> anyhow::Result<(Conn, String)> {
    let relay = match via {
        Via::Relay(relay) => relay.trim_end_matches('/'),
        Via::Sheprd(endpoints) => {
            let relays = e2e::choose_relays(endpoints).await?;
            let opened = open_local(mode, ttl, size, label, view, record);
            let (hosted, invite) = e2e::host(opened.session.clone(), relays).await?;
            let conn = Conn::Local {
                session: opened.session,
                from_guests: opened.from_guests,
                _hosted: hosted,
            };
            return Ok((conn, invite.to_string()));
        },
    };
    let mut socket = connect(relay).await?;
    let open = HostMessage::Open {
        mode,
        ttl_secs: ttl.as_secs(),
        size,
        label: label.to_owned(),
        view,
        recorded: record,
    };
    send(&mut socket, &open).await?;
    let join_path = match socket.next().await {
        Some(Ok(Message::Text(text))) => match serde_json::from_str(&text)? {
            RelayMessage::Opened {
                join_path,
                recorded,
                ..
            } => {
                // A relay that predates recording ignores the flag and
                // never tells guests: recording there would be silent.
                if record && !recorded {
                    let _ = socket.close(None).await;
                    bail!(NOT_TOLD);
                }
                join_path
            },
            RelayMessage::Error { message } => bail!("relay refused the session: {message}"),
            other => bail!("unexpected first message from relay: {other:?}"),
        },
        other => bail!("relay closed before opening the session: {other:?}"),
    };
    Ok((Conn::Relay(Box::new(socket)), format!("{relay}{join_path}")))
}

/// A session served end to end, from this process: with `record`, it
/// tells its guests so itself, as no relay confirms it on this path.
fn open_local(
    mode: Mode,
    ttl: Duration,
    size: TermSize,
    label: &str,
    view: View,
    record: bool,
) -> tma_relay::local::Opened {
    let opened = tma_relay::local::open(mode, ttl, size, label, view);
    opened.session.set_recorded(record);
    opened
}

/// Why a recorded share did not open on an older relay.
pub(crate) const NOT_TOLD: &str = "this relay cannot tell guests the share is recorded (it \
     predates recording), so the share did not open: update the relay, or share without \
     recording";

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
        if !self.made_room.is_empty() {
            supervisor.note(format!(
                "removed {} old recording(s) to make room: {}",
                self.made_room.len(),
                std::mem::take(&mut self.made_room).join(", ")
            ));
        }
        let served = self
            .serve(&mut events, &events_tx, &sink, &supervisor)
            .await;
        // However the share ended, the recording keeps its tail.
        self.record(Entry::Event("the share ended"), &supervisor)
            .await;
        if let Some(recorder) = self.recorder.as_mut() {
            recorder.finish().await;
        }
        self.conn.close().await;
        served
    }

    async fn serve(
        &mut self,
        events: &mut mpsc::Receiver<Event>,
        events_tx: &mpsc::Sender<Event>,
        sink: &Sink,
        supervisor: &Supervisor,
    ) -> anyhow::Result<()> {
        loop {
            tokio::select! {
                event = events.recv() => {
                    let Some(event) = event else { break };
                    if !self.on_event(event, events_tx, supervisor).await? {
                        break;
                    }
                },
                incoming = self.conn.recv() => match incoming {
                    Some(message) => {
                        self.on_relay(message, events_tx, sink, supervisor).await?;
                    },
                    None => {
                        let ended = self.conn.ended();
                        self.note(ended, supervisor).await;
                        break;
                    },
                },
            }
        }
        Ok(())
    }

    /// Record `entry` when recording. A recording that stops says so to
    /// the supervisor; the share goes on.
    async fn record(&mut self, entry: Entry<'_>, supervisor: &Supervisor) {
        let Some(recorder) = self.recorder.as_mut() else {
            return;
        };
        if let Some(note) = recorder.write(entry).await {
            supervisor.note(note);
        }
    }

    /// Tell the supervisor, and record it.
    async fn note(&mut self, text: impl Into<String>, supervisor: &Supervisor) {
        let text = text.into();
        self.record(Entry::Event(&text), supervisor).await;
        supervisor.note(text);
    }

    async fn set_mode(&mut self, mode: Mode, supervisor: &Supervisor) -> anyhow::Result<()> {
        self.mode = mode;
        self.conn.send(&HostMessage::SetMode { mode }).await?;
        self.note(format!("guests are now in mode {mode}"), supervisor)
            .await;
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
            Event::Output(bytes) => {
                self.record(Entry::Output(&bytes), supervisor).await;
                self.conn.output(bytes).await?;
            },
            Event::Conversation(text) => {
                self.record(Entry::Conversation(&text), supervisor).await;
                self.conn.send(&HostMessage::Conversation { text }).await?;
            },
            Event::Resize(size) => {
                self.record(Entry::Resize(size), supervisor).await;
                self.conn.send(&HostMessage::Resize { size }).await?;
            },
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
                delivery,
            } => {
                self.record_outcome(request_id, outcome, supervisor).await;
                self.conn
                    .send(&HostMessage::Done {
                        request_id,
                        outcome,
                        delivery,
                    })
                    .await?;
            },
            Event::ListGuests(reply) => {
                self.lists.push_back(reply);
                self.conn.send(&HostMessage::ListGuests).await?;
            },
            Event::Kick(guest) => {
                let text = format!("the host removed guest {}", printable(&guest, 40));
                self.record(Entry::Event(&text), supervisor).await;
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
                self.note(note, supervisor).await;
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
                let asks = recorded_request(&guests::who(guest.as_ref()), request_id, &input);
                self.record(Entry::Event(&asks), supervisor).await;
                if !sink.accepts(&input) {
                    return self
                        .done(request_id, Outcome::Unsupported, supervisor)
                        .await;
                }
                let action = Action::SendInput {
                    input: input.clone(),
                };
                let decision = self.mode.decide(&action);
                if decision == Decision::Deny {
                    return self.done(request_id, Outcome::NotAllowed, supervisor).await;
                }
                let route = Route {
                    sink: sink.clone(),
                    events: events_tx.clone(),
                    supervisor: supervisor.clone(),
                    kicked: self.kicked.clone(),
                };
                tokio::spawn(route.run(request_id, decision, guest, input));
            },
            RelayMessage::ModeRequest {
                request_id,
                mode,
                guest,
            } => {
                let asks = format!(
                    "{} request {request_id}: mode {mode}",
                    guests::who(guest.as_ref())
                );
                self.record(Entry::Event(&asks), supervisor).await;
                if mode <= self.mode {
                    return self.done(request_id, Outcome::Done, supervisor).await;
                }
                let answer = supervisor.ask(&Asked {
                    who: guests::who(guest.as_ref()),
                    request: Request::Mode(mode),
                });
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
                                    delivery: Delivery::Session,
                                })
                                .await;
                        },
                        other => finish(request_id, other, &events_tx).await,
                    }
                });
            },
            RelayMessage::GuestNote { text, guest } => {
                let who = guests::who(guest.as_ref());
                self.note(format!("{who} says: {}", printable(&text, 200)), supervisor)
                    .await;
            },
            RelayMessage::GuestChanged { guest, change } => {
                let who = guests::who(Some(&guest));
                let what = match change {
                    GuestChange::Joined => "joined",
                    GuestChange::Renamed => "renamed itself",
                    GuestChange::Left => "left",
                };
                self.note(format!("{who} {what}"), supervisor).await;
            },
            RelayMessage::Guests { guests } => {
                if let Some(reply) = self.lists.pop_front() {
                    let _ = reply.send(guests);
                }
            },
            RelayMessage::Audit { entry } => {
                if let Some(note) = self.audit.push(entry) {
                    self.note(note, supervisor).await;
                }
            },
            RelayMessage::Error { message } => {
                supervisor.note(format!("relay says: {}", printable(&message, 200)));
            },
            RelayMessage::Opened { .. } => {},
        }
        Ok(())
    }

    async fn done(
        &mut self,
        request_id: u64,
        outcome: Outcome,
        supervisor: &Supervisor,
    ) -> anyhow::Result<()> {
        self.record_outcome(request_id, outcome, supervisor).await;
        self.conn
            .send(&HostMessage::Done {
                request_id,
                outcome,
                delivery: Delivery::Session,
            })
            .await
    }
}

impl Link {
    async fn record_outcome(&mut self, request_id: u64, outcome: Outcome, supervisor: &Supervisor) {
        if self.recorder.is_none() {
            return;
        }
        let outcome = serde_json::to_value(outcome)
            .ok()
            .and_then(|value| value.as_str().map(str::to_owned))
            .unwrap_or_default();
        let text = format!("request {request_id}: {outcome}");
        self.record(Entry::Event(&text), supervisor).await;
    }
}

/// A guest request as the recording keeps it, escaped, and marked like
/// the person's question when it looks like a prompt injection: whoever
/// replays it later is warned too.
fn recorded_request(who: &str, request_id: u64, input: &Input) -> String {
    let asks = format!(
        "{who} request {request_id}: {}",
        printable(&what(input), REVIEW_LIMIT)
    );
    match tma_protocol::injection::warning(&input.injection_flags()) {
        Some(warning) => format!("WARNING {warning}: {asks}"),
        None => asks,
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
            delivery: Delivery::Session,
        })
        .await;
    if answer == Answer::Revoke {
        let _ = events_tx.send(Event::Stop).await;
    }
}

impl Route {
    /// Decide where a guest's input goes, show it or wait for whoever
    /// approves it, and deliver it. `decision` is the host's, already not
    /// `Deny`.
    async fn run(self, request_id: u64, decision: Decision, guest: Option<Guest>, input: Input) {
        // A Sheprd chat asks the person itself, on desktop and phone, for
        // every guest prompt: its approval stands in for tma's supervisor.
        // An older chat answers `unsupported`, and tma's own approval runs.
        let asked = Asked {
            who: guests::who(guest.as_ref()),
            request: Request::Input(input.clone()),
        };
        if let (Sink::Sheprd(chat), Input::Prompt { text }) = (&self.sink, &input)
            && chat.takes_guests()
        {
            // Sheprd's dialog is its own, so a flagged prompt is marked in
            // a note beside it.
            if let Some(warning) = asked.warning() {
                let who = &asked.who;
                self.supervisor.note(format!(
                    "WARNING {warning}: {who} sent Sheprd a prompt to approve"
                ));
            }
            if let Some(outcome) = guests::to_sheprd(chat, guest.as_ref(), text, &self.kicked).await
            {
                return self.done(request_id, outcome).await;
            }
        }
        // The person must see exactly what reaches the agent: never a
        // shortened version, so input too long to show whole is refused.
        let Some(delivering) = asked.delivering() else {
            return self.done(request_id, Outcome::TooLong).await;
        };
        let mut ask = match visibility::gate(decision, self.supervisor.reach()) {
            Gate::NotAllowed => return self.done(request_id, Outcome::NotAllowed).await,
            Gate::NoSurface => return self.done(request_id, Outcome::NoSupervisor).await,
            Gate::Ask => true,
            Gate::Show => false,
        };
        if !ask {
            if self.kicked.contains(guest.as_ref()) {
                return self.done(request_id, Outcome::Denied).await;
            }
            // Shown right before delivery, and only a surface's own word
            // that it showed it whole counts. Otherwise ask; with nothing
            // to ask either, nobody saw it, so it is refused.
            if !self.supervisor.show(&delivering).await {
                if !self.supervisor.reach().asks {
                    return self.done(request_id, Outcome::NoSupervisor).await;
                }
                ask = true;
            }
        }
        if ask {
            let answer = self.supervisor.ask(&asked).await;
            if answer != Answer::Once {
                return finish(request_id, answer, &self.events).await;
            }
        }
        if self.kicked.contains(guest.as_ref()) {
            return self.done(request_id, Outcome::Denied).await;
        }
        if self.sink.deliver(&input, &asked.who).await.is_err() {
            return self.done(request_id, Outcome::Failed).await;
        }
        self.answer(request_id, Outcome::Done, self.sink.delivery())
            .await;
    }

    async fn done(&self, request_id: u64, outcome: Outcome) {
        self.answer(request_id, outcome, Delivery::Session).await;
    }

    async fn answer(&self, request_id: u64, outcome: Outcome, delivery: Delivery) {
        let _ = self
            .events
            .send(Event::Done {
                request_id,
                outcome,
                delivery,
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
    let question = format!("{who} wants to {}", what(input));
    (question.len() <= REVIEW_LIMIT).then_some(question)
}

/// What guest input does, safe to print and whole: `send prompt "hi"`.
pub(crate) fn what(input: &Input) -> String {
    match input {
        Input::Prompt { text } => format!("send prompt \"{}\"", escaped(text)),
        Input::Interrupt => "interrupt the agent (Escape)".into(),
        Input::Keys { keys } => {
            let keys: Vec<String> = keys.iter().map(ToString::to_string).collect();
            format!("press keys {}", escaped(&keys.join(" ")))
        },
    }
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
mod tests;
