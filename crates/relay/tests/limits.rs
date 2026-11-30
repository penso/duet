//! A public relay's limits: rates, counts, sizes, idleness, bandwidth, and
//! the audit log hosts receive.

use std::time::{Duration, Instant};

use duet_protocol::{
    Mode,
    wire::{AuditEvent, CallOutcome, GuestTool, HostMessage, MCP_SUFFIX, RelayMessage, TermSize},
};
use duet_relay::{Config, Limits};
use futures_util::{SinkExt, StreamExt};
use serde_json::{Value, json};
use tokio::net::TcpListener;
use tokio_tungstenite::tungstenite::{self, Message};

type Error = Box<dyn std::error::Error>;
type Host =
    tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>;

/// Tests stand in for a proxy: this header names the client address.
const IP_HEADER: &str = "x-test-client";

struct Relay {
    addr: String,
    metrics: String,
}

async fn start(limits: Limits) -> Result<Relay, Error> {
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let metrics = TcpListener::bind("127.0.0.1:0").await?;
    let relay = Relay {
        addr: listener.local_addr()?.to_string(),
        metrics: metrics.local_addr()?.to_string(),
    };
    let config = Config {
        client_ip_header: Some(IP_HEADER.into()),
        limits,
        ..Config::default()
    };
    tokio::spawn(duet_relay::serve_with_metrics(
        listener,
        Some(metrics),
        config,
    ));
    Ok(relay)
}

fn host_request(addr: &str) -> Result<tungstenite::handshake::client::Request, Error> {
    use tungstenite::client::IntoClientRequest;
    Ok(format!("ws://{addr}/host").into_client_request()?)
}

/// Open a session; returns the host socket and the guest MCP URL.
async fn open(addr: &str) -> Result<(Host, String), Error> {
    let (mut host, _) = tokio_tungstenite::connect_async(host_request(addr)?).await?;
    let open = HostMessage::Open {
        mode: Mode::ReadOnly,
        ttl_secs: 60,
        size: TermSize { cols: 40, rows: 5 },
        label: "claude".into(),
        view: Default::default(),
        admit: None,
        recorded: false,
        reviewers: false,
        host_page: false,
    };
    host.send(Message::Text(serde_json::to_string(&open)?.into()))
        .await?;
    match next_message(&mut host).await? {
        RelayMessage::Opened { join_path, .. } => {
            Ok((host, format!("http://{addr}{join_path}{MCP_SUFFIX}")))
        },
        other => Err(format!("unexpected {other:?}").into()),
    }
}

/// The next message the host gets, past guests joining or leaving.
async fn next_message(host: &mut Host) -> Result<RelayMessage, Error> {
    loop {
        let wait = tokio::time::timeout(Duration::from_secs(5), host.next());
        match wait.await? {
            Some(Ok(Message::Text(text))) => match serde_json::from_str(&text)? {
                RelayMessage::GuestChanged { .. } => {},
                other => return Ok(other),
            },
            other => return Err(format!("host got {other:?}").into()),
        }
    }
}

/// The HTTP status a host upgrade is refused with, if any.
async fn host_refusal(addr: &str) -> Result<Option<(u16, Option<String>)>, Error> {
    match tokio_tungstenite::connect_async(host_request(addr)?).await {
        Ok(_) => Ok(None),
        Err(tungstenite::Error::Http(response)) => {
            let retry = response
                .headers()
                .get("retry-after")
                .and_then(|v| v.to_str().ok())
                .map(str::to_owned);
            Ok(Some((response.status().as_u16(), retry)))
        },
        Err(error) => Err(error.into()),
    }
}

/// A guest from address `ip`, once it joined.
struct Guest {
    ip: &'static str,
    session: String,
}

/// Join from `ip`: the reply, and the guest if it was let in.
async fn join(
    client: &reqwest::Client,
    url: &str,
    ip: &'static str,
) -> Result<(reqwest::StatusCode, Value, Option<Guest>), Error> {
    let body = json!({
        "jsonrpc": "2.0", "id": 0, "method": "initialize",
        "params": { "protocolVersion": "2025-06-18", "clientInfo": { "name": "test" } },
    });
    let response = client
        .post(url)
        .header(IP_HEADER, ip)
        .json(&body)
        .send()
        .await?;
    let status = response.status();
    let session = response
        .headers()
        .get("mcp-session-id")
        .and_then(|v| v.to_str().ok())
        .map(str::to_owned);
    let reply = if status.is_success() {
        response.json().await?
    } else {
        Value::Null
    };
    Ok((status, reply, session.map(|session| Guest { ip, session })))
}

async fn joined(client: &reqwest::Client, url: &str, ip: &'static str) -> Result<Guest, Error> {
    join(client, url, ip)
        .await?
        .2
        .ok_or_else(|| format!("{ip} could not join").into())
}

async fn guest_call(
    client: &reqwest::Client,
    url: &str,
    guest: &Guest,
    tool: &str,
) -> Result<reqwest::Response, Error> {
    let body = json!({
        "jsonrpc": "2.0", "id": 1, "method": "tools/call",
        "params": { "name": tool, "arguments": {} },
    });
    Ok(client
        .post(url)
        .header(IP_HEADER, guest.ip)
        .header("mcp-session-id", &guest.session)
        .json(&body)
        .send()
        .await?)
}

#[tokio::test]
async fn guest_calls_are_rate_limited_per_address() -> Result<(), Error> {
    let relay = start(Limits {
        guest_calls_per_minute: 3,
        ..Limits::default()
    })
    .await?;
    let (_host, url) = open(&relay.addr).await?;
    let client = reqwest::Client::new();
    // Joining is a request too: one, then two calls.
    let guest = joined(&client, &url, "203.0.113.1").await?;
    for _ in 0..2 {
        let status = guest_call(&client, &url, &guest, "session_info")
            .await?
            .status();
        assert_eq!(status, reqwest::StatusCode::OK);
    }
    let limited = guest_call(&client, &url, &guest, "session_info").await?;
    assert_eq!(limited.status(), reqwest::StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(
        limited
            .headers()
            .get("retry-after")
            .and_then(|v| v.to_str().ok()),
        Some("20")
    );
    // Wrong links are limited too, before anything is checked.
    let wrong = url.replace("/mcp", "x/mcp");
    let status = guest_call(&client, &wrong, &guest, "session_info")
        .await?
        .status();
    assert_eq!(status, reqwest::StatusCode::TOO_MANY_REQUESTS);
    let (status, _, other) = join(&client, &url, "203.0.113.2").await?;
    assert_eq!(status, reqwest::StatusCode::OK, "addresses are separate");
    assert!(other.is_some());
    Ok(())
}

#[tokio::test]
async fn sessions_are_limited_per_address() -> Result<(), Error> {
    let relay = start(Limits {
        max_sessions_per_ip: 1,
        ..Limits::default()
    })
    .await?;
    let (mut first, _) = open(&relay.addr).await?;
    let refused = host_refusal(&relay.addr).await?;
    assert_eq!(refused, Some((429, Some("60".into()))));
    first.close(None).await?;
    drop(first);
    // The slot frees once the relay sees the host leave.
    let mut reopened = None;
    for _ in 0..50 {
        if let Ok(session) = open(&relay.addr).await {
            reopened = Some(session);
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(reopened.is_some(), "closing a session frees its slot");
    Ok(())
}

/// A web page that can reach the relay gets no session, and takes none of
/// its address's slots: hosts are programs, which send no `Origin`.
#[tokio::test]
async fn web_pages_cannot_open_sessions() -> Result<(), Error> {
    let relay = start(Limits {
        max_sessions_per_ip: 1,
        ..Limits::default()
    })
    .await?;
    for _ in 0..3 {
        let mut request = host_request(&relay.addr)?;
        request
            .headers_mut()
            .insert("origin", "https://page.example".parse()?);
        match tokio_tungstenite::connect_async(request).await {
            Err(tungstenite::Error::Http(response)) => assert_eq!(response.status(), 403),
            other => return Err(format!("a page opened a session: {other:?}").into()),
        }
    }
    let _host = open(&relay.addr).await?;
    Ok(())
}

#[tokio::test]
async fn opening_sessions_is_rate_limited() -> Result<(), Error> {
    let relay = start(Limits {
        sessions_per_minute: 2,
        ..Limits::default()
    })
    .await?;
    let _first = open(&relay.addr).await?;
    let _second = open(&relay.addr).await?;
    let refused = host_refusal(&relay.addr).await?;
    assert_eq!(refused, Some((429, Some("30".into()))));
    Ok(())
}

#[tokio::test]
async fn guests_beyond_the_limit_are_turned_away_and_audited() -> Result<(), Error> {
    let relay = start(Limits {
        max_guests: 1,
        ..Limits::default()
    })
    .await?;
    let (mut host, url) = open(&relay.addr).await?;
    let client = reqwest::Client::new();
    let first = joined(&client, &url, "203.0.113.1").await?;
    let read = guest_call(&client, &url, &first, "read_screen").await?;
    assert_eq!(read.status(), reqwest::StatusCode::OK);
    let reply: Value = read.json().await?;
    let (status, refused, second) = join(&client, &url, "203.0.113.2").await?;
    assert_eq!(status, reqwest::StatusCode::OK);
    assert!(second.is_none(), "a full share admits no one: {refused}");
    assert!(
        refused["error"]["message"]
            .as_str()
            .is_some_and(|m| m.contains("too many guests")),
        "{refused}"
    );
    // A wrong link from a new address still learns nothing.
    let wrong = url.replace("/mcp", "x/mcp");
    let (status, _, _) = join(&client, &wrong, "203.0.113.3").await?;
    assert_eq!(status, reqwest::StatusCode::NOT_FOUND);
    let invalid = guest_call(&client, &url, &first, "send_prompt").await?;
    assert_eq!(invalid.status(), reqwest::StatusCode::OK);

    let mut entries = Vec::new();
    while entries.len() < 4 {
        let RelayMessage::Audit { entry } = next_message(&mut host).await? else {
            return Err("expected an audit entry".into());
        };
        entries.push(entry);
    }
    let who: Vec<_> = entries
        .iter()
        .map(|e| (e.guest.as_ref().map(|g| g.id.as_str()), e.from.as_str()))
        .collect();
    assert_eq!(
        who,
        [
            (Some("g1"), "203.0.113.1"),
            (Some("g1"), "203.0.113.1"),
            (None, "203.0.113.2"),
            (Some("g1"), "203.0.113.1"),
        ]
    );
    assert_eq!(entries[0].event, AuditEvent::Joined);
    let AuditEvent::Call {
        tool: Some(GuestTool::ReadScreen),
        outcome: CallOutcome::Ok,
        request_bytes,
        response_bytes,
        path: None,
    } = entries[1].event
    else {
        return Err(format!("unexpected {:?}", entries[1]).into());
    };
    assert_eq!(response_bytes, reply.to_string().len() as u64);
    assert!(request_bytes > 0);
    assert_eq!(entries[2].event, AuditEvent::TurnedAway);
    assert!(
        matches!(
            entries[3].event,
            AuditEvent::Call {
                tool: Some(GuestTool::SendPrompt),
                outcome: CallOutcome::Invalid,
                ..
            }
        ),
        "send_prompt without text is invalid: {:?}",
        entries[3]
    );
    Ok(())
}

#[tokio::test]
async fn large_guest_requests_are_refused() -> Result<(), Error> {
    let relay = start(Limits {
        max_body_bytes: 1024,
        ..Limits::default()
    })
    .await?;
    let (_host, url) = open(&relay.addr).await?;
    let body = json!({
        "jsonrpc": "2.0", "id": 1, "method": "tools/call",
        "params": { "name": "send_message", "arguments": { "text": "a".repeat(2_000) } },
    });
    let status = reqwest::Client::new()
        .post(&url)
        .header(IP_HEADER, "203.0.113.1")
        .json(&body)
        .send()
        .await?
        .status();
    assert_eq!(status, reqwest::StatusCode::PAYLOAD_TOO_LARGE);
    Ok(())
}

#[tokio::test]
async fn idle_sessions_end() -> Result<(), Error> {
    let relay = start(Limits {
        idle_timeout: Duration::from_millis(300),
        ..Limits::default()
    })
    .await?;
    let (mut host, url) = open(&relay.addr).await?;
    let client = reqwest::Client::new();
    let guest = joined(&client, &url, "203.0.113.1").await?;
    // Guest calls keep it alive.
    for _ in 0..4 {
        tokio::time::sleep(Duration::from_millis(150)).await;
        let status = guest_call(&client, &url, &guest, "session_info")
            .await?
            .status();
        assert_eq!(status, reqwest::StatusCode::OK);
    }
    let started = Instant::now();
    loop {
        match next_message(&mut host).await? {
            RelayMessage::Audit { .. } => continue,
            RelayMessage::Error { message } => {
                assert!(message.contains("idle"), "{message}");
                break;
            },
            other => return Err(format!("unexpected {other:?}").into()),
        }
    }
    assert!(started.elapsed() < Duration::from_secs(2));
    let status = guest_call(&client, &url, &guest, "session_info")
        .await?
        .status();
    assert_eq!(status, reqwest::StatusCode::NOT_FOUND);
    Ok(())
}

async fn host_bytes(client: &reqwest::Client, metrics: &str) -> Result<u64, Error> {
    let text = client
        .get(format!("http://{metrics}/metrics"))
        .send()
        .await?
        .text()
        .await?;
    let line = text
        .lines()
        .find_map(|line| line.strip_prefix("duet_host_bytes_total "))
        .ok_or("no duet_host_bytes_total")?;
    Ok(line.parse()?)
}

#[tokio::test]
async fn fast_hosts_are_slowed_down_and_metrics_name_no_session() -> Result<(), Error> {
    const RATE: u64 = 100_000;
    let relay = start(Limits {
        host_bytes_per_sec: RATE,
        ..Limits::default()
    })
    .await?;
    let (mut host, url) = open(&relay.addr).await?;
    let client = reqwest::Client::new();
    let frame = vec![b'x'; 100_000];
    let started = Instant::now();
    for _ in 0..6 {
        host.send(Message::Binary(frame.clone().into())).await?;
    }
    // A 4 s burst is 400 kB; the fifth frame is read at once, into debt,
    // and the sixth only once that debt is paid, a second later.
    tokio::time::sleep(Duration::from_millis(300)).await;
    let early = host_bytes(&client, &relay.metrics).await?;
    assert!(early < 600_000, "read {early} bytes too soon");
    let mut total = early;
    while total < 600_000 && started.elapsed() < Duration::from_secs(6) {
        tokio::time::sleep(Duration::from_millis(100)).await;
        total = host_bytes(&client, &relay.metrics).await?;
    }
    assert_eq!(total, 600_000, "everything arrives, only later");
    assert!(started.elapsed() >= Duration::from_millis(900));

    let text = client
        .get(format!("http://{}/metrics", relay.metrics))
        .send()
        .await?
        .text()
        .await?;
    let session_id = url.split('/').nth(4).ok_or("no session id")?;
    assert!(!text.contains(session_id), "{text}");
    assert!(text.contains("duet_sessions_live 1"), "{text}");
    let health = client
        .get(format!("http://{}/healthz", relay.addr))
        .send()
        .await?;
    assert_eq!(health.status(), reqwest::StatusCode::OK);
    let public_metrics = client
        .get(format!("http://{}/metrics", relay.addr))
        .send()
        .await?;
    assert_eq!(public_metrics.status(), reqwest::StatusCode::NOT_FOUND);
    Ok(())
}
