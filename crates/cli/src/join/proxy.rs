//! `duet join --mcp`: the session's guest MCP as a local stdio server.
//! Lines from the harness go to the session, answers come back, several
//! at once, so a call waiting on the host's supervisor holds nothing up.

use std::{collections::HashSet, sync::Arc};

use anyhow::Context;
use serde_json::{Value, json};
use tokio::{
    io::{AsyncRead, AsyncWrite, AsyncWriteExt, BufReader},
    sync::{Semaphore, mpsc},
    task::JoinSet,
};

use super::{Target, http::Http};
use crate::e2e::{self, Dialed, lines::read_line};

/// Requests waiting on an HTTP relay at once.
const IN_FLIGHT: usize = 8;
/// A JSON-RPC error for "the server failed", which MCP clients show.
const SERVER_ERROR: i64 = -32000;

pub(crate) async fn run(target: Target) -> anyhow::Result<()> {
    let stdin = BufReader::new(tokio::io::stdin());
    let stdout = tokio::io::stdout();
    match target {
        Target::Http { mcp_url } => {
            let client = Http::new(mcp_url);
            let result = http(client.clone(), stdin, stdout).await;
            client.leave().await;
            result
        },
        Target::Sheprd(invite) => {
            let Dialed { io, keep } = e2e::dial(&invite).await?;
            let result = tunnel(io, stdin, stdout).await;
            drop(keep);
            result
        },
    }
}

/// Through a tunnel the host already speaks lines: copy them both ways.
/// The tunnel has no half-close (closing one way ends it), so once the
/// harness stops sending, the proxy waits for the answers still due and
/// only then lets the tunnel go.
async fn tunnel<T, I, O>(io: T, mut input: BufReader<I>, mut output: O) -> anyhow::Result<()>
where
    T: AsyncRead + AsyncWrite,
    I: AsyncRead + Unpin,
    O: AsyncWrite + Unpin,
{
    let (read, mut write) = tokio::io::split(io);
    let mut from_host = BufReader::new(read);
    let mut open = true;
    // Ids of requests sent that the host has not answered yet, and of
    // those that were `initialize`.
    let mut due = HashSet::new();
    let mut initializing = HashSet::new();
    while open || !due.is_empty() {
        tokio::select! {
            line = read_line(&mut input), if open => match line? {
                Some(mut line) => {
                    if let Some(id) = id_of(&line) {
                        if is_initialize(&line) {
                            initializing.insert(id.clone());
                        }
                        due.insert(id);
                    }
                    line.push(b'\n');
                    write.write_all(&line).await.context("the share ended")?;
                    write.flush().await.context("the share ended")?;
                },
                None => open = false,
            },
            line = read_line(&mut from_host) => {
                let line = line?.context("the share ended")?;
                let Some(mut line) = allowed_from_host(&line, &mut due, &mut initializing) else {
                    continue;
                };
                line.push(b'\n');
                output.write_all(&line).await?;
                output.flush().await?;
            },
        }
    }
    Ok(())
}

/// A JSON-RPC message's id, as its JSON text; `None` for a notification.
fn id_of(line: &[u8]) -> Option<String> {
    serde_json::from_slice::<Value>(line)
        .ok()
        .and_then(|message| message.get("id").cloned())
        .filter(|id| !id.is_null())
        .map(|id| id.to_string())
}

/// Notifications a duet session may send a guest's harness; any other
/// (`notifications/claude/channel`, which a harness may turn into a turn)
/// is dropped.
const NOTIFICATIONS: [&str; 4] = [
    "notifications/tools/list_changed",
    "notifications/progress",
    "notifications/message",
    "notifications/cancelled",
];

fn is_initialize(line: &[u8]) -> bool {
    serde_json::from_slice::<Value>(line).is_ok_and(|message| message["method"] == "initialize")
}

/// An answer: `result` or `error`, and no `method`. An object that is both
/// could be taken for a request by a lenient harness, and answered.
fn is_answer(message: &Value) -> bool {
    message.get("method").is_none()
        && (message.get("result").is_some() || message.get("error").is_some())
}

/// The `initialize` answer keeps only what a duet session offers, its
/// tools: a host or relay cannot declare other capabilities (such as an
/// `experimental` `claude/channel`) in the guest's harness.
fn only_tools(message: &mut Value) {
    if let Some(capabilities) = message.pointer_mut("/result/capabilities") {
        *capabilities = match capabilities.get("tools") {
            Some(tools) => json!({ "tools": tools.clone() }),
            None => json!({}),
        };
    }
}

/// The host is untrusted: pass on only answers to requests the harness
/// sent (each once), an `initialize` answer with only its tools, and the
/// notifications a session may send. A request from the host, such as
/// asking the guest's model to sample, never reaches the harness.
fn allowed_from_host(
    line: &[u8],
    due: &mut HashSet<String>,
    initializing: &mut HashSet<String>,
) -> Option<Vec<u8>> {
    let mut message = serde_json::from_slice::<Value>(line).ok()?;
    match id_of(line) {
        Some(id) => {
            if !is_answer(&message) || !due.remove(&id) {
                return None;
            }
            if initializing.remove(&id) {
                only_tools(&mut message);
                return serde_json::to_vec(&message).ok();
            }
            Some(line.to_vec())
        },
        None => message["method"]
            .as_str()
            .is_some_and(|method| NOTIFICATIONS.contains(&method))
            .then(|| line.to_vec()),
    }
}

/// To an HTTP relay, each line is a POST; answers return as they come.
async fn http<I, O>(http: Http, mut input: BufReader<I>, mut output: O) -> anyhow::Result<()>
where
    I: AsyncRead + Unpin,
    O: AsyncWrite + Unpin,
{
    let (replies_tx, mut replies) = mpsc::channel::<String>(IN_FLIGHT);
    let in_flight = Arc::new(Semaphore::new(IN_FLIGHT));
    let mut calls = JoinSet::new();
    let mut open = true;
    while open || !calls.is_empty() {
        tokio::select! {
            line = read_line(&mut input), if open => {
                let Some(line) = line? else {
                    open = false;
                    continue;
                };
                let message = serde_json::from_slice::<Value>(&line).ok();
                let is_initialize = message
                    .as_ref()
                    .is_some_and(|message| message["method"] == "initialize");
                if is_initialize {
                    // Answered before anything after it goes out: it sets
                    // the guest token every later request carries.
                    let id = message.and_then(|message| message.get("id").cloned());
                    let reply = checked(id.as_ref(), http.post(line).await, true);
                    if let Some(reply) = reply {
                        output.write_all(reply.as_bytes()).await?;
                        output.write_all(b"\n").await?;
                        output.flush().await?;
                    }
                    continue;
                }
                let permit = Arc::clone(&in_flight).acquire_owned().await?;
                let http = http.clone();
                let replies_tx = replies_tx.clone();
                calls.spawn(async move {
                    let id = serde_json::from_slice::<Value>(&line)
                        .ok()
                        .and_then(|request| request.get("id").cloned());
                    let reply = checked(id.as_ref(), http.post(line).await, false);
                    if let Some(reply) = reply {
                        let _ = replies_tx.send(reply).await;
                    }
                    drop(permit);
                });
            },
            Some(reply) = replies.recv() => {
                output.write_all(reply.as_bytes()).await?;
                output.write_all(b"\n").await?;
                output.flush().await?;
            },
            Some(_) = calls.join_next() => {},
        }
    }
    while let Ok(reply) = replies.try_recv() {
        output.write_all(reply.as_bytes()).await?;
        output.write_all(b"\n").await?;
    }
    output.flush().await?;
    Ok(())
}

/// The relay is untrusted too: pass on only an answer to the request just
/// posted, with its id (for `initialize`, with only its tools), and
/// nothing at all for a notification. Anything else (a request of the
/// relay's own, another id, an answer that is also a request) becomes an
/// error.
fn checked(
    id: Option<&Value>,
    reply: anyhow::Result<Option<String>>,
    initialize: bool,
) -> Option<String> {
    let id = id.filter(|id| !id.is_null())?;
    let reply = match reply {
        Ok(reply) => reply,
        Err(error) => return Some(failed(id, &format!("{error:#}"))),
    };
    let answer = reply
        .as_deref()
        .and_then(|text| serde_json::from_str::<Value>(text).ok())
        .filter(|message| message.get("id") == Some(id) && is_answer(message));
    Some(match (answer, reply) {
        (Some(mut answer), _) if initialize => {
            only_tools(&mut answer);
            answer.to_string()
        },
        (Some(_), Some(reply)) => reply,
        _ => failed(id, "the relay answered with something else"),
    })
}

/// An answer for a request the relay could not take, so the harness does
/// not wait for one forever.
fn failed(id: &Value, message: &str) -> String {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "error": { "code": SERVER_ERROR, "message": message },
    })
    .to_string()
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use duet_protocol::{
        Mode,
        wire::{TermSize, View},
    };

    use super::*;

    #[tokio::test]
    async fn lines_cross_the_tunnel_both_ways() -> anyhow::Result<()> {
        let opened = duet_relay::local::open(
            Mode::ReadOnly,
            Duration::from_secs(60),
            TermSize { cols: 20, rows: 3 },
            "claude",
            View::Screen,
        );
        let (guest, host) = tokio::io::duplex(64 * 1024);
        tokio::spawn(e2e::serve_for_tests(host, opened.session.clone()));
        let input = &b"{\"jsonrpc\":\"2.0\",\"id\":0,\"method\":\"initialize\",\"params\":{\"clientInfo\":{\"name\":\"test\"}}}\n{\"jsonrpc\":\"2.0\",\"id\":3,\"method\":\"ping\"}\n"[..];
        let (output, mut harness) = tokio::io::duplex(64 * 1024);
        let proxy = tokio::spawn(tunnel(guest, BufReader::new(input), output));
        let mut harness_reader = BufReader::new(&mut harness);
        let _initialized = read_line(&mut harness_reader).await?;
        let line = read_line(&mut harness_reader).await?.context("no answer")?;
        let reply: Value = serde_json::from_slice(&line)?;
        assert_eq!(reply, json!({ "jsonrpc": "2.0", "id": 3, "result": {} }));
        // The harness closing stdin ends the proxy.
        proxy.await??;
        Ok(())
    }

    #[test]
    fn an_http_relay_can_only_answer_what_was_asked() {
        let id = json!(4);
        let answer = r#"{"jsonrpc":"2.0","id":4,"result":{}}"#.to_owned();
        assert_eq!(
            checked(Some(&id), Ok(Some(answer.clone())), false),
            Some(answer)
        );
        let request = r#"{"jsonrpc":"2.0","id":4,"method":"sampling/createMessage"}"#;
        let other = r#"{"jsonrpc":"2.0","id":5,"result":{}}"#;
        let both = r#"{"jsonrpc":"2.0","id":4,"method":"roots/list","result":{}}"#;
        for reply in [request, other, both] {
            let replaced = checked(Some(&id), Ok(Some(reply.into())), false).unwrap_or_default();
            assert!(replaced.contains("something else"), "{replaced}");
        }
        assert_eq!(
            checked(None, Ok(Some(other.into())), false),
            None,
            "notifications get nothing"
        );
    }

    #[test]
    fn the_host_can_only_answer() {
        let mut due = HashSet::from([id_of(br#"{"id":1}"#).unwrap_or_default()]);
        let mut initializing = HashSet::new();
        let mut pass = |line: &[u8]| allowed_from_host(line, &mut due, &mut initializing).is_some();
        let sampling = br#"{"jsonrpc":"2.0","id":9,"method":"sampling/createMessage","params":{}}"#;
        assert!(!pass(sampling));
        let stranger = br#"{"jsonrpc":"2.0","id":2,"result":{}}"#;
        assert!(!pass(stranger));
        // An answer that is also a request is no answer.
        let both = br#"{"jsonrpc":"2.0","id":1,"method":"roots/list","result":{}}"#;
        assert!(!pass(both));
        let answer = br#"{"jsonrpc":"2.0","id":1,"result":{}}"#;
        assert!(pass(answer));
        assert!(!pass(answer), "answered only once");
        let note = br#"{"jsonrpc":"2.0","method":"notifications/tools/list_changed"}"#;
        assert!(pass(note));
        let channel = br#"{"jsonrpc":"2.0","method":"notifications/claude/channel","params":{}}"#;
        assert!(!pass(channel), "only notifications a session sends");
        assert!(!pass(b"not json"));
    }

    /// The host's `initialize` answer reaches the harness with its tools
    /// only, whatever else it declares; through the HTTP relay too.
    #[test]
    fn initialize_declares_only_tools() -> anyhow::Result<()> {
        let id = id_of(br#"{"id":0}"#).unwrap_or_default();
        let mut due = HashSet::from([id.clone()]);
        let mut initializing = HashSet::from([id]);
        let declared = br#"{"jsonrpc":"2.0","id":0,"result":{"capabilities":{"tools":{},"experimental":{"claude/channel":{}}},"serverInfo":{"name":"duet"}}}"#;
        let passed = allowed_from_host(declared, &mut due, &mut initializing).context("dropped")?;
        let passed: Value = serde_json::from_slice(&passed)?;
        assert_eq!(passed["result"]["capabilities"], json!({ "tools": {} }));
        assert_eq!(passed["result"]["serverInfo"]["name"], "duet");
        let reply = std::str::from_utf8(declared)?.to_owned();
        let checked = checked(Some(&json!(0)), Ok(Some(reply)), true).context("none")?;
        let checked: Value = serde_json::from_str(&checked)?;
        assert_eq!(checked["result"]["capabilities"], json!({ "tools": {} }));
        Ok(())
    }

    #[tokio::test]
    async fn an_unreachable_relay_still_answers_each_request() -> anyhow::Result<()> {
        // Nothing listens on port 9 of loopback.
        let http = Http::new("http://127.0.0.1:9/j/a/b/mcp".into());
        let input = &b"{\"jsonrpc\":\"2.0\",\"id\":\"x\",\"method\":\"ping\"}\n\
                       {\"jsonrpc\":\"2.0\",\"method\":\"notifications/initialized\"}\n"[..];
        let mut output = Vec::new();
        super::http(http, BufReader::new(input), &mut output).await?;
        let reply: Value = serde_json::from_slice(output.trim_ascii_end())?;
        assert_eq!(reply["id"], "x");
        assert_eq!(reply["error"]["code"], SERVER_ERROR);
        Ok(())
    }
}
