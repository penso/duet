//! The end of a share: the host's own clock ends it at its TTL whatever
//! the relay does, and a guest request still waiting on the person is
//! withdrawn then, so a later yes delivers nothing.

use super::*;

/// A share in mode ask, running against a relay that never closes, with
/// one guest prompt waiting on the person's question.
struct Waiting {
    relay: WebSocketStream<TcpStream>,
    run: tokio::task::JoinHandle<anyhow::Result<()>>,
    events_tx: mpsc::Sender<Event>,
    notes: mpsc::Receiver<Note>,
    question: Question,
    inbox: crate::inbox::Inbox,
}

async fn waiting() -> anyhow::Result<Waiting> {
    let (link, mut relay) = fake_relay().await?;
    let (surface, mut asked, notes, _live) = crate::surface::tests::live_channel();
    let inbox = crate::inbox::Inbox::default();
    let (events_tx, events) = mpsc::channel(8);
    let run = tokio::spawn(link.run(
        events,
        events_tx.clone(),
        Sink::Inbox(inbox.clone()),
        Supervisor::new(vec![surface]),
        Ledger::new(Cap::default()),
    ));
    events_tx.send(Event::SetMode(Mode::Ask)).await?;
    let input = RelayMessage::Input {
        request_id: 1,
        input: prompt("run it"),
        guest: Some(alex()),
    };
    relay
        .send(Message::Text(serde_json::to_string(&input)?.into()))
        .await?;
    let question = tokio::time::timeout(Duration::from_secs(5), asked.recv())
        .await?
        .context("the prompt was not asked")?;
    Ok(Waiting {
        relay,
        run,
        events_tx,
        notes,
        question,
        inbox,
    })
}

/// The question is withdrawn once the share ended, and a yes after it
/// delivers nothing.
async fn withdrawn(question: Question, inbox: &crate::inbox::Inbox) -> anyhow::Result<()> {
    tokio::time::timeout(Duration::from_secs(5), async {
        while !question.reply.is_closed() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .context("the question stayed open after the share ended")?;
    let _ = question.reply.send(Answer::Once);
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(inbox.len(), 0, "a yes after the end delivered the prompt");
    Ok(())
}

/// Past its TTL by the host's clock the link ends, tells the person, and
/// withdraws the waiting question, though the relay never closed.
#[tokio::test]
async fn the_host_ends_a_share_at_its_ttl() -> anyhow::Result<()> {
    let Waiting {
        relay,
        run,
        mut notes,
        question,
        inbox,
        ..
    } = waiting().await?;
    tokio::time::pause();
    tokio::time::advance(Duration::from_secs(60 * 60 + 1)).await;
    tokio::time::resume();
    tokio::time::timeout(Duration::from_secs(5), run)
        .await
        .context("the link outlived its TTL")???;
    let mut told = Vec::new();
    while let Ok(note) = notes.try_recv() {
        told.push(note.text);
    }
    assert!(told.iter().any(|text| text == EXPIRED), "{told:?}");
    withdrawn(question, &inbox).await?;
    drop(relay);
    Ok(())
}

/// Ending the share (`share_stop`, `r end share`) withdraws the question
/// too.
#[tokio::test]
async fn ending_a_share_withdraws_its_questions() -> anyhow::Result<()> {
    let Waiting {
        relay,
        run,
        events_tx,
        question,
        inbox,
        ..
    } = waiting().await?;
    events_tx.send(Event::Stop).await?;
    tokio::time::timeout(Duration::from_secs(5), run).await???;
    withdrawn(question, &inbox).await?;
    drop(relay);
    Ok(())
}
