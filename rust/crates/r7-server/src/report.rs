//! What the gateway says about itself: the health its parts report, the status JSON the
//! dashboard reads and the Prometheus metrics, both from one reading.

use std::collections::{BTreeMap, HashSet};
use std::fmt::{Display, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use r7_config::human_units::format_duration;
use r7_config::server::{Environment, ServerConfig};
use serde::{Serialize, Serializer};
use serde_json::{Map, Value, json};

use crate::metrics::RouteMetrics;
use crate::reload::{Gateway, Status};
use crate::runtime::{Route, Runtime};

/// The version, which a release build names.
pub const VERSION: &str = match option_env!("R7_VERSION") {
    // An image built without one has it empty
    Some(version) if !version.is_empty() => version,
    _ => concat!(env!("CARGO_PKG_VERSION"), " (dev)"),
};

// --- Health ------------------------------------------------------------------------------------

/// From best to worst.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize)]
#[serde(rename_all = "UPPERCASE")]
pub enum Health {
    /// Working as it should.
    Ok,
    /// Working, with something an operator should look at, such as a circuit half open.
    Warn,
    /// Not working: the gateway's `/ready` answers 503 while any part reports this.
    Error,
}

/// What a filter or an upstream reports of itself.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ComponentStatus {
    /// How it is.
    pub health: Health,
    /// One line on why, for the dashboard. Never a secret.
    pub detail: Option<String>,
    /// Each by its name
    #[serde(serialize_with = "as_object")]
    pub values: Vec<(&'static str, u64)>,
}

fn as_object<S: Serializer>(values: &[(&'static str, u64)], serializer: S) -> Result<S::Ok, S::Error> {
    serializer.collect_map(values.iter().copied())
}

/// A status, and which part of which route reports it.
struct Component {
    /// The route's id, or its group's for a filter the group's routes share; none for a filter
    /// every route shares
    owner: Option<String>,
    name: String,
    /// The filter's place in the route's pipeline, from 1; 0 for the upstream
    position: usize,
    status: ComponentStatus,
}

/// The component a problem of the journal names.
const JOURNAL: &str = "journal";

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Problem {
    route: Option<String>,
    component: String,
    position: Option<usize>,
    health: Health,
    detail: Option<String>,
}

impl Problem {
    fn of_gateway(component: &str, health: Health, detail: String) -> Self {
        Self {
            route: None,
            component: component.to_owned(),
            position: None,
            health,
            detail: Some(detail),
        }
    }
}

/// The gateway's health in one value, and why it is not better.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct GatewayHealth {
    pub health: Health,
    pub problems: Vec<Problem>,
}

impl GatewayHealth {
    fn of(routes: &Status, mut journal: Vec<Problem>, components: &[Component]) -> Self {
        let mut problems = Vec::new();
        // One of the two: what the file holds is unknown while it cannot be read
        if let Some(since) = routes.unreadable_since {
            problems.push(Problem::of_gateway(
                "routes.yaml",
                Health::Warn,
                format!(
                    "Cannot be read since {}: the previous routes still run, and no edit is loaded; the reason is in the gateway log",
                    instant(since)
                ),
            ));
        } else if let Some(at) = routes.rejected_at {
            problems.push(Problem::of_gateway(
                "routes.yaml",
                Health::Warn,
                format!(
                    "Rejected at {}: the previous routes still run; the reason is in the gateway log",
                    instant(at)
                ),
            ));
        }
        problems.append(&mut journal);
        problems.extend(
            components
                .iter()
                .filter(|c| c.status.health != Health::Ok)
                .map(|c| Problem {
                    route: c.owner.clone(),
                    component: c.name.clone(),
                    position: Some(c.position),
                    health: c.status.health,
                    detail: c.status.detail.clone(),
                }),
        );
        Self {
            health: problems.iter().map(|p| p.health).max().unwrap_or(Health::Ok),
            problems,
        }
    }
}

impl GatewayHealth {
    /// What is said of a disk the journal is about to fill.
    pub fn journal_disk(&self) -> Option<&str> {
        let short = |p: &&Problem| p.component == JOURNAL && p.health == Health::Warn;
        self.problems.iter().find(short)?.detail.as_deref()
    }
}

/// A moment as the JSON has it: RFC 3339 in UTC, to the millisecond.
pub fn instant(at: SystemTime) -> String {
    jiff::Timestamp::try_from(at).map_or_else(|_| String::new(), |t| format!("{t:.3}"))
}

// --- The reading -------------------------------------------------------------------------------

/// What the status says that does not change while the gateway runs.
pub struct Fixed {
    pub started: SystemTime,
    /// The settings in service with every default filled in, and the defaults alone
    pub configuration: Value,
    pub configuration_defaults: Value,
    /// The server.yaml that was read, if there was one
    pub configuration_file: Option<PathBuf>,
    pub routes_file: PathBuf,
    pub work_dir: PathBuf,
    /// The free space below which the journal is about to stop: two more segments a shard
    pub journal_needs: u64,
}

impl Fixed {
    pub fn new(
        config: &ServerConfig,
        config_file: Option<&Path>,
        routes_file: &Path,
        started: SystemTime,
        env: Environment<'_>,
    ) -> Self {
        let absolute = |path: &Path| std::path::absolute(path).unwrap_or_else(|_| path.to_owned());
        let cpus = std::thread::available_parallelism().map_or(1, std::num::NonZero::get);
        let storage = config.storage();
        Self {
            started,
            configuration: config.effective(env, cpus),
            configuration_defaults: ServerConfig::default().effective(env, cpus),
            configuration_file: config_file.map(absolute),
            routes_file: absolute(routes_file),
            work_dir: storage.work_dir(env).into(),
            journal_needs: (2 * u64::try_from(storage.shard_count(cpus)).unwrap_or(0))
                .saturating_mul(storage.shard_size()),
        }
    }
}

/// One rendering of the status.
pub struct Report {
    pub json: Vec<u8>,
    pub metrics: Vec<u8>,
    pub health: GatewayHealth,
}

/// One shard of the journal.
#[derive(Serialize)]
struct Shard {
    shard: usize,
    bytes_placed: u64,
    failure: Option<Arc<str>>,
}

#[derive(Debug, Default, Serialize)]
struct Process {
    resident: u64,
    open_fds: u64,
    max_fds: u64,
}

impl Report {
    pub fn render(gateway: &Gateway, fixed: &Fixed) -> Report {
        // Taken before anything is read, so that every value is at least this recent
        let rendered_at = SystemTime::now();
        let runtime = gateway.current();
        let shared = &runtime.shared;
        let routes_status = gateway.status();
        let (metrics, histograms): (Vec<_>, Vec<_>) = shared
            .metrics
            .all()
            .iter()
            .map(|(id, counters)| {
                let mut histogram = String::new();
                counters.histogram(ROUTE_DURATION, &escaped(id), &mut histogram);
                (counters.view(id), histogram)
            })
            .unzip();
        let available = usable_space(&fixed.work_dir);
        let mut journal_problems = Vec::new();
        if let Some(available) = available.filter(|a| *a < fixed.journal_needs) {
            journal_problems.push(Problem::of_gateway(
                JOURNAL,
                Health::Warn,
                format!(
                    "Journal disk has {} free, less than two more segments per shard ({}); journaling stops when it is full",
                    readable(available),
                    readable(fixed.journal_needs)
                ),
            ));
        }
        let mut shards = Vec::new();
        for (shard, journal) in shared.journaling.iter().flat_map(|j| j.journal.shards()).enumerate() {
            let failure = journal.failure();
            if let Some(failure) = &failure {
                journal_problems.push(Problem::of_gateway(
                    JOURNAL,
                    Health::Error,
                    format!(
                        "Shard {shard} stopped ({failure}); requests it would journal fail until the gateway restarts"
                    ),
                ));
            }
            shards.push(Shard {
                shard,
                bytes_placed: journal.bytes_placed(),
                failure,
            });
        }
        let swept = shared.journaling.as_ref().map(|j| j.retention.swept());
        let retention = swept.as_ref().map(|swept| {
            json!({
                "last_sweep": swept.at.map(instant),
                "segments_deleted": swept.deleted,
                "problem": swept.problem,
            })
        });
        let (route_configs, components) = live_routes(&runtime);
        let health = GatewayHealth::of(&routes_status, journal_problems, &components);
        let process = Process::now();
        let connections = shared.listener.view();
        let unrouted_requests = shared.metrics.unrouted_requests();
        let mut unrouted_journal = runtime.view.unrouted_journal.clone();
        if let Some(route) = &runtime.routes.unrouted {
            count_rule_errors(&mut unrouted_journal, route);
        }
        let uptime = rendered_at.duration_since(fixed.started).unwrap_or_default();
        let json = json!({
            "rendered_at": instant(rendered_at),
            "system": {
                "version": VERSION,
                "uptime": format_duration(Duration::from_millis(uptime.as_millis() as u64)),
                "started_at": instant(fixed.started),
                "configuration": fixed.configuration,
                "configuration_defaults": fixed.configuration_defaults,
                "configuration_file": fixed.configuration_file,
                "memory": process,
            },
            "connector_statistics": connections,
            "journaling": {"available_space": available, "shards": shards, "retention": retention},
            "route_metrics": metrics,
            "unrouted_requests": unrouted_requests,
            "unrouted_journal": unrouted_journal,
            "upstream_health": upstream_health(&runtime),
            "route_version": runtime.view.version,
            "route_source_digest": runtime.view.source_digest,
            "route_source": {
                "file": fixed.routes_file,
                "loaded_at": instant(routes_status.loaded_at),
                "rejected_at": routes_status.rejected_at.map(instant),
                "unreadable_since": routes_status.unreadable_since.map(instant),
            },
            "route_configs": route_configs,
            "health": health,
        });

        let mut out = Text::default();
        out.metric("r7_info", "gauge", "The running r7, by version.")
            .sample("r7_info", &[("version", VERSION)], 1);
        let since = fixed.started.duration_since(UNIX_EPOCH).unwrap_or_default();
        out.metric(
            "r7_start_time_seconds",
            "gauge",
            "When the process started, in seconds since the epoch.",
        )
        .sample("r7_start_time_seconds", &[], since.as_secs());
        out.metric("r7_gateway_health", "gauge", "The gateway in one number: the worst any component reports, a rejected or unreadable routes.yaml or a journal disk short of two segments per shard counting as WARN, a stopped journal shard as ERROR. 0 OK, 1 WARN, 2 ERROR.")
            .sample("r7_gateway_health", &[], health.health as u8);
        out.metric(
            "r7_routes_config_rejected",
            "gauge",
            "1 while the latest edit of routes.yaml was rejected and the previous routes still run.",
        )
        .sample(
            "r7_routes_config_rejected",
            &[],
            u8::from(routes_status.rejected_at.is_some()),
        );
        out.metric("r7_unrouted_requests_total", "counter", "Requests no route matched.")
            .sample("r7_unrouted_requests_total", &[], unrouted_requests);
        out.metric(
            "r7_connections_active",
            "gauge",
            "Open client connections to the gateway port.",
        )
        .sample("r7_connections_active", &[], connections.active_connections);
        if let Some(available) = available {
            out.metric(
                "r7_journal_available_bytes",
                "gauge",
                "Free space for journals in the work directory.",
            )
            .sample("r7_journal_available_bytes", &[], available);
        }
        out.metric(
            "r7_journal_bytes_total",
            "counter",
            "Bytes the journal placed in its segments, after compression, by shard.",
        );
        for shard in &shards {
            let number = shard.shard.to_string();
            out.sample("r7_journal_bytes_total", &[("shard", &number)], shard.bytes_placed);
        }
        if let Some(swept) = &swept {
            out.metric(
                "r7_journal_segments_deleted_total",
                "counter",
                "Journal segments storage.retention deleted.",
            )
            .sample("r7_journal_segments_deleted_total", &[], swept.deleted);
        }
        out.routes(&metrics, &histograms);
        out.components(&components);
        out.held(&crate::held::counts());
        out.metric("r7_process_resident_bytes", "gauge", "Memory the process has in RAM.")
            .sample("r7_process_resident_bytes", &[], process.resident);
        out.metric("r7_process_open_fds", "gauge", "Open file descriptors.")
            .sample("r7_process_open_fds", &[], process.open_fds);
        out.metric("r7_process_max_fds", "gauge", "The file descriptor limit.")
            .sample("r7_process_max_fds", &[], process.max_fds);

        Report {
            json: json.to_string().into_bytes(),
            metrics: out.0.into_bytes(),
            health,
        }
    }
}

/// Each route as configured, with what its filters, upstream and journal rules report now, and
/// those reports on their own: a filter several routes share reports once.
fn live_routes(runtime: &Runtime) -> (Vec<Value>, Vec<Component>) {
    let mut configs = runtime.view.configs.clone();
    let mut components = Vec::new();
    let mut shared = HashSet::new();
    for (config, route) in configs.iter_mut().zip(&runtime.routes.list) {
        count_rule_errors(&mut config["journal"], route);
        let mut node = &mut config["filter_nodes"];
        for (position, filter) in (1..).zip(&route.filters) {
            if let Some(status) = filter.status() {
                node["status"] = json!(status);
                let owner = match node["level"].as_str() {
                    Some("root") => None,
                    Some("group") => route.group.clone(),
                    _ => Some(route.id.clone()),
                };
                if shared.insert(Arc::as_ptr(filter)) {
                    components.push(Component {
                        owner,
                        name: filter.name().to_owned(),
                        position,
                        status,
                    });
                }
            }
            node = &mut node["child"];
        }
        if let Some(status) = route.upstream.as_ref().and_then(|u| u.status()) {
            node["status"] = json!(status);
            components.push(Component {
                owner: Some(route.id.clone()),
                name: "upstream".to_owned(),
                position: 0,
                status,
            });
        }
    }
    (configs, components)
}

fn count_rule_errors(journal: &mut Value, route: &Route) {
    let Some(policy) = &route.journal else { return };
    let rules = policy.on_request.iter().chain(&policy.on_response);
    for (view, rule) in journal["rules"].as_array_mut().into_iter().flatten().zip(rules) {
        view["rule_errors"] = json!(rule.errors());
    }
}

/// Whether each health-checked target is up, in the order they are configured, by route; a route whose targets are not checked has
/// none.
fn upstream_health(runtime: &Runtime) -> BTreeMap<&str, Map<String, Value>> {
    let with_upstream = runtime
        .routes
        .list
        .iter()
        .filter_map(|r| Some((r, r.upstream.as_ref()?)));
    with_upstream
        .map(|(route, upstream)| {
            let states = upstream.target_states().into_iter();
            let redacted = states.map(|(uri, up)| (r7_core::view::redact_url_credentials(uri), json!(up)));
            (route.id.as_str(), redacted.collect())
        })
        .collect()
}

/// The space left for this process on the disk that holds `path`, or would once it is created.
fn usable_space(path: &Path) -> Option<u64> {
    let existing = path
        .ancestors()
        .map(|p| if p.as_os_str().is_empty() { Path::new(".") } else { p })
        .find(|p| p.exists())?;
    let disk = rustix::fs::statvfs(existing).ok()?;
    Some(disk.f_bavail.saturating_mul(disk.f_frsize))
}

/// `1.5 GB`.
fn readable(bytes: u64) -> String {
    let mut size = bytes as f64;
    let mut units = ["B", "KB", "MB", "GB", "TB", "PB", "EB"].into_iter();
    let mut unit = units.next().unwrap_or_default();
    while size >= 1024.0
        && let Some(next) = units.next()
    {
        size /= 1024.0;
        unit = next;
    }
    if unit == "B" {
        format!("{bytes} B")
    } else {
        format!("{size:.1} {unit}")
    }
}

impl Process {
    /// What `/proc` says; zeros where there is none.
    fn now() -> Self {
        let status = std::fs::read_to_string("/proc/self/status").unwrap_or_default();
        let resident_kb = status
            .lines()
            .find_map(|l| l.strip_prefix("VmRSS:")?.trim().strip_suffix("kB")?.trim().parse().ok())
            .unwrap_or(0u64);
        Self {
            resident: resident_kb * 1024,
            open_fds: std::fs::read_dir("/proc/self/fd").map_or(0, |fds| fds.count() as u64),
            max_fds: rustix::process::getrlimit(rustix::process::Resource::Nofile)
                .current
                .unwrap_or(0),
        }
    }
}

// --- Prometheus text ---------------------------------------------------------------------------

const ROUTE_DURATION: &str = "r7_route_request_duration_seconds";

/// The metrics in the Prometheus text format, 0.0.4.
#[derive(Default)]
struct Text(String);

impl Text {
    fn metric(&mut self, name: &str, kind: &str, help: &str) -> &mut Self {
        let _ = write!(self.0, "# HELP {name} {help}\n# TYPE {name} {kind}\n");
        self
    }

    fn sample(&mut self, name: &str, labels: &[(&str, &str)], value: impl Display) -> &mut Self {
        self.0.push_str(name);
        for (i, (label, text)) in labels.iter().enumerate() {
            let separator = if i == 0 { '{' } else { ',' };
            let _ = write!(self.0, "{separator}{label}=\"{}\"", escaped(text));
        }
        let end = if labels.is_empty() { "" } else { "}" };
        let _ = writeln!(self.0, "{end} {value}");
        self
    }

    fn routes(&mut self, routes: &[RouteMetrics], histograms: &[String]) {
        type Statuses = fn(&RouteMetrics) -> &BTreeMap<u16, u64>;
        type Gauge = fn(&RouteMetrics) -> i64;
        let codes: [(&str, &str, Statuses); 2] = [
            (
                "r7_route_requests_total",
                "Responses sent to clients, by route and status code.",
                |r| &r.request_statistics.client_statuses,
            ),
            (
                "r7_route_upstream_responses_total",
                "Responses received from upstreams, by route and status code.",
                |r| &r.request_statistics.upstream_statuses,
            ),
        ];
        for (name, help, statuses) in codes {
            self.metric(name, "counter", help);
            for route in routes {
                for (code, count) in statuses(route) {
                    self.sample(name, &[("route", &route.id), ("code", &code.to_string())], count);
                }
            }
        }
        let gauges: [(&str, &str, Gauge); 2] = [
            ("r7_route_active_requests", "Requests in progress, by route.", |r| {
                r.request_statistics.active
            }),
            ("r7_route_active_websockets", "Open WebSocket tunnels, by route.", |r| {
                r.request_statistics.websocket_active
            }),
        ];
        for (name, help, value) in gauges {
            self.metric(name, "gauge", help);
            for route in routes {
                self.sample(name, &[("route", &route.id)], value(route));
            }
        }
        let journaled = "r7_route_journal_plain_bytes_total";
        self.metric(journaled, "counter", "Bytes journaled, by route, before compression: a batch mixes routes, so what each takes on disk is not known (r7_journal_bytes_total).");
        for route in routes {
            self.sample(
                journaled,
                &[("route", &route.id)],
                route.traffic_flow.journal_storage_bytes,
            );
        }
        self.metric(
            ROUTE_DURATION,
            "histogram",
            "Time from request to response, by route, since the gateway started.",
        );
        histograms.iter().for_each(|h| self.0.push_str(h));
    }

    fn components(&mut self, components: &[Component]) {
        // What every route shares belongs to none: its label is empty, as a missing one is read
        let of = |c: &Component| (c.owner.clone().unwrap_or_default(), c.position.to_string());
        let health = "r7_component_health";
        self.metric(
            health,
            "gauge",
            "What a route's filter or upstream reports: 0 OK, 1 WARN, 2 ERROR.",
        );
        for c in components {
            let (route, position) = of(c);
            let labels = [("route", &*route), ("component", &c.name), ("position", &position)];
            self.sample(health, &labels, c.status.health as u8);
        }
        let value = "r7_component_value";
        self.metric(
            value,
            "gauge",
            "A number a route's filter or upstream reports, by name.",
        );
        for c in components {
            let (route, position) = of(c);
            for (name, number) in &c.status.values {
                let labels = [
                    ("route", &*route),
                    ("component", &c.name),
                    ("position", &position),
                    ("name", name),
                ];
                self.sample(value, &labels, number);
            }
        }
    }
}

impl Text {
    /// Left out until a plug-in has held a worker.
    fn held(&mut self, counts: &[(crate::held::Call, u64)]) {
        let name = "r7_extension_blocked_total";
        if counts.is_empty() {
            return;
        }
        self.metric(
            name,
            "counter",
            "Calls into a plug-in filter or predicate that held their worker thread 10 ms or longer.",
        );
        for (call, count) in counts {
            self.sample(name, &[("extension", call.name), ("stage", call.stage)], count);
        }
    }
}

/// A label's value as the format has it: a backslash, a quote and a line feed escaped.
fn escaped(text: &str) -> String {
    text.replace('\\', "\\\\").replace('"', "\\\"").replace('\n', "\\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sizes_are_shown_in_the_largest_unit() {
        assert_eq!(readable(1023), "1023 B");
        assert_eq!(readable(1536), "1.5 KB");
        assert_eq!(readable(400 << 20), "400.0 MB");
        assert_eq!(readable(u64::MAX), "16.0 EB");
    }

    #[test]
    fn label_values_are_escaped() {
        let mut out = Text::default();
        out.sample("m", &[("route", "a\"b\\c\nd"), ("code", "200")], 1);
        out.sample("n", &[], 2);
        assert_eq!(out.0, "m{route=\"a\\\"b\\\\c\\nd\",code=\"200\"} 1\nn 2\n");
    }

    #[test]
    fn space_is_asked_of_the_directory_that_will_hold_a_missing_one() {
        assert!(usable_space(Path::new("/tmp/not/there")).is_some_and(|b| b > 0));
        assert!(usable_space(Path::new("journals-not-there")).is_some());
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn the_process_has_memory_and_files() {
        let process = Process::now();
        assert!(process.resident > 0 && process.open_fds > 0 && process.max_fds >= process.open_fds);
    }
}
