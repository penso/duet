//! What guests cost the host: the model tokens (and cost, when the source
//! prices them) of the turns each guest's approved prompts started.
//!
//! The [`Ledger`] keeps one account per guest. The host records each
//! prompt it delivers ([`Ledger::delivered`]); the source reader, through
//! a [`Meter`], recognises the turn that prompt starts in the agent's own
//! record (a transcript, opencode's messages, a Sheprd chat) and charges
//! what that turn spent to its guest. A source that reports no usage
//! leaves it unknown: shown as such, never guessed.
//!
//! Caps are checked by `tma_protocol::usage::GuestUsage::budget`, the one
//! rule; the host refuses a guest's input past it (see `host`).

mod meter;

use std::{
    collections::{BTreeMap, BTreeSet, VecDeque},
    sync::{Arc, Mutex, MutexGuard, Weak},
    time::{Duration, Instant},
};

use tma_protocol::{
    Input,
    guest::Guest,
    usage::{Budget, Cap, GuestUsage, Tokens, describe_cap},
};
use tokio::sync::watch;

pub(crate) use meter::{Meter, micros};

use crate::{guests::who, sink::GUEST_FRAME};

/// Delivered prompts waiting to be seen in the source, oldest dropped.
const MAX_PENDING: usize = 32;

/// How long a delivered prompt may take to show up in the source.
const PENDING_FOR: Duration = Duration::from_secs(10 * 60);

/// Accounts kept; guests get new ids when they rejoin.
const MAX_ACCOUNTS: usize = 256;

/// What the shared session reports about the agent's spending.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct Measures {
    pub(crate) tokens: bool,
    pub(crate) cost: bool,
}

impl Measures {
    pub(crate) const NOTHING: Self = Self {
        tokens: false,
        cost: false,
    };
    pub(crate) const TOKENS: Self = Self {
        tokens: true,
        cost: false,
    };
    pub(crate) const TOKENS_AND_COST: Self = Self {
        tokens: true,
        cost: true,
    };

    /// For `share_status`: what is counted per guest here.
    pub(crate) fn describe(self) -> &'static str {
        match (self.tokens, self.cost) {
            (true, true) => "tokens and cost of the turns their prompts start",
            (true, false) => "tokens of the turns their prompts start; this session gives no cost",
            _ => "prompts only: this session does not report usage, so tokens and cost are unknown",
        }
    }
}

/// What one turn, or one message of it, spent.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct Spent {
    pub(crate) tokens: Tokens,
    /// Millionths of a US dollar, when the source prices it.
    pub(crate) cost_micros: Option<u64>,
}

#[derive(Default)]
struct Account {
    /// How the supervisor reads who it is, safe to print.
    who: String,
    prompts: u32,
    tokens: Tokens,
    cost_micros: u64,
    /// Some turn of this guest's came without a cost.
    unpriced: bool,
    /// Its own cap, over the share's default.
    cap: Option<Cap>,
    /// The supervisor was told it reached its cap.
    told: bool,
}

struct Pending {
    guest: String,
    text: String,
    at: Instant,
}

#[derive(Default)]
struct Inner {
    /// What the source measures now.
    measures: Measures,
    /// What it will measure once its record is found (a terminal's
    /// harness transcript may come later): caps are checked against it.
    expected: Measures,
    default_cap: Cap,
    accounts: BTreeMap<String, Account>,
    /// Account ids in the order they were opened, to drop the oldest.
    order: VecDeque<String>,
    pending: VecDeque<Pending>,
    dirty: BTreeSet<String>,
}

struct Shared {
    inner: Mutex<Inner>,
    changed: watch::Sender<u64>,
}

/// One share's guest accounts.
#[derive(Clone)]
pub(crate) struct Ledger(Arc<Shared>);

/// A guest's usage that changed, for the relay and the supervisor.
pub(crate) struct Changed {
    pub(crate) guest: String,
    pub(crate) who: String,
    pub(crate) usage: GuestUsage,
    /// It reached its cap just now.
    pub(crate) reached: bool,
}

impl Ledger {
    pub(crate) fn new(default_cap: Cap) -> Self {
        Self(Arc::new(Shared {
            inner: Mutex::new(Inner {
                default_cap,
                ..Inner::default()
            }),
            changed: watch::channel(0).0,
        }))
    }

    fn lock(&self) -> MutexGuard<'_, Inner> {
        self.0
            .inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn weak(&self) -> Weak<Shared> {
        Arc::downgrade(&self.0)
    }

    fn bump(&self) {
        self.0.changed.send_modify(|n| *n = n.wrapping_add(1));
    }

    /// Wakes when some guest's usage changed; see [`Self::take_changes`].
    pub(crate) fn subscribe(&self) -> watch::Receiver<u64> {
        self.0.changed.subscribe()
    }

    /// What the source measures, from now on.
    pub(crate) fn set_measures(&self, measures: Measures) {
        let mut inner = self.lock();
        inner.measures = measures;
        inner.expected = measures;
        let ids: Vec<String> = inner.accounts.keys().cloned().collect();
        inner.dirty.extend(ids);
        drop(inner);
        self.bump();
    }

    /// What the source will measure once it finds its record; until
    /// then usage is unknown.
    pub(crate) fn expect(&self, measures: Measures) {
        self.lock().expected = measures;
    }

    /// Refuse a cap on something this session cannot measure: it would
    /// refuse every prompt, and the person should hear why now.
    pub(crate) fn measurable(&self, cap: &Cap) -> Result<(), String> {
        let measures = self.lock().expected;
        if cap.tokens.is_some() && !measures.tokens {
            return Err(
                "this session does not report token usage, so a token cap cannot \
                        apply: guests' prompts would all be refused"
                    .into(),
            );
        }
        if cap.cost_micros.is_some() && !measures.cost {
            return Err(
                "this session reports no cost, so a cost cap cannot apply; set a \
                        token cap instead"
                    .into(),
            );
        }
        Ok(())
    }

    /// Set the cap of one guest (by id), or the share's default with none.
    /// An empty cap removes it: the guest falls back to the default.
    pub(crate) fn set_cap(&self, guest: Option<&Guest>, cap: Cap) -> Result<(), String> {
        self.measurable(&cap)?;
        let mut inner = self.lock();
        match guest {
            None => {
                inner.default_cap = cap;
                let ids: Vec<String> = inner.accounts.keys().cloned().collect();
                inner.dirty.extend(ids);
            },
            Some(guest) => {
                let account = inner.account(guest);
                account.cap = (!cap.is_none()).then_some(cap);
                inner.dirty.insert(guest.id.clone());
            },
        }
        for account in inner.accounts.values_mut() {
            account.told = false;
        }
        drop(inner);
        self.bump();
        Ok(())
    }

    /// Whether `guest` may still send input, and its usage. Unknown guests
    /// (older relays send none) fall under the default cap with nothing
    /// spent.
    pub(crate) fn budget(&self, guest: Option<&Guest>) -> (Budget, GuestUsage) {
        let inner = self.lock();
        let usage = match guest {
            Some(guest) => inner.usage(&guest.id),
            None => GuestUsage {
                cap: inner.default_cap,
                ..inner.blank()
            },
        };
        (usage.budget(), usage)
    }

    /// A prompt of `guest`'s reached the agent. `in_session`: it starts a
    /// turn the source will show, so that turn is the guest's; else (the
    /// inbox) only the prompt is counted.
    pub(crate) fn delivered(&self, guest: Option<&Guest>, text: &str, in_session: bool) {
        let Some(guest) = guest else {
            return;
        };
        let mut inner = self.lock();
        inner.account(guest).prompts += 1;
        if in_session {
            if inner.pending.len() == MAX_PENDING {
                inner.pending.pop_front();
            }
            inner.pending.push_back(Pending {
                guest: guest.id.clone(),
                text: text.to_owned(),
                at: Instant::now(),
            });
        }
        inner.dirty.insert(guest.id.clone());
        drop(inner);
        self.bump();
    }

    /// The guest whose delivered prompt `turn` is, if any: a prompt
    /// framed by tma with the guest's words after the frame, or one typed
    /// into a terminal exactly as sent. Each delivery is claimed once.
    fn claim(&self, turn: &str) -> Option<String> {
        let mut inner = self.lock();
        let now = Instant::now();
        inner
            .pending
            .retain(|pending| now.duration_since(pending.at) < PENDING_FOR);
        let index = inner
            .pending
            .iter()
            .position(|pending| is_turn_of(turn, &pending.text))?;
        inner.pending.remove(index).map(|pending| pending.guest)
    }

    /// A guest the source itself names (a Sheprd chat), if it has an
    /// account: one that sent prompts through this share.
    fn known(&self, id: &str) -> Option<String> {
        self.lock().accounts.contains_key(id).then(|| id.to_owned())
    }

    /// Charge what a turn of `guest`'s spent.
    fn spend(&self, guest: &str, spent: Spent) {
        let mut inner = self.lock();
        let Some(account) = inner.accounts.get_mut(guest) else {
            return;
        };
        account.tokens = account.tokens.saturating_add(spent.tokens);
        match spent.cost_micros {
            Some(cost) => account.cost_micros = account.cost_micros.saturating_add(cost),
            None => account.unpriced = true,
        }
        inner.dirty.insert(guest.to_owned());
        drop(inner);
        self.bump();
    }

    /// Guests whose usage changed since the last call.
    pub(crate) fn take_changes(&self) -> Vec<Changed> {
        let mut inner = self.lock();
        let dirty = std::mem::take(&mut inner.dirty);
        dirty
            .into_iter()
            .filter_map(|id| {
                let usage = inner.usage(&id);
                let account = inner.accounts.get_mut(&id)?;
                let reached = usage.budget() == Budget::Reached && !account.told;
                account.told |= reached;
                Some(Changed {
                    who: account.who.clone(),
                    guest: id,
                    usage,
                    reached,
                })
            })
            .collect()
    }

    /// One guest's usage, as one line, if it has an account.
    pub(crate) fn describe(&self, id: &str) -> Option<String> {
        let inner = self.lock();
        inner
            .accounts
            .contains_key(id)
            .then(|| inner.usage(id).describe())
    }

    /// Every guest's usage, for `share_status`.
    pub(crate) fn report(&self) -> String {
        let inner = self.lock();
        let mut lines = vec![format!(
            "Guest usage, counted as {}.",
            inner.measures.describe()
        )];
        if inner.expected != inner.measures {
            lines.push(
                "The agent's transcript is not found yet: usage is unknown until it is.".into(),
            );
        }
        if let Some(cap) = describe_cap(&inner.default_cap) {
            lines.push(format!(
                "Each guest's cap: {cap}; past it, their prompts are refused."
            ));
        }
        if inner.accounts.is_empty() {
            lines.push("No guest prompts yet.".into());
        }
        lines.extend(
            inner
                .accounts
                .iter()
                .map(|(id, account)| format!("- {}: {}", account.who, inner.usage(id).describe())),
        );
        lines.join("\n")
    }
}

impl Inner {
    /// What an account with nothing spent reports here.
    fn blank(&self) -> GuestUsage {
        GuestUsage {
            prompts: 0,
            tokens: self.measures.tokens.then(Tokens::default),
            cost_micros: self.measures.cost.then_some(0),
            cap: self.default_cap,
        }
    }

    fn usage(&self, id: &str) -> GuestUsage {
        let Some(account) = self.accounts.get(id) else {
            return self.blank();
        };
        GuestUsage {
            prompts: account.prompts,
            tokens: self.measures.tokens.then_some(account.tokens),
            cost_micros: (self.measures.cost && !account.unpriced).then_some(account.cost_micros),
            cap: account.cap.unwrap_or(self.default_cap),
        }
    }

    fn account(&mut self, guest: &Guest) -> &mut Account {
        if !self.accounts.contains_key(&guest.id) {
            if self.order.len() == MAX_ACCOUNTS
                && let Some(oldest) = self.order.pop_front()
            {
                self.accounts.remove(&oldest);
            }
            self.order.push_back(guest.id.clone());
        }
        let account = self.accounts.entry(guest.id.clone()).or_default();
        account.who = who(Some(guest));
        account
    }
}

/// Whether the host refuses `input` for its guest's cap: the guest's
/// usage, and the note for the supervisor. An interrupt always goes
/// through: it stops the agent spending.
pub(crate) fn refusal(
    input: &Input,
    guest: Option<&Guest>,
    ledger: &Ledger,
) -> Option<(GuestUsage, String)> {
    if matches!(input, Input::Interrupt) {
        return None;
    }
    let (budget, usage) = ledger.budget(guest);
    let who = who(guest);
    let cap = describe_cap(&usage.cap).unwrap_or_default();
    let note = match budget {
        Budget::Within => return None,
        Budget::Unmeasured => {
            format!(
                "refused {who}'s input: its cap of {cap} is on usage this session does not report"
            )
        },
        Budget::Reached => format!(
            "refused {who}'s input: it reached its cap of {cap} ({})",
            usage.describe()
        ),
    };
    Some((usage, note))
}

/// A cap given in dollars, as millionths: `None` unless positive.
pub(crate) fn dollars_to_micros(dollars: f64) -> Option<u64> {
    micros(dollars).filter(|micros| *micros > 0)
}

/// Whether a user turn in the source is the prompt tma delivered as
/// `sent`: the guest's words after tma's frame (a channel message may
/// close its tag after them), or, typed into a terminal, the words alone.
fn is_turn_of(turn: &str, sent: &str) -> bool {
    let sent = sent.trim();
    if sent.is_empty() {
        return false;
    }
    let turn = turn.trim();
    match turn.split_once(GUEST_FRAME) {
        Some((_, words)) => {
            let words = words.trim();
            words.strip_suffix("</channel>").unwrap_or(words).trim() == sent
        },
        None => turn == sent,
    }
}

#[cfg(test)]
mod tests;
