//! The routes as the management view shows them, with the chain of filters around the upstream. Every
//! value a setting could hold a secret in is masked.

use r7_config::human_units::{format_duration, format_size};
use r7_config::safe_headers::HeaderNameSet;
use r7_config::yaml::Node;
use serde::Serialize;
use serde_json::{Map, Value, json};

use crate::build::{BuiltRoute, JournalPolicy, JournalRule, Snapshot};
use crate::filters::{Filter, template};
use crate::predicates::Condition;
use crate::routes::{JournalLevel, TargetStateOverride, UpstreamConfig};
use crate::uri;

/// What a masked value shows.
const MASK: &str = "******";

/// The headers whose values the view shows unmasked, as the journal does.
pub struct SafeHeaders<'a> {
    pub request: &'a HeaderNameSet,
    pub response: &'a HeaderNameSet,
}

/// The snapshot's part of the management view: its version and digest, the journal policy for
/// requests refused before routing, and each route in the order it is tried.
#[derive(Debug, Clone, Default, Serialize)]
pub struct Routes {
    #[serde(rename = "route_version")]
    pub version: Option<String>,
    #[serde(rename = "route_source_digest")]
    pub source_digest: Option<String>,
    pub unrouted_journal: Value,
    #[serde(rename = "route_configs")]
    pub configs: Vec<Value>,
}

impl Routes {
    pub fn of(snapshot: &Snapshot, safe: &SafeHeaders<'_>) -> Self {
        let routes = snapshot.routes.iter().enumerate();
        Self {
            version: snapshot.version.clone(),
            source_digest: snapshot.source_digest.clone(),
            unrouted_journal: snapshot.unrouted.as_ref().map_or(Value::Null, journal),
            configs: routes.map(|(i, route)| route_config(route, i + 1, safe)).collect(),
        }
    }
}

/// With no upstream health known yet.
pub fn route_config(route: &BuiltRoute, order: usize, safe: &SafeHeaders<'_>) -> Value {
    let own = &route.filters[route.root_filters + route.group_filters..];
    let effective_match = match &route.group_match {
        Some(group) => node(&Condition::And(vec![(**group).clone(), (*route.own_match).clone()])),
        None => node(&route.own_match),
    };
    json!({
        "id": route.id,
        "group": route.group,
        "order": order,
        "match": effective_match,
        "journal": journal(&route.journal),
        "upstream": route.upstream.as_ref().map_or(Value::Null, upstream),
        "filters": own.iter().map(|f| json!({"name": f.name, "args": masked_args(f, safe)})).collect::<Vec<_>>(),
        "filter_nodes": filter_nodes(route),
    })
}

/// Base levels and caps, then the rules in the order they are checked, each with the earlier rules
/// that may override what it sets.
pub fn journal(policy: &JournalPolicy) -> Value {
    let mut rules = Vec::new();
    for (i, rule) in policy.on_request.iter().enumerate() {
        // on_response decides last, so every on_response rule may override an on_request one
        let before: Vec<&JournalRule> = policy.on_request[..i]
            .iter()
            .chain(&policy.on_response)
            .map(|r| &**r)
            .collect();
        rules.push(journal_rule("on_request", rule, &before));
    }
    for (i, rule) in policy.on_response.iter().enumerate() {
        let before: Vec<&JournalRule> = policy.on_response[..i].iter().map(|r| &**r).collect();
        rules.push(journal_rule("on_response", rule, &before));
    }
    json!({
        "request_level": level(policy.request),
        "response_level": level(policy.response),
        "request_truncate_body_at": cap(policy.request_truncate_at),
        "response_truncate_body_at": cap(policy.response_truncate_at),
        "rules": rules,
    })
}

/// Whether a journal rule sets a key.
type Sets = fn(&JournalRule) -> bool;

/// The keys a journal rule can set, as the view names them.
const RULE_KEYS: [(&str, Sets); 4] = [
    ("request", |r| r.request.is_some()),
    ("request.truncate_body_at", |r| r.request_truncate_at.is_some()),
    ("response", |r| r.response.is_some()),
    ("response.truncate_body_at", |r| r.response_truncate_at.is_some()),
];

fn journal_rule(stage: &str, rule: &JournalRule, before: &[&JournalRule]) -> Value {
    let mut overridden = Map::new();
    for (key, names) in RULE_KEYS {
        if names(rule) {
            let by: Vec<&str> = before.iter().filter(|r| names(r)).map(|r| r.label.as_str()).collect();
            if !by.is_empty() {
                overridden.insert(key.to_owned(), json!(by));
            }
        }
    }
    json!({
        "stage": stage,
        "label": rule.label,
        "path": rule.path,
        "request": rule.request.map(level),
        "response": rule.response.map(level),
        "request_truncate_body_at": cap(rule.request_truncate_at),
        "response_truncate_body_at": cap(rule.response_truncate_at),
        "rule_errors": 0,
        "may_be_overridden_by": overridden,
    })
}

fn level(level: JournalLevel) -> &'static str {
    match level {
        JournalLevel::None => "NONE",
        JournalLevel::Metadata => "METADATA",
        JournalLevel::Headers => "HEADERS",
        JournalLevel::Full => "FULL",
    }
}

fn cap(bytes: Option<u64>) -> Value {
    bytes.map_or(Value::Null, |b| json!(format_size(b)))
}

fn upstream(upstream: &UpstreamConfig) -> Value {
    let timeouts = upstream.timeouts();
    let health_check = upstream.health_check.as_ref().map_or(Value::Null, |h| {
        json!({
            "path": uri::with_masked_query(h.path()),
            "interval": format_duration(h.interval()),
            "fall": h.fall(),
            "rise": h.rise(),
            "override": match h.r#override.unwrap_or(TargetStateOverride::None) {
                TargetStateOverride::None => "NONE",
                TargetStateOverride::ForceUp => "FORCE_UP",
                TargetStateOverride::ForceDown => "FORCE_DOWN",
            },
        })
    });
    json!({
        "targets": targets(upstream),
        "read_timeout": format_duration(timeouts.read()),
        "connect_timeout": format_duration(timeouts.connect()),
        "health_check": health_check,
        "fallback_route_id": upstream.fallback.as_ref().and_then(|f| f.route_id.as_deref()),
        "preserve_host": upstream.preserve_host(),
    })
}

fn targets(upstream: &UpstreamConfig) -> Vec<String> {
    upstream
        .targets
        .iter()
        .flat_map(|targets| targets.iter())
        .map(|t| redact_url_credentials(t.url.as_deref().unwrap_or("")))
        .collect()
}

/// The user info of every URL in `text`, not only the outer one's (`http://a/x/http://user:pw@b`),
/// shown as the mask.
pub fn redact_url_credentials(text: &str) -> String {
    static USER_INFO: std::sync::LazyLock<fancy_regex::Regex> = std::sync::LazyLock::new(|| {
        fancy_regex::Regex::new(r"([A-Za-z][A-Za-z0-9+.-]*://)[^/@\s\]\[]+@").expect("a valid pattern")
    });
    USER_INFO
        .replace_all(text, format!("${{1}}{MASK}@").as_str())
        .into_owned()
}

fn node(condition: &Condition) -> Value {
    json!({
        "name": condition.name(),
        "summary": condition.summary(),
        "children": condition.children().into_iter().map(node).collect::<Vec<_>>(),
    })
}

/// Each filter of the chain wrapping the rest, the upstream innermost.
fn filter_nodes(route: &BuiltRoute) -> Value {
    let summary = match &route.upstream {
        Some(upstream) if upstream.targets.as_ref().is_some_and(|t| !t.is_empty()) => targets(upstream).join(", "),
        _ => "None".to_owned(),
    };
    let mut current = json!({
        "name": "upstream",
        "summary": summary,
        "level": "route",
        "on_client_request": false,
        "on_upstream_request": false,
        "on_client_response": false,
        "on_completed": false,
        "status": null,
        "child": null,
    });
    for (i, filter) in route.filters.iter().enumerate().rev() {
        let level = if i < route.root_filters {
            "root"
        } else if i < route.root_filters + route.group_filters {
            "group"
        } else {
            "route"
        };
        let [client_request, upstream_request, client_response, completed] = match filter.extension {
            // Every stage of one is run, whichever it has something to do in
            Some(_) => [true; 4],
            None => stages(&filter.name),
        };
        current = json!({
            "name": filter.name,
            "summary": filter.summary,
            "level": level,
            "on_client_request": client_request,
            "on_upstream_request": upstream_request,
            "on_client_response": client_response,
            "on_completed": completed,
            "status": status(&filter.name),
            "child": current,
        });
    }
    current
}

/// The stages a filter takes part in: client request, upstream request, client response, completed.
fn stages(name: &str) -> [bool; 4] {
    match name {
        "SimpleMetrics" => [true, false, true, true],
        "AddCorrelationId" => [false, true, true, false],
        "RateLimiter" | "Cors" => [true, false, true, false],
        "CircuitBreaker" => [true, false, false, true],
        "JwtAuth" | "ClientCredentials" => [true, true, false, false],
        "AddRequestHeader"
        | "SetRequestHeader"
        | "RemoveRequestHeader"
        | "AddQueryParameter"
        | "SetQueryParameter"
        | "RemoveQueryParameter"
        | "SetRequestCookie"
        | "RemoveRequestCookie"
        | "InjectBasicAuth"
        | "StripPathPrefix"
        | "RewritePath"
        | "StaticContent" => [false, true, false, false],
        "AddResponseHeader" | "SetResponseHeader" | "RemoveResponseHeader" | "SetResponseCookie" | "SetStatus" => {
            [false, false, true, false]
        }
        // The Require* filters, BasicAuth, RequestSizeLimit, ReturnResponse, TemplateRedirect
        _ => [true, false, false, false],
    }
}

/// A filter's status before it has seen a request, for the filters that report one.
fn status(name: &str) -> Value {
    match name {
        "CircuitBreaker" => json!({
            "health": "OK",
            "detail": "Closed",
            "values": {"consecutive_failures": 0, "rejected_requests": 0},
        }),
        "RateLimiter" => json!({
            "health": "OK",
            "detail": null,
            "values": {"rejected_requests": 0, "tracked_clients": 0},
        }),
        _ => Value::Null,
    }
}

/// A filter's settings that can hold a secret, each with what decides whether it is shown: the
/// header its name setting names, when that is a safe request or response header.
enum Secret {
    Always(&'static str),
    UnlessSafeRequestHeader(&'static str),
    UnlessSafeResponseHeader(&'static str),
}

fn secrets(name: &str) -> &'static [Secret] {
    use Secret::*;
    match name {
        "AddRequestHeader" | "SetRequestHeader" => &[UnlessSafeRequestHeader("value")],
        "AddResponseHeader" | "SetResponseHeader" => &[UnlessSafeResponseHeader("value")],
        "AddQueryParameter" | "SetQueryParameter" | "SetRequestCookie" | "SetResponseCookie" => &[Always("value")],
        "RequireMatchCookie" | "RequireMatchQueryParameter" | "RequireMatchRequestHeader" => &[Always("regexp")],
        "BasicAuth" => &[Always("users")],
        "InjectBasicAuth" => &[Always("password")],
        _ => &[],
    }
}

/// The settings as written, each secret one masked.
fn masked_args(filter: &Filter, safe: &SafeHeaders<'_>) -> Value {
    let Node::Map(entries) = &*filter.args else {
        return match filter.extension {
            Some(_) => Value::Null,
            None => json_of(&filter.args),
        };
    };
    let header = filter.args.get("name").and_then(|n| match n {
        Node::Str(s) => Some(s.as_str()),
        _ => None,
    });
    let masked = |key: &str| {
        // Which settings of an extension are secrets, only its author knows: its summary shows
        // what may be shown
        if filter.extension.is_some() {
            return true;
        }
        secrets(&filter.name).iter().any(|secret| match secret {
            Secret::Always(k) => *k == key,
            Secret::UnlessSafeRequestHeader(k) => *k == key && !header.is_some_and(|h| safe.request.contains(h)),
            Secret::UnlessSafeResponseHeader(k) => *k == key && !header.is_some_and(|h| safe.response.contains(h)),
        })
    };
    Value::Object(
        entries
            .iter()
            .map(|(k, v)| {
                (
                    k.clone(),
                    if masked(k) {
                        json!(MASK)
                    } else {
                        without_queries(k, json_of(v))
                    },
                )
            })
            .collect(),
    )
}

/// A built-in filter's setting, the query of a URL in it masked: `jwks_url`, also of each of
/// `issuers`, and what `RewritePath` makes of the path.
fn without_queries(name: &str, value: Value) -> Value {
    match value {
        Value::String(url) if name == "jwks_url" => json!(uri::with_masked_query(&url)),
        Value::String(replacement) if name == "replacement" => json!(template::masked(&replacement)),
        Value::Array(items) => items.into_iter().map(|item| without_queries(name, item)).collect(),
        Value::Object(entries) => entries
            .into_iter()
            .map(|(k, v)| {
                let shown = without_queries(&k, v);
                (k, shown)
            })
            .collect(),
        other => other,
    }
}

fn json_of(node: &Node) -> Value {
    match node {
        Node::Null => Value::Null,
        Node::Bool(b) => json!(b),
        Node::Int(i) => json!(i),
        Node::Long(l) => json!(l),
        Node::BigInt(digits) => serde_json::from_str(digits).unwrap_or_else(|_| json!(digits)),
        Node::Str(s) => json!(s),
        Node::Map(entries) => Value::Object(entries.iter().map(|(k, v)| (k.clone(), json_of(v))).collect()),
        Node::Seq(items) => Value::Array(items.iter().map(json_of).collect()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_query_of_a_configured_url_is_masked() {
        let settings = json!([
            {"jwks_url": "https://h/keys?key=hunter2", "issuer": "https://h/r"},
            {"jwks_url": "https://h/keys"},
        ]);
        let shown = without_queries("issuers", settings);
        assert_eq!(shown[0]["jwks_url"], "https://h/keys?key=******");
        assert_eq!(shown[0]["issuer"], "https://h/r");
        assert_eq!(shown[1]["jwks_url"], "https://h/keys");
        assert_eq!(without_queries("replacement", json!("/$1?k=hunter2")), "/$1?k=******");
    }
}
