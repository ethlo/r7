//! `PeriodicUpstreamHealthMonitor`: active health checks of an upstream's targets. Every
//! `interval`, from the moment the routes are served, each target gets `GET <path>`; a `200`
//! within two seconds is a success. `rise` successes in a row bring a target back, `fall`
//! failures in a row take it out. Targets start out up.

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use http_body_util::BodyExt;
use tokio::task::JoinHandle;
use tokio::time::{MissedTickBehavior, timeout};

use crate::body;
use crate::upstream::{Options, Target, Upstream};

/// Java's probe client: two seconds to connect, two for the whole exchange.
const PROBE_TIMEOUT: Duration = Duration::from_secs(2);

/// How an upstream's targets are probed (`health_check` without an `override`).
#[derive(Debug, Clone)]
pub struct HealthSpec {
    pub path: String,
    pub interval: Duration,
    pub rise: i32,
    pub fall: i32,
}

/// Consecutive results per target, primed as if each had just risen.
struct Counters {
    successes: i32,
    failures: i32,
    up: bool,
}

/// Starts probing the upstream's targets; the task runs until aborted.
pub fn start(upstream: Arc<Upstream>, spec: HealthSpec) -> JoinHandle<()> {
    tokio::spawn(async move {
        let counters: Arc<Mutex<HashMap<String, Counters>>> = Arc::new(Mutex::new(
            upstream
                .targets()
                .iter()
                .map(|t| {
                    let primed = Counters {
                        successes: spec.rise,
                        failures: 0,
                        up: true,
                    };
                    (t.uri.clone(), primed)
                })
                .collect(),
        ));
        // The first probe goes out at once, so that a target that is down is known to be down
        // as soon after loading as it can be
        let mut ticks = tokio::time::interval(spec.interval.max(Duration::from_millis(1)));
        ticks.set_missed_tick_behavior(MissedTickBehavior::Delay);
        // Owned here, so stopping the monitor cancels the probes in flight too
        let mut probes = tokio::task::JoinSet::new();
        // A target whose probe is still out is not probed again, so a short interval and a
        // target that stalls cannot pile up connections to it
        let in_flight: Arc<Mutex<HashSet<String>>> = Arc::new(Mutex::new(HashSet::new()));
        loop {
            ticks.tick().await;
            while probes.try_join_next().is_some() {}
            for target in upstream.targets() {
                if !in_flight.lock().is_ok_and(|mut set| set.insert(target.uri.clone())) {
                    continue;
                }
                let (upstream, target, counters, spec, in_flight) = (
                    upstream.clone(),
                    target.clone(),
                    counters.clone(),
                    spec.clone(),
                    in_flight.clone(),
                );
                probes.spawn(async move {
                    let healthy = probe(&target, &spec.path).await;
                    // Out of flight only once its result is recorded, so a newer probe's result
                    // never lands before this one's
                    record(&upstream, &target.uri, healthy, &spec, &counters);
                    if let Ok(mut set) = in_flight.lock() {
                        set.remove(&target.uri);
                    }
                });
            }
        }
    })
}

fn record(
    upstream: &Upstream,
    uri: &str,
    healthy: bool,
    spec: &HealthSpec,
    counters: &Mutex<HashMap<String, Counters>>,
) {
    let Ok(mut counters) = counters.lock() else {
        return;
    };
    let Some(c) = counters.get_mut(uri) else {
        return;
    };
    if healthy {
        c.failures = 0;
        c.successes = c.successes.saturating_add(1);
    } else {
        c.successes = 0;
        c.failures = c.failures.saturating_add(1);
    }
    let should_be_up = if c.successes >= spec.rise {
        true
    } else if c.failures >= spec.fall {
        false
    } else {
        c.up
    };
    if should_be_up != c.up {
        c.up = should_be_up;
        if should_be_up {
            upstream.on_target_up(uri);
        } else {
            upstream.on_target_down(uri);
        }
    }
}

/// One probe: whether `GET <path>` answers `200` within the timeout. The path starts with `/`
/// and replaces the target's own path, as `URI.resolve` does in Java.
async fn probe(target: &Target, path: &str) -> bool {
    let options = Options {
        read_timeout: PROBE_TIMEOUT,
        connect_timeout: PROBE_TIMEOUT,
        idle_ttl: PROBE_TIMEOUT,
        max_connections_per_target: 1,
        max_queue_per_target: 0,
        max_request_time: PROBE_TIMEOUT,
        preserve_host: false,
    };
    let deadline = std::time::Instant::now() + PROBE_TIMEOUT;
    timeout(PROBE_TIMEOUT, async {
        let mut conn = target
            .connect_with(&options, deadline, crate::tls::connector())
            .await
            .ok()?;
        let request = hyper::Request::get(path)
            .header(http::header::HOST, target.address.host_header.as_str())
            .header(http::header::USER_AGENT, "r7-health-check")
            .body(body::empty())
            .ok()?;
        let response = conn.sender.send_request(request).await.ok()?;
        let ok = response.status() == http::StatusCode::OK;
        // Read to the end and thrown away, as Java's discarding body handler does: a body cut
        // short or badly framed fails the probe
        let mut body = response.into_body();
        while let Some(frame) = body.frame().await {
            frame.ok()?;
        }
        Some(ok)
    })
    .await
    .ok()
    .flatten()
    .unwrap_or(false)
}
