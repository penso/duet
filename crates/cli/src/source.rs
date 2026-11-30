//! What `duet mcp` shares, found without configuration. Detection runs in
//! this order and the first match wins:
//!
//! 0. the client itself, when it feeds duet its conversation (the pi
//!    extension, `client_source`): that conversation, and guest prompts
//!    handed back to it;
//! 1. a Sheprd chat (`SHEPRD_CHAT_ENDPOINT`): its conversation, and guest
//!    prompts delivered into it;
//! 2. a tmux or Herdr pane whose foreground job is the agent: its screen,
//!    and guest input typed into it;
//! 3. the harness that started `duet mcp`, found from the process tree:
//!    - Claude Code: its live JSONL transcript; prompts go through duet's
//!      channel when the session loads it, else to the inbox;
//!    - Codex: its live rollout JSONL; prompts go to the inbox;
//!    - opencode: its session through opencode's local server, which also
//!      takes the prompts;
//! 4. anything else: an inbox of approved prompts the agent reads with
//!    `share_inbox`, and a conversation the agent writes with `share_post`.
//!
//! A harness whose session cannot be found falls through to the next step.
//! opencode 2 starts MCP servers from its background service, whose
//! terminal pane (if any) is not the person's, so step 2 is skipped there.
//! opencode 1 has no server API duet reads: guests read what the agent
//! posts, and guest input is refused (no surface can show it).

use std::time::Duration;

use duet_protocol::wire::{TermSize, View};
use serde_json::Value;
use tokio::sync::{mpsc, watch};

use crate::{
    channel::{self, Channel},
    client_source,
    conversation::Rendered,
    harness::{self, Harness},
    host::Event,
    inbox::Inbox,
    opencode::{self, Opencode},
    pane::{self, Pane},
    sheprd::{self, SheprdChat},
    sink::Sink,
    transcript::{self, claude::Claude, codex::Codex},
    usage::{Ledger, Measures, Meter},
};

const SCREEN_POLL: Duration = Duration::from_millis(500);
const SIZE_POLL_EVERY: u32 = 4;
const CONVERSATION_SIZE: TermSize = TermSize { cols: 80, rows: 24 };

/// What `duet mcp` knows about the client that started it.
pub(crate) struct Context {
    /// `clientInfo.version` from `initialize`.
    pub(crate) client_version: Option<String>,
    /// Notifications to write to the client, for Claude Code channels.
    pub(crate) notifications: mpsc::Sender<Value>,
    /// The client's own conversation, when it declared that it feeds it.
    pub(crate) client_feed: Option<client_source::Connected>,
    /// The share's guest accounts: the source says what it measures and
    /// charges what the agent spends to them.
    pub(crate) ledger: Ledger,
}

/// A source ready to share.
pub(crate) struct Source {
    pub(crate) kind: Kind,
    pub(crate) label: String,
    pub(crate) view: View,
    pub(crate) size: TermSize,
    pub(crate) sink: Sink,
    /// Whether guest input can be shown to the person at all; when not,
    /// it is refused, never asked.
    pub(crate) takes_input: bool,
    /// What guests read, for `share_status`.
    reading: String,
    feed: Feed,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Kind {
    SheprdChat,
    Pane,
    Transcript,
    Inbox,
}

/// How the relay learns what the source shows.
enum Feed {
    Conversation(watch::Receiver<Rendered>),
    Screen(Pane),
    /// The agent posts with `share_post`.
    Posts,
}

impl Source {
    /// Find the source, and set what it measures on the share's ledger.
    /// A terminal's harness transcript sets it once found (see
    /// [`transcript::meter`]): until then usage is unknown.
    pub(crate) async fn detect(context: &Context) -> anyhow::Result<Self> {
        let (source, measures) = Self::find(context).await?;
        if source.kind == Kind::Pane {
            context.ledger.expect(measures);
        } else {
            context.ledger.set_measures(measures);
        }
        Ok(source)
    }

    async fn find(context: &Context) -> anyhow::Result<(Self, Measures)> {
        if let Some(client) = context.client_feed.clone() {
            let source = Self {
                kind: Kind::Transcript,
                reading: format!(
                    "this {} session's conversation, sent by its duet extension",
                    client.label
                ),
                label: client.label,
                view: View::Conversation,
                size: CONVERSATION_SIZE,
                sink: Sink::Client(client.prompts),
                takes_input: true,
                feed: Feed::Conversation(client.conversation),
            };
            return Ok((source, Measures::NOTHING));
        }
        let meter = Meter::new(&context.ledger);
        Ok(match find().await {
            Found::Sheprd(id) => {
                let connected = SheprdChat::connect(&id, meter)?;
                let source = Self {
                    kind: Kind::SheprdChat,
                    label: connected.agent,
                    view: View::Conversation,
                    size: CONVERSATION_SIZE,
                    sink: Sink::Sheprd(connected.chat),
                    takes_input: true,
                    reading: "this Sheprd chat's conversation".into(),
                    feed: Feed::Conversation(connected.conversation),
                };
                (source, Measures::TOKENS)
            },
            Found::Pane(found) => {
                let size = found.pane.size().await?;
                let measures = meter_pane_harness(harness::detect().as_ref(), meter);
                let label = found.label.unwrap_or_else(|| "agent".into());
                // Named, so the person can tell it is the pane they meant.
                let place = match &found.pane {
                    Pane::Tmux { id } => format!("tmux pane {id}"),
                    Pane::Herdr { id } => format!("Herdr pane {id}"),
                };
                let source = Self {
                    kind: Kind::Pane,
                    reading: format!("this terminal pane's screen ({place}, running `{label}`)"),
                    label,
                    view: View::Screen,
                    size,
                    sink: Sink::Pane(found.pane.clone()),
                    takes_input: true,
                    feed: Feed::Screen(found.pane),
                };
                (source, measures)
            },
            Found::Harness(found) => match Self::harness(&found, context, meter).await {
                Some(found) => found,
                None => (Self::inbox_source(), Measures::NOTHING),
            },
            Found::Inbox => (Self::inbox_source(), Measures::NOTHING),
        })
    }

    fn inbox_source() -> Self {
        Self {
            kind: Kind::Inbox,
            label: harness::parent_name().unwrap_or_else(|| "agent".into()),
            view: View::Conversation,
            size: CONVERSATION_SIZE,
            sink: Sink::Inbox(Inbox::default()),
            takes_input: true,
            reading: "what you post with share_post".into(),
            feed: Feed::Posts,
        }
    }

    /// The session of the harness that started `duet mcp`, if it is found,
    /// and what it measures: only turns a guest's prompt starts can be
    /// charged, so a share whose prompts wait in the inbox measures none.
    async fn harness(
        found: &harness::Found,
        context: &Context,
        meter: Meter,
    ) -> Option<(Self, Measures)> {
        let cwd = std::env::current_dir().ok()?;
        let name = found.harness.name();
        let transcript = |following: transcript::Following, sink: Sink| Self {
            kind: Kind::Transcript,
            label: name.into(),
            view: View::Conversation,
            size: CONVERSATION_SIZE,
            sink,
            takes_input: true,
            reading: format!("{name}'s live transcript ({})", following.path.display()),
            feed: Feed::Conversation(following.conversation),
        };
        match found.harness {
            Harness::ClaudeCode => {
                let following =
                    transcript::follow(Claude::new(found.pid, cwd)?, name, meter).await?;
                if channel::enabled(&found.args, context.client_version.as_deref()) {
                    let sink = Sink::Channel(Channel::new(context.notifications.clone()));
                    Some((transcript(following, sink), Measures::TOKENS))
                } else {
                    let sink = Sink::Inbox(Inbox::default());
                    Some((transcript(following, sink), Measures::NOTHING))
                }
            },
            Harness::Codex => {
                let codex = Codex::new(found.pid, cwd)?;
                let following = transcript::follow(codex, name, Meter::none()).await?;
                let sink = Sink::Inbox(Inbox::default());
                Some((transcript(following, sink), Measures::NOTHING))
            },
            Harness::Opencode if opencode::is_v1(context.client_version.as_deref()) => {
                let source = Self {
                    takes_input: false,
                    ..Self::inbox_source()
                };
                Some((source, Measures::NOTHING))
            },
            Harness::Opencode => {
                let connected = Opencode::connect(&cwd.to_string_lossy(), meter)
                    .await
                    .ok()?;
                let source = Self {
                    kind: Kind::Transcript,
                    label: name.into(),
                    view: View::Conversation,
                    size: CONVERSATION_SIZE,
                    sink: Sink::Opencode(connected.session.clone()),
                    takes_input: true,
                    reading: "this opencode session, through opencode's local server".into(),
                    feed: Feed::Conversation(connected.conversation),
                };
                Some((source, Measures::TOKENS_AND_COST))
            },
        }
    }

    /// How reading and writing work for this share, in one line.
    pub(crate) fn describe(&self) -> String {
        if !self.takes_input {
            return format!(
                "guests read {}; guest input is refused, since nothing here can show it to the user",
                self.reading
            );
        }
        format!(
            "guests read {}; approved guest input is {}",
            self.reading,
            self.sink.describe()
        )
    }

    pub(crate) fn inbox(&self) -> Option<Inbox> {
        match &self.sink {
            Sink::Inbox(inbox) => Some(inbox.clone()),
            _ => None,
        }
    }

    /// Start sending what the source shows to the link.
    pub(crate) fn start_feed(&self, events: mpsc::Sender<Event>) {
        match &self.feed {
            Feed::Conversation(updates) => {
                tokio::spawn(follow_conversation(updates.clone(), events));
            },
            Feed::Screen(pane) => {
                tokio::spawn(poll_screen(pane.clone(), self.size, events));
            },
            Feed::Posts => {},
        }
    }
}

/// For a share of a terminal pane: what the harness running in it spends,
/// from its own transcript when it writes one (Claude Code, Codex). Guest
/// prompts are typed into the pane as written, so their turns are found
/// by their words.
fn meter_pane_harness(found: Option<&harness::Found>, meter: Meter) -> Measures {
    let Some(found) = found else {
        return Measures::NOTHING;
    };
    let Ok(cwd) = std::env::current_dir() else {
        return Measures::NOTHING;
    };
    let measures = Measures::TOKENS;
    match found.harness {
        Harness::ClaudeCode => match Claude::new(found.pid, cwd) {
            Some(format) => transcript::meter(format, meter, measures),
            None => return Measures::NOTHING,
        },
        Harness::Codex => match Codex::new(found.pid, cwd) {
            Some(format) => transcript::meter(format, meter, measures),
            None => return Measures::NOTHING,
        },
        Harness::Opencode => return Measures::NOTHING,
    }
    measures
}

/// Which source this process would share, in the order above, without
/// connecting to it yet.
pub(crate) enum Found {
    Sheprd(sheprd_chat_protocol::EndpointId),
    Pane(pane::Found),
    /// The harness that started this process; its session is looked up
    /// when sharing, and the inbox is used if it is not found.
    Harness(harness::Found),
    Inbox,
}

pub(crate) async fn find() -> Found {
    if let Some(id) = sheprd::endpoint() {
        return Found::Sheprd(id);
    }
    let harness = harness::detect();
    if let Some(found) = person_pane(harness.as_ref()).await {
        return Found::Pane(found);
    }
    match harness {
        Some(found) => Found::Harness(found),
        None => Found::Inbox,
    }
}

/// The terminal pane the person watches this agent in, if any: never the
/// pane of a harness server, which serves other terminals, and only a pane
/// that shows the harness (with none found, this process or the program
/// that started it), not merely one whose variables it inherited.
pub(crate) async fn person_pane(harness: Option<&harness::Found>) -> Option<pane::Found> {
    if harness.is_some_and(harness::Found::is_server) {
        return None;
    }
    let found = Pane::current().await.ok()?;
    let shown = match harness {
        Some(harness) => found.pane.shows_agent(harness.pid).await,
        None => {
            found.pane.shows(std::process::id()).await
                || found.pane.shows(std::os::unix::process::parent_id()).await
        },
    };
    if !shown {
        tracing::debug!("the pane this process's variables name does not show the agent");
        return None;
    }
    Some(found)
}

/// What sharing the session of `found` would do, without looking for it.
pub(crate) fn harness_plan(found: &harness::Found) -> String {
    let writes = match found.harness {
        Harness::ClaudeCode if channel::enabled(&found.args, Some("999")) => {
            "guest prompts through duet's channel"
        },
        Harness::ClaudeCode => {
            "approved guest prompts wait in share_inbox (start Claude Code with \
             `--dangerously-load-development-channels server:duet` to take them directly)"
        },
        Harness::Codex => "approved guest prompts wait in share_inbox",
        Harness::Opencode => {
            "guest prompts asked in opencode's own dialog, then queued into the session \
             (opencode 2; opencode 1 sessions are read-only)"
        },
    };
    let reads = match found.harness {
        Harness::Opencode => "its session, through opencode's local server",
        Harness::ClaudeCode | Harness::Codex => "its live transcript",
    };
    format!(
        "{}'s own session (pid {}): {reads}; {writes}; the inbox if it is not found",
        found.harness.name(),
        found.pid
    )
}

async fn follow_conversation(mut updates: watch::Receiver<Rendered>, events: mpsc::Sender<Event>) {
    loop {
        let rendered = updates.borrow_and_update().clone();
        let event = Event::Conversation {
            idle: rendered.idle(),
            text: rendered.text,
        };
        if events.send(event).await.is_err() || updates.changed().await.is_err() {
            return;
        }
    }
}

/// Mirror the pane to the relay as full redraws whenever it changes.
async fn poll_screen(pane: Pane, mut size: TermSize, events: mpsc::Sender<Event>) {
    let mut last = Vec::new();
    let mut ticks = 0_u32;
    let mut interval = tokio::time::interval(SCREEN_POLL);
    loop {
        interval.tick().await;
        ticks = ticks.wrapping_add(1);
        if ticks.is_multiple_of(SIZE_POLL_EVERY)
            && let Ok(now) = pane.size().await
            && now != size
        {
            size = now;
            if events.send(Event::Resize(now)).await.is_err() {
                return;
            }
        }
        let Ok(screen) = pane.screen().await else {
            continue;
        };
        if screen != last {
            last.clone_from(&screen);
            if events.send(Event::Output(screen)).await.is_err() {
                return;
            }
        }
    }
}
