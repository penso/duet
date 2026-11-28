//! Reaching a specialist with its briefing and waiting for its answer:
//! a command started on this machine, or a long-lived shared session
//! joined as a guest. Either way the answer can also arrive as a
//! `send_message` on the read-only share made for it (`notes`).

use std::{path::Path, process::Stdio, time::Duration};

use anyhow::Context as _;
use secrecy::{ExposeSecret as _, SecretString};
use serde_json::{Value, json};
use tokio::{
    io::{AsyncReadExt as _, AsyncWriteExt as _},
    sync::mpsc,
};

use crate::join::{Target, channel::Channel};

/// Most of a command's output kept as its answer.
pub(crate) const MAX_OUTPUT: usize = 32 * 1024;

/// Variables that lead to the host's own terminal or chat: a specialist
/// started here never gets them.
const HOST_VARS: [&str; 8] = [
    "TMUX",
    "TMUX_PANE",
    "HERDR_PANE_ID",
    "HC_TERMINAL_ID",
    "SHEPRD_CHAT_ENDPOINT",
    "ZELLIJ",
    "ZELLIJ_SESSION_NAME",
    "CLAUDE_CODE_SESSION_ID",
];

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Ended {
    Answered { text: String, cut: bool },
    TimedOut,
    Failed(String),
}

/// Start `command` in a new private directory, give it `briefing` on
/// stdin, and take its output (or a note on the share) as the answer.
/// `{mcp_config}` in its arguments becomes an MCP config file that reaches
/// the share through `tma join --mcp`. The link itself is never put in a
/// command line, where other users of this machine could read it: it is in
/// `TMA_SPECIALIST_LINK`, and in the config's `env`.
pub(crate) async fn command(
    command: &[String],
    briefing: &str,
    link: &str,
    notes: mpsc::Receiver<String>,
    timeout: Duration,
) -> Ended {
    let dir = match crate::approve::private_dir() {
        Ok(dir) => dir,
        Err(error) => return Ended::Failed(format!("{error:#}")),
    };
    let ended = run_command(command, briefing, link, &dir, notes, timeout).await;
    let _ = tokio::fs::remove_dir_all(&dir).await;
    ended
}

async fn run_command(
    command: &[String],
    briefing: &str,
    link: &str,
    dir: &Path,
    mut notes: mpsc::Receiver<String>,
    timeout: Duration,
) -> Ended {
    let config = dir.join("mcp.json");
    if let Err(error) = write_mcp_config(&config, link) {
        return Ended::Failed(format!("{error:#}"));
    }
    let config_path = config.to_string_lossy();
    let args: Vec<String> = command
        .iter()
        .map(|arg| arg.replace("{mcp_config}", &config_path))
        .collect();
    let Some((program, rest)) = args.split_first() else {
        return Ended::Failed("the specialist has no command".into());
    };
    let mut child = tokio::process::Command::new(program);
    child
        .args(rest)
        .current_dir(dir)
        .env("TMA_SPECIALIST_LINK", link)
        .env("TMA_SPECIALIST_MCP_CONFIG", config.as_os_str())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true);
    for var in HOST_VARS {
        child.env_remove(var);
    }
    let mut child = match child.spawn() {
        Ok(child) => child,
        Err(error) => return Ended::Failed(format!("could not start `{program}`: {error}")),
    };
    if let Some(mut stdin) = child.stdin.take() {
        let briefing = briefing.to_owned();
        tokio::spawn(async move {
            let _ = stdin.write_all(briefing.as_bytes()).await;
        });
    }
    let Some(mut stdout) = child.stdout.take() else {
        return Ended::Failed("no output from the specialist".into());
    };
    // Dropping `child` (the timeout, or a note first) kills it.
    let finished = async move {
        let (output, cut) = read_bounded(&mut stdout).await;
        let status = child.wait().await;
        (output, cut, status)
    };
    tokio::select! {
        (output, cut, status) = finished => {
            let text = String::from_utf8_lossy(&output).trim().to_owned();
            match status {
                Ok(status) if status.success() && !text.is_empty() => Ended::Answered { text, cut },
                Ok(status) if text.is_empty() => {
                    Ended::Failed(format!("the specialist ended without an answer ({status})"))
                },
                Ok(status) => Ended::Failed(format!("the specialist failed ({status})")),
                Err(error) => Ended::Failed(format!("the specialist failed: {error}")),
            }
        },
        Some(text) = notes.recv() => Ended::Answered { text, cut: false },
        () = tokio::time::sleep(timeout) => Ended::TimedOut,
    }
}

/// Up to [`MAX_OUTPUT`] bytes, reading the rest to its end so the
/// command never blocks on a full pipe; whether anything was cut.
async fn read_bounded(pipe: &mut (impl tokio::io::AsyncRead + Unpin)) -> (Vec<u8>, bool) {
    let mut kept = Vec::new();
    let mut cut = false;
    let mut buffer = [0_u8; 8192];
    loop {
        match pipe.read(&mut buffer).await {
            Ok(0) | Err(_) => return (kept, cut),
            Ok(read) => {
                let room = MAX_OUTPUT.saturating_sub(kept.len());
                kept.extend_from_slice(&buffer[..read.min(room)]);
                cut |= read > room;
            },
        }
    }
}

/// `{"mcpServers": {"tma": …}}`: the share's guest tools through this
/// binary's `tma join --mcp`, the link in its environment
/// (`TMA_JOIN_LINK`), readable by its owner only.
fn write_mcp_config(path: &Path, link: &str) -> anyhow::Result<()> {
    use std::{io::Write as _, os::unix::fs::OpenOptionsExt as _};
    let exe = std::env::current_exe().context("cannot find the tma binary")?;
    let config = json!({
        "mcpServers": {
            "tma": {
                "type": "stdio",
                "command": exe.to_string_lossy(),
                "args": ["join", "--mcp"],
                "env": { "TMA_JOIN_LINK": link },
            },
        },
    });
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)?;
    file.write_all(config.to_string().as_bytes())?;
    Ok(())
}

/// Join the specialist's shared session as a guest, send `invitation` as
/// a prompt (its own supervisor decides whether it reaches the agent), and
/// wait for the answer as a note on a share made for it.
pub(crate) async fn link(
    link: &SecretString,
    invitation: &str,
    mut notes: mpsc::Receiver<String>,
    timeout: Duration,
) -> Ended {
    let asked = async {
        let target = Target::parse(link.expose_secret())?;
        let mut channel = Channel::open(target).await?;
        let sent = prompt(&mut channel, invitation).await;
        Ok::<_, anyhow::Error>((channel, sent))
    };
    let started = tokio::time::Instant::now();
    let (channel, sent) = match tokio::time::timeout(timeout, asked).await {
        Err(_) => return Ended::TimedOut,
        Ok(Err(error)) => {
            return Ended::Failed(format!("could not reach the specialist: {error:#}"));
        },
        Ok(Ok(asked)) => asked,
    };
    let ended = match sent {
        Err(why) => Ended::Failed(why),
        Ok(()) => {
            let left = timeout.saturating_sub(started.elapsed());
            match tokio::time::timeout(left, notes.recv()).await {
                Ok(Some(text)) => Ended::Answered { text, cut: false },
                Ok(None) => Ended::Failed("the share for the specialist ended".into()),
                Err(_) => Ended::TimedOut,
            }
        },
    };
    channel.leave().await;
    ended
}

async fn prompt(channel: &mut Channel, text: &str) -> Result<(), String> {
    let call = async {
        channel
            .call(
                1,
                "initialize",
                json!({
                    "protocolVersion": tma_relay::PROTOCOL_VERSION,
                    "capabilities": {},
                    // Short: the specialist's supervisor reads it with every question.
                    "clientInfo": { "name": "tma", "version": env!("CARGO_PKG_VERSION") },
                }),
            )
            .await?;
        channel.notify("notifications/initialized").await?;
        channel
            .call(
                2,
                "tools/call",
                json!({ "name": "send_prompt", "arguments": { "text": text } }),
            )
            .await
    };
    let result: Value = call
        .await
        .map_err(|error| format!("could not reach the specialist: {error:#}"))?;
    if result["isError"] == true {
        let said = result["content"][0]["text"].as_str().unwrap_or("refused");
        return Err(format!(
            "the specialist's session did not take the question: {}",
            crate::host::printable(said, 200)
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sh(script: &str) -> Vec<String> {
        vec!["/bin/sh".into(), "-c".into(), script.into()]
    }

    #[tokio::test]
    async fn a_command_answers_with_its_output() {
        let (_note, first_note) = mpsc::channel(1);
        let ended = command(
            &sh(
                "read -r line; echo \"got: $line\"; echo \"link: $TMA_SPECIALIST_LINK {link}\"; \
                 test -f \"$TMA_SPECIALIST_MCP_CONFIG\" && echo config; test -z \"$TMUX_PANE\" \
                 && echo clean; pwd",
            ),
            "why?\n",
            "https://r/j/a/b",
            first_note,
            Duration::from_secs(10),
        )
        .await;
        let Ended::Answered { text, cut } = ended else {
            panic!("{ended:?}");
        };
        assert!(!cut);
        assert!(
            text.starts_with("got: why?\nlink: https://r/j/a/b"),
            "{text}"
        );
        assert!(text.contains("config\nclean\n"), "{text}");
        assert!(
            text.contains("tma-"),
            "runs in its own private directory: {text}"
        );
    }

    #[tokio::test]
    async fn the_mcp_config_names_the_link_and_goes_away() {
        let (_note, first_note) = mpsc::channel(1);
        let ended = command(
            &sh("cat {mcp_config}; echo; echo {mcp_config}"),
            "",
            "https://r/j/a/b",
            first_note,
            Duration::from_secs(10),
        )
        .await;
        let Ended::Answered { text, .. } = ended else {
            panic!("{ended:?}");
        };
        let (config, path) = text.split_once('\n').unwrap_or_default();
        let config: Value = serde_json::from_str(config).unwrap_or_default();
        assert_eq!(
            config["mcpServers"]["tma"]["args"],
            json!(["join", "--mcp"])
        );
        assert_eq!(
            config["mcpServers"]["tma"]["env"]["TMA_JOIN_LINK"],
            "https://r/j/a/b"
        );
        assert!(!Path::new(path.trim()).exists(), "removed after the answer");
    }

    #[tokio::test]
    async fn silence_failure_and_timeouts_are_not_answers() {
        let run = |script: &'static str, secs| async move {
            let (_note, first_note) = mpsc::channel(1);
            command(&sh(script), "", "l", first_note, Duration::from_secs(secs)).await
        };
        assert!(
            matches!(run("exit 0", 10).await, Ended::Failed(why) if why.contains("without an answer"))
        );
        assert!(
            matches!(run("echo half; exit 3", 10).await, Ended::Failed(why) if why.contains("failed"))
        );
        assert_eq!(run("sleep 30", 1).await, Ended::TimedOut);
        let (_note, first_note) = mpsc::channel(1);
        let missing = command(
            &["/nonexistent/tma-x".into()],
            "",
            "l",
            first_note,
            Duration::from_secs(5),
        )
        .await;
        assert!(matches!(missing, Ended::Failed(why) if why.contains("could not start")));
    }

    #[tokio::test]
    async fn a_note_on_the_share_answers_and_ends_the_command() {
        let (note, first_note) = mpsc::channel(1);
        let asking = tokio::spawn(async move {
            command(
                &sh("sleep 30"),
                "",
                "l",
                first_note,
                Duration::from_secs(20),
            )
            .await
        });
        let _ = note.send("use a Mutex".into()).await;
        assert_eq!(
            asking.await.ok(),
            Some(Ended::Answered {
                text: "use a Mutex".into(),
                cut: false
            })
        );
    }

    #[tokio::test]
    async fn long_output_is_cut() {
        let (_note, first_note) = mpsc::channel(1);
        let ended = command(
            &sh("head -c 100000 /dev/zero | tr '\\0' x"),
            "",
            "l",
            first_note,
            Duration::from_secs(10),
        )
        .await;
        let Ended::Answered { text, cut } = ended else {
            panic!("{ended:?}");
        };
        assert!(cut);
        assert_eq!(text.len(), MAX_OUTPUT);
    }
}
