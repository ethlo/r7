//! Testing a request against a route's `match`, as Java's predicates test a `GatewayRequest`.

use r7_core::predicates::{Condition, Predicate};

/// What a request-side condition looks at.
pub struct RequestView<'a> {
    pub method: &'a str,
    /// The decoded path.
    pub path: &'a str,
    pub headers: &'a crate::headers::Headers,
}

/// Why a condition cannot run in this gateway yet.
pub fn unsupported(condition: &Condition) -> Option<String> {
    match condition {
        Condition::Constant(_) => None,
        Condition::And(all) | Condition::Or(all) => all.iter().find_map(unsupported),
        Condition::Not(inner) => unsupported(inner),
        Condition::Request(
            Predicate::PathPrefix { .. } | Predicate::Path { .. } | Predicate::Method { .. } | Predicate::Host { .. },
        ) => None,
        other => Some(other.name()),
    }
}

/// A host as `HostFactory.normalise` keeps it: no brackets, no trailing dot.
fn normalise(host: &str) -> &str {
    let mut name = host;
    if name.len() >= 2 && name.starts_with('[') && name.ends_with(']') {
        name = &name[1..name.len() - 1];
    }
    if name.len() > 1 && name.ends_with('.') {
        name = &name[..name.len() - 1];
    }
    name
}

/// The host part of a `Host` value as `HostFactory` compares it; `None` for an unclosed bracket.
fn request_host(value: &str) -> Option<&str> {
    if let Some(rest) = value.strip_prefix('[') {
        return rest.find(']').map(|close| &rest[..close]);
    }
    let end = value.find(':').unwrap_or(value.len());
    let host = &value[..end];
    Some(if host.len() > 1 && host.ends_with('.') {
        &host[..host.len() - 1]
    } else {
        host
    })
}

pub fn matches(condition: &Condition, request: &RequestView<'_>) -> bool {
    match condition {
        Condition::Constant(value) => *value,
        Condition::And(all) => all.iter().all(|c| matches(c, request)),
        Condition::Or(any) => any.iter().any(|c| matches(c, request)),
        Condition::Not(inner) => !matches(inner, request),
        Condition::Request(predicate) => match predicate {
            Predicate::PathPrefix { prefix } => request.path.starts_with(prefix.as_str()),
            Predicate::Path { path } => request.path == path,
            Predicate::Method { include } => include.iter().flatten().any(|m| m == request.method),
            Predicate::Host { names, .. } => request
                .headers
                .first("Host")
                .and_then(request_host)
                .is_some_and(|host| names.iter().any(|n| normalise(n).eq_ignore_ascii_case(host))),
            _ => false,
        },
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hosts_compare_as_java_compares_them() {
        assert_eq!(request_host("API.example.com.:8080"), Some("API.example.com"));
        assert_eq!(request_host("[::1]:80"), Some("::1"));
        assert_eq!(request_host("[::1"), None);
        assert_eq!(normalise("[::1]"), "::1");
        assert_eq!(normalise("a.example."), "a.example");
    }
}
