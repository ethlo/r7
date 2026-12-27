//! Request ids as Java's `SortableRequestIdGenerator` makes them: 16 base58 characters, the
//! first 8 the time in milliseconds so ids sort by when they were made, the last 8 random.

use std::cell::Cell;
use std::hash::{BuildHasher, Hasher};
use std::time::{SystemTime, UNIX_EPOCH};

const ALPHABET: &[u8; 58] = b"123456789ABCDEFGHJKLMNPQRSTUVWXYZabcdefghijkmnopqrstuvwxyz";
const TIMESTAMP_CHARS: usize = 8;
const TOTAL: usize = 16;

thread_local! {
    static STATE: Cell<u64> = Cell::new(seed());
}

/// A seed no two threads share: std's per-process random hash keys, mixed with the thread.
fn seed() -> u64 {
    let mut hasher = std::collections::hash_map::RandomState::new().build_hasher();
    hasher.write_u64(
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos() as u64),
    );
    hasher.write(format!("{:?}", std::thread::current().id()).as_bytes());
    hasher.finish() | 1
}

/// xorshift64*: ids need to be unpredictable enough not to collide, not secret.
pub(crate) fn next_random() -> u64 {
    STATE.with(|state| {
        let mut x = state.get();
        x ^= x >> 12;
        x ^= x << 25;
        x ^= x >> 27;
        state.set(x);
        x.wrapping_mul(0x2545_F491_4F6C_DD1D)
    })
}

/// A new request id.
pub fn generate() -> String {
    let millis = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as u64);
    of(millis, next_random() & i64::MAX as u64)
}

fn of(mut timestamp: u64, mut random: u64) -> String {
    let mut buffer = [0u8; TOTAL];
    for slot in buffer[..TIMESTAMP_CHARS].iter_mut().rev() {
        *slot = ALPHABET[(timestamp % 58) as usize];
        timestamp /= 58;
    }
    for slot in buffer[TIMESTAMP_CHARS..].iter_mut().rev() {
        *slot = ALPHABET[(random % 58) as usize];
        random /= 58;
    }
    // Every character is from the base58 alphabet: ASCII
    String::from_utf8_lossy(&buffer).into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ids_are_java_shaped() {
        // As SortableRequestIdGenerator writes 2026-12-27T00:00:00Z with random 0
        let id = of(1_798_329_600_000, 0);
        assert_eq!(id.len(), 16);
        assert!(id.ends_with("11111111"));
        assert!(generate().bytes().all(|b| ALPHABET.contains(&b)));
        assert_ne!(generate(), generate());
    }
}
