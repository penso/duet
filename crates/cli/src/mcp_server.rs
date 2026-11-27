//! `tma mcp`: a stdio MCP server that lets the agent running it share its
//! own session, from the tmux or Herdr pane it already runs in.

use std::time::Duration;

use serde::Deserialize;
use serde_json::{Value, json};
use tma_protocol::Mode;
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
    sync::mpsc,
    task::JoinHandle,
};

use crate::{
    approve,
    host::{self, Event, Supervisor},
    invite,
    pane::Pane,
    sink::Sink,
};

const SCREEN_POLL: Duration = Duration::from_millis(500);
const SIZE_POLL_EVERY: u32 = 4;
const MAX_TTL_MINUTES: u64 = 24 * 60;

struct Active {
    label: String,
    mode: Mode,
    ttl: Duration,
    link: String,
    events: mpsc::Sender<Event>,
    task: JoinHandle<anyhow::Result<()>>,
}

#[derive(Deserialize)]
struct Request {
    id: Option<Value>,
    method: String,
    #[serde(default)]
    params: Value,
}

#[derive(Deserialize, Default)]
#[serde(deny_unknown_fields)]
struct CreateArgs {
    mode: Option<Mode>,
    ttl_minutes: Option<u64>,
}

pub(crate) async fn run(relay: String) -> anyhow::Result<()> {
    let mut lines = BufReader::new(tokio::io::stdin()).lines();
    let mut stdout = tokio::io::stdout();
    let mut active: Option<Active> = None;
    while let Some(line) = lines.next_line().await? {
        let Ok(request) = serde_json::from_str::<Request>(&line) else {
            continue;
        };
        let Some(id) = request.id else { continue };
        let result = match request.method.as_str() {
            "initialize" => Ok(initialize(&request.params)),
            "ping" => Ok(json!({})),
            "tools/list" => Ok(json!({ "tools": tools() })),
            "tools/call" => Ok(call(&relay, &mut active, request.params).await),
            other => Err(format!("unknown method `{other}`")),
        };
        let reply = match result {
            Ok(result) => json!({ "jsonrpc": "2.0", "id": id, "result": result }),
            Err(message) => {
                json!({ "jsonrpc": "2.0", "id": id, "error": { "code": -32601, "message": message } })
            },
        };
        let mut out = serde_json::to_string(&reply)?;
        out.push('\n');
        stdout.write_all(out.as_bytes()).await?;
        stdout.flush().await?;
    }
    if let Some(active) = active {
        let _ = active.events.send(Event::Stop).await;
    }
    Ok(())
}

fn initialize(params: &Value) -> Value {
    let version = params
        .get("protocolVersion")
        .and_then(Value::as_str)
        .unwrap_or(tma_relay::PROTOCOL_VERSION);
    json!({
        "protocolVersion": version,
        "capabilities": { "tools": {} },
        "serverInfo": { "name": "tma", "version": env!("CARGO_PKG_VERSION") },
        "instructions": "tma shares this live session with other people or agents. When the user asks to \
            share, pair, or show this session to someone, call share_create and give the user the paste \
            block it returns. Default to read-only unless the user asks for more.",
    })
}

fn tools() -> Value {
    let no_args = json!({ "type": "object", "properties": {}, "additionalProperties": false });
    json!([
        {
            "name": "share_create",
            "description": "Share this live session (its terminal pane) through a tma relay. Returns a link and a block to paste in Slack or into another agent. Guests are supervised: a human approves their input in a tma approve pane.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "mode": {
                        "type": "string",
                        "enum": ["read-only", "ask", "auto", "bypass"],
                        "description": "What guests may do. read-only (default) watches; ask approves every input; auto lets plain prompts through.",
                    },
                    "ttl_minutes": { "type": "integer", "minimum": 1, "maximum": MAX_TTL_MINUTES, "description": "Link lifetime, default 30." },
                },
                "additionalProperties": false,
            },
        },
        {
            "name": "share_status",
            "description": "Whether this session is shared, with its link and mode.",
            "inputSchema": no_args,
            "annotations": { "readOnlyHint": true },
        },
        {
            "name": "share_revoke",
            "description": "Stop sharing this session now. The link stops working.",
            "inputSchema": no_args,
            "annotations": { "destructiveHint": false, "idempotentHint": true },
        },
    ])
}

async fn call(relay: &str, active: &mut Option<Active>, params: Value) -> Value {
    if active
        .as_ref()
        .is_some_and(|share| share.task.is_finished())
    {
        *active = None;
    }
    let name = params["name"].as_str().unwrap_or_default();
    match name {
        "share_create" => {
            if let Some(share) = active.as_ref() {
                return ok(format!(
                    "Already shared.\n{}",
                    invite::banner(&share.label, share.mode, share.ttl, &share.link)
                ));
            }
            let arguments = params
                .get("arguments")
                .cloned()
                .unwrap_or_else(|| json!({}));
            let args: CreateArgs = match serde_json::from_value(arguments) {
                Ok(args) => args,
                Err(error) => return error_result(format!("bad arguments: {error}")),
            };
            match create(relay, args).await {
                Ok(share) => {
                    let text = format!(
                        "{}\nGive the user this block to send. A `tma approve` pane opened below this one \
                         for approvals; guests cannot type while nobody is watching it.",
                        invite::banner(&share.label, share.mode, share.ttl, &share.link)
                    );
                    *active = Some(share);
                    ok(text)
                },
                Err(error) => error_result(format!("{error:#}")),
            }
        },
        "share_status" => ok(match active.as_ref() {
            Some(share) => format!(
                "Shared as {} ({}) at {}",
                share.label, share.mode, share.link
            ),
            None => "Not shared.".into(),
        }),
        "share_revoke" => match active.take() {
            Some(share) => {
                let _ = share.events.send(Event::Stop).await;
                ok("Sharing stopped; the link no longer works.".into())
            },
            None => ok("Not shared.".into()),
        },
        other => error_result(format!("unknown tool `{other}`")),
    }
}

async fn create(relay: &str, args: CreateArgs) -> anyhow::Result<Active> {
    let mode = args.mode.unwrap_or(Mode::ReadOnly);
    let ttl = Duration::from_secs(args.ttl_minutes.unwrap_or(30).clamp(1, MAX_TTL_MINUTES) * 60);
    let found = Pane::current().await?;
    let pane = found.pane;
    let label = found.label.unwrap_or_else(|| "agent".into());
    let size = pane.size().await?;
    let link = host::open(relay, mode, ttl, size, &label).await?;
    let join_link = link.join_link.clone();

    let (events_tx, events_rx) = mpsc::channel(256);
    let (questions_tx, questions_rx) = mpsc::channel(16);
    let (notes_tx, notes_rx) = mpsc::channel(16);
    let socket = approve::private_socket_path()?;
    tokio::spawn(approve::serve(
        socket.clone(),
        join_link.clone(),
        questions_rx,
        notes_rx,
        events_tx.clone(),
    ));
    let exe = std::env::current_exe()?.to_string_lossy().into_owned();
    let approver = [
        exe,
        "approve".into(),
        "--socket".into(),
        socket.to_string_lossy().into_owned(),
    ];
    pane.split_below(&approver).await?;

    tokio::spawn(poll_screen(pane.clone(), size, events_tx.clone()));
    let supervisor = Supervisor {
        questions: questions_tx,
        notes: notes_tx,
    };
    let task = tokio::spawn(link.run(events_rx, events_tx.clone(), Sink::Pane(pane), supervisor));
    Ok(Active {
        label,
        mode,
        ttl,
        link: join_link,
        events: events_tx,
        task,
    })
}

/// Mirror the pane to the relay as full redraws whenever it changes.
async fn poll_screen(
    pane: Pane,
    mut size: tma_protocol::wire::TermSize,
    events: mpsc::Sender<Event>,
) {
    let mut last = Vec::new();
    let mut ticks = 0_u32;
    let mut interval = tokio::time::interval(SCREEN_POLL);
    loop {
        interval.tick().await;
        ticks = ticks.wrapping_add(1);
        if ticks.is_multiple_of(SIZE_POLL_EVERY)
            && let Ok(now) = pane.size().await
            && now != size
        {
            size = now;
            if events.send(Event::Resize(now)).await.is_err() {
                return;
            }
        }
        let Ok(screen) = pane.screen().await else {
            continue;
        };
        if screen != last {
            last.clone_from(&screen);
            if events.send(Event::Output(screen)).await.is_err() {
                return;
            }
        }
    }
}

fn ok(text: String) -> Value {
    json!({ "content": [{ "type": "text", "text": text }], "isError": false })
}

fn error_result(text: String) -> Value {
    json!({ "content": [{ "type": "text", "text": text }], "isError": true })
}
