//! Who is at this machine, for names others see: the host named in an
//! invite, a guest named when its agent joins a share.

use std::{process::Stdio, time::Duration};

use duet_protocol::guest::clean_name;
use tokio::process::Command;

/// Longer than `git config` ever takes; a hung git names no one.
const GIT_TIMEOUT: Duration = Duration::from_secs(2);

/// The person's name from git (`user.name`), cleaned the way duet shows
/// guest names; `None` when git has none.
pub(crate) async fn name() -> Option<String> {
    let run = Command::new("git")
        .args(["config", "--get", "user.name"])
        .env("GIT_TERMINAL_PROMPT", "0")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .output();
    let output = tokio::time::timeout(GIT_TIMEOUT, run).await.ok()?.ok()?;
    if !output.status.success() {
        return None;
    }
    named(&String::from_utf8_lossy(&output.stdout))
}

/// A name as duet shows it, or `None` when nothing printable is left.
fn named(raw: &str) -> Option<String> {
    let raw = raw.trim();
    if raw.is_empty() {
        return None;
    }
    let name = clean_name(raw);
    (name != clean_name("")).then_some(name)
}

/// `Alice's`, or `my` without a name: how an invite names whose session it is.
pub(crate) fn possessive(name: Option<&str>) -> String {
    match name {
        Some(name) => format!("{name}'s"),
        None => "my".into(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_are_cleaned_and_never_empty() {
        assert_eq!(named("Alice Martin\n").as_deref(), Some("Alice Martin"));
        assert_eq!(named("  \n"), None);
        assert_eq!(named("\u{202e}\u{7}"), None, "nothing printable is no name");
        assert_eq!(named("Bob\u{1b}[31m").as_deref(), Some("Bob31m"));
    }

    #[test]
    fn invites_say_whose_session() {
        assert_eq!(possessive(Some("Bob")), "Bob's");
        assert_eq!(possessive(None), "my");
    }
}
