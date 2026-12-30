//! The predicates a condition names, request and response predicates in one namespace with
//! `Sample` and `UnroutedReason`, and the condition tree built from them, as Java's
//! `PredicateRegistry` builds it: the same refusals, at the same paths, and the same summaries.

use r7_config::bind::bind_value;
use r7_config::cidr::CidrRange;
use r7_config::validation::{Validation, is_host_name, is_token_char};
use r7_config::yaml::Node;
use serde::Deserialize;
use serde::de::DeserializeOwned;

use crate::extensions::{self, Instance};
use crate::regex;
use crate::routes::ConditionDefinition;

/// The parameter every predicate takes, taken out before the predicate's own bind.
pub const LEG: &str = "leg";

/// Shown in place of a value that can be a secret.
pub const MASK: &str = "******";

/// When a condition is checked, which decides what it may test.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Scope {
    RouteMatch,
    OnRequest,
    OnResponse,
    Unrouted,
}

impl Scope {
    pub fn when(self) -> &'static str {
        match self {
            Scope::RouteMatch => "when a route is chosen",
            Scope::OnRequest => "when on_request rules are checked",
            Scope::OnResponse => "when on_response rules are checked",
            Scope::Unrouted => "when unrouted rules are checked",
        }
    }

    pub fn allows_responses(self) -> bool {
        self == Scope::OnResponse
    }
}

/// Which side's response a response predicate tests.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Leg {
    Client,
    Upstream,
}

impl Leg {
    pub fn config_name(self) -> &'static str {
        match self {
            Leg::Client => "client",
            Leg::Upstream => "upstream",
        }
    }
}

/// Why a request was refused before routing.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum UnroutedReason {
    NoRoute,
    Trace,
    AmbiguousPath,
    TransferEncoding,
    RegexBudget,
    /// A predicate that is not r7's own panicked. No rule can name it, as a rule for it would
    /// run the predicates that are left.
    Failed,
}

impl UnroutedReason {
    /// Those a rule can name.
    pub const ALL: [UnroutedReason; 5] = [
        UnroutedReason::NoRoute,
        UnroutedReason::Trace,
        UnroutedReason::AmbiguousPath,
        UnroutedReason::TransferEncoding,
        UnroutedReason::RegexBudget,
    ];

    pub fn config_name(self) -> &'static str {
        match self {
            UnroutedReason::NoRoute => "no_route",
            UnroutedReason::Trace => "trace",
            UnroutedReason::AmbiguousPath => "ambiguous_path",
            UnroutedReason::TransferEncoding => "transfer_encoding",
            UnroutedReason::RegexBudget => "regex_budget",
            UnroutedReason::Failed => "failed",
        }
    }

    pub fn from_config(name: &str) -> Option<UnroutedReason> {
        Self::ALL.into_iter().find(|r| r.config_name() == name)
    }

    fn config_names() -> String {
        Self::ALL.map(UnroutedReason::config_name).join(", ")
    }
}

/// A node of a built condition tree.
#[derive(Debug, Clone)]
pub enum Condition {
    Constant(bool),
    And(Vec<Condition>),
    Or(Vec<Condition>),
    Not(Box<Condition>),
    Request(Predicate),
    Response(Predicate, Leg),
    Sample(f64),
    UnroutedReason(Vec<UnroutedReason>),
}

impl Condition {
    pub fn name(&self) -> String {
        match self {
            Condition::Constant(value) => value.to_string(),
            Condition::And(_) => "and".to_owned(),
            Condition::Or(_) => "or".to_owned(),
            Condition::Not(_) => "not".to_owned(),
            Condition::Request(p) | Condition::Response(p, _) => p.name().to_owned(),
            Condition::Sample(_) => "Sample".to_owned(),
            Condition::UnroutedReason(_) => "UnroutedReason".to_owned(),
        }
    }

    pub fn summary(&self) -> String {
        match self {
            Condition::Response(p, Leg::Upstream) => format!("{} (leg: upstream)", p.summary()),
            Condition::Request(p) | Condition::Response(p, _) => p.summary(),
            Condition::Sample(rate) => format!("Sample: {}", plain_number(*rate)),
            Condition::UnroutedReason(include) => format!(
                "UnroutedReason: {}",
                include.iter().map(|r| r.config_name()).collect::<Vec<_>>().join(", ")
            ),
            other => other.name(),
        }
    }

    pub fn children(&self) -> Vec<&Condition> {
        match self {
            Condition::And(children) | Condition::Or(children) => children.iter().collect(),
            Condition::Not(child) => vec![child],
            _ => Vec::new(),
        }
    }

    /// Whether the tree reads the request anywhere: an `unrouted` rule that does is checked only
    /// on a route miss.
    pub fn reads_request(&self) -> bool {
        matches!(self, Condition::Request(_)) || self.children().iter().any(|c| c.reads_request())
    }
}

/// A number as a config file writes it: `1`, `0.5`, `0.0000001`, never `1.0E-7`.
pub fn plain_number(value: f64) -> String {
    if value.is_infinite() {
        return if value > 0.0 { "Infinity" } else { "-Infinity" }.to_owned();
    }
    if value == 0.0 {
        // BigDecimal has no negative zero
        return "0".to_owned();
    }
    // Rust writes the shortest digits that read back, never with an exponent, as
    // BigDecimal.valueOf(value).stripTrailingZeros().toPlainString() does; NaN is "NaN" in both
    format!("{value}")
}

/// A request or response predicate, its settings validated.
#[derive(Debug, Clone)]
pub enum Predicate {
    Cookie {
        name: String,
        value: String,
    },
    HasCookie {
        name: String,
    },
    HasQueryParameter {
        name: String,
    },
    HasRequestHeader {
        name: String,
    },
    HasResponseHeader {
        name: String,
    },
    Host {
        hosts: Vec<Option<String>>,
        names: Vec<String>,
    },
    MatchCookie {
        name: String,
        regexp: String,
    },
    MatchPath {
        regexp: String,
    },
    MatchQueryParameter {
        name: String,
        regexp: String,
    },
    MatchRequestHeader {
        name: String,
        regexp: String,
    },
    MatchResponseHeader {
        name: String,
        regexp: String,
    },
    Method {
        include: Vec<Option<String>>,
    },
    Path {
        path: String,
    },
    PathPrefix {
        prefix: String,
    },
    QueryParameter {
        name: String,
        value: String,
    },
    RemoteAddr {
        source: String,
        range: CidrRange,
    },
    RequestHeader {
        name: String,
        value: String,
    },
    ResponseHeader {
        name: String,
        value: String,
    },
    Status {
        include: Vec<Option<String>>,
        ranges: Vec<(u16, u16)>,
    },
    /// One that is not r7's own.
    Extension(Extension),
}

/// A predicate the program was built with.
#[derive(Clone)]
pub struct Extension {
    pub name: &'static str,
    pub summary: String,
    pub instance: Instance,
}

impl std::fmt::Debug for Extension {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.summary)
    }
}

/// The extension `name` with settings `value`.
fn extension(name: &str, value: &Node, v: &mut Validation) -> Option<Predicate> {
    let kind = extensions::predicate(name)?;
    let (instance, summary) = (kind.create)(value, &mut v.nested(name))?;
    Some(Predicate::Extension(Extension {
        name: kind.name,
        summary,
        instance,
    }))
}

impl Predicate {
    pub fn name(&self) -> &'static str {
        match self {
            Predicate::Cookie { .. } => "Cookie",
            Predicate::HasCookie { .. } => "HasCookie",
            Predicate::HasQueryParameter { .. } => "HasQueryParameter",
            Predicate::HasRequestHeader { .. } => "HasRequestHeader",
            Predicate::HasResponseHeader { .. } => "HasResponseHeader",
            Predicate::Host { .. } => "Host",
            Predicate::MatchCookie { .. } => "MatchCookie",
            Predicate::MatchPath { .. } => "MatchPath",
            Predicate::MatchQueryParameter { .. } => "MatchQueryParameter",
            Predicate::MatchRequestHeader { .. } => "MatchRequestHeader",
            Predicate::MatchResponseHeader { .. } => "MatchResponseHeader",
            Predicate::Method { .. } => "Method",
            Predicate::Path { .. } => "Path",
            Predicate::PathPrefix { .. } => "PathPrefix",
            Predicate::QueryParameter { .. } => "QueryParameter",
            Predicate::RemoteAddr { .. } => "RemoteAddr",
            Predicate::RequestHeader { .. } => "RequestHeader",
            Predicate::ResponseHeader { .. } => "ResponseHeader",
            Predicate::Status { .. } => "Status",
            Predicate::Extension(extension) => extension.name,
        }
    }

    /// As the management view shows it; a value that can be a secret is masked.
    pub fn summary(&self) -> String {
        let name = self.name();
        match self {
            Predicate::HasCookie { name: n }
            | Predicate::HasQueryParameter { name: n }
            | Predicate::HasRequestHeader { name: n }
            | Predicate::HasResponseHeader { name: n } => format!("{name}: {n}"),
            Predicate::Cookie { name: n, .. }
            | Predicate::QueryParameter { name: n, .. }
            | Predicate::RequestHeader { name: n, .. }
            | Predicate::ResponseHeader { name: n, .. } => format!("{name}: {n} == {MASK}"),
            Predicate::MatchCookie { name: n, .. }
            | Predicate::MatchQueryParameter { name: n, .. }
            | Predicate::MatchRequestHeader { name: n, .. }
            | Predicate::MatchResponseHeader { name: n, .. } => format!("{name}: {n} ~ {MASK}"),
            // As Java's filter holds them: split, stripped, without brackets or a trailing dot
            Predicate::Host { names, .. } => format!(
                "{name}: {}",
                names.iter().map(|n| normalise_host(n)).collect::<Vec<_>>().join(", ")
            ),
            Predicate::MatchPath { regexp } => format!("{name}: {regexp}"),
            Predicate::Method { include } | Predicate::Status { include, .. } => {
                format!("{name}: [{}]", java_join(include, ", "))
            }
            Predicate::Path { path } => format!("{name}: {path}"),
            Predicate::PathPrefix { prefix } => format!("{name}: {prefix}"),
            Predicate::RemoteAddr { source, .. } => format!("{name}: {source}"),
            Predicate::Extension(extension) => extension.summary.clone(),
        }
    }
}

/// Java's `HostFactory.GP.normalise`: an IPv6 literal without its brackets, a name without its
/// trailing dot.
fn normalise_host(host: &str) -> &str {
    let name = host
        .strip_prefix('[')
        .and_then(|h| h.strip_suffix(']'))
        .filter(|_| host.len() >= 2)
        .unwrap_or(host);
    match name.strip_suffix('.') {
        Some(stripped) if name.len() > 1 => stripped,
        _ => name,
    }
}

/// `values` joined as Java joins strings, a missing one as `null`.
fn java_join(values: &[Option<String>], separator: &str) -> String {
    values
        .iter()
        .map(|v| v.as_deref().unwrap_or("null"))
        .collect::<Vec<_>>()
        .join(separator)
}

const REQUEST_PREDICATES: [&str; 15] = [
    "Cookie",
    "HasCookie",
    "HasQueryParameter",
    "HasRequestHeader",
    "Host",
    "MatchCookie",
    "MatchPath",
    "MatchQueryParameter",
    "MatchRequestHeader",
    "Method",
    "Path",
    "PathPrefix",
    "QueryParameter",
    "RemoteAddr",
    "RequestHeader",
];

const RESPONSE_PREDICATES: [&str; 4] = ["HasResponseHeader", "MatchResponseHeader", "ResponseHeader", "Status"];

/// Every name of r7's own that a condition can use.
pub fn built_in() -> Vec<&'static str> {
    REQUEST_PREDICATES
        .iter()
        .chain(RESPONSE_PREDICATES.iter())
        .copied()
        .chain(["Sample", "UnroutedReason"])
        .collect()
}

/// Every name a condition can use, sorted, as the unknown-predicate message lists them.
pub fn all_names() -> Vec<&'static str> {
    let mut names = built_in();
    names.extend(extensions::predicates().iter().map(|p| p.name));
    names.sort_unstable();
    names
}

pub fn exists(name: &str) -> bool {
    all_names().contains(&name)
}

/// Builds the condition tree of `definition` at `path` (`match`, by default), reporting every
/// problem with a predicate on `v` and building that leaf to `false`, so a refused tree never
/// holds.
pub fn build(definition: &ConditionDefinition, scope: Scope, v: &mut Validation) -> Condition {
    build_at(definition, scope, v, "match")
}

fn build_at(definition: &ConditionDefinition, scope: Scope, v: &mut Validation, path: &str) -> Condition {
    if !definition.shape_errors.is_empty() {
        return Condition::Constant(false);
    }
    let mut list = Vec::new();
    for (name, value) in &definition.predicates {
        list.push(condition(name, value, scope, &mut v.nested(path)));
    }
    if let Some(and) = definition.and.as_ref().filter(|a| !a.is_empty()) {
        let base = if definition.written_as_list {
            path.to_owned()
        } else {
            format!("{path}.and")
        };
        let mut children: Vec<Condition> = and
            .iter()
            .enumerate()
            .map(|(i, child)| build_at(child, scope, v, &format!("{base}[{i}]")))
            .collect();
        list.push(if children.len() == 1 {
            children.remove(0)
        } else {
            Condition::And(children)
        });
    }
    if let Some(or) = definition.or.as_ref().filter(|o| !o.is_empty()) {
        let children = or
            .iter()
            .enumerate()
            .map(|(i, child)| build_at(child, scope, v, &format!("{path}.or[{i}]")))
            .collect();
        list.push(Condition::Or(children));
    }
    if let Some(not) = &definition.not {
        list.push(Condition::Not(Box::new(build_at(
            not,
            scope,
            v,
            &format!("{path}.not"),
        ))));
    }
    match list.len() {
        0 => Condition::Constant(true),
        1 => list.remove(0),
        _ => Condition::And(list),
    }
}

/// The leaf the entry `name: value` names, or `false` with its problems on `v`, the result of
/// the node holding it.
pub fn condition(name: &str, value: &Node, scope: Scope, v: &mut Validation) -> Condition {
    let leg = match value {
        // `leg: null` is no leg, as Java's `map.get` reads it
        Node::Map(entries) => entries
            .iter()
            .find(|(k, _)| k == LEG)
            .map(|(_, v)| v)
            .filter(|v| !matches!(v, Node::Null)),
        _ => None,
    };
    let leg_path = format!("{name}.{LEG}");
    match name {
        "Sample" => {
            if leg.is_some() {
                v.field_error(&leg_path, "Sample draws once per exchange and has no leg.");
                return Condition::Constant(false);
            }
            bind_checked::<SampleConfig>(name, value, v).map_or(Condition::Constant(false), |c| {
                Condition::Sample(c.rate.unwrap_or_default())
            })
        }
        "UnroutedReason" => {
            if scope != Scope::Unrouted {
                v.field_error(name, "UnroutedReason applies only under unrouted.");
                return Condition::Constant(false);
            }
            if leg.is_some() {
                v.field_error(
                    &leg_path,
                    "UnroutedReason reads why the request was refused and has no leg.",
                );
                return Condition::Constant(false);
            }
            bind_checked::<UnroutedReasonConfig>(name, value, v).map_or(Condition::Constant(false), |c| {
                let mut include: Vec<UnroutedReason> = c
                    .include
                    .iter()
                    .flatten()
                    .filter_map(|n| n.as_deref().and_then(UnroutedReason::from_config))
                    .collect();
                include.sort();
                include.dedup();
                Condition::UnroutedReason(include)
            })
        }
        _ if REQUEST_PREDICATES.contains(&name) || extensions::predicate(name).is_some_and(|p| !p.response) => {
            if leg.is_some() {
                v.field_error(
                    &leg_path,
                    format!("{name} tests the request as the client sent it and has no leg; leg applies to response predicates."),
                );
                return Condition::Constant(false);
            }
            request_predicate(name, value, v).map_or(Condition::Constant(false), Condition::Request)
        }
        _ if RESPONSE_PREDICATES.contains(&name) || extensions::predicate(name).is_some_and(|p| p.response) => {
            if !scope.allows_responses() {
                v.field_error(
                    name,
                    format!(
                        "{name} tests a response, which does not exist yet {}; use it in on_response.",
                        scope.when()
                    ),
                );
                return Condition::Constant(false);
            }
            let leg = match leg {
                None => Leg::Client,
                Some(Node::Str(s)) if s == "client" => Leg::Client,
                Some(Node::Str(s)) if s == "upstream" => Leg::Upstream,
                Some(other) => {
                    v.field_error(
                        &leg_path,
                        format!("Must be client or upstream, received {}", leg_value(other)),
                    );
                    return Condition::Constant(false);
                }
            };
            let value = without_leg(value);
            response_predicate(name, &value, v).map_or(Condition::Constant(false), |p| Condition::Response(p, leg))
        }
        _ => {
            v.field_error(name, unknown(name));
            Condition::Constant(false)
        }
    }
}

/// A `leg` value that is not a leg, as the message quotes it back.
fn leg_value(node: &Node) -> String {
    match node {
        Node::Str(s) => format!("'{s}'"),
        other => crate::routes::describe(other),
    }
}

fn without_leg(value: &Node) -> Node {
    match value {
        Node::Map(entries) => Node::Map(entries.iter().filter(|(k, _)| k != LEG).cloned().collect()),
        other => other.clone(),
    }
}

fn unknown(name: &str) -> String {
    let available = all_names();
    let suggestion =
        closest_within_five(name, &available).map_or_else(String::new, |c| format!(" Did you mean '{c}'?"));
    format!(
        "Unknown predicate: '{name}'.{suggestion} Available predicates are: {}",
        available.join(", ")
    )
}

/// Java's `Levenshtein.findClosestMatch`: the first candidate at the smallest distance, case
/// ignored, if that is at most 5.
pub fn closest_within_five<'c>(target: &str, candidates: &[&'c str]) -> Option<&'c str> {
    let mut best: Option<(&'c str, usize)> = None;
    let target = target.to_lowercase();
    for candidate in candidates {
        let d = levenshtein(&target, &candidate.to_lowercase());
        if d <= 5 && best.is_none_or(|(_, min)| d < min) {
            best = Some((candidate, d));
        }
    }
    best.map(|(c, _)| c)
}

fn levenshtein(a: &str, b: &str) -> usize {
    let a: Vec<u16> = a.encode_utf16().collect();
    let b: Vec<u16> = b.encode_utf16().collect();
    let mut previous: Vec<usize> = (0..=b.len()).collect();
    for (i, ca) in a.iter().enumerate() {
        let mut current = vec![i + 1; b.len() + 1];
        for (j, cb) in b.iter().enumerate() {
            let cost = usize::from(ca != cb);
            current[j + 1] = (previous[j + 1] + 1).min(current[j] + 1).min(previous[j] + cost);
        }
        previous = current;
    }
    previous[b.len()]
}

/// The settings of the entry named `name`, bound and validated, or `None` with the problems on
/// `v`: Java's `PredicateRegistry.bind`.
fn bind_checked<C: DeserializeOwned + Validate>(name: &str, value: &Node, v: &mut Validation) -> Option<C> {
    if *value == Node::Null {
        v.field_error(name, "Missing parameters");
        return None;
    }
    let prefix = match v.path() {
        Some(path) => format!("{path}.{name}"),
        None => name.to_owned(),
    };
    let config: C = match bind_value(value, Some(&prefix)) {
        Ok(config) => config,
        Err(problem) => {
            v.add(problem);
            return None;
        }
    };
    let mut problems = Vec::new();
    config.validate(&mut Validation::at(&mut problems, prefix));
    if problems.is_empty() {
        Some(config)
    } else {
        for problem in problems {
            v.add(problem);
        }
        None
    }
}

trait Validate {
    fn validate(&self, v: &mut Validation);
}

#[derive(Deserialize)]
struct SampleConfig {
    rate: Option<f64>,
}

impl Validate for SampleConfig {
    fn validate(&self, v: &mut Validation) {
        match self.rate {
            None => v.field_error("rate", "Required"),
            Some(rate) if !(rate > 0.0 && rate <= 1.0) => v.field_error(
                "rate",
                format!("Must be greater than 0 and at most 1, received {}", plain_number(rate)),
            ),
            Some(_) => {}
        }
    }
}

#[derive(Deserialize)]
struct UnroutedReasonConfig {
    include: Option<Vec<Option<String>>>,
}

impl Validate for UnroutedReasonConfig {
    fn validate(&self, v: &mut Validation) {
        let include = self.include.as_deref().unwrap_or_default();
        if include.is_empty() {
            v.field_error(
                "include",
                format!("Must name at least one reason: {}", UnroutedReason::config_names()),
            );
            return;
        }
        for (i, name) in include.iter().enumerate() {
            if name.as_deref().and_then(UnroutedReason::from_config).is_none() {
                v.field_error(
                    &format!("include[{i}]"),
                    format!(
                        "Unknown reason '{}'. Must be one of: {}",
                        name.as_deref().unwrap_or("null"),
                        UnroutedReason::config_names()
                    ),
                );
            }
        }
    }
}

/// `{name}` alone, the name `required`.
#[derive(Deserialize)]
struct NameRequired {
    name: Option<String>,
}

impl Validate for NameRequired {
    fn validate(&self, v: &mut Validation) {
        v.required("name", self.name.as_ref());
    }
}

/// `{name}` alone, the name `notBlank`.
#[derive(Deserialize)]
struct NameNotBlank {
    name: Option<String>,
}

impl Validate for NameNotBlank {
    fn validate(&self, v: &mut Validation) {
        v.not_blank("name", self.name.as_deref());
    }
}

/// `{name, value}`, both `required`.
#[derive(Deserialize)]
struct NameValueRequired {
    name: Option<String>,
    value: Option<String>,
}

impl Validate for NameValueRequired {
    fn validate(&self, v: &mut Validation) {
        v.required("name", self.name.as_ref())
            .required("value", self.value.as_ref());
    }
}

/// `{name, value}`, both `notBlank`.
#[derive(Deserialize)]
struct NameValueNotBlank {
    name: Option<String>,
    value: Option<String>,
}

impl Validate for NameValueNotBlank {
    fn validate(&self, v: &mut Validation) {
        v.not_blank("name", self.name.as_deref())
            .not_blank("value", self.value.as_deref());
    }
}

/// `{name, regexp}`: Java's `GenericMatchConfig`.
#[derive(Deserialize)]
struct NameRegexp {
    name: Option<String>,
    regexp: Option<String>,
}

impl Validate for NameRegexp {
    fn validate(&self, v: &mut Validation) {
        // A pattern that matches a header, cookie or query value can be a secret
        v.sensitive(&["regexp"]);
        v.not_blank("name", self.name.as_deref());
        regex::required_regexp(v, "regexp", self.regexp.as_deref());
    }
}

#[derive(Deserialize)]
struct RegexpOnly {
    regexp: Option<String>,
}

impl Validate for RegexpOnly {
    fn validate(&self, v: &mut Validation) {
        regex::required_regexp(v, "regexp", self.regexp.as_deref());
    }
}

#[derive(Deserialize)]
struct HostConfig {
    hosts: Option<Vec<Option<String>>>,
}

impl HostConfig {
    /// Every host name, an entry splitting on commas.
    fn names(&self) -> Vec<String> {
        self.hosts
            .iter()
            .flatten()
            .flatten()
            .flat_map(|entry| entry.split(','))
            .map(|part| java_strip(part).to_owned())
            .filter(|name| !name.is_empty())
            .collect()
    }
}

impl Validate for HostConfig {
    fn validate(&self, v: &mut Validation) {
        v.not_empty("hosts", self.hosts.as_deref());
        if self.hosts.as_ref().is_some_and(|h| !h.is_empty()) && self.names().is_empty() {
            v.field_error(
                "hosts",
                "Holds no host name. An entry may hold several, separated by commas.",
            );
        }
        for name in self.names() {
            if !is_host_name(normalise_host(&name)) {
                v.invalid_text(
                    "hosts",
                    Some(&name),
                    "must be a host name or an IP address, without a scheme, port, path or wildcard: the port is not compared, and a name outside ASCII is written as xn--...",
                );
            }
        }
    }
}

/// The methods whose lower-case spelling is a mistake.
const METHODS: [&str; 9] = [
    "GET", "HEAD", "POST", "PUT", "DELETE", "CONNECT", "OPTIONS", "TRACE", "PATCH",
];

/// Why this path, or a path with this prefix, is a mistake. Paths are compared decoded and without
/// their query, and r7 refuses the ambiguous ones before it chooses a route. A `?` or an escape could
/// only match `/a%3Fb` or `/a%2520b`: refusing it catches the query and the encoded path that never match.
fn path_problem(path: &str, prefix: bool) -> Option<&'static str> {
    // `OPTIONS *`
    if path == "*" {
        return None;
    }
    if !path.starts_with('/') {
        return Some("must start with '/', as every request path does");
    }
    if path.contains('?') {
        return Some(
            "must not hold a '?': a query is not part of the path, so use QueryParameter for it. MatchPath matches a path with an encoded '?' in it",
        );
    }
    let escaped = |(i, _): (usize, &str)| {
        path.as_bytes()
            .get(i + 1..i + 3)
            .is_some_and(|hex| hex.iter().all(u8::is_ascii_hexdigit))
    };
    if path.match_indices('%').any(escaped) {
        return Some(
            "must be written decoded, such as '/a b' for '/a%20b': that is how request paths are compared. MatchPath matches a path that is encoded twice",
        );
    }
    let mut segments: Vec<&str> = path[1..].split('/').collect();
    // A trailing '/' leaves no segment empty, and what ends a prefix is only the start of one
    let last = segments.pop();
    let dots = |s: &str| matches!(s.split(';').next(), Some("." | ".."));
    let refused = path.contains('\\')
        || path.contains(|c: char| c.is_ascii_control())
        || segments.iter().any(|s| s.is_empty() || s.starts_with(';') || dots(s))
        || (!prefix && last.is_some_and(dots));
    refused.then_some(
        "no request gets this far with such a path: r7 answers 400 for an empty, '.' or '..' segment, a backslash or a control character",
    )
}

/// Java's `String.strip`.
fn java_strip(text: &str) -> &str {
    text.trim_matches(|c: char| {
        matches!(c, '\u{1C}'..='\u{1F}')
            || (c.is_whitespace() && !matches!(c, '\u{A0}' | '\u{2007}' | '\u{202F}' | '\u{85}'))
    })
}

#[derive(Deserialize)]
struct MethodConfig {
    include: Option<Vec<Option<String>>>,
}

impl Validate for MethodConfig {
    fn validate(&self, v: &mut Validation) {
        v.required("include", self.include.as_ref());
        v.no_empty_entries("include", self.include.as_deref(), "a method");
        v.not_empty("include", self.include.as_deref());
        for method in self.include.iter().flatten().flatten() {
            let upper = method.to_ascii_uppercase();
            if method.is_empty() || !method.chars().all(is_token_char) {
                v.invalid_text(
                    "include",
                    Some(method),
                    "no request can have this method; give one method per entry",
                );
            } else if *method != upper && METHODS.contains(&upper.as_str()) {
                v.invalid_text(
                    "include",
                    Some(method),
                    &format!("methods are told apart by case: write {upper}"),
                );
            }
        }
    }
}

#[derive(Deserialize)]
struct PathConfig {
    path: Option<String>,
}

impl Validate for PathConfig {
    fn validate(&self, v: &mut Validation) {
        v.required("path", self.path.as_ref());
        if let Some(path) = self.path.as_deref()
            && let Some(problem) = path_problem(path, false)
        {
            v.invalid_text("path", Some(path), problem);
        }
    }
}

#[derive(Deserialize)]
struct PathPrefixConfig {
    prefix: Option<String>,
}

impl Validate for PathPrefixConfig {
    fn validate(&self, v: &mut Validation) {
        v.required("prefix", self.prefix.as_ref());
        // An empty prefix is the prefix of every path
        if let Some(prefix) = self.prefix.as_deref().filter(|p| !p.is_empty())
            && let Some(problem) = path_problem(prefix, true)
        {
            v.invalid_text("prefix", Some(prefix), problem);
        }
    }
}

#[derive(Deserialize)]
struct RemoteAddrConfig {
    source: Option<String>,
}

impl Validate for RemoteAddrConfig {
    fn validate(&self, v: &mut Validation) {
        v.required("source", self.source.as_ref());
        if let Some(source) = &self.source
            && let Err(message) = CidrRange::parse(source)
        {
            v.field_error("source", message);
        }
    }
}

#[derive(Deserialize)]
struct StatusConfig {
    include: Option<Vec<Option<String>>>,
}

const LOWEST_STATUS: u16 = 100;
const HIGHEST_STATUS: u16 = 599;

/// A status code (`404`) or class (`5xx`, any case) as the range it covers.
fn status_range(value: Option<&str>) -> Option<(u16, u16)> {
    let trimmed = value?.trim_matches(|c| c <= ' ').to_lowercase();
    let chars: Vec<char> = trimmed.chars().collect();
    if chars.len() != 3 || !('1'..='5').contains(&chars[0]) {
        return None;
    }
    let first = (chars[0] as u16 - u16::from(b'0')) * 100;
    if trimmed.ends_with("xx") {
        return Some((first, first + 99));
    }
    if !chars[1].is_ascii_digit() || !chars[2].is_ascii_digit() {
        return None;
    }
    let code = trimmed.parse().ok()?;
    Some((code, code))
}

impl Validate for StatusConfig {
    fn validate(&self, v: &mut Validation) {
        let include = self.include.as_deref().unwrap_or_default();
        if include.is_empty() {
            v.field_error("include", "name at least one status code (404) or class (5xx)");
            return;
        }
        for (i, value) in include.iter().enumerate() {
            if status_range(value.as_deref()).is_none() {
                v.field_error(
                    &format!("include[{i}]"),
                    format!(
                        "'{}' is not a status code from {LOWEST_STATUS} to {HIGHEST_STATUS} or a class from 1xx to 5xx",
                        value.as_deref().unwrap_or("null")
                    ),
                );
            }
        }
    }
}

fn text(value: Option<String>) -> String {
    value.unwrap_or_default()
}

fn request_predicate(name: &str, value: &Node, v: &mut Validation) -> Option<Predicate> {
    Some(match name {
        "Cookie" => bind_checked::<NameValueRequired>(name, value, v).map(|c| Predicate::Cookie {
            name: text(c.name),
            value: text(c.value),
        })?,
        "HasCookie" => {
            bind_checked::<NameRequired>(name, value, v).map(|c| Predicate::HasCookie { name: text(c.name) })?
        }
        "HasQueryParameter" => {
            bind_checked::<NameRequired>(name, value, v).map(|c| Predicate::HasQueryParameter { name: text(c.name) })?
        }
        "HasRequestHeader" => {
            bind_checked::<NameRequired>(name, value, v).map(|c| Predicate::HasRequestHeader { name: text(c.name) })?
        }
        "Host" => bind_checked::<HostConfig>(name, value, v).map(|c| Predicate::Host {
            names: c.names(),
            hosts: c.hosts.unwrap_or_default(),
        })?,
        "MatchCookie" => bind_checked::<NameRegexp>(name, value, v).map(|c| Predicate::MatchCookie {
            name: text(c.name),
            regexp: text(c.regexp),
        })?,
        "MatchPath" => {
            bind_checked::<RegexpOnly>(name, value, v).map(|c| Predicate::MatchPath { regexp: text(c.regexp) })?
        }
        "MatchQueryParameter" => {
            bind_checked::<NameRegexp>(name, value, v).map(|c| Predicate::MatchQueryParameter {
                name: text(c.name),
                regexp: text(c.regexp),
            })?
        }
        "MatchRequestHeader" => bind_checked::<NameRegexp>(name, value, v).map(|c| Predicate::MatchRequestHeader {
            name: text(c.name),
            regexp: text(c.regexp),
        })?,
        "Method" => bind_checked::<MethodConfig>(name, value, v).map(|c| Predicate::Method {
            include: c.include.unwrap_or_default(),
        })?,
        "Path" => bind_checked::<PathConfig>(name, value, v).map(|c| Predicate::Path { path: text(c.path) })?,
        "PathPrefix" => bind_checked::<PathPrefixConfig>(name, value, v)
            .map(|c| Predicate::PathPrefix { prefix: text(c.prefix) })?,
        "QueryParameter" => bind_checked::<NameValueRequired>(name, value, v).map(|c| Predicate::QueryParameter {
            name: text(c.name),
            value: text(c.value),
        })?,
        "RemoteAddr" => {
            let c = bind_checked::<RemoteAddrConfig>(name, value, v)?;
            let source = text(c.source);
            let range = CidrRange::parse(&source).ok()?;
            Predicate::RemoteAddr { source, range }
        }
        "RequestHeader" => bind_checked::<NameValueNotBlank>(name, value, v).map(|c| Predicate::RequestHeader {
            name: text(c.name),
            value: text(c.value),
        })?,
        _ => extension(name, value, v)?,
    })
}

fn response_predicate(name: &str, value: &Node, v: &mut Validation) -> Option<Predicate> {
    Some(match name {
        "HasResponseHeader" => {
            bind_checked::<NameNotBlank>(name, value, v).map(|c| Predicate::HasResponseHeader { name: text(c.name) })?
        }
        "MatchResponseHeader" => {
            bind_checked::<NameRegexp>(name, value, v).map(|c| Predicate::MatchResponseHeader {
                name: text(c.name),
                regexp: text(c.regexp),
            })?
        }
        "ResponseHeader" => bind_checked::<NameValueNotBlank>(name, value, v).map(|c| Predicate::ResponseHeader {
            name: text(c.name),
            value: text(c.value),
        })?,
        "Status" => {
            let c = bind_checked::<StatusConfig>(name, value, v)?;
            let include = c.include.unwrap_or_default();
            let ranges = include.iter().filter_map(|s| status_range(s.as_deref())).collect();
            Predicate::Status { include, ranges }
        }
        _ => extension(name, value, v)?,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn numbers_as_a_config_file_writes_them() {
        assert_eq!(plain_number(1.0), "1");
        assert_eq!(plain_number(0.5), "0.5");
        assert_eq!(plain_number(1e-7), "0.0000001");
        assert_eq!(plain_number(1000.0), "1000");
        assert_eq!(plain_number(-0.0), "0");
        assert_eq!(plain_number(f64::NAN), "NaN");
        assert_eq!(plain_number(f64::INFINITY), "Infinity");
        assert_eq!(plain_number(f64::NEG_INFINITY), "-Infinity");
        assert_eq!(plain_number(1e300), format!("1{}", "0".repeat(300)));
    }

    #[test]
    fn status_classes_and_codes() {
        assert_eq!(status_range(Some("5XX")), Some((500, 599)));
        assert_eq!(status_range(Some(" 404 ")), Some((404, 404)));
        assert_eq!(status_range(Some("600")), None);
        assert_eq!(status_range(Some("4x4")), None);
    }

    #[test]
    fn closest_name_within_five_edits() {
        assert_eq!(closest_within_five("PathPrefx", &all_names()), Some("PathPrefix"));
        assert_eq!(closest_within_five("Zeta", &all_names()), Some("Path"));
    }

    #[test]
    fn paths_methods_hosts_that_requests_have_are_taken() {
        for path in [
            "/",
            "*",
            "/a/",
            "/a b",
            "/100%",
            "/a;v=1/b",
            "/...",
            "/.well-known/x",
            "/a%",
        ] {
            assert_eq!(path_problem(path, false), None, "{path}");
        }
        for prefix in ["/", "/a/.", "/.", "/a/..", "/a/;"] {
            assert_eq!(path_problem(prefix, true), None, "{prefix}");
        }
        for path in ["/.", "/a/..;x", "/a/;x/b", "/a\u{7f}"] {
            assert!(path_problem(path, false).is_some(), "{path}");
        }
        for host in ["a_b.example.com", "10.0.0.1", "::1", "[::1]", "xn--bcher-kva.example"] {
            assert!(is_host_name(host), "{host}");
        }
    }
}
