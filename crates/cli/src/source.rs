//! What `tma mcp` shares, found without configuration, best first:
//!
//! 1. a Sheprd chat (`SHEPRD_CHAT_ENDPOINT`): its conversation, and guest
//!    prompts delivered into it;
//! 2. a tmux or Herdr pane: its screen, and guest input typed into it;
//! 3. anything else: an inbox the agent reads with `share_inbox`, and a
//!    conversation the agent writes with `share_post`.

use std::time::Duration;

use tma_protocol::wire::{TermSize, View};
use tokio::sync::mpsc;

use crate::{
    host::Event,
    inbox::Inbox,
    pane::{self, Pane},
    sheprd::{self, SheprdChat},
    sink::Sink,
};

const SCREEN_POLL: Duration = Duration::from_millis(500);
const SIZE_POLL_EVERY: u32 = 4;
const CONVERSATION_SIZE: TermSize = TermSize { cols: 80, rows: 24 };

/// A source ready to share.
pub(crate) struct Source {
    pub(crate) kind: Kind,
    pub(crate) label: String,
    pub(crate) view: View,
    pub(crate) size: TermSize,
    pub(crate) sink: Sink,
    feed: Feed,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Kind {
    SheprdChat,
    Pane,
    Inbox,
}

impl Kind {
    pub(crate) fn describe(self) -> &'static str {
        match self {
            Self::SheprdChat => "this Sheprd chat's conversation",
            Self::Pane => "this terminal pane's screen",
            Self::Inbox => {
                "what you post with share_post; guests' messages arrive in share_inbox; wait for them with share_wait"
            },
        }
    }
}

/// How the relay learns what the source shows.
enum Feed {
    Conversation(tokio::sync::watch::Receiver<String>),
    Screen(Pane),
    /// The agent posts with `share_post`.
    Posts,
}

impl Source {
    pub(crate) async fn detect() -> anyhow::Result<Self> {
        Ok(match find().await {
            Found::Sheprd(id) => {
                let connected = SheprdChat::connect(&id)?;
                Self {
                    kind: Kind::SheprdChat,
                    label: connected.agent,
                    view: View::Conversation,
                    size: CONVERSATION_SIZE,
                    sink: Sink::Sheprd(connected.chat),
                    feed: Feed::Conversation(connected.conversation),
                }
            },
            Found::Pane(found) => {
                let size = found.pane.size().await?;
                Self {
                    kind: Kind::Pane,
                    label: found.label.unwrap_or_else(|| "agent".into()),
                    view: View::Screen,
                    size,
                    sink: Sink::Pane(found.pane.clone()),
                    feed: Feed::Screen(found.pane),
                }
            },
            Found::Inbox => Self {
                kind: Kind::Inbox,
                label: parent_name().unwrap_or_else(|| "agent".into()),
                view: View::Conversation,
                size: CONVERSATION_SIZE,
                sink: Sink::Inbox(Inbox::default()),
                feed: Feed::Posts,
            },
        })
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

/// Which source this process would share, in the order above, without
/// connecting to it yet.
pub(crate) enum Found {
    Sheprd(sheprd_chat_protocol::EndpointId),
    Pane(pane::Found),
    Inbox,
}

pub(crate) async fn find() -> Found {
    if let Some(id) = sheprd::endpoint() {
        return Found::Sheprd(id);
    }
    match Pane::current().await {
        Ok(found) => Found::Pane(found),
        Err(_) => Found::Inbox,
    }
}

/// The name of the program that started `tma mcp`: the agent's harness.
fn parent_name() -> Option<String> {
    let parent = std::os::unix::process::parent_id().to_string();
    let output = std::process::Command::new("ps")
        .args(["-o", "comm=", "-p", &parent])
        .output()
        .ok()?;
    let path = String::from_utf8_lossy(&output.stdout).trim().to_owned();
    let name = std::path::Path::new(&path)
        .file_name()?
        .to_string_lossy()
        .into_owned();
    (!name.is_empty()).then_some(name)
}

async fn follow_conversation(
    mut updates: tokio::sync::watch::Receiver<String>,
    events: mpsc::Sender<Event>,
) {
    loop {
        let text = updates.borrow_and_update().clone();
        if events.send(Event::Conversation(text)).await.is_err() || updates.changed().await.is_err()
        {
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
