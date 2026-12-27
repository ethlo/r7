//! `RateLimiterFactory`: a token bucket per client, as Bucket4j keeps one with a greedy refill
//! (`refill_tokens` spread evenly over every `refill_period`), the buckets bounded in number
//! (`max_buckets`) and dropped after `max_bucket_ttl` unused.

use std::collections::{BTreeSet, HashMap};
use std::net::IpAddr;
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

/// Nanoseconds on one clock for every bucket.
fn now_nanos() -> u64 {
    static START: OnceLock<Instant> = OnceLock::new();
    u64::try_from(START.get_or_init(Instant::now).elapsed().as_nanos()).unwrap_or(u64::MAX)
}

/// What one request took from a bucket.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Probe {
    pub consumed: bool,
    pub remaining: i64,
    /// Until the next token, when none was left
    pub wait_nanos: u64,
}

#[derive(Debug, Clone)]
struct Bucket {
    available: i64,
    last_refill: u64,
    /// Refill carried over below one token, in token-nanoseconds
    rounding: u128,
    last_access: u64,
}

pub struct RateLimiter {
    pub capacity: i64,
    refill_tokens: i64,
    period_nanos: u128,
    max_buckets: usize,
    ttl_nanos: u64,
    pub ipv6_prefix_length: u32,
    buckets: Mutex<Buckets>,
}

/// The buckets, with an index by last use so expiry and eviction take the oldest first instead
/// of scanning every bucket
#[derive(Default)]
struct Buckets {
    by_key: HashMap<String, Bucket>,
    by_access: BTreeSet<(u64, String)>,
}

impl Buckets {
    fn remove(&mut self, key: &str) {
        if let Some(bucket) = self.by_key.remove(key) {
            self.by_access.remove(&(bucket.last_access, key.to_owned()));
        }
    }

    fn remove_oldest(&mut self) {
        if let Some((_, key)) = self.by_access.pop_first() {
            self.by_key.remove(&key);
        }
    }

    fn oldest(&self) -> Option<u64> {
        self.by_access.first().map(|(last_access, _)| *last_access)
    }
}

impl RateLimiter {
    pub fn new(
        capacity: i64,
        refill_tokens: i64,
        refill_period: Duration,
        max_buckets: i64,
        ttl: Duration,
        ipv6_prefix_length: u32,
    ) -> Self {
        Self {
            capacity: capacity.max(1),
            refill_tokens: refill_tokens.max(1),
            period_nanos: refill_period.as_nanos().max(1),
            max_buckets: usize::try_from(max_buckets.max(1)).unwrap_or(usize::MAX),
            ttl_nanos: u64::try_from(ttl.as_nanos()).unwrap_or(u64::MAX),
            ipv6_prefix_length,
            buckets: Mutex::new(Buckets::default()),
        }
    }

    /// One token for `key`, from its bucket (a full one for a client not seen within the TTL).
    pub fn try_consume(&self, key: &str) -> Probe {
        self.try_consume_at(key, now_nanos())
    }

    fn try_consume_at(&self, key: &str, now: u64) -> Probe {
        let Ok(mut buckets) = self.buckets.lock() else {
            return Probe {
                consumed: true,
                remaining: self.capacity,
                wait_nanos: 0,
            };
        };
        let expired = |last_access: u64| now.saturating_sub(last_access) >= self.ttl_nanos;
        if buckets.by_key.get(key).is_some_and(|b| expired(b.last_access)) {
            buckets.remove(key);
        }
        if !buckets.by_key.contains_key(key) && buckets.by_key.len() >= self.max_buckets {
            while buckets.oldest().is_some_and(expired) {
                buckets.remove_oldest();
            }
            if buckets.by_key.len() >= self.max_buckets {
                // Full of live buckets: the one unused longest goes
                buckets.remove_oldest();
            }
        }
        let Buckets { by_key, by_access } = &mut *buckets;
        let bucket = match by_key.get_mut(key) {
            Some(bucket) => {
                by_access.remove(&(bucket.last_access, key.to_owned()));
                bucket
            }
            None => by_key.entry(key.to_owned()).or_insert(Bucket {
                available: self.capacity,
                last_refill: now,
                rounding: 0,
                last_access: now,
            }),
        };
        // Times are read before the lock is had, so a request may bring an older one than the
        // last: never move the bucket back
        let now = now.max(bucket.last_access).max(bucket.last_refill);
        bucket.last_access = now;
        by_access.insert((now, key.to_owned()));
        self.refill(bucket, now);
        if bucket.available >= 1 {
            bucket.available -= 1;
            return Probe {
                consumed: true,
                remaining: bucket.available,
                wait_nanos: 0,
            };
        }
        let deficit = (1 - bucket.available) as u128;
        let needed = (deficit * self.period_nanos).saturating_sub(bucket.rounding);
        let wait = needed.div_ceil(self.refill_tokens as u128);
        Probe {
            consumed: false,
            remaining: bucket.available.max(0),
            wait_nanos: u64::try_from(wait).unwrap_or(u64::MAX),
        }
    }

    fn refill(&self, bucket: &mut Bucket, now: u64) {
        let elapsed = u128::from(now.saturating_sub(bucket.last_refill));
        bucket.last_refill = now;
        let total = elapsed * self.refill_tokens as u128 + bucket.rounding;
        let tokens = total / self.period_nanos;
        bucket.rounding = total % self.period_nanos;
        let filled = (bucket.available as i128).saturating_add(i128::try_from(tokens).unwrap_or(i128::MAX));
        if filled >= self.capacity as i128 {
            bucket.available = self.capacity;
            bucket.rounding = 0;
        } else {
            bucket.available = filled as i64;
        }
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

    const SECOND: u64 = 1_000_000_000;

    fn limiter(capacity: i64, tokens: i64, period: Duration) -> RateLimiter {
        RateLimiter::new(capacity, tokens, period, 10, Duration::from_secs(60), 64)
    }

    #[test]
    fn a_full_bucket_empties_then_refills_greedily() {
        let l = limiter(2, 2, Duration::from_secs(1));
        assert_eq!(l.try_consume_at("a", 0).remaining, 1);
        assert_eq!(l.try_consume_at("a", 0).remaining, 0);
        let refused = l.try_consume_at("a", 0);
        assert!(!refused.consumed);
        // Two tokens a second, spread out: one every half second
        assert_eq!(refused.wait_nanos, SECOND / 2);
        assert!(!l.try_consume_at("a", SECOND / 2 - 1).consumed);
        assert!(l.try_consume_at("a", SECOND / 2).consumed);
        // Another client has its own bucket
        assert_eq!(l.try_consume_at("b", SECOND / 2).remaining, 1);
    }

    #[test]
    fn a_time_older_than_the_buckets_last_never_refills_twice() {
        // One token a second; times read before the lock may arrive out of order
        let l = limiter(1, 1, Duration::from_secs(1));
        assert!(l.try_consume_at("a", 0).consumed);
        assert!(!l.try_consume_at("a", 500_000_000).consumed);
        assert!(!l.try_consume_at("a", 250_000_000).consumed);
        assert!(!l.try_consume_at("a", 750_000_000).consumed);
        assert!(l.try_consume_at("a", 1_000_000_000).consumed);
    }

    #[test]
    fn refill_never_passes_capacity() {
        let l = limiter(3, 1, Duration::from_millis(10));
        l.try_consume_at("a", 0);
        assert_eq!(l.try_consume_at("a", 100 * SECOND).remaining, 2);
    }

    #[test]
    fn an_idle_bucket_expires_and_the_oldest_goes_when_full() {
        let l = RateLimiter::new(1, 1, Duration::from_secs(3600), 2, Duration::from_secs(10), 64);
        assert!(l.try_consume_at("a", 0).consumed);
        assert!(!l.try_consume_at("a", SECOND).consumed);
        assert!(
            l.try_consume_at("a", 11 * SECOND).consumed,
            "expired: a full bucket again"
        );
        l.try_consume_at("b", 12 * SECOND);
        l.try_consume_at("c", 13 * SECOND);
        assert!(
            l.try_consume_at("a", 14 * SECOND).consumed,
            "a was the oldest and was evicted"
        );
    }

    #[test]
    fn a_bucket_used_again_is_no_longer_the_oldest() {
        let l = RateLimiter::new(1, 1, Duration::from_secs(3600), 2, Duration::from_secs(60), 64);
        assert!(l.try_consume_at("a", 0).consumed);
        assert!(l.try_consume_at("b", SECOND).consumed);
        assert!(!l.try_consume_at("a", 2 * SECOND).consumed, "a used again");
        assert!(l.try_consume_at("c", 3 * SECOND).consumed, "b goes, not a");
        assert!(!l.try_consume_at("a", 4 * SECOND).consumed, "a kept its empty bucket");
        assert!(l.try_consume_at("b", 5 * SECOND).consumed, "b came back full");
        let buckets = l.buckets.lock().unwrap();
        assert_eq!(buckets.by_key.len(), buckets.by_access.len());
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
