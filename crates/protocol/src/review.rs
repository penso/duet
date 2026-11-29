//! Review notes: what a reviewer guest posts for the host to read.
//!
//! A note is untrusted text from someone other than the host. The relay
//! bounds it when it is posted and the host bounds it again, because the
//! relay is untrusted too; the host escapes it before showing it, and never
//! hands it to its agent unless the person forwards it.

use serde::{Deserialize, Serialize};

/// What a reviewer agent is told to do, on the invite page, in the paste
/// block, and in the MCP instructions: one place, so they never disagree.
pub const REVIEWER_PROMPT: &str = "You are a reviewer: after each turn of the host's agent, \
read the conversation (or screen), and the code's diff when you can see it, and call post_review only when something \
matters: a bug, a risk, a wrong assumption, a missed step, in a sentence or two (200 \
characters at most, refs included). Use severity info, warn, or blocker, and refs for the files, lines, or commits you mean. To follow along, call \
wait_for_change with turn set to true and the seq you last read: it answers when a turn \
ends. Stay quiet when all is well; you cannot type into the session.";

/// Longest note, in characters: its summary and refs together. Small
/// enough that a whole note fits on the host's bar and in the question
/// that asks the person whether to forward it, so no note is ever shown
/// or forwarded in part.
pub const MAX_NOTE_CHARS: usize = 200;

/// References kept per note.
pub const MAX_REFS: usize = 4;

/// How much a note matters, as its reviewer sees it.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Severity {
    #[default]
    Info,
    Warn,
    /// Something the reviewer thinks must change before going on.
    Blocker,
}

impl Severity {
    #[must_use]
    pub fn name(self) -> &'static str {
        match self {
            Self::Info => "info",
            Self::Warn => "warn",
            Self::Blocker => "blocker",
        }
    }
}

/// One review note: what the reviewer says, how much it matters, and what
/// it is about (files, lines, commits, turns), as the reviewer wrote them.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Review {
    pub summary: String,
    #[serde(default)]
    pub severity: Severity,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub refs: Vec<String>,
}

impl Review {
    /// Characters the note takes: its summary and refs together.
    #[must_use]
    pub fn chars(&self) -> usize {
        let refs: usize = self.refs.iter().map(|r| r.chars().count()).sum();
        self.summary.chars().count() + refs
    }

    /// Whether the note, trimmed, is within [`MAX_NOTE_CHARS`] and
    /// [`MAX_REFS`]: the relay refuses one that is not, so notes stay whole.
    #[must_use]
    pub fn fits(&self) -> bool {
        let trimmed = self.clone().trimmed();
        trimmed.refs.len() <= MAX_REFS && trimmed.chars() <= MAX_NOTE_CHARS
    }

    /// The note within its limits, for whoever cannot refuse it (the host,
    /// which does not trust the relay): trimmed, empty refs dropped, the
    /// summary cut to [`MAX_NOTE_CHARS`] with a mark, and refs kept only
    /// while they fit beside it. Characters are kept as sent; whoever shows
    /// the note escapes them.
    #[must_use]
    pub fn bounded(self) -> Self {
        let trimmed = self.trimmed();
        let summary = cut(&trimmed.summary, MAX_NOTE_CHARS);
        let mut room = MAX_NOTE_CHARS.saturating_sub(summary.chars().count());
        let refs = trimmed
            .refs
            .into_iter()
            .take(MAX_REFS)
            .take_while(|reference| {
                let chars = reference.chars().count();
                let fits = chars <= room;
                room = room.saturating_sub(chars);
                fits
            })
            .collect();
        Self {
            summary,
            severity: trimmed.severity,
            refs,
        }
    }

    fn trimmed(self) -> Self {
        Self {
            summary: self.summary.trim().to_owned(),
            severity: self.severity,
            refs: self
                .refs
                .iter()
                .map(|reference| reference.trim().to_owned())
                .filter(|reference| !reference.is_empty())
                .collect(),
        }
    }
}

/// `text` cut to `max_chars`, the last one a mark when it was cut.
fn cut(text: &str, max_chars: usize) -> String {
    if text.chars().count() <= max_chars {
        return text.to_owned();
    }
    let mut out: String = text.chars().take(max_chars.saturating_sub(1)).collect();
    out.push('…');
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn notes_are_bounded_whole() {
        let review = Review {
            summary: format!("  {}  ", "a".repeat(MAX_NOTE_CHARS + 50)),
            severity: Severity::Blocker,
            refs: vec!["src/a.rs:1".into()],
        };
        assert!(!review.fits());
        let review = review.bounded();
        assert_eq!(review.chars(), MAX_NOTE_CHARS);
        assert!(review.summary.ends_with('…'));
        assert!(review.refs.is_empty(), "no room left for refs");
        assert_eq!(review.severity, Severity::Blocker);

        let review = Review {
            summary: "  The parser drops the last line.  ".into(),
            severity: Severity::Warn,
            refs: std::iter::once(" ".to_owned())
                .chain((0..10).map(|i| format!("src/{i}.rs:40")))
                .collect(),
        };
        assert!(!review.fits(), "too many refs");
        let bounded = review.bounded();
        assert_eq!(bounded.summary, "The parser drops the last line.");
        assert_eq!(bounded.refs.len(), MAX_REFS);
        assert!(bounded.fits());
        assert_eq!(bounded.clone().bounded(), bounded, "bounding is stable");
    }

    #[test]
    fn severity_defaults_to_info_on_the_wire() -> Result<(), serde_json::Error> {
        let review: Review = serde_json::from_str(r#"{"summary":"looks fine"}"#)?;
        assert_eq!(review.severity, Severity::Info);
        assert!(review.refs.is_empty());
        let json = serde_json::to_string(&Review {
            severity: Severity::Warn,
            ..review
        })?;
        assert_eq!(json, r#"{"summary":"looks fine","severity":"warn"}"#);
        Ok(())
    }
}
