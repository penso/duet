//! A per-session change sequence that guests wait on instead of polling.
//!
//! Every screen output, resize, conversation update, mode change, guest
//! note, and room message bumps the sequence. `wait_for_change` returns as soon as it moves
//! past what the guest last saw, or when its timeout runs out.

use std::time::Duration;

use serde::Serialize;
use tokio::sync::watch;

/// Guests waiting on one session at once; more are refused, not queued.
pub(crate) const MAX_WAITERS: usize = 8;

/// How long `wait_for_change` waits by default, and at most.
pub(crate) const DEFAULT_WAIT: Duration = Duration::from_secs(30);
pub(crate) const MAX_WAIT: Duration = Duration::from_secs(60);

/// After a change wakes a waiter, how long to let a burst of output (a
/// redraw, a spinner) settle before answering, so one change is one wake.
const SETTLE: Duration = Duration::from_millis(150);

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Change {
    Screen,
    Size,
    Conversation,
    Mode,
    GuestNote,
    /// A room message was posted, or the host opened or closed the room.
    Room,
    /// The host left or the session expired: nothing will change again.
    Ended,
}

const KINDS: [Change; 7] = [
    Change::Screen,
    Change::Size,
    Change::Conversation,
    Change::Mode,
    Change::GuestNote,
    Change::Room,
    Change::Ended,
];

/// The sequence, and when each kind of change last happened in it.
#[derive(Clone, Copy, Debug, Default)]
struct Seqs {
    seq: u64,
    last: [u64; KINDS.len()],
}

impl Seqs {
    fn changed_since(&self, since: u64) -> Vec<Change> {
        KINDS
            .into_iter()
            .zip(self.last)
            .filter(|&(_, at)| at > since)
            .map(|(kind, _)| kind)
            .collect()
    }

    fn ended(&self) -> bool {
        self.last[Change::Ended as usize] > 0
    }
}

pub(crate) struct Changes {
    tx: watch::Sender<Seqs>,
    /// The same sequence for web pages, which are not counted as waiters.
    feed: watch::Sender<u64>,
}

/// Too many guests are already waiting on this session.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct TooManyWaiters;

/// What `wait_for_change` answers.
#[derive(Debug, Serialize)]
pub(crate) struct Report {
    pub(crate) seq: u64,
    pub(crate) changed: Vec<Change>,
    pub(crate) timed_out: bool,
}

impl Default for Changes {
    fn default() -> Self {
        Self {
            tx: watch::Sender::new(Seqs::default()),
            feed: watch::Sender::new(0),
        }
    }
}

impl Changes {
    pub(crate) fn bump(&self, change: Change) {
        self.tx.send_modify(|seqs| {
            seqs.seq += 1;
            seqs.last[change as usize] = seqs.seq;
        });
        self.feed.send_replace(self.seq());
    }

    /// A receiver that wakes on every change, for web pages; they are
    /// bounded by the guest list, not by [`MAX_WAITERS`].
    pub(crate) fn feed(&self) -> watch::Receiver<u64> {
        self.feed.subscribe()
    }

    /// Whether the session ended: nothing will change again.
    pub(crate) fn ended(&self) -> bool {
        self.tx.borrow().ended()
    }

    pub(crate) fn seq(&self) -> u64 {
        self.tx.borrow().seq
    }

    /// A slot to wait in. Only waiters hold receivers, so their count is
    /// the receiver count; call it under the session lock so it cannot race.
    pub(crate) fn waiter(&self) -> Result<Waiter, TooManyWaiters> {
        if self.tx.receiver_count() >= MAX_WAITERS {
            return Err(TooManyWaiters);
        }
        Ok(Waiter(self.tx.subscribe()))
    }
}

pub(crate) struct Waiter(watch::Receiver<Seqs>);

impl Waiter {
    /// Wait until the sequence differs from `since` (a guest that is ahead,
    /// say after a relay restart, gets the current value back at once).
    pub(crate) async fn wait(mut self, since: u64, timeout: Duration) -> Report {
        let moved = |seqs: &Seqs| seqs.seq != since || seqs.ended();
        let already = moved(&self.0.borrow_and_update());
        let timed_out = if already {
            false
        } else {
            // A closed channel cannot happen while this session is borrowed,
            // and would mean nothing more changes: answer either way.
            let woke = tokio::time::timeout(timeout, self.0.wait_for(moved))
                .await
                .is_ok();
            if woke {
                tokio::time::sleep(SETTLE).await;
            }
            !woke
        };
        let seqs = *self.0.borrow();
        Report {
            seq: seqs.seq,
            changed: seqs.changed_since(since),
            timed_out,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn returns_at_once_when_behind() {
        let changes = Changes::default();
        changes.bump(Change::Screen);
        changes.bump(Change::Mode);
        let waiter = changes.waiter().unwrap_or_else(|_| unreachable!());
        let report = waiter.wait(1, Duration::from_secs(5)).await;
        assert_eq!(report.seq, 2);
        assert_eq!(report.changed, [Change::Mode]);
        assert!(!report.timed_out);
    }

    #[tokio::test]
    async fn times_out_without_changes() {
        let changes = Changes::default();
        let waiter = changes.waiter().unwrap_or_else(|_| unreachable!());
        let report = waiter.wait(0, Duration::from_millis(20)).await;
        assert!(report.timed_out);
        assert!(report.changed.is_empty());
    }

    #[tokio::test]
    async fn wakes_on_a_change() {
        let changes = std::sync::Arc::new(Changes::default());
        let waiter = changes.waiter().unwrap_or_else(|_| unreachable!());
        let task = tokio::spawn(waiter.wait(0, Duration::from_secs(5)));
        tokio::time::sleep(Duration::from_millis(20)).await;
        changes.bump(Change::Conversation);
        let report = task.await.unwrap_or_else(|_| unreachable!());
        assert_eq!((report.seq, report.timed_out), (1, false));
        assert_eq!(report.changed, [Change::Conversation]);
    }

    #[tokio::test]
    async fn an_ended_session_never_blocks() {
        let changes = Changes::default();
        changes.bump(Change::Ended);
        let waiter = changes.waiter().unwrap_or_else(|_| unreachable!());
        let report = waiter.wait(1, Duration::from_secs(5)).await;
        assert!(!report.timed_out);
    }

    #[test]
    fn waiters_are_bounded() {
        let changes = Changes::default();
        let held: Vec<_> = (0..MAX_WAITERS)
            .filter_map(|_| changes.waiter().ok())
            .collect();
        assert_eq!(held.len(), MAX_WAITERS);
        assert_eq!(changes.waiter().err(), Some(TooManyWaiters));
        drop(held);
        assert!(changes.waiter().is_ok());
    }
}
