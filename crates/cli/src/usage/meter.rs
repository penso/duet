//! How a source reader charges what the agent spends: it says where each
//! user turn starts ([`Meter::prompt`]) and what each message spent
//! ([`Meter::spend`]); the meter charges it to the guest whose prompt
//! started the turn, and to nobody for the person's own turns.

use std::{collections::VecDeque, sync::Weak};

use duet_protocol::usage::Tokens;

use super::{Ledger, Measures, Shared, Spent};

/// Message ids remembered, so a message reported again (as Claude Code
/// does per content block, and pollers do every poll) is charged once.
/// A poller's window must fit in it (each asserts so), or ids it reads
/// again would be forgotten and charged twice.
pub(crate) const REMEMBERED: usize = 512;

/// A source reader's handle on its share's ledger. It holds the ledger
/// weakly: once the share ends, [`Meter::alive`] is false and charges go
/// nowhere.
pub(crate) struct Meter {
    ledger: Weak<Shared>,
    /// The guest whose prompt started the current turn.
    owner: Option<String>,
    /// What each message id was charged so far.
    charged: VecDeque<(String, Spent)>,
    /// Who started each user turn already seen, by its id.
    owners: VecDeque<(String, Option<String>)>,
}

impl Meter {
    pub(crate) fn new(ledger: &Ledger) -> Self {
        Self {
            ledger: ledger.weak(),
            owner: None,
            charged: VecDeque::new(),
            owners: VecDeque::new(),
        }
    }

    /// A meter that charges nothing, for sources read without a share.
    pub(crate) fn none() -> Self {
        Self {
            ledger: Weak::new(),
            owner: None,
            charged: VecDeque::new(),
            owners: VecDeque::new(),
        }
    }

    fn ledger(&self) -> Option<Ledger> {
        self.ledger.upgrade().map(Ledger)
    }

    /// Whether the share it charges is still on.
    pub(crate) fn alive(&self) -> bool {
        self.ledger.strong_count() > 0
    }

    /// The source found its record: from now on it measures `measures`.
    pub(crate) fn measures(&self, measures: Measures) {
        if let Some(ledger) = self.ledger() {
            ledger.set_measures(measures);
        }
    }

    /// A new record starts: nothing is known about the current turn.
    pub(crate) fn reset(&mut self) {
        self.owner = None;
    }

    /// A user turn with `text` starts: a guest's if it is a prompt duet
    /// delivered for them, else the person's.
    pub(crate) fn prompt(&mut self, text: &str) {
        self.owner = self.ledger().and_then(|ledger| ledger.claim(text));
    }

    /// Like [`Self::prompt`], for sources read again and again (a poll of
    /// the last messages): the turn `id` keeps the owner found first.
    pub(crate) fn prompt_once(&mut self, id: &str, text: &str) {
        if let Some((_, owner)) = self.owners.iter().find(|(seen, _)| seen == id) {
            self.owner = owner.clone();
            return;
        }
        self.prompt(text);
        remember(&mut self.owners, (id.to_owned(), self.owner.clone()));
    }

    /// A user turn the source itself says is guest `id`'s (a Sheprd chat
    /// names its guests), or the person's with `None`.
    /// Each turn `id` is looked up once: the first look also counts the
    /// guest's prompt as seen, so a guest under a cap may send the next.
    pub(crate) fn prompt_by(&mut self, id: &str, guest: Option<&str>) {
        if let Some((_, owner)) = self.owners.iter().find(|(seen, _)| seen == id) {
            self.owner = owner.clone();
            return;
        }
        self.owner = guest.and_then(|guest| self.ledger().and_then(|ledger| ledger.known(guest)));
        remember(&mut self.owners, (id.to_owned(), self.owner.clone()));
    }

    /// The current turn spent `spent`. With an `id`, `spent` is that
    /// message's whole usage so far: only what was not charged yet is.
    pub(crate) fn spend(&mut self, id: Option<&str>, spent: Spent) {
        let delta = match id {
            Some(id) => {
                let before = self
                    .charged
                    .iter_mut()
                    .find(|(seen, _)| seen == id)
                    .map(|(_, charged)| std::mem::replace(charged, spent));
                if before.is_none() {
                    remember(&mut self.charged, (id.to_owned(), spent));
                }
                before.map_or(spent, |before| minus(spent, before))
            },
            None => spent,
        };
        let empty = delta.tokens == Tokens::default() && delta.cost_micros.unwrap_or(0) == 0;
        if empty {
            return;
        }
        if let (Some(owner), Some(ledger)) = (&self.owner, self.ledger()) {
            ledger.spend(owner, delta);
        }
    }
}

fn remember<T>(list: &mut VecDeque<T>, item: T) {
    if list.len() == REMEMBERED {
        list.pop_front();
    }
    list.push_back(item);
}

/// What `now` adds over `before`, for usage reported again as it grows.
fn minus(now: Spent, before: Spent) -> Spent {
    Spent {
        tokens: Tokens {
            input: now.tokens.input.saturating_sub(before.tokens.input),
            output: now.tokens.output.saturating_sub(before.tokens.output),
        },
        cost_micros: match (now.cost_micros, before.cost_micros) {
            (Some(now), Some(before)) => Some(now.saturating_sub(before)),
            (now, _) => now,
        },
    }
}

/// Dollars as millionths, for sources that give a float.
pub(crate) fn micros(dollars: f64) -> Option<u64> {
    (dollars.is_finite() && dollars >= 0.0).then(|| (dollars * 1_000_000.0).round() as u64)
}
