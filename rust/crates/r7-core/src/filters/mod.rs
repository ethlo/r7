//! The filters `routes.yaml` can name: where each may be declared, and its settings read and
//! validated.

pub mod configs;
pub mod template;

use r7_config::bind::{bind_value, closest};
use r7_config::validation::Validation;
use r7_config::yaml::Node;
use serde::de::DeserializeOwned;

use crate::extensions::{self, Instance};

/// Where a filter is declared: one instance for everything beneath it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum DeclarationLevel {
    /// Under `filters` at the top of routes.yaml: every route.
    Root,
    /// In a group: every route of the group.
    Group,
    /// In one route.
    Route,
}

impl DeclarationLevel {
    /// The level in words, as r7's messages name it: "the root", "a group" or "a route".
    pub fn label(self) -> &'static str {
        match self {
            DeclarationLevel::Root => "the root",
            DeclarationLevel::Group => "a group",
            DeclarationLevel::Route => "a route",
        }
    }
}

pub const ALL_LEVELS: &[DeclarationLevel] = &[DeclarationLevel::Root, DeclarationLevel::Group, DeclarationLevel::Route];

/// Every filter of r7's own by name, sorted, as the unknown-filter message lists them.
pub const NAMES: [&str; 34] = [
    "AddCorrelationId",
    "AddQueryParameter",
    "AddRequestHeader",
    "AddResponseHeader",
    "BasicAuth",
    "CircuitBreaker",
    "ClientCredentials",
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
    let mut names = NAMES.to_vec();
    names.extend(extensions::filters().iter().map(|f| f.name));
    if names.contains(&name) {
        return Ok(());
    }
    names.sort_unstable();
    let suggestion = closest(name, &names).map_or_else(String::new, |c| format!(" Did you mean '{c}'?"));
    Err(format!(
        "Unknown filter: '{name}'.{suggestion} Available filters are: {}",
        names.join(", ")
    ))
}

/// Where the filter named may be declared.
pub fn levels(name: &str) -> &'static [DeclarationLevel] {
    match name {
        // Its state belongs to one upstream
        "CircuitBreaker" => &[DeclarationLevel::Route],
        _ => extensions::filter(name).map_or(ALL_LEVELS, |f| f.levels),
    }
}

/// A filter, its settings validated. A clone shares the settings, so a root or group filter
/// copied into each route's chain is held once. Its `Debug` shows the name only: settings can be
/// secrets.
#[derive(Clone)]
pub struct Filter {
    pub name: String,
    /// The settings as written.
    pub args: std::sync::Arc<Node>,
    /// For RewritePath: whether its replacement sets the query.
    pub sets_query: bool,
    /// The wildcards of the host its template uses, which the match of every route it runs on must give.
    pub host_names: Vec<String>,
    /// The one line the management view shows for it, any secret masked.
    pub summary: String,
    /// The filter itself, when it is not one of r7's own.
    pub extension: Option<Instance>,
}

impl std::fmt::Debug for Filter {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Filter")
            .field("name", &self.name)
            .finish_non_exhaustive()
    }
}

/// A filter's settings.
trait FilterConfig: DeserializeOwned {
    fn validate(&self, v: &mut Validation);

    /// The name of the header or cookie it is about.
    fn target(&self) -> Option<&str> {
        None
    }

    /// For RewritePath: whether its replacement sets the query, once validated.
    fn sets_query(&self) -> bool {
        false
    }

    /// The names in the `{host.NAME}` of its template, once validated.
    fn host_names(&self) -> Vec<String> {
        Vec::new()
    }

    /// The filter's summary, once validated: its name unless the filter says more.
    fn summary(&self, name: &str) -> String {
        name.to_owned()
    }
}

/// The filter `name` with settings `args`, or `None` with its problems on `v`, the filter's own
/// result (`...filters[i].Name`).
pub fn create(name: &str, args: &Node, v: &mut Validation) -> Option<Filter> {
    if let Err(message) = known(name) {
        v.error(None, message);
        return None;
    }
    if let Some(extension) = extensions::filter(name) {
        let (instance, summary) = (extension.create)(args, v)?;
        return Some(Filter {
            name: name.to_owned(),
            args: std::sync::Arc::new(args.clone()),
            sets_query: false,
            host_names: Vec::new(),
            summary,
            extension: Some(instance),
        });
    }
    use configs::*;
    let checked = match name {
        "AddCorrelationId" => check::<AddCorrelationId>(name, args, v),
        "AddQueryParameter" | "SetQueryParameter" => check::<QueryValue>(name, args, v),
        "AddRequestHeader" | "AddResponseHeader" | "SetRequestHeader" | "SetResponseHeader" => {
            check::<HeaderValue>(name, args, v)
        }
        "BasicAuth" => check::<BasicAuth>(name, args, v),
        "CircuitBreaker" => check::<CircuitBreaker>(name, args, v),
        "ClientCredentials" => check::<ClientCredentials>(name, args, v),
        "Cors" => check::<Cors>(name, args, v),
        "InjectBasicAuth" => check::<InjectBasicAuth>(name, args, v),
        "JwtAuth" => check::<JwtAuth>(name, args, v),
        "RateLimiter" => check::<RateLimiter>(name, args, v),
        "RemoveQueryParameter" | "RemoveRequestCookie" | "RemoveRequestHeader" | "RemoveResponseHeader" => {
            check::<NameOnly>(name, args, v)
        }
        "RequestSizeLimit" => check::<RequestSizeLimit>(name, args, v),
        "RequireCookie" | "RequireQueryParameter" | "RequireRequestHeader" => check::<RequireNamed>(name, args, v),
        "RequireMatchCookie" => check::<RequireMatchCookie>(name, args, v),
        "RequireMatchQueryParameter" | "RequireMatchRequestHeader" => check::<RequireMatch>(name, args, v),
        "ReturnResponse" => check::<ReturnResponse>(name, args, v),
        "RewritePath" => check::<RewritePath>(name, args, v),
        "SetRequestCookie" => check::<CookieValue>(name, args, v),
        "SetResponseCookie" => check::<SetResponseCookie>(name, args, v),
        "SetStatus" => check::<SetStatus>(name, args, v),
        "SimpleMetrics" => check::<SimpleMetrics>(name, args, v),
        "StaticContent" => check::<StaticContent>(name, args, v),
        "StripPathPrefix" => check::<StripPathPrefix>(name, args, v),
        "TemplateRedirect" => check::<TemplateRedirect>(name, args, v),
        _ => None,
    }?;
    Some(Filter {
        name: name.to_owned(),
        args: std::sync::Arc::new(args.clone()),
        sets_query: checked.sets_query,
        host_names: checked.host_names,
        summary: checked.summary,
        extension: None,
    })
}

/// What `create` keeps of a filter's settings beside the settings.
struct Checked {
    sets_query: bool,
    host_names: Vec<String>,
    summary: String,
}

/// Binds and validates `C`, or `None` with its problems on `v`.
fn check<C: FilterConfig>(name: &str, args: &Node, v: &mut Validation) -> Option<Checked> {
    let config: C = match bind_value(args, v.path()) {
        Ok(config) => config,
        Err(problem) => {
            v.add(problem);
            return None;
        }
    };
    config.validate(v);
    crate::names::check(name, config.target(), v);
    (!v.has_errors()).then(|| Checked {
        sets_query: config.sets_query(),
        host_names: config.host_names(),
        summary: config.summary(name),
    })
}
