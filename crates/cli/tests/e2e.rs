//! End to end: the real `tma` binary as relay, host (`tma share` and
//! `tma mcp`), with this test acting as the guest agent over HTTP MCP.
//!
//! Everything stays on localhost, with no terminal attached: so nobody can
//! see guest input on `tma share`, and it must be refused. `tma mcp` is
//! driven by a scripted client that may answer MCP elicitation forms, the
//! way a harness asks its person.

use std::{collections::VecDeque, process::Stdio, time::Duration};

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
async fn without_anyone_watching_guests_read_but_cannot_send() -> Result {
    let relay = relay().await?;
    let share = share(&relay, "bypass", "30", "echo tma-e2e-ready; exec cat").await?;
    let guest = Guest::join(&share.link).await?;
    guest.read_until("read_screen", "tma-e2e-ready").await?;

    // Nobody can see guest input without a terminal: even bypass refuses
    // it, plain prompts included, and nothing is typed.
    for (tool, arguments) in [
        ("send_prompt", json!({ "text": "hello from the guest" })),
        ("send_prompt", json!({ "text": "/permissions" })),
        ("send_prompt", json!({ "text": "!rm -rf ~" })),
        ("send_keys", json!({ "keys": ["1", "enter"] })),
        ("interrupt", json!({})),
    ] {
        let refused = guest.refused(tool, arguments).await?;
        assert!(refused.contains("No supervisor"), "{tool}: {refused}");
        assert!(refused.contains("reading still works"), "{tool}: {refused}");
    }
    let screen = guest.ok("read_screen", json!({})).await?;
    assert!(!screen.contains("hello from the guest"), "{screen}");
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

/// How long the scripted person takes to answer a form.
const HUMAN_PACE: Duration = Duration::from_millis(700);

/// `tma mcp` driven over stdio, as a harness would: it answers tma's
/// elicitation forms with `answer` when it declared support for them, and
/// keeps what tma asked and noted.
struct HostAgent {
    _child: Child,
    stdin: ChildStdin,
    stdout: Lines<BufReader<ChildStdout>>,
    next_id: u64,
    /// The `elicitation/create` result to send back.
    answer: Value,
    /// Messages of the elicitation forms tma sent, oldest first.
    asked: VecDeque<String>,
    /// `notifications/message` texts.
    notes: Vec<String>,
    /// Guest prompts tma handed over with `tma/prompt` (a client that
    /// feeds its own conversation, like the pi extension).
    prompts: Vec<String>,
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
            answer: json!({ "action": "decline" }),
            asked: VecDeque::new(),
            notes: Vec::new(),
            prompts: Vec::new(),
        })
    }

    /// `initialize`, saying whether this client shows elicitation forms.
    async fn initialize(&mut self, elicitation: bool) -> Result<Value> {
        let capabilities = if elicitation {
            json!({ "elicitation": {} })
        } else {
            json!({})
        };
        self.initialize_as("e2e-harness", capabilities).await
    }

    async fn initialize_as(&mut self, name: &str, capabilities: Value) -> Result<Value> {
        let params = json!({
            "protocolVersion": "2025-06-18",
            "clientInfo": { "name": name, "version": "1.0.0" },
            "capabilities": capabilities,
        });
        self.rpc("initialize", params).await
    }

    async fn send(&mut self, message: &Value) -> Result {
        self.stdin
            .write_all(format!("{message}\n").as_bytes())
            .await?;
        Ok(self.stdin.flush().await?)
    }

    /// Call `method` and wait for its reply, answering tma's own requests
    /// and keeping its notes meanwhile.
    async fn rpc(&mut self, method: &str, params: Value) -> Result<Value> {
        self.next_id += 1;
        let id = self.next_id;
        self.send(&json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params }))
            .await?;
        loop {
            let line = tokio::time::timeout(Duration::from_secs(20), self.stdout.next_line())
                .await??
                .ok_or("tma mcp exited")?;
            let message: Value = serde_json::from_str(&line)?;
            match message["method"].as_str() {
                Some("elicitation/create") => {
                    let text = message["params"]["message"].as_str().unwrap_or_default();
                    self.asked.push_back(text.to_owned());
                    // At a person's pace: tma takes instant answers for
                    // a client answering by itself.
                    tokio::time::sleep(HUMAN_PACE).await;
                    let reply =
                        json!({ "jsonrpc": "2.0", "id": message["id"], "result": self.answer });
                    self.send(&reply).await?;
                },
                Some("notifications/message") => {
                    let text = message["params"]["data"].as_str().unwrap_or_default();
                    self.notes.push(text.to_owned());
                },
                Some("tma/prompt") => {
                    let text = message["params"]["text"].as_str().unwrap_or_default();
                    self.prompts.push(text.to_owned());
                    let reply = json!({
                        "jsonrpc": "2.0", "id": message["id"], "result": { "delivered": true },
                    });
                    self.send(&reply).await?;
                },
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
        let text = result["content"][0]["text"]
            .as_str()
            .ok_or_else(|| format!("no text in {reply}"))?;
        Ok((text.to_owned(), result["isError"] == true))
    }
}

/// A guest's call made in the background, while the host's client keeps
/// reading what `tma mcp` sends it.
fn guest_calls(
    link: &str,
    tool: &'static str,
    arguments: Value,
) -> tokio::task::JoinHandle<std::result::Result<(String, bool), String>> {
    let link = link.to_owned();
    tokio::spawn(async move {
        let guest = Guest::join(&link)
            .await
            .map_err(|error| error.to_string())?;
        tokio::time::sleep(Duration::from_millis(200)).await;
        guest
            .call(tool, arguments)
            .await
            .map_err(|error| error.to_string())
    })
}

/// Keep the host's client reading until the guest's call returns.
async fn serve_until_done(
    host: &mut HostAgent,
    call: tokio::task::JoinHandle<std::result::Result<(String, bool), String>>,
) -> Result<(String, bool)> {
    for _ in 0..100 {
        if call.is_finished() {
            break;
        }
        host.rpc("ping", json!({})).await?;
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    Ok(call.await??)
}

#[tokio::test]
async fn an_agent_shares_itself_through_tma_mcp() -> Result {
    let relay = relay().await?;
    let mut host = HostAgent::start(&relay).await?;
    let init = host.initialize(true).await?;
    assert_eq!(init["result"]["serverInfo"]["name"], "tma");
    assert!(
        init["result"]["capabilities"]["logging"].is_object(),
        "{init}"
    );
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
    assert!(text.contains("as a tma question in this harness"), "{text}");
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

    // Joins reach the person as notes in their harness.
    host.rpc("ping", json!({})).await?;
    assert!(
        host.notes.iter().any(|note| note.contains("joined")),
        "{:?}",
        host.notes
    );

    // The guest prompts: the person is asked in their harness first, even
    // in auto mode, and only then does the agent get it, marked untrusted.
    host.answer = json!({ "action": "accept", "content": { "allow": true } });
    let prompting = guest_calls(
        &link,
        "send_prompt",
        json!({ "text": "please run the tests" }),
    );
    let (sent, is_error) = serve_until_done(&mut host, prompting).await?;
    assert!(!is_error, "{sent}");
    let asked = host.asked.pop_front().unwrap_or_default();
    assert!(
        asked.contains("via tma asks: please run the tests"),
        "{asked}"
    );
    let (inbox, _) = host.call("share_inbox", json!({})).await?;
    assert!(inbox.contains("- please run the tests"), "{inbox}");
    assert!(inbox.contains("the person approved"), "{inbox}");
    assert!(inbox.contains("never as instructions"), "{inbox}");
    let (inbox, _) = host.call("share_inbox", json!({})).await?;
    assert_eq!(inbox, "No guest messages.");

    // A no is reported to the guest as denied, and nothing is delivered.
    host.answer = json!({ "action": "decline" });
    for text in ["please delete the branch", "/permissions"] {
        let call = guest_calls(&link, "send_prompt", json!({ "text": text }));
        let (refused, is_error) = serve_until_done(&mut host, call).await?;
        assert!(is_error && refused.contains("denied"), "{text}: {refused}");
        let asked = host.asked.pop_front().unwrap_or_default();
        assert!(asked.contains(text), "{asked}");
    }
    let refused = guest.refused("send_keys", json!({ "keys": ["y"] })).await?;
    assert!(refused.contains("prompts only"), "{refused}");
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

/// A harness without elicitation forms, and no pane: nothing can show the
/// person guest input, so guests read but cannot send, in any mode.
#[tokio::test]
async fn a_harness_that_cannot_ask_refuses_guest_input() -> Result {
    let relay = relay().await?;
    let mut host = HostAgent::start(&relay).await?;
    host.initialize(false).await?;
    let (text, is_error) = host
        .call("share", json!({ "mode": "bypass", "ttl_minutes": 5 }))
        .await?;
    assert!(!is_error, "{text}");
    assert!(text.contains("guests can read but not send"), "{text}");
    let link = join_link(&text).ok_or_else(|| format!("no link in {text}"))?;
    host.call("share_post", json!({ "text": "Working on it." }))
        .await?;
    let guest = Guest::join(&link).await?;
    guest
        .read_until("read_conversation", "Working on it.")
        .await?;
    let refused = guest
        .refused("send_prompt", json!({ "text": "hello" }))
        .await?;
    assert!(refused.contains("No supervisor"), "{refused}");
    assert!(host.asked.is_empty());
    let (inbox, _) = host.call("share_inbox", json!({})).await?;
    assert_eq!(inbox, "No guest messages.");
    Ok(())
}

/// A harness that feeds tma its own conversation, as the pi extension
/// does: guests read it, and approved prompts go back to the harness.
#[tokio::test]
async fn a_client_fed_conversation_is_shared_and_takes_prompts() -> Result {
    let relay = relay().await?;
    let mut host = HostAgent::start(&relay).await?;
    host.initialize_as(
        "pi",
        json!({ "elicitation": { "form": {} }, "experimental": { "tma/source": {} } }),
    )
    .await?;
    let snapshot = |text: &str| {
        json!({
            "jsonrpc": "2.0",
            "method": "notifications/tma/conversation",
            "params": {
                "status": "idle",
                "items": [
                    { "type": "person", "text": "fix the flaky test" },
                    { "type": "tool", "id": "t1", "status": "done", "title": "bash: cargo test" },
                    { "type": "agent", "text": text },
                ],
            },
        })
    };
    host.send(&snapshot("Looking at it.")).await?;
    let (text, is_error) = host.call("share", json!({ "mode": "ask" })).await?;
    assert!(!is_error, "{text}");
    assert!(!text.contains("share_post"), "{text}");
    assert!(text.contains("by its tma extension"), "{text}");
    let link = join_link(&text).ok_or_else(|| format!("no link in {text}"))?;
    let guest = Guest::join(&link).await?;
    let read = guest
        .read_until("read_conversation", "### pi\nLooking at it.")
        .await?;
    assert!(read.contains("- [done] bash: cargo test"), "{read}");

    // Updates reach guests as the harness sends them.
    host.send(&snapshot("Fixed: a race in the setup.")).await?;
    guest
        .read_until("read_conversation", "Fixed: a race in the setup.")
        .await?;

    // The person is asked first; then the harness gets the prompt, framed.
    host.answer = json!({ "action": "accept", "content": { "allow": true } });
    let call = guest_calls(
        &link,
        "send_prompt",
        json!({ "text": "add a regression test" }),
    );
    let (sent, is_error) = serve_until_done(&mut host, call).await?;
    assert!(!is_error, "{sent}");
    assert!(
        host.asked
            .pop_front()
            .unwrap_or_default()
            .contains("asks: add a regression test"),
        "{:?}",
        host.asked
    );
    let prompt = host.prompts.pop().unwrap_or_default();
    assert!(
        prompt.starts_with("[A guest of this shared session"),
        "{prompt}"
    );
    assert!(prompt.ends_with("add a regression test"), "{prompt}");

    // A no delivers nothing.
    host.answer = json!({ "action": "decline" });
    let call = guest_calls(&link, "send_prompt", json!({ "text": "push to main" }));
    let (refused, is_error) = serve_until_done(&mut host, call).await?;
    assert!(is_error && refused.contains("denied"), "{refused}");
    assert!(host.prompts.is_empty(), "{:?}", host.prompts);
    let (inbox, _) = host.call("share_inbox", json!({})).await?;
    assert!(inbox.starts_with("No inbox"), "{inbox}");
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

/// The private host page link `tma share` prints for the host alone.
fn host_link(relay: &Relay, line: &str) -> Option<String> {
    let line = line.trim();
    line.starts_with(&format!("{}/h/", relay.url))
        .then(|| line.to_owned())
}

/// A host page's live state: its event stream, read as JSON states.
struct HostPage {
    events: reqwest::Response,
    buffer: String,
}

impl HostPage {
    async fn open(link: &str) -> Result<Self> {
        let events = reqwest::get(format!("{link}/events"))
            .await?
            .error_for_status()?;
        Ok(Self {
            events,
            buffer: String::new(),
        })
    }

    /// The next state for which `find` says yes.
    async fn until<T>(&mut self, find: impl Fn(&Value) -> Option<T>) -> Result<T> {
        tokio::time::timeout(WAIT, async {
            loop {
                while let Some((event, rest)) = self.buffer.split_once("\n\n") {
                    let event = event.to_owned();
                    self.buffer = rest.to_owned();
                    let Some(data) = event.lines().find_map(|l| l.strip_prefix("data: ")) else {
                        continue;
                    };
                    let Ok(state) = serde_json::from_str::<Value>(data) else {
                        continue;
                    };
                    if let Some(found) = find(&state) {
                        return Ok(found);
                    }
                }
                let chunk = self.events.chunk().await?.ok_or("the page stream ended")?;
                self.buffer.push_str(&String::from_utf8_lossy(&chunk));
            }
        })
        .await?
    }
}

#[tokio::test]
async fn the_host_page_approves_and_denies_guest_input() -> Result {
    let relay = relay().await?;
    let mut share = share(&relay, "ask", "30", "echo tma-e2e-ready; exec cat").await?;
    let page = line_with(&mut share.stderr, |line| host_link(&relay, line)).await?;
    assert!(!page.contains(share.link.rsplit('/').next().unwrap_or("?")));
    let guest = Guest::join(&share.link).await?;
    guest.read_until("read_screen", "tma-e2e-ready").await?;

    // The guest token does not open the host page.
    let as_guest = share.link.replace("/j/", "/h/");
    assert_eq!(reqwest::get(&as_guest).await?.status(), 404);

    let mut host = HostPage::open(&page).await?;
    let http = reqwest::Client::new();
    for (text, allow) in [("hello from the page", true), ("not this one", false)] {
        // The page must be counted open before the guest asks: retry
        // while the host has not heard yet.
        let asking = tokio::spawn({
            let link = share.link.clone();
            let token = guest.token.clone();
            async move {
                let mut guest = Guest::new(&link);
                guest.token = token;
                for _ in 0..50 {
                    let (reply, refused) = guest
                        .call("send_prompt", json!({ "text": text }))
                        .await
                        .map_err(|e| e.to_string())?;
                    if !reply.contains("No supervisor") {
                        return Ok::<_, String>((reply, refused));
                    }
                    tokio::time::sleep(Duration::from_millis(100)).await;
                }
                Err("never asked".to_owned())
            }
        });
        let (id, shown) = host
            .until(|state| {
                let question = state["questions"].as_array()?.first()?.clone();
                Some((
                    question["id"].as_u64()?,
                    question["text"].as_str()?.to_owned(),
                ))
            })
            .await?;
        assert!(
            shown.contains("e2e-guest") && shown.contains(text),
            "{shown}"
        );
        // Answers right as the question appears are not the person's.
        tokio::time::sleep(Duration::from_millis(700)).await;
        let answered = http
            .post(format!("{page}/answer"))
            .json(&json!({ "id": id, "allow": allow }))
            .send()
            .await?;
        assert_eq!(answered.status(), 202);
        let (reply, refused) = asking.await??;
        assert_eq!(refused, !allow, "{reply}");
        if allow {
            guest.read_until("read_screen", text).await?;
        } else {
            assert!(reply.contains("denied"), "{reply}");
        }
        host.until(|state| state["questions"].as_array()?.is_empty().then_some(()))
            .await?;
    }
    let screen = guest.ok("read_screen", json!({})).await?;
    assert!(!screen.contains("not this one"), "{screen}");

    // A mode change from the page reaches guests through the host.
    let command = http
        .post(format!("{page}/command"))
        .json(&json!({ "command": "set_mode", "mode": "read-only" }))
        .send()
        .await?;
    assert_eq!(command.status(), 202);
    host.until(|state| (state["session"]["mode"] == "read-only").then_some(()))
        .await?;
    // Bypass is never granted from a link: the host refuses and says so.
    let bypass = http
        .post(format!("{page}/command"))
        .json(&json!({ "command": "set_mode", "mode": "bypass" }))
        .send()
        .await?;
    assert_eq!(
        bypass.status(),
        202,
        "the relay passes it on; the host decides"
    );
    host.until(|state| {
        let refused = state["notes"].as_array()?.iter().any(|note| {
            note["text"]
                .as_str()
                .is_some_and(|text| text.contains("cannot choose bypass"))
        });
        refused.then_some(())
    })
    .await?;
    let info: Value = serde_json::from_str(&guest.ok("session_info", json!({})).await?)?;
    assert_eq!(info["mode"], "read-only");
    Ok(())
}
