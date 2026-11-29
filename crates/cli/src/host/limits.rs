//! The host link's side of guest rights (`crate::rights`): refusing on
//! the host's own limits and rules, and giving guests modes of their own.

use std::time::{Duration, Instant};

use tma_protocol::{
    Mode,
    guest::Guest,
    wire::{Delivery, HostMessage, Outcome, Refusal},
};
use tokio::sync::mpsc;

use super::{Event, Link};
use crate::{guests, rights, surface::Supervisor};

impl Link {
    /// Refuse on one of the host's own limits or rules, saying which.
    pub(super) async fn refuse(&mut self, request_id: u64, refusal: Refusal) -> anyhow::Result<()> {
        self.conn
            .send(&HostMessage::Done {
                request_id,
                outcome: Outcome::NotAllowed,
                delivery: Delivery::Session,
                refusal: Some(refusal),
            })
            .await
    }

    /// Input a rule or budget refused: the person is told, the guest hears
    /// which.
    pub(super) async fn refused(
        &mut self,
        request_id: u64,
        guest: Option<&Guest>,
        refusal: Refusal,
        supervisor: &Supervisor,
    ) -> anyhow::Result<()> {
        supervisor.note(format!(
            "refused {}'s input: {}",
            guests::who(guest),
            rights::describe_refusal(&refusal)
        ));
        self.refuse(request_id, refusal).await
    }

    /// A guest went over its requests a minute: refused, and the person
    /// told once a minute rather than for every request of a flood.
    pub(super) async fn over_rate(
        &mut self,
        request_id: u64,
        guest: Option<&Guest>,
        over: rights::Over,
        supervisor: &Supervisor,
    ) -> anyhow::Result<()> {
        if over.tell_host {
            supervisor.note(format!(
                "refusing {}'s requests for now: over {}",
                guests::who(guest),
                rights::describe_refusal(&over.refusal)
            ));
        }
        self.refuse(request_id, over.refusal).await
    }

    /// A reviewer went over its requests a minute: its note is dropped
    /// (a note has no answer to refuse), and the person told once a minute.
    pub(super) fn review_over_rate(
        &self,
        guest: Option<&Guest>,
        over: &rights::Over,
        supervisor: &Supervisor,
    ) {
        if over.tell_host {
            supervisor.note(format!(
                "dropping {}'s review notes for now: over {}",
                guests::who(guest),
                rights::describe_refusal(&over.refusal)
            ));
        }
    }

    /// Give a guest a mode of its own, or take it back, and tell the relay
    /// so it refuses early by the same mode. A time-boxed mode ends by
    /// itself, back to the share's mode.
    pub(super) async fn guest_mode(
        &mut self,
        guest: String,
        who: String,
        mode: Option<Mode>,
        lasting: Option<Duration>,
        events_tx: &mpsc::Sender<Event>,
        supervisor: &Supervisor,
    ) -> anyhow::Result<()> {
        let Some(mode) = mode else {
            self.rights.clear(&guest);
            self.conn
                .send(&HostMessage::GuestMode { guest, mode: None })
                .await?;
            let share = self.rights.share_mode();
            supervisor.note(format!("{who} is back to the share's mode, {share}"));
            return Ok(());
        };
        let lease = self.rights.grant(&guest, mode, lasting, Instant::now());
        self.conn
            .send(&HostMessage::GuestMode {
                guest: guest.clone(),
                mode: Some(mode),
            })
            .await?;
        let until = match lasting {
            Some(lasting) => format!(" for {} min", lasting.as_secs().div_ceil(60)),
            None => String::new(),
        };
        supervisor.note(format!("{who} now has mode {mode} of its own{until}"));
        if let Some(lasting) = lasting {
            let events_tx = events_tx.clone();
            tokio::spawn(async move {
                tokio::time::sleep(lasting).await;
                let _ = events_tx
                    .send(Event::GuestLeaseEnd { guest, who, lease })
                    .await;
            });
        }
        Ok(())
    }

    /// A guest's own mode ran out: back to the share's, unless it was
    /// replaced since.
    pub(super) async fn guest_lease_end(
        &mut self,
        guest: String,
        who: &str,
        lease: u64,
        supervisor: &Supervisor,
    ) -> anyhow::Result<()> {
        if self.rights.expire(&guest, lease) {
            self.conn
                .send(&HostMessage::GuestMode { guest, mode: None })
                .await?;
            let share = self.rights.share_mode();
            supervisor.note(format!(
                "{who}'s own mode ran out: it is back to the share's, {share}"
            ));
        }
        Ok(())
    }
}
