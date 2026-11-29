//! Server-sent events for the web pages: the page's whole state as one
//! JSON event whenever something changes, and at least every few seconds.

use std::{convert::Infallible, time::Duration};

use axum::response::sse::{Event, KeepAlive, Sse};
use futures_util::{Stream, stream};
use tokio::sync::watch;

/// Longest wait between two states, so ages and the expiry stay current
/// and a kicked or revoked page notices.
const HEARTBEAT: Duration = Duration::from_secs(10);

/// How often an idle stream sends a comment.
const KEEP_ALIVE: Duration = Duration::from_secs(4);

/// After a change, let a burst of output settle, so a redraw is one event.
const SETTLE: Duration = Duration::from_millis(200);

/// What to send next.
pub(crate) enum Step {
    /// The page's state, as JSON.
    State(String),
    /// The page must stop: say why, then close.
    End(&'static str),
}

/// What wakes a stream: a change counter, and maybe a second one.
pub(crate) struct Wakes {
    pub(crate) first: watch::Receiver<u64>,
    pub(crate) second: Option<watch::Receiver<u64>>,
}

impl Wakes {
    async fn next(&mut self) {
        let second = async {
            match self.second.as_mut() {
                Some(rx) => rx.changed().await,
                None => std::future::pending().await,
            }
        };
        let woke = tokio::time::timeout(HEARTBEAT, async {
            tokio::select! {
                result = self.first.changed() => result,
                result = second => result,
            }
        })
        .await;
        match woke {
            // A closed counter will not change again: keep the heartbeat.
            Ok(Err(_)) => tokio::time::sleep(HEARTBEAT).await,
            Ok(Ok(())) => tokio::time::sleep(SETTLE).await,
            Err(_) => {},
        }
    }
}

enum Phase {
    First,
    Running,
    Done,
}

/// A stream of `step(state)` results: one at once, then one per wake,
/// until a step ends it. `state` is dropped when the page goes away, so
/// its `Drop` can release what the page held.
pub(crate) fn sse<S, F>(
    state: S,
    wakes: Wakes,
    step: F,
) -> Sse<impl Stream<Item = Result<Event, Infallible>>>
where
    S: Send + 'static,
    F: Fn(&mut S) -> Step + Send + 'static,
{
    let events = stream::unfold(
        (state, wakes, step, Phase::First),
        |(mut state, mut wakes, step, phase)| async move {
            match phase {
                Phase::Done => return None,
                Phase::Running => wakes.next().await,
                Phase::First => {},
            }
            let (event, phase) = match step(&mut state) {
                Step::State(json) => (Event::default().event("state").data(json), Phase::Running),
                Step::End(why) => (Event::default().event("end").data(why), Phase::Done),
            };
            Some((Ok(event), (state, wakes, step, phase)))
        },
    );
    // Frequent comments, so a page that went away frees its slot (and the
    // host stops counting it) within seconds.
    Sse::new(events).keep_alive(KeepAlive::new().interval(KEEP_ALIVE))
}
