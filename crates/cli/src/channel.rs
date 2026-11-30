//! Claude Code channels: an MCP server that declares the `claude/channel`
//! capability can push `notifications/claude/channel` events into the
//! session as messages. It is a research preview (Claude Code 2.1.80 and
//! later) and Claude Code only listens when started with
//! `--dangerously-load-development-channels server:duet` (or `--channels`
//! with an allowed entry). Events are not acknowledged and are dropped
//! silently otherwise, so duet only uses a channel when the parent's own
//! command line enables it, and keeps the inbox for everything else.

use serde_json::{Value, json};
use tokio::sync::mpsc;

/// The name `duet install` registers the server under.
pub(crate) const SERVER_NAME: &str = "duet";

/// The first Claude Code version with channels.
const MIN_VERSION: (u32, u32, u32) = (2, 1, 80);

pub(crate) const CAPABILITY: &str = "claude/channel";
const METHOD: &str = "notifications/claude/channel";

/// Notifications for the MCP server to write to its client.
#[derive(Clone)]
pub(crate) struct Channel(mpsc::Sender<Value>);

impl Channel {
    pub(crate) fn new(notifications: mpsc::Sender<Value>) -> Self {
        Self(notifications)
    }

    /// Push `text`, already framed as a guest's (`framing::block`).
    pub(crate) async fn prompt(&self, text: &str) -> anyhow::Result<()> {
        let notification = json!({
            "jsonrpc": "2.0",
            "method": METHOD,
            "params": {
                "content": text,
                "meta": { "sender": "duet_guest" },
            },
        });
        self.0
            .send(notification)
            .await
            .map_err(|_| anyhow::anyhow!("the MCP connection closed"))
    }
}

/// Whether a Claude Code started with `args` at `version` listens to
/// this server's channel.
pub(crate) fn enabled(args: &[String], version: Option<&str>) -> bool {
    version
        .and_then(parse_version)
        .is_some_and(|v| v >= MIN_VERSION)
        && names_this_server(args)
}

fn names_this_server(args: &[String]) -> bool {
    let wanted = format!("server:{SERVER_NAME}");
    let mut in_flag = false;
    for arg in args {
        let value = if let Some(flag) = arg.strip_prefix("--") {
            let (name, value) = flag.split_once('=').unwrap_or((flag, ""));
            in_flag = matches!(name, "channels" | "dangerously-load-development-channels");
            if value.is_empty() {
                continue;
            }
            value
        } else if in_flag {
            arg.as_str()
        } else {
            continue;
        };
        if value.split(',').any(|entry| entry.trim() == wanted) {
            return true;
        }
    }
    false
}

/// `2.1.318` or `2.1.318 (Claude Code)` as numbers.
fn parse_version(version: &str) -> Option<(u32, u32, u32)> {
    let mut parts = version.split_whitespace().next()?.split('.');
    let mut next = || parts.next()?.parse().ok();
    Some((next()?, next()?, next().unwrap_or(0)))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(line: &str) -> Vec<String> {
        line.split_whitespace().map(str::to_owned).collect()
    }

    #[test]
    fn only_a_parent_that_loads_this_channel_enables_it() {
        let on = "claude --dangerously-load-development-channels server:duet";
        assert!(enabled(&args(on), Some("2.1.318")));
        assert!(enabled(
            &args("claude --channels server:other server:duet --model opus"),
            Some("2.1.80")
        ));
        assert!(enabled(
            &args("claude --channels=server:duet"),
            Some("3.0.0")
        ));
        assert!(!enabled(&args(on), Some("2.1.79")));
        assert!(!enabled(&args(on), None));
        assert!(!enabled(&args("claude server:duet"), Some("2.1.318")));
        assert!(!enabled(
            &args("claude --channels server:duetx --model server:duet"),
            Some("2.1.318")
        ));
    }

    #[tokio::test]
    async fn prompts_become_channel_notifications() -> anyhow::Result<()> {
        let (tx, mut rx) = mpsc::channel(1);
        Channel::new(tx).prompt("run the tests").await?;
        let notification = rx
            .recv()
            .await
            .ok_or_else(|| anyhow::anyhow!("nothing sent"))?;
        assert_eq!(notification["method"], METHOD);
        assert!(notification.get("id").is_none());
        let content = notification["params"]["content"]
            .as_str()
            .unwrap_or_default();
        assert_eq!(
            content, "run the tests",
            "framed by the sink, sent as given"
        );
        Ok(())
    }
}
