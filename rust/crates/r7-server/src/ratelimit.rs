//! `RateLimiter`: a token bucket per client, on `governor`'s GCRA: `capacity` tokens, one more
//! every `refill_period / refill_tokens`. A bucket that has refilled is dropped, since a fresh one
//! is the same. At most `max_buckets` clients are tracked: past that, a new client's bucket
//! replaces the one used longest ago.

use std::collections::{BTreeMap, HashMap};
use std::net::IpAddr;
use std::num::NonZeroU32;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use governor::Quota;
use governor::clock::{Clock, DefaultClock, Reference};
use governor::middleware::StateInformationMiddleware;
use governor::nanos::Nanos;
use governor::state::StateStore;
use governor::state::keyed::ShrinkableKeyedStateStore;

use crate::report::{ComponentStatus, Health};

/// How often refilled buckets are dropped
const SWEEP_INTERVAL: Duration = Duration::from_secs(10);

/// What one request took from a bucket.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Probe {
    pub consumed: bool,
    pub remaining: i64,
    /// Until the next token, when none was left
    pub wait_nanos: u64,
}

/// The buckets (each client's GCRA arrival time), at most `max`, ordered by last use.
struct Buckets {
    max: usize,
    lru: Mutex<Lru>,
}

#[derive(Default)]
struct Lru {
    /// Each client's arrival time and its place in `order`
    by_key: HashMap<String, (Nanos, u64)>,
    order: BTreeMap<u64, String>,
    next: u64,
}

impl Buckets {
    fn lru(&self) -> MutexGuard<'_, Lru> {
        self.lru.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

impl Lru {
    /// Records a use of `key`: its place moves to the newest, and a new key past `max` replaces
    /// the key used longest ago.
    fn touch(&mut self, key: &str, tat: Nanos, max: usize) {
        self.next += 1;
        let place = self.next;
        match self.by_key.get_mut(key) {
            Some(entry) => {
                self.order.remove(&entry.1);
                *entry = (tat, place);
            }
            None => {
                if self.by_key.len() >= max
                    && let Some((_, oldest)) = self.order.pop_first()
                {
                    self.by_key.remove(&oldest);
                }
                self.by_key.insert(key.to_owned(), (tat, place));
            }
        }
        self.order.insert(place, key.to_owned());
    }
}

impl StateStore for Buckets {
    type Key = String;

    fn measure_and_replace<T, F, E>(&self, key: &String, f: F) -> Result<T, E>
    where
        F: Fn(Option<Nanos>) -> Result<(T, Nanos), E>,
    {
        let mut lru = self.lru();
        let prev = lru.by_key.get(key).map(|(tat, _)| *tat);
        match f(prev) {
            Ok((outcome, tat)) => {
                lru.touch(key, tat, self.max);
                Ok(outcome)
            }
            Err(refused) => {
                // A refused client is still a client in use
                if let Some(tat) = prev {
                    lru.touch(key, tat, self.max);
                }
                Err(refused)
            }
        }
    }
}

impl ShrinkableKeyedStateStore<String> for Buckets {
    /// Drops refilled buckets from the one used longest ago, stopping at the first that has not
    /// refilled: work in proportion to what is dropped, never a scan of every bucket. A refilled
    /// bucket used more recently waits for a later sweep.
    fn retain_recent(&self, drop_below: Nanos) {
        let mut lru = self.lru();
        let Lru { by_key, order, .. } = &mut *lru;
        while let Some(entry) = order.first_entry() {
            match by_key.get(entry.get()) {
                Some((tat, _)) if *tat >= drop_below => break,
                _ => {
                    by_key.remove(&entry.remove());
                }
            }
        }
    }

    fn len(&self) -> usize {
        self.lru().by_key.len()
    }

    fn is_empty(&self) -> bool {
        self.lru().by_key.is_empty()
    }
}

type Gcra<C> = governor::RateLimiter<String, Buckets, C, StateInformationMiddleware>;

pub struct RateLimiter<C: Clock = DefaultClock> {
    pub capacity: i64,
    pub ipv6_prefix_length: u32,
    max_buckets: usize,
    limiter: Gcra<C>,
    rejected: AtomicU64,
    clock: C,
    start: C::Instant,
    /// When refilled buckets were last dropped, in nanoseconds since `start`
    swept: AtomicU64,
}

impl RateLimiter {
    pub fn new(
        capacity: i64,
        refill_tokens: i64,
        refill_period: Duration,
        max_buckets: i64,
        ipv6_prefix_length: u32,
    ) -> Self {
        Self::with_clock(
            capacity,
            refill_tokens,
            refill_period,
            max_buckets,
            ipv6_prefix_length,
            DefaultClock::default(),
        )
    }
}

impl<C: Clock + Clone> RateLimiter<C> {
    fn with_clock(
        capacity: i64,
        refill_tokens: i64,
        refill_period: Duration,
        max_buckets: i64,
        ipv6_prefix_length: u32,
        clock: C,
    ) -> Self {
        // Validation keeps capacity within 1..=u32::MAX (RATE_LIMITER_MAX_CAPACITY) and a full
        // refill within i64 nanoseconds, so neither fallback below is ever taken for a loaded
        // route
        let burst = NonZeroU32::new(u32::try_from(capacity.max(1)).unwrap_or(u32::MAX)).unwrap_or(NonZeroU32::MIN);
        let per_token = refill_period.as_nanos() / u128::try_from(refill_tokens.max(1)).unwrap_or(1);
        let per_token = Duration::from_nanos(u64::try_from(per_token.max(1)).unwrap_or(u64::MAX));
        let quota = Quota::with_period(per_token)
            .unwrap_or_else(|| Quota::per_second(NonZeroU32::MAX))
            .allow_burst(burst);
        let max_buckets = usize::try_from(max_buckets.max(1)).unwrap_or(usize::MAX);
        let buckets = Buckets {
            max: max_buckets,
            lru: Mutex::new(Lru::default()),
        };
        let start = clock.now();
        Self {
            capacity: i64::from(burst.get()),
            ipv6_prefix_length,
            max_buckets,
            limiter: Gcra::new(quota, buckets, clock.clone()),
            rejected: AtomicU64::new(0),
            clock,
            start,
            swept: AtomicU64::new(0),
        }
    }

    /// One token for `key`, from its bucket (a full one for a client not tracked).
    pub fn try_consume(&self, key: &str) -> Probe {
        self.sweep();
        match self.limiter.check_key(&key.to_owned()) {
            Ok(snapshot) => Probe {
                consumed: true,
                remaining: i64::from(snapshot.remaining_burst_capacity()),
                wait_nanos: 0,
            },
            Err(not_until) => {
                self.rejected.fetch_add(1, Ordering::Relaxed);
                Probe {
                    consumed: false,
                    remaining: 0,
                    wait_nanos: u64::try_from(not_until.wait_time_from(self.clock.now()).as_nanos())
                        .unwrap_or(u64::MAX),
                }
            }
        }
    }

    /// Drops the buckets that have refilled, every `SWEEP_INTERVAL`.
    fn sweep(&self) {
        let now = Duration::from(self.clock.now().duration_since(self.start));
        let now = u64::try_from(now.as_nanos()).unwrap_or(u64::MAX);
        let swept = self.swept.load(Ordering::Relaxed);
        let due = u64::try_from(SWEEP_INTERVAL.as_nanos()).unwrap_or(u64::MAX);
        if now.saturating_sub(swept) >= due
            && self
                .swept
                .compare_exchange(swept, now, Ordering::Relaxed, Ordering::Relaxed)
                .is_ok()
        {
            self.limiter.retain_recent();
        }
    }

    /// A warning once `max_buckets` clients are tracked: buckets are then replaced before they
    /// refill.
    pub fn status(&self) -> ComponentStatus {
        self.sweep();
        let tracked = self.limiter.len();
        let full = tracked >= self.max_buckets;
        ComponentStatus {
            health: if full { Health::Warn } else { Health::Ok },
            detail: full.then(|| {
                format!(
                    "Tracking max_buckets ({}) clients: idle ones are evicted early",
                    self.max_buckets
                )
            }),
            values: vec![
                ("rejected_requests", self.rejected.load(Ordering::Relaxed)),
                ("tracked_clients", tracked as u64),
            ],
        }
    }

    /// The bucket key for a client address: an IPv4 address as is, an IPv6 address by its
    /// leading `ipv6_prefix_length` bits; one shared bucket for a client of unknown address.
    pub fn client_key(&self, address: Option<IpAddr>) -> String {
        client_key(address, self.ipv6_prefix_length)
    }
}

/// What a client's requests are counted under: an IPv4 address, or an IPv6 one's prefix.
pub fn client_key(address: Option<IpAddr>, ipv6_prefix_length: u32) -> String {
    match address {
        None => "unknown".to_owned(),
        Some(IpAddr::V4(v4)) => v4.to_string(),
        // An IPv4-mapped address is the IPv4 address
        Some(IpAddr::V6(v6)) if v6.to_ipv4_mapped().is_some() => {
            v6.to_ipv4_mapped().map(|v4| v4.to_string()).unwrap_or_default()
        }
        Some(IpAddr::V6(v6)) => {
            let mut bytes = v6.octets();
            let full = (ipv6_prefix_length / 8) as usize;
            let bits = ipv6_prefix_length % 8;
            if full < bytes.len() {
                bytes[full] &= (0xFFu16 << (8 - bits)) as u8;
                for b in bytes.iter_mut().skip(full + 1) {
                    *b = 0;
                }
            }
            let hex: String = bytes.iter().map(|b| format!("{b:02x}")).collect();
            format!("{hex}/{ipv6_prefix_length}")
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use governor::clock::FakeRelativeClock;

    fn limiter(
        capacity: i64,
        tokens: i64,
        period: Duration,
        max: i64,
    ) -> (RateLimiter<FakeRelativeClock>, FakeRelativeClock) {
        let clock = FakeRelativeClock::default();
        (
            RateLimiter::with_clock(capacity, tokens, period, max, 64, clock.clone()),
            clock,
        )
    }

    #[test]
    fn a_full_bucket_empties_then_refills_evenly() {
        let (l, clock) = limiter(2, 2, Duration::from_secs(1), 10);
        assert_eq!(l.try_consume("a").remaining, 1);
        assert_eq!(l.try_consume("a").remaining, 0);
        let refused = l.try_consume("a");
        assert!(!refused.consumed);
        // Two tokens a second, spread out: one every half second
        assert_eq!(refused.wait_nanos, 500_000_000);
        clock.advance(Duration::from_millis(499));
        assert!(!l.try_consume("a").consumed);
        clock.advance(Duration::from_millis(1));
        assert!(l.try_consume("a").consumed);
        // Another client has its own bucket
        assert_eq!(l.try_consume("b").remaining, 1);
    }

    #[test]
    fn refill_never_passes_capacity() {
        let (l, clock) = limiter(3, 1, Duration::from_millis(10), 10);
        l.try_consume("a");
        clock.advance(Duration::from_secs(100));
        assert_eq!(l.try_consume("a").remaining, 2);
    }

    #[test]
    fn past_the_limit_a_new_client_replaces_the_bucket_used_longest_ago() {
        let (l, clock) = limiter(1, 1, Duration::from_secs(3600), 2);
        assert!(l.try_consume("a").consumed);
        assert!(l.try_consume("b").consumed);
        assert!(!l.try_consume("a").consumed, "a used again: b is now the oldest");
        let status = l.status();
        assert_eq!(status.health, Health::Warn);
        assert!(status.detail.is_some_and(|d| d.starts_with("Tracking max_buckets (")));
        assert!(l.try_consume("c").consumed, "c has its own bucket");
        assert!(!l.try_consume("c").consumed);
        assert!(!l.try_consume("a").consumed, "a kept its empty bucket");
        assert!(l.try_consume("b").consumed, "b was replaced: a full bucket again");
        clock.advance(Duration::from_secs(2 * 3600 + 1));
        l.try_consume("d");
        assert_eq!(l.status().health, Health::Ok, "refilled buckets dropped");
    }

    #[test]
    fn a_client_is_an_address_or_an_ipv6_prefix() {
        assert_eq!(client_key(None, 64), "unknown");
        assert_eq!(client_key(Some("192.0.2.7".parse().unwrap()), 64), "192.0.2.7");
        assert_eq!(client_key(Some("::ffff:192.0.2.7".parse().unwrap()), 64), "192.0.2.7");
        assert_eq!(
            client_key(Some("2001:db8:1:2:3:4:5:6".parse().unwrap()), 64),
            "20010db8000100020000000000000000/64"
        );
        assert_eq!(
            client_key(Some("2001:db8:1:2ff::".parse().unwrap()), 60),
            "20010db8000102f00000000000000000/60"
        );
        assert_eq!(
            client_key(Some("2001:db8::1".parse().unwrap()), 128),
            "20010db8000000000000000000000001/128"
        );
    }
}
