//! One end of the proxy: the client or the agent. duet writes there what
//! it passes along, and its own requests, whose answers it keeps.
//!
//! duet's request ids are strings with a random prefix (`duet-<hex>-N`), so
//! they cannot collide with the peers' own. Each side keeps the requests
//! duet sent it: an answer is taken only from the side that was asked, so
//! the agent can never answer a question duet asked the person.

use std::{
    collections::HashMap,
    sync::{
        Arc, Mutex, MutexGuard,
        atomic::{AtomicU64, Ordering},
    },
    time::Duration,
};

use anyhow::{Context, bail};
use serde_json::{Value, json};
use tokio::{
    io::{AsyncBufRead, AsyncBufReadExt, AsyncWrite, AsyncWriteExt},
    sync::{mpsc, oneshot},
};

use super::state::id_key;

/// Lines waiting for a slow peer. Bounded, so a stuck peer slows duet
/// instead of growing memory.
const QUEUE: usize = 1_024;

type Waiting = Arc<Mutex<HashMap<String, oneshot::Sender<Value>>>>;

#[derive(Clone)]
pub(crate) struct Side {
    /// `None` once duet is done writing to this peer.
    lines: Arc<Mutex<Option<mpsc::Sender<Vec<u8>>>>>,
    waiting: Waiting,
    prefix: Arc<str>,
    next: Arc<AtomicU64>,
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// The next line of `input` without its `\n`: text, or the bytes of
/// a line that is not UTF-8. `None` at the end of the input or on an error.
pub(crate) async fn next_line(
    input: &mut (impl AsyncBufRead + Unpin),
) -> Option<Result<String, Vec<u8>>> {
    let mut line = Vec::new();
    match input.read_until(b'\n', &mut line).await {
        Ok(0) | Err(_) => return None,
        Ok(_) => {},
    }
    // Only the `\n` duet writes back: a `\r` before it stays, so the line
    // passes on byte for byte (JSON allows it as trailing whitespace).
    if line.ends_with(b"\n") {
        line.pop();
    }
    Some(String::from_utf8(line).map_err(|error| error.into_bytes()))
}

/// Takes a request off the waiting list when dropped.
struct Forget {
    waiting: Waiting,
    key: String,
}

impl Drop for Forget {
    fn drop(&mut self) {
        lock(&self.waiting).remove(&self.key);
    }
}

impl Side {
    /// A side writing newline-delimited messages to `out` until it closes.
    pub(crate) fn new(out: impl AsyncWrite + Unpin + Send + 'static, prefix: &str) -> Self {
        let (lines, mut rx) = mpsc::channel::<Vec<u8>>(QUEUE);
        tokio::spawn(async move {
            let mut out = out;
            while let Some(mut line) = rx.recv().await {
                line.push(b'\n');
                if out.write_all(&line).await.is_err() || out.flush().await.is_err() {
                    break;
                }
            }
            let _ = out.shutdown().await;
        });
        Self {
            lines: Arc::new(Mutex::new(Some(lines))),
            waiting: Arc::default(),
            prefix: prefix.into(),
            next: Arc::default(),
        }
    }

    /// Pass a line along as it came.
    pub(crate) async fn send_line(&self, line: String) -> anyhow::Result<()> {
        self.send_bytes(line.into_bytes()).await
    }

    /// Pass a line along as it came, UTF-8 or not.
    pub(crate) async fn send_bytes(&self, line: Vec<u8>) -> anyhow::Result<()> {
        let lines = lock(&self.lines).clone().context("duet is done writing")?;
        lines.send(line).await.context("the peer closed")
    }

    /// Write nothing more: the peer reads the end of its input once what
    /// is queued is written.
    pub(crate) fn finish(&self) {
        lock(&self.lines).take();
    }

    pub(crate) async fn notify(&self, method: &str, params: Value) -> anyhow::Result<()> {
        let message = json!({ "jsonrpc": "2.0", "method": method, "params": params });
        self.send_line(message.to_string()).await
    }

    pub(crate) async fn respond(&self, id: &Value, result: Value) -> anyhow::Result<()> {
        let message = json!({ "jsonrpc": "2.0", "id": id, "result": result });
        self.send_line(message.to_string()).await
    }

    /// A fresh id for a request of duet's own.
    pub(crate) fn next_id(&self) -> Value {
        let n = self.next.fetch_add(1, Ordering::Relaxed);
        Value::String(format!("{}-{n}", self.prefix))
    }

    /// Send a request with `id` and wait for its answer: the result, or an
    /// error for a JSON-RPC error, a closed peer, or no answer in time.
    pub(crate) async fn request(
        &self,
        id: Value,
        method: &str,
        params: Value,
        timeout: Duration,
    ) -> anyhow::Result<Value> {
        let key = id_key(&id);
        let (tx, rx) = oneshot::channel();
        lock(&self.waiting).insert(key.clone(), tx);
        // Taken off the waiting list however this ends, dropped included
        // (another surface answered first).
        let _waiting = Forget {
            waiting: self.waiting.clone(),
            key,
        };
        let message = json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params });
        self.send_line(message.to_string()).await?;
        let answer = tokio::time::timeout(timeout, rx).await;
        let response = match answer {
            Ok(Ok(response)) => response,
            Ok(Err(_)) => bail!("the peer closed"),
            Err(_) => bail!("no answer in time"),
        };
        if let Some(error) = response.get("error") {
            bail!("the peer refused: {error}");
        }
        Ok(response.get("result").cloned().unwrap_or(Value::Null))
    }

    /// How many of duet's requests wait for an answer.
    #[cfg(test)]
    pub(crate) fn waiting(&self) -> usize {
        lock(&self.waiting).len()
    }

    /// Refuse a request: duet does not pass it along.
    pub(crate) async fn refuse(&self, id: &Value, why: &str) -> anyhow::Result<()> {
        let error = json!({ "code": -32600, "message": why });
        let message = json!({ "jsonrpc": "2.0", "id": id, "error": error });
        self.send_line(message.to_string()).await
    }

    /// Take a response from this side if it answers a request of duet's;
    /// it is then not passed along.
    pub(crate) fn take_answer(&self, id: &Value, response: &Value) -> bool {
        match lock(&self.waiting).remove(&id_key(id)) {
            Some(waiter) => {
                let _ = waiter.send(response.clone());
                true
            },
            None => false,
        }
    }

    /// Whether an id is one of duet's own on this side.
    pub(crate) fn is_ours(&self, id: &Value) -> bool {
        id.as_str().is_some_and(|id| {
            id.starts_with(&*self.prefix) && id[self.prefix.len()..].starts_with('-')
        })
    }

    /// The peer is gone: every waiting request fails.
    pub(crate) fn close(&self) {
        lock(&self.waiting).clear();
    }
}

/// A random id prefix, so duet's ids never match a peer's.
pub(crate) fn random_prefix() -> anyhow::Result<String> {
    let mut random = [0_u8; 6];
    getrandom::fill(&mut random).map_err(|error| anyhow::anyhow!("no randomness: {error}"))?;
    Ok(format!("duet-{}", hex::encode(random)))
}
