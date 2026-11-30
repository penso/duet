//! An opencode session as a share source, through opencode's own local
//! server API: its messages read live, and guest prompts queued into it.
//!
//! opencode 2 runs one local service per user that its terminal clients
//! (and the MCP servers it starts) talk to. The service writes its URL and
//! password to `<state>/opencode/service.json`; clients authenticate with
//! HTTP basic auth as user `opencode`. The session is the one running now
//! in this working directory; with none or several, none is guessed.
//!
//! [`FormSurface`] asks the person in that session's own dialog.

mod form;

use std::{path::PathBuf, time::Duration};

use anyhow::{Context, bail};
use secrecy::{ExposeSecret, SecretString};
use serde_json::{Value, json};
use tokio::sync::watch;

use crate::{
    conversation::{Conversation, Item, MAX_ITEMS, Rendered, Status, ToolStatus},
    transcript::tool_title,
    usage::{Meter, Spent, micros},
};

const _: () = assert!(
    MAX_ITEMS <= crate::usage::REMEMBERED,
    "the meter must remember every message read again"
);

pub(crate) use form::FormSurface;

const USER: &str = "opencode";
const POLL: Duration = Duration::from_secs(1);
const REQUEST_TIMEOUT: Duration = Duration::from_secs(10);

/// A connection to the opencode session this process serves.
#[derive(Clone)]
pub(crate) struct Opencode {
    http: reqwest::Client,
    url: String,
    password: SecretString,
    session: String,
}

/// What connecting returns: the session and its conversation as text.
pub(crate) struct Connected {
    pub(crate) session: Opencode,
    pub(crate) conversation: watch::Receiver<Rendered>,
}

/// `$XDG_STATE_HOME/opencode/service.json`, or under `~/.local/state`.
fn service_file() -> Option<PathBuf> {
    let state = std::env::var_os("XDG_STATE_HOME")
        .map(PathBuf::from)
        .or_else(|| Some(PathBuf::from(std::env::var_os("HOME")?).join(".local/state")))?;
    Some(state.join("opencode").join("service.json"))
}

impl Opencode {
    /// Find the service and this directory's session, and start following it.
    /// What the session spends is charged through `meter`.
    pub(crate) async fn connect(cwd: &str, mut meter: Meter) -> anyhow::Result<Connected> {
        let path = service_file().context("no home directory")?;
        let service: Value = serde_json::from_slice(
            &tokio::fs::read(&path)
                .await
                .with_context(|| format!("no opencode service at {}", path.display()))?,
        )?;
        let url = service["url"]
            .as_str()
            .context("the opencode service file has no url")?
            .trim_end_matches('/')
            .to_owned();
        if !is_loopback(&url) {
            bail!("the opencode service is not on this machine");
        }
        let password = SecretString::from(service["password"].as_str().unwrap_or_default());
        let http = reqwest::Client::builder()
            .timeout(REQUEST_TIMEOUT)
            .build()?;
        let mut client = Self {
            http,
            url,
            password,
            session: String::new(),
        };
        client.session = client.find_session(cwd).await?;
        let messages = client.messages().await?;
        meter_messages(&messages, &mut meter);
        let (updates, conversation) = watch::channel(render(&messages));
        tokio::spawn(client.clone().follow(updates, meter));
        Ok(Connected {
            session: client,
            conversation,
        })
    }

    /// A client for `session` of the server at `url`, for tests.
    #[cfg(test)]
    pub(crate) fn at(url: &str, session: &str) -> anyhow::Result<Self> {
        Ok(Self {
            http: reqwest::Client::builder()
                .timeout(REQUEST_TIMEOUT)
                .build()?,
            url: url.to_owned(),
            password: SecretString::from(""),
            session: session.to_owned(),
        })
    }

    /// Whether this server takes forms (opencode 2 does): the session's
    /// open forms, read and dropped.
    async fn forms(&self) -> anyhow::Result<()> {
        self.get(&format!("/api/session/{}/form", self.session), &[])
            .await
            .map(drop)
    }

    /// Show `form` in the session; its id.
    async fn open_form(&self, form: &Value) -> anyhow::Result<String> {
        let created: Value = self
            .http
            .post(format!("{}/api/session/{}/form", self.url, self.session))
            .basic_auth(USER, Some(self.password.expose_secret()))
            .json(form)
            .send()
            .await?
            .error_for_status()?
            .json()
            .await?;
        created["data"]["id"]
            .as_str()
            .map(str::to_owned)
            .context("opencode gave the form no id")
    }

    /// A form's `state`: pending, answered, or cancelled.
    async fn form_state(&self, id: &str) -> anyhow::Result<Value> {
        let form = self
            .get(&format!("/api/session/{}/form/{id}", self.session), &[])
            .await?;
        Ok(form["data"]["state"].clone())
    }

    /// Take a form back; nothing happens once it is answered.
    async fn close_form(&self, id: &str) {
        let closed = self
            .http
            .delete(format!(
                "{}/api/session/{}/form/{id}",
                self.url, self.session
            ))
            .basic_auth(USER, Some(self.password.expose_secret()))
            .send()
            .await;
        if let Err(error) = closed {
            tracing::debug!(%error, "could not take the opencode form back");
        }
    }

    async fn get(&self, path: &str, query: &[(&str, &str)]) -> anyhow::Result<Value> {
        let response = self
            .http
            .get(format!("{}{path}", self.url))
            .query(query)
            .basic_auth(USER, Some(self.password.expose_secret()))
            .send()
            .await?
            .error_for_status()?;
        Ok(response.json().await?)
    }

    async fn find_session(&self, cwd: &str) -> anyhow::Result<String> {
        let sessions = self.get("/api/session", &[("directory", cwd)]).await?;
        // Without the running list no session can be told from another.
        let active = self.get("/api/session/active", &[]).await?;
        pick_session(&sessions["data"], &active["data"], cwd)
            .context("opencode has no one running session in this directory to share")
    }

    /// The session's last messages, newest first.
    async fn messages(&self) -> anyhow::Result<Value> {
        let limit = MAX_ITEMS.to_string();
        let mut page = self
            .get(
                &format!("/api/session/{}/message", self.session),
                &[("order", "desc"), ("limit", &limit)],
            )
            .await?;
        Ok(page["data"].take())
    }

    async fn follow(self, updates: watch::Sender<Rendered>, mut meter: Meter) {
        let mut interval = tokio::time::interval(POLL);
        while !updates.is_closed() {
            interval.tick().await;
            let Ok(messages) = self.messages().await else {
                continue;
            };
            meter_messages(&messages, &mut meter);
            let text = render(&messages);
            updates.send_if_modified(|current| {
                let changed = *current != text;
                if changed {
                    *current = text;
                }
                changed
            });
        }
    }

    /// Queue `text`, already framed as a guest's (`framing::block`), as a
    /// prompt run after the current turn.
    pub(crate) async fn prompt(&self, text: &str) -> anyhow::Result<()> {
        self.http
            .post(format!("{}/api/session/{}/prompt", self.url, self.session))
            .basic_auth(USER, Some(self.password.expose_secret()))
            .json(&json!({ "text": text, "delivery": "queue" }))
            .send()
            .await?
            .error_for_status()
            .context("opencode refused the prompt")?;
        Ok(())
    }
}

/// Whether the client that started `duet mcp` is opencode 1, from its
/// `clientInfo.version`: it has none of the server API above.
pub(crate) fn is_v1(version: Option<&str>) -> bool {
    let major = version
        .and_then(|version| version.trim_start_matches('v').split('.').next())
        .and_then(|major| major.parse::<u32>().ok());
    major.is_some_and(|major| major < 2)
}

/// Only a service on this machine gets the password.
fn is_loopback(url: &str) -> bool {
    let Some(rest) = url.strip_prefix("http://") else {
        return false;
    };
    let host = rest.split(['/', '?']).next().unwrap_or_default();
    let host = host.rsplit_once(':').map_or(host, |(host, _)| host);
    matches!(host, "127.0.0.1" | "localhost" | "[::1]")
}

/// The one running root session in `cwd`. The session that calls `share`
/// is mid-turn, so running: one that is not is never the caller, even when
/// it is the only one there. Several running are never guessed between
/// (the service does not say which one called): the share falls back to
/// the inbox.
fn pick_session(sessions: &Value, active: &Value, cwd: &str) -> Option<String> {
    let mut running = sessions
        .as_array()?
        .iter()
        .filter(|session| session["location"]["directory"] == cwd)
        .filter(|session| session["parentID"].is_null())
        .filter_map(|session| session["id"].as_str())
        .filter(|id| active.get(id).is_some());
    let one = running.next()?;
    running.next().is_none().then(|| one.to_owned())
}

/// opencode messages, newest first, as conversation text.
fn render(messages: &Value) -> Rendered {
    let mut conversation = Conversation::new("opencode");
    let Some(messages) = messages.as_array() else {
        return conversation.rendered();
    };
    for message in messages.iter().rev() {
        match message["type"].as_str() {
            Some("user") => {
                let text = message["text"].as_str().unwrap_or_default();
                conversation.push(Item::Person(text.into()));
                conversation.status = Some(Status::Working);
            },
            Some("assistant") => {
                assistant(message, &mut conversation);
                conversation.status = Some(Status::Working);
            },
            Some("idle") => conversation.status = Some(Status::Idle),
            // Reasoning, synthetic context, compactions, and new kinds.
            _ => {},
        }
    }
    conversation.rendered()
}

/// Charge what each assistant message spent to whoever started its turn.
/// Each poll reads the same messages again, and a message's usage grows
/// while it streams: both are charged once, by id. The turn's owner is
/// kept from the last poll: a long turn's prompt scrolls out of the
/// window, and its messages stay its guest's.
fn meter_messages(messages: &Value, meter: &mut Meter) {
    let Some(messages) = messages.as_array() else {
        return;
    };
    for message in messages.iter().rev() {
        let id = message["id"].as_str().unwrap_or_default();
        match message["type"].as_str() {
            Some("user") => meter.prompt_once(id, message["text"].as_str().unwrap_or_default()),
            Some("assistant") => {
                if let Some(spent) = usage(message) {
                    meter.spend(Some(id).filter(|id| !id.is_empty()), spent);
                }
            },
            _ => {},
        }
    }
}

/// What one assistant message spent: every input token, cached or not,
/// its output with reasoning, and its cost in dollars.
fn usage(message: &Value) -> Option<Spent> {
    let tokens = &message["tokens"];
    if !tokens.is_object() {
        return None;
    }
    let n = |value: &Value| value.as_u64().unwrap_or(0);
    Some(Spent {
        tokens: duet_protocol::usage::Tokens {
            input: n(&tokens["input"])
                .saturating_add(n(&tokens["cache"]["read"]))
                .saturating_add(n(&tokens["cache"]["write"])),
            output: n(&tokens["output"]).saturating_add(n(&tokens["reasoning"])),
        },
        cost_micros: message["cost"].as_f64().and_then(micros),
    })
}

fn assistant(message: &Value, conversation: &mut Conversation) {
    let Some(parts) = message["content"].as_array() else {
        return;
    };
    for part in parts {
        match part["type"].as_str() {
            Some("text") => {
                conversation.push(Item::Agent(
                    part["text"].as_str().unwrap_or_default().into(),
                ));
            },
            Some("tool") => {
                let state = &part["state"];
                let status = match state["status"].as_str() {
                    Some("completed") => ToolStatus::Done,
                    Some("error" | "failed") => ToolStatus::Failed,
                    Some("running") => ToolStatus::Running,
                    _ => ToolStatus::Pending,
                };
                conversation.push(Item::Tool {
                    id: None,
                    status,
                    title: tool_title(part["name"].as_str().unwrap_or("tool"), &state["input"]),
                });
            },
            _ => {},
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const FIXTURE: &str = include_str!("../transcript/fixtures/opencode.json");

    #[test]
    fn renders_an_opencode_session() -> serde_json::Result<()> {
        let page: Value = serde_json::from_str(FIXTURE)?;
        let text = render(&page["data"]).text;
        let expected = "### Person\nclean up the build\n\n\
            ### opencode\nChecking disk use first.\n\n\
            - [done] shell: df -h\n\
            - [failed] read: /repo/gone.txt\n\
            - [running] shell: cargo clean\n\
            ### opencode\nDone: 50 GB freed.\n\n\
            \n(agent is idle, waiting for a prompt)\n";
        assert_eq!(text, expected);
        assert!(!text.contains("private"));
        assert!(!text.contains("synthetic"));
        Ok(())
    }

    #[test]
    fn charges_a_guests_turn_with_its_cost_once_per_message() -> serde_json::Result<()> {
        use duet_protocol::{
            guest::Guest,
            usage::{Cap, Tokens},
        };

        use crate::usage::{Ledger, Measures};

        let ledger = Ledger::new(Cap::default());
        ledger.set_measures(Measures::TOKENS_AND_COST);
        let alex = Guest {
            id: "g1".into(),
            name: "Alex".into(),
            client: "codex".into(),
            role: duet_protocol::guest::Role::Guest,
        };
        ledger.delivered(
            Some(&alex),
            &Ledger::framed(&alex, "add a changelog entry"),
            crate::usage::Form::Framed,
        );
        let page: Value = serde_json::from_str(
            &include_str!("../transcript/fixtures/opencode_guest.json").replace(
                "@GUEST_PROMPT@",
                &Ledger::framed_json(&alex, "add a changelog entry"),
            ),
        )?;
        let mut meter = Meter::new(&ledger);
        // Every poll reads the same messages again.
        meter_messages(&page["data"], &mut meter);
        meter_messages(&page["data"], &mut meter);
        let usage = ledger.budget(Some(&alex)).1;
        assert_eq!(
            usage.tokens,
            Some(Tokens {
                input: 200 + 2_000 + 100 + 50 + 2_100,
                output: 20 + 10 + 30,
            })
        );
        assert_eq!(usage.cost_micros, Some(5_000));
        Ok(())
    }

    #[test]
    fn a_long_guest_turn_stays_charged_after_its_prompt_scrolls_out() {
        use duet_protocol::{guest::Guest, usage::Cap};

        use crate::usage::{Form, Ledger, Measures};

        let ledger = Ledger::new(Cap::default());
        ledger.set_measures(Measures::TOKENS_AND_COST);
        let alex = Guest {
            id: "g1".into(),
            name: "Alex".into(),
            client: "codex".into(),
            role: duet_protocol::guest::Role::Guest,
        };
        ledger.delivered(
            Some(&alex),
            &Ledger::framed(&alex, "refactor"),
            Form::Framed,
        );
        let assistant = |id: &str, input: u64| json!({ "id": id, "type": "assistant", "cost": 0.001, "tokens": { "input": input, "output": 1 } });
        let mut meter = Meter::new(&ledger);
        let first = json!([
            assistant("m1", 100),
            { "id": "u1", "type": "user", "text": Ledger::framed(&alex, "refactor") },
        ]);
        meter_messages(&first, &mut meter);
        // Later polls: the window holds only this turn's messages.
        let later = json!([assistant("m2", 200), assistant("m1", 100)]);
        meter_messages(&later, &mut meter);
        let usage = ledger.budget(Some(&alex)).1;
        assert_eq!(usage.tokens.map(|t| t.total()), Some(302));
        assert_eq!(usage.cost_micros, Some(2_000));
    }

    #[test]
    fn picks_the_running_session_of_this_directory() -> serde_json::Result<()> {
        let sessions: Value = serde_json::from_str(
            r#"[
                {"id":"ses_old","location":{"directory":"/repo"},"time":{"updated":5}},
                {"id":"ses_new","location":{"directory":"/repo"},"time":{"updated":9}},
                {"id":"ses_run","location":{"directory":"/repo"},"time":{"updated":1}},
                {"id":"ses_sub","parentID":"ses_run","location":{"directory":"/repo"},"time":{"updated":99}},
                {"id":"ses_far","location":{"directory":"/elsewhere"},"time":{"updated":50}}
            ]"#,
        )?;
        let active: Value = serde_json::from_str(r#"{"ses_run":{"type":"running"}}"#)?;
        assert_eq!(
            pick_session(&sessions, &active, "/repo").as_deref(),
            Some("ses_run")
        );
        assert_eq!(pick_session(&sessions, &json!({}), "/nowhere"), None);
        Ok(())
    }

    /// A session that is not running did not call `share`, even when it is
    /// the only one of the directory: the caller may be listed under
    /// another directory string, or the running list be out of reach.
    #[test]
    fn a_session_not_running_is_never_taken() -> serde_json::Result<()> {
        let sessions: Value = serde_json::from_str(
            r#"[
                {"id":"ses_idle","location":{"directory":"/repo"},"time":{"updated":9}},
                {"id":"ses_far","location":{"directory":"/elsewhere"},"time":{"updated":5}}
            ]"#,
        )?;
        for active in [
            json!({}),
            json!({"ses_far":{"type":"running"}}),
            json!(null),
        ] {
            assert_eq!(pick_session(&sessions, &active, "/repo"), None, "{active}");
        }
        Ok(())
    }

    /// Two sessions of one directory running at once: the service does not
    /// say which one called, so neither is shared, in either order.
    #[test]
    fn two_running_sessions_of_a_directory_are_not_guessed_between() -> serde_json::Result<()> {
        let active: Value = serde_json::from_str(
            r#"{"ses_caller":{"type":"running"},"ses_other":{"type":"busy"}}"#,
        )?;
        for listed in [
            r#"[{"id":"ses_other","location":{"directory":"/repo"},"time":{"updated":9}},
                {"id":"ses_caller","location":{"directory":"/repo"},"time":{"updated":1}}]"#,
            r#"[{"id":"ses_caller","location":{"directory":"/repo"},"time":{"updated":1}},
                {"id":"ses_other","location":{"directory":"/repo"},"time":{"updated":9}}]"#,
        ] {
            let sessions: Value = serde_json::from_str(listed)?;
            assert_eq!(pick_session(&sessions, &active, "/repo"), None, "{listed}");
        }
        Ok(())
    }

    #[test]
    fn tells_opencode_1_from_2() {
        assert!(is_v1(Some("1.14.3")));
        assert!(is_v1(Some("0.15.0")));
        assert!(!is_v1(Some("2.2.5")));
        assert!(!is_v1(Some("v2.4.2")));
        // Unknown versions are tried as opencode 2, which falls back to the
        // inbox when its server is not found.
        assert!(!is_v1(None));
        assert!(!is_v1(Some("dev")));
    }

    #[test]
    fn sends_the_password_only_to_this_machine() {
        assert!(is_loopback("http://127.0.0.1:49374"));
        assert!(is_loopback("http://localhost:1/x"));
        assert!(!is_loopback("http://127.0.0.1.evil.example:80"));
        assert!(!is_loopback("https://example.com"));
    }
}

#[cfg(test)]
mod live {
    use super::*;

    /// Reads (never writes) the session of `DUET_OPENCODE_DIR` from the
    /// opencode service running on this machine.
    #[tokio::test]
    #[ignore = "needs a running opencode service"]
    async fn reads_a_live_session() -> anyhow::Result<()> {
        let dir = std::env::var("DUET_OPENCODE_DIR")?;
        let connected = Opencode::connect(&dir, Meter::none()).await?;
        let text = connected.conversation.borrow().text.clone();
        println!("{text}");
        assert!(text.contains("(agent is"));
        Ok(())
    }

    /// Charges the live session of `DUET_OPENCODE_DIR`, its oldest prompt
    /// shown taken as a guest's.
    #[tokio::test]
    #[ignore = "needs a running opencode service"]
    async fn meters_a_live_session() -> anyhow::Result<()> {
        use duet_protocol::{guest::Guest, usage::Cap};

        use crate::usage::{Ledger, Measures};

        let dir = std::env::var("DUET_OPENCODE_DIR")?;
        let connected = Opencode::connect(&dir, Meter::none()).await?;
        let messages = connected.session.messages().await?;
        let first = messages
            .as_array()
            .and_then(|all| all.iter().rev().find(|m| m["type"] == "user"))
            .and_then(|m| m["text"].as_str())
            .ok_or_else(|| anyhow::anyhow!("no prompt"))?;
        let ledger = Ledger::new(Cap::default());
        ledger.set_measures(Measures::TOKENS_AND_COST);
        let guest = Guest {
            id: "g1".into(),
            name: "live".into(),
            client: "test".into(),
            role: duet_protocol::guest::Role::Guest,
        };
        ledger.delivered(Some(&guest), first, crate::usage::Form::Typed);
        let mut meter = Meter::new(&ledger);
        meter_messages(&messages, &mut meter);
        let usage = ledger.budget(Some(&guest)).1;
        println!("{}", usage.describe());
        assert!(usage.tokens.is_some_and(|tokens| tokens.total() > 0));
        Ok(())
    }
}
