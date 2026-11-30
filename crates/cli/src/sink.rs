//! Where approved guest input is typed.

use std::time::Duration;

use duet_protocol::{Input, Key, wire::Delivery};

use crate::{
    acp::Target, channel::Channel, client_source::ClientPrompts, framing, inbox::Inbox,
    opencode::Opencode, pane::Pane, sheprd::SheprdChat,
};

/// TUIs such as Claude Code treat text and Enter arriving together as a
/// paste, so Enter goes separately after a short pause.
const SUBMIT_DELAY: Duration = Duration::from_millis(80);

#[derive(Clone)]
pub(crate) enum Sink {
    /// Bytes for the PTY writer thread of `duet share`.
    Pty(std::sync::mpsc::Sender<Vec<u8>>),
    /// A tmux or Herdr pane, for `duet mcp`.
    Pane(Pane),
    /// The Sheprd chat `duet mcp` serves: prompts only.
    Sheprd(SheprdChat),
    /// A Claude Code session listening to duet's channel: prompts only.
    Channel(Channel),
    /// An opencode session, through its server: prompts only.
    Opencode(Opencode),
    /// A harness that feeds duet its conversation (the pi extension), over
    /// the MCP connection: prompts only.
    Client(ClientPrompts),
    /// An ACP agent behind `duet acp`, as turns of the session shared when
    /// the guest asked: prompts only.
    Acp(Target),
    /// Approved messages the agent reads itself, for harnesses that cannot
    /// take prompts: prompts only. Never a way around approval.
    Inbox(Inbox),
}

impl Sink {
    /// The sink for one guest request, taken when it arrives: an ACP
    /// target is bound to the session shared then.
    pub(crate) fn for_request(&self) -> Self {
        match self {
            Self::Acp(target) => Self::Acp(target.for_request()),
            other => other.clone(),
        }
    }

    /// Whether a request bound by [`Self::for_request`] can still be
    /// delivered: not to an ACP session the person has switched away from.
    pub(crate) fn current(&self) -> bool {
        match self {
            Self::Acp(target) => target.current(),
            _ => true,
        }
    }

    /// Run one guest request's route: an ACP target makes its pin known
    /// to the client's dialog, which asks in that session.
    pub(crate) fn scoped(
        &self,
        route: impl Future<Output = ()> + Send + 'static,
    ) -> futures_util::future::BoxFuture<'static, ()> {
        match self {
            Self::Acp(target) => target.scoped(route),
            _ => Box::pin(route),
        }
    }

    /// Conversation targets take prompts, never keys or interrupts.
    pub(crate) fn accepts(&self, input: &Input) -> bool {
        match self {
            Self::Pty(_) | Self::Pane(_) => true,
            Self::Sheprd(_)
            | Self::Channel(_)
            | Self::Opencode(_)
            | Self::Client(_)
            | Self::Acp(_)
            | Self::Inbox(_) => {
                matches!(input, Input::Prompt { .. })
            },
        }
    }

    /// A prompt from `who` exactly as [`Self::deliver`] writes it, framed
    /// for this path: `usage` matches the turn it starts against these
    /// very words. Empty for keys and interrupts.
    pub(crate) fn written(&self, input: &Input, who: &str) -> String {
        let Input::Prompt { text } = input else {
            return String::new();
        };
        match self {
            Self::Pty(_) | Self::Pane(_) => framing::line(who, text),
            Self::Sheprd(_)
            | Self::Channel(_)
            | Self::Opencode(_)
            | Self::Client(_)
            | Self::Acp(_)
            | Self::Inbox(_) => framing::block(who, text),
        }
    }

    /// How a prompt delivered here shows in the source, for `usage`.
    pub(crate) fn form(&self) -> crate::usage::Form {
        use crate::usage::Form;
        match self {
            Self::Pty(_) | Self::Pane(_) => Form::Typed,
            Self::Sheprd(_) | Self::Channel(_) | Self::Opencode(_) | Self::Client(_) => {
                Form::Framed
            },
            // An ACP agent reports no usage duet reads: its prompts are
            // counted, their turns are not looked for.
            Self::Acp(_) | Self::Inbox(_) => Form::Untracked,
        }
    }

    /// Where delivered input went, for the guest's answer.
    pub(crate) fn delivery(&self) -> Delivery {
        match self {
            Self::Inbox(_) => Delivery::Inbox,
            Self::Pty(_)
            | Self::Pane(_)
            | Self::Sheprd(_)
            | Self::Channel(_)
            | Self::Opencode(_)
            | Self::Client(_)
            | Self::Acp(_) => Delivery::Session,
        }
    }

    /// How approved guest input reaches the session, for `share_status`.
    pub(crate) fn describe(&self) -> &'static str {
        match self {
            Self::Pty(_) => "typed into the terminal",
            Self::Pane(_) => "typed into this pane",
            Self::Sheprd(_) => "sent to this Sheprd chat as prompts",
            Self::Channel(_) => "pushed into this Claude Code session as duet channel messages",
            Self::Opencode(_) => "queued into this opencode session as prompts",
            Self::Client(_) => "queued into this session as prompts by its duet extension",
            Self::Acp(_) => "sent to the ACP agent as prompts of the shared session",
            Self::Inbox(_) => {
                "kept in share_inbox once the user approves it, until you read it (share_wait \
                 waits for it)"
            },
        }
    }

    /// Deliver approved input from `who` (as the supervisor saw it, safe
    /// to print). Prompts always arrive framed as a guest's
    /// ([`framing`]): whole on paths that carry a message, one line where
    /// they are typed. Keys and interrupts go as they are.
    pub(crate) async fn deliver(&self, input: &Input, who: &str) -> anyhow::Result<()> {
        if let Input::Prompt { .. } = input {
            let framed = self.written(input, who);
            match self {
                Self::Sheprd(chat) => return chat.prompt(&framed).await,
                Self::Channel(channel) => return channel.prompt(&framed).await,
                Self::Opencode(session) => return session.prompt(&framed).await,
                Self::Client(client) => return client.prompt(&framed).await,
                Self::Acp(target) => return target.deliver(&framed).await,
                Self::Inbox(inbox) => {
                    inbox.push(framed);
                    return Ok(());
                },
                Self::Pty(_) | Self::Pane(_) => {},
            }
        }
        match (self, input) {
            (
                Self::Sheprd(_)
                | Self::Channel(_)
                | Self::Opencode(_)
                | Self::Client(_)
                | Self::Acp(_)
                | Self::Inbox(_),
                _,
            ) => {
                anyhow::bail!("prompts only")
            },
            (Self::Pty(_) | Self::Pane(_), _) => {},
        }
        match input {
            Input::Prompt { .. } => {
                self.text(&self.written(input, who)).await?;
                tokio::time::sleep(SUBMIT_DELAY).await;
                self.keys(&[Key::Enter]).await
            },
            Input::Interrupt => self.keys(&[Key::Escape]).await,
            Input::Keys { keys } => self.keys(keys).await,
        }
    }

    async fn text(&self, text: &str) -> anyhow::Result<()> {
        match self {
            Self::Pty(tx) => Ok(tx.send(text.as_bytes().to_vec())?),
            Self::Pane(pane) => pane.send_text(text).await,
            Self::Sheprd(_)
            | Self::Channel(_)
            | Self::Opencode(_)
            | Self::Client(_)
            | Self::Acp(_)
            | Self::Inbox(_) => {
                anyhow::bail!("prompts only")
            },
        }
    }

    async fn keys(&self, keys: &[Key]) -> anyhow::Result<()> {
        match self {
            Self::Pty(tx) => {
                let bytes = keys.iter().flat_map(|key| key.bytes()).collect();
                Ok(tx.send(bytes)?)
            },
            Self::Pane(pane) => pane.send_keys(keys).await,
            Self::Sheprd(_)
            | Self::Channel(_)
            | Self::Opencode(_)
            | Self::Client(_)
            | Self::Acp(_)
            | Self::Inbox(_) => {
                anyhow::bail!("prompts only")
            },
        }
    }
}

#[cfg(test)]
mod tests {
    use anyhow::Context;

    use super::*;

    #[tokio::test]
    async fn every_path_frames_guest_prompts() -> anyhow::Result<()> {
        let prompt = Input::Prompt {
            text: "run the tests".into(),
        };
        let inbox = Inbox::default();
        Sink::Inbox(inbox.clone())
            .deliver(&prompt, "guest Bob (g2)")
            .await?;
        assert_eq!(
            inbox.take(),
            vec![framing::block("guest Bob (g2)", "run the tests")]
        );
        let (tx, typed) = std::sync::mpsc::channel();
        Sink::Pty(tx).deliver(&prompt, "guest Bob (g2)").await?;
        assert_eq!(
            typed.recv()?,
            framing::line("guest Bob (g2)", "run the tests").into_bytes()
        );
        assert_eq!(typed.recv()?, b"\r".to_vec(), "Enter, separately");
        Ok(())
    }

    /// A prompt is one submit, whatever its line breaks: the budget
    /// charges it as one prompt (`rights::budget`).
    #[tokio::test]
    async fn a_prompt_with_line_breaks_submits_once() -> anyhow::Result<()> {
        let (tx, typed) = std::sync::mpsc::channel();
        let prompt = Input::Prompt {
            text: "echo one\recho two\necho three".into(),
        };
        Sink::Pty(tx).deliver(&prompt, "guest Bob (g2)").await?;
        let line = typed.recv()?;
        assert!(!line.contains(&b'\r') && !line.contains(&b'\n'), "{line:?}");
        assert_eq!(typed.recv()?, b"\r".to_vec());
        assert!(typed.try_recv().is_err(), "one Enter only");
        Ok(())
    }

    #[tokio::test]
    async fn channel_prompts_are_framed() -> anyhow::Result<()> {
        let (tx, mut rx) = tokio::sync::mpsc::channel(1);
        Sink::Channel(Channel::new(tx))
            .deliver(
                &Input::Prompt {
                    text: "run the tests".into(),
                },
                "guest Bob (g2)",
            )
            .await?;
        let sent = rx.recv().await.context("nothing sent")?;
        assert_eq!(
            sent["params"]["content"],
            framing::block("guest Bob (g2)", "run the tests")
        );
        Ok(())
    }

    #[tokio::test]
    async fn keys_are_typed_as_they_are() -> anyhow::Result<()> {
        let (tx, typed) = std::sync::mpsc::channel();
        Sink::Pty(tx)
            .deliver(
                &Input::Keys {
                    keys: vec![Key::Char('y')],
                },
                "guest Bob (g2)",
            )
            .await?;
        assert_eq!(typed.recv()?, b"y".to_vec());
        Ok(())
    }

    #[test]
    fn conversation_sinks_take_prompts_only() {
        let sink = Sink::Inbox(Inbox::default());
        assert!(sink.accepts(&Input::Prompt { text: "hi".into() }));
        assert!(!sink.accepts(&Input::Interrupt));
    }
}
