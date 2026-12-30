//! What the `SimpleMetrics` filter counts per route: totals since the counters were first made,
//! kept across restarts in `telemetry.json`, and a sparkline and latency window over the last
//! `period`.

use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicI64, AtomicU64, Ordering::Relaxed};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, PoisonError, RwLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use r7_config::human_units::format_duration;
use serde::{Deserialize, Serialize};

use crate::workers;

/// How often `telemetry.json` is written.
pub const FLUSH_INTERVAL: Duration = Duration::from_secs(2);

const FIRST_STATUS: u16 = 100;
const CLASSES: usize = 5;

// --- Counters ----------------------------------------------------------------------------------

/// How many answers had each status, from 100 to 599; one outside that counts as the nearest. The
/// counters of a class (`4xx`) are made when it is first seen.
#[derive(Default)]
struct Statuses([OnceLock<Box<[AtomicU64; 100]>>; CLASSES]);

impl Statuses {
    fn add(&self, status: u16, count: u64) {
        let index = usize::from(status.clamp(FIRST_STATUS, 599) - FIRST_STATUS);
        let class = self.0[index / 100].get_or_init(|| Box::new([const { AtomicU64::new(0) }; 100]));
        class[index % 100].fetch_add(count, Relaxed);
    }

    fn sum_class(&self, class: usize) -> u64 {
        self.0[class - 1]
            .get()
            .map_or(0, |counts| counts.iter().map(|c| c.load(Relaxed)).sum())
    }

    fn add_to(&self, sums: &mut BTreeMap<u16, u64>) {
        for (class, counts) in (FIRST_STATUS..).step_by(100).zip(&self.0) {
            for (status, count) in (class..).zip(counts.get().into_iter().flat_map(|c| c.iter())) {
                match count.load(Relaxed) {
                    0 => {}
                    n => *sums.entry(status).or_default() += n,
                }
            }
        }
    }
}

/// One worker's counts, so that no two threads write to one cache line for every request. A
/// request that ends on another thread than it began on leaves its `active` split over the two,
/// which only their sum shows as nothing.
#[repr(align(128))]
#[derive(Default)]
struct Shard {
    total: AtomicU64,
    active: AtomicI64,
    websocket_total: AtomicU64,
    websocket_active: AtomicI64,
    upstream: AtomicU64,
    duration_nanos: AtomicU64,
    journal_bytes: AtomicU64,
    request_head_bytes: AtomicU64,
    request_body_bytes: AtomicU64,
    response_head_bytes: AtomicU64,
    response_body_bytes: AtomicU64,
    client: Statuses,
    upstream_statuses: Statuses,
    latency: Latencies,
    latency_nanos: AtomicU64,
}

/// What a request that is over adds to its route's counters.
#[derive(Debug, Clone, Copy, Default)]
pub struct Ended {
    /// The status the client got
    pub client: u16,
    /// The status the upstream answered with, if it did
    pub upstream: Option<u16>,
    pub proxied: bool,
    pub request_head_bytes: u64,
    pub request_body_bytes: u64,
    pub response_head_bytes: u64,
    pub response_body_bytes: u64,
    pub journal_bytes: u64,
    pub duration: Duration,
}

/// The counters of one route.
pub struct Bucket {
    /// One per worker, made when it first serves the route
    shards: Box<[OnceLock<Box<Shard>>]>,
    last_active_millis: AtomicU64,
    window: Mutex<Window>,
}

impl Bucket {
    /// `capacity` is how many ticks of `interval` the window holds.
    pub fn new(capacity: usize, interval: Duration) -> Self {
        Self {
            shards: (0..workers::count()).map(|_| OnceLock::new()).collect(),
            last_active_millis: AtomicU64::new(0),
            window: Mutex::new(Window::new(capacity, interval)),
        }
    }

    fn shard(&self) -> &Shard {
        self.shards[workers::current() % self.shards.len()].get_or_init(Box::default)
    }

    fn shards(&self) -> impl Iterator<Item = &Shard> {
        self.shards.iter().filter_map(|s| s.get().map(|s| &**s))
    }

    fn sum(&self, counter: fn(&Shard) -> &AtomicU64) -> u64 {
        self.shards().map(|s| counter(s).load(Relaxed)).sum()
    }

    fn gauge(&self, counter: fn(&Shard) -> &AtomicI64) -> i64 {
        self.shards().map(|s| counter(s).load(Relaxed)).sum()
    }

    fn window(&self) -> MutexGuard<'_, Window> {
        self.window.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub fn request_started(&self) {
        let shard = self.shard();
        shard.total.fetch_add(1, Relaxed);
        shard.active.fetch_add(1, Relaxed);
    }

    /// Only for a request that [`Bucket::request_started`] counted.
    pub fn request_left(&self) {
        self.shard().active.fetch_sub(1, Relaxed);
    }

    /// A response is on its way to the client.
    pub fn responded(&self, now: SystemTime) {
        let millis = now.duration_since(UNIX_EPOCH).map_or(0, |d| d.as_millis() as u64);
        self.last_active_millis.store(millis, Relaxed);
    }

    pub fn ended(&self, ended: &Ended) {
        let shard = self.shard();
        shard.request_head_bytes.fetch_add(ended.request_head_bytes, Relaxed);
        shard.request_body_bytes.fetch_add(ended.request_body_bytes, Relaxed);
        shard.response_head_bytes.fetch_add(ended.response_head_bytes, Relaxed);
        shard.response_body_bytes.fetch_add(ended.response_body_bytes, Relaxed);
        shard.journal_bytes.fetch_add(ended.journal_bytes, Relaxed);
        let nanos = u64::try_from(ended.duration.as_nanos()).unwrap_or(u64::MAX);
        shard.duration_nanos.fetch_add(nanos, Relaxed);
        shard.latency_nanos.fetch_add(nanos, Relaxed);
        shard.latency.0[latency_bucket(nanos)].fetch_add(1, Relaxed);
        shard.client.add(ended.client, 1);
        if ended.proxied {
            shard.upstream.fetch_add(1, Relaxed);
        }
        if let Some(status) = ended.upstream {
            shard.upstream_statuses.add(status, 1);
        }
    }

    fn latencies(&self) -> Counts {
        let mut counts = [0; LATENCY_BUCKETS];
        for shard in self.shards() {
            for (sum, count) in counts.iter_mut().zip(&shard.latency.0) {
                *sum += count.load(Relaxed);
            }
        }
        counts
    }

    fn interval(&self) -> Duration {
        self.window().interval
    }

    /// Closes the current interval of the window.
    pub fn tick(&self) {
        self.window().tick(self.answers(), &self.latencies());
    }

    /// The answers so far, by status class.
    fn answers(&self) -> [u64; CLASSES] {
        let class = |class| self.shards().map(|s| s.client.sum_class(class)).sum();
        std::array::from_fn(|i| class(i + 1))
    }

    /// Starts an empty window from now, unless the one it has is this.
    fn configure(&self, capacity: usize, interval: Duration) {
        let mut window = self.window();
        if window.answers.len() != capacity || window.interval != interval {
            *window = Window {
                last_answers: Some(self.answers()),
                last_latencies: self.latencies(),
                ..Window::new(capacity, interval)
            };
        }
    }

    /// Continues from what an earlier process counted. What was under way in it is not.
    fn restore(&self, earlier: &RouteMetrics) {
        let shard = self.shard();
        let requests = &earlier.request_statistics;
        shard.total.store(requests.total, Relaxed);
        shard.websocket_total.store(requests.websocket_total, Relaxed);
        shard.upstream.store(requests.upstream, Relaxed);
        if let Some(at) = requests.last_active {
            self.last_active_millis
                .store(u64::try_from(at.as_millisecond()).unwrap_or(0), Relaxed);
        }
        for (counts, seen) in [
            (&shard.client, &requests.client_statuses),
            (&shard.upstream_statuses, &requests.upstream_statuses),
        ] {
            seen.iter().for_each(|(status, n)| counts.add(*status, *n));
        }
        let Traffic {
            ingress,
            egress,
            journal_storage_bytes,
        } = &earlier.traffic_flow;
        shard.journal_bytes.store(*journal_storage_bytes, Relaxed);
        shard.request_head_bytes.store(ingress.header_bytes, Relaxed);
        shard.request_body_bytes.store(ingress.body_bytes, Relaxed);
        shard.response_head_bytes.store(egress.header_bytes, Relaxed);
        shard.response_body_bytes.store(egress.body_bytes, Relaxed);
        let average = earlier
            .performance_telemetry
            .average_latency
            .parse::<jiff::SignedDuration>();
        let average = average.ok().and_then(|a| u64::try_from(a.as_nanos()).ok()).unwrap_or(0);
        shard
            .duration_nanos
            .store(average.saturating_mul(requests.total), Relaxed);
        self.window().restore(&earlier.sparkline_data);
    }

    /// The route's metrics as the management port shows them.
    pub fn view(&self, id: &str) -> RouteMetrics {
        self.entry(id, format_duration)
    }

    /// The route's metrics, with durations as `duration` writes them.
    fn entry(&self, id: &str, duration: fn(Duration) -> String) -> RouteMetrics {
        let statuses = |of: fn(&Shard) -> &Statuses| {
            let mut sums = BTreeMap::new();
            self.shards().for_each(|s| of(s).add_to(&mut sums));
            sums
        };
        let flow = |head: fn(&Shard) -> &AtomicU64, body: fn(&Shard) -> &AtomicU64| {
            let (header_bytes, body_bytes) = (self.sum(head), self.sum(body));
            Flow {
                header_bytes,
                body_bytes,
                total_bytes: header_bytes + body_bytes,
            }
        };
        let total = self.sum(|s| &s.total);
        let last_active = match self.last_active_millis.load(Relaxed) {
            0 => None,
            millis => i64::try_from(millis)
                .ok()
                .and_then(|m| jiff::Timestamp::from_millisecond(m).ok()),
        };
        let average = self.sum(|s| &s.duration_nanos).checked_div(total).unwrap_or(0);
        let window = self.window();
        RouteMetrics {
            id: id.to_owned(),
            request_statistics: Requests {
                total,
                active: self.gauge(|s| &s.active),
                websocket_total: self.sum(|s| &s.websocket_total),
                websocket_active: self.gauge(|s| &s.websocket_active),
                last_active,
                upstream_statuses: statuses(|s| &s.upstream_statuses),
                client_statuses: statuses(|s| &s.client),
                upstream: self.sum(|s| &s.upstream),
            },
            traffic_flow: Traffic {
                ingress: flow(|s| &s.request_head_bytes, |s| &s.request_body_bytes),
                egress: flow(|s| &s.response_head_bytes, |s| &s.response_body_bytes),
                journal_storage_bytes: self.sum(|s| &s.journal_bytes),
            },
            performance_telemetry: Performance {
                average_latency: duration(Duration::from_nanos(average)),
            },
            sparkline_data: window.sparkline(duration),
            latency: window.latency(),
        }
    }

    /// The response times since this process started, as the samples of a Prometheus histogram;
    /// `route` as a label's value is written there.
    pub fn histogram(&self, name: &str, route: &str, out: &mut String) {
        use std::fmt::Write;
        let counts = self.latencies();
        let mut below = 0;
        let mut next = 0;
        for exponent in HISTOGRAM_EXPONENTS {
            while next < LATENCY_BUCKETS - 1 && upper_bound_micros(next) <= 1 << exponent {
                below += counts[next];
                next += 1;
            }
            let bound = 1u64 << exponent;
            let _ = writeln!(
                out,
                "{name}_bucket{{route=\"{route}\",le=\"{}.{:06}\"}} {below}",
                bound / 1_000_000,
                bound % 1_000_000
            );
        }
        let all: u64 = counts.iter().sum();
        let nanos = self.sum(|s| &s.latency_nanos);
        let _ = writeln!(out, "{name}_bucket{{route=\"{route}\",le=\"+Inf\"}} {all}");
        let _ = writeln!(
            out,
            "{name}_sum{{route=\"{route}\"}} {}.{:09}",
            nanos / 1_000_000_000,
            nanos % 1_000_000_000
        );
        let _ = writeln!(out, "{name}_count{{route=\"{route}\"}} {all}");
    }
}

/// A WebSocket under way on a route, until it is dropped.
pub struct Tunnel(Arc<Bucket>);

impl Tunnel {
    pub fn opened(bucket: &Arc<Bucket>) -> Self {
        let shard = bucket.shard();
        shard.websocket_active.fetch_add(1, Relaxed);
        shard.websocket_total.fetch_add(1, Relaxed);
        Self(bucket.clone())
    }
}

impl Drop for Tunnel {
    fn drop(&mut self) {
        self.0.shard().websocket_active.fetch_sub(1, Relaxed);
    }
}

// --- Latencies ---------------------------------------------------------------------------------

/// Each power of two of microseconds is split in this many equal buckets (as a power of two).
const SUB_BUCKET_BITS: u32 = 2;
const SUB_BUCKETS: usize = 1 << SUB_BUCKET_BITS;
/// Durations from 2^24 µs (16.8 s) share one last bucket.
const MAX_EXPONENT: u32 = 23;
const LATENCY_BUCKETS: usize = MAX_EXPONENT as usize * SUB_BUCKETS + 1;

/// The bounds of the exported histogram, 256 µs to 16.8 s.
const HISTOGRAM_EXPONENTS: std::ops::RangeInclusive<u32> = 8..=MAX_EXPONENT + 1;

type Counts = [u64; LATENCY_BUCKETS];

struct Latencies([AtomicU64; LATENCY_BUCKETS]);

impl Default for Latencies {
    fn default() -> Self {
        Self([const { AtomicU64::new(0) }; LATENCY_BUCKETS])
    }
}

fn latency_bucket(nanos: u64) -> usize {
    let micros = nanos / 1000;
    if micros < SUB_BUCKETS as u64 {
        return micros as usize;
    }
    let exponent = micros.ilog2();
    if exponent > MAX_EXPONENT {
        return LATENCY_BUCKETS - 1;
    }
    let sub_bucket = (micros >> (exponent - SUB_BUCKET_BITS)) as usize & (SUB_BUCKETS - 1);
    (exponent as usize - 1) * SUB_BUCKETS + sub_bucket
}

fn upper_bound_micros(bucket: usize) -> u64 {
    if bucket < SUB_BUCKETS {
        return bucket as u64 + 1;
    }
    if bucket >= LATENCY_BUCKETS - 1 {
        return 1 << (MAX_EXPONENT + 1);
    }
    let exponent = bucket / SUB_BUCKETS + 1;
    ((SUB_BUCKETS + bucket % SUB_BUCKETS + 1) as u64) << (exponent - SUB_BUCKET_BITS as usize)
}

/// The upper bound of the bucket `percent` of the durations are within; 0 without any.
fn percentile_micros(counts: &Counts, percent: u64) -> u64 {
    let total: u64 = counts.iter().sum();
    if total == 0 {
        return 0;
    }
    let rank = (total * percent).div_ceil(100).max(1);
    let mut seen = 0;
    for (bucket, count) in counts.iter().enumerate() {
        seen += count;
        if seen >= rank {
            return upper_bound_micros(bucket);
        }
    }
    upper_bound_micros(LATENCY_BUCKETS - 1)
}

// --- The window --------------------------------------------------------------------------------

/// What happened in each of the last intervals, oldest at `head`.
struct Window {
    interval: Duration,
    head: usize,
    /// Answers by status class, 1xx to 5xx. Every class counts: a redirect-only route, or the
    /// 101 that opens a WebSocket, would otherwise read as no traffic at all.
    answers: Vec<[u64; CLASSES]>,
    /// The totals at the last tick; none before the first, which only sets them
    last_answers: Option<[u64; CLASSES]>,
    latencies: Vec<Counts>,
    last_latencies: Counts,
}

impl Window {
    fn new(capacity: usize, interval: Duration) -> Self {
        Self {
            interval,
            head: 0,
            answers: vec![[0; CLASSES]; capacity],
            last_answers: None,
            latencies: vec![[0; LATENCY_BUCKETS]; capacity],
            last_latencies: [0; LATENCY_BUCKETS],
        }
    }

    fn tick(&mut self, answers: [u64; CLASSES], latencies: &Counts) {
        let last = self.last_answers.replace(answers).unwrap_or(answers);
        self.answers[self.head] = std::array::from_fn(|i| answers[i] - last[i]);
        self.latencies[self.head] = std::array::from_fn(|i| latencies[i] - self.last_latencies[i]);
        self.last_latencies = *latencies;
        self.head = (self.head + 1) % self.answers.len();
    }

    /// Continues an earlier process's window, unless another window has been configured since.
    /// A class the earlier process did not keep (1xx and 3xx before they were counted) starts
    /// at zero.
    fn restore(&mut self, sparkline: &Sparkline) {
        let capacity = self.answers.len();
        let interval = sparkline.metadata.interval.parse::<jiff::SignedDuration>();
        if sparkline.metadata.capacity != capacity || interval.ok() != self.interval.try_into().ok() {
            return;
        }
        let kinds = sparkline.classes();
        if kinds.iter().any(|k| !k.is_empty() && k.len() != capacity) {
            return;
        }
        self.answers = (0..capacity)
            .map(|i| kinds.map(|k| k.get(i).copied().unwrap_or(0)))
            .collect();
        self.head = 0;
    }

    fn oldest_first<'a, T>(&self, ring: &'a [T]) -> impl Iterator<Item = &'a T> {
        let (newer, older) = ring.split_at(self.head);
        older.iter().chain(newer)
    }

    fn sparkline(&self, duration: fn(Duration) -> String) -> Sparkline {
        let seconds = (self.interval.as_millis() as f64 / 1000.0).max(0.001);
        let kind = |i: usize| -> (u64, Vec<u64>) {
            let counts: Vec<u64> = self.oldest_first(&self.answers).map(|a| a[i]).collect();
            let latest = counts.last().copied().unwrap_or(0);
            ((latest as f64 / seconds).round() as u64, counts)
        };
        let (informational_rate, informational) = kind(0);
        let (success_rate, success) = kind(1);
        let (redirection_rate, redirection) = kind(2);
        let (client_error_rate, client_error) = kind(3);
        let (server_error_rate, server_error) = kind(4);
        Sparkline {
            metadata: SparklineMetadata {
                capacity: self.answers.len(),
                interval: duration(self.interval),
            },
            informational_rate,
            informational,
            success_rate,
            success,
            redirection_rate,
            redirection,
            client_error_rate,
            client_error,
            server_error_rate,
            server_error,
        }
    }

    fn latency(&self) -> Latency {
        let mut all: Counts = [0; LATENCY_BUCKETS];
        let mut series = Vec::with_capacity(self.latencies.len());
        for tick in self.oldest_first(&self.latencies) {
            all.iter_mut().zip(tick).for_each(|(sum, n)| *sum += n);
            series.push(percentile_micros(tick, 99));
        }
        Latency {
            window_samples: all.iter().sum(),
            p50_micros: percentile_micros(&all, 50),
            p95_micros: percentile_micros(&all, 95),
            p99_micros: percentile_micros(&all, 99),
            p99_series_micros: series,
        }
    }
}

// --- The documents -----------------------------------------------------------------------------

/// A route's metrics, as `telemetry.json` holds them (durations in ISO 8601, as in `PT1.5S`) and
/// as the management port shows them (durations as a config file has them, as in `1500ms`).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct RouteMetrics {
    pub id: String,
    pub request_statistics: Requests,
    pub traffic_flow: Traffic,
    pub performance_telemetry: Performance,
    pub sparkline_data: Sparkline,
    pub latency: Latency,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Requests {
    pub total: u64,
    pub active: i64,
    pub websocket_total: u64,
    pub websocket_active: i64,
    pub last_active: Option<jiff::Timestamp>,
    pub upstream_statuses: BTreeMap<u16, u64>,
    pub client_statuses: BTreeMap<u16, u64>,
    /// How many of them an upstream was asked for
    pub upstream: u64,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Traffic {
    pub ingress: Flow,
    pub egress: Flow,
    pub journal_storage_bytes: u64,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Flow {
    pub header_bytes: u64,
    pub body_bytes: u64,
    pub total_bytes: u64,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Performance {
    pub average_latency: String,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Sparkline {
    pub metadata: SparklineMetadata,
    pub informational_rate: u64,
    pub informational: Vec<u64>,
    pub success_rate: u64,
    pub success: Vec<u64>,
    pub redirection_rate: u64,
    pub redirection: Vec<u64>,
    pub client_error_rate: u64,
    pub client_error: Vec<u64>,
    pub server_error_rate: u64,
    pub server_error: Vec<u64>,
}

impl Sparkline {
    /// The counts of each status class, 1xx to 5xx.
    fn classes(&self) -> [&Vec<u64>; CLASSES] {
        [
            &self.informational,
            &self.success,
            &self.redirection,
            &self.client_error,
            &self.server_error,
        ]
    }
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct SparklineMetadata {
    pub capacity: usize,
    pub interval: String,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Latency {
    pub window_samples: u64,
    pub p50_micros: u64,
    pub p95_micros: u64,
    pub p99_micros: u64,
    pub p99_series_micros: Vec<u64>,
}

fn iso_duration(duration: Duration) -> String {
    jiff::SignedDuration::try_from(duration)
        .unwrap_or(jiff::SignedDuration::MAX)
        .to_string()
}

// --- The registry ------------------------------------------------------------------------------

/// Every route's counters. It outlives a reload of the routes: a route keeps its counters for
/// as long as the process runs.
#[derive(Default)]
pub struct Registry {
    buckets: RwLock<BTreeMap<String, Arc<Bucket>>>,
    /// The windows the latest reload asks for, by route; none before the first
    windows: Mutex<HashMap<String, (usize, Duration)>>,
    /// What an earlier process counted, by route, until a request to that route claims it
    earlier: Mutex<HashMap<String, RouteMetrics>>,
    file: Option<PathBuf>,
    /// Held while `file` is replaced
    saving: Mutex<()>,
    /// Requests no route matched, which no `SimpleMetrics` sees
    unrouted: AtomicU64,
    /// A bucket was made or given another interval: its next tick may come before any other
    made: tokio::sync::Notify,
}

impl Registry {
    /// Continues from `telemetry.json` in `work_dir`, and keeps it up to date once
    /// [`Registry::run`] runs.
    pub fn open(work_dir: &Path) -> Result<Self, String> {
        let file = work_dir.join("telemetry.json");
        let entries: Vec<RouteMetrics> = match std::fs::read(&file) {
            // Never synced, so a power loss can leave it empty. These are the dashboard's counts:
            // they start over rather than keep the gateway from starting
            Ok(bytes) => serde_json::from_slice(&bytes).unwrap_or_else(|e| {
                tracing::warn!("{} is damaged, and the route metrics start over: {e}", file.display());
                Vec::new()
            }),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Vec::new(),
            Err(e) => return Err(format!("{}: {e}", file.display())),
        };
        Ok(Self {
            earlier: Mutex::new(entries.into_iter().map(|e| (e.id.clone(), e)).collect()),
            file: Some(file),
            ..Self::default()
        })
    }

    fn earlier(&self) -> MutexGuard<'_, HashMap<String, RouteMetrics>> {
        self.earlier.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn buckets(&self) -> std::sync::RwLockReadGuard<'_, BTreeMap<String, Arc<Bucket>>> {
        self.buckets.read().unwrap_or_else(PoisonError::into_inner)
    }

    pub fn unrouted_request(&self) {
        self.unrouted.fetch_add(1, Relaxed);
    }

    /// Requests answered 404 because no route matched, since this process started.
    pub fn unrouted_requests(&self) -> u64 {
        self.unrouted.load(Relaxed)
    }

    /// The counters of `route`, made if it has none yet: with this window, unless a reload has put
    /// another in force ([`Registry::configure`]).
    pub fn bucket(&self, route: &str, capacity: usize, interval: Duration) -> Arc<Bucket> {
        if let Some(bucket) = self.buckets().get(route) {
            return bucket.clone();
        }
        let mut buckets = self.buckets.write().unwrap_or_else(PoisonError::into_inner);
        if let Some(bucket) = buckets.get(route) {
            return bucket.clone();
        }
        let (capacity, interval) = self.windows().get(route).copied().unwrap_or((capacity, interval));
        let bucket = Arc::new(Bucket::new(capacity, interval));
        if let Some(earlier) = self.earlier().remove(route) {
            bucket.restore(&earlier);
        }
        buckets.insert(route.to_owned(), bucket.clone());
        self.made.notify_one();
        bucket
    }

    /// Puts these windows in force, by route: for the counters there are, and for those a request
    /// has yet to make, even one still running on the routes these replace. Another window than
    /// a route had starts empty, since its intervals are not the earlier one's; the totals stay.
    pub fn configure(&self, windows: HashMap<String, (usize, Duration)>) {
        // Held throughout, as while a bucket is made, so that none is made with an earlier window
        let buckets = self.buckets.write().unwrap_or_else(PoisonError::into_inner);
        for (route, (capacity, interval)) in &windows {
            if let Some(bucket) = buckets.get(route) {
                bucket.configure(*capacity, *interval);
            }
        }
        *self.windows() = windows;
        drop(buckets);
        self.made.notify_one();
    }

    fn windows(&self) -> MutexGuard<'_, HashMap<String, (usize, Duration)>> {
        self.windows.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Every route's counters, by route id.
    pub fn all(&self) -> Vec<(String, Arc<Bucket>)> {
        self.buckets().iter().map(|(id, b)| (id.clone(), b.clone())).collect()
    }

    /// Writes `telemetry.json`: every route's metrics, and what an earlier process counted for
    /// the routes no request has reached yet, which would otherwise be lost.
    pub fn save(&self) -> std::io::Result<()> {
        let Some(file) = &self.file else { return Ok(()) };
        // One at a time, from the counters to the file in place: the last save of a stopping gateway
        // may meet a periodic one, whose older counters must not replace it
        let _saving = self.saving.lock().unwrap_or_else(PoisonError::into_inner);
        let mut entries = {
            let _buckets = self.buckets();
            self.earlier().values().cloned().collect::<Vec<_>>()
        };
        entries.sort_by(|a, b| a.id.cmp(&b.id));
        entries.extend(self.all().iter().map(|(id, b)| b.entry(id, iso_duration)));
        // Moved into place whole: a stop halfway leaves the one before it, not a damaged one
        let written = file.with_file_name(format!("telemetry.json.{}.tmp", std::process::id()));
        std::fs::write(&written, serde_json::to_vec(&entries)?)
            .and_then(|()| std::fs::rename(&written, file))
            .inspect_err(|_| drop(std::fs::remove_file(&written)))
    }

    /// Ticks every route's window at its own interval and saves every [`FLUSH_INTERVAL`], until
    /// dropped. Save once more after that, when the last request is over.
    pub async fn run(self: Arc<Self>) {
        let mut ticks: HashMap<String, (Duration, Instant)> = HashMap::new();
        let mut save_at = Instant::now() + FLUSH_INTERVAL;
        let mut failing = false;
        loop {
            let now = Instant::now();
            let mut next = save_at;
            for (id, bucket) in self.all() {
                let interval = bucket.interval();
                let (every, due) = ticks.entry(id).or_insert((interval, now + interval));
                if *every != interval {
                    (*every, *due) = (interval, now + interval);
                }
                if *due <= now {
                    bucket.tick();
                    // An interval that was missed altogether is not made up for
                    while *due <= now {
                        *due += interval;
                    }
                }
                next = next.min(*due);
            }
            if save_at <= now {
                let this = self.clone();
                let saved = match tokio::task::spawn_blocking(move || this.save()).await {
                    Ok(saved) => saved,
                    Err(e) => Err(std::io::Error::other(e)),
                };
                match saved {
                    Err(e) if !failing => {
                        failing = true;
                        tracing::error!("could not save the route metrics: {e}");
                    }
                    Err(_) => {}
                    Ok(()) => failing = false,
                }
                save_at = Instant::now() + FLUSH_INTERVAL;
                continue;
            }
            tokio::select! {
                () = tokio::time::sleep_until(next.into()) => {}
                () = self.made.notified() => {}
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::Value;

    fn field(value: &Value, name: &str) -> u64 {
        value[name].as_u64().unwrap_or_else(|| panic!("{name} of {value}"))
    }

    fn play(bucket: &Arc<Bucket>, events: &[Value]) {
        let mut tunnels = Vec::new();
        for event in events {
            match event {
                Value::String(name) => match name.as_str() {
                    "tick" => bucket.tick(),
                    "start" => bucket.request_started(),
                    "websocket" => tunnels.push(Tunnel::opened(bucket)),
                    "websocket_closed" => drop(tunnels.pop()),
                    other => panic!("unknown event {other}"),
                },
                Value::Number(millis) => {
                    bucket.responded(UNIX_EPOCH + Duration::from_millis(millis.as_u64().expect("millis")));
                }
                event => {
                    let e = &event["ended"];
                    let upstream = field(e, "upstream") as u16;
                    bucket.request_left();
                    bucket.ended(&Ended {
                        client: field(e, "client") as u16,
                        upstream: (upstream != 0).then_some(upstream),
                        proxied: e["proxied"].as_bool().expect("proxied"),
                        request_head_bytes: field(e, "requestHead"),
                        request_body_bytes: field(e, "requestBody"),
                        response_head_bytes: field(e, "responseHead"),
                        response_body_bytes: field(e, "responseBody"),
                        journal_bytes: field(e, "journal"),
                        duration: Duration::from_nanos(field(e, "nanos")),
                    });
                }
            }
        }
        // Still open when the case ends
        tunnels.into_iter().for_each(std::mem::forget);
    }

    #[test]
    fn counts_requests_traffic_and_latency() {
        let vectors: Value =
            serde_json::from_str(include_str!("../../../../compat/vectors/metrics.json")).expect("vectors");
        let cases = vectors["cases"].as_array().expect("cases");
        assert!(!cases.is_empty());
        for case in cases {
            let name = &case["name"];
            let interval: jiff::SignedDuration = case["interval"].as_str().expect("text").parse().expect("ISO");
            let bucket = Arc::new(Bucket::new(field(case, "capacity") as usize, interval.unsigned_abs()));
            if !case["history"].is_null() {
                bucket.restore(&serde_json::from_value(case["history"].clone()).expect("history"));
            }
            play(&bucket, case["events"].as_array().expect("events"));
            for (kind, duration) in [
                ("telemetry", iso_duration as fn(Duration) -> String),
                ("view", format_duration),
            ] {
                let entry = serde_json::to_value(bucket.entry("orders", duration)).expect("JSON");
                assert_eq!(entry, case[kind], "{kind} of {name}");
            }
            let mut histogram = String::new();
            bucket.histogram("r7_route_request_duration_seconds", "orders", &mut histogram);
            let lines: Vec<&str> = histogram.lines().collect();
            let expected: Vec<&str> = case["histogram"]
                .as_array()
                .expect("lines")
                .iter()
                .filter_map(Value::as_str)
                .collect();
            assert_eq!(lines, expected, "histogram of {name}");
        }
    }

    #[test]
    fn a_restart_keeps_the_counters_of_a_route_no_request_has_reached() {
        let dir = std::env::temp_dir().join(format!(
            "r7-metrics-{}-{:x}",
            std::process::id(),
            crate::ids::next_random()
        ));
        std::fs::create_dir(&dir).expect("a directory");
        let count = |registry: &Registry, route| {
            let bucket = registry.bucket(route, 2, Duration::from_secs(1));
            bucket.request_started();
            bucket.entry(route, iso_duration).request_statistics.total
        };
        let first = Registry::open(&dir).expect("opens");
        assert_eq!((count(&first, "a"), count(&first, "b")), (1, 1));
        first.save().expect("saves");
        // This one only ever sees requests to b
        let second = Registry::open(&dir).expect("opens");
        assert_eq!(count(&second, "b"), 2);
        second.save().expect("saves");
        let third = Registry::open(&dir).expect("opens");
        assert_eq!((count(&third, "a"), count(&third, "b")), (2, 3));
        // As a power loss leaves it, and as nothing r7 does would
        for damaged in ["", "[{"] {
            std::fs::write(dir.join("telemetry.json"), damaged).expect("writes");
            let over = Registry::open(&dir).expect("opens");
            assert_eq!(count(&over, "a"), 1, "{damaged:?}");
            over.save().expect("saves");
            assert_eq!(count(&Registry::open(&dir).expect("opens"), "a"), 2);
        }
        std::fs::remove_dir_all(&dir).expect("removes");
    }

    #[test]
    fn the_window_counts_every_status_class() {
        let bucket = Bucket::new(3, Duration::from_secs(1));
        // The first tick only sets where the window starts
        bucket.tick();
        for client in [101, 200, 302, 304, 404, 503] {
            bucket.ended(&Ended {
                client,
                ..Ended::default()
            });
        }
        bucket.tick();
        let window = bucket.entry("a", format_duration).sparkline_data;
        let last = |counts: &Vec<u64>| counts.last().copied();
        assert_eq!(last(&window.informational), Some(1), "{window:?}");
        assert_eq!(last(&window.success), Some(1), "{window:?}");
        assert_eq!(last(&window.redirection), Some(2), "{window:?}");
        assert_eq!(last(&window.client_error), Some(1), "{window:?}");
        assert_eq!(last(&window.server_error), Some(1), "{window:?}");
        assert_eq!((window.informational_rate, window.redirection_rate), (1, 2));
    }

    #[test]
    fn a_window_saved_before_1xx_and_3xx_were_counted_still_restores() {
        let bucket = Bucket::new(2, Duration::from_secs(1));
        bucket.window().restore(&Sparkline {
            metadata: SparklineMetadata {
                capacity: 2,
                interval: "1s".into(),
            },
            success: vec![4, 5],
            client_error: vec![0, 1],
            server_error: vec![1, 0],
            ..Sparkline::default()
        });
        let window = bucket.entry("a", format_duration).sparkline_data;
        assert_eq!(window.success, [4, 5]);
        assert_eq!(window.informational, [0, 0]);
        assert_eq!(window.redirection, [0, 0]);
        // As many ticks, each of another length: not the same window
        let another = Bucket::new(2, Duration::from_secs(60));
        another
            .window()
            .restore(&bucket.entry("a", iso_duration).sparkline_data);
        assert_eq!(another.view("a").sparkline_data.success, [0, 0]);
        let same = Bucket::new(2, Duration::from_secs(1));
        same.window().restore(&bucket.entry("a", iso_duration).sparkline_data);
        assert_eq!(same.view("a").sparkline_data.success, [4, 5]);
    }

    #[tokio::test]
    async fn a_window_ticks_at_its_own_interval() {
        let registry = Arc::new(Registry::default());
        let running = tokio::spawn(registry.clone().run());
        tokio::task::yield_now().await;
        let bucket = registry.bucket("a", 4, Duration::from_millis(20));
        for _ in 0..200 {
            bucket.ended(&Ended {
                client: 200,
                ..Ended::default()
            });
            std::thread::sleep(Duration::from_millis(1));
            tokio::task::yield_now().await;
        }
        running.abort();
        let sparkline = bucket.entry("a", iso_duration).sparkline_data;
        assert!(sparkline.success.iter().all(|n| (1..=60).contains(n)), "{sparkline:?}");
    }

    #[tokio::test]
    async fn another_window_starts_empty_keeps_the_totals_and_ticks_at_its_own_interval() {
        let registry = Arc::new(Registry::default());
        let answer = |bucket: &Bucket| {
            bucket.request_started();
            bucket.ended(&Ended {
                client: 200,
                ..Ended::default()
            });
        };
        // No counters yet: nothing to change, and none are made
        let configure = |capacity, interval| registry.configure([("a".to_owned(), (capacity, interval))].into());
        configure(2, Duration::from_secs(3600));
        assert!(registry.all().is_empty());
        // Made by a request that still runs on the earlier routes
        let bucket = registry.bucket("a", 7, Duration::from_secs(1));
        bucket.tick();
        answer(&bucket);
        bucket.tick();
        let running = tokio::spawn(registry.clone().run());
        tokio::time::sleep(Duration::from_millis(20)).await;

        configure(2, Duration::from_secs(3600));
        assert_eq!(
            bucket.view("a").sparkline_data.success,
            [0, 1],
            "the same window goes on"
        );
        answer(&bucket);
        configure(1000, Duration::from_millis(10));
        let view = bucket.view("a");
        assert_eq!(view.request_statistics.total, 2);
        assert_eq!(view.sparkline_data.metadata.capacity, 1000);
        assert_eq!(view.sparkline_data.success.iter().sum::<u64>(), 0);
        answer(&bucket);
        answer(&bucket);
        tokio::time::sleep(Duration::from_millis(200)).await;
        running.abort();
        let view = bucket.view("a");
        // Ticked long before the hour was over, and without what came before the window
        assert_eq!(view.sparkline_data.success.iter().sum::<u64>(), 2);
        assert_eq!(view.latency.window_samples, 2);
        assert!(Arc::ptr_eq(&bucket, &registry.bucket("a", 5, Duration::from_secs(1))));
    }
}
