//! End to end: `duet mcp` shares a tmux pane only when the agent is what
//! that pane shows, never because it inherited `TMUX_PANE`.
//!
//! The client here is in no pane: `tmux` is a stand-in on `PATH` that logs
//! how duet calls it and names a terminal nothing here runs on, so a line
//! in its log that reads or types into the pane is a command duet would
//! have run against someone else's pane.

mod common;

use std::{os::unix::fs::PermissionsExt as _, path::PathBuf, process::Stdio, time::Duration};

use common::*;
use serde_json::{Value, json};
use tokio::{
    io::{AsyncBufReadExt as _, AsyncWriteExt as _, BufReader},
    process::ChildStdin,
};

const PANE: &str = "%424242";

const STAND_IN: &str = r#"#!/bin/sh
line="tmux"
for arg in "$@"; do line="$line <$arg>"; done
printf '%s\n' "$line" >> "$(dirname "$0")/tmux.log"
case "$1" in
  display)
    case "$5" in
      *pane_width*) echo "80 24" ;;
      *pane_tty*) echo "/dev/duet-test-other-terminal" ;;
      *) echo "zsh" ;;
    esac ;;
  capture-pane) printf 'person@host:~$ OTHER-PANE\n' ;;
esac
"#;

/// A directory holding the stand-in `tmux`.
fn stand_in() -> Result<PathBuf> {
    let dir = std::env::temp_dir().join(format!("duet-pane-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir)?;
    let tmux = dir.join("tmux");
    std::fs::write(&tmux, STAND_IN)?;
    std::fs::set_permissions(&tmux, std::fs::Permissions::from_mode(0o755))?;
    Ok(dir)
}

async fn send(stdin: &mut ChildStdin, message: &Value) -> Result {
    stdin.write_all(format!("{message}\n").as_bytes()).await?;
    Ok(stdin.flush().await?)
}

#[tokio::test]
async fn an_inherited_pane_variable_does_not_share_that_pane() -> Result {
    let dir = stand_in()?;
    let relay = relay().await?;
    let path = format!(
        "{}:{}",
        dir.display(),
        std::env::var("PATH").unwrap_or_default()
    );
    let mut child = duet()
        .env("PATH", path)
        .env("TMUX_PANE", PANE)
        .args(["mcp", "--relay", &relay.url])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()?;
    let mut stdin = child.stdin.take().ok_or("no stdin")?;
    let mut stdout = BufReader::new(child.stdout.take().ok_or("no stdout")?).lines();
    let calls = [
        json!({ "method": "initialize", "params": {
            "protocolVersion": "2025-06-18",
            "clientInfo": { "name": "e2e-harness", "version": "1.0.0" },
            "capabilities": { "elicitation": {} },
        }}),
        json!({ "method": "tools/call", "params": {
            "name": "share", "arguments": { "mode": "ask", "ttl_minutes": 5 },
        }}),
        json!({ "method": "tools/call", "params": { "name": "share_status", "arguments": {} }}),
    ];
    let mut replies = Vec::new();
    for (id, call) in calls.into_iter().enumerate() {
        let mut call = call;
        call["jsonrpc"] = json!("2.0");
        call["id"] = json!(id);
        send(&mut stdin, &call).await?;
        loop {
            let line = tokio::time::timeout(WAIT, stdout.next_line())
                .await??
                .ok_or("duet mcp exited")?;
            let message: Value = serde_json::from_str(&line)?;
            if message["id"] == json!(id) && message.get("method").is_none() {
                replies.push(message["result"]["content"][0]["text"].clone());
                break;
            }
        }
    }
    // Long enough for a shared pane to have been read at least once.
    tokio::time::sleep(Duration::from_millis(1_500)).await;
    let status = replies.last().and_then(Value::as_str).unwrap_or_default();
    let log = std::fs::read_to_string(dir.join("tmux.log")).unwrap_or_default();
    let _ = std::fs::remove_dir_all(&dir);
    assert!(status.contains("Shared"), "{status}");
    assert!(!status.contains("pane's screen"), "{status}");
    assert!(!status.contains("typed into this pane"), "{status}");
    for touch in ["<capture-pane>", "<send-keys>", "<split-window>"] {
        assert!(!log.contains(touch), "{touch} in {log}");
    }
    Ok(())
}
