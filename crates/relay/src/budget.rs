//! The memory the relay's sessions may hold for their screens, together.
//!
//! Hosts are untrusted and choose their screen size, and the emulator
//! keeps every cell of it, twice once the alternate screen is used. The
//! session caps alone do not bound that: 1,000 sessions at the largest
//! screen would hold about 5 GB. So each session reserves what its
//! emulator may hold from one budget for the whole relay, and a share that
//! does not fit is refused as a full relay is.

use std::sync::{Arc, Mutex, MutexGuard};

/// Bytes the emulator may hold for a screen of `rows` x `cols`: the main
/// grid and the alternate one, with no scrollback.
pub(crate) fn screen_bytes(rows: u16, cols: u16) -> usize {
    2 * usize::from(rows) * usize::from(cols) * size_of::<vt100::Cell>()
}

/// What every session's screen may hold, in bytes, and what is reserved.
#[derive(Debug)]
pub(crate) struct ScreenBudget {
    limit: usize,
    used: Mutex<usize>,
}

impl ScreenBudget {
    pub(crate) fn new(limit: usize) -> Arc<Self> {
        Arc::new(Self {
            limit,
            used: Mutex::new(0),
        })
    }

    fn used(&self) -> MutexGuard<'_, usize> {
        self.used
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Reserve a `rows` x `cols` screen, or `None` when the relay has no
    /// room left for it.
    pub(crate) fn reserve(self: &Arc<Self>, rows: u16, cols: u16) -> Option<Reservation> {
        let bytes = screen_bytes(rows, cols);
        self.take(bytes).then(|| Reservation {
            budget: Some(Arc::clone(self)),
            rows,
            cols,
            bytes,
        })
    }

    fn take(&self, bytes: usize) -> bool {
        let mut used = self.used();
        match used.checked_add(bytes) {
            Some(total) if total <= self.limit => {
                *used = total;
                true
            },
            _ => false,
        }
    }

    fn give_back(&self, bytes: usize) {
        let mut used = self.used();
        *used = used.saturating_sub(bytes);
    }
}

/// One session's share of the budget, given back when the session goes.
#[derive(Debug, Default)]
pub(crate) struct Reservation {
    /// `None` for a session outside any budget: one served in the host's
    /// own process.
    budget: Option<Arc<ScreenBudget>>,
    /// The most rows and columns the screen ever had: the emulator keeps
    /// a row's cells when the screen narrows, so a reservation never
    /// shrinks.
    rows: u16,
    cols: u16,
    bytes: usize,
}

impl Reservation {
    /// Cover a screen resized to `rows` x `cols`. `false`, with nothing
    /// changed, when the budget has no room for it.
    pub(crate) fn grow_to(&mut self, rows: u16, cols: u16) -> bool {
        let (rows, cols) = (rows.max(self.rows), cols.max(self.cols));
        let bytes = screen_bytes(rows, cols);
        let more = bytes.saturating_sub(self.bytes);
        if more > 0
            && let Some(budget) = &self.budget
            && !budget.take(more)
        {
            return false;
        }
        (self.rows, self.cols, self.bytes) = (rows, cols, bytes);
        true
    }
}

impl Drop for Reservation {
    fn drop(&mut self) {
        if let Some(budget) = &self.budget {
            budget.give_back(self.bytes);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sessions_share_one_budget() {
        let budget = ScreenBudget::new(screen_bytes(40, 100));
        let first = budget.reserve(20, 100);
        assert!(first.is_some());
        let Some(mut second) = budget.reserve(10, 100) else {
            panic!("half the rest is free");
        };
        assert!(budget.reserve(20, 100).is_none(), "over the budget");
        assert!(second.grow_to(20, 100), "exactly what is left");
        assert!(!second.grow_to(21, 100), "past it");
        assert_eq!(*budget.used(), screen_bytes(40, 100));
        drop(first);
        assert_eq!(*budget.used(), screen_bytes(20, 100), "given back");
        assert!(budget.reserve(20, 100).is_some());
    }

    #[test]
    fn a_reservation_covers_the_largest_screen_seen() {
        let budget = ScreenBudget::new(usize::MAX);
        let Some(mut reservation) = budget.reserve(1, 400) else {
            panic!("an unlimited budget has room");
        };
        // Narrow and tall: the first row keeps its 400 cells.
        assert!(reservation.grow_to(200, 1));
        assert_eq!(*budget.used(), screen_bytes(200, 400));
        assert!(reservation.grow_to(10, 10), "shrinking always fits");
        assert_eq!(*budget.used(), screen_bytes(200, 400), "and frees nothing");
        drop(reservation);
        assert_eq!(*budget.used(), 0);
    }

    #[test]
    fn a_session_outside_the_budget_always_fits() {
        let mut reservation = Reservation::default();
        assert!(reservation.grow_to(u16::MAX, u16::MAX));
    }
}
