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
