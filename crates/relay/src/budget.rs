//! The memory the relay's sessions may hold, together.
//!
//! Hosts are untrusted, and every buffer a session keeps is memory any of
//! them can make the relay hold: its screen (whose size the host chooses,
//! kept twice once the alternate screen is used), the frame being read
//! from it, its handoff offer, its conversation, desk, room and queues.
//! The session caps alone do not bound that, so each session reserves from
//! one budget for the whole relay what all of it may hold at most: a fixed
//! part when its host connects ([`session_bytes`]), its screen when it
//! opens, and its handoff while one is kept. A share that does not fit is
//! refused as a full relay is.
//!
//! One address may hold at most a [`PER_ADDRESS_SHARE`]th of the budget,
//! so a few addresses opening the largest screens cannot fill it for
//! every other host.

use std::{
    collections::HashMap,
    sync::{Arc, Mutex, MutexGuard},
};

use duet_protocol::{
    guest::MAX_NAME_BYTES,
    room::{MAX_ROOM_CHARS, ROOM_HISTORY},
    wire::{MAX_CONVERSATION_BYTES, MAX_FRAME_BYTES},
};

use crate::{host::AUDIT_QUEUE, limits::IpKey, session::TO_HOST_QUEUE, web::Desk};

/// One address may reserve at most this fraction of the budget.
pub(crate) const PER_ADDRESS_SHARE: usize = 16;

/// Largest guest message waiting for the host: a prompt of
/// `tools::MAX_TEXT` characters, four bytes each at most, and its guest.
const QUEUED_MESSAGE_BYTES: usize = 20 * 1024;

/// Largest audit entry: a guest, its address, and a code path.
const AUDIT_ENTRY_BYTES: usize = 1024;

/// What the relay keeps per guest: its entry, its room rate and mute.
const GUEST_BYTES: usize = 1024 + 4 * MAX_NAME_BYTES;

/// A room message as kept: its text and author.
const ROOM_MESSAGE_BYTES: usize = MAX_ROOM_CHARS + 256;

/// Everything else a session keeps: its label, tokens, waiters, pending
/// answers and maps.
const SLACK: usize = 64 * 1024;

/// Bytes the emulator may hold for a screen of `rows` x `cols`: the main
/// grid and the alternate one, with no scrollback.
pub(crate) fn screen_bytes(rows: u16, cols: u16) -> usize {
    2 * usize::from(rows) * usize::from(cols) * size_of::<vt100::Cell>()
}

/// What a session may hold at most besides its screen and its handoff
/// offer, for a relay that lets `guests` guests (reviewers included) in.
pub(crate) fn session_bytes(guests: usize) -> usize {
    // The host's WebSocket keeps a frame whole while it arrives.
    MAX_FRAME_BYTES
        + MAX_CONVERSATION_BYTES
        + Desk::MAX_BYTES
        + ROOM_HISTORY * ROOM_MESSAGE_BYTES
        + TO_HOST_QUEUE * QUEUED_MESSAGE_BYTES
        + AUDIT_QUEUE * AUDIT_ENTRY_BYTES
        + guests.saturating_mul(GUEST_BYTES)
        + SLACK
}

/// What every session may hold, in bytes, and what is reserved: in all,
/// and by each address.
#[derive(Debug)]
pub(crate) struct MemoryBudget {
    limit: usize,
    used: Mutex<Used>,
}

#[derive(Debug, Default)]
struct Used {
    total: usize,
    by_address: HashMap<IpKey, usize>,
}

/// Why a reservation did not fit.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum NoRoom {
    /// The relay's budget is spent.
    Relay,
    /// This address holds its whole share of it.
    Address,
}

impl MemoryBudget {
    pub(crate) fn new(limit: usize) -> Arc<Self> {
        Arc::new(Self {
            limit,
            used: Mutex::default(),
        })
    }

    fn used(&self) -> MutexGuard<'_, Used> {
        self.used
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Reserve `bytes` for a session `address` opens, or say why there is
    /// no room for it.
    pub(crate) fn reserve(
        self: &Arc<Self>,
        address: IpKey,
        bytes: usize,
    ) -> Result<Reservation, NoRoom> {
        self.take(address, bytes)?;
        Ok(Reservation {
            budget: Some(Arc::clone(self)),
            address: Some(address),
            bytes,
            ..Reservation::default()
        })
    }

    fn take(&self, address: IpKey, bytes: usize) -> Result<(), NoRoom> {
        let mut used = self.used();
        let total = used
            .total
            .checked_add(bytes)
            .filter(|total| *total <= self.limit)
            .ok_or(NoRoom::Relay)?;
        let share = self.limit / PER_ADDRESS_SHARE;
        let mine = used.by_address.get(&address).copied().unwrap_or(0);
        let mine = mine
            .checked_add(bytes)
            .filter(|mine| *mine <= share)
            .ok_or(NoRoom::Address)?;
        used.total = total;
        used.by_address.insert(address, mine);
        Ok(())
    }

    fn give_back(&self, address: IpKey, bytes: usize) {
        let mut used = self.used();
        used.total = used.total.saturating_sub(bytes);
        if let Some(mine) = used.by_address.get_mut(&address) {
            *mine = mine.saturating_sub(bytes);
            if *mine == 0 {
                used.by_address.remove(&address);
            }
        }
    }
}

/// One session's share of the budget, given back when the session goes.
#[derive(Debug, Default)]
pub(crate) struct Reservation {
    /// `None` for a session outside any budget: one served in the host's
    /// own process.
    budget: Option<Arc<MemoryBudget>>,
    address: Option<IpKey>,
    /// The most rows and columns the screen ever had: the emulator keeps
    /// a row's cells when the screen narrows, so a screen's part never
    /// shrinks.
    rows: u16,
    cols: u16,
    /// What the handoff offer kept now holds.
    handoff: usize,
    /// Everything reserved.
    bytes: usize,
}

impl Reservation {
    /// Take `more` bytes, or nothing when the budget has no room.
    fn take(&mut self, more: usize) -> Result<(), NoRoom> {
        if more > 0
            && let (Some(budget), Some(address)) = (&self.budget, self.address)
        {
            budget.take(address, more)?;
        }
        self.bytes = self.bytes.saturating_add(more);
        Ok(())
    }

    fn give_back(&mut self, less: usize) {
        if let (Some(budget), Some(address)) = (&self.budget, self.address) {
            budget.give_back(address, less);
        }
        self.bytes = self.bytes.saturating_sub(less);
    }

    /// Cover a screen of `rows` x `cols`; with no room for it, nothing
    /// changes.
    pub(crate) fn grow_to(&mut self, rows: u16, cols: u16) -> Result<(), NoRoom> {
        let (rows, cols) = (rows.max(self.rows), cols.max(self.cols));
        let more = screen_bytes(rows, cols).saturating_sub(screen_bytes(self.rows, self.cols));
        self.take(more)?;
        (self.rows, self.cols) = (rows, cols);
        Ok(())
    }

    /// Cover a handoff offer of `bytes` in place of the one kept before;
    /// `0` when none is kept. `false`, with nothing reserved for an offer,
    /// when the budget has no room for it.
    pub(crate) fn hold_handoff(&mut self, bytes: usize) -> bool {
        let before = std::mem::take(&mut self.handoff);
        self.give_back(before);
        if self.take(bytes).is_err() {
            return false;
        }
        self.handoff = bytes;
        true
    }
}

impl Drop for Reservation {
    fn drop(&mut self) {
        let bytes = self.bytes;
        self.give_back(bytes);
    }
}

#[cfg(test)]
mod tests {
    use std::net::{IpAddr, Ipv4Addr};

    use super::*;

    fn address(last: u8) -> IpKey {
        IpKey::of(IpAddr::V4(Ipv4Addr::new(203, 0, 113, last)))
    }

    fn used(budget: &MemoryBudget) -> usize {
        budget.used().total
    }

    #[test]
    fn sessions_share_one_budget() {
        let limit = PER_ADDRESS_SHARE * screen_bytes(40, 100);
        let budget = MemoryBudget::new(limit);
        let held: Vec<_> = (0..u8::try_from(PER_ADDRESS_SHARE).unwrap_or(u8::MAX))
            .map(|n| budget.reserve(address(n), screen_bytes(20, 100)))
            .collect();
        assert!(held.iter().all(Result::is_ok));
        let Ok(mut last) = budget.reserve(address(200), 0) else {
            panic!("an empty reservation always fits");
        };
        assert!(
            last.grow_to(40, 100).is_ok(),
            "a share is a screen of 40x100"
        );
        assert_eq!(
            used(&budget),
            PER_ADDRESS_SHARE * screen_bytes(20, 100) + screen_bytes(40, 100)
        );
        assert_eq!(
            budget.reserve(address(201), limit).err(),
            Some(NoRoom::Relay),
            "over the budget"
        );
        drop(held);
        drop(last);
        assert_eq!(used(&budget), 0, "all given back");
        assert!(budget.used().by_address.is_empty(), "and forgotten");
    }

    #[test]
    fn one_address_holds_at_most_its_share() {
        let share = screen_bytes(40, 100);
        let budget = MemoryBudget::new(PER_ADDRESS_SHARE * share);
        let Ok(mut first) = budget.reserve(address(1), share / 2) else {
            panic!("half a share fits");
        };
        let Ok(second) = budget.reserve(address(1), share / 2) else {
            panic!("and the other half");
        };
        assert_eq!(
            budget.reserve(address(1), 1).err(),
            Some(NoRoom::Address),
            "past its share"
        );
        assert!(!first.hold_handoff(1), "a handoff counts too");
        assert!(
            budget.reserve(address(2), share).is_ok(),
            "others still fit"
        );
        drop(second);
        assert!(budget.reserve(address(1), share / 2).is_ok());
    }

    #[test]
    fn a_reservation_covers_the_largest_screen_seen() {
        let budget = MemoryBudget::new(usize::MAX);
        let Ok(mut reservation) = budget.reserve(address(1), 100) else {
            panic!("an unlimited budget has room");
        };
        assert!(reservation.grow_to(1, 400).is_ok());
        // Narrow and tall: the first row keeps its 400 cells.
        assert!(reservation.grow_to(200, 1).is_ok());
        assert_eq!(used(&budget), 100 + screen_bytes(200, 400));
        assert!(reservation.grow_to(10, 10).is_ok(), "shrinking always fits");
        assert_eq!(used(&budget), 100 + screen_bytes(200, 400), "frees nothing");
        drop(reservation);
        assert_eq!(used(&budget), 0);
    }

    #[test]
    fn a_handoff_is_held_while_kept() {
        let budget = MemoryBudget::new(PER_ADDRESS_SHARE * 1000);
        let Ok(mut reservation) = budget.reserve(address(1), 100) else {
            panic!("room for the session");
        };
        assert!(reservation.hold_handoff(800));
        assert_eq!(used(&budget), 900);
        assert!(reservation.hold_handoff(500), "a new offer replaces it");
        assert_eq!(used(&budget), 600);
        assert!(!reservation.hold_handoff(1000), "past the share");
        assert_eq!(used(&budget), 100, "the refused offer holds nothing");
        assert!(reservation.hold_handoff(0));
        drop(reservation);
        assert_eq!(used(&budget), 0);
    }

    #[test]
    fn a_session_outside_the_budget_always_fits() {
        let mut reservation = Reservation::default();
        assert!(reservation.grow_to(u16::MAX, u16::MAX).is_ok());
        assert!(reservation.hold_handoff(usize::MAX));
    }

    /// The per-session part covers the largest buffers the relay keeps,
    /// measured by their JSON, which is never shorter than their text.
    #[test]
    fn the_session_part_covers_its_largest_messages() {
        use duet_protocol::{
            Input,
            guest::{Guest, Role},
            wire::RelayMessage,
        };
        let guest = Guest {
            id: "g".repeat(32),
            name: "n".repeat(MAX_NAME_BYTES),
            client: "c".repeat(MAX_NAME_BYTES),
            role: Role::Guest,
        };
        let prompt = RelayMessage::Input {
            request_id: u64::MAX,
            input: Input::Prompt {
                text: "\u{10ffff}".repeat(crate::tools::MAX_TEXT),
            },
            guest: Some(guest),
        };
        let json = serde_json::to_string(&prompt).unwrap_or_default();
        assert!(json.len() <= QUEUED_MESSAGE_BYTES, "{}", json.len());
        // docs/deploy.md states these figures: keep them true.
        assert_eq!(session_bytes(20), 2_194_400);
        assert_eq!(screen_bytes(40, 120), 307_200);
        assert_eq!(screen_bytes(200, 400), 5_120_000);
        assert_eq!(duet_protocol::handoff::MAX_WIRE_BYTES, 1_032_192);
    }
}
