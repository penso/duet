//! `duet join <link>`: watch a shared session live, read-only. The viewer
//! is an MCP guest like any other: it reads the screen or the conversation
//! with the session's own tools and redraws when it changes.

use std::{
    io::{IsTerminal, Write},
    time::Duration,
};

use anyhow::Context;
use crossterm::{
    cursor::{Hide, MoveTo, Show},
    execute, queue,
    style::{Attribute, Print, SetAttribute},
    terminal::{self, Clear, ClearType, EnterAlternateScreen, LeaveAlternateScreen},
};
use duet_protocol::injection::untrusted_body;
use serde_json::{Value, json};

use super::{Target, channel::Channel, sanitize};

const POLL: Duration = Duration::from_millis(500);

/// What the session shares, from `session_info`.
struct Info {
    label: String,
    mode: String,
    tool: String,
    /// The host records the session.
    recorded: bool,
}

pub(crate) async fn run(target: Target) -> anyhow::Result<()> {
    let mut channel = Channel::open(target).await?;
    channel
        .call(
            1,
            "initialize",
            json!({
                "protocolVersion": duet_relay::PROTOCOL_VERSION,
                "capabilities": {},
                "clientInfo": { "name": "duet-join", "version": env!("CARGO_PKG_VERSION") },
            }),
        )
        .await?;
    channel.notify("notifications/initialized").await?;
    let info = session_info(&mut channel).await?;
    if !std::io::stdout().is_terminal() {
        // Piped: one snapshot.
        let text = read(&mut channel, 3, &info).await?;
        println!("{}", sanitize(&text));
        channel.leave().await;
        return Ok(());
    }
    let mut screen = Screen::enter()?;
    let mut shown = None;
    let mut id = 3;
    let ended = loop {
        id += 1;
        let text = match read(&mut channel, id, &info).await {
            Ok(text) => text,
            Err(error) => break format!("{error:#}"),
        };
        if shown.as_ref() != Some(&text) {
            screen.draw(&info, &text)?;
            shown = Some(text);
        }
        tokio::select! {
            () = tokio::time::sleep(POLL) => {},
            _ = tokio::signal::ctrl_c() => break "you left".to_owned(),
        }
    };
    drop(screen);
    channel.leave().await;
    eprintln!(
        "duet: stopped watching `{}`: {}",
        info.label,
        sanitize(&ended)
    );
    Ok(())
}

async fn session_info(channel: &mut Channel) -> anyhow::Result<Info> {
    let result = channel
        .call(2, "tools/call", json!({ "name": "session_info" }))
        .await?;
    let info: Value = serde_json::from_str(text(&result)?)
        .context("the session's description is not what duet sends")?;
    Ok(Info::from_session_info(&info))
}

impl Info {
    fn from_session_info(info: &Value) -> Self {
        let field = |name: &str| info[name].as_str().unwrap_or_default().to_owned();
        Self {
            label: sanitize(&field("shared")),
            mode: sanitize(&field("mode")),
            recorded: info["recorded"] == true,
            tool: match field("read_with").as_str() {
                "read_conversation" => "read_conversation".into(),
                _ => "read_screen".into(),
            },
        }
    }

    /// The line above what the viewer shows.
    fn header(&self) -> String {
        format!(
            " duet: watching `{}` ({}), read-only{}. Ctrl-C to leave.",
            self.label,
            self.mode,
            if self.recorded {
                ", recorded by the host"
            } else {
                ""
            },
        )
    }
}

/// The session's screen or conversation now.
async fn read(channel: &mut Channel, id: u64, info: &Info) -> anyhow::Result<String> {
    let result = channel
        .call(id, "tools/call", json!({ "name": info.tool }))
        .await?;
    let body = text(&result)?;
    if result["isError"] == true {
        anyhow::bail!("{}", sanitize(body));
    }
    Ok(content(body).to_owned())
}

/// What a person sees of a read: a screen starts with its size and cursor,
/// then `---`, then the content as an untrusted-data block (plain from
/// older relays). The block is for agents; a person sees what is inside.
fn content(body: &str) -> &str {
    let content = body
        .split_once("\n---\n")
        .map_or(body, |(_, screen)| screen);
    untrusted_body(content).unwrap_or(content)
}

fn text(result: &Value) -> anyhow::Result<&str> {
    result["content"][0]["text"]
        .as_str()
        .context("the session answered without text")
}

/// The alternate screen, left on drop even on error.
struct Screen;

impl Screen {
    fn enter() -> std::io::Result<Self> {
        execute!(std::io::stdout(), EnterAlternateScreen, Hide)?;
        Ok(Self)
    }

    fn draw(&mut self, info: &Info, text: &str) -> std::io::Result<()> {
        // Some terminals (and pseudo-terminals) report no size at all.
        let (cols, rows) = match terminal::size() {
            Ok((cols, rows)) if cols > 0 && rows > 0 => (cols, rows),
            _ => (80, 24),
        };
        let (cols, rows) = (usize::from(cols), usize::from(rows));
        let clean = sanitize(text);
        let lines: Vec<&str> = clean.lines().collect();
        let room = rows.saturating_sub(1);
        // A conversation grows at the bottom: show its end.
        let start = if info.tool == "read_conversation" {
            lines.len().saturating_sub(room)
        } else {
            0
        };
        let header = info.header();
        let mut out = std::io::stdout();
        queue!(
            out,
            MoveTo(0, 0),
            Clear(ClearType::All),
            SetAttribute(Attribute::Reverse),
            Print(fit(&header, cols)),
            SetAttribute(Attribute::Reset),
        )?;
        for (row, line) in lines.iter().skip(start).take(room).enumerate() {
            let row = u16::try_from(row + 1).unwrap_or(u16::MAX);
            queue!(out, MoveTo(0, row), Print(fit(line, cols)))?;
        }
        out.flush()
    }
}

impl Drop for Screen {
    fn drop(&mut self) {
        let _ = execute!(std::io::stdout(), Show, LeaveAlternateScreen);
    }
}

fn fit(line: &str, cols: usize) -> String {
    line.chars().take(cols).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lines_fit_the_terminal() {
        assert_eq!(fit("abcdef", 3), "abc");
        assert_eq!(fit("ab", 3), "ab");
    }

    #[test]
    fn the_header_says_when_the_host_records() {
        let info = |recorded| {
            Info::from_session_info(&json!({
                "shared": "claude", "mode": "ask", "recorded": recorded,
            }))
        };
        assert!(info(true).header().contains(", recorded by the host"));
        assert!(!info(false).header().contains("recorded"));
        // A relay that predates recording sends no field at all.
        let old = Info::from_session_info(&json!({ "shared": "claude", "mode": "ask" }));
        assert!(!old.header().contains("recorded"));
    }

    #[test]
    fn people_see_inside_the_untrusted_block() {
        let screen = duet_protocol::injection::untrusted_block("screen", "$ ls\nREADME.md");
        let body = format!("80x24, cursor 0,1\n---\n{screen}");
        assert_eq!(content(&body), "$ ls\nREADME.md");
        let conversation = duet_protocol::injection::untrusted_block("conversation", "hi");
        assert_eq!(content(&conversation), "hi");
        // Older relays send it plain.
        assert_eq!(content("80x24\n---\n$ ls"), "$ ls");
        assert_eq!(content("plain"), "plain");
    }
}
