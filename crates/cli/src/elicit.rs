//! The harness's own dialog as a surface: MCP `elicitation/create` asks the
//! person in the client that runs `tma mcp` (Claude Code, Codex, ...), and
//! `notifications/message` carries notes.
//!
//! Log notifications may only be logged by a client, so this surface asks
//! but never counts as showing: in auto mode it still asks for every guest
//! prompt.

use std::time::Duration;

use futures_util::future::BoxFuture;
use serde_json::{Value, json};
use tma_protocol::visibility::Reach;

use crate::{
    host::Answer,
    mcp_peer::{Peer, PeerError},
    surface::{Asked, Surface},
};

/// How long a question waits for the person: under the relay's two
/// minutes, so the guest hears the answer rather than a timeout.
pub(crate) const ANSWER_TIMEOUT: Duration = Duration::from_secs(110);

/// The field of the form that says yes or no.
const ALLOW: &str = "allow";

pub(crate) struct Elicitation {
    peer: Peer,
    timeout: Duration,
}

impl Elicitation {
    pub(crate) fn new(peer: Peer) -> Self {
        Self {
            peer,
            timeout: ANSWER_TIMEOUT,
        }
    }

    #[cfg(test)]
    fn with_timeout(peer: Peer, timeout: Duration) -> Self {
        Self { peer, timeout }
    }
}

impl Surface for Elicitation {
    fn reach(&self) -> Reach {
        Reach {
            shows: false,
            asks: self.peer.client().elicitation_form,
        }
    }

    fn show(&self, text: &str) {
        if self.peer.logs_notices() {
            self.peer.notify(
                "notifications/message",
                json!({ "level": "notice", "logger": "tma", "data": text }),
            );
        }
    }

    fn ask(&self, asked: &Asked) -> BoxFuture<'static, Answer> {
        let (peer, timeout) = (self.peer.clone(), self.timeout);
        let message = asked.message();
        Box::pin(async move {
            let Some(message) = message else {
                return Answer::Unavailable;
            };
            let reply = peer
                .request("elicitation/create", form(&message), timeout)
                .await;
            answer(reply)
        })
    }
}

fn form(message: &str) -> Value {
    // No `mode`: form is the default, and older clients do not know the field.
    json!({
        "message": format!(
            "{message}\n\nThis comes from a guest of your shared session, not from you. \
             Accept to let it through to your agent; decline to refuse it."
        ),
        "requestedSchema": {
            "type": "object",
            "properties": {
                ALLOW: {
                    "type": "boolean",
                    "title": "Let it through",
                    "default": true,
                },
            },
            "required": [ALLOW],
        },
    })
}

/// Only an explicit accept is a yes; a decline or cancel is a no, and no
/// answer means nobody was there.
fn answer(reply: Result<Value, PeerError>) -> Answer {
    let Ok(result) = reply else {
        return Answer::Unavailable;
    };
    match result["action"].as_str() {
        Some("accept") if result["content"][ALLOW] != false => Answer::Once,
        Some("accept" | "decline" | "cancel") => Answer::Deny,
        _ => Answer::Unavailable,
    }
}

#[cfg(test)]
mod tests {
    use tma_protocol::{Input, Mode};

    use super::*;
    use crate::{
        mcp_peer::{
            Client,
            tests::{FakeClient, pair},
        },
        surface::Request,
    };

    fn bob_asks(text: &str) -> Asked {
        Asked {
            who: "guest Bob (codex, g2)".into(),
            request: Request::Input(Input::Prompt { text: text.into() }),
        }
    }

    fn elicitation(form: bool, timeout: Duration) -> (Elicitation, FakeClient) {
        let (peer, _requests, client) = pair();
        peer.set_client(Client {
            elicitation_form: form,
            ..Client::default()
        });
        (Elicitation::with_timeout(peer, timeout), client)
    }

    /// Ask, let the fake client answer `result`, and return the answer
    /// and what the client was asked.
    async fn ask_and_answer(result: Value) -> anyhow::Result<(Answer, Value)> {
        let (surface, mut client) = elicitation(true, Duration::from_secs(5));
        let answer = surface.ask(&bob_asks("run the tests"));
        let answer = tokio::spawn(answer);
        let request = client.next().await?;
        client
            .send(json!({ "jsonrpc": "2.0", "id": request["id"], "result": result }))
            .await?;
        Ok((answer.await?, request))
    }

    #[tokio::test]
    async fn accept_lets_it_through_with_the_whole_text() -> anyhow::Result<()> {
        let (answer, request) =
            ask_and_answer(json!({ "action": "accept", "content": { "allow": true } })).await?;
        assert_eq!(answer, Answer::Once);
        assert_eq!(request["method"], "elicitation/create");
        let message = request["params"]["message"].as_str().unwrap_or_default();
        assert!(
            message.starts_with("guest Bob (codex, g2) via tma asks: run the tests"),
            "{message}"
        );
        Ok(())
    }

    #[tokio::test]
    async fn decline_cancel_and_unticked_are_no() -> anyhow::Result<()> {
        for result in [
            json!({ "action": "decline" }),
            json!({ "action": "cancel" }),
            json!({ "action": "accept", "content": { "allow": false } }),
        ] {
            let (answer, _) = ask_and_answer(result.clone()).await?;
            assert_eq!(answer, Answer::Deny, "{result}");
        }
        let (answer, _) = ask_and_answer(json!({ "action": "maybe" })).await?;
        assert_eq!(answer, Answer::Unavailable);
        Ok(())
    }

    #[tokio::test]
    async fn no_answer_in_time_means_nobody_is_there() -> anyhow::Result<()> {
        let (surface, mut client) = elicitation(true, Duration::from_millis(30));
        let answer = surface.ask(&bob_asks("hi")).await;
        assert_eq!(answer, Answer::Unavailable);
        assert_eq!(client.next().await?["method"], "elicitation/create");
        Ok(())
    }

    #[tokio::test]
    async fn clients_without_forms_cannot_be_asked() {
        let (surface, _client) = elicitation(false, Duration::from_secs(5));
        assert!(!surface.reach().asks);
        assert!(!surface.reach().shows);
        let (surface, _client) = elicitation(true, Duration::from_secs(5));
        assert_eq!(
            surface.reach(),
            Reach {
                shows: false,
                asks: true
            }
        );
    }

    #[tokio::test]
    async fn notes_are_log_messages() -> anyhow::Result<()> {
        let (surface, mut client) = elicitation(true, Duration::from_secs(5));
        surface.show("guest Bob (codex, g2) joined");
        let note = client.next().await?;
        assert_eq!(note["method"], "notifications/message");
        assert_eq!(note["params"]["data"], "guest Bob (codex, g2) joined");
        assert!(note.get("id").is_none());
        let mode = Asked {
            who: "guest Bob (codex, g2)".into(),
            request: Request::Mode(Mode::Auto),
        };
        assert_eq!(
            mode.message().as_deref(),
            Some("guest Bob (codex, g2) via tma asks for mode auto")
        );
        Ok(())
    }
}
