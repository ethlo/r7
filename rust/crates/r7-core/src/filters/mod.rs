//! The filters `routes.yaml` can name: where each may be declared, and its settings read and
//! validated as Java's filter factories read them.

mod configs;
mod template;

use r7_config::bind::bind_value;
use r7_config::validation::Validation;
use r7_config::yaml::Node;
use serde::de::DeserializeOwned;

use crate::predicates::closest_within_five;

/// Where a filter is declared: one instance for everything beneath it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum DeclarationLevel {
    Root,
    Group,
    Route,
}

impl DeclarationLevel {
    pub fn label(self) -> &'static str {
        match self {
            DeclarationLevel::Root => "the root",
            DeclarationLevel::Group => "a group",
            DeclarationLevel::Route => "a route",
        }
    }
}

/// Every filter's name, sorted, as the unknown-filter message lists them.
pub const NAMES: [&str; 33] = [
    "AddCorrelationId",
    "AddQueryParameter",
    "AddRequestHeader",
    "AddResponseHeader",
    "BasicAuth",
    "CircuitBreaker",
    "Cors",
    "InjectBasicAuth",
    "JwtAuth",
    "RateLimiter",
    "RemoveQueryParameter",
    "RemoveRequestCookie",
    "RemoveRequestHeader",
    "RemoveResponseHeader",
    "RequestSizeLimit",
    "RequireCookie",
    "RequireMatchCookie",
    "RequireMatchQueryParameter",
    "RequireMatchRequestHeader",
    "RequireQueryParameter",
    "RequireRequestHeader",
    "ReturnResponse",
    "RewritePath",
    "SetQueryParameter",
    "SetRequestCookie",
    "SetRequestHeader",
    "SetResponseCookie",
    "SetResponseHeader",
    "SetStatus",
    "SimpleMetrics",
    "StaticContent",
    "StripPathPrefix",
    "TemplateRedirect",
];

/// Whether `name` is a filter, or the problem naming it is.
pub fn known(name: &str) -> Result<(), String> {
    if NAMES.contains(&name) {
        return Ok(());
    }
    let suggestion = closest_within_five(name, &NAMES).map_or_else(String::new, |c| format!(" Did you mean '{c}'?"));
    Err(format!(
        "Unknown filter: '{name}'.{suggestion} Available filters are: {}",
        NAMES.join(", ")
    ))
}

/// Where the filter named may be declared.
pub fn levels(name: &str) -> &'static [DeclarationLevel] {
    match name {
        // Its state belongs to one upstream
        "CircuitBreaker" => &[DeclarationLevel::Route],
        _ => &[DeclarationLevel::Root, DeclarationLevel::Group, DeclarationLevel::Route],
    }
}

/// A filter, its settings validated. A clone shares the settings, so a root or group filter
/// copied into each route's chain is held once, as Java shares the filter instance. Its `Debug`
/// shows the name only: settings can be secrets.
#[derive(Clone)]
pub struct Filter {
    pub name: String,
    /// The settings as written.
    pub args: std::sync::Arc<Node>,
    /// For RewritePath: whether its replacement sets the query.
    pub sets_query: bool,
}

impl std::fmt::Debug for Filter {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Filter")
            .field("name", &self.name)
            .finish_non_exhaustive()
    }
}

/// A filter's settings as its Java factory's `Config` reads and validates them.
trait FilterConfig: DeserializeOwned {
    fn validate(&self, v: &mut Validation);

    /// For RewritePath: whether its replacement sets the query, once validated.
    fn sets_query(&self) -> bool {
        false
    }
}

/// The filter `name` with settings `args`, or `None` with its problems on `v`, the filter's own
/// result (`...filters[i].Name`), as Java's `instantiateFilters` reports them.
pub fn create(name: &str, args: &Node, v: &mut Validation) -> Option<Filter> {
    if let Err(message) = known(name) {
        v.error(None, message);
        return None;
    }
    use configs::*;
    let sets_query = match name {
        "AddCorrelationId" => check::<AddCorrelationId>(args, v),
        "AddQueryParameter" | "SetQueryParameter" => check::<QueryValue>(args, v),
        "AddRequestHeader" | "AddResponseHeader" | "SetRequestHeader" | "SetResponseHeader" => {
            check::<HeaderValue>(args, v)
        }
        "BasicAuth" => check::<BasicAuth>(args, v),
        "CircuitBreaker" => check::<CircuitBreaker>(args, v),
        "Cors" => check::<Cors>(args, v),
        "InjectBasicAuth" => check::<InjectBasicAuth>(args, v),
        "JwtAuth" => check::<JwtAuth>(args, v),
        "RateLimiter" => check::<RateLimiter>(args, v),
        "RemoveQueryParameter" | "RemoveRequestCookie" | "RemoveRequestHeader" | "RemoveResponseHeader" => {
            check::<NameOnly>(args, v)
        }
        "RequestSizeLimit" => check::<RequestSizeLimit>(args, v),
        "RequireCookie" | "RequireQueryParameter" | "RequireRequestHeader" => check::<RequireNamed>(args, v),
        "RequireMatchCookie" => check::<RequireMatchCookie>(args, v),
        "RequireMatchQueryParameter" | "RequireMatchRequestHeader" => check::<RequireMatch>(args, v),
        "ReturnResponse" => check::<ReturnResponse>(args, v),
        "RewritePath" => check::<RewritePath>(args, v),
        "SetRequestCookie" => check::<CookieValue>(args, v),
        "SetResponseCookie" => check::<SetResponseCookie>(args, v),
        "SetStatus" => check::<SetStatus>(args, v),
        "SimpleMetrics" => check::<SimpleMetrics>(args, v),
        "StaticContent" => check::<StaticContent>(args, v),
        "StripPathPrefix" => check::<StripPathPrefix>(args, v),
        "TemplateRedirect" => check::<TemplateRedirect>(args, v),
        _ => None,
    }?;
    Some(Filter {
        name: name.to_owned(),
        args: std::sync::Arc::new(args.clone()),
        sets_query,
    })
}

/// Binds and validates `C`: whether the filter's replacement sets the query, or `None` with its
/// problems on `v`.
fn check<C: FilterConfig>(args: &Node, v: &mut Validation) -> Option<bool> {
    let config: C = match bind_value(args, v.path()) {
        Ok(config) => config,
        Err(problem) => {
            v.add(problem);
            return None;
        }
    };
    config.validate(v);
    (!v.has_errors()).then(|| config.sets_query())
}
