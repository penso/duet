//! A host opens a session over WebSocket; a guest reads it over MCP.

use std::time::Duration;

use futures_util::{SinkExt, StreamExt};
use serde_json::{Value, json};
use tma_protocol::{
    Input, Key, Mode,
    wire::{HostMessage, MCP_SUFFIX, Outcome, RelayMessage, TermSize},
};
use tokio::net::TcpListener;
use tokio_tungstenite::tungstenite::Message;

type Error = Box<dyn std::error::Error>;

async fn start_relay() -> Result<String, Error> {
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let addr = listener.local_addr()?;
    tokio::spawn(tma_relay::serve(listener, tma_relay::Config::default()));
    Ok(format!("127.0.0.1:{}", addr.port()))
}

async fn rpc(
    client: &reqwest::Client,
    url: &str,
    method: &str,
    params: Value,
) -> Result<Value, Error> {
    let body = json!({ "jsonrpc": "2.0", "id": 1, "method": method, "params": params });
    let response = client
        .post(url)
        .json(&body)
        .send()
        .await?
        .error_for_status()?;
    Ok(response.json().await?)
}

async fn call(
    client: &reqwest::Client,
    url: &str,
    name: &str,
    arguments: Value,
) -> Result<Value, Error> {
    let reply = rpc(
        client,
        url,
        "tools/call",
        json!({ "name": name, "arguments": arguments }),
    )
    .await?;
    Ok(reply["result"].clone())
}

async fn open_session(addr: &str, mode: Mode) -> Result<(Host, String), Error> {
    let (mut host, _) = tokio_tungstenite::connect_async(format!("ws://{addr}/host")).await?;
    let open = HostMessage::Open {
        mode,
        ttl_secs: 60,
        size: TermSize { cols: 40, rows: 5 },
        label: "claude".into(),
        view: Default::default(),
    };
    host.send(Message::Text(serde_json::to_string(&open)?.into()))
        .await?;
    let Some(Ok(Message::Text(reply))) = host.next().await else {
        return Err("no reply".into());
    };
    let RelayMessage::Opened { join_path, .. } = serde_json::from_str(&reply)? else {
        return Err(format!("unexpected {reply}").into());
    };
    Ok((host, format!("http://{addr}{join_path}{MCP_SUFFIX}")))
}

type Host =
    tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>;

#[tokio::test]
async fn guest_input_waits_for_the_host() -> Result<(), Error> {
    let addr = start_relay().await?;
    let (mut host, mcp_url) = open_session(&addr, Mode::Auto).await?;
    let client = reqwest::Client::new();
    let guest = tokio::spawn({
        let client = client.clone();
        let mcp_url = mcp_url.clone();
        async move {
            call(
                &client,
                &mcp_url,
                "send_keys",
                json!({ "keys": ["1", "enter"] }),
            )
            .await
            .map_err(|e| e.to_string())
        }
    });
    let Some(Ok(Message::Text(text))) = host.next().await else {
        return Err("host got nothing".into());
    };
    let RelayMessage::Input { request_id, input } = serde_json::from_str(&text)? else {
        return Err(format!("unexpected {text}").into());
    };
    assert_eq!(
        input,
        Input::Keys {
            keys: vec![Key::Char('1'), Key::Enter]
        }
    );
    let done = HostMessage::Done {
        request_id,
        outcome: Outcome::Denied,
    };
    host.send(Message::Text(serde_json::to_string(&done)?.into()))
        .await?;
    let result = guest.await??;
    assert_eq!(result["isError"], true, "{result}");
    assert!(result.to_string().contains("denied"), "{result}");

    let bad = call(&client, &mcp_url, "send_keys", json!({ "keys": ["hello"] })).await;
    assert!(
        bad.is_ok(),
        "an unknown key is a JSON-RPC error, not a transport one"
    );
    Ok(())
}

async fn screen_text(client: &reqwest::Client, url: &str) -> Result<String, Error> {
    let reply = rpc(client, url, "tools/call", json!({ "name": "read_screen" })).await?;
    let text = reply["result"]["content"][0]["text"]
        .as_str()
        .ok_or("no text")?;
    Ok(text.to_owned())
}

#[tokio::test]
async fn guest_reads_host_screen_until_host_leaves() -> Result<(), Error> {
    let addr = start_relay().await?;
    let (mut host, _) = tokio_tungstenite::connect_async(format!("ws://{addr}/host")).await?;
    let open = HostMessage::Open {
        mode: Mode::ReadOnly,
        ttl_secs: 60,
        size: TermSize { cols: 40, rows: 5 },
        label: "claude".into(),
        view: Default::default(),
    };
    host.send(Message::Text(serde_json::to_string(&open)?.into()))
        .await?;
    let Some(Ok(Message::Text(reply))) = host.next().await else {
        return Err("no reply".into());
    };
    let RelayMessage::Opened { join_path, .. } = serde_json::from_str(&reply)? else {
        return Err(format!("unexpected {reply}").into());
    };
    host.send(Message::Binary(
        b"hello \x1b[1mworld\x1b[0m\r\n".to_vec().into(),
    ))
    .await?;

    let client = reqwest::Client::new();
    let page = client
        .get(format!("http://{addr}{join_path}"))
        .send()
        .await?
        .error_for_status()?
        .text()
        .await?;
    let mcp_url = format!("http://{addr}{join_path}{MCP_SUFFIX}");
    assert!(page.contains(&format!("claude mcp add --transport http tma {mcp_url}")));

    let init = rpc(
        &client,
        &mcp_url,
        "initialize",
        json!({ "protocolVersion": "2025-06-18" }),
    )
    .await?;
    assert_eq!(init["result"]["serverInfo"]["name"], "tma");
    let tools = rpc(&client, &mcp_url, "tools/list", json!({})).await?;
    assert_eq!(tools["result"]["tools"].as_array().map(Vec::len), Some(9));

    let refused = call(&client, &mcp_url, "send_prompt", json!({ "text": "hi" })).await?;
    assert_eq!(refused["isError"], true, "{refused}");
    assert!(refused.to_string().contains("read-only"), "{refused}");

    let mut text = String::new();
    for _ in 0..50 {
        text = screen_text(&client, &mcp_url).await?;
        if text.contains("hello world") {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(text.starts_with("size 40x5, cursor row 1 col 0"), "{text}");
    assert!(text.contains("hello world"), "{text}");

    let wrong = format!("http://{addr}{}x{MCP_SUFFIX}", join_path);
    let status = client.post(&wrong).json(&json!({})).send().await?.status();
    assert_eq!(status, reqwest::StatusCode::NOT_FOUND);

    host.close(None).await?;
    let mut gone = false;
    for _ in 0..50 {
        let status = client
            .get(format!("http://{addr}{join_path}"))
            .send()
            .await?
            .status();
        if status == reqwest::StatusCode::NOT_FOUND {
            gone = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(gone, "session outlived its host");
    Ok(())
}

fn tool_json(result: &Value) -> Result<Value, Error> {
    let text = result["content"][0]["text"].as_str().ok_or("no text")?;
    Ok(serde_json::from_str(text)?)
}

#[tokio::test]
async fn wait_for_change_wakes_on_host_output_and_times_out() -> Result<(), Error> {
    let addr = start_relay().await?;
    let (mut host, mcp_url) = open_session(&addr, Mode::ReadOnly).await?;
    let client = reqwest::Client::new();

    let screen = screen_text(&client, &mcp_url).await?;
    assert!(screen.contains(", seq 0\n"), "{screen}");

    // Nothing happens: the wait ends cleanly at its timeout.
    let started = std::time::Instant::now();
    let idle = call(
        &client,
        &mcp_url,
        "wait_for_change",
        json!({ "since": 0, "timeout_secs": 1 }),
    )
    .await?;
    assert_eq!(idle["isError"], false, "{idle}");
    let idle = tool_json(&idle)?;
    assert_eq!(idle["timed_out"], true, "{idle}");
    assert_eq!(idle["seq"], 0, "{idle}");
    assert!(started.elapsed() >= Duration::from_millis(900));

    // A waiting guest wakes as soon as the host prints.
    let waiting = tokio::spawn({
        let client = client.clone();
        let mcp_url = mcp_url.clone();
        async move {
            call(
                &client,
                &mcp_url,
                "wait_for_change",
                json!({ "since": 0, "timeout_secs": 30 }),
            )
            .await
            .map_err(|e| e.to_string())
        }
    });
    tokio::time::sleep(Duration::from_millis(100)).await;
    let started = std::time::Instant::now();
    host.send(Message::Binary(b"hello\r\n".to_vec().into()))
        .await?;
    let woke = tool_json(&waiting.await??)?;
    assert!(started.elapsed() < Duration::from_secs(5), "did not wake");
    assert_eq!(woke["timed_out"], false, "{woke}");
    assert_eq!(woke["changed"], json!(["screen"]), "{woke}");
    let seq = woke["seq"].as_u64().ok_or("no seq")?;
    assert!(seq >= 1);
    let screen = screen_text(&client, &mcp_url).await?;
    assert!(screen.contains(&format!(", seq {seq}\n")), "{screen}");

    // Behind already: answers at once.
    let behind = call(&client, &mcp_url, "wait_for_change", json!({ "since": 0 })).await?;
    assert_eq!(tool_json(&behind)?["seq"], seq);

    let bad = call(&client, &mcp_url, "wait_for_change", json!({ "since": -1 })).await;
    assert!(bad.is_ok(), "bad arguments are a JSON-RPC error");

    // The host leaving wakes waiters too.
    let waiting = tokio::spawn({
        let client = client.clone();
        let mcp_url = mcp_url.clone();
        async move {
            call(
                &client,
                &mcp_url,
                "wait_for_change",
                json!({ "since": seq }),
            )
            .await
            .map_err(|e| e.to_string())
        }
    });
    tokio::time::sleep(Duration::from_millis(100)).await;
    host.close(None).await?;
    let ended = tool_json(&waiting.await??)?;
    assert!(ended["changed"].to_string().contains("ended"), "{ended}");
    Ok(())
}
