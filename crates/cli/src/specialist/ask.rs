//! `ask_specialist`: check what would go, show it to the person whole and
//! wait for their yes, open a read-only share of this session for the
//! specialist alone, reach it, and hand its answer back to the agent as
//! untrusted text. The share ends with the answer or the timeout.

use std::{
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};

use duet_protocol::{
    Mode,
    visibility::Reach as SurfaceReach,
    wire::{MAX_CONVERSATION_BYTES, TermSize, View},
};
use futures_util::future::BoxFuture;
use serde::Deserialize;
use tokio::{sync::mpsc, task::JoinHandle};

use super::{
    audit::{Approval, Audited, FileRecord, Record},
    directory::{self, Reach, Specialist},
    files,
    message::{self, Answers},
    reach::{self, Ended},
    secrets::find_secret,
};
use crate::{
    Route,
    elicit::Elicitation,
    harness,
    host::{self, Answer, Event, Watched},
    inbox::Inbox,
    mcp_peer::Peer,
    sink::Sink,
    source::{Context, Source},
    surface::{Asked, Supervisor, Surface},
};

/// Longest question, in characters.
pub(crate) const MAX_QUESTION: usize = 2_000;
/// Most dialogs the person is shown for one ask.
const MAX_PAGES: usize = 8;
/// A join link is at most about this long, for checking a briefing's
/// length before the share exists.
const LINK_ROOM: usize = 400;
/// The share outlives the timeout by this much, as a backstop: it is
/// stopped as soon as the ask ends.
const SHARE_GRACE: Duration = Duration::from_secs(30);
/// The size the briefing share says it is.
const BRIEFING_SIZE: TermSize = TermSize { cols: 80, rows: 24 };

const DESCRIPTION: &str = "From your own agent, not from a guest. Nothing is sent unless you \
                           tick this and accept.";

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct AskArgs {
    name: String,
    question: String,
    #[serde(default)]
    include_code: Vec<String>,
}

/// Run one ask; the reply for the agent, or why nothing (more) happened.
pub(crate) async fn ask(
    route: &Route,
    peer: &Peer,
    context: Context,
    args: AskArgs,
) -> Result<String, String> {
    let path = directory::path().map_err(|error| format!("{error:#}"))?;
    let directory = directory::load_from(&path).map_err(|error| format!("{error:#}"))?;
    let Some(specialist) = directory.find(&args.name).cloned() else {
        let names: Vec<&str> = directory
            .specialists
            .iter()
            .map(|specialist| specialist.name.as_str())
            .collect();
        return Err(match names.is_empty() {
            true => {
                "No specialists are set up: the user adds them with `duet specialist add`.".into()
            },
            false => format!(
                "No specialist named `{}`. Known: {}.",
                args.name.escape_default(),
                names.join(", ")
            ),
        });
    };
    let question = args.question.trim();
    let mut record = Audited::new(Record::new(&specialist.name, question.chars().count()));
    let refused = |record: &mut Audited, why: String| {
        record.keep();
        Err(why)
    };
    if question.is_empty() {
        return refused(
            &mut record,
            "Say what to ask: the question is empty.".into(),
        );
    }
    if question.chars().count() > MAX_QUESTION {
        return refused(
            &mut record,
            format!("The question is over {MAX_QUESTION} characters: shorten it."),
        );
    }
    if let Some(what) = find_secret(question) {
        return refused(
            &mut record,
            format!("The question seems to hold {what}: nothing was sent. Leave it out."),
        );
    }
    let cwd = match std::env::current_dir() {
        Ok(cwd) => cwd,
        Err(error) => return refused(&mut record, format!("Nothing was sent: {error}.")),
    };
    let attached = match files::gather(&cwd, &args.include_code).await {
        Ok(attached) => attached,
        Err(why) => return refused(&mut record, format!("Nothing was sent: {why}.")),
    };
    record.files = attached
        .iter()
        .map(|file| FileRecord {
            path: file.path.clone(),
            bytes: file.text.len(),
        })
        .collect();
    let answers = match specialist.reach {
        Reach::Command(_) => Answers::Output,
        Reach::Link(_) => Answers::Message,
    };
    if answers == Answers::Message {
        let room = "x".repeat(LINK_ROOM);
        let length = message::briefing(&specialist, question, &attached, &room, answers).len();
        if length > MAX_CONVERSATION_BYTES {
            return refused(
                &mut record,
                format!(
                    "Too long for `{}`, a shared session, which reads at most {} KiB: send \
                     fewer files.",
                    specialist.name,
                    MAX_CONVERSATION_BYTES / 1024
                ),
            );
        }
    }

    // The person sees everything first, in their harness's own dialog.
    let elicitation = Elicitation::new(peer.clone(), false);
    let answers_itself = harness::detect().is_some_and(|found| found.answers_questions_itself());
    if !elicitation.reach().asks || answers_itself {
        record.approval = Approval::Nobody;
        return refused(
            &mut record,
            "Nothing here can ask the user to approve this (the harness does not show MCP \
             questions, or answers them itself), so nothing was sent."
                .into(),
        );
    }
    let source = match Source::detect(&context).await {
        Ok(source) => source,
        Err(error) => {
            return refused(
                &mut record,
                format!("Nothing was sent: cannot share this session: {error:#}."),
            );
        },
    };
    let session = format!(
        "this session ({}'s {})",
        source.label,
        match source.view {
            View::Screen => "screen",
            View::Conversation => "conversation",
        }
    );
    let text = message::approval(&specialist, question, &attached, &session);
    let pages = elicitation.pages(&text);
    if pages.len() > MAX_PAGES {
        return refused(
            &mut record,
            "Too long to show the user whole: shorten the question or send fewer files.".into(),
        );
    }
    let title = format!("Send it to {}", specialist.name);
    match elicitation.confirm(&pages, &title, DESCRIPTION).await {
        Answer::Once => record.approval = Approval::Approved,
        Answer::Deny | Answer::Revoke => {
            record.approval = Approval::Declined;
            return refused(&mut record, "The user said no: nothing was sent.".into());
        },
        Answer::Unavailable => {
            record.approval = Approval::Nobody;
            return refused(
                &mut record,
                "The user did not answer: nothing was sent.".into(),
            );
        },
    }

    let ended = consult(route, peer, &specialist, question, &attached, source).await;
    let (ended, joined) = match ended {
        Ok(done) => done,
        Err(why) => {
            record.outcome = "failed";
            return refused(&mut record, message::failed(&specialist.name, &why));
        },
    };
    record.joined = joined;
    let reply = match ended {
        Ended::Answered { text, cut } => {
            record.outcome = "answered";
            record.answer_chars = text.chars().count();
            record.injection = duet_protocol::injection::scan(&text)
                .into_iter()
                .map(duet_protocol::injection::Flag::label)
                .collect();
            Ok(message::framed(&specialist.name, &text, cut))
        },
        Ended::TimedOut => {
            record.outcome = "timed_out";
            Err(format!(
                "`{}` did not answer within {} s; its access has ended.",
                specialist.name,
                specialist.timeout.as_secs()
            ))
        },
        Ended::Failed(why) => {
            record.outcome = "failed";
            Err(message::failed(&specialist.name, &why))
        },
    };
    record.keep();
    reply
}

/// Share this session read-only for the specialist alone, reach it, and
/// end the share. A shared-session specialist gets a short prompt (its own
/// supervisor reviews it whole) naming a second read-only share, whose
/// conversation is the briefing. Returns how it ended and how many guests
/// joined.
async fn consult(
    route: &Route,
    peer: &Peer,
    specialist: &Specialist,
    question: &str,
    attached: &[files::Attached],
    source: Source,
) -> Result<(Ended, usize), String> {
    let via = route
        .via(route.transport())
        .map_err(|error| format!("{error:#}"))?;
    let ttl = specialist.timeout + SHARE_GRACE;
    let (notes_tx, notes) = mpsc::channel(4);
    let joined = Arc::new(AtomicUsize::new(0));
    let opening = Opening {
        via: &via,
        ttl,
        peer,
        notes: &notes_tx,
        joined: &joined,
    };
    let session = opening
        .open(source.size, &source.label, source.view, source.sink.clone())
        .await?;
    source.start_feed(session.events.clone());
    let mut shares = vec![];
    let ended = match &specialist.reach {
        Reach::Command(command) => {
            let briefing = message::briefing(
                specialist,
                question,
                attached,
                &session.link,
                Answers::Output,
            );
            let link = session.link.clone();
            shares.push(session);
            reach::command(command, &briefing, &link, notes, specialist.timeout).await
        },
        Reach::Link(link) => {
            let briefing = message::briefing(
                specialist,
                question,
                attached,
                &session.link,
                Answers::Message,
            );
            shares.push(session);
            match opening
                .open(
                    BRIEFING_SIZE,
                    "question",
                    View::Conversation,
                    Sink::Inbox(Inbox::default()),
                )
                .await
            {
                Ok(brief) => {
                    let _ = brief
                        .events
                        .send(Event::Conversation {
                            text: briefing,
                            idle: None,
                        })
                        .await;
                    let invitation = message::invitation(&brief.link);
                    shares.push(brief);
                    reach::link(link, &invitation, notes, specialist.timeout).await
                },
                Err(why) => Ended::Failed(why),
            }
        },
    };
    for share in shares {
        share.stop().await;
    }
    Ok((ended, joined.load(Ordering::Relaxed)))
}

/// What a specialist's share offers: one guest, admitted and closed to
/// others in the same step, no reviewer link (#19), which would be a
/// second way in, and no code (#18): the specialist reads only the files
/// the person approved for its question, never the repository.
fn offer() -> host::Offer {
    host::Offer {
        reviewers: false,
        admit: Some(1),
        code: duet_protocol::code::CodeAccess::Off,
        ..host::Offer::default()
    }
}

/// `via`, asking for no host page (#17): a specialist's share is answered
/// by nobody, and a page could post mode changes, kicks, and locks.
fn without_host_page(via: &host::Via) -> host::Via {
    match via {
        host::Via::Relay { url, owned, .. } => host::Via::Relay {
            url: url.clone(),
            host_page: false,
            owned: *owned,
        },
        other => other.clone(),
    }
}

/// What a share for a specialist is opened with.
struct Opening<'a> {
    via: &'a host::Via,
    ttl: Duration,
    peer: &'a Peer,
    notes: &'a mpsc::Sender<String>,
    joined: &'a Arc<AtomicUsize>,
}

/// A share open for a specialist.
struct Share {
    link: String,
    events: mpsc::Sender<Event>,
    /// `None` once stopped.
    task: Option<JoinHandle<anyhow::Result<()>>>,
    watcher: JoinHandle<()>,
}

impl Opening<'_> {
    /// A read-only share with nobody to ask: a request to type or for a
    /// higher mode is refused, whatever the specialist tries.
    async fn open(
        &self,
        size: TermSize,
        label: &str,
        view: View,
        sink: Sink,
    ) -> Result<Share, String> {
        // One guest, admitted and locked out to others atomically by the
        // relay; the lock after the first join stays for older relays.
        let via = without_host_page(self.via);
        // Never recorded (#24): a one-off share for one answer, which
        // would otherwise keep the session, question, and files on disk.
        let mut link = host::open(
            &via,
            Mode::ReadOnly,
            self.ttl,
            size,
            label,
            view,
            offer(),
            None,
        )
        .await
        .map_err(|error| format!("could not open a share for the specialist: {error:#}"))?;
        if link.host_link.is_some() {
            // Nobody would watch it, and a host page can set the mode.
            return Err("the relay opened a host page for the specialist's share".into());
        }
        if link.review_link.is_some() {
            // A second way in, past the one admission.
            return Err("the relay opened a reviewer link for the specialist's share".into());
        }
        let (watch_tx, watch_rx) = mpsc::channel(16);
        link.watch(watch_tx);
        let join_link = link.join_link.clone();
        let (events_tx, events_rx) = mpsc::channel(256);
        let surface = NotesOnly(Elicitation::new(self.peer.clone(), false));
        let supervisor = Supervisor::new(vec![Arc::new(surface)]);
        // Read-only for its one guest, which never types: nothing to count.
        let ledger = crate::usage::Ledger::new(duet_protocol::usage::Cap::default());
        let task = tokio::spawn(link.run(events_rx, events_tx.clone(), sink, supervisor, ledger));
        let watcher = tokio::spawn(watch(
            watch_rx,
            events_tx.clone(),
            self.notes.clone(),
            self.joined.clone(),
        ));
        Ok(Share {
            link: join_link,
            events: events_tx,
            task: Some(task),
            watcher,
        })
    }
}

/// How long a share has to close after `Event::Stop` before it is cut off.
const STOP_GRACE: Duration = Duration::from_secs(5);

impl Share {
    async fn stop(mut self) {
        if let Some(task) = self.task.take() {
            let _ = self.events.send(Event::Stop).await;
            end(task, STOP_GRACE).await;
        }
    }
}

/// Wait for a share told to stop; past `grace`, cut it off, so a hung one
/// never stays reachable until its TTL. Whether it had to be cut off.
async fn end(mut task: JoinHandle<anyhow::Result<()>>, grace: Duration) -> bool {
    let hung = tokio::time::timeout(grace, &mut task).await.is_err();
    if hung {
        task.abort();
    }
    hung
}

/// A share dropped unstopped (the ask was cancelled) still ends: told to
/// stop, then cut off if it has not after the grace.
impl Drop for Share {
    fn drop(&mut self) {
        self.watcher.abort();
        let Some(task) = self.task.take() else { return };
        if task.is_finished() {
            return;
        }
        let told = self.events.try_send(Event::Stop).is_ok();
        match tokio::runtime::Handle::try_current() {
            Ok(runtime) if told => {
                runtime.spawn(end(task, STOP_GRACE));
            },
            _ => task.abort(),
        }
    }
}

/// Close a share to newcomers once someone joined. Only that first
/// guest's notes are answers: a note from anyone else is ignored.
async fn watch(
    mut watched: mpsc::Receiver<Watched>,
    events: mpsc::Sender<Event>,
    notes: mpsc::Sender<String>,
    joined: Arc<AtomicUsize>,
) {
    let mut first: Option<String> = None;
    while let Some(event) = watched.recv().await {
        match event {
            Watched::Joined(guest) => {
                joined.fetch_add(1, Ordering::Relaxed);
                if first.is_none() {
                    first = Some(guest);
                    let _ = events.send(Event::Lock(true)).await;
                }
            },
            Watched::Note(guest, text) => {
                if answers_from(first.as_deref(), guest.as_deref()) {
                    let _ = notes.try_send(text);
                } else {
                    tracing::debug!("ignored a note from a guest that is not the specialist");
                }
            },
        }
    }
}

/// Whether a note from `guest` counts as the answer: only from the first
/// guest that joined, named by the relay.
fn answers_from(first: Option<&str>, guest: Option<&str>) -> bool {
    first.is_some() && first == guest
}

/// The specialist's share tells the person what happens (joins, the lock)
/// but can never ask them anything: nothing is ever let through it.
struct NotesOnly(Elicitation);

impl Surface for NotesOnly {
    fn reach(&self) -> SurfaceReach {
        SurfaceReach::default()
    }

    fn show(&self, text: &str) {
        self.0.show(text);
    }

    fn ask(&self, _asked: &Asked) -> BoxFuture<'static, Answer> {
        Box::pin(async { Answer::Unavailable })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A specialist's share lets one guest in, no reviewer, and no code:
    /// it reads only the files approved for its question (#18).
    #[test]
    fn a_specialists_share_offers_one_guest_and_no_code() {
        let offer = offer();
        assert!(!offer.reviewers);
        assert_eq!(offer.admit, Some(1));
        assert_eq!(offer.code, duet_protocol::code::CodeAccess::Off);
    }
    use crate::{
        mcp_peer::{Client, tests::pair},
        surface::Request,
    };

    #[tokio::test]
    async fn the_specialist_share_never_asks_the_person() {
        let (peer, _requests, _client) = pair();
        peer.set_client(Client {
            elicitation_form: true,
            ..Client::default()
        });
        let supervisor = Supervisor::new(vec![Arc::new(NotesOnly(Elicitation::new(peer, false)))]);
        assert_eq!(supervisor.reach(), SurfaceReach::default());
        let asked = Asked {
            who: "guest rust (claude-code, g1)".into(),
            request: Request::Mode(Mode::Bypass),
        };
        assert_eq!(supervisor.ask(&asked).await, Answer::Unavailable);
    }

    #[tokio::test]
    async fn a_share_that_does_not_stop_is_cut_off() {
        let hung = tokio::spawn(std::future::pending::<anyhow::Result<()>>());
        let handle = hung.abort_handle();
        assert!(end(hung, Duration::from_millis(50)).await);
        tokio::task::yield_now().await;
        assert!(handle.is_finished(), "aborted");
        let done = tokio::spawn(async { Ok(()) });
        assert!(!end(done, Duration::from_secs(5)).await);
    }

    #[test]
    fn a_specialist_share_never_asks_for_a_host_page() {
        let via = host::Via::Relay {
            url: "https://r".into(),
            host_page: true,
            owned: false,
        };
        assert!(matches!(
            without_host_page(&via),
            host::Via::Relay { url, host_page: false, .. } if url == "https://r"
        ));
    }

    #[test]
    fn only_the_first_guest_answers() {
        assert!(answers_from(Some("g1"), Some("g1")));
        assert!(!answers_from(Some("g1"), Some("g2")));
        assert!(
            !answers_from(Some("g1"), None),
            "an unnamed note is nobody's"
        );
        assert!(!answers_from(None, Some("g1")), "nobody joined yet");
    }

    #[test]
    fn arguments_are_strict() {
        let parse = |value| serde_json::from_value::<AskArgs>(value);
        assert!(parse(serde_json::json!({ "name": "rust", "question": "why?" })).is_ok());
        assert!(
            parse(serde_json::json!({ "name": "rust", "question": "q", "include_code": ["a.rs"] }))
                .is_ok()
        );
        assert!(
            parse(serde_json::json!({ "name": "rust", "question": "q", "mode": "auto" })).is_err()
        );
        assert!(parse(serde_json::json!({ "question": "q" })).is_err());
    }
}
