//! The share's bypass is time-boxed on every path into it (the mode key,
//! `SetMode`, the starting mode), a stale timer never acts on a later
//! bypass, and setting the share's mode, even to the one it has, takes
//! back guests' own higher modes.

use super::*;

/// One second past `BYPASS_LEASE`.
const PAST_LEASE: Duration = Duration::from_secs(10 * 60 + 1);

fn keys() -> Input {
    Input::Keys {
        keys: vec![Key::Char('1'), Key::Enter],
    }
}

/// Let spawned timers start counting, run the paused clock on by `by`,
/// and let them report.
async fn pass(by: Duration) {
    for _ in 0..64 {
        tokio::task::yield_now().await;
    }
    tokio::time::advance(by).await;
    for _ in 0..64 {
        tokio::task::yield_now().await;
    }
}

/// The next text message the link sent the relay, past screen output.
async fn text_from_host(relay: &mut WebSocketStream<TcpStream>) -> anyhow::Result<HostMessage> {
    loop {
        let message = tokio::time::timeout(Duration::from_secs(5), relay.next())
            .await?
            .context("the link closed")??;
        if let Message::Text(text) = message {
            return Ok(serde_json::from_str(&text)?);
        }
    }
}

/// The next lease end the link is told about, within `PAST_LEASE` of
/// the paused clock; `None` when none comes.
async fn lease_end(events: &mut mpsc::Receiver<Event>) -> Option<u64> {
    loop {
        match tokio::time::timeout(Duration::from_millis(10), events.recv()).await {
            Ok(Some(Event::LeaseEnd { lease })) => return Some(lease),
            Ok(Some(_)) => {},
            Ok(None) | Err(_) => return None,
        }
    }
}

/// The mode key's bypass ends after the lease, back to the mode before
/// it, and the relay hears it; guest keys are then asked again.
#[tokio::test]
async fn bypass_from_the_mode_key_ends() -> anyhow::Result<()> {
    let (mut link, mut sent) = fake_link(Mode::Auto).await?;
    let (surface, mut asked, mut notes, _live) = crate::surface::tests::live_channel();
    let supervisor = Supervisor::new(vec![surface]);
    let (events_tx, mut events) = mpsc::channel(8);
    let (typed, pty) = std::sync::mpsc::channel();
    let sink = Sink::Pty(typed);

    tokio::time::pause();
    link.on_event(Event::CycleMode, &events_tx, &sink, &supervisor)
        .await?;
    assert_eq!(link.rights.share_mode(), Mode::Bypass);
    let note = notes.recv().await.context("no note")?;
    assert_eq!(
        note.text,
        "guests are now in mode bypass for 10 min, then auto"
    );
    pass(PAST_LEASE).await;
    let lease = lease_end(&mut events)
        .await
        .context("the bypass never ended")?;
    link.on_event(Event::LeaseEnd { lease }, &events_tx, &sink, &supervisor)
        .await?;
    tokio::time::resume();
    assert_eq!(link.rights.share_mode(), Mode::Auto);
    let messages = sent_so_far(&mut link, &mut sent, &events_tx, &supervisor).await?;
    assert_eq!(
        messages,
        [
            HostMessage::SetMode { mode: Mode::Bypass },
            HostMessage::SetMode { mode: Mode::Auto },
        ]
    );
    while notes.try_recv().is_ok() {}

    let input = RelayMessage::Input {
        request_id: 9,
        input: keys(),
        guest: Some(alex()),
    };
    let ledger = Ledger::new(Cap::default());
    link.on_relay(input, &events_tx, &sink, &supervisor, &ledger)
        .await?;
    let question = tokio::time::timeout(Duration::from_secs(5), asked.recv())
        .await?
        .context("keys were not asked")?;
    let _ = question.reply.send(Answer::Deny);
    let done = tokio::time::timeout(Duration::from_secs(5), events.recv()).await?;
    assert!(matches!(
        done,
        Some(Event::Done {
            request_id: 9,
            outcome: Outcome::Denied,
            ..
        })
    ));
    assert!(pty.try_recv().is_err(), "nothing typed");
    Ok(())
}

/// A share opened in bypass ends it too, back to read-only, through the
/// real `open` and `Link::run`.
#[tokio::test]
async fn bypass_as_the_starting_mode_ends() -> anyhow::Result<()> {
    let (link, mut relay) = fake_relay().await?;
    assert_eq!(link.rights.share_mode(), Mode::Bypass);
    let (surface, _asked, _notes, _live) = crate::surface::tests::live_channel();
    let (events_tx, events) = mpsc::channel(8);
    let (typed, pty) = std::sync::mpsc::channel();
    tokio::time::pause();
    let run = tokio::spawn(link.run(
        events,
        events_tx.clone(),
        Sink::Pty(typed),
        Supervisor::new(vec![surface]),
        Ledger::new(Cap::default()),
    ));
    pass(PAST_LEASE).await;
    tokio::time::resume();
    let set = loop {
        if let HostMessage::SetMode { mode } = text_from_host(&mut relay).await? {
            break mode;
        }
    };
    assert_eq!(set, Mode::ReadOnly);
    let input = RelayMessage::Input {
        request_id: 9,
        input: keys(),
        guest: Some(alex()),
    };
    relay
        .send(Message::Text(serde_json::to_string(&input)?.into()))
        .await?;
    let outcome = loop {
        if let HostMessage::Done {
            request_id: 9,
            outcome,
            ..
        } = text_from_host(&mut relay).await?
        {
            break outcome;
        }
    };
    assert_eq!(outcome, Outcome::NotAllowed);
    assert!(pty.try_recv().is_err(), "nothing typed");
    events_tx.send(Event::Stop).await?;
    run.await??;
    Ok(())
}

/// Bypass, read-only, bypass again: the first bypass's timer ends
/// nothing, and the second goes back to read-only, the mode chosen last,
/// not to the mode before the first.
#[tokio::test]
async fn an_old_bypass_timer_ends_nothing() -> anyhow::Result<()> {
    let (mut link, _sent) = fake_link(Mode::Auto).await?;
    let supervisor = Supervisor::default();
    let (events_tx, mut events) = mpsc::channel(8);
    let sink = Sink::Inbox(crate::inbox::Inbox::default());

    tokio::time::pause();
    let set = |mode| Event::SetMode(mode);
    link.on_event(set(Mode::Bypass), &events_tx, &sink, &supervisor)
        .await?;
    pass(Duration::from_secs(60)).await;
    link.on_event(set(Mode::ReadOnly), &events_tx, &sink, &supervisor)
        .await?;
    pass(Duration::from_secs(60)).await;
    link.on_event(set(Mode::Bypass), &events_tx, &sink, &supervisor)
        .await?;
    // The first bypass's time is up, inside the second.
    pass(Duration::from_secs(8 * 60 + 1)).await;
    let first = lease_end(&mut events).await.context("no first lease end")?;
    link.on_event(
        Event::LeaseEnd { lease: first },
        &events_tx,
        &sink,
        &supervisor,
    )
    .await?;
    assert_eq!(link.rights.share_mode(), Mode::Bypass, "inside the second");
    pass(Duration::from_secs(2 * 60)).await;
    let second = lease_end(&mut events)
        .await
        .context("no second lease end")?;
    link.on_event(
        Event::LeaseEnd { lease: second },
        &events_tx,
        &sink,
        &supervisor,
    )
    .await?;
    assert_eq!(link.rights.share_mode(), Mode::ReadOnly);
    // Leaving bypass by the mode key: its timer ends nothing either.
    link.on_event(set(Mode::Bypass), &events_tx, &sink, &supervisor)
        .await?;
    link.on_event(Event::CycleMode, &events_tx, &sink, &supervisor)
        .await?;
    link.on_event(set(Mode::Ask), &events_tx, &sink, &supervisor)
        .await?;
    pass(PAST_LEASE).await;
    let third = lease_end(&mut events).await.context("no third lease end")?;
    link.on_event(
        Event::LeaseEnd { lease: third },
        &events_tx,
        &sink,
        &supervisor,
    )
    .await?;
    assert_eq!(link.rights.share_mode(), Mode::Ask);
    Ok(())
}

/// Setting the share to the mode it already has takes back a guest's own
/// higher mode, as a lower one does, and tells the relay.
#[tokio::test]
async fn the_same_mode_takes_guest_modes_back() -> anyhow::Result<()> {
    let (mut link, mut sent) = fake_link(Mode::ReadOnly).await?;
    let supervisor = Supervisor::default();
    let (events_tx, _events) = mpsc::channel(8);
    let sink = Sink::Inbox(crate::inbox::Inbox::default());
    let now = Instant::now();
    link.rights.grant("g1", Mode::Auto, None, now);
    assert_eq!(link.rights.mode_of(Some(&alex()), now), Mode::Auto);
    link.on_event(
        Event::SetMode(Mode::ReadOnly),
        &events_tx,
        &sink,
        &supervisor,
    )
    .await?;
    assert_eq!(link.rights.mode_of(Some(&alex()), now), Mode::ReadOnly);
    let messages = sent_so_far(&mut link, &mut sent, &events_tx, &supervisor).await?;
    assert_eq!(
        messages,
        [
            HostMessage::SetMode {
                mode: Mode::ReadOnly
            },
            HostMessage::GuestMode {
                guest: "g1".into(),
                mode: None
            },
        ]
    );
    Ok(())
}
