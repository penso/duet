//! Abuse limits for a relay open to the internet: per-address rates and
//! counts, and per-session output bandwidth. All of them are bounded in
//! memory, whatever the number of addresses.

use std::{
    collections::HashMap,
    net::IpAddr,
    sync::{Arc, Mutex, MutexGuard},
    time::{Duration, Instant},
};

/// Guest requests an address (or a tunnel, end to end) may make a
/// minute, unless the relay says otherwise.
pub(crate) const GUEST_CALLS_PER_MINUTE: u32 = 600;

/// What one relay allows. The defaults suit a small public relay.
#[derive(Clone, Debug)]
pub struct Limits {
    /// Live sessions on the whole relay.
    pub max_sessions: usize,
    /// Live sessions opened from one address.
    pub max_sessions_per_ip: usize,
    /// Sessions one address may open per minute.
    pub sessions_per_minute: u32,
    /// Guest requests (invite pages and MCP calls) per address per minute.
    pub guest_calls_per_minute: u32,
    /// Guests connected to one session at once. A full session makes room
    /// by dropping a guest idle for five minutes.
    pub max_guests: usize,
    /// Largest guest request body, in bytes.
    pub max_body_bytes: usize,
    /// Host output a session may stream, in bytes per second. Beyond it
    /// the relay reads the host more slowly instead of dropping anything.
    pub host_bytes_per_sec: u64,
    /// A session with no host message and no guest call for this long ends.
    pub idle_timeout: Duration,
    /// Memory every session's state may hold together, in MiB: what any
    /// session may hold besides its screen ([`Limits::session_bytes`],
    /// about 2.2 MiB), its screen (about 5 MiB at the largest, 400x200;
    /// 0.3 MiB at 120x40), and its handoff offer (up to 1 MiB). A share
    /// that does not fit is refused as a full relay is, and one address
    /// may hold at most a sixteenth of it.
    pub max_session_mib: usize,
}

impl Limits {
    /// What each session reserves of [`Limits::max_session_mib`] when its
    /// host connects, before its screen and any handoff offer, in bytes.
    #[must_use]
    pub fn session_bytes(&self) -> usize {
        crate::budget::session_bytes(self.max_guests.saturating_add(crate::guest::MAX_REVIEWERS))
    }
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            max_sessions: 1_000,
            max_sessions_per_ip: 10,
            sessions_per_minute: 20,
            guest_calls_per_minute: GUEST_CALLS_PER_MINUTE,
            max_guests: crate::guest::MAX_GUESTS,
            max_body_bytes: 64 * 1024,
            host_bytes_per_sec: 256 * 1024,
            idle_timeout: Duration::from_secs(30 * 60),
            max_session_mib: 256,
        }
    }
}

/// Addresses tracked before idle ones are forgotten, and the most ever
/// tracked: past it, new addresses are refused rather than let in unmetered.
const PRUNE_AT: usize = 10_000;
const PRUNE_EVERY: Duration = Duration::from_secs(1);
const MAX_TRACKED: usize = 100_000;

/// The unit limits apply to: one IPv4 address, or one IPv6 /64, since a
/// single host usually holds a whole /64.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) enum IpKey {
    V4(u32),
    /// The address's first 64 bits.
    V6(u64),
}

impl IpKey {
    pub(crate) fn of(ip: IpAddr) -> Self {
        match ip {
            IpAddr::V4(v4) => Self::V4(v4.into()),
            IpAddr::V6(v6) => match v6.to_ipv4_mapped() {
                Some(v4) => Self::V4(v4.into()),
                None => Self::V6((u128::from(v6) >> 64) as u64),
            },
        }
    }
}

/// A token bucket: `capacity` tokens, refilled at `rate` per second.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Bucket {
    tokens: f64,
    updated: Instant,
}

impl Bucket {
    pub(crate) fn full(capacity: f64, now: Instant) -> Self {
        Self {
            tokens: capacity,
            updated: now,
        }
    }

    fn refill(&mut self, now: Instant, rate: f64, capacity: f64) {
        let elapsed = now.saturating_duration_since(self.updated).as_secs_f64();
        self.tokens = (self.tokens + elapsed * rate).min(capacity);
        self.updated = now;
    }

    /// Take one token, or say how long until one is there.
    pub(crate) fn take(&mut self, now: Instant, rate: f64, capacity: f64) -> Result<(), Duration> {
        self.refill(now, rate, capacity);
        if self.tokens >= 1.0 {
            self.tokens -= 1.0;
            return Ok(());
        }
        Err(Duration::from_secs_f64((1.0 - self.tokens) / rate))
    }

    /// Spend `amount`, going into debt if needed; returns how long to wait
    /// until the debt is paid back.
    pub(crate) fn spend(
        &mut self,
        now: Instant,
        amount: f64,
        rate: f64,
        capacity: f64,
    ) -> Duration {
        self.refill(now, rate, capacity);
        self.tokens -= amount;
        if self.tokens >= 0.0 {
            return Duration::ZERO;
        }
        Duration::from_secs_f64(-self.tokens / rate)
    }

    fn is_full(&mut self, now: Instant, rate: f64, capacity: f64) -> bool {
        self.refill(now, rate, capacity);
        self.tokens >= capacity
    }
}

/// Refused by a rate limit: try again after this long.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct RetryAfter(pub(crate) Duration);

impl RetryAfter {
    /// Whole seconds, at least one, for a `Retry-After` header.
    pub(crate) fn secs(self) -> u64 {
        self.0.as_secs_f64().ceil().max(1.0) as u64
    }
}

/// Requests per minute per address, with a minute's worth of burst.
pub(crate) struct RateLimiter {
    per_minute: f64,
    buckets: Mutex<Buckets>,
}

#[derive(Default)]
struct Buckets {
    by_key: HashMap<IpKey, Bucket>,
    /// Pruning walks every bucket, so it runs at most once a second.
    pruned: Option<Instant>,
}

impl RateLimiter {
    pub(crate) fn per_minute(per_minute: u32) -> Self {
        Self {
            per_minute: f64::from(per_minute.max(1)),
            buckets: Mutex::default(),
        }
    }

    pub(crate) fn check(&self, key: IpKey, now: Instant) -> Result<(), RetryAfter> {
        let (rate, capacity) = (self.per_minute / 60.0, self.per_minute);
        let mut buckets = lock(&self.buckets);
        if buckets.by_key.len() >= PRUNE_AT && !buckets.by_key.contains_key(&key) {
            let due = buckets
                .pruned
                .is_none_or(|at| now.saturating_duration_since(at) >= PRUNE_EVERY);
            if due {
                buckets.pruned = Some(now);
                buckets
                    .by_key
                    .retain(|_, bucket| !bucket.is_full(now, rate, capacity));
            }
            if buckets.by_key.len() >= MAX_TRACKED {
                return Err(RetryAfter(PRUNE_EVERY));
            }
        }
        buckets
            .by_key
            .entry(key)
            .or_insert_with(|| Bucket::full(capacity, now))
            .take(now, rate, capacity)
            .map_err(RetryAfter)
    }
}

/// Live sessions per address. A [`Slot`] holds one until dropped.
#[derive(Default)]
pub(crate) struct PerIp {
    counts: Arc<Mutex<HashMap<IpKey, usize>>>,
}

/// One live session counted against an address.
pub(crate) struct Slot {
    key: IpKey,
    counts: Arc<Mutex<HashMap<IpKey, usize>>>,
}

impl PerIp {
    /// Count one more session for `key`, unless it already has `max`.
    pub(crate) fn acquire(&self, key: IpKey, max: usize) -> Option<Slot> {
        let mut counts = lock(&self.counts);
        let count = counts.entry(key).or_default();
        if *count >= max {
            return None;
        }
        *count += 1;
        Some(Slot {
            key,
            counts: Arc::clone(&self.counts),
        })
    }
}

impl Slot {
    /// The address the session is counted against.
    pub(crate) fn key(&self) -> IpKey {
        self.key
    }
}

impl Drop for Slot {
    fn drop(&mut self) {
        let mut counts = lock(&self.counts);
        if let Some(count) = counts.get_mut(&self.key) {
            *count = count.saturating_sub(1);
            if *count == 0 {
                counts.remove(&self.key);
            }
        }
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

#[cfg(test)]
mod tests {
    use std::net::{Ipv4Addr, Ipv6Addr};

    use super::*;

    fn key(last: u8) -> IpKey {
        IpKey::of(IpAddr::V4(Ipv4Addr::new(203, 0, 113, last)))
    }

    #[test]
    fn rate_limit_refuses_then_refills() {
        let limiter = RateLimiter::per_minute(3);
        let now = Instant::now();
        for _ in 0..3 {
            assert_eq!(limiter.check(key(1), now), Ok(()));
        }
        let Err(retry) = limiter.check(key(1), now) else {
            panic!("a fourth request in the same instant must be refused");
        };
        assert_eq!(retry.secs(), 20, "one token comes back every 20 s");
        assert_eq!(limiter.check(key(2), now), Ok(()), "addresses are separate");
        assert_eq!(limiter.check(key(1), now + Duration::from_secs(20)), Ok(()));
    }

    #[test]
    fn idle_addresses_are_forgotten() {
        let limiter = RateLimiter::per_minute(60);
        let now = Instant::now();
        for n in 0..PRUNE_AT as u32 {
            let ip = IpAddr::V4(Ipv4Addr::from(n));
            assert_eq!(limiter.check(IpKey::of(ip), now), Ok(()));
        }
        let later = now + Duration::from_secs(120);
        assert_eq!(limiter.check(key(9), later), Ok(()));
        assert_eq!(lock(&limiter.buckets).by_key.len(), 1);
    }

    #[test]
    fn ipv6_counts_per_64() {
        let a: Ipv6Addr = "2001:db8:1:2::1".parse().unwrap_or(Ipv6Addr::LOCALHOST);
        let b: Ipv6Addr = "2001:db8:1:2:ffff::9"
            .parse()
            .unwrap_or(Ipv6Addr::LOCALHOST);
        let c: Ipv6Addr = "2001:db8:1:3::1".parse().unwrap_or(Ipv6Addr::LOCALHOST);
        assert_eq!(IpKey::of(a.into()), IpKey::of(b.into()));
        assert_ne!(IpKey::of(a.into()), IpKey::of(c.into()));
        let mapped = Ipv4Addr::new(203, 0, 113, 1).to_ipv6_mapped();
        assert_eq!(IpKey::of(mapped.into()), key(1));
    }

    #[test]
    fn sessions_per_address_are_released() {
        let per_ip = PerIp::default();
        let first = per_ip.acquire(key(1), 2);
        let second = per_ip.acquire(key(1), 2);
        assert!(first.is_some() && second.is_some());
        assert!(per_ip.acquire(key(1), 2).is_none());
        assert!(per_ip.acquire(key(2), 2).is_some());
        drop(first);
        assert!(per_ip.acquire(key(1), 2).is_some());
    }

    #[test]
    fn bandwidth_debt_is_paid_back() {
        let now = Instant::now();
        let mut bucket = Bucket::full(100.0, now);
        assert_eq!(bucket.spend(now, 50.0, 100.0, 100.0), Duration::ZERO);
        assert_eq!(
            bucket.spend(now, 250.0, 100.0, 100.0),
            Duration::from_secs(2)
        );
    }
}
