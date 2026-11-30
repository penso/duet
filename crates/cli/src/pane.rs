//! A terminal multiplexer pane the agent already runs in: tmux or Herdr.
//!
//! `duet mcp` runs as a child of the agent, so it inherits the pane's
//! environment and can find, read, and type into that pane through the
//! multiplexer's own CLI.

use anyhow::{Context, bail};
use duet_protocol::{Key, wire::TermSize};
use serde_json::Value;
use tokio::process::Command;

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Pane {
    Tmux { id: String },
    Herdr { id: String },
}

/// What the pane is running, for the session label.
pub(crate) struct Found {
    pub(crate) pane: Pane,
    pub(crate) label: Option<String>,
}

impl Pane {
    /// The pane this process runs in, if any. Herdr first: Herdr can run
    /// inside tmux, and the innermost multiplexer is the one to share.
    pub(crate) async fn current() -> anyhow::Result<Found> {
        if std::env::var_os("HERDR_PANE_ID").is_some()
            || std::env::var_os("HC_TERMINAL_ID").is_some()
        {
            let out = run("herdr", &["pane", "current"]).await?;
            let json: Value =
                serde_json::from_str(&out).context("unexpected `herdr pane current` output")?;
            let pane = &json["result"]["pane"];
            let id = pane["pane_id"]
                .as_str()
                .context("herdr did not report a pane id")?;
            return Ok(Found {
                pane: Self::Herdr { id: id.to_owned() },
                label: pane["display_agent"].as_str().map(str::to_owned),
            });
        }
        if let Some(id) = std::env::var_os("TMUX_PANE") {
            let id = id.to_string_lossy().into_owned();
            let label = run(
                "tmux",
                &["display", "-p", "-t", &id, "#{pane_current_command}"],
            )
            .await
            .ok()
            .map(|out| out.trim().to_owned());
            return Ok(Found {
                pane: Self::Tmux { id },
                label,
            });
        }
        bail!(
            "this session is not in a tmux or Herdr pane, so duet cannot see its screen. \
             Run the agent with `duet share -- <agent>` instead."
        )
    }

    pub(crate) async fn size(&self) -> anyhow::Result<TermSize> {
        match self {
            Self::Tmux { id } => {
                let out = run(
                    "tmux",
                    &["display", "-p", "-t", id, "#{pane_width} #{pane_height}"],
                )
                .await?;
                let mut parts = out.split_whitespace().map(str::parse::<u16>);
                match (parts.next(), parts.next()) {
                    (Some(Ok(cols)), Some(Ok(rows))) => Ok(TermSize { cols, rows }),
                    _ => bail!("unexpected tmux size `{}`", out.trim()),
                }
            },
            Self::Herdr { id } => {
                let out = run("herdr", &["pane", "layout", "--pane", id]).await?;
                let json: Value = serde_json::from_str(&out)?;
                let panes = json["result"]["layout"]["panes"]
                    .as_array()
                    .context("no panes in layout")?;
                let rect = panes
                    .iter()
                    .find(|pane| pane["pane_id"] == id.as_str())
                    .map(|pane| &pane["rect"])
                    .context("pane missing from its layout")?;
                let dim = |key: &str| rect[key].as_u64().and_then(|n| u16::try_from(n).ok());
                match (dim("width"), dim("height")) {
                    (Some(cols), Some(rows)) => Ok(TermSize { cols, rows }),
                    _ => bail!("unexpected herdr pane size"),
                }
            },
        }
    }

    /// The visible screen, with colors, as a full redraw for the relay.
    pub(crate) async fn screen(&self) -> anyhow::Result<Vec<u8>> {
        let text = match self {
            Self::Tmux { id } => run("tmux", &["capture-pane", "-p", "-e", "-t", id]).await?,
            Self::Herdr { id } => {
                run(
                    "herdr",
                    &[
                        "pane", "read", id, "--source", "visible", "--format", "ansi",
                    ],
                )
                .await?
            },
        };
        Ok(redraw(&text))
    }

    pub(crate) async fn send_text(&self, text: &str) -> anyhow::Result<()> {
        match self {
            Self::Tmux { id } => run("tmux", &["send-keys", "-t", id, "-l", "--", text]).await,
            // `--` so a prompt starting with `-` is text, not an option.
            Self::Herdr { id } => run("herdr", &["pane", "send-text", id, "--", text]).await,
        }
        .map(drop)
    }

    pub(crate) async fn send_keys(&self, keys: &[Key]) -> anyhow::Result<()> {
        for key in keys {
            if let Key::Char(c) = key {
                self.send_text(&c.to_string()).await?;
                continue;
            }
            match self {
                Self::Tmux { id } => run("tmux", &["send-keys", "-t", id, tmux_key(*key)]).await?,
                Self::Herdr { id } => {
                    run("herdr", &["pane", "send-keys", id, herdr_key(*key)]).await?
                },
            };
        }
        Ok(())
    }

    /// Open `command` in a small pane below this one, without focusing it.
    pub(crate) async fn split_below(&self, command: &[String]) -> anyhow::Result<()> {
        let line = command
            .iter()
            .map(|arg| shell_quote(arg))
            .collect::<Vec<_>>()
            .join(" ");
        match self {
            Self::Tmux { id } => {
                run(
                    "tmux",
                    &["split-window", "-d", "-v", "-l", "8", "-t", id, &line],
                )
                .await?;
            },
            Self::Herdr { id } => {
                let out = run(
                    "herdr",
                    &["pane", "split", id, "--direction", "down", "--no-focus"],
                )
                .await?;
                let json: Value = serde_json::from_str(&out)?;
                let new =
                    find_pane_id(&json["result"]).context("herdr did not report the new pane")?;
                run("herdr", &["pane", "run", &new, &line]).await?;
            },
        }
        Ok(())
    }
}

/// The first `pane_id` in a Herdr result that is not nested under `layout`.
fn find_pane_id(result: &Value) -> Option<String> {
    result
        .get("pane")
        .and_then(|pane| pane["pane_id"].as_str())
        .or_else(|| result["pane_id"].as_str())
        .map(str::to_owned)
}

fn tmux_key(key: Key) -> &'static str {
    match key {
        Key::Enter => "Enter",
        Key::Escape => "Escape",
        Key::Tab => "Tab",
        Key::Backspace => "BSpace",
        Key::Up => "Up",
        Key::Down => "Down",
        Key::Left => "Left",
        Key::Right => "Right",
        Key::CtrlC => "C-c",
        Key::CtrlD => "C-d",
        Key::Char(_) => "",
    }
}

fn herdr_key(key: Key) -> &'static str {
    match key {
        Key::Enter => "enter",
        Key::Escape => "esc",
        Key::Tab => "tab",
        Key::Backspace => "backspace",
        Key::Up => "up",
        Key::Down => "down",
        Key::Left => "left",
        Key::Right => "right",
        Key::CtrlC => "ctrl+c",
        Key::CtrlD => "ctrl+d",
        Key::Char(_) => "",
    }
}

/// Clear, home, then the captured lines with terminal line endings.
fn redraw(text: &str) -> Vec<u8> {
    let body = text.trim_end_matches('\n').replace('\n', "\r\n");
    format!("\x1b[0m\x1b[H\x1b[2J{body}").into_bytes()
}

fn shell_quote(arg: &str) -> String {
    if !arg.is_empty()
        && arg
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || "-_./:=@".contains(c))
    {
        return arg.to_owned();
    }
    format!("'{}'", arg.replace('\'', r"'\''"))
}

async fn run(program: &str, args: &[&str]) -> anyhow::Result<String> {
    let output = Command::new(program)
        .args(args)
        .kill_on_drop(true)
        .output()
        .await
        .with_context(|| format!("could not run {program}"))?;
    if !output.status.success() {
        bail!(
            "{program} {} failed: {}",
            args.first().copied().unwrap_or_default(),
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }
    Ok(String::from_utf8_lossy(&output.stdout).into_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn redraw_clears_and_uses_crlf() {
        assert_eq!(redraw("a\nb\n\n"), b"\x1b[0m\x1b[H\x1b[2Ja\r\nb".to_vec());
    }

    #[test]
    fn shell_quoting_is_safe() {
        assert_eq!(shell_quote("/usr/bin/duet"), "/usr/bin/duet");
        assert_eq!(shell_quote("a b"), "'a b'");
        assert_eq!(shell_quote("it's"), r"'it'\''s'");
        assert_eq!(shell_quote("$(rm -rf /)"), "'$(rm -rf /)'");
    }
}
