//! The clock a share's time limits are kept on: its TTL, the share's
//! bypass, and a guest's own time-boxed mode.
//!
//! `std::time::Instant`, and tokio's timers built on it, stop while the
//! machine sleeps (`CLOCK_UPTIME_RAW` on macOS, `CLOCK_MONOTONIC` on
//! Linux): a 30-minute share whose laptop slept an hour would still have
//! its time left on waking, against a relay that kept the socket. This
//! clock counts the sleep too, so a share or a bypass never gains time by
//! sleeping; and a wait on it ([`sleep_until`]) looks again every
//! [`RECHECK`], since a timer cannot see the sleep: a deadline that passed
//! while the machine slept is acted on within that long of waking.

use std::{
    sync::{
        OnceLock,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};

/// How often a wait on this clock looks at it again.
pub(crate) const RECHECK: Duration = Duration::from_secs(1);

/// Now, counting the time the machine slept since this process started.
/// Built on tokio's clock, so a test's paused clock moves it too.
pub(crate) fn now() -> Instant {
    tokio::time::Instant::now().into_std() + slept()
}

/// Wait until this clock reaches `deadline`.
pub(crate) async fn sleep_until(deadline: Instant) {
    loop {
        let left = deadline.saturating_duration_since(now());
        if left.is_zero() {
            return;
        }
        tokio::time::sleep(left.min(RECHECK)).await;
    }
}

/// How long the machine slept since this process first asked: a clock
/// that counts sleep, less one that does not, since then. Never goes
/// back, so two readings a moment apart cannot undo a sleep.
fn slept() -> Duration {
    static START: OnceLock<(Duration, Instant)> = OnceLock::new();
    static MOST: AtomicU64 = AtomicU64::new(0);
    let (counting, awake) = (with_sleep(), Instant::now());
    let (counting_0, awake_0) = *START.get_or_init(|| (counting, awake));
    let total = counting.saturating_sub(counting_0);
    let asleep = total.saturating_sub(awake.saturating_duration_since(awake_0));
    let asleep = u64::try_from(asleep.as_nanos()).unwrap_or(u64::MAX);
    let most = MOST.fetch_max(asleep, Ordering::Relaxed).max(asleep);
    Duration::from_nanos(most) + suspended()
}

/// A clock that keeps counting while the machine sleeps: on macOS
/// `CLOCK_MONOTONIC` (`CLOCK_UPTIME_RAW`, std's, stops), on Linux
/// `CLOCK_BOOTTIME` (std's `CLOCK_MONOTONIC` stops).
fn with_sleep() -> Duration {
    #[cfg(target_os = "linux")]
    let id = rustix::time::ClockId::Boottime;
    #[cfg(not(target_os = "linux"))]
    let id = rustix::time::ClockId::Monotonic;
    let time = rustix::time::clock_gettime(id);
    Duration::new(
        u64::try_from(time.tv_sec).unwrap_or_default(),
        u32::try_from(time.tv_nsec).unwrap_or_default(),
    )
}

/// Sleep a test said the machine had; none outside tests.
#[cfg(not(test))]
fn suspended() -> Duration {
    Duration::ZERO
}

#[cfg(test)]
fn suspended() -> Duration {
    tests::suspended()
}

#[cfg(test)]
pub(crate) mod tests {
    use std::{cell::Cell, time::Duration};

    thread_local! {
        static SUSPENDED: Cell<Duration> = const { Cell::new(Duration::ZERO) };
    }

    /// Time this thread's clock counts as slept, as if the machine slept.
    pub(super) fn suspended() -> Duration {
        SUSPENDED.with(Cell::get)
    }

    /// Put the machine to sleep for `by`, for this thread: [`super::now`]
    /// jumps on, tokio's timers do not. Tests run their link on a
    /// current-thread runtime, so its tasks see it.
    pub(crate) fn suspend(by: Duration) {
        SUSPENDED.with(|slept| slept.set(slept.get() + by));
    }

    #[test]
    fn the_clock_counts_a_suspend_and_never_goes_back() {
        let before = super::now();
        suspend(Duration::from_secs(3_600));
        let after = super::now();
        assert!(after.duration_since(before) >= Duration::from_secs(3_600));
        assert!(super::now() >= after);
    }

    /// A deadline the machine slept through ends the wait within
    /// `RECHECK` of waking, not after the time left before the sleep.
    #[tokio::test(start_paused = true)]
    async fn a_wait_ends_soon_after_a_sleep_past_its_deadline() {
        let deadline = super::now() + Duration::from_secs(30 * 60);
        let wait = tokio::spawn(super::sleep_until(deadline));
        tokio::time::sleep(Duration::from_secs(60)).await;
        assert!(!wait.is_finished());
        suspend(Duration::from_secs(60 * 60));
        let woke = tokio::time::Instant::now();
        let _ = wait.await;
        assert!(woke.elapsed() <= super::RECHECK, "{:?}", woke.elapsed());
    }
}
