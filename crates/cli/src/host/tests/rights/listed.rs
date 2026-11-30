//! A guest the relay dropped without the host hearing it leave (its
//! notice lost to a full queue) is forgotten at the next guest list, so
//! ids never pile up until later guests share one count.

use super::*;

fn status(guest: Guest) -> GuestStatus {
    GuestStatus {
        guest,
        joined_secs: 1,
        idle_secs: 1,
    }
}

#[tokio::test]
async fn guests_missing_from_a_list_are_forgotten() -> anyhow::Result<()> {
    let (mut link, _sent) = fake_link(Mode::Auto).await?;
    let supervisor = Supervisor::default();
    let (events_tx, _events) = mpsc::channel(8);
    let sink = Sink::Inbox(crate::inbox::Inbox::default());
    let ledger = Ledger::new(Cap::default());
    let now = Instant::now();
    link.rights.request(Some(&alex()), now).ok();
    link.rights.request(Some(&bo()), now).ok();
    let (reply, listed) = oneshot::channel();
    link.on_event(Event::ListGuests(reply), &events_tx, &sink, &supervisor)
        .await?;
    // Joined after the list was asked: not on it, and still counted.
    let late = Guest {
        id: "g3".into(),
        ..bo()
    };
    link.rights.request(Some(&late), now).ok();
    let guests = RelayMessage::Guests {
        guests: vec![status(bo())],
    };
    link.on_relay(guests, &events_tx, &sink, &supervisor, &ledger)
        .await?;
    assert_eq!(listed.await?.len(), 1);
    assert_eq!(link.rights.counted(), ["g2", "g3"]);
    Ok(())
}
