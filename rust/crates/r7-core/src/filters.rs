//! The filters `routes.yaml` can name: where each may be declared, and its settings read and
//! validated as Java's filter factories read them.

use r7_config::validation::Validation;
use r7_config::yaml::Node;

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
pub const NAMES: [&str; 32] = [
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

/// A filter, its settings validated.
#[derive(Debug, Clone)]
pub struct Filter {
    pub name: String,
    /// The settings as written.
    pub args: Node,
    /// For RewritePath: whether its replacement sets the query.
    pub sets_query: bool,
}

/// Whether the filters with these names have been ported: a corpus case naming another is not
/// yet held to Java's refusals.
pub fn ported(_name: &str) -> bool {
    false
}

/// The filter `name` with settings `args`, or `None` with its problems on `v`, the filter's own
/// result (`...filters[i].Name`).
pub fn create(name: &str, args: &Node, v: &mut Validation) -> Option<Filter> {
    if let Err(message) = known(name) {
        v.error(None, message);
        return None;
    }
    Some(Filter {
        name: name.to_owned(),
        args: args.clone(),
        sets_query: false,
    })
}
