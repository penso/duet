//! Where approved guest input is typed.

use std::time::Duration;

use tma_protocol::{Input, Key};

use crate::pane::Pane;

/// TUIs such as Claude Code treat text and Enter arriving together as a
/// paste, so Enter goes separately after a short pause.
const SUBMIT_DELAY: Duration = Duration::from_millis(80);

#[derive(Clone)]
pub(crate) enum Sink {
    /// Bytes for the PTY writer thread of `tma share`.
    Pty(std::sync::mpsc::Sender<Vec<u8>>),
    /// A tmux or Herdr pane, for `tma mcp`.
    Pane(Pane),
}

impl Sink {
    pub(crate) async fn deliver(&self, input: &Input) -> anyhow::Result<()> {
        match input {
            Input::Prompt { text } => {
                self.text(text).await?;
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
        }
    }

    async fn keys(&self, keys: &[Key]) -> anyhow::Result<()> {
        match self {
            Self::Pty(tx) => {
                let bytes = keys.iter().flat_map(|key| key.bytes()).collect();
                Ok(tx.send(bytes)?)
            },
            Self::Pane(pane) => pane.send_keys(keys).await,
        }
    }
}
