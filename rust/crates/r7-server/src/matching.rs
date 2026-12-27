//! Testing a request against a route's `match`, as Java's predicates test a `GatewayRequest`.
//! Conditions are compiled once per route; regular expressions take the whole value, as
//! `Matcher.matches()` does.

use std::cell::Cell;
use std::net::IpAddr;
use std::sync::Arc;

use r7_config::cidr::CidrRange;
use r7_core::predicates::{Condition, Predicate};

use crate::extension::{self, AnyPredicate};
use crate::headers::Headers;
use crate::params::{self, Query};

/// What a request-side condition looks at.
#[derive(Clone, Copy)]
pub struct RequestView<'a> {
    pub method: &'a str,
    /// The decoded path.
    pub path: &'a str,
    pub headers: &'a Headers,
    pub query: &'a Query,
    /// The client address as r7 resolved it.
    pub remote: Option<IpAddr>,
}

/// A regular expression ran past its budget (`RegexBudgetExceededException`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OverBudget;

pub enum Cond {
    Const(bool),
    And(Vec<Cond>),
    Or(Vec<Cond>),
    Not(Box<Cond>),
    Pred(Pred),
    Sample(f64),
}

/// A decision's draw, `NaN` until a `Sample` first asks: every `Sample` of the decision tests the
/// same one, so a rate of 0.01 selects a subset of a rate of 0.1.
pub fn drawn(draw: &Cell<f64>) -> f64 {
    if draw.get().is_nan() {
        // 53 random bits as a double in [0, 1), as ThreadLocalRandom.nextDouble
        draw.set((crate::ids::next_random() >> 11) as f64 / (1u64 << 53) as f64);
    }
    draw.get()
}

/// A compiled `regexp`, tested as `Matcher.matches()` tests it.
pub struct Pattern(fancy_regex::Regex);

impl Pattern {
    pub fn new(expression: &str) -> Result<Self, String> {
        r7_core::regex::whole_input(expression).map(Pattern)
    }

    pub fn matches(&self, value: &str) -> Result<bool, OverBudget> {
        self.0.is_match(value).map_err(|_| OverBudget)
    }
}

pub enum Pred {
    PathPrefix(String),
    Path(String),
    Method(Vec<String>),
    Host(Vec<String>),
    Cookie {
        name: String,
        value: String,
    },
    HasCookie(String),
    HasQueryParameter(String),
    HasRequestHeader(String),
    MatchCookie {
        name: String,
        pattern: Pattern,
    },
    MatchPath(Pattern),
    MatchQueryParameter {
        name: String,
        pattern: Pattern,
    },
    MatchRequestHeader {
        name: String,
        pattern: Pattern,
    },
    QueryParameter {
        name: String,
        value: String,
    },
    RemoteAddr(CidrRange),
    RequestHeader {
        name: String,
        value: String,
    },
    /// Not one of r7's own
    Extension(Arc<dyn AnyPredicate>),
}

/// A host as `HostFactory.normalise` keeps it: no brackets, no trailing dot.
fn normalise(host: &str) -> String {
    let mut name = host;
    if name.len() >= 2 && name.starts_with('[') && name.ends_with(']') {
        name = &name[1..name.len() - 1];
    }
    if name.len() > 1 && name.ends_with('.') {
        name = &name[..name.len() - 1];
    }
    name.to_owned()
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

impl Cond {
    /// The running form of a built condition; `Err` names what cannot decide routing.
    pub fn build(condition: &Condition) -> Result<Self, String> {
        Ok(match condition {
            Condition::Constant(value) => Cond::Const(*value),
            Condition::And(all) => Cond::And(all.iter().map(Cond::build).collect::<Result<_, _>>()?),
            Condition::Or(any) => Cond::Or(any.iter().map(Cond::build).collect::<Result<_, _>>()?),
            Condition::Not(inner) => Cond::Not(Box::new(Cond::build(inner)?)),
            Condition::Request(predicate) => Cond::Pred(Pred::build(predicate)?),
            Condition::Sample(rate) => Cond::Sample(*rate),
            other => return Err(format!("the {} predicate cannot decide routing", other.name())),
        })
    }

    /// `draw`: of this choice of a route.
    pub fn matches(&self, request: &RequestView<'_>, draw: &Cell<f64>) -> Result<bool, OverBudget> {
        Ok(match self {
            Cond::Const(value) => *value,
            Cond::And(all) => {
                for c in all {
                    if !c.matches(request, draw)? {
                        return Ok(false);
                    }
                }
                true
            }
            Cond::Or(any) => {
                for c in any {
                    if c.matches(request, draw)? {
                        return Ok(true);
                    }
                }
                false
            }
            Cond::Not(inner) => !inner.matches(request, draw)?,
            Cond::Pred(predicate) => predicate.matches(request)?,
            Cond::Sample(rate) => drawn(draw) < *rate,
        })
    }
}

/// `RepeatedValues.allMatch` over any values: each must match, and there must be one.
pub fn all_match<'a>(values: impl Iterator<Item = &'a str>, pattern: &Pattern) -> Result<bool, OverBudget> {
    let mut any = false;
    for value in values {
        if !pattern.matches(value)? {
            return Ok(false);
        }
        any = true;
    }
    Ok(any)
}

/// `RepeatedValues.allCookiesMatch`: the cookie is there, and every occurrence matches.
pub fn cookies_match(headers: &Headers, name: &str, pattern: &Pattern) -> Result<bool, OverBudget> {
    if params::cookie(&params::cookies(headers), name).is_none() {
        return Ok(false);
    }
    let mut over = false;
    let all = params::all_cookies(headers, name, |v| {
        pattern.matches(v).unwrap_or_else(|_| {
            over = true;
            false
        })
    });
    if over { Err(OverBudget) } else { Ok(all) }
}

/// `RepeatedValues.allEqual`.
fn all_equal<'a>(values: impl Iterator<Item = &'a str>, expected: &str) -> bool {
    let mut any = false;
    for value in values {
        if value != expected {
            return false;
        }
        any = true;
    }
    any
}

impl Pred {
    pub(crate) fn build(predicate: &Predicate) -> Result<Self, String> {
        Ok(match predicate {
            Predicate::PathPrefix { prefix } => Pred::PathPrefix(prefix.clone()),
            Predicate::Path { path } => Pred::Path(path.clone()),
            Predicate::Method { include } => Pred::Method(include.iter().flatten().cloned().collect()),
            Predicate::Host { names, .. } => Pred::Host(names.iter().map(|n| normalise(n)).collect()),
            Predicate::Cookie { name, value } => Pred::Cookie {
                name: name.clone(),
                value: value.clone(),
            },
            Predicate::HasCookie { name } => Pred::HasCookie(name.clone()),
            Predicate::HasQueryParameter { name } => Pred::HasQueryParameter(name.clone()),
            Predicate::HasRequestHeader { name } => Pred::HasRequestHeader(name.clone()),
            Predicate::MatchCookie { name, regexp } => Pred::MatchCookie {
                name: name.clone(),
                pattern: Pattern::new(regexp)?,
            },
            Predicate::MatchPath { regexp } => Pred::MatchPath(Pattern::new(regexp)?),
            Predicate::MatchQueryParameter { name, regexp } => Pred::MatchQueryParameter {
                name: name.clone(),
                pattern: Pattern::new(regexp)?,
            },
            Predicate::MatchRequestHeader { name, regexp } => Pred::MatchRequestHeader {
                name: name.clone(),
                pattern: Pattern::new(regexp)?,
            },
            Predicate::QueryParameter { name, value } => Pred::QueryParameter {
                name: name.clone(),
                value: value.clone(),
            },
            Predicate::RemoteAddr { range, .. } => Pred::RemoteAddr(range.clone()),
            Predicate::RequestHeader { name, value } => Pred::RequestHeader {
                name: name.clone(),
                value: value.clone(),
            },
            Predicate::Extension(extension) => Pred::Extension(extension::running(&extension.instance)?),
            other => return Err(format!("the {} predicate cannot decide routing", other.name())),
        })
    }

    pub(crate) fn matches(&self, r: &RequestView<'_>) -> Result<bool, OverBudget> {
        Ok(match self {
            Pred::PathPrefix(prefix) => r.path.starts_with(prefix.as_str()),
            Pred::Path(path) => r.path == path,
            Pred::Method(include) => include.iter().any(|m| m == r.method),
            Pred::Host(names) => r
                .headers
                .first("Host")
                .and_then(request_host)
                .is_some_and(|host| names.iter().any(|n| n.eq_ignore_ascii_case(host))),
            Pred::Cookie { name, value } => {
                params::cookie(&params::cookies(r.headers), name).is_some()
                    && params::all_cookies(r.headers, name, |v| v == value)
            }
            Pred::HasCookie(name) => params::cookie(&params::cookies(r.headers), name).is_some(),
            Pred::HasQueryParameter(name) => r.query.contains(name),
            Pred::HasRequestHeader(name) => r.headers.first(name).is_some(),
            Pred::MatchCookie { name, pattern } => cookies_match(r.headers, name, pattern)?,
            Pred::MatchPath(pattern) => pattern.matches(r.path)?,
            Pred::MatchQueryParameter { name, pattern } => all_match(r.query.get_all(name), pattern)?,
            Pred::MatchRequestHeader { name, pattern } => all_match(r.headers.all(name), pattern)?,
            Pred::QueryParameter { name, value } => all_equal(r.query.get_all(name), value),
            Pred::RemoteAddr(range) => r.remote.is_some_and(|a| range.contains(a)),
            Pred::RequestHeader { name, value } => all_equal(r.headers.all(name), value),
            Pred::Extension(predicate) => predicate.test(&extension::Request::new(*r)),
        })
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

    #[test]
    fn repeated_values_must_all_agree() {
        let mut h = Headers::new();
        h.add("X-A", "1");
        h.add("X-A", "2");
        let q = Query::parse("a=1&a=1");
        let r = RequestView {
            method: "GET",
            path: "/x",
            headers: &h,
            query: &q,
            remote: None,
        };
        let header = Pred::RequestHeader {
            name: "X-A".into(),
            value: "1".into(),
        };
        assert!(!header.matches(&r).unwrap());
        let query = Pred::QueryParameter {
            name: "a".into(),
            value: "1".into(),
        };
        assert!(query.matches(&r).unwrap());
        let digits = Pred::MatchRequestHeader {
            name: "X-A".into(),
            pattern: Pattern::new("\\d").unwrap(),
        };
        assert!(digits.matches(&r).unwrap());
        assert!(!Pred::HasRequestHeader("X-B".into()).matches(&r).unwrap());
    }

    #[test]
    fn every_sample_of_one_choice_tests_the_same_draw() {
        let (headers, query) = (Headers::new(), Query::parse(""));
        let r = RequestView {
            method: "GET",
            path: "/x",
            headers: &headers,
            query: &query,
            remote: None,
        };
        let matched = |condition: &Condition| {
            let condition = Cond::build(condition).expect("may choose a route");
            (0..1000)
                .filter(|_| condition.matches(&r, &Cell::new(f64::NAN)).unwrap())
                .count()
        };
        let half = || Condition::Sample(0.5);
        assert_eq!(
            matched(&Condition::And(vec![half(), Condition::Not(Box::new(half()))])),
            0
        );
        assert_eq!(matched(&Condition::Sample(1.0)), 1000);
        let some = matched(&half());
        assert!((300..700).contains(&some), "{some}");
    }
}
