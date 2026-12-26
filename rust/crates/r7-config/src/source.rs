//! A config file's tree and where each node was written, so that a problem named by its path
//! (`routes.api.filters[0].AddQueryParameter.name`) is shown at its line: Java's `ConfigSource`.
//!
//! Paths name routes and groups by their id, as an operator reads them, so looking one up walks
//! the tree: in a list a segment is matched against each entry's `id` or `group`, joining
//! segments when an id itself holds a dot.

use crate::interpolate::interpolate;
use crate::problem::{ConfigError, Position};
use crate::yaml::{Document, Node};

/// One step of a JSON Pointer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Step {
    Key(String),
    Index(usize),
}

/// `steps` as a JSON Pointer, the key the positions are kept by.
pub fn pointer(steps: &[Step]) -> String {
    steps
        .iter()
        .map(|step| match step {
            Step::Key(key) => format!("/{}", key.replace('~', "~0").replace('/', "~1")),
            Step::Index(index) => format!("/{index}"),
        })
        .collect()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
    Name,
    Index,
    Key,
}

/// One step of a path: a name after a dot, a list index in brackets, or a mapping key in
/// brackets (one that holds a dot, or as validators name one: `forward_claims_as_headers[sub]`).
#[derive(Debug, Clone, PartialEq, Eq)]
struct Segment {
    text: String,
    kind: Kind,
}

impl Segment {
    fn raw(&self) -> String {
        match self.kind {
            Kind::Name => self.text.clone(),
            _ => format!("[{}]", self.text),
        }
    }
}

/// Splits `a.b[0].c[key]` into `a`, `b`, `[0]`, `c`, `[key]`.
fn segments(path: &str) -> Vec<Segment> {
    let chars: Vec<char> = path.chars().collect();
    let mut segments = Vec::new();
    let mut current = String::new();
    let flush = |segments: &mut Vec<Segment>, current: &mut String| {
        if !current.is_empty() {
            segments.push(Segment {
                text: std::mem::take(current),
                kind: Kind::Name,
            });
        }
    };
    let mut i = 0;
    while i < chars.len() {
        let c = chars[i];
        // After a dot, a bracket starts a name, not an index or a key: a route id "[0]"
        let starts_name = i > 0 && chars[i - 1] == '.';
        let end = if c == '[' && !starts_name {
            chars[i..].iter().position(|ch| *ch == ']').map(|offset| i + offset)
        } else {
            None
        };
        if c == '.' {
            flush(&mut segments, &mut current);
        } else if let Some(end) = end.filter(|end| *end > i + 1) {
            flush(&mut segments, &mut current);
            let inside: String = chars[i + 1..end].iter().collect();
            let kind = if inside.chars().all(|ch| ch.is_ascii_digit()) {
                Kind::Index
            } else {
                Kind::Key
            };
            segments.push(Segment { text: inside, kind });
            i = end;
        } else {
            current.push(c);
        }
        i += 1;
    }
    flush(&mut segments, &mut current);
    segments
}

/// The segments from `from` as the path spelled them, to compare with an id.
fn joined(segments: &[Segment], from: usize, count: usize) -> String {
    let mut out = String::new();
    for (i, segment) in segments[from..from + count].iter().enumerate() {
        if i > 0 && segment.kind == Kind::Name {
            out.push('.');
        }
        out.push_str(&segment.raw());
    }
    out
}

/// A value node as Jackson's `asString` gives it, for an `id` or `group`.
fn text(entry: &Node, key: &str) -> Option<String> {
    match entry.get(key)? {
        Node::Str(s) => Some(s.clone()),
        Node::Int(v) => Some(v.to_string()),
        Node::Long(v) => Some(v.to_string()),
        Node::BigInt(v) => Some(v.clone()),
        Node::Bool(b) => Some(b.to_string()),
        Node::Null => Some("null".to_owned()),
        _ => None,
    }
}

fn entry_index(list: &[Node], name: &str) -> Option<usize> {
    list.iter().position(|entry| {
        matches!(entry, Node::Map(_))
            && (text(entry, "id").as_deref() == Some(name) || text(entry, "group").as_deref() == Some(name))
    })
}

/// How far a path reached: the deepest node's pointer, and how many segments that took.
struct Reach {
    steps: Vec<Step>,
    consumed: usize,
}

/// A parsed file, for placing problems.
pub struct Source<'a> {
    document: &'a Document,
}

impl<'a> Source<'a> {
    pub fn new(document: &'a Document) -> Self {
        Source { document }
    }

    /// Where the node at `path` was written: for a member of a mapping its key, for an entry of a
    /// list the entry. A path that goes past what the file holds (a required key left out) gives
    /// the position of the deepest node that is there.
    pub fn position(&self, path: &str) -> Option<Position> {
        let root = self.document.root.as_ref()?;
        let reach = resolve(root, Vec::new(), &segments(path), 0);
        self.document.key_position_of(&pointer(&reach.steps))
    }

    /// `steps` as a path an operator reads, the inverse of [`Source::position`]: an entry of a
    /// `routes` list by its id or group, every other entry by its index.
    pub fn path_of(&self, steps: &[Step]) -> String {
        path_of(self.document.root.as_ref(), steps)
    }
}

fn resolve(start: &Node, from: Vec<Step>, segments: &[Segment], first: usize) -> Reach {
    let mut node = start;
    let mut steps = from;
    let mut i = first;
    while i < segments.len() {
        let segment = &segments[i];
        match node {
            Node::Seq(items) if segment.kind == Kind::Index => {
                // Bounded: a path is from an error, and looking it up must not fail in turn
                let index = if segment.text.len() > 9 {
                    usize::MAX
                } else {
                    segment.text.parse().unwrap_or(usize::MAX)
                };
                let Some(item) = items.get(index) else { break };
                node = item;
                steps.push(Step::Index(index));
                i += 1;
            }
            Node::Seq(items) => {
                // An entry by its id or group, which may hold dots or brackets of its own. Of the
                // ids that spell the next segments, the one the rest of the path goes deepest
                // from is meant.
                let mut best: Option<Reach> = None;
                for count in (1..=segments.len() - i).rev() {
                    if let Some(index) = entry_index(items, &joined(segments, i, count)) {
                        let mut next = steps.clone();
                        next.push(Step::Index(index));
                        let reach = resolve(&items[index], next, segments, i + count);
                        if best.as_ref().is_none_or(|b| reach.consumed > b.consumed) {
                            best = Some(reach);
                        }
                    }
                }
                return best.unwrap_or(Reach { steps, consumed: i });
            }
            Node::Map(_) => match node.get(&segment.text) {
                Some(child) => {
                    node = child;
                    steps.push(Step::Key(segment.text.clone()));
                    i += 1;
                }
                None => break,
            },
            _ => break,
        }
    }
    Reach { steps, consumed: i }
}

fn path_of(root: Option<&Node>, steps: &[Step]) -> String {
    let mut out = String::new();
    let mut node = root;
    let mut parent_key: Option<&str> = None;
    for step in steps {
        match (step, node) {
            (Step::Index(index), Some(Node::Seq(items))) => {
                let entry = items.get(*index);
                let name = match (parent_key, entry) {
                    (Some("routes"), Some(entry)) => text(entry, "id").or_else(|| text(entry, "group")),
                    _ => None,
                };
                match name {
                    Some(name) => {
                        out.push('.');
                        out.push_str(&name);
                    }
                    None => out.push_str(&format!("[{index}]")),
                }
                node = entry;
                parent_key = None;
            }
            (Step::Index(index), _) => {
                out.push_str(&format!("[{index}]"));
                node = None;
                parent_key = None;
            }
            (Step::Key(key), _) => {
                if key.contains('.') || key.contains('[') {
                    // A key that a dot would split: tenant.role in forward_claims_as_headers
                    out.push_str(&format!("[{key}]"));
                } else {
                    if !out.is_empty() {
                        out.push('.');
                    }
                    out.push_str(key);
                }
                node = node.and_then(|n| n.get(key));
                parent_key = Some(key);
            }
        }
    }
    out.strip_prefix('.').map(str::to_owned).unwrap_or(out)
}

/// Interpolates every text value of `document` in place, in file order, as the Java loader does
/// before binding: keys are left as written. A reference that cannot be resolved is refused at
/// the path of the value that holds it, with the ids interpolated so far.
pub fn interpolate_document(
    document: &mut Document,
    lookup: impl Fn(&str) -> Option<String>,
) -> Result<(), ConfigError> {
    let mut texts = Vec::new();
    if let Some(root) = &document.root {
        collect_texts(root, &mut Vec::new(), &mut texts);
    }
    for steps in texts {
        let Some(Node::Str(value)) = node_at(document.root.as_ref(), &steps) else {
            continue;
        };
        let interpolated = match interpolate(value, &lookup) {
            Ok(interpolated) => interpolated,
            Err(e) => return Err(e.under(&path_of(document.root.as_ref(), &steps))),
        };
        if let Some(Node::Str(value)) = node_at_mut(document.root.as_mut(), &steps) {
            *value = interpolated;
        }
    }
    Ok(())
}

fn collect_texts(node: &Node, steps: &mut Vec<Step>, out: &mut Vec<Vec<Step>>) {
    match node {
        Node::Str(_) => out.push(steps.clone()),
        Node::Map(entries) => {
            for (key, value) in entries {
                steps.push(Step::Key(key.clone()));
                collect_texts(value, steps, out);
                steps.pop();
            }
        }
        Node::Seq(items) => {
            for (index, item) in items.iter().enumerate() {
                steps.push(Step::Index(index));
                collect_texts(item, steps, out);
                steps.pop();
            }
        }
        _ => {}
    }
}

fn node_at<'n>(root: Option<&'n Node>, steps: &[Step]) -> Option<&'n Node> {
    steps.iter().try_fold(root?, |node, step| match (step, node) {
        (Step::Key(key), _) => node.get(key),
        (Step::Index(index), Node::Seq(items)) => items.get(*index),
        _ => None,
    })
}

fn node_at_mut<'n>(root: Option<&'n mut Node>, steps: &[Step]) -> Option<&'n mut Node> {
    steps.iter().try_fold(root?, |node, step| match (step, node) {
        (Step::Key(key), Node::Map(entries)) => entries.iter_mut().find(|(k, _)| k == key).map(|(_, v)| v),
        (Step::Index(index), Node::Seq(items)) => items.get_mut(*index),
        _ => None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::yaml::parse;

    const ROUTES: &str = "routes:\n  - id: api.v1\n    filters:\n      - AddQueryParameter: {}\n  - group: tenants\n    routes:\n      - id: a\n        match:\n          - Path:\n              path: /a\n";

    fn at(line: u32, column: u32) -> Option<Position> {
        Some(Position { line, column })
    }

    #[test]
    fn routes_and_groups_are_found_by_their_id_even_with_a_dot_in_it() {
        let doc = parse(ROUTES).unwrap();
        let source = Source::new(&doc);
        assert_eq!(source.position("routes.api.v1.filters[0].AddQueryParameter"), at(4, 9));
        assert_eq!(
            source.position("routes.tenants.routes.a.match[0].Path.path"),
            at(10, 15)
        );
    }

    #[test]
    fn a_path_past_what_the_file_holds_stops_at_the_deepest_node_there() {
        let doc = parse(ROUTES).unwrap();
        let source = Source::new(&doc);
        assert_eq!(
            source.position("routes.api.v1.filters[0].AddQueryParameter.name"),
            at(4, 9)
        );
        assert_eq!(source.position("routes.nowhere"), at(1, 1));
    }

    #[test]
    fn a_pointer_reads_as_the_operators_path() {
        let doc = parse(ROUTES).unwrap();
        let source = Source::new(&doc);
        let steps = [
            Step::Key("routes".into()),
            Step::Index(1),
            Step::Key("routes".into()),
            Step::Index(0),
            Step::Key("match".into()),
            Step::Index(0),
            Step::Key("Path".into()),
            Step::Key("path".into()),
        ];
        assert_eq!(source.path_of(&steps), "routes.tenants.routes.a.match[0].Path.path");
        let steps = [
            Step::Key("routes".into()),
            Step::Index(0),
            Step::Key("filters".into()),
            Step::Index(0),
        ];
        assert_eq!(source.path_of(&steps), "routes.api.v1.filters[0]");
    }

    #[test]
    fn a_mapping_key_in_brackets_is_found() {
        let doc = parse("claims:\n  sub: Authorization\n").unwrap();
        assert_eq!(Source::new(&doc).position("claims[sub]"), at(2, 3));
    }

    #[test]
    fn of_ids_that_spell_the_same_path_the_one_the_rest_goes_deepest_from_is_meant() {
        let yaml = "routes:\n  - id: api.filters\n  - id: api\n    filters:\n      - AddRequestHeader: {}\n  - id: v[1]\n    filters:\n      - AddRequestHeader: {}\n";
        let doc = parse(yaml).unwrap();
        let source = Source::new(&doc);
        assert_eq!(source.position("routes.api.filters[0].AddRequestHeader.name"), at(5, 9));
        assert_eq!(source.position("routes.v[1].filters[0].AddRequestHeader"), at(8, 9));
    }

    #[test]
    fn a_key_with_a_dot_reads_in_brackets_and_is_found_again() {
        let doc = parse("claims:\n  tenant.role: []\n").unwrap();
        let source = Source::new(&doc);
        let path = source.path_of(&[Step::Key("claims".into()), Step::Key("tenant.role".into())]);
        assert_eq!(path, "claims[tenant.role]");
        assert_eq!(source.position(&path), at(2, 3));
    }

    #[test]
    fn a_bracket_after_a_dot_is_a_route_id_not_an_index() {
        let yaml = "routes:\n  - id: a\n  - id: \"[0]\"\n    filters:\n      - AddRequestHeader: {}\n";
        let doc = parse(yaml).unwrap();
        let source = Source::new(&doc);
        assert_eq!(source.position("routes.[0].filters[0].AddRequestHeader"), at(5, 9));
        assert_eq!(source.position("routes[2147483648].id"), at(1, 1));
    }

    #[test]
    fn interpolation_fills_values_and_places_a_missing_variable_at_its_path() {
        let yaml = "routes:\n  - id: ${ID:api}\n    upstream:\n      targets:\n        - url: ${UNSET}\n";
        let mut doc = parse(yaml).unwrap();
        let error = interpolate_document(&mut doc, |_| None).unwrap_err();
        let source = Source::new(&doc);
        let error = error.in_file(std::path::Path::new("routes.yaml"), |path| source.position(path));
        assert_eq!(
            error.lines()[0],
            "routes.yaml:5:11: routes.api.upstream.targets[0].url: ${UNSET} is not set, and the reference gives no default (write ${UNSET:default} for one)"
        );
    }
}
