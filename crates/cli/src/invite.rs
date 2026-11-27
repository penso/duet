//! What `tma share` prints so a session can be passed around in chat.

use std::time::Duration;

use tma_protocol::Mode;

/// The text shown to the host once the session is open. The quoted block is
/// meant to be pasted as-is into Slack or straight into a friend's agent.
pub(crate) fn banner(label: &str, mode: Mode, ttl: Duration, link: &str) -> String {
    let minutes = ttl.as_secs().div_ceil(60);
    let mode = match mode {
        Mode::ReadOnly => "read-only",
        Mode::Ask => "ask",
        Mode::Auto => "auto",
        Mode::Bypass => "bypass",
    };
    format!(
        "
tma: sharing `{label}` ({mode}, {minutes} min). Anyone with the link can join.

Paste this in Slack, or straight into an agent:
------------------------------------------------------------------------
Join my live `{label}` session with tma ({mode}): fetch {link} and follow
its instructions to connect over MCP.
------------------------------------------------------------------------

"
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn banner_carries_the_link_and_mode() {
        let text = banner(
            "claude",
            Mode::Auto,
            Duration::from_secs(90),
            "https://r/j/a/b",
        );
        assert!(text.contains("fetch https://r/j/a/b and follow"));
        assert!(text.contains("(auto, 2 min)"));
    }
}
