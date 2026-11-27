//! The bottom-row bar `tma share` draws over the agent: approvals and notes.
//!
//! While a question is open the keyboard belongs to tma, like an agent's own
//! tool approval dialog. Otherwise keys go to the agent, except after the
//! prefix Ctrl-] which reaches tma (`m` cycles the guests' mode).

use std::{
    collections::VecDeque,
    io::Write,
    time::{Duration, Instant},
};

use crate::host::{Answer, Question};

/// Ctrl-], the tma prefix key.
pub(crate) const PREFIX: u8 = 0x1d;

const NOTE_FOR: Duration = Duration::from_secs(5);

/// What a key press meant.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum KeyAction {
    /// Pass these bytes to the agent.
    Forward(Vec<u8>),
    CycleMode,
    ShowLink,
    Nothing,
}

pub(crate) struct Overlay {
    questions: VecDeque<Question>,
    note: Option<(String, Instant)>,
    prefix: bool,
    /// The agent's screen as the host terminal shows it, to repaint the
    /// bottom row when the bar goes away.
    screen: vt100::Parser,
}

impl Overlay {
    pub(crate) fn new(rows: u16, cols: u16) -> Self {
        Self {
            questions: VecDeque::new(),
            note: None,
            prefix: false,
            screen: parser(rows, cols),
        }
    }

    pub(crate) fn resize(&mut self, rows: u16, cols: u16) {
        self.screen = parser(rows, cols);
    }

    /// Agent output on its way to the host terminal.
    pub(crate) fn output(&mut self, out: &mut impl Write, bytes: &[u8]) -> std::io::Result<()> {
        self.screen.process(bytes);
        out.write_all(bytes)?;
        if self.visible() {
            self.draw(out)?;
        }
        out.flush()
    }

    pub(crate) fn ask(&mut self, out: &mut impl Write, question: Question) -> std::io::Result<()> {
        self.questions.push_back(question);
        self.draw(out)
    }

    pub(crate) fn note(&mut self, out: &mut impl Write, text: String) -> std::io::Result<()> {
        self.note = Some((text, Instant::now() + NOTE_FOR));
        self.draw(out)
    }

    /// Drop an expired note.
    pub(crate) fn tick(&mut self, out: &mut impl Write) -> std::io::Result<()> {
        if self
            .note
            .as_ref()
            .is_some_and(|(_, until)| Instant::now() >= *until)
        {
            self.note = None;
            self.refresh(out)?;
        }
        Ok(())
    }

    pub(crate) fn key(&mut self, out: &mut impl Write, bytes: &[u8]) -> std::io::Result<KeyAction> {
        if let Some(question) = self.questions.pop_front() {
            let answer = match bytes.first() {
                Some(b'y' | b'Y') => Some(Answer::Once),
                Some(b'b' | b'B') => Some(Answer::Bypass),
                Some(b'n' | b'N') => Some(Answer::Deny),
                Some(b'r' | b'R') => Some(Answer::Revoke),
                // A lone Escape, not the start of an arrow key sequence.
                Some(0x1b) if bytes.len() == 1 => Some(Answer::Deny),
                _ => None,
            };
            match answer {
                Some(answer) => {
                    let _ = question.reply.send(answer);
                    self.refresh(out)?;
                },
                None => self.questions.push_front(question),
            }
            return Ok(KeyAction::Nothing);
        }
        if std::mem::take(&mut self.prefix) {
            return Ok(match bytes.first() {
                Some(b'm') => KeyAction::CycleMode,
                Some(b'l') => KeyAction::ShowLink,
                Some(&PREFIX) => KeyAction::Forward(vec![PREFIX]),
                _ => KeyAction::Nothing,
            });
        }
        match bytes.split_first() {
            Some((&PREFIX, [])) => {
                self.prefix = true;
                self.note(
                    out,
                    "tma: m cycle guest mode · l show link · Ctrl-] send Ctrl-]".into(),
                )?;
                Ok(KeyAction::Nothing)
            },
            Some((&PREFIX, rest)) => {
                self.prefix = true;
                self.key(out, rest)
            },
            _ => Ok(KeyAction::Forward(bytes.to_vec())),
        }
    }

    fn visible(&self) -> bool {
        !self.questions.is_empty() || self.note.is_some()
    }

    fn text(&self) -> Option<String> {
        if let Some(question) = self.questions.front() {
            let more = match self.questions.len() {
                1 => String::new(),
                n => format!(" (+{} more)", n - 1),
            };
            return Some(format!(
                "tma ▸ {}{more} │ y once · b bypass 10 min · n deny · r end share",
                question.text
            ));
        }
        self.note.as_ref().map(|(text, _)| format!("tma ▸ {text}"))
    }

    fn size(&self) -> (u16, u16) {
        let (rows, cols) = self.screen.screen().size();
        (rows.get(), cols.get())
    }

    /// Draw the bar on the bottom row, keeping the agent's cursor.
    fn draw(&self, out: &mut impl Write) -> std::io::Result<()> {
        let Some(text) = self.text() else {
            return self.refresh(out);
        };
        let (rows, cols) = self.size();
        let text: String = text.chars().take(usize::from(cols)).collect();
        write!(
            out,
            "\x1b7\x1b[{rows};1H\x1b[0m\x1b[2K\x1b[7m{text}\x1b[0m\x1b8"
        )?;
        out.flush()
    }

    /// Repaint the bottom row from the agent's screen, or the next bar.
    fn refresh(&self, out: &mut impl Write) -> std::io::Result<()> {
        if self.visible() {
            return self.draw(out);
        }
        let (rows, cols) = self.size();
        let row = self
            .screen
            .screen()
            .rows_formatted(0, cols)
            .nth(usize::from(rows.saturating_sub(1)))
            .unwrap_or_default();
        out.write_all(format!("\x1b7\x1b[{rows};1H\x1b[0m\x1b[2K").as_bytes())?;
        out.write_all(row.as_bytes())?;
        out.write_all(b"\x1b[0m\x1b8")?;
        out.flush()
    }
}

fn parser(rows: u16, cols: u16) -> vt100::Parser {
    let nonzero = |n| std::num::NonZeroU16::new(n).unwrap_or(std::num::NonZeroU16::MIN);
    vt100::Parser::new(nonzero(rows), nonzero(cols), 0)
}

#[cfg(test)]
mod tests {
    use tokio::sync::oneshot;

    use super::*;

    fn question(
        overlay: &mut Overlay,
        out: &mut Vec<u8>,
    ) -> std::io::Result<oneshot::Receiver<Answer>> {
        let (reply, answer) = oneshot::channel();
        overlay.ask(
            out,
            Question {
                text: "guest wants to press keys '1'".into(),
                reply,
            },
        )?;
        Ok(answer)
    }

    #[test]
    fn questions_take_the_keyboard_until_answered() -> Result<(), Box<dyn std::error::Error>> {
        let mut overlay = Overlay::new(24, 80);
        let mut out = Vec::new();
        let mut answer = question(&mut overlay, &mut out)?;
        assert!(String::from_utf8_lossy(&out).contains("y once"));
        assert_eq!(overlay.key(&mut out, b"x")?, KeyAction::Nothing);
        assert!(answer.try_recv().is_err());
        assert_eq!(overlay.key(&mut out, b"b")?, KeyAction::Nothing);
        assert_eq!(answer.try_recv()?, Answer::Bypass);
        assert_eq!(
            overlay.key(&mut out, b"x")?,
            KeyAction::Forward(b"x".to_vec())
        );
        Ok(())
    }

    #[test]
    fn arrow_keys_do_not_deny() -> Result<(), Box<dyn std::error::Error>> {
        let mut overlay = Overlay::new(24, 80);
        let mut out = Vec::new();
        let mut answer = question(&mut overlay, &mut out)?;
        overlay.key(&mut out, b"\x1b[A")?;
        assert!(answer.try_recv().is_err());
        overlay.key(&mut out, b"\x1b")?;
        assert_eq!(answer.try_recv()?, Answer::Deny);
        Ok(())
    }

    #[test]
    fn prefix_reaches_tma() -> std::io::Result<()> {
        let mut overlay = Overlay::new(24, 80);
        let mut out = Vec::new();
        assert_eq!(overlay.key(&mut out, &[PREFIX])?, KeyAction::Nothing);
        assert_eq!(overlay.key(&mut out, b"m")?, KeyAction::CycleMode);
        assert_eq!(overlay.key(&mut out, &[PREFIX, b'l'])?, KeyAction::ShowLink);
        assert_eq!(
            overlay.key(&mut out, &[PREFIX, PREFIX])?,
            KeyAction::Forward(vec![PREFIX])
        );
        Ok(())
    }
}
