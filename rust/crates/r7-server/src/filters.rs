//! The filters as they run on a request (Java's filter factories' `GF` classes). Each takes part
//! in the phases its Java class implements: the client request, the upstream request, and the
//! client response before it is committed.

use std::collections::HashSet;
use std::sync::Arc;
use std::time::Duration;

use serde::de::DeserializeOwned;

use r7_config::bind::{HttpStatus, bind_value};
use r7_core::filters::Filter;
use r7_core::filters::configs;
use r7_core::filters::template::{self, Groups, Part};

use crate::extension::{self, AnyFilter};
use crate::matching::{OverBudget, Pattern};
use crate::metrics::Registry;
use crate::report::ComponentStatus;

pub const TEXT_PLAIN_UTF8: &str = "text/plain; charset=utf-8";

/// One match and its groups.
pub type Found<'t> = fancy_regex::Captures<'t, str>;

/// A pattern searched for as `Matcher.find()` searches, under the same budget as the predicates.
pub struct Search(fancy_regex::Regex);

impl Search {
    fn new(expression: &str) -> Result<Self, String> {
        r7_core::regex::compile(expression).map(Search)
    }

    /// Every match, left to right, as `find()` repeated finds them.
    pub fn captures_all<'t>(&self, text: &'t str) -> Result<Vec<Found<'t>>, OverBudget> {
        self.0.captures_iter(text).map(|c| c.map_err(|_| OverBudget)).collect()
    }

    /// The first match (`find()`).
    pub fn captures<'t>(&self, text: &'t str) -> Result<Option<Found<'t>>, OverBudget> {
        self.0.captures(text).map_err(|_| OverBudget)
    }
}

/// What a `Require*` filter checks on the client's request.
pub enum Required {
    Cookie,
    QueryParameter,
    RequestHeader,
    MatchCookie(Pattern),
    MatchQueryParameter(Pattern),
    MatchRequestHeader(Pattern),
}

/// `CorsFactory.GF`.
pub struct Cors {
    pub allowed_methods: Option<String>,
    pub allowed_headers: Option<String>,
    pub max_age: String,
    pub allow_credentials: bool,
    pub any_origin: bool,
    pub origins: HashSet<String>,
}

impl Cors {
    pub fn is_allowed(&self, origin: &str) -> bool {
        self.any_origin || self.origins.contains(origin)
    }
}

/// Counts what goes through each route (`SimpleMetricsFactory`), in the counters of the route
/// the request matched.
pub struct SimpleMetrics {
    pub registry: Arc<Registry>,
    /// How many intervals the window holds
    pub capacity: usize,
    pub interval: Duration,
}

pub enum RtFilter {
    SimpleMetrics(SimpleMetrics),
    StripPathPrefix {
        parts: usize,
    },
    AddRequestHeader {
        name: String,
        value: String,
    },
    SetRequestHeader {
        name: String,
        value: String,
    },
    RemoveRequestHeader {
        name: String,
    },
    AddResponseHeader {
        name: String,
        value: String,
    },
    SetResponseHeader {
        name: String,
        value: String,
    },
    RemoveResponseHeader {
        name: String,
    },
    AddQueryParameter {
        name: String,
        value: String,
    },
    SetQueryParameter {
        name: String,
        value: String,
    },
    RemoveQueryParameter {
        name: String,
    },
    SetRequestCookie {
        name: String,
        value: String,
    },
    RemoveRequestCookie {
        name: String,
    },
    InjectBasicAuth {
        header: String,
    },
    SetStatus {
        status: u16,
    },
    SetResponseCookie {
        line: String,
    },
    AddCorrelationId {
        trust_incoming: bool,
    },
    Require {
        name: String,
        check: Required,
        status: u16,
        body: Vec<u8>,
    },
    RequestSizeLimit {
        max: u64,
    },
    ReturnResponse {
        status: u16,
        content_type: String,
        body: Vec<u8>,
    },
    Cors(Box<Cors>),
    RateLimiter(Box<crate::ratelimit::RateLimiter>),
    BasicAuth(Box<crate::basic_auth::BasicAuth>),
    JwtAuth(Box<crate::jwt::JwtAuth>),
    ClientCredentials(Box<crate::client_credentials::ClientCredentials>),
    StaticContent(Arc<crate::static_files::StaticContent>),
    CircuitBreaker(Box<crate::breaker::CircuitBreaker>),
    RewritePath {
        regexp: Search,
        parts: Vec<Part>,
        sets_query: bool,
    },
    TemplateRedirect {
        source: Option<Search>,
        target: String,
        parts: Vec<Part>,
        status: u16,
    },
    /// Not one of r7's own
    Extension(Arc<dyn AnyFilter>),
}

impl std::fmt::Debug for RtFilter {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // Settings can be secrets
        f.write_str("RtFilter")
    }
}

fn text(value: Option<String>) -> String {
    value.unwrap_or_default()
}

fn list(values: Option<Vec<Option<String>>>) -> Option<Vec<String>> {
    values.map(|v| v.into_iter().flatten().collect())
}

fn reject(status: Option<HttpStatus>) -> u16 {
    status.map_or(400, |s| s.0)
}

impl RtFilter {
    /// The running form of a built filter; `Err` names a filter this gateway cannot run yet.
    /// `metrics` is where a `SimpleMetrics` counts.
    pub fn build(filter: &Filter, metrics: &Arc<Registry>) -> Result<Self, String> {
        fn bind<T: DeserializeOwned>(filter: &Filter) -> Result<T, String> {
            bind_value(&filter.args, None).map_err(|p| format!("{}: {}", filter.name, p.message))
        }
        if let Some(extension) = &filter.extension {
            return extension::running(extension).map(RtFilter::Extension);
        }
        let pair = |c: configs::HeaderValue| (text(c.name), text(c.value));
        let named = || bind::<configs::NameOnly>(filter).map(|c| text(c.name));
        let query = || bind::<configs::QueryValue>(filter).map(|c| (text(c.name), text(c.value)));
        let cookie = || bind::<configs::CookieValue>(filter).map(|c| (text(c.name), text(c.value)));
        Ok(match filter.name.as_str() {
            "BasicAuth" => {
                let c = bind::<configs::BasicAuth>(filter)?;
                let users: Vec<String> = c.users.into_iter().flatten().flatten().collect();
                RtFilter::BasicAuth(Box::new(crate::basic_auth::BasicAuth::new(
                    &users,
                    c.realm.as_deref(),
                    c.forward_credentials.unwrap_or(false),
                )))
            }
            "StaticContent" => {
                let c = bind::<configs::StaticContent>(filter)?;
                RtFilter::StaticContent(Arc::new(crate::static_files::StaticContent::new(
                    c.directories.unwrap_or_default().into_iter().flatten().collect(),
                    c.follow_symlinks.unwrap_or(false),
                    c.serve_hidden_files.unwrap_or(false),
                    c.fallback,
                )))
            }
            "JwtAuth" => {
                let c = bind::<configs::JwtAuth>(filter)?;
                let issuers = match c.issuers {
                    Some(list) => list
                        .into_iter()
                        .flatten()
                        .filter_map(|i| {
                            let url = configs::jwks_url_of(i.jwks_url.as_deref(), i.issuer.as_deref());
                            i.issuer.map(|issuer| (issuer, url))
                        })
                        .collect(),
                    None => vec![(
                        c.issuer.clone().unwrap_or_default(),
                        configs::jwks_url_of(c.jwks_url.as_deref(), c.issuer.as_deref()),
                    )],
                };
                let username_claim = c
                    .username_claim
                    .filter(|claim| !r7_config::validation::is_blank(claim))
                    .unwrap_or_else(|| "preferred_username".to_owned());
                RtFilter::JwtAuth(Box::new(crate::jwt::JwtAuth::new(crate::jwt::Settings {
                    issuers,
                    audience: c.audience.unwrap_or_default(),
                    username_claim,
                    clock_skew_seconds: i64::from(c.clock_skew_seconds.unwrap_or(60)),
                    jwks_cache_duration: c.jwks_cache_duration.map_or(Duration::from_secs(300), |d| d.0),
                    forward_credentials: c.forward_credentials.unwrap_or(false),
                    forward_claims_as_headers: c
                        .forward_claims_as_headers
                        .map(|pairs| pairs.0.into_iter().filter_map(|(k, v)| v.map(|v| (k, v))).collect())
                        .unwrap_or_default(),
                })))
            }
            "ClientCredentials" => {
                let c = bind::<configs::ClientCredentials>(filter)?;
                let jwks_url = c.keys_url();
                let max = c
                    .max_concurrent_exchanges
                    .unwrap_or(configs::DEFAULT_MAX_CONCURRENT_EXCHANGES);
                RtFilter::ClientCredentials(Box::new(crate::client_credentials::ClientCredentials::new(
                    crate::client_credentials::Settings {
                        token_url: c.token_url.unwrap_or_default(),
                        issuer: c.issuer.unwrap_or_default(),
                        audience: c.audience.unwrap_or_default(),
                        scope: c.scope,
                        realm: c.realm,
                        max_concurrent_exchanges: usize::try_from(max).unwrap_or(1),
                        response_timeout: crate::client_credentials::RESPONSE_TIMEOUT,
                    },
                    jwks_url,
                )))
            }
            "CircuitBreaker" => {
                let c = bind::<configs::CircuitBreaker>(filter)?;
                RtFilter::CircuitBreaker(Box::new(crate::breaker::CircuitBreaker::new(
                    c.failure_threshold.unwrap_or(1),
                    c.cooldown_period.map_or(Duration::from_secs(30), |d| d.0),
                    c.slow_call.map(|d| d.0),
                )))
            }
            "RateLimiter" => {
                let c = bind::<configs::RateLimiter>(filter)?;
                RtFilter::RateLimiter(Box::new(crate::ratelimit::RateLimiter::new(
                    c.capacity.unwrap_or(1),
                    c.refill_tokens.unwrap_or(1),
                    c.refill_period.map_or(Duration::from_secs(1), |p| p.0),
                    c.max_buckets.unwrap_or(10_000),
                    u32::try_from(c.ipv6_prefix_length.unwrap_or(64)).unwrap_or(64),
                )))
            }
            "StripPathPrefix" => RtFilter::StripPathPrefix {
                parts: bind::<configs::StripPathPrefix>(filter)?.parts.unwrap_or(1).max(1) as usize,
            },
            "AddRequestHeader" => {
                let (name, value) = pair(bind(filter)?);
                RtFilter::AddRequestHeader { name, value }
            }
            "SetRequestHeader" => {
                let (name, value) = pair(bind(filter)?);
                RtFilter::SetRequestHeader { name, value }
            }
            "RemoveRequestHeader" => RtFilter::RemoveRequestHeader { name: named()? },
            "AddResponseHeader" => {
                let (name, value) = pair(bind(filter)?);
                RtFilter::AddResponseHeader { name, value }
            }
            "SetResponseHeader" => {
                let (name, value) = pair(bind(filter)?);
                RtFilter::SetResponseHeader { name, value }
            }
            "RemoveResponseHeader" => RtFilter::RemoveResponseHeader { name: named()? },
            "AddQueryParameter" => {
                let (name, value) = query()?;
                RtFilter::AddQueryParameter { name, value }
            }
            "SetQueryParameter" => {
                let (name, value) = query()?;
                RtFilter::SetQueryParameter { name, value }
            }
            "RemoveQueryParameter" => RtFilter::RemoveQueryParameter { name: named()? },
            "SetRequestCookie" => {
                let (name, value) = cookie()?;
                RtFilter::SetRequestCookie { name, value }
            }
            "RemoveRequestCookie" => RtFilter::RemoveRequestCookie { name: named()? },
            "InjectBasicAuth" => {
                let c = bind::<configs::InjectBasicAuth>(filter)?;
                let credentials = format!("{}:{}", text(c.username), text(c.password));
                RtFilter::InjectBasicAuth {
                    header: format!("Basic {}", base64(credentials.as_bytes())),
                }
            }
            "SetStatus" => RtFilter::SetStatus {
                status: bind::<configs::SetStatus>(filter)?.status.map_or(200, |s| s.0),
            },
            "SetResponseCookie" => RtFilter::SetResponseCookie {
                line: set_cookie_line(bind(filter)?),
            },
            "AddCorrelationId" => RtFilter::AddCorrelationId {
                trust_incoming: bind::<configs::AddCorrelationId>(filter)?.trust_incoming == Some(true),
            },
            kind @ ("RequireCookie" | "RequireQueryParameter" | "RequireRequestHeader") => {
                let c = bind::<configs::RequireNamed>(filter)?;
                let (check, what) = match kind {
                    "RequireCookie" => (Required::Cookie, "Missing required cookie"),
                    "RequireQueryParameter" => (Required::QueryParameter, "Missing required query parameter"),
                    _ => (Required::RequestHeader, "Missing required header"),
                };
                let name = text(c.name);
                RtFilter::Require {
                    body: format!("{what}: {name}").into_bytes(),
                    name,
                    check,
                    status: reject(c.reject_status_code),
                }
            }
            "RequireMatchCookie" => {
                let c = bind::<configs::RequireMatchCookie>(filter)?;
                let name = text(c.name);
                RtFilter::Require {
                    body: format!("Invalid format for cookie: {name}").into_bytes(),
                    check: Required::MatchCookie(Pattern::new(&text(c.regexp))?),
                    name,
                    status: reject(c.reject_status_code),
                }
            }
            kind @ ("RequireMatchQueryParameter" | "RequireMatchRequestHeader") => {
                let c = bind::<configs::RequireMatch>(filter)?;
                let name = text(c.name);
                let pattern = Pattern::new(&text(c.regexp))?;
                let (check, what) = if kind == "RequireMatchQueryParameter" {
                    (Required::MatchQueryParameter(pattern), "query parameter")
                } else {
                    (Required::MatchRequestHeader(pattern), "header")
                };
                RtFilter::Require {
                    body: format!("Invalid format for {what}: {name}").into_bytes(),
                    name,
                    check,
                    status: reject(c.reject_status_code),
                }
            }
            "RequestSizeLimit" => RtFilter::RequestSizeLimit {
                max: bind::<configs::RequestSizeLimit>(filter)?.max_size.map_or(0, |s| s.0),
            },
            "ReturnResponse" => {
                let c = bind::<configs::ReturnResponse>(filter)?;
                RtFilter::ReturnResponse {
                    status: c.status.map_or(200, |s| s.0),
                    content_type: c.content_type.unwrap_or_else(|| TEXT_PLAIN_UTF8.to_owned()),
                    body: text(c.body).into_bytes(),
                }
            }
            "Cors" => RtFilter::Cors(Box::new(cors(bind(filter)?))),
            "RewritePath" => {
                let c = bind::<configs::RewritePath>(filter)?;
                let pattern = r7_core::regex::compile(&text(c.regexp))?;
                let parts = template::rewrite_parts(&pattern, &text(c.replacement))?;
                RtFilter::RewritePath {
                    sets_query: parts.contains(&Part::QueryStart),
                    regexp: Search(pattern),
                    parts,
                }
            }
            "TemplateRedirect" => {
                let c = bind::<configs::TemplateRedirect>(filter)?;
                let target = text(c.target);
                let source = match c.source.filter(|s| !java_is_blank(s)) {
                    Some(source) => Some(Search::new(&source)?),
                    None => None,
                };
                let groups = source.as_ref().map_or(Groups::none(), |s| Groups::of(&s.0));
                RtFilter::TemplateRedirect {
                    parts: template::parse(&target, &groups, true)?,
                    source,
                    target,
                    status: c.status.map_or(302, |s| s.0),
                }
            }
            "SimpleMetrics" => {
                let c = bind::<configs::SimpleMetrics>(filter)?;
                RtFilter::SimpleMetrics(SimpleMetrics {
                    registry: metrics.clone(),
                    capacity: c.ticks(),
                    interval: c.interval(),
                })
            }
            other => return Err(format!("the {other} filter does not run in the Rust gateway yet")),
        })
    }

    /// What the filter reports of itself, if it does.
    pub fn status(&self) -> Option<ComponentStatus> {
        match self {
            RtFilter::CircuitBreaker(breaker) => Some(breaker.status()),
            RtFilter::RateLimiter(limiter) => Some(limiter.status()),
            RtFilter::Extension(filter) => filter.status(),
            _ => None,
        }
    }

    /// The filter's name in routes.yaml.
    pub fn name(&self) -> &'static str {
        match self {
            RtFilter::Extension(filter) => filter.name(),
            RtFilter::BasicAuth(_) => "BasicAuth",
            RtFilter::StaticContent(_) => "StaticContent",
            RtFilter::JwtAuth(_) => "JwtAuth",
            RtFilter::ClientCredentials(_) => "ClientCredentials",
            RtFilter::CircuitBreaker(_) => "CircuitBreaker",
            RtFilter::RateLimiter(_) => "RateLimiter",
            RtFilter::SimpleMetrics(_) => "SimpleMetrics",
            RtFilter::StripPathPrefix { .. } => "StripPathPrefix",
            RtFilter::AddRequestHeader { .. } => "AddRequestHeader",
            RtFilter::SetRequestHeader { .. } => "SetRequestHeader",
            RtFilter::RemoveRequestHeader { .. } => "RemoveRequestHeader",
            RtFilter::AddResponseHeader { .. } => "AddResponseHeader",
            RtFilter::SetResponseHeader { .. } => "SetResponseHeader",
            RtFilter::RemoveResponseHeader { .. } => "RemoveResponseHeader",
            RtFilter::AddQueryParameter { .. } => "AddQueryParameter",
            RtFilter::SetQueryParameter { .. } => "SetQueryParameter",
            RtFilter::RemoveQueryParameter { .. } => "RemoveQueryParameter",
            RtFilter::SetRequestCookie { .. } => "SetRequestCookie",
            RtFilter::RemoveRequestCookie { .. } => "RemoveRequestCookie",
            RtFilter::InjectBasicAuth { .. } => "InjectBasicAuth",
            RtFilter::SetStatus { .. } => "SetStatus",
            RtFilter::SetResponseCookie { .. } => "SetResponseCookie",
            RtFilter::AddCorrelationId { .. } => "AddCorrelationId",
            RtFilter::RequestSizeLimit { .. } => "RequestSizeLimit",
            RtFilter::ReturnResponse { .. } => "ReturnResponse",
            RtFilter::Cors(_) => "Cors",
            RtFilter::RewritePath { .. } => "RewritePath",
            RtFilter::TemplateRedirect { .. } => "TemplateRedirect",
            RtFilter::Require { check, .. } => match check {
                Required::Cookie => "RequireCookie",
                Required::QueryParameter => "RequireQueryParameter",
                Required::RequestHeader => "RequireRequestHeader",
                Required::MatchCookie(_) => "RequireMatchCookie",
                Required::MatchQueryParameter(_) => "RequireMatchQueryParameter",
                Required::MatchRequestHeader(_) => "RequireMatchRequestHeader",
            },
        }
    }

    /// Runs on the client request (`ClientRequestGatewayFilter`).
    pub fn on_client_request(&self) -> bool {
        matches!(
            self,
            RtFilter::Extension(_)
                | RtFilter::RequestSizeLimit { .. }
                | RtFilter::ReturnResponse { .. }
                | RtFilter::Require { .. }
                | RtFilter::Cors(_)
                | RtFilter::RateLimiter(_)
                | RtFilter::CircuitBreaker(_)
                | RtFilter::BasicAuth(_)
                | RtFilter::JwtAuth(_)
                | RtFilter::ClientCredentials(_)
                | RtFilter::TemplateRedirect { .. }
                | RtFilter::SimpleMetrics(_)
        )
    }

    /// Judges the exchange once it is over (`CompletedGatewayFilter`).
    pub fn on_completed(&self) -> bool {
        matches!(
            self,
            RtFilter::CircuitBreaker(_) | RtFilter::SimpleMetrics(_) | RtFilter::Extension(_)
        )
    }

    /// Runs on the upstream request (`UpstreamRequestGatewayFilter`).
    pub fn on_upstream_request(&self) -> bool {
        matches!(
            self,
            RtFilter::Extension(_)
                | RtFilter::StripPathPrefix { .. }
                | RtFilter::AddRequestHeader { .. }
                | RtFilter::SetRequestHeader { .. }
                | RtFilter::RemoveRequestHeader { .. }
                | RtFilter::AddQueryParameter { .. }
                | RtFilter::SetQueryParameter { .. }
                | RtFilter::RemoveQueryParameter { .. }
                | RtFilter::SetRequestCookie { .. }
                | RtFilter::RemoveRequestCookie { .. }
                | RtFilter::InjectBasicAuth { .. }
                | RtFilter::AddCorrelationId { .. }
                | RtFilter::RewritePath { .. }
                | RtFilter::JwtAuth(_)
                | RtFilter::ClientCredentials(_)
                | RtFilter::StaticContent(_)
        )
    }

    /// Runs on the client response before it is committed (`ClientResponseGatewayFilter`).
    pub fn on_response(&self) -> bool {
        matches!(
            self,
            RtFilter::Extension(_)
                | RtFilter::AddResponseHeader { .. }
                | RtFilter::SetResponseHeader { .. }
                | RtFilter::RemoveResponseHeader { .. }
                | RtFilter::SetStatus { .. }
                | RtFilter::SetResponseCookie { .. }
                | RtFilter::AddCorrelationId { .. }
                | RtFilter::Cors(_)
                | RtFilter::RateLimiter(_)
                | RtFilter::SimpleMetrics(_)
        )
    }
}

/// Java's `String.isBlank()`.
fn java_is_blank(s: &str) -> bool {
    s.chars().all(char::is_whitespace)
}

/// `CorsFactory.GF`'s constructor. Each list is a set, as Java binds it: in the order written,
/// a repeated entry once.
fn cors(c: configs::Cors) -> Cors {
    let joined = |values: Option<Vec<Option<String>>>| {
        list(values).map(|values| {
            let mut seen = HashSet::new();
            values
                .into_iter()
                .filter(|v| seen.insert(v.clone()))
                .collect::<Vec<_>>()
                .join(",")
        })
    };
    let origins: Option<HashSet<String>> = list(c.allowed_origins).map(|o| o.into_iter().collect());
    let any_origin = origins.as_ref().is_some_and(|o| o.len() == 1 && o.contains("*"));
    Cors {
        allowed_methods: joined(c.allowed_methods),
        allowed_headers: joined(c.allowed_headers),
        max_age: c.max_age.map_or(30 * 60, |d| d.0.as_secs()).to_string(),
        allow_credentials: c.allow_credentials == Some(true),
        any_origin,
        origins: if any_origin {
            HashSet::new()
        } else {
            origins.unwrap_or_default()
        },
    }
}

/// `SetResponseCookieFactory.buildSetCookieString`.
fn set_cookie_line(c: configs::SetResponseCookie) -> String {
    let mut line = format!("{}={}", text(c.name), text(c.value));
    if let Some(domain) = c.domain {
        line.push_str("; Domain=");
        line.push_str(&domain);
    }
    if let Some(path) = c.path {
        line.push_str("; Path=");
        line.push_str(&path);
    }
    if let Some(max_age) = c.max_age {
        line.push_str(&format!("; Max-Age={}", max_age.0.as_secs()));
    }
    if c.secure.unwrap_or(true) {
        line.push_str("; Secure");
    }
    if c.http_only.unwrap_or(true) {
        line.push_str("; HttpOnly");
    }
    line.push_str("; SameSite=");
    line.push_str(c.same_site.as_deref().unwrap_or("Lax"));
    line
}

/// `Base64.getEncoder()`: the standard alphabet, padded.
fn base64(bytes: &[u8]) -> String {
    const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let n = (u32::from(chunk[0]) << 16)
            | (u32::from(*chunk.get(1).unwrap_or(&0)) << 8)
            | u32::from(*chunk.get(2).unwrap_or(&0));
        for i in 0..4 {
            if i <= chunk.len() {
                out.push(ALPHABET[(n >> (18 - 6 * i) & 63) as usize] as char);
            } else {
                out.push('=');
            }
        }
    }
    out
}

/// `ReplacementTemplate.queryValue`: the parameter's one value, or `None` when it is absent or
/// its occurrences disagree.
pub fn query_value<'a>(mut values: impl Iterator<Item = &'a str>) -> Option<&'a str> {
    let first = values.next()?;
    values.all(|v| v == first).then_some(first)
}

/// `PathEncoder.encodeQueryValue`: unreserved characters and `!$'()*,:@/` as they are.
pub fn encode_query_value(value: &str) -> String {
    encode(value, "-._~!$'()*,:@/")
}

/// `PathEncoder.encode`: unreserved characters and `!$&'()*+,;=:@/` as they are.
pub fn encode_path(value: &str) -> String {
    encode(value, "-._~!$&'()*+,;=:@/")
}

fn encode(value: &str, allowed: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for c in value.chars() {
        if c.is_ascii_alphanumeric() || allowed.contains(c) {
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn query_values_must_agree() {
        assert_eq!(query_value(["a", "a"].into_iter()), Some("a"));
        assert_eq!(query_value(["a", "b"].into_iter()), None);
        assert_eq!(query_value(std::iter::empty()), None);
    }

    #[test]
    fn encoders_keep_what_java_keeps() {
        assert_eq!(encode_path("/a b/ø?&="), "/a%20b/%C3%B8%3F&=");
        assert_eq!(encode_query_value("a&b=c d/"), "a%26b%3Dc%20d/");
    }

    #[test]
    fn base64_is_the_standard_padded_alphabet() {
        assert_eq!(base64(b"user:pass"), "dXNlcjpwYXNz");
        assert_eq!(base64(b"a"), "YQ==");
        assert_eq!(base64(b"ab"), "YWI=");
        assert_eq!(base64(b""), "");
    }
}
