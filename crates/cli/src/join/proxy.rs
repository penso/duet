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
    // Ids of requests sent that the host has not answered yet.
    let mut due = HashSet::new();
    while open || !due.is_empty() {
        tokio::select! {
            line = read_line(&mut input), if open => match line? {
                Some(mut line) => {
                    if let Some(id) = id_of(&line) {
                        due.insert(id);
                    }
                    line.push(b'\n');
                    write.write_all(&line).await.context("the share ended")?;
                    write.flush().await.context("the share ended")?;
                },
                None => open = false,
            },
            line = read_line(&mut from_host) => {
                let mut line = line?.context("the share ended")?;
                if !from_host_allowed(&line, &mut due) {
                    continue;
                }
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

/// The host is untrusted: pass on only answers to requests the harness
/// sent (each once) and notifications. A request from the host, such as
/// asking the guest's model to sample, never reaches the harness.
fn from_host_allowed(line: &[u8], due: &mut HashSet<String>) -> bool {
    let Ok(message) = serde_json::from_slice::<Value>(line) else {
        return false;
    };
    let is_answer = message.get("result").is_some() || message.get("error").is_some();
    match id_of(line) {
        Some(id) => is_answer && due.remove(&id),
        None => message["method"]
            .as_str()
            .is_some_and(|method| method.starts_with("notifications/")),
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
                    let reply = checked(id.as_ref(), http.post(line).await);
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
                    let reply = checked(id.as_ref(), http.post(line).await);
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
/// posted, with its id, and nothing at all for a notification. Anything
/// else (a request of the relay's own, another id) becomes an error.
fn checked(id: Option<&Value>, reply: anyhow::Result<Option<String>>) -> Option<String> {
    let id = id.filter(|id| !id.is_null())?;
    let reply = match reply {
        Ok(reply) => reply,
        Err(error) => return Some(failed(id, &format!("{error:#}"))),
    };
    let answers = reply
        .as_deref()
        .and_then(|text| serde_json::from_str::<Value>(text).ok())
        .is_some_and(|message| {
            message.get("id") == Some(id)
                && (message.get("result").is_some() || message.get("error").is_some())
        });
    Some(match reply {
        Some(reply) if answers => reply,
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
        assert_eq!(checked(Some(&id), Ok(Some(answer.clone()))), Some(answer));
        let request = r#"{"jsonrpc":"2.0","id":4,"method":"sampling/createMessage"}"#;
        let other = r#"{"jsonrpc":"2.0","id":5,"result":{}}"#;
        for reply in [request, other] {
            let replaced = checked(Some(&id), Ok(Some(reply.into()))).unwrap_or_default();
            assert!(replaced.contains("something else"), "{replaced}");
        }
        assert_eq!(
            checked(None, Ok(Some(other.into()))),
            None,
            "notifications get nothing"
        );
    }

    #[test]
    fn the_host_can_only_answer() {
        let mut due = HashSet::from([id_of(br#"{"id":1}"#).unwrap_or_default()]);
        let sampling = br#"{"jsonrpc":"2.0","id":9,"method":"sampling/createMessage","params":{}}"#;
        assert!(!from_host_allowed(sampling, &mut due));
        let stranger = br#"{"jsonrpc":"2.0","id":2,"result":{}}"#;
        assert!(!from_host_allowed(stranger, &mut due));
        let answer = br#"{"jsonrpc":"2.0","id":1,"result":{}}"#;
        assert!(from_host_allowed(answer, &mut due));
        assert!(!from_host_allowed(answer, &mut due), "answered only once");
        let note = br#"{"jsonrpc":"2.0","method":"notifications/tools/list_changed"}"#;
        assert!(from_host_allowed(note, &mut due));
        assert!(!from_host_allowed(b"not json", &mut due));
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
