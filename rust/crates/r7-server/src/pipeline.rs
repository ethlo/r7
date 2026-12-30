//! One request through the gateway: the limits, the guards, routing, the filters and the relay to
//! the upstream, in the order and with the answers of Java's `BlockingGateway`,
//! `GatewayPipeline`, `BlockingServerExchange` and `UpstreamRelay`. hyper reads and writes the
//! HTTP/1.1 on both sides.

use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Instant;

use http_body_util::BodyExt;
use hyper::body::Incoming;
use hyper::upgrade::OnUpgrade;
use hyper::{Request, Response};
use hyper_util::rt::TokioIo;
use r7_journal::Waiting;

use crate::body::{self, ClientBody, ClientFailure, ClientOutcome, RtBody, UpstreamBody};
use crate::filters::{self, Required, RtFilter, TEXT_PLAIN_UTF8, encode_path};
use crate::headers::{CONTENT_LENGTH, Headers};
use crate::matching;
use crate::matching::{OverBudget, RequestView};
use crate::metrics::Tunnel;
use crate::params;
use crate::params::Query;
use crate::paths;
use crate::recording::{
    FALLBACK_KEY, Facts, Finished, Identity, Recording, Stage, Tunnelled, UNROUTED_REASON_KEY, head_bytes,
};
use crate::remote::{self, RemoteInfo};
use crate::rules::ResponseView;
use crate::runtime::{Route, Runtime};
use crate::sanitize::sanitize;
use crate::server::Answer;
use crate::stats::Served;
use crate::upstream::{self, ConnectError, Forward, Target, Upstream, latin1};
use r7_config::paced::Paced;
use r7_core::filters::configs::stays_on_template_origin;
use r7_core::filters::template::{Component, Part};
use r7_core::predicates::UnroutedReason;

const NOSNIFF: &str = "nosniff";
const X_CONTENT_TYPE_OPTIONS: &str = "X-Content-Type-Options";

/// `ErrorMessages`.
const RESPONSE_UNRECORDED: &str = "Internal Server Error: the response cannot be recorded";
const JOURNAL_UNAVAILABLE: &str = "Service Unavailable: the request cannot be recorded";
/// The body was refused by the journal: r7's failure, not the upstream's.
const NOT_RECORDED: &str = "Internal Server Error";
const TRACE_NOT_SUPPORTED: &str = "Not Implemented: TRACE is not supported";
const NO_UPSTREAM_AVAILABLE: &str = "Service Unavailable: no upstream server is available";
const NO_ROUTE: &str = "No route found for request";
const X_CORRELATION_ID: &str = "X-Correlation-Id";
const UNEXPECTED_ERROR: &str = "Internal Server Error";
const CONTROL_IN_QUERY_VALUE: &[u8] = b"A query parameter used to rewrite the request has a control character in it";
const MISSING_QUERY_VALUE: &[u8] = b"Query parameter needed to rewrite the request is missing or ambiguous";
const INVALID_REDIRECT: &[u8] = b"Redirect target could not be computed for this request";
const REGEX_BUDGET_EXCEEDED: &str =
    "Internal Server Error: a configured regular expression could not be evaluated for this request";
const AMBIGUOUS_PATH: &str = "Bad Request: ambiguous request path";
const UNSUPPORTED_TRANSFER_ENCODING: &str = "Transfer-Encoding must be exactly 'chunked'";

pub mod extension;

use extension::{ClientRequest, ClientResponse, Kept, UpstreamRequest};

/// A filter's answer in place of the upstream's (`ShortCircuitGatewayResponse`).
struct ShortCircuit {
    status: u16,
    /// Set on the client response, in order, before the response filters run.
    headers: Vec<(&'static str, String)>,
    body: Vec<u8>,
}

impl ShortCircuit {
    fn typed(status: u16, content_type: &str, body: &[u8]) -> Self {
        Self {
            status,
            headers: vec![("Content-Type", content_type.to_owned())],
            body: body.to_vec(),
        }
    }

    /// `text/plain; charset=utf-8`, as r7's own refusals are labelled.
    fn text(status: u16, body: &[u8]) -> Self {
        Self::typed(status, TEXT_PLAIN_UTF8, body)
    }
}

/// One request and its response.
pub struct Exchange {
    method: http::Method,
    version: http::Version,
    raw_path: String,
    decoded_path: String,
    /// The live query: the client's, then what filters make of it.
    query: Query,
    /// The client's query as it arrived (`clientRequest().queryParams()`).
    client_query: Query,
    /// The live headers: the client's, then what sanitising and filters make of them.
    headers: Headers,
    /// The client's headers as they arrived (`clientRequest()`).
    client_headers: Headers,
    header_bytes: u64,
    header_count: usize,
    /// The client's body, until it is sent upstream.
    body: Option<Incoming>,
    /// Whether the request frames a body: chunked, or a length above zero.
    has_body: bool,
    /// The client's side of a switch, when r7's WebSocket upgrader takes the request
    /// (`Http1Connection.handle`).
    upgrade: Option<(OnUpgrade, Option<crate::server::ConnectionSlot>)>,
    peer: SocketAddr,
    /// The peer's address as `X-Forwarded-For` names it
    peer_forwarded: http::HeaderValue,
    started: Instant,
    remote: Option<RemoteInfo>,
    /// What is journaled of the exchange; `None` when nothing is
    recording: Option<Recording>,
    /// A tunnelled exchange's records, for the tunnel to end
    tunnelled: Option<Arc<Finished>>,
    /// Whether the response is the upstream's, relayed
    relayed: bool,
    status: u16,
    response: Headers,
    /// The response head's size once `finish` handed its fields to hyper
    head_sent: Option<u64>,
    close_after: bool,
    body_limit: u64,
    /// The user an authentication filter accepted
    identity: Option<Identity>,
    /// The claims of the token a `JwtAuth` verified, for the headers it forwards
    jwt_claims: Option<Arc<crate::jwt::Claims>>,
    /// The access token a `ClientCredentials` exchanged the client's credentials for
    access_token: Option<Arc<str>>,
    /// Whether the client's own `Authorization` was checked here and is not forwarded
    authorization_consumed: bool,
    /// What each `CircuitBreaker` did with this exchange, by its filter's address
    marks: Vec<(usize, crate::breaker::Mark)>,
    /// Whether the upstream relay started, and when
    proxy_started: Option<Instant>,
    /// Whether the upstream caused r7's own 5xx answer
    upstream_failed: bool,
    /// The upstream's response head: after how long, and its status
    upstream_head: Option<(std::time::Duration, u16)>,
    upgraded: bool,
    own_answer: bool,
    /// An unexpected failure ended the exchange: the response filters do not run on r7's own 500
    faulted: bool,
    /// Whether this answers a HEAD the upstream gave no length for
    length_unknown: bool,
    /// Tokens left in the client's bucket after the last `RateLimiter` took one
    /// What each `RateLimiter` that ran left in its bucket, by its filter's address
    rate_remaining: Vec<(usize, i64)>,
    /// StaticContent answered: its headers (nosniff included) are the response filters' to change
    served_static: bool,
    /// The bucket key an authentication filter set for this client (`RATE_LIMIT_KEY`)
    rate_limit_key: Option<String>,
    /// How long a WebSocket tunnel may carry nothing either way (`server.idle_timeout`)
    idle_timeout: std::time::Duration,
    short: Option<ShortCircuit>,
    response_route: Option<Arc<Route>>,
    /// The route the request matched, whichever route answers it
    matched: Option<Arc<Route>>,
    /// The `SimpleMetrics` that count this exchange as active, by address
    counted: Vec<usize>,
    /// What extensions hand to each other
    attachments: http::Extensions,
    /// Whether the completed filters were handed this exchange: they are told of it once
    completed: bool,
    /// The switch to another protocol, as the route's metrics count it
    tunnels: Vec<Tunnel>,
    /// What became of the client's body, once it was to be read
    client_body: Option<ClientOutcome>,
    /// The exchange as the listener counts it, until its answer takes that over
    served: Option<Served>,
    committed: bool,
    upstream_uri: Option<String>,
    request_id: String,
    /// What `AddCorrelationId` sent upstream, for the response.
    correlation_id: Option<String>,
}

/// Java's `String.length()` of text read as ISO-8859-1 or US-ASCII: one unit per character.
fn units(s: &str) -> u64 {
    if s.is_ascii() {
        s.len() as u64
    } else {
        s.chars().count() as u64
    }
}

/// Bytes as Java's US-ASCII decoder reads a request line: anything above 0x7f becomes U+FFFD.
fn ascii(bytes: &[u8]) -> String {
    if let Ok(text) = std::str::from_utf8(bytes)
        && text.is_ascii()
    {
        return text.to_owned();
    }
    bytes
        .iter()
        .map(|&b| if b < 0x80 { b as char } else { '\u{FFFD}' })
        .collect()
}

/// Text as the journal's start lines hold it: the low byte of each UTF-16 unit.
fn text_bytes(text: &str) -> Vec<u8> {
    if text.is_ascii() {
        return text.as_bytes().to_vec();
    }
    text.encode_utf16().map(|unit| unit as u8).collect()
}

/// A journaled line, its pieces joined as `text_bytes` writes text: made in one allocation.
fn line_bytes(parts: &[&str]) -> Vec<u8> {
    if !parts.iter().all(|part| part.is_ascii()) {
        return text_bytes(&parts.concat());
    }
    let mut line = Vec::with_capacity(parts.iter().map(|part| part.len()).sum());
    for part in parts {
        line.extend_from_slice(part.as_bytes());
    }
    line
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

/// An authority with what comes before its `@` masked, or `None` when there is none.
fn without_user_info(authority: &str) -> Option<String> {
    authority.rfind('@').map(|at| format!("******{}", &authority[at..]))
}

impl Exchange {
    pub fn new(
        mut request: Request<Incoming>,
        peer: remote::Peer,
        slot: Option<crate::server::ConnectionSlot>,
        malformed: bool,
    ) -> Self {
        let method = request.method().clone();
        let version = request.version();
        // Taken whole: its names and values move into the exchange's list, none copied
        let fields = std::mem::take(request.headers_mut());
        let uri = request.uri();
        // CONNECT names an authority and nothing else (RFC 9112 §3.2.3): that is its target
        // A malformed one of another method is journaled as it was asked
        let authority_form = uri.scheme().is_none();
        let authority = uri.authority().map(|a| latin1(a.as_str().as_bytes()));
        let raw_path = match &authority {
            // A user and a password in it are not for the journal
            Some(authority) if authority_form => without_user_info(authority).unwrap_or_else(|| authority.clone()),
            _ => ascii(uri.path().as_bytes()),
        };
        let raw_query = uri.query().map(|q| ascii(q.as_bytes())).unwrap_or_default();
        let decoded_path = paths::decode(&raw_path);
        let mut size = units(method.as_str()) + 1 + before_path(uri) + uri.path().len() as u64 + 1 + 8 + 2;
        if !raw_query.is_empty() {
            size += 1 + units(&raw_query);
        }
        // Room for a Host an absolute-form target adds
        let mut headers = Headers::with_capacity(fields.len() + 1);
        let mut fields = fields.into_iter().peekable();
        let mut current: Option<http::HeaderName> = None;
        while let Some((name, value)) = fields.next() {
            if name.is_some() {
                current = name;
            }
            // A name's last value takes it over; one with more values to come gets a copy
            let more = fields.peek().is_some_and(|(next, _)| next.is_none());
            let Some(name) = (if more { current.clone() } else { current.take() }) else {
                continue;
            };
            // One character per byte, as Java reads it
            size += name.as_str().len() as u64 + 2 + value.len() as u64 + 2;
            headers.add_wire(name, value);
        }
        let header_count = headers.len();
        // Such a Host is refused, and its value is one the journal keeps
        if malformed && headers.all("Host").any(|host| host.contains('@')) {
            let hosts: Vec<String> = headers
                .all("Host")
                .map(|host| without_user_info(host).unwrap_or_else(|| host.to_owned()))
                .collect();
            headers.remove("Host");
            for host in hosts {
                headers.add("Host", host);
            }
        }
        // The authority of an absolute-form target is the request's host. Of a malformed request it
        // may be no host at all, or name a user and a password
        if let Some(authority) = authority
            && !authority_form
            && !malformed
        {
            headers.set("Host", authority);
        }
        let chunked = headers.contains("Transfer-Encoding");
        let length = headers.first("Content-Length").and_then(java_parse_long).unwrap_or(0);
        // An HTTP/1.0 request's Upgrade is ignored (RFC 9110 §7.8)
        let old = version == http::Version::HTTP_10;
        let takes_upgrade = !old && crate::sanitize::asks_for_web_socket(&headers);
        let upgrade = takes_upgrade.then(|| (hyper::upgrade::on(&mut request), slot));
        Self {
            method,
            version,
            raw_path,
            decoded_path,
            client_query: Query::parse(&raw_query),
            query: Query::parse(&raw_query),
            client_headers: Headers::new(),
            headers,
            header_bytes: size + 2,
            header_count,
            body: Some(request.into_body()),
            has_body: chunked || length > 0,
            upgrade,
            peer: peer.address,
            peer_forwarded: peer.forwarded,
            started: Instant::now(),
            remote: None,
            recording: None,
            tunnelled: None,
            relayed: false,
            status: 200,
            response: Headers::new(),
            head_sent: None,
            close_after: old || malformed,
            body_limit: u64::MAX,
            identity: None,
            jwt_claims: None,
            access_token: None,
            authorization_consumed: false,
            marks: Vec::new(),
            proxy_started: None,
            upstream_failed: false,
            upstream_head: None,
            upgraded: false,
            own_answer: false,
            faulted: false,
            length_unknown: false,
            rate_remaining: Vec::new(),
            served_static: false,
            rate_limit_key: None,
            idle_timeout: std::time::Duration::from_secs(30),
            short: None,
            response_route: None,
            attachments: http::Extensions::new(),
            completed: false,
            matched: None,
            counted: Vec::new(),
            tunnels: Vec::new(),
            client_body: None,
            served: None,
            committed: false,
            upstream_uri: None,
            request_id: String::new(),
            correlation_id: None,
        }
    }

    /// `BlockingServerExchange.commit`: the response filters run once, in reverse, then the
    /// journal's response rules. False when the exchange is to be journaled and cannot be: the
    /// client must not get this response.
    fn commit(&mut self) -> bool {
        let Some(route) = self.response_route.clone() else {
            return true;
        };
        if self.committed {
            return true;
        }
        self.committed = true;
        if self.relayed
            && let Some(recording) = &mut self.recording
        {
            recording.upstream = Some((self.status, self.response.clone(), true));
        }
        let filters: &[_] = if self.faulted { &[] } else { &route.response };
        for filter in filters.iter().rev() {
            match filter.as_ref() {
                RtFilter::AddResponseHeader { name, value } => self.response.add(name.as_str(), value.as_str()),
                RtFilter::SetResponseHeader { name, value } => self.response.set(name, value.as_str()),
                RtFilter::RemoveResponseHeader { name } => self.response.remove(name),
                RtFilter::SetStatus { status } => self.status = *status,
                RtFilter::SetResponseCookie { line } => self.response.add("Set-Cookie", line.as_str()),
                RtFilter::AddCorrelationId { .. } => {
                    let resolved = self.correlation_id.clone().unwrap_or_else(|| self.request_id.clone());
                    self.response.set(X_CORRELATION_ID, resolved);
                }
                RtFilter::SimpleMetrics(metrics) => {
                    if let Some(matched) = &self.matched {
                        let counters = matched.counters(metrics);
                        if self.upgraded {
                            self.tunnels.push(Tunnel::opened(counters));
                        }
                        counters.responded(std::time::SystemTime::now());
                    }
                }
                RtFilter::Extension(extension) => extension.on_client_response(&mut ClientResponse(self)),
                RtFilter::Cors(cors) => cors_response(&self.client_headers, &mut self.response, cors),
                RtFilter::RateLimiter(limiter) => {
                    let key = Arc::as_ptr(filter) as usize;
                    if let Some(&(_, remaining)) = self.rate_remaining.iter().rev().find(|(k, _)| *k == key) {
                        self.response.set("X-RateLimit-Limit", limiter.capacity.to_string());
                        self.response.set("X-RateLimit-Remaining", remaining.to_string());
                    }
                }
                _ => {}
            }
        }
        // Static content sets nosniff itself, before the response filters, which may remove it
        if self.short.is_some() && !self.served_static && !self.response.contains(X_CONTENT_TYPE_OPTIONS) {
            self.response.set(X_CONTENT_TYPE_OPTIONS, NOSNIFF);
        }
        let Some(mut recording) = self.recording.take() else {
            return true;
        };
        let recorded = recording.apply_rules(
            Stage::Response,
            self.client_view(),
            Some(ResponseView {
                status: self.status,
                headers: &self.response,
            }),
        );
        self.recording = Some(recording);
        recorded
    }

    /// The exchange's records as far as its head decides them.
    fn finished(&mut self) -> Option<Arc<Finished>> {
        let recording = self.recording.take()?;
        let unsent = (self.proxy_started.is_some() && recording.sent.is_none()).then(|| {
            let line = line_bytes(&[self.method.as_str(), " ", &self.forward_target(""), " HTTP/1.1"]);
            (line, self.headers.clone())
        });
        let facts = Facts {
            identity: self.identity.take(),
            unsent,
            protocol: self.protocol(),
            status: self.status,
            response: self.response.clone(),
            started: self.started,
            proxy_started: self.proxy_started,
            upstream_head: self
                .proxy_started
                .zip(self.upstream_head)
                .map(|(at, (after, _))| at + after),
            request_header_bytes: self.header_bytes,
        };
        let finished = Arc::new(Finished::new(recording, facts, self.upgraded));
        if self.upgraded {
            self.tunnelled = Some(finished.clone());
        }
        Some(finished)
    }

    fn mark(&mut self, filter: &Arc<RtFilter>) -> &mut crate::breaker::Mark {
        let key = Arc::as_ptr(filter) as usize;
        let at = match self.marks.iter().position(|(k, _)| *k == key) {
            Some(at) => at,
            None => {
                self.marks.push((key, crate::breaker::Mark::default()));
                self.marks.len() - 1
            }
        };
        &mut self.marks[at].1
    }

    /// The response as it goes to the client: committed, then written by hyper; the exchange
    /// completes when its body is over.
    fn finish(&mut self, mut body: RtBody) -> Response<RtBody> {
        let head = self.method.as_str().eq_ignore_ascii_case("HEAD");
        if head
            && !self.length_unknown
            && !self.response.contains("Content-Length")
            && let Some(length) = hyper::body::Body::size_hint(&body).exact()
        {
            // The length a GET would be sent (RFC 9110 §9.3.2); hyper leaves out one of 0.
            // Before the response filters, which may take it off
            self.response.set("Content-Length", length.to_string());
        }
        if !self.commit() {
            body = self.replace_unrecorded(body);
        }
        let hidden = self.status == 205;
        let bodiless = hidden || matches!(self.status, 204 | 304);
        if bodiless {
            // A response filter may have given the answer a status that carries no body: nothing is
            // left for these to frame
            self.response.remove("Content-Length");
            self.response.remove("Transfer-Encoding");
        }
        let journal = self.finished();
        // An upstream's body behind a 205 is read by `Completing` too, so that its connection can be
        // used again
        let watched = journal.is_some() || hidden && self.relayed;
        let route = (self.response_route.clone()).filter(|route| watched || !route.completed.is_empty());
        if (head || bodiless) && !self.relayed || hidden && route.is_none() {
            // An upstream's body is still read to its end; r7's own is not sent
            body = body::empty();
        }
        let body = match route {
            // hyper would send the body of a 205, which has none (RFC 9110 §15.3.6)
            Some(route) if hidden => crate::completion::Completing::hidden(body, self.completion(route, journal)),
            Some(route) => crate::completion::Completing::wrap(
                body,
                self.completion(route, journal),
                self.method.as_str() == "HEAD" || matches!(self.status, 100..=199 | 204 | 304),
            ),
            None => body,
        };
        let mut response = Response::new(body);
        let status = http::StatusCode::from_u16(self.status).unwrap_or(http::StatusCode::INTERNAL_SERVER_ERROR);
        *response.status_mut() = status;
        // hyper writes a code's canonical reason itself: r7's own only where it differs
        let reason = crate::status::reason(self.status);
        if status.canonical_reason() != Some(&*reason)
            && let Ok(reason) = hyper::ext::ReasonPhrase::try_from(reason.into_owned())
        {
            response.extensions_mut().insert(reason);
        }
        // Left at HTTP/1.1, hyper would tell an HTTP/1.0 client that asks for it that it keeps the connection
        *response.version_mut() = self.version;
        let headers = response.headers_mut();
        if self.close_after {
            headers.append(http::header::CONNECTION, http::HeaderValue::from_static("close"));
        }
        // Framing is hyper's: a Transfer-Encoding a filter set would contradict it. A field that
        // cannot go on the wire is left out. Moved, not copied, when the journal holds no copy
        self.head_sent = Some(head_bytes(&self.response));
        std::mem::take(&mut self.response).into_map(headers, |name| name.eq_ignore_ascii_case("Transfer-Encoding"));
        response
    }

    /// `GatewayPipeline.replaceUnrecordedResponse`: r7's own 500 where a response stood that cannot
    /// be journaled. Nothing of that response goes out, but an upstream's is still read to its end,
    /// so that a circuit breaker judges the upstream by what the upstream did.
    fn replace_unrecorded(&mut self, body: RtBody) -> RtBody {
        self.recording = None;
        let head = self.method.as_str().eq_ignore_ascii_case("HEAD");
        let judged = self
            .response_route
            .take()
            .filter(|route| !route.completed.is_empty())
            .map(|route| self.completion(route, None));
        self.tunnels.clear();
        self.upgraded = false;
        self.relayed = false;
        self.length_unknown = false;
        self.status = 500;
        self.response = Headers::new();
        self.set_text_plain();
        if head {
            self.response
                .set("Content-Length", RESPONSE_UNRECORDED.len().to_string());
        }
        if let Some(mut judged) = judged {
            judged.sent = true;
            if let Some(kept) = &mut judged.kept {
                kept.answered(self.status, &self.response);
            }
            if let Some(counted) = &mut judged.counted {
                counted.status = self.status;
                counted.response_head_bytes = head_bytes(&self.response);
                counted.response_body_bytes = if head { 0 } else { RESPONSE_UNRECORDED.len() as u64 };
            }
            tokio::spawn(crate::completion::drain(crate::completion::Completing::unsent(
                body, judged,
            )));
        }
        body::full(RESPONSE_UNRECORDED)
    }

    fn completion(&mut self, route: Arc<Route>, journal: Option<Arc<Finished>>) -> crate::completion::Completion {
        let counts = route
            .completed
            .iter()
            .any(|f| matches!(**f, RtFilter::SimpleMetrics(_)));
        self.completed = true;
        let extended = route.completed.iter().any(|f| matches!(**f, RtFilter::Extension(_)));
        let kept = extended.then(|| Kept::of(self));
        let started = std::mem::take(&mut self.counted);
        let counted = self
            .matched
            .clone()
            .filter(|_| counts)
            .map(|matched| crate::completion::Counted {
                matched,
                started,
                since: self.started,
                status: self.status,
                request_head_bytes: self.header_bytes,
                request_body: self.client_body.clone(),
                response_head_bytes: head_bytes(&self.response),
                response_body_bytes: 0,
            });
        crate::completion::Completion {
            route,
            counted,
            marks: std::mem::take(&mut self.marks),
            proxied: self.proxy_started.is_some(),
            upstream_failed: self.upstream_failed,
            head: self.upstream_head,
            upgraded: self.upgraded,
            own_answer: self.own_answer,
            journal,
            relayed: self.relayed,
            sent: false,
            kept,
        }
    }

    /// Whether the request has a body that was not read to its end.
    fn body_outstanding(&self) -> bool {
        self.has_body
            && !self.upgraded
            && self
                .client_body
                .as_ref()
                .is_none_or(|outcome| outcome.sent_at().is_none())
    }

    /// What the listener counts of this exchange once it is over, for whoever sees it end.
    fn served(&mut self) -> Option<Served> {
        let mut served = self.served.take()?;
        served.status = self.status;
        served.bytes_sent = self.head_sent.unwrap_or_else(|| head_bytes(&self.response));
        served.body = self.client_body.clone();
        Some(served)
    }

    fn set_text_plain(&mut self) {
        self.response.set("Content-Type", TEXT_PLAIN_UTF8);
        self.response.set(X_CONTENT_TYPE_OPTIONS, NOSNIFF);
    }

    /// `sendOwnResponse`.
    fn send_own(&mut self, status: u16, body: &str) -> Response<RtBody> {
        self.status = status;
        self.set_text_plain();
        self.finish(body::full(body.as_bytes().to_vec()))
    }

    /// `GatewayPipeline.answerFault`: r7's own 500 after an unexpected failure, completed like any
    /// other answer. No response filter runs, which could make it look like a success.
    fn fault(&mut self, route: &Arc<Route>) -> Response<RtBody> {
        self.faulted = true;
        self.response_route = Some(route.clone());
        self.send_own(500, UNEXPECTED_ERROR)
    }

    /// r7's own 500 where an extension, or r7 itself, panicked: in a filter stage, or while the
    /// response was being finalised, so nothing of that response is kept.
    fn failed(&mut self) -> Response<RtBody> {
        static FAILED: Paced = Paced::new();
        if let Some(left_out) = FAILED.due() {
            tracing::error!("Request {}: failed unexpectedly{left_out}", self.request_id);
        }
        self.discard_response();
        self.own_answer = true;
        self.upstream_failed = false;
        self.send_own(500, UNEXPECTED_ERROR)
    }

    /// Before an answer of r7's own that takes the place of a response a filter failed on. No
    /// response filter runs (again).
    fn discard_response(&mut self) {
        self.faulted = true;
        self.committed = false;
        self.relayed = false;
        self.upgraded = false;
        self.length_unknown = false;
        self.short = None;
        self.tunnels.clear();
        self.response = Headers::new();
        if let Some((_, _, relayed)) = self.recording.as_mut().and_then(|r| r.upstream.as_mut()) {
            *relayed = false;
        }
    }

    /// The version the client speaks, and is answered in.
    fn protocol(&self) -> &'static str {
        if self.version == http::Version::HTTP_10 {
            "HTTP/1.0"
        } else {
            "HTTP/1.1"
        }
    }

    fn view(&self) -> RequestView<'_> {
        RequestView {
            method: self.method.as_str(),
            path: &self.decoded_path,
            headers: &self.headers,
            query: &self.query,
            remote: self.remote.as_ref().and_then(|r| r.address),
        }
    }

    /// The request as the client sent it, before any filter.
    fn client_view(&self) -> RequestView<'_> {
        RequestView {
            method: self.method.as_str(),
            path: &self.decoded_path,
            headers: &self.client_headers,
            query: &self.client_query,
            remote: self.remote.as_ref().and_then(|r| r.address),
        }
    }

    /// `GatewayPipeline.open`: what a request needs before its filters run: its id, the
    /// client's headers as filters and the journal see them, the live ones sanitised, and its
    /// journal opened. The answer when it must be journaled and cannot be.
    async fn open(
        &mut self,
        rt: &Runtime,
        route: &Arc<Route>,
        unrouted: Option<UnroutedReason>,
    ) -> Option<Response<RtBody>> {
        self.request_id = crate::ids::generate();
        self.client_headers = self.headers.clone();
        let trusted = self.remote.as_ref().is_some_and(|r| r.trusted_peer);
        if self.version == http::Version::HTTP_10 {
            self.headers.remove("Upgrade");
        }
        sanitize(&mut self.headers, trusted);
        let (policy, journaling) = (route.journal.as_ref()?, rt.shared.journaling.as_ref()?);
        let query = self.client_query.to_query_string();
        let separator = if query.is_empty() { "" } else { "?" };
        let line = line_bytes(&[
            self.method.as_str(),
            " ",
            &self.raw_path,
            separator,
            &query,
            " ",
            self.protocol(),
        ]);
        let mut recording = Recording::new(
            journaling,
            policy,
            &self.request_id,
            (&route.id, route.group.as_deref()),
            unrouted,
            line,
        );
        if !recording.apply_rules(Stage::Request, self.client_view(), None) {
            return Some(self.send_own(503, JOURNAL_UNAVAILABLE));
        }
        // The exchange can be cut off while it waits, and is then to be on record as well
        let recorder = recording.recorder.clone();
        self.recording = Some(recording);
        self.response_route = Some(route.clone());
        let mut waiting = Waiting::default();
        std::future::poll_fn(|cx| recorder.poll_ready(cx, &mut waiting)).await;
        self.response_route = None;
        (!self.record_request()).then(|| self.send_own(503, JOURNAL_UNAVAILABLE))
    }

    /// Records what the client asked; false when it is to be recorded and cannot be, and nothing
    /// more of the exchange is then.
    fn record_request(&mut self) -> bool {
        let Some(recording) = &mut self.recording else {
            return true;
        };
        let recorded = recording.client_request(&self.client_headers, self.remote.as_ref());
        if !recorded {
            self.recording = None;
        }
        recorded
    }

    /// The target sent upstream, after `base_path`, the target URL's: the path as changed by filters, or as
    /// received, and the query.
    fn forward_target(&self, base_path: &str) -> String {
        let uri = match self.upstream_uri.as_deref().unwrap_or(&self.raw_path) {
            // `OPTIONS *` asks about a whole server: here, about what the target URL names of it
            "*" if !base_path.is_empty() => "",
            uri => uri,
        };
        let query = self.query.to_query_string();
        if query.is_empty() {
            uri.to_owned()
        } else {
            format!("{uri}?{query}")
        }
    }
}

/// The bytes a request target has before its path, which the limits count: `scheme://authority`, or
/// an authority that is all there is.
fn before_path(uri: &http::Uri) -> u64 {
    match (uri.scheme_str(), uri.authority()) {
        (Some(scheme), Some(authority)) => (scheme.len() + 3 + authority.as_str().len()) as u64,
        (None, Some(authority)) => authority.as_str().len() as u64,
        _ => 0,
    }
}

/// Why a request is answered without being routed, and with what.
struct Refused {
    status: u16,
    body: &'static str,
    reason: UnroutedReason,
}

/// What hyper reads as a request and r7 does not take for one, or `None` to go on. The connection
/// closes after it: where the next request starts is not to be trusted.
fn malformed(request: &Request<Incoming>, max_head_bytes: u64) -> Option<Refused> {
    let refused = |status, body, reason| Some(Refused { status, body, reason });
    let bad = |body| refused(400, body, UnroutedReason::MalformedRequest);
    let uri = request.uri();
    let target = uri.path_and_query().map_or(uri.path(), |p| p.as_str());
    let line = request.method().as_str().len() as u64 + 1 + before_path(uri) + target.len() as u64 + 9;
    if line > max_head_bytes {
        return refused(414, "URI Too Long", UnroutedReason::TooLarge);
    }
    if !target_form_ok(request.method(), uri) {
        return bad("Bad Request: Malformed request target");
    }
    let headers = request.headers();
    // Also beside an absolute-form target, which names the host itself (RFC 9112 §3.2), and of
    // HTTP/1.0, which does not ask for one: routes are found by it
    let mut hosts = headers.get_all(http::header::HOST).iter();
    if !hosts.next().is_some_and(|host| host_ok(host.as_bytes())) || hosts.next().is_some() {
        return bad("Bad Request: Exactly one valid Host is required");
    }
    let lengths = headers.get_all(http::header::CONTENT_LENGTH).iter().count();
    let chunked = headers.contains_key(http::header::TRANSFER_ENCODING);
    if lengths > 1 || (lengths == 1 && chunked) {
        return bad("Bad Request: Ambiguous body length");
    }
    if !escapes_ok(uri.path()) || !uri.query().is_none_or(valid_query) {
        return bad("Bad Request: Malformed request target");
    }
    None
}

/// Whether the target is in a form its method may have (RFC 9112 §3.2). An authority alone is
/// CONNECT's: r7 would read any other method's as a request for no path at all.
fn target_form_ok(method: &http::Method, uri: &http::Uri) -> bool {
    match (uri.scheme_str(), uri.authority()) {
        // It is the host an upstream is told of, so held to the same; a user in it is refused with
        // that (RFC 9110 §4.2.4)
        (Some(scheme), Some(authority)) => matches!(scheme, "http" | "https") && host_ok(authority.as_str().as_bytes()),
        (None, Some(_)) => method == http::Method::CONNECT,
        _ => uri.path() != "*" || method == http::Method::OPTIONS,
    }
}

/// Whether a `Host` is one: a name or an address, and a port if any. Empty is allowed, though not
/// with a port. Upstreams are sent it in `X-Forwarded-Host`, and build links from it.
fn host_ok(host: &[u8]) -> bool {
    let name = match host.iter().rposition(|&b| b == b':') {
        Some(colon) if !host[colon..].contains(&b']') => {
            if colon == 0 || !host[colon + 1..].iter().all(u8::is_ascii_digit) {
                return false;
            }
            &host[..colon]
        }
        _ => host,
    };
    let Ok(name) = std::str::from_utf8(name) else {
        return false;
    };
    let is_name = |b: u8| b.is_ascii_alphanumeric() || b"-._~!$&'()*+,;=".contains(&b);
    match name.strip_prefix('[').and_then(|name| name.strip_suffix(']')) {
        Some(address) => address.parse::<std::net::Ipv6Addr>().is_ok() || is_future_address(address, is_name),
        None => name.bytes().all(|b| is_name(b) || b == b'%') && escapes_ok(name),
    }
}

/// `v`, a version in hex, `.` and an address: how one newer than IPv6 is written (RFC 3986 §3.2.2).
fn is_future_address(address: &str, is_name: impl Fn(u8) -> bool) -> bool {
    let Some((version, address)) = address.strip_prefix(['v', 'V']).and_then(|a| a.split_once('.')) else {
        return false;
    };
    let hex = !version.is_empty() && version.bytes().all(|b| b.is_ascii_hexdigit());
    hex && !address.is_empty() && address.bytes().all(|b| is_name(b) || b == b':')
}

/// Escapes are `%` and two hex digits.
fn escapes_ok(text: &str) -> bool {
    let b = text.as_bytes();
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%' {
            if i + 2 >= b.len() || !b[i + 1].is_ascii_hexdigit() || !b[i + 2].is_ascii_hexdigit() {
                return false;
            }
            i += 3;
        } else {
            i += 1;
        }
    }
    true
}

/// A query of ASCII whose escapes are whole. What it may hold unescaped is left to hyper, which
/// takes `[ ] { } | ^ \` and the backtick: browsers send them.
fn valid_query(query: &str) -> bool {
    query.is_ascii() && escapes_ok(query)
}

/// `BlockingGateway.handle`.
/// `slot` is the connection's place, for a request that may switch to a WebSocket tunnel: the
/// tunnel keeps it once hyper lets go of the connection.
pub async fn handle(
    rt: &Runtime,
    request: Request<Incoming>,
    peer: remote::Peer,
    slot: Option<crate::server::ConnectionSlot>,
) -> Answer {
    let malformed = malformed(&request, rt.settings.max_head_bytes);
    let mut ex = Exchange::new(request, peer, slot, malformed.is_some());
    ex.served = Some(Served::new(&rt.shared.listener, ex.started, ex.header_bytes));
    ex.idle_timeout = rt.settings.idle_timeout;
    let refused = malformed.or_else(|| over_limits(rt, &mut ex));
    let mut response = match unless_it_panics(answer(rt, &mut ex, refused)).await {
        Some(response) => response,
        None => ex.failed(),
    };
    if !ex.close_after && ex.body_outstanding() {
        // What arrives next belongs to this request, whatever the client takes it for: it must not
        // send another one here
        let close = http::HeaderValue::from_static("close");
        response.headers_mut().append(http::header::CONNECTION, close);
    }
    (response, ex.served())
}

async fn answer(rt: &Runtime, ex: &mut Exchange, refused: Option<Refused>) -> Response<RtBody> {
    match refused {
        Some(Refused { status, body, reason }) => {
            ex.close_after = true;
            refuse_unrouted(rt, ex, status, body, reason).await
        }
        None => pipeline(rt, ex).await,
    }
}

/// What `future` ends with; `None` once it panics, which the panic's own message reports.
async fn unless_it_panics<F: Future>(future: F) -> Option<F::Output> {
    let mut future = std::pin::pin!(future);
    std::future::poll_fn(|cx| {
        // Nothing of the future is used after a panic, and the exchange is answered from scratch
        let polled = std::panic::AssertUnwindSafe(|| future.as_mut().poll(cx));
        match std::panic::catch_unwind(polled) {
            Ok(poll) => poll.map(Some),
            Err(_) => std::task::Poll::Ready(None),
        }
    })
    .await
}

fn over_limits(rt: &Runtime, ex: &mut Exchange) -> Option<Refused> {
    let settings = &rt.settings;
    let refused = |status, body| {
        let reason = UnroutedReason::TooLarge;
        Some(Refused { status, body, reason })
    };
    if ex.header_bytes > settings.max_head_bytes || ex.header_count > settings.max_header_count {
        return refused(431, "Request Header Fields Too Large");
    }
    if let Some(length) = ex.headers.first("Content-Length").and_then(java_parse_long)
        && length > 0
        && length as u64 > settings.max_entity
    {
        return refused(413, "Request Entity Too Large");
    }
    ex.body_limit = ex.body_limit.min(settings.max_entity);
    None
}

/// The status that refuses a Transfer-Encoding other than one `chunked`: 501 for further codings
/// under it, which r7 does not know (RFC 9112 §6.1), 400 for what frames no body.
fn refused_transfer_encoding(headers: &Headers) -> Option<u16> {
    let codings: Vec<&str> = headers
        .all("Transfer-Encoding")
        .flat_map(|value| value.split(',').map(str::trim))
        .collect();
    let chunked = |coding: &&str| coding.eq_ignore_ascii_case("chunked");
    match codings.split_last() {
        None => None,
        Some((last, [])) if chunked(last) => None,
        Some((last, rest)) if chunked(last) && !rest.iter().any(chunked) => Some(501),
        Some(_) => Some(400),
    }
}

/// An exchange that is cut off without an answer, its client gone or the gateway stopping: what
/// was asked is on record all the same, with the status Java's interrupted relay would have
/// answered, and the filters that wait for its end are told.
impl Drop for Exchange {
    fn drop(&mut self) {
        self.record_request();
        // Every completed filter is told, also one whose own request phase had not run yet
        let untold = !self.completed && self.response_route.as_ref().is_some_and(|r| !r.completed.is_empty());
        if self.recording.is_none() && !untold {
            return;
        }
        self.status = 502;
        self.response = Headers::new();
        self.set_text_plain();
        self.relayed = false;
        self.upgraded = false;
        // A panic out of a drop could end the process
        let committed = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| self.commit()));
        let recorded = committed.unwrap_or_else(|_| {
            self.discard_response();
            self.status = 502;
            self.set_text_plain();
            self.commit()
        });
        if !recorded {
            self.recording = None;
        }
        let journal = self.finished();
        if let Some(route) = self.response_route.clone() {
            self.completion(route, journal)
                .complete(crate::completion::Ending::ClientAborted);
        }
    }
}

/// Whose request it is, saying so when a trusted proxy names nobody r7 can make out.
fn client_address(rt: &Runtime, ex: &Exchange) -> RemoteInfo {
    let remote = rt.settings.resolver.resolve(Some(ex.peer.ip()), &ex.headers);
    if remote.address.is_none() {
        static NAMELESS: Paced = Paced::new();
        if let Some(left_out) = NAMELESS.due() {
            tracing::warn!(
                "The trusted proxy {} names a client whose address r7 cannot read in X-Forwarded-For or X-Real-IP: \
                 no RemoteAddr matches the request{left_out}",
                remote::format(ex.peer.ip())
            );
        }
    }
    remote
}

/// `GatewayPipeline.handle`.
async fn pipeline(rt: &Runtime, ex: &mut Exchange) -> Response<RtBody> {
    if let Some(status) = refused_transfer_encoding(&ex.headers) {
        ex.close_after = true;
        return refuse_unrouted(
            rt,
            ex,
            status,
            UNSUPPORTED_TRANSFER_ENCODING,
            UnroutedReason::TransferEncoding,
        )
        .await;
    }
    if ex.method.as_str().eq_ignore_ascii_case("TRACE") {
        return refuse_unrouted(rt, ex, 501, TRACE_NOT_SUPPORTED, UnroutedReason::Trace).await;
    }
    if paths::check(&ex.decoded_path).is_some() {
        return refuse_unrouted(rt, ex, 400, AMBIGUOUS_PATH, UnroutedReason::AmbiguousPath).await;
    }
    ex.remote = Some(client_address(rt, ex));
    // A predicate that is not r7's own can panic. It only reads, so nothing is left half done
    // No route is for CONNECT, whose target is no path: r7 is not a forward proxy
    let found = if ex.method == http::Method::CONNECT {
        Ok(Ok(None))
    } else {
        std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| rt.routes.find(&ex.view())))
    };
    let Ok(found) = found else {
        return refuse_unrouted(rt, ex, 500, UNEXPECTED_ERROR, UnroutedReason::Failed).await;
    };
    let route = match found {
        Ok(Some(route)) => route,
        Ok(None) => {
            rt.shared.metrics.unrouted_request();
            return refuse_unrouted(rt, ex, 404, NO_ROUTE, UnroutedReason::NoRoute).await;
        }
        Err(OverBudget) => {
            say_over_budget(format_args!("Request refused before it had a route"));
            return refuse_unrouted(rt, ex, 500, REGEX_BUDGET_EXCEEDED, UnroutedReason::RegexBudget).await;
        }
    };
    ex.matched = Some(route.clone());
    if let Some(refused) = ex.open(rt, &route, None).await {
        return refused;
    }
    let mut route = route;
    let mut start = 0;
    loop {
        // From here on the exchange can be cut off while it waits: this route's rules apply then too
        ex.response_route = Some(route.clone());
        if let Some(filter) = request_filters(ex, &route, start).await {
            return short_circuit(ex, &route, Some(filter));
        }
        match continue_upstream(rt, ex, &route).await {
            Next::Done(response) => return response,
            Next::Fallback(fallback) => {
                if let Some(recording) = &mut ex.recording {
                    recording.attributes.set(FALLBACK_KEY, fallback.id.as_str());
                }
                // Told to the started filters that judge upstream health (`onFallback`)
                for filter in fallback.client_request.iter().take(fallback.started_client_request) {
                    if matches!(filter.as_ref(), RtFilter::CircuitBreaker(_)) {
                        ex.mark(filter).fell_back = true;
                    }
                }
                start = fallback.started_client_request;
                route = fallback;
            }
        }
    }
}

/// `GatewayPipeline.refuseBeforeRouting`: with an `unrouted` section, answered and journaled
/// as a route's refusal is; otherwise answered directly, leaving no entry.
async fn refuse_unrouted(
    rt: &Runtime,
    ex: &mut Exchange,
    status: u16,
    body: &str,
    reason: UnroutedReason,
) -> Response<RtBody> {
    let Some(route) = rt.routes.unrouted.clone() else {
        return ex.send_own(status, body);
    };
    if ex.remote.is_none() {
        ex.remote = Some(client_address(rt, ex));
    }
    if let Some(refused) = ex.open(rt, &route, Some(reason)).await {
        return refused;
    }
    if let Some(recording) = &mut ex.recording {
        recording.attributes.set(UNROUTED_REASON_KEY, reason.config_name());
    }
    ex.short = Some(ShortCircuit::text(status, body.as_bytes()));
    short_circuit(ex, &route, None)
}

/// The client request filters from `start`; the name of the one that answered.
async fn request_filters(ex: &mut Exchange, route: &Route, start: usize) -> Option<&'static str> {
    for filter in route.client_request.iter().skip(start) {
        match filter.as_ref() {
            RtFilter::RequestSizeLimit { max } => {
                ex.body_limit = ex.body_limit.min(*max);
                if let Some(value) = ex.client_headers.first("Content-Length") {
                    match java_parse_long(value) {
                        Some(length) if length >= 0 => {
                            if length as u64 > *max {
                                ex.short = Some(ShortCircuit::text(413, b"Payload Too Large"));
                            }
                        }
                        _ => {
                            ex.short = Some(ShortCircuit::text(400, b"Bad Request: Malformed Content-Length"));
                        }
                    }
                }
            }
            RtFilter::ReturnResponse {
                status,
                content_type,
                body,
            } => {
                ex.short = Some(ShortCircuit::typed(*status, content_type, body));
            }
            RtFilter::Require {
                name,
                check,
                status,
                body,
            } => match required(ex, name, check) {
                Ok(true) => {}
                Ok(false) => ex.short = Some(ShortCircuit::text(*status, body)),
                Err(OverBudget) => refuse_regex_budget(ex),
            },
            RtFilter::Cors(cors) => cors_preflight(ex, cors),
            RtFilter::BasicAuth(auth) => {
                let values: Vec<String> = ex.client_headers.all("Authorization").map(str::to_owned).collect();
                let values: Vec<&str> = values.iter().map(String::as_str).collect();
                match auth.check(&values).await {
                    crate::basic_auth::Verdict::Accepted(user) => {
                        ex.identity = Some(Identity {
                            scheme: "basic",
                            issuer: None,
                            subject: user.clone(),
                            username: Some(user),
                        });
                        if !auth.forward_credentials {
                            ex.authorization_consumed = true;
                        }
                    }
                    crate::basic_auth::Verdict::Unauthorized => {
                        ex.short = Some(ShortCircuit {
                            status: 401,
                            headers: vec![
                                ("WWW-Authenticate", auth.challenge.clone()),
                                ("Content-Type", TEXT_PLAIN_UTF8.to_owned()),
                            ],
                            body: b"Unauthorized".to_vec(),
                        });
                    }
                    crate::basic_auth::Verdict::Busy => {
                        ex.short = Some(ShortCircuit {
                            status: 503,
                            headers: vec![
                                ("Retry-After", "1".to_owned()),
                                ("Content-Type", TEXT_PLAIN_UTF8.to_owned()),
                            ],
                            body: b"Service Unavailable: too many authentication attempts in progress".to_vec(),
                        });
                    }
                }
            }
            RtFilter::JwtAuth(auth) => {
                let values: Vec<String> = ex.client_headers.all("Authorization").map(str::to_owned).collect();
                let values: Vec<&str> = values.iter().map(String::as_str).collect();
                match auth.check(&values).await {
                    crate::jwt::Verdict::Accepted {
                        subject,
                        username,
                        claims,
                    } => {
                        ex.identity = Some(Identity {
                            scheme: "jwt",
                            issuer: claims.string("iss").map(str::to_owned),
                            subject,
                            username,
                        });
                        ex.jwt_claims = Some(claims);
                        if !auth.forward_credentials {
                            ex.authorization_consumed = true;
                        }
                    }
                    crate::jwt::Verdict::Unauthorized(challenge) => {
                        ex.short = Some(ShortCircuit {
                            status: 401,
                            headers: vec![
                                ("WWW-Authenticate", challenge.to_owned()),
                                ("Content-Type", TEXT_PLAIN_UTF8.to_owned()),
                            ],
                            body: b"Unauthorized".to_vec(),
                        });
                    }
                    crate::jwt::Verdict::Unavailable => {
                        ex.short = Some(ShortCircuit {
                            status: 503,
                            headers: vec![
                                ("Retry-After", "5".to_owned()),
                                ("Content-Type", TEXT_PLAIN_UTF8.to_owned()),
                            ],
                            body: b"Service Unavailable".to_vec(),
                        });
                    }
                }
            }
            RtFilter::ClientCredentials(auth) => {
                let values: Vec<String> = ex.client_headers.all("Authorization").map(str::to_owned).collect();
                let values: Vec<&str> = values.iter().map(String::as_str).collect();
                match auth.check(&values).await {
                    crate::client_credentials::Verdict::Accepted(token) => {
                        ex.identity = Some(Identity {
                            scheme: crate::client_credentials::IDENTITY_SCHEME,
                            issuer: token.issuer,
                            subject: token.subject,
                            username: Some(token.username),
                        });
                        ex.access_token = Some(token.value);
                        // The client's secret is never forwarded: the token replaces it
                        ex.authorization_consumed = true;
                    }
                    crate::client_credentials::Verdict::Unauthorized => {
                        ex.short = Some(ShortCircuit {
                            status: 401,
                            headers: vec![
                                ("WWW-Authenticate", auth.challenge.clone()),
                                ("Content-Type", TEXT_PLAIN_UTF8.to_owned()),
                            ],
                            body: b"Unauthorized".to_vec(),
                        });
                    }
                    crate::client_credentials::Verdict::Unavailable => {
                        ex.short = Some(ShortCircuit {
                            status: 503,
                            headers: vec![
                                ("Retry-After", "1".to_owned()),
                                ("Content-Type", TEXT_PLAIN_UTF8.to_owned()),
                            ],
                            body: b"Service Unavailable".to_vec(),
                        });
                    }
                }
            }
            RtFilter::Extension(extension) => {
                let limit = ex.body_limit;
                let answer = extension.on_client_request(&mut ClientRequest(ex)).await.err();
                if ex.body_limit < limit
                    && let Some(length) = ex.client_headers.first("Content-Length").and_then(java_parse_long)
                    && u64::try_from(length).is_ok_and(|length| length > ex.body_limit)
                {
                    // Known to be too long: refused before anything answers without reading it, this
                    // filter included
                    ex.short = Some(ShortCircuit::text(413, b"Payload Too Large"));
                } else if let Some(answer) = answer {
                    answer.give(ex);
                }
            }
            RtFilter::SimpleMetrics(metrics) => {
                if let Some(matched) = &ex.matched {
                    matched.counters(metrics).request_started();
                    ex.counted.push(Arc::as_ptr(filter) as usize);
                }
            }
            RtFilter::CircuitBreaker(breaker) => match breaker.admit() {
                crate::breaker::Admit::Pass => {}
                crate::breaker::Admit::Probe(probe) => ex.mark(filter).probe = Some(probe),
                crate::breaker::Admit::Reject => {
                    ex.mark(filter).rejected = true;
                    ex.short = Some(ShortCircuit::text(503, b"Service Unavailable - Circuit Open"));
                }
            },
            RtFilter::RateLimiter(limiter) => {
                let key = match &ex.rate_limit_key {
                    Some(key) => key.clone(),
                    None => limiter.client_key(ex.remote.as_ref().and_then(|r| r.address)),
                };
                let probe = limiter.try_consume(&key);
                ex.rate_remaining.push((Arc::as_ptr(filter) as usize, probe.remaining));
                if !probe.consumed {
                    let wait_seconds = probe.wait_nanos.div_ceil(1_000_000_000).max(1);
                    ex.short = Some(ShortCircuit {
                        status: 429,
                        headers: vec![
                            ("Content-Type", TEXT_PLAIN_UTF8.to_owned()),
                            ("Retry-After", wait_seconds.to_string()),
                            ("X-RateLimit-Limit", limiter.capacity.to_string()),
                            ("X-RateLimit-Remaining", "0".to_owned()),
                        ],
                        body: b"Rate limit exceeded".to_vec(),
                    });
                }
            }
            RtFilter::TemplateRedirect {
                source,
                target,
                parts,
                status,
            } => {
                if let Err(OverBudget) = template_redirect(ex, source.as_ref(), target, parts, *status) {
                    refuse_regex_budget(ex);
                }
            }
            _ => {}
        }
        if ex.short.is_some() {
            return Some(filter.name());
        }
    }
    None
}

/// `GatewayPipeline.shortCircuit`: `filter` is the one that answered, none when r7 did.
fn short_circuit(ex: &mut Exchange, route: &Arc<Route>, filter: Option<&'static str>) -> Response<RtBody> {
    if let Some(recording) = &mut ex.recording {
        recording.short_circuit = filter;
    }
    let Some(short) = ex.short.as_ref() else {
        return ex.finish(body::empty());
    };
    ex.status = short.status;
    for (name, value) in &short.headers {
        ex.response.set(name, value.as_str());
    }
    let content = short.body.clone();
    ex.response_route = Some(route.clone());
    ex.finish(body::full(content))
}

/// `refuseRegexBudget`: a deliberate refusal, answered as a short-circuit.
fn refuse_regex_budget(ex: &mut Exchange) {
    say_over_budget(format_args!("Request {} refused", ex.request_id));
    ex.short = Some(ShortCircuit::text(500, REGEX_BUDGET_EXCEEDED.as_bytes()));
}

fn say_over_budget(refused: std::fmt::Arguments<'_>) {
    static OVER_BUDGET: Paced = Paced::new();
    if let Some(left_out) = OVER_BUDGET.due() {
        tracing::warn!("{refused}: a regular expression took too long on it{left_out}");
    }
}

/// Whether the client's request has what a `Require*` filter requires.
fn required(ex: &Exchange, name: &str, check: &Required) -> Result<bool, OverBudget> {
    let headers = &ex.client_headers;
    Ok(match check {
        Required::Cookie => params::cookie(&params::cookies(headers), name).is_some(),
        Required::QueryParameter => ex.client_query.get_first(name).is_some(),
        Required::RequestHeader => headers.first(name).is_some(),
        Required::MatchCookie(pattern) => matching::cookies_match(headers, name, pattern)?,
        Required::MatchQueryParameter(pattern) => matching::all_match(ex.client_query.get_all(name), pattern)?,
        Required::MatchRequestHeader(pattern) => matching::all_match(headers.all(name), pattern)?,
    })
}

/// `CorsFactory.GF.onClientRequest`: a preflight is answered here.
fn cors_preflight(ex: &mut Exchange, cors: &filters::Cors) {
    if ex.method.as_str() != "OPTIONS" {
        return;
    }
    let Some(origin) = ex.client_headers.first("Origin") else {
        return;
    };
    if ex.client_headers.first("Access-Control-Request-Method").is_none() {
        return;
    }
    let mut headers = Vec::new();
    if cors.is_allowed(origin) {
        let allowed = if cors.any_origin { "*" } else { origin };
        headers.push(("Access-Control-Allow-Origin", allowed.to_owned()));
        if let Some(methods) = &cors.allowed_methods {
            headers.push(("Access-Control-Allow-Methods", methods.clone()));
        }
        if let Some(allowed) = &cors.allowed_headers {
            headers.push(("Access-Control-Allow-Headers", allowed.clone()));
        }
        headers.push(("Access-Control-Max-Age", cors.max_age.clone()));
        if cors.allow_credentials {
            headers.push(("Access-Control-Allow-Credentials", "true".to_owned()));
        }
    }
    ex.short = Some(ShortCircuit {
        status: 204,
        headers,
        body: Vec::new(),
    });
}

/// `CorsFactory.GF.onClientResponse`.
fn cors_response(client: &Headers, response: &mut Headers, cors: &filters::Cors) {
    if !cors.any_origin && !response.all("Vary").any(names_origin_or_any) {
        response.add("Vary", "Origin");
    }
    let Some(origin) = client.first("Origin") else {
        return;
    };
    if cors.is_allowed(origin) {
        let allowed = if cors.any_origin { "*" } else { origin };
        response.set("Access-Control-Allow-Origin", allowed);
        if cors.allow_credentials {
            response.set("Access-Control-Allow-Credentials", "true");
        } else {
            response.remove("Access-Control-Allow-Credentials");
        }
    } else {
        response.remove("Access-Control-Allow-Origin");
        response.remove("Access-Control-Allow-Credentials");
    }
}

/// `CorsFactory.namesOriginOrAny`: a `Vary` line that lists `*` or `Origin`.
fn names_origin_or_any(line: &str) -> bool {
    line.split(',')
        .map(|token| token.trim_matches([' ', '\t']))
        .any(|token| token == "*" || token.eq_ignore_ascii_case("Origin"))
}

enum Rewrite {
    Unchanged,
    Path(String),
    MissingValue,
}

/// `RewritePathFactory.GF.onUpstreamRequest`: the decoded path to send, after the query it sets.
fn rewrite_path(
    ex: &mut Exchange,
    regexp: &filters::Search,
    parts: &[Part],
    sets_query: bool,
) -> Result<Rewrite, OverBudget> {
    let path = ex.decoded_path.clone();
    if sets_query {
        let Some(found) = regexp.captures(&path)? else {
            return Ok(Rewrite::Unchanged);
        };
        return Ok(rewrite_with_query(ex, &found, parts, &path));
    }
    let all = regexp.captures_all(&path)?;
    if all.is_empty() {
        return Ok(Rewrite::Unchanged);
    }
    let mut out = String::with_capacity(path.len() * 2);
    let mut last = 0;
    for found in &all {
        let whole = found.get(0).map_or(last..last, |m| m.range());
        out.push_str(&path[last..whole.start]);
        for part in parts {
            match part {
                Part::Literal(text, _) => out.push_str(text),
                Part::Query(name, _) => match filters::query_value(ex.client_query.get_all(name)) {
                    Some(value) => out.push_str(value),
                    None => return Ok(Rewrite::MissingValue),
                },
                Part::Group(group, _) => out.push_str(found.get(*group).map_or("", |m| m.as_str())),
                Part::QueryStart | Part::Data(_) => {}
            }
        }
        last = whole.end;
    }
    out.push_str(&path[last..]);
    Ok(Rewrite::Path(out))
}

/// `RewritePathFactory.GF.rewriteWithQuery`: the template's query replaces the parameters it
/// names; what follows the match goes into its last value.
fn rewrite_with_query(ex: &mut Exchange, found: &filters::Found<'_>, parts: &[Part], path: &str) -> Rewrite {
    let whole = found.get(0).map_or(0..0, |m| m.range());
    let mut new_path = path[..whole.start].to_owned();
    let mut query = QueryBuilder::default();
    let mut in_query = false;
    for part in parts {
        let text = match part {
            Part::QueryStart => {
                in_query = true;
                continue;
            }
            Part::Data(c) => {
                query.data(&c.to_string());
                continue;
            }
            Part::Literal(text, _) => {
                if in_query {
                    query.syntax(text);
                } else {
                    new_path.push_str(text);
                }
                continue;
            }
            Part::Query(name, _) => match filters::query_value(ex.client_query.get_all(name)) {
                Some(value) => Some(value.to_owned()),
                None => return Rewrite::MissingValue,
            },
            Part::Group(group, _) => found.get(*group).map(|m| m.as_str().to_owned()),
        };
        if let Some(text) = text {
            if in_query {
                query.data(&text);
            } else {
                new_path.push_str(&text);
            }
        }
    }
    query.data(&path[whole.end..]);
    let mut written = std::collections::HashSet::new();
    for (name, value) in query.pairs() {
        if written.insert(name.clone()) {
            ex.query.set(&name, &value);
        } else {
            ex.query.add(&name, &value);
        }
    }
    Rewrite::Path(new_path)
}

/// `RewritePathFactory.QueryBuilder`.
#[derive(Default)]
struct QueryBuilder {
    pairs: Vec<(String, String)>,
    name: String,
    value: String,
    in_value: bool,
}

impl QueryBuilder {
    fn syntax(&mut self, text: &str) {
        for c in text.chars() {
            if c == '&' {
                self.end_pair();
            } else if c == '=' && !self.in_value {
                self.in_value = true;
            } else if self.in_value {
                self.value.push(c);
            } else {
                self.name.push(c);
            }
        }
    }

    fn data(&mut self, text: &str) {
        if self.in_value {
            self.value.push_str(text);
        } else {
            self.name.push_str(text);
        }
    }

    fn end_pair(&mut self) {
        self.pairs
            .push((std::mem::take(&mut self.name), std::mem::take(&mut self.value)));
        self.in_value = false;
    }

    fn pairs(mut self) -> Vec<(String, String)> {
        self.end_pair();
        self.pairs
    }
}

/// `TemplateRedirectFactory.GF.onClientRequest`.
fn template_redirect(
    ex: &mut Exchange,
    source: Option<&filters::Search>,
    target: &str,
    parts: &[Part],
    status: u16,
) -> Result<(), OverBudget> {
    let path = ex.decoded_path.clone();
    let found = match source {
        Some(source) => match source.captures(&path)? {
            Some(found) => Some(found),
            None => return Ok(()),
        },
        None => None,
    };
    let mut raw = String::with_capacity(path.len() + target.len());
    let mut encoded = String::with_capacity(path.len() + target.len());
    let whole = found.as_ref().and_then(|f| f.get(0)).map(|m| m.range());
    if let Some(whole) = &whole {
        raw.push_str(&path[..whole.start]);
        encoded.push_str(&encode_path(&path[..whole.start]));
    }
    let encode = |component: Component, text: &str| match component {
        Component::Path => encode_path(text),
        Component::QueryOrFragment => filters::encode_query_value(text),
    };
    let mut last = Component::Path;
    for part in parts {
        match part {
            Part::Literal(text, component) => {
                raw.push_str(text);
                encoded.push_str(text);
                last = *component;
            }
            Part::Query(name, component) => {
                let Some(value) = filters::query_value(ex.client_query.get_all(name)) else {
                    ex.short = Some(ShortCircuit::text(400, INVALID_REDIRECT));
                    return Ok(());
                };
                raw.push_str(value);
                encoded.push_str(&encode(*component, value));
                last = *component;
            }
            Part::Group(group, component) => {
                if let Some(captured) = found.as_ref().and_then(|f| f.get(*group)) {
                    raw.push_str(captured.as_str());
                    encoded.push_str(&encode(*component, captured.as_str()));
                }
                last = *component;
            }
            Part::QueryStart | Part::Data(_) => {}
        }
    }
    if let Some(whole) = &whole {
        raw.push_str(&path[whole.end..]);
        encoded.push_str(&encode(last, &path[whole.end..]));
    }
    let decoded = raw.trim_matches([' ', '\t', '\n', '\u{c}', '\r']);
    let safe = encoded.chars().all(|c| c as u32 <= 0xFF && c >= ' ' && c != '\u{7f}');
    if !stays_on_template_origin(target, decoded) || !safe || !stays_on_template_origin(target, &encoded) {
        ex.short = Some(ShortCircuit::text(400, INVALID_REDIRECT));
        return Ok(());
    }
    ex.short = Some(ShortCircuit {
        status,
        headers: vec![("Location", encoded)],
        body: Vec::new(),
    });
    Ok(())
}

enum Next {
    Done(Response<RtBody>),
    Fallback(Arc<Route>),
}

async fn continue_upstream(rt: &Runtime, ex: &mut Exchange, route: &Arc<Route>) -> Next {
    if let Some(upstream) = &route.upstream
        && !upstream.has_available_targets()
    {
        if let Some(fallback) = rt.routes.fallback_of_route(route) {
            return Next::Fallback(fallback);
        }
        ex.response_route = Some(route.clone());
        return Next::Done(ex.send_own(503, NO_UPSTREAM_AVAILABLE));
    }
    // Before any upstream filter, so whatever a filter sets afterwards stays
    if ex.authorization_consumed {
        ex.headers.remove("Authorization");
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
            RtFilter::AddQueryParameter { name, value } => ex.query.add(name, value),
            RtFilter::SetQueryParameter { name, value } => ex.query.set(name, value),
            RtFilter::RemoveQueryParameter { name } => ex.query.remove(name),
            RtFilter::SetRequestCookie { name, value } => params::set_cookie(&mut ex.headers, name, value),
            RtFilter::RemoveRequestCookie { name } => params::remove_cookie(&mut ex.headers, name),
            RtFilter::InjectBasicAuth { header } => ex.headers.set("Authorization", header.as_str()),
            RtFilter::JwtAuth(auth) => auth.on_upstream_request(&mut ex.headers, ex.jwt_claims.as_deref()),
            // The client's own Authorization is already gone (it was consumed), so this sets the
            // only one the upstream sees
            RtFilter::ClientCredentials(_) => {
                if let Some(token) = &ex.access_token {
                    ex.headers.set("Authorization", format!("Bearer {token}").as_str());
                }
            }
            RtFilter::Extension(extension) => {
                if let Err(answer) = extension.on_upstream_request(&mut UpstreamRequest(ex)).await {
                    answer.give(ex);
                }
            }
            RtFilter::StaticContent(content) => return Next::Done(serve_static(ex, route, content.clone()).await),
            RtFilter::AddCorrelationId { trust_incoming } => {
                let resolved = match ex.headers.first(X_CORRELATION_ID) {
                    Some(incoming) if *trust_incoming => incoming.to_owned(),
                    _ => ex.request_id.clone(),
                };
                ex.headers.set(X_CORRELATION_ID, resolved.as_str());
                ex.correlation_id = Some(resolved);
            }
            RtFilter::RewritePath {
                regexp,
                parts,
                sets_query,
            } => match rewrite_path(ex, regexp, parts, *sets_query) {
                Ok(Rewrite::Unchanged) => {}
                // The path guard refused these in the client's path, so they are a query value's
                Ok(Rewrite::Path(path)) if path.chars().any(|c| c < ' ' || c == '\u{7f}') => {
                    ex.short = Some(ShortCircuit::text(400, CONTROL_IN_QUERY_VALUE));
                }
                Ok(Rewrite::Path(path)) => ex.upstream_uri = Some(encode_path(&path)),
                Ok(Rewrite::MissingValue) => ex.short = Some(ShortCircuit::text(400, MISSING_QUERY_VALUE)),
                Err(OverBudget) => refuse_regex_budget(ex),
            },
            _ => {}
        }
        if ex.short.is_some() {
            return Next::Done(short_circuit(ex, route, Some(filter.name())));
        }
    }
    if let Some(uri) = &ex.upstream_uri {
        let path = uri.split('?').next().unwrap_or_default();
        if paths::check(&paths::decode(path)).is_some() {
            ex.short = Some(ShortCircuit::text(400, AMBIGUOUS_PATH.as_bytes()));
            return Next::Done(short_circuit(ex, route, None));
        }
    }
    Next::Done(match &route.upstream {
        None => {
            static UNANSWERED: Paced = Paced::new();
            if let Some(left_out) = UNANSWERED.due() {
                tracing::error!(
                    "Request {}: route '{}' has no upstream and no filter answered the request{left_out}",
                    ex.request_id,
                    route.id
                );
            }
            ex.fault(route)
        }
        Some(upstream) => match relay(ex, upstream).await {
            Ok(response) => response,
            Err((status, message)) => {
                // A full local pool means the upstream was never asked; r7's own refusals are not
                // the upstream's failure either
                ex.upstream_failed = status >= 500
                    && message != "Upstream busy"
                    && message != NOT_RECORDED
                    && message != "WebSocket tunnelling is not supported by this server";
                ex.own_answer = true;
                ex.send_own(status, message)
            }
        },
    })
}

/// `StaticContent` short-circuits with 200, and the server answers from the files
/// (`serveStatic`): its own status and headers are what the response filters then see.
async fn serve_static(
    ex: &mut Exchange,
    route: &Arc<Route>,
    content: Arc<crate::static_files::StaticContent>,
) -> Response<RtBody> {
    use crate::static_files::{AnswerBody, FileBody, Request};
    let path = match &ex.upstream_uri {
        Some(uri) => paths::decode(uri.split('?').next().unwrap_or_default()),
        None => ex.decoded_path.clone(),
    };
    let client_target = if ex.client_query.raw().is_empty() {
        ex.raw_path.clone()
    } else {
        format!("{}?{}", ex.raw_path, ex.client_query.raw())
    };
    let method = ex.method.as_str().to_owned();
    let headers = ex.headers.clone();
    let answer = tokio::task::spawn_blocking(move || {
        content.serve(&Request {
            method: &method,
            path: &path,
            client_target,
            headers: &headers,
        })
    })
    .await;
    let Ok(answer) = answer else {
        return ex.fault(route);
    };
    ex.short = Some(ShortCircuit {
        status: 200,
        headers: Vec::new(),
        body: Vec::new(),
    });
    ex.served_static = true;
    if let Some(recording) = &mut ex.recording {
        recording.short_circuit = Some("StaticContent");
    }
    ex.status = answer.status;
    for (name, value) in answer.headers {
        ex.response.set(name, value);
    }
    ex.response_route = Some(route.clone());
    match answer.body {
        AnswerBody::Empty => ex.finish(body::empty()),
        AnswerBody::Bytes(bytes) => ex.finish(body::full(bytes)),
        AnswerBody::File { head_only: true, .. } => ex.finish(body::empty()),
        AnswerBody::File {
            file, offset, length, ..
        } => ex.finish(FileBody::body(file, offset, length)),
    }
}

type Failed = (u16, &'static str);

/// `UpstreamRelay.relay`.
async fn relay(ex: &mut Exchange, upstream: &Upstream) -> Result<Response<RtBody>, Failed> {
    ex.proxy_started = Some(Instant::now());
    let Some(mut target) = upstream.pick() else {
        return Err((503, "No upstream available"));
    };
    let options = &upstream.options;
    let deadline = Instant::now() + options.max_request_time;
    if ex.headers.contains("Content-Length") {
        upstream::request_content_length(&ex.headers).map_err(|_| (400, "Bad request"))?;
    }
    let outcome = ClientOutcome::default();
    ex.client_body = ex.has_body.then(|| outcome.clone());
    let mut client_body = if ex.has_body {
        ex.body.take().map(|b| {
            let recorder = ex.recording.as_ref().map(|r| r.recorder.clone());
            ClientBody::new(b, ex.body_limit, outcome.clone(), recorder).boxed()
        })
    } else {
        None
    };
    let mut tries_left = upstream.target_count().max(1);
    loop {
        if let Some(recording) = &mut ex.recording {
            recording.targets.push(target.uri.clone());
        }
        match exchange_with(ex, upstream, &target, &mut client_body, &outcome, deadline).await {
            Attempt::Done(response) => return Ok(response),
            Attempt::Failed(failed) => return Err(failed),
            Attempt::ConnectFailed => {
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

enum Attempt {
    Done(Response<RtBody>),
    ConnectFailed,
    Failed(Failed),
}

/// What the client hears when the exchange failed: the client's own body first.
fn failure(outcome: &ClientOutcome, deadline: Instant) -> Failed {
    match outcome.get() {
        ClientFailure::TooLarge => (413, "Request body too large"),
        ClientFailure::Bad => (400, "Bad request"),
        ClientFailure::Unrecorded => (500, NOT_RECORDED),
        ClientFailure::None if Instant::now() >= deadline => (504, "Upstream timed out"),
        ClientFailure::None => (502, "Upstream failed"),
    }
}

/// The target an upstream request names: the target URL's path, then `forward_target`.
fn upstream_path(target: &Target, forward_target: String) -> String {
    if target.address.base_path.is_empty() {
        forward_target
    } else {
        format!("{}{forward_target}", target.address.base_path)
    }
}

fn upstream_request(ex: &Exchange, path: String, headers: Headers, body: RtBody) -> Option<Request<RtBody>> {
    let mut request = Request::new(body);
    *request.method_mut() = ex.method.clone();
    *request.uri_mut() = http::Uri::try_from(path).ok()?;
    headers.into_map(request.headers_mut(), |_| false).then_some(request)
}

/// The fields an upstream is sent for this exchange; `None` when they cannot be sent.
fn forward_headers(ex: &Exchange, target: &Target, preserve_host: bool, forward_target: &str) -> Option<Headers> {
    upstream::request_headers(
        target,
        preserve_host,
        &Forward {
            method: ex.method.as_str(),
            target: forward_target,
            headers: &ex.headers,
            forwarded_for: &ex.peer_forwarded,
            forwarded_proto: "http",
        },
    )
}

const NO_HEAD_IN_TIME: &str = "no response head within read_timeout, or max_request_time";

async fn exchange_with(
    ex: &mut Exchange,
    upstream: &Upstream,
    target: &Arc<Target>,
    client_body: &mut Option<RtBody>,
    outcome: &ClientOutcome,
    deadline: Instant,
) -> Attempt {
    let options = &upstream.options;
    let forward_target = ex.forward_target(&target.address.base_path);
    let Some(headers) = forward_headers(ex, target, options.preserve_host, &forward_target) else {
        return Attempt::Failed((400, "Bad request"));
    };
    if let Some(recording) = &mut ex.recording {
        let line = line_bytes(&[
            ex.method.as_str(),
            " ",
            &target.address.base_path,
            &forward_target,
            " HTTP/1.1",
        ]);
        recording.sent = Some((line, headers.clone()));
    }
    let permit = match target.acquire_slot(deadline).await {
        Ok(permit) => permit,
        Err(reason) => {
            target.failed(&ex.request_id, reason);
            return Attempt::Failed((503, "Upstream busy"));
        }
    };
    let mut conn = match target.acquire(options, deadline).await {
        Ok(conn) => conn,
        Err(ConnectError::Failed(reason)) => {
            target.failed(&ex.request_id, reason);
            return Attempt::ConnectFailed;
        }
        Err(ConnectError::Other(reason)) => {
            target.failed(&ex.request_id, reason);
            return Attempt::Failed((502, "Upstream failed"));
        }
    };
    let has_body = client_body.is_some();
    let body = client_body.take().unwrap_or_else(body::empty);
    let Some(request) = upstream_request(ex, upstream_path(target, forward_target), headers, body) else {
        return Attempt::Failed((400, "Bad request"));
    };
    let read_timeout = options.read_timeout;
    let sent = await_head(
        conn.sender.try_send_request(request),
        outcome,
        has_body,
        read_timeout,
        deadline,
    )
    .await;
    let mut response = match sent {
        Err(()) => {
            target.failed(&ex.request_id, NO_HEAD_IN_TIME);
            return Attempt::Failed((504, "Upstream timed out"));
        }
        Ok(Ok(response)) => response,
        Ok(Err(mut error)) => {
            // A pooled connection the upstream had closed: sent again on a new one when it
            // never left, or when it carries no body and may be repeated
            let unsent = error.take_message();
            let again = conn.reused
                && upstream::is_closed(error.error())
                && (unsent.is_some() || (!has_body && upstream::is_idempotent(ex.method.as_str())))
                && outcome.get() == ClientFailure::None;
            if !again {
                if outcome.get() == ClientFailure::None {
                    target.failed(&ex.request_id, upstream::Reason(error.error()));
                }
                return Attempt::Failed(failure(outcome, deadline));
            }
            let request = match unsent {
                Some(request) => request,
                // The first request went to hyper with its fields: made again, as they were
                None => {
                    let forward_target = ex.forward_target(&target.address.base_path);
                    let request =
                        forward_headers(ex, target, options.preserve_host, &forward_target).and_then(|headers| {
                            upstream_request(ex, upstream_path(target, forward_target), headers, body::empty())
                        });
                    match request {
                        Some(request) => request,
                        None => return Attempt::Failed((400, "Bad request")),
                    }
                }
            };
            conn = match target.connect(options, deadline).await {
                Ok(conn) => conn,
                Err(ConnectError::Failed(reason)) => {
                    target.failed(&ex.request_id, reason);
                    return Attempt::Failed(failure(outcome, deadline));
                }
                Err(ConnectError::Other(reason)) => {
                    target.failed(&ex.request_id, reason);
                    return Attempt::Failed(failure(outcome, deadline));
                }
            };
            match await_head(
                conn.sender.send_request(request),
                outcome,
                has_body,
                read_timeout,
                deadline,
            )
            .await
            {
                Err(()) => {
                    target.failed(&ex.request_id, NO_HEAD_IN_TIME);
                    return Attempt::Failed((504, "Upstream timed out"));
                }
                Ok(Ok(response)) => response,
                Ok(Err(error)) => {
                    if outcome.get() == ClientFailure::None {
                        target.failed(&ex.request_id, upstream::Reason(&error));
                    }
                    return Attempt::Failed(failure(outcome, deadline));
                }
            }
        }
    };
    let status = response.status().as_u16();
    let head = match upstream::response_head(status, std::mem::take(response.headers_mut())) {
        Ok(head) => head,
        Err(reason) => {
            target.failed(&ex.request_id, reason);
            return Attempt::Failed((502, "Upstream failed"));
        }
    };
    ex.upstream_head = Some((ex.proxy_started.map(|s| s.elapsed()).unwrap_or_default(), status));
    if status == 101 {
        // Kept in case r7 refuses the switch and answers in its place
        if let Some(recording) = &mut ex.recording {
            recording.upstream = Some((status, head.relayed.clone(), false));
        }
        return switch_protocols(ex, response, head, permit);
    }
    ex.status = status;
    ex.relayed = true;
    if ex.response.is_empty() {
        ex.response = head.relayed;
    } else {
        ex.response.extend_from(&head.relayed, |_| true);
    }
    // An upstream that refused an upgrade may still read what follows on the connection as the
    // other protocol's: no later request goes there
    let lease = target.lease(conn.sender, permit, !ex.headers.contains("Upgrade"));
    let upstream_body = UpstreamBody::new(response.into_body(), options.read_timeout, lease);
    let no_body = ex.method.as_str().eq_ignore_ascii_case("HEAD") || status == 204 || status == 304;
    if no_body {
        drop(upstream_body);
        match head.content_length {
            // What a GET would have sent, which is often what a HEAD is asked for
            Some(length) => ex.response.set_fixed(&CONTENT_LENGTH, http::HeaderValue::from(length)),
            None => ex.length_unknown = true,
        }
        return Attempt::Done(ex.finish(body::empty()));
    }
    if status == 205 {
        // Reset Content carries no content, whatever the upstream sent
        drop(upstream_body);
        ex.response.set("Content-Length", "0");
        return Attempt::Done(ex.finish(body::empty()));
    }
    if let Some(length) = head.content_length {
        ex.response.set_fixed(&CONTENT_LENGTH, http::HeaderValue::from(length));
    }
    let mut response = ex.finish(upstream_body.boxed());
    if ex.method.as_str().eq_ignore_ascii_case("HEAD") || matches!(ex.status, 100..=199 | 204 | 304) {
        // A response filter made it bodiless: the client gets no body, but the upstream's is read
        // to its end before the answer goes, as Java does, so the exchange is judged on it (and
        // the connection can be used again) before the client's next request
        let suppressed = std::mem::replace(response.body_mut(), body::empty());
        crate::completion::drain(suppressed).await;
    }
    Attempt::Done(response)
}

/// The wait for the response head: until `deadline` (`max_request_time`), and no longer than
/// `read_timeout` once the request has gone out whole, as Java's read of the head is bounded.
/// While the client's body is still being sent upstream, the read timeout does not run.
async fn await_head<F: std::future::Future>(
    exchange: F,
    outcome: &ClientOutcome,
    has_body: bool,
    read_timeout: std::time::Duration,
    deadline: Instant,
) -> Result<F::Output, ()> {
    let started = Instant::now();
    tokio::pin!(exchange);
    loop {
        let now = Instant::now();
        if now >= deadline {
            return Err(());
        }
        let since = if has_body { outcome.sent_at() } else { Some(started) };
        let wake = match since {
            Some(since) if now.duration_since(since) >= read_timeout => return Err(()),
            Some(since) => since + read_timeout,
            None => now + read_timeout,
        };
        tokio::select! {
            output = &mut exchange => return Ok(output),
            () = tokio::time::sleep_until(wake.min(deadline).into()) => {}
        }
    }
}

/// `UpstreamRelay.switchProtocols`: the 101 relayed, then bytes copied both ways until either
/// side ends.
fn switch_protocols(
    ex: &mut Exchange,
    mut response: Response<Incoming>,
    head: upstream::ResponseHead,
    permit: tokio::sync::OwnedSemaphorePermit,
) -> Attempt {
    let Some(upgrade) = ex.headers.first("Upgrade").map(str::to_owned) else {
        return Attempt::Failed((502, "Upstream failed"));
    };
    // Only to what the client asked for (RFC 9110 §15.2.2)
    if head.upgrade.is_empty() || !head.upgrade.iter().all(|to| to.eq_ignore_ascii_case(&upgrade)) {
        return Attempt::Failed((502, "Upstream switched to a protocol nobody asked for"));
    }
    let Some((client_side, slot)) = ex.upgrade.take() else {
        return Attempt::Failed((502, "WebSocket tunnelling is not supported by this server"));
    };
    ex.status = 101;
    ex.upgraded = true;
    ex.relayed = true;
    ex.response.extend_from(&head.relayed, |_| true);
    ex.response.set("Upgrade", upgrade);
    ex.response.set("Connection", "Upgrade");
    let upstream_side = hyper::upgrade::on(&mut response);
    let idle = ex.idle_timeout;
    let answer = ex.finish(body::empty());
    if !ex.upgraded {
        // The switch cannot be recorded, and the client was told so instead
        return Attempt::Done(answer);
    }
    let tunnelled = ex.tunnelled.take().map(Tunnelled::new);
    let counted = std::mem::take(&mut ex.tunnels);
    tokio::spawn(async move {
        use crate::watch::Carried;
        // Both places count until the tunnel closes: the upstream's and the client's
        let _held = (permit, slot, counted);
        let uncounted = Default::default();
        let (from_client, to_client) = match &tunnelled {
            Some(t) => (&t.from_client, &t.to_client),
            None => (&uncounted, &uncounted),
        };
        let (Ok(client), Ok(upstream)) = tokio::join!(client_side, upstream_side) else {
            return;
        };
        let activity = crate::watch::Activity::new();
        let (client_read, client_write) = tokio::io::split(TokioIo::new(client));
        let (up_read, up_write) = tokio::io::split(TokioIo::new(upstream));
        tokio::select! {
            _ = crate::watch::pump(up_read, client_write, &activity, Carried::Written(to_client)) => {}
            _ = crate::watch::pump(client_read, up_write, &activity, Carried::Read(from_client)) => {}
            () = crate::watch::tunnel_idle(&activity, idle) => {}
        }
    });
    Attempt::Done(answer)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_line_is_its_pieces_as_journal_text() {
        assert_eq!(
            line_bytes(&["GET", " ", "/a", "?", "q=1", " HTTP/1.1"]),
            b"GET /a?q=1 HTTP/1.1"
        );
        assert_eq!(line_bytes(&[]), b"");
        // Not ASCII: one byte per UTF-16 unit, as text_bytes writes it
        assert_eq!(
            line_bytes(&["GET /caf\u{e9}", " HTTP/1.1"]),
            text_bytes("GET /caf\u{e9} HTTP/1.1")
        );
    }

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
    fn a_host_is_a_name_or_an_address_and_a_port() {
        for host in [
            "",
            "a",
            "api.example.com:8443",
            "a_b",
            "[::1]",
            "[::1]:80",
            "a:",
            "127.0.0.1",
            "%61",
            "[::ffff:127.0.0.1]",
            "[v1.a:b]:80",
        ] {
            assert!(host_ok(host.as_bytes()), "{host}");
        }
        for host in [
            "a b",
            "a/b",
            "u:p@a",
            "a:80x",
            "a?b",
            "a#b",
            "::1",
            "[::1",
            "a\u{e9}",
            "a\\b",
            "a:80:80",
            "[::1]a",
            ":80",
            "[]",
            "[a]",
            "[1:2:3]",
            ":80",
            "[127.0.0.1]",
            "[::1%25eth0]",
            "[v1.]",
            "[v.a]",
            "[vx.a]",
            "%",
            "%GG",
            "a%2",
        ] {
            assert!(!host_ok(host.as_bytes()), "{host}");
        }
    }

    #[test]
    fn longs_parse_as_java_parses_them() {
        assert_eq!(java_parse_long(" +5 "), Some(5));
        assert_eq!(java_parse_long("-1"), Some(-1));
        assert_eq!(java_parse_long("5, 5"), None);
        assert_eq!(java_parse_long("99999999999999999999"), None);
    }
}
