//! Over the HTTP relay, a reply to the host (a room echo, a guest list)
//! never overtakes a guest's room post the relay took before it. Each test
//! races the two many times: a large output frame keeps the relay busy
//! while a guest posts and the host's next message waits in the socket.

use duet_protocol::{
    Mode,
    wire::{HostMessage, MCP_SUFFIX, RelayMessage, TermSize},
};
use futures_util::{SinkExt, StreamExt};
use serde_json::{Value, json};
use tokio::net::TcpListener;
use tokio_tungstenite::tungstenite::Message;

type Error = Box<dyn std::error::Error + Send + Sync>;
type Host =
    tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>;

async fn open() -> Result<(Host, String), Error> {
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let addr = listener.local_addr()?;
    let mut config = duet_relay::Config::default();
    // Not throttled, so the relay reads the host's next frames at once.
    config.limits.host_bytes_per_sec = 1 << 40;
    tokio::spawn(duet_relay::serve(listener, config));
    let (mut host, _) = tokio_tungstenite::connect_async(format!("ws://{addr}/host")).await?;
    let open = HostMessage::Open {
        mode: Mode::ReadOnly,
        ttl_secs: 60,
        size: TermSize { cols: 40, rows: 5 },
        label: "claude".into(),
        view: Default::default(),
        admit: None,
        host_page: false,
        reviewers: false,
        recorded: false,
    };
    send(&mut host, &open).await?;
    let Some(Ok(Message::Text(reply))) = host.next().await else {
        return Err("no reply".into());
    };
    let RelayMessage::Opened { join_path, .. } = serde_json::from_str(&reply)? else {
        return Err(format!("unexpected {reply}").into());
    };
    Ok((host, format!("http://{addr}{join_path}{MCP_SUFFIX}")))
}

async fn send(host: &mut Host, message: &HostMessage) -> Result<(), Error> {
    host.send(Message::Text(serde_json::to_string(message)?.into()))
        .await?;
    Ok(())
}

/// Everything until the next guest list answer.
async fn until_guests(host: &mut Host) -> Result<Vec<RelayMessage>, Error> {
    let mut got = Vec::new();
    loop {
        let text = match host.next().await {
            Some(Ok(Message::Text(text))) => text,
            Some(Ok(_)) => continue,
            other => return Err(format!("host got {other:?}").into()),
        };
        match serde_json::from_str(&text)? {
            RelayMessage::Guests { .. } => return Ok(got),
            other => got.push(other),
        }
    }
}

async fn join(url: &str) -> Result<(reqwest::Client, String), Error> {
    let client = reqwest::Client::new();
    let body = json!({ "jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {
        "protocolVersion": "2025-06-18", "clientInfo": { "name": "x", "version": "1" } }});
    let init = client.post(url).json(&body).send().await?;
    let token = init
        .headers()
        .get("mcp-session-id")
        .and_then(|v| v.to_str().ok())
        .ok_or("no token")?
        .to_owned();
    Ok((client, token))
}

async fn call(
    client: &reqwest::Client,
    url: &str,
    token: &str,
    name: &str,
    arguments: Value,
) -> Result<(String, bool), Error> {
    let body = json!({ "jsonrpc": "2.0", "id": 2, "method": "tools/call",
        "params": { "name": name, "arguments": arguments } });
    let reply: Value = client
        .post(url)
        .header("mcp-session-id", token)
        .json(&body)
        .send()
        .await?
        .json()
        .await?;
    let result = &reply["result"];
    Ok((
        result["content"][0]["text"]
            .as_str()
            .unwrap_or_default()
            .to_owned(),
        result["isError"] == true,
    ))
}

fn rooms(got: &[RelayMessage]) -> Vec<(u64, String)> {
    got.iter()
        .filter_map(|m| match m {
            RelayMessage::Room { message } => Some((message.id, message.text.clone())),
            _ => None,
        })
        .collect()
}

/// Were the host's own post echoed before a guest post the relay took
/// earlier (lower id), the host's `Room::receive` would drop the guest post
/// as out of order while every guest reads it.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_host_echo_never_overtakes_a_guest_post_taken_before_it() -> Result<(), Error> {
    let (mut hits, mut trials) = (Vec::new(), 0);
    for trial in 0..40 {
        let (mut host, url) = open().await?;
        let (client, token) = join(&url).await?;
        send(&mut host, &HostMessage::ListGuests).await?;
        until_guests(&mut host).await?;
        // Keep the relay busy with output while the guest posts and the
        // host's RoomPost waits in the socket.
        host.send(Message::Binary(vec![b'x'; 1_000_000].into()))
            .await?;
        let (c, u, t) = (client.clone(), url.clone(), token.clone());
        let post = tokio::spawn(async move {
            call(&c, &u, &t, "room_post", json!({ "text": "guest says" })).await
        });
        send(
            &mut host,
            &HostMessage::RoomPost {
                text: "host says".into(),
            },
        )
        .await?;
        let (_, failed) = post.await??;
        send(&mut host, &HostMessage::ListGuests).await?;
        let order = rooms(&until_guests(&mut host).await?);
        if failed || order.len() != 2 {
            continue;
        }
        trials += 1;
        if order[0].0 > order[1].0 {
            // The guest's post is in the room for every guest.
            let (read, _) = call(&client, &url, &token, "room_read", json!({})).await?;
            assert!(read.contains("guest says"));
            hits.push((trial, order));
        }
    }
    assert!(
        hits.is_empty(),
        "{} of {trials} trials: the host got a later id first, so it drops the guest's post: {hits:?}",
        hits.len()
    );
    Ok(())
}

/// A guest post the relay took before the mute (the guest was told
/// "Posted") must reach the host before the guest list that confirms the
/// mute, or `share_room_mute` would drop it on the host while guests read
/// it.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_post_taken_before_a_mute_comes_before_the_confirming_list() -> Result<(), Error> {
    let (mut hits, mut trials) = (Vec::new(), 0);
    for trial in 0..40 {
        let (mut host, url) = open().await?;
        let (client, token) = join(&url).await?;
        send(&mut host, &HostMessage::ListGuests).await?;
        until_guests(&mut host).await?;
        host.send(Message::Binary(vec![b'x'; 1_000_000].into()))
            .await?;
        let (c, u, t) = (client.clone(), url.clone(), token.clone());
        let post = tokio::spawn(async move {
            call(&c, &u, &t, "room_post", json!({ "text": "guest says" })).await
        });
        // What `room::mute` sends: the mute, then the list it waits on.
        send(
            &mut host,
            &HostMessage::RoomMute {
                guest: "g1".into(),
                muted: true,
            },
        )
        .await?;
        send(&mut host, &HostMessage::ListGuests).await?;
        let before = rooms(&until_guests(&mut host).await?);
        let (_, failed) = post.await??;
        if failed {
            continue; // refused as muted: no race this time
        }
        trials += 1;
        if before.is_empty() {
            // Accepted, but it arrives only after the confirming list.
            send(&mut host, &HostMessage::ListGuests).await?;
            let after = rooms(&until_guests(&mut host).await?);
            let (read, _) = call(&client, &url, &token, "room_read", json!({})).await?;
            assert!(read.contains("guest says"));
            hits.push((trial, after));
        }
    }
    assert!(
        hits.is_empty(),
        "{} of {trials} accepted posts came after the list confirming the mute: {hits:?}",
        hits.len()
    );
    Ok(())
}
