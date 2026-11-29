//! The host's link to the relay, shared by `tma share` and `tma mcp`.
//!
//! The host is the authority on what guests may do: every request from the
//! relay is checked against the host's own mode, then against what the
//! host's surfaces can show (`tma_protocol::visibility`): nothing reaches
//! the agent unless the person saw it first, on the overlay, the
//! `tma approve` pane, or their harness's own dialog (`surface`).

use std::{collections::VecDeque, path::PathBuf, sync::Arc, time::Duration};

use tma_protocol::{
    Action, Decision, Input, Mode,
    guest::{Guest, GuestStatus, Role},
    visibility::{self, Gate},
    wire::{Delivery, GuestChange, HostMessage, Outcome, PageCommand, RelayMessage, TermSize},
};
use tokio::{
    net::TcpStream,
    sync::{mpsc, oneshot},
    time::Instant,
};
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream};

use crate::{
    audit::AuditLog,
    conn::Conn,
    guests::{self, Kicked},
    handoff::Then,
    page::Page,
    recording::{Entry, Recorder, events},
    reviews::{self, ReviewLog},
    rights::Rights,
    room::Room,
    sink::Sink,
    surface::{Asked, Request, Supervisor, Surface},
};

pub(crate) type Socket = WebSocketStream<MaybeTlsStream<TcpStream>>;

mod opening;
mod record;

pub(crate) use opening::{Offer, open, probe, starts_on_demand};
pub(crate) use record::Closer;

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
    /// Guests or the relay caused it (a room post, a join, an audit line),
    /// rather than the person or tma: the `tma share` bar queues these, so
    /// a flood of them never holds back the person's own notes.
    pub(crate) from_guest: bool,
}

impl Note {
    pub(crate) fn plain(text: String) -> Self {
        Self {
            text,
            shown: None,
            from_guest: false,
        }
    }

    pub(crate) fn from_guest(text: String) -> Self {
        Self {
            from_guest: true,
            ..Self::plain(text)
        }
    }
}

/// Things the local side and spawned tasks tell the link.
pub(crate) enum Event {
    Output(Vec<u8>),
    /// The whole conversation, for conversation shares, and whether its
    /// agent is done with its turn, when the source says.
    Conversation {
        text: String,
        idle: Option<bool>,
    },
    /// The agent finished a turn some other way: it posted an update.
    TurnEnded,
    Resize(TermSize),
    CycleMode,
    SetMode(Mode),
    /// A bypass lease ran out; go back to `restore` if still in bypass.
    LeaseEnd {
        restore: Mode,
    },
    /// Give one guest, by id, a mode of its own for `lasting` (or until
    /// changed), or put it back on the share's with `None`. `who` names
    /// it for the person, safe to print.
    GuestMode {
        guest: String,
        who: String,
        mode: Option<Mode>,
        lasting: Option<Duration>,
    },
    /// A guest's own mode ran out, unless `lease` was replaced since.
    GuestLeaseEnd {
        guest: String,
        who: String,
        lease: u64,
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
    /// The conversation the share shows now, for a handoff.
    Snapshot(oneshot::Sender<String>),
    /// Offer the person-approved handoff, then do `then` once it is taken.
    /// `kept` hears whether the relay kept it; a relay that predates
    /// handoffs never says.
    Handoff {
        guest: Option<String>,
        package: Box<tma_protocol::handoff::Package>,
        then: Then,
        kept: oneshot::Sender<bool>,
    },
    /// Post to the room as the host, text already checked.
    RoomPost(String),
    /// Stop a guest, by id, posting to the room, or let it again.
    RoomMute {
        guest: String,
        muted: bool,
    },
    /// Open the room to guests' posts, or close it.
    RoomOpen(bool),
    /// Deliver a review note the host chose to forward, once the person
    /// says yes: always asked.
    Forward {
        asked: Asked,
        reply: oneshot::Sender<(Outcome, Delivery)>,
    },
    /// A line for the recording, from a task the link spawned.
    Recorded(String),
    Stop,
}

/// Where a share's guests reach it.
#[derive(Clone, Debug)]
pub(crate) enum Via {
    /// A tma relay, which sees the session in plain text. With
    /// `host_page`, it also serves the person's private host page, and so
    /// can answer guest requests in their place.
    Relay { url: String, host_page: bool },
    /// Sheprd's relays, end to end encrypted: these endpoints, or Sheprd's
    /// own list when there are none.
    Sheprd(Vec<String>),
}

pub(crate) struct Link {
    conn: Conn,
    pub(crate) join_link: String,
    /// The reviewer link, when asked for: reviewers read and post reviews,
    /// never type.
    pub(crate) review_link: Option<String>,
    /// What reviewers said.
    pub(crate) reviews: ReviewLog,
    /// The private host page's link, from relays that serve one. A secret
    /// for the host only: never in the paste block, never logged.
    pub(crate) host_link: Option<String>,
    /// The host page, and what it sends the relay.
    page: Option<(Page, mpsc::Receiver<HostMessage>)>,
    /// What guests did, as the relay reports it.
    pub(crate) audit: AuditLog,
    /// The chat among the host and its guests.
    pub(crate) room: Room,
    /// The share's mode and each guest's own rights, budgets, and rules.
    pub(crate) rights: Rights,
    /// Guest list requests, answered by the relay in order.
    lists: VecDeque<oneshot::Sender<Vec<GuestStatus>>>,
    kicked: Kicked,
    /// The last conversation sent, for a handoff.
    conversation: String,
    /// What to do once the offered handoff is taken.
    after_handoff: Option<Then>,
    /// Waits for the relay to say it kept the handoff.
    offered: Option<oneshot::Sender<bool>>,
    /// Where what guests are sent, and what they do, is recorded.
    recorder: Option<Recorder>,
    pub(crate) recording: Option<PathBuf>,
    /// Old recordings removed to make room for this one, to tell the host.
    made_room: Vec<String>,
    /// When the link must stop sending and finish, once its share ends:
    /// see [`Link::closer`].
    close_by: Option<oneshot::Receiver<Instant>>,
    /// Whether the agent was done with its turn, as its source last said.
    idle: Option<bool>,
    /// Who also hears about guests joining and their notes, whole: a
    /// specialist's share waits there for its answer.
    watch: Option<mpsc::Sender<Watched>>,
}

/// What a share's watcher hears (see [`Link::watch`]).
#[derive(Debug)]
pub(crate) enum Watched {
    /// A guest joined: its id.
    Joined(String),
    /// A guest's `send_message` (the guest's id, when the relay names it),
    /// whole and not yet made safe to print.
    Note(Option<String>, String),
}

/// What a guest request handled in its own task needs from the link.
#[derive(Clone)]
struct Route {
    sink: Sink,
    events: mpsc::Sender<Event>,
    supervisor: Supervisor,
    kicked: Kicked,
}

impl Route {
    /// Handle a guest's input in its own task. The sink is bound to where
    /// the input can go as it arrives (`Sink::for_request`), and the task
    /// runs inside that binding's scope (`Sink::scoped`), so a surface
    /// asked about it knows it too (`tma acp`'s client dialog).
    fn spawn(self, request_id: u64, decision: Decision, guest: Option<Guest>, input: Input) {
        let sink = self.sink.for_request();
        let route = Self {
            sink: sink.clone(),
            ..self
        };
        tokio::spawn(sink.scoped(route.run(request_id, decision, guest, input)));
    }
}

/// A guest's input taken as the host takes it from the relay, through
/// [`Route::spawn`]: what it reports comes on `events`.
#[cfg(test)]
pub(crate) fn take_input(
    sink: Sink,
    supervisor: Supervisor,
    events: mpsc::Sender<Event>,
    decision: Decision,
    guest: Option<Guest>,
    input: Input,
) {
    let route = Route {
        sink,
        events,
        supervisor,
        kicked: Kicked::default(),
    };
    route.spawn(1, decision, guest, input);
}

impl Link {
    /// Also tell `to` when a guest joins or sends a note.
    pub(crate) fn watch(&mut self, to: mpsc::Sender<Watched>) {
        self.watch = Some(to);
    }

    fn tell_watcher(&self, watched: Watched) {
        if let Some(watch) = &self.watch {
            let _ = watch.try_send(watched);
        }
    }

    /// The host page as a surface, when the relay serves one: the
    /// supervisor's companion, asked alongside the other surfaces.
    pub(crate) fn page_surface(&self) -> Option<Arc<dyn Surface>> {
        self.page
            .as_ref()
            .map(|(page, _)| Arc::new(page.clone()) as Arc<dyn Surface>)
    }

    /// Serve the session until `Event::Stop`, the relay closes, or a revoke.
    pub(crate) async fn run(
        mut self,
        mut events: mpsc::Receiver<Event>,
        events_tx: mpsc::Sender<Event>,
        sink: Sink,
        supervisor: Supervisor,
    ) -> anyhow::Result<()> {
        self.tell_made_room(&supervisor);
        let close_by = self.close_by.take();
        // Past the deadline, stop at once, mid-send included: an agent's
        // last burst can keep a throttled relay busy far longer.
        let served = tokio::select! {
            biased;
            () = record::deadline(close_by) => None,
            served = self.serve(&mut events, &events_tx, &sink, &supervisor) => Some(served),
        };
        // However the share ended, the recording keeps its tail.
        self.finish_recording(served.as_ref(), &supervisor).await;
        self.conn.close().await;
        served.unwrap_or(Ok(()))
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
                    if !self.on_event(event, events_tx, sink, supervisor).await? {
                        break;
                    }
                },
                Some(message) = page_out(&mut self.page) => self.conn.send(&message).await?,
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

    async fn set_mode(&mut self, mode: Mode, supervisor: &Supervisor) -> anyhow::Result<()> {
        let lowered = mode < self.rights.share_mode();
        self.rights.set_share_mode(mode);
        self.conn.send(&HostMessage::SetMode { mode }).await?;
        self.note(format!("guests are now in mode {mode}"), supervisor)
            .await;
        // Lowering the share's mode lowers every guest above it too.
        if lowered {
            for guest in self.rights.cap(mode) {
                self.conn
                    .send(&HostMessage::GuestMode { guest, mode: None })
                    .await?;
            }
        }
        Ok(())
    }

    /// Returns `false` when the share should end.
    async fn on_event(
        &mut self,
        event: Event,
        events_tx: &mpsc::Sender<Event>,
        sink: &Sink,
        supervisor: &Supervisor,
    ) -> anyhow::Result<bool> {
        match event {
            Event::Output(bytes) => {
                self.record(Entry::Output(&bytes), supervisor).await;
                self.conn.output(bytes).await?;
            },
            Event::Conversation { text, idle } => {
                self.conversation.clone_from(&text);
                self.record(Entry::Conversation(&text), supervisor).await;
                self.conn.send(&HostMessage::Conversation { text }).await?;
                if turn_ended(self.idle, idle) {
                    self.conn.send(&HostMessage::TurnEnded).await?;
                }
                self.idle = idle.or(self.idle);
            },
            Event::TurnEnded => self.conn.send(&HostMessage::TurnEnded).await?,
            Event::Recorded(text) => self.record(Entry::Event(&text), supervisor).await,
            Event::Forward { asked, reply } => {
                let forwarding = events::forward(&asked);
                self.record(Entry::Event(&forwarding), supervisor).await;
                let (sink, supervisor) = (sink.clone(), supervisor.clone());
                let events_tx = events_tx.clone();
                tokio::spawn(async move {
                    let (outcome, delivery, answer) =
                        reviews::forward(&sink, &supervisor, &asked).await;
                    let _ = reply.send((outcome, delivery));
                    let forwarded = events::forwarded(outcome);
                    let _ = events_tx.send(Event::Recorded(forwarded)).await;
                    if answer == Answer::Revoke {
                        let _ = events_tx.send(Event::Stop).await;
                    }
                });
            },
            Event::Snapshot(reply) => {
                let _ = reply.send(self.conversation.clone());
            },
            Event::Handoff {
                guest,
                package,
                then,
                kept,
            } => {
                self.after_handoff = Some(then);
                self.offered = Some(kept);
                self.conn
                    .send(&HostMessage::Handoff { guest, package })
                    .await?;
            },
            Event::Resize(size) => {
                self.record(Entry::Resize(size), supervisor).await;
                self.conn.send(&HostMessage::Resize { size }).await?;
            },
            Event::CycleMode => {
                let next = self.rights.share_mode().next();
                self.set_mode(next, supervisor).await?;
            },
            Event::SetMode(mode) => {
                let current = self.rights.share_mode();
                if mode == Mode::Bypass && current != Mode::Bypass {
                    let restore = current;
                    let events_tx = events_tx.clone();
                    tokio::spawn(async move {
                        tokio::time::sleep(BYPASS_LEASE).await;
                        let _ = events_tx.send(Event::LeaseEnd { restore }).await;
                    });
                }
                self.set_mode(mode, supervisor).await?;
            },
            Event::LeaseEnd { restore } => {
                if self.rights.share_mode() == Mode::Bypass {
                    self.set_mode(restore, supervisor).await?;
                }
            },
            Event::GuestMode {
                guest,
                who,
                mode,
                lasting,
            } => {
                self.guest_mode(guest, who, mode, lasting, events_tx, supervisor)
                    .await?
            },
            Event::GuestLeaseEnd { guest, who, lease } => {
                self.guest_lease_end(guest, &who, lease, supervisor).await?;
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
                        refusal: None,
                    })
                    .await?;
            },
            Event::ListGuests(reply) => {
                self.lists.push_back(reply);
                self.conn.send(&HostMessage::ListGuests).await?;
            },
            Event::Kick(guest) => {
                self.rights.forget(&guest);
                let text = format!("the host removed guest {}", printable(&guest, 40));
                self.record(Entry::Event(&text), supervisor).await;
                self.kicked.insert(guest.clone());
                self.conn.send(&HostMessage::Kick { guest }).await?;
            },
            Event::Lock(locked) => {
                self.conn.send(&HostMessage::Lock { locked }).await?;
                self.rights.set_locked(locked);
                let note = if locked {
                    "the share is closed to new guests"
                } else {
                    "the share is open to new guests again"
                };
                self.note(note, supervisor).await;
            },
            Event::RoomPost(text) => self.conn.send(&HostMessage::RoomPost { text }).await?,
            Event::RoomMute { guest, muted } => {
                let note = format!(
                    "{} {} in the room",
                    escaped(&guest),
                    if muted { "muted" } else { "unmuted" }
                );
                self.conn
                    .send(&HostMessage::RoomMute { guest, muted })
                    .await?;
                self.note(note, supervisor).await;
            },
            Event::RoomOpen(open) => {
                self.conn.send(&HostMessage::RoomOpen { open }).await?;
                let note = if open {
                    "the room is open to guests' posts"
                } else {
                    "the room is closed: guests can read it, not post"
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
                let asks = events::request(&guests::who(guest.as_ref()), request_id, &input);
                self.record(Entry::Event(&asks), supervisor).await;
                if !sink.accepts(&input) {
                    return self
                        .done(request_id, Outcome::Unsupported, supervisor)
                        .await;
                }
                let now = std::time::Instant::now();
                if let Err(over) = self.rights.request(guest.as_ref(), now) {
                    return self
                        .over_rate(request_id, guest.as_ref(), over, supervisor)
                        .await;
                }
                let action = Action::SendInput {
                    input: input.clone(),
                };
                let decision = self
                    .rights
                    .mode_of(guest.as_ref(), now)
                    .decide_as(role_of(guest.as_ref()), &action);
                if decision == Decision::Deny {
                    return self.done(request_id, Outcome::NotAllowed, supervisor).await;
                }
                // The host's own rules and budgets, before anything is
                // shown or asked: refused here, the person is only told.
                if let Err(refusal) = self.rights.check(guest.as_ref(), &input) {
                    return self
                        .refused(request_id, guest.as_ref(), refusal, supervisor)
                        .await;
                }
                let route = Route {
                    sink: sink.clone(),
                    events: events_tx.clone(),
                    supervisor: supervisor.clone(),
                    kicked: self.kicked.clone(),
                };
                route.spawn(request_id, decision, guest, input);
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
                let now = std::time::Instant::now();
                if let Err(over) = self.rights.request(guest.as_ref(), now) {
                    return self
                        .over_rate(request_id, guest.as_ref(), over, supervisor)
                        .await;
                }
                let current = self.rights.mode_of(guest.as_ref(), now);
                let asked = Action::RequestMode { mode };
                if current.decide_as(role_of(guest.as_ref()), &asked) == Decision::Deny {
                    return self.done(request_id, Outcome::NotAllowed, supervisor).await;
                }
                if mode <= current {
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
                            // A yes gives the mode to the guest who asked,
                            // not to every guest; bypass is time-boxed.
                            let grant = match guest {
                                Some(guest) => Event::GuestMode {
                                    who: guests::who(Some(&guest)),
                                    guest: guest.id,
                                    mode: Some(mode),
                                    lasting: (mode == Mode::Bypass).then_some(BYPASS_LEASE),
                                },
                                None => Event::SetMode(mode),
                            };
                            let _ = events_tx.send(grant).await;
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
                self.guest_note(format!("{who} says: {}", printable(&text, 200)), supervisor)
                    .await;
                self.tell_watcher(Watched::Note(
                    guest.as_ref().map(|guest| guest.id.clone()),
                    text,
                ));
            },
            RelayMessage::Review { review, guest } => {
                // Only a share that asked for reviewers takes their notes.
                if self.review_link.is_none() {
                    tracing::debug!("review note on a share without reviewers, dropped");
                } else if let Err(over) = self
                    .rights
                    .request(guest.as_ref(), std::time::Instant::now())
                {
                    // A reviewer's notes count against its requests a
                    // minute, so it cannot flood the person with them.
                    self.review_over_rate(guest.as_ref(), &over, supervisor)
                        .await;
                } else if let Some(line) = self.reviews.push(guest.as_ref(), review) {
                    // Shown to the person, so part of the audit trail; it
                    // queues like any guest's, so notes never hide each
                    // other or hold back the person's.
                    self.guest_note(line, supervisor).await;
                }
            },
            RelayMessage::GuestChanged { guest, change } => {
                if change == GuestChange::Joined {
                    self.tell_watcher(Watched::Joined(guest.id.clone()));
                }
                let who = guests::who(Some(&guest));
                let what = match change {
                    GuestChange::Joined => "joined",
                    GuestChange::Renamed => "renamed itself",
                    GuestChange::Left => "left",
                };
                if change == GuestChange::Left {
                    self.rights.forget(&guest.id);
                }
                self.guest_note(format!("{who} {what}"), supervisor).await;
            },
            RelayMessage::Guests { guests } => {
                if let Some(reply) = self.lists.pop_front() {
                    let _ = reply.send(guests);
                }
            },
            RelayMessage::Audit { entry } => {
                if let Some(note) = self.audit.push(entry) {
                    self.guest_note(note, supervisor).await;
                }
            },
            RelayMessage::Room { message } => {
                // Host and guest posts alike, as the person sees them.
                if let Some(note) = self.room.receive(message) {
                    self.guest_note(note, supervisor).await;
                }
            },
            RelayMessage::HandoffOffered { kept } => {
                // Recorded as events only: the package (the host's patches)
                // never goes into a recording.
                if kept {
                    self.note(
                        "handoff offered; it waits for the guest to take it",
                        supervisor,
                    )
                    .await;
                } else {
                    self.after_handoff = None;
                    self.note(
                        "the relay refused the handoff as over its limits",
                        supervisor,
                    )
                    .await;
                }
                if let Some(offered) = self.offered.take() {
                    let _ = offered.send(kept);
                }
            },
            RelayMessage::HandoffTaken { guest } => {
                let took = format!("{} took the handoff", guests::who(Some(&guest)));
                self.note(took, supervisor).await;
                match self.after_handoff.take() {
                    Some(Then::ReadOnly) => {
                        if self.rights.share_mode() != Mode::ReadOnly {
                            self.set_mode(Mode::ReadOnly, supervisor).await?;
                        }
                        // Every guest, those with a mode of their own too
                        // (#23), even when the share's was read-only already.
                        for guest in self.rights.cap(Mode::ReadOnly) {
                            self.conn
                                .send(&HostMessage::GuestMode { guest, mode: None })
                                .await?;
                        }
                    },
                    Some(Then::Stop) => {
                        let _ = events_tx.try_send(Event::Stop);
                    },
                    _ => {},
                }
            },
            RelayMessage::Error { message } => {
                supervisor.guest_note(format!("relay says: {}", printable(&message, 200)));
            },
            RelayMessage::PagePresence { open } => {
                if let Some((page, _)) = &self.page {
                    page.set_open(open);
                }
            },
            RelayMessage::PageAnswer { id, allow } => {
                let question = self
                    .page
                    .as_ref()
                    .and_then(|(page, _)| page.answered(id, allow));
                if let Some(question) = question {
                    let text = events::page_answer(allow, &question);
                    self.record(Entry::Event(&text), supervisor).await;
                }
            },
            RelayMessage::PageSeen { id } => {
                if let Some((page, _)) = &self.page {
                    page.seen(id);
                }
            },
            RelayMessage::PageCommand { command } if self.page.is_some() => {
                // Recorded as the page's, not the terminal's: the person
                // with the host link, or the relay, sent it.
                self.record(Entry::Event(&events::page_command(&command)), supervisor)
                    .await;
                let event = match command {
                    // Bypass lets guest input through unasked: only a
                    // surface on this machine may grant it, never a link
                    // that could leak.
                    PageCommand::SetMode { mode: Mode::Bypass } => {
                        self.note(BYPASS_NOT_FROM_PAGE, supervisor).await;
                        return Ok(());
                    },
                    PageCommand::SetMode { mode } => Event::SetMode(mode),
                    PageCommand::Kick { guest } => {
                        supervisor.note(format!(
                            "guest {} removed from the host page",
                            printable(&guest, 32)
                        ));
                        Event::Kick(guest)
                    },
                    PageCommand::Lock { locked } => Event::Lock(locked),
                };
                // Stop is not among them, so the share goes on.
                self.on_event(event, events_tx, sink, supervisor).await?;
            },
            RelayMessage::PageCommand { .. } | RelayMessage::Opened { .. } => {},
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
                refusal: None,
            })
            .await
    }
}

/// A turn ends when the agent goes from working to done: being done from
/// the start, or a source that does not say, is no turn.
fn turn_ended(before: Option<bool>, now: Option<bool>) -> bool {
    before == Some(false) && now == Some(true)
}

/// What a guest joined as; a relay that predates roles has only guests.
fn role_of(guest: Option<&Guest>) -> Role {
    guest.map_or(Role::Guest, |guest| guest.role)
}

/// Why the host page's request for bypass did nothing.
const BYPASS_NOT_FROM_PAGE: &str =
    "the host page cannot choose bypass: choose it in your terminal (Ctrl-] m or the approve pane)";

/// The next message the host page sends the relay; never, without a page.
async fn page_out(page: &mut Option<(Page, mpsc::Receiver<HostMessage>)>) -> Option<HostMessage> {
    match page {
        Some((_, out)) => out.recv().await,
        None => std::future::pending().await,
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
        // Bound to where it can still go (an ACP session the person has
        // since left cannot take it): never asked or shown about at all.
        if !self.sink.current() {
            return self.done(request_id, Outcome::Failed).await;
        }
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
        if let Err(error) = self.sink.deliver(&input, &asked.who).await {
            // Every surface's record says so, not just the guest's answer.
            let why = printable(&format!("{error:#}"), 200);
            self.supervisor
                .note(format!("not delivered for {}: {why}", asked.who));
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

mod limits;
#[cfg(test)]
pub(crate) mod tests;
