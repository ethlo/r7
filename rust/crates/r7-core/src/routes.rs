//! `routes.yaml` as written: the root, groups and routes, their upstreams and journal blocks, with
//! Java's checks before binding (`RoutesTreeCheck`) and its validation of each part.

use std::fmt;
use std::sync::Arc;
use std::time::Duration;

use r7_config::bind::{ConfigDuration, DataSize};
use r7_config::validation::{Validation, is_blank};
use r7_config::yaml::Node;
use serde::Deserialize;
use serde::de::{self, Deserializer};

use crate::uri;

/// The route id requests refused before routing are journaled under, reserved for them.
pub const UNROUTED_ROUTE_ID: &str = "<unrouted>";

#[derive(Debug, Clone, Default, Deserialize)]
pub struct RoutesDefinition {
    pub version: Option<String>,
    pub filters: Option<Vec<FilterDefinition>>,
    pub upstream: Option<UpstreamConfig>,
    pub journal: Option<JournalDefinition>,
    pub routes: Option<Vec<RouteEntry>>,
    pub unrouted: Option<UnroutedDefinition>,
}

/// An entry of `routes`: a group when it names `group`, else a route.
#[derive(Debug, Clone, Deserialize)]
#[serde(rename = "r7::RouteEntry")]
pub enum RouteEntry {
    #[serde(rename = "route")]
    Route(RouteDefinition),
    #[serde(rename = "group")]
    Group(GroupDefinition),
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct GroupDefinition {
    pub group: Option<String>,
    pub r#match: Option<ConditionDefinition>,
    pub filters: Option<Vec<FilterDefinition>>,
    pub upstream: Option<UpstreamConfig>,
    pub journal: Option<JournalDefinition>,
    pub routes: Option<Vec<RouteDefinition>>,
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct RouteDefinition {
    pub id: Option<String>,
    pub upstream: Option<UpstreamConfig>,
    pub r#match: Option<ConditionDefinition>,
    pub journal: Option<JournalDefinition>,
    pub filters: Option<Vec<FilterDefinition>>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
pub enum Strategy {
    #[serde(rename = "ROUND_ROBIN")]
    RoundRobin,
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct UpstreamConfig {
    pub strategy: Option<Strategy>,
    pub health_check: Option<HealthCheckConfig>,
    pub timeouts: Option<TimeoutConfig>,
    /// Shared with every route that inherits them: a clone copies a handle, not the URLs.
    pub targets: Option<Arc<[TargetConfig]>>,
    pub fallback: Option<FallbackConfig>,
    pub preserve_host: Option<bool>,
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct TargetConfig {
    pub url: Option<String>,
}

#[derive(Debug, Clone, Copy, Default, Deserialize)]
pub struct TimeoutConfig {
    pub read: Option<ConfigDuration>,
    pub connect: Option<ConfigDuration>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
pub enum TargetStateOverride {
    #[serde(rename = "NONE")]
    None,
    #[serde(rename = "FORCE_UP")]
    ForceUp,
    #[serde(rename = "FORCE_DOWN")]
    ForceDown,
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct HealthCheckConfig {
    pub path: Option<String>,
    pub interval: Option<ConfigDuration>,
    pub fall: Option<i32>,
    pub rise: Option<i32>,
    pub r#override: Option<TargetStateOverride>,
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct FallbackConfig {
    pub route_id: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Deserialize)]
pub enum JournalLevel {
    #[serde(rename = "NONE")]
    None,
    #[serde(rename = "METADATA")]
    Metadata,
    #[serde(rename = "HEADERS")]
    Headers,
    #[serde(rename = "FULL")]
    Full,
}

impl JournalLevel {
    pub fn name(self) -> &'static str {
        match self {
            JournalLevel::None => "NONE",
            JournalLevel::Metadata => "METADATA",
            JournalLevel::Headers => "HEADERS",
            JournalLevel::Full => "FULL",
        }
    }
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct JournalDefinition {
    pub request: Option<JournalDirectionDefinition>,
    pub response: Option<JournalDirectionDefinition>,
    pub on_request: Option<Vec<Option<JournalRuleDefinition>>>,
    pub on_response: Option<Vec<Option<JournalRuleDefinition>>>,
}

#[derive(Debug, Clone, Copy, Default, Deserialize)]
pub struct JournalDirectionDefinition {
    pub level: Option<JournalLevel>,
    pub truncate_body_at: Option<DataSize>,
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct JournalRuleDefinition {
    pub id: Option<String>,
    pub r#match: Option<ConditionDefinition>,
    pub request: Option<JournalDirectionDefinition>,
    pub response: Option<JournalDirectionDefinition>,
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct UnroutedDefinition {
    pub journal: Option<JournalDefinition>,
}

/// An entry of `filters`: a filter's name alone, or a mapping of one filter's name to its settings.
#[derive(Debug, Clone)]
pub struct FilterDefinition {
    pub name: String,
    /// The settings as written; an empty mapping for a filter named alone or with no value.
    pub args: Node,
}

const FILTER_EXPECTED: &str = "expected a filter name, or a mapping of one filter name to its settings";

impl<'de> Deserialize<'de> for FilterDefinition {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let raw = Node::deserialize(deserializer)?;
        let empty = || Node::Map(Vec::new());
        match raw {
            Node::Str(name) => Ok(FilterDefinition { name, args: empty() }),
            Node::Map(entries) if entries.is_empty() => {
                Err(de::Error::custom(format!("{FILTER_EXPECTED}, got an empty mapping")))
            }
            Node::Map(entries) if entries.len() > 1 => {
                let names: Vec<&str> = entries.iter().map(|(k, _)| k.as_str()).collect();
                Err(de::Error::custom(format!(
                    "names {} filters in one entry ({}); write each filter as a list entry of its own",
                    entries.len(),
                    names.join(", ")
                )))
            }
            Node::Map(mut entries) => {
                let (name, args) = entries.remove(0);
                let args = if args == Node::Null { empty() } else { args };
                Ok(FilterDefinition { name, args })
            }
            other => Err(de::Error::custom(format!(
                "{FILTER_EXPECTED}, got {}",
                describe(&other)
            ))),
        }
    }
}

/// What a value is, in the words of Java's `ConfigMessages.describe`.
pub fn describe(node: &Node) -> String {
    match node {
        Node::Null => "null".to_owned(),
        Node::Seq(_) => "a list".to_owned(),
        Node::Map(_) => "a mapping".to_owned(),
        Node::Bool(b) => b.to_string(),
        Node::Int(v) => format!("the number {v}"),
        Node::Long(v) => format!("the number {v}"),
        Node::BigInt(v) => format!("the number {v}"),
        Node::Str(s) => format!("'{s}'"),
    }
}

/// A condition tree as written: a list is AND, a mapping names predicates and the `and`, `or`
/// and `not` operators.
#[derive(Debug, Clone, Default)]
pub struct ConditionDefinition {
    /// The predicates in the order written, each with its value as written.
    pub predicates: Vec<(String, Node)>,
    pub and: Option<Vec<ConditionDefinition>>,
    pub or: Option<Vec<ConditionDefinition>>,
    pub not: Option<Box<ConditionDefinition>>,
    /// Only `match: []` is fallback-only, so how the node was written is kept.
    pub written_as_list: bool,
    /// Operator shape errors found while reading, reported by [`ConditionDefinition::validate_tree`].
    pub shape_errors: Vec<(String, String)>,
}

impl<'de> Deserialize<'de> for ConditionDefinition {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let raw = Node::deserialize(deserializer)?;
        ConditionDefinition::create(&raw).map_err(de::Error::custom)
    }
}

impl ConditionDefinition {
    fn create(raw: &Node) -> Result<ConditionDefinition, String> {
        let mut def = ConditionDefinition::default();
        match raw {
            Node::Seq(items) => {
                def.and = Some(
                    items
                        .iter()
                        .map(ConditionDefinition::create)
                        .collect::<Result<_, _>>()?,
                );
                def.written_as_list = true;
            }
            Node::Map(entries) => {
                for (key, value) in entries {
                    match key.as_str() {
                        "and" | "or" => {
                            let list = def.create_list(key, value)?;
                            if key == "and" {
                                def.and = list;
                            } else {
                                def.or = list;
                            }
                        }
                        "not" => def.not = def.create_not(value)?.map(Box::new),
                        _ => def.predicates.push((key.clone(), value.clone())),
                    }
                }
            }
            Node::Str(s) => {
                return Err(format!(
                    "Invalid match entry '{s}': the 'Name=value' shorthand is not supported. Use the map form instead, e.g. '- Path: {{path: /admin}}' or '- PathPrefix: {{prefix: /admin/}}'."
                ));
            }
            _ => {}
        }
        Ok(def)
    }

    fn create_not(&mut self, value: &Node) -> Result<Option<ConditionDefinition>, String> {
        if matches!(value, Node::Seq(_)) {
            self.shape_errors.push((
                "not".to_owned(),
                "'not' takes one condition, not a list: write 'not: { Method: ... }', or 'not: { or: [...] }' for none of several, 'not: { and: [...] }' for not all of them".to_owned(),
            ));
            return Ok(None);
        }
        ConditionDefinition::create(value).map(Some)
    }

    fn create_list(&mut self, operator: &str, value: &Node) -> Result<Option<Vec<ConditionDefinition>>, String> {
        if let Node::Seq(items) = value {
            return items
                .iter()
                .map(ConditionDefinition::create)
                .collect::<Result<_, _>>()
                .map(Some);
        }
        self.shape_errors.push((
            operator.to_owned(),
            format!("'{operator}' takes a list of conditions, e.g. '{operator}: [ {{Method: ...}}, {{Path: ...}} ]'"),
        ));
        Ok(None)
    }

    /// `match: []`, the route reached only as a fallback.
    pub fn is_fallback_only(&self) -> bool {
        self.written_as_list && self.and.as_ref().is_some_and(Vec::is_empty)
    }

    fn is_empty(&self) -> bool {
        self.predicates.is_empty()
            && self.and.as_ref().is_none_or(Vec::is_empty)
            && self.or.as_ref().is_none_or(Vec::is_empty)
            && self.not.is_none()
    }

    /// The tree's shape; building checks the predicates it names.
    pub fn validate_tree(&self, v: &mut Validation) {
        self.validate_at(v, "match", true);
    }

    fn validate_at(&self, v: &mut Validation, path: &str, top_level: bool) {
        if !self.shape_errors.is_empty() {
            for (operator, message) in &self.shape_errors {
                v.field_error(&format!("{path}.{operator}"), message.clone());
            }
            return;
        }
        let and_path = if self.written_as_list {
            path.to_owned()
        } else {
            format!("{path}.and")
        };
        if self.and.as_ref().is_some_and(Vec::is_empty) {
            v.field_error(
                &and_path,
                if self.written_as_list {
                    "Empty list: name at least one predicate, or remove it"
                } else {
                    "Empty 'and': name at least one predicate, or remove it"
                },
            );
        }
        if self.or.as_ref().is_some_and(Vec::is_empty) {
            v.field_error(
                &format!("{path}.or"),
                "Empty 'or': name at least one predicate, or remove it",
            );
        }
        if self.is_empty() {
            if self.and.is_none() && self.or.is_none() {
                v.field_error(
                    path,
                    if top_level {
                        "Empty match: name at least one predicate, or write 'match: []' for a fallback-only route"
                    } else {
                        "Empty condition: name at least one predicate, or remove it"
                    },
                );
            }
            return;
        }
        for (i, child) in self.and.iter().flatten().enumerate() {
            child.validate_at(v, &format!("{and_path}[{i}]"), false);
        }
        for (i, child) in self.or.iter().flatten().enumerate() {
            child.validate_at(v, &format!("{path}.or[{i}]"), false);
        }
        if let Some(not) = &self.not {
            not.validate_at(v, &format!("{path}.not"), false);
        }
    }
}

impl RoutesDefinition {
    pub fn routes(&self) -> &[RouteEntry] {
        self.routes.as_deref().unwrap_or_default()
    }

    pub fn filters(&self) -> &[FilterDefinition] {
        self.filters.as_deref().unwrap_or_default()
    }

    pub fn validate(&self, v: &mut Validation) {
        if let Some(upstream) = &self.upstream {
            upstream.validate(&mut v.nested("upstream"));
        }
        if let Some(journal) = &self.journal {
            journal.validate(&mut v.nested("journal"));
        }
        for entry in self.routes() {
            let name = entry.entry_id().unwrap_or("?");
            entry.validate(&mut v.nested("routes").nested(name));
        }
        if let Some(unrouted) = &self.unrouted {
            unrouted.validate(&mut v.nested("unrouted"));
        }
    }
}

impl RouteEntry {
    /// The entry's `id` or `group`: one namespace for both.
    pub fn entry_id(&self) -> Option<&str> {
        match self {
            RouteEntry::Route(route) => route.id.as_deref(),
            RouteEntry::Group(group) => group.group.as_deref(),
        }
    }

    fn validate(&self, v: &mut Validation) {
        match self {
            RouteEntry::Route(route) => route.validate(v),
            RouteEntry::Group(group) => group.validate(v),
        }
    }
}

impl GroupDefinition {
    pub fn routes(&self) -> &[RouteDefinition] {
        self.routes.as_deref().unwrap_or_default()
    }

    pub fn filters(&self) -> &[FilterDefinition] {
        self.filters.as_deref().unwrap_or_default()
    }

    fn validate(&self, v: &mut Validation) {
        v.required("group", self.group.as_ref());
        v.journal_text("group", self.group.as_deref());
        if self.group.as_deref() == Some(UNROUTED_ROUTE_ID) {
            v.field_error(
                "group",
                format!("'{UNROUTED_ROUTE_ID}' is reserved for requests refused before routing"),
            );
        }
        if let Some(upstream) = &self.upstream {
            upstream.validate(&mut v.nested("upstream"));
        }
        if let Some(journal) = &self.journal {
            journal.validate(&mut v.nested("journal"));
        }
        if self.routes().is_empty() {
            let group = self.group.as_deref().unwrap_or("null");
            v.field_error("routes", format!("Group '{group}' needs at least one route"));
            return;
        }
        for route in self.routes() {
            route.validate(&mut v.nested("routes").nested(route.id.as_deref().unwrap_or("?")));
        }
    }
}

impl RouteDefinition {
    pub fn filters(&self) -> &[FilterDefinition] {
        self.filters.as_deref().unwrap_or_default()
    }

    fn validate(&self, v: &mut Validation) {
        v.required("id", self.id.as_ref());
        v.journal_text("id", self.id.as_deref());
        if self.id.as_deref() == Some(UNROUTED_ROUTE_ID) {
            v.field_error(
                "id",
                format!("'{UNROUTED_ROUTE_ID}' is reserved for requests refused before routing"),
            );
        }
        if let Some(upstream) = &self.upstream {
            upstream.validate(&mut v.nested("upstream"));
        }
        if let Some(journal) = &self.journal {
            journal.validate(&mut v.nested("journal"));
        }
        if self.r#match.is_none() {
            let id = self.id.as_deref().unwrap_or("null");
            v.field_error(
                "match",
                format!("Route '{id}' needs a match; write 'match: []' for a route reached only as a fallback"),
            );
        }
    }
}

pub const DEFAULT_READ_TIMEOUT: Duration = Duration::from_secs(30);
pub const DEFAULT_CONNECT_TIMEOUT: Duration = Duration::from_secs(5);

impl UpstreamConfig {
    /// This upstream's keys, each from here when named here and from `outer` otherwise. A key is
    /// replaced whole.
    pub fn inherit(&self, outer: Option<&UpstreamConfig>) -> UpstreamConfig {
        let Some(outer) = outer else {
            return self.clone();
        };
        UpstreamConfig {
            strategy: self.strategy.or(outer.strategy),
            health_check: self.health_check.clone().or_else(|| outer.health_check.clone()),
            timeouts: self.timeouts.or(outer.timeouts),
            targets: self.targets.clone().or_else(|| outer.targets.clone()),
            fallback: self.fallback.clone().or_else(|| outer.fallback.clone()),
            preserve_host: self.preserve_host.or(outer.preserve_host),
        }
    }

    /// Whether this level names any key: `upstream: {}` names nothing.
    pub fn names_any_key(&self) -> bool {
        self.strategy.is_some()
            || self.health_check.is_some()
            || self.timeouts.is_some()
            || self.targets.is_some()
            || self.fallback.is_some()
            || self.preserve_host.is_some()
    }

    pub fn timeouts(&self) -> TimeoutConfig {
        self.timeouts.unwrap_or_default()
    }

    pub fn preserve_host(&self) -> bool {
        self.preserve_host.unwrap_or(false)
    }

    fn validate(&self, v: &mut Validation) {
        match &self.targets {
            Some(targets) if targets.is_empty() => v.invalid_text(
                "targets",
                None,
                "Upstream configuration must contain at least one target configuration",
            ),
            Some(targets) => {
                for (i, target) in targets.iter().enumerate() {
                    target.validate(&mut v.nested(&format!("targets[{i}]")));
                }
            }
            None => {}
        }
        if let Some(health_check) = &self.health_check {
            health_check.validate(&mut v.nested("health_check"));
        }
        if let Some(timeouts) = &self.timeouts {
            timeouts.validate(&mut v.nested("timeouts"));
        }
        if let Some(fallback) = &self.fallback {
            v.nested("fallback").required("route_id", fallback.route_id.as_ref());
        }
    }
}

/// Where a target URL sends requests, as Java's `TargetAddress` reads it from a valid target.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TargetAddress {
    /// The URL's host, an IPv6 address in brackets.
    pub host: String,
    /// The URL's port, or 443 for https and 80 for http.
    pub port: u16,
    /// Whether the scheme is https, in any case.
    pub secure: bool,
    /// The raw path prepended to every forwarded request target; empty for none or `/`.
    pub base_path: String,
    /// The host, with the port only when the URL names one.
    pub host_header: String,
}

impl TargetAddress {
    /// The address of a target URL; `None` for one `TargetConfig` refuses.
    pub fn of(url: &str) -> Option<Self> {
        let mut problems = Vec::new();
        TargetConfig {
            url: Some(url.to_owned()),
        }
        .validate(&mut Validation::new(&mut problems));
        if !problems.is_empty() {
            return None;
        }
        let uri = uri::parse(url).ok()?;
        let host = uri.host?;
        let secure = uri.scheme.as_deref().is_some_and(|s| s.eq_ignore_ascii_case("https"));
        let port = match uri.port {
            Some(p) => u16::try_from(p).ok().filter(|p| *p != 0)?,
            None if secure => 443,
            None => 80,
        };
        let base_path = if uri.path == "/" { String::new() } else { uri.path };
        let host_header = if uri.port.is_some() {
            format!("{host}:{port}")
        } else {
            host.clone()
        };
        Some(Self {
            host,
            port,
            secure,
            base_path,
            host_header,
        })
    }
}

impl TargetConfig {
    /// Java's `TargetConfig.validate`.
    pub fn validate(&self, v: &mut Validation) {
        v.not_blank("url", self.url.as_deref());
        // Never sent upstream, and journaled as gateway.target: refused, and not repeated
        if let Some(url) = self.url.as_deref()
            && uri::has_user_info(url)
        {
            v.invalid_text(
                "url",
                Some(&uri::redacted(url)),
                "Target URL must not hold user info (user:password@): r7 never sends it; set credentials with InjectBasicAuth",
            );
            return;
        }
        v.journal_text("url", self.url.as_deref());
        let Some(url) = self.url.as_deref().filter(|u| !is_blank(u)) else {
            return;
        };
        match uri::parse(url) {
            Ok(uri) => {
                if uri
                    .scheme
                    .as_deref()
                    .is_none_or(|s| !s.eq_ignore_ascii_case("http") && !s.eq_ignore_ascii_case("https"))
                {
                    v.invalid_text("url", Some(url), "Target URL must begin with 'http://' or 'https://'");
                }
                match uri.host.as_deref() {
                    None => v.invalid_text("url", Some(url), "Target URL must contain a valid host"),
                    Some(host) => {
                        if let Some(problem) = uri::host_problem(host) {
                            v.invalid_text("url", Some(url), &format!("Target URL {problem}"));
                        }
                    }
                }
                // Java's URI reads any number as a port; the connection would fail on each request
                if uri.port.is_some_and(|p| p == 0 || p > 65535) {
                    v.invalid_text("url", Some(url), "Target URL must have a port from 1 to 65535");
                }
                // Never sent: each request carries the client's own query
                if uri.query.is_some() || uri.fragment.is_some() {
                    v.invalid_text(
                        "url",
                        Some(url),
                        "Target URL must not hold a query or fragment: r7 forwards the client's query",
                    );
                }
                // Java's URI takes other characters as written; the path would reach the request line raw
                if !url.is_ascii() {
                    v.invalid_text(
                        "url",
                        Some(url),
                        "Target URL must be ASCII: percent-encode other characters",
                    );
                }
            }
            Err(_) => v.invalid_text("url", Some(url), "Invalid URL format"),
        }
    }
}

impl TimeoutConfig {
    pub fn read(&self) -> Duration {
        self.read.map_or(DEFAULT_READ_TIMEOUT, |d| d.0)
    }

    pub fn connect(&self) -> Duration {
        self.connect.map_or(DEFAULT_CONNECT_TIMEOUT, |d| d.0)
    }

    fn validate(&self, v: &mut Validation) {
        // The socket API takes whole milliseconds and reads 0 as "wait forever"
        let min = Duration::from_millis(1);
        if let Some(read) = self.read
            && read.0 < min
        {
            v.field_error(
                "read",
                format!("Read timeout must be at least 1ms, but was {}", quote_duration(read.0)),
            );
        }
        if let Some(connect) = self.connect
            && connect.0 < min
        {
            v.field_error(
                "connect",
                format!(
                    "Connect timeout must be at least 1ms, but was {}",
                    quote_duration(connect.0)
                ),
            );
        }
        v.fits_int_millis("read", self.read.map(|d| d.0));
        v.fits_int_millis("connect", self.connect.map(|d| d.0));
    }
}

fn quote_duration(duration: Duration) -> String {
    r7_config::human_units::format_duration(duration)
}

/// Whether the HTTP client takes this path and query, which it reads with this same parser, and
/// sends all of it: a fragment it would leave out. One it does not take would fail every probe,
/// and the target would be out for good.
fn can_be_requested(path: &str) -> bool {
    !path.contains('#') && path.parse::<http::Uri>().is_ok()
}

impl HealthCheckConfig {
    pub fn path(&self) -> &str {
        self.path.as_deref().unwrap_or("/health")
    }

    pub fn rise(&self) -> i32 {
        self.rise.unwrap_or(2)
    }

    pub fn fall(&self) -> i32 {
        self.fall.unwrap_or(2)
    }

    pub fn interval(&self) -> Duration {
        self.interval.map_or(Duration::from_secs(10), |d| d.0)
    }

    fn validate(&self, v: &mut Validation) {
        if let Some(path) = &self.path
            && !path.starts_with('/')
        {
            v.invalid_text(
                "path",
                Some(path),
                "Health check path must begin with a forward slash '/'",
            );
        }
        if let Some(path) = &self.path
            && path.starts_with("//")
        {
            // Resolved against the target's URL, "//host/x" would probe another host
            v.invalid_text(
                "path",
                Some(path),
                "Health check path must not begin with '//', which names a host rather than a path",
            );
        }
        if let Some(path) = &self.path
            && !can_be_requested(path)
        {
            v.invalid_text(
                "path",
                Some(path),
                "Health check path must be written as it goes in a request: percent-encode every character a URL can't hold, such as a space as '%20' and '#' as '%23'",
            );
        }
        if let Some(interval) = self.interval
            && interval.0.is_zero()
        {
            v.invalid_value(
                "interval",
                Some(&quote_duration(interval.0)),
                "Interval duration must be positive",
            );
        }
        if let Some(rise) = self.rise
            && rise < 1
        {
            v.invalid_value(
                "rise",
                Some(&rise.to_string()),
                "Rise threshold must be greater than or equal to 1",
            );
        }
        if let Some(fall) = self.fall
            && fall < 1
        {
            v.invalid_value(
                "fall",
                Some(&fall.to_string()),
                "Fall threshold must be greater than or equal to 1",
            );
        }
    }
}

impl JournalDefinition {
    pub fn on_request(&self) -> &[Option<JournalRuleDefinition>] {
        self.on_request.as_deref().unwrap_or_default()
    }

    pub fn on_response(&self) -> &[Option<JournalRuleDefinition>] {
        self.on_response.as_deref().unwrap_or_default()
    }

    pub fn validate(&self, v: &mut Validation) {
        if let Some(request) = &self.request {
            request.validate(&mut v.nested("request"));
        }
        if let Some(response) = &self.response {
            response.validate(&mut v.nested("response"));
        }
        for (i, rule) in self.on_request().iter().enumerate() {
            validate_rule(rule.as_ref(), &mut v.nested(&format!("on_request[{i}]")), false);
        }
        for (i, rule) in self.on_response().iter().enumerate() {
            validate_rule(rule.as_ref(), &mut v.nested(&format!("on_response[{i}]")), true);
        }
    }
}

fn validate_rule(rule: Option<&JournalRuleDefinition>, v: &mut Validation, on_response: bool) {
    match rule {
        None => v.error(None, "is empty: a rule needs match and a level"),
        Some(rule) => rule.validate(v, on_response),
    }
}

impl JournalDirectionDefinition {
    pub fn names_any_key(&self) -> bool {
        self.level.is_some() || self.truncate_body_at.is_some()
    }

    fn validate(&self, v: &mut Validation) {
        if !self.names_any_key() {
            v.error(
                None,
                "names no key; set level or truncate_body_at, or leave the direction out",
            );
        }
        if let Some(size) = self.truncate_body_at {
            v.require_positive_size("truncate_body_at", Some(size.0));
        }
    }
}

impl JournalRuleDefinition {
    fn validate(&self, v: &mut Validation, on_response: bool) {
        if let Some(id) = &self.id {
            v.not_blank("id", Some(id)).journal_text("id", Some(id));
        }
        match &self.r#match {
            None => v.error(None, "match is required"),
            Some(condition) => condition.validate_tree(v),
        }
        if self.request.is_none() && self.response.is_none() {
            v.error(None, "sets no level; name request, response or both");
        }
        if let Some(request) = &self.request {
            request.validate(&mut v.nested("request"));
            if on_response && request.level == Some(JournalLevel::Full) {
                v.field_error(
                    "request",
                    "FULL cannot be set in on_response: the request body has already streamed. Set it in on_request or as the base level.",
                );
            }
            if on_response && request.truncate_body_at.is_some() {
                v.nested("request").field_error(
                    "truncate_body_at",
                    "the request body has already streamed; set it in on_request or as the base.",
                );
            }
        }
        if let Some(response) = &self.response {
            response.validate(&mut v.nested("response"));
        }
    }
}

impl UnroutedDefinition {
    fn validate(&self, v: &mut Validation) {
        let Some(journal) = &self.journal else {
            v.field_error("journal", "is required: it is the only setting in the unrouted section");
            return;
        };
        let mut jv = v.nested("journal");
        journal.validate(&mut jv);
        unrouted_direction(&mut jv.nested("request"), journal.request.as_ref());
        unrouted_direction(&mut jv.nested("response"), journal.response.as_ref());
        if !journal.on_response().is_empty() {
            jv.field_error(
                "on_response",
                "r7's answer to a refused request is fixed by its reason; use on_request.",
            );
        }
        for (i, rule) in journal.on_request().iter().enumerate() {
            let Some(rule) = rule else { continue };
            let mut rv = jv.nested(&format!("on_request[{i}]"));
            unrouted_direction(&mut rv.nested("request"), rule.request.as_ref());
            unrouted_direction(&mut rv.nested("response"), rule.response.as_ref());
        }
    }
}

fn unrouted_direction(v: &mut Validation, direction: Option<&JournalDirectionDefinition>) {
    let Some(direction) = direction else { return };
    if direction.level == Some(JournalLevel::Full) {
        v.field_error(
            "level",
            "FULL is not allowed for unrouted requests; use NONE, METADATA or HEADERS",
        );
    }
    if direction.truncate_body_at.is_some() {
        v.field_error(
            "truncate_body_at",
            "applies only at FULL, which unrouted requests are never journaled at.",
        );
    }
}

/// Java's `RoutesTreeCheck`: what binding cannot report well, found in the tree before it is
/// bound. Entries are named by their id, as validation names them.
pub fn check_tree(root: &Node, v: &mut Validation) {
    let Node::Map(_) = root else { return };
    check_inherited_keys(root, v);
    if let Some(Node::Seq(routes)) = root.get("routes") {
        for (i, entry) in routes.iter().enumerate() {
            check_entry(entry, v, "routes", i, false);
        }
    }
}

const UPSTREAM_KEYS: [&str; 6] = [
    "strategy",
    "health_check",
    "timeouts",
    "targets",
    "fallback",
    "preserve_host",
];

fn text(node: Option<&Node>) -> Option<&str> {
    match node {
        Some(Node::Str(s)) => Some(s),
        _ => None,
    }
}

fn check_entry(entry: &Node, parent: &mut Validation, list: &str, index: usize, in_group: bool) {
    if *entry == Node::Null {
        parent.field_error(
            &format!("{list}[{index}]"),
            "is empty: write a route with 'id' or a group of routes with 'group', or remove the entry",
        );
        return;
    }
    let Node::Map(_) = entry else { return };
    let id = text(entry.get("id"));
    let group = text(entry.get("group"));
    match id.or(group) {
        Some(name) => {
            let mut list_v = parent.nested(list);
            check_named_entry(entry, &mut list_v.nested(name), id, in_group);
        }
        None => check_named_entry(entry, &mut parent.nested(&format!("{list}[{index}]")), id, in_group),
    }
}

fn check_named_entry(entry: &Node, v: &mut Validation, id: Option<&str>, in_group: bool) {
    let has = |key: &str| entry.get(key).is_some();
    if has("id") && has("group") {
        v.error(
            None,
            "has both 'id' and 'group': a route is written with 'id', a group of routes with 'group'",
        );
        return;
    }
    if !has("id") && !has("group") {
        v.error(None, "needs 'id' for a route, or 'group' for a group of routes");
        return;
    }
    if has("group") && in_group {
        v.error(
            None,
            "is a group inside a group; groups nest one level, so a group holds routes only",
        );
        return;
    }
    if has("id") && has("routes") {
        let id = id.unwrap_or("null");
        v.field_error(
            "routes",
            format!("a route cannot hold routes; write 'group: {id}' instead of 'id: {id}' for a group of routes"),
        );
        return;
    }
    check_inherited_keys(entry, v);
    if has("group")
        && let Some(Node::Seq(routes)) = entry.get("routes")
    {
        for (i, route) in routes.iter().enumerate() {
            check_entry(route, v, "routes", i, true);
        }
    }
}

fn check_inherited_keys(level: &Node, v: &mut Validation) {
    match level.get("upstream") {
        Some(Node::Null) => v.field_error(
            "upstream",
            "null cannot remove an inherited upstream; leave the key out to inherit it.",
        ),
        Some(upstream @ Node::Map(_)) => {
            check_entries(
                upstream.get("targets"),
                &mut v.nested("upstream"),
                "targets",
                "is empty: give the target's url, or remove the entry",
            );
            for key in UPSTREAM_KEYS {
                if upstream.get(key) == Some(&Node::Null) {
                    v.nested("upstream").field_error(
                        key,
                        format!("null cannot remove an inherited {key}; leave the key out to inherit it."),
                    );
                }
            }
        }
        _ => {}
    }
    check_entries(
        level.get("filters"),
        v,
        "filters",
        "is empty: name a filter, or remove the entry",
    );
    for key in ["filters", "journal"] {
        if level.get(key) == Some(&Node::Null) {
            v.field_error(key, format!("null cannot remove inherited {key}; leave the key out."));
        }
    }
}

fn check_entries(list: Option<&Node>, v: &mut Validation, key: &str, message: &str) {
    if let Some(Node::Seq(items)) = list {
        for (i, item) in items.iter().enumerate() {
            if *item == Node::Null {
                v.field_error(&format!("{key}[{i}]"), message);
            }
        }
    }
}

impl fmt::Display for JournalLevel {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.name())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_health_check_path_is_one_the_client_can_request() {
        let long = |length: usize| format!("/{}", "a".repeat(length - 1));
        for path in ["/", "/health", "/h?a=b&c=%20", "/h/%C3%A6", "/h?a=`", &long(65534)] {
            assert!(can_be_requested(path), "{path}");
        }
        for path in [
            "/a b",
            "/h\n",
            "/h#top",
            "/<h>",
            "/h`",
            "/h?probe=\"ready\"",
            &long(65535),
        ] {
            assert!(!can_be_requested(path), "{path}");
        }
    }
}
