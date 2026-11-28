//! Code access on the host: guests read the shared session's repository,
//! read-only, as `read_diff`, `list_files`, and `read_file`.
//!
//! Everything is decided here, never on the relay: the share's
//! [`CodeAccess`] (through `CodeAccess::decide`), the person's answer for
//! each guest, and the path rules (`paths`). Reads stay inside the git
//! repository of the directory the share started in.

mod paths;
mod repo;

use std::{
    collections::HashMap,
    path::Path,
    sync::{Arc, Mutex, MutexGuard},
};

use tma_protocol::{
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

/// A share's code access: its setting, its repository, and what the person
/// answered for each guest.
pub(crate) struct Code {
    access: CodeAccess,
    repo: Option<Repo>,
    /// Guest id to the person's answer; it holds for the share.
    answers: Mutex<HashMap<String, bool>>,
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
    pub(crate) async fn new(access: CodeAccess, dir: &Path) -> Self {
        let repo = match access {
            CodeAccess::Off => None,
            _ => Repo::find(dir).await,
        };
        Self {
            access,
            repo,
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

    fn answers(&self) -> MutexGuard<'_, HashMap<String, bool>> {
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
        match (self.access, &self.repo) {
            (CodeAccess::Off, _) => "",
            (_, None) => " (code: none, not in a git repository)",
            (CodeAccess::Ask, _) => " (code: you are asked on its first read)",
            (CodeAccess::On, _) => " (code: can read this repo)",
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
        let Some(repo) = &self.repo else {
            return refuse(match self.access {
                CodeAccess::Off => "The host does not share code in this session.",
                _ => "The host's session is not in a git repository, so there is no code to read.",
            });
        };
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
        let decide = || self.access.decide(self.answers().get(&guest.id).copied());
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
                self.answers().insert(guest.id.clone(), false);
                return Err(Answer::Revoke);
            },
            Answer::Unavailable => return Err(Answer::Unavailable),
        };
        self.answers().insert(guest.id.clone(), yes);
        Ok(yes)
    }
}

/// Shared by the link and the tasks serving reads.
pub(crate) type SharedCode = Arc<Code>;

#[cfg(test)]
mod tests;
