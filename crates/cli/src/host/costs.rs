//! The host's side of guests' usage: reporting it to the relay and the
//! supervisor, and refusing a guest past its cap (see `crate::usage`).

use duet_protocol::{
    guest::Guest,
    usage::GuestUsage,
    wire::{HostMessage, Outcome},
};

use super::{Event, Link, Route};
use crate::{surface::Supervisor, usage::Ledger};

impl Link {
    /// Tell the relay what guests' prompts cost so far, for their own
    /// `session_info`, and the supervisor when one reaches its cap.
    pub(super) async fn report_usage(
        &mut self,
        ledger: &Ledger,
        supervisor: &Supervisor,
    ) -> anyhow::Result<()> {
        for change in ledger.take_changes() {
            self.conn
                .send(&HostMessage::Usage {
                    guest: change.guest,
                    usage: change.usage,
                })
                .await?;
            // Through `note`, so a recording keeps them too.
            if change.lost {
                let note = format!(
                    "duet could not find the turn of a prompt from {}: what its prompts spend is \
                     unknown from now on, and a cap refuses it",
                    change.who
                );
                self.note(note, supervisor).await;
            }
            if change.reached {
                let note = format!(
                    "{} reached its cap ({}): its prompts are refused from now on",
                    change.who,
                    change.usage.describe()
                );
                self.note(note, supervisor).await;
            }
        }
        Ok(())
    }

    /// Refuse input from a guest past its cap. The relay hears its usage
    /// first, so it tells the guest why; the supervisor is told too.
    pub(super) async fn refuse_for_cap(
        &mut self,
        request_id: u64,
        guest: Option<String>,
        usage: GuestUsage,
        note: String,
        supervisor: &Supervisor,
    ) -> anyhow::Result<()> {
        if let Some(guest) = guest {
            self.conn.send(&HostMessage::Usage { guest, usage }).await?;
        }
        self.note(note, supervisor).await;
        self.done(request_id, Outcome::NotAllowed, supervisor).await
    }
}

impl Route {
    /// Refused for its cap: the link tells the relay the
    /// guest's usage, then refuses, and notes it.
    pub(super) async fn refuse_for_cap(
        &self,
        request_id: u64,
        guest: Option<Guest>,
        usage: GuestUsage,
        note: String,
    ) {
        let refused = Event::CapRefused {
            request_id,
            guest: guest.map(|guest| guest.id),
            usage,
            note,
        };
        let _ = self.events.send(refused).await;
    }
}

/// The note when a guest leaves: with its usage, and a warning when it
/// leaves at its cap, since it can rejoin with a new budget.
pub(super) fn left(ledger: &Ledger, id: &str) -> String {
    match ledger.describe(id) {
        Some(usage) if ledger.at_cap(id) => format!(
            "left at its cap ({usage}); it can rejoin as a new guest with a new budget until \
             you lock the share"
        ),
        Some(usage) => format!("left ({usage})"),
        None => "left".to_owned(),
    }
}
