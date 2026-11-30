//! One JSON-RPC message to a duet relay's MCP endpoint (Streamable HTTP,
//! JSON responses), as `duet join` sends them.

use std::{
    sync::{Arc, Mutex, PoisonError},
    time::Duration,
};

use anyhow::bail;
use serde_json::Value;

use crate::e2e::lines::MAX_LINE;

/// The header naming this guest once `initialize` admitted it.
const SESSION_HEADER: &str = "mcp-session-id";

/// Longer than a guest waits for the supervisor (two minutes).
const TIMEOUT: Duration = Duration::from_secs(150);

#[derive(Clone)]
pub(crate) struct Http {
    agent: ureq::Agent,
    url: String,
    /// This guest's own token, from `initialize`, sent on every request
    /// after it.
    session: Arc<Mutex<Option<String>>>,
}

impl Http {
    pub(crate) fn new(url: String) -> Self {
        let agent = ureq::Agent::config_builder()
            .timeout_global(Some(TIMEOUT))
            .max_redirects(0)
            .http_status_as_error(false)
            .build()
            .into();
        Self {
            agent,
            url,
            session: Arc::default(),
        }
    }

    fn session(&self) -> Option<String> {
        self.session
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    /// End this guest's session, so the host sees it leave.
    pub(crate) async fn leave(&self) {
        let Some(token) = self.session() else { return };
        let this = self.clone();
        let _ = tokio::task::spawn_blocking(move || {
            this.agent
                .delete(&this.url)
                .header(SESSION_HEADER, &token)
                .call()
        })
        .await;
    }

    /// Send `body`; the answer as one line of JSON, or `None` for a
    /// notification.
    pub(crate) async fn post(&self, body: Vec<u8>) -> anyhow::Result<Option<String>> {
        let this = self.clone();
        tokio::task::spawn_blocking(move || this.post_blocking(&body)).await?
    }

    fn post_blocking(&self, body: &[u8]) -> anyhow::Result<Option<String>> {
        let mut request = self
            .agent
            .post(&self.url)
            .header("content-type", "application/json")
            .header("accept", "application/json, text/event-stream");
        if let Some(token) = self.session() {
            request = request.header(SESSION_HEADER, &token);
        }
        let mut response = request.send(body)?;
        if let Some(token) = response
            .headers()
            .get(SESSION_HEADER)
            .and_then(|value| value.to_str().ok())
        {
            *self.session.lock().unwrap_or_else(PoisonError::into_inner) = Some(token.to_owned());
        }
        match response.status().as_u16() {
            202 => return Ok(None),
            200 => {},
            404 => bail!(
                "the share is not there: it ended, the link is wrong, or the host removed you"
            ),
            status => bail!("the relay answered HTTP {status}"),
        }
        let bytes = response
            .body_mut()
            .with_config()
            .limit(u64::try_from(MAX_LINE)?)
            .read_to_vec()?;
        // Re-encoded, so the answer is one line whatever the relay sent.
        let value: Value = serde_json::from_slice(&bytes)?;
        Ok(Some(value.to_string()))
    }
}
