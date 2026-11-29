//! A per-session change sequence that guests wait on instead of polling.
//!
//! Every screen output, resize, conversation update, mode change, guest
//! note, and room message bumps the sequence. `wait_for_change` returns as soon as it moves
//! past what the guest last saw, or when its timeout runs out.
//!
//! A guest can also wait for a turn's end (`wait_for_change { turn: true }`,
//! what a reviewer does): for a conversation, the host says when its agent
//! goes from working to idle ([`Change::TurnEnded`]); for a screen, which
//! says no such thing, it is a guess: the screen changed, then stayed still
//! for [`QUIET`].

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

/// How long a screen must stay still after changing to count as a turn's
/// end, for screens: a guess, since an agent can think silently longer.
pub(crate) const QUIET: Duration = Duration::from_secs(3);

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Change {
    Screen,
    Size,
    Conversation,
    Mode,
    GuestNote,
    /// The host offered a handoff (`take_handoff`).
    Handoff,
    /// A room message was posted, or the host opened or closed the room.
    Room,
    /// The host's agent finished a turn: it went from working to idle.
    TurnEnded,
    /// The host left or the session expired: nothing will change again.
    Ended,
}

const KINDS: [Change; 9] = [
    Change::Screen,
    Change::Size,
    Change::Conversation,
    Change::Mode,
    Change::GuestNote,
    Change::Handoff,
    Change::Room,
    Change::TurnEnded,
    Change::Ended,
];

/// The sequence, and when each kind of change last happened in it.
#[derive(Clone, Copy, Debug, Default)]
struct Seqs {
    seq: u64,
    last: [u64; KINDS.len()],
    /// Turns ended so far.
    turns: u64,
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

    fn at(&self, change: Change) -> u64 {
        self.last[change as usize]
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
            if change == Change::TurnEnded {
                seqs.turns += 1;
            }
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

    /// Turns ended so far.
    #[cfg(test)]
    pub(crate) fn turns(&self) -> u64 {
        self.tx.borrow().turns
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

/// What a guest waits for: any change, or a turn's end.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Until {
    Change,
    /// The host's word that a turn ended.
    TurnEnded,
    /// The screen changed after `since`, then stayed still for `QUIET`.
    ScreenQuiet {
        quiet: Duration,
    },
}

impl Waiter {
    /// Wait for `until`; [`Until::Change`] is [`Waiter::wait`]. A turn
    /// wait reports `turn_ended` among the changes when it saw one.
    pub(crate) async fn wait_until(self, until: Until, since: u64, timeout: Duration) -> Report {
        match until {
            Until::Change => self.wait(since, timeout).await,
            Until::TurnEnded => self.wait_turn(since, timeout).await,
            Until::ScreenQuiet { quiet } => self.wait_quiet(since, timeout, quiet).await,
        }
    }

    async fn wait_turn(mut self, since: u64, timeout: Duration) -> Report {
        let done = |seqs: &Seqs| seqs.at(Change::TurnEnded) > since || seqs.ended();
        let woke = tokio::time::timeout(timeout, self.0.wait_for(done))
            .await
            .is_ok_and(|seen| seen.is_ok());
        let seqs = *self.0.borrow();
        Report {
            seq: seqs.seq,
            changed: seqs.changed_since(since),
            timed_out: !woke,
        }
    }

    async fn wait_quiet(mut self, since: u64, timeout: Duration, quiet: Duration) -> Report {
        let deadline = tokio::time::Instant::now() + timeout;
        let screen = |seqs: &Seqs| seqs.at(Change::Screen) > since || seqs.ended();
        let mut quiet_seen = false;
        if tokio::time::timeout_at(deadline, self.0.wait_for(screen))
            .await
            .is_ok_and(|seen| seen.is_ok())
        {
            // Then still for `quiet` after the last change, within the
            // deadline; a session that ends stops the wait.
            loop {
                if self.0.borrow_and_update().ended() {
                    break;
                }
                let until = tokio::time::Instant::now() + quiet;
                match tokio::time::timeout_at(until.min(deadline), self.0.changed()).await {
                    Ok(Ok(())) => {},
                    Ok(Err(_)) => break,
                    Err(_) => {
                        quiet_seen = until <= deadline;
                        break;
                    },
                }
            }
        }
        let seqs = *self.0.borrow();
        let mut changed = seqs.changed_since(since);
        if quiet_seen && !changed.contains(&Change::TurnEnded) {
            changed.push(Change::TurnEnded);
        }
        Report {
            seq: seqs.seq,
            timed_out: !quiet_seen && !seqs.ended(),
            changed,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// One sequence: a turn's end advances #17's web feed like any change,
    /// and waiters and pages agree on the number.
    #[test]
    fn turns_and_the_web_feed_share_one_sequence() {
        let changes = Changes::default();
        let feed = changes.feed();
        changes.bump(Change::Conversation);
        changes.bump(Change::TurnEnded);
        assert_eq!(*feed.borrow(), 2);
        assert_eq!(changes.seq(), 2);
    }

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

    const MS: Duration = Duration::from_millis(1);

    #[tokio::test]
    async fn a_turn_wait_skips_other_changes() {
        let changes = std::sync::Arc::new(Changes::default());
        let waiter = changes.waiter().unwrap_or_else(|_| unreachable!());
        let task = tokio::spawn(waiter.wait_until(Until::TurnEnded, 0, Duration::from_secs(30)));
        tokio::time::sleep(20 * MS).await;
        changes.bump(Change::Conversation);
        tokio::time::sleep(100 * MS).await;
        assert!(!task.is_finished(), "a conversation update is not a turn");
        changes.bump(Change::TurnEnded);
        let report = task.await.unwrap_or_else(|_| unreachable!());
        assert!(!report.timed_out);
        assert_eq!(report.changed, [Change::Conversation, Change::TurnEnded]);
    }

    #[tokio::test]
    async fn a_screen_turn_ends_once_the_screen_is_still() {
        let changes = std::sync::Arc::new(Changes::default());
        let waiter = changes.waiter().unwrap_or_else(|_| unreachable!());
        let quiet = Until::ScreenQuiet { quiet: 200 * MS };
        let task = tokio::spawn(waiter.wait_until(quiet, 0, Duration::from_secs(30)));
        for _ in 0..5 {
            tokio::time::sleep(50 * MS).await;
            changes.bump(Change::Screen);
        }
        tokio::time::sleep(50 * MS).await;
        assert!(!task.is_finished(), "still drawing");
        let report = task.await.unwrap_or_else(|_| unreachable!());
        assert!(!report.timed_out);
        assert_eq!(report.seq, 5);
        assert_eq!(report.changed, [Change::Screen, Change::TurnEnded]);
    }

    #[tokio::test]
    async fn a_busy_or_silent_screen_times_out() {
        let changes = std::sync::Arc::new(Changes::default());
        let quiet = Until::ScreenQuiet { quiet: 200 * MS };
        let silent = changes.waiter().unwrap_or_else(|_| unreachable!());
        let report = silent.wait_until(quiet, 0, 100 * MS).await;
        assert!(report.timed_out && report.changed.is_empty());
        let busy = changes.waiter().unwrap_or_else(|_| unreachable!());
        let task = tokio::spawn(busy.wait_until(quiet, 0, 400 * MS));
        for _ in 0..12 {
            tokio::time::sleep(50 * MS).await;
            changes.bump(Change::Screen);
        }
        let report = task.await.unwrap_or_else(|_| unreachable!());
        assert!(report.timed_out);
        assert!(!report.changed.contains(&Change::TurnEnded));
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
