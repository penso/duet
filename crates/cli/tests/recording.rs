//! End to end: `tma share --record` with a guest, then `tma recordings`
//! and `tma replay` on what it wrote. The real binary, on localhost, with
//! no terminal: so the guest's input is refused, and that is recorded too.

use std::{path::PathBuf, process::Stdio, time::Duration};

use serde_json::{Value, json};
use tokio::{
    io::{AsyncBufReadExt, BufReader},
    process::Command,
    sync::mpsc,
};

type Error = Box<dyn std::error::Error + Send + Sync>;
type Result<T = ()> = std::result::Result<T, Error>;

const TMA: &str = env!("CARGO_BIN_EXE_tma");
const WAIT: Duration = Duration::from_secs(20);

/// A `tma` command that records into `data`, and finds no pane, chat, or
/// relay from the environment the tests run in.
fn tma(data: &PathBuf) -> Command {
    let mut command = Command::new(TMA);
    for var in [
        "TMUX",
        "TMUX_PANE",
        "HERDR_PANE_ID",
        "HC_TERMINAL_ID",
        "SHEPRD_CHAT_ENDPOINT",
        "TMA_RELAY",
        "TMA_PUBLIC_URL",
    ] {
        command.env_remove(var);
    }
    command
        .env("XDG_DATA_HOME", data)
        .stdin(Stdio::null())
        .kill_on_drop(true);
    command
}

fn lines(
    pipe: impl tokio::io::AsyncRead + Unpin + Send + 'static,
) -> mpsc::UnboundedReceiver<String> {
    let (tx, rx) = mpsc::unbounded_channel();
    tokio::spawn(async move {
        let mut lines = BufReader::new(pipe).lines();
        while let Ok(Some(line)) = lines.next_line().await {
            if tx.send(line).is_err() {
                break;
            }
        }
    });
    rx
}

async fn line_with<T>(
    rx: &mut mpsc::UnboundedReceiver<String>,
    find: impl Fn(&str) -> Option<T>,
) -> Result<T> {
    let found = tokio::time::timeout(WAIT, async {
        while let Some(line) = rx.recv().await {
            if let Some(found) = find(&line) {
                return Some(found);
            }
        }
        None
    })
    .await?;
    found.ok_or_else(|| "the process ended first".into())
}

async fn call(
    client: &reqwest::Client,
    mcp: &str,
    token: &str,
    name: &str,
    arguments: Value,
) -> Result<Value> {
    let body = json!({
        "jsonrpc": "2.0", "id": 2, "method": "tools/call",
        "params": { "name": name, "arguments": arguments },
    });
    let reply: Value = client
        .post(mcp)
        .header("mcp-session-id", token)
        .json(&body)
        .send()
        .await?
        .error_for_status()?
        .json()
        .await?;
    Ok(reply["result"].clone())
}

fn text(result: &Value) -> String {
    result["content"][0]["text"]
        .as_str()
        .unwrap_or_default()
        .to_owned()
}

#[tokio::test]
async fn a_recorded_share_replays_with_its_guest_events() -> Result {
    let mut nonce = [0_u8; 6];
    getrandom::fill(&mut nonce)?;
    let data = std::env::temp_dir().join(format!("tma-e2e-rec-{}", hex::encode(nonce)));

    let mut relay = tma(&data)
        .args(["relay", "--listen", "127.0.0.1:0"])
        .stderr(Stdio::piped())
        .spawn()?;
    let mut relay_err = lines(relay.stderr.take().ok_or("no stderr")?);
    let relay_url = line_with(&mut relay_err, |line| {
        line.strip_prefix("tma relay listening on ")
            .map(str::to_owned)
    })
    .await?;

    let mut share = tma(&data)
        .args(["share", "--record", "--mode", "ask", "--relay", &relay_url])
        .args([
            "--",
            "sh",
            "-c",
            "echo tma-rec-ready; sleep 4; echo tma-rec-bye",
        ])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    let _stdout = lines(share.stdout.take().ok_or("no stdout")?);
    let mut stderr = lines(share.stderr.take().ok_or("no stderr")?);
    let link = line_with(&mut stderr, |line| {
        let (_, rest) = line.split_once("fetch ")?;
        rest.split_once(" and follow")
            .map(|(link, _)| link.to_owned())
    })
    .await?;
    let recording = line_with(&mut stderr, |line| {
        let (_, rest) = line.split_once("Recording to ")?;
        rest.split_once(" (guests")
            .map(|(path, _)| PathBuf::from(path))
    })
    .await?;
    assert!(
        recording.starts_with(data.join("tma/recordings")),
        "{recording:?}"
    );

    // A guest joins, is told it is recorded, reads, and asks to type.
    let client = reqwest::Client::new();
    let page = client.get(&link).send().await?.text().await?;
    assert!(page.contains("The host records this session"), "{page}");
    let mcp = format!("{link}/mcp");
    let init = json!({
        "jsonrpc": "2.0", "id": 1, "method": "initialize",
        "params": { "protocolVersion": "2025-06-18", "clientInfo": { "name": "rec-guest" } },
    });
    let joined = client
        .post(&mcp)
        .json(&init)
        .send()
        .await?
        .error_for_status()?;
    let token = joined
        .headers()
        .get("mcp-session-id")
        .and_then(|value| value.to_str().ok())
        .ok_or("no Mcp-Session-Id")?
        .to_owned();
    let info: Value = serde_json::from_str(&text(
        &call(&client, &mcp, &token, "session_info", json!({})).await?,
    ))?;
    assert_eq!(info["recorded"], true, "{info}");
    let mut screen = String::new();
    for _ in 0..50 {
        screen = text(&call(&client, &mcp, &token, "read_screen", json!({})).await?);
        if screen.contains("tma-rec-ready") {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert!(screen.contains("tma-rec-ready"), "{screen}");
    let refused = call(
        &client,
        &mcp,
        &token,
        "send_prompt",
        json!({ "text": "run the tests" }),
    )
    .await?;
    assert_eq!(refused["isError"], true, "nobody watches: {refused}");

    let status = tokio::time::timeout(WAIT, share.wait()).await??;
    assert!(status.success(), "{status:?}");

    // Listed, then replayed as text: the screen, then the guest events.
    let listed = tma(&data).arg("recordings").output().await?;
    let listed = String::from_utf8(listed.stdout)?;
    let name = recording
        .file_name()
        .and_then(|name| name.to_str())
        .ok_or("no file name")?;
    assert!(listed.contains(name), "{listed}");
    let replay = tma(&data).args(["replay", name]).output().await?;
    assert!(replay.status.success(), "{replay:?}");
    let replay = String::from_utf8(replay.stdout)?;
    assert!(
        replay.contains("tma-rec-ready") && replay.contains("tma-rec-bye"),
        "{replay}"
    );
    for event in [
        "guest rec-guest (g1) joined",
        "guest rec-guest (g1) request 1: send prompt \"run the tests\"",
        "request 1: no_supervisor",
        "the share ended",
    ] {
        assert!(replay.contains(event), "missing {event:?} in {replay}");
    }
    let early = tma(&data)
        .args(["replay", name, "--at", "0"])
        .output()
        .await?;
    let early = String::from_utf8(early.stdout)?;
    assert!(!early.contains("tma-rec-bye"), "{early}");

    let deleted = tma(&data)
        .args(["recordings", "--delete", name])
        .output()
        .await?;
    assert!(deleted.status.success(), "{deleted:?}");
    assert!(!recording.exists());
    let _ = relay.kill().await;
    let _ = std::fs::remove_dir_all(&data);
    Ok(())
}

#[tokio::test]
async fn a_share_ends_with_its_agent_even_if_a_child_keeps_writing() -> Result {
    let mut nonce = [0_u8; 6];
    getrandom::fill(&mut nonce)?;
    let data = std::env::temp_dir().join(format!("tma-e2e-drain-{}", hex::encode(nonce)));
    let mut relay = tma(&data)
        .args(["relay", "--listen", "127.0.0.1:0"])
        .stderr(Stdio::piped())
        .spawn()?;
    let mut relay_err = lines(relay.stderr.take().ok_or("no stderr")?);
    let relay_url = line_with(&mut relay_err, |line| {
        line.strip_prefix("tma relay listening on ")
            .map(str::to_owned)
    })
    .await?;
    // The agent leaves a process behind that writes to the terminal
    // every 50 ms, then exits.
    let mut share = tma(&data)
        .args(["share", "--record", "--relay", &relay_url, "--"])
        .args([
            "sh",
            "-c",
            "(while :; do echo tick; sleep 0.05; done) & sleep 1",
        ])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()?;
    let status = tokio::time::timeout(Duration::from_secs(10), share.wait()).await;
    assert!(
        status.is_ok_and(|status| status.is_ok()),
        "tma share kept running after its agent exited"
    );
    let _ = relay.kill().await;
    let _ = std::fs::remove_dir_all(&data);
    Ok(())
}
