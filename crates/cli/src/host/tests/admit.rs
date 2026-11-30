//! The host's half of `Offer::admit`: the relay is told, and an
//! end-to-end session applies it itself. The relay's own half is tested
//! in `duet-relay`; without either, a second guest could slip in before the
//! lock that follows the first join.

use super::*;
use crate::host::opening::local_session;

fn one() -> Offer {
    Offer {
        reviewers: false,
        admit: Some(1),
        ..Offer::default()
    }
}

#[tokio::test]
async fn an_offer_for_one_guest_reaches_the_relay() -> anyhow::Result<()> {
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let relay = format!("http://{}", listener.local_addr()?);
    let accept = tokio::spawn(async move {
        let (stream, _) = listener.accept().await?;
        let mut socket = tokio_tungstenite::accept_async(stream).await?;
        let open = from_host(&mut socket).await?;
        let opened = RelayMessage::Opened {
            session_id: "s".into(),
            join_path: "/j/0123456789abcdef/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa".into(),
            review_path: None,
            host_path: None,
            recorded: false,
        };
        socket
            .send(Message::Text(serde_json::to_string(&opened)?.into()))
            .await?;
        anyhow::Ok((open, socket))
    });
    let via = Via::Relay {
        url: relay,
        host_page: false,
        owned: false,
    };
    let size = TermSize { cols: 40, rows: 5 };
    let _link = open(
        &via,
        Mode::ReadOnly,
        Duration::from_secs(60),
        size,
        "claude",
        View::Conversation,
        one(),
        None,
    )
    .await?;
    let (open, _socket) = accept.await??;
    let HostMessage::Open { admit, .. } = open else {
        bail!("the host opened with {open:?}");
    };
    assert_eq!(admit, Some(1), "the relay was not told to admit one guest");
    Ok(())
}

#[tokio::test]
async fn an_end_to_end_session_for_one_guest_takes_no_second() {
    const INIT: &str = r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-06-18","clientInfo":{"name":"x"}}}"#;
    let size = TermSize { cols: 40, rows: 5 };
    let opened = local_session(
        Mode::ReadOnly,
        Duration::from_secs(60),
        size,
        "claude",
        View::Conversation,
        one(),
        false,
    );
    let first = opened
        .session
        .guest()
        .mcp(INIT.as_bytes())
        .await
        .unwrap_or_default();
    assert!(first.contains("\"result\""), "{first}");
    let second = opened
        .session
        .guest()
        .mcp(INIT.as_bytes())
        .await
        .unwrap_or_default();
    assert!(
        !second.contains("\"result\"") && second.contains("error"),
        "a second guest got in: {second}"
    );
}
