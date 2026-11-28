//! A guest's line to the session's MCP, whatever carries it: one request
//! at a time, for the viewer.

use anyhow::{Context, bail};
use serde_json::{Value, json};
use tokio::io::{AsyncWriteExt, BufReader, DuplexStream, ReadHalf, WriteHalf};

use super::{Target, http::Http, sanitize};
use crate::e2e::{self, Dialed, Keep, lines::read_line};

pub(crate) enum Channel {
    Http(Http),
    Tunnel {
        reader: BufReader<ReadHalf<DuplexStream>>,
        writer: WriteHalf<DuplexStream>,
        _keep: Keep,
    },
}

impl Channel {
    pub(crate) async fn open(target: Target) -> anyhow::Result<Self> {
        Ok(match target {
            Target::Http { mcp_url } => Self::Http(Http::new(mcp_url)),
            Target::Sheprd(invite) => {
                let Dialed { io, keep } = e2e::dial(&invite).await?;
                let (read, writer) = tokio::io::split(io);
                Self::Tunnel {
                    reader: BufReader::new(read),
                    writer,
                    _keep: keep,
                }
            },
        })
    }

    /// Send one message; its answer, if it has an id.
    async fn send(&mut self, message: &Value) -> anyhow::Result<Option<Value>> {
        let id = message.get("id").cloned();
        let mut line = message.to_string().into_bytes();
        match self {
            Self::Http(http) => {
                let reply = http.post(line).await?;
                reply
                    .map(|text| serde_json::from_str(&text).map_err(Into::into))
                    .transpose()
            },
            Self::Tunnel { reader, writer, .. } => {
                line.push(b'\n');
                writer.write_all(&line).await?;
                writer.flush().await?;
                let Some(id) = id else { return Ok(None) };
                loop {
                    let line = read_line(reader).await?.context("the share ended")?;
                    let Ok(reply) = serde_json::from_slice::<Value>(&line) else {
                        continue;
                    };
                    if reply.get("id") == Some(&id) {
                        return Ok(Some(reply));
                    }
                }
            },
        }
    }

    /// Leave the session, so the host sees this guest go.
    pub(crate) async fn leave(self) {
        if let Self::Http(http) = &self {
            http.leave().await;
        }
    }

    pub(crate) async fn notify(&mut self, method: &str) -> anyhow::Result<()> {
        self.send(&json!({ "jsonrpc": "2.0", "method": method }))
            .await
            .map(drop)
    }

    /// Call `method`; its result, or its error as one.
    pub(crate) async fn call(
        &mut self,
        id: u64,
        method: &str,
        params: Value,
    ) -> anyhow::Result<Value> {
        let reply = self
            .send(&json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params }))
            .await?
            .context("no answer")?;
        if let Some(error) = reply.get("error") {
            // Host-chosen text, on its way to this terminal.
            let message = error["message"].as_str().unwrap_or("the session refused");
            bail!("{}", sanitize(message));
        }
        Ok(reply.get("result").cloned().unwrap_or(Value::Null))
    }
}
