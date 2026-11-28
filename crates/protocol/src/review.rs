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
matters: a bug, a risk, a wrong assumption, a missed step. Use severity info, warn, or \
blocker, and refs for the files, lines, or commits you mean. To follow along, call \
wait_for_change with turn set to true and the seq you last read: it answers when a turn \
ends. Stay quiet when all is well; you cannot type into the session.";

/// Longest summary kept, in characters.
pub const MAX_SUMMARY_CHARS: usize = 1_000;

/// References kept per note, and the longest one, in characters.
pub const MAX_REFS: usize = 8;
pub const MAX_REF_CHARS: usize = 200;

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
    /// The note within its limits: the summary and each reference cut,
    /// references past [`MAX_REFS`] and empty ones dropped. Characters are
    /// kept as sent; whoever shows the note escapes them.
    #[must_use]
    pub fn bounded(self) -> Self {
        Self {
            summary: cut(self.summary.trim(), MAX_SUMMARY_CHARS),
            severity: self.severity,
            refs: self
                .refs
                .iter()
                .map(|reference| cut(reference.trim(), MAX_REF_CHARS))
                .filter(|reference| !reference.is_empty())
                .take(MAX_REFS)
                .collect(),
        }
    }
}

fn cut(text: &str, max_chars: usize) -> String {
    let mut out: String = text.chars().take(max_chars).collect();
    if text.chars().count() > max_chars {
        out.push('…');
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn notes_are_bounded() {
        let review = Review {
            summary: format!("  {}  ", "a".repeat(MAX_SUMMARY_CHARS + 50)),
            severity: Severity::Blocker,
            refs: std::iter::once(" ".to_owned())
                .chain((0..20).map(|i| format!("src/{i}.rs:{}", "9".repeat(300))))
                .collect(),
        }
        .bounded();
        assert_eq!(review.summary.chars().count(), MAX_SUMMARY_CHARS + 1);
        assert!(review.summary.ends_with('…'));
        assert_eq!(review.refs.len(), MAX_REFS);
        assert!(review.refs[0].starts_with("src/0.rs"), "{:?}", review.refs);
        assert!(
            review
                .refs
                .iter()
                .all(|r| r.chars().count() <= MAX_REF_CHARS + 1)
        );
        assert_eq!(review.severity, Severity::Blocker);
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
