//! Filters and predicates of a user's own: the traits a crate implements, what each stage of an
//! exchange lets it read and change, and how r7 runs them. The stages are those of the Java API;
//! what a stage may not change, it has no method for.
//!
//! This is the plug-in API: its documentation is published as the `r7` crate's, so every public
//! item here carries a comment.
#![warn(missing_docs)]

use std::any::Any;
use std::future::Future;
use std::net::IpAddr;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

use r7_config::bind::bind_value;
use r7_config::validation::Validation;
use r7_config::yaml::Node;
use r7_core::extensions::{Extensions, FilterType, Instance, PredicateType};
use r7_core::filters::ALL_LEVELS;
pub use r7_core::filters::DeclarationLevel;
use serde::de::DeserializeOwned;

use super::{Exchange, ShortCircuit};
pub use crate::breaker::OutcomeKind as UpstreamOutcome;
use crate::completion::{Completion, Ending};
use crate::headers::Headers;
use crate::held;
use crate::matching::RequestView;
use crate::params;
use crate::recording::Identity;
pub use crate::report::{ComponentStatus, Health};
use crate::rules::ResponseView;
use crate::upstream;

/// A filter, by the name routes.yaml gives it. One is made for each place that declares it, and
/// again when the configuration is loaded anew; every request beneath that place shares it.
///
/// The stages run in the order here. A stage left out does nothing. The first two are `async`
/// and may wait for a database or another service. Every stage runs on the worker thread that
/// serves many other connections, so a stage must never block it: see "Never block a worker" in
/// `docs/extensibility.md`. A call that holds the thread 10 ms or longer is logged with the
/// filter's name. A panic in any of the first three answers the request with r7's own 500.
pub trait Filter: Send + Sync + Sized + 'static {
    /// Letters and digits, `BlockToken`.
    const NAME: &'static str;
    /// Where it may be declared: anywhere, unless its state belongs to one route.
    const LEVELS: &'static [DeclarationLevel] = ALL_LEVELS;

    /// The settings, as written under the name: a struct that derives `Deserialize`. A setting it
    /// does not have is refused, and so is a missing one that is not an `Option`.
    type Config: DeserializeOwned;

    /// Checks the settings and makes the filter. An `Err` refuses the configuration and is shown
    /// with the filter's place in the file. `r7 --validate-only` calls this too.
    fn new(config: Self::Config) -> Result<Self, String>;

    /// The line the management port shows. Never put a secret in it: of the settings themselves
    /// only the names are shown.
    fn summary(&self) -> String {
        Self::NAME.to_owned()
    }

    /// The request as the client sent it. `Err` answers the client, and nothing goes upstream.
    fn on_client_request(&self, exchange: &mut ClientRequest<'_>) -> impl Future<Output = Result<(), Answer>> + Send {
        let _ = exchange;
        std::future::ready(Ok(()))
    }

    /// The request r7 sends upstream, to change. `Err` answers the client instead.
    fn on_upstream_request(
        &self,
        exchange: &mut UpstreamRequest<'_>,
    ) -> impl Future<Output = Result<(), Answer>> + Send {
        let _ = exchange;
        std::future::ready(Ok(()))
    }

    /// The response the client gets, whoever made it, to change before it goes out.
    fn on_client_response(&self, exchange: &mut ClientResponse<'_>) {
        let _ = exchange;
    }

    /// Once the exchange is over: the response delivered, broken off, or its client gone.
    fn on_completed(&self, exchange: &Completed<'_>) {
        let _ = exchange;
    }

    /// The state an operator should see, on the dashboard and in the metrics. Asked every two
    /// seconds, never for a request.
    fn status(&self) -> Option<ComponentStatus> {
        None
    }
}

/// A condition on the request, by the name routes.yaml gives it. It may be tested more than once
/// for a request, so it has no side effects and always gives the same answer.
pub trait Predicate: Send + Sync + Sized + 'static {
    /// See [`Filter::NAME`].
    const NAME: &'static str;
    /// See [`Filter::Config`].
    type Config: DeserializeOwned;

    /// See [`Filter::new`].
    fn new(config: Self::Config) -> Result<Self, String>;

    /// See [`Filter::summary`].
    fn summary(&self) -> String {
        Self::NAME.to_owned()
    }

    /// Whether the request matches. Called on the worker thread for every request it is tested
    /// on, so it neither blocks nor waits.
    fn test(&self, request: &Request<'_>) -> bool;
}

/// A condition on a response, for the journal's `on_response` rules; otherwise as [`Predicate`].
pub trait ResponsePredicate: Send + Sync + Sized + 'static {
    /// See [`Filter::NAME`].
    const NAME: &'static str;
    /// See [`Filter::Config`].
    type Config: DeserializeOwned;

    /// See [`Filter::new`].
    fn new(config: Self::Config) -> Result<Self, String>;

    /// See [`Filter::summary`].
    fn summary(&self) -> String {
        Self::NAME.to_owned()
    }

    /// Whether the response matches, as [`Predicate::test`].
    fn test(&self, response: &Response<'_>) -> bool;
}

// --- What a stage is handed --------------------------------------------------------------------

/// The request as the client sent it. Header names compare without regard to case.
#[derive(Clone, Copy)]
pub struct Request<'a>(RequestView<'a>);

impl<'a> Request<'a> {
    pub(crate) fn new(view: RequestView<'a>) -> Self {
        Self(view)
    }

    /// `GET`, `POST`, as the client sent it.
    pub fn method(&self) -> &'a str {
        self.0.method
    }

    /// Decoded, without the query.
    pub fn path(&self) -> &'a str {
        self.0.path
    }

    /// The client's address, behind trusted proxies the one they name.
    pub fn remote_address(&self) -> Option<IpAddr> {
        self.0.remote
    }

    /// The first value.
    pub fn header(&self, name: &str) -> Option<&'a str> {
        self.0.headers.first(name)
    }

    /// Every value of the name, in the order they came.
    pub fn header_values(&self, name: &'a str) -> impl Iterator<Item = &'a str> + use<'a> {
        self.0.headers.all(name)
    }

    /// Every header as name and value. The values of one name keep the order they came in;
    /// the names may not.
    pub fn headers(&self) -> impl Iterator<Item = (&'a str, &'a str)> + use<'a> {
        self.0.headers.iter()
    }

    /// The first value, decoded.
    pub fn query(&self, name: &str) -> Option<&'a str> {
        self.0.query.get_first(name)
    }

    /// Every value of the query parameter, decoded, in the order they came.
    pub fn query_values(&self, name: &'a str) -> impl Iterator<Item = &'a str> + use<'a> {
        self.0.query.get_all(name)
    }

    /// The value of the cookie of that name in the `Cookie` header.
    pub fn cookie(&self, name: &str) -> Option<String> {
        params::cookie(&params::cookies(self.0.headers), name).map(str::to_owned)
    }
}

/// A response's status and headers.
#[derive(Clone, Copy)]
pub struct Response<'a> {
    status: u16,
    headers: &'a Headers,
}

impl<'a> Response<'a> {
    pub(crate) fn new(view: ResponseView<'a>) -> Self {
        Self {
            status: view.status,
            headers: view.headers,
        }
    }

    /// The status of the response the rule reads: the upstream's with `leg: upstream`, which a
    /// filter may since have changed for the client, otherwise the client's.
    pub fn status(&self) -> u16 {
        self.status
    }

    /// The first value. Header names compare without regard to case.
    pub fn header(&self, name: &str) -> Option<&'a str> {
        self.headers.first(name)
    }

    /// Every value of the name, in order.
    pub fn header_values(&self, name: &'a str) -> impl Iterator<Item = &'a str> + use<'a> {
        self.headers.all(name)
    }

    /// Every header as name and value, in order.
    pub fn headers(&self) -> impl Iterator<Item = (&'a str, &'a str)> + use<'a> {
        self.headers.iter()
    }
}

/// A filter's own answer to the client, returned as the `Err` of a request stage. Nothing goes
/// upstream; the response filters run on it, and the exchange is journaled as any other.
///
/// The body is held whole. For `HEAD`, give the body you would give `GET`: r7 sends its
/// `Content-Length` and no body, unless the status the response filters leave is 204, 205 or
/// 304, which have no length to send.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Answer {
    status: u16,
    headers: Vec<(String, String)>,
    body: Vec<u8>,
}

impl Answer {
    /// An answer with that status and no body.
    ///
    /// # Panics
    /// With a status that is not from 200 to 599, which answers the request with 500.
    pub fn new(status: u16) -> Self {
        assert_final(status);
        Self {
            status,
            headers: Vec::new(),
            body: Vec::new(),
        }
    }

    /// `text/plain; charset=utf-8`, as r7's own refusals are.
    pub fn text(status: u16, text: impl Into<String>) -> Self {
        Self::new(status).body(super::TEXT_PLAIN_UTF8, text.into())
    }

    /// Sets the body and its `Content-Type`, in place of any set before.
    pub fn body(mut self, content_type: &str, body: impl Into<Vec<u8>>) -> Self {
        self.headers
            .retain(|(name, _)| !name.eq_ignore_ascii_case("content-type"));
        let mut answer = self.header("Content-Type", content_type);
        answer.body = body.into();
        answer
    }

    /// Adds a header, after any of its name.
    ///
    /// # Panics
    /// With a name or value HTTP does not allow, or a header that frames the message, such as
    /// `Content-Length`, which answers the request with 500.
    pub fn header(mut self, name: &str, value: impl Into<String>) -> Self {
        let value = value.into();
        assert_field(name, &value);
        self.headers.push((name.to_owned(), value));
        self
    }

    pub(super) fn give(self, ex: &mut Exchange) {
        for (name, value) in self.headers {
            ex.response.add(name, value);
        }
        ex.short = Some(ShortCircuit {
            status: self.status,
            headers: Vec::new(),
            body: self.body,
        });
    }
}

/// The fields that say where a message ends and what the connection is: r7's own to write, since
/// a peer that is told otherwise reads one message as two, or waits for more of it.
fn assert_not_framing(name: &str) {
    assert!(
        !upstream::is_hop_by_hop(name),
        "the header '{name}' frames the message and is r7's own to set or remove"
    );
}

/// `Content_Length` is removed with `Content-Length`, so it is refused as that is.
fn assert_no_spelling_frames(name: &str) {
    assert_not_framing(&crate::headers::canonical_name(name));
}

/// Response splitting, or a field silently lost, is what an unchecked value would end in.
fn assert_field(name: &str, value: &str) {
    assert_not_framing(name);
    let ok = http::HeaderName::from_bytes(name.as_bytes()).is_ok()
        && upstream::latin1_bytes(value).is_some_and(|v| http::HeaderValue::from_bytes(&v).is_ok());
    // The value can be a secret
    assert!(
        ok,
        "the header '{}' has a name or value HTTP does not allow",
        name.escape_debug()
    );
}

fn assert_final(status: u16) {
    assert!(
        (200..=599).contains(&status),
        "{status} is not the status of a response"
    );
}

macro_rules! common {
    ($stage:ident) => {
        impl $stage<'_> {
            /// The request as the client sent it.
            pub fn request(&self) -> Request<'_> {
                Request(self.0.client_view())
            }

            /// The id of the route the request matched.
            pub fn route(&self) -> &str {
                self.0.matched.as_ref().map_or("", |route| &route.id)
            }

            /// The exchange's id, as the journal has it.
            pub fn request_id(&self) -> &str {
                &self.0.request_id
            }

            /// What filters hand to later ones, by its type, such as the user one of them
            /// authenticated. Nothing of it is sent or journaled. It is an
            /// [`http::Extensions`]: a value inserted in `on_client_request` is there in
            /// `on_upstream_request`, the response stage and [`Completed::attachments`].
            ///
            /// ```ignore
            /// #[derive(Clone)]
            /// struct Tenant(String);
            /// // on_client_request
            /// exchange.attachments().insert(Tenant("tenant-a".to_owned()));
            /// // on_upstream_request
            /// if let Some(Tenant(name)) = exchange.attachments().get::<Tenant>().cloned() {
            ///     exchange.set_header("X-Tenant", &name);
            /// }
            /// ```
            pub fn attachments(&mut self) -> &mut http::Extensions {
                &mut self.0.attachments
            }

            /// Sets an attribute of the exchange's journal entry.
            ///
            /// # Panics
            /// With a character outside ISO-8859-1, which the journal has no room for. The
            /// request is then answered with 500.
            pub fn set_attribute(&mut self, name: &str, value: &str) {
                assert!(
                    upstream::latin1_bytes(name).is_some() && upstream::latin1_bytes(value).is_some(),
                    "the attribute '{}' has a character outside ISO-8859-1",
                    name.escape_debug()
                );
                if let Some(recording) = &mut self.0.recording {
                    recording.attributes.set(name, value);
                }
            }
        }
    };
}

/// The first stage: the client's request, which no filter changes.
pub struct ClientRequest<'a>(pub(super) &'a mut Exchange);
common!(ClientRequest);

impl ClientRequest<'_> {
    /// Answers 413 to a request whose body is longer than this, on top of any lower limit there
    /// is: at once when it says how long it is, else when that much has come.
    pub fn limit_request_body(&mut self, bytes: u64) {
        self.0.body_limit = self.0.body_limit.min(bytes);
    }

    /// Who the filter found the client to be, for the journal. `scheme` says how, in your own
    /// words (`api_key`); `subject` is who (`tenant-a`); `username`, if any, the name they gave.
    /// The tailer's JSON line then has
    /// `"identity":{"scheme":"api_key","subject":"tenant-a"}`, with `"username"` when given.
    ///
    /// # Panics
    /// With a scheme that is not in ASCII. The request is then answered with 500.
    pub fn set_identity(&mut self, scheme: &'static str, subject: &str, username: Option<&str>) {
        assert!(
            scheme.is_ascii(),
            "the scheme '{}' is not in ASCII",
            scheme.escape_debug()
        );
        self.0.identity = Some(Identity {
            scheme,
            issuer: None,
            subject: subject.to_owned(),
            username: username.map(str::to_owned),
        });
    }

    /// What a `RateLimiter` after this filter counts the request under, in place of the client's
    /// address: one bucket for each key.
    pub fn set_rate_limit_key(&mut self, key: &str) {
        self.0.rate_limit_key = Some(key.to_owned());
    }
}

/// The second stage: the request as r7 will send it.
pub struct UpstreamRequest<'a>(pub(super) &'a mut Exchange);
common!(UpstreamRequest);

/// Header names compare without regard to case here too: `remove_header("x-tenant")` removes
/// `X-Tenant`. A name spelled with `_` for `-` is another name.
impl UpstreamRequest<'_> {
    /// The path as it stands, percent-encoded.
    pub fn path(&self) -> &str {
        let target = self.0.upstream_uri.as_deref().unwrap_or(&self.0.raw_path);
        target.split('?').next().unwrap_or_default()
    }

    /// Sets the path, given decoded. One that could be read in two ways, as with `..` in it, is
    /// refused with 400 before it is sent.
    ///
    /// # Panics
    /// With one that does not begin with `/`, which answers the request with 500.
    pub fn set_path(&mut self, path: &str) {
        assert!(path.starts_with('/'), "a path begins with a slash");
        self.0.upstream_uri = Some(crate::filters::encode_path(path));
    }

    /// The first value of a header as the filters left it so far. Forwarding then sets `Host`
    /// and the `X-Forwarded-*` headers, as the route says, which this does not show.
    pub fn header(&self, name: &str) -> Option<&str> {
        self.0.headers.first(name)
    }

    /// Replaces every value of the name.
    ///
    /// # Panics
    /// With a name or value HTTP does not allow, or a header that frames the message, such as
    /// `Content-Length`, which answers the request with 500.
    pub fn set_header(&mut self, name: &str, value: &str) {
        assert_field(name, value);
        self.0.headers.set(name, value);
    }

    /// # Panics
    /// As [`set_header`](Self::set_header).
    pub fn add_header(&mut self, name: &str, value: &str) {
        assert_field(name, value);
        self.0.headers.add(name, value);
    }

    /// # Panics
    /// With a header that frames the message, as [`set_header`](Self::set_header).
    pub fn remove_header(&mut self, name: &str) {
        assert_not_framing(name);
        self.0.headers.remove(name);
    }

    /// Removes the header in every spelling a backend may read as it: any case, and `_` for
    /// `-`, so `X-Tenant`, `x-tenant` and `X_Tenant` all go. Many servers cannot tell those
    /// apart, so a filter that sets a header the backend trusts removes the client's own this
    /// way first, or a client sends `X_Tenant` and is believed:
    ///
    /// ```ignore
    /// exchange.remove_header_in_every_spelling("X-Tenant");
    /// exchange.set_header("X-Tenant", &tenant);
    /// ```
    ///
    /// # Panics
    /// With a header that frames the message, as [`set_header`](Self::set_header).
    pub fn remove_header_in_every_spelling(&mut self, name: &str) {
        assert_no_spelling_frames(name);
        self.0.headers.remove_every_spelling(name);
    }

    /// The first value, decoded.
    pub fn query(&self, name: &str) -> Option<&str> {
        self.0.query.get_first(name)
    }

    /// Replaces every value of the query parameter. Give it decoded; r7 encodes it.
    pub fn set_query(&mut self, name: &str, value: &str) {
        self.0.query.set(name, value);
    }

    /// Adds a value of the query parameter, after any it has. Give it decoded.
    pub fn add_query(&mut self, name: &str, value: &str) {
        self.0.query.add(name, value);
    }

    /// Removes every value of the query parameter.
    pub fn remove_query(&mut self, name: &str) {
        self.0.query.remove(name);
    }

    /// # Panics
    /// With a name or value that one cookie cannot have, such as a value with a `;` in it. The
    /// request is then answered with 500.
    pub fn set_cookie(&mut self, name: &str, value: &str) {
        assert_field("Cookie", value);
        // A cookie's name is a token, as a header's is
        assert!(
            http::HeaderName::from_bytes(name.as_bytes()).is_ok() && !value.contains(';') && value.trim() == value,
            "the cookie '{}' has a name or value that would not be read back as one cookie",
            name.escape_debug()
        );
        params::set_cookie(&mut self.0.headers, name, value);
    }

    /// Removes the cookie of that name from the `Cookie` header r7 sends.
    pub fn remove_cookie(&mut self, name: &str) {
        params::remove_cookie(&mut self.0.headers, name);
    }
}

/// The third stage: the response as the client will get it, the body aside.
pub struct ClientResponse<'a>(pub(super) &'a mut Exchange);
common!(ClientResponse);

impl ClientResponse<'_> {
    /// The status as the response filters before this one left it: the upstream's, or that of
    /// the answer that ended the exchange early, unless one of them set another. Filters after
    /// this one can change it again; [`upstream_status`](Self::upstream_status) is the
    /// upstream's own.
    pub fn status(&self) -> u16 {
        self.0.status
    }

    /// # Panics
    /// With one that is not from 200 to 599, or when the client is being switched to a WebSocket
    /// ([`status`](Self::status) is 101): it would get a tunnel after a response that says no.
    pub fn set_status(&mut self, status: u16) {
        assert_final(status);
        assert!(
            !self.0.upgraded,
            "the status of a WebSocket handshake cannot be changed"
        );
        self.0.status = status;
    }

    /// The upstream's status, if it answered.
    pub fn upstream_status(&self) -> Option<u16> {
        self.0.upstream_head.map(|(_, status)| status)
    }

    /// The first value of a response header, with the changes of the filters before this one.
    pub fn header(&self, name: &str) -> Option<&str> {
        self.0.response.first(name)
    }

    /// Replaces every value of the name.
    ///
    /// # Panics
    /// With a name or value HTTP does not allow, or a header that frames the message, such as
    /// `Content-Length`, which answers the request with 500.
    pub fn set_header(&mut self, name: &str, value: &str) {
        assert_field(name, value);
        self.0.response.set(name, value);
    }

    /// # Panics
    /// As [`set_header`](Self::set_header).
    pub fn add_header(&mut self, name: &str, value: &str) {
        assert_field(name, value);
        self.0.response.add(name, value);
    }

    /// # Panics
    /// With a header that frames the message, as [`set_header`](Self::set_header).
    pub fn remove_header(&mut self, name: &str) {
        assert_not_framing(name);
        self.0.response.remove(name);
    }
}

/// What [`Completed`] shows of an exchange, kept until it is over: only for a route with an
/// extension.
pub struct Kept {
    method: http::Method,
    path: String,
    query: params::Query,
    headers: Headers,
    remote: Option<IpAddr>,
    route: String,
    request_id: String,
    status: u16,
    response: Headers,
    started: std::time::Instant,
    attachments: http::Extensions,
}

impl Kept {
    pub(super) fn of(ex: &mut Exchange) -> Box<Self> {
        Box::new(Self {
            method: ex.method.clone(),
            path: ex.decoded_path.clone(),
            query: ex.client_query.clone(),
            headers: ex.client_headers.clone(),
            remote: ex.remote.as_ref().and_then(|r| r.address),
            route: ex.matched.as_ref().map(|r| r.id.clone()).unwrap_or_default(),
            request_id: ex.request_id.clone(),
            status: ex.status,
            response: ex.response.clone(),
            started: ex.started,
            attachments: std::mem::take(&mut ex.attachments),
        })
    }

    /// Another answer went out than the one it was made of.
    pub(super) fn answered(&mut self, status: u16, response: &Headers) {
        self.status = status;
        self.response = response.clone();
    }
}

/// The last stage: the exchange as it went.
pub struct Completed<'a> {
    kept: &'a Kept,
    upstream: crate::breaker::Outcome,
    delivered: bool,
    duration: Duration,
}

impl Completed<'_> {
    /// The request as the client sent it.
    pub fn request(&self) -> Request<'_> {
        Request(RequestView {
            method: self.kept.method.as_str(),
            path: &self.kept.path,
            headers: &self.kept.headers,
            query: &self.kept.query,
            remote: self.kept.remote,
        })
    }

    /// What the client got.
    pub fn response(&self) -> Response<'_> {
        Response {
            status: self.kept.status,
            headers: &self.kept.response,
        }
    }

    /// Whether all of that response was handed to the client's connection. `false` when its body
    /// broke off, or the client left before its end.
    pub fn delivered(&self) -> bool {
        self.delivered
    }

    /// The id of the route the request matched.
    pub fn route(&self) -> &str {
        &self.kept.route
    }

    /// The exchange's id, as the journal has it.
    pub fn request_id(&self) -> &str {
        &self.kept.request_id
    }

    /// What the earlier stages attached to the exchange, by type.
    pub fn attachments(&self) -> &http::Extensions {
        &self.kept.attachments
    }

    /// How the upstream fared.
    pub fn upstream_outcome(&self) -> UpstreamOutcome {
        self.upstream.kind
    }

    /// The upstream's status, if it answered.
    pub fn upstream_status(&self) -> Option<u16> {
        self.upstream.status
    }

    /// From the request's first byte to the end of the response.
    pub fn duration(&self) -> Duration {
        self.duration
    }
}

// --- How r7 runs them --------------------------------------------------------------------------

type Stage<'a> = Pin<Box<dyn Future<Output = Result<(), Answer>> + Send + 'a>>;

/// A [`Filter`] without its type.
// r7's own, not part of the plug-in API
#[doc(hidden)]
pub trait AnyFilter: Send + Sync {
    fn name(&self) -> &'static str;
    fn on_client_request<'a>(&'a self, exchange: &'a mut ClientRequest<'_>) -> Stage<'a>;
    fn on_upstream_request<'a>(&'a self, exchange: &'a mut UpstreamRequest<'_>) -> Stage<'a>;
    fn on_client_response(&self, exchange: &mut ClientResponse<'_>);
    fn on_completed(&self, exchange: &Completed<'_>);
    fn status(&self) -> Option<ComponentStatus>;
}

impl<F: Filter> AnyFilter for F {
    fn name(&self) -> &'static str {
        F::NAME
    }

    fn on_client_request<'a>(&'a self, exchange: &'a mut ClientRequest<'_>) -> Stage<'a> {
        // Called inside the first poll: a plug-in may block before it returns its future
        let stage = async move { Filter::on_client_request(self, exchange).await };
        Box::pin(held::timed(at::<F>("on_client_request"), stage))
    }

    fn on_upstream_request<'a>(&'a self, exchange: &'a mut UpstreamRequest<'_>) -> Stage<'a> {
        // Called inside the first poll: a plug-in may block before it returns its future
        let stage = async move { Filter::on_upstream_request(self, exchange).await };
        Box::pin(held::timed(at::<F>("on_upstream_request"), stage))
    }

    fn on_client_response(&self, exchange: &mut ClientResponse<'_>) {
        held::call(at::<F>("on_client_response"), || {
            Filter::on_client_response(self, exchange)
        });
    }

    fn on_completed(&self, exchange: &Completed<'_>) {
        held::call(at::<F>("on_completed"), || Filter::on_completed(self, exchange));
    }

    fn status(&self) -> Option<ComponentStatus> {
        catch_unwind(AssertUnwindSafe(|| Filter::status(self))).unwrap_or_else(|_| {
            Some(ComponentStatus {
                health: Health::Error,
                detail: Some("its status could not be read".to_owned()),
                values: Vec::new(),
            })
        })
    }
}

fn at<F: Filter>(stage: &'static str) -> held::Call {
    held::Call { name: F::NAME, stage }
}

/// A [`Predicate`] without its type.
// r7's own, not part of the plug-in API
#[doc(hidden)]
pub trait AnyPredicate: Send + Sync {
    fn test(&self, request: &Request<'_>) -> bool;
}

impl<P: Predicate> AnyPredicate for P {
    fn test(&self, request: &Request<'_>) -> bool {
        let at = held::Call {
            name: P::NAME,
            stage: "test",
        };
        held::call(at, || Predicate::test(self, request))
    }
}

/// A [`ResponsePredicate`] without its type.
// r7's own, not part of the plug-in API
#[doc(hidden)]
pub trait AnyResponsePredicate: Send + Sync {
    fn test(&self, response: &Response<'_>) -> bool;
}

impl<P: ResponsePredicate> AnyResponsePredicate for P {
    fn test(&self, response: &Response<'_>) -> bool {
        let at = held::Call {
            name: P::NAME,
            stage: "test",
        };
        held::call(at, || ResponsePredicate::test(self, response))
    }
}

/// Reads the settings at `v`'s path and makes the extension; nothing under its name is a setting
/// for each it has.
fn create<C: DeserializeOwned, T>(args: &Node, v: &mut Validation, new: fn(C) -> Result<T, String>) -> Option<T> {
    let none = Node::Map(Vec::new());
    let args = if *args == Node::Null { &none } else { args };
    let config = match bind_value(args, v.path()) {
        Ok(config) => config,
        Err(problem) => {
            v.add(problem);
            return None;
        }
    };
    new(config).map_err(|problem| v.error(None, problem)).ok()
}

fn instance<T: ?Sized + Send + Sync + 'static>(it: Arc<T>) -> Instance {
    // The Arc of a trait object is what `running` can ask for by type
    Arc::new(it) as Arc<dyn Any + Send + Sync>
}

/// The extension in `instance`, as the trait object it was put there as.
pub(crate) fn running<T: ?Sized + Send + Sync + 'static>(instance: &Instance) -> Result<Arc<T>, String> {
    instance
        .downcast_ref::<Arc<T>>()
        .cloned()
        .ok_or_else(|| "an extension of another kind".to_owned())
}

/// Registers it, as the `r7` crate's `Gateway` does.
#[doc(hidden)]
pub fn filter<F: Filter>(to: &mut Extensions) {
    to.filters.push(FilterType {
        name: F::NAME,
        levels: F::LEVELS,
        create: |args, v| {
            let filter = create(args, v, F::new)?;
            let summary = filter.summary();
            Some((instance::<dyn AnyFilter>(Arc::new(filter)), summary))
        },
    });
}

/// Registers it, as the `r7` crate's `Gateway` does.
#[doc(hidden)]
pub fn predicate<P: Predicate>(to: &mut Extensions) {
    to.predicates.push(PredicateType {
        name: P::NAME,
        response: false,
        create: |args, v| {
            let predicate = create(args, v, P::new)?;
            let summary = predicate.summary();
            Some((instance::<dyn AnyPredicate>(Arc::new(predicate)), summary))
        },
    });
}

/// Registers it, as the `r7` crate's `Gateway` does.
#[doc(hidden)]
pub fn response_predicate<P: ResponsePredicate>(to: &mut Extensions) {
    to.predicates.push(PredicateType {
        name: P::NAME,
        response: true,
        create: |args, v| {
            let predicate = create(args, v, P::new)?;
            let summary = predicate.summary();
            Some((instance::<dyn AnyResponsePredicate>(Arc::new(predicate)), summary))
        },
    });
}

/// Tells `filter` that the exchange is over. Nobody is left to answer, so a panic ends here.
pub(crate) fn completed(
    filter: &dyn AnyFilter,
    exchange: &Completion,
    upstream: crate::breaker::Outcome,
    ending: Ending,
) {
    let Some(kept) = &exchange.kept else { return };
    let told = Completed {
        kept,
        upstream,
        delivered: exchange.sent || ending == Ending::Delivered,
        duration: kept.started.elapsed(),
    };
    let _ = catch_unwind(AssertUnwindSafe(|| filter.on_completed(&told)));
}

#[cfg(test)]
mod tests {
    #[test]
    fn no_spelling_of_a_framing_header_passes() {
        for name in ["Content_Length", "transfer_encoding", "Keep_Alive", "PROXY_connection"] {
            let refused = std::panic::catch_unwind(|| super::assert_no_spelling_frames(name));
            assert!(refused.is_err(), "{name}");
        }
        super::assert_no_spelling_frames("X_Tenant");
    }
}
