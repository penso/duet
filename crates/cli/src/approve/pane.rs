//! What the `duet approve` pane prints, and which question a key answers.
//!
//! A key answers the oldest open question, so that question must be the
//! one on the pane's last line whenever a key is taken: it is printed
//! again under anything printed after it (a note, a later question,
//! another question withdrawn), and later questions show only as a count
//! until they come first. The pane may be a few rows high and never
//! scrolls back by itself, so an answer never goes to a question that is
//! off screen.

use std::{
    collections::VecDeque,
    time::{Duration, Instant},
};

use crate::host::{Answer, escaped};

/// The pane's open questions and when the first one came first.
pub(super) struct Pane {
    /// Oldest first, with the text the supervisor sees.
    open: VecDeque<(u64, String)>,
    /// When the first open question came first; see `arm_after`.
    shown_at: Instant,
    /// Keys this soon after a question comes first are ignored.
    arm_after: Duration,
}

impl Pane {
    pub(super) fn new(arm_after: Duration, now: Instant) -> Self {
        Self {
            open: VecDeque::new(),
            shown_at: now,
            arm_after,
        }
    }

    /// The first question's line, as a key would answer it.
    fn front(&self) -> Option<String> {
        let (_, text) = self.open.front()?;
        let more = match self.open.len() - 1 {
            0 => String::new(),
            n => format!(" (+{n} more after it)"),
        };
        // Whole: the host already refused anything too long to review,
        // and this is printable ASCII.
        Some(format!(
            "\x1b[7m> {}\x1b[0m{more}  y once | n deny | r end share",
            escaped(text)
        ))
    }

    /// `line`, then the first question again, so it stays the last line.
    fn then_front(&self, line: String) -> Vec<String> {
        let mut lines = vec![line];
        lines.extend(self.front());
        lines
    }

    /// A note: printed, then the first question under it.
    pub(super) fn note(&self, line: String) -> Vec<String> {
        self.then_front(line)
    }

    /// A new question: shown whole when it comes first, else counted
    /// under the first one.
    pub(super) fn question(&mut self, id: u64, text: String, now: Instant) -> Vec<String> {
        self.open.push_back((id, text));
        if self.open.len() == 1 {
            self.shown_at = now;
            return self.front().into_iter().collect();
        }
        self.then_front(format!(
            "  (another question is waiting, {} in all)",
            self.open.len()
        ))
    }

    /// A question answered elsewhere: if it was first, the next one comes
    /// first, whole, and keys wait for it again.
    pub(super) fn withdrawn(&mut self, id: u64, now: Instant) -> Vec<String> {
        let Some(index) = self.open.iter().position(|(open, _)| *open == id) else {
            return Vec::new();
        };
        let (_, text) = self.open.remove(index).unwrap_or_default();
        if index == 0 {
            self.shown_at = now;
        }
        self.then_front(format!("  → answered elsewhere: {}", escaped(&text)))
    }

    /// A key's answer: the first question's id, and what to print; `None`
    /// with nothing open or before the first question is armed.
    pub(super) fn answer(&mut self, answer: Answer, now: Instant) -> Option<(u64, Vec<String>)> {
        if now.duration_since(self.shown_at) < self.arm_after {
            return None;
        }
        let (id, text) = self.open.pop_front()?;
        self.shown_at = now;
        let lines = self.then_front(format!("  → {answer:?}: {}", escaped(&text)));
        Some((id, lines))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const ARM: Duration = Duration::from_millis(600);

    /// Replay `lines` into an 8-row screen, as a tmux pane of 8 rows shows
    /// them, and return what is on it.
    fn screen(lines: &[String]) -> String {
        let (Some(rows), Some(cols)) =
            (std::num::NonZeroU16::new(8), std::num::NonZeroU16::new(80))
        else {
            return String::new();
        };
        let mut parser = vt100::Parser::new(rows, cols, 0);
        for line in lines {
            parser.process(format!("{line}\r\n").as_bytes());
        }
        parser.screen().contents()
    }

    /// A guest asks to press keys, sends notes until the question scrolls
    /// off an 8-row pane, then asks something harmless: `y` answers the
    /// question on screen, never one scrolled away.
    #[test]
    fn a_key_answers_the_question_on_screen() {
        let start = Instant::now();
        let mut pane = Pane::new(ARM, start);
        let mut printed = pane.question(1, "Mallory wants to press keys '1' enter".into(), start);
        for n in 1..=8 {
            printed.extend(pane.note(format!("· Mallory says: note {n}")));
        }
        printed.extend(pane.question(2, "Mallory wants to send prompt \"thanks\"".into(), start));
        let on_screen = screen(&printed);
        let later = start + ARM;
        let Some((id, said)) = pane.answer(Answer::Once, later) else {
            panic!("the key was ignored");
        };
        assert_eq!(id, 1);
        assert!(
            on_screen.contains("press keys '1' enter"),
            "y answered a question that was not on the pane:\n{on_screen}"
        );
        let last = on_screen.lines().rfind(|line| !line.trim().is_empty());
        assert!(
            last.is_some_and(|line| line.contains("press keys")),
            "{on_screen}"
        );
        // The answer names its question, and the next one comes first,
        // whole, with keys ignored for a moment again.
        assert!(said[0].contains("Once: Mallory wants to press keys"));
        assert!(said[1].contains("send prompt"));
        assert!(pane.answer(Answer::Once, later).is_none(), "not armed yet");
        assert_eq!(
            pane.answer(Answer::Deny, later + ARM).map(|(id, _)| id),
            Some(2)
        );
    }

    /// A question answered elsewhere is named, and the next one comes
    /// first.
    #[test]
    fn a_withdrawn_question_hands_over_to_the_next() {
        let start = Instant::now();
        let mut pane = Pane::new(ARM, start);
        pane.question(1, "one".into(), start);
        pane.question(2, "two".into(), start);
        let lines = pane.withdrawn(1, start + ARM);
        assert!(lines[0].contains("answered elsewhere: one"));
        assert!(lines[1].contains("> two"));
        assert!(pane.answer(Answer::Once, start + ARM).is_none(), "re-armed");
        assert!(pane.withdrawn(9, start).is_empty());
    }
}
