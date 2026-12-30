//! The upstream side: targets and their pools of hyper connections, and the heads r7 sends and
//! relays (Java's `HttpUpstream`, `TargetAddress` and `Http1`).

use std::collections::{BTreeMap, VecDeque};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, RwLock, Weak};
use std::time::{Duration, Instant};

use http::HeaderValue;
use hyper::client::conn::http1::SendRequest;
use hyper_util::rt::TokioIo;
use r7_config::paced::Paced;
use tokio::net::TcpStream;
use tokio::sync::{OwnedSemaphorePermit, Semaphore};
use tokio::time::timeout;

use crate::body::RtBody;
use crate::headers::Headers;
use crate::report::{ComponentStatus, Health};

/// Largest upstream response head, and most header lines in one (Java's `UpstreamOptions`).
pub const MAX_HEAD_BYTES: usize = 64 * 1024;
pub const MAX_HEADER_COUNT: usize = 200;
const MAX_IDLE_PER_TARGET: usize = 64;

/// Connections waiting for a request.
#[derive(Default)]
struct IdlePool {
    /// The most recently used first, with when they were
    connections: VecDeque<(SendRequest<RtBody>, Instant)>,
    /// Whether a task is there to close them as they expire
    watched: bool,
}

/// How a route talks to its targets.
#[derive(Debug, Clone)]
pub struct Options {
    pub read_timeout: Duration,
    pub connect_timeout: Duration,
    pub idle_ttl: Duration,
    pub max_connections_per_target: usize,
    pub max_queue_per_target: usize,
    pub max_request_time: Duration,
    pub preserve_host: bool,
}

/// Where a target URL points (`TargetAddress.of`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TargetAddress {
    pub host: String,
    pub port: u16,
    pub secure: bool,
    pub base_path: String,
    pub host_header: String,
}

impl TargetAddress {
    pub fn of(url: &str) -> Result<Self, String> {
        let uri = r7_core::uri::parse(url)?;
        let host = uri.host.ok_or_else(|| format!("{url} names no host"))?;
        let secure = uri.scheme.as_deref().is_some_and(|s| s.eq_ignore_ascii_case("https"));
        let port = match uri.port {
            Some(p) => u16::try_from(p).map_err(|_| format!("{url} names a port out of range"))?,
            None if secure => 443,
            None => 80,
        };
        // The request's path starts with the '/' that would follow it
        let base_path = uri.path.trim_end_matches('/').to_owned();
        let host_header = if uri.port.is_some() {
            format!("{host}:{port}")
        } else {
            host.clone()
        };
        Ok(Self {
            host,
            port,
            secure,
            base_path,
            host_header,
        })
    }
}

/// A pooled connection and its slot, lent to an exchange until the response has all arrived.
/// Released, the connection goes back to its pool unless it was for one exchange only; dropped,
/// it closes. The slot comes back either way.
pub struct Lease {
    target: Arc<Target>,
    sender: SendRequest<RtBody>,
    reusable: bool,
    _permit: OwnedSemaphorePermit,
}

impl Lease {
    pub fn release(self) {
        if self.reusable {
            self.target.release(self.sender);
        }
    }
}

/// A pooled connection to a target: hyper's sender, its connection driven by its own task.
pub struct Conn {
    pub sender: SendRequest<RtBody>,
    pub reused: bool,
}

pub struct Target {
    pub uri: String,
    pub address: TargetAddress,
    /// `Host` as r7 sends it, made once; `None` for one that is not visible ASCII
    host_value: Option<HeaderValue>,
    /// Idle connections, one pool per worker (see [`crate::workers`])
    idle: Box<[Mutex<IdlePool>]>,
    /// How long a connection may wait there
    idle_ttl: Duration,
    slots: Arc<Semaphore>,
    waiting: AtomicUsize,
    max_queue: usize,
    failures: Paced,
}

/// Why a connection could not be had.
#[derive(Debug)]
pub enum ConnectError {
    /// Refused, or not made within the connect timeout: the next target may be tried.
    Failed(&'static str),
    /// Any other failure, such as a name that does not resolve.
    Other(String),
}

impl Target {
    fn new(uri: &str, max_connections: usize, max_queue: usize, idle_ttl: Duration) -> Result<Self, String> {
        let address = TargetAddress::of(uri)?;
        Ok(Self {
            uri: uri.to_owned(),
            host_value: HeaderValue::from_str(&address.host_header)
                .ok()
                .filter(|v| v.to_str().is_ok()),
            address,
            idle: (0..crate::workers::count()).map(|_| Mutex::default()).collect(),
            idle_ttl,
            slots: Arc::new(Semaphore::new(max_connections.min(Semaphore::MAX_PERMITS))),
            waiting: AtomicUsize::new(0),
            max_queue,
            failures: Paced::new(),
        })
    }

    /// Says why a request to this target failed: the client is only told that it did.
    pub fn failed(&self, request_id: &str, reason: impl std::fmt::Display) {
        if let Some(left_out) = self.failures.due() {
            tracing::warn!("Request {request_id}: {} failed: {reason}{left_out}", self.uri);
        }
    }

    /// A lone target outside any pool, for a one-off request such as a key fetch
    pub fn single(uri: &str) -> Result<Self, String> {
        Self::new(uri, 1, 0, Duration::ZERO)
    }

    /// A slot for one more request in flight, waiting until `deadline` behind at most
    /// `max_queue` others; `Err` with the reason when there is none.
    pub async fn acquire_slot(&self, deadline: Instant) -> Result<OwnedSemaphorePermit, &'static str> {
        if let Ok(permit) = self.slots.clone().try_acquire_owned() {
            return Ok(permit);
        }
        // Counted out again however the wait ends, a client that went away included
        struct Waiting<'a>(&'a AtomicUsize);
        impl Drop for Waiting<'_> {
            fn drop(&mut self) {
                self.0.fetch_sub(1, Ordering::SeqCst);
            }
        }
        let waiting = Waiting(&self.waiting);
        if self.waiting.fetch_add(1, Ordering::SeqCst) + 1 > self.max_queue {
            return Err("max_connections_per_target and max_queue_per_target are used up");
        }
        let result = tokio::time::timeout_at(deadline.into(), self.slots.clone().acquire_owned()).await;
        drop(waiting);
        match result {
            Ok(Ok(permit)) => Ok(permit),
            _ => Err("no connection came free within max_request_time"),
        }
    }

    /// An idle connection young enough to reuse, else a new one.
    pub async fn acquire(&self, options: &Options, deadline: Instant) -> Result<Conn, ConnectError> {
        let now = Instant::now();
        loop {
            let next = self.idle[crate::workers::current()]
                .lock()
                .map(|mut idle| idle.connections.pop_front())
                .ok()
                .flatten();
            let Some((sender, since)) = next else {
                break;
            };
            if now.duration_since(since) < self.idle_ttl && sender.is_ready() {
                return Ok(Conn { sender, reused: true });
            }
        }
        self.connect(options, deadline).await
    }

    pub async fn connect(&self, options: &Options, deadline: Instant) -> Result<Conn, ConnectError> {
        self.connect_with(options, deadline, crate::tls::connector()).await
    }

    /// A new connection, through `tls` for an `https` target. The connect timeout covers the
    /// TLS handshake; a target that does not finish it in time counts as unreachable.
    pub async fn connect_with(
        &self,
        options: &Options,
        deadline: Instant,
        tls: &tokio_rustls::TlsConnector,
    ) -> Result<Conn, ConnectError> {
        let started = Instant::now();
        let remaining = deadline.saturating_duration_since(started);
        if remaining < Duration::from_millis(1) {
            return Err(ConnectError::Failed(
                "max_request_time passed before it was connected to",
            ));
        }
        let limit = options.connect_timeout.min(remaining);
        let host = self.address.host.trim_start_matches('[').trim_end_matches(']');
        let stream = match timeout(limit, TcpStream::connect((host, self.address.port))).await {
            Err(_) => return Err(ConnectError::Failed("not connected within the connect timeout")),
            Ok(Err(e)) if e.kind() == std::io::ErrorKind::ConnectionRefused => {
                return Err(ConnectError::Failed("connection refused"));
            }
            Ok(Err(e)) => return Err(ConnectError::Other(e.to_string())),
            Ok(Ok(stream)) => stream,
        };
        let _ = stream.set_nodelay(true);
        if !self.address.secure {
            return start(TokioIo::new(stream)).await;
        }
        let left = limit.saturating_sub(started.elapsed());
        match timeout(left, crate::tls::handshake(tls, host, stream)).await {
            Err(_) => Err(ConnectError::Failed("no TLS handshake within the connect timeout")),
            Ok(Err(e)) => Err(ConnectError::Other(e.to_string())),
            Ok(Ok(stream)) => start(TokioIo::new(stream)).await,
        }
    }

    /// Lends `sender` to one exchange, with its slot: both come back when the lease is
    /// released or dropped. `reusable`: another exchange may use the connection afterwards.
    pub fn lease(self: &Arc<Self>, sender: SendRequest<RtBody>, permit: OwnedSemaphorePermit, reusable: bool) -> Lease {
        Lease {
            target: self.clone(),
            sender,
            reusable,
            _permit: permit,
        }
    }

    /// Back to the pool, or closed when the pool is full.
    pub fn release(self: &Arc<Self>, sender: SendRequest<RtBody>) {
        if sender.is_closed() {
            return;
        }
        // To the pool of the worker it was used on: the connection's own task runs there
        let worker = crate::workers::current();
        if let Ok(mut idle) = self.idle[worker].lock()
            && idle.connections.len() < MAX_IDLE_PER_TARGET
        {
            idle.connections.push_front((sender, Instant::now()));
            // One timer for the pool, not one for every request
            if !idle.watched
                && let Ok(handle) = tokio::runtime::Handle::try_current()
            {
                idle.watched = true;
                handle.spawn(close_expired(Arc::downgrade(self), worker, self.idle_ttl));
            }
        }
    }

    fn close_idle(&self) {
        for idle in &self.idle {
            if let Ok(mut idle) = idle.lock() {
                idle.connections.clear();
            }
        }
    }
}

/// Closes the connections of one worker's pool as they expire, until none is left. Requests take
/// the most recently used, so without this the others would stay open for as long as the upstream
/// lets them. Holds no target: one that a reload replaced goes at once, with its connections.
async fn close_expired(target: Weak<Target>, worker: usize, ttl: Duration) {
    let mut wait = ttl;
    loop {
        tokio::time::sleep(wait).await;
        let Some(target) = target.upgrade() else { return };
        let Ok(mut idle) = target.idle[worker].lock() else {
            return;
        };
        // The least recently used is last
        while let Some((_, since)) = idle.connections.back() {
            wait = ttl.saturating_sub(since.elapsed());
            if !wait.is_zero() {
                break;
            }
            idle.connections.pop_back();
        }
        if idle.connections.is_empty() {
            idle.watched = false;
            return;
        }
    }
}

/// hyper's HTTP/1.1 client on a connected (and, for `https`, TLS) stream, its connection driven
/// by a task of its own.
async fn start<T>(io: T) -> Result<Conn, ConnectError>
where
    T: hyper::rt::Read + hyper::rt::Write + Unpin + Send + 'static,
{
    let handshake = hyper::client::conn::http1::Builder::new()
        .max_headers(MAX_HEADER_COUNT)
        // The whole response head within MAX_HEAD_BYTES, as Java's upstream client holds it
        .max_buf_size(MAX_HEAD_BYTES)
        .handshake(io);
    let (sender, connection) = match handshake.await {
        Ok(parts) => parts,
        Err(e) => return Err(ConnectError::Other(e.to_string())),
    };
    tokio::spawn(async move {
        let _ = connection.with_upgrades().await;
    });
    Ok(Conn { sender, reused: false })
}

/// A route's targets, those up taking requests in turn.
pub struct Upstream {
    pub options: Options,
    all: Vec<Arc<Target>>,
    up: RwLock<Vec<Arc<Target>>>,
    next: AtomicUsize,
    /// Active health checks, when `health_check` names no `override`
    pub health: Option<crate::health::HealthSpec>,
    /// Whether `health_check` is configured, an `override` included: the state of the targets is then
    /// known, and shown
    pub shows_health: bool,
}

impl Upstream {
    pub fn new(options: Options, urls: &[String], start_up: bool) -> Result<Self, String> {
        let all = urls
            .iter()
            .map(|u| {
                Target::new(
                    u,
                    options.max_connections_per_target,
                    options.max_queue_per_target,
                    options.idle_ttl,
                )
                .map(Arc::new)
            })
            .collect::<Result<Vec<_>, _>>()?;
        let up = if start_up { all.clone() } else { Vec::new() };
        Ok(Self {
            options,
            all,
            up: RwLock::new(up),
            next: AtomicUsize::new(0),
            health: None,
            shows_health: false,
        })
    }

    pub fn targets(&self) -> &[Arc<Target>] {
        &self.all
    }

    /// Whether each target is up, by address; none without a `health_check`, since then nothing
    /// is known of it.
    pub fn target_states(&self) -> Vec<(&str, bool)> {
        if !self.shows_health {
            return Vec::new();
        }
        let up = self.up.read().map(|up| up.clone()).unwrap_or_default();
        let is_up = |target: &Arc<Target>| up.iter().any(|t| t.uri == target.uri);
        self.all.iter().map(|t| (t.uri.as_str(), is_up(t))).collect()
    }

    /// A warning while some targets are down, an error while all are.
    pub fn status(&self) -> Option<ComponentStatus> {
        let states: BTreeMap<&str, bool> = self.target_states().into_iter().collect();
        if states.is_empty() {
            return None;
        }
        let up = states.values().filter(|up| **up).count();
        let down = states.len() - up;
        let targets = if states.len() == 1 { "target" } else { "targets" };
        Some(ComponentStatus {
            health: match (up, down) {
                (_, 0) => Health::Ok,
                (0, _) => Health::Error,
                _ => Health::Warn,
            },
            detail: (down > 0).then(|| format!("{down} of {} {targets} down", states.len())),
            values: vec![("targets_up", up as u64), ("targets_down", down as u64)],
        })
    }

    pub fn has_available_targets(&self) -> bool {
        self.up.read().map(|up| !up.is_empty()).unwrap_or(false)
    }

    pub fn target_count(&self) -> usize {
        self.up.read().map(|up| up.len()).unwrap_or(0)
    }

    /// The next target up, round robin.
    pub fn pick(&self) -> Option<Arc<Target>> {
        let up = self.up.read().ok()?;
        if up.is_empty() {
            return None;
        }
        let i = self.next.fetch_add(1, Ordering::Relaxed) % up.len();
        Some(up[i].clone())
    }

    // What is logged is logged once the lock is let go: a standard error nobody reads would
    // otherwise hold up the requests to every other target

    pub fn on_target_up(&self, uri: &str) {
        let Some(target) = self.all.iter().find(|t| t.uri == uri) else {
            return;
        };
        match self.up.write() {
            Ok(mut up) if !up.iter().any(|t| t.uri == uri) => up.push(target.clone()),
            _ => return,
        }
        tracing::info!("{} is up: requests go to it again", target.uri);
    }

    pub fn on_target_down(&self, uri: &str) {
        let Ok(mut up) = self.up.write() else {
            return;
        };
        let (down, still_up): (Vec<Arc<Target>>, Vec<_>) = up.drain(..).partition(|t| t.uri == uri);
        *up = still_up;
        drop(up);
        for target in down {
            target.close_idle();
            tracing::warn!("{} is down: no request goes to it", target.uri);
        }
    }
}

/// An error with what caused it, which hyper's own message leaves out. Put into words only when
/// it is logged.
pub struct Reason<'a>(pub &'a (dyn std::error::Error + 'a));

impl std::fmt::Display for Reason<'_> {
    fn fmt(&self, to: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(to, "{}", self.0)?;
        let mut source = self.0.source();
        while let Some(cause) = source {
            write!(to, ": {cause}")?;
            source = cause.source();
        }
        Ok(())
    }
}

/// Whether an exchange failed because its connection was closed. One that the upstream closed just
/// before a request reached it answers with a reset, not with an end.
pub fn is_closed(error: &hyper::Error) -> bool {
    use std::io::ErrorKind;
    let reset = || {
        std::error::Error::source(error)
            .and_then(|cause| cause.downcast_ref::<std::io::Error>())
            .is_some_and(|e| {
                matches!(
                    e.kind(),
                    ErrorKind::ConnectionReset | ErrorKind::ConnectionAborted | ErrorKind::BrokenPipe
                )
            })
    };
    error.is_incomplete_message() || error.is_canceled() || error.is_closed() || reset()
}

/// Whether a method may be sent again after the first try reached the upstream.
pub fn is_idempotent(method: &str) -> bool {
    matches!(method, "GET" | "HEAD" | "OPTIONS" | "TRACE" | "PUT" | "DELETE")
}

fn is_field_value(value: &str) -> bool {
    value
        .chars()
        .all(|c| !((c < ' ' && c != '\t') || c == '\u{7f}' || (c as u32) > 0xff))
}

/// The port a client addressed: the `Host` port, else the scheme's (`Http1.portOf`).
pub fn port_of(host: Option<&str>, scheme: &str) -> u16 {
    let fallback = if scheme.eq_ignore_ascii_case("https") { 443 } else { 80 };
    let Some(host) = host else {
        return fallback;
    };
    let bracket = host.rfind(']').map_or(-1, |i| i as isize);
    let colon = host.rfind(':').map_or(-1, |i| i as isize);
    if colon <= bracket || colon as usize == host.len() - 1 {
        return fallback;
    }
    let mut port: u32 = 0;
    for c in host[colon as usize + 1..].chars() {
        if !c.is_ascii_digit() || port > 65_535 {
            return fallback;
        }
        port = port * 10 + (c as u32 - '0' as u32);
    }
    if (1..=65_535).contains(&port) {
        port as u16
    } else {
        fallback
    }
}

/// The host name a client addressed, without a port (`Http1.hostNameOf`).
pub fn host_name_of(host: Option<&str>) -> &str {
    match host {
        None | Some("") => "localhost",
        Some(host) => {
            let bracket = host.rfind(']').map_or(-1, |i| i as isize);
            match host.rfind(':') {
                Some(colon) if colon as isize > bracket => &host[..colon],
                _ => host,
            }
        }
    }
}

/// What the upstream request needs from the exchange.
pub struct Forward<'a> {
    pub method: &'a str,
    pub target: &'a str,
    pub headers: &'a Headers,
    pub forwarded_for: &'a HeaderValue,
    pub forwarded_proto: &'static str,
}

/// The headers r7 sends upstream (`Http1.requestHead`): the client's, less what r7 writes
/// itself, then `Host`, the forwarding headers and the body's framing; `None` when the request
/// cannot be written as HTTP/1.1, which the client hears as 400.
pub fn request_headers(target: &Target, preserve_host: bool, f: &Forward<'_>) -> Option<Headers> {
    use crate::headers::{
        CONTENT_LENGTH, HOST, TRANSFER_ENCODING, X_FORWARDED_FOR, X_FORWARDED_HOST, X_FORWARDED_PORT,
        X_FORWARDED_PROTO, X_FORWARDED_SERVER,
    };
    if !is_field_value(f.target) || f.target.contains(' ') {
        return None;
    }
    // The client's fields and at most six of r7's own
    let mut out = Headers::with_capacity(f.headers.len() + 6);
    let original_host = f.headers.first("Host");
    let preserve = preserve_host && original_host.is_some();
    if preserve && original_host.is_some_and(|h| !is_field_value(h) || h.is_empty()) {
        return None;
    }
    match (preserve, &target.host_value) {
        (false, Some(value)) => out.add_fixed(&HOST, value.clone()),
        (false, None) => out.add_fixed_text(&HOST, target.address.host_header.clone()),
        (true, _) => out.add_fixed_text(&HOST, original_host.unwrap_or_default().to_owned()),
    }
    out.extend_from(f.headers, |name| {
        ![
            "Host",
            "Expect",
            "X-Forwarded-For",
            "Content-Length",
            "Transfer-Encoding",
        ]
        .iter()
        .any(|n| name.eq_ignore_ascii_case(n))
    });
    // A trusted proxy's chain, then this hop; most often this hop alone
    let mut chain = String::new();
    for value in f.headers.all("X-Forwarded-For") {
        chain.push_str(value);
        chain.push_str(", ");
    }
    if chain.is_empty() {
        out.add_fixed(&X_FORWARDED_FOR, f.forwarded_for.clone());
    } else {
        chain.push_str(f.forwarded_for.to_str().unwrap_or_default());
        out.add_fixed_text(&X_FORWARDED_FOR, chain);
    }
    if !f.headers.contains("X-Forwarded-Host")
        && let Some(host) = original_host
    {
        match f.headers.first_value("Host") {
            Some(value) => out.add_fixed(&X_FORWARDED_HOST, value),
            None => out.add_fixed_text(&X_FORWARDED_HOST, host.to_owned()),
        }
    }
    let proto = f.headers.first("X-Forwarded-Proto");
    if proto.is_none() {
        out.add_fixed(&X_FORWARDED_PROTO, HeaderValue::from_static(f.forwarded_proto));
    }
    if !f.headers.contains("X-Forwarded-Server") {
        out.add_fixed_text(&X_FORWARDED_SERVER, host_name_of(original_host).to_owned());
    }
    if !f.headers.contains("X-Forwarded-Port") {
        let port = port_of(original_host, proto.unwrap_or(f.forwarded_proto));
        out.add_fixed(&X_FORWARDED_PORT, HeaderValue::from(port));
    }
    if f.headers.contains("Transfer-Encoding") {
        out.add_fixed(&TRANSFER_ENCODING, HeaderValue::from_static("chunked"));
    } else if f.headers.contains("Content-Length") {
        let length = request_content_length(f.headers).ok()?;
        out.add_fixed(&CONTENT_LENGTH, HeaderValue::from(length));
    }
    Some(out)
}

/// The request's length across its `Content-Length` values (`Http1.requestContentLength`).
pub fn request_content_length(headers: &Headers) -> Result<i64, String> {
    let mut length = -1;
    for value in headers.all("Content-Length") {
        length = merge_content_length(length, value)?;
    }
    Ok(length)
}

/// A `Content-Length` value merged with what came before: comma lists allowed, every member
/// the same, at most 18 digits (`Http1.mergeContentLength`).
pub fn merge_content_length(previous: i64, value: &str) -> Result<i64, String> {
    let mut merged = previous;
    for member in value.split(',') {
        let digits = member.trim();
        if digits.is_empty() || digits.len() > 18 || !digits.bytes().all(|b| b.is_ascii_digit()) {
            return Err("Upstream sent an invalid Content-Length".to_owned());
        }
        let length: i64 = digits
            .parse()
            .map_err(|_| "Upstream sent an invalid Content-Length".to_owned())?;
        if merged != -1 && merged != length {
            return Err("Upstream sent conflicting Content-Length values".to_owned());
        }
        merged = length;
    }
    Ok(merged)
}

pub(crate) fn is_hop_by_hop(name: &str) -> bool {
    [
        "Connection",
        "Keep-Alive",
        "Proxy-Connection",
        "TE",
        "Trailer",
        "Upgrade",
        "Transfer-Encoding",
        "Content-Length",
    ]
    .iter()
    .any(|n| name.eq_ignore_ascii_case(n))
}

/// A response head as r7 relays it.
#[derive(Debug, Clone, Default)]
pub struct ResponseHead {
    pub status: u16,
    /// The headers relayed to the client, in order.
    pub relayed: Headers,
    /// The length the upstream declared, when it framed its body by one.
    pub content_length: Option<u64>,
    /// The protocols a `101` switches to.
    pub upgrade: Vec<String>,
}

/// The upstream's head as r7 relays it (`Http1.readResponseHead`): hop-by-hop headers and the
/// ones its `Connection` names dropped; `Err` for a head r7 refuses.
pub fn response_head(status: u16, headers: http::HeaderMap) -> Result<ResponseHead, String> {
    let mut head = ResponseHead {
        status,
        relayed: Headers::with_capacity(headers.len()),
        content_length: None,
        upgrade: Vec::new(),
    };
    let mut tokens: Vec<String> = Vec::new();
    let mut length: i64 = -1;
    let mut chunked = false;
    // Taken whole: the names and values relayed move on, none copied
    let mut fields = headers.into_iter().peekable();
    let mut current: Option<http::HeaderName> = None;
    while let Some((name, wire_value)) = fields.next() {
        if name.is_some() {
            current = name;
        }
        // A name's last value takes it over; one with more values to come gets a copy
        let more = fields.peek().is_some_and(|(next, _)| next.is_none());
        let Some(wire_name) = (if more { current.clone() } else { current.take() }) else {
            continue;
        };
        if wire_value
            .as_bytes()
            .iter()
            .any(|&b| (b < b' ' && b != b'\t') || b == 0x7f)
        {
            return Err(format!("Upstream sent a control character in header {wire_name}"));
        }
        let name = wire_name.as_str();
        // Text only for the fields read here; the rest go on as they came
        let value: std::borrow::Cow<'_, str> = if ["content-length", "transfer-encoding", "connection"].contains(&name)
        {
            match std::str::from_utf8(wire_value.as_bytes()) {
                // ASCII reads the same as ISO-8859-1: no copy needed
                Ok(text) if text.is_ascii() => text.into(),
                _ => latin1(wire_value.as_bytes()).into(),
            }
        } else {
            "".into()
        };
        if name.eq_ignore_ascii_case("Content-Length") {
            length = merge_content_length(length, &value)?;
        } else if name.eq_ignore_ascii_case("Transfer-Encoding") {
            // Http1: one coding, chunked, and nothing else; a coding r7 would strip without
            // undoing it (gzip) must not reach the client as plain bytes
            if chunked || !value.trim_matches([' ', '\t']).eq_ignore_ascii_case("chunked") {
                return Err(format!("Upstream sent an unsupported transfer coding: {value}"));
            }
            chunked = true;
        } else if name.eq_ignore_ascii_case("Connection") {
            tokens.extend(value.split(',').map(|t| t.trim_matches([' ', '\t']).to_owned()));
        } else if status == 101 && name.eq_ignore_ascii_case("Upgrade") {
            // Several lines are one list, and its empty members count for nothing
            let to = latin1(wire_value.as_bytes());
            let members = to.split(',').map(|t| t.trim_matches([' ', '\t']));
            head.upgrade
                .extend(members.filter(|t| !t.is_empty()).map(str::to_owned));
        }
        if !is_hop_by_hop(name) {
            head.relayed.add_wire(wire_name, wire_value);
        }
    }
    for token in tokens.iter().filter(|t| !t.is_empty()) {
        head.relayed.remove(token);
    }
    if !chunked && length >= 0 {
        head.content_length = Some(length as u64);
    }
    Ok(head)
}

/// Header bytes as text, one character per byte (ISO-8859-1), as Java reads them.
pub fn latin1(bytes: &[u8]) -> String {
    // Header text is almost always ASCII, which is the same in both: one copy, no per-byte work
    if bytes.is_ascii() {
        return String::from_utf8(bytes.to_vec()).unwrap_or_default();
    }
    bytes.iter().map(|&b| b as char).collect()
}

/// Text written back as the bytes it was read from; `None` for a character past U+00FF.
pub fn latin1_bytes(text: &str) -> Option<Vec<u8>> {
    if text.is_ascii() {
        return Some(text.as_bytes().to_vec());
    }
    text.chars().map(|c| u8::try_from(u32::from(c)).ok()).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn latin1_round_trips_ascii_and_the_rest() {
        assert_eq!(latin1(b"plain"), "plain");
        assert_eq!(latin1(b"caf\xe9"), "caf\u{e9}");
        assert_eq!(latin1_bytes("caf\u{e9}"), Some(b"caf\xe9".to_vec()));
        assert_eq!(latin1_bytes("plain"), Some(b"plain".to_vec()));
        assert_eq!(latin1_bytes("\u{20ac}"), None);
    }

    #[test]
    fn target_addresses() {
        let a = TargetAddress::of("http://127.0.0.1:8080/base/").unwrap();
        assert_eq!(
            (a.port, a.base_path.as_str(), a.host_header.as_str()),
            (8080, "/base", "127.0.0.1:8080")
        );
        let b = TargetAddress::of("https://api.example.com/").unwrap();
        assert_eq!(
            (b.port, b.secure, b.base_path.as_str(), b.host_header.as_str()),
            (443, true, "", "api.example.com")
        );
    }

    #[test]
    fn ports_and_host_names_as_java_reads_them() {
        assert_eq!(port_of(Some("api.example.com"), "http"), 80);
        assert_eq!(port_of(Some("api.example.com:8443"), "http"), 8443);
        assert_eq!(port_of(Some("[::1]"), "https"), 443);
        assert_eq!(port_of(Some("a:99999"), "http"), 80);
        assert_eq!(host_name_of(Some("[::1]:80")), "[::1]");
        assert_eq!(host_name_of(None), "localhost");
    }

    #[test]
    fn content_lengths_merge() {
        assert_eq!(merge_content_length(-1, "5, 5"), Ok(5));
        assert!(merge_content_length(2, "3").is_err());
        assert!(merge_content_length(-1, "+5").is_err());
        assert!(merge_content_length(-1, "1234567890123456789").is_err());
    }
}
