//! `RateLimiter`: a token bucket per client, on `governor`'s GCRA: `capacity` tokens, one more
//! every `refill_period / refill_tokens`. At most `max_buckets` clients are tracked; a bucket
//! that has refilled is dropped, since a fresh one is the same. Once `max_buckets` clients with
//! tokens spent are tracked, clients not yet seen share one bucket until some refill.

use std::net::IpAddr;
use std::num::NonZeroU32;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use governor::Quota;
use governor::clock::{Clock, DefaultClock, Reference};
use governor::middleware::StateInformationMiddleware;
use governor::nanos::Nanos;
use governor::state::StateStore;
use governor::state::keyed::{DashMapStateStore, ShrinkableKeyedStateStore};

/// How often refilled buckets are dropped, and how often at most while the limit of clients is
/// reached
const SWEEP_INTERVAL: Duration = Duration::from_secs(10);
const FULL_SWEEP_INTERVAL: Duration = Duration::from_millis(100);
/// The bucket clients share once `max_buckets` are tracked; no client key starts with NUL
const OVERFLOW_KEY: &str = "\0overflow";

/// What one request took from a bucket.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Probe {
    pub consumed: bool,
    pub remaining: i64,
    /// Until the next token, when none was left
    pub wait_nanos: u64,
}

/// The buckets, at most `max` of them; a client past that uses the overflow bucket.
struct Buckets {
    map: DashMapStateStore<String>,
    max: usize,
}

impl StateStore for Buckets {
    type Key = String;

    fn measure_and_replace<T, F, E>(&self, key: &String, f: F) -> Result<T, E>
    where
        F: Fn(Option<Nanos>) -> Result<(T, Nanos), E>,
    {
        if self.map.len() < self.max || self.map.contains_key(key) {
            self.map.measure_and_replace(key, f)
        } else {
            self.map.measure_and_replace(&OVERFLOW_KEY.to_owned(), f)
        }
    }
}

impl ShrinkableKeyedStateStore<String> for Buckets {
    fn retain_recent(&self, drop_below: Nanos) {
        self.map.retain_recent(drop_below);
    }

    fn shrink_to_fit(&self) {
        ShrinkableKeyedStateStore::shrink_to_fit(&self.map);
    }

    fn len(&self) -> usize {
        self.map.len()
    }

    fn is_empty(&self) -> bool {
        self.map.is_empty()
    }
}

type Gcra<C> = governor::RateLimiter<String, Buckets, C, StateInformationMiddleware>;

pub struct RateLimiter<C: Clock = DefaultClock> {
    pub capacity: i64,
    pub ipv6_prefix_length: u32,
    max_buckets: usize,
    limiter: Gcra<C>,
    clock: C,
    start: C::Instant,
    /// When refilled buckets were last dropped, in nanoseconds since `start`
    swept: AtomicU64,
}

impl RateLimiter {
    /// `max_bucket_ttl` is accepted for the configuration's sake: a bucket is dropped as soon as
    /// it has refilled, which no TTL can improve on.
    pub fn new(
        capacity: i64,
        refill_tokens: i64,
        refill_period: Duration,
        max_buckets: i64,
        _max_bucket_ttl: Duration,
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
        let burst = NonZeroU32::new(u32::try_from(capacity.max(1)).unwrap_or(u32::MAX)).unwrap_or(NonZeroU32::MIN);
        let per_token = refill_period.as_nanos() / u128::try_from(refill_tokens.max(1)).unwrap_or(1);
        let per_token = Duration::from_nanos(u64::try_from(per_token.max(1)).unwrap_or(u64::MAX));
        let quota = Quota::with_period(per_token)
            .unwrap_or_else(|| Quota::per_second(NonZeroU32::MAX))
            .allow_burst(burst);
        let max_buckets = usize::try_from(max_buckets.max(1)).unwrap_or(usize::MAX);
        let buckets = Buckets {
            map: DashMapStateStore::default(),
            max: max_buckets,
        };
        let start = clock.now();
        Self {
            capacity: i64::from(burst.get()),
            ipv6_prefix_length,
            max_buckets,
            limiter: Gcra::new(quota, buckets, clock.clone()),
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
            Err(not_until) => Probe {
                consumed: false,
                remaining: 0,
                wait_nanos: u64::try_from(not_until.wait_time_from(self.clock.now()).as_nanos()).unwrap_or(u64::MAX),
            },
        }
    }

    /// Drops the buckets that have refilled: every `SWEEP_INTERVAL`, and more often while the
    /// limit of clients is reached.
    fn sweep(&self) {
        let now = Duration::from(self.clock.now().duration_since(self.start));
        let now = u64::try_from(now.as_nanos()).unwrap_or(u64::MAX);
        let swept = self.swept.load(Ordering::Relaxed);
        let interval = if self.limiter.len() >= self.max_buckets {
            FULL_SWEEP_INTERVAL
        } else {
            SWEEP_INTERVAL
        };
        let due = u64::try_from(interval.as_nanos()).unwrap_or(u64::MAX);
        if now.saturating_sub(swept) >= due
            && self
                .swept
                .compare_exchange(swept, now, Ordering::Relaxed, Ordering::Relaxed)
                .is_ok()
        {
            self.limiter.retain_recent();
        }
    }

    /// Whether `max_buckets` clients are tracked (the filter's status is then `WARN`).
    pub fn is_full(&self) -> bool {
        self.limiter.len() >= self.max_buckets
    }

    /// The bucket key for a client address: an IPv4 address as is, an IPv6 address by its
    /// leading `ipv6_prefix_length` bits; one shared bucket for a client of unknown address.
    pub fn client_key(&self, address: Option<IpAddr>) -> String {
        client_key(address, self.ipv6_prefix_length)
    }
}

/// `RateLimiterFactory.clientKey`.
pub fn client_key(address: Option<IpAddr>, ipv6_prefix_length: u32) -> String {
    match address {
        None => "unknown".to_owned(),
        Some(IpAddr::V4(v4)) => v4.to_string(),
        // Java reads an IPv4-mapped address as the IPv4 address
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
    fn refilled_buckets_are_dropped_and_past_the_limit_new_clients_share_one() {
        let (l, clock) = limiter(1, 1, Duration::from_secs(3600), 2);
        assert!(l.try_consume("a").consumed);
        assert!(l.try_consume("b").consumed);
        assert!(l.is_full());
        assert!(l.try_consume("c").consumed, "c takes the shared bucket's token");
        assert!(!l.try_consume("d").consumed, "d shares it");
        assert!(!l.try_consume("a").consumed, "a keeps its own empty bucket");
        clock.advance(Duration::from_secs(2 * 3600 + 1));
        assert!(l.try_consume("d").consumed, "refilled buckets dropped: d has its own");
        assert!(!l.is_full());
    }

    #[test]
    fn keys_as_java_writes_them() {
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
