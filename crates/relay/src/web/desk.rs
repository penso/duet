//! What a session's host page shows: guest requests waiting for an answer
//! and recent notes, both sent by the host, and who has the page open.
//!
//! The host decides everything: the relay keeps what it was told to show,
//! passes the page's answers back, and never answers for the host.

use std::{collections::VecDeque, time::Instant};

use serde::Serialize;
use tokio::sync::watch;

use crate::token::TokenHash;

/// Questions shown at once; the host never has more open than it can ask.
const MAX_QUESTIONS: usize = 32;

/// Notes kept for a page that opens later.
const MAX_NOTES: usize = 40;

/// Longest text kept per question or note, in bytes. The host only sends
/// text a person can review, far shorter than this.
const MAX_TEXT: usize = 2_000;

/// Host pages open at once, per session.
pub(crate) const MAX_PAGES: usize = 4;

struct Question {
    id: u64,
    who: String,
    text: String,
    asked: Instant,
}

struct Note {
    text: String,
    at: Instant,
    /// The host waits for a visible page to say it drew this note.
    confirm: Option<u64>,
}

/// A question as the page receives it.
#[derive(Debug, Serialize)]
pub(crate) struct QuestionView {
    pub(crate) id: u64,
    pub(crate) who: String,
    pub(crate) text: String,
    pub(crate) age_secs: u64,
}

/// A note as the page receives it.
#[derive(Debug, Serialize)]
pub(crate) struct NoteView {
    pub(crate) text: String,
    pub(crate) age_secs: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) confirm: Option<u64>,
}

pub(crate) struct Desk {
    /// The host page's token; `None` when the host asked for no page, or
    /// once the page revoked it.
    token: Option<TokenHash>,
    questions: Vec<Question>,
    notes: VecDeque<Note>,
    /// Bumped on every change, so open pages redraw.
    changed: watch::Sender<u64>,
    /// Pages open and visible now.
    pub(crate) pages: usize,
}

impl Default for Desk {
    fn default() -> Self {
        Self {
            token: None,
            questions: Vec::new(),
            notes: VecDeque::new(),
            changed: watch::Sender::new(0),
            pages: 0,
        }
    }
}

/// `text` cut to [`MAX_TEXT`], holding no more memory than it keeps: the
/// host's frame it came from may be far longer.
fn clip(mut text: String) -> String {
    if text.len() > MAX_TEXT {
        let end = (0..=MAX_TEXT)
            .rev()
            .find(|i| text.is_char_boundary(*i))
            .unwrap_or(0);
        text.truncate(end);
    }
    text.shrink_to_fit();
    text
}

impl Desk {
    /// The most a desk holds: its questions (asker and text) and notes,
    /// with room for each one's other fields.
    pub(crate) const MAX_BYTES: usize =
        MAX_QUESTIONS * (2 * MAX_TEXT + 128) + MAX_NOTES * (MAX_TEXT + 128);

    pub(crate) fn with_token(token: TokenHash) -> Self {
        Self {
            token: Some(token),
            ..Self::default()
        }
    }

    /// Whether `token` opens this session's host page, compared in
    /// constant time.
    pub(crate) fn admits(&self, token: &str) -> bool {
        self.token.is_some_and(|hash| hash.matches(token))
    }

    /// End the host page for good: its link stops working, and open pages
    /// close on their next wake.
    pub(crate) fn revoke(&mut self) {
        self.token = None;
        self.bump();
    }

    /// Wake open pages: something they show changed.
    pub(crate) fn bump(&self) {
        self.changed.send_modify(|seq| *seq += 1);
    }

    pub(crate) fn watch(&self) -> watch::Receiver<u64> {
        self.changed.subscribe()
    }

    pub(crate) fn ask(&mut self, id: u64, who: String, text: String) {
        if self.questions.len() >= MAX_QUESTIONS || self.has_question(id) {
            return;
        }
        self.questions.push(Question {
            id,
            who: clip(who),
            text: clip(text),
            asked: Instant::now(),
        });
        self.bump();
    }

    pub(crate) fn forget(&mut self, id: u64) {
        let before = self.questions.len();
        self.questions.retain(|question| question.id != id);
        if self.questions.len() != before {
            self.bump();
        }
    }

    pub(crate) fn has_question(&self, id: u64) -> bool {
        self.questions.iter().any(|question| question.id == id)
    }

    pub(crate) fn note(&mut self, text: String, confirm: Option<u64>) {
        if self.notes.len() >= MAX_NOTES {
            self.notes.pop_front();
        }
        self.notes.push_back(Note {
            text: clip(text),
            at: Instant::now(),
            confirm,
        });
        self.bump();
    }

    /// A page drew note `id`: true the first time, so the host hears it
    /// once.
    pub(crate) fn seen(&mut self, id: u64) -> bool {
        self.notes
            .iter_mut()
            .find(|note| note.confirm == Some(id))
            .map(|note| note.confirm.take())
            .is_some()
    }

    pub(crate) fn questions(&self) -> Vec<QuestionView> {
        let now = Instant::now();
        self.questions
            .iter()
            .map(|question| QuestionView {
                id: question.id,
                who: question.who.clone(),
                text: question.text.clone(),
                age_secs: now.duration_since(question.asked).as_secs(),
            })
            .collect()
    }

    /// Newest first.
    pub(crate) fn notes(&self) -> Vec<NoteView> {
        let now = Instant::now();
        self.notes
            .iter()
            .rev()
            .map(|note| NoteView {
                text: note.text.clone(),
                age_secs: now.duration_since(note.at).as_secs(),
                confirm: note.confirm,
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn questions_and_notes_are_bounded_and_confirmed_once() {
        let mut desk = Desk::with_token(TokenHash::of("host"));
        assert!(desk.admits("host"));
        assert!(!desk.admits("guest"));
        for id in 0..100 {
            desk.ask(id, "guest Bob (codex, g2)".into(), "x".repeat(5_000));
        }
        assert_eq!(desk.questions().len(), MAX_QUESTIONS);
        assert!(desk.questions().iter().all(|q| q.text.len() == MAX_TEXT));
        desk.forget(3);
        assert!(!desk.has_question(3));
        for n in 0..100 {
            desk.note(format!("note {n}"), (n == 99).then_some(7));
        }
        let notes = desk.notes();
        assert_eq!(notes.len(), MAX_NOTES);
        assert_eq!(notes.first().map(|n| n.text.as_str()), Some("note 99"));
        assert!(desk.seen(7));
        assert!(!desk.seen(7), "a note is confirmed once");
        assert!(!desk.seen(8));
        desk.revoke();
        assert!(!desk.admits("host"), "a revoked link opens nothing");
    }

    /// A long text cut to the limit lets go of the rest: a host could
    /// otherwise make every question hold a whole frame.
    #[test]
    fn clipped_text_holds_only_what_it_keeps() {
        let clipped = clip("x".repeat(1 << 20));
        assert_eq!(clipped.len(), MAX_TEXT);
        assert!(clipped.capacity() <= 2 * MAX_TEXT, "{}", clipped.capacity());
    }

    #[test]
    fn without_a_token_nothing_opens_the_page() {
        let desk = Desk::default();
        assert!(!desk.admits(""));
        assert!(!desk.admits("anything"));
    }
}
