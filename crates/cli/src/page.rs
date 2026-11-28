//! The host page: a private web page the relay serves at the host link,
//! where the person sees guest requests and allows or denies them from any
//! browser, a phone included.
//!
//! It is a [`Surface`] while a page is open and in front of someone (the
//! page closes its stream when hidden, and the relay reports
//! `PagePresence`). It asks before any other surface then: the person
//! opened it to answer there. Questions carry the whole request, escaped
//! as everywhere else; an answer within [`ARM_AFTER`] of the question is
//! ignored, like keys that early in the approval bar, and only the answer
//! to a question still open counts. A delivery note counts as shown only
//! once a visible page says it drew it.
//!
//! The relay serves the page, so it could answer in the person's place:
//! the host page trusts the relay as the person trusts it with the session.
//! End-to-end shares have no relay page.

use std::{
    collections::HashMap,
    sync::{
        Arc, Mutex, MutexGuard,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

use futures_util::future::BoxFuture;
use tma_protocol::{visibility::Reach, wire::HostMessage};
use tokio::sync::{mpsc, oneshot};

use crate::{
    host::Answer,
    surface::{Asked, Surface},
};

/// Answers this soon after a question was sent are not the person's.
const ARM_AFTER: Duration = Duration::from_millis(600);

/// How long a question waits, under the relay's two minutes.
const ASK_TIMEOUT: Duration = Duration::from_secs(110);

/// How long a visible page has to say it drew a delivery note.
const SEEN_TIMEOUT: Duration = Duration::from_secs(3);

/// Messages for the relay waiting to go out.
const QUEUE: usize = 64;

#[derive(Default)]
struct Waiting {
    next: u64,
    asks: HashMap<u64, (Instant, oneshot::Sender<Answer>)>,
    shows: HashMap<u64, oneshot::Sender<bool>>,
}

struct Inner {
    open: AtomicBool,
    out: mpsc::Sender<HostMessage>,
    waiting: Mutex<Waiting>,
}

/// The host page, shared by the link (which feeds it the relay's
/// messages) and the supervisor (which asks it).
#[derive(Clone)]
pub(crate) struct Page(Arc<Inner>);

impl Page {
    /// A page, and what it sends the relay.
    pub(crate) fn new() -> (Self, mpsc::Receiver<HostMessage>) {
        let (out, rx) = mpsc::channel(QUEUE);
        let inner = Inner {
            open: AtomicBool::new(false),
            out,
            waiting: Mutex::default(),
        };
        (Self(Arc::new(inner)), rx)
    }

    fn waiting(&self) -> MutexGuard<'_, Waiting> {
        self.0
            .waiting
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn send(&self, message: HostMessage) -> bool {
        self.0.out.try_send(message).is_ok()
    }

    /// Whether a page is open and visible somewhere, as the relay says.
    pub(crate) fn set_open(&self, open: bool) {
        self.0.open.store(open, Ordering::Relaxed);
    }

    /// The page answered question `id`. Unknown, closed, and too early
    /// answers are ignored: the question stays open.
    pub(crate) fn answered(&self, id: u64, allow: bool) {
        let mut waiting = self.waiting();
        let armed = waiting
            .asks
            .get(&id)
            .is_some_and(|(asked, _)| asked.elapsed() >= ARM_AFTER);
        if !armed {
            return;
        }
        if let Some((_, reply)) = waiting.asks.remove(&id) {
            let _ = reply.send(if allow { Answer::Once } else { Answer::Deny });
        }
    }

    /// A visible page drew delivery note `id`.
    pub(crate) fn seen(&self, id: u64) {
        if let Some(reply) = self.waiting().shows.remove(&id) {
            let _ = reply.send(true);
        }
    }

    fn next_id(&self) -> u64 {
        let mut waiting = self.waiting();
        waiting.next += 1;
        waiting.next
    }
}

impl Surface for Page {
    fn reach(&self) -> Reach {
        let open = self.0.open.load(Ordering::Relaxed);
        Reach {
            shows: open,
            asks: open,
        }
    }

    /// Notes go to the page even while closed: it shows the recent ones
    /// when opened.
    fn show(&self, text: &str) {
        self.send(HostMessage::PageNote {
            text: text.to_owned(),
            confirm: None,
        });
    }

    fn show_input(&self, text: &str) -> BoxFuture<'static, bool> {
        if !self.reach().shows {
            return Box::pin(async { false });
        }
        let id = self.next_id();
        let (reply, shown) = oneshot::channel();
        self.waiting().shows.insert(id, reply);
        let sent = self.send(HostMessage::PageNote {
            text: text.to_owned(),
            confirm: Some(id),
        });
        let page = self.clone();
        Box::pin(async move {
            let shown = sent
                && matches!(
                    tokio::time::timeout(SEEN_TIMEOUT, shown).await,
                    Ok(Ok(true))
                );
            page.waiting().shows.remove(&id);
            shown
        })
    }

    fn ask(&self, asked: &Asked) -> BoxFuture<'static, Answer> {
        let Some(text) = asked.line() else {
            return Box::pin(async { Answer::Unavailable });
        };
        if !self.reach().asks {
            return Box::pin(async { Answer::Unavailable });
        }
        let id = self.next_id();
        let (reply, answer) = oneshot::channel();
        self.waiting().asks.insert(id, (Instant::now(), reply));
        let sent = self.send(HostMessage::PageAsk {
            id,
            who: asked.who.clone(),
            text,
        });
        let page = self.clone();
        Box::pin(async move {
            let answer = match sent {
                true => match tokio::time::timeout(ASK_TIMEOUT, answer).await {
                    Ok(Ok(answer)) => answer,
                    _ => Answer::Unavailable,
                },
                false => Answer::Unavailable,
            };
            page.waiting().asks.remove(&id);
            // Answered or given up: either way, off the page.
            page.send(HostMessage::PageForget { id });
            answer
        })
    }
}

#[cfg(test)]
mod tests {
    use tma_protocol::{Input, Mode};

    use super::*;
    use crate::surface::Request;

    fn asked() -> Asked {
        Asked {
            who: "guest Bob (codex, g2)".into(),
            request: Request::Input(Input::Prompt {
                text: "run <the> tests\u{202e}".into(),
            }),
        }
    }

    #[tokio::test]
    async fn a_closed_page_neither_shows_nor_asks() {
        let (page, mut out) = Page::new();
        assert_eq!(page.reach(), Reach::default());
        assert_eq!(page.ask(&asked()).await, Answer::Unavailable);
        assert!(!page.show_input("delivering").await);
        page.show("guest Bob (codex, g2) joined");
        assert!(matches!(
            out.try_recv(),
            Ok(HostMessage::PageNote { confirm: None, .. })
        ));
        assert!(out.try_recv().is_err(), "nothing asked while closed");
    }

    #[tokio::test]
    async fn the_page_answers_its_own_questions_once_armed() -> anyhow::Result<()> {
        let (page, mut out) = Page::new();
        page.set_open(true);
        let answer = tokio::spawn({
            let page = page.clone();
            let asked = asked();
            async move { page.ask(&asked).await }
        });
        let Some(HostMessage::PageAsk { id, who, text }) = out.recv().await else {
            anyhow::bail!("not asked");
        };
        assert_eq!(who, "guest Bob (codex, g2)");
        assert_eq!(
            text,
            "guest Bob (codex, g2) wants to send prompt \"run <the> tests\\u{202e}\""
        );
        page.answered(id, true);
        page.answered(id + 1, true);
        assert!(!answer.is_finished(), "too early, or another question");
        tokio::time::sleep(ARM_AFTER).await;
        page.answered(id, false);
        assert_eq!(answer.await?, Answer::Deny);
        assert!(
            matches!(out.recv().await, Some(HostMessage::PageForget { id: forgotten }) if forgotten == id)
        );
        // A late second answer changes nothing.
        page.answered(id, true);
        Ok(())
    }

    #[tokio::test]
    async fn mode_requests_are_asked_whole() -> anyhow::Result<()> {
        let (page, mut out) = Page::new();
        page.set_open(true);
        let asked = Asked {
            who: "guest Bob (codex, g2)".into(),
            request: Request::Mode(Mode::Bypass),
        };
        let answer = page.ask(&asked);
        let Some(HostMessage::PageAsk { id, text, .. }) = out.recv().await else {
            anyhow::bail!("not asked");
        };
        assert_eq!(text, "guest Bob (codex, g2) asks for mode bypass");
        tokio::time::sleep(ARM_AFTER).await;
        page.answered(id, true);
        assert_eq!(answer.await, Answer::Once);
        Ok(())
    }

    #[tokio::test]
    async fn a_delivery_note_counts_only_once_drawn() -> anyhow::Result<()> {
        let (page, mut out) = Page::new();
        page.set_open(true);
        let shown = tokio::spawn({
            let page = page.clone();
            async move { page.show_input("delivering for guest Bob").await }
        });
        let Some(HostMessage::PageNote {
            confirm: Some(id), ..
        }) = out.recv().await
        else {
            anyhow::bail!("no note to confirm");
        };
        page.seen(id);
        assert!(shown.await?);
        // Time skips ahead while nothing else runs.
        tokio::time::pause();
        let unseen = page.show_input("delivering again");
        assert!(!unseen.await, "a note nobody drew was not shown");
        Ok(())
    }

    #[test]
    fn too_long_to_review_is_never_asked() {
        let (page, mut out) = Page::new();
        page.set_open(true);
        let long = Asked {
            who: "guest Bob (codex, g2)".into(),
            request: Request::Input(Input::Prompt {
                text: "a".repeat(400),
            }),
        };
        drop(page.ask(&long));
        assert!(out.try_recv().is_err());
    }
}
