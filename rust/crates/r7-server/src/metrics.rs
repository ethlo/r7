//! What the `SimpleMetrics` filter counts per route: totals since the counters were first made,
//! kept across restarts in `telemetry.json`, and a sparkline and latency window over the last
//! `period`. The file and the management port's view of it are Java's (`com.ethlo.r7.status`).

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
    interval: Duration,
    window: Mutex<Window>,
}

impl Bucket {
    /// `capacity` is how many ticks of `interval` the window holds.
    pub fn new(capacity: usize, interval: Duration) -> Self {
        Self {
            shards: (0..workers::count()).map(|_| OnceLock::new()).collect(),
            last_active_millis: AtomicU64::new(0),
            interval,
            window: Mutex::new(Window::new(capacity)),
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

    /// Closes the current interval of the window.
    pub fn tick(&self) {
        let class = |class| self.shards().map(|s| s.client.sum_class(class)).sum();
        self.window().tick([class(2), class(4), class(5)], &self.latencies());
    }

    /// Continues from what an earlier process counted. What was under way in it is not.
    fn restore(&self, entry: &RouteMetrics) {
        let shard = self.shard();
        if let Some(requests) = &entry.request_statistics {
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
                seen.iter().flatten().for_each(|(status, n)| counts.add(*status, *n));
            }
        }
        if let Some(traffic) = &entry.traffic_flow {
            shard.journal_bytes.store(traffic.journal_storage_bytes, Relaxed);
            if let Some(ingress) = &traffic.ingress {
                shard.request_head_bytes.store(ingress.header_bytes, Relaxed);
                shard.request_body_bytes.store(ingress.body_bytes, Relaxed);
            }
            if let Some(egress) = &traffic.egress {
                shard.response_head_bytes.store(egress.header_bytes, Relaxed);
                shard.response_body_bytes.store(egress.body_bytes, Relaxed);
            }
        }
        let average = entry
            .performance_telemetry
            .as_ref()
            .and_then(|p| p.average_latency.as_ref())
            .and_then(|text| text.parse::<jiff::SignedDuration>().ok())
            .and_then(|average| u64::try_from(average.as_nanos()).ok());
        if let (Some(average), Some(requests)) = (average, &entry.request_statistics) {
            shard
                .duration_nanos
                .store(average.saturating_mul(requests.total), Relaxed);
        }
        if let Some(sparkline) = &entry.sparkline_data {
            self.window().restore(sparkline);
        }
    }

    /// The route's metrics, with durations as `duration` writes them.
    fn entry(&self, id: &str, duration: fn(Duration) -> String) -> RouteMetrics {
        let statuses = |of: fn(&Shard) -> &Statuses| {
            let mut sums = BTreeMap::new();
            self.shards().for_each(|s| of(s).add_to(&mut sums));
            Some(sums)
        };
        let flow = |head: fn(&Shard) -> &AtomicU64, body: fn(&Shard) -> &AtomicU64| {
            let (header_bytes, body_bytes) = (self.sum(head), self.sum(body));
            Some(Flow {
                header_bytes,
                body_bytes,
                total_bytes: header_bytes + body_bytes,
            })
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
            request_statistics: Some(Requests {
                total,
                active: self.gauge(|s| &s.active),
                websocket_total: self.sum(|s| &s.websocket_total),
                websocket_active: self.gauge(|s| &s.websocket_active),
                last_active,
                upstream_statuses: statuses(|s| &s.upstream_statuses),
                client_statuses: statuses(|s| &s.client),
                upstream: self.sum(|s| &s.upstream),
            }),
            traffic_flow: Some(Traffic {
                ingress: flow(|s| &s.request_head_bytes, |s| &s.request_body_bytes),
                egress: flow(|s| &s.response_head_bytes, |s| &s.response_body_bytes),
                journal_storage_bytes: self.sum(|s| &s.journal_bytes),
            }),
            performance_telemetry: Some(Performance {
                average_latency: Some(duration(Duration::from_nanos(average))),
            }),
            sparkline_data: Some(window.sparkline(self.interval, duration)),
            latency: Some(window.latency()),
        }
    }

    /// The response times since this process started, as the samples of a Prometheus histogram.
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
    head: usize,
    /// Answers with a 2xx, a 4xx and a 5xx status
    answers: Vec<[u64; 3]>,
    /// The totals at the last tick; none before the first, which only sets them
    last_answers: Option<[u64; 3]>,
    latencies: Vec<Counts>,
    last_latencies: Counts,
}

impl Window {
    fn new(capacity: usize) -> Self {
        Self {
            head: 0,
            answers: vec![[0; 3]; capacity],
            last_answers: None,
            latencies: vec![[0; LATENCY_BUCKETS]; capacity],
            last_latencies: [0; LATENCY_BUCKETS],
        }
    }

    fn tick(&mut self, answers: [u64; 3], latencies: &Counts) {
        let last = self.last_answers.replace(answers).unwrap_or(answers);
        self.answers[self.head] = std::array::from_fn(|i| answers[i] - last[i]);
        self.latencies[self.head] = std::array::from_fn(|i| latencies[i] - self.last_latencies[i]);
        self.last_latencies = *latencies;
        self.head = (self.head + 1) % self.answers.len();
    }

    /// Continues an earlier process's window, unless another capacity has been configured since.
    fn restore(&mut self, sparkline: &Sparkline) {
        let capacity = self.answers.len();
        let kinds = [&sparkline.success, &sparkline.client_error, &sparkline.server_error];
        if sparkline.metadata.as_ref().is_some_and(|m| m.capacity == capacity)
            && kinds.iter().all(|k| k.len() == capacity)
        {
            self.answers = (0..capacity).map(|i| kinds.map(|k| k[i])).collect();
            self.head = 0;
        }
    }

    fn oldest_first<'a, T>(&self, ring: &'a [T]) -> impl Iterator<Item = &'a T> {
        let (newer, older) = ring.split_at(self.head);
        older.iter().chain(newer)
    }

    fn sparkline(&self, interval: Duration, duration: fn(Duration) -> String) -> Sparkline {
        let seconds = (interval.as_millis() as f64 / 1000.0).max(0.001);
        let kind = |i: usize| -> (u64, Vec<u64>) {
            let counts: Vec<u64> = self.oldest_first(&self.answers).map(|a| a[i]).collect();
            let latest = counts.last().copied().unwrap_or(0);
            ((latest as f64 / seconds).round() as u64, counts)
        };
        let (success_rate, success) = kind(0);
        let (client_error_rate, client_error) = kind(1);
        let (server_error_rate, server_error) = kind(2);
        Sparkline {
            metadata: Some(SparklineMetadata {
                capacity: self.answers.len(),
                interval: Some(duration(interval)),
            }),
            success_rate,
            success,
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
    pub request_statistics: Option<Requests>,
    pub traffic_flow: Option<Traffic>,
    pub performance_telemetry: Option<Performance>,
    pub sparkline_data: Option<Sparkline>,
    pub latency: Option<Latency>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Requests {
    pub total: u64,
    pub active: i64,
    pub websocket_total: u64,
    pub websocket_active: i64,
    pub last_active: Option<jiff::Timestamp>,
    pub upstream_statuses: Option<BTreeMap<u16, u64>>,
    pub client_statuses: Option<BTreeMap<u16, u64>>,
    /// How many of them an upstream was asked for
    pub upstream: u64,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Traffic {
    pub ingress: Option<Flow>,
    pub egress: Option<Flow>,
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
    pub average_latency: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Sparkline {
    pub metadata: Option<SparklineMetadata>,
    pub success_rate: u64,
    pub success: Vec<u64>,
    pub client_error_rate: u64,
    pub client_error: Vec<u64>,
    pub server_error_rate: u64,
    pub server_error: Vec<u64>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct SparklineMetadata {
    pub capacity: usize,
    pub interval: Option<String>,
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

/// Every route's counters. It outlives a reload of the routes: a route keeps its counters, and
/// the window it was first given, for as long as the process runs.
#[derive(Default)]
pub struct Registry {
    buckets: RwLock<BTreeMap<String, Arc<Bucket>>>,
    /// What an earlier process counted, by route, until a request to that route claims it
    earlier: Mutex<HashMap<String, RouteMetrics>>,
    file: Option<PathBuf>,
    /// Requests no route matched, which no `SimpleMetrics` sees
    unrouted: AtomicU64,
    /// A bucket was made, which has ticks of its own
    made: tokio::sync::Notify,
}

impl Registry {
    /// Continues from `telemetry.json` in `work_dir`, and keeps it up to date once
    /// [`Registry::run`] runs.
    pub fn open(work_dir: &Path) -> Result<Self, String> {
        let file = work_dir.join("telemetry.json");
        let entries: Vec<RouteMetrics> = match std::fs::read(&file) {
            Ok(bytes) => serde_json::from_slice(&bytes).map_err(|e| format!("{}: {e}", file.display()))?,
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

    /// The counters of `route`, made with this window if it has none yet.
    pub fn bucket(&self, route: &str, capacity: usize, interval: Duration) -> Arc<Bucket> {
        if let Some(bucket) = self.buckets().get(route) {
            return bucket.clone();
        }
        let mut buckets = self.buckets.write().unwrap_or_else(PoisonError::into_inner);
        if let Some(bucket) = buckets.get(route) {
            return bucket.clone();
        }
        let bucket = Arc::new(Bucket::new(capacity, interval));
        if let Some(earlier) = self.earlier().remove(route) {
            bucket.restore(&earlier);
        }
        buckets.insert(route.to_owned(), bucket.clone());
        self.made.notify_one();
        bucket
    }

    /// Every route's counters, by route id.
    pub fn all(&self) -> Vec<(String, Arc<Bucket>)> {
        self.buckets().iter().map(|(id, b)| (id.clone(), b.clone())).collect()
    }

    /// Every route's metrics as the management port shows them.
    pub fn view(&self) -> Vec<RouteMetrics> {
        self.entries(format_duration)
    }

    fn entries(&self, duration: fn(Duration) -> String) -> Vec<RouteMetrics> {
        self.all().iter().map(|(id, b)| b.entry(id, duration)).collect()
    }

    /// Writes `telemetry.json`: every route's metrics, and what an earlier process counted for
    /// the routes no request has reached yet, which would otherwise be lost.
    pub fn save(&self) -> std::io::Result<()> {
        let Some(file) = &self.file else { return Ok(()) };
        let mut entries = {
            let _buckets = self.buckets();
            self.earlier().values().cloned().collect::<Vec<_>>()
        };
        entries.sort_by(|a, b| a.id.cmp(&b.id));
        entries.extend(self.entries(iso_duration));
        // Moved into place whole: a half-written file would stop the next start
        let written = file.with_file_name(format!("telemetry.json.{}.tmp", std::process::id()));
        std::fs::write(&written, serde_json::to_vec(&entries)?)
            .and_then(|()| std::fs::rename(&written, file))
            .inspect_err(|_| drop(std::fs::remove_file(&written)))
    }

    /// Ticks every route's window at its own interval and saves every [`FLUSH_INTERVAL`], until
    /// dropped. Save once more after that, when the last request is over.
    pub async fn run(self: Arc<Self>) {
        let mut ticks: HashMap<String, Instant> = HashMap::new();
        let mut save_at = Instant::now() + FLUSH_INTERVAL;
        let mut failing = false;
        loop {
            let now = Instant::now();
            let mut next = save_at;
            for (id, bucket) in self.all() {
                let due = ticks.entry(id).or_insert(now + bucket.interval);
                if *due <= now {
                    bucket.tick();
                    // An interval that was missed altogether is not made up for
                    while *due <= now {
                        *due += bucket.interval;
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
                        eprintln!("could not save the route metrics: {e}");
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
    fn counts_what_java_counts() {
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
            bucket
                .entry(route, iso_duration)
                .request_statistics
                .expect("requests")
                .total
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
        std::fs::write(dir.join("telemetry.json"), "[{").expect("writes");
        let refused = Registry::open(&dir).err().expect("refused");
        assert!(refused.contains("telemetry.json: "), "{refused}");
        std::fs::remove_dir_all(&dir).expect("removes");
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
        let sparkline = bucket.entry("a", iso_duration).sparkline_data.expect("a sparkline");
        assert!(sparkline.success.iter().all(|n| (1..=60).contains(n)), "{sparkline:?}");
    }
}
