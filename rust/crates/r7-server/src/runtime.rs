//! The routes and settings a running gateway works from, built from `routes.yaml` and
//! `server.yaml` as loaded by `r7-core` and `r7-config`.

use std::cell::Cell;
use std::collections::HashMap;
use std::sync::{Arc, OnceLock};

use r7_config::cidr::CidrRange;
use r7_config::server::ServerConfig;
use r7_core::build::{BuiltRoute, Level, Snapshot};
use r7_core::hosts::{self, HostName};
use r7_core::routes::{TargetStateOverride, UNROUTED_ROUTE_ID};
use r7_core::view;

use crate::filters::{RtFilter, SimpleMetrics};
use crate::headers::Headers;
use crate::health::HealthSpec;
use crate::journaling::{Policy, Rules};
use crate::matching::{Cond, OverBudget, RequestView, request_host};
use crate::metrics::{Bucket, Registry};
use crate::recording::Journaling;
use crate::remote::RemoteAddressResolver;
use crate::stats::ListenerStats;
use crate::upstream::{Options, Upstream};

/// What `server.yaml` sets for the data plane.
#[derive(Debug, Clone)]
pub struct Settings {
    pub max_head_bytes: u64,
    pub max_header_count: usize,
    pub max_entity: u64,
    pub resolver: RemoteAddressResolver,
    pub max_request_time: std::time::Duration,
    pub max_connections_per_target: usize,
    pub max_queue_per_target: usize,
    pub idle_ttl: std::time::Duration,
    pub max_connections: usize,
    pub idle_timeout: std::time::Duration,
    pub request_parse_timeout: std::time::Duration,
}

impl Settings {
    /// What the gateway port asks of its connections.
    pub fn limits(&self) -> crate::server::Limits {
        crate::server::Limits {
            max_connections: self.max_connections,
            idle_timeout: self.idle_timeout,
            request_parse_timeout: self.request_parse_timeout,
            max_header_count: self.max_header_count,
            max_head_bytes: self.max_head_bytes,
        }
    }

    pub fn of(config: &ServerConfig) -> Result<Self, String> {
        let limits = config.limits();
        let proxy = config.proxy();
        let max_head = limits.max_header_size();
        let trusted = limits
            .trusted_proxies
            .iter()
            .flatten()
            .flatten()
            .map(|cidr| CidrRange::parse(cidr))
            .collect::<Result<Vec<_>, _>>()?;
        Ok(Self {
            max_head_bytes: max_head,
            max_header_count: limits.max_header_count().max(0) as usize,
            max_entity: limits.max_entity_size(),
            resolver: RemoteAddressResolver::new(trusted),
            max_request_time: proxy.max_request_time(),
            max_connections_per_target: proxy.max_connections_per_target().max(1) as usize,
            max_queue_per_target: proxy.max_queue_size().max(0) as usize,
            idle_ttl: proxy.ttl(),
            max_connections: config.server().max_connections().max(1) as usize,
            idle_timeout: config.server().idle_timeout(),
            request_parse_timeout: config.http().request_parse_timeout(),
        })
    }
}

/// A route as requests run through it.
pub struct Route {
    pub id: String,
    pub group: Option<String>,
    /// What is journaled of its requests; `None` when nothing can be, whatever the rules decide.
    pub journal: Option<Arc<Policy>>,
    pub group_match: Option<Arc<Cond>>,
    pub own_match: Arc<Cond>,
    /// The entries of each `Host` its requests have passed, for the names a template uses.
    hosts: Arc<[Vec<HostName>]>,
    /// Every filter, in order; root and group filters are shared with the routes that share them.
    pub filters: Vec<Arc<RtFilter>>,
    pub client_request: Vec<Arc<RtFilter>>,
    pub upstream_request: Vec<Arc<RtFilter>>,
    pub response: Vec<Arc<RtFilter>>,
    pub completed: Vec<Arc<RtFilter>>,
    /// For a route built as another's fallback: how many of its client request filters ran on
    /// the route that fell back.
    pub started_client_request: usize,
    /// Whether the route has an upstream configured, and its targets.
    pub upstream: Option<Arc<Upstream>>,
    pub fallback: Option<String>,
    /// Its counters, from the first request a `SimpleMetrics` sees
    counters: OnceLock<Arc<Bucket>>,
}

impl Route {
    fn new(
        id: String,
        group_match: Option<Arc<Cond>>,
        own_match: Arc<Cond>,
        filters: Vec<Arc<RtFilter>>,
        started_client_request: usize,
        upstream: Option<Arc<Upstream>>,
        fallback: Option<String>,
    ) -> Self {
        let of = |phase: fn(&RtFilter) -> bool| filters.iter().filter(|f| phase(f)).cloned().collect();
        Self {
            id,
            group: None,
            journal: None,
            group_match,
            own_match,
            hosts: Arc::default(),
            client_request: of(RtFilter::on_client_request),
            upstream_request: of(RtFilter::on_upstream_request),
            response: of(RtFilter::on_response),
            completed: of(RtFilter::on_completed),
            filters,
            started_client_request,
            upstream,
            fallback,
            counters: OnceLock::new(),
        }
    }

    /// What `{host.name}` stands for in a request with these headers. The match gives it to every
    /// request but one that fell back to this route, whose host can be another.
    pub fn host_label(&self, name: &str, client: &Headers) -> Option<String> {
        hosts::label(&self.hosts, name, request_host(client)?)
    }

    pub fn counters(&self, filter: &SimpleMetrics) -> &Arc<Bucket> {
        self.counters
            .get_or_init(|| filter.registry.bucket(&self.id, filter.capacity, filter.interval))
    }

    pub fn matches(&self, request: &RequestView<'_>, draw: &Cell<f64>) -> Result<bool, OverBudget> {
        if let Some(group) = &self.group_match
            && !group.matches(request, draw)?
        {
            return Ok(false);
        }
        self.own_match.matches(request, draw)
    }
}

/// The routes of one configuration generation.
pub struct Routes {
    pub list: Vec<Arc<Route>>,
    /// What answers a request refused before any route was chosen, with an `unrouted` section:
    /// a route without filters, for its journal.
    pub unrouted: Option<Arc<Route>>,
    by_id: HashMap<String, Arc<Route>>,
    /// Fallback routes, by (route, fallback) id.
    fallbacks: HashMap<(String, String), Arc<Route>>,
}

/// The compiled policy, or `None` for one that can record nothing.
fn journal_policy(policy: &r7_core::build::JournalPolicy, rules: &mut Rules) -> Result<Option<Arc<Policy>>, String> {
    let policy = Policy::build(policy, rules)?;
    Ok(policy.may_journal().then(|| Arc::new(policy)))
}

fn contains(list: &[Arc<RtFilter>], filter: &Arc<RtFilter>) -> bool {
    list.iter().any(|f| Arc::ptr_eq(f, filter))
}

/// What identifies a route's upstream within one loaded configuration. Group and route ids are one
/// namespace.
pub fn upstream_key(built: &BuiltRoute) -> String {
    match built.upstream_level {
        Level::Root => "root".to_owned(),
        Level::Group => format!("group:{}", built.group.as_deref().unwrap_or_default()),
        Level::Route => format!("route:{}", built.id),
    }
}

impl Routes {
    pub fn build(snapshot: &Snapshot, settings: &Settings, metrics: &Arc<Registry>) -> Result<Self, String> {
        let mut root: Option<Vec<Arc<RtFilter>>> = None;
        let mut groups: HashMap<String, Vec<Arc<RtFilter>>> = HashMap::new();
        let mut upstreams: HashMap<String, Arc<Upstream>> = HashMap::new();
        let mut rules = Rules::default();
        let mut list = Vec::new();
        for built in &snapshot.routes {
            list.push(Arc::new(Self::route(
                built,
                settings,
                metrics,
                &mut root,
                &mut groups,
                &mut upstreams,
                &mut rules,
            )?));
        }
        let by_id: HashMap<String, Arc<Route>> = list.iter().map(|r| (r.id.clone(), r.clone())).collect();
        let mut fallbacks = HashMap::new();
        for route in &list {
            if let Some(fallback) = route.fallback.as_ref().and_then(|id| by_id.get(id)) {
                fallbacks.insert(
                    (route.id.clone(), fallback.id.clone()),
                    Arc::new(Self::fallback_of(route, fallback)),
                );
            }
        }
        let unrouted = match &snapshot.unrouted {
            None => None,
            Some(policy) => {
                let mut route = Route::new(
                    UNROUTED_ROUTE_ID.to_owned(),
                    None,
                    Arc::new(Cond::Const(false)),
                    Vec::new(),
                    0,
                    None,
                    None,
                );
                route.journal = journal_policy(policy, &mut rules).map_err(|e| format!("unrouted: {e}"))?;
                Some(Arc::new(route))
            }
        };
        Ok(Self {
            list,
            unrouted,
            by_id,
            fallbacks,
        })
    }

    fn route(
        built: &BuiltRoute,
        settings: &Settings,
        metrics: &Arc<Registry>,
        root: &mut Option<Vec<Arc<RtFilter>>>,
        groups: &mut HashMap<String, Vec<Arc<RtFilter>>>,
        upstreams: &mut HashMap<String, Arc<Upstream>>,
        rules: &mut Rules,
    ) -> Result<Route, String> {
        let in_route = |e: String| format!("route '{}': {e}", built.id);
        let own_match = Arc::new(Cond::build(&built.own_match).map_err(in_route)?);
        let group_match = match &built.group_match {
            Some(condition) => Some(Arc::new(Cond::build(condition).map_err(in_route)?)),
            None => None,
        };
        let build = |range: &[r7_core::filters::Filter]| {
            range
                .iter()
                .map(|f| RtFilter::build(f, metrics).map(Arc::new))
                .collect::<Result<Vec<_>, _>>()
                .map_err(in_route)
        };
        let (root_end, group_end) = (built.root_filters, built.root_filters + built.group_filters);
        let mut filters = match root {
            Some(shared) => shared.clone(),
            None => {
                let shared = build(&built.filters[..root_end])?;
                *root = Some(shared.clone());
                shared
            }
        };
        match &built.group {
            Some(group) if built.group_filters > 0 => {
                if !groups.contains_key(group) {
                    groups.insert(group.clone(), build(&built.filters[root_end..group_end])?);
                }
                filters.extend(groups[group].iter().cloned());
            }
            _ => filters.extend(build(&built.filters[root_end..group_end])?),
        }
        filters.extend(build(&built.filters[group_end..])?);
        let key = upstream_key(built);
        let upstream = match &built.upstream {
            None => None,
            // Routes with one key inherit every upstream key from the same declarations: one
            // pool, one queue, one round robin and one target state for all of them
            Some(_) if upstreams.contains_key(&key) => upstreams.get(&key).cloned(),
            Some(config) => {
                let urls: Vec<String> = config
                    .targets
                    .iter()
                    .flat_map(|t| t.iter())
                    .filter_map(|t| t.url.clone())
                    .collect();
                let timeouts = config.timeouts.unwrap_or_default();
                let options = Options {
                    read_timeout: timeouts.read(),
                    connect_timeout: timeouts.connect(),
                    idle_ttl: settings.idle_ttl,
                    max_connections_per_target: settings.max_connections_per_target,
                    max_queue_per_target: settings.max_queue_per_target,
                    max_request_time: settings.max_request_time,
                    preserve_host: config.preserve_host.unwrap_or(false),
                };
                let (force_down, health) = match &config.health_check {
                    None => (false, None),
                    Some(check) => match check.r#override {
                        Some(TargetStateOverride::ForceDown) => (true, None),
                        Some(TargetStateOverride::ForceUp) => (false, None),
                        _ => (
                            false,
                            Some(HealthSpec {
                                path: check.path().to_owned(),
                                interval: check.interval(),
                                rise: check.rise(),
                                fall: check.fall(),
                            }),
                        ),
                    },
                };
                let mut upstream = Upstream::new(options, &urls, !force_down).map_err(in_route)?;
                upstream.health = health;
                upstream.shows_health = config.health_check.is_some();
                let shared = Arc::new(upstream);
                upstreams.insert(key, shared.clone());
                Some(shared)
            }
        };
        let fallback = built
            .upstream
            .as_ref()
            .and_then(|u| u.fallback.as_ref())
            .and_then(|f| f.route_id.clone())
            .filter(|id| !id.trim().is_empty());
        let mut route = Route::new(built.id.clone(), group_match, own_match, filters, 0, upstream, fallback);
        route.group = built.group.clone();
        route.hosts = built.required_hosts().into();
        route.journal = journal_policy(&built.journal, rules).map_err(in_route)?;
        Ok(route)
    }

    /// `route` falling back to `fallback`: the filters whose request phase already ran, those the two
    /// share, then the fallback's own.
    fn fallback_of(route: &Route, fallback: &Route) -> Route {
        let started: Vec<Arc<RtFilter>> = route
            .filters
            .iter()
            .filter(|f| f.on_client_request())
            .cloned()
            .collect();
        let carried: Vec<Arc<RtFilter>> = route
            .filters
            .iter()
            .filter(|f| contains(&started, f) || contains(&fallback.filters, f))
            .cloned()
            .collect();
        let mut chain = carried.clone();
        chain.extend(fallback.filters.iter().filter(|f| !contains(&carried, f)).cloned());
        let started_count = carried.iter().filter(|f| contains(&started, f)).count();
        // Its journal is never asked for: the exchange's was opened by the route first matched
        let mut built = Route::new(
            fallback.id.clone(),
            fallback.group_match.clone(),
            fallback.own_match.clone(),
            chain,
            started_count,
            fallback.upstream.clone(),
            fallback.fallback.clone(),
        );
        built.hosts = fallback.hosts.clone();
        built
    }

    /// The first route whose `match` the request meets.
    pub fn find(&self, request: &RequestView<'_>) -> Result<Option<Arc<Route>>, OverBudget> {
        let draw = Cell::new(f64::NAN);
        for route in &self.list {
            if route.matches(request, &draw)? {
                return Ok(Some(route.clone()));
            }
        }
        Ok(None)
    }

    pub fn by_id(&self, id: &str) -> Option<&Arc<Route>> {
        self.by_id.get(id)
    }

    /// `route`'s fallback, built for falling back from it.
    pub fn fallback_of_route(&self, route: &Route) -> Option<Arc<Route>> {
        let id = route.fallback.as_ref()?;
        let original = self
            .by_id
            .get(&route.id)
            .is_some_and(|r| std::ptr::eq(r.as_ref(), route));
        if original {
            return self.fallbacks.get(&(route.id.clone(), id.clone())).cloned();
        }
        // A route that is itself a fallback (A -> B -> C): C is built from B as A left it, so
        // that every filter started on A stays in the chain
        let fallback = self.by_id.get(id)?;
        Some(Arc::new(Self::fallback_of(route, fallback)))
    }
}

/// What outlives a reload of the routes.
#[derive(Clone, Default)]
pub struct Shared {
    /// May only be left out for routes that journal nothing
    pub journaling: Option<Arc<Journaling>>,
    pub metrics: Arc<Registry>,
    pub listener: Arc<ListenerStats>,
}

impl Shared {
    /// The journal and the counters in `storage.work_dir`.
    pub fn open(config: &ServerConfig, env: r7_config::server::Environment<'_>) -> Result<Self, String> {
        let journaling = Journaling::open(config, env)?;
        let metrics = Registry::open(config.storage().work_dir(env).as_ref())?;
        Ok(Self {
            journaling: Some(journaling),
            metrics: Arc::new(metrics),
            listener: Arc::default(),
        })
    }
}

/// Everything a request is handled with.
pub struct Runtime {
    pub settings: Settings,
    pub routes: Routes,
    pub shared: Shared,
    /// The routes as the management port shows them, before anything has happened to them
    pub view: view::Routes,
    /// The health monitors of these routes' upstreams, stopped with the runtime
    monitors: std::sync::Mutex<Vec<tokio::task::JoinHandle<()>>>,
}

impl Runtime {
    /// Whether [`Runtime::new`] takes this configuration: builds all of it and keeps nothing.
    pub fn check(config: &ServerConfig, snapshot: &Snapshot) -> Result<(), String> {
        let settings = Settings::of(config)?;
        Routes::build(snapshot, &settings, &Arc::default()).map(drop)
    }

    pub fn new(config: &ServerConfig, snapshot: &Snapshot, shared: Shared) -> Result<Self, String> {
        let settings = Settings::of(config)?;
        let routes = Routes::build(snapshot, &settings, &shared.metrics)?;
        if shared.journaling.is_none()
            && let Some(route) = routes.list.iter().chain(&routes.unrouted).find(|r| r.journal.is_some())
        {
            return Err(format!("route '{}' is journaled, and no journal is open", route.id));
        }
        let security = config.storage().journal_security();
        let view = view::Routes::of(
            snapshot,
            &view::SafeHeaders {
                request: &security.safe_request_headers(),
                response: &security.safe_response_headers(),
            },
        );
        Ok(Self {
            settings,
            routes,
            shared,
            view,
            monitors: std::sync::Mutex::new(Vec::new()),
        })
    }

    /// Puts the `SimpleMetrics` windows of these routes in force, for the counters they share
    /// with the routes they replace.
    pub(crate) fn configure_metrics(&self) {
        let windows = self.routes.list.iter().filter_map(|route| {
            let mut from = route;
            // A route without the filter is counted by that of the route it falls back to.
            // Validation refuses a cycle, so this ends
            let first = loop {
                let first = from.filters.iter().find_map(|filter| match &**filter {
                    RtFilter::SimpleMetrics(f) => Some((f.capacity, f.interval)),
                    _ => None,
                });
                if first.is_some() {
                    break first;
                }
                from = self.routes.by_id.get(from.fallback.as_ref()?)?;
            };
            Some((route.id.clone(), first?))
        });
        self.shared.metrics.configure(windows.collect());
    }

    /// Starts the health monitor of every upstream that has one, once per shared upstream.
    /// Called when the routes start being served; needs a Tokio runtime.
    /// Starts each upstream's health monitor once; a second call (another listener on the same
    /// runtime) starts nothing more.
    pub fn start_health_checks(&self) {
        let mut started: Vec<*const Upstream> = Vec::new();
        let Ok(mut monitors) = self.monitors.lock() else {
            return;
        };
        // Once per runtime, however many listeners serve it
        if !monitors.is_empty() {
            return;
        }
        for route in &self.routes.list {
            let Some(upstream) = &route.upstream else { continue };
            let Some(spec) = upstream.health.clone() else { continue };
            if started.contains(&Arc::as_ptr(upstream)) {
                continue;
            }
            started.push(Arc::as_ptr(upstream));
            monitors.push(crate::health::start(upstream.clone(), spec));
        }
    }
}

impl Runtime {
    /// Stops the health monitors for good: these routes were replaced.
    pub fn stop_health_checks(&self) {
        if let Ok(monitors) = self.monitors.lock() {
            for monitor in monitors.iter() {
                monitor.abort();
            }
        }
    }
}

impl Drop for Runtime {
    fn drop(&mut self) {
        if let Ok(monitors) = self.monitors.lock() {
            for monitor in monitors.iter() {
                monitor.abort();
            }
        }
    }
}

impl Runtime {
    /// The runtime for `routes.yaml` and `server.yaml` as they are written, with `env` for the
    /// `${...}` references, with its journal opened; `Err` with a message an operator reads.
    pub fn load(
        routes: (&std::path::Path, &str),
        server: (&std::path::Path, Option<&str>),
        env: r7_config::server::Environment<'_>,
    ) -> Result<Self, String> {
        let config = r7_config::server::load(server.0, server.1, env).map_err(|e| e.to_string())?;
        let snapshot = r7_core::build::build_from(routes.0, routes.1, env).map_err(|e| e.to_string())?;
        let shared = Shared::open(&config, env)?;
        Self::new(&config, &snapshot, shared)
    }
}
