//! Opening a share: the session on a relay or end to end, the recording
//! started first and kept only where guests are told, and reaching the
//! relay.

use std::{collections::VecDeque, sync::Arc, time::Duration};

use anyhow::{Context, bail};
use duet_protocol::{
    Mode,
    code::CodeAccess,
    wire::{HOST_PATH, HostMessage, MAX_FRAME_BYTES, RelayMessage, TermSize, View},
};
use futures_util::{SinkExt, StreamExt};
use tokio_tungstenite::tungstenite::{Message, protocol::WebSocketConfig};

use super::{
    Link, Socket, Via, printable,
    record::{NOT_TOLD, open_local},
};
use crate::{
    audit::AuditLog,
    code::{Code, Place},
    conn::Conn,
    e2e,
    guests::Kicked,
    page::Page,
    recording::{Recorder, Store},
    reviews::ReviewLog,
    rights::Rights,
    room::Room,
};

/// What a share offers, besides its mode.
#[derive(Clone, Debug, Default)]
pub(crate) struct Offer {
    /// Also a reviewer link.
    pub(crate) reviewers: bool,
    /// Whether guests may read code, read-only. Off unless asked for.
    pub(crate) code: CodeAccess,
    /// Where that code is: by default the git repository this process
    /// runs in.
    pub(crate) code_place: Place,
    /// At most this many guests ever join: the last one admitted closes
    /// the share in the same step (`HostMessage::Open`'s `admit`).
    pub(crate) admit: Option<u32>,
}

/// Open a session where guests can reach it. With `record`, a recording
/// starts there first (a share that cannot record does not open), and the
/// session opens only where guests are told it is recorded.
pub(crate) async fn open(
    via: &Via,
    mode: Mode,
    ttl: Duration,
    size: TermSize,
    label: &str,
    view: View,
    offer: Offer,
    record: Option<Store>,
) -> anyhow::Result<Link> {
    let recorder = match &record {
        Some(store) => Some(
            Recorder::create(store, label, view, size)
                .await
                .context("could not start recording")?,
        ),
        None => None,
    };
    let recording = recorder.as_ref().map(|recorder| recorder.path().to_owned());
    let dir = std::env::current_dir().unwrap_or_default();
    let code = Arc::new(Code::at(offer.code, &dir, offer.code_place.clone()).await);
    let opened = open_session(via, mode, ttl, size, label, view, offer, recorder.is_some()).await;
    let mut session = match opened {
        Ok(opened) => opened,
        Err(error) => {
            if let Some(recorder) = recorder {
                recorder.discard().await;
            }
            return Err(error);
        },
    };
    // Code access last, so the relay offers the code tools only to a host
    // that answers them; one that never says counts as off.
    let set_code = HostMessage::SetCode {
        code: code.access(),
    };
    if let Err(error) = session.conn.send(&set_code).await {
        if let Some(recorder) = recorder {
            recorder.discard().await;
        }
        return Err(error);
    }
    // Only a share that opened makes room: one that did not records
    // nothing, so it removes nothing either.
    let made_room = match (&record, &recording) {
        (Some(store), Some(path)) => store.make_room(path).unwrap_or_else(|error| {
            tracing::warn!("could not remove old recordings: {error:#}");
            Vec::new()
        }),
        _ => Vec::new(),
    };
    Ok(Link {
        conn: session.conn,
        join_link: session.join_link,
        review_link: session.review_link,
        reviews: ReviewLog::default(),
        page: session.host_link.as_ref().map(|_| Page::new()),
        host_link: session.host_link,
        audit: AuditLog::default(),
        rights: Rights::new(mode),
        lists: VecDeque::new(),
        kicked: Kicked::default(),
        idle: None,
        room: Room::default(),
        code,
        watch: None,
        recorder,
        recording,
        made_room,
        close_by: None,
        handoff: super::handoff::State::default(),
    })
}

/// An open session: the connection to guests and its links.
pub(super) struct Session {
    conn: Conn,
    join_link: String,
    review_link: Option<String>,
    /// The host page's, when the relay serves one.
    host_link: Option<String>,
}

/// An end-to-end share's session, served here, with what `offer` caps:
/// at most `offer.admit` guests ever join, as a relay does with `admit`.
pub(super) fn local_session(
    mode: Mode,
    ttl: Duration,
    size: TermSize,
    label: &str,
    view: View,
    offer: Offer,
    record: bool,
) -> duet_relay::local::Opened {
    let opened = open_local(mode, ttl, size, label, view, record);
    if let Some(count) = offer.admit {
        opened.session.admit_at_most(count);
    }
    opened
}

/// Open the session itself; see [`open`].
pub(super) async fn open_session(
    via: &Via,
    mode: Mode,
    ttl: Duration,
    size: TermSize,
    label: &str,
    view: View,
    offer: Offer,
    record: bool,
) -> anyhow::Result<Session> {
    let (relay, host_page) = match via {
        Via::Relay { url, host_page } => (url.trim_end_matches('/'), *host_page),
        Via::Sheprd(_) if offer.reviewers => {
            bail!(
                "reviewer links need a duet relay for now: an end-to-end share has one secret, \
                 and it lets a guest in"
            )
        },
        Via::Sheprd(endpoints) => {
            let relays = e2e::choose_relays(endpoints).await?;
            let opened = local_session(mode, ttl, size, label, view, offer, record);
            let (hosted, invite) = e2e::host(opened.session.clone(), relays).await?;
            let conn = Conn::Local {
                session: opened.session,
                from_guests: opened.from_guests,
                _hosted: hosted,
            };
            return Ok(Session {
                conn,
                join_link: invite.to_string(),
                review_link: None,
                host_link: None,
            });
        },
    };
    let mut socket = connect(relay).await?;
    let open = HostMessage::Open {
        mode,
        ttl_secs: ttl.as_secs(),
        size,
        label: label.to_owned(),
        view,
        recorded: record,
        admit: offer.admit,
        reviewers: offer.reviewers,
        host_page,
    };
    send(&mut socket, &open).await?;
    let (join_path, review_path, host_path) = match socket.next().await {
        Some(Ok(Message::Text(text))) => match serde_json::from_str(&text)? {
            RelayMessage::Opened {
                join_path,
                review_path,
                host_path,
                recorded,
                ..
            } => {
                // A relay that predates recording ignores the flag and
                // never tells guests: recording there would be silent.
                if record && !recorded {
                    let _ = socket.close(None).await;
                    bail!(NOT_TOLD);
                }
                (join_path, review_path, host_path)
            },
            RelayMessage::Error { message } => bail!("relay refused the session: {message}"),
            other => bail!("unexpected first message from relay: {other:?}"),
        },
        other => bail!("relay closed before opening the session: {other:?}"),
    };
    if offer.reviewers && review_path.is_none() {
        bail!("the relay at {relay} predates reviewer links; update it, or share without one");
    }
    Ok(Session {
        conn: Conn::Relay(Box::new(socket)),
        join_link: format!("{relay}{join_path}"),
        review_link: review_path.map(|path| format!("{relay}{path}")),
        host_link: host_path.as_ref().map(|path| format!("{relay}{path}")),
    })
}

/// Reach the relay. With nothing listening on a loopback relay address,
/// start a relay there first: sharing on this machine needs no setup.
pub(super) async fn connect(relay: &str) -> anyhow::Result<Socket> {
    let ws_url = websocket_url(relay)?;
    let config = WebSocketConfig::default().max_message_size(Some(MAX_FRAME_BYTES));
    let attempt = || tokio_tungstenite::connect_async_with_config(&ws_url, Some(config), false);
    match attempt().await {
        Ok((socket, _)) => return Ok(socket),
        // The relay answered, and said no: a limit, most likely.
        Err(tokio_tungstenite::tungstenite::Error::Http(response)) => {
            bail!("{}", refusal(&response))
        },
        Err(error) if loopback_listen_address(relay).is_none() => {
            return Err(error).with_context(|| format!("could not reach the relay at {relay}"));
        },
        Err(_) => {},
    }
    let listen = loopback_listen_address(relay).context("not a loopback relay")?;
    std::process::Command::new(std::env::current_exe()?)
        .args(["relay", "--listen", &listen])
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .context("could not start a local relay")?;
    for _ in 0..50 {
        tokio::time::sleep(Duration::from_millis(100)).await;
        if let Ok((socket, _)) = attempt().await {
            return Ok(socket);
        }
    }
    bail!("started a local relay on {listen}, but it did not answer")
}

/// Check that a relay answers on its host WebSocket, without opening a
/// session or starting a local relay.
pub(crate) async fn probe(relay: &str) -> anyhow::Result<()> {
    let ws_url = websocket_url(relay.trim_end_matches('/'))?;
    let (mut socket, _) = tokio_tungstenite::connect_async(&ws_url).await?;
    let _ = socket.close(None).await;
    Ok(())
}

/// Whether a relay URL is one `duet share` and `duet mcp` start on demand.
pub(crate) fn starts_on_demand(relay: &str) -> bool {
    loopback_listen_address(relay.trim_end_matches('/')).is_some()
}

/// What a relay that refused the connection said, safe to print.
pub(super) fn refusal(
    response: &tokio_tungstenite::tungstenite::http::Response<Option<Vec<u8>>>,
) -> String {
    let body = response
        .body()
        .as_deref()
        .map(|body| printable(String::from_utf8_lossy(body).trim(), 200))
        .unwrap_or_default();
    let retry = response
        .headers()
        .get("retry-after")
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.parse::<u64>().ok())
        .map(|secs| format!(", retry in {secs} s"))
        .unwrap_or_default();
    format!(
        "the relay refused the session ({}{retry}): {body}",
        response.status()
    )
}

/// `host:port` for an `http://` relay on this machine.
pub(super) fn loopback_listen_address(relay: &str) -> Option<String> {
    let rest = relay.strip_prefix("http://")?;
    let authority = rest.split('/').next()?;
    let (host, port) = authority.rsplit_once(':')?;
    port.parse::<u16>().ok()?;
    matches!(host, "127.0.0.1" | "localhost" | "[::1]").then(|| authority.to_owned())
}

pub(super) async fn send(socket: &mut Socket, message: &HostMessage) -> anyhow::Result<()> {
    socket
        .send(Message::Text(serde_json::to_string(message)?.into()))
        .await?;
    Ok(())
}

pub(super) fn websocket_url(relay: &str) -> anyhow::Result<String> {
    let rest = if let Some(rest) = relay.strip_prefix("https://") {
        format!("wss://{rest}")
    } else if let Some(rest) = relay.strip_prefix("http://") {
        format!("ws://{rest}")
    } else {
        bail!("relay must be an http:// or https:// URL, got `{relay}`");
    };
    Ok(format!("{rest}{HOST_PATH}"))
}
