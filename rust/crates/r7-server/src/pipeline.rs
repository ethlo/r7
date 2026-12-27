//! One request through the gateway: the limits, the guards, routing, the filters and the relay to
//! the upstream, in the order and with the answers of Java's `BlockingGateway`,
//! `GatewayPipeline`, `BlockingServerExchange` and `UpstreamRelay`.

use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Instant;

use tokio::io::AsyncWriteExt;
use tokio::net::tcp::{OwnedReadHalf, OwnedWriteHalf};

use crate::filters::{RtFilter, TEXT_PLAIN_UTF8};
use crate::headers::Headers;
use crate::io::{Body, BodyError, Framing, Input};
use crate::matching::RequestView;
use crate::paths;
use crate::remote::{self, RemoteInfo};
use crate::response::{self, Answering, Mode, Stream};
use crate::runtime::{Route, Runtime};
use crate::sanitize::sanitize;
use crate::upstream::{self, Conn, ConnectError, Failure, Forward, ResponseHead, Target, Upstream};

const NOSNIFF: &str = "nosniff";
const X_CONTENT_TYPE_OPTIONS: &str = "X-Content-Type-Options";

/// `ErrorMessages`.
const TRACE_NOT_SUPPORTED: &str = "Not Implemented: TRACE is not supported";
const NO_UPSTREAM_AVAILABLE: &str = "Service Unavailable: no upstream server is available";
const NO_ROUTE: &str = "No route found for request";
const AMBIGUOUS_PATH: &str = "Bad Request: ambiguous request path";
const UNSUPPORTED_TRANSFER_ENCODING: &str = "Bad Request: Transfer-Encoding must be exactly 'chunked'";

/// The client's side of the connection.
pub struct Client {
    pub input: Input<OwnedReadHalf>,
    pub out: OwnedWriteHalf,
    pub peer: Option<SocketAddr>,
}

/// A filter's answer in place of the upstream's (`ShortCircuitGatewayResponse`).
struct ShortCircuit {
    status: u16,
    content_type: Option<String>,
    body: Vec<u8>,
}

/// A switch to another protocol, run once the exchange is over.
pub struct Tunnel {
    pub upstream: Conn,
}

/// One request and its response.
pub struct Exchange {
    pub mode: Mode,
    method: String,
    raw_path: String,
    decoded_path: String,
    raw_query: String,
    /// The live headers: the client's, then what sanitising and filters make of them.
    headers: Headers,
    /// The client's headers as they arrived (`clientRequest()`).
    client_headers: Headers,
    header_bytes: u64,
    header_count: usize,
    pub body: Body,
    expect_continue: bool,
    keep_alive: bool,
    remote: Option<RemoteInfo>,
    status: u16,
    response: Headers,
    close_after: bool,
    head_written: bool,
    pub aborted: bool,
    pub keep_open: bool,
    body_limit: u64,
    body_bytes: u64,
    short: Option<ShortCircuit>,
    response_route: Option<Arc<Route>>,
    committed: bool,
    upstream_uri: Option<String>,
    pub tunnel: Option<Tunnel>,
}

/// The request as the server read it.
pub struct Incoming {
    pub mode: Mode,
    pub method: String,
    pub raw_path: String,
    pub query: String,
    pub headers: Headers,
    pub body: Body,
    pub expect_continue: bool,
}

/// Java's `String.length()` of text read as ISO-8859-1 or US-ASCII: one unit per character.
fn units(s: &str) -> u64 {
    if s.is_ascii() {
        s.len() as u64
    } else {
        s.chars().count() as u64
    }
}

/// `Long.parseLong(value.trim())`.
fn java_parse_long(value: &str) -> Option<i64> {
    let t = value.trim_matches(|c: char| c <= ' ');
    let digits = t.strip_prefix(['+', '-']).unwrap_or(t);
    if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    t.parse().ok()
}

/// `PathEncoder.encode`: unreserved characters and `!$&'()*+,;=:@/` as they are, the rest as
/// UTF-8 `%XX`.
fn encode_path(path: &str) -> String {
    let mut out = String::with_capacity(path.len());
    for c in path.chars() {
        if c.is_ascii_alphanumeric() || "-._~!$&'()*+,;=:@/".contains(c) {
            out.push(c);
        } else {
            let mut buf = [0u8; 4];
            for b in c.encode_utf8(&mut buf).bytes() {
                out.push_str(&format!("%{b:02X}"));
            }
        }
    }
    out
}

enum Relayed {
    Done,
    ConnectFailed,
    Failed(u16, &'static str),
}

/// Where the client's body went wrong while it was copied upstream.
enum Copy {
    TooLarge,
    Bad,
    Upstream(Failure),
}

impl From<Failure> for Copy {
    fn from(f: Failure) -> Self {
        Copy::Upstream(f)
    }
}

impl Exchange {
    pub fn new(incoming: Incoming, keep_alive: bool) -> Self {
        let raw_path = paths::origin_form(&incoming.raw_path).to_owned();
        let decoded_path = paths::decode(&raw_path);
        let mut size = units(&incoming.method) + 1 + units(&incoming.raw_path) + 1 + 8 + 2;
        if !incoming.query.is_empty() {
            size += 1 + units(&incoming.query);
        }
        let mut count = 0;
        for (name, value) in incoming.headers.iter() {
            size += units(name) + 2 + units(value) + 2;
            count += 1;
        }
        Self {
            mode: incoming.mode,
            method: incoming.method,
            raw_path,
            decoded_path,
            raw_query: incoming.query,
            client_headers: Headers::new(),
            headers: incoming.headers,
            header_bytes: size + 2,
            header_count: count,
            body: incoming.body,
            expect_continue: incoming.expect_continue,
            keep_alive,
            remote: None,
            status: 200,
            response: Headers::new(),
            close_after: false,
            head_written: false,
            aborted: false,
            keep_open: false,
            body_limit: u64::MAX,
            body_bytes: 0,
            short: None,
            response_route: None,
            committed: false,
            upstream_uri: None,
            tunnel: None,
        }
    }

    fn answering(&self) -> Answering {
        Answering {
            mode: self.mode,
            keep_alive: self.keep_alive,
            head_request: self.method == "HEAD",
            expect_unconsumed: self.expect_continue
                && !self.body.continue_sent
                && self.body.has_entity()
                && !self.body.consumed(),
        }
    }

    /// The headers the server writes: its own `Connection: close`, then r7's.
    fn wire_headers(&self) -> Headers {
        if !self.close_after || self.mode == Mode::Upgrade {
            return self.response.clone();
        }
        let mut headers = Headers::new();
        headers.add("Connection", "close");
        for (name, value) in self.response.iter() {
            headers.add(name, value);
        }
        headers
    }

    /// `BlockingServerExchange.commit`: the response filters run once, in reverse.
    fn commit(&mut self) {
        let Some(route) = self.response_route.clone() else {
            return;
        };
        if self.committed {
            return;
        }
        self.committed = true;
        for filter in route.response.iter().rev() {
            match filter.as_ref() {
                RtFilter::AddResponseHeader { name, value } => self.response.add(name.as_str(), value.as_str()),
                RtFilter::SetResponseHeader { name, value } => self.response.set(name, value.as_str()),
                RtFilter::RemoveResponseHeader { name } => self.response.remove(name),
                _ => {}
            }
        }
        if self.short.is_some() && !self.response.contains(X_CONTENT_TYPE_OPTIONS) {
            self.response.set(X_CONTENT_TYPE_OPTIONS, NOSNIFF);
        }
    }

    /// `sendBody`: commit, then the whole response.
    async fn send_body(&mut self, client: &mut Client, body: &[u8]) {
        self.commit();
        self.head_written = true;
        let headers = self.wire_headers();
        match response::send(&mut client.out, self.answering(), self.status, &headers, body).await {
            Ok(keep_open) => self.keep_open = keep_open,
            Err(_) => {
                self.aborted = true;
                self.keep_open = false;
            }
        }
    }

    /// `sendNoBody` after a commit.
    async fn send_no_body(&mut self, client: &mut Client) -> std::io::Result<()> {
        self.commit();
        self.head_written = true;
        let headers = self.wire_headers();
        if self.mode == Mode::Upgrade {
            let head = response::upgrade_head(self.status, &headers, true, None);
            self.keep_open = false;
            client.out.write_all(&head).await?;
            return client.out.flush().await;
        }
        self.keep_open = response::send(&mut client.out, self.answering(), self.status, &headers, &[]).await?;
        Ok(())
    }

    fn set_text_plain(&mut self) {
        self.response.set("Content-Type", TEXT_PLAIN_UTF8);
        self.response.set(X_CONTENT_TYPE_OPTIONS, NOSNIFF);
    }

    /// `sendOwnResponse`.
    async fn send_own(&mut self, client: &mut Client, status: u16, body: &str) {
        self.status = status;
        self.set_text_plain();
        self.send_body(client, body.as_bytes()).await;
    }

    /// `respondError`: nothing once the head is out.
    async fn respond_error(&mut self, client: &mut Client, status: u16, message: &str) {
        if self.head_written {
            return;
        }
        self.send_own(client, status, message).await;
    }

    /// `refuse`: the connection closes after the answer.
    async fn refuse(&mut self, client: &mut Client, status: u16, message: &str) {
        self.close_after = true;
        self.respond_error(client, status, message).await;
    }

    fn view(&self) -> RequestView<'_> {
        RequestView {
            method: &self.method,
            path: &self.decoded_path,
            headers: &self.headers,
        }
    }

    /// The target sent upstream: the path as changed by filters, or as received, and the query.
    fn forward_target(&self) -> String {
        let uri = self.upstream_uri.as_deref().unwrap_or(&self.raw_path);
        if self.raw_query.is_empty() {
            uri.to_owned()
        } else {
            format!("{uri}?{}", self.raw_query)
        }
    }
}

/// `BlockingGateway.handle`.
pub async fn handle(rt: &Runtime, ex: &mut Exchange, client: &mut Client) {
    if within_limits(rt, ex, client).await {
        pipeline(rt, ex, client).await;
    }
}

async fn within_limits(rt: &Runtime, ex: &mut Exchange, client: &mut Client) -> bool {
    let settings = &rt.settings;
    if ex.header_bytes > settings.max_head_bytes || ex.header_count > settings.max_header_count {
        ex.refuse(client, 431, "Request Header Fields Too Large").await;
        return false;
    }
    if let Some(length) = ex.headers.first("Content-Length").and_then(java_parse_long)
        && length > 0
        && length as u64 > settings.max_entity
    {
        ex.refuse(client, 413, "Request Entity Too Large").await;
        return false;
    }
    ex.body_limit = ex.body_limit.min(settings.max_entity);
    true
}

fn transfer_encoding_acceptable(headers: &Headers) -> bool {
    let mut values = headers.all("Transfer-Encoding");
    match values.next() {
        None => true,
        Some(first) => values.next().is_none() && first.trim().eq_ignore_ascii_case("chunked"),
    }
}

/// `GatewayPipeline.handle`.
async fn pipeline(rt: &Runtime, ex: &mut Exchange, client: &mut Client) {
    if !transfer_encoding_acceptable(&ex.headers) {
        ex.close_after = true;
        ex.send_own(client, 400, UNSUPPORTED_TRANSFER_ENCODING).await;
        return;
    }
    if ex.method.eq_ignore_ascii_case("TRACE") {
        ex.send_own(client, 501, TRACE_NOT_SUPPORTED).await;
        return;
    }
    if paths::check(&ex.decoded_path).is_some() {
        ex.send_own(client, 400, AMBIGUOUS_PATH).await;
        return;
    }
    ex.remote = Some(rt.settings.resolver.resolve(client.peer.map(|p| p.ip()), &ex.headers));
    let Some(route) = rt.routes.find(&ex.view()) else {
        ex.send_own(client, 404, NO_ROUTE).await;
        return;
    };
    // open
    ex.client_headers = ex.headers.clone();
    let trusted = ex.remote.as_ref().is_some_and(|r| r.trusted_peer);
    sanitize(&mut ex.headers, trusted);
    let mut route = route;
    let mut start = 0;
    loop {
        if request_filters(ex, &route, start) {
            short_circuit(ex, client, &route).await;
            return;
        }
        match continue_upstream(rt, ex, client, &route).await {
            Next::Done => return,
            Next::Fallback(fallback) => {
                start = fallback.started_client_request;
                route = fallback;
            }
        }
    }
}

/// The client request filters from `start`; `true` when one answered.
fn request_filters(ex: &mut Exchange, route: &Route, start: usize) -> bool {
    for filter in route.client_request.iter().skip(start) {
        match filter.as_ref() {
            RtFilter::RequestSizeLimit { max } => {
                ex.body_limit = ex.body_limit.min(*max);
                if let Some(value) = ex.client_headers.first("Content-Length") {
                    match java_parse_long(value) {
                        Some(length) if length >= 0 => {
                            if length as u64 > *max {
                                ex.short = Some(ShortCircuit {
                                    status: 413,
                                    content_type: Some(TEXT_PLAIN_UTF8.to_owned()),
                                    body: b"Payload Too Large".to_vec(),
                                });
                            }
                        }
                        _ => {
                            ex.short = Some(ShortCircuit {
                                status: 400,
                                content_type: Some(TEXT_PLAIN_UTF8.to_owned()),
                                body: b"Bad Request: Malformed Content-Length".to_vec(),
                            });
                        }
                    }
                }
            }
            RtFilter::ReturnResponse {
                status,
                content_type,
                body,
            } => {
                ex.short = Some(ShortCircuit {
                    status: *status,
                    content_type: Some(content_type.clone()),
                    body: body.clone(),
                });
            }
            _ => {}
        }
        if ex.short.is_some() {
            return true;
        }
    }
    false
}

/// `GatewayPipeline.shortCircuit`.
async fn short_circuit(ex: &mut Exchange, client: &mut Client, route: &Arc<Route>) {
    let Some(short) = ex.short.as_ref() else {
        return;
    };
    ex.status = short.status;
    if let Some(content_type) = short.content_type.clone() {
        ex.response.set("Content-Type", content_type);
    }
    let body = short.body.clone();
    ex.response_route = Some(route.clone());
    ex.send_body(client, &body).await;
}

enum Next {
    Done,
    Fallback(Arc<Route>),
}

async fn continue_upstream(rt: &Runtime, ex: &mut Exchange, client: &mut Client, route: &Arc<Route>) -> Next {
    if let Some(upstream) = &route.upstream
        && !upstream.has_available_targets()
    {
        if let Some(fallback) = rt.routes.fallback_of_route(route) {
            return Next::Fallback(fallback);
        }
        ex.response_route = Some(route.clone());
        ex.send_own(client, 503, NO_UPSTREAM_AVAILABLE).await;
        return Next::Done;
    }
    for filter in &route.upstream_request {
        match filter.as_ref() {
            RtFilter::StripPathPrefix { parts } => {
                let path = ex.decoded_path.as_str();
                let mut pos: Option<usize> = Some(0);
                for _ in 0..*parts {
                    pos = pos.and_then(|p| path.get(p + 1..).and_then(|rest| rest.find('/')).map(|i| p + 1 + i));
                    if pos.is_none() {
                        break;
                    }
                }
                let new_path = match pos {
                    None => "/",
                    Some(p) if p >= path.len() => "/",
                    Some(p) => &path[p..],
                };
                ex.upstream_uri = Some(encode_path(new_path));
            }
            RtFilter::AddRequestHeader { name, value } => ex.headers.add(name.as_str(), value.as_str()),
            RtFilter::SetRequestHeader { name, value } => ex.headers.set(name, value.as_str()),
            RtFilter::RemoveRequestHeader { name } => ex.headers.remove(name),
            _ => {}
        }
    }
    if let Some(uri) = &ex.upstream_uri {
        let path = uri.split('?').next().unwrap_or_default();
        if paths::check(&paths::decode(path)).is_some() {
            ex.short = Some(ShortCircuit {
                status: 400,
                content_type: Some(TEXT_PLAIN_UTF8.to_owned()),
                body: AMBIGUOUS_PATH.as_bytes().to_vec(),
            });
            short_circuit(ex, client, route).await;
            return Next::Done;
        }
    }
    ex.response_route = Some(route.clone());
    match &route.upstream {
        // `IllegalStateException`, which the error handler only logs: Helidon answers for r7
        None => {
            ex.status = 500;
            ex.send_body(client, &[]).await;
        }
        Some(upstream) => {
            if let Err((status, message)) = relay(ex, client, upstream).await {
                ex.respond_error(client, status, message).await;
            }
        }
    }
    Next::Done
}

/// `UpstreamRelay.relay`.
async fn relay(ex: &mut Exchange, client: &mut Client, upstream: &Upstream) -> Result<(), (u16, &'static str)> {
    let Some(mut target) = upstream.pick() else {
        return Err((503, "No upstream available"));
    };
    let options = &upstream.options;
    let deadline = Instant::now() + options.max_request_time;
    let declared = if ex.headers.contains("Content-Length") {
        upstream::request_content_length(&ex.headers).map_err(|_| (400, "Bad request"))?
    } else {
        -1
    };
    let framing = if ex.headers.contains("Transfer-Encoding") {
        Framing::Chunked
    } else if ex.headers.contains("Content-Length") {
        Framing::Length(declared.max(0) as u64)
    } else {
        Framing::None
    };
    let mut tries_left = upstream.target_count().max(1);
    loop {
        match exchange_with(ex, client, upstream, &target, framing, declared, deadline).await {
            Relayed::Done => return Ok(()),
            Relayed::Failed(status, message) => return Err((status, message)),
            Relayed::ConnectFailed => {
                if deadline.saturating_duration_since(Instant::now()) < std::time::Duration::from_millis(1) {
                    return Err((504, "Upstream timed out"));
                }
                tries_left -= 1;
                let next = if tries_left > 0 { upstream.pick() } else { None };
                match next {
                    Some(next) => target = next,
                    None => return Err((503, "Upstream connection failed")),
                }
            }
        }
    }
}

fn failure_status(failure: &Failure, expired: bool) -> (u16, &'static str) {
    match failure {
        Failure::Timeout | Failure::Expired => (504, "Upstream timed out"),
        _ if expired => (504, "Upstream timed out"),
        _ => (502, "Upstream failed"),
    }
}

fn copy_status(copy: &Copy, deadline: Instant) -> (u16, &'static str) {
    match copy {
        Copy::TooLarge => (413, "Request body too large"),
        Copy::Bad => (400, "Bad request"),
        Copy::Upstream(f) => failure_status(f, Instant::now() >= deadline),
    }
}

async fn exchange_with(
    ex: &mut Exchange,
    client: &mut Client,
    upstream: &Upstream,
    target: &Arc<Target>,
    framing: Framing,
    declared: i64,
    deadline: Instant,
) -> Relayed {
    let options = &upstream.options;
    let forwarded_for = match (&ex.remote, client.peer) {
        (Some(r), Some(peer)) if r.address.is_some() => remote::format(peer.ip()),
        _ => "unknown".to_owned(),
    };
    let forward_target = ex.forward_target();
    let Some(head) = upstream::request_head(
        target,
        options.preserve_host,
        &Forward {
            method: &ex.method,
            target: &forward_target,
            headers: &ex.headers,
            forwarded_for: &forwarded_for,
            forwarded_proto: "http",
        },
    ) else {
        return Relayed::Failed(400, "Bad request");
    };
    let Ok(_permit) = target.acquire_slot(deadline).await else {
        return Relayed::Failed(503, "Upstream busy");
    };
    let mut conn = match target.acquire(options, deadline).await {
        Ok(conn) => conn,
        Err(ConnectError::Failed) => return Relayed::ConnectFailed,
        Err(ConnectError::Other(_)) => return Relayed::Failed(502, "Upstream failed"),
    };
    let mut flushed = false;
    let response = match exchange_head(
        ex,
        client,
        &mut conn,
        &head,
        framing,
        declared,
        options,
        deadline,
        &mut flushed,
    )
    .await
    {
        Ok(response) => response,
        Err(Copy::Upstream(failure))
            if conn.reused
                && framing == Framing::None
                && !matches!(failure, Failure::Protocol(_) | Failure::Expired)
                && (!flushed || upstream::is_idempotent(&ex.method)) =>
        {
            conn = match target.connect(options, deadline).await {
                Ok(conn) => conn,
                Err(_) if Instant::now() >= deadline => return Relayed::Failed(504, "Upstream timed out"),
                Err(_) => return Relayed::Failed(502, "Upstream failed"),
            };
            flushed = false;
            match exchange_head(
                ex,
                client,
                &mut conn,
                &head,
                framing,
                declared,
                options,
                deadline,
                &mut flushed,
            )
            .await
            {
                Ok(response) => response,
                Err(copy) => {
                    let (status, message) = copy_status(&copy, deadline);
                    return Relayed::Failed(status, message);
                }
            }
        }
        Err(copy) => {
            let (status, message) = copy_status(&copy, deadline);
            return Relayed::Failed(status, message);
        }
    };
    if response.status == 101 {
        return switch_protocols(ex, client, conn, &response).await;
    }
    match relay_response(ex, client, &mut conn, &response, options.read_timeout).await {
        Ok(true) => target.release(conn),
        Ok(false) => {}
        Err(failure) => {
            let (status, message) = failure_status(&failure, false);
            return Relayed::Failed(status, message);
        }
    }
    Relayed::Done
}

#[allow(clippy::too_many_arguments)]
async fn exchange_head(
    ex: &mut Exchange,
    client: &mut Client,
    conn: &mut Conn,
    head: &[u8],
    framing: Framing,
    declared: i64,
    options: &upstream::Options,
    deadline: Instant,
    flushed: &mut bool,
) -> Result<ResponseHead, Copy> {
    let sent = send_request(ex, client, conn, head, framing, declared, deadline).await;
    match sent {
        Ok(()) => *flushed = true,
        Err(Copy::Upstream(failure)) if framing != Framing::None && !matches!(failure, Failure::Expired) => {
            // An upstream that answered early, before taking the whole body
            return match upstream::read_response_head(&mut conn.input, options.read_timeout, Some(deadline)).await {
                Ok(Some(mut early)) => {
                    early.close = true;
                    Ok(early)
                }
                _ => Err(Copy::Upstream(failure)),
            };
        }
        Err(e) => return Err(e),
    }
    match upstream::read_response_head(&mut conn.input, options.read_timeout, Some(deadline)).await? {
        Some(response) => Ok(response),
        None => Err(Copy::Upstream(Failure::Io(
            "Upstream closed the connection before responding".to_owned(),
        ))),
    }
}

async fn send_request(
    ex: &mut Exchange,
    client: &mut Client,
    conn: &mut Conn,
    head: &[u8],
    framing: Framing,
    declared: i64,
    deadline: Instant,
) -> Result<(), Copy> {
    upstream::write_all(&mut conn.out, head, Some(deadline)).await?;
    if framing != Framing::None {
        let mut buffer = vec![0u8; 8192];
        let mut copied: i64 = 0;
        loop {
            let read = tokio::time::timeout_at(
                deadline.into(),
                ex.body.read(&mut client.input, &mut client.out, &mut buffer),
            )
            .await;
            let n = match read {
                Err(_) => return Err(Copy::Upstream(Failure::Expired)),
                Ok(Err(BodyError::TooLarge)) => return Err(Copy::TooLarge),
                Ok(Err(BodyError::Bad)) => return Err(Copy::Bad),
                Ok(Ok(0)) => break,
                Ok(Ok(n)) => n,
            };
            copied += n as i64;
            if matches!(framing, Framing::Length(_)) && copied > declared {
                return Err(Copy::Bad);
            }
            ex.body_bytes += n as u64;
            if ex.body_bytes > ex.body_limit {
                return Err(Copy::TooLarge);
            }
            if framing == Framing::Chunked {
                let size = format!("{n:x}\r\n");
                upstream::write_all(&mut conn.out, size.as_bytes(), Some(deadline)).await?;
                upstream::write_all(&mut conn.out, &buffer[..n], Some(deadline)).await?;
                upstream::write_all(&mut conn.out, b"\r\n", Some(deadline)).await?;
            } else {
                upstream::write_all(&mut conn.out, &buffer[..n], Some(deadline)).await?;
            }
        }
        if matches!(framing, Framing::Length(_)) && copied != declared {
            return Err(Copy::Bad);
        }
        if framing == Framing::Chunked {
            upstream::write_all(&mut conn.out, b"0\r\n\r\n", Some(deadline)).await?;
        }
    }
    upstream::flush(&mut conn.out, Some(deadline)).await?;
    Ok(())
}

/// Where relaying a response body failed.
enum BodyFailure {
    Upstream(Failure),
    Client,
}

/// `UpstreamRelay.relayResponse`; whether the connection may go back to the pool.
async fn relay_response(
    ex: &mut Exchange,
    client: &mut Client,
    conn: &mut Conn,
    head: &ResponseHead,
    read_timeout: std::time::Duration,
) -> Result<bool, Failure> {
    ex.status = head.status;
    for (name, value) in &head.relayed {
        ex.response.add(name.as_str(), value.as_str());
    }
    let no_body = ex.method.eq_ignore_ascii_case("HEAD") || head.status == 204 || head.status == 304;
    if no_body {
        if ex.send_no_body(client).await.is_err() {
            ex.aborted = true;
            return Err(Failure::Io("client write failed".to_owned()));
        }
        return Ok(!head.close);
    }
    if !head.chunked && head.content_length >= 0 {
        ex.response.set("Content-Length", head.content_length.to_string());
    }
    ex.commit();
    ex.head_written = true;
    let headers = ex.wire_headers();
    let mut stream = Stream::new(ex.answering(), ex.status, &headers);
    let copied = if head.chunked {
        relay_chunked(&mut stream, client, conn, read_timeout).await
    } else if head.content_length >= 0 {
        relay_exactly(&mut stream, client, conn, head.content_length as u64, read_timeout).await
    } else {
        relay_exactly(&mut stream, client, conn, u64::MAX, read_timeout).await
    };
    if let Err(e) = copied {
        stream.abort(&mut client.out).await;
        ex.aborted = true;
        ex.keep_open = false;
        return Err(match e {
            BodyFailure::Upstream(f) => f,
            BodyFailure::Client => Failure::Io("client write failed".to_owned()),
        });
    }
    if stream.finish(&mut client.out).await.is_err() {
        ex.aborted = true;
        ex.keep_open = false;
        return Err(Failure::Io("client write failed".to_owned()));
    }
    ex.keep_open = stream.keep_open;
    Ok(!head.close && (head.chunked || head.content_length >= 0))
}

async fn next_piece(conn: &mut Conn, read_timeout: std::time::Duration) -> Result<bool, BodyFailure> {
    if !conn.input.data().is_empty() {
        return Ok(true);
    }
    upstream::fill(&mut conn.input, read_timeout, None)
        .await
        .map_err(BodyFailure::Upstream)
}

async fn relay_exactly(
    stream: &mut Stream,
    client: &mut Client,
    conn: &mut Conn,
    length: u64,
    read_timeout: std::time::Duration,
) -> Result<(), BodyFailure> {
    let mut remaining = length;
    while remaining > 0 {
        if !next_piece(conn, read_timeout).await? {
            if length == u64::MAX {
                return Ok(());
            }
            return Err(BodyFailure::Upstream(Failure::Io(format!(
                "Upstream closed the connection {remaining} bytes short of its Content-Length"
            ))));
        }
        let data = conn.input.data();
        let n = data.len().min(usize::try_from(remaining).unwrap_or(usize::MAX));
        stream
            .write(&mut client.out, &data[..n])
            .await
            .map_err(|_| BodyFailure::Client)?;
        conn.input.consume(n);
        if length != u64::MAX {
            remaining -= n as u64;
        }
    }
    Ok(())
}

async fn relay_chunked(
    stream: &mut Stream,
    client: &mut Client,
    conn: &mut Conn,
    read_timeout: std::time::Duration,
) -> Result<(), BodyFailure> {
    loop {
        let size_line = upstream::read_line(&mut conn.input, upstream::MAX_CHUNK_LINE, read_timeout, None)
            .await
            .map_err(BodyFailure::Upstream)?
            .ok_or_else(|| {
                BodyFailure::Upstream(Failure::Protocol(
                    "Upstream closed the connection inside a chunked body".to_owned(),
                ))
            })?;
        let size = upstream::parse_chunk_size(&size_line).map_err(BodyFailure::Upstream)?;
        if size == 0 {
            let mut budget = upstream::MAX_HEAD_BYTES as isize;
            let mut count = 0;
            loop {
                let trailer = upstream::read_line(&mut conn.input, budget.max(0) as usize, read_timeout, None)
                    .await
                    .map_err(BodyFailure::Upstream)?
                    .ok_or_else(|| {
                        BodyFailure::Upstream(Failure::Protocol(
                            "Upstream closed the connection inside chunked trailers".to_owned(),
                        ))
                    })?;
                if trailer.is_empty() {
                    return Ok(());
                }
                if count >= upstream::MAX_HEADER_COUNT {
                    return Err(BodyFailure::Upstream(Failure::Protocol(
                        "Upstream sent too many trailers".to_owned(),
                    )));
                }
                count += 1;
                budget -= trailer.len() as isize + 2;
            }
        }
        let mut remaining = size;
        while remaining > 0 {
            if !next_piece(conn, read_timeout).await? {
                return Err(BodyFailure::Upstream(Failure::Protocol(
                    "Upstream closed the connection inside a chunk".to_owned(),
                )));
            }
            let data = conn.input.data();
            let n = data.len().min(usize::try_from(remaining).unwrap_or(usize::MAX));
            stream
                .write(&mut client.out, &data[..n])
                .await
                .map_err(|_| BodyFailure::Client)?;
            conn.input.consume(n);
            remaining -= n as u64;
        }
        upstream::read_line(&mut conn.input, 0, read_timeout, None)
            .await
            .map_err(BodyFailure::Upstream)?
            .ok_or_else(|| {
                BodyFailure::Upstream(Failure::Protocol(
                    "Upstream closed the connection inside a chunked body".to_owned(),
                ))
            })?;
    }
}

/// `UpstreamRelay.switchProtocols`.
async fn switch_protocols(ex: &mut Exchange, client: &mut Client, conn: Conn, head: &ResponseHead) -> Relayed {
    let Some(upgrade) = ex.headers.first("Upgrade").map(str::to_owned) else {
        return Relayed::Failed(502, "Upstream failed");
    };
    if ex.mode != Mode::Upgrade || ex.head_written {
        return Relayed::Failed(502, "WebSocket tunnelling is not supported by this server");
    }
    ex.status = 101;
    for (name, value) in &head.relayed {
        ex.response.add(name.as_str(), value.as_str());
    }
    ex.response.set("Upgrade", upgrade);
    ex.response.set("Connection", "Upgrade");
    ex.commit();
    ex.head_written = true;
    if response::switch_protocols(&mut client.out, &ex.response).await.is_err() {
        ex.aborted = true;
        return Relayed::Done;
    }
    ex.tunnel = Some(Tunnel { upstream: conn });
    Relayed::Done
}

/// Copies bytes both ways until either side ends, then closes both.
pub async fn run_tunnel(tunnel: Tunnel, client: Client) {
    let Tunnel { upstream } = tunnel;
    let (mut up_read, up_pending) = upstream.input.into_parts();
    let mut up_write = upstream.out.into_inner();
    let (mut client_read, client_pending) = client.input.into_parts();
    let mut client_write = client.out;
    let to_client = async {
        if !up_pending.is_empty() {
            client_write.write_all(&up_pending).await?;
        }
        tokio::io::copy(&mut up_read, &mut client_write).await?;
        client_write.shutdown().await
    };
    let to_upstream = async {
        if !client_pending.is_empty() {
            up_write.write_all(&client_pending).await?;
        }
        tokio::io::copy(&mut client_read, &mut up_write).await?;
        up_write.shutdown().await
    };
    tokio::select! {
        _ = to_client => {}
        _ = to_upstream => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn paths_encode_as_java_encodes_them() {
        assert_eq!(encode_path("/users?admin=true#frag"), "/users%3Fadmin=true%23frag");
        assert_eq!(encode_path("/100%.txt"), "/100%25.txt");
        assert_eq!(encode_path("/a\"<>\\^`{|}"), "/a%22%3C%3E%5C%5E%60%7B%7C%7D");
        assert_eq!(encode_path("/café/ø"), "/caf%C3%A9/%C3%B8");
        assert_eq!(
            encode_path("/api/v1/users/42;v=2/a-b_c.d~e!$&'()*+,=:@"),
            "/api/v1/users/42;v=2/a-b_c.d~e!$&'()*+,=:@"
        );
    }

    #[test]
    fn longs_parse_as_java_parses_them() {
        assert_eq!(java_parse_long(" +5 "), Some(5));
        assert_eq!(java_parse_long("-1"), Some(-1));
        assert_eq!(java_parse_long("5, 5"), None);
        assert_eq!(java_parse_long("99999999999999999999"), None);
    }
}
