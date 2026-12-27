//! The management port: the dashboard, the status JSON it reads, `/metrics`, `/health` and
//! `/ready`. It only reads, and answers from a report rendered every two seconds, so asking
//! costs nothing however often (Java's `ManagementEndpoint`).

use std::collections::HashSet;
use std::net::Ipv4Addr;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use arc_swap::ArcSwapOption;
use base64::Engine;
use bytes::Bytes;
use hyper::header::{self, HeaderName, HeaderValue};
use hyper::{Method, Request, Response, StatusCode};
use r7_config::server::{Environment, ServerConfig};
use sha2::{Digest, Sha256};

use crate::body::{RtBody, empty, full};
use crate::reload::Gateway;
use crate::report::{Fixed, Health, Report};
use crate::server::{self, Limits};
use crate::upstream::latin1;

const RENDER_INTERVAL: Duration = Duration::from_secs(2);

/// `/health` fails once the report is older than this. The thread that renders it also checks
/// upstreams and reloads routes.yaml, so a report that is no longer renewed says that these have
/// stalled as well.
const STALE_AFTER: Duration = Duration::from_secs(10);

/// The page is shared with the Java gateway, and reads the same JSON.
const PAGE: &str = include_str!("../../../../r7-server/src/main/resources/dashboard/default/page.html");

const PROMETHEUS_TEXT: &str = "text/plain; version=0.0.4; charset=utf-8";

/// A report as it is served.
struct Rendered {
    json: Bytes,
    metrics: Bytes,
    health_body: Bytes,
    health: Health,
    at: Instant,
}

/// The management port's answers.
pub struct Management {
    gateway: Arc<Gateway>,
    fixed: Fixed,
    hosts: HostPolicy,
    limits: Limits,
    security_headers: [(HeaderName, HeaderValue); 5],
    rendered: ArcSwapOption<Rendered>,
    /// Whether the log has said that the journal's disk is filling up, not to say it at every render.
    told_of_disk: AtomicBool,
}

impl Management {
    pub fn new(
        gateway: Arc<Gateway>,
        config: &ServerConfig,
        fixed: Fixed,
        env: Environment<'_>,
    ) -> Result<Self, String> {
        let management = config.management();
        let policy = content_security_policy(PAGE)?;
        let policy = HeaderValue::from_str(&policy).map_err(|e| e.to_string())?;
        let this = Self {
            gateway,
            fixed,
            hosts: HostPolicy::new(
                &management.host(env),
                management.allowed_hosts.iter().flatten().flatten(),
            ),
            limits: Limits {
                max_connections: usize::try_from(management.max_connections()).unwrap_or(1),
                idle_timeout: management.idle_timeout(),
                request_parse_timeout: management.request_parse_timeout(),
                max_header_count: 100,
                max_head_bytes: 16 * 1024,
            },
            security_headers: [
                (header::CACHE_CONTROL, HeaderValue::from_static("no-store")),
                (header::X_CONTENT_TYPE_OPTIONS, HeaderValue::from_static("nosniff")),
                (header::X_FRAME_OPTIONS, HeaderValue::from_static("DENY")),
                (header::REFERRER_POLICY, HeaderValue::from_static("no-referrer")),
                (header::CONTENT_SECURITY_POLICY, policy),
            ],
            rendered: ArcSwapOption::empty(),
            told_of_disk: AtomicBool::new(false),
        };
        // Now, so that the port has an answer from the moment it listens
        this.render();
        Ok(this)
    }

    /// Renders the report now. A failure keeps the one before, which ages until `/health` tells.
    pub fn render(&self) {
        let rendering = std::panic::AssertUnwindSafe(|| self.renew());
        if std::panic::catch_unwind(rendering).is_err() {
            tracing::error!("could not render the management port's status");
        }
    }

    fn renew(&self) {
        // Its age is that of its oldest reading, not of the end of a slow rendering
        let at = Instant::now();
        let report = Report::render(&self.gateway, &self.fixed);
        let short = report.health.journal_disk();
        let told = self.told_of_disk.swap(short.is_some(), Ordering::Relaxed);
        if let Some(short) = short.filter(|_| !told) {
            tracing::warn!("{short}");
        }
        let health = serde_json::json!({
            "status": "UP",
            "health": report.health.health,
            "problems": report.health.problems,
        });
        self.rendered.store(Some(Arc::new(Rendered {
            json: report.json.into(),
            metrics: report.metrics.into(),
            health_body: health.to_string().into(),
            health: report.health.health,
            at,
        })));
    }

    /// Serves the port, and keeps the report fresh, until the gateway stops.
    pub async fn serve(self: Arc<Self>, listener: tokio::net::TcpListener) {
        let limits = self.limits;
        let mut ticks = tokio::time::interval_at((Instant::now() + RENDER_INTERVAL).into(), RENDER_INTERVAL);
        ticks.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        let open = Arc::new(tokio::sync::Semaphore::new(limits.max_connections));
        let stopping = self.gateway.stopping();
        tokio::pin!(stopping);
        loop {
            let accepted = tokio::select! {
                () = stopping.as_mut() => return,
                _ = ticks.tick() => {
                    self.render();
                    continue;
                }
                // Past max_connections, new ones wait in the backlog
                accepted = async {
                    let place = open.clone().acquire_owned().await;
                    listener.accept().await.map(|(stream, _)| (stream, place))
                } => accepted,
            };
            let Ok((stream, place)) = accepted else {
                tokio::time::sleep(Duration::from_millis(10)).await;
                continue;
            };
            let this = self.clone();
            let stopping = self.gateway.stopping();
            tokio::spawn(async move {
                let _place = place;
                let answer = move |request: Request<hyper::body::Incoming>| {
                    let answer = this.answer(&request);
                    async move { (answer, None) }
                };
                server::serve_connection(stream, limits, stopping, answer).await;
            });
        }
    }

    /// The answer to one request; nothing is computed for it.
    pub fn answer<B>(&self, request: &Request<B>) -> Response<RtBody> {
        let text = |name: HeaderName| request.headers().get(name).map(|v| latin1(v.as_bytes()));
        // A name the operator did not configure is what DNS rebinding looks like from here
        if !text(header::HOST).is_none_or(|host| self.hosts.allows(&host)) {
            return self.response(StatusCode::MISDIRECTED_REQUEST, None);
        }
        if !matches!(*request.method(), Method::GET | Method::HEAD) {
            let mut refused = self.response(StatusCode::METHOD_NOT_ALLOWED, None);
            refused
                .headers_mut()
                .insert(header::ALLOW, HeaderValue::from_static("GET, HEAD"));
            return refused;
        }
        let rendered = self.rendered.load_full();
        let path = request.uri().path();
        if let "/health" | "/ready" = path {
            let Some(fresh) = rendered.filter(|r| r.at.elapsed() <= STALE_AFTER) else {
                return self.json(
                    StatusCode::SERVICE_UNAVAILABLE,
                    Bytes::from_static(b"{\"status\":\"DOWN\"}"),
                );
            };
            // Alive whatever its parts report: a restart would not mend them. Ready is for
            // whoever chooses which gateway to send requests to
            let ok = path == "/health" || fresh.health != Health::Error;
            let status = if ok {
                StatusCode::OK
            } else {
                StatusCode::SERVICE_UNAVAILABLE
            };
            return self.json(status, fresh.health_body.clone());
        }
        let metrics = path == "/metrics";
        if metrics || text(header::ACCEPT).is_some_and(|accept| accept.contains("application/json")) {
            return match rendered {
                None => self.response(StatusCode::SERVICE_UNAVAILABLE, None),
                Some(r) if metrics => self.response(StatusCode::OK, Some((PROMETHEUS_TEXT, r.metrics.clone()))),
                Some(r) => self.json(StatusCode::OK, r.json.clone()),
            };
        }
        self.response(
            StatusCode::OK,
            Some(("text/html; charset=utf-8", Bytes::from_static(PAGE.as_bytes()))),
        )
    }

    fn json(&self, status: StatusCode, body: Bytes) -> Response<RtBody> {
        self.response(status, Some(("application/json", body)))
    }

    fn response(&self, status: StatusCode, content: Option<(&'static str, Bytes)>) -> Response<RtBody> {
        let mut response = Response::new(empty());
        *response.status_mut() = status;
        response.headers_mut().extend(self.security_headers.iter().cloned());
        if let Some((kind, body)) = content {
            response
                .headers_mut()
                .insert(header::CONTENT_TYPE, HeaderValue::from_static(kind));
            *response.body_mut() = full(body);
        }
        response
    }
}

/// Runs the port on a thread of its own, along with what `background` starts there, until the
/// gateway stops. Returns once `background` has run: what it is to start, nobody else must.
pub fn start(
    management: Arc<Management>,
    listener: std::net::TcpListener,
    background: impl FnOnce(&Arc<Gateway>) + Send + 'static,
) -> Result<std::thread::JoinHandle<()>, String> {
    let failed = |e: std::io::Error| format!("cannot start the management port: {e}");
    let tokio = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(failed)?;
    let (started, starting) = std::sync::mpsc::channel();
    let run = move || {
        let serving = async {
            background(&management.gateway);
            let _ = started.send(());
            match tokio::net::TcpListener::from_std(listener) {
                Ok(listener) => management.clone().serve(listener).await,
                Err(e) => tracing::error!("the management port failed: {e}"),
            }
        };
        tokio.block_on(serving);
        // Not waiting for a file system that hangs under the reading of routes.yaml
        tokio.shutdown_background();
    };
    let thread = std::thread::Builder::new()
        .name("r7-management".to_owned())
        .spawn(run)
        .map_err(failed)?;
    starting
        .recv()
        .map_err(|_| "the management port stopped while it started".to_owned())?;
    Ok(thread)
}

/// Allows the page's one script by its hash, so that a script that got into the page any other
/// way does not run. Styles are inline too, and cannot run code.
fn content_security_policy(page: &str) -> Result<String, String> {
    let script = page
        .split_once("<script>")
        .and_then(|(before, rest)| Some((before, rest.split_once("</script>")?)))
        .filter(|(before, (_, after))| !before.contains("<script") && !after.contains("<script"))
        .map(|(_, (script, _))| script)
        .ok_or("the dashboard must have exactly one inline <script>")?;
    let hash = base64::engine::general_purpose::STANDARD.encode(Sha256::digest(script.as_bytes()));
    Ok(format!(
        "default-src 'none'; script-src 'sha256-{hash}'; style-src 'unsafe-inline'; img-src data:; connect-src 'self'; base-uri 'none'; form-action 'none'; frame-ancestors 'none'"
    ))
}

/// Which `Host` a request may name: `localhost`, the host the port is bound to, the
/// `management.allowed_hosts`, and any IP address. A page elsewhere that had its own name resolve
/// to this address (DNS rebinding) could otherwise read the port with the browser of someone who
/// can reach it.
struct HostPolicy(HashSet<String>);

impl HostPolicy {
    fn new<'a>(bound: &'a str, allowed: impl Iterator<Item = &'a String>) -> Self {
        let names = ["localhost", bound].into_iter().chain(allowed.map(String::as_str));
        Self(names.map(normalized).collect())
    }

    fn allows(&self, header: &str) -> bool {
        let header = header.trim();
        let host = match header.strip_prefix('[').and_then(|rest| rest.find(']')) {
            Some(end) => &header[..end + 2],
            None => header.split(':').next().unwrap_or_default(),
        };
        let host = normalized(host);
        let bracketed = host.strip_prefix('[').and_then(|h| h.strip_suffix(']'));
        // Nothing a name could have but an address: no registered name passes as one
        let is_v6 = |h: &str| !h.is_empty() && h.chars().all(|c| c.is_ascii_hexdigit() || c == ':' || c == '.');
        host.parse::<Ipv4Addr>().is_ok() || bracketed.is_some_and(is_v6) || self.0.contains(&host)
    }
}

fn normalized(host: &str) -> String {
    let lower = host.trim().to_lowercase();
    lower.strip_suffix('.').map(str::to_owned).unwrap_or(lower)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_names_that_are_this_port_s_are_answered() {
        let policy = HostPolicy::new("Admin.internal", [&"r7.example.com.".to_owned()].into_iter());
        for host in [
            "localhost",
            "LOCALHOST:9999",
            "localhost.",
            "admin.internal:80",
            "r7.example.com",
            "127.0.0.1:9999",
            "10.1.2.3",
            "[::1]:9999",
            "[::ffff:10.0.0.1]",
            " localhost ",
        ] {
            assert!(policy.allows(host), "{host}");
        }
        for host in [
            "",
            "evil.example.com",
            "localhost.evil.example.com",
            "1.2.3",
            "256.1.1.1",
            "1.2.3.4.evil.example.com",
            "[evil]",
            "[]",
            "[::1",
            "01.2.3.4",
        ] {
            assert!(!policy.allows(host), "{host}");
        }
    }

    #[test]
    fn the_policy_allows_the_page_s_script_and_no_other() {
        assert!(content_security_policy(PAGE).is_ok());
        let policy = content_security_policy("<script>alert(1)</script>").expect("one script");
        assert!(
            policy.contains("script-src 'sha256-bhHHL3z2vDgxUt0W3dWQOrprscmda2Y5pLsLg4GF+pI='"),
            "{policy}"
        );
        for page in [
            "",
            "<script>a",
            "<script>a</script><script>b</script>",
            "<script src=x></script><script>b</script>",
        ] {
            assert!(content_security_policy(page).is_err(), "{page}");
        }
    }
}
