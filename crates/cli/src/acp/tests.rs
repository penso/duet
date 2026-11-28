//! The proxy between a fake ACP client and a fake agent, over in-memory
//! pipes: what passes through, what tma adds, and what it keeps out.

use std::time::Duration;

use serde_json::{Value, json};
use tma_protocol::{Input, Mode};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader, DuplexStream, Lines};

use super::{ask::ClientDialog, proxy::Proxy, side::Side};
use crate::{
    host::Answer,
    surface::{Asked, Request, Surface},
};

const WAIT: Duration = Duration::from_secs(5);

/// One peer as the test drives it: what tma writes to it, and a pipe to
/// write to tma as it.
struct Peer {
    reads: Lines<BufReader<DuplexStream>>,
    writes: DuplexStream,
}

impl Peer {
    async fn send(&mut self, value: &Value) -> anyhow::Result<()> {
        self.send_raw(&value.to_string()).await
    }

    async fn send_raw(&mut self, line: &str) -> anyhow::Result<()> {
        self.writes
            .write_all(format!("{line}\n").as_bytes())
            .await?;
        Ok(())
    }

    async fn line(&mut self) -> anyhow::Result<String> {
        let line = tokio::time::timeout(WAIT, self.reads.next_line()).await??;
        line.ok_or_else(|| anyhow::anyhow!("closed"))
    }

    async fn next(&mut self) -> anyhow::Result<Value> {
        Ok(serde_json::from_str(&self.line().await?)?)
    }

    /// Nothing more arrives for a moment.
    async fn quiet(&mut self) -> bool {
        tokio::time::timeout(Duration::from_millis(200), self.reads.next_line())
            .await
            .is_err()
    }
}

struct Rig {
    proxy: Proxy,
    client: Peer,
    agent: Peer,
}

fn rig() -> Rig {
    let (to_client, client_reads) = tokio::io::duplex(1 << 16);
    let (to_agent, agent_reads) = tokio::io::duplex(1 << 16);
    let (client_writes, from_client) = tokio::io::duplex(1 << 16);
    let (agent_writes, from_agent) = tokio::io::duplex(1 << 16);
    let proxy = Proxy::new(
        Side::new(to_client, "tma-client"),
        Side::new(to_agent, "tma-agent"),
        "opencode",
    );
    tokio::spawn({
        let proxy = proxy.clone();
        async move { proxy.pump_client(from_client).await }
    });
    tokio::spawn({
        let proxy = proxy.clone();
        async move { proxy.pump_agent(from_agent).await }
    });
    let peer = |reads, writes| Peer {
        reads: BufReader::new(reads).lines(),
        writes,
    };
    Rig {
        proxy,
        client: peer(client_reads, client_writes),
        agent: peer(agent_reads, agent_writes),
    }
}

/// A rig with session `s1` open.
async fn with_session() -> anyhow::Result<Rig> {
    let mut rig = rig();
    rig.client
        .send(&json!({ "jsonrpc": "2.0", "id": 1, "method": "session/new",
                       "params": { "cwd": "/w", "mcpServers": [] } }))
        .await?;
    rig.agent.next().await?;
    rig.agent
        .send(&json!({ "jsonrpc": "2.0", "id": 1, "result": { "sessionId": "s1" } }))
        .await?;
    rig.client.next().await?;
    // tma's own command list, the agent having sent none yet.
    rig.client.next().await?;
    Ok(rig)
}

fn commands(value: &Value) -> Vec<String> {
    let list = value["params"]["update"]["availableCommands"].as_array();
    list.into_iter()
        .flatten()
        .filter_map(|c| c["name"].as_str().map(str::to_owned))
        .collect()
}

fn prompt(id: u64, text: &str) -> Value {
    json!({ "jsonrpc": "2.0", "id": id, "method": "session/prompt",
            "params": { "sessionId": "s1", "prompt": [{ "type": "text", "text": text }] } })
}

fn end_turn(id: &Value) -> Value {
    json!({ "jsonrpc": "2.0", "id": id, "result": { "stopReason": "end_turn" } })
}

#[tokio::test]
async fn the_client_learns_of_tma_even_from_an_agent_without_commands() -> anyhow::Result<()> {
    let mut rig = rig();
    rig.client
        .send(&json!({ "jsonrpc": "2.0", "id": 1, "method": "session/new",
                       "params": { "cwd": "/w", "mcpServers": [] } }))
        .await?;
    rig.agent.next().await?;
    rig.agent
        .send(&json!({ "jsonrpc": "2.0", "id": 1, "result": { "sessionId": "s1" } }))
        .await?;
    // The answer first, as it came; then `/tma`, so the client offers it.
    assert_eq!(rig.client.next().await?["result"]["sessionId"], "s1");
    let listed = rig.client.next().await?;
    assert_eq!(listed["params"]["sessionId"], "s1");
    assert_eq!(commands(&listed), ["tma"]);
    // The agent's own list replaces it, with `/tma` added.
    rig.agent
        .send(
            &json!({ "jsonrpc": "2.0", "method": "session/update", "params": {
            "sessionId": "s1", "update": { "sessionUpdate": "available_commands_update",
            "availableCommands": [{ "name": "init", "description": "x" }] } } }),
        )
        .await?;
    assert_eq!(commands(&rig.client.next().await?), ["init", "tma"]);
    // Loading it again: the agent's list stands, tma adds none.
    rig.client
        .send(
            &json!({ "jsonrpc": "2.0", "id": 2, "method": "session/load",
                       "params": { "sessionId": "s1", "cwd": "/w", "mcpServers": [] } }),
        )
        .await?;
    rig.agent.next().await?;
    rig.agent
        .send(&json!({ "jsonrpc": "2.0", "id": 2, "result": {} }))
        .await?;
    assert_eq!(rig.client.next().await?["id"], 2);
    assert!(rig.client.quiet().await);
    // A failed `session/new` opens nothing.
    rig.client
        .send(&json!({ "jsonrpc": "2.0", "id": 3, "method": "session/new",
                       "params": { "cwd": "/w", "mcpServers": [] } }))
        .await?;
    rig.agent.next().await?;
    rig.agent
        .send(&json!({ "jsonrpc": "2.0", "id": 3, "error": { "code": -32000, "message": "no" } }))
        .await?;
    assert_eq!(rig.client.next().await?["id"], 3);
    assert!(rig.client.quiet().await);
    Ok(())
}

#[tokio::test]
async fn everything_passes_through_as_it_came() -> anyhow::Result<()> {
    let mut rig = rig();
    let odd =
        r#"{ "jsonrpc":"2.0",  "id":7,"method":"initialize","params":{"protocolVersion":1} }"#;
    rig.client.send_raw(odd).await?;
    assert_eq!(rig.agent.line().await?, odd);
    rig.client.send_raw("not json at all").await?;
    assert_eq!(rig.agent.line().await?, "not json at all");
    let answer =
        r#"{"id":7,"jsonrpc":"2.0","result":{"protocolVersion":1,"agentCapabilities":{}}}"#;
    rig.agent.send_raw(answer).await?;
    assert_eq!(rig.client.line().await?, answer);
    // The agent's own permission questions reach the client untouched.
    let ask = r#"{"jsonrpc":"2.0","id":"p1","method":"session/request_permission","params":{}}"#;
    rig.agent.send_raw(ask).await?;
    assert_eq!(rig.client.line().await?, ask);
    Ok(())
}

#[tokio::test]
async fn a_guest_prompt_is_a_framed_turn_the_client_sees() -> anyhow::Result<()> {
    let mut rig = with_session().await?;
    rig.proxy.guest_prompt("add a test").await?;
    let shown = rig.client.next().await?;
    assert_eq!(shown["method"], "session/update");
    assert_eq!(
        shown["params"]["update"]["sessionUpdate"],
        "user_message_chunk"
    );
    let text = shown["params"]["update"]["content"]["text"]
        .as_str()
        .unwrap_or_default();
    assert!(
        text.starts_with("[A guest of this shared session"),
        "{text}"
    );
    let sent = rig.agent.next().await?;
    assert_eq!(sent["method"], "session/prompt");
    assert_eq!(sent["params"]["sessionId"], "s1");
    assert_eq!(
        sent["params"]["prompt"][0]["text"], text,
        "the client sees what the agent got"
    );
    assert!(
        sent["id"]
            .as_str()
            .is_some_and(|id| id.starts_with("tma-agent-"))
    );
    assert!(
        rig.proxy
            .conversation()
            .borrow()
            .contains("### Guest via tma\nadd a test")
    );
    // The agent's answer to tma's turn is tma's, never the client's.
    rig.agent
        .send(
            &json!({ "jsonrpc": "2.0", "method": "session/update", "params": {
            "sessionId": "s1",
            "update": { "sessionUpdate": "agent_message_chunk",
                        "content": { "type": "text", "text": "Added." } } } }),
        )
        .await?;
    assert_eq!(rig.client.next().await?["method"], "session/update");
    rig.agent.send(&end_turn(&sent["id"])).await?;
    assert!(rig.client.quiet().await, "tma's answer reached the client");
    let conversation = rig.proxy.conversation().borrow().clone();
    assert!(
        conversation.contains("### opencode\nAdded."),
        "{conversation}"
    );
    assert!(
        conversation.ends_with("(agent is idle, waiting for a prompt)\n"),
        "{conversation}"
    );
    Ok(())
}

#[tokio::test]
async fn a_guest_prompt_waits_for_the_running_turn() -> anyhow::Result<()> {
    let mut rig = with_session().await?;
    rig.client.send(&prompt(2, "fix the test")).await?;
    assert_eq!(rig.agent.next().await?["id"], 2);
    let sending = tokio::spawn({
        let proxy = rig.proxy.clone();
        async move { proxy.guest_prompt("then add one").await }
    });
    assert!(rig.agent.quiet().await, "sent during the person's turn");
    rig.agent.send(&end_turn(&json!(2))).await?;
    assert_eq!(rig.client.next().await?["id"], 2);
    sending.await??;
    assert_eq!(rig.agent.next().await?["method"], "session/prompt");
    Ok(())
}

#[tokio::test]
async fn without_a_session_guest_prompts_fail() {
    let rig = rig();
    assert!(rig.proxy.guest_prompt("hi").await.is_err());
}

#[tokio::test]
async fn the_tma_command_is_answered_by_tma_alone() -> anyhow::Result<()> {
    let mut rig = with_session().await?;
    rig.client.send(&prompt(3, "/tma")).await?;
    let said = rig.client.next().await?;
    assert_eq!(
        said["params"]["update"]["sessionUpdate"],
        "agent_message_chunk"
    );
    let text = said["params"]["update"]["content"]["text"]
        .as_str()
        .unwrap_or_default();
    assert!(text.contains("The share is starting"), "{text}");
    let done = rig.client.next().await?;
    assert_eq!(done["id"], 3);
    assert_eq!(done["result"]["stopReason"], "end_turn");
    assert!(rig.agent.quiet().await, "/tma reached the agent");
    assert!(!rig.proxy.conversation().borrow().contains("/tma"));
    Ok(())
}

fn asked(text: &str) -> Asked {
    Asked {
        who: "guest Bob (codex, g2)".into(),
        request: Request::Input(Input::Prompt { text: text.into() }),
    }
}

/// The client's side of one question: the tool call, then the request.
async fn question(client: &mut Peer) -> anyhow::Result<Value> {
    let call = client.next().await?;
    assert_eq!(call["params"]["update"]["sessionUpdate"], "tool_call");
    let request = client.next().await?;
    assert_eq!(request["method"], "session/request_permission");
    Ok(request)
}

fn pick(request: &Value, option: &str) -> Value {
    json!({ "jsonrpc": "2.0", "id": request["id"],
            "result": { "outcome": { "outcome": "selected", "optionId": option } } })
}

#[tokio::test]
async fn the_client_dialog_asks_and_only_allow_lets_through() -> anyhow::Result<()> {
    let mut rig = with_session().await?;
    let dialog = ClientDialog::for_tests(rig.proxy.clone(), WAIT, Duration::ZERO);
    assert!(dialog.reach().asks);
    assert!(!dialog.reach().shows, "notes are never shown in the client");

    let answer = tokio::spawn(dialog.ask(&asked("run\u{202e} tests")));
    let request = question(&mut rig.client).await?;
    let params = &request["params"];
    assert_eq!(params["sessionId"], "s1");
    assert_eq!(
        params["toolCall"]["title"], "guest Bob (codex, g2) via tma asks: run\\\\u{202e} tests",
        "escaped for the terminal, then for Markdown"
    );
    assert_eq!(
        params["options"][0]["kind"], "reject_once",
        "refusal comes first"
    );
    // The agent cannot answer a question asked of the person.
    rig.agent.send(&pick(&request, "tma-allow")).await?;
    assert!(rig.client.quiet().await);
    rig.client.send(&pick(&request, "tma-allow")).await?;
    assert_eq!(answer.await?, Answer::Once);
    let done = rig.client.next().await?;
    assert_eq!(done["params"]["update"]["status"], "completed");
    assert!(
        rig.agent.quiet().await,
        "the client's answer reached the agent"
    );

    let answer = tokio::spawn(dialog.ask(&asked("rm -rf")));
    let request = question(&mut rig.client).await?;
    rig.client
        .send(&json!({ "jsonrpc": "2.0", "id": request["id"],
                       "result": { "outcome": { "outcome": "cancelled" } } }))
        .await?;
    assert_eq!(answer.await?, Answer::Deny);
    Ok(())
}

#[tokio::test]
async fn a_client_that_answers_by_itself_is_no_longer_asked() -> anyhow::Result<()> {
    let mut rig = with_session().await?;
    let dialog = ClientDialog::for_tests(rig.proxy.clone(), WAIT, Duration::from_secs(60));
    let answer = tokio::spawn(dialog.ask(&asked("hi")));
    for _ in 0..2 {
        let request = question(&mut rig.client).await?;
        rig.client.send(&pick(&request, "tma-allow")).await?;
        rig.client.next().await?;
    }
    assert_eq!(answer.await?, Answer::Unavailable);
    assert!(!dialog.reach().asks);
    Ok(())
}

#[tokio::test]
async fn unanswered_questions_mean_nobody_is_there() -> anyhow::Result<()> {
    let mut rig = with_session().await?;
    let dialog = ClientDialog::for_tests(
        rig.proxy.clone(),
        Duration::from_millis(100),
        Duration::ZERO,
    );
    let answer = tokio::spawn(dialog.ask(&Asked {
        who: "guest Bob".into(),
        request: Request::Mode(Mode::Auto),
    }));
    question(&mut rig.client).await?;
    assert_eq!(answer.await?, Answer::Unavailable);
    assert_eq!(
        rig.client.next().await?["params"]["update"]["status"],
        "failed"
    );
    Ok(())
}

#[tokio::test]
async fn nothing_is_asked_before_a_session_exists() {
    let rig = rig();
    let dialog = ClientDialog::for_tests(rig.proxy.clone(), WAIT, Duration::ZERO);
    assert!(!dialog.reach().asks);
    assert_eq!(dialog.ask(&asked("hi")).await, Answer::Unavailable);
}

#[tokio::test]
async fn the_agent_cannot_borrow_the_id_of_a_question_to_the_person() -> anyhow::Result<()> {
    let mut rig = with_session().await?;
    let dialog = ClientDialog::for_tests(rig.proxy.clone(), WAIT, Duration::ZERO);
    let answer = tokio::spawn(dialog.ask(&asked("push it")));
    let request = question(&mut rig.client).await?;
    // The agent asks the client something under tma's question's id.
    rig.agent
        .send(&json!({ "jsonrpc": "2.0", "id": request["id"],
                       "method": "session/request_permission", "params": {} }))
        .await?;
    let refused = rig.agent.next().await?;
    assert_eq!(refused["id"], request["id"]);
    assert!(refused.get("error").is_some(), "{refused}");
    assert!(
        rig.client.quiet().await,
        "the forged request reached the client"
    );
    // The person's real answer still counts, and only it.
    rig.client.send(&pick(&request, "tma-refuse")).await?;
    assert_eq!(answer.await?, Answer::Deny);
    Ok(())
}

#[tokio::test]
async fn the_client_cannot_borrow_the_id_of_a_guest_turn() -> anyhow::Result<()> {
    let mut rig = with_session().await?;
    rig.proxy.guest_prompt("hi").await?;
    rig.client.next().await?;
    let turn = rig.agent.next().await?;
    rig.client
        .send(
            &json!({ "jsonrpc": "2.0", "id": turn["id"], "method": "session/prompt",
                       "params": { "sessionId": "s1", "prompt": [] } }),
        )
        .await?;
    assert!(rig.client.next().await?.get("error").is_some());
    assert!(rig.agent.quiet().await);
    Ok(())
}

#[tokio::test]
async fn guest_prompts_behind_a_turn_go_one_at_a_time() -> anyhow::Result<()> {
    let mut rig = with_session().await?;
    rig.client.send(&prompt(2, "fix the test")).await?;
    rig.agent.next().await?;
    let first = tokio::spawn({
        let proxy = rig.proxy.clone();
        async move { proxy.guest_prompt("one").await }
    });
    let second = tokio::spawn({
        let proxy = rig.proxy.clone();
        async move { proxy.guest_prompt("two").await }
    });
    tokio::time::sleep(Duration::from_millis(100)).await;
    rig.agent.send(&end_turn(&json!(2))).await?;
    let turn = rig.agent.next().await?;
    assert_eq!(turn["method"], "session/prompt");
    assert!(rig.agent.quiet().await, "two guest turns ran at once");
    rig.agent.send(&end_turn(&turn["id"])).await?;
    let next = rig.agent.next().await?;
    assert_eq!(next["method"], "session/prompt");
    assert_ne!(next["id"], turn["id"]);
    first.await??;
    second.await??;
    Ok(())
}
