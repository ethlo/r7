//! What went over the gateway's port since it opened, as the management port shows it (Java's
//! `ListenerStatistics`).

use std::sync::Arc;
use std::sync::atomic::{AtomicI64, AtomicU64, Ordering::Relaxed};
use std::time::Instant;

use serde::Serialize;

use crate::workers;

/// One worker's part of the counts, so that no two threads write to one cache line for them.
#[repr(align(128))]
#[derive(Default)]
struct Shard {
    requests: AtomicU64,
    errors: AtomicU64,
    bytes_sent: AtomicU64,
    bytes_received: AtomicU64,
    nanos: AtomicU64,
    max_nanos: AtomicU64,
}

/// How many there are now, and the most there have been at once.
#[derive(Default)]
struct Level {
    now: AtomicI64,
    most: AtomicI64,
}

impl Level {
    fn up(&self) {
        let now = self.now.fetch_add(1, Relaxed) + 1;
        if now > self.most.load(Relaxed) {
            self.most.fetch_max(now, Relaxed);
        }
    }

    fn down(&self) {
        self.now.fetch_sub(1, Relaxed);
    }
}

pub struct ListenerStats {
    shards: Box<[Shard]>,
    connections: Level,
    requests: Level,
}

impl Default for ListenerStats {
    fn default() -> Self {
        Self {
            shards: (0..workers::count()).map(|_| Shard::default()).collect(),
            connections: Level::default(),
            requests: Level::default(),
        }
    }
}

/// The counts as the status JSON has them.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize)]
pub struct View {
    pub request_count: u64,
    pub bytes_sent: u64,
    pub bytes_received: u64,
    /// Requests that ended in a 500
    pub error_count: u64,
    pub processing_time_nanos: u64,
    pub max_processing_time_nanos: u64,
    pub active_connections: i64,
    pub max_active_connections: i64,
    pub active_requests: i64,
    pub max_active_requests: i64,
}

impl ListenerStats {
    pub fn view(&self) -> View {
        let mut view = View {
            active_connections: self.connections.now.load(Relaxed),
            max_active_connections: self.connections.most.load(Relaxed),
            active_requests: self.requests.now.load(Relaxed),
            max_active_requests: self.requests.most.load(Relaxed),
            ..View::default()
        };
        for shard in &self.shards {
            view.request_count += shard.requests.load(Relaxed);
            view.error_count += shard.errors.load(Relaxed);
            view.bytes_sent += shard.bytes_sent.load(Relaxed);
            view.bytes_received += shard.bytes_received.load(Relaxed);
            view.processing_time_nanos += shard.nanos.load(Relaxed);
            view.max_processing_time_nanos = view.max_processing_time_nanos.max(shard.max_nanos.load(Relaxed));
        }
        view
    }

    fn shard(&self) -> &Shard {
        &self.shards[workers::current() % self.shards.len()]
    }
}

/// An open client connection, or the tunnel it became, counted until it is dropped.
pub struct Connected(Arc<ListenerStats>);

impl Connected {
    pub fn new(stats: &Arc<ListenerStats>) -> Self {
        stats.connections.up();
        Self(stats.clone())
    }
}

impl Drop for Connected {
    fn drop(&mut self) {
        self.0.connections.down();
    }
}

/// A request being served. What it came to is counted when it is dropped, its answer sent or given
/// up on.
pub struct Served {
    stats: Arc<ListenerStats>,
    since: Instant,
    pub status: u16,
    pub bytes_sent: u64,
    /// Besides `body`
    pub bytes_received: u64,
    /// The client's body, if it was read
    pub body: Option<crate::body::ClientOutcome>,
}

impl Served {
    pub fn new(stats: &Arc<ListenerStats>, since: Instant, bytes_received: u64) -> Self {
        stats.requests.up();
        // Now, not when it is over: a request that is active is one of those counted
        stats.shard().requests.fetch_add(1, Relaxed);
        Self {
            stats: stats.clone(),
            since,
            status: 0,
            bytes_sent: 0,
            bytes_received,
            body: None,
        }
    }
}

impl Drop for Served {
    fn drop(&mut self) {
        self.stats.requests.down();
        let shard = self.stats.shard();
        if self.status == 500 {
            shard.errors.fetch_add(1, Relaxed);
        }
        shard.bytes_sent.fetch_add(self.bytes_sent, Relaxed);
        let body = self.body.as_ref().map_or(0, crate::body::ClientOutcome::read);
        shard.bytes_received.fetch_add(self.bytes_received + body, Relaxed);
        let nanos = u64::try_from(self.since.elapsed().as_nanos()).unwrap_or(u64::MAX);
        shard.nanos.fetch_add(nanos, Relaxed);
        if nanos > shard.max_nanos.load(Relaxed) {
            shard.max_nanos.fetch_max(nanos, Relaxed);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_request_is_counted_when_it_starts() {
        let stats = Arc::new(ListenerStats::default());
        let served = Served::new(&stats, Instant::now(), 10);
        assert_eq!((stats.view().request_count, stats.view().active_requests), (1, 1));
        drop(served);
        let view = stats.view();
        assert_eq!(
            (view.request_count, view.active_requests, view.bytes_received),
            (1, 0, 10)
        );
    }
}
