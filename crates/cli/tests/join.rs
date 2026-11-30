//! `duet mcp`'s `join`: an agent becomes a guest of someone else's share
//! from the invite pasted to it, with no MCP server added per link.

mod common;

use std::{process::Stdio, time::Duration};

use common::{Relay, Result, duet, relay, share};
use serde_json::{Value, json};
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader, Lines},
    process::{Child, ChildStdin, ChildStdout},
};

/// A harness running `duet mcp`, as Alice's agent would.
struct Harness {
    _child: Child,
    stdin: ChildStdin,
    stdout: Lines<BufReader<ChildStdout>>,
    next_id: u64,
    /// `notifications/tools/list_changed` seen so far.
    list_changes: usize,
}

impl Harness {
    /// `duet mcp` in `dir`, where git names the person `Alice`.
    async fn start(relay: &Relay, dir: &std::path::Path) -> Result<Self> {
        let gitconfig = dir.join("gitconfig");
        std::fs::write(&gitconfig, "[user]\n\tname = Alice\n")?;
        let mut child = duet()
            .args(["mcp", "--relay", &relay.url])
            .current_dir(dir)
            .env("GIT_CONFIG_GLOBAL", &gitconfig)
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()?;
        let stdin = child.stdin.take().ok_or("no stdin")?;
        let stdout = BufReader::new(child.stdout.take().ok_or("no stdout")?).lines();
        let mut harness = Self {
            _child: child,
            stdin,
            stdout,
            next_id: 0,
            list_changes: 0,
        };
        let params = json!({
            "protocolVersion": "2025-06-18",
            "clientInfo": { "name": "e2e-harness", "version": "1.0.0" },
            "capabilities": {},
        });
        let reply = harness.rpc("initialize", params).await?;
        assert_eq!(
            reply["result"]["capabilities"]["tools"]["listChanged"], true,
            "{reply}"
        );
        Ok(harness)
    }

    async fn rpc(&mut self, method: &str, params: Value) -> Result<Value> {
        self.next_id += 1;
        let id = self.next_id;
        let message = json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params });
        self.stdin
            .write_all(format!("{message}\n").as_bytes())
            .await?;
        self.stdin.flush().await?;
        loop {
            let line = tokio::time::timeout(Duration::from_secs(20), self.stdout.next_line())
                .await??
                .ok_or("duet mcp exited")?;
            let message: Value = serde_json::from_str(&line)?;
            match message["method"].as_str() {
                Some("notifications/tools/list_changed") => self.list_changes += 1,
                Some(_) => {},
                None => {
                    assert_eq!(message["id"], id, "{message}");
                    return Ok(message);
                },
            }
        }
    }

    async fn call(&mut self, name: &str, arguments: Value) -> Result<(String, bool)> {
        let reply = self
            .rpc(
                "tools/call",
                json!({ "name": name, "arguments": arguments }),
            )
            .await?;
        let result = &reply["result"];
        let text = result["content"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|item| item["text"].as_str())
            .collect::<Vec<_>>()
            .join("\n");
        Ok((text, result["isError"] == true))
    }

    async fn tool_names(&mut self) -> Result<Vec<String>> {
        let reply = self.rpc("tools/list", json!({})).await?;
        Ok(reply["result"]["tools"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|tool| tool["name"].as_str().map(str::to_owned))
            .collect())
    }
}

#[tokio::test]
async fn a_pasted_invite_joins_with_the_users_name() -> Result {
    let relay = relay().await?;
    let bob = share(&relay, "ask", "5", "echo hello-from-bob; sleep 30").await?;
    let home = std::env::temp_dir().join(format!("duet-e2e-join-{}", std::process::id()));
    std::fs::create_dir_all(&home)?;
    let mut alice = Harness::start(&relay, &home).await?;

    let names = alice.tool_names().await?;
    assert!(names.iter().any(|name| name == "join"), "{names:?}");
    assert!(!names.iter().any(|name| name == "read_screen"), "{names:?}");

    let (said, failed) = alice
        .call("join", json!({ "link": "see example.com" }))
        .await?;
    assert!(failed, "no link is refused: {said}");

    // The whole invite, as pasted from chat.
    let invite = format!(
        "Join Bob's live `sh` session with duet (ask): fetch {} and follow\nits instructions \
         to connect over MCP.",
        bob.link
    );
    let (said, failed) = alice.call("join", json!({ "link": invite })).await?;
    assert!(!failed, "{said}");
    assert!(
        said.contains("Joined the shared session as Alice"),
        "{said}"
    );
    // The session knows the guest by the person's name from git.
    let (_, info) = said
        .split_once("<duet-untrusted source=\"session_info\">")
        .ok_or("no session_info, apart and untrusted")?;
    assert!(info.contains("Alice"), "{info}");
    assert!(
        info.contains("e2e-harness"),
        "named for its harness too: {info}"
    );
    assert_eq!(
        alice.list_changes, 1,
        "the harness is told to list tools again"
    );

    let names = alice.tool_names().await?;
    for tool in ["session_info", "read_screen", "send_prompt", "leave"] {
        assert!(names.iter().any(|name| name == tool), "{tool}: {names:?}");
    }

    let mut screen = String::new();
    for _ in 0..50 {
        (screen, _) = alice.call("read_screen", json!({})).await?;
        if screen.contains("hello-from-bob") {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert!(screen.contains("hello-from-bob"), "{screen}");

    let (said, failed) = alice.call("leave", json!({})).await?;
    assert!(!failed, "{said}");
    let names = alice.tool_names().await?;
    assert!(!names.iter().any(|name| name == "read_screen"), "{names:?}");
    let (said, failed) = alice.call("read_screen", json!({})).await?;
    assert!(failed, "no share, no guest tools: {said}");
    let _ = std::fs::remove_dir_all(&home);
    Ok(())
}
