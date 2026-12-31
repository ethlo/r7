//! Building routes from `routes.yaml`: the checks across routes, the upstream each inherits, the
//! filters and conditions, and the journal policy.

use std::collections::{HashMap, HashSet};
use std::fmt;
use std::path::Path;
use std::sync::Arc;

use r7_config::bind::bind;
use r7_config::problem::{ConfigError, ConfigProblem};
use r7_config::server::Environment;
use r7_config::source::{Source, interpolate_document};
use r7_config::validation::Validation;
use r7_config::yaml::{Document, Node, parse};

use crate::filters::{self, DeclarationLevel, Filter};
use crate::hosts::{self, HostName};
use crate::predicates::{self, Condition, Scope, UnroutedReason};
use crate::routes::{
    ConditionDefinition, FilterDefinition, GroupDefinition, JournalDefinition, JournalDirectionDefinition,
    JournalLevel, JournalRuleDefinition, RouteDefinition, RouteEntry, RoutesDefinition, UpstreamConfig, check_tree,
};

/// Where a route's upstream as a whole is configured.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Level {
    Root,
    Group,
    Route,
}

impl Level {
    pub fn label(self) -> &'static str {
        match self {
            Level::Root => "root",
            Level::Group => "group",
            Level::Route => "route",
        }
    }
}

/// A journal rule, built where it is declared. Its `Debug` leaves out its condition, whose
/// values can be secrets.
#[derive(Clone)]
pub struct JournalRule {
    /// Its id, or its path when it has none: what the journal records when it fires.
    pub label: String,
    pub path: String,
    pub stage: &'static str,
    pub condition: Condition,
    pub request: Option<JournalLevel>,
    pub response: Option<JournalLevel>,
    pub request_truncate_at: Option<u64>,
    pub response_truncate_at: Option<u64>,
}

/// A route's journal levels and rules: each base key from the innermost level naming it, the
/// rules of every level, the route's first.
#[derive(Debug, Clone)]
pub struct JournalPolicy {
    pub request: JournalLevel,
    pub response: JournalLevel,
    pub request_truncate_at: Option<u64>,
    pub response_truncate_at: Option<u64>,
    /// Shared with every route that inherits them.
    pub on_request: Vec<Arc<JournalRule>>,
    pub on_response: Vec<Arc<JournalRule>>,
}

/// A route, built. Its `Debug` names its parts but leaves out every value a setting could
/// hold a secret in: filter settings, match values, the route as written.
#[derive(Clone)]
pub struct BuiltRoute {
    pub id: String,
    pub group: Option<String>,
    /// The root's filters, then the group's, then the route's own.
    pub filters: Vec<Filter>,
    pub root_filters: usize,
    pub group_filters: usize,
    /// The group's match, shared by every route in it: a route is chosen when this and its own
    /// match both do. `None` outside a group.
    pub group_match: Option<Arc<Condition>>,
    /// The route's own match.
    pub own_match: Arc<Condition>,
    pub journal: JournalPolicy,
    /// The effective upstream: the keys it inherits merged in. `None` for a route with no targets.
    pub upstream: Option<UpstreamConfig>,
    pub upstream_level: Level,
    /// The route as written.
    pub declared: RouteDefinition,
}

/// Every route of a file, built, and the policy for requests refused before routing.
#[derive(Debug, Clone)]
pub struct Snapshot {
    pub version: Option<String>,
    pub source_digest: Option<String>,
    pub routes: Vec<BuiltRoute>,
    pub unrouted: Option<JournalPolicy>,
}

impl fmt::Debug for JournalRule {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("JournalRule")
            .field("label", &self.label)
            .field("path", &self.path)
            .field("stage", &self.stage)
            .field("request", &self.request)
            .field("response", &self.response)
            .finish_non_exhaustive()
    }
}

impl BuiltRoute {
    /// The entries of each `Host` that all of its requests have passed, the group's first.
    pub fn required_hosts(&self) -> Vec<Vec<HostName>> {
        let mut hosts = self.group_match.as_ref().map_or_else(Vec::new, |g| g.required_hosts());
        hosts.extend(self.own_match.required_hosts());
        hosts
    }
}

impl fmt::Debug for BuiltRoute {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("BuiltRoute")
            .field("id", &self.id)
            .field("group", &self.group)
            .field("filters", &self.filters)
            .field("journal", &self.journal)
            .field("upstream_level", &self.upstream_level)
            .finish_non_exhaustive()
    }
}

/// Reads `routes.yaml` (its `text`, from `file`) to its definitions and the document they
/// were read from.
pub fn load(file: &Path, text: &str, env: Environment) -> Result<(RoutesDefinition, Document), ConfigError> {
    let mut document = parse(text).map_err(|p| ConfigError::new(vec![p]).in_file(file, |_| None))?;
    interpolate_document(&mut document, env).map_err(|e| {
        let source = Source::new(&document);
        e.in_file(file, |path| source.position(path))
    })?;
    let definition = {
        let source = Source::new(&document);
        let in_file = |e: ConfigError| e.in_file(file, |path| source.position(path));
        match &document.root {
            None | Some(Node::Null) => RoutesDefinition::default(),
            Some(root) => {
                let mut problems = Vec::new();
                check_tree(root, &mut Validation::new(&mut problems));
                if !problems.is_empty() {
                    return Err(in_file(ConfigError::new(problems)));
                }
                bind(root).map_err(in_file)?
            }
        }
    };
    Ok((definition, document))
}

/// Reads, validates and builds `routes.yaml`: the snapshot, or every problem at its line.
pub fn build_from(file: &Path, text: &str, env: Environment) -> Result<Snapshot, ConfigError> {
    let (definition, document) = load(file, text, env)?;
    let source = Source::new(&document);
    let in_file = |e: ConfigError| e.in_file(file, |path| source.position(path));
    // What was read is validated before `build` looks for routes, so an empty `routes` with a
    // bad root setting reports the setting
    let mut problems = Vec::new();
    definition.validate(&mut Validation::new(&mut problems));
    fail(problems).map_err(in_file)?;
    build(&definition, Some(sha256_hex(text.as_bytes()))).map_err(in_file)
}

/// The lowercase hex SHA-256 of the file's bytes as read, before `${...}` is filled in: it
/// identifies the loaded configuration.
fn sha256_hex(bytes: &[u8]) -> String {
    use sha2::Digest;
    sha2::Sha256::digest(bytes).iter().map(|b| format!("{b:02x}")).collect()
}

fn fail(problems: Vec<ConfigProblem>) -> Result<(), ConfigError> {
    if problems.is_empty() {
        Ok(())
    } else {
        Err(ConfigError::new(problems))
    }
}

/// A route where it is written, with its effective upstream.
struct Placed<'d> {
    route: &'d RouteDefinition,
    upstream: Option<UpstreamConfig>,
    group: Option<&'d GroupDefinition>,
    path: String,
    upstream_level: Level,
}

impl Placed<'_> {
    fn id(&self) -> &str {
        self.route.id.as_deref().unwrap_or_default()
    }

    fn fallback(&self) -> Option<&str> {
        self.upstream
            .as_ref()
            .and_then(|u| u.fallback.as_ref())
            .and_then(|f| f.route_id.as_deref())
            .filter(|id| !r7_config::validation::is_blank(id))
    }
}

/// Validates and builds `config`, unpublished.
pub fn build(config: &RoutesDefinition, source_digest: Option<String>) -> Result<Snapshot, ConfigError> {
    if config.routes().is_empty() {
        return Err(ConfigError::message("No routes defined"));
    }
    let mut problems = Vec::new();
    config.validate(&mut Validation::new(&mut problems));
    fail(std::mem::take(&mut problems))?;
    validate_unique_ids(config.routes())?;
    let mut v = Validation::new(&mut problems);
    validate_unique_rule_ids(config, &mut v);
    check_declaration_levels(config, &mut v);
    let placed = place(config, &mut v);
    drop(v);
    fail(std::mem::take(&mut problems))?;
    validate_cross_route_references(&placed)?;

    let mut v = Validation::new(&mut problems);
    let mut root_filters = Vec::new();
    for (i, filter) in config.filters().iter().enumerate() {
        instantiate_filter(&mut v, &mut root_filters, filter, i);
    }
    let root_journal = compile_journal(config.journal.as_ref(), "journal", &mut v);
    let mut reported = HashSet::new();
    let mut routes = Vec::new();
    let mut index = 0;
    for entry in config.routes() {
        match entry {
            RouteEntry::Route(_) => {
                let built = build_route(
                    &placed[index],
                    &root_filters,
                    &[],
                    None,
                    root_journal.as_ref(),
                    None,
                    &mut reported,
                    &mut v,
                );
                index += 1;
                routes.push(built);
            }
            RouteEntry::Group(group) => {
                let group_id = group.group.as_deref().unwrap_or_default();
                let mut group_filters = Vec::new();
                {
                    let mut list_v = v.nested("routes");
                    let mut gv = list_v.nested(group_id);
                    for (i, filter) in group.filters().iter().enumerate() {
                        instantiate_filter(&mut gv, &mut group_filters, filter, i);
                    }
                }
                let group_journal =
                    compile_journal(group.journal.as_ref(), &format!("routes.{group_id}.journal"), &mut v);
                let group_match = Arc::new(match &group.r#match {
                    None => Condition::Constant(true),
                    Some(m) => {
                        let mut list_v = v.nested("routes");
                        build_match(m, &mut list_v.nested(group_id))
                    }
                });
                for _ in group.routes() {
                    let built = build_route(
                        &placed[index],
                        &root_filters,
                        &group_filters,
                        Some(&group_match),
                        root_journal.as_ref(),
                        group_journal.as_ref(),
                        &mut reported,
                        &mut v,
                    );
                    index += 1;
                    routes.push(built);
                }
            }
        }
    }
    let unrouted = config
        .unrouted
        .as_ref()
        .and_then(|u| u.journal.as_ref())
        .map(|journal| unrouted_policy(journal, &mut v));
    // Only once all else is right: a `Host` that was refused gives no names
    if !v.has_errors() {
        for (route, placed) in routes.iter().zip(&placed) {
            check_host_names(route, &mut v.nested(&placed.path));
        }
    }
    drop(v);
    fail(problems)?;
    Ok(Snapshot {
        version: config.version.clone(),
        source_digest,
        routes,
        unrouted,
    })
}

/// Group and route ids are one namespace.
fn validate_unique_ids(entries: &[RouteEntry]) -> Result<(), ConfigError> {
    let mut seen = HashSet::new();
    let mut problems = Vec::new();
    let mut v = Validation::new(&mut problems);
    let mut check = |id: Option<&str>, path: String, v: &mut Validation| {
        let id = id.unwrap_or("null");
        if !seen.insert(id.to_owned()) {
            v.field_error(
                &path,
                format!("'{id}' is not unique: group and route ids share one namespace"),
            );
        }
    };
    for (i, entry) in entries.iter().enumerate() {
        match entry {
            RouteEntry::Group(group) => {
                check(group.group.as_deref(), format!("routes[{i}].group"), &mut v);
                for (j, route) in group.routes().iter().enumerate() {
                    check(route.id.as_deref(), format!("routes[{i}].routes[{j}].id"), &mut v);
                }
            }
            RouteEntry::Route(route) => check(route.id.as_deref(), format!("routes[{i}].id"), &mut v),
        }
    }
    drop(v);
    fail(problems)
}

/// A rule's id is journaled in place of its path, so it must name one rule in the file.
fn validate_unique_rule_ids(config: &RoutesDefinition, v: &mut Validation) {
    let mut seen: HashMap<String, String> = HashMap::new();
    collect_rule_ids(config.journal.as_ref(), "journal", &mut seen, v);
    if let Some(unrouted) = &config.unrouted {
        collect_rule_ids(unrouted.journal.as_ref(), "unrouted.journal", &mut seen, v);
    }
    for entry in config.routes() {
        match entry {
            RouteEntry::Route(route) => {
                let path = format!("routes.{}.journal", route.id.as_deref().unwrap_or("null"));
                collect_rule_ids(route.journal.as_ref(), &path, &mut seen, v);
            }
            RouteEntry::Group(group) => {
                let group_id = group.group.as_deref().unwrap_or("null");
                collect_rule_ids(
                    group.journal.as_ref(),
                    &format!("routes.{group_id}.journal"),
                    &mut seen,
                    v,
                );
                for route in group.routes() {
                    let path = format!(
                        "routes.{group_id}.routes.{}.journal",
                        route.id.as_deref().unwrap_or("null")
                    );
                    collect_rule_ids(route.journal.as_ref(), &path, &mut seen, v);
                }
            }
        }
    }
}

fn collect_rule_ids(
    journal: Option<&JournalDefinition>,
    path: &str,
    seen: &mut HashMap<String, String>,
    v: &mut Validation,
) {
    let Some(journal) = journal else { return };
    for (list, rules) in [
        ("on_request", journal.on_request()),
        ("on_response", journal.on_response()),
    ] {
        for (i, rule) in rules.iter().enumerate() {
            let Some(id) = rule.as_ref().and_then(|r| r.id.as_deref()) else {
                continue;
            };
            let rule_path = format!("{path}.{list}[{i}]");
            match seen.get(id) {
                Some(previous) => {
                    let message = format!("'{id}' is already the id of {previous}");
                    v.nested(&rule_path).field_error("id", message);
                }
                None => {
                    seen.insert(id.to_owned(), rule_path);
                }
            }
        }
    }
}

/// A filter whose state belongs to one upstream may be declared only where its factory allows.
fn check_declaration_levels(config: &RoutesDefinition, v: &mut Validation) {
    check_declaration_level(config.filters(), DeclarationLevel::Root, v);
    for entry in config.routes() {
        match entry {
            RouteEntry::Group(group) => {
                let mut list_v = v.nested("routes");
                let mut gv = list_v.nested(group.group.as_deref().unwrap_or("null"));
                check_declaration_level(group.filters(), DeclarationLevel::Group, &mut gv);
                for route in group.routes() {
                    let mut routes_v = gv.nested("routes");
                    let mut rv = routes_v.nested(route.id.as_deref().unwrap_or("null"));
                    check_declaration_level(route.filters(), DeclarationLevel::Route, &mut rv);
                }
            }
            RouteEntry::Route(route) => {
                let mut list_v = v.nested("routes");
                let mut rv = list_v.nested(route.id.as_deref().unwrap_or("null"));
                check_declaration_level(route.filters(), DeclarationLevel::Route, &mut rv);
            }
        }
    }
}

fn check_declaration_level(filters: &[FilterDefinition], level: DeclarationLevel, v: &mut Validation) {
    for (i, filter) in filters.iter().enumerate() {
        if let Err(message) = filters::known(&filter.name) {
            v.nested(&format!("filters[{i}]")).field_error(&filter.name, message);
            continue;
        }
        let levels = filters::levels(&filter.name);
        if !levels.contains(&level) {
            let allowed: Vec<&str> = levels.iter().map(|l| l.label()).collect();
            v.field_error(
                &format!("filters[{i}]"),
                format!(
                    "{} can be declared on {} only, not on {}.",
                    filter.name,
                    allowed.join(" or "),
                    level.label()
                ),
            );
        }
    }
}

/// Every route in the order written, each with its upstream keys merged over its group's and
/// the root's.
fn place<'d>(config: &'d RoutesDefinition, v: &mut Validation) -> Vec<Placed<'d>> {
    let mut placed = Vec::new();
    for entry in config.routes() {
        match entry {
            RouteEntry::Route(route) => {
                let path = format!("routes.{}", route.id.as_deref().unwrap_or("null"));
                placed.push(place_route(route, None, config.upstream.as_ref(), path, v));
            }
            RouteEntry::Group(group) => {
                let group_upstream = match &group.upstream {
                    Some(upstream) => Some(upstream.inherit(config.upstream.as_ref())),
                    None => config.upstream.clone(),
                };
                let group_id = group.group.as_deref().unwrap_or("null");
                for route in group.routes() {
                    let path = format!("routes.{group_id}.routes.{}", route.id.as_deref().unwrap_or("null"));
                    placed.push(place_route(route, Some(group), group_upstream.as_ref(), path, v));
                }
            }
        }
    }
    placed
}

fn place_route<'d>(
    route: &'d RouteDefinition,
    group: Option<&'d GroupDefinition>,
    outer: Option<&UpstreamConfig>,
    path: String,
    v: &mut Validation,
) -> Placed<'d> {
    let merged = match &route.upstream {
        Some(upstream) => Some(upstream.inherit(outer)),
        None => outer.cloned(),
    };
    let named_on_route = route.upstream.as_ref().is_some_and(UpstreamConfig::names_any_key);
    let named_on_group = group
        .and_then(|g| g.upstream.as_ref())
        .is_some_and(UpstreamConfig::names_any_key);
    let mut effective = merged;
    if effective.as_ref().is_some_and(|u| u.targets.is_none()) {
        if named_on_route || named_on_group {
            let place = match group {
                Some(group) => format!(
                    "here, on group '{}' or at the root",
                    group.group.as_deref().unwrap_or("null")
                ),
                None => "here or at the root".to_owned(),
            };
            v.field_error(
                &format!("{path}.upstream.targets"),
                format!("Upstream configuration must contain at least one target configuration: name targets {place}"),
            );
        }
        effective = None;
    }
    let upstream_level = if named_on_route {
        Level::Route
    } else if named_on_group {
        Level::Group
    } else if effective.is_some() {
        Level::Root
    } else {
        Level::Route
    };
    Placed {
        route,
        upstream: effective,
        group,
        path,
        upstream_level,
    }
}

fn validate_cross_route_references(placed: &[Placed]) -> Result<(), ConfigError> {
    let route_ids: HashSet<&str> = placed.iter().map(Placed::id).collect();
    let group_ids: HashSet<&str> = placed
        .iter()
        .filter_map(|p| p.group.and_then(|g| g.group.as_deref()))
        .collect();
    for p in placed {
        let Some(fallback) = p.fallback() else { continue };
        let own = p.route.upstream.as_ref().is_some_and(|u| u.fallback.is_some());
        if fallback == p.id() {
            if own {
                return Err(ConfigError::at(
                    format!("{}.upstream.fallback.route_id", p.path),
                    "names the route itself",
                ));
            }
            let from = match p.group {
                Some(group) if group.upstream.as_ref().is_some_and(|u| u.fallback.is_some()) => {
                    format!("group '{}'", group.group.as_deref().unwrap_or("null"))
                }
                _ => "the root".to_owned(),
            };
            return Err(ConfigError::at(
                p.path.clone(),
                format!(
                    "inherits fallback.route_id '{fallback}' from {from}, which names the route itself. Declare the fallback route outside the group, or the fallback on the routes that use it."
                ),
            ));
        }
        let at = if own {
            format!("{}.upstream.fallback.route_id", p.path)
        } else {
            p.path.clone()
        };
        if group_ids.contains(fallback) {
            return Err(ConfigError::at(
                at,
                format!("'{fallback}' is a group; a fallback names a route"),
            ));
        }
        if !route_ids.contains(fallback) {
            return Err(ConfigError::at(at, format!("there is no route '{fallback}'")));
        }
    }
    validate_acyclic_fallbacks(placed)
}

/// A fallback route runs its own fallback too, so a cycle would recurse forever once every
/// upstream in it is down.
fn validate_acyclic_fallbacks(placed: &[Placed]) -> Result<(), ConfigError> {
    let mut fallback_of: HashMap<&str, &str> = HashMap::new();
    let mut by_id: HashMap<&str, &Placed> = HashMap::new();
    for p in placed {
        if let Some(target) = p.fallback() {
            fallback_of.insert(p.id(), target);
            by_id.insert(p.id(), p);
        }
    }
    // Each route is walked once: a walk that reaches a route an earlier walk passed through can
    // find no cycle that walk did not already report
    let mut walked: HashSet<&str> = HashSet::new();
    let mut problems = Vec::new();
    let mut v = Validation::new(&mut problems);
    for p in placed {
        let start = p.id();
        if !fallback_of.contains_key(start) || walked.contains(start) {
            continue;
        }
        let mut chain: Vec<&str> = Vec::new();
        let mut position: HashMap<&str, usize> = HashMap::new();
        let mut current = Some(start);
        let mut repeat = None;
        while let Some(id) = current {
            if walked.contains(id) {
                break;
            }
            if let Some(&from) = position.get(id) {
                repeat = Some(from);
                break;
            }
            position.insert(id, chain.len());
            chain.push(id);
            current = fallback_of.get(id).copied();
        }
        if let Some(from) = repeat {
            let mut cycle: Vec<&str> = chain[from..].to_vec();
            cycle.push(chain[from]);
            let first = by_id[cycle[0]];
            v.field_error(
                &format!("{}.upstream.fallback.route_id", first.path),
                format!("fallback routes form a cycle: {}", cycle.join(" -> ")),
            );
        }
        walked.extend(chain);
    }
    drop(v);
    fail(problems)
}

/// Reports what is wrong with a filter under `filters[index].Name` of its owner, and leaves out
/// a filter with a problem.
fn instantiate_filter(owner: &mut Validation, filters: &mut Vec<Filter>, definition: &FilterDefinition, index: usize) {
    let path = match owner.path() {
        Some(path) => format!("{path}.filters[{index}].{}", definition.name),
        None => format!("filters[{index}].{}", definition.name),
    };
    let mut problems = Vec::new();
    let created = filters::create(
        &definition.name,
        &definition.args,
        &mut Validation::at(&mut problems, path),
    );
    if problems.is_empty()
        && let Some(filter) = created
    {
        filters.push(filter);
    }
    for problem in problems {
        owner.add(problem);
    }
}

/// A journal block as declared at one level, its rules built.
struct CompiledJournal<'d> {
    definition: &'d JournalDefinition,
    path: String,
    on_request: Vec<Arc<JournalRule>>,
    on_response: Vec<Arc<JournalRule>>,
}

fn compile_journal<'d>(
    definition: Option<&'d JournalDefinition>,
    path: &str,
    v: &mut Validation,
) -> Option<CompiledJournal<'d>> {
    let definition = definition?;
    Some(CompiledJournal {
        definition,
        path: path.to_owned(),
        on_request: compile_rules(
            definition.on_request(),
            &format!("{path}.on_request"),
            Scope::OnRequest,
            v,
        ),
        on_response: compile_rules(
            definition.on_response(),
            &format!("{path}.on_response"),
            Scope::OnResponse,
            v,
        ),
    })
}

fn compile_rules(
    rules: &[Option<JournalRuleDefinition>],
    list_path: &str,
    scope: Scope,
    v: &mut Validation,
) -> Vec<Arc<JournalRule>> {
    let mut compiled = Vec::new();
    for (i, rule) in rules.iter().enumerate() {
        let Some(rule) = rule else { continue };
        let path = format!("{list_path}[{i}]");
        let empty = ConditionDefinition::default();
        let definition = rule.r#match.as_ref().unwrap_or(&empty);
        let condition = predicates::build(definition, scope, &mut v.nested(&path));
        let condition = if scope == Scope::Unrouted && condition.reads_request() {
            Condition::And(vec![
                Condition::UnroutedReason(vec![UnroutedReason::NoRoute]),
                condition,
            ])
        } else {
            condition
        };
        compiled.push(Arc::new(JournalRule {
            label: rule.id.clone().unwrap_or_else(|| path.clone()),
            path,
            stage: if scope == Scope::OnResponse {
                "on_response"
            } else {
                "on_request"
            },
            condition,
            request: rule.request.and_then(|d| d.level),
            response: rule.response.and_then(|d| d.level),
            request_truncate_at: truncate_at(rule.request.as_ref()),
            response_truncate_at: truncate_at(rule.response.as_ref()),
        }));
    }
    compiled
}

fn truncate_at(direction: Option<&JournalDirectionDefinition>) -> Option<u64> {
    direction.and_then(|d| d.truncate_body_at).map(|s| s.0)
}

/// Each base key from the innermost level naming it; the rules of every level, the route's
/// checked first. Refuses an `on_response` rule that changes the request level while the
/// request can be FULL, once per rule however many routes share it.
fn policy(levels: [Option<&CompiledJournal>; 3], reported: &mut HashSet<String>, v: &mut Validation) -> JournalPolicy {
    let mut request = None;
    let mut request_from = String::new();
    let mut response = None;
    let mut request_truncate_at = None;
    let mut response_truncate_at = None;
    let mut on_request = Vec::new();
    let mut on_response = Vec::new();
    for level in levels.into_iter().flatten() {
        let definition = level.definition;
        if request.is_none()
            && let Some(l) = definition.request.and_then(|d| d.level)
        {
            request = Some(l);
            request_from = format!("{}.request", level.path);
        }
        if response.is_none() {
            response = definition.response.and_then(|d| d.level);
        }
        if request_truncate_at.is_none() {
            request_truncate_at = truncate_at(definition.request.as_ref());
        }
        if response_truncate_at.is_none() {
            response_truncate_at = truncate_at(definition.response.as_ref());
        }
        on_request.extend(level.on_request.iter().cloned());
        on_response.extend(level.on_response.iter().cloned());
    }
    let mut full_from = (request == Some(JournalLevel::Full)).then(|| format!("the base level {request_from} is FULL"));
    for rule in &on_request {
        if full_from.is_none() && rule.request == Some(JournalLevel::Full) {
            full_from = Some(format!("{} can make it FULL", rule.path));
        }
    }
    if let Some(full_from) = full_from {
        for rule in &on_response {
            if rule.request.is_some_and(|l| l != JournalLevel::Full) && reported.insert(rule.path.clone()) {
                v.nested(&rule.path).field_error(
                    "request",
                    format!("cannot change the request level: {full_from}, and a request body that was journaled cannot be un-written."),
                );
            }
        }
    }
    JournalPolicy {
        request: request.unwrap_or(JournalLevel::None),
        response: response.unwrap_or(JournalLevel::None),
        request_truncate_at,
        response_truncate_at,
        on_request,
        on_response,
    }
}

fn unrouted_policy(journal: &JournalDefinition, v: &mut Validation) -> JournalPolicy {
    let level = |d: Option<JournalDirectionDefinition>| d.and_then(|d| d.level).unwrap_or(JournalLevel::None);
    JournalPolicy {
        request: level(journal.request),
        response: level(journal.response),
        request_truncate_at: None,
        response_truncate_at: None,
        on_request: compile_rules(journal.on_request(), "unrouted.journal.on_request", Scope::Unrouted, v),
        on_response: Vec::new(),
    }
}

fn build_match(definition: &ConditionDefinition, v: &mut Validation) -> Condition {
    if definition.is_fallback_only() {
        return Condition::Constant(false);
    }
    definition.validate_tree(v);
    predicates::build(definition, Scope::RouteMatch, v)
}

#[allow(clippy::too_many_arguments)]
fn build_route(
    placed: &Placed,
    root_filters: &[Filter],
    group_filters: &[Filter],
    group_match: Option<&Arc<Condition>>,
    root_journal: Option<&CompiledJournal>,
    group_journal: Option<&CompiledJournal>,
    reported: &mut HashSet<String>,
    v: &mut Validation,
) -> BuiltRoute {
    let route = placed.route;
    let mut filters: Vec<Filter> = root_filters.to_vec();
    filters.extend(group_filters.iter().cloned());
    {
        let mut route_v = v.nested(&placed.path);
        for (i, filter) in route.filters().iter().enumerate() {
            instantiate_filter(&mut route_v, &mut filters, filter, i);
        }
        check_query_rewrites(&filters, &mut route_v);
        check_rewrites_before_static_content(&filters, &mut route_v);
    }
    // Not told next to other problems: the filter that answers can be the one that has them
    if placed.upstream.is_none() && !v.has_errors() && !filters.iter().any(can_answer) {
        v.field_error(
            &placed.path,
            "has no upstream and no filter that answers, so every request would get 500: name upstream.targets, or add ReturnResponse, StaticContent or TemplateRedirect",
        );
    }
    let route_journal = compile_journal(route.journal.as_ref(), &format!("{}.journal", placed.path), v);
    let journal = policy([route_journal.as_ref(), group_journal, root_journal], reported, v);
    let own_match = Arc::new(match &route.r#match {
        Some(m) if !m.is_fallback_only() => build_match(m, &mut v.nested(&placed.path)),
        _ => Condition::Constant(false),
    });
    BuiltRoute {
        id: placed.id().to_owned(),
        group: placed.group.and_then(|g| g.group.clone()),
        filters,
        root_filters: root_filters.len(),
        group_filters: group_filters.len(),
        group_match: group_match.cloned(),
        own_match,
        journal,
        upstream: placed.upstream.clone(),
        upstream_level: placed.upstream_level,
        declared: route.clone(),
    }
}

/// Every RewritePath tests the path the client sent: one that sets the query must be the only
/// one the route runs.
fn check_query_rewrites(filters: &[Filter], v: &mut Validation) {
    let rewrites: Vec<&Filter> = filters.iter().filter(|f| f.name == "RewritePath").collect();
    if rewrites.len() > 1 && rewrites.iter().any(|f| f.sets_query) {
        v.field_error(
            "filters",
            "A RewritePath that sets the query (a ? in its replacement) must be the only RewritePath on the route, counting the root's and the group's: give each rewrite a route of its own.",
        );
    }
}

/// Every `{host.NAME}` a route's filters use is a label that the match of each of its requests
/// gives, so that no request is refused for a name that is not there. A filter of the root or the
/// group runs on every route under it, and has to hold on each.
fn check_host_names(route: &BuiltRoute, v: &mut Validation) {
    let hosts = route.required_hosts();
    let mut named: HashSet<&str> = HashSet::new();
    for list in &hosts {
        let names: HashSet<&str> = list.iter().flat_map(HostName::names).collect();
        let mut twice: Vec<&&str> = names.iter().filter(|name| named.contains(*name)).collect();
        twice.sort_unstable();
        for name in twice {
            v.field_error(
                "match",
                format!("two Host conditions name a wildcard {{{name}}}, counting the group's: give one of them another name"),
            );
        }
        named.extend(names);
    }
    let own = route.root_filters + route.group_filters;
    for (i, filter) in route.filters.iter().enumerate() {
        for name in &filter.host_names {
            if hosts.iter().any(|list| hosts::always_names(list, name)) {
                continue;
            }
            let field = match i.checked_sub(own) {
                Some(index) => format!("filters[{index}].{}", filter.name),
                None => "filters".to_owned(),
            };
            let whose = if i < route.root_filters {
                " of the root"
            } else if i < own {
                " of the group"
            } else {
                ""
            };
            v.field_error(
                &field,
                format!(
                    "{}{whose} uses {{host.{name}}}, which this route's requests may not have: its match, or its group's, needs a Host with {{{name}}} in every entry of hosts, and not under or / not",
                    filter.name
                ),
            );
        }
    }
}

/// Whether the filter can answer a request that it lets in. `Cors` answers preflights, which can
/// have a route of their own.
fn can_answer(filter: &Filter) -> bool {
    filter.extension.is_some()
        || ["ReturnResponse", "StaticContent", "TemplateRedirect", "Cors"].contains(&filter.name.as_str())
}

/// StaticContent answers every request that reaches it, so what follows it never sees one.
fn check_rewrites_before_static_content(filters: &[Filter], v: &mut Validation) {
    let after = filters.iter().skip_while(|f| f.name != "StaticContent").skip(1);
    for filter in after.filter(|f| ["RewritePath", "StripPathPrefix"].contains(&f.name.as_str())) {
        v.field_error(
            "filters",
            format!(
                "{} never runs after StaticContent, which answers with the path as it is then: put it before, counting the root's and the group's filters",
                filter.name
            ),
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_snapshot_never_shows_a_secret_in_debug_output() {
        let text = r#"
filters:
  - InjectBasicAuth: {username: svc, password: root-s3cret}
journal:
  on_request:
    - match:
        - MatchRequestHeader: {name: X-Key, regexp: rule-s3cret}
      request: {level: FULL}
routes:
  - id: api
    match:
      - PathPrefix: {prefix: /api}
      - MatchRequestHeader: {name: X-Key, regexp: match-s3cret}
    upstream:
      targets:
        - url: http://127.0.0.1:9
    filters:
      - SetRequestHeader: {name: Authorization, value: Bearer header-s3cret}
"#;
        let env = |_: &str| None;
        let snapshot = build_from(Path::new("routes.yaml"), text, &env).unwrap();
        let shown = format!("{snapshot:?} {snapshot:#?}");
        assert!(shown.contains("api") && shown.contains("SetRequestHeader"), "{shown}");
        assert!(!shown.contains("s3cret"), "{shown}");
    }

    #[test]
    fn the_source_digest_is_of_the_bytes_as_read() {
        assert_eq!(
            sha256_hex(b"abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
    }
}
