//! Guest-controlled text made safe to show the host person.

use duet_protocol::Input;

/// Longest description the supervisor is asked to review, in characters.
/// It wraps over a few rows of the approval bar.
pub(crate) const REVIEW_LIMIT: usize = 300;

/// A terminal-safe description of guest input, complete or not at all:
/// input too long to show in full is never described in part.
pub(crate) fn describe(who: &str, input: &Input) -> Option<String> {
    let question = format!("{who} wants to {}", what(input));
    (question.len() <= REVIEW_LIMIT).then_some(question)
}

/// What guest input does, safe to print and whole: `send prompt "hi"`.
pub(crate) fn what(input: &Input) -> String {
    match input {
        Input::Prompt { text } => format!("send prompt \"{}\"", escaped(text)),
        Input::Interrupt => "interrupt the agent (Escape)".into(),
        Input::Keys { keys } => {
            let keys: Vec<String> = keys.iter().map(ToString::to_string).collect();
            format!("press keys {}", escaped(&keys.join(" ")))
        },
    }
}

/// Guest-controlled text made safe to print in the host's terminal, cut
/// to `max_chars` with a mark. For notes only: questions use [`escaped`]
/// whole, after [`describe`] checked their length.
pub(crate) fn printable(text: &str, max_chars: usize) -> String {
    let mut out: String = escaped(text).chars().take(max_chars).collect();
    if out.len() < escaped(text).len() {
        out.push('…');
    }
    out
}

/// Only printable ASCII is shown as is; every other character is escaped
/// (`\n`, `\u{202e}`). So what the supervisor reads is exactly what the
/// guest sent, one column per character: no invisible, combining, wide,
/// or text-direction character can hide or reorder anything.
pub(crate) fn escaped(text: &str) -> String {
    let mut out = String::new();
    for c in text.chars() {
        match c {
            ' '..='~' => out.push(c),
            '\n' | '\r' | '\t' => out.extend(c.escape_default()),
            _ => out.extend(c.escape_unicode()),
        }
    }
    out
}
