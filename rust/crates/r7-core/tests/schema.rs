//! `docs/schemas/latest.yaml` against the Rust model: the same filters and predicates, the same
//! options at every mapping, and `compat/config/gateway/schema` holding exactly the cases the
//! schema calls for (each case's outcome is compared with Java's in `routes_corpus`).
//!
//! Java generates the schema until the cutover; then it becomes a source file, and this test is
//! what keeps it and the Rust model in step.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use r7_config::yaml::{self, Node};
use r7_core::{build, filters, predicates};
use serde_json::{Value, json};

const UNKNOWN: &str = "no_such_property";
/// Options r7 reads but refuses where the schema leaves them out, by the end of their path: the
/// unrouted journal and its rules share the routes' journal settings and refuse on_response and
/// truncate_body_at with a reason, as an on_response rule refuses a request body cap.
const READ_TO_BE_REFUSED: [(&str, &str); 6] = [
    ("unrouted.journal", "on_response"),
    ("unrouted.journal.request", "truncate_body_at"),
    ("unrouted.journal.response", "truncate_body_at"),
    ("unrouted.journal.on_request.request", "truncate_body_at"),
    ("unrouted.journal.on_request.response", "truncate_body_at"),
    ("journal.on_response.request", "truncate_body_at"),
];
/// A response predicate's `leg`, which the schema lists and r7 reads before binding the rest, so
/// the unknown-option message leaves it out: in Java too, tracked on #350.
const READ_BEFORE_BINDING: &str = "leg";
/// The predicates only a journal rule's `match` under `on_response` takes.
const RESPONSE_ONLY: [&str; 4] = ["Status", "ResponseHeader", "HasResponseHeader", "MatchResponseHeader"];
/// The definitions whose members are filters or predicates: the schema cases cover those.
const COMPONENTS: [&str; 7] = [
    "filter",
    "rootFilter",
    "groupFilter",
    "routeFilter",
    "predicate",
    "responsePredicate",
    "unroutedPredicate",
];

fn repository() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../..")
}

fn schema() -> Node {
    let text = std::fs::read_to_string(repository().join("docs/schemas/latest.yaml")).unwrap();
    yaml::parse(&text).unwrap().root.unwrap()
}

fn map(entries: Vec<(&str, Node)>) -> Node {
    Node::Map(entries.into_iter().map(|(k, v)| (k.to_owned(), v)).collect())
}

fn text(s: &str) -> Node {
    Node::Str(s.to_owned())
}

fn str_at<'n>(node: &'n Node, key: &str) -> Option<&'n str> {
    match node.get(key) {
        Some(Node::Str(s)) => Some(s),
        _ => None,
    }
}

fn items(node: Option<&Node>) -> &[Node] {
    match node {
        Some(Node::Seq(items)) => items,
        _ => &[],
    }
}

/// Java's `DocSnippets.PLACEHOLDER_ROUTE`.
fn placeholder_route() -> Node {
    map(vec![
        ("id", text("docs-example")),
        (
            "match",
            Node::Seq(vec![map(vec![("PathPrefix", map(vec![("prefix", text("/"))]))])]),
        ),
        (
            "upstream",
            map(vec![(
                "targets",
                Node::Seq(vec![map(vec![("url", text("http://127.0.0.1:9"))])]),
            )]),
        ),
    ])
}

fn routes_file(route: Node) -> Node {
    map(vec![("routes", Node::Seq(vec![route]))])
}

/// The members of a definition that is an `anyOf` of objects, each with one property per name.
fn components(definition: &Node) -> BTreeMap<String, Node> {
    let mut result = BTreeMap::new();
    for alternative in items(definition.get("anyOf")) {
        if let Some(Node::Map(entries)) = alternative.get("properties") {
            for (name, schema) in entries {
                result.insert(name.clone(), schema.clone());
            }
        }
    }
    result
}

/// Java's `wrongShape`: a mapping where the property takes a list, else a list.
fn wrong_shape(property: &Node) -> Node {
    let takes_list = str_at(property, "type") == Some("array")
        || items(property.get("anyOf"))
            .iter()
            .any(|a| str_at(a, "type") == Some("array"));
    if takes_list {
        map(vec![("unexpected", text("mapping"))])
    } else {
        Node::Seq(vec![text("unexpected"), text("list")])
    }
}

/// Java's `mutations`.
fn mutations(name: &str, schema: &Node) -> Vec<(String, Node)> {
    let component = |config: Node| map(vec![(name, config)]);
    if str_at(schema, "type") == Some("array") {
        return vec![
            (format!("{name}-empty-list"), component(Node::Seq(Vec::new()))),
            (format!("{name}-mapping"), component(Node::Map(Vec::new()))),
        ];
    }
    let mut result = vec![
        (format!("{name}-empty"), component(Node::Map(Vec::new()))),
        (
            format!("{name}-unknown-property"),
            component(map(vec![(UNKNOWN, text("x"))])),
        ),
    ];
    if let Some(Node::Map(properties)) = schema.get("properties") {
        for (property, property_schema) in properties {
            result.push((
                format!("{name}-{}-wrong-shape", property.replace('_', "-")),
                component(map(vec![(property, wrong_shape(property_schema))])),
            ));
        }
    }
    result
}

fn with_match(mut route: Node, predicate: Node) -> Node {
    if let Node::Map(entries) = &mut route
        && let Some((_, Node::Seq(predicates))) = entries.iter_mut().find(|(k, _)| k == "match")
    {
        predicates.push(predicate);
    }
    route
}

fn with(mut node: Node, key: &str, value: Node) -> Node {
    if let Node::Map(entries) = &mut node {
        entries.push((key.to_owned(), value));
    }
    node
}

/// Java's `GatewayConfigCompatTest.schemaCases`: each case's routes.yaml, as a tree.
fn schema_cases(schema: &Node) -> BTreeMap<String, Node> {
    let defs = schema.get("$defs").unwrap();
    let mut cases = BTreeMap::new();
    for (name, component) in components(defs.get("filter").unwrap()) {
        for (case, mutation) in mutations(&name, &component) {
            let route = with(placeholder_route(), "filters", Node::Seq(vec![mutation]));
            cases.insert(format!("filter-{case}"), routes_file(route));
        }
    }
    let request_predicates = components(defs.get("responsePredicate").unwrap());
    for (name, component) in &request_predicates {
        for (case, mutation) in mutations(name, component) {
            let route = if RESPONSE_ONLY.contains(&name.as_str()) {
                let rule = map(vec![
                    ("match", Node::Seq(vec![mutation])),
                    ("response", map(vec![("level", text("HEADERS"))])),
                ]);
                with(
                    placeholder_route(),
                    "journal",
                    map(vec![("on_response", Node::Seq(vec![rule]))]),
                )
            } else {
                with_match(placeholder_route(), mutation)
            };
            cases.insert(format!("predicate-{case}"), routes_file(route));
        }
    }
    let mut not_in_route_match: BTreeSet<String> = RESPONSE_ONLY.iter().map(|s| (*s).to_owned()).collect();
    for (name, component) in components(defs.get("unroutedPredicate").unwrap()) {
        if request_predicates.contains_key(&name) {
            continue;
        }
        for (case, mutation) in mutations(&name, &component) {
            let rule = map(vec![
                ("match", Node::Seq(vec![mutation])),
                ("request", map(vec![("level", text("HEADERS"))])),
            ]);
            let file = map(vec![
                (
                    "unrouted",
                    map(vec![("journal", map(vec![("on_request", Node::Seq(vec![rule]))]))]),
                ),
                ("routes", Node::Seq(vec![placeholder_route()])),
            ]);
            cases.insert(format!("predicate-{case}"), file);
        }
        not_in_route_match.insert(name);
    }
    for name in not_in_route_match {
        let route = with_match(placeholder_route(), map(vec![(&name, Node::Map(Vec::new()))]));
        cases.insert(format!("predicate-{name}-in-route-match"), routes_file(route));
    }
    cases
}

#[test]
fn the_schema_cases_are_the_ones_the_schema_calls_for() {
    let expected = schema_cases(&schema());
    let dir = repository().join("compat/config/gateway/schema");
    let mut present = BTreeMap::new();
    for entry in std::fs::read_dir(&dir).unwrap() {
        let case = entry.unwrap().path();
        let text = std::fs::read_to_string(case.join("routes.yaml")).unwrap();
        let name = case.file_name().unwrap().to_string_lossy().into_owned();
        present.insert(name, yaml::parse(&text).unwrap().root.unwrap());
    }
    let missing: Vec<&String> = expected.keys().filter(|k| !present.contains_key(*k)).collect();
    let extra: Vec<&String> = present.keys().filter(|k| !expected.contains_key(*k)).collect();
    assert!(
        missing.is_empty() && extra.is_empty(),
        "missing {missing:?}, not called for {extra:?}"
    );
    let differ: Vec<&String> = expected
        .iter()
        .filter(|(k, v)| present[*k] != **v)
        .map(|(k, _)| k)
        .collect();
    assert!(
        differ.is_empty(),
        "routes.yaml differs from what the schema calls for: {differ:?}"
    );
    assert!(expected.len() > 200);
}

#[test]
fn the_schema_names_every_filter_and_predicate_there_is() {
    let schema = schema();
    let defs = schema.get("$defs").unwrap();
    let schema_filters: Vec<String> = components(defs.get("filter").unwrap()).into_keys().collect();
    assert_eq!(schema_filters, filters::NAMES.to_vec());
    let mut schema_predicates: BTreeSet<String> = BTreeSet::new();
    for definition in ["predicate", "responsePredicate", "unroutedPredicate"] {
        schema_predicates.extend(components(defs.get(definition).unwrap()).into_keys());
    }
    // Not predicates: they combine them
    for combinator in ["and", "or", "not"] {
        assert!(schema_predicates.remove(combinator), "{combinator}");
    }
    let rust: BTreeSet<String> = predicates::all_names().into_iter().map(str::to_owned).collect();
    assert_eq!(schema_predicates, rust);
}

/// One step into the document from a schema property: a key, or the first entry of a list.
#[derive(Clone, Debug)]
enum Step {
    Key(String),
    First,
}

/// A document, the steps to a mapping in it, and the options the schema lists there.
type Found = (Node, Vec<Step>, Vec<String>);

/// Every mapping the schema closes (`additionalProperties: false`) outside the filters and
/// predicates, with the steps to it from the routes file and its option names.
fn closed_mappings(schema: &Node) -> Vec<Found> {
    let mut found = Vec::new();
    let file = routes_file(placeholder_route());
    walk(schema, schema, file, Vec::new(), &[], &mut found);
    found
}

/// The schema a node stands for, following `$ref` to the end (`routeFilter` is `filter`), and the
/// first definition it names.
fn resolve<'s>(root: &'s Node, mut node: &'s Node) -> (&'s Node, Option<&'s str>) {
    let mut first = None;
    while let Some(name) = str_at(node, "$ref").and_then(|r| r.strip_prefix("#/$defs/")) {
        first = first.or(Some(name));
        node = root.get("$defs").unwrap().get(name).unwrap();
    }
    (node, first)
}

fn walk(root: &Node, node: &Node, base: Node, steps: Vec<Step>, visiting: &[String], found: &mut Vec<Found>) {
    let (node, def) = resolve(root, node);
    let mut visiting = visiting.to_vec();
    if let Some(def) = def {
        // and, or and not hold predicates again: each definition once on a path
        if visiting.iter().any(|d| d == def) {
            return;
        }
        visiting.push(def.to_owned());
    }
    // A filter or predicate list: each member is a mapping of its name to its settings
    if def.is_some_and(|d| COMPONENTS.contains(&d)) {
        for (name, component) in all_components(root, node) {
            let mut next = steps.clone();
            next.push(Step::Key(name.clone()));
            let base = replace(&base, &steps, map(vec![(&name, Node::Map(Vec::new()))]));
            walk(root, &component, base, next, &visiting, found);
        }
        return;
    }
    if let Some(Node::Map(properties)) = node.get("properties") {
        if node.get("additionalProperties") == Some(&Node::Bool(false)) {
            found.push((
                base.clone(),
                steps.clone(),
                properties.iter().map(|(k, _)| k.clone()).collect(),
            ));
        }
        for (key, property) in properties {
            let mut next = steps.clone();
            next.push(Step::Key(key.clone()));
            walk(root, property, base.clone(), next, &visiting, found);
        }
    }
    for alternative in alternatives(node) {
        walk(root, alternative, base.clone(), steps.clone(), &visiting, found);
    }
    if let Some(item) = node.get("items") {
        // The routing table's entries are one of two definitions; any other item is one schema,
        // whose own anyOf (a rule names request or response) only narrows it
        let item_alternatives = match item.get("oneOf") {
            Some(Node::Seq(a)) if item.get("properties").is_none() => a.iter().collect(),
            _ => vec![item],
        };
        for alternative in item_alternatives {
            let (_, def) = resolve(root, alternative);
            let mut next = steps.clone();
            next.push(Step::First);
            // The routing table's entries start from a whole route, or a group holding one, so
            // that only the probe is missing
            let base = match def {
                Some("route") => replace(&base, &next, placeholder_route()),
                Some("group") => replace(
                    &base,
                    &next,
                    map(vec![
                        ("group", text("g")),
                        ("routes", Node::Seq(vec![placeholder_route()])),
                    ]),
                ),
                // A journal rule starts valid (a match, and a level), so that only the probe is
                // missing
                _ if alternative.get("properties").and_then(|p| p.get("match")).is_some() => replace(
                    &base,
                    &next,
                    map(vec![
                        (
                            "match",
                            Node::Seq(vec![map(vec![(
                                "Method",
                                map(vec![("methods", Node::Seq(vec![text("GET")]))]),
                            )])]),
                        ),
                        ("response", map(vec![("level", text("HEADERS"))])),
                    ]),
                ),
                _ => base.clone(),
            };
            walk(root, alternative, base, next, &visiting, found);
        }
    }
}

/// The schemas a node allows besides its own properties: `anyOf`, `oneOf` and `allOf` members.
fn alternatives(node: &Node) -> Vec<&Node> {
    ["anyOf", "oneOf", "allOf"]
        .iter()
        .flat_map(|k| items(node.get(k)))
        .collect()
}

/// The members of a filter or predicate definition, following `allOf` to the definition it
/// narrows (`rootFilter` is `filter` without CircuitBreaker).
fn all_components(root: &Node, definition: &Node) -> BTreeMap<String, Node> {
    let mut result = components(definition);
    let mut excluded = Vec::new();
    for member in items(definition.get("allOf")) {
        let (resolved, def) = resolve(root, member);
        if def.is_some() {
            result.extend(all_components(root, resolved));
        }
        for refused in items(member.get("not").and_then(|n| n.get("anyOf"))) {
            excluded.extend(items(refused.get("required")).iter().filter_map(|r| match r {
                Node::Str(name) => Some(name.clone()),
                _ => None,
            }));
        }
    }
    result.retain(|name, _| !excluded.contains(name));
    result
}

/// `base` with the node at `steps` replaced by `value`, making the mappings and lists on the way.
fn replace(base: &Node, steps: &[Step], value: Node) -> Node {
    let Some((step, rest)) = steps.split_first() else {
        return value;
    };
    match step {
        Step::Key(key) => {
            let mut entries = match base {
                Node::Map(entries) => entries.clone(),
                _ => Vec::new(),
            };
            match entries.iter_mut().find(|(k, _)| k == key) {
                Some((_, child)) => *child = replace(child, rest, value),
                None => entries.push((key.clone(), replace(&Node::Null, rest, value))),
            }
            Node::Map(entries)
        }
        Step::First => {
            let mut list = match base {
                Node::Seq(list) => list.clone(),
                _ => Vec::new(),
            };
            if list.is_empty() {
                list.push(replace(&Node::Null, rest, value));
            } else {
                list[0] = replace(&list[0], rest, value);
            }
            Node::Seq(list)
        }
    }
}

/// `base` with an unknown key added to the mapping at `steps`.
fn probe(base: &Node, steps: &[Step]) -> Node {
    let mut target = base;
    for step in steps {
        target = match (step, target) {
            (Step::Key(key), Node::Map(_)) => target.get(key).unwrap_or(&Node::Null),
            (Step::First, Node::Seq(list)) if !list.is_empty() => &list[0],
            _ => &Node::Null,
        };
    }
    let mut entries = match target {
        Node::Map(entries) => entries.clone(),
        _ => Vec::new(),
    };
    entries.push((UNKNOWN.to_owned(), text("x")));
    replace(base, steps, Node::Map(entries))
}

/// The steps as a path, list entries left out: `unrouted.journal.request`.
fn dotted(steps: &[Step]) -> String {
    steps
        .iter()
        .filter_map(|s| match s {
            Step::Key(key) => Some(key.as_str()),
            Step::First => None,
        })
        .collect::<Vec<_>>()
        .join(".")
}

fn json_of(node: &Node) -> Value {
    match node {
        Node::Null => Value::Null,
        Node::Bool(b) => json!(b),
        Node::Int(i) => json!(i),
        Node::Long(l) => json!(l),
        Node::BigInt(digits) => serde_json::from_str(digits).unwrap(),
        Node::Str(s) => json!(s),
        Node::Map(entries) => Value::Object(entries.iter().map(|(k, v)| (k.clone(), json_of(v))).collect()),
        Node::Seq(items) => Value::Array(items.iter().map(json_of).collect()),
    }
}

#[test]
fn every_mapping_takes_the_options_the_schema_lists() {
    let schema = schema();
    let mappings = closed_mappings(&schema);
    let env = |_: &str| None;
    let mut differ = Vec::new();
    for (base, steps, options) in &mappings {
        let text = serde_json::to_string(&json_of(&probe(base, steps))).unwrap();
        let error = build::build_from(Path::new("routes.yaml"), &text, &env).expect_err(&text);
        let marker = format!("unknown option '{UNKNOWN}'; ");
        let listed: Vec<String> = error
            .problems
            .iter()
            .filter_map(|p| p.message.strip_prefix(&marker))
            .map(|rest| match rest.strip_prefix("the options here are ") {
                Some(list) => list
                    .split(", ")
                    .filter(|option| {
                        let path = dotted(steps);
                        !READ_TO_BE_REFUSED.iter().any(|(end, refused)| {
                            refused == option && (path == *end || path.ends_with(&format!(".{end}")))
                        })
                    })
                    .collect::<Vec<_>>()
                    .join(", "),
                None => rest.to_owned(),
            })
            .collect();
        let mut options = options.clone();
        if steps
            .last()
            .is_some_and(|s| matches!(s, Step::Key(k) if RESPONSE_ONLY.contains(&k.as_str())))
        {
            options.retain(|o| o != READ_BEFORE_BINDING);
        }
        options.sort();
        let want = options.join(", ");
        if listed != [want.clone()] {
            differ.push(format!("{steps:?}: schema {want}; r7 says {listed:?} ({error})"));
        }
    }
    println!("{} mappings checked", mappings.len());
    assert!(mappings.len() > 10);
    assert!(
        differ.is_empty(),
        "{} of {}:\n{}",
        differ.len(),
        mappings.len(),
        differ.join("\n")
    );
}
