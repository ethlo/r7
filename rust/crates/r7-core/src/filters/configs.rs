//! Each filter's settings and their validation.

use std::collections::HashSet;
use std::path::{Component, Path, PathBuf};
use std::time::Duration;

use r7_config::bind::{ConfigDuration, DataSize, HttpStatus};
use r7_config::human_units::format_duration;
use r7_config::validation::{REDACTED, Validation, is_blank};
use serde::Deserialize;
use serde::de::{MapAccess, Visitor};

use super::FilterConfig;
use super::template::{self, Groups, Part};
use crate::names;
use crate::regex;
use crate::uri;

/// What a summary shows in place of a value that can be a secret.
const MASK: &str = "******";
/// ReturnResponse's default content type.
const TEXT_PLAIN_UTF8: &str = "text/plain; charset=utf-8";
/// Where Keycloak publishes a realm's keys.
const DEFAULT_JWKS_PATH: &str = "/protocol/openid-connect/certs";

/// A validated setting's text; empty only where validation let none through.
fn text(value: &Option<String>) -> &str {
    value.as_deref().unwrap_or("")
}

fn code(status: Option<HttpStatus>) -> u16 {
    status.map_or(0, |s| s.0)
}

/// Refuses a status from 100 to 199 for an answer: it says that the answer is still to come. The
/// binder refuses any outside 100 to 599.
fn final_status(v: &mut Validation, field: &str, status: Option<HttpStatus>) {
    if let Some(status) = status.filter(|s| s.0 < 200) {
        v.invalid_value(
            field,
            Some(&status.0.to_string()),
            "must be from 200 to 599: a 1xx status announces an answer and cannot be one",
        );
    }
}

fn duration(value: Option<ConfigDuration>) -> String {
    format_duration(value.map_or(Duration::ZERO, |d| d.0))
}

/// As set, or the issuer with Keycloak's path after it.
pub fn jwks_url_of(jwks_url: Option<&str>, issuer: Option<&str>) -> String {
    match (jwks_url, issuer) {
        (Some(url), _) => url.to_owned(),
        (None, Some(issuer)) => format!("{}{DEFAULT_JWKS_PATH}", issuer.strip_suffix('/').unwrap_or(issuer)),
        (None, None) => String::new(),
    }
}

/// The longest duration held as nanoseconds in an `i64`, about 292 years.
const MAX_NANOS: Duration = Duration::from_nanos(i64::MAX as u64);
const MAX_MILLIS: Duration = Duration::from_millis(i64::MAX as u64);

/// Present and above zero, with no upper bound.
fn require_positive_duration(v: &mut Validation, field: &str, value: Option<Duration>) {
    v.require_positive_duration(field, value, Duration::MAX);
}

#[derive(Debug, Deserialize)]
pub struct NameOnly {
    pub name: Option<String>,
}

impl FilterConfig for NameOnly {
    fn target(&self) -> Option<&str> {
        self.name.as_deref()
    }

    fn summary(&self, name: &str) -> String {
        format!("{name}: {}", text(&self.name))
    }

    fn validate(&self, v: &mut Validation) {
        v.required("name", self.name.as_ref());
    }
}

/// AddRequestHeader, AddResponseHeader, SetRequestHeader and SetResponseHeader.
#[derive(Debug, Deserialize)]
pub struct HeaderValue {
    pub name: Option<String>,
    pub value: Option<String>,
}

impl FilterConfig for HeaderValue {
    fn target(&self) -> Option<&str> {
        self.name.as_deref()
    }

    fn summary(&self, name: &str) -> String {
        format!("{name}: {}: {MASK}", text(&self.name))
    }

    fn validate(&self, v: &mut Validation) {
        v.sensitive(&["value"])
            .required("name", self.name.as_ref())
            .required("value", self.value.as_ref())
            .http_token("name", self.name.as_deref())
            .safe_header_text("value", self.value.as_deref());
    }
}

/// SetRequestCookie.
#[derive(Debug, Deserialize)]
pub struct CookieValue {
    pub name: Option<String>,
    pub value: Option<String>,
}

impl FilterConfig for CookieValue {
    fn target(&self) -> Option<&str> {
        self.name.as_deref()
    }

    fn summary(&self, name: &str) -> String {
        format!("{name}: {}={MASK}", text(&self.name))
    }

    fn validate(&self, v: &mut Validation) {
        v.sensitive(&["value"])
            .required("name", self.name.as_ref())
            .required("value", self.value.as_ref())
            .safe_header_text("value", self.value.as_deref())
            .excludes_char(
                "value",
                self.value.as_deref(),
                ';',
                "cookie value cannot contain ';', which starts another cookie",
            );
    }
}

/// AddQueryParameter and SetQueryParameter.
#[derive(Debug, Deserialize)]
pub struct QueryValue {
    pub name: Option<String>,
    pub value: Option<String>,
}

impl FilterConfig for QueryValue {
    fn summary(&self, name: &str) -> String {
        format!("{name}: {}={MASK}", text(&self.name))
    }

    fn validate(&self, v: &mut Validation) {
        v.sensitive(&["value"])
            .not_blank("name", self.name.as_deref())
            .required("value", self.value.as_ref());
    }
}

#[derive(Debug, Deserialize)]
pub struct InjectBasicAuth {
    pub username: Option<String>,
    pub password: Option<String>,
}

impl FilterConfig for InjectBasicAuth {
    fn validate(&self, v: &mut Validation) {
        v.sensitive(&["password"])
            .required("username", self.username.as_ref())
            .required("password", self.password.as_ref());
    }
}

#[derive(Debug, Deserialize)]
pub struct SetStatus {
    pub status: Option<HttpStatus>,
}

impl FilterConfig for SetStatus {
    fn summary(&self, name: &str) -> String {
        format!("{name}: {}", code(self.status))
    }

    fn validate(&self, v: &mut Validation) {
        v.required("status", self.status.as_ref());
        final_status(v, "status", self.status);
    }
}

#[derive(Debug, Deserialize)]
pub struct SimpleMetrics {
    pub period: Option<ConfigDuration>,
    pub interval: Option<ConfigDuration>,
}

/// The most ticks one SimpleMetrics window holds: an hour at the default one-second interval.
const MAX_TICKS: u32 = 3600;

/// The longest SimpleMetrics tick.
const MAX_INTERVAL: Duration = Duration::from_secs(24 * 60 * 60);

impl SimpleMetrics {
    pub fn period(&self) -> Duration {
        self.period.map_or(Duration::from_secs(120), |p| p.0)
    }

    pub fn interval(&self) -> Duration {
        self.interval.map_or(Duration::from_secs(1), |i| i.0)
    }

    /// How many intervals the window holds: at most 3600 once validated.
    pub fn ticks(&self) -> usize {
        let ticks = self.period().as_nanos().checked_div(self.interval().as_nanos());
        ticks.and_then(|t| usize::try_from(t).ok()).unwrap_or(1)
    }
}

impl FilterConfig for SimpleMetrics {
    fn validate(&self, v: &mut Validation) {
        let (period, interval) = (self.period(), self.interval());
        v.require_positive_duration("interval", Some(interval), MAX_INTERVAL);
        if interval.is_zero() || interval > MAX_INTERVAL {
            return;
        }
        if period < interval {
            v.invalid_value(
                "period",
                Some(&format_duration(period)),
                &format!("must be at least one interval long ({})", format_duration(interval)),
            );
        } else if period > interval * MAX_TICKS {
            v.invalid_value(
                "period",
                Some(&format_duration(period)),
                &format!(
                    "must be at most {MAX_TICKS} intervals long ({} each), the most one window holds; use a longer interval or a shorter period",
                    format_duration(interval)
                ),
            );
        }
    }
}

#[derive(Debug, Deserialize)]
pub struct StripPathPrefix {
    pub parts: Option<i32>,
}

impl FilterConfig for StripPathPrefix {
    fn summary(&self, name: &str) -> String {
        match self.parts.unwrap_or(0) {
            1 => format!("{name}: 1 part"),
            parts => format!("{name}: {parts} parts"),
        }
    }

    fn validate(&self, v: &mut Validation) {
        v.required("parts", self.parts.as_ref());
        if let Some(parts) = self.parts
            && parts <= 0
        {
            v.invalid_text("parts", Some(&parts.to_string()), "'parts' must be greater than 0");
        }
    }
}

/// RequireCookie, RequireQueryParameter and RequireRequestHeader.
#[derive(Debug, Deserialize)]
pub struct RequireNamed {
    pub name: Option<String>,
    pub reject_status_code: Option<HttpStatus>,
}

impl FilterConfig for RequireNamed {
    fn target(&self) -> Option<&str> {
        self.name.as_deref()
    }

    fn summary(&self, name: &str) -> String {
        format!("{name}: {}", text(&self.name))
    }

    fn validate(&self, v: &mut Validation) {
        v.required("name", self.name.as_ref());
        final_status(v, "reject_status_code", self.reject_status_code);
    }
}

#[derive(Debug, Deserialize)]
pub struct RequireMatchCookie {
    pub name: Option<String>,
    pub regexp: Option<String>,
    pub reject_status_code: Option<HttpStatus>,
}

impl FilterConfig for RequireMatchCookie {
    fn target(&self) -> Option<&str> {
        self.name.as_deref()
    }

    fn summary(&self, name: &str) -> String {
        format!("{name}: {} ~= {MASK}", text(&self.name))
    }

    fn validate(&self, v: &mut Validation) {
        v.sensitive(&["regexp"]).required("name", self.name.as_ref());
        regex::required_regexp(v, "regexp", self.regexp.as_deref());
        final_status(v, "reject_status_code", self.reject_status_code);
    }
}

/// RequireMatchQueryParameter and RequireMatchRequestHeader.
#[derive(Debug, Deserialize)]
pub struct RequireMatch {
    pub name: Option<String>,
    pub regexp: Option<String>,
    pub reject_status_code: Option<HttpStatus>,
}

impl FilterConfig for RequireMatch {
    fn target(&self) -> Option<&str> {
        self.name.as_deref()
    }

    fn summary(&self, name: &str) -> String {
        format!("{name}: {} ~= {MASK}", text(&self.name))
    }

    fn validate(&self, v: &mut Validation) {
        v.sensitive(&["regexp"]).not_blank("name", self.name.as_deref());
        regex::required_regexp(v, "regexp", self.regexp.as_deref());
        final_status(v, "reject_status_code", self.reject_status_code);
    }
}

#[derive(Debug, Deserialize)]
pub struct AddCorrelationId {
    pub trust_incoming: Option<bool>,
}

impl FilterConfig for AddCorrelationId {
    fn summary(&self, name: &str) -> String {
        let trusts = if self.trust_incoming == Some(true) {
            " (trusts incoming)"
        } else {
            ""
        };
        format!("{name}: X-Correlation-Id{trusts}")
    }

    fn validate(&self, _: &mut Validation) {}
}

#[derive(Debug, Deserialize)]
pub struct ReturnResponse {
    pub status: Option<HttpStatus>,
    pub content_type: Option<String>,
    pub body: Option<String>,
}

impl FilterConfig for ReturnResponse {
    fn summary(&self, name: &str) -> String {
        let content_type = self.content_type.as_deref().unwrap_or(TEXT_PLAIN_UTF8);
        format!("{name}: {} [{content_type}]", code(self.status))
    }

    fn validate(&self, v: &mut Validation) {
        v.required("status", self.status.as_ref())
            .required("body", self.body.as_ref());
        final_status(v, "status", self.status);
        if let Some(content_type) = self.content_type.as_deref() {
            v.not_blank("content_type", Some(content_type))
                .safe_header_text("content_type", Some(content_type));
        }
    }
}

#[derive(Debug, Deserialize)]
pub struct RequestSizeLimit {
    pub max_size: Option<DataSize>,
}

impl FilterConfig for RequestSizeLimit {
    fn summary(&self, name: &str) -> String {
        format!(
            "{name} ({})",
            r7_config::human_units::format_size(self.max_size.map_or(0, |s| s.0))
        )
    }

    fn validate(&self, v: &mut Validation) {
        v.require_positive_size("max_size", self.max_size.map(|s| s.0));
    }
}

#[derive(Debug, Deserialize)]
pub struct SetResponseCookie {
    pub name: Option<String>,
    pub value: Option<String>,
    pub domain: Option<String>,
    pub path: Option<String>,
    pub max_age: Option<ConfigDuration>,
    pub secure: Option<bool>,
    pub http_only: Option<bool>,
    pub same_site: Option<String>,
}

impl FilterConfig for SetResponseCookie {
    fn summary(&self, name: &str) -> String {
        format!("{name}: {}={MASK}", text(&self.name))
    }

    fn validate(&self, v: &mut Validation) {
        let same_site = self.same_site.as_deref().unwrap_or("Lax");
        let (value, domain, path) = (self.value.as_deref(), self.domain.as_deref(), self.path.as_deref());
        v.sensitive(&["value"])
            .required("name", self.name.as_ref())
            .required("value", self.value.as_ref())
            .http_token("name", self.name.as_deref())
            .safe_header_text("value", value)
            .safe_header_text("domain", domain)
            .safe_header_text("path", path)
            .safe_header_text("same_site", Some(same_site))
            .excludes_char("value", value, ';', "cookie value cannot contain ';'")
            .excludes_char("domain", domain, ';', "cookie domain cannot contain ';'")
            .excludes_char("path", path, ';', "cookie path cannot contain ';'")
            .excludes_char("value", value, '\t', "cookie value cannot contain a tab character")
            .excludes_char("domain", domain, '\t', "cookie domain cannot contain a tab character")
            .excludes_char("path", path, '\t', "cookie path cannot contain a tab character");
        let is = |name: &str| same_site.eq_ignore_ascii_case(name);
        if !is("Strict") && !is("Lax") && !is("None") {
            v.invalid_text("same_site", Some(same_site), "Must be Strict, Lax, or None");
        } else if is("None") && !self.secure.unwrap_or(true) {
            v.invalid_text("same_site", Some(same_site), "SameSite=None requires secure: true");
        }
    }
}

#[derive(Debug, Deserialize)]
pub struct Cors {
    pub allowed_origins: Option<Vec<Option<String>>>,
    pub allowed_methods: Option<Vec<Option<String>>>,
    pub allowed_headers: Option<Vec<Option<String>>>,
    pub max_age: Option<ConfigDuration>,
    pub allow_credentials: Option<bool>,
}

/// Why no browser sends this `Origin`: it is compared as sent, `scheme://host` with a port that
/// is not the scheme's own, or `null`.
fn origin_problem(origin: &str) -> Option<&'static str> {
    if origin == "null" {
        return None;
    }
    if origin.contains(',') {
        return Some("give each origin an entry of its own in the list");
    }
    let Some((scheme, host)) = origin.split_once("://").filter(|(s, h)| !s.is_empty() && !h.is_empty()) else {
        return Some("must start with its scheme, such as https://app.example.com");
    };
    if host.contains('*') {
        return Some("cannot hold a wildcard: list each origin, or '*' alone for every one");
    }
    if host.contains(['/', '?', '#', '@']) {
        return Some("must end after the host and port, without a '/' or a path");
    }
    let sent = |c: char| c.is_ascii_graphic() && !c.is_ascii_uppercase();
    (!scheme.chars().chain(host.chars()).all(sent))
        .then_some("must be written as browsers send it: lower case, without spaces, a name outside ASCII as xn--...")
}

impl FilterConfig for Cors {
    fn summary(&self, name: &str) -> String {
        // Sorted, so the summary does not depend on the order in the file
        let origins: std::collections::BTreeSet<&str> = self
            .allowed_origins
            .iter()
            .flatten()
            .flatten()
            .map(String::as_str)
            .collect();
        let shown = if origins.len() == 1 && origins.contains("*") {
            "*".to_owned()
        } else {
            origins.into_iter().collect::<Vec<_>>().join(", ")
        };
        format!("{name} (Origins: {shown})")
    }

    fn validate(&self, v: &mut Validation) {
        v.required("allowed_origins", self.allowed_origins.as_ref());
        v.required("allowed_methods", self.allowed_methods.as_ref());
        v.no_empty_entries("allowed_origins", self.allowed_origins.as_deref(), "an origin");
        v.no_empty_entries("allowed_methods", self.allowed_methods.as_deref(), "a method");
        v.no_empty_entries("allowed_headers", self.allowed_headers.as_deref(), "a header name");
        for (field, values) in [
            ("allowed_methods", &self.allowed_methods),
            ("allowed_headers", &self.allowed_headers),
        ] {
            for value in values.iter().flatten().flatten() {
                v.safe_header_text(field, Some(value));
            }
        }
        let origins = || self.allowed_origins.iter().flatten().flatten();
        for origin in origins().filter(|o| *o != "*") {
            if let Some(problem) = origin_problem(origin) {
                v.invalid_text("allowed_origins", Some(&uri::redacted(origin)), problem);
            }
        }
        if origins().any(|o| o == "*") && origins().any(|o| o != "*") {
            v.field_error(
                "allowed_origins",
                "'*' allows every origin only when it is the one entry: leave out the others, or it",
            );
        }
        // A duration is never negative here: the binder reads none
        let wildcard = self
            .allowed_origins
            .as_ref()
            .is_some_and(|o| o.iter().any(|o| o.as_deref() == Some("*")));
        if self.allow_credentials == Some(true) && wildcard {
            v.field_error(
                "allowed_origins",
                "Cannot use wildcard '*' for origins when allow_credentials is true.",
            );
        }
    }
}

#[derive(Debug, Deserialize)]
pub struct CircuitBreaker {
    pub failure_threshold: Option<i32>,
    pub cooldown_period: Option<ConfigDuration>,
    pub slow_call: Option<ConfigDuration>,
}

impl FilterConfig for CircuitBreaker {
    fn summary(&self, name: &str) -> String {
        format!(
            "{name}[failure_threshold={}, cooldown_period={}, slow_call={}]",
            self.failure_threshold.unwrap_or(0),
            duration(self.cooldown_period),
            self.slow_call
                .map_or_else(|| "off".to_owned(), |d| format_duration(d.0))
        )
    }

    fn validate(&self, v: &mut Validation) {
        if let Some(threshold) = self.failure_threshold {
            v.require_positive_int("failure_threshold", Some(i64::from(threshold)));
        }
        v.required("failure_threshold", self.failure_threshold.as_ref())
            .required("cooldown_period", self.cooldown_period.as_ref())
            // The filter holds it as an i64 of milliseconds.
            .at_most_duration("cooldown_period", self.cooldown_period.map(|d| d.0), MAX_MILLIS);
        if let Some(slow_call) = self.slow_call {
            v.require_positive_duration("slow_call", Some(slow_call.0), MAX_NANOS);
        }
    }
}

/// The largest `RateLimiter` capacity: a burst is counted in 32 bits
pub const RATE_LIMITER_MAX_CAPACITY: i64 = u32::MAX as i64;

#[derive(Debug, Deserialize)]
pub struct RateLimiter {
    pub capacity: Option<i64>,
    pub refill_tokens: Option<i64>,
    pub refill_period: Option<ConfigDuration>,
    pub max_buckets: Option<i64>,
    pub ipv6_prefix_length: Option<i32>,
}

impl FilterConfig for RateLimiter {
    fn summary(&self, name: &str) -> String {
        format!(
            "{name}[capacity={}, refill_tokens={}, refill_period={}]",
            self.capacity.unwrap_or(0),
            self.refill_tokens.unwrap_or(0),
            duration(self.refill_period)
        )
    }

    fn validate(&self, v: &mut Validation) {
        let prefix = self.ipv6_prefix_length.unwrap_or(64);
        if !(1..=128).contains(&prefix) {
            v.field_error("ipv6_prefix_length", "must be between 1 and 128");
        }
        v.require_positive_int("capacity", self.capacity)
            .require_positive_int("refill_tokens", self.refill_tokens);
        require_positive_duration(v, "refill_period", self.refill_period.map(|d| d.0));
        v.require_positive_int("max_buckets", Some(self.max_buckets.unwrap_or(10_000)));
        if v.has_errors() {
            return;
        }
        let (Some(capacity), Some(period), Some(tokens)) = (self.capacity, self.refill_period, self.refill_tokens)
        else {
            return;
        };
        // The limiter counts a burst in 32 bits
        if capacity > RATE_LIMITER_MAX_CAPACITY {
            v.field_error("capacity", format!("must be at most {RATE_LIMITER_MAX_CAPACITY}"));
            return;
        }
        // A period past Long.MAX_VALUE nanoseconds, or more than one token per nanosecond
        let nanos = match i64::try_from(period.0.as_nanos()) {
            Err(_) => {
                v.field_error(
                    "refill_period",
                    "must be at most 292 years, the longest period counted in nanoseconds",
                );
                return;
            }
            Ok(nanos) if tokens > nanos => {
                v.field_error(
                    "refill_period",
                    "refill_tokens per refill_period must be at most 1 token per nanosecond",
                );
                return;
            }
            Ok(nanos) => nanos,
        };
        // An empty bucket's refill is its expiry, so it must be a time in nanoseconds
        // ceil(capacity / refill_tokens), both positive, written so it cannot overflow
        let refill_periods = (capacity - 1) / tokens + 1;
        if refill_periods.checked_mul(nanos).is_none() {
            v.field_error(
                "capacity",
                "capacity / refill_tokens refill periods must come to at most 292 years, the longest time counted in nanoseconds",
            );
        }
    }
}

#[derive(Debug, Deserialize)]
pub struct RewritePath {
    pub regexp: Option<String>,
    pub replacement: Option<String>,
}

impl RewritePath {
    fn parts(&self) -> Option<Result<Vec<Part>, String>> {
        let pattern = regex::compile(self.regexp.as_deref()?).ok()?;
        Some(template::rewrite_parts(&pattern, self.replacement.as_deref()?))
    }
}

impl FilterConfig for RewritePath {
    fn summary(&self, name: &str) -> String {
        format!(
            "{name}: {} -> {}",
            text(&self.regexp),
            template::masked(text(&self.replacement))
        )
    }

    fn validate(&self, v: &mut Validation) {
        regex::required_regexp(v, "regexp", self.regexp.as_deref());
        v.required("replacement", self.replacement.as_ref());
        if let Some(Err(message)) = self.parts() {
            v.field_error("replacement", message);
        }
    }

    fn sets_query(&self) -> bool {
        matches!(self.parts(), Some(Ok(parts)) if parts.contains(&Part::QueryStart))
    }

    fn host_names(&self) -> Vec<String> {
        match self.parts() {
            Some(Ok(parts)) => template::host_names(&parts),
            _ => Vec::new(),
        }
    }
}

#[derive(Debug, Deserialize)]
pub struct TemplateRedirect {
    pub source: Option<String>,
    pub target: Option<String>,
    pub status: Option<HttpStatus>,
}

const REDIRECT_STATUSES: [u16; 5] = [301, 302, 303, 307, 308];

/// A target with no safe origin.
const NO_AUTHORITY: isize = -2;

impl TemplateRedirect {
    /// The target read against the groups of `source`; `None` without a target, or when `source`
    /// does not compile, which is reported as its own.
    fn parts(&self) -> Option<Result<Vec<Part>, String>> {
        // No source, or a blank one, gives the template no groups
        let pattern = match self.source.as_deref().filter(|s| !is_blank(s)) {
            None => None,
            Some(source) => Some(regex::compile(source).ok()?),
        };
        let groups = pattern.as_ref().map_or_else(Groups::none, Groups::of);
        Some(template::parse(self.target.as_deref()?, &groups, true))
    }
}

impl FilterConfig for TemplateRedirect {
    fn host_names(&self) -> Vec<String> {
        match self.parts() {
            Some(Ok(parts)) => template::host_names(&parts),
            _ => Vec::new(),
        }
    }

    fn summary(&self, name: &str) -> String {
        format!("{name}: {} -> {}", self.status.map_or(302, |s| s.0), text(&self.target))
    }

    fn validate(&self, v: &mut Validation) {
        v.not_blank("target", self.target.as_deref())
            .safe_header_text("target", self.target.as_deref());
        if let Some(source) = self.source.as_deref() {
            regex::required_regexp(v, "source", Some(source));
        }
        let code = self.status.map_or(302, |s| s.0);
        if !REDIRECT_STATUSES.contains(&code) {
            v.invalid_value(
                "status",
                Some(&code.to_string()),
                "must be a redirect status: 301, 302, 303, 307 or 308",
            );
        }
        let Some(target) = self.target.as_deref() else {
            return;
        };
        if let Some(Err(message)) = self.parts() {
            v.field_error("target", message);
        }
        let separator = target.find("://");
        let first = target.chars().next();
        let last = target.chars().last();
        let origin_end = origin_end(target);
        if first.is_some_and(is_ascii_whitespace) || last.is_some_and(is_ascii_whitespace) {
            v.invalid_text(
                "target",
                Some(&uri::redacted(target)),
                "a redirect target must not start or end with whitespace, which browsers strip before following it",
            );
        } else if let Some(separator) = separator.filter(|s| *s > 0)
            && is_in_scheme_position(target, separator)
            && has_placeholder(&target[..separator])
        {
            v.invalid_text(
                "target",
                Some(&uri::redacted(target)),
                "the scheme of a redirect target must be literal: a capture group or query value there lets any request choose where it is redirected to",
            );
        } else if origin_end == NO_AUTHORITY {
            v.invalid_text(
                "target",
                Some(&uri::redacted(target)),
                "a redirect target must be a path, //host... or http(s)://host...: other schemes (javascript:, data:), a scheme without '//' and a host, or an empty host are not a safe origin",
            );
        } else if origin_end >= 0 && has_placeholder(&target[..origin_end as usize]) {
            v.invalid_text(
                "target",
                Some(&uri::redacted(target)),
                "the scheme and host of a redirect target must be literal: a capture group or query value there lets any request choose where it is redirected to",
            );
        }
    }
}

fn is_ascii_whitespace(c: char) -> bool {
    matches!(c, ' ' | '\t' | '\n' | '\u{c}' | '\r')
}

/// Whether a computed `location` keeps the scheme and host the `template` wrote, or stays a path
/// when the template is one.
pub fn stays_on_template_origin(template: &str, location: &str) -> bool {
    if location.starts_with(is_ascii_whitespace) || location.ends_with(is_ascii_whitespace) {
        return false;
    }
    let template_end = origin_end(template);
    if template_end == NO_AUTHORITY {
        return false;
    }
    if template_end < 0 {
        return scheme_end(location).is_none()
            && !location.starts_with("//")
            && !location.starts_with("/\\")
            && !location.starts_with('\\');
    }
    let end = template_end as usize;
    origin_end(location) == template_end && location.as_bytes()[..end].eq_ignore_ascii_case(&template.as_bytes()[..end])
}

fn is_in_scheme_position(target: &str, separator: usize) -> bool {
    !target[..separator].contains(['/', '?', '#', '\\'])
}

fn has_placeholder(text: &str) -> bool {
    text.contains(['$', '{'])
}

/// Where the scheme and host of a target end (a byte index), -1 for a path, or [`NO_AUTHORITY`].
fn origin_end(target: &str) -> isize {
    let start = if target.starts_with("//") {
        2
    } else {
        let Some(scheme_end) = scheme_end(target) else {
            return -1;
        };
        let scheme = &target[..scheme_end];
        let web = scheme.eq_ignore_ascii_case("http") || scheme.eq_ignore_ascii_case("https");
        if !web || !target[scheme_end + 1..].starts_with("//") {
            return NO_AUTHORITY;
        }
        scheme_end + 3
    };
    let end = target[start..]
        .find(['/', '?', '#', '\\'])
        .map_or(target.len(), |i| i + start);
    if end > start { end as isize } else { NO_AUTHORITY }
}

fn scheme_end(value: &str) -> Option<usize> {
    let mut chars = value.char_indices();
    let (_, first) = chars.next()?;
    if !first.is_ascii_alphabetic() {
        return None;
    }
    for (i, c) in chars {
        if c == ':' {
            return Some(i);
        }
        if !(c.is_ascii_alphanumeric() || matches!(c, '+' | '-' | '.')) {
            return None;
        }
    }
    None
}

#[derive(Debug, Deserialize)]
pub struct StaticContent {
    pub directories: Option<Vec<Option<String>>>,
    pub follow_symlinks: Option<bool>,
    pub serve_hidden_files: Option<bool>,
    pub fallback: Option<String>,
}

const WELL_KNOWN: &str = ".well-known";

impl FilterConfig for StaticContent {
    fn validate(&self, v: &mut Validation) {
        v.required("directories", self.directories.as_ref());
        let Some(directories) = &self.directories else {
            return;
        };
        if v.has_errors() {
            return;
        }
        if directories.is_empty() {
            v.invalid_text("directories", Some("[]"), "List at least one directory");
            return;
        }
        v.no_empty_entries("directories", Some(directories), "a directory");
        let mut seen = HashSet::new();
        for directory in directories {
            match directory.as_deref() {
                Some(d) if Path::new(d).is_dir() => {
                    if !seen.insert(real_path(Path::new(d))) {
                        v.invalid_text(
                            "directories",
                            Some(d),
                            &format!("Directory {} is listed more than once", absolute(d).display()),
                        );
                    }
                }
                Some(d) => v.invalid_text(
                    "directories",
                    Some(d),
                    &format!("Directory {} not found", absolute(d).display()),
                ),
                None => {}
            }
        }
        if let Some(fallback) = &self.fallback
            && !v.has_errors()
        {
            self.validate_fallback(fallback, directories, v);
        }
    }
}

impl StaticContent {
    fn validate_fallback(&self, file: &str, directories: &[Option<String>], v: &mut Validation) {
        let directories: Vec<&Path> = directories.iter().flatten().map(Path::new).collect();
        let follow = self.follow_symlinks.unwrap_or(false);
        match relative_file(file) {
            None => v.invalid_text(
                "fallback",
                Some(file),
                "Must name a file relative to the directories, such as index.html",
            ),
            Some(_) if !self.serve_hidden_files.unwrap_or(false) && is_hidden(file) => {
                v.invalid_text(
                    "fallback",
                    Some(file),
                    "Names a hidden file, which this route does not serve",
                );
            }
            Some(relative) if !directories.iter().any(|d| d.join(&relative).is_file()) => {
                v.invalid_text("fallback", Some(file), &format!("No directory has {file}"));
            }
            Some(relative) if !directories.iter().any(|d| servable(d, &relative, follow)) => v.invalid_text(
                "fallback",
                Some(file),
                "Reached only through a symlink, which this route does not follow",
            ),
            Some(_) => {}
        }
    }
}

/// Against the working directory, not normalized.
fn absolute(directory: &str) -> PathBuf {
    let path = Path::new(directory);
    if path.is_absolute() {
        path.to_owned()
    } else {
        std::env::current_dir().map_or_else(|_| path.to_owned(), |cwd| cwd.join(path))
    }
}

fn real_path(directory: &Path) -> PathBuf {
    std::fs::canonicalize(directory).unwrap_or_else(|_| absolute(&directory.to_string_lossy()))
}

/// A relative file path with no empty or `..` segment, or `None`.
fn relative_file(file: &str) -> Option<PathBuf> {
    if file.is_empty() || file.ends_with('/') || file.split('/').any(|s| s.is_empty() || s == "..") {
        return None;
    }
    let path = Path::new(file);
    let escapes = path
        .components()
        .any(|c| matches!(c, Component::ParentDir | Component::RootDir | Component::Prefix(_)));
    (!path.is_absolute() && !escapes && !file.contains('\0')).then(|| path.to_owned())
}

/// Whether a segment of `relative` starts with `.`, other than `.well-known`.
fn is_hidden(relative: &str) -> bool {
    relative
        .split('/')
        .any(|segment| segment.starts_with('.') && segment != WELL_KNOWN)
}

/// Whether `file` is a regular file under `directory` that the server would serve, by its
/// symlink rule.
fn servable(directory: &Path, file: &Path, follow_symlinks: bool) -> bool {
    if !follow_symlinks {
        let mut current = directory.to_owned();
        for segment in file.components() {
            current.push(segment);
            if current.symlink_metadata().is_ok_and(|m| m.file_type().is_symlink()) {
                return false;
            }
        }
    }
    directory.join(file).is_file()
}

#[derive(Debug, Deserialize)]
pub struct BasicAuth {
    pub users: Option<Vec<Option<String>>>,
    pub realm: Option<String>,
    pub forward_credentials: Option<bool>,
}

const DEFAULT_REALM: &str = "Secure Area";
const MIN_COST: u32 = 4;
const MAX_COST: u32 = 31;

impl FilterConfig for BasicAuth {
    fn summary(&self, name: &str) -> String {
        // One entry per user name
        let users: HashSet<&str> = self
            .users
            .iter()
            .flatten()
            .flatten()
            .map(|entry| entry.split_once(':').map_or(entry.as_str(), |(user, _)| user))
            .collect();
        let realm = self.realm.as_deref().filter(|r| !is_blank(r)).unwrap_or(DEFAULT_REALM);
        format!("{name} ({} users, realm '{realm}')", users.len())
    }

    fn validate(&self, v: &mut Validation) {
        v.not_empty("users", self.users.as_deref());
        let Some(users) = &self.users else {
            return;
        };
        let mut seen = HashSet::new();
        for (i, entry) in users.iter().enumerate() {
            let property = format!("users[{i}]");
            let Some(entry) = entry.as_deref().filter(|e| !is_blank(e)) else {
                v.field_error(&property, format!("'{property}' cannot be blank"));
                continue;
            };
            let separator = entry.find(':');
            let Some(separator) = separator.filter(|s| *s > 0 && *s != entry.len() - 1) else {
                v.invalid_text(&property, Some(REDACTED), "expected 'username:bcrypt-hash'");
                continue;
            };
            let username = &entry[..separator];
            if let Err(message) = require_valid_hash(&entry[separator + 1..]) {
                v.invalid_text(&property, Some(username), &message);
                continue;
            }
            if !seen.insert(username) {
                v.invalid_text(&property, Some(username), "duplicate username");
            }
        }
        validate_realm(v, self.realm.as_deref());
    }
}

/// A Basic challenge's realm, as `BasicAuth` and `ClientCredentials` send it: blank is the
/// default, and it has no control character but a tab.
fn validate_realm(v: &mut Validation, realm: Option<&str>) {
    let realm = realm.filter(|r| !is_blank(r)).unwrap_or(DEFAULT_REALM);
    if let Some((index, c)) = realm
        .chars()
        .enumerate()
        .find(|(_, c)| c.is_ascii_control() && *c != '\t')
    {
        v.invalid_text(
            "realm",
            Some(realm),
            &format!(
                "character U+{:04X} at index {index} cannot appear in an HTTP challenge",
                u32::from(c)
            ),
        );
    }
}

/// `$2[abxy]$NN$` and 53 characters of bcrypt's alphabet, with a cost from 4 to 31.
fn require_valid_hash(hash: &str) -> Result<(), String> {
    let bytes = hash.as_bytes();
    let shaped = bytes.len() == 60
        && hash.starts_with("$2")
        && matches!(bytes[2], b'a' | b'b' | b'x' | b'y')
        && bytes[3] == b'$'
        && bytes[4].is_ascii_digit()
        && bytes[5].is_ascii_digit()
        && bytes[6] == b'$'
        && bytes[7..]
            .iter()
            .all(|b| b.is_ascii_alphanumeric() || *b == b'.' || *b == b'/');
    if !shaped {
        return Err(
            "not a bcrypt hash in modular crypt format ($2y$<cost>$<53 chars>), use 'htpasswd -B' to generate one"
                .to_owned(),
        );
    }
    let cost: u32 = hash[4..6].parse().unwrap_or_default();
    if !(MIN_COST..=MAX_COST).contains(&cost) {
        return Err(format!(
            "bcrypt cost {cost} is outside the supported range {MIN_COST}-{MAX_COST}"
        ));
    }
    Ok(())
}

#[derive(Debug, Deserialize)]
pub struct TrustedIssuer {
    pub issuer: Option<String>,
    pub jwks_url: Option<String>,
}

#[derive(Debug, Deserialize)]
pub struct JwtAuth {
    pub jwks_url: Option<String>,
    pub issuer: Option<String>,
    pub issuers: Option<Vec<Option<TrustedIssuer>>>,
    pub audience: Option<String>,
    pub username_claim: Option<String>,
    pub clock_skew_seconds: Option<i32>,
    pub jwks_cache_duration: Option<ConfigDuration>,
    pub forward_credentials: Option<bool>,
    pub forward_claims_as_headers: Option<Pairs>,
}

const MAX_CLOCK_SKEW_SECONDS: i32 = 300;
const MIN_JWKS_CACHE_DURATION: Duration = Duration::from_secs(60);

impl FilterConfig for JwtAuth {
    fn summary(&self, name: &str) -> String {
        match self.issuers.as_deref() {
            Some(issuers) if issuers.len() != 1 => format!("{name}: {} issuers", issuers.len()),
            Some(issuers) => {
                let only = issuers[0].as_ref();
                format!(
                    "{name}: {}",
                    uri::with_masked_query(&jwks_url_of(
                        only.and_then(|i| i.jwks_url.as_deref()),
                        only.and_then(|i| i.issuer.as_deref())
                    ))
                )
            }
            None => format!(
                "{name}: {}",
                uri::with_masked_query(&jwks_url_of(self.jwks_url.as_deref(), self.issuer.as_deref()))
            ),
        }
    }

    fn validate(&self, v: &mut Validation) {
        match &self.issuers {
            None => {
                v.not_blank("jwks_url", self.jwks_url.as_deref());
                v.not_blank("issuer", self.issuer.as_deref());
                if let Some(url) = self.jwks_url.as_deref().filter(|u| !is_blank(u)) {
                    validate_http_url(v, "jwks_url", url);
                }
            }
            Some(issuers) => self.validate_issuers(issuers, v),
        }
        v.not_blank("audience", self.audience.as_deref());
        if let Some(skew) = self.clock_skew_seconds
            && !(0..=MAX_CLOCK_SKEW_SECONDS).contains(&skew)
        {
            v.invalid_value(
                "clock_skew_seconds",
                Some(&skew.to_string()),
                &format!("Must be between 0 and {MAX_CLOCK_SKEW_SECONDS}"),
            );
        }
        if let Some(cache) = self.jwks_cache_duration
            && cache.0 < MIN_JWKS_CACHE_DURATION
        {
            v.invalid_value(
                "jwks_cache_duration",
                Some(&format_duration(cache.0)),
                &format!(
                    "Must be at least {}, or the keys are fetched again on practically every request",
                    format_duration(MIN_JWKS_CACHE_DURATION)
                ),
            );
        }
        let mut targets = HashSet::new();
        for (claim, header) in self.forward_claims_as_headers.iter().flat_map(|p| p.0.iter()) {
            let property = format!("forward_claims_as_headers[{claim}]");
            let header = header.as_deref();
            v.not_blank(&property, header).http_token(&property, header);
            if let Some(header) = header {
                names::not_framing(&property, header, v);
            }
            if header.is_some_and(|h| h.eq_ignore_ascii_case("authorization")) {
                v.invalid_text(
                    &property,
                    header,
                    "Must not be Authorization; forward_credentials decides whether the client's token reaches the upstream",
                );
            } else if let Some(h) = header
                && !targets.insert(h.to_lowercase().replace('_', "-"))
            {
                v.invalid_text(&property, header, "Is the target of another claim already");
            }
        }
    }
}

impl JwtAuth {
    fn validate_issuers(&self, issuers: &[Option<TrustedIssuer>], v: &mut Validation) {
        if self.issuer.is_some() || self.jwks_url.is_some() {
            v.field_error(
                "issuers",
                "'issuers' replaces 'issuer' and 'jwks_url': set either the list or those two, not both",
            );
        }
        v.not_empty("issuers", Some(issuers));
        let mut seen = HashSet::new();
        for (index, entry) in issuers.iter().enumerate() {
            let property = format!("issuers[{index}]");
            let Some(entry) = entry else {
                v.field_error(
                    &property,
                    format!("'{property}' is empty; each entry needs an 'issuer'"),
                );
                continue;
            };
            let issuer_property = format!("{property}.issuer");
            v.not_blank(&issuer_property, entry.issuer.as_deref());
            let Some(issuer) = entry.issuer.as_deref().filter(|i| !is_blank(i)) else {
                continue;
            };
            if !seen.insert(issuer) {
                v.invalid_text(&issuer_property, Some(&uri::redacted(issuer)), "Is listed already");
            }
            if let Some(url) = entry.jwks_url.as_deref() {
                let url_property = format!("{property}.jwks_url");
                v.not_blank(&url_property, Some(url));
                if !is_blank(url) {
                    validate_http_url(v, &url_property, url);
                }
            } else if !is_derivable_issuer(issuer) {
                v.invalid_text(
                    &issuer_property,
                    Some(&uri::redacted(issuer)),
                    "Must be an https URL (http only for a loopback host) with a host and no user info, query or fragment for jwks_url to be derived from it; otherwise set jwks_url",
                );
            }
        }
    }
}

#[derive(Debug, Deserialize)]
pub struct ClientCredentials {
    pub token_url: Option<String>,
    pub jwks_url: Option<String>,
    pub issuer: Option<String>,
    pub audience: Option<String>,
    pub scope: Option<String>,
    pub realm: Option<String>,
    pub max_concurrent_exchanges: Option<i32>,
}

pub const DEFAULT_MAX_CONCURRENT_EXCHANGES: i32 = 16;
const MAX_MAX_CONCURRENT_EXCHANGES: i32 = 1024;

impl ClientCredentials {
    /// The keys the returned token is verified against: as set, or the issuer's Keycloak path.
    pub fn keys_url(&self) -> String {
        jwks_url_of(self.jwks_url.as_deref(), self.issuer.as_deref())
    }
}

impl FilterConfig for ClientCredentials {
    fn summary(&self, name: &str) -> String {
        format!("{name}: {}", without_query(text(&self.token_url)))
    }

    fn validate(&self, v: &mut Validation) {
        v.not_blank("token_url", self.token_url.as_deref());
        v.not_blank("issuer", self.issuer.as_deref());
        v.not_blank("audience", self.audience.as_deref());
        if let Some(url) = self.token_url.as_deref().filter(|u| !is_blank(u)) {
            // Checked first and alone, since every other check quotes the URL: the client's own
            // secret is sent to it, and one written into it would show in the message
            if url.contains('@') {
                v.invalid_text(
                    "token_url",
                    Some(REDACTED),
                    "Must not contain '@': credentials in the URL would show in diagnostics",
                );
            } else if url.contains(['?', '#']) {
                // Refused rather than masked: a token endpoint takes its parameters in the body,
                // and a key in the query would show wherever the URL is shown
                v.invalid_text(
                    "token_url",
                    Some(REDACTED),
                    "Must not have a query or fragment: the grant's parameters go in the request body",
                );
            } else {
                validate_http_url(v, "token_url", url);
            }
        }
        match self.jwks_url.as_deref() {
            Some(url) => {
                v.not_blank("jwks_url", Some(url));
                if !is_blank(url) {
                    validate_http_url(v, "jwks_url", url);
                }
            }
            None => {
                if let Some(issuer) = self.issuer.as_deref().filter(|i| !is_blank(i))
                    && !is_derivable_issuer(issuer)
                {
                    v.invalid_text(
                        "issuer",
                        Some(&uri::redacted(issuer)),
                        "Must be an https URL (http only for a loopback host) with a host and no user info, query or fragment for jwks_url to be derived from it; otherwise set jwks_url",
                    );
                }
            }
        }
        if let Some(scope) = self.scope.as_deref()
            && !is_scope(scope)
        {
            v.invalid_text(
                "scope",
                Some(scope),
                "Must be scope names separated by single spaces, without quotes or backslashes",
            );
        }
        validate_realm(v, self.realm.as_deref());
        if let Some(max) = self.max_concurrent_exchanges
            && !(1..=MAX_MAX_CONCURRENT_EXCHANGES).contains(&max)
        {
            v.invalid_value(
                "max_concurrent_exchanges",
                Some(&max.to_string()),
                &format!("Must be between 1 and {MAX_MAX_CONCURRENT_EXCHANGES}"),
            );
        }
    }
}

/// RFC 6749 §3.3: scope tokens of `%x21 / %x23-5B / %x5D-7E`, separated by single spaces.
fn is_scope(scope: &str) -> bool {
    let token = |t: &str| {
        !t.is_empty()
            && t.bytes()
                .all(|b| b == 0x21 || (0x23..=0x5B).contains(&b) || (0x5D..=0x7E).contains(&b))
    };
    scope.split(' ').all(token)
}

/// A URL as a summary or a log line shows it: without its query, which could carry a key.
pub fn without_query(url: &str) -> &str {
    url.split_once(['?', '#']).map_or(url, |(before, _)| before)
}

fn is_secure_scheme(scheme: &str, host: &str) -> bool {
    if scheme.eq_ignore_ascii_case("https") {
        return true;
    }
    if !scheme.eq_ignore_ascii_case("http") {
        return false;
    }
    let bare = host.strip_prefix('[').and_then(|h| h.strip_suffix(']')).unwrap_or(host);
    bare.eq_ignore_ascii_case("localhost") || bare == "::1" || bare == "0:0:0:0:0:0:0:1" || is_loopback_v4(bare)
}

/// `127(\.\d{1,3}){3}`, with ASCII digits.
fn is_loopback_v4(host: &str) -> bool {
    let parts: Vec<&str> = host.split('.').collect();
    parts.len() == 4
        && parts[0] == "127"
        && parts[1..]
            .iter()
            .all(|p| (1..=3).contains(&p.len()) && p.bytes().all(|b| b.is_ascii_digit()))
}

fn is_derivable_issuer(issuer: &str) -> bool {
    // User info would be carried into the derived jwks_url
    !uri::has_user_info(issuer)
        && uri::parse(issuer).is_ok_and(|u| {
            u.host.as_deref().is_some_and(|h| {
                uri::host_problem(h).is_none() && u.scheme.as_deref().is_some_and(|s| is_secure_scheme(s, h))
            }) && u.query.is_none()
                && u.fragment.is_none()
        })
}

fn validate_http_url(v: &mut Validation, property: &str, value: &str) {
    if uri::has_user_info(value) {
        v.invalid_text(
            property,
            Some(&uri::redacted(value)),
            "Must not hold user info (user:password@)",
        );
        return;
    }
    let Ok(uri) = uri::parse(value) else {
        v.invalid_text(property, Some(&uri::redacted(value)), "Not a valid URL");
        return;
    };
    let Some(scheme) = uri
        .scheme
        .as_deref()
        .filter(|s| s.eq_ignore_ascii_case("http") || s.eq_ignore_ascii_case("https"))
    else {
        v.invalid_text(property, Some(&uri::redacted(value)), "Must be an http or https URL");
        return;
    };
    let Some(host) = uri.host.as_deref() else {
        v.invalid_text(property, Some(&uri::redacted(value)), "Must contain a valid host");
        return;
    };
    if let Some(problem) = uri::host_problem(host) {
        let mut message = problem.to_owned();
        message[..1].make_ascii_uppercase();
        v.invalid_text(property, Some(&uri::redacted(value)), &message);
        return;
    }
    if !is_secure_scheme(scheme, host) {
        v.invalid_text(
            property,
            Some(&uri::redacted(value)),
            "Must be https; plain http is accepted only for a loopback host",
        );
    }
}

/// A mapping of text to text as written, in its order; a value may be null.
#[derive(Debug)]
pub struct Pairs(pub Vec<(String, Option<String>)>);

impl<'de> Deserialize<'de> for Pairs {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct PairsVisitor;
        impl<'de> Visitor<'de> for PairsVisitor {
            type Value = Pairs;

            fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("a mapping")
            }

            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Pairs, A::Error> {
                let mut pairs = Vec::new();
                while let Some((key, value)) = map.next_entry::<String, Option<String>>()? {
                    pairs.push((key, value));
                }
                Ok(Pairs(pairs))
            }
        }
        deserializer.deserialize_map(PairsVisitor)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn origins_that_browsers_send_are_taken() {
        for origin in [
            "https://app.example.com",
            "http://localhost:3000",
            "http://[::1]:8080",
            "null",
            "chrome-extension://abcdef",
        ] {
            assert_eq!(origin_problem(origin), None, "{origin}");
        }
    }
}
