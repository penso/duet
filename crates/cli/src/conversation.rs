//! A conversation as guests read it: what was asked, answered, and done,
//! without the agent's private reasoning. Every conversation source (a
//! Sheprd chat, a harness transcript) renders through here, so guests see
//! the same shape whatever the harness.

use std::collections::VecDeque;

/// Entries kept, oldest dropped first.
pub(crate) const MAX_ITEMS: usize = 80;

/// Characters kept of one entry's text.
const MAX_ITEM_CHARS: usize = 6_000;

/// Bytes of rendered text, well under the relay's frame limit.
const MAX_RENDER_BYTES: usize = 768 * 1024;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ToolStatus {
    Pending,
    Running,
    Done,
    Failed,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Item {
    Person(String),
    /// A guest's prompt the person allowed, named as its relaying tool
    /// names it (`Alex (g1) via duet`): never shown as the person's.
    Guest {
        name: String,
        text: String,
    },
    Agent(String),
    Tool {
        /// The harness's id for the call, to update its status later.
        id: Option<String>,
        status: ToolStatus,
        title: String,
    },
    Notice(String),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Status {
    Starting,
    Idle,
    Working,
    Failed,
    Exited,
}

/// A bounded conversation that transcript readers fill as records arrive.
#[derive(Clone, Debug)]
pub(crate) struct Conversation {
    pub(crate) agent: String,
    pub(crate) items: VecDeque<Item>,
    pub(crate) status: Option<Status>,
}

impl Conversation {
    pub(crate) fn new(agent: &str) -> Self {
        Self {
            agent: agent.to_owned(),
            items: VecDeque::new(),
            status: None,
        }
    }

    pub(crate) fn push(&mut self, item: Item) {
        let empty = match &item {
            Item::Person(text)
            | Item::Agent(text)
            | Item::Notice(text)
            | Item::Guest { text, .. } => text.trim().is_empty(),
            Item::Tool { title, .. } => title.trim().is_empty(),
        };
        if empty {
            return;
        }
        if self.items.len() == MAX_ITEMS {
            self.items.pop_front();
        }
        self.items.push_back(item);
    }

    /// Mark the tool call `id` as finished, if it is still kept.
    pub(crate) fn finish_tool(&mut self, id: &str, failed: bool) {
        let found = self.items.iter_mut().rev().find_map(|item| match item {
            Item::Tool {
                id: Some(tool),
                status,
                ..
            } if tool == id => Some(status),
            _ => None,
        });
        if let Some(status) = found {
            *status = if failed {
                ToolStatus::Failed
            } else {
                ToolStatus::Done
            };
        }
    }

    pub(crate) fn render(&self) -> String {
        render(&self.agent, self.items.iter(), self.status)
    }

    pub(crate) fn rendered(&self) -> Rendered {
        Rendered {
            text: self.render(),
            status: self.status,
        }
    }
}

/// A conversation rendered for guests, with what its agent was doing.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct Rendered {
    pub(crate) text: String,
    pub(crate) status: Option<Status>,
}

impl Rendered {
    /// Whether the agent is done with its turn, when the source says: a
    /// change from `false` to `true` is a turn's end.
    pub(crate) fn idle(&self) -> Option<bool> {
        self.status.map(|status| match status {
            Status::Starting | Status::Working => false,
            Status::Idle | Status::Failed | Status::Exited => true,
        })
    }
}

/// The conversation as plain text, newest entries kept when it is long.
pub(crate) fn render<'a>(
    agent: &str,
    items: impl DoubleEndedIterator<Item = &'a Item>,
    status: Option<Status>,
) -> String {
    let mut blocks = Vec::new();
    let mut size = 0;
    for item in items.rev().take(MAX_ITEMS) {
        let block = match item {
            Item::Person(text) => format!("### Person\n{}\n\n", clean(text)),
            Item::Guest { name, text } => {
                format!("### Guest {}\n{}\n\n", clean(name), clean(text))
            },
            Item::Agent(text) => format!("### {agent}\n{}\n\n", clean(text)),
            Item::Tool { status, title, .. } => {
                let status = match status {
                    ToolStatus::Pending => "pending",
                    ToolStatus::Running => "running",
                    ToolStatus::Done => "done",
                    ToolStatus::Failed => "failed",
                };
                format!("- [{status}] {}\n", clean(title))
            },
            Item::Notice(text) => format!("> {}\n", clean(text)),
        };
        size += block.len();
        if size > MAX_RENDER_BYTES {
            break;
        }
        blocks.push(block);
    }
    let mut out: String = blocks.into_iter().rev().collect();
    if let Some(status) = status {
        let status = match status {
            Status::Starting => "starting",
            Status::Idle => "idle, waiting for a prompt",
            Status::Working => "working",
            Status::Failed => "failed",
            Status::Exited => "exited",
        };
        out.push_str(&format!("\n(agent is {status})\n"));
    }
    out
}

/// Text without control characters other than line breaks and tabs, cut
/// to a reviewable length. Guests read it over MCP, so other characters,
/// accents included, stay.
fn clean(text: &str) -> String {
    let mut out: String = text
        .trim()
        .chars()
        .filter(|c| !c.is_control() || matches!(c, '\n' | '\t'))
        .take(MAX_ITEM_CHARS)
        .collect();
    if text.trim().chars().count() > MAX_ITEM_CHARS {
        out.push_str(" […]");
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keeps_the_newest_items_and_updates_tools() {
        let mut conversation = Conversation::new("Claude");
        for i in 0..MAX_ITEMS + 5 {
            conversation.push(Item::Person(format!("prompt {i}")));
        }
        conversation.push(Item::Tool {
            id: Some("t1".into()),
            status: ToolStatus::Running,
            title: "Bash: ls".into(),
        });
        conversation.push(Item::Agent("   ".into()));
        conversation.finish_tool("t1", true);
        conversation.status = Some(Status::Working);
        let text = conversation.render();
        assert_eq!(conversation.items.len(), MAX_ITEMS);
        assert!(!text.contains("prompt 5\n"), "{text}");
        assert!(text.contains("prompt 6\n"), "{text}");
        assert!(text.contains("- [failed] Bash: ls\n"), "{text}");
        assert!(text.ends_with("(agent is working)\n"), "{text}");
        assert_eq!(conversation.rendered().idle(), Some(false));
        conversation.status = Some(Status::Idle);
        assert_eq!(conversation.rendered().idle(), Some(true));
        conversation.status = None;
        conversation.push(Item::Agent("(agent is idle, waiting for a prompt)".into()));
        assert_eq!(conversation.rendered().idle(), None, "text says nothing");
    }

    #[test]
    fn long_text_is_cut_and_control_characters_dropped() {
        let mut conversation = Conversation::new("Codex");
        conversation.push(Item::Agent(format!("\x1b[2J{}", "a".repeat(10_000))));
        let text = conversation.render();
        assert!(text.contains("[2Jaaa"), "{text}");
        assert!(text.contains(" […]"));
        assert!(text.len() < 7_000);
    }
}
