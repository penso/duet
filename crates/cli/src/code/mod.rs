//! Code access on the host: guests read the shared session's repository,
//! read-only, as `read_diff`, `list_files`, and `read_file`.
//!
//! Everything is decided here, never on the relay: the share's
//! [`CodeAccess`] (through `CodeAccess::decide`), the person's answer for
//! each guest, and the path rules (`paths`). Reads stay inside one git
//! repository: that of the directory the share started in, or, for an
//! ACP share, that of the shared session's working directory at each read
//! ([`Place`]). A yes holds for the repository it was given for.

mod paths;
mod repo;

use std::{
    collections::HashMap,
    fmt,
    path::{Path, PathBuf},
    sync::{Arc, Mutex, MutexGuard},
};

use duet_protocol::{
    code::{CodeAccess, CodeCall, CodeDecision, CodeResult},
    guest::Guest,
};
use tokio::sync::{OwnedSemaphorePermit, Semaphore};

use self::repo::Repo;
use crate::{
    guests::{self, Kicked},
    host::{Answer, printable},
    surface::{Asked, Request, Supervisor},
};

/// Where a share's code is.
#[derive(Clone, Default)]
pub(crate) enum Place {
    /// The git repository of the directory the share started in.
    #[default]
    Started,
    /// The git repository of the directory this returns at each read: an
    /// ACP share's shared session, which the person can switch. `None`
    /// (no session yet) refuses the read.
    Follow(Arc<dyn Fn() -> Option<PathBuf> + Send + Sync>),
}

impl fmt::Debug for Place {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Started => "Started",
            Self::Follow(_) => "Follow",
        })
    }
}

/// Where reads go, once resolved.
enum Source {
    Fixed(Option<Repo>),
    Follow(Arc<dyn Fn() -> Option<PathBuf> + Send + Sync>),
}

/// What the person answered for one guest.
#[derive(Clone, Debug, PartialEq, Eq)]
enum Answered {
    /// No: it holds for the share, whatever the repository.
    No,
    /// Yes, for the repository at this root only.
    Yes(PathBuf),
}

/// A share's code access: its setting, its repository, and what the person
/// answered for each guest.
pub(crate) struct Code {
    access: CodeAccess,
    source: Source,
    /// Guest id to the person's answer; it holds for the share.
    answers: Mutex<HashMap<String, Answered>>,
    /// One question at a time, so a guest's burst of reads asks once.
    asking: tokio::sync::Mutex<()>,
    /// Reads running git at once, whatever the relay lets through, so a
    /// relay that misbehaves cannot fork without bound. Taken only once a
    /// read is allowed: a question waiting for the person holds none.
    slots: Arc<Semaphore>,
    /// Reads in flight, waiting for the person included: all of them, and
    /// per guest, so one guest cannot crowd out the others.
    in_flight: Arc<Semaphore>,
    per_guest: Arc<Mutex<HashMap<String, usize>>>,
}

/// Code reads running git at once on the host.
const MAX_READS: usize = 8;
/// Code reads in flight on the host, and per guest.
const MAX_IN_FLIGHT: usize = 32;
const MAX_PER_GUEST: usize = 4;

/// What a guest hears when the host has too many reads already.
pub(crate) const BUSY: &str = "The host has too many code reads in progress; try again shortly.";

/// One read admitted on the host; dropping it frees its place.
pub(crate) struct Admitted {
    _in_flight: OwnedSemaphorePermit,
    guest: String,
    per_guest: Arc<Mutex<HashMap<String, usize>>>,
}

impl Drop for Admitted {
    fn drop(&mut self) {
        let mut counts = self
            .per_guest
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some(count) = counts.get_mut(&self.guest) {
            *count = count.saturating_sub(1);
            if *count == 0 {
                counts.remove(&self.guest);
            }
        }
    }
}

/// What serving a read did.
pub(crate) struct Served {
    pub(crate) result: CodeResult,
    /// The person answered "end the share".
    pub(crate) end_share: bool,
}

impl Code {
    /// Code access for a share started in `dir`.
    #[cfg(test)]
    pub(crate) async fn new(access: CodeAccess, dir: &Path) -> Self {
        Self::at(access, dir, Place::Started).await
    }

    /// Code access for a share started in `dir`, reading from `place`.
    pub(crate) async fn at(access: CodeAccess, dir: &Path, place: Place) -> Self {
        let source = match (access, place) {
            (CodeAccess::Off, _) => Source::Fixed(None),
            (_, Place::Started) => Source::Fixed(Repo::find(dir).await),
            (_, Place::Follow(dir)) => Source::Follow(dir),
        };
        Self {
            access,
            source,
            answers: Mutex::default(),
            asking: tokio::sync::Mutex::default(),
            slots: Arc::new(Semaphore::new(MAX_READS)),
            in_flight: Arc::new(Semaphore::new(MAX_IN_FLIGHT)),
            per_guest: Arc::default(),
        }
    }

    pub(crate) fn access(&self) -> CodeAccess {
        self.access
    }

    fn answers(&self) -> MutexGuard<'_, HashMap<String, Answered>> {
        self.answers
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// Admit one read of `guest`, or `None` when the host already has
    /// [`MAX_IN_FLIGHT`] reads, or that guest [`MAX_PER_GUEST`]: the read
    /// is then refused with [`BUSY`], never queued.
    pub(crate) fn admit(&self, guest: &Guest) -> Option<Admitted> {
        let mut counts = self
            .per_guest
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if counts.get(&guest.id).copied().unwrap_or(0) >= MAX_PER_GUEST {
            return None;
        }
        // Counted only once admitted, so refusals leave nothing behind.
        let permit = self.in_flight.clone().try_acquire_owned().ok()?;
        *counts.entry(guest.id.clone()).or_default() += 1;
        Some(Admitted {
            _in_flight: permit,
            guest: guest.id.clone(),
            per_guest: self.per_guest.clone(),
        })
    }

    /// A place to run git for one allowed read, or `None` when
    /// [`MAX_READS`] already do.
    fn slot(&self) -> Option<OwnedSemaphorePermit> {
        self.slots.clone().try_acquire_owned().ok()
    }

    /// What the person is told when a guest joins.
    pub(crate) fn on_join(&self) -> &'static str {
        match (self.access, &self.source) {
            (CodeAccess::Off, _) => "",
            (_, Source::Fixed(None)) => " (code: none, not in a git repository)",
            (CodeAccess::Ask, Source::Follow(_)) => {
                " (code: you are asked on its first read of each session's repo)"
            },
            (CodeAccess::Ask, _) => " (code: you are asked on its first read)",
            (CodeAccess::On, Source::Follow(_)) => " (code: can read the shared session's repo)",
            (CodeAccess::On, _) => " (code: can read this repo)",
        }
    }

    /// The repository a read goes to now. A followed one is looked up in
    /// a git slot, so lookups count against [`MAX_READS`] too.
    async fn repo(&self) -> Result<Repo, &'static str> {
        const NO_REPO: &str =
            "The host's session is not in a git repository, so there is no code to read.";
        match &self.source {
            Source::Fixed(Some(repo)) => Ok(repo.clone()),
            Source::Fixed(None) if self.access == CodeAccess::Off => {
                Err("The host does not share code in this session.")
            },
            Source::Fixed(None) => Err(NO_REPO),
            Source::Follow(dir) => {
                let Some(dir) = dir() else {
                    return Err("The host has no session open yet, so there is no code to read.");
                };
                let _slot = self.slot().ok_or(BUSY)?;
                Repo::find(&dir).await.ok_or(NO_REPO)
            },
        }
    }

    /// Decide and serve one guest read.
    pub(crate) async fn serve(
        &self,
        guest: &Guest,
        call: CodeCall,
        supervisor: &Supervisor,
        kicked: &Kicked,
    ) -> Served {
        let refuse = |message: &str| Served {
            result: CodeResult::Error {
                message: message.to_owned(),
            },
            end_share: false,
        };
        if kicked.contains(Some(guest)) {
            return refuse("You were removed from this share.");
        }
        if self.access == CodeAccess::Off {
            return refuse("The host does not share code in this session.");
        }
        let repo = match self.repo().await {
            Ok(repo) => repo,
            Err(why) => return refuse(why),
        };
        let repo = &repo;
        match self.allowed(guest, repo, supervisor).await {
            Ok(true) => {},
            Ok(false) => return refuse("The host declined to share code with you."),
            Err(Answer::Revoke) => {
                return Served {
                    end_share: true,
                    ..refuse("The host declined, and ended the share.")
                };
            },
            Err(_) => {
                return refuse(
                    "Nobody on the host can answer right now, and reading code needs their \
                     approval; try again later.",
                );
            },
        }
        if kicked.contains(Some(guest)) {
            return refuse("You were removed from this share.");
        }
        let Some(_slot) = self.slot() else {
            return refuse(BUSY);
        };
        let read = match call {
            CodeCall::ReadDiff { scope, offset } => repo.diff(scope, offset).await,
            CodeCall::ListFiles { under, offset } => repo.list(under.as_deref(), offset).await,
            CodeCall::ReadFile {
                path,
                start_line,
                end_line,
            } => repo.read(&path, start_line, end_line).await,
        };
        Served {
            result: match read {
                Ok(text) => CodeResult::Ok { text },
                Err(error) => CodeResult::Error {
                    message: error.to_string(),
                },
            },
            end_share: false,
        }
    }

    /// Whether `guest` may read, asking the person on its first read when
    /// the access is `ask`. `Err` carries an answer that is neither yes
    /// nor no: nobody there, or end the share.
    async fn allowed(
        &self,
        guest: &Guest,
        repo: &Repo,
        supervisor: &Supervisor,
    ) -> Result<bool, Answer> {
        let decide = || {
            let answered = match self.answers().get(&guest.id) {
                Some(Answered::No) => Some(false),
                Some(Answered::Yes(root)) => (root == repo.root()).then_some(true),
                None => None,
            };
            self.access.decide(answered)
        };
        match decide() {
            CodeDecision::Allow => return Ok(true),
            CodeDecision::Deny => return Ok(false),
            CodeDecision::Ask => {},
        }
        let _one_at_a_time = self.asking.lock().await;
        // Another read of this guest may have asked while this one waited.
        match decide() {
            CodeDecision::Allow => return Ok(true),
            CodeDecision::Deny => return Ok(false),
            CodeDecision::Ask => {},
        }
        let asked = Asked {
            who: guests::who(Some(guest)),
            request: Request::Code {
                repo: printable(&repo.name(), 40),
            },
        };
        let yes = match supervisor.ask(&asked).await {
            Answer::Once => true,
            Answer::Deny => false,
            Answer::Revoke => {
                self.answers().insert(guest.id.clone(), Answered::No);
                return Err(Answer::Revoke);
            },
            Answer::Unavailable => return Err(Answer::Unavailable),
        };
        let answered = if yes {
            Answered::Yes(repo.root().to_path_buf())
        } else {
            Answered::No
        };
        self.answers().insert(guest.id.clone(), answered);
        Ok(yes)
    }

    /// The person's answer for `guest`, as yes or no, whatever repository
    /// a yes was for.
    #[cfg(test)]
    fn answer(&self, guest: &str) -> Option<bool> {
        self.answers()
            .get(guest)
            .map(|answered| matches!(answered, Answered::Yes(_)))
    }
}

/// Shared by the link and the tasks serving reads.
pub(crate) type SharedCode = Arc<Code>;

#[cfg(test)]
mod tests;
