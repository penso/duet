//! On a share with reviewers, the guests' join link never goes out in the
//! conversation reviewers read, whole or as its token alone.

use super::*;

const LINK: &str = "http://r.example/j/s1/0123456789abcdef0123456789abcdef";

async fn conversation_sent(reviewers: bool) -> anyhow::Result<String> {
    let (mut link, mut sent) = fake_link(Mode::ReadOnly).await?;
    link.join_link = LINK.into();
    link.review_link = reviewers.then(|| "http://r.example/j/s1/reviewer-token".into());
    let supervisor = Supervisor::default();
    let (events_tx, _events) = mpsc::channel(8);
    let sink = Sink::Inbox(crate::inbox::Inbox::default());
    let text = format!(
        "agent: Paste this: Join my session: {LINK}\nMCP: {LINK}/mcp\n\
         wrapped: http://r.example/j/s1/\n0123456789abcdef0123456789abcdef"
    );
    link.on_event(
        Event::Conversation { text, idle: None },
        &events_tx,
        &sink,
        &supervisor,
    )
    .await?;
    let messages = sent_so_far(&mut link, &mut sent, &events_tx, &supervisor).await?;
    messages
        .into_iter()
        .find_map(|message| match message {
            HostMessage::Conversation { text } => Some(text),
            _ => None,
        })
        .context("no conversation sent")
}

#[tokio::test]
async fn reviewers_never_read_the_guest_link() -> anyhow::Result<()> {
    let text = conversation_sent(true).await?;
    assert!(!text.contains("0123456789abcdef0123456789abcdef"), "{text}");
    assert!(text.contains("[guest link withheld]"), "{text}");
    // Without reviewers only guests read it, and they hold the link.
    let text = conversation_sent(false).await?;
    assert!(text.contains(LINK), "{text}");
    Ok(())
}

/// What reaches the relay's screen of `shown`, written to the shared
/// terminal in `chunks` of this many bytes.
async fn screen_sent(reviewers: bool, shown: &str, chunks: usize) -> anyhow::Result<String> {
    let (mut link, _sent) = fake_link(Mode::ReadOnly).await?;
    link.join_link = LINK.into();
    link.review_link = reviewers.then(|| "http://r.example/j/s1/reviewer-token".into());
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let address = listener.local_addr()?;
    let (screen_tx, mut screen) = mpsc::unbounded_channel();
    tokio::spawn(async move {
        let Ok((stream, _)) = listener.accept().await else {
            return;
        };
        let Ok(mut socket) = tokio_tungstenite::accept_async(stream).await else {
            return;
        };
        while let Some(Ok(message)) = socket.next().await {
            if let Message::Binary(bytes) = message {
                let _ = screen_tx.send(bytes.to_vec());
            }
        }
    });
    let (socket, _) = tokio_tungstenite::connect_async(format!("ws://{address}/host")).await?;
    link.conn = Conn::Relay(Box::new(socket));
    let supervisor = Supervisor::default();
    let (events_tx, _events) = mpsc::channel(8);
    let sink = Sink::Inbox(crate::inbox::Inbox::default());
    let mut got = Vec::new();
    for chunk in shown.as_bytes().chunks(chunks) {
        link.on_event(
            Event::Output(chunk.to_vec()),
            &events_tx,
            &sink,
            &supervisor,
        )
        .await?;
        let bytes = tokio::time::timeout(Duration::from_secs(5), screen.recv())
            .await?
            .context("no output sent")?;
        got.extend(bytes);
    }
    Ok(String::from_utf8(got)?)
}

/// The person (or the agent) shows the guests' block in the shared
/// terminal: reviewers read the relay's screen, so it goes out withheld.
#[tokio::test]
async fn reviewers_never_read_the_guest_link_on_the_screen() -> anyhow::Result<()> {
    let token = "0123456789abcdef0123456789abcdef";
    let shown = format!("$ cat guest-link.txt\r\nJoin my session: \x1b[4m{LINK}\x1b[0m\r\n");
    for chunks in [shown.len(), 7] {
        let screen = screen_sent(true, &shown, chunks).await?;
        assert_eq!(screen.len(), shown.len(), "the layout stays");
        assert!(!screen.contains(&token[..8]), "{screen:?}");
        assert!(!screen.contains(&token[16..24]), "{screen:?}");
        assert!(screen.contains("\x1b[4m"), "{screen:?}");
    }
    // Without reviewers only guests read it, and they hold the link.
    let screen = screen_sent(false, &shown, shown.len()).await?;
    assert!(screen.contains(LINK), "{screen:?}");
    Ok(())
}

/// A message still being written, one character short of the link, or
/// the token broken over two lines: no part long enough to guess the
/// rest from goes out.
#[tokio::test]
async fn reviewers_never_read_part_of_the_guest_link() -> anyhow::Result<()> {
    let token = "0123456789abcdef0123456789abcdef";
    for text in [
        format!("agent: Join my session: {}", &LINK[..LINK.len() - 1]),
        format!("agent: token {}\n{}", &token[..16], &token[16..]),
    ] {
        let (mut link, mut sent) = fake_link(Mode::ReadOnly).await?;
        link.join_link = LINK.into();
        link.review_link = Some("http://r.example/j/s1/reviewer-token".into());
        let supervisor = Supervisor::default();
        let (events_tx, _events) = mpsc::channel(8);
        let sink = Sink::Inbox(crate::inbox::Inbox::default());
        link.on_event(
            Event::Conversation { text, idle: None },
            &events_tx,
            &sink,
            &supervisor,
        )
        .await?;
        let messages = sent_so_far(&mut link, &mut sent, &events_tx, &supervisor).await?;
        let sent = messages
            .into_iter()
            .find_map(|message| match message {
                HostMessage::Conversation { text } => Some(text),
                _ => None,
            })
            .context("no conversation sent")?;
        assert!(!sent.contains(&token[..8]), "{sent}");
        assert!(!sent.contains(&token[16..24]), "{sent}");
        assert!(sent.contains("[guest link withheld]"), "{sent}");
    }
    Ok(())
}
