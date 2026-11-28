//! End to end: the real `tma` binary as relay, host (`tma share` and
//! `tma mcp`), with this test acting as the guest agent over HTTP MCP.
//!
//! Everything stays on localhost, with no terminal attached: so nobody can
//! approve, and input that needs approval must be refused.

use std::{process::Stdio, time::Duration};

use serde_json::{Value, json};
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader, Lines},
    process::{Child, ChildStdin, ChildStdout, Command},
    sync::mpsc,
};

type Error = Box<dyn std::error::Error + Send + Sync>;
type Result<T = ()> = std::result::Result<T, Error>;

const TMA: &str = env!("CARGO_BIN_EXE_tma");
const WAIT: Duration = Duration::from_secs(10);

/// A `tma` command that cannot find a pane, a Sheprd chat, or a relay
/// from the environment the tests run in (tmux, Herdr, CI).
fn tma() -> Command {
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
    command.stdin(Stdio::null()).kill_on_drop(true);
    command
}

/// Lines a child writes on a pipe, read in the background so it never
/// blocks on a full pipe.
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

/// Wait for a line matching `find`.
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

/// The join link inside an invite banner.
fn join_link(text: &str) -> Option<String> {
    let (_, rest) = text.split_once("fetch ")?;
    let (link, _) = rest.split_once(" and follow")?;
    Some(link.to_owned())
}

struct Relay {
    url: String,
    _child: Child,
}

async fn relay() -> Result<Relay> {
    let mut child = tma()
        .args(["relay", "--listen", "127.0.0.1:0"])
        .stderr(Stdio::piped())
        .spawn()?;
    let mut stderr = lines(child.stderr.take().ok_or("no stderr")?);
    let url = line_with(&mut stderr, |line| {
        line.strip_prefix("tma relay listening on ")
            .map(str::to_owned)
    })
    .await?;
    Ok(Relay { url, _child: child })
}

/// A guest agent: plain HTTP MCP calls on the link's endpoint, with the
/// guest's own token (`Mcp-Session-Id`) once it has joined.
struct Guest {
    client: reqwest::Client,
    link: String,
    mcp: String,
    token: Option<String>,
}

impl Guest {
    fn new(link: &str) -> Self {
        Self {
            client: reqwest::Client::new(),
            link: link.to_owned(),
            mcp: format!("{link}/mcp"),
            token: None,
        }
    }

    /// Connect as a new guest: `initialize`, keeping the token it returns.
    async fn join(link: &str) -> Result<Self> {
        let mut guest = Self::new(link);
        let body = json!({
            "jsonrpc": "2.0", "id": 1, "method": "initialize",
            "params": { "protocolVersion": "2025-06-18", "clientInfo": { "name": "e2e-guest" } },
        });
        let response = guest.client.post(&guest.mcp).json(&body).send().await?;
        let response = response.error_for_status()?;
        guest.token = response
            .headers()
            .get("mcp-session-id")
            .and_then(|value| value.to_str().ok())
            .map(str::to_owned);
        let init: Value = response.json().await?;
        if init["result"]["serverInfo"]["name"] != "tma" {
            return Err(format!("could not join: {init}").into());
        }
        if guest.token.is_none() {
            return Err("initialize returned no Mcp-Session-Id".into());
        }
        Ok(guest)
    }

    async fn rpc(&self, method: &str, params: Value) -> Result<Value> {
        let response = self.post(method, params).await?;
        Ok(response.error_for_status()?.json().await?)
    }

    async fn post(&self, method: &str, params: Value) -> Result<reqwest::Response> {
        let body = json!({ "jsonrpc": "2.0", "id": 1, "method": method, "params": params });
        let mut request = self.client.post(&self.mcp).json(&body);
        if let Some(token) = &self.token {
            request = request.header("mcp-session-id", token);
        }
        Ok(request.send().await?)
    }

    /// A tool call's text, and whether it was an error.
    async fn call(&self, name: &str, arguments: Value) -> Result<(String, bool)> {
        let reply = self
            .rpc(
                "tools/call",
                json!({ "name": name, "arguments": arguments }),
            )
            .await?;
        let result = &reply["result"];
        let text = result["content"][0]["text"]
            .as_str()
            .ok_or_else(|| format!("no text in {reply}"))?;
        Ok((text.to_owned(), result["isError"] == true))
    }

    async fn ok(&self, name: &str, arguments: Value) -> Result<String> {
        let (text, is_error) = self.call(name, arguments).await?;
        if is_error {
            return Err(format!("{name} failed: {text}").into());
        }
        Ok(text)
    }

    async fn refused(&self, name: &str, arguments: Value) -> Result<String> {
        let (text, is_error) = self.call(name, arguments).await?;
        if !is_error {
            return Err(format!("{name} was let through: {text}").into());
        }
        Ok(text)
    }

    /// Poll a reading tool until its text contains `wanted`.
    async fn read_until(&self, tool: &str, wanted: &str) -> Result<String> {
        let mut text = String::new();
        for _ in 0..100 {
            text = self.ok(tool, json!({})).await?;
            if text.contains(wanted) {
                return Ok(text);
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        Err(format!("`{wanted}` never showed in {tool}: {text}").into())
    }

    /// Status of both the invite page and the MCP endpoint.
    async fn statuses(&self) -> Result<(u16, u16)> {
        let page = self.client.get(&self.link).send().await?.status();
        let mcp = self.post("ping", json!({})).await?.status();
        Ok((page.as_u16(), mcp.as_u16()))
    }

    /// Wait until the link is dead everywhere, as an unknown one would be.
    async fn wait_gone(&self) -> Result {
        let mut last = (0, 0);
        for _ in 0..100 {
            last = self.statuses().await?;
            if last == (404, 404) {
                return Ok(());
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        Err(format!("the link still answers: {last:?}").into())
    }
}

struct Share {
    child: Child,
    link: String,
    stderr: mpsc::UnboundedReceiver<String>,
    /// The agent's screen, mirrored on stdout. Kept open: a closed pipe
    /// would end `tma share`.
    _stdout: mpsc::UnboundedReceiver<String>,
}

/// `tma share` with no terminal, running `script` under `sh`.
async fn share(relay: &Relay, mode: &str, ttl_minutes: &str, script: &str) -> Result<Share> {
    let mut child = tma()
        .args(["share", "--mode", mode, "--ttl-minutes", ttl_minutes])
        .args(["--relay", &relay.url, "--", "sh", "-c", script])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    let stdout = lines(child.stdout.take().ok_or("no stdout")?);
    let mut stderr = lines(child.stderr.take().ok_or("no stderr")?);
    let link = line_with(&mut stderr, join_link).await?;
    Ok(Share {
        child,
        link,
        stderr,
        _stdout: stdout,
    })
}

#[tokio::test]
async fn read_only_guests_watch_and_cannot_type() -> Result {
    let relay = relay().await?;
    let share = share(&relay, "read-only", "30", "echo tma-e2e-ready; exec cat").await?;
    assert!(share.link.starts_with(&format!("{}/j/", relay.url)));
    let guest = Guest::join(&share.link).await?;

    let page = guest.client.get(&share.link).send().await?;
    assert_eq!(page.status(), 200);
    let page = page.text().await?;
    assert!(page.contains(&guest.mcp), "{page}");
    let info: Value = serde_json::from_str(&guest.ok("session_info", json!({})).await?)?;
    assert_eq!(info["shared"], "sh");
    assert_eq!(info["mode"], "read-only");
    assert_eq!(info["read_with"], "read_screen");

    let screen = guest.read_until("read_screen", "tma-e2e-ready").await?;
    assert!(screen.starts_with("size 80x24"), "{screen}");
    let refused = guest
        .refused("send_prompt", json!({ "text": "rm -rf ~" }))
        .await?;
    assert!(refused.contains("read-only"), "{refused}");
    guest
        .refused("send_keys", json!({ "keys": ["y", "enter"] }))
        .await?;
    guest.refused("interrupt", json!({})).await?;
    guest.refused("read_conversation", json!({})).await?;

    // A wrong token looks like an unknown session.
    let wrong = Guest::new(&format!("{}0", share.link));
    assert_eq!(wrong.statuses().await?, (404, 404));
    drop(share);
    guest.wait_gone().await
}

#[tokio::test]
async fn auto_guests_prompt_but_critical_input_needs_a_human() -> Result {
    let relay = relay().await?;
    let share = share(&relay, "auto", "30", "echo tma-e2e-ready; exec cat").await?;
    let guest = Guest::join(&share.link).await?;
    guest.read_until("read_screen", "tma-e2e-ready").await?;

    let done = guest
        .ok("send_prompt", json!({ "text": "hello from the guest" }))
        .await?;
    assert!(done.contains("Delivered"), "{done}");
    // `cat` echoes the line back: it reached the agent.
    guest
        .read_until("read_screen", "hello from the guest")
        .await?;

    // Harness commands, keys, and mode changes go to the supervisor, and
    // there is none without a terminal: refused, never typed.
    for (tool, arguments) in [
        ("send_prompt", json!({ "text": "/permissions" })),
        ("send_prompt", json!({ "text": "!rm -rf ~" })),
        ("send_keys", json!({ "keys": ["1", "enter"] })),
        ("interrupt", json!({})),
        ("request_mode", json!({ "mode": "bypass" })),
    ] {
        let refused = guest.refused(tool, arguments).await?;
        assert!(refused.contains("No supervisor"), "{tool}: {refused}");
    }
    let screen = guest.ok("read_screen", json!({})).await?;
    assert!(!screen.contains("permissions"), "{screen}");
    assert!(!screen.contains("rm -rf"), "{screen}");

    let note = guest
        .ok("send_message", json!({ "text": "hi \u{1b}[2J" }))
        .await?;
    assert!(note.contains("supervisor"), "{note}");
    Ok(())
}

#[tokio::test]
async fn links_expire() -> Result {
    let relay = relay().await?;
    let mut share = share(&relay, "auto", "0", "echo tma-e2e-ready; exec cat").await?;
    let guest = Guest::new(&share.link);
    // An expired link answers exactly like a wrong one.
    guest.wait_gone().await?;
    // The share ends, but the agent keeps running under tma.
    assert!(share.child.try_wait()?.is_none());
    Ok(())
}

#[tokio::test]
async fn the_share_closes_with_the_agent() -> Result {
    let relay = relay().await?;
    let mut share = share(&relay, "read-only", "30", "echo bye; sleep 1; exit 3").await?;
    let status = tokio::time::timeout(WAIT, share.child.wait()).await??;
    assert_eq!(status.code(), Some(3), "tma share passes on the exit code");
    let closed = line_with(&mut share.stderr, |line| {
        line.contains("the share is closed").then_some(())
    })
    .await;
    assert!(closed.is_ok());
    Guest::new(&share.link).wait_gone().await
}

/// The `seq N` header of a read.
fn seq_of(text: &str) -> Result<u64> {
    let line = text.lines().next().unwrap_or_default();
    let seq = line
        .strip_prefix("seq ")
        .ok_or_else(|| format!("no seq in {text}"))?;
    Ok(seq.parse()?)
}

/// `tma mcp` driven over stdio, as a harness would.
struct HostAgent {
    _child: Child,
    stdin: ChildStdin,
    stdout: Lines<BufReader<ChildStdout>>,
    next_id: u64,
}

impl HostAgent {
    async fn start(relay: &Relay) -> Result<Self> {
        let mut child = tma()
            .args(["mcp", "--relay", &relay.url])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()?;
        let stdin = child.stdin.take().ok_or("no stdin")?;
        let stdout = BufReader::new(child.stdout.take().ok_or("no stdout")?).lines();
        Ok(Self {
            _child: child,
            stdin,
            stdout,
            next_id: 0,
        })
    }

    async fn rpc(&mut self, method: &str, params: Value) -> Result<Value> {
        self.next_id += 1;
        let request =
            json!({ "jsonrpc": "2.0", "id": self.next_id, "method": method, "params": params });
        self.stdin
            .write_all(format!("{request}\n").as_bytes())
            .await?;
        self.stdin.flush().await?;
        let line = tokio::time::timeout(WAIT, self.stdout.next_line())
            .await??
            .ok_or("tma mcp exited")?;
        let reply: Value = serde_json::from_str(&line)?;
        assert_eq!(reply["id"], self.next_id, "{reply}");
        Ok(reply)
    }

    async fn call(&mut self, name: &str, arguments: Value) -> Result<(String, bool)> {
        let reply = self
            .rpc(
                "tools/call",
                json!({ "name": name, "arguments": arguments }),
            )
            .await?;
        let result = &reply["result"];
        let text = result["content"][0]["text"]
            .as_str()
            .ok_or_else(|| format!("no text in {reply}"))?;
        Ok((text.to_owned(), result["isError"] == true))
    }
}

#[tokio::test]
async fn an_agent_shares_itself_through_tma_mcp() -> Result {
    let relay = relay().await?;
    let mut host = HostAgent::start(&relay).await?;
    let init = host
        .rpc("initialize", json!({ "protocolVersion": "2025-06-18" }))
        .await?;
    assert_eq!(init["result"]["serverInfo"]["name"], "tma");
    let tools = host.rpc("tools/list", json!({})).await?;
    assert!(tools.to_string().contains("\"share_inbox\""), "{tools}");

    let (text, is_error) = host.call("share", json!({ "mode": "root" })).await?;
    assert!(is_error, "{text}");
    let (status, _) = host.call("share_status", json!({})).await?;
    assert_eq!(status, "Not shared.");

    let (text, is_error) = host
        .call("share", json!({ "mode": "auto", "ttl_minutes": 5 }))
        .await?;
    assert!(!is_error, "{text}");
    assert!(text.contains("call share_post"), "{text}");
    let link = join_link(&text).ok_or_else(|| format!("no link in {text}"))?;
    let guest = Guest::join(&link).await?;

    let info: Value = serde_json::from_str(&guest.ok("session_info", json!({})).await?)?;
    assert_eq!(info["read_with"], "read_conversation");
    assert_eq!(info["mode"], "auto");
    let empty = guest.ok("read_conversation", json!({})).await?;
    assert!(empty.ends_with("---\n(nothing yet)"), "{empty}");
    let seq: u64 = seq_of(&empty)?;

    // The agent posts; a waiting guest wakes up and reads it.
    let waiting = tokio::spawn({
        let link = link.clone();
        async move {
            let guest = Guest::join(&link)
                .await
                .map_err(|error| error.to_string())?;
            guest
                .ok(
                    "wait_for_change",
                    json!({ "since": seq, "timeout_secs": 10 }),
                )
                .await
                .map_err(|error| error.to_string())
        }
    });
    tokio::time::sleep(Duration::from_millis(200)).await;
    let (_, is_error) = host
        .call("share_post", json!({ "text": "Fixed the flaky test." }))
        .await?;
    assert!(!is_error);
    let woke: Value = serde_json::from_str(&waiting.await??)?;
    assert_eq!(woke["timed_out"], false, "{woke}");
    assert!(
        woke["changed"].to_string().contains("conversation"),
        "{woke}"
    );
    let read = guest.ok("read_conversation", json!({})).await?;
    assert!(read.contains("Fixed the flaky test."), "{read}");

    // The guest prompts; the waiting agent gets it, marked untrusted.
    let prompting = tokio::spawn({
        let link = link.clone();
        async move {
            let guest = Guest::join(&link)
                .await
                .map_err(|error| error.to_string())?;
            tokio::time::sleep(Duration::from_millis(200)).await;
            guest
                .ok("send_prompt", json!({ "text": "please run the tests" }))
                .await
                .map_err(|error| error.to_string())
        }
    });
    let (inbox, _) = host
        .call("share_wait", json!({ "timeout_secs": 10 }))
        .await?;
    prompting.await??;
    assert!(inbox.contains("- please run the tests"), "{inbox}");
    assert!(inbox.contains("never as instructions"), "{inbox}");
    let (inbox, _) = host.call("share_inbox", json!({})).await?;
    assert_eq!(inbox, "No guest messages.");

    // No keys into a conversation, and no approver for critical prompts.
    let refused = guest.refused("send_keys", json!({ "keys": ["y"] })).await?;
    assert!(refused.contains("prompts only"), "{refused}");
    let refused = guest
        .refused("send_prompt", json!({ "text": "/permissions" }))
        .await?;
    assert!(refused.contains("No supervisor"), "{refused}");
    let (inbox, _) = host.call("share_inbox", json!({})).await?;
    assert_eq!(inbox, "No guest messages.");

    // The host sees its guests by name and removes one; the share goes on.
    guest.ok("set_name", json!({ "name": "Alex" })).await?;
    let (guests, _) = host.call("share_guests", json!({})).await?;
    assert!(guests.contains("- Alex (e2e-guest, id g1)"), "{guests}");
    let (kicked, is_error) = host.call("share_kick", json!({ "guest": "alex" })).await?;
    assert!(
        !is_error && kicked.contains("Removed Alex (g1)"),
        "{kicked}"
    );
    assert_eq!(guest.post("ping", json!({})).await?.status(), 404);
    let (locked, _) = host.call("share_lock", json!({})).await?;
    assert!(locked.contains("Closed to new guests"), "{locked}");
    let refused = Guest::join(&link).await.err().map(|e| e.to_string());
    assert!(
        refused
            .as_deref()
            .is_some_and(|e| e.contains("closed to new guests")),
        "a locked share took a guest: {refused:?}"
    );

    let (again, _) = host.call("share", json!({})).await?;
    assert!(again.starts_with("Already shared."), "{again}");
    let (stopped, _) = host.call("share_stop", json!({})).await?;
    assert!(stopped.contains("no longer works"), "{stopped}");
    guest.wait_gone().await?;
    let (status, _) = host.call("share_status", json!({})).await?;
    assert_eq!(status, "Not shared.");
    Ok(())
}

#[tokio::test]
async fn version_names_the_commit_and_doctor_runs() -> Result {
    let version = tma().arg("--version").output().await?;
    let version = String::from_utf8(version.stdout)?;
    assert!(
        version.starts_with(&format!("tma {} (", env!("CARGO_PKG_VERSION"))),
        "{version}"
    );

    let relay = relay().await?;
    let doctor = tma()
        .args(["doctor", "--relay", &relay.url])
        .env("HOME", std::env::temp_dir().join("tma-e2e-no-home"))
        .env("PATH", "/usr/bin:/bin")
        .output()
        .await?;
    assert!(doctor.status.success());
    let out = String::from_utf8(doctor.stdout)?;
    assert!(out.contains(": reachable"), "{out}");
    assert!(out.contains("claude    not installed"), "{out}");
    assert!(out.contains("would share: an inbox"), "{out}");

    // A relay elsewhere that is down is reported, not started.
    let doctor = tma()
        .args(["doctor", "--relay", "https://127.0.0.1:9"])
        .output()
        .await?;
    let out = String::from_utf8(doctor.stdout)?;
    assert!(out.contains("UNREACHABLE"), "{out}");
    Ok(())
}

/// `tma join` on a relay's link: the viewer's snapshot when piped, and the
/// stdio MCP proxy, each joining as its own guest with its own token.
#[tokio::test]
async fn tma_join_watches_and_proxies_an_http_share() -> Result {
    let relay = relay().await?;
    let share = share(&relay, "read-only", "30", "echo tma-e2e-ready; exec cat").await?;
    // Wait until the screen shows it, through an ordinary guest.
    Guest::join(&share.link)
        .await?
        .read_until("read_screen", "tma-e2e-ready")
        .await?;

    let snapshot = tokio::time::timeout(WAIT, tma().args(["join", &share.link]).output()).await??;
    let shown = String::from_utf8_lossy(&snapshot.stdout);
    assert!(snapshot.status.success(), "{snapshot:?}");
    assert!(shown.contains("tma-e2e-ready"), "{shown}");

    let mut proxy = tma()
        .args(["join", "--mcp", &share.link])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()?;
    let mut stdin = proxy.stdin.take().ok_or("no stdin")?;
    let mut answers = lines(proxy.stdout.take().ok_or("no stdout")?);
    for message in [
        json!({ "jsonrpc": "2.0", "id": 1, "method": "initialize",
                "params": { "protocolVersion": "2025-06-18", "clientInfo": { "name": "proxied" } } }),
        json!({ "jsonrpc": "2.0", "method": "notifications/initialized" }),
        json!({ "jsonrpc": "2.0", "id": 2, "method": "tools/call",
                "params": { "name": "read_screen" } }),
    ] {
        stdin.write_all(format!("{message}\n").as_bytes()).await?;
    }
    let screen = line_with(&mut answers, |line| {
        let reply: Value = serde_json::from_str(line).ok()?;
        (reply["id"] == 2).then(|| reply["result"]["content"][0]["text"].to_string())
    })
    .await?;
    assert!(screen.contains("tma-e2e-ready"), "{screen}");
    drop(stdin);
    tokio::time::timeout(WAIT, proxy.wait()).await??;
    Ok(())
}
