//! YAML text to a tree, before it is bound to settings: YAML 1.2 with the JSON schema for untagged
//! plain scalars.
//!
//! `compat/vectors/yaml-trees.json` is the contract: for each text, the tree with every node's
//! type, where each value and key was written, or the position at which the text is refused.

use std::collections::HashMap;

use saphyr_parser::{Event, Marker, Parser, ScalarStyle, Tag};

use crate::problem::{ConfigProblem, Position};

/// An integer that fits 32 bits is `Int`, one that fits 64 bits is `Long`, any other `BigInt`.
#[derive(Debug, Clone, PartialEq)]
pub enum Node {
    Null,
    Bool(bool),
    Int(i32),
    Long(i64),
    /// The decimal digits, with a leading `-` when negative.
    BigInt(String),
    /// Text, and a float of the JSON schema as it was written (`1.10`, `1e3`, `.inf`), since no setting
    /// is a float that text would not serve.
    Str(String),
    /// In the order the keys were first written. A key written twice keeps its first place and
    /// takes its last value.
    Map(Vec<(String, Node)>),
    Seq(Vec<Node>),
}

impl Node {
    /// The value at `key` of a map.
    pub fn get(&self, key: &str) -> Option<&Node> {
        match self {
            Node::Map(entries) => entries.iter().find(|(k, _)| k == key).map(|(_, v)| v),
            _ => None,
        }
    }
}

/// A parsed config file.
#[derive(Debug, Clone, PartialEq)]
pub struct Document {
    /// `None` for a file with no content (empty, or only comments).
    pub root: Option<Node>,
    /// Where each value was written, by JSON Pointer; for a node written more than once (a
    /// duplicate key), the first place.
    pub positions: HashMap<String, Position>,
    /// Where the key holding each member of a mapping was written, by the member's JSON Pointer.
    pub key_positions: HashMap<String, Position>,
}

impl Document {
    /// Where the node at `pointer` was written as an operator looks for it: its key, for a member
    /// of a mapping; the node itself, for an entry of a list or the root.
    pub fn key_position_of(&self, pointer: &str) -> Option<Position> {
        self.key_positions
            .get(pointer)
            .or_else(|| self.positions.get(pointer))
            .copied()
    }
}

/// A config file's bytes as strict UTF-8, a malformed file refused as a problem in it
/// (`<file>: is not valid UTF-8`) rather than read with replacement characters.
pub fn decode(file: &std::path::Path, bytes: Vec<u8>) -> Result<String, crate::ConfigError> {
    String::from_utf8(bytes).map_err(|_| {
        crate::ConfigError::new(vec![ConfigProblem::new(None, "is not valid UTF-8")]).in_file(file, |_| None)
    })
}

/// How many characters a config file may hold.
const MAX_CHARACTERS: usize = 3 * 1024 * 1024;

/// How deep mappings and lists may nest, the root counted.
const MAX_NESTING: usize = 100;

/// Reads `text` as one YAML document, or the problem that stops it, at its position.
pub fn parse(text: &str) -> Result<Document, ConfigProblem> {
    let characters = text.chars().count();
    if characters > MAX_CHARACTERS {
        return Err(ConfigProblem::new(
            None,
            format!("a config file holds at most {MAX_CHARACTERS} characters; this one has {characters}"),
        ));
    }
    let mut builder = Builder::default();
    for event in Parser::new_from_str(text) {
        let (event, span) = event.map_err(|e| match e.info() {
            // It scans ahead of its events, so it can stop before the level that is one too many
            "recursion limit exceeded" => too_deep(position_of(e.marker())),
            info if info.contains("unknown anchor") => alias_problem(e.marker()),
            info => problem(position_of(e.marker()), format!("invalid YAML: {info}")),
        })?;
        builder.event(event, &span.start)?;
    }
    Ok(Document {
        root: builder.root,
        positions: builder.positions,
        key_positions: builder.key_positions,
    })
}

fn problem(position: Position, message: impl Into<String>) -> ConfigProblem {
    let mut problem = ConfigProblem::new(None, message);
    problem.position = Some(position);
    problem
}

fn too_deep(position: Position) -> ConfigProblem {
    problem(
        position,
        format!("invalid YAML: nested more than {MAX_NESTING} levels deep"),
    )
}

/// The refusal of the alias at `mark`: one names a value written elsewhere, and a few of them make a
/// small file a large one. Without the name, which can be a password someone did not quote.
fn alias_problem(mark: &Marker) -> ConfigProblem {
    problem(
        position_of(mark),
        "a value that starts with * is an alias, which r7 does not read; write the value out in full, or quote it if the * is part of it",
    )
}

/// The refusal of a tag that r7 does not read, or `None` for `!!str` on a scalar and for `!`, which
/// says no more than quotes do.
fn tag_problem(tag: Option<&Tag>, scalar: bool, position: Position) -> Option<ConfigProblem> {
    let Tag { handle, suffix } = tag?;
    let full = format!("{handle}{suffix}");
    if full == "!" || (scalar && full == "tag:yaml.org,2002:str") {
        return None;
    }
    let message = match full.strip_prefix("tag:yaml.org,2002:") {
        Some(name @ ("binary" | "bool" | "float" | "int" | "map" | "null" | "seq" | "str" | "timestamp")) => {
            format!("!!{name} is a YAML tag, which r7 does not read; write the value without it")
        }
        // Not repeated: it can be a password someone did not quote
        _ => "a value that starts with ! has a YAML tag, which r7 does not read; write the value without it, or quote it if the ! is part of it"
            .to_owned(),
    };
    Some(problem(position, message))
}

fn position_of(mark: &Marker) -> Position {
    Position {
        line: mark.line() as u32,
        column: mark.col() as u32 + 1,
    }
}

enum Frame {
    Map {
        pointer: String,
        entries: Vec<(String, Node)>,
        /// Where each key is in `entries`, so a repeated key replaces its value in place.
        index: HashMap<String, usize>,
        key: Option<String>,
    },
    Seq {
        pointer: String,
        items: Vec<Node>,
    },
}

#[derive(Default)]
struct Builder {
    stack: Vec<Frame>,
    root: Option<Node>,
    positions: HashMap<String, Position>,
    key_positions: HashMap<String, Position>,
}

impl Builder {
    fn event(&mut self, event: Event, mark: &Marker) -> Result<(), ConfigProblem> {
        let position = position_of(mark);
        match event {
            Event::Scalar(value, style, _, tag) => {
                if let Some(problem) = tag_problem(tag.as_deref(), true, position) {
                    return Err(problem);
                }
                if let Some(Frame::Map {
                    pointer,
                    key: key @ None,
                    ..
                }) = self.stack.last_mut()
                {
                    let child = format!("{pointer}/{}", escape(&value));
                    self.key_positions.entry(child).or_insert(position);
                    *key = Some(value.into_owned());
                    return Ok(());
                }
                let pointer = self.value_pointer();
                self.positions.entry(pointer).or_insert(position);
                self.add(scalar(&value, style, tag.as_deref()));
            }
            Event::MappingStart(_, ref tag) | Event::SequenceStart(_, ref tag) => {
                if let Some(problem) = tag_problem(tag.as_deref(), false, position) {
                    return Err(problem);
                }
                if let Some(Frame::Map { key: None, .. }) = self.stack.last() {
                    return Err(problem(
                        position,
                        "invalid YAML: a key must be text, not a mapping or a list",
                    ));
                }
                if self.stack.len() >= MAX_NESTING {
                    return Err(too_deep(position));
                }
                let pointer = self.value_pointer();
                self.positions.entry(pointer.clone()).or_insert(position);
                self.stack.push(match event {
                    Event::MappingStart(..) => Frame::Map {
                        pointer,
                        entries: Vec::new(),
                        index: HashMap::new(),
                        key: None,
                    },
                    _ => Frame::Seq {
                        pointer,
                        items: Vec::new(),
                    },
                });
            }
            Event::MappingEnd | Event::SequenceEnd => {
                let node = match self.stack.pop() {
                    Some(Frame::Map { entries, .. }) => Node::Map(entries),
                    Some(Frame::Seq { items, .. }) => Node::Seq(items),
                    None => return Ok(()),
                };
                self.add(node);
            }
            Event::Alias(_) => return Err(alias_problem(mark)),
            Event::DocumentStart(_) if self.root.is_some() => {
                return Err(problem(
                    position,
                    "a second YAML document starts here; a config file holds one",
                ));
            }
            _ => {}
        }
        Ok(())
    }

    /// The pointer of the value about to be added.
    fn value_pointer(&self) -> String {
        match self.stack.last() {
            Some(Frame::Map { pointer, key, .. }) => format!("{pointer}/{}", escape(key.as_deref().unwrap_or(""))),
            Some(Frame::Seq { pointer, items }) => format!("{pointer}/{}", items.len()),
            None => String::new(),
        }
    }

    fn add(&mut self, node: Node) {
        match self.stack.last_mut() {
            Some(Frame::Map {
                entries, index, key, ..
            }) => {
                let key = key.take().unwrap_or_default();
                match index.get(&key) {
                    Some(&at) => entries[at].1 = node,
                    None => {
                        index.insert(key.clone(), entries.len());
                        entries.push((key, node));
                    }
                }
            }
            Some(Frame::Seq { items, .. }) => items.push(node),
            None => self.root = Some(node),
        }
    }
}

/// A JSON Pointer reference token: `~` as `~0`, `/` as `~1`.
fn escape(key: &str) -> String {
    key.replace('~', "~0").replace('/', "~1")
}

/// The caller has refused every tag but `!!str` and the non-specific `!`, both of which make the
/// value text.
fn scalar(value: &str, style: ScalarStyle, tag: Option<&Tag>) -> Node {
    if tag.is_none() && style == ScalarStyle::Plain {
        implicit(value)
    } else {
        Node::Str(value.to_owned())
    }
}

/// An untagged plain scalar by YAML 1.2's JSON schema.
fn implicit(value: &str) -> Node {
    match value {
        "" | "null" => Node::Null,
        "true" => Node::Bool(true),
        "false" => Node::Bool(false),
        _ if is_json_int(value) => integer(value),
        _ => Node::Str(value.to_owned()),
    }
}

/// `-?(0|[1-9][0-9]*)`
fn is_json_int(value: &str) -> bool {
    let digits = value.strip_prefix('-').unwrap_or(value);
    match digits.as_bytes() {
        [b'0'] => true,
        [b'1'..=b'9', rest @ ..] => rest.iter().all(u8::is_ascii_digit),
        _ => false,
    }
}

fn integer(digits: &str) -> Node {
    if let Ok(v) = digits.parse::<i32>() {
        Node::Int(v)
    } else if let Ok(v) = digits.parse::<i64>() {
        Node::Long(v)
    } else {
        let negative = digits.starts_with('-');
        let magnitude = digits.trim_start_matches(['-', '+']).trim_start_matches('0');
        Node::BigInt(format!("{}{}", if negative { "-" } else { "" }, magnitude))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn json_schema_numbers() {
        assert!(is_json_int("0") && is_json_int("-0") && is_json_int("10"));
        assert!(!is_json_int("007") && !is_json_int("+1") && !is_json_int("1_000"));
    }

    #[test]
    fn a_version_directive_changes_nothing() {
        for version in ["0.9", "1.1", "1.2", "2.0"] {
            let read = parse(&format!("%YAML {version}\n---\na: yes\n")).unwrap();
            assert_eq!(
                read.root,
                Some(Node::Map(vec![("a".to_owned(), Node::Str("yes".to_owned()))])),
                "{version}"
            );
        }
    }

    #[test]
    fn what_r7_does_not_read_is_refused_where_it_stands() {
        for (yaml, line, column, message) in [
            ("a: 1\n---\nb: 2\n", 2, 1, "a second YAML document"),
            ("a: 1\nb: *missing", 2, 4, "is an alias"),
            ("a: &x 1\nb: [*x]", 2, 5, "is an alias"),
            ("a: 1\nb: !!int 2\n", 2, 4, "!!int is a YAML tag"),
            ("a: !own {b: 1}\n", 1, 4, "has a YAML tag"),
            (
                "a: !<tag:example.com,2026:tag:yaml.org,2002:int> 1\n",
                1,
                4,
                "has a YAML tag",
            ),
        ] {
            let problem = parse(yaml).unwrap_err();
            assert_eq!(problem.position, Some(Position { line, column }), "{yaml:?}");
            assert!(problem.message.contains(message), "{yaml:?}: {}", problem.message);
        }
    }

    #[test]
    fn a_password_someone_did_not_quote_is_not_repeated() {
        for yaml in [
            "a: *hunter2",
            "a: !hunter2",
            "a: !hunter2 x",
            "a: !!hunter2",
            "a: !<hunter2> x",
        ] {
            let message = parse(yaml).unwrap_err().message;
            assert!(!message.contains("hunter2"), "{yaml}: {message}");
        }
    }

    #[test]
    fn nesting_has_a_limit() {
        let lists = |levels: usize| parse(&format!("a: {}{}", "[".repeat(levels), "]".repeat(levels)));
        assert!(lists(MAX_NESTING - 1).is_ok());
        for levels in [MAX_NESTING, 1000, 1_000_000] {
            assert!(lists(levels).unwrap_err().message.contains("levels deep"), "{levels}");
        }
    }

    #[test]
    fn a_file_over_the_limit_is_refused() {
        let yaml = format!("a: {}", "x".repeat(MAX_CHARACTERS - 2));
        let problem = parse(&yaml).unwrap_err();
        assert_eq!(problem.position, None);
        assert_eq!(
            problem.message,
            "a config file holds at most 3145728 characters; this one has 3145729"
        );
        // Characters, not bytes: under the limit however many bytes each takes
        let yaml = format!("a: {}", "\u{1F600}".repeat(MAX_CHARACTERS / 2));
        assert!(parse(&yaml).is_ok());
    }

    #[test]
    fn duplicate_keys_keep_the_first_place_and_the_last_value() {
        let doc = parse("a: 1\nb: 2\na: 3\n").unwrap();
        assert_eq!(
            doc.root,
            Some(Node::Map(vec![("a".into(), Node::Int(3)), ("b".into(), Node::Int(2))]))
        );
        assert_eq!(doc.positions["/a"], Position { line: 1, column: 4 });
        // Not in alphabetical order, which a JSON object comparison would not notice
        let doc = parse("b: 1\na: 2\nb: 3\n").unwrap();
        assert_eq!(
            doc.root,
            Some(Node::Map(vec![("b".into(), Node::Int(3)), ("a".into(), Node::Int(2))]))
        );
    }
}
