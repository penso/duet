//! What the relay holds of a host's session: its screen, its handoff and
//! the rest of its state within one memory budget for every session, of
//! which one address holds at most a share, and never past output that
//! breaks its terminal emulator.

use std::time::Duration;

use duet_protocol::{
    Mode,
    wire::{HostMessage, RelayMessage, TermSize},
};
use duet_relay::{Config, Limits};
use futures_util::{SinkExt, StreamExt};
use tokio::net::TcpListener;
use tokio_tungstenite::tungstenite::Message;

type Error = Box<dyn std::error::Error>;
type Host =
    tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>;

struct Relay {
    addr: String,
    metrics: String,
}

/// The header the tests' relays take a client's address from, so one
/// test can open sessions from several addresses.
const CLIENT_IP: &str = "x-forwarded-for";

/// One address may hold at most this fraction of the budget.
const PER_ADDRESS_SHARE: usize = 16;

const MIB: usize = 1 << 20;

/// Bytes a screen of `cols` x `rows` reserves: two grids of vt100 cells.
fn screen_bytes(cols: usize, rows: usize) -> usize {
    2 * cols * rows * size_of::<vt100::Cell>()
}

async fn start(limits: Limits) -> Result<Relay, Error> {
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let metrics = TcpListener::bind("127.0.0.1:0").await?;
    let relay = Relay {
        addr: listener.local_addr()?.to_string(),
        metrics: metrics.local_addr()?.to_string(),
    };
    let config = Config {
        limits,
        client_ip_header: Some(CLIENT_IP.into()),
        ..Config::default()
    };
    tokio::spawn(duet_relay::serve_with_metrics(
        listener,
        Some(metrics),
        config,
    ));
    Ok(relay)
}

/// Open a session of `cols` x `rows`: the host socket, and the relay's
/// first answer.
async fn open(addr: &str, cols: u16, rows: u16) -> Result<(Host, RelayMessage), Error> {
    open_from(addr, "192.0.2.1", cols, rows).await
}

/// [`open`], from the client address `from`.
async fn open_from(
    addr: &str,
    from: &str,
    cols: u16,
    rows: u16,
) -> Result<(Host, RelayMessage), Error> {
    use tokio_tungstenite::tungstenite::{client::IntoClientRequest, http::HeaderValue};
    let mut request = format!("ws://{addr}/host").into_client_request()?;
    request
        .headers_mut()
        .insert(CLIENT_IP, HeaderValue::from_str(from)?);
    let (mut host, _) = tokio_tungstenite::connect_async(request).await?;
    let open = HostMessage::Open {
        mode: Mode::ReadOnly,
        ttl_secs: 60,
        size: TermSize { cols, rows },
        label: "claude".into(),
        view: Default::default(),
        admit: None,
        recorded: false,
        reviewers: false,
        host_page: false,
    };
    host.send(Message::Text(serde_json::to_string(&open)?.into()))
        .await?;
    let first = next_message(&mut host).await?;
    Ok((host, first))
}

async fn next_message(host: &mut Host) -> Result<RelayMessage, Error> {
    match tokio::time::timeout(Duration::from_secs(5), host.next()).await? {
        Some(Ok(Message::Text(text))) => Ok(serde_json::from_str(&text)?),
        other => Err(format!("host got {other:?}").into()),
    }
}

/// Sessions the relay lists now, from its metrics.
async fn live_sessions(metrics: &str) -> Result<u64, Error> {
    let text = reqwest::get(format!("http://{metrics}/metrics"))
        .await?
        .text()
        .await?;
    text.lines()
        .find_map(|line| line.strip_prefix("duet_sessions_live "))
        .ok_or("no duet_sessions_live")?
        .trim()
        .parse()
        .map_err(Into::into)
}

/// Wait until the relay lists `count` sessions.
async fn until_live(metrics: &str, count: u64) -> Result<(), Error> {
    for _ in 0..50 {
        if live_sessions(metrics).await? == count {
            return Ok(());
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    Err(format!("the relay never listed {count} sessions").into())
}

#[tokio::test]
async fn output_that_breaks_the_emulator_ends_the_session_and_frees_it() -> Result<(), Error> {
    let relay = start(Limits::default()).await?;
    // One column (0 is clamped to 1), then `#` made wide by U+FE0F:
    // vt100 0.18.1 panics on it.
    let (mut host, opened) = open(&relay.addr, 0, 6).await?;
    assert!(matches!(opened, RelayMessage::Opened { .. }), "{opened:?}");
    until_live(&relay.metrics, 1).await?;
    host.send(Message::Binary("#\u{fe0f}".as_bytes().to_vec().into()))
        .await?;
    let RelayMessage::Error { message } = next_message(&mut host).await? else {
        return Err("the host is told why the share ended".into());
    };
    assert!(message.contains("could not draw"), "{message}");
    until_live(&relay.metrics, 0).await?;
    // The relay still serves new sessions.
    let (_host, opened) = open(&relay.addr, 80, 24).await?;
    assert!(matches!(opened, RelayMessage::Opened { .. }), "{opened:?}");
    Ok(())
}

#[tokio::test]
async fn sessions_share_one_memory_budget() -> Result<(), Error> {
    let limits = Limits::default();
    let (base, largest, small) = (
        limits.session_bytes(),
        screen_bytes(400, 200),
        screen_bytes(80, 24),
    );
    // One address's share fits a session at the largest screen and a
    // small one, not two at the largest.
    let share = (2 * base + largest + small).div_ceil(MIB);
    assert!(share * MIB < 2 * (base + largest), "{share} MiB");
    let relay = start(Limits {
        max_session_mib: share * PER_ADDRESS_SHARE,
        ..limits
    })
    .await?;
    let (mut first, opened) = open(&relay.addr, u16::MAX, u16::MAX).await?;
    assert!(matches!(opened, RelayMessage::Opened { .. }), "{opened:?}");
    let (_refused, answer) = open(&relay.addr, 400, 200).await?;
    let RelayMessage::Error { message } = answer else {
        return Err(format!("expected a refusal, got {answer:?}").into());
    };
    assert!(message.contains("relay is full"), "{message}");
    // A small screen still fits beside it.
    let (mut small, opened) = open(&relay.addr, 80, 24).await?;
    assert!(matches!(opened, RelayMessage::Opened { .. }), "{opened:?}");
    // Grown past what is left, it keeps its size, and its host is told.
    let resize = HostMessage::Resize {
        size: TermSize {
            cols: 400,
            rows: 200,
        },
    };
    small
        .send(Message::Text(serde_json::to_string(&resize)?.into()))
        .await?;
    let RelayMessage::Error { message } = next_message(&mut small).await? else {
        return Err("the host hears its resize did not fit".into());
    };
    assert!(message.contains("relay is full"), "{message}");
    // The first session gone, its memory is free again, once the last of
    // its state is dropped.
    first.close(None).await?;
    until_live(&relay.metrics, 1).await?;
    for _ in 0..50 {
        let (_host, opened) = open(&relay.addr, 400, 200).await?;
        if matches!(opened, RelayMessage::Opened { .. }) {
            return Ok(());
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    Err("the first session's memory was never given back".into())
}

/// Every session reserves what its state may hold, not only its screen:
/// small screens alone no longer let the relay's sessions outgrow its
/// memory.
#[tokio::test]
async fn small_screens_still_reserve_their_sessions_state() -> Result<(), Error> {
    let limits = Limits::default();
    let each = limits.session_bytes() + screen_bytes(80, 24);
    let mib = (each * PER_ADDRESS_SHARE).div_ceil(MIB);
    let fits = mib * MIB / each;
    let relay = start(Limits {
        max_session_mib: mib,
        ..limits
    })
    .await?;
    let mut hosts = Vec::new();
    for n in 0..=fits {
        let from = format!("198.51.100.{n}");
        let (host, answer) = open_from(&relay.addr, &from, 80, 24).await?;
        hosts.push(host);
        if n < fits {
            assert!(
                matches!(answer, RelayMessage::Opened { .. }),
                "{n}: {answer:?}"
            );
            continue;
        }
        let RelayMessage::Error { message } = answer else {
            return Err(format!("session {n} of {fits} fit: {answer:?}").into());
        };
        assert!(message.contains("relay is full"), "{message}");
    }
    Ok(())
}

/// One address holds at most a share of the budget: a few addresses
/// opening the largest screens leave room for every other host.
#[tokio::test]
async fn one_address_holds_at_most_its_share() -> Result<(), Error> {
    let limits = Limits::default();
    let share = (limits.session_bytes() + screen_bytes(400, 200)).div_ceil(MIB);
    let relay = start(Limits {
        max_session_mib: share * PER_ADDRESS_SHARE,
        ..limits
    })
    .await?;
    let (_first, opened) = open_from(&relay.addr, "203.0.113.1", 400, 200).await?;
    assert!(matches!(opened, RelayMessage::Opened { .. }), "{opened:?}");
    let (_second, answer) = open_from(&relay.addr, "203.0.113.1", 400, 200).await?;
    let RelayMessage::Error { message } = answer else {
        return Err(format!("one address took two shares: {answer:?}").into());
    };
    assert!(message.contains("for your address"), "{message}");
    let (_other, opened) = open_from(&relay.addr, "203.0.113.2", 400, 200).await?;
    assert!(matches!(opened, RelayMessage::Opened { .. }), "{opened:?}");
    Ok(())
}
